//! Owns the queue. Every tick: probe the machine, reap finished jobs, ask the
//! scheduler what should happen and carry it out.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Notify};

use crate::config::{Config, Control, Service};
use crate::model::{Class, GpuSelect, Request};
use crate::probe::{self, Snapshot};
use crate::proto::{Ask, Event, Kind};
use crate::runner::{JobSpec, Limits, Runner, Usage};
use crate::sched::{self, Gpu, Holder, Host, Waiter};
use crate::service::{Handle, State as Svc};
use crate::status::{self, Status};

const TICK: Duration = Duration::from_millis(500);
const BACKOFF: Duration = Duration::from_secs(30);
const WATCH: Duration = Duration::from_secs(2);
/// Failed health checks in a row before a server counts as dead.
const UNHEALTHY: u32 = 5;
/// Extra time a client has to stop its command before the daemon does it.
const CLIENT_SLACK: Duration = Duration::from_secs(5);
const HISTORY: usize = 100;
/// How long a queued job must look impossible before it is failed.
const NEVER_AFTER: Duration = Duration::from_secs(10);
/// A card's total is `used + free`, which moves a little.
const SLACK_MIB: u64 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Queued,
    Running,
    Stopping,
    Done,
    Failed,
}

impl JobState {
    fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Stopping => "stopping",
            JobState::Done => "done",
            JobState::Failed => "failed",
        }
    }

    fn holds(self) -> bool {
        matches!(self, JobState::Running | JobState::Stopping)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    id: u64,
    ask: Ask,
    state: JobState,
    gpus: Vec<u32>,
    limits: Limits,
    detail: String,
    created: u64,
    /// Cancelled by the user, so do not requeue.
    cancelled: bool,
}

struct Job {
    rec: Record,
    events: Option<mpsc::UnboundedSender<Event>>,
    stop_since: Option<Instant>,
    /// The unit has been started (submit only).
    spawned: bool,
    preempted: bool,
    /// What the client said its command returned (attached only).
    exit: Option<i32>,
    impossible_since: Option<Instant>,
}

impl Job {
    fn new(rec: Record, events: Option<mpsc::UnboundedSender<Event>>) -> Self {
        Job {
            events,
            stop_since: (rec.state == JobState::Stopping).then(Instant::now),
            spawned: rec.state.holds(),
            preempted: false,
            exit: None,
            impossible_since: None,
            rec,
        }
    }

    /// The end of an attached job. Only a reported exit 0, or letting go of a
    /// hold without a command, is success.
    fn settle(&mut self) {
        let stopped = if self.rec.cancelled {
            Some("cancelled")
        } else if self.preempted {
            Some("preempted")
        } else {
            None
        };
        let (state, detail) = match (stopped, self.exit) {
            (Some(why), Some(c)) => (JobState::Failed, format!("{why}, exit {c}")),
            (Some(why), None) => (JobState::Failed, why.into()),
            (None, Some(0)) => (JobState::Done, "exit 0".into()),
            (None, Some(c)) => (JobState::Failed, format!("exit {c}")),
            (None, None) if self.rec.ask.cmd.is_empty() => (JobState::Done, "released".into()),
            (None, None) => (JobState::Failed, "client went away".into()),
        };
        self.stop_since = None;
        self.rec.state = state;
        self.rec.detail = detail;
    }

    fn unit(&self) -> String {
        unit_name(&self.rec)
    }

    fn send(&self, e: Event) {
        if let Some(tx) = &self.events {
            let _ = tx.send(e);
        }
    }
}

fn unit_name(r: &Record) -> String {
    match r.ask.kind {
        Kind::Submit => format!("vramd-job-{}.service", r.id),
        _ => format!("vramd-run-{}.scope", r.id),
    }
}

struct Server {
    cfg: Service,
    handle: Arc<Handle>,
    /// Holds its cards.
    active: bool,
    /// A start or stop command is running.
    busy: bool,
    drain_since: Option<Instant>,
    retry_at: Option<Instant>,
    detail: String,
    /// Who it last made room for. It must not jump back ahead of a job.
    yielded_to: Option<u64>,
    /// Not to be asked to leave until then: stopping it failed.
    keep_until: Option<Instant>,
    failed_checks: u32,
    /// We stopped it. A health check that still answers (a slow shutdown) is
    /// then no reason to think it is back.
    stopped_by_us: bool,
}

impl Server {
    fn unit(&self) -> Option<&str> {
        match &self.cfg.control {
            Control::Systemd(u) => Some(u),
            Control::Command { .. } => None,
        }
    }
}

struct Inner {
    jobs: BTreeMap<u64, Job>,
    servers: Vec<Server>,
    next_id: u64,
    snapshot: Snapshot,
    /// Total VRAM of every card ever read, so that one that stops answering is
    /// not mistaken for one that does not exist.
    cards: BTreeMap<u32, u64>,
    /// There has been a probe that read every card.
    cards_known: bool,
    error: Option<String>,
}

