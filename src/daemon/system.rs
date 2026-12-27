use std::io::{Read, Seek};

use super::*;
use crate::helper::{Grant, UnitKind, LOG_DIR};
use crate::runner::unreachable;

pub const CHUNK: u32 = 1 << 16;

const DEVICES_EVERY: Duration = Duration::from_secs(5);
const REAP_RETRY: Duration = Duration::from_secs(60);

pub(super) fn log_file(system: bool, dir: &Path, id: u64, uid: u32) -> PathBuf {
    match system {
        true => Path::new(LOG_DIR).join(format!("{id}.{uid}.log")),
        false => dir.join(format!("jobs/{id}.log")),
    }
}

pub(super) fn in_unit(pid: i32, unit: &str) -> bool {
    probe::cgroup_of(pid as u32) == format!("/vramd.slice/{unit}")
}

pub(super) fn in_group(cgroup: &str, unit: &str, system: bool) -> bool {
    if !system {
        return cgroup.split('/').any(|part| part == unit);
    }
    let rest = cgroup
        .strip_prefix("/vramd.slice/")
        .and_then(|r| r.strip_prefix(unit));
    rest.is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

impl Daemon {
    pub(super) fn of_job<'a>(&self, unit: &'a str) -> impl Fn(&str) -> bool + 'a {
        let system = self.system;
        move |group| in_group(group, unit, system)
    }
}

pub(super) fn group_of<'a>(cgroup: &'a str, unit: &str) -> Option<&'a str> {
    let mut parts = cgroup.split('/');
    parts.find(|part| *part == unit)?;
    let below: usize = parts.map(|part| part.len() + 1).sum();
    Some(&cgroup[..cgroup.len() - below])
}

pub(super) fn granted(rec: &store::Job, unit: String, adopted: bool) -> Event {
    Event::Granted(crate::proto::Grant {
        unit,
        gpus: rec.gpus.clone(),
        env: grant_env(rec),
        limits: rec.limits.clone(),
        adopted,
    })
}

pub(super) fn grant_env(rec: &store::Job) -> Vec<(String, String)> {
    let list: Vec<String> = rec.gpus.iter().map(u32::to_string).collect();
    let mut env = vec![
        ("VRAMD_JOB_ID".into(), rec.id.to_string()),
        ("VRAMD_GPUS".into(), list.join(",")),
        ("CUDA_VISIBLE_DEVICES".into(), rec.gpu_uuids.join(",")),
    ];
    if let Some(a) = rec.array {
        env.push(("VRAMD_ARRAY_ID".into(), a.id.to_string()));
        env.push(("VRAMD_ARRAY_INDEX".into(), a.index.to_string()));
    }
    env
}

pub(super) fn lease_cards<'a>(
    leases: impl Iterator<Item = (u32, &'a [String])>,
) -> BTreeMap<String, Vec<u32>> {
    let mut cards: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for (uid, uuids) in leases {
        for uuid in uuids {
            cards.entry(uuid.clone()).or_default().insert(uid);
        }
    }
    let users = |(card, uids): (String, BTreeSet<u32>)| (card, uids.into_iter().collect());
    cards.into_iter().map(users).collect()
}

impl Daemon {
    pub(super) async fn sync_devices(&self) -> bool {
        let mut last = self.devices.lock().await;
        let cards = {
            let inner = self.lock();
            let held = inner.jobs.values().filter(|j| j.rec.state.holds());
            lease_cards(held.map(|j| (j.rec.uid, &j.rec.gpu_uuids[..])))
        };
        if matches!(&*last, Some((old, at)) if *old == cards && at.elapsed() < DEVICES_EVERY) {
            return true;
        }
        *last = None;
        let done = self.runner.devices(cards.clone()).await;
        self.lock().no_access = done.as_ref().err().map(|e| format!("card access: {e:#}"));
        if done.is_ok() {
            *last = Some((cards, Instant::now()));
        }
        done.is_ok()
    }

    pub(super) fn log_path(&self, id: u64, uid: u32) -> PathBuf {
        log_file(self.system, &self.dir, id, uid)
    }

    pub(super) fn log_bytes(&self, job: &Job, usage: Option<&Usage>) -> u64 {
        if self.system {
            return usage.map_or(0, |u| u.log_bytes);
        }
        let meta = std::fs::metadata(self.log_path(job.rec.id, job.rec.uid));
        meta.map_or(0, |m| m.len())
    }

