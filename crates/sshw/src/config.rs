//! `~/.config/sshw/config.toml`.
//!
//! Deliberately Herdr-shaped so an existing `[theme]` block pastes across. Every
//! field is optional; a missing file is not an error, it is the default.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::runtime::Commands;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub ui: Ui,
    pub keys: Keys,
    pub editor: Editor,
    pub browse: Browse,
    pub ssh: Ssh,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ui {
    pub sidebar_width: u16,
    pub sidebar_visible: bool,
    /// Show the live remote path from `ya sub` on each host row.
    pub show_remote_path: bool,
    pub pane_borders: bool,
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            sidebar_width: 26,
            sidebar_visible: true,
            show_remote_path: true,
            pane_borders: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Keys {
    /// Same default as Herdr, so muscle memory carries over.
    pub prefix: String,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            prefix: "ctrl+b".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Editor {
    pub command: String,
    pub args: Vec<String>,
    /// `hover` opens the highlighted entry, falling back to the directory;
    /// `cwd` always opens the directory.
    pub open_target: OpenTarget,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            command: "fresh".to_string(),
            args: vec!["--no-upgrade-check".to_string()],
            open_target: OpenTarget::Hover,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenTarget {
    Hover,
    Cwd,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Browse {
    /// Override the browser found by the probe, e.g. for a host with `lf`.
    pub command: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct Ssh {
    /// Connect every known host on startup instead of on first use.
    pub autoconnect: bool,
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
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn commands(&self) -> Commands {
        Commands {
            editor: self.editor.command.clone(),
            editor_args: self.editor.args.clone(),
            browse: self.browse.command.clone(),
        }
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
        // deny_unknown_fields: silently ignoring `sidebar_with` would leave the
        // user staring at a setting that does nothing.
        let err = toml::from_str::<Config>("[ui]\nsidebar_with = 40\n").unwrap_err();
        assert!(err.to_string().contains("sidebar_with"), "{err}");
    }
}
