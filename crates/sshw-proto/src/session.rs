//! The persisted session model: workspaces, tabs, panes.
//!
//! One workspace is one SSH host. Everything below it — tabs, splits, panes — is
//! Herdr's shape, because the whole product is "Herdr, but the thing each
//! workspace owns is a machine instead of an agent".
//!
//! Two properties are load-bearing here and are why this is not just a bag of
//! `Vec`s:
//!
//! * **Stable numbering.** A pane's displayed number is assigned once and kept
//!   until that pane closes. `prefix+2` must always mean the same pane, even
//!   after pane 1 is closed and three more are opened. Ids are separate from
//!   numbers: ids are monotonic and never reused (so a late event for a dead
//!   pane is discardable), numbers are the smallest free integer (so the user
//!   sees 1, 2, 3 and not 1, 4, 97).
//! * **Forward compatibility.** Every struct keeps unknown JSON keys in an
//!   `extra` map and writes them back out. A newer `sshw` can add a field, and
//!   an older one that loads and re-saves the same session file will not silently
//!   delete it.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::layout::{Dir, Direction, Layout, Rect};
use crate::pane::{PaneId, PaneKind, PaneState};

/// Format version of the session document.
///
/// 3 rather than 1: this is deliberately Herdr's v3 layout shape, and matching
/// the number keeps conversations about the two formats short.
pub const SESSION_VERSION: u32 = 3;

/// Unknown keys preserved verbatim across a load/save cycle.
pub type Extra = Map<String, Value>;

macro_rules! id_type {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub u64);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

id_type!(
    /// Identifies a workspace (a host) for the life of the session.
    WorkspaceId
);
id_type!(
    /// Identifies a tab for the life of the session.
    TabId
);

/// State of the ControlMaster connection to a host.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConnState {
    #[default]
    Disconnected,
    /// Master socket being established — includes any interactive auth.
    Connecting,
    Connected,
    /// `ssh -O check` failed or the master died. Panes stay in the tree so the
    /// user can reconnect without losing their layout.
    Failed {
        message: String,
    },
}

impl ConnState {
    pub fn is_connected(&self) -> bool {
        matches!(self, ConnState::Connected)
    }
}

/// One pane's bookkeeping. The bytes on screen live in `sshw-term`; this is only
/// what the client needs to draw chrome and what the session file needs to
/// restore the pane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: PaneId,
    /// Stable displayed number within the tab, from 1.
    pub number: u32,
    pub kind: PaneKind,
    /// Live title: the remote cwd for a browser, the file for an editor.
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub state: PaneState,
    #[serde(flatten, default)]
    pub extra: Extra,
}

impl Pane {
    fn new(id: PaneId, number: u32, kind: PaneKind) -> Self {
        let title = default_title(&kind);
        Pane {
            id,
            number,
            kind,
            title,
            state: PaneState::Starting,
            extra: Extra::new(),
        }
    }
}

fn default_title(kind: &PaneKind) -> String {
    match kind {
        PaneKind::Editor { target } => target
            .file_name()
            .unwrap_or_else(|| target.path())
            .to_string(),
        other => other.label().to_string(),
    }
}

/// One tab: a pane tree plus the panes it refers to.
///
/// `layout` holds the ids and `panes` holds the data; they are kept in step by
/// [`Tab::add_pane`] and [`Tab::remove_pane`] rather than by the caller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    pub id: TabId,
    /// Stable displayed number within the workspace, from 1.
    pub number: u32,
    /// User-set name; `None` means "show the focused pane's title".
    #[serde(default)]
    pub name: Option<String>,
    pub layout: Layout,
    #[serde(default)]
    pub panes: Vec<Pane>,
    #[serde(default)]
    pub focused: Option<PaneId>,
    /// When set, this pane is drawn over the whole tab area. The layout is left
    /// untouched so un-zooming is free.
    #[serde(default)]
    pub zoomed: Option<PaneId>,
    #[serde(flatten, default)]
    pub extra: Extra,
}

