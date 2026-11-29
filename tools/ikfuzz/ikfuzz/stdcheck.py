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
"""Differential testing of the standard library (std/) against C.

Each case is a pair of programs over one slice of an input domain: an ik
program that calls the std function and writes what it returns (and what it
leaves in memory) to an output buffer, and a C program that computes the same
bytes with the C library (string.h, ctype.h, stdio.h, stdlib.h) or, where C
has no counterpart, with an independent reference implementation of the
documented contract (table-driven CRCs, rotations). Domains are exhaustive
where they fit (every u8, every u16, every u8 x shift count) and
pseudo-random otherwise (an LCG that both programs implement identically).

The ik program is compiled at every optimization level and run on ik8bvm,
so this also exercises the compiler on real library code. Each slice writes
at most BUF_LEN bytes at OUT_ADDR on an ATmega2560 (8 KB of SRAM).
"""

import os
import re
import subprocess
import tempfile
from dataclasses import dataclass
from typing import Callable, List, Optional, Tuple

from .run import IK8B, LEVELS

MCU = 'atmega2560'
OUT_ADDR = 0x0A00
BUF_LEN = 0x1400          # 5 KB, below the stack at the top of SRAM

IK_HEAD = """target atmega2560
{imports}
@main {{
    ram ptr u8 $o = 0x0A00
    ram mut $n: u16 = 0
    ram mut $seed: u16 = {seed}
{body}
    loop * {{ }}
}}
"""

C_HEAD = r"""#define _GNU_SOURCE
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <stdlib.h>
#include <ctype.h>
static uint8_t out[1 << 16];
static unsigned n;
static uint16_t seed = %(seed)d;
#define PUT(v) (out[n++] = (uint8_t)(v))
#define PUT16(v) do { uint16_t _v = (uint16_t)(v); PUT(_v); PUT(_v >> 8); } while (0)
static uint8_t rnd(void) { seed = (uint16_t)(seed * 25173u + 13849u); return seed >> 8; }
static uint16_t strhash(const char *s) {
    uint16_t h = 0;
    for (;;) { uint8_t c = (uint8_t)*s++; h = (uint16_t)(h * 31u + c); if (!c) return h; }
}
int main(void) {
%(body)s
    for (unsigned i = 0; i < n; i++) printf("%%02X", out[i]);
    printf("\n");
    return 0;
}
"""

# ik snippets shared by the cases.
IK_PUT = '    ({e}) & 0xFF -> *($o + $n)\n    $n + 1 -> $n\n'
IK_PUT16 = IK_PUT + '    ({e}) / 256 -> *($o + $n)\n    $n + 1 -> $n\n'
IK_RND = '    $seed * 25173 + 13849 -> $seed\n'
# Hash of a NUL-terminated string in buffer $b (at most {m} bytes), into $h.
IK_STRHASH = """    ram mut $h: u16 = 0
    ram mut $live: bool = true
    loop 0 .. {m} -> $k {{
        ? $live {{
            ram imut $c: u8 = *($b + $k)
            $h * 31 + $c -> $h
            ? $c == 0 {{ false -> $live }}
        }}
    }}
"""


def ploop(lo, hi):
    # The induction variable is u16, so `.. 65536` cannot be written: count
    # from 0 and add the slice base instead.
    return f'    loop 0 .. {hi - lo} -> $pq {{\n        ram imut $p: u16 = $pq + {lo}\n'


def put(e):
    return IK_PUT.format(e=e)


_tmp = [0]


def put16(e):
    # Through a u16 temporary: `/ 256` on a signed value would round toward zero.
    _tmp[0] += 1
    t = f'$w{_tmp[0]}'
    return f'    ram imut {t}: u16 = {e}\n' + IK_PUT16.format(e=t)


def indent(s, k):
    pad = ' ' * k
    return ''.join(pad + l + '\n' if l.strip() else '\n' for l in s.rstrip('\n').split('\n'))


@dataclass
class Case:
    name: str
    module: str
    domain: int                         # number of domain points
    per_point: int                      # output bytes per point (upper bound)
    ik: Callable[[int, int], str]       # body for points [lo, hi)
    c: Callable[[int, int], str]
    seed: int = 1


CASES: List[Case] = []


def case(name, module, domain, per_point, seed=1):
    def deco(f):
        ik, c = f()
        CASES.append(Case(name, module, domain, per_point, ik, c, seed))
        return f
    return deco


# -- std/bits -------------------------------------------------------------------

