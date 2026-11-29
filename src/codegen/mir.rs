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

//! Machine IR for the AVR backend.
//!
//! Instruction selection lowers SSA into this structured form over *units*: a
//! unit is either a physical register, a physical register pair, or a virtual
//! register (8-bit `Byte` or 16-bit `Word`, the latter always allocated to an
//! even-aligned adjacent pair). Every later stage — liveness, register
//! allocation, peephole, branch layout and encoding — works on this one form,
//! so each instruction describes its own operands (role + register class).

use std::fmt::Write as _;

/// Allocation unit. `0..32` are the physical byte registers r0..r31,
/// `32..48` the physical pairs (r0:r1 .. r30:r31), `48..` virtual registers.
pub type Unit = u32;
pub const FIRST_VREG: Unit = 48;

/// Physical pair unit whose low register is `lo` (must be even).
pub const fn pw(lo: u8) -> Unit {
    32 + (lo as u32) / 2
}
pub const X: Unit = pw(26);
pub const Y: Unit = pw(28);
pub const Z: Unit = pw(30);

pub fn is_phys(u: Unit) -> bool {
    u < FIRST_VREG
}
pub fn is_phys_word(u: Unit) -> bool {
    (32..FIRST_VREG).contains(&u)
}

/// One byte of a unit: `(unit, hi)`. For byte units `hi` is always false.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct B(pub Unit, pub bool);

impl B {
    /// Physical byte register.
    pub const fn r(n: u8) -> B {
        B(n as u32, false)
    }
    /// Physical register number, if this byte lives in a physical unit.
    pub fn phys(self) -> Option<u8> {
        if self.0 < 32 {
            Some(self.0 as u8)
        } else if self.0 < FIRST_VREG {
            Some(((self.0 - 32) * 2) as u8 + self.1 as u8)
        } else {
            None
        }
    }
    /// Normalizes a physical-pair byte to the plain physical byte register.
    pub fn norm(self) -> B {
        match self.phys() {
            Some(p) => B::r(p),
            None => self,
        }
    }
}

pub fn lo(u: Unit) -> B {
    B(u, false).norm()
}
pub fn hi(u: Unit) -> B {
    B(u, true).norm()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Byte,
    Word,
}

