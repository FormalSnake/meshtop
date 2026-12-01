//! Leases on things process ancestry cannot tie to an agent: a window, a
//! browser tab, a booted simulator, a process started detached. An agent
//! registers what it opened; `meshtop reap` closes it once the owner is gone
//! or the lease's ttl passed.
//!
//! Each lease is `$STATE/leases/<id>.json`, in the account's own state.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::collect::agents::AGENT_NAMES;
use crate::paths;
use crate::procs::Row;
use crate::users::{self, User};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// An app's pid, or one of its windows by title.
    Window,
    /// A tab of a Chromium-family browser, by tab id or URL.
    Tab,
    /// A simulator by udid.
    Sim,
    /// A process by pid.
    Process,
}

impl std::str::FromStr for Kind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "window" => Kind::Window,
            "tab" => Kind::Tab,
            "sim" => Kind::Sim,
            "process" => Kind::Process,
            _ => bail!("lease kind {s:?} is not window, tab, sim or process"),
        })
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Kind::Window => "window",
            Kind::Tab => "tab",
            Kind::Sim => "sim",
            Kind::Process => "process",
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub pid: Option<u32>,
    /// Start of `pid` in Unix seconds, so a reused pid is not taken for it.
    pub pid_start: Option<u64>,
    /// A T3 thread id.
    pub thread: Option<String>,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub kind: Kind,
    #[serde(rename = "ref")]
    pub target: String,
    /// The browser for a tab, e.g. Helium.
    pub app: Option<String>,
    /// `procs::ident` of the leased pid (window, process), against pid reuse.
    #[serde(default)]
    pub target_ident: Option<u64>,
    /// The holder booted this simulator; only then does reap shut it down.
    #[serde(default)]
    pub booted: bool,
    pub owner: Owner,
    pub user: User,
    pub created: u64,
    pub ttl_ms: Option<u64>,
    /// First time `reap` saw the owner gone.
    pub owner_gone_since: Option<u64>,
}

impl Lease {
    pub fn expired(&self, now_ms: u64) -> bool {
        self.ttl_ms.is_some_and(|t| now_ms >= self.created + t)
    }

    /// The pid a window or process lease points at.
    pub fn pid(&self) -> Option<u32> {
        match self.kind {
            Kind::Window | Kind::Process => self.target.split(':').next()?.parse().ok(),
            _ => None,
        }
    }

    /// The window title of a `<pid>:<title>` window lease.
    pub fn window_title(&self) -> Option<&str> {
        (self.kind == Kind::Window).then(|| self.target.split_once(':').map(|(_, t)| t)).flatten()
    }
}

pub fn dir() -> PathBuf {
    paths::state().join("leases")
}

/// `90s`, `30m`, `2h`, `7d`; a bare number is minutes.
pub fn parse_duration(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len()));
    let n: f64 = num.parse().with_context(|| format!("duration {s:?}"))?;
    let ms = match unit {
        "ms" => 1.0,
        "s" => 1_000.0,
        "" | "m" => 60_000.0,
        "h" => 3_600_000.0,
        "d" => 86_400_000.0,
        _ => bail!("duration {s:?}: use s, m, h or d"),
    };
    Ok((n * ms) as u64)
}

pub fn list() -> Vec<Lease> {
    let mut out: Vec<Lease> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| paths::read_json(&e.path()))
        .collect();
    out.sort_by_key(|l| l.created);
    out
}

pub fn save(l: &Lease) -> Result<()> {
    paths::write_json(&dir().join(format!("{}.json", l.id)), l)
}

