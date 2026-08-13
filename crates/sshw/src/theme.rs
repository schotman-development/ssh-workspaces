//! Colour.
//!
//! Deliberately Herdr-shaped, down to the token names, so an existing
//! `[theme.custom]` block pastes across unchanged.
//!
//! Every token resolves to a concrete colour at load time. Nothing downstream
//! asks "is there a theme?" — there is always exactly one, and the default is a
//! theme like any other.

use ratatui::style::Color;
use serde::Deserialize;

/// The palette the UI draws with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// Pane and sidebar ground. `None` means "inherit the terminal's own
    /// background", which is what `panel_bg = "reset"` asks for — and the only
    /// way to sit correctly on a translucent or image-backed terminal.
    pub panel_bg: Option<Color>,
    pub text: Color,
    pub subtext: Color,
    pub overlay: Color,
    pub accent: Color,
    pub red: Color,
    pub green: Color,
    pub yellow: Color,
    pub blue: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self::builtin("catppuccin").expect("the default theme exists")
    }
}

impl Theme {
    /// Every built-in, by the same names Herdr uses.
    pub const NAMES: &'static [&'static str] = &[
        "catppuccin",
        "catppuccin-latte",
        "tokyo-night",
        "dracula",
        "nord",
        "gruvbox",
        "one-dark",
        "solarized",
        "kanagawa",
        "rose-pine",
        "vesper",
        "terminal",
    ];

    pub fn builtin(name: &str) -> Option<Self> {
        let rgb = |r, g, b| Color::Rgb(r, g, b);
        Some(match name {
            "catppuccin" | "catppuccin-mocha" => Theme {
                panel_bg: Some(rgb(30, 30, 46)),
                text: rgb(205, 214, 244),
                subtext: rgb(166, 173, 200),
                overlay: rgb(108, 112, 134),
                accent: rgb(137, 180, 250),
                red: rgb(243, 139, 168),
                green: rgb(166, 227, 161),
                yellow: rgb(249, 226, 175),
                blue: rgb(137, 180, 250),
            },
            "catppuccin-latte" => Theme {
                panel_bg: Some(rgb(239, 241, 245)),
                text: rgb(76, 79, 105),
                subtext: rgb(108, 111, 133),
                overlay: rgb(156, 160, 176),
                accent: rgb(30, 102, 245),
                red: rgb(210, 15, 57),
                green: rgb(64, 160, 43),
                yellow: rgb(223, 142, 29),
                blue: rgb(30, 102, 245),
            },
            "tokyo-night" => Theme {
                panel_bg: Some(rgb(26, 27, 38)),
                text: rgb(192, 202, 245),
                subtext: rgb(154, 165, 206),
                overlay: rgb(86, 95, 137),
                accent: rgb(122, 162, 247),
                red: rgb(247, 118, 142),
                green: rgb(158, 206, 106),
                yellow: rgb(224, 175, 104),
                blue: rgb(122, 162, 247),
            },
            "dracula" => Theme {
                panel_bg: Some(rgb(40, 42, 54)),
                text: rgb(248, 248, 242),
                subtext: rgb(189, 147, 249),
                overlay: rgb(98, 114, 164),
                accent: rgb(255, 121, 198),
                red: rgb(255, 85, 85),
                green: rgb(80, 250, 123),
                yellow: rgb(241, 250, 140),
                blue: rgb(139, 233, 253),
            },
            "nord" => Theme {
                panel_bg: Some(rgb(46, 52, 64)),
                text: rgb(216, 222, 233),
                subtext: rgb(180, 190, 205),
                overlay: rgb(97, 110, 136),
                accent: rgb(136, 192, 208),
                red: rgb(191, 97, 106),
                green: rgb(163, 190, 140),
                yellow: rgb(235, 203, 139),
                blue: rgb(129, 161, 193),
            },
            "gruvbox" => Theme {
                panel_bg: Some(rgb(40, 40, 40)),
                text: rgb(235, 219, 178),
                subtext: rgb(189, 174, 147),
                overlay: rgb(146, 131, 116),
                accent: rgb(250, 189, 47),
                red: rgb(251, 73, 52),
                green: rgb(184, 187, 38),
                yellow: rgb(250, 189, 47),
                blue: rgb(131, 165, 152),
            },
            "one-dark" => Theme {
                panel_bg: Some(rgb(40, 44, 52)),
                text: rgb(171, 178, 191),
                subtext: rgb(146, 152, 165),
                overlay: rgb(92, 99, 112),
                accent: rgb(97, 175, 239),
                red: rgb(224, 108, 117),
                green: rgb(152, 195, 121),
                yellow: rgb(229, 192, 123),
                blue: rgb(97, 175, 239),
            },
            "solarized" => Theme {
                panel_bg: Some(rgb(0, 43, 54)),
                text: rgb(147, 161, 161),
                subtext: rgb(131, 148, 150),
                overlay: rgb(88, 110, 117),
                accent: rgb(38, 139, 210),
                red: rgb(220, 50, 47),
                green: rgb(133, 153, 0),
                yellow: rgb(181, 137, 0),
                blue: rgb(38, 139, 210),
            },
            "kanagawa" => Theme {
                panel_bg: Some(rgb(31, 31, 40)),
                text: rgb(220, 215, 186),
                subtext: rgb(192, 163, 110),
                overlay: rgb(114, 113, 105),
                accent: rgb(126, 156, 216),
                red: rgb(195, 64, 67),
                green: rgb(118, 148, 106),
                yellow: rgb(192, 163, 110),
                blue: rgb(126, 156, 216),
            },
            "rose-pine" => Theme {
                panel_bg: Some(rgb(25, 23, 36)),
                text: rgb(224, 222, 244),
                subtext: rgb(144, 140, 170),
                overlay: rgb(110, 106, 134),
                accent: rgb(196, 167, 231),
                red: rgb(235, 111, 146),
                green: rgb(156, 207, 216),
                yellow: rgb(246, 193, 119),
                blue: rgb(49, 116, 143),
            },
            "vesper" => Theme {
                panel_bg: Some(rgb(16, 16, 16)),
                text: rgb(255, 255, 255),
                subtext: rgb(160, 160, 160),
                overlay: rgb(80, 80, 80),
                accent: rgb(255, 199, 153),
                red: rgb(255, 128, 128),
                green: rgb(153, 255, 228),
                yellow: rgb(255, 199, 153),
                blue: rgb(153, 204, 255),
            },
            // Draw with the terminal's own 16 colours instead of truecolor, so
            // sshw follows whatever the user themed their terminal with.
            "terminal" => Theme {
                panel_bg: None,
                text: Color::Reset,
                subtext: Color::DarkGray,
                overlay: Color::DarkGray,
                accent: Color::Cyan,
                red: Color::Red,
                green: Color::Green,
                yellow: Color::Yellow,
                blue: Color::Blue,
            },
            _ => return None,
        })
    }

    /// Apply `[theme.custom]` overrides on top of a base theme.
    ///
    /// Unknown token names are an error rather than a shrug: a typo'd token
    /// would otherwise be a setting that silently does nothing.
    pub fn override_with(&mut self, custom: &Custom) -> Result<(), String> {
        for (token, value) in &custom.0 {
            let parsed =
                parse_colour(value).ok_or_else(|| format!("{token}: {value:?} is not a colour"))?;
            match token.as_str() {
                // `reset` only means something for the ground colour.
                "panel_bg" => {
                    self.panel_bg = if value.trim() == "reset" {
                        None
                    } else {
                        Some(parsed)
                    }
                }
                "text" => self.text = parsed,
                // Herdr spells these subtext0/overlay0/overlay1; accept both so
                // a pasted block works without editing.
                "subtext" | "subtext0" | "surface1" => self.subtext = parsed,
                "overlay" | "overlay0" | "overlay1" | "surface0" | "surface_dim" => {
                    self.overlay = parsed
                }
                "accent" | "peach" | "mauve" => self.accent = parsed,
                "red" => self.red = parsed,
                "green" => self.green = parsed,
                "yellow" => self.yellow = parsed,
                "blue" | "teal" => self.blue = parsed,
                other => return Err(format!("unknown theme token {other:?}")),
            }
        }
        Ok(())
    }
}

