---
title: Using it
description: Commands, flags, environment variables, exit codes, waiting, holding cards, and shutdown grace periods.
---

Common commands for submitting, watching, holding, and cancelling jobs.

## Commands

```sh
vramd run --vram 8G -- blender -b scene.blend -a    # wait, then run here
vramd submit --vram 20G --requeue -- python train.py   # prints the job id
vramd hold --gpu 1 -- UnrealEditor                  # this card is mine
vramd status                                        # --json for scripts
vramd why 12                                        # why it waits, or how it ended
vramd logs 12 -f                                    # submitted jobs only
vramd wait 12 --timeout 2h                          # silent until it ends; --array
vramd cancel 12
vramd cancel --array 20      # every unfinished task of the array
vramd park 12                                       # keep it from starting; unpark
vramd edit 12 --vram 12G --time 3h                  # change a job that waits
vramd history --state failed                        # --before ID: next page
vramd usage --days 30                               # GPU-hours and CPU-hours
```

## Flags

| Flag | Meaning | Default |
|---|---|---|
| `--vram 8G` | VRAM per card | whole, empty card |
| `--gpu 0,1` / `--gpus 2` / `--no-gpu` | which or how many cards | one card |
| `--cpus 8`, `--ram 32G` | reserved and enforced | the daemon's `[defaults]` |
| `--class batch\|interactive` | priority class | `batch` |
| `--priority N` | order within a class; above 0 needs an admin; below 0 goes after the others | 0 |
| `--time 2h` | time limit (`45s`, `90m`, `2h`, `3d`, `1-12`); then stopped, state `timeout` | from limits, else none |
| `--grace 5m` | `run`, `submit`: time between SIGTERM and SIGKILL | `grace_s` (30s) |
| `--name NAME` | shown in `status` | command name |
| `--preemptible` | may be stopped for a more important request | off |
| `--requeue` | `submit`: queue again after preemption or a reboot | off |
| `--after ok:ID,any:ID` | `submit`: wait for jobs | |
| `--array 0-99%4` | `submit`: one job per index, at most 4 at once | |

## What a job gets

Jobs get `CUDA_VISIBLE_DEVICES`, `VRAMD_GPUS` and `VRAMD_JOB_ID`. A `submit`
job takes the environment and directory of the shell that submitted it. `run`
returns the command's exit code; 2 with a `vramd:` message means vramd refused
or failed. A job is `done` only if its command exited 0. A request that can
never fit on this machine or under your limits is refused at once.

## Waiting for a job

`wait` blocks until a job has ended, also over a daemon restart, and prints one
line on stderr. It exits 0 if the job is done, else with the job's exit code (1
if it has none), and 2 if vramd failed or `--timeout` passed. `--array` waits for
every task of the job's array.

## Changing a queued job

`park` keeps a queued job from starting until `unpark`. While parked it claims
nothing, so others pass it, but its waiting time counts on and it keeps its
place. A job that an admin parked can be unparked only by an admin. (`hold` is
something else: it takes a card for a person.)

`edit` changes `--vram` (0: whole cards), `--gpu` or `--gpus`, `--cpus`, `--ram`,
`--time` and `--priority` of a queued job, under the same rules as `submit`. What
is refused changes nothing. The command, its environment and dependencies cannot
change: cancel the job and submit another.

Both work on `run` and `hold` while they wait, and with `--array` on every queued
task of an array. A job that has started cannot be changed or suspended: stopped
processes would keep their VRAM. Use `--requeue` with checkpoints instead.

## VRAM is not enforced

`--vram` is not enforced. A running job that shares its cards and holds clearly
more on one than it declared (over 10%, at least 512 MiB) says so in its detail:
`using 14200 MiB of 8192 MiB declared`.

## Holding a card

`hold` takes the named cards without asking for them to be empty, is not limited
in CPU or RAM unless it runs a command in multi-user mode, and lasts as long as
its command, or until Ctrl-C.

## Stopping and grace

A job that is told to leave (cancel, time limit, preemption) gets SIGTERM, and
SIGKILL after `grace_s` (30).
`--grace 5m` (`run`, `submit`) gives one job longer, or shorter, for example to
save a checkpoint. It may be at most `max_grace` (10 minutes unless configured;
`grace_s` is always allowed) and never above 1 hour. The card stays taken for
that long, also when someone more important is waiting for it, and in multi-user
mode a machine that is shutting down waits as long for such a job.
