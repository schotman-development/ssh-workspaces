//! `sshw` — a terminal workspace manager where every workspace is an SSH host.

mod app;
mod client;
mod config;
mod keys;
mod runtime;
mod server;
mod theme;
mod ui;

use std::io::{self, Write};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{ExecutableCommand, cursor};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::config::Config;

const DEFAULT_CONFIG: &str = include_str!("../default-config.toml");

#[derive(Parser, Debug)]
#[command(
    name = "sshw",
    version,
    about = "Terminal workspace manager for SSH hosts",
    long_about = None
)]
struct Cli {
    /// Open this host on startup (an alias from ~/.ssh/config).
    host: Option<String>,

    /// Print the annotated default configuration and exit.
    #[arg(long)]
    default_config: bool,

    /// Use (or create) a named session, so several can run side by side.
    #[arg(long, short, default_value = "default", global = true)]
    session: String,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List the hosts sshw can open, as parsed from ~/.ssh/config.
    Hosts,
    /// Show what sshw would run for a host, without running it.
    ///
    /// Handy for confirming the editor gets an `ssh://` URL and not the
    /// scp-style form, which silently opens a local file.
    Explain {
        /// Host alias.
        host: String,
        /// Remote path to open in the editor.
        #[arg(default_value = "~")]
        path: String,
    },
    /// Check that a host is reachable and report what it can do.
    Probe {
        /// Host alias.
        host: String,
    },
    /// Run the background server. Normally started for you.
    Server {
        /// Open this host before any client attaches.
        #[arg(long)]
        open: Option<String>,
        /// Stop the running server for this session instead of starting one.
        #[arg(long)]
        stop: bool,
    },
    /// Manage background sessions.
    Sessions {
        /// Stop this session's server and everything it owns.
        #[arg(long)]
        kill: Option<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.default_config {
        print!("{DEFAULT_CONFIG}");
        return Ok(());
    }

    match cli.command {
        Some(Command::Hosts) => cmd_hosts(),
        Some(Command::Explain { host, path }) => cmd_explain(&host, &path),
        Some(Command::Probe { host }) => cmd_probe(&host),
        Some(Command::Server { open, stop }) => {
            if stop {
                server::stop(&cli.session)
            } else {
                cmd_server(&cli.session, open.as_deref())
            }
        }
        Some(Command::Sessions { kill }) => cmd_sessions(kill.as_deref()),
        None => attach(&cli.session, cli.host),
    }
}

fn cmd_hosts() -> Result<()> {
    let hosts = sshw_ssh::hosts();
    if hosts.is_empty() {
        println!("No Host blocks found in ~/.ssh/config.");
        println!("Add one, then run sshw:");
        println!();
        println!("    Host myserver");
        println!("        HostName 10.0.0.5");
        println!("        User me");
        return Ok(());
    }
    for host in hosts {
        println!("{:<24} {}", host.alias, host.summary());
    }
    Ok(())
}

fn cmd_probe(host: &str) -> Result<()> {
    let mut master = sshw_ssh::Master::new(host);
    master
        .connect()
        .with_context(|| format!("connecting to {host}"))?;
    let caps = sshw_ssh::probe(host)?;
    println!("host    {host}");
    println!("os      {}", caps.os);
    println!("home    {}", caps.home);
    println!("shell   {}", caps.shell);
    println!(
        "yazi    {}",
        caps.yazi
            .as_deref()
            .unwrap_or("(missing — browsing unavailable)")
    );
    println!(
        "ya      {}",
        caps.ya
            .as_deref()
            .unwrap_or("(missing — handoff unavailable)")
    );
    Ok(())
}

fn cmd_explain(host: &str, path: &str) -> Result<()> {
    let cfg = Config::load()?;

    // A `~` in the path can only be resolved by asking the host, and the probe
    // cache lives in this process, so a previous `sshw probe` run cannot help.
    // Connect when we need to; stay offline when the path is already absolute.
    let caps = if path.starts_with('~') {
        let mut master = sshw_ssh::Master::new(host);
        master
            .connect()
            .with_context(|| format!("connecting to {host} to expand {path:?}"))?;
        Some(sshw_ssh::probe(host)?)
    } else {
        None
    };
    let home = caps.as_ref().map(|c| c.home.clone());
    let yazi = caps
        .as_ref()
        .and_then(|c| c.yazi.clone())
        .unwrap_or_else(|| "yazi".to_string());

    println!("shell   {}", sshw_ssh::ssh_argv_tty(host, &[]).join(" "));
    println!(
        "browser {}",
        sshw_ssh::ssh_argv_tty(host, &[&yazi, "--client-id", "<id>"]).join(" ")
    );
    match sshw_proto::RemoteUrl::resolve(host, home.as_deref(), path) {
        Ok(url) => {
            let mut argv = vec![cfg.editor.command.clone()];
            argv.extend(cfg.editor.args.clone());
            argv.push(url.to_string());
            println!("editor  {}", argv.join(" "));
        }
        Err(err) => {
            println!("editor  refused: {err}");
        }
    }
    Ok(())
}

fn cmd_server(session: &str, open: Option<&str>) -> Result<()> {
    let cfg = Config::load()?;
    let mut server = server::Server::bind(session, cfg)?;
    if let Some(host) = open {
        server.preopen(host);
    }
    server.run()
}

fn cmd_sessions(kill: Option<&str>) -> Result<()> {
    if let Some(name) = kill {
        server::stop(name)?;
        println!("stopped {name}");
        return Ok(());
    }
    let sessions = server::list();
    if sessions.is_empty() {
        println!("No sessions running. `sshw` starts one.");
        return Ok(());
    }
    for name in sessions {
        println!("{name}");
    }
    Ok(())
}

/// Attach to `session`, starting its server first if nothing is listening.
///
/// This is what `sshw` with no arguments does, and it is the same path whether
/// the session is new or has been running for a week — which is the point.
fn attach(session: &str, open: Option<String>) -> Result<()> {
    let cfg = Config::load()?;

    if let Some(host) = open.as_deref()
        && !sshw_ssh::hosts().iter().any(|h| h.alias == host)
    {
        anyhow::bail!("no Host block named {host:?} in ~/.ssh/config (try `sshw hosts`)");
    }

    let socket = server::socket_path(session);
    let fresh = !server::is_running(&socket);
    if fresh {
        server::spawn_detached(session, open.as_deref())?;
    }

    let mut client = client::Client::connect(&socket, cfg)?;
    // An already-running server has never heard of this host.
    if !fresh && let Some(host) = open {
        client.act_open(&host);
    }

    let mut terminal = setup()?;
    let result = client_loop(&mut terminal, &mut client);
    restore(&mut terminal)?;

    if let Some(reason) = client.server_gone.clone() {
        println!("{reason}");
    } else {
        println!("detached — `sshw` reattaches, `sshw sessions --kill {session}` stops it");
    }
    result
}

type Term = Terminal<CrosstermBackend<io::Stdout>>;

fn setup() -> Result<Term> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    stdout.execute(EnterAlternateScreen)?;
    let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    Ok(terminal)
}

