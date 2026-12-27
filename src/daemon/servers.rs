//! The configured LLM servers: starting, draining, stopping and watching them.

use super::*;
use crate::sched::RESIZE_MARGIN_MIB;

pub(super) struct Server {
    pub cfg: Service,
    pub handle: Arc<Handle>,
    /// Was running when the last probe began.
    pub settled: bool,
    /// Holds its cards.
    pub active: bool,
    /// A start or stop command is running.
    pub busy: bool,
    pub drain_since: Option<Instant>,
    /// Cards that `drain --preempt` wants it off.
    pub evict: BTreeSet<u32>,
    pub retry_at: Option<Instant>,
    pub detail: String,
    /// Who it last made room for. It must not jump back ahead of a job.
    pub yielded_to: Option<u64>,
    /// Not to be asked to leave until then: stopping it failed.
    pub keep_until: Option<Instant>,
    pub failed_checks: u32,
    /// We stopped it. A health check that still answers (a slow shutdown) is
    /// then no reason to think it is back.
    pub stopped_by_us: bool,
    /// Its unit was seen to be down since we last had reason to doubt it
    /// (see also `Inner::settling`).
    pub known: bool,
    /// The size it was last told to have on each card; also on disk.
    pub shrunk: Option<u64>,
    /// Not measured since we started, or since it last failed a health check. It
    /// may have restarted meanwhile, at full size, and still be loading.
    pub unsure: bool,
    /// The size a resize under way is heading for; `vram` restores.
    pub resizing: Option<u64>,
    /// When the last resize ended: an older snapshot no longer holds.
    pub resized_at: Option<Instant>,
    /// A shrink failed: stop it instead until it has been restarted.
    pub rigid: bool,
    /// Resizes that failed or found it busy, in a row.
    pub fails: u32,
    /// Until then a batch job does not hold up requests to shrink it, and
    /// waits for a moment without any.
    pub hold_after: Option<Instant>,
    /// Where its unit lives: see `home`.
    pub home: Option<String>,
}

/// What the control group of a service's unit starts with; `None` for a system
/// unit, which is anywhere but below a user. Any user may run a unit of that name.
pub(super) fn home(system: bool, cfg: &Service) -> Option<String> {
    match &cfg.control {
        Control::Systemd { user: None, .. } if system => None,
        Control::Systemd {
            user: Some(user), ..
        } => {
            let uid = access::entry("passwd", user, 2).unwrap_or_default();
            Some(format!("/user.slice/user-{uid}.slice/"))
        }
        _ => Some(String::new()),
    }
}

impl Server {
    /// Whether a process with this control group is its own.
    pub fn owns(&self, cgroup: &str) -> bool {
        let at_home = match &self.home {
            Some(home) => cgroup.starts_with(home),
            None => !cgroup.starts_with("/user.slice/"),
        };
        at_home && (self.unit()).is_some_and(|unit| system::in_group(cgroup, unit, false))
    }

    pub fn unit(&self) -> Option<&str> {
        match &self.cfg.control {
            Control::Systemd { systemd, .. } => Some(systemd),
            Control::Command { .. } => None,
        }
    }

    pub fn measure(&self, snap: &Snapshot) -> Option<Measured> {
        elastic::measure(snap, |group| self.owns(group), &self.cfg.gpus)
    }

    /// A probe is about to start: is it up from here on?
    pub fn before_probe(&mut self) {
        let sick = self.unsure && self.failed_checks > 0;
        self.settled = self.handle.state() == Svc::Running && !sick;
    }

    /// Its size is known once it was up for a whole probe that found it.
    pub fn look(&mut self, snap: &Snapshot) {
        self.unsure &= !self.settled || self.measure(snap).is_none();
    }

    /// Drain it for job `waiter`; `drain` stops it once its requests are done.
    pub fn make_room(&mut self, waiter: u64) {
        (self.drain_since, self.yielded_to) = (Some(Instant::now()), Some(waiter));
        self.handle.set_state(Svc::Draining);
    }

    /// What it is charged on each card: once shrunk, the most measured on any.
    pub fn size(&self, snap: &Snapshot) -> u64 {
        let full = self.cfg.vram;
        match self.shrunk {
            Some(target) if self.resizing != Some(full) && !self.unsure => self
                .measure(snap)
                .map_or(target, |m| m.server_mib.min(full)),
            _ => full,
        }
    }

