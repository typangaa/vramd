# run and hold in system mode: the client is moved into a limited scope.
eq "exit code" "$(sys alice run --no-gpu --cpus 1 --ram 200M -- sh -c 'exit 7' 2>/dev/null; echo $?)" 7
out=$(sys alice run --gpu 0 --cpus 1 --ram 200M -- sh -c 'g=$(cut -d: -f3 /proc/self/cgroup); echo ${g##*/}
    cat /sys/fs/cgroup$g/memory.max; id -un; python3 /usr/local/lib/probe.py' 2>/dev/null)
[[ $(head -n1 <<<"$out") == vramd-run-*.scope ]] || fail "not in a scope: $out"
eq "inside" "$(tail -n +2 <<<"$out")" "209715200
alice
nvidiactl ENXIO
nvidia0 ENXIO
nvidia1 EPERM"
# A hold with a command is limited like a job, by the defaults.
limit=$(sys alice hold --gpu 1 -- sh -c 'cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max' 2>/dev/null)
eq "hold limit" "$limit" $((8192 << 20))

# Ctrl-C from a terminal reaches the whole foreground group.
cat >/usr/local/lib/ctrlc.py <<'PY'
import os, signal, subprocess, sys, time
flag, argv = sys.argv[1], sys.argv[2:]
child = subprocess.Popen(argv, start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
while not os.path.exists(flag):
    time.sleep(0.1)
os.killpg(child.pid, signal.SIGINT)
print(child.wait(timeout=20))
PY
chmod 644 /usr/local/lib/ctrlc.py
ctrlc() { runuser -u alice -- python3 /usr/local/lib/ctrlc.py "$1" /usr/local/bin/vramd "${@:2}"; }
rm -f /tmp/up
eq "Ctrl-C of run" "$(ctrlc /tmp/up run --no-gpu --cpus 1 --ram 200M -- sh -c 'touch /tmp/up; exec sleep 712')" 130

# A hold without a command keeps the client itself in the scope.
rm -f /tmp/go
ctrlc /tmp/go hold --gpu 1 >/tmp/hold &
holder=$!
held() { grep -q . <(systemctl list-units --no-legend 'vramd-run-*') && sys alice status | grep 'running  *hold ' >/dev/null; }
wait_for "hold" held
client=$(pgrep -f '^/usr/local/bin/vramd hold --gpu 1$')
[[ $(cat /proc/$client/cgroup) == */vramd-run-*.scope ]] || fail "the holder was not adopted"
behind=$(ssubmit bob --gpu 1 -- true)
sleep 2
eq "behind a hold" "$(sjob "$behind" state)" queued
if sys bob status | grep -E 'alice|hold'; then fail "bob sees what holds"; fi
touch /tmp/go
wait "$holder"
eq "Ctrl-C of hold" "$(cat /tmp/hold)" 0
swait "$behind" done
rm -f /tmp/go /tmp/hold

# Cancelling ends everything the command started; so does killing the client.
for how in cancel kill; do
    sys alice run --gpu 0 --cpus 1 --ram 200M -- sh -c 'sleep 713 & sleep 714' >/tmp/run 2>&1 &
    runner=$!
    wait_for "children" pgrep -fx 'sleep 714'
    id=$(sys alice status --json | python3 -c 'import json,sys; print(next(j["id"] for j in json.load(sys.stdin)["jobs"] if j["state"] == "running"))')
    if [ $how = cancel ]; then
        sys alice cancel "$id"
        code=0; wait "$runner" || code=$?
        eq "exit after cancel" "$code" 143
    else
        pkill -KILL -f '^/usr/local/bin/vramd run'
        wait "$runner" || true
    fi
    ended() { ! pgrep -fx 'sleep 71[34]' >/dev/null; }
    wait_for "children to end after $how" ended
    wait_for "job over" no_units
done
wait_for "units reaped" no_units
