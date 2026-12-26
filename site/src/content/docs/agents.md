---
title: For agents
description: Make coding agents use vramd, and keep their commands from taking the terminal down.
---

## Claude Code

Each user turns the plugin on once. After installing the package:

```sh
claude plugin install vramd --marketplace /usr/share/vramd
```

Without the package, use `--marketplace typangaa/vramd`. New sessions then have:

- A skill that tells Claude when to go through vramd and how.
- A hook that runs every shell command of Claude in a systemd scope of its own.

The hook matters because systemd-oomd, on by default on Ubuntu desktops, kills a
whole unit when memory is under pressure. All windows of a terminal multiplexer
are often one unit, so one hungry command started outside vramd could end every
session. With the hook, that command is a unit by itself. It sets no limits, does
not change the command, and does nothing inside a vramd job or without systemd.
Commands you type yourself are not covered; use `vramd run` for those.

To turn it off: `claude plugin disable vramd`.

If you copied the skill to `~/.claude/skills/vramd` before, remove that copy.

## Other agents

Point them at
[`SKILL.md`](https://github.com/typangaa/vramd/blob/main/plugins/vramd/skills/vramd/SKILL.md)
from `AGENTS.md`.
