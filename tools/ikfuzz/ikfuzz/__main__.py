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
"""ikfuzz command line.

  python3 -m ikfuzz gen SEED [--mcu M] [--size N]        print the ik program and its C oracle
  python3 -m ikfuzz check SEED [--mcu M] [--avr-gcc]     run one case differentially
  python3 -m ikfuzz campaign START COUNT [--mcu M,...] [-j N] [--out DIR]
  python3 -m ikfuzz reduce SEED [--mcu M] [--size N]     minimise a failing case
  python3 -m ikfuzz reduce-text FILE PREDICATE           minimise an .ik file while a shell predicate holds
  python3 -m ikfuzz exhaustive [--mcu M]                 every operator on every 8-bit operand pair
  python3 -m ikfuzz lockstep START COUNT [--mcu M,...]    ik8bvm vs simavr, instruction by instruction
  python3 -m ikfuzz emi START COUNT [--variants K]        equivalence-modulo-inputs variants
  python3 -m ikfuzz stdcheck [--case NAME,...] [-j N]     std/ against C, every optimization level
"""

import argparse
import json
import multiprocessing as mp
import os
import re
import sys
import time

from .gen import Gen, IO_MAP
from .run import finalize, run_case, LEVELS


def build(seed, mcu, size, normalize=True):
    prog = Gen(seed, mcu, size).program()
    ik, c = finalize(prog, normalize)
    return prog, ik, c


def one(args):
    seed, mcu, size, avr_gcc, out_dir = args
    t0 = time.time()
    try:
        prog, ik, c = build(seed, mcu, size)
    except Exception as ex:  # generator bug: report, never hide
        return dict(seed=seed, mcu=mcu, kind='generator_error', detail=repr(ex)[:500])
    o = run_case(prog, ik, c, use_avr_gcc=avr_gcc)
    res = dict(seed=seed, mcu=mcu, size=size, kind=o.kind, detail=o.detail[:2000],
               expected=o.expected, results=o.results, secs=round(time.time() - t0, 2))
    if o.kind not in ('ok',) and out_dir:
        d = os.path.join(out_dir, f'{mcu}-{seed}')
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, 'case.ik'), 'w') as f:
            f.write(ik)
        with open(os.path.join(d, 'oracle.c'), 'w') as f:
            f.write(c)
        with open(os.path.join(d, 'result.json'), 'w') as f:
            json.dump(res, f, indent=1)
    return res


