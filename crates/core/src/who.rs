//! Who is on this machine: per account, its GUI session, coding agents, T3
//! server, jobs, worktrees and what its processes use. What this account
//! cannot read about another one is `None`, shown as unknown, never guessed.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::collect::agents::AGENT_NAMES;
use crate::jobs;
use crate::procs::Row;
use crate::users::{self, User};

#[derive(Clone, Debug, Default, Serialize)]
pub struct T3 {
    pub pid: u32,
    pub port: Option<u16>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AccountView {
    pub user: User,
    /// Has a GUI login session, in front or behind fast user switching.
    pub gui: Option<bool>,
    /// Owns the console (the screen) right now.
    pub console: bool,
    /// Agent processes by kind, e.g. `claude: 4`.
    pub agents: BTreeMap<String, usize>,
    pub t3: Option<T3>,
    pub jobs_running: Option<usize>,
    pub worktrees: Option<usize>,
    pub processes: usize,
    pub rss_bytes: u64,
    /// Percent of one core, summed over the account's processes.
    pub cpu: f32,
}

/// What `who` knows besides the process table.
pub struct Facts {
    /// uids with a GUI session, `None` when that cannot be told here.
    pub gui: Option<HashSet<u32>>,
    pub console: Option<u32>,
    /// Running jobs per uid; `None` when other accounts' jobs are not
    /// visible (no shared state dir).
    pub jobs: Option<BTreeMap<u32, usize>>,
    pub me: u32,
    pub my_jobs: usize,
}

fn port_arg(args: &str) -> Option<u16> {
    let mut it = args.split_whitespace();
    while let Some(a) = it.next() {
        if a == "--port" {
            return it.next()?.parse().ok();
        }
        if let Some(p) = a.strip_prefix("--port=") {
            return p.parse().ok();
        }
    }
    None
}

fn is_t3_server(r: &Row) -> bool {
    r.name == "t3" && r.args.split_whitespace().nth(1) == Some("serve")
}

/// One view per account from the process table and `facts`. Pure, for tests.
pub fn build(accounts: &[User], procs: &[Row], facts: &Facts) -> Vec<AccountView> {
    accounts
        .iter()
        .map(|u| {
            let mine: Vec<&Row> = procs.iter().filter(|r| r.uid == u.uid && !r.zombie()).collect();
            let mut agents = BTreeMap::new();
            for r in &mine {
                if AGENT_NAMES.contains(&r.name.as_str()) {
                    *agents.entry(r.name.clone()).or_default() += 1;
                }
            }
            let jobs_running = if u.uid == facts.me {
                Some(facts.my_jobs)
            } else {
                facts.jobs.as_ref().map(|j| j.get(&u.uid).copied().unwrap_or(0))
            };
            AccountView {
                user: u.clone(),
                gui: facts.gui.as_ref().map(|g| g.contains(&u.uid)),
                console: facts.console == Some(u.uid),
                agents,
                t3: mine.iter().find(|r| is_t3_server(r)).map(|r| T3 { pid: r.pid, port: port_arg(&r.args) }),
                jobs_running,
                worktrees: None,
                processes: mine.len(),
                rss_bytes: mine.iter().map(|r| r.rss_kb * 1024).sum(),
                cpu: mine.iter().map(|r| r.cpu).sum(),
            }
        })
        .collect()
}

/// uids with a GUI session. macOS runs a `loginwindow` as each logged-in
/// user; Linux asks logind for x11 and wayland sessions.
fn gui_sessions(procs: &[Row]) -> Option<HashSet<u32>> {
    if cfg!(target_os = "macos") {
        return Some(procs.iter().filter(|r| r.name == "loginwindow" && r.uid != 0).map(|r| r.uid).collect());
    }
    Some(logind_sessions()?.iter().filter(|s| s.gui).filter_map(|s| s.uid).collect())
}

/// An account that is logged in, and how.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Login {
    pub user: String,
    pub uid: Option<u32>,
    /// Login sessions: terminal, ssh and GUI.
    pub sessions: usize,
    pub gui: bool,
    /// Its session is the one on the display.
    pub console: bool,
}

struct Session {
    uid: Option<u32>,
    user: String,
    gui: bool,
    active: bool,
}

