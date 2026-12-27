---
title: Limits, quotas and fair share
description: Configure per-user and per-group resource limits, card-hour quotas, built-in caps, and fair-share ordering.
---

`[limits]` sets what each user may do; `[limits.group.NAME]` and
`[limits.user.NAME]` override it key by key (the user first, then the first
matching group in file order). Admins are limited too.

## Configuration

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

## Keys

| Key | Effect |
|---|---|
| `max_gpus`, `max_cpus`, `max_ram`, `max_running` | held at once; more waits. A single request above one is refused. `max_gpus = 0` forbids GPU jobs |
| `max_queued` | waiting jobs; more are refused |
| `max_time`, `default_time` | longest time limit, and the one used without `--time` |
| `max_hold` | the same ceiling for `hold` and interactive jobs |
| `max_grace` | longest `--grace` (default `10m`, at most `1h`) |
| `gpu_hours`, `window_days` | whole cards times hours in the window; used up means new GPU jobs wait |
| `interactive` | `false` forbids the interactive class |
| `share` | weight in fair share (default 1) |

## Built-in caps

Without any of these set, there is no limit except that nobody may have more
than 1000 unfinished jobs (array tasks included) or 64 MiB of unfinished
commands and environments, and may submit 200 times at once, then 5 times a
second. The last two do not apply to admins.

## Fair share

Within a class and priority, users who used less lately go first: each user's
share of the machine (cards, CPUs or RAM, whichever is largest) is remembered
with a 7-day half-life and weighed against `share`; long waits count a little.
`vramd why ID` shows the score.

A user's groups are read at each submit. After changing the config,
[reload it](configuration.md).

Time the machine spends suspended counts neither against a time limit nor as
usage.
