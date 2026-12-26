//! The real binary, with a fake machine and plain processes instead of systemd.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_vramd");

fn probe(free: [u64; 2]) -> String {
    let gpu = |i: usize| {
        format!(
            r#"{{"index":{i},"uuid":"GPU-{i}","total_mib":24000,"free_mib":{}}}"#,
            free[i]
        )
    };
    format!(
        r#"{{"gpus":[{},{}],"ram_total_mib":64000,"ram_available_mib":60000,"cpus":16}}"#,
        gpu(0),
        gpu(1)
    )
}

struct Daemon {
    dir: tempfile::TempDir,
    child: Child,
}

impl Daemon {
    fn start(config: &str) -> Self {
        Self::start_with(config, &[])
    }

    /// `tools` are stand-ins put first in `PATH`, see [`command`].
    fn start_with(config: &str, tools: &[(&str, &str)]) -> Self {
        Self::start_in(tempfile::tempdir().unwrap(), config, tools)
    }

    fn start_in(dir: tempfile::TempDir, config: &str, tools: &[(&str, &str)]) -> Self {
        for (name, script) in tools {
            use std::os::unix::fs::PermissionsExt;
            let bin = dir.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join(name), script).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(bin.join(name), mode).unwrap();
        }
        std::fs::write(dir.path().join("probe.json"), probe([24000, 24000])).unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let child = spawn(dir.path());
        let d = Self { dir, child };
        d.until("daemon up", |_| true);
        d
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(&self) -> Command {
        command(self.dir.path())
    }

    fn output(&self, args: &[&str]) -> (i32, String) {
        let out = self.command().args(args).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.code().unwrap_or(-1), text)
    }

    fn submit(&self, flags: &[&str], script: &str) -> u64 {
        let mut args = vec!["submit"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--ram", "100M", "--cpus", "1", "--", "sh", "-c", script]);
        let (code, out) = self.output(&args);
        assert_eq!(code, 0, "submit failed");
        out.trim().parse().unwrap()
    }

    fn status(&self) -> Option<Value> {
        let (code, out) = self.output(&["status", "--json"]);
        (code == 0).then(|| serde_json::from_str(&out).unwrap())
    }

    fn until(&self, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let status = self.status();
            if let Some(s) = &status {
                if ok(s) {
                    return s.clone();
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "timed out: {what}: {status:?}, log: {}",
                std::fs::read_to_string(self.path("daemon.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn job_state(&self, id: u64, state: &str) -> Value {
        self.until(&format!("job {id} {state}"), |s| {
            job(s, id)["state"] == state
        })
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(dir: &Path) -> Command {
    let mut c = Command::new(BIN);
    c.env("VRAMD_NO_SYSTEMD", "1")
        .env("VRAMD_FAKE_PROBE", dir.join("probe.json"))
        .env("VRAMD_STATE_DIR", dir.join("state"))
        .env("VRAMD_SOCKET", dir.join("sock"))
        .env("VRAMD_CONFIG", dir.join("config.toml"))
        .env("VRAMD_FAKE_USERS", "1")
        .current_dir(dir);
    let notify = dir.join("notify");
    if notify.exists() {
        c.env("NOTIFY_SOCKET", notify);
    }
    let bin = dir.join("bin");
    if bin.exists() {
        let path = std::env::var("PATH").unwrap_or_default();
        c.env("PATH", format!("{}:{path}", bin.display()));
    }
    // A stand-in tool means: go through the real code that calls it.
    if bin.join("nvidia-smi").exists() {
        c.env_remove("VRAMD_FAKE_PROBE");
    }
    if bin.join("systemctl").exists() {
        c.env_remove("VRAMD_NO_SYSTEMD");
    }
    c
}

fn spawn(dir: &Path) -> Child {
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"));
    command(dir)
        .arg("daemon")
        .stderr(log.unwrap())
        .spawn()
        .unwrap()
}

fn job(status: &Value, id: u64) -> Value {
    status["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

const PLAIN: &str = "[daemon]\ndashboard = ''\ngrace_s = 2\n";

#[test]
fn submitted_job_runs_with_its_card_and_logs() {
    let d = Daemon::start(PLAIN);
    let id = d.submit(&["--gpu", "1"], "echo card=$CUDA_VISIBLE_DEVICES");
    d.job_state(id, "done");
    let (_, log) = d.output(&["logs", &id.to_string()]);
    assert_eq!(log, "card=GPU-1\n");
    let failing = d.submit(&["--no-gpu"], "exit 3");
    let s = d.job_state(failing, "failed");
    assert_eq!(job(&s, failing)["detail"], "exit 3");
}

#[test]
fn the_daemon_logs_what_became_of_a_job_but_not_what_it_was() {
    let d = Daemon::start(PLAIN);
    let id = d.submit(&["--no-gpu", "--name", "hush-name"], ": hush-arg; exit 3");
    d.job_state(id, "failed");
    let log = std::fs::read_to_string(d.path("daemon.log")).unwrap();
    for state in ["queued,", "running,", "failed, cards [] exit 3"] {
        assert!(log.contains(state), "{state}: {log}");
    }
    assert!(!log.contains("hush"), "{log}");
}

impl Daemon {
    /// `vramd wait`, and what it said on stderr.
    fn wait(&self, args: &[&str]) -> (i32, String) {
        let out = self.command().arg("wait").args(args).output().unwrap();
        assert!(out.stdout.is_empty(), "{out:?}");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code().unwrap_or(-1), said)
    }
}

#[test]
fn wait_blocks_until_the_job_ends_and_exits_as_it_did() {
    let d = Daemon::start(PLAIN);
    let failing = d.submit(&["--no-gpu"], "echo noise; sleep 1; exit 3");
    let said = (3, format!("job {failing}: failed (exit 3)\n"));
    assert_eq!(d.wait(&[&failing.to_string()]), said);
    // And for one that ended before.
    assert_eq!(d.wait(&[&failing.to_string()]), said);
    let good = d.submit(&["--no-gpu"], "true");
    assert_eq!(d.wait(&[&good.to_string()]).0, 0);

    // Asked once more when the time is up, not only every 2 s.
    // More than one try, as a busy machine may notice the end too late.
    assert!((0..5).any(|_| {
        let brief = d.submit(&["--no-gpu"], "sleep 0.3").to_string();
        d.wait(&[&brief, "--timeout", "1s"]).0 == 0
    }));

    let endless = d.submit(&["--gpu", "0"], "sleep 30").to_string();
    let (code, said) = d.wait(&[&endless, "--timeout", "1s"]);
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("has not ended"), "{said}");
    let queued = d.submit(&["--gpu", "0"], "true").to_string();
    assert_eq!(d.output(&["cancel", &queued]).0, 0);
    let (code, said) = d.wait(&[&queued]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("cancelled"), "{said}");
    assert_eq!(d.output(&["cancel", &endless]).0, 0);

    let (code, said) = d.wait(&["999"]);
    assert_eq!(code, 2, "{said}");
    assert!(said.contains("no such job"), "{said}");
    // Another user's job does not exist.
    let path = format!("/v1/jobs/{good}/wait?array=false");
    assert!(request(&d, BOB, "GET", &path, "").contains("no such job"));
}

#[test]
fn wait_array_waits_for_every_task() {
    let d = Daemon::start(PLAIN);
    let script = "case $VRAMD_ARRAY_INDEX in 0) ;; 1) exit 4 ;; *) sleep 4 ;; esac";
    let first = d.submit(&["--no-gpu", "--array", "0-2"], script);
    // Without --array, only the task named.
    assert_eq!(d.wait(&[&first.to_string()]).0, 0);
    let member = (first + 1).to_string();
    assert_eq!(d.wait(&[&member, "--array", "--timeout", "1s"]).0, 2);
    let (code, said) = d.wait(&[&member, "--array"]);
    assert_eq!(code, 4, "{said}");
    let want =
        format!("array {first}: 1 of 3 tasks not done, first job {member}: failed (exit 4)\n");
    assert_eq!(said, want);
    let first = d
        .submit(&["--no-gpu", "--array", "0-1"], "true")
        .to_string();
    let (code, said) = d.wait(&[&first, "--array"]);
    assert_eq!((code, said), (0, format!("array {first}: 2 tasks done\n")));
}

#[test]
fn wait_rides_out_a_daemon_restart() {
    let mut d = Daemon::start(PLAIN);
    let id = d.submit(
        &["--no-gpu"],
        "while [ ! -e go ]; do sleep 0.1; done; exit 5",
    );
    d.job_state(id, "running");
    let waiter = d
        .command()
        .args(["wait", &id.to_string()])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // By the time a later one has given up, it has asked too.
    let id = id.to_string();
    assert_eq!(d.wait(&[&id, "--timeout", "1s"]).0, 2);
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    pause(3000);
    d.child = spawn(d.dir.path());
    std::fs::write(d.path("go"), "").unwrap();
    let out = waiter.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(5), "{out:?}");
}

#[test]
fn a_job_over_its_declared_vram_is_warned_about() {
    let d = Daemon::start(PLAIN);
    let shared = d.submit(&["--gpu", "0", "--vram", "1G"], "sleep 30");
    let whole = d.submit(&["--gpu", "1"], "sleep 30");
    d.job_state(shared, "running");
    d.job_state(whole, "running");
    let using = |mib: u64| {
        let processes: Vec<String> = [(0, shared), (1, whole)]
            .map(|(gpu, id)| {
                format!(
                    r#"{{"uuid":"GPU-{gpu}","pid":1,"used_mib":{mib},"cgroup":"/x/vramd-job-{id}.service"}}"#
                )
            })
            .into();
        let head = format!(r#"{{"processes":[{}],"#, processes.join(","));
        let text = probe([20000, 20000]).replacen('{', &head, 1);
        std::fs::write(d.path("probe.new"), text).unwrap();
        std::fs::rename(d.path("probe.new"), d.path("probe.json")).unwrap();
    };
    using(5000);
    let warning = "using 5000 MiB of 1024 MiB declared";
    let s = d.until("warned", |s| job(s, shared)["detail"] == warning);
    assert_eq!(job(&s, shared)["state"], "running", "{s}");
    assert_eq!(job(&s, whole)["detail"], "", "{s}");
    // Within the slack is no news.
    using(1500);
    d.until("over", |s| job(s, shared)["detail"] == "");
    using(5000);
    d.until("warned again", |s| job(s, shared)["detail"] == warning);
    let log = std::fs::read_to_string(d.path("daemon.log")).unwrap();
    assert!(!log.contains("declared"), "{log}");
    assert_eq!(d.output(&["cancel", &shared.to_string()]).0, 0);
    let s = d.job_state(shared, "failed");
    let detail = job(&s, shared)["detail"].as_str().unwrap().to_string();
    assert!(detail.starts_with("cancelled"), "{detail}");
    d.output(&["cancel", &whole.to_string()]);
}

#[test]
fn run_passes_the_exit_code_through() {
    let d = Daemon::start(PLAIN);
    let (code, out) = d.output(&["run", "--vram", "1G", "--", "sh", "-c", "echo hi; exit 7"]);
    assert_eq!((code, out.as_str()), (7, "hi\n"));
}

#[test]
fn whole_cards_queue_and_cancel_works() {
    let d = Daemon::start(PLAIN);
    let first = d.submit(&["--gpu", "0"], "sleep 30");
    let second = d.submit(&["--gpu", "0"], "true");
    d.job_state(first, "running");
    d.job_state(second, "queued");
    assert_eq!(d.output(&["cancel", &first.to_string()]).0, 0);
    d.job_state(first, "failed");
    d.job_state(second, "done");
}

#[test]
fn hold_preempts_and_the_job_is_requeued() {
    let d = Daemon::start(PLAIN);
    let id = d.submit(&["--gpu", "0", "--requeue"], "sleep 30");
    d.job_state(id, "running");
    let mut hold = d
        .command()
        .args(["hold", "--gpu", "0", "--", "sleep", "1"])
        .spawn()
        .unwrap();
    d.job_state(id, "queued");
    assert!(hold.wait().unwrap().success());
    d.job_state(id, "running");
    d.output(&["cancel", &id.to_string()]);
}

#[test]
fn queued_jobs_survive_a_restart() {
    let mut d = Daemon::start(PLAIN);
    let first = d.submit(&["--gpu", "0"], "sleep 2");
    let second = d.submit(&["--gpu", "0"], "true");
    d.job_state(first, "running");
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    d.child = spawn(d.dir.path());
    d.job_state(first, "done");
    d.job_state(second, "done");
}

/// A server whose start and stop commands change what the fake machine reports.
/// They run in the daemon's directory.
fn with_server(backend: &str, listen: &str) -> String {
    let step = |name: &str| {
        format!("['sh', '-c', 'cp {name}.json probe.json; echo {name} >> control.log']")
    };
    format!(
        "{PLAIN}\n[[service]]\nname = 'llm'\ngpus = [0]\nvram = '20000M'\nlisten = '{listen}'\n\
         backend = '{backend}'\nresident = true\nidle_yield_s = 1\nmax_hold_s = 20\n\
         control = {{ command = {{ start = {}, stop = {} }} }}\n",
        step("up"),
        step("down")
    )
}

/// Never the same one twice: a config that listens on one address twice is
/// refused. Below the range the kernel takes ports from for connections, or one
/// of those may have it before the daemon does.
fn free_port() -> String {
    static GIVEN: AtomicUsize = AtomicUsize::new(0);
    loop {
        // Another test process starts elsewhere.
        let next = std::process::id() as usize * 101 + GIVEN.fetch_add(1, SeqCst);
        let addr = format!("127.0.0.1:{}", 20_000 + next % 12_000);
        if std::net::TcpListener::bind(&addr).is_ok() {
            return addr;
        }
    }
}

#[test]
fn free_ports_are_not_given_twice() {
    let ports: BTreeSet<String> = (0..1000).map(|_| free_port()).collect();
    assert_eq!(ports.len(), 1000);
}

fn backend() -> String {
    backend_while(Arc::new(true.into()))
}

/// Healthy for as long as `up` says so.
fn backend_while(up: Arc<std::sync::atomic::AtomicBool>) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let up = up.clone();
            std::thread::spawn(move || {
                let mut buf = [0; 4096];
                if stream.read(&mut buf).unwrap_or(0) > 0 && up.load(SeqCst) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    );
                }
            });
        }
    });
    addr
}

fn use_it(addr: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s.write_all(
        b"POST /v1/x HTTP/1.1\r\nhost: localhost\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn llm_makes_room_for_a_render_and_comes_back() {
    let (backend, listen) = (backend(), free_port());
    let d = Daemon::start(&with_server(&backend, &listen));
    for (name, free) in [("up", [2000, 24000]), ("down", [24000, 24000])] {
        std::fs::write(d.path(&format!("{name}.json")), probe(free)).unwrap();
    }
    let service = |s: &Value| s["services"][0]["state"].clone();
    // The backend answers from the start, so it is adopted.
    d.until("llm running", |s| service(s) == "running");
    std::fs::write(d.path("probe.json"), probe([2000, 24000])).unwrap();

    let render = d.submit(&["--gpu", "0", "--vram", "8G"], "sleep 3");
    d.job_state(render, "running");
    // A request during the render waits; it must not take the card back early.
    let request = std::thread::spawn({
        let listen = listen.clone();
        move || use_it(&listen)
    });
    d.until("request held", |s| s["services"][0]["waiting"] == 1);
    assert_eq!(job(&d.status().unwrap(), render)["state"], "running");
    let answer = request.join().unwrap();
    assert!(
        answer.starts_with("HTTP/1.1 200") && answer.ends_with("ok"),
        "{answer}"
    );
    d.job_state(render, "done");
    let log = std::fs::read_to_string(d.path("control.log")).unwrap();
    assert_eq!(log, "down\nup\n");
}

/// One raw request on the control socket, past the checks of the command line.
fn post(d: &Daemon, path: &str, body: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(d.path("sock")).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nhost: vramd\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

fn ask(request: &str) -> String {
    format!(
        r#"{{"kind":"submit","name":"x","class":"batch","cmd":["true"],"cwd":"/","request":{request}}}"#
    )
}

fn probed(d: &Daemon) {
    d.until("probed", |s| s["gpus"].as_array().unwrap().len() == 2);
}

fn jobs(status: &Value) -> usize {
    status["jobs"].as_array().unwrap().len()
}

#[test]
fn absurd_and_empty_requests_are_refused_by_the_daemon() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    let max = u64::MAX;
    for bad in [
        format!(r#"{{"gpus":"none","vram_mib":0,"ram_mib":{max},"cpus":1}}"#),
        format!(r#"{{"gpus":{{"any":1}},"vram_mib":{max},"ram_mib":100,"cpus":1}}"#),
        r#"{"gpus":"none","vram_mib":0,"ram_mib":100,"cpus":4294967295}"#.into(),
        r#"{"gpus":{"any":1},"vram_mib":0,"ram_mib":100,"cpus":1}"#.into(),
        r#"{"gpus":"none","vram_mib":0,"ram_mib":0,"cpus":1}"#.into(),
        r#"{"gpus":"none","vram_mib":0,"ram_mib":100,"cpus":0}"#.into(),
    ] {
        let answer = post(&d, "/v1/jobs", &ask(&bad));
        assert!(answer.starts_with("HTTP/1.1 400"), "{bad}: {answer}");
    }
    assert_eq!(jobs(&d.status().unwrap()), 0);
}

#[test]
fn what_is_left_out_comes_from_the_daemons_defaults() {
    let d = Daemon::start("[defaults]\nram = '300M'\ncpus = 3\n[daemon]\ndashboard = ''\n");
    probed(&d);
    // Not the client's to read, so it may be anything.
    std::fs::write(d.path("client.toml"), "gone_in_2 = true\n").unwrap();
    let client = |args: &[&str]| {
        let mut c = d.command();
        c.env("VRAMD_CONFIG", d.path("client.toml")).args(args);
        assert!(c.output().unwrap().status.success(), "{args:?}");
    };
    let asked = |id| {
        let s = d.job_state(id, "running");
        (job(&s, id)["ram_mib"].clone(), job(&s, id)["cpus"].clone())
    };
    client(&["submit", "--no-gpu", "--", "sleep", "30"]);
    assert_eq!(asked(1), (300.into(), 3.into()));
    client(&["submit", "--no-gpu", "--cpus", "2", "--", "sleep", "30"]);
    assert_eq!(asked(2), (300.into(), 2.into()));
    let mut run = d.command();
    run.env("VRAMD_CONFIG", d.path("client.toml"))
        .args(["run", "--no-gpu", "--", "sleep", "3"]);
    let mut run = run.spawn().unwrap();
    assert_eq!(asked(3), (300.into(), 3.into()));
    assert!(run.wait().unwrap().success());
    // A bare hold reserves neither, as before.
    client(&["hold", "--gpu", "0", "--", "true"]);
    assert_eq!(job(&d.job_state(4, "done"), 4)["ram_mib"], 0);
    for id in ["1", "2"] {
        d.output(&["cancel", id]);
    }
}

#[test]
fn check_config_checks_the_mode_too() {
    let d = Daemon::start(PLAIN);
    let service = "[[service]]\nname='llm'\ngpus=[0]\nvram='1G'\nlisten='127.0.0.1:1'\n\
                   backend='127.0.0.1:2'\ncontrol={command={start=['a'],stop=['b']}}\n";
    let check = |text: &str, flags: &[&str]| {
        std::fs::write(d.path("checked.toml"), text).unwrap();
        let mut c = d.command();
        c.args(["check-config", "--config", "checked.toml"]);
        c.args(flags).output().unwrap().status.code()
    };
    assert_eq!(check(service, &[]), Some(0));
    assert_eq!(check(service, &["--system"]), Some(2));
    assert_eq!(
        check("[daemon]\nadmin_group='no-such-group-here'", &[]),
        Some(2)
    );
    // With no file named, --system means the system's.
    let mut c = d.command();
    c.env_remove("VRAMD_CONFIG")
        .args(["check-config", "--system"]);
    let out = c.output().unwrap();
    let said = [out.stdout, out.stderr].concat();
    assert!(String::from_utf8_lossy(&said).contains("/etc/vramd/config.toml"));
}

#[test]
fn zero_and_absurd_flags_are_refused() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    for args in [
        &["submit", "--vram", "0", "--", "true"][..],
        &["submit", "--no-gpu", "--ram", "0", "--", "true"],
        &["submit", "--no-gpu", "--cpus", "0", "--", "true"],
        &["submit", "--no-gpu", "--ram", "1e30G", "--", "true"],
        &["run", "--vram", "0", "--", "true"],
        &["hold", "--gpu", "0", "--ram", "0", "--", "true"],
        &["hold", "--gpu", "0", "--cpus", "0", "--", "true"],
    ] {
        assert_eq!(d.output(args).0, 2, "{args:?}");
    }
    assert_eq!(jobs(&d.status().unwrap()), 0);
}

#[test]
fn a_failed_run_is_not_done() {
    let d = Daemon::start(PLAIN);
    assert_eq!(
        d.output(&["run", "--vram", "1G", "--", "sh", "-c", "exit 7"])
            .0,
        7
    );
    let s = d.job_state(1, "failed");
    assert_eq!(job(&s, 1)["detail"], "exit 7");
    assert_eq!(d.output(&["run", "--no-gpu", "--", "true"]).0, 0);
    d.job_state(2, "done");
}

#[test]
fn a_preempted_run_is_not_done() {
    let d = Daemon::start(PLAIN);
    let mut run = d
        .command()
        .args(["run", "--gpu", "0", "--preemptible", "--", "sleep", "30"])
        .spawn()
        .unwrap();
    d.job_state(1, "running");
    assert_eq!(d.output(&["hold", "--gpu", "0", "--", "true"]).0, 0);
    assert_eq!(run.wait().unwrap().code(), Some(143));
    let s = d.job_state(1, "failed");
    assert_eq!(job(&s, 1)["detail"], "preempted, exit 143");
}

#[test]
fn a_queued_job_whose_client_leaves_is_not_done() {
    let d = Daemon::start(PLAIN);
    let first = d.submit(&["--gpu", "0"], "sleep 30");
    d.job_state(first, "running");
    let mut waiting = d
        .command()
        .args(["run", "--gpu", "0", "--", "true"])
        .spawn()
        .unwrap();
    d.job_state(2, "queued");
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    let s = d.job_state(2, "failed");
    assert_eq!(job(&s, 2)["detail"], "client went away before it started");
    d.output(&["cancel", &first.to_string()]);
    d.job_state(first, "failed");
}

#[test]
fn a_request_that_can_never_fit_is_rejected() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    for args in [
        &["submit", "--vram", "100G", "--", "true"][..],
        &["submit", "--gpu", "7", "--", "true"],
        &["submit", "--gpus", "3", "--", "true"],
        &["submit", "--no-gpu", "--ram", "100G", "--", "true"],
        &["run", "--no-gpu", "--cpus", "64", "--", "true"],
        &["hold", "--gpu", "7", "--", "true"],
    ] {
        let out = d.command().args(args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("never fits"), "{args:?}: {err}");
    }
    assert_eq!(jobs(&d.status().unwrap()), 0);
}

#[test]
fn a_failing_probe_rejects_nothing_that_fits() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    std::fs::write(d.path("probe.json"), "nonsense").unwrap();
    d.until("probe failing", |s| s["error"].is_string());
    let gpu = d.submit(&["--gpu", "1", "--vram", "20G"], "true");
    // CPU-only work does not wait for the cards.
    let cpu = d.submit(&["--no-gpu"], "true");
    d.job_state(cpu, "done");
    d.job_state(gpu, "queued");
    std::fs::write(d.path("probe.json"), probe([24000, 24000])).unwrap();
    d.job_state(gpu, "done");
}

