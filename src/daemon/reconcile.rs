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

const NOT_STARTED: &str = "queued again: it had not started";
/// How long a start that was on its way when we died may take to show.
const LATE_START: Duration = Duration::from_secs(5);

/// A submitted job never ran if it has no output, or (a requeued one has a log)
/// the marker of `grant` is still there.
fn never_ran(log: &Path) -> bool {
    !log.exists() || log.with_extension("new").exists()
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
        let rec = &job.rec;
        let submit = rec.ask.kind == Kind::Submit;
        let unstarted = submit && rec.state == State::Running && never_ran(&log(id, rec.uid));
        let interrupted = rebooted && rec.state.holds() && !rec.cancelled && !job.at_fault();
        if rebooted && !submit {
            job.fail("lost in a reboot");
        } else if unstarted && !rebooted {
            // Its unit may be starting right now: `reap` looks.
            job.unsure = Some(Instant::now());
        } else if unstarted || (interrupted && rec.ask.requeue) {
            job.requeue(match unstarted {
                true => NOT_STARTED,
                false => "queued again after a reboot",
            });
            job.spawned = false;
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

    pub(super) fn stop_unit(&self, job: &Job, force: bool) {
        let (runner, unit) = (self.runner.clone(), job.unit());
        // A helper that restarts is soon back, and a lost SIGTERM would cost the
        // job its grace time. After that, `reap` sends SIGKILL.
        let tries = if force {
            20
        } else {
            self.grace_s(&job.rec).max(5) * 4
        };
        tokio::spawn(async move {
            for _ in 0..tries {
                match runner.stop(&unit, force).await {
                    Err(e) if unreachable(&e) => tokio::time::sleep(TICK / 2).await,
                    // A `run` whose command has ended leaves nothing to stop.
                    Err(e) if format!("{e:#}").contains(" not loaded") => return,
                    // SIGKILL is sent again and again; say it once.
                    Err(e) if !force => return eprintln!("vramd: cannot stop {unit}: {e:#}"),
                    _ => return,
                }
            }
            eprintln!("vramd: cannot stop {unit}: the helper does not answer");
        });
    }

    /// Between SIGTERM and SIGKILL for this job.
    pub(super) fn grace_s(&self, rec: &store::Job) -> u64 {
        rec.ask
            .grace_s
            .unwrap_or_else(|| self.config().daemon.grace_s)
    }

    /// Tell a running job to leave, however it is run.
    pub(super) fn revoke(&self, job: &mut Job, why: &str) {
        job.stop(why);
        job.send(Event::Revoke {
            grace_s: self.grace_s(&job.rec),
        });
        if job.rec.ask.kind == Kind::Submit {
            self.stop_unit(job, false);
        }
    }

    /// Stop the command of a client that is gone.
    pub(super) fn abandon(&self, job: &mut Job) {
        job.rec.state = State::Stopping;
        job.rec.detail.clear();
        job.stop_since = Some(Instant::now());
        self.stop_unit(job, false);
    }

    /// Notice ended jobs and kill those that outstayed their grace.
    pub(super) fn reap(&self, inner: &mut Inner, usage: &HashMap<String, Usage>, rebooting: bool) {
        for job in inner.jobs.values_mut() {
            let grace = Duration::from_secs(self.grace_s(&job.rec));
            let attached = job.rec.ask.kind != Kind::Submit;
            // Not listening: it has gone, or has yet to find us after a restart.
            let away = attached
                && job.events.is_none()
                && job.exit.is_none()
                && job.rec.client.is_some_and(Peer::alive);
            if attached && job.rec.state == State::Queued && job.events.is_none() && !away {
                job.fail("client went away before it started");
            }
            if !job.rec.state.holds() {
                continue;
            }
            let ran = job.run_since.map_or(0, |s| s.elapsed().as_secs());
            // One that has ended (perhaps while we were away) did not outstay it.
            // A listening client is proof too: a bare hold has no unit in user mode.
            let live = job.exit.is_none()
                && (job.events.is_some()
                    || (attached || job.spawned) && self.alive(job, Some(usage)));
            if live
                && job.rec.state == State::Running
                && job.rec.time_limit_s.is_some_and(|t| ran > t)
            {
                self.revoke(job, TIMEOUT);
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
                        self.abandon(job);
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
                let max = self.config().daemon.max_log;
                let size = self.log_bytes(job, seen);
                if overdue {
                    self.stop_unit(job, true);
                } else if max > 0 && job.rec.state == State::Running && size > max << 20 {
                    job.stop(LOG_OVER);
                    // At once: a job that ignores SIGTERM would fill the disk meanwhile.
                    self.stop_unit(job, true);
                }
                continue;
            }
            if rebooting && job.rec.ask.requeue && !job.rec.cancelled {
                // Still `running` on disk, so queued again after the reboot.
                continue;
            }
            let log = self.log_path(job.rec.id, job.rec.uid);
            let unsure = job.unsure.filter(|_| job.rec.state == State::Running);
            if let Some(since) = unsure.filter(|_| never_ran(&log)) {
                // Without systemd what we had not let go died with us.
                let direct = matches!(self.runner, Runner::Direct(_));
                if direct || since.elapsed() > LATE_START {
                    job.requeue(NOT_STARTED);
                    (job.spawned, job.unsure) = (false, None);
                }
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
            let requeue = job.rec.ask.requeue && !job.rec.cancelled && !job.at_fault();
            if requeue && (job.preempted() || unknown) {
                job.requeue(match unknown && !job.preempted() {
                    true => NOT_STARTED,
                    false => "preempted, queued again",
                });
            } else {
                job.settle();
                if seen.is_some_and(|u| u.out_of_memory) && !job.rec.cancelled {
                    let limit = job.rec.limits.ram_mib;
                    job.fail(format!("out of memory (RAM limit {limit} MiB)"));
                }
            }
        }
    }
}
