// Copyright 2026 The ik8b Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Coverage-guided fuzzing of the whole compiler front to back: any input
//! must be either compiled or rejected with a diagnostic. A panic, an
//! overflow trap, a stack overflow or a hang is a bug.
//!
//! The first input byte selects the optimization level (-O0..-O3); the rest
//! is the source. A source without a `target` line gets one prepended, so
//! the fuzzer does not have to rediscover it.

#![no_main]

use ik8b::{codegen, devices, lexer, parser};
use libfuzzer_sys::fuzz_target;
use std::sync::atomic::Ordering;

fuzz_target!(|data: &[u8]| {
    let Some((&lvl, rest)) = data.split_first() else { return };
    let Ok(src) = std::str::from_utf8(rest) else { return };
    if src.len() > 16 * 1024 {
        return;
    }
    let src = if src.contains("target ") { src.to_string() } else { format!("target atmega328p\n{src}") };
    codegen::mid::OPT_LEVEL.store(lvl % 4, Ordering::Relaxed);

    let Ok(tokens) = lexer::Lexer::new(&src).tokenize() else { return };
    let mut p = parser::Parser::new(tokens);
    let Ok(ast) = p.parse() else { return };
    let Some(device) = devices::lookup_device(p.active_target.trim()) else { return };
    let mut cg = codegen::CodeGenerator::new();
    cg.target_core = device.core.clone();
    cg.set_sram_start(device.sram_start);
    cg.set_device_name(device.name);
    let Ok(insts) = cg.compile(&ast) else { return };
    let boot = p.boot_origin.unwrap_or(0);
    if boot % 2 != 0 || boot >= device.flash_size {
        return;
    }
    let _ = codegen::resolve_labels_for(&insts, (boot / 2) as i64, device.flash_size / 2);
});