#[test]
fn a_queued_job_that_stops_fitting_fails() {
    let mut d = Daemon::start(PLAIN);
    probed(&d);
    let first = d.submit(&["--gpu", "0"], "sleep 1");
    let second = d.submit(&["--gpu", "0", "--vram", "20G"], "true");
    d.job_state(first, "running");
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    let smaller = probe([8000, 8000]).replace("24000", "8000");
    std::fs::write(d.path("probe.json"), smaller).unwrap();
    d.child = spawn(d.dir.path());
    let s = d.job_state(second, "failed");
    let detail = job(&s, second)["detail"].to_string();
    assert!(detail.contains("never fits"), "{detail}");
}

#[test]
fn a_second_daemon_on_the_same_state_is_refused() {
    let d = Daemon::start(PLAIN);
    let mut second = d
        .command()
        .args(["daemon"])
        .env("VRAMD_SOCKET", d.path("other.sock"))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while second.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let still_running = second.try_wait().unwrap().is_none();
    let _ = second.kill();
    let out = second.wait_with_output().unwrap();
    assert!(!still_running, "a second daemon started");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another vramd"), "{err}");
}

#[test]
fn a_bad_card_leaves_the_other_one_and_cpu_work_alone() {
    let smi = "#!/bin/sh\ncase $1 in --query-gpu=*)\n\
        echo '0, GPU-0, fake, [N/A], [N/A], 0, [N/A], [N/A]'\n\
        echo '1, GPU-1, fake, 0, 24000, 0, [N/A], [Not Supported]' ;;\nesac\n";
    let d = Daemon::start_with(PLAIN, &[("nvidia-smi", smi)]);
    let cpu = d.submit(&["--no-gpu"], "true");
    d.job_state(cpu, "done");
    let good = d.submit(&["--gpu", "1", "--vram", "1G"], "true");
    d.job_state(good, "done");
    let s = d.status().unwrap();
    assert_eq!(s["gpus"].as_array().unwrap().len(), 1);
    assert!(s["error"].is_string(), "{s}");
}

#[test]
fn an_idle_daemon_seldom_asks_the_driver() {
    let smi = "#!/bin/sh\necho x >>calls\n";
    let d = Daemon::start_with(PLAIN, &[("nvidia-smi", smi)]);
    let calls = |seconds| {
        let count = || {
            std::fs::read_to_string(d.path("calls"))
                .unwrap()
                .lines()
                .count()
        };
        let before = count();
        std::thread::sleep(Duration::from_secs(seconds));
        count() - before
    };
    std::thread::sleep(Duration::from_secs(1));
    let idle = calls(6);
    assert!((2..=4).contains(&idle), "{idle} calls while idle");
    // A job is not kept waiting, and is watched closely.
    let start = Instant::now();
    let id = d.submit(&["--no-gpu"], "sleep 30");
    d.job_state(id, "running");
    assert!(start.elapsed() < Duration::from_secs(3));
    let busy = calls(3);
    assert!(busy >= 6, "{busy} calls with a job");
    d.output(&["cancel", &id.to_string()]);
}

#[test]
fn a_failing_nvidia_smi_leaves_cpu_work_alone() {
    let smi = "#!/bin/sh\necho 'driver mismatch'\nexit 9\n";
    let d = Daemon::start_with(PLAIN, &[("nvidia-smi", smi)]);
    let gpu = d.submit(&["--gpu", "0"], "true");
    let cpu = d.submit(&["--no-gpu"], "true");
    d.job_state(cpu, "done");
    d.job_state(gpu, "queued");
}

#[test]
fn a_failing_systemctl_stops_neither_grants_nor_reaping_nor_sigkill() {
    let (run, ctl) = (SYSTEMD_RUN, SYSTEMCTL);
    let d = Daemon::start_with(PLAIN, &[("systemd-run", run), ("systemctl", ctl)]);
    std::fs::write(d.path("bin/broken"), "").unwrap();
    let quick = d.submit(&["--no-gpu"], "true");
    d.job_state(quick, "done");
    let stubborn = d.submit(&["--no-gpu"], "trap '' TERM; sleep 30");
    d.job_state(stubborn, "running");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(d.output(&["cancel", &stubborn.to_string()]).0, 0);
    let pid = std::fs::read_to_string(d.path(&format!("bin/vramd-job-{stubborn}.service.pid")));
    let pid = pid.unwrap().trim().to_string();
    let start = Instant::now();
    let gone = || {
        let kill = Command::new("sh")
            .args(["-c", &format!("kill -0 -- -{pid}")])
            .stderr(Stdio::null())
            .status();
        !kill.unwrap().success()
    };
    while !gone() {
        assert!(start.elapsed() < Duration::from_secs(10), "not killed");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::fs::remove_file(d.path("bin/broken")).unwrap();
    d.job_state(stubborn, "failed");
}

impl Daemon {
    fn restart(&mut self, signal: &str) {
        let pid = self.child.id().to_string();
        let kill = Command::new("kill").args([signal, &pid]).status();
        assert!(kill.unwrap().success());
        self.child.wait().unwrap();
        self.child = spawn(self.dir.path());
        self.until("daemon back", |_| true);
    }
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[test]
fn leases_keep_their_cards_over_a_restart() {
    for signal in ["-KILL", "-TERM"] {
        let mut d = Daemon::start(PLAIN);
        let mut hold = d.command().args(["hold", "--gpu", "0"]).spawn().unwrap();
        d.job_state(1, "running");
        let mut run = d
            .command()
            .args(["run", "--gpu", "1", "--", "sh", "-c", "sleep 4; exit 7"])
            .spawn()
            .unwrap();
        d.job_state(2, "running");
        d.restart(signal);
        let other = d.submit(&["--gpu", "0"], "true");
        pause(2500);
        let s = d.status().unwrap();
        assert_eq!(job(&s, other)["state"], "queued", "{signal}: {s}");
        assert_eq!(job(&s, 1)["state"], "running", "{signal}: {s}");
        assert_eq!(job(&s, 2)["state"], "running", "{signal}: {s}");
        assert_eq!(run.wait().unwrap().code(), Some(7));
        let s = d.job_state(2, "failed");
        assert_eq!(job(&s, 2)["detail"], "exit 7");
        hold.kill().unwrap();
        hold.wait().unwrap();
        d.job_state(1, "done");
        d.job_state(other, "done");
    }
}

#[test]
fn a_waiting_run_is_still_served_after_a_restart() {
    let mut d = Daemon::start(PLAIN);
    let first = d.submit(&["--gpu", "0"], "sleep 3");
    d.job_state(first, "running");
    let mut waiting = d
        .command()
        .args(["run", "--gpu", "0", "--", "true"])
        .spawn()
        .unwrap();
    d.job_state(2, "queued");
    d.restart("-KILL");
    assert_eq!(waiting.wait().unwrap().code(), Some(0));
    d.job_state(2, "done");
}

#[test]
fn a_stopped_job_that_exits_0_is_not_done() {
    let script = "trap 'exit 0' TERM; echo ready; sleep 30 & wait";
    let d = Daemon::start(PLAIN);
    let ready = |id: u64| {
        d.until("trap set", |_| {
            d.output(&["logs", &id.to_string()]).1.contains("ready")
        });
    };
    let cancelled = d.submit(&["--no-gpu"], script);
    ready(cancelled);
    d.output(&["cancel", &cancelled.to_string()]);
    let s = d.job_state(cancelled, "failed");
    assert_eq!(job(&s, cancelled)["detail"], "cancelled, exit 0");

    let preempted = d.submit(&["--gpu", "0", "--preemptible"], script);
    ready(preempted);
    assert_eq!(d.output(&["hold", "--gpu", "0", "--", "true"]).0, 0);
    let s = d.job_state(preempted, "failed");
    assert_eq!(job(&s, preempted)["detail"], "preempted, exit 0");

    let again = d.submit(&["--gpu", "0", "--requeue"], script);
    ready(again);
    let mut hold = d
        .command()
        .args(["hold", "--gpu", "0", "--", "sleep", "1"])
        .spawn()
        .unwrap();
    d.job_state(again, "queued");
    assert!(hold.wait().unwrap().success());
    d.job_state(again, "running");
    d.output(&["cancel", &again.to_string()]);
}

#[test]
fn a_job_waiting_for_another_card_does_not_keep_the_server_down() {
    let (backend, listen) = (backend(), free_port());
    let d = Daemon::start(&with_server(&backend, &listen));
    for (name, free) in [("up", [2000, 24000]), ("down", [24000, 24000])] {
        std::fs::write(d.path(&format!("{name}.json")), probe(free)).unwrap();
    }
    let service = |s: &Value| s["services"][0]["state"].clone();
    d.until("llm running", |s| service(s) == "running");
    std::fs::write(d.path("probe.json"), probe([2000, 24000])).unwrap();
    let busy = d.submit(&["--gpu", "1"], "sleep 30");
    let queued = d.submit(&["--gpu", "1"], "true");
    let render = d.submit(&["--gpu", "0", "--vram", "8G"], "sleep 1");
    d.job_state(render, "done");
    d.until("llm back", |s| service(s) == "running");
    assert_eq!(job(&d.status().unwrap(), queued)["state"], "queued");
    let log = std::fs::read_to_string(d.path("control.log")).unwrap();
    assert_eq!(log, "down\nup\n");
    for id in [queued, busy] {
        d.output(&["cancel", &id.to_string()]);
    }
    d.job_state(busy, "failed");
}

/// A resident server nobody answers for.
fn dead_server(start: &str, stop: &str, timeout_s: u64) -> String {
    format!(
        "{PLAIN}\n[[service]]\nname = 'llm'\ngpus = [0]\nvram = '20000M'\nlisten = '{}'\n\
         backend = '{}'\nresident = true\nstart_timeout_s = {timeout_s}\n\
         control = {{ command = {{ start = ['sh', '-c', '{start}'], stop = ['sh', '-c', '{stop}'] }} }}\n",
        free_port(),
        free_port()
    )
}

#[test]
fn a_hung_stop_after_a_failed_start_does_not_wedge_the_server() {
    let d = Daemon::start(&dead_server("false", "exec sleep 60", 1));
    let s = d.until("given up", |s| s["services"][0]["state"] == "stopped");
    let detail = s["services"][0]["detail"].to_string();
    assert!(
        detail.contains("start failed") && detail.contains("stop failed (try 3/3): timed out"),
        "{detail}"
    );
}

#[test]
fn a_server_still_loading_over_a_restart_is_not_started_again() {
    let mut d = Daemon::start(&dead_server("echo up >> control.log", "true", 60));
    d.until("starting", |s| s["services"][0]["state"] == "starting");
    d.until("start ran", |_| d.path("control.log").exists());
    d.restart("-KILL");
    let id = d.submit(&["--gpu", "0"], "true");
    pause(3000);
    let s = d.status().unwrap();
    assert_eq!(s["services"][0]["state"], "starting", "{s}");
    assert_eq!(job(&s, id)["state"], "queued", "{s}");
    let log = std::fs::read_to_string(d.path("control.log")).unwrap();
    assert_eq!(log, "up\n");
}

#[test]
fn a_job_that_ends_late_stays_in_the_history() {
    let d = Daemon::start(PLAIN);
    let old = d.submit(&["--gpu", "1"], "sleep 60");
    let blocker = d.submit(&["--gpu", "0"], "sleep 60");
    d.job_state(blocker, "running");
    for _ in 0..105 {
        let id = d.submit(&["--gpu", "0"], "true");
        d.output(&["cancel", &id.to_string()]);
    }
    d.output(&["cancel", &old.to_string()]);
    let s = d.until("old ended", |s| job(s, old)["state"] != "stopping");
    assert_eq!(job(&s, old)["state"], "failed", "{s}");
    assert_eq!(jobs(&s), 101);
    d.output(&["cancel", &blocker.to_string()]);
}

/// Enough of systemd: `systemd-run` starts a process group, `systemctl` says
/// whether it lives, and the machine is rebooting while `rebooting` exists.
const FAKE_RUN: &str = r#"#!/bin/sh
dir=$(dirname "$0")
for a; do case $a in --unit=*) unit=${a#--unit=} ;; esac; done
while [ "$1" != -- ]; do shift; done; shift
n=$#
while [ $n -gt 0 ]; do
  a=$(printf '%s' "$1" | sed 's/\$\$/$/g'); shift; set -- "$@" "$a"; n=$((n - 1))
done
setsid "$@" >/dev/null 2>&1 &
echo $! > "$dir/$unit.pid"
"#;

const FAKE_CTL: &str = r#"#!/bin/sh
dir=$(dirname "$0")
case "$*" in *is-system-running)
  [ -e "$dir/rebooting" ] && echo stopping
  exit 0 ;;
esac
case $2 in
  show)
    shift 8
    for u; do
      state=inactive
      kill -0 "$(cat "$dir/$u.pid")" 2>/dev/null && state=active
      printf 'Id=%s\nActiveState=%s\nControlGroup=\n\n' "$u" "$state"
    done ;;
  kill) kill -s "${4#SIG}" -- "-$(cat "$dir/$5.pid")" ;;
esac
"#;

#[test]
fn a_job_ended_by_a_reboot_is_queued_again() {
    let mut d = Daemon::start_with(PLAIN, &[("systemd-run", FAKE_RUN), ("systemctl", FAKE_CTL)]);
    let id = d.submit(
        &["--no-gpu", "--requeue"],
        "[ -e again ] && exit 0; : > again; sleep 1; exit 143",
    );
    d.until("job started", |_| d.path("again").exists());
    std::fs::write(d.path("bin/rebooting"), "").unwrap();
    let queued = d.submit(&["--no-gpu"], "true");
    d.until("first run over", |_| d.path("state/jobs/1.exit").exists());
    pause(1500);
    let s = d.status().unwrap();
    assert_ne!(job(&s, id)["state"], "failed", "{s}");
    assert_eq!(job(&s, queued)["state"], "queued", "{s}");
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    std::fs::remove_file(d.path("bin/rebooting")).unwrap();
    std::fs::write(d.path("state/boot_id"), "an earlier boot").unwrap();
    d.child = spawn(d.dir.path());
    d.job_state(id, "done");
    d.job_state(queued, "done");
}

fn kill9(d: &mut Daemon) {
    d.child.kill().unwrap();
    d.child.wait().unwrap();
}

/// Every job in the history, by paging through it.
fn history(d: &Daemon, flags: &[&str]) -> Vec<Value> {
    let mut all: Vec<Value> = Vec::new();
    loop {
        let before = all
            .last()
            .map_or(u32::MAX.into(), |j| j["id"].as_u64().unwrap());
        let before = before.to_string();
        let mut args = vec!["history", "--json", "--limit", "7", "--before", &before];
        args.extend_from_slice(flags);
        let (code, out) = d.output(&args);
        assert_eq!(code, 0, "history failed");
        let page: Vec<Value> = serde_json::from_str(&out).unwrap();
        if page.is_empty() {
            return all;
        }
        all.extend(page);
    }
}

fn busy(status: &Value) -> bool {
    let jobs = status["jobs"].as_array().unwrap();
    jobs.iter()
        .any(|j| j["state"] != "done" && j["state"] != "failed")
}

