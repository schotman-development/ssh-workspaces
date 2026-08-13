//! What a pane *is*, and the URL that makes remote editing work.
//!
//! The product's whole idea is encoded in [`PaneKind`]: the file browser runs on
//! the remote host, the editor runs on the local machine. That asymmetry is not
//! an accident of implementation, it is the design — see the type's docs.
//!
//! [`RemoteUrl`] exists because Fresh has one syntax that works and one that
//! silently destroys work. It is a validating type rather than a `String` so
//! that the bad form is unrepresentable, including when a session file written
//! by hand (or by a future version) is loaded back.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Identifies a pane for the lifetime of a session.
///
/// Allocated monotonically by [`crate::Session`] and never reused, so an
/// [`crate::Event`] that arrives after a pane closed can be dropped safely
/// instead of being applied to whatever took its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PaneId(pub u64);

impl fmt::Display for PaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What is running inside a pane.
///
/// # Why Yazi runs remotely and Fresh runs locally
///
/// A file browser belongs where the files are. Yazi is spawned *on the host*
/// through the shared SSH connection: no sync layer, no FUSE mount, no cache to
/// go stale, and previews (`file`, `exiftool`, image decoders) use the host's
/// own tools on the host's own bytes. Listing a directory is a local `readdir`
/// for Yazi, not a round trip for us.
///
/// Fresh runs *on this machine*, pointed at `ssh://host/path`. That is not a
/// compromise: Fresh's remote mode **is** the download/upload mechanism. It
/// transfers only what it needs, keeps its own SSH connection alive, and runs
/// language servers and the integrated terminal on the remote side. Spawning it
/// on the host instead would mean rendering an entire IDE through our PTY for no
/// gain, and would break local clipboard and local config.
///
/// The two halves are joined by Yazi's own event bus rather than by polling:
/// each browser pane gets a unique [`PaneKind::Browser::client_id`], which is
/// what `yazi --client-id` is given and what shows up as the `sender` field in
/// `ya sub cd,hover` lines. One long-lived subscription per host therefore tells
/// us the live cwd of every browser pane, and `prefix+e` becomes a local lookup
/// that builds a [`RemoteUrl`] with zero round trips.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaneKind {
    /// A login shell on the host: `ssh -tt <host> -- $SHELL -l`.
    RemoteShell,
    /// Yazi on the host. `client_id` is passed as `yazi --client-id <N>` and is
    /// the `sender` we match against in the `ya sub` stream, so it must be
    /// unique across every Yazi instance on that host — not just ours.
    Browser { client_id: u64 },
    /// Fresh on this machine, editing `target` over its own SSH connection.
    Editor { target: RemoteUrl },
    /// A plain local shell, for `scp`, `git`, and everything the host cannot do.
    LocalShell,
    /// A `[[keys.command]]` binding: an arbitrary command, on the host or
    /// locally. `lazygit` on the remote is the motivating case.
    Command {
        command: String,
        /// Run it through ssh on the workspace's host rather than locally.
        on_host: bool,
    },
}

impl PaneKind {
    /// `true` when the process lives on the remote host rather than here.
    ///
    /// The server uses this to decide whether a pane's PTY command has to be
    /// wrapped in `ssh` and charged against the host's ControlMaster.
    pub fn runs_on_host(&self) -> bool {
        if let PaneKind::Command { on_host, .. } = self {
            return *on_host;
        }
        match self {
            PaneKind::RemoteShell | PaneKind::Browser { .. } => true,
            PaneKind::Editor { .. } | PaneKind::LocalShell | PaneKind::Command { .. } => false,
        }
    }