@case('rot8', 'bits', 256 * 16, 2)
def _():
    def ik(lo, hi):
        return (ploop(lo, hi) +
                '        ram imut $v: u8 = ($p / 16) & 0xFF\n'
                '        ram imut $k: u8 = $p & 15\n'
                + indent(put('@rotl8($v, $k)') + put('@rotr8($v, $k)'), 4) + '    }\n')

    def c(lo, hi):
        return (f'for (unsigned p = {lo}; p < {hi}; p++) {{ uint8_t v = p / 16, k = (p & 15) & 7;\n'
                '  PUT((uint8_t)((v << k) | (v >> ((8 - k) & 7)))); PUT((uint8_t)((v >> k) | (v << ((8 - k) & 7)))); }')
    return ik, c


@case('rot16', 'bits', 1024 * 17, 4)
def _():
    # Every shift count (0..16) for 1024 values spread over the u16 range.
    def ik(lo, hi):
        return (ploop(lo, hi) +
                '        ram imut $v: u16 = ($p / 17) * 64 + ($p / 17) / 16\n'
                '        ram imut $k: u8 = ($p % 17) & 0xFF\n'
                + indent(put16('@rotl16($v, $k)') + put16('@rotr16($v, $k)'), 4) + '    }\n')

    def c(lo, hi):
        return (f'for (unsigned p = {lo}; p < {hi}; p++) {{ uint16_t v = (uint16_t)((p / 17) * 64 + (p / 17) / 16); unsigned k = (p % 17) & 15;\n'
                '  PUT16((uint16_t)((v << k) | (v >> ((16 - k) & 15)))); PUT16((uint16_t)((v >> k) | (v << ((16 - k) & 15)))); }')
    return ik, c


@case('bits8', 'bits', 256, 3)
def _():
    def ik(lo, hi):
        return (ploop(lo, hi) + f'        ram imut $v: u8 = $p & 0xFF\n'
                + indent(put('@popcount8($v)') + put('@parity8($v)') + put('@reverse8($v)'), 4) + '    }\n')

    def c(lo, hi):
        return (f'for (unsigned p = {lo}; p < {hi}; p++) {{ uint8_t v = p, r = 0; for (int i = 0; i < 8; i++) if (v >> i & 1) r |= 0x80 >> i;\n'
                '  PUT(__builtin_popcount(v)); PUT(__builtin_parity(v)); PUT(r); }')
    return ik, c


@case('bits16', 'bits', 65536, 3)
def _():
    def ik(lo, hi):
        return (ploop(lo, hi) + f'        ram imut $v: u16 = $p\n'
                + indent(put('@popcount16($v)') + put16('@reverse16($v)'), 4) + '    }\n')

    def c(lo, hi):
        return (f'for (unsigned p = {lo}; p < {hi}; p++) {{ uint16_t v = p, r = 0; for (int i = 0; i < 16; i++) if (v >> i & 1) r |= 0x8000 >> i;\n'
                '  PUT(__builtin_popcount(v)); PUT16(r); }')
    return ik, c


# -- std/conv -------------------------------------------------------------------

def _fmt_case(fn, cfmt, cty):
    def ik(lo, hi):
        val = '$p' if cty == 'unsigned' else '$p - 32768'
        ty = 'u16' if cty == 'unsigned' else 'i16'
        return (f'    ram mut $buf: u8[8] = 0\n    ram ptr u8 $b = &$buf\n' +
                ploop(lo, hi) + f'        ram imut $v: {ty} = {val}\n'
                f'        @{fn}($v, $b)\n' + indent(IK_STRHASH.format(m=8) + put16('$h'), 4) + '    }\n')

    def c(lo, hi):
        val = 'p' if cty == 'unsigned' else '(int)p - 32768'
        return (f'for (unsigned p = {lo}; p < {hi}; p++) {{ char b[16]; snprintf(b, sizeof b, "{cfmt}", {val}); PUT16(strhash(b)); }}')
    return ik, c


@case('utoa', 'conv', 65536, 2)
def _():
    return _fmt_case('utoa', '%u', 'unsigned')


@case('utoa_hex', 'conv', 65536, 2)
def _():
    return _fmt_case('utoa_hex', '%X', 'unsigned')


@case('itoa', 'conv', 65536, 2)
def _():
    return _fmt_case('itoa', '%d', 'signed')


