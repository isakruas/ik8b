target attiny13a
@main {
    flash imut $t: u8[1200] = 1
    ram mut $x: u8 = $t[@id(3)]
    loop * {}
}
@id($v: u8) -> u8 {
    return $v
}
