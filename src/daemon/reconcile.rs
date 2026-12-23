//! Making the queue agree with the machine: at start, and every tick.

use super::*;

/// The database, after checking that nothing from vramd 1.x would be lost.
pub(super) fn open_store(dir: &Path) -> Result<Store> {
    #[derive(Deserialize)]
    struct Old {
        id: u64,
        state: State,
    }
    let old: Vec<Old> = match std::fs::read(dir.join("jobs.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("jobs.json is damaged")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).context("read jobs.json"),
    };
    let unfinished: Vec<u64> = old
        .iter()
        .filter(|j| !j.state.ended())
        .map(|j| j.id)
        .collect();
    if !unfinished.is_empty() {
        bail!(
            "{} holds unfinished jobs from vramd 1.x ({unfinished:?}), which are not imported. \
             Run the old version until they have ended or cancel them, or move the file away to \
             drop them; then start again",
            dir.join("jobs.json").display()
        );
    }
    let mut store = Store::open(&dir.join("vramd.db"))?;
    // Ids are never reused: unit names and logs are built from them.
    let last = std::fs::read_to_string(dir.join("last_id"))
        .ok()
        .and_then(|t| t.trim().parse().ok());
    if let Some(last) = old.iter().map(|j| j.id).chain(last).max() {
        store.floor_id(last)?;
    }
    for name in ["jobs.json", "last_id"] {
        match std::fs::rename(dir.join(name), dir.join(format!("{name}.v1"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("set {name} aside"))
            }
            _ => {}
        }
    }
    Ok(store)
}

/// The unfinished jobs as they are now. `rebooted` says that the machine, and
/// so every process, is new since they were recorded.
pub(super) fn restore(
    store: &Store,
    log: impl Fn(u64, u32) -> PathBuf,
    rebooted: bool,
) -> Result<BTreeMap<u64, Job>> {
    let jobs = store.live()?.into_iter().map(|rec| {
        let id = rec.id;
        let mut job = Job::new(rec, None);
        let rec = &mut job.rec;
        let submit = rec.ask.kind == Kind::Submit;
        // Recorded as started, but its output was never opened: it never ran.
        // (System mode also tells by the unit, in `reap`: a requeued job has a log.)
        let unstarted = submit && rec.state == State::Running && !log(id, rec.uid).exists();
        let interrupted = rebooted && rec.state.holds() && !rec.cancelled;
        if rebooted && !submit {
            rec.state = State::Failed;
            rec.detail = "lost in a reboot".into();
        } else if unstarted || (interrupted && rec.ask.requeue) {
            rec.state = State::Queued;
            rec.gpus.clear();
            rec.detail = match unstarted {
                true => "queued again: it had not started".into(),
                false => "queued again after a reboot".into(),
            };
            job.spawned = false;
            job.stop_since = None;
        }
        (id, job)
    });
    Ok(jobs.collect())
}

impl Daemon {
    /// Whether a submitted job is still running. When systemd cannot be asked,
    /// only a recorded end counts as one.
    pub(super) fn alive(&self, job: &Job, usage: Option<&HashMap<String, Usage>>) -> bool {
        let seen = usage.and_then(|u| u.get(&job.unit())).map(|u| u.alive);
        seen.unwrap_or_else(|| !self.exit_path(job.rec.id).exists())
    }

    fn stop_unit(&self, job: &Job, force: bool) {
        let (runner, unit) = (self.runner.clone(), job.unit());
        tokio::spawn(async move { runner.stop(&unit, force).await });
    }

    /// Notice ended jobs and kill those that outstayed their grace.
    pub(super) fn reap(&self, inner: &mut Inner, usage: &HashMap<String, Usage>, rebooting: bool) {
        let grace = Duration::from_secs(self.config.daemon.grace_s);
        for job in inner.jobs.values_mut() {
            let attached = job.rec.ask.kind != Kind::Submit;
            // Not listening: it has gone, or has yet to find us after a restart.
            let away = attached
                && job.events.is_none()
                && job.exit.is_none()
                && job.rec.client.is_some_and(Peer::alive);
            if attached && job.rec.state == State::Queued && job.events.is_none() && !away {
                job.rec.state = State::Failed;
                job.rec.detail = "client went away before it started".into();
            }
            if !job.rec.state.holds() {
                continue;
            }
            let ran = job.run_since.map_or(0, |s| s.elapsed().as_secs());
            let started = job.rec.state == State::Running && (job.spawned || attached);
            if started && job.rec.time_limit_s.is_some_and(|t| ran > t) {
                job.rec.state = State::Stopping;
                job.rec.detail = TIMEOUT.into();
                job.stop_since = Some(Instant::now());
                job.send(Event::Revoke {
                    grace_s: grace.as_secs(),
                });
                if !attached {
                    self.stop_unit(job, false);
                }
                continue;
            }
            let overdue = job.stop_since.is_some_and(|t| t.elapsed() > grace);
            if attached {
                let seen = usage.get(&job.unit()).map(|u| u.alive);
                let alive = away || seen.unwrap_or(job.exit.is_none());
                let late = job
                    .stop_since
                    .is_some_and(|t| t.elapsed() > grace + CLIENT_SLACK);
                if job.rec.state == State::Running {
                    if job.events.is_some() || away {
                        continue;
                    }
                    // A bare hold's scope, unlike a lease, may outlive its connection.
                    if alive && (self.system || !job.rec.ask.cmd.is_empty()) {
                        // Its client died while we were away.
                        job.rec.state = State::Stopping;
                        job.stop_since = Some(Instant::now());
                        self.stop_unit(job, false);
                    } else {
                        job.settle();
                    }
                } else if late && seen == Some(true) {
                    // The client did not do it (suspended, perhaps).
                    self.stop_unit(job, true);
                } else if !alive && (job.events.is_none() || late) {
                    job.events = None;
                    job.settle();
                }
                continue;
            }
            if !job.spawned {
                continue;
            }
            let seen = usage.get(&job.unit());
            if self.alive(job, Some(usage)) {
                let max = self.config.daemon.max_log;
                let size = self.log_bytes(job, seen);
                if overdue {
                    self.stop_unit(job, true);
                } else if max > 0 && job.rec.state == State::Running && size > max << 20 {
                    job.rec.state = State::Stopping;
                    job.rec.detail = LOG_OVER.into();
                    job.stop_since = Some(Instant::now());
                    // At once: a job that ignores SIGTERM would fill the disk meanwhile.
                    self.stop_unit(job, true);
                }
                continue;
            }
            if rebooting && job.rec.ask.requeue && !job.rec.cancelled {
                // Still `running` on disk, so queued again after the reboot.
                continue;
            }
            // The helper reports the end of a unit; otherwise the wrapper did.
            job.exit = seen.and_then(|u| u.exit).or_else(|| {
                let text = std::fs::read_to_string(self.exit_path(job.rec.id)).ok()?;
                text.trim().parse().ok()
            });
            job.spawned = false;
            job.stop_since = None;
            // The helper knows no unit of it, and an old log proves nothing: a
            // requeued job may have been recorded as started just before a crash.
            let unknown = self.system && seen.is_some_and(|u| u.exit.is_none());
            let requeue = job.rec.ask.requeue && !job.rec.cancelled;
            if requeue && (job.preempted() || unknown) {
                job.rec.state = State::Queued;
                job.rec.gpus.clear();
                job.rec.detail = match unknown && !job.preempted() {
                    true => "queued again: it had not started".into(),
                    false => "preempted, queued again".into(),
                };
            } else {
                job.settle();
                if seen.is_some_and(|u| u.out_of_memory) && !job.rec.cancelled {
                    job.rec.state = State::Failed;
                    let limit = job.rec.limits.ram_mib;
                    job.rec.detail = format!("out of memory (RAM limit {limit} MiB)");
                }
            }
        }
    }
}
