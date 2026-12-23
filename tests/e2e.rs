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
        let dir = tempfile::tempdir().unwrap();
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
