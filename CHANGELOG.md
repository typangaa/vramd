# Changelog

## Unreleased

### Changed

- A request that can never fit (VRAM, cards, RAM, CPUs) is refused at once, exit
  2. A queued job that stops fitting fails after 10 seconds.
- `--vram 0`, `--ram 0`, `--cpus 0` and absurdly large values are refused, also
  by the daemon. `[defaults] ram`/`cpus` and a service's `vram` must be above 0.
- A `run` or `hold` with a command is `done` only if the command exits 0.
  Upgrade clients with the daemon: an older client reports no exit code, so its
  jobs end as `failed`.
- A job whose client leaves before it starts is `failed`, not `done`.

### Fixed

- Huge sizes no longer overflow the scheduler; release builds check overflow.
- One unreadable card, or a failing `nvidia-smi` or `systemctl`, no longer stops
  CPU-only grants, reaping or SIGKILL after grace.
- A second daemon on the same state directory is refused.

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
