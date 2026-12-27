//! The queue in memory and its persistence: every unfinished job, the requests
//! that change one, and writing those changes to the store.

use super::*;
use crate::helper::UnitKind;
use crate::job_exec::Spec;

pub(super) struct Job {
    pub rec: store::Job,
    /// The state and `cancelled` as the database has them.
    pub saved: (State, bool),
    pub events: Option<mpsc::UnboundedSender<Event>>,
    pub stop_since: Option<Instant>,
    pub run_since: Option<Instant>,
    /// The unit has been started (submit only).
    pub spawned: bool,
    /// What the command returned, when known.
    pub exit: Option<i32>,
    pub impossible_since: Option<Instant>,
    /// `drain --preempt` wants it off its card: done by the next `schedule`,
    /// which knows whether it has ended.
    pub evict: bool,
    /// Recorded as started before we were, but perhaps it never was.
    pub unsure: Option<Instant>,
}

/// The detail of a job told to leave for someone else.
pub(super) const PREEMPTED: &str = "preempted";
/// The detail of a job stopped for its output.
pub(super) const LOG_OVER: &str = "log larger than max_log";
/// The detail of a job stopped for outstaying its time limit.
pub(super) const TIMEOUT: &str = "time limit";
/// Also the answer about another user's job.
pub(super) const NO_SUCH_JOB: &str = "no such job";

/// Submits one user may make at once, and how many come back each second.
const BURST: f64 = 200.0;
const PER_SECOND: f64 = 5.0;
/// Most gate keys one user may have.
pub(super) const KEYS: usize = 100;
/// Most bytes of specs one user may have unfinished, each array task counted.
const SPEC_BYTES: usize = 64 << 20;

fn spec_bytes(ask: &Ask) -> usize {
    let env = ask.env.iter().map(|(k, v)| k.len() + v.len());
    ask.cwd.len() + ask.cmd.iter().map(String::len).chain(env).sum::<usize>()
}

fn may_ask(who: &Caller, priority: i32, time_s: Option<u64>) -> Result<()> {
    if priority > 0 && !who.admin {
        bail!("a priority above 0 needs an admin");
    }
    if time_s.is_some_and(|t| t > config::MAX_SECS) {
        bail!("absurdly long time limit");
    }
    Ok(())
}

/// `limited`: it gets a control group with limits, so it must say what they are.
fn check_request(limited: bool, request: &Request) -> Result<()> {
    request.check()?;
    if limited && (request.ram_mib == 0 || request.cpus == 0) {
        bail!("--ram and --cpus must be above 0");
    }
    Ok(())
}

/// The `Instant` of a monotonic second noted before; now when there is none.
fn since(at: Option<u64>) -> Instant {
    let ago = Duration::from_secs(at.map_or(0, |at| mono().saturating_sub(at)));
    Instant::now().checked_sub(ago).unwrap_or_else(Instant::now)
}

impl Job {
    pub fn new(rec: store::Job, events: Option<mpsc::UnboundedSender<Event>>) -> Self {
        // Grace and time limits run on over a restart.
        let stop_since = (rec.state == State::Stopping).then(|| since(rec.stopping));
        let run_since = (rec.state == State::Running).then(|| since(rec.started_mono));
        Job {
            events,
            stop_since,
            run_since,
            spawned: rec.state.holds(),
            saved: (rec.state, rec.cancelled),
            exit: None,
            impossible_since: None,
            evict: false,
            unsure: None,
            rec,
        }
    }

    /// Gives way to more important work.
    pub fn yields(&self) -> bool {
        self.rec.ask.preemptible && self.rec.ask.class != Class::Interactive
    }

    pub fn preempted(&self) -> bool {
        self.rec.detail == PREEMPTED
    }

    /// Being stopped for something it did, so never to be run again.
    pub fn at_fault(&self) -> bool {
        [LOG_OVER, TIMEOUT].contains(&self.rec.detail.as_str())
    }

