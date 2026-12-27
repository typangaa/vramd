//! `vramd helper`: the only part that runs as root. It serves a few fixed verbs
//! to the `vramd` user over a unix socket and assumes that caller may be
//! compromised. Such a caller can run code as any ordinary user. For a member of
//! `docker`, `lxd`, `disk`, `sudo` or a similar group that can mean root, unless
//! the group is listed with `--refuse-group`.
//!
//! Adopting a process limits it from then on only: device files it opened before
//! stay open. Unit device filters also do not reach processes outside a job
//! (ssh, cron, `systemd-run --user`). `--enforce-devices` covers those: the
//! `devices` verb keeps ACLs on the NVIDIA nodes, and no other file, in step.
//!
//! Wire format: one request per connection, one line of JSON tagged by `verb`,
//! answered by one line of JSON ([`Reply`]). After a `log` reply, `len` raw
//! bytes follow.
//!
//! Every path and unit name is built from an integer (or, for device nodes, from
//! what the kernel reports), and no request string reaches systemd or a shell:
//! a job's command, cwd and environment only go into a root-only file that
//! `job-exec` reads after systemd has changed uid.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::{fchown, DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Semaphore;

use crate::config::{Config, Control, Service};
use crate::job_exec::{Spec, MAX_SPEC};
use crate::model::{Class, MAX_CARDS, MAX_CPUS, MAX_MIB};
use crate::runner::{self, Limits};
use crate::store::PRUNE_BATCH;

pub const RUN_DIR: &str = "/run/vramd-helper";
pub const LOG_DIR: &str = "/var/log/vramd";
const USER: &str = "vramd";
const MIN_UID: u32 = 1000;
const MAX_LOG_CHUNK: u32 = 1 << 20;
const TASKS_MAX: u64 = 16384;
/// NVIDIA nodes that every card needs.
const SHARED_NODES: [&str; 4] = [
    "nvidiactl",
    "nvidia-uvm",
    "nvidia-uvm-tools",
    "nvidia-modeset",
];

/// What a unit may use. Zero cpus or RAM means no limit, as in [`Limits`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub class: Class,
    /// Cards by UUID.
    pub gpus: Vec<String>,
    pub limits: Limits,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitKind {
    Job,
    Run,
}

impl UnitKind {
    pub fn unit(self, id: u64) -> String {
        match self {
            UnitKind::Job => format!("vramd-job-{id}.service"),
            UnitKind::Run => format!("vramd-run-{id}.scope"),
        }
    }

    pub fn parse(unit: &str) -> Option<(u64, UnitKind)> {
        let id = |prefix, suffix| {
            let rest: &str = unit.strip_prefix(prefix)?;
            rest.strip_suffix(suffix)?.parse().ok()
        };
        id("vramd-job-", ".service")
            .map(|id| (id, UnitKind::Job))
            .or_else(|| id("vramd-run-", ".scope").map(|id| (id, UnitKind::Run)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "lowercase", deny_unknown_fields)]
pub enum Request {
    /// Start a submitted job as `uid`, with the primary group `gid` that its
    /// submitter had (one of the user's groups).
    Start {
        id: u64,
        uid: u32,
        gid: u32,
        grant: Grant,
        grace_s: u64,
        spec: Spec,
    },
    /// Move a waiting `run`/`hold` client of `uid` into a scope.
    Adopt {
        id: u64,
        uid: u32,
        pid: u32,
        grant: Grant,
        /// A `hold` without a command: the only unit that may go without limits.
        #[serde(default)]
        bare_hold: bool,
    },
    /// SIGTERM, or SIGKILL when `force`, to every process of the unit.
    Signal {
        id: u64,
        kind: UnitKind,
        force: bool,
    },
    /// Kill what is left and forget the unit. An error means "not gone yet":
    /// ask again.
    Reap { id: u64, kind: UnitKind },
    /// Delete the logs of jobs, each (id, uid); a missing one is fine. An
    /// error means at least one is still there.
    Unlog { logs: Vec<(u64, u32)> },
    /// Who may open which card (by UUID): the complete state, so repeating it
    /// repairs anything. Unnamed cards close; ignored unless enforcing.
    Devices { cards: BTreeMap<String, Vec<u32>> },
    /// Start or stop the server of a configured service, by its name there.
    Service { name: String, start: bool },
    /// Every vramd unit systemd knows.
    Show {},
    /// The state of the unit of every configured service. No name is taken.
    Services {},
    /// Part of a job's log, from `offset`.
    Log {
        id: u64,
        uid: u32,
        #[serde(default)]
        offset: u64,
        max: u32,
    },
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Unit {
    pub id: u64,
    pub name: String,
    pub active: String,
    /// `running`, `exited` (finished, status kept until reaped), `failed`, ...
    pub sub: String,
    pub result: String,
    /// How the main process ended: 1 exited, 2 killed, 3 dumped, 0 not yet.
    pub code: i32,
    /// Exit code or signal number.
    pub status: i32,
    pub cgroup: String,
    /// The user of a job, and how large its log has grown.
    pub uid: Option<u32>,
    pub log_bytes: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// It failed because a disk is full.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disk_full: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub units: Vec<Unit>,
    /// `services`: the `ActiveState` by service name, without those that
    /// systemd did not tell.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub services: BTreeMap<String, String>,
    /// `log`: where the chunk starts and how long it is.
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub len: u64,
    /// `devices`: whether the nodes were changed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enforced: bool,
}

/// Fixed by root (unit file or command line), never by a request.
#[derive(Debug, Clone)]
pub struct Settings {
    pub run_dir: PathBuf,
    pub log_dir: PathBuf,
    /// `/proc/driver/nvidia/gpus`
    pub gpu_proc: PathBuf,
    /// `/dev`
    pub dev: PathBuf,
    /// The cgroup of `vramd.slice`, where running jobs are.
    pub slice: PathBuf,
    /// The daemon's configuration, for the units it may have started and stopped.
    pub config: PathBuf,
    /// Enforce device access, always admitting these users.
    pub enforce: Option<Vec<String>>,
}

struct Helper {
    set: Settings,
    exe: PathBuf,
    allowed_uid: u32,
    /// Members of these groups get no jobs.
    refused_gids: Vec<u32>,
    /// Uids that may always open every card; `None` leaves the nodes alone.
    keep: Option<BTreeSet<u32>>,
    /// One `devices` change at a time.
    nodes: std::sync::Mutex<()>,
}

pub async fn run(set: Settings, refuse_groups: &[String]) -> Result<()> {
    let allowed_uid = passwd(USER).await?.0;
    let mut refused_gids = Vec::new();
    // An unknown name stops the helper: a typo must not switch the check off.
    for name in refuse_groups {
        let line = exec("/usr/bin/getent", &["group".into(), name.into()])
            .await
            .with_context(|| format!("no group {name}"))?;
        refused_gids.push(line.split(':').nth(2).context("no gid")?.parse()?);
    }
    let keep = match &set.enforce {
        None => None,
        Some(names) => {
            // The daemon needs the cards for `nvidia-smi`.
            let mut uids = BTreeSet::from([allowed_uid]);
            for name in names {
                uids.insert(passwd(name).await?.0);
            }
            Some(uids)
        }
    };
    let socket = set.run_dir.join("sock");
    match std::fs::DirBuilder::new()
        .mode(0o700)
        .create(set.run_dir.join("spec"))
    {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e).context("spec directory"),
        _ => {}
    }
    // Specs left by a helper that died hold secrets and block their id. Marks stay.
    for left in std::fs::read_dir(set.run_dir.join("spec"))?.flatten() {
        if left.path().extension().is_none() {
            let _ = std::fs::remove_file(left.path());
        }
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).with_context(|| socket.display().to_string())?;
    // The group is ours (vramd, from the unit); the directory keeps others out.
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o660))?;
    let helper = Arc::new(Helper {
        set,
        exe: std::env::current_exe()?,
        allowed_uid,
        refused_gids,
        keep,
        nodes: Default::default(),
    });
    // Close what a boot left open, or closed to `keep` too, before the daemon
    // speaks. Closed nodes with an ACL keep their grants: jobs may be running.
    if let Some(keep) = &helper.keep {
        if let Err(e) = helper.set_access(keep, &BTreeMap::new(), true) {
            eprintln!("vramd helper: devices: {e:#}");
        }
    }
    eprintln!("vramd helper: {} for uid {allowed_uid}", socket.display());
    serve(helper, listener).await
}

