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

//! Whole-program backend driver.
//!
//! Because the compiler sees every function at once, it does what a
//! separate-compilation toolchain cannot: functions are compiled callees
//! first, each one publishes exactly which registers it overwrites, and
//! callers keep values in any other register across the call with no
//! save/restore anywhere. Only functions that can genuinely be re-entered
//! (recursion, calls through pointers, code shared between `@main` and an
//! interrupt) fall back to a conventional callee-saved split and, when they
//! own memory, to a real stack frame addressed through Y.

use super::function::*;
use super::isel::{self, Ctx, Features, SlotLoc};
use super::mfin::{self, Conv, FinishEnv};
use super::mir::{self, MFunc, B, MI, PMode, X};
use super::model::{is_intrinsic_function, Pass1Inst};
use super::mra::{self, AllocEnv};
use super::mrt;
use super::types::Space;
use crate::codegen::TargetCore;
use std::collections::{HashMap, HashSet};

pub struct ProgramOut {
    /// (name, is_isr, static SRAM bytes, code) per function, in emission order.
    pub streams: Vec<(String, bool, u16, Vec<Pass1Inst>)>,
    pub sram_end: u16,
    pub eeprom_end: u16,
    pub regs_used: u32,
    pub spills: u32,
    /// Runtime helper routines the program needs.
    pub runtime: Vec<&'static str>,
    /// Human-readable assembly listing of every function.
    pub listing: String,
}

struct Graph {
    callees: HashMap<String, Vec<String>>,
    addr_taken: HashSet<String>,
}

fn call_graph(funcs: &HashMap<String, IrFunction>) -> Graph {
    let mut callees: HashMap<String, Vec<String>> = HashMap::new();
    let mut addr_taken: HashSet<String> = HashSet::new();
    let mut indirect: HashSet<String> = HashSet::new();
    for (name, f) in funcs {
        let mut cs: Vec<String> = Vec::new();
        for b in f.blocks() {
            for &inst in f.block_insts(b) {
                match f.inst_data(inst) {
                    InstData::Call { callee, .. } => {
                        if funcs.contains_key(callee) && !cs.contains(callee) {
                            cs.push(callee.clone());
                        } else if !funcs.contains_key(callee) && !is_intrinsic_function(callee) && !cs.contains(callee) {
                            cs.push(callee.clone());
                        }
                    }
                    InstData::CallIndirect { .. } => {
                        indirect.insert(name.clone());
                    }
                    InstData::SymbolAddr(s) if s.starts_with('@') => {
                        addr_taken.insert(s.clone());
                    }
                    _ => {}
                }
            }
        }
        callees.insert(name.clone(), cs);
    }
    // An indirect call may reach any address-taken function.
    let mut taken: Vec<String> = addr_taken.iter().cloned().collect();
    taken.sort();
    for name in indirect {
        let cs = callees.get_mut(&name).unwrap();
        for t in &taken {
            if !cs.contains(t) {
                cs.push(t.clone());
            }
        }
    }
    Graph { callees, addr_taken }
}

fn reach_from(g: &Graph, start: &str) -> HashSet<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut work = vec![start.to_string()];
    while let Some(x) = work.pop() {
        if let Some(cs) = g.callees.get(&x) {
            for c in cs {
                if seen.insert(c.clone()) {
                    work.push(c.clone());
                }
            }
        }
    }
    seen
}

