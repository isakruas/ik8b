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
"""Program model for the ik differential fuzzer.

This module holds the abstract syntax tree the generator builds, the ik
printer, and -- most importantly -- an independent *semantic model* of the
language that lowers the same tree to C.  The C program is the test oracle:
it is compiled with a trusted C compiler (host gcc with UBSan and ASan, or avr-gcc) and
its result is compared with the ik8b-compiled image.

The model implements the typing and evaluation rules of the language as
documented in ``docs/source/reference/expressions.rst`` ("Expression typing").
It is written to the *specification*, not by calling into the compiler, so a
disagreement between the two is a real finding: either a compiler bug or a
specification gap that has to be resolved explicitly.

The C lowering is three-address code: every ik evaluation step becomes one C
statement, in exactly the order the language defines.  That removes every
source of C unspecified/undefined behaviour (operand evaluation order, integer
promotion overflow, signed overflow) from the oracle; the remaining risk is
checked at run time by compiling the oracle with ``-fsanitize=undefined``.
"""

from dataclasses import dataclass, field
from typing import List, Optional, Tuple


# ---------------------------------------------------------------------------
# Types
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class T:
    """An IR-level value type: kind is 'int', 'bool', 'ptr' or 'void'."""
    k: str
    w: int = 8
    s: bool = False

    def __str__(self):
        if self.k == 'int':
            return ('i' if self.s else 'u') + str(self.w)
        return self.k


U8 = T('int', 8, False)
U16 = T('int', 16, False)
I8 = T('int', 8, True)
I16 = T('int', 16, True)
BOOL = T('bool', 8, False)
PTR = T('ptr', 16, False)
VOID = T('void', 0, False)

SCALAR_DECLS = {'u8': U8, 'u16': U16, 'i8': I8, 'i16': I16, 'bool': BOOL, 'char': U8}


def join(a: T, b: T) -> T:
    """Usual arithmetic type of a binary operation: the wider width, signed if
    either side is signed (pointers count as unsigned 16-bit)."""
    return T('int', 16 if 16 in (a.w, b.w) else 8, a.s or b.s)


def mask(v: int, w: int) -> int:
    return v & ((1 << w) - 1)


def ctype(t: T) -> str:
    if t.k == 'int':
        return ('int' if t.s else 'uint') + str(t.w) + '_t'
    if t.k == 'bool':
        return 'uint8_t'
    if t.k == 'ptr':
        return 'uint16_t'
    return 'void'


def literal_fits(v: int, t: T) -> bool:
    """A literal must fit the width of its context in either interpretation."""
    if t.k != 'int':
        return True
    return -(1 << (t.w - 1)) <= v < (1 << t.w)


# ---------------------------------------------------------------------------
# Declarations
# ---------------------------------------------------------------------------

@dataclass
class FnSig:
    params: Tuple[str, ...]          # ik type strings
    ret: Optional[str]               # ik type string or None (void)

    def ik(self):
        s = 'fn(' + ', '.join(self.params) + ')'
        if self.ret:
            s += ' -> ' + self.ret
        return s

    def canon(self):
        s = 'fn(' + ','.join(self.params) + ')'
        if self.ret:
            s += '->' + self.ret
        return s

    def cname(self):
        return 'sig_' + ''.join(c if c.isalnum() else '_' for c in self.canon())


@dataclass(eq=False)
class Var:
    """A variable. kind: scalar | array | ptr | fnptr | fnarr | str."""
    name: str                        # without the '$' sigil
    kind: str
    elem: str = 'u8'                 # scalar/array/ptr element type (ik string)
    length: int = 0                  # arrays and strings
    space: str = 'ram'               # storage space (for ptr: pointee space)
    mutable: bool = True
    sig: Optional[FnSig] = None      # fnptr / fnarr
    text: str = ''                   # string initialiser
    flash_vals: Optional[List[int]] = None

    @property
    def ty(self) -> T:
        """Type of the value a plain reference produces."""
        if self.kind in ('scalar', 'array'):
            return SCALAR_DECLS[self.elem]
        return PTR

    @property
    def ety(self) -> T:
        if self.kind == 'str':
            return U8
        return SCALAR_DECLS[self.elem]

    def ik_decl_type(self):
        if self.kind == 'scalar':
            return self.elem
        if self.kind == 'array':
            return f'{self.elem}[{self.length}]'
        if self.kind == 'fnptr':
            return self.sig.ik()
        if self.kind == 'fnarr':
            return f'{self.sig.ik()}[{self.length}]'
        raise ValueError(self.kind)


# ---------------------------------------------------------------------------
# Expressions
# ---------------------------------------------------------------------------

class Expr:
    pass


@dataclass(eq=False)
class Lit(Expr):
    v: int
    style: str = 'dec'               # dec | hex | char | bool


@dataclass(eq=False)
class VarRef(Expr):
    var: Var


@dataclass(eq=False)
class Const(Expr):
    name: str
    ty: str
    v: int


@dataclass(eq=False)
class HwIn(Expr):
    idx: int


@dataclass(eq=False)
class Bin(Expr):
    op: str
    l: Expr
    r: Expr


@dataclass(eq=False)
class Un(Expr):
    op: str
    e: Expr


@dataclass(eq=False)
class Index(Expr):
    var: Var
    idx: Expr


