@digsum($v0: u16, $out: ptr ram u8) -> u8 {
    ram mut $v: u16 = $v0
    ram mut $s: u8 = 0
    loop 0..5 -> $k {
        ram imut $d: u8 = ($v % 10) & 0xFF
        $v / 10 -> $v
        ($d + 48) & 0xFF -> *($out + $k)
        $d ->+ $s
    }
    return $s
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $buf: u8[5] = 0
    ram mut $acc: u16 = 0
    loop 0..24 -> $k {
        ram imut $x: u16 = $k
        @digsum($x * 2731 + $s, &$buf) ->+ $acc
        $buf[0] ->+ $acc
    }
    $acc & 0xFF -> %GPIOR0
    $acc / 256 -> %GPIOR1
    loop * { }
}
