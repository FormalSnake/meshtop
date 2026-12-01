//! `meshtop reap` and `meshtop lease`: what agent sessions left behind on
//! this machine, and the leases agents take on what ancestry cannot explain.

use std::collections::HashSet;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use meshtop_core::leases::{self, Kind, Lease};
use meshtop_core::reap::{self, Action, Class, Finding, Options};
use meshtop_core::{jobs, paths, procs, t3, users, worktrees};

use crate::manage::{ago, print_json};

#[derive(Args)]
pub struct ReapArgs {
    /// Act on the findings. Without it nothing is touched.
    #[arg(long)]
    apply: bool,
    /// Force quit an app that does not quit when asked.
    #[arg(long)]
    force: bool,
    /// With --apply, also act on unleased leftovers (window apps,
    /// simulators), which are found by heuristics.
    #[arg(long)]
    include_unleased: bool,
    /// How long an owner has to be gone before its things are closed.
    #[arg(long, default_value = "30m")]
    grace: String,
    /// A worktree touched more recently than this stays.
    #[arg(long, default_value_t = 24)]
    min_idle_hours: u64,
    /// Lost jobs older than this are forgotten.
    #[arg(long, default_value = "7d")]
    job_ttl: String,
    /// Only these classes: orphans, worktrees, leases, leftovers, jobs.
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Only findings whose target or command contains this text, e.g. a
    /// pid, a lease id or a worktree path.
    #[arg(long = "match")]
    only_matching: Option<String>,
    /// Dirs to look for worktrees in, instead of ~/Developer and ~/.config.
    #[arg(long = "root")]
    roots: Vec<std::path::PathBuf>,
    /// As root, only this account; root reaps every person's account by default.
    #[arg(long)]
    user: Option<String>,
    #[arg(long)]
    json: bool,
}

const CLASSES: &[&str] = &["orphans", "worktrees", "leases", "leftovers", "jobs"];

fn class_name(c: Class) -> &'static str {
    match c {
        Class::Orphan => "orphans",
        Class::Worktree => "worktrees",
        Class::Lease => "leases",
        Class::Leftover => "leftovers",
        Class::Job => "jobs",
    }
}

fn acts(f: &Finding, include_unleased: bool) -> bool {
    f.action != Action::None && (!f.unleased || include_unleased)
}

pub fn reap_cmd(a: ReapArgs) -> Result<i32> {
    for c in &a.only {
        if !CLASSES.contains(&c.as_str()) {
            bail!("--only takes {}", CLASSES.join(", "));
        }
    }
    let (findings, failed) = if users::is_root() {
        as_root(&a)?
    } else {
        if a.user.as_ref().is_some_and(|u| *u != users::current().name) {
            bail!("only root reaps for another account");
        }
        here(&a)?
    };
    if a.json {
        print_json(
            &serde_json::json!({ "schema": reap::SCHEMA, "apply": a.apply, "at": paths::now_ms(), "findings": findings }),
        )?;
    } else {
        print(&findings, &a);
    }
    Ok(i32::from(failed > 0))
}

fn print(findings: &[Finding], a: &ReapArgs) {
    for f in findings {
        let verb = match &f.result {
            Some(r) => r.clone(),
            None if acts(f, a.include_unleased) && !a.apply => format!("would {}", f.action.verb()),
            None if f.action != Action::None => format!("report ({} needs --include-unleased)", f.action.verb()),
            None => "report".into(),
        };
        println!(
            "{verb}: {} {} {} | {}: {} | {}",
            class_name(f.class).trim_end_matches('s'),
            f.target,
            f.what,
            f.user,
            f.owner,
            f.reason
        );
    }
    let act = findings.iter().filter(|f| acts(f, a.include_unleased)).count();
    let mode = if a.apply { "applied" } else { "dry run, nothing touched; --apply acts" };
    println!("{} findings, {act} to act on, {} report only ({mode})", findings.len(), findings.len() - act);
}