@dataclass(eq=False)
class Deref(Expr):
    ptr: Var
    off: Optional[Expr] = None       # *($p + off)


@dataclass(eq=False)
class AddrOf(Expr):
    var: Var
    idx: Optional[Expr] = None       # &$a[idx]


@dataclass(eq=False)
class FnAddr(Expr):
    fname: str


@dataclass(eq=False)
class Call(Expr):
    fname: str
    args: List[Expr]


@dataclass(eq=False)
class ICall(Expr):
    var: Var
    args: List[Expr]
    idx: Optional[Expr] = None       # @$tbl[idx](args)


CMP = ('==', '!=', '<', '>', '<=', '>=')


# ---------------------------------------------------------------------------
# Statements
# ---------------------------------------------------------------------------

class Stmt:
    pass


@dataclass(eq=False)
class Decl(Stmt):
    var: Var
    init: Optional[Expr]


@dataclass(eq=False)
class Assign(Stmt):
    target: Expr                     # VarRef | Index | Deref | HwOut
    op: str                          # '->', '->+', ...
    e: Expr


@dataclass(eq=False)
class HwOut(Expr):
    idx: int


@dataclass(eq=False)
class If(Stmt):
    cond: Expr
    then: List[Stmt]
    els: Optional[List[Stmt]] = None


@dataclass(eq=False)
class Switch(Stmt):
    subj: Expr
    cases: List[Tuple[Expr, List[Stmt]]]
    default: Optional[List[Stmt]] = None


@dataclass(eq=False)
class Range(Stmt):
    lo: Expr
    hi: Expr
    var: Var
    body: List[Stmt]


@dataclass(eq=False)
class Forever(Stmt):
    body: List[Stmt]
    final: bool = False              # the closing `loop * { }` of @main


@dataclass(eq=False)
class Return(Stmt):
    e: Optional[Expr] = None


@dataclass(eq=False)
class ExprStmt(Stmt):
    e: Expr


@dataclass(eq=False)
class Intrinsic(Stmt):
    name: str                        # nop | cli | sei | wdr


@dataclass(eq=False)
class Func:
    name: str
    params: List[Var]
    ret: Optional[str]
    body: List[Stmt]
    isr: Optional[str] = None


@dataclass(eq=False)
class Program:
    target: str
    funcs: List[Func]
    consts: List[Const] = field(default_factory=list)
    io_in: Tuple[int, ...] = ()
    io_out: Tuple[int, ...] = ()
    inputs: Tuple[int, ...] = ()
    notes: List[str] = field(default_factory=list)
    # File-scope variables (Decls with constant initialisers).
    globals: List['Decl'] = field(default_factory=list)


# ---------------------------------------------------------------------------
# ik printer
# ---------------------------------------------------------------------------

def ik_expr(e: Expr) -> str:
    if isinstance(e, Lit):
        if e.style == 'hex' and e.v >= 0:
            return hex(e.v)
        if e.style == 'char' and 32 <= e.v < 127 and chr(e.v) not in "'\\":
            return "'" + chr(e.v) + "'"
        if e.style == 'bool' and e.v in (0, 1):
            return 'true' if e.v else 'false'
        if e.v < 0:
            return f'({e.v})'
        return str(e.v)
    if isinstance(e, VarRef):
        return '$' + e.var.name
    if isinstance(e, Const):
        return e.name
    if isinstance(e, HwIn):
        return f'%IN{e.idx}'
    if isinstance(e, HwOut):
        return f'%OUT{e.idx}'
    if isinstance(e, Bin):
        return f'({ik_expr(e.l)} {e.op} {ik_expr(e.r)})'
    if isinstance(e, Un):
        # `- 5` (with a space) so a negated literal stays a unary minus and
        # is not lexed as the negative literal `-5`.
        return f'({e.op} {ik_expr(e.e)})'
    if isinstance(e, Index):
        return f'${e.var.name}[{ik_expr(e.idx)}]'
    if isinstance(e, Deref):
        if e.off is None:
            return f'(*${e.ptr.name})'
        return f'(*(${e.ptr.name} + {ik_expr(e.off)}))'
    if isinstance(e, AddrOf):
        if e.idx is None:
            return f'&${e.var.name}'
        return f'&${e.var.name}[{ik_expr(e.idx)}]'
    if isinstance(e, FnAddr):
        return f'&@{e.fname}'
    if isinstance(e, Call):
        return f'@{e.fname}(' + ', '.join(ik_expr(a) for a in e.args) + ')'
    if isinstance(e, ICall):
        a = ', '.join(ik_expr(x) for x in e.args)
        if e.idx is not None:
            return f'@${e.var.name}[{ik_expr(e.idx)}]({a})'
        return f'@${e.var.name}({a})'
    raise TypeError(e)


def ik_target(e: Expr) -> str:
    if isinstance(e, Deref):
        if e.off is None:
            return f'*${e.ptr.name}'
        return f'*(${e.ptr.name} + {ik_expr(e.off)})'
    return ik_expr(e)


