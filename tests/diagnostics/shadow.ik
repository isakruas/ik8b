target atmega328p
@main {
    loop 0..5 -> $q {
        ram mut $q: u16 = 100
    }
    loop * {}
}