pub struct Daemon {
    pub config: Config,
    runner: Runner,
    dir: PathBuf,
    inner: Mutex<Inner>,
    kick: Notify,
    /// Held for as long as we live: one daemon per state directory.
    _lock: std::fs::File,
}

/// Scheduler ids for services, well away from job ids.
fn server_id(index: usize) -> u64 {
    u64::MAX - index as u64
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Daemon {
    pub fn new(config: Config, dir: PathBuf) -> Result<Arc<Self>> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir.join("jobs")).context("create state dir")?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let lock = lock_dir(&dir)?;
        let saved: Vec<Record> = match std::fs::read(dir.join("jobs.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("jobs.json is damaged")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).context("read jobs.json"),
        };
        // Ids are never reused: unit names and logs are built from them.
        let last: u64 = std::fs::read_to_string(dir.join("last_id"))
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(0);
        let next_id = saved.iter().map(|r| r.id).max().unwrap_or(0).max(last) + 1;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        let rebooted = std::fs::read_to_string(dir.join("boot_id")).is_ok_and(|b| b != boot);
        std::fs::write(dir.join("boot_id"), &boot)?;
        let jobs = saved
            .into_iter()
            .map(|mut rec| {
                let interrupted = rebooted && rec.state.holds() && !rec.cancelled;
                if interrupted && rec.ask.requeue {
                    rec.state = JobState::Queued;
                    rec.gpus.clear();
                    rec.detail = "queued again after a reboot".into();
                }
                (rec.id, Job::new(rec, None))
            })
            .collect();
        let servers = config
            .services
            .iter()
            .map(|cfg| Server {
                cfg: cfg.clone(),
                handle: Handle::new(Svc::Stopped),
                active: false,
                busy: false,
                drain_since: None,
                retry_at: None,
                detail: String::new(),
                yielded_to: None,
                keep_until: None,
                failed_checks: 0,
                stopped_by_us: false,
            })
            .collect();
        Ok(Arc::new(Self {
            runner: Runner::detect(&dir),
            config,
            dir,
            inner: Mutex::new(Inner {
                jobs,
                servers,
                next_id,
                snapshot: Snapshot::default(),
                cards: BTreeMap::new(),
                cards_known: false,
                error: None,
            }),
            kick: Notify::new(),
            _lock: lock,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("daemon state")
    }

    pub fn handles(&self) -> Vec<(Service, Arc<Handle>)> {
        self.lock()
            .servers
            .iter()
            .map(|s| (s.cfg.clone(), s.handle.clone()))
            .collect()
    }

    fn log_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("jobs/{id}.log"))
    }

    fn exit_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("jobs/{id}.exit"))
    }

    /// Put a request in the queue. `events` is set for attached clients.
    pub fn submit(&self, ask: Ask, events: Option<mpsc::UnboundedSender<Event>>) -> Result<u64> {
        if ask.kind == Kind::Submit && (ask.cmd.is_empty() || ask.cwd.is_empty()) {
            bail!("submit needs a command and a working directory");
        }
        if ask.class == Class::Service {
            bail!("the service class is for configured services");
        }
        ask.request.check()?;
        // A hold has no limits, so it may leave RAM and CPUs out.
        if ask.kind != Kind::Hold && (ask.request.ram_mib == 0 || ask.request.cpus == 0) {
            bail!("--ram and --cpus must be above 0");
        }
        let mut inner = self.lock();
        if let Some(reason) = self.impossible(&inner, &ask.request) {
            bail!("{reason}");
        }
        let id = inner.next_id;
        inner.next_id += 1;
        std::fs::write(self.dir.join("last_id"), id.to_string())?;
        let rec = Record {
            id,
            ask,
            state: JobState::Queued,
            gpus: Vec::new(),
            limits: Limits::default(),
            detail: String::new(),
            created: now(),
            cancelled: false,
        };
        let job = Job::new(rec, events);
        job.send(Event::Queued { id });
        inner.jobs.insert(id, job);
        self.save(&inner);
        drop(inner);
        self.kick.notify_one();
        Ok(id)
    }

    /// Why this can never run here, or `None` when in doubt: nothing probed
    /// yet, or cards that could not all be read.
    fn impossible(&self, inner: &Inner, req: &Request) -> Option<String> {
        let snap = &inner.snapshot;
        if snap.cpus == 0 {
            return None;
        }
        let mut req = req.clone();
        if !inner.cards_known {
            req.gpus = GpuSelect::None;
        }
        let gpus = inner.cards.iter().map(|(&index, &total)| Gpu {
            index,
            total_mib: total.saturating_add(SLACK_MIB),
            free_mib: 0,
            online: true,
        });
        let host = Host {
            gpus: gpus.collect(),
            ram_total_mib: snap.ram_total_mib,
            ram_available_mib: 0,
            cpus: snap.cpus,
        };
        sched::never_fits(&host, &self.config.headroom.headroom(), &req)
    }

    /// Fail queued jobs that got in before the machine was known, or that it
    /// has since become too small for.
    fn refuse_impossible(&self, inner: &mut Inner) -> bool {
        let verdicts: Vec<(u64, Option<String>)> = inner
            .jobs
            .values()
            .filter(|j| j.rec.state == JobState::Queued)
            .map(|j| (j.rec.id, self.impossible(inner, &j.rec.ask.request)))
            .collect();
        let mut changed = false;
        for (id, verdict) in verdicts {
            let Some(job) = inner.jobs.get_mut(&id) else {
                continue;
            };
            let Some(reason) = verdict else {
                job.impossible_since = None;
                continue;
            };
            if job
                .impossible_since
                .get_or_insert_with(Instant::now)
                .elapsed()
                < NEVER_AFTER
            {
                continue;
            }
            job.send(Event::Waiting {
                reason: reason.clone(),
            });
            job.send(Event::Revoke { grace_s: 0 });
            job.events = None;
            job.rec.state = JobState::Failed;
            job.rec.detail = reason;
            changed = true;
        }
        changed
    }

    /// An attached client says what its command returned, before it leaves.
    pub fn exited(&self, id: u64, code: i32) -> Result<()> {
        let mut inner = self.lock();
        let job = inner.jobs.get_mut(&id).context("no such job")?;
        if job.rec.ask.kind == Kind::Submit || !job.rec.state.holds() {
            bail!("job {id} is not an attached job that is running");
        }
        job.exit = Some(code);
        Ok(())
    }

    /// An attached client went away. Its command may still be running (the
    /// client was killed), so the lease ends only when that has stopped.
    pub fn release(&self, id: u64) {
        let mut inner = self.lock();
        if let Some(job) = inner.jobs.get_mut(&id) {
            job.events = None;
            match job.rec.state {
                JobState::Queued => {
                    job.rec.state = JobState::Failed;
                    job.rec.detail = "client went away before it started".into();
                }
                JobState::Running if !job.rec.ask.cmd.is_empty() => {
                    job.rec.state = JobState::Stopping;
                    job.stop_since = Some(Instant::now());
                    let (runner, unit) = (self.runner.clone(), job.unit());
                    tokio::spawn(async move { runner.stop(&unit, false).await });
                }
                JobState::Running | JobState::Stopping if job.rec.ask.cmd.is_empty() => {
                    job.settle();
                }
                JobState::Running | JobState::Stopping | JobState::Done | JobState::Failed => {}
            }
        }
        drop(inner);
        self.kick.notify_one();
    }

    pub fn cancel(&self, id: u64) -> Result<()> {
        let mut inner = self.lock();
        let grace_s = self.config.daemon.grace_s;
        let job = inner.jobs.get_mut(&id).context("no such job")?;
        job.rec.cancelled = true;
        match job.rec.state {
            JobState::Queued => {
                job.rec.state = JobState::Failed;
                job.rec.detail = "cancelled".into();
                job.send(Event::Revoke { grace_s: 0 });
                job.events = None;
            }
            JobState::Running => {
                job.rec.state = JobState::Stopping;
                job.rec.detail = "cancelled".into();
                job.stop_since = Some(Instant::now());
                job.send(Event::Revoke { grace_s });
                if job.rec.ask.kind == Kind::Submit {
                    let (runner, unit) = (self.runner.clone(), job.unit());
                    tokio::spawn(async move { runner.stop(&unit, false).await });
                }
            }
            JobState::Stopping => {}
            JobState::Done | JobState::Failed => bail!("job {id} has already ended"),
        }
        self.save(&inner);
        drop(inner);
        self.kick.notify_one();
        Ok(())
    }

    fn save(&self, inner: &Inner) {
        let records: Vec<&Record> = inner
            .jobs
            .values()
            .filter(|j| j.rec.ask.kind == Kind::Submit)
            .map(|j| &j.rec)
            .collect();
        let write = || -> Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let tmp = self.dir.join("jobs.json.tmp");
            // The records hold environments, which may hold secrets.
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&serde_json::to_vec(&records)?)?;
            f.sync_all()?;
            std::fs::rename(&tmp, self.dir.join("jobs.json"))?;
            Ok(())
        };
        if let Err(e) = write() {
            eprintln!("vramd: cannot save jobs: {e:#}");
        }
    }

    pub async fn run(self: Arc<Self>) {
        // Know what is already up before handing out anything.
        self.check_servers().await;
        tokio::spawn(self.clone().watch());
        loop {
            self.tick().await;
            tokio::select! {
                () = tokio::time::sleep(TICK) => {}
                () = self.kick.notified() => {}
            }
        }
    }

    pub async fn tick(self: &Arc<Self>) {
        let probed = probe::snapshot().await;
        let units: Vec<String> = {
            let inner = self.lock();
            let jobs = inner
                .jobs
                .values()
                .filter(|j| j.rec.state.holds() && (j.spawned || j.rec.ask.kind != Kind::Submit))
                .map(Job::unit);
            let servers = inner
                .servers
                .iter()
                .filter(|s| s.active)
                .filter_map(|s| s.unit().map(str::to_string));
            jobs.chain(servers).collect()
        };
        let usage = self.runner.usage(&units).await;

        let mut inner = self.lock();
        // A failure costs only what depends on it: ending jobs, killing and
        // handing out CPU and RAM go on.
        match probed {
            Ok(snapshot) => inner.snapshot = snapshot,
            Err(e) => {
                inner.snapshot.gpus.clear();
                inner.snapshot.processes.clear();
                inner.snapshot.error = Some(format!("{e:#}"));
            }
        }
        inner.error = inner.snapshot.error.clone();
        let usage = usage.unwrap_or_else(|e| {
            inner.error = Some(format!("{e:#}"));
            Default::default()
        });
        let Inner {
            snapshot,
            cards,
            cards_known,
            ..
        } = &mut *inner;
        for g in &snapshot.gpus {
            let total = cards.entry(g.index).or_insert(0);
            *total = g.total_mib.max(*total);
        }
        *cards_known |= snapshot.error.is_none();
        let changed = self.reap(&mut inner, &usage);
        let changed = self.refuse_impossible(&mut inner) || changed;
        self.drain(&mut inner);
        let changed = self.schedule(&mut inner, &usage) || changed;
        if changed {
            forget_old(&mut inner);
            self.save(&inner);
        }
    }

    /// Notice ended jobs and kill those that outstayed their grace.
    fn reap(&self, inner: &mut Inner, usage: &std::collections::HashMap<String, Usage>) -> bool {
        let grace = Duration::from_secs(self.config.daemon.grace_s);
        let mut changed = false;
        for job in inner.jobs.values_mut() {
            if !job.rec.state.holds() {
                continue;
            }
            let overdue = job.stop_since.is_some_and(|t| t.elapsed() > grace);
            // When systemd cannot be asked, only a recorded end counts as one.
            let seen = usage.get(&job.unit()).map(|u| u.alive);
            if job.rec.ask.kind != Kind::Submit {
                let alive = seen.unwrap_or(job.exit.is_none());
                let late = job
                    .stop_since
                    .is_some_and(|t| t.elapsed() > grace + CLIENT_SLACK);
                if job.rec.state != JobState::Stopping {
                    continue;
                }
                if late && alive {
                    // The client did not do it (suspended, perhaps).
                    let (runner, unit) = (self.runner.clone(), job.unit());
                    tokio::spawn(async move { runner.stop(&unit, true).await });
                } else if !alive && (job.events.is_none() || late) {
                    changed = true;
                    job.events = None;
                    job.settle();
                }
                continue;
            }
            if !job.spawned {
                continue;
            }
            if seen.unwrap_or_else(|| !self.exit_path(job.rec.id).exists()) {
                if overdue {
                    let (runner, unit) = (self.runner.clone(), job.unit());
                    tokio::spawn(async move { runner.stop(&unit, true).await });
                }
                continue;
            }
            changed = true;
            let code = std::fs::read_to_string(self.exit_path(job.rec.id))
                .ok()
                .and_then(|t| t.trim().parse::<i32>().ok());
            let preempted = job.rec.state == JobState::Stopping && !job.rec.cancelled;
            job.spawned = false;
            job.stop_since = None;
            if preempted && job.rec.ask.requeue {
                job.rec.state = JobState::Queued;
                job.rec.gpus.clear();
                job.rec.detail = "preempted, queued again".into();
            } else if code == Some(0) {
                job.rec.state = JobState::Done;
                job.rec.detail = "exit 0".into();
            } else {
                job.rec.state = JobState::Failed;
                job.rec.detail = match code {
                    Some(c) => format!("exit {c}"),
                    None => "killed".into(),
                };
            }
        }
        changed
    }

    /// Stop draining servers once their requests have finished.
    fn drain(self: &Arc<Self>, inner: &mut Inner) {
        let wanted: BTreeSet<u64> = inner
            .jobs
            .values()
            .filter(|j| j.rec.state == JobState::Queued)
            .map(|j| j.rec.id)
            .chain(
                inner
                    .servers
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.handle.waiting() > 0)
                    .map(|(i, _)| server_id(i)),
            )
            .collect();
        for (i, s) in inner.servers.iter_mut().enumerate() {
            if !s.active || s.busy || s.handle.state() != Svc::Draining {
                continue;
            }
            if s.yielded_to.is_some_and(|w| !wanted.contains(&w)) {
                // Whoever it was making room for has given up.
                s.yielded_to = None;
                s.handle.set_state(Svc::Running);
                continue;
            }
            let timeout = Duration::from_secs(s.cfg.drain_timeout_s);
            let expired = s.drain_since.is_some_and(|t| t.elapsed() >= timeout);
            if s.handle.in_flight() > 0 && !expired {
                continue;
            }
            s.busy = true;
            s.handle.set_state(Svc::Stopping);
            tokio::spawn(self.clone().stop_server(i));
        }
    }

    async fn stop_server(self: Arc<Self>, index: usize) {
        let cfg = self.lock().servers[index].cfg.clone();
        let stop = self.runner.service(&cfg.control, false);
        let result = tokio::time::timeout(Duration::from_secs(cfg.start_timeout_s), stop)
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")));
        // A failed stop of a server that is gone anyway is a stop.
        let still_up = result.is_err() && healthy(&cfg.backend, &cfg.health_path).await;
        let mut inner = self.lock();
        let s = &mut inner.servers[index];
        s.busy = false;
        s.drain_since = None;
        if let Err(e) = result {
            s.detail = format!("stop failed: {e:#}");
        }
        if still_up {
            s.keep_until = Some(Instant::now() + BACKOFF);
            s.yielded_to = None;
            s.handle.set_state(Svc::Running);
        } else {
            s.active = false;
            s.stopped_by_us = true;
            s.handle.set_state(Svc::Stopped);
        }
        drop(inner);
        self.kick.notify_one();
    }

    /// Notice servers that died, and ones that are up without us: still loading
    /// when vramd started, or started by someone else.
    async fn watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(WATCH).await;
            self.check_servers().await;
        }
    }

    async fn check_servers(self: &Arc<Self>) {
        let seen: Vec<(usize, Service, Option<String>)> = {
            let inner = self.lock();
            let quiet = inner.servers.iter().enumerate().filter(|(_, s)| !s.busy);
            quiet
                .map(|(i, s)| (i, s.cfg.clone(), s.unit().map(str::to_string)))
                .collect()
        };
        for (i, cfg, unit) in seen {
            let ok = healthy(&cfg.backend, &cfg.health_path).await;
            let alive = match &unit {
                Some(u) => {
                    let usage = self.runner.usage(std::slice::from_ref(u)).await;
                    usage.ok().and_then(|m| m.get(u).map(|u| u.alive))
                }
                None => None,
            };
            let mut inner = self.lock();
            let s = &mut inner.servers[i];
            if s.busy {
                continue;
            }
            if !s.active {
                // Up at startup, or its unit was started by someone else.
                if ok && (alive == Some(true) || !s.stopped_by_us) {
                    s.active = true;
                    s.handle.set_state(Svc::Running);
                } else if alive == Some(true) && s.retry_at.is_none_or(|t| t <= Instant::now()) {
                    s.active = true;
                    s.busy = true;
                    s.handle.set_state(Svc::Starting);
                    tokio::spawn(self.clone().start_server(i));
                }
                continue;
            }
            s.failed_checks = if ok { 0 } else { s.failed_checks + 1 };
            let dead =
                alive == Some(false) || (s.failed_checks >= UNHEALTHY && s.handle.in_flight() == 0);
            if dead && s.handle.state() == Svc::Running {
                s.failed_checks = 0;
                s.busy = true;
                s.detail = "stopped answering".into();
                s.retry_at = Some(Instant::now() + WATCH);
                s.handle.set_state(Svc::Stopping);
                tokio::spawn(self.clone().stop_server(i));
            }
        }
    }

    async fn start_server(self: Arc<Self>, index: usize) {
        let cfg = self.lock().servers[index].cfg.clone();
        let started = async {
            let deadline = Instant::now() + Duration::from_secs(cfg.start_timeout_s);
            let start = self.runner.service(&cfg.control, true);
            tokio::time::timeout(deadline - Instant::now(), start)
                .await
                .context("start command timed out")??;
            while !healthy(&cfg.backend, &cfg.health_path).await {
                if Instant::now() > deadline {
                    bail!("not healthy after {}s", cfg.start_timeout_s);
                }
                tokio::time::sleep(TICK).await;
            }
            Ok(())
        }
        .await;
        if started.is_err() {
            let _ = self.runner.service(&cfg.control, false).await;
        }
        let mut inner = self.lock();
        let s = &mut inner.servers[index];
        s.busy = false;
        match started {
            Ok(()) => {
                s.detail.clear();
                s.handle.set_state(Svc::Running);
            }
            Err(e) => {
                s.detail = format!("start failed: {e:#}");
                s.active = false;
                s.stopped_by_us = true;
                s.retry_at = Some(Instant::now() + BACKOFF);
                s.handle.set_state(Svc::Stopped);
            }
        }
        drop(inner);
        self.kick.notify_one();
    }

    fn holders(
        &self,
        inner: &Inner,
        usage: &std::collections::HashMap<String, Usage>,
    ) -> Vec<Holder> {
        let snap = &inner.snapshot;
        let vram_of = |unit: &str| {
            let mut used = BTreeMap::new();
            for p in &snap.processes {
                if !p.cgroup.split('/').any(|part| part == unit) {
                    continue;
                }
                if let Some(g) = snap.gpus.iter().find(|g| g.uuid == p.uuid) {
                    *used.entry(g.index).or_insert(0) += p.used_mib;
                }
            }
            used
        };
        let mut holders = Vec::new();
        for job in inner.jobs.values().filter(|j| j.rec.state.holds()) {
            let unit = job.unit();
            holders.push(Holder {
                id: job.rec.id,
                class: job.rec.ask.class,
                req: job.rec.ask.request.clone(),
                gpus: job.rec.gpus.clone(),
                vram_used: vram_of(&unit),
                ram_used_mib: usage.get(&unit).map_or(0, |u| u.ram_mib),
                yields_to_higher: job.rec.ask.preemptible
                    && job.rec.ask.class != Class::Interactive,
                yields_to_lower: false,
                leaving: job.rec.state == JobState::Stopping,
            });
        }
        for (i, s) in inner.servers.iter().enumerate().filter(|(_, s)| s.active) {
            let req = s.cfg.request();
            let state = s.handle.state();
            let kept = s.keep_until.is_some_and(|t| t > Instant::now());
            // A healthy server that cannot be attributed has what it asked for.
            let settled = state == Svc::Running;
            let mut vram_used = s.unit().map(vram_of).unwrap_or_default();
            if settled && vram_used.is_empty() {
                vram_used = s.cfg.gpus.iter().map(|g| (*g, req.vram_mib)).collect();
            }
            let ram_used_mib = s
                .unit()
                .and_then(|u| usage.get(u))
                .map_or(if settled { req.ram_mib } else { 0 }, |u| u.ram_mib);
            holders.push(Holder {
                id: server_id(i),
                class: s.cfg.class(),
                req,
                gpus: s.cfg.gpus.clone(),
                vram_used,
                ram_used_mib,
                yields_to_higher: state != Svc::Starting && !kept,
                yields_to_lower: !kept
                    && state == Svc::Running
                    && s.handle.idle_for() >= Duration::from_secs(s.cfg.idle_yield_s),
                leaving: matches!(state, Svc::Draining | Svc::Stopping),
            });
        }
        holders
    }

    fn waiters(&self, inner: &Inner) -> Vec<Waiter> {
        let queued = inner
            .jobs
            .values()
            .filter(|j| j.rec.state == JobState::Queued);
        let mut waiters: Vec<Waiter> = queued
            .map(|j| Waiter {
                id: j.rec.id,
                class: j.rec.ask.class,
                priority: j.rec.ask.priority,
                seq: j.rec.id,
                req: j.rec.ask.request.clone(),
                may_preempt: true,
            })
            .collect();
        for (i, s) in inner.servers.iter().enumerate() {
            if s.active || s.retry_at.is_some_and(|t| t > Instant::now()) {
                continue;
            }
            let owes = s.yielded_to.and_then(|id| inner.jobs.get(&id));
            if owes.is_some_and(|j| j.rec.state == JobState::Queued) {
                continue;
            }
            // A resident server comes back once no job is waiting for a card.
            let job_waiting = inner.jobs.values().any(|j| {
                j.rec.state == JobState::Queued
                    && j.rec.ask.request.gpus != GpuSelect::None
                    && !j.rec.detail.starts_with("never fits")
            });
            if s.handle.waiting() > 0 || (s.cfg.resident && !job_waiting) {
                waiters.push(Waiter {
                    id: server_id(i),
                    class: s.cfg.class(),
                    // One with requests goes before one that is merely resident.
                    priority: i32::from(s.handle.waiting() > 0),
                    seq: i as u64,
                    req: s.cfg.request(),
                    may_preempt: s.handle.waiting() > 0,
                });
            }
        }
        waiters
    }

    fn schedule(
        self: &Arc<Self>,
        inner: &mut Inner,
        usage: &std::collections::HashMap<String, Usage>,
    ) -> bool {
        let snap = &inner.snapshot;
        let cards = inner.cards.iter().map(|(&index, &total_mib)| {
            let now = snap.gpus.iter().find(|g| g.index == index);
            Gpu {
                index,
                total_mib: now.map_or(total_mib, |g| g.total_mib),
                free_mib: now.map_or(0, |g| g.free_mib),
                online: now.is_some(),
            }
        });
        let host = Host {
            gpus: cards.collect(),
            ram_total_mib: snap.ram_total_mib,
            ram_available_mib: snap.ram_available_mib,
            cpus: snap.cpus,
        };
        let holders = self.holders(inner, usage);
        let waiters = self.waiters(inner);
        let room = self.config.headroom.headroom();
        let decision = sched::schedule(&host, &room, &holders, &waiters);
        let servers = inner.servers.len();
        let server_of = |id: u64| {
            let index = (u64::MAX - id) as usize;
            (index < servers).then_some(index)
        };
        let mut changed = false;
        let snap_failed = inner.snapshot.error.is_some();

        for (id, waiter) in &decision.preempt {
            if let Some(i) = server_of(*id) {
                let s = &mut inner.servers[i];
                if s.handle.state() == Svc::Running {
                    s.drain_since = Some(Instant::now());
                    s.yielded_to = Some(*waiter);
                    s.handle.set_state(Svc::Draining);
                }
            } else if let Some(job) = inner.jobs.get_mut(id) {
                changed = true;
                job.rec.state = JobState::Stopping;
                job.rec.detail = "preempted".into();
                job.preempted = true;
                job.stop_since = Some(Instant::now());
                job.send(Event::Revoke {
                    grace_s: self.config.daemon.grace_s,
                });
                if job.rec.ask.kind == Kind::Submit {
                    let (runner, unit) = (self.runner.clone(), job.unit());
                    tokio::spawn(async move { runner.stop(&unit, false).await });
                }
            }
        }

        for (id, gpus) in decision.grants {
            let index = (u64::MAX - id) as usize;
            if index < inner.servers.len() {
                let s = &mut inner.servers[index];
                s.active = true;
                s.busy = true;
                s.detail.clear();
                s.handle.set_state(Svc::Starting);
                tokio::spawn(self.clone().start_server(index));
                continue;
            }
            changed = true;
            self.grant(inner, id, gpus);
        }

        for (id, mut reason) in decision.blocked {
            // A card never read is not proof that it is missing.
            if snap_failed && reason.contains("cards of that size") {
                reason = "waiting: GPUs cannot be read".into();
            }
            let index = (u64::MAX - id) as usize;
            if let Some(s) = inner.servers.get_mut(index) {
                // Say why, or clients just wait with nothing to go on.
                if s.detail != reason {
                    eprintln!("vramd: {} cannot start: {reason}", s.cfg.name);
                    s.detail = reason;
                }
                continue;
            }
            if let Some(job) = inner.jobs.get_mut(&id) {
                if job.rec.detail != reason {
                    job.send(Event::Waiting {
                        reason: reason.clone(),
                    });
                    job.rec.detail = reason;
                    changed = true;
                }
            }
        }
        changed
    }

    fn grant(self: &Arc<Self>, inner: &mut Inner, id: u64, gpus: Vec<u32>) {
        let taken: BTreeSet<u32> = inner
            .jobs
            .values()
            .filter(|j| j.rec.state.holds())
            .flat_map(|j| j.rec.limits.cpu_list.iter().copied())
            .collect();
        let snap = &inner.snapshot;
        let uuids: Vec<String> = gpus
            .iter()
            .filter_map(|i| snap.gpus.iter().find(|g| g.index == *i))
            .map(|g| g.uuid.clone())
            .collect();
        let (cpus, headroom) = (snap.cpus, self.config.headroom.cpus);
        let Some(job) = inner.jobs.get_mut(&id) else {
            return;
        };
        let ask = &job.rec.ask;
        // A person's session is reserved for, not fenced in.
        let limits = if ask.kind == Kind::Hold {
            Limits::default()
        } else {
            let cpu_list = if self.config.daemon.pin_cpus {
                (headroom..cpus)
                    .filter(|c| !taken.contains(c))
                    .take(ask.request.cpus as usize)
                    .collect()
            } else {
                Vec::new()
            };
            Limits {
                cpus: ask.request.cpus,
                ram_mib: ask.request.ram_mib,
                cpu_list,
            }
        };
        let list = |v: &[u32]| v.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        let mut env = vec![
            ("VRAMD_JOB_ID".to_string(), id.to_string()),
            ("VRAMD_GPUS".to_string(), list(&gpus)),
        ];
        // A CPU-only job must not see any card.
        env.push(("CUDA_VISIBLE_DEVICES".into(), uuids.join(",")));
        job.rec.state = JobState::Running;
        job.rec.detail.clear();
        job.preempted = false;
        job.rec.gpus = gpus.clone();
        job.rec.limits = limits.clone();
        job.send(Event::Granted {
            unit: job.unit(),
            gpus,
            env: env.clone(),
            limits,
        });
        if job.rec.ask.kind == Kind::Submit {
            tokio::spawn(self.clone().spawn_job(id, env));
        }
    }

    async fn spawn_job(self: Arc<Self>, id: u64, grant_env: Vec<(String, String)>) {
        let Some((rec, unit)) = self.lock().jobs.get(&id).map(|j| (j.rec.clone(), j.unit())) else {
            return;
        };
        let mut env: Vec<(String, String)> = rec
            .ask
            .env
            .iter()
            .filter(|(k, _)| !grant_env.iter().any(|(g, _)| g == k))
            .cloned()
            .collect();
        env.extend(grant_env);
        let result = self
            .runner
            .spawn(&JobSpec {
                unit: &unit,
                cmd: &rec.ask.cmd,
                cwd: &rec.ask.cwd,
                env: &env,
                log: &self.log_path(id),
                exit_file: &self.exit_path(id),
                limits: &rec.limits,
                class: rec.ask.class,
                grace: Duration::from_secs(self.config.daemon.grace_s),
            })
            .await;
        let mut inner = self.lock();
        if let Some(job) = inner.jobs.get_mut(&id) {
            match result {
                Ok(()) => {
                    job.spawned = true;
                    // Cancelled while it was starting.
                    if job.rec.state != JobState::Running {
                        let (runner, unit) = (self.runner.clone(), job.unit());
                        tokio::spawn(async move { runner.stop(&unit, false).await });
                    }
                }
                Err(e) => {
                    job.rec.state = JobState::Failed;
                    job.rec.detail = format!("could not start: {e:#}");
                }
            }
            self.save(&inner);
        }
    }

    pub fn status(&self) -> Status {
        let inner = self.lock();
        let snap = &inner.snapshot;
        let jobs = inner
            .jobs
            .values()
            .map(|j| status::Job {
                id: j.rec.id,
                name: j.rec.ask.name.clone(),
                kind: j.rec.ask.kind.as_str().into(),
                class: format!("{:?}", j.rec.ask.class).to_lowercase(),
                state: j.rec.state.as_str().into(),
                gpus: j.rec.gpus.clone(),
                vram_mib: j.rec.ask.request.vram_mib,
                ram_mib: j.rec.ask.request.ram_mib,
                cpus: j.rec.ask.request.cpus,
                detail: j.rec.detail.clone(),
                age_s: now().saturating_sub(j.rec.created),
                log: (j.rec.ask.kind == Kind::Submit)
                    .then(|| self.log_path(j.rec.id).display().to_string()),
            })
            .collect();
        let services = inner
            .servers
            .iter()
            .map(|s| status::ServiceStatus {
                name: s.cfg.name.clone(),
                state: format!("{:?}", s.handle.state()).to_lowercase(),
                gpus: s.cfg.gpus.clone(),
                vram_mib: s.cfg.vram,
                in_flight: s.handle.in_flight(),
                waiting: s.handle.waiting(),
                listen: s.cfg.listen.clone(),
                detail: s.detail.clone(),
            })
            .collect();
        let reserved = inner
            .jobs
            .values()
            .filter(|j| j.rec.state.holds())
            .map(|j| j.rec.ask.request.cpus)
            .chain(
                inner
                    .servers
                    .iter()
                    .filter(|s| s.active)
                    .map(|s| s.cfg.cpus),
            )
            .fold(0, u32::saturating_add);
        Status {
            version: env!("CARGO_PKG_VERSION").into(),
            gpus: snap.gpus.clone(),
            ram_total_mib: snap.ram_total_mib,
            ram_available_mib: snap.ram_available_mib,
            cpus: snap.cpus,
            cpus_reserved: reserved,
            jobs,
            services,
            error: inner.error.clone(),
        }
    }
}

fn forget_old(inner: &mut Inner) {
    let ended: Vec<u64> = inner
        .jobs
        .values()
        .filter(|j| matches!(j.rec.state, JobState::Done | JobState::Failed))
        .map(|j| j.rec.id)
        .collect();
    for id in ended.iter().take(ended.len().saturating_sub(HISTORY)) {
        inner.jobs.remove(id);
    }
}

fn lock_dir(dir: &std::path::Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let path = dir.join("lock");
    let file = std::fs::File::create(&path).context("create lock file")?;
    // SAFETY: flock() on a descriptor we own has no memory effects.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        bail!("another vramd is using {} ({e})", dir.display());
    }
    Ok(file)
}

async fn healthy(backend: &str, path: &str) -> bool {
    let check = async {
        let stream = tokio::net::TcpStream::connect(backend).await.ok()?;
        let io = hyper_util::rt::TokioIo::new(stream);
        let (mut send, conn) = hyper::client::conn::http1::handshake(io).await.ok()?;
        tokio::spawn(conn);
        let req = hyper::Request::get(path)
            .header("host", backend)
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .ok()?;
        Some(send.send_request(req).await.ok()?.status().is_success())
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(2), check).await,
        Ok(Some(true))
    )
}