impl Tab {
    fn new(id: TabId, number: u32, first: Pane) -> Self {
        Tab {
            id,
            number,
            name: None,
            layout: Layout::new(first.id),
            focused: Some(first.id),
            panes: vec![first],
            zoomed: None,
            extra: Extra::new(),
        }
    }

    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    pub fn focused_pane(&self) -> Option<&Pane> {
        self.focused.and_then(|id| self.pane(id))
    }

    /// What to show on the tab: the user's name, else the focused pane's title.
    pub fn display_name(&self) -> &str {
        if let Some(name) = &self.name {
            return name;
        }
        self.focused_pane().map_or("", |p| p.title.as_str())
    }

    /// Insert `kind` next to `target` along `dir`, and focus it.
    ///
    /// Returns `None` if `target` is not in this tab.
    fn add_pane(&mut self, id: PaneId, kind: PaneKind, target: PaneId, dir: Dir) -> Option<PaneId> {
        if !self.layout.contains(target) {
            return None;
        }
        let number = smallest_free(self.panes.iter().map(|p| p.number));
        self.layout.split(target, dir, id);
        self.panes.push(Pane::new(id, number, kind));
        self.focused = Some(id);
        // A new pane you cannot see is a bug report waiting to happen.
        self.zoomed = None;
        Some(id)
    }

    /// Drop a pane, moving focus to a survivor. Returns `false` if unknown.
    ///
    /// The tab may be left empty; [`Session::close_pane`] is what reacts to that.
    fn remove_pane(&mut self, id: PaneId) -> bool {
        let Some(idx) = self.panes.iter().position(|p| p.id == id) else {
            return false;
        };
        // Pick the replacement *before* the tree changes, so focus lands where
        // the closed pane was rather than at the start of the list.
        let successor = self
            .layout
            .cycle(id, true)
            .filter(|next| *next != id)
            .or_else(|| self.layout.panes().into_iter().find(|p| *p != id));

        self.layout.close(id);
        self.panes.remove(idx);
        if self.zoomed == Some(id) {
            self.zoomed = None;
        }
        if self.focused == Some(id) {
            self.focused = successor;
        }
        true
    }

    /// Pane rectangles for this tab, honouring zoom.
    pub fn geometry(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        match self.zoomed {
            Some(id) if self.layout.contains(id) => vec![(id, area)],
            _ => self.layout.geometry(area),
        }
    }

    /// Toggle zoom on the focused pane. No-op with nothing focused.
    pub fn toggle_zoom(&mut self) -> Option<PaneId> {
        let focused = self.focused?;
        self.zoomed = if self.zoomed == Some(focused) {
            None
        } else {
            Some(focused)
        };
        self.zoomed
    }

    /// Move focus geometrically. Zoom is left alone: moving focus while zoomed
    /// zooms the pane you moved to, which is what tmux does and what people
    /// expect.
    pub fn focus_dir(&mut self, area: Rect, dir: Direction) -> Option<PaneId> {
        let from = self.focused?;
        let next = self.layout.neighbour(area, from, dir)?;
        self.focused = Some(next);
        if self.zoomed.is_some() {
            self.zoomed = Some(next);
        }
        Some(next)
    }

    pub fn cycle_focus(&mut self, forward: bool) -> Option<PaneId> {
        let from = self.focused?;
        let next = self.layout.cycle(from, forward)?;
        self.focused = Some(next);
        if self.zoomed.is_some() {
            self.zoomed = Some(next);
        }
        Some(next)
    }

    /// Focus a pane by its stable displayed number, as `prefix+<n>` does.
    pub fn focus_number(&mut self, number: u32) -> Option<PaneId> {
        let id = self.panes.iter().find(|p| p.number == number)?.id;
        self.focused = Some(id);
        if self.zoomed.is_some() {
            self.zoomed = Some(id);
        }
        Some(id)
    }
}

