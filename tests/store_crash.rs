//! `kill -9` a writer at random points: whatever it acknowledged must still be
//! there, exactly once, and nothing may have started twice.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use vramd::model::{Class, GpuSelect, Request};
use vramd::proto::{Ask, Kind};
use vramd::runner::Limits;
use vramd::store::{Change, NewJob, State, Store};

const CHILD_DB: &str = "VRAMD_CRASH_DB";
const ARRAY: u32 = 3;

fn new_job(name: &str, tasks: u32) -> NewJob {
    NewJob {
        uid: 1000,
        gid: 1000,
        user: "alice".into(),
        ask: Ask {
            kind: Kind::Submit,
            name: name.into(),
            class: Class::Batch,
            priority: 0,
            request: Request {
                gpus: GpuSelect::Any(1),
                vram_mib: 100,
                ram_mib: 100,
                cpus: 1,
                exclusive: false,
            },
            use_defaults: false,
            preemptible: false,
            requeue: false,
            time_s: None,
            grace_s: None,
            after: Vec::new(),
            array: None,
            cmd: vec!["true".into()],
            cwd: "/".into(),
            env: Vec::new(),
        },
        limits: Limits::default(),
        client: None,
        time_limit_s: None,
        array: (tasks > 1).then(|| ((0..tasks).collect(), 1)),
        after: Vec::new(),
        created: 1,
    }
}

/// A line the parent may rely on: written only after the commit returned.
fn ack(text: String) {
    use std::io::Write;
    let mut out = std::io::stdout();
    writeln!(out, "\nACK {text}").unwrap();
    out.flush().unwrap();
}

/// Not a test of its own: the writer that gets killed.
#[test]
fn crash_child() {
    let Ok(path) = std::env::var(CHILD_DB) else {
        return;
    };
    let mut store = Store::open(Path::new(&path)).unwrap();
    ack("open".into());
    for n in 0..u32::MAX {
        let name = format!("{}-{n}", std::process::id());
        let tasks = if n % 5 == 0 { ARRAY } else { 1 };
        let ids = store.insert(&new_job(&name, tasks)).unwrap();
        for id in &ids {
            ack(format!("ins {id} {name} {tasks}"));
        }
        // Start and finish what is queued, including what earlier writers left.
        for job in store.live().unwrap() {
            let next = match job.state {
                State::Queued => State::Running,
                _ => State::Done,
            };
            let change = Change {
                state: next,
                at: 2,
                ..Change::default()
            };
            store.transition(job.id, &change).unwrap();
            let word = if next == State::Running {
                "run"
            } else {
                "done"
            };
            ack(format!("{word} {}", job.id));
        }
    }
}

fn spawn(db: &Path, out: &Path) -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--nocapture"])
        .env(CHILD_DB, db)
        .stdout(File::create(out).unwrap())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap()
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Run the writer, kill it after `delay` and return its complete lines.
fn kill_after(db: &Path, out: &Path, delay: Duration) -> Vec<String> {
    let mut child = spawn(db, out);
    std::thread::sleep(delay);
    assert!(
        child.try_wait().unwrap().is_none(),
        "the writer died by itself"
    );
    child.kill().unwrap();
    child.wait().unwrap();
    let text = std::fs::read_to_string(out).unwrap();
    let whole = &text[..text.rfind('\n').map_or(0, |i| i + 1)];
    let acks = whole.lines().filter_map(|l| l.strip_prefix("ACK "));
    acks.map(str::to_owned).collect()
}

fn seed() -> Random {
    let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64;
    println!("seed {nanos}");
    Random(nanos | 1)
}

#[test]
fn kill_9_loses_nothing_and_starts_nothing_twice() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (db, out) = (dir.path().join("vramd.db"), dir.path().join("out"));
    let mut random = seed();
    let mut inserted: BTreeMap<u64, String> = BTreeMap::new();
    let (mut ran, mut done) = (BTreeSet::new(), BTreeSet::new());
    let mut wrote = 0;
    for round in 0..200 {
        let delay = Duration::from_micros(random.below(40_000));
        let lines = kill_after(&db, &out, delay);
        let mut highest = inserted.keys().last().copied().unwrap_or(0);
        for line in &lines {
            let words: Vec<&str> = line.split(' ').collect();
            match words[0] {
                "ins" => {
                    let id: u64 = words[1].parse().unwrap();
                    assert!(id > highest, "round {round}: id {id} came again");
                    highest = id;
                    inserted.insert(id, words[2].into());
                    wrote += 1;
                }
                "run" => assert!(ran.insert(words[1].parse::<u64>().unwrap()), "{line} twice"),
                "done" => assert!(done.insert(words[1].parse::<u64>().unwrap())),
                _ => {}
            }
        }

        let store = Store::open(&db).unwrap_or_else(|e| panic!("round {round}: {e:#}"));
        for (id, name) in &inserted {
            let job = store.job(*id).unwrap();
            let job = job.unwrap_or_else(|| panic!("round {round}: job {id} was lost"));
            assert_eq!(&job.ask.name, name, "round {round}");
            if done.contains(id) {
                assert_eq!(job.state, State::Done, "round {round}: job {id}");
            } else if ran.contains(id) {
                assert_ne!(job.state, State::Queued, "round {round}: job {id}");
            }
        }
    }

    // Arrays are whole or absent, and each job ran at most once.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let count = |sql: &str| -> u64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    let torn = "SELECT count(*) FROM (SELECT 1 FROM job WHERE array_id IS NOT NULL \
                GROUP BY array_id HAVING count(*) != 3)";
    assert_eq!(count(torn), 0);
    let twice = "SELECT count(*) FROM (SELECT 1 FROM run GROUP BY job_id HAVING count(*) > 1)";
    assert_eq!(count(twice), 0);
    let repeated = "SELECT count(*) FROM (SELECT 1 FROM job GROUP BY name, array_index \
                    HAVING count(*) > 1)";
    assert_eq!(count(repeated), 0);
    println!("200 kills, {wrote} acknowledged inserts");
    // Far fewer than usual, so that a loaded machine passes.
    assert!(wrote > 50, "the writer hardly got to write: {wrote}");
}

#[test]
fn kill_9_while_creating_leaves_a_usable_database() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut random = seed();
    for round in 0..60 {
        let db = dir.path().join(format!("{round}.db"));
        let delay = Duration::from_micros(random.below(8_000));
        kill_after(&db, &dir.path().join("out"), delay);
        let mut store = Store::open(&db).unwrap_or_else(|e| panic!("round {round}: {e:#}"));
        store.insert(&new_job("after", 1)).unwrap();
    }
}

/// `cargo test --release --test store_crash -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, not a check"]
fn insert_latency() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut store = Store::open(&dir.path().join("vramd.db")).unwrap();
    let job = new_job("timed", 1);
    let mut took: Vec<Duration> = (0..2000)
        .map(|_| {
            let from = Instant::now();
            store.insert(&job).unwrap();
            from.elapsed()
        })
        .collect();
    took.sort();
    println!(
        "insert: median {:?}, p99 {:?}, max {:?}",
        took[1000], took[1980], took[1999]
    );
}
