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

//! Instruction selection: SSA IR -> machine IR over virtual registers.
//!
//! Blocks are lowered bottom-up (instructions in reverse, blocks in post-order)
//! so a consumer can *absorb* its operands: a comparison feeding a branch
//! becomes `cp` + `brXX` with no materialized boolean, a constant becomes an
//! immediate, a zero-extension contributes a known-zero high byte, an address
//! computation becomes an addressing mode, and a read-modify-write of an I/O
//! register becomes `sbi`/`cbi`. A value only gets a register (and its defining
//! instruction only emits code) when some consumer actually asks for one.

use super::function::*;
use super::mir::*;
use super::types::{IrType, Space, Width};
use crate::codegen::TargetCore;
use std::collections::HashMap;

/// What the selected core can do.
#[derive(Clone, Copy, Debug)]
pub struct Features {
    pub mul: bool,
    pub movw: bool,
    pub adiw: bool,
    /// LDD/STD with displacement.
    pub ldd: bool,
    /// Two-word LDS/STS.
    pub lds: bool,
    pub lpm: bool,
    /// r0..r15 exist (false on the reduced core).
    pub low_regs: bool,
    /// Data address of I/O register 0 (0x20 on classic cores, 0 elsewhere).
    pub io_base: u16,
    pub eeprom_classic: bool,
}

impl Features {
    pub fn of(core: TargetCore) -> Features {
        let rc = core == TargetCore::AVRrc;
        Features {
            mul: core.supports_mul(),
            movw: !matches!(core, TargetCore::AVRe | TargetCore::AVRrc),
            adiw: !rc,
            ldd: !rc,
            lds: !rc,
            lpm: !rc,
            low_regs: !rc,
            io_base: if matches!(core, TargetCore::AVRrc | TargetCore::AVRxt | TargetCore::AVRxm) {
                0
            } else {
                0x20
            },
            eeprom_classic: !matches!(core, TargetCore::AVRxt | TargetCore::AVRxm | TargetCore::AVRrc),
        }
    }
    /// Scratch register never handed to the allocator.
    pub fn scratch(&self) -> u8 {
        if self.low_regs { 0 } else { 16 }
    }
    /// Register holding constant zero, when the core keeps one.
    pub fn zero(&self) -> Option<u8> {
        if self.low_regs { Some(1) } else { None }
    }
    pub fn num_arg_regs(&self) -> usize {
        if self.low_regs { 5 } else { 4 }
    }
}

/// Argument registers (low byte; a 16-bit argument also takes the next one).
pub const ARG_REGS: [u8; 5] = [24, 22, 20, 18, 16];

pub fn mask(regs: &[u8]) -> u32 {
    regs.iter().fold(0, |m, &r| m | (1u32 << r))
}

/// Registers a call may overwrite when nothing better is known about the
/// callee (indirect calls, recursion): the conventional call-clobbered set.
pub fn std_clobbers(feat: &Features) -> u32 {
    let mut m = mask(&[18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 30, 31]);
    m |= 1 << feat.scratch();
    if feat.low_regs {
        // The fifth argument slot.
        m |= mask(&[16, 17]);
    }
    m
}

/// Where a stack slot lives.
#[derive(Clone, Copy, Debug)]
pub enum SlotLoc {
    /// Fixed data address (non-reentrant function).
    Static(u16),
    /// Offset from the frame pointer Y (reentrant function).
    Frame(u16),
}

pub struct Ctx<'a> {
    pub core: TargetCore,
    pub feat: Features,
    /// Hardware register / named constant addresses.
    pub consts: &'a HashMap<String, u16>,
    pub str_data: &'a HashMap<String, u16>,
    /// Clobber masks of already-compiled callees.
    pub clobbers: &'a HashMap<String, u32>,
    pub ret_addr_bytes: u8,
    /// The target's classic EEPROM controller registers, if it has one.
    pub eeprom: Option<crate::devices::EepromRegs>,
}

pub struct Selected {
    pub mf: MFunc,
    /// Runtime helper routines this function calls.
    pub runtime: Vec<&'static str>,
}

/// A byte-sized operand: a register byte or a known constant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BV {
    R(B),
    K(u8),
}

#[derive(Clone, Copy, Debug)]
enum Addr {
    Abs(u16),
    /// Pointer value plus a small displacement.
    Ptr(Value, u8),
    /// Frame pointer plus offset.
    Frame(u16),
}

struct Isel<'a> {
    f: &'a IrFunction,
    cx: &'a Ctx<'a>,
    mf: MFunc,
    units: Vec<Option<Unit>>,
    needed: Vec<bool>,
    use_count: Vec<u32>,
    /// Instructions folded into a consumer (must not be lowered on their own).
    absorbed: Vec<bool>,
    inst_pos: HashMap<u32, (u32, usize)>,
    slot_loc: &'a HashMap<u32, SlotLoc>,
    block_label: Vec<L>,
    cur: Vec<MI>,
    /// Extra labelled code (edge blocks) to append after the current block.
    tail: Vec<MI>,
    runtime: Vec<&'static str>,
    /// Set while the instructions being lowered run immediately before the
    /// program's halt loop: the last stored byte is mirrored into r16 there.
    halt_pending: bool,
    is_isr: bool,
    err: Option<String>,
    cur_block: u32,
    /// Bytes mirrored into r16.. in the current block (kept alive to its end).
    mirrored: usize,
    /// Div/Rem results to be produced by an earlier sibling with the same
    /// operands (keyed by the sibling's result value index).
    divrem_pending: HashMap<usize, Unit>,
}

pub fn select(
    f: &IrFunction,
    cx: &Ctx,
    slot_loc: &HashMap<u32, SlotLoc>,
    is_isr: bool,
) -> Result<Selected, String> {
    let nv = f.num_values();
    let mut s = Isel {
        f,
        cx,
        mf: MFunc::new(&f.name),
        units: vec![None; nv],
        needed: vec![false; nv],
        use_count: vec![0; nv],
        absorbed: Vec::new(),
        inst_pos: HashMap::new(),
        slot_loc,
        block_label: Vec::new(),
        cur: Vec::new(),
        tail: Vec::new(),
        runtime: Vec::new(),
        halt_pending: false,
        is_isr,
        err: None,
        cur_block: 0,
        mirrored: 0,
        divrem_pending: HashMap::new(),
    };
    s.run()?;
    Ok(Selected { mf: s.mf, runtime: s.runtime })
}

fn post_order(f: &IrFunction) -> Vec<Block> {
    let mut visited = vec![false; f.num_blocks()];
    let mut post = Vec::new();
    let mut stack: Vec<(Block, usize)> = vec![(f.entry, 0)];
    visited[f.entry.index()] = true;
    while let Some((b, i)) = stack.pop() {
        let succs = f.successors(b);
        if i < succs.len() {
            stack.push((b, i + 1));
            let s = succs[i];
            if !visited[s.index()] {
                visited[s.index()] = true;
                stack.push((s, 0));
            }
        } else {
            post.push(b);
        }
    }
    post
}

impl<'a> Isel<'a> {
    fn run(&mut self) -> Result<(), String> {
        let f = self.f;
        let mut max_inst = 0u32;
        for b in f.blocks() {
            for (k, &inst) in f.block_insts(b).iter().enumerate() {
                self.inst_pos.insert(inst.0, (b.0, k));
                max_inst = max_inst.max(inst.0 + 1);
                let mut d = f.inst_data(inst).clone();
                d.for_each_arg_mut(|a| self.use_count[a.index()] += 1);
            }
        }
        self.absorbed = vec![false; max_inst as usize];
        for _ in 0..f.num_blocks() {
            let l = self.mf.new_label();
            self.block_label.push(l);
        }

        let post = post_order(f);
        let mut block_code: HashMap<u32, Vec<MI>> = HashMap::new();
        for &b in &post {
            let mut chunks: Vec<Vec<MI>> = Vec::new();
            self.tail.clear();
            self.halt_pending = false;
            self.cur_block = b.0;
            self.mirrored = 0;
            let insts: Vec<Inst> = f.block_insts(b).to_vec();
            if self.is_halt_block(b) {
                chunks.push(vec![MI::Halt]);
            } else {
                for &inst in insts.iter().rev() {
                    self.cur = Vec::new();
                    self.lower_inst(b, inst)?;
                    if let Some(e) = self.err.take() {
                        return Err(e);
                    }
                    chunks.push(std::mem::take(&mut self.cur));
                }
            }
            if b == f.entry {
                self.cur = Vec::new();
                self.lower_params()?;
                chunks.push(std::mem::take(&mut self.cur));
            }
            let mut code = vec![MI::Label(self.block_label[b.index()])];
            for c in chunks.into_iter().rev() {
                code.extend(c);
            }
            if self.mirrored > 0 {
                // Keep the mirrored result alive up to the halt jump.
                let keep: Vec<B> = (0..self.mirrored).map(|i| B::r(16 + i as u8)).collect();
                let at = code.len() - 1;
                code.insert(at, MI::Keep(keep));
            }
            code.append(&mut self.tail);
            block_code.insert(b.0, code);
        }
        // Emit in reverse post-order (entry first).
        for &b in post.iter().rev() {
            let code = block_code.remove(&b.0).unwrap();
            self.mf.insts.extend(code);
        }
        Ok(())
    }

    // ---------------------------------------------------------------- helpers

    fn e(&mut self, i: MI) {
        self.cur.push(i);
    }

    fn fail(&mut self, msg: impl Into<String>) {
        if self.err.is_none() {
            self.err = Some(msg.into());
        }
    }

    fn ty(&self, v: Value) -> IrType {
        self.f.value_type(v)
    }

    fn nb(&self, v: Value) -> usize {
        if self.ty(v).width() == Width::W16 { 2 } else { 1 }
    }

