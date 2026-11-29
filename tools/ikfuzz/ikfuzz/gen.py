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
"""Random ik program generator (Csmith / YARPGen architecture).

Design points carried over from Csmith and YARPGen:

* **Undefined-behaviour freedom by construction.** Every divisor is either a
  non-zero literal or `(e | 1)`; every array index is masked or bounded by a
  loop whose trip count is known; every pointer stays inside the object it was
  derived from; every loop has a statically bounded trip count and every
  recursion a decreasing depth argument. The program therefore has one
  defined result, which the C oracle (model.c_program) computes.
* **Checksum of all live state.** Each block folds the locals it declared into
  an accumulator before it closes, each function folds its accumulator into
  its result, and @main publishes two 16-bit hashes through I/O registers.
* **Opaque inputs.** Values read from input registers (preset by the runner)
  keep the optimiser from folding the whole program to a constant.
* **Swarm testing.** Each program enables a random subset of language
  features, which finds bugs that need a feature to be *absent* (for example a
  pass that only misfires when no call clobbers a register).
* **Static cost model.** The generator estimates the dynamic instruction count
  of everything it emits and stops adding loops and calls once a budget is
  reached, so test cases terminate quickly in a simulator.
"""

import random
from typing import Dict, List, Optional

from .model import (const_of, Assign, Bin, Call, Const, Decl, Deref, ExprStmt, FnAddr, FnSig,
                    Forever, Func, HwIn, HwOut, ICall, If, Index, Intrinsic, Lit, Program,
                    Range, Return, SCALAR_DECLS, Switch, Un, Var, VarRef, AddrOf)

ALL_TYPES = ['u8', 'u16', 'i8', 'i16', 'bool', 'char']
ALL_OPS = ['+', '-', '*', '/', '%', '&', '|', '^']
EDGE8 = [0, 1, 2, 3, 7, 8, 0x0F, 0x10, 0x3F, 0x40, 0x7E, 0x7F, 0x80, 0x81, 0xC0, 0xFE, 0xFF]
EDGE16 = [0x100, 0x101, 0x1FF, 0x3E8, 0x7FFE, 0x7FFF, 0x8000, 0x8001, 0xFF00, 0xFFFE, 0xFFFF]
NEG = [-1, -2, -3, -7, -8, -100, -127, -128, -129, -255, -256, -1000, -32767, -32768]

# Data-space addresses of the opaque inputs and of the result bytes, per
# device (validated by `ikfuzz probe`).
IO_MAP = {
    'atmega328p': ((0x4A, 0x4B), (0x3E, 0xF0, 0xF1, 0xF2)),
    'atmega2560': ((0x4A, 0x4B), (0x3E, 0x1F0, 0x1F1, 0x1F2)),
    'attiny85': ((0x31, 0x32), (0x33, 0x20, 0x21, 0x22)),
    'attiny13a': ((0x20, 0x21), (0x22, 0x2A, 0x2B, 0x2C)),
    'atxmega128a1': ((0x00, 0x01), (0x02, 0x03, 0x04, 0x05)),
    'avr128da48': ((0x1A, 0x1B), (0x1C, 0x1D, 0x1E, 0x1F)),
    'attiny1614': ((0x1A, 0x1B), (0x1C, 0x1D, 0x1E, 0x1F)),
    'attiny10': ((0x0A, 0x0B), (0x0C, 0x0D, 0x0E, 0x0F)),
}

# Core properties the generator must respect.
CORE = {
    'atmega328p': dict(sram=2048, eeprom=1024, flash=True, mul=True, rc=False),
    'atmega2560': dict(sram=8192, eeprom=4096, flash=True, mul=True, rc=False),
    'attiny85': dict(sram=512, eeprom=512, flash=True, mul=False, rc=False),
    'attiny13a': dict(sram=64, eeprom=64, flash=True, mul=False, rc=False),
    'atxmega128a1': dict(sram=8192, eeprom=0, flash=True, mul=True, rc=False),
    'avr128da48': dict(sram=16384, eeprom=0, flash=True, mul=True, rc=False),
    'attiny1614': dict(sram=2048, eeprom=0, flash=True, mul=True, rc=False),
    'attiny10': dict(sram=32, eeprom=0, flash=False, mul=False, rc=True),
}


