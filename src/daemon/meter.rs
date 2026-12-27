use super::*;
use crate::probe::Proc;
use crate::store::{Peak, Sample};

const EVERY: Duration = Duration::from_secs(60);
const FIRST: Duration = Duration::from_secs(2);
const NAMED: usize = 20;
pub const OTHER: &str = "Other programs";

#[derive(Debug, Clone, Default)]
pub struct Held {
    pub kind: &'static str,
    pub name: String,
    pub job: Option<store::Job>,
    pub vram: BTreeMap<u32, u64>,
    pub ram_mib: u64,
    pub cpu_milli: u64,
}

#[derive(Default)]
pub(super) struct Meter {
    last: Option<Instant>,
    cpu: HashMap<String, u64>,
    pub held: Vec<Held>,
    pub at: u64,
    peaks: BTreeMap<u64, Peak>,
}

impl Meter {
    #[cfg(test)]
    pub fn note(&mut self, id: u64, peak: Peak) {
        self.peaks.insert(id, peak);
    }

    pub fn due(&self) -> bool {
        let every = if self.at == 0 { FIRST } else { EVERY };
        self.last.is_none_or(|t| t.elapsed() >= every)
    }
}

impl Daemon {
    pub(super) fn note_peaks(&self, inner: &mut Inner, usage: &HashMap<String, Usage>) {
        let (jobs, meter) = (&inner.jobs, &mut inner.meter);
        for j in jobs.values().filter(|j| j.rec.state.holds()) {
            let (unit, peak) = (j.unit(), meter.peaks.entry(j.rec.id).or_default());
            let seen = usage.get(&unit).copied().unwrap_or_default();
            let vram = vram_of(&inner.snapshot, self.of_job(&unit)).values().sum();
            peak.vram_mib = peak.vram_mib.max(vram);
            peak.ram_mib = peak.ram_mib.max(seen.ram_mib);
            peak.cpu_ms = peak.cpu_ms.max(seen.cpu_ms);
        }
        let holds = |id: &u64| jobs.get(id).is_some_and(|j| j.rec.state.holds());
        if meter.due() || !meter.peaks.keys().all(holds) {
            let written = told(inner.store.set_peaks(&meter.peaks));
            meter.peaks.retain(|id, _| !written || holds(id));
        }
    }

