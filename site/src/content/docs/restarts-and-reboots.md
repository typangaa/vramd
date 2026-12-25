---
title: Restarts and reboots
description: What happens to running and queued jobs, clients, and the watchdog across daemon restarts and machine reboots.
---

Jobs are separate systemd units, so they outlive a restart or upgrade of the
daemon and helper; waiting `run` and `hold` clients reconnect (a queued `run`
gives up after a minute without a daemon). The systemd units use a watchdog: a
daemon whose scheduling loop stops is restarted.

After a reboot, queued `submit` jobs are still queued. Of the running ones only
`--requeue` jobs are queued again; queued `run` and `hold` requests are gone
with their clients.
