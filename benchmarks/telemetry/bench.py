#!/usr/bin/env python3
# Copyright 2026 The ik8b Authors.
"""ik8b vs avr-gcc on the telemetry program, level for level.

Builds telemetry.ik with ik8b and telemetry.c with avr-gcc at -O0, -O1, -O2
and -O3, runs every binary on ik8bvm (ATmega328P) for all 256 GPIOR2 seeds,
checks each result against the same C file built for the host, and prints
the mean cycle count and the flash size of every build.

usage: bench.py [--ik PATH] [--seeds N] [--md results.md]
"""
import argparse, os, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
LEVELS = ["-O0", "-O1", "-O2", "-O3"]


def hex_size(path):
    n = 0
    with open(path) as f:
        for line in f:
            if line.startswith(":") and line[7:9] == "00":
                n += int(line[1:3], 16)
    return n


def run(cmd, **kw):
    return subprocess.run(cmd, check=True, capture_output=True, text=True, **kw).stdout


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ik", default=os.path.join(ROOT, "target", "release", "ik8b"))
    ap.add_argument("--seeds", type=int, default=256)
    ap.add_argument("--md", default=None)
    a = ap.parse_args()

    out = os.path.join(HERE, "build")
    os.makedirs(out, exist_ok=True)
    run(["cargo", "build", "--release", "--quiet"], cwd=os.path.join(HERE, "vmrun"))
    vmrun = os.path.join(HERE, "vmrun", "target", "release", "vmrun")

    host = os.path.join(out, "telemetry_host")
    run(["gcc", "-O2", "-Wall", "-Wextra", os.path.join(HERE, "telemetry.c"), "-o", host])
    want = [run([host, str(s)]).strip() for s in range(a.seeds)]

    builds = []
    for lvl in LEVELS:
        h = os.path.join(out, f"ik8b{lvl}.hex")
        run([a.ik, "build", os.path.join(HERE, "telemetry.ik"), "-o", h, lvl])
        builds.append((f"ik8b {lvl}", h))
        elf = os.path.join(out, f"gcc{lvl}.elf")
        h = os.path.join(out, f"gcc{lvl}.hex")
        run(["avr-gcc", "-mmcu=atmega328p", lvl, "-Wall", os.path.join(HERE, "telemetry.c"), "-o", elf])
        run(["avr-objcopy", "-O", "ihex", elf, h])
        builds.append((f"avr-gcc {lvl}", h))

    res = {}
    failed = False
    for name, h in builds:
        total, bad = 0, 0
        for s in range(a.seeds):
            o = run([vmrun, h, str(s)]).split()
            total += int(o[0].split("=")[1])
            if o[1].split("=")[1] != want[s]:
                bad += 1
        res[name] = (total / a.seeds, hex_size(h), bad)
        failed |= bad > 0
        print(f"{name:14} {total / a.seeds:10.0f} cycles {hex_size(h):6} B  wrong results: {bad}/{a.seeds}", flush=True)

    lines = ["| Level | ik8b cycles | avr-gcc cycles | gcc / ik8b | ik8b size | avr-gcc size |",
             "|---|---|---|---|---|---|"]
    for lvl in LEVELS:
        ic, isz, _ = res[f"ik8b {lvl}"]
        gc, gsz, _ = res[f"avr-gcc {lvl}"]
        lines.append(f"| {lvl} | {ic:,.0f} | {gc:,.0f} | {gc / ic:.2f}x | {isz:,} B | {gsz:,} B |")
    table = "\n".join(lines)
    print()
    print(table)
    if a.md:
        with open(a.md, "w") as f:
            f.write(f"Mean over {a.seeds} seeds, ATmega328P on ik8bvm.\n\n{table}\n")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
