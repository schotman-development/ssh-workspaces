//! Running a child process on a pty and pumping its output into a [`Term`].
//!
//! One [`PtySession`] is one `sshw` pane. The child is usually `ssh`, either
//! interactive or wrapping `yazi` on the far end, so everything here is written
//! on the assumption that the child is long-lived, chatty, and may die at any
//! moment without telling us.
//!
//! ## Why a thread and not polling
//!
//! A pty master has no useful readiness API that is worth the complexity here,
//! and `sshw` may have a dozen panes open. One blocking reader thread per pane
//! costs a stack and nothing else, and it means output is parsed the instant it
//! arrives instead of at the next UI tick — which is what makes a remote Yazi
//! feel local.
//!
//! The UI must not, however, redraw at that rate. So the reader bumps a
//! [`generation`](PtySession::generation) counter and the render loop compares
//! it against the value it last drew: no output, no work.

use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use portable_pty::{
    Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system,
};

use crate::screen::Term;

/// The parsed screen, shared between the reader thread and the UI.
pub type SharedTerm = Arc<Mutex<Term>>;

/// Read buffer size. Large enough that a full-screen Yazi repaint (~24 x 200
/// cells with attributes) usually arrives in one or two reads.
const READ_BUF: usize = 32 * 1024;

/// Take a lock, recovering from poisoning.
///
/// A panic in the reader thread while it held the parser lock must not take the
/// whole workspace down with it: the worst case is a garbled pane, which the
/// user can close. `unwrap()` here would turn one bad escape sequence into a
/// dead app.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What to spawn on the pty.
///
/// A deliberately small stand-in for `std::process::Command`: `portable_pty`'s
/// own `CommandBuilder` is not `Clone` and inherits the environment implicitly,
/// and pane definitions need to be storable and re-runnable ("restart pane").
#[derive(Debug, Clone)]
pub struct PtyCommand {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    cwd: Option<PathBuf>,
}

impl PtyCommand {
    /// A command running `program` with no arguments.
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
        }
    }

    /// Append one argument.
    #[must_use]
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Append several arguments.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        self
    }

    /// Override an environment variable for the child.
    ///
    /// Applied after the defaults below, so `TERM` can be replaced.
    #[must_use]
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .push((key.as_ref().to_os_string(), value.as_ref().to_os_string()));
        self
    }

    /// Working directory for the child.
    #[must_use]
    pub fn cwd(mut self, dir: impl AsRef<Path>) -> Self {
        self.cwd = Some(dir.as_ref().to_path_buf());
        self
    }

    /// The program being run, for error messages and pane labels.
    #[must_use]
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    fn into_builder(self) -> CommandBuilder {
        let mut builder = CommandBuilder::new(&self.program);
        builder.args(&self.args);

        // `vt100` implements xterm's repertoire, so claiming to be anything
        // else would make children (notably Yazi) emit sequences we drop on the
        // floor. COLORTERM is what makes them use true colour, which we do map
        // faithfully. Both are defaults: `env()` overrides win.
        builder.env("TERM", "xterm-256color");
        builder.env("COLORTERM", "truecolor");
        for (key, value) in self.env {
            builder.env(key, value);
        }

        if let Some(cwd) = self.cwd {
            builder.cwd(cwd);
        }
        builder
    }
}

/// The child process and its exit status, behind one lock.
///
/// Kept together because "has it exited?" and "what did it exit with?" must not
/// be able to disagree.
struct ChildState {
    child: Box<dyn Child + Send + Sync>,
    exit: Option<ExitStatus>,
}

/// A child process running on a pty, with its output parsed into a [`Term`].
pub struct PtySession {
    master: Box<dyn MasterPty + Send>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<ChildState>,
    /// Cloned from the child at spawn so `kill` never has to wait for the lock
    /// that a blocking [`PtySession::wait`] would be holding.
    killer: Box<dyn ChildKiller + Send + Sync>,
    term: SharedTerm,
    generation: Arc<AtomicU64>,
    finished: Arc<AtomicBool>,
    size: Mutex<PtySize>,
    reader: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for PtySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size = *lock(&self.size);
        f.debug_struct("PtySession")
            .field("rows", &size.rows)
            .field("cols", &size.cols)
            .field("generation", &self.generation())
            .field("output_finished", &self.output_finished())
            .finish()
    }
}

impl PtySession {
    /// Spawn `command` on a new pty of `size`, retaining `scrollback_len` lines.
    pub fn spawn(command: PtyCommand, size: PtySize, scrollback_len: usize) -> Result<Self> {
        Self::spawn_tapped(command, size, scrollback_len, None)
    }