/// Requests served at once.
const SLOTS: usize = 32;

async fn serve(helper: Arc<Helper>, listener: UnixListener) -> Result<()> {
    let slots = Arc::new(Semaphore::new(SLOTS));
    let mut term = signal(SignalKind::terminate())?;
    loop {
        let next = async {
            let slot = slots.clone().acquire_owned().await?;
            anyhow::Ok((slot, listener.accept().await?.0))
        };
        let (slot, stream) = tokio::select! {
            next = next => next?,
            _ = term.recv() => break,
        };
        let helper = helper.clone();
        tokio::spawn(async move {
            if let Err(e) = helper.connection(stream).await {
                eprintln!("vramd helper: connection: {e:#}");
            }
            drop(slot);
        });
    }
    // Finish what was asked: a job left half started would count as failed.
    drop(listener);
    let rest = slots.acquire_many(SLOTS as u32);
    let _ = tokio::time::timeout(Duration::from_secs(5), rest).await;
    Ok(())
}

/// Send one request to the helper; the bytes are the chunk of a `log` reply.
pub async fn call(socket: &Path, request: &Request) -> Result<(Reply, Vec<u8>)> {
    let mut stream = UnixStream::connect(socket)
        .await
        .with_context(|| socket.display().to_string())?;
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    // A refusal may arrive before everything is written; read it anyway.
    let sent = stream.write_all(&line).await;
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    reader.read_line(&mut head).await?;
    if head.is_empty() {
        sent?;
        bail!("the helper closed the connection");
    }
    let reply: Reply = serde_json::from_str(&head)?;
    if reply.disk_full {
        let full = std::io::Error::from_raw_os_error(libc::ENOSPC);
        return Err(full).with_context(|| format!("helper: {}", reply.error));
    }
    if !reply.ok {
        bail!("helper: {}", reply.error);
    }
    let mut data = Vec::new();
    reader.take(reply.len).read_to_end(&mut data).await?;
    Ok((reply, data))
}

impl Helper {
    async fn connection(&self, stream: UnixStream) -> Result<()> {
        // Kernel-supplied, so it cannot be claimed.
        let allowed = stream.peer_cred()?.uid() == self.allowed_uid;
        let mut stream = BufReader::new(stream);
        let result = if allowed {
            let mut line = Vec::new();
            let mut limited = (&mut stream).take(MAX_SPEC + 1);
            let read = limited.read_until(b'\n', &mut line);
            tokio::time::timeout(Duration::from_secs(10), read).await??;
            if line.len() as u64 > MAX_SPEC {
                Err(anyhow::anyhow!("request too large"))
            } else {
                match serde_json::from_slice(&line) {
                    Ok(request) => self.handle(request).await,
                    Err(e) => Err(anyhow::anyhow!("bad request: {e}")),
                }
            }
        } else {
            Err(anyhow::anyhow!("caller not allowed"))
        };
        let (reply, data) = result.unwrap_or_else(|e| {
            let error = format!("{e:#}");
            let reply = Reply {
                error,
                disk_full: runner::disk_full(&e),
                ..Reply::default()
            };
            (reply, Vec::new())
        });
        let mut out = serde_json::to_vec(&reply)?;
        out.push(b'\n');
        out.extend(data);
        // A caller that does not read must not keep its slot.
        let send = async {
            stream.write_all(&out).await?;
            stream.shutdown().await
        };
        tokio::time::timeout(Duration::from_secs(10), send).await??;
        // Closing with unread input would reset the connection and lose the reply.
        let mut rest = stream.take(4 * MAX_SPEC);
        let mut sink = tokio::io::sink();
        let drain = tokio::io::copy(&mut rest, &mut sink);
        let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
        Ok(())
    }

