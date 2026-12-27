---
title: Data, backup and restore
description: How vramd stores state in SQLite, retention and log limits, live backups, and restore steps.
---

The database `vramd.db` holds jobs, keys (hashed) and drains. Ended jobs and
their logs are deleted after `history_days` (30; 0 keeps them), an array's
together once its last task is that old. A job whose log
passes `max_log` (1G; 0 for no limit) is stopped. If the database cannot be
written (full disk), nothing new is accepted or started and `status` says so. If
vramd itself dies meanwhile, a job it had just stopped shows as `failed`, without
the reason. A damaged database is refused, never replaced by an empty one.

`vramd admin backup FILE` writes a consistent copy, and checks it, while the
daemon goes on scheduling; FILE must not exist. It contains job environments, so keep it private. Logs are not
included. The daemon writes the file, so in multi-user mode it must be somewhere
the sandboxed service can write:

```sh
sudo vramd admin backup /var/lib/vramd/backup.db
sudo mv /var/lib/vramd/backup.db /root/vramd-backup.db
```

For a copy every night, run both lines from root's crontab, with a new name for each.

To restore, stop the daemon, put the copy in place of `vramd.db`, delete
`vramd.db-wal` and `vramd.db-shm`, and start it. In multi-user mode the file
must belong to `vramd:vramd`.
