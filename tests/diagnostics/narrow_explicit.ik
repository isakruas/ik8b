target atmega328p
@main {
    ram mut $w: u16 = 0x1234
    ram mut $n: u8 = 0
    ram imut $lo: u8 = $w
    $w & 0xFF -> $n
    $w / 256 -> $n
    $w % 10 -> $n
    loop * { }
}
