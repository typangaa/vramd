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
    /// The size it was last told to have; also on disk.
    pub shrunk: Option<u64>,
    /// The size a resize under way is heading for; `vram` restores.
    pub resizing: Option<u64>,
    /// When the last resize ended: an older snapshot no longer holds.
    pub resized_at: Option<Instant>,
    /// A shrink failed: stop it instead until it has been restarted.
    pub rigid: bool,
    /// Resizes that failed or found it busy, in a row.
    pub fails: u32,
}

impl Server {
    pub fn unit(&self) -> Option<&str> {
        match &self.cfg.control {
            Control::Systemd { systemd, .. } => Some(systemd),
            Control::Command { .. } => None,
        }
    }

    pub fn measure(&self, snap: &Snapshot) -> Option<Measured> {
        elastic::measure(snap, self.unit()?, *self.cfg.gpus.first()?)
    }

    /// Drain it for job `waiter`; `drain` stops it once its requests are done.
    pub fn make_room(&mut self, waiter: u64) {
        (self.drain_since, self.yielded_to) = (Some(Instant::now()), Some(waiter));
        self.handle.set_state(Svc::Draining);
    }

    /// What it is charged on its card: the measured size once shrunk.
    pub fn size(&self, snap: &Snapshot) -> u64 {
        let full = self.cfg.vram;
        match self.shrunk {
            Some(target) if self.resizing != Some(full) => self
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
    /// Stop draining servers once their requests have finished.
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
            if healthy(&cfg.backend, &cfg.health_path).await {
                return (true, Some(error));
            }
            tokio::time::sleep(TICK).await;
        }
        (false, Some(error))
    }

    pub(super) fn spawn_start(self: &Arc<Self>, index: usize, s: &mut Server, launch: bool) {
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
        s.stopped_by_us = true;
        s.handle.set_state(Svc::Stopped);
    }

    /// Its size is no longer known to be small, nor its resizing in doubt.
    fn forget_shrink(&self, s: &mut Server) {
        let _ = std::fs::remove_file(self.dir.join(shrunk_marker(&s.cfg.name)));
        (s.shrunk, s.rigid, s.fails) = (None, false, 0);
    }

    async fn stop_server(self: Arc<Self>, index: usize) {
        let cfg = self.lock().servers[index].cfg.clone();
        // A failed stop of a server that is gone anyway is a stop.
        let (still_up, error) = self.stop_command(index, &cfg).await;
        let mut inner = self.lock();
        let s = &mut inner.servers[index];
        s.busy = false;
        s.drain_since = None;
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
    ) {
        // Growing back is not worth holding up a request.
        let streaming = waiter.is_none() && s.handle.in_flight() > 0;
        if s.busy || s.handle.state() != Svc::Running || streaming {
            return;
        }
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
        tokio::spawn(self.clone().resize_server(index, target, limit, waiter));
    }

    async fn resize_server(
        self: Arc<Self>,
        index: usize,
        target: u64,
        limit: u64,
        waiter: Option<u64>,
    ) {
        let (cfg, handle) = {
            let s = &self.lock().servers[index];
            (s.cfg.clone(), s.handle.clone())
        };
        // Strata refuses while it decodes. Held requests get a 503 after
        // `max_hold_s`: leave the resize its time within that.
        let wait = cfg.drain_timeout_s.min(cfg.max_hold_s);
        let wait = wait.saturating_sub(RESIZE_TIMEOUT.as_secs() + 5);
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
                elastic::resize(&cfg.backend, hook, target, limit, timeout, measure).await
            }
            None => Err(anyhow::anyhow!("not elastic")),
        };
        let mut inner = self.lock();
        let s = &mut inner.servers[index];
        (s.busy, s.resizing) = (false, None);
        s.resized_at = Some(Instant::now());
        match done {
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
                    Some(w) => {
                        s.make_room(w);
                    }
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

    /// A restarted server has lost its setting: shrink it again if a job is
    /// still beside it.
    pub(super) fn reapply(self: &Arc<Self>, inner: &mut Inner) {
        for (i, s) in inner.servers.iter_mut().enumerate() {
            let ready = s.elastic().is_some() && !s.rigid && !s.busy;
            let Some(target) = s.shrunk.filter(|_| ready) else {
                continue;
            };
            let over = s
                .measure(&inner.snapshot)
                .is_some_and(|m| elastic::over(m.server_mib, target));
            let mut jobs = inner.jobs.values().filter(|j| j.rec.state.holds());
            if !over {
                continue;
            } else if jobs.any(|j| j.rec.gpus.iter().any(|g| s.cfg.gpus.contains(g))) {
                let limit = target + RESIZE_MARGIN_MIB;
                self.begin_resize(i, s, target, limit, None);
            } else {
                // Restarted at full size with nothing beside it.
                self.forget_shrink(s);
            }
        }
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
        let seen: Vec<(usize, Service, Option<String>)> = {
            let inner = self.lock();
            let quiet = inner.servers.iter().enumerate().filter(|(_, s)| !s.busy);
            quiet
                .map(|(i, s)| (i, s.cfg.clone(), s.unit().map(str::to_string)))
                .collect()
        };
        for (i, cfg, unit) in seen {
            if feed {
                notify("WATCHDOG=1");
            }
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
                // Down after our stop: whatever answers from now on was started anew.
                s.stopped_by_us &= ok;
                // Up at startup, or its unit was started by someone else.
                if ok && (alive == Some(true) || !s.stopped_by_us) {
                    s.active = true;
                    s.handle.set_state(Svc::Running);
                } else if alive == Some(true) && s.retry_at.is_none_or(|t| t <= Instant::now()) {
                    // Already up: nothing to launch, and it may still be shrunk.
                    self.spawn_start(i, s, false);
                }
                continue;
            }
            s.failed_checks = if ok { 0 } else { s.failed_checks + 1 };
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

    /// `launch` is false for a server that was started already: only wait.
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
            while !healthy(&cfg.backend, &cfg.health_path).await {
                if Instant::now() > deadline {
                    bail!("not healthy after {}s", cfg.start_timeout_s);
                }
                tokio::time::sleep(TICK).await;
            }
            Ok(())
        }
        .await;
        let failed = match started {
            Ok(()) => None,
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
            None => {
                s.detail.clear();
                if launch {
                    // Started afresh, whatever it was told before.
                    self.forget_shrink(s);
                }
                s.handle.set_state(Svc::Running);
            }
            Some(why) => {
                s.detail = why;
                s.retry_at = Some(Instant::now() + BACKOFF);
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
