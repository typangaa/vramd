# System mode through the daemon: jobs run as their owner, others learn nothing.
groupadd vramd-admin && usermod -aG vramd-admin carol
cat >/etc/vramd/config.toml <<'TOML'
[daemon]
dashboard = "127.0.0.1:8788"
admin_group = "vramd-admin"
grace_s = 3
max_log = "1M"
TOML
sed 's/GPU-0/GPU-a/; s/GPU-1/GPU-b/' /etc/vramd/probe.json >/etc/vramd/probe-system.json
printf '[Service]\nEnvironment=VRAMD_FAKE_PROBE=/etc/vramd/probe-system.json\n' >/etc/systemd/system/vramd.service.d/test.conf
systemctl daemon-reload
systemctl start vramd
wait_for "system daemon" sys alice status
eq "socket" "$(stat -c '%U:%G %a' /run/vramd/vramd.sock)" "vramd:vramd 666"
eq "state dir" "$(stat -c '%U %a' /var/lib/vramd)" "vramd 700"

# As alice, with her groups, cwd, environment and only her card.
install -d -o alice -g alice /home/alice/work
id=$(cd /home/alice/work && runuser -u alice -- env SECRET=hunter2 PATH=/usr/bin:/bin /usr/local/bin/vramd submit --cpus 1 --ram 200M --gpu 0 \
    -- sh -c 'id; pwd; echo "secret=$SECRET cards=$CUDA_VISIBLE_DEVICES"; python3 /usr/local/lib/probe.py')
swait "$id" done
eq log "$(sys alice logs "$id")" "$(runuser -u alice -- id)
/home/alice/work
secret=hunter2 cards=GPU-a
nvidiactl ENXIO
nvidia0 ENXIO
nvidia1 EPERM"

# A running job of hers, full of things that must not leak.
id=$(cd /home/alice && runuser -u alice -- env SECRET=hunter2 PATH=/usr/bin:/bin /usr/local/bin/vramd submit --cpus 1 --ram 200M --gpu 0 \
    --name hush-name -- sh -c 'echo hush-output; exec sleep 8471.5; : hush-arg')
wait_for "output" sh -c "runuser -u alice -- /usr/local/bin/vramd logs $id | grep -q hush-output"
echo "$id" >/root/hush
leaks='hush|hunter2|alice|8471[.]5'
look() {
    sys bob status
    sys bob status --json
    sys bob history --json
    curl -sf http://127.0.0.1:8788/v1/status
    curl -sf http://127.0.0.1:8788/metrics
}
seen=$(look)
if grep -E "$leaks" <<<"$seen"; then fail "bob learnt something"; fi
grep -q 'running' <<<"$seen" || fail "bob should see that a card is taken: $seen"

for cmd in "logs" "logs -f" "cancel"; do
    # shellcheck disable=SC2086
    hers=$(sys bob $cmd "$id" 2>&1) && fail "bob could $cmd her job"
    # shellcheck disable=SC2086
    none=$(sys bob $cmd 99999 2>&1) || true
    eq "$cmd as for no job" "$hers" "$none"
    grep -q 'no such job' <<<"$hers" || fail "$cmd: $hers"
done

# Raw requests, claiming to be someone else.
cat >/usr/local/lib/raw.py <<'PY'
import socket, sys
method, path, body = sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else ""
s = socket.socket(socket.AF_UNIX)
s.settimeout(10)
s.connect("/run/vramd/vramd.sock")
s.sendall((f"{method} {path} HTTP/1.1\r\nhost: vramd\r\nx-vramd-uid: 0\r\ncontent-type: application/json\r\n"
           f"content-length: {len(body)}\r\nconnection: close\r\n\r\n{body}").encode())
out = b""
while chunk := s.recv(65536):
    out += chunk
head, _, body = out.decode().partition("\r\n\r\n")
print(head.split("\r\n")[0], body)
PY
chmod 644 /usr/local/lib/raw.py
raw() { runuser -u bob -- python3 /usr/local/lib/raw.py "$@"; }
seen=$(raw GET /v1/status; raw GET '/v1/history?limit=1000')
if grep -E "$leaks" <<<"$seen"; then fail "bob learnt something from the socket"; fi
for request in "DELETE /v1/jobs/ID" "POST /v1/jobs/ID/exit {\"code\":0}" "GET /v1/jobs/ID/log" \
    "GET /v1/jobs/ID/log?follow=true" "POST /v1/lease/ID {\"waiting\":false}"; do
    read -r method path body <<<"$request"
    hers=$(raw "$method" "${path/ID/$id}" $body)
    eq "raw $method $path" "$hers" "$(raw "$method" "${path/ID/99999}" $body)"
    grep -q '400.*no such job' <<<"$hers" || fail "$method $path: $hers"
done
[[ $(raw POST /v1/admin/backup '{"path":"/var/lib/vramd/copy"}') == *'only an admin'* ]] || fail "bob backed up"
eq "still running" "$(sjob "$id" state)" running

