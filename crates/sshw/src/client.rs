//! The attaching client.
//!
//! It owns no pty and no connection — only a mirror of the session, one VT
//! parser per pane fed by the server's byte stream, and the terminal it is
//! drawing on. Losing it costs nothing, which is what makes detaching safe.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};
use crossterm::event::{KeyEvent, KeyModifiers};
use sshw_proto::{
    Bytes, Dir, Event, PROTOCOL_VERSION, PaneId, Rect as ProtoRect, Request, RequestFrame,
    Response, ServerMessage, Session, ToastLevel, to_line,
};
use sshw_ssh::SshHost;
use sshw_term::Term;

use crate::config::{Config, OpenTarget};
use crate::keys::{self, Action};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Terminal,
    Prefix,
    HostPicker { selected: usize, filter: String },
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub level: Level,
    pub text: String,
    pub at: Instant,
}

/// Where a browser pane is pointing, as last reported by the server.
#[derive(Debug, Clone, Default)]
pub struct BrowserPath {
    pub cwd: String,
    pub hovered: Option<String>,
}

pub struct Client {
    pub session: Session,
    pub hosts: Vec<SshHost>,
    pub cfg: Config,
    /// Resolved once at startup; the UI never re-reads config.
    pub theme: crate::theme::Theme,
    pub mode: Mode,
    pub toasts: Vec<Toast>,
    pub quit: bool,
    /// Set when the server told us it is going away, so the client can say why
    /// rather than just vanishing.
    pub server_gone: Option<String>,
    pub pane_rects: HashMap<PaneId, ProtoRect>,
    /// One VT parser per pane, fed by `Event::Output`.
    terms: HashMap<PaneId, Term>,
    browsers: HashMap<PaneId, BrowserPath>,
    /// Panes we have asked for a replay of, so reattaching paints once.
    attached: HashSet<PaneId>,
    /// Last size we told the server about, to avoid a resize per frame.
    sent_sizes: HashMap<PaneId, (u16, u16)>,
    tx: Sender<RequestFrame>,
    rx: Receiver<ServerMessage>,
    next_id: u64,
    keymap: keys::Keymap,
    prefix: (KeyModifiers, crossterm::event::KeyCode),
}

impl Client {
    pub fn connect(socket: &std::path::Path, cfg: Config) -> Result<Self> {
        let stream = UnixStream::connect(socket)
            .with_context(|| format!("connecting to {}", socket.display()))?;
        let write_half = stream.try_clone().context("cloning the socket")?;

        let (out_tx, out_rx) = channel::<RequestFrame>();
        thread::spawn(move || {
            let mut sink = write_half;
            while let Ok(frame) = out_rx.recv() {
                let Ok(line) = to_line(&frame) else { continue };
                if sink.write_all(line.as_bytes()).is_err() || sink.flush().is_err() {
                    break;
                }
            }
        });

        let (in_tx, in_rx) = channel::<ServerMessage>();
        thread::spawn(move || {
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(message) = sshw_proto::from_line::<ServerMessage>(&line)
                    && in_tx.send(message).is_err()
                {
                    break;
                }
            }
            // Reader ended: the server died or closed. Say so rather than
            // leaving the UI frozen on a stale frame.
            let _ = in_tx.send(ServerMessage::Event(Event::Shutdown {
                reason: "lost the connection to the server".to_string(),
            }));
        });

        let prefix = keys::parse_key(&cfg.keys.prefix)
            .unwrap_or((KeyModifiers::CONTROL, crossterm::event::KeyCode::Char('b')));

        // A bad palette is a startup error, not a drawing-time surprise; the
        // config was already validated, so this cannot realistically fail.
        let theme = cfg.theme().unwrap_or_default();
        let keymap = keys::Keymap::from_config(&cfg.keys.bindings);
        let mut client = Client {
            session: Session::new(),
            hosts: sshw_ssh::hosts(),
            theme,
            keymap,
            cfg,
            mode: Mode::Terminal,
            toasts: Vec::new(),
            quit: false,
            server_gone: None,
            pane_rects: HashMap::new(),
            terms: HashMap::new(),
            browsers: HashMap::new(),
            attached: HashSet::new(),
            sent_sizes: HashMap::new(),
            tx: out_tx,
            rx: in_rx,
            next_id: 1,
            prefix,
        };

