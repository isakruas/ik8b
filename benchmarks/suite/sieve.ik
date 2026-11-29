@sieve($c: ptr ram u8, $n: u8) -> u8 {
    ram mut $cnt: u8 = 0
    loop 0..$n -> $i {
        0 -> *($c + $i)
    }
    loop 2..$n -> $i {
        ram imut $z: u8 = *($c + $i)
        ? $z == 0 {
            1 ->+ $cnt
            ram mut $j: u16 = $i * $i
            ? $j < $n {
                ram imut $m: u16 = ($n - $j + $i - 1) / $i
                loop 0..$m -> $k {
                    1 -> *($c + $j)
                    $i ->+ $j
                }
            }
        }
    }
    return $cnt
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $c: u8[250] = 0
    ram imut $r: u8 = @sieve(&$c, 250 - ($s & 7))
    $r -> %GPIOR0
    0 -> %GPIOR1
    loop * { }
}
