//! Randomized stress test of a real daemon with a fake machine, a fake LLM
//! server and injected faults. Everything it checks is observed from outside:
//! the job processes in /proc, a ledger the jobs write, and the public API.
//!
//! Ignored by default. Parameters (environment):
//!   VRAMD_SOAK_SEED     first seed (default 1)
//!   VRAMD_SOAK_SECS     total run time (default 60); one episode per seed
//!   VRAMD_SOAK_EPISODE  seconds of chaos per episode (default 45)
//!   VRAMD_SOAK_DIR      where failed episodes are kept (default: temp dir)
//!   VRAMD_SOAK_SYSTEMD  set to run jobs under the real systemd user manager
//!
//! cargo test --release --test soak -- --ignored --nocapture

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_vramd");
const CARD: u64 = 24_000;
const ROOM_VRAM: u64 = 512;
const RAM: u64 = 64_000;
const ROOM_RAM: u64 = 1_024;
const CPUS: u64 = 16;
const ROOM_CPUS: u64 = 2;
const LLM_FULL: u64 = 16_000;
const LLM_MIN: u64 = 6_000;
const GRACE: u64 = 1;

/// The job: records its start and end, then sleeps.
const JOB: &str = r#"echo "S $VRAMD_JOB_ID $$ $(date +%s%N)" >> "$VS_LEDGER"
if [ "$3" = stubborn ]; then trap '' TERM; else trap 'kill $p; echo "E $VRAMD_JOB_ID 143 $(date +%s%N)" >> "$VS_LEDGER"; exit 143' TERM; fi
sleep "$1" & p=$!; wait $p
echo "E $VRAMD_JOB_ID $2 $(date +%s%N)" >> "$VS_LEDGER"
exit "$2""#;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

fn env_num(name: &str, default: u64) -> u64 {
    let value = std::env::var(name).ok().and_then(|v| v.parse().ok());
    value.unwrap_or(default)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mood {
    Works,
    Refuses,
    Hangs,
    Lies,
}

#[derive(Clone, Copy, PartialEq)]
enum ProbeFault {
    None,
    Garbage,
    Missing,
    Slow,
}

/// The fake machine.
struct World {
    ext: [u64; 2],
    llm_size: u64,
    mood: Mood,
    probe: ProbeFault,
}

/// One live job as /proc shows it.
#[derive(Debug, Clone)]
struct Live {
    tok: String,
    index: String,
    job: u64,
    pgrp: i32,
    cards: Vec<usize>,
    vram: u64,
    ram: u64,
    cpus: u64,
    array_limit: u64,
}

struct Shared {
    dir: PathBuf,
    /// The server is on the first one or both; the same size on each.
    llm_cards: usize,
    tag: String,
    unit: String,
    systemd: bool,
    world: Mutex<World>,
    live: Mutex<Vec<Live>>,
    violations: Mutex<Vec<String>>,
    stop: AtomicBool,
    /// Bumped whenever the daemon is killed.
    generation: AtomicU64,
    /// Probe files written so far.
    rounds: AtomicU64,
    started: Instant,
}

impl Shared {
    fn violate(&self, what: String) {
        let at = self.started.elapsed().as_secs_f64();
        let mut v = self.violations.lock().unwrap();
        // One of each kind is enough.
        let kind: String = what.chars().take(18).collect();
        if v.len() < 40 && !v.iter().any(|x| x.contains(&kind)) {
            eprintln!("VIOLATION at {at:.1}s: {what}");
            v.push(format!("{at:.1}s {what}"));
            self.event(&format!("VIOLATION {what}"));
        }
    }

    /// What was done when, to read a failed episode.
    fn event(&self, what: &str) {
        let path = self.dir.join("events");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let at = std::time::UNIX_EPOCH
                .elapsed()
                .unwrap_or_default()
                .as_nanos();
            let _ = f.write_all(format!("{at} {what}\n").as_bytes());
        }
    }

    fn llm_up(&self) -> bool {
        self.dir.join("llm.up").exists()
    }
}

fn ticks_of(pid: i32) -> Option<(char, i32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut f = stat.rsplit_once(')')?.1.split_whitespace();
    let state = f.next()?.chars().next()?;
    let _ppid = f.next()?;
    let pgrp = f.next()?.parse().ok()?;
    let start = f.nth(16)?.parse().ok()?;
    Some((state, pgrp, start))
}

/// Every process that started after `since` and carries our tag.
fn tagged(tag: &str, since: u64) -> Vec<(i32, i32, HashMap<String, String>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        let Some((state, pgrp, start)) = ticks_of(pid) else {
            continue;
        };
        if start < since || state == 'Z' {
            continue;
        }
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        let env: HashMap<String, String> = env
            .split(|b| *b == 0)
            .filter_map(|kv| {
                let kv = std::str::from_utf8(kv).ok()?;
                let (k, v) = kv.split_once('=')?;
                (k.starts_with("VS_") || k.starts_with("VRAMD_") || k == "CUDA_VISIBLE_DEVICES")
                    .then(|| (k.to_string(), v.to_string()))
            })
            .collect();
        if env.get("VS_TAG").is_some_and(|t| t == tag) {
            found.push((pid, pgrp, env));
        }
    }
    found
}

fn live_jobs(tag: &str, since: u64) -> Vec<Live> {
    let mut jobs: BTreeMap<(String, String, i32), Live> = BTreeMap::new();
    for (_, pgrp, env) in tagged(tag, since) {
        let (Some(tok), Some(job)) = (env.get("VS_TOK"), env.get("VRAMD_JOB_ID")) else {
            continue;
        };
        let num = |k: &str| env.get(k).and_then(|v| v.parse().ok()).unwrap_or(0);
        let index = env.get("VRAMD_ARRAY_INDEX").cloned().unwrap_or_default();
        let cards = env.get("CUDA_VISIBLE_DEVICES").map_or(vec![], |c| {
            c.split(',')
                .filter_map(|u| u.strip_prefix("GPU-")?.parse().ok())
                .collect()
        });
        jobs.insert(
            (tok.clone(), index.clone(), pgrp),
            Live {
                tok: tok.clone(),
                index,
                job: job.parse().unwrap_or(0),
                pgrp,
                cards,
                vram: num("VS_VRAM"),
                ram: num("VS_RAM"),
                cpus: num("VS_CPU"),
                array_limit: num("VS_LIMIT"),
            },
        );
    }
    jobs.into_values().collect()
}

