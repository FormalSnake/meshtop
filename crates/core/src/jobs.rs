//! Recoverable long jobs (builds, tests, applies) with deterministic state.
//!
//! Each job lives in `$STATE/jobs/<id>/`:
//! - `job.json`     what was asked, who asked, which boot and supervisor
//! - `log`          combined stdout and stderr, appended
//! - `result.json`  exit status, written once by the supervisor
//! - `notify.json`  webhook delivery attempts and the ack
//! - `lock`         flock held by the supervisor and inherited by the child
//!
//! A job is running exactly while someone holds `lock`. The kernel drops a
//! flock when the last holder exits, so a crashed supervisor can never leave a
//! stale "running" behind, and a child that outlives its supervisor still
//! counts as running. A job with no result and a free lock is `lost`: its
//! outcome is unknown, never assumed to be a failure or a success.
//!
//! With a shared state dir (`paths::shared`), every job is also published to
//! `$SHARED/jobs/<uid>.<id>.json` with a second lock beside it, so the other
//! accounts on the machine can list it and see whether it runs. Its log and
//! its control stay in the starting account's own dir.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::paths;

/// Exit code when the job has no result and nobody holds its lock.
pub const EXIT_LOST: i32 = 74;
/// Exit code for `wait` when the deadline passed while the job still runs.
pub const EXIT_STILL_RUNNING: i32 = 75;
/// Exit code when the remote host could not be asked at all.
pub const EXIT_TRANSPORT: i32 = 76;
/// Exit code when the job was refused an authorization (a password, a key, a
/// permission), or sits quiet behind a macOS dialog nobody can answer.
pub const EXIT_AUTH: i32 = 77;

/// Lines that mean a command was refused authorization rather than failing on
/// its own. Only the tail of a failed job's log is searched.
const AUTH_SIGNS: &[&str] = &[
    "sudo: a password is required",
    "sudo: a terminal is required",
    "sudo: no tty present",
    "is not in the sudoers file",
    "Permission denied (publickey",
    "Host key verification failed",
    "terminal prompts disabled",
    "could not read Username for",
    "User interaction is not allowed",
    "errAuthorizationDenied",
    "The authorization was denied",
    "Not authorized to send Apple events",
    "Operation not permitted",
];

/// How long a running job must be silent before an open macOS authorization
/// dialog is taken as what it waits on.
const DIALOG_QUIET_MS: u64 = 60_000;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Spec {
    pub id: String,
    pub cmd: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Who started it: a thread id, a person, a script.
    #[serde(default)]
    pub owner: String,
    /// Resources this job writes, e.g. a checkout path. Two jobs sharing a
    /// lock name never run at once; the second ends as `blocked`.
    #[serde(default)]
    pub locks: Vec<String>,
    /// URL that receives a JSON POST when the job ends.
    pub notify: Option<String>,
    /// Extra environment for the command.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Record {
    #[serde(flatten)]
    pub spec: Spec,
    pub host: String,
    pub created: u64,
    /// Seconds since the epoch at boot; a different value means the machine
    /// restarted since the job began.
    pub boot: u64,
    pub supervisor_pid: Option<u32>,
    pub pid: Option<u32>,
    /// `procs::ident` of `pid`, so cancel never signals a reused pid.
    #[serde(default)]
    pub pid_ident: Option<u64>,
    pub started: Option<u64>,
    /// The account that started it; absent in jobs from before accounts
    /// were recorded.
    #[serde(default)]
    pub user: Option<crate::users::User>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Outcome {
    /// `None` when killed by a signal or the command never started.
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub finished: u64,
    /// Set when the job did not run its command: spawn failure, lock busy.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Delivery {
    pub url: String,
    pub attempts: u32,
    pub last_error: Option<String>,
    pub delivered: Option<u64>,
    pub acked: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Recorded but the supervisor has not taken the lock yet.
    Starting,
    Running,
    Succeeded,
    Failed,
    /// A lock it needed was held by another job; the command never ran.
    Blocked,
    Cancelled,
    /// No result and nobody holds the lock: the outcome is unknown.
    Lost,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Status {
    pub id: String,
    pub state: State,
    pub record: Record,
    pub outcome: Option<Outcome>,
    pub delivery: Option<Delivery>,
    /// Milliseconds since the log last grew. Informational: a quiet compiler
    /// is still running while the lock is held.
    pub quiet_ms: Option<u64>,
    pub log_bytes: u64,
    pub detail: Option<String>,
    /// Evidence that the job needs an authorization it cannot get: the log
    /// line of a failed job, or the dialog a quiet one sits behind.
    #[serde(default)]
    pub auth: Option<String>,
}

impl Status {
    pub fn finished(&self) -> bool {
        !matches!(self.state, State::Starting | State::Running)
    }
}

/// What a machine client needs of a job, without its env or notify URL.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Brief {
    pub id: String,
    pub state: State,
    pub cmd: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub owner: String,
    pub user: Option<String>,
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub needs_auth: bool,
    pub detail: Option<String>,
}

impl From<&Status> for Brief {
    fn from(s: &Status) -> Self {
        Self {
            id: s.id.clone(),
            state: s.state.clone(),
            cmd: s.record.spec.cmd.clone(),
            cwd: s.record.spec.cwd.clone(),
            owner: s.record.spec.owner.clone(),
            user: s.record.user.as_ref().map(|u| u.name.clone()),
            created: s.record.created,
            started: s.record.started,
            finished: s.outcome.as_ref().map(|o| o.finished),
            exit_code: s.outcome.as_ref().and_then(|o| o.code),
            signal: s.outcome.as_ref().and_then(|o| o.signal),
            needs_auth: s.auth.is_some(),
            detail: s.detail.clone(),
        }
    }
}

const RECENT_MS: u64 = 24 * 3_600_000;
const RECENT_MAX: usize = 30;

/// Running jobs and those that ended in the last day, newest first, capped
/// so a host with a long history does not bloat every slow sample.
pub fn recent() -> Vec<Brief> {
    let now = paths::now_ms();
    let mut out: Vec<Brief> = list()
        .iter()
        .filter(|s| {
            let ended = s.outcome.as_ref().map_or(s.record.created, |o| o.finished);
            !s.finished() || now.saturating_sub(ended) < RECENT_MS
        })
        .map(Brief::from)
        .collect();
    out.truncate(RECENT_MAX);
    out
}

pub fn root() -> PathBuf {
    paths::state().join("jobs")
}

/// A job as the other accounts on this machine see it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IndexEntry {
    pub record: Record,
    /// The job's own dir, in its account's state.
    pub dir: PathBuf,
    pub outcome: Option<Outcome>,
    #[serde(default)]
    pub cancelled: bool,
}

