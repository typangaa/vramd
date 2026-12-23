//! TOML configuration.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::model::{Class, GpuSelect, Request, MAX_CPUS, MAX_MIB};
use crate::sched::Headroom;

/// Parse `512M`, `8G`, `1.5G` or a bare MiB number into MiB.
pub fn parse_mib(s: &str) -> Result<u64> {
    let s = s.trim();
    let (number, scale) = match s.chars().last() {
        Some('G' | 'g') => (&s[..s.len() - 1], 1024.0),
        Some('M' | 'm') => (&s[..s.len() - 1], 1.0),
        _ => (s, 1.0),
    };
    let value: f64 = number
        .trim()
        .parse()
        .with_context(|| format!("bad size {s:?}"))?;
    let mib = (value * scale).round();
    if !value.is_finite() || value < 0.0 || mib > MAX_MIB as f64 {
        bail!("bad size {s:?}");
    }
    Ok(mib as u64)
}

fn size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Mib(u64),
        Text(String),
    }
    match Raw::deserialize(d)? {
        Raw::Mib(n) if n <= MAX_MIB => Ok(n),
        Raw::Mib(n) => Err(serde::de::Error::custom(format!("size {n} is absurd"))),
        Raw::Text(s) => parse_mib(&s).map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub daemon: Daemon,
    pub headroom: HeadroomConfig,
    pub defaults: Defaults,
    #[serde(rename = "service")]
    pub services: Vec<Service>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Daemon {
    /// Read-only dashboard and metrics. Empty disables it.
    pub dashboard: String,
    /// Time a job gets between SIGTERM and SIGKILL.
    pub grace_s: u64,
    /// Give each job its own CPU cores.
    pub pin_cpus: bool,
}

impl Default for Daemon {
    fn default() -> Self {
        Self {
            dashboard: "127.0.0.1:8787".into(),
            grace_s: 30,
            pin_cpus: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HeadroomConfig {
    #[serde(deserialize_with = "size")]
    pub vram: u64,
    #[serde(deserialize_with = "size")]
    pub ram: u64,
    pub cpus: u32,
    /// Use a card may have and still be handed out whole.
    #[serde(deserialize_with = "size")]
    pub idle: u64,
}

impl Default for HeadroomConfig {
    fn default() -> Self {
        Self {
            vram: 512,
            ram: 4096,
            cpus: 2,
            idle: 2048,
        }
    }
}

impl HeadroomConfig {
    pub fn headroom(&self) -> Headroom {
        Headroom {
            idle_mib: self.idle,
            vram_mib: self.vram,
            ram_mib: self.ram,
            cpus: self.cpus,
        }
    }
}

/// Used when a command line does not say.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    #[serde(deserialize_with = "size")]
    pub ram: u64,
    pub cpus: u32,
}

impl Default for Defaults {
    fn default() -> Self {
        Self { ram: 8192, cpus: 4 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Control {
    /// A systemd user unit.
    Systemd(String),
    /// Commands that start and stop the server. Both must return.
    Command {
        start: Vec<String>,
        stop: Vec<String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    pub control: Control,
    pub gpus: Vec<u32>,
    #[serde(deserialize_with = "size")]
    pub vram: u64,
    #[serde(deserialize_with = "size", default)]
    pub ram: u64,
    #[serde(default)]
    pub cpus: u32,
    /// Where clients connect.
    pub listen: String,
    /// Where the real server listens (host:port).
    pub backend: String,
    #[serde(default = "d_health")]
    pub health_path: String,
    /// Keep it loaded whenever nothing else wants the cards.
    #[serde(default)]
    pub resident: bool,
    /// Quiet time after which lower classes may take its cards.
    #[serde(default = "d_idle")]
    pub idle_yield_s: u64,
    /// Longest a request is held before a 503.
    #[serde(default = "d_hold")]
    pub max_hold_s: u64,
    /// Longest to wait for in-flight requests before stopping anyway.
    #[serde(default = "d_drain")]
    pub drain_timeout_s: u64,
    #[serde(default = "d_start")]
    pub start_timeout_s: u64,
    /// Longest to wait for the server's response headers before a 504.
    #[serde(default = "d_response")]
    pub response_timeout_s: u64,
}

fn d_health() -> String {
    "/health".into()
}
fn d_idle() -> u64 {
    60
}
fn d_hold() -> u64 {
    300
}
fn d_drain() -> u64 {
    600
}
fn d_start() -> u64 {
    600
}
fn d_response() -> u64 {
    600
}

impl Service {
    pub fn request(&self) -> Request {
        Request {
            gpus: GpuSelect::Pinned(self.gpus.clone()),
            vram_mib: self.vram,
            ram_mib: self.ram,
            cpus: self.cpus,
            exclusive: false,
        }
    }

    pub fn class(&self) -> Class {
        Class::Service
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let config: Config = toml::from_str(text).context("invalid config")?;
        if config.defaults.ram == 0 || config.defaults.cpus == 0 {
            bail!("[defaults] ram and cpus must be above 0");
        }
        let mut names = std::collections::BTreeSet::new();
        let mut listens = std::collections::BTreeSet::new();
        for s in &config.services {
            let ok = !s.name.is_empty()
                && s.name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
            if !ok {
                bail!("service name {:?}: use letters, digits, - and _", s.name);
            }
            if !names.insert(&s.name) {
                bail!("duplicate service {:?}", s.name);
            }
            if !listens.insert(&s.listen) || s.listen == s.backend {
                bail!("service {:?}: listen address clashes", s.name);
            }
            if s.gpus.is_empty() {
                bail!("service {:?}: gpus must not be empty", s.name);
            }
            if s.vram == 0 || s.cpus > MAX_CPUS {
                bail!("service {:?}: bad vram or cpus", s.name);
            }
            if let Control::Command { start, stop } = &s.control {
                if start.is_empty() || stop.is_empty() {
                    bail!("service {:?}: start and stop must not be empty", s.name);
                }
            }
        }
        Ok(config)
    }

    /// A missing file is an empty config: jobs only, no services.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| path.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| path.display().to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_mib("8G").unwrap(), 8192);
        assert_eq!(parse_mib("1.5g").unwrap(), 1536);
        assert_eq!(parse_mib("512").unwrap(), 512);
        assert!(parse_mib("-1G").is_err());
        assert!(parse_mib("lots").is_err());
    }

    #[test]
    fn example_config_parses() {
        let c = Config::parse(include_str!("../examples/vramd.toml")).unwrap();
        assert_eq!(c.services.len(), 1);
    }

    #[test]
    fn rejects_typos_and_clashes() {
        assert!(Config::parse("[daemon]\ndashbord = \"x\"").is_err());
        let s = "[[service]]\nname='a'\ngpus=[0]\nvram='1G'\nlisten='1:1'\nbackend='1:1'\ncontrol={systemd='x.service'}";
        assert!(Config::parse(s).is_err());
    }
}
