---
title: Troubleshooting
description: Common symptoms, their causes, and what to do when diagnosing vramd.
---

Common errors and states reported by vramd, why they happen, and how to resolve them.

## Job stays queued

**Cause:** The job is waiting for GPU memory, RAM, CPUs, other holders to make room, a drained card, a dependency, an array concurrency limit, or a user quota.

**What to do:** Run `vramd why ID` to see the exact reason, expected start time (shown when everything it waits for has a time limit) and fair-share score. Check `vramd drain` for drained cards and `vramd status` for occupancy and LLM services. Setting `--time` lets shorter jobs backfill ahead of large reservations.

## `waiting for GPU memory (llm is in use)`

**Cause:** The job is a batch job that only fits once the LLM server is stopped, and the server had a request within its `idle_yield_s`. Requests that only look (`GET`) do not count.

**What to do:** Wait, ask for less VRAM so that an elastic server only has to shrink, use another card, or submit it with `--class interactive` if it may interrupt the server: requests in flight still finish.

## `WARNING: … uses … of gpu0 outside vramd`

**Cause:** A program with more than 512 MiB of GPU memory was not started through vramd. vramd counts its memory as taken, but cannot make it leave.

**What to do:** Start it with `vramd run` or `vramd submit`. In multi-user mode, `--enforce-devices` keeps programs without a lease off the cards.

## Command answers `no such job`

**Cause:** No job with that id exists, it was pruned after `history_days`, or in multi-user mode the job belongs to another user. Acting on another user's job id always answers `no such job`.

**What to do:** Check `vramd history` for your own job ids. In multi-user mode, ask an admin (root or a member of `admin_group`) to inspect or cancel another user's job.

## Command exits with code 2

**Cause:** vramd itself refused or failed the request rather than the wrapped command failing. Common causes include a request that can never fit on the machine or under your limits, a size or count of `0`, a lost daemon, or `--timeout` expiring in `vramd wait`.

**What to do:** Read the `vramd:` error message printed on stderr. Adjust the requested resources or limits, leave out flags whose value would be zero, or increase `--timeout`.

## Cannot reach the daemon

**Cause:** The daemon is not running, or the CLI is connecting to a different socket. When `/run/vramd/vramd.sock` exists, commands use it automatically instead of your single-user socket.

**What to do:** Check `systemctl status vramd` (or `systemctl --user status vramd` in single-user mode). If you intentionally run a daemon on a different socket, pass `--socket PATH` or set `VRAMD_SOCKET`.

## LLM service shows `unavailable`

**Cause:** Another program is already holding the service's `listen` port, or the daemon cannot bind it. The daemon stays running for everything else and retries every 5 seconds.

**What to do:** Stop or move the process occupying that port, or change `listen` in the configuration and restart `vramd`. Run `vramd status` or `vramd doctor` to confirm the daemon error clears.

## LLM gate answers `401`, `429`, `503`, or `504`

**Cause:**
- `401`: `auth = "key"` is enabled (the default in multi-user mode) and the request is missing a valid `Authorization: Bearer KEY` header.
- `429`: One user's keys already have 8 requests held or running on that service.
- `503` (with `Retry-After`): The server was away or starting for longer than `max_hold_s` (for example while stopped for a job or a drained card, resizing, or slow or failing to start).
- `504`: The backend server did not send response headers within `response_timeout_s`.

**What to do:** Create a key with `vramd key new` and send it as a bearer token (for `401`), reduce concurrent client requests per user (for `429`), retry after the delay, check the server's status and logs, or raise `max_hold_s` (for `503`), or check the backend server's health and logs or raise `response_timeout_s` (for `504`).

## Configuration reload is refused

**Cause:** The file is missing or unreadable, has a syntax or validation error, fails multi-user checks, references an unreadable `backend_key_file`, or changes a restart-only setting (`dashboard`, a lower `max_log`, adding or removing a `[[service]]`, or any `[[service]]` setting other than the `*_s` timeouts).

**What to do:** Read the error printed by `vramd admin reload` (or in the journal after `SIGHUP`) and verify with `vramd check-config`. Fix the file soon: the daemon keeps its old settings, but in multi-user mode `vramd-helper` reads `/etc/vramd/config.toml` on every server start or stop. Run `systemctl restart vramd` for restart-only settings.

## Web login link fails or expired

**Cause:** Login codes work once and expire after 5 minutes. Sessions are held in memory for 12 hours and are cleared on daemon restart. `vramd web` also refuses when `dashboard = ""` or when another program holds the `dashboard` port.

**What to do:** Run `vramd web` to mint a fresh login link. If `vramd web` fails, verify `[daemon] dashboard` is set and the port is free.

## `run` or `hold` refused in multi-user mode

**Cause:** `/proc` is mounted with `hidepid` (any value other than `0` or `off`, such as `hidepid=1` or `hidepid=2`) without giving the `vramd` user its `gid=` group, so the daemon cannot read `/proc/<pid>/stat` for other users' processes and refuses `run` and `hold` with `cannot tell which process you are` (it also cannot tell whose GPU process is whose). Jobs are also refused when submitted as root or a system account, or by a user in a helper `--refuse-group`.

**What to do:** Run `sudo vramd doctor` to check `/proc` (it warns whenever `hidepid` is enabled, noting that the `vramd` user needs its `gid=` group), and either remove `hidepid` or add the `vramd` user to the mount's `gid=` group and restart `vramd`. Run jobs as an ordinary user not in a `--refuse-group`.

## LLM server cannot open GPUs with `--enforce-devices`

**Cause:** Only jobs hold device leases, so a non-root LLM server user cannot open NVIDIA device nodes under `--enforce-devices` unless listed with `--always USER`.

**What to do:** Run `sudo vramd doctor`. Add `--always USER` for the dedicated non-login service account in `vramd-helper.service` (see [Security](security.md#multi-user-mode) for what that grants), and ensure the driver settings from `packaging/system/vramd-modprobe.conf` are installed so `nvidia-modprobe` does not reopen device nodes.

## Nothing new is accepted or started

**Cause:** At runtime, the daemon cannot write to `vramd.db` (for example, disk full or wrong permissions) and stops accepting or starting new jobs (`cannot write the database, so nothing new is accepted or started`). At startup, it refuses to open a damaged or incompatible database; development builds of 2.0 are not compatible with each other.

**What to do:** Check `vramd status` for the database error, check disk space and ownership (`vramd:vramd` in multi-user mode), and run `vramd doctor`. A damaged database is refused rather than replaced; restore from a backup made with `vramd admin backup` if needed.

## Daemon refuses to start after upgrading from 1.x

**Cause:** `jobs.json` still holds unfinished jobs from 1.x, or `[daemon] dashboard` is set to a non-loopback address without `public_url = "https://..."`.

**What to do:** Finish or cancel all 1.x jobs before starting 2.0. If `dashboard` is not on loopback, put a TLS proxy in front and set `public_url` to its `https://` URL, or bind `dashboard` to loopback and use `ssh -L`.