    async fn handle(&self, request: Request) -> Result<(Reply, Vec<u8>)> {
        let mut reply = Reply {
            ok: true,
            ..Reply::default()
        };
        let mut data = Vec::new();
        match request {
            Request::Start {
                id,
                uid,
                gid,
                grant,
                grace_s,
                spec,
            } => {
                check_id(id)?;
                let groups = self.groups(uid).await?;
                if !groups.contains(&gid) {
                    bail!("gid {gid} is not one of the groups of uid {uid}");
                }
                check_grant(&grant, false)?;
                spec.check()?;
                // systemd reads a stop timeout of 0 as "wait for ever".
                if !(1..=crate::policy::MAX_GRACE_S).contains(&grace_s) {
                    bail!("grace out of range");
                }
                let devices = self.devices(&grant.gpus)?;
                self.start(id, (uid, gid), &grant, grace_s, &spec, &devices)
                    .await?;
                eprintln!("vramd helper: started job {id} as uid {uid}");
            }
            Request::Adopt {
                id,
                uid,
                pid,
                grant,
                bare_hold,
            } => {
                check_id(id)?;
                self.groups(uid).await?;
                check_grant(&grant, bare_hold)?;
                let devices = self.devices(&grant.gpus)?;
                // Taken before the checks, to tell afterwards that the pid was not reused.
                let handle = pidfd(pid)?;
                let adoption = adopt(id, uid, pid, &grant, &devices);
                self.marked(id, &handle, adoption).await?;
                eprintln!("vramd helper: adopted pid {pid} of uid {uid} as {id}");
            }
            Request::Signal { id, kind, force } => {
                check_id(id)?;
                let signal = if force { "SIGKILL" } else { "SIGTERM" };
                let unit = kind.unit(id);
                if self.is_tainted(id, kind) {
                    bail!("{unit} may hold a foreign process; not signalling it");
                }
                systemctl(&["kill", "--kill-whom=all", "-s", signal, &unit]).await?;
            }
            Request::Reap { id, kind } => {
                check_id(id)?;
                self.reap(id, kind).await?;
            }
            Request::Unlog { logs } => self.unlog(&logs)?,
            Request::Devices { cards } => {
                let uids = cards.values().flatten();
                if cards.len() > MAX_CARDS as usize || uids.clone().count() > 1024 {
                    bail!("too many cards or users");
                }
                if let Some(uid) = uids.copied().find(|u| !ordinary(*u)) {
                    bail!("uid {uid} is not an ordinary user");
                }
                if let Some(keep) = &self.keep {
                    self.set_access(keep, &cards, false)?;
                    reply.enforced = true;
                }
            }
            Request::Service { name, start } => self.service(&name, start).await?,
            Request::Show {} => {
                let text = systemctl(&[
                    "show",
                    "--all",
                    "-p",
                    "Id,ActiveState,SubState,Result,ExecMainCode,ExecMainStatus,ControlGroup,User",
                    "vramd-job-*.service",
                    "vramd-run-*.scope",
                ])
                .await?;
                reply.units = parse_units(&text);
                for unit in &mut reply.units {
                    if let Some(uid) = unit.uid {
                        let meta = std::fs::symlink_metadata(self.log(unit.id, uid));
                        unit.log_bytes = meta.map_or(0, |m| m.len());
                    }
                }
            }
            Request::Services {} => {
                // All at once: a user's manager that hangs costs only that user.
                let mut asked = tokio::task::JoinSet::new();
                for s in self.services()? {
                    asked.spawn(async move {
                        let show = ["show", "-p", "ActiveState", "--value"];
                        let state = control(&s.control, STATE_S, &show).await;
                        Some((s.name, state.ok()?.trim().to_string()))
                    });
                }
                reply.services = asked.join_all().await.into_iter().flatten().collect();
            }
            Request::Log {
                id,
                uid,
                offset,
                max,
            } => {
                check_id(id)?;
                (reply.offset, data) =
                    read_log(&self.log(id, uid), offset, max.min(MAX_LOG_CHUNK))?;
                reply.len = data.len() as u64;
            }
        }
        Ok((reply, data))
    }

    /// Units and their users come from a file only root can write.
    fn services(&self) -> Result<Vec<Service>> {
        let file = &self.set.config;
        std::fs::metadata(file)?;
        if !root_only(file) {
            bail!(
                "{} and its directories must be writable by root alone",
                file.display()
            );
        }
        Ok(Config::load(file)?.services)
    }

    async fn service(&self, name: &str, start: bool) -> Result<()> {
        let mut services = self.services()?.into_iter();
        let found = services.find(|s| s.name == name);
        let s = found.with_context(|| format!("no service {name:?} in the configuration"))?;
        // A start blocks, so that a failure says why, for as long as the config allows.
        let (verb, limit) = match start {
            true => ("start", s.start_timeout_s),
            false => ("stop", EXEC_S),
        };
        control(&s.control, limit, &[verb]).await.map(drop)
    }

    /// The owner is in the name, so a reused id never shows another user's log.
    fn log(&self, id: u64, uid: u32) -> PathBuf {
        self.set.log_dir.join(format!("{id}.{uid}.log"))
    }

    fn spec(&self, id: u64) -> PathBuf {
        self.set.run_dir.join("spec").join(id.to_string())
    }