/// Reaps this account.
fn here(a: &ReapArgs) -> Result<(Vec<Finding>, usize)> {
    let o = Options {
        grace_ms: leases::parse_duration(&a.grace)?,
        min_idle_ms: a.min_idle_hours * 3_600_000,
        job_ttl_ms: leases::parse_duration(&a.job_ttl)?,
    };
    let want = |c: &str| a.only.is_empty() || a.only.iter().any(|x| x == c);
    let w = reap::gather(procs::table());
    let mut findings = Vec::new();

    let (orphans, seen) = reap::orphans(&w, &o);
    reap::save_seen(&seen)?;
    let reported: HashSet<u32> =
        orphans.iter().filter_map(|f| f.target.strip_prefix("pid ").and_then(|p| p.parse().ok())).collect();
    findings.extend(orphans.into_iter().filter(|f| want(class_name(f.class))));

    let ls = leases::list();
    if want("leases") {
        let present = reap::lease_targets(&ls, &w.procs);
        let (f, changed) = reap::lease_findings(&w, &ls, &present, &o);
        for l in &changed {
            leases::save(l)?;
        }
        findings.extend(f);
    }

    let mut cx = None;
    if want("worktrees") {
        let mut scan = worktrees::Scan::gather(o.min_idle_ms);
        let owners = scan.bindings.clone();
        reap::release_finished(&mut scan, w.threads.as_ref(), w.now_ms, o.grace_ms);
        let roots = if a.roots.is_empty() { worktrees::default_roots() } else { a.roots.clone() };
        let list = worktrees::inventory(&roots, &scan);
        findings.extend(reap::worktree_findings(&w, &list, &owners));
        cx = Some(scan);
    }

    if want("leftovers") && cfg!(target_os = "macos") {
        let sims = leases::booted_sims();
        let apps = leases::gui_apps();
        let oldest =
            apps.iter().filter_map(|(p, _)| w.procs.iter().find(|r| r.pid == *p)).map(|r| r.start * 1000).min();
        let runs = oldest.map(|t| t3::runs_since(&paths::home(), t.saturating_sub(86_400_000))).unwrap_or_default();
        let leased: HashSet<String> =
            ls.iter().flat_map(|l| [l.target.clone(), l.pid().map(|p| p.to_string()).unwrap_or_default()]).collect();
        findings.extend(reap::leftovers(&w, &o, &sims, &apps, &runs, &leased, &reported));
    }

    if want("jobs") {
        findings.extend(reap::lost_jobs(&w, &jobs::list(), &o));
    }
    if let Some(m) = &a.only_matching {
        findings.retain(|f| f.target.contains(m.as_str()) || f.what.contains(m.as_str()));
    }

    let mut failed = 0;
    if a.apply {
        for f in findings.iter_mut().filter(|f| acts(f, a.include_unleased)) {
            f.result = Some(match reap::apply(f, a.force, cx.as_ref()) {
                Ok(r) => format!("{}: {r}", f.action.verb()),
                Err(e) => {
                    failed += 1;
                    format!("failed to {}: {e:#}", f.action.verb())
                }
            });
        }
    }
    Ok((findings, failed))
}

