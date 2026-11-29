# Variant for ik8b releases before element-scaled pointer arithmetic:
# `ptr ram u16` offsets are written in bytes.
@mm($a: ptr ram u8, $b: ptr ram u8, $c: ptr ram u16) {
    loop 0..6 -> $i {
        loop 0..6 -> $j {
            ram mut $s: u16 = 0
            loop 0..6 -> $k {
                ram imut $x: u16 = *($a + $i * 6 + $k)
                ram imut $y: u16 = *($b + $k * 6 + $j)
                $x * $y ->+ $s
            }
            $s -> *($c + ($i * 6 + $j) * 2)
        }
    }
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $a: u8[36] = 0
    ram mut $b: u8[36] = 0
    ram mut $c: u16[36] = 0
    loop 0..36 -> $i {
        ($i * 7 + $s) & 0xFF -> $a[$i]
        ($i * 11 + 3) & 0xFF -> $b[$i]
    }
    @mm(&$a, &$b, &$c)
    ram mut $acc: u16 = 0
    loop 0..36 -> $i {
        ($c[$i] + $i) ->^ $acc
    }
    $acc & 0xFF -> %GPIOR0
    $acc / 256 -> %GPIOR1
    loop * { }
}
