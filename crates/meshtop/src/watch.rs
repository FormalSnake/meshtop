//! `meshtop watch`: the mesh as JSON lines for a program that supervises
//! meshtop as a child. One `snapshot` line with every host, then a `host`
//! line each time one changes. Hosts are sampled exactly as the TUI samples
//! them (one ssh session per host running `meshtop agent`), and the registry
//! probe shares the cache and cadence of `hosts status`. The contract is in
//! docs/watch.md.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Args;
use meshtop_core::config::Config;
use meshtop_core::hosts::{self, HostStatus, HostsFile, Reach};
use meshtop_core::model::{Listener, Snapshot};
use meshtop_core::registry::Registry;
use meshtop_core::source::{self, Update};
use meshtop_core::{config, jobs, paths, topo, who};
use serde::Serialize;
use serde_json::{Value, json};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Args)]
pub struct WatchArgs {
    /// Print the first snapshot line and exit.
    #[arg(long)]
    once: bool,
    /// Seconds between host lines that only carry new figures (cpu, load,
    /// memory, disks); any other change goes out with the next sample.
    #[arg(long, default_value_t = 5.0)]
    every: f64,
}

/// How often the registry is consulted, and how old an observation of a
/// host without a live agent may be; the same as `hosts status`.
const REGISTRY_EVERY: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// A host with a live agent is not probed; its cached observation only
/// lends roles and holds, so an older one will do.
const LIVE_MAX_AGE: Duration = Duration::from_secs(600);
/// Desktop endpoints are checked again this often, and at once whenever a
/// host comes up, goes down or boots another OS.
const DESKTOP_EVERY: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The first snapshot waits for every host to answer or fail, at most this long.
const FIRST_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Endpoint {
    protocol: String,
    port: u16,
    /// direct or ssh-tunnel, as seen from the machine running watch.
    access: &'static str,
    /// Where that machine connects when `access` is direct.
    address: Option<String>,
    /// Where another machine on the network connects directly; null when
    /// only a tunnel through `ssh_alias` reaches the server.
    remote_address: Option<String>,
    /// The ssh destination that reaches the host now; tunnel to
    /// 127.0.0.1:<port> through it.
    ssh_alias: Option<String>,
    /// The account the ssh alias logs in as, which is the account to sign
    /// in to the desktop with.
    user: Option<String>,
}

enum Agent {
    Connecting,
    Up,
    Down(String),
}

struct Host {
    name: String,
    role: Option<String>,
    destination: Option<String>,
    local: bool,
    /// None for a host only the registry knows, which has no agent stream.
    agent: Option<Agent>,
    seen: Option<Instant>,
    snap: Option<Snapshot>,
    /// Kept from the agent's last slow sample while it stays up.
    logins: Option<Vec<who::Login>>,
    listeners: Option<Vec<Listener>>,
    jobs: Option<Vec<jobs::Brief>>,
    /// The agent's last word on whether it can stream its screen as video.
    stream: Option<bool>,
    /// How to run meshtop on the host, from the config.
    command: String,
    registry: Option<HostStatus>,
    desktop: Vec<Endpoint>,
    /// The inputs `desktop` was worked out from.
    desktop_for: Option<String>,
    sent: Option<(Value, Value, Instant)>,
}

enum Msg {
    Registry(Vec<HostStatus>),
    Desktop(Vec<(String, String, Vec<Endpoint>)>),
}

struct DesktopIn {
    name: String,
    key: String,
    local: bool,
    os: Option<String>,
    alias: Option<String>,
    listeners: Option<Vec<Listener>>,
}

