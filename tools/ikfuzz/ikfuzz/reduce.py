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
"""Automatic test-case reduction.

Two reducers are provided.

``reduce_program`` works on the generator's syntax tree, in the style of
Perses / C-Reduce's hierarchical passes: it deletes functions, deletes runs of
statements (ddmin with halving chunk sizes), splices compound statements into
their parent block, hoists sub-expressions over their parents and replaces
expressions and literals by small constants, iterating to a fixpoint. Because
every candidate is re-rendered through the same semantic model, the reduced
program is still undefined-behaviour free and still has an exact C oracle --
the classic problem of reducers introducing UB does not arise.

``reduce_text`` is a language-agnostic line/brace-aware reducer for arbitrary
ik sources (for example a crash found by hand), driven by any predicate.
"""

import copy
from typing import Callable, List

from .model import (Bin, Call, Decl, Expr, Forever, ICall, If, Index, Lit, Program, Range,
                    Return, Stmt, Switch, Un, VarRef, Deref, AddrOf, FnAddr, HwIn, Const)

# -- generic paths into the tree ----------------------------------------------

def get(root, path):
    o = root
    for kind, k in path:
        o = getattr(o, k) if kind == 'a' else o[k]
    return o


def put(root, path, value):
    parent = get(root, path[:-1])
    kind, k = path[-1]
    if kind == 'a':
        setattr(parent, k, value)
    else:
        parent[k] = value


def stmt_lists(prog: Program):
    """Paths of every statement list in the program."""
    out = []

    def walk(lst, path):
        out.append(path)
        for i, s in enumerate(lst):
            p = path + [('i', i)]
            if isinstance(s, If):
                walk(s.then, p + [('a', 'then')])
                if s.els is not None:
                    walk(s.els, p + [('a', 'els')])
            elif isinstance(s, Switch):
                for j, (_, b) in enumerate(s.cases):
                    walk(b, p + [('a', 'cases'), ('i', j), ('i', 1)])
                if s.default is not None:
                    walk(s.default, p + [('a', 'default')])
            elif isinstance(s, (Range, Forever)):
                walk(s.body, p + [('a', 'body')])
    for fi, f in enumerate(prog.funcs):
        walk(f.body, [('a', 'funcs'), ('i', fi), ('a', 'body')])
    return out


EXPR_FIELDS = {
    'Decl': ['init'], 'Assign': ['e', 'target'], 'If': ['cond'], 'Switch': ['subj'],
    'Range': ['lo', 'hi'], 'Return': ['e'], 'ExprStmt': ['e'],
    'Bin': ['l', 'r'], 'Un': ['e'], 'Index': ['idx'], 'Deref': ['off'], 'AddrOf': ['idx'],
    'Call': ['args'], 'ICall': ['args', 'idx'],
}


def expr_slots(prog: Program):
    """Paths of every expression position (pre-order, outermost first)."""
    out = []

    def walk_expr(e, path):
        if e is None:
            return
        out.append(path)
        for f in EXPR_FIELDS.get(type(e).__name__, []):
            v = getattr(e, f)
            if isinstance(v, list):
                for i, a in enumerate(v):
                    walk_expr(a, path + [('a', f), ('i', i)])
            elif isinstance(v, Expr):
                walk_expr(v, path + [('a', f)])

    for lp in stmt_lists(prog):
        lst = get(prog, lp)
        for i, s in enumerate(lst):
            sp = lp + [('i', i)]
            for f in EXPR_FIELDS.get(type(s).__name__, []):
                v = getattr(s, f)
                if f == 'target':
                    # only the index inside an element target is reducible
                    if isinstance(v, (Index, Deref)):
                        walk_expr(getattr(v, 'idx' if isinstance(v, Index) else 'off'),
                                  sp + [('a', f), ('a', 'idx' if isinstance(v, Index) else 'off')])
                    continue
                if isinstance(v, Expr):
                    walk_expr(v, sp + [('a', f)])
            if isinstance(s, Switch):
                for j, (ce, _) in enumerate(s.cases):
                    walk_expr(ce, sp + [('a', 'cases'), ('i', j), ('i', 0)])
    return out


# -- candidates ---------------------------------------------------------------

def protected(s) -> bool:
    """The result publication at the end of @main is never deleted."""
    from .model import Assign, HwOut
    return (isinstance(s, Forever) and s.final) or (isinstance(s, Assign) and isinstance(s.target, HwOut))


