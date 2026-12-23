//! Owns the queue. Every tick: probe the machine, reap finished jobs, ask the
//! scheduler what should happen and carry it out.

mod jobs;
mod reconcile;
mod servers;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use tokio::sync::{mpsc, Notify};

use crate::config::{Config, Control, Service};
use crate::elastic::{self, Measured};
use crate::model::{Class, GpuSelect, Request};
use crate::probe::{self, Snapshot};
use crate::proto::{Ask, Event, Kind};
use crate::runner::{JobSpec, Limits, Runner, Usage};
use crate::sched::{self, Elastic, Gpu, Holder, Host, Waiter};
use crate::service::{Handle, State as Svc};
use crate::status::{self, Status};
use crate::store::{self, Change, Filter, NewJob, Peer, State, Store};
use jobs::{Job, PREEMPTED};
use servers::{marker, shrunk_marker, Server};

const TICK: Duration = Duration::from_millis(500);
const BACKOFF: Duration = Duration::from_secs(30);
const WATCH: Duration = Duration::from_secs(2);
/// Longest a resize and its check may take.
const RESIZE_TIMEOUT: Duration = Duration::from_secs(30);
const DRAIN_POLL: Duration = Duration::from_millis(50);
/// Failed health checks in a row before a server counts as dead.
const UNHEALTHY: u32 = 5;
/// Extra time a client has to stop its command before the daemon does it.
const CLIENT_SLACK: Duration = Duration::from_secs(5);
/// Ended jobs shown by `status`.
const HISTORY: u32 = 100;
/// How often ended jobs past retention are looked for.
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// Tries of a stop command before the server is given up as stopped.
const STOP_TRIES: u32 = 3;
/// How long a queued job must look impossible before it is failed.
const NEVER_AFTER: Duration = Duration::from_secs(10);
/// A card's total is `used + free`, which moves a little.
const SLACK_MIB: u64 = 64;

