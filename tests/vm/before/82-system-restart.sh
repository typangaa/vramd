# Restarts and crashes of the daemon and the helper keep jobs and leases.
job=$(ssubmit alice --gpu 0 -- sh -c 'echo up; exec sleep 715')
short=$(ssubmit alice --no-gpu -- sh -c 'sleep 4; exit 5')
sys alice run --no-gpu --cpus 1 --ram 200M -- sh -c 'sleep 12; exit 9' >/tmp/run 2>&1 &
runner=$!
sys alice hold --gpu 1 >/tmp/hold 2>&1 &
holder=$!
running() { [ "$(sys carol status --json | grep -c '"state": "running"')" = "$1" ]; }
wait_for "all running" running 4
pid=$(pgrep -fx 'sleep 715')

# Ends while the daemon is away; the unit keeps the result.
systemctl stop vramd
sleep 5
systemctl start vramd
wait_for "daemon" sys alice status
swait "$short" failed
eq "status kept" "$(sjob "$short" detail)" "exit 5"

systemctl kill --kill-whom=main -s KILL vramd
wait_for "daemon back" sys alice status
wait_for "leases kept" running 3

daemon=$(systemctl show -p MainPID --value vramd)
systemctl restart vramd-helper
wait_for "helper" helper '{"verb":"show"}'
eq "the daemon was left alone" "$(systemctl show -p MainPID --value vramd)" "$daemon"

# Without the helper: said so, nothing starts, nothing is lost.
systemctl stop vramd-helper
degraded() { sys bob status | grep -q '^ERROR: the helper cannot be asked'; }
wait_for "degraded" degraded
waiting=$(ssubmit bob --no-gpu -- true)
sleep 2
eq "nothing starts" "$(sjob "$waiting" state)" queued
running 3 || fail "a job was given up: $(sys carol status)"
systemctl start vramd-helper
swait "$waiting" done
if degraded; then fail "still degraded"; fi

eq "same process" "$(pgrep -fx 'sleep 715')" "$pid"
eq "log" "$(sys alice logs "$job")" up
code=0; wait "$runner" || code=$?
eq "run's exit code" "$code" 9
kill -0 "$holder" || fail "the holder died: $(cat /tmp/hold)"
pkill -INT -f '^/usr/local/bin/vramd hold' || true
pkill -TERM -f '^/usr/local/bin/vramd hold' || true
wait "$holder" || true
sys alice cancel "$job"
swait "$job" cancelled
wait_for "units reaped" no_units
