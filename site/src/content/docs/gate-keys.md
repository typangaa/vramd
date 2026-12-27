---
title: Gate keys
description: Protect an LLM gate with bearer keys, per-user request limits, and a backend API key file.
---

`auth = "key"` makes the gate answer `401` without a valid
`Authorization: Bearer KEY`, which OpenAI-style clients send; the header is not
passed on. It is off by default in single-user mode and on in multi-user mode.
Without keys the gate refuses browser requests from pages of other sites (by
`Origin` and `Sec-Fetch-Site`); pages served from
this machine, or by the server itself when opened by its IP address, still work.
A page opened by another host name does not: such a name can be pointed at any
machine.

```sh
vramd key new         # prints the key once, its number on stderr; only its hash is stored (100 per user)
vramd key list        # your keys (an admin: everyone's)
vramd key revoke 3    # stops working at once
```

Clients on this machine can do without a key while others need one: see
[Clients on other machines](llm-remote-clients.md).

One user's keys may have 8 requests held or running per service; more get `429`.
The health path needs no key.

The backend port is still open to anyone on the machine. To close that, start
the server with an API key of its own and give vramd the same key in
`backend_key_file`. vramd sends it with forwarded requests, health checks and
HTTP resize hooks. A new key needs a restart of the daemon.
