//! Prefix-key input model.
//!
//! sshw is mostly transparent: keys go to whatever is running in the focused
//! pane, because that program — Yazi, Fresh, a shell — is the thing the user is
//! actually talking to. Only after the prefix key does sshw interpret anything
//! itself. That is the tmux and Herdr model, and it is the reason a full-screen
//! remote app can be driven through sshw without its bindings being eaten.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use sshw_proto::{Dir, Direction};

/// Something sshw does to itself, as opposed to bytes forwarded to a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    Help,
    HostPicker,
    CloseWorkspace,
    NextWorkspace,
    PrevWorkspace,

    NewTab,
    CloseTab,
    NextTab,
    PrevTab,
    SelectTab(u32),

    Split(Dir),
    ClosePane,
    Zoom,
    Focus(Direction),
    CycledPane,

    ToggleSidebar,
    /// The whole point: hand Yazi's current path to the editor.
    OpenInEditor,
    NewBrowser,
    NewRemoteShell,
    NewLocalShell,
    Reconnect,
}

/// Parse a binding string like `ctrl+b`, `f12`, `esc`.
pub fn parse_key(spec: &str) -> Option<(KeyModifiers, KeyCode)> {
    let spec = spec.trim().to_ascii_lowercase();
    let mut mods = KeyModifiers::NONE;
    let mut parts: Vec<&str> = spec.split('+').collect();
    let key = parts.pop()?;
    for part in parts {
        match part {
            "ctrl" => mods |= KeyModifiers::CONTROL,
            "alt" => mods |= KeyModifiers::ALT,
            "shift" => mods |= KeyModifiers::SHIFT,
            "cmd" | "super" => mods |= KeyModifiers::SUPER,
            _ => return None,
        }
    }
    let code = match key {
        "esc" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "enter" => KeyCode::Enter,
        "space" => KeyCode::Char(' '),
        "minus" => KeyCode::Char('-'),
        "backtick" => KeyCode::Char('`'),
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        other if other.len() == 1 => KeyCode::Char(other.chars().next()?),
        other if other.starts_with('f') => other[1..].parse().ok().map(KeyCode::F)?,
        _ => return None,
    };
    Some((mods, code))
}

/// Does this event match the configured prefix?
pub fn is_prefix(event: &KeyEvent, prefix: (KeyModifiers, KeyCode)) -> bool {
    let (mods, code) = prefix;
    // Compare only the modifiers we care about: terminals set KEYPAD and others
    // unpredictably, and requiring exact equality makes bindings flaky.
    let relevant = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER;
    (event.modifiers & relevant) == (mods & relevant) && event.code == code
}

/// Every action's config name, paired with the action.
///
/// This table is the single source of truth for what `[keys]` accepts. A name
/// here is bindable; a name not here is a typo, and is reported as one.
pub const ACTION_NAMES: &[(&str, Action)] = &[
    ("detach", Action::Quit),
    ("help", Action::Help),
    ("workspace_picker", Action::HostPicker),
    ("close_workspace", Action::CloseWorkspace),
    ("next_workspace", Action::NextWorkspace),
    ("previous_workspace", Action::PrevWorkspace),
    ("new_tab", Action::NewTab),
    ("close_tab", Action::CloseTab),
    ("next_tab", Action::NextTab),
    ("previous_tab", Action::PrevTab),
    ("split_vertical", Action::Split(Dir::Vertical)),
    ("split_horizontal", Action::Split(Dir::Horizontal)),
    ("close_pane", Action::ClosePane),
    ("zoom", Action::Zoom),
    ("focus_pane_left", Action::Focus(Direction::Left)),
    ("focus_pane_down", Action::Focus(Direction::Down)),
    ("focus_pane_up", Action::Focus(Direction::Up)),
    ("focus_pane_right", Action::Focus(Direction::Right)),
    ("cycle_pane_next", Action::CycledPane),
    ("toggle_sidebar", Action::ToggleSidebar),
    ("open_in_editor", Action::OpenInEditor),
    ("new_browser_pane", Action::NewBrowser),
    ("new_remote_shell", Action::NewRemoteShell),
    ("new_local_shell", Action::NewLocalShell),
    ("reconnect_host", Action::Reconnect),
];