@case('atoi', 'conv', 65536, 6)
def _():
    # Every i16 written out digit by digit (with utoa on its magnitude, so the
    # parsers are tested independently of itoa), also with a '+' for v >= 0.
    # Only defined input: in range, so C's strtol gives the reference value.
    def ik(lo, hi):
        return ('    ram mut $buf: u8[8] = 0\n    ram ptr u8 $b = &$buf\n' +
                ploop(lo, hi) +
                '        ? $p < 32768 {\n            45 -> *($b)\n            @utoa(32768 - $p, $b + 1)\n'
                '        } : {\n            @utoa($p - 32768, $b)\n        }\n'
                + indent(put16('@atoi($b)'), 4)
                + '        ? $p >= 32768 {\n            @utoa($p - 32768, $b + 1)\n            43 -> *($b)\n'
                + indent(put16('@atoi($b)') + put16('@atou($b + 1)'), 8) + '        }\n    }\n')

    def c(lo, hi):
        return (f'for (unsigned p = {lo}; p < {hi}; p++) {{ int v = (int)p - 32768; char b[16]; snprintf(b, sizeof b, "%d", v);\n'
                '  PUT16((uint16_t)strtol(b, 0, 10));\n'
                '  if (v >= 0) { snprintf(b, sizeof b, "+%d", v); PUT16((uint16_t)strtol(b, 0, 10)); PUT16((uint16_t)strtoul(b + 1, 0, 10)); } }')
    return ik, c


@case('atou_hex', 'conv', 65536, 6)
def _():
    # Every u16 as "%X", "0x%x" and "0X%04X", parsed back.
    def ik(lo, hi):
        return ('    ram mut $buf: u8[10] = 0\n    ram ptr u8 $b = &$buf\n' +
                ploop(lo, hi) +
                '        @utoa_hex($p, $b)\n' + indent(put16('@atou_hex($b)'), 4)
                + '        @utoa_hex($p, $b + 2)\n        48 -> *($b)\n        120 -> *($b + 1)\n'
                '        loop 2 .. 7 -> $k {\n            ram imut $c: u8 = *($b + $k)\n'
                '            ? $c >= 65 { ? $c <= 70 { $c + 32 -> *($b + $k) } }\n        }\n'
                + indent(put16('@atou_hex($b)'), 4) + '        88 -> *($b + 1)\n'
                + indent(put16('@atou_hex($b)'), 4) + '    }\n')

    def c(lo, hi):
        return (f'for (unsigned p = {lo}; p < {hi}; p++) {{ char b[16];\n'
                '  snprintf(b, sizeof b, "%X", p); PUT16((uint16_t)strtoul(b, 0, 16));\n'
                '  snprintf(b, sizeof b, "0x%x", p); PUT16((uint16_t)strtoul(b, 0, 16));\n'
                '  snprintf(b, sizeof b, "0X%x", p); PUT16((uint16_t)strtoul(b, 0, 16)); }')
    return ik, c


# -- std/crc --------------------------------------------------------------------

@case('crc', 'crc', 4096, 3, seed=777)
def _():
    # Random buffers of 0..63 bytes; CRC-8/MAXIM and CRC-16/ARC, table driven in C.
    def ik(lo, hi):
        return ('    ram mut $buf: u8[64] = 0\n    ram ptr u8 $b = &$buf\n' +
                ploop(lo, hi) +
                '        ram imut $len: u16 = $p & 63\n'
                '        loop 0 .. $len -> $k {\n'
                + indent(IK_RND, 8) + '            $seed / 256 -> *($b + $k)\n        }\n'
                + indent(put('@crc8($b, $len)') + put16('@crc16($b, $len)'), 4) + '    }\n')

    def c(lo, hi):
        return ('static uint8_t t8[256]; static uint16_t t16[256];\n'
                'for (int i = 0; i < 256; i++) { uint8_t c8 = i; uint16_t c16 = i;\n'
                '  for (int j = 0; j < 8; j++) { c8 = (c8 & 1) ? (c8 >> 1) ^ 0x8C : c8 >> 1; c16 = (c16 & 1) ? (c16 >> 1) ^ 0xA001 : c16 >> 1; }\n'
                '  t8[i] = c8; t16[i] = c16; }\n'
                f'for (unsigned p = {lo}; p < {hi}; p++) {{ unsigned len = p & 63; uint8_t b[64];\n'
                '  for (unsigned k = 0; k < len; k++) b[k] = rnd();\n'
                '  uint8_t c8 = 0; uint16_t c16 = 0;\n'
                '  for (unsigned k = 0; k < len; k++) { c8 = t8[c8 ^ b[k]]; c16 = (uint16_t)((c16 >> 8) ^ t16[(c16 ^ b[k]) & 0xFF]); }\n'
                '  PUT(c8); PUT16(c16); }')
    return ik, c


