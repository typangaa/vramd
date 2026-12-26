# The web interface in system mode: no login, nothing to change, no commands or
# logs, and with `web_names = false` no names either.
trap sys_reset EXIT
sys_config </dev/null
web=http://127.0.0.1:8788
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
all() { for p in status jobs "jobs/$id" timeline 'usage?days=7'; do curl -s "$web/api/$p"; echo; done; }

id=$(ssubmit alice --gpu 0 --name hush-web -- sh -c 'echo hush-line; exec sleep 600')
wait_for "output" sh -c "runuser -u alice -- /usr/local/bin/vramd logs $id | grep -q hush-line"
seen=$(runuser -u bob -- curl -s $web/api/jobs; all)
grep -q hush-web <<<"$seen" || fail "no name: $seen"
if grep -E 'hush-line|sleep 600' <<<"$seen"; then fail "the web shows a command or a log"; fi
eq "foreign host" "$(code -H 'Host: evil.example' $web/api/status)" 403
eq "cancel" "$(code -X POST "$web/api/jobs/$id/cancel")" 404
eq "log" "$(code "$web/api/jobs/$id/log")" 404
eq "drain" "$(code -X POST $web/api/gpus/1/drain)" 404
eq "still running" "$(sjob "$id" state)" running

sed '/^\[daemon\]/a web_names = false' /root/config.saved >/etc/vramd/config.toml
systemctl reload vramd
seen=$(all)
if grep -E 'hush|alice' <<<"$seen"; then fail "a name in spite of web_names"; fi
grep -q '"job_id":null,"label":null,"user":null' <<<"$seen" || fail "no allocation: $seen"
sys alice cancel "$id"
swait "$id" cancelled
