//! Pure scheduling: no I/O, no clock. Given the host, the current holders and
//! the queue, decide who starts and who must make room.
//!
//! Waiters are served by class, then priority, then arrival. A waiter that
//! cannot start keeps its cards, RAM and CPUs away from everything behind it,
//! so large or multi-card requests are not starved. All cards of a request are
//! granted together or not at all.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{Class, GpuSelect, Request};

#[derive(Debug, Clone)]
pub struct Gpu {
    pub index: u32,
    pub total_mib: u64,
    /// Free memory as reported by the driver, so unmanaged processes count.
    pub free_mib: u64,
    /// False when the card cannot be read: it exists but takes nothing new.
    pub online: bool,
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
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Decision {
    pub grants: Vec<(u64, Vec<u32>)>,
    /// Holders to ask to leave, each with the waiter it makes room for.
    pub preempt: Vec<(u64, u64)>,
    /// Why each remaining waiter is waiting.
    pub blocked: Vec<(u64, String)>,
}

/// What blocked waiters ahead in the queue have claimed.
#[derive(Default)]
struct Claims {
    gpus: BTreeSet<u32>,
    ram_mib: u64,
    cpus: u32,
}

pub fn schedule(host: &Host, room: &Headroom, holders: &[Holder], waiters: &[Waiter]) -> Decision {
    let mut out = Decision::default();
    let mut held: Vec<Holder> = holders.to_vec();
    let mut claims = Claims::default();

    let mut queue: Vec<&Waiter> = waiters.iter().collect();
    queue.sort_by_key(|w| (w.class, std::cmp::Reverse(w.priority), w.seq));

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
        if let Some(reason) = never_fits(host, room, &w.req) {
            out.blocked.push((w.id, reason));
            continue;
        }
        // Holders that are leaving still occupy their resources.
        if let Some(gpus) = place(host, room, &held, &claims, w) {
            held.push(granted(w, &gpus));
            out.grants.push((w.id, gpus));
            continue;
        }
        let victims = victims(host, room, &held, &claims, w);
        let (reason, gpus) = match victims {
            Some((ids, gpus)) => {
                for h in held.iter_mut().filter(|h| ids.contains(&h.id)) {
                    if !h.leaving {
                        h.leaving = true;
                        out.preempt.push((h.id, w.id));
                    }
                }
                ("waiting for others to make room".to_string(), gpus)
            }
            None => (
                shortage(host, room, &held, &claims, &w.req),
                likely_cards(host, room, &held, &w.req),
            ),
        };
        claims.gpus.extend(gpus);
        claims.ram_mib = claims.ram_mib.saturating_add(w.req.ram_mib);
        claims.cpus = claims.cpus.saturating_add(w.req.cpus);
        out.blocked.push((w.id, reason));
    }
    out
}

fn granted(w: &Waiter, gpus: &[u32]) -> Holder {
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
        return Some("never fits: more RAM than the machine has".into());
    }
    if req.cpus.saturating_add(room.cpus) > host.cpus {
        return Some("never fits: more CPUs than the machine has".into());
    }
    None
}

fn vram_available(gpu: &Gpu, room: &Headroom, held: &[Holder]) -> u64 {
    let reserved = held
        .iter()
        .filter(|h| h.gpus.contains(&gpu.index))
        .map(|h| {
            let used = h.vram_used.get(&gpu.index).copied().unwrap_or(0);
            h.req.vram_mib.saturating_sub(used)
        })
        .fold(room.vram_mib, u64::saturating_add);
    gpu.free_mib.saturating_sub(reserved)
}

fn ram_available(host: &Host, room: &Headroom, held: &[Holder]) -> u64 {
    let reserved = held
        .iter()
        .map(|h| h.req.ram_mib.saturating_sub(h.ram_used_mib))
        .fold(room.ram_mib, u64::saturating_add);
    host.ram_available_mib.saturating_sub(reserved)
}

fn cpus_available(host: &Host, room: &Headroom, held: &[Holder]) -> u32 {
    let used = held
        .iter()
        .map(|h| h.req.cpus)
        .fold(room.cpus, u32::saturating_add);
    host.cpus.saturating_sub(used)
}

fn card_usable(gpu: &Gpu, room: &Headroom, held: &[Holder], w: &Waiter) -> bool {
    if !gpu.online {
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

/// Cards for a request that can start now, best fit first.
fn place(
    host: &Host,
    room: &Headroom,
    held: &[Holder],
    claims: &Claims,
    w: &Waiter,
) -> Option<Vec<u32>> {
    let req = &w.req;
    // A request for nothing must not be refused because the host is already over.
    if req.ram_mib > 0
        && req.ram_mib.saturating_add(claims.ram_mib) > ram_available(host, room, held)
    {
        return None;
    }
    if req.cpus > 0 && req.cpus.saturating_add(claims.cpus) > cpus_available(host, room, held) {
        return None;
    }
    let usable = |g: &&Gpu| !claims.gpus.contains(&g.index) && card_usable(g, room, held, w);
    match &req.gpus {
        GpuSelect::None => Some(Vec::new()),
        GpuSelect::Pinned(ids) => ids
            .iter()
            .all(|i| host.gpus.iter().filter(usable).any(|g| g.index == *i))
            .then(|| ids.clone()),
        GpuSelect::Any(n) => {
            let mut fit: Vec<&Gpu> = host.gpus.iter().filter(usable).collect();
            if req.exclusive {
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

/// The host and holders as they will be once `gone` have left.
fn without(host: &Host, held: &[Holder], gone: &BTreeSet<u64>) -> (Host, Vec<Holder>) {
    let mut host = host.clone();
    let mut rest = Vec::new();
    for h in held {
        if !gone.contains(&h.id) {
            rest.push(h.clone());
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
    (host, rest)
}

/// The smallest set of holders (least important first) whose leaving lets `w`
/// start, and the cards it would get.
fn victims(
    host: &Host,
    room: &Headroom,
    held: &[Holder],
    claims: &Claims,
    w: &Waiter,
) -> Option<(BTreeSet<u64>, Vec<u32>)> {
    let mut candidates: Vec<&Holder> = held
        .iter()
        .filter(|h| h.leaving || may_evict(h, w))
        .collect();
    candidates.sort_by_key(|h| (!h.leaving, std::cmp::Reverse(h.class), h.id));

    let try_without = |gone: &BTreeSet<u64>| {
        let (host, rest) = without(host, held, gone);
        place(&host, room, &rest, claims, w)
    };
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

/// Cards to keep free for a waiter that must wait for holders to finish.
fn likely_cards(host: &Host, room: &Headroom, held: &[Holder], req: &Request) -> Vec<u32> {
    match &req.gpus {
        GpuSelect::None => Vec::new(),
        GpuSelect::Pinned(ids) => ids.clone(),
        GpuSelect::Any(n) => {
            let mut all: Vec<&Gpu> = host
                .gpus
                .iter()
                .filter(|g| req.vram_mib.saturating_add(room.vram_mib) <= g.total_mib)
                .collect();
            all.sort_by_key(|g| (std::cmp::Reverse(vram_available(g, room, held)), g.index));
            all.iter().take(*n as usize).map(|g| g.index).collect()
        }
    }
}

fn shortage(
    host: &Host,
    room: &Headroom,
    held: &[Holder],
    claims: &Claims,
    req: &Request,
) -> String {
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
    } else if !claims.gpus.is_empty() {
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
        }
    }

    fn with_llm() -> Host {
        let mut h = host();
        h.gpus[0].free_mib = 1_000;
        h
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
}
