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

//! Register allocation over machine IR.
//!
//! Byte-precise liveness feeds a graph-coloring allocator (Chaitin-Briggs with
//! conservative coalescing and affinity-biased selection). Every unit carries
//! the set of physical registers it may use, derived from the instructions
//! that touch it (immediate ops need r16..r31, pointers need X/Y/Z, ...) and
//! from the physical registers live or clobbered while it is alive — which is
//! how call clobbers, fixed-register instructions and the calling convention
//! are all expressed. Constants are rematerialized instead of spilled.

use super::isel::{Features, SlotLoc};
use super::mir::*;
use std::collections::{HashMap, HashSet};

// ------------------------------------------------------------------ bitset

#[derive(Clone, PartialEq, Eq)]
pub struct BitSet {
    w: Vec<u64>,
}

impl BitSet {
    pub fn new(n: usize) -> Self {
        BitSet { w: vec![0; (n + 63) / 64] }
    }
    pub fn set(&mut self, i: usize) {
        self.w[i / 64] |= 1 << (i % 64);
    }
    pub fn clear(&mut self, i: usize) {
        self.w[i / 64] &= !(1 << (i % 64));
    }
    pub fn get(&self, i: usize) -> bool {
        self.w[i / 64] & (1 << (i % 64)) != 0
    }
    /// self |= other; returns true if changed.
    pub fn union_with(&mut self, o: &BitSet) -> bool {
        let mut ch = false;
        for (a, b) in self.w.iter_mut().zip(o.w.iter()) {
            let n = *a | *b;
            if n != *a {
                *a = n;
                ch = true;
            }
        }
        ch
    }
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.w.iter().enumerate().flat_map(|(wi, &word)| {
            let mut bits = word;
            std::iter::from_fn(move || {
                if bits == 0 {
                    None
                } else {
                    let t = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some(wi * 64 + t)
                }
            })
        })
    }
}

// --------------------------------------------------------------------- CFG

pub struct Cfg {
    /// Block instruction ranges `[start, end)`; `insts[start]` is its label.
    pub blocks: Vec<(usize, usize)>,
    pub succs: Vec<Vec<usize>>,
    pub preds: Vec<Vec<usize>>,
    /// Estimated execution frequency per block (entry = 1); see [`block_frequencies`].
    pub freq: Vec<f64>,
}

