---
title: Logs and events
description: Inspect daemon events in the systemd journal and read individual job output with vramd logs.
---

`journalctl -u vramd -u vramd-helper` (single-user: `journalctl --user -u vramd`)
has a line for each change of a job, LLM server or drain, and for each error. It
has users, cards and reasons, but no job names, commands or environments.
`vramd logs ID` has a job's own output.
