# telemetry.ik — embedded telemetry ground station (ik8b version)
# =========================================================================
#
# Stress program for the ik8b compiler. It is the same application as
# telemetry.c, algorithm for algorithm, to compare correctness, cycles and
# size with avr-gcc.
#
# Overview (a miniature ground station):
#
#   1. PRODUCER  a 16-bit linear congruential generator, seeded from an I/O
#                register (GPIOR2, opaque to the compiler), builds radio
#                frames in a 256-byte ring buffer: line noise, fake headers,
#                valid frames and frames with one bit flipped after the CRC.
#
#        frame:  0xA5 | LEN (1..19) | TYPE | PAYLOAD[LEN] | CRC_H | CRC_L
#        CRC:    CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF) over LEN,
#                TYPE and PAYLOAD, computed bit by bit.
#
#   2. PARSER    a byte-at-a-time state machine (6 states). Its state
#                persists across bursts: a false sync in the noise can
#                swallow the next frame, as on a real radio link.
#
#   3. DISPATCH  TYPE indexes a table of function pointers:
#        0  statistics: copy + recursive quicksort, median, range and an
#           order-weighted sum;
#        1  stack virtual machine (i16, 8 slots, 8 opcodes, with signed
#           divide/remainder and a fault counter);
#        2  DSP: signed fixed-point 2-pole IIR filter;
#        3  math: integer square root and recursive GCD;
#        4  Fletcher-16;
#        5  unknown type (counted, not dispatched).
#
#   4. SUMMARY   digest h = h*31 + r + type and, at the end, a function with
#                seven 16-bit arguments (14 bytes: part goes on the stack)
#                mixes the digest, the counters and the final generator
#                state. Output: GPIOR0 (low byte) and GPIOR1 (high byte).
#
# ik8b has no global variables, structs, while, break or shift operators, so
# the program uses the language's idiomatic equivalents:
#   - shared state lives in local arrays of @main and functions receive
#     pointers to them;
#   - "x << n" becomes "x * 2^n" and "x >> n" becomes "x / 2^n" (the compiler
#     turns multiplication/division by a power of two into shifts);
#   - "while" becomes a loop with a known count, and "break" becomes return.
#
# Parser state layout ($ps: u8[4] and $cr: u16[2]):
#   $ps[0] state  $ps[1] LEN  $ps[2] TYPE  $ps[3] index into the payload
#   $cr[0] computed CRC       $cr[1] received CRC
# Counters ($cnt: u16[4]):
#   [0] good frames  [1] CRC errors  [2] invalid LEN  [3] unknown type

target atmega328p

const %GPIOR0: u8 = 0x003E
const %GPIOR1: u8 = 0x004A
const %GPIOR2: u8 = 0x004B

const NFRAMES: u8 = 48
const MAXLEN: u8 = 19
const SYNC: u8 = 0xA5
const NTYPES: u8 = 5

# Parser states
const S_HUNT: u8 = 0
const S_LEN: u8 = 1
const S_TYPE: u8 = 2
const S_PAY: u8 = 3
const S_CRCH: u8 = 4
const S_CRCL: u8 = 5

# -------------------------------------------------------------------------
# Pseudo-random generator: 16-bit LCG, returns the high byte.
# -------------------------------------------------------------------------
@rnd8($rng: ptr ram u16) -> u8 {
    ram imut $x: u16 = *$rng * 0x6255 + 0x3619
    $x -> *$rng
    return $x / 256
}

# -------------------------------------------------------------------------
# CRC-16/CCITT-FALSE of one byte, bit by bit (no table).
# -------------------------------------------------------------------------
@crc_byte($crc: u16, $b: u8) -> u16 {
    ram imut $w: u16 = $b
    ram mut $c: u16 = $crc ^ ($w * 256)
    loop 0..8 -> $i {
        ? ($c & 0x8000) != 0 {
            ($c * 2) ^ 0x1021 -> $c
        } : {
            $c * 2 -> $c
        }
    }
    return $c
}

