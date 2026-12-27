use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::Result;
use tokio::process::Command;

use crate::config::{Config, Control, Service};
use crate::daemon::{check_mode, entry};
use crate::probe::GpuInfo;
use crate::status::Status;
use crate::{helper, paths, probe};

#[derive(Default)]
struct Report {
    failed: bool,
}

impl Report {
    fn ok(&self, text: impl AsRef<str>) {
        println!("ok    {}", text.as_ref());
    }
    fn warn(&self, text: impl AsRef<str>) {
        println!("warn  {}", text.as_ref());
    }
    fn fail(&mut self, text: impl AsRef<str>) {
        self.failed = true;
        println!("FAIL  {}", text.as_ref());
    }
}

pub async fn run(config: Option<PathBuf>, dev: &Path) -> Result<i32> {
    let mut r = Report::default();
    let system = paths::system_mode();
    r.ok(if system {
        "system mode (root helper, several users)"
    } else {
        "single-user mode: limits guard against accidents, not against other users"
    });
    let path = config.unwrap_or_else(|| paths::config_for(system));
    let read = if system { Config::read } else { Config::load };
    let config = read(&path).unwrap_or_else(|e| {
        r.fail(format!("configuration {}: {e:#}", path.display()));
        Config::default()
    });
    let live = path == Path::new(paths::SYSTEM_CONFIG);
    config_checks(&mut r, &path, live, &config, system);
    let started = match system {
        true => helper_checks(&mut r).await,
        false => String::new(),
    };
    let always = always_let_in(&started);
    node_checks(&mut r, dev, system, always.is_some());
    if let Some(always) = always {
        service_user_checks(&mut r, &config, &always).await;
    }
    cgroup_checks(&mut r, system, config.daemon.pin_cpus);
    if system {
        user_checks(&mut r).await;
    }
    backend_checks(&mut r, &config, system);
    match probe::snapshot().await {
        Err(e) => r.fail(format!("cannot read the machine: {e:#}")),
        Ok(s) => match s.error {
            Some(e) => r.fail(format!("GPU driver: {e}")),
            None if s.gpus.is_empty() => r.warn("no GPU found: only CPU and RAM are scheduled"),
            None => {
                r.ok(format!("GPU driver answers: {} card(s)", s.gpus.len()));
                for wrong in config.services.iter().flat_map(|c| misfits(c, &s.gpus)) {
                    r.fail(wrong);
                }
            }
        },
    }
    // SAFETY: getuid() takes no arguments and cannot fail.
    let root = unsafe { libc::getuid() } == 0;
    unit_checks(&mut r, &config, system, root, &["systemctl"]).await;
    database_check(&mut r, system);
    let keys = config
        .services
        .iter()
        .filter_map(|s| s.backend_key_file.as_ref());
    for key in keys.filter(|_| system && root) {
        let mut read = Command::new("runuser");
        read.args(["-u", helper::USER, "--", "test", "-r"]).arg(key);
        if !read.status().await.is_ok_and(|s| s.success()) {
            r.fail(format!("the vramd user cannot read {}", key.display()));
        }
    }
    let socket = paths::client_socket();
    let asked = crate::client::json::<Status>(&socket, "GET", "/v1/status", vec![]);
    match asked.await.map(|s| s.error) {
        Ok(Some(error)) => r.fail(format!("the daemon reports: {error}")),
        Ok(None) => r.ok("the daemon answers"),
        Err(e) => r.fail(format!("{e:#}")),
    }
    Ok(i32::from(r.failed))
}

fn config_checks(r: &mut Report, path: &Path, live: bool, config: &Config, system: bool) {
    let shown = path.display();
    if system && live && path.exists() && !helper::root_only(path) {
        r.fail(format!(
            "{shown} and its directories must be owned by root and writable by no one else, or the helper starts no service"
        ));
    }
    for key in config
        .services
        .iter()
        .filter_map(|s| s.backend_key_file.as_ref())
    {
        if std::fs::metadata(key).is_ok_and(|m| m.mode() & 0o004 != 0) {
            r.warn(format!("every user can read {}", key.display()));
        }
    }
    if let Err(e) = check_mode(config, system) {
        r.fail(format!("configuration {shown}: {e:#}"));
    }
}

async fn helper_checks(r: &mut Report) -> String {
    let socket = Path::new(helper::RUN_DIR).join("sock");
    match std::os::unix::net::UnixStream::connect(&socket) {
        Ok(_) => r.ok("the helper is reachable"),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            r.warn("cannot check the helper as this user; run doctor as root")
        }
        Err(e) => r.fail(format!(
            "the helper does not answer ({e}): systemctl status vramd-helper"
        )),
    }
    for dir in [helper::RUN_DIR, helper::LOG_DIR].map(Path::new) {
        // Not its parents: on Ubuntu the group syslog may write in /var/log.
        if std::fs::metadata(dir).is_ok_and(|m| m.uid() != 0 || m.mode() & 0o022 != 0) {
            r.fail(format!("others than root can write in {}", dir.display()));
        }
    }
    unit_property("ExecStart", "vramd-helper.service").await
}

