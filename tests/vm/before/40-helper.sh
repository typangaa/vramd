# System mode: install the helper, then run a job as alice and look for leaks.
useradd -r -s /usr/sbin/nologin vramd
groupadd grp-a && usermod -aG grp-a alice
install -m 755 /root/vramd.bin /usr/local/bin/vramd
cat >/usr/local/lib/helper-client.py <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.settimeout(60)
s.connect("/run/vramd-helper/sock")
try:
    s.sendall(sys.stdin.buffer.read() + b"\n")
except OSError:
    pass
out = b""
try:
    while chunk := s.recv(65536):
        out += chunk
except OSError:
    pass
sys.stdout.buffer.write(out)
PY
chmod 644 /usr/local/lib/helper-client.py
for unit in vramd-helper.service vramd.service; do
    sed 's|/usr/bin/vramd|/usr/local/bin/vramd|' "/root/system/$unit" >"/etc/systemd/system/$unit"
done
# Stand-in cards: driver information in /etc, nodes (made later) under /dev.
install -d /etc/vramd/gpu-proc/0000:01:00.0 /etc/vramd/gpu-proc/0000:02:00.0 /etc/systemd/system/vramd-helper.service.d
printf 'Model: \t fake\nGPU UUID: \t GPU-a\nDevice Minor: \t 0\n' >/etc/vramd/gpu-proc/0000:01:00.0/information
printf 'Model: \t fake\nGPU UUID: \t GPU-b\nDevice Minor: \t 1\n' >/etc/vramd/gpu-proc/0000:02:00.0/information
printf '[Service]\nExecStart=\nExecStart=/usr/local/bin/vramd helper --gpu-proc /etc/vramd/gpu-proc --dev /dev/vramd-fake\n' \
    >/etc/systemd/system/vramd-helper.service.d/test.conf
systemctl daemon-reload
systemctl enable --now vramd-helper
wait_for "helper socket" test -S /run/vramd-helper/sock
eq "socket owner" "$(stat -c '%U:%G %a' /run/vramd-helper/sock)" "root:vramd 660"
eq "log dir" "$(stat -c '%U:%G %a' /var/log/vramd)" "root:vramd 750"

# No NVIDIA nodes exist: asking for a card still works (nothing to allow).
alice=$(id -u alice)
secret=hunter2-topsecret
env="[[\"PATH\",\"/usr/bin:/bin\"],[\"SECRET\",\"$secret\"]]"
ok "$(start_job 101 "$alice" /home/alice '["GPU-a"]' \
    '["sh","-c","id; pwd; echo secret=$SECRET; cat; sleep 600; :"]' "$env")"
wait_for "job output" grep -q "secret=$secret" "/var/log/vramd/101.$alice.log"
out=$(job_log 101)
eq "uid and groups" "$(echo "$out" | sed -n 1p)" "$(runuser -u alice -- id)"
[[ $out == *grp-a* ]] || fail "supplementary group missing: $out"
eq cwd "$(echo "$out" | sed -n 2p)" /home/alice
eq "show state" "$(unit_field 101 sub)" running
unit=vramd-job-101.service
eq "memory limit" "$(systemctl show -p MemoryMax --value $unit)" 209715200
eq "cpu quota" "$(systemctl show -p CPUQuotaPerSecUSec --value $unit)" 1s
eq "device policy" "$(systemctl show -p DevicePolicy --value $unit)" closed
eq "spec removed" "$(ls -A /run/vramd-helper/spec)" ""

# Nothing bob can look at holds her environment.
as_bob() { runuser -u bob -- "$@"; }
# Each look must work for bob at all, or finding nothing means nothing.
shown=$(as_bob systemctl show --no-pager $unit)
grep -q '^DevicePolicy=closed' <<<"$shown" || fail "bob cannot ask systemd: test is wrong"
if grep -q "$secret" <<<"$shown"; then fail "secret in systemctl show"; fi
shown=$(as_bob busctl get-property org.freedesktop.systemd1 /org/freedesktop/systemd1/unit/vramd_2djob_2d101_2eservice \
    org.freedesktop.systemd1.Service Environment)
