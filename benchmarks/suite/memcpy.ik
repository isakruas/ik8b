@cpy($d: ptr ram u8, $s: ptr ram u8, $n: u8) {
    loop 0..$n -> $i {
        *($s + $i) -> *($d + $i)
    }
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $a: u8[100] = 0
    ram mut $b: u8[100] = 0
    loop 0..100 -> $i {
        ($i + $s) & 0xFF -> $a[$i]
    }
    loop 0..10 -> $r {
        @cpy(&$b, &$a, 100)
        @cpy(&$a, &$b, 100)
        $r ->+ $a[$r]
    }
    ram mut $acc: u16 = 0
    loop 0..100 -> $i {
        ($a[$i] ^ $b[$i]) ->+ $acc
    }
    $acc & 0xFF -> %GPIOR0
    $acc / 256 -> %GPIOR1
    loop * { }
}