async fn unit_property(property: &str, unit: &str) -> String {
    let shown = Command::new("systemctl")
        .args(["show", "-p", property, "--value", "--", unit])
        .output()
        .await;
    let text = shown.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    text.unwrap_or_default()
}

fn always_let_in(command: &str) -> Option<Vec<&str>> {
    let words: Vec<&str> = command.split([' ', '=']).collect();
    let users = words.windows(2).filter(|w| w[0] == "--always");
    (words.contains(&"--enforce-devices")).then(|| users.map(|w| w[1]).collect())
}

async fn service_user_checks(r: &mut Report, config: &Config, always: &[&str]) {
    for s in &config.services {
        let Control::Systemd { systemd, user } = &s.control else {
            continue;
        };
        let user = match user {
            Some(user) => user.clone(),
            None => unit_property("User", systemd).await,
        };
        if shut_out(&user, always) {
            r.warn(format!(
                "service {:?} runs as {user}, who cannot open the cards: add --always {user} to the helper (see SECURITY.md for what that allows)",
                s.name
            ));
        }
    }
}

fn shut_out(user: &str, always: &[&str]) -> bool {
    let uid = |u: &str| entry("passwd", u, 2).unwrap_or_else(|| u.into());
    let user = uid(user);
    !user.is_empty() && user != "0" && always.iter().all(|a| uid(a) != user)
}

fn node_checks(r: &mut Report, dev: &Path, system: bool, enforced: bool) {
    let nodes = helper::nvidia_nodes(dev).unwrap_or_default();
    if nodes.is_empty() {
        return r.warn(format!("no NVIDIA device nodes in {}", dev.display()));
    }
    let (mut open, mut closed) = (Vec::new(), Vec::new());
    for (name, _) in &nodes {
        let path = dev.join(name);
        let mode = std::fs::metadata(&path).map_or(0, |m| m.permissions().mode());
        if mode & 0o006 != 0 {
            open.push(name.as_str());
        }
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap_or_default();
        // SAFETY: a NUL-terminated path that outlives the call.
        if unsafe { libc::access(c.as_ptr(), libc::R_OK | libc::W_OK) } != 0 {
            closed.push(name.as_str());
        }
    }
    let all = open.join(" ");
    if enforced {
        let (uvm, cards): (Vec<&str>, Vec<&str>) =
            open.iter().partition(|n| n.starts_with("nvidia-uvm"));
        if !cards.is_empty() {
            let cards = cards.join(" ");
            r.fail(format!(
                "enforcement is on, but every user can open: {cards}"
            ));
        }
        if !uvm.is_empty() {
            r.warn(format!(
                "open to all: {} (the card nodes still gate)",
                uvm.join(" ")
            ));
        }
        let params = std::fs::read_to_string("/proc/driver/nvidia/params").unwrap_or_default();
        let param = |key: &str| params.lines().find_map(|l| l.strip_prefix(key));
        let modifies = param("ModifyDeviceFiles: ") != Some("0");
        if modifies && param("DeviceFileMode: ").is_some_and(|m| m != "432") {
            r.fail("the driver's NVreg_DeviceFileMode is not 0660: nvidia-modprobe will reopen the nodes (see packaging/system/vramd-modprobe.conf)");
        }
    } else if system && !open.is_empty() {
        r.warn(format!(
            "any user can use these without a lease, e.g. from ssh or cron: {all} (enable --enforce-devices)"
        ));
    } else if !closed.is_empty() {
        let closed = closed.join(" ");
        let text = format!("you cannot open {closed}, and nothing here grants access");
        match system {
            true => r.warn(text),
            false => r.fail(text),
        }
    } else {
        r.ok(format!("{} NVIDIA device node(s) usable", nodes.len()));
    }
}

fn cgroup_checks(r: &mut Report, system: bool, pin_cpus: bool) {
    // SAFETY: getuid() takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    let at = match system {
        true => "/sys/fs/cgroup/cgroup.controllers".into(),
        false => format!(
            "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/cgroup.controllers"
        ),
    };
    let Ok(have) = std::fs::read_to_string(&at) else {
        return r.fail(format!(
            "cannot read {at}: cgroup v2 and a systemd user session are needed"
        ));
    };
    let mut need = vec!["cpu", "memory", "pids"];
    if system || pin_cpus {
        need.push("cpuset");
    }
    need.retain(|n| !have.split_whitespace().any(|h| h == *n));
    match need.is_empty() {
        true => r.ok("cgroup v2 with the needed controllers"),
        false => r.fail(format!(
            "cgroup controllers missing, so limits are not enforced: {}",
            need.join(" ")
        )),
    }
}