    async fn start(
        &self,
        id: u64,
        (uid, gid): (u32, u32),
        grant: &Grant,
        grace_s: u64,
        spec: &Spec,
        devices: &[String],
    ) -> Result<()> {
        let path = self.spec(id);
        // create_new follows no link, and fails while another start of this id
        // is under way; reaping the id clears a leftover.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .context("create job spec")?;
        // Whatever happens in here, the spec is removed afterwards.
        let result = async {
            file.write_all(&serde_json::to_vec(spec)?)?;
            let log = self.log(id, uid);
            // The job's user owns the log, so `>/dev/stderr` can reopen it; the group
            // (ours) lets us read it, and the directory keeps everyone else out.
            match std::fs::OpenOptions::new()
                .append(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&log)
            {
                Ok(file) => {
                    // The mode first: after the chown the file is no longer ours to change.
                    file.set_permissions(std::fs::Permissions::from_mode(0o640))?;
                    fchown(&file, Some(uid), None).context("chown log")?;
                }
                // A requeue: left as it is, and systemd appends to it.
                Err(e)
                    if e.kind() == ErrorKind::AlreadyExists
                        && std::fs::symlink_metadata(&log)?.is_file() => {}
                Err(e) => return Err(e).context("create log"),
            }
            let log = log.display();
            let mut properties = vec![
                format!("User={uid}"),
                format!("Group={gid}"),
                // systemd-run returns after exec, so stdin is open and the file can go.
                "Type=exec".into(),
                "RemainAfterExit=yes".into(),
                "KillMode=control-group".into(),
                format!("StandardInput=file:{}", path.display()),
                format!("StandardOutput=append:{log}"),
                format!("StandardError=append:{log}"),
                format!("TimeoutStopSec={grace_s}"),
                format!("OOMScoreAdjust={}", runner::oom_score(grant.class)),
                format!("TasksMax={TASKS_MAX}"),
                "DevicePolicy=closed".into(),
            ];
            properties.extend(devices.iter().map(|d| format!("DeviceAllow={d} rw")));
            if !grant.limits.cpu_list.is_empty() {
                let list: Vec<String> = grant.limits.cpu_list.iter().map(u32::to_string).collect();
                properties.push(format!("AllowedCPUs={}", list.join(",")));
            }
            let mut args: Vec<String> = vec![
                "--quiet".into(),
                format!("--unit={}", UnitKind::Job.unit(id)),
                "--slice=vramd.slice".into(),
            ];
            args.extend(properties.into_iter().flat_map(|p| ["-p".to_string(), p]));
            args.extend(runner::properties(&grant.limits, grant.class));
            args.push("--".into());
            args.push(self.exe.display().to_string());
            args.push("job-exec".into());
            let started = exec("/usr/bin/systemd-run", &args).await;
            // It fails without a word when the job ended, in error, before systemd
            // saw the start through. Such a job did run: its unit has the result.
            match started {
                Err(e) if e.to_string().ends_with(": exit status: 1 ") => {
                    let unit = UnitKind::Job.unit(id);
                    let show = ["show", "-p", "Id,ExecMainCode,ExecMainStatus", &unit];
                    let units = parse_units(&systemctl(&show).await?);
                    // 200 to 245: systemd could not set the process up.
                    let ran =
                        |u: &Unit| u.code > 1 || u.code == 1 && !(200..=245).contains(&u.status);
                    units.iter().any(ran).then_some(()).ok_or(e)
                }
                started => started.map(drop),
            }
        }
        .await;
        let _ = std::fs::remove_file(&path);
        result
    }

