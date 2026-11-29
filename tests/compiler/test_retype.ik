# Copyright 2026 The ik8b Authors.
#
# A value keeps the signedness of the variable it is stored in: an i8/i16
# expression assigned to a u8/u16 variable widens, compares and divides as
# unsigned afterwards (and the other way round). Inputs pass through a
# function pointer so they are not folded. RAM-only so it runs across all cores.

@id8($x: i8) -> i8 { return $x }
@id16($x: i16) -> i16 { return $x }

@main {
    ram mut $ok: u8 = 1
    ram imut $q: fn(i8) -> i8 = &@id8
    ram imut $p: fn(i16) -> i16 = &@id16

    # i8 -> u8 variable -> i16: zero-extends (200, not -56).
    ram imut $b: u8 = @$q(-56) & 0xFF
    ram imut $z: i16 = $b
    ? $z != 200 { 10 -> $ok }
    ? $z / 8 != 25 { 11 -> $ok }

    # Same through an assignment.
    ram mut $c: u8 = 0
    @$q(-1) -> $c
    ram imut $w: u16 = $c
    ? $w != 255 { 12 -> $ok }

    # i16 -> u16 variable: unsigned comparison and division.
    ram imut $u: u16 = @$p(-1000) & 0xFFFF
    ? $u < 100 { 13 -> $ok }
    ? $u / 2 != 32268 { 14 -> $ok }

    # u8 -> i8 variable: signed afterwards.
    ram imut $s: i8 = @$q(-3) & 0xFF
    ram imut $t: i16 = $s
    ? $t != -3 { 15 -> $ok }

    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {}
}