# -- std/mem --------------------------------------------------------------------

_MEM_FILL_IK = """    loop 0 .. 48 -> $k {
        $seed * 25173 + 13849 -> $seed
        ($seed / 256) & 7 -> *($a + $k)
        $seed * 25173 + 13849 -> $seed
        ($seed / 256) & 7 -> *($a2 + $k)
    }
    $seed * 25173 + 13849 -> $seed
    ram imut $x: u16 = ($seed / 256) & 15
    $seed * 25173 + 13849 -> $seed
    ram imut $y: u16 = ($seed / 256) & 15
    $seed * 25173 + 13849 -> $seed
    ram imut $len: u16 = ($seed / 256) & 31
    $seed * 25173 + 13849 -> $seed
    ram imut $ch: u8 = ($seed / 256) & 7
"""
_MEM_FILL_C = """for (int k = 0; k < 48; k++) { a[k] = rnd() & 7; a2[k] = rnd() & 7; }
unsigned x = rnd() & 15, y = rnd() & 15, len = rnd() & 31; uint8_t ch = rnd() & 7;
"""
# Pointer results as offsets from the buffer, 0xFFFF for a null pointer.
_PTR_OFF_IK = """    ram mut $off: u16 = 0xFFFF
    ? $q != 0 {{ $q - {base} -> $off }}
"""


@case('mem', 'mem', 3000, 2 + 2 + 1 + 48 + 2 + 48 + 96, seed=4242)
def _():
    def ik(lo, hi):
        body = _MEM_FILL_IK
        body += '    ram ptr u8 $q = @memchr($a + $x, $ch, $len)\n' + _PTR_OFF_IK.format(base='$a') + put16('$off')
        body += '    @memrchr($a + $x, $ch, $len) -> $q\n' + _PTR_OFF_IK.format(base='$a').replace('ram mut $off: u16 = 0xFFFF', '0xFFFF -> $off') + put16('$off')
        body += '    ram imut $cmp: i16 = @memcmp($a + $x, $a2 + $y, $len)\n'
        body += '    ram mut $sg: u8 = 0\n    ? $cmp < 0 { 255 -> $sg }\n    ? $cmp > 0 { 1 -> $sg }\n' + put('$sg')
        body += '    @memmove($a + $x, $a + $y, $len)\n'
        body += '    loop 0 .. 48 -> $k {\n' + indent(put('*($a + $k)'), 4) + '    }\n'
        body += '    @memccpy($a2 + $y, $a + $x, $ch, $len) -> $q\n' + _PTR_OFF_IK.format(base='$a2').replace('ram mut $off: u16 = 0xFFFF', '0xFFFF -> $off') + put16('$off')
        body += '    loop 0 .. 48 -> $k {\n' + indent(put('*($a2 + $k)'), 4) + '    }\n'
        body += '    @memcpy($a2 + $x, $a + $y, $len / 2)\n    @memset($a + $y, $ch, $len)\n'
        body += '    loop 0 .. 48 -> $k {\n' + indent(put('*($a + $k)') + put('*($a2 + $k)'), 4) + '    }\n'
        return ('    ram mut $abuf: u8[48] = 0\n    ram mut $bbuf: u8[48] = 0\n'
                '    ram ptr u8 $a = &$abuf\n    ram ptr u8 $a2 = &$bbuf\n' +
                ploop(lo, hi) + indent(body, 4) + '    }\n')

    def c(lo, hi):
        return (f'uint8_t a[48], a2[48];\nfor (unsigned p = {lo}; p < {hi}; p++) {{\n' + _MEM_FILL_C
                + 'uint8_t *q = memchr(a + x, ch, len); PUT16(q ? q - a : 0xFFFF);\n'
                + 'q = memrchr(a + x, ch, len); PUT16(q ? q - a : 0xFFFF);\n'
                + 'int cm = memcmp(a + x, a2 + y, len); PUT(cm < 0 ? 255 : cm > 0 ? 1 : 0);\n'
                + 'memmove(a + x, a + y, len); for (int k = 0; k < 48; k++) PUT(a[k]);\n'
                # memccpy on overlapping buffers is not defined in C; a and a2 are distinct here.
                + 'q = memccpy(a2 + y, a + x, ch, len); PUT16(q ? q - a2 : 0xFFFF); for (int k = 0; k < 48; k++) PUT(a2[k]);\n'
                + 'memcpy(a2 + x, a + y, len / 2); memset(a + y, ch, len); for (int k = 0; k < 48; k++) { PUT(a[k]); PUT(a2[k]); }\n}')
    return ik, c


