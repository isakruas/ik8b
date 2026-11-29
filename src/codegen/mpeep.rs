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

// ------------------------------------------------------ spill-slot forwarding

/// Where an allocator slot byte lives.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SlotKey {
    Static(u16),
    Frame(u8),
}

fn slot_key(mf: &MFunc, inst: &MI) -> Option<(SlotKey, B, bool)> {
    let (lo_s, hi_s) = mf.spill_static;
    let (lo_f, hi_f) = mf.spill_frame;
    let in_s = |a: u16| a >= lo_s && a < hi_s;
    let in_f = |o: u8| (o as u16) >= lo_f && (o as u16) < hi_f;
    match *inst {
        MI::Lds(d, a) if in_s(a) => Some((SlotKey::Static(a), d, true)),
        MI::Sts(a, r) if in_s(a) => Some((SlotKey::Static(a), r, false)),
        MI::Ldd(d, p, o) if p == Y && in_f(o) => Some((SlotKey::Frame(o), d, true)),
        MI::Std(p, o, r) if p == Y && in_f(o) => Some((SlotKey::Frame(o), r, false)),
        _ => None,
    }
}

/// Store-to-load forwarding and dead-store elimination on the register
/// allocator's own slots (spill and split slots, which nothing else addresses).
///
/// Within a block, a reload of a slot byte whose value is still in a register
/// (because it was just stored from it or loaded into it) becomes a `mov`, or
/// disappears when it targets that same register. Stores to slots that are
/// never read afterwards anywhere in the function are deleted.
fn forward_spill_slots(mf: &mut MFunc) -> bool {
    if mf.spill_static.0 == mf.spill_static.1 && mf.spill_frame.0 == mf.spill_frame.1 {
        return false;
    }
    let mut changed = false;
    let mut avail: Vec<(SlotKey, B)> = Vec::new();
    let mut i = 0;
    while i < mf.insts.len() {
        let inst = mf.insts[i].clone();
        if matches!(inst, MI::Label(_) | MI::Call { .. } | MI::Raw { .. } | MI::ParCopy(_)) || inst.is_terminator() {
            avail.clear();
            i += 1;
            continue;
        }
        if let Some((k, r, load)) = slot_key(mf, &inst) {
            let r = r.norm();
            if load {
                if let Some(&(_, src)) = avail.iter().find(|x| x.0 == k) {
                    changed = true;
                    if src == r {
                        mf.insts.remove(i);
                        continue;
                    }
                    mf.insts[i] = MI::mov(r, src);
                }
                avail.retain(|x| x.1 != r);
                avail.push((k, r));
            } else {
                avail.retain(|x| x.0 != k);
                avail.push((k, r));
            }
            i += 1;
            continue;
        }
        // Anything that writes a register invalidates what it held.
        let mut defs: Vec<B> = Vec::new();
        inst.operands(&mut |o| match o {
            Opnd::Byte(b, Role::Def | Role::UseDef, _) => defs.push(b.norm()),
            Opnd::Word(u, Role::Def | Role::UseDef, _) => {
                defs.push(lo(u));
                defs.push(hi(u));
            }
            _ => {}
        });
        if matches!(inst, MI::Mul(..)) {
            defs.push(B::r(0));
            defs.push(B::r(1));
        }
        avail.retain(|x| !defs.contains(&x.1));
        i += 1;
    }
    // Dead stores: slot bytes that are never loaded.
    let loaded: std::collections::HashSet<SlotKey> = mf.insts.iter().filter_map(|x| slot_key(mf, x)).filter(|x| x.2).map(|x| x.0).collect();
    let before = mf.insts.len();
    let keep: Vec<bool> = mf.insts.iter().map(|x| !matches!(slot_key(mf, x), Some((k, _, false)) if !loaded.contains(&k))).collect();
    let mut it = keep.iter();
    mf.insts.retain(|_| *it.next().unwrap());
    changed | (mf.insts.len() != before)
}

// ------------------------------------------------- loop pointer rebasing

