//! Pure scheduling: no I/O, no clock. Given the host, the current holders and
//! the queue, decide who starts and who must make room.
//!
//! Waiters are served by class, priority, score, then arrival. A waiter
//! that cannot start makes a claim that everything behind it must respect, so
//! large or multi-card requests are not starved. All cards of a request are
//! granted together or not at all.
//!
//! When the holders in the way have a known end, the claim is a reservation
//! from that time on, and a later job may run first if it leaves the
//! reservation intact (conservative backfill). Otherwise the claim is strict.
//! All times are seconds from now.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{Class, GpuSelect, Request};
use crate::policy::{self, Quota, Tally};

/// A shrink asks for this much less than is needed, so that a server that
/// stops a little above what it was asked for still makes room. Strata moves
/// its cache in 512 MiB steps (326 MiB over measured on an RTX 4090).
pub const RESIZE_MARGIN_MIB: u64 = 512;

/// Reservations per pass. A waiter further back gets none, and claims nothing,
/// until the queue ahead of it has shortened.
const MAX_RESERVATIONS: usize = 64;

#[derive(Debug, Clone)]
pub struct Gpu {
    pub index: u32,
    pub total_mib: u64,
    /// Free memory as reported by the driver, so unmanaged processes count.
    pub free_mib: u64,
    /// False when the card cannot be read: it exists but takes nothing new.
    pub online: bool,
    /// Takes nothing new.
    pub drained: bool,
}

