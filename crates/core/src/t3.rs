//! T3 Code thread state, read from an account's own `statev2.sqlite`, and
//! the T3 server it runs. Read-only: nothing here writes to T3.
//!
//! A thread is live while a run is queued or running, a request waits on
//! someone, or a finished run is not settled yet, the same phases the T3
//! desktop app shows. Settled, archived and deleted threads are over.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Working, waiting on someone, or done but not settled.
    Live,
    Settled,
    Archived,
    Deleted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub phase: Phase,
    /// Unix ms the thread entered its phase; for a live thread, its last update.
    pub since: u64,
}

impl Thread {
    pub fn over(&self) -> bool {
        self.phase != Phase::Live
    }
}

pub fn db(home: &Path) -> PathBuf {
    home.join(".t3/userdata/statev2.sqlite")
}

pub fn ms(iso: &str) -> Option<u64> {
    iso.parse::<jiff::Timestamp>().ok().map(|t| t.as_millisecond().max(0) as u64)
}

fn query(db: &Path, q: &str) -> Option<Vec<serde_json::Value>> {
    if !db.is_file() {
        return None;
    }
    let out = Command::new("sqlite3").args(["-readonly", "-json"]).arg(db).arg(q).output().ok()?;
    if !out.status.success() {
        return None;
    }
    // sqlite3 prints nothing at all for an empty result.
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Some(vec![]);
    }
    serde_json::from_slice(&out.stdout).ok()
}

const THREADS: &str = "select t.thread_id as id, t.title, t.archived_at, t.deleted_at, t.updated_at, \
     json_extract(t.payload_json, '$.settledAt') as settled_at, \
     json_extract(t.payload_json, '$.settledOverride') as override, r.status as run, \
     (select count(*) from orchestration_v2_projection_runtime_requests q where q.thread_id = t.thread_id \
       and q.status = 'pending' and q.kind != 'auth_refresh') as pending \
     from orchestration_v2_projection_threads t \
     left join orchestration_v2_projection_runs r on r.thread_id = t.thread_id \
       and r.ordinal = (select max(ordinal) from orchestration_v2_projection_runs where thread_id = t.thread_id)";

/// One thread's phase from its projection row. Pure, for tests.
pub fn phase(row: &serde_json::Value) -> Thread {
    let s = |k: &str| row.get(k).and_then(|v| v.as_str()).map(String::from);
    let at = |k: &str| s(k).as_deref().and_then(ms);
    let pending = row.get("pending").and_then(|v| v.as_u64()).unwrap_or(0) > 0;
    let override_ = s("override");
    let settled = match override_.as_deref() {
        Some("settled") => true,
        Some("unsettled") => false,
        _ => s("settled_at").is_some(),
    };
    let finished = matches!(s("run").as_deref(), Some("completed" | "failed" | "cancelled" | "interrupted"));
    let updated = at("updated_at").unwrap_or(0);
    let (phase, since) = if let Some(t) = at("deleted_at") {
        (Phase::Deleted, t)
    } else if let Some(t) = at("archived_at") {
        (Phase::Archived, t)
    } else if !pending && finished && settled {
        (Phase::Settled, at("settled_at").unwrap_or(updated))
    } else {
        (Phase::Live, updated)
    };
    Thread { id: s("id").unwrap_or_default(), title: s("title").unwrap_or_default(), phase, since }
}

/// Every thread of the T3 install under `home`, or `None` when its state
/// cannot be read (no T3, or another account's home without root).
pub fn threads(home: &Path) -> Option<HashMap<String, Thread>> {
    let rows = query(&db(home), THREADS)?;
    Some(rows.iter().map(phase).map(|t| (t.id.clone(), t)).collect())
}

/// Runs that started after `since_ms`: thread id, start and end in Unix ms.
/// A run still going has no end.
pub fn runs_since(home: &Path, since_ms: u64) -> Vec<(String, u64, Option<u64>)> {
    let since = jiff::Timestamp::from_millisecond(since_ms as i64).map(|t| t.to_string()).unwrap_or_default();
    let q = format!(
        "select thread_id, requested_at, completed_at from orchestration_v2_projection_runs where requested_at >= '{since}'"
    );
    query(&db(home), &q)
        .unwrap_or_default()
        .iter()
        .filter_map(|r| {
            let s = |k: &str| r.get(k).and_then(|v| v.as_str());
            Some((s("thread_id")?.to_string(), ms(s("requested_at")?)?, s("completed_at").and_then(ms)))
        })
        .collect()
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Server {
    pub pid: Option<u32>,
    pub port: Option<u16>,
}

/// The T3 server an account last started, from its own runtime file.
pub fn server(home: &Path) -> Option<Server> {
    crate::paths::read_json(&home.join(".t3/userdata/server-runtime.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn phases_follow_the_desktop_app() {
        let base = json!({"id": "t", "title": "x", "updated_at": "2026-11-30T11:17:29.852Z"});
        let with = |extra: serde_json::Value| {
            let mut v = base.clone();
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            phase(&v).phase
        };
        assert_eq!(with(json!({"run": "running"})), Phase::Live);
        assert_eq!(with(json!({"run": "completed"})), Phase::Live, "done but not settled waits on a person");
        assert_eq!(with(json!({"run": "completed", "settled_at": "2026-11-30T11:04:34Z"})), Phase::Settled);
        assert_eq!(
            with(json!({"run": "completed", "settled_at": "2026-11-30T11:04:34Z", "override": "unsettled"})),
            Phase::Live
        );
        assert_eq!(with(json!({"run": "failed", "settled_at": "2026-11-30T11:04:34Z", "pending": 1})), Phase::Live);
        assert_eq!(with(json!({"run": "running", "archived_at": "2026-11-30T12:00:00Z"})), Phase::Archived);
        let t = phase(&json!({"id": "t", "run": "completed", "settled_at": "2026-11-30T11:04:34Z"}));
        assert_eq!(t.since, ms("2026-11-30T11:04:34Z").unwrap());
    }
}