    /// Short label for the sidebar's pane list.
    pub fn label(&self) -> &'static str {
        match self {
            PaneKind::RemoteShell => "shell",
            PaneKind::Browser { .. } => "yazi",
            PaneKind::Editor { .. } => "fresh",
            PaneKind::LocalShell => "local",
            PaneKind::Command { .. } => "cmd",
        }
    }

    /// The `--client-id` of a browser pane, if this is one.
    pub fn client_id(&self) -> Option<u64> {
        match self {
            PaneKind::Browser { client_id } => Some(*client_id),
            _ => None,
        }
    }

    /// The file or directory an editor pane is pointed at, if this is one.
    pub fn target(&self) -> Option<&RemoteUrl> {
        match self {
            PaneKind::Editor { target } => Some(target),
            _ => None,
        }
    }
}

/// Lifecycle of the process behind a pane.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PaneState {
    /// Spawn requested; for remote panes this includes waiting on the master
    /// connection.
    #[default]
    Starting,
    Running,
    /// The child exited. `code` is `None` when it was killed by a signal.
    Exited {
        code: Option<i32>,
    },
    /// The pane could not start at all (host unreachable, `yazi` not installed).
    Failed {
        message: String,
    },
}

impl PaneState {
    pub fn is_alive(&self) -> bool {
        matches!(self, PaneState::Starting | PaneState::Running)
    }
}

/// A target for Fresh, guaranteed to be the `ssh://` form.
///
/// # Why this type exists
///
/// `fresh --help` advertises an scp-style `host:path`. In 0.4.9 that form does
/// not connect: it silently opens a *local* file literally named `host:path`,
/// with an empty buffer and a status bar reading "Local". A user edits it, saves
/// it, and the work goes to a junk file next to their cwd instead of to the
/// host. There is no error to notice. See `docs/cli-contracts.md`.
///
/// So `sshw` must never emit that form, and the way to guarantee "never" is to
/// make it unconstructible. Every path in and out of this type goes through
/// [`RemoteUrl::new`] or [`FromStr`], both of which require an absolute path and
/// render as `ssh://[user@]host[:port]/abs/path[:line[:col]]`. The `Deserialize`
/// impl parses through `FromStr` too, so a hand-edited session file cannot
/// smuggle an scp-style target back in.
///
/// The host component is passed to Fresh's own ssh, so an `~/.ssh/config` alias
/// works and brings `ProxyJump`, `IdentityFile`, and friends with it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemoteUrl {
    user: Option<String>,
    host: String,
    port: Option<u16>,
    /// Always absolute and normalised: starts with `/`, no `.`, `..` or empty
    /// segments.
    path: String,
    line: Option<u32>,
    col: Option<u32>,
}

/// Why a [`RemoteUrl`] could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlError {
    /// The path was relative and no base was available to resolve it against.
    /// Emitting it anyway is what produces the silent-local-file failure.
    NotAbsolute(String),
    /// A `~` path was given but the host's `$HOME` has not been probed yet.
    /// Fresh does not expand `~`; only the host can.
    NoRemoteHome(String),
    /// `~user/...` — we can only resolve the connecting user's own home.
    ForeignHome(String),
    EmptyHost,
    /// The host contained a character that would change the URL's meaning.
    InvalidHost(String),
    InvalidUser(String),
    InvalidPort(String),
    /// A newline in the path would break the line-framed channels this travels
    /// over, and no sane remote file has one.
    InvalidPath(String),
    /// The string did not start with `ssh://`, or had no path at all. Rejecting
    /// this is what keeps `host:path` out of session files.
    NotSshUrl(String),
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UrlError::NotAbsolute(p) => {
                write!(f, "remote path must be absolute, got {p:?}")
            }
            UrlError::NoRemoteHome(p) => {
                write!(f, "cannot expand {p:?}: remote $HOME not probed yet")
            }
            UrlError::ForeignHome(p) => {
                write!(f, "cannot expand another user's home in {p:?}")
            }
            UrlError::EmptyHost => write!(f, "empty host"),
            UrlError::InvalidHost(h) => write!(f, "invalid host {h:?}"),
            UrlError::InvalidUser(u) => write!(f, "invalid user {u:?}"),
            UrlError::InvalidPort(p) => write!(f, "invalid port {p:?}"),
            UrlError::InvalidPath(p) => write!(f, "invalid remote path {p:?}"),
            UrlError::NotSshUrl(s) => {
                write!(
                    f,
                    "not an ssh:// url: {s:?} (scp-style host:path is unsafe)"
                )
            }
        }
    }
}