def main(argv=None):
    ap = argparse.ArgumentParser(prog='ikfuzz')
    sub = ap.add_subparsers(dest='cmd', required=True)
    g = sub.add_parser('gen')
    g.add_argument('seed', type=int)
    g.add_argument('--mcu', default='atmega328p')
    g.add_argument('--size', type=int, default=2)
    g.add_argument('--c', action='store_true', help='print the C oracle instead')
    c = sub.add_parser('check')
    c.add_argument('seed', type=int)
    c.add_argument('--mcu', default='atmega328p')
    c.add_argument('--size', type=int, default=2)
    c.add_argument('--avr-gcc', action='store_true')
    c.add_argument('--keep', default=None)
    k = sub.add_parser('campaign')
    k.add_argument('start', type=int)
    k.add_argument('count', type=int)
    k.add_argument('--mcu', default='atmega328p')
    k.add_argument('--size', type=int, default=2)
    k.add_argument('-j', type=int, default=os.cpu_count())
    k.add_argument('--out', default='ikfuzz-out')
    k.add_argument('--avr-gcc-every', type=int, default=0,
                   help='also run the avr-gcc oracle on every Nth case')
    rd = sub.add_parser('reduce')
    rd.add_argument('seed', type=int)
    rd.add_argument('--mcu', default='atmega328p')
    rd.add_argument('--size', type=int, default=2)
    rd.add_argument('--out', default='ikfuzz-reduced')
    rd.add_argument('-j', type=int, default=os.cpu_count())
    rt = sub.add_parser('reduce-text', help='reduce an ik file while a shell predicate holds')
    rt.add_argument('file')
    rt.add_argument('predicate', help='shell command run with $F = candidate file; exit 0 = interesting')
    ex = sub.add_parser('exhaustive', help='every operator on every 8-bit operand pair')
    ex.add_argument('--mcu', default='atmega328p')
    ex.add_argument('-j', type=int, default=os.cpu_count())
    ex.add_argument('--filter', default='')
    ex.add_argument('--out', default='ikfuzz-exhaustive')
    ls = sub.add_parser('lockstep', help='ik8bvm against simavr, state compared after every instruction')
    ls.add_argument('start', type=int)
    ls.add_argument('count', type=int)
    ls.add_argument('--mcu', default='atmega328p,atmega2560,attiny85,attiny13a')
    ls.add_argument('--units', type=int, default=300)
    ls.add_argument('-j', type=int, default=os.cpu_count())
    ls.add_argument('--keep', default=None, help='directory for the images of failing seeds')
    em = sub.add_parser('emi', help='EMI variants of each program must keep its result')
    em.add_argument('start', type=int)
    em.add_argument('count', type=int)
    em.add_argument('--mcu', default='atmega328p')
    em.add_argument('--size', type=int, default=2)
    em.add_argument('--variants', type=int, default=4)
    em.add_argument('-j', type=int, default=os.cpu_count())
    em.add_argument('--out', default='ikfuzz-emi')
    sc = sub.add_parser('stdcheck', help='the standard library against C')
    sc.add_argument('--case', default='')
    sc.add_argument('-j', type=int, default=os.cpu_count())
    a = ap.parse_args(argv)

    if a.cmd == 'stdcheck':
        return do_stdcheck(a)
    if a.cmd == 'emi':
        return do_emi(a)
    if a.cmd == 'lockstep':
        return do_lockstep(a)

    if a.cmd == 'gen':
        prog, ik, c = build(a.seed, a.mcu, a.size)
        print(c if a.c else ik)
        return 0
    if a.cmd == 'check':
        prog, ik, c = build(a.seed, a.mcu, a.size)
        o = run_case(prog, ik, c, use_avr_gcc=a.avr_gcc, keep_dir=a.keep)
        print(json.dumps(dict(kind=o.kind, detail=o.detail, expected=o.expected, results=o.results), indent=1))
        return 0 if o.kind == 'ok' else 1
    if a.cmd == 'campaign':
        mcus = a.mcu.split(',')
        jobs = []
        for i in range(a.count):
            s = a.start + i
            m = mcus[i % len(mcus)]
            ag = a.avr_gcc_every > 0 and i % a.avr_gcc_every == 0
            jobs.append((s, m, a.size, ag, a.out))
        os.makedirs(a.out, exist_ok=True)
        stats = {}
        log = open(os.path.join(a.out, f'log-{a.start}.jsonl'), 'a')
        t0 = time.time()
        with mp.Pool(a.j) as pool:
            for n, r in enumerate(pool.imap_unordered(one, jobs), 1):
                stats[r['kind']] = stats.get(r['kind'], 0) + 1
                log.write(json.dumps(r) + '\n')
                log.flush()
                if r['kind'] not in ('ok', 'timeout'):
                    print(f"[{r['kind']}] {r['mcu']} seed={r['seed']} {r.get('detail', '')[:300]}", flush=True)
                if n % 50 == 0 or n == len(jobs):
                    print(f'{n}/{len(jobs)} {stats} {time.time() - t0:.0f}s', flush=True)
        return 0 if set(stats) <= {'ok', 'timeout'} else 1
    if a.cmd == 'reduce':
        return do_reduce(a)
    if a.cmd == 'exhaustive':
        return do_exhaustive(a)
    if a.cmd == 'reduce-text':
        import subprocess, tempfile
        from .reduce import reduce_text
        src = open(a.file).read()

        def pred(text):
            with tempfile.NamedTemporaryFile('w', suffix='.ik', delete=False) as f:
                f.write(text)
            r = subprocess.run(a.predicate, shell=True, env=dict(os.environ, F=f.name),
                               capture_output=True)
            os.unlink(f.name)
            return r.returncode == 0
        print(reduce_text(src, pred))
        return 0
    return 2


def _ex_one(job):
    from . import run as runmod
    name, prog, out_dir = job
    runmod.LIMIT = 2_000_000_000
    t0 = time.time()
    ik, c = finalize(prog)
    o = run_case(prog, ik, c)
    if o.kind != 'ok':
        d = os.path.join(out_dir, name.replace('/', '_'))
        os.makedirs(d, exist_ok=True)
        open(os.path.join(d, 'case.ik'), 'w').write(ik)
        open(os.path.join(d, 'oracle.c'), 'w').write(c)
    return name, o.kind, o.detail[:300], round(time.time() - t0, 1)


