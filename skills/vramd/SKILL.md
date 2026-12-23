---
name: vramd
description: Run GPU work through the vramd scheduler instead of starting it directly. Use before any command that loads a model or otherwise needs GPU memory (training, inference, rendering, benchmarks) on a machine where `vramd status` works, and when asked to check, queue, cancel or read the log of a GPU job.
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
| Long, or should outlive your session | `id=$(vramd submit --vram 20G --name NAME -- CMD)` |
| A person wants a card for themselves | `vramd hold --gpu 1` (only when they ask) |

- `--vram` is per card. Say what the job really needs, with some margin. Without
  it the job waits for a completely empty card.
- Set `--ram` and `--cpus` when the job needs more than the defaults. They are
  hard limits: going over `--ram` gets the job killed.
- `--gpus 2` for two cards, `--no-gpu` for CPU-only work, `--gpu 1` only if it
  must be that card.
- `--after ok:ID` (submit) waits for a job of yours; `--array 0-9%2` runs tasks
  (`$VRAMD_ARRAY_INDEX`) two at a time. Each task is a job of its own, with ids
  counting up from the one printed; `cancel` ends one task.
- `--time 2h` sets a time limit; the job is stopped when it ends (state
  `timeout`). A user's limits may refuse a request: read the message.
- `--requeue` (submit) for work that can restart from a checkpoint.
- Do not set `CUDA_VISIBLE_DEVICES` yourself; the job receives it. Do not pass
  `--class interactive` for your own jobs; that class is for a person waiting.

`run` returns the command's exit code. Exit 2 with a `vramd:` message means
vramd itself refused or failed. `never fits` means this machine cannot satisfy
the request: ask for less, do not retry as is.

## Follow a submitted job

```sh
vramd logs "$id" -f      # blocks until the job ends
vramd status --json | jq ".jobs[] | select(.id == $id) | {state, detail}"
```

`logs` works for submitted jobs only. `logs -f` exits 0 even when the job failed: always check `state` (`done` or
`failed`) before reporting success. `status` keeps the last 100 ended jobs; for
older ones use `vramd history --json` (`--state`, `--before ID` for the next
page), where a cancelled job is `cancelled` rather than `failed`.

`vramd why "$id"` says why a job waits, and its fair-share score.

```sh
vramd cancel "$id"
```

Cancel only jobs you submitted, unless the user asks for another one.

## If your own model is served through vramd

Your requests keep that server busy, and a batch job can only take its card
after the server has been quiet for `idle_yield_s`.

- Do not poll `status` in a loop: every turn is a new request and resets the
  idle timer, so your job may never start.
- Submit, then either end your turn or block in one `vramd logs -f` call.
- While the job holds the card your next request waits, and gets `503` after
  `max_hold_s`. For longer jobs, submit and end your turn.
- Never stop or restart the LLM server yourself; vramd does it.
- A gate may need a key (`401` without): `vramd key new` (shown once), sent as
  `Authorization: Bearer`. Keep it secret; `vramd key revoke ID` removes it.