#[derive(Debug, Clone)]
pub struct Host {
    pub gpus: Vec<Gpu>,
    pub ram_total_mib: u64,
    pub ram_available_mib: u64,
    pub cpus: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Headroom {
    pub vram_mib: u64,
    pub ram_mib: u64,
    pub cpus: u32,
    /// Memory a card may already use and still count as free for a whole-card
    /// request (desktop, compositor).
    pub idle_mib: u64,
}

#[derive(Debug, Clone)]
pub struct Holder {
    pub id: u64,
    pub class: Class,
    pub req: Request,
    pub gpus: Vec<u32>,
    /// VRAM already allocated, per card. The rest of the request stays reserved.
    pub vram_used: BTreeMap<u32, u64>,
    pub ram_used_mib: u64,
    /// Can be asked to leave for a more important class.
    pub yields_to_higher: bool,
    /// Can be asked to leave for a less important class (an idle server).
    pub yields_to_lower: bool,
    /// Already asked to leave.
    pub leaving: bool,
    pub user: u32,
    pub array: Option<u64>,
    /// Time limit plus grace still to run. `None`: nobody knows.
    pub ends_s: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Waiter {
    pub id: u64,
    pub class: Class,
    pub priority: i32,
    pub seq: u64,
    pub req: Request,
    /// May ask holders to leave. A server nobody is asking for may not.
    pub may_preempt: bool,
    /// Fair-share and age; higher goes first.
    pub score: f64,
    /// Time limit plus grace. `None`: unlimited.
    pub time_s: Option<u64>,
    pub user: u32,
    pub quota: Quota,
    /// Array id and how many of its tasks may run at once.
    pub array: Option<(u64, u32)>,
    /// A reason decided elsewhere (dependency, card-hours) not to start.
    pub held: Option<String>,
}

/// A holder that can be made smaller and stay. Its `req.vram_mib` is what it
/// is charged now.
#[derive(Debug, Clone, Copy)]
pub struct Elastic {
    pub min_mib: u64,
    pub full_mib: u64,
    /// Size of a resize that is under way. All sizes are per card.
    pub pending: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Resize {
    pub holder: u64,
    pub vram_mib: u64,
    /// The most it may really use afterwards, or the resize failed.
    pub limit_mib: u64,
    /// The waiter it makes room for. `None`: grow back to full size.
    pub waiter: Option<u64>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// Holders to shrink or grow back.
    pub resize: Vec<Resize>,
    pub grants: Vec<(u64, Vec<u32>)>,
    /// Holders to ask to leave, each with the waiter it makes room for.
    pub preempt: Vec<(u64, u64)>,
    /// Why each remaining waiter is waiting.
    pub blocked: Vec<(u64, String)>,
    /// Seconds until a blocked waiter is expected to start, only where every
    /// end it waits for is known.
    pub eta_s: BTreeMap<u64, u64>,
    /// The blocked waiters that could not start even on an idle machine: they
    /// claim nothing of it.
    pub refused: BTreeSet<u64>,
}

/// The strict claims of blocked waiters ahead in the queue.
#[derive(Default, Clone)]
struct Claims {
    gpus: BTreeSet<u32>,
    ram_mib: u64,
    cpus: u32,
}

/// Everything a waiter has to fit around.
struct Plan<'a> {
    host: &'a Host,
    /// Running now, including what this pass has granted.
    held: Vec<Holder>,
    /// Reservations: when each starts, and what it will hold until `ends_s`.
    booked: Vec<(u64, Holder)>,
    claims: Claims,
    /// Some time limit is in play.
    timed: bool,
    elastic: BTreeMap<u64, Elastic>,
}

/// The machine and its holders at a time; valid while the plan and the departed
/// stay the same.
type Moments<'a> = BTreeMap<u64, (Host, Vec<&'a Holder>)>;

/// One pass. The holders named in `elastic` are shrunk rather than
/// stopped when that makes room, and grown back when no one wants their card.
pub fn schedule_elastic(
    host: &Host,
    room: &Headroom,
    holders: &[Holder],
    waiters: &[Waiter],
    elastic: &BTreeMap<u64, Elastic>,
) -> Decision {
    let mut out = Decision::default();
    let mut plan = Plan {
        host,
        held: holders.to_vec(),
        booked: Vec::new(),
        claims: Claims::default(),
        timed: holders.iter().any(|h| h.ends_s.is_some())
            || waiters.iter().any(|w| w.time_s.is_some()),
        elastic: elastic.clone(),
    };
    // Should have left by now: when it does is anyone's guess.
    let overdue = holders.iter().any(|h| h.ends_s == Some(0));
    // Cards a blocked waiter is after: nothing grows there.
    let mut wanted: BTreeSet<u32> = BTreeSet::new();
    // Waiters with a claim or reservation, which count towards their quota.
    let mut claiming: Vec<&Waiter> = Vec::new();

    let mut open = host.clone();
    open.gpus.retain(|g| !g.drained);
    let mut queue: Vec<&Waiter> = waiters.iter().collect();
    queue.sort_by(|a, b| {
        let key = |w: &Waiter| (w.class, std::cmp::Reverse(w.priority));
        key(a)
            .cmp(&key(b))
            .then(b.score.total_cmp(&a.score))
            .then((a.seq, a.id).cmp(&(b.seq, b.id)))
    });

    for w in queue {
        // A configured server's size is what it really takes; it has already
        // run with that, so no VRAM margin is added on top.
        let exact = Headroom {
            vram_mib: 0,
            ..room.clone()
        };
        let room = if w.class == Class::Service {
            &exact
        } else {
            room
        };
        let refused = never_fits(host, room, &w.req)
            .or_else(|| w.held.clone())
            .or_else(|| never_fits(&open, room, &w.req).map(|_| "waiting: a GPU is drained".into()))
            .or_else(|| over_limit(w, &plan.held, &mut claiming));
        if let Some(reason) = refused {
            out.refused.insert(w.id);
            out.blocked.push((w.id, reason));
            continue;
        }
        // Holders that are leaving still occupy their resources.
        let none = BTreeSet::new();
        if let Some(gpus) = plan.place(room, w, 0, &none, &mut Moments::new()) {
            plan.held.push(granted(w, &gpus, w.time_s));
            out.grants.push((w.id, gpus));
            continue;
        }
        // A server nobody is asking for does not keep another one small.
        if w.class != Class::Service || w.may_preempt {
            match &w.req.gpus {
                GpuSelect::None => {}
                GpuSelect::Pinned(ids) => wanted.extend(ids),
                GpuSelect::Any(_) => wanted.extend(host.gpus.iter().map(|g| g.index)),
            }
        }
        let shrunk = plan.shrink(room, w);
        let now: Vec<&Holder> = plan.held.iter().collect();
        let (reason, gpus) = if let Some((sizes, gpus)) = shrunk {
            for (holder, vram_mib, limit_mib) in sizes {
                if let Some(e) = plan.elastic.get_mut(&holder) {
                    e.pending = Some(vram_mib);
                }
                out.resize.retain(|r| r.holder != holder);
                out.resize.push(Resize {
                    holder,
                    vram_mib,
                    limit_mib,
                    waiter: Some(w.id),
                });
            }
            ("waiting for others to make room".to_string(), Some(gpus))
        } else if let Some((ids, gpus)) = plan.victims(room, w) {
            for h in plan.held.iter_mut().filter(|h| ids.contains(&h.id)) {
                if !h.leaving {
                    h.leaving = true;
                    out.preempt.push((h.id, w.id));
                }
            }
            ("waiting for others to make room".to_string(), Some(gpus))
        } else {
            let reason = shortage(&plan, room, &now, &w.req);
            // Past the limit, do not even look: it costs, and nothing is booked.
            let look = plan.booked.len() < MAX_RESERVATIONS;
            let strict = match look.then(|| plan.earliest(room, w)) {
                None => None,
                Some(Some((at, gpus))) => {
                    let ends = w.time_s.map(|t| at.saturating_add(t.max(1)));
                    plan.booked.push((at, granted(w, &gpus, ends)));
                    if !overdue {
                        out.eta_s.insert(w.id, at);
                    }
                    None
                }
                Some(None) => Some(likely_cards(host, room, &now, &w.req)),
            };
            (reason, strict)
        };
        claiming.push(w);
        if let Some(gpus) = gpus {
            plan.claims.gpus.extend(gpus);
            plan.claims.ram_mib = plan.claims.ram_mib.saturating_add(w.req.ram_mib);
            plan.claims.cpus = plan.claims.cpus.saturating_add(w.req.cpus);
        }
        out.blocked.push((w.id, reason));
    }
    // A later waiter may have had to stop what an earlier one would shrink.
    out.resize
        .retain(|r| !out.preempt.iter().any(|p| p.0 == r.holder));
    plan.grow(&wanted, &mut out);
    out
}

/// Array limit and quota, counting what the user holds and has claimed, so
/// that a later job cannot use up what an earlier one is waiting for. A job
/// over quota claims its part of it too.
fn over_limit<'a>(
    w: &'a Waiter,
    held: &[Holder],
    claiming: &mut Vec<&'a Waiter>,
) -> Option<String> {
    if let Some((array, limit)) = w.array {
        let tasks = held.iter().filter(|h| h.array == Some(array)).count()
            + claiming
                .iter()
                .filter(|c| c.array.is_some_and(|(a, _)| a == array))
                .count();
        if tasks >= limit as usize {
            return Some(format!("waiting: array limit of {limit} tasks"));
        }
    }
    let mut used = Tally::default();
    for h in held.iter().filter(|h| h.user == w.user) {
        used.add(&h.req);
    }
    for c in claiming.iter().filter(|c| c.user == w.user) {
        used.add(&c.req);
    }
    let why = policy::quota_block(&w.quota, used, &w.req)?;
    claiming.push(w);
    Some(why)
}

fn granted(w: &Waiter, gpus: &[u32], ends_s: Option<u64>) -> Holder {
    Holder {
        id: w.id,
        class: w.class,
        req: w.req.clone(),
        gpus: gpus.to_vec(),
        vram_used: BTreeMap::new(),
        ram_used_mib: 0,
        yields_to_higher: false,
        yields_to_lower: false,
        leaving: false,
        user: w.user,
        array: w.array.map(|(a, _)| a),
        ends_s,
    }
}

