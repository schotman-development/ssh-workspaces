//! Integration tests against a real SSH host.
//!
//! These talk to `lo-test` (127.0.0.1, key auth) — a genuine SSH round trip,
//! not a mock, because every interesting bug in this crate lives in the gap
//! between what we think `ssh` and `ya` do and what they actually do.
//!
//! They **skip**, not fail, when that host is not reachable, so a checkout on
//! any other machine still passes. Run them here with:
//!
//! ```text
//! cargo test -p sshw-ssh -- --nocapture
//! ```

use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sshw_ssh::events::{EventKind, SubMessage, YaziSub, YaziTracker};
use sshw_ssh::{Master, master, probe};

const HOST: &str = "lo-test";

/// Every test here drives the same control socket, and one test's
/// `disconnect()` would pull the master out from under another's `exec()`.
/// Cargo runs tests in parallel, so they take turns explicitly.
static SERIAL: Mutex<()> = Mutex::new(());

/// Can we reach the fixture host at all, without a password prompt?
fn host_available() -> bool {
    Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ControlMaster=no",
            HOST,
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

macro_rules! require_host {
    () => {
        if !host_available() {
            eprintln!("skipping: `ssh {HOST}` is not usable on this machine");
            return;
        }
    };
}

#[test]
fn master_lifecycle_exec_reuse_and_probe() {
    require_host!();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());

    let mut ssh = Master::new(HOST);
    assert_eq!(ssh.state(), &sshw_ssh::ConnState::Disconnected);

    ssh.connect()
        .unwrap_or_else(|e| panic!("connect failed: {e:#}"));
    assert!(ssh.state().is_connected(), "state after connect");

    // The socket must exist, and it must be somewhere private.
    assert!(
        ssh.control_path().exists(),
        "control socket was not created"
    );
    assert!(ssh.check(), "ssh -O check should report the master alive");

    // Two commands over the master. The first may still pay for the socket
    // handshake; the second is pure multiplexing and must be quick — this is
    // the property that makes opening panes feel instant.
    let first = Instant::now();
    let out = ssh.exec(&["echo", "one"]).unwrap();
    let first = first.elapsed();
    assert!(out.ok(), "first exec failed: {}", out.stderr);
    assert_eq!(out.trimmed(), "one");

    let second = Instant::now();
    let out = ssh.exec(&["echo", "two"]).unwrap();
    let second = second.elapsed();
    assert_eq!(out.trimmed(), "two");
    eprintln!("exec over master: first {first:?}, second {second:?}");
    assert!(
        second < Duration::from_secs(1),
        "second exec took {second:?}; the master is not being reused"
    );

    // Quoting survives the remote shell.
    let out = ssh.exec(&["printf", "%s", "a b'c"]).unwrap();
    assert_eq!(out.stdout, "a b'c");

    // Failures come back as failures, with the remote's own stderr.
    let out = ssh.exec(&["sh", "-c", "echo boom >&2; exit 3"]).unwrap();
    assert_eq!(out.status, Some(3));
    assert_eq!(out.stderr.trim(), "boom");

    // The probe: remote $HOME is the value Fresh's ssh:// URLs are built from.
    let caps = probe::probe(HOST).unwrap_or_else(|e| panic!("probe failed: {e:#}"));
    eprintln!("caps: {caps:?}");
    assert!(
        caps.home.starts_with('/'),
        "remote $HOME must be absolute, got {:?}",
        caps.home
    );
    let echoed = ssh.exec(&["sh", "-c", "printf %s \"$HOME\""]).unwrap();
    assert_eq!(caps.home, echoed.stdout);
    assert!(caps.shell.starts_with('/'), "login shell {:?}", caps.shell);
    assert!(!caps.os.is_empty(), "uname -s produced nothing");
    // Not asserted as present — a host without Yazi is supported — but if it
    // is there, we must have found an absolute path despite sshd's bare PATH.
    if let Some(ya) = &caps.ya {
        assert!(ya.starts_with('/'), "ya path {ya:?} is not absolute");
    }

    // The cache must not re-probe.
    let cache = probe::ProbeCache::new();
    assert!(cache.peek(HOST).is_none());
    assert_eq!(cache.get(HOST).unwrap(), caps);
    assert!(cache.peek(HOST).is_some());

    ssh.disconnect().unwrap();
    assert!(!ssh.check(), "master should be gone after -O exit");
    assert!(!ssh.control_path().exists(), "socket should be removed");
    // Tearing down twice is a no-op, not an error.
    ssh.disconnect().unwrap();
}

