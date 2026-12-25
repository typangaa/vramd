---
title: Multi-user LLM servers
description: Configure system and per-user LLM server units safely in multi-user mode.
---

The admin describes them in `/etc/vramd/config.toml`; users cannot. The unit is
a system unit, or a user's own with `control = { systemd = "llm.service",
user = "alice" }`. The root helper starts, stops and looks at only the units
named in that file, which must be writable by root alone.
`control = { command = ... }` is refused in this mode. With `--enforce-devices`,
a server that does not run as root needs its user named with `--always`; see
[Security](security.md#multi-user-mode).

A port that another program holds does not stop the daemon: that service shows as
`unavailable` in `vramd status`, the rest works, and vramd keeps trying.