class Swarm:
    """The feature subset one program is generated with."""

    def __init__(self, r: random.Random, mcu: str, force: Optional[Dict[str, bool]] = None,
                 seed: int = 0):
        core = CORE[mcu]
        p = lambda q=0.5: r.random() < q
        types = [t for t in ALL_TYPES if p(0.6)]
        if not types:
            types = [r.choice(['u8', 'u16', 'i8', 'i16'])]
        if not any(t in types for t in ('u8', 'u16', 'i8', 'i16')):
            types.append(r.choice(['u8', 'u16', 'i8', 'i16']))
        self.types = types
        ops = [o for o in ALL_OPS if p(0.65)]
        self.ops = ops or ['+']
        self.unops = [o for o in ['-', '~', '!'] if p(0.5)]
        small = core['sram'] <= 64
        self.f = dict(
            cmp=p(0.8), logic=p(0.5), ifs=p(0.85), els=p(0.6), switch=p(0.4),
            loops=p(0.75), dynloops=p(0.5), wideloops=p(0.25), forever=p(0.3), early_ret=p(0.4),
            calls=p(0.75), fnptr=p(0.35), fnarr=p(0.25), recursion=p(0.3) and not small,
            arrays=p(0.6), pointers=p(0.45), ptrwalk=p(0.3), flash=p(0.3) and core['flash'],
            eeprom=p(0.2) and core['eeprom'] > 0, consts=p(0.4), hwin=p(0.85), compound=p(0.6),
            dead=p(0.15), manyparams=p(0.3), hex=p(0.4), char=p(0.3), neg=p(0.4),
            gstate=p(0.5), bigarr=p(0.2) and not small, nested_calls=p(0.4),
            intrinsics=p(0.2), imut=p(0.4), voidfn=p(0.4), dupcase=p(0.2),
            exprcase=p(0.2), exprstmt=p(0.15),
        )
        # Features added later draw from their own stream, so a seed generates
        # the same program as before whenever they are off.
        self.f['globals'] = random.Random(f'globals:{seed}').random() < 0.4
        if force:
            self.f.update(force)
        self.small = small
        self.max_funcs = 0 if core['sram'] <= 32 else (3 if small else 8)

    def __getitem__(self, k):
        return self.f[k]

    def describe(self):
        on = sorted(k for k, v in self.f.items() if v)
        return f"types={','.join(self.types)} ops={''.join(self.ops)} un={''.join(self.unops)} on={','.join(on)}"


class FnInfo:
    def __init__(self, func: Func, cost: int, sig: FnSig, recursive: bool):
        self.func = func
        self.cost = cost
        self.sig = sig
        self.recursive = recursive


class Scope:
    def __init__(self, parent: Optional['Scope'] = None):
        self.parent = parent
        self.vars: List[Var] = []
        self.readonly: set = set() if parent is None else set(parent.readonly)
        self.loopmax: Dict[Var, int] = {} if parent is None else dict(parent.loopmax)
        self.ptrlen: Dict[Var, int] = {} if parent is None else dict(parent.ptrlen)
        self.local: List[Var] = []

    def all(self) -> List[Var]:
        out = []
        s = self
        while s:
            out = s.vars + out
            s = s.parent
        return out

    def depth_of(self) -> Dict[Var, int]:
        """Nesting depth of the scope that declares each visible variable
        (0 for the outermost)."""
        chain = []
        s = self
        while s:
            chain.append(s)
            s = s.parent
        return {v: d for d, sc in enumerate(reversed(chain)) for v in sc.vars}

    def add(self, v: Var, local=True):
        self.vars.append(v)
        if local:
            self.local.append(v)


