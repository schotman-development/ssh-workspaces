//! The Yazi event channel — the mechanism the whole product is built on.
//!
//! `ya sub cd,hover` streams every navigation of every Yazi on a host to any
//! process that asks, including one reached over ssh. sshw holds exactly one of
//! those streams per connected host, multiplexed over the existing master, and
//! feeds it into a [`YaziTracker`]. The consequence is the feature: when the
//! user hits `prefix+e`, sshw already knows which directory that Yazi is in and
//! which entry is hovered. No polling, no `ya exec` round trip, no latency —
//! just a hash lookup, and then Fresh opens.
//!
//! Verified line format (`docs/cli-contracts.md`):
//!
//! ```text
//! cd,0,987654321,{"tab":1,"url":"/home/claude/repositories/tui-notes"}
//! hover,0,987654321,{"tab":1,"url":null}
//! ```
//!
//! `kind,receiver,sender,{json}`, where `sender` is the Yazi `--client-id`.
//! Two details this module exists to absorb:
//!
//! - **`url` really can be `null`** — that is Yazi telling us the cursor is on
//!   nothing (an empty directory). It is a state, not a parse failure.
//! - **`ya sub` exits immediately when no Yazi is running**, with
//!   `No running Yazi instance found: Connection refused`. That is the *normal*
//!   state right up until the user's pane finishes starting, so the subscriber
//!   thread treats a dead stream as ordinary and retries with backoff instead
//!   of surfacing an error the user cannot act on.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use rustc_hash::FxHashMap;
use serde::Deserialize;

use crate::master;

/// A Yazi instance id (`yazi --client-id N`).
pub type ClientId = u64;

/// The kinds sshw subscribes to. `cd` gives the directory, `hover` the entry
/// under the cursor; together they are "what is this pane looking at".
pub const DEFAULT_KINDS: &str = "cd,hover";

/// Retry schedule for a dead subscription, in milliseconds. Starts fast
/// because the usual cause is "the Yazi pane has not finished starting yet",
/// and settles slow because the other cause is "this host has no Yazi at all"
/// and we must not hammer it forever.
const BACKOFF_MS: [u64; 6] = [250, 500, 1_000, 2_000, 5_000, 10_000];

/// A stream that survives this long counts as healthy, so the next failure
/// starts the backoff over.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);

/// Granularity at which a sleeping subscriber notices a stop request.
const STOP_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Cd,
    Hover,
    /// Anything else the host publishes. Kept rather than dropped so a future
    /// subscription (`rename`, `bulk`, …) needs no change here.
    Other(String),
}

impl EventKind {
    fn parse(raw: &str) -> Self {
        match raw {
            "cd" => EventKind::Cd,
            "hover" => EventKind::Hover,
            other => EventKind::Other(other.to_string()),
        }
    }
}

/// One line of `ya sub` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YaziEvent {
    pub kind: EventKind,
    /// The publishing Yazi's `--client-id`.
    pub sender: ClientId,
    pub tab: u32,
    /// `None` when Yazi reports `null` — nothing is hovered.
    pub url: Option<String>,
}

/// Why a line could not be understood. Malformed input is never fatal: the
/// stream keeps running and the line is dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventParseError {
    Blank,
    /// Fewer than the four comma-separated fields.
    Truncated,
    /// `sender` was not a number.
    BadSender(String),
    /// The trailing field was not the JSON body we expect.
    BadBody(String),
}

impl std::fmt::Display for EventParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EventParseError::Blank => write!(f, "blank line"),
            EventParseError::Truncated => write!(f, "expected kind,receiver,sender,{{json}}"),
            EventParseError::BadSender(s) => write!(f, "bad client id {s:?}"),
            EventParseError::BadBody(s) => write!(f, "bad body: {s}"),
        }
    }
}

impl std::error::Error for EventParseError {}

#[derive(Deserialize)]
struct Body {
    #[serde(default)]
    tab: u32,
    #[serde(default)]
    url: Option<String>,
}

