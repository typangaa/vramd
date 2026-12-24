# A newer package restarts both services and keeps the job store and the config.
VRAMD_PATH=/usr/bin/vramd
export DEBIAN_FRONTEND=noninteractive
new=$(ls /root/deb/vramd_*vmtest2*.deb)
ahist() { sys alice history --json --limit 1000; }
done_jobs() { ahist | python3 -c 'import json,sys; print(sum(j["state"] == "done" for j in json.load(sys.stdin)))'; }
has_done() { [ "$(done_jobs)" -ge "$1" ]; }
ids() { ahist | python3 -c 'import json,sys; print(sorted(j["id"] for j in json.load(sys.stdin)))'; }

before=$(ids)
[ "$before" != "[]" ] || fail "no job from the install test"
echo "# edited by the admin" >>/etc/vramd/config.toml
db=$(stat -c '%i' /var/lib/vramd/vramd.db)
daemon=$(systemctl show -p MainPID --value vramd)
helper=$(systemctl show -p MainPID --value vramd-helper)

dpkg -i "$new"
eq "version" "$(dpkg-query -W -f='${Version}' vramd)" "$(basename "$new" | cut -d_ -f2)"
wait_for "helper" systemctl is-active vramd-helper
wait_for "daemon" systemctl is-active vramd
[ "$(systemctl show -p MainPID --value vramd)" != "$daemon" ] || fail "daemon not restarted"
[ "$(systemctl show -p MainPID --value vramd-helper)" != "$helper" ] || fail "helper not restarted"
wait_for "status" sys alice status
eq "job store" "$(stat -c '%i' /var/lib/vramd/vramd.db)" "$db"
eq "history" "$(ids)" "$before"
grep -qx '# edited by the admin' /etc/vramd/config.toml || fail "config replaced"

# The upgraded system still takes jobs, with the next id.
id=$(ssubmit alice --no-gpu -- true)
wait_for "job $id done" has_done 2
