# Copyright 2026 The ik8b Authors.
#
# Exercises scalar promotion of address-taken locals, path jump threading and
# loop pointer rebasing together:
#  * @step updates a state machine through pointers; once inlined into its
#    caller the state lives in registers and each case jumps straight to the
#    next case (threading through the loop header);
#  * @bsort walks an array with a pointer, reading a[j-1] and a[j] and storing
#    both on a swap (post-increment / pre-decrement rebasing);
#  * @find leaves its loop early, so its pointer must not be rebased.
# Inputs pass through a function pointer so nothing folds. RAM-only.

@id8($x: u8) -> u8 { return $x }

@step($st: ptr ram u8, $acc: ptr ram u16, $b: u8) {
    switch *$st {
        0 -> {
            ? $b == 0x55 { 1 -> *$st }
        }
        1 -> {
            *$acc + $b -> *$acc
            2 -> *$st
        }
        2 -> {
            *$acc * 3 + $b -> *$acc
            0 -> *$st
        }
        * -> { 0 -> *$st }
    }
}

@bsort($a: ptr ram u8, $n: u8) {
    loop 0..$n -> $i {
        loop 1..$n -> $j {
            ram imut $x: u8 = *($a + $j - 1)
            ram imut $y: u8 = *($a + $j)
            ? $x > $y {
                $y -> *($a + $j - 1)
                $x -> *($a + $j)
            }
        }
    }
}

@find($a: ptr ram u8, $n: u8, $v: u8) -> u8 {
    loop 0..$n -> $i {
        ? *($a + $i) == $v { return $i }
    }
    return 255
}

@main {
    ram mut $ok: u8 = 1
    ram imut $q: fn(u8) -> u8 = &@id8

    # State machine: bytes 55 07 09 | 55 01 02 -> acc = ((0+7)*3+9) then +1, *3+2.
    ram mut $st: u8 = 0
    ram mut $acc: u16 = 0
    ram mut $in: u8[8] = 0
    @$q(0x55) -> $in[0]
    @$q(7) -> $in[1]
    @$q(9) -> $in[2]
    @$q(0x55) -> $in[3]
    @$q(1) -> $in[4]
    @$q(2) -> $in[5]
    @$q(0x11) -> $in[6]
    @$q(0x55) -> $in[7]
    loop 0..8 -> $k {
        @step(&$st, &$acc, $in[$k])
    }
    ? $acc != 95 { 10 -> $ok }
    ? $st != 1 { 11 -> $ok }

    # Bubble sort of 12 pseudo-random bytes.
    ram mut $a: u8[12] = 0
    ram imut $s: u8 = @$q(91)
    loop 0..12 -> $i {
        ($i * 37 + $s) & 0xFF -> $a[$i]
    }
    @bsort(&$a, 12)
    loop 1..12 -> $i {
        ? $a[$i - 1] > $a[$i] { 12 -> $ok }
    }
    ram mut $sum: u16 = 0
    loop 0..12 -> $i { $sum + $a[$i] -> $sum }
    # sum of (i*37+91) & 0xFF for i in 0..12
    ? $sum != 1742 { 13 -> $ok }

    # Early exit keeps the pointer exact.
    ? @find(&$a, 12, $a[5]) != 5 { 14 -> $ok }
    ? @find(&$a, 12, 0) != 255 { 15 -> $ok }

    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
