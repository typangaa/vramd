//! What the machine has right now: GPUs from `nvidia-smi`, RAM and CPUs from the
//! kernel. `VRAMD_FAKE_PROBE=file.json` replaces all of it (tests, CI).

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GpuInfo {
    pub index: u32,
    pub uuid: String,
    #[serde(default)]
    pub name: String,
    pub total_mib: u64,
    pub free_mib: u64,
    #[serde(default)]
    pub util_pct: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuProcess {
    pub uuid: String,
    pub pid: u32,
    pub used_mib: u64,
    /// cgroup path of the process, to find which unit it belongs to.
    #[serde(default)]
    pub cgroup: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub gpus: Vec<GpuInfo>,
    #[serde(default)]
    pub processes: Vec<GpuProcess>,
    pub ram_total_mib: u64,
    pub ram_available_mib: u64,
    pub cpus: u32,
}

pub async fn snapshot() -> Result<Snapshot> {
    if let Some(path) = std::env::var_os("VRAMD_FAKE_PROBE") {
        let text = tokio::fs::read(path).await.context("read fake probe")?;
        return serde_json::from_slice(&text).context("parse fake probe");
    }
    let gpus = parse_gpus(
        &smi("--query-gpu=index,uuid,name,memory.used,memory.free,utilization.gpu").await?,
    )?;
    // Graphics programs do not show up here; their memory still counts as not free.
    let mut processes =
        parse_processes(&smi("--query-compute-apps=gpu_uuid,pid,used_memory").await?);
    for p in &mut processes {
        p.cgroup = cgroup_of(p.pid);
    }
    let meminfo = std::fs::read_to_string("/proc/meminfo").context("/proc/meminfo")?;
    Ok(Snapshot {
        gpus,
        processes,
        ram_total_mib: meminfo_mib(&meminfo, "MemTotal:")?,
        ram_available_mib: meminfo_mib(&meminfo, "MemAvailable:")?,
        cpus: std::thread::available_parallelism()?.get() as u32,
    })
}

async fn smi(query: &str) -> Result<String> {
    let run = Command::new("nvidia-smi")
        .args([query, "--format=csv,noheader,nounits"])
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(std::time::Duration::from_secs(10), run).await {
        Err(_) => bail!("nvidia-smi timed out"),
        // A machine without an NVIDIA driver still schedules CPU and RAM.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Ok(r) => r.context("run nvidia-smi")?,
    };
    if !out.status.success() {
        bail!(
            "nvidia-smi failed: {}",
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_gpus(csv: &str) -> Result<Vec<GpuInfo>> {
    csv.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            let [index, uuid, name, used, free, util] = f[..] else {
                bail!("unexpected nvidia-smi line: {line}");
            };
            let (used, free): (u64, u64) = (used.parse()?, free.parse()?);
            Ok(GpuInfo {
                index: index.parse()?,
                uuid: uuid.into(),
                name: name.into(),
                // Not memory.total: the driver keeps some for itself.
                total_mib: used + free,
                free_mib: free,
                util_pct: util.parse().unwrap_or(0),
            })
        })
        .collect()
}

fn parse_processes(csv: &str) -> Vec<GpuProcess> {
    csv.lines()
        .filter_map(|line| {
            let mut f = line.split(',').map(str::trim);
            Some(GpuProcess {
                uuid: f.next()?.into(),
                pid: f.next()?.parse().ok()?,
                used_mib: f.next()?.parse().ok()?,
                cgroup: String::new(),
            })
        })
        .collect()
}

fn cgroup_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("0::").map(str::to_owned))
        })
        .unwrap_or_default()
}

fn meminfo_mib(text: &str, key: &str) -> Result<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse::<u64>().ok())
        .map(|kib| kib / 1024)
        .with_context(|| format!("{key} missing from /proc/meminfo"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi() {
        let g = parse_gpus("0, GPU-a, NVIDIA GeForce RTX 4090, 23011, 1071, 28\n").unwrap();
        assert_eq!(
            (g[0].total_mib, g[0].free_mib, g[0].util_pct),
            (24082, 1071, 28)
        );
        let p = parse_processes("GPU-a, 42, 23326\n");
        assert_eq!((p[0].pid, p[0].used_mib), (42, 23326));
        assert!(parse_gpus("garbage").is_err());
    }

    #[test]
    fn parses_meminfo() {
        assert_eq!(meminfo_mib("MemTotal:  2048 kB\n", "MemTotal:").unwrap(), 2);
    }
}
