---
title: Clients on other machines
description: Reach an LLM gate from other machines, through an SSH tunnel or over the network with keys.
---

Three ways to let another machine use a server behind vramd. In each, the server
itself listens on loopback only; `vramd doctor` says so if it does not.

| | Local clients | Other machines | Traffic between them |
|---|---|---|---|
| SSH tunnel | no key | need SSH access, no key | encrypted |
| `remote_listen` | no key | need a key | not encrypted |
| one keyed address | need a key | need a key | not encrypted |

## SSH tunnel

Nothing listens on the network. Leave the gate on loopback:

```toml
listen = "127.0.0.1:8080"
auth = "none"                 # needed in multi-user mode, where keys are the default
```

On the other machine, forward a free port and point its clients at
`http://127.0.0.1:18080`:

```sh
ssh -NT -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 \
    -L 127.0.0.1:18080:127.0.0.1:8080 gpu-box
```

Run it from a systemd unit with `Restart=always` to keep it up. If only the GPU
machine can log in to the other one, start it there with
`-R 127.0.0.1:18080:127.0.0.1:8080` instead.

The gate then answers only to the names `127.0.0.1`, `localhost` and `[::1]`. In
a container these are the container itself, so a client there cannot use the
tunnel of its host as it is: use one of the ways below.

## A second address with keys

Programs on this machine need no key, all others do:

```toml
listen = "127.0.0.1:8080"
auth = "none"
remote_listen = "192.168.1.10:8080"
```

With the same port, `remote_listen` must name this machine's own address: `0.0.0.0`
includes loopback, which `listen` has already. If the address is not there yet,
for example while the network starts, `vramd status` says so and vramd keeps
trying. Give the machine a fixed address.

Make a key and give it to the client, as its OpenAI API key:

```sh
vramd key new
curl -H "Authorization: Bearer $KEY" http://192.168.1.10:8080/v1/models
```

Make one for each machine, so that one can be revoked alone.

## One address with keys

`listen = "0.0.0.0:8080"` with `auth = "key"` asks everyone for a key, also on this
machine. Multi-user mode refuses such an address without keys.

## On the network

Keys and prompts are sent as they are, over plain HTTP. On a network you do not
trust, use the tunnel, a VPN, or a TLS proxy in front. Let the firewall admit only the
machines that need it, for example `ufw allow from 192.168.1.20 to any port 8080
proto tcp`. Whoever has a key can call every route of the server except those that
vramd uses to resize it.