/// One host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    /// Stable displayed number in the sidebar, from 1.
    pub number: u32,
    /// The `~/.ssh/config` alias. This is the identity of the workspace: it is
    /// what every `ssh`, `ya`, and `ssh://` URL is built from.
    pub host_alias: String,
    /// Overrides the alias in the sidebar without changing what we connect to.
    #[serde(default)]
    pub custom_name: Option<String>,
    #[serde(default)]
    pub tabs: Vec<Tab>,
    #[serde(default)]
    pub active_tab: usize,
    #[serde(default)]
    pub conn: ConnState,
    /// The host's `$HOME`, probed once per connection.
    ///
    /// Cached here because Fresh does not expand `~` and every editor handoff
    /// needs it — see [`crate::RemoteUrl::resolve`]. Not persisted as truth: a
    /// reconnect re-probes it.
    #[serde(default)]
    pub remote_home: Option<String>,
    #[serde(flatten, default)]
    pub extra: Extra,
}

impl Workspace {
    /// What the sidebar shows.
    pub fn display_name(&self) -> &str {
        self.custom_name.as_deref().unwrap_or(&self.host_alias)
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active_tab)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active_tab)
    }

    pub fn tab(&self, id: TabId) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    /// Select a tab by its stable displayed number.
    pub fn focus_tab_number(&mut self, number: u32) -> Option<TabId> {
        let idx = self.tabs.iter().position(|t| t.number == number)?;
        self.active_tab = idx;
        Some(self.tabs[idx].id)
    }

    pub fn cycle_tab(&mut self, forward: bool) -> Option<TabId> {
        let n = self.tabs.len();
        if n == 0 {
            return None;
        }
        self.active_tab = if forward {
            (self.active_tab + 1) % n
        } else {
            (self.active_tab + n - 1) % n
        };
        Some(self.tabs[self.active_tab].id)
    }

    /// Every pane in the workspace, across tabs.
    pub fn panes(&self) -> impl Iterator<Item = &Pane> {
        self.tabs.iter().flat_map(|t| t.panes.iter())
    }
}

/// The whole client-visible state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    /// The workspace whose tabs are on screen.
    #[serde(default)]
    pub active: Option<WorkspaceId>,
    /// Sidebar cursor. Distinct from `active`: you can move the cursor over
    /// hosts without switching to them, and only then press enter.
    #[serde(default)]
    pub selected: usize,
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: u16,
    #[serde(default = "default_true")]
    pub sidebar_visible: bool,
    /// Monotonic id source. Persisted so ids stay unique across a restore — a
    /// reused id would let a stale client apply output to the wrong pane.
    #[serde(default)]
    next_id: u64,
    #[serde(flatten, default)]
    pub extra: Extra,
}

fn default_version() -> u32 {
    SESSION_VERSION
}

fn default_sidebar_width() -> u16 {
    18
}

fn default_true() -> bool {
    true
}

