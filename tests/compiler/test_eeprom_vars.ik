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

# EEPROM variables live in the EEPROM: every access is an EEPROM read or
# write, and the initialiser is the programmed image (the .eep file written
# next to the HEX), so a declaration that runs again keeps the stored value.
# Parts without a classic EEPROM controller reject the program (skipped).

@id($x: u8) -> u8 {
    return $x
}

# A static counter: the declaration does not reset it.
@bump() -> u8 {
    eeprom mut $count: u8 = 10
    1 ->+ $count
    return $count
}

@sum($p: ptr eeprom u16, $n: u8) -> u16 {
    ram mut $s: u16 = 0
    loop 0..$n -> $i {
        *($p + $i) ->+ $s
    }
    return $s
}

@main {
    ram mut $ok: u8 = 1

    eeprom mut $e: u16[5] = 0x0102
    eeprom imut $magic: i8 = -2
    ? $magic != -2 { 0 -> $ok }
    ? $e[4] != 0x0102 { 0 -> $ok }

    # Run-time indices and compound assignment.
    ram mut $k: u8 = @id(0)
    0x1111 -> $e[$k + 1]
    0x0203 ->+ $e[$k + 2]
    ? $e[1] != 0x1111 { 0 -> $ok }
    ? $e[2] != 0x0305 { 0 -> $ok }
    ? $e[0] != 0x0102 { 0 -> $ok }

    # Pointers into the EEPROM.
    eeprom ptr u16 $q = &$e[0]
    ? $q[1] != 0x1111 { 0 -> $ok }
    ? @sum(&$e[0], 5) != 0x171C { 0 -> $ok }

    # The initialiser is not re-applied when a declaration runs again.
    ? @bump() != 11 { 0 -> $ok }
    ? @bump() != 12 { 0 -> $ok }
    loop 0..3 -> $i {
        eeprom mut $seen: u8 = 0
        1 ->+ $seen
        ? $seen != $i + 1 { 0 -> $ok }
    }

    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
