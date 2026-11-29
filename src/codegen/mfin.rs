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

//! Post-allocation finishing: applies the coloring, expands pseudo
//! instructions, inserts exactly the saves a function needs (prologue,
//! epilogue, interrupt frames, stack frames), then runs the machine-level
//! peephole optimizer and lays out branches.

use super::isel::{mask, std_clobbers, Features};
use super::mir::*;
use super::mra::Allocation;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conv {
    /// Root (`@main`): never returns, saves nothing.
    Main,
    /// Whole-program convention: saves nothing; callers avoid exactly the
    /// registers it overwrites.
    Precise,
    /// Conventional split for recursive and address-taken functions: r2..r15
    /// and Y are preserved, the rest is call-clobbered.
    Standard,
    /// Interrupt service routine: preserves everything it touches, plus SREG.
    Isr,
}

pub struct FinishEnv<'a> {
    pub feat: &'a Features,
    pub conv: Conv,
    /// Bytes of Y-relative frame to reserve (0 = no frame).
    pub frame_size: u16,
    pub ret_addr_bytes: u8,
    /// A re-entrant caller keeps its frame pointer in Y across calls to this
    /// function, so a `Precise` body that writes r28/r29 saves them.
    pub preserve_y: bool,
}

pub struct Finished {
    /// Registers a call to this function may overwrite.
    pub clobbers: u32,
    /// Distinct registers the function body uses.
    pub regs_used: u32,
}

fn rewrite_colors(mf: &mut MFunc, alloc: &Allocation) {
    let kinds = mf.kinds.clone();
    let mb = |b: B| -> B {
        if b.0 >= FIRST_VREG {
            let base = alloc.color[(b.0 - FIRST_VREG) as usize];
            B::r(base + b.1 as u8)
        } else {
            b.norm()
        }
    };
    let mw = |u: Unit| -> Unit {
        if u >= FIRST_VREG {
            let base = alloc.color[(u - FIRST_VREG) as usize];
            match kinds[(u - FIRST_VREG) as usize] {
                Kind::Word => pw(base),
                Kind::Byte => base as Unit,
            }
        } else {
            u
        }
    };
    for inst in mf.insts.iter_mut() {
        inst.map_regs(&mb, &mw);
    }
    mf.kinds.clear();
}

fn unit_bytes(u: Unit) -> Vec<u8> {
    if u < 32 {
        vec![u as u8]
    } else {
        let b = ((u - 32) * 2) as u8;
        vec![b, b + 1]
    }
}

/// Sequentializes a parallel copy of physical registers.
fn expand_parcopy(moves: &[(Unit, Unit)], feat: &Features, flags_dead: bool, out: &mut Vec<MI>) {
    let mut pend: Vec<(u8, u8)> = Vec::new();
    for &(d, s) in moves {
        let (db, sb) = (unit_bytes(d), unit_bytes(s));
        for (x, y) in db.iter().zip(sb.iter()) {
            if x != y {
                pend.push((*x, *y));
            }
        }
    }
    let scratch = feat.scratch();
    let pair_park = flags_dead && feat.movw && scratch == 0 && feat.zero() == Some(1);
    let mut used_r1 = false;
    let mut seq: Vec<(u8, u8)> = Vec::new();
    while !pend.is_empty() {
        let ready = pend
            .iter()
            .position(|&(d, _)| !pend.iter().any(|&(d2, s2)| s2 == d && d2 != d));
        match ready {
            Some(pos) => {
                let (d, s) = pend.remove(pos);
                seq.push((d, s));
                // Emit the sibling byte of a pair next when possible (forms MOVW).
                if d % 2 == 0 {
                    if let Some(p2) = pend.iter().position(|&(d2, s2)| d2 == d + 1 && s2 == s.wrapping_add(1)) {
                        let free = !pend.iter().any(|&(d3, s3)| s3 == d + 1 && d3 != d + 1);
                        if free {
                            let m = pend.remove(p2);
                            seq.push(m);
                        }
                    }
                }
            }
            None if pair_park && {
                let (d, s) = pend[0];
                d % 2 == 0 && pend.iter().any(|&(d2, s2)| d2 == d + 1 && s2 == s.wrapping_add(1))
            } => {
                // Cycle of register pairs: park a whole pair in r1:r0 with one MOVW
                // (r1 is re-zeroed afterwards).
                let (d, _) = pend[0];
                seq.push((0, d));
                seq.push((1, d + 1));
                for m in pend.iter_mut() {
                    if m.1 == d {
                        m.1 = 0;
                    } else if m.1 == d + 1 {
                        m.1 = 1;
                    }
                }
                used_r1 = true;
            }
            None => {
                // Cycle: park one destination's current value in the scratch.
                let (d, _) = pend[0];
                seq.push((scratch, d));
                for m in pend.iter_mut() {
                    if m.1 == d {
                        m.1 = scratch;
                    }
                }
            }
        }
    }
    let mut i = 0;
    while i < seq.len() {
        let (d, s) = seq[i];
        if feat.movw && i + 1 < seq.len() && d % 2 == 0 && s % 2 == 0 && seq[i + 1] == (d + 1, s + 1) {
            out.push(MI::Movw(pw(d), pw(s)));
            i += 2;
        } else {
            out.push(MI::mov(B::r(d), B::r(s)));
            i += 1;
        }
    }
    if used_r1 {
        out.push(MI::RR(Op2::Eor, B::r(1), B::r(1)));
    }
}

