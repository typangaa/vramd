# Only granted cards open, for jobs and for adopted processes. The stand-in nodes
# have no driver, so an allowed open fails with ENXIO and a denied one with EPERM.
alice=$(id -u alice)
install -d /dev/vramd-fake
mknod -m 666 /dev/vramd-fake/nvidiactl c 195 255
mknod -m 666 /dev/vramd-fake/nvidia0 c 195 0
mknod -m 666 /dev/vramd-fake/nvidia1 c 195 1
cat >/usr/local/lib/probe.py <<'PY'
import errno, os, sys, time
# With a flag file: probe once it appears, then stay alive as `sleep 704`.
if len(sys.argv) > 1:
    while not os.path.exists(sys.argv[1]):
        time.sleep(0.1)
for name in ("nvidiactl", "nvidia0", "nvidia1"):
    try:
        os.close(os.open("/dev/vramd-fake/" + name, os.O_RDWR))
        print(name, "opened")
    except OSError as e:
        print(name, errno.errorcode[e.errno])
if len(sys.argv) > 1:
    sys.stdout.flush()
    os.execvp("sleep", ["sleep", "704"])
PY
chmod 644 /usr/local/lib/probe.py
free='nvidiactl ENXIO
nvidia0 ENXIO
nvidia1 ENXIO'
card_a='nvidiactl ENXIO
nvidia0 ENXIO
nvidia1 EPERM'
none='nvidiactl EPERM
nvidia0 EPERM
nvidia1 EPERM'
eq "outside any unit" "$(runuser -u alice -- python3 /usr/local/lib/probe.py)" "$free"

ok "$(start_job 301 "$alice" / '["GPU-a"]' '["python3","/usr/local/lib/probe.py"]')"
wait_for "job" unit_is 301 exited
eq "job with card a" "$(job_log 301)" "$card_a"
ok "$(start_job 302 "$alice" / '[]' '["python3","/usr/local/lib/probe.py"]')"
wait_for "job" unit_is 302 exited
eq "job without cards" "$(job_log 302)" "$none"
refused "$(start_job 303 "$alice" / '["GPU-nope"]' '["true"]')"
ok '{"verb":"reap","id":301,"kind":"job","drop_log":true}'
ok '{"verb":"reap","id":302,"kind":"job","drop_log":true}'

# Adoption: a process alice already runs moves into a limited scope.
adopt() {
    printf '{"verb":"adopt","id":%s,"uid":%s,"pid":%s,"grant":{"class":"interactive","gpus":["GPU-a"],"limits":{"cpus":1,"ram_mib":200,"cpu_list":[0,1]}}}' "$@"
}
rm -f /tmp/go /tmp/probed
# The process itself is moved; children it already had would stay where they were.
# Its output is redirected so that a failing test cannot hang the ssh session.
setpriv --reuid=alice --regid=alice --init-groups \
    python3 /usr/local/lib/probe.py /tmp/go >/tmp/probed 2>&1 </dev/null &
pid=$!
refused "$(adopt 304 "$(id -u bob)" "$pid")"
refused "$(adopt 304 "$alice" 1)"
refused "$(adopt 304 "$alice" $$)"
refused "$(adopt 304 "$alice" 4000000)"
ok "$(adopt 304 "$alice" "$pid")"
cgroup=$(cut -d: -f3 "/proc/$pid/cgroup")
eq cgroup "$cgroup" /vramd.slice/vramd-run-304.scope
eq "memory limit" "$(cat "/sys/fs/cgroup$cgroup/memory.max")" 209715200
eq "cpu quota" "$(cat "/sys/fs/cgroup$cgroup/cpu.max")" "100000 100000"
eq cpus "$(cat "/sys/fs/cgroup$cgroup/cpuset.cpus")" 0-1
eq "show cgroup" "$(unit_field 304 cgroup)" "$cgroup"
touch /tmp/go
wait_for "probe to finish" pgrep -fx 'sleep 704'
eq "adopted process" "$(cat /tmp/probed)" "$card_a"
ok '{"verb":"signal","id":304,"kind":"run","force":true}'
dead() { ! pgrep -fx 'sleep 704'; }
wait_for "scope killed" dead
ok '{"verb":"reap","id":304,"kind":"run"}'
rm -f /tmp/go /tmp/probed

# The daemon's own unit starts, unprivileged, next to the helper.
printf 'daemon.dashboard = ""\n' >/etc/vramd/config.toml
install -d /etc/systemd/system/vramd.service.d
printf '[Service]\nEnvironment=VRAMD_FAKE_PROBE=/etc/vramd/probe.json\n' >/etc/systemd/system/vramd.service.d/test.conf
systemctl daemon-reload
systemctl start vramd
wait_for "system daemon" test -S /run/vramd/vramd.sock
pid=$(systemctl show -p MainPID --value vramd)
eq "daemon user" "$(ps -o user= -p "$pid")" vramd
eq "daemon capabilities" "$(grep -E '^Cap(Eff|Bnd)' "/proc/$pid/status" | awk '{print $2}' | sort -u)" 0000000000000000
helper_pid=$(systemctl show -p MainPID --value vramd-helper)
eq "helper capabilities" "$(grep -E '^CapEff' "/proc/$helper_pid/status" | awk '{print $2}')" 0000000000000000
eq "helper interfaces" "$(nsenter -t "$helper_pid" -n ip -o link | wc -l)" 1
systemctl stop vramd
