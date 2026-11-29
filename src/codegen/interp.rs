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

//! Reference interpreter for the SSA IR, used for per-pass translation
//! validation.
//!
//! With `IK8B_TV=1` the mid-end runs the whole program through this
//! interpreter before optimisation and again after every pass on every
//! function, and compares the observable behaviour: the sequence of hardware
//! register writes and the number of them. A difference names the exact pass
//! (and function) that changed the program's meaning, which turns an
//! end-to-end miscompile found by the fuzzer into a precise culprit.
//! `IK8B_TV_IN=IN0=12,IN1=200` gives the values hardware reads return.
//!
//! Memory model: every activation gets fresh, zero-filled storage for its stack
//! slots in one 16-bit address space (a bump allocator released on return);
//! flash data symbols and RAM strings are laid out once. Pointer values are
//! plain addresses, which is exactly what the IR assumes.

use super::function::*;
use super::types::{IrType, Space, Width};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The program reached its final self-loop (or returned from @main).
    Halted(Vec<(String, u8)>),
    /// The step budget ran out; the trace so far is still comparable.
    OutOfSteps(Vec<(String, u8)>),
    /// The program uses something the interpreter does not model.
    Unsupported(String),
}

pub struct Interp<'a> {
    funcs: &'a HashMap<String, IrFunction>,
    ram: Vec<u8>,
    flash: Vec<u8>,
    eeprom: Vec<u8>,
    sp: usize,
    symbols: HashMap<String, (Space, u32)>,
    fn_by_addr: HashMap<u32, String>,
    inputs: HashMap<String, u8>,
    trace: Vec<(String, u8)>,
    steps: u64,
    limit: u64,
}

fn mask(v: i64, ty: IrType) -> i64 {
    match ty {
        IrType::Bool => v & 0xFF,
        IrType::Ptr { .. } => v & 0xFFFF,
        IrType::Int { width: Width::W8, .. } => v & 0xFF,
        IrType::Int { width: Width::W16, .. } => v & 0xFFFF,
        IrType::Void => 0,
    }
}

fn signed(v: i64, ty: IrType) -> i64 {
    let v = mask(v, ty);
    match ty.width() {
        Width::W8 => (v as u8) as i8 as i64,
        Width::W16 => (v as u16) as i16 as i64,
    }
}

enum Flow {
    Ret(Option<i64>),
    Halt,
}