impl std::error::Error for UrlError {}

impl RemoteUrl {
    /// Build a URL for an already-absolute remote path.
    ///
    /// `host` may carry the ssh-style decorations `[user@]host[:port]`, since
    /// that is how a user writes a target on the command line.
    pub fn new(host: &str, abs_path: &str) -> Result<Self, UrlError> {
        let (user, host, port) = split_authority(host)?;
        let path = check_path(abs_path)?;
        if !path.starts_with('/') {
            return Err(UrlError::NotAbsolute(abs_path.to_string()));
        }
        Ok(RemoteUrl {
            user,
            host,
            port,
            path: normalise_abs(path),
            line: None,
            col: None,
        })
    }

    /// Build a URL from a path that may be `~`-relative, using the host's probed
    /// `$HOME`.
    ///
    /// Fresh does not expand `~` — only the host knows what it means — so the
    /// server probes it once per host (`ssh <host> -- printf %s "$HOME"`) and
    /// caches it on the workspace. A still-relative path is an error rather than
    /// a guess: guessing is exactly how you end up editing the wrong file.
    pub fn resolve(host: &str, remote_home: Option<&str>, path: &str) -> Result<Self, UrlError> {
        Self::resolve_in(host, remote_home, None, path)
    }

    /// As [`RemoteUrl::resolve`], but also resolves a genuinely relative path
    /// against `cwd` — the live directory of the browser pane the handoff came
    /// from, as reported by `ya sub cd`.
    pub fn resolve_in(
        host: &str,
        remote_home: Option<&str>,
        cwd: Option<&str>,
        path: &str,
    ) -> Result<Self, UrlError> {
        let raw = check_path(path)?;
        let abs = if raw == "~" || raw.starts_with("~/") {
            let home = remote_home.ok_or_else(|| UrlError::NoRemoteHome(path.to_string()))?;
            let home = check_path(home)?;
            if !home.starts_with('/') {
                return Err(UrlError::NotAbsolute(home.to_string()));
            }
            format!(
                "{}/{}",
                home,
                raw.strip_prefix('~').unwrap_or("").trim_start_matches('/')
            )
        } else if raw.starts_with('~') {
            // `~otheruser/...`: we would have to probe that user's home over a
            // connection we do not have. Refuse rather than emit a broken path.
            return Err(UrlError::ForeignHome(path.to_string()));
        } else if raw.starts_with('/') {
            raw.to_string()
        } else {
            let base = cwd.ok_or_else(|| UrlError::NotAbsolute(path.to_string()))?;
            let base = check_path(base)?;
            if !base.starts_with('/') {
                return Err(UrlError::NotAbsolute(base.to_string()));
            }
            format!("{base}/{raw}")
        };
        Self::new(host, &abs)
    }

    /// Attach a cursor position, which Fresh accepts as a `:line[:col]` suffix.
    pub fn at_line(mut self, line: u32) -> Self {
        self.line = Some(line);
        self.col = None;
        self
    }

    /// Attach a full cursor position.
    pub fn at_position(mut self, line: u32, col: u32) -> Self {
        self.line = Some(line);
        self.col = Some(col);
        self
    }