fn index_file(uid: u32, id: &str, ext: &str) -> Option<PathBuf> {
    paths::shared().map(|s| s.join("jobs").join(format!("{uid}.{id}.{ext}")))
}

/// Mirrors this account's job into the shared index, when there is one.
/// Best effort: the job itself never depends on it. Only status fields are
/// published: the command, its environment, cwd, locks and notify URL can
/// carry secrets and stay in the account's own state.
fn publish(record: &Record, outcome: Option<&Outcome>) {
    let id = &record.spec.id;
    let Some(path) = index_file(crate::users::uid(), id, "json") else { return };
    let public = Record {
        spec: Spec { id: id.clone(), owner: record.spec.owner.clone(), ..Default::default() },
        host: record.host.clone(),
        created: record.created,
        boot: record.boot,
        supervisor_pid: record.supervisor_pid,
        pid: record.pid,
        pid_ident: record.pid_ident,
        started: record.started,
        user: record.user.clone(),
    };
    // The kind of outcome only: error text names paths and resources.
    let outcome = outcome.map(|o| Outcome {
        error: o.error.as_ref().map(|e| if e.starts_with("lock ") { "lock busy" } else { "did not start" }.into()),
        ..o.clone()
    });
    let entry = IndexEntry { record: public, dir: dir(id), outcome, cancelled: dir(id).join("cancelled").exists() };
    let _ = paths::write_json(&path, &entry);
}

/// Jobs other accounts published to the shared index. An entry counts only
/// when the account that owns the file is the one its name gives, and its
/// account is resolved from that owner, never read from the record.
pub fn foreign() -> Vec<IndexEntry> {
    use std::os::unix::fs::MetadataExt;
    let Some(d) = paths::shared().map(|s| s.join("jobs")) else { return vec![] };
    let me = crate::users::uid();
    std::fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            let uid: u32 = n.strip_suffix(".json")?.split_once('.')?.0.parse().ok()?;
            let m = std::fs::symlink_metadata(e.path()).ok()?;
            if uid == me || !m.is_file() || m.uid() != uid {
                return None;
            }
            let mut x = paths::read_json::<IndexEntry>(&e.path())?;
            x.record.user = Some(crate::users::by_uid(uid)?.user);
            Some(x)
        })
        .collect()
}

fn foreign_status(e: IndexEntry) -> Status {
    let uid = e.record.user.as_ref().map_or(u32::MAX, |u| u.uid);
    let running = index_file(uid, &e.record.spec.id, "lock").is_some_and(|l| held(&l));
    let (state, detail) = derive(&e.record, e.outcome.as_ref(), e.cancelled, running);
    let log_bytes = std::fs::metadata(e.dir.join("log")).map(|m| m.len()).unwrap_or(0);
    Status {
        id: e.record.spec.id.clone(),
        state,
        record: e.record,
        outcome: e.outcome,
        delivery: None,
        quiet_ms: None,
        log_bytes,
        detail,
        auth: None,
    }
}

fn find_foreign(id: &str) -> Option<IndexEntry> {
    foreign().into_iter().find(|e| e.record.spec.id == id)
}

fn dir(id: &str) -> PathBuf {
    root().join(id)
}

pub fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 96
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.');
    if !ok {
        bail!("job id {id:?} must be 1-96 chars of [A-Za-z0-9._-]");
    }
    Ok(())
}

pub fn boot_time() -> u64 {
    sysinfo::System::boot_time()
}

fn host_name() -> String {
    let h = sysinfo::System::host_name().unwrap_or_default();
    h.split('.').next().unwrap_or(&h).to_ascii_lowercase()
}

