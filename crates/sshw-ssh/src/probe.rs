//! What can this host actually do?
//!
//! Run once per connect, cached for the life of the connection, because every
//! answer here is needed *before* sshw can open anything:
//!
//! - **`$HOME`.** Fresh's `ssh://` URLs take an absolute path and do not expand
//!   `~` (see `docs/cli-contracts.md`). Without the remote home, `prefix+e` on
//!   a path under `~` opens the wrong file or nothing at all.
//! - **Absolute paths to `yazi` and `ya`.** This is the one that bites: a
//!   non-interactive `ssh host -- ya sub` does not source `.bashrc`, so `PATH`
//!   is the sshd default and a perfectly working `~/.local/bin/ya` is simply
//!   not found. Verified on this machine's `lo-test`: `command -v ya` over ssh
//!   exits 1 while `ya` runs fine in a login shell. So we resolve the binaries
//!   ourselves and always invoke them by absolute path.
//! - **The login shell**, for display and for choosing what a shell pane runs.
//!
//! A host without Yazi is reported, never fatal: sshw is still a perfectly good
//! terminal for it, only the handoff feature is unavailable.

use std::sync::Mutex;

use anyhow::{Context, Result};
use rustc_hash::FxHashMap;

use crate::master;

/// One round trip, `sh`-portable. Written with `printf` rather than `echo`
/// because `echo` flags differ between shells, and the values are keyed so an
/// unexpected extra line (a login banner, an MOTD) cannot shift the parse.
const PROBE_SCRIPT: &str = r#"
resolve() {
  if command -v "$1" >/dev/null 2>&1; then command -v "$1"; return 0; fi
  for d in "$HOME/.local/bin" "$HOME/bin" /usr/local/bin /opt/homebrew/bin /snap/bin; do
    if [ -x "$d/$1" ]; then printf '%s\n' "$d/$1"; return 0; fi
  done
  return 1
}
printf 'home=%s\n' "$HOME"
printf 'shell=%s\n' "${SHELL:-/bin/sh}"
printf 'os=%s\n' "$(uname -s 2>/dev/null || printf unknown)"
printf 'yazi=%s\n' "$(resolve yazi || printf '')"
printf 'ya=%s\n' "$(resolve ya || printf '')"
"#;

/// Everything sshw needs to know about a host to open panes on it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostCaps {
    /// Remote `$HOME`, absolute. The reason this struct exists.
    pub home: String,
    pub shell: String,
    /// `uname -s`, e.g. `Linux` or `Darwin`.
    pub os: String,
    /// Absolute path to `yazi`, or `None` if the host has none.
    pub yazi: Option<String>,
    /// Absolute path to `ya`. Without it there is no event channel.
    pub ya: Option<String>,
}

impl HostCaps {
    /// Can this host drive the Yazi handoff at all?
    pub fn has_yazi(&self) -> bool {
        self.yazi.is_some() && self.ya.is_some()
    }

    /// The login shell's base name, for a pane label.
    pub fn shell_name(&self) -> &str {
        self.shell.rsplit('/').next().unwrap_or(&self.shell)
    }

    /// Make a remote path absolute against the remote home.
    ///
    /// Yazi reports absolute URLs, but paths typed by the user or read out of
    /// config will contain `~`, and a `~` that reaches a `ssh://` URL is a
    /// silently wrong file open.
    pub fn abs_path(&self, path: &str) -> String {
        if path == "~" {
            return self.home.clone();
        }
        match path.strip_prefix("~/") {
            Some(rest) => format!("{}/{}", self.home.trim_end_matches('/'), rest),
            None => path.to_string(),
        }
    }