async fn user_checks(r: &mut Report) {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let hidden = mounts.lines().any(|l| {
        let mut f = l.split(' ').skip(1);
        f.next() == Some("/proc")
            && f.nth(1).is_some_and(|o| {
                o.split(',').any(|o| {
                    o.strip_prefix("hidepid=")
                        .is_some_and(|v| v != "0" && v != "off")
                })
            })
    });
    if hidden {
        r.warn("/proc is mounted with hidepid: the vramd user needs its gid= group to tell whose GPU process is whose");
    }
    for group in ["docker", "lxd", "incus-admin", "disk"] {
        if let Some(members) = entry("group", group, 3).filter(|m| !m.is_empty()) {
            r.warn(format!(
                "group {group} ({members}) can become root, past every limit"
            ));
        }
    }
}

fn backend_checks(r: &mut Report, config: &Config, system: bool) {
    if config.services.is_empty() {
        return r.ok("no LLM services configured, so no ports to check");
    }
    let tcp = ["/proc/net/tcp", "/proc/net/tcp6"]
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .concat();
    for s in &config.services {
        if !system && s.open_to_all(false) {
            r.warn(format!(
                "service {:?} answers other machines on {} without a key: set auth = \"key\"",
                s.name, s.listen
            ));
        }
        let port = s.backend.rsplit(':').next().and_then(|p| p.parse().ok());
        if port.is_some_and(|p| exposed(&tcp, p)) {
            let text = format!(
                "the backend of service {:?} ({}) listens beyond loopback: it bypasses the gate",
                s.name, s.backend
            );
            match system {
                true => r.fail(text),
                false => r.warn(text),
            }
        } else {
            r.ok(format!("backend of {:?} is not exposed", s.name));
        }
    }
}

fn misfits<'a>(s: &'a Service, cards: &'a [GpuInfo]) -> impl Iterator<Item = String> + 'a {
    s.gpus.iter().filter_map(move |&i| {
        let why = match cards.iter().find(|g| g.index == i) {
            None => "does not exist".to_string(),
            Some(g) if s.vram > g.total_mib => format!("has only {} MiB", g.total_mib),
            Some(_) => return None,
        };
        Some(format!("service {:?} cannot start: card {i} {why}", s.name))
    })
}

async fn unit_checks(
    r: &mut Report,
    config: &Config,
    system: bool,
    root: bool,
    systemctl: &[&str],
) {
    for s in &config.services {
        let Control::Systemd { systemd, user } = &s.control else {
            continue;
        };
        let manager = match user {
            Some(u) if system && !root => {
                r.warn(format!(
                    "cannot check {systemd} of {u} as this user; run doctor as root"
                ));
                continue;
            }
            Some(u) if system => vec!["--user".into(), format!("--machine={u}@.host")],
            None if system => Vec::new(),
            _ => vec!["--user".to_string()],
        };
        let shown = Command::new(systemctl[0])
            .args(&systemctl[1..])
            .args(manager)
            .args(["show", "-p", "LoadState", "--value", systemd])
            .output()
            .await;
        match shown {
            Ok(o) if o.stdout.starts_with(b"not-found") => {
                r.fail(format!("service {:?}: no unit {systemd}", s.name));
            }
            Ok(o) if o.status.success() => {}
            _ => r.warn(format!("service {:?}: cannot ask about {systemd}", s.name)),
        }
    }
}

fn exposed(tcp: &str, port: u16) -> bool {
    tcp.lines().any(|line| {
        let mut f = line.split_whitespace().skip(1);
        let (local, state) = (f.next(), f.nth(1));
        let Some((address, at)) = local.and_then(|l| l.split_once(':')) else {
            return false;
        };
        let loopback = match address.len() {
            8 => address.ends_with("7F"),
            _ => {
                address == "00000000000000000000000001000000"
                    || (address.starts_with("0000000000000000FFFF0000") && address.ends_with("7F"))
            }
        };
        state == Some("0A") && u16::from_str_radix(at, 16) == Ok(port) && !loopback
    })
}