    /// The end of a job. Only an exit 0 that nobody forced, or letting go of a
    /// hold without a command, is success.
    pub fn settle(&mut self) {
        let stopped = if self.rec.cancelled {
            Some("cancelled")
        } else if self.preempted() {
            Some(PREEMPTED)
        } else if self.at_fault() {
            Some(self.rec.detail.as_str())
        } else {
            None
        };
        let ended = match (self.rec.cancelled, stopped) {
            (true, _) => State::Cancelled,
            (_, Some(TIMEOUT)) => State::Timeout,
            _ => State::Failed,
        };
        let (state, detail) = match (stopped, self.exit) {
            (Some(why), Some(c)) => (ended, format!("{why}, exit {c}")),
            (Some(why), None) => (ended, why.into()),
            (None, Some(0)) => (State::Done, "exit 0".into()),
            (None, Some(c)) => (State::Failed, format!("exit {c}")),
            (None, None) if self.rec.ask.kind == Kind::Submit => (State::Failed, "killed".into()),
            (None, None) if self.rec.ask.cmd.is_empty() => (State::Done, "released".into()),
            (None, None) => (State::Failed, "client went away".into()),
        };
        self.stop_since = None;
        self.rec.state = state;
        self.rec.detail = detail;
        // For whoever asks before it is on disk.
        self.rec.exit = self.exit;
    }

    /// It has to leave, or could not stay, before its command ever ran.
    pub fn never_ran(&mut self) {
        if self.preempted() && self.rec.ask.requeue && !self.rec.cancelled {
            self.requeue("preempted, queued again");
        } else {
            self.settle();
        }
    }

    /// Tell it to leave; grace runs from now.
    pub fn stop(&mut self, why: &str) {
        self.rec.state = State::Stopping;
        self.rec.detail = why.into();
        self.stop_since = Some(Instant::now());
    }

    /// Back into the queue, without cards.
    pub fn requeue(&mut self, why: &str) {
        self.rec.state = State::Queued;
        self.rec.gpus.clear();
        self.rec.started = None;
        self.rec.estimated_start = None;
        self.stop_since = None;
        self.rec.detail = why.into();
    }

    pub fn fail(&mut self, detail: impl Into<String>) {
        self.rec.state = State::Failed;
        self.rec.detail = detail.into();
    }

    /// End a job that never got to run, and tell an attached client why.
    pub fn refuse(&mut self, reason: String) {
        self.send(Event::Waiting {
            reason: reason.clone(),
        });
        self.send(Event::Revoke { grace_s: 0 });
        self.events = None;
        self.fail(reason);
    }

    pub fn unit(&self) -> String {
        let kind = match self.rec.ask.kind {
            Kind::Submit => UnitKind::Job,
            _ => UnitKind::Run,
        };
        kind.unit(self.rec.id)
    }

    /// Its state for the journal: no name, command or environment. The detail may
    /// quote a user's path, so it is escaped.
    pub fn report(&self) {
        let r = &self.rec;
        let (id, user, cards) = (r.id, &r.user, &r.gpus);
        let state = format!("{:?}", r.state).to_lowercase();
        let why = r.detail.escape_debug();
        eprintln!("vramd: job {id} of {user}: {state}, cards {cards:?} {why}");
    }

    pub fn send(&self, e: Event) {
        if let Some(tx) = &self.events {
            let _ = tx.send(e);
        }
    }
}

impl Inner {
    /// Nothing is held, waits or changes, except parked jobs and servers that are
    /// up and full.
    pub(super) fn idle(&self) -> bool {
        (self.jobs.values()).all(|j| j.rec.state.ended() || j.rec.parked.is_some())
            && self.reaping.is_empty()
            && self
                .servers
                .iter()
                .all(|s| s.active && !s.busy && s.drain_since.is_none() && s.shrunk.is_none())
    }

