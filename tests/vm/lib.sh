# Helpers for guest test scripts, which run as root.

# as USER CMD...: in the user's home, with access to their systemd manager.
as() {
    local user=$1
    shift
    runuser -u "$user" -- env HOME="/home/$user" USER="$user" \
        XDG_RUNTIME_DIR="/run/user/$(id -u "$user")" \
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
