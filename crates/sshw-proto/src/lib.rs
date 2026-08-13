//! The contract between the `sshw` server and the `sshw` client.
//!
//! The server owns everything expensive and stateful: the ControlMaster
//! connection per host, the PTYs, the `ya sub` subscriptions. The client owns
//! only the terminal it draws into. Splitting them this way is what makes
//! detaching work — you can kill the TUI, and the SSH connections, the shells,
//! and the Yazi instances all survive.
//!
//! So this crate is pure data and pure logic: no PTY, no socket, no `ssh`.
//! Everything here can be exercised in a unit test, and both sides link the same
//! definitions so they cannot disagree about the wire.
//!
//! # Shape of the conversation
//!
//! * The client sends [`RequestFrame`]s: a monotonically increasing id plus a
//!   [`Request`].
//! * The server replies with a [`ServerMessage::Reply`] carrying the same id.
//! * Independently, and far more often, the server pushes
//!   [`ServerMessage::Event`]s — pane output, connection changes, layout
//!   changes, toasts. These are not replies to anything, which is why they are
//!   a separate variant rather than an unsolicited response.
//!
//! Framing is newline-delimited JSON; see [`codec`].

pub mod codec;
pub mod layout;
pub mod pane;
pub mod session;

use serde::{Deserialize, Serialize};

pub use codec::{Bytes, CodecError, LineDecoder, from_line, to_line};
pub use layout::{Dir, Direction, Layout, MIN_RATIO, Node, Rect};
pub use pane::{PaneId, PaneKind, PaneState, RemoteUrl, UrlError};
pub use session::{
    ConnState, Extra, Pane, SESSION_VERSION, Session, Tab, TabId, Workspace, WorkspaceId,
};

/// Bumped on any incompatible change to the types below.
///
/// Checked during the [`Request::Hello`] handshake so a stale client attached to
/// a freshly-upgraded background server fails with a sentence instead of a
/// deserialisation error twenty frames later.
pub const PROTOCOL_VERSION: u32 = 1;

/// A client-initiated frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestFrame {
    /// Correlates with [`ReplyFrame::id`]. Unique per connection, not global.
    pub id: u64,
    #[serde(flatten)]
    pub request: Request,
}

impl RequestFrame {
    pub fn new(id: u64, request: Request) -> Self {
        RequestFrame { id, request }
    }
}

/// The server's answer to one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplyFrame {
    pub id: u64,
    #[serde(flatten)]
    pub response: Response,
}

impl ReplyFrame {
    pub fn new(id: u64, response: Response) -> Self {
        ReplyFrame { id, response }
    }
}

/// Everything the server writes down the socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum ServerMessage {
    Reply(ReplyFrame),
    Event(Event),
}

/// What the client asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "req", rename_all = "snake_case")]
pub enum Request {
    /// First frame on every connection. Must be answered before anything else.
    Hello {
        /// Client version string, for the "your client is older than your
        /// server" message.
        client: String,
        protocol: u32,
    },
    /// Full session state. Sent once after `Hello`; after that the client keeps
    /// up via events, and only re-asks if it loses track.
    Snapshot,

    // --- pane I/O -----------------------------------------------------------
    /// Start receiving [`Event::Output`] for a pane, and get its current screen.
    ///
    /// `replay` asks the server to send the pane's scrollback/screen state
    /// first, which is what makes reattaching show a populated terminal rather
    /// than a blank one until the next keystroke.
    Attach {
        pane: PaneId,
        replay: bool,
    },
    Detach {
        pane: PaneId,
    },
    /// Keystrokes for a pane's PTY, verbatim.
    Input {
        pane: PaneId,
        data: Bytes,
    },
    /// The pane's on-screen size changed. The server forwards this as a
    /// `TIOCSWINSZ`, which is how the remote Yazi learns to redraw.
    Resize {
        pane: PaneId,
        cols: u16,
        rows: u16,
    },

    // --- workspaces ---------------------------------------------------------
    /// Open (or focus, if already open) a workspace for an `~/.ssh/config` alias.
    OpenWorkspace {
        host_alias: String,
    },
    CloseWorkspace {
        workspace: WorkspaceId,
    },
    /// Bring up, or tear down, the host's ControlMaster.
    Connect {
        workspace: WorkspaceId,
    },
    Disconnect {
        workspace: WorkspaceId,
    },
    RenameWorkspace {
        workspace: WorkspaceId,
        /// `None` restores the host alias.
        name: Option<String>,
    },