pub fn run(args: WatchArgs, config_path: Option<PathBuf>) -> Result<i32> {
    let config = config::load(config_path)?;
    let interval = Duration::from_secs_f64(config.interval.max(0.2));
    let every = Duration::from_secs_f64(args.every.max(0.0));
    let local_name = sysinfo::System::host_name().unwrap_or_default();
    let registry: Option<HostsFile> = Registry::open(None).and_then(|r| hosts::load(&r)).ok();

    let resolved = crate::resolve_hosts(&config, &local_name);
    let mut list: Vec<Host> = resolved
        .iter()
        .map(|h| {
            let mut host =
                Host::new(h.cfg.name.clone(), h.cfg.role.clone(), Some(h.cfg.destination().to_string()), h.local, true);
            host.command = h.cfg.command.clone();
            host
        })
        .collect();
    for (name, def) in registry.iter().flat_map(|f| &f.hosts) {
        if !list.iter().any(|h| &h.name == name) {
            list.push(Host::new(name.clone(), None, Some(name.clone()), hosts::is_local(name, def), false));
        }
    }
    // Other machines reach this one by its registry alias for the OS it runs.
    for h in list.iter_mut().filter(|h| h.local) {
        let def = resolved
            .iter()
            .find(|r| r.cfg.name == h.name)
            .and_then(|r| r.def.as_ref())
            .or_else(|| registry.as_ref().and_then(|f| f.hosts.get(&h.name)));
        let mode = def.and_then(|d| d.modes.iter().find(|m| m.os == hosts::local_os()).map(|m| m.ssh.clone()));
        if mode.is_some() {
            h.destination = mode;
        }
    }

    let (src_tx, src_rx) = mpsc::channel();
    let children = source::Children::default();
    crate::spawn_sources(&resolved, &config, interval, &src_tx, &children);
    drop(src_tx);
    let (tx, rx) = mpsc::channel();

    let code =
        Watcher { hosts: list, registry, interval, every, tx, config, links_sent: None }.run(src_rx, rx, args.once);
    children.kill_all();
    code
}

impl Host {
    fn new(name: String, role: Option<String>, destination: Option<String>, local: bool, streamed: bool) -> Self {
        Self {
            name,
            role,
            destination,
            local,
            agent: streamed.then_some(Agent::Connecting),
            seen: None,
            snap: None,
            logins: None,
            listeners: None,
            jobs: None,
            stream: None,
            command: "meshtop".into(),
            registry: None,
            desktop: Vec::new(),
            desktop_for: None,
            sent: None,
        }
    }

    fn live(&self, interval: Duration) -> bool {
        matches!(self.agent, Some(Agent::Up)) && self.seen.is_some_and(|t| t.elapsed() < interval * 3)
    }

    fn registry_ready(&self) -> bool {
        self.registry.as_ref().is_some_and(|r| r.fresh && r.reach == Reach::Ready)
    }

