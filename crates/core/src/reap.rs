//! The reaper: finds what agent sessions left behind on a shared machine and,
//! only when asked to, closes it. Classification is pure (a `World` in, a
//! list of `Finding`s out) so every rule is tested on fixtures; gathering the
//! world and acting on findings are the only parts that touch the system.
//!
//! Nothing owned by a live agent session or by a person is ever a target:
//! - an orphan is acted on only when its own environment names the agent
//!   session that started it (`CLAUDE_PID`, `T3CODE_THREAD_ID`) and that
//!   session is over, its parent is dead (reparented to launchd or init) and
//!   its process group leader is dead. A command line or working directory
//!   that looks like an agent's (an MCP server, a headless browser, a scratch
//!   dir) is reported, never acted on;
//! - a declared launchd service, a group or session leader (a daemon), a
//!   process on a terminal with a live shell, and `meshtop job` processes are
//!   never orphans, and every descendant signalled with an orphan passes the
//!   same checks;
//! - a session counts as alive while its agent process runs or its T3 thread
//!   is live, and as unknown (report only) when neither can be read;
//! - worktrees go only through `worktrees::remove`, which re-checks and never
//!   forces, so a dirty worktree is reported and kept.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::collect::agents::AGENT_NAMES;
use crate::leases::{self, Kind, Lease};
use crate::procs::Row;
use crate::t3::Thread;
use crate::worktrees::{self, Owner, Verdict, Worktree};
use crate::{jobs, paths, users};

pub const SCHEMA: &str = "meshtop.reap/1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// A process an agent started that outlived its session.
    Orphan,
    Worktree,
    Lease,
    /// A window app or simulator nobody leased; heuristic, report only by default.
    Leftover,
    /// A lost job past its ttl.
    Job,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    None,
    /// TERM, then KILL after a timeout. Each pid with its `procs::ident`
    /// from discovery, so a pid reused since is left alone.
    Terminate {
        pids: Vec<(u32, u64)>,
    },
    /// Ask the app to quit; force quit only with `--force`.
    Quit {
        pid: u32,
        ident: u64,
    },
    CloseWindow {
        pid: u32,
        ident: u64,
        title: String,
    },
    CloseTab {
        app: String,
        tab: String,
    },
    ShutdownSim {
        udid: String,
    },
    RemoveWorktree {
        repo: PathBuf,
        path: PathBuf,
    },
    PruneWorktree {
        repo: PathBuf,
        path: PathBuf,
    },
    ForgetJob {
        id: String,
    },
    /// Drop a lease whose target is already gone.
    ReleaseLease,
}