def do_exhaustive(a):
    from .exhaustive import all_cases
    jobs = [(n, p, a.out) for n, p in all_cases(a.mcu) if a.filter in n]
    bad = 0
    with mp.Pool(a.j) as pool:
        for k, (name, kind, detail, secs) in enumerate(pool.imap_unordered(_ex_one, jobs), 1):
            if kind != 'ok':
                bad += 1
                print(f'[{kind}] {name} {detail}', flush=True)
            if k % 20 == 0 or k == len(jobs):
                print(f'{k}/{len(jobs)} failures={bad} (last {name} {secs}s)', flush=True)
    return 1 if bad else 0


def failure_signature(o):
    """What makes a failure 'the same failure' while reducing."""
    if o.kind in ('crash', 'compile_error'):
        msg = o.detail
        lv = msg.split(':', 1)[0]
        line = [l for l in msg.splitlines() if 'panicked' in l or 'Error' in l or 'error' in l]
        key = line[0].split('panicked at')[-1].strip() if line else msg[:80]
        if 'panicked' in msg:
            nxt = msg.splitlines()
            i = next((k for k, l in enumerate(nxt) if 'panicked' in l), 0)
            key = key + ' | ' + (nxt[i + 1] if i + 1 < len(nxt) else '')
        return (o.kind, lv, key)
    if o.kind == 'mismatch':
        return ('mismatch', tuple(sorted(k for k, v in o.results.items() if v != o.expected)))
    return (o.kind,)


def _stdcheck_one(args):
    from .stdcheck import CASES, run_slice
    name, lo, hi = args
    cs = next(c for c in CASES if c.name == name)
    return name, lo, hi, run_slice(cs, lo, hi)


def do_stdcheck(a):
    from .stdcheck import CASES, slices
    want = set(a.case.split(',')) - {''}
    jobs = [(c.name, lo, hi) for c in CASES if not want or c.name in want for lo, hi in slices(c)]
    t0 = time.time()
    summary = {}
    with mp.Pool(a.j) as pool:
        for name, lo, hi, bad in pool.imap_unordered(_stdcheck_one, jobs):
            st = summary.setdefault(name, [0, 0, 0])
            st[0] += 1
            st[1] += hi - lo
            if bad:
                st[2] += 1
                for lv, i, got, exp in bad:
                    print(f'[{name}] points {lo}..{hi} {lv}: byte {i}: ik {got} C {exp}', flush=True)
    for name, (n, pts, nbad) in summary.items():
        print(f'{name:10} {pts:6} points in {n:3} slices x {len(LEVELS)} levels: '
              f'{"OK" if not nbad else f"{nbad} failing slices"}')
    print(f'{time.time() - t0:.0f}s')
    return 1 if any(v[2] for v in summary.values()) else 0


def _emi_one(args):
    from .emi import variant
    seed, mcu, size, k, out_dir = args
    try:
        prog, ik, c = build(seed, mcu, size)
    except Exception as ex:
        return seed, mcu, [('generator_error', repr(ex)[:300])], 0
    base = run_case(prog, ik, c)
    if base.kind != 'ok':
        return seed, mcu, [('base_' + base.kind, base.detail[:300])], 0
    bad, ran = [], 0
    for v in range(k):
        try:
            pv = variant(prog, seed * 1000 + v)
            ikv, cv = finalize(pv)
        except Exception as ex:
            bad.append(('emi_error', f'variant {v}: {ex!r}'[:300]))
            continue
        o = run_case(pv, ikv, cv)
        if o.kind == 'compile_error':
            continue        # the mutation made the program invalid (e.g. resources)
        ran += 1
        if o.expected and o.expected != base.expected:
            bad.append(('emi_oracle_drift', f'variant {v}: oracle {o.expected} != {base.expected}'))
        wrong = {kk: vv for kk, vv in o.results.items() if vv not in (base.expected, 'RESOURCE')}
        if o.kind not in ('ok',) or wrong:
            bad.append((o.kind, f'variant {v}: {wrong or o.detail[:300]}'))
            if out_dir:
                d = os.path.join(out_dir, f'{mcu}-{seed}-v{v}')
                os.makedirs(d, exist_ok=True)
                open(os.path.join(d, 'case.ik'), 'w').write(ikv)
                open(os.path.join(d, 'oracle.c'), 'w').write(cv)
                open(os.path.join(d, 'base.ik'), 'w').write(ik)
    return seed, mcu, bad, ran