/// Writes what nvidia-smi and the kernel would say, and samples the invariants.
fn monitor(shared: Arc<Shared>) {
    let since = ticks_of(std::process::id() as i32).unwrap().2;
    // (when, external use), to allow the daemon a slightly old view.
    let mut ext_seen: Vec<(Instant, [u64; 2])> = Vec::new();
    let mut known: HashSet<(u64, i32)> = HashSet::new();
    // Over-commit must be seen twice, as a scan is not atomic.
    let mut suspicious: HashSet<String> = HashSet::new();
    while !shared.stop.load(SeqCst) {
        let llm = shared.llm_up();
        let jobs = live_jobs(&shared.tag, since);
        let (ext, llm_size, fault) = {
            let w = shared.world.lock().unwrap();
            (w.ext, if llm { w.llm_size } else { 0 }, w.probe)
        };
        ext_seen.push((Instant::now(), ext));
        ext_seen.retain(|(t, _)| t.elapsed() < Duration::from_secs(4));
        let mut now = HashSet::new();
        let mut check = |key: String, bad: bool, what: &dyn Fn() -> String| {
            if bad {
                if suspicious.contains(&key) {
                    shared.violate(what());
                }
                now.insert(key);
            }
        };
        for card in 0..2 {
            let on: Vec<&Live> = jobs.iter().filter(|j| j.cards.contains(&card)).collect();
            let sum: u64 = on.iter().map(|j| j.vram).sum();
            let server = if card < shared.llm_cards { llm_size } else { 0 };
            let whole = on.iter().any(|j| j.vram == 0);
            check(
                format!("x{card}"),
                whole && (on.len() > 1 || server > 0),
                &|| format!("whole card {card} shared, llm {server}: {on:?}"),
            );
            // A server's size is what it takes: it may use the headroom.
            let room = if server > 0 { 0 } else { ROOM_VRAM };
            check(format!("v{card}"), sum + server > CARD - room, &|| {
                format!("VRAM over-committed on {card}: llm {server} + jobs {sum}: {on:?}")
            });
            // External use as old as the daemon's view may be.
            let low = ext_seen.iter().map(|(_, e)| e[card]).min().unwrap_or(0);
            for j in &on {
                if !known.contains(&(j.job, j.pgrp)) && j.vram > 0 {
                    check(
                        format!("e{card}"),
                        sum + server + low > CARD - room,
                        &|| {
                            format!(
                                "started into external use on {card}: ext {low} llm {server} jobs {sum}"
                            )
                        },
                    );
                }
            }
        }
        let ram: u64 = jobs.iter().map(|j| j.ram).sum();
        check("ram".into(), ram > RAM - ROOM_RAM, &|| {
            format!("RAM over-committed: {ram}: {jobs:?}")
        });
        let cpus: u64 = jobs.iter().map(|j| j.cpus).sum();
        check("cpu".into(), cpus > CPUS - ROOM_CPUS, &|| {
            format!("CPUs over-committed: {cpus}: {jobs:?}")
        });
        let mut runs: BTreeMap<(&str, &str), BTreeSet<i32>> = BTreeMap::new();
        let mut arrays: BTreeMap<&str, (BTreeSet<&str>, u64)> = BTreeMap::new();
        for j in &jobs {
            runs.entry((&j.tok, &j.index)).or_default().insert(j.pgrp);
            if j.array_limit > 0 {
                let a = arrays.entry(&j.tok).or_default();
                a.0.insert(&j.index);
                a.1 = j.array_limit;
            }
        }
        for (key, groups) in runs {
            check(format!("t{key:?}"), groups.len() > 1, &|| {
                format!("job runs twice at once: {key:?} {groups:?}")
            });
        }
        for (tok, (running, limit)) in arrays {
            check(format!("a{tok}"), running.len() as u64 > limit, &|| {
                format!("array limit {limit} broken: {tok} {running:?}")
            });
        }
        suspicious = now;
        known = jobs.iter().map(|j| (j.job, j.pgrp)).collect();
        *shared.live.lock().unwrap() = jobs.clone();

        // The probe file: external use, the server and what jobs allocated.
        let mut free = [CARD - ext[0], CARD - ext[1]];
        let mut processes = Vec::new();
        if llm {
            for (card, free) in free.iter_mut().enumerate().take(shared.llm_cards) {
                *free = free.saturating_sub(llm_size);
                processes.push(format!(
                    r#"{{"uuid":"GPU-{card}","pid":1,"used_mib":{llm_size},"cgroup":"/x/{}"}}"#,
                    shared.unit
                ));
            }
        }
        for j in &jobs {
            let kind = if j.job % 2 == 0 { "service" } else { "scope" };
            let prefix = if j.job % 2 == 0 { "job" } else { "run" };
            for &card in &j.cards {
                // Some jobs have allocated some of what they asked for.
                let used = (j.vram * (j.job % 3) / 2).min(free[card]);
                if used > 0 {
                    free[card] -= used;
                    processes.push(format!(
                        r#"{{"uuid":"GPU-{card}","pid":2,"used_mib":{used},"cgroup":"/x/vramd-{prefix}-{}.{kind}"}}"#,
                        j.job
                    ));
                }
            }
        }
        let gpu = |i: usize| {
            format!(
                r#"{{"index":{i},"uuid":"GPU-{i}","total_mib":{CARD},"free_mib":{}}}"#,
                free[i]
            )
        };
        let text = format!(
            r#"{{"gpus":[{},{}],"processes":[{}],"ram_total_mib":{RAM},"ram_available_mib":60000,"cpus":{CPUS}}}"#,
            gpu(0),
            gpu(1),
            processes.join(",")
        );
        put_probe(&shared.dir, fault, &text);
        shared.rounds.fetch_add(1, SeqCst);
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn put_probe(dir: &Path, fault: ProbeFault, text: &str) {
    let path = dir.join("probe.json");
    let tmp = dir.join("probe.tmp");
    let fifo = std::fs::metadata(&path)
        .is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_fifo(&m.file_type()));
    // Opened both ways a FIFO never blocks, and frees every reader waiting.
    let hand = || {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .ok()?;
        f.write_all(text.as_bytes()).ok()?;
        Some(f)
    };
    match fault {
        ProbeFault::Slow if fifo => {
            // Answer a reader that has waited.
            std::thread::sleep(Duration::from_millis(700));
            let f = hand();
            std::thread::sleep(Duration::from_millis(20));
            drop(f);
        }
        ProbeFault::Slow => {
            let name = std::ffi::CString::new(tmp.to_str().unwrap()).unwrap();
            let _ = std::fs::remove_file(&tmp);
            // SAFETY: a valid C string.
            unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
            let _ = std::fs::rename(&tmp, &path);
        }
        _ => {
            let new = match fault {
                ProbeFault::Garbage => "driver mismatch",
                _ => text,
            };
            std::fs::write(&tmp, new).unwrap();
            // Held over the change, so no reader is left in the old FIFO.
            let old = fifo.then(hand).flatten();
            if fault == ProbeFault::Missing {
                let _ = std::fs::remove_file(&path);
            } else {
                std::fs::rename(&tmp, &path).unwrap();
            }
            std::thread::sleep(Duration::from_millis(if fifo { 20 } else { 0 }));
            drop(old);
        }
    }
}

/// A server that answers health while `llm.up` exists and resizes as told.
fn llm_server(listener: TcpListener, shared: Arc<Shared>) {
    for stream in listener.incoming().flatten() {
        if shared.stop.load(SeqCst) {
            return;
        }
        let shared = shared.clone();
        std::thread::spawn(move || {
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = [0; 8192];
            let mut len = 0;
            // Head, then as much body as it announces.
            let text = loop {
                let n = stream.read(&mut buf[len..]).unwrap_or(0);
                len += n;
                let text = String::from_utf8_lossy(&buf[..len]).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let want = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")?
                                .trim()
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0usize);
                    if body.len() >= want {
                        break text;
                    }
                }
                if n == 0 {
                    return;
                }
            };
            if !shared.llm_up() {
                return;
            }
            let mut status = "200 OK";
            if text.starts_with("POST /v1/vram") {
                let body = text.split_once("\r\n\r\n").unwrap().1;
                let json: Value = serde_json::from_str(body).unwrap_or_default();
                let mood = shared.world.lock().unwrap().mood;
                match mood {
                    Mood::Refuses => status = "400 Bad Request",
                    Mood::Hangs => return std::thread::sleep(Duration::from_secs(40)),
                    Mood::Lies => {}
                    Mood::Works => {
                        let next = json["reserve_mib"].as_u64().map_or(LLM_FULL, |free| {
                            CARD.saturating_sub(free).clamp(LLM_MIN, LLM_FULL)
                        });
                        shared.world.lock().unwrap().llm_size = next;
                    }
                }
            } else if text.contains("/v1/slow") {
                std::thread::sleep(Duration::from_millis(700));
                if !shared.llm_up() {
                    return;
                }
            }
            // nvidia-smi shows what a server holds by the time it answers.
            let seen = shared.rounds.load(SeqCst);
            while shared.rounds.load(SeqCst) < seen + 2 && !shared.stop.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = stream.write_all(
                format!("HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                    .as_bytes(),
            );
        });
    }
}

