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

# `systemctl reload` applies a config, and fails on a bad one, without a restart.
config=/home/alice/.config/vramd
install -d -o alice -g alice "$config"
pid=$(as alice systemctl --user show -p MainPID --value vramd)
printf '[limits]\nmax_gpus = 1\n' >"$config/config.toml"
as alice systemctl --user reload vramd
out=$(submit --gpus 2 -- true 2>&1) && fail "the limit was not applied"
grep -q 'above your limit' <<<"$out" || fail "limit: $out"
echo nonsense >"$config/config.toml"
as alice systemctl --user reload vramd 2>/dev/null && fail "nonsense was accepted"
: >"$config/config.toml"
as alice systemctl --user reload vramd
rm "$config/config.toml"
eq "same daemon" "$(as alice systemctl --user show -p MainPID --value vramd)" "$pid"