    /// online, offline or connecting.
    fn state(&self, interval: Duration) -> &'static str {
        // A fresh registry answer settles a host whose agent is still dialing.
        let registry_known = self.registry.as_ref().is_some_and(|r| r.fresh && r.reach != Reach::Unknown);
        if self.live(interval) || self.registry_ready() {
            "online"
        } else if !registry_known && (self.agent.is_none() || matches!(self.agent, Some(Agent::Connecting))) {
            "connecting"
        } else {
            "offline"
        }
    }

    fn reason(&self, interval: Duration) -> Option<String> {
        if self.state(interval) != "offline" {
            return None;
        }
        // The registry's probe says more than a dropped ssh session, e.g.
        // that tailscale has the host offline.
        let registry = self.registry.as_ref().filter(|r| r.fresh).map(|r| r.detail.clone());
        registry.or_else(|| match &self.agent {
            Some(Agent::Down(r)) if !r.is_empty() => Some(r.clone()),
            Some(Agent::Up) => Some("no reading for three intervals".to_string()),
            _ => None,
        })
    }

    /// linux, macos or windows, running now.
    fn os(&self, interval: Duration) -> Option<String> {
        if self.local {
            return Some(hosts::local_os().into());
        }
        if let Some(os) = self.registry.as_ref().filter(|_| self.registry_ready()).and_then(|r| r.os.clone()) {
            return Some(os);
        }
        let snap = self.snap.as_ref().filter(|_| self.live(interval))?;
        let name = snap.os.to_ascii_lowercase();
        Some(
            if name.contains("macos") || name.contains("darwin") {
                "macos"
            } else if name.contains("windows") {
                "windows"
            } else {
                "linux"
            }
            .into(),
        )
    }

    /// The ssh destination that reaches the host as it runs now: the
    /// registry's mode for the running OS, else the configured one.
    fn alias(&self) -> Option<String> {
        if self.local {
            return None;
        }
        self.registry
            .as_ref()
            .filter(|_| self.registry_ready())
            .and_then(|r| r.via.clone())
            .filter(|v| v != "local")
            .or_else(|| self.destination.clone())
    }

    fn desktop_input(&self, interval: Duration) -> DesktopIn {
        let state = self.state(interval);
        let os = self.os(interval);
        // The local host has no `via`; its endpoints name the alias other
        // machines use.
        let alias = if self.local { self.destination.clone() } else { self.alias() };
        let listeners = self.listeners.clone().filter(|_| self.live(interval));
        let key = format!("{state}|{os:?}|{alias:?}|{listeners:?}");
        DesktopIn { name: self.name.clone(), key, local: self.local, os, alias, listeners }
    }

    fn view(&self, interval: Duration) -> Value {
        let live = self.live(interval);
        let snap = self.snap.as_ref().filter(|_| live);
        let reg = self.registry.as_ref();
        let agents = snap.map(|s| {
            let mut list: Vec<_> = s.agents.iter().collect();
            list.sort_by_key(|a| a.pid);
            list.into_iter()
                .map(|a| {
                    json!({
                        "kind": a.kind,
                        "state": a.status,
                        "cwd": a.cwd,
                        "pid": a.pid,
                        "user": a.user,
                        "started": a.started,
                        "cpu": round(a.cpu as f64, 1),
                        "mem": a.mem,
                    })
                })
                .collect::<Vec<_>>()
        });
        json!({
            "name": self.name,
            "role": self.role,
            "description": reg.map(|r| r.description.clone()).filter(|d| !d.is_empty()),
            "local": self.local,
            "state": self.state(interval),
            "reason": self.reason(interval),
            "os": self.os(interval),
            "osName": snap.map(|s| s.os.clone()),
            "hostname": snap.map(|s| s.hostname.clone()).or_else(|| reg.and_then(|r| r.hostname.clone())),
            "via": self.alias(),
            "agent": live,
            "seenAt": snap.map(|s| s.time),
            "uptime": snap.map(|s| s.uptime),
            "cpu": snap.map(|s| round(s.cpu as f64, 1)),
            "load": snap.map(|s| s.load.map(|l| round(l, 2))),
            "memory": snap.map(|s| json!({ "used": s.mem_used, "total": s.mem_total })),
            "swap": snap.map(|s| json!({ "used": s.swap_used, "total": s.swap_total })),
            "disks": snap.map(|s| s.disks.iter().map(|d| json!({ "mount": d.mount, "used": d.used, "total": d.total })).collect::<Vec<_>>()),
            "gpus": snap.map(|s| s.gpus.iter().map(|g| json!({ "name": g.name, "util": round(g.util as f64, 1), "memUsed": g.mem_used, "memTotal": g.mem_total })).collect::<Vec<_>>()),
            "net": snap.map(|s| json!({ "rx": s.rx, "tx": s.tx })),
            "logins": self.logins.as_ref().filter(|_| live),
            "agents": agents,
            "jobs": self.jobs.as_ref().filter(|_| live),
            "desktop": self.desktop,
            "stream": (live && self.stream == Some(true))
                .then(|| json!({ "command": format!("{} desktop stream", self.command) })),
            "registry": reg.map(|r| json!({
                "reach": r.reach,
                "fresh": r.fresh,
                "observedAt": r.observed,
                "roles": r.roles,
                "eligible": r.eligible,
                "restrictions": r.restrictions,
                "hold": r.hold.as_ref().map(|h| json!({ "reason": h.reason, "until": h.until, "user": h.user.as_ref().map(|u| u.name.clone()) })),
                "lastKnown": r.last_known.as_ref().map(|l| json!({ "os": l.os, "at": l.at })),
            })),
        })
    }
}

fn links_json<'a>(edges: &BTreeMap<(usize, usize), BTreeMap<String, usize>>, name: impl Fn(usize) -> &'a str) -> Value {
    edges
        .iter()
        .map(|(&(client, server), kinds)| json!({ "client": name(client), "server": name(server), "kinds": kinds }))
        .collect()
}

fn round(v: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (v * f).round() / f
}