[[ $shown == "as "* ]] || fail "bob cannot ask D-Bus: test is wrong: $shown"
if grep -q "$secret" <<<"$shown"; then fail "secret on D-Bus"; fi
shown=$(as_bob ps -eww -o args=)
grep -q 'sleep 600' <<<"$shown" || fail "bob's ps does not list the job: test is wrong"
if grep -q "$secret" <<<"$shown"; then fail "secret in ps"; fi
pid=$(systemctl show -p MainPID --value $unit)
as_bob cat "/proc/$pid/cmdline" >/dev/null || fail "bob cannot read cmdline at all: test is wrong"
if as_bob cat "/proc/$pid/environ" 2>/dev/null; then fail "bob read her environment"; fi
tr '\0' '\n' <"/proc/$pid/environ" | grep "SECRET=$secret" >/dev/null || fail "the job lost its environment"
if as_bob cat "/var/log/vramd/101.$alice.log" 2>/dev/null; then fail "bob read her log"; fi
if as_bob ls /run/vramd-helper 2>/dev/null; then fail "bob listed the helper directory"; fi

# A job that is still running keeps its log.
refused "{\"verb\":\"unlog\",\"logs\":[[101,$alice]]}"
[ -f "/var/log/vramd/101.$alice.log" ] || fail "a running job lost its log"

ok '{"verb":"reap","id":101,"kind":"job"}'
[ -f "/var/log/vramd/101.$alice.log" ] || fail "reap removed the log without being asked"
drop 101
[ ! -e "/var/log/vramd/101.$alice.log" ] || fail "log kept"

# Exit status is kept until reaped.
ok "$(start_job 102 "$alice" /home/alice '[]' '["sh","-c","exit 3"]')"
wait_for "job to fail" unit_is 102 failed
eq status "$(unit_field 102 status)" 3
ok "$(start_job 103 "$alice" /home/alice '[]' '["true"]')"
wait_for "job to exit" unit_is 103 exited
eq status "$(unit_field 103 status)" 0

# A directory she may not enter fails as her, not as root.
install -d -m 700 /srv/roots && echo private >/srv/roots/f
ok "$(start_job 104 "$alice" /srv/roots '[]' '["cat","f"]')"
wait_for "cwd refusal" unit_is 104 failed
eq status "$(unit_field 104 status)" 126
job_log 104 | grep 'Permission denied' >/dev/null || fail "no permission error: $(job_log 104)"
if job_log 104 | grep '^private' >/dev/null; then fail "read as root"; fi
for i in 102 103 104; do ok "{\"verb\":\"reap\",\"id\":$i,\"kind\":\"job\"}"; done
eq "units left" "$(helper '{"verb":"show"}')" '{"ok":true,"offset":0,"len":0}'

# Stopping takes the whole cgroup, including a child that ignores SIGTERM.
ok "$(start_job 105 "$alice" /home/alice '[]' \
    '["sh","-c","(trap \"\" TERM; exec sleep 701) & sleep 702 & wait"]')"
wait_for "children" pgrep -fx 'sleep 701'
wait_for "children" pgrep -fx 'sleep 702'
ok '{"verb":"signal","id":105,"kind":"job","force":false}'
gone() { ! pgrep -fx "$1"; }
wait_for "SIGTERM" gone 'sleep 702'
pgrep -fx 'sleep 701' >/dev/null || fail "the stubborn child should have survived SIGTERM"
ok '{"verb":"signal","id":105,"kind":"job","force":true}'
wait_for "SIGKILL" gone 'sleep 701'
ok '{"verb":"reap","id":105,"kind":"job"}'
# Also when the main process has already ended and left something behind.
ok "$(start_job 106 "$alice" /home/alice '[]' '["sh","-c","sleep 703 & exit 0"]')"
wait_for "job to exit" unit_is 106 exited
ok '{"verb":"reap","id":106,"kind":"job"}'
wait_for "leftover killed" gone 'sleep 703'
