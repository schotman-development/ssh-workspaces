//! `~/.config/sshw/config.toml`.
//!
//! Deliberately Herdr-shaped so an existing `[theme]` block pastes across.
//! Every field is optional; a missing file is not an error, it is the default.
//!
//! Two rules this file exists to keep:
//!
//! - Everything the shipped example documents must parse. `sshw --default-config`
//!   is the documented way to start a config, so a section the parser rejects
//!   turns that instruction into "and now sshw will not start".
//! - Anything unrecognised is an error, not a shrug. A typo'd key that is
//!   silently ignored is a setting the user believes they changed.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::runtime::Commands;
use crate::theme::{Custom, Theme};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub theme: ThemeConfig,
    pub ui: Ui,
    pub keys: Keys,
    pub editor: Editor,
    pub browse: Browse,
    pub ssh: Ssh,
    /// Per-host overrides, keyed by `~/.ssh/config` alias.
    pub hosts: BTreeMap<String, HostConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    /// One of [`Theme::NAMES`].
    pub name: Option<String>,
    pub custom: Custom,
}

/// Everything sshw will do differently for one host.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostConfig {
    /// Where a new browser pane starts, instead of the remote `$HOME`.
    pub default_dir: Option<String>,
    /// Sidebar accent, so prod never looks like staging.
    pub color: Option<String>,
    pub autoconnect: bool,
    /// Override the browser found by the probe, e.g. for a box with `lf`.
    pub browse: Option<String>,
    /// Override the local editor for this host.
    pub editor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ui {
    pub sidebar_width: u16,
    pub sidebar_visible: bool,
    /// Show the live remote path from `ya sub` on each host row.
    pub show_remote_path: bool,
    pub pane_borders: bool,
    /// Hide the tab row when a workspace has exactly one tab.
    pub hide_tab_bar_when_single_tab: bool,
    /// Ask before closing a workspace.
    pub confirm_close: bool,
    pub toast: ToastConfig,
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            sidebar_width: 26,
            sidebar_visible: true,
            show_remote_path: true,
            pane_borders: true,
            hide_tab_bar_when_single_tab: false,
            confirm_close: true,
            toast: ToastConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToastConfig {
    pub mode: ToastMode,
}

impl Default for ToastConfig {
    fn default() -> Self {
        Self {
            mode: ToastMode::Sshw,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToastMode {
    /// No pop-ups at all.
    Off,
    /// In-app toasts.
    Sshw,
    /// Ask the outer terminal for a desktop notification (OSC 777).
    Terminal,
}

#[derive(Debug, Clone, Deserialize)]
// No `deny_unknown_fields`: it cannot see through `flatten`, and every action
// binding arrives through the flattened map. `validate_bindings` rejects an
// unknown name instead, with the list of real ones.
#[serde(default)]
pub struct Keys {
    /// Same default as Herdr, so muscle memory carries over.
    pub prefix: String,
    /// Custom commands, run from prefix mode.
    pub command: Vec<CustomCommand>,
    /// Action rebindings: `action_name = "key"`. Validated against the known
    /// action list, so a misspelled action is reported rather than ignored.
    #[serde(flatten)]
    pub bindings: BTreeMap<String, String>,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            prefix: "ctrl+b".to_string(),
            command: Vec::new(),
            bindings: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomCommand {
    pub key: String,
    #[serde(default)]
    pub kind: CommandKind,
    pub command: String,
    /// Run it on the focused workspace's host instead of locally.
    #[serde(default)]
    pub host: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandKind {
    /// Detached, in the background.
    Shell,
    /// A temporary pane that closes when the command exits.
    #[default]
    Pane,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Editor {
    pub command: String,
    pub args: Vec<String>,
    /// `hover` opens the highlighted entry, falling back to the directory;
    /// `cwd` always opens the directory.
    pub open_target: OpenTarget,
    /// Reuse one editor daemon per host instead of a pane per handoff.
    pub reuse_daemon: bool,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            command: "fresh".to_string(),
            args: vec!["--no-upgrade-check".to_string()],
            open_target: OpenTarget::Hover,
            reuse_daemon: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenTarget {
    Hover,
    Cwd,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Browse {
    /// Override the browser found by the probe.
    pub command: Option<String>,
    /// Events sshw subscribes to on each host.
    pub events: Vec<String>,
}

impl Default for Browse {
    fn default() -> Self {
        Self {
            command: None,
            events: vec!["cd".to_string(), "hover".to_string()],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ssh {
    /// Connect every known host on startup instead of on first use.
    pub autoconnect: bool,
    /// Seconds a ControlMaster lingers after its last use.
    pub control_persist: u32,
    /// Reconnect automatically when a master drops.
    pub reconnect: bool,
}

impl Default for Ssh {
    fn default() -> Self {
        Self {
            autoconnect: false,
            control_persist: 600,
            reconnect: true,
        }
    }
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        directories::BaseDirs::new().map(|d| d.home_dir().join(".config/sshw/config.toml"))
    }

    /// Load config, or defaults when there is none.
    ///
    /// A *malformed* config is an error rather than a silent fallback: starting
    /// with settings the user did not ask for is worse than refusing to start.
    pub fn load() -> Result<Self> {
        let Some(path) = Self::path() else {
            return Ok(Self::default());
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("reading {}", path.display()));
            }
        };
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()
            .with_context(|| format!("in {}", path.display()))?;
        Ok(cfg)
    }

    /// Catch settings that parse but cannot mean anything.
    pub fn validate(&self) -> Result<()> {
        if let Some(name) = &self.theme.name
            && Theme::builtin(name).is_none()
        {
            anyhow::bail!(
                "unknown theme {name:?} — built-ins are: {}",
                Theme::NAMES.join(", ")
            );
        }
        // Resolving here rather than at draw time means a bad colour is a
        // startup error with a line number, not a silently ignored token.
        self.theme()
            .map_err(|err| anyhow::anyhow!("[theme.custom] {err}"))?;

        if crate::keys::parse_key(&self.keys.prefix).is_none() {
            anyhow::bail!("[keys] prefix = {:?} is not a key", self.keys.prefix);
        }
        crate::keys::validate_bindings(&self.keys.bindings)?;
        for command in &self.keys.command {
            // Custom commands are prefix-mode too, so accept the documented
            // "prefix+alt+g" spelling as well as a bare "alt+g".
            let bare = command.key.strip_prefix("prefix+").unwrap_or(&command.key);
            if crate::keys::parse_key(bare).is_none() {
                anyhow::bail!("[[keys.command]] key = {:?} is not a key", command.key);
            }
        }
        for (alias, host) in &self.hosts {
            if let Some(colour) = &host.color
                && crate::theme::parse_colour(colour).is_none()
            {
                anyhow::bail!("[hosts.{alias}] color = {colour:?} is not a colour");
            }
        }
        Ok(())
    }

    /// The resolved palette.
    pub fn theme(&self) -> Result<Theme, String> {
        let base = match &self.theme.name {
            Some(name) => Theme::builtin(name).ok_or_else(|| format!("unknown theme {name:?}"))?,
            None => Theme::default(),
        };
        let mut theme = base;
        theme.override_with(&self.theme.custom)?;
        Ok(theme)
    }

    pub fn commands(&self) -> Commands {
        Commands {
            editor: self.editor.command.clone(),
            editor_args: self.editor.args.clone(),
            browse: self.browse.command.clone(),
            start_dir: None,
        }
    }

    /// Per-host settings, or defaults for a host with no block.
    pub fn host(&self, alias: &str) -> HostConfig {
        self.hosts.get(alias).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_config_is_all_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.keys.prefix, "ctrl+b");
        assert_eq!(cfg.editor.command, "fresh");
        assert_eq!(cfg.ui.sidebar_width, 26);
        cfg.validate().unwrap();
    }

    /// The regression that started this: `sshw --default-config` is the
    /// documented way to create a config, and the file it printed did not parse.
    /// Anyone who followed the instructions got an sshw that refused to start.
    #[test]
    fn the_shipped_example_config_parses_and_validates() {
        let example = include_str!("../default-config.toml");
        let cfg: Config =
            toml::from_str(example).expect("the config we ship must parse with the parser we ship");
        cfg.validate().expect("and it must validate");
    }

    /// Stronger: uncommenting the example must also work, since every line in
    /// it is an instruction to the user.
    #[test]
    fn the_example_still_parses_with_its_settings_uncommented() {
        let example = include_str!("../default-config.toml");
        let uncommented: String = example
            .lines()
            .map(|line| {
                let trimmed = line.trim_start();
                // Only uncomment `# key = value` and `# [section]` lines, not prose.
                // A settings line is `# key = <complete toml value>` and nothing
                // else; prose that happens to contain "=" must stay commented.
                let is_setting = trimmed
                    .strip_prefix("# ")
                    .map(|rest| {
                        if rest.starts_with('[') && rest.ends_with(']') {
                            return true;
                        }
                        let Some((key, value)) = rest.split_once(" = ") else {
                            return false;
                        };
                        let key_ok = !key.is_empty()
                            && key
                                .chars()
                                .all(|c| c.is_ascii_lowercase() || c == '_' || c == '.');
                        let value = value.trim();
                        let value_ok = (value.starts_with('"') && value.ends_with('"'))
                            || (value.starts_with('[') && value.ends_with(']'))
                            || value == "true"
                            || value == "false"
                            || value.parse::<u64>().is_ok();
                        key_ok && value_ok
                    })
                    .unwrap_or(false);
                if is_setting {
                    let indent = &line[..line.len() - trimmed.len()];
                    format!("{indent}{}", trimmed.trim_start_matches("# "))
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let cfg: Config = toml::from_str(&uncommented)
            .unwrap_or_else(|e| panic!("uncommented example failed to parse: {e}"));
        cfg.validate().expect("uncommented example must validate");
    }

    #[test]
    fn a_partial_config_keeps_the_other_defaults() {
        let cfg: Config = toml::from_str(
            r#"
            [editor]
            command = "hx"
            args = []
            [ui]
            sidebar_width = 40
            "#,
        )
        .unwrap();
        assert_eq!(cfg.editor.command, "hx");
        assert!(cfg.editor.args.is_empty());
        assert_eq!(cfg.ui.sidebar_width, 40);
        assert!(cfg.ui.pane_borders);
        assert_eq!(cfg.keys.prefix, "ctrl+b");
    }

    #[test]
    fn a_typo_is_reported_rather_than_ignored() {
        let err = toml::from_str::<Config>("[ui]\nsidebar_with = 40\n").unwrap_err();
        assert!(err.to_string().contains("sidebar_with"), "{err}");
    }

    #[test]
    fn a_herdr_theme_block_is_accepted() {
        let cfg: Config = toml::from_str(
            r##"
            [theme]
            name = "catppuccin-latte"
            [theme.custom]
            panel_bg = "reset"
            accent = "#d97757"
            surface0 = "#f0eee6"
            "##,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.theme().unwrap().panel_bg, None);
    }

    #[test]
    fn an_unknown_theme_name_is_refused_with_the_list() {
        let cfg: Config = toml::from_str("[theme]\nname = \"solarised\"\n").unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("solarised") && err.contains("catppuccin"),
            "{err}"
        );
    }

    #[test]
    fn per_host_blocks_are_read() {
        let cfg: Config = toml::from_str(
            r##"
            [hosts.prod]
            default_dir = "~/srv/api"
            color = "#cc2f1f"
            browse = "lf"
            "##,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.host("prod").default_dir.as_deref(), Some("~/srv/api"));
        assert_eq!(cfg.host("prod").browse.as_deref(), Some("lf"));
        // A host with no block still answers.
        assert!(cfg.host("staging").default_dir.is_none());
    }

    #[test]
    fn a_bad_host_colour_is_refused() {
        let cfg: Config = toml::from_str("[hosts.prod]\ncolor = \"burgundy\"\n").unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("burgundy"));
    }

    #[test]
    fn custom_commands_and_rebindings_parse_together() {
        let cfg: Config = toml::from_str(
            r#"
            [keys]
            prefix = "ctrl+a"
            open_in_editor = "ctrl+o"
            [[keys.command]]
            key = "prefix+alt+g"
            kind = "pane"
            command = "lazygit"
            host = true
            "#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.keys.prefix, "ctrl+a");
        assert_eq!(cfg.keys.bindings.get("open_in_editor").unwrap(), "ctrl+o");
        assert_eq!(cfg.keys.command[0].command, "lazygit");
        assert!(cfg.keys.command[0].host);
    }

    #[test]
    fn a_misspelled_action_is_reported() {
        let cfg: Config = toml::from_str("[keys]\nopen_in_editr = \"ctrl+o\"\n").unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("open_in_editr"), "{err}");
    }
}
