@xs($x0: u16) -> u16 {
    ram mut $x: u16 = $x0
    ($x * 128) ->^ $x
    ($x / 512) ->^ $x
    ($x * 256) ->^ $x
    return $x
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $x: u16 = $s
    1 ->+ $x
    ram mut $acc: u16 = 0
    loop 0..200 -> $k {
        @xs($x) -> $x
        $x ->+ $acc
    }
    ram imut $r: u16 = $acc ^ $x
    $r & 0xFF -> %GPIOR0
    $r / 256 -> %GPIOR1
    loop * { }
}
