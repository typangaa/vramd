//! Running jobs and servers. With systemd (the default) every job is a transient
//! user unit with cgroup limits and survives a daemon restart. `Direct` uses
//! plain process groups without limits, for machines without a user manager.
//! In system mode `Helper` asks the root helper to run units as other users.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::{self, Control, Service};
use crate::helper::{self, Grant, Reply, Request, UnitKind};
use crate::job_exec::Spec;
use crate::model::Class;
use crate::store;

/// Runs the command and records its exit status where a restarted daemon finds it.
const WRAPPER: &str = r#"trap : TERM INT; out=$1; shift; command -p rm -f "${out%exit}new"; "$@"; code=$?; echo $code > "$out"; exit $code"#;

/// Holds the command back until its pid is recorded; if that fails, it never runs.
const HELD: &str = r#"read -r _ && exec "$@" </dev/null"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Limits {
    pub cpus: u32,
    pub ram_mib: u64,
    /// Cores to pin to; empty means any.
    pub cpu_list: Vec<u32>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub alive: bool,
    pub ram_mib: u64,
    /// CPU time used so far.
    pub cpu_ms: u64,
    /// The rest is known from the helper only: how large the log is, and how a
    /// finished unit ended (exit code, 128 + signal for a killed one).
    pub log_bytes: u64,
    pub exit: Option<i32>,
    pub out_of_memory: bool,
}

pub fn oom_score(class: Class) -> i32 {
    match class {
        Class::Interactive => 0,
        Class::Service => 200,
        Class::Batch => 500,
    }
}

pub fn cpu_weight(class: Class) -> u32 {
    match class {
        Class::Interactive => 1000,
        Class::Service => 500,
        Class::Batch => 100,
    }
}

/// `-p` arguments that enforce the limits on a unit or scope.
pub fn properties(limits: &Limits, class: Class) -> Vec<String> {
    let mut p = vec![format!("CPUWeight={}", cpu_weight(class))];
    if limits.cpus > 0 {
        p.push(format!("CPUQuota={}%", limits.cpus * 100));
    }
    if limits.ram_mib > 0 {
        p.push(format!("MemoryMax={}M", limits.ram_mib));
        p.push("MemorySwapMax=0".into());
    }
    p.into_iter().flat_map(|v| ["-p".to_string(), v]).collect()
}

/// The command, pinned to its cores if it has any.
pub fn pinned(limits: &Limits, cmd: &[String]) -> Vec<String> {
    if limits.cpu_list.is_empty() {
        return cmd.to_vec();
    }
    let list: Vec<String> = limits.cpu_list.iter().map(u32::to_string).collect();
    let mut out = vec!["taskset".into(), "-c".into(), list.join(","), "--".into()];
    out.extend_from_slice(cmd);
    out
}

/// A granted job, with what only the daemon can tell about it.
pub struct JobSpec<'a> {
    pub job: &'a store::Job,
    pub unit: &'a str,
    /// The job's environment and what it was granted.
    pub env: &'a [(String, String)],
    pub log: &'a Path,
    pub exit_file: &'a Path,
    pub grace: Duration,
}

#[derive(Debug, Clone)]
pub enum Runner {
    Systemd,
    /// Holds the directory for pid files.
    Direct(PathBuf),
    /// Holds the helper's socket.
    Helper(PathBuf),
}

/// Whether the helper was never reached, so it cannot have done anything.
pub fn unreachable(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    let io = e.downcast_ref::<std::io::Error>();
    io.is_some_and(|e| matches!(e.kind(), ConnectionRefused | NotFound))
}

/// Whether a file could not be written for lack of space. A job is started only
/// after its files are written, so it did not run.
pub fn disk_full(e: &anyhow::Error) -> bool {
    let codes = [libc::ENOSPC, libc::EDQUOT, libc::EFBIG].map(Some);
    e.chain()
        .filter_map(|e| e.downcast_ref::<std::io::Error>())
        .any(|e| codes.contains(&e.raw_os_error()))
}