/// `kill -9` the daemon at random moments while jobs are submitted, run and
/// cancelled: none that was acknowledged is lost, and none runs twice.
fn crash(rounds: u32) {
    let mut d = Daemon::start(PLAIN);
    let mut random = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64 | 1;
    println!("seed {random}");
    let mut below = move |n: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % n
    };
    // (id, name) of acknowledged submissions, and ids of acknowledged cancels.
    let (mut acked, mut cancelled) = (Vec::new(), Vec::new());
    for round in 0..rounds {
        let dir = d.dir.path().to_path_buf();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let delay = Duration::from_millis(below(250));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 0..1000 {
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let name = format!("j{round}-{n}");
                    let script = format!("echo x >> ran.{name}");
                    let card: &[&str] = match n % 3 {
                        0 => &["--gpu", "0"],
                        _ => &["--no-gpu"],
                    };
                    let out = command(&dir)
                        .args(["submit", "--name", &name, "--ram", "100M", "--cpus", "1"])
                        .args(card)
                        .args(["--", "sh", "-c", &script])
                        .stderr(Stdio::null())
                        .output()
                        .unwrap();
                    let Ok(id) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() else {
                        continue;
                    };
                    acked.push((id, name));
                    if n % 4 == 3 {
                        let cancel = command(&dir)
                            .args(["cancel", &id.to_string()])
                            .stderr(Stdio::null())
                            .status();
                        if cancel.unwrap().success() {
                            cancelled.push(id);
                        }
                    }
                }
            });
            std::thread::sleep(delay);
            kill9(&mut d);
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        d.child = spawn(d.dir.path());
        d.until("daemon back", |_| true);
    }
    d.until("all over", |s| !busy(s));
    let past = history(&d, &[]);
    let ran = |name: &str| {
        let text = std::fs::read_to_string(d.path(&format!("ran.{name}")));
        text.map_or(0, |t| t.lines().count())
    };
    for job in &past {
        assert!(ran(job["name"].as_str().unwrap()) <= 1, "ran twice: {job}");
    }
    for (id, name) in &acked {
        let job = past.iter().find(|j| j["id"] == *id);
        let job = job.unwrap_or_else(|| panic!("job {id} {name} was lost"));
        assert_eq!(job["name"], name.as_str());
        match job["state"].as_str().unwrap() {
            "done" => assert_eq!(ran(name), 1, "{job}"),
            "cancelled" => {}
            // Killed between recording the start and having started.
            _ => assert_eq!(job["detail"], "killed", "{job}"),
        }
        if cancelled.contains(id) {
            assert_eq!(job["state"], "cancelled", "{job}");
        }
    }
    let killed = past.iter().filter(|j| j["detail"] == "killed").count();
    println!(
        "{rounds} kills, {} acknowledged, {} cancels, {killed} killed at their start",
        acked.len(),
        cancelled.len()
    );
    assert!(acked.len() > rounds as usize, "hardly any load");
    assert!(killed <= rounds as usize);
}

#[test]
fn kill_9_loses_no_job_and_runs_none_twice() {
    crash(20);
}

/// `cargo test --test e2e kill_9 -- --ignored --nocapture`
#[test]
#[ignore = "takes a minute or two"]
fn kill_9_at_200_points() {
    crash(200);
}

/// The most a file of the daemon may grow to; 0 is as good as a full disk.
fn file_limit(d: &Daemon, bytes: libc::rlim_t) {
    let limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: libc::RLIM_INFINITY,
    };
    let pid = d.child.id() as libc::pid_t;
    // SAFETY: the limit outlives the call, and no old one is asked for.
    let r = unsafe { libc::prlimit(pid, libc::RLIMIT_FSIZE, &limit, std::ptr::null_mut()) };
    assert_eq!(r, 0, "prlimit");
}

/// A daemon whose writes past the file limit fail instead of killing it.
fn start_limitable() -> Daemon {
    let mut d = Daemon::start(PLAIN);
    kill9(&mut d);
    let inner = command(d.dir.path());
    let mut shell = Command::new("sh");
    shell
        .args(["-c", r#"trap "" XFSZ; exec "$0" daemon"#, BIN])
        .current_dir(d.dir.path())
        .stderr(Stdio::null());
    for (name, value) in inner.get_envs() {
        if let Some(value) = value {
            shell.env(name, value);
        }
    }
    d.child = shell.spawn().unwrap();
    d.until("daemon up", |_| true);
    d
}

#[test]
fn a_cancel_that_a_full_disk_kept_from_being_recorded_is_lost_with_the_daemon() {
    let mut d = start_limitable();
    let id = d.submit(
        &["--no-gpu"],
        "trap '' TERM; echo up; sleep 30 & wait; wait",
    );
    d.until("started", |_| {
        d.output(&["logs", &id.to_string()]).1.contains("up")
    });
    file_limit(&d, 0);
    assert_eq!(d.output(&["cancel", &id.to_string()]).0, 2);
    let s = d.until("killed", |s| job(s, id)["state"] == "failed");
    assert_eq!(job(&s, id)["detail"], "cancelled");
    // Nothing on disk says why it ended, so nothing is made up.
    d.restart("-KILL");
    let past = history(&d, &[]);
    assert_eq!(
        (&past[0]["state"], &past[0]["detail"]),
        (&"failed".into(), &"killed".into())
    );
}

#[test]
fn a_full_disk_refuses_new_work_keeps_killing_and_recovers() {
    let mut d = start_limitable();
    let running = d.submit(&["--gpu", "0", "--time", "1h"], "echo up; exec sleep 30");
    let queued = d.submit(&["--gpu", "0"], "true");
    d.job_state(running, "running");
    d.until("started", |_| {
        d.output(&["logs", &running.to_string()]).1.contains("up")
    });
    d.until("estimate", |s| {
        job(s, queued)["estimated_start_at"].is_u64()
    });

    file_limit(&d, 0);
    let refused = d
        .command()
        .args(["submit", "--no-gpu", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
    // Cancelled and killed all the same, though that cannot be recorded.
    assert_eq!(d.output(&["cancel", &running.to_string()]).0, 2);
    let s = d.until("killed", |s| job(s, running)["state"] == "failed");
    let error = s["error"].as_str().unwrap_or_default();
    assert!(error.contains("cannot write the database"), "{s}");
    pause(1500);
    let s = d.status().unwrap();
    assert_eq!(job(&s, queued)["state"], "queued", "{s}");
    // Nothing starts, so no start is foreseen.
    assert!(job(&s, queued)["estimated_start_at"].is_null(), "{s}");
    assert!(!d.path(&format!("state/jobs/{queued}.log")).exists());
    assert_eq!(jobs(&s), 2, "{s}");

    file_limit(&d, libc::RLIM_INFINITY);
    d.job_state(queued, "done");
    let s = d.status().unwrap();
    assert!(s["error"].is_null(), "{s}");
    d.job_state(d.submit(&["--no-gpu"], "true"), "done");
    d.restart("-KILL");
    let past = history(&d, &["--state", "cancelled"]);
    assert_eq!(past.len(), 1);
    assert_eq!(past[0]["id"], running);
}

#[test]
fn wait_knows_the_exit_code_that_a_full_disk_kept_from_being_recorded() {
    let d = start_limitable();
    let script = "while [ ! -e go ]; do sleep 0.1; done; exit $((3 + ${VRAMD_ARRAY_INDEX:-0}))";
    let one = d.submit(&["--no-gpu"], script);
    let array = d.submit(&["--no-gpu", "--array", "1-2"], script);
    for id in [one, array, array + 1] {
        d.job_state(id, "running");
    }
    file_limit(&d, 0);
    // The jobs write to a disk that is not full: only the daemon is limited.
    std::fs::write(d.path("go"), "").unwrap();
    let said = (3, format!("job {one}: failed (exit 3)\n"));
    assert_eq!(d.wait(&[&one.to_string()]), said);
    assert_eq!(d.wait(&[&array.to_string(), "--array"]).0, 4);
    let s = d.status().unwrap();
    assert!(s["error"].is_string(), "{s}");
}

#[test]
fn a_job_that_a_full_disk_kept_from_starting_waits_and_runs_once() {
    let d = Daemon::start(PLAIN);
    // The disk is full only after the start was recorded.
    let pid = d.path("state/vramd-job-1.service.pid");
    std::os::unix::fs::symlink("/dev/full", &pid).unwrap();
    let id = d.submit(&["--no-gpu"], "echo ran");
    assert_eq!(id, 1);
    d.until("waiting", |s| {
        job(s, id)["detail"] == "waiting: the disk is full"
    });
    pause(1000);
    std::fs::remove_file(&pid).unwrap();
    d.job_state(id, "done");
    assert_eq!(d.output(&["logs", "1"]).1, "ran\n");
}

#[test]
fn old_jobs_are_pruned_with_their_logs_and_the_database_can_be_backed_up() {
    let mut d = Daemon::start(PLAIN);
    let old = d.submit(&["--no-gpu"], "echo old");
    d.job_state(old, "done");
    let new = d.submit(&["--no-gpu"], "echo new");
    d.job_state(new, "done");
    let log = |id: u64| d.dir.path().join(format!("state/jobs/{id}.log"));
    let (old_log, new_log) = (log(old), log(new));

    let past = history(&d, &[]);
    assert_eq!(past.len(), 2);
    assert_eq!(past[0]["id"], new);
    assert!(past[0]["user"].is_string() && past[0]["ended"].is_u64());
    assert_eq!(d.output(&["admin", "backup", "copy.db"]).0, 0);
    assert_eq!(d.output(&["admin", "backup", "copy.db"]).0, 2);
    let copy = vramd::store::Store::open(&d.path("copy.db")).unwrap();
    assert!(copy.job(old).unwrap().is_some());

    kill9(&mut d);
    let db = rusqlite::Connection::open(d.path("state/vramd.db")).unwrap();
    let age = "UPDATE job SET ended = ended - 31 * 86400 WHERE id = ?1";
    db.execute(age, [old]).unwrap();
    drop(db);
    d.child = spawn(d.dir.path());
    d.until("pruned", |s| job(s, old).is_null());
    assert!(!old_log.exists() && new_log.exists());
    assert_eq!(history(&d, &[]).len(), 1);
}

#[test]
fn version_1_state_is_set_aside_but_unfinished_jobs_are_not_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::write(dir.path().join("probe.json"), probe([24000, 24000])).unwrap();
    std::fs::write(dir.path().join("config.toml"), PLAIN).unwrap();
    let v1 = r#"[{"id":7,"state":"done"},{"id":9,"state":"queued"}]"#;
    std::fs::write(state.join("jobs.json"), v1).unwrap();
    std::fs::write(state.join("last_id"), "41").unwrap();
    let out = command(dir.path()).arg("daemon").output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("unfinished jobs") && err.contains("[9]"));
    assert_eq!(
        std::fs::read_to_string(state.join("jobs.json")).unwrap(),
        v1
    );

    std::fs::write(state.join("jobs.json"), v1.replace("queued", "failed")).unwrap();
    let child = spawn(dir.path());
    let d = Daemon { dir, child };
    d.until("daemon up", |_| true);
    assert_eq!(d.submit(&["--no-gpu"], "true"), 42);
    assert!(state.join("jobs.json.v1").exists() && !state.join("jobs.json").exists());
}

/// One raw request as user `uid`; uid 0 is an admin. Only the status line and
/// the body matter, so no two answers differ by their date.
fn request(d: &Daemon, uid: u32, method: &str, path: &str, body: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(d.path("sock")).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: vramd\r\nx-vramd-uid: {uid}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    let _ = s.write_all(body.as_bytes());
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
    format!("{}\n{body}", head.lines().next().unwrap_or(""))
}

const ALICE: u32 = 2001;
const BOB: u32 = 2002;

#[test]
fn every_route_answers_only_for_your_own_jobs() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    let submit = |uid, name: &str, script: &str, priority: i32| {
        let body = format!(
            r#"{{"kind":"submit","name":"{name}","class":"batch","priority":{priority},"cmd":["sh","-c","{script}"],"cwd":"/","env":[["SECRET","hunter2"]],"request":{{"gpus":{{"pinned":[0]}},"vram_mib":0,"ram_mib":100,"cpus":1,"exclusive":true}}}}"#
        );
        request(&d, uid, "POST", "/v1/jobs", &body)
    };
    assert!(submit(
        ALICE,
        "alices-secret-name",
        "echo alices-output; sleep 30",
        0
    )
    .contains("\"id\":1"));
    assert!(submit(ALICE, "alices-waiting", "true", 0).contains("\"id\":2"));
    d.until("started", |_| {
        d.output(&["logs", "1"]).1.contains("alices-output")
    });

    // Bob learns that a card is taken, and nothing else.
    let seen = request(&d, BOB, "GET", "/v1/status", "");
    for secret in ["alice", "hunter2", "2001", "jobs/1.log", "submit"] {
        assert!(!seen.contains(secret), "{secret}: {seen}");
    }
    let s: Value = serde_json::from_str(seen.split_once('\n').unwrap().1).unwrap();
    assert_eq!(jobs(&s), 1, "{s}");
    let taken = &s["jobs"][0];
    assert_eq!(
        (&taken["id"], &taken["state"]),
        (&0.into(), &"running".into())
    );
    assert!(request(&d, BOB, "GET", "/v1/history?limit=100", "").ends_with("[]"));

    // Acting on her jobs, running or queued, answers as for one that never was.
    for (method, path, body) in [
        ("DELETE", "/v1/jobs/{}", ""),
        ("POST", "/v1/jobs/{}/exit", r#"{"code":0}"#),
        ("GET", "/v1/jobs/{}/log", ""),
        ("GET", "/v1/jobs/{}/log?follow=true", ""),
        ("GET", "/v1/jobs/{}/why", ""),
        ("POST", "/v1/lease/{}", r#"{"waiting":false}"#),
    ] {
        let none = request(&d, BOB, method, &path.replace("{}", "999"), body);
        assert!(
            none.starts_with("HTTP/1.1 400") && none.contains("no such job"),
            "{none}"
        );
        for id in ["1", "2"] {
            let hers = request(&d, BOB, method, &path.replace("{}", id), body);
            assert_eq!(hers, none, "{method} {path} {id}");
        }
    }
    let s = d.status().unwrap();
    assert_eq!(job(&s, 1)["state"], "running", "{s}");
    assert_eq!(job(&s, 2)["state"], "queued", "{s}");

    // Admin only.
    let copy = format!(r#"{{"path":"{}"}}"#, d.path("copy.db").display());
    assert!(request(&d, BOB, "POST", "/v1/admin/backup", &copy).contains("only an admin"));
    assert!(!d.path("copy.db").exists());
    assert!(submit(BOB, "x", "true", 1).contains("needs an admin"));
    let lease = r#"{"kind":"run","name":"x","class":"batch","priority":1,"cmd":["true"],"request":{"gpus":"none","vram_mib":0,"ram_mib":100,"cpus":1}}"#;
    assert!(request(&d, BOB, "POST", "/v1/lease", lease).contains("needs an admin"));

    // Hers to see and end.
    assert!(request(&d, ALICE, "GET", "/v1/status", "").contains("alices-waiting"));
    assert!(request(&d, ALICE, "GET", "/v1/jobs/1/log", "").contains("alices-output"));
    assert!(request(&d, ALICE, "DELETE", "/v1/jobs/2", "").starts_with("HTTP/1.1 204"));
    assert!(request(&d, ALICE, "GET", "/v1/history?limit=100", "").contains("alices-waiting"));
    // And an admin's.
    let all = request(&d, 0, "GET", "/v1/status", "");
    assert!(
        all.contains("alices-secret-name") && all.contains(r#""user":"2001""#),
        "{all}"
    );
    assert!(request(&d, 0, "POST", "/v1/admin/backup", &copy).starts_with("HTTP/1.1 204"));
    assert!(request(&d, 0, "DELETE", "/v1/jobs/1", "").starts_with("HTTP/1.1 204"));
    d.job_state(1, "failed");
}

#[test]
fn oversized_requests_and_names_are_refused() {
    let d = Daemon::start(PLAIN);
    let cpu = r#"{"gpus":"none","vram_mib":0,"ram_mib":100,"cpus":1}"#;
    let huge = ask(cpu).replace("\"true\"", &format!("\"{}\"", "a".repeat(1 << 20)));
    assert!(request(&d, BOB, "POST", "/v1/jobs", &huge).starts_with("HTTP/1.1 413"));
    for name in ["n".repeat(129), "a\\u001b[2J".into()] {
        let body = ask(cpu).replace("\"name\":\"x\"", &format!("\"name\":\"{name}\""));
        assert!(request(&d, BOB, "POST", "/v1/jobs", &body).contains("the name must"));
    }
    assert_eq!(jobs(&d.status().unwrap()), 0);
}

#[test]
fn logs_follow_to_the_end_and_a_log_too_large_stops_the_job() {
    let d = Daemon::start("[daemon]\ndashboard = ''\ngrace_s = 2\nmax_log = '1M'\n");
    let id = d.submit(&["--no-gpu"], "echo one; sleep 1; echo two");
    let (code, out) = d.output(&["logs", "-f", &id.to_string()]);
    assert_eq!((code, out.as_str()), (0, "one\ntwo\n"));
    let id = d.submit(&["--no-gpu"], "head -c 1500000 /dev/zero; sleep 30");
    let s = d.job_state(id, "failed");
    let detail = job(&s, id)["detail"].to_string();
    assert!(detail.contains("log larger than max_log"), "{detail}");
    // More than one read, all of it.
    assert!(d.output(&["logs", &id.to_string()]).1.len() >= 1_500_000);
}

#[test]
fn a_log_too_large_kills_at_once_a_job_that_ignores_sigterm() {
    let d = Daemon::start("[daemon]\ndashboard = ''\ngrace_s = 60\nmax_log = '1M'\n");
    let id = d.submit(
        &["--no-gpu"],
        "trap '' TERM; head -c 1500000 /dev/zero; sleep 90",
    );
    // Waits less than the grace period.
    d.job_state(id, "failed");
}

// Enough of systemd: `run` starts a process group, `kill` signals it, `show`
// fails while the file `broken` exists, and llm.service is always active.
const SYSTEMD_RUN: &str = r#"#!/bin/sh
dir=$(dirname "$0")
for a; do case $a in
  --unit=*) unit=${a#--unit=} ;;
  TimeoutStopSec=*) echo "$a" >> "$dir/stop-timeouts" ;;
esac; done
while [ "$1" != -- ]; do shift; done; shift
n=$#
while [ $n -gt 0 ]; do
  a=$(printf '%s' "$1" | sed 's/\$\$/$/g'); shift; set -- "$@" "$a"; n=$((n - 1))
done
setsid "$@" >/dev/null 2>&1 &
echo $! > "$dir/$unit.pid"
"#;
const SYSTEMCTL: &str = r#"#!/bin/sh
dir=$(dirname "$0")
case $2 in
  start) [ -e "$dir/stopped" ] || exit 0; rm -f "$dir/stopped"; echo start >> "$dir/control.log"; cp "$dir/../up.json" "$dir/../probe.json" ;;
  stop) touch "$dir/stopped"; echo stop >> "$dir/control.log"; cp "$dir/../down.json" "$dir/../probe.json" ;;
  show)
    [ -e "$dir/broken" ] && exit 1
    shift 8
    for u; do
      state=inactive
      [ "$u" = llm.service ] && [ ! -e "$dir/stopped" ] && state=active
      kill -0 "$(cat "$dir/$u.pid" 2>/dev/null)" 2>/dev/null && state=active
      printf 'Id=%s\nActiveState=%s\nControlGroup=\n\n' "$u" "$state"
    done ;;
  kill) kill -s "${4#SIG}" -- "-$(cat "$dir/$5.pid")" ;;
esac
"#;

const FULL: u64 = 20_000;

#[derive(Clone, Copy, PartialEq)]
enum Mood {
    Works,
    Refuses,
    Lies,
}

/// A fake elastic server on card 0 of the fake machine, or on both.
#[derive(Clone)]
struct Llm {
    /// Where the fake probe is, once known.
    dir: Arc<Mutex<PathBuf>>,
    resizes: Arc<AtomicUsize>,
    /// Non-zero: refuses to resize, whatever its mood.
    refusing: Arc<AtomicUsize>,
    /// What it can use of each of its cards: something else has the rest.
    room: &'static [u64],
}

/// The probe while the server has these sizes on its cards.
fn holding(room: &[u64], sizes: &[u64]) -> String {
    let (mut free, mut processes) = ([24000, 24000], Vec::new());
    for (i, size) in sizes.iter().enumerate() {
        free[i] = room[i] - size;
        processes.push(format!(
            r#"{{"uuid":"GPU-{i}","pid":1,"used_mib":{size},"cgroup":"/x/llm.service"}}"#
        ));
    }
    let processes = format!(r#"{{"processes":[{}],"#, processes.join(","));
    probe(free).replacen('{', &processes, 1)
}

impl Llm {
    fn report(&self, size: u64) {
        self.report_each(&vec![size; self.room.len()]);
    }

    fn report_each(&self, sizes: &[u64]) {
        let dir = self.dir.lock().unwrap().clone();
        std::fs::write(dir.join("probe.new"), holding(self.room, sizes)).unwrap();
        std::fs::rename(dir.join("probe.new"), dir.join("probe.json")).unwrap();
    }

    /// Answers nothing without its key; `/slow` after three seconds.
    fn serve(&self, mood: Mood, request: &str) -> &'static str {
        if !request.contains("authorization: Bearer llm-key\r\n") {
            return "401 Unauthorized";
        }
        if request.starts_with("POST /v1/vram") {
            self.resizes.fetch_add(1, SeqCst);
            if self.refusing.load(SeqCst) > 0 {
                return "400 Bad Request";
            }
            match mood {
                Mood::Refuses => return "400 Bad Request",
                Mood::Lies => {}
                Mood::Works => {
                    let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
                    let body: Value = serde_json::from_str(body).unwrap();
                    let free = body["reserve_mib"].as_u64();
                    let size = |room: &u64| free.map_or(FULL, |f| (room - f).min(FULL));
                    self.report_each(&self.room.iter().map(size).collect::<Vec<_>>());
                }
            }
        }
        if request.starts_with("GET /health") && self.dir.lock().unwrap().join("sick").exists() {
            return "503 Service Unavailable";
        }
        if request.contains(" /slow ") {
            std::thread::sleep(Duration::from_secs(3));
        }
        "200 OK"
    }
}

