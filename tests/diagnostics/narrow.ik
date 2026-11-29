target atmega328p
@main {
    ram mut $w: u16 = 0x1234
    ram mut $n: u8 = 0
    $w -> $n
    loop * { }
}
