use std::net::IpAddr;

use serde::{Deserialize, Serialize};

/// One reading of a machine, written by `meshtop agent` as a JSON line.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub arch: String,
    pub cpu_brand: String,
    pub uptime: u64,
    /// Unix time in milliseconds.
    pub time: u64,

    pub cpu: f32,
    pub cores: Vec<f32>,
    pub load: [f64; 3],
    pub mem_used: u64,
    pub mem_total: u64,
    pub swap_used: u64,
    pub swap_total: u64,

    /// Bytes per second, summed over physical interfaces.
    pub rx: u64,
    pub tx: u64,
    pub ifaces: Vec<Iface>,
    pub addrs: Vec<IpAddr>,

    pub disks: Vec<Disk>,
    pub temps: Vec<Temp>,
    pub gpus: Vec<Gpu>,
    pub battery: Option<Battery>,

    pub process_count: usize,
    pub procs: Vec<Proc>,
    pub activity: Vec<Activity>,
    pub agents: Vec<Agent>,
    pub conns: Vec<Conn>,

    /// The fields below come with every slow sample (every 10s) and are
    /// `None` in between and from agents that predate them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logins: Option<Vec<crate::who::Login>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<Vec<Listener>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<Vec<crate::jobs::Brief>>,
    /// `meshtop desktop stream` can serve this machine's screen as video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
}

/// A remote desktop server listening on this machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listener {
    /// vnc or rdp.
    pub protocol: String,
    pub port: u16,
    /// Bound to loopback only, so it is reachable through an ssh tunnel alone.
    pub loopback_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Iface {
    pub name: String,
    pub rx: u64,
    pub tx: u64,
    pub addrs: Vec<IpAddr>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Disk {
    pub mount: String,
    pub fs: String,
    pub used: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Temp {
    pub label: String,
    pub celsius: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gpu {
    pub name: String,
    pub util: f32,
    pub mem_used: Option<u64>,
    pub mem_total: Option<u64>,
    pub celsius: Option<f32>,
    pub watts: Option<f32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Battery {
    pub percent: f32,
    pub charging: bool,
    pub ac: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    pub user: String,
    #[serde(default)]
    pub uid: Option<u32>,
    pub cpu: f32,
    pub mem: u64,
    pub cmd: String,
}

/// A count of processes matching one activity rule, e.g. `claude ×4`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Activity {
    pub label: String,
    pub count: usize,
}

/// An established TCP connection that does not stay on loopback.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Conn {
    pub local: IpAddr,
    pub local_port: u16,
    pub remote: IpAddr,
    pub remote_port: u16,
    pub process: Option<String>,
    /// Socket owner, only known on Linux.
    pub uid: Option<u32>,
}

/// A coding agent process.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Agent {
    /// claude, codex, …
    pub kind: String,
    /// idle or working.
    pub status: String,
    pub cwd: String,
    pub cpu: f32,
    pub mem: u64,
    /// The agent's process, when one was matched.
    #[serde(default)]
    pub pid: Option<u32>,
    /// The account it runs as.
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub uid: Option<u32>,
    /// Process start, Unix time in milliseconds.
    #[serde(default)]
    pub started: Option<u64>,
}