    // --- tabs and panes -----------------------------------------------------
    NewTab {
        kind: PaneKind,
    },
    CloseTab {
        workspace: WorkspaceId,
        tab: TabId,
    },
    /// Split the focused pane and spawn `kind` in the new one.
    Split {
        dir: Dir,
        kind: PaneKind,
    },
    ClosePane {
        pane: PaneId,
    },
    FocusPane {
        pane: PaneId,
    },
    /// Move focus geometrically. `area` is the client's current pane area, since
    /// only the client knows how big its terminal is.
    FocusDir {
        area: Rect,
        dir: Direction,
    },
    CycleFocus {
        forward: bool,
    },
    ToggleZoom,
    /// Move the divider next to the focused pane. `delta` is a fraction of the
    /// split's extent; the server clamps it.
    ResizeSplit {
        dir: Dir,
        delta: f32,
    },

    /// The `prefix+e` handoff: open a Fresh pane on what the given browser pane
    /// is looking at.
    ///
    /// The server already knows that path from its `ya sub cd,hover`
    /// subscription, so this needs no round trip to the host. `hovered` asks for
    /// the highlighted entry rather than the directory itself.
    HandoffToEditor {
        pane: PaneId,
        hovered: bool,
    },
    /// The reverse: point a browser pane at a path (`ya emit-to <id> cd <url>`).
    PointBrowserAt {
        pane: PaneId,
        path: String,
    },

    /// Make a tab current. Tab focus lives on the server because it decides
    /// which panes exist; the client only ever asks.
    SelectTab {
        workspace: WorkspaceId,
        tab: TabId,
    },
    CycleTab {
        forward: bool,
    },
    /// Make a workspace current.
    SelectWorkspace {
        workspace: WorkspaceId,
    },
    CycleWorkspace {
        forward: bool,
    },

    /// Run a `[[keys.command]]` with `kind = "shell"`: detached, no pane, no
    /// output collected. The server runs it because only the server has the
    /// host connection.
    RunDetached {
        command: String,
        on_host: bool,
    },

    /// Detach this client. The server and every pane keep running.
    Bye,
    /// Stop the server and everything it owns.
    Shutdown,
}

/// The server's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rsp", rename_all = "snake_case")]
pub enum Response {
    /// The request succeeded and had nothing to return.
    Ok,
    Hello {
        server: String,
        protocol: u32,
    },
    Snapshot {
        session: Box<Session>,
    },
    /// A request that created something reports what it created, so the client
    /// can focus it without waiting for the layout event.
    Created {
        pane: Option<PaneId>,
        tab: Option<TabId>,
        workspace: Option<WorkspaceId>,
    },
    Error {
        message: String,
    },
}

impl Response {
    pub fn error(message: impl Into<String>) -> Self {
        Response::Error {
            message: message.into(),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Response::Error { .. })
    }
}

/// Severity of a [`Event::Toast`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToastLevel {
    #[default]
    Info,
    Warn,
    Error,
}

/// Unsolicited server→client messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// New bytes from a pane's PTY — the damage stream.
    ///
    /// Raw bytes rather than parsed cells: the client already runs a VT parser
    /// to render, and re-encoding cells here would cost more and lose exactly
    /// the sequences (mouse modes, alternate screen, OSC) that Yazi and Fresh
    /// depend on.
    Output { pane: PaneId, data: Bytes },
    /// The pane's process started, died, or failed to start.
    PaneState { pane: PaneId, state: PaneState },
    /// A pane's title changed — usually because its remote cwd did.
    PaneTitle { pane: PaneId, title: String },
    /// A host's ControlMaster changed state.
    Connection {
        workspace: WorkspaceId,
        state: ConnState,
    },
    /// The pane tree of one tab changed. Sent instead of a full snapshot
    /// because splits are frequent and sessions are not small.
    LayoutChanged {
        workspace: WorkspaceId,
        tab: TabId,
        layout: Layout,
        focused: Option<PaneId>,
        zoomed: Option<PaneId>,
    },
    /// Structure above the tab level changed (workspace opened/closed/renamed,
    /// tab added/removed). Carries the whole session: rare enough that the
    /// bytes do not matter, and it keeps the client from having to reconstruct
    /// invariants.
    SessionChanged { session: Box<Session> },
    /// A browser pane moved, as reported by `ya sub cd,hover`.
    ///
    /// This is the state that makes the editor handoff instant, and the client
    /// shows it live in the sidebar.
    BrowserMoved {
        pane: PaneId,
        /// Absolute remote path of the current directory.
        cwd: String,
        /// Absolute remote path of the highlighted entry, if any.
        hovered: Option<String>,
    },
    /// A line for the status area.
    ///
    /// Used for things the user must not miss but must not be interrupted by —
    /// notably Fresh's first-open SECURITY WARNING modal for a remote project,
    /// which is the user's decision to make and which `sshw` deliberately does
    /// not answer for them.
    Toast { level: ToastLevel, text: String },
    /// The server is going away. Nothing further will arrive.
    Shutdown { reason: String },
}