pub fn build_cfg(mf: &MFunc) -> Cfg {
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    let mut label_block: HashMap<L, usize> = HashMap::new();
    let mut start = 0usize;
    for (i, inst) in mf.insts.iter().enumerate() {
        if let MI::Label(l) = inst {
            if i > start {
                blocks.push((start, i));
            }
            start = i;
            label_block.insert(*l, blocks.len());
        }
    }
    if mf.insts.len() > start {
        blocks.push((start, mf.insts.len()));
    }
    let n = blocks.len();
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (bi, &(_, e)) in blocks.iter().enumerate() {
        let last = &mf.insts[e - 1];
        if last.is_terminator() {
            for l in last.successors() {
                if let Some(&t) = label_block.get(&l) {
                    if !succs[bi].contains(&t) {
                        succs[bi].push(t);
                    }
                }
            }
        } else if bi + 1 < n {
            succs[bi].push(bi + 1);
        }
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (b, ss) in succs.iter().enumerate() {
        for &s in ss {
            preds[s].push(b);
        }
    }
    // Loop depth from back edges found by DFS (the CFG is reducible).
    let mut depth = vec![0u32; n];
    if n > 0 {
        let mut state = vec![0u8; n]; // 0 = new, 1 = on stack, 2 = done
        let mut back: Vec<(usize, usize)> = Vec::new();
        let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
        state[0] = 1;
        while let Some(&mut (b, ref mut i)) = stack.last_mut() {
            if *i < succs[b].len() {
                let s = succs[b][*i];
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
        // Merge back edges sharing a header into one loop.
        let mut by_header: HashMap<usize, Vec<usize>> = HashMap::new();
        for (latch, header) in back {
            by_header.entry(header).or_default().push(latch);
        }
        for (header, latches) in by_header {
            let mut body: HashSet<usize> = HashSet::new();
            body.insert(header);
            let mut work = latches;
            while let Some(x) = work.pop() {
                if body.insert(x) {
                    for &p in &preds[x] {
                        work.push(p);
                    }
                }
            }
            for b in body {
                depth[b] += 1;
            }
        }
    }
    let freq = block_frequencies(&succs, &preds, &depth);
    Cfg { blocks, succs, preds, freq }
}

/// Static block-frequency estimate used to weight spill costs and copies.
///
/// Branch probabilities follow the usual static heuristics: an edge that leaves the
/// innermost loop of its source is taken once every ten iterations, every other
/// successor shares the rest evenly. The frequencies solve
/// `freq(b) = [b is entry] + sum(freq(p) * prob(p -> b))` by Gauss–Seidel sweeps,
/// clamped to `10^depth` so loops without an exit (`loop * { }`) stay finite.
/// Unlike a bare `10^depth`, a cold path inside a loop weighs less than the hot one,
/// so the allocator prefers to spill values that are only used there.
fn block_frequencies(succs: &[Vec<usize>], preds: &[Vec<usize>], depth: &[u32]) -> Vec<f64> {
    let n = succs.len();
    let prob = |b: usize, s: usize| -> f64 {
        let ss = &succs[b];
        if ss.len() <= 1 {
            return 1.0;
        }
        let exits = ss.iter().filter(|&&t| depth[t] < depth[b]).count();
        if exits == 0 || exits == ss.len() {
            return 1.0 / ss.len() as f64;
        }
        if depth[s] < depth[b] {
            0.1 / exits as f64
        } else {
            0.9 / (ss.len() - exits) as f64
        }
    };
    let cap: Vec<f64> = depth.iter().map(|&d| 10f64.powi(d.min(6) as i32)).collect();
    let mut freq = vec![0f64; n];
    for _ in 0..200 {
        let mut delta = 0f64;
        for b in 0..n {
            let mut v = if b == 0 { 1.0 } else { 0.0 };
            for &p in &preds[b] {
                v += freq[p] * prob(p, b);
            }
            let v = v.min(cap[b]);
            delta = delta.max((v - freq[b]).abs() / v.max(1e-9));
            freq[b] = v;
        }
        if delta < 1e-4 {
            break;
        }
    }
    freq
}

// ---------------------------------------------------------------- liveness

/// Liveness entity of a register byte: physical bytes are `0..32`, entity 32
/// is the status flags, and each virtual unit owns two consecutive entities
/// after that.
pub const FLAGS: usize = 32;
const VBASE: usize = 33;

pub fn ent(b: B) -> usize {
    match b.phys() {
        Some(p) => p as usize,
        None => VBASE + 2 * (b.0 - FIRST_VREG) as usize + b.1 as usize,
    }
}

fn ent_unit(e: usize) -> Unit {
    if e < 32 { e as Unit } else { FIRST_VREG + ((e - VBASE) / 2) as Unit }
}

pub fn num_ents(mf: &MFunc) -> usize {
    VBASE + 2 * mf.kinds.len()
}

/// Collects (uses, defs) entities of an instruction.
pub fn uses_defs(mf: &MFunc, inst: &MI, uses: &mut Vec<usize>, defs: &mut Vec<usize>) {
    uses.clear();
    defs.clear();
    inst.operands(&mut |o| {
        let (bytes, role): ([Option<B>; 2], Role) = match o {
            Opnd::Byte(b, r, _) => ([Some(b.norm()), None], r),
            Opnd::Word(u, r, _) => {
                if mf.kind(u) == Kind::Word {
                    ([Some(lo(u)), Some(hi(u))], r)
                } else {
                    ([Some(lo(u)), None], r)
                }
            }
        };
        for b in bytes.into_iter().flatten() {
            let e = ent(b);
            if matches!(role, Role::Use | Role::UseDef) && !uses.contains(&e) {
                uses.push(e);
            }
            if matches!(role, Role::Def | Role::UseDef) && !defs.contains(&e) {
                defs.push(e);
            }
        }
    });
    let reads = inst.reads_flags();
    let writes = inst.writes_flags();
    if reads || (writes && !inst.kills_flags()) {
        uses.push(FLAGS);
    }
    if writes {
        defs.push(FLAGS);
    }
}

/// Entities fully (re)defined by an instruction: defs that are not also uses.
fn kills(uses: &[usize], defs: &[usize], out: &mut Vec<usize>) {
    out.clear();
    for &d in defs {
        if !uses.contains(&d) {
            out.push(d);
        }
    }
}

pub struct Liveness {
    pub live_in: Vec<BitSet>,
    pub live_out: Vec<BitSet>,
}

pub fn liveness(mf: &MFunc, cfg: &Cfg) -> Liveness {
    let ne = num_ents(mf);
    let nb = cfg.blocks.len();
    let mut gen: Vec<BitSet> = vec![BitSet::new(ne); nb];
    let mut kill: Vec<BitSet> = vec![BitSet::new(ne); nb];
    let (mut u, mut d, mut k) = (Vec::new(), Vec::new(), Vec::new());
    for (bi, &(s, e)) in cfg.blocks.iter().enumerate() {
        for i in (s..e).rev() {
            uses_defs(mf, &mf.insts[i], &mut u, &mut d);
            kills(&u, &d, &mut k);
            for &x in &k {
                gen[bi].clear(x);
                kill[bi].set(x);
            }
            for &x in &u {
                gen[bi].set(x);
                kill[bi].clear(x);
            }
        }
    }
    let mut live_in: Vec<BitSet> = gen.clone();
    let mut live_out: Vec<BitSet> = vec![BitSet::new(ne); nb];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..nb).rev() {
            let mut out = BitSet::new(ne);
            for &s in &cfg.succs[bi] {
                out.union_with(&live_in[s]);
            }
            if out != live_out[bi] {
                live_out[bi] = out.clone();
                changed = true;
            }
            // in = gen | (out & !kill)
            let mut inn = gen[bi].clone();
            for (w, (o, kk)) in inn.w.iter_mut().zip(out.w.iter().zip(kill[bi].w.iter())) {
                *w |= *o & !*kk;
            }
            if inn != live_in[bi] {
                live_in[bi] = inn;
                changed = true;
            }
        }
    }
    Liveness { live_in, live_out }
}

/// Removes pure instructions whose definitions are all dead, and prunes dead
/// moves out of parallel copies. Returns true if anything changed.
pub fn dce(mf: &mut MFunc) -> bool {
    let mut any = false;
    loop {
        let cfg = build_cfg(mf);
        let lv = liveness(mf, &cfg);
        let mut dead: Vec<bool> = vec![false; mf.insts.len()];
        let mut changed = false;
        let (mut u, mut d, mut k) = (Vec::new(), Vec::new(), Vec::new());
        for (bi, &(s, e)) in cfg.blocks.iter().enumerate() {
            let mut live = lv.live_out[bi].clone();
            for i in (s..e).rev() {
                if let MI::ParCopy(moves) = &mut mf.insts[i] {
                    let kinds = &mf.kinds;
                    let before = moves.len();
                    moves.retain(|(dst, _)| {
                        let word = *dst >= 32
                            && (*dst < FIRST_VREG || kinds[(*dst - FIRST_VREG) as usize] == Kind::Word);
                        live.get(ent(lo(*dst))) || (word && live.get(ent(hi(*dst))))
                    });
                    if moves.len() != before {
                        changed = true;
                    }
                }
                uses_defs(mf, &mf.insts[i], &mut u, &mut d);
                let inst = &mf.insts[i];
                let removable = inst.is_pure()
                    && !d.is_empty()
                    && d.iter().all(|&x| !live.get(x))
                    // Never drop writes to the zero register or other reserved state.
                    && !d.iter().any(|&x| x < 2)
                    && !matches!(inst, MI::Keep(_));
                let empty_parcopy = matches!(inst, MI::ParCopy(m) if m.is_empty());
                if removable || empty_parcopy {
                    dead[i] = true;
                    changed = true;
                    continue;
                }
                kills(&u, &d, &mut k);
                for &x in &k {
                    live.clear(x);
                }
                for &x in &u {
                    live.set(x);
                }
            }
        }
        if !changed {
            break;
        }
        any = true;
        let mut idx = 0;
        mf.insts.retain(|_| {
            idx += 1;
            !dead[idx - 1]
        });
    }
    any
}

// -------------------------------------------------------------- allocation

/// Allocation environment for one function.
pub struct AllocEnv<'a> {
    pub feat: &'a Features,
    /// Y is the frame pointer and may not be allocated.
    pub reserve_y: bool,
    /// Creates a spill slot of `size` bytes.
    pub new_slot: &'a mut dyn FnMut(u16) -> SlotLoc,
    /// Registers already overwritten by this function's callees or fixed
    /// instructions; preferred when choosing colors (they cost nothing extra).
    pub spills: u32,
}

fn allocatable(feat: &Features, reserve_y: bool) -> u32 {
    let mut m: u32 = if feat.low_regs { !0b11 } else { 0xFFFE_0000 };
    if reserve_y {
        m &= !(0b11 << 28);
    }
    m
}

struct Node {
    kind: Kind,
    /// Allowed base registers.
    allowed: u32,
    adj: HashSet<u32>,
    cost: f64,
    /// Never spill (short temporaries created by spill code).
    pinned: bool,
    alias: u32,
    members: Vec<u32>,
    /// Move partners with weights.
    moves: Vec<(u32, f64)>,
    phys_aff: Vec<(u8, f64)>,
}

