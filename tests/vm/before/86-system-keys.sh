# Gate keys belong to users: theirs to list and revoke, and counted per user.
trap 'pkill -f "curl .*:8790" || true; sys_reset' EXIT
sys_config <<'TOML'
[[service]]
name = "llm"
gpus = [1]
vram = "1G"
listen = "127.0.0.1:8790"
backend = "127.0.0.1:8791"
max_hold_s = 20
control = { systemd = "vramd-no-such.service" }
TOML
# The server never starts: a request that is let in is held (000 after 2 s),
# one that is not is answered at once.
gate() {
    curl -s -o /dev/null -w '%{http_code}' --max-time 2 ${1:+-H "Authorization: Bearer $1"} \
        http://127.0.0.1:8790/v1/chat/completions || true
}
eq "health needs no key" "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8790/health)" 200
eq "no key" "$(gate '')" 401
eq "made-up key" "$(gate vk_0000)" 401
alices=$(sys alice key new)
bobs=$(sys bob key new)
[[ $alices == vk_* && $bobs == vk_* && $alices != "$bobs" ]] || fail "keys: $alices $bobs"
eq "alice's key" "$(gate "$alices")" 000
eq "bob's key" "$(gate "$bobs")" 000
if grep -raqF -e "$alices" /var/lib/vramd; then fail "the key is stored as it is"; fi

# Each sees only their own; an admin sees all.
uids() { sys "$1" key list | awk '{print $3}' | xargs; }
eq "alice's list" "$(uids alice)" "$(id -u alice)"
eq "bob's list" "$(uids bob)" "$(id -u bob)"
eq "the admin's list" "$(uids carol)" "$(id -u alice) $(id -u bob)"
alice_id=$(sys alice key list | awk '{print $1}')
hers=$(sys bob key revoke "$alice_id" 2>&1) && fail "bob revoked her key"
none=$(sys bob key revoke 99999 2>&1) && fail "revoked nothing"
eq "as for no key" "${hers//no key $alice_id/no key N}" "${none//no key 99999/no key N}"
eq "her key after that" "$(gate "$alices")" 000

# At most 8 requests of one user at a time; others are not affected.
for _ in $(seq 8); do
    curl -s -o /dev/null --max-time 15 -H "Authorization: Bearer $bobs" \
        http://127.0.0.1:8790/v1/chat/completions &
done
sleep 1
eq "bob's ninth" "$(gate "$bobs")" 429
eq "alice next to them" "$(gate "$alices")" 000
pkill -f 'curl .*:8790' || true

# Revoking works at once, and both outcomes survive a restart.
sys alice key revoke "$alice_id"
eq "revoked key" "$(gate "$alices")" 401
eq "the other key" "$(gate "$bobs")" 000
sys_restart
eq "revoked after a restart" "$(gate "$alices")" 401
eq "kept after a restart" "$(gate "$bobs")" 000
sys carol key revoke "$(sys bob key list | awk '{print $1}')"
eq "revoked by the admin" "$(gate "$bobs")" 401
