# Changelog

## 1.0.0

First release.

- Queue for GPU jobs with VRAM, CPU and RAM admission and cgroup limits:
  `run`, `submit`, `hold`, `status`, `logs`, `cancel`.
- HTTP gate in front of LLM servers: drain, stop, run the job, start again.
- Priority classes, preemption with requeue, multi-card jobs.
- Read-only dashboard and Prometheus metrics.

Tested on one machine with two RTX 4090s. In that test, with Qwen4-35B behind
the gate: a request sent during an 8 GiB, 30 second job was answered after
41 s, and the server was back 20 s after a `hold` ended.