fn class_mask(kind: Kind, cls: Cls, hi_byte: bool) -> u32 {
    const EVEN: u32 = 0x5555_5555;
    match (kind, cls) {
        (Kind::Byte, Cls::Upper) => 0xFFFF_0000,
        (Kind::Byte, _) => 0xFFFF_FFFF,
        (Kind::Word, Cls::Any) => EVEN,
        (Kind::Word, Cls::Upper) | (Kind::Word, Cls::WUpper) => {
            let _ = hi_byte;
            EVEN & 0xFFFF_0000
        }
        (Kind::Word, Cls::WAny) => EVEN,
        (Kind::Word, Cls::WAdiw) => (1 << 24) | (1 << 26) | (1 << 28) | (1 << 30),
        (Kind::Word, Cls::WPtr) => (1 << 26) | (1 << 28) | (1 << 30),
        (Kind::Word, Cls::WPtrQ) => (1 << 28) | (1 << 30),
    }
}

/// Bytes occupied by base register `r` for a unit of `kind`.
fn occ(kind: Kind, r: u8) -> u32 {
    match kind {
        Kind::Byte => 1 << r,
        Kind::Word => 0b11 << r,
    }
}

pub struct Allocation {
    /// Base physical register of every virtual unit (indexed by `unit - FIRST_VREG`).
    pub color: Vec<u8>,
}

/// Is this instruction a whole-unit copy between two units? Returns (dst, src).
fn as_move(mf: &MFunc, inst: &MI) -> Option<(Unit, Unit)> {
    match inst {
        MI::RR(Op2::Mov, d, s) if !d.1 && !s.1 => {
            let (du, su) = (d.norm().0, s.norm().0);
            if mf.kind(du) == Kind::Byte && mf.kind(su) == Kind::Byte && du != su {
                Some((du, su))
            } else {
                None
            }
        }
        MI::Movw(d, s) if d != s => Some((*d, *s)),
        _ => None,
    }
}

/// Bytes moved by a parallel-copy entry: a narrowing copy (word source into a
/// byte destination) moves only the low byte.
fn pc_bytes(mf: &MFunc, d: Unit, s: Unit) -> usize {
    if mf.kind(d) == Kind::Word && mf.kind(s) == Kind::Word { 2 } else { 1 }
}

fn base_of_phys(u: Unit) -> u8 {
    if u < 32 { u as u8 } else { ((u - 32) * 2) as u8 }
}

