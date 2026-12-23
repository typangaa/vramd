# Leave system jobs behind for after the reboot.
kept=$(ssubmit alice --no-gpu -- echo kept)
swait "$kept" done
once=$(ssubmit alice --gpu 0 -- sleep 600)
again=$(ssubmit bob --gpu 1 --requeue -- sh -c 'echo start; exec sleep 600')
swait "$once" running
swait "$again" running
echo "kept=$kept once=$once again=$again" >/root/left-system
systemctl enable vramd