async fn ask(socket: &Path, request: &Request) -> Result<(Reply, Vec<u8>)> {
    // Longer than the helper gives systemd, except for what the main loop waits on.
    let limit = match request {
        Request::Show {} | Request::Services {} | Request::Devices { .. } => 10,
        // The caller bounds this one, by the service's own start timeout.
        Request::Service { start: true, .. } => config::MAX_SECS,
        _ => 150,
    };
    tokio::time::timeout(Duration::from_secs(limit), helper::call(socket, request))
        .await
        .context("the helper does not answer")?
}

impl Runner {
    pub async fn spawn(&self, job: &JobSpec<'_>) -> Result<()> {
        let rec = job.job;
        let (asked, limits) = (&rec.ask, &rec.limits);
        if let Runner::Helper(socket) = self {
            let start = Request::Start {
                id: rec.id,
                uid: rec.uid,
                gid: rec.gid,
                grant: Grant {
                    class: asked.class,
                    gpus: rec.gpu_uuids.clone(),
                    limits: limits.clone(),
                },
                grace_s: job.grace.as_secs().clamp(1, crate::policy::MAX_GRACE_S),
                spec: Spec {
                    argv: asked.cmd.clone(),
                    cwd: asked.cwd.clone(),
                    env: job.env.to_vec(),
                },
            };
            return ask(socket, &start).await.map(drop);
        }
        let _ = std::fs::remove_file(job.exit_file);
        let mut argv: Vec<String> = vec![
            "/bin/sh".into(),
            "-c".into(),
            WRAPPER.into(),
            "vramd".into(),
            job.exit_file.display().to_string(),
        ];
        argv.extend(pinned(limits, &asked.cmd));
        match self {
            Runner::Systemd => {
                let log = job.log.display();
                let mut c = Command::new("systemd-run");
                c.args(["--user", "--quiet", "--collect"])
                    .arg(format!("--unit={}", job.unit))
                    .arg(format!("--working-directory={}", asked.cwd))
                    .args(["-p", &format!("StandardOutput=append:{log}")])
                    .args(["-p", &format!("StandardError=append:{log}")])
                    .args(["-p", &format!("TimeoutStopSec={}", job.grace.as_secs())])
                    .args(["-p", &format!("OOMScoreAdjust={}", oom_score(asked.class))])
                    .args(properties(limits, asked.class));
                for (k, v) in job.env {
                    // Passing only the name keeps values out of the process list.
                    c.arg(format!("--setenv={k}")).env(k, v);
                }
                c.arg("--").args(argv.iter().map(|a| a.replace('$', "$$")));
                execute(c, false).await
            }
            Runner::Direct(dir) => {
                let log = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(job.log)?;
                let mut child = Command::new("/bin/sh")
                    .args(["-c", HELD, "vramd"])
                    .args(&argv)
                    .current_dir(&asked.cwd)
                    .envs(job.env.iter().cloned())
                    .stdin(Stdio::piped())
                    .stdout(log.try_clone()?)
                    .stderr(log)
                    .process_group(0)
                    .spawn()
                    .context("start job")?;
                let pid = child.id().context("job already gone")?;
                std::fs::write(dir.join(format!("{}.pid", job.unit)), pid.to_string())?;
                let mut go = child.stdin.take().context("no stdin")?;
                go.write_all(b"\n").await.context("start job")?;
                tokio::spawn(async move { child.wait().await });
                Ok(())
            }
            Runner::Helper(_) => unreachable!("handled above"),
        }
    }

    /// Move a waiting `run`/`hold` client into its scope (system mode).
    pub async fn adopt(&self, id: u64, uid: u32, pid: i32, grant: Grant, bare: bool) -> Result<()> {
        let Runner::Helper(socket) = self else {
            bail!("adoption needs the helper");
        };
        let adopt = Request::Adopt {
            id,
            uid,
            pid: pid.try_into().context("bad pid")?,
            grant,
            bare_hold: bare,
        };
        ask(socket, &adopt).await.map(drop)
    }

    pub async fn devices(&self, cards: BTreeMap<String, Vec<u32>>) -> Result<()> {
        let Runner::Helper(socket) = self else {
            return Ok(());
        };
        ask(socket, &Request::Devices { cards }).await.map(drop)
    }

