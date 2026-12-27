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
    /// Absent when the card or its driver does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_c: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_w: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuProcess {
    pub uuid: String,
    pub pid: u32,
    pub used_mib: u64,
    /// cgroup path of the process, to find which unit it belongs to.
    #[serde(default)]
    pub cgroup: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub uid: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub gpus: Vec<GpuInfo>,
    #[serde(default)]
    pub processes: Vec<GpuProcess>,
    pub ram_total_mib: u64,
    pub ram_available_mib: u64,
    pub cpus: u32,
    /// Why some or all cards could not be read. The rest is still good.
    #[serde(default)]
    pub error: Option<String>,
}

const CSV: &str = "--format=csv,noheader,nounits";

pub async fn snapshot() -> Result<Snapshot> {
    if let Some(path) = std::env::var_os("VRAMD_FAKE_PROBE") {
        let text = tokio::fs::read(path).await.context("read fake probe")?;
        return serde_json::from_slice(&text).context("parse fake probe");
    }
    let mut error = None;
    let mut read = |r: Result<(String, Option<String>)>| {
        let (out, failed) = r.unwrap_or_else(|e| (String::new(), Some(format!("{e:#}"))));
        error = error.take().or(failed);
        out
    };
    let query = "--query-gpu=index,uuid,name,memory.used,memory.free,utilization.gpu,temperature.gpu,power.draw";
    let csv = read(smi(&[query, CSV]).await);
    // Graphics programs do not show up here; their memory still counts as not free.
    let mut processes = parse_processes(&read(
        smi(&["--query-compute-apps=gpu_uuid,pid,used_memory", CSV]).await,
    ));
    let (gpus, bad_row) = parse_gpus(&csv);
    error = error.or(bad_row);
    for p in &mut processes {
        use std::os::unix::fs::MetadataExt;
        let read = |file| std::fs::read_to_string(format!("/proc/{}/{file}", p.pid));
        p.name = program(
            &read("cmdline").unwrap_or_default(),
            read("comm").unwrap_or_default().trim(),
        );
        p.uid = std::fs::metadata(format!("/proc/{}", p.pid))
            .map(|m| m.uid())
            .ok();
        p.cgroup = cgroup_of(p.pid);
    }
    let meminfo = std::fs::read_to_string("/proc/meminfo").context("/proc/meminfo")?;
    Ok(Snapshot {
        gpus,
        processes,
        ram_total_mib: meminfo_mib(&meminfo, "MemTotal:")?,
        ram_available_mib: meminfo_mib(&meminfo, "MemAvailable:")?,
        cpus: std::thread::available_parallelism()?.get() as u32,
        error,
    })
}

/// The output, and why `nvidia-smi` failed if it did: it may still have listed
/// the cards that work.
async fn smi(args: &[&str]) -> Result<(String, Option<String>)> {
    let run = Command::new("nvidia-smi")
        .args(args)
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(std::time::Duration::from_secs(10), run).await {
        Err(_) => bail!("nvidia-smi timed out"),
        // A machine without an NVIDIA driver still schedules CPU and RAM.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok((String::new(), None)),
        Ok(r) => r.context("run nvidia-smi")?,
    };
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let failed = (!out.status.success()).then(|| format!("nvidia-smi failed: {}", text.trim()));
    Ok((text, failed))
}

/// MiB by pid and card, of graphics programs too. Only for people: a driver
/// that cannot tell gives none.
pub async fn on_cards() -> Vec<((u32, u32), u64)> {
    if std::env::var_os("VRAMD_FAKE_PROBE").is_some() {
        return Vec::new();
    }
    let out = smi(&["pmon", "-c", "1", "-s", "m"]).await;
    parse_pmon(&out.unwrap_or_default().0)
}

/// Lines of: card, pid, type, MiB, ...
fn parse_pmon(text: &str) -> Vec<((u32, u32), u64)> {
    let row = |line: &str| {
        let f: Vec<&str> = line.split_whitespace().take(4).collect();
        let [card, pid, _, mib] = f[..] else {
            return None;
        };
        Some(((pid.parse().ok()?, card.parse().ok()?), mib.parse().ok()?))
    };
    text.lines().filter_map(row).collect()
}

/// Locked file pages, at most: the kernel cannot take them back, and a control
/// group counts them as page cache. Too rough to schedule by.
pub fn locked_mib(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let mib = |key| meminfo_mib(&status, key).unwrap_or(0);
    mib("VmLck:").min(mib("RssFile:"))
}

/// Every card that can be read, and the first line that could not be.
fn parse_gpus(csv: &str) -> (Vec<GpuInfo>, Option<String>) {
    let mut gpus = Vec::new();
    let mut error = None;
    for line in csv.lines().filter(|l| !l.trim().is_empty()) {
        match parse_gpu(line) {
            Some(g) => gpus.push(g),
            None => error = error.or(Some(format!("unexpected nvidia-smi line: {line}"))),
        }
    }
    (gpus, error)
}