    /// The `ssh://` URL Fresh needs for a remote path on `host`, or `None` when
    /// this host's capabilities cannot produce a correct one.
    ///
    /// Only ever the `ssh://` form: the scp-style `host:path` that Fresh's help
    /// advertises opens a *local* file of that literal name and loses work.
    ///
    /// The `Option` is not defensive noise. [`HostCaps::abs_path`] concatenates,
    /// so it is only as good as the inputs, and three of them are reachable in
    /// normal operation: a probe whose output was eaten by a login banner leaves
    /// `home` empty, so `~/notes.md` would become `ssh://host/notes.md` — a real
    /// file at the remote *root*; a relative path would become
    /// `ssh://hostsrc/main.rs`, renaming the host; and `~other/x` cannot be
    /// expanded from here at all. Each opens the wrong thing silently, which is
    /// the exact failure this whole type exists to prevent, so they are refused
    /// rather than emitted. Callers holding a full pane context should prefer
    /// `sshw_proto::RemoteUrl::resolve_in`, which reports *which* of these it
    /// hit; this is the convenience path for when a plain string is enough.
    pub fn fresh_url(&self, host: &str, path: &str) -> Option<String> {
        // Checked before expansion, not after: with an empty `home`, expanding
        // `~/notes.md` yields the plausible-looking `/notes.md`, which passes
        // every check below while naming a file at the remote root.
        if path.starts_with('~') && !self.home.starts_with('/') {
            return None;
        }
        let abs = self.abs_path(path);
        // A newline would also break the line-framed channels this travels over.
        if host.is_empty() || !abs.starts_with('/') || abs.contains(['\n', '\r']) {
            return None;
        }
        Some(format!("ssh://{host}{abs}"))
    }
}

/// Probe `host` over its existing master connection.
pub fn probe(host: &str) -> Result<HostCaps> {
    let output = master::exec(host, &["sh", "-c", PROBE_SCRIPT])
        .with_context(|| format!("probing {host}"))?
        .into_result()
        .with_context(|| format!("probing {host}"))?;
    Ok(parse_probe(&output.stdout))
}

/// Parse the probe script's `key=value` output.
///
/// Unknown and malformed lines are ignored rather than fatal — a host with a
/// chatty MOTD or a shell that prints something on every non-interactive
/// command must not break the connection.
pub fn parse_probe(text: &str) -> HostCaps {
    let mut caps = HostCaps::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "home" => caps.home = value.to_string(),
            "shell" => caps.shell = value.to_string(),
            "os" => caps.os = value.to_string(),
            "yazi" => caps.yazi = non_empty(value),
            "ya" => caps.ya = non_empty(value),
            _ => {}
        }
    }
    if caps.shell.is_empty() {
        caps.shell = "/bin/sh".to_string();
    }
    caps
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

/// Probe results, one per host, kept for the life of the connection.
///
/// The probe costs a round trip; the answers only change when the host is
/// reinstalled under us. Every pane, handoff and label reads from here.
#[derive(Debug, Default)]
pub struct ProbeCache {
    entries: Mutex<FxHashMap<String, HostCaps>>,
}