/// logind's user sessions; the per-user manager and greeter sessions are no
/// one logging in. `None` when loginctl cannot be asked.
fn logind_sessions() -> Option<Vec<Session>> {
    use std::process::Command;
    let out = Command::new("loginctl").args(["list-sessions", "--no-legend"]).output().ok()?;
    let mut sessions = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut f = line.split_whitespace();
        let (Some(id), Some(uid), Some(user)) = (f.next(), f.next(), f.next()) else { continue };
        let props = Command::new("loginctl")
            .args(["show-session", id, "-p", "Type", "-p", "Class", "-p", "Active"])
            .output()
            .ok()?;
        let props = String::from_utf8_lossy(&props.stdout);
        let prop = |k: &str| props.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).unwrap_or("");
        if prop("Class") != "user" {
            continue;
        }
        sessions.push(Session {
            uid: uid.parse().ok(),
            user: user.into(),
            gui: matches!(prop("Type"), "x11" | "wayland"),
            active: prop("Active") == "yes",
        });
    }
    Some(sessions)
}

/// utmpx login records as (user, line), one per terminal, ssh or GUI login.
#[cfg(target_os = "macos")]
fn utmp_logins() -> Vec<(String, String)> {
    static UTX: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = UTX.lock().unwrap_or_else(|e| e.into_inner());
    let text = |raw: &[libc::c_char]| {
        let bytes: Vec<u8> = raw.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let mut out = Vec::new();
    // SAFETY: the utmpx cursor is process-global and guarded by UTX; each
    // entry is copied out before the next call reuses its buffer.
    unsafe {
        libc::setutxent();
        loop {
            let e = libc::getutxent();
            if e.is_null() {
                break;
            }
            if (*e).ut_type == libc::USER_PROCESS {
                out.push((text(&(*e).ut_user), text(&(*e).ut_line)));
            }
        }
        libc::endutxent();
    }
    out
}

/// macOS records a GUI login in utmpx on the `console` line; a session
/// switched to the background can lack one, so `loginwindow` adds it.
#[cfg(target_os = "macos")]
fn sessions_here(procs: &[(String, u32)]) -> Vec<Session> {
    let console = console_owner();
    let mut out: Vec<Session> = utmp_logins()
        .into_iter()
        .map(|(user, line)| {
            let uid = users::by_name(&user).map(|a| a.user.uid);
            let gui = line == "console";
            Session { uid, user, gui, active: gui && uid.is_some() && uid == console }
        })
        .collect();
    let gui: HashSet<u32> =
        procs.iter().filter(|(n, uid)| n == "loginwindow" && *uid != 0).map(|(_, uid)| *uid).collect();
    for uid in gui {
        if !out.iter().any(|s| s.gui && s.uid == Some(uid)) {
            out.push(Session { uid: Some(uid), user: users::name_of(uid), gui: true, active: console == Some(uid) });
        }
    }
    out
}

#[cfg(not(target_os = "macos"))]
fn sessions_here(_procs: &[(String, u32)]) -> Vec<Session> {
    logind_sessions().unwrap_or_default()
}

/// Who is logged in, one entry per account. `procs` is the process table as
/// (name, uid), which tells GUI sessions apart on macOS.
pub fn logins(procs: &[(String, u32)]) -> Vec<Login> {
    let mut by_user: BTreeMap<String, Login> = BTreeMap::new();
    for s in sessions_here(procs) {
        let l = by_user.entry(s.user.clone()).or_insert(Login {
            user: s.user,
            uid: s.uid,
            sessions: 0,
            gui: false,
            console: false,
        });
        l.sessions += 1;
        l.gui |= s.gui;
        l.console |= s.gui && s.active;
    }
    by_user.into_values().collect()
}

/// The account whose session is on the display. `/dev/console` goes to whoever logged in last,
/// a Screen Sharing session in the background included, so the window server's session list
/// decides.
fn console_owner() -> Option<u32> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("scutil").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().ok()?;
    child.stdin.take()?.write_all(b"show State:/Users/ConsoleUser\n").ok()?;
    let out = child.wait_with_output().ok()?;
    console_uid(&String::from_utf8_lossy(&out.stdout))
}

/// Each session is one block of `key : value` lines; the keys come in alphabetical order, so a
/// block's `OnConsole` line precedes its user id.
fn console_uid(text: &str) -> Option<u32> {
    let mut on_console = false;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(" : ") else { continue };
        match key.trim() {
            "kCGSSessionOnConsoleKey" => on_console = value.trim() == "TRUE",
            "kCGSSessionUserIDKey" if on_console => return value.trim().parse().ok(),
            _ => {}
        }
    }
    None
}

