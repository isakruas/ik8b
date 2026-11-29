#!/bin/bash
# Diagnostics regression: each case must print the expected message.
cd "$(dirname "$0")"
IK=${IK:-../../target/release/ik8b}
fail=0
check() { out=$($IK build "$1" -o /tmp/diag.hex 2>&1); echo "$out" | grep -qF "$2" || { echo "FAIL $1: expected '$2', got: $out"; fail=1; }; }
check arity.ik "'@f' takes 1 argument, but 2 were given in function '@main' (line 6)"
check bounds.ik "index 9 is out of bounds for '\$b' (length 4) in function '@main' (line 4)"
check narrow.ik "implicit narrowing from u16 to u8 in assignment to '\$n' in function '@main'; the value is truncated (state the intent with a typed declaration \`ram imut \$x: u8 = ...\`, a mask \`& 0xFF\`, or a division \`/ 256\`)"
out=$($IK build narrow_explicit.ik -o /tmp/diag.hex 2>&1); echo "$out" | grep -q "narrowing" && { echo "FAIL narrow_explicit.ik: unexpected warning: $out"; fail=1; }
check noreturn.ik "function '@f' can reach its end without a \`return\`"
check shadow.ik "'\$q' is already declared in this scope (at line 3); an inner block cannot redeclare a visible name (line 4)"
check global_eeprom.ik "file-scope EEPROM variable '\$cfg' (line 2) is not supported"
check global_imut.ik "cannot assign to immutable variable '\$k'"
check global_init.ik "the initializer of file-scope variable '\$n' (line 2) must be a compile-time constant"
check global_shadow.ik "'\$t' is already declared in this scope (at file scope, line 2); an inner block cannot redeclare a visible name (line 4)"
check too_big.ik "Memory Error: the program needs"
check too_big.ik "'attiny13a' has 1024 bytes"
check undefined.ik "undefined variable '\$y' in function '@main' (line 3)"
[ $fail = 0 ] && echo "diagnostics ok"
exit $fail