# Nor anywhere else on the machine.
unit=vramd-job-$id.service
pid=$(systemctl show -p MainPID --value $unit)
shown=$(runuser -u bob -- systemctl show --no-pager $unit)
grep -q "^MainPID=$pid$" <<<"$shown" || fail "bob cannot ask systemd at all: test is wrong"
if grep -E 'hush-output|hunter2' <<<"$shown"; then fail "in systemctl"; fi
seen=$(runuser -u bob -- ps -eww -o args=)
grep -q 'sleep 8471.5' <<<"$seen" || fail "bob's ps does not list her job: test is wrong"
if grep -q hunter2 <<<"$seen"; then fail "secret in ps"; fi
grep -q SECRET=hunter2 <(tr '\0' '\n' <"/proc/$pid/environ") || fail "no secret to hide: test is wrong"
if runuser -u bob -- cat "/proc/$pid/environ" 2>/dev/null; then fail "bob read her environment"; fi
for path in /var/lib/vramd /var/log/vramd /run/vramd-helper; do
    [ -d $path ] || fail "no $path to protect: test is wrong"
    if runuser -u bob -- ls $path 2>/dev/null; then fail "bob listed $path"; fi
done
grep -q 'hush-output' <<<"$(sys alice logs "$id")" || fail "alice lost her log"

# Priority and the backup are for admins: root and the configured group.
out=$(ssubmit bob --priority 1 --no-gpu -- true 2>&1) && fail "bob used priority"
grep -q 'needs an admin' <<<"$out" || fail "priority: $out"
swait "$(ssubmit carol --priority 1 --no-gpu -- true)" done
out=$(ssubmit root --no-gpu -- true 2>&1) && fail "root submitted a job"
grep -q 'cannot run as root' <<<"$out" || fail "root: $out"
grep -q hush-name <<<"$(sys carol status)" || fail "the admin sees no names"
grep -q hush-output <<<"$(sys carol logs "$id")" || fail "the admin sees no log"
grep -q hush-name <<<"$(sys root status)" || fail "root is no admin"
sys carol admin backup /var/lib/vramd/copy
[ -f /var/lib/vramd/copy ] && rm /var/lib/vramd/copy

# One user's connections are limited, and others are still served.
cat >/usr/local/lib/flood.py <<'PY'
import socket, time
held, open_ = [], 0
for _ in range(300):
    s = socket.socket(socket.AF_UNIX)
    s.connect("/run/vramd/vramd.sock")
    held.append(s)
time.sleep(1)
for s in held:
    s.setblocking(False)
    try:
        if s.recv(1) == b"":
            continue
    except BlockingIOError:
        open_ += 1
    except OSError:
        pass
print(open_, flush=True)
time.sleep(60)
PY
chmod 644 /usr/local/lib/flood.py
runuser -u bob -- python3 /usr/local/lib/flood.py >/tmp/flood </dev/null 2>&1 &
flood=$!
wait_for "flood" test -s /tmp/flood
eq "connections held" "$(cat /tmp/flood)" 128
sys alice status >/dev/null || fail "alice is shut out"
pkill -u bob -f flood.py
wait "$flood" || true
wait_for "bob is back" sys bob status

sys carol cancel "$id"
swait "$id" cancelled
eq detail "$(sjob "$id" detail)" "cancelled, exit 143"

# Ends that the unit reports.
id=$(ssubmit alice --no-gpu -- sh -c 'exit 3')
swait "$id" failed
eq "exit code" "$(sjob "$id" detail)" "exit 3"
# Also of those that end before systemd has seen their start through.
id=$(ssubmit alice --no-gpu --array 0-39 -- sh -c 'exit 3')
for task in $(seq "$id" $((id + 39))); do
    swait "$task" failed
    eq "exit code of $task" "$(sjob "$task" detail)" "exit 3"
done
id=$(sys alice submit --cpus 1 --ram 100M --no-gpu -- python3 -c 'x = bytearray(400 << 20)')
swait "$id" failed
grep -q 'out of memory' <<<"$(sjob "$id" detail)" || fail "oom: $(sjob "$id" detail)"
id=$(ssubmit alice --no-gpu -- sh -c 'head -c 2000000 /dev/zero; sleep 600')
swait "$id" failed
grep -q 'larger than max_log' <<<"$(sjob "$id" detail)" || fail "log: $(sjob "$id" detail)"
[ "$(sys alice logs "$id" | wc -c)" -ge 2000000 ] || fail "log cut short"
id=$(ssubmit alice --no-gpu -- sh -c 'echo one; sleep 1; echo two')
eq "follow" "$(sys alice logs -f "$id")" "one
two"
wait_for "units reaped" no_units

# A job's own grace is what its unit gets, through the helper; a whole array ends.
id=$(ssubmit alice --no-gpu --grace 20s -- sleep 600)
swait "$id" running
stop_timeout() { [ "$(systemctl show -p TimeoutStopUSec --value "vramd-job-$1.service")" = 20s ]; }
wait_for "its grace" stop_timeout "$id"
sys alice cancel "$id"
swait "$id" cancelled
id=$(ssubmit alice --no-gpu --array 0-3%2 -- sleep 600)
swait "$((id + 1))" running
sys alice cancel --array "$((id + 3))"
for task in 0 1 2 3; do swait "$((id + task))" cancelled; done
wait_for "units reaped" no_units
