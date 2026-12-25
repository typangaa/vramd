---
title: Elastic VRAM
description: Shrink a running LLM server instead of stopping it when a job needs part of its card.
---

With `min_vram`, `resize` and `restore`, a server that can change its VRAM while
running (Strata's `POST /v1/vram`) is shrunk to make room for a job instead of
being stopped, under the same yield rules, and grown back when nobody waits:

```toml
min_vram = "7G"              # per card, like vram
resize = { http = { path = "/v1/vram", body = '{"reserve_mib": {free_mib}}' } }
restore = { http = { path = "/v1/vram", body = '{"reserve_mib": null}' } }
```

It needs `systemd` control. Requests are held during a resize, and clients cannot
reach the resize path through the gate. vramd measures the result; a server that
refuses or does not get there is stopped instead. `vramd status` shows current
and full size. Sharing a card is not free: with a Strata server and a CUDA job
both computing on one RTX 4090, each ran at roughly half speed.

A server on several cards is shrunk on all of them together, also when a job
wants only one, and grows back when all have room. A hook gets one number for
all cards: `{target_mib}` is what the server should use on each, `{free_mib}`
what it should leave free on each. The latter is counted on the card with the
most room, so that no card is left with less than was planned; where something
else is on a card, the server ends up smaller there. If it cannot get that small
and refuses, it is stopped instead; a hook with `{target_mib}` avoids this.
