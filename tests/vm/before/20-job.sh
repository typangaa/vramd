# A submitted job runs in its own unit, with its card, limits, log and exit state.
id=$(submit --gpu 1 -- sh -c 'echo card=$CUDA_VISIBLE_DEVICES; echo user=$(id -un)
    g=$(cut -d: -f3 /proc/self/cgroup); echo unit=${g##*/}; cat /sys/fs/cgroup$g/memory.max')
job_state "$id" done
eq log "$(as alice vramd logs "$id")" "card=GPU-1
user=alice
unit=vramd-job-$id.service
209715200"

id=$(submit --no-gpu -- sh -c 'exit 3')
job_state "$id" failed
eq detail "$(job "$id" detail)" "exit 3"
