# vramd

A small GPU, CPU and RAM scheduler for one Linux machine. Its main trick: your
LLM server **gets out of the way** of renders and training, and comes back
afterwards, without its clients seeing more than a delay.

- One binary, no database. Rust, MIT, under 8,000 lines (CI checks).
- Admission by VRAM, CPU threads and RAM; limits enforced with cgroup v2.
- An HTTP gate in front of each LLM server: in-flight requests finish first,
  new ones are held while the server is away.
- Priorities: a person at the keyboard, then servers, then batch jobs.
- Web interface (log in with a one-time link) and Prometheus metrics.

## Requirements

Linux with a systemd user manager, and `nvidia-smi` for GPUs. NVIDIA only.

## Install

```sh
cargo install --git https://github.com/typangaa/vramd --locked --root ~/.local
# optional: run it as a service
cp packaging/vramd.service ~/.config/systemd/user/
systemctl --user enable --now vramd
```

## Use

```sh
vramd daemon                                        # or the service above
vramd run --vram 8G -- blender -b scene.blend -a    # wait, then run here
vramd submit --vram 20G --requeue -- python train.py
vramd hold --gpu 1 -- UnrealEditor                  # this card is mine
vramd status
vramd logs 12 -f
vramd cancel 12
vramd history --state failed                        # --before ID: next page
vramd admin backup vramd-backup.db
```

| Flag | Meaning | Default |
|---|---|---|
| `--vram 8G` | VRAM per card | whole card, alone |
| `--gpu 0,1` / `--gpus 2` / `--no-gpu` | which or how many cards | one card |
| `--cpus 8`, `--ram 32G` | reserved, and enforced except for `hold` | from `[defaults]` |
| `--class batch\|interactive` | priority class | `batch` |
| `--priority N` | order within a class; below 0 goes after the others | 0 |
| `--time 2h` | time limit (`hold` too): stopped, with grace, then `timeout` | `default_time` |
| `--preemptible` | may be stopped for a more important request | off |
| `--requeue` | `submit`: queue again after preemption | off |
| `--after ok:ID,any:ID` | `submit`: wait until those jobs succeeded (`ok`) or ended (`any`); `ok` on an array means every task; a job that can never start fails with `never runs` | |
| `--array 0-99%4` | `submit`: tasks A-B (or N for 0 to N-1), at most 4 at once; each gets `VRAMD_ARRAY_INDEX` and `VRAMD_ARRAY_ID` | |

Jobs get `CUDA_VISIBLE_DEVICES`, `VRAMD_GPUS` and `VRAMD_JOB_ID`.

A request that can never fit on this machine, headroom included, is refused with
exit code 2; sizes and counts of 0 are refused too. A job is `done` only if its
command exited 0; otherwise `vramd status` says `failed` and why.

## Limits