def do_emi(a):
    mcus = a.mcu.split(',')
    jobs = [(a.start + i, mcus[i % len(mcus)], a.size, a.variants, a.out) for i in range(a.count)]
    stats = {'variants_run': 0, 'programs': 0, 'failing_programs': 0}
    t0 = time.time()
    with mp.Pool(a.j) as pool:
        for n, (seed, mcu, bad, ran) in enumerate(pool.imap_unordered(_emi_one, jobs), 1):
            stats['programs'] += 1
            stats['variants_run'] += ran
            real = [b for b in bad if not b[0].startswith('base_')]
            if real:
                stats['failing_programs'] += 1
            for kind, det in bad:
                print(f'[{kind}] {mcu} seed={seed} {det}', flush=True)
            if n % 20 == 0 or n == len(jobs):
                print(f'{n}/{len(jobs)} {stats} {time.time() - t0:.0f}s', flush=True)
    return 1 if stats['failing_programs'] else 0


def _lockstep_one(args):
    from .lockstep import run_one
    seed, mcu, units, keep = args
    try:
        return seed, mcu, run_one(seed, mcu, units)
    except Exception as ex:
        return seed, mcu, f'harness error: {ex!r}'


def do_lockstep(a):
    from .lockstep import run_one
    mcus = a.mcu.split(',')
    jobs = [(a.start + i, m, a.units, a.keep) for i in range(a.count) for m in mcus]
    bad = 0
    t0 = time.time()
    with mp.Pool(a.j) as pool:
        for n, (seed, mcu, r) in enumerate(pool.imap_unordered(_lockstep_one, jobs), 1):
            if r:
                bad += 1
                print(f'[diff] {mcu} seed={seed}: {r}', flush=True)
                if a.keep:
                    os.makedirs(a.keep, exist_ok=True)
                    run_one(seed, mcu, a.units, keep=a.keep)
            if n % 200 == 0 or n == len(jobs):
                print(f'{n}/{len(jobs)} programs, {bad} with differences, {time.time() - t0:.0f}s', flush=True)
    return 1 if bad else 0


def do_reduce(a):
    from .reduce import reduce_program
    from .model import ik_program, c_program
    prog, ik, c = build(a.seed, a.mcu, a.size)
    o = run_case(prog, ik, c)
    if o.kind == 'ok':
        print('case passes; nothing to reduce')
        return 1
    sig = failure_signature(o)
    print('failure:', sig)
    levels = LEVELS
    use_sim = False
    if o.kind == 'mismatch':
        bad = [k for k, v in o.results.items() if v != o.expected]
        levels = sorted({k.split('/')[0] for k in bad})[:1]
        use_sim = all(k.endswith('/simavr') for k in bad)
        # keep one failing configuration only, for speed
        want = [k for k in bad if k.startswith(levels[0])][0]
    elif o.kind in ('crash', 'compile_error'):
        levels = [o.detail.split(':', 1)[0]]

    from . import run as runmod
    runmod.FAST_ORACLE = True

    def interesting(p):
        ik2, c2 = finalize(p)
        if o.kind in ('crash', 'compile_error'):
            import tempfile, shutil
            from .run import compile_ik, classify_compile_error, Outcome
            d = tempfile.mkdtemp(prefix='ikred_')
            try:
                hexf, msg = compile_ik(ik2, levels[0], d)
            finally:
                shutil.rmtree(d, ignore_errors=True)
            if hexf is not None:
                return False
            o2 = Outcome(classify_compile_error(msg), f'{levels[0]}: {msg}')
            return failure_signature(o2) == sig
        o2 = run_case(p, ik2, c2, levels=levels, use_simavr=use_sim)
        got = o2.results.get(want, o2.expected)
        if o2.kind != 'mismatch' or got == o2.expected:
            return False
        # Same shape of failure: a wrong value stays a wrong value (not a crash).
        return bool(re.fullmatch('[0-9A-F]+', got)) == bool(re.fullmatch('[0-9A-F]+', o.results[want]))

    red = reduce_program(prog, interesting, jobs=a.j)
    runmod.FAST_ORACLE = False
    ik2, c2 = finalize(red)
    d = os.path.join(a.out, f'{a.mcu}-{a.seed}')
    os.makedirs(d, exist_ok=True)
    open(os.path.join(d, 'reduced.ik'), 'w').write(ik2)
    open(os.path.join(d, 'reduced.c'), 'w').write(c2)
    o3 = run_case(red, ik2, c2)
    open(os.path.join(d, 'result.json'), 'w').write(json.dumps(
        dict(kind=o3.kind, detail=o3.detail, expected=o3.expected, results=o3.results), indent=1))
    print(ik2)
    print(json.dumps(dict(kind=o3.kind, detail=o3.detail[:500], expected=o3.expected, results=o3.results), indent=1))
    return 0


if __name__ == '__main__':
    sys.exit(main())
