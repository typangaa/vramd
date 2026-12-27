---
title: Single-user mode
description: Install and run vramd as a single user with cargo install and a systemd user unit.
---

:::note
2.0 is a release candidate; the latest release is 1.0.0, so build the package from source until 2.0 is released.
:::

Install vramd for your own user account and run it in a terminal or as a systemd user service.
Building needs a C compiler (`sudo apt install build-essential`) and Rust 1.82 or
later from [rustup.rs](https://rustup.rs); the one in Ubuntu 24.04 is older.

```sh
cargo install --git https://github.com/typangaa/vramd --locked --root ~/.local
vramd daemon                       # in a terminal, or as a service:
```

```sh
# from a clone of the repository
install -D -m 644 -t ~/.config/systemd/user packaging/vramd.service
systemctl --user enable --now vramd
```

The unit expects the binary in `~/.local/bin`. To keep jobs running while you
are logged out, `loginctl enable-linger`.
