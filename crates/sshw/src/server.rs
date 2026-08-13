//! The background server.
//!
//! It owns every pty and every `ControlMaster`; clients own only pixels. That
//! split is the whole point of detaching: close the terminal, or lose the
//! laptop's wifi, and the remote shells, the Yazi, and the editor keep running
//! because nothing they depend on lived in the thing that went away.
//!
//! Pane output crosses the socket as **raw bytes**, tapped before the parser.
//! The server parses too, but only for itself — pane titles and the
//! `sshw-open:` handoff are read out of its grid. What the client renders is
//! the original stream, so alternate screen, mouse modes and bracketed paste
//! arrive intact rather than being re-encoded from cells.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use sshw_proto::{
    Bytes, ConnState, Event, PROTOCOL_VERSION, ReplyFrame, Request, RequestFrame, Response,
    ServerMessage, ToastLevel, to_line,
};

use crate::app::{App, Level};
use crate::config::Config;

/// Where a named session's socket lives.
pub fn socket_path(name: &str) -> PathBuf {
    sshw_ssh::master::control_dir().join(format!("session-{}.sock", sanitise(name)))
}

fn sanitise(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Is a server already listening here?
///
/// A socket file left behind by a killed server still exists but refuses
/// connections, so this connects rather than calling `exists()`.
pub fn is_running(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

enum Incoming {
    Joined(ClientHandle),
    Frame { client: u64, frame: RequestFrame },
    Left(u64),
}

struct ClientHandle {
    id: u64,
    tx: Sender<ServerMessage>,
}

pub struct Server {
    app: App,
    clients: Vec<ClientHandle>,
    rx: Receiver<Incoming>,
    socket: PathBuf,
    stop: bool,
    /// Whether any client has ever attached. Guards the idle-exit rule.
    served: bool,
}

impl Server {
    pub fn bind(name: &str, cfg: Config) -> Result<Self> {
        let socket = socket_path(name);
        if is_running(&socket) {
            anyhow::bail!("a server for session {name:?} is already running");
        }
        // A stale socket from a crashed server would make bind fail with
        // EADDRINUSE; we already know nothing is listening.
        let _ = std::fs::remove_file(&socket);
        sshw_ssh::master::ensure_control_dir()?;

        let listener =
            UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
        // Anyone who can write here can send keystrokes to an authenticated
        // remote shell, so this is a real permission, not hygiene.
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;

        let (tx, rx) = channel();
        thread::spawn(move || accept_loop(listener, tx));

        Ok(Server {
            app: App::new(cfg),
            clients: Vec::new(),
            rx,
            socket,
            stop: false,
            served: false,
        })
    }

    /// Open a workspace before any client attaches, so `sshw <host>` works even
    /// when it had to start the server first.
    pub fn preopen(&mut self, host: &str) {
        self.app.open_host(host);
    }

    pub fn run(&mut self) -> Result<()> {
        while !self.stop {
            self.drain_incoming();
            self.app.tick()?;
            self.pump_output();
            self.publish_state();

            // Exit only once a client has come and gone leaving nothing behind.
            // Without the `served` guard a freshly spawned server exits before
            // its first client can connect, because at that instant it has
            // neither clients nor workspaces — which is also the state it is
            // started in.
            if self.served && self.clients.is_empty() && self.app.session.workspaces.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(8));
        }
        self.broadcast(ServerMessage::Event(Event::Shutdown {
            reason: "server stopped".to_string(),
        }));
        self.app.runtime.shutdown();
        let _ = std::fs::remove_file(&self.socket);
        Ok(())
    }

    fn drain_incoming(&mut self) {
        while let Ok(incoming) = self.rx.try_recv() {
            match incoming {
                Incoming::Joined(handle) => {
                    self.served = true;
                    self.clients.push(handle);
                }
                Incoming::Left(id) => self.clients.retain(|c| c.id != id),
                Incoming::Frame { client, frame } => {
                    let response = self.handle(client, frame.request);
                    self.reply(client, ReplyFrame::new(frame.id, response));
                }
            }
        }
    }

    fn handle(&mut self, client: u64, request: Request) -> Response {
        use crate::keys::Action;
        match request {
            Request::Hello { protocol, .. } => {
                if protocol != PROTOCOL_VERSION {
                    return Response::error(format!(
                        "client speaks protocol {protocol}, this server speaks {PROTOCOL_VERSION} \
                         — run the same sshw on both ends"
                    ));
                }
                Response::Hello {
                    server: env!("CARGO_PKG_VERSION").to_string(),
                    protocol: PROTOCOL_VERSION,
                }
            }
            Request::Snapshot => Response::Snapshot {
                session: Box::new(self.app.session.clone()),
            },
            Request::Attach { pane, replay } => {
                if replay && let Some(bytes) = self.app.runtime.replay(pane) {
                    self.send(
                        client,
                        ServerMessage::Event(Event::Output {
                            pane,
                            data: Bytes::new(bytes),
                        }),
                    );
                }
                Response::Ok
            }
            Request::Detach { .. } => Response::Ok,
            Request::Input { pane, data } => {
                self.app.runtime.write_input(pane, data.as_slice());
                Response::Ok
            }
            Request::Resize { pane, cols, rows } => {
                self.app.runtime.resize(pane, rows, cols);
                Response::Ok
            }

            Request::OpenWorkspace { host_alias } => {
                self.app.open_host(&host_alias);
                self.app.start_pending_panes();
                Response::Created {
                    pane: None,
                    tab: None,
                    workspace: self.app.session.active,
                }
            }
            Request::CloseWorkspace { .. } => {
                self.app.act(Action::CloseWorkspace);
                Response::Ok
            }
            Request::Connect { .. } => {
                self.app.act(Action::Reconnect);
                Response::Ok
            }
            Request::Disconnect { workspace } => {
                if let Some(ws) = self.app.session.workspace(workspace) {
                    let host = ws.host_alias.clone();
                    self.app.runtime.disconnect(&host);
                }
                Response::Ok
            }
            Request::RenameWorkspace { workspace, name } => {
                if let Some(ws) = self.app.session.workspace_mut(workspace) {
                    ws.custom_name = name;
                }
                Response::Ok
            }

            Request::NewTab { kind } => {
                let kind = self.app.resolve_kind(kind);
                let tab = self.app.session.new_tab(kind);
                self.app.start_pending_panes();
                Response::Created {
                    pane: None,
                    tab,
                    workspace: None,
                }
            }
            Request::CloseTab { .. } => {
                self.app.act(Action::CloseTab);
                Response::Ok
            }
            Request::Split { dir, kind } => {
                let pane = self.app.split_for(dir, self.app.resolve_kind(kind));
                Response::Created {
                    pane,
                    tab: None,
                    workspace: None,
                }
            }
            Request::ClosePane { pane } => {
                self.app.runtime.kill_pane(pane);
                self.app.session.close_pane(pane);
                Response::Ok
            }
            Request::FocusPane { pane } => {
                self.app.session.focus_pane(pane);
                Response::Ok
            }
            Request::FocusDir { area, dir } => {
                self.app.focus_in(area, dir);
                Response::Ok
            }
            Request::CycleFocus { forward } => {
                if let Some(tab) = self.app.session.active_tab_mut() {
                    tab.cycle_focus(forward);
                }
                Response::Ok
            }
            Request::ToggleZoom => {
                self.app.act(Action::Zoom);
                Response::Ok
            }
            Request::ResizeSplit { .. } => Response::Ok,

            Request::HandoffToEditor { pane, hovered } => {
                self.app.handoff(pane, hovered);
                Response::Ok
            }
            Request::PointBrowserAt { pane, path } => {
                self.app.point_browser_at(pane, &path);
                Response::Ok
            }

            Request::SelectTab { workspace, tab } => {
                if let Some(ws) = self.app.session.workspace_mut(workspace)
                    && let Some(idx) = ws.tabs.iter().position(|t| t.id == tab)
                {
                    ws.active_tab = idx;
                }
                Response::Ok
            }
            Request::CycleTab { forward } => {
                if let Some(ws) = self.app.session.active_workspace_mut() {
                    ws.cycle_tab(forward);
                }
                Response::Ok
            }
            Request::SelectWorkspace { workspace } => {
                if self.app.session.workspace(workspace).is_some() {
                    self.app.session.active = Some(workspace);
                    if let Some(idx) = self
                        .app
                        .session
                        .workspaces
                        .iter()
                        .position(|w| w.id == workspace)
                    {
                        self.app.session.selected = idx;
                    }
                }
                Response::Ok
            }
            Request::CycleWorkspace { forward } => {
                self.app.session.select(if forward { 1 } else { -1 });
                // `select` moves the sidebar cursor; opening is what makes it
                // current, and there is nothing to open here.
                if let Some(ws) = self.app.session.workspaces.get(self.app.session.selected) {
                    self.app.session.active = Some(ws.id);
                }
                Response::Ok
            }

            Request::RunDetached { command, on_host } => {
                self.app.run_detached(&command, on_host);
                Response::Ok
            }
            Request::Bye => {
                self.clients.retain(|c| c.id != client);
                Response::Ok
            }
            Request::Shutdown => {
                self.stop = true;
                Response::Ok
            }
        }
    }

    /// Ship pane output and anything else the clients need to know.
    fn pump_output(&mut self) {
        for (pane, data) in self.app.runtime.drain_output() {
            self.broadcast(ServerMessage::Event(Event::Output {
                pane,
                data: Bytes::new(data),
            }));
        }
    }

    /// Broadcast state the client cannot derive from the byte stream.
    fn publish_state(&mut self) {
        let mut events = Vec::new();

        // Toasts are raised on the server (connection failures, refused
        // handoffs) but shown by the client.
        for toast in self.app.toasts.drain(..) {
            events.push(Event::Toast {
                level: match toast.level {
                    Level::Info => ToastLevel::Info,
                    Level::Warn => ToastLevel::Warn,
                    Level::Error => ToastLevel::Error,
                },
                text: toast.text,
            });
        }

        // The live Yazi path. The client shows it in the sidebar and status
        // bar; it cannot see it otherwise, since it never runs `ya sub`.
        for ws in &self.app.session.workspaces {
            let Some(conn) = self.app.runtime.host(&ws.host_alias) else {
                continue;
            };
            for tab in &ws.tabs {
                for pane in &tab.panes {
                    let Some(client_id) = pane.kind.client_id() else {
                        continue;
                    };
                    if let Some(cwd) = conn.cwd_of(client_id) {
                        events.push(Event::BrowserMoved {
                            pane: pane.id,
                            cwd: cwd.to_string(),
                            hovered: conn.target_of(client_id).map(str::to_string),
                        });
                    }
                }
            }
        }

        let fingerprint = self.fingerprint();
        if fingerprint != self.app.last_published {
            self.app.last_published = fingerprint;
            events.push(Event::SessionChanged {
                session: Box::new(self.app.session.clone()),
            });
        }

        for event in events {
            self.broadcast(ServerMessage::Event(event));
        }
    }

    /// Cheap stand-in for "did the session structure change".
    ///
    /// Sending the whole session every tick would work and be simpler, but it
    /// is a few kilobytes of JSON at 120 Hz for a thing that changes when a
    /// human presses a key.
    fn fingerprint(&self) -> u64 {
        let s = &self.app.session;
        let mut h = s.workspaces.len() as u64;
        for ws in &s.workspaces {
            h = h.wrapping_mul(31).wrapping_add(ws.id.0);
            h = h.wrapping_mul(31).wrapping_add(ws.tabs.len() as u64);
            h = h.wrapping_mul(31).wrapping_add(ws.active_tab as u64);
            h = h.wrapping_mul(31).wrapping_add(match ws.conn {
                ConnState::Disconnected => 1,
                ConnState::Connecting => 2,
                ConnState::Connected => 3,
                ConnState::Failed { .. } => 4,
            });
            for tab in &ws.tabs {
                h = h.wrapping_mul(31).wrapping_add(tab.id.0);
                h = h.wrapping_mul(31).wrapping_add(tab.panes.len() as u64);
                h = h
                    .wrapping_mul(31)
                    .wrapping_add(tab.focused.map(|p| p.0).unwrap_or(0));
                h = h
                    .wrapping_mul(31)
                    .wrapping_add(tab.zoomed.map(|p| p.0).unwrap_or(0));
            }
        }
        h.wrapping_mul(31)
            .wrapping_add(s.active.map(|w| w.0).unwrap_or(0))
    }

    fn broadcast(&mut self, message: ServerMessage) {
        self.clients
            .retain(|client| client.tx.send(message.clone()).is_ok());
    }

    fn send(&mut self, client: u64, message: ServerMessage) {
        if let Some(handle) = self.clients.iter().find(|c| c.id == client) {
            let _ = handle.tx.send(message);
        }
    }

    fn reply(&mut self, client: u64, reply: ReplyFrame) {
        self.send(client, ServerMessage::Reply(reply));
    }
}

fn accept_loop(listener: UnixListener, tx: Sender<Incoming>) {
    let mut next_id = 1u64;
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let id = next_id;
        next_id += 1;

        let Ok(write_half) = stream.try_clone() else {
            continue;
        };
        let (out_tx, out_rx) = channel::<ServerMessage>();
        if tx
            .send(Incoming::Joined(ClientHandle { id, tx: out_tx }))
            .is_err()
        {
            return;
        }

        // One writer thread per client: a client that stops reading must not
        // stall the server loop that every other client depends on.
        thread::spawn(move || {
            let mut sink = write_half;
            while let Ok(message) = out_rx.recv() {
                let Ok(line) = to_line(&message) else {
                    continue;
                };
                if sink.write_all(line.as_bytes()).is_err() || sink.flush().is_err() {
                    break;
                }
            }
        });

        let tx = tx.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                match sshw_proto::from_line::<RequestFrame>(&line) {
                    Ok(frame) => {
                        if tx.send(Incoming::Frame { client: id, frame }).is_err() {
                            return;
                        }
                    }
                    // A frame we cannot parse is a bug or a version skew, not a
                    // reason to drop a connection carrying live terminals.
                    Err(_) => continue,
                }
            }
            let _ = tx.send(Incoming::Left(id));
        });
    }
}

