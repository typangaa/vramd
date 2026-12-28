---
title: Who gets a card
description: Priority classes, reservations, backfill, estimated start times, and preemption rules.
---

How vramd orders queued requests and decides when an existing holder gives up a card.

Classes, highest first: `interactive` (and `hold`), LLM servers, `batch`. Within
a class: priority, then fair share. A large request that cannot start yet keeps
its claim, so smaller ones do not starve it (only the first 64 waiting requests
are reserved for, so one queued behind that many can still be passed); when
the jobs in its way have time limits, shorter jobs that fit in front of it may run first (backfill). Setting
`--time` therefore helps your own jobs start sooner.
When everything a queued job waits for has a time limit, `vramd why`, `status
--json` and the web interface show when it is expected to start
(`estimated_start_at`). Without that there is no estimate.

| Holder | Gives way to interactive | to batch | to another server |
|---|---|---|---|
| `hold` | never | never | never |
| LLM server, to be stopped | after draining | when idle for `idle_yield_s` | when idle and that one has requests |
| [elastic](elastic-vram.md) LLM server, to be shrunk | between requests | between requests | when idle and that one has requests |
| elastic LLM server, to be stopped | after draining | when idle, and only if the job cannot fit beside it even after other jobs end | when idle and that one has requests |
| batch job | only if `--preemptible` | never | never |