/// Raw `[theme.custom]` entries, kept as strings until a [`Theme`] resolves them.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct Custom(pub std::collections::BTreeMap<String, String>);

/// `#rrggbb`, `#rgb`, `rgb(r,g,b)`, a named colour, or `reset`.
pub fn parse_colour(text: &str) -> Option<Color> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("reset") {
        return Some(Color::Reset);
    }
    if let Some(hex) = text.strip_prefix('#') {
        return match hex.len() {
            6 => Some(Color::Rgb(
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            )),
            // #abc is shorthand for #aabbcc.
            3 => {
                let d = |i: usize| {
                    let v = u8::from_str_radix(&hex[i..i + 1], 16).ok()?;
                    Some(v * 17)
                };
                Some(Color::Rgb(d(0)?, d(1)?, d(2)?))
            }
            _ => None,
        };
    }
    if let Some(inner) = text
        .strip_prefix("rgb(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<_> = inner.split(',').map(str::trim).collect();
        if parts.len() == 3 {
            return Some(Color::Rgb(
                parts[0].parse().ok()?,
                parts[1].parse().ok()?,
                parts[2].parse().ok()?,
            ));
        }
        return None;
    }
    Some(match text.to_ascii_lowercase().as_str() {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" => Color::DarkGray,
        "white" => Color::White,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_theme_exists() {
        // The example config lists these by name; a name that does not resolve
        // would be a setting the documentation invents.
        for name in Theme::NAMES {
            assert!(Theme::builtin(name).is_some(), "missing theme {name}");
        }
    }

    #[test]
    fn colours_parse_in_every_documented_spelling() {
        assert_eq!(parse_colour("#d97757"), Some(Color::Rgb(217, 119, 87)));
        assert_eq!(parse_colour("#abc"), Some(Color::Rgb(170, 187, 204)));
        assert_eq!(parse_colour("rgb(1, 2, 3)"), Some(Color::Rgb(1, 2, 3)));
        assert_eq!(parse_colour("cyan"), Some(Color::Cyan));
        assert_eq!(parse_colour("reset"), Some(Color::Reset));
        assert_eq!(parse_colour("nonsense"), None);
        assert_eq!(parse_colour("#gg0000"), None);
    }

    #[test]
    fn a_herdr_theme_block_pastes_across_unchanged() {
        // Taken from a real ~/.config/herdr/config.toml. Herdr's token names
        // must not need editing, or "paste your theme across" is a lie.
        let mut custom = std::collections::BTreeMap::new();
        for (k, v) in [
            ("panel_bg", "reset"),
            ("surface0", "#f0eee6"),
            ("surface1", "#e8e6dc"),
            ("surface_dim", "#dedbd0"),
            ("overlay0", "#b0aea5"),
            ("overlay1", "#6b6a65"),
            ("text", "#141413"),
            ("subtext0", "#6b6a65"),
            ("accent", "#d97757"),
            ("red", "#cc2f1f"),
            ("green", "#5c7b35"),
            ("yellow", "#a86216"),
            ("blue", "#2475c2"),
            ("teal", "#2a7d7b"),
            ("mauve", "#9b4b7f"),
            ("peach", "#d97757"),
        ] {
            custom.insert(k.to_string(), v.to_string());
        }
        let mut theme = Theme::builtin("catppuccin-latte").unwrap();
        theme.override_with(&Custom(custom)).expect("herdr tokens");
        assert_eq!(theme.panel_bg, None, "panel_bg = reset must inherit");
        assert_eq!(theme.text, Color::Rgb(20, 20, 19));
        assert_eq!(theme.accent, Color::Rgb(217, 119, 87));
    }

    #[test]
    fn a_typo_in_a_token_is_reported() {
        let mut custom = std::collections::BTreeMap::new();
        custom.insert("acccent".to_string(), "#ffffff".to_string());
        let err = Theme::default().override_with(&Custom(custom)).unwrap_err();
        assert!(err.contains("acccent"), "{err}");
    }
}
