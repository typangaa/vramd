# The system daemon after a reboot.
. /root/left-system
wait_for "daemon started by itself" sys alice status
eq "finished job" "$(sjob "$kept" state)" done
eq "its log" "$(sys alice logs "$kept")" kept
swait "$once" failed
swait "$again" running
twice() { [ "$(sys bob logs "$again" | grep -c '^start$')" = 2 ]; }
wait_for "requeued job to start again" twice
id=$(ssubmit alice --no-gpu -- true)
[ "$id" -gt "$again" ] || fail "job id $id was reused"
swait "$id" done
sys bob cancel "$again"
swait "$again" cancelled
systemctl disable --now vramd
