# vramd

A GPU, CPU and RAM scheduler for one Linux machine with NVIDIA cards. It queues
jobs, and it makes a local LLM server **get out of the way** of renders and
training: the server is shrunk or stopped, its clients' requests are held, and
it comes back afterwards.

- One binary, SQLite inside. Rust, MIT, small (CI caps the non-test code).
- Admission by VRAM, CPU threads and RAM; CPU and RAM limits enforced by cgroup v2.
- An HTTP gate in front of each LLM server: in-flight requests finish first,
  new ones wait while the server is away.
- For one user or several: per-user limits, quotas, fair share, job arrays and
  dependencies.
- A web interface (one-time login link) and Prometheus metrics.

It is not a cluster scheduler; see [compared with Slurm](#compared-with-slurm).

Requirements: Linux with systemd and cgroup v2, and `nvidia-smi` for GPUs.
Without a GPU it schedules CPU and RAM only.

## Choose a mode

| | Single-user | Multi-user (system mode) |
|---|---|---|
| Runs as | your user | the `vramd` user, plus a small root helper |
| Jobs run as | you | whoever submitted them |
| Install | `cargo install` | the `.deb`, or by hand |
| Config | `~/.config/vramd/config.toml` | `/etc/vramd/config.toml` |
| Data | `~/.local/state/vramd` | `/var/lib/vramd`, logs in `/var/log/vramd` |
| LLM servers (`[[service]]`) | yes | [yes, set up by the admin](#llm-servers-in-multi-user-mode) |

Use one mode on a machine. Two daemons do not know what the other handed out.
Once a system daemon's socket (`/run/vramd/vramd.sock`) exists, the commands use
it; `--socket` or `VRAMD_SOCKET` picks another.

## Single-user mode

```sh
cargo install --git https://github.com/typangaa/vramd --locked --root ~/.local
vramd daemon                       # in a terminal, or as a service:
```

```sh
# from a clone of the repository
cp packaging/vramd.service ~/.config/systemd/user/
systemctl --user enable --now vramd
```

The unit expects the binary in `~/.local/bin`. To keep jobs running while you
are logged out, `loginctl enable-linger`.

## Multi-user mode

On Debian or Ubuntu, install the package from a release, or build it:

```sh
cargo build --release --locked
scripts/build-deb.sh                       # target/vramd_<version>_<arch>.deb
sudo apt install ./target/vramd_*.deb
```

It creates the `vramd` user, installs `/etc/vramd/config.toml`, and enables and
starts `vramd` and `vramd-helper`. A binary built this way needs a glibc at least
as new as the build machine's; the release package holds a static binary.

- **Upgrade:** install the newer package. Both services restart; running jobs
  keep running and the database and your config stay.
- **Remove:** `apt remove vramd` stops both services (installing again enables
  them again). Jobs already running keep
  running, unmanaged (the removal names them). Data, config and the user stay.
- **Purge:** `apt purge vramd` also deletes `/var/lib/vramd`, `/var/log/vramd`,
  `/etc/vramd` (everything in it) and the `vramd` user and group.
- **Reboot:** both services start again; see [restarts](#restarts-and-reboots).

Without the package, as root:

```sh
install -m 755 vramd /usr/bin/vramd
install -m 644 packaging/system/vramd.sysusers /usr/lib/sysusers.d/vramd.conf && systemd-sysusers
install -m 644 packaging/system/*.service /etc/systemd/system/
install -d /etc/vramd    # optional config.toml
systemctl daemon-reload && systemctl enable --now vramd-helper vramd
```

Then, to make some users admins:

```toml
# /etc/vramd/config.toml
[daemon]
admin_group = "vramd-admin"    # the group must exist
```

```sh
sudo groupadd vramd-admin && sudo usermod -aG vramd-admin alice
sudo systemctl reload vramd    # alice logs in again to get the group
sudo vramd doctor              # check the installation
sudo vramd check-config        # /etc/vramd/config.toml, with multi-user rules
```

How it behaves:

- The kernel says who is asking. You see and act on your own jobs. Others'
  running jobs show as occupancy only (cards, VRAM, RAM, CPUs, state), and
  acting on their id answers `no such job`. The web interface applies the same
  rules.
- Admins are root and the members of `admin_group` (none by default). They see
  everything, cancel any job, use `--priority` above 0, drain cards, reload the
  configuration and back up the database. Root and system accounts cannot submit jobs.
- A job runs with your uid, the primary group you submitted with, your other
  groups from the user database, and your working directory and environment,
  with only its granted cards, in `vramd-job-N.service`. `run` and `hold` move
  the client into `vramd-run-N.scope` first.
- Read logs with `vramd logs`; the files are not readable directly.
- A `/proc` mounted with `hidepid=2` hides other users' processes from the
  daemon, so `run` and `hold` are refused.

## Using it

```sh
vramd run --vram 8G -- blender -b scene.blend -a    # wait, then run here
vramd submit --vram 20G --requeue -- python train.py   # prints the job id
vramd hold --gpu 1 -- UnrealEditor                  # this card is mine
vramd status                                        # --json for scripts
vramd why 12                                        # why it waits, or how it ended
vramd logs 12 -f                                    # submitted jobs only
vramd wait 12 --timeout 2h                          # silent until it ends; --array
vramd cancel 12
vramd cancel --array 20      # every unfinished task of the array
vramd history --state failed                        # --before ID: next page
vramd usage --days 30                               # GPU-hours and CPU-hours
```

| Flag | Meaning | Default |
|---|---|---|
| `--vram 8G` | VRAM per card | whole, empty card |
| `--gpu 0,1` / `--gpus 2` / `--no-gpu` | which or how many cards | one card |
| `--cpus 8`, `--ram 32G` | reserved and enforced | the daemon's `[defaults]` |
| `--class batch\|interactive` | priority class | `batch` |
| `--priority N` | order within a class; above 0 needs an admin; below 0 goes after the others | 0 |
| `--time 2h` | time limit (`45s`, `90m`, `2h`, `3d`, `1-12`); then stopped, state `timeout` | from limits, else none |
| `--grace 5m` | `run`, `submit`: time between SIGTERM and SIGKILL | `grace_s` (30s) |
| `--name NAME` | shown in `status` | command name |
| `--preemptible` | may be stopped for a more important request | off |
| `--requeue` | `submit`: queue again after preemption or a reboot | off |
| `--after ok:ID,any:ID` | `submit`: wait for jobs | |
| `--array 0-99%4` | `submit`: one job per index, at most 4 at once | |

Jobs get `CUDA_VISIBLE_DEVICES`, `VRAMD_GPUS` and `VRAMD_JOB_ID`. A `submit`
job takes the environment and directory of the shell that submitted it. `run`
returns the command's exit code; 2 with a `vramd:` message means vramd refused
or failed. A job is `done` only if its command exited 0. A request that can
never fit on this machine or under your limits is refused at once.

`wait` blocks until a job has ended, also over a daemon restart, and prints one
line on stderr. It exits 0 if the job is done, else with the job's exit code (1
if it has none), and 2 if vramd failed or `--timeout` passed. `--array` waits for
every task of the job's array.

`--vram` is not enforced. A running job that shares its cards and holds clearly
more on one than it declared (over 10%, at least 512 MiB) says so in its detail:
`using 14200 MiB of 8192 MiB declared`.

`hold` takes the named cards without asking for them to be empty, is not limited
in CPU or RAM unless it runs a command in multi-user mode, and lasts as long as
its command, or until Ctrl-C.

A job that is told to leave (cancel, time limit, preemption) gets SIGTERM, and
SIGKILL after `grace_s` (30).
`--grace 5m` (`run`, `submit`) gives one job longer, or shorter, for example to
save a checkpoint. It may be at most `max_grace` (10 minutes unless configured;
`grace_s` is always allowed) and never above 1 hour. The card stays taken for
that long, also when someone more important is waiting for it, and in multi-user
mode a machine that is shutting down waits as long for such a job.

### Dependencies and arrays

```sh
a=$(vramd submit --array 0-9%2 -- ./render.sh)    # $VRAMD_ARRAY_INDEX is 0..9
vramd submit --after ok:$a --no-gpu -- ./merge.sh
```

`ok:ID` waits for success, `any:ID` for the end; at most 8, your own jobs only.
`ok` on an array's id means every task. A job that can then never start fails
with `never runs`. Each array task is a job with its own id, the first being the
one printed; `cancel` ends one task, and `cancel --array` with any of those ids
ends all unfinished ones at once.

### Who gets a card

Classes, highest first: `interactive` (and `hold`), LLM servers, `batch`. Within
a class: priority, then fair share. A large request that cannot start yet keeps
its claim, so smaller ones do not starve it (only the first 64 waiting requests
are reserved for, so one queued behind that many can still be passed); when
the jobs in its way have time limits, shorter jobs that fit in front of it may run first (backfill). Setting
`--time` therefore helps your own jobs start sooner.
When everything a queued job waits for has a time limit, `vramd why`, `status
--json` and the web interface show when it is expected to start
(`estimated_start_at`). Without that there is no estimate.

| Holder | Gives way to interactive | to batch | to another server |
|---|---|---|---|
| `hold` | never | never | never |
| LLM server | after draining | when idle for `idle_yield_s` | when idle and that one has requests |
| batch job | only if `--preemptible` | never | never |

### Draining a card

```sh
vramd drain 1 --reason "fan noise"   # admin: no new work on card 1 (index or UUID)
vramd drain                          # list drained cards
vramd undrain 1
```

Nothing running is stopped. A card stays drained over restarts. To empty it
sooner:

```sh
vramd drain 1 --preempt --reason "new fan"
```

This also stops the LLM servers on the card, once their requests are done (at
most `drain_timeout_s`), and preempts `--preemptible` jobs; those with
`--requeue` keep their place in the queue. Other jobs run to their end, and the
command names them. A server comes back only after `undrain`. If the daemon
restarts before a server has stopped, give the command again.

## Limits, quotas and fair share

`[limits]` sets what each user may do; `[limits.group.NAME]` and
`[limits.user.NAME]` override it key by key (the user first, then the first
matching group in file order). Admins are limited too.

```toml
[limits]
max_gpus = 1
max_queued = 50
max_time = "1d"
gpu_hours = 100          # card-hours per window_days
window_days = 14         # must be below [daemon] history_days (30)

[limits.group.lab]
max_gpus = 2
share = 2
```

| Key | Effect |
|---|---|
| `max_gpus`, `max_cpus`, `max_ram`, `max_running` | held at once; more waits. A single request above one is refused |
| `max_queued` | waiting jobs; more are refused |
| `max_time`, `default_time` | longest time limit, and the one used without `--time` |
| `max_hold` | the same ceiling for `hold` and interactive jobs |
| `max_grace` | longest `--grace` (default `10m`, at most `1h`) |
| `gpu_hours`, `window_days` | whole cards times hours in the window; used up means new GPU jobs wait |
| `interactive` | `false` forbids the interactive class |
| `share` | weight in fair share (default 1) |

Without any of these set, there is no limit except that nobody may have more
than 1000 unfinished jobs (array tasks included) or 64 MiB of unfinished
commands and environments, and may submit 200 times at once, then 5 times a
second. The last two do not apply to admins.

Within a class and priority, users who used less lately go first: each user's
share of the machine (cards, CPUs or RAM, whichever is largest) is remembered
with a 7-day half-life and weighed against `share`; long waits count a little.
`vramd why ID` shows the score.

A user's groups are read at each submit. After changing the config,
[reload it](#changing-the-configuration).

Time the machine spends suspended counts neither against a time limit nor as
usage.

## LLM servers

Run the server on one port, describe it to vramd, and point clients at vramd's
port. [`examples/vramd.toml`](examples/vramd.toml) lists every setting.

```toml
[[service]]
name = "llm"
control = { systemd = "llama-server.service" }   # a user unit; or { command = { start = [..], stop = [..] } }
gpus = [0]
vram = "20G"                 # what it really uses, see nvidia-smi
listen = "127.0.0.1:8090"    # clients connect here
backend = "127.0.0.1:8080"   # the server listens here
resident = true              # loaded whenever no job waits for its cards
```

Without `resident` it starts on the first request. Before it is stopped,
in-flight requests may finish, up to `drain_timeout_s`; then they are cut off.
While it is away, requests wait up to `max_hold_s`, then get `503` with
`Retry-After`. A server that has not begun to answer after `response_timeout_s`
gives `504`; streaming answers are not cut. A server that stops answering its
health check is stopped and started again. Stopping a server loses its KV cache.

A loopback gate answers only requests whose `Host` is `127.0.0.1`, `localhost`
or `[::1]`.

### Elastic VRAM

With `min_vram`, `resize` and `restore`, a server that can change its VRAM while
running (Strata's `POST /v1/vram`) is shrunk to make room for a job instead of
being stopped, under the same yield rules, and grown back when nobody waits:

```toml
min_vram = "7G"              # per card, like vram
resize = { http = { path = "/v1/vram", body = '{"reserve_mib": {free_mib}}' } }
restore = { http = { path = "/v1/vram", body = '{"reserve_mib": null}' } }
```

It needs `systemd` control. Requests are held during a resize, and clients cannot
reach the resize path through the gate. vramd measures the result; a server that
refuses or does not get there is stopped instead. `vramd status` shows current
and full size. Sharing a card is not free: with a Strata server and a CUDA job
both computing on one RTX 4090, each ran at roughly half speed.

A server on several cards is shrunk on all of them together, also when a job
wants only one, and grows back when all have room. A hook gets one number for
all cards: `{target_mib}` is what the server should use on each, `{free_mib}`
what it should leave free on each. The latter is counted on the card with the
most room, so that no card is left with less than was planned; where something
else is on a card, the server ends up smaller there. If it cannot get that small
and refuses, it is stopped instead; a hook with `{target_mib}` avoids this.

### Gate keys

`auth = "key"` makes the gate answer `401` without a valid
`Authorization: Bearer KEY`, which OpenAI-style clients send; the header is not
passed on. It is off by default in single-user mode and on in multi-user mode.
Without keys the gate refuses browser requests from pages of other sites (by
`Origin` and `Sec-Fetch-Site`); pages served from this machine still work.

```sh
vramd key new         # prints the key once; only its hash is stored (100 per user)
vramd key list        # your keys (an admin: everyone's)
vramd key revoke 3    # stops working at once
```

One user's keys may have 8 requests held or running per service; more get `429`.
The health path needs no key.

The backend port is still open to anyone on the machine. To close that, start
the server with an API key of its own and give vramd the same key in
`backend_key_file`. vramd sends it with forwarded requests, health checks and
HTTP resize hooks. A new key needs a restart of the daemon.

### LLM servers in multi-user mode

The admin describes them in `/etc/vramd/config.toml`; users cannot. The unit is
a system unit, or a user's own with `control = { systemd = "llm.service",
user = "alice" }`. The root helper starts, stops and looks at only the units
named in that file, which must be writable by root alone.
`control = { command = ... }` is refused in this mode. With `--enforce-devices`,
a server that does not run as root needs its user named with `--always`; see
[SECURITY.md](SECURITY.md#multi-user-mode).

A port that another program holds does not stop the daemon: that service shows as
`unavailable` in `vramd status`, the rest works, and vramd keeps trying.

## Web interface and metrics

`vramd web` prints a link like `http://127.0.0.1:8787/#code=...` for you alone.
Open it within 5 minutes; it works once and gives a 12-hour session (kept in the
browser tab and the daemon's memory; a daemon restart logs everyone out). You
see and cancel your jobs, and read their logs and usage; admins see all jobs and
drain or resume cards. Jobs cannot be submitted from the web. The API is in
[docs/web-api.md](docs/web-api.md).

Its **Docs** pages are this documentation, as of the installed version, with a
step-by-step view of how cards are shared. They need no login:
`http://127.0.0.1:8787/#/docs`.

Cards also show temperature and power draw where the driver reports them
(`temp_c` and `power_w` in `status --json`; `vramd_gpu_temperature_celsius` and
`vramd_gpu_power_watts`).

`[daemon] dashboard` is the listen address (`""` turns web and metrics off).
`/metrics` has machine totals without names and answers only to a loopback
`Host`. From another machine use `ssh -L 8787:127.0.0.1:8787`; a non-loopback
address needs `public_url = "https://..."`, a TLS proxy in front.

## Changing the configuration

```sh
sudo systemctl reload vramd     # single-user: systemctl --user reload vramd
vramd admin reload              # the same, for admins; SIGHUP also works
```

The file must exist. It is checked as at startup, and applied as a whole or not
at all; the command says what was wrong (after a SIGHUP, the journal does).
Jobs, leases, LLM requests and web sessions go on.

- **Applied at once:** `[limits]`, `[defaults]`, `[headroom]`, everything in
  `[daemon]` but `dashboard`, and the `*_s` times of each `[[service]]`. Lower
  limits hold for what starts from now on and never stop a running job; a
  waiting job that is now above them fails, and one without a time limit gets
  `max_time` when it starts.
- **Needs `systemctl restart vramd`:** `dashboard`, a lower `max_log`, adding or
  removing a `[[service]]`, or any other setting of one. A file that changes one
  of these is refused, with its name.

After a refusal, correct the file soon: the daemon goes on with the old settings,
but `vramd-helper` (multi-user mode) reads the file each time an LLM server is
started or stopped.

## Restarts and reboots

Jobs are separate systemd units, so they outlive a restart or upgrade of the
daemon and helper; waiting `run` and `hold` clients reconnect (a queued `run`
gives up after a minute without a daemon). The systemd units use a watchdog: a
daemon whose scheduling loop stops is restarted.

After a reboot, queued `submit` jobs are still queued. Of the running ones only
`--requeue` jobs are queued again; queued `run` and `hold` requests are gone
with their clients.

## What happened

`journalctl -u vramd -u vramd-helper` (single-user: `journalctl --user -u vramd`)
has a line for each change of a job, LLM server or drain, and for each error. It
has users, cards and reasons, but no job names, commands or environments.
`vramd logs ID` has a job's own output.

## Data, backup and restore

The database `vramd.db` holds jobs, keys (hashed) and drains. Ended jobs and
their logs are deleted after `history_days` (30; 0 keeps them), an array's
together once its last task is that old. A job whose log
passes `max_log` (1G; 0 for no limit) is stopped. If the database cannot be
written (full disk), nothing new is accepted or started and `status` says so. If
vramd itself dies meanwhile, a job it had just stopped shows as `failed`, without
the reason. A damaged database is refused, never replaced by an empty one.

`vramd admin backup FILE` writes a consistent copy while the daemon runs; FILE
must not exist. It contains job environments, so keep it private. Logs are not
included. The daemon writes the file, so in multi-user mode it must be somewhere
the sandboxed service can write:

```sh
sudo vramd admin backup /var/lib/vramd/backup.db
sudo mv /var/lib/vramd/backup.db /root/vramd-backup.db
```

To restore, stop the daemon, put the copy in place of `vramd.db`, delete
`vramd.db-wal` and `vramd.db-shm`, and start it. In multi-user mode the file
must belong to `vramd:vramd`.

## Upgrading from 1.x

1. Let all jobs end, or cancel them. 2.0 refuses to start while `jobs.json`
   holds unfinished jobs.
2. Upgrade daemon and clients together.
3. Old job files are renamed to `*.v1`. Ids continue; old jobs and logs are not
   shown or pruned.
4. The unauthenticated HTML dashboard and its `/v1/status` on TCP are gone; use
   `vramd web`. A non-loopback `dashboard` address now needs `public_url`.

Moving to multi-user mode is a new installation: stop and disable the old user
service (`systemctl --user disable --now vramd`) and remove the old binary from
your `PATH`. History is not carried over, and each user's
`~/.config/vramd/config.toml` is not read by the system daemon.

See the [changelog](CHANGELOG.md) for behaviour changes.

## Security model and limits

Read [SECURITY.md](SECURITY.md) before sharing a machine. In short:

- Single-user mode guards against accidents, not against anyone: jobs are yours.
- In multi-user mode users cannot see or control each other's jobs through
  vramd, **but by default nothing stops a user from using a GPU outside vramd**
  (ssh, cron, `systemd-run --user`). The helper's `--enforce-devices` option
  closes the device nodes to users without a lease; see
  `packaging/system/vramd-helper.service`.
- VRAM cannot be hard-limited. It is reserved and watched; a job that takes more
  than it declared can starve others.
- `CUDA_VISIBLE_DEVICES` is advice; Vulkan programs ignore it.
- CPU pinning (`pin_cpus`) is soft.
- Memory used by graphics programs is not attributed to their job, so it counts
  on top of the job's reservation.
- If a card cannot be read, nothing new is put on it; the rest carries on.
- A service's start and stop commands must return; their output is discarded.

`vramd doctor` reports what is unsafe or broken in an installation, and changes
nothing.

## Not implemented yet

- Array tasks have plain numeric ids.

## Compared with Slurm

vramd is for one machine where Slurm would be too much to run, and where an LLM
server should share the cards. Use Slurm if you need any of these, which vramd
does not have:

- more than one node, or MPI and job steps (`srun`)
- partitions, QOS, reservations, account hierarchies
- an accounting database and reports (`sacct`, `sreport`)
- batch scripts with `#SBATCH` directives, interactive shells on allocations
- changing a queued job, or holding, suspending and resuming one
- MIG or MPS, GPU types, generic resources
- prolog/epilog hooks, mail or signals before a time limit, node health checks
- a long record of production use on shared clusters

## For agents

[`skills/vramd/SKILL.md`](skills/vramd/SKILL.md) tells a coding agent when to
go through vramd and how. For Claude Code, from a clone:

```sh
mkdir -p ~/.claude/skills && cp -r skills/vramd ~/.claude/skills/
```

Other agents: point them at that file from `AGENTS.md`.

## Development

```sh
cargo test                # no GPU needed
tests/vm/run.sh           # in a VM: systemd, several users, reboot, the .deb
scripts/line-budget.sh
(cd web && npm ci && npm run build)   # after a change in web/ or to these docs
```

`web/dist` is committed, and CI checks that it is up to date. A new section of
this file has to be listed in `web/build/docs.js`.

Environment: `VRAMD_CONFIG`, `VRAMD_STATE_DIR`, `VRAMD_SOCKET`; for tests
`VRAMD_NO_SYSTEMD=1` (plain processes, no limits), `VRAMD_FAKE_PROBE=file.json`
and, with `VRAMD_NO_SYSTEMD`, `VRAMD_FAKE_USERS=1`.

## License

MIT
