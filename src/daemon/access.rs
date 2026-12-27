use std::process::Command;

use super::jobs::KEYS;
use super::*;
use crate::probe::GpuProcess;

fn random(source: &str) -> Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    let f = std::fs::File::open(source).and_then(|mut f| f.read_exact(&mut bytes));
    f.context("no randomness")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Debug, Clone, Copy)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
    pub pid: Option<i32>,
    pub admin: bool,
}

impl Caller {
    pub fn may(&self, owner: u32) -> bool {
        self.admin || self.uid == owner
    }
}

pub(crate) fn entry(database: &str, key: &str, field: usize) -> Option<String> {
    let line = ask(&["getent", database, "--", key]).ok()?;
    line.trim().split(':').nth(field).map(str::to_string)
}

pub fn user_name(uid: u32) -> String {
    static NAMES: std::sync::Mutex<BTreeMap<u32, (Instant, String)>> =
        std::sync::Mutex::new(BTreeMap::new());
    let fresh = |t: &Instant| t.elapsed() < Duration::from_secs(60);
    if let Some((_, name)) = NAMES.lock().unwrap().get(&uid).filter(|(t, _)| fresh(t)) {
        return name.clone();
    }
    let name = entry("passwd", &uid.to_string(), 0).filter(|n| !n.is_empty());
    let name = name.unwrap_or_else(|| uid.to_string());
    let mut names = NAMES.lock().unwrap();
    names.retain(|_, (t, _)| fresh(t));
    names.insert(uid, (Instant::now(), name.clone()));
    name
}

pub(super) fn nameless(user: &str) -> bool {
    user.parse::<u32>().is_ok()
}

fn ask(command: &[&str]) -> Result<String> {
    let out = Command::new("timeout").arg("10").args(command).output()?;
    let what = command.join(" ");
    // `id` also fails when one group has no name, but still lists them all.
    let listed = !out.stdout.is_empty() && out.status.code() != Some(124);
    anyhow::ensure!(out.status.success() || listed, "{what}: {}", out.status);
    Ok(String::from_utf8(out.stdout)?)
}

pub(super) fn groups(user: &str) -> Result<Vec<String>> {
    if nameless(user) {
        return Ok(Vec::new());
    }
    let names = ask(&["id", "-Gn", "--", user])?;
    Ok(names.split_whitespace().map(str::to_string).collect())
}

pub(super) fn limits(all: &config::LimitSet, user: &str) -> policy::Limits {
    let groups = groups(user).unwrap_or_else(|e| {
        eprintln!("vramd: no group limits for {user}: {e:#}");
        Vec::new()
    });
    all.resolve(user, &groups)
}

pub(super) fn group_id(name: &str) -> Result<Option<u32>> {
    if name.is_empty() {
        return Ok(None);
    }
    let gid = entry("group", name, 2).and_then(|g| g.parse().ok());
    Ok(Some(gid.with_context(|| format!("no group {name}"))?))
}

fn anonymous(job: status::Job) -> status::Job {
    status::Job {
        id: 0,
        user: String::new(),
        name: String::new(),
        kind: String::new(),
        class: String::new(),
        detail: String::new(),
        age_s: 0,
        log: None,
        estimated_start_at: None,
        ..job
    }
}

impl Daemon {
    pub fn caller(
        &self,
        uid: u32,
        gid: u32,
        pid: Option<i32>,
        groups: &[u32],
        fake: Option<u32>,
    ) -> Caller {
        if !self.system {
            let fake = fake.filter(|_| self.fake_users);
            return Caller {
                uid: fake.unwrap_or(self.uid),
                gid,
                pid,
                admin: fake.is_none_or(|u| u == 0),
            };
        }
        let in_group = |g| gid == g || groups.contains(&g);
        Caller {
            uid,
            gid,
            pid,
            admin: uid == 0 || self.config().daemon.admin_gid.is_some_and(in_group),
        }
    }

