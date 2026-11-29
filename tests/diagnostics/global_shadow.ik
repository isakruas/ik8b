target atmega328p
ram mut $t: u8 = 1
@main {
    ram mut $t: u8 = 2
    loop * {}
}
