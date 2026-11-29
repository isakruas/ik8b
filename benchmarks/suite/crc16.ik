@crc16($data: ptr ram u8, $len: u16) -> u16 {
    ram mut $crc: u16 = 0xFFFF
    loop 0..$len -> $i {
        ram imut $val: u8 = *($data + $i)
        $crc ^ $val -> $crc
        loop 0..8 -> $bit {
            ram imut $odd: u16 = $crc & 1
            $crc / 2 -> $crc
            ? $odd != 0 {
                $crc ^ 0xA001 -> $crc
            }
        }
    }
    return $crc
}
@main {
    ram imut $s: u8 = %GPIOR2
    ram mut $buf: u8[64] = 0
    loop 0..64 -> $i {
        $i * 37 + $s -> $buf[$i]
    }
    ram imut $r: u16 = @crc16(&$buf, 64)
    $r & 0xFF -> %GPIOR0
    $r / 256 -> %GPIOR1
    loop * { }
}
