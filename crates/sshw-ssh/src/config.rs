//! A read-only view of `~/.ssh/config`.
//!
//! This parser exists to answer two questions for the UI: *which hosts can I
//! pick?* and *what does this host point at?* It is **not** used to connect.
//! When sshw connects it shells out to `ssh <alias>` and lets OpenSSH do its
//! own, complete parse of the same file — so anything we get subtly wrong here
//! (token expansion, `Match exec`, canonicalisation, system-wide defaults in
//! `/etc/ssh/ssh_config`) costs at most a slightly wrong sidebar label, never a
//! wrong or failed connection. That trade is why this file is 300 lines and not
//! 3000.
//!
//! What we do implement faithfully:
//!
//! - case-insensitive keywords, `Key value` and `Key=value` forms, quoted args;
//! - `Include`, glob-expanded and resolved relative to `~/.ssh`, spliced inline;
//! - OpenSSH's first-obtained-value rule: for a given alias, walk the blocks in
//!   file order and keep the *first* value seen for each keyword — which is
//!   what makes a trailing `Host *` block a set of defaults rather than an
//!   override.

use std::fs;
use std::path::{Path, PathBuf};

/// How deep `Include` may nest before we assume a cycle and stop.
const MAX_INCLUDE_DEPTH: usize = 8;

/// A host the sidebar can offer, with the few settings worth displaying.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SshHost {
    /// The literal `Host` alias — this is the string handed to `ssh`.
    pub alias: String,
    pub host_name: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// Kept as written (including a leading `~`), because it is only shown.
    pub identity_files: Vec<String>,
    pub proxy_jump: Option<String>,
}

impl SshHost {
    /// The address this alias resolves to, for the detail pane. Falls back to
    /// the alias itself, which is what `ssh` does when `HostName` is absent.
    pub fn target(&self) -> &str {
        self.host_name.as_deref().unwrap_or(&self.alias)
    }

    /// A one-line `user@host:port` summary for the detail pane.
    pub fn summary(&self) -> String {
        let mut out = String::new();
        if let Some(user) = &self.user {
            out.push_str(user);
            out.push('@');
        }
        out.push_str(self.target());
        if let Some(port) = self.port {
            out.push(':');
            out.push_str(&port.to_string());
        }
        out
    }
}

/// One `Host` (or `Match`) block, in file order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Block {
    /// The alias patterns of a `Host` block; empty for a `Match` block.
    pub patterns: Vec<String>,
    /// Lowercased keyword → raw value, in file order. Quoting is left in
    /// place: only the reader knows whether the value is one string or a list.
    /// Repeats are preserved because `IdentityFile` legitimately accumulates.
    pub settings: Vec<(String, String)>,
    /// `Match` blocks are parsed so their settings do not leak into the
    /// previous `Host` block, but they are never applied: conditions like
    /// `exec` or `canonical` can only be evaluated by ssh itself.
    pub is_match: bool,
}

impl Block {
    /// OpenSSH pattern semantics: a block applies when at least one positive
    /// pattern matches and no negated (`!`) pattern does.
    fn applies_to(&self, alias: &str) -> bool {
        let mut positive = false;
        for pattern in &self.patterns {
            match pattern.strip_prefix('!') {
                Some(negated) => {
                    if wildcard_match(negated, alias) {
                        return false;
                    }
                }
                None => positive |= wildcard_match(pattern, alias),
            }
        }
        positive
    }
}

/// The hosts listed in the user's `~/.ssh/config`.
///
/// A missing or unreadable config is not an error — it just means the user has
/// no aliases yet, and the UI says so.
pub fn hosts() -> Vec<SshHost> {
    match user_config_path() {
        Some(path) => hosts_at(&path),
        None => Vec::new(),
    }
}

/// The hosts listed in the config file at `path`, following its `Include`s.
pub fn hosts_at(path: &Path) -> Vec<SshHost> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    // OpenSSH resolves relative Includes against ~/.ssh for a user config, not
    // against the including file's directory, so the base never changes.
    let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut include = |pattern: &str| {
        glob(pattern, &base)
            .into_iter()
            .filter_map(|p| fs::read_to_string(p).ok())
            .collect()
    };
    hosts_from(&parse_with_includes(&text, &mut include))
}

/// `~/.ssh/config`, if we can work out where `~` is.
pub fn user_config_path() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".ssh").join("config"))
}

/// Parse config text, ignoring `Include` directives. This is the entry point
/// the unit tests use.
pub fn parse(text: &str) -> Vec<Block> {
    parse_with_includes(text, &mut |_| Vec::new())
}

