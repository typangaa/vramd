//! Persistent queue, history and drains in SQLite (design 4.5).
//!
//! Every change is one transaction. With WAL and `synchronous=FULL` it is on
//! disk when the call returns, so methods marked "fsyncs" may take
//! milliseconds (more on a busy disk); the others only read. No method panics
//! on an I/O error: it returns it, nothing is half written, and the store stays
//! usable. All times are Unix seconds, passed in by the caller.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, Transaction};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::model::Request;
use crate::policy::{After, Outcome};
use crate::proto::Ask;
use crate::runner::Limits;

/// The only schema this build reads. Unreleased builds used 1 to 5.
const VERSION: usize = 6;
const SCHEMA: &str = "
CREATE TABLE spec(id INTEGER PRIMARY KEY, cmd TEXT NOT NULL, cwd TEXT NOT NULL, env TEXT NOT NULL);
CREATE TABLE job(
  id INTEGER PRIMARY KEY AUTOINCREMENT, uid INTEGER NOT NULL, gid INTEGER NOT NULL,
  user TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, class TEXT NOT NULL,
  nice INTEGER NOT NULL, state TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '',
  cancelled INTEGER NOT NULL DEFAULT 0, request TEXT NOT NULL,
  spec_id INTEGER NOT NULL REFERENCES spec(id),
  array_id INTEGER, array_index INTEGER, array_limit INTEGER, time_limit_s INTEGER,
  created INTEGER NOT NULL, eligible INTEGER, started INTEGER, stopping INTEGER, ended INTEGER,
  exit INTEGER, signal INTEGER, gpu_uuids TEXT NOT NULL DEFAULT '[]',
  cost_rate REAL NOT NULL DEFAULT 0,
  -- The attached client, and the order in which jobs ended.
  client TEXT, end_seq INTEGER,
  -- CLOCK_MONOTONIC (no suspend, no clock steps) of the start in this boot;
  -- `stopping` is monotonic too.
  started_mono INTEGER);
CREATE INDEX job_end_seq ON job(end_seq);
-- Rewritten to see whether writes work.
CREATE TABLE probe(n INTEGER NOT NULL);
INSERT INTO probe VALUES (0);
CREATE INDEX job_state ON job(state);
CREATE INDEX job_uid ON job(uid, id);
CREATE INDEX job_ended ON job(ended);
CREATE INDEX job_spec ON job(spec_id);
CREATE INDEX job_array ON job(array_id);
-- One row per start, so a requeued job keeps what it already used.
CREATE TABLE run(
  job_id INTEGER NOT NULL REFERENCES job(id) ON DELETE CASCADE,
  started INTEGER NOT NULL, ended INTEGER,
  cards INTEGER NOT NULL, cpus INTEGER NOT NULL, cost_rate REAL NOT NULL,
  -- How long it really ran.
  secs INTEGER);
CREATE INDEX run_job ON run(job_id);
CREATE INDEX run_ended ON run(ended);
-- Dependencies once per submission, naming a job or a whole array: rows per
-- pair of tasks would grow with the square of the array size.
CREATE TABLE need(spec_id INTEGER NOT NULL REFERENCES spec(id) ON DELETE CASCADE,
  on_id INTEGER NOT NULL, kind TEXT NOT NULL);
CREATE INDEX need_spec ON need(spec_id);
CREATE TABLE gate_key(id INTEGER PRIMARY KEY AUTOINCREMENT, hash TEXT NOT NULL UNIQUE, uid INTEGER NOT NULL);
CREATE TABLE drain(gpu_uuid TEXT PRIMARY KEY, reason TEXT NOT NULL, by_uid INTEGER NOT NULL,
  since INTEGER NOT NULL);
";

/// Added since the first database of this version, and unknown to the builds
/// before: they leave these tables alone, so either build can open the file.
const ADDED: &str = "
CREATE TABLE IF NOT EXISTS sample(
  at INTEGER NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL,
  -- -1 if it is not a job.
  uid INTEGER NOT NULL,
  -- 'ram' (MiB), 'cpu' (thousandths of a core) or the index of a card (MiB).
  what TEXT NOT NULL, n INTEGER NOT NULL,
  PRIMARY KEY(at, kind, name, uid, what)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS peak(
  job_id INTEGER PRIMARY KEY REFERENCES job(id) ON DELETE CASCADE,
  vram_mib INTEGER NOT NULL, ram_mib INTEGER NOT NULL, cpu_ms INTEGER NOT NULL);
";

const DAY: u64 = 86_400;
/// How long the samples of the timeline are kept.
pub const SAMPLES_S: u64 = 7 * DAY;
/// Rows removed by one `prune` call.
pub(crate) const PRUNE_BATCH: u32 = 20;
/// Jobs that unfinished ones depend on, and the condition that spares them.
const WANTED: &str = "WITH wanted AS (SELECT on_id FROM need WHERE spec_id IN \
    (SELECT spec_id FROM job WHERE ended IS NULL))";
const UNWANTED: &str = "id NOT IN wanted AND ifnull(array_id, 0) NOT IN wanted";

/// An expired job: id, spec, uid, and whether it was submitted and so has a log.
pub type Old = (u64, i64, u32, bool);
const SELECT: &str = "SELECT job.*, spec.cmd, spec.cwd, spec.env FROM job \
                      JOIN spec ON spec.id = job.spec_id";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Queued,
    Running,
    Stopping,
    Done,
    Failed,
    Cancelled,
    Timeout,
}

impl State {
    pub fn ended(self) -> bool {
        !matches!(self, State::Queued | State::Running | State::Stopping)
    }

    /// Whether it has its resources.
    pub fn holds(self) -> bool {
        matches!(self, State::Running | State::Stopping)
    }

    fn may_become(self, to: State) -> bool {
        match self {
            State::Queued => matches!(to, State::Running | State::Failed | State::Cancelled),
            State::Running => to != State::Running,
            State::Stopping => !matches!(to, State::Running | State::Stopping),
            _ => false,
        }
    }
}

/// A process, told apart from a later one with the same pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub pid: i32,
    pub start: u64,
}

impl Peer {
    pub fn of(pid: i32) -> Option<Self> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name, in brackets, may hold anything.
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        if matches!(fields.next()?, "Z" | "X") {
            return None;
        }
        let start = fields.nth(18)?.parse().ok()?;
        Some(Peer { pid, start })
    }

    pub fn alive(self) -> bool {
        Peer::of(self.pid) == Some(self)
    }
}

