//! Properties of the pure scheduler and policy, over simulated time.

use std::collections::BTreeMap;

use vramd::model::{Class, GpuSelect, Request};
use vramd::policy::{self, Quota};
use vramd::sched::{schedule_elastic, Decision, Elastic, Gpu, Headroom, Holder, Host, Waiter};

const CARD: u64 = 24_000;
const RAM: u64 = 100_000;
const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;

fn schedule(h: &Host, room: &Headroom, held: &[Holder], w: &[Waiter]) -> Decision {
    schedule_elastic(h, room, held, w, &BTreeMap::new())
}

/// xorshift64*: seeded, so a failure names its case.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % n
    }
}

fn host(cards: u32) -> Host {
    Host {
        gpus: (0..cards)
            .map(|index| Gpu {
                index,
                total_mib: CARD,
                free_mib: CARD,
                online: true,
                drained: false,
            })
            .collect(),
        ram_total_mib: RAM,
        ram_available_mib: RAM,
        cpus: 32,
    }
}

fn waiter(id: u64, gpus: GpuSelect, vram_mib: u64, time_s: Option<u64>) -> Waiter {
    Waiter {
        id,
        class: Class::Batch,
        priority: 0,
        seq: id,
        req: Request {
            gpus,
            vram_mib,
            ram_mib: 1_000,
            cpus: 1,
            exclusive: false,
        },
        may_preempt: true,
        score: 0.0,
        time_s,
        user: 0,
        quota: Quota::default(),
        array: None,
        held: None,
    }
}

fn holder(w: &Waiter, gpus: Vec<u32>, ends_s: Option<u64>) -> Holder {
    Holder {
        id: w.id,
        class: w.class,
        req: w.req.clone(),
        gpus,
        vram_used: BTreeMap::new(),
        ram_used_mib: 0,
        yields_to_higher: false,
        yields_to_lower: false,
        leaving: false,
        user: w.user,
        array: w.array.map(|a| a.0),
        ends_s,
    }
}

fn random_waiter(rng: &mut Rng, id: u64, cards: u32) -> Waiter {
    let gpus = match rng.below(6) {
        0 => GpuSelect::None,
        1 => GpuSelect::Pinned(vec![rng.below(cards.into()) as u32]),
        2 => GpuSelect::Any(2),
        _ => GpuSelect::Any(1),
    };
    let time = (rng.below(12) != 0).then(|| 1 + rng.below(20));
    let vram = 4_000 + rng.below(5) * 5_000;
    let mut w = waiter(id, gpus, vram, time);
    w.req.exclusive = w.req.gpus != GpuSelect::None && rng.below(6) == 0;
    w.req.ram_mib = 1_000 + rng.below(8) * 8_000;
    w.req.cpus = 1 + rng.below(6) as u32 * 4;
    w.priority = -(rng.below(3) as i32);
    w.score = rng.below(4) as f64;
    w
}

/// The scheduler's order.
fn rank(queue: &mut [Waiter]) {
    queue.sort_by(|a, b| {
        (a.class, -a.priority)
            .cmp(&(b.class, -b.priority))
            .then(b.score.total_cmp(&a.score))
            .then((a.seq, a.id).cmp(&(b.seq, b.id)))
    });
}

fn assert_no_double_booking(host: &Host, held: &[Holder]) {
    for g in &host.gpus {
        let on: Vec<_> = held.iter().filter(|h| h.gpus.contains(&g.index)).collect();
        let vram: u64 = on.iter().map(|h| h.req.vram_mib).sum();
        assert!(vram <= g.total_mib, "VRAM overbooked: {on:?}");
        assert!(
            on.len() <= 1 || on.iter().all(|h| !h.req.exclusive),
            "exclusive card shared: {on:?}"
        );
    }
    assert!(held.iter().map(|h| h.req.ram_mib).sum::<u64>() <= host.ram_total_mib);
    assert!(held.iter().map(|h| h.req.cpus).sum::<u32>() <= host.cpus);
}