pub fn never_fits(host: &Host, room: &Headroom, req: &Request) -> Option<String> {
    let cards = |idx: &u32| host.gpus.iter().find(|g| g.index == *idx);
    let big_enough = |g: &Gpu| req.vram_mib.saturating_add(room.vram_mib) <= g.total_mib;
    let ok = match &req.gpus {
        GpuSelect::None => true,
        GpuSelect::Any(n) => host.gpus.iter().filter(|g| big_enough(g)).count() >= *n as usize,
        GpuSelect::Pinned(ids) => ids.iter().all(|i| cards(i).is_some_and(big_enough)),
    };
    if !ok {
        return Some("never fits: not enough cards of that size".into());
    }
    if req.ram_mib.saturating_add(room.ram_mib) > host.ram_total_mib {
        let (ask, has, room) = (req.ram_mib, host.ram_total_mib, room.ram_mib);
        return Some(format!(
            "never fits: more RAM than the machine has: {ask} MiB (--ram) of {has}, {room} kept free"
        ));
    }
    if req.cpus.saturating_add(room.cpus) > host.cpus {
        let (ask, has, room) = (req.cpus, host.cpus, room.cpus);
        return Some(format!(
            "never fits: more CPUs than the machine has: {ask} (--cpus) of {has}, {room} kept free"
        ));
    }
    None
}

fn vram_available(gpu: &Gpu, room: &Headroom, held: &[&Holder]) -> u64 {
    let (mut reserved, mut declared) = (room.vram_mib, room.vram_mib);
    for h in held.iter().filter(|h| h.gpus.contains(&gpu.index)) {
        let used = h.vram_used.get(&gpu.index).copied().unwrap_or(0);
        reserved = reserved.saturating_add(h.req.vram_mib.saturating_sub(used));
        declared = declared.saturating_add(h.req.vram_mib);
    }
    // Free memory and use are read one after the other: what was asked for
    // must fit on the card whatever they say.
    let unasked = gpu.total_mib.saturating_sub(declared);
    gpu.free_mib.saturating_sub(reserved).min(unasked)
}

fn ram_available(host: &Host, room: &Headroom, held: &[&Holder]) -> u64 {
    let (mut reserved, mut declared) = (room.ram_mib, room.ram_mib);
    for h in held {
        reserved = reserved.saturating_add(h.req.ram_mib.saturating_sub(h.ram_used_mib));
        declared = declared.saturating_add(h.req.ram_mib);
    }
    // As for VRAM: what was asked for must fit whatever the readings say.
    let unasked = host.ram_total_mib.saturating_sub(declared);
    host.ram_available_mib.saturating_sub(reserved).min(unasked)
}

fn cpus_available(host: &Host, room: &Headroom, held: &[&Holder]) -> u32 {
    let used = held
        .iter()
        .map(|h| h.req.cpus)
        .fold(room.cpus, u32::saturating_add);
    host.cpus.saturating_sub(used)
}

fn card_usable(gpu: &Gpu, room: &Headroom, held: &[&Holder], w: &Waiter) -> bool {
    if !gpu.online || gpu.drained {
        return false;
    }
    let req = &w.req;
    let mut on_card = held.iter().filter(|h| h.gpus.contains(&gpu.index));
    if req.exclusive {
        // A person may claim a card their own programs are already on. Anyone
        // else needs it to be really empty, whoever is using it.
        let empty = gpu.total_mib.saturating_sub(gpu.free_mib) <= room.idle_mib;
        return on_card.next().is_none() && (w.class == Class::Interactive || empty);
    }
    !on_card.any(|h| h.req.exclusive) && vram_available(gpu, room, held) >= req.vram_mib
}