# -- std/string -----------------------------------------------------------------

@case('ctype', 'string', 256, 9)
def _():
    fns = ['isspace', 'isdigit', 'isalpha', 'isalnum', 'isxdigit', 'islower', 'isupper']

    def ik(lo, hi):
        b = ''
        for f in fns:
            b += f'    ram mut $r_{f}: u8 = 0\n    ? @{f}($v) {{ 1 -> $r_{f} }}\n' + put(f'$r_{f}')
        b += put('@tolower($v)') + put('@toupper($v)')
        return (ploop(lo, hi) + f'        ram imut $v: u8 = $p & 0xFF\n' + indent(b, 4) + '    }\n')

    def c(lo, hi):
        # The "C" locale: only ASCII has classes; bytes >= 128 have none.
        calls = ' '.join(f'PUT(v < 128 && {f}(v) ? 1 : 0);' for f in fns)
        return (f'for (unsigned p = {lo}; p < {hi}; p++) {{ int v = p; {calls}\n'
                '  PUT(v < 128 ? tolower(v) : v); PUT(v < 128 ? toupper(v) : v); }')
    return ik, c


_STR_FILL_IK = """    ram imut $l1: u16 = $p % 12
    ram imut $l2: u16 = ($p / 12) % 5
    loop 0 .. $l1 -> $k {
        $seed * 25173 + 13849 -> $seed
        97 + (($seed / 256) & 3) -> *($s1 + $k)
    }
    0 -> *($s1 + $l1)
    loop 0 .. $l2 -> $k {
        $seed * 25173 + 13849 -> $seed
        97 + (($seed / 256) & 3) -> *($s2 + $k)
    }
    0 -> *($s2 + $l2)
    $seed * 25173 + 13849 -> $seed
    ram imut $nn: u16 = ($seed / 256) & 15
    $seed * 25173 + 13849 -> $seed
    ram imut $ch: u8 = 97 + (($seed / 256) & 7)
"""
_STR_FILL_C = """unsigned l1 = p % 12, l2 = (p / 12) % 5;
for (unsigned k = 0; k < l1; k++) s1[k] = 'a' + (rnd() & 3); s1[l1] = 0;
for (unsigned k = 0; k < l2; k++) s2[k] = 'a' + (rnd() & 3); s2[l2] = 0;
unsigned nn = rnd() & 15; char ch = 'a' + (rnd() & 7);
"""


@case('string', 'string', 3000, 2 + 2 + 8 + 4 + 5 * 32, seed=99)
def _():
    def ik(lo, hi):
        b = _STR_FILL_IK
        b += put16('@strlen($s1)')
        for f in ('strcmp', 'strncmp'):
            arg = ', $nn' if f == 'strncmp' else ''
            b += f'    ram imut $c_{f}: i16 = @{f}($s1, $s2{arg})\n    ram mut $g_{f}: u8 = 0\n'
            b += f'    ? $c_{f} < 0 {{ 255 -> $g_{f} }}\n    ? $c_{f} > 0 {{ 1 -> $g_{f} }}\n' + put(f'$g_{f}')
        b += '    ram ptr u8 $q = @strchr($s1, $ch)\n' + _PTR_OFF_IK.format(base='$s1') + put16('$off')
        for f, args in (('strrchr', '$s1, $ch'), ('strstr', '$s1, $s2'), ('strpbrk', '$s1, $s2')):
            b += f'    @{f}({args}) -> $q\n    0xFFFF -> $off\n    ? $q != 0 {{ $q - $s1 -> $off }}\n' + put16('$off')
        b += put16('@strspn($s1, $s2)') + put16('@strcspn($s1, $s2)')
        # Copies and concatenations into a 32-byte buffer that starts out filled.
        # strncpy does not terminate when the source is long: the
        # concatenations start again from a strcpy.
        for f, args in (('strcpy', '$d, $s1'), ('strncpy', '$d, $s1, $nn'), ('strcpy', '$d, $s1'),
                        ('strcat', '$d, $s2'), ('strncat', '$d, $s1, $nn')):
            if f in ('strcpy', 'strncpy'):
                b += '    loop 0 .. 32 -> $k { 120 -> *($d + $k) }\n'
            b += f'    @{f}({args})\n    loop 0 .. 32 -> $k {{\n' + indent(put('*($d + $k)'), 4) + '    }\n'
        return ('    ram mut $b1: u8[16] = 0\n    ram mut $b2: u8[8] = 0\n    ram mut $db: u8[32] = 0\n'
                '    ram ptr u8 $s1 = &$b1\n    ram ptr u8 $s2 = &$b2\n    ram ptr u8 $d = &$db\n' +
                ploop(lo, hi) + indent(b, 4) + '    }\n')

    def c(lo, hi):
        sg = lambda e: f'{{ int r = {e}; PUT(r < 0 ? 255 : r > 0 ? 1 : 0); }}'
        po = lambda e: f'{{ char *q = {e}; PUT16(q ? q - s1 : 0xFFFF); }}'
        dump = 'for (int k = 0; k < 32; k++) PUT(d[k]);'
        return (f'char s1[16], s2[8], d[32];\nfor (unsigned p = {lo}; p < {hi}; p++) {{\n' + _STR_FILL_C
                + 'PUT16(strlen(s1));' + sg('strcmp(s1, s2)') + sg('strncmp(s1, s2, nn)') + '\n'
                + po('strchr(s1, ch)') + po('strrchr(s1, ch)') + po('strstr(s1, s2)') + po('strpbrk(s1, s2)') + '\n'
                + 'PUT16(strspn(s1, s2)); PUT16(strcspn(s1, s2));\n'
                + f'memset(d, \'x\', 32); strcpy(d, s1); {dump}\n'
                + f'memset(d, \'x\', 32); strncpy(d, s1, nn); {dump}\n'
                + f'memset(d, \'x\', 32); strcpy(d, s1); {dump}\n'
                + f'strcat(d, s2); {dump}\n'
                + f'strncat(d, s1, nn); {dump}\n}}')
    return ik, c


