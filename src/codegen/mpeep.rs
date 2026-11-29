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

//! Machine-level peephole optimizer, run on allocated code.
//!
//! All rewrites are justified by exact register and flag liveness computed on
//! the machine IR, never by pattern adjacency alone.

use super::isel::Features;
use super::mir::*;
use super::mra;

/// How the flags produced at position `i` are consumed before being
/// overwritten: `None` if a consumer needs more than Z/N, otherwise the set
/// of (branch) consumers is limited to conditions on Z or N.
fn flags_only_zn(insts: &[MI], i: usize) -> bool {
    for inst in &insts[i + 1..] {
        match inst {
            MI::Label(_) => return true,
            MI::Br { cc, .. } | MI::BrIf(cc, _) => {
                if cc.bit != 1 && cc.bit != 2 {
                    return false;
                }
                // A two-way branch ends the block; a one-way branch falls through
                // with the flags still set, so keep scanning.
                if matches!(inst, MI::Br { .. }) {
                    return true;
                }
            }
            _ => {
                if inst.reads_flags() {
                    return false;
                }
                if inst.kills_flags() {
                    return true;
                }
                if inst.is_terminator() {
                    return true;
                }
            }
        }
    }
    true
}

/// Like `flags_only_zn` but only Z may be consumed.
fn flags_only_z(insts: &[MI], i: usize) -> bool {
    for inst in &insts[i + 1..] {
        match inst {
            MI::Label(_) => return true,
            MI::Br { cc, .. } | MI::BrIf(cc, _) => {
                if cc.bit != 1 {
                    return false;
                }
                if matches!(inst, MI::Br { .. }) {
                    return true;
                }
            }
            _ => {
                if inst.reads_flags() {
                    return false;
                }
                if inst.kills_flags() || inst.is_terminator() {
                    return true;
                }
            }
        }
    }
    true
}

fn defs_reg(inst: &MI, r: u8) -> bool {
    let mut found = false;
    inst.operands(&mut |o| match o {
        Opnd::Byte(b, Role::Def | Role::UseDef, _) if b.phys() == Some(r) => found = true,
        Opnd::Word(u, Role::Def | Role::UseDef, _) => {
            if u >= 32 && u < FIRST_VREG {
                let base = ((u - 32) * 2) as u8;
                if r == base || r == base + 1 {
                    found = true;
                }
            } else if u < 32 && u as u8 == r {
                found = true;
            }
        }
        _ => {}
    });
    found
}

/// Does the instruction leave Z (and N) describing the final value of byte
/// register `r`?
fn sets_zn_for(inst: &MI, r: u8) -> bool {
    match inst {
        MI::RR(op, d, _) => {
            d.phys() == Some(r)
                && matches!(op, Op2::Add | Op2::Adc | Op2::Sub | Op2::And | Op2::Or | Op2::Eor)
        }
        MI::RI(op, d, _) => d.phys() == Some(r) && matches!(op, OpI::Subi | OpI::Andi | OpI::Ori),
        MI::R1(op, d) => {
            d.phys() == Some(r)
                && matches!(op, Op1::Com | Op1::Neg | Op1::Inc | Op1::Dec | Op1::Lsr | Op1::Asr | Op1::Ror)
        }
        _ => false,
    }
}

/// Does the instruction pair ending at `insts[i]` leave Z describing the
/// 16-bit value in `rl:rh`?
fn sets_z16_for(insts: &[MI], i: usize, rl: u8, rh: u8) -> bool {
    match &insts[i] {
        MI::Adiw(d, _) | MI::Sbiw(d, _) => *d == pw(rl) && rh == rl + 1,
        MI::RR(Op2::Sbc, d, _) | MI::RI(OpI::Sbci, d, _) if d.phys() == Some(rh) => {
            // Z of SBC/SBCI chains with the previous Z, which must describe the low byte.
            i > 0
                && match &insts[i - 1] {
                    MI::RR(Op2::Sub, d2, _) | MI::RI(OpI::Subi, d2, _) => d2.phys() == Some(rl),
                    _ => false,
                }
        }
        _ => false,
    }
}

fn is_zero_reg(b: B, feat: &Features) -> bool {
    feat.zero().is_some() && b.phys() == Some(1)
}

