# The daemon drives --enforce-devices: a lease opens its holder's card, the end
# closes it, and restarts of the daemon or the helper change nothing.
conf=/etc/systemd/system/vramd-helper.service.d/test.conf
cp "$conf" /root/test.conf.saved
restore() {
    set +e
    systemctl start vramd-helper vramd
    sys_reset
    cp /root/test.conf.saved "$conf"
    rm -f /dev/vramd-fake/nvidiactl /dev/vramd-fake/nvidia0 /dev/vramd-fake/nvidia1
    mknod -m 666 /dev/vramd-fake/nvidiactl c 195 255
    mknod -m 666 /dev/vramd-fake/nvidia0 c 195 0
    mknod -m 666 /dev/vramd-fake/nvidia1 c 195 1
    systemctl daemon-reload && systemctl restart vramd-helper
}
trap restore EXIT
sed -i '/^ExecStart=\/usr/ s/$/ --enforce-devices/' "$conf"
systemctl daemon-reload && systemctl restart vramd-helper
wait_for "helper socket" helper '{"verb":"show"}'
sys_restart

probe() { runuser -u "$1" -- python3 /usr/local/lib/probe.py; }
looks() { printf 'nvidiactl %s\nnvidia0 %s\nnvidia1 %s' "$@"; }
closed=$(looks EACCES EACCES EACCES)
card_a=$(looks ENXIO ENXIO EACCES)
card_b=$(looks ENXIO EACCES ENXIO)
is() { [ "$(probe "$1")" = "$2" ]; }
# now WHAT USER EXPECTED: eventually.
now() {
    for _ in $(seq 100); do
        is "$2" "$3" && return 0
        sleep 0.2
    done
    eq "$1" "$(probe "$2")" "$3"
}
now "alice with no lease" alice "$closed"
now "bob with no lease" bob "$closed"

# A submitted job can open its card from its first instruction, and no other.
id=$(ssubmit alice --gpu 0 -- python3 /usr/local/lib/probe.py)
swait "$id" done
eq "inside the job" "$(sys alice logs "$id")" "$card_a"
now "after it ended" alice "$closed"
# So can an attached command.
eq "inside run" "$(sys alice run --gpu 0 --cpus 1 --ram 200M -- python3 /usr/local/lib/probe.py 2>/dev/null)" "$card_a"
now "after the run" alice "$closed"

# Two users, a card each.
a=$(ssubmit alice --gpu 0 -- sleep 600)
b=$(ssubmit bob --gpu 1 -- sleep 600)
swait "$a" running
swait "$b" running
now "alice holds card 0" alice "$card_a"
now "bob holds card 1" bob "$card_b"
now "carol holds nothing" carol "$closed"

sys_restart
sleep 6
eq "alice, daemon restarted" "$(probe alice)" "$card_a"
eq "bob, daemon restarted" "$(probe bob)" "$card_b"
systemctl restart vramd-helper
wait_for "helper" helper '{"verb":"show"}'
sleep 6
eq "alice, helper restarted" "$(probe alice)" "$card_a"
eq "bob, helper restarted" "$(probe bob)" "$card_b"
# A node made anew is open to all, until the daemon next says who holds what.
rm /dev/vramd-fake/nvidia0 && mknod -m 666 /dev/vramd-fake/nvidia0 c 195 0
now "a new node is closed again" carol "$closed"
now "a new node, for its holder" alice "$card_a"

# The end of a job closes its card, also when the daemon was away for it.
sys bob cancel "$b"
swait "$b" cancelled
now "bob after cancel" bob "$closed"
eq "alice next to it" "$(probe alice)" "$card_a"
systemctl stop vramd
systemctl stop "vramd-job-$a.service"
eq "while the daemon is away" "$(probe alice)" "$card_a"
systemctl start vramd
wait_for "daemon" sys alice status
now "after the daemon is back" alice "$closed"

# A server of alice's would find its card closed, and doctor says so.
sys_config <<'TOML'
[[service]]
name = "mine"
gpus = [1]
vram = "20000M"
listen = "127.0.0.1:8810"
backend = "127.0.0.1:8811"
control = { systemd = "alice-llm.service", user = "alice" }
TOML
said=$(sys root doctor || true)
grep -q 'warn .*"mine" runs as alice.*--always alice' <<<"$said" || fail "doctor: $said"
