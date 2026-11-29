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
"""Lock-step differential testing of ik8bvm against simavr.

A random but well-defined machine-code program is generated directly as
instruction words (no compiler involved), run on both simulators one
instruction at a time, and the architectural state after every instruction --
PC, SP, SREG, R0-R31, the cycle counter, RAMPZ/EIND and a hash of SRAM -- is
compared. The first differing instruction is reported with its encoding.

Programs are well defined by construction: every pointer is loaded with an
address inside a scratch area of SRAM just before it is dereferenced, the
stack depth is tracked so pushes and pops never leave the stack area,
branches only go forward, no interrupt source is enabled (so the I flag may
be set freely), and only encodings the
part implements are emitted (the instruction set follows the AVR Instruction
Set Manual's per-family tables: AVR25 for the ATtiny parts, AVR5 for the
ATmega328P and AVR6, with a 22-bit PC, for the ATmega2560).
"""

import os
import random
import subprocess
import tempfile
from dataclasses import dataclass
from typing import List, Optional, Tuple

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(os.path.dirname(HERE))
IK8BVM = os.environ.get('IK8BVM', os.path.join(ROOT, 'tools', 'ik8bvm', 'target', 'release', 'ik8bvm'))
SIMTRACE = os.environ.get('SIMTRACE', os.path.join(HERE, 'build', 'simtrace'))


@dataclass
class Part:
    name: str
    sram_start: int
    ram_end: int
    flash: int
    mul: bool
    jmp: bool        # JMP/CALL (parts with more than 8 KB of flash)
    elpm: bool       # ELPM/EIJMP/EICALL and RAMPZ/EIND (more than 64 KB)
    gpior0: Optional[int]   # I/O address of a side-effect-free register

    @property
    def pc22(self):
        return self.flash > 128 * 1024


PARTS = {
    'atmega328p': Part('atmega328p', 0x100, 0x8FF, 32768, True, True, False, 0x1E),
    'atmega2560': Part('atmega2560', 0x200, 0x21FF, 262144, True, True, True, 0x1E),
    'attiny85': Part('attiny85', 0x60, 0x25F, 8192, False, False, False, 0x11),
    'attiny13a': Part('attiny13a', 0x60, 0x9F, 1024, False, False, False, None),
}


def rr(base, d, r):
    return base | ((r & 0x10) << 5) | ((d & 0x1F) << 4) | (r & 0x0F)


def imm(base, d, k):
    return base | ((k & 0xF0) << 4) | ((d - 16) << 4) | (k & 0x0F)


def io(base, a, d):
    return base | ((a & 0x30) << 5) | ((d & 0x1F) << 4) | (a & 0x0F)


TWO_REG = {'add': 0x0C00, 'adc': 0x1C00, 'sub': 0x1800, 'sbc': 0x0800, 'and': 0x2000,
           'or': 0x2800, 'eor': 0x2400, 'cp': 0x1400, 'cpc': 0x0400, 'mov': 0x2C00}
IMMS = {'cpi': 0x3000, 'sbci': 0x4000, 'subi': 0x5000, 'ori': 0x6000, 'andi': 0x7000, 'ldi': 0xE000}
ONE_REG = {'com': 0, 'neg': 1, 'swap': 2, 'inc': 3, 'asr': 5, 'lsr': 6, 'ror': 7, 'dec': 0xA}


