mod app;
mod deliver;
mod desktop;
mod live;
mod manage;
mod reap;
mod serve;
mod ui;
mod watch;

use meshtop_core::registry::Registry;
use meshtop_core::{collect, config, hosts, model, source, topo, usage};

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use ratatui::crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind};
use ratatui::crossterm::execute;

use app::{App, HostState};
use collect::Collector;

#[derive(Parser)]
#[command(version, about = "Live resource usage and connections across your machines")]
struct Cli {
    /// Config file, default $XDG_CONFIG_HOME/meshtop/config.toml.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print a JSON snapshot of this machine on every interval. The TUI runs
    /// this over ssh on each remote host.
    Agent {
        /// Seconds between snapshots.
        #[arg(short, long, default_value_t = 1.0)]
        interval: f64,
    },
    /// Print one snapshot of this machine as pretty JSON.
    Snapshot,
    /// Print the config path and the hosts it resolves to. With a
    /// subcommand, manage host roles and holds from the registry.
    Hosts {
        #[command(subcommand)]
        cmd: Option<manage::HostsCmd>,
    },
    /// The shared skill registry and its install targets.
    #[command(subcommand)]
    Skills(manage::SkillsCmd),
    /// Selective, scoped agent memory.
    #[command(subcommand)]
    Memory(manage::MemoryCmd),
    /// Detached, recoverable long jobs (builds, tests, applies).
    #[command(subcommand)]
    Job(manage::JobCmd),
    /// Status, logs and allowed restarts of this host's services.
    #[command(subcommand)]
    Services(manage::ServicesCmd),
    /// Build now, install when the target is back: a delivery that waits
    /// out a host that is off or booted into another OS.
    #[command(subcommand)]
    Deliver(deliver::DeliverCmd),
    /// Linked worktrees: who owns them, what work they hold, and safe cleanup.
    #[command(subcommand)]
    Worktrees(manage::WorktreesCmd),
    /// The web UI over the same state the CLI uses.
    Serve(serve::ServeArgs),
    /// Each account on this host: GUI session, agents, T3 server, jobs,
    /// worktrees and what its processes use.
    Who {
        #[arg(long)]
        json: bool,
    },
    /// Find what agent sessions left behind (orphaned processes, worktrees,
    /// expired leases, stray apps and simulators, lost jobs). Dry run unless
    /// `--apply`.
    Reap(reap::ReapArgs),
    /// Leases on windows, tabs, simulators and processes an agent opened.
    #[command(subcommand)]
    Lease(reap::LeaseCmd),
    /// Every host, its agents, jobs and remote desktops as JSON lines on
    /// stdout: a snapshot, then a line per change. For programs that run
    /// meshtop as a child; see docs/watch.md.
    Watch(watch::WatchArgs),
    /// This machine's screen as low latency video, for a viewer on the other
    /// end of stdin and stdout; see docs/desktop-stream.md.
    #[command(subcommand)]
    Desktop(desktop::DesktopCmd),
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let code = match cli.command {
        Some(Cmd::Hosts { cmd: Some(c) }) => manage::hosts_cmd(c)?,
        Some(Cmd::Skills(c)) => manage::skills_cmd(c)?,
        Some(Cmd::Memory(c)) => manage::memory_cmd(c)?,
        Some(Cmd::Job(c)) => manage::job_cmd(c)?,
        Some(Cmd::Services(c)) => manage::services_cmd(c)?,
        Some(Cmd::Worktrees(c)) => manage::worktrees_cmd(c)?,
        Some(Cmd::Deliver(c)) => deliver::deliver_cmd(c)?,
        Some(Cmd::Serve(a)) => serve::run(a)?,
        Some(Cmd::Who { json }) => manage::who_cmd(json)?,
        Some(Cmd::Reap(a)) => reap::reap_cmd(a)?,
        Some(Cmd::Lease(c)) => reap::lease_cmd(c)?,
        Some(Cmd::Watch(a)) => watch::run(a, cli.config)?,
        Some(Cmd::Desktop(c)) => desktop::run(c)?,
        other => {
            monitor(cli.config, other)?;
            0
        }
    };
    std::process::exit(code);
}