/// Parse one `ya sub` line.
///
/// Splits only three times: a path may contain commas, so the JSON body must
/// keep whatever is left of the line.
pub fn parse_line(line: &str) -> Result<YaziEvent, EventParseError> {
    let line = line.trim_end_matches(['\n', '\r']).trim();
    if line.is_empty() {
        return Err(EventParseError::Blank);
    }
    let mut fields = line.splitn(4, ',');
    let (Some(kind), Some(_receiver), Some(sender), Some(body)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(EventParseError::Truncated);
    };

    // The receiver is deliberately ignored: `ya sub` only ever shows us
    // broadcasts (receiver 0) plus messages addressed to us, and either way the
    // sender is what identifies the pane.
    let sender: ClientId = sender
        .trim()
        .parse()
        .map_err(|_| EventParseError::BadSender(sender.to_string()))?;

    let body: Body =
        serde_json::from_str(body.trim()).map_err(|e| EventParseError::BadBody(e.to_string()))?;

    Ok(YaziEvent {
        kind: EventKind::parse(kind.trim()),
        sender,
        tab: body.tab,
        // An empty string is as meaningless as null; normalise so callers have
        // one "nothing here" case instead of two.
        url: body.url.filter(|u| !u.is_empty()),
    })
}

/// Where one Yazi tab is pointed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabState {
    /// Last `cd` — the directory the tab is browsing.
    pub cwd: Option<String>,
    /// Last `hover` — the entry under the cursor, if any.
    pub hovered: Option<String>,
}

impl TabState {
    /// What the user means by "this": the hovered entry, else the directory.
    pub fn target(&self) -> Option<&str> {
        self.hovered.as_deref().or(self.cwd.as_deref())
    }
}

/// The live picture of every Yazi on one host.
///
/// This is what makes the handoff free. It is fed from the event channel and
/// read synchronously by the key handler.
#[derive(Debug, Default)]
pub struct YaziTracker {
    tabs: FxHashMap<(ClientId, u32), TabState>,
    /// The (client, tab) that moved most recently — the pane the user is
    /// actually driving, which is the one a keypress means.
    active: Option<(ClientId, u32)>,
}

