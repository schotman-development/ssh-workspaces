//! Making the host's `$EDITOR` mean *your* editor.
//!
//! Yazi opens files with `$EDITOR`. Yazi runs on the host, so `$EDITOR` is the
//! host's — press `o` and you get whatever vim that box happens to have, inside
//! the pane, editing the file locally to itself. That is precisely the thing
//! sshw exists to avoid.
//!
//! So sshw installs a shim on the host and points `$EDITOR` at it. The shim
//! edits nothing. It hands the path back to sshw and exits, and sshw opens the
//! file in the local editor against `ssh://host/path`.
//!
//! The path travels over the pane's own terminal-title sequence (OSC 2). That
//! looks odd until you notice sshw is already parsing every byte those panes
//! produce, and already tracks their titles for pane labels — so this needs no
//! second connection, no reverse tunnel, no listener, and no port. It also
//! survives `ssh -tt` unchanged, which is verified in `docs/cli-contracts.md`.
//!
//! `ya pub` would have been the obvious channel, but Yazi refuses custom
//! message kinds: `ya pub-to <id> sshw-open` fails with "Receiver does not have
//! the ability to receive `sshw-open` messages". Only the built-in kinds
//! (`cd`, `hover`, …) cross the DDS bus, and none of them means "open this".

use anyhow::{Context, Result};

use crate::master;

/// Marks a title as a request rather than a window name.
///
/// Deliberately unlikely to collide with a real title, and matched only on
/// panes sshw itself started with the shim installed.
pub const MARKER: &str = "sshw-open:";

/// Where the shim lives on the host, relative to `$HOME`.
pub const SHIM_REL: &str = ".cache/sshw/open";

/// The shim. POSIX sh, because the host's login shell is not ours to assume.
const SHIM: &str = r#"#!/bin/sh
# Installed by sshw. Do not edit; it is rewritten on every connect.
#
# Yazi and friends invoke this as $EDITOR. It does not edit anything: it hands
# the path back to sshw over the terminal-title channel, and sshw opens it in
# the local editor over ssh://. Removing sshw leaves nothing behind but this
# file.
for arg in "$@"; do
  case "$arg" in
    -*) continue ;;
    /*) path=$arg ;;
    *)  path=$PWD/$arg ;;
  esac
  printf '\033]2;sshw-open:%s\007' "$path"
done
# Yazi repaints the moment we exit and will set its own title again. Hold just
# long enough that sshw's next poll is guaranteed to observe ours; anything
# shorter is a race, and this is imperceptible next to opening an editor.
sleep 0.3
"#;

/// Write the shim to `$HOME/.cache/sshw/open` on `host` and return its absolute
/// path.
///
/// Rewritten on every connect so an upgraded sshw is never left talking to an
/// old shim.
pub fn install(host: &str, home: &str) -> Result<String> {
    let home = home.trim_end_matches('/');
    if !home.starts_with('/') {
        anyhow::bail!("refusing to install the opener shim: remote $HOME is not absolute");
    }
    let path = format!("{home}/{SHIM_REL}");

    // The script is passed as an argument rather than interpolated into the
    // command, so nothing in it is re-parsed by the remote shell.
    let script = r#"
        dir=$(dirname "$2")
        mkdir -p "$dir" || exit 1
        printf '%s' "$1" > "$2" || exit 1
        chmod 0755 "$2" || exit 1
    "#;
    let output = master::exec(host, &["sh", "-c", script, "sh", SHIM, &path])
        .with_context(|| format!("installing the opener shim on {host}"))?;
    output
        .into_result()
        .with_context(|| format!("installing the opener shim at {path}"))?;
    Ok(path)
}

/// The path a pane title is asking us to open, if it is asking at all.
///
/// Returns `None` for ordinary titles — Yazi sets its own constantly, and every
/// one of them arrives here.
pub fn requested_path(title: &str) -> Option<&str> {
    let path = title.trim().strip_prefix(MARKER)?.trim();
    // A relative path here would be resolved against the wrong machine, and an
    // empty one would open the host's root. The shim absolutises before
    // sending; anything else is not ours.
    if path.starts_with('/') && !path.contains(['\n', '\r']) {
        Some(path)
    } else {
        None
    }
}

/// The environment a browser pane needs for `$EDITOR` to mean the local editor.
pub fn env(shim: &str) -> Vec<(String, String)> {
    // VISUAL too: Yazi prefers $EDITOR, but plenty of tools reach for $VISUAL
    // first, and a host shell that opens vim behind sshw's back is the bug.
    vec![
        ("EDITOR".to_string(), shim.to_string()),
        ("VISUAL".to_string(), shim.to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_title_yields_the_path() {
        assert_eq!(
            requested_path("sshw-open:/home/claude/notes.md"),
            Some("/home/claude/notes.md")
        );
        // Directories are just paths; Fresh opens them as projects.
        assert_eq!(requested_path("sshw-open:/srv/api"), Some("/srv/api"));
    }

    #[test]
    fn ordinary_titles_are_ignored() {
        // Yazi sets this one constantly; mistaking it for a request would open
        // an editor on every keystroke.
        assert_eq!(requested_path("Yazi: claude"), None);
        assert_eq!(requested_path(""), None);
        assert_eq!(requested_path("claude@host: ~"), None);
    }

    #[test]
    fn a_relative_or_empty_request_is_refused() {
        // Resolving these would name a path on the wrong machine, or the
        // remote root — the same class of silent-wrong-file bug that the
        // ssh:// rule exists to prevent.
        assert_eq!(requested_path("sshw-open:src/main.rs"), None);
        assert_eq!(requested_path("sshw-open:"), None);
        assert_eq!(requested_path("sshw-open:   "), None);
    }

    #[test]
    fn install_refuses_a_home_it_cannot_trust() {
        // An empty $HOME comes from a probe eaten by a login banner. Installing
        // to "/.cache/sshw/open" would try to write to the remote root.
        let err = install("nowhere", "").unwrap_err();
        assert!(err.to_string().contains("not absolute"), "{err}");
    }

    #[test]
    fn the_shim_absolutises_and_skips_flags() {
        // Guard the two behaviours the Rust side depends on, so an edit to the
        // script cannot quietly break the handoff.
        assert!(SHIM.contains("path=$PWD/$arg"));
        assert!(SHIM.contains("-*) continue"));
        assert!(SHIM.contains(MARKER));
    }
}
