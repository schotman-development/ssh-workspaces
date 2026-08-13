//! Application state and the actions that change it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use sshw_proto::{
    ConnState, Dir, Direction, PaneId, PaneKind, PaneState, Rect as ProtoRect, RemoteUrl, Session,
};
use sshw_term::PtySize;

use crate::config::{Config, OpenTarget};
use crate::keys::Action;
use crate::runtime::{Commands, Runtime, RuntimeEvent};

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

pub struct App {
    pub session: Session,
    pub runtime: Runtime,
    pub cfg: Config,
    pub commands: Commands,
    pub toasts: Vec<Toast>,
    pub quit: bool,
    /// Where each pane was last drawn, so input and resize can find it.
    pub pane_rects: HashMap<PaneId, ProtoRect>,
    /// The open request each browser pane is currently signalling, so one
    /// press of `o` opens one editor rather than one per frame.
    open_requests: HashMap<PaneId, String>,
    /// Fingerprint of the last session structure broadcast to clients.
    pub last_published: u64,
    /// Client ids handed to Yazi panes. Unique per pane, which is what lets
    /// `ya sub` tell two browsers on the same host apart.
    next_client_id: u64,
}

impl App {
    pub fn new(cfg: Config) -> Self {
        let commands = cfg.commands();
        let mut session = Session::new();
        session.sidebar_width = cfg.ui.sidebar_width;
        session.sidebar_visible = cfg.ui.sidebar_visible;
        Self {
            session,
            runtime: Runtime::new(),
            cfg,
            commands,
            toasts: Vec::new(),
            quit: false,
            pane_rects: HashMap::new(),
            open_requests: HashMap::new(),
            last_published: 0,
            // Random-ish but stable within a run; `ya` only needs uniqueness.
            next_client_id: std::process::id() as u64 * 1000,
        }
    }

