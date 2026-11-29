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
"""Differential execution of one generated test case.

For one program the harness obtains up to five independent answers and
requires all of them to agree:

1. the C oracle compiled by the host gcc with UBSan and ASan (the reference value);
2. ik8b at every optimisation level, executed on ik8bvm;
3. the same ik8b images executed on simavr (classic cores simavr models);
4. optionally the C oracle compiled by avr-gcc and executed on simavr, which
   cross-checks the oracle and the simulator against each other.
"""

import os
import re
import shutil
import subprocess
import tempfile
from dataclasses import dataclass, field
from typing import Dict, List, Optional

from .model import LiteralDoesNotFit, c_program, ik_program

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ROOT = os.path.dirname(os.path.dirname(HERE))
IK8B = os.environ.get('IK8B', os.path.join(ROOT, 'target', 'release', 'ik8b'))
SIMRUN = os.environ.get('SIMRUN', os.path.join(HERE, 'build', 'simrun'))
SIMAVR_MCUS = {'atmega328p', 'atmega2560', 'attiny85', 'attiny13a'}
LEVELS = ['-O0', '-O1', '-O2', '-O3']
LIMIT = 40_000_000


def ensure_simrun() -> Optional[str]:
    if os.path.exists(SIMRUN):
        return SIMRUN
    src = os.path.join(HERE, 'simrun.c')
    os.makedirs(os.path.dirname(SIMRUN), exist_ok=True)
    r = subprocess.run(['gcc', '-O2', src, '-o', SIMRUN, '-lsimavr', '-lelf'],
                       capture_output=True, text=True)
    return SIMRUN if r.returncode == 0 else None


def finalize(prog, bool_normalize=True, tries=200):
    """Render a program to (ik source, C oracle), repairing literals that would
    not fit the width their context gives them (the generator picks literals
    before the types of their contexts are known)."""
    for _ in range(tries):
        try:
            c = c_program(prog, bool_normalize)
            return ik_program(prog), c
        except LiteralDoesNotFit as ex:
            n = ex.node
            v = n.v & 0x7F
            if getattr(n, 'nz', False) and v == 0:
                v = 1
            n.v = v
            if n.style == 'char' and not (32 <= v < 127):
                n.style = 'dec'
    raise RuntimeError('could not repair literals')


@dataclass
class Outcome:
    kind: str                    # ok | mismatch | crash | compile_error | timeout | oracle_error | skip
    detail: str = ''
    expected: str = ''
    results: Dict[str, str] = field(default_factory=dict)


def sh(cmd, timeout=60, **kw):
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, **kw)
    except subprocess.TimeoutExpired:
        return None


FAST_ORACLE = False   # set by the reducer: skip the sanitizers (structure keeps UB out)


def host_oracle(c_text: str, inputs, d: str) -> (Optional[str], str):
    cf = os.path.join(d, 'oracle.c')
    exe = os.path.join(d, 'oracle')
    with open(cf, 'w') as f:
        f.write(c_text)
    if FAST_ORACLE:
        flags = ['-O0', '-w']
    else:
        # UBSan for arithmetic UB, ASan for out-of-bounds and dangling
        # pointers (UBSan alone does not see a use after scope).
        flags = ['-O1', '-w', '-fsanitize=undefined,address', '-fsanitize-address-use-after-scope',
                 '-fno-sanitize-recover=all']
    r = sh(['gcc', '-std=c11'] + flags + [cf, '-o', exe], timeout=120)
    if r is None or r.returncode != 0:
        return None, 'oracle compile failed: ' + ('' if r is None else r.stderr[-2000:])
    r = sh([exe] + [str(x) for x in inputs], timeout=60)
    if r is None:
        return None, 'oracle timeout'
    if r.returncode != 0:
        return None, 'oracle runtime error: ' + r.stderr[-2000:]
    return r.stdout.strip(), ''


def avr_gcc_oracle(c_text: str, mcu: str, prog, d: str) -> Optional[str]:
    cf = os.path.join(d, 'oracle_avr.c')
    elf = os.path.join(d, 'oracle_avr.elf')
    hx = os.path.join(d, 'oracle_avr.hex')
    with open(cf, 'w') as f:
        f.write(c_text)
    r = sh(['avr-gcc', '-mmcu=' + mcu, '-Os', '-w', cf, '-o', elf], timeout=120)
    if r is None or r.returncode != 0:
        return None
    sh(['avr-objcopy', '-O', 'ihex', '-R', '.eeprom', elf, hx])
    return simavr(hx, mcu, prog)


def pokes(prog):
    out = []
    for a, v in zip(prog.io_in, prog.inputs):
        out += ['--poke', f'0x{a:X}={v}']
    return out


def eep_of(hexf: str) -> Optional[str]:
    """The EEPROM image ik8b writes next to a HEX when the program has EEPROM
    variables."""
    e = hexf[:-4] + '.eep' if hexf.endswith('.hex') else hexf + '.eep'
    return e if os.path.exists(e) else None