fn database_check(r: &mut Report, system: bool) {
    let dir = match system {
        true => "/var/lib/vramd".into(),
        false => paths::state_dir(),
    };
    let db = dir.join("vramd.db");
    match std::fs::OpenOptions::new().append(true).open(&db) {
        Ok(_) => r.ok(format!("database {} is writable", db.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            r.ok(format!("no database yet at {}", db.display()))
        }
        Err(e) if system && e.kind() == std::io::ErrorKind::PermissionDenied => {
            r.warn("cannot check the database as this user; run doctor as root")
        }
        Err(e) => r.fail(format!("database {} is not writable: {e}", db.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_config_must_be_roots_and_fit_the_mode() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let judged = |path: &Path, live, text: &str, system| {
            let mut r = Report::default();
            config_checks(&mut r, path, live, &Config::parse(text).unwrap(), system);
            r.failed
        };
        let failed = |path: &Path, text: &str, system| judged(path, true, text, system);
        assert!(failed(file.path(), "", true));
        assert!(!failed(file.path(), "", false));
        assert!(!judged(file.path(), false, "", true));
        let none = Path::new("/nonexistent");
        assert!(!failed(none, "", true));
        let command = "[[service]]\nname='llm'\ngpus=[0]\nvram='1G'\nlisten='127.0.0.1:1'\n\
                       backend='127.0.0.1:2'\ncontrol={command={start=['a'],stop=['b']}}";
        assert!(failed(none, command, true));
        assert!(!failed(none, command, false));
        let group = "[daemon]\nadmin_group='no-such-group-here'";
        assert!(failed(none, group, true));
    }

    #[tokio::test]
    async fn system_units_are_checked_with_the_manager_that_has_them() {
        let config = Config::parse(
            r#"[[service]]
            name = "a"
            control = { systemd = "a.service" }
            gpus = [0]
            vram = "1G"
            listen = "127.0.0.1:1"
            backend = "127.0.0.1:2"
            [[service]]
            name = "b"
            control = { systemd = "b.service", user = "bob" }
            gpus = [0]
            vram = "1G"
            listen = "127.0.0.1:3"
            backend = "127.0.0.1:4""#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let asked = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        for (name, root) in [("plain", false), ("root", true)] {
            let script = format!(
                "echo \"$*\" >>{}; echo not-found",
                dir.path().join(name).display()
            );
            let mut r = Report::default();
            unit_checks(&mut r, &config, true, root, &["sh", "-c", &script, "sh"]).await;
            assert!(r.failed);
        }
        let show = "show -p LoadState --value";
        assert_eq!(asked("plain"), format!("{show} a.service\n"));
        assert_eq!(
            asked("root"),
            format!("{show} a.service\n--user --machine=bob@.host {show} b.service\n")
        );
    }

    #[test]
    fn finds_services_that_cannot_start() {
        let config: Config = toml::from_str(
            r#"[[service]]
            name = "llm"
            control = { systemd = "llm.service" }
            gpus = [0, 1, 5]
            vram = "20G"
            listen = "127.0.0.1:1"
            backend = "127.0.0.1:2""#,
        )
        .unwrap();
        let card = |index, total_mib| GpuInfo {
            index,
            uuid: String::new(),
            name: String::new(),
            total_mib,
            free_mib: 0,
            util_pct: 0,
            ..Default::default()
        };
        let cards = [card(0, 24_000), card(1, 16_000)];
        let wrong: Vec<String> = misfits(&config.services[0], &cards).collect();
        assert_eq!(wrong.len(), 2, "{wrong:?}");
        assert!(wrong[0].contains("card 1 has only 16000 MiB"));
        assert!(wrong[1].contains("card 5 does not exist"));
    }

    #[test]
    fn finds_service_users_that_enforcement_shuts_out() {
        let line = |flags| format!("{{ path=/x ; argv[]=/x helper {flags} ; pid=0 }}");
        assert_eq!(always_let_in(&line("--refuse-group sudo")), None);
        let on = line("--always gdm --enforce-devices --always=daemon");
        let always = always_let_in(&on).unwrap();
        assert_eq!(always, ["gdm", "daemon"]);
        for (user, out) in [
            ("", false),
            ("root", false),
            ("0", false),
            ("daemon", false),
        ] {
            assert_eq!(shut_out(user, &always), out, "{user}");
        }
        assert!(shut_out("nobody", &always) && shut_out("65534", &always));
        assert!(!shut_out("1", &always) && !shut_out("daemon", &["1"]));
        assert!(shut_out(
            "daemon",
            &always_let_in(&line("--enforce-devices")).unwrap()
        ));
    }

    #[test]
    fn finds_exposed_listeners() {
        let head = "  sl  local_address rem_address   st\n";
        let line = |a: &str, st: &str| format!("{head}   0: {a}:1F90 0:0 {st} x\n");
        assert!(exposed(&line("00000000", "0A"), 8080));
        assert!(exposed(&line(&"0".repeat(32), "0A"), 8080));
        assert!(!exposed(&line("0100007F", "0A"), 8080));
        assert!(!exposed(&line("00000000", "01"), 8080));
        assert!(!exposed(&line("00000000", "0A"), 80));
        let v6 = "00000000000000000000000001000000";
        assert!(!exposed(&line(v6, "0A"), 8080));
    }
}