/// Allocates registers, rewriting `mf` with spill code as needed, and returns
/// the coloring.
pub fn allocate(mf: &mut MFunc, env: &mut AllocEnv) -> Result<Allocation, String> {
    let mut pinned: HashSet<Unit> = HashSet::new();
    let mut slot_of: HashMap<Unit, SlotLoc> = HashMap::new();
    let mut split_slot: HashMap<Unit, SlotLoc> = HashMap::new();
    for round in 0..40 {
        dce(mf);
        let cfg = build_cfg(mf);
        let lv = liveness(mf, &cfg);
        let nv = mf.kinds.len();
        let alloc_mask = allocatable(env.feat, env.reserve_y);
        let mut nodes: Vec<Node> = (0..nv)
            .map(|i| Node {
                kind: mf.kinds[i],
                allowed: match mf.kinds[i] {
                    Kind::Byte => alloc_mask,
                    Kind::Word => alloc_mask & (alloc_mask >> 1) & 0x5555_5555,
                },
                adj: HashSet::new(),
                cost: 0.0,
                pinned: pinned.contains(&(FIRST_VREG + i as u32)),
                alias: i as u32,
                members: vec![i as u32],
                moves: Vec::new(),
                phys_aff: Vec::new(),
            })
            .collect();
        let mut forbid: Vec<u32> = vec![0; nv];
        let mut dirty: u32 = env.spills;

        // Class constraints and spill costs.
        for (bi, &(s, e)) in cfg.blocks.iter().enumerate() {
            let w = cfg.freq[bi].max(1e-3);
            for i in s..e {
                mf.insts[i].operands(&mut |o| {
                    let (u, cls, hi_byte) = match o {
                        Opnd::Byte(b, _, c) => (b.0, c, b.1),
                        Opnd::Word(u, _, c) => (u, c, false),
                    };
                    if u >= FIRST_VREG {
                        let n = &mut nodes[(u - FIRST_VREG) as usize];
                        n.allowed &= class_mask(n.kind, cls, hi_byte);
                        n.cost += w;
                    }
                });
            }
        }

        // Interference.
        let (mut u, mut d, mut k) = (Vec::new(), Vec::new(), Vec::new());
        for (bi, &(s, e)) in cfg.blocks.iter().enumerate() {
            let w = cfg.freq[bi].max(1e-3);
            let mut live = lv.live_out[bi].clone();
            for i in (s..e).rev() {
                let inst = &mf.insts[i];
                uses_defs(mf, inst, &mut u, &mut d);
                // Copy sources that do not interfere with their destination.
                let mut copy_src: Vec<(Unit, Unit)> = Vec::new();
                if let Some((du, su)) = as_move(mf, inst) {
                    copy_src.push((du, su));
                } else if let MI::ParCopy(moves) = inst {
                    copy_src.extend(moves.iter().copied());
                }
                for &(du, su) in &copy_src {
                    match (du >= FIRST_VREG, su >= FIRST_VREG) {
                        (true, true) => {
                            let (a, b) = (du - FIRST_VREG, su - FIRST_VREG);
                            nodes[a as usize].moves.push((b, w));
                            nodes[b as usize].moves.push((a, w));
                        }
                        (true, false) => {
                            nodes[(du - FIRST_VREG) as usize].phys_aff.push((base_of_phys(su), w))
                        }
                        (false, true) => {
                            nodes[(su - FIRST_VREG) as usize].phys_aff.push((base_of_phys(du), w))
                        }
                        _ => {}
                    }
                }
                for &de in &d {
                    if de == FLAGS {
                        continue;
                    }
                    let du = ent_unit(de);
                    if de < 32 {
                        dirty |= 1 << de;
                    }
                    let src = copy_src.iter().find(|(x, _)| *x == du).map(|(_, s)| *s);
                    for le in live.iter() {
                        if le == FLAGS {
                            continue;
                        }
                        let lu = ent_unit(le);
                        if lu == du || Some(lu) == src {
                            continue;
                        }
                        // A copy from a physical pair: the destination may sit
                        // in either half's register.
                        if let Some(sp) = src {
                            if sp < FIRST_VREG && le < 32 {
                                let b = base_of_phys(sp) as usize;
                                let n = if mf.kind(sp) == Kind::Word { 2 } else { 1 };
                                if le >= b && le < b + n {
                                    continue;
                                }
                            }
                        }
                        match (de < 32, le < 32) {
                            (true, true) => {}
                            (true, false) => forbid[(lu - FIRST_VREG) as usize] |= 1 << de,
                            (false, true) => forbid[(du - FIRST_VREG) as usize] |= 1 << le,
                            (false, false) => {
                                let (a, b) = (du - FIRST_VREG, lu - FIRST_VREG);
                                nodes[a as usize].adj.insert(b);
                                nodes[b as usize].adj.insert(a);
                            }
                        }
                    }
                    // Defs of one instruction are simultaneously live.
                    for &de2 in &d {
                        if de2 == FLAGS {
                            continue;
                        }
                        let du2 = ent_unit(de2);
                        if du2 == du {
                            continue;
                        }
                        match (de < 32, de2 < 32) {
                            (false, true) => forbid[(du - FIRST_VREG) as usize] |= 1 << de2,
                            (false, false) => {
                                let (a, b) = (du - FIRST_VREG, du2 - FIRST_VREG);
                                nodes[a as usize].adj.insert(b);
                                nodes[b as usize].adj.insert(a);
                            }
                            _ => {}
                        }
                    }
                }
                kills(&u, &d, &mut k);
                for &x in &k {
                    live.clear(x);
                }
                for &x in &u {
                    live.set(x);
                }
            }
        }
        for i in 0..nv {
            let f = forbid[i];
            nodes[i].allowed &= match nodes[i].kind {
                Kind::Byte => !f,
                Kind::Word => !(f | (f >> 1)),
            };
        }

        // Constants are the cheapest thing to evict: they are simply reloaded.
        for (&u, _) in mf.remat.iter() {
            if u >= FIRST_VREG && ((u - FIRST_VREG) as usize) < nv {
                nodes[(u - FIRST_VREG) as usize].cost *= 0.3;
            }
        }
        let mut to_spill: Vec<u32> = Vec::new();
        let colors = color_graph(&mut nodes, dirty, &mut to_spill);
        if to_spill.is_empty() {
            let mut color = vec![0u8; nv];
            for i in 0..nv {
                let r = find(&nodes, i as u32);
                color[i] = colors[r as usize].unwrap_or(0);
            }
            let _ = round;
            return Ok(Allocation { color });
        }
        // Spill whole coalesced groups.
        let mut groups: Vec<Vec<Unit>> = Vec::new();
        for &r in &to_spill {
            let mut members: Vec<Unit> = nodes[r as usize].members.iter().map(|&m| FIRST_VREG + m).collect();
            if members.iter().any(|m| pinned.contains(m)) {
                // The temporary itself cannot go to memory; evict the cheapest
                // ordinary value that competes with it instead.
                let mut best: Option<(f64, u32)> = None;
                for &t in &nodes[r as usize].adj {
                    let t = find(&nodes, t);
                    let nd = &nodes[t as usize];
                    let spillable = !nd.members.is_empty()
                        && !nd.members.iter().any(|&m| pinned.contains(&(FIRST_VREG + m)));
                    if spillable && best.map_or(true, |(c, _)| nd.cost < c) {
                        best = Some((nd.cost, t));
                    }
                }
                match best {
                    Some((_, t)) => {
                        members = nodes[t as usize].members.iter().map(|&m| FIRST_VREG + m).collect();
                    }
                    None => {
                        if std::env::var("IK8B_DEBUG_RA").is_ok() {
                            eprintln!("RA fail node {} kind {:?} allowed {:x} members {:?}", r, nodes[r as usize].kind, nodes[r as usize].allowed, nodes[r as usize].members);
                            for &t in &nodes[r as usize].adj { let t = find(&nodes, t); let nd=&nodes[t as usize]; eprintln!("  adj {} kind {:?} allowed {:x} members {:?}", t, nd.kind, nd.allowed, nd.members); }
                            for (i, m) in mf.insts.iter().enumerate() { eprintln!("{:4} {:?}", i, m); }
                        }
                        return Err(format!(
                            "backend: register allocation failed in {} (a spill temporary could not be colored)",
                            mf.name
                        ));
                    }
                }
            }
            if !groups.contains(&members) {
                groups.push(members);
            }
        }
        if std::env::var("IK8B_DEBUG_SPILL").is_ok() { eprintln!("== {} round {} groups {:?}", mf.name, round, groups); for (i, m) in mf.insts.iter().enumerate() { eprintln!("{:4} {:?}", i, m); } }
        // Split before spilling: a value that is only in the way across calls or
        // through loops that do not use it is kept in memory just there, when that
        // costs less than reloading it at every use.
        let mut points: Vec<SplitPoint> = Vec::new();
        let mut rest: Vec<Vec<Unit>> = Vec::new();
        if !skip_split() {
            let loops = natural_loops(&cfg);
            for g in groups {
                let spill_cost: f64 = g.iter().map(|&m| nodes[find(&nodes, m - FIRST_VREG) as usize].cost).fold(0f64, f64::max);
                let mut pts = Vec::new();
                let mut c = 0f64;
                for &m in &g {
                    if pinned.contains(&m) {
                        continue;
                    }
                    let (p, k) = plan_split(mf, &cfg, &lv, &loops, m);
                    pts.extend(p);
                    c += k;
                }
                if !pts.is_empty() && c < spill_cost {
                    for &m in &g {
                        if !split_slot.contains_key(&m) {
                            let size = if mf.kind(m) == Kind::Word { 2 } else { 1 };
                            split_slot.insert(m, (env.new_slot)(size));
                        }
                    }
                    points.extend(pts);
                } else {
                    rest.push(g);
                }
            }
        } else {
            rest = groups;
        }
        if !points.is_empty() {
            apply_splits(mf, env.feat, &mut pinned, &split_slot, points);
        }
        if !rest.is_empty() {
            spill(mf, env, &rest, &mut pinned, &mut slot_of);
        }
    }
    Err(format!("backend: spilling did not converge in {}", mf.name))
}

// ------------------------------------------------------ live-range splitting

/// Natural loops of the machine CFG as `(header, body)`, back edges that share a
/// header merged into one loop.
pub fn natural_loops(cfg: &Cfg) -> Vec<(usize, Vec<bool>)> {
    let n = cfg.blocks.len();
    if n == 0 {
        return Vec::new();
    }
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
    let mut headers: Vec<usize> = back.iter().map(|e| e.1).collect();
    headers.sort();
    headers.dedup();
    headers
        .into_iter()
        .map(|h| {
            let mut body = vec![false; n];
            body[h] = true;
            let mut work: Vec<usize> = back.iter().filter(|e| e.1 == h).map(|e| e.0).collect();
            while let Some(x) = work.pop() {
                if !body[x] {
                    body[x] = true;
                    work.extend(cfg.preds[x].iter().copied());
                }
            }
            (h, body)
        })
        .collect()
}

