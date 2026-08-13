//! The live half of sshw.
//!
//! [`sshw_proto::Session`] describes what *should* exist: workspaces, tabs, a
//! tree of panes. This module owns what actually does: the `ControlMaster`
//! connections, the `ya sub` subscriptions, and one pty per pane. The session
//! is plain data and can be serialised; nothing here can, which is exactly why
//! they are separate.
//!
//! Connecting is the one slow operation, and it is slow in a way the user
//! notices — a cold `ssh` to a host across an ocean, possibly stopping to touch
//! a hardware key. So it happens on a background thread and reports back
//! through a channel; the UI stays responsive and shows the host as
//! `Connecting` meanwhile.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use anyhow::{Context, Result, anyhow};
use sshw_proto::{PaneId, PaneKind};
use sshw_ssh::{HostCaps, Master, SubMessage, YaziSub, YaziTracker, ssh_argv_tty};
use sshw_term::{PtyCommand, PtySession, PtySize};

/// Something a background thread learned about a host.
#[derive(Debug)]
pub enum RuntimeEvent {
    Connected {
        host: String,
        caps: Box<HostCaps>,
        /// Path of the `$EDITOR` shim, absent if it could not be installed.
        opener: Option<String>,
    },
    ConnectFailed {
        host: String,
        reason: String,
    },
}

/// One host's live connection, capabilities, and Yazi picture.
pub struct HostConn {
    pub master: Master,
    pub caps: Option<HostCaps>,
    /// Live view of every Yazi on this host. Kept fed by [`Runtime::pump`].
    pub tracker: YaziTracker,
    /// Absolute path of the `$EDITOR` shim on the host, when it installed.
    pub opener: Option<String>,
    sub: Option<YaziSub>,
    sub_rx: Option<Receiver<SubMessage>>,
}

impl HostConn {
    /// Where the Yazi with this client id is pointing, if we have heard from it.
    ///
    /// Prefers the hovered entry over the directory, because "open what I am
    /// looking at" is what pressing the key means when a file is highlighted.
    pub fn target_of(&self, client_id: u64) -> Option<&str> {
        // Yazi numbers tabs from 1, and a fresh instance has exactly one.
        for tab in 1..=9 {
            if let Some(state) = self.tracker.get(client_id, tab)
                && let Some(target) = state.target()
            {
                return Some(target);
            }
        }
        None
    }

    pub fn cwd_of(&self, client_id: u64) -> Option<&str> {
        for tab in 1..=9 {
            if let Some(state) = self.tracker.get(client_id, tab) {
                return state.cwd.as_deref();
            }
        }
        None
    }
}

/// Every process sshw has started, indexed the way the session indexes them.
#[derive(Default)]
pub struct Runtime {
    hosts: HashMap<String, HostConn>,
    panes: HashMap<PaneId, PtySession>,
    /// Raw output per pane, tapped before the parser. This is what crosses the
    /// socket to attached clients; see [`PtySession::spawn_tapped`].
    taps: HashMap<PaneId, Receiver<Vec<u8>>>,
    channel: Option<(Sender<RuntimeEvent>, Receiver<RuntimeEvent>)>,
}

impl Runtime {
    pub fn new() -> Self {
        Self {
            hosts: HashMap::new(),
            panes: HashMap::new(),
            taps: HashMap::new(),
            channel: Some(channel()),
        }
    }

    fn sender(&self) -> Sender<RuntimeEvent> {
        self.channel.as_ref().expect("runtime channel").0.clone()
    }

    /// Open a master connection to `host` in the background.
    ///
    /// Returns immediately. The caller marks the workspace `Connecting` and
    /// waits for a [`RuntimeEvent`].
    pub fn connect(&mut self, host: &str) {
        let host = host.to_string();
        let tx = self.sender();
        thread::spawn(move || {
            let event = match connect_and_probe(&host) {
                Ok((caps, opener)) => RuntimeEvent::Connected {
                    host,
                    caps: Box::new(caps),
                    opener,
                },
                Err(err) => RuntimeEvent::ConnectFailed {
                    host,
                    // The chain matters here: the useful half of an ssh failure
                    // ("Permission denied (publickey)") is in the source, not
                    // the context we wrapped it in.
                    reason: format!("{err:#}"),
                },
            };
            let _ = tx.send(event);
        });
    }

