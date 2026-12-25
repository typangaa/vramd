//! Pure per-user policy: limits, admission, dependencies, fair-share and
//! charging. No I/O, no clock: times are seconds handed in by the caller.

use serde::{Deserialize, Serialize};

use crate::model::{Class, GpuSelect, Request};

const DAY: u64 = 86_400;
/// Half-life of past usage.
pub const HALF_LIFE_S: u64 = 7 * DAY;
/// Waiting time at which the age factor stops growing.
pub const MAX_AGE_S: u64 = 7 * DAY;
pub const WEIGHT_FAIR: f64 = 1.0;
pub const WEIGHT_AGE: f64 = 0.3;

/// What one user may do, after resolving user, group and default.
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub quota: Quota,
    pub max_queued: Option<u32>,
    pub max_time_s: Option<u64>,
    pub default_time_s: Option<u64>,
    /// Bounds `hold` and interactive jobs.
    pub max_hold_s: Option<u64>,
    /// Longest `--grace`; see [`grace_ceiling`].
    pub max_grace_s: Option<u64>,
    /// Card-hours per window. 0 means no limit.
    pub gpu_hours: f64,
    pub window_days: u32,
    /// May use the interactive class.
    pub interactive: bool,
    pub share: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            quota: Quota::default(),
            max_queued: None,
            max_time_s: None,
            default_time_s: None,
            max_hold_s: None,
            max_grace_s: None,
            gpu_hours: 0.0,
            window_days: 30,
            interactive: true,
            share: 1,
        }
    }
}

/// What one user may hold at once. `None` is unlimited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Quota {
    pub max_gpus: Option<u32>,
    pub max_cpus: Option<u32>,
    pub max_ram_mib: Option<u64>,
    pub max_running: Option<u32>,
}

/// What a user already holds or has claimed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tally {
    pub jobs: u32,
    pub gpus: u32,
    pub cpus: u32,
    pub ram_mib: u64,
}

impl Tally {
    pub fn add(&mut self, req: &Request) {
        self.jobs = self.jobs.saturating_add(1);
        self.gpus = self.gpus.saturating_add(cards(req));
        self.cpus = self.cpus.saturating_add(req.cpus);
        self.ram_mib = self.ram_mib.saturating_add(req.ram_mib);
    }
}

pub fn cards(req: &Request) -> u32 {
    match &req.gpus {
        GpuSelect::None => 0,
        GpuSelect::Any(n) => *n,
        GpuSelect::Pinned(ids) => u32::try_from(ids.len()).unwrap_or(u32::MAX),
    }
}

/// Why starting `req` on top of `used` would break the quota.
pub fn quota_block(quota: &Quota, used: Tally, req: &Request) -> Option<String> {
    let mut after = used;
    after.add(req);
    // Asking for none of something never breaks its limit.
    let over = |max: Option<u32>, asked: u32, total: u32| max.filter(|&m| asked > 0 && total > m);
    if let Some(n) = over(quota.max_running, 1, after.jobs) {
        Some(format!("waiting: at your limit of {n} running jobs"))
    } else if let Some(n) = over(quota.max_gpus, cards(req), after.gpus) {
        Some(format!("waiting: at your limit of {n} cards"))
    } else if let Some(n) = over(quota.max_cpus, req.cpus, after.cpus) {
        Some(format!("waiting: at your limit of {n} CPUs"))
    } else {
        quota
            .max_ram_mib
            .filter(|&m| req.ram_mib > 0 && after.ram_mib > m)
            .map(|m| format!("waiting: at your limit of {m} MiB of RAM"))
    }
}

/// Why the quota rules `req` out even for someone who holds nothing.
fn above_quota(quota: &Quota, req: &Request) -> Option<String> {
    quota_block(quota, Tally::default(), req).map(|w| w.replace("waiting: at", "never fits: above"))
}

/// No grace is longer, whatever is configured: the helper refuses more.
pub const MAX_GRACE_S: u64 = 3600;
/// `max_grace` when it is not configured.
const DEFAULT_MAX_GRACE_S: u64 = 600;