/// Run a static queue to the end with every job taking exactly its limit.
/// Returns when each job started.
fn simulate(host: &Host, running: &[Holder], queue: &[Waiter]) -> BTreeMap<u64, u64> {
    let mut queue = queue.to_vec();
    // (holder, absolute end)
    let mut held: Vec<(Holder, Option<u64>)> =
        running.iter().map(|h| (h.clone(), h.ends_s)).collect();
    let mut starts = BTreeMap::new();
    let mut now = 0;
    loop {
        let holders: Vec<Holder> = held
            .iter()
            .map(|(h, end)| Holder {
                ends_s: end.map(|e| e - now),
                ..h.clone()
            })
            .collect();
        for (id, gpus) in schedule(host, &Headroom::default(), &holders, &queue).grants {
            let i = queue.iter().position(|w| w.id == id).unwrap();
            let w = queue.remove(i);
            let end = w.time_s.map(|t| now + t);
            held.push((holder(&w, gpus, end), end));
            starts.insert(id, now);
        }
        let all: Vec<Holder> = held.iter().map(|h| h.0.clone()).collect();
        assert_no_double_booking(host, &all);
        let Some(next) = held.iter().filter_map(|h| h.1).min() else {
            return starts;
        };
        now = next;
        held.retain(|h| h.1 != Some(now));
    }
}

#[test]
fn lower_ranked_jobs_never_delay_a_start() {
    for seed in 0..4_000 {
        let mut rng = Rng::new(seed);
        let cards = 1 + rng.below(3) as u32;
        let host = host(cards);
        let mut running = Vec::new();
        for card in 0..cards {
            if rng.below(2) == 0 {
                let gpus = GpuSelect::Pinned(vec![card]);
                let w = waiter(
                    1_000 + u64::from(card),
                    gpus,
                    4_000 + rng.below(20_000),
                    None,
                );
                let end = (rng.below(8) != 0).then(|| 1 + rng.below(20));
                running.push(holder(&w, vec![card], end));
            }
        }
        let mut queue: Vec<Waiter> = (0..2 + rng.below(14))
            .map(|id| {
                let mut w = random_waiter(&mut rng, id, cards);
                // A two-card request on one card never fits.
                if cards == 1 && w.req.gpus == GpuSelect::Any(2) {
                    w.req.gpus = GpuSelect::Any(1);
                }
                // One owner under a quota. Only with every job needing a
                // card: what a quota holds back reserves nothing of the
                // machine, so others may delay it.
                if seed % 2 == 0 {
                    w.quota.max_gpus = Some(2);
                    if w.req.gpus == GpuSelect::None {
                        w.req.gpus = GpuSelect::Any(1);
                    }
                }
                w
            })
            .collect();
        rank(&mut queue);
        let full = simulate(&host, &running, &queue);
        for (k, w) in queue.iter().enumerate() {
            let alone = simulate(&host, &running, &queue[..=k]);
            if let Some(&without) = alone.get(&w.id) {
                let with = full.get(&w.id);
                assert!(
                    with.is_some_and(|&s| s <= without),
                    "seed {seed}: job {} starts at {with:?}, not {without}\n{running:#?}\n{queue:#?}",
                    w.id
                );
            }
        }
    }
}

#[test]
fn preemption_and_random_holders_never_overbook() {
    for seed in 0..4_000 {
        let mut rng = Rng::new(seed);
        let host = host(2);
        let mut running: Vec<Holder> = Vec::new();
        let mut queue = Vec::new();
        for id in 0..12 {
            let mut w = random_waiter(&mut rng, id, 2);
            w.class = [Class::Interactive, Class::Batch][rng.below(2) as usize];
            queue.push(w);
        }
        for _ in 0..3 {
            let d = schedule(&host, &Headroom::default(), &running, &queue);
            for (id, gpus) in d.grants {
                let i = queue.iter().position(|w| w.id == id).unwrap();
                let w = queue.remove(i);
                let mut h = holder(&w, gpus, w.time_s);
                h.yields_to_higher = rng.below(2) == 0;
                running.push(h);
            }
            assert_no_double_booking(&host, &running);
            for h in &mut running {
                h.leaving |= d.preempt.iter().any(|p| p.0 == h.id);
            }
            if !running.is_empty() {
                running.remove(rng.below(running.len() as u64) as usize);
            }
        }
    }
}