impl YaziTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record where a Yazi was started, before it has reported anything.
    ///
    /// `ya sub` only publishes *changes*: a freshly opened Yazi that has not
    /// moved emits nothing at all, so the tracker would be empty and the
    /// handoff would refuse until the user pressed an arrow key. sshw chose
    /// that starting directory, so it can say so — and `prefix+e` works on the
    /// very first keypress.
    ///
    /// Never overwrites a real event; the first `cd` replaces this.
    pub fn seed(&mut self, client: ClientId, cwd: impl Into<String>) {
        let entry = self.tabs.entry((client, 1)).or_default();
        if entry.cwd.is_none() {
            entry.cwd = Some(cwd.into());
        }
        self.active.get_or_insert((client, 1));
    }

    /// Fold one event into the picture.
    pub fn apply(&mut self, event: &YaziEvent) {
        let key = (event.sender, event.tab);
        match event.kind {
            EventKind::Cd => {
                let tab = self.tabs.entry(key).or_default();
                tab.cwd = event.url.clone();
                // The old hover belonged to the old directory. Yazi sends a
                // fresh hover immediately, but until it arrives, reporting the
                // previous directory's file would be a wrong file open.
                tab.hovered = None;
            }
            EventKind::Hover => {
                self.tabs.entry(key).or_default().hovered = event.url.clone();
            }
            // Not ours to interpret, and not evidence of user activity.
            EventKind::Other(_) => return,
        }
        self.active = Some(key);
    }

    pub fn get(&self, client: ClientId, tab: u32) -> Option<&TabState> {
        self.tabs.get(&(client, tab))
    }

    /// The most recently active tab.
    pub fn active(&self) -> Option<(ClientId, u32, &TabState)> {
        let (client, tab) = self.active?;
        self.tabs.get(&(client, tab)).map(|s| (client, tab, s))
    }

    /// What Yazi is looking at right now — the answer `prefix+e` needs.
    pub fn target(&self) -> Option<&str> {
        self.active().and_then(|(_, _, state)| state.target())
    }

    /// The active tab's directory, for "open this folder as a project".
    pub fn cwd(&self) -> Option<&str> {
        self.active().and_then(|(_, _, state)| state.cwd.as_deref())
    }

    /// Client ids seen so far, sorted for stable display.
    pub fn clients(&self) -> Vec<ClientId> {
        let mut ids: Vec<ClientId> = self.tabs.keys().map(|(client, _)| *client).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Drop a Yazi that has exited, so its stale paths cannot be handed off.
    pub fn forget(&mut self, client: ClientId) {
        self.tabs.retain(|(c, _), _| *c != client);
        if self.active.is_some_and(|(c, _)| c == client) {
            self.active = None;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// Drain a subscription channel into the tracker, returning how many events
    /// were applied. Non-blocking: safe to call from the render loop.
    pub fn pump(&mut self, rx: &Receiver<SubMessage>) -> usize {
        let mut applied = 0;
        while let Ok(message) = rx.try_recv() {
            if let SubMessage::Event(event) = message {
                self.apply(&event);
                applied += 1;
            }
        }
        applied
    }
}

/// What the subscriber thread reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubMessage {
    /// The stream is live — there is a Yazi running on the host.
    Up,
    Event(YaziEvent),
    /// The stream ended. `reason` is ssh's or `ya`'s own stderr, which for the
    /// common case reads "No running Yazi instance found".
    Down {
        reason: String,
        retry_in: Duration,
    },
}

/// argv for the subscription itself.
///
/// `ya` is invoked by absolute path from [`crate::probe::HostCaps`] because a
/// non-interactive ssh will not find it on `PATH`.
pub fn sub_argv(host: &str, ya: &str, kinds: &str) -> Vec<String> {
    // `-tt` is not about interactivity here, it is about cleanup. Without a
    // remote pty, killing our local `ssh` leaves `ya sub` running on the host
    // forever: it blocks reading Yazi's socket, so it never notices the closed
    // stdout. With a pty, the connection dying tears the pty down and the
    // remote process gets SIGHUP. Every abnormal sshw exit would otherwise leak
    // one subscription per host, and they accumulate silently.
    //
    // The cost is that output now arrives CRLF-terminated; `parse_line` trims
    // both, and `a_line_survives_crlf_and_padding` pins that.
    master::ssh_argv_tty(host, &[ya, "sub", kinds])
}

/// A running `ya sub` subscription.
///
/// Dropping it kills the remote command: an orphaned `ya sub` would sit on the
/// master forever and keep it from expiring.
pub struct YaziSub {
    host: String,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    thread: Option<JoinHandle<()>>,
}

impl YaziSub {
    /// Start subscribing to `kinds` on `host`, restarting with backoff for as
    /// long as this handle lives.
    pub fn spawn(host: &str, ya: &str, kinds: &str) -> (Self, Receiver<SubMessage>) {
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

        let thread = std::thread::Builder::new()
            .name(format!("sshw-ya-sub-{host}"))
            .spawn({
                let argv = sub_argv(host, ya, kinds);
                let stop = Arc::clone(&stop);
                let child = Arc::clone(&child);
                move || supervise(&argv, &tx, &stop, &child)
            })
            .expect("spawning the ya-sub thread");

        (
            YaziSub {
                host: host.to_string(),
                stop,
                child,
                thread: Some(thread),
            },
            rx,
        )
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// Stop subscribing and wait for the thread to finish.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // The thread is parked in a blocking read; killing the ssh gives it an
        // EOF, which is the only way to wake it.
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.kill();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for YaziSub {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawn, read, report, back off, repeat.
fn supervise(
    argv: &[String],
    tx: &Sender<SubMessage>,
    stop: &AtomicBool,
    slot: &Arc<Mutex<Option<Child>>>,
) {
    let mut failures = 0usize;
    while !stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        let reason = match run_once(argv, tx, stop, slot) {
            Ok(reason) => reason,
            Err(err) => format!("{err:#}"),
        };
        if stop.load(Ordering::SeqCst) {
            return;
        }

        // A long-lived stream that finally dies is a new problem, not a
        // continuing one, so its retry starts at the bottom of the schedule.
        if started.elapsed() >= HEALTHY_AFTER {
            failures = 0;
        }
        let retry_in = Duration::from_millis(BACKOFF_MS[failures.min(BACKOFF_MS.len() - 1)]);
        failures += 1;

        if tx.send(SubMessage::Down { reason, retry_in }).is_err() {
            return; // The app is gone.
        }
        sleep_interruptibly(retry_in, stop);
    }
}

/// One attempt. Returns the reason the stream ended.
fn run_once(
    argv: &[String],
    tx: &Sender<SubMessage>,
    stop: &AtomicBool,
    slot: &Arc<Mutex<Option<Child>>>,
) -> Result<String> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        // NOT null. `sub_argv` passes -tt so the remote `ya sub` gets a pty and
        // dies with the connection instead of being orphaned — but ssh with a
        // pty also reads stdin, and /dev/null is instant EOF, which makes ssh
        // close the session immediately. Under a daemonised server (stdin
        // already /dev/null) that silently killed every subscription, and with
        // it the whole Yazi handoff. Holding a pipe open keeps ssh alive;
        // dropping it at stop time is what tears the session down.
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    // Held, not used. The moment this drops, ssh sees EOF on stdin and closes
    // the session — which is precisely how `stop()` tears the subscription down.
    let _keepalive = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    // ssh's own failures ("Permission denied (publickey)") and ya's ("No
    // running Yazi instance found") both arrive here, and both are the only
    // useful thing we can tell the user, so they are collected rather than
    // discarded to /dev/null.
    let stderr_thread = std::thread::spawn(move || {
        let mut collected = Vec::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            collected.push(line);
            // Keep the tail; a wall of debug output helps nobody.
            if collected.len() > 4 {
                collected.remove(0);
            }
        }
        collected.join("; ")
    });

    if let Ok(mut guard) = slot.lock() {
        *guard = Some(child);
    }

    let delivered = pump(BufReader::new(stdout), tx, stop);

    let status = slot
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
        .map(|mut child| child.wait())
        .transpose()?;
    let stderr = stderr_thread.join().unwrap_or_default();

    Ok(if !stderr.trim().is_empty() {
        stderr
    } else if delivered > 0 {
        "subscription ended".to_string()
    } else {
        match status.and_then(|s| s.code()) {
            Some(code) => format!("ya sub exited with {code}"),
            None => "ya sub ended".to_string(),
        }
    })
}

/// Read lines, parse them, forward them. Split out from the process handling so
/// it can be tested against any reader.
fn pump<R: BufRead>(reader: R, tx: &Sender<SubMessage>, stop: &AtomicBool) -> usize {
    let mut delivered = 0usize;
    for line in reader.lines() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(line) = line else {
            break; // The pipe broke; the supervisor will restart us.
        };
        match parse_line(&line) {
            Ok(event) => {
                if delivered == 0 && tx.send(SubMessage::Up).is_err() {
                    return delivered;
                }
                delivered += 1;
                if tx.send(SubMessage::Event(event)).is_err() {
                    return delivered;
                }
            }
            // A line we cannot read is not worth killing the stream over: the
            // next one is probably fine, and a panic here would take the
            // handoff down for the whole session.
            Err(_) => continue,
        }
    }
    delivered
}