/// Local label id (unique within a function).
pub type L = u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op2 {
    Add,
    Adc,
    Sub,
    Sbc,
    And,
    Or,
    Eor,
    Cp,
    Cpc,
    Mov,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpI {
    Ldi,
    Subi,
    Sbci,
    Andi,
    Ori,
    Cpi,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op1 {
    Com,
    Neg,
    Inc,
    Dec,
    Lsr,
    Asr,
    Ror,
    Swap,
    Push,
    Pop,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PMode {
    Plain,
    PostInc,
    PreDec,
}

/// Branch condition: SREG bit `bit` is set (`set`) or clear.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CC {
    pub bit: u8,
    pub set: bool,
}
impl CC {
    pub const EQ: CC = CC { bit: 1, set: true };
    pub const NE: CC = CC { bit: 1, set: false };
    pub const LO: CC = CC { bit: 0, set: true };
    pub const SH: CC = CC { bit: 0, set: false };
    pub const MI: CC = CC { bit: 2, set: true };
    pub const PL: CC = CC { bit: 2, set: false };
    pub const LT: CC = CC { bit: 4, set: true };
    pub const GE: CC = CC { bit: 4, set: false };
    pub fn inv(self) -> CC {
        CC { bit: self.bit, set: !self.set }
    }
}

/// Condition of a one-instruction skip (the *skip happens* when it holds).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Skip {
    /// SBRC/SBRS: skip if bit of register is clear (`set == false`) / set.
    RegBit { r: B, bit: u8, set: bool },
    /// SBIC/SBIS on a low I/O register.
    IoBit { io: u8, bit: u8, set: bool },
    /// CPSE: skip if the two registers are equal.
    Eq { a: B, b: B },
}
impl Skip {
    pub fn inv(self) -> Option<Skip> {
        match self {
            Skip::RegBit { r, bit, set } => Some(Skip::RegBit { r, bit, set: !set }),
            Skip::IoBit { io, bit, set } => Some(Skip::IoBit { io, bit, set: !set }),
            Skip::Eq { .. } => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Target {
    /// A function / runtime routine by global label.
    Sym(String),
    /// Indirect through Z (ICALL).
    Indirect,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum MI {
    /// Two-register ALU op `d = d op r` (Cp/Cpc only set flags, Mov copies).
    RR(Op2, B, B),
    /// Register-immediate op; the register must be r16..r31.
    RI(OpI, B, u8),
    R1(Op1, B),
    /// MUL d, r: unsigned 8x8 -> r1:r0.
    Mul(B, B),
    Movw(Unit, Unit),
    Adiw(Unit, u8),
    Sbiw(Unit, u8),
    Ld(B, Unit, PMode),
    St(Unit, PMode, B),
    /// LDD d, p+q (p is Y or Z).
    Ldd(B, Unit, u8),
    Std(Unit, u8, B),
    Lds(B, u16),
    Sts(u16, B),
    /// LPM d, Z / Z+ (pointer operand is always the physical Z).
    Lpm(B, bool),
    In(B, u8),
    Out(u8, B),
    Sbi(u8, u8),
    Cbi(u8, u8),
    Bst(B, u8),
    Bld(B, u8),
    /// A skip instruction guarding exactly one following instruction.
    Guard(Skip, Box<MI>),
    /// Load the word address of a code label (`byte == false`, for ICALL) or its
    /// byte address (for LPM) into an upper pair.
    LabelAddr { d: Unit, sym: String, byte: bool },
    /// Load the word address of a *local* label into an upper pair.
    LocalAddr { d: Unit, l: L },
    /// `d` = address of the first stack-passed argument byte (SP at entry plus
    /// the return address); expanded once the prologue's push count is known.
    SpAddr { d: Unit },
    /// Call. `uses` are the physical registers carrying arguments, `defs` the
    /// physical registers it may overwrite (including results).
    Call { target: Target, uses: Vec<u8>, clobbers: u32 },
    /// Raw machine words with explicit physical register effects.
    Raw { words: Vec<u16>, uses: Vec<u8>, defs: Vec<u8> },
    /// Parallel copy of whole units (phi moves / argument marshalling).
    ParCopy(Vec<(Unit, Unit)>),
    /// Keeps the listed bytes alive (no code).
    Keep(Vec<B>),

    // ---- block structure / terminators ----
    Label(L),
    Jmp(L),
    /// Conditional branch on an SREG bit: to `t` if it holds, else to `f`.
    Br { cc: CC, t: L, f: L },
    /// Branch using a skip condition: to `t` if `skip` holds, else to `f`.
    BrSkip { skip: Skip, t: L, f: L },
    /// Tail jump to another function.
    TailJmp { target: Target, uses: Vec<u8> },
    Ret { uses: Vec<u8> },
    Reti,
    /// Infinite self loop (`rjmp .`): the program's halt point.
    Halt,
    /// Emitted only by final layout: one-way conditional branch (falls through
    /// otherwise) and a bare skip instruction.
    BrIf(CC, L),
    SkipIf(Skip),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Use,
    Def,
    UseDef,
}

/// Register class required by an operand position.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cls {
    Any,
    /// r16..r31.
    Upper,
    /// Word: any aligned pair.
    WAny,
    /// Word usable by ADIW/SBIW: r24, X, Y, Z.
    WAdiw,
    /// Word pointer: X, Y, Z.
    WPtr,
    /// Word pointer with displacement: Y, Z.
    WPtrQ,
    /// Word in r16..r31.
    WUpper,
}

#[derive(Clone, Copy, Debug)]
pub enum Opnd {
    Byte(B, Role, Cls),
    Word(Unit, Role, Cls),
}

impl MI {
    pub fn mov(d: B, s: B) -> MI {
        MI::RR(Op2::Mov, d, s)
    }
    pub fn ldi(d: B, k: u8) -> MI {
        MI::RI(OpI::Ldi, d, k)
    }

    /// Enumerates register operands with their roles and class constraints.
    pub fn operands(&self, f: &mut dyn FnMut(Opnd)) {
        use Opnd::*;
        use Role::*;
        match self {
            MI::RR(op, d, r) => match op {
                Op2::Cp | Op2::Cpc => {
                    f(Byte(*d, Use, Cls::Any));
                    f(Byte(*r, Use, Cls::Any));
                }
                Op2::Mov => {
                    f(Byte(*r, Use, Cls::Any));
                    f(Byte(*d, Def, Cls::Any));
                }
                Op2::Eor | Op2::Sub if d == r => {
                    // clr idiom: a pure definition.
                    f(Byte(*d, Def, Cls::Any));
                }
                _ => {
                    f(Byte(*r, Use, Cls::Any));
                    f(Byte(*d, UseDef, Cls::Any));
                }
            },
            MI::RI(op, d, _) => match op {
                OpI::Ldi => f(Byte(*d, Def, Cls::Upper)),
                OpI::Cpi => f(Byte(*d, Use, Cls::Upper)),
                _ => f(Byte(*d, UseDef, Cls::Upper)),
            },
            MI::R1(op, d) => match op {
                Op1::Push => f(Byte(*d, Use, Cls::Any)),
                Op1::Pop => f(Byte(*d, Def, Cls::Any)),
                _ => f(Byte(*d, UseDef, Cls::Any)),
            },
            MI::Mul(d, r) => {
                f(Byte(*d, Use, Cls::Any));
                f(Byte(*r, Use, Cls::Any));
                f(Byte(B::r(0), Def, Cls::Any));
                f(Byte(B::r(1), Def, Cls::Any));
            }
            MI::Movw(d, s) => {
                f(Word(*s, Use, Cls::WAny));
                f(Word(*d, Def, Cls::WAny));
            }
            MI::Adiw(d, _) | MI::Sbiw(d, _) => f(Word(*d, UseDef, Cls::WAdiw)),
            MI::Ld(d, p, mode) => {
                f(Word(*p, if *mode == PMode::Plain { Use } else { UseDef }, Cls::WPtr));
                f(Byte(*d, Def, Cls::Any));
            }
            MI::St(p, mode, s) => {
                f(Byte(*s, Use, Cls::Any));
                f(Word(*p, if *mode == PMode::Plain { Use } else { UseDef }, Cls::WPtr));
            }
            MI::Ldd(d, p, _) => {
                f(Word(*p, Use, Cls::WPtrQ));
                f(Byte(*d, Def, Cls::Any));
            }
            MI::Std(p, _, s) => {
                f(Byte(*s, Use, Cls::Any));
                f(Word(*p, Use, Cls::WPtrQ));
            }
            MI::Lds(d, _) => f(Byte(*d, Def, Cls::Any)),
            MI::Sts(_, s) => f(Byte(*s, Use, Cls::Any)),
            MI::Lpm(d, inc) => {
                f(Word(Z, if *inc { UseDef } else { Use }, Cls::WPtr));
                f(Byte(*d, Def, Cls::Any));
            }
            MI::In(d, _) => f(Byte(*d, Def, Cls::Any)),
            MI::Out(_, s) => f(Byte(*s, Use, Cls::Any)),
            MI::Sbi(..) | MI::Cbi(..) => {}
            MI::Bst(r, _) => f(Byte(*r, Use, Cls::Any)),
            MI::Bld(r, _) => f(Byte(*r, UseDef, Cls::Any)),
            MI::Guard(skip, inner) => {
                skip_operands(skip, f);
                // The guarded instruction may or may not execute: its definitions
                // do not kill, so report them as use+def.
                inner.operands(&mut |o| match o {
                    Byte(b, Def, c) => f(Byte(b, UseDef, c)),
                    Word(u, Def, c) => f(Word(u, UseDef, c)),
                    other => f(other),
                });
            }
            MI::LabelAddr { d, .. } | MI::LocalAddr { d, .. } => f(Word(*d, Def, Cls::WUpper)),
            MI::SpAddr { d } => f(Word(*d, Def, Cls::WPtr)),
            MI::Call { target, uses, clobbers } => {
                if *target == Target::Indirect {
                    f(Word(Z, Use, Cls::WPtr));
                }
                for &u in uses {
                    f(Byte(B::r(u), Use, Cls::Any));
                }
                for r in 0..32u8 {
                    if clobbers & (1 << r) != 0 {
                        f(Byte(B::r(r), Def, Cls::Any));
                    }
                }
            }
            MI::Raw { uses, defs, .. } => {
                for &u in uses {
                    f(Byte(B::r(u), Use, Cls::Any));
                }
                for &d in defs {
                    f(Byte(B::r(d), Def, Cls::Any));
                }
            }
            MI::ParCopy(moves) => {
                for (_, s) in moves {
                    f(Word(*s, Use, Cls::WAny));
                }
                for (d, _) in moves {
                    f(Word(*d, Def, Cls::WAny));
                }
            }
            MI::Keep(bs) => {
                for b in bs {
                    f(Byte(*b, Use, Cls::Any));
                }
            }
            MI::Label(_) | MI::Jmp(_) | MI::Br { .. } | MI::Reti | MI::Halt | MI::BrIf(..) => {}
            MI::BrSkip { skip, .. } | MI::SkipIf(skip) => skip_operands(skip, f),
            MI::TailJmp { target, uses } => {
                if *target == Target::Indirect {
                    f(Word(Z, Use, Cls::WPtr));
                }
                for &u in uses {
                    f(Byte(B::r(u), Use, Cls::Any));
                }
            }
            MI::Ret { uses } => {
                for &u in uses {
                    f(Byte(B::r(u), Use, Cls::Any));
                }
            }
        }
    }

    /// Rewrites every register reference (used after allocation).
    pub fn map_regs(&mut self, mb: &dyn Fn(B) -> B, mw: &dyn Fn(Unit) -> Unit) {
        match self {
            MI::RR(_, d, r) | MI::Mul(d, r) => {
                *d = mb(*d);
                *r = mb(*r);
            }
            MI::RI(_, d, _) | MI::R1(_, d) | MI::Lds(d, _) | MI::Sts(_, d) | MI::In(d, _)
            | MI::Out(_, d) | MI::Bst(d, _) | MI::Bld(d, _) | MI::Lpm(d, _) => *d = mb(*d),
            MI::Movw(d, s) => {
                *d = mw(*d);
                *s = mw(*s);
            }
            MI::Adiw(d, _) | MI::Sbiw(d, _) => *d = mw(*d),
            MI::Ld(d, p, _) | MI::Ldd(d, p, _) => {
                *d = mb(*d);
                *p = mw(*p);
            }
            MI::St(p, _, s) | MI::Std(p, _, s) => {
                *s = mb(*s);
                *p = mw(*p);
            }
            MI::Guard(skip, inner) => {
                map_skip(skip, mb);
                inner.map_regs(mb, mw);
            }
            MI::LabelAddr { d, .. } | MI::LocalAddr { d, .. } | MI::SpAddr { d } => *d = mw(*d),
            MI::ParCopy(moves) => {
                for (d, s) in moves.iter_mut() {
                    *d = mw(*d);
                    *s = mw(*s);
                }
            }
            MI::Keep(bs) => {
                for b in bs.iter_mut() {
                    *b = mb(*b);
                }
            }
            MI::BrSkip { skip, .. } | MI::SkipIf(skip) => map_skip(skip, mb),
            MI::Sbi(..) | MI::Cbi(..) | MI::Call { .. } | MI::Raw { .. } | MI::Label(_)
            | MI::Jmp(_) | MI::Br { .. } | MI::TailJmp { .. } | MI::Ret { .. } | MI::Reti
            | MI::Halt | MI::BrIf(..) => {}
        }
    }

    pub fn is_terminator(&self) -> bool {
        matches!(
            self,
            MI::Jmp(_) | MI::Br { .. } | MI::BrSkip { .. } | MI::TailJmp { .. } | MI::Ret { .. }
                | MI::Reti | MI::Halt
        )
    }

    pub fn successors(&self) -> Vec<L> {
        match self {
            MI::Jmp(l) => vec![*l],
            MI::Br { t, f, .. } | MI::BrSkip { t, f, .. } => vec![*t, *f],
            _ => vec![],
        }
    }

    /// True when executing the instruction may change SREG flags that a later
    /// conditional branch could observe.
    pub fn writes_flags(&self) -> bool {
        match self {
            MI::RR(op, ..) => !matches!(op, Op2::Mov),
            MI::RI(op, ..) => !matches!(op, OpI::Ldi),
            MI::R1(op, _) => !matches!(op, Op1::Push | Op1::Pop | Op1::Swap),
            MI::Mul(..) | MI::Adiw(..) | MI::Sbiw(..) | MI::Bst(..) => true,
            MI::Out(0x3F, _) => true,
            MI::Guard(_, inner) => inner.writes_flags(),
            MI::Call { .. } | MI::Raw { .. } => true,
            _ => false,
        }
    }

    /// True when the instruction overwrites every arithmetic flag (so earlier
    /// flag values cannot be observed past it).
    pub fn kills_flags(&self) -> bool {
        match self {
            MI::RR(op, ..) => matches!(op, Op2::Add | Op2::Adc | Op2::Sub | Op2::Sbc | Op2::Cp | Op2::Cpc),
            MI::RI(op, ..) => matches!(op, OpI::Subi | OpI::Sbci | OpI::Cpi),
            MI::R1(op, _) => matches!(op, Op1::Com | Op1::Neg | Op1::Lsr | Op1::Asr | Op1::Ror),
            MI::Adiw(..) | MI::Sbiw(..) | MI::Call { .. } => true,
            _ => false,
        }
    }

    /// True when the instruction reads SREG flags (carry chains, BLD, branches).
    pub fn reads_flags(&self) -> bool {
        match self {
            MI::RR(op, ..) => matches!(op, Op2::Adc | Op2::Sbc | Op2::Cpc),
            MI::RI(op, ..) => matches!(op, OpI::Sbci),
            MI::R1(op, _) => matches!(op, Op1::Ror),
            MI::Bld(..) | MI::Br { .. } | MI::BrIf(..) => true,
            MI::In(_, 0x3F) => true,
            MI::Guard(_, inner) => inner.reads_flags(),
            MI::Raw { .. } => true,
            _ => false,
        }
    }

    /// True when removing the instruction is safe if all its register
    /// definitions are dead (no memory, I/O, stack or control effect).
    pub fn is_pure(&self) -> bool {
        match self {
            MI::RR(op, ..) => !matches!(op, Op2::Cp | Op2::Cpc),
            MI::RI(op, ..) => !matches!(op, OpI::Cpi),
            MI::R1(op, _) => !matches!(op, Op1::Push | Op1::Pop),
            MI::Movw(..) | MI::Adiw(..) | MI::Sbiw(..) | MI::Mul(..) | MI::Bld(..)
            | MI::LabelAddr { .. } | MI::LocalAddr { .. } | MI::SpAddr { .. } => true,
            // Plain loads from RAM/flash have no side effect; post-inc/pre-dec
            // forms also define the pointer, which the def check covers.
            MI::Ld(..) | MI::Ldd(..) | MI::Lds(..) | MI::Lpm(..) => true,
            MI::Guard(_, inner) => inner.is_pure(),
            MI::ParCopy(_) => true,
            _ => false,
        }
    }
}

fn skip_operands(skip: &Skip, f: &mut dyn FnMut(Opnd)) {
    match skip {
        Skip::RegBit { r, .. } => f(Opnd::Byte(*r, Role::Use, Cls::Any)),
        Skip::IoBit { .. } => {}
        Skip::Eq { a, b } => {
            f(Opnd::Byte(*a, Role::Use, Cls::Any));
            f(Opnd::Byte(*b, Role::Use, Cls::Any));
        }
    }
}

fn map_skip(skip: &mut Skip, mb: &dyn Fn(B) -> B) {
    match skip {
        Skip::RegBit { r, .. } => *r = mb(*r),
        Skip::IoBit { .. } => {}
        Skip::Eq { a, b } => {
            *a = mb(*a);
            *b = mb(*b);
        }
    }
}

/// A function in machine IR: a flat instruction stream where `Label`s start
/// basic blocks and every block ends in a terminator.
pub struct MFunc {
    pub name: String,
    pub insts: Vec<MI>,
    /// Kind of each virtual unit, indexed by `unit - FIRST_VREG`.
    pub kinds: Vec<Kind>,
    pub next_label: L,
    /// Units that hold a rematerializable constant: `(lo, hi)` bytes. Spilling
    /// such a unit reloads the immediate instead of using memory.
    pub remat: std::collections::HashMap<Unit, RematSrc>,
    /// Data addresses `[start, end)` of the static slots the register allocator
    /// created (spill and split slots), private to this function.
    pub spill_static: (u16, u16),
    /// Frame offsets `[start, end)` of the allocator's slots in a reentrant frame.
    pub spill_frame: (u16, u16),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RematSrc {
    Const(u16),
    Label { sym: String, byte: bool },
}

impl MFunc {
    pub fn new(name: &str) -> Self {
        MFunc {
            name: name.to_string(),
            insts: Vec::new(),
            kinds: Vec::new(),
            next_label: 0,
            remat: std::collections::HashMap::new(),
            spill_static: (0, 0),
            spill_frame: (0, 0),
        }
    }
    pub fn new_unit(&mut self, k: Kind) -> Unit {
        self.kinds.push(k);
        FIRST_VREG + self.kinds.len() as u32 - 1
    }
    pub fn kind(&self, u: Unit) -> Kind {
        if u < 32 {
            Kind::Byte
        } else if u < FIRST_VREG {
            Kind::Word
        } else {
            self.kinds[(u - FIRST_VREG) as usize]
        }
    }
    pub fn new_label(&mut self) -> L {
        self.next_label += 1;
        self.next_label - 1
    }
    pub fn num_units(&self) -> usize {
        FIRST_VREG as usize + self.kinds.len()
    }
}

// -------------------------------------------------------------------------------------------------
// Printing (assembly listing)
// -------------------------------------------------------------------------------------------------

fn fmt_b(b: B) -> String {
    match b.phys() {
        Some(p) => format!("r{}", p),
        None => format!("v{}{}", b.0 - FIRST_VREG, if b.1 { ".h" } else { "" }),
    }
}

fn fmt_w(u: Unit) -> String {
    match u {
        X => "X".to_string(),
        Y => "Y".to_string(),
        Z => "Z".to_string(),
        _ if u < 32 => format!("r{}", u),
        _ if u < FIRST_VREG => format!("r{}", (u - 32) * 2),
        _ => format!("w{}", u - FIRST_VREG),
    }
}

fn fmt_skip(s: &Skip) -> String {
    match s {
        Skip::RegBit { r, bit, set } => {
            format!("{} {}, {}", if *set { "sbrs" } else { "sbrc" }, fmt_b(*r), bit)
        }
        Skip::IoBit { io, bit, set } => {
            format!("{} 0x{:02x}, {}", if *set { "sbis" } else { "sbic" }, io, bit)
        }
        Skip::Eq { a, b } => format!("cpse {}, {}", fmt_b(*a), fmt_b(*b)),
    }
}

fn cc_name(cc: CC) -> &'static str {
    match (cc.bit, cc.set) {
        (0, true) => "brcs",
        (0, false) => "brcc",
        (1, true) => "breq",
        (1, false) => "brne",
        (2, true) => "brmi",
        (2, false) => "brpl",
        (3, true) => "brvs",
        (3, false) => "brvc",
        (4, true) => "brlt",
        (4, false) => "brge",
        (5, true) => "brhs",
        (5, false) => "brhc",
        (6, true) => "brts",
        (6, false) => "brtc",
        (7, true) => "brie",
        _ => "brid",
    }
}

pub fn fmt_inst(i: &MI, fname: &str) -> String {
    let ll = |l: &L| format!(".L{}_{}", fname.trim_start_matches('@'), l);
    match i {
        MI::RR(op, d, r) => {
            let n = match op {
                Op2::Add if d == r => return format!("lsl {}", fmt_b(*d)),
                Op2::Adc if d == r => return format!("rol {}", fmt_b(*d)),
                Op2::Eor if d == r => return format!("clr {}", fmt_b(*d)),
                Op2::And if d == r => return format!("tst {}", fmt_b(*d)),
                Op2::Add => "add",
                Op2::Adc => "adc",
                Op2::Sub => "sub",
                Op2::Sbc => "sbc",
                Op2::And => "and",
                Op2::Or => "or",
                Op2::Eor => "eor",
                Op2::Cp => "cp",
                Op2::Cpc => "cpc",
                Op2::Mov => "mov",
            };
            format!("{} {}, {}", n, fmt_b(*d), fmt_b(*r))
        }
        MI::RI(op, d, k) => {
            let n = match op {
                OpI::Ldi => "ldi",
                OpI::Subi => "subi",
                OpI::Sbci => "sbci",
                OpI::Andi => "andi",
                OpI::Ori => "ori",
                OpI::Cpi => "cpi",
            };
            format!("{} {}, 0x{:02x}", n, fmt_b(*d), k)
        }
        MI::R1(op, d) => {
            let n = match op {
                Op1::Com => "com",
                Op1::Neg => "neg",
                Op1::Inc => "inc",
                Op1::Dec => "dec",
                Op1::Lsr => "lsr",
                Op1::Asr => "asr",
                Op1::Ror => "ror",
                Op1::Swap => "swap",
                Op1::Push => "push",
                Op1::Pop => "pop",
            };
            format!("{} {}", n, fmt_b(*d))
        }
        MI::Mul(d, r) => format!("mul {}, {}", fmt_b(*d), fmt_b(*r)),
        MI::Movw(d, s) => format!("movw {}, {}", fmt_w(*d), fmt_w(*s)),
        MI::Adiw(d, k) => format!("adiw {}, {}", fmt_w(*d), k),
        MI::Sbiw(d, k) => format!("sbiw {}, {}", fmt_w(*d), k),
        MI::Ld(d, p, m) => format!("ld {}, {}", fmt_b(*d), fmt_ptr(*p, *m)),
        MI::St(p, m, s) => format!("st {}, {}", fmt_ptr(*p, *m), fmt_b(*s)),
        MI::Ldd(d, p, q) => format!("ldd {}, {}+{}", fmt_b(*d), fmt_w(*p), q),
        MI::Std(p, q, s) => format!("std {}+{}, {}", fmt_w(*p), q, fmt_b(*s)),
        MI::Lds(d, a) => format!("lds {}, 0x{:04x}", fmt_b(*d), a),
        MI::Sts(a, s) => format!("sts 0x{:04x}, {}", a, fmt_b(*s)),
        MI::Lpm(d, inc) => format!("lpm {}, Z{}", fmt_b(*d), if *inc { "+" } else { "" }),
        MI::In(d, a) => format!("in {}, 0x{:02x}", fmt_b(*d), a),
        MI::Out(a, s) => format!("out 0x{:02x}, {}", a, fmt_b(*s)),
        MI::Sbi(a, b) => format!("sbi 0x{:02x}, {}", a, b),
        MI::Cbi(a, b) => format!("cbi 0x{:02x}, {}", a, b),
        MI::Bst(r, b) => format!("bst {}, {}", fmt_b(*r), b),
        MI::Bld(r, b) => format!("bld {}, {}", fmt_b(*r), b),
        MI::Guard(s, inner) => format!("{}\n\t{}", fmt_skip(s), fmt_inst(inner, fname)),
        MI::LabelAddr { d, sym, byte } => {
            let f = if *byte { "" } else { "pm_" };
            format!(
                "ldi {}, {}lo8({})\n\tldi {}, {}hi8({})",
                fmt_b(lo(*d)), f, sym, fmt_b(hi(*d)), f, sym
            )
        }
        MI::LocalAddr { d, l } => format!(
            "ldi {}, pm_lo8({})\n\tldi {}, pm_hi8({})",
            fmt_b(lo(*d)), ll(l), fmt_b(hi(*d)), ll(l)
        ),
        MI::SpAddr { d } => format!("spaddr {}", fmt_w(*d)),
        MI::Call { target, .. } => match target {
            Target::Sym(s) => format!("rcall {}", s),
            Target::Indirect => "icall".to_string(),
        },
        MI::Raw { words, .. } => {
            let mut s = String::new();
            for (k, w) in words.iter().enumerate() {
                if k > 0 {
                    s.push_str("\n\t");
                }
                let _ = write!(s, ".word 0x{:04x}", w);
            }
            s
        }
        MI::ParCopy(m) => {
            let mut s = String::from("parcopy");
            for (d, r) in m {
                let _ = write!(s, " {}<-{}", fmt_w(*d), fmt_w(*r));
            }
            s
        }
        MI::Keep(_) => "; keep".to_string(),
        MI::Label(l) => format!("{}:", ll(l)),
        MI::Jmp(l) => format!("rjmp {}", ll(l)),
        MI::Br { cc, t, f } => format!("{} {} ; else {}", cc_name(*cc), ll(t), ll(f)),
        MI::BrSkip { skip, t, f } => format!("{} ? {} : {}", fmt_skip(skip), ll(t), ll(f)),
        MI::TailJmp { target, .. } => match target {
            Target::Sym(s) => format!("rjmp {}", s),
            Target::Indirect => "ijmp".to_string(),
        },
        MI::Ret { .. } => "ret".to_string(),
        MI::Reti => "reti".to_string(),
        MI::Halt => "rjmp .-2".to_string(),
        MI::BrIf(cc, l) => format!("{} {}", cc_name(*cc), ll(l)),
        MI::SkipIf(s) => fmt_skip(s),
    }
}

fn fmt_ptr(p: Unit, m: PMode) -> String {
    match m {
        PMode::Plain => fmt_w(p),
        PMode::PostInc => format!("{}+", fmt_w(p)),
        PMode::PreDec => format!("-{}", fmt_w(p)),
    }
}

pub fn print_mfunc(f: &MFunc) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "{}:", f.name);
    for i in &f.insts {
        match i {
            MI::Label(_) => {
                let _ = writeln!(s, "{}", fmt_inst(i, &f.name));
            }
            MI::Keep(_) => {}
            _ => {
                let _ = writeln!(s, "\t{}", fmt_inst(i, &f.name));
            }
        }
    }
    s
}

// -------------------------------------------------------------------------------------------------
// Encoding
// -------------------------------------------------------------------------------------------------

fn p(b: B) -> u16 {
    b.phys().expect("unallocated register reached the encoder") as u16
}

fn pwlo(u: Unit) -> u16 {
    assert!(is_phys_word(u), "unallocated pair reached the encoder");
    ((u - 32) * 2) as u16
}

fn rd_rr(op: u16, d: B, r: B) -> u16 {
    let (d, r) = (p(d), p(r));
    op | (d << 4) | ((r & 0x10) << 5) | (r & 0x0F)
}

fn rd_k(op: u16, d: B, k: u8) -> u16 {
    let d = p(d);
    assert!(d >= 16, "immediate op on a low register");
    op | (((k as u16) & 0xF0) << 4) | ((d - 16) << 4) | ((k as u16) & 0x0F)
}

fn skip_word(s: &Skip) -> u16 {
    match s {
        Skip::RegBit { r, bit, set } => {
            (if *set { 0xFE00 } else { 0xFC00 }) | (p(*r) << 4) | (*bit as u16)
        }
        Skip::IoBit { io, bit, set } => {
            (if *set { 0x9B00 } else { 0x9900 }) | ((*io as u16) << 3) | (*bit as u16)
        }
        Skip::Eq { a, b } => rd_rr(0x1000, *a, *b),
    }
}

fn ptr_bits(pu: Unit, m: PMode) -> u16 {
    match (pu, m) {
        (X, PMode::Plain) => 0x100C,
        (X, PMode::PostInc) => 0x100D,
        (X, PMode::PreDec) => 0x100E,
        (Y, PMode::Plain) => 0x0008,
        (Y, PMode::PostInc) => 0x1009,
        (Y, PMode::PreDec) => 0x100A,
        (Z, PMode::Plain) => 0x0000,
        (Z, PMode::PostInc) => 0x1001,
        (Z, PMode::PreDec) => 0x1002,
        _ => panic!("pointer operand is not X/Y/Z: {}", fmt_w(pu)),
    }
}

fn disp_bits(pu: Unit, q: u8) -> u16 {
    assert!(q < 64);
    let q = q as u16;
    let base = match pu {
        Y => 0x0008,
        Z => 0x0000,
        _ => panic!("displacement pointer is not Y/Z"),
    };
    base | ((q & 0x20) << 8) | ((q & 0x18) << 7) | (q & 0x07)
}

use super::model::Pass1Inst;

/// Encodes a fully allocated, laid-out function into the assembler's symbolic
/// stream. `label` maps a local label to its globally unique name.
pub fn encode(f: &MFunc, label: &dyn Fn(L) -> String, out: &mut Vec<Pass1Inst>) {
    for i in &f.insts {
        encode_inst(i, label, out);
    }
}

fn encode_inst(i: &MI, label: &dyn Fn(L) -> String, out: &mut Vec<Pass1Inst>) {
    let mut w = |x: u16| out.push(Pass1Inst::Op(x));
    match i {
        MI::RR(op, d, r) => {
            let base = match op {
                Op2::Add => 0x0C00,
                Op2::Adc => 0x1C00,
                Op2::Sub => 0x1800,
                Op2::Sbc => 0x0800,
                Op2::And => 0x2000,
                Op2::Or => 0x2800,
                Op2::Eor => 0x2400,
                Op2::Cp => 0x1400,
                Op2::Cpc => 0x0400,
                Op2::Mov => 0x2C00,
            };
            w(rd_rr(base, *d, *r));
        }
        MI::RI(op, d, k) => {
            let base = match op {
                OpI::Ldi => 0xE000,
                OpI::Subi => 0x5000,
                OpI::Sbci => 0x4000,
                OpI::Andi => 0x7000,
                OpI::Ori => 0x6000,
                OpI::Cpi => 0x3000,
            };
            w(rd_k(base, *d, *k));
        }
        MI::R1(op, d) => {
            let base = match op {
                Op1::Com => 0x9400,
                Op1::Neg => 0x9401,
                Op1::Swap => 0x9402,
                Op1::Inc => 0x9403,
                Op1::Asr => 0x9405,
                Op1::Lsr => 0x9406,
                Op1::Ror => 0x9407,
                Op1::Dec => 0x940A,
                Op1::Push => 0x920F,
                Op1::Pop => 0x900F,
            };
            w(base | (p(*d) << 4));
        }
        MI::Mul(d, r) => w(rd_rr(0x9C00, *d, *r)),
        MI::Movw(d, s) => w(0x0100 | ((pwlo(*d) / 2) << 4) | (pwlo(*s) / 2)),
        MI::Adiw(d, k) | MI::Sbiw(d, k) => {
            let dl = pwlo(*d);
            assert!(dl >= 24 && *k < 64);
            let base = if matches!(i, MI::Adiw(..)) { 0x9600 } else { 0x9700 };
            let k = *k as u16;
            w(base | ((k & 0x30) << 2) | (((dl - 24) / 2) << 4) | (k & 0x0F));
        }
        MI::Ld(d, pu, m) => w(0x8000 | ptr_bits(*pu, *m) | (p(*d) << 4)),
        MI::St(pu, m, s) => w(0x8200 | ptr_bits(*pu, *m) | (p(*s) << 4)),
        MI::Ldd(d, pu, q) => w(0x8000 | disp_bits(*pu, *q) | (p(*d) << 4)),
        MI::Std(pu, q, s) => w(0x8200 | disp_bits(*pu, *q) | (p(*s) << 4)),
        MI::Lds(d, a) => {
            w(0x9000 | (p(*d) << 4));
            w(*a);
        }
        MI::Sts(a, s) => {
            w(0x9200 | (p(*s) << 4));
            w(*a);
        }
        MI::Lpm(d, inc) => w((if *inc { 0x9005 } else { 0x9004 }) | (p(*d) << 4)),
        MI::In(d, a) => {
            let a = *a as u16;
            w(0xB000 | ((a & 0x30) << 5) | (p(*d) << 4) | (a & 0x0F));
        }
        MI::Out(a, s) => {
            let a = *a as u16;
            w(0xB800 | ((a & 0x30) << 5) | (p(*s) << 4) | (a & 0x0F));
        }
        MI::Sbi(a, b) => w(0x9A00 | ((*a as u16) << 3) | (*b as u16)),
        MI::Cbi(a, b) => w(0x9800 | ((*a as u16) << 3) | (*b as u16)),
        MI::Bst(r, b) => w(0xFA00 | (p(*r) << 4) | (*b as u16)),
        MI::Bld(r, b) => w(0xF800 | (p(*r) << 4) | (*b as u16)),
        MI::Guard(s, inner) => {
            w(skip_word(s));
            encode_inst(inner, label, out);
        }
        MI::SkipIf(s) => w(skip_word(s)),
        MI::LabelAddr { d, sym, byte } => {
            let r = pwlo(*d) as u8;
            out.push(if *byte {
                Pass1Inst::FlashAddr16(r, sym.clone())
            } else {
                Pass1Inst::FnAddr16(r, sym.clone())
            });
        }
        MI::LocalAddr { d, l } => out.push(Pass1Inst::FnAddr16(pwlo(*d) as u8, label(*l))),
        MI::SpAddr { .. } => panic!("SpAddr reached the encoder"),
        MI::Call { target, .. } => match target {
            Target::Sym(s) => out.push(Pass1Inst::RCallL(s.clone())),
            Target::Indirect => w(0x9509),
        },
        MI::Raw { words, .. } => {
            for x in words {
                w(*x);
            }
        }
        MI::ParCopy(m) => assert!(m.is_empty(), "parallel copy reached the encoder"),
        MI::Keep(_) => {}
        MI::Label(l) => out.push(Pass1Inst::Label(label(*l))),
        MI::Jmp(l) => out.push(Pass1Inst::RJumpL(label(*l))),
        MI::BrIf(cc, l) => out.push(if cc.set {
            Pass1Inst::BrbsL(cc.bit, label(*l))
        } else {
            Pass1Inst::BrbcL(cc.bit, label(*l))
        }),
        MI::Br { .. } | MI::BrSkip { .. } => panic!("two-way branch reached the encoder"),
        MI::TailJmp { target, .. } => match target {
            Target::Sym(s) => out.push(Pass1Inst::RJumpL(s.clone())),
            Target::Indirect => w(0x9409),
        },
        MI::Ret { .. } => w(0x9508),
        MI::Reti => w(0x9518),
        MI::Halt => w(0xCFFF),
    }
}
