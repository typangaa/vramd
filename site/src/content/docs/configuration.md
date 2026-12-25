---
title: Changing the configuration
description: Reload configuration changes without stopping jobs, and know which settings require a restart.
---

Apply most configuration changes live without interrupting running jobs, leases, LLM requests, or web sessions. See [All settings](settings.md) for every key.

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

:::caution
After a refusal, correct the file soon: the daemon goes on with the old settings,
but `vramd-helper` (multi-user mode) reads the file each time an LLM server is
started or stopped.
:::