/// Whether the status flags are dead right after instruction `i`: along the
/// single straight-line path that follows (through labels and unconditional
/// jumps), some instruction writes them before anything reads them.
fn flags_dead_after(mf: &MFunc, i: usize) -> bool {
    let (mut u, mut d) = (Vec::new(), Vec::new());
    let mut j = i + 1;
    for _ in 0..256 {
        let Some(inst) = mf.insts.get(j) else { return false };
        match inst {
            MI::Label(_) => {
                j += 1;
                continue;
            }
            MI::Jmp(l) => {
                match mf.insts.iter().position(|x| matches!(x, MI::Label(l2) if l2 == l)) {
                    Some(p) => {
                        j = p + 1;
                        continue;
                    }
                    None => return false,
                }
            }
            _ if inst.is_terminator() => return false,
            _ => {}
        }
        super::mra::uses_defs(mf, inst, &mut u, &mut d);
        if u.contains(&super::mra::FLAGS) {
            return false;
        }
        if d.contains(&super::mra::FLAGS) {
            return true;
        }
        j += 1;
    }
    false
}

fn expand_pseudos(mf: &mut MFunc, feat: &Features) {
    let dead: Vec<bool> = (0..mf.insts.len())
        .map(|i| matches!(mf.insts[i], MI::ParCopy(_)) && flags_dead_after(mf, i))
        .collect();
    let old = std::mem::take(&mut mf.insts);
    let mut out = Vec::with_capacity(old.len());
    for (i, inst) in old.into_iter().enumerate() {
        match inst {
            MI::ParCopy(moves) => expand_parcopy(&moves, feat, dead[i], &mut out),
            MI::Movw(d, s) => {
                if d == s {
                    continue;
                }
                if feat.movw {
                    out.push(MI::Movw(d, s));
                } else {
                    let (db, sb) = (unit_bytes(d), unit_bytes(s));
                    out.push(MI::mov(B::r(db[0]), B::r(sb[0])));
                    out.push(MI::mov(B::r(db[1]), B::r(sb[1])));
                }
            }
            MI::RR(Op2::Mov, d, s) if d == s => {}
            other => out.push(other),
        }
    }
    mf.insts = out;
}

/// Physical registers written anywhere in the function.
fn written_regs(mf: &MFunc) -> u32 {
    let mut m = 0u32;
    for inst in &mf.insts {
        inst.operands(&mut |o| match o {
            Opnd::Byte(b, Role::Def | Role::UseDef, _) => {
                if let Some(p) = b.phys() {
                    m |= 1 << p;
                }
            }
            Opnd::Word(u, Role::Def | Role::UseDef, _) => {
                for b in unit_bytes(u) {
                    m |= 1 << b;
                }
            }
            _ => {}
        });
    }
    m
}

fn reads_reg(mf: &MFunc, r: u8) -> bool {
    let mut found = false;
    for inst in &mf.insts {
        inst.operands(&mut |o| match o {
            Opnd::Byte(b, Role::Use | Role::UseDef, _) if b.phys() == Some(r) => found = true,
            Opnd::Word(u, Role::Use | Role::UseDef, _) if unit_bytes(u).contains(&r) => found = true,
            _ => {}
        });
    }
    found
}

