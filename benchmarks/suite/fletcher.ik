@fletcher16($d: ptr ram u8, $n: u8) -> u16 {
    ram mut $s1: u16 = 0
    ram mut $s2: u16 = 0
    loop 0..$n -> $i {
        ram imut $v: u16 = *($d + $i)
        ($s1 + $v) % 255 -> $s1
        ($s2 + $s1) % 255 -> $s2
    }
    return $s2 * 256 | $s1
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $a: u8[64] = 0
    loop 0..64 -> $i {
        ($i * 37 + $s) & 0xFF -> $a[$i]
    }
    ram imut $r: u16 = @fletcher16(&$a, 64)
    $r & 0xFF -> %GPIOR0
    $r / 256 -> %GPIOR1
    loop * { }
}