/// The view without the figures that change on every sample, to tell a
/// change worth sending at once from one that can wait for `every`.
fn shape(view: &Value) -> Value {
    let mut v = view.clone();
    if let Some(o) = v.as_object_mut() {
        for k in ["seenAt", "uptime", "cpu", "load", "memory", "swap", "disks", "gpus", "net"] {
            o.remove(k);
        }
        if let Some(r) = o.get_mut("registry").and_then(Value::as_object_mut) {
            r.remove("observedAt");
        }
        if let Some(agents) = o.get_mut("agents").and_then(Value::as_array_mut) {
            // working and idle follow CPU across a threshold and flip often.
            for a in agents.iter_mut().filter_map(Value::as_object_mut) {
                for k in ["cpu", "mem", "state"] {
                    a.remove(k);
                }
            }
        }
    }
    v
}

struct Watcher {
    hosts: Vec<Host>,
    registry: Option<HostsFile>,
    interval: Duration,
    every: Duration,
    tx: Sender<Msg>,
    config: Config,
    links_sent: Option<(Value, Instant)>,
}

impl Watcher {
    fn run(mut self, src: Receiver<Update>, msgs: Receiver<Msg>, once: bool) -> Result<i32> {
        let cancel = hosts::cancel_on_signal();
        let start = Instant::now();
        let mut out = std::io::stdout().lock();
        let mut registry_at: Option<Instant> = None;
        let mut registry_busy = false;
        let mut registry_seen = self.registry.is_none();
        let mut desktop_at: Option<Instant> = None;
        let mut desktop_busy = false;
        let mut snapshot_sent = false;

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(0);
            }
            match src.recv_timeout(Duration::from_millis(200)) {
                Ok(u) => self.apply(u),
                Err(RecvTimeoutError::Timeout) => {}
                // No host is streamed, only the registry is watched.
                Err(RecvTimeoutError::Disconnected) => thread::sleep(Duration::from_millis(200)),
            }
            while let Ok(u) = src.try_recv() {
                self.apply(u);
            }
            while let Ok(m) = msgs.try_recv() {
                match m {
                    Msg::Registry(all) => {
                        registry_busy = false;
                        registry_seen = true;
                        for s in all {
                            if let Some(h) = self.hosts.iter_mut().find(|h| h.name == s.name) {
                                h.registry = Some(s);
                            }
                        }
                    }
                    Msg::Desktop(results) => {
                        desktop_busy = false;
                        for (name, key, eps) in results {
                            let interval = self.interval;
                            if let Some(h) = self.hosts.iter_mut().find(|h| h.name == name)
                                && h.desktop_input(interval).key == key
                            {
                                h.desktop = eps;
                                h.desktop_for = Some(key);
                            }
                        }
                    }
                }
            }

            if let Some(file) = &self.registry
                && !registry_busy
                && registry_at.is_none_or(|t| t.elapsed() >= REGISTRY_EVERY)
            {
                registry_busy = true;
                registry_at = Some(Instant::now());
                let live = self.hosts.iter().filter(|h| h.live(self.interval)).map(|h| h.name.clone()).collect();
                registry_round(file.clone(), live, self.tx.clone());
            }

            // A host that went down or changed OS loses its endpoints now,
            // not at the next check.
            let mut stale = false;
            for h in &mut self.hosts {
                let input = h.desktop_input(self.interval);
                if h.desktop_for.as_deref() == Some(input.key.as_str()) {
                    continue;
                }
                h.desktop.clear();
                if h.state(self.interval) == "online" {
                    stale = true;
                } else {
                    h.desktop_for = Some(input.key);
                }
            }
            if !desktop_busy && (stale || desktop_at.is_none_or(|t| t.elapsed() >= DESKTOP_EVERY)) {
                desktop_busy = true;
                desktop_at = Some(Instant::now());
                let inputs = self
                    .hosts
                    .iter()
                    .filter(|h| h.state(self.interval) == "online")
                    .map(|h| h.desktop_input(self.interval))
                    .collect();
                desktop_round(inputs, self.tx.clone());
            }

