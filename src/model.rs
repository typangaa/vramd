//! Core types shared by the scheduler, daemon and CLI.

use serde::{Deserialize, Serialize};

/// Priority class. Smaller is more important.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// A person at the keyboard. Never preempted.
    Interactive,
    /// A long-running server such as an LLM.
    Service,
    /// Renders, training, encodes.
    Batch,
}

/// Which cards a request needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuSelect {
    /// CPU/RAM only.
    None,
    /// This many cards, chosen by the scheduler.
    Any(u32),
    /// Exactly these card indices.
    Pinned(Vec<u32>),
}

/// Resources asked for. `vram_mib` applies to every card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub gpus: GpuSelect,
    pub vram_mib: u64,
    pub ram_mib: u64,
    pub cpus: u32,
    /// Nobody else may be on the granted cards.
    #[serde(default)]
    pub exclusive: bool,
}
