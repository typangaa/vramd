#!/usr/bin/env bash
# Runs once in the guest as root: alice gets vramd in user mode with a fake machine.
set -euo pipefail
. /root/lib.sh

install -d /etc/vramd
cat >/etc/vramd/probe.json <<'JSON'
{"gpus":[{"index":0,"uuid":"GPU-0","total_mib":24000,"free_mib":24000},
         {"index":1,"uuid":"GPU-1","total_mib":24000,"free_mib":24000}],
 "ram_total_mib":64000,"ram_available_mib":60000,"cpus":16}
JSON

unit=/home/alice/.config/systemd/user
for d in /home/alice/.local /home/alice/.local/bin /home/alice/.config \
    /home/alice/.config/systemd "$unit" "$unit/vramd.service.d"; do
    install -d -o alice -g alice "$d"
done
install -o alice -g alice -m 755 /root/vramd.bin /home/alice/.local/bin/vramd
install -o alice -g alice -m 644 /root/vramd.service "$unit/"
# ExecStop keeps the daemon alive while a reboot ends the jobs, the order that
# must not fail them.
printf '[Service]\nEnvironment=VRAMD_FAKE_PROBE=/etc/vramd/probe.json\nExecStop=/bin/sleep 3\n' \
    >"$unit/vramd.service.d/test.conf"

# Lingering starts alice's systemd manager now and on every boot.
loginctl enable-linger alice
wait_for "alice's user manager" as alice systemctl --user daemon-reload
as alice systemctl --user enable --now vramd