    pub fn with_user(mut self, user: &str) -> Result<Self, UrlError> {
        if user.is_empty() || !user.chars().all(is_authority_char) {
            return Err(UrlError::InvalidUser(user.to_string()));
        }
        self.user = Some(user.to_string());
        Ok(self)
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// The absolute, normalised remote path — no `~`, no `..`, no `//`.
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn line(&self) -> Option<u32> {
        self.line
    }

    pub fn col(&self) -> Option<u32> {
        self.col
    }

    /// The last path component, for pane titles. `/` has none.
    pub fn file_name(&self) -> Option<&str> {
        self.path.rsplit('/').next().filter(|s| !s.is_empty())
    }

    /// The same URL without a cursor position, which is how two panes editing
    /// the same file compare equal.
    pub fn without_position(mut self) -> Self {
        self.line = None;
        self.col = None;
        self
    }
}

impl fmt::Display for RemoteUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ssh://")?;
        if let Some(user) = &self.user {
            write!(f, "{user}@")?;
        }
        f.write_str(&self.host)?;
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        // `path` is guaranteed to start with `/`, which is also what separates
        // the authority from the path — this is the invariant that makes the
        // scp-style form unrepresentable.
        f.write_str(&self.path)?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
            if let Some(col) = self.col {
                write!(f, ":{col}")?;
            }
        }
        Ok(())
    }
}

impl FromStr for RemoteUrl {
    type Err = UrlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let rest = s
            .strip_prefix("ssh://")
            .ok_or_else(|| UrlError::NotSshUrl(s.to_string()))?;
        let slash = rest
            .find('/')
            .ok_or_else(|| UrlError::NotSshUrl(s.to_string()))?;
        let (authority, tail) = rest.split_at(slash);
        let (user, host, port) = split_authority(authority)?;

        // Trailing `:line[:col]`, peeled from the right and only when both parts
        // are numbers — a path may legitimately contain a colon.
        let (path, line, col) = split_position(tail);
        let path = check_path(path)?;
        Ok(RemoteUrl {
            user,
            host,
            port,
            path: normalise_abs(path),
            line,
            col,
        })
    }
}

/// Serialised as the `ssh://` string itself, so a session file is readable and
/// so deserialisation is forced through the same validation as construction.
impl Serialize for RemoteUrl {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for RemoteUrl {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(de)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// Characters allowed in a user or host component. Deliberately narrow: `/`,
/// `:` and `@` would move the boundary between authority and path, which is the
/// only thing standing between us and an scp-style URL.
fn is_authority_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '%' | '+')
}

fn split_authority(s: &str) -> Result<(Option<String>, String, Option<u16>), UrlError> {
    let (user, rest) = match s.rsplit_once('@') {
        Some((u, r)) => {
            if u.is_empty() || !u.chars().all(is_authority_char) {
                return Err(UrlError::InvalidUser(u.to_string()));
            }
            (Some(u.to_string()), r)
        }
        None => (None, s),
    };
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p
                .parse()
                .map_err(|_| UrlError::InvalidPort(p.to_string()))?;
            (h, Some(port))
        }
        None => (rest, None),
    };
    if host.is_empty() {
        return Err(UrlError::EmptyHost);
    }
    if !host.chars().all(is_authority_char) {
        return Err(UrlError::InvalidHost(host.to_string()));
    }
    Ok((user, host.to_string(), port))
}

/// Reject paths that would break the line-delimited channels a URL travels over
/// (the client protocol, `ya sub`, logs). Filenames with newlines exist in
/// theory; refusing them loudly beats corrupting a frame.
fn check_path(path: &str) -> Result<&str, UrlError> {
    if path.is_empty() || path.contains(['\n', '\r', '\0']) {
        return Err(UrlError::InvalidPath(path.to_string()));
    }
    Ok(path)
}

/// Collapse `//`, `.` and `..` lexically. Purely textual: we cannot stat the
/// remote host from here, and Fresh resolves symlinks its own way anyway.
fn normalise_abs(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let mut s = String::with_capacity(path.len() + 1);
    s.push('/');
    s.push_str(&out.join("/"));
    s
}