    /// `None` unless it can be resized now.
    pub fn elastic(&self) -> Option<Elastic> {
        let full_mib = self.cfg.vram;
        let min = self.cfg.min_vram?;
        let waiting = self.resizing.is_none() && self.retry_at.is_some_and(|t| t > Instant::now());
        (self.active && !waiting).then_some(Elastic {
            // Still growable, but never shrunk again.
            min_mib: if self.rigid { full_mib } else { min },
            full_mib,
            pending: self.resizing,
        })
    }
}

impl Daemon {
    /// Stop draining servers once their requests have finished, and begin with
    /// those that have to leave a drained card.
    pub(super) fn drain(self: &Arc<Self>, inner: &mut Inner) {
        let wanted: BTreeSet<u64> = inner
            .jobs
            .values()
            .filter(|j| j.rec.state == State::Queued)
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
            let evict = !s.evict.is_empty();
            if evict && s.active && !s.busy && s.handle.state() == Svc::Running {
                // Not at once again after a stop that failed.
                if s.keep_until.is_none_or(|t| t <= Instant::now()) {
                    s.drain_since = Some(Instant::now());
                    s.handle.set_state(Svc::Draining);
                }
            }
            if !s.active || s.busy || s.handle.state() != Svc::Draining {
                continue;
            }
            if !evict && !s.yielded_to.is_some_and(|w| wanted.contains(&w)) {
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
            self.spawn_stop(i, s);
        }
    }

    /// Run the stop command, each try bounded, until it works or the server
    /// turns out to answer still. Returns that last, and what went wrong.
    async fn stop_command(&self, index: usize, cfg: &Service) -> (bool, Option<String>) {
        let limit = Duration::from_secs(cfg.start_timeout_s);
        let mut error = String::new();
        for attempt in 1..=STOP_TRIES {
            let stop = self.runner.service(cfg, false);
            let result = tokio::time::timeout(limit, stop)
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")));
            let Err(e) = result else {
                return (false, None);
            };
            error = format!("stop failed (try {attempt}/{STOP_TRIES}): {e:#}");
            eprintln!("vramd: {}: {error}", cfg.name);
            self.lock().servers[index].detail = error.clone();
            if healthy(cfg).await {
                return (true, Some(error));
            }
            tokio::time::sleep(TICK).await;
        }
        (false, Some(error))
    }

    pub(super) fn spawn_start(self: &Arc<Self>, index: usize, s: &mut Server, launch: bool) {
        if launch {
            // At full size from now on, even if it died shrunk while we were away.
            self.forget_shrink(s);
        }
        (s.active, s.busy) = (true, true);
        s.handle.set_state(Svc::Starting);
        tokio::spawn(self.clone().start_server(index, launch));
    }

    fn spawn_stop(self: &Arc<Self>, index: usize, s: &mut Server) {
        s.busy = true;
        s.handle.set_state(Svc::Stopping);
        tokio::spawn(self.clone().stop_server(index));
    }

    fn server_stopped(&self, s: &mut Server) {
        let _ = std::fs::remove_file(self.dir.join(marker(&s.cfg.name)));
        self.forget_shrink(s);
        s.active = false;
        s.evict.clear();
        s.stopped_by_us = true;
        s.handle.set_state(Svc::Stopped);
    }

    /// Its size is no longer known to be small, nor its resizing in doubt.
    fn forget_shrink(&self, s: &mut Server) {
        let _ = std::fs::remove_file(self.dir.join(shrunk_marker(&s.cfg.name)));
        (s.shrunk, s.rigid, s.fails, s.hold_after) = (None, false, 0, None);
    }

    async fn stop_server(self: Arc<Self>, index: usize) {
        let cfg = self.lock().servers[index].cfg.clone();
        // A failed stop of a server that is gone anyway is a stop.
        let (still_up, error) = self.stop_command(index, &cfg).await;
        let mut inner = self.lock();
        let s = &mut inner.servers[index];
        s.busy = false;
        s.drain_since = None;
        s.known = error.is_none();
        if let Some(e) = error {
            s.detail = e;
        }
        if still_up {
            s.keep_until = Some(Instant::now() + BACKOFF);
            s.yielded_to = None;
            s.handle.set_state(Svc::Running);
        } else {
            self.server_stopped(s);
        }
        drop(inner);
        self.kick.notify_one();
    }