fn sleep_interruptibly(total: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        std::thread::sleep(STOP_POLL.min(deadline - Instant::now()));
    }
}

/// argv for pointing a Yazi at a path — the handoff in reverse, so "show me
/// what the editor has open" works too.
pub fn emit_cd_argv(host: &str, ya: &str, client: ClientId, path: &str) -> Vec<String> {
    let client = client.to_string();
    master::ssh_argv(host, &[ya, "emit-to", &client, "cd", path])
}

/// Tell the Yazi with `client` id to change directory.
pub fn emit_cd(host: &str, ya: &str, client: ClientId, path: &str) -> Result<()> {
    let client = client.to_string();
    master::exec(host, &[ya, "emit-to", &client, "cd", path])?.into_result()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn cd(sender: ClientId, tab: u32, url: &str) -> YaziEvent {
        YaziEvent {
            kind: EventKind::Cd,
            sender,
            tab,
            url: Some(url.to_string()),
        }
    }

    fn hover(sender: ClientId, tab: u32, url: Option<&str>) -> YaziEvent {
        YaziEvent {
            kind: EventKind::Hover,
            sender,
            tab,
            url: url.map(str::to_string),
        }
    }

    #[test]
    fn parses_the_verified_cd_line() {
        let event =
            parse_line(r#"cd,0,987654321,{"tab":1,"url":"/home/claude/repositories/tui-notes"}"#)
                .unwrap();
        assert_eq!(
            event,
            cd(987654321, 1, "/home/claude/repositories/tui-notes")
        );
    }

    #[test]
    fn a_null_url_is_a_state_not_a_failure() {
        let event = parse_line(r#"hover,0,987654321,{"tab":1,"url":null}"#).unwrap();
        assert_eq!(event, hover(987654321, 1, None));
    }

    #[test]
    fn paths_containing_commas_survive() {
        let event = parse_line(r#"cd,0,1,{"tab":0,"url":"/tmp/a,b,c"}"#).unwrap();
        assert_eq!(event.url.as_deref(), Some("/tmp/a,b,c"));
    }

    #[test]
    fn unknown_kinds_are_kept_verbatim() {
        let event = parse_line(r#"rename,0,7,{"tab":2,"url":"/tmp/x"}"#).unwrap();
        assert_eq!(event.kind, EventKind::Other("rename".to_string()));
        assert_eq!(event.tab, 2);
    }

    #[test]
    fn missing_fields_default_rather_than_fail() {
        let event = parse_line(r#"cd,0,5,{}"#).unwrap();
        assert_eq!(event.tab, 0);
        assert_eq!(event.url, None);
    }

    #[test]
    fn trailing_carriage_return_and_padding_are_tolerated() {
        let event = parse_line("  cd,0,5,{\"tab\":1,\"url\":\"/tmp\"}  \r\n").unwrap();
        assert_eq!(event, cd(5, 1, "/tmp"));
    }

    #[test]
    fn malformed_lines_are_errors_not_panics() {
        use EventParseError::*;
        assert_eq!(parse_line(""), Err(Blank));
        assert_eq!(parse_line("   \r\n"), Err(Blank));
        assert_eq!(parse_line("cd"), Err(Truncated));
        assert_eq!(parse_line("cd,0,987654321"), Err(Truncated));
        assert!(matches!(parse_line("cd,0,notanid,{}"), Err(BadSender(_))));
        assert!(matches!(parse_line("cd,0,1,not json"), Err(BadBody(_))));
        assert!(matches!(parse_line("cd,0,1,"), Err(BadBody(_))));
        assert!(matches!(parse_line("cd,0,1,[1,2]"), Err(BadBody(_))));
        // Nonsense that happens to have four fields, and a huge client id.
        assert!(parse_line(",,,{}").is_err());
        assert!(parse_line(r#"cd,0,18446744073709551615,{"tab":1}"#).is_ok());
        assert!(matches!(
            parse_line(r#"cd,0,-1,{"tab":1}"#),
            Err(BadSender(_))
        ));
    }

    #[test]
    fn empty_url_normalises_to_none() {
        assert_eq!(
            parse_line(r#"hover,0,1,{"tab":0,"url":""}"#).unwrap().url,
            None
        );
    }

    #[test]
    fn tracker_follows_a_navigation() {
        let mut tracker = YaziTracker::new();
        tracker.apply(&cd(1, 1, "/repos"));
        assert_eq!(tracker.target(), Some("/repos"));
        tracker.apply(&hover(1, 1, Some("/repos/tui-notes")));
        assert_eq!(tracker.target(), Some("/repos/tui-notes"));
        assert_eq!(tracker.cwd(), Some("/repos"));
    }

    #[test]
    fn a_cd_clears_the_previous_directorys_hover() {
        let mut tracker = YaziTracker::new();
        tracker.apply(&cd(1, 1, "/a"));
        tracker.apply(&hover(1, 1, Some("/a/file")));
        tracker.apply(&cd(1, 1, "/b"));
        // Handing /a/file to the editor after moving to /b would open the
        // wrong file, so the stale hover must be gone.
        assert_eq!(tracker.get(1, 1).unwrap().hovered, None);
        assert_eq!(tracker.target(), Some("/b"));
    }

    #[test]
    fn hovering_nothing_falls_back_to_the_directory() {
        let mut tracker = YaziTracker::new();
        tracker.apply(&cd(1, 1, "/empty"));
        tracker.apply(&hover(1, 1, Some("/empty/x")));
        tracker.apply(&hover(1, 1, None));
        assert_eq!(tracker.target(), Some("/empty"));
    }

    #[test]
    fn tabs_and_clients_are_tracked_separately() {
        let mut tracker = YaziTracker::new();
        tracker.apply(&cd(1, 1, "/one"));
        tracker.apply(&cd(1, 2, "/two"));
        tracker.apply(&cd(9, 1, "/nine"));
        assert_eq!(tracker.get(1, 1).unwrap().cwd.as_deref(), Some("/one"));
        assert_eq!(tracker.get(1, 2).unwrap().cwd.as_deref(), Some("/two"));
        assert_eq!(tracker.clients(), vec![1, 9]);
        // The most recent mover is the pane the user is driving.
        assert_eq!(tracker.active().map(|(c, t, _)| (c, t)), Some((9, 1)));
        assert_eq!(tracker.target(), Some("/nine"));
    }

    #[test]
    fn forgetting_a_dead_yazi_clears_its_paths() {
        let mut tracker = YaziTracker::new();
        tracker.apply(&cd(1, 1, "/one"));
        tracker.apply(&cd(9, 1, "/nine"));
        tracker.forget(9);
        assert_eq!(tracker.clients(), vec![1]);
        assert_eq!(tracker.target(), None); // The active pane is gone.
        tracker.forget(1);
        assert!(tracker.is_empty());
    }

    #[test]
    fn unknown_kinds_do_not_move_the_active_pane() {
        let mut tracker = YaziTracker::new();
        tracker.apply(&cd(1, 1, "/one"));
        tracker.apply(&YaziEvent {
            kind: EventKind::Other("bulk".into()),
            sender: 42,
            tab: 0,
            url: Some("/elsewhere".into()),
        });
        assert_eq!(tracker.target(), Some("/one"));
    }

    #[test]
    fn pump_forwards_events_and_skips_garbage() {
        let stream = concat!(
            "cd,0,987654321,{\"tab\":1,\"url\":\"/home/claude\"}\n",
            "garbage that is not an event\n",
            "hover,0,987654321,{\"tab\":1,\"url\":null}\n",
            "\n",
            "hover,0,987654321,{\"tab\":1,\"url\":\"/home/claude/x\"}\n",
        );
        let (tx, rx) = channel();
        let stop = AtomicBool::new(false);
        let delivered = pump(Cursor::new(stream), &tx, &stop);
        drop(tx);
        assert_eq!(delivered, 3);

        let messages: Vec<SubMessage> = rx.iter().collect();
        assert_eq!(messages[0], SubMessage::Up);
        assert_eq!(messages.len(), 4);

        let mut tracker = YaziTracker::new();
        for message in messages {
            if let SubMessage::Event(event) = message {
                tracker.apply(&event);
            }
        }
        assert_eq!(tracker.target(), Some("/home/claude/x"));
    }

    #[test]
    fn pump_stops_when_asked() {
        let stream = "cd,0,1,{\"tab\":1,\"url\":\"/a\"}\ncd,0,1,{\"tab\":1,\"url\":\"/b\"}\n";
        let (tx, _rx) = channel();
        let stop = AtomicBool::new(true);
        assert_eq!(pump(Cursor::new(stream), &tx, &stop), 0);
    }

    #[test]
    fn tracker_pump_drains_a_channel_without_blocking() {
        let (tx, rx) = channel();
        tx.send(SubMessage::Up).unwrap();
        tx.send(SubMessage::Event(cd(1, 1, "/a"))).unwrap();
        tx.send(SubMessage::Down {
            reason: "gone".into(),
            retry_in: Duration::from_millis(250),
        })
        .unwrap();
        let mut tracker = YaziTracker::new();
        assert_eq!(tracker.pump(&rx), 1);
        assert_eq!(tracker.target(), Some("/a"));
        // Empty channel, still non-blocking.
        assert_eq!(tracker.pump(&rx), 0);
    }

    #[test]
    fn a_seeded_browser_answers_before_yazi_has_said_anything() {
        // `ya sub` publishes only changes, so a Yazi that has not moved is
        // invisible. Without seeding, the handoff refuses until the user
        // presses an arrow key — which is not a thing anyone should have to
        // learn.
        let mut tracker = YaziTracker::new();
        tracker.seed(7, "/home/claude/repositories");
        assert_eq!(
            tracker.get(7, 1).unwrap().target(),
            Some("/home/claude/repositories")
        );
    }

    #[test]
    fn a_real_event_replaces_the_seed() {
        let mut tracker = YaziTracker::new();
        tracker.seed(7, "/home/claude");
        tracker.apply(&YaziEvent {
            kind: EventKind::Cd,
            sender: 7,
            tab: 1,
            url: Some("/srv/api".to_string()),
        });
        assert_eq!(tracker.get(7, 1).unwrap().cwd.as_deref(), Some("/srv/api"));
    }

    #[test]
    fn seeding_twice_does_not_clobber_a_real_position() {
        let mut tracker = YaziTracker::new();
        tracker.seed(7, "/home/claude");
        tracker.apply(&YaziEvent {
            kind: EventKind::Cd,
            sender: 7,
            tab: 1,
            url: Some("/srv/api".to_string()),
        });
        tracker.seed(7, "/home/claude");
        assert_eq!(tracker.get(7, 1).unwrap().cwd.as_deref(), Some("/srv/api"));
    }

    #[test]
    fn subscription_argv_uses_the_absolute_ya_path() {
        let argv = sub_argv("lo-test", "/home/claude/.local/bin/ya", DEFAULT_KINDS);
        assert_eq!(argv[0], "ssh");
        assert_eq!(
            argv.last().unwrap(),
            "/home/claude/.local/bin/ya sub cd,hover"
        );
    }

    #[test]
    fn subscription_forces_a_remote_tty_so_it_cannot_be_orphaned() {
        // Not cosmetic: without -tt, `ya sub` blocks on Yazi's socket and never
        // notices our closed stdout, so every abnormal sshw exit leaves one
        // running on the host forever.
        let argv = sub_argv("lo-test", "ya", DEFAULT_KINDS);
        assert!(argv.contains(&"-tt".to_string()), "{argv:?}");
    }

    #[test]
    fn emit_argv_addresses_one_client() {
        let argv = emit_cd_argv("lo-test", "ya", 987654321, "/tmp/a b");
        assert_eq!(argv.last().unwrap(), "ya emit-to 987654321 cd '/tmp/a b'");
    }

    #[test]
    fn backoff_is_bounded_and_monotonic() {
        assert!(BACKOFF_MS.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(*BACKOFF_MS.last().unwrap(), 10_000);
    }
}