/// A fresh id from the command and the clock, for callers that do not name
/// their job. Callers that may retry should pass their own stable id.
pub fn new_id(cmd: &[String]) -> String {
    let word = cmd
        .first()
        .map(|c| Path::new(c).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default())
        .unwrap_or_default();
    let word: String = word.chars().filter(|c| c.is_ascii_alphanumeric()).take(16).collect();
    let ts = jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S");
    format!("{}-{ts}-{:04x}", if word.is_empty() { "job" } else { &word }, std::process::id() & 0xffff)
}

fn take_lock(path: &Path) -> Result<Option<File>> {
    paths::flock(path, false).with_context(|| format!("locking {}", path.display()))
}

/// Non-blocking exclusive flock. `Ok(false)` when someone else holds it.
fn try_flock(file: &File) -> Result<bool> {
    let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(false) } else { Err(err.into()) }
}

/// True when some live process holds the flock on `path`. Read-only, so it
/// also answers for another account's lock it cannot write.
fn held(path: &Path) -> bool {
    match File::open(path) {
        Ok(f) => !try_flock(&f).unwrap_or(true),
        Err(_) => false,
    }
}

fn lock_file_for(name: &str) -> PathBuf {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(name.as_bytes());
    let hex: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    paths::machine("locks").join(format!("{hex}.lock"))
}

/// Where this account notes that it holds `lock`: `<lock>.<uid>.owner`,
/// its own file, since a sticky dir lets nobody else's be rewritten.
fn owner_note(lock: &Path) -> PathBuf {
    lock.with_extension(format!("{}.owner", crate::users::uid()))
}

/// The newest holder note for `lock`, from a file owned by the account its
/// name gives.
fn holder(lock: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let stem = lock.file_stem()?.to_str()?;
    std::fs::read_dir(lock.parent()?)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_str()?.to_string();
            let uid: u32 = n.strip_prefix(stem)?.strip_prefix('.')?.strip_suffix(".owner")?.parse().ok()?;
            let m = std::fs::symlink_metadata(e.path()).ok()?;
            (m.is_file() && m.uid() == uid).then(|| (m.mtime(), e.path()))
        })
        .max()
        .and_then(|(_, p)| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
}

/// Who holds a named resource lock right now, if anyone.
pub fn lock_holder(name: &str) -> Option<String> {
    let path = lock_file_for(name);
    if !held(&path) {
        return None;
    }
    holder(&path)
}