    /// Take one submit out of the user's bucket, if there is one.
    pub(super) fn may_submit(&mut self, uid: u32) -> bool {
        let at = Instant::now();
        let (left, then) = self.buckets.entry(uid).or_insert((BURST, at));
        *left = BURST.min(*left + at.duration_since(*then).as_secs_f64() * PER_SECOND);
        *then = at;
        let ok = *left >= 1.0;
        *left -= f64::from(u8::from(ok));
        ok
    }

    /// Write every job that differs from its row, and drop the ended ones.
    /// False when that cannot be done: then nothing new is accepted or started
    /// until a later call succeeds.
    pub(super) fn sync(&mut self) -> bool {
        let result = self.write();
        if let Err(e) = &result {
            if self.fault.is_none() {
                eprintln!("vramd: cannot write the database: {e:#}");
            }
        }
        self.fault = result.err().map(|e| format!("{e:#}"));
        let before = self.jobs.len();
        self.jobs.retain(|_, j| !j.saved.0.ended());
        if self.jobs.len() != before {
            // What was refused may fit now: a server must not come back before asking.
            (self.deps_dirty, self.refused) = (true, Default::default());
        }
        self.fault.is_none()
    }

    fn write(&mut self) -> Result<()> {
        if self.fault.is_some() {
            self.store.probe()?;
        }
        let changed = |j: &Job| (j.rec.state, j.rec.cancelled) != j.saved;
        let changes: Vec<_> = (self.jobs.iter().filter(|(_, j)| changed(j)))
            .map(|(&id, job)| {
                let change = (job.rec.state != job.saved.0).then(|| Change {
                    state: job.rec.state,
                    detail: job.rec.detail.clone(),
                    at: now(),
                    mono: mono(),
                    exit: job.exit,
                    cancelled: job.rec.cancelled,
                    ..Change::default()
                });
                (id, change)
            })
            .collect();
        if !changes.is_empty() {
            self.store.apply(&changes)?;
        }
        for job in self.jobs.values_mut().filter(|j| changed(j)) {
            job.saved = (job.rec.state, job.rec.cancelled);
            job.report();
        }
        Ok(())
    }

    /// The unfinished job `id` if `who` may act on it, `None` when it has ended.
    /// Another user's job does not exist.
    pub(super) fn own(&mut self, who: &Caller, id: u64) -> Result<Option<&mut Job>> {
        let owner = match self.jobs.get(&id) {
            Some(j) => Some(j.rec.uid),
            None => self.store.job(id)?.map(|r| r.uid),
        };
        if !owner.is_some_and(|uid| who.may(uid)) {
            bail!(NO_SUCH_JOB);
        }
        Ok(self.jobs.get_mut(&id))
    }

    /// Job `id`, finished or not, if `who` may see it.
    pub(super) fn record(&mut self, who: &Caller, id: u64) -> Result<store::Job> {
        match self.own(who, id)? {
            Some(job) => Ok(job.rec.clone()),
            None => self.store.job(id)?.context(NO_SUCH_JOB),
        }
    }

    fn unfinished(&mut self, who: &Caller, id: u64) -> Result<&mut Job> {
        let job = self.own(who, id)?;
        job.with_context(|| format!("job {id} has already ended"))
    }
}

impl Daemon {
    /// A person's session is reserved for, not fenced in: in system mode only a
    /// hold without a command goes without limits.
    pub(super) fn limited(&self, ask: &Ask) -> bool {
        ask.kind != Kind::Hold || (self.system && !ask.cmd.is_empty())
    }