    /// Kill what is left of a unit and forget it. Only the helper keeps
    /// finished units.
    pub async fn reap(&self, id: u64, kind: UnitKind) -> Result<()> {
        let Runner::Helper(socket) = self else {
            return Ok(());
        };
        ask(socket, &Request::Reap { id, kind }).await.map(drop)
    }

    /// Delete the logs of jobs, each (id, uid), that are being forgotten.
    pub async fn unlog(&self, logs: Vec<(u64, u32)>) -> Result<()> {
        let Runner::Helper(socket) = self else {
            return Ok(());
        };
        ask(socket, &Request::Unlog { logs }).await.map(drop)
    }

    /// A piece of a log, and where it starts (system mode).
    pub async fn log(&self, id: u64, uid: u32, offset: u64, max: u32) -> Result<(u64, Vec<u8>)> {
        let Runner::Helper(socket) = self else {
            bail!("logs are read through the helper in system mode only");
        };
        let log = Request::Log {
            id,
            uid,
            offset,
            max,
        };
        let (reply, data) = ask(socket, &log).await?;
        Ok((reply.offset, data))
    }

    /// State and memory use of several units at once. The helper also reports
    /// every other unit of ours that systemd still knows.
    pub async fn usage(&self, units: &[String]) -> Result<HashMap<String, Usage>> {
        if units.is_empty() && !matches!(self, Runner::Helper(_)) {
            return Ok(HashMap::new());
        }
        match self {
            Runner::Helper(socket) => {
                let (reply, _) = ask(socket, &Request::Show {}).await?;
                // Only our own units are listed: services are judged by health.
                let gone = units.iter().filter(|u| UnitKind::parse(u).is_some());
                let gone = gone.map(|u| (u.clone(), Usage::default()));
                let mut all: HashMap<String, Usage> = gone.collect();
                all.extend(reply.units.iter().map(|u| (u.name.clone(), unit_usage(u))));
                Ok(all)
            }
            Runner::Systemd => {
                let mut c = Command::new("systemctl");
                c.args([
                    "--user",
                    "show",
                    "-p",
                    "Id",
                    "-p",
                    "ActiveState",
                    "-p",
                    "ControlGroup",
                ])
                .args(units);
                c.kill_on_drop(true);
                let out = tokio::time::timeout(Duration::from_secs(10), c.output())
                    .await
                    .context("systemctl show timed out")?
                    .context("systemctl show")?;
                if !out.status.success() {
                    bail!("systemctl: {}", String::from_utf8_lossy(&out.stderr).trim());
                }
                Ok(parse_show(&String::from_utf8_lossy(&out.stdout)))
            }
            Runner::Direct(dir) => Ok(units
                .iter()
                .map(|u| {
                    let alive = pid_of(dir, u).is_some_and(|p| signal_group(p, 0));
                    let usage = Usage {
                        alive,
                        ..Usage::default()
                    };
                    (u.clone(), usage)
                })
                .collect()),
        }
    }

    /// Whether the unit of each service is up, by service name. One that is
    /// missing here is unknown, not down.
    pub async fn services(&self, all: &[Service]) -> HashMap<String, bool> {
        if let Runner::Helper(socket) = self {
            let states = ask(socket, &Request::Services {}).await;
            let states = states.map(|r| r.0.services).unwrap_or_default();
            return (states.into_iter())
                .filter_map(|(name, state)| Some((name, up(&state)?)))
                .collect();
        }
        let unit = |s: &Service| match &s.control {
            Control::Systemd { systemd, .. } => Some((s.name.clone(), systemd.clone())),
            Control::Command { .. } => None,
        };
        let units: Vec<(String, String)> = all.iter().filter_map(unit).collect();
        let names: Vec<String> = units.iter().map(|u| u.1.clone()).collect();
        let usage = self.usage(&names).await.unwrap_or_default();
        let known = |(name, unit)| Some((name, usage.get(&unit)?.alive));
        units.into_iter().filter_map(known).collect()
    }