    pub(super) async fn adopt_job(self: Arc<Self>, id: u64) {
        let Some((rec, unit)) = self.lock().jobs.get(&id).map(|j| (j.rec.clone(), j.unit())) else {
            return;
        };
        let grant = Grant {
            class: rec.ask.class,
            gpus: rec.gpu_uuids.clone(),
            limits: rec.limits.clone(),
        };
        let bare = rec.ask.kind == Kind::Hold && rec.ask.cmd.is_empty();
        let pid = rec.client.map_or(0, |c| c.pid);
        let access = self.sync_devices().await || rec.gpu_uuids.is_empty();
        let result = match access {
            true => self.runner.adopt(id, rec.uid, pid, grant, bare).await,
            false => Ok(()),
        };
        let mut inner = self.lock();
        let Some(job) = inner.jobs.get_mut(&id) else {
            return;
        };
        if job.rec.state != State::Running {
            return;
        }
        match result {
            _ if !access => job.requeue(NO_ACCESS),
            Ok(()) => job.send(granted(&job.rec, unit, true)),
            Err(e) if unreachable(&e) => {
                job.requeue("waiting: the helper is down");
            }
            Err(e) => {
                let reason = format!("could not confine the command: {e:#}");
                job.refuse(reason.chars().take(500).collect());
            }
        }
        inner.sync();
        drop(inner);
        self.kick.notify_one();
    }

    pub(super) fn sweep(self: &Arc<Self>, inner: &mut Inner, units: &HashMap<String, Usage>) {
        for unit in units.keys() {
            let Some((id, kind)) = UnitKind::parse(unit) else {
                continue;
            };
            let over = match inner.jobs.get(&id) {
                Some(j) => j.rec.state == State::Queued && j.saved.0 == State::Queued,
                None => match inner.store.job(id) {
                    Ok(Some(rec)) => rec.state.ended(),
                    _ => {
                        inner.error = Some(format!("{unit} belongs to no known job; left alone"));
                        false
                    }
                },
            };
            if over && inner.reaping.insert(id) {
                self.spawn_reap(id, kind);
            }
        }
    }

    fn spawn_reap(self: &Arc<Self>, id: u64, kind: UnitKind) {
        let daemon = self.clone();
        tokio::spawn(async move {
            if let Err(e) = daemon.runner.reap(id, kind).await {
                eprintln!("vramd: cannot reap job {id} yet: {e:#}");
                tokio::time::sleep(REAP_RETRY).await;
            }
            daemon.lock().reaping.remove(&id);
        });
    }

