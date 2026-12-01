//! Where meshtop keeps the registry (editable, in git) and its own state
//! (observed, per host, never in git).

use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// `~/x` to `$HOME/x`; anything else unchanged.
pub fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if path == "~" => home(),
        None => PathBuf::from(path),
    }
}

/// The agent-config checkout: `$MESHTOP_REGISTRY`, else
/// `~/Developer/ecosystem/agent-config`.
pub fn registry() -> PathBuf {
    std::env::var_os("MESHTOP_REGISTRY")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join("Developer/ecosystem/agent-config"))
}

/// `$MESHTOP_STATE`, else `$XDG_STATE_HOME/meshtop`, else `~/.local/state/meshtop`.
pub fn state() -> PathBuf {
    if let Some(dir) = std::env::var_os("MESHTOP_STATE") {
        return PathBuf::from(dir);
    }
    std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/state")).join("meshtop")
}

#[cfg(target_os = "macos")]
const SHARED_DEFAULT: &str = "/Library/Application Support/meshtop";
#[cfg(not(target_os = "macos"))]
const SHARED_DEFAULT: &str = "/var/lib/meshtop";

/// Sticky subdirs of the shared dir, the only ones accounts write into.
pub const SHARED_DIRS: &[&str] = &["locks", "jobs", "holds"];

/// The uid that must own the shared dir and its subdirs.
#[cfg(not(test))]
fn trusted_uid() -> u32 {
    0
}
#[cfg(test)]
fn trusted_uid() -> u32 {
    crate::users::uid()
}

/// Why `dir` cannot be trusted as the shared dir, if it cannot. The top dir
/// must be the admin's and writable by nobody else; each of `SHARED_DIRS`
/// the admin's and sticky, so an account can replace only its own files.
fn untrusted(dir: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let check = |p: &Path, sticky: bool| -> Option<String> {
        let m = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) => return Some(format!("{}: {e}", p.display())),
        };
        if !m.is_dir() || m.uid() != trusted_uid() {
            return Some(format!("{} is not a dir owned by root", p.display()));
        }
        if sticky && m.mode() & 0o1000 == 0 {
            return Some(format!("{} is not sticky", p.display()));
        }
        if !sticky && m.mode() & 0o022 != 0 {
            return Some(format!("{} is group or world writable", p.display()));
        }
        None
    };
    check(dir, false).or_else(|| SHARED_DIRS.iter().find_map(|d| check(&dir.join(d), true)))
}

/// The dir every account on this machine shares for resource locks, holds
/// and the job index: `$MESHTOP_SHARED` (set but empty turns sharing off),
/// else the platform default when an admin created it. Checked on every
/// call; one that fails the check is warned about once and not used.
/// `None` keeps all of that per account, as on a single-user host.
pub fn shared() -> Option<PathBuf> {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let dir = match std::env::var_os("MESHTOP_SHARED") {
        Some(v) if v.is_empty() => return None,
        Some(v) => PathBuf::from(v),
        None if Path::new(SHARED_DEFAULT).exists() => PathBuf::from(SHARED_DEFAULT),
        None => return None,
    };
    match untrusted(&dir) {
        None => Some(dir),
        Some(why) => {
            WARNED.call_once(|| eprintln!("meshtop: not sharing state through {}: {why}", dir.display()));
            None
        }
    }
}

/// `sub` of the shared dir, else of this account's state.
pub fn machine(sub: &str) -> PathBuf {
    shared().unwrap_or_else(state).join(sub)
}

fn in_shared(path: &Path) -> bool {
    shared().is_some_and(|s| path.starts_with(s))
}

/// Files this account creates in the shared dir are readable by every
/// account and writable by none but it.
fn share_file(path: &Path, f: &std::fs::File) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if in_shared(path)
        && let Ok(m) = f.metadata()
        && m.uid() == crate::users::uid()
        && m.mode() & 0o777 != 0o644
    {
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o644));
    }
}

/// Opens a file without following a symlink at its path.
fn open_nofollow(path: &Path, o: &mut std::fs::OpenOptions) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = o.custom_flags(libc::O_NOFOLLOW).open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other(format!("{} is not a regular file", path.display())));
    }
    Ok(f)
}

/// A lock file, created if missing. Another account's lock file is opened
/// read-only, which is all flock needs.
pub fn open_lock(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    match open_nofollow(path, std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)) {
        Ok(f) => {
            share_file(path, &f);
            Ok(f)
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            open_nofollow(path, std::fs::OpenOptions::new().read(true))
        }
        Err(e) => Err(e),
    }
}

/// Takes the exclusive flock on the lock file at `path`, waiting for it with
/// `block`. `None` when it is held and `block` is false. If the path was
/// unlinked or replaced meanwhile, the lock taken guards nothing, so it
/// starts over on whatever the path names now.
pub fn flock(path: &Path, block: bool) -> std::io::Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    loop {
        let f = open_lock(path)?;
        let op = if block { libc::LOCK_EX } else { libc::LOCK_EX | libc::LOCK_NB };
        if unsafe { libc::flock(f.as_raw_fd(), op) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EWOULDBLOCK) && !block {
                return Ok(None);
            }
            return Err(e);
        }
        let (a, b) = (f.metadata()?, std::fs::symlink_metadata(path));
        if b.is_ok_and(|b| b.dev() == a.dev() && b.ino() == a.ino()) {
            return Ok(Some(f));
        }
    }
}

/// Writes through a temp file and rename, so a reader never sees half a file
/// and a crash leaves either the old or the new content.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    // A leftover from a crash: unlinking never follows a symlink, and
    // create_new refuses whatever is there after.
    let _ = std::fs::remove_file(&tmp);
    let mut f = open_nofollow(&tmp, std::fs::OpenOptions::new().write(true).create_new(true))?;
    share_file(&tmp, &f);
    f.write_all(data)?;
    drop(f);
    std::fs::rename(&tmp, path)
}

pub fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// `MESHTOP_STATE` is process-global, so tests that set it take turns.
#[cfg(test)]
pub static TEST_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn chmod(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    #[test]
    fn shared_dir_is_used_only_when_locked_down() {
        let _g = TEST_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("meshtop-paths-{}-{}", std::process::id(), now_ms()));
        let sd = dir.join("shared");
        for d in SHARED_DIRS {
            std::fs::create_dir_all(sd.join(d)).unwrap();
            chmod(&sd.join(d), 0o1777);
        }
        chmod(&sd, 0o755);
        unsafe { std::env::set_var("MESHTOP_SHARED", &sd) };
        assert_eq!(shared(), Some(sd.clone()));

        // Written by this account: readable by all, writable by it alone.
        write_atomic(&sd.join("jobs/x.json"), b"{}").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&sd.join("jobs/x.json")), 0o644);
        let victim = dir.join("victim");
        std::fs::write(&victim, "private").unwrap();
        std::os::unix::fs::symlink(&victim, sd.join("locks/x.lock")).unwrap();
        assert!(flock(&sd.join("locks/x.lock"), false).is_err());

        chmod(&sd.join("locks"), 0o777);
        assert_eq!(shared(), None, "locks/ not sticky");
        chmod(&sd.join("locks"), 0o1777);
        chmod(&sd, 0o775);
        assert_eq!(shared(), None, "top dir group writable");
        chmod(&sd, 0o755);
        std::fs::remove_dir(sd.join("holds")).unwrap();
        assert_eq!(shared(), None, "holds/ missing");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "private");
        unsafe { std::env::remove_var("MESHTOP_SHARED") };
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