    /// Never waits for systemd to finish: a process stuck in the kernel (a hung
    /// GPU) can keep a unit stopping for a long time.
    async fn reap(&self, id: u64, kind: UnitKind) -> Result<()> {
        let unit = kind.unit(id);
        // Each fails harmlessly on a unit that is already gone; the loop checks.
        // A tainted scope is never killed; it goes away when its processes end.
        if !self.is_tainted(id, kind) {
            let _ = systemctl(&["kill", "--kill-whom=all", "-s", "SIGKILL", &unit]).await;
            let _ = systemctl(&["stop", "--no-block", &unit]).await;
        }
        let mut state = String::new();
        for _ in 0..30 {
            let _ = systemctl(&["reset-failed", &unit]).await;
            state = systemctl(&["show", "-p", "ActiveState", "--value", &unit]).await?;
            if state.trim() == "inactive" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if state.trim() != "inactive" {
            bail!("{unit} is still {}", state.trim());
        }
        // Only this kind's: the other unit of the id may still be there.
        let _ = std::fs::remove_file(match kind {
            UnitKind::Job => self.spec(id),
            UnitKind::Run => self.taint(id),
        });
        Ok(())
    }

    /// The groups of a user who may have jobs.
    async fn groups(&self, uid: u32) -> Result<Vec<u32>> {
        let user = check_user(uid).await?;
        let groups = exec("/usr/bin/id", &["-G".into(), "--".into(), user]).await?;
        let groups: Vec<u32> = (groups.split_whitespace().map(str::parse))
            .collect::<Result<_, _>>()
            .context("cannot read the group list")?;
        if groups.iter().any(|g| self.refused_gids.contains(g)) {
            bail!("uid {uid} is in a group that may not have jobs");
        }
        Ok(groups)
    }

    /// Only unlinks: a link in a log's place goes, not what it points at. A job
    /// that is starting or still has processes keeps its log.
    fn unlog(&self, logs: &[(u64, u32)]) -> Result<()> {
        if logs.len() > PRUNE_BATCH as usize {
            bail!("too many logs");
        }
        let mut failed = None;
        for &(id, uid) in logs {
            let unit = UnitKind::Job.unit(id);
            let done = if self.spec(id).exists() || self.set.slice.join(&unit).exists() {
                Err(anyhow::anyhow!("{unit} is still running"))
            } else {
                match std::fs::remove_file(self.log(id, uid)) {
                    Err(e) if e.kind() != ErrorKind::NotFound => Err(e).context("remove log"),
                    _ => Ok(()),
                }
            };
            if let Err(e) = done {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Run `adoption` with the scope tainted, so that a helper that dies on the
    /// way leaves it alone; the mark goes if the pid turns out to have lived.
    async fn marked(
        &self,
        id: u64,
        pid: &OwnedFd,
        adoption: impl std::future::Future<Output = Result<()>>,
    ) -> Result<()> {
        let was = self.is_tainted(id, UnitKind::Run);
        std::fs::write(self.taint(id), b"").context("record taint")?;
        let result = adoption.await;
        if exited(pid) {
            bail!("the process exited while it was being adopted");
        }
        if !was {
            std::fs::remove_file(self.taint(id)).context("clear taint")?;
        }
        result
    }

    /// Marks a scope that may hold some other process than the one asked for.
    fn taint(&self, id: u64) -> PathBuf {
        self.set.run_dir.join("spec").join(format!("{id}.taint"))
    }

    fn is_tainted(&self, id: u64, kind: UnitKind) -> bool {
        matches!(kind, UnitKind::Run) && self.taint(id).exists()
    }

    /// `keep` may open every NVIDIA node, and each uid in `wanted` its cards
    /// and the shared nodes. `keep_grants` leaves closed nodes with an ACL alone.
    fn set_access(
        &self,
        keep: &BTreeSet<u32>,
        wanted: &BTreeMap<String, Vec<u32>>,
        keep_grants: bool,
    ) -> Result<()> {
        let _one = self.nodes.lock().unwrap();
        // Without the driver's list no card can be named, so all of them close.
        let found = cards(&self.set.gpu_proc);
        let known = found.as_deref().unwrap_or_default();
        let of = |minor: u32| {
            let uuid = &known.iter().find(|c| c.1 == minor)?.0;
            wanted.get(uuid)
        };
        let mut shared = keep.clone();
        shared.extend(known.iter().filter_map(|c| of(c.1)).flatten());
        let mut failed = None;
        // One bad node must not keep the others from being revoked.
        for (name, minor) in nvidia_nodes(&self.set.dev)? {
            let uids = match minor {
                Some(m) => keep
                    .iter()
                    .chain(of(m).into_iter().flatten())
                    .copied()
                    .collect(),
                None => shared.clone(),
            };
            let node = self.set.dev.join(name);
            if let Err(e) = restrict(&node, &uids, keep_grants) {
                failed.get_or_insert(e);
            }
        }
        match failed {
            Some(e) => Err(e),
            None if wanted.is_empty() => Ok(()),
            None => found.map(drop),
        }
    }

    /// Device nodes a unit with these cards may open. None on a machine without
    /// NVIDIA devices; the policy stays closed there too.
    fn devices(&self, gpus: &[String]) -> Result<Vec<String>> {
        let dev = &self.set.dev;
        if gpus.is_empty() || !dev.join("nvidiactl").exists() {
            return Ok(Vec::new());
        }
        let mut nodes: Vec<PathBuf> = SHARED_NODES
            .iter()
            .map(|n| dev.join(n))
            .filter(|p| p.exists())
            .collect();
        let cards = cards(&self.set.gpu_proc)?;
        for uuid in gpus {
            let (_, minor, bus) = cards
                .iter()
                .find(|c| &c.0 == uuid)
                .context("no card with that UUID")?;
            let node = dev.join(format!("nvidia{minor}"));
            if !node.exists() {
                bail!("{} is missing", node.display());
            }
            nodes.push(node);
            // The render node of the same PCI device, for Vulkan and EGL.
            if let Ok(entries) = std::fs::read_dir(format!("/sys/bus/pci/devices/{bus}/drm")) {
                for name in entries.flatten().map(|e| e.file_name()) {
                    let node = dev.join("dri").join(&name);
                    if name.to_string_lossy().starts_with("renderD") && node.exists() {
                        nodes.push(node);
                    }
                }
            }
        }
        let mut out: Vec<String> = nodes.iter().map(|p| p.display().to_string()).collect();
        out.push("char-pts".into());
        Ok(out)
    }
}

/// (UUID, device minor, PCI address) of each card, as the driver reports them.
fn cards(proc: &Path) -> Result<Vec<(String, u32, String)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(proc).context("list cards")? {
        let entry = entry?;
        let text = std::fs::read_to_string(entry.path().join("information"))?;
        let field = |key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key))
                .map(str::trim)
        };
        if let (Some(uuid), Some(minor)) = (field("GPU UUID:"), field("Device Minor:")) {
            let bus = entry.file_name().to_string_lossy().into_owned();
            out.push((uuid.to_string(), minor.parse()?, bus));
        }
    }
    Ok(out)
}

/// The NVIDIA nodes under `dev`, with the card's minor for a per-card one.
pub(crate) fn nvidia_nodes(dev: &Path) -> Result<Vec<(String, Option<u32>)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dev).with_context(|| dev.display().to_string())? {
        let Ok(name) = entry?.file_name().into_string() else {
            continue;
        };
        let minor = name.strip_prefix("nvidia").and_then(|n| n.parse().ok());
        if minor.is_some() || SHARED_NODES.contains(&name.as_str()) {
            out.push((name, minor));
        }
    }
    out.sort();
    Ok(out)
}

