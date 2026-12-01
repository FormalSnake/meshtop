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

/// The dir every account on this machine shares for resource locks, holds,
/// the host probe cache and the job index: `$MESHTOP_SHARED` (set but empty
/// turns sharing off), else the platform default when an admin created it.
/// `None` keeps all of that per account, as on a single-user host.
pub fn shared() -> Option<PathBuf> {
    match std::env::var_os("MESHTOP_SHARED") {
        Some(v) if v.is_empty() => None,
        Some(v) => Some(PathBuf::from(v)),
        None => Some(PathBuf::from(SHARED_DEFAULT)).filter(|p| p.is_dir()),
    }
}

/// Where machine-wide state lives: the shared dir, else this account's state.
pub fn machine() -> PathBuf {
    shared().unwrap_or_else(state)
}

fn in_shared(path: &Path) -> bool {
    shared().is_some_and(|s| path.starts_with(s))
}

/// Opens other accounts in the group up to a dir this account made in the
/// shared dir. umask strips the group write bit at creation, so this runs
/// after it. Someone else's dir, or a symlink, is left as it is.
fn share(path: &Path, mode: u32) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if in_shared(path)
        && let Ok(m) = std::fs::symlink_metadata(path)
        && m.is_dir()
        && m.uid() == crate::users::uid()
        && m.mode() & 0o7777 != mode
    {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
}

/// The same for a file this account opened, through its descriptor.
fn share_file(path: &Path, f: &std::fs::File) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if in_shared(path)
        && let Ok(m) = f.metadata()
        && m.uid() == crate::users::uid()
        && m.mode() & 0o777 != 0o664
    {
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o664));
    }
}

/// Opens a file without following a symlink at its path, which another
/// account in the group could have planted there.
fn open_nofollow(path: &Path, o: &mut std::fs::OpenOptions) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = o.custom_flags(libc::O_NOFOLLOW).open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other(format!("{} is not a regular file", path.display())));
    }
    Ok(f)
}

/// `create_dir_all`, with every dir it makes under the shared dir group
/// writable and setgid, so files inside keep the shared group. `locks` and
/// `jobs` are sticky too: only the account that made a lock file or index
/// entry (or root) can unlink or replace it while another account holds it.
pub fn create_dir_all(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        create_dir_all(parent)?;
    }
    match std::fs::create_dir(dir) {
        Ok(()) => {
            let sticky = dir.file_name().is_some_and(|n| n == "locks" || n == "jobs");
            share(dir, if sticky { 0o3775 } else { 0o2775 });
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// A lock file, created if missing, that every account in the shared group
/// can open for writing.
pub fn open_lock(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(d) = path.parent() {
        create_dir_all(d)?;
    }
    let f = open_nofollow(path, std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true))?;
    share_file(path, &f);
    Ok(f)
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

/// Overwrites a small file in place, for a file in a sticky shared dir that
/// another account created and this one may write but not replace.
pub fn write_in_place(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = open_nofollow(path, std::fs::OpenOptions::new().create(true).truncate(true).write(true))?;
    share_file(path, &f);
    f.write_all(data)
}

/// Writes through a temp file and rename, so a reader never sees half a file
/// and a crash leaves either the old or the new content.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    // A leftover from a crash, or something planted: unlinking never
    // follows a symlink, and create_new refuses whatever is there after.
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

    #[test]
    fn shared_locks_are_sticky_and_never_followed_through_a_symlink() {
        let _g = TEST_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("meshtop-paths-{}-{}", std::process::id(), now_ms()));
        let shared = dir.join("shared");
        unsafe { std::env::set_var("MESHTOP_SHARED", &shared) };
        let victim = dir.join("victim");
        create_dir_all(&shared.join("locks")).unwrap();
        std::fs::write(&victim, "private").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&shared.join("locks")), 0o3775);

        let planted = shared.join("locks/x.lock");
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        assert!(open_lock(&planted).is_err());
        assert!(flock(&planted, false).is_err());
        let held = flock(&shared.join("locks/y.lock"), false).unwrap().unwrap();
        assert!(flock(&shared.join("locks/y.lock"), false).unwrap().is_none());
        drop(held);

        let target = shared.join("locks/z.owner");
        std::os::unix::fs::symlink(&victim, target.with_extension(format!("tmp.{}", std::process::id()))).unwrap();
        write_atomic(&target, b"mine").unwrap();
        assert!(write_in_place(&planted, b"x").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "private");
        unsafe { std::env::remove_var("MESHTOP_SHARED") };
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