fn monitor(config: Option<std::path::PathBuf>, cmd: Option<Cmd>) -> Result<()> {
    let config = config::load(config)?;
    match cmd {
        Some(Cmd::Agent { interval }) => agent(config, interval),
        Some(Cmd::Snapshot) => {
            let mut c = Collector::new(config.activity);
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(500)));
            println!("{}", serde_json::to_string_pretty(&c.sample())?);
            Ok(())
        }
        Some(Cmd::Hosts { .. }) => {
            let local = sysinfo::System::host_name().unwrap_or_default();
            println!("{}", config::path().display());
            for h in resolve_hosts(&config, &local) {
                let aliases = match &h.def {
                    Some(d) if d.modes.len() > 1 => {
                        d.modes.iter().map(|m| format!("{} in {}", m.ssh, m.os)).collect::<Vec<_>>().join(", ")
                    }
                    _ => h.cfg.destination().to_string(),
                };
                let how = if h.local { "local".to_string() } else { format!("ssh {aliases} {}", h.cfg.command) };
                println!("{:<16} {how}", h.cfg.name);
            }
            Ok(())
        }
        _ => tui(config),
    }
}

fn agent(config: config::Config, interval: f64) -> Result<()> {
    let interval = Duration::from_secs_f64(interval.max(0.2));
    let mut collector = Collector::new(config.activity);
    let mut out = std::io::stdout().lock();
    let mut wait = sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;
    loop {
        std::thread::sleep(wait);
        wait = interval;
        let line = serde_json::to_string(&collector.sample())?;
        // A closed pipe means the TUI went away; exit quietly.
        if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
            return Ok(());
        }
    }
}

/// The configured hosts, or just this machine when none are configured,
/// each with its registry entry when it has one.
fn resolve_hosts(config: &config::Config, local: &str) -> Vec<HostState> {
    if config.hosts.is_empty() {
        let name = local.split('.').next().unwrap_or(local).to_string();
        let host =
            config::Host { name, ssh: None, command: "meshtop".into(), role: None, hostname: None, modes: Vec::new() };
        return vec![HostState::new(host, None, true)];
    }
    let registry = Registry::open(None).and_then(|r| hosts::load(&r)).ok();
    config
        .hosts
        .iter()
        .map(|h| {
            let def = registry.as_ref().and_then(|f| f.hosts.get(&h.name)).cloned().or_else(|| h.def());
            // The registry knows the hostname of every OS the host boots.
            let local = h.is_local(local) || def.as_ref().is_some_and(|d| hosts::is_local(&h.name, d));
            HostState::new(h.clone(), def, local)
        })
        .collect()
}

/// One sampler per host: in process for this machine, over ssh for the rest.
fn spawn_sources(
    hosts: &[HostState],
    config: &config::Config,
    interval: Duration,
    tx: &mpsc::Sender<source::Update>,
    children: &source::Children,
) {
    for (i, h) in hosts.iter().enumerate() {
        if h.local {
            source::spawn_local(i, config.activity.clone(), interval, tx.clone());
        } else {
            source::spawn_remote(i, h.cfg.clone(), h.def.clone(), interval, tx.clone(), children.clone());
        }
    }
}

fn tui(config: config::Config) -> Result<()> {
    let local = sysinfo::System::host_name().unwrap_or_default();
    let hosts = resolve_hosts(&config, &local);
    let interval = Duration::from_secs_f64(config.interval.max(0.2));

    let (tx, rx) = mpsc::channel();
    let children = source::Children::default();
    spawn_sources(&hosts, &config, interval, &tx, &children);
    let accounts = usage::accounts(&config.usage);
    usage::spawn(accounts.clone(), tx.clone());
    drop(tx);

    let mut app = App::new(config, hosts, accounts);
    let mut terminal = ratatui::init();
    execute!(std::io::stdout(), EnableMouseCapture)?;
    let result = (|| -> Result<()> {
        let mut last = Instant::now();
        loop {
            while let Ok(update) = rx.try_recv() {
                app.apply(update);
            }
            let now = Instant::now();
            app.tick((now - last).as_secs_f64());
            last = now;
            terminal.draw(|f| ui::draw(f, &app))?;
            if event::poll(Duration::from_millis(33))? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press && app.key(key) => return Ok(()),
                    Event::Mouse(m) => app.mouse(m),
                    _ => {}
                }
            }
        }
    })();
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    children.kill_all();
    result
}