# -------------------------------------------------------------------------
# Producer: writes noise, maybe a fake header, and one frame into the ring
# buffer. Takes the current head and returns the new one (u8: wraps at 256).
# -------------------------------------------------------------------------
@emit_frame($ring: ptr ram u8, $head: u8, $rng: ptr ram u16) -> u8 {
    ram mut $h: u8 = $head

    # 0..3 bytes of line noise
    ram imut $noise: u8 = @rnd8($rng) & 3
    loop 0..$noise -> $k {
        @rnd8($rng) -> *($ring + $h)
        1 ->+ $h
    }

    # 1 in 16: header with an invalid LEN
    ? (@rnd8($rng) & 15) == 0 {
        SYNC -> *($ring + $h)
        1 ->+ $h
        0xFF -> *($ring + $h)
        1 ->+ $h
    }

    ram imut $len: u8 = (@rnd8($rng) & 15) + 4
    ram imut $type: u8 = @rnd8($rng) % 6
    ram imut $bad: bool = (@rnd8($rng) & 7) == 0
    ram imut $mid: u8 = $len / 2

    SYNC -> *($ring + $h)
    1 ->+ $h
    $len -> *($ring + $h)
    1 ->+ $h
    $type -> *($ring + $h)
    1 ->+ $h

    ram mut $crc: u16 = @crc_byte(@crc_byte(0xFFFF, $len), $type)
    loop 0..$len -> $i {
        ram mut $b: u8 = @rnd8($rng)
        @crc_byte($crc, $b) -> $crc
        ? $bad && $i == $mid {
            0x10 ->^ $b
        }
        $b -> *($ring + $h)
        1 ->+ $h
    }
    $crc / 256 -> *($ring + $h)
    1 ->+ $h
    $crc & 0xFF -> *($ring + $h)
    1 ->+ $h
    return $h
}

# -------------------------------------------------------------------------
# Parser: consumes one byte. Returns 0, or 1 + TYPE when a valid frame with
# a handler arrived.
# -------------------------------------------------------------------------
@feed($b: u8, $ps: ptr ram u8, $cr: ptr ram u16, $buf: ptr ram u8, $cnt: ptr ram u16) -> u8 {
    switch *$ps {
        S_HUNT -> {
            ? $b == SYNC {
                S_LEN -> *$ps
            }
        }
        S_LEN -> {
            ? $b != 0 && $b <= MAXLEN {
                $b -> *($ps + 1)
                @crc_byte(0xFFFF, $b) -> *$cr
                S_TYPE -> *$ps
            } : {
                1 ->+ *($cnt + 2)
                S_HUNT -> *$ps
            }
        }
        S_TYPE -> {
            $b -> *($ps + 2)
            @crc_byte(*$cr, $b) -> *$cr
            0 -> *($ps + 3)
            S_PAY -> *$ps
        }
        S_PAY -> {
            ram imut $idx: u8 = *($ps + 3)
            $b -> *($buf + $idx)
            @crc_byte(*$cr, $b) -> *$cr
            $idx + 1 -> *($ps + 3)
            ? $idx + 1 == *($ps + 1) {
                S_CRCH -> *$ps
            }
        }
        S_CRCH -> {
            ram imut $w: u16 = $b
            $w * 256 -> *($cr + 1)
            S_CRCL -> *$ps
        }
        * -> {
            S_HUNT -> *$ps
            ? (*($cr + 1) | $b) != *$cr {
                1 ->+ *($cnt + 1)
                return 0
            }
            ram imut $type: u8 = *($ps + 2)
            ? $type >= NTYPES {
                1 ->+ *($cnt + 3)
                return 0
            }
            1 ->+ *$cnt
            return $type + 1
        }
    }
    return 0
}

# -------------------------------------------------------------------------
# Handler 0: statistics with a recursive (Lomuto) quicksort over [lo, hi).
# -------------------------------------------------------------------------
@qsort8($a: ptr ram u8, $lo: u8, $hi: u8) {
    ? $hi - $lo < 2 {
        return
    }
    ram imut $last: u8 = $hi - 1
    ram imut $pivot: u8 = *($a + $last)
    ram mut $i: u8 = $lo
    loop $lo..$last -> $j {
        ram imut $x: u8 = *($a + $j)
        ? $x < $pivot {
            *($a + $i) -> *($a + $j)
            $x -> *($a + $i)
            1 ->+ $i
        }
    }
    *($a + $i) -> *($a + $last)
    $pivot -> *($a + $i)
    @qsort8($a, $lo, $i)
    @qsort8($a, $i + 1, $hi)
}

@h_stats($d: ptr ram u8, $n: u8) -> u16 {
    ram mut $t: u8[20] = 0
    loop 0..$n -> $i {
        *($d + $i) -> $t[$i]
    }
    @qsort8(&$t, 0, $n)
    ram mut $w: u16 = 0
    loop 0..$n -> $i {
        ram imut $v: u16 = $t[$i]
        ram imut $k: u16 = $i + 1
        $v * $k ->+ $w
    }
    ram imut $med: u16 = $t[$n / 2]
    ram imut $range: u16 = $t[$n - 1] - $t[0]
    return $w ^ ($med * 256 + $range)
}