    /// Record a successful connection and start following its Yazis.
    pub fn adopt(&mut self, host: &str, caps: HostCaps, opener: Option<String>) {
        let mut master = Master::new(host);
        // The background thread already opened the socket; this just reads the
        // state back so `refresh` reports Connected rather than Disconnected.
        master.refresh();

        let mut conn = HostConn {
            master,
            caps: Some(caps),
            tracker: YaziTracker::new(),
            opener,
            sub: None,
            sub_rx: None,
        };

        // No `ya` on the host means no event channel, so no handoff. That is a
        // degraded but usable workspace: shells and editors still work.
        if let Some(ya) = conn.caps.as_ref().and_then(|c| c.ya.clone()) {
            let (sub, rx) = YaziSub::spawn(host, &ya, "cd,hover");
            conn.sub = Some(sub);
            conn.sub_rx = Some(rx);
        }

        self.hosts.insert(host.to_string(), conn);
    }

    /// Drain background results. Call once per loop iteration.
    pub fn poll(&mut self) -> Vec<RuntimeEvent> {
        let mut out = Vec::new();
        let Some((_, rx)) = self.channel.as_ref() else {
            return out;
        };
        while let Ok(event) = rx.try_recv() {
            out.push(event);
        }
        out
    }

    /// Feed every tracker from its subscription. Returns how many events landed.
    pub fn pump(&mut self) -> usize {
        let mut n = 0;
        for conn in self.hosts.values_mut() {
            if let Some(rx) = conn.sub_rx.as_ref() {
                n += conn.tracker.pump(rx);
            }
        }
        n
    }

    pub fn host(&self, alias: &str) -> Option<&HostConn> {
        self.hosts.get(alias)
    }

    pub fn is_connected(&self, alias: &str) -> bool {
        self.hosts.contains_key(alias)
    }

    pub fn caps(&self, alias: &str) -> Option<&HostCaps> {
        self.hosts.get(alias).and_then(|c| c.caps.as_ref())
    }

    /// Drop a host: stop its subscription and close the master.
    pub fn disconnect(&mut self, alias: &str) {
        if let Some(mut conn) = self.hosts.remove(alias) {
            if let Some(sub) = conn.sub.as_mut() {
                sub.stop();
            }
            let _ = conn.master.disconnect();
        }
    }

    // ---- panes -----------------------------------------------------------

    pub fn pane(&self, id: PaneId) -> Option<&PtySession> {
        self.panes.get(&id)
    }

    pub fn has_pane(&self, id: PaneId) -> bool {
        self.panes.contains_key(&id)
    }

    /// Start the process a pane describes.
    pub fn spawn_pane(
        &mut self,
        id: PaneId,
        kind: &PaneKind,
        host: &str,
        cmds: &Commands,
        size: PtySize,
    ) -> Result<()> {
        let argv = self.argv_for(kind, host, cmds)?;
        let (program, rest) = argv.split_first().expect("argv is never empty");
        let mut cmd = PtyCommand::new(program).args(rest);
        // Programs that ask "am I in a terminal that can do colour?" get the
        // same answer sshw itself got, so a pane looks like the outer terminal.
        cmd = cmd.env("TERM", "xterm-256color");
        // Seed the tracker with where this browser is about to start, since
        // `ya sub` will say nothing until it moves.
        if let PaneKind::Browser { client_id } = kind
            && let Ok(start) = self.browser_start_dir(host, cmds)
            && let Some(conn) = self.hosts.get_mut(host)
        {
            conn.tracker.seed(*client_id, start);
        }

        let (tap, output) = channel();
        let session = PtySession::spawn_tapped(cmd, size, 10_000, Some(tap))
            .with_context(|| format!("starting {}", argv.join(" ")))?;
        self.panes.insert(id, session);
        self.taps.insert(id, output);
        Ok(())
    }

    /// Where a browser pane starts: `default_dir` if set, else the remote home.
    fn browser_start_dir(&self, host: &str, cmds: &Commands) -> Result<String> {
        let caps = self
            .caps(host)
            .ok_or_else(|| anyhow!("{host} is not connected yet"))?;
        Ok(match cmds.start_dir.as_deref() {
            Some(dir) => caps.abs_path(dir),
            None => caps.home.clone(),
        })
    }

