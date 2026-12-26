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
    /// Programs with GPU memory that vramd did not give them.
    #[serde(default)]
    pub outside: Vec<Outside>,
    /// Set when the machine could not be probed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outside {
    pub gpu: u32,
    pub used_mib: u64,
    /// Absent for a program of someone else.
    pub name: Option<String>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    /// Empty for a job of someone else.
    pub user: String,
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
    /// Unix seconds; only for a queued job whose start can be foreseen.
    #[serde(default)]
    pub estimated_start_at: Option<u64>,
    /// Queued, and kept from starting.
    #[serde(default)]
    pub parked: bool,
}

/// `GET /v1/jobs/{id}/why`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Why {
    pub state: String,
    pub detail: String,
    pub score: Option<Score>,
    #[serde(default)]
    pub estimated_start_at: Option<u64>,
}

/// `GET /v1/jobs/{id}/wait`, once there is nothing left to wait for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ended {
    /// What `vramd wait` exits with.
    pub code: i32,
    /// How it ended, in one line.
    pub line: String,
}

/// One line of `GET /v1/history`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Past {
    /// Its `state` may also be "cancelled" or "timeout".
    #[serde(flatten)]
    pub job: Job,
    pub uid: u32,
    /// Unix seconds.
    pub created: u64,
    pub started: Option<u64>,
    pub ended: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    /// "stopped", "starting", "running", "draining", "resizing" or "stopping".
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