    pub async fn log(&self, who: &Caller, id: u64, offset: u64) -> Result<(Vec<u8>, u64, bool)> {
        let rec = self.lock().record(who, id)?;
        if rec.ask.kind != Kind::Submit {
            bail!("only submitted jobs have logs");
        }
        let ended = rec.state.ended();
        let (start, data) = if self.system {
            match self.runner.log(id, rec.uid, offset, CHUNK).await {
                Err(e) if e.to_string().contains("No such file") => (offset, Vec::new()),
                read => read?,
            }
        } else {
            let mut data = Vec::new();
            if let Ok(mut file) = std::fs::File::open(self.log_path(id, rec.uid)) {
                file.seek(std::io::SeekFrom::Start(offset))?;
                file.take(CHUNK.into()).read_to_end(&mut data)?;
            }
            (offset, data)
        };
        let next = start + data.len() as u64;
        Ok((data, next, ended))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system_daemon(dir: &Path) -> Arc<Daemon> {
        let config = "[daemon]\ndashboard = ''\n[[service]]\nname = 'llm'\ngpus = [0]\n\
                      vram = '20000M'\nlisten = '127.0.0.1:1'\nbackend = '127.0.0.1:2'\n\
                      control = { systemd = 'llm.service' }\n";
        Daemon::new(Config::parse(config).unwrap(), dir.into(), true).unwrap()
    }

    #[test]
    fn the_group_of_a_unit_ends_at_its_name() {
        for below in ["", "/child", "/a/b"] {
            let group = format!("/user.slice/app.slice/llm.service{below}");
            let unit = "/user.slice/app.slice/llm.service";
            assert_eq!(group_of(&group, "llm.service"), Some(unit));
        }
        assert_eq!(group_of("/x/llm.service.d/y", "llm.service"), None);
    }

    #[test]
    fn a_job_is_not_granted_while_its_unit_is_being_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = system_daemon(dir.path());
        let mut inner = daemon.lock();
        let ask = serde_json::from_str(
            r#"{"kind":"submit","name":"j","class":"batch",
                "request":{"gpus":"none","vram_mib":0,"ram_mib":1,"cpus":1,"exclusive":false}}"#,
        );
        let new = store::NewJob {
            uid: 1000,
            gid: 1000,
            user: "u".into(),
            ask: ask.unwrap(),
            limits: Default::default(),
            client: None,
            time_limit_s: None,
            array: None,
            after: Vec::new(),
            created: 0,
        };
        let id = inner.store.insert(&new).unwrap()[0];
        let rec = inner.store.job(id).unwrap().unwrap();
        inner.jobs.insert(id, Job::new(rec, None));
        let limits = daemon.config().limits.resolve("u", &[]);
        inner.limits.insert(1000, limits);
        assert_eq!(daemon.waiters(&inner, &HashMap::new()).len(), 1);
        inner.reaping.insert(id);
        assert!(daemon.waiters(&inner, &HashMap::new()).is_empty());
    }

    #[test]
    fn a_service_outside_our_slice_gets_its_vram_in_system_mode() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = system_daemon(dir.path());
        let mut inner = daemon.lock();
        inner.snapshot = serde_json::from_str(
            r#"{"gpus":[{"index":0,"uuid":"a","total_mib":24000,"free_mib":9000}],
                "processes":[{"uuid":"a","pid":1,"used_mib":15000,
                    "cgroup":"/system.slice/llm.service"}],
                "ram_total_mib":1,"ram_available_mib":1,"cpus":1}"#,
        )
        .unwrap();
        inner.servers[0].active = true;
        inner.servers[0].handle.set_state(Svc::Running);
        let holders = daemon.holders(&inner, &HashMap::new());
        assert_eq!(holders[0].vram_used[&0], 15000);
    }

    #[test]
    fn a_unit_of_the_same_name_is_not_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = system_daemon(dir.path());
        let mut inner = daemon.lock();
        let s = &mut inner.servers[0];
        let of = |uid| format!("/user.slice/user-{uid}.slice/user@{uid}.service/llm.service");
        s.home = Some("/user.slice/user-1000.slice/".into());
        assert!(s.owns(&of(1000)) && !s.owns(&of(1001)));
        assert!(!s.owns("/system.slice/llm.service"));
        s.home = None;
        assert!(s.owns("/system.slice/llm.service") && !s.owns(&of(1000)));
    }

    #[tokio::test]
    async fn an_old_job_is_forgotten_only_once_the_helper_has_its_log() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sock");
        let helper = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut daemon = system_daemon(dir.path());
        Arc::get_mut(&mut daemon).unwrap().runner = Runner::Helper(socket);
        let ask = serde_json::from_str(
            r#"{"kind":"submit","name":"j","class":"batch",
                "request":{"gpus":"none","vram_mib":0,"ram_mib":1,"cpus":1,"exclusive":false}}"#,
        );
        let new = store::NewJob {
            uid: 1000,
            gid: 1000,
            user: "u".into(),
            ask: ask.unwrap(),
            limits: Default::default(),
            client: None,
            time_limit_s: None,
            array: None,
            after: Vec::new(),
            created: 0,
        };
        let id = daemon.lock().store.insert(&new).unwrap()[0];
        let ended = store::Change {
            state: State::Cancelled,
            at: 1,
            ..Default::default()
        };
        daemon.lock().store.transition(id, &ended).unwrap();
        let kept = || daemon.lock().store.job(id).unwrap().is_some();
        for (reply, kept_after) in [(r#"{"ok":false}"#, true), (r#"{"ok":true}"#, false)] {
            daemon.lock().prune_at = Instant::now();
            daemon.prune(&mut daemon.lock());
            let mut stream = tokio::io::BufReader::new(helper.accept().await.unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                line.trim(),
                format!(r#"{{"verb":"unlog","logs":[[{id},1000]]}}"#)
            );
            assert!(kept(), "forgotten before its log was gone");
            assert!(daemon.lock().prune_at > Instant::now());
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            drop(stream);
            for _ in 0..100 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                if kept() == kept_after {
                    break;
                }
            }
            assert_eq!(kept(), kept_after);
        }
    }

    #[test]
    fn cards_map_to_the_users_holding_them() {
        let (a, b) = (
            vec!["GPU-a".to_string()],
            vec!["GPU-a".to_string(), "GPU-b".to_string()],
        );
        assert!(lease_cards(std::iter::empty()).is_empty());
        let one = lease_cards([(1001, &a[..])].into_iter());
        assert_eq!(one["GPU-a"], [1001]);
        let two = lease_cards([(1002, &b[..]), (1001, &a[..]), (1002, &a[..])].into_iter());
        assert_eq!(two["GPU-a"], [1001, 1002]);
        assert_eq!(two["GPU-b"], [1002]);
    }

    #[test]
    fn only_the_helpers_slice_counts_in_system_mode() {
        let unit = "vramd-job-5.service";
        assert!(in_group("/vramd.slice/vramd-job-5.service", unit, true));
        assert!(in_group("/vramd.slice/vramd-job-5.service/sub", unit, true));
        let user = "/user.slice/user-1000.slice/user@1000.service/app.slice/vramd-job-5.service";
        assert!(!in_group(user, unit, true));
        assert!(in_group(user, unit, false));
        assert!(!in_group("/vramd.slice/vramd-job-55.service", unit, true));
        assert!(!in_group("/vramd.slice/x/vramd-job-5.service", unit, true));
    }
}
