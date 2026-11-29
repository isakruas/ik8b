# ik8b vs avr-gcc benchmark suite

Twelve small kernels, each written twice with the same algorithm: `NAME.ik`
(ik8b) and `NAME.c` (avr-gcc). `hdr.ik` and `common.h` hold the shared
target and I/O setup.

- **Inputs are opaque.** Both versions read a seed from `GPIOR2` at reset, so
  neither compiler can fold the work away at compile time. The C side uses
  `volatile` only for that read and for writing the 16-bit result to
  `GPIOR0`/`GPIOR1`.
- **Results are checked.** Every binary runs with three seeds (0x00, 0x5A,
  0xC3) and its output must match gcc `-Os`. A mismatch shows as
  "wrong result" and makes `bench.py` exit non-zero.
- **Cycles** are counted by simavr (ATmega328P, 16 MHz) from reset to the
  final endless loop, including each toolchain's startup code. **Size** is
  the flash image size in bytes.
- gcc runs at `-Os`, `-O2` and `-O3`, plus `-Os`/`-O2` with `noinline` on the
  kernels (`-DNOINL`).

## Reproduce

Requirements: Rust, `gcc-avr`, `avr-libc`, `libsimavr-dev`, `libelf-dev`
and Python 3.

```sh
cargo build --release                 # from the repository root
cd benchmarks/suite
make                                  # builds simavr_run, writes results.md / results.rst
```

To compare against an earlier ik8b, build it in its own checkout and pass the
binary:

```sh
git worktree add ../ik8b-old <commit> && (cd ../ik8b-old && cargo build --release)
make IK8B_OLD=../ik8b-old/target/release/ik8b
```

Earlier releases scaled pointer arithmetic in bytes, so `matmul.legacy.ik`
(the same kernel with byte offsets on its `u16` pointer) is used for them.
They also zero all of SRAM at reset, about 12,300 cycles on the ATmega328P,
which is included in their totals.

`simavr_run HEX MCU [MAX_STEPS] [GPIOR2]` stops when the program counter
stops moving and prints the cycle count and the GPIOR registers.