/// Rebases a pointer that walks a loop so the loop's own accesses advance it.
///
/// A rotated pointer loop typically reads `P+0 .. P+n` and ends with `adiw P, k`
/// in its latch. Turning the first access of the header into a post-increment
/// (`ld r, P+`) moves the pointer forward early; every later access of the
/// iteration is re-encoded relative to the new position (`ldd r, P+(d-1)`, or
/// `ld r, -P` / `st -P, r` for what was at offset 0), so the latch increment
/// shrinks by one and usually disappears:
///
/// ```text
///   loop: ld r22, Z        ldd r23, Z+1   cp  brcc skip
///         st Z, r23        std Z+1, r22
///   skip: adiw Z, 1        dec r25        brne loop
/// becomes
///   loop: ld r22, Z+       ld r23, Z      cp  brcc skip
///         st -Z, r23       std Z+1, r22   adiw Z, 1
///   skip: dec r25          brne loop
/// ```
///
/// The pass tracks, for every point of the loop, how far the pointer register is
/// ahead of its value at the top of the iteration (`delta`): 0 in the header
/// before the anchor access, 1 on entry to every other block of the loop. A block
/// that leaves with a different delta (because it used a pre-decrement) gets a
/// fix-up `adiw`/`sbiw` after its last access. The rewrite is kept only when it
/// deletes the latch increment and every fix-up sits on a conditional path, so it
/// is never slower; it requires that the pointer is only touched by plain or
/// displacement accesses and the one increment, that the loop is only left after
/// the increment, and that the flags the moved increments write are dead.
fn rebase_loop_pointers(mf: &mut MFunc) -> bool {
    let cfg = mra::build_cfg(mf);
    let n = cfg.blocks.len();
    if n == 0 {
        return false;
    }
    // Back edges by DFS from the entry block.
    let mut state = vec![0u8; n];
    let mut back: Vec<(usize, usize)> = Vec::new();
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    state[0] = 1;
    while let Some(&mut (b, ref mut i)) = stack.last_mut() {
        if *i < cfg.succs[b].len() {
            let s = cfg.succs[b][*i];
            *i += 1;
            if state[s] == 0 {
                state[s] = 1;
                stack.push((s, 0));
            } else if state[s] == 1 {
                back.push((b, s));
            }
        } else {
            state[b] = 2;
            stack.pop();
        }
    }
    for &(latch, header) in &back {
        if back.iter().filter(|e| e.1 == header).count() != 1 {
            continue;
        }
        let mut body = vec![false; n];
        body[header] = true;
        let mut work = vec![latch];
        while let Some(x) = work.pop() {
            if !body[x] {
                body[x] = true;
                work.extend(cfg.preds[x].iter().copied());
            }
        }
        for p in [Z, Y, X] {
            if let Some(edits) = plan_rebase(mf, &cfg, header, &body, p) {
                apply_edits(mf, edits);
                return true;
            }
        }
    }
    false
}

enum Edit {
    Replace(MI),
    Delete,
    InsertAfter(MI),
}

fn apply_edits(mf: &mut MFunc, mut edits: Vec<(usize, Edit)>) {
    // Highest index first; at one index the insertion goes in before the replacement.
    edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| matches!(b.1, Edit::InsertAfter(_)).cmp(&matches!(a.1, Edit::InsertAfter(_)))));
    for (i, e) in edits {
        match e {
            Edit::InsertAfter(m) => mf.insts.insert(i + 1, m),
            Edit::Replace(m) => mf.insts[i] = m,
            Edit::Delete => {
                mf.insts.remove(i);
            }
        }
    }
}

/// An access through `p`: its offset from `p` and a constructor for a new encoding.
fn ptr_access(inst: &MI, p: Unit) -> Option<(i32, B, bool)> {
    match *inst {
        MI::Ld(d, q, PMode::Plain) if q == p => Some((0, d, true)),
        MI::Ldd(d, q, o) if q == p => Some((o as i32, d, true)),
        MI::St(q, PMode::Plain, s) if q == p => Some((0, s, false)),
        MI::Std(q, o, s) if q == p => Some((o as i32, s, false)),
        _ => None,
    }
}

fn encode_access(p: Unit, data: B, load: bool, rel: i32, mode: Option<PMode>) -> Option<MI> {
    Some(match (mode, load) {
        (Some(m), true) => MI::Ld(data, p, m),
        (Some(m), false) => MI::St(p, m, data),
        (None, _) if rel == 0 => {
            if load {
                MI::Ld(data, p, PMode::Plain)
            } else {
                MI::St(p, PMode::Plain, data)
            }
        }
        (None, _) if (1..=63).contains(&rel) && p != X => {
            if load {
                MI::Ldd(data, p, rel as u8)
            } else {
                MI::Std(p, rel as u8, data)
            }
        }
        _ => return None,
    })
}

fn step_ptr(p: Unit, by: i32) -> MI {
    if by > 0 {
        MI::Adiw(p, by as u8)
    } else {
        MI::Sbiw(p, (-by) as u8)
    }
}

