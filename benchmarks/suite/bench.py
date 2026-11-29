#!/usr/bin/env python3
# Copyright 2026 The ik8b Authors.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
"""ik8b vs avr-gcc benchmark suite on simavr (ATmega328P, 16 MHz).

Each benchmark is a pair NAME.ik / NAME.c implementing the same algorithm.
Both read a seed from GPIOR2 at reset, so neither compiler can fold the
work at compile time, and write a 16-bit result to GPIOR0/GPIOR1. Every
binary runs with three seeds and its outputs must match gcc -Os.

Cycles are counted from reset to the final `loop * { }` / `for(;;)`,
including each toolchain's startup code. Size is the flash image size.

usage: bench.py [--ik PATH] [--ik-old PATH] [--run PATH] [--md FILE] [--rst FILE] [NAME...]
"""
import argparse, json, math, os, re, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
NAMES = ["crc16", "dot", "sort", "fib", "fletcher", "sieve", "popcount",
         "itoa", "xorshift", "matmul", "fsm", "memcpy"]
SEEDS = ["0x00", "0x5A", "0xC3"]
MCU = "atmega328p"


def hexsize(path):
    n = 0
    for line in open(path):
        if line.startswith(":") and line[7:9] == "00":
            n += int(line[1:3], 16)
    return n


def sim(run, hexfile, seed):
    out = subprocess.run([run, hexfile, MCU, "50000000", seed],
                         capture_output=True, text=True).stdout
    m = re.search(r"cycles=(\d+).*GPIOR0=0x(..) GPIOR1=0x(..)", out)
    if not m:
        raise RuntimeError(f"simulation failed: {out}")
    return int(m.group(1)), m.group(2) + m.group(3)


def build_ik(ik, name, tmp, legacy):
    src = os.path.join(HERE, f"{name}.legacy.ik")
    if not (legacy and os.path.exists(src)):
        src = os.path.join(HERE, f"{name}.ik")
    full = os.path.join(tmp, f"{name}.ik")
    with open(full, "w") as f:
        f.write(open(os.path.join(HERE, "hdr.ik")).read() + open(src).read())
    h = os.path.join(tmp, f"{name}.hex")
    args = [ik, "build", full, "-o", h] + ([] if legacy else ["-O2"])
    r = subprocess.run(args, capture_output=True, text=True)
    if r.returncode:
        raise RuntimeError(r.stdout + r.stderr)
    return h


def build_gcc(name, tmp, opt, noinline):
    elf = os.path.join(tmp, "c.elf")
    h = os.path.join(tmp, f"{name}_c.hex")
    args = ["avr-gcc", f"-mmcu={MCU}", opt, "-I", HERE,
            os.path.join(HERE, f"{name}.c"), "-o", elf]
    if noinline:
        args.append("-DNOINL")
    subprocess.run(args, check=True)
    subprocess.run(["avr-objcopy", "-O", "ihex", "-R", ".eeprom", elf, h], check=True)
    return h


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ik", default=os.path.join(ROOT, "target", "release", "ik8b"))
    ap.add_argument("--ik-old", help="an earlier ik8b binary to compare against")
    ap.add_argument("--run", default=os.path.join(HERE, "simavr_run"))
    ap.add_argument("--md", help="write a Markdown table here")
    ap.add_argument("--rst", help="write an RST table here")
    ap.add_argument("--json", help="write raw results here")
    ap.add_argument("names", nargs="*")
    a = ap.parse_args()
    names = a.names or NAMES

    cfgs = [("ik8b", ("ik", a.ik, False))]
    if a.ik_old:
        cfgs.insert(0, ("ik8b old", ("ik", a.ik_old, True)))
    for opt in ["-Os", "-O2", "-O3"]:
        cfgs.append((f"gcc {opt}", ("gcc", opt, False)))
    for opt in ["-Os", "-O2"]:
        cfgs.append((f"gcc {opt} noinline", ("gcc", opt, True)))

    res, ok = {}, True
    with tempfile.TemporaryDirectory() as tmp:
        for n in names:
            row = {}
            for label, c in cfgs:
                try:
                    if c[0] == "ik":
                        h = build_ik(c[1], n, tmp, c[2])
                    else:
                        h = build_gcc(n, tmp, c[1], c[2])
                except RuntimeError as e:
                    row[label] = None
                    print(f"{n}: {label} failed to build: {str(e).strip()[:200]}", file=sys.stderr)
                    continue
                runs = [sim(a.run, h, s) for s in SEEDS]
                row[label] = (runs[1][0], hexsize(h), [r[1] for r in runs])
            ref = row["gcc -Os"][2]
            for label, v in row.items():
                if v is not None and v[2] != ref:
                    print(f"{n}: {label} output {v[2]} != gcc -Os {ref}", file=sys.stderr)
                    row[label] = (v[0], v[1], "WRONG")
                    ok = False
            res[n] = row
            print(n, "  ".join(f"{k}:{v[0]}c/{v[1]}B" if v else f"{k}:n/a"
                               for k, v in row.items()), flush=True)

    labels = [l for l, _ in cfgs]
    # geometric means relative to the current ik8b
    gm = {}
    for l in labels:
        rc = [res[n][l][0] / res[n]["ik8b"][0] for n in names
              if res[n].get(l) and res[n][l][2] != "WRONG" and res[n]["ik8b"]]
        rs = [res[n][l][1] / res[n]["ik8b"][1] for n in names
              if res[n].get(l) and res[n][l][2] != "WRONG" and res[n]["ik8b"]]
        if rc:
            gm[l] = (math.exp(sum(map(math.log, rc)) / len(rc)),
                     math.exp(sum(map(math.log, rs)) / len(rs)), len(rc))

    def cell(v):
        if v is None:
            return "does not build"
        if v[2] == "WRONG":
            return "wrong result"
        return f"{v[0]:,} / {v[1]}"

    if a.md:
        with open(a.md, "w") as f:
            f.write("| benchmark | " + " | ".join(labels) + " |\n")
            f.write("|---" * (len(labels) + 1) + "|\n")
            for n in names:
                f.write(f"| {n} | " + " | ".join(cell(res[n].get(l)) for l in labels) + " |\n")
            f.write("| **geomean vs ik8b** | " + " | ".join(
                f"{gm[l][0]:.2f}x / {gm[l][1]:.2f}x" if l in gm else "" for l in labels) + " |\n")
    if a.rst:
        w = [max(len(x) for x in [l] + [cell(res[n].get(l)) for n in names] + ["0.00x / 0.00x"]) for l in labels]
        w0 = max(len("geomean vs ik8b"), max(len(n) for n in names))
        sep = "=" * w0 + " " + " ".join("=" * x for x in w)
        with open(a.rst, "w") as f:
            f.write(sep + "\n")
            f.write("benchmark".ljust(w0) + " " + " ".join(l.ljust(x) for l, x in zip(labels, w)) + "\n")
            f.write(sep + "\n")
            for n in names:
                f.write(n.ljust(w0) + " " + " ".join(cell(res[n].get(l)).ljust(x) for l, x in zip(labels, w)) + "\n")
            f.write("geomean vs ik8b".ljust(w0) + " " + " ".join(
                (f"{gm[l][0]:.2f}x / {gm[l][1]:.2f}x" if l in gm else "").ljust(x) for l, x in zip(labels, w)) + "\n")
            f.write(sep + "\n")
    if a.json:
        json.dump(res, open(a.json, "w"), indent=1)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
