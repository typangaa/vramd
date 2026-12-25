# vramd web API and UI brief (2.0, draft contract)

Status: implemented by `src/web.rs`. If a shape has to change, change this file in the same pull request and say why.

Where the daemon differs from the draft below:
- Array tasks have plain numeric ids (`"12"`), not `"12_7"`; `GET /api/jobs/{id}` takes that number.
- `estimated_start_at` (Unix seconds) is set only for a queued job whose start can be foreseen: everything it
  waits for has a time limit. It is `null` otherwise (no limit, drained card, dependency, quota, array limit). A job's `user` is its owner's name.
- A `GET .../log` without `offset` returns the last 64 KiB, starting on a character boundary. A job that has not started has `{"data": "", "next_offset": 0, "eof": false}`.
- Users are those with usage in the window. `share` is the configured weight; `fair_factor` is the one `vramd why`
  uses (usage decayed with a 7-day half-life, whatever `days` says).
- Jobs that are not `submit` have no log (400). Unknown ids and other users' jobs are 404; a bad code is 401.
  A request that cannot be parsed (say `state=bogus`) gets 400 or 415 with a plain-text body.
- A job that was given whole cards has `vram_mib` 0.
- Usage dates are UTC days.
- No `Origin` check is needed: nothing is sent automatically (no cookies) and no CORS header is ever set, so another
  site can neither read an answer nor send the token. Foreign `Host` names get 403.
- The code is created by `POST /v1/web/code` on the unix socket (`vramd web`), valid 5 minutes.

## Deliverable

- Directory `web/`: React + Vite, plain JavaScript (no TypeScript). Runtime dependencies: `react`, `react-dom` only.
- `npm run dev` works with no backend (a mock of this API built into the dev server, not shipped in the build).
- `npm run build` writes `web/dist/` with fixed names: `index.html`, `assets/app.js`, `assets/app.css`.
  `web/dist/` is committed, so `cargo install` needs no Node. The daemon embeds those three files.
  It should answer `GET /favicon.ico` with 204: browsers ask for it, there is no icon among the three files, and a
  `data:` icon is blocked by the CSP, so a 404 would put an error in the console.
- No Rust changes. Serving and authentication are added by the backend milestone.
- Keep it small and readable; aim for under 1,200 lines in `web/src/`.

## Security rules

- Served with `Content-Security-Policy: default-src 'self'`: no inline scripts or styles (including `style=` props),
  no CDN, no web fonts, no external requests.
- Job names, commands, details and logs are untrusted: render as text only. No `dangerouslySetInnerHTML`.
- No cookies. The session token lives in `sessionStorage` and is sent as `Authorization: Bearer <token>`.
- Login: `vramd web` prints `http://127.0.0.1:8787/#code=...`. Read the code from `location.hash`, remove it with
  `history.replaceState`, exchange it once. Without a token or code, show "run `vramd web` to get a login link"
  and the docs.
- Any 401 drops the token and returns to that screen.
- There is no job submission in the web UI.

## Screens

1. **Overview**: each GPU (used and total VRAM, utilisation, temperature and power draw, what holds it, drained state and reason), RAM, CPUs,
   LLM services.
2. **Jobs**: list with state filter and paging; cancel (with confirm; one job or, from its detail, its whole array); detail with resources, times and the reason it
   waits or ended; live log tail.
3. **Usage**: GPU-hours and CPU-hours per day; for admins, per user with share and fair-share factor.
4. **Admin** (only when `admin` is true): drain (optionally stopping what may be stopped) and resume a GPU.

5. **Docs** (also without a session): `README.md`, `SECURITY.md`, `CHANGELOG.md` and `examples/vramd.toml`, turned into
   pages at build time by `web/build/docs.js`, and an interactive "How it works" (`web/src/scenarios.js`).

Must work in light and dark (`prefers-color-scheme`) and on a phone-width screen.

## Conventions

JSON bodies. Sizes in MiB. Times are Unix seconds. Errors: `{"error": "text"}` with 400, 401, 403, 404 or 409.
A non-admin sees only their own jobs; other users' allocations have `job_id`, `user` and `label` set to `null`.
A job that belongs to someone else returns 404.

## Endpoints