#[test]
fn shrinking_and_growing_never_overbook() {
    // By the number of cards of the server.
    let (mut shrinks, mut grows) = ([0; 3], [0; 3]);
    for seed in 0..4_000 {
        let mut rng = Rng::new(seed);
        let host = host(2);
        let mut elastic = BTreeMap::new();
        let mut running: Vec<Holder> = Vec::new();
        // A server on each card, or one on both.
        let servers = [vec![vec![0], vec![1]], vec![vec![0, 1]]];
        for cards in &servers[rng.below(2) as usize] {
            let vram = 12_000 + rng.below(3) * 6_000;
            let gpus = GpuSelect::Pinned(cards.clone());
            let mut w = waiter(1_000 + u64::from(cards[0]), gpus, vram, None);
            w.class = Class::Service;
            let mut h = holder(&w, cards.clone(), None);
            h.yields_to_higher = rng.below(4) != 0;
            h.yields_to_lower = rng.below(2) == 0;
            let e = Elastic {
                min_mib: 4_000 + rng.below(3) * 2_000,
                full_mib: vram,
                pending: None,
            };
            elastic.insert(h.id, e);
            running.push(h);
        }
        let mut queue: Vec<Waiter> = (0..6).map(|id| random_waiter(&mut rng, id, 2)).collect();
        for _ in 0..16 {
            let d = schedule_elastic(&host, &Headroom::default(), &running, &queue, &elastic);
            for (id, gpus) in d.grants {
                let i = queue.iter().position(|w| w.id == id).unwrap();
                let w = queue.remove(i);
                running.push(holder(&w, gpus, w.time_s));
            }
            for h in &mut running {
                h.leaving |= d.preempt.iter().any(|p| p.0 == h.id);
            }
            for r in &d.resize {
                let e = elastic[&r.holder];
                let h = running.iter_mut().find(|h| h.id == r.holder).unwrap();
                assert!(!h.leaving && r.vram_mib >= e.min_mib, "seed {seed}: {r:?}");
                if r.waiter.is_some() {
                    assert!(r.vram_mib < h.req.vram_mib, "seed {seed}: {r:?}");
                    assert!(h.yields_to_higher || h.yields_to_lower);
                    shrinks[h.gpus.len()] += 1;
                } else {
                    assert_eq!(r.vram_mib, e.full_mib);
                    grows[h.gpus.len()] += 1;
                }
                h.req.vram_mib = r.vram_mib;
            }
            assert_no_double_booking(&host, &running);
            // No flapping: with the sizes applied, nothing is resized back.
            let next = schedule_elastic(&host, &Headroom::default(), &running, &queue, &elastic);
            for r in &next.resize {
                let before = d.resize.iter().find(|b| b.holder == r.holder);
                let reversed = before.is_some_and(|b| b.waiter.is_some() != r.waiter.is_some());
                assert!(!reversed, "seed {seed}: {before:?} then {r:?}");
            }
            // A job ends.
            let jobs: Vec<usize> = (0..running.len())
                .filter(|&i| running[i].id < 1_000 || running[i].leaving)
                .collect();
            if !jobs.is_empty() && rng.below(3) != 0 {
                let gone = running.remove(jobs[rng.below(jobs.len() as u64) as usize]);
                elastic.remove(&gone.id);
            }
        }
    }
    for n in 1..=2 {
        assert!(shrinks[n] > 100 && grows[n] > 20, "{shrinks:?} {grows:?}");
    }
}

