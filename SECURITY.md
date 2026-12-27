# Security

## Reporting a problem

Report vulnerabilities privately through GitHub:
<https://github.com/typangaa/vramd/security/advisories/new>. Please do not open a
public issue for them. Only the latest release is supported.

## Single-user mode

The control socket is mode `0600` and the state directory `0700`. Jobs run as
you. Limits protect against mistakes only.

## Multi-user mode

Parts and trust:

- The daemon runs as the unprivileged `vramd` user. The control socket is open
  to all local users; the kernel tells it who is calling (`SO_PEERCRED`).
- `vramd-helper` runs as root, has no network and serves only the `vramd` user.
  It starts no job as root or as a system account, but **a compromised daemon can
  start jobs as any ordinary user**. `--refuse-group` (see the unit file) keeps
  it from starting jobs for members of groups such as `sudo` or `docker`; those
  users then cannot use vramd.
- `systemctl reload vramd` runs `vramd admin reload` as root: a client of the
  daemon's socket that sends one fixed request and only prints the answer.
- For LLM servers the daemon can only have the helper start, stop or report the
  state of a service named in `/etc/vramd/config.toml`. The helper takes the unit
  and its user from that file, and refuses if anyone but root can write it.

What a user cannot do through vramd: see the command or log of another user's
job, or cancel it; nor its name, if `web_names = false` (see below). What any local user can see: the cards, how full they
are, and anonymous occupancy.

Known limits:

- **GPUs are not protected by default.** A user can use a card from outside a
  job. `--enforce-devices` puts ACLs on the NVIDIA device nodes; it needs the
  driver settings in `packaging/system/vramd-modprobe.conf`, and
  `/dev/nvidia-uvm*` may still return to mode `0666`. Check with `vramd doctor`.
- **With `--enforce-devices`, an LLM server that does not run as root cannot open
  its cards** unless its user is named with `--always USER`: only jobs hold
  leases, and the helper does not take the daemon's word for a service. That user
  can then open every card at any time, also from outside vramd and while others
  hold them. So run such a server as an account of its own that nobody logs in
  to, not as a person's. `vramd doctor` warns about a service whose user is
  missing.
- No per-user log quota: one user can slowly fill the disk with many jobs. Each
  log is bounded by `max_log`, and submits are limited in rate and total size.
- A user's supplementary groups for a job come from the user database, not from
  the submitting process. A primary group not found there is refused.
- A job's environment, which may hold secrets, is kept in the database (readable
  by `vramd` and root) until the job (or its whole array) ends, and is part of
  backups made meanwhile. Of a long command only the head is kept after that.
- VRAM is not hard-limited.

## LLM gate

- With `auth = "none"`, anyone who can reach `listen` can use the server.
- The backend port stays reachable to local users unless the server itself
  requires a key (`backend_key_file`).
- While the server is down, any local user can take a backend port above 1023,
  pass for the server and be sent that key, by health checks as well. Use a port
  below 1024 where that matters.
- Each address vramd listens on takes 256 connections, at most 128 of them from
  one other machine (an IPv6 /64 counts as one). It drops a client that has not
  sent the head of its request within 30 seconds, or acknowledges nothing for 5
  minutes. Two machines that can reach `remote_listen` can still fill it without a key:
  firewall it if you do not trust the network.
- While vramd is down, any local user can also take `listen` or `remote_listen`
  and collect the keys of its clients. `status` and `doctor` report a port that
  another program holds. With users you do not trust, use ports below 1024: only
  root and vramd can take those.
- Keys are stored as SHA-256 hashes. The gate speaks plain HTTP: beyond
  loopback, put a TLS proxy in front.

## Web interface

It has no login and listens on loopback only. It only shows: no request to it
changes anything. **Every local user, and every program on the machine, can read**
the cards, LLM servers, usage, and the names, owners and resources of all jobs,
also in single-user mode. It never shows commands or logs; an error text may name a file. With
`[daemon] web_names = false` it shows totals only. It checks `Host`, so that a
web site cannot read it through your browser, and sends a strict
Content-Security-Policy. `/metrics` has machine totals.