class Program:
    """Instruction words with a description per word index."""

    def __init__(self, part: Part, rng: random.Random):
        self.p = part
        self.r = rng
        self.words: List[int] = []
        self.desc: dict = {}
        self.depth = 0            # bytes pushed by the body
        # Scratch area in the lower half of SRAM; the stack owns the upper half.
        half = (part.ram_end - part.sram_start + 1) // 2
        self.scratch = part.sram_start + min(0x20, half // 4)
        self.scratch_len = min(0x100, half - (self.scratch - part.sram_start))

    def emit(self, w, d):
        self.desc[len(self.words)] = d
        self.words.append(w & 0xFFFF)

    def emit2(self, w, k, d):
        self.emit(w, d)
        self.words.append(k & 0xFFFF)

    # -- building blocks ----------------------------------------------------

    def reg(self, lo=0):
        return self.r.randrange(lo, 32)

    def ldi(self, d, k):
        self.emit(imm(0xE000, d, k), f'ldi r{d},{k & 0xFF}')

    def set_ptr(self, lo_reg, span):
        a = self.scratch + 1 + self.r.randrange(max(1, self.scratch_len - span - 2))
        self.ldi(lo_reg, a & 0xFF)
        self.ldi(lo_reg + 1, a >> 8)

    def simple(self):
        """One single-word instruction with no control-flow or memory effect."""
        r = self.r
        k = r.randrange(9 if self.p.mul else 7)
        if k == 0:
            n, b = r.choice(list(TWO_REG.items()))
            d, s = self.reg(), self.reg()
            self.emit(rr(b, d, s), f'{n} r{d},r{s}')
        elif k == 1:
            n, b = r.choice(list(IMMS.items()))
            d, v = self.reg(16), r.randrange(256)
            self.emit(imm(b, d, v), f'{n} r{d},{v}')
        elif k == 2:
            n, b = r.choice(list(ONE_REG.items()))
            d = self.reg()
            self.emit(0x9400 | (d << 4) | b, f'{n} r{d}')
        elif k == 3:
            d, v = r.choice((24, 26, 28, 30)), r.randrange(64)
            op = r.choice((0x9600, 0x9700))
            self.emit(op | ((v & 0x30) << 2) | (((d - 24) // 2) << 4) | (v & 0xF),
                      f'{"adiw" if op == 0x9600 else "sbiw"} r{d},{v}')
        elif k == 4:
            # The I flag may be set: no interrupt source is enabled, so it only
            # changes SREG (the epilogue clears it before the halt loop).
            s = r.randrange(8)
            if r.random() < 0.5:
                self.emit(0x9408 | (s << 4), f'bset {s}')
            else:
                self.emit(0x9488 | (s << 4), f'bclr {s}')
        elif k == 5:
            d, b = self.reg(), r.randrange(8)
            op = r.choice((0xFA00, 0xF800))
            self.emit(op | (d << 4) | b, f'{"bst" if op == 0xFA00 else "bld"} r{d},{b}')
        elif k == 6 and r.random() < 0.1:
            # WDR with the watchdog off is a NOP. SLEEP with SE clear is one too per
            # the datasheets, but simavr enters its sleep state regardless of SE
            # and charges ~1000 idle cycles, so SLEEP is left out of the stream.
            w, n = r.choice(((0x95A8, 'wdr'), (0x0000, 'nop')))
            self.emit(w, n)
        elif k == 6:
            d, s = r.randrange(16) * 2, r.randrange(16) * 2
            self.emit(0x0100 | ((d // 2) << 4) | (s // 2), f'movw r{d},r{s}')
        elif k == 7:
            d, s = self.reg(), self.reg()
            self.emit(rr(0x9C00, d, s), f'mul r{d},r{s}')
        else:
            n, op, lo, hi = r.choice((('muls', 0x0200, 16, 32), ('mulsu', 0x0300, 16, 24),
                                       ('fmul', 0x0308, 16, 24), ('fmuls', 0x0380, 16, 24),
                                       ('fmulsu', 0x0388, 16, 24)))
            d, s = r.randrange(lo, hi), r.randrange(lo, hi)
            self.emit(op | ((d - 16) << 4) | (s - 16), f'{n} r{d},r{s}')

    def memory(self):
        r = self.r
        k = r.randrange(5)
        store = r.random() < 0.5
        sbit = 0x0200 if store else 0
        nm = 'st' if store else 'ld'
        if k == 0:     # X, X+, -X
            self.set_ptr(26, 2)
            mode, sfx = r.choice(((0xC, 'X'), (0xD, 'X+'), (0xE, '-X')))
            d = self.reg()
            if mode != 0xC and d in (26, 27):
                d = 0
            self.emit(0x9000 | sbit | (d << 4) | mode, f'{nm} r{d},{sfx}')
        elif k in (1, 2):   # Y/Z with displacement, post-increment, pre-decrement
            base = 28 if k == 1 else 30
            P = 'Y' if k == 1 else 'Z'
            d = self.reg()
            form = r.randrange(3)
            q = r.randrange(min(64, self.scratch_len - 4))
            self.set_ptr(base, q + 2)
            if form == 0:
                op = 0x8000 | sbit | ((q & 0x20) << 8) | ((q & 0x18) << 7) | (d << 4) | (q & 7) | (8 if k == 1 else 0)
                self.emit(op, f'{"std" if store else "ldd"} r{d},{P}+{q}')
            else:
                if d in (base, base + 1):
                    d = 0
                mode = (0x9 if form == 1 else 0xA) if k == 1 else (0x1 if form == 1 else 0x2)
                self.emit(0x9000 | sbit | (d << 4) | mode, f'{nm} r{d},{P + "+" if form == 1 else "-" + P}')
        elif k == 3:   # LDS/STS
            a = self.scratch + r.randrange(self.scratch_len)
            d = self.reg()
            self.emit2((0x9200 if store else 0x9000) | (d << 4), a, f'{"sts" if store else "lds"} r{d},0x{a:X}')
        else:          # LPM / ELPM, also from unprogrammed flash
            z = r.randrange(min(self.p.flash, 0x10000))
            self.ldi(30, z & 0xFF)
            self.ldi(31, z >> 8)
            if self.p.elpm and r.random() < 0.5:
                self.ldi(16, r.randrange(self.p.flash >> 16))
                self.emit(io(0xB800, 0x3B, 16), 'out RAMPZ,r16')
                f = r.randrange(3)
                d = self.reg()
                if f == 0:
                    self.emit(0x95D8, 'elpm')
                elif f == 1:
                    self.emit(0x9006 | (d << 4), f'elpm r{d},Z')
                else:
                    d = d if d not in (30, 31) else 0
                    self.emit(0x9007 | (d << 4), f'elpm r{d},Z+')
            else:
                f = r.randrange(3)
                d = self.reg()
                if f == 0:
                    self.emit(0x95C8, 'lpm')
                elif f == 1:
                    self.emit(0x9004 | (d << 4), f'lpm r{d},Z')
                else:
                    d = d if d not in (30, 31) else 0
                    self.emit(0x9005 | (d << 4), f'lpm r{d},Z+')

    def stack(self):
        r = self.r
        if self.depth < 24 and (self.depth == 0 or r.random() < 0.55):
            d = self.reg()
            self.emit(0x920F | (d << 4), f'push r{d}')
            self.depth += 1
        else:
            d = self.reg()
            self.emit(0x900F | (d << 4), f'pop r{d}')
            self.depth -= 1

    def io_ops(self):
        r = self.r
        k = r.randrange(5)
        if k == 0:
            d = self.reg()
            a = r.choice((0x3F, 0x3D, 0x3E))
            self.emit(io(0xB000, a, d), f'in r{d},0x{a:X}')
        elif k == 1:     # write SREG
            d = self.reg()
            self.emit(io(0xB800, 0x3F, d), f'out SREG,r{d}')
        elif self.p.gpior0 is not None:
            g = self.p.gpior0
            if k == 2:
                d = self.reg()
                self.emit(io(0xB800, g, d), f'out GPIOR0,r{d}')
                d = self.reg()
                self.emit(io(0xB000, g, d), f'in r{d},GPIOR0')
            else:
                b = r.randrange(8)
                op = r.choice((0x9A00, 0x9800))
                self.emit(op | (g << 3) | b, f'{"sbi" if op == 0x9A00 else "cbi"} GPIOR0,{b}')

    def skip(self):
        """A skip instruction followed by a one- or two-word instruction."""
        r = self.r
        k = r.randrange(4 if self.p.gpior0 is not None else 3)
        if k == 0:
            d, s = self.reg(), self.reg()
            self.emit(rr(0x1000, d, s), f'cpse r{d},r{s}')
        elif k in (1, 2):
            d, b = self.reg(), r.randrange(8)
            op = 0xFC00 if k == 1 else 0xFE00
            self.emit(op | (d << 4) | b, f'{"sbrc" if k == 1 else "sbrs"} r{d},{b}')
        else:
            b = r.randrange(8)
            op = r.choice((0x9900, 0x9B00))
            self.emit(op | (self.p.gpior0 << 3) | b, f'{"sbic" if op == 0x9900 else "sbis"} GPIOR0,{b}')
        if r.random() < 0.4:
            a = self.scratch + r.randrange(self.scratch_len)
            d = self.reg()
            self.emit2(0x9000 | (d << 4), a, f'lds r{d},0x{a:X} (2 words, maybe skipped)')
        elif self.p.jmp and r.random() < 0.3:
            t = len(self.words) + 2
            self.emit2(0x940C | (((t >> 17) & 0x1F) << 4) | ((t >> 16) & 1), t, f'jmp 0x{t * 2:X} (maybe skipped)')
        else:
            # simavr bug: its two-word test masks the opcode with 0xFC0F, so an
            # ADIW/SBIW whose low nibble is 0xC-0xF looks like JMP/CALL and is
            # skipped as two words. Keep those out of skip shadows.
            while True:
                at = len(self.words)
                self.simple()
                w = self.words[at]
                if not ((w & 0xFE00) == 0x9600 and (w & 0xF) >= 0xC):
                    break
                del self.words[at:]
                self.desc.pop(at, None)

    def branch(self):
        r = self.r
        n = r.randrange(1, 4)
        s = r.randrange(8)
        op = r.choice((0xF000, 0xF400))
        at = len(self.words)
        self.emit(0, '')
        for _ in range(n):
            self.simple()
        k = len(self.words) - at - 1
        self.words[at] = op | ((k & 0x7F) << 3) | s
        self.desc[at] = f'{"brbs" if op == 0xF000 else "brbc"} {s},.+{k * 2}'

    def calls(self):
        r = self.r
        p = self.p
        kinds = ['rcall', 'rcall0', 'ijmp', 'icall']
        if p.jmp:
            kinds += ['call', 'jmp']
        if p.elpm:
            kinds += ['eicall', 'eijmp']
        kind = r.choice(kinds)
        ret_bytes = 3 if p.pc22 else 2
        if kind == 'rcall0':
            # RCALL .+0 just pushes the return address, which later POPs pick up.
            if self.depth + ret_bytes <= 26:
                self.emit(0xD000, 'rcall .+0')
                self.depth += ret_bytes
            return
        if kind in ('ijmp', 'jmp', 'eijmp'):
            # Jump over one junk word.
            at = len(self.words)
            t = at + 3   # JMP: two words, then the junk word
            if kind == 'jmp':
                self.emit2(0x940C | (((t >> 17) & 0x1F) << 4) | ((t >> 16) & 1), t, f'jmp 0x{t * 2:X}')
            else:
                t += 0
                self.ldi(30, (t) & 0xFF)
                self.ldi(31, (t >> 8) & 0xFF)
                if kind == 'eijmp':
                    self.emit(0x9419, 'eijmp')
                else:
                    self.emit(0x9409, 'ijmp')
                t = len(self.words) + 1
                self.words[at] = imm(0xE000, 30, t & 0xFF)
                self.words[at + 1] = imm(0xE000, 31, t >> 8)
                self.desc[at] = f'ldi r30,{t & 0xFF}'
                self.desc[at + 1] = f'ldi r31,{t >> 8}'
            self.emit(0x0000 if r.random() < 0.5 else 0xFFFF, 'junk (jumped over)')
            return
        # Calls to a small subroutine placed right after a jump around it.
        at = len(self.words)
        if kind == 'rcall':
            self.emit(0xD001, 'rcall .+2')
            sub = at + 2
        elif kind == 'call':
            sub = at + 3
            self.emit2(0x940E | (((sub >> 17) & 0x1F) << 4) | ((sub >> 16) & 1), sub, f'call 0x{sub * 2:X}')
        else:
            sub = at + 4
            self.ldi(30, sub & 0xFF)
            self.ldi(31, sub >> 8)
            self.emit(0x9519 if kind == 'eicall' else 0x9509, kind)
        j = len(self.words)
        self.emit(0, '')   # rjmp over the subroutine, patched below
        assert len(self.words) == sub, (kind, sub, len(self.words))
        for _ in range(r.randrange(1, 4)):
            if r.random() < 0.3:
                self.memory()
            else:
                self.simple()
        if r.random() < 0.25:
            self.emit(0x9518, 'reti')
        else:
            self.emit(0x9508, 'ret')
        k = len(self.words) - j - 1
        self.words[j] = 0xC000 | (k & 0xFFF)
        self.desc[j] = f'rjmp .+{k * 2}'

    # -- whole program ------------------------------------------------------

    def build(self, n_units: int):
        r = self.r
        p = self.p
        # Random register file and flags (I clear); EIND = 0 for EIJMP/EICALL.
        for d in range(32):
            if d < 16:
                self.ldi(16, r.randrange(256))
                self.emit(rr(0x2C00, d, 16), f'mov r{d},r16')
        for d in range(16, 32):
            self.ldi(d, r.randrange(256))
        if p.elpm:
            self.ldi(16, 0)
            self.emit(io(0xB800, 0x3C, 16), 'out EIND,r16')
            self.ldi(16, r.randrange(256))
        d = 17
        self.emit(imm(0x7000, d, 0x7F), 'andi r17,0x7F')
        self.emit(io(0xB800, 0x3F, d), 'out SREG,r17')
        weights = [('simple', 40), ('memory', 20), ('stack', 8), ('io', 5), ('skip', 10),
                   ('branch', 10), ('calls', 7)]
        names = [w for w, _ in weights]
        ws = [x for _, x in weights]
        cap = self.p.flash // 2 - 64 - self.depth    # room for the epilogue
        for _ in range(n_units):
            if len(self.words) + 32 + self.depth > cap:
                break
            k = r.choices(names, ws)[0]
            if k == 'io':
                self.io_ops()
            else:
                getattr(self, k)()
        while self.depth > 0:
            d = self.reg()
            self.emit(0x900F | (d << 4), f'pop r{d}')
            self.depth -= 1
        self.emit(0x94F8, 'cli')
        self.emit(0xCFFF, 'rjmp .-2 (halt)')
        return self


def write_hex(words: List[int], path: str):
    data = bytearray()
    for w in words:
        data += bytes((w & 0xFF, w >> 8))
    lines = []
    for off in range(0, len(data), 16):
        chunk = data[off:off + 16]
        rec = bytes((len(chunk), off >> 8, off & 0xFF, 0)) + chunk
        cs = (-sum(rec)) & 0xFF
        lines.append(':' + rec.hex().upper() + f'{cs:02X}')
    lines.append(':00000001FF')
    with open(path, 'w') as f:
        f.write('\n'.join(lines) + '\n')


def ensure_simtrace() -> Optional[str]:
    if os.path.exists(SIMTRACE):
        return SIMTRACE
    os.makedirs(os.path.dirname(SIMTRACE), exist_ok=True)
    r = subprocess.run(['gcc', '-O2', os.path.join(HERE, 'simtrace.c'), '-o', SIMTRACE,
                        '-lsimavr', '-lelf'], capture_output=True, text=True)
    return SIMTRACE if r.returncode == 0 else None


FIELDS = ('pc', 'sp', 'sreg', 'rampz', 'eind', 'cyc', 'r', 'ram')


def parse(line):
    return dict(kv.split('=', 1) for kv in line.split())


def explain(a, b):
    """Human-readable differences between two state lines."""
    da, db = parse(a), parse(b)
    out = []
    for f in FIELDS:
        if da.get(f) != db.get(f):
            if f == 'r':
                ra, rb = da[f], db[f]
                for i in range(32):
                    if ra[2 * i:2 * i + 2] != rb[2 * i:2 * i + 2]:
                        out.append(f'r{i}: ik8bvm={ra[2 * i:2 * i + 2]} simavr={rb[2 * i:2 * i + 2]}')
            else:
                out.append(f'{f}: ik8bvm={da.get(f)} simavr={db.get(f)}')
    return '; '.join(out)


def run_one(seed: int, mcu: str, units: int = 300, keep: Optional[str] = None):
    """Returns None when both traces agree, else a description of the first
    difference."""
    part = PARTS[mcu]
    rng = random.Random(f'{mcu}:{seed}')
    prog = Program(part, rng).build(units)
    d = keep or tempfile.mkdtemp(prefix='lockstep_')
    hexf = os.path.join(d, f'ls_{mcu}_{seed}.hex')
    write_hex(prog.words, hexf)
    limit = str(len(prog.words) * 4 + 1000)
    a = subprocess.run([IK8BVM, 'run', hexf, '--mcu', mcu, '--state-trace', '--limit', limit],
                       capture_output=True, text=True, timeout=120)
    b = subprocess.run([ensure_simtrace(), hexf, mcu, limit, str(part.sram_start)], capture_output=True, text=True, timeout=120)
    la, lb = a.stdout.splitlines(), b.stdout.splitlines()
    if not keep:
        import shutil
        shutil.rmtree(d, ignore_errors=True)
    if a.returncode != 0:
        return f'ik8bvm failed: {a.stderr.strip()[:300]}'
    prev_pc = 0
    for i, (x, y) in enumerate(zip(la, lb)):
        if x != y:
            pc = prev_pc // 2
            if y.startswith('status=') or x.startswith('status='):
                return f'step {i + 1}: ik8bvm: {x[:60]} simavr: {y[:60]}'
            ins = prog.desc.get(pc, f'word 0x{prog.words[pc]:04X}' if pc < len(prog.words) else '?')
            ctx = [prog.desc.get(j, '') for j in range(max(0, pc - 3), pc)]
            return (f'step {i + 1}, instruction at 0x{prev_pc:X} [{prog.words[pc]:04X}] {ins} '
                    f'(after: {" | ".join(c for c in ctx if c)}): {explain(x, y)}')
        prev_pc = int(parse(x)['pc'], 16)
    if len(la) != len(lb):
        return f'trace lengths differ: ik8bvm={len(la)} simavr={len(lb)} (last simavr: {lb[-1] if lb else ""})'
    if len(la) < len(prog.words) // 2:
        return f'short run: {len(la)} steps for {len(prog.words)} words'
    return None