def ik_stmts(stmts: List[Stmt], ind: int, out: List[str]):
    pad = '    ' * ind
    for s in stmts:
        if isinstance(s, Decl):
            v = s.var
            if v.kind == 'ptr':
                out.append(f'{pad}{v.space} ptr {v.elem} ${v.name} = {ik_expr(s.init)}')
            elif v.kind == 'str':
                out.append(f'{pad}{v.space} str ${v.name} = "{v.text}"')
            else:
                m = 'mut' if v.mutable else 'imut'
                out.append(f'{pad}{v.space} {m} ${v.name}: {v.ik_decl_type()} = {ik_expr(s.init)}')
        elif isinstance(s, Assign):
            out.append(f'{pad}{ik_expr(s.e)} {s.op} {ik_target(s.target)}')
        elif isinstance(s, If):
            out.append(f'{pad}? {ik_expr(s.cond)} {{')
            ik_stmts(s.then, ind + 1, out)
            if s.els is not None:
                out.append(f'{pad}}} : {{')
                ik_stmts(s.els, ind + 1, out)
            out.append(f'{pad}}}')
        elif isinstance(s, Switch):
            out.append(f'{pad}switch {ik_expr(s.subj)} {{')
            for ce, body in s.cases:
                out.append(f'{pad}    {ik_expr(ce)} -> {{')
                ik_stmts(body, ind + 2, out)
                out.append(f'{pad}    }}')
            if s.default is not None:
                out.append(f'{pad}    * -> {{')
                ik_stmts(s.default, ind + 2, out)
                out.append(f'{pad}    }}')
            out.append(f'{pad}}}')
        elif isinstance(s, Range):
            out.append(f'{pad}loop {ik_expr(s.lo)} .. {ik_expr(s.hi)} -> ${s.var.name} {{')
            ik_stmts(s.body, ind + 1, out)
            out.append(f'{pad}}}')
        elif isinstance(s, Forever):
            if not s.body:
                out.append(f'{pad}loop * {{ }}')
            else:
                out.append(f'{pad}loop * {{')
                ik_stmts(s.body, ind + 1, out)
                out.append(f'{pad}}}')
        elif isinstance(s, Return):
            out.append(f'{pad}return' + ('' if s.e is None else ' ' + ik_expr(s.e)))
        elif isinstance(s, ExprStmt):
            out.append(f'{pad}{ik_expr(s.e)}')
        elif isinstance(s, Intrinsic):
            out.append(f'{pad}@{s.name}()')
        else:
            raise TypeError(s)


def ik_program(p: Program) -> str:
    out = [f'target {p.target}']
    for n in p.notes:
        out.append('# ' + n)
    for i, a in enumerate(p.io_in):
        out.append(f'const %IN{i}: u8 = 0x{a:04X}')
    for i, a in enumerate(p.io_out):
        out.append(f'const %OUT{i}: u8 = 0x{a:04X}')
    for c in p.consts:
        out.append(f'const {c.name}: {c.ty} = {c.v}')
    ik_stmts(p.globals, 0, out)
    out.append('')
    for f in p.funcs:
        if f.isr:
            out.append(f'isr {f.isr} {{')
        else:
            ps = ', '.join(f'${v.name}: {param_type(v)}' for v in f.params)
            ret = f' -> {f.ret}' if f.ret else ''
            out.append(f'@{f.name}({ps}){ret} {{')
        ik_stmts(f.body, 1, out)
        out.append('}')
        out.append('')
    return '\n'.join(out)


def param_type(v: Var) -> str:
    if v.kind == 'scalar':
        return v.elem
    if v.kind == 'ptr':
        return f'ptr {v.space} {v.elem}'
    if v.kind == 'fnptr':
        return v.sig.ik()
    if v.kind == 'strp':
        return 'str ram'
    raise ValueError(v.kind)


# ---------------------------------------------------------------------------
# Semantic model: typing
# ---------------------------------------------------------------------------

class LiteralDoesNotFit(Exception):
    def __init__(self, node, ty):
        super().__init__(f'literal {node.v} does not fit {ty}')
        self.node = node
        self.ty = ty


class Model:
    """Typing rules of the language (see docs/source/reference/expressions.rst)."""

    def __init__(self, prog: Program):
        self.prog = prog
        self.fn = {f.name: f for f in prog.funcs}

    def ret_ty(self, fname: str) -> T:
        f = self.fn[fname]
        return SCALAR_DECLS[f.ret] if f.ret else U8

    def ty(self, e: Expr, expected: Optional[T]) -> T:
        """Type an expression takes in a context that expects `expected`."""
        if isinstance(e, Lit):
            if expected is not None and expected.k in ('int', 'ptr'):
                return expected
            return U16 if (e.v > 255 or e.v < 0) else U8
        if isinstance(e, (VarRef,)):
            return e.var.ty
        if isinstance(e, Const):
            return SCALAR_DECLS[e.ty]
        if isinstance(e, (HwIn, HwOut)):
            return U8
        if isinstance(e, Index):
            return e.var.ety
        if isinstance(e, Deref):
            return SCALAR_DECLS[e.ptr.elem]
        if isinstance(e, (AddrOf, FnAddr)):
            return PTR
        if isinstance(e, Bin):
            if e.op in CMP or e.op in ('&&', '||'):
                return BOOL
            base = join(self.ty(e.l, None), self.ty(e.r, None))
            if expected is not None and expected.k == 'int':
                return join(base, expected)
            return base
        if isinstance(e, Un):
            if e.op == '!':
                return BOOL
            t = self.ty(e.e, expected)
            return U8 if t.k == 'bool' else t
        if isinstance(e, Call):
            return self.ret_ty(e.fname)
        if isinstance(e, ICall):
            r = e.var.sig.ret
            return SCALAR_DECLS[r] if r else VOID
        raise TypeError(e)