    /// Resize a running server to `target`; its full size restores it.
    pub(super) fn begin_resize(
        self: &Arc<Self>,
        index: usize,
        s: &mut Server,
        target: u64,
        limit: u64,
        waiter: Option<u64>,
        batch: bool,
    ) {
        // Growing back is not worth holding up a request.
        let patient =
            target >= s.cfg.vram || batch && s.hold_after.is_some_and(|t| t > Instant::now());
        let streaming = patient && s.handle.in_flight() > 0;
        let unread = s.unsure && !s.settled;
        if s.busy || s.handle.state() != Svc::Running || streaming || unread {
            return;
        }
        let before = s.shrunk;
        if target < s.cfg.vram {
            // On disk first: we may die with the server small.
            let marker = self.dir.join(shrunk_marker(&s.cfg.name));
            if let Err(e) = std::fs::write(marker, target.to_string()) {
                eprintln!("vramd: {}: cannot record the resize: {e}", s.cfg.name);
                s.rigid = true;
                return;
            }
            s.shrunk = Some(target);
        }
        (s.busy, s.resizing) = (true, Some(target));
        s.handle.set_state(Svc::Resizing);
        let waiter = waiter.map(|id| (id, batch));
        tokio::spawn(
            self.clone()
                .resize_server(index, target, limit, waiter, before),
        );
    }

    async fn resize_server(
        self: Arc<Self>,
        index: usize,
        target: u64,
        limit: u64,
        waiter: Option<(u64, bool)>,
        before: Option<u64>,
    ) {
        let (cfg, handle) = {
            let s = &self.lock().servers[index];
            (s.cfg.clone(), s.handle.clone())
        };
        // Strata refuses while it decodes. Held requests get a 503 after
        // `max_hold_s`: leave the resize its time within that.
        let wait = cfg.drain_timeout_s.min(cfg.max_hold_s);
        let wait = wait.saturating_sub(RESIZE_TIMEOUT.as_secs() + 5);
        // Batch work is not worth a long hold either: it tries again later.
        let batch = waiter.is_some_and(|(_, batch)| batch);
        let wait = if batch { wait.min(BATCH_HOLD_S) } else { wait };
        let deadline = Instant::now() + Duration::from_secs(wait);
        while handle.in_flight() > 0 && Instant::now() < deadline {
            tokio::time::sleep(DRAIN_POLL).await;
        }
        let streaming = handle.in_flight() > 0;
        let full = target >= cfg.vram;
        let hook = if full { &cfg.restore } else { &cfg.resize };
        let measure = || async {
            let snap = probe::snapshot().await?;
            let s = &self.lock().servers[index];
            s.measure(&snap).context("cannot measure the server")
        };
        let done = match hook {
            _ if streaming => Err(anyhow::anyhow!("requests still in flight")),
            Some(hook) => {
                let target = (!full).then_some(target);
                let timeout = RESIZE_TIMEOUT;
                let backend = (&*cfg.backend, cfg.backend_key.as_ref());
                elastic::resize(backend, hook, target, limit, timeout, measure).await
            }
            None => Err(anyhow::anyhow!("not elastic")),
        };
        let mut inner = self.lock();
        let s = &mut inner.servers[index];
        (s.busy, s.resizing) = (false, None);
        s.resized_at = Some(Instant::now());
        match done {
            Err(_) if streaming && batch => {
                // Nothing was asked of it: it is still as it was.
                let marker = self.dir.join(shrunk_marker(&cfg.name));
                let _ = match before {
                    Some(mib) => std::fs::write(marker, mib.to_string()),
                    None => std::fs::remove_file(marker),
                };
                s.shrunk = before;
                s.fails += 1;
                s.hold_after = Some(Instant::now() + BACKOFF * (1 << s.fails.min(6)));
                s.handle.resume();
            }
            Ok(_) if full => {
                self.forget_shrink(s);
                s.handle.resume();
            }
            Ok(_) => s.handle.resume(),
            Err(e) => {
                s.detail = format!("resize failed: {e:#}");
                eprintln!("vramd: {}: {}", cfg.name, s.detail);
                // Busy or failing to come back: try later, and less often.
                let later = full || streaming;
                s.rigid |= !later;
                match waiter {
                    // Stop it instead: it stays drained.
                    Some((w, false)) => s.make_room(w),
                    // The same, once it has been idle for long enough.
                    Some(_) => s.handle.resume(),
                    None if later => {
                        s.fails += 1;
                        s.retry_at = Some(Instant::now() + BACKOFF * (1 << s.fails.min(6)));
                        s.handle.resume();
                    }
                    // Back at full size beside a job: stop it, as it would be anyway.
                    None => self.spawn_stop(index, s),
                }
            }
        }
        drop(inner);
        self.kick.notify_one();
    }