#[test]
fn a_short_job_fills_the_gap_before_a_two_card_job() {
    let one = |id, time| waiter(id, GpuSelect::Any(1), 20_000, time);
    let running = [holder(&one(9, None), vec![0], Some(100))];
    let two = waiter(1, GpuSelect::Any(2), 20_000, Some(50));
    let queue = [two.clone(), one(2, Some(101)), one(3, Some(100))];
    let d = schedule(&host(2), &Headroom::default(), &running, &queue);
    assert_eq!(d.grants, vec![(3, vec![1])]);
    // With an unknown end, as in v1, nothing may pass.
    let unknown = [holder(&one(9, None), vec![0], None)];
    let d = schedule(&host(2), &Headroom::default(), &unknown, &queue);
    assert!(d.grants.is_empty(), "{d:?}");
}

#[test]
fn a_reservation_counts_the_reservations_ahead_of_it() {
    // Counting only running jobs, job 2 would seem to start on card 0 at 10,
    // leaving card 1 to job 3. It really starts on card 1 at 50.
    let pinned = |id, card, vram, time| waiter(id, GpuSelect::Pinned(vec![card]), vram, Some(time));
    let running = [
        holder(&pinned(8, 0, CARD, 10), vec![0], Some(10)),
        holder(&pinned(9, 1, 12_000, 50), vec![1], Some(50)),
    ];
    let queue = [
        pinned(1, 0, CARD, 100),
        waiter(2, GpuSelect::Any(1), CARD, Some(10)),
        pinned(3, 1, 12_000, 500),
    ];
    let d = schedule(&host(2), &Headroom::default(), &running, &queue);
    assert!(d.grants.is_empty(), "{d:?}");
}

#[test]
fn quotas_and_array_limits_block_without_claiming() {
    let one = |id, user| {
        let mut w = waiter(id, GpuSelect::Any(1), CARD, None);
        w.user = user;
        w.quota.max_gpus = Some(1);
        w
    };
    let mut queue: Vec<Waiter> = (1..=500).map(|id| one(id, 1)).collect();
    queue.push(one(501, 2));
    let d = schedule(&host(2), &Headroom::default(), &[], &queue);
    assert_eq!(d.grants, vec![(1, vec![0]), (501, vec![1])]);
    assert_eq!(d.blocked[0].1, "waiting: at your limit of 1 cards");

    let task = |id| {
        let mut w = waiter(id, GpuSelect::Any(1), 1_000, None);
        w.array = Some((7, 2));
        w
    };
    let mut held = task(4);
    held.held = Some("waiting for job 3".into());
    held.req.vram_mib = CARD;
    let queue = [held, task(1), task(2), task(3)];
    let d = schedule(&host(2), &Headroom::default(), &[], &queue);
    assert_eq!(d.grants.len(), 2, "{d:?}");
    assert_eq!(d.blocked[0].1, "waiting: array limit of 2 tasks");
}

#[test]
fn a_drained_card_takes_nothing_new_and_claims_nothing() {
    let mut h = host(2);
    h.gpus[0].drained = true;
    let queue = [
        waiter(1, GpuSelect::Pinned(vec![0]), 1_000, None),
        waiter(2, GpuSelect::Any(2), 1_000, Some(5)),
        waiter(3, GpuSelect::Any(1), 1_000, None),
    ];
    let d = schedule(&h, &Headroom::default(), &[], &queue);
    assert_eq!(d.grants, vec![(3, vec![1])]);
    assert!(d.blocked.iter().all(|b| b.1 == "waiting: a GPU is drained"));
}

#[test]
fn extreme_times_do_not_overflow() {
    let max = |id| waiter(id, GpuSelect::Any(2), CARD, Some(u64::MAX));
    let running = [holder(&max(9), vec![0], Some(u64::MAX - 1))];
    let queue = [max(1), max(2), max(3)];
    let d = schedule(&host(2), &Headroom::default(), &running, &queue);
    assert!(d.grants.is_empty(), "{d:?}");
}

#[derive(Clone)]
struct User {
    share: u32,
    /// Longest job, in hours.
    longest: u64,
    /// Card-seconds received.
    got: u64,
    spans: Vec<(u64, u64)>,
}

