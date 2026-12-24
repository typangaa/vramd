# Restarting vramd frees no card that is still held and kills no server.
config=/home/alice/.config/vramd
install -d -o alice -g alice "$config"
cat >"$config/config.toml" <<'TOML'
[[service]]
name = "web"
gpus = [0]
vram = "1G"
resident = true
listen = "127.0.0.1:18000"
backend = "127.0.0.1:18001"
health_path = "/"
control = { command = { start = ["sh", "-c", "python3 -m http.server 18001 --bind 127.0.0.1 >/dev/null 2>&1 & echo $! >server.pid"], stop = ["sh", "-c", "kill $(cat server.pid)"] } }
TOML
restart() {
    as alice systemctl --user restart vramd
    wait_for "daemon socket" as alice vramd status
}
serving() { as alice vramd status | grep '^service web  running' >/dev/null; }
restart
wait_for "server to start" serving
server=$(cat /home/alice/server.pid)

as alice vramd hold --gpu 1 >/dev/null 2>&1 &
hold=$!
held() { as alice vramd status | grep ' running  *hold ' >/dev/null; }
wait_for "hold" held
restart
id=$(submit --gpu 1 -- true)
sleep 3
eq "job behind a hold" "$(job "$id" state)" queued
held || fail "the hold was dropped"
kill -0 "$server" || fail "the server died with the daemon"
wait_for "server adopted" serving
eq "server pid" "$(cat /home/alice/server.pid)" "$server"
pkill -u alice -f 'vramd hold'
wait "$hold" || true
job_state "$id" done

rm "$config/config.toml"
kill "$server"
restart
