//! `sshw` — a terminal workspace manager where every workspace is an SSH host.

mod app;
mod config;
mod keys;
mod runtime;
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

use crate::app::App;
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
        None => run_tui(cli.host),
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

fn run_tui(open: Option<String>) -> Result<()> {
    let cfg = Config::load()?;
    let mut app = App::new(cfg);

    if let Some(host) = open {
        if app.hosts.iter().any(|h| h.alias == host) {
            app.open_host(&host);
        } else {
            anyhow::bail!("no Host block named {host:?} in ~/.ssh/config (try `sshw hosts`)");
        }
    }

    let mut terminal = setup()?;
    let result = event_loop(&mut terminal, &mut app);
    restore(&mut terminal)?;
    app.runtime.shutdown();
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

fn event_loop(terminal: &mut Term, app: &mut App) -> Result<()> {
    // Panes are asynchronous: a remote shell paints whenever the network says
    // so, not when a key is pressed. So the loop polls on a short timeout and
    // redraws only when the total output generation moved, which keeps an idle
    // sshw at essentially zero CPU while staying responsive under load.
    let mut last_generation = u64::MAX;
    let mut last_draw = Instant::now();
    let mut dirty = true;

    loop {
        app.tick()?;
        app.start_pending_panes();

        let generation = app.runtime.generation();
        if generation != last_generation {
            last_generation = generation;
            dirty = true;
        }
        // A periodic redraw keeps time-dependent chrome honest: toasts expire,
        // and a host stuck in Connecting must not look frozen.
        if last_draw.elapsed() > Duration::from_millis(400) {
            dirty = true;
        }

        if dirty {
            terminal.draw(|f| ui::draw(f, app))?;
            app.sync_sizes();
            last_draw = Instant::now();
            dirty = false;
        }

        if event::poll(Duration::from_millis(16))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    app.on_key(key);
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                Event::Paste(text) => {
                    if let Some(id) = app.focused_pane() {
                        app.runtime.write_input(id, text.as_bytes());
                    }
                    dirty = true;
                }
                _ => {}
            }
        }

        if app.quit {
            return Ok(());
        }
    }
}