fn push(r: u8) -> MI {
    MI::R1(Op1::Push, B::r(r))
}
fn pop(r: u8) -> MI {
    MI::R1(Op1::Pop, B::r(r))
}

const SREG: u8 = 0x3F;
const SPL: u8 = 0x3D;
const SPH: u8 = 0x3E;

/// Applies the allocation and produces final, encodable machine code.
pub fn finish(mf: &mut MFunc, alloc: &Allocation, env: &FinishEnv) -> Finished {
    let feat = env.feat;
    rewrite_colors(mf, alloc);
    expand_pseudos(mf, feat);
    super::mpeep::run(mf, feat, false);

    let written = written_regs(mf);
    let regs_used = written.count_ones();
    let std = std_clobbers(feat);
    let scratch = feat.scratch();

    let mut pre: Vec<MI> = Vec::new();
    let mut post: Vec<MI> = Vec::new(); // executed before ret, in order
    let mut clobbers = written;
    let mut pushes: u16 = 0;

    match env.conv {
        Conv::Main => {}
        Conv::Precise => {
            let saved = if env.preserve_y && env.frame_size == 0 { written & mask(&[28, 29]) } else { 0 };
            for r in 0..32u8 {
                if saved & (1 << r) != 0 {
                    pre.push(push(r));
                    post.insert(0, pop(r));
                    pushes += 1;
                }
            }
            clobbers = written & !saved;
        }
        Conv::Standard => {
            let mut saved = written & !std & !mask(&[0, 1]);
            if env.frame_size > 0 {
                saved &= !mask(&[28, 29]);
            }
            for r in 0..32u8 {
                if saved & (1 << r) != 0 {
                    pre.push(push(r));
                    post.insert(0, pop(r));
                    pushes += 1;
                }
            }
            clobbers = (written & !saved) | std;
        }
        Conv::Isr => {
            let has_call = mf.insts.iter().any(|i| matches!(i, MI::Call { .. }));
            let flags = mf.insts.iter().any(|i| i.writes_flags());
            let need_r1 = feat.zero().is_some() && (has_call || reads_reg(mf, 1) || written & 2 != 0);
            let need_sreg = flags || need_r1;
            let mut regs: Vec<u8> = (0..32u8)
                .filter(|r| written & (1 << r) != 0 && !(feat.zero().is_some() && *r == 1))
                .filter(|r| !(env.frame_size > 0 && (*r == 28 || *r == 29)))
                .collect();
            if need_sreg {
                // SREG travels through the first saved register (or the scratch).
                let t = match regs.first().copied() {
                    Some(t) => {
                        regs.remove(0);
                        t
                    }
                    None => scratch,
                };
                pre.push(push(t));
                pre.push(MI::In(B::r(t), SREG));
                pre.push(push(t));
                post.insert(0, pop(t));
                post.insert(0, MI::Out(SREG, B::r(t)));
                post.insert(0, pop(t));
                pushes += 2;
            }
            if need_r1 {
                pre.push(push(1));
                pre.push(MI::RR(Op2::Eor, B::r(1), B::r(1)));
                post.insert(0, pop(1));
                pushes += 1;
            }
            for r in regs {
                pre.push(push(r));
                post.insert(0, pop(r));
                pushes += 1;
            }
            clobbers = 0;
        }
    }

    if env.frame_size > 0 {
        // Y-relative frame: slots live at Y+1 .. Y+frame_size.
        let n = env.frame_size;
        pre.push(push(28));
        pre.push(push(29));
        pushes += 2;
        pre.push(MI::In(B::r(28), SPL));
        pre.push(MI::In(B::r(29), SPH));
        let sub = |v: &mut Vec<MI>, k: u16, add: bool| {
            if feat.adiw && k <= 63 {
                v.push(if add { MI::Adiw(Y, k as u8) } else { MI::Sbiw(Y, k as u8) });
            } else {
                let kk = if add { k.wrapping_neg() } else { k };
                v.push(MI::RI(OpI::Subi, B::r(28), kk as u8));
                v.push(MI::RI(OpI::Sbci, B::r(29), (kk >> 8) as u8));
            }
        };
        let set_sp = |v: &mut Vec<MI>| {
            // Interrupt-safe SP update (SPH first, with interrupts held off).
            v.push(MI::In(B::r(scratch), SREG));
            v.push(MI::Raw { words: vec![0x94F8], uses: vec![], defs: vec![] }); // cli
            v.push(MI::Out(SPH, B::r(29)));
            v.push(MI::Out(SREG, B::r(scratch)));
            v.push(MI::Out(SPL, B::r(28)));
        };
        sub(&mut pre, n, false);
        set_sp(&mut pre);
        let mut tear: Vec<MI> = Vec::new();
        sub(&mut tear, n, true);
        set_sp(&mut tear);
        tear.push(pop(29));
        tear.push(pop(28));
        // The frame is torn down first, then saved registers are popped.
        let mut p2 = tear;
        p2.extend(post);
        post = p2;
        clobbers &= !mask(&[28, 29]);
        clobbers |= 1 << scratch;
    }

    // Expand stack-argument base addresses now that the push count is known.
    let extra = pushes + env.frame_size + env.ret_addr_bytes as u16 + 1;
    // Size mode: several returns share one copy of the epilogue.
    let n_ret = mf.insts.iter().filter(|i| matches!(i, MI::Ret { .. } | MI::Reti)).count();
    let shared: Option<(L, bool)> = if super::mid::size_mode() && post.len() >= 2 && n_ret >= 2 {
        let reti = mf.insts.iter().any(|i| matches!(i, MI::Reti));
        Some((mf.new_label(), reti))
    } else {
        None
    };
    let mut ret_uses: Vec<u8> = Vec::new();
    let old = std::mem::take(&mut mf.insts);
    let mut out: Vec<MI> = Vec::with_capacity(old.len() + pre.len() + post.len());
    let mut first_label_done = false;
    for inst in old {
        match inst {
            MI::Label(l) if !first_label_done => {
                first_label_done = true;
                out.push(MI::Label(l));
                out.extend(pre.iter().cloned());
            }
            MI::SpAddr { d } => {
                let b = unit_bytes(d);
                out.push(MI::In(B::r(b[0]), SPL));
                out.push(MI::In(B::r(b[1]), SPH));
                if feat.adiw && extra <= 63 {
                    out.push(MI::Adiw(d, extra as u8));
                } else {
                    let k = extra.wrapping_neg();
                    out.push(MI::RI(OpI::Subi, B::r(b[0]), k as u8));
                    out.push(MI::RI(OpI::Sbci, B::r(b[1]), (k >> 8) as u8));
                }
            }
            MI::Ret { uses } if shared.is_some() => {
                for u in uses {
                    if !ret_uses.contains(&u) {
                        ret_uses.push(u);
                    }
                }
                out.push(MI::Jmp(shared.unwrap().0));
            }
            MI::Reti if shared.is_some() => out.push(MI::Jmp(shared.unwrap().0)),
            MI::Ret { uses } => {
                out.extend(post.iter().cloned());
                out.push(MI::Ret { uses });
            }
            MI::Reti => {
                out.extend(post.iter().cloned());
                out.push(MI::Reti);
            }
            other => out.push(other),
        }
    }
    if let Some((l, reti)) = shared {
        out.push(MI::Label(l));
        out.extend(post.iter().cloned());
        out.push(if reti { MI::Reti } else { MI::Ret { uses: ret_uses } });
    }
    mf.insts = out;

    // Tail calls: `rcall f ; ret` with nothing to restore becomes `rjmp f`.
    if post.is_empty() && env.conv != Conv::Isr {
        let mut i = 0;
        while i + 1 < mf.insts.len() {
            if let (MI::Call { target: Target::Sym(s), uses, .. }, MI::Ret { .. }) = (&mf.insts[i], &mf.insts[i + 1]) {
                let t = MI::TailJmp { target: Target::Sym(s.clone()), uses: uses.clone() };
                mf.insts[i] = t;
                mf.insts.remove(i + 1);
            }
            i += 1;
        }
    }

    layout(mf);
    super::mpeep::run(mf, feat, true);
    finalize_branches(mf);
    super::mpeep::late(mf, feat);

    Finished { clobbers, regs_used }
}

