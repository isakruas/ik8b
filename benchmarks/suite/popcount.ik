@popc($d: ptr ram u8, $n: u8) -> u16 {
    ram mut $t: u16 = 0
    loop 0..$n -> $i {
        ram mut $v: u8 = *($d + $i)
        loop 0..8 -> $b {
            ($v & 1) ->+ $t
            $v / 2 -> $v
        }
    }
    return $t
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $a: u8[64] = 0
    loop 0..64 -> $i {
        ($i * 37 + $s) & 0xFF -> $a[$i]
    }
    ram imut $r: u16 = @popc(&$a, 64)
    $r & 0xFF -> %GPIOR0
    $r / 256 -> %GPIOR1
    loop * { }
}
