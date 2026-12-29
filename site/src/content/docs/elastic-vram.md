---
title: Elastic VRAM
description: Shrink a running LLM server instead of stopping it when a job needs part of its card.
---

With `min_vram`, `resize` and `restore`, a server that can change its VRAM while
running (Strata's `POST /v1/vram`) is shrunk to make room for a job instead of
being stopped, and grown back when nobody waits:

```toml
min_vram = "7G"              # per card, like vram
resize = { http = { path = "/v1/vram", body = '{"reserve_mib": {free_mib}}' } }
restore = { http = { path = "/v1/vram", body = '{"reserve_mib": null}' } }
```

A server that shrinks goes on answering, so a batch job need not wait until it
has been idle for `idle_yield_s`: it waits for the requests in flight. New ones
are held meanwhile, for a batch job at most 30 seconds; then they go on, and
vramd shrinks the server in the first moment without a request, or tries a hold
again later. Only a job that does not fit beside the smallest size, by its GPU
memory, RAM or CPUs, needs the server stopped, and a batch job then waits until
it is idle. A batch job that would fit there once other jobs have ended waits for
those instead.

## Who does what

| vramd | The LLM server |
|---|---|
| Queues jobs and counts VRAM, RAM and CPUs | Changes its VRAM when asked |
| Decides whether to shrink the server, stop it, or wait for other jobs | Saves its conversations before it exits, if it can |
| Lets requests in flight finish and holds new ones | Loads a saved conversation when it continues |
| Starts the job, then restores or starts the server and lets requests through | |

A server that cannot shrink or save still works behind the gate: it is stopped
and started again, and reads its prompts anew.

## Example: one card, three jobs

Qwen4-35B-A3B on Strata, on one RTX 4090, with the settings above. Strata keeps
the model's experts in RAM and uses VRAM as a cache for them. Shrinking makes
that cache smaller; the conversations stay on the card. Measured with four
requests running all the time, beside jobs that only held their memory:

| Job | Server's VRAM | Job started after | Each request |
|---|---|---|---|
| none | 23.5 GB | | about 100 tokens/s |
| `vramd submit --vram 12G` | 10.7 GB | 1.6 s | about 80 tokens/s |
| `vramd submit --vram 15G` | 7.7 GB | 5.3 s | about 55 tokens/s |

`vramd submit --vram 20G` does not fit beside `min_vram`, so the server had to stop:

1. The job waited until the server had been idle for `idle_yield_s` (60 s here).
2. vramd stopped the server, which first wrote its conversations to disk.
3. The job ran. New requests would have waited at the gate, up to `max_hold_s`.
4. vramd started the server again; it answered 23.5 s later, most of that spent
   loading the model.
5. When a conversation continues, Strata looks for the saved copy that matches
   the start of the prompt, and reads only the rest.

`vramd why ID` says what a job is waiting for.

## Details

It needs `systemd` control. Requests are held during a resize, and clients cannot
reach the resize path through the gate. vramd measures the result; a server that
refuses or does not get there is stopped instead (for a batch job, once it is
idle). `vramd status` shows current
and full size. Sharing a card is not free: with a Strata server and a CUDA job
both computing on one RTX 4090, each ran at roughly half speed. Beside a job
that only held 12 GiB, Strata wrote 10 to 17% slower and read prompts at half
speed.

Strata's own `/unload` and `/load` would change its VRAM without vramd knowing.
Keep clients from them:

```toml
block_paths = ["/unload", "/load", "/v1/unload", "/v1/load"]
```

## Strata: keep conversations over a stop

Shrinking leaves Strata's conversations alone, but stopping it for a large job
does not. To have them back afterwards instead of reading every prompt again, let
it save them to disk (`args` of its profile) and give it time to do so (its unit):

```
--conversation-spill-persist
```

```ini
[Service]
KillMode=mixed
```

Without `KillMode=mixed` systemd ends the engine together with its server, before
anything is saved. This needs engine 0.1.94 or later. A saved conversation is of use only to
the same model and settings; when the disk space is used up, the one unused for
longest goes first. In a test with six
conversations of 20,000 tokens all six came back, in 0.6 to 1.6 seconds each.

Strata's `/metrics` shows under `conversation_cache` whether the cache is large
enough. When `parked` equals `slots` while `bytes` is well below `budget_mib`,
raise `--conversation-cache-slots`; when `disk_mib` nears `disk_cap_mib`, raise
`--conversation-spill-mib`. Count more RAM for it in the service's `ram`.

## Several cards

A server on several cards is shrunk on all of them together, also when a job
wants only one, and grows back when all have room. A hook gets one number for
all cards: `{target_mib}` is what the server should use on each, `{free_mib}`
what it should leave free on each. The latter is counted on the card with the
most room, so that no card is left with less than was planned; where something
else is on a card, the server ends up smaller there. If it cannot get that small
and refuses, it is stopped instead; a hook with `{target_mib}` avoids this.
