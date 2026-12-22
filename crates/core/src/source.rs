use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::collect::Collector;
use crate::config::{Host, Rule};
use crate::hosts::{self, AgentAt, HostDef};
use crate::model::Snapshot;

const RETRY: Duration = Duration::from_secs(3);
/// How old the answer to "which OS is it in" may be before a dial.
const BOOT_MAX_AGE: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

pub enum Update {
    Snapshot(usize, Box<Snapshot>),
    Down(usize, String),
    /// The ssh destination host `n` is being sampled through from now on.
    Dialing(usize, String),
    /// Host `n` is up in the named OS, which has no meshtop to sample it.
    NoAgent(usize, String),
    /// A plan usage reading for account `n`; `None` while signed out.
    Usage(usize, Option<Result<Box<crate::usage::Usage>, String>>),
}

/// Running ssh children, killed on exit so no agent outlives the TUI.
#[derive(Clone, Default)]
pub struct Children(Arc<Mutex<Vec<Option<Child>>>>);

impl Children {
    pub fn kill_all(&self) {
        for child in self.0.lock().unwrap().iter_mut().flatten() {
            let _ = child.kill();
        }
    }
}

pub fn spawn_local(index: usize, rules: Vec<Rule>, interval: Duration, tx: Sender<Update>) {
    thread::spawn(move || {
        let mut collector = Collector::new(rules);
        let mut wait = sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;
        loop {
            thread::sleep(wait);
            wait = interval;
            if tx.send(Update::Snapshot(index, Box::new(collector.sample()))).is_err() {
                return;
            }
        }
    });
}

/// Samples `host` over ssh. With its registry entry, each dial goes to the
/// alias of the OS the host is booted in, so a dual-boot host stays sampled
/// across a reboot into its other OS.
pub fn spawn_remote(
    index: usize,
    host: Host,
    def: Option<HostDef>,
    interval: Duration,
    tx: Sender<Update>,
    children: Children,
) {
    let slot = {
        let mut list = children.0.lock().unwrap();
        list.push(None);
        list.len() - 1
    };
    thread::spawn(move || {
        loop {
            let at = match &def {
                Some(def) if def.modes.len() > 1 => hosts::agent_at(&host.name, def, BOOT_MAX_AGE, PROBE_TIMEOUT),
                _ => AgentAt::Ssh(host.destination().to_string()),
            };
            let update = match at {
                AgentAt::Ssh(dest) => {
                    if tx.send(Update::Dialing(index, dest.clone())).is_err() {
                        return;
                    }
                    Update::Down(
                        index,
                        match run_remote(index, &host, &dest, interval, &tx, &children, slot) {
                            Ok(reason) => reason,
                            Err(e) => e.to_string(),
                        },
                    )
                }
                AgentAt::NoAgent(os) => Update::NoAgent(index, os),
                AgentAt::Down(reason) => Update::Down(index, reason),
            };
            if tx.send(update).is_err() {
                return;
            }
            thread::sleep(RETRY);
        }
    });
}

fn run_remote(
    index: usize,
    host: &Host,
    dest: &str,
    interval: Duration,
    tx: &Sender<Update>,
    children: &Children,
    slot: usize,
) -> anyhow::Result<String> {
    let mut child = crate::hosts::ssh()
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=2",
            "-o",
            "LogLevel=ERROR",
            dest,
        ])
        .arg(format!("{} agent --interval {}", host.command, interval.as_secs_f64()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    children.0.lock().unwrap()[slot] = Some(child);

    let err = thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    for line in BufReader::new(stdout).lines() {
        let line = line?;
        match serde_json::from_str::<Snapshot>(&line) {
            Ok(snap) => {
                if tx.send(Update::Snapshot(index, Box::new(snap))).is_err() {
                    return Ok(String::new());
                }
            }
            Err(e) => return Ok(format!("bad agent output: {e}")),
        }
    }

    if let Some(mut child) = children.0.lock().unwrap()[slot].take() {
        let _ = child.wait();
    }
    let stderr = err.join().unwrap_or_default();
    Ok(stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("connection closed").trim().to_string())
}
