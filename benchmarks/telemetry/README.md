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
| -O0 | 422,997 | 770,995 | 1.82x | 3,242 B | 4,200 B |
| -O1 | 405,624 | 312,979 | 0.77x | 3,196 B | 3,140 B |
| -O2 | 324,750 | 315,187 | 0.97x | 3,196 B | 3,386 B |
| -O3 | 286,120 | 267,983 | 0.94x | 4,418 B | 6,208 B |

A ratio above 1 means ik8b is faster. ik8b produces correct results at every
level, and its code is smaller than gcc's at `-O0`, `-O2` and `-O3`. On speed,
gcc is 3% faster at `-O2` and 6% faster at `-O3`, while ik8b is 1.8x faster
at `-O0`. ik8b `-O1` has no inlining and no loop passes, so it trails gcc
`-O1` by 23%.

The remaining gap, measured per function with `vmrun --prof`:

- **Parser state addressing.** Most of the gap is in the producer and parser
  loop in `@main`. ik8b reloads the base address of the parser's state arrays
  (`ldi r30`/`ldi r31`) before almost every field access, even when Z already
  holds it.
- **Pointer parameters spill.** In the virtual machine handler, the payload
  pointer is spilled to a fixed RAM slot on every iteration.
- **Unrolled CRC branches.** In the unrolled CRC at `-O3`, the "bit set" path
  is placed out of line and jumps back, costing two extra branches per set bit.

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
