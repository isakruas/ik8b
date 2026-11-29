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

# File-scope flash data: read-only tables in program memory that every
# function can index.

flash imut $gt: u16[3] = 0x0102
flash imut $gone: i8 = -7
flash imut $gbytes: u8[5] = 0xA5

@pick($i: u8) -> u16 {
    return $gt[$i]
}

@main {
    ram mut $ok: u8 = 1
    ? $gt[2] != 0x0102 { 0 -> $ok }
    ? @pick(1) != 0x0102 { 0 -> $ok }
    ? $gone != -7 { 0 -> $ok }
    ram mut $s: u16 = 0
    loop 0..5 -> $i {
        $gbytes[$i] ->+ $s
    }
    ? $s != 825 { 0 -> $ok }
    flash ptr u8 $fp = &$gbytes[4]
    ? *$fp != 0xA5 { 0 -> $ok }

    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
