# Cron runs outside every job, so only the node permissions can stop it.
out=/tmp/cron-probe
install -m 666 /dev/null $out
echo "* * * * * alice python3 /usr/local/lib/probe.py >$out.tmp 2>&1; cp $out.tmp $out" >/etc/cron.d/vramd-probe
probed() { [ "$(wc -l <$out)" -eq 3 ]; }
for _ in 1 2 3; do
    probed || sleep 25
done
wait_for "cron to run" probed
rm /etc/cron.d/vramd-probe
eq "from cron" "$(cat $out)" 'nvidiactl EACCES
nvidia0 EACCES
nvidia1 EACCES'

# Back to enforcement off, which changes nothing on the nodes.
dev=/dev/vramd-fake
rm $dev/*
mknod -m 666 $dev/nvidiactl c 195 255
mknod -m 666 $dev/nvidia0 c 195 0
mknod -m 666 $dev/nvidia1 c 195 1
cp /root/test.conf.saved /etc/systemd/system/vramd-helper.service.d/test.conf
systemctl daemon-reload && systemctl restart vramd-helper
wait_for "helper socket" helper '{"verb":"show"}'
eq "modes after turning it off" "$(stat -c %a $dev/* | sort -u)" 666