    /// A restarted server has lost its setting: shrink it again if a job or
    /// another server is still beside it, on any of its cards.
    pub(super) fn reapply(self: &Arc<Self>, inner: &mut Inner) {
        let active = inner.servers.iter().enumerate().filter(|(_, s)| s.active);
        let active: Vec<_> = active.map(|(i, s)| (i, s.cfg.gpus.clone())).collect();
        for (i, s) in inner.servers.iter_mut().enumerate() {
            let ready = s.elastic().is_some() && !s.rigid && !s.busy;
            let Some(target) = s.shrunk.filter(|_| ready) else {
                continue;
            };
            let over = s
                .measure(&inner.snapshot)
                .is_some_and(|m| elastic::over(m.server_mib, target));
            let jobs = inner.jobs.values().filter(|j| j.rec.state.holds());
            let others = active.iter().filter(|(other, _)| *other != i);
            let mut taken = (jobs.flat_map(|j| &j.rec.gpus)).chain(others.flat_map(|o| &o.1));
            if !over {
                continue;
            } else if taken.any(|g| s.cfg.gpus.contains(g)) {
                let limit = target + RESIZE_MARGIN_MIB;
                self.begin_resize(i, s, target, limit, None, false);
            } else {
                // Restarted at full size with nothing beside it.
                self.forget_shrink(s);
            }
        }
    }

    /// Whether each unit is up, by service. Servers that load at the same time
    /// share an answer no older than `age`: each costs a look at every unit.
    async fn units(&self, age: Duration) -> HashMap<String, bool> {
        let mut last = self.units.lock().await;
        if let Some((_, units)) = last.as_ref().filter(|(at, _)| at.elapsed() < age) {
            return units.clone();
        }
        let at = Instant::now();
        let units = self.runner.services(&self.config().services).await;
        *last = Some((at, units.clone()));
        units
    }

    /// Notice servers that died, and ones that are up without us: still loading
    /// when vramd started, or started by someone else.
    pub(super) async fn watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(WATCH).await;
            self.check_servers(false).await;
        }
    }

    /// `feed` is for the main loop, which alone feeds the watchdog.
    pub(super) async fn check_servers(self: &Arc<Self>, feed: bool) {
        let seen: Vec<(usize, Service, Svc)> = {
            let inner = self.lock();
            let quiet = inner.servers.iter().enumerate().filter(|(_, s)| !s.busy);
            quiet
                .map(|(i, s)| (i, s.cfg.clone(), s.handle.state()))
                .collect()
        };
        let mut units = None;
        for (i, cfg, was) in seen {
            if feed {
                notify("WATCHDOG=1");
            }
            let ok = healthy(&cfg).await;
            // Through the helper this opens a login session for a user's unit:
            // only when the answer matters.
            let doubt = !self.system || {
                let inner = self.lock();
                let s = &inner.servers[i];
                let settled = Instant::now() > inner.settling;
                ok != s.active || !(s.active || s.known && settled)
            };
            if doubt && units.is_none() {
                units = Some(self.units(Duration::ZERO).await);
            }
            let known = units.as_ref().filter(|_| doubt);
            let alive = known.and_then(|u| u.get(&cfg.name).copied());
            let mut inner = self.lock();
            let s = &mut inner.servers[i];
            if s.busy || s.handle.state() != was {
                continue;
            }
            if !s.active {
                // Down after our stop: whatever answers from now on was started anew.
                s.stopped_by_us &= ok;
                s.known |= alive == Some(false);
                // Not told at startup: it may be loading, so it keeps its cards.
                let up = alive.unwrap_or(feed && self.system);
                // Up at startup, or its unit was started by someone else.
                if ok && (alive == Some(true) || !s.stopped_by_us) {
                    s.active = true;
                    s.handle.set_state(Svc::Running);
                } else if up && s.retry_at.is_none_or(|t| t <= Instant::now()) {
                    // Nothing to launch, and it may still be shrunk.
                    self.spawn_start(i, s, false);
                }
                continue;
            }
            s.failed_checks = if ok { 0 } else { s.failed_checks + 1 };
            s.unsure |= !ok && s.shrunk.is_some();
            let dead =
                alive == Some(false) || (s.failed_checks >= UNHEALTHY && s.handle.in_flight() == 0);
            if dead && s.handle.state() == Svc::Running {
                s.failed_checks = 0;
                s.detail = "stopped answering".into();
                s.retry_at = Some(Instant::now() + WATCH);
                self.spawn_stop(i, s);
            }
        }
    }

    /// `launch` is false for a server that was, or may have been, started
    /// already: only wait, for as long as its unit is not known to be down.
    pub(super) async fn start_server(self: Arc<Self>, index: usize, launch: bool) {
        let cfg = self.lock().servers[index].cfg.clone();
        // A systemd unit can be asked after a restart; commands cannot.
        if matches!(cfg.control, Control::Command { .. }) {
            if let Err(e) = std::fs::write(self.dir.join(marker(&cfg.name)), "") {
                eprintln!("vramd: {}: cannot record the start: {e}", cfg.name);
            }
        }
        let started = async {
            let deadline = Instant::now() + Duration::from_secs(cfg.start_timeout_s);
            if launch {
                let start = self.runner.service(&cfg, true);
                tokio::time::timeout(deadline - Instant::now(), start)
                    .await
                    .context("start command timed out")??;
            }
            while !healthy(&cfg).await {
                if Instant::now() > deadline {
                    bail!("not healthy after {}s", cfg.start_timeout_s);
                }
                if !launch && self.units(WATCH).await.get(&cfg.name) == Some(&false) {
                    return Ok(false);
                }
                tokio::time::sleep(if launch { TICK } else { WATCH }).await;
            }
            Ok(true)
        }
        .await;
        let up = !matches!(started, Ok(false));
        let failed = match started {
            Ok(_) => None,
            Err(e) => {
                let why = format!("start failed: {e:#}");
                {
                    let mut inner = self.lock();
                    let s = &mut inner.servers[index];
                    s.detail = why.clone();
                    s.handle.set_state(Svc::Stopping);
                }
                let (_, stop) = self.stop_command(index, &cfg).await;
                Some(stop.map_or(why.clone(), |stop| format!("{why}; {stop}")))
            }
        };
        let mut inner = self.lock();
        let s = &mut inner.servers[index];
        s.busy = false;
        match failed {
            None if !up => {
                self.server_stopped(s);
                s.known = true;
            }
            None => {
                s.detail.clear();
                s.handle.set_state(Svc::Running);
            }
            Some(why) => {
                s.detail = why;
                s.retry_at = Some(Instant::now() + BACKOFF);
                s.known = false;
                self.server_stopped(s);
            }
        }
        drop(inner);
        self.kick.notify_one();
    }
}

