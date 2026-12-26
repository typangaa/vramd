---
title: Overview
description: What vramd is, what it requires, and how to choose between single-user and multi-user mode.
---

:::note
2.0 is a release candidate; the latest release is 1.0.0, so build the package from source until 2.0 is released.
:::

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
- A web interface to watch it all, without a login, and Prometheus metrics.

It is not a cluster scheduler; see [compared with Slurm](compared-with-slurm.md).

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
| LLM servers (`[[service]]`) | yes | [yes, set up by the admin](llm-servers-multi-user.md) |

:::caution
Use one mode on a machine. Two daemons do not know what the other handed out.
:::

Once a system daemon's socket (`/run/vramd/vramd.sock`) exists, the commands use
it; `--socket` or `VRAMD_SOCKET` picks another.

Next: [Single-user mode](install-single-user.md) or [Multi-user mode](install-multi-user.md).
