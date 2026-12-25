---
title: Draining a card
description: Stop scheduling new work on a GPU, list drained cards, optionally preempt, and resume scheduling.
---

Admins can take a card out of rotation for maintenance or debugging.

```sh
vramd drain 1 --reason "fan noise"   # admin: no new work on card 1 (index or UUID)
vramd drain                          # list drained cards
vramd undrain 1
```

Nothing running is stopped. A card stays drained over restarts. To empty it
sooner:

```sh
vramd drain 1 --preempt --reason "new fan"
```

This also stops the LLM servers on the card, once their requests are done (at
most `drain_timeout_s`), and preempts `--preemptible` jobs; those with
`--requeue` keep their place in the queue. Other jobs run to their end, and the
command names them. A server comes back only after `undrain`. If the daemon
restarts before a server has stopped, give the command again.