/// Where a split stores (`store == true`) or reloads a unit: before instruction `pos`.
struct SplitPoint {
    pos: usize,
    store: bool,
    unit: Unit,
}

/// Plans the splitting of `u`'s live range so that it is in memory, not in a
/// register, wherever it is live but unused across a call or through a loop:
///
/// * **Around calls.** Within a block, each stretch between two mentions of `u`
///   (or a block boundary) that contains a call is bridged through `u`'s split
///   slot: a store where the stretch begins and a reload where it ends. The
///   reload redefines `u`, so `u` is no longer live across the call and stops
///   competing with the registers the call clobbers.
/// * **Around loops.** When `u` is live through a loop that never mentions it,
///   it is stored at the end of the blocks that enter the loop and reloaded at
///   the top of the loop's exit blocks (which must only be reached from the
///   loop), freeing its register for the whole loop body.
///
/// Returns the points and their cost in estimated executions.
fn plan_split(mf: &MFunc, cfg: &Cfg, lv: &Liveness, loops: &[(usize, Vec<bool>)], u: Unit) -> (Vec<SplitPoint>, f64) {
    let ents: Vec<usize> = if mf.kind(u) == Kind::Word { vec![ent(lo(u)), ent(hi(u))] } else { vec![ent(lo(u))] };
    let mentions = |inst: &MI| -> bool {
        let mut hit = false;
        inst.operands(&mut |o| match o {
            Opnd::Byte(b, _, _) => hit |= b.0 == u,
            Opnd::Word(w, _, _) => hit |= w == u,
        });
        hit
    };
    let live_in_block = |set: &BitSet| ents.iter().any(|&e| set.get(e));
    let mut points: Vec<SplitPoint> = Vec::new();
    let mut cost = 0f64;
    let (mut us, mut ds, mut ks) = (Vec::new(), Vec::new(), Vec::new());

    // Loops first: a loop split also covers the calls inside the loop.
    let mut in_split_loop = vec![false; cfg.blocks.len()];
    for (h, body) in loops {
        if !live_in_block(&lv.live_in[*h]) {
            continue;
        }
        let untouched = (0..cfg.blocks.len()).filter(|&b| body[b]).all(|b| {
            let (s, e) = cfg.blocks[b];
            !mf.insts[s..e].iter().any(|i| mentions(i))
        });
        if !untouched || (0..cfg.blocks.len()).any(|b| body[b] && in_split_loop[b]) {
            continue;
        }
        let entries: Vec<usize> = cfg.preds[*h].iter().copied().filter(|&p| !body[p]).collect();
        let mut exits: Vec<usize> = Vec::new();
        for b in 0..cfg.blocks.len() {
            if body[b] {
                for &x in &cfg.succs[b] {
                    if !body[x] && !exits.contains(&x) {
                        exits.push(x);
                    }
                }
            }
        }
        let dedicated = exits.iter().all(|&x| cfg.preds[x].iter().all(|&p| body[p]));
        if entries.is_empty() || !dedicated {
            continue;
        }
        let mut c = 0f64;
        let mut pts = Vec::new();
        for &p in &entries {
            let (s, e) = cfg.blocks[p];
            let pos = if e > s && mf.insts[e - 1].is_terminator() { e - 1 } else { e };
            pts.push(SplitPoint { pos, store: true, unit: u });
            c += cfg.freq[p];
        }
        for &x in &exits {
            if live_in_block(&lv.live_in[x]) {
                let (xs, _) = cfg.blocks[x];
                let pos = if matches!(mf.insts[xs], MI::Label(_)) { xs + 1 } else { xs };
                pts.push(SplitPoint { pos, store: false, unit: u });
                c += cfg.freq[x];
            }
        }
        for b in 0..cfg.blocks.len() {
            if body[b] {
                in_split_loop[b] = true;
            }
        }
        points.extend(pts);
        cost += c;
    }

    // Calls, block by block, outside the loops split above.
    for (bi, &(s, e)) in cfg.blocks.iter().enumerate() {
        if in_split_loop[bi] {
            continue;
        }
        // Liveness after each instruction, walking backwards.
        let mut live = lv.live_out[bi].clone();
        let mut live_after: Vec<bool> = vec![false; e - s];
        for i in (s..e).rev() {
            live_after[i - s] = live_in_block(&live);
            uses_defs(mf, &mf.insts[i], &mut us, &mut ds);
            kills(&us, &ds, &mut ks);
            for &x in &ks {
                live.clear(x);
            }
            for &x in &us {
                live.set(x);
            }
        }
        // Stretches between mentions.
        let first = if matches!(mf.insts[s], MI::Label(_)) { s + 1 } else { s };
        let mut start = first;
        let mut has_call = false;
        let mut live_through = false;
        for i in first..=e {
            let end_here = i == e || mentions(&mf.insts[i]) || mf.insts[i].is_terminator();
            if i < e && matches!(mf.insts[i], MI::Call { .. }) && live_after[i - s] {
                has_call = true;
                live_through = true;
            }
            if end_here {
                if has_call && live_through {
                    points.push(SplitPoint { pos: start, store: true, unit: u });
                    points.push(SplitPoint { pos: i, store: false, unit: u });
                    cost += 2.0 * cfg.freq[bi];
                }
                start = i + 1;
                has_call = false;
                live_through = false;
            }
        }
    }
    (points, cost)
}

/// Inserts the store/reload code of the chosen splits.
fn apply_splits(mf: &mut MFunc, feat: &Features, pinned: &mut HashSet<Unit>, slots: &HashMap<Unit, SlotLoc>, mut points: Vec<SplitPoint>) {
    // Highest position first; at one position the reload goes before the store
    // (insert the store first, then the reload in front of it).
    points.sort_by(|a, b| b.pos.cmp(&a.pos).then(b.store.cmp(&a.store)));
    for p in points {
        let mut code: Vec<MI> = Vec::new();
        let n = if mf.kind(p.unit) == Kind::Word { 2 } else { 1 };
        for i in 0..n {
            slot_access(mf, feat, pinned, &mut code, slots[&p.unit], i as u16, B(p.unit, i == 1), !p.store);
        }
        mf.insts.splice(p.pos..p.pos, code);
    }
}

fn skip_split() -> bool {
    std::env::var("IK8B_SKIP").map(|v| v.split(',').any(|p| p == "split")).unwrap_or(false)
}

fn find(nodes: &[Node], mut n: u32) -> u32 {
    while nodes[n as usize].alias != n {
        n = nodes[n as usize].alias;
    }
    n
}

