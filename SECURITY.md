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

What a user cannot do through vramd: see the name, command or log of another
user's job, or cancel it. What any local user can see: the cards, how full they
are, and anonymous occupancy.

Known limits:

- **GPUs are not protected by default.** A user can use a card from outside a
  job. `--enforce-devices` puts ACLs on the NVIDIA device nodes; it needs the
  driver settings in `packaging/system/vramd-modprobe.conf`, and
  `/dev/nvidia-uvm*` may still return to mode `0666`. Check with `vramd doctor`.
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
- Keys are stored as SHA-256 hashes. The gate speaks plain HTTP: beyond
  loopback, put a TLS proxy in front.

## Web interface

Login is by a one-time code from `vramd web`, which gives a bearer token valid
for 12 hours; there are no cookies. It listens on loopback unless configured
otherwise, checks `Host`, and sends a strict Content-Security-Policy. `/metrics`
needs no login and shows machine totals to any local user.
