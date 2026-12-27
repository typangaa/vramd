---
title: Web interface and metrics
description: A view of cards, jobs and usage without a login, offline documentation, GPU sensors, and Prometheus metrics.
---

How to open the browser dashboard, read the offline docs, and scrape `/metrics`.

Open <http://127.0.0.1:8787> on the machine that runs vramd, and bookmark it. It is
there as long as the daemon runs, and needs no login, because it only shows:
to cancel, park, change or drain, use the commands (`vramd --help`), and
`vramd logs ID` for a log.

Every user of the machine sees the names, owners and resources of all jobs there,
but no commands or logs; an error text may name a file. Where that is too much, set
`[daemon] web_names = false`: it then shows totals and the LLM servers only.

**Overview** shows each card, RAM and CPU over the last 6 or 24 hours: what ran,
and to the right of the line for now, until when it may run and what is expected
next. Pick a block to see what that program holds. **Usage** shows VRAM, RAM and
CPU by program over up to 7 days, what every program uses now, a log of what ran
with its peaks, and hours per day. The sun and moon switch between light and
dark; the screen follows the system until you choose.

vramd measures once a minute: jobs, LLM servers that are systemd units, and the
20 largest programs it did not start (such as a browser). Of the last it records
only the name of the program's file, never its arguments or owner. **Other
programs** is the rest of what is in use: programs too small to list, memory that
programs share, and the system's own. Measurements are deleted after 7 days, a job's
peak together with the job (`history_days`). A program that starts and ends
between two measurements is not seen unless it is a job.

Its **Docs** pages are this documentation, as of the installed version, with a
step-by-step view of how cards are shared:
`http://127.0.0.1:8787/#/docs`.

Cards also show temperature and power draw where the driver reports them
(`temp_c` and `power_w` in `status --json`; `vramd_gpu_temperature_celsius` and
`vramd_gpu_power_watts`).

`[daemon] dashboard` is the listen address (`""` turns web and metrics off).
`/metrics` has machine totals without names and answers only to a loopback
`Host`. The address must be on
loopback. From another machine use `ssh -L 8787:127.0.0.1:8787 HOST`.