impl<'a> Interp<'a> {
    pub fn new(funcs: &'a HashMap<String, IrFunction>, limit: u64) -> Self {
        let mut it = Interp {
            funcs,
            ram: vec![0; 0x10000],
            flash: vec![0xFF; 0x10000],
            eeprom: vec![0xFF; 0x10000],
            sp: 0x8000,
            symbols: HashMap::new(),
            fn_by_addr: HashMap::new(),
            inputs: HashMap::new(),
            trace: Vec::new(),
            steps: 0,
            limit,
        };
        if let Ok(spec) = std::env::var("IK8B_TV_IN") {
            for kv in spec.split(',') {
                if let Some((k, v)) = kv.split_once('=') {
                    let v = v.strip_prefix("0x").map(|h| u8::from_str_radix(h, 16).ok())
                        .unwrap_or_else(|| v.parse().ok());
                    if let Some(v) = v {
                        it.inputs.insert(k.trim_start_matches('%').to_string(), v);
                    }
                }
            }
        }
        // Lay out functions (as distinct code addresses) and data symbols.
        let mut names: Vec<&String> = funcs.keys().collect();
        names.sort();
        for (k, n) in names.iter().enumerate() {
            let addr = 0x100 + 2 * k as u32;
            it.symbols.insert((*n).clone(), (Space::Flash, addr));
            it.fn_by_addr.insert(addr, (*n).clone());
        }
        let mut flash_cursor = 0x4000u32;
        let mut ram_cursor = 0x0100u32;
        let mut syms: Vec<String> = Vec::new();
        for f in funcs.values() {
            for b in f.blocks() {
                for &i in f.block_insts(b) {
                    if let InstData::SymbolAddr(s) = f.inst_data(i) {
                        if !it.symbols.contains_key(s) && !syms.contains(s) {
                            syms.push(s.clone());
                        }
                    }
                }
            }
        }
        syms.sort();
        for s in syms {
            if let Some(hex) = s.strip_prefix("$fdata:").and_then(|r| r.rsplit(':').next()) {
                let bytes: Vec<u8> = (0..hex.len() / 2)
                    .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap_or(0))
                    .collect();
                for (k, b) in bytes.iter().enumerate() {
                    it.flash[flash_cursor as usize + k] = *b;
                }
                it.symbols.insert(s.clone(), (Space::Flash, flash_cursor));
                flash_cursor += bytes.len() as u32 + 1;
            } else if let Some(text) = s.strip_prefix("$fstr:") {
                for (k, c) in text.chars().enumerate() {
                    it.flash[flash_cursor as usize + k] = c as u8;
                }
                it.flash[flash_cursor as usize + text.chars().count()] = 0;
                it.symbols.insert(s.clone(), (Space::Flash, flash_cursor));
                flash_cursor += text.chars().count() as u32 + 1;
            } else if let Some(rest) = s.strip_prefix("$eep:") {
                // An EEPROM variable: `$eep:<addr>:<initial bytes>` (the .eep image).
                let mut it2 = rest.split(':');
                let addr: u32 = it2.next().and_then(|a| a.parse().ok()).unwrap_or(0);
                let hex = it2.next().unwrap_or("");
                for k in 0..hex.len() / 2 {
                    if let Ok(b) = u8::from_str_radix(&hex[2 * k..2 * k + 2], 16) {
                        it.eeprom[addr as usize + k] = b;
                    }
                }
                it.symbols.insert(s.clone(), (Space::Eeprom, addr));
            } else if let Some(rest) = s.strip_prefix("$glob:") {
                // A RAM file-scope variable: `$glob:<name>:<bytes>`, cleared at reset.
                let size: u32 = rest.rsplit(':').next().and_then(|n| n.parse().ok()).unwrap_or(1);
                it.symbols.insert(s.clone(), (Space::Ram, ram_cursor));
                ram_cursor += size.max(1);
            } else if let Some(text) = s.strip_prefix("$str:") {
                for (k, c) in text.chars().enumerate() {
                    it.ram[ram_cursor as usize + k] = c as u8;
                }
                it.ram[ram_cursor as usize + text.chars().count()] = 0;
                it.symbols.insert(s.clone(), (Space::Ram, ram_cursor));
                ram_cursor += text.chars().count() as u32 + 1;
            }
        }
        it
    }

    pub fn run_main(mut self) -> Outcome {
        if !self.funcs.contains_key("@main") {
            return Outcome::Unsupported("no @main".into());
        }
        match self.call("@main", &[]) {
            Ok(_) => Outcome::Halted(self.trace),
            Err(e) if e == "steps" => Outcome::OutOfSteps(self.trace),
            Err(e) if e == "halt" => Outcome::Halted(self.trace),
            Err(e) => Outcome::Unsupported(e),
        }
    }

    fn mem(&mut self, space: Space) -> &mut Vec<u8> {
        match space {
            Space::Ram => &mut self.ram,
            Space::Flash => &mut self.flash,
            Space::Eeprom => &mut self.eeprom,
        }
    }

    fn load(&mut self, space: Space, addr: i64, ty: IrType) -> i64 {
        let a = (addr & 0xFFFF) as usize;
        let m = self.mem(space);
        let lo = m[a] as i64;
        if ty.bytes() == 2 {
            lo | ((m[(a + 1) & 0xFFFF] as i64) << 8)
        } else {
            lo
        }
    }

    fn store(&mut self, space: Space, addr: i64, val: i64, bytes: u16) {
        let a = (addr & 0xFFFF) as usize;
        let m = self.mem(space);
        m[a] = (val & 0xFF) as u8;
        if bytes == 2 {
            m[(a + 1) & 0xFFFF] = ((val >> 8) & 0xFF) as u8;
        }
    }

    fn call(&mut self, name: &str, args: &[i64]) -> Result<Option<i64>, String> {
        let f = match self.funcs.get(name) {
            Some(f) => f,
            None => {
                return match name {
                    "@nop" | "@wdr" | "@sei" | "@cli" | "@break" | "@sleep" | "@burn" | "@burn_loop" => Ok(None),
                    _ => Err(format!("call to unmodelled function {}", name)),
                }
            }
        };
        // Fresh zeroed storage for this activation's slots.
        let saved_sp = self.sp;
        let mut slot_addr: HashMap<u32, i64> = HashMap::new();
        for s in f.stack_slots() {
            let d = f.stack_slot(s);
            let size = d.size.max(1) as usize;
            if self.sp + size + 4 >= 0xFF00 {
                return Err("interpreter stack overflow".into());
            }
            for k in 0..size {
                self.ram[self.sp + k] = 0;
            }
            slot_addr.insert(s.0, self.sp as i64);
            self.sp += size + 2;
        }
        let r = self.exec(f, args, &slot_addr);
        self.sp = saved_sp;
        match r? {
            Flow::Ret(v) => Ok(v),
            Flow::Halt => Err("halt".into()),
        }
    }

    fn exec(&mut self, f: &IrFunction, args: &[i64], slots: &HashMap<u32, i64>) -> Result<Flow, String> {
        let mut env: HashMap<Value, i64> = HashMap::new();
        let mut block = f.entry;
        let params = f.block_params(block);
        if params.len() != args.len() {
            return Err(format!("{}: arity mismatch", f.name));
        }
        for (p, a) in params.iter().zip(args) {
            env.insert(*p, mask(*a, f.value_type(*p)));
        }
        let get = |env: &HashMap<Value, i64>, v: Value| -> Result<i64, String> {
            env.get(&v).copied().ok_or_else(|| format!("{}: v{} read before definition", f.name, v.0))
        };
        loop {
            let insts = f.block_insts(block).to_vec();
            if insts.len() == 1 {
                if let InstData::Jump { target, args } = f.inst_data(insts[0]) {
                    if *target == block && args.is_empty() {
                        // The final `loop * { }`: the program has halted.
                        return Ok(Flow::Halt);
                    }
                }
            }
            for i in insts {
                self.steps += 1;
                if self.steps > self.limit {
                    return Err("steps".into());
                }
                let d = f.inst_data(i).clone();
                let res = f.inst_result(i);
                let rty = res.map(|v| f.value_type(v)).unwrap_or(IrType::Void);
                let val: Option<i64> = match d {
                    InstData::Iconst(c) => Some(mask(c, rty)),
                    InstData::Unary { op, arg } => {
                        let a = get(&env, arg)?;
                        Some(match op {
                            UnOp::Neg => mask(-a, rty),
                            UnOp::Bnot => mask(!a, rty),
                            UnOp::LogicalNot => (a == 0) as i64,
                        })
                    }
                    InstData::Binary { op, lhs, rhs } => {
                        let a = get(&env, lhs)?;
                        let b = get(&env, rhs)?;
                        let s = rty.is_signed();
                        let (sa, sb) = if s { (signed(a, rty), signed(b, rty)) } else { (mask(a, rty), mask(b, rty)) };
                        let v = match op {
                            BinOp::Add => a.wrapping_add(b),
                            BinOp::Sub => a.wrapping_sub(b),
                            BinOp::Mul => mask(a, rty).wrapping_mul(mask(b, rty)),
                            BinOp::Div => {
                                if sb == 0 {
                                    return Err("division by zero".into());
                                }
                                sa / sb
                            }
                            BinOp::Rem => {
                                if sb == 0 {
                                    return Err("division by zero".into());
                                }
                                sa % sb
                            }
                            BinOp::And => a & b,
                            BinOp::Or => a | b,
                            BinOp::Xor => a ^ b,
                            BinOp::Shl => {
                                let n = mask(b, rty);
                                if n >= 16 { 0 } else { a << n }
                            }
                            BinOp::Shr => {
                                let n = mask(b, rty).min(16);
                                if s { signed(a, rty) >> n } else { mask(a, rty) >> n }
                            }
                        };
                        Some(mask(v, rty))
                    }
                    InstData::Icmp { cond, lhs, rhs } => {
                        let lt = f.value_type(lhs);
                        let a = get(&env, lhs)?;
                        let b = get(&env, rhs)?;
                        let (a, b) = if lt.is_signed() { (signed(a, lt), signed(b, lt)) } else { (mask(a, lt), mask(b, lt)) };
                        Some(match cond {
                            Cond::Eq => a == b,
                            Cond::Ne => a != b,
                            Cond::Lt => a < b,
                            Cond::Le => a <= b,
                            Cond::Gt => a > b,
                            Cond::Ge => a >= b,
                        } as i64)
                    }
                    InstData::Cast { op, arg } => {
                        let at = f.value_type(arg);
                        let a = get(&env, arg)?;
                        Some(match op {
                            CastOp::Trunc => mask(a, rty),
                            CastOp::Zext => mask(mask(a, at), rty),
                            CastOp::Sext => mask(signed(a, at), rty),
                        })
                    }
                    InstData::Load { space, addr } => {
                        let a = get(&env, addr)?;
                        Some(mask(self.load(space, a, rty), rty))
                    }
                    InstData::Store { space, addr, val } => {
                        let a = get(&env, addr)?;
                        let v = get(&env, val)?;
                        let bytes = f.value_type(val).bytes();
                        self.store(space, a, v, bytes);
                        None
                    }
                    InstData::StackAddr(s) => {
                        Some(*slots.get(&s.0).ok_or_else(|| format!("{}: unknown slot", f.name))?)
                    }
                    InstData::LoadSlot { slot } => {
                        let a = *slots.get(&slot.0).ok_or_else(|| format!("{}: unknown slot", f.name))?;
                        let sp = f.stack_slot(slot).space;
                        Some(mask(self.load(sp, a, rty), rty))
                    }
                    InstData::StoreSlot { slot, val } => {
                        let a = *slots.get(&slot.0).ok_or_else(|| format!("{}: unknown slot", f.name))?;
                        let sp = f.stack_slot(slot).space;
                        let v = get(&env, val)?;
                        self.store(sp, a, v, f.value_type(val).bytes());
                        None
                    }
                    InstData::SymbolAddr(s) => match self.symbols.get(&s) {
                        Some(&(_, a)) => Some(a as i64),
                        None => return Err(format!("unknown symbol {}", s)),
                    },
                    InstData::HwRead(r) => Some(*self.inputs.get(&r).unwrap_or(&0) as i64),
                    InstData::HwWrite { reg, val } => {
                        let v = get(&env, val)?;
                        self.trace.push((reg.clone(), (v & 0xFF) as u8));
                        None
                    }
                    InstData::Call { callee, args } => {
                        let mut av = Vec::with_capacity(args.len());
                        for a in &args {
                            av.push(get(&env, *a)?);
                        }
                        let r = self.call(&callee, &av)?;
                        if res.is_some() {
                            Some(mask(r.unwrap_or(0), rty))
                        } else {
                            None
                        }
                    }
                    InstData::CallIndirect { ptr, args } => {
                        let p = get(&env, ptr)? as u32;
                        let name = self
                            .fn_by_addr
                            .get(&p)
                            .cloned()
                            .ok_or_else(|| format!("indirect call to non-function address {:#x}", p))?;
                        let mut av = Vec::with_capacity(args.len());
                        for a in &args {
                            av.push(get(&env, *a)?);
                        }
                        let r = self.call(&name, &av)?;
                        if res.is_some() {
                            Some(mask(r.unwrap_or(0), rty))
                        } else {
                            None
                        }
                    }
                    InstData::Jump { target, args } => {
                        let mut av = Vec::new();
                        for a in &args {
                            av.push(get(&env, *a)?);
                        }
                        for (p, v) in f.block_params(target).iter().zip(av) {
                            env.insert(*p, mask(v, f.value_type(*p)));
                        }
                        block = target;
                        break;
                    }
                    InstData::Branch { cond, then_blk, then_args, else_blk, else_args } => {
                        let c = get(&env, cond)?;
                        let (t, args) = if c != 0 { (then_blk, then_args) } else { (else_blk, else_args) };
                        let mut av = Vec::new();
                        for a in &args {
                            av.push(get(&env, *a)?);
                        }
                        for (p, v) in f.block_params(t).iter().zip(av) {
                            env.insert(*p, mask(v, f.value_type(*p)));
                        }
                        block = t;
                        break;
                    }
                    InstData::Return { val } => {
                        let v = match val {
                            Some(v) => Some(get(&env, v)?),
                            None => None,
                        };
                        return Ok(Flow::Ret(v));
                    }
                };
                if let (Some(r), Some(v)) = (res, val) {
                    env.insert(r, v);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Translation-validation driver (enabled by IK8B_TV=1)
// ---------------------------------------------------------------------------

thread_local! {
    static TV: std::cell::RefCell<Option<TvState>> = const { std::cell::RefCell::new(None) };
}

struct TvState {
    funcs: HashMap<String, IrFunction>,
    reference: Outcome,
}

const TV_STEPS: u64 = 20_000_000;

pub fn tv_enabled() -> bool {
    std::env::var_os("IK8B_TV").is_some()
}

/// Records the unoptimised program and its reference behaviour.
pub fn tv_begin(funcs: &[IrFunction]) {
    if !tv_enabled() {
        return;
    }
    let map: HashMap<String, IrFunction> = funcs.iter().map(|f| (f.name.clone(), f.clone())).collect();
    let reference = Interp::new(&map, TV_STEPS).run_main();
    if std::env::var_os("IK8B_TV_DEBUG").is_some() {
        eprintln!("translation validation reference: {:?}", reference);
    }
    TV.with(|t| *t.borrow_mut() = Some(TvState { funcs: map, reference }));
}

/// Replaces one function with its transformed version and re-checks the
/// whole program's observable behaviour against the reference.
pub fn tv_check(f: &IrFunction, stage: &str) {
    if !tv_enabled() {
        return;
    }
    TV.with(|t| {
        let mut t = t.borrow_mut();
        let Some(st) = t.as_mut() else { return };
        if matches!(st.reference, Outcome::Unsupported(_)) {
            return;
        }
        st.funcs.insert(f.name.clone(), f.clone());
        let now = Interp::new(&st.funcs, TV_STEPS).run_main();
        let same = match (&st.reference, &now) {
            (Outcome::Halted(a), Outcome::Halted(b)) => a == b,
            // A run cut off by the step budget: the common prefix must agree.
            (Outcome::OutOfSteps(a), Outcome::OutOfSteps(b))
            | (Outcome::OutOfSteps(a), Outcome::Halted(b))
            | (Outcome::Halted(b), Outcome::OutOfSteps(a)) => {
                let n = a.len().min(b.len());
                a[..n] == b[..n]
            }
            (_, Outcome::Unsupported(_)) => false,
            _ => false,
        };
        if !same {
            panic!(
                "translation validation failed after pass '{}' on {}:\n  before: {:?}\n  after:  {:?}\n{}",
                stage,
                f.name,
                st.reference,
                now,
                super::print::print_function(f)
            );
        }
    });
}
