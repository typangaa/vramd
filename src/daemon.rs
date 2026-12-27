//! Owns the queue. Every tick: probe the machine, reap finished jobs, ask the
//! scheduler what should happen and carry it out.

mod access;
mod jobs;
mod limits;
pub mod meter;
mod reconcile;
mod reload;
mod servers;
mod system;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use tokio::sync::{mpsc, Notify};

use crate::config::{self, Config, Control, Service, QUEUE_CAP};
use crate::elastic::{self, Measured};
use crate::helper;
use crate::model::{Class, GpuSelect, Request};
use crate::policy;
use crate::probe::{self, Snapshot};
use crate::proto::{Ask, Edit, Event, Kind};
use crate::runner::{disk_full, unreachable, JobSpec, Limits, Runner, Usage};
use crate::sched::{self, Elastic, Gpu, Holder, Host, Waiter};
use crate::service::{Handle, State as Svc};
use crate::status::{self, Status};
use crate::store::{self, Change, Filter, NewJob, Peer, State, Store};
pub(crate) use access::entry;
pub use access::{user_name, Caller};
use jobs::{Job, LOG_OVER, PREEMPTED, TIMEOUT};
use servers::{marker, shrunk_marker, Server};
pub use system::CHUNK;

const TICK: Duration = Duration::from_millis(500);
/// With nothing to decide: asking the driver twice a second costs a tenth of a core.
const IDLE_TICK: Duration = Duration::from_secs(5);
const BACKOFF: Duration = Duration::from_secs(30);
const WATCH: Duration = Duration::from_secs(2);
/// How long after our start units may still be starting by themselves.
const SETTLING: Duration = Duration::from_secs(300);
/// Longest a resize and its check may take.
const RESIZE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest that requests are held up to shrink a server for a batch job.
const BATCH_HOLD_S: u64 = 30;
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
/// Desktop programs that use less are not worth a warning.
const OUTSIDE_MIB: u64 = 512;
/// How a warning about a running job's VRAM begins.
const OVERUSE: &str = "using ";

struct Inner {
    jobs: BTreeMap<u64, Job>,
    servers: Vec<Server>,
    store: Store,
    /// Why the database cannot be written. Nothing new is accepted or started.
    fault: Option<String>,
    /// This boot, until it has been noted on disk.
    boot: Option<String>,
    prune_at: Instant,
    /// Until then a unit seen to be down is asked about again: during boot it
    /// may start after us. Not for ever: that opens login sessions.
    settling: Instant,
    snapshot: Snapshot,
    /// Total VRAM of every card ever read, so that one that stops answering is
    /// not mistaken for one that does not exist.
    cards: BTreeMap<u32, u64>,
    /// There has been a probe that read every card.
    cards_known: bool,
    error: Option<String>,
    /// The error last written to the journal.
    reported: Option<String>,
    /// Units being reaped.
    reaping: BTreeSet<u64>,
    limits: BTreeMap<u32, policy::Limits>,
    /// Per uid: decayed usage, card-hours.
    charged: BTreeMap<u32, (f64, f64)>,
    charged_at: Option<Instant>,
    deps_dirty: bool,
    refused: BTreeSet<u64>,
    drained: BTreeSet<String>,
    /// Per uid: submits still allowed, and as of when.
    buckets: BTreeMap<u32, (f64, Instant)>,
    meter: meter::Meter,
}

/// What `Config::parse` cannot know: the mode and the groups of this machine.
/// Returns the id of `admin_group`.
pub fn check_mode(config: &Config, system: bool) -> anyhow::Result<Option<u32>> {
    for s in &config.services {
        s.check_mode(system)?;
    }
    access::group_id(&config.daemon.admin_group)
}

/// The ids in a list like `0-7,16-23`; `0..count` if there are none.
fn online_cpus(list: &str, count: u32) -> Vec<u32> {
    let range = |part: &str| {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        Some(a.parse().ok()?..=b.parse().ok()?)
    };
    let ids: Vec<u32> = list.trim().split(',').filter_map(range).flatten().collect();
    match ids.is_empty() {
        true => (0..count).collect(),
        false => ids,
    }
}