def vm(hexf: str, mcu: str, prog) -> str:
    cmd = [IK8B, '--sim-hex', hexf, '--mcu', mcu, '--limit', str(LIMIT)] + pokes(prog)
    if eep_of(hexf):
        cmd += ['--eeprom', eep_of(hexf)]
    for a in prog.io_out:
        cmd += ['--peek', f'0x{a:X}']
    r = sh(cmd, timeout=120)
    if r is None:
        return 'TIMEOUT'
    if 'DID NOT HALT' in r.stdout:
        return 'NOHALT'
    if r.returncode != 0:
        return 'VMERR:' + (r.stderr.strip().splitlines() or [''])[-1][:100]
    mem = re.findall(r'MEM\[0x[0-9A-F]+\] = 0x([0-9A-F]{2})', r.stdout)
    sp = re.search(r'MinSP = (0x[0-9A-F]+)', r.stdout)
    return ''.join(mem) + ('' if not sp else '')


def simavr(hexf: str, mcu: str, prog) -> str:
    sim = ensure_simrun()
    if not sim:
        return 'NOSIM'
    cmd = [sim, hexf, mcu, str(LIMIT)]
    if eep_of(hexf):
        cmd += ['--eep', eep_of(hexf)]
    for a, v in zip(prog.io_in, prog.inputs):
        cmd += ['--poke', f'0x{a:X}={v}']
    for a in prog.io_out:
        cmd += ['--peek', f'0x{a:X}']
    r = sh(cmd, timeout=300)
    if r is None:
        return 'TIMEOUT'
    m = re.search(r'status=(\w+).*peek=([0-9A-F]*)', r.stdout)
    if not m:
        return 'SIMERR'
    if m.group(1) != 'halt':
        return m.group(1).upper()
    return m.group(2)


# Per-pass translation validation inside the compiler (IK8B_TV): set to the
# program's inputs by run_case when enabled with IKFUZZ_TV=1.
TV_INPUTS: Optional[str] = None


def compile_ik(ik_text: str, level: str, d: str, extra=()) -> (Optional[str], str):
    src = os.path.join(d, 'case.ik')
    with open(src, 'w') as f:
        f.write(ik_text)
    hexf = os.path.join(d, f'case{level}.hex')
    env = None
    if TV_INPUTS is not None:
        env = dict(os.environ, IK8B_TV='1', IK8B_TV_IN=TV_INPUTS)
    r = sh([IK8B, 'build', src, '-o', hexf, level] + list(extra), timeout=300, env=env)
    if r is None:
        return None, 'compiler timeout'
    if r.returncode != 0 or not os.path.exists(hexf):
        msg = (r.stderr + r.stdout).strip()
        return None, msg[-1500:]
    return hexf, ''


def classify_compile_error(msg: str) -> str:
    if 'panicked' in msg or 'RUST_BACKTRACE' in msg:
        return 'crash'
    if 'Memory Error' in msg or 'overflows flash' in msg or 'does not fit' in msg.lower() and 'SRAM' in msg:
        return 'resource'
    return 'compile_error'


def run_case(prog, ik_text: str, c_text: str, levels=LEVELS, use_simavr=True,
             use_avr_gcc=False, keep_dir: Optional[str] = None) -> Outcome:
    global TV_INPUTS
    if os.environ.get('IKFUZZ_TV'):
        TV_INPUTS = ','.join(f'IN{i}={v}' for i, v in enumerate(prog.inputs))
    d = tempfile.mkdtemp(prefix='ikfuzz_')
    try:
        out = Outcome('ok')
        mcu = prog.target
        sim_ok = use_simavr and mcu in SIMAVR_MCUS
        for lv in levels:
            hexf, msg = compile_ik(ik_text, lv, d)
            if hexf is None:
                k = classify_compile_error(msg)
                if k == 'resource':
                    out.results[lv] = 'RESOURCE'
                    continue
                out.kind = k
                out.detail = f'{lv}: {msg}'
                return out
            got = vm(hexf, mcu, prog)
            out.results[lv + '/vm'] = got
            if sim_ok:
                out.results[lv + '/simavr'] = simavr(hexf, mcu, prog)
        exp, err = host_oracle(c_text, prog.inputs, d)
        if exp is None:
            return Outcome('oracle_error', err, results=out.results)
        out.expected = exp
        if use_avr_gcc and mcu in SIMAVR_MCUS:
            out.results['avr-gcc/simavr'] = avr_gcc_oracle(c_text, mcu, prog, d) or 'AVRGCC_FAIL'
        bad = {k: v for k, v in out.results.items() if v not in (exp, 'RESOURCE', 'AVRGCC_FAIL')}
        if bad:
            if all(v in ('NOHALT', 'TIMEOUT', 'LIMIT') for v in bad.values()) and \
                    len(bad) == len([v for v in out.results.values() if v != 'RESOURCE']):
                out.kind = 'timeout'
            else:
                out.kind = 'mismatch'
            out.detail = ' '.join(f'{k}={v}' for k, v in bad.items())
        return out
    finally:
        if keep_dir:
            os.makedirs(keep_dir, exist_ok=True)
            for fn in os.listdir(d):
                shutil.copy(os.path.join(d, fn), keep_dir)
        shutil.rmtree(d, ignore_errors=True)