impl Action {
    pub fn verb(&self) -> &'static str {
        match self {
            Action::None => "report",
            Action::Terminate { .. } => "terminate",
            Action::Quit { .. } => "quit",
            Action::CloseWindow { .. } | Action::CloseTab { .. } => "close",
            Action::ShutdownSim { .. } => "shutdown",
            Action::RemoveWorktree { .. } => "remove",
            Action::PruneWorktree { .. } => "prune",
            Action::ForgetJob { .. } => "forget",
            Action::ReleaseLease => "release",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Finding {
    pub class: Class,
    /// `pid 123`, a path, a lease id, `sim <udid>`, a job id.
    pub target: String,
    /// The command line, app or path, shortened.
    pub what: String,
    pub user: String,
    /// The session it belonged to and its state.
    pub owner: String,
    pub reason: String,
    pub action: Action,
    /// Heuristic: acted on only with `--include-unleased`.
    #[serde(default)]
    pub unleased: bool,
    /// The lease this finding came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<String>,
    /// What happened, after `--apply`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub grace_ms: u64,
    pub min_idle_ms: u64,
    pub job_ttl_ms: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options { grace_ms: 30 * 60_000, min_idle_ms: 24 * 3_600_000, job_ttl_ms: 7 * 86_400_000 }
    }
}

/// Everything the classifier looks at, gathered once.
#[derive(Default)]
pub struct World {
    pub now_ms: u64,
    /// The account whose things are classified.
    pub uid: u32,
    pub user: String,
    pub self_pid: u32,
    pub procs: Vec<Row>,
    /// Environment of this account's candidate processes.
    pub env: HashMap<u32, BTreeMap<String, String>>,
    pub cwd: HashMap<u32, PathBuf>,
    /// pids of declared launchd or systemd jobs.
    pub services: HashSet<u32>,
    /// Supervisors and commands of running `meshtop job`s.
    pub job_pids: HashSet<u32>,
    /// T3 threads; `None` when T3 state could not be read.
    pub threads: Option<HashMap<String, Thread>>,
    /// `pid@start` to the Unix ms it was first seen orphaned.
    pub seen: HashMap<String, u64>,
    /// Dirs agents work in that people do not: scratch and agent worktrees.
    pub scratch: Vec<PathBuf>,
    /// Unix ms the machine booted; apps opened at login are a person's.
    pub boot_ms: u64,
}

/// Why a process is taken to be an agent's, if it is.
#[derive(Debug, Default)]
struct Evidence {
    agent_pid: Option<u32>,
    thread: Option<String>,
    signs: Vec<String>,
}

const SHELLS: &[&str] = &["zsh", "bash", "sh", "fish", "nu", "dash", "ksh", "tcsh", "-zsh", "-bash", "-sh", "login"];

fn temp_dir(p: &str) -> bool {
    ["/tmp/", "/private/tmp/", "/var/folders/", "/private/var/folders/"].iter().any(|t| p.starts_with(t))
}

/// The environment of `pid` when it was read. Every process has some, so an
/// empty one is a failed read (macOS returns that for one it cannot read),
/// and a failed read names no session either way: unknown.
fn env_of(w: &World, pid: u32) -> Option<&BTreeMap<String, String>> {
    w.env.get(&pid).filter(|e| !e.is_empty())
}

fn evidence(w: &World, r: &Row) -> Evidence {
    let mut ev = Evidence::default();
    if let Some(env) = env_of(w, r.pid) {
        if let Some(p) = env.get("CLAUDE_PID").and_then(|p| p.parse().ok()) {
            ev.agent_pid = Some(p);
            ev.signs.push(format!("started by claude pid {p}"));
        }
        if let Some(t) = env.get("T3CODE_THREAD_ID").filter(|t| !t.is_empty()) {
            ev.thread = Some(t.clone());
        }
        if ev.agent_pid.is_none() && env.contains_key("CLAUDECODE") {
            ev.signs.push("claude code environment".into());
        }
    }
    let args = r.args.as_str();
    let mcp = args.split(|c: char| c.is_whitespace() || c == '/' || c == '@').any(|w| w.contains("mcp"))
        && ["npm exec", "npx", "bunx", "uvx", "node", "bun", "python", "deno"].iter().any(|l| args.contains(l));
    if mcp {
        ev.signs.push("MCP stdio server".into());
    }
    let headless = (args.contains("--headless") || args.contains("--remote-debugging-"))
        && args.split_whitespace().any(|a| a.strip_prefix("--user-data-dir=").is_some_and(temp_dir));
    if headless || (args.contains("playwright") && args.contains("run-driver")) {
        ev.signs.push("headless browser or driver".into());
    }
    if let Some(cwd) = w.cwd.get(&r.pid)
        && w.scratch.iter().any(|s| cwd.starts_with(s))
    {
        ev.signs.push(format!("cwd in agent dir {}", cwd.display()));
    }
    ev
}

enum Session {
    Alive,
    Gone { since: Option<u64>, label: String },
    Unknown(String),
}

fn session(w: &World, r: &Row, ev: &Evidence) -> Session {
    if ev.agent_pid.is_none() && ev.thread.is_none() {
        let signs = if ev.signs.is_empty() { "no agent signs".into() } else { ev.signs.join(", ") };
        return Session::Unknown(format!("{signs}, but no agent session in its environment"));
    }
    let by_pid = |p: u32| w.procs.iter().find(|x| x.pid == p);
    let mut label = Vec::new();
    if let Some(p) = ev.agent_pid {
        // A reused pid starts after the process it supposedly started.
        if by_pid(p).is_some_and(|a| AGENT_NAMES.contains(&a.name.as_str()) && a.start <= r.start + 2) {
            return Session::Alive;
        }
        label.push(format!("claude pid {p} gone"));
    }
    let mut since = None;
    if let Some(t) = &ev.thread {
        match w.threads.as_ref().map(|m| m.get(t)) {
            None => return Session::Unknown(format!("T3 state unreadable for thread {t}")),
            Some(None) => return Session::Unknown(format!("thread {t} is not in this account's T3 state")),
            Some(Some(th)) if !th.over() => return Session::Alive,
            Some(Some(th)) => {
                since = Some(th.since);
                label.push(
                    format!("T3 thread \"{}\" {:?} {}", th.title, th.phase, ago(w.now_ms, th.since)).to_lowercase(),
                );
            }
        }
    }
    if label.is_empty() {
        label.push("no agent session left".into());
    }
    Session::Gone { since, label: label.join(", ") }
}

fn ago(now: u64, at: u64) -> String {
    let s = now.saturating_sub(at) / 1000;
    match s {
        0..120 => format!("{s}s ago"),
        120..7200 => format!("{}m ago", s / 60),
        7200..172_800 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { format!("{}...", s.chars().take(n).collect::<String>()) }
}

pub fn key(r: &Row) -> String {
    format!("{}@{}", r.pid, r.start)
}

/// Orphaned agent processes, one finding per orphan root with its
/// descendants. Returns the updated first-seen map too.
pub fn orphans(w: &World, o: &Options) -> (Vec<Finding>, HashMap<String, u64>) {
    let by_pid: HashMap<u32, &Row> = w.procs.iter().map(|r| (r.pid, r)).collect();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for r in &w.procs {
        children.entry(r.ppid).or_default().push(r.pid);
    }
    let mut mine = HashSet::new();
    let mut p = w.self_pid;
    while p > 1 && mine.insert(p) {
        p = by_pid.get(&p).map_or(0, |r| r.ppid);
    }
    let live_ttys: HashSet<&str> =
        w.procs.iter().filter(|r| SHELLS.contains(&r.name.as_str())).filter_map(|r| r.tty.as_deref()).collect();

    // Never signalled, as an orphan or as one's descendant. A group leader
    // is a daemon or a launchd job, not a leftover child.
    let protected = |r: &Row| {
        r.uid != w.uid
            || r.pid <= 1
            || r.zombie()
            || mine.contains(&r.pid)
            || r.pid == r.pgid
            || w.services.contains(&r.pid)
            || w.job_pids.contains(&r.pid)
            || r.tty.as_deref().is_some_and(|t| live_ttys.contains(t))
            || matches!(session(w, r, &evidence(w, r)), Session::Alive)
    };

    let mut out = Vec::new();
    let mut seen = HashMap::new();
    for r in &w.procs {
        let reparented = r.ppid == 1 || !by_pid.contains_key(&r.ppid);
        if !reparented || by_pid.contains_key(&r.pgid) || protected(r) {
            continue;
        }
        let ev = evidence(w, r);
        if ev.agent_pid.is_none() && ev.thread.is_none() && ev.signs.is_empty() {
            continue;
        }
        let first = *w.seen.get(&key(r)).unwrap_or(&w.now_ms);
        // A descendant goes with the orphan only on the same positive test:
        // its own environment names a finished session, or it names none
        // and started after its parent, so it inherited the orphan's. Any
        // other (unreadable environment or start, unknown session) is left
        // out with its subtree.
        let goes = |cr: &Row, parent_start: u64| {
            !protected(cr)
                && cr.ident.is_some()
                && env_of(w, cr.pid).is_some()
                && match evidence(w, cr) {
                    ev if ev.agent_pid.is_none() && ev.thread.is_none() => cr.start >= parent_start,
                    ev => matches!(session(w, cr, &ev), Session::Gone { .. }),
                }
        };
        let mut pids = Vec::from_iter(r.ident.map(|i| (r.pid, i)));
        let kids = |p: u32, start: u64| children.get(&p).into_iter().flatten().map(move |c| (*c, start));
        let mut stack: Vec<(u32, u64)> = kids(r.pid, r.start).collect();
        while let Some((c, parent_start)) = stack.pop() {
            if let Some(cr) = by_pid.get(&c).filter(|cr| goes(cr, parent_start)) {
                pids.push((cr.pid, cr.ident.unwrap_or_default()));
                stack.extend(kids(c, cr.start));
            }
        }
        let app = r.comm.contains(".app/Contents/MacOS/") || r.args.contains(".app/Contents/MacOS/");
        let mut f = Finding {
            class: if app { Class::Leftover } else { Class::Orphan },
            target: format!("pid {}", r.pid),
            what: short(&r.args, 100),
            user: w.user.clone(),
            owner: String::new(),
            reason: String::new(),
            action: Action::None,
            unleased: app,
            lease: None,
            result: None,
        };
        let extra = if pids.len() > 1 { format!(" with {} descendants", pids.len() - 1) } else { String::new() };
        match session(w, r, &ev) {
            Session::Alive => continue,
            Session::Unknown(why) => {
                f.owner = "unknown".into();
                f.reason = format!("reparented, group leader gone; {why}; kept");
            }
            Session::Gone { since, label } => {
                seen.insert(key(r), first);
                let since = since.unwrap_or(first).max(r.start * 1000);
                let gone_for = w.now_ms.saturating_sub(since);
                f.owner = label;
                let signs = ev.signs.join(", ");
                if gone_for < o.grace_ms && first == w.now_ms && since == first {
                    f.reason = format!("{signs}; first seen orphaned now, grace {}m", o.grace_ms / 60_000);
                } else if gone_for < o.grace_ms {
                    f.reason = format!("{signs}; orphaned {}, grace {}m", ago(w.now_ms, since), o.grace_ms / 60_000);
                } else if let Some(ident) = r.ident {
                    f.reason = format!("{signs}; orphaned since {}{extra}", ago(w.now_ms, since));
                    f.action = if app { Action::Quit { pid: r.pid, ident } } else { Action::Terminate { pids } };
                } else {
                    f.reason = format!("{signs}; orphaned since {}, start time unreadable, kept", ago(w.now_ms, since));
                }
            }
        }
        out.push(f);
    }
    (out, seen)
}

/// Lease findings, and leases whose `owner_gone_since` changed.
/// `present` says whether each lease's target still exists.
pub fn lease_findings(
    w: &World,
    ls: &[Lease],
    present: &HashMap<String, bool>,
    o: &Options,
) -> (Vec<Finding>, Vec<Lease>) {
    let mut out = Vec::new();
    let mut changed = Vec::new();
    for l in ls {
        let mut f = Finding {
            class: Class::Lease,
            target: l.id.clone(),
            what: format!("{} {}{}", l.kind, l.target, l.app.as_ref().map(|a| format!(" in {a}")).unwrap_or_default()),
            user: l.user.name.clone(),
            owner: l.owner.label.clone(),
            reason: String::new(),
            action: Action::None,
            unleased: false,
            lease: Some(l.id.clone()),
            result: None,
        };
        if present.get(&l.id) == Some(&false) {
            f.reason = "the leased thing is already gone".into();
            f.action = Action::ReleaseLease;
            out.push(f);
            continue;
        }
        let pid_alive = l
            .owner
            .pid
            .map(|p| w.procs.iter().any(|r| r.pid == p && l.owner.pid_start.is_none_or(|s| r.start.abs_diff(s) <= 2)));
        let thread = l.owner.thread.as_ref().map(|t| w.threads.as_ref().map(|m| m.get(t).cloned()));
        // The thread decides when there is one: T3 restarts its agent process.
        let (gone, since, why) = match (&thread, pid_alive) {
            (Some(Some(Some(th))), _) if th.over() => {
                (true, Some(th.since), format!("thread {:?}", th.phase).to_lowercase())
            }
            (Some(Some(Some(_))), _) => (false, None, String::new()),
            (Some(_), _) => (false, None, "owner thread unknown here".into()),
            (None, Some(false)) => (true, None, "owner process gone".into()),
            _ => (false, None, String::new()),
        };
        let mut l2 = l.clone();
        l2.owner_gone_since = if gone { Some(l.owner_gone_since.unwrap_or(w.now_ms)) } else { None };
        if l2.owner_gone_since != l.owner_gone_since {
            changed.push(l2.clone());
        }
        let gone_since = since.or(l2.owner_gone_since);
        let close = if l.expired(w.now_ms) {
            f.reason = format!("ttl passed {}", ago(w.now_ms, l.created + l.ttl_ms.unwrap_or(0)));
            true
        } else if let Some(s) = gone_since.filter(|_| gone) {
            let past = w.now_ms.saturating_sub(s) >= o.grace_ms;
            f.reason = format!("{why} {}{}", ago(w.now_ms, s), if past { "" } else { ", within grace" });
            past
        } else {
            f.reason = if why.is_empty() { "owner alive".into() } else { why };
            false
        };
        if !close {
            if gone || !f.reason.starts_with("owner alive") {
                out.push(f);
            }
            continue;
        }
        f.action = match (l.kind, l.pid(), l.window_title(), l.target_ident) {
            (Kind::Window | Kind::Process, _, _, None) => {
                f.reason.push_str("; no process identity recorded, release it by hand");
                Action::None
            }
            (Kind::Window, Some(pid), Some(title), Some(ident)) => {
                Action::CloseWindow { pid, ident, title: title.into() }
            }
            (Kind::Window, Some(pid), None, Some(ident)) => Action::Quit { pid, ident },
            (Kind::Process, Some(pid), _, Some(ident)) => Action::Terminate { pids: vec![(pid, ident)] },
            (Kind::Tab, ..) => {
                Action::CloseTab { app: l.app.clone().unwrap_or_else(|| "Helium".into()), tab: l.target.clone() }
            }
            (Kind::Sim, ..) if l.booted => Action::ShutdownSim { udid: l.target.clone() },
            (Kind::Sim, ..) => {
                f.reason.push_str("; not booted by the lease holder, left running");
                Action::None
            }
            _ => Action::None,
        };
        out.push(f);
    }
    (out, changed)
}

/// Worktree findings from an inventory scanned with the owners of finished
/// threads released (`release_finished`): removable and prunable ones get an
/// action; kept ones whose owner is gone are reported with why they stay.
pub fn worktree_findings(w: &World, list: &[Worktree], owners: &BTreeMap<PathBuf, Owner>) -> Vec<Finding> {
    let mut out = Vec::new();
    for wt in list.iter().filter(|x| !x.main) {
        let owner = match owners.get(&wt.path).or(wt.owner.as_ref()) {
            Some(Owner::T3 { thread, title, .. }) => {
                let th = w.threads.as_ref().and_then(|m| m.get(thread));
                match th {
                    Some(t) => format!("T3 thread \"{title}\" {:?}", t.phase).to_lowercase(),
                    None => format!("T3 thread \"{title}\""),
                }
            }
            Some(Owner::Meshtop(m)) => format!("{} ({})", m.owner, m.task.as_deref().unwrap_or(&m.reason)),
            None => "unowned".into(),
        };
        let owner_over = match owners.get(&wt.path) {
            Some(Owner::T3 { thread, archived, .. }) => {
                *archived || w.threads.as_ref().and_then(|m| m.get(thread)).is_some_and(|t| t.over())
            }
            _ => false,
        };
        let action = match wt.verdict {
            Verdict::Removable => Action::RemoveWorktree { repo: wt.repo.clone(), path: wt.path.clone() },
            Verdict::Prunable => Action::PruneWorktree { repo: wt.repo.clone(), path: wt.path.clone() },
            Verdict::Keep if owner_over => Action::None,
            Verdict::Keep => continue,
        };
        let reason = match wt.verdict {
            Verdict::Removable => "clean, integrated, idle, no live owner".to_string(),
            Verdict::Prunable => "directory gone, only git's bookkeeping left".to_string(),
            Verdict::Keep => format!("owner finished but kept: {}", wt.reasons.join("; ")),
        };
        out.push(Finding {
            class: Class::Worktree,
            target: wt.path.display().to_string(),
            what: wt.branch.clone().unwrap_or_else(|| "(detached)".into()),
            user: w.user.clone(),
            owner,
            reason,
            action,
            unleased: false,
            lease: None,
            result: None,
        });
    }
    out
}

/// T3 bindings whose thread finished more than `grace_ms` ago stop
/// counting as owners, so `worktrees::remove` can take a clean worktree.
pub fn release_finished(
    cx: &mut worktrees::Scan,
    threads: Option<&HashMap<String, Thread>>,
    now_ms: u64,
    grace_ms: u64,
) {
    let Some(threads) = threads else { return };
    cx.bindings.retain(|_, o| match o {
        Owner::T3 { thread, .. } => {
            !threads.get(thread).is_some_and(|t| t.over() && now_ms.saturating_sub(t.since) >= grace_ms)
        }
        Owner::Meshtop(_) => true,
    });
}

/// Booted simulators with no client, and window apps launched during a run
/// of a thread that is now over. Heuristic: report only unless the caller
/// passes `--include-unleased`.
pub fn leftovers(
    w: &World,
    o: &Options,
    sims: &[(String, String)],
    apps: &[(u32, String)],
    runs: &[(String, u64, Option<u64>)],
    leased: &HashSet<String>,
    reported: &HashSet<u32>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let finding = |target: String, what: String, owner: String, reason: String, action: Action| Finding {
        class: Class::Leftover,
        target,
        what,
        user: w.user.clone(),
        owner,
        reason,
        action,
        unleased: true,
        lease: None,
        result: None,
    };
    let simulator_app = w.procs.iter().any(|r| r.name == "Simulator" && r.uid == w.uid);
    for (udid, name) in sims {
        if leased.contains(udid) || simulator_app {
            continue;
        }
        let Some(boot) = w.procs.iter().find(|r| r.name == "launchd_sim" && r.args.contains(udid.as_str())) else {
            continue;
        };
        let mut tree = HashSet::from([boot.pid]);
        let mut grew = true;
        while grew {
            grew = false;
            for r in &w.procs {
                if tree.contains(&r.ppid) && tree.insert(r.pid) {
                    grew = true;
                }
            }
        }
        let client = w.procs.iter().any(|r| !tree.contains(&r.pid) && r.args.contains(udid.as_str()));
        let up = w.now_ms.saturating_sub(boot.start * 1000);
        if client || up < o.grace_ms {
            continue;
        }
        out.push(finding(
            format!("sim {udid}"),
            name.clone(),
            "unknown".into(),
            format!("booted {}, no Simulator.app and no process names it", ago(w.now_ms, boot.start * 1000)),
            Action::ShutdownSim { udid: udid.clone() },
        ));
    }
    for (pid, name) in apps {
        if reported.contains(pid) || leased.contains(&pid.to_string()) {
            continue;
        }
        let Some(r) = w.procs.iter().find(|r| r.pid == *pid && r.uid == w.uid) else { continue };
        let Some(ident) = r.ident else { continue };
        let at = r.start * 1000;
        // Login items and apps macOS opens itself are nobody's leftovers.
        if at < w.boot_ms + 10 * 60_000 || r.comm.starts_with("/System/") {
            continue;
        }
        // Only finished runs: one with no end says nothing about when it stopped.
        let inside =
            |(t, s, e): &&(String, u64, Option<u64>)| *s <= at && e.is_some_and(|e| at <= e + 60_000) && !t.is_empty();
        let Some((thread, ..)) = runs.iter().find(inside) else { continue };
        let Some(th) = w.threads.as_ref().and_then(|m| m.get(thread)) else { continue };
        // Any live run at launch time could be the opener as well.
        let live_too = runs
            .iter()
            .filter(inside)
            .any(|(t, ..)| w.threads.as_ref().and_then(|m| m.get(t)).is_none_or(|x| !x.over()));
        if !th.over() || live_too || w.now_ms.saturating_sub(th.since) < o.grace_ms {
            continue;
        }
        out.push(finding(
            format!("pid {pid}"),
            name.clone(),
            format!("T3 thread \"{}\" {:?} {}", th.title, th.phase, ago(w.now_ms, th.since)).to_lowercase(),
            format!("window app launched {} during a run of that thread", ago(w.now_ms, at)),
            Action::Quit { pid: *pid, ident },
        ));
    }
    out
}

/// This account's lost jobs older than the ttl.
pub fn lost_jobs(w: &World, all: &[jobs::Status], o: &Options) -> Vec<Finding> {
    all.iter()
        .filter(|s| s.state == jobs::State::Lost && s.record.user.as_ref().is_none_or(|u| u.uid == w.uid))
        .filter(|s| w.now_ms.saturating_sub(s.record.created) >= o.job_ttl_ms)
        .map(|s| Finding {
            class: Class::Job,
            target: s.id.clone(),
            what: short(&s.record.spec.cmd.join(" "), 100),
            user: w.user.clone(),
            owner: s.record.spec.owner.clone(),
            reason: format!("lost {}, its outcome will never be known", ago(w.now_ms, s.record.created)),
            action: Action::ForgetJob { id: s.id.clone() },
            unleased: false,
            lease: None,
            result: None,
        })
        .collect()
}

// ---- gathering -----------------------------------------------------------

fn seen_path() -> PathBuf {
    paths::state().join("reap/seen.json")
}

/// pids of this account's declared launchd jobs (or systemd user units).
fn services() -> HashSet<u32> {
    let mut out = HashSet::new();
    if cfg!(target_os = "macos") {
        if let Ok(o) = std::process::Command::new("launchctl").arg("list").output() {
            for line in String::from_utf8_lossy(&o.stdout).lines().skip(1) {
                out.extend(line.split_whitespace().next().and_then(|p| p.parse::<u32>().ok()));
            }
        }
    } else if let Ok(o) = std::process::Command::new("systemctl")
        .args(["--user", "list-units", "--type=service", "--state=running", "--no-legend", "--plain"])
        .output()
    {
        let units: Vec<String> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.split_whitespace().next().map(String::from))
            .collect();
        if let Ok(o) = std::process::Command::new("systemctl")
            .args(["--user", "show", "--property=MainPID", "--value"])
            .args(&units)
            .output()
        {
            out.extend(
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.trim().parse::<u32>().ok())
                    .filter(|p| *p > 0),
            );
        }
    }
    out
}

