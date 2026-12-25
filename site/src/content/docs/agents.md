---
title: For agents
description: Install the bundled skill file so coding agents use vramd for GPU jobs.
---

[`skills/vramd/SKILL.md`](https://github.com/typangaa/vramd/blob/main/skills/vramd/SKILL.md) tells a coding agent when to
go through vramd and how. For Claude Code, from a clone:

```sh
mkdir -p ~/.claude/skills && cp -r skills/vramd ~/.claude/skills/
```

Other agents: point them at that file from `AGENTS.md`.
