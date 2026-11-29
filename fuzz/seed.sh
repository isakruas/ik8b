#!/bin/sh
# Builds the seed corpus for `cargo +nightly fuzz run compile` from every ik
# source in the repository. Each seed is prefixed with the optimization-level
# byte the fuzz target reads first (2 = -O2).
set -e
cd "$(dirname "$0")/.."
mkdir -p fuzz/corpus/compile
i=0
for f in $(find tests std examples -name '*.ik' 2>/dev/null); do
    i=$((i + 1))
    { printf '\002'; cat "$f"; } > fuzz/corpus/compile/seed_$i
done
echo "$i seeds in fuzz/corpus/compile"