/// Records the job and detaches a supervisor. Starting an id that already
/// exists returns its current status instead of running it twice, so a
/// caller whose reply was lost can simply start again.
pub fn start(mut spec: Spec, exe: &Path) -> Result<Status> {
    if spec.id.is_empty() {
        spec.id = new_id(&spec.cmd);
    }
    validate_id(&spec.id)?;
    if spec.cmd.is_empty() {
        bail!("no command given");
    }
    let d = dir(&spec.id);
    std::fs::create_dir_all(root())?;
    // create_dir is the atomic claim: two concurrent starts of one id cannot
    // both get here.
    match std::fs::create_dir(&d) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return status(&spec.id),
        Err(e) => return Err(e).with_context(|| format!("creating {}", d.display())),
    }
    if spec.owner.is_empty() {
        spec.owner = format!("{}@{}", std::env::var("USER").unwrap_or_default(), host_name());
    }
    let record = Record {
        spec: spec.clone(),
        host: host_name(),
        created: paths::now_ms(),
        boot: boot_time(),
        supervisor_pid: None,
        pid: None,
        pid_ident: None,
        started: None,
        user: Some(crate::users::current()),
    };
    paths::write_json(&d.join("job.json"), &record)?;
    publish(&record, None);
    let log = OpenOptions::new().create(true).append(true).open(d.join("log"))?;
    let mut cmd = Command::new(exe);
    cmd.args(["job", "__supervise", &spec.id]).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // A new session: the supervisor survives the ssh connection or terminal
    // that started it, and never receives that terminal's SIGHUP.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("spawning supervisor")?;
    // Reap the intermediate process so it does not linger as a zombie while
    // this caller keeps running (`serve`). The supervisor itself stays up.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    // Bounded: the supervisor takes its lock within milliseconds. Past this
    // the status says `starting`, which callers treat as running.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let s = status(&spec.id)?;
        if s.state != State::Starting || Instant::now() >= deadline {
            return Ok(s);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Runs inside the detached supervisor process.
pub fn supervise(id: &str) -> Result<()> {
    validate_id(id)?;
    let d = dir(id);
    let Some(lock) = take_lock(&d.join("lock"))? else { bail!("job {id} already has a supervisor") };
    let mut record: Record = paths::read_json(&d.join("job.json")).context("reading job.json")?;
    record.supervisor_pid = Some(std::process::id());
    paths::write_json(&d.join("job.json"), &record)?;
    // The shared twin of the job lock, for accounts that cannot read `d`.
    let shared_lock = match index_file(crate::users::uid(), id, "lock") {
        Some(p) => take_lock(&p)?,
        None => None,
    };
    publish(&record, None);

    let finish = |outcome: Outcome| -> Result<()> {
        paths::write_json(&d.join("result.json"), &outcome)?;
        if let Some(r) = paths::read_json::<Record>(&d.join("job.json")) {
            publish(&r, Some(&outcome));
        }
        if let Some(url) = &record.spec.notify {
            deliver(id, url);
        }
        Ok(())
    };

    // Resource locks are held by this process and inherited by the child,
    // like the job lock.
    let mut held_locks = Vec::new();
    for name in &record.spec.locks {
        let path = lock_file_for(name);
        let Some(f) = take_lock(&path)? else {
            return finish(Outcome {
                code: None,
                signal: None,
                finished: paths::now_ms(),
                error: Some(format!("lock {name:?} is held by {}", holder(&path).unwrap_or_default())),
            });
        };
        let account = record.user.clone().unwrap_or_else(crate::users::current);
        let holder = format!("{id} ({}, account {} uid {})", record.spec.owner, account.name, account.uid);
        paths::write_atomic(&owner_note(&path), holder.as_bytes())?;
        held_locks.push(f);
    }

    let log = OpenOptions::new().create(true).append(true).open(d.join("log"))?;
    let mut cmd = Command::new(&record.spec.cmd[0]);
    cmd.args(&record.spec.cmd[1..]).envs(&record.spec.env).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // Nobody can answer a prompt here, so git and ssh should fail at once
    // rather than wait on a terminal or an askpass window.
    for (k, v) in [("GIT_TERMINAL_PROMPT", "0"), ("SSH_ASKPASS_REQUIRE", "never")] {
        if std::env::var_os(k).is_none() && !record.spec.env.contains_key(k) {
            cmd.env(k, v);
        }
    }
    if let Some(cwd) = &record.spec.cwd {
        cmd.current_dir(cwd);
    }
    // Own process group, so cancel reaches the compiler's children too.
    cmd.process_group(0);
    let fds: Vec<i32> = std::iter::once(lock.as_raw_fd())
        .chain(shared_lock.iter().map(|f| f.as_raw_fd()))
        .chain(held_locks.iter().map(|f| f.as_raw_fd()))
        .collect();
    unsafe {
        cmd.pre_exec(move || {
            for fd in &fds {
                let flags = libc::fcntl(*fd, libc::F_GETFD);
                if flags == -1 || libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return finish(Outcome {
                code: None,
                signal: None,
                finished: paths::now_ms(),
                error: Some(format!("could not start {}: {e}", record.spec.cmd[0])),
            });
        }
    };
    record.pid = Some(child.id());
    record.pid_ident = crate::procs::ident(child.id()).ok().flatten();
    record.started = Some(paths::now_ms());
    paths::write_json(&d.join("job.json"), &record)?;
    publish(&record, None);
    let status = child.wait()?;
    use std::os::unix::process::ExitStatusExt;
    finish(Outcome { code: status.code(), signal: status.signal(), finished: paths::now_ms(), error: None })
}

/// Posts the job's final status to `url`, a few times with backoff.
/// Attempts and the outcome are recorded so `reconcile` can resume later.
pub fn deliver(id: &str, url: &str) {
    let path = dir(id).join("notify.json");
    let mut d: Delivery = paths::read_json(&path).unwrap_or_else(|| Delivery { url: url.into(), ..Default::default() });
    if d.delivered.is_some() {
        return;
    }
    let Ok(st) = status(id) else { return };
    let tail = tail(id, 40).unwrap_or_default();
    let body = serde_json::json!({
        "event": "meshtop.job.finished",
        "id": id,
        "host": st.record.host,
        "state": st.state,
        "code": st.outcome.as_ref().and_then(|o| o.code),
        "error": st.outcome.as_ref().and_then(|o| o.error.clone()),
        "owner": st.record.spec.owner,
        "cmd": st.record.spec.cmd.join(" "),
        "tail": tail,
        "ack": format!("meshtop job ack {id}"),
    });
    let agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(15))).build().new_agent();
    for wait in [0u64, 2, 10] {
        std::thread::sleep(Duration::from_secs(wait));
        d.attempts += 1;
        match agent.post(url).send_json(&body) {
            Ok(_) => {
                d.delivered = Some(paths::now_ms());
                d.last_error = None;
                break;
            }
            Err(e) => d.last_error = Some(e.to_string()),
        }
    }
    let _ = paths::write_json(&path, &d);
}

pub fn ack(id: &str) -> Result<Delivery> {
    validate_id(id)?;
    let path = dir(id).join("notify.json");
    let mut d: Delivery = paths::read_json(&path).unwrap_or_default();
    d.acked.get_or_insert(paths::now_ms());
    paths::write_json(&path, &d)?;
    Ok(d)
}

fn modified_ms(path: &Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// A job's state from what is on disk and whether its lock is held.
fn derive(record: &Record, outcome: Option<&Outcome>, cancelled: bool, running: bool) -> (State, Option<String>) {
    let state = match outcome {
        Some(o) if o.error.as_deref().is_some_and(|e| e.starts_with("lock ")) => State::Blocked,
        Some(o) if o.error.is_some() => State::Failed,
        Some(_) if cancelled => State::Cancelled,
        Some(o) if o.code == Some(0) => State::Succeeded,
        Some(_) => State::Failed,
        None if running => State::Running,
        None if record.supervisor_pid.is_none() && paths::now_ms().saturating_sub(record.created) < 10_000 => {
            State::Starting
        }
        None if record.boot != boot_time() => {
            return (State::Lost, Some("the host rebooted while the job ran; its outcome is unknown".into()));
        }
        None => {
            return (
                State::Lost,
                Some("supervisor and command are gone without a result; the outcome is unknown".into()),
            );
        }
    };
    (state, outcome.and_then(|o| o.error.clone()))
}

pub fn status(id: &str) -> Result<Status> {
    validate_id(id)?;
    let d = dir(id);
    let Some(record) = paths::read_json::<Record>(&d.join("job.json")) else {
        return find_foreign(id).map(foreign_status).with_context(|| format!("no job {id} on {}", host_name()));
    };
    let outcome: Option<Outcome> = paths::read_json(&d.join("result.json"));
    let delivery: Option<Delivery> = paths::read_json(&d.join("notify.json"));
    let cancelled = d.join("cancelled").exists();
    let log = d.join("log");
    let log_bytes = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
    let (state, mut detail) = derive(&record, outcome.as_ref(), cancelled, held(&d.join("lock")));
    let quiet_ms = match state {
        State::Running => modified_ms(&log).map(|m| paths::now_ms().saturating_sub(m)),
        _ => None,
    };
    let auth = match state {
        State::Failed if outcome.as_ref().is_some_and(|o| o.error.is_none()) => auth_evidence(id),
        State::Running if quiet_ms.is_some_and(|q| q >= DIALOG_QUIET_MS) => {
            auth_dialog_since(record.started.unwrap_or(record.created) / 1000).map(|secs| {
                format!("silent since SecurityAgent, which draws macOS authorization dialogs, started {secs}s ago; nothing answers it on a headless mac")
            })
        }
        _ => None,
    };
    if let Some(a) = &auth
        && detail.is_none()
    {
        detail = Some(format!("needs authorization: {a}"));
    }
    Ok(Status { id: id.into(), state, record, outcome, delivery, quiet_ms, log_bytes, detail, auth })
}

/// The last line in a failed job's tail that shows a refused authorization.
fn auth_evidence(id: &str) -> Option<String> {
    let t = tail(id, 40).ok()?;
    t.lines().rev().map(str::trim).find(|l| AUTH_SIGNS.iter().any(|s| l.contains(s))).map(String::from)
}

/// Seconds SecurityAgent has been up, when it started after `since` (epoch
/// seconds). macOS launches it to draw authorization and keychain dialogs.
#[cfg(target_os = "macos")]
fn auth_dialog_since(since: u64) -> Option<u64> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let now = paths::now_ms() / 1000;
    sys.processes()
        .values()
        .filter(|p| p.name() == "SecurityAgent" && p.start_time() >= since)
        .map(|p| now.saturating_sub(p.start_time()))
        .max()
}

#[cfg(not(target_os = "macos"))]
fn auth_dialog_since(_since: u64) -> Option<u64> {
    None
}

/// This account's jobs only.
pub fn list_own() -> Vec<Status> {
    std::fs::read_dir(root())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("job.json").is_file())
        .filter_map(|e| status(&e.file_name().to_string_lossy()).ok())
        .collect()
}