/// Parse config text, calling `include` for each `Include` argument. The
/// closure returns the contents of every file the pattern matched, in order;
/// each is spliced in where the directive appeared, exactly as OpenSSH does.
pub fn parse_with_includes(text: &str, include: &mut dyn FnMut(&str) -> Vec<String>) -> Vec<Block> {
    let mut blocks = Vec::new();
    // Directives before the first `Host` line are global, i.e. an implicit
    // `Host *`.
    let mut current = Block {
        patterns: vec!["*".to_string()],
        ..Block::default()
    };
    feed(text, &mut blocks, &mut current, include, 0);
    flush(&mut blocks, &mut current);
    blocks
}

/// Convenience for tests: parse and resolve in one step, no `Include`s.
pub fn parse_hosts(text: &str) -> Vec<SshHost> {
    hosts_from(&parse(text))
}

/// Resolve parsed blocks into the selectable host list.
///
/// Wildcard patterns (`Host *`, `Host *.corp`) are not offered as choices —
/// they are not aliases you can connect to — but they are still consulted for
/// every alias that matches them, so their settings show up as defaults.
pub fn hosts_from(blocks: &[Block]) -> Vec<SshHost> {
    let mut aliases: Vec<&str> = Vec::new();
    for block in blocks.iter().filter(|b| !b.is_match) {
        for pattern in &block.patterns {
            if is_selectable(pattern) && !aliases.contains(&pattern.as_str()) {
                aliases.push(pattern);
            }
        }
    }
    aliases.iter().map(|a| resolve(blocks, a)).collect()
}