impl ProbeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached capabilities for `host`, probing on first use.
    pub fn get(&self, host: &str) -> Result<HostCaps> {
        if let Some(caps) = self.peek(host) {
            return Ok(caps);
        }
        let caps = probe(host)?;
        self.insert(host, caps.clone());
        Ok(caps)
    }

    /// Cached capabilities, without probing. For render paths that must not
    /// block on the network.
    pub fn peek(&self, host: &str) -> Option<HostCaps> {
        self.lock().get(host).cloned()
    }

    pub fn insert(&self, host: &str, caps: HostCaps) {
        self.lock().insert(host.to_string(), caps);
    }

    /// Forget a host — call on disconnect, so a reconnect re-probes rather
    /// than trusting paths from a host that may have been rebuilt.
    pub fn invalidate(&self, host: &str) {
        self.lock().remove(host);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FxHashMap<String, HostCaps>> {
        // A poisoned cache is still a valid cache: the data is plain strings
        // and there is no invariant a panicking thread could have broken.
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "home=/home/claude\nshell=/bin/bash\nos=Linux\nyazi=/home/claude/.local/bin/yazi\nya=/home/claude/.local/bin/ya\n";

    #[test]
    fn parses_a_full_probe() {
        let caps = parse_probe(SAMPLE);
        assert_eq!(caps.home, "/home/claude");
        assert_eq!(caps.shell, "/bin/bash");
        assert_eq!(caps.shell_name(), "bash");
        assert_eq!(caps.os, "Linux");
        assert_eq!(caps.ya.as_deref(), Some("/home/claude/.local/bin/ya"));
        assert!(caps.has_yazi());
    }

    #[test]
    fn a_host_without_yazi_is_reported_not_fatal() {
        let caps = parse_probe("home=/root\nshell=/bin/sh\nos=Linux\nyazi=\nya=\n");
        assert_eq!(caps.home, "/root");
        assert_eq!(caps.yazi, None);
        assert_eq!(caps.ya, None);
        assert!(!caps.has_yazi());
    }

    #[test]
    fn motd_noise_and_junk_lines_are_ignored() {
        let noisy = format!("Welcome to Ubuntu!\n\n*** banner ***\n{SAMPLE}unexpected=x\n=\n");
        assert_eq!(parse_probe(&noisy), parse_probe(SAMPLE));
    }

    #[test]
    fn missing_shell_falls_back_rather_than_being_empty() {
        assert_eq!(parse_probe("home=/root\n").shell, "/bin/sh");
    }

    #[test]
    fn tilde_is_expanded_because_fresh_will_not_do_it() {
        let caps = parse_probe(SAMPLE);
        assert_eq!(
            caps.abs_path("~/repositories/x"),
            "/home/claude/repositories/x"
        );
        assert_eq!(caps.abs_path("~"), "/home/claude");
        assert_eq!(caps.abs_path("/etc/hosts"), "/etc/hosts");
        // Not a home reference — must be left alone.
        assert_eq!(caps.abs_path("~other/x"), "~other/x");
    }

    #[test]
    fn fresh_urls_are_always_the_ssh_form() {
        let caps = parse_probe(SAMPLE);
        assert_eq!(
            caps.fresh_url("lo-test", "~/repositories/tui-notes")
                .unwrap(),
            "ssh://lo-test/home/claude/repositories/tui-notes"
        );
        assert!(
            !caps
                .fresh_url("lo-test", "/tmp/x")
                .unwrap()
                .contains("lo-test:/")
        );
    }

    #[test]
    fn a_url_that_would_name_the_wrong_thing_is_refused() {
        let caps = parse_probe(SAMPLE);
        // Renames the host to `lo-testsrc` if concatenated blindly.
        assert_eq!(caps.fresh_url("lo-test", "src/main.rs"), None);
        // Cannot expand another user's home from here.
        assert_eq!(caps.fresh_url("lo-test", "~other/x"), None);
        // Would break the line-framed channels the URL travels over.
        assert_eq!(caps.fresh_url("lo-test", "/tmp/a\nb"), None);
        assert_eq!(caps.fresh_url("", "/tmp/x"), None);

        // The one that actually bites: a login banner ate the probe output, so
        // `home` is empty and `~/notes.md` would name /notes.md on the host.
        let unprobed = parse_probe("Welcome to Ubuntu\n");
        assert_eq!(unprobed.home, "");
        assert_eq!(unprobed.fresh_url("lo-test", "~/notes.md"), None);
        assert_eq!(unprobed.fresh_url("lo-test", "~"), None);
        // An already-absolute path still works without a probe.
        assert_eq!(
            unprobed.fresh_url("lo-test", "/etc/hosts").unwrap(),
            "ssh://lo-test/etc/hosts"
        );
    }

    #[test]
    fn probe_script_resolves_binaries_outside_the_sshd_path() {
        // The whole point: a non-interactive ssh has no ~/.local/bin, so the
        // script must look there itself.
        assert!(PROBE_SCRIPT.contains("$HOME/.local/bin"));
        assert!(PROBE_SCRIPT.contains("command -v"));
    }

    #[test]
    fn cache_probes_once_and_can_be_invalidated() {
        let cache = ProbeCache::new();
        assert_eq!(cache.peek("h"), None);
        cache.insert("h", parse_probe(SAMPLE));
        assert_eq!(cache.get("h").unwrap().home, "/home/claude");
        cache.invalidate("h");
        assert_eq!(cache.peek("h"), None);
    }
}
