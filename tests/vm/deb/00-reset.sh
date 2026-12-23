# Start from a machine without the manual system-mode install of before/*.sh, so
# that the units, binary and user come from the package alone.
systemctl stop vramd vramd-helper || true
# alice's own daemon holds the default web port, and the packaged config uses it.
as alice systemctl --user disable --now vramd
for unit in $(systemctl list-units --all --no-legend 'vramd-job-*' 'vramd-run-*' | cut -d' ' -f1); do
    systemctl stop "$unit" || true
done
rm -rf /etc/systemd/system/vramd.service /etc/systemd/system/vramd-helper.service \
    /etc/systemd/system/vramd-helper.service.d /etc/systemd/system/multi-user.target.wants/vramd*.service \
    /usr/local/bin/vramd /etc/vramd/config.toml /var/lib/vramd /var/log/vramd
# Only the fake GPUs stay: a drop-in for the packaged daemon.
install -d /etc/systemd/system/vramd.service.d
printf '[Service]\nEnvironment=VRAMD_FAKE_PROBE=/etc/vramd/probe-system.json\n' \
    >/etc/systemd/system/vramd.service.d/test.conf
if getent passwd vramd >/dev/null; then userdel vramd; fi
if getent group vramd >/dev/null; then groupdel vramd; fi
systemctl daemon-reload