fn capacity(n: &Node) -> u32 {
    n.allowed.count_ones()
}

/// Worst-case number of `n`'s color choices its neighbors can block.
fn wdeg(nodes: &[Node], n: u32, removed: &[bool]) -> u32 {
    let me = &nodes[n as usize];
    let mut s = 0;
    for &m in &me.adj {
        if removed[m as usize] {
            continue;
        }
        s += match (me.kind, nodes[m as usize].kind) {
            (Kind::Byte, Kind::Word) => 2,
            _ => 1,
        };
    }
    s
}

/// How many of a `me`-kind node's color choices one `other`-kind neighbor blocks.
fn edge_weight(me: Kind, other: Kind) -> u32 {
    match (me, other) {
        (Kind::Byte, Kind::Word) => 2,
        _ => 1,
    }
}

const PREF_ORDER: [u8; 30] = [
    24, 25, 22, 23, 20, 21, 18, 19, 26, 27, 30, 31, 16, 17, 28, 29, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2,
];

fn color_graph(nodes: &mut Vec<Node>, dirty_in: u32, to_spill: &mut Vec<u32>) -> Vec<Option<u8>> {
    let nv = nodes.len();
    // Weighted degrees (`wdeg` with nothing removed), kept current through the
    // merges below so each test is O(1) instead of a walk over the neighbors.
    let none_removed = vec![false; nv];
    let mut wd: Vec<u32> = (0..nv as u32).map(|n| wdeg(nodes, n, &none_removed)).collect();

    // ---- conservative coalescing ----
    let mut all_moves: Vec<(u32, u32, f64)> = Vec::new();
    for a in 0..nv as u32 {
        for &(b, w) in &nodes[a as usize].moves {
            if a < b {
                all_moves.push((a, b, w));
            }
        }
    }
    all_moves.sort_by(|x, y| y.2.partial_cmp(&x.2).unwrap());
    let mut changed = true;
    while changed {
        changed = false;
        for &(a0, b0, _) in &all_moves {
            let (a, b) = (find(nodes, a0), find(nodes, b0));
            if a == b || nodes[a as usize].kind != nodes[b as usize].kind {
                continue;
            }
            if nodes[a as usize].adj.contains(&b) {
                continue;
            }
            let allowed = nodes[a as usize].allowed & nodes[b as usize].allowed;
            if allowed == 0 {
                continue;
            }
            let k = allowed.count_ones();
            let kind = nodes[a as usize].kind;
            // Briggs: the merged node must have fewer than k "significant"
            // neighbors (those not trivially colorable themselves).
            let mut merged: HashSet<u32> = nodes[a as usize].adj.clone();
            merged.extend(nodes[b as usize].adj.iter().copied());
            let mut sig = 0u32;
            for &m in &merged {
                let mn = &nodes[m as usize];
                if wd[m as usize] >= capacity(mn) {
                    sig += edge_weight(kind, mn.kind);
                }
            }
            // George: every neighbor of b already interferes with a or is
            // insignificant (and vice versa).
            let george = |x: u32, y: u32, nodes: &Vec<Node>, wd: &Vec<u32>| -> bool {
                nodes[x as usize].adj.iter().all(|&t| {
                    nodes[y as usize].adj.contains(&t) || wd[t as usize] < capacity(&nodes[t as usize])
                })
            };
            let same_class = nodes[a as usize].allowed == nodes[b as usize].allowed;
            let ok = sig < k || (same_class && (george(a, b, nodes, &wd) || george(b, a, nodes, &wd)));
            // A spill temporary must stay tiny: merging it with an ordinary value
            // would make that whole value unspillable.
            if !ok || nodes[a as usize].pinned != nodes[b as usize].pinned {
                continue;
            }
            // Merge b into a.
            let badj: Vec<u32> = nodes[b as usize].adj.iter().copied().collect();
            for t in badj {
                nodes[t as usize].adj.remove(&b);
                if nodes[t as usize].adj.insert(a) {
                    nodes[a as usize].adj.insert(t);
                    wd[a as usize] += edge_weight(kind, nodes[t as usize].kind);
                } else {
                    // t now sees one neighbor (a) where it saw two (a and b).
                    wd[t as usize] -= edge_weight(nodes[t as usize].kind, kind);
                }
            }
            nodes[b as usize].adj.clear();
            wd[b as usize] = 0;
            nodes[b as usize].alias = a;
            nodes[a as usize].allowed = allowed;
            let bc = nodes[b as usize].cost;
            nodes[a as usize].cost += bc;
            let bp = nodes[b as usize].pinned;
            nodes[a as usize].pinned |= bp;
            let bm = std::mem::take(&mut nodes[b as usize].members);
            nodes[a as usize].members.extend(bm);
            let bmv = std::mem::take(&mut nodes[b as usize].moves);
            nodes[a as usize].moves.extend(bmv);
            let bpa = std::mem::take(&mut nodes[b as usize].phys_aff);
            nodes[a as usize].phys_aff.extend(bpa);
            changed = true;
        }
    }

    // ---- simplify ----
    let mut removed = vec![false; nv];
    let mut stack: Vec<u32> = Vec::new();
    let mut pending: Vec<u32> = (0..nv as u32).filter(|&n| find(nodes, n) == n).collect();
    // Units that are never referenced need no register.
    pending.retain(|&n| nodes[n as usize].cost > 0.0 || !nodes[n as usize].adj.is_empty());
    for n in 0..nv {
        if find(nodes, n as u32) != n as u32 {
            removed[n] = true;
        }
    }
    // `wd` now tracks the degree among nodes not yet removed.
    let remove = |n: u32, removed: &mut Vec<bool>, wd: &mut Vec<u32>, nodes: &Vec<Node>| {
        removed[n as usize] = true;
        let k = nodes[n as usize].kind;
        for &m in &nodes[n as usize].adj {
            if !removed[m as usize] {
                wd[m as usize] -= edge_weight(nodes[m as usize].kind, k);
            }
        }
    };
    while !pending.is_empty() {
        if let Some(pos) = pending.iter().position(|&n| wd[n as usize] < capacity(&nodes[n as usize])) {
            let n = pending.swap_remove(pos);
            stack.push(n);
            remove(n, &mut removed, &mut wd, nodes);
            continue;
        }
        // Potential spill: cheapest per blocked degree; never a pinned temp
        // while anything else remains.
        let mut best = 0usize;
        let mut best_metric = f64::INFINITY;
        for (i, &n) in pending.iter().enumerate() {
            let nd = &nodes[n as usize];
            let deg = wd[n as usize].max(1) as f64;
            let metric = if nd.pinned { 1e30 } else { nd.cost / deg };
            if metric < best_metric {
                best_metric = metric;
                best = i;
            }
        }
        let n = pending.swap_remove(best);
        stack.push(n);
        remove(n, &mut removed, &mut wd, nodes);
    }

    // ---- select ----
    let mut colors: Vec<Option<u8>> = vec![None; nv];
    let mut dirty = dirty_in;
    while let Some(n) = stack.pop() {
        let nd = &nodes[n as usize];
        let mut used: u32 = 0;
        for &m in &nd.adj {
            if let Some(c) = colors[m as usize] {
                used |= occ(nodes[m as usize].kind, c);
            }
        }
        let mut best: Option<(f64, u8)> = None;
        for (rank, &r) in PREF_ORDER.iter().enumerate() {
            if nd.allowed & (1 << r) == 0 {
                continue;
            }
            let o = occ(nd.kind, r);
            if used & o != 0 {
                continue;
            }
            let mut score = 0.0f64;
            for &(m, w) in &nd.moves {
                let mr = find(nodes, m);
                if mr == n {
                    continue;
                }
                match colors[mr as usize] {
                    Some(c) if c == r => score += w * 4.0,
                    Some(_) => {}
                    None => {
                        // An uncolored partner that could still take r.
                        if nodes[mr as usize].allowed & (1 << r) != 0 {
                            score += w * 0.5;
                        }
                    }
                }
            }
            for &(pr, w) in &nd.phys_aff {
                if pr == r {
                    score += w * 4.0;
                }
            }
            // Reuse registers this function already overwrites; a fresh one
            // widens the set callers must keep clear.
            if dirty & o == o {
                score += 0.30;
            } else if dirty & o != 0 {
                score += 0.10;
            }
            // Bytes: fill the other half of a broken pair first.
            if nd.kind == Kind::Byte && (dirty | used) & (1 << (r ^ 1)) != 0 {
                score += 0.05;
            }
            score -= rank as f64 * 0.001;
            if best.map_or(true, |(s, _)| score > s) {
                best = Some((score, r));
            }
        }
        match best {
            Some((_, r)) => {
                colors[n as usize] = Some(r);
                dirty |= occ(nodes[n as usize].kind, r);
            }
            None => to_spill.push(n),
        }
    }
    colors
}

