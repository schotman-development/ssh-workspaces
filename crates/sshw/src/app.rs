//! Application state and the actions that change it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyEvent, KeyModifiers};
use sshw_proto::{
    ConnState, Dir, Direction, PaneId, PaneKind, PaneState, Rect as ProtoRect, RemoteUrl, Session,
};
use sshw_ssh::SshHost;
use sshw_term::PtySize;

use crate::config::{Config, OpenTarget};
use crate::keys::{self, Action};
use crate::runtime::{Commands, Runtime, RuntimeEvent};

/// What the next keypress means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Keys go to the focused pane. The normal state.
    Terminal,
    /// The prefix was pressed; the next key is an sshw action.
    Prefix,
    /// Choosing a host to open.
    HostPicker {
        selected: usize,
        filter: String,
    },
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

pub struct App {
    pub session: Session,
    pub runtime: Runtime,
    pub hosts: Vec<SshHost>,
    pub cfg: Config,
    pub commands: Commands,
    pub mode: Mode,
    pub toasts: Vec<Toast>,
    pub quit: bool,
    /// Where each pane was last drawn, so input and resize can find it.
    pub pane_rects: HashMap<PaneId, ProtoRect>,
    /// The open request each browser pane is currently signalling, so one
    /// press of `o` opens one editor rather than one per frame.
    open_requests: HashMap<PaneId, String>,
    prefix: (KeyModifiers, crossterm::event::KeyCode),
    /// Client ids handed to Yazi panes. Unique per pane, which is what lets
    /// `ya sub` tell two browsers on the same host apart.
    next_client_id: u64,
}

impl App {
    pub fn new(cfg: Config) -> Self {
        let prefix = keys::parse_key(&cfg.keys.prefix)
            .unwrap_or((KeyModifiers::CONTROL, crossterm::event::KeyCode::Char('b')));
        let commands = cfg.commands();
        let mut session = Session::new();
        session.sidebar_width = cfg.ui.sidebar_width;
        session.sidebar_visible = cfg.ui.sidebar_visible;
        Self {
            session,
            runtime: Runtime::new(),
            hosts: sshw_ssh::hosts(),
            cfg,
            commands,
            mode: Mode::Terminal,
            toasts: Vec::new(),
            quit: false,
            pane_rects: HashMap::new(),
            open_requests: HashMap::new(),
            prefix,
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
            match self
                .runtime
                .spawn_pane(id, &kind, &host, &self.commands, size)
            {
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

    /// Push the drawn geometry back into the ptys.
    pub fn sync_sizes(&mut self) {
        for (id, rect) in &self.pane_rects {
            self.runtime.resize(*id, rect.height, rect.width);
        }
    }

    // ---- input -----------------------------------------------------------

    pub fn on_key(&mut self, event: KeyEvent) {
        match self.mode.clone() {
            Mode::Help => {
                self.mode = Mode::Terminal;
            }
            Mode::HostPicker { selected, filter } => self.picker_key(event, selected, filter),
            Mode::Prefix => {
                self.mode = Mode::Terminal;
                if keys::is_prefix(&event, self.prefix) {
                    // Prefix twice sends it through, so Ctrl-B still works in
                    // whatever is running inside the pane.
                    self.send_to_focused(&keys::encode(&event, self.application_cursor()));
                    return;
                }
                if let Some(action) = keys::resolve(&event) {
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
                    self.send_to_focused(&bytes);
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
                if let Some(host) = matches.get(selected).cloned() {
                    self.mode = Mode::Terminal;
                    self.open_host(&host);
                    self.start_pending_panes();
                } else {
                    self.mode = Mode::Terminal;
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

    pub fn filtered_hosts(&self, filter: &str) -> Vec<String> {
        let needle = filter.to_ascii_lowercase();
        self.hosts
            .iter()
            .map(|h| h.alias.clone())
            .filter(|a| needle.is_empty() || a.to_ascii_lowercase().contains(&needle))
            .collect()
    }

    fn application_cursor(&self) -> bool {
        self.focused_pane()
            .and_then(|id| self.runtime.pane(id))
            .map(|s| s.term().application_cursor())
            .unwrap_or(false)
    }

    pub fn focused_pane(&self) -> Option<PaneId> {
        self.session.active_tab().and_then(|t| t.focused)
    }

    fn send_to_focused(&self, bytes: &[u8]) {
        if let Some(id) = self.focused_pane() {
            self.runtime.write_input(id, bytes);
        }
    }

    // ---- actions ---------------------------------------------------------

    pub fn act(&mut self, action: Action) {
        match action {
            Action::Quit => self.quit = true,
            Action::Help => self.mode = Mode::Help,
            Action::HostPicker => {
                self.mode = Mode::HostPicker {
                    selected: 0,
                    filter: String::new(),
                }
            }
            Action::ToggleSidebar => {
                self.session.sidebar_visible = !self.session.sidebar_visible;
            }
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
    fn prefix_then_prefix_forwards_the_key_instead_of_acting() {
        let mut a = app();
        a.mode = Mode::Prefix;
        let ev = KeyEvent::new(crossterm::event::KeyCode::Char('b'), KeyModifiers::CONTROL);
        a.on_key(ev);
        assert_eq!(a.mode, Mode::Terminal);
        assert!(!a.quit);
    }

    #[test]
    fn splitting_without_a_workspace_explains_itself() {
        let mut a = app();
        a.act(Action::Split(Dir::Vertical));
        assert!(a.toasts.last().unwrap().text.contains("no workspace"));
    }
}