    /// The exact command line a pane kind turns into.
    ///
    /// Kept separate from spawning so it can be asserted in tests without
    /// starting anything — the `ssh://` rule in particular is worth pinning.
    pub fn argv_for(&self, kind: &PaneKind, host: &str, cmds: &Commands) -> Result<Vec<String>> {
        Ok(match kind {
            // No command at all: `ssh -tt host` gives an interactive login
            // shell, chosen by the remote account rather than guessed by us.
            PaneKind::RemoteShell => ssh_argv_tty(host, &[]),

            PaneKind::Browser { client_id } => {
                let caps = self
                    .caps(host)
                    .ok_or_else(|| anyhow!("{host} is not connected yet"))?;
                let yazi = caps.yazi.as_deref().ok_or_else(|| {
                    anyhow!("{host} has no yazi on its PATH — install it there to browse")
                })?;
                let start = self.browser_start_dir(host, cmds)?;
                let id = client_id.to_string();
                let browse = cmds.browse.as_deref().unwrap_or(yazi);

                // `env VAR=… cmd` rather than exporting through ssh: SendEnv
                // needs matching AcceptEnv in the host's sshd config, which we
                // cannot count on and must not ask the user to change.
                let mut remote: Vec<String> = vec!["env".to_string()];
                if let Some(shim) = self.hosts.get(host).and_then(|c| c.opener.as_ref()) {
                    for (key, value) in sshw_ssh::opener::env(shim) {
                        remote.push(format!("{key}={value}"));
                    }
                }
                remote.extend([browse.to_string(), "--client-id".to_string(), id, start]);
                let borrowed: Vec<&str> = remote.iter().map(String::as_str).collect();
                ssh_argv_tty(host, &borrowed)
            }

            // The one kind that runs locally. Fresh *is* the download/upload
            // mechanism, so it belongs on this side of the connection.
            PaneKind::Editor { target } => {
                let mut argv = vec![cmds.editor.clone()];
                argv.extend(cmds.editor_args.iter().cloned());
                argv.push(target.to_string());
                argv
            }

            PaneKind::LocalShell => {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
                vec![shell]
            }

            // A `[[keys.command]]` pane. The string goes to a shell rather than
            // being split here, so a binding can use pipes and quoting the way
            // the user wrote it.
            PaneKind::Command { command, on_host } => {
                if *on_host {
                    ssh_argv_tty(host, &["sh", "-lc", command])
                } else {
                    vec!["sh".to_string(), "-lc".to_string(), command.clone()]
                }
            }
        })
    }

    pub fn write_input(&self, id: PaneId, bytes: &[u8]) {
        if let Some(session) = self.panes.get(&id) {
            let _ = session.write_input(bytes);
        }
    }

    pub fn resize(&self, id: PaneId, rows: u16, cols: u16) {
        if let Some(session) = self.panes.get(&id)
            && rows > 0
            && cols > 0
        {
            let current = session.size();
            if current.rows != rows || current.cols != cols {
                let _ = session.resize(rows, cols);
            }
        }
    }

    pub fn kill_pane(&mut self, id: PaneId) {
        if let Some(session) = self.panes.remove(&id) {
            let _ = session.kill();
        }
        self.taps.remove(&id);
    }

    /// Everything the panes have written since the last call.
    ///
    /// Chunks are concatenated per pane so a burst becomes one socket frame
    /// rather than hundreds; order within a pane is preserved, which is the
    /// only ordering a terminal stream cares about.
    pub fn drain_output(&mut self) -> Vec<(PaneId, Vec<u8>)> {
        let mut out = Vec::new();
        for (id, rx) in &self.taps {
            let mut buf = Vec::new();
            while let Ok(chunk) = rx.try_recv() {
                buf.extend_from_slice(&chunk);
            }
            if !buf.is_empty() {
                out.push((*id, buf));
            }
        }
        out
    }