/// Ask a running server to stop.
pub fn stop(name: &str) -> Result<()> {
    let path = socket_path(name);
    let mut stream = UnixStream::connect(&path)
        .with_context(|| format!("no server listening on {}", path.display()))?;
    let frame = RequestFrame::new(1, Request::Shutdown);
    stream.write_all(to_line(&frame)?.as_bytes())?;
    stream.flush()?;
    Ok(())
}

/// Every session with a live server.
pub fn list() -> Vec<String> {
    let dir = sshw_ssh::master::control_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            let name = name.strip_prefix("session-")?.strip_suffix(".sock")?;
            is_running(&path).then(|| name.to_string())
        })
        .collect();
    out.sort();
    out
}

/// Start a detached server for `name` and wait until it is listening.
pub fn spawn_detached(name: &str, open: Option<&str>) -> Result<()> {
    let exe = std::env::current_exe().context("locating the sshw binary")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("server").arg("--session").arg(name);
    if let Some(host) = open {
        cmd.arg("--open").arg(host);
    }
    // The server must outlive this process and must not scribble on the
    // terminal the client is about to take over.
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    // Leave the client's terminal session entirely. Without this the server is
    // still in the foreground process group of the client's controlling
    // terminal, so closing that terminal SIGHUPs the server too — and the whole
    // point of detaching is that it does not. `setsid` also detaches the
    // controlling terminal, so the daemon can never steal input from a pane.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // A pane's child dying must not take the server with it either.
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    cmd.spawn().context("starting the background server")?;

    let path = socket_path(name);
    for _ in 0..200 {
        if is_running(&path) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    anyhow::bail!(
        "background server did not start listening on {}",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_names_cannot_escape_the_socket_directory() {
        // A name is user input and lands in a filename.
        let path = socket_path("../../etc/passwd");
        assert!(!path.to_string_lossy().contains(".."));
        assert!(path.to_string_lossy().ends_with(".sock"));
    }

    #[test]
    fn a_missing_socket_is_not_running() {
        assert!(!is_running(Path::new("/nonexistent/sshw-test.sock")));
    }

    /// The property the whole feature rests on: a client leaving must not take
    /// the session with it, and the next client must find it intact.
    ///
    /// Runs against a real socket and the real protocol. No SSH is needed —
    /// the workspace is opened for a host that cannot resolve, which still
    /// creates it and still exercises detach and reattach.
    #[test]
    fn a_session_outlives_the_client_that_made_it() {
        let name = format!("test-detach-{}", std::process::id());
        let socket = socket_path(&name);
        let mut server = Server::bind(&name, Config::default()).expect("bind");
        let handle = thread::spawn(move || {
            let _ = server.run();
        });

        // --- first client: open a workspace, then leave ---------------------
        {
            let mut client = Session1::connect(&socket);
            client.send(Request::Hello {
                client: "test".into(),
                protocol: PROTOCOL_VERSION,
            });
            client.send(Request::OpenWorkspace {
                host_alias: "sshw-nonexistent-host.invalid".into(),
            });
            assert!(
                client.wait_for_workspace(),
                "the server never reported the workspace"
            );
        } // dropped: this is the detach

        // --- second client: the session is still there ----------------------
        let mut client = Session1::connect(&socket);
        client.send(Request::Hello {
            client: "test".into(),
            protocol: PROTOCOL_VERSION,
        });
        assert!(
            client.wait_for_workspace(),
            "reattaching found no workspace — the session did not survive"
        );

        client.send(Request::Shutdown);
        let _ = handle.join();
        assert!(!socket.exists(), "the socket should be cleaned up on exit");
    }

    /// A minimal protocol client, so the test exercises the wire rather than
    /// the `Client` type's convenience layer.
    struct Session1 {
        stream: UnixStream,
        reader: BufReader<UnixStream>,
        next: u64,
    }

    impl Session1 {
        fn connect(path: &Path) -> Self {
            for _ in 0..100 {
                if let Ok(stream) = UnixStream::connect(path) {
                    stream
                        .set_read_timeout(Some(Duration::from_millis(250)))
                        .unwrap();
                    let reader = BufReader::new(stream.try_clone().unwrap());
                    return Session1 {
                        stream,
                        reader,
                        next: 1,
                    };
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!("server never accepted a connection on {}", path.display());
        }

        fn send(&mut self, request: Request) {
            let frame = RequestFrame::new(self.next, request);
            self.next += 1;
            let line = to_line(&frame).unwrap();
            self.stream.write_all(line.as_bytes()).unwrap();
            self.stream.flush().unwrap();
        }

        /// Ask for a snapshot until one comes back with a workspace in it.
        fn wait_for_workspace(&mut self) -> bool {
            for _ in 0..80 {
                self.send(Request::Snapshot);
                let deadline = std::time::Instant::now() + Duration::from_millis(200);
                while std::time::Instant::now() < deadline {
                    let mut line = String::new();
                    if self.reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Ok(ServerMessage::Reply(reply)) =
                        sshw_proto::from_line::<ServerMessage>(&line)
                        && let Response::Snapshot { session } = reply.response
                        && !session.workspaces.is_empty()
                    {
                        return true;
                    }
                }
            }
            false
        }
    }
}