/// Root runs the reaper once per account, as that account, so each run
/// reads its own processes' environment, T3 state, leases and worktrees and
/// acts with that account's rights. On macOS `launchctl asuser` puts the run
/// in the account's GUI session, which closing a window or tab needs.
fn as_root(a: &ReapArgs) -> Result<(Vec<Finding>, usize)> {
    let accounts = match &a.user {
        Some(n) => vec![users::by_name(n).with_context(|| format!("no account {n}"))?],
        None => users::people(),
    };
    let exe = std::env::current_exe()?;
    let mut args = vec!["reap".to_string(), "--json".into(), "--grace".into(), a.grace.clone()];
    args.extend(["--min-idle-hours".into(), a.min_idle_hours.to_string(), "--job-ttl".into(), a.job_ttl.clone()]);
    for (on, flag) in [(a.apply, "--apply"), (a.force, "--force"), (a.include_unleased, "--include-unleased")] {
        if on {
            args.push(flag.into());
        }
    }
    if !a.only.is_empty() {
        args.extend(["--only".into(), a.only.join(",")]);
    }
    if let Some(m) = &a.only_matching {
        args.extend(["--match".into(), m.clone()]);
    }
    for r in &a.roots {
        args.extend(["--root".into(), r.display().to_string()]);
    }
    let (mut all, mut failed) = (Vec::new(), 0);
    for acct in accounts {
        let mut cmd = if cfg!(target_os = "macos") {
            let mut c = Command::new("launchctl");
            c.args(["asuser", &acct.user.uid.to_string(), "sudo", "-n", "-H", "-u", &acct.user.name, "--"]);
            c
        } else {
            let mut c = Command::new("sudo");
            c.args(["-n", "-H", "-u", &acct.user.name, "--"]);
            c
        };
        let out =
            cmd.arg(&exe).args(&args).stdin(Stdio::null()).output().context("running the reaper as the account")?;
        let v: serde_json::Value = match serde_json::from_slice(&out.stdout) {
            Ok(v) => v,
            Err(_) => {
                failed += 1;
                eprintln!("{}: reaper failed: {}", acct.user.name, String::from_utf8_lossy(&out.stderr).trim());
                continue;
            }
        };
        if !out.status.success() {
            failed += 1;
        }
        all.extend(serde_json::from_value::<Vec<Finding>>(v["findings"].clone()).unwrap_or_default());
    }
    Ok((all, failed))
}

// ---- leases ----------------------------------------------------------------