/// A submission. An array becomes one job per index, all sharing one spec.
#[derive(Debug, Clone)]
pub struct NewJob {
    pub uid: u32,
    pub gid: u32,
    pub user: String,
    pub ask: Ask,
    pub limits: Limits,
    /// The process of an attached client.
    pub client: Option<Peer>,
    pub time_limit_s: Option<u64>,
    /// Task indices and how many may run at once.
    pub array: Option<(Vec<u32>, u32)>,
    pub after: Vec<(After, u64)>,
    pub created: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArrayTask {
    /// The id of the first task.
    pub id: u64,
    pub index: u32,
    pub limit: u32,
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: u64,
    pub uid: u32,
    pub gid: u32,
    pub user: String,
    /// `env` is emptied once no job sharing it is unfinished.
    pub ask: Ask,
    pub limits: Limits,
    /// Card indices, while it has or had them.
    pub gpus: Vec<u32>,
    pub client: Option<Peer>,
    pub state: State,
    pub detail: String,
    /// Cancellation was asked for, so do not requeue.
    pub cancelled: bool,
    /// Who keeps this queued job from starting.
    pub parked: Option<u32>,
    pub time_limit_s: Option<u64>,
    pub array: Option<ArrayTask>,
    pub created: u64,
    pub eligible: Option<u64>,
    pub started: Option<u64>,
    pub started_mono: Option<u64>,
    /// When it was told to stop, monotonic: grace periods survive a restart.
    pub stopping: Option<u64>,
    pub ended: Option<u64>,
    pub exit: Option<i32>,
    pub gpu_uuids: Vec<String>,
    pub cost_rate: f64,
    /// When a queued job is expected to start (Unix seconds). In memory only:
    /// the last scheduling pass says.
    pub estimated_start: Option<u64>,
}

impl Job {
    /// The estimate means nothing once the job no longer waits.
    pub fn estimated_start_at(&self) -> Option<u64> {
        self.estimated_start.filter(|_| self.state == State::Queued)
    }
}

/// What can change of a job while it is queued.
#[derive(Debug, Clone)]
pub struct Terms {
    pub request: Request,
    pub priority: i32,
    pub time_limit_s: Option<u64>,
    pub parked: Option<u32>,
}

/// A state transition. `gpus`, `gpu_uuids`, `limits`, `cost_rate` and
/// `time_limit_s` count only when starting.
#[derive(Debug, Clone, Default)]
pub struct Change {
    pub state: State,
    pub detail: String,
    pub at: u64,
    /// The same moment on CLOCK_MONOTONIC.
    pub mono: u64,
    pub gpus: Vec<u32>,
    pub limits: Limits,
    pub gpu_uuids: Vec<String>,
    pub cost_rate: f64,
    pub time_limit_s: Option<u64>,
    pub exit: Option<i32>,
    /// Sticky: once set it stays.
    pub cancelled: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub uid: Option<u32>,
    pub state: Option<State>,
    /// Only ids below this one.
    pub before: Option<u64>,
    pub limit: u32,
}

/// What one user reserved on one UTC day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DayUsage {
    /// `YYYY-MM-DD`.
    pub date: String,
    pub uid: u32,
    pub user: String,
    pub gpu_s: u64,
    pub cpu_s: u64,
}

/// The most a job has held at once, over all its cards, and its CPU time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Peak {
    #[serde(rename = "peak_vram_mib")]
    pub vram_mib: u64,
    #[serde(rename = "peak_ram_mib")]
    pub ram_mib: u64,
    pub cpu_ms: u64,
}

/// Something measured of a program: kind, name, uid, what and how much. See
/// the `sample` table.
pub type Sample = (String, String, i64, String, u64);