// ------------------------------------------------------------------ layout

struct Blk {
    label: L,
    insts: Vec<MI>,
}

fn split_blocks(mf: &mut MFunc) -> Vec<Blk> {
    let mut blocks: Vec<Blk> = Vec::new();
    for inst in std::mem::take(&mut mf.insts) {
        match inst {
            MI::Label(l) => {
                // A block that falls into the next label gets an explicit jump.
                if let Some(prev) = blocks.last_mut() {
                    if !prev.insts.last().map_or(false, |i| i.is_terminator()) {
                        prev.insts.push(MI::Jmp(l));
                    }
                }
                blocks.push(Blk { label: l, insts: Vec::new() });
            }
            other => {
                if blocks.is_empty() {
                    let l = mf.new_label();
                    blocks.push(Blk { label: l, insts: Vec::new() });
                }
                blocks.last_mut().unwrap().insts.push(other);
            }
        }
    }
    blocks
}

fn join_blocks(mf: &mut MFunc, blocks: Vec<Blk>) {
    for b in blocks {
        mf.insts.push(MI::Label(b.label));
        mf.insts.extend(b.insts);
    }
}

fn retarget(inst: &mut MI, map: &HashMap<L, L>) {
    let fix = |l: &mut L| {
        let mut guard = 0;
        while let Some(&n) = map.get(l) {
            if n == *l || guard > 64 {
                break;
            }
            *l = n;
            guard += 1;
        }
    };
    match inst {
        MI::Jmp(l) | MI::BrIf(_, l) => fix(l),
        MI::Br { t, f, .. } | MI::BrSkip { t, f, .. } => {
            fix(t);
            fix(f);
        }
        _ => {}
    }
}

