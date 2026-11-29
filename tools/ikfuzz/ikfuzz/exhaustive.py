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
"""Bounded-exhaustive operator testing.

Because ik is an 8/16-bit language, every operator can be checked on *every*
pair of 8-bit operands (65,536 combinations), and 16-bit operands on the
cross product of a boundary set (all values around 0, the sign boundaries
and the width boundaries) plus pseudo-random values. One program is produced
per (operator, left type, right type); its loop body stores the result into a
location of each destination type (u8, i8, u16, i16, bool), because the
context type changes how the operation is typed. Results are folded into the
same checksum the random programs use and compared with the C oracle.

Operands are loaded from memory (a RAM array written element by element), so
the optimiser cannot see their values, and also used directly as loop-derived
values in a second variant, where value-range analysis is exercised.
"""

import itertools
import random

from .model import (Assign, Bin, Decl, Forever, Func, HwOut, If, Index, Lit, Program,
                    Range, Un, Var, VarRef)
from .gen import IO_MAP

TYPES8 = ['u8', 'i8', 'bool']
TYPES16 = ['u16', 'i16']
DESTS = ['u8', 'i8', 'u16', 'i16', 'bool']
ARITH = ['+', '-', '*', '/', '%', '&', '|', '^']
CMPS = ['==', '!=', '<', '>', '<=', '>=']
LOGIC = ['&&', '||']

B16 = [0, 1, 2, 3, 5, 7, 0x7E, 0x7F, 0x80, 0x81, 0xFE, 0xFF, 0x100, 0x101, 0x1FF, 0x3FF,
       0x7FFE, 0x7FFF, 0x8000, 0x8001, 0x8002, 0xBFFF, 0xC000, 0xFEFF, 0xFF00, 0xFF7F, 0xFF80,
       0xFFFD, 0xFFFE, 0xFFFF]


def _hash(acc: Var, v: Var):
    return Assign(VarRef(acc), '->', Bin('+', Bin('*', VarRef(acc), Lit(31)), VarRef(v)))


def binary_program(mcu: str, op: str, lt: str, rt: str, variant: str, seed: int = 0) -> Program:
    """All operand pairs for `lt op rt` stored into every destination type.

    variant 'mem': operands come from RAM arrays (opaque to the optimiser);
    variant 'iv':  operands are the loop induction variables themselves."""
    r = random.Random(seed)
    h1 = Var('h1', 'scalar', 'u16')
    h2 = Var('h2', 'scalar', 'u16')
    body = [Decl(h1, Lit(0x1D0F)), Decl(h2, Lit(0xACE1))]
    wide = lt in TYPES16 or rt in TYPES16
    if wide:
        vals = list(B16) + [r.randrange(65536) for _ in range(34)]
    else:
        vals = None
    n = len(vals) if wide else 256
    ia = Var('ia', 'scalar', 'u16')
    ib = Var('ib', 'scalar', 'u16')
    inner = []
    if wide:
        ta = Var('ta', 'array', 'u16', n, 'ram')
        body.append(Decl(ta, Lit(0)))
        for k, v in enumerate(vals):
            body.append(Assign(Index(ta, Lit(k)), '->', Lit(v)))
        src_a = Index(ta, VarRef(ia))
        src_b = Index(ta, VarRef(ib))
    else:
        tb = Var('tb', 'array', 'u8', 256, 'ram')
        body.append(Decl(tb, Lit(0)))
        fill = Var('fi', 'scalar', 'u16')
        body.append(Range(Lit(0), Lit(256), fill, [Assign(Index(tb, VarRef(fill)), '->', VarRef(fill))]))
        src_a = Index(tb, VarRef(ia)) if variant == 'mem' else VarRef(ia)
        src_b = Index(tb, VarRef(ib)) if variant == 'mem' else VarRef(ib)
        if wide is False and variant == 'iv':
            pass
    a = Var('a', 'scalar', lt)
    b = Var('b', 'scalar', rt)
    inner.append(Decl(a, src_a))
    inner.append(Decl(b, src_b))
    rhs = lambda: VarRef(b)
    if op in ('/', '%'):
        # A zero divisor is undefined; it is replaced by 1 (still all
        # nonzero divisors are covered).
        rhs = lambda: Bin('|', VarRef(b), Lit(0)) if False else VarRef(b)
    for k, dt in enumerate(DESTS):
        d = Var(f'd{k}', 'scalar', dt)
        e = Bin(op, VarRef(a), rhs())
        if op in ('/', '%'):
            inner.append(Decl(d, Lit(0)))
            inner.append(If(Bin('!=', VarRef(b), Lit(0)), [Assign(VarRef(d), '->', e)]))
        else:
            inner.append(Decl(d, e))
        inner.append(_hash(h1 if k % 2 == 0 else h2, d))
    body.append(Range(Lit(0), Lit(n), ia, [Range(Lit(0), Lit(n), ib, inner)]))
    body += [
        Assign(HwOut(0), '->', Bin('&', VarRef(h1), Lit(255))),
        Assign(HwOut(1), '->', Bin('/', VarRef(h1), Lit(256))),
        Assign(HwOut(2), '->', Bin('&', VarRef(h2), Lit(255))),
        Assign(HwOut(3), '->', Bin('/', VarRef(h2), Lit(256))),
        Forever([], final=True),
    ]
    io_in, io_out = IO_MAP[mcu]
    p = Program(mcu, [Func('main', [], None, body)], [], io_in, io_out, (0, 0))
    p.notes = [f'exhaustive {variant}: {lt} {op} {rt} into {",".join(DESTS)}']
    return p