`[limits]` in the config sets what each user may do; `[limits.group.NAME]` and
`[limits.user.NAME]` override it per key (user first, then the first matching
group in file order). Keys: `max_gpus`, `max_cpus`, `max_ram`, `max_running`
(held at once; the rest wait), `max_queued`, `max_time`, `default_time`,
`max_hold`, `gpu_hours` per `window_days` (default 30), `interactive`, `share`.
A request above a limit it could never meet, a time limit above `max_time` or
too many queued jobs is refused. Nobody may have more than 1000 unfinished jobs.
Waiting jobs are ordered by class and priority, then by fair share: users who
used less lately (usage decays with a 7-day half-life, weighted by `share`) go
first, and long waits count a little. `vramd why ID` shows the score and what a
job waits for; `vramd usage [--days 30] [--user NAME] [--json]` shows GPU-hours
and CPU-hours per user (others' only for admins). `gpu_hours` counts whole cards
inside the window and holds back a user who has used them up. You can wait only for your own jobs, for at most 8 at a time. Admins can
`vramd drain CARD [--reason R]` a card (index or UUID): it gets no new work,
nothing running is stopped, and it stays drained over restarts; `vramd drain`
lists them and `vramd undrain CARD` ends it. Groups are read once per user until the daemon restarts. `history_days` must
exceed `window_days` when `gpu_hours` is used. Admins are limited too.

## Multi-user (preview)

**Preview: do not rely on it to keep users apart yet.** Device permissions are
not enforced on the host unless the helper runs with `--enforce-devices`, so a user can
still reach any card from outside a job.

In system mode one daemon serves every local user. It runs unprivileged as the
`vramd` user; `vramd helper`, the only part running as root, starts each job as
whoever submitted it. To install, as root:

```sh
install -m 755 vramd /usr/bin/vramd
install -m 644 packaging/system/vramd.sysusers /usr/lib/sysusers.d/vramd.conf && systemd-sysusers
install -m 644 packaging/system/*.service /etc/systemd/system/
install -d /etc/vramd    # optional config.toml
systemctl daemon-reload && systemctl enable --now vramd-helper vramd
```

On Debian and Ubuntu, build a package from a release binary instead, and
install it (it does all of the above, enables and starts both services, and
keeps `/etc/vramd/config.toml` and `/var/lib/vramd` across upgrades; `purge`
deletes them and the `vramd` user):

```sh
cargo build --release --locked
scripts/build-deb.sh                  # target/vramd_<version>_<arch>.deb
sudo apt install ./target/vramd_*.deb
```

The one switch is `vramd daemon --system` (set in `vramd.service`); without it
nothing changes. Commands use `/run/vramd/vramd.sock` whenever it exists
(`--socket` or `VRAMD_SOCKET` picks another).

- The kernel says who is asking (`SO_PEERCRED`). You see and act on your own
  jobs only. Others' running jobs show as occupancy (cards, VRAM, RAM, CPUs,
  state) without name, command, user or log, and acting on their id answers
  `no such job`. The web interface applies the same rules to your login.
- Admins are root and the members of `admin_group` (in `[daemon]`, none by
  default). Only they see everything, cancel others' jobs, use `--priority`
  above 0 and `admin backup`. Root and system accounts cannot submit jobs.
- A job runs with your uid, the primary group you submitted with and your other
  groups from the user database (all of them, even any you had dropped in the
  submitting shell or sandbox), your working directory and environment,
  with only its granted cards, and in `vramd-job-N.service`. `run` and `hold`
  move the client itself into `vramd-run-N.scope` first; a `hold` with a command
  is limited by `[defaults]`.
- Logs are kept in `/var/log/vramd` and read with `vramd logs`.
- Leases and jobs outlive restarts of the daemon and the helper. While the
  helper is down nothing starts, and `vramd status` says so.
- `[[service]]` (LLM servers) is not supported yet in system mode.
- `/proc` mounted with `hidepid=2` hides other users' processes from the daemon, so `run` and `hold` are refused.

## For agents

[`skills/vramd/SKILL.md`](skills/vramd/SKILL.md) tells a coding agent when to
go through vramd, which command to use and how to check the result. For Claude
Code, from a clone of this repository:

```sh
mkdir -p ~/.claude/skills
cp -r skills/vramd ~/.claude/skills/
```

Other agents: point them at that file from `AGENTS.md`.

## LLM servers

Run the server on one port, tell vramd, and point clients at vramd's port. See
[`examples/vramd.toml`](examples/vramd.toml).

Who gets a card:

| Holder | Gives way to interactive | to batch | to another server |
|---|---|---|---|
| `hold` | never | never | never |
| LLM server | after draining | when idle for `idle_yield_s` | when idle and that one has requests |
| batch job | only if `--preemptible` | never | never |

Draining lets in-flight requests finish, up to `drain_timeout_s`; after that
they are cut off.

