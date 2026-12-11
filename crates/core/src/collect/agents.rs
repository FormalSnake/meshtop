use std::collections::HashMap;
use std::path::{Path, PathBuf};
use sysinfo::System;

use crate::model::Agent;

/// Process names of the coding agents meshtop recognises.
pub const AGENT_NAMES: &[&str] =
    &["claude", "codex", "opencode", "gemini", "amp", "droid", "cursor-agent", "kimi", "qwen"];

struct Found<'a> {
    kind: &'a str,
    cpu: f32,
    mem: u64,
    pid: u32,
    uid: Option<u32>,
    started: u64,
}

/// Coding agents on this machine, by process name and working directory.
/// "working" means it is using CPU right now.
pub fn read(sys: &System, names: &HashMap<u32, String>) -> Vec<Agent> {
    let mut by_cwd: HashMap<PathBuf, Vec<Found>> = HashMap::new();
    for p in sys.processes().values() {
        if p.thread_kind().is_some() {
            continue;
        }
        let name = p.name().to_str().unwrap_or_default();
        let Some(kind) = AGENT_NAMES.iter().find(|n| **n == name) else { continue };
        let cwd = p.cwd().map(Path::to_path_buf).unwrap_or_default();
        let uid = p.user_id().map(|u| **u);
        by_cwd.entry(cwd).or_default().push(Found {
            kind,
            cpu: p.cpu_usage(),
            mem: p.memory(),
            pid: p.pid().as_u32(),
            uid,
            started: p.start_time() * 1000,
        });
    }
    for procs in by_cwd.values_mut() {
        procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
    }
    let user = |uid: Option<u32>| uid.map(|u| names.get(&u).cloned().unwrap_or_else(|| crate::users::name_of(u)));

    let mut agents = Vec::new();
    for (cwd, procs) in by_cwd {
        for f in procs {
            agents.push(Agent {
                kind: f.kind.into(),
                status: if f.cpu >= 2.0 { "working" } else { "idle" }.into(),
                cwd: cwd.to_string_lossy().into(),
                cpu: f.cpu,
                mem: f.mem,
                pid: Some(f.pid),
                user: user(f.uid),
                uid: f.uid,
                started: Some(f.started),
            });
        }
    }
    agents
}