    /// The bytes that reproduce a pane's current screen on a fresh terminal.
    ///
    /// This is what makes reattaching show a populated pane instead of a blank
    /// one. `state_formatted` replays contents, colours, mouse mode and
    /// bracketed paste, but not the alternate-screen switch — so that is
    /// re-emitted by hand, otherwise a reattached client renders a full-screen
    /// app like Yazi onto the normal screen and scrolls it away.
    pub fn replay(&self, id: PaneId) -> Option<Vec<u8>> {
        let session = self.panes.get(&id)?;
        let term = session.term();
        let mut out = Vec::new();
        if term.alternate_screen() {
            out.extend_from_slice(b"\x1b[?1049h");
        }
        out.extend(term.screen().state_formatted());
        Some(out)
    }

    /// Panes whose process has exited, so the session can reflect it.
    pub fn dead_panes(&self) -> Vec<PaneId> {
        self.panes
            .iter()
            .filter(|(_, s)| !s.is_alive())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Stop everything. Called on quit so no ssh is orphaned.
    pub fn shutdown(&mut self) {
        let ids: Vec<_> = self.panes.keys().copied().collect();
        for id in ids {
            self.kill_pane(id);
        }
        let hosts: Vec<_> = self.hosts.keys().cloned().collect();
        for host in hosts {
            // Leave the master up: ControlPersist means the next sshw start
            // reuses it and connects instantly. Only the subscription must go.
            if let Some(conn) = self.hosts.get_mut(&host)
                && let Some(sub) = conn.sub.as_mut()
            {
                sub.stop();
            }
        }
    }
}

fn connect_and_probe(host: &str) -> Result<(HostCaps, Option<String>)> {
    let mut master = Master::new(host);
    master
        .connect()
        .with_context(|| format!("connecting to {host}"))?;
    let caps = sshw_ssh::probe(host).with_context(|| format!("probing {host}"))?;
    // A host that will not take the shim — read-only home, no write permission —
    // is still perfectly usable; you lose `o` inside Yazi and fall back to
    // prefix+e. So this never fails the connection, it just reports absence.
    let opener = sshw_ssh::install_opener(host, &caps.home).ok();
    Ok((caps, opener))
}

/// The commands sshw runs on the user's behalf, from config.
#[derive(Debug, Clone)]
pub struct Commands {
    /// Local editor. Receives an `ssh://` URL.
    pub editor: String,
    pub editor_args: Vec<String>,
    /// Override for the remote browser; `None` uses whatever the probe found.
    pub browse: Option<String>,
    /// Where a browser pane starts, instead of the remote `$HOME`.
    pub start_dir: Option<String>,
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            editor: "fresh".to_string(),
            // Keeps a pane from stalling on an upgrade ping, and keeps sshw's
            // panes out of the editor's telemetry.
            editor_args: vec!["--no-upgrade-check".to_string()],
            browse: None,
            start_dir: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sshw_proto::RemoteUrl;

    #[test]
    fn editor_panes_are_local_and_always_ssh_urls() {
        let rt = Runtime::new();
        let url = RemoteUrl::new("prod", "/srv/api").unwrap();
        let argv = rt
            .argv_for(
                &PaneKind::Editor { target: url },
                "prod",
                &Commands::default(),
            )
            .unwrap();

        // Local: the editor is argv[0], not ssh.
        assert_eq!(argv[0], "fresh");
        assert!(!argv.iter().any(|a| a == "ssh"));
        // And the target is the only form Fresh actually honours.
        assert_eq!(argv.last().unwrap(), "ssh://prod/srv/api");
        assert!(!argv.last().unwrap().contains("prod:/srv"));
    }

    #[test]
    fn remote_shell_asks_ssh_for_a_tty_and_no_command() {
        let rt = Runtime::new();
        let argv = rt
            .argv_for(&PaneKind::RemoteShell, "prod", &Commands::default())
            .unwrap();
        assert_eq!(argv[0], "ssh");
        assert!(argv.contains(&"-tt".to_string()));
        // No `--`: a login shell is what we want, and naming one would override
        // the remote account's choice.
        assert!(!argv.contains(&"--".to_string()));
    }

    #[test]
    fn a_browser_pane_on_an_unconnected_host_explains_itself() {
        let rt = Runtime::new();
        let err = rt
            .argv_for(
                &PaneKind::Browser { client_id: 7 },
                "prod",
                &Commands::default(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("not connected"), "{err}");
    }
}
