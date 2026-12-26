# The Claude Code plugin is in the package, and its hook gives a command a unit of its
# own, except inside a vramd job.
VRAMD_PATH=/usr/bin/vramd
plugin=/usr/share/vramd/plugins/vramd
python3 -m json.tool /usr/share/vramd/.claude-plugin/marketplace.json >/dev/null
python3 -m json.tool $plugin/.claude-plugin/plugin.json >/dev/null
[ -f $plugin/skills/vramd/SKILL.md ] || fail "no skill"

hook=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["hooks"]["SessionStart"][0]["hooks"][0]["command"])' <$plugin/hooks/hooks.json)
env=/home/alice/claude-env
as alice env CLAUDE_PLUGIN_ROOT=$plugin CLAUDE_ENV_FILE=$env sh -c "$hook"
as alice env CLAUDE_PLUGIN_ROOT=$plugin sh -c "$hook" || fail "the hook fails without CLAUDE_ENV_FILE"

command=". $env; cat /proc/self/cgroup; exit 7"
in_unit() { as alice systemd-run --user --wait --pipe --quiet --collect --unit="$1" bash -c "$command"; }
code=0
out=$(in_unit terminal) || code=$?
eq "exit code" "$code" 7
[[ $out == *user@*/agent-cmd-*.scope ]] || fail "in a terminal: $out"
out=$(in_unit vramd-job-1) || true
[[ $out == */vramd-job-1.service ]] || fail "in a user mode job: $out"
id=$(ssubmit alice --no-gpu -- bash -c "$command")
code=0
sys alice wait "$id" || code=$?
eq "exit code of the job" "$code" 7
out=$(sys alice logs "$id")
[[ $out == */vramd-job-$id.service* ]] || fail "in a system mode job: $out"
