# 16-bit shifts written as multiply/divide by powers of two (7, 8, 9).
@main {
    ram mut $h: u16 = 1
    ram mut $x: u16 = 0
    loop 0..300 -> $i {
        ($x * 75 + 74) -> $x
        ($h * 31 + $x * 128) -> $h
        ($h * 31 + $x / 128) -> $h
        ($h * 31 + (($x / 512) ^ ($x * 256))) -> $h
    }
    ram mut $ok: u8 = 1
    ? $h != 50198 {
        0 -> $ok
    }
    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * { }
}
