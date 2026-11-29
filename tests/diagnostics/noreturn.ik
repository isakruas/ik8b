target atmega328p
@f($a: u8) -> u8 {
    ? $a > 3 {
        return 1
    }
}
@main {
    ram mut $x: u8 = @f(1)
    loop * { }
}