fn plan_rebase(mf: &MFunc, cfg: &mra::Cfg, header: usize, body: &[bool], p: Unit) -> Option<Vec<(usize, Edit)>> {
    let n = cfg.blocks.len();
    // Every mention of `p` in the loop must be an access or the one increment.
    let mut inc: Option<(usize, usize, i32)> = None; // (block, index, amount)
    let mut accesses: Vec<(usize, usize)> = Vec::new(); // (block, index)
    for b in 0..n {
        if !body[b] {
            continue;
        }
        let (s, e) = cfg.blocks[b];
        for i in s..e {
            let inst = &mf.insts[i];
            if !mentions_word(inst, p) {
                continue;
            }
            if let Some((_, data, _)) = ptr_access(inst, p) {
                if data.norm() == lo(p) || data.norm() == hi(p) {
                    return None;
                }
                accesses.push((b, i));
                continue;
            }
            match *inst {
                MI::Adiw(q, k) if q == p && inc.is_none() => inc = Some((b, i, k as i32)),
                _ => return None,
            }
        }
    }
    let (inc_blk, inc_at, k) = inc?;
    // The blocks between the increment and the back edge ("post" region) see the
    // pointer already advanced by `k`: they may leave the loop but not access `p`.
    let mut post = vec![false; n];
    let mut work: Vec<usize> = cfg.succs[inc_blk].iter().copied().filter(|&s| body[s] && s != header).collect();
    while let Some(x) = work.pop() {
        if !post[x] {
            post[x] = true;
            work.extend(cfg.succs[x].iter().copied().filter(|&s| body[s] && s != header));
        }
    }
    if post[inc_blk] {
        return None;
    }
    // The anchor block: the header, or the end of the chain of access-free,
    // single-successor blocks it starts (pre-layout code is full of such jumps).
    let mut chain = vec![header];
    let mut first = header;
    while !accesses.iter().any(|a| a.0 == first) && first != inc_blk {
        let ss: Vec<usize> = cfg.succs[first].iter().copied().filter(|&s| body[s]).collect();
        if ss.len() != 1 || cfg.succs[first].len() != 1 || ss[0] == header || chain.contains(&ss[0]) {
            return None;
        }
        first = ss[0];
        chain.push(first);
    }
    if chain[1..].iter().any(|&c| cfg.preds[c].len() != 1) {
        return None;
    }
    for b in 0..n {
        if !body[b] {
            continue;
        }
        if post[b] {
            if cfg.preds[b].iter().any(|&q| q != inc_blk && !post[q]) {
                return None;
            }
        } else if b != inc_blk && cfg.succs[b].iter().any(|&s| !body[s]) {
            return None; // an early exit would see a different pointer value
        }
    }
    if accesses.iter().any(|&(b, i)| post[b] || (b == inc_blk && i > inc_at)) {
        return None;
    }
    let anchor = accesses.iter().filter(|&&(b, _)| b == first).map(|x| x.1).min()?;
    let (a_off, a_data, a_load) = ptr_access(&mf.insts[anchor], p)?;
    if a_off != 0 || k < 1 || !flags_dead_after(&mf.insts, inc_at) {
        return None;
    }
    // Does block `x` lie on every path from the header to the increment?
    let on_every_path = |x: usize| -> bool {
        if chain.contains(&x) || x == inc_blk {
            return true;
        }
        let mut seen = vec![false; n];
        let mut work = vec![header];
        while let Some(y) = work.pop() {
            if y == x || seen[y] || !body[y] {
                continue;
            }
            if y == inc_blk {
                return false;
            }
            seen[y] = true;
            for &s in &cfg.succs[y] {
                if s != header {
                    work.push(s);
                }
            }
        }
        true
    };
    let mut edits: Vec<(usize, Edit)> = Vec::new();
    for b in 0..n {
        if !body[b] || post[b] {
            continue;
        }
        let (s, e) = cfg.blocks[b];
        let mut delta: i32 = if chain.contains(&b) { 0 } else { 1 };
        let mut last_access: Option<usize> = None;
        for i in s..e {
            if i == inc_at {
                // Only worth it when the increment goes away entirely.
                if k != delta {
                    return None;
                }
                edits.push((i, Edit::Delete));
                delta = k;
                continue;
            }
            let Some((off, data, load)) = ptr_access(&mf.insts[i], p) else { continue };
            last_access = Some(i);
            let rel = off - delta;
            let new = if i == anchor {
                delta += 1;
                encode_access(p, a_data, a_load, 0, Some(PMode::PostInc))?
            } else if let Some(m) = encode_access(p, data, load, rel, None) {
                m
            } else if rel == -1 {
                delta -= 1;
                encode_access(p, data, load, 0, Some(PMode::PreDec))?
            } else {
                return None;
            };
            edits.push((i, Edit::Replace(new)));
        }
        let feeds_chain = chain.contains(&b) && b != first;
        if b != inc_blk && !feeds_chain && delta != 1 {
            // A fix-up runs on this path only; it must not run on every iteration.
            let at = last_access?;
            if on_every_path(b) || !flags_dead_after(&mf.insts, at) {
                return None;
            }
            edits.push((at, Edit::InsertAfter(step_ptr(p, 1 - delta))));
        }
    }
    Some(edits)
}

/// Peephole driver. `two_way` is true once blocks are laid out but branches
/// are still in two-way form.
pub fn run(mf: &mut MFunc, feat: &Features, _two_way: bool) {
    for _ in 0..8 {
        let mut changed = mra::dce(mf);
        changed |= compare_elim(mf, feat);
        changed |= word_immediates(mf, feat);
        if !std::env::var("IK8B_SKIP").map(|v| v.split(',').any(|p| p == "spillfwd")).unwrap_or(false) {
            changed |= forward_spill_slots(mf);
        }
        if feat.adiw {
            changed |= auto_increment(mf);
            if !_two_way {
                changed |= rebase_loop_pointers(mf);
            }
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
