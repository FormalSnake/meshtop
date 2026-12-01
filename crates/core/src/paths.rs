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

/// Opens other accounts in the group up to a file or dir this account made
/// in the shared dir. umask strips the group write bit at creation, so this
/// runs after it. Someone else's file is left as it is.
fn share(path: &Path, mode: u32) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if in_shared(path)
        && let Ok(m) = std::fs::metadata(path)
        && m.uid() == crate::users::uid()
        && m.mode() & 0o7777 != mode
    {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
}

/// `create_dir_all`, with every dir it makes under the shared dir group
/// writable and setgid, so files inside keep the shared group.
pub fn create_dir_all(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        create_dir_all(parent)?;
    }
    match std::fs::create_dir(dir) {
        Ok(()) => {
            share(dir, 0o2775);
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
    let f = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    share(path, 0o664);
    Ok(f)
}

/// Writes through a temp file and rename, so a reader never sees half a file
/// and a crash leaves either the old or the new content.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, data)?;
    share(&tmp, 0o664);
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