/// One request on the control socket: status code, body and how long it took.
fn api(sock: &Path, method: &str, path: &str) -> Option<(u16, String, Duration)> {
    let start = Instant::now();
    let mut s = UnixStream::connect(sock).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let head = format!("{method} {path} HTTP/1.1\r\nhost: vramd\r\nconnection: close\r\n\r\n");
    s.write_all(head.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    let code = out.split(' ').nth(1)?.parse().ok()?;
    let body = out.split_once("\r\n\r\n")?.1.to_string();
    // Chunked bodies: the JSON is what lies between the braces.
    Some((code, body, start.elapsed()))
}

/// The JSON object in a chunked body.
fn parse(body: &str) -> Option<Value> {
    serde_json::from_str(&body[body.find('{')?..=body.rfind('}')?]).ok()
}

/// The history, every page of it.
fn history(sock: &Path) -> Option<BTreeMap<u64, Value>> {
    let mut all = BTreeMap::new();
    let mut before = u64::MAX >> 1;
    loop {
        let (code, body, _) = api(
            sock,
            "GET",
            &format!("/v1/history?limit=1000&before={before}"),
        )?;
        assert_eq!(code, 200, "{body}");
        let json = &body[body.find('[')?..=body.rfind(']')?];
        let rows: Vec<Value> = serde_json::from_str(json).expect("history json");
        let last = rows.len() < 1000;
        for r in rows {
            before = before.min(r["id"].as_u64().unwrap());
            all.insert(r["id"].as_u64().unwrap(), r);
        }
        if last {
            return Some(all);
        }
    }
}

#[derive(Default, Clone)]
struct Sub {
    requeue: bool,
    preemptible: bool,
    time: bool,
    after: Vec<(bool, u64)>,
    cancelled: bool,
    /// The daemon died before it could record that it was stopping this job.
    unrecorded: bool,
    interactive: bool,
    canary: bool,
}

struct Attached {
    child: Child,
    err: PathBuf,
    ids: Option<u64>,
    bare_hold: bool,
    born: Instant,
    life: Duration,
}

fn wall_ns() -> u128 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.unwrap().as_nanos()
}

/// Seconds the machine has spent suspended since it booted.
fn suspended_s() -> i64 {
    let read = |clock| {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: the kernel fills the struct it is given.
        unsafe { libc::clock_gettime(clock, &mut t) };
        t.tv_sec * 1000 + t.tv_nsec / 1_000_000
    };
    (read(libc::CLOCK_BOOTTIME) - read(libc::CLOCK_MONOTONIC)) / 1000
}

#[derive(Default)]
struct Totals {
    episodes: u64,
    jobs: u64,
    runs: u64,
    attached: u64,
    cancels: u64,
    changes: u64,
    kills: u64,
    disk_full: u64,
    probe_faults: u64,
    gate_requests: u64,
    gate_codes: BTreeMap<u16, u64>,
    status_ms: Vec<f64>,
    big_queue_ms: Vec<f64>,
    canary_s: Vec<f64>,
    idle_cpu_pct: Vec<f64>,
    max_fds: usize,
    max_threads: u64,
    max_rss_mib: u64,
}

struct Episode {
    shared: Arc<Shared>,
    rng: Rng,
    daemon: Child,
    acked: BTreeMap<u64, Sub>,
    attached: Vec<Attached>,
    listen: String,
    requests: Vec<std::thread::JoinHandle<()>>,
    gate_log: Arc<Mutex<Vec<u16>>>,
    token: u64,
    disk_full_until: Option<Instant>,
    probe_until: Option<Instant>,
    ext_until: Option<Instant>,
    mood_until: Option<Instant>,
    drained: Option<(usize, Instant)>,
    /// Since when, until the first try to unpark it.
    parked: BTreeMap<u64, Option<u128>>,
}

fn command(shared: &Shared) -> Command {
    let dir = &shared.dir;
    let mut c = Command::new(BIN);
    c.env("VRAMD_FAKE_PROBE", dir.join("probe.json"))
        .env("VRAMD_STATE_DIR", dir.join("state"))
        .env("VRAMD_SOCKET", dir.join("sock"))
        .env("VRAMD_CONFIG", dir.join("config.toml"))
        .env_remove("VRAMD_NO_SYSTEMD")
        .current_dir(dir);
    if !shared.systemd {
        let path = std::env::var("PATH").unwrap_or_default();
        c.env("VRAMD_NO_SYSTEMD", "1")
            .env("PATH", format!("{}:{path}", dir.join("bin").display()));
    }
    c
}

