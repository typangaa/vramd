# The helper assumes its caller is hostile.
alice=$(id -u alice)
true_job() { start_job 201 "$1" / '[]' '["true"]'; }
for uid in 0 999 65534 65535 61184 4242 "$(id -u vramd)" 4294967295; do
    refused "$(true_job "$uid")"
done
# A real account below the limit is refused too.
useradd -r sysacct
refused "$(true_job "$(id -u sysacct)")"

# Only the vramd user, whatever the file permissions say.
request='{"verb":"show"}'
reply=$(printf '%s' "$request" | python3 /usr/local/lib/helper-client.py)
[[ $reply == *'caller not allowed'* ]] || fail "root: $reply"
if printf '%s' "$request" | runuser -u bob -- python3 /usr/local/lib/helper-client.py 2>/dev/null; then
    fail "bob connected"
fi
chmod 755 /run/vramd-helper && chmod 666 /run/vramd-helper/sock
reply=$(printf '%s' "$(true_job "$alice")" | runuser -u bob -- python3 /usr/local/lib/helper-client.py)
chmod 750 /run/vramd-helper && chmod 660 /run/vramd-helper/sock
[[ $reply == *'caller not allowed'* ]] || fail "bob with an open socket: $reply"

long=$(helper "$(python3 -c 'print("a" * 1500000)')")
[[ $long == *'request too large'* ]] || fail "oversized: ${long:0:200}"
refused ''
refused '{'
refused 'null'
refused '{"verb":"exec","cmd":"id"}'
refused '{"verb":"show","extra":1}'
refused '{"verb":"signal","id":0,"kind":"job","force":true}'
refused '{"verb":"signal","id":"1 ssh.service","kind":"job","force":true}'
refused '{"verb":"reap","id":1,"kind":"ssh.service"}'
refused '{"verb":"log","id":"../../etc/shadow","max":10}'
refused "$(start_job 202 "$alice" relative '[]' '["true"]')"
refused "$(start_job 202 "$alice" / '["../../etc"]' '[]')"
refused "$(start_job 202 "$alice" / '[]' '["a\u0000b"]')"
refused "$(start_job 202 "$alice" / '[]' '["true"]' '[["A=B","x"]]')"
refused "$(start_job 202 "$alice" / '[]' '["true"]' '[["A\nUser","root"]]')"
refused "$(python3 -c 'print("{\"verb\":\"show\",\"x\":\"" + "a" * 1500000 + "\"}")')"
eq "helper still up" "$(systemctl is-active vramd-helper)" active
eq "no unit was made" "$(helper '{"verb":"show"}')" '{"ok":true,"size":0,"offset":0,"len":0}'

# Strings that a shell or systemd would expand arrive as they are.
ok "$(start_job 203 "$alice" /home/alice '[]' \
    '["printf","%s\n","$(touch /tmp/pwned)","${HOME}","%h","; id","$$"]' \
    '[["PATH","/usr/bin:/bin"],["X","y\nUser=root"]]')"
wait_for "job" unit_is 203 exited
eq literal "$(job_log 203)" '$(touch /tmp/pwned)
${HOME}
%h
; id
$$'
[ ! -e /tmp/pwned ] || fail "something was expanded"
ok '{"verb":"reap","id":203,"kind":"job","drop_log":true}'

# Links. Nobody but root can plant one where the helper works...
echo original >/root/victim
for user in vramd alice bob; do
    for path in /var/log/vramd/204.log /run/vramd-helper/spec/204; do
        if runuser -u "$user" -- ln -s /root/victim "$path" 2>/dev/null; then fail "$user planted $path"; fi
    done
done
# ...their links elsewhere change nothing...
runuser -u alice -- ln -s /root/victim /home/alice/204.log
runuser -u alice -- ln -s /root/victim /tmp/204
ok "$(start_job 204 "$alice" /home/alice '[]' '["sh","-c","echo hi >204.log || true"]')"
wait_for "job" unit_is 204 exited
eq "victim after a job" "$(cat /root/victim)" original
ok '{"verb":"reap","id":204,"kind":"job","drop_log":true}'
# ...and even one planted by root is not written through or read.
ln -s /root/victim /run/vramd-helper/spec/205
ok "$(start_job 205 "$alice" /home/alice '[]' '["true"]')"
eq "victim after a spec link" "$(cat /root/victim)" original
ln -s /root/victim /var/log/vramd/206.log
refused '{"verb":"log","id":206,"max":100}'
ok '{"verb":"reap","id":205,"kind":"job","drop_log":true}'
ok '{"verb":"reap","id":206,"kind":"job","drop_log":true}'
eq "victim after reap" "$(cat /root/victim)" original