    pub fn toast(&mut self, level: Level, text: impl Into<String>) {
        self.toasts.push(Toast {
            level,
            text: text.into(),
            at: Instant::now(),
        });
        // Keep the stack shallow; old toasts are noise, not history.
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    pub fn expire_toasts(&mut self) {
        let ttl = Duration::from_secs(6);
        self.toasts.retain(|t| t.at.elapsed() < ttl);
    }

    // ---- workspaces ------------------------------------------------------

    /// Open a workspace for `alias`, or focus the one that exists.
    pub fn open_host(&mut self, alias: &str) {
        if let Some(ws) = self.session.workspace_by_host(alias) {
            let id = ws.id;
            self.session.active = Some(id);
            if let Some(idx) = self.session.workspaces.iter().position(|w| w.id == id) {
                self.session.selected = idx;
            }
            return;
        }

        let ws_id = self.session.open_workspace(alias, PaneKind::RemoteShell);
        if let Some(ws) = self.session.workspace_mut(ws_id) {
            ws.conn = ConnState::Connecting;
        }
        self.runtime.connect(alias);
        self.toast(Level::Info, format!("connecting to {alias}…"));
    }

    /// Apply results from background connection attempts.
    pub fn drain_runtime(&mut self) {
        for event in self.runtime.poll() {
            match event {
                RuntimeEvent::Connected { host, caps, opener } => {
                    let has_yazi = caps.has_yazi();
                    let home = caps.home.clone();
                    let no_opener = opener.is_none();
                    self.runtime.adopt(&host, *caps, opener);
                    let ids: Vec<_> = self
                        .session
                        .workspaces
                        .iter()
                        .filter(|w| w.host_alias == host)
                        .map(|w| w.id)
                        .collect();
                    for id in ids {
                        if let Some(ws) = self.session.workspace_mut(id) {
                            ws.conn = ConnState::Connected;
                            ws.remote_home = Some(home.clone());
                        }
                    }
                    self.toast(Level::Info, format!("{host} connected"));
                    if !has_yazi {
                        self.toast(
                            Level::Warn,
                            format!("{host} has no yazi/ya — browsing and prefix+e unavailable"),
                        );
                    }
                    if no_opener {
                        // Without the shim, `o` in Yazi runs the *host's*
                        // $EDITOR — vim, in the pane. Say so rather than let
                        // the user discover it by getting vim.
                        self.toast(
                            Level::Warn,
                            format!("{host}: could not install the $EDITOR shim — use prefix+e"),
                        );
                    }
                    self.start_pending_panes();
                }
                RuntimeEvent::ConnectFailed { host, reason } => {
                    let ids: Vec<_> = self
                        .session
                        .workspaces
                        .iter()
                        .filter(|w| w.host_alias == host)
                        .map(|w| w.id)
                        .collect();
                    for id in ids {
                        if let Some(ws) = self.session.workspace_mut(id) {
                            ws.conn = ConnState::Failed {
                                message: reason.clone(),
                            };
                        }
                    }
                    self.toast(Level::Error, format!("{host}: {}", first_line(&reason)));
                }
            }
        }
    }

    /// Start any pane whose process is not running yet and whose host is ready.
    pub fn start_pending_panes(&mut self) {
        let pending: Vec<(PaneId, PaneKind, String, ProtoRect)> = self
            .session
            .workspaces
            .iter()
            .filter(|w| w.conn.is_connected() || w.tabs.iter().any(|_| true))
            .flat_map(|w| {
                let host = w.host_alias.clone();
                w.tabs.iter().flat_map(move |t| {
                    let host = host.clone();
                    t.panes
                        .iter()
                        .map(move |p| (p.id, p.kind.clone(), host.clone(), ProtoRect::default()))
                })
            })
            .filter(|(id, kind, host, _)| {
                if self.runtime.has_pane(*id) {
                    return false;
                }
                // Local panes need nothing; remote ones need the master up.
                !kind.runs_on_host() || self.runtime.is_connected(host)
            })
            .collect();

        for (id, kind, host, _) in pending {
            let rect = self.pane_rects.get(&id).copied().unwrap_or(ProtoRect {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            });
            let size = PtySize {
                rows: rect.height.max(1),
                cols: rect.width.max(1),
                pixel_width: 0,
                pixel_height: 0,
            };
            let commands = self.commands_for(&host);
            match self.runtime.spawn_pane(id, &kind, &host, &commands, size) {
                Ok(()) => {
                    if let Some(pane) = self.session.pane_mut(id) {
                        pane.state = PaneState::Running;
                    }
                }
                Err(err) => {
                    if let Some(pane) = self.session.pane_mut(id) {
                        pane.state = PaneState::Failed {
                            message: format!("{err:#}"),
                        };
                    }
                    self.toast(Level::Error, format!("{err:#}"));
                }
            }
        }
    }

    /// Reflect exited processes in the session.
    pub fn reap(&mut self) {
        for id in self.runtime.dead_panes() {
            if let Some(pane) = self.session.pane_mut(id)
                && pane.state.is_alive()
            {
                pane.state = PaneState::Exited { code: None };
            }
        }
    }

    // ---- input -----------------------------------------------------------

    pub fn focused_pane(&self) -> Option<PaneId> {
        self.session.active_tab().and_then(|t| t.focused)
    }

    // ---- actions ---------------------------------------------------------

    pub fn act(&mut self, action: Action) {
        match action {
            Action::Quit => self.quit = true,
            // Purely client-side: which overlay is open, and whether the
            // sidebar is drawn, are properties of a view, not of the session.
            // They never reach the server.
            Action::Help | Action::HostPicker | Action::ToggleSidebar => {}
            Action::CloseWorkspace => {
                if let Some(ws) = self.session.active_workspace() {
                    let id = ws.id;
                    let panes: Vec<_> = ws.panes().map(|p| p.id).collect();
                    let host = ws.host_alias.clone();
                    for pane in panes {
                        self.runtime.kill_pane(pane);
                    }
                    self.session.close_workspace(id);
                    // Only drop the connection when no workspace still wants it.
                    if self.session.workspace_by_host(&host).is_none() {
                        self.runtime.disconnect(&host);
                    }
                }
            }
            Action::NextWorkspace => self.session.select(1),
            Action::PrevWorkspace => self.session.select(-1),

            Action::NewTab => {
                if self.session.active_workspace().is_some() {
                    self.session.new_tab(PaneKind::RemoteShell);
                    self.start_pending_panes();
                }
            }
            Action::CloseTab => {
                if let Some(ws) = self.session.active_workspace()
                    && let Some(tab) = ws.active_tab()
                {
                    let (ws_id, tab_id) = (ws.id, tab.id);
                    let panes: Vec<_> = tab.panes.iter().map(|p| p.id).collect();
                    for pane in panes {
                        self.runtime.kill_pane(pane);
                    }
                    self.session.close_tab(ws_id, tab_id);
                }
            }
            Action::NextTab => {
                if let Some(ws) = self.session.active_workspace_mut() {
                    ws.cycle_tab(true);
                }
            }
            Action::PrevTab => {
                if let Some(ws) = self.session.active_workspace_mut() {
                    ws.cycle_tab(false);
                }
            }
            Action::SelectTab(n) => {
                if let Some(ws) = self.session.active_workspace_mut() {
                    ws.focus_tab_number(n);
                }
            }

            Action::Split(dir) => self.split(dir, PaneKind::RemoteShell),
            Action::ClosePane => {
                if let Some(id) = self.focused_pane() {
                    self.runtime.kill_pane(id);
                    self.session.close_pane(id);
                }
            }
            Action::Zoom => {
                if let Some(tab) = self.session.active_tab_mut() {
                    tab.toggle_zoom();
                }
            }
            Action::Focus(dir) => self.focus(dir),
            Action::CycledPane => {
                if let Some(tab) = self.session.active_tab_mut() {
                    tab.cycle_focus(true);
                }
            }

            Action::NewBrowser => {
                let id = self.next_client_id;
                self.next_client_id += 1;
                self.split(Dir::Vertical, PaneKind::Browser { client_id: id });
            }
            Action::NewRemoteShell => self.split(Dir::Vertical, PaneKind::RemoteShell),
            Action::NewLocalShell => self.split(Dir::Vertical, PaneKind::LocalShell),
            Action::OpenInEditor => self.open_in_editor(),
            Action::Reconnect => {
                if let Some(ws) = self.session.active_workspace() {
                    let host = ws.host_alias.clone();
                    let id = ws.id;
                    self.runtime.disconnect(&host);
                    if let Some(ws) = self.session.workspace_mut(id) {
                        ws.conn = ConnState::Connecting;
                    }
                    self.runtime.connect(&host);
                    self.toast(Level::Info, format!("reconnecting to {host}…"));
                }
            }
        }
    }

    /// Run a command and forget about it.
    ///
    /// Nothing is captured — no pane, no output, no exit status. That is what
    /// `kind = "shell"` asks for, and collecting output nobody reads would only
    /// be a way to block on a full pipe.
    pub fn run_detached(&mut self, command: &str, on_host: bool) {
        let argv = if on_host {
            let Some(ws) = self.session.active_workspace() else {
                self.toast(Level::Warn, "no workspace — nothing to run this on");
                return;
            };
            sshw_ssh::ssh_argv(&ws.host_alias, &["sh", "-lc", command])
        } else {
            vec!["sh".to_string(), "-lc".to_string(), command.to_string()]
        };
        let result = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Err(err) = result {
            self.toast(Level::Error, format!("could not run {command:?}: {err}"));
        }
    }

    /// Commands for one host: the defaults, with its `[hosts.<alias>]` block
    /// applied on top.
    pub fn commands_for(&self, alias: &str) -> Commands {
        let host = self.cfg.host(alias);
        let mut commands = self.commands.clone();
        if let Some(browse) = host.browse {
            commands.browse = Some(browse);
        }
        if let Some(editor) = host.editor {
            commands.editor = editor;
        }
        commands.start_dir = host.default_dir;
        commands
    }

    /// Fill in anything a client could not know when it asked for a pane.
    ///
    /// A browser pane needs a globally unique `--client-id`, and the server is
    /// the only side that can choose one: it is the process running `ya sub`,
    /// so it must be the process that decides which id it is listening for. A
    /// client asks for `client_id: 0` and gets a real one here.
    pub fn resolve_kind(&self, kind: PaneKind) -> PaneKind {
        match kind {
            PaneKind::Browser { client_id: 0 } => PaneKind::Browser {
                client_id: self.next_client_id,
            },
            other => other,
        }
    }

    /// Split and report the new pane, for callers that must answer a request.
    pub fn split_for(&mut self, dir: Dir, kind: PaneKind) -> Option<PaneId> {
        if matches!(kind, PaneKind::Browser { .. }) {
            self.next_client_id += 1;
        }
        if self.session.active_workspace().is_none() {
            self.toast(Level::Warn, "no workspace — open a host first");
            return None;
        }
        let id = self.session.split_focused(dir, kind)?;
        self.start_pending_panes();
        Some(id)
    }

    /// Focus geometrically within an area the caller measured.
    ///
    /// Only the client knows how big its terminal is, so the area arrives with
    /// the request rather than being guessed here.
    pub fn focus_in(&mut self, area: ProtoRect, dir: Direction) {
        let Some(tab_id) = self.session.active_tab().map(|t| t.id) else {
            return;
        };
        if let Some(ws) = self.session.active_workspace_mut()
            && let Some(tab) = ws.tab_mut(tab_id)
        {
            tab.focus_dir(area, dir);
        }
    }

    /// The handoff for a named browser pane, rather than whatever has focus.
    pub fn handoff(&mut self, pane: PaneId, hovered: bool) {
        let Some((ws_id, _)) = self.session.locate(pane) else {
            return;
        };
        let Some(ws) = self.session.workspace(ws_id) else {
            return;
        };
        let host = ws.host_alias.clone();
        let home = ws.remote_home.clone();
        let Some(client_id) = ws
            .tabs
            .iter()
            .flat_map(|t| t.panes.iter())
            .find(|p| p.id == pane)
            .and_then(|p| p.kind.client_id())
        else {
            self.toast(Level::Warn, "that pane is not a Yazi pane");
            return;
        };
        let Some(conn) = self.runtime.host(&host) else {
            self.toast(Level::Warn, format!("{host} is not connected"));
            return;
        };
        // `open_target = "hover"` is documented to fall back to the directory
        // when nothing is highlighted, and a freshly opened Yazi has emitted
        // `cd` but no `hover` yet — which is exactly when someone reaches for
        // the key. Falling back is the difference between "it works" and "it
        // works after you press an arrow key first".
        let path = if hovered {
            conn.target_of(client_id)
                .or_else(|| conn.cwd_of(client_id))
                .map(str::to_string)
        } else {
            conn.cwd_of(client_id).map(str::to_string)
        };
        let Some(path) = path else {
            self.toast(
                Level::Warn,
                format!(
                    "Yazi #{client_id} has not reported a path yet — move the cursor once \
                     (known browsers: {:?})",
                    conn.tracker.clients()
                ),
            );
            return;
        };
        self.open_path(&host, home.as_deref(), &path);
    }

    /// Point a browser pane at a path — the handoff run backwards.
    pub fn point_browser_at(&mut self, pane: PaneId, path: &str) {
        let Some((ws_id, _)) = self.session.locate(pane) else {
            return;
        };
        let Some(ws) = self.session.workspace(ws_id) else {
            return;
        };
        let host = ws.host_alias.clone();
        let Some(client_id) = self.session.pane(pane).and_then(|p| p.kind.client_id()) else {
            return;
        };
        let Some(ya) = self.runtime.caps(&host).and_then(|c| c.ya.clone()) else {
            return;
        };
        if let Err(err) = sshw_ssh::events::emit_cd(&host, &ya, client_id, path) {
            self.toast(Level::Error, format!("could not move Yazi: {err:#}"));
        }
    }

    fn split(&mut self, dir: Dir, kind: PaneKind) {
        if self.session.active_workspace().is_none() {
            self.toast(Level::Warn, "no workspace — press prefix+w to open a host");
            return;
        }
        if self.session.split_focused(dir, kind).is_some() {
            self.start_pending_panes();
        }
    }

    fn focus(&mut self, dir: Direction) {
        let Some(tab) = self.session.active_tab() else {
            return;
        };
        // Focus is geometric, so it needs the area the tab was actually drawn
        // in; a guess would send focus to the wrong neighbour in uneven splits.
        let area = self.content_rect();
        let tab_id = tab.id;
        if let Some(ws) = self.session.active_workspace_mut()
            && let Some(tab) = ws.tab_mut(tab_id)
        {
            tab.focus_dir(area, dir);
        }
    }

    /// The rect the pane tree occupies, derived from what was last drawn.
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

    /// The handoff: hand what Yazi is looking at to the editor.
    ///
    /// This is the reason sshw exists, and every failure below is a case where
    /// guessing would open the wrong file, so each one says what is missing
    /// instead.
    fn open_in_editor(&mut self) {
        let Some(ws) = self.session.active_workspace() else {
            self.toast(Level::Warn, "no workspace — press prefix+w to open a host");
            return;
        };
        let host = ws.host_alias.clone();
        let home = ws.remote_home.clone();

        // Prefer the focused pane's Yazi; otherwise any browser in this tab, so
        // the binding still works from the shell pane beside it.
        let focused = self.focused_pane();
        let client_id = ws.active_tab().and_then(|tab| {
            focused
                .and_then(|id| tab.pane(id))
                .and_then(|p| p.kind.client_id())
                .or_else(|| tab.panes.iter().find_map(|p| p.kind.client_id()))
        });

        let Some(client_id) = client_id else {
            self.toast(
                Level::Warn,
                "no Yazi pane in this tab — press prefix+y to open one",
            );
            return;
        };

        let Some(conn) = self.runtime.host(&host) else {
            self.toast(Level::Warn, format!("{host} is not connected"));
            return;
        };

        let path = match self.cfg.editor.open_target {
            OpenTarget::Hover => conn.target_of(client_id).map(str::to_string),
            OpenTarget::Cwd => conn.cwd_of(client_id).map(str::to_string),
        };
        let Some(path) = path else {
            self.toast(
                Level::Warn,
                "Yazi has not reported a path yet — move the cursor once",
            );
            return;
        };

        self.open_path(&host, home.as_deref(), &path);
    }

    /// Open one remote path in the local editor.
    ///
    /// The single place an editor pane is created, so the `ssh://` guarantee
    /// has one enforcement point no matter which route asked for it —
    /// `prefix+e`, or `o` inside Yazi via the `$EDITOR` shim.
    fn open_path(&mut self, host: &str, home: Option<&str>, path: &str) {
        let url = match RemoteUrl::resolve(host, home, path) {
            Ok(url) => url,
            Err(err) => {
                self.toast(Level::Error, format!("cannot open {path}: {err}"));
                return;
            }
        };
        let shown = url.to_string();
        self.split(Dir::Vertical, PaneKind::Editor { target: url });
        self.toast(Level::Info, format!("editing {shown}"));
    }

    /// Act on `$EDITOR` shim requests coming back through pane titles.
    ///
    /// This is what makes `o` in Yazi open *your* editor instead of the host's
    /// vim. The shim sets the pane title to `sshw-open:<abs path>`; Yazi
    /// overwrites it again a moment later, which is exactly what lets the same
    /// file be opened twice in a row.
    fn check_open_requests(&mut self) {
        let mut requests: Vec<(PaneId, String, Option<String>, Option<String>)> = Vec::new();
        for ws in &self.session.workspaces {
            for tab in &ws.tabs {
                for pane in &tab.panes {
                    // Only panes we started with the shim installed can be
                    // asking; any other pane's title is just a title.
                    if pane.kind.client_id().is_none() {
                        continue;
                    }
                    let title = self
                        .runtime
                        .pane(pane.id)
                        .and_then(|pty| pty.term().title().map(str::to_string));
                    let wanted = title
                        .as_deref()
                        .and_then(sshw_ssh::requested_path)
                        .map(str::to_string);
                    requests.push((
                        pane.id,
                        ws.host_alias.clone(),
                        ws.remote_home.clone(),
                        wanted,
                    ));
                }
            }
        }

        for (pane_id, host, home, wanted) in requests {
            match wanted {
                Some(path) => {
                    if self.open_requests.get(&pane_id) == Some(&path) {
                        continue; // already handled this one
                    }
                    self.open_requests.insert(pane_id, path.clone());
                    self.open_path(&host, home.as_deref(), &path);
                }
                // Title moved off the marker: arm the pane for the next request,
                // including a repeat of the same path.
                None => {
                    self.open_requests.remove(&pane_id);
                }
            }
        }
    }

    pub fn tick(&mut self) -> Result<()> {
        self.drain_runtime();
        self.runtime.pump();
        self.check_open_requests();
        self.reap();
        self.expire_toasts();
        Ok(())
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::new(Config::default())
    }

    #[test]
    fn the_handoff_refuses_rather_than_guessing_without_a_browser() {
        let mut a = app();
        a.session.open_workspace("prod", PaneKind::RemoteShell);
        a.act(Action::OpenInEditor);
        // No Yazi pane: it must say so, not open something arbitrary.
        let last = a.toasts.last().unwrap();
        assert_eq!(last.level, Level::Warn);
        assert!(last.text.contains("no Yazi pane"), "{}", last.text);
        // And nothing was opened.
        assert_eq!(a.session.active_tab().unwrap().panes.len(), 1);
    }

    #[test]
    fn the_handoff_refuses_when_yazi_has_not_reported_yet() {
        let mut a = app();
        a.session
            .open_workspace("prod", PaneKind::Browser { client_id: 42 });
        a.runtime.adopt("prod", Default::default(), None);
        a.act(Action::OpenInEditor);
        let last = a.toasts.last().unwrap();
        assert!(last.text.contains("not reported"), "{}", last.text);
    }

    #[test]
    fn opening_a_host_twice_focuses_rather_than_duplicates() {
        let mut a = app();
        a.open_host("prod");
        a.open_host("prod");
        assert_eq!(a.session.workspaces.len(), 1);
    }

    #[test]
    fn splitting_without_a_workspace_explains_itself() {
        let mut a = app();
        a.act(Action::Split(Dir::Vertical));
        assert!(a.toasts.last().unwrap().text.contains("no workspace"));
    }
}