fn real_len(insts: &[MI]) -> usize {
    insts.iter().filter(|i| !matches!(i, MI::Keep(_))).count()
}

/// Block placement and control-flow cleanup on two-way-branch form.
fn layout(mf: &mut MFunc) {
    let mut blocks = split_blocks(mf);
    if blocks.is_empty() {
        return;
    }
    let entry = blocks[0].label;
    for _ in 0..20 {
        let mut changed = false;

        // Thread jumps through empty forwarding blocks.
        let mut fwd: HashMap<L, L> = HashMap::new();
        for b in &blocks {
            if real_len(&b.insts) == 1 {
                if let Some(MI::Jmp(t)) = b.insts.last() {
                    if *t != b.label {
                        fwd.insert(b.label, *t);
                    }
                }
            }
        }
        if !fwd.is_empty() {
            for b in blocks.iter_mut() {
                for i in b.insts.iter_mut() {
                    let before = i.clone();
                    retarget(i, &fwd);
                    if *i != before {
                        changed = true;
                    }
                }
            }
        }
        // Two-way branches whose arms coincide.
        for b in blocks.iter_mut() {
            if let Some(MI::Br { t, f, .. }) | Some(MI::BrSkip { t, f, .. }) = b.insts.last() {
                if t == f {
                    let t = *t;
                    *b.insts.last_mut().unwrap() = MI::Jmp(t);
                    changed = true;
                }
            }
        }

        // Drop unreachable blocks.
        let index: HashMap<L, usize> = blocks.iter().enumerate().map(|(i, b)| (b.label, i)).collect();
        let mut reach = vec![false; blocks.len()];
        let mut work = vec![index[&entry]];
        // Labels whose address is taken stay reachable.
        for b in &blocks {
            for i in &b.insts {
                if let MI::LocalAddr { l, .. } = i {
                    if let Some(&x) = index.get(l) {
                        work.push(x);
                    }
                }
            }
        }
        while let Some(x) = work.pop() {
            if reach[x] {
                continue;
            }
            reach[x] = true;
            if let Some(last) = blocks[x].insts.last() {
                for l in last.successors() {
                    if let Some(&s) = index.get(&l) {
                        work.push(s);
                    }
                }
            }
        }
        if reach.iter().any(|r| !r) {
            let mut k = 0;
            blocks.retain(|_| {
                k += 1;
                reach[k - 1]
            });
            changed = true;
        }

        // Merge a block into its unique predecessor when that predecessor
        // jumps straight to it.
        let mut npred: HashMap<L, u32> = HashMap::new();
        let mut addr_taken: HashSet<L> = HashSet::new();
        for b in &blocks {
            if let Some(last) = b.insts.last() {
                for l in last.successors() {
                    *npred.entry(l).or_insert(0) += 1;
                }
            }
            for i in &b.insts {
                if let MI::LocalAddr { l, .. } = i {
                    addr_taken.insert(*l);
                }
            }
        }
        let mut i = 0;
        while i < blocks.len() {
            let tgt = match blocks[i].insts.last() {
                Some(MI::Jmp(t)) => Some(*t),
                _ => None,
            };
            if let Some(t) = tgt {
                if t != entry && t != blocks[i].label && npred.get(&t) == Some(&1) && !addr_taken.contains(&t) {
                    if let Some(j) = blocks.iter().position(|b| b.label == t) {
                        let moved = blocks.remove(j);
                        let i2 = if j < i { i - 1 } else { i };
                        blocks[i2].insts.pop();
                        blocks[i2].insts.extend(moved.insts);
                        changed = true;
                        i = i2;
                        continue;
                    }
                }
            }
            i += 1;
        }
        if !changed {
            break;
        }
    }

    // Loop rotation by tail duplication: a block ending in `jmp H`, where H is
    // a short test block ending in a two-way branch, gets its own copy of the
    // test — one taken branch per iteration instead of two jumps.
    let index: HashMap<L, usize> = blocks.iter().enumerate().map(|(i, b)| (b.label, i)).collect();
    for i in 0..blocks.len() {
        let Some(MI::Jmp(h)) = blocks[i].insts.last().cloned() else {
            continue;
        };
        let Some(&hi) = index.get(&h) else { continue };
        if hi == i {
            continue;
        }
        let hb = &blocks[hi];
        let is_test = matches!(hb.insts.last(), Some(MI::Br { .. }) | Some(MI::BrSkip { .. }));
        if !is_test || real_len(&hb.insts) > 5 {
            continue;
        }
        // Only for a genuine while-loop test: the back edge i -> H closes a
        // natural loop and exactly one arm of H's branch leaves that loop.
        let mut in_loop: HashSet<usize> = HashSet::new();
        in_loop.insert(hi);
        let mut work = vec![i];
        while let Some(x) = work.pop() {
            if in_loop.insert(x) {
                for (p, pb) in blocks.iter().enumerate() {
                    if let Some(last) = pb.insts.last() {
                        if last.successors().contains(&blocks[x].label) {
                            work.push(p);
                        }
                    }
                }
            }
        }
        if in_loop.contains(&0) && hi != 0 {
            continue; // not a natural loop (reached the entry without passing H)
        }
        let arms: Vec<bool> = hb
            .insts
            .last()
            .map(|l| l.successors().iter().map(|s| index.get(s).map_or(false, |x| in_loop.contains(x))).collect())
            .unwrap_or_default();
        if arms.iter().filter(|a| **a).count() != 1 {
            continue;
        }
        let copy = hb.insts.clone();
        blocks[i].insts.pop();
        blocks[i].insts.extend(copy);
    }

    // Greedy chain placement: keep fallthrough where a jump allows it.
    let index: HashMap<L, usize> = blocks.iter().enumerate().map(|(i, b)| (b.label, i)).collect();
    let n = blocks.len();
    let mut placed = vec![false; n];
    let mut order: Vec<usize> = Vec::with_capacity(n);
    let mut next_unplaced = 0usize;
    let mut cur = Some(0usize);
    while order.len() < n {
        let b = match cur {
            Some(b) if !placed[b] => b,
            _ => {
                while placed[next_unplaced] {
                    next_unplaced += 1;
                }
                next_unplaced
            }
        };
        placed[b] = true;
        order.push(b);
        cur = match blocks[b].insts.last() {
            Some(MI::Jmp(t)) => index.get(t).copied().filter(|&x| !placed[x]),
            Some(MI::Br { t, f, .. }) | Some(MI::BrSkip { t, f, .. }) => {
                let fi = index.get(f).copied().filter(|&x| !placed[x]);
                let ti = index.get(t).copied().filter(|&x| !placed[x]);
                match (fi, ti) {
                    (Some(fx), Some(tx)) => {
                        // If one arm flows into the other (if-then shape), the
                        // arm goes first and the join follows it.
                        let reaches = |from: usize, to: usize| -> bool {
                            let mut seen: HashSet<usize> = HashSet::new();
                            let mut work = vec![from];
                            while let Some(x) = work.pop() {
                                if x == to {
                                    return true;
                                }
                                if x == b || placed[x] || !seen.insert(x) || seen.len() > 48 {
                                    continue;
                                }
                                if let Some(last) = blocks[x].insts.last() {
                                    for l in last.successors() {
                                        if let Some(&y) = index.get(&l) {
                                            work.push(y);
                                        }
                                    }
                                }
                            }
                            false
                        };
                        // An arm that is a pure forwarding stub (edge copies then
                        // a jump) stands for the block it jumps to.
                        let join = |mut x: usize| -> usize {
                            for _ in 0..3 {
                                match blocks[x].insts.last() {
                                    Some(MI::Jmp(l)) => match index.get(l) {
                                        Some(&y) if y != x => x = y,
                                        _ => break,
                                    },
                                    _ => break,
                                }
                            }
                            x
                        };
                        let (jf, jt) = (join(fx), join(tx));
                        let t_to_f = reaches(tx, fx) || (jf != tx && jf != fx && reaches(tx, jf));
                        let f_to_t = reaches(fx, tx) || (jt != fx && jt != tx && reaches(fx, jt));
                        if t_to_f && !f_to_t {
                            Some(tx)
                        } else {
                            Some(fx)
                        }
                    }
                    _ => fi.or(ti),
                }
            }
            _ => None,
        };
    }
    let mut slots: Vec<Option<Blk>> = blocks.into_iter().map(Some).collect();
    let ordered: Vec<Blk> = order.into_iter().map(|i| slots[i].take().unwrap()).collect();
    join_blocks(mf, ordered);
}