/// Peel a trailing `:line` or `:line:col`, leaving the path.
fn split_position(tail: &str) -> (&str, Option<u32>, Option<u32>) {
    fn peel(s: &str) -> Option<(&str, u32)> {
        let (head, num) = s.rsplit_once(':')?;
        let n: u32 = num.parse().ok()?;
        (!head.is_empty()).then_some((head, n))
    }
    if let Some((head, second)) = peel(tail) {
        if let Some((head2, first)) = peel(head) {
            return (head2, Some(first), Some(second));
        }
        return (head, Some(second), None);
    }
    (tail, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/claude";

    /// The whole point of the type: whatever goes in, an scp-style target can
    /// never come out.
    fn assert_never_scp_style(url: &RemoteUrl) {
        let s = url.to_string();
        assert!(s.starts_with("ssh://"), "{s}");
        let rest = s.strip_prefix("ssh://").unwrap();
        let slash = rest.find('/').expect("url must have a path");
        let authority = &rest[..slash];
        // No colon before the first slash except a numeric port, and the path
        // starts at that slash — so the string can never parse as `host:path`.
        if let Some((_, port)) = authority.rsplit_once(':') {
            assert!(
                port.parse::<u16>().is_ok(),
                "authority {authority} is not host[:port]"
            );
        }
        assert!(rest[slash..].starts_with('/'), "{s}");
    }

    #[test]
    fn tilde_paths_resolve_against_probed_home() {
        let u = RemoteUrl::resolve("lo-test", Some(HOME), "~/srv/api/main.rs").unwrap();
        assert_eq!(u.to_string(), "ssh://lo-test/home/claude/srv/api/main.rs");
        assert_never_scp_style(&u);

        let bare = RemoteUrl::resolve("lo-test", Some(HOME), "~").unwrap();
        assert_eq!(bare.to_string(), "ssh://lo-test/home/claude");
        assert_never_scp_style(&bare);
    }

    #[test]
    fn tilde_without_probed_home_is_refused_not_guessed() {
        let err = RemoteUrl::resolve("lo-test", None, "~/x").unwrap_err();
        assert_eq!(err, UrlError::NoRemoteHome("~/x".into()));
        // and another user's home is never invented
        assert!(matches!(
            RemoteUrl::resolve("lo-test", Some(HOME), "~root/x"),
            Err(UrlError::ForeignHome(_))
        ));
    }

    #[test]
    fn relative_paths_cannot_produce_a_bad_url() {
        // No base: hard error rather than a plausible-looking wrong URL.
        for p in ["main.rs", "./main.rs", "src/main.rs", "../sibling"] {
            let err = RemoteUrl::resolve("lo-test", Some(HOME), p).unwrap_err();
            assert!(matches!(err, UrlError::NotAbsolute(_)), "{p}: {err:?}");
        }
        // With the browser pane's cwd, they resolve — and stay absolute.
        for p in ["main.rs", "./main.rs", "a/../b.rs"] {
            let u = RemoteUrl::resolve_in("lo-test", Some(HOME), Some("/srv/api"), p).unwrap();
            assert!(u.path().starts_with('/'), "{u}");
            assert_never_scp_style(&u);
        }
    }

    #[test]
    fn never_emits_scp_style_for_adversarial_input() {
        // Paths that *look* like they could re-open the scp-style hole.
        let nasty = [
            "/tmp/lo-test:/etc/passwd",
            "/a/b:c",
            "/weird name with spaces/x",
            "//double//slashes//",
            "/a/../../..",
            "/",
        ];
        for p in nasty {
            let u = RemoteUrl::new("lo-test", p).unwrap();
            assert_never_scp_style(&u);
            // and it round-trips through the string form unchanged
            let back: RemoteUrl = u.to_string().parse().unwrap();
            assert_eq!(back.host(), u.host());
            assert_never_scp_style(&back);
        }
    }

    #[test]
    fn normalisation_is_lexical_and_absolute() {
        let u = RemoteUrl::new("h", "//srv//api/./sub/../main.rs").unwrap();
        assert_eq!(u.path(), "/srv/api/main.rs");
        assert_eq!(RemoteUrl::new("h", "/a/../..").unwrap().path(), "/");
        assert_eq!(u.file_name(), Some("main.rs"));
        assert_eq!(RemoteUrl::new("h", "/").unwrap().file_name(), None);
    }

    #[test]
    fn authority_decorations_survive_a_round_trip() {
        let u = RemoteUrl::new("claude@lo-test:2222", "/srv/api")
            .unwrap()
            .at_position(12, 3);
        assert_eq!(u.to_string(), "ssh://claude@lo-test:2222/srv/api:12:3");
        let back: RemoteUrl = u.to_string().parse().unwrap();
        assert_eq!(back, u);
        assert_eq!(back.user(), Some("claude"));
        assert_eq!(back.port(), Some(2222));
        assert_eq!((back.line(), back.col()), (Some(12), Some(3)));
    }

    #[test]
    fn position_suffix_does_not_eat_colons_in_paths() {
        let u: RemoteUrl = "ssh://h/tmp/a:b".parse().unwrap();
        assert_eq!(u.path(), "/tmp/a:b");
        assert_eq!(u.line(), None);

        let u: RemoteUrl = "ssh://h/tmp/a:b:7".parse().unwrap();
        assert_eq!(u.path(), "/tmp/a:b");
        assert_eq!(u.line(), Some(7));
    }

    #[test]
    fn parsing_rejects_the_dangerous_form() {
        for bad in [
            "lo-test:/etc/hosts",
            "/etc/hosts",
            "scp://h/x",
            "ssh://lo-test",
        ] {
            assert!(
                bad.parse::<RemoteUrl>().is_err(),
                "{bad} must not parse as a RemoteUrl"
            );
        }
    }

    #[test]
    fn invalid_authorities_are_rejected() {
        assert!(RemoteUrl::new("", "/x").is_err());
        assert!(RemoteUrl::new("a/b", "/x").is_err());
        assert!(RemoteUrl::new("h:notaport", "/x").is_err());
        assert!(RemoteUrl::new("h", "/bad\npath").is_err());
        assert!(RemoteUrl::new("h", "").is_err());
    }

    #[test]
    fn serde_goes_through_validation() {
        let u = RemoteUrl::new("lo-test", "/srv/api/main.rs").unwrap();
        let json = serde_json::to_string(&u).unwrap();
        assert_eq!(json, "\"ssh://lo-test/srv/api/main.rs\"");
        assert_eq!(serde_json::from_str::<RemoteUrl>(&json).unwrap(), u);
        // A session file cannot smuggle the unsafe form back in.
        assert!(serde_json::from_str::<RemoteUrl>("\"lo-test:/srv/api\"").is_err());
    }

    #[test]
    fn pane_kinds_know_where_they_run() {
        assert!(PaneKind::RemoteShell.runs_on_host());
        assert!(PaneKind::Browser { client_id: 7 }.runs_on_host());
        let ed = PaneKind::Editor {
            target: RemoteUrl::new("lo-test", "/srv").unwrap(),
        };
        assert!(
            !ed.runs_on_host(),
            "fresh is the transfer mechanism; it runs here"
        );
        assert!(!PaneKind::LocalShell.runs_on_host());
        assert_eq!(PaneKind::Browser { client_id: 7 }.client_id(), Some(7));
        assert_eq!(ed.target().unwrap().host(), "lo-test");
    }

    #[test]
    fn pane_kind_serde_round_trip() {
        let kinds = [
            PaneKind::RemoteShell,
            PaneKind::Browser {
                client_id: 987_654_321,
            },
            PaneKind::Editor {
                target: RemoteUrl::new("lo-test", "/srv/api").unwrap(),
            },
            PaneKind::LocalShell,
        ];
        for k in kinds {
            let json = serde_json::to_string(&k).unwrap();
            assert_eq!(serde_json::from_str::<PaneKind>(&json).unwrap(), k);
        }
    }
}