# -------------------------------------------------------------------------
# Handler 1: stack virtual machine.
#   op = b & 7, arg = b / 8
#   0 PUSH arg | 1 ADD | 2 SUB | 3 MUL | 4 DUP | 5 SWAP
#   6 DIVMOD (a b -> a/b a%b, signed) | 7 NEG
# An operation without enough operands (or a divide by zero) faults.
# -------------------------------------------------------------------------
@h_vm($d: ptr ram u8, $n: u8) -> u16 {
    ram mut $s: i16[8] = 0
    ram mut $sp: u8 = 0
    ram mut $faults: u8 = 0
    loop 0..$n -> $i {
        ram imut $b: u8 = *($d + $i)
        switch $b & 7 {
            0 -> {
                ? $sp < 8 {
                    ram imut $v: i16 = $b / 8
                    $v -> $s[$sp]
                    1 ->+ $sp
                } : {
                    1 ->+ $faults
                }
            }
            1 -> {
                ? $sp >= 2 {
                    $s[$sp - 2] + $s[$sp - 1] -> $s[$sp - 2]
                    1 ->- $sp
                } : {
                    1 ->+ $faults
                }
            }
            2 -> {
                ? $sp >= 2 {
                    $s[$sp - 2] - $s[$sp - 1] -> $s[$sp - 2]
                    1 ->- $sp
                } : {
                    1 ->+ $faults
                }
            }
            3 -> {
                ? $sp >= 2 {
                    $s[$sp - 2] * $s[$sp - 1] -> $s[$sp - 2]
                    1 ->- $sp
                } : {
                    1 ->+ $faults
                }
            }
            4 -> {
                ? $sp >= 1 && $sp < 8 {
                    $s[$sp - 1] -> $s[$sp]
                    1 ->+ $sp
                } : {
                    1 ->+ $faults
                }
            }
            5 -> {
                ? $sp >= 2 {
                    ram imut $x: i16 = $s[$sp - 1]
                    $s[$sp - 2] -> $s[$sp - 1]
                    $x -> $s[$sp - 2]
                } : {
                    1 ->+ $faults
                }
            }
            6 -> {
                ? $sp >= 2 {
                    ram imut $a: i16 = $s[$sp - 2]
                    ram imut $c: i16 = $s[$sp - 1]
                    ? $c == -1 {
                        0 - $a -> $s[$sp - 2]
                        0 -> $s[$sp - 1]
                    } : {
                        ? $c != 0 {
                            $a / $c -> $s[$sp - 2]
                            $a % $c -> $s[$sp - 1]
                        } : {
                            1 ->+ $faults
                        }
                    }
                } : {
                    1 ->+ $faults
                }
            }
            * -> {
                ? $sp >= 1 {
                    0 - $s[$sp - 1] -> $s[$sp - 1]
                } : {
                    1 ->+ $faults
                }
            }
        }
    }
    ram mut $top: u16 = 0
    ? $sp != 0 {
        $s[$sp - 1] -> $top
    }
    ram imut $sp16: u16 = $sp
    ram imut $f16: u16 = $faults
    return $top + $sp16 * 4096 + $f16 * 256
}

# -------------------------------------------------------------------------
# Handler 2: 2-pole IIR filter, fixed point /16.
#   y = (4x + 20 y1 - 8 y2) / 16      (poles at r = 0.707; DC gain 1)
# |x| <= 128 and |y| stays below ~400: fits 16 bits with room to spare.
# -------------------------------------------------------------------------
@h_dsp($d: ptr ram u8, $n: u8) -> u16 {
    ram mut $y1: i16 = 0
    ram mut $y2: i16 = 0
    ram mut $peak: i16 = 0
    ram mut $energy: i16 = 0
    ram mut $zc: u8 = 0
    ram mut $pneg: u8 = 0
    loop 0..$n -> $i {
        ram mut $x: i16 = *($d + $i)
        $x - 128 -> $x
        ram imut $y: i16 = ($x * 4 + $y1 * 20 - $y2 * 8) / 16
        $y1 -> $y2
        $y -> $y1
        ram mut $ay: i16 = $y
        ram mut $neg: u8 = 0
        ? $y < 0 {
            0 - $y -> $ay
            1 -> $neg
        }
        $ay ->+ $energy
        ? $ay > $peak {
            $ay -> $peak
        }
        ? $neg != $pneg {
            1 ->+ $zc
        }
        $neg -> $pneg
    }
    ram imut $e16: u16 = $energy
    ram imut $z16: u16 = $zc
    ram imut $p16: u16 = $peak
    return ($e16 + $z16 * 256) ^ $p16
}