/// This account's jobs, and with a shared state dir every other account's.
pub fn list() -> Vec<Status> {
    let mut out = list_own();
    out.extend(foreign().into_iter().map(foreign_status));
    out.sort_by_key(|s| std::cmp::Reverse(s.record.created));
    out
}

fn log_path(id: &str) -> Result<PathBuf> {
    validate_id(id)?;
    Ok(match (dir(id).join("job.json").is_file(), find_foreign(id)) {
        (false, Some(e)) => e.dir.join("log"),
        _ => dir(id).join("log"),
    })
}

/// The last `lines` lines of the log, read from the end so a huge build log
/// costs no more than its tail.
pub fn tail(id: &str, lines: usize) -> Result<String> {
    let path = log_path(id)?;
    let mut f = File::open(&path).with_context(|| format!("reading {}", path.display()))?;
    let len = f.metadata()?.len();
    let want = (lines as u64 * 400).max(4096).min(len);
    f.seek(SeekFrom::Start(len - want))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let all: Vec<&str> = text.lines().collect();
    Ok(all[all.len().saturating_sub(lines)..].join("\n"))
}

/// The last `lines` lines of the log, then every line appended after them,
/// until the job finishes, `stop` is set or `emit` returns false. Returns
/// the job's status at that point.
pub fn follow(
    id: &str,
    lines: usize,
    stop: &std::sync::atomic::AtomicBool,
    emit: &mut dyn FnMut(&str) -> bool,
) -> Result<Status> {
    use std::sync::atomic::Ordering;
    let path = log_path(id)?;
    let mut status = status(id)?;
    let mut file: Option<File> = None;
    let mut pos = 0u64;
    let mut partial: Vec<u8> = Vec::new();
    let mut checked = Instant::now();
    loop {
        if file.is_none()
            && let Ok(mut f) = File::open(&path)
        {
            pos = f.metadata()?.len();
            let want = (lines as u64 * 400).max(4096).min(pos);
            f.seek(SeekFrom::Start(pos - want))?;
            let mut buf = Vec::new();
            (&mut f).take(want).read_to_end(&mut buf)?;
            let mut segs: Vec<&[u8]> = buf.split(|b| *b == b'\n').collect();
            // What follows the last newline is a line still being written.
            partial = segs.pop().unwrap_or_default().to_vec();
            // Reading from mid-file cuts the first line short.
            let whole = &segs[usize::from(pos > want).min(segs.len())..];
            for l in &whole[whole.len().saturating_sub(lines)..] {
                if !emit(String::from_utf8_lossy(l).trim_end_matches('\r')) {
                    return Ok(status);
                }
            }
            file = Some(f);
        }
        let done = status.finished();
        if let Some(f) = file.as_mut() {
            f.seek(SeekFrom::Start(pos))?;
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)?;
            pos += buf.len() as u64;
            partial.extend_from_slice(&buf);
            while let Some(i) = partial.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = partial.drain(..=i).collect();
                if !emit(String::from_utf8_lossy(&line[..i]).trim_end_matches('\r')) {
                    return Ok(status);
                }
            }
        }
        if done || stop.load(Ordering::Relaxed) {
            if !partial.is_empty() {
                emit(&String::from_utf8_lossy(&partial));
            }
            return Ok(status);
        }
        std::thread::sleep(Duration::from_millis(250));
        // Status costs more than a read; the log is read once more after the
        // job is seen finished, so no line written before the end is lost.
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            status = self::status(id)?;
        }
    }
}