/// Reject `[keys]` entries that name no action, or no key.
pub fn validate_bindings(
    bindings: &std::collections::BTreeMap<String, String>,
) -> anyhow::Result<()> {
    for (name, key) in bindings {
        // `prefix` and `command` are handled as their own config fields.
        if name == "prefix" || name == "command" {
            continue;
        }
        if !ACTION_NAMES.iter().any(|(n, _)| n == name) {
            anyhow::bail!(
                "[keys] {name:?} is not an action — try one of: {}",
                ACTION_NAMES
                    .iter()
                    .map(|(n, _)| *n)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        // "prefix+e" is the documented spelling; the prefix part is implied,
        // since every action binding is read in prefix mode.
        let bare = key.strip_prefix("prefix+").unwrap_or(key);
        if parse_key(bare).is_none() {
            anyhow::bail!("[keys] {name} = {key:?} is not a key");
        }
    }
    Ok(())
}

/// Prefix-mode bindings: the defaults, with the user's overrides applied.
#[derive(Debug, Clone, Default)]
pub struct Keymap {
    overrides: Vec<((KeyModifiers, KeyCode), Action)>,
}

impl Keymap {
    pub fn from_config(bindings: &std::collections::BTreeMap<String, String>) -> Self {
        let mut overrides = Vec::new();
        for (name, key) in bindings {
            let Some((_, action)) = ACTION_NAMES.iter().find(|(n, _)| n == name) else {
                continue;
            };
            let bare = key.strip_prefix("prefix+").unwrap_or(key);
            if let Some(parsed) = parse_key(bare) {
                overrides.push((parsed, *action));
            }
        }
        Keymap { overrides }
    }

    /// Resolve a key pressed after the prefix. Overrides win over defaults.
    pub fn resolve(&self, event: &KeyEvent) -> Option<Action> {
        let relevant = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER;
        for ((mods, code), action) in &self.overrides {
            if *code == event.code && (event.modifiers & relevant) == (*mods & relevant) {
                return Some(*action);
            }
        }
        resolve(event)
    }
}

/// Resolve a key pressed *after* the prefix.
///
/// Defaults match Herdr's wherever an equivalent exists, plus the sshw-specific
/// ones: `e` for the editor handoff, `y` for a Yazi pane.
pub fn resolve(event: &KeyEvent) -> Option<Action> {
    let shift = event.modifiers.contains(KeyModifiers::SHIFT);
    Some(match event.code {
        KeyCode::Char('?') => Action::Help,
        KeyCode::Char('q') => Action::Quit,
        KeyCode::Char('w') if !shift => Action::HostPicker,
        KeyCode::Char('W') | KeyCode::Char('D') => Action::CloseWorkspace,
        KeyCode::Char('d') if shift => Action::CloseWorkspace,

        KeyCode::Char('c') => Action::NewTab,
        KeyCode::Char('X') => Action::CloseTab,
        KeyCode::Char('n') if !shift => Action::NextTab,
        KeyCode::Char('p') if !shift => Action::PrevTab,
        KeyCode::Char(c @ '1'..='9') => Action::SelectTab(c.to_digit(10)?),

        KeyCode::Char('v') => Action::Split(Dir::Vertical),
        KeyCode::Char('-') => Action::Split(Dir::Horizontal),
        KeyCode::Char('x') if !shift => Action::ClosePane,
        KeyCode::Char('z') => Action::Zoom,
        KeyCode::Char('h') | KeyCode::Left => Action::Focus(Direction::Left),
        KeyCode::Char('j') | KeyCode::Down => Action::Focus(Direction::Down),
        KeyCode::Char('k') | KeyCode::Up => Action::Focus(Direction::Up),
        KeyCode::Char('l') | KeyCode::Right => Action::Focus(Direction::Right),
        KeyCode::Tab => Action::CycledPane,

        KeyCode::Char('b') => Action::ToggleSidebar,
        KeyCode::Char('e') => Action::OpenInEditor,
        KeyCode::Char('y') => Action::NewBrowser,
        KeyCode::Enter if !shift => Action::NewRemoteShell,
        KeyCode::Enter => Action::NewLocalShell,
        KeyCode::Char('R') => Action::Reconnect,
        KeyCode::Char('[') => Action::PrevWorkspace,
        KeyCode::Char(']') => Action::NextWorkspace,
        _ => return None,
    })
}

/// The bytes a key event should become when forwarded to a pane.
///
/// This is where a TUI either feels native or does not: Yazi's arrow keys, a
/// shell's Ctrl-C, and Fresh's Alt-chords all arrive here and must come out the
/// other side byte-identical to what the outer terminal would have sent.
pub fn encode(event: &KeyEvent, application_cursor: bool) -> Vec<u8> {
    let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
    let alt = event.modifiers.contains(KeyModifiers::ALT);

    let base: Vec<u8> = match event.code {
        KeyCode::Char(c) => {
            if ctrl {
                // Ctrl maps into the C0 range: @ABC… -> 0..; ? -> DEL.
                let upper = c.to_ascii_uppercase();
                match upper {
                    '@'..='_' => vec![(upper as u8) - 0x40],
                    '?' => vec![0x7f],
                    ' ' => vec![0],
                    _ => c.to_string().into_bytes(),
                }
            } else {
                c.to_string().into_bytes()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Esc => vec![0x1b],
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        // Application cursor mode swaps the CSI introducer for SS3. Full-screen
        // programs turn it on, and getting it wrong makes arrows print letters.
        KeyCode::Up => arrow(b'A', application_cursor),
        KeyCode::Down => arrow(b'B', application_cursor),
        KeyCode::Right => arrow(b'C', application_cursor),
        KeyCode::Left => arrow(b'D', application_cursor),
        KeyCode::F(n @ 1..=4) => vec![0x1b, b'O', b'P' + (n - 1)],
        KeyCode::F(n @ 5..=12) => {
            const CODES: [u8; 8] = [15, 17, 18, 19, 20, 21, 23, 24];
            format!("\x1b[{}~", CODES[(n - 5) as usize]).into_bytes()
        }
        _ => return Vec::new(),
    };

    if alt && !base.is_empty() {
        // Alt is transmitted as ESC-prefix, which is what terminals actually do.
        let mut out = vec![0x1b];
        out.extend(base);
        return out;
    }
    base
}

fn arrow(letter: u8, application: bool) -> Vec<u8> {
    vec![0x1b, if application { b'O' } else { b'[' }, letter]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn with(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn prefix_parses_the_documented_spellings() {
        assert_eq!(
            parse_key("ctrl+b"),
            Some((KeyModifiers::CONTROL, KeyCode::Char('b')))
        );
        assert_eq!(parse_key("f12"), Some((KeyModifiers::NONE, KeyCode::F(12))));
        assert_eq!(parse_key("esc"), Some((KeyModifiers::NONE, KeyCode::Esc)));
        assert_eq!(parse_key("nonsense+b"), None);
    }

    #[test]
    fn ctrl_c_becomes_the_interrupt_byte() {
        // If this regresses, no pane can be interrupted and the app feels broken.
        assert_eq!(
            encode(&with(KeyCode::Char('c'), KeyModifiers::CONTROL), false),
            vec![3]
        );
        assert_eq!(
            encode(&with(KeyCode::Char('d'), KeyModifiers::CONTROL), false),
            vec![4]
        );
    }

    #[test]
    fn arrows_respect_application_cursor_mode() {
        assert_eq!(encode(&key(KeyCode::Up), false), b"\x1b[A".to_vec());
        assert_eq!(encode(&key(KeyCode::Up), true), b"\x1bOA".to_vec());
    }

    #[test]
    fn alt_is_sent_as_an_escape_prefix() {
        assert_eq!(
            encode(&with(KeyCode::Char('f'), KeyModifiers::ALT), false),
            vec![0x1b, b'f']
        );
    }

    #[test]
    fn enter_is_carriage_return_not_newline() {
        // A shell fed \n instead of \r does not run the line.
        assert_eq!(encode(&key(KeyCode::Enter), false), vec![b'\r']);
    }

    #[test]
    fn the_handoff_and_browser_bindings_resolve() {
        assert_eq!(
            resolve(&key(KeyCode::Char('e'))),
            Some(Action::OpenInEditor)
        );
        assert_eq!(resolve(&key(KeyCode::Char('y'))), Some(Action::NewBrowser));
        assert_eq!(resolve(&key(KeyCode::Char('z'))), Some(Action::Zoom));
        assert_eq!(
            resolve(&key(KeyCode::Char('5'))),
            Some(Action::SelectTab(5))
        );
    }

    #[test]
    fn prefix_matching_ignores_irrelevant_modifier_bits() {
        let prefix = (KeyModifiers::CONTROL, KeyCode::Char('b'));
        // Shift is not one of the modifiers we discriminate on, so a terminal
        // that reports it alongside Ctrl must still trigger the prefix.
        let event = with(
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert!(is_prefix(&event, prefix));
        // A genuinely different chord still must not.
        assert!(!is_prefix(
            &with(KeyCode::Char('b'), KeyModifiers::ALT),
            prefix
        ));
    }
}

#[cfg(test)]
mod keymap_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn a_rebinding_from_config_actually_resolves() {
        let mut bindings = BTreeMap::new();
        bindings.insert("open_in_editor".to_string(), "o".to_string());
        let map = Keymap::from_config(&bindings);
        let event = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE);
        assert_eq!(map.resolve(&event), Some(Action::OpenInEditor));
    }

    #[test]
    fn the_prefix_prefixed_spelling_works_too() {
        let mut bindings = BTreeMap::new();
        bindings.insert("new_browser_pane".to_string(), "prefix+g".to_string());
        let map = Keymap::from_config(&bindings);
        let event = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE);
        assert_eq!(map.resolve(&event), Some(Action::NewBrowser));
    }

    #[test]
    fn defaults_still_apply_where_nothing_was_rebound() {
        let map = Keymap::from_config(&BTreeMap::new());
        let event = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE);
        assert_eq!(map.resolve(&event), Some(Action::OpenInEditor));
    }
}