#[allow(clippy::too_many_arguments)]
pub fn compile_program(
    funcs: &HashMap<String, IrFunction>,
    order: &[(String, bool)],
    core: TargetCore,
    sram_base: u16,
    eeprom_base: u16,
    consts: &HashMap<String, u16>,
    str_data: &HashMap<String, u16>,
    ret_addr_bytes: u8,
    eeprom: Option<crate::devices::EepromRegs>,
) -> Result<ProgramOut, String> {
    let feat = Features::of(core);
    let g = call_graph(funcs);

    // Recursion and re-entrancy.
    let mut recursive: HashSet<String> = HashSet::new();
    let mut reach: HashMap<String, HashSet<String>> = HashMap::new();
    for (name, _) in order {
        let r = reach_from(&g, name);
        if r.contains(name) {
            recursive.insert(name.clone());
        }
        reach.insert(name.clone(), r);
    }
    let mut root_count: HashMap<String, u32> = HashMap::new();
    for (name, is_isr) in order {
        if name == "@main" || *is_isr {
            *root_count.entry(name.clone()).or_insert(0) += 1;
            for r in &reach[name] {
                *root_count.entry(r.clone()).or_insert(0) += 1;
            }
        }
    }

    // A re-entrant function keeps its frame pointer in Y across every call,
    // so everything it can reach must hand Y back unchanged.
    let mut preserve_y: HashSet<String> = HashSet::new();
    for (name, _) in order {
        let reentrant = recursive.contains(name) || root_count.get(name).copied().unwrap_or(0) >= 2;
        if reentrant {
            preserve_y.extend(reach[name].iter().cloned());
        }
    }

    // Compile callees before callers.
    let mut compile_order: Vec<(String, bool)> = Vec::new();
    {
        let is_isr: HashMap<&str, bool> = order.iter().map(|(n, i)| (n.as_str(), *i)).collect();
        let mut state: HashMap<String, u8> = HashMap::new();
        for (root, _) in order {
            let mut stack: Vec<(String, usize)> = vec![(root.clone(), 0)];
            if state.contains_key(root) {
                continue;
            }
            state.insert(root.clone(), 1);
            while let Some((name, idx)) = stack.pop() {
                let cs = g.callees.get(&name).cloned().unwrap_or_default();
                if idx < cs.len() {
                    stack.push((name, idx + 1));
                    let c = &cs[idx];
                    if funcs.contains_key(c) && !state.contains_key(c) {
                        state.insert(c.clone(), 1);
                        stack.push((c.clone(), 0));
                    }
                } else {
                    compile_order.push((name.clone(), *is_isr.get(name.as_str()).unwrap_or(&false)));
                }
            }
        }
    }

    let mut clobbers: HashMap<String, u32> = HashMap::new();
    for rt in ["@__fmul16", "@__fdiv16"] {
        clobbers.insert(rt.to_string(), mrt::clobbers(rt, &feat));
    }

    let mut sram_cursor = sram_base;
    let mut eeprom_cursor = eeprom_base;
    let mut emitted: HashMap<String, (u16, Vec<Pass1Inst>)> = HashMap::new();
    let mut runtime: Vec<&'static str> = Vec::new();
    let mut regs_used = 0u32;
    let mut spills = 0u32;
    let mut listings: HashMap<String, String> = HashMap::new();
    let index_of: HashMap<&str, usize> = order.iter().enumerate().map(|(i, (n, _))| (n.as_str(), i)).collect();

    for (name, is_isr) in &compile_order {
        let f = funcs.get(name).ok_or_else(|| format!("no IR for {}", name))?;
        let is_main = name == "@main";
        let reentrant = recursive.contains(name) || root_count.get(name).copied().unwrap_or(0) >= 2;
        let conv = if is_main {
            Conv::Main
        } else if *is_isr {
            Conv::Isr
        } else if recursive.contains(name) || g.addr_taken.contains(name) {
            Conv::Standard
        } else {
            Conv::Precise
        };

        // Stack slots: fixed addresses, or frame offsets for re-entrant code.
        let sram_start = sram_cursor;
        let mut frame_cursor: u16 = 1;
        let mut slot_loc: HashMap<u32, SlotLoc> = HashMap::new();
        for s in f.stack_slots() {
            let d = f.stack_slot(s);
            let size = d.size.max(1);
            match d.space {
                Space::Eeprom => {
                    slot_loc.insert(s.0, SlotLoc::Static(eeprom_cursor));
                    eeprom_cursor += size;
                }
                Space::Ram | Space::Flash => {
                    if reentrant {
                        slot_loc.insert(s.0, SlotLoc::Frame(frame_cursor));
                        frame_cursor += size;
                    } else {
                        slot_loc.insert(s.0, SlotLoc::Static(sram_cursor));
                        sram_cursor += size;
                    }
                }
            }
        }

        let cx = Ctx { core, feat, consts, str_data, clobbers: &clobbers, ret_addr_bytes, eeprom };
        let sel = isel::select(f, &cx, &slot_loc, *is_isr)?;
        let mut mf: MFunc = sel.mf;
        for r in sel.runtime {
            if !runtime.contains(&r) {
                runtime.push(r);
            }
        }
        if is_main {
            insert_string_inits(&mut mf, str_data);
        }
        super::mopt::run(&mut mf);

        let mut nspills = 0u32;
        let (sram_before, frame_before) = (sram_cursor, frame_cursor);
        let alloc = {
            let mut new_slot = |size: u16| -> SlotLoc {
                nspills += 1;
                if reentrant {
                    let o = frame_cursor;
                    frame_cursor += size;
                    SlotLoc::Frame(o)
                } else {
                    let a = sram_cursor;
                    sram_cursor += size;
                    SlotLoc::Static(a)
                }
            };
            let mut env = AllocEnv { feat: &feat, reserve_y: reentrant, new_slot: &mut new_slot, spills: 0 };
            mra::allocate(&mut mf, &mut env)?
        };
        spills += nspills;
        mf.spill_static = (sram_before, sram_cursor);
        mf.spill_frame = (frame_before, frame_cursor);

        let fenv = FinishEnv {
            feat: &feat,
            conv,
            frame_size: frame_cursor - 1,
            ret_addr_bytes,
            preserve_y: preserve_y.contains(name),
        };
        let fin = mfin::finish(&mut mf, &alloc, &fenv);
        regs_used = regs_used.max(fin.regs_used);
        clobbers.insert(name.clone(), fin.clobbers);

        let idx = index_of.get(name.as_str()).copied().unwrap_or(0);
        let mut insts: Vec<Pass1Inst> = vec![Pass1Inst::Label(name.clone())];
        let label = |l: mir::L| format!("__L{}_{}", idx, l);
        mir::encode(&mf, &label, &mut insts);
        listings.insert(name.clone(), mir::print_mfunc(&mf));
        emitted.insert(name.clone(), (sram_cursor - sram_start, insts));
    }

    // Runtime dependencies.
    let mut k = 0;
    while k < runtime.len() {
        for d in mrt::deps(runtime[k]) {
            if !runtime.contains(d) {
                runtime.push(d);
            }
        }
        k += 1;
    }

    let mut streams = Vec::new();
    let mut listing = String::new();
    for (name, is_isr) in order {
        if let Some((sram, insts)) = emitted.remove(name) {
            streams.push((name.clone(), *is_isr, sram, insts));
            if let Some(l) = listings.get(name) {
                listing.push_str(l);
                listing.push('\n');
            }
        }
    }
    Ok(ProgramOut { streams, sram_end: sram_cursor, eeprom_end: eeprom_cursor, regs_used, spills, runtime, listing })
}

