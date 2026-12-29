---
name: vramd
description: Run GPU work and heavy CPU/RAM work through the vramd scheduler instead of starting it directly. Use before any command that loads a model, needs GPU memory (training, inference, rendering, benchmarks) or needs many cores or more than about 8 GB of RAM (Blender builds and bakes, large arrays), on a machine where `vramd status` works, and when asked to check, queue, cancel or read the log of a GPU job.
---

# vramd

One daemon hands out GPUs, CPU threads and RAM. Other people's jobs and an LLM
server may be using the cards, so go through the queue.

## Check first

```sh
vramd status --json
```

If this fails with `cannot reach the daemon`, say so and ask. Do not start the
daemon or edit its config on your own, and do not quietly run the GPU job
without it.

`gpus[]` shows free memory, `services[]` the LLM servers, `jobs[]` what is
queued and running (`detail` says why a job waits or how it ended).

## Pick the command

| Work | Command |
|---|---|
| Finishes within your tool timeout | `vramd run --vram 8G -- CMD` |
| Heavy on RAM or CPU, no GPU | the same with `--no-gpu --ram 60G --cpus 16` |
| Long, or should outlive your session | `id=$(vramd submit --vram 20G --name NAME -- CMD)` |
| A person wants a card for themselves | `vramd hold --gpu 1` (only when they ask) |

- Do not start heavy work directly in the terminal: under memory pressure
  systemd-oomd can kill the terminal and every session in it. `run` and `submit`
  both give the command a unit of its own.
- `--vram` is per card. Say what the job really needs, with some margin. Without
  it the job waits for a completely empty card.
- Set `--ram` and `--cpus` when the job needs more than the defaults. They are
  hard limits: going over `--ram` gets the job killed.
- `--gpus 2` for two cards, `--no-gpu` for CPU-only work, `--gpu 1` only if it
  must be that card.
- `--after ok:ID` (submit) waits for a job of yours; `--array 0-9%2` runs tasks
  (`$VRAMD_ARRAY_INDEX`) two at a time. Each task is a job of its own, with ids
  counting up from the one printed; `cancel` ends one task, `cancel --array ID`
  all unfinished ones, and `wait --array` waits for all.
- Give each job a `--time`, about twice what you expect (`--time 2h`): it is
  stopped at the limit (state `timeout`). A short job may pass a larger waiting
  one only when vramd knows when the jobs ahead end; otherwise even a 1 GB job
  waits behind them. Leave it out if you cannot estimate the time. A user's
  limits may refuse a request: read the message.
- `--requeue` (submit) for work that can restart from a checkpoint. If saving
  one after SIGTERM takes more than 30 s, say so with `--grace 5m` (10m at most
  unless the admin allows more); do not ask for more than saving needs.
- Do not set `CUDA_VISIBLE_DEVICES` yourself; the job receives it. Do not pass
  `--class interactive` for your own jobs; that class is for a person waiting.

`run` returns the command's exit code. Exit 2 with a `vramd:` message means
vramd itself refused or failed. `never fits` means this machine cannot satisfy
the request: ask for less, do not retry as is.

## Let vramd deal with the LLM server

vramd decides on its own whether a job waits, runs beside a smaller LLM server or
needs it stopped, holds the server's requests meanwhile and brings it back. That
is normal: do not ask the user first, avoid the server's card or cancel jobs
because of it. Your part is to ask for what the job really needs, as too much is
what gets a server stopped:

- Leave the card to vramd; it takes a free one first.
- Not measured yet: run one job alone, then size the rest at its peak plus about
  25 %. For VRAM use `nvidia-smi --query-compute-apps=pid,used_memory --format=csv`
  while it runs; for RAM, in bytes and with file cache:
  `vramd run ... -- sh -c 'CMD; c=$?; cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.peak; exit $c'`
- Many jobs that each need much RAM: a few at a time (`--array 0-9%2`).

## Follow a submitted job

```sh
vramd wait "$id"                 # silent until the job ends; one line on stderr
vramd wait "$id" --timeout 9m    # give up before your tool timeout does
vramd wait "$id" --array         # every task of its array
```

`wait` exits 0 only when the job (with `--array`: every task) is done; else
with the job's own exit code, or 1 when it has none (killed, cancelled before
it ran). Exit 2 with a `vramd:` message means the wait timed out ("has not ended
yet") or vramd failed: the job may still be running, so do not report an end.

Read the log only when you need what the job printed, and only as much as you
need: `vramd logs "$id" | tail -n 50` (submitted jobs only). `logs -f` streams
all of it and exits 0 even when the job failed.

`status` keeps the last 100 ended jobs; for older ones use `vramd history --json`
(`--state`, `--before ID` for the next page), where a cancelled job is
`cancelled` rather than `failed`. A running job whose `detail` says `using N MiB
of M MiB declared` needs a larger `--vram` next time.

`vramd why "$id"` says why a job waits, its fair-share score and, if the jobs in its way have time limits, when it
is expected to start (`estimated_start_at` in `status --json`; `null` means unknown, not soon).

```sh
vramd cancel "$id"
```

Cancel only jobs you submitted, unless the user asks for another one. The same
goes for a queued job you want to change: `vramd edit "$id" --vram 12G --time 3h`
keeps its place (do not cancel and submit again), and `vramd park "$id"` keeps it
from starting until `vramd unpark "$id"`.

## If your own model is served through vramd

Your requests keep that server busy. A batch job that fits beside a smaller
server (`min_vram`) starts between two requests; one that needs it stopped waits
until the server has been quiet for `idle_yield_s`. `vramd why "$id"` then says
that the server is in use.

- Do not poll `status` in a loop: every turn is a new request and resets the
  idle timer, so your job may never start.
- Submit, then either end your turn or block in one `vramd wait "$id"` call.
- While the job holds the card your next request waits, and gets `503` after
  `max_hold_s`. For longer jobs, submit and end your turn.
- Never stop or restart the LLM server yourself; vramd does it.
- `vramd drain` and `vramd admin reload` are the admin's, and `drain --preempt`
  stops other people's work: only when the user asks.
- A gate may need a key (`401` without): `vramd key new` (shown once), sent as
  `Authorization: Bearer`. Keep it secret; `vramd key revoke ID` removes it.
