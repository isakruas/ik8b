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
"""Equivalence-modulo-inputs (EMI) variants of a generated program.

Following Le, Afshari and Su (PLDI 2014, "Compiler validation via equivalence
modulo inputs") and its live-code successors, every variant of a program P
behaves exactly like P on P's inputs, but is a different program for the
compiler, so it takes different optimization decisions on the code that does
run. Three mutations are used, all keyed on the program's opaque hardware
inputs, which the compiler cannot see through:

* **dead insertion** -- a block guarded by ``%INi == v`` with ``v`` different
  from the input the run uses, holding copies of statements from elsewhere in
  the same function (renamed, and only where every variable they mention is in
  scope). It never runs, but it adds definitions, uses, calls and control flow
  that every analysis has to account for;
* **live wrapping** -- an existing statement wrapped in ``? %INi == input { }``,
  which always runs: the same computation behind an extra branch;
* **dead else** -- a live ``if`` gains or loses an ``else`` that the inputs
  never take (Athena's statement-level insertion in the else arm).

Each variant must produce P's result (and its own C oracle's, which agrees by
construction) at every optimization level.
"""

import copy
import random
from typing import Dict, List, Optional, Set

from .model import (AddrOf, Assign, Bin, Call, Decl, Deref, Expr, ExprStmt, Forever, Func,
                    HwIn, ICall, If, Index, Lit, Program, Range, Return, Switch, Var, VarRef)


def _expr_vars(e, out: Set[int]):
    if e is None or not isinstance(e, Expr):
        return
    for attr in ('var', 'ptr'):
        v = getattr(e, attr, None)
        if isinstance(v, Var):
            out.add(id(v))
    for attr in ('l', 'r', 'e', 'idx', 'off', 'target'):
        _expr_vars(getattr(e, attr, None), out)
    for a in getattr(e, 'args', None) or []:
        _expr_vars(a, out)


def _stmt_vars(s, used: Set[int], declared: Set[int]):
    """Variables a statement (tree) mentions, and those it declares itself."""
    if isinstance(s, Decl):
        declared.add(id(s.var))
        _expr_vars(s.init, used)
    elif isinstance(s, Assign):
        _expr_vars(s.target, used)
        _expr_vars(s.e, used)
    elif isinstance(s, If):
        _expr_vars(s.cond, used)
        for x in s.then + (s.els or []):
            _stmt_vars(x, used, declared)
    elif isinstance(s, Switch):
        _expr_vars(s.subj, used)
        for ce, b in s.cases:
            _expr_vars(ce, used)
            for x in b:
                _stmt_vars(x, used, declared)
        for x in s.default or []:
            _stmt_vars(x, used, declared)
    elif isinstance(s, Range):
        declared.add(id(s.var))
        _expr_vars(s.lo, used)
        _expr_vars(s.hi, used)
        for x in s.body:
            _stmt_vars(x, used, declared)
    elif isinstance(s, Forever):
        for x in s.body:
            _stmt_vars(x, used, declared)
    elif isinstance(s, (Return, ExprStmt)):
        _expr_vars(s.e, used)


def _free_vars(s) -> Set[int]:
    used, declared = set(), set()
    _stmt_vars(s, used, declared)
    return used - declared


def _contains(s, kinds) -> bool:
    if isinstance(s, kinds):
        return True
    for b in _bodies(s):
        if any(_contains(x, kinds) for x in b):
            return True
    return False


def _bodies(s) -> List[List]:
    if isinstance(s, If):
        return [s.then] + ([s.els] if s.els is not None else [])
    if isinstance(s, Switch):
        return [b for _, b in s.cases] + ([s.default] if s.default is not None else [])
    if isinstance(s, (Range, Forever)):
        return [s.body]
    return []


class _Point:
    """An insertion point: a statement list, a position, the visible variables."""

    def __init__(self, lst, pos, visible, fn):
        self.lst, self.pos, self.visible, self.fn = lst, pos, visible, fn


def _walk(fn: Func, points: List[_Point], donors: List):
    def walk(lst, visible: Set[int]):
        vis = set(visible)
        for i, s in enumerate(lst):
            points.append(_Point(lst, i, set(vis), fn))
            if not (isinstance(s, Forever) and s.final):
                donors.append((fn, s))
            # The final halt loop must stay empty: the simulators detect the
            # end of the program as a jump to itself.
            for b in ([] if isinstance(s, Forever) and s.final else _bodies(s)):
                inner = set(vis)
                if isinstance(s, Range):
                    inner.add(id(s.var))
                walk(b, inner)
            if isinstance(s, Decl):
                vis.add(id(s.var))
        points.append(_Point(lst, len(lst), set(vis), fn))
    walk(fn.body, {id(p) for p in fn.params})


