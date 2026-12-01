//! The whole process table, every account included, as `ps` reports it.
//! macOS ships `ps` setuid root, so it sees other accounts' command lines
//! and memory where sysinfo, running as one account, sees nothing. The
//! environment and working directory, which only the owner (or root) can
//! read, come from sysinfo for the few processes that need them.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Row {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub uid: u32,
    /// Controlling terminal, `None` without one.
    pub tty: Option<String>,
    /// Unix seconds, to the second.
    pub start: u64,
    /// `ident` at the time of the listing, when it could be read.
    #[serde(skip)]
    pub ident: Option<u64>,
    pub rss_kb: u64,
    pub cpu: f32,
    /// The executable's file name, e.g. `claude`.
    pub name: String,
    /// The executable as `ps` names it, often a full path.
    pub comm: String,
    pub args: String,
}

impl Row {
    pub fn zombie(&self) -> bool {
        self.comm == "<defunct>" || self.args == "<defunct>"
    }
}

/// `[[dd-]hh:]mm:ss` to seconds.
pub fn parse_etime(s: &str) -> Option<u64> {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let mut secs = 0;
    for part in rest.split(':') {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86_400 + secs)
}

/// Joins the two `ps` listings `table` takes. Pure, for tests.
pub fn parse(stat: &str, args: &str, now_s: u64) -> Vec<Row> {
    let args: HashMap<u32, &str> = args
        .lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pid, rest) = l.split_once(char::is_whitespace)?;
            Some((pid.parse().ok()?, rest.trim_start()))
        })
        .collect();
    let mut out = Vec::new();
    for line in stat.lines() {
        let mut it = line.split_whitespace();
        let mut num = || it.next().and_then(|v| v.parse::<u64>().ok());
        let (Some(pid), Some(ppid), Some(pgid), Some(uid), Some(rss)) = (num(), num(), num(), num(), num()) else {
            continue;
        };
        let mut rest = line.split_whitespace().skip(5);
        let cpu = rest.next().and_then(|c| c.replace(',', ".").parse().ok()).unwrap_or(0.0);
        let Some(etime) = rest.next().and_then(parse_etime) else { continue };
        let tty = rest.next().filter(|t| !t.starts_with('?') && *t != "-").map(String::from);
        // comm may hold spaces, so it is whatever follows the tty column.
        let comm = rest.collect::<Vec<_>>().join(" ");
        let pid = pid as u32;
        out.push(Row {
            pid,
            ppid: ppid as u32,
            pgid: pgid as u32,
            uid: uid as u32,
            tty,
            start: now_s.saturating_sub(etime),
            ident: None,
            rss_kb: rss,
            cpu,
            name: comm.rsplit('/').next().unwrap_or(&comm).to_string(),
            args: args.get(&pid).map(|a| a.to_string()).unwrap_or_else(|| comm.clone()),
            comm,
        });
    }
    out
}

pub fn table() -> Vec<Row> {
    let ps = |fields: &str| {
        Command::new("ps")
            .args(["axww", "-o", fields])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    };
    let stat = ps("pid=,ppid=,pgid=,uid=,rss=,%cpu=,etime=,tty=,comm=");
    let args = ps("pid=,args=");
    let mut rows = parse(&stat, &args, crate::paths::now_ms() / 1000);
    for r in &mut rows {
        // A pid reused between `ps` and this read starts later than listed.
        r.ident = ident(r.pid).filter(|i| (i / 1_000_000).abs_diff(r.start) <= 2);
    }
    rows
}

/// The start of `pid` in microseconds since the epoch, read at this moment.
/// With the pid it names one process: a reused pid starts later. `None`
/// when no such process exists.
#[cfg(target_os = "macos")]
pub fn ident(pid: u32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (n == size).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(not(target_os = "macos"))]
pub fn ident(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Field 22, counted after the parenthesised command name.
    let ticks: u64 = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()?;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    Some(sysinfo::System::boot_time() * 1_000_000 + ticks * 1_000_000 / hz)
}

/// Sends `sig` to `pid` only while it is still the process `ident` names,
/// checked right before the signal. `Ok(false)` when it is gone or
/// replaced; any other failure, such as EPERM, is an error.
pub fn signal(pid: u32, ident: u64, sig: i32) -> std::io::Result<bool> {
    if self::ident(pid) != Some(ident) {
        return Ok(false);
    }
    if unsafe { libc::kill(pid as i32, sig) } == 0 {
        return Ok(true);
    }
    match std::io::Error::last_os_error() {
        e if e.raw_os_error() == Some(libc::ESRCH) => Ok(false),
        e => Err(e),
    }
}

/// Environment and working directory of `pids`, where this account may read
/// them: its own processes, or every process for root.
pub fn details(pids: &[u32]) -> HashMap<u32, (BTreeMap<String, String>, Option<PathBuf>)> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let pids: Vec<Pid> = pids.iter().map(|p| Pid::from_u32(*p)).collect();
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        true,
        ProcessRefreshKind::nothing().with_environ(UpdateKind::Always).with_cwd(UpdateKind::Always),
    );
    sys.processes()
        .iter()
        .map(|(pid, p)| {
            let env = p
                .environ()
                .iter()
                .filter_map(|kv| {
                    let kv = kv.to_string_lossy();
                    let (k, v) = kv.split_once('=')?;
                    Some((k.to_string(), v.to_string()))
                })
                .collect();
            (pid.as_u32(), (env, p.cwd().map(PathBuf::from)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etime_forms() {
        assert_eq!(parse_etime("00:05"), Some(5));
        assert_eq!(parse_etime("01:02:03"), Some(3723));
        assert_eq!(parse_etime("3-00:00:01"), Some(259_201));
        assert_eq!(parse_etime("x"), None);
    }

    #[test]
    fn joins_both_listings_and_keeps_spaces_in_names() {
        let stat = "  754     1   754   502  80000   1.5 21-03:00:00 ??       /Applications/Helium.app/Contents/MacOS/Helium\n\
                    85199   1 85198   502   1000   0,0    01:00 ttys003  /Applications/Helium.app/Contents/Frameworks/Helium Framework.framework/Helpers/Helium Helper\n";
        let args = "  754 /Applications/Helium.app/Contents/MacOS/Helium --flag\n85199 helper --type=gpu\n";
        let rows = parse(stat, args, 1_000_000);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "Helium");
        assert_eq!(rows[0].tty, None);
        assert_eq!(rows[0].args, "/Applications/Helium.app/Contents/MacOS/Helium --flag");
        assert_eq!(rows[1].name, "Helium Helper");
        assert_eq!(rows[1].tty.as_deref(), Some("ttys003"));
        assert_eq!(rows[1].start, 1_000_000 - 60);
        assert_eq!(rows[1].pgid, 85198);
    }

    #[test]
    fn ident_names_one_process() {
        let me = std::process::id();
        let a = ident(me).unwrap();
        assert_eq!(ident(me), Some(a));
        assert!((a / 1_000_000).abs_diff(crate::paths::now_ms() / 1000) < 86_400 * 365);
        assert!(!signal(me, a + 1, 0).unwrap(), "a different start must not be signalled");
        assert!(signal(me, a, 0).unwrap());
        // launchd or init: not ours to signal, and not gone either.
        if crate::users::uid() != 0
            && let Some(i) = ident(1)
        {
            assert!(signal(1, i, 0).is_err());
        }
    }
}