def _drop_function(prog: Program, name: str):
    """Copy of `prog` without function `name`: every direct call to it becomes the
    constant 1 and call statements are deleted. None if its address is taken (a
    function-pointer value cannot be replaced by a constant)."""
    from .model import ExprStmt
    p = copy.deepcopy(prog)
    for ep in expr_slots(p):
        e = get(p, ep)
        if isinstance(e, FnAddr) and e.fname == name:
            return None
    # Statements first (deleting shifts the expression paths), outermost lists last.
    for lp in reversed(stmt_lists(p)):
        lst = get(p, lp)
        lst[:] = [s for s in lst
                  if not (isinstance(s, ExprStmt) and isinstance(s.e, Call) and s.e.fname == name)]
    changed = True
    while changed:
        changed = False
        for ep in expr_slots(p):
            e = get(p, ep)
            if isinstance(e, Call) and e.fname == name:
                put(p, ep, Lit(1))
                changed = True
                break
    p.funcs = [f for f in p.funcs if f.name != name]
    return p


def candidates(prog: Program):
    """Yield (description, mutated deep copy) candidates, coarse to fine."""
    # 0a. delete a whole function together with its call sites
    for f in prog.funcs:
        if f.name == 'main' or f.isr:
            continue
        p = _drop_function(prog, f.name)
        if p is not None:
            yield f'drop fn {f.name}', p
    # 0b. coarse ddmin of @main's body (halves and quarters only)
    for fi, f in enumerate(prog.funcs):
        if f.name != 'main':
            continue
        n = len(f.body)
        for chunk in (n // 2, n // 4):
            if chunk < 2:
                continue
            for start in range(0, n, chunk):
                if any(protected(x) for x in f.body[start:start + chunk]):
                    continue
                p = copy.deepcopy(prog)
                del p.funcs[fi].body[start:start + chunk]
                yield f'del main stmts {start}+{chunk}', p
    # 0c. replace calls by a constant (so the callee can then be deleted)
    for ep in expr_slots(prog):
        e = get(prog, ep)
        if isinstance(e, (Call, ICall)):
            p = copy.deepcopy(prog)
            put(p, ep, Lit(1))
            yield 'call->1', p
    for lp in stmt_lists(prog):
        for i, s in enumerate(get(prog, lp)):
            from .model import ExprStmt
            if isinstance(s, ExprStmt) and isinstance(s.e, (Call, ICall)):
                p = copy.deepcopy(prog)
                del get(p, lp)[i]
                yield 'del call stmt', p
    # 1. delete whole functions
    for i, f in enumerate(prog.funcs):
        if f.name == 'main':
            continue
        p = copy.deepcopy(prog)
        del p.funcs[i]
        yield f'del fn {f.name}', p
    # 2. ddmin over each statement list
    for lp in stmt_lists(prog):
        lst = get(prog, lp)
        n = len(lst)
        chunk = n
        while chunk >= 1:
            for start in range(0, n, chunk):
                if any(protected(x) for x in lst[start:start + chunk]):
                    continue
                p = copy.deepcopy(prog)
                l2 = get(p, lp)
                del l2[start:start + chunk]
                yield f'del stmts {start}+{chunk}', p
            chunk //= 2
    # 3. splice compound statements into their block
    for lp in stmt_lists(prog):
        lst = get(prog, lp)
        for i, s in enumerate(lst):
            bodies = []
            if isinstance(s, If):
                bodies = [s.then] + ([s.els] if s.els is not None else [])
            elif isinstance(s, Switch):
                bodies = [b for _, b in s.cases] + ([s.default] if s.default is not None else [])
            elif isinstance(s, Forever) and not s.final:
                bodies = [s.body]
            for bi in range(len(bodies)):
                p = copy.deepcopy(prog)
                l2 = get(p, lp)
                s2 = l2[i]
                if isinstance(s2, If):
                    b = [s2.then, s2.els][bi]
                elif isinstance(s2, Switch):
                    b = ([bb for _, bb in s2.cases] + ([s2.default] if s2.default is not None else []))[bi]
                else:
                    b = s2.body
                l2[i:i + 1] = b
                yield f'splice {type(s).__name__}', p
            if isinstance(s, If) and s.els is not None:
                p = copy.deepcopy(prog)
                get(p, lp)[i].els = None
                yield 'drop else', p
            if isinstance(s, Switch):
                for j in range(len(s.cases)):
                    p = copy.deepcopy(prog)
                    del get(p, lp)[i].cases[j]
                    yield 'drop case', p
                if s.default is not None:
                    p = copy.deepcopy(prog)
                    get(p, lp)[i].default = None
                    yield 'drop default', p
            if isinstance(s, Range) and not (isinstance(s.hi, Lit) and isinstance(s.lo, Lit)
                                             and s.hi.v - s.lo.v <= 1):
                p = copy.deepcopy(prog)
                s2 = get(p, lp)[i]
                s2.lo, s2.hi = Lit(0), Lit(1)
                yield 'loop once', p
    # 4. expressions: hoist children, then constants
    for ep in expr_slots(prog):
        e = get(prog, ep)
        subs = []
        if isinstance(e, Bin):
            subs = ['l', 'r']
        elif isinstance(e, Un):
            subs = ['e']
        for f in subs:
            p = copy.deepcopy(prog)
            put(p, ep, getattr(get(p, ep), f))
            yield f'hoist {f}', p
        if isinstance(e, (Call, ICall)):
            for j in range(len(e.args)):
                p = copy.deepcopy(prog)
                put(p, ep, get(p, ep).args[j])
                yield 'call->arg', p
        if not isinstance(e, (Lit, AddrOf, FnAddr)) and not (isinstance(e, VarRef) and e.var.kind != 'scalar'):
            for k in (0, 1):
                p = copy.deepcopy(prog)
                lit = Lit(k)
                lit.nz = True
                put(p, ep, lit)
                yield f'expr->{k}', p
        if isinstance(e, Lit) and e.v not in (0, 1):
            for k in (0, 1, e.v // 2):
                if k == e.v or (k == 0 and getattr(e, 'nz', False)):
                    continue
                p = copy.deepcopy(prog)
                l = get(p, ep)
                l.v = k
                l.style = 'dec'
                yield f'lit {e.v}->{k}', p


def size(prog: Program) -> int:
    from .model import ik_program
    return len(ik_program(prog))


def _safe(interesting, cand):
    try:
        return bool(interesting(cand))
    except Exception:
        return False


def reduce_program(prog: Program, interesting: Callable[[Program], bool], log=print,
                   jobs: int = 1) -> Program:
    """Greedy fixpoint reduction: accept the first candidate (in pass order)
    that stays interesting and is strictly smaller. Candidates are evaluated
    `jobs` at a time in parallel threads (each predicate runs subprocesses)."""
    from concurrent.futures import ThreadPoolExecutor
    cur = prog
    cur_size = size(cur)
    changed = True
    rounds = 0
    # Like C-Reduce, a pass resumes where the last accepted change was made
    # instead of starting over; a full sweep with no change ends the run.
    resume = 0
    with ThreadPoolExecutor(max_workers=jobs) as ex:
        while changed or resume:
            if not changed:
                resume = 0          # one more full sweep from the beginning
            changed = False
            rounds += 1
            batch = []
            gen = candidates(cur)
            pos = 0
            while True:
                for desc, cand in gen:
                    pos += 1
                    if pos <= resume:
                        continue
                    try:
                        cs = size(cand)
                    except Exception:
                        continue
                    if cs < cur_size:
                        batch.append((pos, desc, cand, cs))
                    if len(batch) >= jobs:
                        break
                if not batch:
                    break
                res = list(ex.map(lambda b: _safe(interesting, b[2]), batch))
                hit = next((b for b, r in zip(batch, res) if r), None)
                batch = []
                if hit:
                    p, desc, cand, cs = hit
                    log(f'  round {rounds}: {desc}: {cur_size} -> {cs} bytes', flush=True)
                    cur, cur_size = cand, cs
                    changed = True
                    resume = max(0, p - 1)
                    break
            if not changed and resume == 0:
                break
    return cur


# -- text reducer ------------------------------------------------------------

def reduce_text(src: str, interesting: Callable[[str], bool], log=print) -> str:
    """Line-based ddmin that also tries deleting balanced `{ ... }` regions."""
    lines = src.split('\n')

    def ok(ls):
        try:
            return interesting('\n'.join(ls))
        except Exception:
            return False

    changed = True
    while changed:
        changed = False
        # balanced regions first (whole blocks / functions)
        i = 0
        while i < len(lines):
            if lines[i].rstrip().endswith('{'):
                depth, j = 0, i
                while j < len(lines):
                    depth += lines[j].count('{') - lines[j].count('}')
                    if depth <= 0:
                        break
                    j += 1
                if j < len(lines):
                    cand = lines[:i] + lines[j + 1:]
                    if ok(cand):
                        log(f'  drop block {i}..{j}')
                        lines = cand
                        changed = True
                        continue
            i += 1
        chunk = len(lines) // 2
        while chunk >= 1:
            start = 0
            while start < len(lines):
                cand = lines[:start] + lines[start + chunk:]
                if ok(cand):
                    log(f'  drop lines {start}+{chunk}')
                    lines = cand
                    changed = True
                else:
                    start += chunk
            chunk //= 2
    return '\n'.join(lines)