pub fn gather(procs: Vec<Row>) -> World {
    let uid = users::uid();
    let home = paths::home();
    let job_pids = jobs::list()
        .into_iter()
        .filter(|s| !s.finished())
        .flat_map(|s| [s.record.pid, s.record.supervisor_pid])
        .flatten()
        .collect();
    // Only reparented processes of this account can be orphans; read the
    // environment of those and of their descendants alone.
    let present: HashSet<u32> = procs.iter().map(|r| r.pid).collect();
    let mut candidates: HashSet<u32> = procs
        .iter()
        .filter(|r| r.uid == uid && (r.ppid == 1 || !present.contains(&r.ppid)) && r.pid != r.pgid)
        .map(|r| r.pid)
        .collect();
    let mut grew = true;
    while grew {
        grew = false;
        for r in &procs {
            if r.uid == uid && candidates.contains(&r.ppid) && r.ppid != 1 && candidates.insert(r.pid) {
                grew = true;
            }
        }
    }
    let candidates: Vec<u32> = candidates.into_iter().collect();
    let details = crate::procs::details(&candidates);
    let (env, cwd) = details.into_iter().fold((HashMap::new(), HashMap::new()), |(mut e, mut c), (pid, (env, dir))| {
        e.insert(pid, env);
        if let Some(d) = dir {
            c.insert(pid, d);
        }
        (e, c)
    });
    World {
        now_ms: paths::now_ms(),
        uid,
        user: users::current().name,
        self_pid: std::process::id(),
        procs,
        env,
        cwd,
        services: services(),
        job_pids,
        threads: crate::t3::threads(&home),
        seen: paths::read_json(&seen_path()).unwrap_or_default(),
        boot_ms: sysinfo::System::boot_time() * 1000,
        scratch: vec![
            home.join(".t3/scratch"),
            home.join(".t3/worktrees"),
            home.join(".claude/worktrees"),
            home.join(".codex/worktrees"),
            PathBuf::from(format!("/private/tmp/claude-{uid}")),
            PathBuf::from(format!("/tmp/claude-{uid}")),
        ],
    }
}

