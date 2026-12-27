use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub const MAX_MIB: u64 = 1 << 32;
pub const MAX_CPUS: u32 = 1 << 16;
pub const MAX_CARDS: u32 = 1 << 10;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// A person at the keyboard. Never preempted.
    Interactive,
    #[value(skip)]
    Service,
    /// Renders, training, encodes.
    Batch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuSelect {
    None,
    Any(u32),
    Pinned(Vec<u32>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub gpus: GpuSelect,
    pub vram_mib: u64,
    pub ram_mib: u64,
    pub cpus: u32,
    #[serde(default)]
    pub exclusive: bool,
}

impl Request {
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