pub struct Daemon {
    /// See [`Daemon::config`].
    config: RwLock<Arc<Config>>,
    reloading: Mutex<()>,
    runner: Runner,
    dir: PathBuf,
    /// Multi-user: jobs are started by the root helper as whoever asked.
    system: bool,
    /// In user mode, who every job belongs to.
    uid: u32,
    /// Tests may claim to be another user, see [`Daemon::caller`].
    fake_users: bool,
    inner: Mutex<Inner>,
    pub keys: crate::gate::Keys,
    /// Addresses of ours that we cannot listen on (yet).
    pub unbound: Mutex<BTreeSet<String>>,
    /// What was last said of the units of the services, and when it was asked;
    /// held while asking.
    #[allow(clippy::type_complexity)]
    units: tokio::sync::Mutex<Option<(Instant, HashMap<String, bool>)>>,
    /// Card access last sent to the helper, and when; held while sending.
    #[allow(clippy::type_complexity)]
    devices: tokio::sync::Mutex<Option<(BTreeMap<String, Vec<u32>>, Instant)>>,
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

static NOTIFY: OnceLock<Option<OsString>> = OnceLock::new();

/// Keep systemd's socket from the programs we start: `systemctl` would report
/// its own end there. Only while there is one thread.
pub fn own_notify_socket() {
    NOTIFY.get_or_init(|| std::env::var_os("NOTIFY_SOCKET"));
    std::env::remove_var("NOTIFY_SOCKET");
}

/// Tell a systemd that asked (`Type=notify`) how we are.
pub fn notify(state: &str) {
    if let Some(Some(socket)) = NOTIFY.get() {
        let _ = UnixDatagram::unbound().and_then(|s| s.send_to(state.as_bytes(), socket));
    }
}

/// MiB held on each card by the processes of `unit`.
fn vram_of(snap: &Snapshot, unit: &str, strict: bool) -> BTreeMap<u32, u64> {
    let mut used = BTreeMap::new();
    for p in &snap.processes {
        if !system::in_group(&p.cgroup, unit, strict) {
            continue;
        }
        if let Some(g) = snap.gpus.iter().find(|g| g.uuid == p.uuid) {
            *used.entry(g.index).or_insert(0) += p.used_mib;
        }
    }
    used
}

/// The RAM and CPU time of the servers. The helper does not list their units, so
/// they are found by their processes on the cards.
fn server_usage(servers: &[Server], snap: &Snapshot, usage: &mut HashMap<String, Usage>) {
    for unit in servers.iter().filter(|s| s.active).filter_map(Server::unit) {
        let mine = |p: &probe::GpuProcess| Some((p.pid, system::group_of(&p.cgroup, unit)?.into()));
        let pids: BTreeMap<u32, String> = snap.processes.iter().filter_map(mine).collect();
        let Some(group) = pids.values().next() else {
            continue;
        };
        let seen = (usage.entry(unit.into())).or_insert_with(|| crate::runner::group_usage(group));
        seen.ram_mib += pids.keys().map(|p| probe::locked_mib(*p)).sum::<u64>();
    }
}

/// Seconds since boot without the time asleep, which no clock step moves.
fn mono() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the pointer is to a timespec of ours.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Daemon {
    pub fn new(config: Config, dir: PathBuf, system: bool) -> Result<Arc<Self>> {
        use std::os::unix::fs::PermissionsExt;
        let config = reload::complete(config, system)?;
        let runner = match system {
            true => Runner::Helper(Path::new(helper::RUN_DIR).join("sock")),
            false if std::env::var_os("VRAMD_NO_SYSTEMD").is_some() => Runner::Direct(dir.clone()),
            false => Runner::Systemd,
        };
        let fake_users = !system
            && matches!(runner, Runner::Direct(_))
            && std::env::var_os("VRAMD_FAKE_USERS").is_some();
        std::fs::create_dir_all(dir.join("jobs")).context("create state dir")?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let lock = store::lock(&dir.join("lock"))?;
        let mut store = reconcile::open_store(&dir)?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        let noted = std::fs::read_to_string(dir.join("boot_id")).ok();
        let rebooted = noted.as_ref().is_some_and(|b| *b != boot);
        if rebooted {
            store.new_boot()?;
        }
        // Where each job's output goes, to see whether it ever started.
        let log = |id, uid| system::log_file(system, &dir, id, uid);
        let jobs = reconcile::restore(&store, log, rebooted)?;
        let servers = config
            .services
            .iter()
            .map(|cfg| {
                let marker = dir.join(marker(&cfg.name));
                if rebooted {
                    let _ = std::fs::remove_file(&marker);
                    let _ = std::fs::remove_file(dir.join(shrunk_marker(&cfg.name)));
                }
                // Started before we restarted, so possibly still loading.
                let up = marker.exists();
                let state = if up { Svc::Starting } else { Svc::Stopped };
                let handle = Handle::new(&cfg.name, state);
                handle.set_timeouts(cfg.timeouts());
                Server {
                    cfg: cfg.clone(),
                    settled: false,
                    handle,
                    active: up,
                    busy: up,
                    drain_since: None,
                    evict: BTreeSet::new(),
                    retry_at: None,
                    detail: String::new(),
                    yielded_to: None,
                    keep_until: None,
                    failed_checks: 0,
                    stopped_by_us: false,
                    known: false,
                    shrunk: std::fs::read_to_string(dir.join(shrunk_marker(&cfg.name)))
                        .ok()
                        .and_then(|t| t.parse().ok()),
                    unsure: true,
                    resizing: None,
                    resized_at: None,
                    rigid: false,
                    fails: 0,
                    hold_after: None,
                }
            })
            .collect();
        let drained = store.drains()?.into_iter().map(|d| d.gpu_uuid).collect();
        let users: BTreeMap<u32, &String> =
            jobs.values().map(|j| (j.rec.uid, &j.rec.user)).collect();
        let resolve = |user| config.limits.resolve(user, &access::groups(user));
        let limits = users
            .into_iter()
            .map(|(uid, user)| (uid, resolve(user)))
            .collect();
        let mut inner = Inner {
            jobs,
            servers,
            store,
            fault: None,
            boot: (noted.as_ref() != Some(&boot)).then_some(boot),
            prune_at: Instant::now(),
            settling: Instant::now() + SETTLING,
            snapshot: Snapshot::default(),
            cards: BTreeMap::new(),
            cards_known: false,
            error: Some("starting: the machine has not been read yet".into()),
            reported: None,
            reaping: BTreeSet::new(),
            limits,
            charged: BTreeMap::new(),
            charged_at: None,
            deps_dirty: true,
            refused: BTreeSet::new(),
            drained,
            buckets: BTreeMap::new(),
            meter: Default::default(),
        };
        inner.sync();
        Ok(Arc::new(Self {
            keys: Arc::new(std::sync::RwLock::new(inner.store.hashes()?)),
            runner,
            unbound: Mutex::default(),
            config: RwLock::new(Arc::new(config)),
            reloading: Mutex::default(),
            dir,
            system,
            // SAFETY: getuid() takes no arguments and cannot fail.
            uid: unsafe { libc::getuid() },
            fake_users,
            inner: Mutex::new(inner),
            units: tokio::sync::Mutex::new(None),
            devices: tokio::sync::Mutex::new(None),
            kick: Notify::new(),
            closing: AtomicBool::new(false),
            _lock: lock,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("daemon state")
    }

    pub fn system(&self) -> bool {
        self.system
    }

    pub fn handles(&self) -> Vec<(Service, Arc<Handle>)> {
        self.lock()
            .servers
            .iter()
            .map(|s| (s.cfg.clone(), s.handle.clone()))
            .collect()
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
        sched::never_fits(&host, &self.config().headroom.headroom(), &req)
    }

    /// Fail queued jobs that got in before the machine was known, or that it
    /// or their owner's limits have since become too small for.
    fn refuse_impossible(&self, inner: &mut Inner) {
        let verdicts: Vec<(u64, Option<String>)> = inner
            .jobs
            .values()
            .filter(|j| j.rec.state == State::Queued)
            .map(|j| {
                let why = self.impossible(inner, &j.rec.ask.request);
                (j.rec.id, why.or_else(|| limits::allow(inner, &j.rec).err()))
            })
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
            job.refuse(reason);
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
        self.check_servers(true).await;
        tokio::spawn(self.clone().watch());
        loop {
            // The watchdog is fed only from here, after each step that ended:
            // a stuck step stops it.
            let usage = self.tick().await;
            notify("WATCHDOG=1");
            self.measure(&usage).await;
            self.sync_devices().await;
            notify("WATCHDOG=1");
            let pause = if self.lock().idle() { IDLE_TICK } else { TICK };
            tokio::select! {
                () = tokio::time::sleep(pause) => {}
                () = self.kick.notified() => {}
            }
        }
    }

    /// Returns what the units were found to use.
    async fn tick(self: &Arc<Self>) -> HashMap<String, Usage> {
        let probed_at = Instant::now();
        // What became ready while the probe ran is not in it.
        for s in &mut self.lock().servers {
            s.before_probe();
        }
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
        let mut usage = self.runner.usage(&units).await;
        if let (Ok(usage), Ok(snap)) = (&mut usage, &probed) {
            server_usage(&self.lock().servers, snap, usage);
        }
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
        // Without the helper nothing is known to have ended, and nothing starts.
        let degraded = self.system && usage.is_err();
        let usage = usage.unwrap_or_else(|e| {
            inner.error = Some(match degraded {
                true => format!("the helper cannot be asked, so nothing new starts: {e:#}"),
                false => format!("{e:#}"),
            });
            Default::default()
        });
        let i = &mut *inner;
        if i.reported != i.error {
            eprintln!(
                "vramd: {}",
                i.error.as_deref().unwrap_or("the error is over")
            );
            i.reported = i.error.clone();
        }
        for g in &i.snapshot.gpus {
            let total = i.cards.entry(g.index).or_insert(0);
            *total = g.total_mib.max(*total);
        }
        i.cards_known |= i.snapshot.error.is_none();
        for s in &mut i.servers {
            s.look(&i.snapshot);
        }
        self.reap(&mut inner, &usage, rebooting);
        self.refuse_impossible(&mut inner);
        self.warn_overuse(&mut inner);
        self.drain(&mut inner);
        // A server resized since the probe is not as measured: the kick it sent
        // brings a tick that knows.
        let stale = |s: &Server| s.resized_at.is_some_and(|t| t >= probed_at);
        let stale = inner.servers.iter().any(stale);
        // Nothing starts unless what has happened so far is on disk.
        if inner.sync() && self.note_boot(&mut inner) && !degraded && !stale {
            self.release_ready(&mut inner);
            self.schedule(&mut inner, &usage);
            inner.sync();
        } else if !stale {
            // Nothing starts, so no start can be foreseen.
            for job in inner.jobs.values_mut() {
                job.rec.estimated_start = None;
            }
        }
        self.note_peaks(&mut inner, &usage);
        if self.system && !degraded {
            self.sweep(&mut inner, &usage);
        }
        // Logs of pruned jobs are the helper's to delete.
        if !degraded {
            self.prune(&mut inner);
        }
        usage
    }

    /// A reboot is noted only once what it did to the jobs is on disk.
    fn note_boot(&self, inner: &mut Inner) -> bool {
        if let Some(boot) = &inner.boot {
            // Never left half written: that would pass for another boot.
            let new = self.dir.join("boot_id.new");
            let write = std::fs::write(&new, boot);
            match write.and_then(|()| std::fs::rename(new, self.dir.join("boot_id"))) {
                Ok(()) => inner.boot = None,
                Err(e) => inner.fault = Some(format!("boot_id: {e}")),
            }
        }
        inner.boot.is_none()
    }

    /// Forget jobs past retention, one batch per tick. In system mode the
    /// helper removes their logs first, and until it has, their rows stay.
    fn prune(self: &Arc<Self>, inner: &mut Inner) {
        let days = self.config().daemon.history_days;
        if days == 0 || Instant::now() < inner.prune_at {
            return;
        }
        // Also when to try again, should anything below fail or hang.
        inner.prune_at = Instant::now() + PRUNE_EVERY;
        let before = now().saturating_sub(days.saturating_mul(86_400));
        let old = match inner.store.expired(before) {
            Ok(old) if old.is_empty() => return,
            Ok(old) => old,
            Err(e) => return eprintln!("vramd: cannot prune old jobs: {e:#}"),
        };
        if !self.system {
            return self.forget(inner, &old);
        }
        let daemon = self.clone();
        tokio::spawn(async move {
            let logs = old.iter().filter(|j| j.3).map(|j| (j.0, j.2)).collect();
            match daemon.runner.unlog(logs).await {
                Ok(()) => daemon.forget(&mut daemon.lock(), &old),
                Err(e) => eprintln!("vramd: cannot remove old logs yet: {e:#}"),
            }
        });
    }

    fn forget(&self, inner: &mut Inner, old: &[store::Old]) {
        match inner.store.prune(old, &self.dir.join("jobs")) {
            // There may be more.
            Ok(()) => inner.prune_at = Instant::now(),
            Err(e) => eprintln!("vramd: cannot prune old jobs: {e:#}"),
        }
    }

    /// Say in its detail, never on disk, that a job sharing cards holds clearly
    /// more VRAM than it declared. Nothing is done about it.
    fn warn_overuse(&self, inner: &mut Inner) {
        let snap = &inner.snapshot;
        for job in inner.jobs.values_mut() {
            let (req, detail) = (&job.rec.ask.request, &job.rec.detail);
            // Any other detail matters more, and only a running job has none.
            let free = detail.is_empty() || detail.starts_with(OVERUSE);
            if job.rec.state != State::Running || req.exclusive || !free {
                continue;
            }
            let used = vram_of(snap, &job.unit(), self.system);
            let used = used.into_values().max().unwrap_or(0);
            // CUDA's own few hundred MiB are easily forgotten.
            let over = used > req.vram_mib + (req.vram_mib / 10).max(512);
            job.rec.detail = match over {
                true => format!("{OVERUSE}{used} MiB of {} MiB declared", req.vram_mib),
                false => String::new(),
            };
        }
    }

    fn holders(&self, inner: &Inner, usage: &HashMap<String, Usage>) -> Vec<Holder> {
        let snap = &inner.snapshot;
        let mut holders = Vec::new();
        let left =
            |total: u64, at: Option<Instant>| Some(total.saturating_sub(at?.elapsed().as_secs()));
        for job in inner.jobs.values().filter(|j| j.rec.state.holds()) {
            let unit = job.unit();
            let grace = self.grace_s(&job.rec);
            let limit = job.rec.time_limit_s.map(|t| t.saturating_add(grace));
            let ends_s = match job.rec.state {
                State::Stopping => left(grace, job.stop_since),
                _ => limit.and_then(|t| left(t, job.run_since)),
            };
            holders.push(Holder {
                id: job.rec.id,
                class: job.rec.ask.class,
                req: job.rec.ask.request.clone(),
                gpus: job.rec.gpus.clone(),
                // Jobs are only ours in the helper's slice; services run anywhere.
                vram_used: vram_of(snap, &unit, self.system),
                ram_used_mib: usage.get(&unit).map_or(0, |u| u.ram_mib),
                yields_to_higher: job.yields(),
                yields_to_lower: false,
                leaving: job.rec.state == State::Stopping,
                user: job.rec.uid,
                array: job.rec.array.map(|a| a.id),
                ends_s,
            });
        }
        for (i, s) in inner.servers.iter().enumerate().filter(|(_, s)| s.active) {
            let mut req = s.cfg.request();
            req.vram_mib = s.size(snap);
            let state = s.handle.state();
            let kept = s.keep_until.is_some_and(|t| t > Instant::now());
            // A healthy server that cannot be attributed has what it asked for.
            let settled = state == Svc::Running && s.settled;
            let mut vram_used = s
                .unit()
                .map(|u| vram_of(snap, u, false))
                .unwrap_or_default();
            if settled && vram_used.is_empty() {
                vram_used = s.cfg.gpus.iter().map(|g| (*g, req.vram_mib)).collect();
            }
            let ram_used_mib = s
                .unit()
                .and_then(|u| usage.get(u))
                .map_or(if settled { req.ram_mib } else { 0 }, |u| u.ram_mib);
            holders.push(Holder {
                id: server_id(i),
                class: Class::Service,
                req,
                gpus: s.cfg.gpus.clone(),
                vram_used,
                ram_used_mib,
                yields_to_higher: state != Svc::Starting && !kept,
                yields_to_lower: !kept
                    && state == Svc::Running
                    && s.handle.idle_for() >= Duration::from_secs(s.cfg.idle_yield_s),
                leaving: matches!(state, Svc::Draining | Svc::Stopping),
                user: u32::MAX,
                array: None,
                ends_s: None,
            });
        }
        holders
    }

    fn waiters(&self, inner: &Inner, usage: &HashMap<String, Usage>) -> Vec<Waiter> {
        // An attached client that is not listening cannot be granted anything.
        let queued = || {
            inner.jobs.values().filter(|j| {
                j.rec.state == State::Queued
                    && (j.rec.ask.kind == Kind::Submit || j.events.is_some())
                    // The unit of an earlier run is not reaped yet.
                    && !(self.system && usage.contains_key(&j.unit()))
                    && !inner.reaping.contains(&j.rec.id)
            })
        };
        let score = limits::scorer(inner);
        let waiter = |j: &Job| {
            let allowed = limits::allow(inner, &j.rec);
            Waiter {
                id: j.rec.id,
                class: j.rec.ask.class,
                priority: j.rec.ask.priority,
                seq: j.rec.id,
                req: j.rec.ask.request.clone(),
                may_preempt: true,
                score: score(&j.rec).total,
                time_s: (allowed.as_ref().ok())
                    .and_then(|t| Some(t.as_ref()?.saturating_add(self.grace_s(&j.rec)))),
                user: j.rec.uid,
                quota: inner.limits[&j.rec.uid].quota.clone(),
                array: j.rec.array.map(|a| (a.id, a.limit)),
                // Nothing starts before its dependencies are met.
                held: match (j.rec.parked, j.rec.eligible) {
                    (Some(by), _) if by == j.rec.uid => Some("parked until `vramd unpark`".into()),
                    (Some(_), _) => Some("parked by an admin".into()),
                    (_, None) => Some(j.rec.detail.clone()),
                    _ => limits::hours_block(inner, &j.rec).or(allowed.err()),
                },
            }
        };
        let mut waiters: Vec<Waiter> = queued().map(waiter).collect();
        for (i, s) in inner.servers.iter().enumerate() {
            if s.active || s.retry_at.is_some_and(|t| t > Instant::now()) {
                continue;
            }
            let owes = s.yielded_to.and_then(|id| inner.jobs.get(&id));
            let held = |j: &Job| inner.refused.contains(&j.rec.id);
            if owes.is_some_and(|j| j.rec.state == State::Queued && !held(j)) {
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
                let short = ["waiting for RAM", "waiting for CPUs"].contains(&&*j.rec.detail);
                (wants_card || short) && !held(j)
            });
            if s.handle.waiting() > 0 || (s.cfg.resident && !job_waiting) {
                waiters.push(Waiter {
                    id: server_id(i),
                    class: Class::Service,
                    // One with requests goes before one that is merely resident.
                    priority: i32::from(s.handle.waiting() > 0),
                    seq: i as u64,
                    req: s.cfg.request(),
                    may_preempt: s.handle.waiting() > 0,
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
        for job in inner.jobs.values_mut() {
            if std::mem::take(&mut job.evict) && job.rec.state == State::Running {
                self.revoke(job, PREEMPTED);
            }
        }
        self.reapply(inner);
        self.charge(inner);
        let snap = &inner.snapshot;
        let cards = inner.cards.iter().map(|(&index, &total_mib)| {
            let now = snap.gpus.iter().find(|g| g.index == index);
            Gpu {
                index,
                total_mib: now.map_or(total_mib, |g| g.total_mib),
                free_mib: now.map_or(0, |g| g.free_mib),
                online: now.is_some(),
                drained: now.is_some_and(|g| inner.drained.contains(&g.uuid)),
            }
        });
        let host = Host {
            gpus: cards.collect(),
            ram_total_mib: snap.ram_total_mib,
            ram_available_mib: snap.ram_available_mib,
            cpus: snap.cpus,
        };
        let holders = self.holders(inner, usage);
        let waiters = self.waiters(inner, usage);
        let room = self.config().headroom.headroom();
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
                    s.make_room(*waiter);
                }
            } else if let Some(job) = inner.jobs.get_mut(id) {
                self.revoke(job, PREEMPTED);
            }
        }

        for r in &decision.resize {
            if let Some(i) = server_of(r.holder) {
                let job = r.waiter.and_then(|w| inner.jobs.get(&w));
                let batch = job.is_some_and(|j| j.rec.ask.class == Class::Batch);
                let s = &mut inner.servers[i];
                self.begin_resize(i, s, r.vram_mib, r.limit_mib, r.waiter, batch);
            }
        }

        for (id, gpus) in decision.grants {
            if let Some(index) = server_of(id) {
                let s = &mut inner.servers[index];
                s.detail.clear();
                self.spawn_start(index, s, true);
                continue;
            }
            if inner.fault.is_none() {
                self.grant(inner, id, gpus);
            }
        }

        inner.refused = decision.refused;
        let at = now();
        for job in inner.jobs.values_mut() {
            let eta = decision.eta_s.get(&job.rec.id);
            job.rec.estimated_start = eta.map(|s| at.saturating_add(*s));
        }
        for (id, mut reason) in decision.blocked {
            // A card never read is not proof that it is missing.
            if snap_failed && reason.contains("cards of that size") {
                reason = "waiting: GPUs cannot be read".into();
            }
            if let Some(s) = server_of(id).map(|i| &mut inner.servers[i]) {
                // Say why, or clients just wait with nothing to go on.
                if s.detail != reason {
                    eprintln!("vramd: {} cannot start: {reason}", s.cfg.name);
                    s.detail = reason;
                }
                continue;
            }
            if let Some(job) = inner.jobs.get_mut(&id) {
                let on = |s: &&Server| match &job.rec.ask.request.gpus {
                    GpuSelect::Pinned(ids) => ids.iter().any(|g| s.cfg.gpus.contains(g)),
                    any => *any != GpuSelect::None,
                };
                let used =
                    |s: &&Server| s.active && s.handle.idle_for().as_secs() < s.cfg.idle_yield_s;
                let batch = job.rec.ask.class == Class::Batch;
                if batch && reason == "waiting for GPU memory" {
                    if let Some(s) = inner.servers.iter().find(|s| on(s) && used(s)) {
                        reason += &format!(" ({} is in use)", s.cfg.name);
                    }
                }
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
        let (cpus, headroom) = (snap.cpus, self.config().headroom.cpus);
        let allowed = inner.jobs.get(&id).map(|j| limits::allow(inner, &j.rec));
        let (Some(job), Some(Ok(time_limit_s))) = (inner.jobs.get_mut(&id), allowed) else {
            return;
        };
        let ask = &job.rec.ask;
        // A person's session is reserved for, not fenced in.
        // In system mode only a hold without a command goes without limits.
        let limits = if ask.kind == Kind::Hold && (!self.system || ask.cmd.is_empty()) {
            Limits::default()
        } else {
            let cpu_list = if self.config().daemon.pin_cpus {
                let online = std::fs::read_to_string("/sys/devices/system/cpu/online");
                online_cpus(&online.unwrap_or_default(), cpus)
                    .into_iter()
                    .skip(headroom as usize)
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
        let submit = job.rec.ask.kind == Kind::Submit;
        if submit {
            // Left by an earlier run, it would pass for this one's.
            let _ = std::fs::remove_file(self.exit_path(id));
            // The wrapper removes this: while it is there, the run has not begun.
            if !self.system {
                let _ = std::fs::write(self.exit_path(id).with_extension("new"), "");
            }
        }
        let totals: Vec<u64> = gpus
            .iter()
            .filter_map(|i| inner.cards.get(i))
            .copied()
            .collect();
        let host = (inner.cards.len(), snap.cpus, snap.ram_total_mib);
        let cost_rate = policy::charge_rate(&ask.request, &totals, host.0, host.1, host.2);
        let start = Change {
            state: State::Running,
            at: now(),
            mono: mono(),
            gpus: gpus.clone(),
            limits: limits.clone(),
            gpu_uuids: uuids.clone(),
            cost_rate,
            time_limit_s,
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
        job.rec.started = Some(start.at);
        job.run_since = Some(Instant::now());
        job.rec.detail.clear();
        job.exit = None;
        job.rec.gpus = gpus.clone();
        job.rec.limits = limits;
        job.rec.time_limit_s = time_limit_s;
        job.rec.gpu_uuids = uuids;
        job.report();
        if submit {
            tokio::spawn(self.clone().spawn_job(id));
        } else if self.system {
            tokio::spawn(self.clone().adopt_job(id));
        } else {
            job.send(system::granted(&job.rec, job.unit(), false));
        }
    }

    async fn spawn_job(self: Arc<Self>, id: u64) {
        let (rec, unit) = {
            let mut inner = self.lock();
            let Some(job) = inner.jobs.get_mut(&id) else {
                return;
            };
            // Cancelled or preempted since it was granted: do not start it.
            if job.rec.state != State::Running {
                job.never_ran();
                inner.sync();
                return;
            }
            (job.rec.clone(), job.unit())
        };
        let grant_env = system::grant_env(&rec);
        let mut env: Vec<(String, String)> = rec
            .ask
            .env
            .iter()
            .filter(|(k, _)| !grant_env.iter().any(|(g, _)| g == k))
            .cloned()
            .collect();
        env.extend(grant_env);
        let log = self.log_path(id, rec.uid);
        let exit_file = self.exit_path(id);
        let spec = JobSpec {
            job: &rec,
            unit: &unit,
            env: &env,
            log: &log,
            exit_file: &exit_file,
            grace: Duration::from_secs(self.grace_s(&rec)),
        };
        // Nothing starts on a machine that is going down: it stays queued.
        let mut result = None;
        let mut why = "waiting: shutting down";
        self.sync_devices().await;
        if !self.runner.shutting_down().await {
            result = Some(self.runner.spawn(&spec).await);
        }
        if matches!(result, Some(Err(_))) && self.runner.shutting_down().await {
            result = None;
        }
        if matches!(&result, Some(Err(e)) if unreachable(e)) {
            result = None;
            why = "waiting: the helper is down";
        }
        if matches!(&result, Some(Err(e)) if disk_full(e)) {
            result = None;
            why = "waiting: the disk is full";
        }
        let mut inner = self.lock();
        if let Some(job) = inner.jobs.get_mut(&id) {
            let Some(result) = result else {
                if job.rec.state == State::Running {
                    job.requeue(why);
                } else {
                    job.never_ran();
                }
                inner.sync();
                return;
            };
            match result {
                Ok(()) => {
                    job.spawned = true;
                    // Cancelled while it was starting.
                    if job.rec.state != State::Running {
                        self.stop_unit(job, false);
                    }
                }
                Err(e) if job.rec.state == State::Running => {
                    let detail = format!("could not start: {e:#}");
                    job.fail(detail.chars().take(500).collect::<String>());
                }
                Err(_) => job.never_ran(),
            }
            inner.sync();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_online_cpus_are_listed() {
        assert_eq!(online_cpus("0-2,8-9,12\n", 6), [0, 1, 2, 8, 9, 12]);
        assert_eq!(online_cpus("", 3), [0, 1, 2]);
    }

    /// A daemon that is not running: the test decides when anything happens.
    fn idle(dir: &Path) -> (Arc<Daemon>, Caller, Ask) {
        let mut daemon = Daemon::new(Config::default(), dir.into(), false).unwrap();
        Arc::get_mut(&mut daemon).unwrap().runner = Runner::Direct(dir.into());
        let who = Caller {
            uid: daemon.uid,
            gid: 0,
            pid: None,
            admin: false,
        };
        let ask = serde_json::from_value(serde_json::json!({
            "kind": "submit", "name": "t", "class": "batch", "requeue": true,
            "request": {"gpus": "none", "vram_mib": 0, "ram_mib": 1, "cpus": 1},
            "cmd": ["true"], "cwd": "/",
        }));
        (daemon, who, ask.unwrap())
    }

    #[tokio::test]
    async fn a_vram_warning_does_not_follow_a_job_into_stopping() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, who, ask) = idle(dir.path());
        let id = daemon.submit(&who, ask, None).unwrap();
        let mut inner = daemon.lock();
        let job = inner.jobs.get_mut(&id).unwrap();
        job.rec.state = State::Running;
        job.rec.detail = format!("{OVERUSE}2 MiB of 1 MiB declared");
        daemon.abandon(job);
        assert_eq!(job.rec.detail, "");
    }

    #[tokio::test]
    async fn a_job_told_to_leave_right_after_its_grant_is_never_started() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, who, ask) = idle(dir.path());
        for (cancel, after) in [(true, State::Cancelled), (false, State::Queued)] {
            let id = daemon.submit(&who, ask.clone(), None).unwrap();
            // The start runs only once this task yields.
            daemon.grant(&mut daemon.lock(), id, Vec::new());
            match cancel {
                true => daemon.cancel(&who, id).unwrap(),
                false => daemon.lock().jobs.get_mut(&id).unwrap().stop(PREEMPTED),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!daemon.log_path(id, who.uid).exists(), "it was started");
            let rec = daemon.lock().record(&who, id).unwrap();
            assert_eq!(rec.state, after);
        }
    }

    #[tokio::test]
    async fn a_job_preempted_while_its_start_fails_is_queued_again() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, who, mut ask) = idle(dir.path());
        ask.cwd = "/nonexistent".into();
        let id = daemon.submit(&who, ask, None).unwrap();
        let held = daemon.devices.lock().await; // the start waits here
        daemon.grant(&mut daemon.lock(), id, Vec::new());
        tokio::time::sleep(Duration::from_millis(50)).await;
        daemon.lock().jobs.get_mut(&id).unwrap().stop(PREEMPTED);
        drop(held);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let rec = daemon.lock().record(&who, id).unwrap();
        assert_eq!(rec.state, State::Queued, "{}", rec.detail);
    }

    #[tokio::test]
    async fn a_requeued_job_forgets_the_grace_of_its_last_run() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, who, ask) = idle(dir.path());
        let id = daemon.submit(&who, ask, None).unwrap();
        daemon.grant(&mut daemon.lock(), id, Vec::new());
        daemon.lock().jobs.get_mut(&id).unwrap().stop(PREEMPTED);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let job = &daemon.lock().jobs[&id];
        assert_eq!((job.rec.state, job.stop_since), (State::Queued, None));
    }

    #[tokio::test]
    async fn a_job_that_ended_just_before_its_card_was_cleared_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, who, ask) = idle(dir.path());
        let who = Caller { admin: true, ..who };
        let card = r#"{"gpus":[{"index":0,"uuid":"a","total_mib":24000,"free_mib":24000}],
            "ram_total_mib":9000,"ram_available_mib":9000,"cpus":8}"#;
        daemon.lock().snapshot = serde_json::from_str(card).unwrap();
        for (secs, after) in [("0", State::Done), ("60", State::Stopping)] {
            let mut ask = ask.clone();
            (ask.preemptible, ask.cmd) = (true, vec!["sleep".into(), secs.into()]);
            let id = daemon.submit(&who, ask, None).unwrap();
            daemon.grant(&mut daemon.lock(), id, vec![0]);
            let ended = || daemon.exit_path(id).exists();
            for _ in 0..100 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if daemon.lock().jobs[&id].spawned && (ended() || secs == "60") {
                    break;
                }
            }
            // It is not known yet whether it has ended.
            let left = daemon.set_drain(&who, "0", Some("fan".into()), true);
            assert_eq!(left.unwrap(), []);
            {
                let mut inner = daemon.lock();
                daemon.reap(&mut inner, &HashMap::new(), false);
                daemon.schedule(&mut inner, &HashMap::new());
                assert_eq!(inner.jobs[&id].rec.state, after);
            }
            for _ in 0..100 {
                if ended() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(ended(), "never told to stop");
        }
    }

    #[tokio::test]
    async fn an_absurd_time_limit_is_refused_not_a_database_fault() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, who, mut ask) = idle(dir.path());
        ask.time_s = Some(u64::MAX);
        assert!(daemon.submit(&who, ask, None).is_err());
        assert_eq!(daemon.lock().fault, None);
    }
}