# ---------------------------------------------------------------------------
# Semantic model: lowering to C
# ---------------------------------------------------------------------------

C_PRELUDE = r'''#include <stdint.h>
#ifdef __AVR__
#define IK_IN(i)  (*(volatile uint8_t *)ik_in_addr[i])
#define IK_OUT(i) (*(volatile uint8_t *)ik_out_addr[i])
#else
#include <stdio.h>
#include <stdlib.h>
static volatile uint8_t ik_in[8];
static uint8_t ik_out[8];
#define IK_IN(i)  (ik_in[i])
#define IK_OUT(i) (ik_out[i])
#endif
/* Exact-width two's-complement helpers: every operation is computed in a
 * 32-bit unsigned intermediate and wrapped to its width, so no C integer
 * promotion or signed overflow can make the oracle undefined. */
#define W8(x)  ((uint8_t)(uint32_t)(x))
#define W16(x) ((uint16_t)(uint32_t)(x))
static inline int32_t ik_sx8(uint32_t v)  { v &= 0xFF;   return (v & 0x80)   ? (int32_t)v - 0x100   : (int32_t)v; }
static inline int32_t ik_sx16(uint32_t v) { v &= 0xFFFF; return (v & 0x8000) ? (int32_t)v - 0x10000 : (int32_t)v; }
static inline uint32_t ik_div(uint32_t a, uint32_t b, int w, int s) {
    if (s) { int32_t x = w == 8 ? ik_sx8(a) : ik_sx16(a), y = w == 8 ? ik_sx8(b) : ik_sx16(b); return (uint32_t)(x / y); }
    return (a & (w == 8 ? 0xFFu : 0xFFFFu)) / (b & (w == 8 ? 0xFFu : 0xFFFFu));
}
static inline uint32_t ik_rem(uint32_t a, uint32_t b, int w, int s) {
    if (s) { int32_t x = w == 8 ? ik_sx8(a) : ik_sx16(a), y = w == 8 ? ik_sx8(b) : ik_sx16(b); return (uint32_t)(x % y); }
    return (a & (w == 8 ? 0xFFu : 0xFFFFu)) % (b & (w == 8 ? 0xFFu : 0xFFFFu));
}
static inline int ik_lt(uint32_t a, uint32_t b, int w, int s) {
    if (s) return (w == 8 ? ik_sx8(a) < ik_sx8(b) : ik_sx16(a) < ik_sx16(b));
    return (a & (w == 8 ? 0xFFu : 0xFFFFu)) < (b & (w == 8 ? 0xFFu : 0xFFFFu));
}
static inline int ik_eq(uint32_t a, uint32_t b, int w) {
    return (a & (w == 8 ? 0xFFu : 0xFFFFu)) == (b & (w == 8 ? 0xFFu : 0xFFFFu));
}
'''