    /// SIGTERM, or SIGKILL when `force`.
    pub async fn stop(&self, unit: &str, force: bool) -> Result<()> {
        match self {
            Runner::Systemd => {
                let mut c = Command::new("systemctl");
                let signal = if force { "SIGKILL" } else { "SIGTERM" };
                c.args(["--user", "kill", "-s", signal, unit]);
                execute(c, false).await
            }
            Runner::Direct(dir) => {
                if let Some(pid) = pid_of(dir, unit) {
                    signal_group(pid, if force { libc::SIGKILL } else { libc::SIGTERM });
                }
                Ok(())
            }
            Runner::Helper(socket) => {
                let (id, kind) = UnitKind::parse(unit).context("not a job unit")?;
                let signal = Request::Signal { id, kind, force };
                ask(socket, &signal).await.map(drop)
            }
        }
    }

    /// Whether the machine, or the user's manager, is on its way down.
    pub async fn shutting_down(&self) -> bool {
        if matches!(self, Runner::Direct(_)) {
            return false;
        }
        for args in [&["is-system-running"][..], &["--user", "is-system-running"]] {
            let mut c = Command::new("systemctl");
            c.args(args).kill_on_drop(true);
            let out = tokio::time::timeout(Duration::from_secs(5), c.output()).await;
            if matches!(out, Ok(Ok(o)) if o.stdout.trim_ascii() == b"stopping") {
                return true;
            }
        }
        false
    }

    pub async fn service(&self, cfg: &Service, start: bool) -> Result<()> {
        // We may not run systemctl for the system or for others; the helper may.
        if let (Runner::Helper(socket), Control::Systemd { .. }) = (self, &cfg.control) {
            let name = cfg.name.clone();
            return ask(socket, &Request::Service { name, start })
                .await
                .map(drop);
        }
        let c = match &cfg.control {
            Control::Systemd { systemd, .. } => {
                let mut c = Command::new("systemctl");
                c.args(["--user", if start { "start" } else { "stop" }, systemd]);
                c
            }
            Control::Command { command } => {
                let argv = if start { &command.start } else { &command.stop };
                // In a scope of its own, so that a server left behind does not
                // die with our unit.
                if start && matches!(self, Runner::Systemd) {
                    let mut c = Command::new("systemd-run");
                    c.args(["--user", "--scope", "--quiet", "--collect", "--"])
                        .args(argv);
                    c
                } else {
                    let mut c = Command::new(&argv[0]);
                    c.args(&argv[1..]);
                    c
                }
            }
        };
        execute(c, true).await
    }
}

fn unit_usage(u: &helper::Unit) -> Usage {
    Usage {
        // A finished service stays `active` until reaped, so ask `SubState`.
        alive: !matches!(u.sub.as_str(), "exited" | "failed" | "dead"),
        ram_mib: cgroup_mib(&u.cgroup),
        cpu_ms: cgroup_cpu_ms(&u.cgroup),
        log_bytes: u.log_bytes,
        exit: match u.code {
            1 => Some(u.status),
            2 | 3 => Some(128 + u.status),
            _ => None,
        },
        out_of_memory: u.result == "oom-kill",
    }
}

/// Of a unit that the helper does not list: a service's.
pub fn group_usage(group: &str) -> Usage {
    Usage {
        alive: true,
        ram_mib: cgroup_mib(group),
        cpu_ms: cgroup_cpu_ms(group),
        ..Usage::default()
    }
}

fn cgroup_file(group: &str, file: &str) -> String {
    if group.is_empty() {
        return String::new();
    }
    std::fs::read_to_string(format!("/sys/fs/cgroup{group}/{file}")).unwrap_or_default()
}

fn cgroup_mib(group: &str) -> u64 {
    resident_mib(&cgroup_file(group, "memory.stat"))
}

fn cgroup_cpu_ms(group: &str) -> u64 {
    let text = cgroup_file(group, "cpu.stat");
    let used = text.lines().find_map(|l| l.strip_prefix("usage_usec "));
    used.and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) / 1000
}

