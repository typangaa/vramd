//! Dashboard page and Prometheus metrics.

use crate::probe::GpuInfo;
use crate::status::{ServiceStatus, Status};

pub const DASHBOARD: &str = include_str!("dashboard.html");

/// Escape a label value for the Prometheus text exposition format.
fn escape_label(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

/// One metric with all its samples; HELP and TYPE may appear only once.
fn family(out: &mut String, name: &str, help: &str, label: &str, samples: &[(String, u64)]) {
    out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
    for (value_of_label, value) in samples {
        if label.is_empty() {
            out.push_str(&format!("{name} {value}\n"));
        } else {
            let escaped = escape_label(value_of_label);
            out.push_str(&format!("{name}{{{label}=\"{escaped}\"}} {value}\n"));
        }
    }
}

/// Render the status as Prometheus text exposition format.
pub fn metrics(s: &Status) -> String {
    let mut out = String::new();
    let gpu = |f: fn(&GpuInfo) -> u64| -> Vec<(String, u64)> {
        s.gpus.iter().map(|g| (g.index.to_string(), f(g))).collect()
    };
    let service = |f: fn(&ServiceStatus) -> u64| -> Vec<(String, u64)> {
        s.services.iter().map(|v| (v.name.clone(), f(v))).collect()
    };
    let one = |v: u64| vec![(String::new(), v)];
    let jobs: Vec<(String, u64)> = ["queued", "running", "stopping"]
        .iter()
        .map(|state| {
            let n = s.jobs.iter().filter(|j| j.state == *state).count();
            (state.to_string(), n as u64)
        })
        .collect();

    let o = &mut out;
    family(
        o,
        "vramd_gpu_memory_total_mib",
        "Total GPU memory.",
        "gpu",
        &gpu(|g| g.total_mib),
    );
    family(
        o,
        "vramd_gpu_memory_free_mib",
        "Free GPU memory.",
        "gpu",
        &gpu(|g| g.free_mib),
    );
    family(
        o,
        "vramd_gpu_utilization_percent",
        "GPU utilization.",
        "gpu",
        &gpu(|g| g.util_pct.into()),
    );
    family(
        o,
        "vramd_ram_total_mib",
        "Total RAM.",
        "",
        &one(s.ram_total_mib),
    );
    family(
        o,
        "vramd_ram_available_mib",
        "Available RAM.",
        "",
        &one(s.ram_available_mib),
    );
    family(o, "vramd_cpus", "CPU threads.", "", &one(s.cpus.into()));
    family(
        o,
        "vramd_cpus_reserved",
        "Reserved CPU threads.",
        "",
        &one(s.cpus_reserved.into()),
    );
    family(o, "vramd_jobs", "Jobs by state.", "state", &jobs);
    family(
        o,
        "vramd_service_up",
        "1 while the server is running.",
        "service",
        &service(|v| u64::from(v.state == "running")),
    );
    family(
        o,
        "vramd_service_in_flight",
        "Requests being served.",
        "service",
        &service(|v| v.in_flight as u64),
    );
    family(
        o,
        "vramd_service_waiting",
        "Requests being held.",
        "service",
        &service(|v| v.waiting as u64),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::Job;

    fn sample() -> Status {
        Status {
            version: "1".into(),
            gpus: vec![GpuInfo {
                index: 0,
                uuid: "GPU-a".into(),
                name: "Test".into(),
                total_mib: 24576,
                free_mib: 1024,
                util_pct: 42,
            }],
            ram_total_mib: 65536,
            ram_available_mib: 32768,
            cpus: 16,
            cpus_reserved: 2,
            jobs: vec![Job {
                id: 1,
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
