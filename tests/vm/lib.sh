# Helpers for guest test scripts, which run as root.

# as USER CMD...: in the user's home, with access to their systemd manager.
as() {
    local user=$1
    shift
    runuser -u "$user" -- env HOME="/home/$user" USER="$user" \
        XDG_RUNTIME_DIR="/run/user/$(id -u "$user")" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u "$user")/bus" \
        VRAMD_SOCKET="/run/user/$(id -u "$user")/vramd.sock" \
        PATH="/home/$user/.local/bin:/usr/local/bin:/usr/bin:/bin" \
        sh -c 'cd && exec "$@"' sh "$@"
}

fail() {
    echo "  $*" >&2
    exit 1
}

# eq WHAT ACTUAL EXPECTED
eq() { [ "$2" = "$3" ] || fail "$1: got '$2', expected '$3'"; }

# wait_for WHAT CMD...: retry for 30 s.
wait_for() {
    local what=$1
    shift
    for _ in $(seq 150); do
        "$@" >/dev/null 2>&1 && return 0
        sleep 0.2
    done
    fail "timed out: $what"
}

# job ID FIELD, from alice's daemon.
job() {
    as alice vramd status --json |
        python3 -c 'import json,sys; print(next(j[sys.argv[2]] for j in json.load(sys.stdin)["jobs"] if j["id"] == int(sys.argv[1])))' "$@"
}

is_state() { [ "$(job "$1" state)" = "$2" ]; }
job_state() { wait_for "job $1 to be $2" is_state "$1" "$2"; }

# submit FLAGS... -- CMD...: prints the job id.
submit() { as alice vramd submit --cpus 1 --ram 200M "$@"; }

# Restart the helper with its unit files as they are now. Reset first: systemd
# refuses a sixth start within 10 s ("Job ... failed"), and tests restart often.
helper_restart() {
    systemctl daemon-reload
    systemctl reset-failed vramd-helper 2>/dev/null || true
    systemctl restart vramd-helper
    wait_for "helper socket" helper '{"verb":"show"}'
}

# System mode. helper JSON: one request, as the vramd user; prints the raw reply.
helper() { printf '%s' "$1" | runuser -u vramd -- python3 /usr/local/lib/helper-client.py; }
ok() { local r; r=$(helper "$1"); [[ $r == '{"ok":true'* ]] || fail "helper $1: $r"; }
refused() {
    local r
    r=$(helper "$1")
    [[ $r == '{"ok":false'* ]] || fail "helper accepted ${1:0:200}: ${r:0:300}"
}
# start_job ID UID CWD GPUS-JSON ARGV-JSON [ENV-JSON]: prints the request.
start_job() {
    printf '{"verb":"start","id":%s,"uid":%s,"gid":%s,"grace_s":5,"grant":{"class":"batch","gpus":%s,"limits":{"cpus":1,"ram_mib":200,"cpu_list":[]}},"spec":{"argv":%s,"cwd":"%s","env":%s}}' \
        "$1" "$2" "$(id -g "$2")" "$4" "$5" "$3" "${6:-[[\"PATH\",\"/usr/bin:/bin\"]]}"
}
# unit_field ID FIELD, from the helper's show verb.
unit_field() {
    helper '{"verb":"show"}' | python3 -c 'import json,sys; print(next(u[sys.argv[2]] for u in json.load(sys.stdin)["units"] if u["id"] == int(sys.argv[1])))' "$@"
}
unit_is() { [ "$(unit_field "$1" sub)" = "$2" ]; }
# A job's log through the helper (the reply's first line is the header).
# job_log ID [USER], alice by default.
job_log() {
    helper "{\"verb\":\"log\",\"id\":$1,\"uid\":$(id -u "${2:-alice}"),\"max\":65536}" | tail -n +2
}
# drop ID [USER]: reap a job, alice's by default, and delete its log.
drop() {
    ok "{\"verb\":\"reap\",\"id\":$1,\"kind\":\"job\"}"
    ok "{\"verb\":\"unlog\",\"logs\":[[$1,$(id -u "${2:-alice}")]]}"
}

# System mode, through the daemon. sys USER ARGS...: vramd as USER, in their home.
sys() {
    local user=$1
    shift
    runuser -u "$user" -- env HOME="$(getent passwd "$user" | cut -d: -f6)" USER="$user" PATH=/usr/bin:/bin \
        sh -c 'cd && exec "$@"' sh "${VRAMD_PATH:-/usr/local/bin/vramd}" "$@"
}
# sjob ID FIELD, as the admin sees it.
sjob() {
    sys carol history --json --limit 1000 |
        python3 -c 'import json,sys; print(next(j[sys.argv[2]] for j in json.load(sys.stdin) if j["id"] == int(sys.argv[1])))' "$@"
}
sis() { [ "$(sjob "$1" state)" = "$2" ]; }
swait() { wait_for "system job $1 to be $2" sis "$1" "$2"; }
ssubmit() { local user=$1; shift; sys "$user" submit --cpus 1 --ram 200M "$@"; }
no_units() { [ -z "$(systemctl list-units --all --no-legend 'vramd-job-*' 'vramd-run-*')" ]; }

# sys_config <<TOML: add to the system daemon's config and restart it. sys_reset,
# for an EXIT trap, ends every job left and puts the old config back.
sys_config() {
    [ -f /root/config.saved ] || cp /etc/vramd/config.toml /root/config.saved
    { cat /root/config.saved; cat; } >/etc/vramd/config.toml
    sys_restart
}
sys_restart() {
    systemctl reset-failed vramd 2>/dev/null || true
    systemctl restart vramd
    wait_for "system daemon" sys alice status
}
sys_reset() {
    set +e
    local id
    for id in $(sys carol status --json | python3 -c 'import json,sys
print(*[j["id"] for j in json.load(sys.stdin)["jobs"] if j["state"] in ("queued", "running")])'); do
        sys carol cancel "$id"
    done
    wait_for "no units" no_units
    [ -f /root/config.saved ] && mv /root/config.saved /etc/vramd/config.toml
    sys_restart
}
# same_as_none USER WORDS... ID: USER is refused job ID exactly as a job that
# does not exist.
same_as_none() {
    local user=$1 id=${*: -1} hers none
    local words=("${@:2:$#-2}")
    hers=$(sys "$user" "${words[@]}" "$id" 2>&1) && fail "$user could ${words[*]} job $id"
    none=$(sys "$user" "${words[@]}" 99999 2>&1) && fail "$user: ${words[*]} 99999 worked"
    eq "$user ${words[*]} as for no job" "$hers" "$none"
    grep -q 'no such job' <<<"$hers" || fail "$user ${words[*]}: $hers"
}