    fn def(&self, v: Value) -> Option<&'a InstData> {
        match self.f.value_def(v) {
            ValueDef::Result(i) => Some(self.f.inst_data(i)),
            ValueDef::Param(..) => None,
        }
    }

    fn def_inst(&self, v: Value) -> Option<Inst> {
        match self.f.value_def(v) {
            ValueDef::Result(i) => Some(i),
            ValueDef::Param(..) => None,
        }
    }

    /// The value's unit, creating it and marking the value as needing a
    /// materialized definition.
    fn unit(&mut self, v: Value) -> Unit {
        self.needed[v.index()] = true;
        if let Some(u) = self.units[v.index()] {
            return u;
        }
        let k = if self.nb(v) == 2 { Kind::Word } else { Kind::Byte };
        let u = self.mf.new_unit(k);
        self.units[v.index()] = Some(u);
        u
    }

    fn tmp(&mut self, k: Kind) -> Unit {
        self.mf.new_unit(k)
    }

    fn static_slot(&self, s: StackSlot) -> Option<u16> {
        match self.slot_loc.get(&s.0) {
            Some(SlotLoc::Static(a)) => Some(*a),
            _ => None,
        }
    }

    /// Compile-time value of `v`, if every byte is known.
    fn kval(&self, v: Value) -> Option<u16> {
        self.kval_depth(v, 0)
    }

    fn kval_depth(&self, v: Value, depth: u32) -> Option<u16> {
        if depth > 8 {
            return None;
        }
        match self.def(v)? {
            InstData::Iconst(c) => Some(if self.nb(v) == 1 { (*c as u16) & 0xFF } else { *c as u16 }),
            InstData::StackAddr(s) => self.static_slot(*s),
            InstData::SymbolAddr(name) if name.starts_with("$str:") || name.starts_with("$glob:") || name.starts_with("$eep:") => {
                self.cx.str_data.get(name).copied()
            }
            InstData::Cast { op, arg } => {
                let a = self.kval_depth(*arg, depth + 1)?;
                let from1 = self.nb(*arg) == 1;
                let wide = match op {
                    CastOp::Zext => if from1 { a & 0xFF } else { a },
                    CastOp::Sext => if from1 { a as u8 as i8 as i16 as u16 } else { a },
                    CastOp::Trunc => a,
                };
                Some(if self.nb(v) == 1 { wide & 0xFF } else { wide })
            }
            InstData::Binary { op: BinOp::Add, lhs, rhs } if matches!(self.ty(v), IrType::Ptr { .. }) => {
                let a = self.kval_depth(*lhs, depth + 1)?;
                let b = self.kval_depth(*rhs, depth + 1)?;
                Some(a.wrapping_add(b))
            }
            InstData::Binary { op: BinOp::Sub, lhs, rhs } if matches!(self.ty(v), IrType::Ptr { .. }) => {
                let a = self.kval_depth(*lhs, depth + 1)?;
                let b = self.kval_depth(*rhs, depth + 1)?;
                Some(a.wrapping_sub(b))
            }
            _ => None,
        }
    }

    /// True when `v`'s own defining instruction materializes a constant (so a
    /// register for it can be shared instead of re-loaded at each use).
    fn is_direct_const(&self, v: Value) -> bool {
        matches!(
            self.def(v),
            Some(InstData::Iconst(_)) | Some(InstData::StackAddr(_)) | Some(InstData::SymbolAddr(_))
        )
    }

    /// Byte `i` of `v` as a register byte or constant, looking through
    /// constants and width casts.
    /// Byte `i` of `v` when `bv` would find it constant (no side effects).
    fn kbyte(&self, v: Value, i: usize) -> Option<u8> {
        if let Some(k) = self.kval(v) {
            return Some((k >> (8 * i)) as u8);
        }
        match self.def(v) {
            Some(InstData::Cast { op: CastOp::Zext, arg }) if self.nb(*arg) == 1 => {
                if i == 0 { self.kbyte(*arg, 0) } else { Some(0) }
            }
            Some(InstData::Cast { op: CastOp::Trunc, arg }) if i == 0 => self.kbyte(*arg, 0),
            Some(&InstData::Binary { op: BinOp::Shl, lhs, rhs })
                if self.nb(v) == 2 && self.nb(lhs) == 2 && self.kval(rhs) == Some(8) =>
            {
                if i == 0 { Some(0) } else { self.kbyte(lhs, 0) }
            }
            Some(&InstData::Binary { op: BinOp::Mul, lhs, rhs })
                if self.nb(v) == 2 && self.nb(lhs) == 2 && self.kval(rhs) == Some(256) =>
            {
                if i == 0 { Some(0) } else { self.kbyte(lhs, 0) }
            }
            Some(&InstData::Binary { op: BinOp::Shr, lhs, rhs })
                if self.nb(v) == 2
                    && self.nb(lhs) == 2
                    && self.kval(rhs) == Some(8)
                    && !self.ty(v).is_signed() =>
            {
                if i == 0 { self.kbyte(lhs, 1) } else { Some(0) }
            }
            _ => None,
        }
    }

    fn bv(&mut self, v: Value, i: usize) -> BV {
        if let Some(k) = self.kval(v) {
            return BV::K((k >> (8 * i)) as u8);
        }
        match self.def(v) {
            Some(InstData::Cast { op: CastOp::Zext, arg }) if self.nb(*arg) == 1 => {
                if i == 0 { self.bv(*arg, 0) } else { BV::K(0) }
            }
            Some(InstData::Cast { op: CastOp::Trunc, arg }) if i == 0 => self.bv(*arg, 0),
            // Whole-byte shifts of 16-bit values are just byte renamings.
            Some(&InstData::Binary { op: BinOp::Shl, lhs, rhs })
                if self.nb(v) == 2 && self.nb(lhs) == 2 && self.kval(rhs) == Some(8) =>
            {
                if i == 0 { BV::K(0) } else { self.bv(lhs, 0) }
            }
            Some(&InstData::Binary { op: BinOp::Mul, lhs, rhs })
                if self.nb(v) == 2 && self.nb(lhs) == 2 && self.kval(rhs) == Some(256) =>
            {
                if i == 0 { BV::K(0) } else { self.bv(lhs, 0) }
            }
            Some(&InstData::Binary { op: BinOp::Shr, lhs, rhs })
                if self.nb(v) == 2
                    && self.nb(lhs) == 2
                    && self.kval(rhs) == Some(8)
                    && !self.ty(v).is_signed() =>
            {
                if i == 0 { self.bv(lhs, 1) } else { BV::K(0) }
            }
            _ => {
                let u = self.unit(v);
                BV::R(B(u, i == 1))
            }
        }
    }

    fn zero_reg(&mut self) -> B {
        match self.cx.feat.zero() {
            Some(z) => B::r(z),
            None => {
                let t = self.tmp(Kind::Byte);
                self.e(MI::ldi(lo(t), 0));
                self.mf.remat.insert(t, RematSrc::Const(0));
                lo(t)
            }
        }
    }

    /// A register holding the constant byte `k` (fresh, rematerializable).
    fn kreg(&mut self, k: u8) -> B {
        if k == 0 {
            return self.zero_reg();
        }
        let t = self.tmp(Kind::Byte);
        self.e(MI::ldi(lo(t), k));
        self.mf.remat.insert(t, RematSrc::Const(k as u16));
        lo(t)
    }

    /// Byte `i` of `v` in a register.
    fn reg(&mut self, v: Value, i: usize) -> B {
        match self.bv(v, i) {
            BV::R(b) => b,
            BV::K(0) if self.cx.feat.zero().is_some() => B::r(1),
            BV::K(k) => {
                if self.is_direct_const(v) {
                    let u = self.unit(v);
                    B(u, i == 1)
                } else {
                    self.kreg(k)
                }
            }
        }
    }

    /// An immediate-capable (r16..r31) home for `b`: physical low registers such
    /// as the zero register are copied to a fresh temporary first.
    fn upper(&mut self, b: B) -> B {
        match b.phys() {
            Some(p) if p < 16 => {
                let t = self.tmp(Kind::Byte);
                self.e(MI::mov(lo(t), b));
                lo(t)
            }
            _ => b,
        }
    }

    /// Loads constant bytes into unit `d`.
    fn load_const(&mut self, d: Unit, n: usize, k: u16) {
        for i in 0..n {
            let byte = (k >> (8 * i)) as u8;
            let db = B(d, i == 1);
            match (byte, self.cx.feat.zero()) {
                (0, Some(z)) => self.e(MI::mov(db, B::r(z))),
                _ => self.e(MI::ldi(db, byte)),
            }
        }
    }

    /// `d = v` (all bytes).
    fn copy_into(&mut self, d: Unit, v: Value) {
        let n = self.nb(v);
        if let Some(k) = self.kval(v) {
            self.load_const(d, n, k);
            return;
        }
        let whole = !matches!(
            self.def(v),
            Some(InstData::Cast { op: CastOp::Zext, .. }) | Some(InstData::Cast { op: CastOp::Trunc, .. })
        );
        if whole {
            let u = self.unit(v);
            if n == 2 {
                self.e(MI::Movw(d, u));
            } else {
                self.e(MI::mov(lo(d), lo(u)));
            }
            return;
        }
        for i in 0..n {
            let db = B(d, i == 1);
            match self.bv(v, i) {
                BV::R(b) => self.e(MI::mov(db, b)),
                BV::K(k) => match (k, self.cx.feat.zero()) {
                    (0, Some(z)) => self.e(MI::mov(db, B::r(z))),
                    _ => self.e(MI::ldi(db, k)),
                },
            }
        }
    }

    /// The whole value in a unit (materialized).
    fn whole(&mut self, v: Value) -> Unit {
        self.unit(v)
    }

    /// A fresh word unit holding pointer value `v` (copy; the allocator
    /// coalesces it with the source when the classes allow).
    fn ptr_tmp(&mut self, v: Value) -> Unit {
        let t = self.tmp(Kind::Word);
        if let Some(k) = self.kval(v) {
            self.e(MI::ldi(lo(t), k as u8));
            self.e(MI::ldi(hi(t), (k >> 8) as u8));
        } else {
            let u = self.whole(v);
            self.e(MI::Movw(t, u));
        }
        t
    }

    fn const_ptr_tmp(&mut self, k: u16) -> Unit {
        let t = self.tmp(Kind::Word);
        self.e(MI::ldi(lo(t), k as u8));
        self.e(MI::ldi(hi(t), (k >> 8) as u8));
        self.mf.remat.insert(t, RematSrc::Const(k));
        t
    }

    fn is_halt_block(&self, b: Block) -> bool {
        let insts = self.f.block_insts(b);
        insts.len() == 1
            && self.f.block_params(b).is_empty()
            && matches!(self.f.inst_data(insts[0]), InstData::Jump { target, args } if *target == b && args.is_empty())
    }

    // ------------------------------------------------------------ dispatch

    fn lower_inst(&mut self, b: Block, inst: Inst) -> Result<(), String> {
        if self.absorbed[inst.index()] {
            return Ok(());
        }
        let data = self.f.inst_data(inst).clone();
        let result = self.f.inst_result(inst);
        let needed = result.map(|r| self.needed[r.index()]).unwrap_or(false);
        // Anything with an observable effect ends the "just before halt" window,
        // except the store whose value gets mirrored.
        match &data {
            InstData::Store { .. } | InstData::StoreSlot { .. } => {}
            InstData::Jump { .. } => {}
            d if d.has_side_effects() && !matches!(d, InstData::Load { .. } | InstData::LoadSlot { .. }) => {
                self.halt_pending = false;
            }
            _ => {}
        }
        match data {
            InstData::Iconst(c) => {
                if needed {
                    let v = result.unwrap();
                    let u = self.unit(v);
                    let n = self.nb(v);
                    let k = if n == 1 { (c as u16) & 0xFF } else { c as u16 };
                    self.load_const(u, n, k);
                    self.mf.remat.insert(u, RematSrc::Const(k));
                }
            }
            InstData::StackAddr(s) => {
                if needed {
                    let v = result.unwrap();
                    let u = self.unit(v);
                    match self.slot_loc.get(&s.0).copied() {
                        Some(SlotLoc::Static(a)) => {
                            self.e(MI::ldi(lo(u), a as u8));
                            self.e(MI::ldi(hi(u), (a >> 8) as u8));
                            self.mf.remat.insert(u, RematSrc::Const(a));
                        }
                        Some(SlotLoc::Frame(off)) => self.frame_addr(u, off),
                        None => return Err("backend: unknown stack slot".to_string()),
                    }
                }
            }
            InstData::SymbolAddr(name) => {
                if needed {
                    let v = result.unwrap();
                    let u = self.unit(v);
                    if name.starts_with('@') {
                        self.e(MI::LabelAddr { d: u, sym: name.clone(), byte: false });
                        self.mf.remat.insert(u, RematSrc::Label { sym: name, byte: false });
                    } else if name.starts_with("$fstr:") || name.starts_with("$fdata:") {
                        self.e(MI::LabelAddr { d: u, sym: name.clone(), byte: true });
                        self.mf.remat.insert(u, RematSrc::Label { sym: name, byte: true });
                    } else {
                        let a = *self
                            .cx
                            .str_data
                            .get(&name)
                            .ok_or_else(|| format!("backend: unresolved symbol {}", name))?;
                        self.e(MI::ldi(lo(u), a as u8));
                        self.e(MI::ldi(hi(u), (a >> 8) as u8));
                        self.mf.remat.insert(u, RematSrc::Const(a));
                    }
                }
            }
            InstData::Binary { op, lhs, rhs } => {
                if needed {
                    self.lower_binary(result.unwrap(), op, lhs, rhs)?;
                }
            }
            InstData::Unary { op, arg } => {
                if needed {
                    self.lower_unary(result.unwrap(), op, arg)?;
                }
            }
            InstData::Icmp { cond, lhs, rhs } => {
                if needed {
                    self.lower_icmp_value(result.unwrap(), cond, lhs, rhs);
                }
            }
            InstData::Cast { op, arg } => {
                if needed {
                    self.lower_cast(result.unwrap(), op, arg);
                }
            }
            InstData::Load { space, addr } => {
                // Loads have no side effect on AVR data memory; drop dead ones.
                if needed {
                    self.lower_load(result.unwrap(), space, addr)?;
                }
            }
            InstData::LoadSlot { slot } => {
                if needed {
                    let v = result.unwrap();
                    let n = self.nb(v);
                    let u = self.unit(v);
                    let a = self.slot_addr_mode(slot, 0)?;
                    self.load_bytes(u, n, a, Space::Ram)?;
                }
            }
            InstData::Store { space, addr, val } => {
                self.lower_store(space, addr, val)?;
            }
            InstData::StoreSlot { slot, val } => {
                let a = self.slot_addr_mode(slot, 0)?;
                self.store_bytes(a, val, Space::Ram)?;
                self.mirror_r16(val);
            }
            InstData::HwRead(reg) => {
                // Reading an I/O register can have hardware side effects: keep it.
                let v = result.unwrap();
                let addr = self.hw_addr(&reg)?;
                let n = self.nb(v);
                if needed {
                    let u = self.unit(v);
                    for i in 0..n {
                        self.load_abs(B(u, i == 1), addr + i as u16);
                    }
                } else {
                    let t = self.tmp(Kind::Byte);
                    for i in 0..n {
                        self.load_abs(lo(t), addr + i as u16);
                    }
                    self.e(MI::Keep(vec![lo(t)]));
                }
            }
            InstData::HwWrite { reg, val } => {
                self.lower_hw_write(b, inst, &reg, val)?;
            }
            InstData::Call { callee, args } => {
                self.lower_call(result, Some(&callee), None, &args)?;
            }
            InstData::CallIndirect { ptr, args } => {
                self.lower_call(result, None, Some(ptr), &args)?;
            }
            InstData::Jump { target, args } => {
                if self.is_halt_block(target) {
                    self.halt_pending = true;
                }
                self.edge_copies(target, &args);
                self.e(MI::Jmp(self.block_label[target.index()]));
            }
            InstData::Branch { cond, then_blk, then_args, else_blk, else_args } => {
                self.lower_branch(cond, then_blk, &then_args, else_blk, &else_args);
            }
            InstData::Return { val } => {
                if self.is_isr {
                    self.e(MI::Reti);
                } else {
                    let mut uses = Vec::new();
                    if let Some(v) = val {
                        let n = self.nb(v);
                        if let Some(k) = self.kval(v) {
                            self.e(MI::ldi(B::r(24), k as u8));
                            if n == 2 {
                                self.e(MI::ldi(B::r(25), (k >> 8) as u8));
                            }
                        } else if n == 2 {
                            let t = self.tmp(Kind::Word);
                            self.copy_into(t, v);
                            self.e(MI::ParCopy(vec![(pw(24), t)]));
                        } else {
                            let b0 = self.reg(v, 0);
                            self.e(MI::mov(B::r(24), b0));
                        }
                        uses.push(24);
                        if n == 2 {
                            uses.push(25);
                        }
                    }
                    self.e(MI::Ret { uses });
                }
            }
        }
        Ok(())
    }

    /// Mirrors the low byte(s) of the value stored right before the halt loop
    /// into r16(:r17), the simulator-visible result register.
    fn mirror_r16(&mut self, val: Value) {
        if !self.halt_pending {
            return;
        }
        self.halt_pending = false;
        let n = self.nb(val);
        self.mirrored = n;
        for i in 0..n {
            let dst = B::r(16 + i as u8);
            match self.bv(val, i) {
                BV::R(b) => self.e(MI::mov(dst, b)),
                BV::K(k) => self.e(MI::ldi(dst, k)),
            }
        }
    }

    // -------------------------------------------------------------- params

    fn lower_params(&mut self) -> Result<(), String> {
        let params: Vec<Value> = self.f.block_params(self.f.entry).to_vec();
        let nreg = self.cx.feat.num_arg_regs();
        let mut moves: Vec<(Unit, Unit)> = Vec::new();
        let mut stack_params: Vec<Value> = Vec::new();
        for (i, &p) in params.iter().enumerate() {
            if i >= nreg {
                stack_params.push(p);
                continue;
            }
            if !self.needed[p.index()] {
                continue;
            }
            let u = self.unit(p);
            let r = ARG_REGS[i];
            if self.nb(p) == 2 {
                moves.push((u, pw(r)));
            } else {
                moves.push((u, r as Unit));
            }
        }
        if !moves.is_empty() {
            self.e(MI::ParCopy(moves));
        }
        if stack_params.iter().any(|p| self.needed[p.index()]) {
            // Stack arguments sit above the return address in ascending byte order.
            let t = self.tmp(Kind::Word);
            self.e(MI::SpAddr { d: t });
            for p in stack_params {
                let n = self.nb(p);
                if self.needed[p.index()] {
                    let u = self.unit(p);
                    for i in 0..n {
                        self.e(MI::Ld(B(u, i == 1), t, PMode::PostInc));
                    }
                } else {
                    let junk = self.tmp(Kind::Byte);
                    for _ in 0..n {
                        self.e(MI::Ld(lo(junk), t, PMode::PostInc));
                    }
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ arithmetic

    fn add_const(&mut self, d: Unit, n: usize, k: u16) {
        if n == 1 {
            match k as u8 {
                0 => {}
                1 => self.e(MI::R1(Op1::Inc, lo(d))),
                0xFF => self.e(MI::R1(Op1::Dec, lo(d))),
                k8 => self.e(MI::RI(OpI::Subi, lo(d), k8.wrapping_neg())),
            }
            return;
        }
        if k == 0 {
            return;
        }
        let neg = k.wrapping_neg();
        if k & 0xFF == 0 {
            self.e(MI::RI(OpI::Subi, hi(d), (neg >> 8) as u8));
            return;
        }
        self.e(MI::RI(OpI::Subi, lo(d), neg as u8));
        self.e(MI::RI(OpI::Sbci, hi(d), (neg >> 8) as u8));
    }

    fn lower_binary(&mut self, res: Value, op: BinOp, lhs: Value, rhs: Value) -> Result<(), String> {
        let n = self.nb(res);
        let d = self.unit(res);
        match op {
            BinOp::Add => {
                let (mut l, mut r) = (lhs, rhs);
                if self.kval(l).is_some() && self.kval(r).is_none() {
                    std::mem::swap(&mut l, &mut r);
                } else if self.kval(r).is_none()
                    && self.use_count[l.index()] > 1
                    && self.use_count[r.index()] == 1
                    && self.nb(r) == n
                    && !matches!(self.def(r), Some(InstData::Cast { .. }))
                {
                    std::mem::swap(&mut l, &mut r);
                }
                // acc + a*b with byte operands: add the product straight out of r1:r0.
                if self.cx.feat.mul && self.ty(res).frac() == 0 {
                    for (acc, m) in [(l, r), (r, l)] {
                        let Some(InstData::Binary { op: BinOp::Mul, lhs: ma, rhs: mb }) = self.def(m) else { continue };
                        let (ma, mb) = (*ma, *mb);
                        let same_block = self
                            .def_inst(m)
                            .and_then(|i| self.inst_pos.get(&i.0))
                            .map(|p| p.0 == self.cur_block)
                            .unwrap_or(false);
                        if self.use_count[m.index()] != 1
                            || !same_block
                            || self.nb(m) != n
                            || self.ty(m).frac() != 0
                            || self.kval(ma).is_some()
                            || self.kval(mb).is_some()
                            || self.kval(acc).is_some()
                        {
                            continue;
                        }
                        if n == 2 && (self.bv(ma, 1) != BV::K(0) || self.bv(mb, 1) != BV::K(0)) {
                            continue;
                        }
                        self.copy_into(d, acc);
                        let a = self.reg(ma, 0);
                        let b = self.reg(mb, 0);
                        self.e(MI::Mul(a, b));
                        self.e(MI::RR(Op2::Add, lo(d), B::r(0)));
                        if n == 2 {
                            self.e(MI::RR(Op2::Adc, hi(d), B::r(1)));
                        }
                        self.clr_r1();
                        return Ok(());
                    }
                }
                self.copy_into(d, l);
                if let Some(k) = self.kval(r) {
                    self.add_const(d, n, k);
                } else {
                    let r0 = self.reg(r, 0);
                    self.e(MI::RR(Op2::Add, lo(d), r0));
                    if n == 2 {
                        let r1 = self.reg(r, 1);
                        self.e(MI::RR(Op2::Adc, hi(d), r1));
                    }
                }
            }
            BinOp::Sub => {
                self.copy_into(d, lhs);
                if let Some(k) = self.kval(rhs) {
                    self.add_const(d, n, k.wrapping_neg());
                } else {
                    let r0 = self.reg(rhs, 0);
                    self.e(MI::RR(Op2::Sub, lo(d), r0));
                    if n == 2 {
                        let r1 = self.reg(rhs, 1);
                        self.e(MI::RR(Op2::Sbc, hi(d), r1));
                    }
                }
            }
            BinOp::And | BinOp::Or | BinOp::Xor => {
                let (mut l, mut r) = (lhs, rhs);
                if self.kval(l).is_some() && self.kval(r).is_none() {
                    std::mem::swap(&mut l, &mut r);
                } else if self.kval(r).is_none()
                    && self.use_count[l.index()] > 1
                    && self.use_count[r.index()] == 1
                    && !matches!(self.def(r), Some(InstData::Cast { .. }))
                    && !matches!(self.def(l), Some(InstData::Cast { .. }))
                {
                    std::mem::swap(&mut l, &mut r);
                }
                // Prefer the operand with known-constant bytes on the right, where
                // they fold away.
                let kb = |me: &Self, v: Value| (0..n).filter(|&i| me.kbyte(v, i).is_some()).count();
                if self.kval(l).is_none() && self.kval(r).is_none() && kb(self, l) > kb(self, r) {
                    std::mem::swap(&mut l, &mut r);
                }
                self.copy_into(d, l);
                for i in 0..n {
                    let db = B(d, i == 1);
                    match (op, self.bv(r, i)) {
                        (BinOp::And, BV::K(0xFF)) | (BinOp::Or, BV::K(0)) | (BinOp::Xor, BV::K(0)) => {}
                        (BinOp::And, BV::K(0)) => {
                            let z = self.zero_reg();
                            self.e(MI::mov(db, z));
                        }
                        (BinOp::And, BV::K(k)) => self.e(MI::RI(OpI::Andi, db, k)),
                        (BinOp::Or, BV::K(0xFF)) => self.e(MI::ldi(db, 0xFF)),
                        (BinOp::Or, BV::K(k)) => self.e(MI::RI(OpI::Ori, db, k)),
                        (BinOp::Xor, BV::K(0xFF)) => self.e(MI::R1(Op1::Com, db)),
                        (_, _) => {
                            let rb = self.reg(r, i);
                            let o = match op {
                                BinOp::And => Op2::And,
                                BinOp::Or => Op2::Or,
                                _ => Op2::Eor,
                            };
                            self.e(MI::RR(o, db, rb));
                        }
                    }
                }
            }
            BinOp::Mul => self.lower_mul(d, n, lhs, rhs)?,
            BinOp::Div | BinOp::Rem => self.lower_divrem(res, d, n, op, lhs, rhs)?,
            BinOp::Shl | BinOp::Shr => {
                let signed = self.ty(res).is_signed();
                if let Some(k) = self.kval(rhs) {
                    self.copy_into(d, lhs);
                    self.shift_const(d, n, k as u32, op == BinOp::Shl, signed);
                } else {
                    self.copy_into(d, lhs);
                    self.shift_var(d, n, rhs, op == BinOp::Shl, signed);
                }
            }
        }
        Ok(())
    }

    fn pow2(k: u16) -> Option<u32> {
        if k != 0 && k & (k - 1) == 0 { Some(k.trailing_zeros()) } else { None }
    }

    fn clr_r1(&mut self) {
        if self.cx.feat.zero().is_some() {
            self.e(MI::RR(Op2::Eor, B::r(1), B::r(1)));
        }
    }

    fn lower_mul(&mut self, d: Unit, n: usize, lhs: Value, rhs: Value) -> Result<(), String> {
        let (mut l, mut r) = (lhs, rhs);
        if self.kval(l).is_some() {
            std::mem::swap(&mut l, &mut r);
        }
        if let Some(k) = self.kval(r) {
            let k = if n == 1 { k & 0xFF } else { k };
            if k == 0 {
                self.load_const(d, n, 0);
                return Ok(());
            }
            if let Some(s) = Self::pow2(k) {
                self.copy_into(d, l);
                self.shift_const(d, n, s, true, false);
                return Ok(());
            }
        }
        if !self.cx.feat.mul {
            return self.soft_mul(d, n, l, r);
        }
        if n == 1 {
            let a = self.reg(l, 0);
            let b = self.reg(r, 0);
            self.e(MI::Mul(a, b));
            self.e(MI::mov(lo(d), B::r(0)));
            self.clr_r1();
            return Ok(());
        }
        // 16-bit low word: ll*rl + ((ll*rh + lh*rl) << 8). Operand bytes that
        // are known zero drop their partial products. Every operand register
        // is resolved before the first MUL because MUL overwrites r1 (zero).
        let mut byte = |me: &mut Self, v: Value, i: usize| -> Option<B> {
            if me.bv(v, i) == BV::K(0) { None } else { Some(me.reg(v, i)) }
        };
        let a0 = byte(self, l, 0);
        let a1 = byte(self, l, 1);
        let b0 = byte(self, r, 0);
        let b1 = byte(self, r, 1);
        let mut any = false;
        if let (Some(a0), Some(b0)) = (a0, b0) {
            self.e(MI::Mul(a0, b0));
            self.e(MI::mov(lo(d), B::r(0)));
            self.e(MI::mov(hi(d), B::r(1)));
            any = true;
        } else {
            self.load_const(d, 2, 0);
        }
        if let (Some(a0), Some(b1)) = (a0, b1) {
            self.e(MI::Mul(a0, b1));
            self.e(MI::RR(Op2::Add, hi(d), B::r(0)));
            any = true;
        }
        if let (Some(a1), Some(b0)) = (a1, b0) {
            self.e(MI::Mul(a1, b0));
            self.e(MI::RR(Op2::Add, hi(d), B::r(0)));
            any = true;
        }
        if any {
            self.clr_r1();
        }
        Ok(())
    }

    /// Calls a runtime helper with fixed physical argument/result registers.
    fn rt_call(&mut self, name: &'static str, uses: &[u8]) {
        if !self.runtime.contains(&name) {
            self.runtime.push(name);
        }
        let clobbers = super::mrt::clobbers(name, &self.cx.feat);
        self.e(MI::Call { target: Target::Sym(name.to_string()), uses: uses.to_vec(), clobbers });
    }

    /// Moves operand values into fixed physical registers (parallel).
    fn to_phys(&mut self, items: &[(u8, Value)]) {
        let mut moves = Vec::new();
        let mut consts = Vec::new();
        for &(r, v) in items {
            let n = self.nb(v);
            if let Some(k) = self.kval(v) {
                consts.push((r, n, k));
            } else if n == 2 {
                let whole = !matches!(self.def(v), Some(InstData::Cast { .. }));
                if whole {
                    let u = self.whole(v);
                    moves.push((pw(r), u));
                } else {
                    let t = self.tmp(Kind::Word);
                    self.copy_into(t, v);
                    moves.push((pw(r), t));
                }
            } else {
                match self.bv(v, 0) {
                    BV::R(b) if !b.1 && b.phys().is_none() => moves.push((r as Unit, b.0)),
                    _ => {
                        let t = self.tmp(Kind::Byte);
                        self.copy_into(t, v);
                        moves.push((r as Unit, t));
                    }
                }
            }
        }
        if !moves.is_empty() {
            self.e(MI::ParCopy(moves));
        }
        for (r, n, k) in consts {
            self.e(MI::ldi(B::r(r), k as u8));
            if n == 2 {
                self.e(MI::ldi(B::r(r + 1), (k >> 8) as u8));
            }
        }
    }

    fn from_phys(&mut self, d: Unit, n: usize, r: u8) {
        if n == 2 {
            self.e(MI::Movw(d, pw(r)));
        } else {
            self.e(MI::mov(lo(d), B::r(r)));
        }
    }

    fn soft_mul(&mut self, d: Unit, n: usize, l: Value, r: Value) -> Result<(), String> {
        self.to_phys(&[(24, l), (22, r)]);
        if n == 1 {
            self.rt_call("__mulqi3", &[24, 22]);
        } else {
            self.rt_call("__mulhi3", &[24, 25, 22, 23]);
        }
        self.from_phys(d, n, 24);
        Ok(())
    }

    /// Sibling Div/Rem (opposite op, same operands and type) in the current block.
    fn divrem_sibling(&self, res: Value, op: BinOp, lhs: Value, rhs: Value) -> Option<(Value, bool)> {
        let me = self.def_inst(res)?;
        let (blk, pos) = *self.inst_pos.get(&me.0)?;
        let want = if op == BinOp::Div { BinOp::Rem } else { BinOp::Div };
        let ty = self.ty(res);
        for (k, &i) in self.f.block_insts(Block(blk)).iter().enumerate() {
            if k == pos {
                continue;
            }
            if let InstData::Binary { op: o, lhs: l, rhs: r } = self.f.inst_data(i) {
                if *o == want && *l == lhs && *r == rhs && !self.absorbed[i.index()] {
                    let v = self.f.inst_result(i)?;
                    if self.ty(v) == ty {
                        return Some((v, k < pos));
                    }
                }
            }
        }
        None
    }

    /// Reciprocal for unsigned division by the constant `k` on n-byte values:
    /// `x / k == ((x >> p) * m) >> (8n + s)` for every x. `m` has at most
    /// 8n + 1 bits (`long` when bit 8n is set). Every candidate is checked
    /// against all inputs.
    fn div_magic(k: u16, n: usize) -> Option<(u32, u32, u32, bool)> {
        let bits = 8 * n as u32;
        let xmax: u32 = if n == 1 { 0xFF } else { 0xFFFF };
        if k < 2 || k as u32 > xmax {
            return None;
        }
        let tz = k.trailing_zeros();
        let check = |p: u32, m: u64, sh: u32| (0..=xmax).all(|x| (((x >> p) as u64 * m) >> sh) as u32 == x / k as u32);
        for long in [false, true] {
            for p in if tz > 0 { vec![0, tz] } else { vec![0] } {
                let kk = (k >> p) as u64;
                for s in 0..bits {
                    let sh = bits + s;
                    let m = ((1u64 << sh) + kk - 1) / kk;
                    let lim = if long { 2u64 << bits } else { 1u64 << bits };
                    if m >= lim {
                        break;
                    }
                    if long && (m < (1u64 << bits) || s == 0) {
                        continue;
                    }
                    if check(p, m, sh) {
                        return Some((p, m as u32, s, long));
                    }
                }
            }
        }
        None
    }

    fn lower_divrem(
        &mut self,
        res: Value,
        d: Unit,
        n: usize,
        op: BinOp,
        lhs: Value,
        rhs: Value,
    ) -> Result<(), String> {
        let signed = self.ty(res).is_signed();
        if !signed {
            if let Some(s) = self.kval(rhs).and_then(Self::pow2) {
                self.copy_into(d, lhs);
                if op == BinOp::Div {
                    self.shift_const(d, n, s, false, false);
                } else {
                    let m: u16 = ((1u32 << s) - 1) as u16;
                    for i in 0..n {
                        let db = B(d, i == 1);
                        match (m >> (8 * i)) as u8 {
                            0xFF => {}
                            0 => {
                                let z = self.zero_reg();
                                self.e(MI::mov(db, z));
                            }
                            k => self.e(MI::RI(OpI::Andi, db, k)),
                        }
                    }
                }
                return Ok(());
            }
        }
        // Quotient and remainder come out of one computation: a later sibling
        // leaves its result to the earlier one, which defines both.
        let (mut qd, mut rd) = if op == BinOp::Div { (Some(d), None) } else { (None, Some(d)) };
        match self.divrem_sibling(res, op, lhs, rhs) {
            Some((sib, true)) => {
                let _ = self.unit(sib); // keep the earlier sibling alive
                self.divrem_pending.insert(sib.index(), d);
                return Ok(());
            }
            _ => {
                if let Some(other) = self.divrem_pending.remove(&res.index()) {
                    if op == BinOp::Div { rd = Some(other) } else { qd = Some(other) }
                }
            }
        }
        if !signed && self.cx.feat.mul {
            if let Some(k) = self.kval(rhs) {
                let k = if n == 1 { k & 0xFF } else { k };
                if let Some((p, m, s, long)) = Self::div_magic(k, n) {
                    self.const_divrem(n, lhs, k, p, m, s, long, qd, rd);
                    return Ok(());
                }
            }
        }
        self.to_phys(&[(24, lhs), (22, rhs)]);
        let (name, uses): (&'static str, &[u8]) = match (n, signed) {
            (1, false) => ("__udivmodqi4", &[24, 22]),
            (1, true) => ("__divmodqi4", &[24, 22]),
            (_, false) => ("__udivmodhi4", &[24, 25, 22, 23]),
            (_, true) => ("__divmodhi4", &[24, 25, 22, 23]),
        };
        self.rt_call(name, uses);
        // Quotient in r24(:r25); remainder in r25 (8-bit) or r27:r26 (16-bit).
        if let Some(q) = qd {
            self.from_phys(q, n, 24);
        }
        if let Some(r) = rd {
            self.from_phys(r, n, if n == 1 { 25 } else { 26 });
        }
        Ok(())
    }

    /// Unsigned division by the constant `k` through a reciprocal multiply
    /// (see `div_magic`); the remainder is `x - q * k`.
    #[allow(clippy::too_many_arguments)]
    fn const_divrem(&mut self, n: usize, x: Value, k: u16, p: u32, m: u32, s: u32, long: bool, qd: Option<Unit>, rd: Option<Unit>) {
        let wk = if n == 2 { Kind::Word } else { Kind::Byte };
        let q = match qd {
            Some(q) => q,
            None => self.tmp(wk),
        };
        let xb: Vec<Option<B>> = if p > 0 {
            let t = self.tmp(wk);
            self.copy_into(t, x);
            self.shift_const(t, n, p, false, false);
            (0..n).map(|i| Some(B(t, i == 1))).collect()
        } else {
            (0..n)
                .map(|i| if self.bv(x, i) == BV::K(0) { None } else { Some(self.reg(x, i)) })
                .collect()
        };
        let m = m as u16; // low n bytes; bit 8n is `long`
        if n == 1 {
            match xb[0] {
                None => self.load_const(q, 1, 0),
                Some(x0) => {
                    let mr = self.kreg(m as u8);
                    self.e(MI::Mul(x0, mr));
                    self.e(MI::mov(lo(q), B::r(1)));
                    self.clr_r1();
                    if long {
                        self.e(MI::RR(Op2::Add, lo(q), x0));
                        self.e(MI::R1(Op1::Ror, lo(q)));
                        self.shift_const(q, 1, s - 1, false, false);
                    } else {
                        self.shift_const(q, 1, s, false, false);
                    }
                }
            }
        } else {
            // hi16(x * m) accumulated in a0 (discarded low byte) and q (bytes 2..3).
            let m0 = self.kreg(m as u8);
            let m1 = self.kreg((m >> 8) as u8);
            let a0 = lo(self.tmp(Kind::Byte));
            self.load_const(q, 2, 0);
            let (ql, qh) = (lo(q), hi(q));
            let mut first = true;
            for (i, j) in [(0usize, 0usize), (0, 1), (1, 0), (1, 1)] {
                let Some(xi) = xb[i] else { continue };
                let mj = if j == 0 { m0 } else { m1 };
                if (m >> (8 * j)) & 0xFF == 0 {
                    continue;
                }
                self.e(MI::Mul(xi, mj));
                match i + j {
                    0 => {
                        self.e(MI::mov(a0, B::r(1)));
                        first = false;
                    }
                    1 => {
                        if first {
                            self.e(MI::mov(a0, B::r(0)));
                            self.e(MI::RR(Op2::Add, ql, B::r(1)));
                            first = false;
                        } else {
                            self.e(MI::RR(Op2::Add, a0, B::r(0)));
                            self.e(MI::RR(Op2::Adc, ql, B::r(1)));
                            // ql cannot carry out here, so qh (zero) takes just the carry.
                            self.e(MI::RR(Op2::Adc, qh, qh));
                        }
                    }
                    _ => {
                        self.e(MI::RR(Op2::Add, ql, B::r(0)));
                        self.e(MI::RR(Op2::Adc, qh, B::r(1)));
                    }
                }
            }
            self.clr_r1();
            if long {
                // hi16(x * (2^16 + m)) = hi16(x * m) + x: a 17-bit sum, shifted right once
                // through the carry.
                let z = self.zero_reg();
                let x0 = xb[0].unwrap_or(z);
                self.e(MI::RR(Op2::Add, ql, x0));
                match xb[1] {
                    Some(x1) => self.e(MI::RR(Op2::Adc, qh, x1)),
                    None => self.e(MI::RR(Op2::Adc, qh, z)),
                }
                self.e(MI::R1(Op1::Ror, qh));
                self.e(MI::R1(Op1::Ror, ql));
                self.shift_const(q, 2, s - 1, false, false);
            } else {
                self.shift_const(q, 2, s, false, false);
            }
        }
        if let Some(r) = rd {
            // r = x - q*k
            self.copy_into(r, x);
            let k0 = self.kreg(k as u8);
            if n == 1 {
                self.e(MI::Mul(lo(q), k0));
                self.e(MI::RR(Op2::Sub, lo(r), B::r(0)));
            } else {
                let p = self.tmp(Kind::Word);
                self.e(MI::Mul(lo(q), k0));
                self.e(MI::Movw(p, pw(0)));
                self.e(MI::Mul(hi(q), k0));
                self.e(MI::RR(Op2::Add, hi(p), B::r(0)));
                if k >> 8 != 0 {
                    let k1 = self.kreg((k >> 8) as u8);
                    self.e(MI::Mul(lo(q), k1));
                    self.e(MI::RR(Op2::Add, hi(p), B::r(0)));
                }
                self.e(MI::RR(Op2::Sub, lo(r), lo(p)));
                self.e(MI::RR(Op2::Sbc, hi(r), hi(p)));
            }
            self.clr_r1();
        }
    }

    fn shift_const(&mut self, d: Unit, n: usize, k: u32, left: bool, signed: bool) {
        let (l, h) = (lo(d), hi(d));
        // Arithmetic shift by width-1: every bit becomes the sign bit.
        if !left && signed && n == 1 && k == 7 {
            self.e(MI::RR(Op2::Add, l, l));
            self.e(MI::RR(Op2::Sbc, l, l));
            return;
        }
        if !left && signed && n == 2 && k == 15 {
            self.e(MI::RR(Op2::Add, h, h));
            self.e(MI::RR(Op2::Sbc, h, h));
            self.e(MI::mov(l, h));
            return;
        }
        if n == 1 {
            if k >= 8 {
                if !left && signed {
                    // Arithmetic shift saturates to the sign.
                    self.e(MI::RR(Op2::Add, l, l));
                    self.e(MI::RR(Op2::Sbc, l, l));
                } else {
                    let z = self.zero_reg();
                    self.e(MI::mov(l, z));
                }
                return;
            }
            if left {
                match k {
                    0 => {}
                    1..=3 => {
                        for _ in 0..k {
                            self.e(MI::RR(Op2::Add, l, l));
                        }
                    }
                    4..=6 => {
                        self.e(MI::R1(Op1::Swap, l));
                        self.e(MI::RI(OpI::Andi, l, 0xF0));
                        for _ in 4..k {
                            self.e(MI::RR(Op2::Add, l, l));
                        }
                    }
                    _ => {
                        // bit0 -> bit7
                        self.e(MI::R1(Op1::Ror, l));
                        self.e(MI::RR(Op2::Eor, l, l));
                        self.e(MI::R1(Op1::Ror, l));
                    }
                }
            } else if signed {
                for _ in 0..k {
                    self.e(MI::R1(Op1::Asr, l));
                }
            } else {
                match k {
                    0 => {}
                    1..=3 => {
                        for _ in 0..k {
                            self.e(MI::R1(Op1::Lsr, l));
                        }
                    }
                    4..=6 => {
                        self.e(MI::R1(Op1::Swap, l));
                        self.e(MI::RI(OpI::Andi, l, 0x0F));
                        for _ in 4..k {
                            self.e(MI::R1(Op1::Lsr, l));
                        }
                    }
                    _ => {
                        // bit7 -> bit0
                        self.e(MI::RR(Op2::Add, l, l));
                        self.e(MI::RR(Op2::Eor, l, l));
                        self.e(MI::RR(Op2::Adc, l, l));
                    }
                }
            }
            return;
        }
        // 16-bit.
        if k >= 16 {
            if !left && signed {
                self.e(MI::RR(Op2::Add, h, h));
                self.e(MI::RR(Op2::Sbc, h, h));
                self.e(MI::mov(l, h));
            } else {
                let z = self.zero_reg();
                self.e(MI::mov(l, z));
                self.e(MI::mov(h, z));
            }
            return;
        }
        let mut k = k;
        if k == 7 {
            let z = self.zero_reg();
            if left {
                // x << 7 == (x << 8) >> 1: rotate through the carry.
                self.e(MI::R1(Op1::Lsr, h));
                self.e(MI::R1(Op1::Ror, l));
                self.e(MI::mov(h, l));
                self.e(MI::mov(l, z));
                self.e(MI::R1(Op1::Ror, l));
            } else {
                // x >> 7 == (x << 1) >> 8.
                self.e(MI::RR(Op2::Add, l, l));
                self.e(MI::RR(Op2::Adc, h, h));
                self.e(MI::mov(l, h));
                if signed {
                    self.e(MI::RR(Op2::Sbc, h, h));
                } else {
                    self.e(MI::mov(h, z));
                    self.e(MI::RR(Op2::Adc, h, h));
                }
            }
            return;
        }
        if left {
            if k >= 8 {
                self.e(MI::mov(h, l));
                let z = self.zero_reg();
                self.e(MI::mov(l, z));
                k -= 8;
                // Remaining shift only affects the high byte.
                match k {
                    0 => {}
                    1..=3 => {
                        for _ in 0..k {
                            self.e(MI::RR(Op2::Add, h, h));
                        }
                    }
                    4..=6 => {
                        self.e(MI::R1(Op1::Swap, h));
                        self.e(MI::RI(OpI::Andi, h, 0xF0));
                        for _ in 4..k {
                            self.e(MI::RR(Op2::Add, h, h));
                        }
                    }
                    _ => {
                        self.e(MI::R1(Op1::Ror, h));
                        self.e(MI::RR(Op2::Eor, h, h));
                        self.e(MI::R1(Op1::Ror, h));
                    }
                }
                return;
            }
            for _ in 0..k {
                self.e(MI::RR(Op2::Add, l, l));
                self.e(MI::RR(Op2::Adc, h, h));
            }
        } else {
            if k >= 8 {
                self.e(MI::mov(l, h));
                if signed {
                    // h = sign extension of the old high byte.
                    self.e(MI::RR(Op2::Add, h, h));
                    self.e(MI::RR(Op2::Sbc, h, h));
                } else {
                    let z = self.zero_reg();
                    self.e(MI::mov(h, z));
                }
                k -= 8;
                for _ in 0..k {
                    self.e(MI::R1(if signed { Op1::Asr } else { Op1::Lsr }, l));
                }
                return;
            }
            for _ in 0..k {
                self.e(MI::R1(if signed { Op1::Asr } else { Op1::Lsr }, h));
                self.e(MI::R1(Op1::Ror, l));
            }
        }
    }

    /// Shift by a run-time amount: a counted loop of single-bit shifts.
    fn shift_var(&mut self, d: Unit, n: usize, amt: Value, left: bool, signed: bool) {
        let c = self.tmp(Kind::Byte);
        let a = self.reg(amt, 0);
        self.e(MI::mov(lo(c), a));
        let (head, body, done) = (self.mf.new_label(), self.mf.new_label(), self.mf.new_label());
        self.e(MI::Jmp(head));
        self.e(MI::Label(head));
        let z = self.zero_reg();
        self.e(MI::RR(Op2::Cp, lo(c), z));
        self.e(MI::Br { cc: CC::EQ, t: done, f: body });
        self.e(MI::Label(body));
        let (l, h) = (lo(d), hi(d));
        if left {
            self.e(MI::RR(Op2::Add, l, l));
            if n == 2 {
                self.e(MI::RR(Op2::Adc, h, h));
            }
        } else {
            let top = if n == 2 { h } else { l };
            self.e(MI::R1(if signed { Op1::Asr } else { Op1::Lsr }, top));
            if n == 2 {
                self.e(MI::R1(Op1::Ror, l));
            }
        }
        self.e(MI::R1(Op1::Dec, lo(c)));
        self.e(MI::Jmp(head));
        self.e(MI::Label(done));
    }

    fn lower_unary(&mut self, res: Value, op: UnOp, arg: Value) -> Result<(), String> {
        let n = self.nb(res);
        let d = self.unit(res);
        match op {
            UnOp::Neg => {
                self.copy_into(d, arg);
                if n == 1 {
                    self.e(MI::R1(Op1::Neg, lo(d)));
                } else {
                    self.e(MI::R1(Op1::Neg, hi(d)));
                    self.e(MI::R1(Op1::Neg, lo(d)));
                    let z = self.zero_reg();
                    self.e(MI::RR(Op2::Sbc, hi(d), z));
                }
            }
            UnOp::Bnot => {
                self.copy_into(d, arg);
                for i in 0..n {
                    self.e(MI::R1(Op1::Com, B(d, i == 1)));
                }
            }
            UnOp::LogicalNot => {
                // d = 1 - arg (arg is 0/1).
                let a = self.reg(arg, 0);
                self.e(MI::ldi(lo(d), 1));
                self.e(MI::RR(Op2::Sub, lo(d), a));
            }
        }
        Ok(())
    }

    fn lower_cast(&mut self, res: Value, op: CastOp, arg: Value) {
        let d = self.unit(res);
        match op {
            CastOp::Zext => {
                let a = self.reg(arg, 0);
                self.e(MI::mov(lo(d), a));
                let z = self.zero_reg();
                self.e(MI::mov(hi(d), z));
            }
            CastOp::Sext => {
                let a = self.reg(arg, 0);
                self.e(MI::mov(lo(d), a));
                let z = self.zero_reg();
                self.e(MI::mov(hi(d), z));
                self.e(MI::Guard(
                    Skip::RegBit { r: lo(d), bit: 7, set: false },
                    Box::new(MI::R1(Op1::Com, hi(d))),
                ));
            }
            CastOp::Trunc => {
                let a = self.reg(arg, 0);
                self.e(MI::mov(lo(d), a));
            }
        }
    }

    // ----------------------------------------------------------- comparisons

    /// Emits the flag-setting compare for `lhs cond rhs` and returns the
    /// condition code that holds exactly when the comparison is true. May
    /// instead return a skip condition for single-bit sign tests.
    fn emit_cmp(&mut self, cond: Cond, lhs: Value, rhs: Value) -> CmpOut {
        let n = self.nb(lhs);
        let signed = self.ty(lhs).is_signed();
        let (mut c, mut l, mut r) = (cond, lhs, rhs);
        if self.kval(l).is_some() && self.kval(r).is_none() {
            std::mem::swap(&mut l, &mut r);
            c = swap_cond(c);
        }
        let full: u32 = if n == 1 { 0xFF } else { 0xFFFF };
        if let (Some(a), Some(b)) = (self.kval(l), self.kval(r)) {
            let (a, b) = (a as u32 & full, b as u32 & full);
            let sx = |x: u32| -> i64 {
                if signed && x > (full >> 1) { x as i64 - (full as i64 + 1) } else { x as i64 }
            };
            let (a, b) = (sx(a), sx(b));
            return CmpOut::Const(match c {
                Cond::Eq => a == b,
                Cond::Ne => a != b,
                Cond::Lt => a < b,
                Cond::Le => a <= b,
                Cond::Gt => a > b,
                Cond::Ge => a >= b,
            });
        }
        if let Some(k0) = self.kval(r) {
            let mut k = k0 as u32 & full;
            let (max, min): (u32, u32) = if signed {
                (full >> 1, (full >> 1) + 1)
            } else {
                (full, 0)
            };
            // x > k  <=>  x >= k+1 ; x <= k  <=>  x < k+1
            match c {
                Cond::Gt => {
                    if k == max {
                        return CmpOut::Const(false);
                    }
                    k = (k + 1) & full;
                    c = Cond::Ge;
                }
                Cond::Le => {
                    if k == max {
                        return CmpOut::Const(true);
                    }
                    k = (k + 1) & full;
                    c = Cond::Lt;
                }
                _ => {}
            }
            if k == min {
                match c {
                    Cond::Lt => return CmpOut::Const(false),
                    Cond::Ge => return CmpOut::Const(true),
                    _ => {}
                }
            }
            // Signed comparison against zero is a sign-bit test.
            if signed && k == 0 && matches!(c, Cond::Lt | Cond::Ge) {
                let top = self.reg(l, n - 1);
                return CmpOut::Skip(Skip::RegBit { r: top, bit: 7, set: c == Cond::Lt });
            }
            // Unsigned x < 2^k (top bits all zero) on a byte whose other byte
            // is irrelevant folds below; the generic path handles the rest.
            let l0 = self.bv(l, 0);
            let l1 = if n == 2 { self.bv(l, 1) } else { BV::K(0) };
            let khi = (k >> 8) as u8;
            let klo = k as u8;
            let byte_only = n == 2 && l1 == BV::K(khi) && (matches!(c, Cond::Eq | Cond::Ne) || !signed);
            if n == 1 || byte_only {
                let a = match l0 {
                    BV::R(b) => b,
                    BV::K(_) => self.reg(l, 0),
                };
                if klo == 0 && matches!(c, Cond::Eq | Cond::Ne) {
                    if let Some(z) = self.cx.feat.zero() {
                        self.e(MI::RR(Op2::Cp, a, B::r(z)));
                    } else {
                        { let a = self.upper(a); self.e(MI::RI(OpI::Cpi, a, 0)); }
                    }
                } else {
                    { let a = self.upper(a); self.e(MI::RI(OpI::Cpi, a, klo)); }
                }
                return CmpOut::Flags(cc_for(c, signed && !byte_only));
            }
            // 16-bit against a constant.
            let a0 = self.reg(l, 0);
            let a1 = self.reg(l, 1);
            if k == 0 && matches!(c, Cond::Eq | Cond::Ne) && self.cx.feat.zero().is_some() {
                self.e(MI::RR(Op2::Cp, a0, B::r(1)));
                self.e(MI::RR(Op2::Cpc, a1, B::r(1)));
            } else {
                let kh = self.kreg(khi);
                { let a0 = self.upper(a0); self.e(MI::RI(OpI::Cpi, a0, klo)); }
                self.e(MI::RR(Op2::Cpc, a1, kh));
            }
            return CmpOut::Flags(cc_for(c, signed));
        }
        // Register-register. Gt/Le swap operands.
        if matches!(c, Cond::Gt | Cond::Le) {
            std::mem::swap(&mut l, &mut r);
            c = swap_cond(c);
        }
        let hi_same = n == 2 && {
            let (a, b) = (self.bv(l, 1), self.bv(r, 1));
            matches!((a, b), (BV::K(x), BV::K(y)) if x == y) && (matches!(c, Cond::Eq | Cond::Ne) || !signed)
        };
        let a0 = self.reg(l, 0);
        let b0 = self.reg(r, 0);
        self.e(MI::RR(Op2::Cp, a0, b0));
        if n == 2 && !hi_same {
            let a1 = self.reg(l, 1);
            let b1 = self.reg(r, 1);
            self.e(MI::RR(Op2::Cpc, a1, b1));
        }
        CmpOut::Flags(cc_for(c, signed && !hi_same))
    }

    fn lower_icmp_value(&mut self, res: Value, cond: Cond, lhs: Value, rhs: Value) {
        let d = self.unit(res);
        // d = 1; compare; if true skip; d = 0
        self.e(MI::ldi(lo(d), 1));
        let out = self.emit_cmp(cond, lhs, rhs);
        let (zero_l, done) = (self.mf.new_label(), self.mf.new_label());
        match out {
            CmpOut::Const(true) => return,
            CmpOut::Const(false) => {
                self.cur.pop();
                let z = self.zero_reg();
                self.e(MI::mov(lo(d), z));
                return;
            }
            CmpOut::Flags(cc) => self.e(MI::Br { cc, t: done, f: zero_l }),
            CmpOut::Skip(skip) => self.e(MI::BrSkip { skip, t: done, f: zero_l }),
        }
        self.e(MI::Label(zero_l));
        self.e(MI::ldi(lo(d), 0));
        self.e(MI::Jmp(done));
        self.e(MI::Label(done));
    }

    fn edge_label(&mut self, target: Block, args: &[Value]) -> L {
        let tl = self.block_label[target.index()];
        if args.is_empty() {
            return tl;
        }
        // Edge block: copies then jump. Built in a scratch buffer and appended
        // after the current block.
        let l = self.mf.new_label();
        let saved = std::mem::take(&mut self.cur);
        self.e(MI::Label(l));
        self.edge_copies(target, args);
        self.e(MI::Jmp(tl));
        let code = std::mem::replace(&mut self.cur, saved);
        self.tail.extend(code);
        l
    }

    fn edge_copies(&mut self, target: Block, args: &[Value]) {
        let params: Vec<Value> = self.f.block_params(target).to_vec();
        let mut moves: Vec<(Unit, Unit)> = Vec::new();
        for (p, a) in params.iter().zip(args.iter()) {
            if p == a {
                continue;
            }
            let pu = self.unit(*p);
            let n = self.nb(*p);
            let whole = self.kval(*a).is_none()
                && !matches!(
                    self.def(*a),
                    Some(InstData::Cast { op: CastOp::Zext, .. }) | Some(InstData::Cast { op: CastOp::Trunc, .. })
                );
            if whole {
                let au = self.whole(*a);
                moves.push((pu, au));
            } else {
                let t = self.tmp(if n == 2 { Kind::Word } else { Kind::Byte });
                self.copy_into(t, *a);
                if let Some(k) = self.kval(*a) {
                    self.mf.remat.insert(t, RematSrc::Const(k));
                }
                moves.push((pu, t));
            }
        }
        if !moves.is_empty() {
            self.e(MI::ParCopy(moves));
        }
    }

    fn lower_branch(
        &mut self,
        cond: Value,
        then_blk: Block,
        then_args: &[Value],
        else_blk: Block,
        else_args: &[Value],
    ) {
        let mut t = self.edge_label(then_blk, then_args);
        let mut f = self.edge_label(else_blk, else_args);
        if let Some(k) = self.kval(cond) {
            self.e(MI::Jmp(if k != 0 { t } else { f }));
            return;
        }
        // Peel logical negations.
        let mut c = cond;
        while let Some(InstData::Unary { op: UnOp::LogicalNot, arg }) = self.def(c) {
            c = *arg;
            std::mem::swap(&mut t, &mut f);
        }
        if let Some(InstData::Icmp { cond: cc, lhs, rhs }) = self.def(c) {
            let (cc, lhs, rhs) = (*cc, *lhs, *rhs);
            // Single-bit test: (x & (1<<k)) ==/!= 0.
            if matches!(cc, Cond::Eq | Cond::Ne) && self.kval(rhs) == Some(0) {
                if let Some(skip) = self.bit_test(lhs) {
                    // skip holds when the bit is SET.
                    let (tt, ff) = if cc == Cond::Ne { (t, f) } else { (f, t) };
                    self.e(MI::BrSkip { skip, t: tt, f: ff });
                    return;
                }
            }
            match self.emit_cmp(cc, lhs, rhs) {
                CmpOut::Const(true) => self.e(MI::Jmp(t)),
                CmpOut::Const(false) => self.e(MI::Jmp(f)),
                CmpOut::Flags(cc) => self.e(MI::Br { cc, t, f }),
                CmpOut::Skip(skip) => self.e(MI::BrSkip { skip, t, f }),
            }
            return;
        }
        // Materialized boolean: nonzero -> then.
        let r = self.reg(c, 0);
        if let Some(z) = self.cx.feat.zero() {
            self.e(MI::RR(Op2::Cp, r, B::r(z)));
        } else {
            { let r = self.upper(r); self.e(MI::RI(OpI::Cpi, r, 0)); }
        }
        self.e(MI::Br { cc: CC::NE, t, f });
    }

    /// Recognizes `x & single_bit` and returns a skip condition that holds when
    /// that bit is set. Folds a single-use I/O read into SBIS/SBIC.
    fn bit_test(&mut self, v: Value) -> Option<Skip> {
        let Some(InstData::Binary { op: BinOp::And, lhs, rhs }) = self.def(v) else {
            return None;
        };
        let (x, k) = if let Some(k) = self.kval(*rhs) {
            (*lhs, k)
        } else if let Some(k) = self.kval(*lhs) {
            (*rhs, k)
        } else {
            return None;
        };
        let k = if self.nb(v) == 1 { k & 0xFF } else { k };
        let bitn = Self::pow2(k)?;
        let (byte, bit) = ((bitn / 8) as usize, (bitn % 8) as u8);
        // Look through a zero-extension.
        let mut src = x;
        if let Some(InstData::Cast { op: CastOp::Zext, arg }) = self.def(src) {
            if byte == 0 {
                src = *arg;
            }
        }
        if let (Some(InstData::HwRead(reg)), Some(di)) = (self.def(src), self.def_inst(src)) {
            if self.use_count[src.index()] == 1 && self.nb(src) == 1 && byte == 0 {
                if let Ok(addr) = self.hw_addr(reg) {
                    if let Some(io) = self.low_io(addr) {
                        // The read must be the last side effect before this
                        // branch for the fold to preserve ordering.
                        if self.inst_pos.get(&di.0).map(|p| p.0) == Some(self.cur_block)
                            && self.no_effects_after(di)
                        {
                            self.absorbed[di.index()] = true;
                            return Some(Skip::IoBit { io, bit, set: true });
                        }
                    }
                }
            }
        }
        let r = self.reg(x, byte);
        Some(Skip::RegBit { r, bit, set: true })
    }

    /// True when no side-effecting instruction follows `inst` in its block.
    fn no_effects_after(&self, inst: Inst) -> bool {
        let Some(&(b, k)) = self.inst_pos.get(&inst.0) else {
            return false;
        };
        let insts = self.f.block_insts(Block(b));
        insts[k + 1..].iter().all(|&i| {
            let d = self.f.inst_data(i);
            d.is_terminator() || !d.has_side_effects()
        })
    }

    // --------------------------------------------------------------- memory

    fn hw_addr(&self, reg: &str) -> Result<u16, String> {
        self.cx
            .consts
            .get(reg)
            .copied()
            .ok_or_else(|| format!("backend: unknown hardware register %{}", reg))
    }

    /// I/O number for IN/OUT if the data address is in the I/O window.
    fn io_num(&self, addr: u16) -> Option<u8> {
        let base = self.cx.feat.io_base;
        if addr >= base && addr < base + 0x40 {
            Some((addr - base) as u8)
        } else {
            None
        }
    }

    /// I/O number usable by SBI/CBI/SBIC/SBIS.
    fn low_io(&self, addr: u16) -> Option<u8> {
        self.io_num(addr).filter(|&io| io < 0x20)
    }

    fn load_abs(&mut self, d: B, addr: u16) {
        if let Some(io) = self.io_num(addr) {
            self.e(MI::In(d, io));
        } else if self.cx.feat.lds {
            self.e(MI::Lds(d, addr));
        } else {
            let t = self.const_ptr_tmp(addr);
            self.e(MI::Ld(d, t, PMode::Plain));
        }
    }

    fn store_abs(&mut self, addr: u16, s: B) {
        if let Some(io) = self.io_num(addr) {
            self.e(MI::Out(io, s));
        } else if self.cx.feat.lds {
            self.e(MI::Sts(addr, s));
        } else {
            let t = self.const_ptr_tmp(addr);
            self.e(MI::St(t, PMode::Plain, s));
        }
    }

    /// `d = Y + off` (address of a frame slot).
    fn frame_addr(&mut self, d: Unit, off: u16) {
        if self.cx.feat.movw {
            self.e(MI::Movw(d, Y));
        } else {
            self.e(MI::mov(lo(d), B::r(28)));
            self.e(MI::mov(hi(d), B::r(29)));
        }
        self.add_const(d, 2, off);
    }

    fn slot_addr_mode(&mut self, slot: StackSlot, extra: u16) -> Result<Addr, String> {
        match self.slot_loc.get(&slot.0).copied() {
            Some(SlotLoc::Static(a)) => Ok(Addr::Abs(a.wrapping_add(extra))),
            Some(SlotLoc::Frame(o)) => Ok(Addr::Frame(o + extra)),
            None => Err("backend: unknown stack slot".to_string()),
        }
    }

    fn addr_mode(&mut self, a: Value, nbytes: usize) -> Addr {
        if let Some(k) = self.kval(a) {
            return Addr::Abs(k);
        }
        match self.def(a) {
            Some(InstData::StackAddr(s)) => {
                if let Some(SlotLoc::Frame(o)) = self.slot_loc.get(&s.0).copied() {
                    return Addr::Frame(o);
                }
            }
            Some(InstData::Binary { op: BinOp::Add, lhs, rhs }) => {
                let (base, k) = if let Some(k) = self.kval(*rhs) {
                    (*lhs, k)
                } else if let Some(k) = self.kval(*lhs) {
                    (*rhs, k)
                } else {
                    return Addr::Ptr(a, 0);
                };
                if let Some(InstData::StackAddr(s)) = self.def(base) {
                    if let Some(SlotLoc::Frame(o)) = self.slot_loc.get(&s.0).copied() {
                        return Addr::Frame(o.wrapping_add(k));
                    }
                }
                if self.cx.feat.ldd && k > 0 && (k as usize) + nbytes - 1 <= 63 {
                    return Addr::Ptr(base, k as u8);
                }
            }
            _ => {}
        }
        Addr::Ptr(a, 0)
    }

    fn load_bytes(&mut self, d: Unit, n: usize, addr: Addr, space: Space) -> Result<(), String> {
        match space {
            Space::Ram => match addr {
                Addr::Abs(a) => {
                    if !self.cx.feat.lds && n == 2 && self.io_num(a).is_none() {
                        let t = self.const_ptr_tmp(a);
                        self.e(MI::Ld(lo(d), t, PMode::PostInc));
                        self.e(MI::Ld(hi(d), t, PMode::Plain));
                    } else {
                        for i in 0..n {
                            self.load_abs(B(d, i == 1), a.wrapping_add(i as u16));
                        }
                    }
                }
                Addr::Frame(off) => {
                    if self.cx.feat.ldd && off as usize + n - 1 <= 63 {
                        for i in 0..n {
                            self.e(MI::Ldd(B(d, i == 1), Y, off as u8 + i as u8));
                        }
                    } else {
                        let t = self.tmp(Kind::Word);
                        self.frame_addr(t, off);
                        self.load_via(d, n, t, 0);
                    }
                }
                Addr::Ptr(base, q) => {
                    // Loads that only read the pointer use it in place, which lets an
                    // induction pointer stay in X/Y/Z without a copy.
                    let in_place = self.kval(base).is_none()
                        && !matches!(self.def(base), Some(InstData::Cast { .. }))
                        && ((n == 1 && q == 0) || (q > 0 && q as usize + n - 1 <= 63 && self.cx.feat.ldd));
                    let t = if in_place { self.whole(base) } else { self.ptr_tmp(base) };
                    self.load_via(d, n, t, q);
                }
            },
            Space::Flash => {
                if !self.cx.feat.lpm {
                    return Err(
                        "Memory Error: flash loads are not supported on AVRrc architecture cores".to_string(),
                    );
                }
                match addr {
                    Addr::Abs(a) => {
                        self.e(MI::ldi(B::r(30), a as u8));
                        self.e(MI::ldi(B::r(31), (a >> 8) as u8));
                    }
                    Addr::Ptr(base, q) => {
                        let u = self.whole(base);
                        self.e(MI::ParCopy(vec![(Z, u)]));
                        if q != 0 {
                            self.e(MI::Adiw(Z, q));
                        }
                    }
                    Addr::Frame(_) => return Err("backend: flash data in a stack frame".to_string()),
                }
                if n == 2 {
                    self.e(MI::Lpm(lo(d), true));
                    self.e(MI::Lpm(hi(d), false));
                } else {
                    self.e(MI::Lpm(lo(d), false));
                }
            }
            Space::Eeprom => {
                let r = self.ensure_eeprom()?;
                let p = self.addr_unit(addr);
                for i in 0..n {
                    if i == 1 {
                        self.add_const(p, 2, 1);
                    }
                    self.eeprom_address(r, p);
                    self.e(MI::Sbi(r.eecr, 0)); // EERE
                    self.e(MI::In(B(d, i == 1), r.eedr));
                }
            }
        }
        Ok(())
    }

    /// A fresh, modifiable word unit holding the address.
    fn addr_unit(&mut self, addr: Addr) -> Unit {
        match addr {
            Addr::Abs(a) => {
                let t = self.tmp(Kind::Word);
                self.e(MI::ldi(lo(t), a as u8));
                self.e(MI::ldi(hi(t), (a >> 8) as u8));
                t
            }
            Addr::Frame(off) => {
                let t = self.tmp(Kind::Word);
                self.frame_addr(t, off);
                t
            }
            Addr::Ptr(base, q) => {
                let t = self.ptr_tmp(base);
                self.add_const(t, 2, q as u16);
                t
            }
        }
    }

    fn ensure_eeprom(&self) -> Result<crate::devices::EepromRegs, String> {
        if !self.cx.feat.eeprom_classic {
            return Err(
                "Memory Error: EEPROM access is not supported on AVRxt/AVRxm/AVRrc architecture cores".to_string(),
            );
        }
        self.cx
            .eeprom
            .ok_or_else(|| "Memory Error: this device has no EEPROM controller the compiler can drive".to_string())
    }

    /// Waits for any EEPROM write in progress, then loads EEAR with `p`.
    fn eeprom_address(&mut self, r: crate::devices::EepromRegs, p: Unit) {
        // sbic EECR, EEPE ; rjmp .-4
        let sbic = 0x9900 | ((r.eecr as u16) << 3) | 1;
        self.e(MI::Raw { words: vec![sbic, 0xCFFE], uses: vec![], defs: vec![] });
        if let Some(h) = r.eearh {
            self.e(MI::Out(h, hi(p)));
        }
        self.e(MI::Out(r.eearl, lo(p)));
    }

    fn load_via(&mut self, d: Unit, n: usize, t: Unit, q: u8) {
        if n == 1 {
            if q == 0 {
                self.e(MI::Ld(lo(d), t, PMode::Plain));
            } else {
                self.e(MI::Ldd(lo(d), t, q));
            }
        } else if self.cx.feat.ldd {
            self.e(MI::Ldd(lo(d), t, q));
            self.e(MI::Ldd(hi(d), t, q + 1));
        } else {
            self.e(MI::Ld(lo(d), t, PMode::PostInc));
            self.e(MI::Ld(hi(d), t, PMode::Plain));
        }
    }

    fn lower_load(&mut self, res: Value, space: Space, addr: Value) -> Result<(), String> {
        let n = self.nb(res);
        let d = self.unit(res);
        let a = if space == Space::Ram {
            self.addr_mode(addr, n)
        } else if let Some(k) = self.kval(addr) {
            Addr::Abs(k)
        } else {
            Addr::Ptr(addr, 0)
        };
        self.load_bytes(d, n, a, space)
    }

    fn store_bytes(&mut self, addr: Addr, val: Value, space: Space) -> Result<(), String> {
        let n = self.nb(val);
        match space {
            Space::Ram => match addr {
                Addr::Abs(a) => {
                    if !self.cx.feat.lds && n == 2 && self.io_num(a).is_none() {
                        let (s0, s1) = (self.reg(val, 0), self.reg(val, 1));
                        let t = self.const_ptr_tmp(a);
                        self.e(MI::St(t, PMode::PostInc, s0));
                        self.e(MI::St(t, PMode::Plain, s1));
                    } else {
                        for i in 0..n {
                            let s = self.reg(val, i);
                            self.store_abs(a.wrapping_add(i as u16), s);
                        }
                    }
                }
                Addr::Frame(off) => {
                    if self.cx.feat.ldd && off as usize + n - 1 <= 63 {
                        for i in 0..n {
                            let s = self.reg(val, i);
                            self.e(MI::Std(Y, off as u8 + i as u8, s));
                        }
                    } else {
                        let (s0, s1) = (self.reg(val, 0), if n == 2 { Some(self.reg(val, 1)) } else { None });
                        let t = self.tmp(Kind::Word);
                        self.frame_addr(t, off);
                        self.store_via(t, 0, s0, s1);
                    }
                }
                Addr::Ptr(base, q) => {
                    let (s0, s1) = (self.reg(val, 0), if n == 2 { Some(self.reg(val, 1)) } else { None });
                    let t = self.ptr_tmp(base);
                    self.store_via(t, q, s0, s1);
                }
            },
            Space::Eeprom => {
                let r = self.ensure_eeprom()?;
                let srcs: Vec<B> = (0..n).map(|i| self.reg(val, i)).collect();
                let p = self.addr_unit(addr);
                let t = self.cx.feat.scratch();
                for (i, s) in srcs.into_iter().enumerate() {
                    if i == 1 {
                        self.add_const(p, 2, 1);
                    }
                    self.eeprom_address(r, p);
                    self.e(MI::Out(r.eedr, s));
                    // EEPE must follow EEMPE within four cycles: hold interrupts
                    // off across the pair, then restore the I flag as it was.
                    // in t, SREG ; cli ; sbi EECR, EEMPE ; sbi EECR, EEPE ; out SREG, t
                    let sbi = |b: u16| 0x9A00 | ((r.eecr as u16) << 3) | b;
                    let words = vec![
                        0xB000 | (0x3F & 0x0F) | ((0x3F & 0x30) << 5) | ((t as u16) << 4),
                        0x94F8,
                        sbi(2),
                        sbi(1),
                        0xB800 | (0x3F & 0x0F) | ((0x3F & 0x30) << 5) | ((t as u16) << 4),
                    ];
                    self.e(MI::Raw { words, uses: vec![], defs: vec![t] });
                }
            }
            Space::Flash => {
                return Err("Cannot write through a flash pointer: program memory is read-only".to_string());
            }
        }
        Ok(())
    }

    fn store_via(&mut self, t: Unit, q: u8, s0: B, s1: Option<B>) {
        match s1 {
            None => {
                if q == 0 {
                    self.e(MI::St(t, PMode::Plain, s0));
                } else {
                    self.e(MI::Std(t, q, s0));
                }
            }
            Some(s1) => {
                if self.cx.feat.ldd {
                    self.e(MI::Std(t, q, s0));
                    self.e(MI::Std(t, q + 1, s1));
                } else {
                    self.e(MI::St(t, PMode::PostInc, s0));
                    self.e(MI::St(t, PMode::Plain, s1));
                }
            }
        }
    }

    fn lower_store(&mut self, space: Space, addr: Value, val: Value) -> Result<(), String> {
        let n = self.nb(val);
        let a = if space == Space::Ram {
            self.addr_mode(addr, n)
        } else if let Some(k) = self.kval(addr) {
            Addr::Abs(k)
        } else {
            Addr::Ptr(addr, 0)
        };
        self.store_bytes(a, val, space)?;
        if space != Space::Flash {
            self.mirror_r16(val);
        }
        Ok(())
    }

    fn lower_hw_write(&mut self, _b: Block, inst: Inst, reg: &str, val: Value) -> Result<(), String> {
        let addr = self.hw_addr(reg)?;
        let n = self.nb(val);
        // reg |= single bit / reg &= ~single bit  ->  SBI / CBI.
        if n == 1 && self.use_count[val.index()] == 1 {
            if let (Some(io), Some(InstData::Binary { op, lhs, rhs })) = (self.low_io(addr), self.def(val)) {
                let (op, lhs, rhs) = (*op, *lhs, *rhs);
                if matches!(op, BinOp::Or | BinOp::And) {
                    let (x, k) = if let Some(k) = self.kval(rhs) {
                        (lhs, Some(k as u8))
                    } else if let Some(k) = self.kval(lhs) {
                        (rhs, Some(k as u8))
                    } else {
                        (lhs, None)
                    };
                    if let (Some(k), Some(InstData::HwRead(r2)), Some(rd)) = (k, self.def(x), self.def_inst(x)) {
                        let bit = if op == BinOp::Or { k } else { !k };
                        if r2 == reg
                            && self.use_count[x.index()] == 1
                            && bit.count_ones() == 1
                            && self.only_pure_between(rd, inst)
                        {
                            self.absorbed[rd.index()] = true;
                            let b = bit.trailing_zeros() as u8;
                            self.e(if op == BinOp::Or { MI::Sbi(io, b) } else { MI::Cbi(io, b) });
                            return Ok(());
                        }
                    }
                }
            }
        }
        // 16-bit registers are written high byte first.
        for i in (0..n).rev() {
            let s = self.reg(val, i);
            self.store_abs(addr + i as u16, s);
        }
        Ok(())
    }

    /// True when both instructions are in the same block with no side effect
    /// between them.
    fn only_pure_between(&self, first: Inst, last: Inst) -> bool {
        let (Some(&(b1, k1)), Some(&(b2, k2))) = (self.inst_pos.get(&first.0), self.inst_pos.get(&last.0)) else {
            return false;
        };
        if b1 != b2 || k1 >= k2 {
            return false;
        }
        let insts = self.f.block_insts(Block(b1));
        insts[k1 + 1..k2].iter().all(|&i| !self.f.inst_data(i).has_side_effects())
    }

    // ---------------------------------------------------------------- calls

    fn lit_arg(&self, args: &[Value], idx: usize, name: &str) -> Result<i64, String> {
        let v = args
            .get(idx)
            .copied()
            .ok_or_else(|| format!("Intrinsic {} missing literal argument {}", name, idx + 1))?;
        match self.def(v) {
            Some(InstData::Iconst(k)) => Ok(*k),
            _ => Err(format!("Intrinsic {} expects a constant literal argument", name)),
        }
    }

    fn reg_arg(&self, args: &[Value], idx: usize, name: &str) -> Result<u8, String> {
        let v = args
            .get(idx)
            .copied()
            .ok_or_else(|| format!("Intrinsic {} missing register argument {}", name, idx + 1))?;
        match self.def(v) {
            Some(InstData::Iconst(k)) if (0..=31).contains(k) => Ok(*k as u8),
            Some(InstData::Iconst(k)) => {
                Err(format!("Intrinsic {} register argument out of range: {}", name, k))
            }
            _ => Err(format!("Intrinsic {} expects literal register arguments", name)),
        }
    }

    fn lower_call(
        &mut self,
        result: Option<Value>,
        callee: Option<&str>,
        ptr: Option<Value>,
        args: &[Value],
    ) -> Result<(), String> {
        if let Some(name) = callee {
            if self.lower_intrinsic(name, args, result)? {
                return Ok(());
            }
        }
        let nreg = self.cx.feat.num_arg_regs();
        let mut items: Vec<(u8, Value)> = Vec::new();
        let mut uses: Vec<u8> = Vec::new();
        let mut stack_args: Vec<Value> = Vec::new();
        for (i, &a) in args.iter().enumerate() {
            if i >= nreg {
                stack_args.push(a);
                continue;
            }
            let r = ARG_REGS[i];
            items.push((r, a));
            uses.push(r);
            if self.nb(a) == 2 {
                uses.push(r + 1);
            }
        }
        // Stack arguments: pushed in reverse, high byte first, so the callee
        // reads them in ascending byte order above the return address.
        let mut pushed = 0u32;
        for &a in stack_args.iter().rev() {
            let n = self.nb(a);
            for i in (0..n).rev() {
                let s = self.reg(a, i);
                self.e(MI::R1(Op1::Push, s));
                pushed += 1;
            }
        }
        if let Some(p) = ptr {
            // Function pointer goes to Z together with the argument moves.
            let mut moves = Vec::new();
            let mut consts = Vec::new();
            for &(r, v) in &items {
                let n = self.nb(v);
                if let Some(k) = self.kval(v) {
                    consts.push((r, n, k));
                } else {
                    let t = self.tmp(if n == 2 { Kind::Word } else { Kind::Byte });
                    self.copy_into(t, v);
                    moves.push((if n == 2 { pw(r) } else { r as Unit }, t));
                }
            }
            let pu = self.whole(p);
            moves.push((Z, pu));
            self.e(MI::ParCopy(moves));
            for (r, n, k) in consts {
                self.e(MI::ldi(B::r(r), k as u8));
                if n == 2 {
                    self.e(MI::ldi(B::r(r + 1), (k >> 8) as u8));
                }
            }
        } else {
            self.to_phys(&items);
        }
        let (target, clobbers) = match callee {
            Some(name) => {
                let c = self
                    .cx
                    .clobbers
                    .get(name)
                    .copied()
                    .unwrap_or_else(|| std_clobbers(&self.cx.feat));
                (Target::Sym(name.to_string()), c)
            }
            None => (Target::Indirect, std_clobbers(&self.cx.feat)),
        };
        self.e(MI::Call { target, uses, clobbers });
        let junk = B::r(self.cx.feat.scratch());
        for _ in 0..pushed {
            self.e(MI::R1(Op1::Pop, junk));
        }
        if let Some(v) = result {
            if self.needed[v.index()] {
                let d = self.unit(v);
                let n = self.nb(v);
                self.from_phys(d, n, 24);
            }
        }
        Ok(())
    }

    fn lower_intrinsic(&mut self, name: &str, args: &[Value], result: Option<Value>) -> Result<bool, String> {
        let Some(intr) = name.strip_prefix('@') else {
            return Ok(false);
        };
        let no_result = |r: Option<Value>| -> Result<(), String> {
            if r.is_some() {
                Err(format!("Intrinsic @{} does not return a value", intr))
            } else {
                Ok(())
            }
        };
        let raw = |w: u16| MI::Raw { words: vec![w], uses: vec![], defs: vec![] };
        match intr {
            "nop" | "cli" | "sei" | "wdr" | "sleep" | "break" => {
                if !args.is_empty() {
                    return Err(format!("Intrinsic @{} expects no arguments", intr));
                }
                no_result(result)?;
                let w = match intr {
                    "nop" => 0x0000,
                    "cli" => 0x94F8,
                    "sei" => 0x9478,
                    "wdr" => 0x95A8,
                    "sleep" => 0x9588,
                    _ => 0x9598,
                };
                self.e(raw(w));
                Ok(true)
            }
            "swap" => {
                no_result(result)?;
                if args.len() != 1 {
                    return Err("Intrinsic @swap expects exactly 1 literal register argument".to_string());
                }
                let r = self.reg_arg(args, 0, "@swap")?;
                self.e(MI::Raw { words: vec![0x9402 | ((r as u16) << 4)], uses: vec![r], defs: vec![r] });
                Ok(true)
            }
            "movw" => {
                no_result(result)?;
                if args.len() != 2 {
                    return Err("Intrinsic @movw expects exactly 2 literal register arguments".to_string());
                }
                let rd = self.reg_arg(args, 0, "@movw")?;
                let rr = self.reg_arg(args, 1, "@movw")?;
                if rd != rr {
                    let m = |d: u8, r: u8| 0x2C00 | ((d as u16) << 4) | (((r & 0x10) as u16) << 5) | (r & 0x0F) as u16;
                    let words = if self.cx.feat.movw && rd % 2 == 0 && rr % 2 == 0 {
                        vec![0x0100 | (((rd / 2) as u16) << 4) | (rr / 2) as u16]
                    } else {
                        vec![m(rd, rr), m(rd + 1, rr + 1)]
                    };
                    self.e(MI::Raw { words, uses: vec![rr, rr + 1], defs: vec![rd, rd + 1] });
                }
                Ok(true)
            }
            "mul" => {
                no_result(result)?;
                if args.len() != 2 {
                    return Err("Intrinsic @mul expects exactly 2 literal register arguments".to_string());
                }
                if !self.cx.feat.mul {
                    return Err("Memory Error: @mul requires a hardware multiplier on this backend".to_string());
                }
                let rd = self.reg_arg(args, 0, "@mul")?;
                let rr = self.reg_arg(args, 1, "@mul")?;
                self.e(MI::Raw {
                    words: vec![0x9C00 | (((rr & 0x10) as u16) << 5) | ((rd as u16) << 4) | ((rr & 0x0F) as u16)],
                    uses: vec![rd, rr],
                    defs: vec![0, 1],
                });
                // Keep the zero-register invariant: the product's low byte stays in r0.
                self.clr_r1();
                Ok(true)
            }
            "goto" => {
                no_result(result)?;
                if args.len() != 1 {
                    return Err("Intrinsic @goto expects exactly 1 literal address".to_string());
                }
                let target = self.lit_arg(args, 0, "@goto")? as u32;
                self.e(MI::Raw {
                    words: vec![
                        0x940C | ((((target >> 17) & 0x1F) as u16) << 4) | ((target >> 16) & 0x01) as u16,
                        (target & 0xFFFF) as u16,
                    ],
                    uses: vec![],
                    defs: vec![],
                });
                Ok(true)
            }
            "spm" => {
                no_result(result)?;
                if args.len() != 4 {
                    return Err("Intrinsic @spm expects (spmcsr_addr, cmd, zaddr, word)".to_string());
                }
                if !self.cx.core.supports_spm() {
                    return Err("Memory Error: @spm requires SPM self-programming on this target".to_string());
                }
                let spmcsr = self.lit_arg(args, 0, "@spm")? as u16;
                if spmcsr == 0 {
                    return Err(
                        "Memory Error: @spm is not available on this target (no classic SPMCSR register; it self-programs via NVMCTRL)"
                            .to_string(),
                    );
                }
                if self.nb(args[2]) != 2 || self.nb(args[3]) != 2 {
                    return Err("Intrinsic @spm: zaddr and word must be 16-bit values".to_string());
                }
                // r20 = command, Z = address, r22:r23 = data word (moved to r1:r0).
                let cmd = args[1];
                let zt = self.tmp(Kind::Word);
                self.copy_into(zt, args[2]);
                let wt = self.tmp(Kind::Word);
                self.copy_into(wt, args[3]);
                let ct = self.tmp(Kind::Byte);
                self.copy_into(ct, cmd);
                self.e(MI::ParCopy(vec![(20, ct), (Z, zt), (pw(22), wt)]));
                let mut words: Vec<u16> = Vec::new();
                words.push(0x2C06); // mov r0, r22
                words.push(0x2C17); // mov r1, r23
                let io = self.io_num(spmcsr);
                // wait: r21 = SPMCSR ; sbrc r21,0 ; rjmp wait
                match io {
                    Some(a) => {
                        let a = a as u16;
                        words.push(0xB000 | ((a & 0x30) << 5) | (21 << 4) | (a & 0x0F));
                        words.push(0xFC00 | (21 << 4));
                        words.push(0xC000 | ((-3i16) as u16 & 0x0FFF));
                        words.push(0xB800 | ((a & 0x30) << 5) | (20 << 4) | (a & 0x0F));
                    }
                    None => {
                        words.push(0x9000 | (21 << 4));
                        words.push(spmcsr);
                        words.push(0xFC00 | (21 << 4));
                        words.push(0xC000 | ((-4i16) as u16 & 0x0FFF));
                        words.push(0x9200 | (20 << 4));
                        words.push(spmcsr);
                    }
                }
                words.push(0x95E8); // spm
                words.push(0x2411); // clr r1
                self.e(MI::Raw { words, uses: vec![20, 22, 23, 30, 31], defs: vec![0, 1, 21] });
                Ok(true)
            }
            "burn" => {
                no_result(result)?;
                if args.len() != 1 {
                    return Err("Intrinsic @burn expects exactly 1 argument".to_string());
                }
                let cycles = self.lit_arg(args, 0, "@burn")?;
                if cycles > 0 {
                    let words = burn_words(cycles as u32, self.cx.feat.adiw);
                    self.e(MI::Raw { words, uses: vec![], defs: vec![] });
                }
                Ok(true)
            }
            // Non-literal `@burn` operand (see build_ast): exactly 4 cycles per
            // iteration, also when the operand has been folded to a constant.
            "burn_loop" => {
                no_result(result)?;
                if args.len() != 1 {
                    return Err("Intrinsic @burn expects exactly 1 argument".to_string());
                }
                if self.nb(args[0]) == 2 {
                    let u = self.whole(args[0]);
                    self.e(MI::ParCopy(vec![(Z, u)]));
                    let words = if self.cx.feat.adiw {
                        vec![0x9730, 0xF011, 0x9731, 0xF7F1]
                    } else {
                        vec![0x50E0, 0x40F0, 0xF019, 0x50E1, 0x40F0, 0xF7E9]
                    };
                    self.e(MI::Raw { words, uses: vec![30, 31], defs: vec![30, 31] });
                } else {
                    let s = self.reg(args[0], 0);
                    self.e(MI::mov(B::r(30), s));
                    self.e(MI::Raw {
                        words: vec![0x23EE, 0xF011, 0x95EA, 0xF7F1],
                        uses: vec![30],
                        defs: vec![30],
                    });
                }
                Ok(true)
            }
            "swtch" => {
                no_result(result)?;
                if args.len() != 2 {
                    return Err("Intrinsic @swtch expects (old_sp_ptr, new_sp)".to_string());
                }
                if !self.cx.feat.low_regs {
                    return Err(
                        "Memory Error: @swtch requires the r2-r15 callee-saved register file, which the reduced AVRrc core does not have".to_string(),
                    );
                }
                if self.nb(args[0]) != 2 || self.nb(args[1]) != 2 {
                    return Err("Intrinsic @swtch: old_sp_ptr and new_sp must be 16-bit values".to_string());
                }
                let t0 = self.tmp(Kind::Word);
                self.copy_into(t0, args[0]);
                let t1 = self.tmp(Kind::Word);
                self.copy_into(t1, args[1]);
                self.e(MI::ParCopy(vec![(Z, t0), (X, t1)]));
                let resume = self.mf.new_label();
                self.e(MI::LocalAddr { d: pw(24), l: resume });
                // Every register the allocator may use is dead across the switch:
                // the resumed context reloads what it needs.
                let mut all: Vec<u8> = (2..=27).collect();
                all.extend([30, 31, 0]);
                let mut words = vec![
                    0x93CF, // push r28
                    0x93DF, // push r29
                    0x938F, // push r24 (resume address, low byte)
                    0x939F, // push r25
                ];
                if self.cx.ret_addr_bytes == 3 {
                    // 22-bit PC: RET pops a third (most significant) byte.
                    words.extend([0x2400, 0x920F]); // eor r0, r0 ; push r0
                }
                words.extend([
                        0xB78D, // in  r24, SPL
                        0x9381, // st  Z+, r24
                        0xB78E, // in  r24, SPH
                        0x8380, // st  Z, r24
                        0xBFBE, // out SPH, r27
                        0xBFAD, // out SPL, r26
                        0x9508, // ret
                ]);
                self.e(MI::Raw {
                    words,
                    uses: vec![24, 25, 26, 27, 30, 31],
                    defs: all,
                });
                self.e(MI::Jmp(resume));
                self.e(MI::Label(resume));
                self.e(MI::Raw { words: vec![0x91DF, 0x91CF], uses: vec![], defs: vec![] }); // pop r29 ; pop r28
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

enum CmpOut {
    Const(bool),
    Flags(CC),
    Skip(Skip),
}

fn swap_cond(c: Cond) -> Cond {
    match c {
        Cond::Lt => Cond::Gt,
        Cond::Gt => Cond::Lt,
        Cond::Le => Cond::Ge,
        Cond::Ge => Cond::Le,
        other => other,
    }
}

fn cc_for(c: Cond, signed: bool) -> CC {
    match (c, signed) {
        (Cond::Eq, _) => CC::EQ,
        (Cond::Ne, _) => CC::NE,
        (Cond::Lt, false) => CC::LO,
        (Cond::Ge, false) => CC::SH,
        (Cond::Lt, true) => CC::LT,
        (Cond::Ge, true) => CC::GE,
        _ => unreachable!("Gt/Le are normalized away"),
    }
}

/// Cycle-exact busy wait (same sequences and accounting as before, so `@burn`
/// timing is unchanged): r24/r25 are saved and restored around the loops.
fn burn_words(mut cycles: u32, adiw: bool) -> Vec<u16> {
    let mut w: Vec<u16> = Vec::new();
    let ldi = |d: u16, k: u16| 0xE000 | ((k & 0xF0) << 4) | ((d - 16) << 4) | (k & 0x0F);
    let loop16 = |w: &mut Vec<u16>| {
        if adiw {
            w.push(0x9701); // sbiw r24, 1
            w.push(0xF7F1); // brne .-2
        } else {
            w.push(0x5081); // subi r24, 1
            w.push(0x4090); // sbci r25, 0
            w.push(0xF7E9); // brne .-3
        }
    };
    while cycles >= 260009 {
        w.push(0x938F);
        w.push(0x939F);
        w.push(ldi(24, 65000 & 0xFF));
        w.push(ldi(25, 65000 >> 8));
        loop16(&mut w);
        w.push(0x919F);
        w.push(0x918F);
        cycles -= 260009;
    }
    if cycles >= 13 {
        let x = (cycles - 9) / 4;
        if x > 0 && x <= 65535 {
            w.push(0x938F);
            w.push(0x939F);
            w.push(ldi(24, (x & 0xFF) as u16));
            w.push(ldi(25, (x >> 8) as u16));
            loop16(&mut w);
            w.push(0x919F);
            w.push(0x918F);
            cycles -= 4 * x + 9;
        }
    } else if cycles >= 7 {
        let x = (cycles - 4) / 3;
        if x > 0 && x <= 255 {
            w.push(0x938F);
            w.push(ldi(24, x as u16));
            w.push(0x958A); // dec r24
            w.push(0xF7F1); // brne .-2
            w.push(0x918F);
            cycles -= 3 * x + 4;
        }
    }
    while cycles >= 2 {
        w.push(0xC000);
        cycles -= 2;
    }
    if cycles == 1 {
        w.push(0x0000);
    }
    w
}