impl Default for Session {
    fn default() -> Self {
        Session {
            version: SESSION_VERSION,
            workspaces: Vec::new(),
            active: None,
            selected: 0,
            sidebar_width: default_sidebar_width(),
            sidebar_visible: true,
            next_id: 1,
            extra: Extra::new(),
        }
    }
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` if this document was written by a newer `sshw`.
    ///
    /// We still load it — unknown fields are preserved, and the shapes we do
    /// understand are enough to draw — but the client should say so before the
    /// user loses a feature they configured elsewhere.
    pub fn is_future(&self) -> bool {
        self.version > SESSION_VERSION
    }

    fn alloc(&mut self) -> u64 {
        // A restored session may carry ids above `next_id` if the file was
        // edited; step over them rather than colliding.
        let highest = self
            .workspaces
            .iter()
            .flat_map(|w| {
                std::iter::once(w.id.0)
                    .chain(w.tabs.iter().map(|t| t.id.0))
                    .chain(w.tabs.iter().flat_map(|t| t.panes.iter().map(|p| p.id.0)))
            })
            .max()
            .unwrap_or(0);
        let id = self.next_id.max(highest + 1);
        self.next_id = id + 1;
        id
    }

    /// Open a workspace for `host_alias` with one tab holding one pane.
    pub fn open_workspace(
        &mut self,
        host_alias: impl Into<String>,
        first: PaneKind,
    ) -> WorkspaceId {
        let ws_id = WorkspaceId(self.alloc());
        let tab_id = TabId(self.alloc());
        let pane_id = PaneId(self.alloc());
        let number = smallest_free(self.workspaces.iter().map(|w| w.number));
        let tab = Tab::new(tab_id, 1, Pane::new(pane_id, 1, first));
        self.workspaces.push(Workspace {
            id: ws_id,
            number,
            host_alias: host_alias.into(),
            custom_name: None,
            tabs: vec![tab],
            active_tab: 0,
            conn: ConnState::Disconnected,
            remote_home: None,
            extra: Extra::new(),
        });
        self.active = Some(ws_id);
        self.selected = self.workspaces.len() - 1;
        ws_id
    }

    pub fn workspace(&self, id: WorkspaceId) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    pub fn workspace_mut(&mut self, id: WorkspaceId) -> Option<&mut Workspace> {
        self.workspaces.iter_mut().find(|w| w.id == id)
    }

    /// The first workspace for `alias`, since a host is opened at most once.
    pub fn workspace_by_host(&self, alias: &str) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.host_alias == alias)
    }

    pub fn active_workspace(&self) -> Option<&Workspace> {
        self.active.and_then(|id| self.workspace(id))
    }

    pub fn active_workspace_mut(&mut self) -> Option<&mut Workspace> {
        let id = self.active?;
        self.workspace_mut(id)
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.active_workspace().and_then(|w| w.active_tab())
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.active_workspace_mut().and_then(|w| w.active_tab_mut())
    }

    /// Close a workspace and everything under it.
    pub fn close_workspace(&mut self, id: WorkspaceId) -> bool {
        let Some(idx) = self.workspaces.iter().position(|w| w.id == id) else {
            return false;
        };
        self.workspaces.remove(idx);
        if self.active == Some(id) {
            self.active = self
                .workspaces
                .get(idx)
                .or_else(|| self.workspaces.last())
                .map(|w| w.id);
        }
        self.clamp_selection();
        true
    }

    /// Add a tab to the active workspace and make it current.
    pub fn new_tab(&mut self, first: PaneKind) -> Option<TabId> {
        let tab_id = TabId(self.alloc());
        let pane_id = PaneId(self.alloc());
        let ws = self.active_workspace_mut()?;
        let number = smallest_free(ws.tabs.iter().map(|t| t.number));
        ws.tabs
            .push(Tab::new(tab_id, number, Pane::new(pane_id, 1, first)));
        ws.active_tab = ws.tabs.len() - 1;
        Some(tab_id)
    }

    /// Close a tab. Closing the workspace's last tab closes the workspace: a
    /// host with no tabs has nothing to show and no way to be interacted with.
    pub fn close_tab(&mut self, ws_id: WorkspaceId, tab_id: TabId) -> bool {
        let emptied = {
            let Some(ws) = self.workspace_mut(ws_id) else {
                return false;
            };
            let Some(idx) = ws.tabs.iter().position(|t| t.id == tab_id) else {
                return false;
            };
            ws.tabs.remove(idx);
            if ws.tabs.is_empty() {
                true
            } else {
                ws.active_tab = ws.active_tab.min(ws.tabs.len() - 1);
                false
            }
        };
        if emptied {
            return self.close_workspace(ws_id);
        }
        true
    }

    /// Split the focused pane of the active tab.
    pub fn split_focused(&mut self, dir: Dir, kind: PaneKind) -> Option<PaneId> {
        let id = PaneId(self.alloc());
        let tab = self.active_tab_mut()?;
        let target = tab.focused?;
        tab.add_pane(id, kind, target, dir)
    }

    /// Locate a pane anywhere in the session.
    pub fn locate(&self, pane: PaneId) -> Option<(WorkspaceId, TabId)> {
        self.workspaces.iter().find_map(|w| {
            w.tabs
                .iter()
                .find(|t| t.pane(pane).is_some())
                .map(|t| (w.id, t.id))
        })
    }

    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.workspaces
            .iter()
            .flat_map(|w| w.tabs.iter())
            .find_map(|t| t.pane(id))
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.workspaces
            .iter_mut()
            .flat_map(|w| w.tabs.iter_mut())
            .find_map(|t| t.pane_mut(id))
    }

    /// Close a pane, cascading into the tab and workspace when they empty out.
    pub fn close_pane(&mut self, pane: PaneId) -> bool {
        let Some((ws_id, tab_id)) = self.locate(pane) else {
            return false;
        };
        let emptied = {
            let Some(ws) = self.workspace_mut(ws_id) else {
                return false;
            };
            let Some(tab) = ws.tab_mut(tab_id) else {
                return false;
            };
            tab.remove_pane(pane);
            tab.panes.is_empty()
        };
        if emptied {
            self.close_tab(ws_id, tab_id);
        }
        true
    }

    /// Focus a pane, switching workspace and tab if it lives elsewhere.
    pub fn focus_pane(&mut self, pane: PaneId) -> bool {
        let Some((ws_id, tab_id)) = self.locate(pane) else {
            return false;
        };
        self.active = Some(ws_id);
        if let Some(idx) = self.workspaces.iter().position(|w| w.id == ws_id) {
            self.selected = idx;
        }
        let Some(ws) = self.workspace_mut(ws_id) else {
            return false;
        };
        if let Some(idx) = ws.tabs.iter().position(|t| t.id == tab_id) {
            ws.active_tab = idx;
        }
        if let Some(tab) = ws.tab_mut(tab_id) {
            tab.focused = Some(pane);
            if tab.zoomed.is_some() {
                tab.zoomed = Some(pane);
            }
        }
        true
    }

    /// Move the sidebar cursor. Does not switch workspace — [`Session::activate_selected`] does.
    pub fn select(&mut self, delta: isize) {
        if self.workspaces.is_empty() {
            self.selected = 0;
            return;
        }
        let n = self.workspaces.len() as isize;
        let next = (self.selected as isize + delta).rem_euclid(n);
        self.selected = next as usize;
    }

    pub fn selected_workspace(&self) -> Option<&Workspace> {
        self.workspaces.get(self.selected)
    }

    pub fn activate_selected(&mut self) -> Option<WorkspaceId> {
        let id = self.workspaces.get(self.selected)?.id;
        self.active = Some(id);
        Some(id)
    }

    fn clamp_selection(&mut self) {
        self.selected = self.selected.min(self.workspaces.len().saturating_sub(1));
    }

    /// Serialise for `session.json`. Pretty-printed because users read and
    /// occasionally edit this file.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
}

/// Smallest positive integer not already in use — the stable-numbering rule.
fn smallest_free(used: impl Iterator<Item = u32>) -> u32 {
    let mut used: Vec<u32> = used.collect();
    used.sort_unstable();
    let mut n = 1;
    for u in used {
        match u.cmp(&n) {
            std::cmp::Ordering::Equal => n += 1,
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Greater => break,
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::RemoteUrl;

    fn session_with_three_panes() -> Session {
        let mut s = Session::new();
        s.open_workspace("lo-test", PaneKind::Browser { client_id: 1 });
        s.split_focused(Dir::Horizontal, PaneKind::RemoteShell)
            .unwrap();
        s.split_focused(Dir::Vertical, PaneKind::LocalShell)
            .unwrap();
        s
    }

    #[test]
    fn opening_a_workspace_gives_one_tab_and_one_pane() {
        let mut s = Session::new();
        let id = s.open_workspace("lo-test", PaneKind::RemoteShell);
        let ws = s.workspace(id).unwrap();
        assert_eq!(ws.display_name(), "lo-test");
        assert_eq!(ws.number, 1);
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].panes.len(), 1);
        assert_eq!(ws.tabs[0].panes[0].number, 1);
        assert_eq!(ws.tabs[0].focused, Some(ws.tabs[0].panes[0].id));
        assert_eq!(s.active, Some(id));
    }

    #[test]
    fn custom_name_overrides_the_alias_but_not_the_host() {
        let mut s = Session::new();
        let id = s.open_workspace("prod-eu-1", PaneKind::RemoteShell);
        s.workspace_mut(id).unwrap().custom_name = Some("prod".into());
        let ws = s.workspace(id).unwrap();
        assert_eq!(ws.display_name(), "prod");
        assert_eq!(ws.host_alias, "prod-eu-1");
    }

    #[test]
    fn ids_are_unique_and_never_reused() {
        let mut s = session_with_three_panes();
        let first = s.active_tab().unwrap().panes[0].id;
        let all: Vec<PaneId> = s.active_tab().unwrap().panes.iter().map(|p| p.id).collect();
        assert_eq!(all.len(), 3);

        s.close_pane(first);
        let new_id = s
            .split_focused(Dir::Horizontal, PaneKind::RemoteShell)
            .unwrap();
        assert!(!all.contains(&new_id), "id {new_id} was recycled");
    }

    #[test]
    fn pane_numbers_are_stable_and_fill_the_smallest_gap() {
        let mut s = session_with_three_panes();
        let nums: Vec<u32> = s
            .active_tab()
            .unwrap()
            .panes
            .iter()
            .map(|p| p.number)
            .collect();
        assert_eq!(nums, vec![1, 2, 3]);

        // Close pane 2; 1 and 3 must keep their numbers.
        let two = s.active_tab().unwrap().panes[1].id;
        s.close_pane(two);
        let kept: Vec<u32> = s
            .active_tab()
            .unwrap()
            .panes
            .iter()
            .map(|p| p.number)
            .collect();
        assert_eq!(kept, vec![1, 3]);

        // The next pane reuses the freed number, not `max + 1`.
        s.split_focused(Dir::Horizontal, PaneKind::RemoteShell)
            .unwrap();
        let mut after: Vec<u32> = s
            .active_tab()
            .unwrap()
            .panes
            .iter()
            .map(|p| p.number)
            .collect();
        after.sort_unstable();
        assert_eq!(after, vec![1, 2, 3]);
    }

    #[test]
    fn focus_number_addresses_the_stable_number() {
        let mut s = session_with_three_panes();
        let three = s.active_tab().unwrap().panes[2].id;
        let two = s.active_tab().unwrap().panes[1].id;
        s.close_pane(two);
        assert_eq!(s.active_tab_mut().unwrap().focus_number(3), Some(three));
        assert_eq!(s.active_tab_mut().unwrap().focus_number(2), None);
    }

    #[test]
    fn closing_the_last_pane_cascades_to_tab_and_workspace() {
        let mut s = Session::new();
        let ws = s.open_workspace("lo-test", PaneKind::RemoteShell);
        let pane = s.active_tab().unwrap().panes[0].id;
        assert!(s.close_pane(pane));
        assert!(s.workspace(ws).is_none(), "empty workspace must be dropped");
        assert!(s.workspaces.is_empty());
        assert_eq!(s.active, None);
        assert_eq!(s.selected, 0);
    }

    #[test]
    fn closing_a_pane_moves_focus_to_a_survivor() {
        let mut s = session_with_three_panes();
        let focused = s.active_tab().unwrap().focused.unwrap();
        s.close_pane(focused);
        let tab = s.active_tab().unwrap();
        let live = tab.focused.unwrap();
        assert!(tab.pane(live).is_some());
        assert!(tab.layout.contains(live));
    }

    #[test]
    fn zoom_follows_focus_and_covers_the_area() {
        let mut s = session_with_three_panes();
        let area = Rect::new(0, 0, 100, 40);
        let tab = s.active_tab_mut().unwrap();
        let focused = tab.focused.unwrap();
        assert_eq!(tab.toggle_zoom(), Some(focused));
        assert_eq!(tab.geometry(area), vec![(focused, area)]);

        let moved = tab.cycle_focus(true).unwrap();
        assert_eq!(tab.zoomed, Some(moved));
        assert_eq!(tab.geometry(area), vec![(moved, area)]);

        tab.toggle_zoom();
        assert_eq!(tab.geometry(area).len(), 3);
    }

    #[test]
    fn adding_a_pane_cancels_zoom() {
        let mut s = session_with_three_panes();
        s.active_tab_mut().unwrap().toggle_zoom();
        s.split_focused(Dir::Horizontal, PaneKind::RemoteShell)
            .unwrap();
        assert_eq!(s.active_tab().unwrap().zoomed, None);
    }

    #[test]
    fn tabs_are_numbered_stably_too() {
        let mut s = Session::new();
        s.open_workspace("lo-test", PaneKind::RemoteShell);
        let t2 = s.new_tab(PaneKind::RemoteShell).unwrap();
        let t3 = s.new_tab(PaneKind::RemoteShell).unwrap();
        let ws_id = s.active.unwrap();
        assert_eq!(
            s.workspace(ws_id)
                .unwrap()
                .tabs
                .iter()
                .map(|t| t.number)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        s.close_tab(ws_id, t2);
        assert_eq!(s.workspace(ws_id).unwrap().tab(t3).unwrap().number, 3);
        assert_eq!(
            s.workspace_mut(ws_id).unwrap().focus_tab_number(3),
            Some(t3)
        );
    }

    #[test]
    fn sidebar_selection_wraps_and_survives_closing() {
        let mut s = Session::new();
        s.open_workspace("a", PaneKind::RemoteShell);
        let b = s.open_workspace("b", PaneKind::RemoteShell);
        s.open_workspace("c", PaneKind::RemoteShell);
        assert_eq!(s.selected, 2);
        s.select(1);
        assert_eq!(s.selected_workspace().unwrap().host_alias, "a");
        s.select(-1);
        assert_eq!(s.selected_workspace().unwrap().host_alias, "c");

        s.close_workspace(b);
        assert!(s.selected < s.workspaces.len());
        assert_eq!(s.workspaces.len(), 2);
    }

    #[test]
    fn focus_pane_switches_workspace_and_tab() {
        let mut s = Session::new();
        let a = s.open_workspace("a", PaneKind::RemoteShell);
        let target = s.active_tab().unwrap().panes[0].id;
        s.open_workspace("b", PaneKind::RemoteShell);
        s.new_tab(PaneKind::RemoteShell);

        assert!(s.focus_pane(target));
        assert_eq!(s.active, Some(a));
        assert_eq!(s.active_tab().unwrap().focused, Some(target));
        assert_eq!(s.locate(target).map(|(w, _)| w), Some(a));
    }

    #[test]
    fn directional_focus_through_the_session() {
        let mut s = Session::new();
        s.open_workspace("lo-test", PaneKind::Browser { client_id: 1 });
        let left = s.active_tab().unwrap().focused.unwrap();
        let right = s
            .split_focused(Dir::Horizontal, PaneKind::RemoteShell)
            .unwrap();
        let area = Rect::new(0, 0, 80, 24);
        let tab = s.active_tab_mut().unwrap();
        assert_eq!(tab.focus_dir(area, Direction::Left), Some(left));
        assert_eq!(tab.focus_dir(area, Direction::Right), Some(right));
        assert_eq!(tab.focus_dir(area, Direction::Up), None);
        assert_eq!(tab.focused, Some(right));
    }

    #[test]
    fn session_serde_round_trip() {
        let mut s = session_with_three_panes();
        s.open_workspace("prod", PaneKind::RemoteShell);
        s.new_tab(PaneKind::Editor {
            target: RemoteUrl::new("prod", "/srv/api/main.rs").unwrap(),
        });
        s.active_workspace_mut().unwrap().remote_home = Some("/home/claude".into());
        s.active_workspace_mut().unwrap().conn = ConnState::Connected;
        s.sidebar_width = 24;
        s.sidebar_visible = false;

        let json = s.to_json().unwrap();
        let back = Session::from_json(&json).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.version, SESSION_VERSION);
        assert!(!back.is_future());
    }

    #[test]
    fn editor_panes_are_titled_by_file_name() {
        let mut s = Session::new();
        s.open_workspace(
            "prod",
            PaneKind::Editor {
                target: RemoteUrl::new("prod", "/srv/api/main.rs").unwrap(),
            },
        );
        assert_eq!(s.active_tab().unwrap().panes[0].title, "main.rs");
        assert_eq!(s.active_tab().unwrap().display_name(), "main.rs");
    }

    #[test]
    fn unknown_fields_survive_a_load_and_save() {
        let mut s = Session::new();
        s.open_workspace("lo-test", PaneKind::RemoteShell);
        let json = s.to_json().unwrap();

        // Pretend a newer sshw wrote extra keys at every level.
        let mut doc: Value = serde_json::from_str(&json).unwrap();
        doc["theme"] = Value::from("gruvbox");
        doc["workspaces"][0]["pinned"] = Value::from(true);
        doc["workspaces"][0]["tabs"][0]["colour"] = Value::from(4);
        doc["workspaces"][0]["tabs"][0]["panes"][0]["scrollback"] = Value::from(10_000);
        let doc = serde_json::to_string(&doc).unwrap();

        let loaded = Session::from_json(&doc).unwrap();
        assert_eq!(loaded.extra.get("theme").unwrap(), "gruvbox");
        let ws = &loaded.workspaces[0];
        assert_eq!(ws.extra.get("pinned").unwrap(), true);
        assert_eq!(ws.tabs[0].extra.get("colour").unwrap(), 4);
        assert_eq!(ws.tabs[0].panes[0].extra.get("scrollback").unwrap(), 10_000);

        // …and are written back out rather than dropped.
        let resaved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
        assert_eq!(resaved["theme"], Value::from("gruvbox"));
        assert_eq!(
            resaved["workspaces"][0]["tabs"][0]["colour"],
            Value::from(4)
        );
    }

    #[test]
    fn a_future_version_still_loads_but_is_flagged() {
        let mut s = Session::new();
        s.open_workspace("lo-test", PaneKind::RemoteShell);
        let mut doc: Value = serde_json::from_str(&s.to_json().unwrap()).unwrap();
        doc["version"] = Value::from(SESSION_VERSION + 1);
        let loaded = Session::from_json(&serde_json::to_string(&doc).unwrap()).unwrap();
        assert!(loaded.is_future());
        assert_eq!(loaded.workspaces.len(), 1);
    }

    #[test]
    fn defaults_fill_in_a_minimal_document() {
        let loaded = Session::from_json("{}").unwrap();
        assert_eq!(loaded.version, SESSION_VERSION);
        assert_eq!(loaded.sidebar_width, 18);
        assert!(loaded.sidebar_visible);
        assert!(loaded.workspaces.is_empty());
    }

    #[test]
    fn hand_edited_ids_do_not_collide() {
        let mut s = Session::new();
        s.open_workspace("lo-test", PaneKind::RemoteShell);
        // Someone bumped an id far past `next_id`.
        s.active_tab_mut().unwrap().panes[0].id = PaneId(9_000);
        let tab = s.active_tab_mut().unwrap();
        tab.layout = Layout::new(PaneId(9_000));
        tab.focused = Some(PaneId(9_000));
        let fresh = s
            .split_focused(Dir::Horizontal, PaneKind::RemoteShell)
            .unwrap();
        assert!(fresh.0 > 9_000, "allocator must step over restored ids");
    }

    #[test]
    fn smallest_free_picks_gaps() {
        assert_eq!(smallest_free([].into_iter()), 1);
        assert_eq!(smallest_free([1, 2, 3].into_iter()), 4);
        assert_eq!(smallest_free([1, 3].into_iter()), 2);
        assert_eq!(smallest_free([2, 3].into_iter()), 1);
        assert_eq!(smallest_free([3, 1].into_iter()), 2);
    }
}
