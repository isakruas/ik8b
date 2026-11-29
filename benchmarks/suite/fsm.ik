@fsm($d: ptr ram u8, $n: u8) -> u16 {
    ram mut $st: u8 = 0
    ram mut $nums: u16 = 0
    ram mut $words: u16 = 0
    ram mut $dig: u16 = 0
    loop 0..$n -> $i {
        ram imut $c: u8 = *($d + $i) & 63
        ram mut $cls: u8 = 0
        ? $c < 10 {
            1 -> $cls
        } : {
            ? $c < 36 {
                2 -> $cls
            }
        }
        switch $st {
            0 -> {
                ? $cls == 1 {
                    1 -> $st
                    1 ->+ $nums
                    $c ->+ $dig
                } : {
                    ? $cls == 2 {
                        2 -> $st
                        1 ->+ $words
                    }
                }
            }
            1 -> {
                ? $cls == 1 {
                    $c ->+ $dig
                } : {
                    ? $cls == 2 {
                        2 -> $st
                        1 ->+ $words
                    } : {
                        0 -> $st
                    }
                }
            }
            * -> {
                ? $cls == 1 {
                    1 -> $st
                    1 ->+ $nums
                    $c ->+ $dig
                } : {
                    ? $cls == 0 {
                        0 -> $st
                    }
                }
            }
        }
    }
    return $nums * 256 + $words + $dig
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $a: u8[128] = 0
    ram mut $x: u8 = $s | 1
    loop 0..128 -> $i {
        ($x * 5 + 17) & 0xFF -> $x
        $x -> $a[$i]
    }
    ram imut $r: u16 = @fsm(&$a, 128)
    $r & 0xFF -> %GPIOR0
    $r / 256 -> %GPIOR1
    loop * { }
}