// ------------------------------------------------------------------- spill

fn spill(
    mf: &mut MFunc,
    env: &mut AllocEnv,
    groups: &[Vec<Unit>],
    pinned: &mut HashSet<Unit>,
    slot_of: &mut HashMap<Unit, SlotLoc>,
) {
    // unit -> group index
    let mut group_of: HashMap<Unit, usize> = HashMap::new();
    for (gi, g) in groups.iter().enumerate() {
        for &u in g {
            group_of.insert(u, gi);
        }
    }
    // A group is rematerializable when it is a single constant unit that is
    // never modified after its initial load.
    let mut mutated: HashSet<Unit> = HashSet::new();
    for inst in &mf.insts {
        let plain_load = matches!(
            inst,
            MI::RI(OpI::Ldi, ..) | MI::RR(Op2::Mov, ..) | MI::LabelAddr { .. }
        );
        inst.operands(&mut |o| {
            let (u, role) = match o {
                Opnd::Byte(b, r, _) => (b.0, r),
                Opnd::Word(u, r, _) => (u, r),
            };
            if role == Role::UseDef || (role == Role::Def && !plain_load) {
                mutated.insert(u);
            }
        });
    }
    let remat: Vec<Option<RematSrc>> = groups
        .iter()
        .map(|g| {
            if g.len() == 1 && !mutated.contains(&g[0]) {
                mf.remat.get(&g[0]).cloned()
            } else {
                None
            }
        })
        .collect();
    let mut slots: Vec<Option<SlotLoc>> = vec![None; groups.len()];
    for (gi, g) in groups.iter().enumerate() {
        if remat[gi].is_none() {
            let size = if mf.kind(g[0]) == Kind::Word { 2 } else { 1 };
            let s = (env.new_slot)(size);
            slots[gi] = Some(s);
            for &u in g {
                slot_of.insert(u, s);
            }
        }
    }

    let old = std::mem::take(&mut mf.insts);
    let mut out: Vec<MI> = Vec::with_capacity(old.len() + 16);
    for mut inst in old {
        // Moves within one spilled group disappear.
        if let Some((d, s)) = as_move(mf, &inst) {
            if let (Some(a), Some(b)) = (group_of.get(&d), group_of.get(&s)) {
                if a == b {
                    continue;
                }
            }
        }
        if let MI::ParCopy(moves) = &mut inst {
            moves.retain(|(d, s)| match (group_of.get(d), group_of.get(s)) {
                (Some(a), Some(b)) => a != b,
                _ => true,
            });
        }
        // Parallel copies get dedicated handling: going through one pinned
        // temporary per spilled operand would keep them all alive at once,
        // which small register files cannot afford. Stores read the source
        // registers before the copy, loads fill the destinations after it.
        if let MI::ParCopy(moves) = &inst {
            if moves.iter().any(|(d, s)| group_of.contains_key(d) || group_of.contains_key(s)) {
                let written: HashSet<usize> = moves.iter().filter_map(|(d, _)| group_of.get(d).copied()).collect();
                let mut pre_load: Vec<MI> = Vec::new();
                let mut pre_store: Vec<MI> = Vec::new();
                let mut post: Vec<MI> = Vec::new();
                let mut keep: Vec<(Unit, Unit)> = Vec::new();
                let load_into = |mf: &mut MFunc, pinned: &mut HashSet<Unit>, out: &mut Vec<MI>, gi: usize, t: Unit, n: usize| {
                    match &remat[gi] {
                        Some(RematSrc::Const(k)) => {
                            for i in 0..n {
                                let byte = (*k >> (8 * i)) as u8;
                                match (byte, env.feat.zero()) {
                                    (0, Some(z)) => out.push(MI::mov(B(t, i == 1), B::r(z))),
                                    _ => out.push(MI::ldi(B(t, i == 1), byte)),
                                }
                            }
                        }
                        Some(RematSrc::Label { sym, byte }) => {
                            out.push(MI::LabelAddr { d: t, sym: sym.clone(), byte: *byte });
                        }
                        None => {
                            for i in 0..n {
                                slot_access(mf, env.feat, pinned, out, slots[gi].unwrap(), i as u16, B(t, i == 1), true);
                            }
                        }
                    }
                };
                for &(d, sr) in moves.iter() {
                    match (group_of.get(&d).copied(), group_of.get(&sr).copied()) {
                        (None, None) => keep.push((d, sr)),
                        (Some(gd), None) => {
                            let n = pc_bytes(mf, d, sr);
                            for i in 0..n {
                                slot_access(mf, env.feat, pinned, &mut pre_store, slots[gd].unwrap(), i as u16, B(sr, i == 1), false);
                            }
                        }
                        (None, Some(gs)) => {
                            let kind = mf.kind(sr);
                            let n = pc_bytes(mf, d, sr);
                            if written.contains(&gs) {
                                let t = mf.new_unit(kind);
                                pinned.insert(t);
                                load_into(mf, pinned, &mut pre_load, gs, t, n);
                                keep.push((d, t));
                            } else {
                                load_into(mf, pinned, &mut post, gs, d, n);
                            }
                        }
                        (Some(gd), Some(gs)) => {
                            let kind = mf.kind(sr);
                            let n = pc_bytes(mf, d, sr);
                            let t = mf.new_unit(kind);
                            pinned.insert(t);
                            // A source slot that no move of this copy overwrites can be
                            // copied on its own, so its temporary dies at once; only
                            // sources that are also destinations must all be read first.
                            let at = if written.contains(&gs) { &mut pre_load } else { &mut pre_store };
                            load_into(mf, pinned, at, gs, t, n);
                            for i in 0..n {
                                slot_access(mf, env.feat, pinned, &mut pre_store, slots[gd].unwrap(), i as u16, B(t, i == 1), false);
                            }
                        }
                    }
                }
                out.extend(pre_load);
                out.extend(pre_store);
                if !keep.is_empty() {
                    out.push(MI::ParCopy(keep));
                }
                out.extend(post);
                continue;
            }
        }
        // Which spilled units does it touch, and how?
        let mut touched: Vec<(Unit, [bool; 2], [bool; 2])> = Vec::new(); // (unit, use bytes, def bytes)
        inst.operands(&mut |o| {
            let (u, bytes, role): (Unit, [bool; 2], Role) = match o {
                Opnd::Byte(b, r, _) => (b.0, [!b.1, b.1], r),
                Opnd::Word(u, r, _) => (u, [true, u >= FIRST_VREG && mf.kind(u) == Kind::Word], r),
            };
            if !group_of.contains_key(&u) {
                return;
            }
            let pos = match touched.iter().position(|t| t.0 == u) {
                Some(p) => p,
                None => {
                    touched.push((u, [false; 2], [false; 2]));
                    touched.len() - 1
                }
            };
            for i in 0..2 {
                if bytes[i] {
                    if matches!(role, Role::Use | Role::UseDef) {
                        touched[pos].1[i] = true;
                    }
                    if matches!(role, Role::Def | Role::UseDef) {
                        touched[pos].2[i] = true;
                    }
                }
            }
        });
        if touched.is_empty() {
            out.push(inst);
            continue;
        }
        let mut pre: Vec<MI> = Vec::new();
        let mut post: Vec<MI> = Vec::new();
        let mut drop_inst = false;
        let mut rename: HashMap<Unit, Unit> = HashMap::new();
        for (u, ub, db) in touched {
            let gi = group_of[&u];
            let kind = mf.kind(u);
            if let Some(src) = &remat[gi] {
                if db[0] || db[1] {
                    // The original constant load: no longer needed.
                    if !(ub[0] || ub[1]) {
                        drop_inst = true;
                    }
                    continue;
                }
                let t = mf.new_unit(kind);
                pinned.insert(t);
                mf.remat.insert(t, src.clone());
                match src {
                    RematSrc::Const(k) => {
                        for i in 0..2 {
                            if ub[i] {
                                let byte = (*k >> (8 * i)) as u8;
                                match (byte, env.feat.zero()) {
                                    (0, Some(z)) => pre.push(MI::mov(B(t, i == 1), B::r(z))),
                                    _ => pre.push(MI::ldi(B(t, i == 1), byte)),
                                }
                            }
                        }
                    }
                    RematSrc::Label { sym, byte } => {
                        pre.push(MI::LabelAddr { d: t, sym: sym.clone(), byte: *byte });
                    }
                }
                rename.insert(u, t);
                continue;
            }
            let slot = slots[gi].unwrap();
            let t = mf.new_unit(kind);
            pinned.insert(t);
            for i in 0..2 {
                if ub[i] {
                    slot_access(mf, env.feat, pinned, &mut pre, slot, i as u16, B(t, i == 1), true);
                }
                if db[i] {
                    slot_access(mf, env.feat, pinned, &mut post, slot, i as u16, B(t, i == 1), false);
                }
            }
            rename.insert(u, t);
        }
        if drop_inst {
            continue;
        }
        let mb = |b: B| -> B {
            match rename.get(&b.0) {
                Some(&t) => B(t, b.1),
                None => b,
            }
        };
        let mw = |u: Unit| -> Unit { rename.get(&u).copied().unwrap_or(u) };
        inst.map_regs(&mb, &mw);
        out.extend(pre);
        let term = inst.is_terminator();
        out.push(inst);
        debug_assert!(!term || post.is_empty());
        out.extend(post);
    }
    mf.insts = out;
}

