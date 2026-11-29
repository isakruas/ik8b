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

# An ISR and @main share file-scope variables. Timer0 runs in CTC mode with
# no prescaler and a 10-cycle period, shorter than the ISR itself, so the
# main loop only advances because the core runs one main-program instruction
# after every RETI. @main must re-read $ticks on every pass of its loop.
# Built for the ATmega328P; R16 = 0x01 on success.

target atmega328p
const %TCCR0A: u8 = 0x44
const %TCCR0B: u8 = 0x45
const %OCR0A: u8 = 0x47
const %TIMSK0: u8 = 0x6E
ram mut $ticks: u16 = 0
ram mut $seen: u8[4] = 7
ram imut $k: u8 = 3
flash imut $tab: u8[4] = 0x11
ram mut $res: u8 = 0
isr TIMER0_COMPA {
    1 ->+ $ticks
    $k ->+ $seen[1]
}
@bump() {
    $tab[2] ->+ $seen[0]
}
@main {
    2 -> %TCCR0A
    9 -> %OCR0A
    1 -> %TCCR0B
    2 -> %TIMSK0
    @sei()
    loop * {
        ? $ticks >= 5 {
            @cli()
            @bump()
            ram mut $ok: u8 = 1
            ? $seen[0] != 0x18 { 0 -> $ok }
            ? $seen[1] < 22 { 0 -> $ok }
            ? $seen[2] != 7 { 0 -> $ok }
            $ok -> $res
            ram mut $res_arr: u8[1] = 0
            $ok -> $res_arr[0]
            loop * {}
        }
    }
}
