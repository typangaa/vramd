#!/bin/sh
# Keeps the code from growing unnoticed. Not a hard limit: raise it on purpose, in a
# commit that says what the lines buy, and lower it after a removal pass.
budget=12000
lines=$(find src -name '*.rs' -print0 | xargs -0 awk 'FNR==1{t=0} /^#\[cfg\(test\)\]/{t=1} !t{n++} END{print n}')
echo "non-test Rust lines: $lines (budget $budget)"
[ "$lines" -le "$budget" ]
