//! Core types shared by the scheduler, daemon and CLI.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

/// Sizes and counts above these are typos or attacks, not requests.
pub const MAX_MIB: u64 = 1 << 32;
pub const MAX_CPUS: u32 = 1 << 16;
pub const MAX_CARDS: u32 = 1 << 10;

/// Priority class. Smaller is more important.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// A person at the keyboard. Never preempted.
    Interactive,
    /// A long-running server such as an LLM.
    #[value(skip)]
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

impl Request {
    /// Refuse what is absurd, or would take a card while reserving nothing.
    pub fn check(&self) -> Result<()> {
        if self.vram_mib > MAX_MIB || self.ram_mib > MAX_MIB || self.cpus > MAX_CPUS {
            bail!("absurdly large request");
        }
        let cards = match &self.gpus {
            GpuSelect::None => return Ok(()),
            GpuSelect::Any(n) => *n as usize,
            GpuSelect::Pinned(ids) => {
                if ids.iter().collect::<std::collections::BTreeSet<_>>().len() != ids.len() {
                    bail!("bad card list");
                }
                ids.len()
            }
        };
        if cards == 0 || cards > MAX_CARDS as usize {
            bail!("ask for at least one card (and not thousands), or none at all");
        }
        if self.vram_mib == 0 && !self.exclusive {
            bail!("--vram 0 reserves nothing; leave --vram out to get a whole card");
        }
        Ok(())
    }
}