/// `@main` copies RAM string literals into place before anything reads them.
fn insert_string_inits(mf: &mut MFunc, str_data: &HashMap<String, u16>) {
    // Only string literals; file-scope variables share the map but start cleared.
    let mut entries: Vec<(&String, u16)> =
        str_data.iter().filter(|(k, _)| k.starts_with("$str:")).map(|(k, v)| (k, *v)).collect();
    if entries.is_empty() {
        return;
    }
    entries.sort_by_key(|(_, a)| *a);
    let mut code: Vec<MI> = Vec::new();
    let mut next_addr: Option<u16> = None;
    let mut cur: Option<u8> = None;
    for (name, addr) in entries {
        let content = name.strip_prefix("$str:").unwrap_or(name);
        let mut bytes: Vec<u8> = content.chars().map(|c| c as u8).collect();
        bytes.push(0);
        if next_addr != Some(addr) {
            code.push(MI::ldi(B::r(26), addr as u8));
            code.push(MI::ldi(B::r(27), (addr >> 8) as u8));
        }
        for b in &bytes {
            if cur != Some(*b) {
                code.push(MI::ldi(B::r(24), *b));
                cur = Some(*b);
            }
            code.push(MI::St(X, PMode::PostInc, B::r(24)));
        }
        next_addr = Some(addr + bytes.len() as u16);
    }
    // After the entry label.
    let at = if matches!(mf.insts.first(), Some(MI::Label(_))) { 1 } else { 0 };
    mf.insts.splice(at..at, code);
}
