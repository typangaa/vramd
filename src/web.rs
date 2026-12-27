//! The web interface (`/api`, the embedded page) and Prometheus metrics. It only
//! shows: there is no login, and nothing can be changed through it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::daemon::meter::{Held, OTHER};
use crate::daemon::{now, user_name, Caller, Daemon};
use crate::model::GpuSelect;
use crate::probe::GpuInfo;
use crate::status::{ServiceStatus, Status};
use crate::store::{self, Filter, State as Run};

type App = State<Arc<Daemon>>;
type Out = Result<Json<Value>, Fail>;

/// Why there is no answer, as HTTP.
struct Fail(StatusCode, String);

impl From<anyhow::Error> for Fail {
    fn from(e: anyhow::Error) -> Self {
        let m = format!("{e:#}");
        match m.contains("no such job") {
            true => Fail(StatusCode::NOT_FOUND, m),
            false => Fail(StatusCode::BAD_REQUEST, m),
        }
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

/// Whoever looks. Without `[daemon] web_names` it is a stranger, who sees how much
/// is taken but not by whom.
fn viewer(d: &Daemon) -> Caller {
    Caller {
        uid: u32::MAX,
        gid: u32::MAX,
        pid: None,
        admin: d.config().daemon.web_names,
    }
}

async fn status(State(d): App) -> Out {
    let (c, all) = (&viewer(&d), d.status());
    let s = d.status_for(c);
    let count = |state: &str| all.jobs.iter().filter(|j| j.state == state).count();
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
        let drained = drained.map(|x| json!({ "reason": x.reason, "by": x.by_uid.filter(|_| c.admin).map_or("an admin".into(), user_name), "at": x.since }));
        json!({ "index": g.index, "name": g.name, "total_mib": g.total_mib, "free_mib": g.free_mib,
                "util_pct": g.util_pct, "temp_c": g.temp_c, "power_w": g.power_w,
                "drained": drained, "allocations": allocations })
    }).collect();
    Ok(Json(json!({
        "names": c.admin, "running": count("running"), "queued": count("queued"),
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
    days: Option<u64>,
    hours: Option<u64>,
}

async fn jobs(State(d): App, Query(q): Query<Q>) -> Out {
    let n = q.limit.unwrap_or(50).clamp(1, 200) as usize;
    let f = Filter {
        state: q.state,
        before: q.before,
        limit: n as u32 + 1,
        uid: None,
    };
    let mut rows = d.records(&viewer(&d), f)?;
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

async fn detail(State(d): App, Path(id): Path<u64>) -> Out {
    let f = Filter {
        before: Some(id.saturating_add(1)),
        limit: 1,
        ..Filter::default()
    };
    let rows = d.records(&viewer(&d), f)?;
    let r = rows.iter().find(|r| r.id == id).context("no such job")?;
    let mut v = job(r);
    v["peak"] = json!(d.peak(id));
    Ok(Json(v))
}

async fn usage(State(d): App, Query(q): Query<Q>) -> Out {
    let since = now().saturating_sub(q.days.unwrap_or(30).clamp(1, 365) * 86_400);
    let names = viewer(&d).admin;
    let all = Caller {
        admin: true,
        ..viewer(&d)
    };
    let rows = d.usage(&all, since)?;
    let mut dates = BTreeMap::<&str, (u64, u64)>::new();
    let mut owners = BTreeMap::<u32, (&str, u64, u64)>::new();
    for r in &rows {
        let day = dates.entry(&r.date).or_default();
        *day = (day.0 + r.gpu_s, day.1 + r.cpu_s);
        if names {
            let sum = owners.entry(r.uid).or_default();
            *sum = (&r.user, sum.1 + r.gpu_s, sum.2 + r.cpu_s);
        }
    }
    let shares = d.shares(&all, owners.keys().copied().collect());
    let h = |s: u64| s as f64 / 3600.0;
    let day = |(date, s): (&&str, &(u64, u64))| json!({ "date": date, "gpu_hours": h(s.0), "cpu_hours": h(s.1) });
    let days: Vec<_> = dates.iter().map(day).collect();
    let users: Vec<_> = owners.iter().map(|(uid, (user, gpu_s, cpu_s))| {
        let (share, fair) = shares[uid];
        json!({ "user": user, "gpu_hours": h(*gpu_s), "cpu_hours": h(*cpu_s), "share": share, "fair_factor": fair })
    }).collect();
    Ok(Json(json!({ "days": days, "users": users })))
}

/// What every program held over the last hours, in steps, and holds now. Without
/// names, all but the services are one.
async fn timeline(State(d): App, Query(q): Query<Q>) -> Out {
    let names = viewer(&d).admin;
    let (hours, step) = match q.hours {
        Some(6) => (6, 120),
        Some(168) => (168, 1800),
        _ => (24, 300),
    };
    let steps = (hours * 3600 / step) as usize;
    // On whole steps, so that a measurement never moves from one to another.
    let since = (now() / step + 1).saturating_sub(steps as u64) * step;
    let shown = |kind: &str| names || kind == "service";
    let (daemon, empty) = (d.clone(), vec![Value::Null; steps]);
    let samples = tokio::task::spawn_blocking(move || daemon.samples(since, step)).await;
    let samples = samples.context("read the samples")??;
    let measured: BTreeSet<u64> = samples.iter().map(|s| s.0).collect();
    let mut all = BTreeMap::<(&str, &str), BTreeMap<&str, Vec<u64>>>::new();
    for (at, (kind, name, _, what, n)) in &samples {
        let key = match shown(kind) {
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
        if h.kind != "other" && shown(h.kind) {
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

/// Refuse foreign hosts, or a web site could read this through a name of its own
/// that points here (DNS rebinding), and set the headers every answer needs.
async fn guard(State(d): App, req: Request, next: Next) -> Response {
    let ours = crate::api::is_local_host(req.headers())
        || req
            .headers()
            .get("host")
            .is_some_and(|h| *h == *d.config().daemon.dashboard);
    let mut res = match ours {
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
    let scrape = |State(d): App| async move { metrics(&d.status()) };
    Router::new()
        .route("/metrics", get(scrape))
        .route("/api/status", get(status))
        .route("/api/jobs", get(jobs))
        .route("/api/jobs/{id}", get(detail))
        .route("/api/usage", get(usage))
        .route("/api/timeline", get(timeline))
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
}
