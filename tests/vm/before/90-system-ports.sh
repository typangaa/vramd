# Another user holds our ports: the daemon runs without what listens there, says
trap 'pkill -u bob -f hold.py || true; sys_reset' EXIT
cat >/usr/local/lib/hold.py <<'PY'
import socket, time
held = [socket.create_server(("127.0.0.1", p)) for p in (8788, 8820)]
print("held", flush=True)
time.sleep(600)
PY
chmod 644 /usr/local/lib/hold.py
systemctl stop vramd
runuser -u bob -- python3 /usr/local/lib/hold.py >/tmp/held </dev/null 2>&1 &
wait_for "bob to hold the ports" grep -q held /tmp/held
sys_config <<'TOML'
[[service]]
name = "llm"
gpus = [1]
vram = "1G"
listen = "127.0.0.1:8820"
backend = "127.0.0.1:8821"
control = { systemd = "vramd-no-such.service" }
TOML
eq "the daemon runs" "$(systemctl is-active vramd)" active
status=$(sys alice status)
grep -q '^ERROR: another program holds 127.0.0.1:' <<<"$status" || fail "status: $status"
grep -q '^service llm  unavailable' <<<"$status" || fail "service: $status"
journalctl -u vramd -b --no-pager | grep 'cannot listen on 127.0.0.1:8788' >/dev/null || fail "not logged"
out=$(sys root doctor) && fail "doctor is content: $out"
grep -q 'another program holds' <<<"$out" || fail "doctor: $out"
out=$(sys alice web 2>&1) && fail "a link to bob's server: $out"
grep -qv 'http://' <<<"$out" || fail "a link: $out"
swait "$(ssubmit alice --no-gpu -- true)" done

pkill -u bob -f hold.py
free() { status=$(sys alice status) && ! grep -q '^ERROR' <<<"$status"; }
wait_for "the ports to be ours" free
curl -sf http://127.0.0.1:8788/api/status >/dev/null || fail "no web interface"
eq "the gate answers" "$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:8820/v1/x)" 401
sys_config <<'TOML'
[[service]]
name = "llm"
gpus = [1]
vram = "1G"
listen = "127.0.0.1:820"
backend = "127.0.0.1:8821"
control = { systemd = "vramd-no-such.service" }
TOML
low() { [ "$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:820/v1/x)" = 401 ]; }
wait_for "a port that only root and vramd can take" low
systemctl stop vramd vramd-helper
out=$(sys root doctor) && fail "doctor is content without a daemon: $out"
grep -q 'the helper does not answer' <<<"$out" || fail "doctor, all stopped: $out"
