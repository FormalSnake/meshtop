//! Accounts on this machine. On a shared server each person has their own
//! account, so jobs, holds, locks, worktree markers and processes carry the
//! account that made them, as a name and a uid.

use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, Serialize)]
pub struct User {
    pub name: String,
    pub uid: u32,
}

impl std::fmt::Display for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

#[derive(Clone, Debug)]
pub struct Account {
    pub user: User,
    pub home: PathBuf,
    pub shell: String,
}

/// The first uid of a person's account: 501 on macOS, 1000 on Linux.
#[cfg(target_os = "macos")]
const FIRST_UID: u32 = 501;
#[cfg(not(target_os = "macos"))]
const FIRST_UID: u32 = 1000;

/// getpwent and friends share static buffers.
static PW: Mutex<()> = Mutex::new(());

/// # Safety
/// `pw` must point at a passwd entry that stays valid for the call.
unsafe fn account(pw: *const libc::passwd) -> Option<Account> {
    if pw.is_null() {
        return None;
    }
    let s = |p: *const libc::c_char| {
        if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
    };
    let pw = unsafe { &*pw };
    Some(Account {
        user: User { name: s(pw.pw_name), uid: pw.pw_uid },
        home: PathBuf::from(s(pw.pw_dir)),
        shell: s(pw.pw_shell),
    })
}

pub fn by_uid(uid: u32) -> Option<Account> {
    let _g = PW.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { account(libc::getpwuid(uid)) }
}

pub fn by_name(name: &str) -> Option<Account> {
    let c = CString::new(name).ok()?;
    let _g = PW.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { account(libc::getpwnam(c.as_ptr())) }
}

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn is_root() -> bool {
    (unsafe { libc::geteuid() }) == 0
}

/// The account this process runs as.
pub fn current() -> User {
    let uid = uid();
    let name = by_uid(uid).map(|a| a.user.name).or_else(|| std::env::var("USER").ok()).unwrap_or_default();
    User { name, uid }
}

/// The name for a uid, or the number when the account database has none.
pub fn name_of(uid: u32) -> String {
    by_uid(uid).map(|a| a.user.name).unwrap_or_else(|| uid.to_string())
}

/// People's accounts: a uid in the login range, a home and a login shell.
/// Service accounts (`_www`, `nobody`, `nixbld1`) are left out.
pub fn people() -> Vec<Account> {
    let _g = PW.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    unsafe {
        libc::setpwent();
        loop {
            let Some(a) = account(libc::getpwent()) else { break };
            let login = !a.shell.ends_with("false") && !a.shell.ends_with("nologin");
            if a.user.uid >= FIRST_UID && a.user.uid < 60000 && login && !a.user.name.starts_with('_') {
                out.push(a);
            }
        }
        libc::endpwent();
    }
    out.sort_by_key(|a| a.user.uid);
    out.dedup_by_key(|a| a.user.uid);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_account_resolves_both_ways() {
        let me = current();
        assert_eq!(me.uid, uid());
        if let Some(a) = by_name(&me.name) {
            assert_eq!(a.user.uid, me.uid);
        }
    }
}