fn parse_gpu(line: &str) -> Option<GpuInfo> {
    let f: Vec<&str> = line.split(',').map(str::trim).collect();
    let [index, uuid, name, used, free, util, temp, power] = f[..] else {
        return None;
    };
    let (used, free): (u64, u64) = (used.parse().ok()?, free.parse().ok()?);
    Some(GpuInfo {
        index: index.parse().ok()?,
        uuid: uuid.into(),
        name: name.into(),
        // Not memory.total: the driver keeps some for itself.
        total_mib: used.checked_add(free)?,
        free_mib: free,
        util_pct: util.parse().unwrap_or(0),
        // "[N/A]" or "[Not Supported]" where there is no sensor.
        temp_c: temp.parse().ok(),
        power_w: power.parse::<f64>().ok().map(|w| w.round() as u32),
    })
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
                name: String::new(),
                uid: None,
            })
        })
        .collect()
}

pub(crate) fn cgroup_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("0::").map(str::to_owned))
        })
        .unwrap_or_default()
}

/// A running program, by what anyone may read of it.
pub struct Proc {
    pub pid: u32,
    /// The file name it was started by; never its arguments.
    pub name: String,
    pub cgroup: String,
    /// Since boot; with the pid it names this process and no later one.
    pub start: u64,
    pub cpu_ms: u64,
    /// What only it holds, so that nothing is counted twice.
    pub ram_kib: u64,
}

pub fn processes() -> Vec<Proc> {
    let dir = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    dir.filter_map(|e| process(e.file_name().to_str()?.parse().ok()?))
        .collect()
}

fn process(pid: u32) -> Option<Proc> {
    let read = |file: &str| std::fs::read(format!("/proc/{pid}/{file}")).ok();
    let text = |file: &str| Some(String::from_utf8_lossy(&read(file)?).into_owned());
    // SAFETY: sysconf() takes a constant and touches no memory of ours.
    let conf = |name| unsafe { libc::sysconf(name) }.max(1) as u64;
    let (statm, stat) = (text("statm")?, text("stat")?);
    let mut pages = statm
        .split(' ')
        .map(|n| n.trim().parse::<u64>().unwrap_or(0));
    let (resident, shared) = (pages.nth(1)?, pages.next()?);
    // The name in brackets may hold anything, brackets too.
    let (head, tail) = stat.rsplit_once(") ")?;
    let field = |n: usize| tail.split(' ').nth(n)?.parse::<u64>().ok();
    Some(Proc {
        pid,
        name: program(&text("cmdline")?, head.split_once('(')?.1),
        cgroup: cgroup_of(pid),
        start: field(19)?,
        cpu_ms: (field(11)? + field(12)?) * 1000 / conf(libc::_SC_CLK_TCK),
        ram_kib: resident.saturating_sub(shared) * (conf(libc::_SC_PAGESIZE) / 1024),
    })
}

/// The file name in a command line, or `comm` where there is none. Some
/// programs write their whole command line into the first argument.
fn program(cmdline: &str, comm: &str) -> String {
    let path = cmdline.split(['\0', ' ']).next().unwrap_or_default();
    let name = path.rsplit('/').next().unwrap_or_default();
    let name = name.trim_start_matches('-').trim_end_matches(':');
    let name = if name.is_empty() { comm } else { name };
    (name.chars().filter(|c| !c.is_control()).take(40)).collect()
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
    fn parses_the_programs_on_the_cards() {
        let text = "# gpu         pid   type     fb   ccpm    command\n\
            # Idx           #    C/G     MB     MB    name\n    \
            0       5115     G     43      0    Xorg\n    \
            1       6831   C+G    111      0    a b\n    \
            2          -     -      -      -    -\n";
        assert_eq!(parse_pmon(text), [((5115, 0), 43), ((6831, 1), 111)]);
    }

    #[test]
    fn parses_nvidia_smi() {
        let (g, _) = parse_gpus("0, GPU-a, NVIDIA GeForce RTX 4090, 23011, 1071, 28, 61, 250.63\n");
        assert_eq!(
            (g[0].total_mib, g[0].free_mib, g[0].util_pct),
            (24082, 1071, 28)
        );
        assert_eq!((g[0].temp_c, g[0].power_w), (Some(61), Some(251)));
        let (g, error) = parse_gpus("0, GPU-a, x, 0, 9, 0, [N/A], [Not Supported]\n");
        assert_eq!((g[0].temp_c, g[0].power_w, error), (None, None, None));
        let json = serde_json::to_string(&g[0]).unwrap();
        assert!(
            !json.contains("temp_c") && !json.contains("power_w"),
            "{json}"
        );
        let p = parse_processes("GPU-a, 42, 23326\n");
        assert_eq!((p[0].pid, p[0].used_mib), (42, 23326));
        let (g, error) =
            parse_gpus("0, GPU-a, x, [N/A], [N/A], 0, 40, 9\n1, GPU-b, x, 0, 9, 0, 40, 9\n");
        assert_eq!((g.len(), g[0].index), (1, 1));
        assert!(error.is_some());
    }

    #[test]
    fn a_program_is_named_without_its_arguments() {
        for (cmdline, name) in [
            ("/usr/bin/python3\0train.py\0--key=secret\0", "python3"),
            ("/opt/chrome/chrome --type=renderer", "chrome"),
            ("postgres: writer", "postgres"),
            ("-zsh\0", "zsh"),
            ("", "kworker"),
        ] {
            assert_eq!(program(cmdline, "kworker"), name);
        }
        let me = process(std::process::id()).unwrap();
        assert!(me.ram_kib > 0 && me.start > 0 && me.name.starts_with("vramd"));
    }

    #[test]
    fn parses_meminfo() {
        assert_eq!(meminfo_mib("MemTotal:  2048 kB\n", "MemTotal:").unwrap(), 2);
    }
}