/// The longest grace a user may ask for. A job told to leave keeps its cards
/// for up to that long. The daemon's own `grace_s` is always allowed.
pub fn grace_ceiling(limits: &Limits, grace_s: u64) -> u64 {
    let max = limits.max_grace_s.unwrap_or(DEFAULT_MAX_GRACE_S);
    max.max(grace_s).min(MAX_GRACE_S)
}

/// Check a submission against its owner's limits. Returns the time limit to
/// give the job, or why it could never run. `queued` counts the user's
/// unfinished queued jobs.
pub fn admit(
    limits: &Limits,
    class: Class,
    hold: bool,
    req: &Request,
    time_s: Option<u64>,
    queued: u32,
) -> Result<Option<u64>, String> {
    if let Some(n) = limits.max_queued.filter(|&n| queued >= n) {
        return Err(format!("you already have {n} jobs queued"));
    }
    let cap = allow(limits, class, hold, req, time_s)?;
    let default = [limits.default_time_s, cap].into_iter().flatten().min();
    Ok(time_s.or(default))
}

/// The longest such a job may run, or why it never may: also asked while it
/// waits, for the limits may have changed.
pub fn allow(
    limits: &Limits,
    class: Class,
    hold: bool,
    req: &Request,
    time_s: Option<u64>,
) -> Result<Option<u64>, String> {
    if class == Class::Interactive && !limits.interactive {
        return Err("you may not submit interactive jobs".into());
    }
    if let Some(why) = above_quota(&limits.quota, req) {
        return Err(why);
    }
    let held = hold || class == Class::Interactive;
    let cap = [limits.max_time_s, limits.max_hold_s.filter(|_| held)]
        .into_iter()
        .flatten()
        .min();
    match cap.filter(|&c| time_s.is_some_and(|t| t > c)) {
        Some(c) => Err(format!("time limit above your maximum of {c} s")),
        None => Ok(cap),
    }
}