/// Apply every block matching `alias`, first value wins.
fn resolve(blocks: &[Block], alias: &str) -> SshHost {
    let mut host = SshHost {
        alias: alias.to_string(),
        ..SshHost::default()
    };
    for block in blocks.iter().filter(|b| !b.is_match && b.applies_to(alias)) {
        for (key, value) in &block.settings {
            match key.as_str() {
                "hostname" if host.host_name.is_none() => {
                    host.host_name = Some(unquote(value));
                }
                "user" if host.user.is_none() => host.user = Some(unquote(value)),
                "port" if host.port.is_none() => host.port = unquote(value).parse().ok(),
                "proxyjump" if host.proxy_jump.is_none() => {
                    host.proxy_jump = Some(unquote(value));
                }
                // Unlike the scalars, identities accumulate across blocks.
                "identityfile" => {
                    for file in tokens(value) {
                        if !host.identity_files.contains(&file) {
                            host.identity_files.push(file);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    host
}

/// A pattern is a pickable alias only if it is literal.
fn is_selectable(pattern: &str) -> bool {
    !pattern.is_empty() && !pattern.contains(['*', '?', '!'])
}

fn feed(
    text: &str,
    blocks: &mut Vec<Block>,
    current: &mut Block,
    include: &mut dyn FnMut(&str) -> Vec<String>,
    depth: usize,
) {
    for raw in text.lines() {
        let line = raw.trim();
        // OpenSSH only honours whole-line comments; a `#` after a value is
        // part of the value.
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((keyword, rest)) = split_directive(line) else {
            continue;
        };
        match keyword.as_str() {
            "host" => {
                flush(blocks, current);
                *current = Block {
                    patterns: tokens(rest),
                    ..Block::default()
                };
            }
            "match" => {
                flush(blocks, current);
                *current = Block {
                    is_match: true,
                    ..Block::default()
                };
            }
            "include" => {
                if depth >= MAX_INCLUDE_DEPTH {
                    continue; // Almost certainly a cycle; stop rather than hang.
                }
                for pattern in tokens(rest) {
                    for included in include(&pattern) {
                        feed(&included, blocks, current, include, depth + 1);
                    }
                }
            }
            _ => current.settings.push((keyword, rest.trim().to_string())),
        }
    }
}

/// Push `current` if it carries anything, and leave a blank behind.
fn flush(blocks: &mut Vec<Block>, current: &mut Block) {
    if !current.settings.is_empty() || !current.patterns.is_empty() {
        blocks.push(std::mem::take(current));
    }
}

/// Split `Keyword value`, `Keyword=value` and the whitespace-around-`=` forms.
fn split_directive(line: &str) -> Option<(String, &str)> {
    let end = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let (keyword, rest) = line.split_at(end);
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
    if keyword.is_empty() || rest.is_empty() {
        return None;
    }
    Some((keyword.to_ascii_lowercase(), rest))
}

/// Split on whitespace, honouring double quotes (paths with spaces are rare
/// but they do happen, and mis-splitting one produces a nonsense sidebar).
fn tokens(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    for ch in value.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(current);
    }
    out
}

/// Strip one layer of surrounding double quotes from a whole value.
fn unquote(value: &str) -> String {
    let value = value.trim();
    match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(inner) => inner.to_string(),
        None => value.to_string(),
    }
}

/// `ssh_config(5)` glob matching: `*` spans anything, `?` one character.
///
/// Shared by `Host` pattern matching and `Include` expansion, which use the
/// same syntax.
fn wildcard_match(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    // Classic two-pointer backtracking: remember the last `*` and the input
    // position it was matched at, and resume there on a mismatch.
    let (mut p, mut v) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, v));
            p += 1;
        } else if let Some((sp, sv)) = star {
            p = sp + 1;
            v = sv + 1;
            star = Some((sp, sv + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// Expand an `Include` pattern into concrete files.
///
/// Relative patterns are resolved against `base` (`~/.ssh`), a leading `~` is
/// expanded, and each path component may contain wildcards.
fn glob(pattern: &str, base: &Path) -> Vec<PathBuf> {
    let expanded = expand_tilde(pattern);
    let full = if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    };

    let mut matches: Vec<PathBuf> = vec![PathBuf::new()];
    for component in full.components() {
        let part = component.as_os_str().to_string_lossy().into_owned();
        if part.contains(['*', '?']) {
            let mut next = Vec::new();
            for dir in &matches {
                let Ok(entries) = fs::read_dir(dir) else {
                    continue;
                };
                let mut hits: Vec<PathBuf> = entries
                    .flatten()
                    .filter(|e| wildcard_match(&part, &e.file_name().to_string_lossy()))
                    .map(|e| e.path())
                    .collect();
                // read_dir order is arbitrary; OpenSSH sorts, and so must we or
                // the winner of a first-value-wins race changes run to run.
                hits.sort();
                next.extend(hits);
            }
            matches = next;
        } else {
            for dir in &mut matches {
                dir.push(&part);
            }
        }
        if matches.is_empty() {
            break;
        }
    }
    matches.retain(|p| p.is_file());
    matches
}

fn expand_tilde(path: &str) -> PathBuf {
    let Some(rest) = path.strip_prefix("~/") else {
        return PathBuf::from(path);
    };
    match directories::BaseDirs::new() {
        Some(dirs) => dirs.home_dir().join(rest),
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# a comment
Host lo-test
    HostName 127.0.0.1
    User claude
    IdentityFile ~/.ssh/id_ed25519

Host prod prod-eu
  hostname   prod.example.com
  PORT=2222
  ProxyJump bastion

Host *
    User fallback
    ServerAliveInterval 30
";

    #[test]
    fn parses_multiple_hosts() {
        let hosts = parse_hosts(SAMPLE);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, ["lo-test", "prod", "prod-eu"]);

        let lo = &hosts[0];
        assert_eq!(lo.host_name.as_deref(), Some("127.0.0.1"));
        assert_eq!(lo.user.as_deref(), Some("claude"));
        assert_eq!(lo.identity_files, ["~/.ssh/id_ed25519"]);
        assert_eq!(lo.summary(), "claude@127.0.0.1");
    }

    #[test]
    fn wildcard_block_supplies_defaults_but_is_not_listed() {
        let hosts = parse_hosts(SAMPLE);
        assert!(hosts.iter().all(|h| h.alias != "*"));
        // `prod` sets no User, so the trailing `Host *` provides one...
        let prod = hosts.iter().find(|h| h.alias == "prod").unwrap();
        assert_eq!(prod.user.as_deref(), Some("fallback"));
        // ...but it must not override a User the host block already set.
        let lo = hosts.iter().find(|h| h.alias == "lo-test").unwrap();
        assert_eq!(lo.user.as_deref(), Some("claude"));
    }

    #[test]
    fn one_block_can_name_several_aliases() {
        let hosts = parse_hosts(SAMPLE);
        for alias in ["prod", "prod-eu"] {
            let host = hosts.iter().find(|h| h.alias == alias).unwrap();
            assert_eq!(host.host_name.as_deref(), Some("prod.example.com"));
            assert_eq!(host.port, Some(2222));
            assert_eq!(host.proxy_jump.as_deref(), Some("bastion"));
        }
    }

    #[test]
    fn keywords_are_case_insensitive_and_whitespace_is_free_form() {
        let hosts = parse_hosts(
            "HOST   odd\n\thOsTnAmE\t=\todd.example.com \n  user   = bob\n  Port = 42\n",
        );
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host_name.as_deref(), Some("odd.example.com"));
        assert_eq!(hosts[0].user.as_deref(), Some("bob"));
        assert_eq!(hosts[0].port, Some(42));
    }

    #[test]
    fn settings_before_any_host_line_are_global_defaults() {
        let hosts = parse_hosts("User global\n\nHost a\n  HostName a.example.com\n");
        assert_eq!(hosts[0].user.as_deref(), Some("global"));
    }

    #[test]
    fn negated_pattern_excludes_a_host_from_a_wildcard_block() {
        let hosts = parse_hosts(
            "Host a\n  HostName a.net\nHost b\n  HostName b.net\nHost * !b\n  User shared\n",
        );
        let a = hosts.iter().find(|h| h.alias == "a").unwrap();
        let b = hosts.iter().find(|h| h.alias == "b").unwrap();
        assert_eq!(a.user.as_deref(), Some("shared"));
        assert_eq!(b.user, None);
    }

    #[test]
    fn match_blocks_are_ignored_but_do_not_leak() {
        let hosts = parse_hosts(
            "Host a\n  HostName a.net\nMatch host b\n  User leaked\nHost b\n  HostName b.net\n",
        );
        assert_eq!(hosts.len(), 2);
        assert!(hosts.iter().all(|h| h.user.is_none()));
    }

    #[test]
    fn identity_files_accumulate_and_deduplicate() {
        let hosts = parse_hosts(
            "Host a\n  IdentityFile ~/.ssh/one\n  IdentityFile ~/.ssh/two\nHost *\n  IdentityFile ~/.ssh/one\n  IdentityFile ~/.ssh/three\n",
        );
        assert_eq!(
            hosts[0].identity_files,
            ["~/.ssh/one", "~/.ssh/two", "~/.ssh/three"]
        );
    }

    #[test]
    fn quoted_values_survive_spaces() {
        let hosts = parse_hosts("Host a\n  IdentityFile \"~/my keys/id\"\n");
        assert_eq!(hosts[0].identity_files, ["~/my keys/id"]);
    }

    #[test]
    fn trailing_hash_is_part_of_the_value_not_a_comment() {
        let hosts = parse_hosts("Host a\n  HostName a.net # not a comment\n");
        assert_eq!(hosts[0].host_name.as_deref(), Some("a.net # not a comment"));
    }

    #[test]
    fn junk_lines_are_skipped_without_panicking() {
        let blocks = parse("Host\n=\n   \nHostName\n#\nHost ok\n  Port notanumber\n");
        let hosts = hosts_from(&blocks);
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].alias, "ok");
        assert_eq!(hosts[0].port, None);
    }

    #[test]
    fn includes_are_spliced_where_they_appear() {
        let mut include = |pattern: &str| match pattern {
            "config.d/*" => vec![
                "Host inc-a\n  HostName a.inc\n".to_string(),
                "Host inc-b\n  HostName b.inc\n".to_string(),
            ],
            _ => Vec::new(),
        };
        let blocks = parse_with_includes(
            "Include config.d/*\nHost local\n  HostName local.net\n",
            &mut include,
        );
        let hosts = hosts_from(&blocks);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, ["inc-a", "inc-b", "local"]);
    }

    #[test]
    fn an_include_inside_a_block_continues_that_block() {
        let mut include = |_: &str| vec!["  User from-include\n".to_string()];
        let hosts = hosts_from(&parse_with_includes(
            "Host a\n  HostName a.net\n  Include frag\n",
            &mut include,
        ));
        assert_eq!(hosts[0].user.as_deref(), Some("from-include"));
    }

    #[test]
    fn include_cycles_terminate() {
        let mut include = |_: &str| vec!["Include self\n".to_string()];
        // The value is that this returns at all.
        let blocks = parse_with_includes("Include self\nHost a\n  Port 1\n", &mut include);
        assert_eq!(hosts_from(&blocks).len(), 1);
    }

    #[test]
    fn globbing_reads_real_included_files_in_sorted_order() {
        let dir = std::env::temp_dir().join(format!("sshw-cfg-{}", std::process::id()));
        let sub = dir.join("config.d");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("20-b.conf"), "Host inc-b\n  HostName b.inc\n").unwrap();
        fs::write(sub.join("10-a.conf"), "Host inc-a\n  HostName a.inc\n").unwrap();
        fs::write(sub.join("skip.txt"), "Host nope\n").unwrap();
        let config = dir.join("config");
        fs::write(
            &config,
            "Include config.d/*.conf\nHost main\n  HostName main.net\n",
        )
        .unwrap();

        let hosts = hosts_at(&config);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, ["inc-a", "inc-b", "main"]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_config_is_empty_not_an_error() {
        assert!(hosts_at(Path::new("/nonexistent/sshw/config")).is_empty());
    }

    #[test]
    fn wildcards() {
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("prod-*", "prod-eu"));
        assert!(wildcard_match("*.example.com", "a.example.com"));
        assert!(wildcard_match("a?c", "abc"));
        assert!(wildcard_match("*a*b*", "xxayybzz"));
        assert!(!wildcard_match("a?c", "ac"));
        assert!(!wildcard_match("prod-*", "prod"));
        assert!(!wildcard_match("*.example.com", "example.com"));
        assert!(wildcard_match("", ""));
        assert!(!wildcard_match("", "x"));
    }
}