    /// Put a request in the queue. `events` is set for attached clients.
    pub fn submit(
        &self,
        who: &Caller,
        mut ask: Ask,
        events: Option<mpsc::UnboundedSender<Event>>,
    ) -> Result<u64> {
        let config = self.config();
        if ask.kind == Kind::Submit && (ask.cmd.is_empty() || ask.cwd.is_empty()) {
            bail!("submit needs a command and a working directory");
        }
        if ask.class == Class::Service {
            bail!("the service class is for configured services");
        }
        if ask.kind == Kind::Hold && ask.class != Class::Interactive {
            bail!("a hold is interactive");
        }
        // What was left out is ours to say.
        let limited = self.limited(&ask);
        if ask.use_defaults || (limited && ask.kind == Kind::Hold) {
            let d = &config.defaults;
            if ask.request.ram_mib == 0 {
                ask.request.ram_mib = d.ram;
            }
            if ask.request.cpus == 0 {
                ask.request.cpus = d.cpus;
            }
        }
        may_ask(who, ask.priority, ask.time_s)?;
        check_request(limited, &ask.request)?;
        let tasks = config::array_tasks(ask.array).context("bad array")?;
        if ask.kind != Kind::Submit && (ask.array.is_some() || !ask.after.is_empty()) {
            bail!("only submit takes --array and --after");
        }
        if ask.after.len() > 8 {
            bail!("at most 8 jobs to wait for");
        }
        if ask.name.len() > 128 || ask.name.chars().any(char::is_control) {
            bail!("the name must be at most 128 bytes, without control characters");
        }
        let client = who.pid.and_then(Peer::of);
        if self.system {
            if !helper::ordinary(who.uid) {
                bail!("jobs cannot run as root or a system account");
            }
            match ask.kind {
                // Better refused now than when its turn comes.
                Kind::Submit => Spec {
                    argv: ask.cmd.clone(),
                    cwd: ask.cwd.clone(),
                    env: ask.env.clone(),
                }
                .check()?,
                _ if client.is_none() => bail!("cannot tell which process you are"),
                _ => {}
            }
        }
        let user = access::user_name(who.uid);
        // Outside the lock: the group lookup may be slow.
        let groups = access::groups(&user);
        let limits = config.limits.resolve(&user, &groups);
        let mut inner = self.lock();
        if let Some(reason) = self.impossible(&inner, &ask.request) {
            bail!("{reason}");
        }
        if inner.fault.is_some() && !inner.sync() {
            let why = inner.fault.as_deref().unwrap_or_default();
            bail!("cannot record new jobs: {why}");
        }
        // Admins are trusted with both: scripts of theirs are not held back.
        if !who.admin {
            if !inner.may_submit(who.uid) {
                bail!("submitting too fast: {BURST} at once, then {PER_SECOND} a second (an --array counts once)");
            }
            let own = inner.jobs.values().filter(|j| j.rec.uid == who.uid);
            let held: usize = own.map(|j| spec_bytes(&j.rec.ask)).sum();
            if held + spec_bytes(&ask) * tasks > SPEC_BYTES {
                bail!(
                    "at most {} MiB of unfinished commands and environments, array tasks included",
                    SPEC_BYTES >> 20
                );
            }
        }
        // Admitted by the configuration it arrived under, scheduled by the current.
        let current = self.config().limits.resolve(&user, &groups);
        inner.limits.insert(who.uid, current);
        let own = inner.jobs.values().filter(|j| j.rec.uid == who.uid);
        let (unfinished, queued) = own.fold((0, 0), |(n, q), j| {
            (n + 1, q + usize::from(j.rec.state == State::Queued))
        });
        if unfinished + tasks > QUEUE_CAP {
            bail!("at most {QUEUE_CAP} unfinished jobs, array tasks included");
        }
        for &(_, on) in &ask.after {
            inner.own(who, on)?;
            // Its log may be on its way out already.
            if inner.store.has_expired(on, self.expiry())? {
                bail!("job {on} ended too long ago to wait for");
            }
        }
        let time_limit_s = policy::admit(
            &limits,
            ask.class,
            ask.kind == Kind::Hold,
            &ask.request,
            ask.time_s,
            u32::try_from(queued + tasks - 1).unwrap_or(u32::MAX),
        )
        .map_err(anyhow::Error::msg)?;
        let max = policy::grace_ceiling(&limits, self.config().daemon.grace_s);
        if ask.grace_s.is_some_and(|g| !(1..=max).contains(&g)) {
            bail!("--grace must be between 1 s and your maximum of {max} s");
        }
        let new = NewJob {
            uid: who.uid,
            gid: who.gid,
            user,
            limits: Limits::default(),
            client,
            time_limit_s,
            array: ask.array.map(|(a, b, l)| ((a..=b).collect(), l)),
            after: ask.after.clone(),
            created: now(),
            ask,
        };
        // Acknowledged only once it is on disk.
        let added = inner.store.add(&new).inspect_err(|e| {
            inner.fault = Some(format!("{e:#}"));
        })?;
        let first = added[0].id;
        for rec in added {
            let id = rec.id;
            let job = Job::new(rec, events.clone());
            job.send(Event::Queued { id });
            job.report();
            inner.jobs.insert(id, job);
        }
        inner.deps_dirty = true;
        drop(inner);
        self.kick.notify_one();
        Ok(first)
    }