fn pid_of(dir: &Path, unit: &str) -> Option<i32> {
    let text = std::fs::read_to_string(dir.join(format!("{unit}.pid"))).ok()?;
    text.trim().parse().ok().filter(|p| *p > 1)
}

fn signal_group(pid: i32, signal: i32) -> bool {
    // SAFETY: kill() has no memory effects; pid > 1 is checked by the caller.
    unsafe { libc::kill(-pid, signal) == 0 }
}

/// Whether a unit in this `ActiveState` may have processes: also one that is
/// still starting or stopping, or waits to be restarted (`activating`). `None`
/// for anything that systemd does not say.
fn up(state: &str) -> Option<bool> {
    match state {
        "active" | "reloading" | "refreshing" | "activating" | "deactivating" | "maintenance" => {
            Some(true)
        }
        "inactive" | "failed" => Some(false),
        _ => None,
    }
}

fn parse_show(text: &str) -> HashMap<String, Usage> {
    text.split("\n\n")
        .filter_map(|block| {
            let get = |key: &str| block.lines().find_map(|l| l.strip_prefix(key));
            let state = get("ActiveState=")?;
            let usage = Usage {
                alive: up(state)?,
                ram_mib: get("ControlGroup=").map_or(0, cgroup_mib),
                cpu_ms: get("ControlGroup=").map_or(0, cgroup_cpu_ms),
                ..Usage::default()
            };
            Some((get("Id=")?.to_string(), usage))
        })
        .collect()
}

/// Memory that `MemAvailable` no longer counts. Page cache is left out: the
/// kernel can take it back, so counting it would hand the same RAM out twice.
fn resident_mib(memory_stat: &str) -> u64 {
    memory_stat
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(k, _)| matches!(*k, "anon" | "shmem"))
        .filter_map(|(_, v)| v.parse::<u64>().ok())
        .sum::<u64>()
        >> 20
}

/// `detached` is for start and stop commands: no pipes, or a server left in the
/// background would keep us waiting for as long as it lives.
async fn execute(mut c: Command, detached: bool) -> Result<()> {
    c.stdin(Stdio::null()).kill_on_drop(true);
    let out = match detached {
        true => (c.stdout(Stdio::null()).stderr(Stdio::null()).status().await)
            .map(|status| (status, Vec::new())),
        false => c.output().await.map(|o| (o.status, o.stderr)),
    };
    let program = c.as_std().get_program();
    let (status, why) = out.with_context(|| format!("run {program:?}"))?;
    if !status.success() {
        let why = String::from_utf8_lossy(&why);
        match detached {
            true => bail!("{program:?} failed: {status}"),
            false => bail!("{program:?} failed: {}", why.trim()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_become_properties() {
        let l = Limits {
            cpus: 4,
            ram_mib: 1024,
            cpu_list: vec![2, 3],
        };
        let p = properties(&l, Class::Batch).join(" ");
        assert!(
            p.contains("CPUQuota=400%") && p.contains("MemoryMax=1024M"),
            "{p}"
        );
        assert_eq!(pinned(&l, &["x".into()])[..3], ["taskset", "-c", "2,3"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_start_is_not_cut_off_by_the_limit_on_the_helper() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let mut s = listener.accept().await.unwrap().0;
            let _ = s.read(&mut [0; 256]).await;
            tokio::time::sleep(Duration::from_secs(400)).await;
            s.write_all(b"{\"ok\":true}\n").await.unwrap();
        });
        let name = "llm".into();
        ask(&socket, &Request::Service { name, start: true })
            .await
            .unwrap();
    }

    #[test]
    fn parses_systemctl_show() {
        let m = parse_show(
            "Id=a.service\nActiveState=active\nControlGroup=\n\nId=b.service\nActiveState=inactive\n\n\
             Id=c.service\nActiveState=huh\n",
        );
        // Neither up nor down.
        assert!(!m.contains_key("c.service"));
        assert!(m["a.service"].alive);
        assert_eq!(
            resident_mib("anon 2097152\nfile 9999999999\nshmem 1048576\n"),
            3
        );
        assert!(!m["b.service"].alive);
    }
}
