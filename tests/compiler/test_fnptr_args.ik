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

# Indirect calls whose arguments are computed values (not constants) of
# mixed widths: each must travel in its own register pair or byte.
# RAM-only, so it runs on every core.

@mix($a: u16, $b: u8, $c: u16) -> u16 {
    return ($a * 3) + $b + ($c ^ 0x0101)
}

@twice($a: u16, $b: u8, $c: u16) -> u16 {
    return ($a + $a) - $b + $c
}

@main {
    ram mut $ok: u8 = 1
    ram mut $f: fn(u16, u8, u16) -> u16 = &@mix
    ram mut $x: u16 = 0x1203
    ram mut $y: u8 = 0x45
    ram mut $z: u16 = 0x0F0F
    ram mut $sum: u16 = 0
    loop 0..4 -> $i {
        ram imut $r: u16 = @$f($x + $i, $y ^ $i, $z - $i)
        ($sum ^ $r) + 1 -> $sum
        ($x * 5) -> $x
        ($y + 7) -> $y
        ? $i == 1 { &@twice -> $f }
    }
    ? $sum != 0x6E23 { 0 -> $ok }
    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