impl Plan<'_> {
    /// The machine at `t`, without the holders in `gone`.
    fn moment(&self, t: u64, gone: &BTreeSet<u64>) -> (Host, Vec<&Holder>) {
        let mut host = self.host.clone();
        let mut held = Vec::new();
        for h in &self.held {
            // An overdue holder is still there now.
            if !gone.contains(&h.id) && h.ends_s.is_none_or(|end| end.max(1) > t) {
                held.push(h);
                continue;
            }
            for g in &mut host.gpus {
                let used = h.vram_used.get(&g.index).copied().unwrap_or(0);
                g.free_mib = g.free_mib.saturating_add(used).min(g.total_mib);
            }
            host.ram_available_mib = host
                .ram_available_mib
                .saturating_add(h.ram_used_mib)
                .min(host.ram_total_mib);
        }
        let booked = self.booked.iter();
        held.extend(
            booked
                .filter(|(at, h)| *at <= t && h.ends_s.is_none_or(|end| end > t))
                .map(|(_, h)| h),
        );
        (host, held)
    }

    /// Cards for `w` if it can start at `t` and run its whole time, best fit
    /// first.
    fn place<'a>(
        &'a self,
        room: &Headroom,
        w: &Waiter,
        t: u64,
        gone: &BTreeSet<u64>,
        moments: &mut Moments<'a>,
    ) -> Option<Vec<u32>> {
        let req = &w.req;
        let end = w.time_s.map_or(u64::MAX, |d| t.saturating_add(d.max(1)));
        let needed = policy::cards(req) as usize;
        let claims = &self.claims;
        // Use only grows when a reservation starts, so look at `t` and at
        // each later start. Most impossible times fail on the first look.
        let starts: BTreeSet<u64> = std::iter::once(t)
            .chain(self.booked.iter().map(|(at, _)| *at))
            .filter(|&at| at >= t && at < end)
            .collect();
        let mut fit: Vec<usize> = (0..self.host.gpus.len()).collect();
        fit.retain(|&i| !claims.gpus.contains(&self.host.gpus[i].index));
        for at in starts {
            let (host, held) = moments.entry(at).or_insert_with(|| self.moment(at, gone));
            // A request for nothing must not be refused because the host is
            // already over.
            if req.ram_mib > 0
                && req.ram_mib.saturating_add(claims.ram_mib) > ram_available(host, room, held)
            {
                return None;
            }
            if req.cpus > 0
                && req.cpus.saturating_add(claims.cpus) > cpus_available(host, room, held)
            {
                return None;
            }
            if req.gpus != GpuSelect::None {
                fit.retain(|&i| card_usable(&host.gpus[i], room, held, w));
                if fit.len() < needed {
                    return None;
                }
            }
        }
        let (first, held) = moments.get(&t)?;
        let mut fit: Vec<&Gpu> = fit.iter().map(|&i| &first.gpus[i]).collect();
        match &req.gpus {
            GpuSelect::None => Some(Vec::new()),
            GpuSelect::Pinned(ids) => ids
                .iter()
                .all(|i| fit.iter().any(|g| g.index == *i))
                .then(|| ids.clone()),
            GpuSelect::Any(n) => {
                if self.timed {
                    // An order that running jobs cannot change, so that a
                    // backfilled job never moves a reservation to other cards.
                    fit.sort_by_key(|g| (g.total_mib, g.index));
                } else if req.exclusive {
                    fit.sort_by_key(|g| (std::cmp::Reverse(g.free_mib), g.index));
                } else {
                    fit.sort_by_key(|g| (vram_available(g, room, held), g.index));
                }
                (fit.len() >= *n as usize).then(|| {
                    let mut ids: Vec<u32> = fit.iter().take(*n as usize).map(|g| g.index).collect();
                    ids.sort_unstable();
                    ids
                })
            }
        }
    }

    /// The first known time `w` fits, and the cards it would get. `None` when
    /// it depends on something with no known end.
    fn earliest(&self, room: &Headroom, w: &Waiter) -> Option<(u64, Vec<u32>)> {
        // The strict claims hold at all times: spare the search if they alone
        // rule it out.
        let (req, claims) = (&w.req, &self.claims);
        let cards = self.host.gpus.iter();
        let unclaimed = cards.filter(|g| !claims.gpus.contains(&g.index));
        if (req.ram_mib > 0 && req.ram_mib.saturating_add(claims.ram_mib) > self.host.ram_total_mib)
            || (req.cpus > 0 && req.cpus.saturating_add(claims.cpus) > self.host.cpus)
            || unclaimed.count() < policy::cards(req) as usize
        {
            return None;
        }
        // Room only appears when something ends.
        let times: BTreeSet<u64> = self
            .held
            .iter()
            .chain(self.booked.iter().map(|(_, h)| h))
            .filter_map(|h| h.ends_s.map(|end| end.max(1)))
            .collect();
        let (none, mut moments) = (BTreeSet::new(), Moments::new());
        times.into_iter().find_map(|t| {
            let gpus = self.place(room, w, t, &none, &mut moments)?;
            Some((t, gpus))
        })
    }

    /// Cards for `w` if it starts once the leaving holders have left and
    /// those in `sizes` have those sizes.
    fn place_resized(
        &self,
        room: &Headroom,
        w: &Waiter,
        sizes: &BTreeMap<u64, u64>,
    ) -> Option<Vec<u32>> {
        let (mut host, mut held) = (self.host.clone(), self.held.clone());
        for h in &mut held {
            let Some(&mib) = sizes.get(&h.id) else {
                continue;
            };
            for g in &mut host.gpus {
                if let Some(used) = h.vram_used.get_mut(&g.index) {
                    let freed = used.saturating_sub(mib);
                    *used -= freed;
                    g.free_mib = g.free_mib.saturating_add(freed).min(g.total_mib);
                }
            }
            h.req.vram_mib = mib;
        }
        let gone = held.iter().filter(|h| h.leaving).map(|h| h.id).collect();
        let plan = Plan {
            host: &host,
            held,
            booked: self.booked.clone(),
            claims: self.claims.clone(),
            elastic: BTreeMap::new(),
            ..*self
        };
        let gpus = plan.place(room, w, 0, &gone, &mut Moments::new());
        drop(plan);
        gpus
    }

    /// New sizes for elastic holders, no smaller than needed, that let `w`
    /// start, and its cards. No sizes: resizes under way will do.
    #[allow(clippy::type_complexity)]
    fn shrink(&self, room: &Headroom, w: &Waiter) -> Option<(Vec<(u64, u64, u64)>, Vec<u32>)> {
        if !w.may_preempt || self.elastic.is_empty() {
            return None;
        }
        let mut sizes = BTreeMap::new();
        // (holder, its size once resizes under way are done, its smallest)
        let mut candidates: Vec<(&Holder, u64, u64)> = Vec::new();
        for h in self.held.iter().filter(|h| !h.leaving) {
            let Some(e) = self.elastic.get(&h.id) else {
                continue;
            };
            if let Some(mib) = e.pending {
                sizes.insert(h.id, mib);
            }
            let size = e.pending.unwrap_or(h.req.vram_mib);
            if size > e.min_mib && may_shrink(h, w) {
                candidates.push((h, size, e.min_mib));
            }
        }
        if let Some(gpus) = self.place_resized(room, w, &sizes) {
            return (!sizes.is_empty()).then(|| (Vec::new(), gpus));
        }
        candidates.sort_by_key(|(h, ..)| (std::cmp::Reverse(h.class), h.id));
        sizes.extend(candidates.iter().map(|&(h, _, min)| (h.id, min)));
        let mut gpus = self.place_resized(room, w, &sizes)?;
        let mut changes = Vec::new();
        // Hand back what is not needed, to the most important first.
        for &(h, size, min) in candidates.iter().rev() {
            let (mut fits, mut high) = (min, size);
            while fits < high {
                let mid = high - (high - fits) / 2;
                sizes.insert(h.id, mid);
                match self.place_resized(room, w, &sizes) {
                    Some(g) => (fits, gpus) = (mid, g),
                    None => high = mid - 1,
                }
            }
            sizes.insert(h.id, fits);
            if fits < size {
                let ask = fits.saturating_sub(RESIZE_MARGIN_MIB).max(min);
                changes.push((h.id, ask, fits));
            }
        }
        Some((changes, gpus))
    }

    /// Full size again for shrunk holders, where it fits beside everything
    /// held and nobody is waiting for the card.
    fn grow(&mut self, wanted: &BTreeSet<u32>, out: &mut Decision) {
        for i in 0..self.held.len() {
            let h = &self.held[i];
            let Some(e) = self.elastic.get(&h.id) else {
                continue;
            };
            let (id, full) = (h.id, e.full_mib);
            let more = full.saturating_sub(h.req.vram_mib);
            if h.leaving || e.pending.is_some() || more == 0 {
                continue;
            }
            // As for a server that starts: no margin on top of its real size.
            let all: Vec<&Holder> = self.held.iter().collect();
            let fits = |g: &Gpu| {
                g.online && !g.drained && vram_available(g, &Headroom::default(), &all) >= more
            };
            let mut cards = self.host.gpus.iter().filter(|g| h.gpus.contains(&g.index));
            if cards.all(|g| !wanted.contains(&g.index) && fits(g)) {
                out.resize.push(Resize {
                    holder: id,
                    vram_mib: full,
                    limit_mib: full,
                    waiter: None,
                });
                // Spoken for, so that a second one does not count it too.
                self.held[i].req.vram_mib = full;
            }
        }
    }

    /// The smallest set of holders (least important first) whose leaving lets
    /// `w` start, and the cards it would get.
    fn victims(&self, room: &Headroom, w: &Waiter) -> Option<(BTreeSet<u64>, Vec<u32>)> {
        let mut candidates: Vec<&Holder> = self
            .held
            .iter()
            .filter(|h| h.leaving || may_evict(h, w))
            .collect();
        candidates.sort_by_key(|h| (!h.leaving, std::cmp::Reverse(h.class), h.id));

        let try_without = |gone: &BTreeSet<u64>| self.place(room, w, 0, gone, &mut Moments::new());
        let mut gone = BTreeSet::new();
        let mut found = None;
        for h in &candidates {
            gone.insert(h.id);
            if let Some(gpus) = try_without(&gone) {
                found = Some(gpus);
                break;
            }
        }
        let mut gpus = found?;
        // Drop victims that turned out not to be needed.
        for h in candidates.iter().filter(|h| !h.leaving) {
            if gone.remove(&h.id) {
                match try_without(&gone) {
                    Some(g) => gpus = g,
                    None => {
                        gone.insert(h.id);
                    }
                }
            }
        }
        Some((gone, gpus))
    }
}