def _rename_locals(s, tag: str):
    """After a deep copy, give the variables the copy declares fresh names."""
    seen = set()

    def visit(x):
        if isinstance(x, (Decl, Range)) and id(x.var) not in seen:
            seen.add(id(x.var))
            x.var.name = f'{x.var.name}{tag}'
        for b in _bodies(x):
            for y in b:
                visit(y)
    visit(s)


def _guard(prog: Program, rng: random.Random, live: bool) -> Expr:
    i = rng.randrange(len(prog.inputs))
    v = prog.inputs[i]
    if not live:
        v = (v + rng.randrange(1, 256)) & 0xFF
    return Bin('==', HwIn(i), Lit(v))


def variant(prog: Program, seed: int, n_mut: Optional[int] = None) -> Program:
    """One EMI variant of `prog` (a deep copy; `prog` is untouched)."""
    rng = random.Random(seed)
    p = copy.deepcopy(prog)
    if not p.inputs or not any(True for _ in p.io_in):
        return p
    n_mut = n_mut if n_mut is not None else rng.randint(1, 6)
    uid = 0
    for _ in range(n_mut):
        points: List[_Point] = []
        donors: List = []
        for fn in p.funcs:
            _walk(fn, points, donors)
        if not points:
            break
        kind = rng.choices(['dead', 'live', 'else'], [5, 3, 1])[0]
        pt = rng.choice(points)
        if kind == 'dead':
            # Donors from the same function whose free variables are visible.
            ok = [s for f, s in donors if f is pt.fn and _free_vars(s) <= pt.visible
                  and not (isinstance(s, Return) and pt.fn.name == 'main')]
            if not ok:
                continue
            body = []
            for s in rng.sample(ok, min(len(ok), rng.randint(1, 3))):
                c = copy.deepcopy(s, memo={id(v): v for v in _all_vars(p)
                                           if id(v) in _free_vars(s)})
                uid += 1
                _rename_locals(c, f'_e{uid}')
                body.append(c)
            pt.lst.insert(pt.pos, If(_guard(p, rng, False), body))
        elif kind == 'live':
            if pt.pos >= len(pt.lst):
                continue
            s = pt.lst[pt.pos]
            # A declaration would leave its scope; the final halt loop and the
            # result publication stay where they are.
            if isinstance(s, Decl) or (isinstance(s, Forever) and s.final) or _contains(s, Return):
                continue
            from .model import HwOut
            if isinstance(s, Assign) and isinstance(s.target, HwOut):
                continue
            pt.lst[pt.pos] = If(_guard(p, rng, True), [s])
        else:
            ifs = [pt2 for pt2 in points if pt2.pos < len(pt2.lst) and isinstance(pt2.lst[pt2.pos], If)
                   and pt2.lst[pt2.pos].els is None]
            if not ifs:
                continue
            q = rng.choice(ifs)
            s = q.lst[q.pos]
            # `? c { A }` -> `? c { A } : { ? never { A' } }`: the else arm is
            # live when c is false, but its body is guarded dead.
            ok = [d for f, d in donors if f is q.fn and _free_vars(d) <= q.visible
                  and not isinstance(d, Return)]
            if not ok:
                continue
            d = rng.choice(ok)
            c = copy.deepcopy(d, memo={id(v): v for v in _all_vars(p) if id(v) in _free_vars(d)})
            uid += 1
            _rename_locals(c, f'_e{uid}')
            s.els = [If(_guard(p, rng, False), [c])]
    p.notes = list(p.notes) + [f'emi variant seed={seed}']
    return p


def _all_vars(p: Program) -> List[Var]:
    """Every Var object of the program (parameters, declarations, loop variables)."""
    out: Dict[int, Var] = {}

    def visit_e(e):
        if e is None or not isinstance(e, Expr):
            return
        for attr in ('var', 'ptr'):
            v = getattr(e, attr, None)
            if isinstance(v, Var):
                out[id(v)] = v
        for attr in ('l', 'r', 'e', 'idx', 'off', 'target'):
            visit_e(getattr(e, attr, None))
        for a in getattr(e, 'args', None) or []:
            visit_e(a)

    def visit(s):
        if isinstance(s, (Decl, Range)):
            out[id(s.var)] = s.var
        for attr in ('init', 'target', 'e', 'cond', 'subj', 'lo', 'hi'):
            visit_e(getattr(s, attr, None))
        if isinstance(s, Switch):
            for ce, _ in s.cases:
                visit_e(ce)
        for b in _bodies(s):
            for y in b:
                visit(y)

    for f in p.funcs:
        for v in f.params:
            out[id(v)] = v
        for s in f.body:
            visit(s)
    return list(out.values())