fn elastic(mood: Mood) -> (Daemon, Llm, String) {
    elastic_on(&[24000], mood)
}

fn elastic_on(room: &'static [u64], mood: Mood) -> (Daemon, Llm, String) {
    use std::io::{Read, Write};
    let llm = Llm {
        dir: Arc::default(),
        resizes: Arc::default(),
        refusing: Arc::default(),
        room,
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (backend, listen) = (listener.local_addr().unwrap().to_string(), free_port());
    let server = llm.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let server = server.clone();
            std::thread::spawn(move || {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n > 0 {
                    let status = server.serve(mood, &String::from_utf8_lossy(&buf[..n]));
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"
                    );
                }
            });
        }
    });
    let cards: Vec<usize> = (0..room.len()).collect();
    let config = format!(
        "{PLAIN}\n[[service]]\nname = 'llm'\ngpus = {cards:?}\nvram = '{FULL}M'\nlisten = '{listen}'\n\
         remote_listen = '{}'\n\
         backend = '{backend}'\nresident = true\nidle_yield_s = 1\nmax_hold_s = 60\n\
         control = {{ systemd = 'llm.service' }}\nmin_vram = '6000M'\n\
         backend_key_file = 'llm.key'\n\
         block_paths = ['/unload']\n\
         resize = {{ http = {{ path = '/v1/vram', body = '{{\"reserve_mib\":{{free_mib}}}}' }} }}\n\
         restore = {{ http = {{ path = '/v1/vram', body = '{{\"reserve_mib\":null}}' }} }}\n",
        free_port().replace("127.0.0.1", "0.0.0.0")
    );
    let tools = [("systemd-run", SYSTEMD_RUN), ("systemctl", SYSTEMCTL)];
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("llm.key"), "llm-key\n").unwrap();
    let d = Daemon::start_in(dir, &config, &tools);
    *llm.dir.lock().unwrap() = d.dir.path().to_path_buf();
    let full = holding(room, &vec![FULL; room.len()]);
    std::fs::write(d.path("up.json"), full).unwrap();
    std::fs::write(d.path("down.json"), probe([24000, 24000])).unwrap();
    llm.report(FULL);
    d.until("llm running", |s| s["services"][0]["state"] == "running");
    (d, llm, listen)
}

fn size(s: &Value) -> u64 {
    s["services"][0]["current_mib"].as_u64().unwrap()
}

fn control_log(d: &Daemon) -> String {
    std::fs::read_to_string(d.path("bin/control.log")).unwrap_or_default()
}

/// An 8 GiB job that will not wait for the server to be idle.
fn job_beside(d: &Daemon, seconds: u32) -> u64 {
    job_on(d, "0", "8G", seconds)
}

fn job_on(d: &Daemon, card: &str, vram: &str, seconds: u32) -> u64 {
    let flags = ["--gpu", card, "--vram", vram, "--class", "interactive"];
    d.submit(&flags, &format!("sleep {seconds}"))
}

fn through(listen: &str, path: &'static str) -> std::thread::JoinHandle<String> {
    let method = if path == "/health" { "GET" } else { "POST" };
    ask_through(listen, method, path)
}

fn ask_through(
    listen: &str,
    method: &'static str,
    path: &'static str,
) -> std::thread::JoinHandle<String> {
    use std::io::{Read, Write};
    let listen = listen.to_string();
    std::thread::spawn(move || {
        let mut s = std::net::TcpStream::connect(listen).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nhost: localhost\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    })
}

#[test]
fn a_job_fits_by_shrinking_and_the_server_grows_back() {
    let (d, _llm, listen) = elastic(Mood::Works);
    let flying = through(&listen, "/slow");
    d.until("in flight", |s| s["services"][0]["in_flight"] == 1);
    let id = job_beside(&d, 3);
    d.until("resizing", |s| s["services"][0]["state"] == "resizing");
    // Up, though held; and its control routes are not for clients.
    let health = through(&listen, "/health").join().unwrap();
    assert!(health.contains("resizing"), "{health}");
    let reserved = through(&listen, "/v1/vram").join().unwrap();
    assert!(reserved.starts_with("HTTP/1.1 403"), "{reserved}");
    let blocked = through(&listen, "/unload").join().unwrap();
    assert!(blocked.starts_with("HTTP/1.1 403"), "{blocked}");
    let held = through(&listen, "/v1/x");
    d.until("held", |s| s["services"][0]["waiting"] == 1);
    for answer in [flying.join().unwrap(), held.join().unwrap()] {
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    }
    let s = d.job_state(id, "running");
    assert!(size(&s) < 16_000, "{s}");
    assert_eq!(s["services"][0]["vram_mib"], FULL);
    d.until("grown back", |s| {
        job(s, id)["state"] == "done" && size(s) == FULL
    });
    assert_eq!(control_log(&d), "");
    let log = std::fs::read_to_string(d.path("daemon.log")).unwrap();
    assert!(!log.contains("llm-key"), "{log}");
}

/// Asks again and again, never quiet for the second after which it may stop.
fn keep_asking(
    listen: &str,
    method: &'static str,
) -> (Arc<AtomicUsize>, std::thread::JoinHandle<usize>) {
    let (listen, stop) = (listen.to_string(), Arc::new(AtomicUsize::new(0)));
    let until = stop.clone();
    let asking = std::thread::spawn(move || {
        let mut answered = 0;
        while until.load(SeqCst) == 0 {
            let answer = ask_through(&listen, method, "/v1/x").join().unwrap();
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            answered += 1;
            std::thread::sleep(Duration::from_millis(100));
        }
        answered
    });
    (stop, asking)
}

#[test]
fn a_batch_job_shrinks_a_server_in_use_but_does_not_stop_it() {
    let (d, _llm, listen) = elastic(Mood::Works);
    let (stop, asking) = keep_asking(&listen, "POST");
    let big = d.submit(&["--gpu", "0", "--vram", "20G"], "true");
    let s = d.until("in use", |s| {
        job(s, big)["detail"] == "waiting for GPU memory (llm is in use)"
    });
    assert_eq!(size(&s), FULL);
    d.output(&["cancel", &big.to_string()]);
    let small = d.submit(&["--gpu", "0", "--vram", "8G"], "sleep 1");
    let s = d.job_state(small, "running");
    assert!(size(&s) < 16_000, "{s}");
    d.until("grown back", |s| {
        job(s, small)["state"] == "done" && size(s) == FULL
    });
    stop.store(1, SeqCst);
    assert!(asking.join().unwrap() > 5);
    assert_eq!(control_log(&d), "");
}

#[test]
fn looking_at_a_server_does_not_keep_it_from_yielding() {
    let (d, _llm, listen) = elastic(Mood::Works);
    let (stop, asking) = keep_asking(&listen, "GET");
    let big = d.submit(&["--gpu", "0", "--vram", "20G"], "sleep 2");
    let s = d.job_state(big, "running");
    // Held like any other, but nobody the server has to come back for.
    assert_eq!(s["services"][0]["waiting"], 0);
    d.job_state(big, "done");
    d.until("back", |s| s["services"][0]["state"] == "running");
    stop.store(1, SeqCst);
    asking.join().unwrap();
    assert_eq!(control_log(&d), "stop\nstart\n");
}

#[test]
fn a_batch_job_does_not_hold_up_requests_for_long() {
    let (d, llm, listen) = elastic(Mood::Works);
    let config = std::fs::read_to_string(d.path("config.toml")).unwrap();
    // A second of it is left to wait for the requests in flight.
    let short = config.replace("max_hold_s = 60", "max_hold_s = 36");
    assert_eq!(reload(&d, &short).0, 0);
    let flying = through(&listen, "/slow");
    d.until("in flight", |s| s["services"][0]["in_flight"] == 1);
    let id = d.submit(&["--gpu", "0", "--vram", "8G"], "sleep 1");
    d.until("resizing", |s| s["services"][0]["state"] == "resizing");
    let s = d.until("given up", |s| s["services"][0]["state"] == "running");
    assert_eq!(
        (&s["services"][0]["in_flight"], size(&s)),
        (&1.into(), FULL)
    );
    assert_eq!(job(&s, id)["state"], "queued");
    assert_eq!(llm.resizes.load(SeqCst), 0);
    // Then in the first quiet moment, without a stop.
    d.job_state(id, "running");
    assert!(flying.join().unwrap().starts_with("HTTP/1.1 200"));
    d.until("grown back", |s| {
        job(s, id)["state"] == "done" && size(s) == FULL
    });
    assert_eq!(control_log(&d), "");
}

#[test]
fn a_batch_job_waits_until_a_server_that_will_not_shrink_is_idle() {
    let (d, _llm, listen) = elastic(Mood::Refuses);
    let (stop, asking) = keep_asking(&listen, "POST");
    let id = d.submit(&["--gpu", "0", "--vram", "8G"], "true");
    d.until("in use", |s| {
        job(s, id)["detail"] == "waiting for GPU memory (llm is in use)"
    });
    assert_eq!(control_log(&d), "");
    stop.store(1, SeqCst);
    asking.join().unwrap();
    d.job_state(id, "done");
    d.until("back", |s| s["services"][0]["state"] == "running");
    assert_eq!(control_log(&d), "stop\nstart\n");
}

