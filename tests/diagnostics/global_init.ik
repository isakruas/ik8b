target atmega328p
ram mut $n: u8 = @f()
@f() -> u8 {
    return 1
}
@main {
    loop * {}
}
