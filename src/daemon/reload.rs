//! Reading the configuration file again while everything goes on.

use super::*;

/// What `Config::parse` cannot know: the mode, the groups of this machine and
/// the keys of the servers.
pub(super) fn complete(mut config: Config, system: bool) -> Result<Config> {
    config.daemon.admin_gid = check_mode(&config, system)?;
    for s in &mut config.services {
        s.load_key()?;
    }
    Ok(config)
}

impl Daemon {
    /// The configuration in force. It changes only under the lock of `inner`:
    /// whoever holds that sees one and the same throughout.
    pub fn config(&self) -> Arc<Config> {
        self.config.read().expect("lock").clone()
    }

    /// Apply the file as it is now, or change nothing and say why not.
    pub fn reload(&self) -> Result<()> {
        let result = self.read_again();
        match &result {
            Ok(()) => eprintln!("vramd: configuration reloaded"),
            Err(e) => eprintln!("vramd: configuration not reloaded, the old one stays: {e:#}"),
        }
        result
    }

    fn read_again(&self) -> Result<()> {
        let _one_at_a_time = self.reloading.lock().expect("lock");
        let old = self.config();
        let new = Arc::new(complete(Config::read(&old.path)?, self.system)?);
        let fixed = old.needs_restart(&new);
        if !fixed.is_empty() {
            bail!("only a restart can change {}", fixed.join(", "));
        }
        // Looked up outside the lock: a directory service may be slow.
        let known: Vec<u32> = self.lock().limits.keys().copied().collect();
        let resolve = |uid| {
            let user = user_name(uid);
            (uid, new.limits.resolve(&user, &access::groups(&user)))
        };
        let limits = known.into_iter().map(resolve).collect();

        let mut inner = self.lock();
        *self.config.write().expect("lock") = new.clone();
        for uid in std::mem::replace(&mut inner.limits, limits).into_keys() {
            // Only those that came in meanwhile are looked up here.
            self.limits_of(&mut inner, uid);
        }
        inner.charged_at = None;
        // Who is leaving already keeps the time that was promised.
        let keep = |at: &mut Option<Instant>, old: u64, new: u64| {
            *at = at.map(|t| t + Duration::from_secs(old.saturating_sub(new)));
        };
        // One with a grace of its own is not touched by ours.
        let ours = |j: &&mut Job| j.rec.ask.grace_s.is_none();
        for job in inner.jobs.values_mut().filter(ours) {
            keep(&mut job.stop_since, old.daemon.grace_s, new.daemon.grace_s);
        }
        for s in &mut inner.servers {
            if let Some(cfg) = new.services.iter().find(|c| c.name == s.cfg.name) {
                keep(
                    &mut s.drain_since,
                    s.cfg.drain_timeout_s,
                    cfg.drain_timeout_s,
                );
                s.handle.set_timeouts(cfg.timeouts());
                s.cfg = cfg.clone();
            }
        }
        drop(inner);
        if self.system {
            let gid = new.daemon.admin_gid;
            crate::web::regroup(|user| gid.is_some_and(|g| access::member(user, g)));
        }
        self.kick.notify_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVICE: &str = "[[service]]\nname = 'llm'\ngpus = [0]\nvram = '8G'\n\
         listen = '127.0.0.1:1'\nbackend = '127.0.0.1:2'\ncontrol = { systemd = 'x' }\n";

    /// A daemon with one service whose file the test may write.
    fn daemon(dir: &Path, system: bool) -> (Arc<Daemon>, impl Fn(&str) -> Result<()>) {
        let file = dir.join("config.toml");
        std::fs::write(&file, SERVICE).unwrap();
        let config = Config::load(&file).unwrap();
        let daemon = Daemon::new(config, dir.join("state"), system).unwrap();
        let d = daemon.clone();
        let reload = move |text: &str| {
            std::fs::write(&file, text).unwrap();
            d.reload()
        };
        (daemon, reload)
    }

    #[test]
    fn waiting_jobs_get_the_new_limits_and_one_being_stopped_keeps_its_grace() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, reload) = daemon(dir.path(), false);
        let who = Caller {
            uid: daemon.uid,
            gid: 0,
            pid: None,
            admin: true,
        };
        let ask = serde_json::from_value(serde_json::json!({
            "kind": "submit", "name": "t", "class": "batch", "cmd": ["true"], "cwd": "/",
            "request": {"gpus": "none", "vram_mib": 0, "ram_mib": 1, "cpus": 1},
        }));
        let id = daemon.submit(&who, ask.unwrap(), None).unwrap();
        daemon.lock().jobs.get_mut(&id).unwrap().stop(PREEMPTED);
        let left = || {
            let grace = Duration::from_secs(daemon.config().daemon.grace_s);
            let stop = daemon.lock().jobs[&id].stop_since.unwrap();
            (stop + grace).duration_since(Instant::now())
        };
        assert!(left() > Duration::from_secs(25));
        let new = format!("[limits]\nmax_gpus = 1\n[daemon]\ngrace_s = 1\n{SERVICE}");
        reload(&new).unwrap();
        // Known since the submit, and not only after the next one.
        assert_eq!(daemon.lock().limits[&who.uid].quota.max_gpus, Some(1));
        assert_eq!(daemon.config().daemon.grace_s, 1);
        assert!(left() > Duration::from_secs(25));
        // A job with a grace of its own has nothing to do with ours.
        let own = || {
            let mut inner = daemon.lock();
            let job = inner.jobs.get_mut(&id).unwrap();
            job.rec.ask.grace_s = Some(60);
            job.stop_since
        };
        let since = own();
        reload(SERVICE).unwrap();
        reload(&new).unwrap();
        assert_eq!(own(), since);
    }

    #[test]
    fn a_server_that_is_draining_keeps_the_time_its_requests_were_given() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, reload) = daemon(dir.path(), false);
        daemon.lock().servers[0].make_room(1);
        let left = || {
            let s = &daemon.lock().servers[0];
            let timeout = Duration::from_secs(s.cfg.drain_timeout_s);
            (s.drain_since.unwrap() + timeout).duration_since(Instant::now())
        };
        let before = left();
        assert!(before > Duration::from_secs(20));
        reload(&format!("{SERVICE}drain_timeout_s = 1\n")).unwrap();
        assert_eq!(daemon.lock().servers[0].cfg.drain_timeout_s, 1);
        assert!(before - left() < Duration::from_secs(10));
    }

    #[test]
    fn the_file_is_judged_as_at_startup_and_applied_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, reload) = daemon(dir.path(), true);
        let key = dir.path().join("key");
        std::fs::write(&key, "k\n").unwrap();
        let limits = "[limits]\nmax_gpus = 1\n";
        let system = SERVICE.replace("systemd = 'x'", "command = { start = ['a'], stop = ['b'] }");
        let keyed = SERVICE.replace(
            "vram",
            &format!("backend_key_file = '{}'\nvram", key.display()),
        );
        for (text, why) in [
            (format!("{limits}max_gpu = 1\n{SERVICE}"), "invalid config"),
            (format!("{limits}{system}"), "system mode"),
            (
                format!("{limits}[daemon]\nadmin_group = 'no-such-group'\n{SERVICE}"),
                "no group",
            ),
            (
                format!("{limits}{}", keyed.replace("/key", "/nokey")),
                "backend_key_file",
            ),
            (format!("{limits}{keyed}"), "restart"),
        ] {
            let e = format!("{:#}", reload(&text).unwrap_err());
            assert!(e.contains(why), "{why}: {e}");
            assert_eq!(
                daemon.config().limits.resolve("u", &[]).quota.max_gpus,
                None
            );
        }
        reload(&format!(
            "{limits}{SERVICE}idle_yield_s = 7\nmax_hold_s = 8\n"
        ))
        .unwrap();
        assert_eq!(
            daemon.config().limits.resolve("u", &[]).quota.max_gpus,
            Some(1)
        );
        let inner = daemon.lock();
        assert_eq!(inner.servers[0].cfg.idle_yield_s, 7);
        let held = inner.servers[0].handle.timeouts().max_hold;
        assert_eq!(held, Duration::from_secs(8));
    }

    #[test]
    fn admin_group_applies_to_callers_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, reload) = daemon(dir.path(), true);
        // A group that every system has.
        let gid = access::group_id("daemon").unwrap().unwrap();
        let admin = || daemon.caller(4242, 4242, None, &[gid], None).admin;
        assert!(!admin());
        reload(&format!("[daemon]\nadmin_group = 'daemon'\n{SERVICE}")).unwrap();
        assert!(admin());
        reload(SERVICE).unwrap();
        assert!(!admin());
        // For web sessions the user database is asked, by number.
        assert!(access::member("root", 0) && !access::member("root", 4242));
    }
}