fn may_evict(h: &Holder, w: &Waiter) -> bool {
    if !w.may_preempt {
        false
    } else if w.class == Class::Service {
        // Servers only take over from idle servers, never from jobs.
        h.class == Class::Service && h.yields_to_lower
    } else if w.class < h.class {
        h.yields_to_higher
    } else if w.class > h.class {
        h.yields_to_lower
    } else {
        false
    }
}

/// It keeps running, so unlike for a stop it need not be idle for a batch job.
fn may_shrink(h: &Holder, w: &Waiter) -> bool {
    may_evict(h, w) || w.may_preempt && w.class > h.class && h.yields_to_higher
}

/// Cards to keep free for a waiter that must wait for holders to finish.
fn likely_cards(host: &Host, room: &Headroom, held: &[&Holder], req: &Request) -> Vec<u32> {
    match &req.gpus {
        GpuSelect::None => Vec::new(),
        GpuSelect::Pinned(ids) => ids.clone(),
        GpuSelect::Any(n) => {
            let mut all: Vec<&Gpu> = host
                .gpus
                .iter()
                .filter(|g| !g.drained && req.vram_mib.saturating_add(room.vram_mib) <= g.total_mib)
                .collect();
            all.sort_by_key(|g| (std::cmp::Reverse(vram_available(g, room, held)), g.index));
            all.iter().take(*n as usize).map(|g| g.index).collect()
        }
    }
}

