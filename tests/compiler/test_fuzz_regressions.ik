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

# Regression tests for defects found by the differential fuzzer
# (tools/ikfuzz). Each case is the reduced form of a generated program that
# the compiler crashed on or miscompiled; the comment names the defect.
# RAM-only, so it runs on every core.

const NEG_K: i8 = -100
const NEG_W: i16 = -3574

# Nested endless loops whose inner body returns: reading a variable in the
# unreachable block after the inner loop used to append a constant after
# that block's terminator (SSA builder panic).
@nested_forever($a: u8) -> u8 {
    ram mut $c: u8 = $a
    loop * {
        loop * {
            return $c
        }
    }
}

# A `return` with no value followed by a statement on the next line: the
# parser used to take the next line as the returned value.
@bare_return($p: ptr ram u8) {
    7 -> *$p
    return
    9 -> *$p
}

# `&&` inside an endless loop: the short-circuit lowering sealed the loop
# header before its back edge existed (SSA builder panic).
@sc_in_forever($a: u8, $b: u8) -> u8 {
    ram mut $n: u8 = 0
    loop * {
        ? ($a && $b) {
            1 ->+ $n
        }
        ? $n >= 3 {
            return $n
        }
        1 ->+ $n
    }
}

@id8($x: u8) -> u8 {
    return $x
}

# A function compiled with the whole-program convention, reached from a
# recursive function: it must hand Y (the caller's frame pointer) back intact
# even when its callee's clobbers leave r28 as its only free register.
@y_clob($a: u16, $b: u8) -> u16 {
    ram mut $c: u16 = 1
    ? 1 {
        ram mut $v: i8 = 0
        (@id8($b) % 1) -> $v
        $v -> $c
    }
    ((0 - $a) % 7) -> $b
    return ($b ^ $c)
}

@y_mid($a: u16, $b: u8) -> u16 {
    ram mut $c: u16 = 0
    ram mut $v: i8 = 0
    ram mut $e: u16 = 1
    ram imut $f: i16 = 1
    @y_clob(0, 6) -> $v
    $v -> $c
    ($c ^ $e) -> $c
    ($c ^ $f) -> $c
    return $c
}

@y_rec($d: u8) -> u16 {
    ram mut $keep: u8[2] = $d
    ? ($d == 0) { return 0 }
    @y_mid(0, $d)
    ram mut $r: u16 = @y_rec($d - 1)
    return ($r + $keep[1])
}

@main {
    ram mut $ok: u8 = 1
    ram mut $r: u8 = 0

    ? @nested_forever(42) != 42 { 0 -> $ok }

    @bare_return(&$r)
    ? $r != 7 { 0 -> $ok }

    ? @sc_in_forever(1, 1) != 3 { 0 -> $ok }
    ? @sc_in_forever(0, 1) != 3 { 0 -> $ok }

    # Negative value constants used to be rejected by the parser.
    ram mut $k: i8 = NEG_K
    ? $k != -100 { 0 -> $ok }
    ram mut $w: i16 = NEG_W
    ? $w != -3574 { 0 -> $ok }

    # Conversion to bool is a truth test: a bool holds only 0 or 1.
    ram mut $b: bool = 7
    ? $b != 1 { 0 -> $ok }
    ram mut $wide: u16 = 0x0100
    $wide -> $b
    ? $b != 1 { 0 -> $ok }
    5 ->+ $b
    ? $b != 1 { 0 -> $ok }
    ram mut $bz: bool = 0
    ? $bz != 0 { 0 -> $ok }

    # Arithmetic on a bool is byte arithmetic: ~true is 0xFE, so !(~true)
    # is 0 (the optimizer used to treat ~ on a bool as a logical not).
    ram mut $t: bool = @id8(1)
    ram mut $nt: u8 = (! (~ $t))
    ? $nt != 0 { 0 -> $ok }
    ram mut $tw: u16 = (~ $t)
    ? $tw != 0xFE { 0 -> $ok }

    # A zero-extended bool compared with a constant other than 0 or 1: the
    # optimizer used to narrow the constant to bool (3 became 1).
    ram mut $one: u8 = @id8(1)
    ram mut $cmpb: i16 = (($one <= @id8(5)) == 3)
    ? $cmpb != 0 { 0 -> $ok }
    ram mut $z: u16 = ($one > 0)
    ? (8 == $z) { 0 -> $ok }

    # A mixed-signedness comparison uses the common (signed) type, whichever
    # side the unsigned operand is on.
    ram mut $u: u8 = @id8(0)
    ram mut $s: i8 = -16
    ? ($u >= $s) {
    } : {
        0 -> $ok
    }
    ? ($s <= $u) {
    } : {
        0 -> $ok
    }
    ram mut $bf: bool = @id8(0)
    ram mut $m1: i8 = -1
    ? ($bf >= $m1) {
    } : {
        0 -> $ok
    }
    ram mut $i: u16 = @id8(2)
    ? ($i <= NEG_K) { 0 -> $ok }

    # Sibling blocks may reuse a name, with different types: they are distinct
    # variables (an inner redeclaration of a visible name is an error).
    ? @id8(1) == 1 {
        ram mut $sib: u8 = 200
        $sib + 100 -> $sib
        ? $sib != 44 { 0 -> $ok }
    } : {
        0 -> $ok
    }
    ? @id8(1) == 1 {
        ram mut $sib: u16 = 200
        $sib + 100 -> $sib
        ? $sib != 300 { 0 -> $ok }
    }
    ram mut $loops: u8 = 0
    loop 0..3 -> $j {
        ram mut $wj: u16 = $j
        $wj + 1 ->+ $loops
    }
    loop 0..2 -> $j {
        1 ->+ $loops
    }
    ? $loops != 8 { 0 -> $ok }

    # Dereferencing an 8-bit value reads at it as a 16-bit address (the code
    # generator used to receive an 8-bit pointer and panic).
    ram mut $cell: u8[1] = 0x5A
    ram mut $rd: u8 = *@id8(0)
    ? $cell[0] != 0x5A { 0 -> $ok }

    # `$p[i]` on a pointer is `*($p + i)`: elements of the pointee type (not of
    # the pointer's own 2-byte size), in the space the pointer points into, read
    # from the pointer's value even when the pointer's own address is taken.
    ram mut $pa: i8[4] = 3
    ram ptr i8 $pp = &$pa
    1 ->^ $pp[1]
    7 -> $pp[2]
    ? $pa[0] != 3 { 0 -> $ok }
    ? $pa[1] != 2 { 0 -> $ok }
    ? $pa[2] != 7 { 0 -> $ok }
    ? $pa[3] != 3 { 0 -> $ok }
    ram mut $pw: u16[3] = 0x1111
    ram ptr u16 $pq = &$pw[0]
    0x2222 -> $pq[1]
    ? $pw[1] != 0x2222 { 0 -> $ok }
    ? $pw[2] != 0x1111 { 0 -> $ok }
    flash imut $pf: u8[4] = 9
    flash ptr u8 $pfp = &$pf[0]
    ? $pfp[3] != 9 { 0 -> $ok }
    ram mut $paddr: u16 = &$pp
    ? $pp[1] != 2 { 0 -> $ok }

    ? @y_rec(4) != 10 { 0 -> $ok }

    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