fn restore(terminal: &mut Term) -> Result<()> {
    disable_raw_mode()?;
    terminal.backend_mut().execute(LeaveAlternateScreen)?;
    terminal.backend_mut().execute(cursor::Show)?;
    io::stdout().flush()?;
    Ok(())
}

fn client_loop(terminal: &mut Term, client: &mut client::Client) -> Result<()> {
    // Nothing here is on a timer except the periodic redraw: pane output
    // arrives on the socket, and keystrokes arrive from the terminal, so an
    // idle sshw costs a poll per 16ms and nothing else.
    let mut last_draw = Instant::now();
    let mut dirty = true;

    loop {
        if client.poll() {
            dirty = true;
        }
        client.expire_toasts();

        if last_draw.elapsed() > Duration::from_millis(400) {
            dirty = true;
        }

        if dirty {
            terminal.draw(|f| ui::draw(f, client))?;
            // Geometry is known only after drawing, and the server needs it to
            // size the ptys — so this follows the draw rather than preceding it.
            client.sync();
            last_draw = Instant::now();
            dirty = false;
        }

        if event::poll(Duration::from_millis(16))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    client.on_key(key);
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                Event::Paste(text) => {
                    client.send_input(text.as_bytes());
                    dirty = true;
                }
                _ => {}
            }
        }

        if client.quit {
            return Ok(());
        }
    }
}
