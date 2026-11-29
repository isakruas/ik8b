# Telemetry benchmark: a whole application, ik8b vs avr-gcc

The kernels in `../suite` each measure one loop. This benchmark measures a
complete program instead: `telemetry.ik` and `telemetry.c` are the same
embedded application, written algorithm for algorithm in each language and
commented in both.

The program is a miniature radio ground station:

- **Producer.** A 16-bit LCG seeded from `GPIOR2` builds 48 frames
  (`0xA5 | LEN | TYPE | PAYLOAD | CRC16`) in a 256-byte ring buffer, with line
  noise, fake headers, and about one frame in eight corrupted after its CRC.
- **Parser.** A 6-state byte-at-a-time state machine recomputes the
  CRC-16/CCITT bit by bit. Its state persists between bursts, so a false sync
  inside the noise can swallow the next frame.
- **Dispatch through a table of function pointers** to five handlers:
  - a recursive quicksort with statistics;
  - an `i16` stack virtual machine with 8 opcodes, including signed divide
    and remainder;
  - a signed fixed-point 2-pole IIR filter;
  - an integer square root and a recursive GCD;
  - Fletcher-16.
- **Summary.** A running digest and a final mix through a function with seven
  16-bit arguments, which is more than fits in argument registers. The 16-bit
  result is written to `GPIOR0`/`GPIOR1`.

Between them, these parts exercise recursion, indirect calls, stack-passed
arguments, signed and unsigned 8/16-bit arithmetic, division by constants and
by variables, switch dispatch, pointer walking, and loops nested inside state
machines.

## Method

- **Same optimization level on both sides.** ik8b `-O0` runs against
  avr-gcc `-O0`, `-O1` against `-O1`, and so on up to `-O3`. Each compiler
  picks a different level when no flag is given (ik8b `-O2`, gcc `-O0`), so
  the levels are always passed explicitly.
- **Opaque input.** Both programs read their seed from `GPIOR2`, so neither
  compiler can precompute the work. The C side uses `volatile` only for the
  I/O registers.
- **Every result is checked.** `telemetry.c` also builds for the host, which
  gives an oracle independent of both AVR compilers. Every build runs for all
  256 seeds, and each output must match the host's. `bench.py` exits
  non-zero on any mismatch.
- **Cycles are counted on ik8bvm** (ATmega328P), from reset to the final
  self-loop, including each toolchain's startup code. simavr gives the same
  counts, within one cycle.
- **Size** is the flash image size in bytes.

## Results

Mean over the 256 seeds, with avr-gcc 7.3.0:

| Level | ik8b cycles | avr-gcc cycles | gcc / ik8b | ik8b size | avr-gcc size |
|---|---|---|---|---|---|
| -O0 | 414,356 | 770,995 | 1.86x | 3,268 B | 4,200 B |
| -O1 | 308,370 | 312,979 | 1.01x | 3,296 B | 3,140 B |
| -O2 | 306,522 | 315,187 | 1.03x | 3,366 B | 3,386 B |
| -O3 | 267,005 | 267,983 | 1.00x | 4,566 B | 6,208 B |

A ratio above 1 means ik8b is faster. ik8b produces correct results at every
level. It is 1.86x faster than gcc at `-O0`, 1% faster at `-O1`, 3% faster at
`-O2` and level with it at `-O3`, and its code is smaller than gcc's at every
level except `-O1` (3% larger).

What closed the gap to gcc (it was 23% at `-O1`, 3% at `-O2` and 6% at `-O3`):

- **Promotion of the parser state.** `$ps`, `$cr` and `$cnt` are arrays whose
  address is passed to `@feed`. Once `@feed` is inlined, nothing else sees the
  address, so the fields become SSA values in registers instead of RAM slots
  reloaded through `ldi r30`/`ldi r31` on every access.
- **Jump threading of the parser.** With the state in a register, each case of
  the parser's `switch` sets the next state to a constant, so the threader
  routes it past the loop header straight to the next case's code instead of
  re-testing the state on every byte.
- **`-O1` inlining and loop passes.** `-O1` now inlines functions called once,
  promotes locals, threads jumps and runs the loop passes (rotation, induction
  variables, invariant hoisting).

What is left: with the parser state in registers, the inner loop keeps more
values alive across the indirect handler call than there are call-saved
registers, and the allocator spills some of them to fixed RAM slots. The
allocator does not split live ranges, so a spilled value is reloaded at every
use in the loop instead of only around the call.

## Reproduce

Requirements: Rust, `gcc`, `gcc-avr`, `avr-libc`, Python 3. The ik8bvm
submodule must be checked out (`git submodule update --init tools/ik8bvm`).

```sh
cargo build --release                 # from the repository root
python3 benchmarks/telemetry/bench.py --md benchmarks/telemetry/results.md
```

`vmrun/` is the small ik8bvm driver used here:

```sh
vmrun/target/release/vmrun build/ik8b-O3.hex 90                  # seed 90
vmrun/target/release/vmrun build/ik8b-O3.hex 0 --prof prof.txt   # cycles per function
```