    pub fn status_for(&self, who: &Caller) -> Status {
        let inner = self.lock();
        let snap = &inner.snapshot;
        let mut error = inner.error.clone();
        let ended = match who.admin {
            true => inner.store.recent(HISTORY),
            false => inner.store.history(&Filter {
                uid: Some(who.uid),
                limit: HISTORY,
                ..Filter::default()
            }),
        };
        let mut jobs = BTreeMap::new();
        match ended {
            Ok(rows) => jobs.extend(rows.iter().map(|r| (r.id, self.entry(r)))),
            Err(e) => error = Some(format!("cannot read the history: {e:#}")),
        }
        let unbound = self.unbound.lock().expect("lock").clone();
        if let Some(addr) = unbound.first() {
            error.get_or_insert(format!(
                "another program holds {addr}, or this machine does not have that address"
            ));
        }
        let mut others = Vec::new();
        for (&id, j) in &inner.jobs {
            if who.may(j.rec.uid) {
                jobs.insert(id, self.entry(&j.rec));
            } else if j.rec.state.holds() {
                others.push(anonymous(self.entry(&j.rec)));
            }
        }
        if let Some(fault) = &inner.fault {
            error = Some(format!(
                "cannot write the database, so nothing new is accepted or started: {fault}"
            ));
        }
        others.extend(jobs.into_values());
        let services = inner
            .servers
            .iter()
            .map(|s| status::ServiceStatus {
                name: s.cfg.name.clone(),
                state: match unbound.contains(&s.cfg.listen) {
                    true => "unavailable".into(),
                    false => format!("{:?}", s.handle.state()).to_lowercase(),
                },
                gpus: s.cfg.gpus.clone(),
                vram_mib: s.cfg.vram,
                current_mib: if s.active { s.size(snap) } else { 0 },
                in_flight: s.handle.in_flight(),
                waiting: s.handle.waiting(),
                listen: match &s.cfg.remote_listen {
                    Some(remote) => format!("{}, {remote}", s.cfg.listen),
                    None => s.cfg.listen.clone(),
                },
                answers: s.handle.answers(),
                detail: if who.admin {
                    s.detail.clone()
                } else {
                    String::new()
                },
            })
            .collect();
        let reserved = inner
            .jobs
            .values()
            .filter(|j| j.rec.state.holds())
            .map(|j| j.rec.ask.request.cpus)
            .chain(
                inner
                    .servers
                    .iter()
                    .filter(|s| s.active)
                    .map(|s| s.cfg.cpus),
            )
            .fold(0, u32::saturating_add);
        let outside = self.outside(&inner).filter_map(|p| {
            let mine = who.admin || p.uid == Some(who.uid);
            Some(status::Outside {
                gpu: snap.gpus.iter().find(|g| g.uuid == p.uuid)?.index,
                used_mib: p.used_mib,
                name: mine.then(|| p.name.clone()),
                pid: mine.then_some(p.pid),
            })
        });
        Status {
            outside: outside.collect(),
            version: env!("CARGO_PKG_VERSION").into(),
            gpus: snap.gpus.clone(),
            ram_total_mib: snap.ram_total_mib,
            ram_available_mib: snap.ram_available_mib,
            cpus: snap.cpus,
            cpus_reserved: reserved,
            jobs: others,
            services,
            error,
            ended: inner.ended.clone(),
        }
    }

    fn outside<'a>(&'a self, inner: &'a Inner) -> impl Iterator<Item = &'a GpuProcess> {
        inner.snapshot.processes.iter().filter(|p| {
            let on = |g: &u32| {
                let card = inner.snapshot.gpus.iter().find(|c| c.index == *g);
                card.is_some_and(|c| c.uuid == p.uuid)
            };
            let job = |j: &Job| {
                let held = j.rec.ask.kind == Kind::Hold && Some(j.rec.uid) == p.uid;
                system::in_group(&p.cgroup, &j.unit(), self.system)
                    || held && j.rec.gpus.iter().any(on)
            };
            let service = |s: &Server| match s.unit() {
                Some(_) => s.owns(&p.cgroup),
                None => s.active && s.cfg.gpus.iter().any(on),
            };
            p.used_mib >= OUTSIDE_MIB
                && !inner.jobs.values().any(job)
                && !inner.servers.iter().any(service)
        })
    }

    pub fn status(&self) -> Status {
        self.status_for(&Caller {
            uid: u32::MAX,
            gid: u32::MAX,
            pid: None,
            admin: true,
        })
    }

