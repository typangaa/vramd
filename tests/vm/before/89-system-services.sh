# LLM servers in system mode: a system unit (elastic) and alice's own unit, both
# started and stopped through the helper, behind gates that want a key.
dir=/run/fake-llm
probe_env=/etc/systemd/system/vramd.service.d/test.conf
cp $probe_env /root/probe.conf.saved
restore() {
    set +e
    sys_reset
    systemctl stop fake-llm
    as alice systemctl --user stop alice-llm
    cp /root/probe.conf.saved $probe_env
    rm -f /etc/systemd/system/fake-llm.service /home/alice/.config/systemd/user/alice-llm.service
    systemctl daemon-reload && sys_restart
}
trap restore EXIT

# A server: /health, its pid, and the two hooks of an elastic one. With a probe
# file it says there how much of card 0 it uses. It loads for as long as the file
# `slow` exists.
cat >/usr/local/lib/fake-llm.py <<'PY'
import json, os, signal, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
port, probe = int(sys.argv[1]), sys.argv[2] if len(sys.argv) > 2 else None
def use(mib):
    if probe:
        cards = [{"index": i, "uuid": u, "total_mib": 24000, "free_mib": 24000 - (mib if i == 0 else 0)}
                 for i, u in enumerate(("GPU-a", "GPU-b"))]
        mine = [{"uuid": "GPU-a", "pid": os.getpid(), "used_mib": mib, "cgroup": "/system.slice/fake-llm.service"}]
        with open(probe + ".new", "w") as f:
            json.dump({"gpus": cards, "processes": mine if mib else [], "ram_total_mib": 64000,
                       "ram_available_mib": 60000, "cpus": 16}, f)
        os.replace(probe + ".new", probe)
class H(BaseHTTPRequestHandler):
    def reply(self):
        body = str(os.getpid()).encode()
        self.send_response(200)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        self.reply()
    def do_POST(self):
        data = self.rfile.read(int(self.headers.get("content-length", 0)))
        if self.path == "/v1/vram":
            use(json.loads(data)["mib"])
        if self.path == "/v1/vram/restore":
            use(20000)
        self.reply()
def stop(*_):
    use(0)
    os._exit(0)
signal.signal(signal.SIGTERM, stop)
while os.path.exists("/run/fake-llm/slow"):  # loading
    time.sleep(0.2)
server = ThreadingHTTPServer(("127.0.0.1", port), H)
use(20000)
server.serve_forever()
PY
chmod 644 /usr/local/lib/fake-llm.py
install -d -m 755 $dir
printf '%s' "$(cat /etc/vramd/probe-system.json)" >$dir/probe.json
chmod 644 $dir/probe.json
printf '[Service]\nExecStart=/usr/bin/python3 /usr/local/lib/fake-llm.py 8801 %s\nUMask=0022\n' $dir/probe.json \
    >/etc/systemd/system/fake-llm.service
install -d -o alice -g alice /home/alice/.config/systemd/user
printf '[Service]\nExecStart=/usr/bin/python3 /usr/local/lib/fake-llm.py 8811\n' \
    >/home/alice/.config/systemd/user/alice-llm.service
as alice systemctl --user daemon-reload
printf '[Service]\nEnvironment=VRAMD_FAKE_PROBE=%s\n' $dir/probe.json >$probe_env
systemctl daemon-reload
sys_config <<'TOML'
[[service]]
name = "sys"
gpus = [0]
vram = "20000M"
min_vram = "4000M"
resize = { http = { path = "/v1/vram", body = '{"mib":{target_mib}}' } }
restore = { http = { path = "/v1/vram/restore" } }
listen = "127.0.0.1:8800"
backend = "127.0.0.1:8801"
idle_yield_s = 1
start_timeout_s = 30
control = { systemd = "fake-llm.service" }

