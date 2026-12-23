//! The configured LLM servers: starting, draining, stopping and watching them.

use super::*;

pub(super) struct Server {
    pub cfg: Service,
    pub handle: Arc<Handle>,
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
}

impl Server {
    pub fn unit(&self) -> Option<&str> {
        match &self.cfg.control {
            Control::Systemd(u) => Some(u),
            Control::Command { .. } => None,
        }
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
            s.busy = true;
            s.handle.set_state(Svc::Stopping);
            tokio::spawn(self.clone().stop_server(i));
        }
    }

    /// Run the stop command, each try bounded, until it works or the server
    /// turns out to answer still. Returns that last, and what went wrong.
    async fn stop_command(&self, index: usize, cfg: &Service) -> (bool, Option<String>) {
        let limit = Duration::from_secs(cfg.start_timeout_s);
        let mut error = String::new();
        for attempt in 1..=STOP_TRIES {
            let stop = self.runner.service(&cfg.control, false);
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

    fn server_stopped(&self, s: &mut Server) {
        let _ = std::fs::remove_file(self.dir.join(marker(&s.cfg.name)));
        s.active = false;
        s.stopped_by_us = true;
        s.handle.set_state(Svc::Stopped);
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

    /// Notice servers that died, and ones that are up without us: still loading
    /// when vramd started, or started by someone else.
    pub(super) async fn watch(self: Arc<Self>) {
        loop {
            tokio::time::sleep(WATCH).await;
            self.check_servers().await;
        }
    }

    pub(super) async fn check_servers(self: &Arc<Self>) {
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
                    tokio::spawn(self.clone().start_server(i, true));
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

    /// `launch` is false for a server started before we restarted: only wait.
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
                let start = self.runner.service(&cfg.control, true);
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