pub fn save_seen(seen: &HashMap<String, u64>) -> Result<()> {
    paths::write_json(&seen_path(), seen)
}

/// Whether each lease's target still exists.
pub fn lease_targets(ls: &[Lease], procs: &[Row]) -> HashMap<String, bool> {
    let sims: Option<HashSet<String>> =
        ls.iter().any(|l| l.kind == Kind::Sim).then(|| leases::booted_sims().into_iter().map(|(u, _)| u).collect());
    let mut tabs: HashMap<String, Option<HashSet<String>>> = HashMap::new();
    ls.iter()
        .map(|l| {
            // An unreadable identity is unknown, not gone: the lease stays.
            let alive = |pid: u32| {
                procs.iter().any(|r| r.pid == pid && l.target_ident.is_none_or(|i| r.ident.is_none_or(|ri| ri == i)))
            };
            let present = match l.kind {
                Kind::Window | Kind::Process => l.pid().is_some_and(alive),
                Kind::Sim => sims.as_ref().is_none_or(|s| s.contains(&l.target)),
                Kind::Tab => {
                    let app = l.app.clone().unwrap_or_else(|| "Helium".into());
                    let t = tabs.entry(app.clone()).or_insert_with(|| {
                        leases::tabs(&app).ok().map(|v| v.into_iter().flat_map(|(i, u)| [i, u]).collect())
                    });
                    // Unreadable (no Automation permission): assume present.
                    t.as_ref().is_none_or(|t| t.contains(&l.target))
                }
            };
            (l.id.clone(), present)
        })
        .collect()
}