/// Polls until the job finishes or `timeout` passes. The deadline only
/// bounds this wait; the job keeps running either way.
pub fn wait(id: &str, timeout: Duration) -> Result<Status> {
    let deadline = Instant::now() + timeout;
    loop {
        let s = status(id)?;
        // A job stuck behind a dialog keeps running; the caller decides.
        if s.finished() || s.auth.is_some() || Instant::now() >= deadline {
            return Ok(s);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// SIGTERM to the job's process group; the supervisor then records the exit.
/// Another account's job can only be cancelled by root, which runs the
/// cancel as that account against its own job record, never the index.
pub fn cancel(id: &str) -> Result<Status> {
    let s = status(id)?;
    if s.finished() {
        return Ok(s);
    }
    let d = dir(id);
    if !d.join("job.json").is_file() {
        let owner = s.record.user.clone().context("job has no account")?;
        if !crate::users::is_root() {
            bail!("job {id} belongs to {}; only {0} or root can cancel it", owner.name);
        }
        let out = Command::new("sudo")
            .args(["-n", "-H", "-u", &owner.name, "--"])
            .arg(std::env::current_exe()?)
            .args(["job", "cancel", id])
            .stdin(Stdio::null())
            .output()
            .context("running cancel as the account")?;
        if !out.status.success() {
            bail!("cancel as {}: {}", owner.name, String::from_utf8_lossy(&out.stderr).trim());
        }
        return status(id);
    }
    let Some(pid) = s.record.pid else { bail!("job {id} has no command pid yet") };
    if s.record.boot != boot_time() {
        bail!("job {id} is from an earlier boot");
    }
    let ours = match s.record.pid_ident {
        Some(ident) => crate::procs::ident(pid).ok().flatten() == Some(ident),
        // Started by an older meshtop: the command is the live supervisor's child.
        None => {
            let ps = crate::procs::table();
            let row = |p: u32| ps.iter().find(|r| r.pid == p);
            s.record.supervisor_pid.is_some_and(|sup| {
                row(sup).is_some_and(|r| r.name.starts_with("meshtop")) && row(pid).is_some_and(|r| r.ppid == sup)
            })
        }
    };
    if !ours {
        bail!("pid {pid} is no longer job {id}'s command");
    }
    std::fs::write(d.join("cancelled"), b"")?;
    if unsafe { libc::kill(-(pid as i32), libc::SIGTERM) } != 0 {
        return Err(std::io::Error::last_os_error()).context("signalling the job");
    }
    wait(id, Duration::from_secs(5))
}

/// Retries undelivered notifications of finished jobs. Run by `serve` on a
/// timer and safe to run by hand.
pub fn reconcile() -> Vec<String> {
    let mut done = Vec::new();
    for s in list_own() {
        let Some(url) = s.record.spec.notify.clone() else { continue };
        if !s.finished() {
            continue;
        }
        if s.delivery.as_ref().is_some_and(|d| d.delivered.is_some() || d.attempts >= 12) {
            continue;
        }
        deliver(&s.id, &url);
        done.push(s.id);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TEST_ENV as ENV;

    fn with_state<T>(f: impl FnOnce() -> T) -> T {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("meshtop-jobs-{}-{}", std::process::id(), paths::now_ms()));
        unsafe { std::env::set_var("MESHTOP_STATE", &dir) };
        unsafe { std::env::set_var("MESHTOP_SHARED", "") };
        let out = f();
        unsafe { std::env::remove_var("MESHTOP_STATE") };
        unsafe { std::env::remove_var("MESHTOP_SHARED") };
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    /// Runs the supervisor on a thread, standing in for the detached process.
    fn run(spec: Spec) -> std::thread::JoinHandle<Result<()>> {
        let d = dir(&spec.id);
        std::fs::create_dir_all(&d).unwrap();
        let record = Record {
            spec: spec.clone(),
            host: host_name(),
            created: paths::now_ms(),
            boot: boot_time(),
            supervisor_pid: None,
            pid: None,
            pid_ident: None,
            started: None,
            user: None,
        };
        paths::write_json(&d.join("job.json"), &record).unwrap();
        let id = spec.id.clone();
        std::thread::spawn(move || supervise(&id))
    }

    #[test]
    fn exit_before_anyone_waits_is_still_reported() {
        with_state(|| {
            run(Spec { id: "fast".into(), cmd: sh("echo built; exit 3"), ..Default::default() })
                .join()
                .unwrap()
                .unwrap();
            let s = wait("fast", Duration::from_secs(1)).unwrap();
            assert_eq!(s.state, State::Failed);
            assert_eq!(s.outcome.unwrap().code, Some(3));
            assert_eq!(tail("fast", 5).unwrap(), "built");
        })
    }

    #[test]
    fn refused_authorization_is_named_and_success_never_is() {
        with_state(|| {
            run(Spec {
                id: "sudo".into(),
                cmd: sh("echo building; echo 'sudo: a password is required' >&2; exit 1"),
                ..Default::default()
            })
            .join()
            .unwrap()
            .unwrap();
            let s = wait("sudo", Duration::from_secs(1)).unwrap();
            assert_eq!(s.state, State::Failed);
            assert_eq!(s.auth.as_deref(), Some("sudo: a password is required"));
            run(Spec { id: "plain".into(), cmd: sh("echo 'error: linker failed'; exit 1"), ..Default::default() })
                .join()
                .unwrap()
                .unwrap();
            assert_eq!(wait("plain", Duration::from_secs(1)).unwrap().auth, None);
            run(Spec {
                id: "ok".into(),
                cmd: sh("echo 'Operation not permitted, ignored'; exit 0"),
                ..Default::default()
            })
            .join()
            .unwrap()
            .unwrap();
            assert_eq!(wait("ok", Duration::from_secs(1)).unwrap().auth, None);
        })
    }

    #[test]
    fn second_writer_on_a_lock_is_blocked_not_run() {
        with_state(|| {
            // `a` holds the lock until the test lets it go, however slow the machine.
            let go = paths::state().join("go");
            let hold = format!("while [ ! -e '{}' ]; do sleep 0.05; done", go.display());
            let first =
                run(Spec { id: "a".into(), cmd: sh(&hold), locks: vec!["~/repo".into()], ..Default::default() });
            let deadline = Instant::now() + Duration::from_secs(20);
            while lock_holder("~/repo").is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            run(Spec { id: "b".into(), cmd: sh("touch ran"), locks: vec!["~/repo".into()], ..Default::default() })
                .join()
                .unwrap()
                .unwrap();
            let b = status("b").unwrap();
            assert_eq!(b.state, State::Blocked, "{b:?}");
            assert!(b.detail.unwrap().contains("a ("));
            std::fs::write(&go, "").unwrap();
            first.join().unwrap().unwrap();
            assert_eq!(status("a").unwrap().state, State::Succeeded);
        })
    }

    #[test]
    fn no_result_and_no_holder_is_lost_not_failed() {
        with_state(|| {
            let d = dir("gone");
            std::fs::create_dir_all(&d).unwrap();
            let record = Record {
                spec: Spec { id: "gone".into(), cmd: sh("true"), ..Default::default() },
                host: host_name(),
                created: paths::now_ms() - 60_000,
                boot: boot_time(),
                supervisor_pid: Some(1),
                pid: Some(1),
                pid_ident: None,
                started: Some(paths::now_ms() - 60_000),
                user: None,
            };
            paths::write_json(&d.join("job.json"), &record).unwrap();
            let s = status("gone").unwrap();
            assert_eq!(s.state, State::Lost);
            assert!(s.outcome.is_none());
        })
    }

    fn with_shared<T>(f: impl FnOnce(&Path) -> T) -> T {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("meshtop-shared-{}-{}", std::process::id(), paths::now_ms()));
        unsafe { std::env::set_var("MESHTOP_STATE", dir.join("state")) };
        unsafe { std::env::set_var("MESHTOP_SHARED", dir.join("shared")) };
        use std::os::unix::fs::PermissionsExt;
        for d in paths::SHARED_DIRS {
            std::fs::create_dir_all(dir.join("shared").join(d)).unwrap();
            std::fs::set_permissions(dir.join("shared").join(d), std::fs::Permissions::from_mode(0o1777)).unwrap();
        }
        std::fs::set_permissions(dir.join("shared"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(paths::shared().is_some());
        let out = f(&dir.join("shared"));
        unsafe { std::env::remove_var("MESHTOP_STATE") };
        unsafe { std::env::remove_var("MESHTOP_SHARED") };
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn shared_dir_publishes_job_status_and_holds_resource_locks_for_every_account() {
        use std::os::unix::fs::PermissionsExt;
        with_shared(|shared| {
            let env = std::collections::BTreeMap::from([("API_TOKEN".to_string(), "hunter2".to_string())]);
            let spec =
                Spec { id: "mine".into(), cmd: sh("exit 0"), locks: vec!["~/repo".into()], env, ..Default::default() };
            run(spec).join().unwrap().unwrap();
            let uid = crate::users::uid();
            let path = shared.join(format!("jobs/{uid}.mine.json"));
            let text = std::fs::read_to_string(&path).unwrap();
            for private in ["hunter2", "API_TOKEN", "exit 0", "~/repo", "/bin/sh"] {
                assert!(!text.contains(private), "{private} published: {text}");
            }
            let entry: IndexEntry = paths::read_json(&path).unwrap();
            assert_eq!(entry.outcome.unwrap().code, Some(0));
            let lock = std::fs::read_dir(shared.join("locks"))
                .unwrap()
                .flatten()
                .find(|e| e.path().extension().is_some_and(|x| x == "lock"))
                .unwrap();
            assert_eq!(lock.metadata().unwrap().permissions().mode() & 0o777, 0o644);
            assert!(list().iter().any(|s| s.id == "mine" && s.state == State::Succeeded));
        })
    }

    #[test]
    fn index_entries_whose_file_owner_differs_are_ignored() {
        with_shared(|shared| {
            // This account forges a running job for uid 4242, pointing root's
            // cancel at pid 1. The file is not 4242's, so it is not a job.
            let ana = crate::users::User { name: "ana".into(), uid: 4242 };
            let record = Record {
                spec: Spec { id: "theirs".into(), ..Default::default() },
                host: host_name(),
                created: paths::now_ms() - 60_000,
                boot: boot_time(),
                supervisor_pid: Some(1),
                pid: Some(1),
                pid_ident: None,
                started: Some(paths::now_ms() - 60_000),
                user: Some(ana),
            };
            let entry =
                IndexEntry { record, dir: PathBuf::from("/nonexistent/theirs"), outcome: None, cancelled: false };
            paths::write_json(&shared.join("jobs/4242.theirs.json"), &entry).unwrap();
            let _held = take_lock(&shared.join("jobs/4242.theirs.lock")).unwrap().unwrap();
            assert!(foreign().is_empty());
            assert!(status("theirs").is_err());
            assert!(cancel("theirs").is_err());
        })
    }

    #[test]
    fn spawn_failure_publishes_no_error_text() {
        with_shared(|shared| {
            let spec = Spec { id: "nope".into(), cmd: vec!["/secret/path/tool".into()], ..Default::default() };
            run(spec).join().unwrap().unwrap();
            let text = std::fs::read_to_string(shared.join(format!("jobs/{}.nope.json", crate::users::uid()))).unwrap();
            assert!(!text.contains("/secret/path"), "{text}");
            assert_eq!(status("nope").unwrap().state, State::Failed);
        })
    }

    #[test]
    fn job_from_before_process_identities_is_cancelled_through_its_supervisor() {
        with_state(|| {
            let d = dir("old");
            std::fs::create_dir_all(&d).unwrap();
            let mut child = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
            let lock = take_lock(&d.join("lock")).unwrap().unwrap();
            let record = Record {
                spec: Spec { id: "old".into(), cmd: sh("sleep 30"), ..Default::default() },
                host: host_name(),
                created: paths::now_ms(),
                boot: boot_time(),
                supervisor_pid: Some(std::process::id()),
                pid: Some(child.id()),
                pid_ident: None,
                started: Some(paths::now_ms()),
                user: None,
            };
            paths::write_json(&d.join("job.json"), &record).unwrap();
            let reaper = std::thread::spawn(move || child.wait());
            let _ = cancel("old");
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(reaper.join().unwrap().unwrap().signal(), Some(libc::SIGTERM));
            drop(lock);
            // A pid whose parent is not the supervisor is not signalled.
            let mut other = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
            let r = Record { supervisor_pid: Some(1), pid: Some(other.id()), ..record };
            paths::write_json(&d.join("job.json"), &r).unwrap();
            let _held = take_lock(&d.join("lock")).unwrap().unwrap();
            assert!(cancel("old").is_err());
            assert!(other.try_wait().unwrap().is_none());
            other.kill().unwrap();
            other.wait().unwrap();
        })
    }

    #[test]
    fn records_from_before_accounts_still_load() {
        let r: Record = serde_json::from_str(
            r#"{"id":"x","cmd":["true"],"cwd":null,"owner":"kyan@mac","notify":null,"host":"mac","created":1,"boot":2,"supervisor_pid":null,"pid":null,"started":null}"#,
        )
        .unwrap();
        assert!(r.user.is_none());
    }

    #[test]
    fn rejects_ids_that_escape_the_jobs_dir() {
        assert!(validate_id("../x").is_err());
        assert!(validate_id(".hidden").is_err());
        assert!(validate_id("nix-build_g815.1").is_ok());
    }
}