[[service]]
name = "mine"
gpus = [1]
vram = "20000M"
listen = "127.0.0.1:8810"
auth = "none"
remote_listen = "0.0.0.0:8812"
backend = "127.0.0.1:8811"
idle_yield_s = 1
start_timeout_s = 30
control = { systemd = "alice-llm.service", user = "alice" }
TOML
key=$(sys bob key new)
# ask PORT: the server's pid, through the gate.
ask() { curl -sf --max-time 40 -X POST -H "Authorization: Bearer $key" "http://127.0.0.1:$1/v1/chat/completions"; }
state() { sys carol status --json | python3 -c 'import json,sys; print(next(s[sys.argv[2]] for s in json.load(sys.stdin)["services"] if s["name"] == sys.argv[1]))' "$1" "${2:-state}"; }
is_service() { [ "$(state "$1" "${3:-state}")" = "$2" ]; }
alice_unit() { as alice systemctl --user "$@" alice-llm; }

# Started on request, as a system unit and as alice's own.
eq "no key" "$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:8800/v1/x)" 401
sys_pid=$(ask 8800) || fail "no answer from the system unit: $(sys carol status)"
eq "system unit" "$(systemctl show -p MainPID --value fake-llm)" "$sys_pid"
my_pid=$(ask 8810) || fail "no answer from alice's unit: $(sys carol status)"
eq "alice's unit" "$(alice_unit show -p MainPID --value)" "$my_pid"
# What they hold is known, though the helper lists only jobs.
holds_ram() {
    curl -s http://127.0.0.1:8788/api/timeline | python3 -c 'import json,sys
sys.exit(not any(p["name"] == "sys" and p["ram_mib"] > 0 for p in json.load(sys.stdin)["now"]))'
}
sys_restart
wait_for "the RAM of the system unit" holds_ram
# Without a key on loopback only: at the machine's own address it takes one.
lan=http://$(hostname -I | awk '{print $1}'):8812/v1/chat/completions
eq "local, no key" "$(curl -s --max-time 40 -X POST http://127.0.0.1:8810/v1/chat/completions)" "$my_pid"
eq "remote, no key" "$(curl -s -o /dev/null -w '%{http_code}' -X POST "$lan")" 401
eq "remote, with a key" "$(curl -s --max-time 40 -X POST -H "Authorization: Bearer $key" "$lan")" "$my_pid"
eq "it is hers" "$(ps -o user= -p "$my_pid")" alice

# Up for good, well past several ticks and health checks.
sleep 12
eq "sys still running" "$(state sys)" running
eq "mine still running" "$(state mine)" running
eq "same system server" "$(ask 8800)" "$sys_pid"
eq "same server of alice's" "$(ask 8810)" "$my_pid"

# A job that fits beside the elastic one shrinks it; it grows back after.
small=$(ssubmit alice --gpu 0 --vram 8000M -- sleep 6)
swait "$small" running
eq "shrunk, not stopped" "$(ask 8800)" "$sys_pid"
[ "$(state sys current_mib)" -le 16000 ] || fail "not shrunk: $(sys carol status)"
swait "$small" done
wait_for "to grow back" is_service sys 20000 current_mib
eq "still the same server" "$(ask 8800)" "$sys_pid"

# Jobs that want whole cards: both yield, and come back on the next request.
a=$(ssubmit alice --gpu 0 -- sleep 6)
b=$(ssubmit alice --gpu 1 -- sleep 6)
swait "$a" running
swait "$b" running
eq "system unit yielded" "$(systemctl is-active fake-llm || true)" inactive
eq "alice's unit yielded" "$(alice_unit is-active || true)" inactive
new=$(ask 8800) || fail "the system unit did not come back: $(sys carol status)"
[ "$new" != "$sys_pid" ] || fail "it never stopped"
new=$(ask 8810) || fail "alice's unit did not come back: $(sys carol status)"
[ "$new" != "$my_pid" ] || fail "it never stopped"