/// Emits a one-byte load from (`load == true`) or store to a spill slot.
#[allow(clippy::too_many_arguments)]
fn slot_access(
    mf: &mut MFunc,
    feat: &Features,
    pinned: &mut HashSet<Unit>,
    out: &mut Vec<MI>,
    slot: SlotLoc,
    byte: u16,
    r: B,
    load: bool,
) {
    match slot {
        SlotLoc::Static(a) => {
            let a = a + byte;
            if feat.lds {
                out.push(if load { MI::Lds(r, a) } else { MI::Sts(a, r) });
            } else {
                let p = mf.new_unit(Kind::Word);
                pinned.insert(p);
                out.push(MI::ldi(lo(p), a as u8));
                out.push(MI::ldi(hi(p), (a >> 8) as u8));
                out.push(if load { MI::Ld(r, p, PMode::Plain) } else { MI::St(p, PMode::Plain, r) });
            }
        }
        SlotLoc::Frame(off) => {
            let off = off + byte;
            if feat.ldd && off <= 63 {
                out.push(if load { MI::Ldd(r, Y, off as u8) } else { MI::Std(Y, off as u8, r) });
            } else {
                let p = mf.new_unit(Kind::Word);
                pinned.insert(p);
                // Spill code must not disturb flags: keep SREG around the
                // address arithmetic.
                let sc = B::r(feat.scratch());
                out.push(MI::mov(lo(p), B::r(28)));
                out.push(MI::mov(hi(p), B::r(29)));
                let neg = off.wrapping_neg();
                out.push(MI::In(sc, 0x3F));
                out.push(MI::RI(OpI::Subi, lo(p), neg as u8));
                out.push(MI::RI(OpI::Sbci, hi(p), (neg >> 8) as u8));
                out.push(MI::Out(0x3F, sc));
                out.push(if load { MI::Ld(r, p, PMode::Plain) } else { MI::St(p, PMode::Plain, r) });
            }
        }
    }
}
