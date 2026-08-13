//! End-to-end check that a pane can be an `ssh` session.
//!
//! Every unit test in this crate feeds the parser bytes it made up, or runs a
//! local `/bin/sh`. This one drives the actual shape `sshw` uses: `ssh -tt` on a
//! pty, a remote tty allocated on the far side, and the remote program's output
//! and window title arriving back through our parser. It is a genuine SSH round
//! trip to the `lo-test` host described in `docs/cli-contracts.md`.
//!
//! It is skipped, not failed, where that host is unreachable, so the crate
//! still tests cleanly on a machine without the fixture.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sshw_term::{PtyCommand, PtySession, PtySize};

const HOST: &str = "lo-test";

/// Whether the fixture host answers. Uses `BatchMode` so a misconfigured host
/// fails fast instead of blocking on a password prompt.
fn host_reachable() -> bool {
    Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            HOST,
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn wait_for<T>(timeout: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_ssh_pane_carries_remote_output_and_title() {
    if !host_reachable() {
        eprintln!("skipping: ssh host `{HOST}` is not reachable");
        return;
    }

    // `-tt` forces a remote tty even though our stdin is a pty we own; without
    // it, remote full-screen apps (Yazi) never draw. The remote script sets a
    // window title the way Yazi does, and echoes the TERM it was handed — which
    // is the value `PtyCommand` puts in *our* child's environment and ssh then
    // forwards.
    let session = PtySession::spawn(
        PtyCommand::new("ssh")
            .args(["-tt", "-o", "BatchMode=yes", HOST, "--"])
            .arg(r#"printf '\033]2;sshw-remote\007'; printf 'TERM=%s READY\n' "$TERM"; exit"#),
        PtySize {
            rows: 24,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        },
        200,
    )
    .expect("spawning ssh");

    let contents = wait_for(Duration::from_secs(20), || {
        let contents = session.term().contents();
        contents.contains("READY").then_some(contents)
    })
    .unwrap_or_else(|| {
        panic!(
            "remote output never arrived; screen was {:?}",
            session.term().contents()
        )
    });

    assert!(
        contents.contains("TERM=xterm-256color"),
        "TERM was not forwarded to the remote host: {contents:?}"
    );

    // The pane label comes from the remote program's OSC 2, which is what makes
    // a Yazi pane able to show its remote cwd.
    let title = wait_for(Duration::from_secs(5), || {
        session.term().label().map(str::to_owned)
    });
    assert_eq!(title.as_deref(), Some("sshw-remote"));

    let status = session.wait().expect("waiting for ssh");
    assert!(status.success(), "ssh exited with {status}");
}
