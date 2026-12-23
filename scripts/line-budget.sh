#!/bin/sh
# Non-test Rust lines must stay within the budget.
budget=9500
lines=$(find src -name '*.rs' -print0 | xargs -0 awk 'FNR==1{t=0} /^#\[cfg\(test\)\]/{t=1} !t{n++} END{print n}')
echo "non-test Rust lines: $lines (budget $budget)"
[ "$lines" -le "$budget" ]