/// Turns two-way branches into one-way branches / skips plus fallthrough.
fn finalize_branches(mf: &mut MFunc) {
    let old = std::mem::take(&mut mf.insts);
    let n = old.len();
    let mut out: Vec<MI> = Vec::with_capacity(n);
    // Label following position i (skipping Keep markers).
    let next_label = |i: usize| -> Option<L> {
        let mut k = i + 1;
        while k < n {
            match &old[k] {
                MI::Keep(_) => k += 1,
                MI::Label(l) => return Some(*l),
                _ => return None,
            }
        }
        None
    };
    // Several labels may alias the same position.
    let same_pos = |i: usize, l: L| -> bool {
        let mut k = i + 1;
        while k < n {
            match &old[k] {
                MI::Keep(_) => k += 1,
                MI::Label(x) => {
                    if *x == l {
                        return true;
                    }
                    k += 1;
                }
                _ => return false,
            }
        }
        false
    };
    for (i, inst) in old.iter().enumerate() {
        let _ = next_label;
        match inst {
            MI::Jmp(t) => {
                if !same_pos(i, *t) {
                    out.push(MI::Jmp(*t));
                }
            }
            MI::Br { t, f, .. } if same_pos(i, *t) && same_pos(i, *f) => {}
            MI::Br { cc, t, f } => {
                if same_pos(i, *f) {
                    out.push(MI::BrIf(*cc, *t));
                } else if same_pos(i, *t) {
                    out.push(MI::BrIf(cc.inv(), *f));
                } else {
                    out.push(MI::BrIf(*cc, *t));
                    out.push(MI::Jmp(*f));
                }
            }
            MI::BrSkip { t, f, .. } if same_pos(i, *t) && same_pos(i, *f) => {}
            MI::BrSkip { skip, t, f } => {
                if same_pos(i, *t) {
                    // Skip the jump to f when the condition holds.
                    out.push(MI::SkipIf(*skip));
                    out.push(MI::Jmp(*f));
                } else if let Some(inv) = skip.inv() {
                    out.push(MI::SkipIf(inv));
                    out.push(MI::Jmp(*t));
                    if !same_pos(i, *f) {
                        out.push(MI::Jmp(*f));
                    }
                } else {
                    out.push(MI::SkipIf(*skip));
                    out.push(MI::Jmp(*f));
                    out.push(MI::Jmp(*t));
                }
            }
            other => out.push(other.clone()),
        }
    }
    mf.insts = out;
}

