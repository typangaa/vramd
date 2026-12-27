# Device enforcement: host-wide ACLs on the stand-in nodes of 60-helper-devices.
alice=$(id -u alice)
dev=/dev/vramd-fake
conf=/etc/systemd/system/vramd-helper.service.d/test.conf
cp "$conf" /root/test.conf.saved
probe() { runuser -u "$1" -- python3 /usr/local/lib/probe.py; }
in_session() { as "$1" env -u DBUS_SESSION_BUS_ADDRESS systemd-run --user --quiet --pipe --wait python3 /usr/local/lib/probe.py; }
looks() { printf 'nvidiactl %s\nnvidia0 %s\nnvidia1 %s' "$@"; }
all=$(looks ENXIO ENXIO ENXIO)
closed=$(looks EACCES EACCES EACCES)
card_a=$(looks ENXIO ENXIO EACCES)
devices() { helper "{\"verb\":\"devices\",\"cards\":$1}"; }
acls() { python3 -c 'import os,sys; print([os.listxattr(p) for p in sys.argv[1:]])' $dev/*; }

eq "reply when off" "$(devices '{}')" '{"ok":true,"offset":0,"len":0}'
eq "modes when off" "$(stat -c %a $dev/* | sort -u)" 666
eq "ACLs when off" "$(acls)" '[[], [], []]'

sed -i '/^ExecStart=\/usr/ s/$/ --enforce-devices --always carol/' "$conf"
helper_restart
eq "alice without a lease" "$(probe alice)" "$closed"
eq "alice from systemd-run --user" "$(in_session alice)" "$closed"
eq "bob" "$(probe bob)" "$closed"
eq "always user" "$(probe carol)" "$all"
eq "daemon user" "$(probe vramd)" "$all"
eq "mode and owner" "$(stat -c '%a %u %g' $dev/* | sort -u)" "660 0 0"

refused '{"verb":"devices","cards":{"GPU-a":[0]}}'
refused '{"verb":"devices","cards":{"GPU-a":[999]}}'
refused '{"verb":"devices","cards":{"GPU-a":["alice"]}}'

lease="{\"GPU-a\":[$alice],\"GPU-b\":[]}"
[[ $(devices "$lease") == *'"enforced":true'* ]] || fail "not enforced"
devices "$lease" >/dev/null
eq "alice with a lease" "$(probe alice)" "$card_a"
eq "with a lease, from systemd-run --user" "$(in_session alice)" "$card_a"
eq "bob next to it" "$(probe bob)" "$closed"
eq "always user next to it" "$(probe carol)" "$all"
chmod 660 $dev/*
eq "after chmod" "$(probe alice)" "$card_a"

eq "release" "$(devices '{}')" '{"ok":true,"offset":0,"len":0,"enforced":true}'
eq "alice after the lease" "$(probe alice)" "$closed"
eq "always user after it" "$(probe carol)" "$all"

devices "$lease" >/dev/null
old=$(systemctl show -p MainPID --value vramd-helper)
kill -9 "$old"
restarted() { [ "$(systemctl show -p MainPID --value vramd-helper)" != "$old" ] && helper '{"verb":"show"}'; }
wait_for "helper to restart" restarted
eq "lease after kill -9" "$(probe alice)" "$card_a"
devices '{}' >/dev/null
eq "revoked after kill -9" "$(probe alice)" "$closed"

remake() { rm "$dev/nvidia$1" && mknod -m 666 "$dev/nvidia$1" c 195 "$1"; }
remake 0
eq "a new node is open" "$(probe alice | sed -n 2p)" "nvidia0 ENXIO"
helper_restart
eq "closed after restart" "$(probe alice)" "$closed"
remake 0 && chmod 660 $dev/nvidia0
helper_restart
eq "always user, closed new node" "$(probe carol)" "$all"
remake 0 && remake 1
devices "$lease" >/dev/null
eq "new nodes with a lease" "$(probe alice)" "$card_a"
eq "new nodes, bob" "$(probe bob)" "$closed"

echo victim >/etc/vramd/victim && chmod 600 /etc/vramd/victim
rm $dev/nvidia1 && ln -s /etc/vramd/victim $dev/nvidia1
refused '{"verb":"devices","cards":{}}'
eq "link target" "$(stat -c %a /etc/vramd/victim)" 600
eq "link target ACL" "$(python3 -c 'import os; print(os.listxattr("/etc/vramd/victim"))')" '[]'
eq "the rest is revoked" "$(probe alice | head -n 2)" "$(looks EACCES EACCES EACCES | head -n 2)"
rm $dev/nvidia1 && mknod -m 666 $dev/nvidia1 c 195 1

devices '{}' >/dev/null
out=$(/usr/local/bin/vramd doctor --dev $dev) || true
[[ $out != *'every user can open'* ]] || fail "doctor, closed nodes: $out"
[[ $out != *'others than root'* ]] || fail "doctor, directories: $out"
chmod 666 $dev/nvidia0
if out=$(/usr/local/bin/vramd doctor --dev $dev); then fail "doctor accepted an open node: $out"; fi
[[ $out == *'every user can open: nvidia0'* ]] || fail "doctor: $out"
echo "$out" | sed 's/^/  doctor| /'

devices '{}' >/dev/null