### `POST /api/session` `{"code": "..."}`
```json
{"token": "...", "user": "alice", "uid": 1000, "admin": false, "expires_at": 1797000000}
```
`GET /api/session` returns the same without `token`. `DELETE /api/session` logs out.

### `GET /api/status` (poll every 2 s while visible)
```json
{
  "version": "2.0.0",
  "error": null,
  "cpus": 48, "cpus_reserved": 6,
  "ram_total_mib": 257559, "ram_available_mib": 187520,
  "gpus": [
    {"index": 0, "name": "NVIDIA GeForce RTX 4090", "total_mib": 24084, "free_mib": 603, "util_pct": 0,
     "temp_c": 62, "power_w": 285, "drained": null,
     "allocations": [{"job_id": "12", "user": "alice", "label": "render-a", "vram_mib": 18432}]},
    {"index": 1, "name": "NVIDIA GeForce RTX 4090", "total_mib": 24067, "free_mib": 22609, "util_pct": 4,
     "temp_c": null, "power_w": null, "drained": {"reason": "fan", "by": "root", "at": 1796990000}, "allocations": []}
  ],
  "services": [
    {"name": "llm", "state": "running", "gpus": [0], "vram_mib": 20480, "current_mib": 7168, "in_flight": 1, "waiting": 0,
     "listen": "127.0.0.1:8090", "detail": ""}
  ]
}
```
`temp_c` (degrees Celsius) and `power_w` (watts) are `null` when the card or its driver does not report them.
Service states: `stopped`, `starting`, `running`, `draining`, `resizing`, `stopping`.
`vram_mib` is what the service is configured to use per card; `current_mib` is what it holds now on the card
where that is most, lower while an elastic service is shrunk and 0 when stopped.

### `GET /api/jobs?state=&before=<id>&limit=50` (newest first)
```json
{"jobs": [
  {"id": "12", "user": "alice", "name": "render-a", "kind": "submit", "class": "batch", "state": "running",
   "gpus": [0], "vram_mib": 18432, "ram_mib": 8192, "cpus": 4, "detail": "",
   "submitted_at": 1796990000, "started_at": 1796990010, "ended_at": null, "time_limit_s": 14400,
   "estimated_start_at": null, "array_id": null}
 ],
 "next_before": null}
```
- `id` is a string of digits.
- `array_id`: for a task of a job array, the id of its first task (a string); else `null`.
- `kind`: `run`, `submit`, `hold`. `class`: `interactive`, `batch`.
- `state`: `queued`, `running`, `stopping`, `done`, `failed`, `cancelled`, `timeout`.
- `detail`: why it waits (`waiting for GPU memory`, `quota: max_gpus`, `dependency`) or how it ended (`exit 3`). A running job has none unless it holds clearly more VRAM than declared (`using 14200 MiB of 8192 MiB declared`).

### `GET /api/jobs/{id}`
One job object, plus `"cmd": ["python", "x.py"]` and `"cwd": "/home/alice"`.

### `POST /api/jobs/{id}/cancel?array=true`
Returns `{}`; 409 if already ended. With `array=true` (optional), cancels every unfinished task of the array that
`id` leads or belongs to; 400 if `id` is not part of an array.

### `GET /api/jobs/{id}/log?offset=<bytes>`
```json
{"data": "frame 1\nframe 2\n", "next_offset": 16, "eof": false}
```
Without `offset`, returns the last 64 KiB. Poll with `next_offset` until `eof`. Keep a bounded buffer in the page.

### `GET /api/usage?days=30`
```json
{"days": [{"date": "2026-12-23", "gpu_hours": 5.5, "cpu_hours": 40.0}],
 "users": [{"user": "alice", "gpu_hours": 12.5, "cpu_hours": 90.0, "share": 1, "fair_factor": 0.62}]}
```
A non-admin gets only their own numbers.

### `POST /api/gpus/{index}/drain` `{"reason": "fan"}` and `POST /api/gpus/{index}/resume`
Admin only. Return `{}`. Running jobs are not stopped, unless the drain has `"preempt": true`: then the LLM servers on
the GPU are stopped once their requests are done and preemptible jobs are told to leave (`--requeue` ones queue again).
The answer names the jobs that stay: `{"left": [{"id": "123", "user": "alice", "name": "train"}]}`. An empty reason
keeps the one of an earlier drain.
