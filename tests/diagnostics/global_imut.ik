target atmega328p
ram imut $k: u8 = 1
@main {
    2 -> $k
    loop * {}
}
