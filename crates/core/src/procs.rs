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

/// What one kernel read says about a process. Everything that decides
/// whether it may be signalled comes from here, so it all describes the one
/// process `ident` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub ppid: u32,
    pub pgid: u32,
    pub uid: u32,
    /// Start in microseconds since the epoch: with the pid, one process.
    pub ident: u64,
    pub tty: Option<String>,
}

/// Takes the kernel's word over a `ps` row, which may be older: the row's
/// pid could belong to a newer process by now.
pub fn merge(r: &mut Row, i: Info) {
    r.ppid = i.ppid;
    r.pgid = i.pgid;
    r.uid = i.uid;
    r.start = i.ident / 1_000_000;
    r.tty = i.tty;
    r.ident = Some(i.ident);
}

/// Every process. A row whose kernel info cannot be read keeps the coarse
/// `ps` start and no `ident`, so it is never signalled.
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
    let mut rows = Vec::new();
    for mut r in parse(&stat, &args, crate::paths::now_ms() / 1000) {
        match info(r.pid) {
            Ok(Some(i)) => merge(&mut r, i),
            Ok(None) => continue,
            Err(_) => {}
        }
        rows.push(r);
    }
    rows
}

/// `Ok(None)` when no process has `pid`; an error when one may but cannot
/// be read, which says nothing about whether it is gone.
#[cfg(target_os = "macos")]
pub fn info(pid: u32) -> std::io::Result<Option<Info>> {
    let mut b: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, (&raw mut b).cast(), size) };
    if n != size {
        let e = std::io::Error::last_os_error();
        return if n <= 0 && e.raw_os_error() == Some(libc::ESRCH) { Ok(None) } else { Err(e) };
    }
    let tty = (b.e_tdev != u32::MAX).then(|| {
        // devname's buffer is shared by every thread; serve answers `who` on several.
        unsafe extern "C" {
            fn devname_r(
                dev: libc::dev_t,
                kind: libc::mode_t,
                buf: *mut libc::c_char,
                len: libc::c_int,
            ) -> *mut libc::c_char;
        }
        let mut buf = [0 as libc::c_char; 64];
        let name = unsafe { devname_r(b.e_tdev as libc::dev_t, libc::S_IFCHR, buf.as_mut_ptr(), buf.len() as i32) };
        if name.is_null() { String::new() } else { unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy().into() }
    });
    Ok(Some(Info {
        ppid: b.pbi_ppid,
        pgid: b.pbi_pgid,
        uid: b.pbi_uid,
        ident: b.pbi_start_tvsec * 1_000_000 + b.pbi_start_tvusec,
        tty: tty.filter(|t| !t.is_empty()),
    }))
}

#[cfg(not(target_os = "macos"))]
pub fn info(pid: u32) -> std::io::Result<Option<Info>> {
    use std::os::unix::fs::MetadataExt;
    let bad = || std::io::Error::other(format!("/proc/{pid}/stat unreadable"));
    let f = match std::fs::File::open(format!("/proc/{pid}/stat")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        r => r?,
    };
    let uid = f.metadata()?.uid();
    let stat = std::io::read_to_string(f)?;
    // Fields after the parenthesised command name, from field 3 (state).
    let rest: Vec<&str> = stat.rsplit_once(')').ok_or_else(bad)?.1.split_whitespace().collect();
    let num = |i: usize| rest.get(i).and_then(|v| v.parse::<u64>().ok()).ok_or_else(bad);
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    Ok(Some(Info {
        ppid: num(1)? as u32,
        pgid: num(2)? as u32,
        uid,
        ident: sysinfo::System::boot_time() * 1_000_000 + num(19)? * 1_000_000 / hz,
        tty: (num(4)? != 0).then(|| format!("tty{}", num(4).unwrap_or(0))),
    }))
}

/// `info(pid)`'s start alone.
pub fn ident(pid: u32) -> std::io::Result<Option<u64>> {
    Ok(info(pid)?.map(|i| i.ident))
}

/// Sends `sig` to `pid` only while it is still the process `ident` names,
/// checked right before the signal. `Ok(false)` when it is gone or
/// replaced; an unreadable identity or a refused signal, such as EPERM, is
/// an error.
pub fn signal(pid: u32, ident: u64, sig: i32) -> std::io::Result<bool> {
    if self::ident(pid)? != Some(ident) {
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
    fn kernel_info_replaces_a_stale_ps_row() {
        // ps listed an orphan (ppid 1) at 1000s; by the kernel read, its pid
        // belongs to a process started half a second later under pid 500.
        let mut r = Row { pid: 42, ppid: 1, pgid: 41, uid: 501, start: 1000, ..Default::default() };
        let i = Info { ppid: 500, pgid: 500, uid: 501, ident: 1_000_500_000, tty: Some("ttys001".into()) };
        merge(&mut r, i);
        assert_eq!((r.ppid, r.pgid, r.ident, r.tty.as_deref()), (500, 500, Some(1_000_500_000), Some("ttys001")));
        // Read straight from the kernel for this process.
        let me = info(std::process::id()).unwrap().unwrap();
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        assert_eq!(me.uid, crate::users::uid());
        assert!(info(u32::MAX >> 1).unwrap().is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn kernel_terminal_names_match_ps() {
        let out = Command::new("ps").args(["axww", "-o", "pid=,tty="]).output().unwrap();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut it = line.split_whitespace();
            let (Some(pid), Some(tty)) = (it.next().and_then(|p| p.parse().ok()), it.next()) else { continue };
            if let Ok(Some(i)) = info(pid) {
                let ps_tty = (!tty.starts_with('?') && tty != "-").then_some(tty);
                assert_eq!(i.tty.as_deref(), ps_tty, "pid {pid}");
            }
        }
    }

    #[test]
    fn ident_names_one_process() {
        let me = std::process::id();
        let a = ident(me).unwrap().unwrap();
        assert_eq!(ident(me).unwrap(), Some(a));
        assert!((a / 1_000_000).abs_diff(crate::paths::now_ms() / 1000) < 86_400 * 365);
        assert!(!signal(me, a + 1, 0).unwrap(), "a different start must not be signalled");
        assert!(signal(me, a, 0).unwrap());
        // launchd or init: not ours to signal, and not gone either.
        if crate::users::uid() != 0
            && let Ok(Some(i)) = ident(1)
        {
            assert!(signal(1, i, 0).is_err());
        }
    }
}
