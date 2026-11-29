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

//! The `.ik` program suite under `cargo test`: every `tests/**/test_*.ik` is
//! compiled for one part of each core family at several optimization levels
//! and run on the built-in simulator, which must halt with R16 = 0x01 (the
//! convention the programs use to report success). `make test` runs the same
//! programs on every supported device; this is the quick cross-section.
//!
//! Parts whose memories cannot hold a program, or whose core lacks a feature
//! the program uses, reject it with a `Memory Error`; such runs are skipped,
//! as in `make test`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

/// One part per core family, plus the 22-bit-PC and no-MUL classics.
const PARTS: &[&str] = &["atmega328p", "atmega2560", "attiny85", "atxmega128a1", "avr128da48", "attiny10"];
const LEVELS: &[&str] = &["-O0", "-O2", "-O3", "-Os"];

fn programs(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            programs(&p, out);
        } else {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            if name.starts_with("test_") && name.ends_with(".ik") && name != "test_helper.ik" {
                out.push(p);
            }
        }
    }
}

/// Runs one program on one part at one level; `None` when it passes or is
/// skipped, otherwise a description of the failure.
fn run_one(root: &Path, file: &Path, part: &str, level: &str, scratch: &Path) -> Option<String> {
    let src = std::fs::read_to_string(file).unwrap();
    let body: String = src.lines().filter(|l| !l.starts_with("target ")).collect::<Vec<_>>().join("\n");
    let tag = format!(
        "{}-{}{}",
        file.file_stem().unwrap().to_string_lossy(),
        part,
        level
    );
    let ik = scratch.join(format!("{}.ik", tag));
    let hex = scratch.join(format!("{}.hex", tag));
    std::fs::write(&ik, format!("target {}\n\n{}\n", part, body)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ik8b"))
        .current_dir(root)
        .arg("run")
        .arg(&ik)
        .arg(level)
        .arg("-o")
        .arg(&hex)
        .output()
        .expect("run ik8b");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if text.contains("Memory Error:") {
        return None;
    }
    let ok = text.lines().any(|l| l.trim() == "R16 = 0x01") && !text.contains("DID NOT HALT");
    if ok && out.status.success() {
        None
    } else {
        let last: Vec<&str> = text.lines().rev().take(3).collect();
        Some(format!("{} on {} {}: {}", file.display(), part, level, last.join(" | ")))
    }
}

#[test]
fn program_suite_passes_on_every_core_family() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    programs(&root.join("tests"), &mut files);
    assert!(files.len() > 50, "found only {} test programs", files.len());

    let scratch = std::env::temp_dir().join(format!("ik8b-programs-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let mut jobs: Vec<(PathBuf, &str, &str)> = Vec::new();
    for f in &files {
        for p in PARTS {
            for l in LEVELS {
                jobs.push((f.clone(), p, l));
            }
        }
    }
    let jobs = Arc::new(Mutex::new(jobs));
    let failures = Arc::new(Mutex::new(Vec::new()));
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).min(8);
    let mut handles = Vec::new();
    for _ in 0..threads {
        let (jobs, failures, root, scratch) = (jobs.clone(), failures.clone(), root.clone(), scratch.clone());
        handles.push(std::thread::spawn(move || loop {
            let job = jobs.lock().unwrap().pop();
            let Some((f, p, l)) = job else { break };
            if let Some(e) = run_one(&root, &f, p, l, &scratch) {
                failures.lock().unwrap().push(e);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    std::fs::remove_dir_all(&scratch).ok();
    let mut failures = failures.lock().unwrap().clone();
    failures.sort();
    assert!(failures.is_empty(), "{} failing runs:\n{}", failures.len(), failures.join("\n"));
}

/// Runs `source` (which names its own target) at every level of `levels`;
/// returns the failures.
fn run_source(root: &Path, scratch: &Path, tag: &str, source: &str, levels: &[&str]) -> Vec<String> {
    let mut failures = Vec::new();
    for l in levels {
        let ik = scratch.join(format!("{}{}.ik", tag, l));
        let hex = scratch.join(format!("{}{}.hex", tag, l));
        std::fs::write(&ik, source).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_ik8b"))
            .current_dir(root)
            .arg("run")
            .arg(&ik)
            .arg(l)
            .arg("-o")
            .arg(&hex)
            .output()
            .expect("run ik8b");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let ok = text.lines().any(|line| line.trim() == "R16 = 0x01") && !text.contains("DID NOT HALT");
        if !(ok && out.status.success()) {
            let last: Vec<&str> = text.lines().rev().take(3).collect();
            failures.push(format!("{} {}: {}", tag, l, last.join(" | ")));
        }
    }
    failures
}

/// Hardware registers written and read back with values that are not zero:
/// IN/OUT and SBI/CBI on general-purpose I/O registers, and LDS/STS of 8-
/// and 16-bit registers in data space. The `.ik` programs never see
/// hardware input (the simulator leaves it zero), so without this a wrong
/// register address in a read goes unnoticed.
#[test]
fn hardware_registers_round_trip() {
    // (part, two general-purpose I/O registers, a free data address)
    const PARTS_IO: &[(&str, u16, u16, u16)] = &[
        ("atmega328p", 0x3E, 0x4A, 0x0300),
        ("atmega2560", 0x3E, 0x4A, 0x0300),
        ("attiny85", 0x31, 0x32, 0x0200),
        ("atxmega128a1", 0x0000, 0x0001, 0x2100),
        ("avr128da48", 0x001C, 0x001D, 0x4100),
    ];
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let scratch = std::env::temp_dir().join(format!("ik8b-hwregs-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let mut failures = Vec::new();
    for &(part, g0, g1, m) in PARTS_IO {
        let src = format!(
            "target {part}

const %G0: u8 = 0x{g0:04X}
const %G1: u8 = 0x{g1:04X}
const %M8: u8 = 0x{m:04X}
const %M16: u16 = 0x{m2:04X}

@main {{
    ram mut $ok: u8 = 1
    0x5A -> %G0
    (%G0 | 0x80) -> %G0
    (%G0 & 0xFD) -> %G0
    ? %G0 != 0xD8 {{ 0 -> $ok }}
    0xA5 -> %G1
    (%G1 & 0x7F) -> %G1
    ? %G1 != 0x25 {{ 0 -> $ok }}
    0x3C -> %M8
    ? %M8 != 0x3C {{ 0 -> $ok }}
    0xBEEF -> %M16
    ram imut $w: u16 = %M16
    ? $w != 0xBEEF {{ 0 -> $ok }}
    ram mut $res_arr: u8[1] = 0
    $ok -> $res_arr[0]
    loop * {{ }}
}}
",
            m2 = m + 2
        );
        failures.extend(run_source(&root, &scratch, &format!("hwregs-{}", part), &src, &["-O0", "-O1", "-O2", "-O3", "-Os"]));
    }
    std::fs::remove_dir_all(&scratch).ok();
    assert!(failures.is_empty(), "{} failing runs:\n{}", failures.len(), failures.join("\n"));
}

/// The interrupt-driven programs in `tests/interrupts` (timer interrupts
/// raised by the simulator's peripheral model), at every level.
#[test]
fn interrupt_programs_pass() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let scratch = std::env::temp_dir().join(format!("ik8b-irq-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let mut failures = Vec::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(root.join("tests/interrupts"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().map_or(false, |x| x == "ik"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    for f in &files {
        let src = std::fs::read_to_string(f).unwrap();
        let tag = format!("irq-{}", f.file_stem().unwrap().to_string_lossy());
        failures.extend(run_source(&root, &scratch, &tag, &src, &["-O0", "-O1", "-O2", "-O3", "-Os"]));
    }
    std::fs::remove_dir_all(&scratch).ok();
    assert!(failures.is_empty(), "{} failing runs:\n{}", failures.len(), failures.join("\n"));
}
