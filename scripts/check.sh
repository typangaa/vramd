#!/usr/bin/env bash
# What CI checks, side by side on this machine, to find mistakes before a push:
# scripts/check.sh [--vm]. --vm adds the VM tests (KVM, several minutes).
# Commit first: like CI, it fails when web/dist differs from the last commit.
set -euo pipefail
cd "$(dirname "$0")/.."

rust() {
    cargo fmt --all --check
    cargo clippy --all-targets --locked -- -D warnings
    cargo test --all-targets --locked
    scripts/line-budget.sh
}
# With the newest Node 22, as in CI: the installed one may be too old for Astro.
node22() { npx -y -p node@22 -- "$@"; }
npm_checks() {
    cd "$1"
    [ node_modules/.package-lock.json -nt package-lock.json ] || node22 npm ci
    node22 npm run build
    [ "$1" = site ] || git diff --exit-code --stat dist
    node22 npx playwright install chromium
    node22 npm test
}
web() { npm_checks web; }
site() { npm_checks site; }
vm() { tests/vm/run.sh; }

case ${1:-} in
'') parts=(rust web site) ;;
--vm) parts=(rust web site vm) ;;
rust | web | site | vm) # one part, in the foreground
    "$1"
    exit
    ;;
*) sed -n '2,4s/^# //p' "$0" >&2; exit 2 ;;
esac

logs=$(mktemp -d)
pids=()
set -m # a process group for each part, to stop all of it
for part in "${parts[@]}"; do
    "scripts/check.sh" "$part" </dev/null >"$logs/$part" 2>&1 &
    pids+=($!)
done
trap 'for p in "${pids[@]}"; do kill -INT -- "-$p"; done 2>/dev/null; wait; exit 130' INT TERM
failed=0
for i in "${!parts[@]}"; do
    if wait "${pids[$i]}"; then
        echo "ok    ${parts[$i]}"
    else
        failed=1
        echo "FAIL  ${parts[$i]}, log: $logs/${parts[$i]}"
        tail -n 30 "$logs/${parts[$i]}"
    fi
done
[ "$failed" = 1 ] || rm -r "$logs"
exit "$failed"
