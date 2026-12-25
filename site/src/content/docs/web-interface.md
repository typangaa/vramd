---
title: Web interface and metrics
description: One-time login links, offline documentation, GPU sensors, and Prometheus metrics.
---

How to open the browser dashboard, read the offline docs, and scrape `/metrics`.

`vramd web` prints a link like `http://127.0.0.1:8787/#code=...` for you alone.
Open it within 5 minutes; it works once and gives a 12-hour session (kept in the
browser tab and the daemon's memory; a daemon restart logs everyone out). You
see, change, park and cancel your jobs, and read their logs and usage; admins see all jobs and
drain or resume cards. Jobs cannot be submitted from the web. The API is in
[Web API](web-api.md).

**Overview** shows each card, RAM and CPU over the last 6 or 24 hours: what ran,
and to the right of the line for now, until when it may run and what is expected
next. Pick a block to see what that program holds. **Usage** shows VRAM, RAM and
CPU by program over up to 7 days, what every program uses now, a log of what ran
with its peaks, and hours per day. The sun and moon switch between light and
dark; the screen follows the system until you choose.

vramd measures once a minute: jobs, LLM servers that are systemd units, and the
largest programs it did not start (such as a browser). Of the last it records only
the name of the program's file, never its arguments or owner, and shows it to
admins only; others see one sum. Measurements are deleted after 7 days, a job's
peak together with the job (`history_days`). A program that starts and ends
between two measurements is not seen unless it is a job.

Its **Docs** pages are this documentation, as of the installed version, with a
step-by-step view of how cards are shared. They need no login:
`http://127.0.0.1:8787/#/docs`.

Cards also show temperature and power draw where the driver reports them
(`temp_c` and `power_w` in `status --json`; `vramd_gpu_temperature_celsius` and
`vramd_gpu_power_watts`).

`[daemon] dashboard` is the listen address (`""` turns web and metrics off).
`/metrics` has machine totals without names and answers only to a loopback
`Host`. From another machine use `ssh -L 8787:127.0.0.1:8787`; a non-loopback
address needs `public_url = "https://..."`, a TLS proxy in front.
