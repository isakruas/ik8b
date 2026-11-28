target atmega328p
@main {
    ram mut $b: u8[4] = 0
    7 -> $b[9]
    loop * { }
}
