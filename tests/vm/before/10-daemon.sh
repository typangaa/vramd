# The daemon runs as alice's user service, and only alice can talk to it.
eq service "$(as alice systemctl --user is-active vramd)" active
eq enabled "$(as alice systemctl --user is-enabled vramd)" enabled
wait_for "daemon socket" as alice vramd status
eq cards "$(as alice vramd status | grep -c '^gpu')" 2
socket=/run/user/$(id -u alice)/vramd.sock
if as bob vramd --socket "$socket" status 2>/dev/null; then fail "bob reached alice's daemon"; fi
