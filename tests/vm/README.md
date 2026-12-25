# VM tests

```sh
tests/vm/run.sh
```

Builds the release binary, boots an Ubuntu 24.04 cloud image under QEMU/KVM,
runs `before/*.sh`, reboots, runs `after/*.sh` and `deb/*.sh`, shuts the VM down and exits
non-zero if any script failed. Real root, systemd and several users; nothing on
the host needs sudo.

Needs `/dev/kvm`, `qemu-system-x86_64`, `qemu-img`, `ssh`, `python3`, `curl`.
The first run downloads the image (about 600 MB) into `~/.cache/vramd-vm/` and
checks it against the published SHA256SUMS. Delete the image there to get a newer
one.

## Writing a test

Add `before/NN-name.sh` or `after/NN-name.sh`. Each runs in the guest as root
with `bash -euo pipefail`, has 120 s, and passes if it exits 0. Scripts run in
name order on the same machine; to carry a value over the reboot, write it under
`/root`. [`lib.sh`](lib.sh) has `as USER CMD...`, `eq`, `wait_for`, `submit`,
`job` and `job_state`, and for system mode `sys USER ARGS...` (vramd), `ssubmit`,
`sjob` and `swait`.

Users: `alice` (runs vramd in user mode, set up by `setup.sh`), `bob`, `carol`
(in `sudo`). The GPUs are a fake probe in `/etc/vramd/probe.json`.

The `*-helper*` scripts cover system mode: they install the units from
`packaging/system/`, talk to `vramd helper` as the `vramd` user, and use stand-in
device nodes under `/dev/vramd-fake`. The `*-system*` scripts then run the daemon
in system mode, with `carol` as admin through the group `vramd-admin`: jobs and
restarts, per-user limits and what each user is told (85), a config reload and
`drain --preempt` (85-system-reload), gate keys (86), the
web interface (87), device enforcement driven by the daemon (88), LLM servers as
system and user units (89) and ports held by another user (90).

The `deb/*.sh` scripts test the Debian package. `run.sh` builds two with
`scripts/build-deb.sh` from the same binary, the current version and one with
`+vmtest2` appended (`VRAMD_DEB_VERSION`), and copies them to `/root/deb/`.
`00-reset.sh` removes the manual install of the earlier scripts; then the scripts
install the package, upgrade it (the job store, its history and the edited
config must survive, both services restart), remove it (data stays) and purge it
(data, config and the `vramd` user go). They run `/usr/bin/vramd` by setting
`VRAMD_PATH` for `sys`.

## Settings

| Variable | Meaning | Default |
|---|---|---|
| `VRAMD_BIN` | test this binary instead of building one | |
| `VRAMD_VM_MEM`, `VRAMD_VM_CPUS` | guest size | `4G`, `4` |
| `VRAMD_VM_CACHE` | images and VM disks | `~/.cache/vramd-vm` |
| `VRAMD_VM_KEEP` | keep the disk, key and console log of the run | off |

The binary is built on the host, so the host's glibc must not be newer than the
guest's (2.39). Otherwise build a static one and set `VRAMD_BIN`.
