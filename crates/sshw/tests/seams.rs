//! Does the tri-crate split actually compose?
//!
//! `sshw-proto` describes *what* a pane is, `sshw-ssh` knows *how* to reach the
//! host, and `sshw-term` runs the process. Nothing in the three crates depends
//! on the other two, which is the right shape — but it also means no compiler
//! error would ever catch a mismatch between them. The app crate is the first
//! place all three meet, so the joins are pinned here.
//!
//! Every assertion below is a join the app will make on its hottest paths:
//! turning a `PaneKind` into an argv, an argv into a PTY, and a `ya sub` line
//! into the `ssh://` URL Fresh is handed. The Yazi/Fresh handoff in particular
//! must stay a pure local lookup — see `docs/cli-contracts.md`.

use std::process::Command;
use std::time::{Duration, Instant};

use sshw_proto::{Direction, Layout, PaneId, PaneKind, RemoteUrl, Session};
use sshw_ssh::{HostCaps, YaziTracker, events, master, probe};
use sshw_term::{PtyCommand, PtySession, PtySize};

const HOST: &str = "lo-test";

/// The fixture host may not exist on someone else's machine; skip rather than
/// fail, the same way the sibling crates' own integration tests do.
fn host_is_up() -> bool {
    Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            HOST,
            "true",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

macro_rules! require_host {
    () => {
        if !host_is_up() {
            println!("skipping: `ssh {HOST}` is not usable here");
            return;
        }
    };
}

/// The one conversion the app cannot avoid: `sshw-ssh` hands out a whole argv
/// including `argv[0]`, `sshw-term` wants a program plus arguments.
fn pty_command(argv: &[String]) -> PtyCommand {
    let (program, args) = argv.split_first().expect("argv is never empty");
    PtyCommand::new(program).args(args)
}

fn wait_for(session: &PtySession, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let text = session.term().contents();
        if text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?}; screen was:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `PaneKind::RemoteShell` -> `master::ssh_argv_tty` -> `PtySession`.
///
/// `-tt` is not decoration: without a remote pty the child gets `TERM=dumb` and
/// Yazi refuses to start at all, so the tty variant is the only correct one for
/// a pane. Asserted here rather than trusted.
#[test]
fn a_remote_shell_pane_composes_into_a_running_pty() {
    require_host!();
    let mut m = master::Master::new(HOST);
    m.connect().expect("connect");

    let caps = probe::probe(HOST).expect("probe");
    assert!(caps.home.starts_with('/'), "probed home {:?}", caps.home);

    let kind = PaneKind::RemoteShell;
    assert!(
        kind.runs_on_host(),
        "a remote shell is charged to the master"
    );

    // What the server will build for this pane kind.
    let argv = master::ssh_argv_tty(
        HOST,
        &[caps.shell.as_str(), "-lc", "printf SEAM-%s .. \"$TERM\""],
    );
    assert_eq!(argv[0], "ssh");
    assert!(argv.iter().any(|a| a == "-tt"), "argv was {argv:?}");

    let session = PtySession::spawn(
        pty_command(&argv),
        PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        },
        200,
    )
    .expect("spawn ssh pane");

    let screen = wait_for(&session, "SEAM-");
    assert!(
        screen.contains("SEAM-xterm-256color"),
        "TERM did not survive the hop; screen was:\n{screen}"
    );
}

/// `PaneKind::Browser` -> `yazi --client-id` -> the `sender` field of `ya sub`.
///
/// `sshw_proto::PaneKind::Browser::client_id` and `sshw_ssh::ClientId` are both
/// bare `u64` and must stay that way: the id the app generates is passed to
/// Yazi on the command line and comes back as text in the event stream, so any
/// narrowing on either side would silently drop events for high ids.
#[test]
fn a_browser_pane_id_survives_the_round_trip_through_the_event_stream() {
    let client_id: sshw_ssh::ClientId = u64::MAX - 7;
    let kind = PaneKind::Browser { client_id };
    assert_eq!(kind.client_id(), Some(client_id));
    assert!(kind.runs_on_host());

    let line = format!("hover,0,{client_id},{{\"tab\":1,\"url\":\"/home/claude/notes/todo.md\"}}");
    let event = events::parse_line(&line).expect("parse");
    assert_eq!(event.sender, client_id, "the pane id must key the tracker");

    let mut tracker = YaziTracker::new();
    tracker.apply(&event);
    assert_eq!(
        tracker.get(client_id, 1).and_then(|t| t.target()),
        Some("/home/claude/notes/todo.md")
    );
}

