# Leave finished, running and queued jobs behind for after the reboot.
done_id=$(submit --no-gpu -- echo kept)
job_state "$done_id" done
once=$(submit --gpu 0 -- sleep 600)
again=$(submit --gpu 1 --requeue -- sh -c 'echo start; exec sleep 600')
queued=$(submit --gpu 0 -- echo ran)
job_state "$once" running
job_state "$again" running
job_state "$queued" queued
echo "done_id=$done_id once=$once again=$again queued=$queued" >/root/left