/// Set a node's ACL to: root and `uids` read and write, nobody else. Its mode
/// then reads 0660 (the group bits show the mask), which `nvidia-modprobe`
/// leaves alone if the driver is configured for 0660 root:root.
fn restrict(node: &Path, uids: &BTreeSet<u32>, keep_grants: bool) -> Result<()> {
    let meta = std::fs::symlink_metadata(node).with_context(|| node.display().to_string())?;
    if !meta.file_type().is_char_device() {
        bail!("{} is not a device node", node.display());
    }
    // The kernel's format: version 2, then (tag, permissions, id) in tag order.
    let mut acl = 2u32.to_le_bytes().to_vec();
    let mut entry = |tag: u16, perm: u16, id: u32| {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        acl.extend(id.to_le_bytes());
    };
    entry(0x01, 6, u32::MAX); // owner
    for uid in uids {
        entry(0x02, 6, *uid);
    }
    entry(0x04, 0, u32::MAX); // owning group
    entry(0x10, 6, u32::MAX); // mask
    entry(0x20, 0, u32::MAX); // others
    let path = std::ffi::CString::new(node.as_os_str().as_bytes())?;
    let name = c"system.posix_acl_access";
    // SAFETY: two NUL-terminated strings; a size of 0 writes nothing.
    let has_acl =
        unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) } > 0;
    if keep_grants && has_acl && meta.permissions().mode() & 0o007 == 0 {
        return Ok(());
    }
    // SAFETY: two NUL-terminated strings and a buffer of the given length, all
    // alive during the call. `l`: a link put in the node's place is not followed.
    let done = unsafe {
        libc::lsetxattr(
            path.as_ptr(),
            name.as_ptr(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    };
    if done != 0 {
        let error = std::io::Error::last_os_error();
        return Err(error).with_context(|| format!("set the ACL of {}", node.display()));
    }
    Ok(())
}

fn check_id(id: u64) -> Result<()> {
    if id == 0 {
        bail!("bad id");
    }
    Ok(())
}

/// Not root, not a system account, not `nobody`, not a systemd dynamic user.
pub(crate) fn ordinary(uid: u32) -> bool {
    uid >= MIN_UID && !(61184..=65535).contains(&uid) && uid < i32::MAX as u32
}

/// The user's name, if jobs may run as `uid`.
async fn check_user(uid: u32) -> Result<String> {
    if !ordinary(uid) {
        bail!("uid {uid} is not an ordinary user");
    }
    let (found, gid, name) = passwd(&uid.to_string()).await?;
    if found != uid || gid == 0 {
        bail!("uid {uid} may not run jobs");
    }
    Ok(name)
}

/// (uid, primary gid, name) by name or uid. `getent` also sees LDAP and friends.
async fn passwd(key: &str) -> Result<(u32, u32, String)> {
    let line = exec("/usr/bin/getent", &["passwd".into(), key.into()])
        .await
        .with_context(|| format!("no user {key}"))?;
    let mut fields = line.split(':');
    let name = fields.next().unwrap_or_default().to_string();
    let mut ids = fields.skip(1).map(str::parse);
    match (ids.next(), ids.next()) {
        (Some(Ok(uid)), Some(Ok(gid))) => Ok((uid, gid, name)),
        _ => bail!("cannot read the user database entry for {key}"),
    }
}

fn check_grant(grant: &Grant, unlimited_ok: bool) -> Result<()> {
    let l = &grant.limits;
    if !unlimited_ok && (l.cpus == 0 || l.ram_mib == 0) {
        bail!("a job needs a CPU and a RAM limit");
    }
    if l.cpus > MAX_CPUS
        || l.ram_mib > MAX_MIB
        || l.cpu_list.len() > MAX_CPUS as usize
        || l.cpu_list.iter().any(|c| *c >= MAX_CPUS)
        || grant.gpus.len() > MAX_CARDS as usize
    {
        bail!("limits out of range");
    }
    Ok(())
}

/// A live process of `uid`: real, effective, saved and
/// filesystem uid must all match, so a setuid program is left alone.
fn check_process(pid: u32, uid: u32) -> Result<()> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).context("no process")?;
    let field = |key: &str| status.lines().find_map(|l| l.strip_prefix(key));
    let uids = field("Uid:").context("no uid")?;
    let all_theirs = uids.split_whitespace().all(|u| u.parse() == Ok(uid));
    if !all_theirs || field("Tgid:").and_then(|t| t.trim().parse().ok()) != Some(pid) {
        bail!("pid {pid} is not a process of uid {uid}");
    }
    if field("State:").is_none_or(|s| s.trim_start().starts_with(['Z', 'X'])) {
        bail!("pid {pid} has exited");
    }
    Ok(())
}

fn exited(pidfd: &OwnedFd) -> bool {
    let mut fd = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd that outlives the call, which does not wait.
    unsafe { libc::poll(&mut fd, 1, 0) != 0 }
}

/// Children would stay outside the scope when their parent is moved.
fn childless(pid: u32) -> Result<()> {
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).context("no process")? {
        if !std::fs::read_to_string(task?.path().join("children"))?.is_empty() {
            bail!("pid {pid} already has children");
        }
    }
    Ok(())
}

/// Whether only root can change what this file says, or put another in its place.
pub(crate) fn root_only(file: &Path) -> bool {
    let safe = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0);
    // By either name, should it be a link.
    (file.canonicalize()).is_ok_and(|real| file.ancestors().chain(real.ancestors()).all(safe))
}

/// A handle that keeps naming this process even if its pid is used again.
fn pidfd(pid: u32) -> Result<OwnedFd> {
    // SAFETY: pidfd_open takes two integers and touches no memory of ours.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("no process");
    }
    // SAFETY: the kernel just returned this descriptor and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// `systemd-run --scope` cannot take an existing process, so ask PID 1 directly.
async fn adopt(id: u64, uid: u32, pid: u32, grant: &Grant, devices: &[String]) -> Result<()> {
    if pid <= 1 {
        bail!("bad pid");
    }
    check_process(pid, uid)?;
    childless(pid)?;
    let unit = UnitKind::Run.unit(id);
    let l = &grant.limits;
    let weight = runner::cpu_weight(grant.class);
    let mut props: Vec<Vec<String>> = Vec::new();
    let mut prop = |name: &str, signature: &str, values: &[String]| {
        let mut p = vec![name.to_string(), signature.to_string()];
        p.extend_from_slice(values);
        props.push(p);
    };
    // busctl cannot pass a pidfd (PIDFDs=), hence the caller's check afterwards.
    prop("PIDs", "au", &["1".into(), pid.to_string()]);
    prop("Slice", "s", &["vramd.slice".into()]);
    prop("CollectMode", "s", &["inactive-or-failed".into()]);
    prop("CPUWeight", "t", &[weight.to_string()]);
    prop("TasksMax", "t", &[TASKS_MAX.to_string()]);
    if l.cpus > 0 {
        let usec = u64::from(l.cpus) * 1_000_000;
        prop("CPUQuotaPerSecUSec", "t", &[usec.to_string()]);
    }
    if l.ram_mib > 0 {
        prop("MemoryMax", "t", &[(l.ram_mib << 20).to_string()]);
        prop("MemorySwapMax", "t", &["0".into()]);
    }
    if let Some(top) = l.cpu_list.iter().max() {
        let mut mask = vec![0u8; *top as usize / 8 + 1];
        for c in &l.cpu_list {
            mask[*c as usize / 8] |= 1 << (c % 8);
        }
        let mut values = vec![mask.len().to_string()];
        values.extend(mask.iter().map(u8::to_string));
        prop("AllowedCPUs", "ay", &values);
    }
    prop("DevicePolicy", "s", &["closed".into()]);
    let mut allow = vec![devices.len().to_string()];
    allow.extend(devices.iter().flat_map(|d| [d.clone(), "rw".into()]));
    prop("DeviceAllow", "a(ss)", &allow);

    let mut args: Vec<String> = [
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        &unit,
        "fail",
    ]
    .map(String::from)
    .to_vec();
    args.push(props.len().to_string());
    args.extend(props.into_iter().flatten());
    args.push("0".into());
    exec("/usr/bin/busctl", &args).await?;

    // The call only queues the job. Reply once the process is really inside.
    let inside = format!("0::/vramd.slice/{unit}");
    for _ in 0..250 {
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup"));
        if cgroup.is_ok_and(|c| c.trim_end() == inside) {
            return Ok(());
        }
        check_process(pid, uid)?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    bail!("pid {pid} never reached {unit}")
}

fn read_log(path: &Path, offset: u64, max: u32) -> Result<(u64, Vec<u8>)> {
    // The directory is root's; this is only a second guard. NONBLOCK: never hang on a FIFO.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("open log")?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("the log is not a file");
    }
    let start = offset.min(meta.len());
    file.seek(SeekFrom::Start(start))?;
    let mut data = Vec::new();
    file.take(max.into()).read_to_end(&mut data)?;
    Ok((start, data))
}

