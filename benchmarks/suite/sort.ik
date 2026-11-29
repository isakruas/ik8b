@sort($a: ptr ram u8, $n: u8) {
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
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $a: u8[48] = 0
    loop 0..48 -> $i {
        ($i * 37 + $s) & 0xFF -> $a[$i]
    }
    @sort(&$a, 48)
    ram imut $p: u16 = $a[0]
    ram imut $q: u16 = $a[47]
    ram imut $m: u16 = $a[23]
    ram imut $r: u16 = $p + $q * 3 + $m * 7
    $r & 0xFF -> %GPIOR0
    $r / 256 -> %GPIOR1
    loop * { }
}