    fn entry(&self, r: &store::Job) -> status::Job {
        let state = match r.state {
            State::Queued => "queued",
            State::Running => "running",
            State::Stopping => "stopping",
            State::Done => "done",
            _ => "failed",
        };
        let path = !self.system && r.ask.kind == Kind::Submit;
        status::Job {
            id: r.id,
            user: r.user.clone(),
            name: r.ask.name.clone(),
            kind: format!("{:?}", r.ask.kind).to_lowercase(),
            class: format!("{:?}", r.ask.class).to_lowercase(),
            state: state.into(),
            gpus: r.gpus.clone(),
            vram_mib: r.ask.request.vram_mib,
            ram_mib: r.ask.request.ram_mib,
            cpus: r.ask.request.cpus,
            detail: r.detail.clone(),
            age_s: now().saturating_sub(r.created),
            log: path.then(|| self.log_path(r.id, r.uid).display().to_string()),
            estimated_start_at: r.estimated_start_at(),
            parked: r.parked.is_some(),
        }
    }

    pub fn history(&self, who: &Caller, filter: Filter) -> Result<Vec<status::Past>> {
        let past = self.records(who, filter)?.into_iter().map(|r| {
            let mut job = self.entry(&r);
            job.state = format!("{:?}", r.state).to_lowercase();
            status::Past {
                job,
                uid: r.uid,
                created: r.created,
                started: r.started,
                ended: r.ended,
            }
        });
        Ok(past.collect())
    }

    pub fn records(&self, who: &Caller, mut filter: Filter) -> Result<Vec<store::Job>> {
        if !who.admin {
            filter.uid = Some(who.uid);
        }
        let inner = self.lock();
        let rows = inner.store.history(&filter)?;
        Ok(rows
            .into_iter()
            .map(|row| match inner.jobs.get(&row.id) {
                Some(j) => j.rec.clone(),
                None => row,
            })
            .collect())
    }

    pub fn new_key(&self, who: &Caller) -> Result<(i64, String)> {
        let key = format!("vk_{}", random("/dev/urandom")?);
        let hash = crate::gate::hash_key(&key);
        let mut inner = self.lock();
        if !who.admin && !inner.may_submit(who.uid) {
            bail!("making keys too fast: try again in a moment");
        }
        if inner.store.keys(Some(who.uid))?.len() >= KEYS {
            bail!("at most {KEYS} keys: revoke one first");
        }
        let id = inner.store.add_key(&hash, who.uid)?;
        drop(inner);
        self.keys.write().expect("lock").insert(hash, who.uid);
        Ok((id, key))
    }

    pub fn list_keys(&self, who: &Caller) -> Result<Vec<(i64, u32)>> {
        let keys = self.lock().store.keys((!who.admin).then_some(who.uid))?;
        Ok(keys.into_iter().map(|(id, uid, _)| (id, uid)).collect())
    }

    pub fn revoke_key(&self, who: &Caller, id: i64) -> Result<()> {
        let inner = self.lock();
        let revoked = inner
            .store
            .revoke_key(id, (!who.admin).then_some(who.uid))?;
        anyhow::ensure!(revoked, "no key {id}");
        *self.keys.write().expect("lock") = inner.store.hashes()?;
        Ok(())
    }

    pub fn backup(&self, who: &Caller, dest: &Path) -> Result<()> {
        if !who.admin {
            bail!("only an admin may do that");
        }
        if !dest.is_absolute() {
            bail!("the backup needs an absolute path");
        }
        Store::backup(&self.dir.join("vramd.db"), dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_without_a_name_does_not_hide_the_others() {
        let sh = |script| ask(&["sh", "-c", script]);
        assert_eq!(sh("echo dev 4242; exit 1").unwrap().trim(), "dev 4242");
        assert!(sh("exit 1").is_err());
        assert!(sh("echo dev; exit 124").is_err());
    }

    #[test]
    fn missing_randomness_is_an_error_not_a_panic() {
        assert!(random("/nonexistent").is_err());
        assert!(random("/dev/null").is_err());
        assert_eq!(random("/dev/urandom").unwrap().len(), 64);
    }
}
