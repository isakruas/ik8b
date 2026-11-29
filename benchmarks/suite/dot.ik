@dot($a: ptr ram u8, $b: ptr ram u8, $n: u8) -> u16 {
    ram mut $s: u16 = 0
    loop 0..$n -> $i {
        ram imut $x: u16 = *($a + $i)
        ram imut $y: u16 = *($b + $i)
        $s + $x * $y -> $s
    }
    return $s
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $a: u8[64] = 0
    ram mut $b: u8[64] = 0
    loop 0..64 -> $i {
        ($i * 37 + $s) & 0xFF -> $a[$i]
        ($i * 13 + 5) & 0xFF -> $b[$i]
    }
    ram imut $r: u16 = @dot(&$a, &$b, 64)
    $r & 0xFF -> %GPIOR0
    $r / 256 -> %GPIOR1
    loop * { }
}