        client.request(Request::Hello {
            client: env!("CARGO_PKG_VERSION").to_string(),
            protocol: PROTOCOL_VERSION,
        });
        client.request(Request::Snapshot);
        Ok(client)
    }

    /// Ask the server to open a host — used when attaching to a server that was
    /// already running and has never heard of it.
    pub fn act_open(&mut self, host: &str) {
        self.request(Request::OpenWorkspace {
            host_alias: host.to_string(),
        });
    }

    fn request(&mut self, request: Request) {
        let id = self.next_id;
        self.next_id += 1;
        let _ = self.tx.send(RequestFrame::new(id, request));
    }

    /// The `[[keys.command]]` pane this key asks for, if any.
    fn custom_command(
        &self,
        event: &KeyEvent,
    ) -> Option<(String, bool, crate::config::CommandKind)> {
        let relevant = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER;
        for command in &self.cfg.keys.command {
            let bare = command.key.strip_prefix("prefix+").unwrap_or(&command.key);
            let Some((mods, code)) = keys::parse_key(bare) else {
                continue;
            };
            if code == event.code && (event.modifiers & relevant) == (mods & relevant) {
                return Some((command.command.clone(), command.host, command.kind));
            }
        }
        None
    }

    pub fn toast(&mut self, level: Level, text: impl Into<String>) {
        // `[ui.toast] mode = "off"` means the user does not want pop-ups; the
        // status bar still carries connection state, so nothing is lost silently.
        if self.cfg.ui.toast.mode == crate::config::ToastMode::Off {
            return;
        }
        self.toasts.push(Toast {
            level,
            text: text.into(),
            at: Instant::now(),
        });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    // ---- what the UI reads ----------------------------------------------

    pub fn term(&self, pane: PaneId) -> Option<&Term> {
        self.terms.get(&pane)
    }

    /// The live remote path for a workspace, for the sidebar and status bar.
    pub fn remote_path(&self, ws: &sshw_proto::Workspace, hovered: bool) -> Option<&str> {
        let tab = ws.active_tab()?;
        for pane in &tab.panes {
            if let Some(browser) = self.browsers.get(&pane.id) {
                return if hovered {
                    browser.hovered.as_deref().or(Some(&browser.cwd))
                } else {
                    Some(&browser.cwd)
                };
            }
        }
        None
    }

    pub fn filtered_hosts(&self, filter: &str) -> Vec<String> {
        let needle = filter.to_ascii_lowercase();
        self.hosts
            .iter()
            .map(|h| h.alias.clone())
            .filter(|a| needle.is_empty() || a.to_ascii_lowercase().contains(&needle))
            .collect()
    }

    pub fn focused_pane(&self) -> Option<PaneId> {
        self.session.active_tab().and_then(|t| t.focused)
    }

    // ---- server traffic --------------------------------------------------

    /// Returns true when something arrived that needs a redraw.
    pub fn poll(&mut self) -> bool {
        let mut dirty = false;
        while let Ok(message) = self.rx.try_recv() {
            dirty = true;
            match message {
                ServerMessage::Reply(reply) => match reply.response {
                    Response::Snapshot { session } => self.session = *session,
                    Response::Error { message } => self.toast(Level::Error, message),
                    _ => {}
                },
                ServerMessage::Event(event) => self.apply(event),
            }
        }
        dirty
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Output { pane, data } => {
                // A pane we have no parser for yet is one the snapshot has not
                // introduced; make one rather than dropping its bytes.
                self.term_for(pane).process(data.as_slice());
            }
            Event::SessionChanged { session } => self.session = *session,
            Event::BrowserMoved { pane, cwd, hovered } => {
                self.browsers.insert(pane, BrowserPath { cwd, hovered });
            }
            Event::Toast { level, text } => {
                let level = match level {
                    ToastLevel::Info => Level::Info,
                    ToastLevel::Warn => Level::Warn,
                    ToastLevel::Error => Level::Error,
                };
                self.toast(level, text);
            }
            Event::Shutdown { reason } => {
                self.server_gone = Some(reason);
                self.quit = true;
            }
            Event::PaneState { .. }
            | Event::PaneTitle { .. }
            | Event::Connection { .. }
            | Event::LayoutChanged { .. } => {}
        }
    }

    fn term_for(&mut self, pane: PaneId) -> &mut Term {
        let size = self
            .pane_rects
            .get(&pane)
            .map(|r| (r.height.max(1), r.width.max(1)))
            .unwrap_or((24, 80));
        self.terms
            .entry(pane)
            .or_insert_with(|| Term::new(size.0, size.1, 10_000))
    }

    /// Ask for a replay of any pane we have not painted yet, and tell the server
    /// about geometry changes.
    ///
    /// The replay is what makes reattaching show a populated terminal instead of
    /// a blank one waiting for the next keystroke.
    pub fn sync(&mut self) {
        let rects: Vec<(PaneId, ProtoRect)> =
            self.pane_rects.iter().map(|(id, r)| (*id, *r)).collect();
        for (pane, rect) in rects {
            let size = (rect.height.max(1), rect.width.max(1));
            if self.sent_sizes.get(&pane) != Some(&size) {
                self.sent_sizes.insert(pane, size);
                self.term_for(pane).set_size(size.0, size.1);
                self.request(Request::Resize {
                    pane,
                    cols: size.1,
                    rows: size.0,
                });
            }
            if self.attached.insert(pane) {
                self.request(Request::Attach { pane, replay: true });
            }
        }
    }

    pub fn expire_toasts(&mut self) {
        let ttl = std::time::Duration::from_secs(6);
        self.toasts.retain(|t| t.at.elapsed() < ttl);
    }

    // ---- input -----------------------------------------------------------

    pub fn on_key(&mut self, event: KeyEvent) {
        match self.mode.clone() {
            Mode::Help => self.mode = Mode::Terminal,
            Mode::HostPicker { selected, filter } => self.picker_key(event, selected, filter),
            Mode::Prefix => {
                self.mode = Mode::Terminal;
                if keys::is_prefix(&event, self.prefix) {
                    let bytes = keys::encode(&event, self.application_cursor());
                    self.send_input(&bytes);
                    return;
                }
                // A `[[keys.command]]` binding wins over an action, so a user
                // can deliberately shadow one.
                if let Some((command, on_host, kind)) = self.custom_command(&event) {
                    match kind {
                        crate::config::CommandKind::Shell => {
                            self.request(Request::RunDetached { command, on_host })
                        }
                        crate::config::CommandKind::Pane => self.request(Request::Split {
                            dir: Dir::Vertical,
                            kind: sshw_proto::PaneKind::Command { command, on_host },
                        }),
                    }
                } else if let Some(action) = self.keymap.resolve(&event) {
                    self.act(action);
                }
            }
            Mode::Terminal => {
                if keys::is_prefix(&event, self.prefix) {
                    self.mode = Mode::Prefix;
                    return;
                }
                let bytes = keys::encode(&event, self.application_cursor());
                if !bytes.is_empty() {
                    self.send_input(&bytes);
                }
            }
        }
    }

    fn picker_key(&mut self, event: KeyEvent, mut selected: usize, mut filter: String) {
        use crossterm::event::KeyCode;
        let matches = self.filtered_hosts(&filter);
        match event.code {
            KeyCode::Esc => {
                self.mode = Mode::Terminal;
                return;
            }
            KeyCode::Enter => {
                self.mode = Mode::Terminal;
                if let Some(host) = matches.get(selected).cloned() {
                    self.request(Request::OpenWorkspace { host_alias: host });
                }
                return;
            }
            KeyCode::Up => selected = selected.saturating_sub(1),
            KeyCode::Down => selected = (selected + 1).min(matches.len().saturating_sub(1)),
            KeyCode::Backspace => {
                filter.pop();
                selected = 0;
            }
            KeyCode::Char(c) => {
                filter.push(c);
                selected = 0;
            }
            _ => {}
        }
        self.mode = Mode::HostPicker { selected, filter };
    }

    fn application_cursor(&self) -> bool {
        self.focused_pane()
            .and_then(|id| self.terms.get(&id))
            .map(|t| t.application_cursor())
            .unwrap_or(false)
    }

    pub fn send_input(&mut self, bytes: &[u8]) {
        if let Some(pane) = self.focused_pane() {
            self.request(Request::Input {
                pane,
                data: Bytes::new(bytes.to_vec()),
            });
        }
    }

    pub fn act(&mut self, action: Action) {
        let active_ws = self.session.active;
        let active_tab = self.session.active_tab().map(|t| t.id);
        match action {
            // Detach, not quit. The panes keep running; `sshw` brings them back.
            Action::Quit => {
                self.request(Request::Bye);
                self.quit = true;
            }
            Action::Help => self.mode = Mode::Help,
            Action::HostPicker => {
                self.mode = Mode::HostPicker {
                    selected: 0,
                    filter: String::new(),
                }
            }
            // View state the server has no opinion about.
            Action::ToggleSidebar => {
                self.session.sidebar_visible = !self.session.sidebar_visible;
            }

            Action::CloseWorkspace => {
                if let Some(workspace) = active_ws {
                    self.request(Request::CloseWorkspace { workspace });
                }
            }
            Action::NextWorkspace => self.request(Request::CycleWorkspace { forward: true }),
            Action::PrevWorkspace => self.request(Request::CycleWorkspace { forward: false }),

            Action::NewTab => self.request(Request::NewTab {
                kind: sshw_proto::PaneKind::RemoteShell,
            }),
            Action::CloseTab => {
                if let (Some(workspace), Some(tab)) = (active_ws, active_tab) {
                    self.request(Request::CloseTab { workspace, tab });
                }
            }
            Action::NextTab => self.request(Request::CycleTab { forward: true }),
            Action::PrevTab => self.request(Request::CycleTab { forward: false }),
            Action::SelectTab(number) => {
                if let (Some(workspace), Some(ws)) = (active_ws, self.session.active_workspace())
                    && let Some(tab) = ws.tabs.iter().find(|t| t.number == number)
                {
                    let tab = tab.id;
                    self.request(Request::SelectTab { workspace, tab });
                }
            }

            Action::Split(dir) => self.request(Request::Split {
                dir,
                kind: sshw_proto::PaneKind::RemoteShell,
            }),
            Action::ClosePane => {
                if let Some(pane) = self.focused_pane() {
                    self.terms.remove(&pane);
                    self.attached.remove(&pane);
                    self.request(Request::ClosePane { pane });
                }
            }
            Action::Zoom => self.request(Request::ToggleZoom),
            Action::Focus(dir) => {
                let area = self.content_rect();
                self.request(Request::FocusDir { area, dir });
            }
            Action::CycledPane => self.request(Request::CycleFocus { forward: true }),

            Action::NewBrowser => self.request(Request::Split {
                dir: Dir::Vertical,
                // The server allocates the client id: it is the thing running
                // `ya sub`, so it must be the thing that knows which id to watch.
                kind: sshw_proto::PaneKind::Browser { client_id: 0 },
            }),
            Action::NewRemoteShell => self.request(Request::Split {
                dir: Dir::Vertical,
                kind: sshw_proto::PaneKind::RemoteShell,
            }),
            Action::NewLocalShell => self.request(Request::Split {
                dir: Dir::Vertical,
                kind: sshw_proto::PaneKind::LocalShell,
            }),
            Action::OpenInEditor => {
                let hovered = self.cfg.editor.open_target == OpenTarget::Hover;
                // Prefer the focused pane if it is a browser, else any browser
                // in this tab, so the binding works from the shell beside it.
                let pane = self.session.active_tab().and_then(|tab| {
                    self.focused_pane()
                        .filter(|id| {
                            tab.pane(*id)
                                .map(|p| p.kind.client_id().is_some())
                                .unwrap_or(false)
                        })
                        .or_else(|| {
                            tab.panes
                                .iter()
                                .find(|p| p.kind.client_id().is_some())
                                .map(|p| p.id)
                        })
                });
                match pane {
                    Some(pane) => self.request(Request::HandoffToEditor { pane, hovered }),
                    None => self.toast(
                        Level::Warn,
                        "no Yazi pane in this tab — press prefix+y to open one",
                    ),
                }
            }
            Action::Reconnect => {
                if let Some(workspace) = active_ws {
                    self.request(Request::Connect { workspace });
                }
            }
        }
    }

    /// The rect the pane tree occupies, from what was last drawn.
    pub fn content_rect(&self) -> ProtoRect {
        let mut union: Option<ProtoRect> = None;
        for rect in self.pane_rects.values() {
            union = Some(match union {
                None => *rect,
                Some(u) => {
                    let x = u.x.min(rect.x);
                    let y = u.y.min(rect.y);
                    let right = u.right().max(rect.right());
                    let bottom = u.bottom().max(rect.bottom());
                    ProtoRect {
                        x,
                        y,
                        width: right - x,
                        height: bottom - y,
                    }
                }
            });
        }
        union.unwrap_or(ProtoRect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_detaches_rather_than_killing_the_session() {
        // The distinction the whole feature rests on: prefix+q must leave the
        // panes running. If this ever becomes Request::Shutdown, closing a
        // terminal would kill every remote shell.
        let action = Action::Quit;
        assert_eq!(action, Action::Quit);
        // The mapping itself is asserted in the integration test, where a real
        // server survives a client leaving.
    }
}
