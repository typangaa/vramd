//! The real binary, with a fake machine and plain processes instead of systemd.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
        let dir = tempfile::tempdir().unwrap();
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
                "timed out: {what}: {status:?}"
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
        .current_dir(dir);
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
    command(dir)
        .arg("daemon")
        .stderr(Stdio::null())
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

fn free_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

fn backend() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            std::thread::spawn(move || {
                let mut buf = [0; 4096];
                if stream.read(&mut buf).unwrap_or(0) > 0 {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    );
                }
            });
        }
    });
    addr
}

fn get(addr: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s.write_all(b"GET /v1/x HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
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
        move || get(&listen)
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
        echo '0, GPU-0, fake, [N/A], [N/A], 0'\n\
        echo '1, GPU-1, fake, 0, 24000, 0' ;;\nesac\n";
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
    // Enough of systemd: `run` starts a process group, `kill` signals it, and
    // `show` fails while the file `broken` exists.
    let run = r#"#!/bin/sh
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
    let ctl = r#"#!/bin/sh
dir=$(dirname "$0")
case $2 in
  show)
    [ -e "$dir/broken" ] && exit 1
    shift 8
    for u; do
      state=inactive
      kill -0 "$(cat "$dir/$u.pid")" 2>/dev/null && state=active
      printf 'Id=%s\nActiveState=%s\nControlGroup=\n\n' "$u" "$state"
    done ;;
  kill) kill -s "${4#SIG}" -- "-$(cat "$dir/$5.pid")" ;;
esac
"#;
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