// ---- acting --------------------------------------------------------------

/// Carries out one finding's action. Each pid carries the exact
/// `procs::ident` from discovery or lease creation, checked again right
/// before every signal. Worktrees are judged again on T3 state and working
/// directories read right now.
pub fn apply(f: &Finding, force: bool, o: &Options) -> Result<String> {
    let out = match &f.action {
        Action::None => return Ok("nothing to do".into()),
        Action::Terminate { pids } => leases::terminate(pids, Duration::from_secs(10))?,
        Action::Quit { pid, ident } => leases::quit_app(*pid, *ident, force)?,
        Action::CloseWindow { pid, ident, title } => {
            if crate::procs::ident(*pid)? == Some(*ident) {
                leases::close_window(*pid, title)?
            } else {
                "already gone".into()
            }
        }
        Action::CloseTab { app, tab } => leases::close_tab(app, tab)?,
        Action::ShutdownSim { udid } => leases::shutdown_sim(udid)?,
        Action::RemoveWorktree { repo, path } | Action::PruneWorktree { repo, path } => {
            let mut cx = worktrees::Scan::gather(o.min_idle_ms);
            release_finished(&mut cx, crate::t3::threads(&paths::home()).as_ref(), paths::now_ms(), o.grace_ms);
            let list = worktrees::inventory(std::slice::from_ref(repo), &cx);
            let Some(w) = list.iter().find(|w| &w.path == path) else { return Ok("already gone".into()) };
            worktrees::remove(w, &cx, false)?;
            "removed; branch kept".into()
        }
        Action::ForgetJob { id } => {
            let s = jobs::status(id)?;
            if s.state != jobs::State::Lost {
                bail!("job {id} is {:?} now", s.state);
            }
            std::fs::remove_dir_all(jobs::root().join(id))?;
            "forgotten".into()
        }
        Action::ReleaseLease => "released".into(),
    };
    if let Some(id) = &f.lease {
        leases::release(id)?;
    }
    Ok(out)
}

