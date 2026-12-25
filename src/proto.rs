//! Messages on the control socket.

use serde::{Deserialize, Serialize};

use crate::model::{Class, GpuSelect, Request};
use crate::policy::After;
use crate::runner::Limits;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The client runs the command; the lease lasts as long as its connection.
    Run,
    /// The daemon runs the command.
    Submit,
    /// Cards held for a person.
    Hold,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ask {
    pub kind: Kind,
    pub name: String,
    pub class: Class,
    #[serde(default)]
    pub priority: i32,
    pub request: Request,
    /// A `ram_mib` or `cpus` of 0 was left out: the daemon's `[defaults]` fill it.
    #[serde(default)]
    pub use_defaults: bool,
    /// May be told to leave for a more important class.
    #[serde(default)]
    pub preemptible: bool,
    /// Go back into the queue after being preempted (submit only).
    #[serde(default)]
    pub requeue: bool,
    /// Seconds it may run; the user's default when left out.
    #[serde(default)]
    pub time_s: Option<u64>,
    /// Seconds between SIGTERM and SIGKILL; `[daemon] grace_s` when left out.
    #[serde(default)]
    pub grace_s: Option<u64>,
    /// Jobs to wait for (submit only).
    #[serde(default)]
    pub after: Vec<(After, u64)>,
    /// First and last task index, and how many may run at once (submit only).
    #[serde(default)]
    pub array: Option<(u32, u32, u32)>,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

/// What to change of a queued job; what is left out stays.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Edit {
    /// Whether it is kept from starting.
    pub parked: Option<bool>,
    pub gpus: Option<GpuSelect>,
    /// Per card; 0 for whole cards.
    pub vram_mib: Option<u64>,
    pub ram_mib: Option<u64>,
    pub cpus: Option<u32>,
    pub time_s: Option<u64>,
    pub priority: Option<i32>,
}

/// What a granted client runs its command with.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grant {
    pub unit: String,
    pub gpus: Vec<u32>,
    pub env: Vec<(String, String)>,
    pub limits: Limits,
    /// System mode: the client is already in its limited scope.
    #[serde(default)]
    pub adopted: bool,
}

/// One line of the lease stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum Event {
    Queued { id: u64 },
    Waiting { reason: String },
    Granted(Grant),
    Revoke { grace_s: u64 },
    Ping,
}