class CLower:
    """Lowers one function body to three-address C, mirroring the evaluation
    order of the language exactly."""

    def __init__(self, model: Model, prog: Program, func: Func, bool_normalize: bool):
        self.m = model
        self.prog = prog
        self.func = func
        self.lines: List[str] = []
        self.ind = 1
        self.ntmp = 0
        self.bool_normalize = bool_normalize

    # -- helpers ------------------------------------------------------------
    def emit(self, s: str):
        self.lines.append('    ' * self.ind + s)

    def tmp(self, t: T, code: str) -> str:
        self.ntmp += 1
        n = f't{self.ntmp}'
        self.emit(f'{ctype(t)} {n} = {code};')
        return n

    @staticmethod
    def wrap(t: T, code: str) -> str:
        return f'({ctype(t)})W{t.w}({code})'

    def coerce(self, v: str, vt: T, t: T) -> Tuple[str, T]:
        """Width cast: sign-extends a signed narrow source, zero-extends an
        unsigned one, truncates a wide one. Same width: no change. Conversion
        to bool is a truth test (nonzero -> 1)."""
        if t.k == 'bool' and vt.k != 'bool':
            return self.tmp(BOOL, f'(uint8_t)(W{vt.w}({v}) != 0)'), BOOL
        if vt.w == t.w:
            return v, vt
        if vt.w == 8:
            if vt.s:
                return self.tmp(t, f'({ctype(t)})W16(ik_sx8({v}))'), t
            return self.tmp(t, f'({ctype(t)})W8({v})'), t
        return self.tmp(t, f'({ctype(t)})W8({v})'), t

    def retype(self, v: str, vt: T, t: T) -> Tuple[str, T]:
        """Same-width reinterpretation into the signedness of a location."""
        if vt == t or vt.k != 'int' or t.k != 'int' or vt.w != t.w:
            return v, vt
        return self.tmp(t, self.wrap(t, v)), t

    def to_bool_store(self, v: str, vt: T, t: T) -> Tuple[str, T]:
        if t.k == 'bool' and self.bool_normalize and vt.k != 'bool':
            return self.tmp(BOOL, f'(uint8_t)(W{vt.w}({v}) != 0)'), BOOL
        return v, vt

    # -- expressions --------------------------------------------------------
    def lit(self, e: Lit, t: T) -> str:
        if not literal_fits(e.v, t):
            raise LiteralDoesNotFit(e, t)
        return self.tmp(t, self.wrap(t, e.v)) if t.k == 'int' else self.tmp(t, f'(uint8_t){mask(e.v, 8)}')

    def var_name(self, v: Var) -> str:
        return 'v_' + v.name

    def expr(self, e: Expr, expected: Optional[T]) -> Tuple[str, T]:
        m = self.m
        if isinstance(e, Lit):
            t = m.ty(e, expected)
            if t.k == 'ptr':
                return self.tmp(U16, f'(uint16_t){mask(e.v, 16)}'), U16
            return self.lit(e, t), t
        if isinstance(e, VarRef):
            v = e.var
            if v.kind == 'scalar':
                return self.tmp(v.ty, self.var_name(v)), v.ty
            raise TypeError('non-scalar variable used as a value: ' + v.name)
        if isinstance(e, Const):
            t = SCALAR_DECLS[e.ty]
            return self.tmp(t, self.wrap(t, mask(e.v, t.w))), t
        if isinstance(e, HwIn):
            return self.tmp(U8, f'IK_IN({e.idx})'), U8
        if isinstance(e, Index):
            i = self.index(e.idx)
            return self.tmp(e.var.ety, f'{self.var_name(e.var)}[{i}]'), e.var.ety
        if isinstance(e, Deref):
            t = SCALAR_DECLS[e.ptr.elem]
            return self.tmp(t, f'*{self.ptr_addr(e)}'), t
        if isinstance(e, Bin) and (e.op in CMP or e.op in ('&&', '||')):
            return self.cond(e), BOOL
        if isinstance(e, Bin):
            t = m.ty(e, expected)
            l, lt = self.expr(e.l, t)
            r, rt = self.expr(e.r, t)
            l, lt = self.coerce(l, lt, t)
            r, rt = self.coerce(r, rt, t)
            return self.binop(e.op, l, r, t), t
        if isinstance(e, Un):
            if e.op == '!':
                return self.cond(e), BOOL
            t = m.ty(e, expected)
            v, vt = self.expr(e.e, t)
            v, vt = self.coerce(v, vt, t)
            if e.op == '-':
                return self.tmp(t, self.wrap(t, f'0u - (uint32_t){v}')), t
            return self.tmp(t, self.wrap(t, f'~(uint32_t){v}')), t
        if isinstance(e, (Call, ICall)):
            v, t = self.call(e, want_value=True)
            return v, t
        raise TypeError(e)

    def binop(self, op: str, l: str, r: str, t: T) -> str:
        a, b = f'(uint32_t){l}', f'(uint32_t){r}'
        s = 1 if t.s else 0
        if op == '+':
            c = f'{a} + {b}'
        elif op == '-':
            c = f'{a} - {b}'
        elif op == '*':
            # Low w bits of the product do not depend on signedness.
            c = f'(uint32_t)W{t.w}({a}) * (uint32_t)W{t.w}({b})'
        elif op == '/':
            c = f'ik_div({a}, {b}, {t.w}, {s})'
        elif op == '%':
            c = f'ik_rem({a}, {b}, {t.w}, {s})'
        elif op == '&':
            c = f'{a} & {b}'
        elif op == '|':
            c = f'{a} | {b}'
        elif op == '^':
            c = f'{a} ^ {b}'
        else:
            raise ValueError(op)
        return self.tmp(t, self.wrap(t, c))

    def index(self, idx: Expr) -> str:
        v, vt = self.expr(idx, U16)
        v, vt = self.coerce(v, vt, U16)
        return f'(uint16_t){v}'

    def ptr_addr(self, d: Deref) -> str:
        p = self.var_name(d.ptr)
        if d.off is None:
            return p
        # `$p + off`: the sum is typed join(ptr, off); the offset is scaled by
        # the element size, so in C it is plain pointer arithmetic.
        t = self.m.ty(Bin('+', VarRef(d.ptr), d.off), PTR)
        o, ot = self.expr(d.off, t)
        o, ot = self.coerce(o, ot, t)
        return f'({p} + (uint16_t){o})'

    def cond(self, e: Expr) -> str:
        """lower_cond: a Bool (0/1) for any expression used as a condition."""
        if isinstance(e, Bin) and e.op in CMP:
            ct = join(self.m.ty(e.l, None), self.m.ty(e.r, None))
            l, lt = self.expr(e.l, ct)
            r, rt = self.expr(e.r, ct)
            l, lt = self.coerce(l, lt, ct)
            r, rt = self.coerce(r, rt, ct)
            s = 1 if ct.s else 0
            a, b = f'(uint32_t){l}', f'(uint32_t){r}'
            c = {
                '==': f'ik_eq({a}, {b}, {ct.w})',
                '!=': f'!ik_eq({a}, {b}, {ct.w})',
                '<': f'ik_lt({a}, {b}, {ct.w}, {s})',
                '>': f'ik_lt({b}, {a}, {ct.w}, {s})',
                '<=': f'!ik_lt({b}, {a}, {ct.w}, {s})',
                '>=': f'!ik_lt({a}, {b}, {ct.w}, {s})',
            }[e.op]
            return self.tmp(BOOL, f'(uint8_t)({c})')
        if isinstance(e, Bin) and e.op in ('&&', '||'):
            l = self.cond(e.l)
            self.ntmp += 1
            res = f't{self.ntmp}'
            self.emit(f'uint8_t {res};')
            self.emit(f'if ({"" if e.op == "&&" else "!"}{l}) {{')
            self.ind += 1
            r = self.cond(e.r)
            self.emit(f'{res} = {r};')
            self.ind -= 1
            self.emit('} else {')
            self.emit(f'    {res} = {0 if e.op == "&&" else 1};')
            self.emit('}')
            return res
        if isinstance(e, Un) and e.op == '!':
            v = self.cond(e.e)
            return self.tmp(BOOL, f'(uint8_t)!{v}')
        t = self.m.ty(e, None)
        v, vt = self.expr(e, t)
        return self.tmp(BOOL, f'(uint8_t)(W{vt.w}({v}) != 0)')

    def fn_cname(self, name: str) -> str:
        return 'f_' + name

    def call(self, e: Expr, want_value: bool) -> Tuple[Optional[str], T]:
        if isinstance(e, Call):
            f = self.m.fn[e.fname]
            ptys = [p for p in f.params]
            args = []
            for p, a in zip(ptys, e.args):
                args.append(self.arg(p, a))
            callee = self.fn_cname(e.fname)
            rt = SCALAR_DECLS[f.ret] if f.ret else None
        else:
            sig = e.var.sig
            if e.idx is not None:
                i = self.index(e.idx)
                callee = self.tmp_fp(sig, f'{self.var_name(e.var)}[{i}]')
            else:
                callee = self.tmp_fp(sig, self.var_name(e.var))
            args = []
            for pt, a in zip(sig.params, e.args):
                args.append(self.arg_ty(pt, a))
            rt = SCALAR_DECLS[sig.ret] if sig.ret else None
        call = f'{callee}({", ".join(args)})'
        if rt is None or not want_value:
            self.emit(call + ';')
            return None, VOID
        return self.tmp(rt, call), rt

    def tmp_fp(self, sig: FnSig, code: str) -> str:
        self.ntmp += 1
        n = f't{self.ntmp}'
        self.emit(f'{sig.cname()} {n} = {code};')
        return n

    def arg(self, p: Var, a: Expr) -> str:
        if p.kind == 'scalar':
            return self.arg_ty(p.elem, a)
        return self.pointer_value(a)

    def arg_ty(self, pty: str, a: Expr) -> str:
        if pty in SCALAR_DECLS:
            t = SCALAR_DECLS[pty]
            v, vt = self.expr(a, t)
            v, vt = self.coerce(v, vt, t)
            v, vt = self.to_bool_store(v, vt, t)
            return v
        return self.pointer_value(a)

    def pointer_value(self, a: Expr) -> str:
        if isinstance(a, AddrOf):
            if a.idx is None:
                if a.var.kind in ('array', 'str'):
                    return f'&{self.var_name(a.var)}[0]'
                return f'&{self.var_name(a.var)}'
            i = self.index(a.idx)
            return f'&{self.var_name(a.var)}[{i}]'
        if isinstance(a, FnAddr):
            return self.fn_cname(a.fname)
        if isinstance(a, VarRef):
            return self.var_name(a.var)
        if isinstance(a, Index):           # element of a function-pointer array
            i = self.index(a.idx)
            return f'{self.var_name(a.var)}[{i}]'
        if isinstance(a, Bin) and a.op == '+' and isinstance(a.l, VarRef) and a.l.var.kind == 'ptr':
            t = self.m.ty(a, PTR)
            o, ot = self.expr(a.r, t)
            o, ot = self.coerce(o, ot, t)
            return f'({self.var_name(a.l.var)} + (uint16_t){o})'
        raise TypeError(a)

    # -- statements ---------------------------------------------------------
    def cdecl(self, v: Var) -> str:
        n = self.var_name(v)
        if v.kind == 'scalar':
            return f'{ctype(v.ty)} {n}'
        if v.kind == 'array':
            q = 'static const ' if v.space == 'flash' else ''
            return f'{q}{ctype(v.ety)} {n}[{v.length}]'
        if v.kind == 'ptr':
            return f'{ctype(SCALAR_DECLS[v.elem])} *{n}'
        if v.kind == 'fnptr':
            return f'{v.sig.cname()} {n}'
        if v.kind == 'fnarr':
            return f'{v.sig.cname()} {n}[{v.length}]'
        if v.kind == 'str':
            return f'uint8_t {n}[{len(v.text) + 1}]'
        raise ValueError(v.kind)

    def store_value(self, e: Expr, t: T) -> str:
        v, vt = self.expr(e, t)
        v, vt = self.coerce(v, vt, t)
        v, vt = self.to_bool_store(v, vt, t)
        v, vt = self.retype(v, vt, t)
        return v

    def stmt(self, s: Stmt):
        if isinstance(s, Decl) and s.var.space == 'eeprom':
            # EEPROM variables have static storage: the initialiser is the
            # programmed image, and the value persists across executions of
            # the declaration (a C `static` local).
            self.emit(c_global(s))
            return
        if isinstance(s, Decl):
            v = s.var
            n = self.var_name(v)
            if v.kind == 'scalar':
                val = self.store_value(s.init, v.ty)
                self.emit(f'{self.cdecl(v)} = {val};')
            elif v.kind == 'array':
                if v.space == 'flash':
                    self.lit(s.init, v.ety)
                    vals = ', '.join(str(mask(s.init.v, v.ety.w)) for _ in range(v.length))
                    self.emit(f'{self.cdecl(v)} = {{ {vals} }};')
                else:
                    val = self.store_value(s.init, v.ety)
                    self.emit(f'{self.cdecl(v)};')
                    self.emit(f'for (uint16_t k = 0; k < {v.length}; k++) {n}[k] = {val};')
            elif v.kind in ('ptr', 'fnptr'):
                self.emit(f'{self.cdecl(v)} = {self.pointer_value(s.init)};')
            elif v.kind == 'fnarr':
                val = self.pointer_value(s.init)
                self.emit(f'{self.cdecl(v)};')
                self.emit(f'for (uint16_t k = 0; k < {v.length}; k++) {n}[k] = {val};')
            elif v.kind == 'str':
                bs = ', '.join(str(ord(c)) for c in v.text)
                self.emit(f'{self.cdecl(v)} = {{ {bs}{", " if bs else ""}0 }};')
            return
        if isinstance(s, Assign):
            self.assign(s)
            return
        if isinstance(s, If):
            c = self.cond(s.cond)
            self.emit(f'if ({c}) {{')
            self.block(s.then)
            if s.els is not None:
                self.emit('} else {')
                self.block(s.els)
            self.emit('}')
            return
        if isinstance(s, Switch):
            st = self.m.ty(s.subj, None)
            subj, sv = self.expr(s.subj, st)
            depth = 0
            for ce, body in s.cases:
                cv, ct = self.expr(ce, st)
                cv, ct = self.coerce(cv, ct, st)
                self.emit(f'if (ik_eq((uint32_t){subj}, (uint32_t){cv}, {sv.w if sv.k != "void" else 8})) {{')
                self.block(body)
                self.emit('} else {')
                self.ind += 1
                depth += 1
            if s.default is not None:
                self.block_inline(s.default)
            for _ in range(depth):
                self.ind -= 1
                self.emit('}')
            return
        if isinstance(s, Range):
            lo, lt = self.expr(s.lo, U16)
            lo, lt = self.coerce(lo, lt, U16)
            hi, ht = self.expr(s.hi, U16)
            hi, ht = self.coerce(hi, ht, U16)
            n = self.var_name(s.var)
            self.emit(f'for (uint16_t {n} = {lo}; {n} < {hi}; {n} = W16((uint32_t){n} + 1)) {{')
            self.block(s.body)
            self.emit('}')
            return
        if isinstance(s, Forever):
            if s.final:
                self.emit('return;')
                return
            self.emit('for (;;) {')
            self.block(s.body)
            self.emit('}')
            return
        if isinstance(s, Return):
            if s.e is None:
                if self.func.ret:
                    # ret_ty_default: a bare return yields 0
                    self.emit('return 0;')
                else:
                    self.emit('return;')
                return
            rt = SCALAR_DECLS[self.func.ret]
            v, vt = self.expr(s.e, rt)
            v, vt = self.coerce(v, vt, rt)
            v, vt = self.to_bool_store(v, vt, rt)
            self.emit(f'return {v};')
            return
        if isinstance(s, ExprStmt):
            if isinstance(s.e, (Call, ICall)):
                self.call(s.e, want_value=False)
            else:
                self.expr(s.e, None)
            return
        if isinstance(s, Intrinsic):
            return
        raise TypeError(s)

    def assign(self, s: Assign):
        tgt = s.target
        tt = self.m.ty(tgt, None) if not isinstance(tgt, HwOut) else U8
        if isinstance(tgt, VarRef) and tgt.var.kind in ('ptr', 'fnptr'):
            self.emit(f'{self.var_name(tgt.var)} = {self.pointer_value(s.e)};')
            return
        if isinstance(tgt, Index) and tgt.var.kind == 'fnarr':
            val = self.pointer_value(s.e)
            i = self.index(tgt.idx)
            self.emit(f'{self.var_name(tgt.var)}[{i}] = {val};')
            return
        if s.op == '->':
            val = self.store_value(s.e, tt)
        else:
            cur, ct = self.load_target(tgt, tt)
            cur, ct = self.coerce(cur, ct, tt)
            e, et = self.expr(s.e, tt)
            e, et = self.coerce(e, et, tt)
            op = s.op[2:]
            ot = tt if tt.k == 'int' else U8
            val = self.binop(op, cur, e, ot)
            val, _ = self.coerce(val, ot, tt)
        self.store_target(tgt, val)

    def load_target(self, tgt: Expr, tt: T) -> Tuple[str, T]:
        return self.expr(tgt, tt) if not isinstance(tgt, HwOut) else (self.tmp(U8, f'IK_OUT({tgt.idx})'), U8)

    def store_target(self, tgt: Expr, val: str):
        if isinstance(tgt, VarRef):
            self.emit(f'{self.var_name(tgt.var)} = {val};')
        elif isinstance(tgt, HwOut):
            self.emit(f'IK_OUT({tgt.idx}) = {val};')
        elif isinstance(tgt, Index):
            i = self.index(tgt.idx)
            self.emit(f'{self.var_name(tgt.var)}[{i}] = {val};')
        elif isinstance(tgt, Deref):
            self.emit(f'*{self.ptr_addr(tgt)} = {val};')
        else:
            raise TypeError(tgt)

    def block(self, stmts: List[Stmt]):
        self.ind += 1
        self.emit('{')
        self.ind += 1
        for s in stmts:
            self.stmt(s)
        self.ind -= 1
        self.emit('}')
        self.ind -= 1

    def block_inline(self, stmts: List[Stmt]):
        self.emit('{')
        self.ind += 1
        for s in stmts:
            self.stmt(s)
        self.ind -= 1
        self.emit('}')