/// The `prefix+e` path, end to end and with zero round trips:
/// `ya sub` line -> `YaziTracker` -> `RemoteUrl` -> `PaneKind::Editor`.
#[test]
fn the_handoff_turns_a_tracker_target_into_an_editor_pane() {
    let caps = HostCaps {
        home: "/home/claude".into(),
        shell: "/bin/bash".into(),
        os: "Linux".into(),
        yazi: Some("/home/claude/.local/bin/yazi".into()),
        ya: Some("/home/claude/.local/bin/ya".into()),
    };

    let mut tracker = YaziTracker::new();
    for line in [
        r#"cd,0,42,{"tab":0,"url":"/home/claude/repositories/aria"}"#,
        r#"hover,0,42,{"tab":0,"url":"/home/claude/repositories/aria/Cargo.toml"}"#,
    ] {
        tracker.apply(&events::parse_line(line).expect("parse"));
    }

    // No `ssh` runs here. That is the whole point of holding the subscription.
    let target = tracker.target().expect("tracker knows where Yazi is");
    let url = RemoteUrl::resolve_in(HOST, Some(&caps.home), tracker.cwd(), target)
        .expect("build the editor target");

    assert_eq!(
        url.to_string(),
        "ssh://lo-test/home/claude/repositories/aria/Cargo.toml"
    );
    // The two crates' URL builders must not disagree — neither on the answer
    // nor on which inputs have no answer.
    assert_eq!(Some(url.to_string()), caps.fresh_url(HOST, target));
    for bad in ["src/main.rs", "~other/x", "/tmp/a\nb"] {
        assert_eq!(caps.fresh_url(HOST, bad), None, "{bad:?}");
        assert!(
            RemoteUrl::resolve(HOST, Some(&caps.home), bad).is_err(),
            "{bad:?}"
        );
    }

    let kind = PaneKind::Editor { target: url };
    assert!(!kind.runs_on_host(), "fresh runs on this machine");
    assert_eq!(kind.label(), "fresh");

    // And it survives a session save/load, which is where a bad target would
    // become permanent.
    let mut session = Session::new();
    session.open_workspace(HOST, kind.clone());
    let json = session.to_json().expect("save");
    let back = Session::from_json(&json).expect("load");
    assert_eq!(
        back.workspaces[0].tabs[0].panes[0].kind, kind,
        "editor target changed across a session round trip"
    );
    assert!(
        json.contains("ssh://lo-test/home/claude/repositories/aria/Cargo.toml"),
        "session file must store the ssh:// form verbatim: {json}"
    );
}

/// A relative hover with no cwd is the case that used to produce a local file.
#[test]
fn a_handoff_without_a_probed_home_is_refused_rather_than_guessed() {
    // The state right after connect, before the probe answers.
    assert!(RemoteUrl::resolve(HOST, None, "~/notes.md").is_err());
    assert!(RemoteUrl::resolve_in(HOST, None, None, "notes.md").is_err());
    // ...and the scp-style string cannot be smuggled in through a session file.
    assert!("lo-test:/etc/passwd".parse::<RemoteUrl>().is_err());
}