def unary_program(mcu: str, op: str, t: str, variant: str) -> Program:
    h1 = Var('h1', 'scalar', 'u16')
    h2 = Var('h2', 'scalar', 'u16')
    body = [Decl(h1, Lit(0x1D0F)), Decl(h2, Lit(0xACE1))]
    ia = Var('ia', 'scalar', 'u16')
    n = 65536 if t in TYPES16 else 256
    a = Var('a', 'scalar', t)
    inner = [Decl(a, VarRef(ia))]
    for k, dt in enumerate(DESTS):
        d = Var(f'd{k}', 'scalar', dt)
        inner.append(Decl(d, Un(op, VarRef(a))))
        inner.append(_hash(h1 if k % 2 == 0 else h2, d))
    if n == 65536:
        # 0..65535 as two nested byte loops (a u16 range cannot reach 65536)
        hi = Var('hi', 'scalar', 'u16')
        lo = Var('lo', 'scalar', 'u16')
        inner[0] = Decl(a, Bin('+', Bin('*', VarRef(hi), Lit(256)), VarRef(lo)))
        body.append(Range(Lit(0), Lit(256), hi, [Range(Lit(0), Lit(256), lo, inner)]))
    else:
        body.append(Range(Lit(0), Lit(n), ia, inner))
    body += [
        Assign(HwOut(0), '->', Bin('&', VarRef(h1), Lit(255))),
        Assign(HwOut(1), '->', Bin('/', VarRef(h1), Lit(256))),
        Assign(HwOut(2), '->', Bin('&', VarRef(h2), Lit(255))),
        Assign(HwOut(3), '->', Bin('/', VarRef(h2), Lit(256))),
        Forever([], final=True),
    ]
    io_in, io_out = IO_MAP[mcu]
    p = Program(mcu, [Func('main', [], None, body)], [], io_in, io_out, (0, 0))
    p.notes = [f'exhaustive unary: {op}{t}']
    return p


def all_cases(mcu: str):
    types = TYPES8 + TYPES16
    for op in ARITH + CMPS + LOGIC:
        for lt, rt in itertools.product(types, types):
            variants = ['mem', 'iv'] if (lt not in TYPES16 and rt not in TYPES16) else ['mem']
            for v in variants:
                yield f'{lt}{op}{rt}/{v}', binary_program(mcu, op, lt, rt, v)
    for op in ['-', '~', '!']:
        for t in types:
            yield f'{op}{t}', unary_program(mcu, op, t, 'iv')