/// Two weeks on two cards with every user always having work queued.
/// Returns each user's part of the card time.
fn two_weeks(seed: u64, users: &[(u32, u64)]) -> Vec<f64> {
    let mut rng = Rng::new(seed);
    let host = host(2);
    let mut users: Vec<User> = users
        .iter()
        .map(|&(share, longest)| User {
            share,
            longest,
            got: 0,
            spans: Vec::new(),
        })
        .collect();
    let mut id = 0;
    let mut job = |rng: &mut Rng, user: usize, longest: u64, now: u64| {
        id += 1;
        let time = (1 + rng.below(longest)) * HOUR;
        let mut w = waiter(id, GpuSelect::Any(1), CARD, Some(time));
        w.user = user as u32;
        (w, now)
    };
    // Enough queued per user to fill both cards.
    let mut queue: Vec<(Waiter, u64)> = (0..users.len() * 2)
        .map(|i| i % users.len())
        .map(|u| job(&mut rng, u, users[u].longest, 0))
        .collect();
    let mut held: Vec<(Holder, u64)> = Vec::new();
    let mut now = 0;
    while now < 14 * DAY {
        let usage: Vec<f64> = users
            .iter()
            .map(|u| {
                let spans = u.spans.iter();
                spans
                    .map(|&(s, e)| policy::decayed_usage(0.5, s, Some(e), now))
                    .sum()
            })
            .collect();
        let total: f64 = usage.iter().sum();
        let shares = users.iter().map(|u| u64::from(u.share)).sum();
        for (w, since) in &mut queue {
            let u = w.user as usize;
            w.score = policy::score(users[u].share, shares, usage[u], total, now - *since).total;
        }
        let waiters: Vec<Waiter> = queue.iter().map(|q| q.0.clone()).collect();
        let holders: Vec<Holder> = held
            .iter()
            .map(|(h, end)| Holder {
                ends_s: Some(end - now),
                ..h.clone()
            })
            .collect();
        let grants = schedule(&host, &Headroom::default(), &holders, &waiters).grants;
        let again = !grants.is_empty();
        for (id, gpus) in grants {
            let i = queue.iter().position(|q| q.0.id == id).unwrap();
            let (w, _) = queue.remove(i);
            let (u, end) = (w.user as usize, now + w.time_s.unwrap());
            users[u].got += end.min(14 * DAY) - now;
            users[u].spans.push((now, end));
            held.push((holder(&w, gpus, None), end));
            queue.push(job(&mut rng, u, users[u].longest, now));
        }
        // Scores have moved; look again before time does.
        if !again {
            now = held.iter().map(|h| h.1).min().expect("something runs");
            held.retain(|h| h.1 > now);
        }
    }
    let total: u64 = users.iter().map(|u| u.got).sum();
    users.iter().map(|u| u.got as f64 / total as f64).collect()
}

#[test]
fn two_weeks_of_load_follow_the_shares() {
    for seed in 0..20 {
        for shares in [[1, 1], [2, 1]] {
            // One user submits short jobs and the other long ones.
            let got = two_weeks(seed, &[(shares[0], 3), (shares[1], 6)]);
            for (got, share) in got.iter().zip(shares) {
                let target = f64::from(share) / f64::from(shares[0] + shares[1]);
                assert!(
                    (got - target).abs() <= 0.05 * target,
                    "seed {seed} shares {shares:?}: {got} for {target}"
                );
            }
        }
    }
}

#[test]
fn nobody_starves() {
    // Many light users and one with a tiny share all keep being served.
    let got = two_weeks(1, &[(20, 4), (10, 4), (10, 4), (1, 4)]);
    assert!(got.iter().all(|&g| g > 0.01), "{got:?}");

    // A two-card job among an endless stream of better-scored one-card jobs.
    let mut queue = vec![waiter(1, GpuSelect::Any(2), CARD, Some(10))];
    let mut held: Vec<(Holder, u64)> = Vec::new();
    for now in 0..200 {
        let mut next = waiter(10 + now, GpuSelect::Any(1), CARD, Some(7));
        next.seq = 0;
        if now > 1 {
            queue[0].score = 1.0;
        }
        queue.push(next);
        held.retain(|h| h.1 > now);
        let holders: Vec<Holder> = held
            .iter()
            .map(|(h, end)| Holder {
                ends_s: Some(end - now),
                ..h.clone()
            })
            .collect();
        for (id, gpus) in schedule(&host(2), &Headroom::default(), &holders, &queue).grants {
            if id == 1 {
                assert!(now <= 10, "started at {now}");
                return;
            }
            let i = queue.iter().position(|w| w.id == id).unwrap();
            let w = queue.remove(i);
            held.push((holder(&w, gpus, None), now + w.time_s.unwrap()));
        }
    }
    panic!("the two-card job never started");
}