    /// How job `id` ended, or with `array` every task of its array; `None`
    /// while there is something to wait for.
    pub fn ended(&self, who: &Caller, id: u64, array: bool) -> Result<Option<status::Ended>> {
        let mut inner = self.lock();
        let rec = inner.record(who, id)?;
        let array = rec.array.filter(|_| array).map(|a| a.id);
        let tasks = match array {
            None => vec![rec],
            Some(of) => {
                // Answered from memory, so that waiting on a big array is cheap.
                let mut queue = inner.jobs.values();
                if queue.any(|j| j.rec.array.is_some_and(|a| a.id == of) && !j.rec.state.ended()) {
                    return Ok(None);
                }
                let rows = inner.store.array(of)?.into_iter();
                rows.map(|r| inner.jobs.get(&r.id).map_or(r, |j| j.rec.clone()))
                    .collect()
            }
        };
        if tasks.iter().any(|r| !r.state.ended()) {
            return Ok(None);
        }
        let bad: Vec<_> = tasks.iter().filter(|r| r.state != State::Done).collect();
        let how = |r: &store::Job| {
            let state = format!("{:?}", r.state).to_lowercase();
            // The detail may quote a user's path: keep it to one line.
            let detail = r.detail.replace(char::is_control, " ");
            format!("job {}: {state} ({detail})", r.id)
        };
        let line = match (array, bad.first()) {
            (None, _) => how(&tasks[0]),
            (Some(of), None) => format!("array {of}: {} tasks done", tasks.len()),
            (Some(of), Some(first)) => format!(
                "array {of}: {} of {} tasks not done, first {}",
                bad.len(),
                tasks.len(),
                how(first)
            ),
        };
        let code = bad
            .first()
            .map_or(0, |r| r.exit.filter(|&c| c != 0).unwrap_or(1));
        Ok(Some(status::Ended { code, line }))
    }

    /// An attached client says what its command returned, before it leaves.
    pub fn exited(&self, who: &Caller, id: u64, code: i32) -> Result<()> {
        let mut inner = self.lock();
        let job = inner.unfinished(who, id)?;
        if job.rec.ask.kind == Kind::Submit || !job.rec.state.holds() {
            bail!("job {id} is not an attached job that is running");
        }
        job.exit = Some(code);
        Ok(())
    }