/// Removes compares against zero whose flags are already available.
fn compare_elim(mf: &mut MFunc, feat: &Features) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i < mf.insts.len() {
        // 8-bit: cp r, zero / cpi r, 0
        let r8 = match &mf.insts[i] {
            MI::RR(Op2::Cp, a, z) if is_zero_reg(*z, feat) => a.phys(),
            MI::RI(OpI::Cpi, a, 0) => a.phys(),
            MI::RR(Op2::And, a, b) if a == b => a.phys(),
            _ => None,
        };
        if let Some(r) = r8 {
            // 16-bit form: cp rl, zero ; cpc rh, zero
            let is16 = matches!(
                (&mf.insts[i], mf.insts.get(i + 1)),
                (MI::RR(Op2::Cp, _, _), Some(MI::RR(Op2::Cpc, _, z))) if is_zero_reg(*z, feat)
            );
            if is16 {
                let rh = match &mf.insts[i + 1] {
                    MI::RR(Op2::Cpc, a, _) => a.phys().unwrap(),
                    _ => unreachable!(),
                };
                if flags_only_z(&mf.insts, i + 1) {
                    // Walk back over flag-neutral instructions that leave both bytes alone.
                    let mut k = i;
                    let mut ok = false;
                    while k > 0 {
                        k -= 1;
                        let p = &mf.insts[k];
                        if matches!(p, MI::Label(_)) {
                            break;
                        }
                        if sets_z16_for(&mf.insts, k, r, rh) {
                            ok = true;
                            break;
                        }
                        if p.writes_flags() || defs_reg(p, r) || defs_reg(p, rh) || p.is_terminator() {
                            break;
                        }
                    }
                    if ok {
                        mf.insts.drain(i..i + 2);
                        changed = true;
                        continue;
                    }
                }
            } else if flags_only_zn(&mf.insts, i) {
                let mut k = i;
                let mut ok = false;
                while k > 0 {
                    k -= 1;
                    let p = &mf.insts[k];
                    if matches!(p, MI::Label(_)) {
                        break;
                    }
                    if sets_zn_for(p, r) {
                        ok = true;
                        break;
                    }
                    if p.writes_flags() || defs_reg(p, r) || p.is_terminator() {
                        break;
                    }
                }
                if ok {
                    mf.insts.remove(i);
                    changed = true;
                    continue;
                }
            }
        }
        i += 1;
    }
    changed
}

