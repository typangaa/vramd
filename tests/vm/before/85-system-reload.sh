# Reading /etc/vramd/config.toml again: for admins and `systemctl reload`, whole or
# not at all, and without disturbing anyone.
trap sys_reset EXIT
sys_config </dev/null
pid=$(systemctl show -p MainPID --value vramd)
config() { { cat /root/config.saved; cat; } >/etc/vramd/config.toml; }
two=$(ssubmit alice --gpus 2 -- sleep 600)
swait "$two" running

config <<'TOML'
[limits.user.bob]
max_queued = 1
[limits.group.grp-a]
max_gpus = 1
TOML
out=$(sys bob admin reload 2>&1) && fail "bob reloaded it"
grep -q 'only an admin' <<<"$out" || fail "reload: $out"
# As root through the unit, although the daemon is not.
systemctl reload vramd
out=$(ssubmit alice --gpus 2 -- true 2>&1) && fail "the group's limit was not applied"
grep -q 'above your limit of 1 cards' <<<"$out" || fail "limit: $out"
sleep 2
eq "her job goes on" "$(sjob "$two" state)" running

# A bad file fails the reload, for a reason that is told, and changes nothing.
refused_reload() {
    systemctl reload vramd 2>/dev/null && fail "reloaded: $1"
    out=$(sys carol admin reload 2>&1) && fail "carol reloaded: $1"
    grep -qF "$1" <<<"$out" || fail "expected $1: $out"
}
config <<<'nonsense'
refused_reload 'invalid config'
sed 's/^admin_group.*/admin_group = "no-such-group"/' /root/config.saved >/etc/vramd/config.toml
refused_reload 'no group no-such-group'
sed 's/:8788/:8789/' /root/config.saved >/etc/vramd/config.toml
refused_reload '[daemon] dashboard'
chmod 600 /etc/vramd/config.toml
refused_reload 'Permission denied'
chmod 644 /etc/vramd/config.toml
out=$(ssubmit alice --gpus 2 -- true 2>&1) && fail "a refused file was applied"

# Whoever may write to the directory can put another file in its place.
chmod g+w /etc/vramd
out=$(sys root doctor || true)
chmod g-w /etc/vramd
grep -q '^FAIL .*and its directories' <<<"$out" || fail "doctor: $out"

# Who is an admin changes at once.
sed '/^admin_group/d' /root/config.saved >/etc/vramd/config.toml
sys carol admin reload
sys carol admin reload 2>/dev/null && fail "carol is still an admin"
cp /root/config.saved /etc/vramd/config.toml
systemctl reload vramd
sys carol admin reload
gid=$(getent group vramd-admin | cut -d: -f3)
sed "s/^admin_group.*/admin_group = \"$gid\"/" /root/config.saved >/etc/vramd/config.toml
systemctl reload vramd
sys carol admin reload
cp /root/config.saved /etc/vramd/config.toml
systemctl reload vramd
eq "same daemon" "$(systemctl show -p MainPID --value vramd)" "$pid"

# drain --preempt: her job may not be stopped, so it is named and stays.
sys bob drain 0 --preempt 2>/dev/null && fail "bob drained a card"
grep -q "^job $two of alice " <<<"$(sys carol drain 0 --preempt)" || fail "not named"
eq "her job is left to finish" "$(sjob "$two" state)" running
sys carol undrain 0
sys carol cancel "$two"
again=$(ssubmit alice --gpu 0 --requeue -- sleep 600)
swait "$again" running
eq "nobody left" "$(sys carol drain 0 --preempt)" ""
swait "$again" queued
sys carol undrain 0
swait "$again" running