# -------------------------------------------------------------------------
# Handler 3: integer square root (bitwise) and recursive GCD.
# -------------------------------------------------------------------------
@isqrt16($v0: u16) -> u8 {
    ram mut $v: u16 = $v0
    ram mut $res: u16 = 0
    ram mut $bit: u16 = 16384
    loop 0..8 -> $k {
        ram imut $t: u16 = $res + $bit
        ? $v >= $t {
            $v - $t -> $v
            $res / 2 + $bit -> $res
        } : {
            $res / 2 -> $res
        }
        $bit / 4 -> $bit
    }
    return $res & 0xFF
}

@gcd16($a: u16, $b: u16) -> u16 {
    ? $b == 0 {
        return $a
    }
    return @gcd16($b, $a % $b)
}

@h_math($d: ptr ram u8, $n: u8) -> u16 {
    ram mut $acc: u16 = 0
    ram mut $gx: u16 = 0
    ram mut $prev: u16 = 360
    loop 0..$n / 2 -> $i {
        ram imut $hi: u16 = *($d + $i * 2)
        ram imut $lo: u16 = *($d + $i * 2 + 1)
        ram imut $v: u16 = $hi * 256 + $lo
        @isqrt16($v) ->+ $acc
        @gcd16($v, $prev) ->^ $gx
        $v -> $prev
    }
    return ($acc * 16) ^ $gx
}

# -------------------------------------------------------------------------
# Handler 4: Fletcher-16.
# -------------------------------------------------------------------------
@h_fletcher($d: ptr ram u8, $n: u8) -> u16 {
    ram mut $s1: u16 = 0
    ram mut $s2: u16 = 0
    loop 0..$n -> $i {
        ($s1 + *($d + $i)) % 255 -> $s1
        ($s2 + $s1) % 255 -> $s2
    }
    return $s2 * 256 + $s1
}

# -------------------------------------------------------------------------
# Final mix: seven 16-bit arguments (14 bytes) do not fit in the argument
# registers (r24..r16); the rest goes on the stack.
# -------------------------------------------------------------------------
@mix7($a: u16, $b: u16, $c: u16, $d: u16, $e: u16, $f: u16, $g: u16) -> u16 {
    ram imut $l: u16 = ($a ^ ($b * 3)) + $c * 5 - $d
    ram imut $r: u16 = $e * 7 + $f * 11 + $g
    return $l ^ $r
}

@main {
    # Dispatch table indexed by TYPE
    ram mut $handlers: fn(ptr ram u8, u8) -> u16[5] = &@h_stats
    &@h_vm -> $handlers[1]
    &@h_dsp -> $handlers[2]
    &@h_math -> $handlers[3]
    &@h_fletcher -> $handlers[4]

    # State
    ram mut $ring: u8[256] = 0
    ram mut $buf: u8[20] = 0
    ram mut $ps: u8[4] = 0
    ram mut $cr: u16[2] = 0
    ram mut $cnt: u16[4] = 0

    ram imut $s: u8 = %GPIOR2
    ram imut $s16: u16 = $s
    ram mut $rng: u16 = 0xACE1 ^ ($s16 * 257)
    ram mut $head: u8 = 0
    ram mut $tail: u8 = 0
    ram mut $digest: u16 = 0

    loop 0..NFRAMES -> $k {
        @emit_frame(&$ring, $head, &$rng) -> $head
        ram imut $avail: u8 = $head - $tail
        loop 0..$avail -> $j {
            ram imut $ev: u8 = @feed($ring[$tail], &$ps, &$cr, &$buf, &$cnt)
            1 ->+ $tail
            ? $ev != 0 {
                ram imut $type: u8 = $ev - 1
                ram imut $r: u16 = @$handlers[$type](&$buf, $ps[1])
                $digest * 31 + $r + $type -> $digest
            }
        }
    }

    ram imut $st: u16 = $ps[0]
    ram imut $out: u16 = @mix7($digest, $cnt[0], $cnt[1], $cnt[2], $cnt[3], $st, $rng)
    $out & 0xFF -> %GPIOR0
    $out / 256 -> %GPIOR1
    loop * { }
}