/// A run: uid, start, end, cards and charge rate.
type RunRow = (u32, u64, Option<u64>, u32, f64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drain {
    pub gpu_uuid: String,
    pub reason: String,
    /// Told to admins only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_uid: Option<u32>,
    pub since: u64,
}

/// What the `request` column holds.
#[derive(Serialize, Deserialize)]
struct Wanted {
    request: Request,
    preemptible: bool,
    requeue: bool,
    limits: Limits,
    #[serde(default)]
    gpus: Vec<u32>,
    /// Not a column, so that databases without it stay readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grace_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parked: Option<u32>,
}

pub struct Store {
    conn: Connection,
    /// Held for as long as we live: one `Store` per database.
    _lock: File,
}

/// Take the lock file at `path`, held until the result is dropped. A child that
/// a killed owner was just starting can hold it for a moment longer, so wait.
pub(crate) fn lock(path: &Path) -> Result<File> {
    let file = (OpenOptions::new().create(true).truncate(false).write(true))
        .mode(0o600)
        .open(path)
        .with_context(|| path.display().to_string())?;
    for _ in 0..20 {
        // SAFETY: flock on a descriptor we own; no memory is involved.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    bail!("{} is in use by another vramd", path.display())
}

impl Store {
    /// Open or create the database and check it. A damaged, other-version
    /// or foreign file is an error; it is never replaced. Fsyncs; also reads
    /// the whole database, so call it once at start.
    pub fn open(path: &Path) -> Result<Self> {
        let lock = lock(&suffixed(path, ".lock"))?;
        if !path.try_exists()? {
            create(path)?;
        }
        let conn = check(path).with_context(|| {
            format!(
                "cannot use {0}; it is left as it is. If it is damaged, move {0}, {0}-wal and \
                 {0}-shm away and restore a backup",
                path.display()
            )
        })?;
        Ok(Store { conn, _lock: lock })
    }

    /// [`Store::add`], for those who need only the ids.
    pub fn insert(&mut self, new: &NewJob) -> Result<Vec<u64>> {
        Ok(self.add(new)?.iter().map(|j| j.id).collect())
    }

    /// Record a submission; acknowledge it only if this returns `Ok`. All
    /// tasks of an array are stored or none, and read back before the commit:
    /// nothing can fail once they are in. Fsyncs once.
    pub fn add(&mut self, new: &NewJob) -> Result<Vec<Job>> {
        let ask = &new.ask;
        let tasks: Vec<Option<u32>> = match &new.array {
            None => vec![None],
            Some((ids, _)) if ids.is_empty() => bail!("empty array"),
            Some((ids, _)) => ids.iter().copied().map(Some).collect(),
        };
        let wanted = json(&Wanted {
            request: ask.request.clone(),
            preemptible: ask.preemptible,
            requeue: ask.requeue,
            limits: new.limits.clone(),
            gpus: Vec::new(),
            grace_s: ask.grace_s,
            parked: None,
        })?;
        let client = new.client.as_ref().map(json).transpose()?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO spec(cmd, cwd, env) VALUES (?1, ?2, ?3)",
            params![json(&ask.cmd)?, ask.cwd, json(&ask.env)?],
        )?;
        let spec = tx.last_insert_rowid();
        let mut ids: Vec<u64> = Vec::with_capacity(tasks.len());
        for index in tasks {
            tx.prepare_cached(
                "INSERT INTO job(uid, gid, user, name, kind, class, nice, state, request, spec_id, \
                 array_id, array_index, array_limit, time_limit_s, created, eligible, client) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'queued',?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            )?
            .execute(params![
                new.uid,
                new.gid,
                new.user,
                ask.name,
                word(&ask.kind)?,
                word(&ask.class)?,
                ask.priority,
                wanted,
                spec,
                index.and(ids.first().copied()),
                index,
                new.array.as_ref().map(|a| a.1),
                new.time_limit_s,
                new.created,
                new.after.is_empty().then_some(new.created),
                client,
            ])?;
            let id = tx.last_insert_rowid() as u64;
            if index.is_some() && ids.is_empty() {
                tx.execute("UPDATE job SET array_id = id WHERE id = ?1", [id])?;
            }
            ids.push(id);
        }
        for (kind, on) in &new.after {
            // Only older jobs can be named, so there are no cycles.
            let n = tx.execute(
                "INSERT INTO need SELECT ?1, ?2, ?3 WHERE EXISTS \
                 (SELECT 1 FROM job WHERE (id = ?2 OR array_id = ?2) AND spec_id != ?1)",
                params![spec, on, word(kind)?],
            )?;
            if n == 0 {
                bail!("dependency on unknown job {on}");
            }
        }
        let sql = format!("{SELECT} WHERE spec_id = ?1 ORDER BY job.id");
        let jobs = tx
            .prepare(&sql)?
            .query_and_then([spec], read_job)?
            .collect::<Result<_>>()?;
        tx.commit()?;
        Ok(jobs)
    }

    /// Move a job to another state, or fail without changing anything if that
    /// move is not allowed (so nothing starts twice). Fsyncs.
    pub fn transition(&mut self, id: u64, c: &Change) -> Result<()> {
        self.apply(&[(id, Some(c.clone()))])
    }

    /// Several transitions, and for `None` a note that a job being stopped was
    /// also cancelled: all of them or none. Fsyncs once.
    pub fn apply(&mut self, changes: &[(u64, Option<Change>)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (id, change) in changes {
            match change {
                Some(c) => transition(&tx, *id, c)?,
                None => {
                    tx.execute("UPDATE job SET cancelled = 1 WHERE id = ?1", [id])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Change queued jobs: all of them or none. Fsyncs once.
    pub fn edit(&mut self, jobs: &[(u64, Terms)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (id, new) in jobs {
            let sql = "SELECT request FROM job WHERE id = ?1 AND state = 'queued'";
            let wanted: Option<String> = tx.query_row(sql, [id], |r| r.get(0)).optional()?;
            let wanted = wanted.with_context(|| format!("job {id} is not queued"))?;
            let mut wanted: Wanted = serde_json::from_str(&wanted)?;
            (wanted.request, wanted.parked) = (new.request.clone(), new.parked);
            tx.execute(
                "UPDATE job SET request = ?2, nice = ?3, time_limit_s = ?4 WHERE id = ?1",
                params![id, json(&wanted)?, new.priority, new.time_limit_s],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Note how long the open runs have run, for usage and in case the machine
    /// goes down. Fsyncs if there are any.
    pub fn checkpoint(&mut self, mono: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE run SET secs = ifnull(max(0, ?1 - (SELECT started_mono FROM job \
             WHERE id = job_id)), secs) WHERE ended IS NULL",
            [mono],
        )?;
        Ok(())
    }

    /// Monotonic times of an earlier boot mean nothing now: open runs keep what
    /// was last noted. Fsyncs.
    pub fn new_boot(&mut self) -> Result<()> {
        self.conn.execute_batch(
            "BEGIN; UPDATE run SET secs = ifnull(secs, 0) WHERE ended IS NULL;
             UPDATE job SET started_mono = NULL; COMMIT;",
        )?;
        Ok(())
    }

    /// Write something, to learn whether writes work. Fsyncs.
    pub fn probe(&mut self) -> Result<()> {
        self.conn.execute("UPDATE probe SET n = n + 1", [])?;
        Ok(())
    }

    /// Note when the dependencies of a job, and so of every task submitted with
    /// it, were met. Fsyncs, unless that is already noted.
    pub fn set_eligible(&mut self, id: u64, at: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE job SET eligible = ?2 WHERE eligible IS NULL AND state = 'queued' \
                 AND spec_id = (SELECT spec_id FROM job WHERE id = ?1)",
            [id, at],
        )?;
        Ok(())
    }

    /// Never hand out ids up to `last` (ids used before this database). Fsyncs.
    pub fn floor_id(&mut self, last: u64) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO sqlite_sequence SELECT 'job', 0 \
             WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'job')",
            [],
        )?;
        tx.execute(
            "UPDATE sqlite_sequence SET seq = max(seq, ?1) WHERE name = 'job'",
            [last],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn job(&self, id: u64) -> Result<Option<Job>> {
        let sql = format!("{SELECT} WHERE job.id = ?1");
        Ok(self.jobs(&sql, [id])?.pop())
    }

    /// The tasks of array `id`, in order.
    pub fn array(&self, id: u64) -> Result<Vec<Job>> {
        let sql = format!("{SELECT} WHERE array_id = ?1 ORDER BY job.id");
        self.jobs(&sql, [id])
    }

    pub fn add_key(&self, hash: &str, uid: u32) -> Result<i64> {
        let sql = "INSERT INTO gate_key(hash, uid) VALUES (?1, ?2) RETURNING id";
        Ok(self.conn.query_row(sql, params![hash, uid], |r| r.get(0))?)
    }

    /// `(id, uid, hash)` of a user's keys, or of all when `uid` is `None`.
    pub fn keys(&self, uid: Option<u32>) -> Result<Vec<(i64, u32, String)>> {
        let sql = "SELECT id, uid, hash FROM gate_key WHERE ?1 IS NULL OR uid = ?1 ORDER BY id";
        let mut q = self.conn.prepare(sql)?;
        let rows = q.query_map([uid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn hashes(&self) -> Result<std::collections::HashMap<String, u32>> {
        Ok(self
            .keys(None)?
            .into_iter()
            .map(|(_, u, h)| (h, u))
            .collect())
    }

    pub fn revoke_key(&self, id: i64, uid: Option<u32>) -> Result<bool> {
        let sql = "DELETE FROM gate_key WHERE id = ?1 AND (?2 IS NULL OR uid = ?2)";
        Ok(self.conn.execute(sql, params![id, uid])? > 0)
    }

    /// Every unfinished job, oldest first: what to restore at start.
    pub fn live(&self) -> Result<Vec<Job>> {
        let sql =
            format!("{SELECT} WHERE state IN ('queued','running','stopping') ORDER BY job.id");
        self.jobs(&sql, [])
    }

    /// A page of jobs, newest first.
    pub fn history(&self, f: &Filter) -> Result<Vec<Job>> {
        let sql = format!(
            "{SELECT} WHERE (?1 IS NULL OR uid = ?1) AND (?2 IS NULL OR state = ?2) \
             AND job.id < ?3 ORDER BY job.id DESC LIMIT ?4"
        );
        let state = f.state.as_ref().map(word).transpose()?;
        let before = f.before.map_or(i64::MAX, |b| b.min(i64::MAX as u64) as i64);
        self.jobs(&sql, params![f.uid, state, before, f.limit])
    }

    /// The jobs that ended last, latest first.
    pub fn recent(&self, limit: u32) -> Result<Vec<Job>> {
        let sql = format!("{SELECT} WHERE end_seq IS NOT NULL ORDER BY end_seq DESC LIMIT ?1");
        self.jobs(&sql, [limit])
    }

    fn jobs(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Job>> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_and_then(args, read_job)?;
        rows.collect()
    }

    /// The jobs `id` waits for.
    pub fn deps(&self, id: u64) -> Result<Vec<(After, u64)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT on_id, kind FROM need WHERE spec_id = \
                 (SELECT spec_id FROM job WHERE id = ?1) ORDER BY on_id",
        )?;
        let rows = stmt.query_map([id], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|r| {
            let (on, kind) = r?;
            Ok((parse(&kind)?, on))
        })
        .collect()
    }

    /// How the job, or array, that a dependency names stands.
    pub fn outcome(&self, on: u64) -> Result<Option<Outcome>> {
        let sql = "SELECT count(*), total(ended IS NULL) > 0, \
                   total(ended IS NOT NULL AND state != 'done') > 0 \
                   FROM job WHERE id = ?1 OR array_id = ?1";
        let row = |r: &Row| Ok((r.get::<_, u64>(0)?, r.get(1)?, r.get(2)?));
        let (jobs, open, failed) = self.conn.prepare_cached(sql)?.query_row([on], row)?;
        Ok((jobs > 0).then_some(match (open, failed) {
            (false, false) => Outcome::Ok,
            (false, true) => Outcome::Failed,
            (true, false) => Outcome::Unfinished,
            (true, true) => Outcome::Failing,
        }))
    }

    /// Reserved GPU and CPU seconds per user and UTC day, from the day holding
    /// `since` to the one holding `now`. Runs still open count up to `now`.
    pub fn usage(&self, since: u64, now: u64, uid: Option<u32>) -> Result<Vec<DayUsage>> {
        let mut stmt = self.conn.prepare_cached(
            // One row per day of each run: the cost does not depend on `since`.
            "WITH RECURSIVE part(d, uid, user, cards, cpus, s, e) AS (
               SELECT max(run.started, ?1) / ?4 * ?4, job.uid, user, cards, cpus,
                 max(run.started, ?1),
                 min(ifnull(run.started + run.secs, ifnull(run.ended, ?2)), ?2)
               FROM run JOIN job ON job.id = run.job_id
               WHERE (run.ended IS NULL OR run.ended > ?1) AND run.started <= ?2
                 AND (?3 IS NULL OR job.uid = ?3)
               UNION ALL
               SELECT d + ?4, uid, user, cards, cpus, s, e FROM part WHERE d + ?4 < e)
             SELECT date(d, 'unixepoch'), uid, max(user),
               sum(cards * max(0, min(e, d + ?4) - max(s, d))),
               sum(cpus * max(0, min(e, d + ?4) - max(s, d)))
             FROM part GROUP BY d, uid ORDER BY d, uid",
        )?;
        let first = since.min(now) / DAY * DAY;
        let rows = stmt.query_map(params![first, now, uid, DAY], |r| {
            Ok(DayUsage {
                date: r.get(0)?,
                uid: r.get(1)?,
                user: r.get(2)?,
                gpu_s: r.get(3)?,
                cpu_s: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record what every program held at `at`, and forget what is too old. Fsyncs.
    pub fn sample(&mut self, at: u64, rows: &[Sample]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (kind, name, uid, what, n) in rows {
            tx.prepare_cached(
                "INSERT INTO sample VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT DO UPDATE SET n = n + excluded.n",
            )?
            .execute(params![at, kind, name, uid, what, n])?;
        }
        tx.execute(
            "DELETE FROM sample WHERE at < ?1",
            [at.saturating_sub(SAMPLES_S)],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Fsyncs.
    pub fn set_peaks(&mut self, peaks: &BTreeMap<u64, Peak>) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (id, p) in peaks {
            tx.prepare_cached(
                "INSERT INTO peak SELECT ?1, ?2, ?3, ?4 WHERE EXISTS \
                 (SELECT 1 FROM job WHERE id = ?1) ON CONFLICT DO UPDATE SET \
                 vram_mib = max(vram_mib, ?2), ram_mib = max(ram_mib, ?3), cpu_ms = max(cpu_ms, ?4)",
            )?
            .execute(params![id, p.vram_mib, p.ram_mib, p.cpu_ms])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn peak(&self, id: u64) -> Result<Option<Peak>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT vram_mib, ram_mib, cpu_ms FROM peak WHERE job_id = ?1")?;
        let peak = stmt.query_row([id], |r| {
            Ok(Peak {
                vram_mib: r.get(0)?,
                ram_mib: r.get(1)?,
                cpu_ms: r.get(2)?,
            })
        });
        Ok(peak.optional()?)
    }

    /// The samples since `since`, averaged over each `step` seconds: the number
    /// of the step, then as recorded. On a connection of its own, as a week of
    /// them takes longer to read than the scheduler should wait.
    pub fn samples(path: &Path, since: u64, step: u64) -> Result<Vec<(u64, Sample)>> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let mut stmt = conn.prepare(
            "WITH step AS (SELECT (at - ?1) / ?2 AS b, count(DISTINCT at) AS c FROM sample \
               WHERE at >= ?1 GROUP BY 1) \
             SELECT b, kind, name, uid, what, sum(n) / c FROM sample \
             JOIN step ON b = (at - ?1) / ?2 WHERE at >= ?1 GROUP BY 1, 2, 3, 4, 5",
        )?;
        let rows = stmt.query_map([since, step], |r| {
            let sample = (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?);
            Ok((r.get(0)?, sample))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn runs(&self, since: u64) -> Result<Vec<RunRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT job.uid, run.started, ifnull(run.started + run.secs, run.ended), \
             run.cards, run.cost_rate FROM run \
             JOIN job ON job.id = run.job_id WHERE run.ended IS NULL OR run.ended > ?1",
        )?;
        let rows = stmt.query_map([since], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Stop giving a card new work, or update why. Fsyncs.
    pub fn drain(&mut self, d: &Drain) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO drain VALUES (?1, ?2, ?3, ?4)",
            params![d.gpu_uuid, d.reason, d.by_uid, d.since],
        )?;
        Ok(())
    }

    /// Undo `drain`; false if the card was not drained. Fsyncs.
    pub fn resume(&mut self, gpu_uuid: &str) -> Result<bool> {
        let sql = "DELETE FROM drain WHERE gpu_uuid = ?1";
        Ok(self.conn.execute(sql, [gpu_uuid])? > 0)
    }

    pub fn drains(&self) -> Result<Vec<Drain>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT * FROM drain ORDER BY gpu_uuid")?;
        let rows = stmt.query_map([], |r| {
            Ok(Drain {
                gpu_uuid: r.get(0)?,
                reason: r.get(1)?,
                by_uid: r.get(2)?,
                since: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Jobs that ended before `ended_before` and no unfinished one depends on,
    /// a batch of the oldest. An array stays until its last task has expired:
    /// how it went is asked of all of them.
    pub fn expired(&self, ended_before: u64) -> Result<Vec<Old>> {
        let sql = format!(
            "{WANTED} SELECT id, spec_id, uid, kind = 'submit' FROM job \
             WHERE ended < ?1 AND {UNWANTED} AND ifnull(array_id, 0) NOT IN \
             (SELECT array_id FROM job WHERE array_id IS NOT NULL \
              AND (ended IS NULL OR ended >= ?1)) ORDER BY ended LIMIT ?2"
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![ended_before, PRUNE_BATCH], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether this job (or all of its array) may be on such a list by now.
    pub fn has_expired(&self, id: u64, ended_before: u64) -> Result<bool> {
        let sql = "SELECT NOT EXISTS (SELECT 1 FROM job WHERE (id = ?1 OR array_id = ?1) \
                   AND (ended IS NULL OR ended >= ?2))";
        let mut stmt = self.conn.prepare_cached(sql)?;
        Ok(stmt.query_row(params![id, ended_before], |r| r.get(0))?)
    }

    /// Delete these expired jobs, their usage and their files in `logs`,
    /// sparing any that a new job has come to depend on. Fsyncs, and unlinks
    /// files.
    pub fn prune(&mut self, old: &[Old], logs: &Path) -> Result<()> {
        // Files go first: after a crash the row is still there to retry from.
        for (id, ..) in old {
            for ext in ["log", "exit", "pid", "new"] {
                let file = logs.join(format!("{id}.{ext}"));
                match std::fs::remove_file(&file) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(e).with_context(|| format!("remove {}", file.display()))
                    }
                    _ => {}
                }
            }
        }
        let delete = format!("{WANTED} DELETE FROM job WHERE id = ?1 AND {UNWANTED}");
        let tx = self.conn.transaction()?;
        for (id, spec, ..) in old {
            tx.execute(&delete, [id])?;
            tx.execute(
                "DELETE FROM spec WHERE id = ?1 AND NOT EXISTS \
                 (SELECT 1 FROM job WHERE spec_id = ?1)",
                [spec],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Write a consistent copy to `dest`, which must not exist. Fsyncs, and
    /// takes as long as copying the whole database.
    pub fn backup(&self, dest: &Path) -> Result<()> {
        if dest.try_exists()? {
            bail!("{} already exists", dest.display());
        }
        let tmp = suffixed(dest, ".part");
        // It holds job environments, so nobody else may read it.
        let file = private_new(&tmp)?;
        let copied = (|| -> Result<()> {
            let name = tmp.to_str().context("backup path is not UTF-8")?;
            self.conn.execute("VACUUM INTO ?1", [name])?;
            publish(&file, &tmp, dest)
        })();
        if copied.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        copied
    }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// An empty 0600 file, replacing what an interrupted run left behind.
fn private_new(path: &Path) -> Result<File> {
    for stale in [path.to_owned(), suffixed(path, "-journal")] {
        let _ = std::fs::remove_file(stale);
    }
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("create {}", path.display()))
}

/// Make a finished file durable under its final name.
fn publish(file: &File, tmp: &Path, dest: &Path) -> Result<()> {
    file.sync_all()?;
    std::fs::rename(tmp, dest)?;
    let dir = dest.parent().filter(|p| !p.as_os_str().is_empty());
    File::open(dir.unwrap_or(Path::new(".")))?.sync_all()?;
    Ok(())
}

/// Build the database aside and rename it into place, so that an existing file
/// without a schema is always damage and never a half-made one.
fn create(path: &Path) -> Result<()> {
    if suffixed(path, "-wal").try_exists()? {
        bail!(
            "{} is missing but its -wal file is not; restore it or a backup",
            path.display()
        );
    }
    let tmp = suffixed(path, ".new");
    let file = private_new(&tmp)?;
    let conn = Connection::open(&tmp)?;
    conn.execute_batch(&format!(
        "BEGIN; {SCHEMA} PRAGMA user_version = {VERSION}; COMMIT;"
    ))?;
    conn.close().map_err(|(_, e)| e)?;
    publish(&file, &tmp, path)
}

fn check(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // Look before writing anything: another version's database must stay untouched.
    let version: usize = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 0 {
        bail!("damaged or not a vramd database");
    }
    if version > VERSION {
        bail!("schema version {version} is newer than this vramd understands: upgrade vramd");
    }
    if version < VERSION {
        bail!(
            "schema version {version} is older than this vramd reads: a development build of \
             2.0 made it. End its jobs with that build, then remove the database (with its \
             -wal and -shm files) and the job logs, which new ids would meet again"
        );
    }
    let health: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if health != "ok" {
        bail!("integrity check failed: {health}");
    }
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    conn.execute_batch(
        "PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;",
    )?;
    conn.execute_batch(ADDED)?;
    Ok(conn)
}

fn transition(tx: &Transaction, id: u64, c: &Change) -> Result<()> {
    let (from, spec, wanted): (String, i64, String) = tx
        .query_row(
            "SELECT state, spec_id, request FROM job WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .with_context(|| format!("no job {id}"))?;
    if !parse::<State>(&from)?.may_become(c.state) {
        bail!("job {id} is {from}, cannot become {}", word(&c.state)?);
    }
    let starting = c.state == State::Running;
    tx.execute(
        "UPDATE job SET state = ?2, detail = ?3, exit = ?4, \
         cancelled = cancelled OR ?5 WHERE id = ?1",
        params![id, word(&c.state)?, c.detail, c.exit, c.cancelled],
    )?;
    if starting {
        let mut wanted: Wanted = serde_json::from_str(&wanted)?;
        let cpus = wanted.request.cpus;
        wanted.gpus = c.gpus.clone();
        wanted.limits = c.limits.clone();
        tx.execute(
            "UPDATE job SET started = ?2, gpu_uuids = ?3, cost_rate = ?4, request = ?5, \
             started_mono = ?6, time_limit_s = ?7 WHERE id = ?1",
            params![
                id,
                c.at,
                json(&c.gpu_uuids)?,
                c.cost_rate,
                json(&wanted)?,
                c.mono,
                c.time_limit_s
            ],
        )?;
        tx.execute(
            "INSERT INTO run VALUES (?1, ?2, NULL, ?3, ?4, ?5, NULL)",
            params![id, c.at, c.gpu_uuids.len(), cpus, c.cost_rate],
        )?;
    } else if c.state == State::Stopping {
        tx.execute("UPDATE job SET stopping = ?2 WHERE id = ?1", [id, c.mono])?;
    } else {
        tx.execute(
            "UPDATE run SET ended = ?2, secs = ifnull(max(0, ?3 - (SELECT started_mono \
             FROM job WHERE id = ?1)), secs) WHERE job_id = ?1 AND ended IS NULL",
            [id, c.at, c.mono],
        )?;
        if c.state == State::Queued {
            tx.execute(
                "UPDATE job SET started = NULL, stopping = NULL, gpu_uuids = '[]' \
                 WHERE id = ?1",
                [id],
            )?;
        } else {
            tx.execute(
                "UPDATE job SET ended = ?2, \
                 end_seq = (SELECT ifnull(max(end_seq), 0) + 1 FROM job) WHERE id = ?1",
                [id, c.at],
            )?;
            forget_env(tx, spec)?;
        }
    }
    Ok(())
}

/// Once no task needs it, drop the environment (it may hold secrets) and all but
/// the head of the command, so that what has ended cannot fill the disk.
fn forget_env(tx: &Transaction, spec: i64) -> Result<()> {
    tx.execute(
        "UPDATE spec SET env = '[]', cwd = substr(cwd, 1, 4096), cmd = CASE \
         WHEN length(cmd) > 4096 THEN json_array(substr(cmd, 1, 4096), '(cut)') ELSE cmd END \
         WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM job WHERE spec_id = ?1 AND ended IS NULL)",
        [spec],
    )?;
    Ok(())
}

fn json<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

/// A unit enum as its bare serde name.
fn word<T: Serialize>(value: &T) -> Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Ok(s),
        other => bail!("not a word: {other}"),
    }
}

fn parse<T: DeserializeOwned>(word: &str) -> Result<T> {
    serde_json::from_value(word.into()).with_context(|| format!("unknown value {word:?}"))
}

fn read_job(r: &Row) -> Result<Job> {
    let text = |column: &str| r.get::<_, String>(column);
    let wanted: Wanted = serde_json::from_str(&text("request")?)?;
    let array = match r.get::<_, Option<u64>>("array_id")? {
        None => None,
        Some(id) => Some(ArrayTask {
            id,
            index: r.get("array_index")?,
            limit: r.get("array_limit")?,
        }),
    };
    let state: State = parse(&text("state")?)?;
    let client: Option<String> = r.get("client")?;
    Ok(Job {
        estimated_start: None,
        id: r.get("id")?,
        uid: r.get("uid")?,
        gid: r.get("gid")?,
        user: text("user")?,
        ask: Ask {
            kind: parse(&text("kind")?)?,
            name: text("name")?,
            class: parse(&text("class")?)?,
            priority: r.get("nice")?,
            request: wanted.request,
            use_defaults: false,
            preemptible: wanted.preemptible,
            requeue: wanted.requeue,
            time_s: r.get("time_limit_s")?,
            grace_s: wanted.grace_s,
            after: Vec::new(),
            array: None,
            cmd: serde_json::from_str(&text("cmd")?)?,
            cwd: text("cwd")?,
            env: serde_json::from_str(&text("env")?)?,
        },
        limits: wanted.limits,
        gpus: match state {
            State::Queued => Vec::new(),
            _ => wanted.gpus,
        },
        client: client.map(|c| serde_json::from_str(&c)).transpose()?,
        state,
        detail: text("detail")?,
        cancelled: r.get("cancelled")?,
        parked: wanted.parked,
        time_limit_s: r.get("time_limit_s")?,
        array,
        created: r.get("created")?,
        eligible: r.get("eligible")?,
        started: r.get("started")?,
        started_mono: r.get("started_mono")?,
        stopping: r.get("stopping")?,
        ended: r.get("ended")?,
        exit: r.get("exit")?,
        gpu_uuids: serde_json::from_str(&text("gpu_uuids")?)?,
        cost_rate: r.get("cost_rate")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Class, GpuSelect, Request};
    use crate::proto::Kind;

    fn new_job(name: &str) -> NewJob {
        NewJob {
            uid: 1000,
            gid: 1000,
            user: "alice".into(),
            ask: Ask {
                kind: Kind::Submit,
                name: name.into(),
                class: Class::Batch,
                priority: -1,
                request: Request {
                    gpus: GpuSelect::Any(2),
                    vram_mib: 100,
                    ram_mib: 200,
                    cpus: 4,
                    exclusive: false,
                },
                use_defaults: false,
                preemptible: true,
                requeue: true,
                time_s: Some(60),
                grace_s: Some(300),
                after: Vec::new(),
                array: None,
                cmd: vec!["python".into(), "x.py".into()],
                cwd: "/home/alice".into(),
                env: vec![("TOKEN".into(), "secret".into())],
            },
            limits: Limits {
                cpus: 4,
                ram_mib: 200,
                cpu_list: vec![1, 2],
            },
            client: None,
            time_limit_s: Some(60),
            array: None,
            after: Vec::new(),
            created: 10,
        }
    }

    fn to(state: State, at: u64) -> Change {
        Change {
            state,
            at,
            mono: at,
            gpu_uuids: vec!["GPU-a".into(), "GPU-b".into()],
            limits: new_job("").limits,
            ..Change::default()
        }
    }

    fn fresh() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("vramd.db")).unwrap();
        (dir, store)
    }

    fn refused(path: &Path) -> String {
        format!("{:#}", Store::open(path).err().expect("must refuse"))
    }

    #[test]
    fn a_job_survives_reopening_and_its_env_goes_when_it_ends() {
        let (dir, mut s) = fresh();
        let path = dir.path().join("vramd.db");
        let id = s.insert(&new_job("a")).unwrap()[0];
        s.transition(id, &to(State::Running, 20)).unwrap();
        drop(s);
        let mut s = Store::open(&path).unwrap();
        let job = s.job(id).unwrap().unwrap();
        assert_eq!((job.uid, job.user.as_str()), (1000, "alice"));
        assert_eq!((job.state, job.started), (State::Running, Some(20)));
        assert_eq!(job.ask.env.len(), 1);
        assert_eq!(job.ask.request.cpus, 4);
        assert_eq!(job.limits.cpu_list, [1, 2]);
        assert_eq!(job.gpu_uuids, ["GPU-a", "GPU-b"]);
        // Kept, also over the start which rewrites that column.
        assert_eq!(job.ask.grace_s, Some(300));
        s.transition(id, &to(State::Done, 30)).unwrap();
        let job = s.job(id).unwrap().unwrap();
        assert_eq!(job.ended, Some(30));
        assert!(job.ask.env.is_empty());
        assert_eq!(job.ask.cmd, ["python", "x.py"]);
        assert!(s.live().unwrap().is_empty());
    }

    #[test]
    fn an_ended_job_keeps_only_the_head_of_a_long_command() {
        let (_dir, mut s) = fresh();
        let mut new = new_job("a");
        new.ask.cmd = vec!["x".repeat(900 << 10)];
        let id = s.insert(&new).unwrap()[0];
        s.transition(id, &to(State::Cancelled, 20)).unwrap();
        let cmd = s.job(id).unwrap().unwrap().ask.cmd;
        assert!(
            cmd[0].starts_with("[\"xxx") && cmd[0].len() == 4096,
            "{cmd:.40?}"
        );
    }

    #[test]
    fn several_changes_are_recorded_together_or_not_at_all() {
        let (_dir, mut s) = fresh();
        let a = s.insert(&new_job("a")).unwrap()[0];
        let b = s.insert(&new_job("b")).unwrap()[0];
        let cancel = |id| (id, Some(to(State::Cancelled, 1)));
        assert!(s.apply(&[cancel(a), cancel(999)]).is_err());
        assert_eq!(s.job(a).unwrap().unwrap().state, State::Queued);
        s.apply(&[cancel(a), cancel(b)]).unwrap();
        assert!(s.live().unwrap().is_empty());
    }

    #[test]
    fn transitions_are_checked() {
        let (_dir, mut s) = fresh();
        let id = s.insert(&new_job("a")).unwrap()[0];
        assert!(s.transition(id, &to(State::Done, 1)).is_err());
        s.transition(id, &to(State::Running, 20)).unwrap();
        assert!(s.transition(id, &to(State::Running, 21)).is_err());
        let mut stop = to(State::Stopping, 22);
        stop.cancelled = true;
        s.transition(id, &stop).unwrap();
        assert_eq!(s.job(id).unwrap().unwrap().stopping, Some(22));
        s.transition(id, &to(State::Cancelled, 23)).unwrap();
        assert!(s.job(id).unwrap().unwrap().cancelled);
        assert!(s.transition(id, &to(State::Queued, 24)).is_err());
        assert!(s.transition(999, &to(State::Running, 1)).is_err());
    }

    #[test]
    fn samples_are_averaged_by_step_and_forgotten_after_a_week() {
        let (dir, mut s) = fresh();
        let path = dir.path().join("vramd.db");
        let row = |name: &str, n| ("job".into(), name.into(), 7, "ram".into(), n);
        // Two jobs of one name are one program; "b" was not there at 160.
        s.sample(100, &[row("a", 10), row("a", 20), row("b", 8)])
            .unwrap();
        s.sample(160, &[row("a", 50)]).unwrap();
        s.sample(220, &[row("a", 1)]).unwrap();
        let read = |since| Store::samples(&path, since, 120).unwrap();
        let all = [(0, row("a", 40)), (0, row("b", 4)), (1, row("a", 1))];
        assert_eq!(read(100), all);
        s.sample(101 + SAMPLES_S, &[]).unwrap();
        assert_eq!(read(0).len(), 1);
    }

    #[test]
    fn a_peak_only_grows_and_goes_with_its_job() {
        let (dir, mut s) = fresh();
        let id = s.insert(&new_job("a")).unwrap()[0];
        let peak = |vram_mib, ram_mib, cpu_ms| Peak {
            vram_mib,
            ram_mib,
            cpu_ms,
        };
        assert_eq!(s.peak(id).unwrap(), None);
        s.set_peaks(&[(id, peak(5, 9, 1)), (99, peak(1, 1, 1))].into())
            .unwrap();
        s.set_peaks(&[(id, peak(7, 2, 3))].into()).unwrap();
        assert_eq!(s.peak(id).unwrap(), Some(peak(7, 9, 3)));
        assert_eq!(s.peak(99).unwrap(), None);
        s.transition(id, &to(State::Running, 20)).unwrap();
        s.transition(id, &to(State::Done, 30)).unwrap();
        let old = s.expired(31).unwrap();
        s.prune(&old, dir.path()).unwrap();
        assert_eq!(s.peak(id).unwrap(), None);
    }

    #[test]
    fn usage_is_split_by_day_and_kept_across_a_requeue() {
        let (_dir, mut s) = fresh();
        let id = s.insert(&new_job("a")).unwrap()[0];
        s.transition(id, &to(State::Running, DAY - 10)).unwrap();
        s.transition(id, &to(State::Queued, DAY + 20)).unwrap();
        assert_eq!(s.job(id).unwrap().unwrap().started, None);
        s.transition(id, &to(State::Running, DAY + 100)).unwrap();
        let days = s.usage(0, DAY + 105, None).unwrap();
        let got: Vec<_> = days
            .iter()
            .map(|d| (d.date.as_str(), d.gpu_s, d.cpu_s))
            .collect();
        assert_eq!(got, [("1970-01-01", 20, 40), ("1970-01-02", 50, 100)]);
        assert_eq!(s.usage(DAY, DAY + 105, Some(1000)).unwrap().len(), 1);
        assert!(s.usage(0, DAY + 105, Some(1)).unwrap().is_empty());
    }

    #[test]
    fn usage_since_the_epoch_costs_only_the_runs() {
        let (_dir, mut s) = fresh();
        let late = 20_000 * DAY;
        for _ in 0..200 {
            let id = s.insert(&new_job("a")).unwrap()[0];
            s.transition(id, &to(State::Running, late)).unwrap();
            s.transition(id, &to(State::Done, late + 60)).unwrap();
        }
        let start = std::time::Instant::now();
        assert_eq!(s.usage(0, late + 100, None).unwrap().len(), 1);
        assert!(start.elapsed().as_millis() < 500, "{:?}", start.elapsed());
    }

    #[test]
    fn an_array_after_an_array_stores_one_dependency() {
        let (_dir, mut s) = fresh();
        let mut array = new_job("a");
        array.array = Some(((0..100).collect(), 100));
        let first = s.insert(&array).unwrap()[0];
        array.after = vec![(After::Ok, first)];
        let task = s.insert(&array).unwrap()[99];
        assert_eq!(s.deps(task).unwrap(), [(After::Ok, first)]);
        s.transition(first, &to(State::Failed, 1)).unwrap();
        assert_eq!(s.outcome(first).unwrap(), Some(Outcome::Failing));
    }

    #[test]
    fn a_submission_that_cannot_be_read_back_is_not_stored() {
        let (_dir, mut s) = fresh();
        let spoil = "CREATE TRIGGER t AFTER INSERT ON job BEGIN \
                     UPDATE job SET request = 'x' WHERE id = new.id; END";
        s.conn.execute_batch(spoil).unwrap();
        assert!(s.insert(&new_job("a")).is_err());
        let count = "SELECT count(*) FROM job";
        let jobs: u64 = s.conn.query_row(count, [], |r| r.get(0)).unwrap();
        assert_eq!(jobs, 0);
    }

    #[test]
    fn arrays_dependencies_and_paging() {
        let (_dir, mut s) = fresh();
        let mut array = new_job("arr");
        array.array = Some((vec![3, 4, 5], 2));
        let ids = s.insert(&array).unwrap();
        let task = s.job(ids[2]).unwrap().unwrap().array.unwrap();
        assert_eq!((task.id, task.index, task.limit), (ids[0], 5, 2));
        let mut next = new_job("next");
        next.after = vec![(After::Ok, ids[0])];
        let next_id = s.insert(&next).unwrap()[0];
        assert_eq!(s.deps(next_id).unwrap(), [(After::Ok, ids[0])]);
        assert_eq!(s.job(next_id).unwrap().unwrap().eligible, None);
        s.set_eligible(next_id, 50).unwrap();
        assert_eq!(s.job(next_id).unwrap().unwrap().eligible, Some(50));
        next.after = vec![(After::Any, 999)];
        assert!(s.insert(&next).is_err());
        assert_eq!(s.live().unwrap().len(), 4);

        // The environment stays while any task still needs it.
        s.transition(ids[0], &to(State::Cancelled, 1)).unwrap();
        assert_eq!(s.job(ids[0]).unwrap().unwrap().ask.env.len(), 1);
        let page =
            |f: Filter| -> Vec<u64> { s.history(&f).unwrap().iter().map(|j| j.id).collect() };
        let all = Filter {
            limit: 2,
            ..Filter::default()
        };
        assert_eq!(page(all.clone()), [next_id, ids[2]]);
        let older = Filter {
            before: Some(ids[2]),
            ..all.clone()
        };
        assert_eq!(page(older), [ids[1], ids[0]]);
        let cancelled = Filter {
            state: Some(State::Cancelled),
            ..all.clone()
        };
        assert_eq!(page(cancelled), [ids[0]]);
        let other = Filter {
            uid: Some(1),
            ..all
        };
        assert!(page(other).is_empty());
    }

    #[test]
    fn pruning_removes_rows_and_files_and_ids_are_not_reused() {
        let (dir, mut s) = fresh();
        let id = s.insert(&new_job("a")).unwrap()[0];
        let needed = s.insert(&new_job("needed")).unwrap()[0];
        let mut waiting = new_job("waiting");
        waiting.after = vec![(After::Ok, needed)];
        s.insert(&waiting).unwrap();
        for job in [id, needed] {
            s.transition(job, &to(State::Running, 20)).unwrap();
            s.transition(job, &to(State::Failed, 30)).unwrap();
        }
        let log = dir.path().join(format!("{id}.log"));
        std::fs::write(&log, "x").unwrap();
        assert!(s.expired(30).unwrap().is_empty());
        let old = s.expired(31).unwrap();
        assert_eq!(
            (old.len(), old[0].0, old[0].2, old[0].3),
            (1, id, 1000, true)
        );
        let expired = |s: &Store| s.has_expired(id, 31).unwrap();
        assert!(expired(&s) && !s.has_expired(id, 30).unwrap());
        assert!(!s.has_expired(needed + 1, 31).unwrap()); // not ended
                                                          // A dependency added since they were listed spares the job.
        let mut late = new_job("late");
        late.after = vec![(After::Ok, id)];
        let late = s.insert(&late).unwrap()[0];
        s.prune(&old, dir.path()).unwrap();
        assert!(s.job(id).unwrap().is_some());
        s.transition(late, &to(State::Cancelled, 40)).unwrap();
        s.prune(&old, dir.path()).unwrap();
        assert!(!log.exists() && s.job(id).unwrap().is_none());
        assert!(s.job(needed).unwrap().is_some());

        let mut hold = new_job("b");
        hold.ask.kind = Kind::Hold;
        let last = s.insert(&hold).unwrap()[0];
        s.transition(last, &to(State::Cancelled, 1)).unwrap();
        // Only a submitted job has a log to remove.
        let old = s.expired(31).unwrap();
        assert_eq!((old.len(), old[0].0, old[0].3), (1, last, false));
        s.prune(&old, dir.path()).unwrap();
        assert!(s.insert(&new_job("c")).unwrap()[0] > last);
        s.floor_id(1000).unwrap();
        s.floor_id(5).unwrap();
        assert_eq!(s.insert(&new_job("d")).unwrap(), [1001]);
    }

    #[test]
    fn no_task_is_pruned_before_the_last_of_its_array_has_expired() {
        let (dir, mut s) = fresh();
        let mut array = new_job("arr");
        array.array = Some((vec![0, 1], 2));
        let ids = s.insert(&array).unwrap();
        s.transition(ids[0], &to(State::Cancelled, 10)).unwrap();
        assert!(s.expired(20).unwrap().is_empty());
        s.transition(ids[1], &to(State::Cancelled, 30)).unwrap();
        assert!(s.expired(20).unwrap().is_empty());
        let old = s.expired(31).unwrap();
        assert_eq!(old.len(), 2);
        s.prune(&old, dir.path()).unwrap();
        assert!(s.array(ids[0]).unwrap().is_empty());
    }

    #[test]
    fn floor_works_on_an_empty_database() {
        let (_dir, mut s) = fresh();
        s.floor_id(7).unwrap();
        assert_eq!(s.insert(&new_job("a")).unwrap(), [8]);
    }

    #[test]
    fn drains_follow_the_uuid() {
        let (_dir, mut s) = fresh();
        let mut d = Drain {
            gpu_uuid: "GPU-a".into(),
            reason: "fan".into(),
            by_uid: Some(0),
            since: 5,
        };
        s.drain(&d).unwrap();
        d.reason = "heat".into();
        s.drain(&d).unwrap();
        assert_eq!(s.drains().unwrap(), [d]);
        assert!(s.resume("GPU-a").unwrap());
        assert!(!s.resume("GPU-a").unwrap());
    }

    #[test]
    fn a_full_disk_is_an_error_and_the_store_recovers() {
        let (dir, mut s) = fresh();
        let pages: u32 = s
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        s.conn
            .execute_batch(&format!("PRAGMA max_page_count = {}", pages + 8))
            .unwrap();
        let mut acked = Vec::new();
        let error = loop {
            match s.insert(&new_job(&"x".repeat(500))) {
                Ok(ids) => acked.extend(ids),
                Err(e) => break e,
            }
        };
        assert!(format!("{error:#}").contains("full"), "{error:#}");
        // A big array does not fit either, and leaves nothing behind.
        let mut array = new_job("arr");
        array.array = Some(((0..1000).collect(), 1));
        assert!(s.insert(&array).is_err());
        assert_eq!(s.live().unwrap().len(), acked.len());
        s.conn
            .execute_batch("PRAGMA max_page_count = 1000000")
            .unwrap();
        let after = s.insert(&new_job("after")).unwrap()[0];
        assert!(after > *acked.last().unwrap());
        drop(s);
        let s = Store::open(&dir.path().join("vramd.db")).unwrap();
        assert_eq!(s.live().unwrap().len(), acked.len() + 1);
    }

    #[test]
    fn only_one_store_per_database() {
        let (dir, _s) = fresh();
        assert!(refused(&dir.path().join("vramd.db")).contains("in use"));
    }

    #[test]
    fn newer_foreign_and_damaged_files_are_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vramd.db");
        drop(Store::open(&path).unwrap());
        let good = std::fs::read(&path).unwrap();

        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA user_version = 99").unwrap();
        drop(conn);
        let newer = std::fs::read(&path).unwrap();
        assert!(refused(&path).contains("newer"));
        assert_eq!(std::fs::read(&path).unwrap(), newer);

        std::fs::write(&path, &good).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA user_version = 1").unwrap();
        drop(conn);
        let older = std::fs::read(&path).unwrap();
        assert!(refused(&path).contains("development build"));
        assert_eq!(std::fs::read(&path).unwrap(), older);

        let mut torn = good.clone();
        torn[4096..8192].fill(0xAB);
        for bad in [Vec::new(), b"garbage".repeat(1000), torn] {
            std::fs::write(&path, &bad).unwrap();
            assert!(refused(&path).contains("restore a backup"));
            assert_eq!(std::fs::read(&path).unwrap(), bad);
        }

        std::fs::remove_file(&path).unwrap();
        std::fs::write(suffixed(&path, "-wal"), "x").unwrap();
        assert!(refused(&path).contains("-wal"));
        assert!(!path.exists());
    }

    #[test]
    fn a_backup_is_complete_private_and_never_overwrites() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut s) = fresh();
        let id = s.insert(&new_job("a")).unwrap()[0];
        let copy = dir.path().join("copy.db");
        s.backup(&copy).unwrap();
        assert!(s.backup(&copy).is_err());
        assert!(s.backup(&dir.path().join("no/such/dir.db")).is_err());
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(Store::open(&copy).unwrap().job(id).unwrap().is_some());
    }
}