fn parse_units(text: &str) -> Vec<Unit> {
    text.split("\n\n")
        .filter_map(|block| {
            let get = |key: &str| {
                block
                    .lines()
                    .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                    .unwrap_or_default()
            };
            let name = get("Id");
            let (id, _) = UnitKind::parse(name)?;
            Some(Unit {
                id,
                name: name.into(),
                active: get("ActiveState").into(),
                sub: get("SubState").into(),
                result: get("Result").into(),
                code: get("ExecMainCode").parse().unwrap_or(0),
                status: get("ExecMainStatus").parse().unwrap_or(0),
                cgroup: get("ControlGroup").into(),
                uid: get("User").parse().ok(),
                log_bytes: 0,
            })
        })
        .collect()
}

/// `systemctl ARGS` on the unit of a configured service, as whoever runs it.
async fn control(control: &Control, limit_s: u64, args: &[&str]) -> Result<String> {
    let Control::Systemd { systemd, user } = control else {
        bail!("not a systemd service");
    };
    let mut all = Vec::new();
    if let Some(user) = user {
        all.extend(["--user".into(), format!("--machine={user}@.host")]);
    }
    all.extend(args.iter().chain(&["--", systemd]).map(|a| a.to_string()));
    exec_within(limit_s, "/usr/bin/systemctl", &all).await
}

async fn systemctl(args: &[&str]) -> Result<String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    exec("/usr/bin/systemctl", &args).await
}

/// Longer than systemd's own start timeout; nothing but a server waits longer.
const EXEC_S: u64 = 120;
/// For the state of a service: less than the daemon waits for all of them.
const STATE_S: u64 = 8;

/// An absolute program, no inherited environment, no shell.
async fn exec(program: &str, args: &[String]) -> Result<String> {
    exec_within(EXEC_S, program, args).await
}

