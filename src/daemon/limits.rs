//! What each user may do, and who goes first.

use super::*;

/// How often what users have used is worked out again.
const CHARGE_EVERY: Duration = Duration::from_secs(60);

/// How much a user's jobs weigh against others': a function of the user and
/// how long the job has waited.
pub(super) fn scorer(inner: &Inner) -> impl Fn(u32, u64) -> policy::Score + '_ {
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

/// Why the user may not start anything for now, if their card-hours are spent.
pub(super) fn hours_block(inner: &Inner, uid: u32) -> Option<String> {
    let used = inner.charged.get(&uid).map_or(0.0, |c| c.1);
    policy::hours_block(inner.limits.get(&uid)?, used)
}

impl Daemon {
    /// The limits of a user, worked out once: groups are not looked at again
    /// until we restart.
    pub(super) fn limits_of(&self, inner: &mut Inner, uid: u32, user: &str) -> policy::Limits {
        let limits = inner.limits.entry(uid).or_insert_with(|| {
            let groups = access::groups(user);
            self.config.limits.resolve(user, &groups)
        });
        limits.clone()
    }

    /// Know the limits of everyone queued, and what everyone has used.
    pub(super) fn prepare(&self, inner: &mut Inner) {
        let who: Vec<(u32, String)> = inner
            .jobs
            .values()
            .map(|j| (j.rec.uid, j.rec.user.clone()))
            .collect();
        for (uid, user) in who {
            self.limits_of(inner, uid, &user);
        }
        if inner.charged_at.is_some_and(|t| t.elapsed() < CHARGE_EVERY) {
            return;
        }
        inner.charged_at = Some(Instant::now());
        let now = now();
        let days = self.config.limits.longest_window().max(60);
        let runs = inner
            .store
            .runs(now.saturating_sub(u64::from(days) * 86_400));
        let runs = runs.inspect_err(|e| eprintln!("vramd: cannot read usage: {e:#}"));
        let mut charged: BTreeMap<u32, (f64, f64)> = BTreeMap::new();
        for (uid, start, end, cards, rate) in runs.unwrap_or_default() {
            let window = inner.limits.get(&uid).map_or(30, |l| l.window_days);
            let sum = charged.entry(uid).or_default();
            sum.0 += policy::decayed_usage(rate, start, end, now);
            sum.1 += policy::card_hours(f64::from(cards), start, end, now, window);
        }
        inner.charged = charged;
    }

    /// Why a job waits, or how it ended.
    pub fn why(&self, who: &Caller, id: u64) -> Result<status::Why> {
        let mut inner = self.lock();
        let live = inner.own(who, id)?.map(|j| (j.rec.clone(), j.starts_in));
        let (rec, starts_in_s) = match live {
            Some(live) => live,
            None => (inner.store.job(id)?.context(jobs::NO_SUCH_JOB)?, None),
        };
        let wait_s = now().saturating_sub(rec.eligible.unwrap_or(rec.created));
        let used = inner.charged.get(&rec.uid).map_or(0.0, |c| c.1);
        let limit = inner.limits.get(&rec.uid).map_or(0.0, |l| l.gpu_hours);
        Ok(status::Why {
            id,
            state: format!("{:?}", rec.state).to_lowercase(),
            detail: rec.detail.clone(),
            score: (rec.state == State::Queued).then(|| scorer(&inner)(rec.uid, wait_s)),
            starts_in_s,
            time_limit_s: rec.time_limit_s,
            card_hours: (used, limit),
        })
    }

    /// What users reserved since Unix time `since`: everyone's for an admin.
    pub fn usage(&self, who: &Caller, since: u64) -> Result<Vec<store::DayUsage>> {
        let uid = (!who.admin).then_some(who.uid);
        self.lock().store.usage(since, now(), uid)
    }
}
