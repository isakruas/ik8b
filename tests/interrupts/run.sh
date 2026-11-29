#!/bin/bash
# Interrupt-driven programs, run on the built-in simulator (ik8bvm) and, when
# the simavr runner from tools/ikfuzz is built, on simavr too.
cd "$(dirname "$0")"
IK=${IK:-$([ -x ../../ik8b ] && echo ../../ik8b || echo ../../target/release/ik8b)}
SIMRUN=${SIMRUN:-../../tools/ikfuzz/build/simrun}
fail=0
for f in *.ik; do
  for o in -O0 -O1 -O2 -O3; do
    out=$($IK run "$f" $o -o /tmp/irq-test.hex 2>&1)
    r16=$(echo "$out" | grep -o 'R16 = 0x[0-9A-Fa-f]*' | awk '{print $3}')
    [ "$r16" = "0x01" ] || { echo "FAIL $f $o (ik8bvm): R16 = '$r16'"; fail=1; }
    if [ -x "$SIMRUN" ]; then
      mcu=$(grep -m1 '^target ' "$f" | awk '{print $2}')
      s=$("$SIMRUN" /tmp/irq-test.hex "$mcu" 20000000 --peek 0x10)  # r16
      echo "$s" | grep -q 'status=halt' && echo "$s" | grep -q "peek=01$" \
        || { echo "FAIL $f $o (simavr): $s"; fail=1; }
    fi
  done
done
[ $fail = 0 ] && echo "interrupts ok"
exit $fail
