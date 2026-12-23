# The daemon runs as alice's user service, and only alice can talk to it.
eq service "$(as alice systemctl --user is-active vramd)" active
eq enabled "$(as alice systemctl --user is-enabled vramd)" enabled
wait_for "daemon socket" as alice vramd status
eq cards "$(as alice vramd status | grep -c '^gpu')" 2
socket=/run/user/$(id -u alice)/vramd.sock
# bob has no vramd of his own yet, and may not run hers.
install -m 755 /root/vramd.bin /usr/local/lib/vramd-probe
as bob /usr/local/lib/vramd-probe --version >/dev/null || fail "bob cannot run the client: test is wrong"
out=$(as bob /usr/local/lib/vramd-probe --socket "$socket" status 2>&1) && fail "bob reached alice's daemon: $out"
grep -q 'Permission denied' <<<"$out" || fail "bob was turned away for another reason: $out"
rm /usr/local/lib/vramd-probe
