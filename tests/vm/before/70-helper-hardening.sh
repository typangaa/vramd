# Regressions found in review.
alice=$(id -u alice)
bob=$(id -u bob)
ms() { echo $(($(date +%s%N) / 1000000)); }

# A reused job id neither shows nor appends to another user's log.
ok "$(start_job 501 "$bob" / '[]' '["echo","BOB-PRIVATE"]')"
wait_for job unit_is 501 exited
eq "log size in show" "$(unit_field 501 log_bytes)" 12
eq "log owner and mode" "$(stat -c '%U %a' "/var/log/vramd/501.$bob.log")" "root 600"
ok '{"verb":"reap","id":501,"kind":"job"}'
ok "$(start_job 501 "$alice" / '[]' '["sh","-c","cat /proc/self/fd/1; echo mine"]')"
wait_for job unit_is 501 exited
if job_log 501 | grep -q BOB-PRIVATE; then fail "alice got bob's log"; fi
eq "bob's log is untouched" "$(job_log 501 bob)" BOB-PRIVATE
# The same job run again appends.
ok '{"verb":"reap","id":501,"kind":"job"}'
ok "$(start_job 501 "$alice" / '[]' '["echo","again"]')"
wait_for job unit_is 501 exited
[[ $(job_log 501) == *mine*again ]] || fail "a requeued job should append: $(job_log 501)"
drop 501
ok "{\"verb\":\"reap\",\"id\":501,\"kind\":\"job\",\"drop_log\":$bob}"

# No stop timeout of "for ever", and no job without limits.
job=$(start_job 502 "$alice" / '[]' '["true"]')
refused "${job/\"grace_s\":5/\"grace_s\":0}"
refused "${job/\"cpus\":1/\"cpus\":0}"
refused "${job/\"ram_mib\":200/\"ram_mib\":0}"

# Adoption: no zombies, no parents, no missing limits unless it is a bare hold.
adopt() {
    printf '{"verb":"adopt","id":%s,"uid":%s,"pid":%s,"bare_hold":%s,"grant":{"class":"batch","gpus":[],"limits":{"cpus":%s,"ram_mib":%s,"cpu_list":[]}}}' \
        "$1" "$alice" "$2" "${3:-false}" "${4:-1}" "${4:-200}"
}
cat >/usr/local/lib/family.py <<'PY'
import os, time
child = os.fork()
if child == 0:
    os._exit(0)
print(child, flush=True)
time.sleep(60)
PY
chmod 644 /usr/local/lib/family.py
setpriv --reuid=alice --regid=alice --init-groups python3 /usr/local/lib/family.py >/tmp/zombie </dev/null 2>&1 &
parent=$!
wait_for "zombie" test -s /tmp/zombie
t=$(ms)
refused "$(adopt 503 "$(cat /tmp/zombie)")"
[ $(($(ms) - t)) -lt 3000 ] || fail "refusing a zombie took too long"
refused "$(adopt 503 "$parent")"
kill "$parent"
setpriv --reuid=alice --regid=alice --init-groups sleep 705 >/dev/null 2>&1 </dev/null &
pid=$!
wait_for "process" pgrep -fx 'sleep 705'
refused "$(adopt 504 "$pid" false 0)"
ok "$(adopt 504 "$pid" true 0)"
eq "adopted" "$(cut -d: -f3 "/proc/$pid/cgroup")" /vramd.slice/vramd-run-504.scope
# A unit that exists is not replaced.
setpriv --reuid=alice --regid=alice --init-groups sleep 706 >/dev/null 2>&1 </dev/null &
other=$!
wait_for "process" pgrep -fx 'sleep 706'
refused "$(adopt 504 "$other")"
kill "$other"
ok '{"verb":"reap","id":504,"kind":"run"}'

# A process stuck in the kernel (here: writing to a frozen filesystem) cannot be
# killed. Reaping it gives up soon, and blocks nobody meanwhile.
truncate -s 64M /root/frozen.img && mkfs.ext4 -qF /root/frozen.img
mkdir -p /mnt/frozen && mount -o loop /root/frozen.img /mnt/frozen && chmod 777 /mnt/frozen
fsfreeze -f /mnt/frozen
trap 'fsfreeze -u /mnt/frozen 2>/dev/null || true' EXIT
ok "$(start_job 505 "$alice" / '[]' '["touch","/mnt/frozen/f"]')"
stuck() { ps -o stat= -C touch | grep -q '^D'; }
wait_for "job stuck in the kernel" stuck
t=$(ms)
helper '{"verb":"reap","id":505,"kind":"job"}' >/tmp/reap &
reap=$!
sleep 1
start=$(ms)
ok "$(start_job 507 "$alice" / '[]' '["true"]')"
[ $(($(ms) - start)) -lt 2000 ] || fail "a stuck reap delayed a start"
wait "$reap"
[[ $(cat /tmp/reap) == *'still deactivating'* ]] || fail "reap of a stuck job: $(cat /tmp/reap)"
[ $(($(ms) - t)) -lt 15000 ] || fail "reap waited too long"
fsfreeze -u /mnt/frozen
wait_for "reap to succeed once the job can die" ok '{"verb":"reap","id":505,"kind":"job"}'
drop 505
drop 507
umount /mnt/frozen
# Callers that never read do not keep their slots.
ok "$(start_job 508 "$alice" / '[]' '["head","-c","2000000","/dev/zero"]')"
wait_for job unit_is 508 exited
cat >/usr/local/lib/hog.py <<PY
import socket, time
held = []
for i in range(32):
    s = socket.socket(socket.AF_UNIX)
    s.connect("/run/vramd-helper/sock")
    s.sendall(b'{"verb":"log","id":508,"uid":$alice,"max":1048576}\n')
    held.append(s)
time.sleep(60)
PY
chmod 644 /usr/local/lib/hog.py
runuser -u vramd -- python3 /usr/local/lib/hog.py </dev/null >/dev/null 2>&1 &
hog=$!
sleep 13
reply=$(printf '{"verb":"show"}' | timeout 8 runuser -u vramd -- python3 /usr/local/lib/helper-client.py) ||
    fail "the helper is stuck"
[[ $reply == '{"ok":true'* ]] || fail "show: ${reply:0:200}"
kill "$hog" 2>/dev/null || true
drop 508

# Members of a refused group get no job; an unknown group stops the helper.
conf=/etc/systemd/system/vramd-helper.service.d/test.conf
cp "$conf" /root/test.conf.saved
sed -i '/^ExecStart=\/usr/ s/$/ --refuse-group grp-a/' "$conf"
systemctl daemon-reload && systemctl restart vramd-helper
wait_for "helper socket" helper '{"verb":"show"}'
refused "$(start_job 509 "$alice" / '[]' '["true"]')"
ok "$(start_job 510 "$bob" / '[]' '["true"]')"
wait_for job unit_is 510 exited
ok "{\"verb\":\"reap\",\"id\":510,\"kind\":\"job\",\"drop_log\":$bob}"
sed -i 's/--refuse-group grp-a/--refuse-group no-such-group/' "$conf"
systemctl daemon-reload && systemctl restart vramd-helper
failed() { journalctl -u vramd-helper | grep -q 'no group no-such-group'; }
wait_for "helper to refuse to run" failed
cp /root/test.conf.saved "$conf"
systemctl daemon-reload && systemctl reset-failed vramd-helper && systemctl restart vramd-helper
wait_for "helper socket" helper '{"verb":"show"}'
