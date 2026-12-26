---
title: LLM servers
description: Put a local LLM server behind vramd's HTTP gate so it yields GPUs to jobs and resumes afterwards.
---

Run the server on one port, describe it to vramd, and point clients at vramd's
port. [All settings](settings.md) lists every setting.

```toml
[[service]]
name = "llm"
control = { systemd = "llama-server.service" }   # a user unit; or { command = { start = [..], stop = [..] } }
gpus = [0]
vram = "20G"                 # what it really uses, see nvidia-smi
listen = "127.0.0.1:8090"    # clients connect here
backend = "127.0.0.1:8080"   # the server listens here
resident = true              # loaded whenever no job waits for its cards
```

Without `resident` it starts on the first request. Before it is stopped,
in-flight requests may finish, up to `drain_timeout_s`; then they are cut off.
While it is away, requests wait up to `max_hold_s`, then get `503` with
`Retry-After`. A server that has not begun to answer after `response_timeout_s`
gives `504`; streaming answers are not cut. A server that stops answering its
health check is stopped and started again. Stopping a server loses its KV cache,
unless the server saves it.

Only requests that use the server count for `idle_yield_s`. `GET` and `HEAD`,
such as a web page that polls `/metrics` or a client that lists the models, are
forwarded but do not keep jobs away. A server that works on after it has
answered a `POST`, while the client polls it with `GET`, therefore looks idle.
`block_paths` lists routes that no client may call.

A loopback gate answers only requests whose `Host` is `127.0.0.1`, `localhost`
or `[::1]`.

See also: [Elastic VRAM](elastic-vram.md), [Gate keys](gate-keys.md),
[Clients on other machines](llm-remote-clients.md), and [Multi-user LLM servers](llm-servers-multi-user.md).
