//! The web interface (`/api`, the embedded page) and Prometheus metrics.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::extract::{FromRequestParts, Path, Query, Request, State};
use axum::http::{header, request::Parts, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::daemon::meter::{Held, OTHER};
use crate::daemon::{now, user_name, Caller, Daemon, CHUNK};
use crate::gate::hash_key;
use crate::model::GpuSelect;
use crate::probe::GpuInfo;
use crate::proto::Edit;
use crate::status::{ServiceStatus, Status};
use crate::store::{self, Filter, State as Run};

const CODE_S: u64 = 300;
const TOKEN_S: u64 = 12 * 3600;
/// Codes and sessions held at once.
const CAP: usize = 4096;
pub(crate) const URANDOM: &str = "/dev/urandom";

type App = State<Arc<Daemon>>;
pub(crate) type Out = Result<Json<Value>, Fail>;

/// A login code (`login`) or the session it was traded for, until `until`.
#[derive(Clone)]
struct Sess {
    caller: Caller,
    user: String,
    until: u64,
    login: bool,
}

/// In memory only: a restart logs everyone out. Keyed by the hash of the code
/// or token, so that neither can be read out of our memory.
static SESSIONS: Mutex<BTreeMap<String, Sess>> = Mutex::new(BTreeMap::new());

/// 256 random bits as hex, read from `source`.
pub(crate) fn random(source: &str) -> Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    let f = std::fs::File::open(source).and_then(|mut f| f.read_exact(&mut bytes));
    f.context("no randomness")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn done(result: Result<()>) -> Out {
    result?;
    Ok(Json(json!({})))
}

/// A daemon refusal as HTTP; a stranger's job is "no such job".
pub(crate) struct Fail(StatusCode, String);

impl From<anyhow::Error> for Fail {
    fn from(e: anyhow::Error) -> Self {
        let m = format!("{e:#}");
        let code = match &m {
            m if m.contains("no such job") || m.starts_with("no card") => StatusCode::NOT_FOUND,
            m if m.contains("only an admin") => StatusCode::FORBIDDEN,
            m if m.contains("already ended") || m.starts_with("already started") => {
                StatusCode::CONFLICT
            }
            _ => StatusCode::BAD_REQUEST,
        };
        Fail(code, m)
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

/// The session behind `Authorization: Bearer`.
struct Who(Sess, String);

impl FromRequestParts<Arc<Daemon>> for Who {
    type Rejection = Fail;

    async fn from_request_parts(p: &mut Parts, _: &Arc<Daemon>) -> Result<Self, Fail> {
        let auth = p.headers.get(header::AUTHORIZATION);
        let token = auth.and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
        let token = token.map(hash_key).unwrap_or_default();
        let sess = SESSIONS.lock().unwrap().get(&token).cloned();
        match sess.filter(|s| !s.login && s.until > now()) {
            Some(s) => Ok(Who(s, token)),
            None => Err(unauth("sign in again with `vramd web`")),
        }
    }
}

/// On the control socket: a login link for the caller.
pub(crate) async fn code(State(d): App, caller: Caller) -> Out {
    let config = d.config();
    let c = &config.daemon;
    let (user, at) = (user_name(caller.uid), now());
    let mut held = SESSIONS.lock().unwrap();
    held.retain(|_, s| s.until > at);
    // No link while another program may be the one that answers on it.
    let ours = !c.dashboard.is_empty() && !d.unbound.lock().expect("lock").contains(&c.dashboard);
    if !ours || held.len() >= CAP {
        return Err(Fail(
            StatusCode::BAD_REQUEST,
            "the web interface is off or busy".into(),
        ));
    }
    let code = random(URANDOM)?;
    let sess = Sess {
        caller,
        user,
        until: at + CODE_S,
        login: true,
    };
    held.insert(hash_key(&code), sess);
    let base = match c.public_url.as_str() {
        "" => format!("http://{}", c.dashboard),
        url => url.trim_end_matches('/').to_string(),
    };
    Ok(Json(json!({ "url": format!("{base}/#code={code}") })))
}

/// Decide again who is an admin, by the user database.
pub(crate) fn regroup(is_admin: impl Fn(&str) -> bool) {
    let mut users = BTreeMap::new();
    for s in SESSIONS.lock().unwrap().values() {
        users.insert(s.user.clone(), s.caller.uid == 0);
    }
    // Not under the lock: a directory service may be slow.
    users
        .iter_mut()
        .for_each(|(u, admin)| *admin |= is_admin(u));
    for s in SESSIONS.lock().unwrap().values_mut() {
        s.caller.admin = *users.get(&s.user).unwrap_or(&s.caller.admin);
    }
}

fn session(s: &Sess, token: Option<&str>) -> Json<Value> {
    let (uid, admin) = (s.caller.uid, s.caller.admin);
    let mut v = json!({ "user": s.user, "uid": uid, "admin": admin, "expires_at": s.until });
    v["token"] = token.into();
    Json(v)
}

fn unauth(m: &str) -> Fail {
    Fail(StatusCode::UNAUTHORIZED, m.into())
}

/// Trade a code for a token; the code is gone either way.
async fn login(Json(c): Json<Value>) -> Out {
    let (at, mut held) = (now(), SESSIONS.lock().unwrap());
    let s = held
        .remove(&hash_key(c["code"].as_str().unwrap_or_default()))
        .filter(|s| s.login && s.until > at);
    let mut s = s.ok_or(unauth("the code is wrong, used or expired"))?;
    (s.until, s.login) = (at + TOKEN_S, false);
    let token = random(URANDOM)?;
    held.insert(hash_key(&token), s.clone());
    Ok(session(&s, Some(&token)))
}

async fn whoami(who: Who) -> Out {
    Ok(session(&who.0, None))
}

async fn logout(who: Who) -> Out {
    SESSIONS.lock().unwrap().remove(&who.1);
    Ok(Json(json!({})))
}

async fn status(State(d): App, who: Who) -> Out {
    let (c, s) = (&who.0.caller, d.status_for(&who.0.caller));
    // Only unfinished jobs hold memory, however many ended after they started.
    let mut users = BTreeMap::new();
    for state in [Run::Running, Run::Stopping] {
        let f = Filter {
            state: Some(state),
            limit: 1000,
            ..Filter::default()
        };
        users.extend(d.records(c, f)?.into_iter().map(|j| (j.id, j.user)));
    }
    let drains = d.drains(c)?;
    let gpus: Vec<Value> = s.gpus.iter().map(|g| {
        let held = |j: &&crate::status::Job| {
            matches!(j.state.as_str(), "running" | "stopping") && j.gpus.contains(&g.index)
        };
        let allocations: Vec<Value> = s.jobs.iter().filter(held).map(|j| match users.get(&j.id) {
            Some(u) => json!({ "job_id": j.id.to_string(), "user": u, "label": j.name, "vram_mib": j.vram_mib }),
            // Someone else's: only that the memory is taken.
            None => json!({ "job_id": null, "user": null, "label": null, "vram_mib": j.vram_mib }),
        }).collect();
        let drained = drains.iter().find(|x| x.gpu_uuid == g.uuid);
        let drained = drained.map(|x| json!({ "reason": x.reason, "by": x.by_uid.map_or("an admin".into(), user_name), "at": x.since }));
        json!({ "index": g.index, "name": g.name, "total_mib": g.total_mib, "free_mib": g.free_mib,
                "util_pct": g.util_pct, "temp_c": g.temp_c, "power_w": g.power_w,
                "drained": drained, "allocations": allocations })
    }).collect();
    Ok(Json(json!({
        "version": s.version, "error": s.error, "cpus": s.cpus, "cpus_reserved": s.cpus_reserved,
        "ram_total_mib": s.ram_total_mib, "ram_available_mib": s.ram_available_mib,
        "gpus": gpus, "services": s.services, "outside": s.outside,
    })))
}

fn job(r: &store::Job) -> Value {
    let (ask, q) = (&r.ask, &r.ask.request);
    json!({
        "id": r.id.to_string(), "user": r.user, "name": ask.name, "kind": ask.kind,
        "class": format!("{:?}", ask.class).to_lowercase(), "state": format!("{:?}", r.state).to_lowercase(),
        "gpus": r.gpus, "vram_mib": q.vram_mib, "ram_mib": q.ram_mib, "cpus": q.cpus, "detail": r.detail,
        "submitted_at": r.created, "started_at": r.started, "ended_at": r.ended,
        "time_limit_s": r.time_limit_s, "estimated_start_at": r.estimated_start_at(),
        "array_id": r.array.map(|a| a.id.to_string()), "priority": ask.priority, "parked": r.parked.is_some(),
        "uses_gpu": q.gpus != GpuSelect::None,
    })
}

/// Everything a query string may hold.
#[derive(serde::Deserialize)]
struct Q {
    state: Option<Run>,
    before: Option<u64>,
    limit: Option<u32>,
    offset: Option<u64>,
    days: Option<u64>,
    hours: Option<u64>,
    array: Option<bool>,
}

async fn jobs(State(d): App, who: Who, Query(q): Query<Q>) -> Out {
    let n = q.limit.unwrap_or(50).clamp(1, 200) as usize;
    let f = Filter {
        state: q.state,
        before: q.before,
        limit: n as u32 + 1,
        uid: None,
    };
    let mut rows = d.records(&who.0.caller, f)?;
    let next = (rows.len() > n).then(|| rows[n - 1].id.to_string());
    rows.truncate(n);
    let peaked = |r: &store::Job| {
        let mut v = job(r);
        v["peak"] = json!(d.peak(r.id));
        v
    };
    let jobs: Vec<_> = rows.iter().map(peaked).collect();
    Ok(Json(json!({ "jobs": jobs, "next_before": next })))
}

async fn detail(State(d): App, who: Who, Path(id): Path<u64>) -> Out {
    let f = Filter {
        before: Some(id.saturating_add(1)),
        limit: 1,
        ..Filter::default()
    };
    let rows = d.records(&who.0.caller, f)?;
    let r = rows.iter().find(|r| r.id == id).context("no such job")?;
    let mut v = job(r);
    (v["cmd"], v["cwd"]) = (json!(r.ask.cmd), json!(r.ask.cwd));
    v["peak"] = json!(d.peak(id));
    Ok(Json(v))
}

async fn cancel(State(d): App, who: Who, Path(id): Path<u64>, Query(q): Query<Q>) -> Out {
    done(match q.array {
        Some(true) => d.cancel_array(&who.0.caller, id),
        _ => d.cancel(&who.0.caller, id),
    })
}

async fn edit(
    State(d): App,
    who: Who,
    Path(id): Path<u64>,
    Query(q): Query<Q>,
    Json(e): Json<Edit>,
) -> Out {
    done(d.edit(&who.0.caller, id, q.array == Some(true), &e))
}

/// A piece of the log as text, cut where a character ends so that the next one
/// starts on a boundary. Without an offset, the last 64 KiB.
async fn log(State(d): App, who: Who, Path(id): Path<u64>, Query(q): Query<Q>) -> Out {
    let c = &who.0.caller;
    let mut at = q.offset.unwrap_or(0);
    let mut got = d.log(c, id, at).await?;
    let mut before = Vec::new();
    while q.offset.is_none() && got.0.len() == CHUNK as usize {
        let more = d.log(c, id, got.1).await?;
        if more.0.is_empty() {
            break;
        }
        at = got.1;
        before = std::mem::replace(&mut got, more).0;
    }
    // Top the last piece up with the end of the one before.
    before.drain(..got.0.len().min(before.len()));
    at -= before.len() as u64;
    got.0.splice(0..0, before);
    let (bytes, _, ended) = got;
    let end = match std::str::from_utf8(&bytes) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => bytes.len(),
    };
    // A piece that starts inside a character skips the rest of it.
    let skip = bytes
        .iter()
        .take_while(|b| **b & 0xC0 == 0x80)
        .count()
        .min(end);
    let data = String::from_utf8_lossy(&bytes[skip..end]);
    let eof = ended && (q.offset.is_none() || bytes.len() < CHUNK as usize);
    let next = at + end as u64;
    Ok(Json(
        json!({ "data": data, "next_offset": next, "eof": eof }),
    ))
}

async fn usage(State(d): App, who: Who, Query(q): Query<Q>) -> Out {
    let since = now().saturating_sub(q.days.unwrap_or(30).clamp(1, 365) * 86_400);
    let rows = d.usage(&who.0.caller, since)?;
    let mut dates = BTreeMap::<&str, (u64, u64)>::new();
    let mut owners = BTreeMap::<u32, (&str, u64, u64)>::new();
    for r in &rows {
        let day = dates.entry(&r.date).or_default();
        *day = (day.0 + r.gpu_s, day.1 + r.cpu_s);
        let sum = owners.entry(r.uid).or_default();
        *sum = (&r.user, sum.1 + r.gpu_s, sum.2 + r.cpu_s);
    }
    let shares = d.shares(&who.0.caller, owners.keys().copied().collect());
    let h = |s: u64| s as f64 / 3600.0;
    let day = |(date, s): (&&str, &(u64, u64))| json!({ "date": date, "gpu_hours": h(s.0), "cpu_hours": h(s.1) });
    let days: Vec<_> = dates.iter().map(day).collect();
    let users: Vec<_> = owners.iter().map(|(uid, (user, gpu_s, cpu_s))| {
        let (share, fair) = shares[uid];
        json!({ "user": user, "gpu_hours": h(*gpu_s), "cpu_hours": h(*cpu_s), "share": share, "fair_factor": fair })
    }).collect();
    Ok(Json(json!({ "days": days, "users": users })))
}

/// What every program held over the last hours, in steps, and holds now. Only an
/// admin is told of programs that are neither services nor the caller's jobs:
/// for others they are one, without a name.
async fn timeline(State(d): App, who: Who, Query(q): Query<Q>) -> Out {
    let c = &who.0.caller;
    let (hours, step) = match q.hours {
        Some(6) => (6, 120),
        Some(168) => (168, 1800),
        _ => (24, 300),
    };
    let steps = (hours * 3600 / step) as usize;
    // On whole steps, so that a measurement never moves from one to another.
    let since = (now() / step + 1 - steps as u64) * step;
    let shown = |kind: &str, uid: i64| {
        c.admin || kind == "service" || kind == "job" && uid == i64::from(c.uid)
    };
    let (daemon, empty) = (d.clone(), vec![Value::Null; steps]);
    let samples = tokio::task::spawn_blocking(move || daemon.samples(since, step)).await;
    let samples = samples.context("read the samples")??;
    let measured: BTreeSet<u64> = samples.iter().map(|s| s.0).collect();
    let mut all = BTreeMap::<(&str, &str), BTreeMap<&str, Vec<u64>>>::new();
    for (at, (kind, name, uid, what, n)) in &samples {
        let key = match shown(kind, *uid) {
            true => (kind.as_str(), name.as_str()),
            false => ("other", OTHER),
        };
        let line = all.entry(key).or_default().entry(what);
        if let Some(sum) = line.or_insert(vec![0; steps]).get_mut(*at as usize) {
            *sum += n;
        }
    }
    let line = |values: &Vec<u64>| {
        let mut line = empty.clone();
        for i in measured.iter().filter(|i| **i < steps as u64) {
            line[*i as usize] = json!(values[*i as usize]);
        }
        line
    };
    let programs: Vec<Value> = all.iter().map(|((kind, name), lines)| {
        let mut lines: BTreeMap<_, _> = lines.iter().map(|(what, v)| (*what, line(v))).collect();
        let (ram, cpu) = (lines.remove("ram"), lines.remove("cpu"));
        json!({ "kind": kind, "name": name, "vram_mib": lines, "ram_mib": ram, "cpu_milli": cpu })
    }).collect();
    let (at, held) = d.held();
    let mut known: Vec<Held> = Vec::new();
    let mut rest = Held {
        kind: "other",
        name: OTHER.into(),
        ..Held::default()
    };
    for h in held {
        let uid = h.job.as_ref().map_or(-1, |j| j.uid.into());
        if h.kind != "other" && shown(h.kind, uid) {
            known.push(h);
            continue;
        }
        rest.ram_mib += h.ram_mib;
        rest.cpu_milli += h.cpu_milli;
        for (g, mib) in h.vram {
            *rest.vram.entry(g).or_default() += mib;
        }
    }
    known.push(rest);
    let now: Vec<Value> = known
        .iter()
        .map(|h| {
            json!({
                "kind": h.kind, "name": h.name, "job": h.job.as_ref().map(job),
                "vram_mib": h.vram, "ram_mib": h.ram_mib, "cpu_milli": h.cpu_milli,
            })
        })
        .collect();
    Ok(Json(json!({
        "since": since, "step": step, "steps": steps, "programs": programs,
        "measured_at": at, "now": now,
    })))
}

async fn drain(State(d): App, who: Who, Path(gpu): Path<String>, Json(b): Json<Value>) -> Out {
    let why = b["reason"].as_str().unwrap_or_default();
    let preempt = b["preempt"] == true;
    let left = d.set_drain(&who.0.caller, &gpu, Some(why.into()), preempt)?;
    let left = left.into_iter();
    let left =
        left.map(|(id, user, name)| json!({ "id": id.to_string(), "user": user, "name": name }));
    Ok(Json(match preempt {
        true => json!({ "left": left.collect::<Vec<_>>() }),
        false => json!({}),
    }))
}

async fn resume(State(d): App, who: Who, Path(gpu): Path<String>) -> Out {
    done(d.set_drain(&who.0.caller, &gpu, None, false).map(drop))
}

/// The three embedded files, under their fixed names.
async fn assets(uri: axum::http::Uri) -> Response {
    let (kind, body) = match uri.path() {
        "/" => (
            "text/html; charset=utf-8",
            include_str!("../web/dist/index.html"),
        ),
        "/assets/app.js" => ("text/javascript", include_str!("../web/dist/assets/app.js")),
        "/assets/app.css" => ("text/css", include_str!("../web/dist/assets/app.css")),
        "/favicon.ico" => return StatusCode::NO_CONTENT.into_response(),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

/// A host name we answer to: this machine, the listen address, the public URL.
fn host_ok(c: &crate::config::Daemon, host: &str) -> bool {
    let bare = |h: &str| crate::api::without_port(h).to_lowercase();
    let public = c.public_url.split_once("://").map_or("", |u| u.1);
    let name = bare(host);
    ["127.0.0.1", "localhost", "[::1]"].contains(&name.as_str())
        || [
            bare(&c.dashboard),
            bare(public.split('/').next().unwrap_or("")),
        ]
        .contains(&name)
            && !["", "0.0.0.0", "[::]"].contains(&name.as_str())
}

/// Refuse foreign hosts (DNS rebinding) and set the headers every answer needs.
async fn guard(State(d): App, req: Request, next: Next) -> Response {
    let host = req.headers().get("host").and_then(|h| h.to_str().ok());
    let mut res = match host.is_some_and(|h| host_ok(&d.config().daemon, h)) {
        true => next.run(req).await,
        false => StatusCode::FORBIDDEN.into_response(),
    };
    let csp = "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
    for (name, value) in [
        ("content-security-policy", csp),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
    ] {
        let headers = res.headers_mut();
        headers.insert(name, HeaderValue::from_static(value));
    }
    res
}

pub fn router(d: Arc<Daemon>) -> Router {
    // Machine totals, for a scraper on this machine.
    let scrape = |State(d): App, h: HeaderMap| async move {
        match crate::api::is_local_host(&h) {
            true => metrics(&d.status()).into_response(),
            false => StatusCode::FORBIDDEN.into_response(),
        }
    };
    Router::new()
        .route("/metrics", get(scrape))
        .route("/api/session", post(login).get(whoami).delete(logout))
        .route("/api/status", get(status))
        .route("/api/jobs", get(jobs))
        .route("/api/jobs/{id}", get(detail))
        .route("/api/jobs/{id}/cancel", post(cancel))
        .route("/api/jobs/{id}/edit", post(edit))
        .route("/api/jobs/{id}/log", get(log))
        .route("/api/usage", get(usage))
        .route("/api/timeline", get(timeline))
        .route("/api/gpus/{gpu}/drain", post(drain))
        .route("/api/gpus/{gpu}/resume", post(resume))
        .fallback(assets)
        .layer(middleware::from_fn_with_state(d.clone(), guard))
        .with_state(d)
}

/// Escape a label value for the Prometheus text exposition format.
fn escape_label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// One metric with all its samples; HELP and TYPE may appear only once.
fn family(out: &mut String, name: &str, help: &str, label: &str, samples: Vec<(String, u64)>) {
    out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
    for (value_of_label, value) in samples {
        let labels = match label {
            "" => String::new(),
            _ => format!("{{{label}=\"{}\"}}", escape_label(&value_of_label)),
        };
        out.push_str(&format!("{name}{labels} {value}\n"));
    }
}

/// Render the status as Prometheus text exposition format.
#[rustfmt::skip]
pub fn metrics(s: &Status) -> String {
    let mut out = String::new();
    let gpu = |f: fn(&GpuInfo) -> u64| s.gpus.iter().map(|g| (g.index.to_string(), f(g))).collect();
    let svc = |f: fn(&ServiceStatus) -> u64| s.services.iter().map(|v| (v.name.clone(), f(v))).collect();
    // A card that does not report a value has no sample.
    let some = |f: fn(&GpuInfo) -> Option<u32>| s.gpus.iter().filter_map(|g| Some((g.index.to_string(), f(g)?.into()))).collect();
    let one = |v: u64| vec![(String::new(), v)];
    let count = |state: &str| s.jobs.iter().filter(|j| j.state == state).count() as u64;
    let jobs = ["queued", "running", "stopping"].map(|n| (n.to_string(), count(n)));
    let o = &mut out;
    family(o, "vramd_gpu_memory_total_mib", "Total GPU memory.", "gpu", gpu(|g| g.total_mib));
    family(o, "vramd_gpu_memory_free_mib", "Free GPU memory.", "gpu", gpu(|g| g.free_mib));
    family(o, "vramd_gpu_utilization_percent", "GPU utilization.", "gpu", gpu(|g| g.util_pct.into()));
    family(o, "vramd_gpu_temperature_celsius", "GPU temperature.", "gpu", some(|g| g.temp_c));
    family(o, "vramd_gpu_power_watts", "GPU power draw.", "gpu", some(|g| g.power_w));
    family(o, "vramd_ram_total_mib", "Total RAM.", "", one(s.ram_total_mib));
    family(o, "vramd_ram_available_mib", "Available RAM.", "", one(s.ram_available_mib));
    family(o, "vramd_cpus", "CPU threads.", "", one(s.cpus.into()));
    family(o, "vramd_cpus_reserved", "Reserved CPU threads.", "", one(s.cpus_reserved.into()));
    family(o, "vramd_jobs", "Jobs by state.", "state", jobs.to_vec());
    family(o, "vramd_service_up", "1 while the server is running.", "service", svc(|v| u64::from(v.state == "running")));
    family(o, "vramd_service_in_flight", "Requests being served.", "service", svc(|v| v.in_flight as u64));
    family(o, "vramd_service_waiting", "Requests being held.", "service", svc(|v| v.waiting as u64));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::Job;

    fn sample() -> Status {
        Status {
            version: "1".into(),
            outside: vec![],
            gpus: vec![GpuInfo {
                index: 0,
                uuid: "GPU-a".into(),
                name: "Test".into(),
                total_mib: 24576,
                free_mib: 1024,
                util_pct: 42,
                temp_c: Some(61),
                power_w: None,
            }],
            ram_total_mib: 65536,
            ram_available_mib: 32768,
            cpus: 16,
            cpus_reserved: 2,
            jobs: vec![Job {
                id: 1,
                user: "u".into(),
                name: "j".into(),
                kind: "run".into(),
                class: "default".into(),
                state: "queued".into(),
                gpus: vec![0],
                vram_mib: 1,
                ram_mib: 1,
                cpus: 1,
                detail: String::new(),
                age_s: 5,
                log: None,
                estimated_start_at: None,
                parked: false,
            }],
            services: vec![ServiceStatus {
                name: "web\n\"svc\"".into(),
                state: "running".into(),
                gpus: vec![],
                vram_mib: 0,
                current_mib: 0,
                in_flight: 3,
                waiting: 2,
                listen: String::new(),
                detail: String::new(),
            }],
            error: None,
        }
    }

    #[test]
    fn renders_expected_gauges() {
        let m = metrics(&sample());
        assert!(m.contains("vramd_gpu_memory_total_mib{gpu=\"0\"} 24576"));
        assert!(m.contains("vramd_gpu_memory_free_mib{gpu=\"0\"} 1024"));
        assert!(m.contains("vramd_gpu_utilization_percent{gpu=\"0\"} 42"));
        assert!(m.contains("vramd_gpu_temperature_celsius{gpu=\"0\"} 61"));
        assert!(!m.contains("vramd_gpu_power_watts{"));
        assert!(m.contains("# TYPE vramd_ram_total_mib gauge\n"));
        assert!(m.contains("vramd_ram_available_mib 32768"));
        assert!(m.contains("vramd_cpus 16"));
        assert!(m.contains("vramd_cpus_reserved 2"));
        assert!(m.contains("vramd_jobs{state=\"queued\"} 1"));
        assert!(m.contains("vramd_jobs{state=\"running\"} 0"));
        assert!(m.contains("vramd_jobs{state=\"stopping\"} 0"));
        assert!(m.contains("vramd_service_up{service="));
        assert!(m.contains(" vramd_service_in_flight"));
    }

    #[test]
    fn service_up_is_one_when_running() {
        let mut s = sample();
        s.services[0].state = "stopped".into();
        let m = metrics(&s);
        // The escaped name ends with a quote before the value; check via substring of state.
        assert!(m.contains("vramd_service_up{service=\"web\\n\\\"svc\\\"\"} 0"));
    }

    #[test]
    fn each_metric_is_declared_once() {
        let mut s = sample();
        s.gpus.push(s.gpus[0].clone());
        let m = metrics(&s);
        for name in ["vramd_gpu_memory_free_mib", "vramd_jobs"] {
            assert_eq!(m.matches(&format!("# TYPE {name} ")).count(), 1, "{name}");
        }
    }

    #[test]
    fn escapes_label_values() {
        let m = metrics(&sample());
        assert!(m.contains(r#"service="web\n\"svc\"""#));
    }

    fn sess(until: u64) -> Sess {
        let caller = Caller {
            uid: 1,
            gid: 1,
            pid: None,
            admin: false,
        };
        Sess {
            caller,
            user: "u".into(),
            until,
            login: true,
        }
    }

    #[tokio::test]
    async fn a_code_works_once_and_expires() {
        let login = |c: &str| login(Json(json!({ "code": c })));
        SESSIONS
            .lock()
            .unwrap()
            .insert(hash_key("old"), sess(now() - 1));
        assert!(login("old").await.is_err());
        SESSIONS
            .lock()
            .unwrap()
            .insert(hash_key("new"), sess(now() + 60));
        let token = login("new").await.ok().unwrap().0["token"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(token.len(), 64);
        assert!(login("new").await.is_err());
        // Not kept as it was handed out.
        let kept = |key: &str| SESSIONS.lock().unwrap().contains_key(key);
        assert!(kept(&hash_key(&token)) && !kept(&token));
        // A session token is no login code.
        assert!(login(&token).await.is_err());
    }

    #[test]
    fn a_session_is_an_admins_only_while_its_user_is_one() {
        let add = |user: &str, uid| {
            let mut s = sess(now() + 60);
            (s.user, s.caller.uid) = (user.into(), uid);
            SESSIONS.lock().unwrap().insert(format!("of {user}"), s);
        };
        let admin = |user: &str| SESSIONS.lock().unwrap()[&format!("of {user}")].caller.admin;
        add("anne", 11);
        add("root", 0);
        regroup(|user| user == "anne");
        assert!(admin("anne") && admin("root"));
        regroup(|_| false);
        assert!(!admin("anne") && admin("root"));
    }

    #[test]
    fn missing_randomness_is_an_error_not_a_panic() {
        assert!(random("/nonexistent").is_err());
        assert!(random("/dev/null").is_err());
        assert_eq!(random(URANDOM).unwrap().len(), 64);
    }

    #[test]
    fn only_our_own_host_names_are_answered() {
        let public_url = "https://vramd.example/".into();
        let c = crate::config::Daemon {
            public_url,
            ..Default::default()
        };
        for ok in [
            "127.0.0.1:8787",
            "localhost",
            "LocalHost:1",
            "[::1]:8787",
            "vramd.example",
            "vramd.example:443",
        ] {
            assert!(host_ok(&c, ok), "{ok}");
        }
        for bad in ["evil.example", "", "0.0.0.0:8787", "127.0.0.1.evil.example"] {
            assert!(!host_ok(&c, bad), "{bad}");
        }
    }
}
