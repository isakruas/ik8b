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

# Validates the @swtch context-switch intrinsic across every device that has the
# r2-r15 callee-saved register file (the reduced AVRrc core is rejected with a
# "Memory Error", which the test harness treats as a skip).
#
# The test builds a second stack, bootstraps it so a RET lands at @reached's
# entry, then switches into it. Control reaches @reached ONLY if @swtch correctly
# saved the outgoing context, stored the old SP, loaded the new SP, and returned
# into the bootstrapped frame. @reached forces 1 into R16 (the suite's PASS
# signal) and spins; if @swtch were broken, control would fall through @main and
# R16 would never become 1.

@reached() -> u8 {
    ram mut $ok: u8 = 1
    ram mut $res: u8[1] = 0
    $ok -> $res[0]              # force the PASS value (1) into R16
    loop * {}
    return 1
}

@main {
    ram mut $stk: u8[48] = 0
    ram mut $old_sp: u16 = 0

    # Bootstrap the fresh stack so a RET pops @reached's entry address. On the
    # real AVR, RET pops a WORD address (the PC counts program words), and
    # &@reached already yields that word address, so store it as-is. The byte
    # order matches the hardware return address: the HIGH byte sits at the LOWER
    # stack address, so put the low byte at the top and the high byte below it.
    ram imut $entry: u16 = &@reached
    ram imut $top: u16 = &$stk[47]
    ($entry & 0xFF) -> $stk[47]    # return-address low byte (higher address)
    ($entry / 256) -> $stk[46]     # return-address high byte (lower address)
    0 -> $stk[45]                  # bits 21..16 on parts with a 22-bit PC
    # Parts with more than 128 KB of flash have a 22-bit PC: RET pops three
    # bytes there (the extra, most significant one at the lowest address).
    ram mut $ret_bytes: u16 = 2
    ? target == atmega2560 { 3 -> $ret_bytes }
    ? target == atmega2561 { 3 -> $ret_bytes }
    ? target == atmega2564rfr2 { 3 -> $ret_bytes }
    ? target == atmega256rfr2 { 3 -> $ret_bytes }
    ? target == atxmega128a1 { 3 -> $ret_bytes }
    ? target == atxmega128a1u { 3 -> $ret_bytes }
    ? target == atxmega128a3 { 3 -> $ret_bytes }
    ? target == atxmega128a3u { 3 -> $ret_bytes }
    ? target == atxmega128a4u { 3 -> $ret_bytes }
    ? target == atxmega128b1 { 3 -> $ret_bytes }
    ? target == atxmega128b3 { 3 -> $ret_bytes }
    ? target == atxmega128c3 { 3 -> $ret_bytes }
    ? target == atxmega128d3 { 3 -> $ret_bytes }
    ? target == atxmega128d4 { 3 -> $ret_bytes }
    ? target == atxmega192a3 { 3 -> $ret_bytes }
    ? target == atxmega192a3u { 3 -> $ret_bytes }
    ? target == atxmega192c3 { 3 -> $ret_bytes }
    ? target == atxmega192d3 { 3 -> $ret_bytes }
    ? target == atxmega256a3 { 3 -> $ret_bytes }
    ? target == atxmega256a3b { 3 -> $ret_bytes }
    ? target == atxmega256a3bu { 3 -> $ret_bytes }
    ? target == atxmega256a3u { 3 -> $ret_bytes }
    ? target == atxmega256c3 { 3 -> $ret_bytes }
    ? target == atxmega256d3 { 3 -> $ret_bytes }
    ? target == atxmega384c3 { 3 -> $ret_bytes }
    ? target == atxmega384d3 { 3 -> $ret_bytes }
    ram imut $new_sp: u16 = $top - $ret_bytes

    # Switch. On success this never returns here.
    @swtch(&$old_sp, $new_sp)

    # Only reached if the switch failed to transfer control.
    ram mut $fail: u8[1] = 0
    0 -> $fail[0]                  # force 0 into R16 -> FAIL
    loop * {}
}
