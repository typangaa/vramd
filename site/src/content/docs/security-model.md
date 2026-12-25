---
title: Security model and limits
description: Summary of vramd's security boundaries, default GPU access behavior, and known limitations.
---

Read [Security](security.md) before sharing a machine.

:::caution
In multi-user mode users cannot see or control each other's jobs through vramd,
**but by default nothing stops a user from using a GPU outside vramd** (ssh,
cron, `systemd-run --user`). The helper's `--enforce-devices` option closes the
device nodes to users without a lease; see
[`packaging/system/vramd-helper.service`](https://github.com/typangaa/vramd/blob/main/packaging/system/vramd-helper.service).
:::

In short:

- Single-user mode guards against accidents, not against anyone: jobs are yours.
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