async fn exec_within(limit_s: u64, program: &str, args: &[String]) -> Result<String> {
    let mut c = Command::new(program);
    c.args(args)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(limit_s), c.output())
        .await
        .with_context(|| format!("{program} timed out"))?
        .with_context(|| program.to_string())?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        bail!("{program}: {} {}", out.status, why.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ordinary_users() {
        for uid in [0, 1, 999, 61184, 65534, 65535, u32::MAX] {
            assert!(!ordinary(uid), "{uid}");
        }
        assert!(ordinary(1000) && ordinary(100_000));
    }

    #[test]
    fn requests_are_strict() {
        let parse = |s: &str| serde_json::from_str::<Request>(s);
        assert!(parse(r#"{"verb":"show"}"#).is_ok());
        assert!(parse(r#"{"verb":"services"}"#).is_ok());
        assert!(parse(r#"{"verb":"log","id":1,"uid":1000,"max":10}"#).is_ok());
        for bad in [
            r#"{"verb":"show","extra":1}"#,
            r#"{"verb":"services","name":"ssh"}"#,
            r#"{"verb":"services","unit":"ssh.service"}"#,
            r#"{"verb":"exec","cmd":"id"}"#,
            r#"{"verb":"signal","id":"1;id","kind":"job","force":true}"#,
            r#"{"verb":"signal","id":-1,"kind":"job","force":true}"#,
            r#"{"verb":"signal","id":1,"kind":"ssh.service","force":true}"#,
            r#"{"verb":"reap","id":1,"kind":"job","unit":"ssh.service"}"#,
            r#"{"verb":"unlog","logs":["/etc/shadow"]}"#,
            r#"{"verb":"unlog","logs":[[1,1000]],"dir":"/etc"}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reads_units_and_cards() {
        let units = parse_units(
            "Id=vramd-job-7.service\nActiveState=failed\nSubState=failed\nExecMainCode=1\nExecMainStatus=3\n\nId=ssh.service\n\nId=vramd-run-9.scope\nControlGroup=/vramd.slice/vramd-run-9.scope\n",
        );
        assert_eq!(units.len(), 2);
        assert_eq!((units[0].id, units[0].status), (7, 3));
        assert_eq!(units[1].cgroup, "/vramd.slice/vramd-run-9.scope");

        let dir = tempfile::tempdir().unwrap();
        let card = dir.path().join("0000:01:00.0");
        std::fs::create_dir(&card).unwrap();
        let info = "Model: \t x\nGPU UUID: \t GPU-ab\nDevice Minor: \t 1\n";
        std::fs::write(card.join("information"), info).unwrap();
        assert_eq!(
            cards(dir.path()).unwrap(),
            [("GPU-ab".into(), 1, "0000:01:00.0".into())]
        );
    }

    #[test]
    fn reads_a_chunk_and_follows_no_link() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("1.log");
        std::fs::write(&log, "0123456789").unwrap();
        assert_eq!(read_log(&log, 2, 3).unwrap(), (2, b"234".to_vec()));
        assert_eq!(read_log(&log, 99, 3).unwrap(), (10, b"".to_vec()));
        let link = dir.path().join("2.log");
        std::os::unix::fs::symlink(&log, &link).unwrap();
        assert!(read_log(&link, 0, 3).is_err());
    }

    #[tokio::test]
    async fn refuses_other_callers_and_answers_its_own() {
        // SAFETY: getuid() takes no arguments and cannot fail.
        let me = unsafe { libc::getuid() };
        let dir = tempfile::tempdir().unwrap();
        let log = Request::Log {
            id: 1,
            uid: 1000,
            offset: 0,
            max: 100,
        };
        std::fs::write(dir.path().join("1.1000.log"), "hello").unwrap();
        for (i, allowed_uid) in [me, me + 1].into_iter().enumerate() {
            let socket = dir.path().join(format!("sock{i}"));
            let helper = Arc::new(Helper {
                set: Settings {
                    config: "/nonexistent".into(),
                    run_dir: dir.path().into(),
                    log_dir: dir.path().into(),
                    gpu_proc: dir.path().into(),
                    dev: dir.path().into(),
                    slice: dir.path().into(),
                    enforce: None,
                },
                exe: PathBuf::new(),
                allowed_uid,
                refused_gids: Vec::new(),
                keep: None,
                nodes: Default::default(),
            });
            tokio::spawn(serve(helper, UnixListener::bind(&socket).unwrap()));
            let answer = call(&socket, &log).await;
            if allowed_uid == me {
                assert_eq!(answer.unwrap().1, b"hello");
            } else {
                assert!(answer.unwrap_err().to_string().contains("not allowed"));
            }
        }
    }

    #[test]
    fn a_taint_outlives_the_helper() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("spec")).unwrap();
        let make = || Helper {
            set: Settings {
                config: "/nonexistent".into(),
                run_dir: dir.path().into(),
                log_dir: dir.path().into(),
                gpu_proc: dir.path().into(),
                dev: dir.path().into(),
                slice: dir.path().into(),
                enforce: None,
            },
            exe: PathBuf::new(),
            allowed_uid: 0,
            refused_gids: Vec::new(),
            keep: None,
            nodes: Default::default(),
        };
        assert!(!make().is_tainted(7, UnitKind::Run));
        std::fs::write(make().taint(7), b"").unwrap();
        assert!(make().is_tainted(7, UnitKind::Run));
        assert!(!make().is_tainted(7, UnitKind::Job) && !make().is_tainted(8, UnitKind::Run));
    }

    #[tokio::test]
    async fn an_adoption_is_tainted_until_it_is_seen_to_be_sound() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("spec")).unwrap();
        let helper = Helper {
            set: Settings {
                run_dir: dir.path().into(),
                log_dir: dir.path().into(),
                gpu_proc: dir.path().into(),
                dev: dir.path().into(),
                slice: dir.path().into(),
                enforce: None,
                config: "/nonexistent".into(),
            },
            exe: PathBuf::new(),
            allowed_uid: 0,
            refused_gids: Vec::new(),
            keep: None,
            nodes: Default::default(),
        };
        // A helper that dies here has left the mark behind.
        let adoption = async {
            assert!(helper.is_tainted(7, UnitKind::Run));
            Ok(())
        };
        let me = pidfd(std::process::id()).unwrap();
        helper.marked(7, &me, adoption).await.unwrap();
        assert!(!helper.is_tainted(7, UnitKind::Run));
        // An older mark stays.
        std::fs::write(helper.taint(7), b"").unwrap();
        helper.marked(7, &me, async { Ok(()) }).await.unwrap();
        assert!(helper.is_tainted(7, UnitKind::Run));
        // So does the mark of a process that did not last.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = pidfd(child.id()).unwrap();
        child.wait().unwrap();
        assert!(helper.marked(8, &gone, async { Ok(()) }).await.is_err());
        assert!(helper.is_tainted(8, UnitKind::Run));
    }

    #[tokio::test]
    async fn unlog_removes_logs_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir(at("spec")).unwrap();
        let helper = Helper {
            set: Settings {
                config: "/nonexistent".into(),
                run_dir: dir.path().into(),
                log_dir: dir.path().into(),
                gpu_proc: dir.path().into(),
                dev: dir.path().into(),
                slice: dir.path().into(),
                enforce: None,
            },
            exe: PathBuf::new(),
            allowed_uid: 0,
            refused_gids: Vec::new(),
            keep: None,
            nodes: Default::default(),
        };
        let unlog = |logs| helper.handle(Request::Unlog { logs });
        for name in ["1.1000.log", "2.1000.log", "3.1000.log", "victim"] {
            std::fs::write(at(name), "x").unwrap();
        }
        std::os::unix::fs::symlink(at("victim"), at("4.1000.log")).unwrap();
        // Job 2 has processes and job 3 is being started: the rest still goes.
        std::fs::create_dir(at("vramd-job-2.service")).unwrap();
        std::fs::write(at("spec/3"), "").unwrap();
        let logs = vec![(2, 1000), (3, 1000), (1, 1000), (4, 1000), (5, 1000)];
        let error = unlog(logs).await.unwrap_err().to_string();
        assert!(error.contains("still running"), "{error}");
        assert!(at("2.1000.log").exists() && at("3.1000.log").exists());
        assert!(!at("1.1000.log").exists() && at("4.1000.log").symlink_metadata().is_err());
        assert!(at("victim").exists());
        // A missing log is fine; a batch has a bound.
        unlog(vec![(1, 1000), (5, 1000)]).await.unwrap();
        assert!(unlog(vec![(9, 1000); PRUNE_BATCH as usize + 1])
            .await
            .is_err());
    }
}