def c_signature(f: Func) -> str:
    def pdecl(v: Var):
        n = 'v_' + v.name
        if v.kind == 'scalar':
            return f'{ctype(v.ty)} {n}'
        if v.kind == 'ptr':
            return f'{ctype(SCALAR_DECLS[v.elem])} *{n}'
        if v.kind == 'fnptr':
            return f'{v.sig.cname()} {n}'
        raise ValueError(v.kind)
    ret = ctype(SCALAR_DECLS[f.ret]) if f.ret else 'void'
    ps = ', '.join(pdecl(v) for v in f.params) or 'void'
    return f'{ret} f_{f.name}({ps})'


def c_program(p: Program, bool_normalize: bool = True) -> str:
    """The C oracle for `p`. Raises LiteralDoesNotFit if the ik program would
    be rejected for a literal that does not fit its context."""
    m = Model(p)
    out = [C_PRELUDE]
    out.append('#ifdef __AVR__')
    out.append('static const uint16_t ik_in_addr[] = {' + ', '.join(hex(a) for a in p.io_in) + '};')
    out.append('static const uint16_t ik_out_addr[] = {' + ', '.join(hex(a) for a in p.io_out) + '};')
    out.append('#endif')
    sigs = {}
    for f in p.funcs:
        for v in f.params:
            if v.sig:
                sigs[v.sig.cname()] = v.sig
        walk_sigs(f.body, sigs)
    for name, sig in sorted(sigs.items()):
        ret = ctype(SCALAR_DECLS[sig.ret]) if sig.ret else 'void'
        ps = ', '.join(ctype(SCALAR_DECLS[t]) for t in sig.params) or 'void'
        out.append(f'typedef {ret} (*{name})({ps});')
    for d in p.globals:
        out.append(c_global(d))
    for f in p.funcs:
        if f.isr:
            out.append(f'void f_{f.name}(void);')
        else:
            out.append(c_signature(f) + ';')
    for f in p.funcs:
        lw = CLower(m, p, f, bool_normalize)
        for s in f.body:
            lw.stmt(s)
        if f.isr:
            out.append(f'void f_{f.name}(void) {{')
        else:
            out.append(c_signature(f) + ' {')
        out += lw.lines
        if f.ret:
            out.append('    return 0;')
        out.append('}')
    out.append('#ifdef __AVR__')
    out.append('int main(void) { f_main(); return 0; }')
    out.append('#else')
    out.append('int main(int argc, char **argv) {')
    out.append('    for (int i = 1; i < argc && i <= 8; i++) ik_in[i - 1] = (uint8_t)strtoul(argv[i], 0, 0);')
    out.append('    f_main();')
    out.append('    for (int i = 0; i < %d; i++) printf("%%02X", ik_out[i]);' % len(p.io_out))
    out.append('    printf("\\n");')
    out.append('    return 0;')
    out.append('}')
    out.append('#endif')
    return '\n'.join(out) + '\n'


