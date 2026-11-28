target atmega328p
@f($a: u8) -> u8 {
    return $a
}
@main {
    ram mut $x: u8 = @f(1, 2)
    loop * { }
}
