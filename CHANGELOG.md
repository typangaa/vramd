# Changelog

## 2.0.0 (not yet released)

Read [Upgrading from 1.x](site/src/content/docs/upgrade-from-1x.md) first.

Databases of development builds of 2.0 are not read: end all jobs with that
build, then remove `vramd.db` (with `-wal` and `-shm`) and the job logs
(`~/.local/state/vramd/jobs/`, or `/var/log/vramd/` in multi-user mode).

### Added

- Multi-user (system) mode: one unprivileged daemon and a small root helper run
  each user's jobs as that user; users see only their own jobs; `admin_group`.
  `vramd doctor` checks an installation. Optional device enforcement
  (`--enforce-devices`, off by default).
- Per-user limits and card-hour quotas (`[limits]`), time limits (`--time`,
  state `timeout`), fair share, `vramd why`, `vramd usage`.
- `submit --after` and `--array`; `vramd drain` and `undrain`; `drain --preempt`
  also stops the card's LLM servers and preemptible jobs.
- `vramd admin reload` (`systemctl reload vramd`) applies a changed configuration
  without a restart.
- `vramd wait ID`: block until a job, or its `--array`, ends; exits as it did.
- A job using clearly more VRAM than it declared says so in `status` and the web
  interface (a warning only).
- `run --grace` and `submit --grace`: how long one job has between SIGTERM and
  SIGKILL, up to `[limits] max_grace` (10 minutes by default, at most 1 hour).
- `vramd cancel --array` cancels a whole job array.
- A Claude Code plugin, in the package and in this repository: the skill, and a
  hook that gives each shell command a unit of its own, so that systemd-oomd does
  not kill the whole terminal. Off until a user installs it.
- LLM servers: `remote_listen` is a second address for clients on other machines
  that always needs a key, while `listen` on loopback can do without.
- `vramd park` and `unpark` keep a queued job from starting, `vramd edit` changes
  what it asks for, its time limit or priority, without losing its place; for one
  job or a whole array.
- Elastic LLM servers (`min_vram`, `resize`, `restore`), on one or more cards:
  shrunk for a job instead of stopped.
- Limits of the LLM gate against clients without a key or that stop reading: 256
  connections for each address, 128 for one other machine, 30 seconds to
  send the head of a request, and 5 minutes for one that takes nothing.
- The configuration is refused where it would silently do something else: a card
  named twice, a path in `block_paths` that no request can match, `grace_s` above
  an hour, an unknown key in a service's `command`, addresses that clash, a backend
  that is vramd itself, a time of 0 or one too long. `check-config` also needs the
  file and the keys it names. `doctor` also looks at the directories of the
  configuration, at who can read `backend_key_file`, and fails when the daemon does
  not answer.
- `/metrics` counts ended jobs and the gate's answers, and has `vramd_error`.
- The daemon reports that it is ready once it has read the cards.
- Release files carry a GitHub attestation and a list of dependencies (SBOM).
- In system mode vramd may listen on ports below 1024.
- No job is given cards while device enforcement cannot set access to them.
- In system mode a unit that some user gives the name of an LLM service no longer
  counts as that service.
- The web interface names the 20 largest programs outside vramd, with the VRAM of
  desktop programs too, and shows the RAM and CPU of LLM servers in system mode.
- A batch job shrinks an elastic LLM server between two requests; it need not
  wait until the server is idle. `block_paths` keeps clients from some routes.
- A batch job no longer stops an elastic LLM server when it would fit beside it
  once other jobs have ended; it waits for those.
- `vramd status`, `status --json` and the web interface warn of programs that
  use a card outside vramd.
- LLM gate keys (`auth`, `vramd key`), a cap of 8 requests per user and service,
  `backend_key_file`, `response_timeout_s` (`504`).
- Web interface at `http://127.0.0.1:8787`: no login, for it only shows;
  `web_names = false` leaves out jobs, users and programs. It also holds the
  documentation of the installed version, readable without a login.
- A timeline of what each program held (VRAM, RAM, CPU), measured once a minute
  and kept for a week, and the peak use of each job: in the web interface and
  `GET /api/timeline`. It covers jobs, LLM servers and, for admins, programs
  that vramd did not start, by the name of their file only.
- Documentation site, built from the same pages as the web interface.
- `vramd history` and `vramd admin backup`; `history_days`, `max_log`.
- The expected start of a queued job (`vramd why`, `status --json`, web), where
  the jobs in its way have time limits.
- GPU temperature and power draw in `status --json`, `/metrics` and the web
  interface.
- The daemon ends within 5 seconds of being told to, even if a read of the
  machine's state hangs.
- systemd watchdog: the units are `Type=notify`, and a daemon whose scheduling
  loop stops is restarted.
- Debian package (`scripts/build-deb.sh`, attached to releases).

### Changed

- Jobs are stored in SQLite. `jobs.json` and `last_id` are renamed to `*.v1`;
  vramd refuses to start while `jobs.json` holds unfinished jobs.
- The read-only HTML dashboard and its `/v1/status` on TCP are removed.
  `/metrics` stays, for loopback hosts.
- A request that can never fit is refused at once (exit 2); sizes and counts of 0
  are refused.
- A `run` or `hold` with a command is `done` only if the command exits 0. Upgrade
  clients with the daemon.
- A job whose client leaves before it starts is `failed`; a preempted `submit`
  job is `failed` even if it exits 0; a cancelled one is `cancelled` in
  `history` and `failed` in `status`.
- `run` and `hold` outlive a daemon restart; clients reconnect.
- A start command of a `command` service runs in its own systemd scope.
- `--ram` and `--cpus` left out of `run` or `submit` come from the `[defaults]`
  of the daemon's configuration; the client no longer reads one for them.
- `GET` and `HEAD` requests to an LLM gate no longer count as use of the server
  for `idle_yield_s`.
- Piping any command into `head` ends quietly.
- SIGHUP reloads the configuration; it used to end the daemon, as closing the
  terminal it runs in did.

### Fixed

- Huge sizes no longer overflow the scheduler.
- A job that fails at once keeps its exit code in multi-user mode; it could be
  reported as `could not start`.
- One unreadable card, or a failing `nvidia-smi` or `systemctl`, no longer stops
  CPU-only grants, reaping or SIGKILL after grace.
- A second daemon on the same state directory is refused.
- A job queued for another card no longer keeps a resident server stopped.
- A hanging stop command cannot wedge a server.
- A server still loading when vramd restarts is not started again.
- A reboot no longer marks `--requeue` jobs as failed, and queued jobs are not
  started while the machine goes down.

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
