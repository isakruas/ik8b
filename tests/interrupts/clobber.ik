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
# The ISR does 16-bit arithmetic (multiplication, so r0/r1 too) and must
# save every register it writes. @main runs the same register-heavy
# computation with interrupts off and then with a timer interrupt firing
# every 100 cycles; both runs must give the same answer.
# Built for the ATmega328P; R16 = 0x01 on success.

target atmega328p
const %TCCR0A: u8 = 0x44
const %TCCR0B: u8 = 0x45
const %OCR0A: u8 = 0x47
const %TIMSK0: u8 = 0x6E
ram mut $ticks: u16 = 0
ram mut $acc: u16 = 1
isr TIMER0_COMPA {
    1 ->+ $ticks
    ram mut $x: u16 = $acc
    ram mut $y: u16 = $ticks
    loop 0..3 -> $i {
        (($x * 31) ^ $y) -> $x
        (($y * 7) + $x + $i) -> $y
    }
    ($x ^ $y) -> $acc
}
@work() -> u16 {
    ram mut $a: u16 = 0x1234
    ram mut $b: u16 = 0x0F0F
    ram mut $c: u8 = 0x5A
    ram mut $d: u8 = 3
    loop 0..200 -> $n {
        (($a * 3) + $b + $n) -> $a
        ($b ^ ($a / 7)) -> $b
        ($c + ($d * 5)) -> $c
        ($d ^ $c) -> $d
    }
    return $a ^ $b ^ $c ^ ($d * 256)
}
@main {
    ram mut $ok: u8 = 1
    ram imut $quiet: u16 = @work()
    2 -> %TCCR0A
    99 -> %OCR0A
    1 -> %TCCR0B
    2 -> %TIMSK0
    @sei()
    ram imut $busy: u16 = @work()
    @cli()
    ? $busy != $quiet { 0 -> $ok }
    ? $ticks < 20 { 0 -> $ok }
    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
