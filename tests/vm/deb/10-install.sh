# The package installs the units, the user and the config, and both services run.
VRAMD_PATH=/usr/bin/vramd
export DEBIAN_FRONTEND=noninteractive
base=$(ls /root/deb/vramd_*.deb | grep -v vmtest2)
dpkg -i "$base"

for f in /usr/bin/vramd /usr/lib/systemd/system/vramd.service /usr/lib/systemd/system/vramd-helper.service \
    /usr/lib/sysusers.d/vramd.conf /etc/vramd/config.toml /usr/share/doc/vramd/copyright; do
    [ -f "$f" ] || fail "missing $f"
done
[ ! -e /usr/lib/modprobe.d/vramd.conf ] || fail "the modprobe example must not be active"
grep -qx /etc/vramd/config.toml <(dpkg-query -W -f='${Conffiles}\n' vramd | cut -d' ' -f2) || fail "no conffile"
eq "user" "$(getent passwd vramd | cut -d: -f1,6)" "vramd:/var/lib/vramd"

wait_for "helper" systemctl is-active vramd-helper
wait_for "daemon" systemctl is-active vramd
# An ordinary user reaches the daemon.
systemctl is-enabled vramd-helper vramd >/dev/null || fail "not enabled"
# The unit is active before the socket is bound.
wait_for "status as bob" sys bob status
eq "socket" "$(stat -c '%U:%G %a' /run/vramd/vramd.sock)" "vramd:vramd 666"
eq "state dir" "$(stat -c '%U %a' /var/lib/vramd)" "vramd 700"

systemctl reload vramd || fail "cannot reload the packaged config"

# A job runs through the helper.
id=$(ssubmit alice --no-gpu -- true)
done_jobs() { sys alice history --json | python3 -c 'import json,sys; print(sum(j["state"] == "done" for j in json.load(sys.stdin)))'; }
has_done() { [ "$(done_jobs)" -ge "$1" ]; }
wait_for "job $id done" has_done 1
# Installing again changes nothing.
dpkg -i "$base"
systemctl is-active vramd-helper vramd >/dev/null || fail "not active after reinstall"