struct Inner {
    jobs: BTreeMap<u64, Job>,
    servers: Vec<Server>,
    store: Store,
    /// Why the database cannot be written. Nothing new is accepted or started.
    fault: Option<String>,
    /// This boot, until it has been noted on disk.
    boot: Option<String>,
    prune_at: Instant,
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
    /// Our own uid, gid and name: whose jobs these are.
    me: (u32, u32, String),
    inner: Mutex<Inner>,
    kick: Notify,
    /// We are exiting: a dropped lease says nothing about its client.
    closing: AtomicBool,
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
        let store = reconcile::open_store(&dir)?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        let rebooted = std::fs::read_to_string(dir.join("boot_id")).is_ok_and(|b| b != boot);
        let jobs = reconcile::restore(&store, &dir, rebooted)?;
        let servers = config
            .services
            .iter()
            .map(|cfg| (cfg, dir.join(marker(&cfg.name))))
            .map(|(cfg, marker)| {
                if rebooted {
                    let _ = std::fs::remove_file(&marker);
                    let _ = std::fs::remove_file(dir.join(shrunk_marker(&cfg.name)));
                }
                // Started before we restarted, so possibly still loading.
                (cfg, marker.exists())
            })
            .map(|(cfg, up)| Server {
                cfg: cfg.clone(),
                handle: Handle::new(if up { Svc::Starting } else { Svc::Stopped }),
                active: up,
                busy: up,
                drain_since: None,
                retry_at: None,
                detail: String::new(),
                yielded_to: None,
                keep_until: None,
                failed_checks: 0,
                stopped_by_us: false,
                shrunk: std::fs::read_to_string(dir.join(shrunk_marker(&cfg.name)))
                    .ok()
                    .and_then(|t| t.parse().ok()),
                resizing: None,
                rigid: false,
            })
            .collect();
        let mut inner = Inner {
            jobs,
            servers,
            store,
            fault: None,
            boot: Some(boot),
            prune_at: Instant::now(),
            snapshot: Snapshot::default(),
            cards: BTreeMap::new(),
            cards_known: false,
            error: None,
        };
        inner.sync();
        Ok(Arc::new(Self {
            runner: Runner::detect(&dir),
            config,
            dir,
            me: me(),
            inner: Mutex::new(inner),
            kick: Notify::new(),
            closing: AtomicBool::new(false),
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
            drained: false,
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
    fn refuse_impossible(&self, inner: &mut Inner) {
        let verdicts: Vec<(u64, Option<String>)> = inner
            .jobs
            .values()
            .filter(|j| j.rec.state == State::Queued)
            .map(|j| (j.rec.id, self.impossible(inner, &j.rec.ask.request)))
            .collect();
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
            job.rec.state = State::Failed;
            job.rec.detail = reason;
        }
    }

    pub async fn run(self: Arc<Self>) {
        let loading: Vec<usize> = {
            let inner = self.lock();
            let busy = inner.servers.iter().enumerate().filter(|(_, s)| s.busy);
            busy.map(|(i, _)| i).collect()
        };
        for i in loading {
            tokio::spawn(self.clone().start_server(i, false));
        }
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
        // A reboot ends jobs before it ends us: leave those to be queued again.
        let ending = self.lock().jobs.values().any(|j| {
            j.rec.ask.requeue
                && j.spawned
                && j.rec.state.holds()
                && !self.alive(j, usage.as_ref().ok())
        });
        let rebooting = ending && self.runner.shutting_down().await;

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
        self.reap(&mut inner, &usage, rebooting);
        self.refuse_impossible(&mut inner);
        self.drain(&mut inner);
        // Nothing starts unless what has happened so far is on disk.
        if inner.sync() && self.note_boot(&mut inner) {
            self.schedule(&mut inner, &usage);
            inner.sync();
        }
        self.prune(&mut inner);
    }

    /// A reboot is noted only once what it did to the jobs is on disk.
    fn note_boot(&self, inner: &mut Inner) -> bool {
        if let Some(boot) = &inner.boot {
            match std::fs::write(self.dir.join("boot_id"), boot) {
                Ok(()) => inner.boot = None,
                Err(e) => inner.fault = Some(format!("boot_id: {e}")),
            }
        }
        inner.boot.is_none()
    }

    /// Forget jobs past retention, one batch per tick.
    fn prune(&self, inner: &mut Inner) {
        let days = self.config.daemon.history_days;
        if days == 0 || Instant::now() < inner.prune_at {
            return;
        }
        let before = now().saturating_sub(days.saturating_mul(86_400));
        match inner.store.prune(before, &self.dir.join("jobs")) {
            Ok(gone) if !gone.is_empty() => return,
            Ok(_) => {}
            Err(e) => eprintln!("vramd: cannot prune old jobs: {e:#}"),
        }
        inner.prune_at = Instant::now() + PRUNE_EVERY;
    }

    fn holders(&self, inner: &Inner, usage: &HashMap<String, Usage>) -> Vec<Holder> {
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
                leaving: job.rec.state == State::Stopping,
                user: 0,
                array: None,
                ends_s: None,
            });
        }
        for (i, s) in inner.servers.iter().enumerate().filter(|(_, s)| s.active) {
            let mut req = s.cfg.request();
            req.vram_mib = s.size(snap);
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
                leaving: matches!(state, Svc::Draining | Svc::Stopping) && s.resizing.is_none(),
                user: u32::MAX,
                array: None,
                ends_s: None,
            });
        }
        holders
    }

    fn waiters(&self, inner: &Inner) -> Vec<Waiter> {
        // An attached client that is not listening cannot be granted anything.
        let queued = || {
            inner.jobs.values().filter(|j| {
                j.rec.state == State::Queued
                    && (j.rec.ask.kind == Kind::Submit || j.events.is_some())
            })
        };
        let mut waiters: Vec<Waiter> = queued()
            .map(|j| Waiter {
                id: j.rec.id,
                class: j.rec.ask.class,
                priority: j.rec.ask.priority,
                seq: j.rec.id,
                req: j.rec.ask.request.clone(),
                may_preempt: true,
                nice: 0,
                score: 0.0,
                time_s: None,
                user: 0,
                quota: Default::default(),
                array: None,
                held: None,
            })
            .collect();
        for (i, s) in inner.servers.iter().enumerate() {
            if s.active || s.retry_at.is_some_and(|t| t > Instant::now()) {
                continue;
            }
            let owes = s.yielded_to.and_then(|id| inner.jobs.get(&id));
            if owes.is_some_and(|j| j.rec.state == State::Queued) {
                continue;
            }
            // A resident server comes back once no job is waiting for its cards,
            // or for RAM or CPUs that it would take.
            let job_waiting = queued().any(|j| {
                let wants_card = match &j.rec.ask.request.gpus {
                    GpuSelect::None => false,
                    GpuSelect::Any(_) => true,
                    GpuSelect::Pinned(ids) => ids.iter().any(|g| s.cfg.gpus.contains(g)),
                };
                let detail = j.rec.detail.as_str();
                (wants_card || matches!(detail, "waiting for RAM" | "waiting for CPUs"))
                    && !detail.starts_with("never fits")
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
                    nice: 0,
                    score: 0.0,
                    time_s: None,
                    user: u32::MAX,
                    quota: Default::default(),
                    array: None,
                    held: None,
                });
            }
        }
        waiters
    }

    fn schedule(self: &Arc<Self>, inner: &mut Inner, usage: &HashMap<String, Usage>) {
        self.reapply(inner);
        let snap = &inner.snapshot;
        let cards = inner.cards.iter().map(|(&index, &total_mib)| {
            let now = snap.gpus.iter().find(|g| g.index == index);
            Gpu {
                index,
                total_mib: now.map_or(total_mib, |g| g.total_mib),
                free_mib: now.map_or(0, |g| g.free_mib),
                online: now.is_some(),
                drained: false,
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
        let elastic = inner.servers.iter().enumerate();
        let elastic = elastic
            .filter_map(|(i, s)| Some((server_id(i), s.elastic()?)))
            .collect();
        let decision = sched::schedule_elastic(&host, &room, &holders, &waiters, &elastic);
        let servers = inner.servers.len();
        let server_of = |id: u64| {
            let index = (u64::MAX - id) as usize;
            (index < servers).then_some(index)
        };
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
                job.rec.state = State::Stopping;
                job.rec.detail = PREEMPTED.into();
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

        for r in &decision.resize {
            if let Some(i) = server_of(r.holder) {
                self.begin_resize(i, &mut inner.servers[i], r.vram_mib, r.waiter);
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
                tokio::spawn(self.clone().start_server(index, true));
                continue;
            }
            if inner.fault.is_none() {
                self.grant(inner, id, gpus);
            }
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
                }
            }
        }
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
        let submit = job.rec.ask.kind == Kind::Submit;
        if submit {
            // Left by an earlier run, it would pass for this one's.
            let _ = std::fs::remove_file(self.exit_path(id));
        }
        let start = Change {
            state: State::Running,
            at: now(),
            gpus: gpus.clone(),
            limits: limits.clone(),
            gpu_uuids: uuids.clone(),
            ..Change::default()
        };
        // Never start a job whose start is not on disk.
        if let Err(e) = inner.store.transition(id, &start) {
            eprintln!("vramd: cannot record the start of job {id}: {e:#}");
            inner.fault = Some(format!("{e:#}"));
            return;
        }
        job.saved.0 = State::Running;
        job.rec.state = State::Running;
        job.rec.detail.clear();
        job.exit = None;
        job.rec.gpus = gpus.clone();
        job.rec.limits = limits.clone();
        job.send(Event::Granted {
            unit: job.unit(),
            gpus,
            env: env.clone(),
            limits,
        });
        if submit {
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
        let log = self.log_path(id);
        let exit_file = self.exit_path(id);
        let spec = JobSpec {
            unit: &unit,
            cmd: &rec.ask.cmd,
            cwd: &rec.ask.cwd,
            env: &env,
            log: &log,
            exit_file: &exit_file,
            limits: &rec.limits,
            class: rec.ask.class,
            grace: Duration::from_secs(self.config.daemon.grace_s),
        };
        // Nothing starts on a machine that is going down: it stays queued.
        let mut result = None;
        if !self.runner.shutting_down().await {
            result = Some(self.runner.spawn(&spec).await);
        }
        if matches!(result, Some(Err(_))) && self.runner.shutting_down().await {
            result = None;
        }
        let mut inner = self.lock();
        if let Some(job) = inner.jobs.get_mut(&id) {
            let Some(result) = result else {
                if job.rec.state == State::Running {
                    job.rec.state = State::Queued;
                    job.rec.gpus.clear();
                    job.rec.detail = "waiting: shutting down".into();
                } else {
                    job.settle();
                }
                inner.sync();
                return;
            };
            match result {
                Ok(()) => {
                    job.spawned = true;
                    // Cancelled while it was starting.
                    if job.rec.state != State::Running {
                        let (runner, unit) = (self.runner.clone(), job.unit());
                        tokio::spawn(async move { runner.stop(&unit, false).await });
                    }
                }
                Err(e) => {
                    job.rec.state = State::Failed;
                    job.rec.detail = format!("could not start: {e:#}");
                }
            }
            inner.sync();
        }
    }

    pub fn status(&self) -> Status {
        let inner = self.lock();
        let snap = &inner.snapshot;
        let mut error = inner.error.clone();
        let mut jobs = BTreeMap::new();
        match inner.store.recent(HISTORY) {
            Ok(ended) => jobs.extend(ended.iter().map(|r| (r.id, self.entry(r)))),
            Err(e) => error = Some(format!("cannot read the history: {e:#}")),
        }
        jobs.extend(inner.jobs.iter().map(|(&id, j)| (id, self.entry(&j.rec))));
        if let Some(fault) = &inner.fault {
            error = Some(format!(
                "cannot write the database, so nothing new is accepted or started: {fault}"
            ));
        }
        let jobs = jobs.into_values().collect();
        let services = inner
            .servers
            .iter()
            .map(|s| status::ServiceStatus {
                name: s.cfg.name.clone(),
                state: format!("{:?}", s.handle.state()).to_lowercase(),
                gpus: s.cfg.gpus.clone(),
                vram_mib: s.cfg.vram,
                current_mib: if s.active { s.size(snap) } else { 0 },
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
            error,
        }
    }

    /// A job as `status` shows it, with the states of version 1.
    fn entry(&self, r: &store::Job) -> status::Job {
        let state = match r.state {
            State::Queued => "queued",
            State::Running => "running",
            State::Stopping => "stopping",
            State::Done => "done",
            _ => "failed",
        };
        status::Job {
            id: r.id,
            name: r.ask.name.clone(),
            kind: r.ask.kind.as_str().into(),
            class: format!("{:?}", r.ask.class).to_lowercase(),
            state: state.into(),
            gpus: r.gpus.clone(),
            vram_mib: r.ask.request.vram_mib,
            ram_mib: r.ask.request.ram_mib,
            cpus: r.ask.request.cpus,
            detail: r.detail.clone(),
            age_s: now().saturating_sub(r.created),
            log: (r.ask.kind == Kind::Submit).then(|| self.log_path(r.id).display().to_string()),
        }
    }

    /// A page of jobs, newest first, each with its true state.
    pub fn history(&self, filter: &Filter) -> Result<Vec<status::Past>> {
        let inner = self.lock();
        let rows = inner.store.history(filter)?;
        let past = rows.iter().map(|row| {
            // Unfinished ones are more current in memory.
            let r = inner.jobs.get(&row.id).map_or(row, |j| &j.rec);
            let mut job = self.entry(r);
            job.state = format!("{:?}", r.state).to_lowercase();
            status::Past {
                job,
                uid: r.uid,
                user: r.user.clone(),
                created: r.created,
                started: row.started,
                ended: row.ended,
            }
        });
        Ok(past.collect())
    }

    /// A consistent copy of the database. The scheduler waits meanwhile.
    pub fn backup(&self, dest: &Path) -> Result<()> {
        if !dest.is_absolute() {
            bail!("the backup needs an absolute path");
        }
        self.lock().store.backup(dest)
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

/// Who we run as; in user mode every job is this user's.
fn me() -> (u32, u32, String) {
    // SAFETY: no arguments, no memory effects.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    // SAFETY: the entry is copied at once, and nothing else here calls getpw*.
    let name = unsafe {
        let entry = libc::getpwuid(uid);
        (!entry.is_null()).then(|| std::ffi::CStr::from_ptr((*entry).pw_name))
    };
    let name = name.map_or_else(|| uid.to_string(), |n| n.to_string_lossy().into_owned());
    (uid, gid, name)
}