#[test]
fn gpu_memory_used_outside_vramd_is_shown() {
    let d = Daemon::start(PLAIN);
    let process = |pid: u32, mib: u32, name: &str| {
        format!(r#"{{"uuid":"GPU-1","pid":{pid},"used_mib":{mib},"name":"{name}","cgroup":"/x"}}"#)
    };
    let list = [process(7, 5120, "blender"), process(8, 100, "desktop")].join(",");
    let with = format!(r#"{{"processes":[{list}],"#);
    let probe = probe([24000, 18000]).replacen('{', &with, 1);
    std::fs::write(d.path("probe.json"), probe).unwrap();
    let s = d.until("seen", |s| s["outside"][0]["pid"] == 7);
    assert_eq!(s["outside"].as_array().unwrap().len(), 1, "{s}");
    let (_, out) = d.output(&["status"]);
    let line = "WARNING: blender (pid 7) uses 5.0G of gpu1 outside vramd";
    assert!(out.contains(line), "{out}");
}

/// The same server on two addresses: for this machine without keys, and for
/// others with one.
#[test]
fn other_machines_need_a_key_where_this_one_does_not() {
    let (mut d, _llm, listen) = elastic(Mood::Works);
    let both = d.status().unwrap()["services"][0]["listen"].to_string();
    let port = both.trim_matches('"').rsplit(':').next().unwrap();
    let port: u16 = port.parse().unwrap();
    let remote = |path: &str, key: &str| {
        let method = if path == "/health" { "GET" } else { "POST" };
        web(port, "gpu-box.lan", method, path, key, "").0
    };
    let key = d.output(&["key", "new"]).1;
    let key = key.trim();
    let answers = |remote: &dyn Fn(&str, &str) -> String| {
        assert!(through(&listen, "/v1/x")
            .join()
            .unwrap()
            .contains(" 200 OK"));
        assert!(remote("/v1/x", "").starts_with("HTTP/1.1 401"));
        assert!(remote("/v1/x", "vk_0").starts_with("HTTP/1.1 401"));
        assert!(remote("/v1/x", key).starts_with("HTTP/1.1 200"));
        assert!(remote("/v1/vram", key).starts_with("HTTP/1.1 403"));
        assert!(remote("/health", "").starts_with("HTTP/1.1 200"));
    };
    answers(&remote);
    // Both keep the server busy, and both are held while it shrinks.
    std::thread::scope(|t| {
        let flying = t.spawn(|| remote("/slow", key));
        d.until("in flight", |s| s["services"][0]["in_flight"] == 1);
        let id = job_beside(&d, 2);
        d.until("resizing", |s| s["services"][0]["state"] == "resizing");
        let held = t.spawn(|| remote("/v1/x", key));
        let local = through(&listen, "/v1/x");
        d.until("held", |s| s["services"][0]["waiting"] == 2);
        assert!(flying.join().unwrap().starts_with("HTTP/1.1 200"));
        assert!(held.join().unwrap().starts_with("HTTP/1.1 200"));
        assert!(local.join().unwrap().starts_with("HTTP/1.1 200"));
        d.job_state(id, "done");
    });
    d.restart("-KILL");
    d.until("back", |s| s["services"][0]["state"] == "running");
    answers(&remote);
}

#[test]
fn a_server_that_will_not_shrink_is_stopped_instead() {
    for mood in [Mood::Refuses, Mood::Lies] {
        let (d, llm, listen) = elastic(mood);
        let flying = through(&listen, "/slow");
        d.until("in flight", |s| s["services"][0]["in_flight"] == 1);
        let id = job_beside(&d, 2);
        d.until("resizing", |s| s["services"][0]["state"] == "resizing");
        let held = through(&listen, "/v1/x");
        for answer in [flying.join().unwrap(), held.join().unwrap()] {
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        }
        d.job_state(id, "done");
        assert_eq!(llm.resizes.load(SeqCst), 1);
        assert_eq!(control_log(&d), "stop\nstart\n");
    }
}

#[test]
fn a_shrunk_server_is_known_after_restarts() {
    let (mut d, llm, _listen) = elastic(Mood::Works);
    let id = job_beside(&d, 8);
    let small = size(&d.job_state(id, "running"));
    assert!(small < 16_000);
    d.restart("-KILL");
    d.until("still small", |s| {
        s["services"][0]["state"] == "running" && size(s) == small
    });
    // The server restarts and forgets.
    let before = llm.resizes.load(SeqCst);
    llm.report(FULL);
    d.until("shrunk again", |s| {
        llm.resizes.load(SeqCst) > before && size(s) == small
    });
    assert_eq!(job(&d.status().unwrap(), id)["state"], "running");
    // Backed off after that, then restored.
    let start = Instant::now();
    while size(&d.status().unwrap()) != FULL {
        assert!(start.elapsed() < Duration::from_secs(60), "not restored");
        pause(500);
    }
    assert_eq!(control_log(&d), "");
}

#[test]
fn a_server_started_again_after_a_daemon_restart_counts_at_full_size() {
    let (mut d, llm, _listen) = elastic(Mood::Works);
    let id = job_beside(&d, 1);
    d.until("small", |s| {
        job(s, id)["state"] == "running" && size(s) < FULL
    });
    // It dies while no daemon is there to see it.
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    pause(1500);
    for file in ["sick", "bin/stopped"] {
        std::fs::write(d.path(file), "").unwrap();
    }
    std::fs::copy(d.path("down.json"), d.path("probe.json")).unwrap();
    // Loading: started, but not yet seen on the card.
    std::fs::copy(d.path("down.json"), d.path("up.json")).unwrap();
    d.child = spawn(d.dir.path());
    let starting = |s: &Value| s["services"][0]["state"] == "starting";
    let s = d.until("starting", starting);
    assert_eq!(size(&s), FULL);
    let id = job_beside(&d, 1);
    pause(1500);
    let s = d.status().unwrap();
    assert!(starting(&s) && job(&s, id)["state"] == "queued", "{s}");
    llm.report(FULL);
    std::fs::remove_file(d.path("sick")).unwrap();
    d.job_state(id, "done");
}

#[test]
fn a_shrunk_server_that_restarted_unseen_counts_at_full_size_while_it_loads() {
    let (mut d, llm, _listen) = elastic(Mood::Works);
    let id = job_beside(&d, 1);
    d.until("small", |s| {
        job(s, id)["state"] == "running" && size(s) < FULL
    });
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    pause(1500);
    // systemd restarted it: its unit is up, and little is on the card so far.
    std::fs::write(d.path("sick"), "").unwrap();
    llm.report(1000);
    d.child = spawn(d.dir.path());
    let starting = |s: &Value| s["services"][0]["state"] == "starting";
    d.until("starting", starting);
    let id = job_beside(&d, 1);
    pause(1500);
    let s = d.status().unwrap();
    assert!(starting(&s) && size(&s) == FULL, "{s}");
    assert_eq!(job(&s, id)["state"], "queued", "{s}");
    llm.report(FULL);
    std::fs::remove_file(d.path("sick")).unwrap();
    d.job_state(id, "done");
    assert_eq!(control_log(&d), "");
}

#[test]
fn an_elastic_server_on_two_cards_makes_room_on_either() {
    // Something else has 2000 MiB of card 0, so the server gets there less than
    // it asks for, never more on card 1.
    let (d, llm, _listen) = elastic_on(&[22000, 24000], Mood::Works);
    let long = job_on(&d, "1", "8G", 9);
    let s = d.job_state(long, "running");
    let small = size(&s);
    assert!(small <= 24000 - 8192 - 512, "{s}");
    // There is room on card 0 as well now.
    let short = job_on(&d, "0", "4G", 1);
    d.job_state(short, "running");
    d.job_state(short, "done");
    assert_eq!(llm.resizes.load(SeqCst), 1);
    // Back at full size, on the card with the job only: shrunk again.
    llm.report_each(&[small, FULL]);
    d.until("shrunk again", |s| {
        llm.resizes.load(SeqCst) == 2 && size(s) == small
    });
    let s = d.status().unwrap();
    assert_eq!(job(&s, long)["state"], "running", "{s}");
    d.job_state(long, "done");
    // It gets both cards back.
    let start = Instant::now();
    while size(&d.status().unwrap()) != FULL {
        assert!(start.elapsed() < Duration::from_secs(60), "not restored");
        pause(500);
    }
    let real = std::fs::read_to_string(d.path("probe.json")).unwrap();
    assert_eq!(real.matches(&format!("\"used_mib\":{FULL},")).count(), 2);
    assert_eq!(control_log(&d), "");
}

#[test]
fn growing_back_waits_for_requests_to_finish() {
    let (d, llm, listen) = elastic(Mood::Works);
    let id = job_beside(&d, 1);
    d.until("small", |s| {
        job(s, id)["state"] == "running" && size(s) < FULL
    });
    let flying = through(&listen, "/slow");
    d.until("in flight", |s| s["services"][0]["in_flight"] == 1);
    let s = d.job_state(id, "done");
    assert_eq!(
        (s["services"][0]["state"].as_str(), llm.resizes.load(SeqCst)),
        (Some("running"), 1)
    );
    assert!(size(&s) < FULL, "{s}");
    assert!(flying.join().unwrap().starts_with("HTTP/1.1 200"));
    d.until("grown back", |s| size(s) == FULL);
}

#[test]
fn a_server_that_cannot_be_shrunk_again_beside_a_job_is_stopped() {
    let (d, llm, _listen) = elastic(Mood::Works);
    let id = job_beside(&d, 20);
    d.until("small", |s| {
        job(s, id)["state"] == "running" && size(s) < FULL
    });
    // It restarts at full size and now refuses.
    llm.refusing.store(1, SeqCst);
    llm.report(FULL);
    d.until("stopped", |s| {
        control_log(&d).starts_with("stop") && s["services"][0]["state"] != "running"
    });
    assert_eq!(job(&d.status().unwrap(), id)["state"], "running");
}

/// A job that holds card `gpu` for 30 s, as `uid`.
fn hold_card(d: &Daemon, uid: u32, gpu: u32) -> String {
    let card = format!(
        r#"{{"gpus":{{"pinned":[{gpu}]}},"vram_mib":0,"ram_mib":100,"cpus":1,"exclusive":true}}"#
    );
    let body = ask(&card).replace(r#""cmd":["true"]"#, r#""cmd":["sleep","30"]"#);
    request(d, uid, "POST", "/v1/jobs", &body)
}

#[test]
fn a_user_over_quota_waits_without_blocking_anybody() {
    let d = Daemon::start(&format!("{PLAIN}[limits]\nmax_gpus = 1\nmax_queued = 3\n"));
    probed(&d);
    assert!(hold_card(&d, ALICE, 0).contains("\"id\":1"));
    assert!(hold_card(&d, ALICE, 1).contains("\"id\":2"));
    assert!(hold_card(&d, BOB, 1).contains("\"id\":3"));
    // Card 1 is free, but Alice may not use it: Bob may.
    let s = d.job_state(3, "running");
    assert_eq!(job(&s, 1)["state"], "running", "{s}");
    assert_eq!(job(&s, 2)["state"], "queued", "{s}");
    assert!(
        job(&s, 2)["detail"].as_str().unwrap().contains("limit"),
        "{s}"
    );
    assert!(hold_card(&d, ALICE, 0).contains("\"id\":4"));
    assert!(hold_card(&d, ALICE, 0).contains("\"id\":5"));
    let refused = hold_card(&d, ALICE, 0);
    assert!(refused.starts_with("HTTP/1.1 400"), "{refused}");
    assert!(refused.contains("3 jobs queued"), "{refused}");
    // More than a user may ever hold is refused at once.
    let two = r#"{"gpus":{"any":2},"vram_mib":0,"ram_mib":100,"cpus":1,"exclusive":true}"#;
    assert!(request(&d, BOB, "POST", "/v1/jobs", &ask(two)).contains("never fits"));
}

#[test]
fn a_job_is_stopped_at_its_time_limit_also_over_a_restart() {
    let mut d = Daemon::start(&format!("{PLAIN}[limits]\nmax_time = '1h'\n"));
    let (code, _) = d.output(&[
        "submit", "--time", "2h", "--no-gpu", "--ram", "100M", "--", "true",
    ]);
    assert_ne!(code, 0);
    let id = d.submit(&["--gpu", "0", "--time", "4s"], "sleep 30");
    d.job_state(id, "running");
    d.restart("-KILL");
    let start = Instant::now();
    loop {
        let row = history(&d, &[])
            .into_iter()
            .find(|j| j["id"] == id)
            .unwrap();
        if row["state"] == "timeout" {
            assert!(
                row["detail"].as_str().unwrap().starts_with("time limit"),
                "{row}"
            );
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{row}");
        pause(200);
    }
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn why_and_usage_are_for_your_own_jobs() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    assert!(hold_card(&d, ALICE, 0).contains("\"id\":1"));
    assert!(hold_card(&d, ALICE, 0).contains("\"id\":2"));
    d.job_state(1, "running");
    let why = request(&d, ALICE, "GET", "/v1/jobs/2/why", "");
    assert!(
        why.starts_with("HTTP/1.1 200") && why.contains("\"score\":{"),
        "{why}"
    );
    assert!(request(&d, 0, "GET", "/v1/jobs/2/why", "").contains("\"score\":{"));
    assert!(d.output(&["why", "2"]).1.contains("job 2: queued"));
    let rows = |uid| request(&d, uid, "GET", "/v1/usage?since=0", "");
    assert!(rows(BOB).ends_with("[]"), "{}", rows(BOB));
    for uid in [ALICE, 0] {
        assert!(rows(uid).contains("\"uid\":2001"), "{}", rows(uid));
    }
}

#[test]
fn temperature_and_power_show_only_where_a_card_reports_them() {
    let site = Site::start();
    let d = &site.d;
    let sensors = probe([24000, 24000]).replacen(
        r#""free_mib""#,
        r#""temp_c":61,"power_w":250,"free_mib""#,
        1,
    );
    std::fs::write(d.path("probe.new"), sensors).unwrap();
    std::fs::rename(d.path("probe.new"), d.path("probe.json")).unwrap();
    // An idle daemon looks again only when something happens.
    d.submit(&["--no-gpu"], "true");
    let s = d.until("sensors", |s| s["gpus"][0]["temp_c"] == 61);
    assert_eq!(s["gpus"][0]["power_w"], 250);
    assert!(s["gpus"][1].get("temp_c").is_none(), "{s}");
    let api = site.get(&site.login(0), "/api/status").1;
    let api: Value = serde_json::from_str(&api).unwrap();
    assert_eq!(api["gpus"][0]["temp_c"], 61, "{api}");
    assert_eq!(api["gpus"][0]["power_w"], 250, "{api}");
    assert!(api["gpus"][1]["power_w"].is_null(), "{api}");
    let metrics = site.get("", "/metrics").1;
    assert!(
        metrics.contains("vramd_gpu_power_watts{gpu=\"0\"} 250"),
        "{metrics}"
    );
    assert!(!metrics.contains("celsius{gpu=\"1\"}"), "{metrics}");
}

#[test]
fn a_queued_job_shows_when_it_is_expected_to_start() {
    let site = Site::start();
    let d = &site.d;
    let flags = ["--gpu", "0", "--vram", "20G"];
    let limited = d.submit(&[&flags[..], &["--time", "1h"]].concat(), "sleep 60");
    d.job_state(limited, "running");
    let next = d.submit(&flags, "sleep 60");
    let s = d.until("estimate", |s| job(s, next)["estimated_start_at"].is_u64());
    let at = job(&s, next)["estimated_start_at"].as_u64().unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let left = at - now.unwrap().as_secs();
    assert!((3500..=3605).contains(&left), "{left}");
    assert!(job(&s, limited)["estimated_start_at"].is_null(), "{s}");
    let why = d.output(&["why", &next.to_string()]).1;
    assert!(why.contains("expected to start in "), "{why}");
    let listed = site.get(&site.login(0), "/api/jobs?state=queued").1;
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert!(listed["jobs"][0]["estimated_start_at"].is_u64(), "{listed}");
    // On a drained card nobody knows, though it still waits.
    d.output(&["drain", "0"]);
    let gone = |s: &Value| job(s, next)["estimated_start_at"].is_null();
    let s = d.until("no estimate", gone);
    assert_eq!(job(&s, next)["state"], "queued");
    d.output(&["undrain", "0"]);
    // Its blocker gone, it runs and the estimate is over.
    d.output(&["cancel", &limited.to_string()]);
    let s = d.job_state(next, "running");
    assert!(job(&s, next)["estimated_start_at"].is_null(), "{s}");
    // Behind a job with no limit nobody knows.
    let last = d.submit(&flags, "true");
    let s = d.until("waiting", |s| {
        job(s, last)["detail"].as_str().unwrap().contains("waiting")
    });
    assert!(job(&s, last)["estimated_start_at"].is_null(), "{s}");
}

#[test]
fn dependencies_and_arrays_hold_over_a_restart() {
    let mut d = Daemon::start(PLAIN);
    let array = d.submit(
        &["--no-gpu", "--array", "0-3%2"],
        "echo i=$VRAMD_ARRAY_INDEX; sleep 2",
    );
    assert_eq!(array, 1);
    let last = d.submit(&["--no-gpu", "--after", "ok:1"], "true");
    d.job_state(1, "running");
    d.restart("-KILL");
    let start = Instant::now();
    loop {
        let s = d.status().unwrap();
        let state = |i| job(&s, i)["state"].clone();
        assert!(
            (1..=4).filter(|&i| state(i) == "running").count() <= 2,
            "{s}"
        );
        if (1..=4).all(|i| state(i) == "done") {
            break;
        }
        // It waits for every task, not just the first.
        assert_eq!(state(last), "queued", "{s}");
        assert!(start.elapsed() < Duration::from_secs(20), "{s}");
        pause(100);
    }
    d.job_state(last, "done");
    assert_eq!(d.output(&["logs", "4"]).1, "i=3\n");
    let failed = d.submit(&["--no-gpu"], "exit 1");
    let never = d.submit(&["--no-gpu", "--after", &format!("ok:{failed}")], "true");
    let s = d.job_state(never, "failed");
    assert!(
        job(&s, never)["detail"]
            .as_str()
            .unwrap()
            .starts_with("never runs"),
        "{s}"
    );
    let any = d.submit(&["--no-gpu", "--after", &format!("any:{failed}")], "true");
    d.job_state(any, "done");
    // Nobody waits for, or sees, another user's job.
    let body = ask(r#"{"gpus":"none","vram_mib":0,"ram_mib":100,"cpus":1}"#);
    let body = body.replace(r#""kind""#, r#""after":[["ok",1]],"kind""#);
    assert!(request(&d, BOB, "POST", "/v1/jobs", &body).contains("no such job"));
    assert!(d.output(&["submit", "--array", "5-2", "--", "true"]).0 != 0);
}

#[test]
fn a_drained_card_gets_no_new_work_and_stays_drained_over_a_restart() {
    let mut d = Daemon::start(PLAIN);
    probed(&d);
    let running = d.submit(&["--gpu", "0"], "sleep 30");
    d.job_state(running, "running");
    assert_eq!(d.output(&["drain", "0", "--reason", "fan"]).0, 0);
    let waiting = d.submit(&["--gpu", "0"], "true");
    d.restart("-KILL");
    assert!(d.output(&["drain"]).1.contains("GPU-0") && d.output(&["drain"]).1.contains("fan"));
    pause(1500);
    let s = d.status().unwrap();
    assert_eq!(job(&s, running)["state"], "running", "{s}");
    assert_eq!(job(&s, waiting)["state"], "queued", "{s}");
    assert!(
        job(&s, waiting)["detail"]
            .as_str()
            .unwrap()
            .contains("drained"),
        "{s}"
    );
    let other = d.submit(&["--gpu", "1"], "true");
    d.job_state(other, "done");
    for (method, path, body) in [
        ("POST", "/v1/drains", r#"["1","x",true]"#),
        ("DELETE", "/v1/drains/GPU-0", ""),
    ] {
        let answer = request(&d, BOB, method, path, body);
        assert!(answer.contains("only an admin"), "{answer}");
    }
    assert_eq!(d.output(&["cancel", &running.to_string()]).0, 0);
    pause(1000);
    assert_eq!(job(&d.status().unwrap(), waiting)["state"], "queued");
    assert_eq!(d.output(&["undrain", "GPU-0"]).0, 0);
    d.job_state(waiting, "done");
}

#[test]
fn keys_are_each_users_own() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    let made = request(&d, ALICE, "POST", "/v1/keys", "");
    assert!(
        made.starts_with("HTTP/1.1 200") && made.contains("\"vk_"),
        "{made}"
    );
    let id = made.split(['[', ',']).nth(1).unwrap();
    assert!(!request(&d, BOB, "GET", "/v1/keys", "").contains("vk_"));
    assert!(request(&d, BOB, "GET", "/v1/keys", "").contains("[]"));
    assert!(request(&d, ALICE, "GET", "/v1/keys", "").contains(&format!("[{id},{ALICE}")));
    let path = format!("/v1/keys/{id}");
    assert!(request(&d, BOB, "DELETE", &path, "").starts_with("HTTP/1.1 400"));
    assert!(request(&d, 0, "GET", "/v1/keys", "").contains(&format!("[{id},{ALICE}")));
    assert!(request(&d, ALICE, "DELETE", &path, "").starts_with("HTTP/1.1 200"));
    assert!(request(&d, 0, "GET", "/v1/keys", "").contains("[]"));
    // The CLI prints the key once.
    let (code, out) = d.output(&["key", "new"]);
    assert!(code == 0 && out.trim().starts_with("vk_"), "{out}");
}

/// One HTTP request to the web port: the head (status line and headers) and the body.
fn web(
    port: u16,
    host: &str,
    method: &str,
    path: &str,
    token: &str,
    body: &str,
) -> (String, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("authorization: Bearer {token}\r\n")
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: {host}\r\n{auth}content-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
    (head.to_string(), body.to_string())
}

/// The web port of a daemon, and a way to log in as a user.
struct Site {
    d: Daemon,
    port: u16,
    host: String,
}

impl Site {
    fn start() -> Self {
        Self::with("")
    }

    fn with(config: &str) -> Self {
        let host = free_port();
        let port = host.rsplit(':').next().unwrap().parse().unwrap();
        let base = format!("[daemon]\ndashboard = '{host}'\ngrace_s = 2\n");
        let d = Daemon::start(&(base + config));
        probed(&d);
        Self { d, port, host }
    }

    fn get(&self, token: &str, path: &str) -> (String, String) {
        web(self.port, &self.host, "GET", path, token, "")
    }

    fn post(&self, token: &str, path: &str, body: &str) -> (String, String) {
        web(self.port, &self.host, "POST", path, token, body)
    }

    /// The one-time code `vramd web` would print for `uid`.
    fn code(&self, uid: u32) -> String {
        let link = request(&self.d, uid, "POST", "/v1/web/code", "");
        let code = link
            .split("#code=")
            .nth(1)
            .unwrap_or_else(|| panic!("{link}"));
        code.split('"').next().unwrap().to_string()
    }

    fn login(&self, uid: u32) -> String {
        let (head, body) = self.post(
            "",
            "/api/session",
            &format!(r#"{{"code":"{}"}}"#, self.code(uid)),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}{body}");
        serde_json::from_str::<Value>(&body).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

fn status_of(r: &(String, String)) -> &str {
    r.0.split(' ').nth(1).unwrap()
}

fn submit_as(d: &Daemon, uid: u32, name: &str, script: &str) {
    let body = format!(
        r#"{{"kind":"submit","name":"{name}","class":"batch","cmd":["sh","-c","{script}"],"cwd":"/","env":[["SECRET","hunter2"]],"request":{{"gpus":{{"pinned":[0]}},"vram_mib":0,"ram_mib":100,"cpus":1,"exclusive":true}}}}"#
    );
    assert!(request(d, uid, "POST", "/v1/jobs", &body).contains("\"id\""));
}

#[test]
fn web_login_is_one_use_and_every_answer_is_hardened() {
    let site = Site::start();
    // No token, or a wrong one: 401.
    assert_eq!(status_of(&site.get("", "/api/status")), "401");
    assert_eq!(status_of(&site.get("nope", "/api/jobs")), "401");
    let code = site.code(ALICE);
    let body = format!(r#"{{"code":"{code}"}}"#);
    let (head, text) = site.post("", "/api/session", &body);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}{text}");
    let session: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (session["user"].as_str(), session["admin"].as_bool()),
        (Some("2001"), Some(false))
    );
    assert_eq!(session["token"].as_str().unwrap().len(), 64);
    // The code worked once.
    assert_eq!(status_of(&site.post("", "/api/session", &body)), "401");
    let token = session["token"].as_str().unwrap();
    let (head, text) = site.get(token, "/api/status");
    assert_eq!(status_of(&(head, text.clone())), "200");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["gpus"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // Logging out ends the session.
    assert_eq!(
        status_of(&web(
            site.port,
            &site.host,
            "DELETE",
            "/api/session",
            token,
            ""
        )),
        "200"
    );
    assert_eq!(status_of(&site.get(token, "/api/status")), "401");

    let page = site.get("", "/");
    assert_eq!(status_of(&page), "200");
    let lower = page.0.to_lowercase();
    for want in [
        "content-security-policy: default-src 'self'",
        "frame-ancestors 'none'",
        "x-content-type-options: nosniff",
        "referrer-policy: no-referrer",
    ] {
        assert!(lower.contains(want), "{want}: {}", page.0);
    }
    assert!(page.1.contains("/assets/app.js"));
    assert!(!page.1.contains("<script>"));
    assert_eq!(status_of(&site.get("", "/assets/app.js")), "200");
    assert_eq!(status_of(&site.get("", "/assets/app.css")), "200");
    assert_eq!(status_of(&site.get("", "/favicon.ico")), "204");
    // A name pointing here from elsewhere is refused (DNS rebinding).
    let alien = web(site.port, "evil.example", "GET", "/", "", "");
    assert_eq!(status_of(&alien), "403");
    assert_eq!(
        status_of(&web(site.port, "localhost", "GET", "/favicon.ico", "", "")),
        "204"
    );
    assert!(site.get("", "/metrics").1.contains("vramd_cpus"));
    // No cookie, ever.
    for r in [&page, &alien, &site.get("", "/api/status")] {
        assert!(!r.0.to_lowercase().contains("set-cookie"), "{}", r.0);
    }
}

#[test]
fn web_usage_shows_the_shares_and_factors_that_why_uses() {
    let mut site = Site::with(&format!("[limits.user.{BOB}]\nshare = 2\n"));
    submit_as(&site.d, BOB, "brief", "true");
    site.d.job_state(1, "done");
    submit_as(&site.d, ALICE, "long", "sleep 60");
    site.d.job_state(2, "running");
    // Usage counts whole seconds, and is worked out again at a start.
    pause(2100);
    site.d.restart("-KILL");
    submit_as(&site.d, ALICE, "waits", "true");
    submit_as(&site.d, BOB, "waits", "true");
    let why = |uid, id| {
        let reply = request(&site.d, uid, "GET", &format!("/v1/jobs/{id}/why"), "");
        let body = &reply[reply.find('{').unwrap()..];
        serde_json::from_str::<Value>(body).unwrap()["score"]["fair"].clone()
    };
    let usage = site.get(&site.login(0), "/api/usage?days=7").1;
    let usage: Value = serde_json::from_str(&usage).unwrap();
    for (uid, id, share) in [(ALICE, 3, 1), (BOB, 4, 2)] {
        let users = usage["users"].as_array().unwrap();
        let name = uid.to_string();
        let row = users.iter().find(|u| u["user"] == name.as_str());
        let row = row.unwrap_or_else(|| panic!("{usage}"));
        assert_eq!(row["share"].as_u64(), Some(share), "{usage}");
        assert_eq!(row["fair_factor"], why(uid, id), "{usage}");
    }
    assert!(why(ALICE, 3).as_f64().unwrap() < 0.5, "{usage}");
    // Others' rows are not theirs to see.
    let own = site.get(&site.login(BOB), "/api/usage?days=7").1;
    assert!(!own.contains(&ALICE.to_string()), "{own}");
}

#[test]
fn the_timeline_names_programs_only_to_those_who_may_see_them() {
    let mut site = Site::start();
    let flags = ["--name", "render", "--gpu", "0", "--vram", "20G"];
    let id = site.d.submit(&flags, "sleep 60");
    site.d.job_state(id, "running");
    submit_as(&site.d, ALICE, "alices", "true");
    // What runs is measured at the start and then once a minute.
    site.d.restart("-KILL");
    let get = |uid, query: &str| -> Value {
        let path = format!("/api/timeline{query}");
        serde_json::from_str(&site.get(&site.login(uid), &path).1).unwrap()
    };
    let start = Instant::now();
    let all = loop {
        let all = get(0, "?hours=6");
        if all["now"][0]["name"] == "render" {
            break all;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{all}");
        pause(200);
    };
    assert_eq!(all["now"][0]["job"]["id"], id.to_string(), "{all}");
    // A granted card shows before the job has put anything on it.
    assert_eq!(all["now"][0]["vram_mib"]["0"], 0, "{all}");
    let programs = all["programs"].as_array().unwrap();
    let render = programs.iter().find(|p| p["name"] == "render").unwrap();
    let ram = render["ram_mib"].as_array().unwrap();
    assert_eq!((ram.len(), all["steps"].as_u64()), (180, Some(180)));
    assert!(ram[0].is_null() && ram.iter().any(|n| n.is_u64()), "{all}");
    assert!(programs.iter().any(|p| p["kind"] == "outside"), "{all}");
    // Others learn how much is taken, not by what.
    let bob = get(BOB, "");
    let names = |list: &Value| -> Vec<String> {
        let list = list.as_array().unwrap().iter();
        list.map(|p| p["name"].as_str().unwrap().into()).collect()
    };
    assert_eq!(names(&bob["now"]), ["Other programs"], "{bob}");
    assert_eq!(names(&bob["programs"]), ["Other programs"], "{bob}");
    assert_eq!(status_of(&site.get("", "/api/timeline")), "401");
}

#[test]
fn web_sessions_see_only_their_own_jobs_and_only_admins_drain() {
    let site = Site::start();
    submit_as(
        &site.d,
        ALICE,
        "alices-secret-name",
        "echo alices-output; sleep 30",
    );
    submit_as(&site.d, ALICE, "alices-waiting", "true");
    site.d.until("started", |_| {
        site.d.output(&["logs", "1"]).1.contains("alices-output")
    });
    let (alice, bob, root) = (site.login(ALICE), site.login(BOB), site.login(0));

    let nothing = site.get(&bob, "/api/jobs/999");
    assert_eq!(status_of(&nothing), "404");
    let routes = [
        ("GET", "/api/jobs/{}", ""),
        ("POST", "/api/jobs/{}/cancel", ""),
        ("GET", "/api/jobs/{}/log", ""),
        ("GET", "/api/jobs/{}/log?offset=0", ""),
    ];
    for (method, path, body) in routes {
        let none = web(
            site.port,
            &site.host,
            method,
            &path.replace("{}", "999"),
            &bob,
            body,
        );
        assert_eq!(status_of(&none), "404", "{method} {path}");
        for id in ["1", "2"] {
            let hers = web(
                site.port,
                &site.host,
                method,
                &path.replace("{}", id),
                &bob,
                body,
            );
            assert_eq!(hers.1, none.1, "{method} {path} {id}");
            assert_eq!(status_of(&hers), "404");
        }
    }
    // Bob's list is empty and the card shows as taken, nothing more.
    assert_eq!(
        site.get(&bob, "/api/jobs").1.replace(' ', ""),
        r#"{"jobs":[],"next_before":null}"#
    );
    let seen = site.get(&bob, "/api/status").1;
    for secret in ["alice", "hunter2", "2001", "alices-"] {
        assert!(!seen.contains(secret), "{secret}: {seen}");
    }
    assert!(seen.contains(r#""job_id":null"#), "{seen}");
    let s = site.d.status().unwrap();
    assert_eq!(job(&s, 1)["state"], "running", "{s}");
    assert_eq!(job(&s, 2)["state"], "queued", "{s}");

    // Alice sees her own; a job that has not started has an empty log.
    let one = site.get(&alice, "/api/jobs/1");
    let one: Value = serde_json::from_str(&one.1).unwrap();
    assert_eq!(
        (one["id"].as_str(), one["name"].as_str()),
        (Some("1"), Some("alices-secret-name"))
    );
    assert_eq!(one["cmd"][0], "sh");
    assert!(one["started_at"].as_u64().is_some(), "{one}");
    let waiting = site.get(&alice, "/api/jobs/2/log");
    assert_eq!(status_of(&waiting), "200");
    let waiting: Value = serde_json::from_str(&waiting.1).unwrap();
    assert_eq!(
        (
            waiting["data"].as_str(),
            waiting["next_offset"].as_u64(),
            waiting["eof"].as_bool()
        ),
        (Some(""), Some(0), Some(false))
    );
    let list: Value = serde_json::from_str(&site.get(&alice, "/api/jobs?limit=1").1).unwrap();
    assert_eq!(
        (
            list["jobs"].as_array().unwrap().len(),
            list["next_before"].as_str()
        ),
        (1, Some("2"))
    );
    let usage = site.get(&alice, "/api/usage?days=7");
    assert_eq!(status_of(&usage), "200");

    // Draining is for admins.
    for who in [&alice, &bob] {
        assert_eq!(
            status_of(&site.post(who, "/api/gpus/1/drain", r#"{"reason":"x"}"#)),
            "403"
        );
        assert_eq!(status_of(&site.post(who, "/api/gpus/1/resume", "")), "403");
    }
    assert_eq!(
        status_of(&site.post(
            &root,
            "/api/gpus/1/drain",
            r#"{"reason":"fan","now":false}"#
        )),
        "200"
    );
    let status: Value = serde_json::from_str(&site.get(&bob, "/api/status").1).unwrap();
    assert_eq!(status["gpus"][1]["drained"]["reason"], "fan");
    assert_eq!(
        status_of(&site.post(&root, "/api/gpus/1/resume", "")),
        "200"
    );
    assert_eq!(
        status_of(&site.post(&root, "/api/gpus/9/resume", "")),
        "404"
    );
    // An admin sees and may cancel it.
    assert_eq!(status_of(&site.get(&root, "/api/jobs/1")), "200");
    assert_eq!(
        status_of(&site.post(&alice, "/api/jobs/2/cancel", "")),
        "200"
    );
    assert_eq!(
        status_of(&site.post(&alice, "/api/jobs/2/cancel", "")),
        "409"
    );
}

#[test]
fn web_log_pieces_end_on_a_character_boundary() {
    let site = Site::start();
    // 65535 bytes, then a two-byte letter that straddles the 64 KiB piece.
    submit_as(&site.d, ALICE, "wide", "printf '%65535s' x; printf 'é\\n'");
    site.d.job_state(1, "done");
    let alice = site.login(ALICE);
    let first: Value =
        serde_json::from_str(&site.get(&alice, "/api/jobs/1/log?offset=0").1).unwrap();
    assert_eq!(first["data"].as_str().unwrap().len(), 65535);
    assert_eq!(
        (first["next_offset"].as_u64(), first["eof"].as_bool()),
        (Some(65535), Some(false))
    );
    let second: Value =
        serde_json::from_str(&site.get(&alice, "/api/jobs/1/log?offset=65535").1).unwrap();
    assert_eq!(second["data"], "é\n");
    assert_eq!(
        (second["next_offset"].as_u64(), second["eof"].as_bool()),
        (Some(65538), Some(true))
    );
    // Without an offset: the last 64 KiB, although the last piece read is 2 bytes.
    let tail: Value = serde_json::from_str(&site.get(&alice, "/api/jobs/1/log").1).unwrap();
    assert_eq!(tail["data"].as_str().unwrap().len(), 65536);
    assert!(tail["data"].as_str().unwrap().ends_with("xé\n"), "{tail}");
    assert_eq!(
        (tail["next_offset"].as_u64(), tail["eof"].as_bool()),
        (Some(65538), Some(true))
    );
}

#[tokio::test]
async fn system_mode_does_not_call_an_unlisted_service_dead() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        let mut s = BufReader::new(listener.accept().await.unwrap().0);
        s.read_line(&mut String::new()).await.unwrap();
        // The helper only ever lists vramd's own units.
        s.write_all(b"{\"ok\":true}\n").await.unwrap();
    });
    let runner = vramd::runner::Runner::Helper(sock);
    let usage = runner.usage(&["llm.service".into()]).await.unwrap();
    assert!(!usage.contains_key("llm.service"));
}

#[test]
fn an_old_snapshot_does_not_repeat_a_resize() {
    let (d, llm, _listen) = elastic(Mood::Works);
    // A slow `show`, so that resizes end between a tick's probe and its lock.
    let ctl = SYSTEMCTL.replace("  show)\n", "  show)\n    sleep 0.4\n");
    std::fs::write(d.path("bin/systemctl"), ctl).unwrap();
    for _ in 0..3 {
        let before = llm.resizes.load(SeqCst);
        let id = job_beside(&d, 1);
        d.until("running", |s| job(s, id)["state"] != "queued");
        assert_eq!(llm.resizes.load(SeqCst) - before, 1);
        d.until("grown", |s| {
            job(s, id)["state"] == "done"
                && size(s) == FULL
                && s["services"][0]["state"] == "running"
        });
        pause(300);
    }
}

#[test]
fn a_shrunk_server_sick_at_a_daemon_restart_still_grows_back() {
    let (mut d, _llm, _listen) = elastic(Mood::Works);
    let id = job_beside(&d, 4);
    d.job_state(id, "running");
    std::fs::write(d.path("sick"), "").unwrap();
    d.restart("-KILL");
    d.until("waiting for health", |s| {
        s["services"][0]["state"] == "starting"
    });
    std::fs::remove_file(d.path("sick")).unwrap();
    d.job_state(id, "done");
    d.until("grown", |_| {
        let real = std::fs::read_to_string(d.path("probe.json")).unwrap();
        real.contains(&format!("\"used_mib\":{FULL},"))
    });
}

#[tokio::test(start_paused = true)]
async fn a_hung_helper_does_not_hold_the_main_loop_for_long() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("sock");
    // Listens, and never answers.
    let _listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let runner = vramd::runner::Runner::Helper(sock);
    let start = tokio::time::Instant::now();
    assert!(runner.usage(&[]).await.is_err());
    assert!(runner.devices(Default::default()).await.is_err());
    assert!(start.elapsed() < Duration::from_secs(30));
}

#[test]
fn before_the_first_probe_status_says_so() {
    let slow = "#!/bin/sh\nsleep 2\n";
    let d = Daemon::start_with(PLAIN, &[("nvidia-smi", slow)]);
    let error = |s: &Value| s["error"].as_str().unwrap_or("").to_string();
    d.until("starting", |s| error(s).starts_with("starting:"));
    d.until("read", |s| {
        s["ram_total_mib"] != 0 && !error(s).starts_with("starting:")
    });
}

/// A daemon with a stand-in for systemd's notification socket.
fn watched(tools: &[(&str, &str)]) -> (Daemon, std::os::unix::net::UnixDatagram) {
    let dir = tempfile::tempdir().unwrap();
    let socket = std::os::unix::net::UnixDatagram::bind(dir.path().join("notify")).unwrap();
    let mut d = Daemon::start_in(dir, PLAIN, tools);
    let wait = Duration::from_secs(60);
    socket.set_read_timeout(Some(wait)).unwrap();
    // The main loop starts beside the control socket and may speak first.
    while said(&socket).expect("never ready") != "READY=1" {}
    assert!(d.child.try_wait().unwrap().is_none());
    (d, socket)
}

fn said(socket: &std::os::unix::net::UnixDatagram) -> Option<String> {
    let mut buf = [0; 64];
    let n = socket.recv(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// `WatchdogSec` of a shipped unit.
fn watchdog_of(unit: &str) -> Duration {
    let line = unit.lines().find_map(|l| l.strip_prefix("WatchdogSec="));
    Duration::from_secs(line.unwrap().parse().unwrap())
}

#[test]
fn a_stuck_scheduling_loop_stops_feeding_the_watchdog() {
    let (mut d, socket) = watched(&[]);
    assert_eq!(said(&socket).unwrap(), "WATCHDOG=1");
    // Reading a FIFO that nobody writes to never ends.
    let fifo = d.path("fifo");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    std::fs::rename(fifo, d.path("probe.json")).unwrap();
    // Longer than an idle daemon waits between two looks.
    socket
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let start = Instant::now();
    while said(&socket).is_some() {
        assert!(start.elapsed() < Duration::from_secs(20), "still fed");
    }
    // The rest of the daemon is alive: only the loop is stuck.
    assert!(d.status().is_some());
    // Nor does the read hold up a stop.
    let pid = d.child.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    let start = Instant::now();
    while d.child.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(10), "still there");
        pause(50);
    }
}

#[test]
fn a_slow_loop_still_feeds_the_watchdog_in_time() {
    // Both queries of every probe run into their 10 s limit.
    let (_d, socket) = watched(&[("nvidia-smi", "#!/bin/sh\nexec sleep 30\n")]);
    said(&socket).unwrap();
    let start = Instant::now();
    said(&socket).unwrap();
    said(&socket).unwrap();
    let step = start.elapsed();
    assert!(step > Duration::from_secs(15), "not slow: {step:?}");
    for unit in [
        include_str!("../packaging/vramd.service"),
        include_str!("../packaging/system/vramd.service"),
    ] {
        assert!(step < watchdog_of(unit) / 2, "{step:?}");
    }
}

#[test]
fn a_big_queue_still_feeds_the_watchdog_in_time() {
    let (d, socket) = watched(&[]);
    let mut hold = d
        .command()
        .args(["hold", "--gpu", "0,1", "--", "sleep", "60"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    d.until("held", |s| job(s, 1)["state"] == "running");
    for uid in 5001..5011 {
        let ask = serde_json::json!({
            "kind": "submit", "name": "q", "class": "batch", "priority": 0,
            "request": {"gpus": {"any": 1}, "vram_mib": 1000, "ram_mib": 100, "cpus": 1, "exclusive": false},
            "preemptible": false, "requeue": false, "array": [0, 999, 1000], "cmd": ["true"], "cwd": "/", "env": [],
        });
        let reply = request(&d, uid, "POST", "/v1/jobs", &ask.to_string());
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    }
    // Drop what was said before the queue was full.
    socket.set_nonblocking(true).unwrap();
    while said(&socket).is_some() {}
    socket.set_nonblocking(false).unwrap();
    let start = Instant::now();
    for _ in 0..6 {
        said(&socket).unwrap();
    }
    let took = start.elapsed();
    let limit = watchdog_of(include_str!("../packaging/vramd.service"));
    assert!(took < limit / 2, "{took:?}");
    let _ = hold.kill();
    let _ = hold.wait();
}

/// A queued job asked for by `uid`, with `env_kib` of environment.
fn ask_as(d: &Daemon, uid: u32, env_kib: usize) -> String {
    let env = vec![("E", "x".repeat(1024)); env_kib];
    let body = serde_json::json!({ "kind": "submit", "name": "n", "class": "batch",
        "cmd": ["true"], "cwd": "/", "env": env,
        "request": { "gpus": { "pinned": [0] }, "vram_mib": 0, "ram_mib": 100, "cpus": 1, "exclusive": true } });
    request(d, uid, "POST", "/v1/jobs", &body.to_string())
}

#[test]
fn one_users_flood_of_submits_is_held_back() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    d.submit(&["--gpu", "0"], "sleep 60");
    let taken = (0..400)
        .take_while(|_| ask_as(&d, ALICE, 0).contains("200 OK"))
        .count();
    assert!((200..300).contains(&taken), "{taken}");
    let no = ask_as(&d, ALICE, 0);
    assert!(
        no.contains("200 OK") || no.contains("submitting too fast"),
        "{no}"
    );
    assert!(ask_as(&d, BOB, 0).contains("200 OK"));
    assert!(ask_as(&d, 0, 0).contains("200 OK"));
}

#[test]
fn one_users_unfinished_specs_are_capped() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    d.submit(&["--gpu", "0"], "sleep 60");
    let taken = (0..100)
        .take_while(|_| ask_as(&d, ALICE, 900).contains("200 OK"))
        .count();
    assert_eq!(taken, 72);
    let no = ask_as(&d, ALICE, 900);
    assert!(no.contains("at most 64 MiB"), "{no}");
    assert!(ask_as(&d, BOB, 900).contains("200 OK"));
}

#[test]
fn only_admins_see_who_drained_a_card() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    let drained = request(&d, 0, "POST", "/v1/drains", r#"["0","fan",false]"#);
    assert!(drained.contains("200 OK"), "{drained}");
    let admin = request(&d, 0, "GET", "/v1/drains", "");
    assert!(admin.contains("by_uid") && admin.contains("fan"), "{admin}");
    let user = request(&d, ALICE, "GET", "/v1/drains", "");
    assert!(!user.contains("by_uid") && user.contains("fan"), "{user}");
}

#[test]
fn a_job_that_ended_inside_its_limit_while_the_daemon_was_away_is_done() {
    let mut d = Daemon::start(PLAIN);
    let id = d.submit(&["--no-gpu", "--time", "1s"], "sleep 0.5");
    d.job_state(id, "running");
    kill9(&mut d);
    pause(2500);
    d.child = spawn(d.dir.path());
    d.job_state(id, "done");
}

#[test]
fn a_job_past_its_time_limit_is_not_run_again_after_a_reboot() {
    let config = PLAIN.replace("grace_s = 2", "grace_s = 20");
    let tools = [("systemd-run", FAKE_RUN), ("systemctl", FAKE_CTL)];
    let mut d = Daemon::start_with(&config, &tools);
    let flags = ["--no-gpu", "--requeue", "--time", "1s"];
    let id = d.submit(&flags, "trap '' TERM; sleep 30");
    d.job_state(id, "stopping");
    kill9(&mut d);
    let pid = std::fs::read_to_string(d.path("bin/vramd-job-1.service.pid")).unwrap();
    let group = format!("-{}", pid.trim());
    let kill = Command::new("kill").args(["-KILL", "--", &group]).status();
    assert!(kill.unwrap().success());
    std::fs::write(d.path("state/boot_id"), "an earlier boot").unwrap();
    d.child = spawn(d.dir.path());
    let s = d.job_state(id, "failed"); // how `status` shows a timeout
    assert_eq!(job(&s, id)["detail"], "time limit");
}

#[test]
fn suspended_time_counts_neither_against_a_time_limit_nor_as_usage() {
    let mut d = Daemon::start(PLAIN);
    let id = d.submit(&["--no-gpu", "--time", "1h"], "sleep 30");
    d.job_state(id, "running");
    kill9(&mut d);
    // As after 2 h asleep: the wall clock has moved on, the monotonic one not.
    let db = rusqlite::Connection::open(d.path("state/vramd.db")).unwrap();
    for table in ["job", "run"] {
        let sql = format!("UPDATE {table} SET started = started - 7200");
        db.execute(&sql, []).unwrap();
    }
    d.child = spawn(d.dir.path());
    d.until("back", |_| true);
    pause(1500);
    assert_eq!(job(&d.status().unwrap(), id)["state"], "running");
    let usage = d.output(&["usage"]).1;
    let cpu_h = usage.split_whitespace().rev().nth(1).unwrap();
    assert!(cpu_h.parse::<f64>().unwrap() < 0.1, "{usage}");
    d.output(&["cancel", &id.to_string()]);
}

#[test]
fn a_requeued_job_has_no_start_time_in_history() {
    let d = Daemon::start(PLAIN);
    let id = d.submit(&["--gpu", "0", "--requeue"], "sleep 30");
    d.job_state(id, "running");
    let started = |d: &Daemon| history(d, &[]).pop().unwrap()["started"].clone();
    assert!(started(&d).as_u64().is_some());
    let mut hold = d
        .command()
        .args(["hold", "--gpu", "0", "--", "sleep", "3"])
        .spawn()
        .unwrap();
    d.job_state(id, "queued");
    assert_eq!(history(&d, &[]).last().unwrap()["id"], id);
    let row = history(&d, &[]).pop().unwrap();
    assert!(row["started"].is_null(), "{row}");
    hold.wait().unwrap();
    d.output(&["cancel", &id.to_string()]);
}

#[test]
fn card_hours_in_a_long_window_still_count_after_a_restart() {
    let config = format!("{PLAIN}history_days = 100\n[limits]\ngpu_hours = 1\nwindow_days = 90\n");
    let mut d = Daemon::start(&config);
    let first = d.submit(&["--gpu", "0"], "true");
    d.job_state(first, "done");
    kill9(&mut d);
    // Two hours on a card, 40 days ago.
    let db = rusqlite::Connection::open(d.path("state/vramd.db")).unwrap();
    let ago = "strftime('%s','now') - 40 * 86400";
    let sql = format!("UPDATE run SET started = {ago}, ended = {ago} + 7200, secs = 7200");
    db.execute(&sql, []).unwrap();
    d.child = spawn(d.dir.path());
    d.until("back", |_| true);
    pause(1500); // usage is worked out before anyone submits
    let next = d.submit(&["--gpu", "0"], "true");
    pause(1500);
    let s = d.status().unwrap();
    assert_eq!(job(&s, next)["state"], "queued", "{s}");
}

#[test]
fn a_requeued_job_the_daemon_died_before_starting_is_queued_again() {
    let hang = "#!/bin/sh\nexec sleep 5\n";
    let mut d = Daemon::start_with(PLAIN, &[("systemd-run", hang), ("systemctl", FAKE_CTL)]);
    let id = d.submit(&["--no-gpu", "--requeue"], "true");
    d.job_state(id, "running");
    kill9(&mut d);
    // As left by an earlier run.
    std::fs::write(d.path("state/jobs/1.log"), "first run\n").unwrap();
    std::fs::write(d.path("bin/systemd-run"), FAKE_RUN).unwrap();
    d.child = spawn(d.dir.path());
    d.job_state(id, "done");
}

#[test]
fn a_restart_in_the_same_boot_does_not_rewrite_boot_id() {
    use std::os::unix::fs::MetadataExt;
    let mut d = Daemon::start(PLAIN);
    d.job_state(d.submit(&["--no-gpu"], "true"), "done");
    let inode = |d: &Daemon| std::fs::metadata(d.path("state/boot_id")).unwrap().ino();
    let before = inode(&d);
    let path = d.path("state/boot_id");
    let old = std::fs::metadata(&path).unwrap().modified().unwrap();
    pause(20);
    d.restart("-KILL");
    d.job_state(d.submit(&["--no-gpu"], "true"), "done");
    assert_eq!(inode(&d), before);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), old);
}

/// The resident server is up, and card 1 is the only other card with room.
fn resident(config: impl Fn(String) -> String) -> (Daemon, String) {
    let (backend, listen) = (backend(), free_port());
    let d = Daemon::start(&config(with_server(&backend, &listen)));
    for (name, free) in [("up", [2000, 24000]), ("down", [24000, 24000])] {
        std::fs::write(d.path(&format!("{name}.json")), probe(free)).unwrap();
    }
    d.until("llm running", |s| s["services"][0]["state"] == "running");
    std::fs::write(d.path("probe.json"), probe([2000, 24000])).unwrap();
    (d, listen)
}

#[test]
fn a_held_job_does_not_keep_the_server_down() {
    let (d, _) = resident(|c| c);
    let long = d.submit(&["--no-gpu"], "sleep 60");
    let after = format!("ok:{long}");
    let held = d.submit(&["--gpu", "0", "--vram", "1G", "--after", &after], "true");
    let render = d.submit(&["--gpu", "0", "--vram", "8G"], "sleep 1");
    d.job_state(render, "done");
    d.until("llm back", |s| {
        s["services"][0]["state"] == "running" && job(s, held)["state"] == "queued"
    });
}

#[test]
fn a_server_that_yielded_to_a_job_then_held_still_serves() {
    let (d, listen) = resident(|c| c.replace("cp down.json", "sleep 2; cp down.json"));
    let both = d.submit(&["--gpu", "0,1", "--vram", "8G"], "true");
    d.until("stopping", |s| s["services"][0]["state"] == "stopping");
    // The other card is drained before the job could start.
    assert_eq!(d.output(&["drain", "1"]).0, 0);
    d.until("stopped", |s| s["services"][0]["state"] != "stopping");
    assert!(use_it(&listen).starts_with("HTTP/1.1 200"));
    assert_eq!(job(&d.status().unwrap(), both)["state"], "queued");
}

#[test]
fn a_queued_job_above_a_lowered_quota_fails() {
    let mut d = Daemon::start(PLAIN);
    let block = d.submit(&["--gpu", "0"], "sleep 2");
    d.job_state(block, "running");
    let two = d.submit(&["--gpus", "2"], "true");
    let lower = format!("{PLAIN}[limits]\nmax_gpus = 1\n");
    std::fs::write(d.path("config.toml"), lower).unwrap();
    d.restart("-KILL");
    let status = d.job_state(two, "failed");
    let detail = job(&status, two)["detail"].clone();
    assert_eq!(detail, "never fits: above your limit of 1 cards");
}

#[test]
fn spent_card_hours_do_not_hold_cpu_only_jobs() {
    let config = format!("{PLAIN}history_days = 90\n[limits]\ngpu_hours = 0.0001\n");
    let mut d = Daemon::start(&config);
    let first = d.submit(&["--gpu", "0"], "sleep 1");
    d.job_state(first, "done");
    // Usage is worked out again when the daemon starts.
    d.restart("-KILL");
    let card = d.submit(&["--gpu", "0"], "true");
    let cpu = d.submit(&["--no-gpu"], "true");
    let status = d.job_state(cpu, "done");
    let detail = job(&status, card)["detail"].to_string();
    assert!(detail.contains("card-hours"), "{detail}");
}

/// Ports held by another program cost what listens on them, and nothing else.
#[test]
fn held_ports_are_reported_and_retried_and_no_login_link_is_handed_out() {
    let hold = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (web, gate) = (hold(), hold());
    let addr = |l: &std::net::TcpListener| l.local_addr().unwrap().to_string();
    let (web_at, gate_at) = (addr(&web), addr(&gate));
    let d = Daemon::start(&format!(
        "[daemon]\ndashboard = '{web_at}'\ngrace_s = 2\n\
         [[service]]\nname = 'llm'\ngpus = [0]\nvram = '1G'\nlisten = '{gate_at}'\n\
         backend = '{}'\ncontrol = {{ command = {{ start = ['true'], stop = ['true'] }} }}\n",
        free_port()
    ));
    let s = d.status().unwrap();
    assert!(s["error"]
        .as_str()
        .unwrap()
        .contains("another program holds"));
    assert_eq!(s["services"][0]["state"], "unavailable");
    assert_ne!(d.output(&["web"]).0, 0, "a link to someone else's port");
    let (code, said) = d.output(&["doctor"]);
    assert!(
        code != 0 && said.contains("another program holds"),
        "{said}"
    );
    // The rest works meanwhile.
    let id = d.submit(&["--no-gpu"], "true");
    d.job_state(id, "done");

    drop(web);
    d.until("the web port is ours", |_| d.output(&["web"]).0 == 0);
    assert_eq!(d.status().unwrap()["services"][0]["state"], "unavailable");
    drop(gate);
    let s = d.until("all ports ours", |s| s["error"].is_null());
    assert_eq!(s["services"][0]["state"], "stopped");
}

#[test]
fn a_server_ready_during_a_probe_keeps_its_memory() {
    let (backend, listen) = (free_port(), free_port());
    let config = with_server(&backend, &listen).replace("max_hold_s", "start_timeout_s");
    let d = Daemon::start(&config);
    d.until("starting", |s| s["services"][0]["state"] == "starting");
    // The next probe does not return until it is fed.
    let fifo = d.path("probe.fifo");
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    std::fs::rename(&fifo, d.path("probe.json")).unwrap();
    pause(1500);
    let listener = std::net::TcpListener::bind(&backend).unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        }
    });
    d.until("llm running", |s| s["services"][0]["state"] == "running");
    let id = d.submit(&["--gpu", "0", "--vram", "8G"], "true");
    // What the card looked like before the server had loaded.
    let mut stale = std::fs::OpenOptions::new()
        .write(true)
        .open(d.path("probe.json"))
        .unwrap();
    std::fs::write(d.path("loaded.json"), probe([4000, 24000])).unwrap();
    std::fs::rename(d.path("loaded.json"), d.path("probe.json")).unwrap();
    std::io::Write::write_all(&mut stale, probe([24000, 24000]).as_bytes()).unwrap();
    drop(stale);
    pause(1500);
    let s = d.status().unwrap();
    assert!(
        job(&s, id)["state"] == "queued",
        "started beside a server that fills the card: {s}"
    );
}

#[test]
fn a_log_that_cannot_be_written_stops_nothing() {
    let mut d = Daemon::start(PLAIN);
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    std::fs::write(d.path("config.toml"), dead_server("false", "false", 1)).unwrap();
    d.child = d
        .command()
        .arg("daemon")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Every write to the log now fails.
    drop(d.child.stderr.take());
    // It is also "stopped" before the first start.
    d.until("given up", |s| {
        let s = &s["services"][0];
        s["state"] == "stopped" && s["detail"].to_string().contains("stop failed (try 3/3)")
    });
}

#[test]
fn status_into_a_closed_pipe_does_not_panic() {
    let d = Daemon::start(PLAIN);
    let mut status = d
        .command()
        .arg("status")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(status.stdout.take());
    let out = status.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn output_into_a_closed_pipe_ends_quietly() {
    let d = Daemon::start(PLAIN);
    let id = d.submit(&["--no-gpu"], "seq 100000; sleep 1.1");
    d.job_state(id, "done");
    assert_eq!(d.output(&["key", "new"]).0, 0);
    let id = id.to_string();
    for args in [&["logs", &id][..], &["usage"], &["key", "list"], &["drain"]] {
        assert!(!d.output(args).1.is_empty(), "{args:?} prints nothing");
        let mut c = d.command();
        c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        drop(child.stdout.take());
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.is_empty(), "{args:?}: {err}");
    }
}

/// The API does this to a user with too many connections open: it accepts, then
/// hangs up, at times between a client's connect and its write.
#[test]
fn a_connection_dropped_at_once_kills_no_client() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let api = std::os::unix::net::UnixListener::bind(dir.path().join("sock")).unwrap();
    let client = |args: &[&str]| {
        let mut c = command(dir.path());
        c.args(args).stderr(Stdio::null()).spawn().unwrap()
    };
    let mut run = client(&["run", "--no-gpu", "--", "sh", "-c", "sleep 3; exit 7"]);
    let (mut lease, _) = api.accept().unwrap();
    let _ = lease.read(&mut [0; 4096]).unwrap();
    let events = "{\"event\":\"queued\",\"id\":1}\n{\"event\":\"granted\",\"unit\":\"u\",\
                  \"gpus\":[],\"env\":[],\"limits\":{\"cpus\":1,\"ram_mib\":1,\"cpu_list\":[]}}\n";
    write!(
        lease,
        "HTTP/1.1 200 OK\r\ncontent-length: 9999\r\n\r\n{events}"
    )
    .unwrap();
    pause(300);
    drop(lease);
    std::thread::spawn(move || {
        for c in api.incoming().flatten() {
            // Reading first, or the client sees the end before it writes.
            let _ = c.shutdown(std::net::Shutdown::Read);
            pause(50);
        }
    });
    for _ in 0..5 {
        assert_eq!(client(&["usage"]).wait().unwrap().code(), Some(2));
    }
    assert_eq!(run.wait().unwrap().code(), Some(7));
}

#[test]
fn an_attached_job_ends_at_its_time_limit() {
    let d = Daemon::start(PLAIN);
    for (id, args) in [(1, &["hold"][..]), (2, &["run", "--", "sleep", "30"][..])] {
        let mut args = args.to_vec();
        args.splice(1..1, ["--gpu", "0", "--time", "2s"]);
        let mut c = d.command();
        c.args(args).stdout(Stdio::null()).stderr(Stdio::null());
        let mut client = c.spawn().unwrap();
        d.job_state(id, "running");
        d.job_state(id, "failed");
        client.wait().unwrap();
    }
}

#[test]
fn a_server_stays_down_between_array_tasks_and_chained_jobs() {
    let (d, _) = resident(|c| c);
    let card = ["--gpu", "0", "--vram", "8G"];
    let a = d.submit(&[&card[..], &["--array", "0-1%1"]].concat(), "sleep 2");
    let after = format!("ok:{}", a + 1);
    let c = d.submit(&[&card[..], &["--after", &after]].concat(), "sleep 1");
    d.job_state(c, "done");
    d.until("llm back", |s| s["services"][0]["state"] == "running");
    let steps = std::fs::read_to_string(d.path("control.log")).unwrap();
    assert_eq!(steps, "down\nup\n");
}

#[test]
fn a_job_without_rm_in_its_path_is_not_run_twice() {
    let mut d = Daemon::start(PLAIN);
    let mut c = d.command();
    c.env("PATH", "/nonexistent")
        .args(["submit", "--no-gpu", "--ram", "100M", "--cpus", "1", "--"])
        .args(["/bin/sh", "-c", "echo x >> runs; exec /bin/sleep 6"]);
    assert!(c.output().unwrap().status.success());
    d.until("began", |_| d.path("runs").exists());
    d.restart("-KILL");
    pause(2500);
    assert_eq!(std::fs::read_to_string(d.path("runs")).unwrap(), "x\n");
}

#[test]
fn a_user_cannot_make_keys_without_end() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    let new = || request(&d, ALICE, "POST", "/v1/keys", "").contains("200 OK");
    assert_eq!((0..150).take_while(|_| new()).count(), 100);
}

#[test]
fn a_stopped_server_started_by_hand_is_noticed() {
    let up = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (backend, listen) = (backend_while(up.clone()), free_port());
    let d = Daemon::start(&with_server(&backend, &listen).replace("resident = true\n", ""));
    for (name, free) in [("up", [2000, 24000]), ("down", [24000, 24000])] {
        std::fs::write(d.path(&format!("{name}.json")), probe(free)).unwrap();
    }
    let is = |state: &str| d.until(state, |s| s["services"][0]["state"] == state);
    is("running");
    std::fs::write(d.path("probe.json"), probe([2000, 24000])).unwrap();
    let job = d.submit(&["--gpu", "0", "--vram", "8G"], "true");
    d.job_state(job, "done");
    is("stopped");
    up.store(false, SeqCst);
    pause(5000);
    up.store(true, SeqCst);
    is("running");
}

#[test]
fn the_first_look_at_many_servers_feeds_the_watchdog() {
    let dir = tempfile::tempdir().unwrap();
    let socket = std::os::unix::net::UnixDatagram::bind(dir.path().join("notify")).unwrap();
    // Accepts connections and never answers.
    let mute = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mute = mute.local_addr().map(|a| (mute, a.to_string())).unwrap();
    let config: String = (0..4)
        .map(|i| {
            with_server(&mute.1, &free_port())
                .replace(PLAIN, "")
                .replace("llm", &format!("s{i}"))
        })
        .collect();
    let _d = Daemon::start_in(dir, &format!("{PLAIN}{config}"), &[]);
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let start = Instant::now();
    let mut fed = 0;
    while fed < 3 && start.elapsed() < Duration::from_secs(7) {
        fed += u32::from(said(&socket).as_deref() == Some("WATCHDOG=1"));
    }
    assert_eq!(fed, 3, "not fed between servers");
}

/// Ignores SIGTERM, so it lives for exactly its grace after being told to leave.
const STUBBORN: &str = "trap '' TERM; echo up; sleep 30";
const QUICK: &str = "[daemon]\ndashboard = ''\ngrace_s = 1\n";

/// Submit a stubborn job and wait until its trap is in place.
fn stubborn(d: &Daemon, flags: &[&str]) -> u64 {
    let id = d.submit(flags, STUBBORN);
    d.until("trap set", |_| {
        d.output(&["logs", &id.to_string()]).1.contains("up")
    });
    id
}

fn state(d: &Daemon, id: u64) -> Value {
    job(&d.status().unwrap(), id)["state"].clone()
}

#[test]
fn a_job_has_its_own_grace_also_over_a_restart() {
    let mut d = Daemon::start(QUICK);
    let long = stubborn(&d, &["--no-gpu", "--grace", "6s"]);
    let plain = stubborn(&d, &["--no-gpu"]);
    for id in [long, plain] {
        assert_eq!(d.output(&["cancel", &id.to_string()]).0, 0);
    }
    let start = Instant::now();
    d.job_state(plain, "failed");
    pause(2000);
    d.restart("-KILL");
    pause(1000);
    assert_eq!(state(&d, long), "stopping");
    d.job_state(long, "failed");
    let took = start.elapsed();
    assert!(took < Duration::from_secs(10), "started again: {took:?}");
}

#[test]
fn a_time_limit_and_preemption_give_the_jobs_own_grace() {
    let d = Daemon::start(QUICK);
    let timed = stubborn(&d, &["--gpu", "0", "--time", "1s", "--grace", "6s"]);
    let polite = stubborn(&d, &["--gpu", "1", "--preemptible", "--grace", "6s"]);
    let mut hold = d
        .command()
        .args(["hold", "--gpu", "1", "--", "true"])
        .spawn()
        .unwrap();
    d.job_state(polite, "stopping");
    d.job_state(timed, "stopping");
    pause(3000);
    assert_eq!(state(&d, timed), "stopping");
    assert_eq!(state(&d, polite), "stopping");
    assert!(hold.try_wait().unwrap().is_none(), "the card was not free");
    assert!(hold.wait().unwrap().success());
    d.job_state(polite, "failed");
}

#[test]
fn an_attached_run_has_its_own_grace_and_keeps_what_is_left_of_it() {
    let mut d = Daemon::start(QUICK);
    let errors = d.path("run.err");
    let mut run = d
        .command()
        .args(["run", "--gpu", "0", "--grace", "8s", "--", "sh", "-c"])
        .arg("trap '' TERM; echo up; sleep 30")
        .stdout(std::fs::File::create(d.path("run.out")).unwrap())
        .stderr(std::fs::File::create(&errors).unwrap())
        .spawn()
        .unwrap();
    d.until("trap set", |_| {
        std::fs::read_to_string(d.path("run.out")).is_ok_and(|o| o.contains("up"))
    });
    assert_eq!(d.output(&["cancel", "1"]).0, 0);
    let start = Instant::now();
    pause(3000);
    d.restart("-KILL");
    assert!(run.try_wait().unwrap().is_none(), "killed early");
    run.wait().unwrap();
    let took = start.elapsed();
    assert!(took < Duration::from_secs(10), "grace began anew: {took:?}");
    let said = std::fs::read_to_string(errors).unwrap();
    // Told again after the restart, but only of what was left.
    assert_eq!(said.matches("stopping in").count(), 2, "{said}");
    assert_eq!(said.matches("stopping in 8s").count(), 1, "{said}");
}

#[test]
fn a_long_grace_needs_to_be_allowed() {
    let refused = |d: &Daemon, grace: &str| {
        let args = ["submit", "--no-gpu", "--ram", "100M", "--grace", grace];
        d.output(&[&args[..], &["--", "true"]].concat()).0 != 0
    };
    let d = Daemon::start(QUICK);
    assert!(!refused(&d, "10m"));
    assert!(refused(&d, "601s"));
    assert!(refused(&d, "0s"));
    let d = Daemon::start(&format!("{QUICK}[limits]\nmax_grace = '1h'\n"));
    assert!(!refused(&d, "1h"));
    assert!(refused(&d, "3601s"));
    // The daemon's own grace is always allowed.
    let d = Daemon::start(&format!("{PLAIN}[limits]\nmax_grace = '1s'\n"));
    assert!(!refused(&d, "2s"));
    assert!(refused(&d, "3s"));
    std::fs::write(d.path("config.toml"), "[limits]\nmax_grace = '2h'\n").unwrap();
    assert_ne!(d.output(&["check-config"]).0, 0);
}

#[test]
fn systemd_is_told_the_jobs_own_grace() {
    let tools = [("systemd-run", SYSTEMD_RUN), ("systemctl", SYSTEMCTL)];
    let d = Daemon::start_with(PLAIN, &tools);
    let id = d.submit(&["--no-gpu", "--grace", "45s"], "true");
    d.job_state(id, "done");
    let told = std::fs::read_to_string(d.path("bin/stop-timeouts")).unwrap();
    assert_eq!(told, "TimeoutStopSec=45\n");
}

/// What the scheduler expects to be free, and when, counts each job's grace.
#[test]
fn backfill_counts_each_jobs_own_grace() {
    let config = format!("{QUICK}[limits]\nmax_grace = '1h'\n");
    // A holder's grace moves the start of what waits for it further away, so
    // that something longer fits in front.
    let d = Daemon::start(&config);
    d.submit(
        &["--gpu", "0", "--time", "100s", "--grace", "200s"],
        "sleep 30",
    );
    d.submit(&["--gpu", "0,1"], "true");
    let short = d.submit(&["--gpu", "1", "--time", "150s"], "true");
    d.job_state(short, "done");
    // Also while it is stopping.
    let d = Daemon::start(&config);
    let a = stubborn(&d, &["--gpu", "0", "--grace", "200s"]);
    d.submit(
        &["--gpu", "1", "--vram", "10G", "--time", "100s"],
        "sleep 30",
    );
    assert_eq!(d.output(&["cancel", &a.to_string()]).0, 0);
    d.submit(&["--gpu", "0,1"], "true");
    let short = d.submit(&["--gpu", "1", "--vram", "10G", "--time", "150s"], "true");
    d.job_state(short, "done");
    // A waiter's grace makes it too long to run in front.
    let d = Daemon::start(&config);
    d.submit(&["--gpu", "0", "--time", "100s"], "sleep 30");
    d.submit(&["--gpu", "0,1"], "true");
    let long = d.submit(&["--gpu", "1", "--time", "60s", "--grace", "300s"], "true");
    pause(1500);
    assert_eq!(state(&d, long), "queued");
}

#[test]
fn a_whole_array_is_cancelled_at_once() {
    let d = Daemon::start(PLAIN);
    probed(&d);
    let array = |spec: &str| {
        let script = "echo $VRAMD_ARRAY_INDEX >> ran; [ $VRAMD_ARRAY_INDEX = 0 ] || sleep 30";
        d.submit(&["--no-gpu", "--array", spec], script)
    };
    let ran = || std::fs::read_to_string(d.path("ran")).unwrap_or_default();
    let ended = |ids: std::ops::Range<u64>| {
        d.until("array over", |s| {
            ids.clone()
                .all(|id| !["queued", "running"].contains(&job(s, id)["state"].as_str().unwrap()))
        });
    };
    // One running, the rest queued: none of those starts in its place.
    let first = array("1-4%1");
    d.job_state(first, "running");
    d.until("it ran", |_| ran() == "1\n");
    let cancel = |id: u64| d.output(&["cancel", "--array", &id.to_string()]).0;
    assert_eq!(cancel(first), 0);
    ended(first..first + 4);
    pause(500);
    assert_eq!(ran(), "1\n");
    assert_ne!(cancel(first), 0, "all have ended");

    // By a task that is not the first, after the first has ended; others stay.
    let other = d.submit(&["--no-gpu"], "sleep 30");
    let first = array("0-2");
    d.job_state(first, "done");
    d.job_state(first + 2, "running");
    assert_eq!(cancel(first + 2), 0);
    ended(first..first + 3);
    assert_eq!(state(&d, first), "done");
    assert_eq!(state(&d, other), "running");
    assert_ne!(cancel(other), 0, "not an array");
    assert_eq!(state(&d, other), "running");

    // Only its owner or an admin, told as for a job that never was.
    let body = r#"{"kind":"submit","name":"a","class":"batch","array":[0,1,2],"cmd":["sleep","30"],"cwd":"/","request":{"gpus":"none","vram_mib":0,"ram_mib":100,"cpus":1}}"#;
    let id = request(&d, ALICE, "POST", "/v1/jobs", body);
    let id: u64 = serde_json::from_str::<Value>(id.split_once('\n').unwrap().1).unwrap()["id"]
        .as_u64()
        .unwrap();
    let delete =
        |uid, id: u64| request(&d, uid, "DELETE", &format!("/v1/jobs/{id}?array=true"), "");
    let none = delete(BOB, 999);
    assert!(none.contains("no such job"), "{none}");
    assert_eq!(delete(BOB, id), none);
    assert_eq!(delete(BOB, id + 1), none);
    assert!(delete(ALICE, id + 1).starts_with("HTTP/1.1 204"));
    ended(id..id + 2);
}

#[test]
fn the_web_interface_cancels_a_whole_array() {
    let site = Site::start();
    let body = r#"{"kind":"submit","name":"a","class":"batch","array":[0,1,1],"cmd":["sleep","30"],"cwd":"/","request":{"gpus":"none","vram_mib":0,"ram_mib":100,"cpus":1}}"#;
    assert!(request(&site.d, ALICE, "POST", "/v1/jobs", body).contains("\"id\":1"));
    let (alice, bob) = (site.login(ALICE), site.login(BOB));
    let (_, task) = site.get(&alice, "/api/jobs/2");
    let task: Value = serde_json::from_str(&task).unwrap();
    assert_eq!(task["array_id"], "1", "{task}");
    let path = "/api/jobs/2/cancel?array=true";
    assert_eq!(status_of(&site.post(&bob, path, "")), "404");
    assert_eq!(status_of(&site.post(&alice, path, "")), "200");
    site.d.until("both over", |s| {
        [1, 2]
            .iter()
            .all(|&id| job(s, id)["state"] != "queued" && job(s, id)["state"] != "running")
    });
}

/// Rewrite the configuration and have the daemon read it; what it said.
fn reload(d: &Daemon, config: &str) -> (i32, String) {
    std::fs::write(d.path("config.toml"), config).unwrap();
    let out = d.command().args(["admin", "reload"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code().unwrap(), said)
}

#[test]
fn a_reload_changes_what_is_new_and_disturbs_nothing_that_runs() {
    let site = Site::start();
    let (d, base) = (&site.d, format!("[daemon]\ndashboard = '{}'\n", site.host));
    let session = site.login(ALICE);
    let pid = |d: &Daemon| d.child.id();
    let before = pid(d);
    let two = d.submit(&["--gpus", "2"], "sleep 6");
    d.job_state(two, "running");
    let mut run = d.command();
    run.args(["run", "--no-gpu", "--", "sh", "-c", "sleep 5; exit 7"]);
    let mut run = run.spawn().unwrap();
    d.job_state(2, "running");
    let queued = d.submit(&["--gpus", "2"], "true");

    let lower = format!("{base}[limits]\nmax_gpus = 1\nmax_time = '1h'\n[defaults]\ncpus = 3\n");
    assert!(request(d, BOB, "POST", "/v1/admin/reload", "").contains("only an admin"));
    assert_eq!(reload(d, &lower).0, 0);
    let refused = d
        .command()
        .args(["submit", "--gpus", "2", "--", "true"])
        .output();
    let refused = String::from_utf8_lossy(&refused.unwrap().stderr).into_owned();
    assert!(refused.contains("above your limit of 1 cards"), "{refused}");
    assert_eq!(d.output(&["submit", "--no-gpu", "--", "sleep", "30"]).0, 0);
    let s = d.job_state(4, "running");
    assert_eq!(job(&s, 4)["cpus"], 3);
    // Above the new limit, both go on; what only waited can never start now.
    assert_eq!(job(&s, two)["state"], "running", "{s}");
    assert_eq!(status_of(&site.get(&session, "/api/status")), "200");
    assert_eq!(run.wait().unwrap().code(), Some(7));
    d.job_state(two, "done");
    let s = d.job_state(queued, "failed");
    assert!(job(&s, queued)["detail"]
        .as_str()
        .unwrap()
        .contains("above your limit"));
    d.output(&["cancel", "4"]);

    // Wrong, gone, or not to be had without a restart: the old one stays, whole.
    let moved = lower
        .replace(&site.host, "127.0.0.1:1")
        .replace("cpus = 3", "cpus = 5");
    let (code, said) = reload(d, &moved);
    assert!(code == 2 && said.contains("[daemon] dashboard"), "{said}");
    let (code, said) = reload(d, &lower.replace("max_gpus", "max_gpu"));
    assert!(code == 2 && said.contains("max_gpu"), "{said}");
    std::fs::remove_file(d.path("config.toml")).unwrap();
    assert_eq!(d.output(&["admin", "reload"]).0, 2);
    assert_eq!(d.output(&["submit", "--no-gpu", "--", "true"]).0, 0);
    assert_eq!(job(&d.job_state(5, "done"), 5)["cpus"], 3);

    // SIGHUP does the same, and says in the log how it went.
    let hangup = |config: &str, said: &str| {
        let log = || std::fs::read_to_string(d.path("daemon.log")).unwrap();
        let old = log().len();
        std::fs::write(d.path("config.toml"), config).unwrap();
        // SAFETY: signals the daemon this test started.
        unsafe { libc::kill(d.child.id() as i32, libc::SIGHUP) };
        d.until(said, |_| log()[old..].contains(said));
    };
    hangup("nonsense", "not reloaded, the old one stays");
    hangup(
        &lower.replace("cpus = 3", "cpus = 4"),
        "configuration reloaded",
    );
    assert_eq!(d.output(&["submit", "--no-gpu", "--", "true"]).0, 0);
    assert_eq!(job(&d.job_state(6, "done"), 6)["cpus"], 4);
    assert_eq!(status_of(&site.get(&session, "/api/status")), "200");
    assert_eq!(pid(d), before);
}

#[test]
fn a_lowered_max_time_holds_for_jobs_that_wait() {
    let mut d = Daemon::start(PLAIN);
    let block = d.submit(&["--gpu", "0"], "sleep 6");
    d.job_state(block, "running");
    let long = d.submit(&["--gpu", "0", "--time", "10h"], "touch ran");
    let open = d.submit(&["--gpu", "0"], "sleep 60");
    let lower = format!("{PLAIN}[limits]\nmax_time = '4s'\n");
    assert_eq!(reload(&d, &lower).0, 0);
    let s = d.job_state(open, "running");
    // What ran already went on, and what may never start did not go first.
    assert_eq!(job(&s, block)["state"], "done", "{s}");
    assert_eq!(job(&s, long)["state"], "queued", "{s}");
    // It is on disk too.
    d.restart("-KILL");
    let s = d.job_state(open, "failed");
    let detail = |s: &Value, id| job(s, id)["detail"].as_str().unwrap().to_string();
    assert!(detail(&s, open).starts_with("time limit"), "{s}");
    let s = d.job_state(long, "failed");
    assert!(detail(&s, long).contains("above your maximum"), "{s}");
}

#[test]
fn a_reload_changes_how_long_a_gate_holds_a_request() {
    let (d, listen) = resident(|c| c);
    d.submit(&["--gpu", "0"], "sleep 30");
    d.job_state(1, "running");
    let config = std::fs::read_to_string(d.path("config.toml")).unwrap();
    let short = config.replace("max_hold_s = 20", "max_hold_s = 1");
    let long_held = through(&listen, "/v1/x");
    d.until("held", |s| s["services"][0]["waiting"] == 1);
    assert_eq!(reload(&d, &short).0, 0);
    let start = Instant::now();
    assert!(use_it(&listen).starts_with("HTTP/1.1 503"));
    assert!(start.elapsed() < Duration::from_secs(10));
    // The one from before is still held, and is served in its time.
    assert_eq!(d.status().unwrap()["services"][0]["waiting"], 1);
    d.output(&["cancel", "1"]);
    assert!(long_held.join().unwrap().starts_with("HTTP/1.1 200"));
}

#[test]
fn drain_preempt_clears_a_card_of_what_may_be_stopped() {
    let (d, listen) = resident(|c| c);
    let again = d.submit(&["--gpu", "0", "--vram", "1G", "--requeue"], "sleep 60");
    d.job_state(again, "running");
    let firm = d.submit(
        &["--gpu", "0", "--vram", "1G", "--name", "firm"],
        "sleep 60",
    );
    let gone = d.submit(&["--gpu", "0", "--vram", "1G", "--preemptible"], "sleep 60");
    let other = d.submit(&["--gpu", "1", "--vram", "1G", "--preemptible"], "sleep 60");
    for id in [firm, gone, other] {
        d.job_state(id, "running");
    }
    let later = d.submit(&["--gpu", "0", "--vram", "1G"], "sleep 60");
    d.job_state(later, "running");
    let (code, out) = d.output(&["drain", "0", "--preempt"]);
    assert_eq!(code, 0);
    let named: Vec<&str> = out.lines().collect();
    assert_eq!(named.len(), 2, "{out}");
    assert!(named[0].starts_with(&format!("job {firm} ")) && named[0].contains("(firm)"));
    assert!(named[1].starts_with(&format!("job {later} ")), "{out}");
    let s = d.job_state(again, "queued");
    d.job_state(gone, "failed");
    for id in [firm, later, other] {
        assert_eq!(job(&s, id)["state"], "running", "{s}");
    }
    // Queued behind it, but it keeps its place.
    let behind = d.submit(&["--gpu", "0"], "sleep 60");
    d.output(&["cancel", &firm.to_string()]);
    d.output(&["cancel", &later.to_string()]);
    d.job_state(later, "failed");
    assert_eq!(d.output(&["undrain", "0"]).0, 0);
    let s = d.job_state(again, "running");
    assert_eq!(job(&s, behind)["state"], "queued", "{s}");
    d.output(&["cancel", &behind.to_string()]);
    d.output(&["cancel", &again.to_string()]);
    d.output(&["cancel", &other.to_string()]);

    // The server leaves too, with nobody waiting for the card, and stays away.
    assert!(use_it(&listen).starts_with("HTTP/1.1 200"));
    assert_eq!(d.output(&["drain", "0", "--preempt"]), (0, String::new()));
    d.until("llm stopped", |s| s["services"][0]["state"] == "stopped");
    let wanted = through(&listen, "/v1/x");
    pause(2500);
    let s = d.status().unwrap();
    assert_eq!(s["services"][0]["state"], "stopped", "{s}");
    assert_eq!(d.output(&["undrain", "0"]).0, 0);
    assert!(wanted.join().unwrap().starts_with("HTTP/1.1 200"));
}

#[test]
fn an_admin_may_clear_a_card_from_the_web() {
    let site = Site::start();
    submit_as(&site.d, ALICE, "stays", "sleep 30");
    site.d.job_state(1, "running");
    let clear = r#"{"reason":"fan","preempt":true}"#;
    let (alice, root) = (site.login(ALICE), site.login(0));
    let no = site.post(&alice, "/api/gpus/0/drain", clear);
    assert_eq!(status_of(&no), "403");
    let (_, left) = site.post(&root, "/api/gpus/0/drain", clear);
    let left: Value = serde_json::from_str(&left).unwrap();
    assert_eq!(
        (&left["left"][0]["id"], &left["left"][0]["name"]),
        (&"1".into(), &"stays".into())
    );
}

#[test]
fn a_parked_job_waits_also_over_a_restart_and_lets_others_pass() {
    let mut d = Daemon::start(PLAIN);
    let busy = d.submit(&["--gpu", "0"], "sleep 2");
    d.job_state(busy, "running");
    let parked = d.submit(&["--gpu", "0"], "true").to_string();
    assert_eq!(d.output(&["park", &parked]).0, 0);
    let behind = d.submit(&["--gpu", "0"], "true");
    // The card it asks for goes to the one behind it.
    let s = d.job_state(behind, "done");
    let shown = job(&s, parked.parse().unwrap());
    assert_eq!(shown["state"], "queued", "{shown}");
    assert_eq!(shown["parked"], true, "{shown}");
    assert!(
        shown["detail"].as_str().unwrap().starts_with("parked"),
        "{shown}"
    );
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    d.child = spawn(d.dir.path());
    d.until("back, and still parked", |s| {
        job(s, parked.parse().unwrap())["detail"]
            .as_str()
            .is_some_and(|t| t.starts_with("parked"))
    });
    pause(1000);
    assert_eq!(state(&d, parked.parse().unwrap()), "queued");
    assert_eq!(d.output(&["unpark", &parked]).0, 0);
    d.job_state(parked.parse().unwrap(), "done");
    assert_ne!(d.output(&["park", &parked]).0, 0, "it has ended");
}

#[test]
fn a_queued_job_can_be_changed_and_a_running_one_cannot() {
    let mut d = Daemon::start(PLAIN);
    let busy = d.submit(&["--gpu", "0"], "sleep 30");
    d.job_state(busy, "running");
    let id = d.submit(&["--gpu", "0", "--vram", "8G"], "sleep 30");
    let args = |id: u64, change: &[&str]| {
        let id = id.to_string();
        d.output(&[&["edit", &id], change].concat()).0
    };
    assert_ne!(args(id, &[]), 0, "nothing to change");
    assert_ne!(args(id, &["--vram", "900G"]), 0, "never fits");
    assert_ne!(args(id, &["--cpus", "0"]), 0);
    assert_ne!(args(busy, &["--vram", "1G"]), 0, "it runs");
    let s = d.status().unwrap();
    assert_eq!(job(&s, id)["vram_mib"], 8192, "{s}");
    assert_eq!(
        args(id, &["--vram", "2G", "--cpus", "3", "--priority", "-4"]),
        0
    );
    assert_eq!(args(id, &["--time", "1s"]), 0);
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    d.child = spawn(d.dir.path());
    let s = d.until("back", |s| job(s, id)["state"] == "queued");
    assert_eq!(job(&s, id)["vram_mib"], 2048, "{s}");
    assert_eq!(job(&s, id)["cpus"], 3, "{s}");
    // To a card that is free, where the new time limit ends it.
    assert_eq!(d.output(&["edit", &id.to_string(), "--gpu", "1"]).0, 0);
    let s = d.job_state(id, "running");
    assert_eq!(job(&s, id)["gpus"], serde_json::json!([1]), "{s}");
    let s = d.job_state(id, "failed");
    assert!(
        job(&s, id)["detail"]
            .as_str()
            .unwrap()
            .contains("time limit"),
        "{s}"
    );
}

#[test]
fn an_array_is_parked_and_changed_as_one() {
    let d = Daemon::start(PLAIN);
    let first = d.submit(&["--no-gpu", "--array", "0-3%1"], "sleep 1");
    d.job_state(first, "running");
    let last = (first + 3).to_string();
    assert_eq!(d.output(&["park", "--array", &last]).0, 0);
    assert_eq!(d.output(&["edit", "--array", &last, "--cpus", "2"]).0, 0);
    d.job_state(first, "done");
    pause(700);
    let s = d.status().unwrap();
    for id in first + 1..first + 4 {
        assert_eq!(job(&s, id)["state"], "queued", "{s}");
        assert_eq!(job(&s, id)["cpus"], 2, "{s}");
    }
    assert_eq!(d.output(&["unpark", &last]).0, 0);
    d.job_state(first + 3, "done");
    assert_eq!(state(&d, first + 1), "queued");
    assert_eq!(d.output(&["unpark", "--array", &last]).0, 0);
    d.job_state(first + 2, "done");
}

#[test]
fn users_change_only_their_own_jobs_within_their_limits() {
    let site = Site::with("[limits]\nmax_cpus = 4\nmax_time = '1h'\n");
    let d = &site.d;
    let busy = d.submit(&["--gpu", "0"], "sleep 30");
    d.job_state(busy, "running");
    submit_as(d, ALICE, "a", "true");
    let id = busy + 1;
    let edit = |uid, body: &str| request(d, uid, "POST", &format!("/v1/jobs/{id}/edit"), body);
    let park = r#"{"parked":true}"#;
    let unpark = r#"{"parked":false}"#;
    assert!(edit(BOB, park).contains("no such job"));
    for refused in [
        r#"{"cpus":5}"#,
        r#"{"time_s":7200}"#,
        r#"{"priority":1}"#,
        r#"{"gpus":{"pinned":[0,0]}}"#,
        r#"{"gpus":"none","vram_mib":5}"#,
    ] {
        let said = edit(ALICE, refused);
        assert!(said.starts_with("HTTP/1.1 400"), "{refused}: {said}");
    }
    assert!(edit(ALICE, r#"{"class":"interactive"}"#).starts_with("HTTP/1.1 422"));
    assert!(edit(ALICE, park).starts_with("HTTP/1.1 204"));
    assert!(edit(ALICE, unpark).starts_with("HTTP/1.1 204"));

    // What an admin parks stays parked, whatever its owner says.
    assert!(edit(0, park).starts_with("HTTP/1.1 204"));
    assert!(edit(ALICE, park).starts_with("HTTP/1.1 204"));
    assert!(edit(ALICE, unpark).contains("only an admin"));
    d.until("told why", |s| job(s, id)["detail"] == "parked by an admin");
    let (alice, bob) = (site.login(ALICE), site.login(BOB));
    let path = format!("/api/jobs/{id}/edit");
    assert_eq!(status_of(&site.post(&bob, &path, unpark)), "404");
    assert_eq!(status_of(&site.post(&alice, &path, unpark)), "403");
    assert_eq!(status_of(&site.post(&alice, &path, r#"{"cpus":2}"#)), "200");
    let shown: Value =
        serde_json::from_str(&site.get(&alice, &format!("/api/jobs/{id}")).1).unwrap();
    assert_eq!(shown["parked"], true, "{shown}");
    assert_eq!(shown["cpus"], 2, "{shown}");
    let admin = site.login(0);
    assert_eq!(status_of(&site.post(&admin, &path, unpark)), "200");
    d.output(&["cancel", &busy.to_string()]);
    d.job_state(id, "done");
    assert_eq!(status_of(&site.post(&alice, &path, park)), "409");
}