/// Why spent card-hours hold a request: only one that asks for a card.
pub fn hours_block(limits: &Limits, used_hours: f64, req: &Request) -> Option<String> {
    (cards(req) > 0 && limits.gpu_hours > 0.0 && used_hours >= limits.gpu_hours).then(|| {
        format!(
            "waiting: {} card-hours per {} days used up",
            limits.gpu_hours, limits.window_days
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum After {
    Ok,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Unfinished,
    Ok,
    Failed,
    /// Part of an array has failed and part is still to end.
    Failing,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Dependency {
    Ready,
    Waiting(String),
    /// Can never be satisfied: fail the job now.
    Never(String),
}

/// Parse `ok:12,any:13`.
pub fn parse_after(s: &str) -> Result<Vec<(After, u64)>, String> {
    s.split(',')
        .map(|item| {
            let bad = || format!("bad dependency {item:?}: use ok:ID or any:ID");
            let (kind, id) = item.trim().split_once(':').ok_or_else(bad)?;
            let kind = match kind {
                "ok" => After::Ok,
                "any" => After::Any,
                _ => return Err(bad()),
            };
            Ok((kind, id.parse().map_err(|_| bad())?))
        })
        .collect()
}

/// `outcome` returns `None` for a job that does not exist. One impossible
/// dependency outweighs any number of open ones.
pub fn dependencies(deps: &[(After, u64)], outcome: impl Fn(u64) -> Option<Outcome>) -> Dependency {
    let mut waiting = None;
    for &(kind, id) in deps {
        match (outcome(id), kind) {
            (None, _) => return Dependency::Never(format!("job {id} does not exist")),
            (Some(Outcome::Unfinished), _) | (Some(Outcome::Failing), After::Any) => {
                waiting.get_or_insert_with(|| format!("waiting for job {id}"));
            }
            (Some(Outcome::Failed | Outcome::Failing), After::Ok) => {
                return Dependency::Never(format!("job {id} failed"));
            }
            _ => {}
        }
    }
    waiting.map_or(Dependency::Ready, Dependency::Waiting)
}

/// Share of the machine a running job is charged for: its dominant reserved
/// resource. `card_totals` are the sizes of the cards it holds.
pub fn charge_rate(
    req: &Request,
    card_totals: &[u64],
    host_cards: usize,
    host_cpus: u32,
    host_ram_mib: u64,
) -> f64 {
    let part = |n: f64, of: f64| if of > 0.0 { (n / of).min(1.0) } else { 0.0 };
    part(card_use(req, card_totals), host_cards as f64)
        .max(part(req.cpus.into(), host_cpus.into()))
        .max(part(req.ram_mib as f64, host_ram_mib as f64))
}

/// Reserved cards, counting a partial one by its share of the VRAM.
pub fn card_use(req: &Request, card_totals: &[u64]) -> f64 {
    card_totals
        .iter()
        .map(|&total| {
            if req.exclusive || total == 0 {
                1.0
            } else {
                (req.vram_mib as f64 / total as f64).min(1.0)
            }
        })
        .sum()
}

/// What is left at `now` of `rate` charged from `start` to `end` (still
/// running: `None`), in decayed seconds. The closed form of the integral of
/// `rate * 2^(-(now - t) / half_life)`.
pub fn decayed_usage(rate: f64, start: u64, end: Option<u64>, now: u64) -> f64 {
    let end = end.unwrap_or(now).min(now);
    if start >= end {
        return 0.0;
    }
    let half = HALF_LIFE_S as f64;
    let weight = |t: u64| (-((now - t) as f64) / half).exp2();
    rate * half / std::f64::consts::LN_2 * (weight(end) - weight(start))
}

/// Card-hours inside the last `window_days`, not decayed.
pub fn card_hours(cards: f64, start: u64, end: Option<u64>, now: u64, window_days: u32) -> f64 {
    let from = start.max(now.saturating_sub(u64::from(window_days).saturating_mul(DAY)));
    let to = end.unwrap_or(now).min(now);
    cards * to.saturating_sub(from) as f64 / 3600.0
}

/// The terms of a job's score, as shown by `why`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Score {
    /// The user's part of all shares in play.
    pub share: f64,
    /// The user's part of all decayed usage.
    pub usage: f64,
    pub fair: f64,
    pub age: f64,
    pub total: f64,
}

/// `shares` and `total_usage` are summed over users with usage or jobs.
pub fn score(share: u32, shares: u64, usage: f64, total_usage: f64, wait_s: u64) -> Score {
    let s = f64::from(share.max(1)) / shares.max(u64::from(share.max(1))) as f64;
    let u = if total_usage > 0.0 {
        (usage / total_usage).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let fair = (-u / s).exp2();
    let age = (wait_s as f64 / MAX_AGE_S as f64).min(1.0);
    Score {
        share: s,
        usage: u,
        fair,
        age,
        total: WEIGHT_FAIR * fair + WEIGHT_AGE * age,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(gpus: u32, cpus: u32) -> Request {
        Request {
            gpus: GpuSelect::Any(gpus),
            vram_mib: 12_000,
            ram_mib: 1_000,
            cpus,
            exclusive: false,
        }
    }

    #[test]
    fn requests_over_their_own_limits_are_refused() {
        let l = Limits {
            quota: Quota {
                max_gpus: Some(1),
                ..Quota::default()
            },
            max_queued: Some(2),
            max_time_s: Some(100),
            default_time_s: Some(500),
            max_hold_s: Some(50),
            interactive: false,
            ..Limits::default()
        };
        let ok = |req: &Request, t, q| admit(&l, Class::Batch, false, req, t, q);
        assert_eq!(ok(&req(1, 1), None, 0), Ok(Some(100)));
        assert_eq!(
            admit(&l, Class::Batch, true, &req(1, 1), None, 0),
            Ok(Some(50))
        );
        assert!(ok(&req(2, 1), None, 0)
            .unwrap_err()
            .starts_with("never fits"));
        assert!(ok(&req(1, 1), Some(101), 0).is_err());
        assert!(ok(&req(1, 1), None, 2).is_err());
        assert!(admit(&l, Class::Interactive, false, &req(1, 1), None, 0).is_err());
        assert_eq!(
            admit(&Limits::default(), Class::Batch, false, &req(1, 1), None, 9),
            Ok(None)
        );
    }

    #[test]
    fn dependencies_wait_succeed_or_never() {
        let outcome = |id| match id {
            1 => Some(Outcome::Ok),
            2 => Some(Outcome::Failed),
            3 => Some(Outcome::Unfinished),
            _ => None,
        };
        let eval = |s| dependencies(&parse_after(s).unwrap(), outcome);
        assert_eq!(eval("ok:1,any:2,any:1"), Dependency::Ready);
        assert!(matches!(eval("ok:1,any:3"), Dependency::Waiting(_)));
        for never in ["ok:3,ok:2", "any:9"] {
            assert!(matches!(eval(never), Dependency::Never(_)), "{never}");
        }
        assert!(parse_after("ok12").is_err() && parse_after("notok:1").is_err());
    }

    #[test]
    fn usage_halves_and_matches_a_numeric_integral() {
        let now = 30 * DAY;
        let (start, end) = (now - 9 * DAY, now - 2 * DAY);
        let step = 60;
        let sum: f64 = (start..end)
            .step_by(step)
            .map(|t| {
                let mid = t as f64 + step as f64 / 2.0;
                (-(now as f64 - mid) / HALF_LIFE_S as f64).exp2() * step as f64
            })
            .sum();
        let closed = decayed_usage(0.5, start, Some(end), now);
        assert!((closed - 0.5 * sum).abs() / closed < 1e-6);
        let later = decayed_usage(0.5, start, Some(end), now + HALF_LIFE_S);
        assert!((later - closed / 2.0).abs() < 1e-6);
        assert_eq!(card_hours(2.0, 0, None, 40 * DAY, 30), 2.0 * 30.0 * 24.0);
    }

    #[test]
    fn charges_the_dominant_reservation() {
        let cards = [24_000, 24_000];
        assert_eq!(charge_rate(&req(1, 1), &cards[..1], 2, 48, 256_000), 0.25);
        assert_eq!(charge_rate(&req(1, 36), &cards[..1], 2, 48, 256_000), 0.75);
        let whole = Request {
            exclusive: true,
            ..req(2, 1)
        };
        assert_eq!(charge_rate(&whole, &cards, 2, 48, 256_000), 1.0);
    }

    #[test]
    fn a_new_user_goes_ahead_of_a_heavy_one() {
        let heavy = score(1, 2, 100.0, 100.0, 0);
        let new = score(1, 2, 0.0, 100.0, 0);
        assert!(new.total > heavy.total);
        assert_eq!(score(1, 1, 0.0, 0.0, 0).fair, 1.0);
    }

    #[test]
    fn extreme_values_stay_finite() {
        let huge = Request {
            gpus: GpuSelect::Any(u32::MAX),
            vram_mib: u64::MAX,
            ram_mib: u64::MAX,
            cpus: u32::MAX,
            exclusive: false,
        };
        let mut used = Tally {
            jobs: u32::MAX,
            gpus: u32::MAX,
            cpus: u32::MAX,
            ram_mib: u64::MAX,
        };
        used.add(&huge);
        let q = Quota {
            max_gpus: Some(1),
            ..Quota::default()
        };
        assert!(quota_block(&q, used, &huge).is_some());
        for x in [
            charge_rate(&huge, &[u64::MAX, 0], 0, 0, 0),
            decayed_usage(1.0, 0, None, u64::MAX),
            card_hours(1.0, 0, Some(u64::MAX), u64::MAX, u32::MAX),
            score(u32::MAX, u64::MAX, f64::MAX, f64::MAX, u64::MAX).total,
            score(0, 0, 0.0, 0.0, 0).total,
        ] {
            assert!(x.is_finite(), "{x}");
        }
    }
}