def const_of(e: Expr) -> int:
    """Value of a file-scope initialiser: a literal or a negated literal."""
    if isinstance(e, Lit):
        return e.v
    if isinstance(e, Un) and e.op == '-':
        return -const_of(e.e)
    raise ValueError(e)


def c_global(d: 'Decl') -> str:
    """A file-scope variable in the C oracle: static storage, constant
    initialiser (every element of an array gets the same value)."""
    v = d.var
    t = v.ety
    val = const_of(d.init)
    if not literal_fits(val, t):
        raise LiteralDoesNotFit(d.init, t)
    c = f'({ctype(t)})({val})' if t.s else f'({ctype(t)}){mask(val, t.w)}'
    q = 'static const ' if (v.space == 'flash' or not v.mutable) else 'static '
    if v.kind == 'array':
        return f'{q}{ctype(t)} v_{v.name}[{v.length}] = {{ {", ".join([c] * v.length)} }};'
    return f'{q}{ctype(t)} v_{v.name} = {c};'


def walk_sigs(stmts, sigs):
    for s in stmts:
        if isinstance(s, Decl) and s.var.sig:
            sigs[s.var.sig.cname()] = s.var.sig
        for b in sub_blocks(s):
            walk_sigs(b, sigs)


def sub_blocks(s: Stmt):
    if isinstance(s, If):
        yield s.then
        if s.els is not None:
            yield s.els
    elif isinstance(s, Switch):
        for _, b in s.cases:
            yield b
        if s.default is not None:
            yield s.default
    elif isinstance(s, (Range, Forever)):
        yield s.body
