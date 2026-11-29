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

# File-scope variables: one object shared by every function, initialised
# before @main's first statement, never cached in a register across a call.

ram mut $g8: u8 = 5
ram mut $g16: u16 = 0x1234
ram mut $gi: i8 = -3
ram mut $garr: u8[6] = 9
ram mut $gw: u16[3] = 0
ram imut $gk: u8 = 42
ram mut $depth: u8 = 0
ram mut $gfp: fn(u8) -> u8 = &@twice

@twice($x: u8) -> u8 {
    return $x + $x
}

@bump() {
    1 ->+ $g8
    0x0101 ->+ $g16
}

@rec($d: u8) {
    1 ->+ $depth
    ? $d > 0 { @rec($d - 1) }
}

@poke($p: ptr ram u16, $v: u16) {
    $v -> *$p
}

@sum_arr() -> u16 {
    ram mut $s: u16 = 0
    loop 0..6 -> $i {
        $garr[$i] ->+ $s
    }
    return $s
}

@main {
    ram mut $ok: u8 = 1

    # Initial values.
    ? $g8 != 5 { 0 -> $ok }
    ? $g16 != 0x1234 { 0 -> $ok }
    ? $gi != -3 { 0 -> $ok }
    ? $garr[5] != 9 { 0 -> $ok }
    ? $gw[2] != 0 { 0 -> $ok }
    ? $gk != 42 { 0 -> $ok }

    # Writes made by a callee are seen by the caller after every call.
    loop 0..3 -> $i {
        @bump()
    }
    ? $g8 != 8 { 0 -> $ok }
    ? $g16 != 0x1537 { 0 -> $ok }

    # Recursion shares the one object.
    @rec(4)
    ? $depth != 5 { 0 -> $ok }

    # Pointers to globals and to their elements.
    @poke(&$gw[1], 0xBEEF)
    ? $gw[1] != 0xBEEF { 0 -> $ok }
    @poke(&$g16, 7)
    ? $g16 != 7 { 0 -> $ok }
    ram ptr u8 $pa = &$garr[2]
    1 -> *$pa
    ? $garr[2] != 1 { 0 -> $ok }
    ? @sum_arr() != 46 { 0 -> $ok }

    # A function pointer kept at file scope.
    ? @$gfp(21) != 42 { 0 -> $ok }

    # Compound assignment with a signed global and a run-time index.
    ram mut $k: u8 = @twice(1)
    $gi ->- $garr[$k]
    ? $garr[2] != 4 { 0 -> $ok }
    ? $garr[3] != 9 { 0 -> $ok }
    ($gi * 2) -> $gi
    ? $gi != -6 { 0 -> $ok }

    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