fn spawn_daemon(shared: &Shared) -> Child {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(shared.dir.join("daemon.log"))
        .unwrap();
    let mut c = command(shared);
    c.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // So that a file size limit fails writes instead of killing.
    // SAFETY: signal() is async-signal-safe.
    unsafe {
        c.pre_exec(|| {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = c.spawn().unwrap();
    let mut pipe = child.stderr.take().unwrap();
    let mut log = log;
    std::thread::spawn(move || std::io::copy(&mut pipe, &mut log));
    child
}

fn set_fsize(pid: u32, limit: u64) {
    let new = libc::rlimit {
        rlim_cur: limit,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: a valid struct; the old limit is not asked for.
    unsafe {
        libc::prlimit(pid as i32, libc::RLIMIT_FSIZE, &new, std::ptr::null_mut());
    }
}

/// CPU seconds of a process so far.
fn cpu_s(pid: u32) -> f64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map_or(vec![], |x| x.1.split_whitespace().collect());
    let ticks = |i: usize| {
        fields
            .get(i)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    // SAFETY: no memory effects.
    (ticks(11) + ticks(12)) / unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64
}

fn footprint(pid: u32) -> (usize, u64, u64) {
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, |d| d.count());
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let field = |k: &str| {
        let line = status.lines().find_map(|l| l.strip_prefix(k));
        line.and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (fds, field("Threads:"), field("VmRSS:") / 1024)
}

impl Episode {
    fn new(seed: u64, dir: PathBuf, systemd: bool) -> Self {
        let tag = format!("{}-{seed}", std::process::id());
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // Unit names are built from ids: keep parallel daemons apart.
        let floor =
            10_000_000 + (std::process::id() as u64 % 9_000) * 100_000 + (seed % 100) * 1_000;
        std::fs::write(dir.join("state/last_id"), floor.to_string()).unwrap();
        let unit = format!("vsoak-llm-{tag}.service");
        let free_port = || {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        // Bound first, or it could be given the port meant for `listen`.
        let backend = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = free_port();
        let backend_addr = backend.local_addr().unwrap().to_string();
        let d = dir.display();
        let control = if systemd {
            format!(
                "control = {{ command = {{ start = ['touch', '{d}/llm.up'], stop = ['rm', '-f', '{d}/llm.up'] }} }}\n"
            )
        } else {
            format!(
                "control = {{ systemd = '{unit}' }}\nmin_vram = '{LLM_MIN}M'\n\
                 resize = {{ http = {{ path = '/v1/vram', body = '{{\"reserve_mib\":{{free_mib}}}}' }} }}\n\
                 restore = {{ http = {{ path = '/v1/vram', body = '{{\"reserve_mib\":null}}' }} }}\n"
            )
        };
        let script = format!(
            "#!/bin/sh\npid='{d}/state/{unit}.pid'\necho \"$(date +%s%N) systemctl $*\" >> '{d}/events'\ncase \"$*\" in\n\
             *start*) kill -0 -- -$(cat \"$pid\") 2>/dev/null || env -u VS_TAG setsid sh -c 'echo $$ > \"$0\"; exec sleep 3600' \"$pid\" </dev/null >/dev/null 2>&1 &\n\
             sleep 0.1; touch '{d}/llm.up' ;;\n\
             *stop*) rm -f '{d}/llm.up'; kill -9 -- -$(cat \"$pid\") 2>/dev/null; rm -f \"$pid\" ;;\n\
             esac\nexit 0\n"
        );
        std::fs::write(dir.join("bin/systemctl"), script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            dir.join("bin/systemctl"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let llm_cards = 1 + (seed % 2) as usize;
        let gpus = ["0", "0, 1"][llm_cards - 1];
        let config = format!(
            "[daemon]\ndashboard = ''\ngrace_s = {GRACE}\n\
             [headroom]\nvram = {ROOM_VRAM}\nram = {ROOM_RAM}\ncpus = {ROOM_CPUS}\nidle = 2048\n\
             [[service]]\nname = 'llm'\ngpus = [{gpus}]\nvram = '{LLM_FULL}M'\nlisten = '{listen}'\n\
             backend = '{backend_addr}'\nresident = true\nidle_yield_s = 1\nmax_hold_s = 8\n\
             drain_timeout_s = 4\nstart_timeout_s = 5\nresponse_timeout_s = 5\n{control}"
        );
        std::fs::write(dir.join("config.toml"), config).unwrap();
        let shared = Arc::new(Shared {
            dir: dir.clone(),
            llm_cards,
            tag,
            unit,
            systemd,
            world: Mutex::new(World {
                ext: [0, 0],
                llm_size: LLM_FULL,
                mood: Mood::Works,
                probe: ProbeFault::None,
            }),
            live: Mutex::new(Vec::new()),
            violations: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            rounds: AtomicU64::new(0),
            started: Instant::now(),
        });
        std::fs::write(
            dir.join("probe.json"),
            format!(
                r#"{{"gpus":[],"ram_total_mib":{RAM},"ram_available_mib":60000,"cpus":{CPUS}}}"#
            ),
        )
        .unwrap();
        std::thread::spawn({
            let s = shared.clone();
            move || monitor(s)
        });
        std::thread::spawn({
            let s = shared.clone();
            move || llm_server(backend, s)
        });
        std::thread::sleep(Duration::from_millis(100));
        let daemon = spawn_daemon(&shared);
        let ep = Episode {
            rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            shared,
            daemon,
            acked: BTreeMap::new(),
            attached: Vec::new(),
            listen,
            requests: Vec::new(),
            gate_log: Arc::default(),
            token: 0,
            disk_full_until: None,
            probe_until: None,
            ext_until: None,
            mood_until: None,
            drained: None,
            parked: BTreeMap::new(),
        };
        ep.wait_up();
        ep
    }

    fn sock(&self) -> PathBuf {
        self.shared.dir.join("sock")
    }

    fn wait_up(&self) {
        let start = Instant::now();
        while api(&self.sock(), "GET", "/v1/status").is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "daemon does not come up, see {}",
                self.shared.dir.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn command(&self) -> Command {
        let mut c = command(&self.shared);
        c.env("VS_TAG", &self.shared.tag)
            .env("VS_LEDGER", self.shared.dir.join("ledger"));
        c
    }

    /// Random resource flags, and what the job script is told about them.
    fn resources(&mut self, c: &mut Command) -> Vec<String> {
        let r = &mut self.rng;
        let mut flags: Vec<String> = Vec::new();
        let mut vram = 0;
        match r.below(10) {
            0 | 1 => flags.push("--no-gpu".into()),
            2 => flags.extend(["--gpus".into(), "2".into()]),
            3 => flags.extend(["--gpu".into(), r.below(2).to_string()]),
            n => {
                if n == 4 {
                    flags.extend(["--gpus".into(), "2".into()]);
                } else if n < 7 {
                    flags.extend(["--gpu".into(), r.below(2).to_string()]);
                }
                vram = [500, 2_000, 6_000, 9_000, 14_000, 23_000][r.below(6) as usize];
                flags.extend(["--vram".into(), format!("{vram}M")]);
            }
        }
        let ram = [100, 100, 1_000, 1_000, 8_000, 8_000, 30_000][r.below(7) as usize];
        let cpus = [1, 1, 2, 4, 8][r.below(5) as usize];
        flags.extend(["--ram".into(), format!("{ram}M")]);
        flags.extend(["--cpus".into(), cpus.to_string()]);
        c.env("VS_VRAM", vram.to_string())
            .env("VS_RAM", ram.to_string())
            .env("VS_CPU", cpus.to_string())
            .env("VS_LIMIT", "0");
        flags
    }

    fn job_args(&mut self) -> Vec<String> {
        let r = &mut self.rng;
        let secs = format!("0.{}", 1 + r.below(9));
        let secs = if r.chance(12) { "4".into() } else { secs };
        let code = if r.chance(15) { "3" } else { "0" };
        let how = if r.chance(12) { "stubborn" } else { "polite" };
        ["--", "sh", "-c", JOB, "job", &secs, code, how]
            .map(String::from)
            .to_vec()
    }

    fn submit(&mut self, kind: u64) {
        self.token += 1;
        let mut c = self.command();
        c.env("VS_TOK", format!("s{}", self.token));
        let mut flags = self.resources(&mut c);
        let mut sub = Sub::default();
        let mut tasks = 1;
        if self.rng.chance(25) {
            flags.extend([
                "--priority".into(),
                (self.rng.below(5) as i64 - 2).to_string(),
            ]);
        }
        if self.rng.chance(8) {
            flags.extend(["--class".into(), "interactive".into()]);
            sub.interactive = true;
        }
        if self.rng.chance(15) {
            flags.push("--requeue".into());
            sub.requeue = true;
            sub.preemptible = true;
        } else if self.rng.chance(10) {
            flags.push("--preemptible".into());
            sub.preemptible = true;
        }
        if self.rng.chance(20) {
            flags.extend(["--time".into(), format!("{}s", 1 + self.rng.below(4))]);
            sub.time = true;
        }
        if kind == 1 {
            tasks = 2 + self.rng.below(8);
            let limit = 1 + self.rng.below(3);
            flags.extend(["--array".into(), format!("{tasks}%{limit}")]);
            c.env("VS_LIMIT", limit.to_string());
        }
        if kind == 2 && !self.acked.is_empty() {
            let ids: Vec<u64> = self.acked.keys().rev().take(20).copied().collect();
            let mut after = Vec::new();
            for _ in 0..1 + self.rng.below(2) {
                let on = ids[self.rng.below(ids.len() as u64) as usize];
                let ok = self.rng.chance(60);
                sub.after.push((ok, on));
                after.push(format!("{}:{on}", if ok { "ok" } else { "any" }));
            }
            flags.extend(["--after".into(), after.join(",")]);
        }
        let job = self.job_args();
        let out = c.arg("submit").args(&flags).args(&job).output().unwrap();
        if !out.status.success() {
            return;
        }
        let first: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        for id in first..first + tasks {
            self.acked.insert(id, sub.clone());
        }
    }

    /// `vramd run` or `vramd hold`, in a process group of their own.
    fn attach(&mut self, totals: &mut Totals) {
        if self.attached.len() >= 6 {
            return;
        }
        self.token += 1;
        totals.attached += 1;
        let mut c = self.command();
        c.env("VS_TOK", format!("r{}", self.token));
        let mut bare = false;
        if self.rng.chance(30) {
            let card = self.rng.below(2).to_string();
            c.env("VS_VRAM", "0")
                .env("VS_RAM", "0")
                .env("VS_CPU", "0")
                .env("VS_LIMIT", "0");
            c.args(["hold", "--gpu", &card]);
            if self.rng.chance(40) {
                c.args(["--time", "2s"]);
            }
            bare = self.rng.chance(35);
            if !bare {
                c.args(["--", "sh", "-c", JOB, "job", "0.8", "0", "polite"]);
            }
        } else {
            let mut flags = self.resources(&mut c);
            if self.rng.chance(20) {
                flags.push("--preemptible".into());
            }
            let mut job = self.job_args();
            // Without systemd only the command itself can be signalled.
            *job.last_mut().unwrap() = "polite".into();
            c.arg("run").args(&flags).args(&job);
        }
        let err = self.shared.dir.join(format!("attached-{}", self.token));
        let child = c
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&err).unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        self.attached.push(Attached {
            child,
            err,
            ids: None,
            bare_hold: bare,
            born: Instant::now(),
            life: Duration::from_millis(500 + self.rng.below(5_000)),
        });
    }

    fn tend_attached(&mut self, all: bool) {
        let mut keep = Vec::new();
        for mut a in std::mem::take(&mut self.attached) {
            if a.ids.is_none() {
                let text = std::fs::read_to_string(&a.err).unwrap_or_default();
                a.ids = text.lines().find_map(|l| {
                    l.strip_prefix("vramd: job ")?
                        .strip_suffix(" queued")?
                        .parse()
                        .ok()
                });
                if let Some(id) = a.ids {
                    self.acked.entry(id).or_insert_with(|| Sub {
                        preemptible: true,
                        time: true,
                        ..Sub::default()
                    });
                }
            }
            if a.child.try_wait().unwrap().is_some() {
                continue;
            }
            // A bare hold runs until told; others sometimes lose their client.
            let old = a.born.elapsed() > a.life;
            let slow = a.born.elapsed() > Duration::from_secs(40);
            if (all && a.bare_hold) || (old && (a.bare_hold || self.rng.chance(1))) || slow {
                if slow && !a.bare_hold {
                    if let Some(sub) = a.ids.and_then(|id| self.acked.get_mut(&id)) {
                        sub.cancelled = true;
                    }
                }
                let signal = if a.bare_hold {
                    libc::SIGINT
                } else {
                    libc::SIGKILL
                };
                if let Some(sub) = a.ids.and_then(|id| self.acked.get_mut(&id)) {
                    sub.cancelled = true;
                }
                // SAFETY: the group of a child we have not reaped.
                unsafe { libc::kill(-(a.child.id() as i32), signal) };
            }
            keep.push(a);
        }
        self.attached = keep;
    }

    fn gate_request(&mut self, totals: &mut Totals) {
        self.requests.retain(|r| !r.is_finished());
        if self.requests.len() >= 12 {
            return;
        }
        totals.gate_requests += 1;
        let (addr, shared, log) = (
            self.listen.clone(),
            self.shared.clone(),
            self.gate_log.clone(),
        );
        let path = if self.rng.chance(40) { "slow" } else { "x" };
        // Those that only look are not waited for.
        let method = if self.rng.chance(25) { "GET" } else { "POST" };
        let impatient = self.rng.chance(10);
        // Read here: by the time the thread runs, a kill may have begun.
        let generation = shared.generation.load(SeqCst);
        self.requests.push(std::thread::spawn(move || {
            let start = Instant::now();
            let mut out = String::new();
            let sent = TcpStream::connect(&addr).and_then(|mut s| {
                s.set_read_timeout(Some(Duration::from_millis(if impatient {
                    300
                } else {
                    30_000
                })))?;
                let head = format!(
                    "{method} /v1/{path} HTTP/1.1\r\nhost: localhost\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                s.write_all(head.as_bytes())?;
                s.read_to_string(&mut out)
            });
            let code = out.split(' ').nth(1).and_then(|c| c.parse().ok());
            match code {
                Some(c) => {
                    log.lock().unwrap().push(c);
                    if ![200, 502, 503, 504].contains(&c) {
                        shared.violate(format!("gate answered {c}"));
                    }
                }
                // Killing the daemon drops its connections.
                None if impatient || shared.generation.load(SeqCst) != generation => {}
                None if shared.stop.load(SeqCst) => {}
                None => {
                    // Refused because the daemon is down or not yet listening.
                    let refused = sent
                        .as_ref()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused);
                    if !refused {
                        shared.violate(format!(
                            "gate request lost after {:?}: {sent:?}",
                            start.elapsed()
                        ));
                    }
                }
            }
        }));
    }

    fn kill_daemon(&mut self, totals: &mut Totals) {
        totals.kills += 1;
        self.shared.event("kill daemon");
        // What it cannot write dies with it, and only it can say what that is.
        let status = api(&self.sock(), "GET", "/v1/status").and_then(|s| parse(&s.1));
        let status = status.unwrap_or_default();
        let error = status["error"].as_str().unwrap_or_default();
        if error.starts_with("cannot write the database") {
            for job in status["jobs"].as_array().into_iter().flatten() {
                let why = job["detail"].as_str().unwrap_or_default();
                let told = ["cancelled", "preempted", "time limit"];
                if job["state"] == "queued" || !told.iter().any(|t| why.starts_with(t)) {
                    continue;
                }
                if let Some(sub) = job["id"].as_u64().and_then(|id| self.acked.get_mut(&id)) {
                    sub.unrecorded = true;
                    self.shared.event(&format!("unrecorded {job}"));
                }
            }
        }
        self.shared.generation.fetch_add(1, SeqCst);
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        std::thread::sleep(Duration::from_millis(self.rng.below(800)));
        self.shared.generation.fetch_add(1, SeqCst);
        self.disk_full_until = None;
        self.daemon = spawn_daemon(&self.shared);
        self.wait_up();
    }

    fn cancel(&mut self, id: u64, totals: &mut Totals) {
        if let Some((code, _, _)) = api(&self.sock(), "DELETE", &format!("/v1/jobs/{id}")) {
            // Refused because it cannot be recorded still cancels.
            if let Some(sub) = self.acked.get_mut(&id) {
                sub.cancelled = true;
            }
            self.shared.event(&format!("cancel {id}: {code}"));
            totals.cancels += u64::from(code == 204);
        }
    }

    fn edit(&mut self, id: u64, change: &[&str]) -> std::process::Output {
        let mut c = self.command();
        c.arg(change[0]).arg(id.to_string()).args(&change[1..]);
        c.output().unwrap()
    }

    /// Change or park a job that may be queued.
    fn change(&mut self, id: u64, totals: &mut Totals) {
        let done = match self.rng.below(4) {
            0 => {
                let Some(sub) = self.acked.get_mut(&id) else {
                    return;
                };
                // Also if the daemon dies before it can say so.
                sub.time = true;
                self.edit(id, &["edit", "--time", "3s"]).status.success()
            }
            1 => {
                let priority = (self.rng.below(5) as i64 - 2).to_string();
                let change = ["edit", "--priority", &priority, "--cpus", "8"];
                self.edit(id, &change).status.success()
            }
            _ => {
                let done = self.edit(id, &["park"]).status.success();
                self.shared.event(&format!("park {id}: {done}"));
                // Without an answer it may be parked, or have started.
                self.parked.insert(id, done.then(wall_ns));
                done
            }
        };
        totals.changes += u64::from(done);
    }

    /// None may have started since it was parked.
    fn unpark(&mut self) {
        let ledger = std::fs::read_to_string(self.shared.dir.join("ledger")).unwrap_or_default();
        for (id, since) in std::mem::take(&mut self.parked) {
            let tag = format!("S {id} ");
            let mut starts = ledger.lines().filter_map(|l| l.strip_prefix(&tag));
            let after = |at: &str| at.split(' ').nth(1)?.parse::<u128>().ok();
            if starts.any(|at| since.is_some_and(|since| after(at) > Some(since))) {
                self.shared
                    .violate(format!("job {id} started while parked"));
            }
            let out = self.edit(id, &["unpark"]);
            // It started or ended after all.
            let over = String::from_utf8_lossy(&out.stderr).contains("already");
            if !out.status.success() && !over {
                self.parked.insert(id, None);
            }
        }
    }

    fn expire(&mut self, all: bool) {
        if !self.parked.is_empty() && (all || self.rng.chance(3)) {
            self.unpark();
        }
        let due = |t: &mut Option<Instant>| {
            let due = t.is_some_and(|t| all || t <= Instant::now());
            if due {
                *t = None;
            }
            due
        };
        if due(&mut self.disk_full_until) {
            set_fsize(self.daemon.id(), libc::RLIM_INFINITY);
        }
        if due(&mut self.probe_until) {
            self.shared.world.lock().unwrap().probe = ProbeFault::None;
        }
        if due(&mut self.ext_until) {
            self.shared.world.lock().unwrap().ext = [0, 0];
        }
        if due(&mut self.mood_until) {
            self.shared.world.lock().unwrap().mood = Mood::Works;
        }
        if let Some((card, until)) = self.drained {
            if all || until <= Instant::now() {
                let done = api(&self.sock(), "DELETE", &format!("/v1/drains/{card}"));
                if done.is_some_and(|d| d.0 == 200) {
                    self.drained = None;
                }
            }
        }
    }

    fn step(&mut self, totals: &mut Totals) {
        let soon = |ms: u64| Some(Instant::now() + Duration::from_millis(ms));
        let what = self.rng.below(100);
        if (59..90).contains(&what) {
            self.shared.event(&format!("step {what}"));
        }
        match what {
            0..=27 => self.submit(0),
            28..=33 => self.submit(1),
            34..=41 => self.submit(2),
            42..=49 => self.attach(totals),
            50..=58 => {
                if let Some(&last) = self.acked.keys().next_back() {
                    let back = self.rng.below(30.min(self.acked.len() as u64));
                    let id = last.saturating_sub(back);
                    match what {
                        50..=54 => self.cancel(id, totals),
                        _ => self.change(id, totals),
                    }
                }
            }
            59..=70 => self.gate_request(totals),
            71..=73 => {
                let card = self.rng.below(2) as usize;
                if self.drained.is_none() {
                    let out = self
                        .command()
                        .args(["drain", &card.to_string()])
                        .output()
                        .unwrap();
                    // Drained even if the daemon died before it could say so.
                    let _ = out;
                    self.drained = Some((card, soon(self.rng.below(2_500)).unwrap()));
                }
            }
            74..=77 => {
                let mood = [Mood::Refuses, Mood::Hangs, Mood::Lies][self.rng.below(3) as usize];
                self.shared.world.lock().unwrap().mood = mood;
                self.mood_until = soon(self.rng.below(6_000));
            }
            78..=79 => {
                // The server crashes.
                if !self.shared.systemd {
                    let pid = self
                        .shared
                        .dir
                        .join(format!("state/{}.pid", self.shared.unit));
                    if let Ok(Ok(pid)) =
                        std::fs::read_to_string(&pid).map(|p| p.trim().parse::<i32>())
                    {
                        if pid > 1 {
                            // SAFETY: a group our fake systemctl started.
                            unsafe { libc::kill(-pid, libc::SIGKILL) };
                        }
                    }
                }
                let _ = std::fs::remove_file(self.shared.dir.join("llm.up"));
                self.shared.world.lock().unwrap().llm_size = LLM_FULL;
            }
            80..=83 => {
                let card = self.rng.below(2) as usize;
                let mib = self.rng.below(20_000);
                self.shared.world.lock().unwrap().ext[card] = mib;
                self.ext_until = soon(self.rng.below(5_000));
            }
            84..=86 => {
                totals.probe_faults += 1;
                let fault = [ProbeFault::Garbage, ProbeFault::Missing, ProbeFault::Slow]
                    [self.rng.below(3) as usize];
                self.shared.world.lock().unwrap().probe = fault;
                self.probe_until = soon(self.rng.below(3_000));
            }
            87..=88 => {
                totals.disk_full += 1;
                set_fsize(self.daemon.id(), 0);
                self.disk_full_until = soon(self.rng.below(2_000));
            }
            89 => self.kill_daemon(totals),
            _ => {
                if let Some((code, _, took)) = api(&self.sock(), "GET", "/v1/status") {
                    assert_eq!(code, 200);
                    totals.status_ms.push(took.as_secs_f64() * 1000.0);
                }
            }
        }
    }

    fn unfinished(&self) -> Option<Vec<u64>> {
        let all = history(&self.sock())?;
        Some(
            all.iter()
                .filter(|(_, r)| {
                    ["queued", "running", "stopping"].contains(&r["state"].as_str().unwrap())
                })
                .map(|(&id, _)| id)
                .collect(),
        )
    }

    fn footprint(&self, totals: &mut Totals) {
        let (fds, threads, rss) = footprint(self.daemon.id());
        totals.max_fds = totals.max_fds.max(fds);
        totals.max_threads = totals.max_threads.max(threads);
        totals.max_rss_mib = totals.max_rss_mib.max(rss);
    }

    /// A small job on one card, in the middle of the queue's order.
    fn submit_plain(&mut self, flags: &[&str], vram: u64) -> Option<u64> {
        self.token += 1;
        let mut c = self.command();
        c.env("VS_TOK", format!("p{}", self.token))
            .env("VS_VRAM", vram.to_string())
            .env("VS_RAM", "100")
            .env("VS_CPU", "1")
            .env("VS_LIMIT", "0");
        let out = c
            .arg("submit")
            .args(flags)
            .args([
                "--vram",
                &format!("{vram}M"),
                "--ram",
                "100M",
                "--cpus",
                "1",
            ])
            .args(["--", "sh", "-c", JOB, "job", "0.1", "0", "polite"])
            .output()
            .unwrap();
        if !out.status.success() {
            self.shared.violate(format!("submit refused: {out:?}"));
            return None;
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        self.acked.insert(id, Sub::default());
        Some(id)
    }

    /// Waits while jobs keep ending; false once none has for `patience`.
    fn wait_progress(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) -> bool {
        let mut fewest = usize::MAX;
        let mut since = Instant::now();
        loop {
            self.tend_attached(true);
            self.expire(true);
            if done(self) {
                return true;
            }
            let left = self.unfinished().map_or(usize::MAX, |l| l.len());
            if left < fewest {
                fewest = left;
                since = Instant::now();
            }
            if since.elapsed() > Duration::from_secs(60) {
                let status = api(&self.sock(), "GET", "/v1/status").map(|s| s.1);
                self.shared.violate(format!(
                    "{what}: no job ended for 60s, {left} left, {} clients: {status:?}",
                    self.attached.len()
                ));
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// With no more faults, a job wanting both cards must get them before the
    /// small ones that arrive after it.
    fn starvation(&mut self, totals: &mut Totals) {
        self.expire(true);
        let Some(id) = self.submit_plain(&["--gpus", "2"], 23_000) else {
            return;
        };
        self.acked.entry(id).and_modify(|s| s.canary = true);
        let start = Instant::now();
        let mut later = Vec::new();
        self.wait_progress("canary", |ep| {
            if later.len() < 20 {
                later.extend(ep.submit_plain(&[], 2_000));
            }
            let why = api(&ep.sock(), "GET", &format!("/v1/jobs/{id}/why"));
            why.is_some_and(|w| w.1.contains("\"state\"") && !w.1.contains("\"queued\""))
        });
        totals.canary_s.push(start.elapsed().as_secs_f64());
        let started = |ledger: &str, id: u64| {
            let tag = format!("S {id} ");
            ledger.lines().find_map(|l| {
                l.strip_prefix(&tag)?
                    .split(' ')
                    .nth(1)?
                    .parse::<u128>()
                    .ok()
            })
        };
        std::thread::sleep(Duration::from_millis(500));
        let ledger = std::fs::read_to_string(self.shared.dir.join("ledger")).unwrap_or_default();
        let canary = started(&ledger, id);
        for other in later {
            if let Some(at) = started(&ledger, other) {
                if canary.is_none_or(|c| at < c) {
                    self.shared
                        .violate(format!("job {other} overtook the canary {id} before it"));
                }
            }
        }
    }

    /// Lift every fault, wait for the queue to empty and check what remains.
    fn settle(&mut self) {
        let ended = self.wait_progress("never ends", |ep| {
            ep.attached.is_empty() && ep.unfinished().is_some_and(|l| l.is_empty())
        });
        if ended {
            for r in std::mem::take(&mut self.requests) {
                let _ = r.join();
            }
        }
    }

    fn check_history(&mut self, totals: &mut Totals) {
        let Some(all) = history(&self.sock()) else {
            return self.shared.violate("no history".into());
        };
        let ledger = std::fs::read_to_string(self.shared.dir.join("ledger")).unwrap_or_default();
        // Per job: start times, and (end time, code).
        let mut starts: BTreeMap<u64, Vec<u128>> = BTreeMap::new();
        let mut ends: BTreeMap<u64, Vec<(u128, i32)>> = BTreeMap::new();
        for line in ledger.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            let (Ok(id), Some(at)) = (f[1].parse(), f.last().and_then(|t| t.parse().ok())) else {
                continue;
            };
            match f[0] {
                "S" => starts.entry(id).or_default().push(at),
                _ => ends
                    .entry(id)
                    .or_default()
                    .push((at, f[2].parse().unwrap_or(-1))),
            }
        }
        totals.jobs += self.acked.len() as u64;
        totals.runs += starts.values().map(|v| v.len() as u64).sum::<u64>();
        for (&id, sub) in &self.acked {
            let Some(r) = all.get(&id) else {
                self.shared.violate(format!("acknowledged job {id} lost"));
                continue;
            };
            let state = r["state"].as_str().unwrap();
            let detail = r["detail"].as_str().unwrap_or("");
            let kind = r["kind"].as_str().unwrap_or("");
            let ran = starts.get(&id).map_or(0, Vec::len);
            // The end of the last run, if that run recorded one.
            let last_start = starts.get(&id).and_then(|v| v.iter().max().copied());
            let code = ends
                .get(&id)
                .and_then(|v| v.iter().max().copied())
                .filter(|e| Some(e.0) > last_start)
                .map(|e| e.1);
            let info = format!("job {id} {kind} {state} '{detail}' ran {ran} code {code:?}");
            let requeue = sub.requeue;
            if ran > 1 && !requeue {
                self.shared.violate(format!("run twice: {info}"));
            }
            let bare = kind == "hold" && ran == 0;
            let ok = match state {
                "done" => code == Some(0) || bare,
                "failed" => {
                    let exit = detail.strip_prefix("exit ").and_then(|c| c.parse().ok());
                    if let Some(c) = exit {
                        c != 0 && code == Some(c)
                    } else if detail.starts_with("preempted") {
                        sub.preemptible || kind != "submit"
                    } else if detail.starts_with("never runs") {
                        ran == 0 && !sub.after.is_empty()
                    } else if detail.starts_with("client went away") {
                        kind != "submit"
                    } else {
                        // Its own writes, or the daemon's, hit the full disk: nobody
                        // can know.
                        let exit = self.shared.dir.join(format!("state/jobs/{id}.exit"));
                        let exit = std::fs::metadata(exit).map(|m| m.len());
                        detail == "killed" && (exit.is_ok_and(|len| len == 0) || sub.unrecorded)
                    }
                }
                "cancelled" => sub.cancelled,
                "timeout" => sub.time,
                _ => false,
            };
            if !ok {
                let log = self.shared.dir.join(format!("state/jobs/{id}.log"));
                let log = std::fs::read_to_string(log).unwrap_or_default();
                let kind: String = detail.chars().filter(|c| !c.is_ascii_digit()).collect();
                self.shared
                    .violate(format!("untrue {state}/{kind}: {info} log {log:?}"));
            }
            for &(need_ok, on) in &sub.after {
                let Some(first) = starts.get(&id).and_then(|v| v.iter().min()) else {
                    continue;
                };
                let dep = all
                    .get(&on)
                    .map_or("gone", |r| r["state"].as_str().unwrap());
                let after_end = ends.get(&on).is_none_or(|v| v.iter().all(|e| e.0 < *first));
                let after_start = starts.get(&on).is_none_or(|v| v.iter().all(|s| s < first));
                if !after_end || !after_start || (need_ok && dep != "done") {
                    self.shared
                        .violate(format!("dependency broken: {info} after {on} ({dep})"));
                }
            }
            if sub.canary && state != "done" && !sub.cancelled {
                self.shared.violate(format!("canary failed: {info}"));
            }
        }
        for id in starts.keys() {
            if !all.contains_key(id) {
                self.shared
                    .violate(format!("job {id} ran but is not in history"));
            }
        }
    }

    /// 1,000 queued jobs: answers stay fast and waiting costs next to nothing.
    fn big_queue(&mut self, totals: &mut Totals) {
        let idle = |pid| {
            let before = cpu_s(pid);
            std::thread::sleep(Duration::from_secs(4));
            (cpu_s(pid) - before) / 4.0 * 100.0
        };
        std::thread::sleep(Duration::from_secs(2));
        let (fds, threads, _) = footprint(self.daemon.id());
        let empty = idle(self.daemon.id());
        totals.idle_cpu_pct.push(empty);
        // Running work leaves no residue.
        if fds > 40 || threads > 100 {
            self.shared
                .violate(format!("leak: {fds} fds, {threads} threads when idle"));
        }
        for card in ["0", "1"] {
            let out = self.command().args(["drain", card]).output().unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        let out = self
            .command()
            .args(["submit", "--vram", "1G", "--ram", "100M", "--cpus", "1"])
            .args(["--array", "1000", "--", "true"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let first: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        let mut ms: Vec<f64> = (0..100)
            .filter_map(|_| api(&self.sock(), "GET", "/v1/status"))
            .map(|r| r.2.as_secs_f64() * 1000.0)
            .collect();
        ms.sort_by(f64::total_cmp);
        let p99 = ms[ms.len() * 99 / 100];
        totals.big_queue_ms.push(p99);
        if p99 > 1000.0 {
            self.shared
                .violate(format!("status p99 {p99:.0} ms with 1000 queued"));
        }
        let waiting = idle(self.daemon.id());
        totals.idle_cpu_pct.push(waiting);
        if empty > 10.0 || waiting > 50.0 {
            self.shared.violate(format!(
                "idle CPU: {empty:.1}% empty, {waiting:.1}% with 1000 queued"
            ));
        }
        self.footprint(totals);
        for id in first..first + 1000 {
            api(&self.sock(), "DELETE", &format!("/v1/jobs/{id}"));
        }
    }

    fn finish(mut self, totals: &mut Totals) -> Vec<String> {
        for code in self.gate_log.lock().unwrap().iter() {
            *totals.gate_codes.entry(*code).or_default() += 1;
        }
        self.shared.stop.store(true, SeqCst);
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        // Every fake server of this episode: a killed daemon can leave a
        // start running beside the next one, so the pid file may miss some.
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            let path = entry.path();
            if std::fs::read_link(path.join("cwd")).is_ok_and(|c| c == self.shared.dir)
                && std::fs::read(path.join("cmdline")).is_ok_and(|c| c == b"sleep\x003600\x00")
            {
                // SAFETY: a process our fake systemctl started.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        for a in &mut self.attached {
            // SAFETY: the group of a child we have not reaped.
            unsafe { libc::kill(-(a.child.id() as i32), libc::SIGKILL) };
            let _ = a.child.wait();
        }
        std::thread::sleep(Duration::from_millis(500));
        // Nothing of ours is left running.
        let since = ticks_of(std::process::id() as i32).unwrap().2;
        let left = tagged(&self.shared.tag, since);
        if !left.is_empty() {
            let what: Vec<_> = left
                .iter()
                .map(|(pid, _, env)| {
                    let cmd = std::fs::read_to_string(format!("/proc/{pid}/cmdline"));
                    (
                        *pid,
                        cmd.unwrap_or_default(),
                        env.get("VRAMD_JOB_ID").cloned(),
                    )
                })
                .collect();
            self.shared.violate(format!("leaked processes: {what:?}"));
            for (pid, ..) in left {
                // SAFETY: a process carrying our own tag.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let log = std::fs::read_to_string(self.shared.dir.join("daemon.log")).unwrap_or_default();
        if let Some(line) = log.lines().find(|l| l.contains("panicked")) {
            self.shared.violate(format!("daemon panic: {line}"));
        }
        let v = self.shared.violations.lock().unwrap().clone();
        v
    }
}

fn percentile(values: &mut [f64], p: usize) -> f64 {
    values.sort_by(f64::total_cmp);
    let i = (values.len() * p / 100).min(values.len().saturating_sub(1));
    values.get(i).copied().unwrap_or(0.0)
}

#[test]
#[ignore = "stress test; see the module comment"]
fn soak() {
    let first = env_num("VRAMD_SOAK_SEED", 1);
    let total = Duration::from_secs(env_num("VRAMD_SOAK_SECS", 60));
    let chaos = Duration::from_secs(env_num("VRAMD_SOAK_EPISODE", 45));
    let systemd = std::env::var_os("VRAMD_SOAK_SYSTEMD").is_some();
    let keep = std::env::var_os("VRAMD_SOAK_DIR").map(PathBuf::from);
    let start = Instant::now();
    let mut totals = Totals::default();
    let mut failed: Vec<(u64, Vec<String>)> = Vec::new();
    let mut seed = first;
    while seed == first || start.elapsed() < total {
        let base = keep.clone().unwrap_or_else(std::env::temp_dir);
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix(&format!("seed{seed}-"))
            .tempdir_in(base)
            .unwrap();
        let mut ep = Episode::new(seed, dir.path().to_path_buf(), systemd);
        let began = Instant::now();
        let slept = suspended_s();
        let mut checked = Instant::now();
        while began.elapsed() < chaos && ep.shared.violations.lock().unwrap().is_empty() {
            ep.step(&mut totals);
            ep.expire(false);
            ep.tend_attached(false);
            if let Some(status) = ep.daemon.try_wait().unwrap() {
                ep.shared.violate(format!("daemon died: {status}"));
                ep.daemon = spawn_daemon(&ep.shared);
                ep.wait_up();
            }
            if checked.elapsed() > Duration::from_secs(1) {
                ep.footprint(&mut totals);
                checked = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(ep.rng.below(120)));
        }
        if ep.shared.violations.lock().unwrap().is_empty() {
            ep.starvation(&mut totals);
            ep.settle();
        }
        ep.check_history(&mut totals);
        if ep.shared.violations.lock().unwrap().is_empty() {
            ep.big_queue(&mut totals);
        }
        let violations = ep.finish(&mut totals);
        totals.episodes += 1;
        // Wall and monotonic clocks part ways over a suspend: not counted.
        if !violations.is_empty() && suspended_s() > slept {
            let kept = dir.keep();
            eprintln!(
                "seed {seed} spanned a suspend, kept {}: {violations:#?}",
                kept.display()
            );
        } else if !violations.is_empty() {
            let kept = dir.keep();
            eprintln!(
                "seed {seed} FAILED, kept {}: {violations:#?}",
                kept.display()
            );
            failed.push((seed, violations));
        }
        let t = &mut totals;
        println!(
            "soak: {}s seed {seed}: {} episodes ({} failed), {} jobs, {} runs, {} attached, {} cancels, {} changes, \
             {} daemon kills, {} disk-full, {} probe faults, {} gate requests {:?}; status p50 {:.1} p99 {:.1} ms; \
             1000 queued p99 {:.1} ms; canary max {:.1}s; idle CPU max {:.1}%; max fds {} threads {} rss {} MiB",
            start.elapsed().as_secs(),
            t.episodes,
            failed.len(),
            t.jobs,
            t.runs,
            t.attached,
            t.cancels,
            t.changes,
            t.kills,
            t.disk_full,
            t.probe_faults,
            t.gate_requests,
            t.gate_codes,
            percentile(&mut t.status_ms, 50),
            percentile(&mut t.status_ms, 99),
            percentile(&mut t.big_queue_ms, 100),
            percentile(&mut t.canary_s, 100),
            percentile(&mut t.idle_cpu_pct, 100),
            t.max_fds,
            t.max_threads,
            t.max_rss_mib,
        );
        // Bounded over a long run.
        t.status_ms.truncate(100_000);
        seed += 1;
    }
    let seeds: Vec<u64> = failed.iter().map(|f| f.0).collect();
    assert!(failed.is_empty(), "failed seeds: {seeds:?}");
}