            let lines = if snapshot_sent {
                self.changes()
            } else {
                // The registry can call a host online before its agent's
                // first reading; wait for that reading unless it is offline.
                let settled = registry_seen
                    && self.hosts.iter().all(|h| match h.state(self.interval) {
                        "connecting" => false,
                        "offline" => true,
                        _ => {
                            !matches!(h.agent, Some(Agent::Connecting))
                                && h.desktop_for.as_deref() == Some(h.desktop_input(self.interval).key.as_str())
                        }
                    });
                if !settled && start.elapsed() < FIRST_WAIT {
                    continue;
                }
                snapshot_sent = true;
                vec![self.snapshot()]
            };
            // A signal to the whole process group reaches the ssh children
            // first; their dropped sessions are no news to send.
            if cancel.load(Ordering::Relaxed) {
                return Ok(0);
            }
            for line in lines {
                if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
                    // The reader went away.
                    return Ok(0);
                }
            }
            if once && snapshot_sent {
                return Ok(0);
            }
        }
    }

    fn apply(&mut self, u: Update) {
        match u {
            Update::Snapshot(i, snap) => {
                let h = &mut self.hosts[i];
                h.agent = Some(Agent::Up);
                h.seen = Some(Instant::now());
                if snap.logins.is_some() {
                    h.logins = snap.logins.clone();
                }
                if snap.desktop.is_some() {
                    h.listeners = snap.desktop.clone();
                }
                if snap.jobs.is_some() {
                    h.jobs = snap.jobs.clone();
                }
                if snap.stream.is_some() {
                    h.stream = snap.stream;
                }
                h.snap = Some(*snap);
            }
            Update::Down(i, reason) => {
                let h = &mut self.hosts[i];
                h.agent = Some(Agent::Down(reason));
                h.logins = None;
                h.listeners = None;
                h.jobs = None;
            }
            Update::Dialing(i, dest) => self.hosts[i].destination = Some(dest),
            // The registry probe that found the OS also reports it online.
            Update::NoAgent(i, os) => {
                let h = &mut self.hosts[i];
                h.agent = Some(Agent::Down(format!("running {os}, which has no meshtop agent")));
                h.logins = None;
                h.listeners = None;
                h.jobs = None;
            }
            Update::Usage(..) => {}
        }
    }

    fn snapshot(&mut self) -> Value {
        let now = Instant::now();
        let links = self.links();
        self.links_sent = Some((links.clone(), now));
        let views: Vec<Value> = self
            .hosts
            .iter_mut()
            .map(|h| {
                let v = h.view(self.interval);
                h.sent = Some((shape(&v), v.clone(), now));
                v
            })
            .collect();
        json!({
            "type": "snapshot",
            "schemaVersion": SCHEMA_VERSION,
            "meshtop": env!("CARGO_PKG_VERSION"),
            "at": paths::now_ms(),
            "intervalMs": self.interval.as_millis() as u64,
            "hosts": views,
            "links": links,
        })
    }

    /// Connections between hosts of the mesh, grouped by (client, server)
    /// the way the TUI's map draws them.
    fn links(&self) -> Value {
        let snaps: Vec<Option<&Snapshot>> =
            self.hosts.iter().map(|h| h.snap.as_ref().filter(|_| h.live(self.interval))).collect();
        let edges = topo::build(&snaps, &self.config).edges();
        links_json(&edges, |i| self.hosts[i].name.as_str())
    }

    fn changes(&mut self) -> Vec<Value> {
        let mut lines = Vec::new();
        for h in &mut self.hosts {
            let v = h.view(self.interval);
            let s = shape(&v);
            let send = match &h.sent {
                None => true,
                Some((shape, full, at)) => *shape != s || (*full != v && at.elapsed() >= self.every),
            };
            if send {
                lines.push(json!({
                    "type": "host",
                    "schemaVersion": SCHEMA_VERSION,
                    "at": paths::now_ms(),
                    "host": v.clone(),
                }));
                h.sent = Some((s, v, Instant::now()));
            }
        }
        let links = self.links();
        // Connection counts move as sessions open and close, so a change
        // waits for `every` like the figures do.
        if self.links_sent.as_ref().is_some_and(|(l, at)| *l != links && at.elapsed() >= self.every) {
            lines.push(json!({
                "type": "links",
                "schemaVersion": SCHEMA_VERSION,
                "at": paths::now_ms(),
                "links": links.clone(),
            }));
            self.links_sent = Some((links, Instant::now()));
        }
        lines
    }
}