impl Event {
    /// The pane an event concerns, if it concerns one. Lets a client drop
    /// events for panes it has no widget for without matching on every variant.
    pub fn pane(&self) -> Option<PaneId> {
        match self {
            Event::Output { pane, .. }
            | Event::PaneState { pane, .. }
            | Event::PaneTitle { pane, .. }
            | Event::BrowserMoved { pane, .. } => Some(*pane),
            _ => None,
        }
    }

    /// Whether this is high-frequency PTY traffic. The client coalesces these
    /// between frames instead of redrawing per event.
    pub fn is_output(&self) -> bool {
        matches!(self, Event::Output { .. })
    }

    pub fn toast(level: ToastLevel, text: impl Into<String>) -> Self {
        Event::Toast {
            level,
            text: text.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session() -> Session {
        let mut s = Session::new();
        s.open_workspace(
            "lo-test",
            PaneKind::Browser {
                client_id: 987_654_321,
            },
        );
        s.split_focused(
            Dir::Horizontal,
            PaneKind::Editor {
                target: RemoteUrl::new("lo-test", "/home/claude/repositories/tui-notes").unwrap(),
            },
        );
        s
    }

    fn round_trip<T>(value: &T) -> T
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        let line = to_line(value).unwrap();
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1, "one frame, one newline");
        from_line(line.trim_end()).unwrap()
    }

    #[test]
    fn requests_round_trip() {
        let requests = vec![
            Request::Hello {
                client: "sshw 0.1.0".into(),
                protocol: PROTOCOL_VERSION,
            },
            Request::Snapshot,
            Request::Attach {
                pane: PaneId(3),
                replay: true,
            },
            Request::Detach { pane: PaneId(3) },
            Request::Input {
                pane: PaneId(3),
                // A prefix chord plus raw high bytes: must survive framing.
                data: Bytes::new(vec![0x02, b'e', 0x1b, b'\n', 0xff, 0x00]),
            },
            Request::Resize {
                pane: PaneId(3),
                cols: 200,
                rows: 51,
            },
            Request::OpenWorkspace {
                host_alias: "lo-test".into(),
            },
            Request::Connect {
                workspace: WorkspaceId(1),
            },
            Request::RenameWorkspace {
                workspace: WorkspaceId(1),
                name: Some("prod".into()),
            },
            Request::Split {
                dir: Dir::Vertical,
                kind: PaneKind::RemoteShell,
            },
            Request::FocusDir {
                area: Rect::new(0, 1, 120, 40),
                dir: Direction::Right,
            },
            Request::ResizeSplit {
                dir: Dir::Horizontal,
                delta: -0.05,
            },
            Request::HandoffToEditor {
                pane: PaneId(3),
                hovered: true,
            },
            Request::PointBrowserAt {
                pane: PaneId(3),
                path: "/srv/api".into(),
            },
            Request::ToggleZoom,
            Request::Bye,
            Request::Shutdown,
        ];
        for r in requests {
            let frame = RequestFrame::new(7, r.clone());
            let back: RequestFrame = round_trip(&frame);
            assert_eq!(back, frame);
            assert_eq!(back.request, r);
        }
    }

    #[test]
    fn request_frames_are_flat_on_the_wire() {
        // The id sits beside the tag rather than nesting, which keeps hand
        // debugging with `nc` readable.
        let line = to_line(&RequestFrame::new(9, Request::Snapshot)).unwrap();
        assert_eq!(line, "{\"id\":9,\"req\":\"snapshot\"}\n");
    }

    #[test]
    fn responses_round_trip() {
        let responses = vec![
            Response::Ok,
            Response::Hello {
                server: "sshw 0.1.0".into(),
                protocol: PROTOCOL_VERSION,
            },
            Response::Snapshot {
                session: Box::new(sample_session()),
            },
            Response::Created {
                pane: Some(PaneId(4)),
                tab: None,
                workspace: None,
            },
            Response::error("no such host alias: prod"),
        ];
        for r in responses {
            let frame = ReplyFrame::new(1, r.clone());
            assert_eq!(round_trip(&frame), frame);
        }
        assert!(Response::error("x").is_error());
        assert!(!Response::Ok.is_error());
    }