/// `subi rl,K ; sbci rh,K` on an ADIW-capable pair becomes ADIW/SBIW, and
/// `cp rl,zero ; cpc rh,zero` becomes `sbiw rl,0`.
fn word_immediates(mf: &mut MFunc, feat: &Features) -> bool {
    if !feat.adiw {
        return false;
    }
    let mut changed = false;
    let mut i = 0;
    while i + 1 < mf.insts.len() {
        if let (MI::RI(OpI::Subi, l, kl), MI::RI(OpI::Sbci, h, kh)) = (&mf.insts[i], &mf.insts[i + 1]) {
            if let (Some(rl), Some(rh)) = (l.phys(), h.phys()) {
                if rl >= 24 && rl % 2 == 0 && rh == rl + 1 {
                    let k = (*kl as u16) | ((*kh as u16) << 8);
                    if (1..=63).contains(&k) {
                        // Subtraction: flags are identical.
                        mf.insts[i] = MI::Sbiw(pw(rl), k as u8);
                        mf.insts.remove(i + 1);
                        changed = true;
                        continue;
                    }
                    let nk = k.wrapping_neg();
                    if (1..=63).contains(&nk) && flags_only_zn(&mf.insts, i + 1) {
                        mf.insts[i] = MI::Adiw(pw(rl), nk as u8);
                        mf.insts.remove(i + 1);
                        changed = true;
                        continue;
                    }
                }
            }
        }
        if let (MI::RR(Op2::Cp, l, z1), MI::RR(Op2::Cpc, h, z2)) = (&mf.insts[i], &mf.insts[i + 1]) {
            if is_zero_reg(*z1, feat) && is_zero_reg(*z2, feat) {
                if let (Some(rl), Some(rh)) = (l.phys(), h.phys()) {
                    if rl >= 24 && rl % 2 == 0 && rh == rl + 1 {
                        mf.insts[i] = MI::Sbiw(pw(rl), 0);
                        mf.insts.remove(i + 1);
                        changed = true;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    changed
}

fn flags_dead_after(insts: &[MI], i: usize) -> bool {
    // Z/N/V/S may be redefined (dec, inc, logic ops) while C survives.
    let mut znvs_redefined = false;
    for inst in &insts[i + 1..] {
        match inst {
            MI::Br { cc, .. } | MI::BrIf(cc, _) => {
                if !(znvs_redefined && (1..=4).contains(&cc.bit)) {
                    return false;
                }
                if matches!(inst, MI::Br { .. }) {
                    return true;
                }
                continue;
            }
            MI::R1(Op1::Inc | Op1::Dec, _) | MI::RR(Op2::And | Op2::Or | Op2::Eor, ..) | MI::RI(OpI::Andi | OpI::Ori, ..) => {
                znvs_redefined = true;
                continue;
            }
            _ => {}
        }
        if inst.reads_flags() {
            return false;
        }
        if matches!(inst, MI::BrSkip { .. } | MI::Label(_)) || inst.kills_flags() || inst.is_terminator() {
            return true;
        }
    }
    true
}

fn mentions_word(inst: &MI, p: Unit) -> bool {
    let (l, h) = (lo(p), hi(p));
    let mut hit = false;
    inst.operands(&mut |o| match o {
        Opnd::Byte(b, _, _) => hit |= b.norm() == l || b.norm() == h,
        Opnd::Word(u, _, _) => hit |= lo(u) == l || hi(u) == l,
    });
    if let MI::Call { uses, clobbers, .. } = inst {
        for r in [l, h] {
            if let Some(n) = r.phys() {
                hit |= uses.contains(&n) || (clobbers >> n) & 1 == 1;
            }
        }
    }
    hit || matches!(inst, MI::Raw { .. } | MI::ParCopy(_) | MI::TailJmp { .. } | MI::Lpm(..))
}

/// `ld r, P ; ... ; adiw P, 1`  ->  `ld r, P+`   (likewise for stores), and
/// `sbiw P, 1 ; ld r, P`        ->  `ld r, -P`.
fn auto_increment(mf: &mut MFunc) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i < mf.insts.len() {
        let (p, other) = match &mf.insts[i] {
            MI::Ld(d, p, PMode::Plain) => (*p, *d),
            MI::St(p, PMode::Plain, s) => (*p, *s),
            MI::Ldd(d, p, 0) => (*p, *d),
            MI::Std(p, 0, s) => (*p, *s),
            _ => {
                i += 1;
                continue;
            }
        };
        if !is_phys_word(p) || other.norm() == lo(p) || other.norm() == hi(p) {
            i += 1;
            continue;
        }
        let set_mode = |inst: &mut MI, m: PMode| {
            *inst = match inst.clone() {
                MI::Ld(d, p, _) | MI::Ldd(d, p, 0) => MI::Ld(d, p, m),
                MI::St(p, _, s) | MI::Std(p, 0, s) => MI::St(p, m, s),
                x => x,
            }
        };
        // post-increment
        let mut j = i + 1;
        let mut fused = false;
        while j < mf.insts.len() {
            let inst = &mf.insts[j];
            if matches!(inst, MI::Adiw(q, 1) if *q == p) {
                if flags_dead_after(&mf.insts, j) {
                    mf.insts.remove(j);
                    set_mode(&mut mf.insts[i], PMode::PostInc);
                    fused = true;
                }
                break;
            }
            if matches!(inst, MI::Label(_) | MI::Keep(_)) || inst.is_terminator() || mentions_word(inst, p) {
                break;
            }
            j += 1;
        }
        // pre-decrement
        if !fused && i > 0 {
            if matches!(&mf.insts[i - 1], MI::Sbiw(q, 1) if *q == p) && flags_dead_after(&mf.insts, i - 1) {
                set_mode(&mut mf.insts[i], PMode::PreDec);
                mf.insts.remove(i - 1);
                changed = true;
                continue;
            }
        }
        changed |= fused;
        i += 1;
    }
    changed
}

/// Peephole driver. `two_way` is true once blocks are laid out but branches
/// are still in two-way form.
pub fn run(mf: &mut MFunc, feat: &Features, _two_way: bool) {
    for _ in 0..8 {
        let mut changed = mra::dce(mf);
        changed |= compare_elim(mf, feat);
        changed |= word_immediates(mf, feat);
        if feat.adiw {
            changed |= auto_increment(mf);
        }
        if !changed {
            break;
        }
    }
}

fn single_instruction(i: &MI) -> bool {
    match i {
        MI::RR(..) | MI::RI(..) | MI::R1(..) | MI::Mul(..) | MI::Movw(..) | MI::Adiw(..) | MI::Sbiw(..)
        | MI::Ld(..) | MI::St(..) | MI::Ldd(..) | MI::Std(..) | MI::Lds(..) | MI::Sts(..) | MI::Lpm(..)
        | MI::In(..) | MI::Out(..) | MI::Sbi(..) | MI::Cbi(..) | MI::Bst(..) | MI::Bld(..) => true,
        MI::Raw { words, .. } => words.len() == 1,
        _ => false,
    }
}

/// Final cleanups on one-way-branch form.
pub fn late(mf: &mut MFunc, _feat: &Features) {
    // skip ; rjmp L ; X ; L:   ->   !skip ; X ; L:
    let mut i = 0;
    while i + 3 < mf.insts.len() {
        if let (MI::SkipIf(s), MI::Jmp(l), x, MI::Label(l2)) =
            (&mf.insts[i], &mf.insts[i + 1], &mf.insts[i + 2], &mf.insts[i + 3])
        {
            if l == l2 && single_instruction(x) {
                if let Some(inv) = s.inv() {
                    mf.insts[i] = MI::SkipIf(inv);
                    mf.insts.remove(i + 1);
                    continue;
                }
            }
        }
        i += 1;
    }
    // Labels nobody references are dropped so later passes see straight lines.
    let mut used: std::collections::HashSet<L> = std::collections::HashSet::new();
    for inst in &mf.insts {
        match inst {
            MI::Jmp(l) | MI::BrIf(_, l) | MI::LocalAddr { l, .. } => {
                used.insert(*l);
            }
            MI::Br { t, f, .. } | MI::BrSkip { t, f, .. } => {
                used.insert(*t);
                used.insert(*f);
            }
            _ => {}
        }
    }
    let mut first = true;
    mf.insts.retain(|inst| match inst {
        MI::Label(l) => {
            let keep = first || used.contains(l);
            first = false;
            keep
        }
        _ => true,
    });
}