# Drained with --preempt, both units are stopped by the helper until undrained.
sys carol drain 0 --preempt
sys carol drain 1 --preempt
wait_for "sys to leave its card" is_service sys stopped
wait_for "mine to leave its card" is_service mine stopped
eq "system unit off its card" "$(systemctl is-active fake-llm || true)" inactive
curl -s -o /dev/null --max-time 4 -X POST -H "Authorization: Bearer $key" http://127.0.0.1:8800/v1/x || true
eq "not started on a drained card" "$(systemctl is-active fake-llm || true)" inactive
sys carol undrain 0
sys carol undrain 1
ask 8800 >/dev/null || fail "the system unit did not come back: $(sys carol status)"
ask 8810 >/dev/null || fail "alice's unit did not come back: $(sys carol status)"

# Still loading when the daemon restarts: both keep their cards, and are neither
# started again nor taken for stopped.
touch $dir/slow
systemctl stop fake-llm
alice_unit stop
wait_for "sys seen to be down" is_service sys stopped
wait_for "mine seen to be down" is_service mine stopped
ask 8800 >/dev/null 2>&1 &
ask 8810 >/dev/null 2>&1 &
wait_for "sys to load" is_service sys starting
wait_for "mine to load" is_service mine starting
wait_for "the system unit" systemctl is-active fake-llm
wait_for "alice's unit" alice_unit is-active
sys_pid=$(systemctl show -p MainPID --value fake-llm)
my_pid=$(alice_unit show -p MainPID --value)
sys_restart
a=$(ssubmit alice --gpu 0 -- true)
b=$(ssubmit alice --gpu 1 -- true)
sleep 4
eq "sys still loading" "$(state sys)" starting
eq "mine still loading" "$(state mine)" starting
eq "job for card 0" "$(sjob "$a" state)" queued
eq "job for card 1" "$(sjob "$b" state)" queued
sys alice cancel "$a"
sys alice cancel "$b"
rm $dir/slow
eq "same system server after loading" "$(ask 8800)" "$sys_pid"
eq "same server of alice's after loading" "$(ask 8810)" "$my_pid"
# Down at a restart: known, so the cards are free at once.
alice_unit stop
sys_restart
wait_for "mine known to be down" is_service mine stopped
# Started by someone else soon after, as late in boot: seen while it still loads.
touch $dir/slow
alice_unit start
wait_for "mine seen to load" is_service mine starting
b=$(ssubmit alice --gpu 1 -- true)
sleep 4
eq "job for card 1 waits" "$(sjob "$b" state)" queued
sys alice cancel "$b"
rm $dir/slow
wait_for "mine to be up" is_service mine running
alice_unit stop
wait_for "mine down again" is_service mine stopped
ask 8810 >/dev/null || fail "alice's unit did not come back: $(sys carol status)"

# The helper tells the state of the configured services and of nothing else.
states=$(helper '{"verb":"services"}')
[[ $states == *'"services":{"mine":"active","sys":"active"}'* ]] || fail "states: $states"
refused '{"verb":"services","name":"ssh"}'
refused '{"verb":"services","unit":"ssh.service"}'

# The helper starts and stops only what root's file names, by the service name.
ssh_state=$(systemctl is-active ssh)
for name in ssh ssh.service fake-llm.service '../../etc' ''; do
    refused "{\"verb\":\"service\",\"name\":\"$name\",\"start\":false}"
done
refused '{"verb":"service","name":"sys","start":false,"unit":"ssh.service"}'
eq "ssh untouched" "$(systemctl is-active ssh)" "$ssh_state"
# Nor anything, if someone else could have written that file.
chmod 664 /etc/vramd/config.toml
refused '{"verb":"service","name":"sys","start":false}'
refused '{"verb":"services"}'
chmod 644 /etc/vramd/config.toml
chown vramd /etc/vramd/config.toml
refused '{"verb":"service","name":"sys","start":false}'
chown root /etc/vramd/config.toml
eq "still up" "$(systemctl is-active fake-llm)" active
ok '{"verb":"service","name":"sys","start":false}'
eq "stopped by name" "$(systemctl is-active fake-llm || true)" inactive
