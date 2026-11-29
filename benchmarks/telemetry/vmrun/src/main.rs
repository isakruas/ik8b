// Copyright 2026 The ik8b Authors.
//
// vmrun <file.hex> <seed> [--prof <out.txt>]
//
// Loads an Intel HEX into ik8bvm as an ATmega328P, stores <seed> in GPIOR2
// (data address 0x4B) before the first instruction, runs until the program
// halts on its final self-loop, and prints the cycle count and the 16-bit
// result GPIOR1:GPIOR0.
//
// With --prof, cycles are attributed to the function that executes them
// (tracked through CALL/RCALL/ICALL and RET) and written as "entry cycles"
// lines, entry being the function's byte address in flash.
use ik8bvm::core::AvrVm;
use ik8bvm::devices::AVR_DEVICE_TABLE;
use std::collections::HashMap;

fn parse_u8(s: &str) -> u8 {
    match s.strip_prefix("0x") {
        Some(h) => u8::from_str_radix(h, 16).expect("seed"),
        None => s.parse().expect("seed"),
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 {
        eprintln!("usage: vmrun <file.hex> <seed> [--prof <out.txt>]");
        std::process::exit(1);
    }
    let seed = parse_u8(&a[2]);
    let dev = AVR_DEVICE_TABLE.iter().find(|d| d.name == "atmega328p").unwrap();
    let mut vm = AvrVm::new(dev.name.to_string(), dev.core, dev.flash_bytes, dev.sram_bytes, dev.eeprom_bytes, dev.sram_start);
    vm.sp = dev.ram_end as u16;
    ik8bvm::hw::load_hex(&mut vm, &a[1]).expect("load hex");
    vm.write_data(0x4B, seed);

    let prof = a.len() > 4 && a[3] == "--prof";
    let mut hist: HashMap<u32, u64> = HashMap::new();
    // (function entry, SP expected after its RET)
    let mut stack: Vec<(u32, u16)> = vec![(0, 0)];
    let mut steps: u64 = 0;
    while vm.running && steps < 100_000_000 {
        let (pc, c0, sp0) = (vm.pc, vm.cycles, vm.sp);
        let w = vm.flash_word(pc);
        vm.step();
        steps += 1;
        if prof {
            let cur = stack.last().unwrap().0;
            *hist.entry(cur).or_insert(0) += vm.cycles - c0;
            let is_call = (w & 0xF000) == 0xD000 || w == 0x9509 || (w & 0xFE0E) == 0x940E;
            let is_ret = w == 0x9508 || w == 0x9518;
            if is_call && vm.sp == sp0.wrapping_sub(2) {
                stack.push((vm.pc, sp0));
            } else if is_ret && stack.len() > 1 {
                stack.pop();
            } else if (w & 0xF000) == 0xC000 && stack.len() > 1 {
                // A far RJMP out of the current function is a tail call.
                let tgt = vm.pc;
                if tgt < cur || (tgt as i64 - pc as i64).abs() > 0x400 {
                    let sp = stack.pop().unwrap().1;
                    stack.push((tgt, sp));
                }
            }
        }
    }
    let lo = vm.read_data(0x3E) as u16;
    let hi = vm.read_data(0x4A) as u16;
    println!("cycles={} out={:04X}", vm.cycles, hi * 256 + lo);
    if prof {
        let mut v: Vec<_> = hist.into_iter().collect();
        v.sort();
        let s: String = v.iter().map(|(p, c)| format!("{:x} {}\n", p, c)).collect();
        std::fs::write(&a[4], s).expect("write profile");
    }
}
