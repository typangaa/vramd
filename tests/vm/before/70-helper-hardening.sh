# Regressions found in review.
alice=$(id -u alice)
bob=$(id -u bob)
ms() { echo $(($(date +%s%N) / 1000000)); }

# A reused job id neither shows nor appends to another user's log.
ok "$(start_job 501 "$bob" / '[]' '["echo","BOB-PRIVATE"]')"
wait_for job unit_is 501 exited
eq "log size in show" "$(unit_field 501 log_bytes)" 12
eq "log owner and mode" "$(stat -c '%U:%G %a' "/var/log/vramd/501.$bob.log")" "bob:vramd 640"
ok '{"verb":"reap","id":501,"kind":"job"}'
ok "$(start_job 501 "$alice" / '[]' '["sh","-c","cat /proc/self/fd/1; echo mine"]')"
wait_for job unit_is 501 exited
if job_log 501 | grep BOB-PRIVATE >/dev/null; then fail "alice got bob's log"; fi
eq "bob's log is untouched" "$(job_log 501 bob)" BOB-PRIVATE
# The same job run again appends.
ok '{"verb":"reap","id":501,"kind":"job"}'
ok "$(start_job 501 "$alice" / '[]' '["echo","again"]')"
wait_for job unit_is 501 exited
[[ $(job_log 501) == *mine*again ]] || fail "a requeued job should append: $(job_log 501)"
drop 501
drop 501 bob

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
stuck() { ps -o stat= -C touch | grep '^D' >/dev/null; }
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
helper_restart
refused "$(start_job 509 "$alice" / '[]' '["true"]')"
# Nor does a process of theirs get cards by run or hold.
setpriv --reuid=alice --regid=alice --init-groups sleep 706 >/dev/null 2>&1 </dev/null &
grant='{"class":"interactive","gpus":[],"limits":{"cpus":1,"ram_mib":200,"cpu_list":[]}}'
reply=$(helper "{\"verb\":\"adopt\",\"id\":509,\"uid\":$alice,\"pid\":$!,\"grant\":$grant}")
kill $!
[[ $reply == *"may not have jobs"* ]] || fail "adopted: $reply"
ok "$(start_job 510 "$bob" / '[]' '["true"]')"
wait_for job unit_is 510 exited
drop 510 bob
sed -i 's/--refuse-group grp-a/--refuse-group no-such-group/' "$conf"
systemctl daemon-reload && systemctl restart vramd-helper
failed() { journalctl -u vramd-helper | grep 'no group no-such-group' >/dev/null; }
wait_for "helper to refuse to run" failed
cp /root/test.conf.saved "$conf"
helper_restart

# Jobs can reopen their output by name, as scripts do.
run() {
    ok "$(start_job "$1" "$alice" /home/alice '[]' "[\"sh\",\"-c\",\"$2\"]")"
    wait_for "job $1" unit_is "$1" exited
}
run 511 'set -e; echo a >>/dev/stdout; echo b >>/dev/stderr'
eq "appending by name" "$(job_log 511)" 'a
b'
drop 511
# A plain > truncates, as with any log file.
run 512 'set -e; echo c >/dev/stderr; echo d >/dev/stdout'
eq "redirecting by name" "$(job_log 512)" d
log="/var/log/vramd/512.$alice.log"
for user in bob alice; do
    if runuser -u "$user" -- cat "$log" 2>/dev/null; then fail "$user read the log by path"; fi
done
drop 512
ok "$(start_job 513 "$alice" / '[]' '["sh","-c","echo secret; exec sleep 709"]')"
wait_for "job" pgrep -fx 'sleep 709'
if runuser -u bob -- cat "/proc/$(pgrep -fx 'sleep 709')/fd/1" 2>/dev/null; then fail "bob read an open log"; fi
drop 513
# Spoiling the mode only hurts her own reading; it can still be deleted.
run 514 'echo x; chmod 000 /proc/self/fd/1'
eq mode "$(stat -c %a "/var/log/vramd/514.$alice.log")" 0
refused "{\"verb\":\"log\",\"id\":514,\"uid\":$alice,\"max\":100}"
eq "size is still shown" "$(unit_field 514 log_bytes)" 2
drop 514
[ ! -e "/var/log/vramd/514.$alice.log" ] || fail "a mode 000 log was kept"
# A hard link of her own keeps her own text and nothing that comes later.
run 515 'echo mine; ln -L /proc/self/fd/1 /home/alice/kept'
drop 515
ok "$(start_job 515 "$alice" / '[]' '["echo","later"]')"
wait_for "job" unit_is 515 exited
eq "new log" "$(job_log 515)" later
eq "kept link" "$(cat /home/alice/kept)" mine
drop 515
# A mark outlives a helper that crashes; a spec left over does not.
touch /run/vramd-helper/spec/520.taint /run/vramd-helper/spec/521
systemctl kill --kill-whom=main -s SIGKILL vramd-helper
wait_for "the leftover spec to go" test ! -e /run/vramd-helper/spec/521
[ -e /run/vramd-helper/spec/520.taint ] || fail "the mark was lost"
# Only the run's own end clears it, not that of a job with its number.
wait_for "helper again" helper '{"verb":"show"}'
ok '{"verb":"reap","id":520,"kind":"job"}'
[ -e /run/vramd-helper/spec/520.taint ] || fail "a job's end cleared the mark"
rm /run/vramd-helper/spec/520.taint
helper_restart # also clears the start limit that the kill counted against
eq "helper still up" "$(systemctl is-active vramd-helper)" active