/// Holds the size a server was shrunk to.
pub(super) fn shrunk_marker(service: &str) -> String {
    format!("server-{service}.shrunk")
}

/// Exists while a command-controlled server has been started by us.
pub(super) fn marker(service: &str) -> String {
    format!("server-{service}.up")
}

async fn healthy(cfg: &Service) -> bool {
    let check = async {
        let stream = tokio::net::TcpStream::connect(&cfg.backend).await?;
        let route = ("GET", &*cfg.backend, &*cfg.health_path);
        let sent = crate::client::send(stream, route, cfg.backend_key.as_ref(), Vec::new());
        anyhow::Ok(sent.await?.status().is_success())
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(2), check).await,
        Ok(Ok(true))
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    use super::*;

    /// A daemon in system mode, on a machine of its own.
    struct Machine {
        _dir: tempfile::TempDir,
        daemon: Arc<Daemon>,
        /// What the helper says of every unit; empty when it cannot tell.
        unit: Arc<Mutex<&'static str>>,
        /// Whether the server answers its health check, to those with the key.
        healthy: Arc<AtomicBool>,
        /// Times the helper was asked for states, and to start or stop.
        asked: Arc<AtomicUsize>,
        controlled: Arc<AtomicUsize>,
    }

    async fn machine(state: &'static str) -> Machine {
        machine_with(state, 1).await
    }

    /// `n` services with a card each, `llm0` on card 0.
    async fn machine_with(state: &'static str, n: usize) -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "llm-key\n").unwrap();
        let mut config = "[daemon]\ndashboard = ''\n".to_string();
        for i in 0..n {
            config += &format!(
                "[[service]]\nname = 'llm{i}'\ngpus = [{i}]\nvram = '20000M'\n\
                 listen = '127.0.0.1:{}'\nbackend = '{}'\nbackend_key_file = '{}'\n\
                 control = {{ systemd = 'unit{i}.service', user = 'root' }}\n",
                i + 1,
                backend.local_addr().unwrap(),
                key.display()
            );
        }
        let sock = dir.path().join("helper");
        let helper = tokio::net::UnixListener::bind(&sock).unwrap();
        let mut daemon =
            Daemon::new(Config::parse(&config).unwrap(), dir.path().into(), true).unwrap();
        Arc::get_mut(&mut daemon).unwrap().runner = Runner::Helper(sock);
        let m = Machine {
            _dir: dir,
            daemon,
            unit: Arc::new(Mutex::new(state)),
            healthy: Arc::default(),
            asked: Arc::default(),
            controlled: Arc::default(),
        };
        let (unit, asked, controlled) = (m.unit.clone(), m.asked.clone(), m.controlled.clone());
        tokio::spawn(async move {
            loop {
                let mut s = BufReader::new(helper.accept().await.unwrap().0);
                let mut line = String::new();
                s.read_line(&mut line).await.unwrap();
                let state = *unit.lock().unwrap();
                let reply = if !line.contains(r#""services""#) {
                    controlled.fetch_add(1, Ordering::SeqCst);
                    r#"{"ok":true}"#.into()
                } else {
                    asked.fetch_add(1, Ordering::SeqCst);
                    match state {
                        "" => r#"{"ok":true}"#.into(),
                        _ => {
                            let all: Vec<_> =
                                (0..n).map(|i| format!(r#""llm{i}":"{state}""#)).collect();
                            format!(r#"{{"ok":true,"services":{{{}}}}}"#, all.join(","))
                        }
                    }
                };
                s.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        });
        let healthy = m.healthy.clone();
        tokio::spawn(async move {
            loop {
                let mut s = backend.accept().await.unwrap().0;
                let mut buf = [0; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let status = match request.contains("authorization: Bearer llm-key\r\n") {
                    false => "401 Unauthorized",
                    true if healthy.load(Ordering::SeqCst) => "200 OK",
                    true => "503 Service Unavailable",
                };
                let reply = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
                let _ = s.write_all(reply.as_bytes()).await;
            }
        });
        m
    }

    impl Machine {
        fn state(&self) -> (bool, Svc) {
            let s = &self.daemon.lock().servers[0];
            (s.active, s.handle.state())
        }

        fn set(&self, unit: &'static str) {
            *self.unit.lock().unwrap() = unit;
        }

        async fn until(&self, state: (bool, Svc)) {
            for _ in 0..100 {
                if self.state() == state {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("still {:?}, not {state:?}", self.state());
        }

        fn count(&self, what: &AtomicUsize) -> usize {
            what.load(Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn a_unit_still_loading_at_startup_keeps_its_cards_and_is_not_started() {
        // `` is a query that failed, which does not mean that it is down.
        for state in ["activating", "active", "deactivating", ""] {
            let m = machine(state).await;
            m.daemon.check_servers(true).await;
            assert_eq!(m.state(), (true, Svc::Starting), "{state:?}");
            assert_eq!(m.daemon.holders(&m.daemon.lock(), &HashMap::new()).len(), 1);
            m.healthy.store(true, Ordering::SeqCst);
            m.until((true, Svc::Running)).await;
            assert_eq!(m.count(&m.controlled), 0, "{state:?}");
        }
    }

    /// Card 0 of the machine, read, and an admin to drain it.
    fn drainable(m: &Machine) -> Caller {
        m.daemon.lock().snapshot = serde_json::from_str(
            r#"{"gpus":[{"index":0,"uuid":"a","total_mib":24000,"free_mib":4000}],
                "ram_total_mib":1,"ram_available_mib":1,"cpus":1}"#,
        )
        .unwrap();
        m.daemon.caller(0, 0, None, &[], None)
    }

    #[tokio::test]
    async fn a_server_loading_as_its_card_is_drained_leaves_once_it_is_up() {
        let m = machine("activating").await;
        m.daemon.check_servers(true).await;
        let root = drainable(&m);
        let drain = |why: Option<&str>, preempt| {
            let why = why.map(str::to_string);
            m.daemon.set_drain(&root, "0", why, preempt).unwrap();
            m.daemon.drain(&mut m.daemon.lock());
        };
        drain(Some("fan"), true);
        assert_eq!(m.state(), (true, Svc::Starting));
        m.healthy.store(true, Ordering::SeqCst);
        m.until((true, Svc::Running)).await;
        // It has a request to finish.
        let handle = m.daemon.lock().servers[0].handle.clone();
        let stream = handle.enter(Duration::from_secs(1)).await.unwrap();
        m.daemon.drain(&mut m.daemon.lock());
        assert_eq!(m.state(), (true, Svc::Draining));
        // Taken back in time, it goes on, even if the card cannot be read now.
        m.daemon.lock().snapshot.gpus.clear();
        assert!(m.daemon.set_drain(&root, "a", None, true).is_err());
        m.daemon.set_drain(&root, "a", None, false).unwrap();
        m.daemon.drain(&mut m.daemon.lock());
        assert_eq!(m.state(), (true, Svc::Running));
        drainable(&m);
        // Without `preempt` it is left alone.
        drain(Some("fan"), false);
        assert_eq!(m.state(), (true, Svc::Running));
        drain(Some(""), true);
        assert_eq!(m.state(), (true, Svc::Draining));
        assert_eq!(m.daemon.drains(&root).unwrap()[0].reason, "fan");
        assert_eq!(m.count(&m.controlled), 0);
        drop(stream);
        m.daemon.drain(&mut m.daemon.lock());
        m.healthy.store(false, Ordering::SeqCst);
        m.until((false, Svc::Stopped)).await;
        assert_eq!(m.count(&m.controlled), 1);
    }

    #[tokio::test]
    async fn a_shrunk_server_that_fails_a_check_counts_at_full_size_until_measured_again() {
        let m = machine("active").await;
        m.healthy.store(true, Ordering::SeqCst);
        m.daemon.check_servers(true).await;
        m.until((true, Svc::Running)).await;
        let snap: Snapshot = serde_json::from_str(
            r#"{"gpus":[{"index":0,"uuid":"a","total_mib":24000,"free_mib":18000}],
                "processes":[{"pid":1,"uuid":"a","used_mib":6000,"cgroup":"/user.slice/user-0.slice/unit0.service"}],
                "ram_total_mib":1,"ram_available_mib":1,"cpus":1}"#,
        )
        .unwrap();
        // As seen by a probe that starts now.
        let size = || {
            let s = &mut m.daemon.lock().servers[0];
            s.before_probe();
            s.look(&snap);
            s.size(&snap)
        };
        m.daemon.lock().servers[0].shrunk = Some(6000);
        assert_eq!(size(), 6000);
        // systemd may be starting it again, still small on the card.
        m.healthy.store(false, Ordering::SeqCst);
        m.daemon.check_servers(false).await;
        assert_eq!(size(), 20_000);
        assert_eq!(size(), 20_000);
        m.healthy.store(true, Ordering::SeqCst);
        m.daemon.check_servers(false).await;
        assert_eq!(size(), 6000);
    }

    #[tokio::test]
    async fn a_unit_known_to_be_down_frees_its_cards() {
        for state in ["inactive", "failed"] {
            let m = machine(state).await;
            m.daemon.check_servers(true).await;
            assert_eq!(m.state(), (false, Svc::Stopped), "{state}");
            // Nothing to learn from asking again, once the machine has settled.
            m.daemon.lock().settling = Instant::now();
            m.daemon.check_servers(false).await;
            assert_eq!(m.count(&m.asked), 1);
            // One that ends while we wait for it does not hold them either.
            let m = machine("").await;
            m.daemon.check_servers(true).await;
            m.set(state);
            m.until((false, Svc::Stopped)).await;
            assert_eq!(m.count(&m.controlled), 0);
        }
    }

    #[tokio::test]
    async fn a_unit_that_starts_after_us_during_boot_is_seen_while_it_loads() {
        let m = machine("inactive").await;
        m.daemon.check_servers(true).await;
        // Not a state that systemd knows: no reason to think that it is up.
        m.set("quantum");
        m.daemon.check_servers(false).await;
        assert_eq!(m.state(), (false, Svc::Stopped));
        m.set("activating");
        m.daemon.check_servers(false).await;
        assert_eq!(m.state(), (true, Svc::Starting));
        assert_eq!(m.count(&m.controlled), 0);
    }

    #[tokio::test]
    async fn servers_that_load_together_share_one_question() {
        let m = machine_with("activating", 4).await;
        m.daemon.check_servers(true).await;
        tokio::time::sleep(WATCH * 2 + WATCH / 2).await;
        assert!(m.daemon.lock().servers.iter().all(|s| s.busy));
        // One at the start and one every `WATCH`, not four.
        let asked = m.count(&m.asked);
        assert!((2..=3).contains(&asked), "{asked}");
        m.set("failed");
        m.until((false, Svc::Stopped)).await;
    }

    /// Two servers in user mode, `big` elastic on cards 0 and 1 and `small` on
    /// card 1. `big` was shrunk and has come back at full size on card 1 only.
    fn regrown() -> (tempfile::TempDir, Arc<Daemon>) {
        let dir = tempfile::tempdir().unwrap();
        let config = "[daemon]\ndashboard = ''\n\
             [[service]]\nname = 'big'\ngpus = [0, 1]\nvram = '20000M'\nmin_vram = '6000M'\n\
             listen = '127.0.0.1:1'\nbackend = '127.0.0.1:9'\ncontrol = { systemd = 'big.service' }\n\
             resize = { command = ['true', '{target_mib}'] }\nrestore = { command = ['true'] }\n\
             [[service]]\nname = 'small'\ngpus = [1]\nvram = '4000M'\n\
             listen = '127.0.0.1:2'\nbackend = '127.0.0.1:9'\ncontrol = { systemd = 'small.service' }\n";
        let config = Config::parse(config).unwrap();
        std::fs::write(dir.path().join(shrunk_marker("big")), "10000").unwrap();
        let daemon = Daemon::new(config, dir.path().into(), false).unwrap();
        {
            let mut inner = daemon.lock();
            inner.snapshot = serde_json::from_str(
                r#"{"gpus":[{"index":0,"uuid":"a","total_mib":24000,"free_mib":14000},
                            {"index":1,"uuid":"b","total_mib":24000,"free_mib":4000}],
                    "processes":[{"uuid":"a","pid":1,"used_mib":10000,"cgroup":"/x/big.service"},
                                 {"uuid":"b","pid":1,"used_mib":20000,"cgroup":"/x/big.service"}],
                    "ram_total_mib":1,"ram_available_mib":1,"cpus":1}"#,
            )
            .unwrap();
            let big = &mut inner.servers[0];
            (big.active, big.settled, big.unsure) = (true, true, false);
            big.handle.set_state(Svc::Running);
        }
        (dir, daemon)
    }

    #[tokio::test]
    async fn a_server_back_at_full_size_on_one_card_shrinks_again_beside_another() {
        let (_dir, daemon) = regrown();
        {
            let mut inner = daemon.lock();
            // Charged on both cards what it uses on the fuller one.
            assert_eq!(inner.servers[0].size(&inner.snapshot), 20_000);
            inner.servers[1].active = true;
            daemon.reapply(&mut inner);
            assert_eq!(inner.servers[0].resizing, Some(10_000));
        }
        // Not before a probe has seen it as it is now.
        let (_dir, daemon) = regrown();
        {
            let mut inner = daemon.lock();
            inner.servers[1].active = true;
            (inner.servers[0].unsure, inner.servers[0].settled) = (true, false);
            daemon.reapply(&mut inner);
            assert_eq!(inner.servers[0].resizing, None);
        }
        // Up, but not found so far, then found.
        let (_dir, daemon) = regrown();
        {
            let mut inner = daemon.lock();
            let mut snap = std::mem::take(&mut inner.snapshot);
            snap.processes[1].used_mib = 10_000;
            let big = &mut inner.servers[0];
            big.unsure = true;
            big.look(&Snapshot::default());
            assert_eq!(big.size(&snap), 20_000);
            big.look(&snap);
            assert_eq!(big.size(&snap), 10_000);
        }
        // Alone, it may keep its full size.
        let (_dir, daemon) = regrown();
        let mut inner = daemon.lock();
        daemon.reapply(&mut inner);
        let big = &inner.servers[0];
        assert_eq!((big.resizing, big.shrunk), (None, None));
    }

    #[tokio::test]
    async fn a_dead_unit_is_noticed_with_streams_open() {
        let m = machine("active").await;
        m.healthy.store(true, Ordering::SeqCst);
        m.daemon.check_servers(true).await;
        assert_eq!(m.state(), (true, Svc::Running));
        let handle = m.daemon.lock().servers[0].handle.clone();
        let _stream = handle.enter(Duration::from_secs(1)).await.unwrap();
        // Healthy: not worth a question.
        let before = m.count(&m.asked);
        m.daemon.check_servers(false).await;
        assert_eq!(m.count(&m.asked), before);
        m.healthy.store(false, Ordering::SeqCst);
        // Busy decoding, or not known: it stays.
        for state in ["active", ""] {
            m.set(state);
            for _ in 0..=UNHEALTHY {
                m.daemon.check_servers(false).await;
            }
            assert_eq!(m.state(), (true, Svc::Running), "{state:?}");
        }
        m.set("failed");
        m.daemon.check_servers(false).await;
        m.until((false, Svc::Stopped)).await;
    }
}
