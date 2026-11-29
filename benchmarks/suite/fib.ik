@fib($n: u8) -> u16 {
    ram mut $a: u16 = 0
    ram mut $b: u16 = 1
    loop 0..$n -> $i {
        ram imut $t: u16 = $a + $b
        $b -> $a
        $t -> $b
    }
    return $a
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $acc: u16 = 0
    loop 0..40 -> $k {
        $acc + @fib(($k + $s) & 31) -> $acc
    }
    $acc & 0xFF -> %GPIOR0
    $acc / 256 -> %GPIOR1
    loop * { }
}
