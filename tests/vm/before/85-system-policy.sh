# Per-user limits, quotas and time limits, and what why, usage, history and drain
# tell each user, through the system daemon.
trap sys_reset EXIT
sys_config <<'TOML'
[limits.user.bob]
max_running = 1
max_gpus = 1
max_queued = 2
max_time = "1h"
interactive = false

[limits.group.grp-a]
max_gpus = 1
TOML
# refusal WHY USER ARGS...: a submission that is turned down with WHY.
refusal() {
    local why=$1 user=$2 out
    shift 2
    out=$(ssubmit "$user" "$@" -- true 2>&1) && fail "$user was let in: $* -> $out"
    grep -qF "$why" <<<"$out" || fail "$user $*: $out"
}
detail_has() { grep -qF "$2" <<<"$(sjob "$1" detail)"; }

# bob's limits are bob's alone.
refusal 'never fits: above your limit of 1 cards' bob --gpus 2
refusal 'you may not submit interactive jobs' bob --no-gpu --class interactive
refusal 'time limit above your maximum of 3600 s' bob --no-gpu --time 2h
hers=$(ssubmit alice --gpu 0 --name alice-secret -- sleep 600)
swait "$hers" running
first=$(ssubmit bob --gpu 1 -- sleep 600)
swait "$first" running
second=$(ssubmit bob --no-gpu -- true)
wait_for "bob's running limit" detail_has "$second" 'at your limit of 1 running jobs'
eq "held back" "$(sjob "$second" state)" queued
third=$(ssubmit bob --no-gpu -- true)
refusal 'you already have 2 jobs queued' bob --no-gpu
swait "$(ssubmit alice --no-gpu -- true)" done
swait "$(ssubmit carol --no-gpu -- true)" done

# The group limit binds alice, and not carol, who is not in it.
refusal 'never fits: above your limit of 1 cards' alice --gpus 2
wide=$(ssubmit carol --gpus 2 -- true)
sys carol cancel "$wide"

# why: her job, running or ended, is to bob as no job at all.
grep -q "job $second: queued, waiting: at your limit" <<<"$(sys bob why "$second")" || fail "bob's why"
grep -q "job $hers: running" <<<"$(sys alice why "$hers")" || fail "alice's why"
grep -q "job $hers: running" <<<"$(sys carol why "$hers")" || fail "the admin's why"
ended=$(ssubmit alice --no-gpu -- true)
swait "$ended" done
same_as_none bob why "$hers"
same_as_none bob why "$ended"
same_as_none bob logs "$ended"
same_as_none bob wait "$hers"
same_as_none bob wait "$ended"
timeout 30 runuser -u alice -- /usr/local/bin/vramd wait "$ended" || fail "alice cannot wait for her job"
# Nor can he wait for it, which would tell him how it ends.
for on in "$hers" "$ended" 99999; do
    out=$(ssubmit bob --no-gpu --after "ok:$on" -- true 2>&1) && fail "bob waits for job $on"
    grep -q 'no such job' <<<"$out" || fail "after $on: $out"
done

# history holds one's own jobs; an admin's holds all.
owners() { sys "$1" history --json --limit 1000 | python3 -c 'import json,sys; print(*sorted({j["user"] for j in json.load(sys.stdin)}))'; }
eq "bob's history" "$(owners bob)" bob
eq "alice's history" "$(owners alice)" alice
all=$(owners carol)
[[ $all == *alice*bob* ]] || fail "the admin's history: $all"

# usage likewise.
sleep 2
users() { sys "$1" usage | awk '{print $1}' | sort | xargs; }
eq "bob's usage" "$(users bob)" bob
eq "alice's usage" "$(users alice)" alice
all=$(users carol)
[[ $all == *alice*bob* ]] || fail "the admin's usage: $all"

# drain: for admins. Everyone may see that a card is drained, and why.
sys carol cancel "$third"
sys bob cancel "$second"
sys bob cancel "$first"
swait "$first" cancelled
out=$(sys bob drain 1 --reason mine 2>&1) && fail "bob drained a card"
grep -q 'only an admin' <<<"$out" || fail "drain: $out"
eq "nothing drained" "$(sys carol drain)" '[]'
sys carol drain 1 --reason fan-noise
out=$(sys bob undrain 1 2>&1) && fail "bob undrained a card"
grep -q 'only an admin' <<<"$out" || fail "undrain: $out"
shown=$(sys bob drain)
grep -q fan-noise <<<"$shown" || fail "bob cannot see why"
who="\"by_uid\": $(id -u carol)"
grep -q "$who" <<<"$(sys carol drain)" || fail "the admin cannot see who: $(sys carol drain)"
if grep -q "$who" <<<"$shown"; then fail "bob sees which admin drained: $shown"; fi
drained=$(ssubmit bob --gpu 1 -- true)
sleep 2
eq "drained card" "$(sjob "$drained" state)" queued
sys_restart
sleep 2
eq "drained after a restart" "$(sjob "$drained" state)" queued
sys carol undrain 1
swait "$drained" done

# A time limit ends the job: submitted with --time, attached, and by default.
id=$(ssubmit alice --no-gpu --time 3s -- sleep 600)
swait "$id" timeout
grep -q '^time limit' <<<"$(sjob "$id" detail)" || fail "detail: $(sjob "$id" detail)"
code=0
timeout 60 runuser -u alice -- /usr/local/bin/vramd run --no-gpu --cpus 1 --ram 200M --time 3s -- sleep 600 2>/dev/null || code=$?
[[ $code != 0 && $code != 124 ]] || fail "the run outlived its limit: $code"
wait_for "only alice's card job left" sh -c '[ "$(systemctl list-units --all --no-legend "vramd-job-*" "vramd-run-*" | wc -l)" = 1 ]'
sys carol cancel "$hers"
swait "$hers" cancelled
sys_config <<'TOML'
[limits.user.bob]
default_time = "3s"
TOML
id=$(ssubmit bob --no-gpu -- sleep 600)
swait "$id" timeout
swait "$(ssubmit alice --no-gpu -- sleep 5)" done

# A spent card-hours quota holds bob's card jobs back, and only his.
sys_config </dev/null
swait "$(ssubmit bob --gpu 0 -- sleep 6)" done
# 0.001 card-hours are 3.6 card-seconds; usage is worked out afresh at a start.
sys_config <<'TOML'
[limits.user.bob]
gpu_hours = 0.001
window_days = 7
TOML
spent=$(ssubmit bob --gpu 0 -- true)
wait_for "the quota" detail_has "$spent" 'card-hours per 7 days used up'
grep -q 'card-hours' <<<"$(sys bob why "$spent")" || fail "why does not say"
swait "$(ssubmit alice --gpu 0 -- true)" done
eq "still held" "$(sjob "$spent" state)" queued