While the server is away, requests wait up to `max_hold_s`, then get `503` with
`Retry-After`. A server that has not begun to answer after
`response_timeout_s` gives `504`; streaming answers are not cut off. A
`resident` server returns when no job is waiting for its cards;
others start on the first request. A server that stops answering is stopped and
started again.

A job without `--vram` needs an empty card (at most `[headroom] idle` in use),
whoever is using it. `hold` takes the card regardless.

### Elastic servers

With `min_vram`, `resize` and `restore` (see the example config), a server that
can change its VRAM while running (Strata's `POST /v1/vram`) is shrunk to make
room for a job instead of being stopped, under the same yield rules, and grown
back when nobody waits. Requests are held during a resize. vramd checks the
measured size; a server that refuses or does not get there is stopped instead.
It must be a systemd unit on one card. `vramd status` shows current/full size.

Sharing a card is not free: with a Strata server and a CUDA job both computing
on one RTX 4090, each ran at roughly half speed (decode about 138 to 52 tok/s,
matmul 109 to 50 per second).

## Web interface

`vramd web` prints a link such as `http://127.0.0.1:8787/#code=...` for you
alone. Open it within 5 minutes: the code works once and is traded for a
session token that lasts 12 hours (kept in the browser's `sessionStorage` and
in the daemon's memory only; a restart logs everyone out). There are no
cookies. You see and cancel your own jobs, read their logs and usage;
admins also see everyone's, and drain or resume a card. Jobs cannot be
submitted from the web. Every request goes through the same checks as the unix
socket, so another user's job answers `404`. The API is in
[docs/web-api.md](docs/web-api.md).

`[daemon] dashboard = "127.0.0.1:8787"` is the listen address (empty turns the
web interface and metrics off). Pages are served with a strict
`Content-Security-Policy` and requests for any other `Host` are refused. A
non-loopback address needs `public_url = "https://..."`, the address of a TLS
proxy in front; otherwise it is a config error. Over the network prefer
`ssh -L 8787:127.0.0.1:8787`. `/metrics` (machine totals, no names) answers on
loopback only.

## Limits

`[limits]` in the config sets what each user may do; `[limits.group.NAME]` and
`[limits.user.NAME]` override it per key (user first, then the first matching
group in file order). Keys: `max_gpus`, `max_cpus`, `max_ram`, `max_running`
(held at once; the rest wait), `max_queued`, `max_time`, `default_time`,
`max_hold`, `gpu_hours` per `window_days` (default 30), `interactive`, `share`.
A request above a limit it could never meet, a time limit above `max_time` or
too many queued jobs is refused. Nobody may have more than 1000 unfinished jobs.
Waiting jobs are ordered by class and priority, then by fair share: users who
used less lately (usage decays with a 7-day half-life, weighted by `share`) go
first, and long waits count a little. `vramd why ID` shows the score and what a
job waits for; `vramd usage [--days 30] [--user NAME] [--json]` shows GPU-hours
and CPU-hours per user (others' only for admins). `gpu_hours` counts whole cards
inside the window and holds back a user who has used them up. You can wait only for your own jobs, for at most 8 at a time. Admins can
`vramd drain CARD [--reason R]` a card (index or UUID): it gets no new work,
nothing running is stopped, and it stays drained over restarts; `vramd drain`
lists them and `vramd undrain CARD` ends it. Groups are read once per user until the daemon restarts. `history_days` must
exceed `window_days` when `gpu_hours` is used. Admins are limited too.

## Multi-user (preview)

**Preview: do not rely on it to keep users apart yet.** Device permissions are
not enforced on the host, so a user can still reach any card from outside a job.

In system mode one daemon serves every local user. It runs unprivileged as the
`vramd` user; `vramd helper`, the only part running as root, starts each job as
whoever submitted it. To install, as root:

```sh
install -m 755 vramd /usr/bin/vramd
install -m 644 packaging/system/vramd.sysusers /usr/lib/sysusers.d/vramd.conf && systemd-sysusers
install -m 644 packaging/system/*.service /etc/systemd/system/
install -d /etc/vramd    # optional config.toml
systemctl daemon-reload && systemctl enable --now vramd-helper vramd
```

The one switch is `vramd daemon --system` (set in `vramd.service`); without it
nothing changes. Commands use `/run/vramd/vramd.sock` whenever it exists
(`--socket` or `VRAMD_SOCKET` picks another).

- The kernel says who is asking (`SO_PEERCRED`). You see and act on your own
  jobs only. Others' running jobs show as occupancy (cards, VRAM, RAM, CPUs,
  state) without name, command, user or log, and acting on their id answers
  `no such job`. The web interface applies the same rules to your login.
- Admins are root and the members of `admin_group` (in `[daemon]`, none by
  default). Only they see everything, cancel others' jobs, use `--priority`
  above 0 and `admin backup`. Root and system accounts cannot submit jobs.
- A job runs with your uid, the primary group you submitted with and your other
  groups from the user database (all of them, even any you had dropped in the
  submitting shell or sandbox), your working directory and environment,
  with only its granted cards, and in `vramd-job-N.service`. `run` and `hold`
  move the client itself into `vramd-run-N.scope` first; a `hold` with a command
  is limited by `[defaults]`.
- Logs are kept in `/var/log/vramd` and read with `vramd logs`.
- Leases and jobs outlive restarts of the daemon and the helper. While the
  helper is down nothing starts, and `vramd status` says so.
- `[[service]]` (LLM servers) is not supported yet in system mode.
- `/proc` mounted with `hidepid=2` hides other users' processes from the daemon, so `run` and `hold` are refused.

## For agents

[`skills/vramd/SKILL.md`](skills/vramd/SKILL.md) tells a coding agent when to
go through vramd, which command to use and how to check the result. For Claude
Code, from a clone of this repository:

```sh
mkdir -p ~/.claude/skills
cp -r skills/vramd ~/.claude/skills/
```

Other agents: point them at that file from `AGENTS.md`.

## LLM servers

Run the server on one port, tell vramd, and point clients at vramd's port. See
[`examples/vramd.toml`](examples/vramd.toml).

Who gets a card:

| Holder | Gives way to interactive | to batch | to another server |
|---|---|---|---|
| `hold` | never | never | never |
| LLM server | after draining | when idle for `idle_yield_s` | when idle and that one has requests |
| batch job | only if `--preemptible` | never | never |

Draining lets in-flight requests finish, up to `drain_timeout_s`; after that
they are cut off.

While the server is away, requests wait up to `max_hold_s`, then get `503` with
`Retry-After`. A server that has not begun to answer after
`response_timeout_s` gives `504`; streaming answers are not cut off. A
`resident` server returns when no job is waiting for its cards;
others start on the first request. A server that stops answering is stopped and
started again.

A job without `--vram` needs an empty card (at most `[headroom] idle` in use),
whoever is using it. `hold` takes the card regardless.

### Gate keys and per-user caps

`auth = "key"` (the default in system mode; `"none"` in single-user mode) makes
the gate answer `401` unless the request has `Authorization: Bearer KEY`, as
OpenAI-style clients send it. The gate removes that header before forwarding.
Without keys the gate refuses browser requests from pages of other sites (by
`Origin` and `Sec-Fetch-Site`); pages served from this machine still work.

Each user makes their own keys (an admin sees and revokes all):

```sh
vramd key new         # prints the key once; only its SHA-256 is stored
vramd key list
vramd key revoke 3    # stops working at once
```

In system mode `auth = "none"` needs a loopback `listen`. Per key owner, at most 8
requests are held or served at once; more get `429` while other users carry on. `/health` needs no key.

`backend_key_file = "/etc/vramd/llm.key"` makes the gate send that file's
contents to the server as `Authorization: Bearer`; start the server with the
same key. **Without it any local user can talk to the backend port directly and
bypass the gate**, its keys, caps and draining.

In system mode a service is `control = { systemd = "llm.service", user = "alice" }`
(`systemctl --user --machine=alice@.host`; without `user`, a system unit).
Command controls are not supported there. The vramd user needs permission to
manage that unit (polkit). Services exist only in the admin's config.

### Elastic servers

With `min_vram`, `resize` and `restore` (see the example config), a server that
can change its VRAM while running (Strata's `POST /v1/vram`) is shrunk to make
room for a job instead of being stopped, under the same yield rules, and grown
back when nobody waits. Requests are held during a resize. vramd checks the
measured size; a server that refuses or does not get there is stopped instead.
It must be a systemd unit on one card. `vramd status` shows current/full size.

Sharing a card is not free: with a Strata server and a CUDA job both computing
on one RTX 4090, each ran at roughly half speed (decode about 138 to 52 tok/s,
matmul 109 to 50 per second).

## Dashboard

`http://127.0.0.1:8787`, metrics on `/metrics`. It is read-only and has no
authentication; keep it on loopback. Anything that changes state goes through a
unix socket only your user can open.

## Limits

Please read before relying on it.

- One machine. No accounts, quotas or fair share; several users only in the
  [preview](#multi-user-preview). For a cluster, use Slurm.
- Set a server's `vram` to what it really uses (`nvidia-smi`), not the card's
  size: the driver keeps a few hundred MiB. If it cannot fit, `vramd status`
  says why.
- If a card cannot be read, nothing new is put on it and `vramd status` says
  why; the other cards and CPU-only jobs carry on.
- One daemon per state directory.
- Jobs are kept in `vramd.db` in the state directory
  (`~/.local/state/vramd`). `vramd history` lists them for `history_days`
  (default 30), after which they and their logs are deleted. `vramd admin backup
  FILE` copies the database; to restore, stop vramd and put the copy in place of
  `vramd.db`, removing `vramd.db-wal` and `vramd.db-shm`. A damaged database is
  refused, never replaced by an empty one.
- A submitted job whose log passes `max_log` (in `[daemon]`, default `1G`, `0`
  for no limit) is stopped.
- When the database cannot be written (full disk), new jobs are refused and
  nothing (LLM servers included) is started until it can; `vramd status` says so.
- Coming from 1.x: finish or cancel all jobs before upgrading.
- VRAM cannot be hard-limited. It is reserved and watched; a job that takes more
  than it declared can still starve others.
- CPU pinning (`pin_cpus`) is soft: a job can change its own affinity.
- `CUDA_VISIBLE_DEVICES` is advice. Vulkan programs ignore it.
- Jobs and leases outlive a daemon restart; `run` and `hold` reconnect. A
  queued `run` gives up if the daemon stays away for a minute. After a reboot,
  only `submit --requeue` jobs that were running are queued again, whatever
  they exited with while the machine went down.
- Memory used by graphics programs (Vulkan, OpenGL) is not attributed to their
  job, so it is counted on top of the job's reservation: safe, but wasteful.
- Start and stop commands must return; their output is discarded. A stop command
  that fails or hangs is tried three times.
- Stopping a server loses its KV cache.

## Development

```sh
cargo test                # no GPU needed
tests/vm/run.sh           # in a VM: systemd, several users, reboot (see tests/vm/README.md)
scripts/line-budget.sh
```

Environment overrides: `VRAMD_CONFIG`, `VRAMD_STATE_DIR`, `VRAMD_SOCKET`,
`VRAMD_NO_SYSTEMD=1` (plain processes: no limits, and a
killed `run` client leaves its command running; for tests), `VRAMD_FAKE_PROBE=file.json`.
With `VRAMD_NO_SYSTEMD`, a user-mode daemon given `VRAMD_FAKE_USERS=1` takes the
caller's uid from an `x-vramd-uid` header (authorization tests).

## License

MIT