    /// An attached client is back after we restarted. `waiting` when it never
    /// heard that it was granted.
    pub fn reattach(
        &self,
        who: &Caller,
        id: u64,
        waiting: bool,
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<()> {
        let mut inner = self.lock();
        let job = inner.unfinished(who, id)?;
        if job.rec.ask.kind == Kind::Submit
            || job.events.is_some()
            || job.rec.client != who.pid.and_then(Peer::of)
        {
            bail!("job {id} is not yours to take up again");
        }
        match job.rec.state {
            s if s.ended() => bail!("job {id} has already ended"),
            // Already in its scope: it only missed the news.
            State::Running
                if waiting
                    && self.system
                    && who.pid.is_some_and(|p| system::in_unit(p, &job.unit())) =>
            {
                let _ = events.send(system::granted(&job.rec, job.unit(), true));
            }
            // Granted anew by the next tick.
            State::Running if waiting => {
                job.rec.state = State::Queued;
                job.rec.gpus.clear();
            }
            State::Stopping => {
                let _ = events.send(Event::Revoke {
                    // What is left of it: the client counts from now.
                    grace_s: (self.grace_s(&job.rec))
                        .saturating_sub(job.stop_since.map_or(0, |t| t.elapsed().as_secs())),
                });
            }
            _ => {}
        }
        job.events = Some(events);
        inner.sync();
        drop(inner);
        self.kick.notify_one();
        Ok(())
    }

    /// Stop touching leases: the streams close because we are going, not them.
    pub fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    /// An attached client went away. Its command may still be running (the
    /// client was killed), so the lease ends only when that has stopped.
    pub fn release(&self, id: u64) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let mut inner = self.lock();
        if let Some(job) = inner.jobs.get_mut(&id) {
            job.events = None;
            match job.rec.state {
                State::Queued => job.fail("client went away before it started"),
                // In system mode the lease lasts as long as the scope.
                State::Running if self.system || !job.rec.ask.cmd.is_empty() => self.abandon(job),
                State::Running | State::Stopping if !self.system && job.rec.ask.cmd.is_empty() => {
                    job.settle();
                }
                _ => {}
            }
        }
        inner.sync();
        drop(inner);
        self.kick.notify_one();
    }

    /// Change queued job `id`, or with `array` every queued task of its array: all
    /// of them or none. They keep their place among jobs of the same priority.
    pub fn edit(&self, who: &Caller, id: u64, array: bool, e: &Edit) -> Result<()> {
        may_ask(who, e.priority.unwrap_or(0), e.time_s)?;
        let mut inner = self.lock();
        let rec = inner.record(who, id)?;
        let of = rec.array.filter(|_| array).map(|a| a.id);
        if array && of.is_none() {
            bail!("job {id} is not part of an array");
        }
        if rec.state.ended() && !array {
            bail!("job {id} has already ended");
        }
        if inner.fault.is_some() && !inner.sync() {
            let why = inner.fault.as_deref().unwrap_or_default();
            bail!("cannot record a change: {why}");
        }
        // Each is a write on disk, so they count like submits.
        if !who.admin && !inner.may_submit(who.uid) {
            bail!("changing jobs too fast: try again in a moment");
        }
        let named = |j: &&Job| match of {
            Some(of) => j.rec.array.is_some_and(|a| a.id == of),
            None => j.rec.id == id,
        };
        let queued = inner.jobs.values().filter(named);
        let queued = queued.filter(|j| j.rec.state == State::Queued);
        let new = queued
            .map(|j| Ok((j.rec.id, self.terms(&inner, who, &j.rec, e)?)))
            .collect::<Result<Vec<_>>>()?;
        if new.is_empty() {
            bail!("already started: only a job that waits can be changed");
        }
        let written = inner.store.edit(&new);
        written.inspect_err(|e| inner.fault = Some(format!("{e:#}")))?;
        eprintln!(
            "vramd: {} job(s) from {id} changed by uid {}",
            new.len(),
            who.uid
        );
        for (id, new) in new {
            let job = inner.jobs.get_mut(&id).expect("listed above");
            job.rec.ask.request = new.request;
            job.rec.ask.priority = new.priority;
            (job.rec.time_limit_s, job.rec.parked) = (new.time_limit_s, new.parked);
            (job.rec.estimated_start, job.impossible_since) = (None, None);
        }
        // As in `sync`: what was refused may fit now.
        (inner.deps_dirty, inner.refused) = (true, Default::default());
        drop(inner);
        self.kick.notify_one();
        Ok(())
    }

