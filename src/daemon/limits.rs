//! What each user may do, and who goes first.

use super::*;

const CHARGE_EVERY: Duration = Duration::from_secs(60);

pub(super) fn scorer(inner: &Inner) -> impl Fn(&store::Job) -> policy::Score + '_ {
    let score = by_user(inner);
    // One time for all, or FIFO order breaks when the second turns mid-pass.
    let at = now();
    move |rec| {
        score(
            rec.uid,
            at.saturating_sub(rec.eligible.unwrap_or(rec.created)),
        )
    }
}

/// The score of a job of user `uid` that has waited `wait_s`.
fn by_user(inner: &Inner) -> impl Fn(u32, u64) -> policy::Score + '_ {
    let mut users: BTreeSet<u32> = inner.charged.keys().copied().collect();
    users.extend(inner.jobs.values().map(|j| j.rec.uid));
    let share = |u: &u32| inner.limits.get(u).map_or(1, |l| l.share);
    let shares = users.iter().map(|u| u64::from(share(u))).sum();
    let total = inner.charged.values().map(|c| c.0).sum();
    move |uid, wait_s| {
        let used = inner.charged.get(&uid).map_or(0.0, |c| c.0);
        policy::score(share(&uid), shares, used, total, wait_s)
    }
}

pub(super) fn hours_block(inner: &Inner, rec: &store::Job) -> Option<String> {
    let used = inner.charged.get(&rec.uid).map_or(0.0, |c| c.1);
    policy::hours_block(&inner.limits[&rec.uid], used, &rec.ask.request)
}

/// The time limit job `rec` would start with now, or why it never may.
pub(super) fn allow(inner: &Inner, rec: &store::Job) -> Result<Option<u64>, String> {
    let (limits, ask) = (&inner.limits[&rec.uid], &rec.ask);
    let hold = ask.kind == Kind::Hold;
    let cap = policy::allow(limits, ask.class, hold, &ask.request, rec.time_limit_s)?;
    Ok(rec.time_limit_s.or(cap))
}

impl Daemon {
    /// What users have used, worked out again now and then.
    pub(super) fn charge(&self, inner: &mut Inner) {
        if inner.charged_at.is_some_and(|t| t.elapsed() < CHARGE_EVERY) {
            return;
        }
        inner.charged_at = Some(Instant::now());
        let now = now();
        let days = self.config().limits.longest_window().max(60);
        let since = now.saturating_sub(u64::from(days) * 86_400);
        // A failed write is noticed, and reported, by the next one that matters.
        let _ = inner.store.checkpoint(mono());
        let mut charged: BTreeMap<u32, (f64, f64)> = BTreeMap::new();
        for (uid, start, end, cards, rate) in inner.store.runs(since).unwrap_or_default() {
            // Also of users with nothing queued: their share and window count.
            let limits = self.limits_of(inner, uid);
            let window = limits.window_days;
            let sum = charged.entry(uid).or_default();
            sum.0 += policy::decayed_usage(rate, start, end, now);
            sum.1 += policy::card_hours(f64::from(cards), start, end, now, window);
        }
        inner.charged = charged;
    }

