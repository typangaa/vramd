# remove stops the services and keeps data; purge deletes data, config and the user.
VRAMD_PATH=/usr/bin/vramd
export DEBIAN_FRONTEND=noninteractive

dpkg -r vramd
[ ! -e /usr/bin/vramd ] || fail "binary left"
if systemctl is-active vramd vramd-helper >/dev/null; then fail "still running"; fi
if systemctl is-enabled vramd vramd-helper >/dev/null 2>&1; then fail "still enabled"; fi
[ ! -e /run/vramd/vramd.sock ] || fail "socket left"
[ -f /var/lib/vramd/vramd.db ] || fail "remove deleted the job store"
grep -qx '# edited by the admin' /etc/vramd/config.toml || fail "remove deleted the config"
getent passwd vramd >/dev/null || fail "remove deleted the user"

# Installed again after a removal, it runs again, with what was kept.
dpkg -i "$(ls /root/deb/vramd_*vmtest2*.deb)"
wait_for "daemon after a reinstall" sys alice status
systemctl is-enabled vramd-helper vramd >/dev/null || fail "not enabled after a reinstall"
grep -qx '# edited by the admin' /etc/vramd/config.toml || fail "reinstall replaced the config"

# A unit the admin disabled stays so over an upgrade.
systemctl disable --now vramd
dpkg -i "$(ls /root/deb/vramd_*.deb | grep -v vmtest2)"
if systemctl is-enabled vramd >/dev/null 2>&1; then fail "the upgrade enabled a disabled unit"; fi

dpkg -P vramd
for path in /var/lib/vramd /var/log/vramd /etc/vramd; do
    [ ! -e "$path" ] || fail "purge left $path"
done
if getent passwd vramd >/dev/null; then fail "purge left the user"; fi
if getent group vramd >/dev/null; then fail "purge left the group"; fi
eq "package" "$(dpkg-query -W -f='${db:Status-Abbrev}' vramd 2>/dev/null || echo gone)" gone
