# Copyright 2026 The ik8b Authors.
#
# Indirect calls with 16-bit values: the return type and the parameter types
# come from the `fn(...) -> R` type of the pointer, not from a default of u8.
# Also covers `@$table[i](...)` and range bounds written without spaces.
# RAM-only so it runs across all cores.

@scale($x: u8) -> u16 {
    ram imut $w: u16 = $x
    return $w * 300
}
@addw($a: u16, $b: u16) -> u16 { return $a + $b }
@subw($a: u16, $b: u16) -> u16 { return $a - $b }
@neg16($x: i16) -> i16 { return 0 - $x }

@main {
    ram mut $ok: u8 = 1

    # u16 return through a pointer: 7 * 300 = 2100 (0x0834), high byte kept.
    ram imut $f: fn(u8) -> u16 = &@scale
    ram mut $r: u16 = @$f(7)
    ? $r != 2100 { 10 -> $ok }

    # Literal arguments widen to the u16 parameters: 200 + 100 = 300.
    ram imut $g: fn(u16, u16) -> u16 = &@addw
    @$g(200, 100) -> $r
    ? $r != 300 { 11 -> $ok }

    # Signed 16-bit return.
    ram imut $h: fn(i16) -> i16 = &@neg16
    ram imut $n: i16 = @$h(1000)
    ? $n != -1000 { 12 -> $ok }

    # Call straight through an element of a function-pointer array.
    ram mut $ops: fn(u16, u16) -> u16[2] = &@addw
    &@subw -> $ops[1]
    @$ops[1](5000, 1000) -> $r
    ? $r != 4000 { 13 -> $ok }
    ram mut $sum: u16 = 0
    loop 0..2 -> $i {
        @$ops[$i](1000, 1) ->+ $sum
    }
    ? $sum != 2000 { 14 -> $ok }

    # Range bounds without spaces around `..`, and `/` right after a name.
    ram imut $lo: u8 = 2
    ram imut $hi: u8 = 6
    ram mut $cnt: u8 = 0
    loop $lo..$hi -> $j {
        1 ->+ $cnt
    }
    ? $cnt != 4 { 15 -> $ok }
    ? $hi/2 != 3 { 16 -> $ok }

    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
