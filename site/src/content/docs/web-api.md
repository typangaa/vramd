---
title: Web API
description: HTTP API reference for vramd's web interface and Prometheus metrics endpoint.
---

Implemented by [`src/web.rs`](https://github.com/typangaa/vramd/blob/main/src/web.rs).

## Conventions and security

- Bodies are JSON. Sizes are in MiB. Times are Unix seconds.
- Errors from the daemon are `{"error": "text"}` with status `400` or `404`.
- All requests are `GET`; there is no login and nothing to change. Requests that fail to parse (for example `state=bogus`) return `400` with a plain-text body.
- There are no cookies and no CORS headers, so other sites cannot read responses.
- Only loopback host names (`127.0.0.1`, `localhost`, `[::1]`) and the configured `dashboard` address are accepted. Foreign `Host` headers receive `403`.
- Responses include `Content-Security-Policy: default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`.
- `GET /favicon.ico` returns `204`.
- With `[daemon] web_names = false`, allocations have `job_id`, `user` and `label` set to `null`, job lists are empty, every job id returns `404`, and programs are summed as `other`.
- Unknown job ids return `404`.

## Endpoints

### `GET /api/status`

Current machine, GPU, job occupancy and LLM service status.

```json
{
  "names": true,
  "running": 1,
  "queued": 0,
  "version": "2.0.0",
  "error": null,
  "cpus": 48,
  "cpus_reserved": 6,
  "ram_total_mib": 257559,
  "ram_available_mib": 187520,
  "gpus": [
    {
      "index": 0,
      "name": "NVIDIA GeForce RTX 4090",
      "total_mib": 24084,
      "free_mib": 603,
      "util_pct": 0,
      "temp_c": 62,
      "power_w": 285,
      "drained": null,
      "allocations": [
        {"job_id": "12", "user": "alice", "label": "render-a", "vram_mib": 18432}
      ]
    },
    {
      "index": 1,
      "name": "NVIDIA GeForce RTX 4090",
      "total_mib": 24067,
      "free_mib": 22609,
      "util_pct": 4,
      "temp_c": null,
      "power_w": null,
      "drained": {"reason": "fan", "by": "root", "at": 1796990000},
      "allocations": []
    }
  ],
  "services": [
    {
      "name": "llm",
      "state": "running",
      "gpus": [0],
      "vram_mib": 20480,
      "current_mib": 7168,
      "in_flight": 1,
      "waiting": 0,
      "listen": "127.0.0.1:8090",
      "detail": ""
    }
  ],
  "outside": [
    {"gpu": 1, "used_mib": 5120, "name": "blender", "pid": 4242}
  ]
}
```

- `names` is `web_names`. `running` and `queued` count all jobs in that state.
- `outside` lists programs with more than 512 MiB of a card that vramd did not give them. `name` and `pid` are `null` without `web_names`.
- `temp_c` (degrees Celsius) and `power_w` (watts) are `null` when the card or driver does not report them.
- In `allocations`, a job given whole cards has `vram_mib` set to `0`.
- Service `state` values: `stopped`, `starting`, `running`, `draining`, `resizing`, `stopping`, `unavailable`.
- `vram_mib` is what the service is configured to use per card; `current_mib` is what it holds now on the card where that is most (lower while an elastic service is shrunk, and `0` when stopped).
- `detail` for services is `""` without `web_names`.

### `GET /api/jobs?state=&before=<id>&limit=50`

List jobs, newest first. `limit` defaults to `50` and is clamped to `1..=200`.

```json
{
  "jobs": [
    {
      "id": "12",
      "user": "alice",
      "name": "render-a",
      "kind": "submit",
      "class": "batch",
      "state": "running",
      "gpus": [0],
      "vram_mib": 18432,
      "ram_mib": 8192,
      "cpus": 4,
      "priority": 0,
      "parked": false,
      "uses_gpu": true,
      "detail": "",
      "submitted_at": 1796990000,
      "started_at": 1796990010,
      "ended_at": null,
      "time_limit_s": 14400,
      "estimated_start_at": null,
      "array_id": null,
      "peak": {"peak_vram_mib": 17920, "peak_ram_mib": 6100, "cpu_ms": 5400000}
    }
  ],
  "next_before": null
}
```

- `id` is a string of digits. Array tasks also have plain numeric ids (for example `"12"`), not `"12_7"`.
- `user` is the owner's user name.
- `array_id` is the id of the array's first task (a string), or `null`.
- `kind`: `run`, `submit`, `hold`.
- `peak`: the most the job was seen to hold at once (VRAM over all its cards) and its CPU time so far, or `null` if it has not run or ran before vramd recorded this. Where no systemd unit is used, RAM and CPU are `0`.
- `class`: `interactive`, `batch`.
- `state`: `queued`, `running`, `stopping`, `done`, `failed`, `cancelled`, `timeout`.
- `vram_mib` is `0` for jobs given whole cards.
- `parked`: a queued job that is kept from starting. `priority`: its order within its class. `uses_gpu`: whether it asked for cards.
- `detail`: why a job waits (`waiting for GPU memory`, `quota: max_gpus`, `dependency`) or how it ended (`exit 3`). A running job has none unless it holds clearly more VRAM than declared (`using 14200 MiB of 8192 MiB declared`).
- `estimated_start_at` (Unix seconds) is set only for a queued job whose start can be foreseen (everything it waits for has a time limit). It is `null` otherwise (no limit, drained card, dependency, quota, array limit).

### `GET /api/jobs/{id}`

Takes a numeric job id. Returns one job object as above. Commands, directories and logs are not available here: use `vramd logs ID`.

### `GET /api/timeline?hours=24`

What each program held over the last `6`, `24` (default) or `168` hours, and holds now. Measured once a minute, averaged over steps of 2, 5 or 30 minutes.

```json
{
  "since": 1796990100,
  "step": 300,
  "steps": 288,
  "programs": [
    {"kind": "job", "name": "render-a", "vram_mib": {"0": [null, 0, 17900]}, "ram_mib": [null, 0, 6100], "cpu_milli": [null, 0, 2400]}
  ],
  "measured_at": 1797076400,
  "now": [
    {"kind": "job", "name": "render-a", "job": {"id": "12"}, "vram_mib": {"0": 17920}, "ram_mib": 6100, "cpu_milli": 2400}
  ]
}
```

- Each list has `steps` values; the first starts at `since`. `null` means that nothing was measured then, for example while vramd was stopped.
- `kind`: `job` (jobs of one name are one program), `service` (an LLM server that is a systemd unit), `outside` (a program that vramd did not start, by the name of its file) or `other` (the rest, including shared memory and the system's own).
- `vram_mib` is keyed by card. `cpu_milli` is in thousandths of a core.
- In `now`, `job` is a job object as in the list above without `peak`, or `null` for other kinds.
- Without `web_names`: the services, and everything else summed as `other`.

### `GET /api/usage?days=30`

Aggregated GPU-hours and CPU-hours. `days` defaults to `30` and is clamped to `1..=365`. Dates are UTC days.

```json
{
  "days": [{"date": "2026-12-23", "gpu_hours": 5.5, "cpu_hours": 40.0}],
  "users": [{"user": "alice", "gpu_hours": 12.5, "cpu_hours": 90.0, "share": 1, "fair_factor": 0.62}]
}
```

- `users` includes users with usage in the requested window. It is empty without `web_names`.
- `share` is the configured fair-share weight.
- `fair_factor` is the factor `vramd why` uses (usage decayed with a 7-day half-life, regardless of `days`).

### `GET /metrics`

Prometheus text exposition format with machine totals (no user or job names).
Worth an alert:

- `vramd_error` is 1 while `vramd status` shows an error: a full disk, a port held
  by another program, the driver or the helper not answering.
- `vramd_service_answers_total{service,code}` counts what the gate answered: `401`
  a wrong key, `429` too many requests of one user, `503` held for too long, `504`
  no answer from the server.
- `vramd_jobs_ended_total{state}` counts jobs that ended.
- `vramd_build_info{version}` names the running version.

The counters start at 0 when vramd does.