# -- running --------------------------------------------------------------------

def slices(cs: Case):
    per = max(1, BUF_LEN // cs.per_point)
    lo = 0
    while lo < cs.domain:
        hi = min(cs.domain, lo + per)
        yield lo, hi
        lo = hi


def run_slice(cs: Case, lo: int, hi: int, levels=LEVELS, keep: Optional[str] = None):
    """Returns a list of (level, first differing byte, ik bytes, C bytes)."""
    d = keep or tempfile.mkdtemp(prefix='stdcheck_')
    seed = (cs.seed * 7919 + lo) & 0xFFFF
    ik_src = IK_HEAD.format(imports=f'import std/{cs.module}', seed=seed, body=cs.ik(lo, hi))
    c_src = C_HEAD % dict(seed=seed, body=cs.c(lo, hi))
    ikf, cf, exe = (os.path.join(d, f'{cs.name}_{lo}.{x}') for x in ('ik', 'c', 'exe'))
    open(ikf, 'w').write(ik_src)
    open(cf, 'w').write(c_src)
    r = subprocess.run(['gcc', '-O1', '-w', cf, '-o', exe], capture_output=True, text=True)
    if r.returncode:
        return [('C', -1, r.stderr[:500], '')]
    exp = bytes.fromhex(subprocess.run([exe], capture_output=True, text=True).stdout.strip())
    if len(exp) > BUF_LEN:
        return [('C', -1, f'slice writes {len(exp)} bytes', '')]
    bad = []
    for lv in levels:
        hexf = os.path.join(d, f'{cs.name}_{lo}{lv}.hex')
        r = subprocess.run([IK8B, 'build', ikf, '-o', hexf, lv], capture_output=True, text=True)
        if r.returncode:
            bad.append((lv, -1, (r.stderr + r.stdout)[-500:], ''))
            continue
        r = subprocess.run([IK8B, '--sim-hex', hexf, '--mcu', MCU, '--limit', '400000000',
                            '--peek', f'0x{OUT_ADDR:X}', '--peek-len', str(max(1, len(exp)))],
                           capture_output=True, text=True)
        if 'DID NOT HALT' in r.stdout:
            bad.append((lv, -1, 'did not halt', ''))
            continue
        got = bytes(int(x, 16) for x in re.findall(r'MEM\[0x[0-9A-F]+\] = 0x([0-9A-F]{2})', r.stdout))
        if got != exp:
            i = next((k for k in range(min(len(got), len(exp))) if got[k] != exp[k]), min(len(got), len(exp)))
            bad.append((lv, i, got[max(0, i - 4):i + 8].hex(), exp[max(0, i - 4):i + 8].hex()))
    if not keep:
        import shutil
        shutil.rmtree(d, ignore_errors=True)
    return bad