#[derive(Subcommand)]
pub enum LeaseCmd {
    /// Register something this agent opened, for `reap` to close later.
    Add {
        /// window, tab, sim or process.
        #[arg(long)]
        kind: String,
        /// A pid (window, process), `pid:window title`, a tab id or URL, a simulator udid.
        #[arg(long = "ref")]
        target: String,
        /// A T3 thread id or a pid. Default: the nearest agent process above
        /// this one, plus `$T3CODE_THREAD_ID`.
        #[arg(long)]
        owner: Option<String>,
        /// Close it after this long whatever the owner does, e.g. `2h`.
        #[arg(long)]
        ttl: Option<String>,
        /// The browser of a tab lease.
        #[arg(long)]
        app: Option<String>,
        /// The holder booted this simulator, so reap may shut it down.
        #[arg(long)]
        booted: bool,
        #[arg(long)]
        json: bool,
    },
    List {
        #[arg(long)]
        json: bool,
    },
    Release {
        id: String,
    },
    /// Run a command and lease what it opened: the new app of `open -a`, the
    /// new tab of `open -a Helium URL`, the simulator `simctl boot` booted,
    /// or with `--kind process` the command itself, started detached.
    Run {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        ttl: Option<String>,
        /// The browser for `--kind tab`.
        #[arg(long, default_value = "Helium")]
        app: String,
        /// Seconds to wait for the window, tab or simulator to appear.
        #[arg(long, default_value_t = 10)]
        wait: u64,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
}

fn describe(l: &Lease) -> String {
    let ttl = l.ttl_ms.map(|t| format!(", ttl {}", crate::manage::span(t))).unwrap_or_default();
    let app = l.app.as_ref().map(|a| format!(" in {a}")).unwrap_or_default();
    format!("{} {} {}{app} (owner {}{ttl}, {} ago)", l.id, l.kind, l.target, l.owner.label, ago(l.created))
}

pub fn lease_cmd(cmd: LeaseCmd) -> Result<i32> {
    match cmd {
        LeaseCmd::Add { kind, target, owner, ttl, app, booted, json } => {
            let ps = procs::table();
            let owner = match owner {
                Some(o) => leases::parse_owner(&o, &ps)?,
                None => leases::default_owner(&ps),
            };
            let ttl = ttl.map(|t| leases::parse_duration(&t)).transpose()?;
            let l = leases::add(kind.parse()?, target, app, owner, ttl, booted, &ps)?;
            if json {
                print_json(&l)?
            } else {
                println!("leased {}", describe(&l))
            }
            Ok(0)
        }
        LeaseCmd::List { json } => {
            let all = leases::list();
            if json {
                print_json(&all)?;
            } else {
                for l in &all {
                    println!("{}", describe(l));
                }
            }
            Ok(0)
        }
        LeaseCmd::Release { id } => {
            println!("{}", if leases::release(&id)? { format!("released {id}") } else { format!("no lease {id}") });
            Ok(0)
        }
        LeaseCmd::Run { kind, owner, ttl, app, wait, cmd } => run(kind.parse()?, owner, ttl, app, wait, cmd),
    }
}

fn run(
    kind: Kind,
    owner: Option<String>,
    ttl: Option<String>,
    app: String,
    wait: u64,
    cmd: Vec<String>,
) -> Result<i32> {
    let ps = procs::table();
    let owner = match owner {
        Some(o) => leases::parse_owner(&o, &ps)?,
        None => leases::default_owner(&ps),
    };
    let ttl = ttl.map(|t| leases::parse_duration(&t)).transpose()?;
    if owner.pid.is_none() && owner.thread.is_none() && ttl.is_none() {
        bail!("no agent process above this one; pass --owner <t3 thread id | pid> or --ttl");
    }
    if kind == Kind::Process {
        paths::create_dir_all(&leases::dir())?;
        let log = leases::dir().join(format!("{}.log", jobs::new_id(&cmd)));
        let out = std::fs::File::create(&log)?;
        let mut c = Command::new(&cmd[0]);
        c.args(&cmd[1..]).stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out);
        // Its own session: it outlives this call and the agent's shell.
        unsafe {
            c.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = c.spawn().with_context(|| format!("starting {}", cmd[0]))?;
        let pid = child.id();
        std::thread::sleep(Duration::from_millis(100));
        let l = leases::add(Kind::Process, pid.to_string(), None, owner, ttl, false, &procs::table())?;
        let named = leases::dir().join(format!("{}.log", l.id));
        std::fs::rename(&log, &named)?;
        println!("leased {} (log {})", describe(&l), named.display());
        return Ok(0);
    }
    // What is there before, so only what the command opened is leased.
    let snapshot = || -> Result<HashSet<String>> {
        Ok(match kind {
            Kind::Window => leases::gui_apps().into_iter().map(|(p, _)| p.to_string()).collect(),
            Kind::Tab => leases::tabs(&app)?.into_iter().map(|(id, _)| id).collect(),
            Kind::Sim => leases::booted_sims().into_iter().map(|(u, _)| u).collect(),
            Kind::Process => HashSet::new(),
        })
    };
    let before = snapshot()?;
    let status = Command::new(&cmd[0]).args(&cmd[1..]).status().with_context(|| format!("running {}", cmd[0]))?;
    let code = status.code().unwrap_or(1);
    let deadline = Instant::now() + Duration::from_secs(wait);
    let new = loop {
        let now = snapshot()?;
        let new: Vec<String> = now.difference(&before).cloned().collect();
        if !new.is_empty() || Instant::now() >= deadline {
            break new;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    if new.is_empty() {
        eprintln!("nothing new opened (already open, or still starting); no lease taken");
        return Ok(if code == 0 { 1 } else { code });
    }
    let ps = procs::table();
    for target in new {
        let tab_app = (kind == Kind::Tab).then(|| app.clone());
        let l = leases::add(kind, target, tab_app, owner.clone(), ttl, kind == Kind::Sim, &ps)?;
        println!("leased {}", describe(&l));
    }
    Ok(code)
}
