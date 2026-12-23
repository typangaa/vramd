# Changelog

## Unreleased

### Added

- Debian package: `scripts/build-deb.sh` builds `vramd_<version>_<arch>.deb` with
  `dpkg-deb` (system-mode units, `vramd` user, `/etc/vramd/config.toml`).
  Upgrades keep the job store; `purge` deletes data, config and the user. VM
  tests in `tests/vm/deb/`.
- LLM gate keys: `auth = "none" | "key"` per service (default `key` in system
  mode), `vramd key new|list|revoke`, keys stored only as SHA-256, `401` without
  a valid key, the header is stripped; `backend_key_file`;
  a per-user cap of 8 held or in-flight requests with `429`.
- `[[service]]` works in system mode: `control = { systemd = "x.service", user =
  "alice" }`. Command controls are refused there.
- Web interface: `vramd web` prints a one-time login link (5 minutes, works
  once); the page trades it for a 12-hour bearer token held in the daemon's
  memory. `/api/...` applies the same per-user authorization as the unix
  socket (cancel, logs, usage; admins: all jobs, drain, resume). No cookies, a
  strict CSP, foreign `Host` headers refused. The React page in `web/dist` is
  embedded in the binary. `[daemon] public_url`: a non-loopback `dashboard`
  address without it is a config error.
- Removed the read-only HTML dashboard and its unauthenticated `/v1/status` on
  the TCP port; `/metrics` stays (loopback hosts only).

- Jobs are stored in SQLite (`vramd.db` in the state directory). A submission is
  acknowledged only once it is on disk. If the database cannot be written (full
  disk), new jobs are refused and nothing is started, running jobs are still
  reaped and killed, `status` shows the error, and vramd recovers by itself.
- `vramd history` (`--state`, `--before`, `--limit`, `--json`) and
  `vramd admin backup FILE`.
- `[daemon] history_days` (default 30, 0 for ever): older jobs and their logs
  are deleted.
- `vramd doctor`: read-only checks of an installation.
- Root helper: optional host-wide device enforcement (`--enforce-devices`,
  `--always USER`, off by default) through ACLs on the NVIDIA device nodes. In
  system mode the daemon tells it who holds which card (before a start, after
  a lease ends, and every 5 s).

- Per-user limits: `[limits]` with group and user overrides (cards, CPUs, RAM,
  running and queued jobs, time limits, card-hours). `--time` for
  `run`, `submit` and (`--time`) `hold`; a job past its limit is stopped and ends
  as `timeout`. At most 1000 unfinished jobs per user.
- Fair share: waiting jobs of users who used less recently go first.
  `vramd why ID` and `vramd usage` (`GET /v1/jobs/{id}/why`, `GET /v1/usage`),
  both limited to your own jobs unless you are an admin.
- `vramd submit --after ok:ID,any:ID` and `--array A-B%LIMIT` (tasks get
  `VRAMD_ARRAY_INDEX`/`VRAMD_ARRAY_ID`); jobs that can never start fail with
  `never runs`. `vramd drain CARD`, `vramd undrain CARD` (admin): a drained card
  gets no new work, also after a restart.

### Changed

- `jobs.json` and `last_id` are no longer used. vramd refuses to start while
  `jobs.json` holds unfinished jobs: let the old version finish them or cancel
  them first. Otherwise both files are renamed to `*.v1`, ids continue, and the
  old jobs and their logs are not shown or pruned.
- A grace period running over a restart is no longer started again.
- A request that can never fit (VRAM, cards, RAM, CPUs) is refused at once, exit
  2. A queued job that stops fitting fails after 10 seconds.
- `--vram 0`, `--ram 0`, `--cpus 0` and absurdly large values are refused, also
  by the daemon. `[defaults] ram`/`cpus` and a service's `vram` must be above 0.
- A `run` or `hold` with a command is `done` only if the command exits 0.
  Upgrade clients with the daemon: an older client reports no exit code, so its
  jobs end as `failed`.
- A job whose client leaves before it starts is `failed`, not `done`.
- A cancelled or preempted `submit` job is `failed` even if it exits 0.
- `run` and `hold` leases outlive a daemon restart; clients reconnect.
- Services have `response_timeout_s` (default 600): the gate answers `504` when
  no response headers arrive, and `502` when it cannot connect within 10 s.
- A start command of a `command` service runs in its own systemd scope, so
  restarting vramd leaves the server running.

### Fixed

- Huge sizes no longer overflow the scheduler; release builds check overflow.
- One unreadable card, or a failing `nvidia-smi` or `systemctl`, no longer stops
  CPU-only grants, reaping or SIGKILL after grace.
- A second daemon on the same state directory is refused.
- A job queued for another card no longer keeps a resident server stopped.
- A hanging stop command cannot wedge a server: each try is bounded by
  `start_timeout_s`, three tries, the error shown in `status`.
- A server still loading when vramd restarts keeps its cards and is not started
  again.
- A reboot no longer marks `--requeue` jobs as failed, and jobs still queued are
  not started (and failed) while the machine goes down.
- History keeps the jobs that ended last, not those with the highest ids.
- Elastic servers: a shrink that lands above what the job needs stops the
  server instead of looping; a resize waits for requests to finish within
  `max_hold_s` (growing back only when none are in flight); `status` and the
  health check say `resizing`; a server that restarts at full size beside a job
  and cannot be shrunk again is stopped; a restart not caused by vramd forgets
  the shrink; failing restores back off; the gate refuses the hook paths;
  unknown keys in a hook are an error.
- System mode: a job over `max_log` is killed at once; a unit of the same name
  in a user manager no longer counts as a job's VRAM or as an adopted client;
  user names are looked up outside the lock and cached; a scope that may hold a
  foreign process stays untouched across helper restarts and is retried every
  minute at most; jobs get the submitter's primary group; pruning goes through
  `reaping`, 20 jobs per tick, submitted jobs only; a requeued job whose start
  was lost in a crash is queued again, not failed as `killed`.

## 1.0.0

First release.

- Queue for GPU jobs with VRAM, CPU and RAM admission and cgroup limits:
  `run`, `submit`, `hold`, `status`, `logs`, `cancel`.
- HTTP gate in front of LLM servers: drain, stop, run the job, start again.
- Priority classes, preemption with requeue, multi-card jobs.
- Read-only dashboard and Prometheus metrics.

Tested on one machine with two RTX 4090s. In that test, with Qwen4-35B behind
the gate: a request sent during an 8 GiB, 30 second job was answered after
41 s, and the server was back 20 s after a `hold` ended.