pub fn short_home(p: &Path) -> String {
    let home = paths::home();
    p.strip_prefix(&home).map(|r| format!("~/{}", r.display())).unwrap_or_else(|_| p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::t3::Phase;

    const NOW: u64 = 10_000_000_000;
    const UID: u32 = 501;

    fn row(pid: u32, ppid: u32, pgid: u32, name: &str, args: &str) -> Row {
        Row {
            pid,
            ppid,
            pgid,
            uid: UID,
            start: NOW / 1000 - 7200,
            ident: Some((NOW / 1000 - 7200) * 1_000_000 + u64::from(pid)),
            name: name.into(),
            comm: name.into(),
            args: args.into(),
            ..Default::default()
        }
    }

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn thread(id: &str, phase: Phase, since: u64) -> (String, Thread) {
        (id.into(), Thread { id: id.into(), title: id.into(), phase, since })
    }

    /// A machine with one live claude session, one dead one, and the usual
    /// things that must never be touched.
    fn world() -> World {
        let procs = vec![
            row(500, 1, 500, "t3", "t3 serve --port 3773"),
            // Live session: claude 600 with an MCP server and a dev server
            // its Bash tool left reparented.
            row(600, 500, 600, "claude", "claude --output-format stream-json"),
            row(601, 600, 600, "npm", "npm exec @upstash/context7-mcp"),
            row(602, 1, 590, "node", "node /usr/local/bin/yarn dev"),
            // Dead session (claude 700 gone): its dev server, MCP server and
            // a headless browser below the dev server.
            row(702, 1, 690, "node", "node /usr/local/bin/yarn dev"),
            row(703, 702, 690, "chrome-headless-shell", "chrome-headless-shell --headless --user-data-dir=/tmp/pw-1"),
            row(704, 1, 700, "npm", "npm exec icon-composer-mcp"),
            // Dead claude, thread still live (T3 starts a new claude per turn).
            row(710, 1, 709, "node", "vite dev"),
            // Dead claude, thread unknown to this T3.
            row(720, 1, 719, "node", "vite dev"),
            // Never orphans: a launchd service, a daemon that made itself a
            // group leader, a meshtop job, a process on a live terminal,
            // another account's leftover, a person's nohup without agent signs.
            row(800, 1, 799, "watchman", "watchman --foreground"),
            row(801, 1, 801, "tmux", "tmux new -d -s dev"),
            row(802, 1, 802, "meshtop", "meshtop job __supervise build"),
            row(803, 802, 803, "cargo", "cargo build"),
            Row { tty: Some("ttys001".into()), ..row(804, 1, 790, "node", "node server.js") },
            row(805, 1, 805, "zsh", "-zsh"),
            Row { uid: 502, ..row(806, 1, 780, "node", "node /usr/local/bin/yarn dev") },
            row(807, 1, 770, "python3", "python3 -m http.server"),
            // Dead claude, inside grace: its thread settled a minute ago.
            row(730, 1, 729, "node", "vite dev"),
            // Dead claude, no thread: grace counts from the first sighting.
            row(760, 1, 759, "node", "vite dev"),
            // Below the dead dev server, never signalled with it: a live
            // session's process, another account's, a daemon that made
            // itself a group leader (and its child).
            row(705, 702, 690, "node", "node watcher.js"),
            Row { uid: 502, ..row(706, 702, 690, "node", "node other.js") },
            row(707, 702, 707, "redis-server", "redis-server"),
            row(708, 707, 707, "redis-check", "redis-check"),
            // Also left out: a session this T3 does not know, a process
            // older than its parent (reparented into the tree), one whose
            // environment could not be read, and what runs below each.
            row(712, 702, 690, "node", "node unknown.js"),
            row(713, 712, 690, "node", "node below-unknown.js"),
            Row { start: NOW / 1000 - 9000, ..row(714, 702, 690, "node", "node older.js") },
            row(715, 702, 690, "node", "node unread.js"),
            row(716, 702, 690, "node", "node empty-env.js"),
            // A person's detached Playwright driver: agent-shaped command
            // line, no agent session in its environment.
            row(750, 1, 749, "node", "node /opt/playwright-core/cli.js run-driver"),
        ];
        let procs = procs
            .into_iter()
            .map(|r| if r.pid == 805 { Row { tty: Some("ttys001".into()), ..r } } else { r })
            .collect();
        World {
            now_ms: NOW,
            uid: UID,
            user: "ana".into(),
            self_pid: 99_999,
            procs,
            env: HashMap::from([
                (602, env(&[("CLAUDE_PID", "600"), ("T3CODE_THREAD_ID", "live")])),
                (702, env(&[("CLAUDE_PID", "700"), ("T3CODE_THREAD_ID", "done")])),
                (710, env(&[("CLAUDE_PID", "709"), ("T3CODE_THREAD_ID", "live")])),
                (720, env(&[("CLAUDE_PID", "719"), ("T3CODE_THREAD_ID", "elsewhere")])),
                (804, env(&[("CLAUDE_PID", "700")])),
                (806, env(&[("CLAUDE_PID", "700")])),
                (730, env(&[("CLAUDE_PID", "729"), ("T3CODE_THREAD_ID", "fresh")])),
                (760, env(&[("CLAUDE_PID", "759")])),
                (705, env(&[("CLAUDE_PID", "600")])),
                (703, env(&[("PATH", "/bin")])),
                (716, env(&[])),
                (712, env(&[("CLAUDE_PID", "719"), ("T3CODE_THREAD_ID", "elsewhere")])),
                (713, env(&[("PATH", "/bin")])),
                (714, env(&[("PATH", "/bin")])),
            ]),
            services: HashSet::from([800, 500]),
            job_pids: HashSet::from([802, 803]),
            threads: Some(HashMap::from([
                thread("live", Phase::Live, NOW - 60_000),
                thread("done", Phase::Settled, NOW - 86_400_000),
                thread("fresh", Phase::Settled, NOW - 60_000),
            ])),
            ..Default::default()
        }
    }

    fn by_target(f: &[Finding], pid: u32) -> Option<&Finding> {
        f.iter().find(|x| x.target == format!("pid {pid}"))
    }

    #[test]
    fn dead_session_past_grace_is_reaped_with_its_children() {
        let (f, _) = orphans(&world(), &Options::default());
        let dev = by_target(&f, 702).unwrap();
        let ident = |pid: u64| (NOW / 1000 - 7200) * 1_000_000 + pid;
        assert_eq!(dev.action, Action::Terminate { pids: vec![(702, ident(702)), (703, ident(703))] });
        assert!(dev.owner.contains("settled"), "{}", dev.owner);
        assert_eq!(dev.class, Class::Orphan);
    }

    #[test]
    fn live_sessions_and_protected_processes_are_never_findings() {
        let (f, _) = orphans(&world(), &Options::default());
        for pid in [
            500, 600, 601, 602, 705, 706, 707, 708, 710, 712, 713, 714, 715, 716, 800, 801, 802, 803, 804, 805, 806,
            807,
        ] {
            assert!(by_target(&f, pid).is_none(), "pid {pid} must not be a finding: {:?}", by_target(&f, pid));
        }
    }

    #[test]
    fn unknown_owner_is_reported_not_acted_on() {
        let (f, _) = orphans(&world(), &Options::default());
        let x = by_target(&f, 720).unwrap();
        assert_eq!(x.action, Action::None);
        assert!(x.reason.contains("not in this account's T3 state"));
    }

    #[test]
    fn command_line_alone_never_acts() {
        let mut w = world();
        w.seen = [704, 750].map(|p| (format!("{p}@{}", NOW / 1000 - 7200), NOW - 86_400_000)).into();
        let (f, _) = orphans(&w, &Options { grace_ms: 0, ..Default::default() });
        for pid in [704, 750] {
            let x = by_target(&f, pid).unwrap();
            assert_eq!(x.action, Action::None, "pid {pid}");
            assert!(x.reason.contains("no agent session in its environment"), "{}", x.reason);
        }
    }

    #[test]
    fn grace_counts_from_the_thread_or_first_sighting() {
        let w = world();
        let (f, seen) = orphans(&w, &Options::default());
        // Settled a minute ago: within the 30 minute grace.
        assert_eq!(by_target(&f, 730).unwrap().action, Action::None);
        // A dead claude with no thread: first seen now, so it waits.
        let x = by_target(&f, 760).unwrap();
        assert_eq!(x.action, Action::None);
        assert!(x.reason.contains("first seen orphaned now"));
        // Seen 31 minutes ago: past grace.
        let mut w = world();
        w.seen = seen.into_keys().map(|k| (k, NOW - 31 * 60_000)).collect();
        let (f, _) = orphans(&w, &Options::default());
        assert!(matches!(by_target(&f, 760).unwrap().action, Action::Terminate { .. }));
        // grace 0 acts at once.
        let (f, _) = orphans(&world(), &Options { grace_ms: 0, ..Default::default() });
        assert!(matches!(by_target(&f, 730).unwrap().action, Action::Terminate { .. }));
    }

    #[test]
    fn reused_agent_pid_is_not_taken_for_the_session() {
        let mut w = world();
        // pid 700 now belongs to a claude that started after the dev server.
        w.procs.push(Row { start: NOW / 1000, ..row(700, 500, 700, "claude", "claude") });
        let (f, _) = orphans(&w, &Options::default());
        assert!(matches!(by_target(&f, 702).unwrap().action, Action::Terminate { .. }));
        // An older claude with that pid is the live owner.
        let mut w = world();
        w.procs.push(Row { start: NOW / 1000 - 9000, ..row(700, 500, 700, "claude", "claude") });
        w.threads
            .as_mut()
            .unwrap()
            .insert("done".into(), Thread { id: "done".into(), title: "d".into(), phase: Phase::Live, since: 0 });
        let (f, _) = orphans(&w, &Options::default());
        assert!(by_target(&f, 702).is_none());
    }

    #[test]
    fn apps_are_report_only_leftovers() {
        let mut w = world();
        w.procs.push(row(740, 1, 739, "InputTabs", "fixtures/out/InputTabs.app/Contents/MacOS/InputTabs"));
        w.env.insert(740, env(&[("CLAUDE_PID", "44481")]));
        w.seen.insert(format!("740@{}", NOW / 1000 - 7200), NOW - 3_600_000);
        let (f, _) = orphans(&w, &Options::default());
        let app = by_target(&f, 740).unwrap();
        assert_eq!(app.class, Class::Leftover);
        assert!(app.unleased);
        assert!(matches!(app.action, Action::Quit { pid: 740, .. }));
    }

    fn lease(id: &str, kind: Kind, target: &str, owner: leases::Owner, ttl: Option<u64>) -> Lease {
        Lease {
            id: id.into(),
            kind,
            target: target.into(),
            app: None,
            target_ident: Some((NOW / 1000 - 7200) * 1_000_000 + 702),
            booted: false,
            owner,
            user: users::User { name: "ana".into(), uid: UID },
            created: NOW - 3_600_000,
            ttl_ms: ttl,
            owner_gone_since: None,
        }
    }

    #[test]
    fn a_lease_whose_target_identity_is_unreadable_is_kept() {
        let l = lease("p", Kind::Process, "702", leases::Owner::default(), None);
        let rows = |ident: Option<u64>| vec![Row { ident, ..row(702, 1, 690, "node", "node") }];
        let present = |procs: &[Row]| lease_targets(std::slice::from_ref(&l), procs)["p"];
        assert!(present(&rows(l.target_ident)));
        assert!(present(&rows(None)), "unreadable is unknown, not gone");
        assert!(!present(&rows(Some(1))), "a different process");
        assert!(!present(&[]), "pid absent");
    }

    #[test]
    fn leases_close_when_owner_is_gone_past_grace_or_ttl_passes() {
        let w = world();
        let by_thread = |t: &str| leases::Owner { thread: Some(t.into()), label: t.into(), ..Default::default() };
        let by_pid = |p: u32| leases::Owner {
            pid: Some(p),
            pid_start: Some(NOW / 1000 - 7200),
            label: p.to_string(),
            ..Default::default()
        };
        let ls = vec![
            lease("live", Kind::Window, "702", by_thread("live"), None),
            lease("settled", Kind::Window, "702:Untitled", by_thread("done"), None),
            lease("ttl", Kind::Process, "702", by_pid(600), Some(60_000)),
            lease("deadpid", Kind::Process, "702", by_pid(4242), None),
            lease("sim", Kind::Sim, "UDID", by_thread("done"), None),
            lease("gone", Kind::Tab, "17", by_thread("done"), None),
        ];
        let present = HashMap::from([("gone".to_string(), false)]);
        let (f, changed) = lease_findings(&w, &ls, &present, &Options::default());
        let get = |id: &str| f.iter().find(|x| x.target == id);
        assert!(get("live").is_none());
        assert!(matches!(get("settled").unwrap().action, Action::CloseWindow { pid: 702, .. }));
        assert!(matches!(get("ttl").unwrap().action, Action::Terminate { .. }));
        // A dead pid owner is first seen gone now: within grace.
        assert_eq!(get("deadpid").unwrap().action, Action::None);
        assert!(changed.iter().any(|l| l.id == "deadpid" && l.owner_gone_since == Some(NOW)));
        assert_eq!(get("sim").unwrap().action, Action::None, "not booted by the holder");
        assert_eq!(get("gone").unwrap().action, Action::ReleaseLease);
    }
}