    /// Queued job `rec` as `e` would have it, checked like a new one.
    fn terms(
        &self,
        inner: &Inner,
        who: &Caller,
        rec: &store::Job,
        e: &Edit,
    ) -> Result<store::Terms> {
        let mut request = rec.ask.request.clone();
        if e.gpus.is_some() || e.vram_mib.is_some() {
            request.gpus = e.gpus.clone().unwrap_or(request.gpus);
            request.vram_mib = e.vram_mib.unwrap_or(request.vram_mib);
            request.exclusive = request.vram_mib == 0 && request.gpus != GpuSelect::None;
            if request.vram_mib > 0 && request.gpus == GpuSelect::None {
                bail!("job {} uses no card", rec.id);
            }
        }
        request.ram_mib = e.ram_mib.unwrap_or(request.ram_mib);
        request.cpus = e.cpus.unwrap_or(request.cpus);
        check_request(self.limited(&rec.ask), &request)?;
        if let Some(why) = self.impossible(inner, &request) {
            bail!("{why}");
        }
        let time_limit_s = e.time_s.or(rec.time_limit_s);
        let hold = rec.ask.kind == Kind::Hold;
        let limits = &inner.limits[&rec.uid];
        policy::allow(limits, rec.ask.class, hold, &request, time_limit_s)
            .map_err(anyhow::Error::msg)?;
        let parked = match (e.parked, rec.parked) {
            (None, by) => by,
            // What an admin parked stays the admin's.
            (Some(true), Some(by)) if !who.admin => Some(by),
            (Some(true), _) => Some(who.uid),
            (Some(false), Some(by)) if by != rec.uid && !who.admin => {
                bail!(
                    "only an admin may unpark job {}: an admin parked it",
                    rec.id
                )
            }
            (Some(false), _) => None,
        };
        Ok(store::Terms {
            request,
            priority: e.priority.unwrap_or(rec.ask.priority),
            time_limit_s,
            parked,
        })
    }

    pub fn cancel(&self, who: &Caller, id: u64) -> Result<()> {
        let mut inner = self.lock();
        let job = inner.unfinished(who, id)?;
        if job.rec.state.ended() {
            bail!("job {id} has already ended");
        }
        self.cancel_job(job);
        self.cancelled(inner, format_args!("job {id}"))
    }

    /// Cancel every unfinished task of the array that `id` leads or is in, under
    /// one lock, so that none starts in between.
    pub fn cancel_array(&self, who: &Caller, id: u64) -> Result<()> {
        let mut inner = self.lock();
        let array = inner.record(who, id)?.array;
        let array = array.with_context(|| format!("job {id} is not part of an array"))?;
        let mut found = false;
        for job in inner.jobs.values_mut() {
            if job.rec.array.is_some_and(|a| a.id == array.id) && !job.rec.state.ended() {
                found = true;
                self.cancel_job(job);
            }
        }
        if !found {
            bail!("every task of array {} has already ended", array.id);
        }
        self.cancelled(inner, format_args!("array {}", array.id))
    }

    fn cancel_job(&self, job: &mut Job) {
        job.rec.cancelled = true;
        match job.rec.state {
            State::Queued => {
                job.rec.state = State::Cancelled;
                job.rec.detail = "cancelled".into();
                job.send(Event::Revoke { grace_s: 0 });
                job.events = None;
            }
            State::Running => self.revoke(job, "cancelled"),
            _ => {}
        }
    }

    /// Record a cancellation and wake the scheduler.
    fn cancelled(
        &self,
        mut inner: std::sync::MutexGuard<'_, Inner>,
        what: std::fmt::Arguments<'_>,
    ) -> Result<()> {
        let recorded = inner.sync();
        drop(inner);
        self.kick.notify_one();
        if !recorded {
            bail!("{what} is being cancelled, but that cannot be recorded yet (see status)");
        }
        Ok(())
    }
}