    #[test]
    fn events_round_trip() {
        let session = sample_session();
        let tab = session.active_tab().unwrap();
        let events = vec![
            Event::Output {
                pane: PaneId(2),
                data: Bytes::new(b"\x1b[2J\x1b[H".to_vec()),
            },
            Event::PaneState {
                pane: PaneId(2),
                state: PaneState::Exited { code: Some(130) },
            },
            Event::PaneTitle {
                pane: PaneId(2),
                title: "~/repositories".into(),
            },
            Event::Connection {
                workspace: WorkspaceId(1),
                state: ConnState::Failed {
                    message: "connection refused".into(),
                },
            },
            Event::LayoutChanged {
                workspace: WorkspaceId(1),
                tab: tab.id,
                layout: tab.layout.clone(),
                focused: tab.focused,
                zoomed: None,
            },
            Event::SessionChanged {
                session: Box::new(session.clone()),
            },
            Event::BrowserMoved {
                pane: PaneId(2),
                cwd: "/home/claude/repositories/tui-notes".into(),
                hovered: Some("/home/claude/repositories/tui-notes/crates".into()),
            },
            Event::toast(ToastLevel::Warn, "fresh will ask you to trust this project"),
            Event::Shutdown {
                reason: "requested".into(),
            },
        ];
        for e in events {
            let msg = ServerMessage::Event(e.clone());
            assert_eq!(round_trip(&msg), msg);
        }
    }

    #[test]
    fn server_messages_are_distinguishable() {
        let reply = ServerMessage::Reply(ReplyFrame::new(1, Response::Ok));
        let event = ServerMessage::Event(Event::toast(ToastLevel::Info, "hi"));
        let a = to_line(&reply).unwrap();
        let b = to_line(&event).unwrap();
        assert_ne!(a, b);
        assert_eq!(round_trip(&reply), reply);
        assert_eq!(round_trip(&event), event);
    }

    #[test]
    fn event_pane_accessor_covers_the_pane_carrying_variants() {
        assert_eq!(
            Event::Output {
                pane: PaneId(5),
                data: Bytes::default()
            }
            .pane(),
            Some(PaneId(5))
        );
        assert_eq!(
            Event::BrowserMoved {
                pane: PaneId(5),
                cwd: "/".into(),
                hovered: None
            }
            .pane(),
            Some(PaneId(5))
        );
        assert_eq!(Event::toast(ToastLevel::Info, "x").pane(), None);
        assert!(
            Event::Output {
                pane: PaneId(5),
                data: Bytes::default()
            }
            .is_output()
        );
    }

    /// A whole session-worth of traffic through one decoder, as the client
    /// actually consumes it.
    #[test]
    fn a_mixed_stream_decodes_in_order() {
        let session = sample_session();
        let stream = vec![
            ServerMessage::Reply(ReplyFrame::new(
                1,
                Response::Hello {
                    server: "sshw".into(),
                    protocol: PROTOCOL_VERSION,
                },
            )),
            ServerMessage::Reply(ReplyFrame::new(
                2,
                Response::Snapshot {
                    session: Box::new(session),
                },
            )),
            ServerMessage::Event(Event::Connection {
                workspace: WorkspaceId(1),
                state: ConnState::Connected,
            }),
            ServerMessage::Event(Event::Output {
                pane: PaneId(3),
                data: Bytes::new((0..=255u8).collect::<Vec<_>>()),
            }),
            ServerMessage::Event(Event::toast(ToastLevel::Info, "connected")),
        ];
        let wire: Vec<u8> = stream
            .iter()
            .flat_map(|m| to_line(m).unwrap().into_bytes())
            .collect();

        let mut dec = LineDecoder::new();
        let mut got = Vec::new();
        // 13 bytes at a time: nothing lines up with a frame boundary.
        for chunk in wire.chunks(13) {
            dec.push(chunk);
            while let Some(m) = dec.next_message::<ServerMessage>() {
                got.push(m.unwrap());
            }
        }
        assert_eq!(got, stream);
    }

    #[test]
    fn a_protocol_mismatch_is_visible_in_the_handshake() {
        let hello = Request::Hello {
            client: "sshw 0.0.1".into(),
            protocol: PROTOCOL_VERSION + 1,
        };
        let back: Request = round_trip(&hello);
        match back {
            Request::Hello { protocol, .. } => assert_ne!(protocol, PROTOCOL_VERSION),
            other => panic!("expected Hello, got {other:?}"),
        }
    }
}