pub fn release(id: &str) -> Result<bool> {
    if id.contains('/') || id.starts_with('.') {
        bail!("lease id {id:?}");
    }
    let _ = std::fs::remove_file(dir().join(format!("{id}.log")));
    match std::fs::remove_file(dir().join(format!("{id}.json"))) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Records a new lease under a fresh id.
pub fn add(
    kind: Kind,
    target: String,
    app: Option<String>,
    owner: Owner,
    ttl_ms: Option<u64>,
    booted: bool,
) -> Result<Lease> {
    if owner.pid.is_none() && owner.thread.is_none() && ttl_ms.is_none() {
        bail!("no agent process above this one; pass --owner <t3 thread id | pid> or --ttl");
    }
    let target_ident = match kind {
        Kind::Window | Kind::Process => {
            let pid: u32 = target
                .split(':')
                .next()
                .unwrap_or_default()
                .parse()
                .context("the ref of a window or process lease is a pid, or pid:window title")?;
            Some(crate::procs::ident(pid)?.with_context(|| format!("no process {pid}"))?)
        }
        Kind::Tab | Kind::Sim => None,
    };
    let created = paths::now_ms();
    std::fs::create_dir_all(dir())?;
    for n in 0..100 {
        let id = format!(
            "{kind}-{}{}",
            jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S"),
            if n == 0 { String::new() } else { format!("-{n}") }
        );
        let path = dir().join(format!("{id}.json"));
        // create_new claims the id; two leases in one second get a suffix.
        if std::fs::OpenOptions::new().write(true).create_new(true).open(&path).is_err() {
            continue;
        }
        let lease = Lease {
            id,
            kind,
            target: target.clone(),
            app: app.clone(),
            target_ident,
            booted,
            owner: owner.clone(),
            user: users::current(),
            created,
            ttl_ms,
            owner_gone_since: None,
        };
        save(&lease)?;
        return Ok(lease);
    }
    bail!("could not pick a lease id")
}

/// The nearest agent process above this one, and the T3 thread it works
/// for when the environment names one.
pub fn default_owner(procs: &[Row]) -> Owner {
    let by_pid: BTreeMap<u32, &Row> = procs.iter().map(|r| (r.pid, r)).collect();
    let mut owner =
        Owner { thread: std::env::var("T3CODE_THREAD_ID").ok().filter(|t| !t.is_empty()), ..Default::default() };
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..64 {
        let Some(r) = by_pid.get(&pid) else { break };
        if AGENT_NAMES.contains(&r.name.as_str()) {
            owner.pid = Some(r.pid);
            owner.pid_start = Some(r.start);
            owner.label = format!("{} pid {}", r.name, r.pid);
            break;
        }
        if r.ppid <= 1 {
            break;
        }
        pid = r.ppid;
    }
    if let Some(t) = &owner.thread {
        owner.label =
            if owner.label.is_empty() { format!("T3 thread {t}") } else { format!("{}, T3 thread {t}", owner.label) };
    }
    owner
}

/// `--owner`: a pid, or else a T3 thread id.
pub fn parse_owner(s: &str, procs: &[Row]) -> Result<Owner> {
    if let Ok(pid) = s.parse::<u32>() {
        let r = procs.iter().find(|r| r.pid == pid).with_context(|| format!("no process {pid}"))?;
        return Ok(Owner {
            pid: Some(pid),
            pid_start: Some(r.start),
            thread: None,
            label: format!("{} pid {pid}", r.name),
        });
    }
    Ok(Owner { thread: Some(s.to_string()), label: format!("T3 thread {s}"), ..Default::default() })
}

// ---- what is open now ------------------------------------------------------

/// Escapes a string for an AppleScript literal.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Bounded: the first Apple event to an app waits on an Automation
/// permission prompt that nobody answers on a headless server.
fn osascript(lang: &str, script: &str) -> Result<String> {
    use std::io::Read;
    let mut child = Command::new("osascript")
        .args(["-l", lang, "-e", script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("running osascript")?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("osascript had no reply in 20s; an Automation permission prompt may be waiting on the screen");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let (mut out, mut err) = (String::new(), String::new());
    child.stdout.take().map(|mut o| o.read_to_string(&mut out));
    child.stderr.take().map(|mut e| e.read_to_string(&mut err));
    if !status.success() {
        bail!("{}", err.trim());
    }
    Ok(out.trim().to_string())
}

/// Apps with a Dock presence (LaunchServices type Foreground): pid and name.
pub fn gui_apps() -> Vec<(u32, String)> {
    let Ok(out) = Command::new("lsappinfo").arg("list").output() else { return vec![] };
    parse_lsappinfo(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_lsappinfo(text: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut name = String::new();
    for line in text.lines() {
        let t = line.trim_start();
        if let Some((_, rest)) = t.split_once(") \"")
            && t.split(')').next().is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
        {
            name = rest.split('"').next().unwrap_or_default().to_string();
        } else if let Some(rest) = t.strip_prefix("pid = ")
            && rest.contains("type=\"Foreground\"")
            && let Some(pid) = rest.split_whitespace().next().and_then(|p| p.parse().ok())
        {
            out.push((pid, name.clone()));
        }
    }
    out
}

/// Tab ids and URLs of a running Chromium-family browser. Never launches it.
pub fn tabs(app: &str) -> Result<Vec<(String, String)>> {
    let script = format!(
        // The separator is set outside the tell: inside it `tab` is the browser's class.
        "if application {a} is running then\n\
         set out to \"\"\n\
         set sep to ASCII character 9\n\
         tell application {a}\n\
         repeat with w in windows\n\
         repeat with t in tabs of w\n\
         set out to out & (id of t as text) & sep & (URL of t) & linefeed\n\
         end repeat\n\
         end repeat\n\
         end tell\n\
         return out\n\
         end if\n\
         return \"\"",
        a = quote(app)
    );
    Ok(osascript("AppleScript", &script)?
        .lines()
        .filter_map(|l| l.split_once('\t').map(|(i, u)| (i.to_string(), u.to_string())))
        .collect())
}

/// Booted simulators: udid and name.
pub fn booted_sims() -> Vec<(String, String)> {
    let Ok(out) = Command::new("xcrun").args(["simctl", "list", "devices", "booted", "-j"]).output() else {
        return vec![];
    };
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let mut sims = Vec::new();
    for devs in v.get("devices").and_then(|d| d.as_object()).into_iter().flat_map(|o| o.values()) {
        for d in devs.as_array().into_iter().flatten() {
            if d.get("state").and_then(|s| s.as_str()) == Some("Booted") {
                let s = |k: &str| d.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
                sims.push((s("udid"), s("name")));
            }
        }
    }
    sims
}

// ---- closing ---------------------------------------------------------------

/// Whether the process `procs::ident` named is gone or replaced. An
/// unreadable identity is not gone.
fn gone(p: &(u32, u64)) -> bool {
    crate::procs::ident(p.0).is_ok_and(|i| i != Some(p.1))
}

fn wait_gone(pids: &[(u32, u64)], limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if pids.iter().all(gone) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    pids.iter().all(gone)
}

/// Whether an identity read names the process `ident` does. A failed read is
/// an error: whether it is still there is unknown.
fn same(read: std::io::Result<Option<u64>>, ident: u64) -> Result<bool> {
    Ok(read.context("reading the process identity")? == Some(ident))
}

/// SIGTERM, then SIGKILL to whatever is left after `limit`. Each process is
/// a pid with its `procs::ident`, re-checked right before every signal, so a
/// pid reused during the wait is never hit.
pub fn terminate(pids: &[(u32, u64)], limit: Duration) -> Result<String> {
    let mut sent = Vec::new();
    for &(p, i) in pids {
        if crate::procs::signal(p, i, libc::SIGTERM).with_context(|| format!("TERM to pid {p}"))? {
            sent.push((p, i));
        }
    }
    if sent.is_empty() {
        return Ok("already gone".into());
    }
    if wait_gone(&sent, limit) {
        return Ok(format!("{} stopped on TERM", sent.len()));
    }
    let mut left = Vec::new();
    for &(p, i) in &sent {
        if crate::procs::signal(p, i, libc::SIGKILL).with_context(|| format!("KILL to pid {p}"))? {
            left.push((p, i));
        }
    }
    if wait_gone(&left, Duration::from_secs(3)) {
        Ok(format!("{} stopped, {} needed KILL", sent.len(), left.len()))
    } else {
        bail!("still running after KILL: {:?}", left.iter().map(|p| p.0).collect::<Vec<_>>())
    }
}

/// Asks the app at `pid` (with its `procs::ident`) to quit, as the Dock's
/// Quit does, so it can save or refuse. `force` makes it a force quit. A
/// process that is no registered app gets SIGTERM (SIGKILL with `force`).
pub fn quit_app(pid: u32, ident: u64, force: bool) -> Result<String> {
    if !same(crate::procs::ident(pid), ident)? {
        return Ok("already gone".into());
    }
    let script = format!(
        "ObjC.import('AppKit'); var a = $.NSRunningApplication.runningApplicationWithProcessIdentifier({pid}); \
         a.isNil() ? 'none' : (a.{} ? 'asked' : 'refused')",
        if force { "forceTerminate" } else { "terminate" }
    );
    match osascript("JavaScript", &script)?.as_str() {
        "none" => {
            if !crate::procs::signal(pid, ident, if force { libc::SIGKILL } else { libc::SIGTERM })? {
                return Ok("already gone".into());
            }
            if wait_gone(&[(pid, ident)], Duration::from_secs(10)) {
                Ok("not a registered app; stopped on a signal".into())
            } else {
                bail!("still running after a signal")
            }
        }
        "asked" if wait_gone(&[(pid, ident)], Duration::from_secs(10)) => Ok("quit when asked".into()),
        "asked" => bail!("asked to quit, still running (unsaved work or a dialog); --force to force quit"),
        other => bail!("the app refused to quit ({other})"),
    }
}

/// Presses the close button of one window. Needs the Accessibility permission.
pub fn close_window(pid: u32, title: &str) -> Result<String> {
    let script = format!(
        "tell application \"System Events\" to tell (first process whose unix id is {pid}) to \
         click (first button of window {} whose subrole is \"AXCloseButton\")",
        quote(title)
    );
    osascript("AppleScript", &script)?;
    Ok("closed the window".into())
}

pub fn close_tab(app: &str, target: &str) -> Result<String> {
    let script = format!(
        "if application {a} is running then\n\
         tell application {a}\n\
         repeat with w in windows\n\
         repeat with t in (tabs of w)\n\
         if (id of t as text) is {r} or (URL of t) is {r} then\n\
         close t\n\
         return \"closed\"\n\
         end if\n\
         end repeat\n\
         end repeat\n\
         end tell\n\
         end if\n\
         return \"missing\"",
        a = quote(app),
        r = quote(target)
    );
    match osascript("AppleScript", &script)?.as_str() {
        "closed" => Ok("closed the tab".into()),
        _ => Ok("the tab was already gone".into()),
    }
}

pub fn shutdown_sim(udid: &str) -> Result<String> {
    let out = Command::new("xcrun").args(["simctl", "shutdown", udid]).output()?;
    if !out.status.success() {
        bail!("simctl shutdown: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok("shut down".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s").unwrap(), 90_000);
        assert_eq!(parse_duration("30").unwrap(), 1_800_000);
        assert_eq!(parse_duration("2h").unwrap(), 7_200_000);
        assert_eq!(parse_duration("1.5d").unwrap(), 129_600_000);
        assert!(parse_duration("2w").is_err());
    }

    #[test]
    fn lsappinfo_lists_foreground_apps_only() {
        let text = r#" 3) "universalaccessd" ASN:0x0-0xd00d:
    pid = 729 token=[sess=100020 pid=729 uid:502,502,502] !signalled type="BackgroundOnly" flavor=3
 4) "Helium" ASN:0x0-0x11011:
    bundleID="net.imput.helium"
    pid = 754 token=[sess=100020 pid=754 uid:502,502,502 g:20,20 pV:1764] type="Foreground" flavor=3
"#;
        assert_eq!(parse_lsappinfo(text), vec![(754, "Helium".to_string())]);
    }

    #[test]
    fn window_refs() {
        let l = Lease {
            id: "w".into(),
            kind: Kind::Window,
            target: "123:Untitled 2".into(),
            app: None,
            target_ident: None,
            booted: false,
            owner: Owner::default(),
            user: User::default(),
            created: 0,
            ttl_ms: Some(1000),
            owner_gone_since: None,
        };
        assert_eq!(l.pid(), Some(123));
        assert_eq!(l.window_title(), Some("Untitled 2"));
        assert!(l.expired(1000));
        assert!(!l.expired(999));
    }

    #[test]
    fn an_unreadable_identity_is_neither_the_process_nor_gone() {
        assert!(same(Ok(Some(7)), 7).unwrap());
        assert!(!same(Ok(Some(8)), 7).unwrap());
        assert!(!same(Ok(None), 7).unwrap());
        assert!(same(Err(std::io::Error::from_raw_os_error(libc::EPERM)), 7).is_err());
    }

    #[test]
    fn terminate_skips_a_pid_whose_start_changed() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let id = crate::procs::ident(pid).unwrap().unwrap();
        assert_eq!(terminate(&[(pid, id + 1)], Duration::from_millis(200)).unwrap(), "already gone");
        assert!(child.try_wait().unwrap().is_none(), "a replaced pid must not be signalled");
        let reaper = std::thread::spawn(move || child.wait());
        assert!(terminate(&[(pid, id)], Duration::from_secs(5)).unwrap().contains("stopped on TERM"));
        reaper.join().unwrap().unwrap();
    }
}
