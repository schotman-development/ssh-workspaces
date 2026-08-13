//! One OpenSSH `ControlMaster` per host.
//!
//! A workspace opens several things on the same host at once — a Yazi pane, a
//! `ya sub` event stream, a capability probe, whatever the user runs — and each
//! one is a separate `ssh` invocation. Without a master that is a TCP connect,
//! a key exchange and an authentication *per spawn*, which the user feels as a
//! second of dead air every time a pane opens, and as a hardware-key touch
//! prompt every time if they use one.
//!
//! So sshw opens the master once, and every later command passes the same
//! `ControlPath` and multiplexes over it. The commands are exactly the ones in
//! `docs/cli-contracts.md`:
//!
//! ```text
//! ssh -M -N -f -o ControlPath=… -o ControlPersist=10m -o BatchMode=yes <host>
//! ssh -O check -o ControlPath=… <host>
//! ssh -O exit  -o ControlPath=… <host>
//! ```
//!
//! Note what we do *not* pass: no `-i`, no `-l`, no `StrictHostKeyChecking`.
//! The alias is handed to `ssh` bare so the user's `~/.ssh/config` decides
//! everything. The one exception is `BatchMode=yes` on non-interactive
//! commands, because an `ssh` that stops to ask for a passphrase behind a TUI
//! is an application that has hung.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

/// How long the master lingers after the last channel closes. Ten minutes
/// matches the contracts doc: long enough that closing and reopening a
/// workspace is instant, short enough that a laptop lid does not leave a
/// zombie connection all day.
const CONTROL_PERSIST: &str = "10m";

/// Give up on a dead host rather than blocking a UI action forever.
const CONNECT_TIMEOUT: &str = "10";

/// What sshw believes about a host's master connection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    /// The last connect attempt failed. `reason` is ssh's own stderr, kept
    /// verbatim: "Permission denied (publickey)." is the single most useful
    /// string in this whole crate and must reach the user unedited.
    Failed {
        reason: String,
    },
}

impl ConnState {
    pub fn is_connected(&self) -> bool {
        matches!(self, ConnState::Connected)
    }

    /// The last non-empty line of a failure reason — the line OpenSSH puts the
    /// actual cause on — for one-line display in a status bar.
    pub fn headline(&self) -> Option<&str> {
        match self {
            ConnState::Failed { reason } => reason.lines().rev().find(|l| !l.trim().is_empty()),
            _ => None,
        }
    }
}

/// The result of a remote command, with output decoded for display.
#[derive(Debug, Clone)]
pub struct Output {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.status == Some(0)
    }

    /// stdout without its trailing newline — what a `printf`-style probe wants.
    pub fn trimmed(&self) -> &str {
        self.stdout.trim_end_matches(['\n', '\r'])
    }

    /// Turn a non-zero exit into an error carrying ssh's stderr.
    pub fn into_result(self) -> Result<Self> {
        if self.ok() {
            return Ok(self);
        }
        let detail = self.stderr.trim();
        let detail = if detail.is_empty() {
            "no stderr".to_string()
        } else {
            detail.to_string()
        };
        anyhow::bail!("ssh exited with {:?}: {detail}", self.status)
    }
}

impl From<std::process::Output> for Output {
    fn from(raw: std::process::Output) -> Self {
        Output {
            status: raw.status.code(),
            stdout: String::from_utf8_lossy(&raw.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&raw.stderr).into_owned(),
        }
    }
}

/// The master connection to one host.
///
/// Dropping this does **not** tear the connection down. `ControlPersist` keeps
/// it alive deliberately, so restarting sshw reattaches instantly; teardown is
/// an explicit user action ([`Master::disconnect`]).
#[derive(Debug, Clone)]
pub struct Master {
    host: String,
    control_path: PathBuf,
    state: ConnState,
}

