# The helper comes back by itself after a reboot.
wait_for "helper socket" test -S /run/vramd-helper/sock
ok "$(start_job 401 "$(id -u alice)" /home/alice '[]' '["true"]')"
wait_for "job" unit_is 401 exited
ok '{"verb":"reap","id":401,"kind":"job","drop_log":true}'
