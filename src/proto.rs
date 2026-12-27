use serde::{Deserialize, Serialize};

use crate::model::{Class, GpuSelect, Request};
use crate::policy::After;
use crate::runner::Limits;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Run,
    Submit,
    Hold,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    pub kind: Kind,
    pub name: String,
    pub class: Class,
    #[serde(default)]
    pub priority: i32,
    pub request: Request,
    #[serde(default)]
    pub use_defaults: bool,
    #[serde(default)]
    pub preemptible: bool,
    #[serde(default)]
    pub requeue: bool,
    #[serde(default)]
    pub time_s: Option<u64>,
    #[serde(default)]
    pub grace_s: Option<u64>,
    #[serde(default)]
    pub after: Vec<(After, u64)>,
    #[serde(default)]
    pub array: Option<(u32, u32, u32)>,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Edit {
    pub parked: Option<bool>,
    pub gpus: Option<GpuSelect>,
    pub vram_mib: Option<u64>,
    pub ram_mib: Option<u64>,
    pub cpus: Option<u32>,
    pub time_s: Option<u64>,
    pub priority: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grant {
    pub unit: String,
    pub gpus: Vec<u32>,
    pub env: Vec<(String, String)>,
    pub limits: Limits,
    #[serde(default)]
    pub adopted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum Event {
    Queued { id: u64 },
    Waiting { reason: String },
    Granted(Grant),
    Revoke { grace_s: u64 },
    Ping,
}