/// Linked worktrees under a home's dev roots, counted from git's admin dirs
/// without running git. `None` when the home cannot be read.
fn worktree_count(home: &Path) -> Option<usize> {
    std::fs::read_dir(home).ok()?;
    let roots = [home.join("Developer"), home.join(".config")];
    let n = crate::worktrees::repos(&roots, 3)
        .iter()
        .map(|r| std::fs::read_dir(r.join(".git/worktrees")).map(|d| d.count()).unwrap_or(0))
        .sum();
    Some(n)
}

/// Every person's account on this machine, plus any other uid in the login
/// range that has processes.
pub fn gather() -> Vec<AccountView> {
    let procs = crate::procs::table();
    let mut people: Vec<users::Account> = users::people();
    let known: HashSet<u32> = people.iter().map(|a| a.user.uid).collect();
    let mut extra: Vec<u32> =
        procs.iter().map(|r| r.uid).filter(|u| *u >= 500 && *u < 60000 && !known.contains(u)).collect();
    extra.sort();
    extra.dedup();
    for uid in extra {
        if let Some(a) = users::by_uid(uid) {
            people.push(a);
        }
    }
    let all = jobs::list();
    let running = |s: &&jobs::Status| !s.finished();
    let me = users::uid();
    let my_jobs = all.iter().filter(running).filter(|s| s.record.user.as_ref().is_none_or(|u| u.uid == me)).count();
    let jobs = crate::paths::shared().map(|_| {
        let mut m = BTreeMap::new();
        for s in all.iter().filter(running) {
            if let Some(u) = &s.record.user {
                *m.entry(u.uid).or_default() += 1;
            }
        }
        m
    });
    let facts = Facts { gui: gui_sessions(&procs), console: console_owner(), jobs, me, my_jobs };
    let accounts: Vec<User> = people.iter().map(|a| a.user.clone()).collect();
    let mut views = build(&accounts, &procs, &facts);
    for (v, a) in views.iter_mut().zip(&people) {
        v.worktrees = worktree_count(&a.home);
        // The args name no port: the account's own runtime file may.
        if let Some(t3) = v.t3.as_mut().filter(|t| t.port.is_none())
            && let Some(s) = crate::t3::server(&a.home).filter(|s| s.pid == Some(t3.pid))
        {
            t3.port = s.port;
        }
    }
    views
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, uid: u32, name: &str, args: &str, rss_kb: u64) -> Row {
        Row {
            pid,
            ppid: 1,
            pgid: pid,
            uid,
            name: name.into(),
            comm: name.into(),
            args: args.into(),
            rss_kb,
            cpu: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn per_account_counts_and_unknowns() {
        let ana = User { name: "ana".into(), uid: 501 };
        let bob = User { name: "bob".into(), uid: 502 };
        let procs = vec![
            row(1, 501, "claude", "claude --model x", 100),
            row(2, 501, "claude", "claude", 100),
            row(3, 501, "t3", "/opt/bin/t3 serve --host 127.0.0.1 --port 3773 /Users/ana/Developer", 50),
            row(4, 502, "codex", "codex", 10),
            row(5, 502, "loginwindow", "loginwindow", 10),
        ];
        let facts = Facts { gui: Some([502].into()), console: Some(502), jobs: None, me: 501, my_jobs: 2 };
        let v = build(&[ana, bob], &procs, &facts);
        assert_eq!(v[0].agents.get("claude"), Some(&2));
        assert_eq!(v[0].t3.as_ref().unwrap().port, Some(3773));
        assert_eq!(v[0].jobs_running, Some(2));
        assert_eq!(v[0].gui, Some(false));
        assert_eq!(v[0].rss_bytes, 250 * 1024);
        assert_eq!(v[1].jobs_running, None, "another account's jobs are unknown without a shared dir");
        assert!(v[1].console);
        assert_eq!(v[1].agents.get("codex"), Some(&1));
        assert!(v[1].t3.is_none());
    }

    #[test]
    fn the_console_session_is_the_one_on_the_display() {
        let text = "<dictionary> {\n  Name : ana\n  SessionInfo : <array> {\n    0 : <dictionary> {\n      \
                    kCGSSessionOnConsoleKey : FALSE\n      kCGSSessionUserIDKey : 507\n    }\n    1 : <dictionary> {\n      \
                    kCGSSessionOnConsoleKey : TRUE\n      kCGSSessionUserIDKey : 502\n    }\n  }\n  UID : 507\n}\n";
        assert_eq!(console_uid(text), Some(502));
        assert_eq!(console_uid("<dictionary> {\n  Name : loginwindow\n}\n"), None);
    }
}