    /// Like [`PtySession::spawn`], but also copies every byte the child writes
    /// to `tap` before it reaches the parser.
    ///
    /// This exists for the client/server split. The server owns the pty but
    /// does not draw; the client draws but has no pty. Re-encoding the parsed
    /// grid back into escape sequences would lose exactly the things Yazi and
    /// Fresh depend on — alternate screen, mouse modes, bracketed paste — so
    /// the raw stream is what crosses the socket. The server keeps parsing too,
    /// because pane titles and the `sshw-open:` handoff are read from the grid.
    ///
    /// The tap is unbounded on purpose: dropping output silently corrupts a
    /// terminal, and a receiver that has gone away is detected by send failing,
    /// not by backpressure. A send error simply stops tapping.
    pub fn spawn_tapped(
        command: PtyCommand,
        size: PtySize,
        scrollback_len: usize,
        tap: Option<Sender<Vec<u8>>>,
    ) -> Result<Self> {
        let program = command.program().to_string_lossy().into_owned();
        let pair = native_pty_system()
            .openpty(size)
            .with_context(|| format!("opening a pty for {program}"))?;

        let child = pair
            .slave
            .spawn_command(command.into_builder())
            .with_context(|| format!("spawning {program}"))?;
        // The slave fd must go now: while we hold it, the master never sees EOF
        // after the child exits and the reader thread would block forever.
        drop(pair.slave);

        let killer = child.clone_killer();
        let writer = pair.master.take_writer().context("taking the pty writer")?;
        let mut reader = pair
            .master
            .try_clone_reader()
            .context("cloning the pty reader")?;

        let term: SharedTerm =
            Arc::new(Mutex::new(Term::new(size.rows, size.cols, scrollback_len)));
        let generation = Arc::new(AtomicU64::new(0));
        let finished = Arc::new(AtomicBool::new(false));

        let reader_thread = {
            let term = Arc::clone(&term);
            let generation = Arc::clone(&generation);
            let finished = Arc::clone(&finished);
            let mut tap = tap;
            std::thread::Builder::new()
                .name(format!("sshw-pty-{program}"))
                .spawn(move || {
                    let mut buf = vec![0u8; READ_BUF];
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                // Tap first: a client that has fallen behind
                                // must still receive bytes in the order the
                                // child produced them.
                                if let Some(sink) = tap.as_ref()
                                    && sink.send(buf[..n].to_vec()).is_err()
                                {
                                    tap = None;
                                }
                                lock(&term).process(&buf[..n]);
                                // Release: everything written to the parser
                                // above must be visible to a UI thread that
                                // sees this new value.
                                generation.fetch_add(1, Ordering::Release);
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            // On Linux the master read fails with EIO rather
                            // than returning 0 once the last slave fd is gone,
                            // so an error here is the normal end of a session.
                            Err(_) => break,
                        }
                    }
                    finished.store(true, Ordering::Release);
                    // Wake the UI once more so it can redraw the pane as dead.
                    generation.fetch_add(1, Ordering::Release);
                })
                .context("starting the pty reader thread")?
        };

        Ok(Self {
            master: pair.master,
            writer: Mutex::new(writer),
            child: Mutex::new(ChildState { child, exit: None }),
            killer,
            term,
            generation,
            finished,
            size: Mutex::new(size),
            reader: Some(reader_thread),
        })
    }

    /// The shared parsed screen. Clone it to hand the reader to another thread.
    #[must_use]
    pub fn shared_term(&self) -> SharedTerm {
        Arc::clone(&self.term)
    }

    /// Borrow the parsed screen for rendering.
    ///
    /// Held only for the duration of a draw; the reader thread blocks on the
    /// same lock, so do not keep the guard across a redraw.
    pub fn term(&self) -> MutexGuard<'_, Term> {
        lock(&self.term)
    }

    /// Monotonic counter of "output arrived" events.
    ///
    /// The render loop keeps the value it last drew and redraws only when this
    /// has moved. It also moves once when the child's output ends, and on
    /// [`resize`](Self::resize), so neither is missed.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The counter itself, for a caller that wants to watch it without holding
    /// the session (e.g. a poller shared across panes).
    #[must_use]
    pub fn generation_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    /// Whether output has moved on since `since`; updates `since` if so.
    ///
    /// The intended shape of a pane's draw check:
    /// ```ignore
    /// if session.has_new_output(&mut pane.last_drawn) { redraw(); }
    /// ```
    pub fn has_new_output(&self, since: &mut u64) -> bool {
        let now = self.generation();
        if now == *since {
            return false;
        }
        *since = now;
        true
    }

    /// Whether the pty has reached end of output.
    ///
    /// Distinct from [`is_alive`](Self::is_alive): a child can fork a daemon
    /// that keeps the pty open, and a child can exit while output is still
    /// buffered.
    #[must_use]
    pub fn output_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Send bytes to the child.
    pub fn write_input(&self, bytes: &[u8]) -> Result<()> {
        let mut writer = lock(&self.writer);
        writer.write_all(bytes).context("writing to the pty")?;
        writer.flush().context("flushing the pty")?;
        Ok(())
    }

    /// Current pty size.
    #[must_use]
    pub fn size(&self) -> PtySize {
        *lock(&self.size)
    }

    /// Resize the pty *and* the parser, so the child's SIGWINCH and our grid
    /// agree. Doing only one of the two is the classic source of a terminal
    /// that redraws into the wrong columns.
    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        let mut size = lock(&self.size);
        if size.rows == rows && size.cols == cols {
            return Ok(());
        }
        // Pixel dimensions are kept proportional to the original so that a
        // child asking for them (image protocols) is not told the cell size
        // changed when only the grid did.
        let cell_w = size.pixel_width.checked_div(size.cols).unwrap_or(0);
        let cell_h = size.pixel_height.checked_div(size.rows).unwrap_or(0);
        let new = PtySize {
            rows,
            cols,
            pixel_width: cell_w.saturating_mul(cols),
            pixel_height: cell_h.saturating_mul(rows),
        };

        self.master.resize(new).context("resizing the pty")?;
        lock(&self.term).set_size(rows, cols);
        *size = new;
        drop(size);

        self.generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Whether the child process is still running.
    ///
    /// Non-blocking; caches the exit status once it is known so that repeated
    /// calls from the render loop cost one atomic-ish lock and no syscall.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        let mut state = lock(&self.child);
        if state.exit.is_some() {
            return false;
        }
        match state.child.try_wait() {
            Ok(Some(status)) => {
                state.exit = Some(status);
                false
            }
            Ok(None) => true,
            // Reaped by someone else, or otherwise unknowable: treat as gone
            // rather than leaving a pane that can never be closed.
            Err(_) => {
                state.exit = Some(ExitStatus::with_exit_code(1));
                false
            }
        }
    }

    /// The child's exit status, if it has already been observed to exit.
    #[must_use]
    pub fn exit_status(&self) -> Option<ExitStatus> {
        if self.is_alive() {
            return None;
        }
        lock(&self.child).exit.clone()
    }

    /// Block until the child exits.
    ///
    /// Holds the child lock, so [`is_alive`](Self::is_alive) blocks for the
    /// duration — call this from a worker, not the UI thread. [`kill`](Self::kill)
    /// deliberately does not take that lock, so it still works meanwhile.
    pub fn wait(&self) -> Result<ExitStatus> {
        let mut state = lock(&self.child);
        if let Some(status) = &state.exit {
            return Ok(status.clone());
        }
        let status = state.child.wait().context("waiting for the pty child")?;
        state.exit = Some(status.clone());
        Ok(status)
    }

    /// Kill the child.
    ///
    /// Idempotent from the caller's point of view: killing an already-exited
    /// child is not an error.
    pub fn kill(&self) -> Result<()> {
        if !self.is_alive() {
            return Ok(());
        }
        // `killer` is a clone taken at spawn precisely so this path never waits
        // on the child lock.
        let mut killer = self.killer.clone_killer();
        killer.kill().context("killing the pty child")?;
        Ok(())
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // A dropped pane must not leave an `ssh` behind holding a control
        // master busy. Errors are ignored: the child may already be gone.
        let _ = self.kill();
        if let Some(reader) = self.reader.take() {
            // The reader ends as soon as the pty hits EOF, which killing the
            // child causes. Joining keeps the parser from being touched after
            // this struct's memory is reused.
            let _ = reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn size(rows: u16, cols: u16) -> PtySize {
        PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    /// Poll `check` until it returns a value or `timeout` elapses.
    ///
    /// Sleeping a fixed amount instead would either be flaky or slow; this is
    /// both fast when the child is quick and tolerant when the machine is busy.
    fn wait_for<T>(timeout: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(value) = check() {
                return Some(value);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_real_child_writes_into_the_screen() {
        let session = PtySession::spawn(
            PtyCommand::new("/bin/sh").arg("-c").arg("printf hello"),
            size(24, 80),
            100,
        )
        .expect("spawn");

        let found = wait_for(Duration::from_secs(5), || {
            session.term().contents().contains("hello").then_some(())
        });
        assert!(
            found.is_some(),
            "expected 'hello' on the screen, got {:?}",
            session.term().contents()
        );

        let status = session.wait().expect("wait");
        assert!(status.success(), "sh exited with {status}");
        assert!(!session.is_alive());
        assert_eq!(session.exit_status().map(|s| s.exit_code()), Some(0));
    }

    #[test]
    fn output_bumps_the_generation_counter() {
        let session = PtySession::spawn(
            PtyCommand::new("/bin/sh").arg("-c").arg("printf tick"),
            size(24, 80),
            0,
        )
        .expect("spawn");

        let mut seen = session.generation();
        let moved = wait_for(Duration::from_secs(5), || {
            session.has_new_output(&mut seen).then_some(())
        });
        assert!(moved.is_some(), "generation counter never moved");
        // Having consumed it, the counter is quiet again until more arrives.
        assert!(!session.has_new_output(&mut seen));

        assert!(
            wait_for(Duration::from_secs(5), || session
                .output_finished()
                .then_some(()))
            .is_some(),
            "reader thread never saw EOF"
        );
    }

    #[test]
    fn input_reaches_the_child_and_comes_back() {
        // `cat` echoes through the tty's line discipline, then again itself.
        let session =
            PtySession::spawn(PtyCommand::new("/bin/cat"), size(24, 80), 100).expect("spawn");

        session.write_input(b"ping\n").expect("write");

        let found = wait_for(Duration::from_secs(5), || {
            let contents = session.term().contents();
            (contents.matches("ping").count() >= 2).then_some(contents)
        });
        assert!(found.is_some(), "child never echoed the input back");

        session.kill().expect("kill");
        let status = session.wait().expect("wait");
        assert!(!status.success(), "cat should have died by signal");
        assert!(!session.is_alive());
    }

    #[test]
    fn env_overrides_reach_the_child() {
        let session = PtySession::spawn(
            PtyCommand::new("/bin/sh")
                .arg("-c")
                .arg("printf 'term=%s marker=%s' \"$TERM\" \"$SSHW_MARKER\"")
                .env("SSHW_MARKER", "vole"),
            size(24, 80),
            0,
        )
        .expect("spawn");

        let contents = wait_for(Duration::from_secs(5), || {
            let contents = session.term().contents();
            contents.contains("marker=vole").then_some(contents)
        })
        .expect("child never reported its environment");

        assert!(
            contents.contains("term=xterm-256color"),
            "TERM default missing: {contents:?}"
        );
    }

    #[test]
    fn resize_reaches_both_the_parser_and_the_child() {
        // The child reports the window size it is given, after a resize.
        let session = PtySession::spawn(
            PtyCommand::new("/bin/sh")
                .arg("-c")
                // `stty size` reads the pty's dimensions from the kernel, so a
                // correct answer proves the ioctl really happened.
                .arg("sleep 0.3; stty size"),
            size(24, 80),
            0,
        )
        .expect("spawn");

        session.resize(40, 100).expect("resize");
        assert_eq!(session.term().size(), (40, 100));
        assert_eq!(session.size().rows, 40);

        let contents = wait_for(Duration::from_secs(5), || {
            let contents = session.term().contents();
            contents.contains("40 100").then_some(contents)
        });
        assert!(
            contents.is_some(),
            "child saw the wrong size: {:?}",
            session.term().contents()
        );
    }

    #[test]
    fn a_dead_child_is_not_alive_and_kill_is_idempotent() {
        let session = PtySession::spawn(
            PtyCommand::new("/bin/sh").arg("-c").arg("exit 3"),
            size(10, 40),
            0,
        )
        .expect("spawn");

        let status = session.wait().expect("wait");
        assert_eq!(status.exit_code(), 3);
        assert!(!session.is_alive());
        // Killing something already reaped must not error.
        session.kill().expect("kill after exit");
    }

    #[test]
    fn spawning_a_missing_program_is_an_error_not_a_panic() {
        let err = PtySession::spawn(
            PtyCommand::new("/nonexistent/sshw-definitely-not-here"),
            size(10, 40),
            0,
        )
        .expect_err("spawn should fail");
        assert!(
            format!("{err:#}").contains("sshw-definitely-not-here"),
            "unhelpful error: {err:#}"
        );
    }
}
