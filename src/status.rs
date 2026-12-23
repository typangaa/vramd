//! The JSON answered by `GET /v1/status`, used by the CLI, dashboard and metrics.

use serde::{Deserialize, Serialize};

use crate::policy::Score;
use crate::probe::GpuInfo;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub gpus: Vec<GpuInfo>,
    pub ram_total_mib: u64,
    pub ram_available_mib: u64,
    pub cpus: u32,
    pub cpus_reserved: u32,
    pub jobs: Vec<Job>,
    pub services: Vec<ServiceStatus>,
    /// Set when the machine could not be probed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub name: String,
    /// "run", "submit" or "hold".
    pub kind: String,
    pub class: String,
    /// "queued", "running", "stopping", "done" or "failed".
    pub state: String,
    pub gpus: Vec<u32>,
    pub vram_mib: u64,
    pub ram_mib: u64,
    pub cpus: u32,
    /// Why it waits, or how it ended.
    pub detail: String,
    pub age_s: u64,
    pub log: Option<String>,
}

/// `GET /v1/jobs/{id}/why`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Why {
    pub id: u64,
    pub state: String,
    pub detail: String,
    /// While it is queued.
    pub score: Option<Score>,
    /// Seconds until a reserved start.
    pub starts_in_s: Option<u64>,
    pub time_limit_s: Option<u64>,
    /// Used in the quota window, and the limit (0: none).
    pub card_hours: (f64, f64),
}

/// One line of `GET /v1/history`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Past {
    /// Its `state` may also be "cancelled" or "timeout".
    #[serde(flatten)]
    pub job: Job,
    pub uid: u32,
    pub user: String,
    /// Unix seconds.
    pub created: u64,
    pub started: Option<u64>,
    pub ended: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    /// "stopped", "starting", "running", "draining" or "stopping".
    pub state: String,
    pub gpus: Vec<u32>,
    pub vram_mib: u64,
    /// What it holds now; below `vram_mib` when shrunk, 0 when stopped.
    #[serde(default)]
    pub current_mib: u64,
    pub in_flight: usize,
    pub waiting: usize,
    pub listen: String,
    pub detail: String,
}
