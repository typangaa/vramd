---
title: Web API
description: HTTP API reference for vramd's web interface and Prometheus metrics endpoint.
---

Implemented by [`src/web.rs`](https://github.com/typangaa/vramd/blob/main/src/web.rs).

## Conventions and security

- Bodies are JSON. Sizes are in MiB. Times are Unix seconds.
- Errors from the daemon are `{"error": "text"}` with status `400`, `401`, `403`, `404` or `409`.
- Requests that fail to parse (for example `state=bogus` or invalid content type) return `400` or `415` with a plain-text body.
- There are no cookies and no CORS headers. No `Origin` check is used because browsers send nothing automatically and other sites cannot read responses or send the bearer token.
- Only loopback host names (`127.0.0.1`, `localhost`, `[::1]`), the configured `dashboard` host (when not `0.0.0.0` or `[::]`), and the `public_url` host are accepted. Foreign `Host` headers receive `403`.
- Responses include `Content-Security-Policy: default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`.
- `GET /favicon.ico` returns `204`.
- A non-admin sees only their own jobs. In `GET /api/status`, other users' allocations have `job_id`, `user` and `label` set to `null`. Acting on or reading another user's job returns `404`.
- Unknown job ids and unknown GPU cards return `404`.

## Authentication

A login code is created on the daemon's Unix control socket by `POST /v1/web/code` (what `vramd web` runs). It is valid for 5 minutes and can be used once.

Exchanging the code returns a 12-hour bearer token. Send it as `Authorization: Bearer <token>`. Codes and tokens are stored in memory only, keyed by their SHA-256 hash; a daemon restart logs everyone out.

## Endpoints

### `POST /api/session`

Exchange a one-time login code for a session token. Request body: `{"code": "..."}`.

```json
{"token": "...", "user": "alice", "uid": 1000, "admin": false, "expires_at": 1797000000}
```

A wrong, used or expired code returns `401`.

### `GET /api/session`

Returns the current session object with `"token": null`. Requires a valid bearer token (`401` otherwise).

### `DELETE /api/session`

Logs out by deleting the current session and returns `{}`. Requires a valid bearer token.

### `GET /api/status`

Current machine, GPU, job occupancy and LLM service status.

```json
{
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

- `outside` lists programs with more than 512 MiB of a card that vramd did not give them. `name` and `pid` are `null` for another user's program, except for admins.
- `temp_c` (degrees Celsius) and `power_w` (watts) are `null` when the card or driver does not report them.
- In `allocations`, a job given whole cards has `vram_mib` set to `0`.
- Service `state` values: `stopped`, `starting`, `running`, `draining`, `resizing`, `stopping`, `unavailable`.
- `vram_mib` is what the service is configured to use per card; `current_mib` is what it holds now on the card where that is most (lower while an elastic service is shrunk, and `0` when stopped).
- `detail` for services is populated only for admins; non-admins receive `""`.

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

Takes a numeric job id. Returns one job object plus `"cmd": ["python", "x.py"]` and `"cwd": "/home/alice"`. Returns `404` for unknown ids or another user's job.

### `POST /api/jobs/{id}/cancel?array=true`

Cancels job `{id}` and returns `{}`. Returns `409` if the job has already ended and `404` for unknown ids or another user's job.

With `array=true` (optional), cancels every unfinished task of the array that `{id}` leads or belongs to; returns `400` if `{id}` is not part of an array.

### `POST /api/jobs/{id}/edit?array=true`

Changes queued job `{id}` and returns `{}`. The body names what to change; what is left out stays:

```json
{"parked": true, "gpus": {"any": 1}, "vram_mib": 12288, "ram_mib": 32768, "cpus": 8, "time_s": 10800, "priority": -1}
```

- `parked`: `true` keeps it from starting, `false` lets it go (`403` if an admin parked it and you are none).
- `gpus`: `{"any": 2}`, `{"pinned": [0, 1]}` or `"none"`. `vram_mib` is per card; `0` asks for whole cards.
- Returns `400` with the reason for what the machine or the owner's limits do not allow, `409` if the job has started or ended, `404` for unknown ids or another user's job.

With `array=true` (optional), changes every queued task of its array, or none if one is refused.

### `GET /api/jobs/{id}/log?offset=<bytes>`

Returns a piece of a submitted job's log, cut on a UTF-8 character boundary.

```json
{"data": "frame 1\nframe 2\n", "next_offset": 16, "eof": false}
```

- Without `offset`, returns the last 64 KiB starting on a character boundary.
- A job that has not started returns `{"data": "", "next_offset": 0, "eof": false}`.
- Jobs that are not `submit` have no log and return `400`.
- Unknown ids and other users' jobs return `404`.
- Poll with `next_offset` until `eof` is `true`.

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
- A non-admin gets their own jobs, the services, and everything else summed as `other`.

### `GET /api/usage?days=30`

Aggregated GPU-hours and CPU-hours. `days` defaults to `30` and is clamped to `1..=365`. Dates are UTC days.

```json
{
  "days": [{"date": "2026-12-23", "gpu_hours": 5.5, "cpu_hours": 40.0}],
  "users": [{"user": "alice", "gpu_hours": 12.5, "cpu_hours": 90.0, "share": 1, "fair_factor": 0.62}]
}
```

- `users` includes users with usage in the requested window. A non-admin gets only their own entry.
- `share` is the configured fair-share weight.
- `fair_factor` is the factor `vramd why` uses (usage decayed with a 7-day half-life, regardless of `days`).

### `POST /api/gpus/{gpu}/drain`

Admin only (`403` otherwise; `404` if `{gpu}` does not match a card). Request body: `{"reason": "fan", "preempt": false}`.

Running jobs are not stopped unless `"preempt": true`: then LLM servers on the card are stopped once their requests finish and preemptible jobs are told to leave (`--requeue` ones queue again).

- Without `preempt`: returns `{}`.
- With `"preempt": true`: returns `{"left": [{"id": "123", "user": "alice", "name": "train"}]}` naming jobs left to finish.
- An empty `reason` keeps the reason of an earlier drain.

### `POST /api/gpus/{gpu}/resume`

Admin only. Resumes scheduling on `{gpu}` and returns `{}`.

### `GET /metrics`

Prometheus text exposition format with machine totals (no user or job names). Needs no login, but answers only to a loopback `Host` (`403` otherwise).