    pub(super) fn limits_of<'a>(&self, inner: &'a mut Inner, uid: u32) -> &'a policy::Limits {
        inner.limits.entry(uid).or_insert_with(|| {
            let user = access::user_name(uid);
            self.config().limits.resolve(&user, &access::groups(&user))
        })
    }

    /// Configured share and fair factor, as `why` scores them, of those of
    /// `uids` that `who` may see.
    pub fn shares(&self, who: &Caller, mut uids: BTreeSet<u32>) -> BTreeMap<u32, (u32, f64)> {
        uids.retain(|uid| who.admin || *uid == who.uid);
        let mut inner = self.lock();
        self.charge(&mut inner);
        let shares: Vec<(u32, u32)> = uids
            .into_iter()
            .map(|uid| (uid, self.limits_of(&mut inner, uid).share))
            .collect();
        let score = by_user(&inner);
        shares
            .into_iter()
            .map(|(uid, share)| (uid, (share, score(uid, 0).fair)))
            .collect()
    }

    pub(super) fn release_ready(&self, inner: &mut Inner) {
        if !std::mem::take(&mut inner.deps_dirty) {
            return;
        }
        let waiting = inner.jobs.values().filter(|j| j.rec.eligible.is_none());
        let ids: Vec<u64> = waiting
            .filter(|j| j.rec.state == State::Queued)
            .map(|j| j.rec.id)
            .collect();
        // Every task of a submission waits for the same, so ask once.
        let mut verdicts = HashMap::new();
        for id in ids {
            let key = inner.jobs[&id].rec.array.map_or(id, |a| a.id);
            let store = &inner.store;
            let outcome = |on| {
                let unknown = Some(policy::Outcome::Unfinished);
                store.outcome(on).unwrap_or(unknown)
            };
            let verdict = verdicts.entry(key).or_insert_with(|| {
                let deps = store.deps(id);
                deps.map(|d| policy::dependencies(&d, outcome))
            });
            let at = now();
            let job = inner.jobs.get_mut(&id).expect("listed above");
            match verdict {
                Ok(policy::Dependency::Ready) if inner.store.set_eligible(id, at).is_ok() => {
                    job.rec.eligible = Some(at);
                }
                Ok(policy::Dependency::Waiting(why)) => job.rec.detail.clone_from(why),
                Ok(policy::Dependency::Never(why)) => job.fail(format!("never runs: {why}")),
                _ => inner.deps_dirty = true,
            }
        }
    }

    pub fn why(&self, who: &Caller, id: u64) -> Result<status::Why> {
        let mut inner = self.lock();
        let rec = inner.record(who, id)?;
        Ok(status::Why {
            state: format!("{:?}", rec.state).to_lowercase(),
            detail: rec.detail.clone(),
            score: (rec.state == State::Queued).then(|| scorer(&inner)(&rec)),
            estimated_start_at: rec.estimated_start_at(),
        })
    }

    /// Drain card `gpu` (index or UUID) with a reason; without, undrain it.
    /// With `preempt`, what may be stopped has to leave the card, and the jobs
    /// that stay are returned: id, user and name.
    pub fn set_drain(
        &self,
        who: &Caller,
        gpu: &str,
        reason: Option<String>,
        preempt: bool,
    ) -> Result<Vec<(u64, String, String)>> {
        if !who.admin {
            bail!("only an admin may do that");
        }
        let mut inner = self.lock();
        let cards = &inner.snapshot.gpus;
        let found = cards
            .iter()
            .find(|g| g.uuid == gpu || g.index.to_string() == gpu);
        let index = found.map(|g| g.index);
        if preempt && index.is_none() {
            bail!("no card {gpu} that can be read");
        }
        let uuid = found.map(|g| g.uuid.clone());
        let uuid = uuid.or_else(|| inner.drained.contains(gpu).then(|| gpu.to_string()));
        let uuid = uuid.with_context(|| format!("no card {gpu}"))?;
        let what = if reason.is_some() {
            "drained"
        } else {
            "undrained"
        };
        eprintln!("vramd: {uuid} {what} by uid {}", who.uid);
        let mut left = Vec::new();
        match reason {
            // The reason given before stays.
            Some(reason) if reason.is_empty() && inner.drained.contains(&uuid) => {}
            Some(reason) => {
                let since = now();
                inner.store.drain(&store::Drain {
                    gpu_uuid: uuid.clone(),
                    reason,
                    by_uid: Some(who.uid),
                    since,
                })?;
                inner.drained.insert(uuid.clone());
            }
            None => {
                inner.store.resume(&uuid)?;
                inner.drained.remove(&uuid);
                for s in &mut inner.servers {
                    // An index that is not known now could be any.
                    s.evict.retain(|g| index.is_some_and(|i| i != *g));
                }
            }
        }
        if let Some(index) = index.filter(|_| preempt) {
            let on_it = |s: &&mut Server| s.active && s.cfg.gpus.contains(&index);
            for s in inner.servers.iter_mut().filter(on_it) {
                s.evict.insert(index);
            }
            let running = |j: &&mut Job| j.rec.state == State::Running;
            for job in inner.jobs.values_mut().filter(running) {
                if !job.rec.gpu_uuids.contains(&uuid) {
                    continue;
                }
                if job.yields() {
                    job.evict = true;
                } else {
                    let r = &job.rec;
                    left.push((r.id, r.user.clone(), r.ask.name.clone()));
                }
            }
        }
        drop(inner);
        self.kick.notify_one();
        Ok(left)
    }

    pub fn drains(&self, who: &Caller) -> Result<Vec<store::Drain>> {
        let mut drains = self.lock().store.drains()?;
        if !who.admin {
            drains.iter_mut().for_each(|d| d.by_uid = None);
        }
        Ok(drains)
    }

    pub fn usage(&self, who: &Caller, since: u64) -> Result<Vec<store::DayUsage>> {
        let uid = (!who.admin).then_some(who.uid);
        let mut inner = self.lock();
        let _ = inner.store.checkpoint(mono());
        inner.store.usage(since, now(), uid)
    }
}
