use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use sysinfo::System;

use crate::model::Agent;

/// Process names of the coding agents meshtop recognises outside Herdr.
pub const AGENT_NAMES: &[&str] =
    &["claude", "codex", "opencode", "gemini", "amp", "droid", "cursor-agent", "kimi", "qwen"];

struct Found<'a> {
    kind: &'a str,
    cpu: f32,
    mem: u64,
    pid: u32,
    uid: Option<u32>,
}

#[derive(Deserialize)]
struct HerdrList {
    result: HerdrResult,
}

#[derive(Deserialize)]
struct HerdrResult {
    agents: Vec<HerdrAgent>,
}

#[derive(Deserialize)]
struct HerdrAgent {
    agent: String,
    agent_status: String,
    name: Option<String>,
    cwd: Option<String>,
    terminal_title_stripped: Option<String>,
}

/// Coding agents on this machine. Agents in a Herdr session come with their
/// state and task title from `herdr agent list`; any other agent process is
/// listed by name and working directory, with "working" meaning it is using
/// CPU right now.
pub fn read(herdr: Option<&Path>, sys: &System, names: &HashMap<u32, String>) -> Vec<Agent> {
    // Agent processes per working directory, so Herdr's entries can borrow
    // their CPU and memory and the rest are listed on their own.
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
        });
    }
    for procs in by_cwd.values_mut() {
        procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
    }
    let user = |uid: Option<u32>| uid.map(|u| names.get(&u).cloned().unwrap_or_else(|| crate::users::name_of(u)));

    let mut agents = Vec::new();
    for h in herdr.map(herdr_agents).unwrap_or_default() {
        let cwd = h.cwd.unwrap_or_default();
        let found = by_cwd
            .get_mut(Path::new(&cwd))
            .and_then(|procs| procs.iter().position(|f| f.kind == h.agent).map(|i| procs.remove(i)));
        let (cpu, mem) = found.as_ref().map(|f| (f.cpu, f.mem)).unwrap_or_default();
        let uid = found.as_ref().and_then(|f| f.uid);
        agents.push(Agent {
            kind: h.agent,
            status: h.agent_status,
            name: h.name,
            title: h.terminal_title_stripped.filter(|t| !t.is_empty()),
            cwd,
            cpu,
            mem,
            herdr: true,
            pid: found.as_ref().map(|f| f.pid),
            user: user(uid),
            uid,
        });
    }

    for (cwd, procs) in by_cwd {
        for f in procs {
            agents.push(Agent {
                kind: f.kind.into(),
                status: if f.cpu >= 2.0 { "working" } else { "idle" }.into(),
                name: None,
                title: None,
                cwd: cwd.to_string_lossy().into(),
                cpu: f.cpu,
                mem: f.mem,
                herdr: false,
                pid: Some(f.pid),
                user: user(f.uid),
                uid: f.uid,
            });
        }
    }
    agents
}

fn herdr_agents(bin: &Path) -> Vec<HerdrAgent> {
    let Ok(out) = Command::new(bin).args(["agent", "list"]).output() else { return Vec::new() };
    serde_json::from_slice::<HerdrList>(&out.stdout).map(|l| l.result.agents).unwrap_or_default()
}