class Gen:
    def __init__(self, seed: int, mcu: str = 'atmega328p', size: int = 2,
                 force: Optional[Dict[str, bool]] = None):
        self.r = random.Random(seed)
        self.seed = seed
        self.mcu = mcu
        self.sw = Swarm(self.r, mcu, force, seed)
        self.size = size
        self.uid = 0
        self.fns: List[FnInfo] = []
        self.consts: List[Const] = []
        self.budget = 60000 * size if not self.sw.small else 6000
        self.cur_fn: Optional[Func] = None
        self.cur_info_sig: Optional[FnSig] = None
        self.mult = 1
        self.cost = 0
        self.ck: Optional[Var] = None
        self.ck2: Optional[Var] = None
        self.gvar: Optional[Var] = None
        self.in_main = False
        self.sigs: List[FnSig] = []
        self.sram_used = 0
        self.sram_cap = CORE[mcu]['sram'] // 3
        # EEPROM variables are static: each declaration takes its bytes once.
        self.eeprom_used = 0
        self.eeprom_cap = CORE[mcu]['eeprom']
        # File-scope variables: the parent scope of every function.
        self.gscope: Optional[Scope] = None
        self.globals: list = []

    # -- small helpers ------------------------------------------------------
    def fresh(self, p='v') -> str:
        self.uid += 1
        return f'{p}{self.uid}'

    def chance(self, q) -> bool:
        return self.r.random() < q

    def pick_type(self) -> str:
        return self.r.choice(self.sw.types)

    def lit_value(self, ty: Optional[str] = None) -> Lit:
        r = self.r
        x = r.random()
        if x < 0.45:
            v = r.choice(EDGE8)
        elif x < 0.6:
            v = r.randrange(256)
        elif x < 0.75 and ty in (None, 'u16', 'i16'):
            v = r.choice(EDGE16)
        elif x < 0.82 and ty in (None, 'u16', 'i16'):
            v = r.randrange(65536)
        elif x < 0.92 and self.sw['neg']:
            # The language has no negative literal token: `-5` is unary minus
            # applied to the literal 5 (see reference/lexical).
            return Un('-', Lit(-r.choice(NEG)))
        else:
            v = r.randrange(16)
        style = 'dec'
        if self.sw['hex'] and v >= 0 and self.chance(0.3):
            style = 'hex'
        elif self.sw['char'] and 32 <= v < 127 and self.chance(0.2):
            style = 'char'
        elif ty == 'bool' and v in (0, 1) and self.chance(0.5):
            style = 'bool'
        return Lit(v, style)

    def scalars(self, scope: Scope, writable=False) -> List[Var]:
        out = []
        for v in scope.all():
            if v.kind != 'scalar':
                continue
            if writable and (v in scope.readonly or not v.mutable or v.space == 'flash'):
                continue
            out.append(v)
        return out

    def arrays(self, scope: Scope, writable=False) -> List[Var]:
        out = []
        for v in scope.all():
            if v.kind == 'array' or (v.kind == 'ptr' and scope.ptrlen.get(v, 1) > 1):
                if writable and (not v.mutable or v.space == 'flash'):
                    continue
                out.append(v)
        return out

    def arr_len(self, scope: Scope, v: Var) -> int:
        return v.length if v.kind == 'array' else scope.ptrlen.get(v, 1)

    # -- expressions --------------------------------------------------------
    def safe_index(self, scope: Scope, n: int, depth: int) -> 'Expr':
        r = self.r
        loops = [lv for lv, mx in scope.loopmax.items() if mx < n and lv in scope.all()]
        x = r.random()
        if x < 0.25:
            return Lit(r.randrange(n))
        if x < 0.55 and loops:
            return VarRef(r.choice(loops))
        e = self.expr(scope, depth + 2, allow_calls=False)
        p2 = 1
        while p2 < n:
            p2 *= 2
        if p2 == n:
            return Bin('&', e, Lit(n - 1))
        return Bin('%', Bin('&', e, Lit(p2 - 1)), Lit(n))

    def leaf(self, scope: Scope, ty: Optional[str]) -> 'Expr':
        r = self.r
        sc = self.scalars(scope)
        arrs = [a for a in self.arrays(scope)]
        ptrs = [v for v in scope.all() if v.kind == 'ptr']
        x = r.random()
        if x < 0.45 and sc:
            return VarRef(r.choice(sc))
        if x < 0.58 and arrs:
            a = r.choice(arrs)
            n = self.arr_len(scope, a)
            if a.kind == 'ptr' and self.chance(0.5):
                return Deref(a, self.safe_index(scope, n, 3))
            return Index(a, self.safe_index(scope, n, 3))
        if x < 0.64 and ptrs:
            return Deref(r.choice(ptrs))
        if x < 0.7 and self.sw['hwin']:
            return HwIn(r.randrange(2))
        if x < 0.75 and self.consts:
            return r.choice(self.consts)
        return self.lit_value(ty)

    def expr(self, scope: Scope, depth: int = 0, ty: Optional[str] = None, allow_calls=True) -> 'Expr':
        r = self.r
        if depth >= 4 or self.chance(0.22 + 0.12 * depth):
            return self.leaf(scope, ty)
        x = r.random()
        if x < 0.5:
            op = r.choice(self.sw.ops)
            left = self.expr(scope, depth + 1, ty, allow_calls)
            if op in ('/', '%'):
                if self.chance(0.5):
                    d = Lit(r.choice([1, 2, 3, 4, 5, 7, 8, 10, 16, 100, 127, 128, 255]))
                    d.nz = True
                    if self.sw['neg'] and self.chance(0.2):
                        d = Un('-', d)
                    return Bin(op, left, d)
                return Bin(op, left, Bin('|', self.expr(scope, depth + 1, ty, allow_calls), Lit(1)))
            return Bin(op, left, self.expr(scope, depth + 1, ty, allow_calls))
        if x < 0.6 and self.sw.unops:
            return Un(r.choice(self.sw.unops), self.expr(scope, depth + 1, ty, allow_calls))
        if x < 0.7 and self.sw['cmp']:
            return self.cond(scope, depth + 1, allow_calls)
        if x < 0.82 and allow_calls and self.sw['calls']:
            c = self.call_expr(scope, depth, want_value=True)
            if c is not None:
                return c
        return self.leaf(scope, ty)

    def cond(self, scope: Scope, depth: int = 0, allow_calls=True) -> 'Expr':
        r = self.r
        x = r.random()
        if x < 0.15 and self.sw['logic'] and depth < 3:
            return Bin(r.choice(['&&', '||']), self.cond(scope, depth + 1, allow_calls),
                       self.cond(scope, depth + 1, allow_calls))
        if x < 0.22 and '!' in self.sw.unops:
            return Un('!', self.cond(scope, depth + 1, allow_calls))
        if x < 0.32:
            return self.expr(scope, depth + 1, None, allow_calls)
        op = r.choice(['==', '!=', '<', '>', '<=', '>='])
        return Bin(op, self.expr(scope, depth + 1, None, allow_calls),
                   self.expr(scope, depth + 1, None, allow_calls))

    def call_expr(self, scope: Scope, depth: int, want_value: bool):
        r = self.r
        if self.mult * 1 > self.budget:
            return None
        cands = []
        for fi in self.fns:
            if fi.func.isr:
                continue
            if want_value and not fi.func.ret:
                continue
            if self.cost + self.mult * fi.cost > self.budget:
                continue
            cands.append(fi)
        fptrs = [v for v in scope.all() if v.kind in ('fnptr', 'fnarr')
                 and (v.sig.ret or not want_value)]
        if not cands and not fptrs:
            return None
        if fptrs and self.chance(0.35):
            v = r.choice(fptrs)
            cost = max([fi.cost for fi in self.fns if fi.sig.canon() == v.sig.canon() and fam_ok(fi)] or [10])
            if self.cost + self.mult * cost > self.budget:
                return None
            self.cost += self.mult * cost
            args = [self.arg_for(scope, t, depth) for t in v.sig.params]
            if v.kind == 'fnarr':
                return ICall(v, args, self.safe_index(scope, v.length, 3))
            return ICall(v, args)
        if not cands:
            return None
        fi = r.choice(cands)
        self.cost += self.mult * fi.cost
        args = []
        for p in fi.func.params:
            if p.kind == 'scalar':
                if getattr(p, 'depth_param', False):
                    args.append(Lit(r.randint(0, getattr(p, 'max_depth', 3))))
                else:
                    args.append(self.arg_for(scope, p.elem, depth))
            elif p.kind == 'ptr':
                a = self.ptr_arg(scope, p)
                if a is None:
                    return None
                args.append(a)
            elif p.kind == 'fnptr':
                fs = [f for f in self.fns if f.sig.canon() == p.sig.canon() and f is not fi and fam_ok(f)]
                if not fs:
                    return None
                args.append(FnAddr(r.choice(fs).func.name))
        return Call(fi.func.name, args)

    def arg_for(self, scope: Scope, ty: str, depth: int):
        allow = self.sw['nested_calls'] and depth < 2
        return self.expr(scope, depth + 2, ty, allow_calls=allow)

    def ptr_arg(self, scope: Scope, p: Var):
        """An argument for a `ptr ram T` parameter that needs `p.length` elements."""
        need = p.length
        cands = []
        for v in scope.all():
            if v.kind == 'array' and v.elem == p.elem and v.length >= need and v.space == 'ram' and v.mutable:
                cands.append(AddrOf(v, Lit(0)) if self.chance(0.5) else AddrOf(v))
            elif v.kind == 'scalar' and need == 1 and v.elem == p.elem and v.space == 'ram' \
                    and v.mutable and v not in scope.readonly:
                cands.append(AddrOf(v))
            elif v.kind == 'ptr' and v.elem == p.elem and scope.ptrlen.get(v, 1) >= need:
                cands.append(VarRef(v))
        if not cands:
            return None
        return self.r.choice(cands)

    # -- statements ---------------------------------------------------------
    def block(self, scope: Scope, depth: int, n: int) -> list:
        out = []
        for _ in range(n):
            out += self.stmt(scope, depth)
            if out and isinstance(out[-1], Return):
                if self.sw['dead'] and self.chance(0.5):
                    # Unreachable code after a return.
                    out += self.stmt(scope, depth + 1)
                break
        return out

    def hash_into(self, acc: Var, v: Var, scope: Scope) -> list:
        """Fold variable `v` into accumulator `acc`."""
        r = self.r
        if v.kind == 'scalar':
            k = r.choice([31, 33, 131, 257, 7])
            if self.chance(0.5):
                e = Bin('+', Bin('*', VarRef(acc), Lit(k)), VarRef(v))
            else:
                e = Bin('^', Bin('*', VarRef(acc), Lit(k)), VarRef(v))
            return [Assign(VarRef(acc), '->', e)]
        if v.kind == 'array' or v.kind == 'str':
            n = v.length if v.kind == 'array' else len(v.text) + 1
            iv = Var(self.fresh('k'), 'scalar', 'u16')
            body = [Assign(VarRef(acc), '->', Bin('+', Bin('*', VarRef(acc), Lit(33)),
                                                    Index(v, VarRef(iv))))]
            return [Range(Lit(0), Lit(n), iv, body)]
        return []

    def close_block(self, scope: Scope, stmts: list) -> list:
        if stmts and isinstance(stmts[-1], Return):
            return stmts
        if self.ck is None:
            return stmts
        for v in scope.local:
            if v.kind in ('scalar', 'array', 'str') and v is not self.ck and v is not self.ck2:
                stmts += self.hash_into(self.ck if self.chance(0.7) or self.ck2 is None else self.ck2, v, scope)
        return stmts

    def sub_block(self, scope: Scope, depth: int, n: int, extra=None) -> list:
        s = Scope(scope)
        if extra:
            extra(s)
        b = self.block(s, depth, n)
        return self.close_block(s, b)

    def decl(self, scope: Scope, depth: int) -> list:
        r = self.r
        x = r.random()
        name = self.fresh()
        if x < 0.2 and self.sw['arrays']:
            ty = self.pick_type()
            n = r.choice([2, 3, 4, 4, 5, 8, 8, 16]) if not self.sw['bigarr'] else r.choice([32, 64, 40])
            size = n * (2 if SCALAR_DECLS[ty].w == 16 else 1)
            if self.sram_used + size > self.sram_cap:
                n, size = 2, 2 * (2 if SCALAR_DECLS[ty].w == 16 else 1)
                if self.sram_used + size > self.sram_cap:
                    return []
            if (self.sw['eeprom'] and self.chance(0.2)
                    and self.eeprom_used + size <= self.eeprom_cap):
                # An EEPROM array: static storage, constant initialiser (the
                # .eep image), indexed at run time like any other array.
                self.eeprom_used += size
                v = Var(name, 'array', ty, n, 'eeprom')
                scope.add(v)
                return [Decl(v, self.global_init(ty, r))]
            self.sram_used += size
            if self.sw['flash'] and self.chance(0.25):
                lv = self.lit_value(ty)
                if not isinstance(lv, Lit):
                    lv = Lit(self.r.randrange(256))
                v = Var(name, 'array', ty, n, 'flash', mutable=False)
                v.flash_vals = [lv.v] * n
                scope.add(v)
                return [Decl(v, lv)]
            v = Var(name, 'array', ty, n, 'ram')
            init = self.expr(scope, 2, ty)
            scope.add(v)
            return [Decl(v, init)]
        if x < 0.32 and self.sw['pointers']:
            # pointer into an existing object
            targets = [v for v in scope.all() if v.space == 'ram' and v.mutable and
                       ((v.kind == 'array') or (v.kind == 'scalar' and v not in scope.readonly))]
            if targets:
                t = r.choice(targets)
                v = Var(name, 'ptr', t.elem, 0, 'ram')
                if t.kind == 'array':
                    scope.ptrlen[v] = t.length
                    init = AddrOf(t, Lit(0)) if self.chance(0.5) else AddrOf(t)
                else:
                    scope.ptrlen[v] = 1
                    init = AddrOf(t)
                v.target = t
                scope.add(v, local=False)
                return [Decl(v, init)]
        if x < 0.38 and self.sw['fnptr']:
            fam = [fi for fi in self.fns if fam_ok(fi)]
            if fam:
                fi = r.choice(fam)
                if self.sw['fnarr'] and self.chance(0.4):
                    v = Var(name, 'fnarr', length=r.choice([2, 4]), sig=fi.sig)
                else:
                    v = Var(name, 'fnptr', sig=fi.sig)
                scope.add(v, local=False)
                return [Decl(v, FnAddr(fi.func.name))]
        ty = self.pick_type()
        space = 'ram'
        if self.sw['eeprom'] and self.chance(0.15) and self.eeprom_used + 2 <= self.eeprom_cap:
            space = 'eeprom'
        mutable = not (self.sw['imut'] and self.chance(0.25))
        v = Var(name, 'scalar', ty, 0, space, mutable=mutable)
        if space == 'eeprom':
            # The initialiser is the value programmed with the chip.
            self.eeprom_used += 2
            scope.add(v)
            return [Decl(v, self.global_init(ty, r))]
        init = self.expr(scope, 1, ty)
        scope.add(v)
        return [Decl(v, init)]

    def stmt(self, scope: Scope, depth: int) -> list:
        r = self.r
        x = r.random()
        self.cost += self.mult * 3
        if x < 0.16:
            return self.decl(scope, depth)
        if x < 0.42:
            return self.assign(scope)
        if x < 0.55 and self.sw['ifs'] and depth < 4:
            c = self.cond(scope)
            then = self.sub_block(scope, depth + 1, r.randint(1, 3))
            els = None
            if self.sw['els'] and self.chance(0.5):
                els = self.sub_block(scope, depth + 1, r.randint(1, 3))
            return [If(c, then, els)]
        if x < 0.62 and self.sw['switch'] and depth < 4:
            return [self.switch(scope, depth)]
        if x < 0.75 and self.sw['loops'] and depth < 4:
            return self.range_loop(scope, depth)
        if x < 0.79 and self.sw['forever'] and not self.in_main and depth < 3:
            return self.forever(scope, depth)
        if x < 0.85 and self.sw['calls']:
            c = self.call_expr(scope, 0, want_value=False)
            if c is not None:
                return [ExprStmt(c)]
        if x < 0.88 and self.sw['early_ret'] and not self.in_main and depth > 0:
            return [self.ret_stmt(scope)]
        if x < 0.9 and self.sw['pointers']:
            return self.ptr_assign(scope)
        if x < 0.92 and self.sw['intrinsics']:
            return [Intrinsic(r.choice(['nop', 'wdr']))]
        if x < 0.94 and self.sw['exprstmt']:
            return [ExprStmt(self.expr(scope, 1))]
        if x < 0.96 and self.sw['fnptr']:
            return self.fn_assign(scope)
        return self.assign(scope)

    def assign(self, scope: Scope) -> list:
        r = self.r
        tgts = []
        for v in self.scalars(scope, writable=True):
            if v is self.ck or v is self.ck2:
                continue
            tgts.append(VarRef(v))
        for a in self.arrays(scope, writable=True):
            n = self.arr_len(scope, a)
            if a.kind == 'ptr' and self.chance(0.5):
                tgts.append(Deref(a, self.safe_index(scope, n, 3)))
            else:
                tgts.append(Index(a, self.safe_index(scope, n, 3)))
        for p in scope.all():
            if p.kind == 'ptr' and scope.ptrlen.get(p, 1) == 1:
                tgts.append(Deref(p))
        if not tgts:
            return self.decl(scope, 0)
        t = r.choice(tgts)
        op = '->'
        if self.sw['compound'] and self.chance(0.4):
            op = r.choice(['->+', '->-', '->&', '->|', '->^'])
        return [Assign(t, op, self.expr(scope, 0))]

    def ptr_assign(self, scope: Scope) -> list:
        ptrs = [v for v in scope.all() if v.kind == 'ptr' and v in scope.ptrlen and v.mutable
                and not getattr(v, 'param', False) and v not in scope.readonly]
        if not ptrs:
            return self.assign(scope)
        p = self.r.choice(ptrs)
        need = scope.ptrlen[p]
        # The target must live at least as long as the pointer: a pointer to a
        # variable of an inner block would dangle once that block ends.
        depth = scope.depth_of()
        cands = [v for v in scope.all() if v.space == 'ram' and v.mutable and v.elem == p.elem and
                 depth[v] <= depth[p] and
                 ((v.kind == 'array' and v.length >= need) or
                  (need == 1 and v.kind == 'scalar' and v not in scope.readonly))]
        if not cands:
            return self.assign(scope)
        t = self.r.choice(cands)
        return [Assign(VarRef(p), '->', AddrOf(t, Lit(0)) if t.kind == 'array' else AddrOf(t))]

    def fn_assign(self, scope: Scope) -> list:
        fps = [v for v in scope.all() if v.kind in ('fnptr', 'fnarr')]
        if not fps:
            return self.assign(scope)
        v = self.r.choice(fps)
        fs = [fi for fi in self.fns if fi.sig.canon() == v.sig.canon() and fam_ok(fi)]
        if not fs:
            return self.assign(scope)
        f = self.r.choice(fs)
        if v.kind == 'fnarr':
            return [Assign(Index(v, self.safe_index(scope, v.length, 3)), '->', FnAddr(f.func.name))]
        return [Assign(VarRef(v), '->', FnAddr(f.func.name))]

    def switch(self, scope: Scope, depth: int):
        r = self.r
        subj = self.expr(scope, 1)
        if self.chance(0.5):
            subj = Bin('&', subj, Lit(r.choice([3, 7, 15])))
        cases = []
        used = set()
        for _ in range(r.randint(1, 4)):
            if self.sw['exprcase'] and self.chance(0.3):
                ce = self.expr(scope, 2, allow_calls=False)
            else:
                v = r.choice([0, 1, 2, 3, 4, 5, 6, 7, 0x7F, 0x80, 0xFF, 0x100, 0xFFFF, r.randrange(16)])
                if v in used and not self.sw['dupcase']:
                    continue
                used.add(v)
                ce = Lit(v)
            cases.append((ce, self.sub_block(scope, depth + 2, r.randint(1, 2))))
        default = None
        if self.chance(0.6):
            default = self.sub_block(scope, depth + 2, r.randint(1, 2))
        return Switch(subj, cases, default)

    def range_loop(self, scope: Scope, depth: int) -> list:
        r = self.r
        iv = Var(self.fresh('i'), 'scalar', 'u16')
        x = r.random()
        if x < 0.5 or not self.sw['dynloops']:
            lo = r.choice([0, 0, 0, 1, 2])
            hi = r.choice([1, 2, 3, 4, 5, 8, 8, 10, 16])
            if self.sw['wideloops'] and self.chance(0.3) and not self.sw.small:
                hi = r.choice([255, 256, 257, 300])
            trips, mx = max(0, hi - lo), hi - 1
            lo_e, hi_e = Lit(lo), Lit(hi)
        else:
            m = r.choice([3, 7, 15])
            hi_e = Bin('&', self.expr(scope, 2, allow_calls=False), Lit(m))
            if self.chance(0.4):
                lo_e = Bin('&', self.expr(scope, 2, allow_calls=False), Lit(3))
            else:
                lo_e = Lit(0)
            trips, mx = m, m - 1
        if self.cost + self.mult * max(trips, 1) * 6 > self.budget:
            return self.assign(scope)
        saved = self.mult
        self.mult *= max(trips, 1)

        def extra(s: Scope):
            s.add(iv, local=False)
            s.readonly.add(iv)
            s.loopmax[iv] = mx
        body = []
        walk = None
        if self.sw['ptrwalk'] and self.chance(0.3):
            arrs = [a for a in scope.all() if a.kind == 'array' and a.space == 'ram' and a.mutable
                    and a.length >= trips + (lo_e.v if isinstance(lo_e, Lit) else 3) and isinstance(hi_e, Lit)]
            if arrs:
                walk = r.choice(arrs)
        if walk is not None:
            # Pointer walk: `*$p` advanced by one element per iteration.
            p = Var(self.fresh('p'), 'ptr', walk.elem, 0, 'ram')
            pre = [Decl(p, AddrOf(walk, Lit(0)))]
            s2 = Scope(scope)
            extra(s2)
            s2.add(p, local=False)
            s2.ptrlen[p] = 1
            s2.readonly.add(p)
            first = Assign(Deref(p), r.choice(['->', '->+', '->^']), self.expr(s2, 1))
            b = [first] + self.block(s2, depth + 1, r.randint(1, 3))
            b = self.close_block(s2, b)
            if not (b and isinstance(b[-1], Return)):
                b.append(Assign(VarRef(p), '->', Bin('+', VarRef(p), Lit(1))))
            self.mult = saved
            return pre + [Range(lo_e, hi_e, iv, b)]
        body = self.sub_block(scope, depth + 1, r.randint(1, 4), extra)
        self.mult = saved
        return [Range(lo_e, hi_e, iv, body)]

    def forever(self, scope: Scope, depth: int) -> list:
        r = self.r
        cnt = Var(self.fresh('c'), 'scalar', 'u8')
        k = r.randint(1, 6)
        saved = self.mult
        self.mult *= k
        s = Scope(scope)
        s.readonly.add(cnt)
        body = self.block(s, depth + 1, r.randint(1, 3))
        body = self.close_block(s, body)
        self.mult = saved
        if body and isinstance(body[-1], Return):
            body = body[:-1]
        body.append(Assign(VarRef(cnt), '->+', Lit(1)))
        body.append(If(Bin('>=', VarRef(cnt), Lit(k)), [self.ret_stmt(scope)]))
        scope.add(cnt, local=False)
        scope.readonly.add(cnt)
        return [Decl(cnt, Lit(0)), Forever(body)]

    def ret_stmt(self, scope: Scope) -> Return:
        f = self.cur_fn
        if not f.ret:
            return Return(None)
        e = self.expr(scope, 1, f.ret)
        if self.ck is not None:
            e = Bin('^', e, VarRef(self.ck))
        return Return(e)

    # -- functions ----------------------------------------------------------
    def new_sig(self) -> FnSig:
        r = self.r
        if self.sigs and self.chance(0.5):
            return r.choice(self.sigs)
        nparams = r.randint(0, 3)
        if self.sw['manyparams'] and self.chance(0.4):
            nparams = r.randint(5, 10)
        ps = tuple(self.pick_type() for _ in range(nparams))
        ret = self.pick_type() if not (self.sw['voidfn'] and self.chance(0.3)) else None
        s = FnSig(ps, ret)
        self.sigs.append(s)
        return s

    def function(self, idx: int) -> FnInfo:
        r = self.r
        sig = self.new_sig()
        recursive = self.sw['recursion'] and self.chance(0.35) and sig.ret is not None
        params = []
        scope = Scope(self.gscope)
        for t in sig.params:
            v = Var(self.fresh('a'), 'scalar', t)
            params.append(v)
            scope.add(v, local=False)
        extra_params = []
        if recursive:
            d = Var(self.fresh('d'), 'scalar', 'u8')
            d.depth_param = True
            d.max_depth = r.randint(1, 4)
            extra_params.append(d)
            scope.add(d, local=False)
            scope.readonly.add(d)
        if self.sw['pointers'] and self.chance(0.4):
            ety = self.pick_type()
            n = r.choice([1, 1, 2, 4, 8])
            pv = Var(self.fresh('q'), 'ptr', ety, n, 'ram', mutable=False)
            pv.param = True
            extra_params.append(pv)
            scope.add(pv, local=False)
            scope.ptrlen[pv] = n
        if self.sw['gstate'] and self.gvar is None and self.chance(0.0):
            pass
        cbs = [fi for fi in self.fns if fam_ok(fi)]
        if self.sw['fnptr'] and cbs and self.chance(0.3):
            cb = r.choice(cbs)
            fv = Var(self.fresh('cb'), 'fnptr', sig=cb.sig, mutable=False)
            extra_params.append(fv)
            scope.add(fv, local=False)
        # Extra parameters change the signature: only plain-signature
        # functions are members of a function-pointer family.
        func = Func(f'f{idx}', params + extra_params, sig.ret, [])
        if extra_params:
            sig = FnSig(tuple(param_ty(p) for p in func.params), sig.ret)
        self.cur_fn = func
        self.cost = 0
        self.mult = 1
        ck = Var(self.fresh('ck'), 'scalar', 'u16')
        self.ck = ck
        self.ck2 = None
        body = [Decl(ck, Lit(r.randrange(65536)))]
        self.in_main = False
        if recursive:
            d = extra_params[0]
            base = Return(Bin('^', self.expr(scope, 2, sig.ret, allow_calls=False), VarRef(ck)))
            body.append(If(Bin('==', VarRef(d), Lit(0)), [base]))
            stmts = self.block(scope, 1, r.randint(1, 4))
            # the recursive call(s), depth strictly decreasing
            for _ in range(r.randint(1, 2)):
                args = []
                for p in func.params:
                    if p is d:
                        args.append(Bin('-', VarRef(d), Lit(1)))
                    elif p.kind == 'scalar':
                        args.append(self.expr(scope, 2, p.elem, allow_calls=False))
                    elif p.kind == 'ptr':
                        args.append(VarRef(p))
                    elif p.kind == 'fnptr':
                        args.append(VarRef(p))
                stmts.append(Assign(VarRef(ck), r.choice(['->+', '->^', '->']),
                                    Call(func.name, args)))
            body += stmts
        else:
            body += self.block(scope, 0, r.randint(2, 6) * self.size)
        if not body or not isinstance(body[-1], Return):
            body = self.close_block(scope, body)
            if func.ret:
                body.append(Return(Bin('^', self.expr(scope, 1, func.ret), VarRef(ck))))
            else:
                ptrs = [p for p in func.params if p.kind == 'ptr']
                if ptrs:
                    body.append(Assign(Deref(ptrs[0]), '->+', VarRef(ck)))
        func.body = body
        cost = max(self.cost, 10)
        if recursive:
            cost = cost * (2 ** (extra_params[0].max_depth + 2))
        self.ck = None
        return FnInfo(func, cost, sig, recursive)

    def main(self) -> Func:
        r = self.r
        func = Func('main', [], None, [])
        self.cur_fn = func
        self.in_main = True
        self.cost = 0
        self.mult = 1
        scope = Scope(self.gscope)
        h1 = Var('h1', 'scalar', 'u16')
        h2 = Var('h2', 'scalar', 'u16')
        self.ck, self.ck2 = h1, h2
        body = [Decl(h1, Lit(0x1D0F)), Decl(h2, Lit(0xACE1))]
        if self.sw['hwin']:
            for i in range(2):
                v = Var(self.fresh('in'), 'scalar', self.r.choice(['u8', 'i8']))
                body.append(Decl(v, HwIn(i)))
                scope.add(v)
        if self.sw['gstate']:
            g = Var('g', 'array', 'u16', 8, 'ram')
            self.gvar = g
            body.append(Decl(g, Lit(r.randrange(65536))))
            scope.add(g)
        for _ in range(r.randint(1, 3)):
            body += self.decl(scope, 0)
        body += self.block(scope, 0, r.randint(3, 8) * self.size)
        body = self.close_block(scope, body)
        # Whatever the functions left in the file-scope variables is part of
        # the result.
        for d in self.globals:
            body += self.hash_into(h1 if self.chance(0.5) else h2, d.var, scope)
        body += [
            Assign(HwOut(0), '->', Bin('&', VarRef(h1), Lit(255))),
            Assign(HwOut(1), '->', Bin('/', VarRef(h1), Lit(256))),
            Assign(HwOut(2), '->', Bin('&', VarRef(h2), Lit(255))),
            Assign(HwOut(3), '->', Bin('/', VarRef(h2), Lit(256))),
            Forever([], final=True),
        ]
        func.body = body
        return func

    def global_init(self, ty: str, r: random.Random):
        """A constant that fits `ty`: a literal, or a negated one for signed types."""
        if ty == 'bool':
            return Lit(r.choice([0, 1]), 'bool' if r.random() < 0.5 else 'dec')
        t = SCALAR_DECLS[ty]
        if t.s and r.random() < 0.4:
            return Un('-', Lit(r.randrange(1, 1 << (t.w - 1))))
        hi = (1 << (t.w - 1)) if t.s else (1 << t.w)
        v = r.choice([x for x in EDGE8 + EDGE16 if x < hi] or [0])
        if r.random() < 0.4:
            v = r.randrange(hi)
        if self.sw['hex'] and r.random() < 0.3:
            return Lit(v, 'hex')
        return Lit(v)

    def make_globals(self):
        """File-scope variables shared by every function: scalars and arrays,
        some immutable, flash tables when the core reads flash."""
        r = random.Random(f'globals:{self.seed}:{self.mcu}')
        g = Scope()
        for _ in range(r.randint(1, 4)):
            ty = r.choice(self.sw.types)
            name = self.fresh('g')
            x = r.random()
            if x < 0.35 and self.sw['arrays']:
                n = r.choice([2, 3, 4, 8])
                size = n * (2 if SCALAR_DECLS[ty].w == 16 else 1)
                if self.sram_used + size > self.sram_cap:
                    continue
                if self.sw['flash'] and r.random() < 0.3:
                    v = Var(name, 'array', ty, n, 'flash', mutable=False)
                else:
                    self.sram_used += size
                    v = Var(name, 'array', ty, n, 'ram')
            else:
                self.sram_used += 2
                mutable = not (self.sw['imut'] and r.random() < 0.25)
                v = Var(name, 'scalar', ty, 0, 'ram', mutable=mutable)
                if not mutable:
                    g.readonly.add(v)
            init = self.global_init(ty, r)
            if v.space == 'flash':
                v.flash_vals = [const_of(init)] * v.length
            g.add(v, local=False)
            self.globals.append(Decl(v, init))
        self.gscope = g

    def program(self) -> Program:
        r = self.r
        if self.sw['consts']:
            for i in range(r.randint(1, 3)):
                ty = r.choice(['u8', 'u16', 'i8', 'i16'])
                t = SCALAR_DECLS[ty]
                if t.s:
                    v = r.randrange(-(1 << (t.w - 1)), 1 << (t.w - 1))
                else:
                    v = r.randrange(1 << t.w)
                self.consts.append(Const(f'K{i}', ty, v))
        if self.sw['globals']:
            self.make_globals()
        nf = r.randint(0, self.sw.max_funcs)
        funcs = []
        for i in range(nf):
            fi = self.function(i)
            self.fns.append(fi)
            funcs.append(fi.func)
        funcs.append(self.main())
        io_in, io_out = IO_MAP[self.mcu]
        inputs = (r.randrange(256), r.randrange(256))
        p = Program(self.mcu, funcs, self.consts, io_in, io_out, inputs)
        p.globals = self.globals
        p.notes = [f'ikfuzz seed={self.seed} mcu={self.mcu} size={self.size}',
                   'swarm ' + self.sw.describe()]
        return p


def fam_ok(fi: FnInfo) -> bool:
    """Whether a function may be the target of a function pointer: plain
    scalar parameters only and no recursion depth argument."""
    return (not fi.func.isr and not fi.recursive
            and all(p.kind == 'scalar' and not getattr(p, 'depth_param', False) for p in fi.func.params))


def param_ty(p: Var) -> str:
    if p.kind == 'scalar':
        return p.elem
    if p.kind == 'ptr':
        return f'ptr {p.space} {p.elem}'
    return p.sig.ik()
