# What the daemon knows and does after a reboot.
. /root/left
wait_for "daemon started by itself" as alice vramd status

eq "finished job" "$(job "$done_id" state)" done
eq "its log" "$(as alice vramd logs "$done_id")" kept

# Running without --requeue: not started again.
job_state "$once" failed
# Running with --requeue: started a second time.
job_state "$again" running
second_start() { [ "$(as alice vramd logs "$again" | grep -c '^start$')" = 2 ]; }
wait_for "requeued job to start again" second_start
# Queued: runs once its card is free.
job_state "$queued" done
eq "queued job's log" "$(as alice vramd logs "$queued")" ran

id=$(submit --no-gpu -- true)
[ "$id" -gt "$queued" ] || fail "job id $id was reused"
job_state "$id" done
as alice vramd cancel "$again"
job_state "$again" failed
