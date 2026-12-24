# Restarts and crashes of the daemon and the helper keep jobs and leases.
# Whatever fails, leave no job or client behind for the scripts that follow.
cleanup() {
    set +e
    rm -f /tmp/run-flag
    pkill -f '^/usr/local/bin/vramd (hold|run)'
    systemctl start vramd-helper vramd
    systemctl stop 'vramd-job-*.service' 'vramd-run-*.scope'
}
trap cleanup EXIT
job=$(ssubmit alice --gpu 0 -- sh -c 'echo up; exec sleep 715')
short=$(ssubmit alice --no-gpu -- sh -c 'sleep 8; exit 5')
# The run ends when the flag file is removed, not after a time.
touch /tmp/run-flag
sys alice run --no-gpu --cpus 1 --ram 200M -- sh -c 'while [ -e /tmp/run-flag ]; do sleep 1; done; exit 9' >/tmp/run 2>&1 &
runner=$!
sys alice hold --gpu 1 >/tmp/hold 2>&1 &
holder=$!
running() { [ "$(sys carol status --json | grep -c '"state": "running"')" = "$1" ]; }
wait_for "all running" running 4
pid=$(pgrep -fx 'sleep 715')

# Ends while the daemon is away; the unit keeps the result.
systemctl stop vramd
ended() { ! unit_is "$short" running; }
wait_for "the short job to end while the daemon is away" ended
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
degraded() { sys bob status | grep '^ERROR: the helper cannot be asked' >/dev/null; }
wait_for "degraded" degraded
waiting=$(ssubmit bob --no-gpu -- true)
sleep 2
eq "nothing starts" "$(sjob "$waiting" state)" queued
running 3 || fail "a job was given up: $(sys carol status)"
systemctl start vramd-helper
swait "$waiting" done
if degraded; then fail "still degraded"; fi

# Cancelled while the helper is away for a moment: it still gets its SIGTERM.
polite=$(ssubmit bob --no-gpu -- sleep 716)
wait_for "it to start" pgrep -fx 'sleep 716'
sleep 1
systemctl stop vramd-helper
sys bob cancel "$polite"
systemctl start vramd-helper
swait "$polite" cancelled
eq "ended by SIGTERM" "$(sjob "$polite" detail)" "cancelled, exit 143"

# A helper that is restarted while it starts a job does not fail the job.
ids=
for i in $(seq 0 9); do
    ids="$ids $(ssubmit bob --no-gpu -- true)"
    sleep "0.0$i"
    systemctl reset-failed vramd-helper 2>/dev/null || true
    systemctl restart vramd-helper
done
for id in $ids; do swait "$id" done; done
rm /tmp/run-flag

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