#[test]
fn connecting_to_a_dead_host_reports_ssh_s_own_error() {
    require_host!();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());

    // An alias in nobody's ssh_config: ssh fails fast, and whatever it says
    // about why is the only thing the user can act on, so it must survive the
    // trip into ConnState rather than becoming a generic "connection failed".
    let mut ssh = Master::new("sshw-nonexistent-fixture");
    let err = ssh.connect().unwrap_err();
    eprintln!("connect error: {err:#}");
    match ssh.state() {
        sshw_ssh::ConnState::Failed { reason } => {
            assert!(!reason.trim().is_empty(), "ssh's stderr was swallowed");
            assert!(ssh.state().headline().is_some());
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

/// The `pgrep`/`pkill` pattern for one test Yazi.
///
/// Two traps, both hit while writing this: a pattern starting with `-` is
/// parsed by `pgrep` as an option, and a plain pattern also matches the very
/// `ssh … pgrep …` command line carrying it. Bracketing the first character is
/// the standard defence against the self-match.
fn pattern(id: u64) -> String {
    format!("[c]lient-id {id}")
}

/// A Yazi started on the remote host, killed however this test ends.
struct RemoteYazi {
    id: u64,
    local: Child,
}

impl RemoteYazi {
    /// Start Yazi on the host under a pty.
    ///
    /// `-tt` is what makes this possible: with a command given, ssh allocates
    /// no remote pty by default and Yazi refuses to start on a pipe. Our own
    /// stdin is `/dev/null` here, which is why the flag has to be doubled.
    fn start(yazi: &str, id: u64) -> Self {
        let remote = format!("TERM=xterm-256color exec {yazi} --client-id {id}");
        let argv = master::ssh_argv_tty(HOST, &["sh", "-c", &remote]);
        let local = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning remote yazi");
        RemoteYazi { id, local }
    }

    fn is_running(&self) -> bool {
        master::exec(HOST, &["pgrep", "-f", &pattern(self.id)])
            .map(|o| o.ok())
            .unwrap_or(false)
    }
}

impl Drop for RemoteYazi {
    fn drop(&mut self) {
        let _ = master::exec(HOST, &["pkill", "-f", &pattern(self.id)]);
        let _ = self.local.kill();
        let _ = self.local.wait();
    }
}

fn wait_for(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

#[test]
fn yazi_events_reach_the_tracker() {
    require_host!();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());

    let mut ssh = Master::new(HOST);
    ssh.connect().unwrap();
    let caps = probe::probe(HOST).unwrap();
    let (Some(yazi_bin), Some(ya_bin)) = (caps.yazi.clone(), caps.ya.clone()) else {
        eprintln!("skipping: {HOST} has no yazi/ya installed");
        return;
    };

    // An empty directory, so the hover after the cd is `url: null` — the case
    // the parser and the tracker both have to get right.
    let dir = format!("{}/sshw-it-{}", caps.home, std::process::id());
    ssh.exec(&["mkdir", "-p", &dir])
        .unwrap()
        .into_result()
        .unwrap();

    let yazi = RemoteYazi::start(&yazi_bin, 42_424_242);
    assert!(
        wait_for(Duration::from_secs(15), || yazi.is_running()),
        "remote yazi never started"
    );

    let (_sub, rx) = YaziSub::spawn(HOST, &ya_bin, sshw_ssh::events::DEFAULT_KINDS);
    let mut tracker = YaziTracker::new();
    let mut saw_up = false;
    let mut last_down = None;

    // The subscription may lose a race with `ya sub` starting up, so the cd is
    // re-sent until it lands. `emit-to` is idempotent.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut arrived = false;
    while Instant::now() < deadline && !arrived {
        let _ = sshw_ssh::events::emit_cd(HOST, &ya_bin, yazi.id, &dir);
        let slice = Instant::now() + Duration::from_millis(500);
        while Instant::now() < slice {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(SubMessage::Up) => saw_up = true,
                Ok(SubMessage::Event(event)) => {
                    eprintln!("event: {event:?}");
                    assert_eq!(event.sender, yazi.id, "sender is the --client-id");
                    let is_target_cd =
                        event.kind == EventKind::Cd && event.url.as_deref() == Some(dir.as_str());
                    tracker.apply(&event);
                    arrived |= is_target_cd;
                }
                Ok(SubMessage::Down { reason, retry_in }) => {
                    eprintln!("subscription down ({reason}), retrying in {retry_in:?}");
                    last_down = Some(reason);
                }
                Err(_) => {}
            }
        }
    }

    assert!(
        arrived,
        "no cd event for {dir} arrived; last failure was {last_down:?}"
    );
    assert!(saw_up, "the stream never reported itself up");

    // What the whole product is for: with zero further round trips, sshw knows
    // where that Yazi is, and can hand Fresh a well-formed ssh:// URL.
    assert_eq!(tracker.cwd(), Some(dir.as_str()));
    assert_eq!(tracker.clients(), vec![yazi.id]);
    // The directory is empty, so nothing is hovered and the target is the
    // directory itself.
    assert_eq!(tracker.target(), Some(dir.as_str()));
    assert_eq!(
        caps.fresh_url(HOST, tracker.target().unwrap()).unwrap(),
        format!("ssh://{HOST}{dir}")
    );

    drop(yazi);
    let _ = ssh.exec(&["rmdir", &dir]);
    ssh.disconnect().unwrap();
}