/// Hosts without a live agent are probed as `hosts status` would; the rest
/// are read from the shared cache, since their agent already proves them up.
fn registry_round(file: HostsFile, live: Vec<String>, tx: Sender<Msg>) {
    thread::spawn(move || {
        let (cached, probed): (Vec<String>, Vec<String>) = file.hosts.keys().cloned().partition(|n| live.contains(n));
        let mut all = Vec::new();
        if !probed.is_empty() {
            all.extend(hosts::status_all(&file, &probed, REGISTRY_EVERY, PROBE_TIMEOUT, false));
        }
        if !cached.is_empty() {
            all.extend(hosts::status_all(&file, &cached, LIVE_MAX_AGE, PROBE_TIMEOUT, true));
        }
        let _ = tx.send(Msg::Registry(all));
    });
}

fn desktop_round(inputs: Vec<DesktopIn>, tx: Sender<Msg>) {
    thread::spawn(move || {
        let results = thread::scope(|s| {
            let hs: Vec<_> = inputs.iter().map(|i| s.spawn(|| (i.name.clone(), i.key.clone(), endpoints(i)))).collect();
            hs.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        let _ = tx.send(Msg::Desktop(results));
    });
}

/// `hostname` and `user` from `ssh -G`, which resolves the alias the way a
/// tunnel through it would.
fn ssh_target(alias: &str) -> (Option<String>, Option<String>) {
    let Ok(out) = Command::new("ssh").arg("-G").arg(alias).output() else { return (None, None) };
    let text = String::from_utf8_lossy(&out.stdout);
    let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(' ')).map(|v| v.trim().to_string());
    (field("hostname"), field("user"))
}

fn reachable(host: &str, port: u16) -> bool {
    (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .is_some_and(|addr| TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).is_ok())
}

/// What this machine can open on `i`. With the host's own listener list a
/// server bound to loopback is still offered through the tunnel; without one
/// (a Windows host, an agent that predates the list) only a port that
/// answers from here counts.
fn endpoints(i: &DesktopIn) -> Vec<Endpoint> {
    let candidates: Vec<(String, u16, Option<bool>)> = match &i.listeners {
        Some(ls) => ls.iter().map(|l| (l.protocol.clone(), l.port, Some(l.loopback_only))).collect(),
        None => match i.os.as_deref() {
            Some("windows") => vec![("rdp".into(), 3389, None)],
            Some("macos") => vec![("vnc".into(), 5900, None)],
            Some("linux") => vec![("vnc".into(), 5900, None), ("rdp".into(), 3389, None)],
            _ => vec![],
        },
    };
    if candidates.is_empty() {
        return Vec::new();
    }
    if i.local {
        let (hostname, _) = i.alias.as_deref().map(ssh_target).unwrap_or_default();
        return candidates
            .into_iter()
            // Only what the host's own listener list confirms.
            .filter(|c| c.2.is_some())
            .map(|(protocol, port, loopback_only)| Endpoint {
                protocol,
                port,
                access: "direct",
                address: Some("127.0.0.1".into()),
                remote_address: hostname.clone().filter(|_| !loopback_only.unwrap_or(true)),
                ssh_alias: i.alias.clone(),
                user: Some(meshtop_core::users::current().name),
            })
            .collect();
    }
    let Some(alias) = &i.alias else { return Vec::new() };
    let (hostname, user) = ssh_target(alias);
    candidates
        .into_iter()
        .filter_map(|(protocol, port, loopback_only)| {
            let direct = loopback_only != Some(true) && hostname.as_deref().is_some_and(|h| reachable(h, port));
            if !direct && loopback_only.is_none() {
                return None;
            }
            Some(Endpoint {
                protocol,
                port,
                access: if direct { "direct" } else { "ssh-tunnel" },
                address: if direct { hostname.clone() } else { None },
                remote_address: if direct { hostname.clone() } else { None },
                ssh_alias: Some(alias.clone()),
                user: user.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figures_and_agent_state_are_not_a_shape_change() {
        let a = json!({ "name": "g815", "cpu": 3.0, "load": [1.0, 1.0, 1.0], "agents": [{ "kind": "claude", "state": "idle", "cpu": 0.1, "mem": 1 }] });
        let b = json!({ "name": "g815", "cpu": 9.0, "load": [2.0, 1.0, 1.0], "agents": [{ "kind": "claude", "state": "idle", "cpu": 4.0, "mem": 2 }] });
        let c = json!({ "name": "g815", "cpu": 9.0, "load": [2.0, 1.0, 1.0], "agents": [{ "kind": "claude", "state": "working", "cpu": 4.0, "mem": 2 }] });
        let d = json!({ "name": "g815", "agents": [] });
        assert_eq!(shape(&a), shape(&b));
        assert_eq!(shape(&b), shape(&c));
        assert_ne!(shape(&c), shape(&d));
    }

    #[test]
    fn gpu_and_network_figures_are_not_a_shape_change() {
        let a = json!({ "name": "g815", "gpus": [{ "name": "RTX 4070", "util": 3.0, "memUsed": 1, "memTotal": 8 }], "net": { "rx": 10, "tx": 20 } });
        let b = json!({ "name": "g815", "gpus": [{ "name": "RTX 4070", "util": 97.0, "memUsed": 6, "memTotal": 8 }], "net": { "rx": 9000, "tx": 3 } });
        assert_eq!(shape(&a), shape(&b));
    }

    #[test]
    fn a_links_line_goes_out_only_when_the_edges_change() {
        use meshtop_core::model::Conn;
        let (mac, g815) = ("100.75.60.102", "100.114.32.78");
        let ssh = |local: (&str, u16), remote: (&str, u16)| Conn {
            local: local.0.parse().unwrap(),
            local_port: local.1,
            remote: remote.0.parse().unwrap(),
            remote_port: remote.1,
            process: Some("ssh".into()),
            uid: Some(1000),
        };
        let up = |name: &str, addr: &str, conns: Vec<Conn>| {
            let mut h = Host::new(name.into(), None, Some(name.into()), false, true);
            h.agent = Some(Agent::Up);
            h.seen = Some(Instant::now());
            h.snap = Some(Snapshot { addrs: vec![addr.parse().unwrap()], conns, ..Default::default() });
            h
        };
        let (tx, _rx) = mpsc::channel();
        let mut w = Watcher {
            hosts: vec![up("g815", g815, vec![ssh((g815, 46052), (mac, 22))]), up("mbp14", mac, vec![])],
            registry: None,
            interval: Duration::from_secs(1),
            every: Duration::ZERO,
            tx,
            config: Config::default(),
            links_sent: None,
        };
        let snapshot = w.snapshot();
        assert_eq!(snapshot["links"], json!([{ "client": "g815", "server": "mbp14", "kinds": { "ssh": 1 } }]));
        assert!(w.changes().is_empty());

        w.hosts[0].snap.as_mut().unwrap().conns.clear();
        let lines = w.changes();
        assert_eq!(lines.len(), 1);
        assert_eq!((lines[0]["type"].as_str(), &lines[0]["links"]), (Some("links"), &json!([])));
        assert!(w.changes().is_empty());
    }

    #[test]
    fn a_loopback_server_is_offered_only_through_the_tunnel() {
        let i = DesktopIn {
            name: "box".into(),
            key: String::new(),
            local: false,
            os: Some("linux".into()),
            // An alias ssh -G cannot resolve to anything that answers.
            alias: Some("meshtop-test.invalid".into()),
            listeners: Some(vec![Listener { protocol: "vnc".into(), port: 5901, loopback_only: true }]),
        };
        let eps = endpoints(&i);
        assert_eq!(eps.len(), 1);
        assert_eq!(
            (eps[0].access, eps[0].ssh_alias.as_deref(), eps[0].address.as_deref()),
            ("ssh-tunnel", Some("meshtop-test.invalid"), None)
        );
    }

    #[test]
    fn without_a_listener_list_an_unanswered_port_is_no_endpoint() {
        let i = DesktopIn {
            name: "pc".into(),
            key: String::new(),
            local: false,
            os: Some("windows".into()),
            alias: Some("meshtop-test.invalid".into()),
            listeners: None,
        };
        assert!(endpoints(&i).is_empty());
    }
}