#[test]
fn small_jobs_do_not_starve_their_owners_big_one() {
    // One card of the two allowed is busy; an endless line of one-card jobs
    // follows a two-card job.
    let job = |id, cards| {
        let mut w = waiter(id, GpuSelect::Any(cards), 20_000, Some(10));
        w.quota.max_gpus = Some(2);
        w
    };
    let running = [holder(&job(9, 1), vec![0], Some(5))];
    let queue = [job(1, 2), job(2, 1), job(3, 1)];
    let d = schedule(&host(2), &Headroom::default(), &running, &queue);
    assert!(d.grants.is_empty(), "{d:?}");
}

#[test]
fn a_long_queue_holds_back_only_what_it_wants() {
    let pinned = |id| waiter(id, GpuSelect::Pinned(vec![0]), CARD, Some(100));
    let running = [holder(&pinned(900), vec![0], Some(1_000))];
    for queued in [64, 65, 500] {
        let mut queue: Vec<Waiter> = (1..=queued).map(pinned).collect();
        queue.push(waiter(901, GpuSelect::None, 0, Some(5)));
        queue.push(waiter(902, GpuSelect::Pinned(vec![1]), CARD, None));
        let d = schedule(&host(2), &Headroom::default(), &running, &queue);
        assert_eq!(d.grants, vec![(901, vec![]), (902, vec![1])], "{queued}");
    }
}

#[test]
fn a_thousand_queued_jobs_schedule_quickly() {
    let mut worst = std::time::Duration::ZERO;
    for seed in 0..50 {
        let mut rng = Rng::new(seed);
        let mut host = host(8);
        (host.cpus, host.ram_total_mib, host.ram_available_mib) = (256, 1 << 20, 1 << 20);
        let running: Vec<Holder> = (0..64)
            .map(|i| {
                let gpus = GpuSelect::Any(1);
                let w = waiter(10_000 + i, gpus, 2_000, None);
                holder(&w, vec![(i % 8) as u32], Some(1 + rng.below(1_000)))
            })
            .collect();
        let queue: Vec<Waiter> = (0..1_000)
            .map(|id| {
                let mut w = random_waiter(&mut rng, id, 8);
                w.user = rng.below(20) as u32;
                if seed % 2 == 0 {
                    w.quota.max_gpus = Some(4);
                }
                if seed % 5 == 0 {
                    w.time_s = None;
                }
                w
            })
            .collect();
        let start = std::time::Instant::now();
        schedule(&host, &Headroom::default(), &running, &queue);
        worst = worst.max(start.elapsed());
    }
    println!("worst pass over 1000 jobs: {worst:?}");
    if !cfg!(debug_assertions) {
        assert!(worst.as_millis() < 50, "{worst:?}");
    }
}

#[test]
fn measurements_taken_apart_cannot_overcommit_a_card() {
    // nvidia-smi is asked for free memory first and for processes second. A job
    // that allocates between the two shows free = 24000 AND used = 20000.
    let a = waiter(1, GpuSelect::Pinned(vec![0]), 20_000, None);
    let mut h = holder(&a, vec![0], None);
    h.vram_used = BTreeMap::from([(0, 20_000)]);
    let b = waiter(2, GpuSelect::Pinned(vec![0]), 20_000, None);
    let d = schedule(&host(1), &Headroom::default(), &[h], &[b]);
    assert!(d.grants.is_empty(), "40000 MiB promised on 24000: {d:?}");
}