fn shortage(plan: &Plan, room: &Headroom, held: &[&Holder], req: &Request) -> String {
    let (host, claims) = (plan.host, &plan.claims);
    let offline = |g: &Gpu| !g.online;
    let unreadable = match &req.gpus {
        GpuSelect::None => false,
        GpuSelect::Pinned(ids) => host
            .gpus
            .iter()
            .any(|g| offline(g) && ids.contains(&g.index)),
        GpuSelect::Any(n) => host.gpus.iter().filter(|g| g.online).count() < *n as usize,
    };
    if req.ram_mib > 0
        && req.ram_mib.saturating_add(claims.ram_mib) > ram_available(host, room, held)
    {
        "waiting for RAM".into()
    } else if req.cpus > 0
        && req.cpus.saturating_add(claims.cpus) > cpus_available(host, room, held)
    {
        "waiting for CPUs".into()
    } else if unreadable {
        "waiting: a GPU cannot be read".into()
    } else if req.gpus == GpuSelect::None || !claims.gpus.is_empty() || !plan.booked.is_empty() {
        "waiting behind an earlier request".into()
    } else {
        "waiting for GPU memory".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> Host {
        Host {
            gpus: (0..2)
                .map(|index| Gpu {
                    index,
                    total_mib: 24_000,
                    free_mib: 24_000,
                    online: true,
                    drained: false,
                })
                .collect(),
            ram_total_mib: 256_000,
            ram_available_mib: 200_000,
            cpus: 48,
        }
    }

    fn req(gpus: GpuSelect, vram_mib: u64) -> Request {
        Request {
            gpus,
            vram_mib,
            ram_mib: 1_000,
            cpus: 4,
            exclusive: false,
        }
    }

    fn waiter(id: u64, class: Class, req: Request) -> Waiter {
        Waiter {
            id,
            class,
            priority: 0,
            seq: id,
            req,
            may_preempt: true,
            score: 0.0,
            time_s: None,
            user: 0,
            quota: Quota::default(),
            array: None,
            held: None,
        }
    }

    fn llm(idle: bool) -> Holder {
        Holder {
            id: 100,
            class: Class::Service,
            req: req(GpuSelect::Pinned(vec![0]), 23_000),
            gpus: vec![0],
            vram_used: BTreeMap::from([(0, 23_000)]),
            ram_used_mib: 1_000,
            yields_to_higher: true,
            yields_to_lower: idle,
            leaving: false,
            user: 0,
            array: None,
            ends_s: None,
        }
    }

    fn with_llm() -> Host {
        let mut h = host();
        h.gpus[0].free_mib = 1_000;
        h
    }

    fn schedule(h: &Host, room: &Headroom, held: &[Holder], w: &[Waiter]) -> Decision {
        schedule_elastic(h, room, held, w, &BTreeMap::new())
    }

    fn run(h: &Host, holders: &[Holder], waiters: &[Waiter]) -> Decision {
        schedule(h, &Headroom::default(), holders, waiters)
    }

    #[test]
    fn uses_the_free_card_before_touching_the_llm() {
        let d = run(
            &with_llm(),
            &[llm(true)],
            &[waiter(1, Class::Batch, req(GpuSelect::Any(1), 8_000))],
        );
        assert_eq!(d.grants, vec![(1, vec![1])]);
        assert!(d.preempt.is_empty());
    }

    #[test]
    fn idle_llm_yields_to_batch_busy_llm_does_not() {
        let w = [waiter(
            1,
            Class::Batch,
            req(GpuSelect::Pinned(vec![0]), 8_000),
        )];
        assert_eq!(run(&with_llm(), &[llm(true)], &w).preempt, vec![(100, 1)]);
        let busy = run(&with_llm(), &[llm(false)], &w);
        assert!(busy.preempt.is_empty() && busy.grants.is_empty());
    }

    #[test]
    fn interactive_evicts_a_busy_llm() {
        let mut r = req(GpuSelect::Pinned(vec![0]), 0);
        r.exclusive = true;
        let d = run(
            &with_llm(),
            &[llm(false)],
            &[waiter(1, Class::Interactive, r)],
        );
        assert_eq!(d.preempt, vec![(100, 1)]);
        assert!(d.grants.is_empty(), "not granted until the server has left");
    }

    #[test]
    fn leaving_holder_is_not_asked_twice_and_nobody_else_is() {
        let mut h = llm(true);
        h.leaving = true;
        let d = run(
            &with_llm(),
            &[h],
            &[waiter(
                1,
                Class::Batch,
                req(GpuSelect::Pinned(vec![0]), 8_000),
            )],
        );
        assert!(d.preempt.is_empty() && d.grants.is_empty());
    }

    fn elastic(pending: Option<u64>) -> BTreeMap<u64, Elastic> {
        let e = Elastic {
            min_mib: 6_000,
            full_mib: 23_000,
            pending,
        };
        BTreeMap::from([(100, e)])
    }

    fn job(vram: u64) -> [Waiter; 1] {
        [waiter(
            1,
            Class::Batch,
            req(GpuSelect::Pinned(vec![0]), vram),
        )]
    }

    fn resizes(d: &Decision) -> Vec<(u64, u64, Option<u64>)> {
        d.resize
            .iter()
            .map(|r| (r.holder, r.vram_mib, r.waiter))
            .collect()
    }

    #[test]
    fn an_elastic_server_shrinks_no_further_than_needed() {
        let run = |h: &Holder, w: &[Waiter], e| {
            schedule_elastic(
                &with_llm(),
                &Headroom::default(),
                std::slice::from_ref(h),
                w,
                &e,
            )
        };
        let d = run(&llm(true), &job(8_000), elastic(None));
        // 1000 free and 8000 asked: 7000 off 23000, and the margin.
        let ask = 16_000 - RESIZE_MARGIN_MIB;
        assert_eq!(resizes(&d), vec![(100, ask, Some(1))]);
        assert!(d.preempt.is_empty() && d.grants.is_empty());
        // Under way: not asked again, and not stopped either.
        let d = run(&llm(true), &job(8_000), elastic(Some(ask)));
        assert!(d.resize.is_empty() && d.preempt.is_empty() && d.grants.is_empty());
        assert_eq!(d.blocked[0].1, "waiting for others to make room");
        // Needs the floor and a bit less: asks for the floor, accepts no more.
        let d = run(&llm(true), &job(17_900), elastic(None));
        assert_eq!((resizes(&d)[0].1, d.resize[0].limit_mib), (6_000, 6_100));
        // Too big even at the smallest size: stop.
        let d = run(&llm(true), &job(20_000), elastic(None));
        assert_eq!((d.resize.len(), d.preempt), (0, vec![(100, 1)]));
        // In use: a batch job may still shrink it, but not stop it.
        let d = run(&llm(false), &job(8_000), elastic(None));
        assert_eq!(resizes(&d), vec![(100, ask, Some(1))]);
        let d = run(&llm(false), &job(20_000), elastic(None));
        assert!(d.resize.is_empty() && d.preempt.is_empty());
        assert_eq!(d.blocked[0].1, "waiting for GPU memory");
    }

    #[test]
    fn a_shrunk_server_grows_back_only_when_nobody_wants_its_card() {
        let mut small = llm(true);
        small.req.vram_mib = 6_000;
        small.vram_used = BTreeMap::from([(0, 6_000)]);
        let mut h = host();
        h.gpus[0].free_mib = 18_000;
        let run = |h: &Host, w: &[Waiter]| {
            let held = std::slice::from_ref(&small);
            schedule_elastic(h, &Headroom::default(), held, w, &elastic(None))
        };
        assert_eq!(resizes(&run(&h, &[])), vec![(100, 23_000, None)]);
        // A job that now fits is granted, and the server stays small.
        let d = run(&h, &job(8_000));
        assert_eq!((d.grants.len(), d.resize.len()), (1, 0));
        // So is a resident server without requests; one that does not fit does
        // not keep this one small for nothing.
        let idle = |mib| {
            let card = GpuSelect::Pinned(vec![0]);
            let mut w = waiter(1, Class::Service, req(card, mib));
            w.may_preempt = false;
            run(&h, &[w])
        };
        let (fits, too_big) = (idle(17_000), idle(20_000));
        assert_eq!((fits.grants.len(), fits.resize.len()), (1, 0));
        assert_eq!((too_big.grants.len(), too_big.resize.len()), (0, 1));
        // Someone else is in the way.
        h.gpus[0].free_mib = 10_000;
        assert!(run(&h, &[]).resize.is_empty());
    }

    #[test]
    fn an_elastic_server_on_two_cards_is_planned_on_both() {
        let two = |mib| {
            let mut h = llm(true);
            (h.gpus, h.req.gpus) = (vec![0, 1], GpuSelect::Pinned(vec![0, 1]));
            h.req.vram_mib = mib;
            h.vram_used = BTreeMap::from([(0, mib), (1, mib)]);
            h
        };
        let on = |free: [u64; 2]| {
            let mut h = host();
            (h.gpus[0].free_mib, h.gpus[1].free_mib) = (free[0], free[1]);
            h
        };
        let run = |h: &Host, held: &[Holder], w: &[Waiter]| {
            schedule_elastic(h, &Headroom::default(), held, w, &elastic(None))
        };
        let want = |card, vram| {
            let r = req(GpuSelect::Pinned(vec![card]), vram);
            [waiter(1, Class::Batch, r)]
        };
        // A job on either card; the fuller card decides how far for one on both.
        let full = on([1_000, 500]);
        let ask = |mib| vec![(100, mib - RESIZE_MARGIN_MIB, Some(1))];
        assert_eq!(
            resizes(&run(&full, &[two(23_000)], &want(0, 8_000))),
            ask(16_000)
        );
        assert_eq!(
            resizes(&run(&full, &[two(23_000)], &want(1, 8_000))),
            ask(15_500)
        );
        let both = [waiter(1, Class::Batch, req(GpuSelect::Any(2), 8_000))];
        assert_eq!(resizes(&run(&full, &[two(23_000)], &both)), ask(15_500));
        // Back to full size only with room on both, and with both to be had.
        let small = [two(6_000)];
        assert_eq!(
            resizes(&run(&on([18_000, 17_000]), &small, &[])),
            vec![(100, 23_000, None)]
        );
        for free in [[18_000, 16_000], [16_000, 18_000]] {
            assert!(run(&on(free), &small, &[]).resize.is_empty(), "{free:?}");
        }
        for card in 0..2 {
            let mut h = on([18_000, 18_000]);
            h.gpus[card].drained = true;
            assert!(run(&h, &small, &[]).resize.is_empty());
        }
    }

    #[test]
    fn unmanaged_processes_count() {
        let mut h = host();
        h.gpus.iter_mut().for_each(|g| g.free_mib = 4_000);
        let d = run(
            &h,
            &[],
            &[waiter(1, Class::Batch, req(GpuSelect::Any(1), 8_000))],
        );
        assert!(d.grants.is_empty());
    }

    #[test]
    fn declared_vram_is_reserved_before_it_is_allocated() {
        let w = [
            waiter(1, Class::Batch, req(GpuSelect::Pinned(vec![0]), 16_000)),
            waiter(2, Class::Batch, req(GpuSelect::Pinned(vec![0]), 16_000)),
        ];
        assert_eq!(run(&host(), &[], &w).grants, vec![(1, vec![0])]);
    }

    #[test]
    fn two_cards_are_all_or_nothing_and_not_starved() {
        let d = run(
            &with_llm(),
            &[llm(false)],
            &[
                waiter(1, Class::Batch, req(GpuSelect::Any(2), 20_000)),
                waiter(2, Class::Batch, req(GpuSelect::Any(1), 1_000)),
            ],
        );
        assert!(d.grants.is_empty(), "{d:?}");
    }

    #[test]
    fn ram_and_cpu_gate_admission() {
        let mut big_ram = req(GpuSelect::Any(1), 1_000);
        big_ram.ram_mib = 210_000;
        let d = run(&host(), &[], &[waiter(1, Class::Batch, big_ram)]);
        assert_eq!(d.blocked[0].1, "waiting for RAM");
        let mut many = req(GpuSelect::None, 0);
        many.cpus = 40;
        let d = run(
            &host(),
            &[],
            &[
                waiter(1, Class::Batch, many.clone()),
                waiter(2, Class::Batch, many),
            ],
        );
        assert_eq!(d.grants.len(), 1);
    }

    #[test]
    fn declared_ram_is_never_handed_out_twice() {
        // Nothing says what the server really holds, so all of it counts as used.
        let mut server = llm(false);
        (server.req.ram_mib, server.ram_used_mib) = (100_000, 100_000);
        let (mut h, mut big) = (host(), req(GpuSelect::None, 0));
        h.ram_available_mib = h.ram_total_mib - 10_000;
        big.ram_mib = h.ram_total_mib - 99_000;
        let d = run(&h, &[server], &[waiter(1, Class::Batch, big)]);
        assert_eq!(d.blocked[0].1, "waiting for RAM");
    }

    #[test]
    fn whole_card_requests_avoid_cards_others_are_using() {
        let mut h = host();
        h.gpus[0].free_mib = 500;
        let mut r = req(GpuSelect::Any(1), 0);
        r.exclusive = true;
        let d = run(&h, &[], &[waiter(1, Class::Batch, r.clone())]);
        assert_eq!(d.grants, vec![(1, vec![1])]);
        r.gpus = GpuSelect::Pinned(vec![0]);
        assert!(run(&h, &[], &[waiter(1, Class::Batch, r.clone())])
            .grants
            .is_empty());
        assert_eq!(
            run(&h, &[], &[waiter(1, Class::Interactive, r)])
                .grants
                .len(),
            1
        );
    }

    #[test]
    fn a_server_never_evicts_a_job_but_takes_over_from_an_idle_server() {
        let mut job = llm(true);
        job.class = Class::Batch;
        job.yields_to_lower = false;
        let want = req(GpuSelect::Pinned(vec![0]), 20_000);
        let w = waiter(1, Class::Service, want.clone());
        assert!(run(&with_llm(), &[job], std::slice::from_ref(&w))
            .preempt
            .is_empty());
        assert_eq!(
            run(&with_llm(), &[llm(true)], std::slice::from_ref(&w)).preempt,
            vec![(100, 1)]
        );
        let unwanted = Waiter {
            may_preempt: false,
            ..w
        };
        assert!(run(&with_llm(), &[llm(true)], &[unwanted])
            .preempt
            .is_empty());
    }

    #[test]
    fn a_server_that_fills_its_card_can_come_back() {
        let mut h = host();
        h.gpus[0].free_mib = 23_900;
        let room = Headroom {
            vram_mib: 512,
            ..Headroom::default()
        };
        let want = req(GpuSelect::Pinned(vec![0]), 23_552);
        let server = waiter(1, Class::Service, want.clone());
        assert_eq!(schedule(&h, &room, &[], &[server]).grants.len(), 1);
        let job = waiter(1, Class::Batch, want);
        assert!(schedule(&h, &room, &[], &[job]).grants.is_empty());
    }

    #[test]
    fn absurd_sizes_neither_panic_nor_wrap() {
        let mut huge = req(GpuSelect::Any(1), u64::MAX);
        huge.ram_mib = u64::MAX - 100;
        huge.cpus = u32::MAX;
        let room = Headroom {
            vram_mib: 512,
            ram_mib: 4_000,
            cpus: 2,
            idle_mib: 0,
        };
        let w = [
            waiter(1, Class::Batch, huge),
            waiter(2, Class::Batch, req(GpuSelect::Any(1), 1_000)),
        ];
        let d = schedule(&host(), &room, &[], &w);
        assert!(d.blocked[0].1.starts_with("never fits"), "{d:?}");
        assert_eq!(d.grants.len(), 1);
    }

    #[test]
    fn an_unreadable_card_takes_nothing_new() {
        let mut h = host();
        h.gpus[0].online = false;
        let mut whole = req(GpuSelect::Pinned(vec![0]), 0);
        whole.exclusive = true;
        let d = run(&h, &[], &[waiter(1, Class::Interactive, whole)]);
        assert_eq!(d.blocked[0].1, "waiting: a GPU cannot be read");
    }

    #[test]
    fn impossible_requests_block_nobody() {
        let d = run(
            &host(),
            &[],
            &[
                waiter(1, Class::Batch, req(GpuSelect::Any(1), 50_000)),
                waiter(2, Class::Batch, req(GpuSelect::Any(1), 1_000)),
            ],
        );
        assert_eq!(d.grants.len(), 1);
        assert!(d.blocked[0].1.starts_with("never fits"));
    }

    #[test]
    fn a_start_is_estimated_only_from_known_ends() {
        // Both cards are full: card 0 until 100 s, card 1 with no end.
        let mut h = host();
        h.gpus[0].free_mib = 1_000;
        h.gpus[1].free_mib = 1_000;
        let holder = |id, card: u32, ends_s| Holder {
            id,
            class: Class::Batch,
            gpus: vec![card],
            vram_used: BTreeMap::from([(card, 23_000)]),
            yields_to_higher: false,
            yields_to_lower: false,
            ends_s,
            ..llm(false)
        };
        let held = [holder(100, 0, Some(100)), holder(101, 1, None)];
        let on = |id, gpus| waiter(id, Class::Batch, req(gpus, 8_000));
        let any = |id| on(id, GpuSelect::Any(1));
        let d = run(&h, &held, &[any(1), on(2, GpuSelect::Pinned(vec![1]))]);
        assert_eq!(d.eta_s, BTreeMap::from([(1, 100)]), "{d:?}");

        // Behind a reservation: after it ends, or unknown if it never does.
        let whole = |id, time_s| Waiter {
            time_s,
            ..on(id, GpuSelect::Pinned(vec![0]))
        };
        let mut long = whole(1, Some(50));
        long.req.vram_mib = 23_000;
        let d = run(&h, &held, &[long.clone(), whole(2, None), any(3)]);
        assert_eq!((d.eta_s[&1], d.eta_s[&2]), (100, 150), "{d:?}");
        long.time_s = None;
        let d = run(&h, &held, &[long, whole(2, None)]);
        assert_eq!(d.eta_s, BTreeMap::from([(1, 100)]), "{d:?}");

        // Nobody knows when one leaves that should have left already.
        let stuck = [holder(100, 0, Some(0)), holder(101, 1, Some(50))];
        assert!(run(&h, &stuck, &[any(1)]).eta_s.is_empty());

        // Held back by something else: no guess.
        let mut dependent = any(1);
        dependent.held = Some("dependency".into());
        let mut over = any(2);
        over.quota.max_gpus = Some(0);
        let mut task = any(3);
        task.array = Some((1, 0));
        let d = run(&h, &held, &[dependent, over, task]);
        assert!(d.eta_s.is_empty(), "{d:?}");
        h.gpus[0].drained = true;
        let d = run(&h, &held, &[on(1, GpuSelect::Pinned(vec![0])), any(2)]);
        assert!(d.eta_s.is_empty(), "{d:?}");
    }
}