/// The one place the three crates genuinely do not meet.
///
/// `sshw_proto::Event::Output` carries **verbatim child bytes**, on the stated
/// grounds that re-encoding cells would lose the mouse modes, alternate screen
/// and OSC sequences Yazi and Fresh need. But `PtySession`'s reader thread feeds
/// every byte it reads straight into the parser and drops it; there is no tap,
/// no broadcast channel, no callback. So `Event::Output` cannot be filled with
/// what its doc comment promises, and `Request::Attach { replay: true }` has no
/// obvious source either.
///
/// The gap is bridgeable without touching `sshw-term`, because `Term::screen()`
/// is a deliberate escape hatch onto the raw `vt100::Screen`, and vt100 0.16 can
/// re-emit its own state. This test pins that bridge, since it is the thing a
/// server split would rest on — and pins its one real limitation: what comes out
/// is the emulator's *model* of the screen, not the child's byte stream.
#[test]
fn pane_output_can_only_be_reconstructed_from_the_parser_not_tapped() {
    use sshw_term::vt100;

    let mut origin = sshw_term::Term::new(6, 20, 50);
    // Alternate screen + SGR mouse reporting + bracketed paste: exactly the
    // modes proto's comment says a cell re-encode would lose.
    origin.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[31mhello\x1b[0m");
    assert!(origin.alternate_screen() && origin.bracketed_paste());

    // What a server would put in Event::Output for a fresh attach.
    let replay = origin.screen().state_formatted();

    let mut client = sshw_term::Term::new(6, 20, 50);
    client.process(&replay);

    assert_eq!(client.contents(), origin.contents());
    assert_eq!(
        client.screen().mouse_protocol_mode(),
        vt100::MouseProtocolMode::ButtonMotion,
        "mouse reporting must survive the replay or Yazi loses the mouse"
    );
    assert_eq!(client.bracketed_paste(), origin.bracketed_paste());

    // And the incremental form, which is what a live stream would send.
    let before = origin.screen().clone();
    origin.process(b"\x1b[2;1Hworld");
    let delta = origin.screen().state_diff(&before);
    client.process(&delta);
    assert_eq!(client.contents(), origin.contents());

    // Now the two things a reconstructed stream does NOT carry. Both are
    // asserted rather than described, so that a vt100 upgrade that fixes either
    // one fails here and tells whoever builds the server that it can stop
    // compensating.

    // 1. The alternate screen. `state_formatted` replays the *contents* of the
    //    alt screen but never emits `?1049h`, so the client believes it is on
    //    the normal screen. That matters twice over for a Yazi pane: the pane
    //    would keep our scrollback instead of forwarding the wheel to the
    //    child, and leaving the app would not restore anything. A server must
    //    send the flag itself — `Term::alternate_screen()` is public for
    //    exactly this.
    assert!(origin.alternate_screen());
    assert!(
        !client.alternate_screen(),
        "vt100 now replays ?1049h; drop the manual alt-screen fixup"
    );

    // 2. The window title. It arrives as OSC, which the emulator latches into
    //    callback state rather than into the grid, so no amount of replay
    //    reproduces it — that is what `Event::PaneTitle` is for.
    origin.process(b"\x1b]2;/srv/api\x07");
    assert_eq!(origin.label(), Some("/srv/api"));
    let mut reattached = sshw_term::Term::new(6, 20, 50);
    reattached.process(&origin.screen().state_formatted());
    assert_eq!(
        reattached.label(),
        None,
        "vt100 now replays OSC 2; Event::PaneTitle may be redundant"
    );
}

/// `sshw-proto` and `ratatui` each have their own `Rect`, and the geometry the
/// server computes has to survive the trip into a `ratatui` frame. Field-wise
/// mapping is the whole conversion; this pins that it stays lossless, since a
/// silent transposition would render every pane in the wrong place.
#[test]
fn proto_geometry_maps_onto_ratatui_areas_losslessly() {
    let mut layout = Layout::new(PaneId(1));
    layout.split(PaneId(1), sshw_proto::Dir::Horizontal, PaneId(2));
    layout.split(PaneId(2), sshw_proto::Dir::Vertical, PaneId(3));

    let area = sshw_proto::Rect::new(0, 1, 97, 43);
    for (id, r) in layout.geometry(area) {
        let rat = ratatui::layout::Rect::new(r.x, r.y, r.width, r.height);
        assert_eq!(
            (rat.x, rat.y, rat.width, rat.height),
            (r.x, r.y, r.width, r.height)
        );
        assert!(!r.is_empty(), "pane {id} got no room");
        // The client is the only side that knows this rect, which is why
        // `Request::FocusDir` carries it.
        assert!(
            layout.neighbour(area, id, Direction::Right).is_some() || r.right() == area.right()
        );
    }
}

/// `sshw-ssh` and `sshw-proto` both define `ConnState`, and the app is the only
/// place that can translate. Pinned so a new variant on either side breaks here
/// loudly instead of being flattened into `Disconnected` at runtime.
#[test]
fn the_two_conn_states_translate_without_losing_the_reason() {
    fn to_proto(s: &sshw_ssh::ConnState) -> sshw_proto::ConnState {
        match s {
            sshw_ssh::ConnState::Disconnected => sshw_proto::ConnState::Disconnected,
            sshw_ssh::ConnState::Connecting => sshw_proto::ConnState::Connecting,
            sshw_ssh::ConnState::Connected => sshw_proto::ConnState::Connected,
            // Field names differ (`reason` vs `message`); the text must not be
            // edited on the way through — it is ssh's own stderr.
            sshw_ssh::ConnState::Failed { reason } => sshw_proto::ConnState::Failed {
                message: reason.clone(),
            },
        }
    }

    let failed = sshw_ssh::ConnState::Failed {
        reason: "claude@lo-test: Permission denied (publickey).".into(),
    };
    assert_eq!(
        to_proto(&failed),
        sshw_proto::ConnState::Failed {
            message: "claude@lo-test: Permission denied (publickey).".into()
        }
    );
    assert!(!to_proto(&failed).is_connected());
    assert!(to_proto(&sshw_ssh::ConnState::Connected).is_connected());
}
