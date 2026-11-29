# ikfuzz

Differential and metamorphic testing for the ik8b compiler and the ik8bvm
simulator. ikfuzz generates random, undefined-behaviour-free ik programs
together with an equivalent C program (the oracle), runs both, and requires
every answer to agree. It also checks the standard library against C, runs
ik8bvm against simavr instruction by instruction, and enumerates every 8-bit
operator exhaustively.

Testing finds bugs; it does not prove their absence. Absolute guarantees would
need a formally verified compiler. ikfuzz is built to make the remaining bugs
as hard to hide as practical.

## Requirements

- Python 3.9 or later (standard library only)
- `gcc` with UBSan and ASan (builds and checks the C oracle on the host)
- simavr with its development headers (`libsimavr-dev`) and `libelf`; the
  `simrun` and `simtrace` runners are built into `build/` on first use
- optional: `avr-gcc`, to compile the C oracle for the target as well

The compiler under test is `target/release/ik8b`, or the binary named by the
`IK8B` environment variable.

## Commands

Run from `tools/ikfuzz`:

```
python3 -m ikfuzz gen SEED [--mcu M] [--size N]       print one program and its C oracle
python3 -m ikfuzz check SEED [--mcu M] [--avr-gcc]    run one case differentially (JSON result)
python3 -m ikfuzz campaign START COUNT [--mcu M] [--size N] [-j N] [--out DIR] [--avr-gcc-every K]
python3 -m ikfuzz reduce SEED [--mcu M] [--size N]    minimise a failing case
python3 -m ikfuzz reduce-text FILE.ik PREDICATE       minimise any .ik file while a shell predicate holds
python3 -m ikfuzz emi START COUNT [--mcu M] [--variants K]  equivalence-modulo-inputs variants must agree
python3 -m ikfuzz exhaustive [--mcu M] [--filter F]    every operator on every 8-bit operand pair
python3 -m ikfuzz lockstep START COUNT [--mcu M]      ik8bvm against simavr after every instruction
python3 -m ikfuzz stdcheck [--case NAME,...] [-j N]   std/ against C at every optimisation level
```

A seed always produces the same program for a given MCU and size, so a seed
number is a complete bug report.

## What one case checks

For each generated program the harness collects:

1. the C oracle built by the host `gcc` with UBSan and ASan, which also
   rejects a program that hits undefined behaviour on the path it runs;
2. ik8b at `-O0`, `-O1`, `-O2` and `-O3`, each image run on ik8bvm;
3. the same images run on simavr (for the cores simavr models);
4. optionally the C oracle built by `avr-gcc` and run on simavr, which
   cross-checks the oracle and the simulator.

Programs write a checksum of their state to output registers. Every answer
must match the oracle, and every run must halt.

With `IKFUZZ_TV=1` the compiler also performs **per-pass translation
validation**: its IR interpreter (`src/codegen/interp.rs`) runs the program
before optimisation and after every pass on every function. A difference
names the exact pass that changed the program's meaning.

## The generator

`ikfuzz/gen.py` writes programs in the style of Csmith and YARPGen:

- **swarm testing**: each program enables a random subset of types, operators
  and features (calls, recursion, function pointers and tables, pointers,
  arrays, flash and EEPROM data, switches, loops, file-scope variables, ...),
  so rare feature combinations are reached;
- **UB-free by construction**: array indices are masked or bounded by
  induction ranges, divisors are made non-zero, pointers only point into
  live objects (never into a block that ends before the pointer does), and
  recursion depth is a strictly decreasing argument;
- **checksums**: every block folds the variables it declared into an
  accumulator, so a wrong value anywhere reaches the output.

`ikfuzz/model.py` holds the program model and both printers (ik and C). The C
printer follows the ik typing rules exactly (the join rule for binary
operators, literal typing from context, truncation on assignment).

## Other techniques

- `emi.py`: equivalence modulo inputs. Code that cannot run for the program's
  inputs is inserted, and live code is wrapped in always-true guards; every
  variant must give the original result.
- `exhaustive.py`: every unary and binary operator, for every 8-bit operand
  pair and type, at every optimisation level.
- `lockstep.py`: random AVR instruction streams (ALU, multiply, memory,
  `LPM`/`ELPM`, stack, I/O, skips, branches, calls and returns) run on ik8bvm
  and on simavr; registers, SREG, SP, RAMPZ/EIND, the cycle count and a hash
  of SRAM are compared after every instruction (`simtrace.c` gives simavr's
  side).
- `stdcheck.py`: each `std/` routine (conversions, CRC, memory, strings,
  character classes, bit rotations) against a C reference, on many inputs.
- `reduce.py`: delta debugging on the program model (drops functions,
  statements and expressions, then simplifies what is left) while the failure
  persists. `reduce-text` works on any `.ik` file.

## Fuzzing the front end

`fuzz/` at the repository root holds a cargo-fuzz target that feeds arbitrary
bytes to the whole compiler at a random optimisation level. Every input must
compile or fail with a diagnostic; a panic is a bug. See `fuzz/seed.sh` to
build the starting corpus from the repository's `.ik` files.
