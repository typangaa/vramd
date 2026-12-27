use std::collections::BTreeMap;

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
    #[serde(default)]
    pub outside: Vec<Outside>,
    pub error: Option<String>,
    #[serde(default)]
    pub ended: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outside {
    pub gpu: u32,
    pub used_mib: u64,
    pub name: Option<String>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub user: String,
    pub name: String,
    pub kind: String,
    pub class: String,
    pub state: String,
    pub gpus: Vec<u32>,
    pub vram_mib: u64,
    pub ram_mib: u64,
    pub cpus: u32,
    pub detail: String,
    pub age_s: u64,
    pub log: Option<String>,
    #[serde(default)]
    pub estimated_start_at: Option<u64>,
    #[serde(default)]
    pub parked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Why {
    pub state: String,
    pub detail: String,
    pub score: Option<Score>,
    #[serde(default)]
    pub estimated_start_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ended {
    pub code: i32,
    pub line: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Past {
    #[serde(flatten)]
    pub job: Job,
    pub uid: u32,
    pub created: u64,
    pub started: Option<u64>,
    pub ended: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    pub state: String,
    pub gpus: Vec<u32>,
    pub vram_mib: u64,
    #[serde(default)]
    pub current_mib: u64,
    pub in_flight: usize,
    pub waiting: usize,
    pub listen: String,
    pub detail: String,
    #[serde(default)]
    pub answers: BTreeMap<u16, u64>,
}
