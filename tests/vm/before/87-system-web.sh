# The web interface in system mode: each user's view, and logs read through the
# helper only for who may.
trap sys_reset EXIT
web=http://127.0.0.1:8788
# A one-time code of USER's, to be traded for a token.
code_of() { local url; url=$(sys "$1" web 2>/dev/null); echo "${url#*code=}"; }
trade() { curl -s -H 'content-type: application/json' -d "{\"code\":\"$1\"}" $web/api/session; }
field() { python3 -c 'import json,sys; print(json.load(sys.stdin).get(sys.argv[1]))' "$1"; }
code=$(code_of alice)
alice=$(trade "$code" | field token)
grep -q error <<<"$(trade "$code")" || fail "a code worked twice"
bob=$(trade "$(code_of bob)" | field token)
carol=$(trade "$(code_of carol)" | field token)
# api TOKEN PATH [CURL-ARGS...]: the status code on a line, then the body.
api() {
    local token=$1 path=$2
    shift 2
    curl -s -o /tmp/api -w '%{http_code}\n' -H "Authorization: Bearer $token" "$@" "$web$path"
    cat /tmp/api
}
post() { api "$1" "$2" -H 'content-type: application/json' -d "${3:-null}"; }
status_of() { head -n1 <<<"$1"; }
body_of() { tail -n +2 <<<"$1"; }
out=$(body_of "$(api "$bob" /api/session)")
eq "bob is" "$(field user <<<"$out") $(field admin <<<"$out")" "bob False"
eq "carol is admin" "$(body_of "$(api "$carol" /api/session)" | field admin)" True
eq "no token" "$(status_of "$(api nonsense /api/status)")" 401
eq "foreign host" "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: evil.example' $web/api/status)" 403

id=$(ssubmit alice --gpu 0 --name hush-web -- sh -c 'echo hush-line; exec sleep 600')
wait_for "output" sh -c "runuser -u alice -- /usr/local/bin/vramd logs $id | grep -q hush-line"

# Alice sees her job and its log, and so does the admin.
for t in "$alice" "$carol"; do
    grep -q '"label":"hush-web"' <<<"$(api "$t" /api/status)" || fail "no label: $(api "$t" /api/status)"
    grep -q hush-web <<<"$(api "$t" /api/jobs)" || fail "not listed"
    grep -q hush-web <<<"$(api "$t" "/api/jobs/$id")" || fail "no detail"
    out=$(api "$t" "/api/jobs/$id/log")
    eq "log status" "$(status_of "$out")" 200
    grep -qF '"data":"hush-line\n"' <<<"$out" || fail "log: $out"
done

# Bob sees that a card is taken, and nothing about whose it is.
seen=$(api "$bob" /api/status; api "$bob" /api/jobs; api "$bob" /api/usage)
if grep -E 'hush|alice' <<<"$seen"; then fail "bob learnt something on the web"; fi
grep -q '"job_id":null,"label":null,"user":null' <<<"$seen" || fail "bob sees no allocation: $seen"
for path in "" /log "/log?offset=0"; do
    hers=$(api "$bob" "/api/jobs/$id$path")
    eq "bob GET job$path" "$(status_of "$hers")" 404
    eq "as for no job: $path" "$hers" "$(api "$bob" "/api/jobs/99999$path")"
done
hers=$(post "$bob" "/api/jobs/$id/cancel")
eq "bob cancels" "$(status_of "$hers")" 404
eq "cancel as for no job" "$hers" "$(post "$bob" /api/jobs/99999/cancel)"
eq "still running" "$(sjob "$id" state)" running

# Draining is the admin's.
eq "bob drains" "$(status_of "$(post "$bob" /api/gpus/1/drain '{"reason":"x"}')")" 403
eq "alice drains" "$(status_of "$(post "$alice" /api/gpus/1/drain '{"reason":"x"}')")" 403
eq "nothing drained" "$(sys carol drain)" '[]'
eq "carol drains" "$(status_of "$(post "$carol" /api/gpus/1/drain '{"reason":"web-reason"}')")" 200
grep -q web-reason <<<"$(api "$bob" /api/status)" || fail "bob cannot see why"
eq "bob resumes" "$(status_of "$(post "$bob" /api/gpus/1/resume)")" 403
grep -q web-reason <<<"$(sys carol drain)" || fail "bob resumed it"
eq "carol resumes" "$(status_of "$(post "$carol" /api/gpus/1/resume)")" 200

eq "alice cancels" "$(status_of "$(post "$alice" "/api/jobs/$id/cancel")")" 200
swait "$id" cancelled
eq "log out" "$(status_of "$(api "$bob" /api/session -X DELETE)")" 200
eq "after it" "$(status_of "$(api "$bob" /api/status)")" 401
