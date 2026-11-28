#!/bin/bash
# Diagnostics regression: each case must print the expected message.
cd "$(dirname "$0")"
IK=${IK:-../../target/release/ik8b}
fail=0
check() { out=$($IK build "$1" -o /tmp/diag.hex 2>&1); echo "$out" | grep -qF "$2" || { echo "FAIL $1: expected '$2', got: $out"; fail=1; }; }
check arity.ik "'@f' takes 1 argument, but 2 were given in function '@main' (line 6)"
check bounds.ik "index 9 is out of bounds for '\$b' (length 4) in function '@main' (line 4)"
check noreturn.ik "function '@f' can reach its end without a \`return\`"
check undefined.ik "undefined variable '\$y' in function '@main' (line 3)"
[ $fail = 0 ] && echo "diagnostics ok"
exit $fail
