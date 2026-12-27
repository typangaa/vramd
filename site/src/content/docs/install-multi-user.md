---
title: Multi-user mode
description: Install vramd as a system service with a root helper so several users can share one machine.
---

:::note
2.0 is a release candidate; the latest release is 1.0.0, so build the package from source until 2.0 is released.
:::

## Debian package

On Debian or Ubuntu, install the package from a release, or build it. Building
needs a C compiler (`sudo apt install build-essential`) and Rust 1.85 or later
from [rustup.rs](https://rustup.rs); the one in Ubuntu 24.04 is older.

```sh
git clone https://github.com/typangaa/vramd && cd vramd
cargo build --release --locked
scripts/build-deb.sh                       # target/vramd_<version>_<arch>.deb
sudo apt install ./target/vramd_*.deb
```

It creates the `vramd` user, installs `/etc/vramd/config.toml`, and enables and
starts `vramd` and `vramd-helper`. A binary built this way needs a glibc at least
as new as the build machine's; the release package holds a static binary.

- **Upgrade:** install the newer package. Both services restart; running jobs
  keep running and the database and your config stay. To be able to go back, first
  [back up](backup-and-restore.md) the database and keep the old package:
  `sudo apt install --allow-downgrades ./OLD.deb`, then restore the copy if the
  old version refuses the database.
- **Check a download:** `gh attestation verify FILE --repo typangaa/vramd` proves
  that GitHub built it from this repository; `sbom.json` lists its dependencies.
- **Remove:** `apt remove vramd` stops both services (installing again enables
  them again). Jobs already running keep
  running, unmanaged (the removal names them). Data, config and the user stay.
- **Purge:** `apt purge vramd` also deletes `/var/lib/vramd`, `/var/log/vramd`,
  `/etc/vramd` (everything in it) and the `vramd` user and group.
- **Reboot:** both services start again; see [restarts](restarts-and-reboots.md).

## Manual installation

Without the package, as root:

```sh
install -m 755 vramd /usr/bin/vramd
install -m 644 packaging/system/vramd.sysusers /usr/lib/sysusers.d/vramd.conf && systemd-sysusers
install -m 644 packaging/system/*.service /etc/systemd/system/
install -d /etc/vramd    # optional config.toml
systemctl daemon-reload && systemctl enable --now vramd-helper vramd
```

## Admins

Then, to make some users admins:

```toml
# /etc/vramd/config.toml
[daemon]
admin_group = "vramd-admin"    # the group must exist
```

```sh
sudo groupadd vramd-admin && sudo usermod -aG vramd-admin alice
sudo systemctl reload vramd    # alice logs in again to get the group
sudo vramd doctor              # check the installation
sudo vramd check-config        # /etc/vramd/config.toml, with multi-user rules
```

## Permissions and isolation

How it behaves:

- The kernel says who is asking. You see and act on your own jobs. Others'
  running jobs show as occupancy only (cards, VRAM, RAM, CPUs, state), and
  acting on their id answers `no such job`. The web interface
  shows the names of all jobs to every local user unless `[daemon] web_names = false`.
- Admins are root and the members of `admin_group` (none by default). They see
  everything, cancel any job, use `--priority` above 0, drain cards, reload the
  configuration and back up the database. Root and system accounts cannot submit jobs.
- A job runs with your uid, the primary group you submitted with, your other
  groups from the user database, and your working directory and environment,
  with only its granted cards, in `vramd-job-N.service`. `run` and `hold` move
  the client into `vramd-run-N.scope` first.
- Read logs with `vramd logs`; the files are not readable directly.
- A `/proc` mounted with `hidepid=2` hides other users' processes from the
  daemon, so `run` and `hold` are refused.
