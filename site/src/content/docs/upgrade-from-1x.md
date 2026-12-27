---
title: Upgrading from 1.x
description: Steps and behavior changes when moving from vramd 1.x to 2.0.
---

Follow these steps before starting vramd 2.0 on a machine that ran 1.x.

1. Let all jobs end, or cancel them. 2.0 refuses to start while `jobs.json`
   holds unfinished jobs.
2. Upgrade daemon and clients together.
3. Old job files are renamed to `*.v1`. Ids continue; old jobs and logs are not
   shown or pruned: delete them when you no longer need them.
4. The HTML dashboard is replaced by the [web interface](web-interface.md) at the
   same address, and its `/v1/status` on TCP is gone. `dashboard` must be a
   loopback address.

Moving to multi-user mode is a new installation: stop and disable the old user
service (`systemctl --user disable --now vramd`) and remove the old binary from
your `PATH`. History is not carried over, and each user's
`~/.config/vramd/config.toml` is not read by the system daemon.

See the [changelog](changelog.md) for behaviour changes.