    pub(super) async fn measure(&self, usage: &HashMap<String, Usage>) {
        if !self.lock().meter.due() {
            return;
        }
        let Ok(procs) = tokio::task::spawn_blocking(probe::processes).await else {
            return;
        };
        let graphics = probe::on_cards().await;
        let inner = &mut *self.lock();
        let (jobs, snap, meter) = (&inner.jobs, &inner.snapshot, &mut inner.meter);
        let seconds = meter
            .last
            .map_or(f64::INFINITY, |t| t.elapsed().as_secs_f64());
        let mut cpu = HashMap::new();
        let mut rate = |key: String, ms: u64| {
            let new = ms.saturating_sub(meter.cpu.get(&key).copied().unwrap_or(0));
            cpu.insert(key, ms);
            ((new as f64 / seconds) as u64).min(u64::from(snap.cpus) * 1000)
        };
        let mut held = Vec::new();
        let mut units = Vec::new();
        for j in jobs.values().filter(|j| j.rec.state.holds()) {
            let unit = j.unit();
            let seen = usage.get(&unit).copied().unwrap_or_default();
            let mut vram: BTreeMap<u32, u64> = j.rec.gpus.iter().map(|g| (*g, 0)).collect();
            vram.extend(vram_of(snap, self.of_job(&unit)));
            held.push(Held {
                kind: "job",
                name: j.rec.ask.name.clone(),
                job: Some(j.rec.clone()),
                vram,
                ram_mib: seen.ram_mib,
                cpu_milli: rate(unit.clone(), seen.cpu_ms),
            });
            units.push(unit);
        }
        for s in inner.servers.iter().filter(|s| s.active) {
            let Some(unit) = s.unit() else { continue };
            let seen = usage.get(unit).copied().unwrap_or_default();
            let own = (snap.processes.iter()).filter(|p| s.owns(&p.cgroup));
            let locked = own.map(|p| probe::locked_mib(p.pid)).max();
            held.push(Held {
                kind: "service",
                name: s.cfg.name.clone(),
                vram: vram_of(snap, |group| s.owns(group)),
                ram_mib: seen.ram_mib + locked.unwrap_or(0),
                cpu_milli: rate(unit.into(), seen.cpu_ms),
                job: None,
            });
        }
        let alien = |p: &&Proc| {
            let job = |unit: &String| system::in_group(&p.cgroup, unit, self.system);
            let server = |s: &Server| s.active && s.owns(&p.cgroup);
            !units.iter().any(job) && !inner.servers.iter().any(server)
        };
        let mut on_cards = BTreeMap::new();
        for p in &snap.processes {
            if let Some(card) = snap.gpus.iter().find(|c| c.uuid == p.uuid) {
                on_cards.insert((p.pid, card.index), p.used_mib);
            }
        }
        on_cards.extend(graphics);
        let mut outside: BTreeMap<&str, (Held, u64)> = BTreeMap::new();
        for p in procs.iter().filter(alien) {
            let (h, kib) = outside.entry(&p.name).or_default();
            *kib += p.ram_kib;
            h.cpu_milli += rate(format!("{} {}", p.pid, p.start), p.cpu_ms);
            for ((_, card), mib) in on_cards.range((p.pid, 0)..=(p.pid, u32::MAX)) {
                *h.vram.entry(*card).or_default() += mib;
            }
        }
        let named = outside.into_iter().map(|(name, (h, kib))| Held {
            kind: "outside",
            name: name.into(),
            ram_mib: kib / 1024,
            ..h
        });
        let mut named: Vec<Held> = named.collect();
        named.sort_by_key(|h| std::cmp::Reverse(h.weight()));
        let rest = named.split_off(named.len().min(NAMED));
        held.extend(named);
        held.push(Held {
            kind: "other",
            name: OTHER.into(),
            ram_mib: left(
                snap.ram_total_mib.saturating_sub(snap.ram_available_mib),
                held.iter().map(|h| h.ram_mib),
            ),
            cpu_milli: rest.iter().map(|h| h.cpu_milli).sum(),
            vram: (snap.gpus.iter())
                .map(|g| {
                    let used = g.total_mib.saturating_sub(g.free_mib);
                    let known = held.iter().filter_map(|h| h.vram.get(&g.index).copied());
                    (g.index, left(used, known))
                })
                .filter(|(_, mib)| *mib > 0)
                .collect(),
            job: None,
        });
        let first = meter.last.replace(Instant::now()).is_none();
        meter.cpu = cpu;
        if !first {
            (meter.at, meter.held) = (now(), held);
            let rows: Vec<Sample> = meter.held.iter().flat_map(Held::rows).collect();
            told(inner.store.sample(meter.at, &rows));
        }
    }

    pub fn held(&self) -> (u64, Vec<Held>) {
        let inner = self.lock();
        (inner.meter.at, inner.meter.held.clone())
    }

    pub fn samples(&self, since: u64, step: u64) -> Result<Vec<(u64, Sample)>> {
        Store::samples(&self.dir.join("vramd.db"), since, step)
    }

    pub fn peak(&self, id: u64) -> Option<Peak> {
        let inner = self.lock();
        let stored = inner.store.peak(id).ok().flatten();
        let seen = inner.meter.peaks.get(&id).copied();
        let (a, b) = (seen.or(stored)?, stored.unwrap_or_default());
        Some(Peak {
            vram_mib: a.vram_mib.max(b.vram_mib),
            ram_mib: a.ram_mib.max(b.ram_mib),
            cpu_ms: a.cpu_ms.max(b.cpu_ms),
        })
    }
}

fn told(result: Result<()>) -> bool {
    if let Err(e) = &result {
        eprintln!("vramd: cannot record what programs hold: {e:#}");
    }
    result.is_ok()
}

fn left(used: u64, known: impl Iterator<Item = u64>) -> u64 {
    used.saturating_sub(known.sum())
}

impl Held {
    fn weight(&self) -> u64 {
        self.ram_mib + self.vram.values().sum::<u64>() + self.cpu_milli
    }

    fn rows(&self) -> Vec<Sample> {
        let uid = self.job.as_ref().map_or(-1, |j| j.uid.into());
        let row = |what: String, n| (self.kind.into(), self.name.clone(), uid, what, n);
        let cards = self.vram.iter().map(|(g, mib)| row(g.to_string(), *mib));
        cards
            .chain([
                row("ram".into(), self.ram_mib),
                row("cpu".into(), self.cpu_milli),
            ])
            .collect()
    }
}