impl Master {
    /// Prepare a master for `host`. Does not connect.
    pub fn new(host: impl Into<String>) -> Self {
        let host = host.into();
        let control_path = control_path(&host);
        Master {
            host,
            control_path,
            state: ConnState::Disconnected,
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn control_path(&self) -> &Path {
        &self.control_path
    }

    pub fn state(&self) -> &ConnState {
        &self.state
    }

    /// Open the master, or adopt one that is already running.
    ///
    /// Adopting matters: `ControlPersist` means a master from a previous sshw
    /// run is very likely still up, and starting a second one for the same
    /// socket fails with "ControlSocket … already exists".
    pub fn connect(&mut self) -> Result<()> {
        self.state = ConnState::Connecting;
        if let Err(err) = ensure_control_dir() {
            let reason = format!("{err:#}");
            self.state = ConnState::Failed { reason };
            return Err(err);
        }
        if check(&self.host) {
            self.state = ConnState::Connected;
            return Ok(());
        }

        let argv = connect_argv(&self.host);
        let output: Output = match run(&argv) {
            Ok(output) => output,
            Err(err) => {
                self.state = ConnState::Failed {
                    reason: format!("{err:#}"),
                };
                return Err(err);
            }
        };

        // `-f` forks the master into the background once authentication has
        // completed, so a zero exit here means we are genuinely connected.
        if output.ok() {
            self.state = ConnState::Connected;
            return Ok(());
        }

        let reason = if output.stderr.trim().is_empty() {
            format!("ssh exited with {:?}", output.status)
        } else {
            output.stderr.trim().to_string()
        };
        self.state = ConnState::Failed {
            reason: reason.clone(),
        };
        anyhow::bail!("connecting to {}: {reason}", self.host)
    }

    /// `ssh -O check` — is the master actually alive right now?
    pub fn check(&self) -> bool {
        check(&self.host)
    }

    /// Re-check and update the cached state. A master can die under us (host
    /// rebooted, `ControlPersist` expired), and the sidebar must not keep
    /// claiming otherwise.
    pub fn refresh(&mut self) -> &ConnState {
        // A failure reason is more useful to the user than "Disconnected", so
        // it survives until the next connect attempt.
        if self.check() {
            self.state = ConnState::Connected;
        } else if !matches!(self.state, ConnState::Failed { .. }) {
            self.state = ConnState::Disconnected;
        }
        &self.state
    }

    /// `ssh -O exit` — close the master and every channel on it.
    pub fn disconnect(&mut self) -> Result<()> {
        let result = disconnect(&self.host);
        self.state = ConnState::Disconnected;
        result
    }

    /// Run a command on the host over this master.
    pub fn exec(&self, argv: &[&str]) -> Result<Output> {
        exec(&self.host, argv)
    }

    /// The argv `sshw-term` should spawn on a pty for an interactive pane.
    pub fn ssh_argv(&self, argv: &[&str]) -> Vec<String> {
        ssh_argv(&self.host, argv)
    }
}

/// Where control sockets live: `$XDG_RUNTIME_DIR/sshw`, falling back to the
/// temp dir with the user's name appended so two users cannot collide on a
/// shared machine.
pub fn control_dir() -> PathBuf {
    if let Some(dirs) = directories::BaseDirs::new()
        && let Some(runtime) = dirs.runtime_dir()
    {
        return runtime.join("sshw");
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "sshw".to_string());
    std::env::temp_dir().join(format!("sshw-{}", sanitize(&user)))
}

/// Create the control directory 0700 if needed.
///
/// The mode is not cosmetic: anyone who can write to a control socket can open
/// channels on an authenticated connection, so a world-writable directory here
/// would be a genuine hole.
pub fn ensure_control_dir() -> Result<PathBuf> {
    let dir = control_dir();
    fs::create_dir_all(&dir)
        .with_context(|| format!("creating control directory {}", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("securing control directory {}", dir.display()))?;
    Ok(dir)
}

/// The control socket path for `host`.
///
/// The alias is sanitised because it goes into a filename, and kept short
/// because a unix socket path is limited to about 100 bytes — a long alias
/// under a long `$XDG_RUNTIME_DIR` really can overflow it, and ssh's error for
/// that is obscure.
pub fn control_path(host: &str) -> PathBuf {
    control_dir().join(format!("{}.sock", sanitize(host)))
}

fn sanitize(host: &str) -> String {
    let mut out: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    out.truncate(48);
    out
}

/// argv for opening the master.
pub fn connect_argv(host: &str) -> Vec<String> {
    let mut argv = vec!["ssh".to_string(), "-M".into(), "-N".into(), "-f".into()];
    argv.push("-o".into());
    argv.push(format!("ControlPath={}", control_path(host).display()));
    argv.push("-o".into());
    argv.push(format!("ControlPersist={CONTROL_PERSIST}"));
    argv.push("-o".into());
    argv.push("BatchMode=yes".into());
    argv.push("-o".into());
    argv.push(format!("ConnectTimeout={CONNECT_TIMEOUT}"));
    argv.push(host.to_string());
    argv
}

/// argv for a `-O` control command (`check`, `exit`, …).
pub fn control_argv(host: &str, request: &str) -> Vec<String> {
    vec![
        "ssh".to_string(),
        "-O".into(),
        request.into(),
        "-o".into(),
        format!("ControlPath={}", control_path(host).display()),
        host.to_string(),
    ]
}

/// argv for running `argv` on `host` over the shared master.
///
/// The first element is the `ssh` binary, so this can be handed straight to
/// `Command` or to `sshw-term`'s pty spawner. An empty `argv` yields an
/// interactive login shell.
///
/// The remote command is shell-quoted into a single word, because `ssh` joins
/// its arguments with spaces and the *remote login shell* re-splits the result:
/// passing a path with a space unquoted would silently run the wrong command.
pub fn ssh_argv(host: &str, argv: &[&str]) -> Vec<String> {
    build_argv(host, argv, false, false)
}

/// Like [`ssh_argv`], but forces a remote tty (`-tt`).
///
/// Needed for a full-screen remote program such as Yazi: with a command given,
/// `ssh` allocates no pty by default, and Yazi on a pipe refuses to start.
/// Doubling the flag forces allocation even when our own stdin is not a tty,
/// which it is not when `sshw-term` drives the pty from a thread.
pub fn ssh_argv_tty(host: &str, argv: &[&str]) -> Vec<String> {
    build_argv(host, argv, true, false)
}

fn build_argv(host: &str, argv: &[&str], tty: bool, batch: bool) -> Vec<String> {
    let mut out = vec!["ssh".to_string()];
    if tty {
        out.push("-tt".into());
    }
    out.push("-o".into());
    out.push(format!("ControlPath={}", control_path(host).display()));
    // Never promote this process to master; that is `connect`'s job alone.
    out.push("-o".into());
    out.push("ControlMaster=no".into());
    if batch {
        out.push("-o".into());
        out.push("BatchMode=yes".into());
    }
    out.push(host.to_string());
    if !argv.is_empty() {
        out.push("--".into());
        out.push(
            argv.iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    out
}

/// Run a command on `host` and collect its output.
pub fn exec(host: &str, argv: &[&str]) -> Result<Output> {
    run(&build_argv(host, argv, false, true))
}

/// `ssh -O check`: true when the master is up and answering.
pub fn check(host: &str) -> bool {
    if !control_path(host).exists() {
        // Cheap and avoids ssh writing "No such file or directory" to stderr
        // on every sidebar refresh.
        return false;
    }
    run(&control_argv(host, "check"))
        .map(|o| o.ok())
        .unwrap_or(false)
}

/// `ssh -O exit`: tear the master down.
pub fn disconnect(host: &str) -> Result<()> {
    if !control_path(host).exists() {
        return Ok(()); // Already gone; that is the state the caller wanted.
    }
    let output = run(&control_argv(host, "exit"))?;
    if output.ok() {
        return Ok(());
    }
    // A master that expired between the check and now is not an error either.
    let stderr = output.stderr.to_ascii_lowercase();
    if stderr.contains("no such file") || stderr.contains("connection refused") {
        return Ok(());
    }
    anyhow::bail!("closing master for {host}: {}", output.stderr.trim())
}

fn run(argv: &[String]) -> Result<Output> {
    let raw = Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .with_context(|| format!("running {}", argv.join(" ")))?;
    Ok(Output::from(raw))
}

/// Wrap one argument so a POSIX shell reproduces it byte for byte.
fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '/' | ':' | ',' | '@' | '+' | '=')
        })
    {
        return arg.to_string();
    }
    // A single-quoted string ends, gets an escaped quote, and starts again.
    format!("'{}'", arg.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_argv_matches_the_contract() {
        let argv = connect_argv("lo-test");
        assert_eq!(argv[0], "ssh");
        assert!(argv.contains(&"-M".to_string()));
        assert!(argv.contains(&"-N".to_string()));
        assert!(argv.contains(&"-f".to_string()));
        assert!(argv.contains(&"ControlPersist=10m".to_string()));
        assert!(argv.contains(&"BatchMode=yes".to_string()));
        assert_eq!(argv.last().unwrap(), "lo-test");
        assert!(argv.iter().any(|a| a.starts_with("ControlPath=")));
    }

    #[test]
    fn control_commands_are_check_and_exit() {
        assert_eq!(control_argv("h", "check")[1..3], ["-O", "check"]);
        assert_eq!(control_argv("h", "exit")[1..3], ["-O", "exit"]);
    }

    #[test]
    fn remote_command_is_one_quoted_word_after_a_dashdash() {
        let argv = ssh_argv("lo-test", &["ya", "sub", "cd,hover"]);
        assert_eq!(argv[0], "ssh");
        let dashdash = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(argv[dashdash - 1], "lo-test");
        assert_eq!(argv[dashdash + 1], "ya sub cd,hover");
        assert_eq!(argv.len(), dashdash + 2);
    }

    #[test]
    fn no_command_means_an_interactive_shell() {
        let argv = ssh_argv("lo-test", &[]);
        assert_eq!(argv.last().unwrap(), "lo-test");
        assert!(!argv.contains(&"--".to_string()));
    }

    #[test]
    fn tty_variant_forces_pty_allocation() {
        let argv = ssh_argv_tty("lo-test", &["yazi"]);
        assert_eq!(argv[1], "-tt");
    }

    #[test]
    fn exec_argv_is_batch_but_interactive_argv_is_not() {
        // A password prompt behind the TUI is a hang, so scripted commands are
        // BatchMode; a pane the user can actually type into is not.
        assert!(build_argv("h", &["true"], false, true).contains(&"BatchMode=yes".to_string()));
        assert!(!ssh_argv("h", &["true"]).contains(&"BatchMode=yes".to_string()));
    }

    #[test]
    fn never_promotes_itself_to_master() {
        assert!(ssh_argv("h", &[]).contains(&"ControlMaster=no".to_string()));
    }

    #[test]
    fn quoting_survives_hostile_paths() {
        assert_eq!(shell_quote("/tmp/plain"), "/tmp/plain");
        assert_eq!(shell_quote("cd,hover"), "cd,hover");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
        let argv = ssh_argv("h", &["ya", "emit-to", "1", "cd", "/tmp/my dir"]);
        assert_eq!(argv.last().unwrap(), "ya emit-to 1 cd '/tmp/my dir'");
    }

    #[test]
    fn socket_paths_are_filesystem_safe_and_short() {
        let path = control_path("user@host:2222/../evil");
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!name.contains('/'));
        assert_eq!(name, "user_host_2222_.._evil.sock");
        assert!(control_path(&"x".repeat(200)).file_name().unwrap().len() <= 53);
    }

    #[test]
    fn failure_headline_is_the_line_that_matters() {
        let state = ConnState::Failed {
            reason: "banner text\nPermission denied (publickey).\n".to_string(),
        };
        assert_eq!(state.headline(), Some("Permission denied (publickey)."));
        assert!(!state.is_connected());
        assert_eq!(ConnState::Connected.headline(), None);
    }

    #[test]
    fn control_dir_is_created_private() {
        let dir = ensure_control_dir().unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn checking_an_unknown_host_is_false_not_a_panic() {
        assert!(!check("sshw-no-such-host-ever"));
        // And tearing down something that was never up is a no-op success.
        disconnect("sshw-no-such-host-ever").unwrap();
    }
}
