---
title: Arrays and dependencies
description: Submit indexed job arrays with concurrency limits and chain jobs with --after dependencies.
---

Use `--array` to run a range of indexed tasks and `--after` to wait for earlier jobs or arrays.

```sh
a=$(vramd submit --array 0-9%2 -- ./render.sh)    # $VRAMD_ARRAY_INDEX is 0..9
vramd submit --after ok:$a --no-gpu -- ./merge.sh
```

`ok:ID` waits for success, `any:ID` for the end; at most 8, your own jobs only.
`ok` on an array's id means every task. A job that can then never start fails
with `never runs`. Each array task is a job with its own id, the first being the
one printed; `cancel` ends one task, and `cancel --array` with any of those ids
ends all unfinished ones at once.

Not implemented yet: array tasks have plain numeric ids.
