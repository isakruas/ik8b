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

//! Mid-end optimizer over the SSA IR.
//!
//! Passes (all target independent, all on block-parameter SSA):
//!
//! * `instcombine` — algebraic identities, constant-branch folding and, most
//!   important on an 8-bit core, *narrowing*: 16-bit arithmetic whose upper byte is
//!   never observed is rewritten into 8-bit arithmetic.
//! * `gvn` — dominator-scoped global value numbering of pure instructions.
//! * `rotate_loops` — loop inversion (while → guarded do-while), so a loop pays one
//!   conditional branch per iteration and the entry test can be folded.
//! * `strength_reduce` — affine expressions of an induction variable (`base + k*i +
//!   c`) become their own induction variables; the exit test of a counted loop is
//!   rewritten into a down-counter (`dec` / `brne`), or the counter is narrowed to
//!   one byte when its trip count allows.
//! * `narrow_phis` — demanded-bits narrowing of loop-carried 16-bit values whose
//!   high byte is never read.
//! * `licm` — hoisting of loop-invariant computations.
//!
//! Every pass leaves cleanup (dead code, unreachable blocks, dead block parameters,
//! constant folding) to `opt::optimize`, which rebuilds the function.

use super::function::{
    BinOp, Block, CastOp, Cond, Inst, InstData, IrFunction, UnOp, Value, ValueDef,
};
use super::opt;
use super::function::StackSlot;
use super::types::{IrType, Space, Width};
use std::collections::{HashMap, HashSet};

// ----------------------------------------------------------------------------------
// Small helpers
// ----------------------------------------------------------------------------------

fn wrap(v: i64, ty: IrType) -> i64 {
    match ty {
        IrType::Bool => (v != 0) as i64,
        _ => match ty.width() {
            Width::W8 => {
                if ty.is_signed() {
                    v as i8 as i64
                } else {
                    (v as u8) as i64
                }
            }
            Width::W16 => {
                if ty.is_signed() {
                    v as i16 as i64
                } else {
                    (v as u16) as i64
                }
            }
        },
    }
}

fn is_plain(ty: IrType) -> bool {
    matches!(ty, IrType::Int { frac: 0, .. } | IrType::Ptr { .. })
}

fn is_plain_int(ty: IrType) -> bool {
    matches!(ty, IrType::Int { frac: 0, .. })
}

fn is_unsigned(ty: IrType) -> bool {
    matches!(ty, IrType::Int { signed: false, frac: 0, .. } | IrType::Ptr { .. } | IrType::Bool)
}

/// True when a value of type `b` can replace a value of type `a` everywhere.
fn compatible(a: IrType, b: IrType) -> bool {
    a == b || (is_plain(a) && is_plain(b) && a.width() == b.width() && is_unsigned(a) && is_unsigned(b))
}

fn is_w16(ty: IrType) -> bool {
    is_plain(ty) && ty.width() == Width::W16
}

fn def_inst(f: &IrFunction, v: Value) -> Option<Inst> {
    match f.value_def(v) {
        ValueDef::Result(i) => Some(i),
        _ => None,
    }
}

fn def_data(f: &IrFunction, v: Value) -> Option<&InstData> {
    def_inst(f, v).map(|i| f.inst_data(i))
}

fn cst(f: &IrFunction, v: Value) -> Option<i64> {
    match def_data(f, v) {
        Some(InstData::Iconst(c)) => Some(*c),
        _ => None,
    }
}

fn resolve(alias: &HashMap<Value, Value>, mut v: Value) -> Value {
    let mut n = 0;
    while let Some(&w) = alias.get(&v) {
        v = w;
        n += 1;
        if n > 10_000 {
            break;
        }
    }
    v
}

fn replace_uses(f: &mut IrFunction, alias: &HashMap<Value, Value>) {
    if alias.is_empty() {
        return;
    }
    for i in 0..f.num_insts() {
        f.inst_data_mut(Inst(i as u32)).for_each_arg_mut(|v| *v = resolve(alias, *v));
    }
}

fn result_ty(f: &IrFunction, i: Inst) -> IrType {
    f.inst_result(i).map(|v| f.value_type(v)).unwrap_or(IrType::Void)
}

/// Inserts a new instruction before the terminator of `b`.
fn emit_before_term(f: &mut IrFunction, b: Block, data: InstData, ty: IrType) -> Value {
    let (i, v) = f.create_inst(data, ty);
    let list = f.block_insts_mut(b);
    let pos = list.len().saturating_sub(1);
    list.insert(pos, i);
    v.expect("value-producing instruction")
}

fn emit_at_start(f: &mut IrFunction, b: Block, data: InstData, ty: IrType) -> Value {
    let (i, v) = f.create_inst(data, ty);
    f.block_insts_mut(b).insert(0, i);
    v.expect("value-producing instruction")
}

/// Mutable access to the argument list a terminator of `b` passes to `target`.
fn with_args_to(f: &mut IrFunction, b: Block, target: Block, mut g: impl FnMut(&mut Vec<Value>)) {
    let t = f.terminator(b).expect("terminated block");
    match f.inst_data_mut(t) {
        InstData::Jump { target: tg, args } => {
            if *tg == target {
                g(args)
            }
        }
        InstData::Branch { then_blk, then_args, else_blk, else_args, .. } => {
            if *then_blk == target {
                g(then_args)
            }
            if *else_blk == target {
                g(else_args)
            }
        }
        _ => {}
    }
}

fn args_to(f: &IrFunction, b: Block, target: Block) -> Option<Vec<Value>> {
    let t = f.terminator(b)?;
    match f.inst_data(t) {
        InstData::Jump { target: tg, args } if *tg == target => Some(args.clone()),
        InstData::Branch { then_blk, then_args, else_blk, else_args, .. } => {
            if *then_blk == target {
                Some(then_args.clone())
            } else if *else_blk == target {
                Some(else_args.clone())
            } else {
                None
            }
        }
        _ => None,
    }
}

// ----------------------------------------------------------------------------------
// CFG, dominators, loops
// ----------------------------------------------------------------------------------

pub struct Cfg {
    pub rpo: Vec<Block>,
    pub rpo_idx: Vec<usize>,
    pub preds: Vec<Vec<Block>>,
    idom: Vec<usize>,
}

const NONE: usize = usize::MAX;

impl Cfg {
    pub fn new(f: &IrFunction) -> Cfg {
        let n = f.num_blocks();
        let mut visited = vec![false; n];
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
        post.reverse();
        let rpo = post;
        let mut rpo_idx = vec![NONE; n];
        for (i, b) in rpo.iter().enumerate() {
            rpo_idx[b.index()] = i;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &rpo {
            for s in f.successors(b) {
                if !preds[s.index()].contains(&b) {
                    preds[s.index()].push(b);
                }
            }
        }
        // Cooper–Harvey–Kennedy iterative dominators (indices in RPO space).
        let mut idom = vec![NONE; rpo.len()];
        if !rpo.is_empty() {
            idom[0] = 0;
        }
        let mut changed = true;
        while changed {
            changed = false;
            for i in 1..rpo.len() {
                let b = rpo[i];
                let mut new = NONE;
                for p in &preds[b.index()] {
                    let pi = rpo_idx[p.index()];
                    if idom[pi] == NONE {
                        continue;
                    }
                    new = if new == NONE { pi } else { Self::intersect(&idom, pi, new) };
                }
                if new != idom[i] {
                    idom[i] = new;
                    changed = true;
                }
            }
        }
        Cfg { rpo, rpo_idx, preds, idom }
    }

    fn intersect(idom: &[usize], mut a: usize, mut b: usize) -> usize {
        while a != b {
            while a > b {
                a = idom[a];
            }
            while b > a {
                b = idom[b];
            }
        }
        a
    }

    pub fn reachable(&self, b: Block) -> bool {
        self.rpo_idx[b.index()] != NONE
    }

    /// True when `a` dominates `b` (reflexive).
    pub fn dominates(&self, a: Block, b: Block) -> bool {
        let ai = self.rpo_idx[a.index()];
        let mut bi = self.rpo_idx[b.index()];
        if ai == NONE || bi == NONE {
            return false;
        }
        loop {
            if bi == ai {
                return true;
            }
            if bi < ai || bi == 0 {
                return false;
            }
            bi = self.idom[bi];
        }
    }

    fn idom_of(&self, b: Block) -> Option<Block> {
        let i = self.rpo_idx[b.index()];
        if i == NONE || i == 0 {
            None
        } else {
            Some(self.rpo[self.idom[i]])
        }
    }
}

pub struct Loop {
    pub header: Block,
    pub blocks: HashSet<Block>,
    pub latches: Vec<Block>,
}

pub fn find_loops(f: &IrFunction, cfg: &Cfg) -> Vec<Loop> {
    let mut loops: Vec<Loop> = Vec::new();
    for &b in &cfg.rpo {
        for h in f.successors(b) {
            if cfg.dominates(h, b) {
                let idx = match loops.iter().position(|l| l.header == h) {
                    Some(i) => i,
                    None => {
                        let mut blocks = HashSet::new();
                        blocks.insert(h);
                        loops.push(Loop { header: h, blocks, latches: Vec::new() });
                        loops.len() - 1
                    }
                };
                let l = &mut loops[idx];
                if !l.latches.contains(&b) {
                    l.latches.push(b);
                }
                let mut work = vec![b];
                while let Some(x) = work.pop() {
                    if l.blocks.insert(x) {
                        for &p in &cfg.preds[x.index()] {
                            work.push(p);
                        }
                    }
                }
            }
        }
    }
    // Innermost (smallest) first.
    loops.sort_by_key(|l| l.blocks.len());
    loops
}

// ----------------------------------------------------------------------------------
// Liveness-aware use lists
// ----------------------------------------------------------------------------------

pub struct Uses {
    live_val: Vec<bool>,
    live_inst: Vec<bool>,
    users: Vec<Vec<Inst>>,
}

impl Uses {
    fn users(&self, v: Value) -> &[Inst] {
        self.users.get(v.index()).map(|u| u.as_slice()).unwrap_or(&[])
    }
    fn val_live(&self, v: Value) -> bool {
        self.live_val.get(v.index()).copied().unwrap_or(true)
    }
    fn inst_live(&self, i: Inst) -> bool {
        self.live_inst.get(i.index()).copied().unwrap_or(true)
    }
}

/// Calls `g` for each operand of `inst` that is live: ordinary operands always,
/// block arguments only when the matching block parameter is live.
fn for_each_live_operand(f: &IrFunction, inst: Inst, live_val: &[bool], mut g: impl FnMut(Value)) {
    let pass = |f: &IrFunction, target: Block, args: &[Value], g: &mut dyn FnMut(Value)| {
        let params = f.block_params(target);
        for (k, a) in args.iter().enumerate() {
            let live = target == f.entry
                || params.get(k).map(|p| live_val[p.index()]).unwrap_or(true);
            if live {
                g(*a);
            }
        }
    };
    match f.inst_data(inst) {
        InstData::Jump { target, args } => pass(f, *target, args, &mut g),
        InstData::Branch { cond, then_blk, then_args, else_blk, else_args } => {
            g(*cond);
            pass(f, *then_blk, then_args, &mut g);
            pass(f, *else_blk, else_args, &mut g);
        }
        other => {
            let mut d = other.clone();
            d.for_each_arg_mut(|v| g(*v));
        }
    }
}

pub fn analyze_uses(f: &IrFunction, cfg: &Cfg) -> Uses {
    let mut live_val = vec![false; f.num_values()];
    let mut live_inst = vec![false; f.num_insts()];
    loop {
        let mut changed = false;
        for &b in cfg.rpo.iter().rev() {
            for &inst in f.block_insts(b).iter().rev() {
                let live = live_inst[inst.index()]
                    || f.inst_data(inst).has_side_effects()
                    || f.inst_result(inst).map(|r| live_val[r.index()]).unwrap_or(false);
                if !live {
                    continue;
                }
                if !live_inst[inst.index()] {
                    live_inst[inst.index()] = true;
                    changed = true;
                }
                let mut newly = Vec::new();
                for_each_live_operand(f, inst, &live_val, |v| newly.push(v));
                for v in newly {
                    if !live_val[v.index()] {
                        live_val[v.index()] = true;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut users = vec![Vec::new(); f.num_values()];
    for &b in &cfg.rpo {
        for &inst in f.block_insts(b) {
            if !live_inst[inst.index()] {
                continue;
            }
            let mut ops = Vec::new();
            for_each_live_operand(f, inst, &live_val, |v| ops.push(v));
            for v in ops {
                if !users[v.index()].contains(&inst) {
                    users[v.index()].push(inst);
                }
            }
        }
    }
    Uses { live_val, live_inst, users }
}

fn def_blocks(f: &IrFunction, cfg: &Cfg) -> HashMap<Value, Block> {
    let mut m = HashMap::new();
    for &b in &cfg.rpo {
        for &p in f.block_params(b) {
            m.insert(p, b);
        }
        for &i in f.block_insts(b) {
            if let Some(v) = f.inst_result(i) {
                m.insert(v, b);
            }
        }
    }
    m
}

/// Dead-code elimination that also removes dead block parameters, including
/// parameters that only feed themselves around a loop.
pub fn dce(f: &mut IrFunction) -> bool {
    let cfg = Cfg::new(f);
    let uses = analyze_uses(f, &cfg);
    let mut changed = false;
    let mut keep_map: HashMap<Block, Vec<bool>> = HashMap::new();
    for &b in &cfg.rpo {
        if b == f.entry {
            continue;
        }
        let keep: Vec<bool> = f.block_params(b).iter().map(|p| uses.val_live(*p)).collect();
        if keep.iter().any(|k| !k) {
            keep_map.insert(b, keep);
        }
    }
    for b in f.blocks().collect::<Vec<_>>() {
        let reachable = cfg.reachable(b);
        let old = f.block_insts(b).to_vec();
        let n = old.len();
        let new: Vec<Inst> = old.into_iter().filter(|&i| !reachable || uses.inst_live(i)).collect();
        changed |= new.len() != n;
        *f.block_insts_mut(b) = new;
        if let Some(t) = f.terminator(b) {
            let filter = |target: Block, args: &mut Vec<Value>| {
                if let Some(keep) = keep_map.get(&target) {
                    let mut k = 0;
                    args.retain(|_| {
                        k += 1;
                        keep.get(k - 1).copied().unwrap_or(true)
                    });
                }
            };
            match f.inst_data_mut(t) {
                InstData::Jump { target, args } => filter(*target, args),
                InstData::Branch { then_blk, then_args, else_blk, else_args, .. } => {
                    filter(*then_blk, then_args);
                    filter(*else_blk, else_args);
                }
                _ => {}
            }
        }
    }
    for (b, keep) in &keep_map {
        f.retain_block_params(*b, keep);
        changed = true;
    }
    changed
}

// ----------------------------------------------------------------------------------
// Verifier
// ----------------------------------------------------------------------------------

pub fn verify(f: &IrFunction) -> Result<(), String> {
    let cfg = Cfg::new(f);
    let mut pos: HashMap<Value, (Block, isize)> = HashMap::new();
    for &b in &cfg.rpo {
        for &p in f.block_params(b) {
            pos.insert(p, (b, -1));
        }
        for (k, &i) in f.block_insts(b).iter().enumerate() {
            if let Some(v) = f.inst_result(i) {
                pos.insert(v, (b, k as isize));
            }
        }
    }
    for &b in &cfg.rpo {
        let insts = f.block_insts(b);
        if f.terminator(b).is_none() {
            return Err(format!("{}: bb{} has no terminator", f.name, b.0));
        }
        for (k, &i) in insts.iter().enumerate() {
            let d = f.inst_data(i);
            if d.is_terminator() && k + 1 != insts.len() {
                return Err(format!("{}: terminator in the middle of bb{}", f.name, b.0));
            }
            let check_args = |t: Block, a: &Vec<Value>| -> Result<(), String> {
                if f.block_params(t).len() != a.len() {
                    return Err(format!(
                        "{}: bb{} passes {} args to bb{} which has {} params",
                        f.name,
                        b.0,
                        a.len(),
                        t.0,
                        f.block_params(t).len()
                    ));
                }
                Ok(())
            };
            match d {
                InstData::Jump { target, args } => check_args(*target, args)?,
                InstData::Branch { then_blk, then_args, else_blk, else_args, .. } => {
                    check_args(*then_blk, then_args)?;
                    check_args(*else_blk, else_args)?;
                }
                _ => {}
            }
            let mut err = None;
            let mut dd = d.clone();
            dd.for_each_arg_mut(|v| {
                match pos.get(v) {
                    None => err = Some(format!("{}: v{} used in bb{} has no reachable def", f.name, v.0, b.0)),
                    Some(&(db, dk)) => {
                        let ok = if db == b { dk < k as isize } else { cfg.dominates(db, b) };
                        if !ok {
                            err = Some(format!(
                                "{}: v{} (def bb{}) does not dominate its use in bb{}",
                                f.name, v.0, db.0, b.0
                            ));
                        }
                    }
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------------------
// instcombine
// ----------------------------------------------------------------------------------

enum Action {
    Keep,
    Replace(InstData),
    Alias(Value),
}

fn mk(f: &mut IrFunction, out: &mut Vec<Inst>, data: InstData, ty: IrType) -> Value {
    let (i, v) = f.create_inst(data, ty);
    out.push(i);
    v.expect("value-producing instruction")
}

fn all_users_trunc(f: &IrFunction, uses: &Uses, v: Value) -> bool {
    let u = uses.users(v);
    !u.is_empty()
        && u.iter().all(|&i| {
            matches!(f.inst_data(i), InstData::Cast { op: CastOp::Trunc, arg } if *arg == v)
                && result_ty(f, i).width() == Width::W8
        })
}

fn swap_cond(c: Cond) -> Cond {
    match c {
        Cond::Lt => Cond::Gt,
        Cond::Gt => Cond::Lt,
        Cond::Le => Cond::Ge,
        Cond::Ge => Cond::Le,
        x => x,
    }
}

fn simplify(f: &mut IrFunction, inst: Inst, uses: &Uses, out: &mut Vec<Inst>) -> Action {
    let ty = result_ty(f, inst);
    match f.inst_data(inst).clone() {
        InstData::Branch { cond, then_blk, then_args, else_blk, else_args } => {
            if let Some(c) = cst(f, cond) {
                return if c != 0 {
                    Action::Replace(InstData::Jump { target: then_blk, args: then_args })
                } else {
                    Action::Replace(InstData::Jump { target: else_blk, args: else_args })
                };
            }
            if then_blk == else_blk && then_args == else_args {
                return Action::Replace(InstData::Jump { target: then_blk, args: then_args });
            }
            // branch on !x  ->  swapped branch on x
            if let Some(InstData::Unary { op: UnOp::LogicalNot, arg }) = def_data(f, cond) {
                if f.value_type(*arg) == IrType::Bool {
                    return Action::Replace(InstData::Branch {
                        cond: *arg,
                        then_blk: else_blk,
                        then_args: else_args,
                        else_blk: then_blk,
                        else_args: then_args,
                    });
                }
            }
            Action::Keep
        }
        InstData::Cast { op, arg } => {
            let aty = f.value_type(arg);
            if let Some(c) = cst(f, arg) {
                if is_plain(ty) && (is_plain(aty) || aty == IrType::Bool) {
                    let v = match op {
                        CastOp::Trunc => c,
                        CastOp::Zext => match aty.width() {
                            Width::W8 => c & 0xFF,
                            Width::W16 => c & 0xFFFF,
                        },
                        CastOp::Sext => match aty.width() {
                            Width::W8 => c as i8 as i64,
                            Width::W16 => c as i16 as i64,
                        },
                    };
                    return Action::Replace(InstData::Iconst(wrap(v, ty)));
                }
                return Action::Keep;
            }
            if op == CastOp::Trunc && is_plain(ty) && ty.width() == Width::W8 {
                match def_data(f, arg).cloned() {
                    Some(InstData::Cast { op: CastOp::Zext, arg: a })
                    | Some(InstData::Cast { op: CastOp::Sext, arg: a }) => {
                        if f.value_type(a) == ty {
                            return Action::Alias(a);
                        }
                    }
                    Some(InstData::Binary { op: bop, lhs, rhs }) => {
                        let narrowable = match bop {
                            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::And | BinOp::Or | BinOp::Xor => true,
                            BinOp::Shl => matches!(cst(f, rhs), Some(k) if (0..8).contains(&k)),
                            _ => false,
                        };
                        if narrowable && is_plain(aty) && all_users_trunc(f, uses, arg) {
                            let nl = match cst(f, lhs) {
                                Some(c) => mk(f, out, InstData::Iconst(wrap(c, ty)), ty),
                                None => mk(f, out, InstData::Cast { op: CastOp::Trunc, arg: lhs }, ty),
                            };
                            let nr = match cst(f, rhs) {
                                Some(c) => mk(f, out, InstData::Iconst(wrap(c, ty)), ty),
                                None => mk(f, out, InstData::Cast { op: CastOp::Trunc, arg: rhs }, ty),
                            };
                            return Action::Replace(InstData::Binary { op: bop, lhs: nl, rhs: nr });
                        }
                    }
                    Some(InstData::Unary { op: uop @ (UnOp::Neg | UnOp::Bnot), arg: a }) => {
                        if is_plain(aty) && all_users_trunc(f, uses, arg) {
                            let na = mk(f, out, InstData::Cast { op: CastOp::Trunc, arg: a }, ty);
                            return Action::Replace(InstData::Unary { op: uop, arg: na });
                        }
                    }
                    _ => {}
                }
            }
            Action::Keep
        }
        InstData::Binary { op, lhs, rhs } => {
            if !is_plain(ty) {
                return Action::Keep;
            }
            let cl = cst(f, lhs);
            let cr = cst(f, rhs);
            if cl.is_some() && cr.is_some() {
                return Action::Keep; // folded by opt
            }
            let commutative = matches!(op, BinOp::Add | BinOp::Mul | BinOp::And | BinOp::Or | BinOp::Xor);
            if commutative && cl.is_some() {
                return Action::Replace(InstData::Binary { op, lhs: rhs, rhs: lhs });
            }
            let unsigned = is_unsigned(ty);
            let all_ones = wrap(-1, ty);
            if let Some(c) = cr {
                let c = wrap(c, ty);
                match op {
                    // Identities fold only when they keep the type: `x ^ 0` typed u16 on
                    // an i16 `x` is how the front end changes signedness.
                    BinOp::Add | BinOp::Sub | BinOp::Or | BinOp::Xor | BinOp::Shl | BinOp::Shr
                        if c == 0 && f.value_type(lhs) == ty =>
                    {
                        return Action::Alias(lhs)
                    }
                    BinOp::Mul | BinOp::Div if c == 1 && f.value_type(lhs) == ty => return Action::Alias(lhs),
                    BinOp::And if c == all_ones => return Action::Alias(lhs),
                    BinOp::Mul | BinOp::And if c == 0 => return Action::Alias(rhs),
                    BinOp::Sub => {
                        let k = mk(f, out, InstData::Iconst(wrap(-c, ty)), f.value_type(rhs));
                        return Action::Replace(InstData::Binary { op: BinOp::Add, lhs, rhs: k });
                    }
                    BinOp::Add => {
                        if let Some(InstData::Binary { op: BinOp::Add, lhs: x, rhs: y }) = def_data(f, lhs).cloned() {
                            if let Some(c1) = cst(f, y) {
                                if f.value_type(x).width() == ty.width() {
                                    let k = mk(f, out, InstData::Iconst(wrap(c + c1, ty)), f.value_type(rhs));
                                    return Action::Replace(InstData::Binary { op: BinOp::Add, lhs: x, rhs: k });
                                }
                            }
                        }
                    }
                    BinOp::Div if unsigned && c > 1 && (c & (c - 1)) == 0 => {
                        let k = mk(f, out, InstData::Iconst(c.trailing_zeros() as i64), f.value_type(rhs));
                        return Action::Replace(InstData::Binary { op: BinOp::Shr, lhs, rhs: k });
                    }
                    BinOp::Div | BinOp::Rem if !unsigned && is_plain_int(ty) && c > 1 && (c & (c - 1)) == 0 => {
                        // Signed division by 2^k truncates toward zero. A dividend
                        // zero-extended from a narrower type is never negative, so a plain
                        // arithmetic shift is exact; otherwise add the bias 2^k-1 to
                        // negative dividends first: bias = (x >> (w-1)) & (2^k-1).
                        let kk = c.trailing_zeros() as i64;
                        let sty = f.value_type(rhs);
                        let nonneg = matches!(def_data(f, lhs), Some(InstData::Cast { op: CastOp::Zext, .. }));
                        let base = if nonneg {
                            lhs
                        } else {
                            let wbits = if ty.width() == Width::W16 { 16 } else { 8 };
                            let sh = mk(f, out, InstData::Iconst(wbits - 1), sty);
                            let sign = mk(f, out, InstData::Binary { op: BinOp::Shr, lhs, rhs: sh }, ty);
                            let m = mk(f, out, InstData::Iconst(c - 1), sty);
                            let bias = mk(f, out, InstData::Binary { op: BinOp::And, lhs: sign, rhs: m }, ty);
                            mk(f, out, InstData::Binary { op: BinOp::Add, lhs, rhs: bias }, ty)
                        };
                        if op == BinOp::Div {
                            let k = mk(f, out, InstData::Iconst(kk), sty);
                            return Action::Replace(InstData::Binary { op: BinOp::Shr, lhs: base, rhs: k });
                        }
                        // x % 2^k == x - ((x + bias) & -2^k)
                        let m = mk(f, out, InstData::Iconst(wrap(-c, ty)), sty);
                        let q = mk(f, out, InstData::Binary { op: BinOp::And, lhs: base, rhs: m }, ty);
                        return Action::Replace(InstData::Binary { op: BinOp::Sub, lhs, rhs: q });
                    }
                    BinOp::Rem if unsigned && c > 0 && (c & (c - 1)) == 0 => {
                        let k = mk(f, out, InstData::Iconst(c - 1), f.value_type(rhs));
                        return Action::Replace(InstData::Binary { op: BinOp::And, lhs, rhs: k });
                    }
                    BinOp::And if ty.width() == Width::W16 && is_plain_int(ty) && (0..0xFF).contains(&c) => {
                        // Only the low byte survives: do the AND on 8 bits.
                        let t = mk(f, out, InstData::Cast { op: CastOp::Trunc, arg: lhs }, IrType::U8);
                        let k = mk(f, out, InstData::Iconst(c), IrType::U8);
                        let n = mk(f, out, InstData::Binary { op: BinOp::And, lhs: t, rhs: k }, IrType::U8);
                        return Action::Replace(InstData::Cast { op: CastOp::Zext, arg: n });
                    }
                    _ => {}
                }
            }
            // bitwise op of two zero-extended bytes is the zero-extension of the byte op
            if matches!(op, BinOp::And | BinOp::Or | BinOp::Xor) && ty.width() == Width::W16 && is_plain_int(ty) {
                if let (
                    Some(InstData::Cast { op: CastOp::Zext, arg: a }),
                    Some(InstData::Cast { op: CastOp::Zext, arg: b }),
                ) = (def_data(f, lhs).cloned(), def_data(f, rhs).cloned())
                {
                    let (ta, tb) = (f.value_type(a), f.value_type(b));
                    if ta == tb && is_plain_int(ta) && ta.width() == Width::W8 {
                        let n = mk(f, out, InstData::Binary { op, lhs: a, rhs: b }, ta);
                        return Action::Replace(InstData::Cast { op: CastOp::Zext, arg: n });
                    }
                }
            }
            Action::Keep
        }
        InstData::Icmp { cond, lhs, rhs } => {
            let cl = cst(f, lhs);
            let cr = cst(f, rhs);
            if cl.is_some() && cr.is_some() {
                return Action::Keep;
            }
            // The left operand's type decides signed vs unsigned comparison, so the
            // operands may only trade places when both agree on it.
            if cl.is_some() && f.value_type(lhs) == f.value_type(rhs) {
                return Action::Replace(InstData::Icmp { cond: swap_cond(cond), lhs: rhs, rhs: lhs });
            }
            if cl.is_some() {
                return Action::Keep;
            }
            let oty = f.value_type(lhs);
            let eq = matches!(cond, Cond::Eq | Cond::Ne);
            if let Some(InstData::Cast { op: CastOp::Zext, arg: a }) = def_data(f, lhs).cloned() {
                let ta = f.value_type(a);
                let narrow_ok = ta.width() == Width::W8
                    && oty.width() == Width::W16
                    && is_plain(oty)
                    && (is_plain_int(ta) || ta == IrType::Bool)
                    && (is_unsigned(ta) || eq);
                if narrow_ok {
                    if let Some(InstData::Cast { op: CastOp::Zext, arg: b }) = def_data(f, rhs).cloned() {
                        if f.value_type(b) == ta {
                            return Action::Replace(InstData::Icmp { cond, lhs: a, rhs: b });
                        }
                    }
                    if let Some(c) = cr {
                        let c = wrap(c, oty);
                        // Range of the zero-extended operand: a bool is only 0 or 1.
                        let top = if ta == IrType::Bool { 1 } else { 255 };
                        if (0..=top).contains(&c) {
                            let k = mk(f, out, InstData::Iconst(wrap(c, ta)), ta);
                            return Action::Replace(InstData::Icmp { cond, lhs: a, rhs: k });
                        } else if c > top {
                            let r = matches!(cond, Cond::Lt | Cond::Le | Cond::Ne);
                            return Action::Replace(InstData::Iconst(r as i64));
                        }
                    }
                }
            }
            if let Some(c) = cr {
                let c = wrap(c, oty);
                if is_unsigned(oty) && is_plain(oty) {
                    match (cond, c) {
                        (Cond::Lt, 0) => return Action::Replace(InstData::Iconst(0)),
                        (Cond::Ge, 0) => return Action::Replace(InstData::Iconst(1)),
                        (Cond::Lt, 1) => return Action::Replace(InstData::Icmp { cond: Cond::Eq, lhs, rhs: mk0(f, out, oty) }),
                        (Cond::Ge, 1) => return Action::Replace(InstData::Icmp { cond: Cond::Ne, lhs, rhs: mk0(f, out, oty) }),
                        (Cond::Gt, 0) => return Action::Replace(InstData::Icmp { cond: Cond::Ne, lhs, rhs }),
                        (Cond::Le, 0) => return Action::Replace(InstData::Icmp { cond: Cond::Eq, lhs, rhs }),
                        _ => {}
                    }
                }
                if oty == IrType::Bool && c == 0 && cond == Cond::Ne {
                    return Action::Alias(lhs);
                }
            }
            Action::Keep
        }
        _ => Action::Keep,
    }
}

fn mk0(f: &mut IrFunction, out: &mut Vec<Inst>, ty: IrType) -> Value {
    mk(f, out, InstData::Iconst(0), ty)
}

pub fn instcombine(f: &mut IrFunction) -> bool {
    let cfg = Cfg::new(f);
    let uses = analyze_uses(f, &cfg);
    let mut alias: HashMap<Value, Value> = HashMap::new();
    let mut changed = false;
    for &b in &cfg.rpo {
        let old = f.block_insts(b).to_vec();
        let mut new = Vec::with_capacity(old.len());
        for i in old {
            f.inst_data_mut(i).for_each_arg_mut(|v| *v = resolve(&alias, *v));
            match simplify(f, i, &uses, &mut new) {
                Action::Keep => new.push(i),
                Action::Replace(d) => {
                    *f.inst_data_mut(i) = d;
                    new.push(i);
                    changed = true;
                }
                Action::Alias(w) => {
                    // A value may only stand in for another of an interchangeable
                    // type: signedness decides how later compares/shifts/divides
                    // of it are selected.
                    match f.inst_result(i) {
                        Some(r) if compatible(f.value_type(r), f.value_type(w)) => {
                            if r != w {
                                alias.insert(r, w);
                            }
                            changed = true;
                        }
                        _ => new.push(i),
                    }
                }
            }
        }
        *f.block_insts_mut(b) = new;
    }
    replace_uses(f, &alias);
    changed
}

// ----------------------------------------------------------------------------------
// GVN
// ----------------------------------------------------------------------------------

fn gvn_key(f: &IrFunction, i: Inst) -> Option<String> {
    let ty = result_ty(f, i);
    let d = f.inst_data(i);
    match d {
        InstData::Iconst(_) | InstData::Unary { .. } | InstData::Cast { .. } | InstData::StackAddr(_)
        | InstData::SymbolAddr(_) | InstData::Icmp { .. } => Some(format!("{:?}|{:?}", d, ty)),
        InstData::Binary { op, lhs, rhs } => {
            let commutative = matches!(op, BinOp::Add | BinOp::Mul | BinOp::And | BinOp::Or | BinOp::Xor);
            let (a, b) = if commutative && rhs.0 < lhs.0 { (*rhs, *lhs) } else { (*lhs, *rhs) };
            Some(format!("{:?}({},{})|{:?}", op, a.0, b.0, ty))
        }
        _ => None,
    }
}

pub fn gvn(f: &mut IrFunction) -> bool {
    let cfg = Cfg::new(f);
    let mut children: HashMap<Block, Vec<Block>> = HashMap::new();
    for &b in &cfg.rpo {
        if let Some(d) = cfg.idom_of(b) {
            children.entry(d).or_default().push(b);
        }
    }
    let mut alias: HashMap<Value, Value> = HashMap::new();
    let mut table: HashMap<String, Value> = HashMap::new();
    let mut changed = false;
    // (block, entered?) — on exit, undo the keys this block introduced.
    enum Step {
        Enter(Block),
        Exit(Vec<String>),
    }
    let mut stack = vec![Step::Enter(f.entry)];
    while let Some(step) = stack.pop() {
        match step {
            Step::Exit(keys) => {
                for k in keys {
                    table.remove(&k);
                }
            }
            Step::Enter(b) => {
                let mut added = Vec::new();
                let old = f.block_insts(b).to_vec();
                let mut new = Vec::with_capacity(old.len());
                for i in old {
                    f.inst_data_mut(i).for_each_arg_mut(|v| *v = resolve(&alias, *v));
                    if let (Some(key), Some(r)) = (gvn_key(f, i), f.inst_result(i)) {
                        if let Some(&w) = table.get(&key) {
                            alias.insert(r, w);
                            changed = true;
                            continue;
                        }
                        table.insert(key.clone(), r);
                        added.push(key);
                    }
                    new.push(i);
                }
                *f.block_insts_mut(b) = new;
                stack.push(Step::Exit(added));
                if let Some(ch) = children.get(&b) {
                    for &c in ch.iter().rev() {
                        stack.push(Step::Enter(c));
                    }
                }
            }
        }
    }
    replace_uses(f, &alias);
    changed
}

// ----------------------------------------------------------------------------------
// Loop rotation
// ----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Rot {
    header: Block,
    pre: Block,
    latch: Block,
    exit_pad: Block,
}

fn clone_insts(f: &mut IrFunction, src: &[Inst], map: &mut HashMap<Value, Value>, dst: Block) {
    for &i in src {
        let mut d = f.inst_data(i).clone();
        d.for_each_arg_mut(|v| {
            if let Some(n) = map.get(v) {
                *v = *n
            }
        });
        let ty = result_ty(f, i);
        let (ni, nv) = f.create_inst(d, ty);
        f.block_insts_mut(dst).push(ni);
        if let (Some(o), Some(n)) = (f.inst_result(i), nv) {
            map.insert(o, n);
        }
    }
}

fn try_rotate(f: &mut IrFunction, cfg: &Cfg, l: &Loop) -> Option<Rot> {
    let h = l.header;
    let insts = f.block_insts(h).to_vec();
    let (&term, body) = insts.split_last()?;
    if body.len() > 12 || body.iter().any(|&i| f.inst_data(i).has_side_effects()) {
        return None;
    }
    let (cond, then_blk, then_args, else_blk, else_args) = match f.inst_data(term).clone() {
        InstData::Branch { cond, then_blk, then_args, else_blk, else_args } => {
            (cond, then_blk, then_args, else_blk, else_args)
        }
        _ => return None,
    };
    let then_in = l.blocks.contains(&then_blk);
    let else_in = l.blocks.contains(&else_blk);
    if then_in == else_in || then_blk == h || else_blk == h {
        return None;
    }
    let (in_blk, in_args, out_blk, out_args) = if then_in {
        (then_blk, then_args, else_blk, else_args)
    } else {
        (else_blk, else_args, then_blk, then_args)
    };
    // Exactly one entry edge and one back edge, both plain jumps.
    let outside: Vec<Block> = cfg.preds[h.index()].iter().copied().filter(|p| !l.blocks.contains(p)).collect();
    let inside: Vec<Block> = cfg.preds[h.index()].iter().copied().filter(|p| l.blocks.contains(p)).collect();
    if outside.len() != 1 || inside.len() != 1 {
        return None;
    }
    let (p, t) = (outside[0], inside[0]);
    let is_jump_to_h = |f: &IrFunction, b: Block| {
        matches!(f.terminator(b).map(|i| f.inst_data(i)), Some(InstData::Jump { target, .. }) if *target == h)
    };
    if !is_jump_to_h(f, p) || !is_jump_to_h(f, t) {
        return None;
    }

    // Values defined by the header, and how each using block must see them.
    let params = f.block_params(h).to_vec();
    let mut hvals: HashSet<Value> = params.iter().copied().collect();
    for &i in body {
        if let Some(v) = f.inst_result(i) {
            hvals.insert(v);
        }
    }
    let out_unique = cfg.preds[out_blk.index()].len() == 1;
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Loop,
        Exit,
    }
    let mut kinds: HashMap<Block, Kind> = HashMap::new();
    for &u in &cfg.rpo {
        if u == h {
            continue;
        }
        let mut uses_h = false;
        for &i in f.block_insts(u) {
            let mut d = f.inst_data(i).clone();
            d.for_each_arg_mut(|v| uses_h |= hvals.contains(v));
        }
        if !uses_h {
            continue;
        }
        if l.blocks.contains(&u) || cfg.dominates(in_blk, u) {
            kinds.insert(u, Kind::Loop);
        } else if out_unique && cfg.dominates(out_blk, u) {
            kinds.insert(u, Kind::Exit);
        } else {
            return None;
        }
    }

    // New header (in-loop copy of the old header's computations).
    let nh = f.new_block();
    let mut map_b: HashMap<Value, Value> = HashMap::new();
    for &pv in &params {
        let ty = f.value_type(pv);
        let np = f.append_block_param(nh, ty);
        map_b.insert(pv, np);
    }
    clone_insts(f, body, &mut map_b, nh);
    let args: Vec<Value> = in_args.iter().map(|a| *map_b.get(a).unwrap_or(a)).collect();
    f.append_inst(nh, InstData::Jump { target: in_blk, args }, IrType::Void);

    // Exit pad.
    let ne = f.new_block();
    let mut map_e: HashMap<Value, Value> = HashMap::new();
    for &pv in &params {
        let ty = f.value_type(pv);
        let np = f.append_block_param(ne, ty);
        map_e.insert(pv, np);
    }
    clone_insts(f, body, &mut map_e, ne);
    let args: Vec<Value> = out_args.iter().map(|a| *map_e.get(a).unwrap_or(a)).collect();
    f.append_inst(ne, InstData::Jump { target: out_blk, args }, IrType::Void);

    // Each predecessor evaluates the test itself.
    for &q in &[p, t] {
        let jt = f.block_insts_mut(q).pop().unwrap();
        let qa = match f.inst_data(jt) {
            InstData::Jump { args, .. } => args.clone(),
            _ => unreachable!(),
        };
        let mut map_q: HashMap<Value, Value> = HashMap::new();
        for (k, &pv) in params.iter().enumerate() {
            map_q.insert(pv, qa[k]);
        }
        clone_insts(f, body, &mut map_q, q);
        let c = *map_q.get(&cond).unwrap_or(&cond);
        let br = if then_in {
            InstData::Branch { cond: c, then_blk: nh, then_args: qa.clone(), else_blk: ne, else_args: qa.clone() }
        } else {
            InstData::Branch { cond: c, then_blk: ne, then_args: qa.clone(), else_blk: nh, else_args: qa.clone() }
        };
        f.append_inst(q, br, IrType::Void);
    }

    // Rewrite the remaining uses of header values.
    for (&u, &k) in &kinds {
        let map = if k == Kind::Loop { &map_b } else { &map_e };
        for i in f.block_insts(u).to_vec() {
            f.inst_data_mut(i).for_each_arg_mut(|v| {
                if let Some(n) = map.get(v) {
                    *v = *n
                }
            });
        }
    }
    Some(Rot { header: nh, pre: p, latch: t, exit_pad: ne })
}

fn rotate_loops(f: &mut IrFunction) -> Vec<Rot> {
    let mut done: HashSet<Block> = HashSet::new();
    let mut out = Vec::new();
    loop {
        let cfg = Cfg::new(f);
        let loops = find_loops(f, &cfg);
        let mut did = false;
        for l in &loops {
            if !done.insert(l.header) {
                continue;
            }
            if let Some(r) = try_rotate(f, &cfg, l) {
                done.insert(r.header);
                out.push(r);
                did = true;
                break;
            }
        }
        if !did {
            break;
        }
    }
    out
}

// ----------------------------------------------------------------------------------
// Induction variables: strength reduction, down-counters, counter narrowing
// ----------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Aff {
    iv: usize,
    base: Option<Value>,
    /// A second loop-invariant addend (e.g. `p + 6*i + j`).
    base2: Option<Value>,
    k: i64,
    c: i64,
}

struct Iv {
    idx: usize,
    p: Value,
    step: i64,
    /// An unsigned 8-bit up-counter kept below a loop-invariant bound by both
    /// the guard and the latch test: its zero extension never wraps.
    nowrap: bool,
}

fn affine(
    f: &IrFunction,
    v: Value,
    ivs: &[Iv],
    in_loop: &dyn Fn(Value) -> bool,
    depth: u32,
) -> Option<Aff> {
    if let Some(i) = ivs.iter().position(|iv| iv.p == v) {
        return Some(Aff { iv: i, base: None, base2: None, k: 1, c: 0 });
    }
    if depth > 8 || !in_loop(v) || !is_plain(f.value_type(v)) {
        return None;
    }
    let wide = f.value_type(v).width() == Width::W16;
    match def_data(f, v)? {
        // The low byte of an affine 16-bit value is affine modulo 256.
        InstData::Cast { op: CastOp::Trunc, arg } if !wide => {
            let a = affine(f, *arg, ivs, in_loop, depth + 1)?;
            if a.base.is_some() {
                return None;
            }
            Some(a)
        }
        InstData::Cast { op: CastOp::Zext, arg } if wide => {
            let i = ivs.iter().position(|iv| iv.p == *arg && iv.nowrap)?;
            Some(Aff { iv: i, base: None, base2: None, k: 1, c: 0 })
        }
        InstData::Binary { op: BinOp::Add, lhs, rhs } => {
            let (x, y) = (*lhs, *rhs);
            if let Some(c) = cst(f, y) {
                let mut a = affine(f, x, ivs, in_loop, depth + 1)?;
                a.c += c as i16 as i64;
                return Some(a);
            }
            if let Some(c) = cst(f, x) {
                let mut a = affine(f, y, ivs, in_loop, depth + 1)?;
                a.c += c as i16 as i64;
                return Some(a);
            }
            if !wide {
                return None;
            }
            let add_base = |mut a: Aff, b: Value| -> Option<Aff> {
                if in_loop(b) || !is_w16(f.value_type(b)) {
                    return None;
                }
                if a.base.is_none() {
                    a.base = Some(b);
                } else if a.base2.is_none() {
                    let a0 = a.base.unwrap();
                    // canonical order so groups match regardless of association
                    if b.index() < a0.index() {
                        a.base = Some(b);
                        a.base2 = Some(a0);
                    } else {
                        a.base2 = Some(b);
                    }
                } else {
                    return None;
                }
                Some(a)
            };
            if let Some(a) = affine(f, x, ivs, in_loop, depth + 1) {
                return add_base(a, y);
            }
            if let Some(a) = affine(f, y, ivs, in_loop, depth + 1) {
                return add_base(a, x);
            }
            None
        }
        InstData::Binary { op: BinOp::Sub, lhs, rhs } => {
            let c = cst(f, *rhs)?;
            let mut a = affine(f, *lhs, ivs, in_loop, depth + 1)?;
            a.c -= c as i16 as i64;
            Some(a)
        }
        InstData::Binary { op: BinOp::Mul, lhs, rhs } => {
            let (x, m) = match (cst(f, *lhs), cst(f, *rhs)) {
                (None, Some(m)) => (*lhs, m),
                (Some(m), None) => (*rhs, m),
                _ => return None,
            };
            let mut a = affine(f, x, ivs, in_loop, depth + 1)?;
            if a.base.is_some() {
                return None;
            }
            a.k = (a.k * m) as i16 as i64;
            a.c = (a.c * m) as i16 as i64;
            Some(a)
        }
        InstData::Binary { op: BinOp::Shl, lhs, rhs } => {
            let s = cst(f, *rhs)?;
            if !(0..16).contains(&s) {
                return None;
            }
            let mut a = affine(f, *lhs, ivs, in_loop, depth + 1)?;
            if a.base.is_some() {
                return None;
            }
            a.k = (a.k << s) as i16 as i64;
            a.c = (a.c << s) as i16 as i64;
            Some(a)
        }
        _ => None,
    }
}

fn then_target(f: &IrFunction, b: Block) -> Option<(Value, Block, Block)> {
    match f.inst_data(f.terminator(b)?) {
        InstData::Branch { cond, then_blk, else_blk, .. } => Some((*cond, *then_blk, *else_blk)),
        _ => None,
    }
}

fn optimize_ivs(f: &mut IrFunction, r: &Rot) {
    let cfg = Cfg::new(f);
    if !cfg.reachable(r.header) || !cfg.reachable(r.pre) || !cfg.reachable(r.latch) {
        return;
    }
    let loops = find_loops(f, &cfg);
    let Some(l) = loops.iter().find(|l| l.header == r.header) else { return };
    if l.latches != vec![r.latch] {
        return;
    }
    // Both the guard (in `pre`) and the latch must still be the rotated branches.
    let Some((_, pt, pe)) = then_target(f, r.pre) else { return };
    let Some((tcond, tt, te)) = then_target(f, r.latch) else { return };
    if pt != r.header || pe != r.exit_pad || tt != r.header || te != r.exit_pad {
        return;
    }
    // Symbolic addresses are loop invariant wherever they were first mentioned.
    for &b in &cfg.rpo {
        if !l.blocks.contains(&b) {
            continue;
        }
        let (addrs, rest): (Vec<Inst>, Vec<Inst>) = f
            .block_insts(b)
            .iter()
            .copied()
            .partition(|&i| matches!(f.inst_data(i), InstData::StackAddr(_) | InstData::SymbolAddr(_)));
        if !addrs.is_empty() {
            *f.block_insts_mut(b) = rest;
            let list = f.block_insts_mut(r.pre);
            for (k, i) in addrs.into_iter().enumerate() {
                list.insert(k, i);
            }
        }
    }
    let defb = def_blocks(f, &cfg);
    let blocks = &l.blocks;
    let in_loop = |v: Value| defb.get(&v).map(|b| blocks.contains(b)).unwrap_or(false);

    let params = f.block_params(r.header).to_vec();
    let t_args = args_to(f, r.latch, r.header).unwrap();
    let p_args = args_to(f, r.pre, r.header).unwrap();
    let mut ivs: Vec<Iv> = Vec::new();
    for (k, &p) in params.iter().enumerate() {
        if !is_plain(f.value_type(p)) {
            continue;
        }
        if let Some(InstData::Binary { op: BinOp::Add, lhs, rhs }) = def_data(f, t_args[k]) {
            let step = if *lhs == p { cst(f, *rhs) } else if *rhs == p { cst(f, *lhs) } else { None };
            if let Some(s) = step {
                let bounded = |c: Value, x: Value| -> Option<Value> {
                    match def_data(f, c)? {
                        InstData::Icmp { cond: Cond::Lt, lhs, rhs } if *lhs == x && (!in_loop(*rhs) || cst(f, *rhs).is_some()) => Some(*rhs),
                        _ => None,
                    }
                };
                let gcond = then_target(f, r.pre).map(|t| t.0);
                let nowrap = s == 1
                    && f.value_type(p) == IrType::U8
                    && match (bounded(tcond, t_args[k]), gcond.and_then(|g| bounded(g, p_args[k]))) {
                        (Some(b1), Some(b2)) => b1 == b2 || (cst(f, b1).is_some() && cst(f, b1) == cst(f, b2)),
                        _ => false,
                    };
                if std::env::var("IK8B_DEBUG_IV").is_ok() {
                    eprintln!("iv {:?} {:?} step {} nowrap {} tcond {:?} gcond {:?} targ {:?} parg {:?}", p, f.value_type(p), s, nowrap, def_data(f, tcond), gcond.and_then(|g| def_data(f, g)), t_args[k], p_args[k]);
                }
                ivs.push(Iv { idx: k, p, step: s as i16 as i64, nowrap });
            }
        }
    }
    if ivs.is_empty() {
        return;
    }

    // ---- strength reduction ----
    let uses = analyze_uses(f, &cfg);
    struct Cand {
        inst: Inst,
        v: Value,
        a: Aff,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for &b in &cfg.rpo {
        if !blocks.contains(&b) {
            continue;
        }
        for &i in f.block_insts(b) {
            if !uses.inst_live(i) || !matches!(f.inst_data(i), InstData::Binary { .. }) {
                continue;
            }
            let Some(v) = f.inst_result(i) else { continue };
            if !is_plain(f.value_type(v)) {
                continue;
            }
            if let Some(a) = affine(f, v, &ivs, &in_loop, 0) {
                if a.k != 0 {
                    cands.push(Cand { inst: i, v, a });
                }
            }
        }
    }
    let cand_insts: HashSet<Inst> = cands.iter().map(|c| c.inst).collect();
    cands.retain(|c| uses.users(c.v).iter().any(|u| !cand_insts.contains(u)));

    // Normalize coefficients to the ring of the candidate's width.
    for c in cands.iter_mut() {
        let wt = if f.value_type(c.v).width() == Width::W16 { IrType::U16 } else { IrType::U8 };
        c.a.k = wrap(c.a.k, wt);
        if wt == IrType::U8 {
            c.a.c = wrap(c.a.c, wt);
        }
    }
    cands.retain(|c| c.a.k != 0 && (c.a.base.is_some() || c.a.k != 1));
    let mut groups: Vec<(usize, (Option<Value>, Option<Value>), i64, bool, Vec<usize>)> = Vec::new();
    for (ci, c) in cands.iter().enumerate() {
        let w = f.value_type(c.v).width() == Width::W16;
        let bk = (c.a.base, c.a.base2);
        match groups.iter_mut().find(|g| g.0 == c.a.iv && g.1 == bk && g.2 == c.a.k && g.3 == w) {
            Some(g) => g.4.push(ci),
            None => groups.push((c.a.iv, bk, c.a.k, w, vec![ci])),
        }
    }
    groups.truncate(4);
    let mut alias: HashMap<Value, Value> = HashMap::new();
    for (ivi, base, k, wide, members) in &groups {
        let iv = &ivs[*ivi];
        let wt = if *wide { IrType::U16 } else { IrType::U8 };
        let cmin = members.iter().map(|&m| cands[m].a.c).min().unwrap();
        let qty = members
            .iter()
            .map(|&m| &cands[m])
            .find(|c| c.a.c == cmin)
            .map(|c| f.value_type(c.v))
            .unwrap();
        // initial value, computed in the preheader
        let mut tv = p_args[iv.idx];
        let iv_wide = f.value_type(iv.p).width() == Width::W16;
        if iv_wide != *wide {
            if *wide {
                if !iv.nowrap {
                    continue; // an 8-bit counter cannot drive a 16-bit value (it may wrap)
                }
                tv = emit_before_term(f, r.pre, InstData::Cast { op: CastOp::Zext, arg: tv }, wt);
            } else {
                tv = emit_before_term(f, r.pre, InstData::Cast { op: CastOp::Trunc, arg: tv }, wt);
            }
        }
        if *k != 1 {
            let kc = emit_before_term(f, r.pre, InstData::Iconst(wrap(*k, wt)), wt);
            tv = emit_before_term(f, r.pre, InstData::Binary { op: BinOp::Mul, lhs: tv, rhs: kc }, wt);
        }
        for bv in [base.0, base.1].into_iter().flatten() {
            tv = emit_before_term(f, r.pre, InstData::Binary { op: BinOp::Add, lhs: bv, rhs: tv }, qty);
        }
        if cmin != 0 {
            let cc = emit_before_term(f, r.pre, InstData::Iconst(wrap(cmin, wt)), wt);
            tv = emit_before_term(f, r.pre, InstData::Binary { op: BinOp::Add, lhs: tv, rhs: cc }, qty);
        }
        let q = f.append_block_param(r.header, qty);
        with_args_to(f, r.pre, r.header, |a| a.push(tv));
        let sc = emit_before_term(f, r.latch, InstData::Iconst(wrap(k * iv.step, wt)), wt);
        let qn = emit_before_term(f, r.latch, InstData::Binary { op: BinOp::Add, lhs: q, rhs: sc }, qty);
        with_args_to(f, r.latch, r.header, |a| a.push(qn));
        for &m in members {
            let c = &cands[m];
            let delta = c.a.c - cmin;
            if delta == 0 && compatible(f.value_type(c.v), qty) {
                alias.insert(c.v, q);
            } else {
                let b = defb[&c.v];
                let (ki, kv) = f.create_inst(InstData::Iconst(wrap(delta, wt)), wt);
                let list = f.block_insts_mut(b);
                let pos = list.iter().position(|&x| x == c.inst).unwrap();
                list.insert(pos, ki);
                *f.inst_data_mut(c.inst) = InstData::Binary { op: BinOp::Add, lhs: q, rhs: kv.unwrap() };
            }
        }
    }
    replace_uses(f, &alias);

    // ---- the loop counter itself ----
    // Shape after rotation:  pre:   branch (init < N), header(init..), exit
    //                        latch: n = p + 1; branch (n < N), header(n..), exit
    let Some(InstData::Icmp { cond: Cond::Lt, lhs: n, rhs: bound }) = def_data(f, tcond).cloned() else { return };
    let Some(iv) = ivs.iter().find(|iv| t_args[iv.idx] == n && iv.step == 1) else { return };
    let pty = f.value_type(iv.p);
    if !is_unsigned(pty) || !is_plain_int(pty) {
        return;
    }
    let init = p_args[iv.idx];
    let (pcond, _, _) = then_target(f, r.pre).unwrap();
    let guard_ok = match def_data(f, pcond) {
        Some(InstData::Icmp { cond: Cond::Lt, lhs, rhs }) => {
            *lhs == init && (*rhs == bound || (cst(f, *rhs).is_some() && cst(f, *rhs) == cst(f, bound)))
        }
        _ => false,
    };
    if !guard_ok {
        return;
    }
    let bound_c = cst(f, bound).map(|c| wrap(c, pty));
    let init_c = cst(f, init).map(|c| wrap(c, pty));
    let bound_zext = match def_data(f, bound) {
        Some(InstData::Cast { op: CastOp::Zext, arg }) if f.value_type(*arg) == IrType::U8 => Some(*arg),
        _ => None,
    };
    if in_loop(bound) && bound_c.is_none() {
        return;
    }

    let cfg = Cfg::new(f);
    let uses = analyze_uses(f, &cfg);
    let n_inst = def_inst(f, n).unwrap();
    let term = f.terminator(r.latch).unwrap();
    let cond_inst = def_inst(f, tcond).unwrap();
    // `n` may feed the terminator only as the back-edge argument of `p`.
    let n_term_ok = {
        let mut cnt = 0;
        for_each_live_operand(f, term, &uses.live_val, |v| {
            if v == n {
                cnt += 1
            }
        });
        cnt <= 1 && !uses.val_live(f.block_params(r.exit_pad)[iv.idx])
    };
    let counter_only = uses.users(iv.p).iter().all(|&u| u == n_inst)
        && uses.users(n).iter().all(|&u| u == cond_inst || u == term)
        && n_term_ok;

    if counter_only {
        // Down-counter: trip count = N - init (>= 1 thanks to the guard).
        let (cty, c0) = match (bound_c, init_c, bound_zext) {
            (Some(b), Some(i), _) if b > i && b - i <= 256 => {
                let v = emit_before_term(f, r.pre, InstData::Iconst((b - i) & 0xFF), IrType::U8);
                (IrType::U8, v)
            }
            (_, Some(i), Some(x)) if (0..=255).contains(&i) => {
                if i == 0 {
                    (IrType::U8, x)
                } else {
                    let k = emit_before_term(f, r.pre, InstData::Iconst(i), IrType::U8);
                    let v = emit_before_term(f, r.pre, InstData::Binary { op: BinOp::Sub, lhs: x, rhs: k }, IrType::U8);
                    (IrType::U8, v)
                }
            }
            _ => {
                if init_c == Some(0) {
                    (pty, bound)
                } else {
                    let v = emit_before_term(f, r.pre, InstData::Binary { op: BinOp::Sub, lhs: bound, rhs: init }, pty);
                    (pty, v)
                }
            }
        };
        let cnt = f.append_block_param(r.header, cty);
        with_args_to(f, r.pre, r.header, |a| a.push(c0));
        let m1 = emit_before_term(f, r.latch, InstData::Iconst(wrap(-1, cty)), cty);
        let cn = emit_before_term(f, r.latch, InstData::Binary { op: BinOp::Add, lhs: cnt, rhs: m1 }, cty);
        let z = emit_before_term(f, r.latch, InstData::Iconst(0), cty);
        let nc = emit_before_term(f, r.latch, InstData::Icmp { cond: Cond::Ne, lhs: cn, rhs: z }, IrType::Bool);
        with_args_to(f, r.latch, r.header, |a| a.push(cn));
        if let InstData::Branch { cond, .. } = f.inst_data_mut(term) {
            *cond = nc;
        }
        return;
    }

    // Otherwise keep the up-counter, but in one byte when its range allows.
    let Some(i0) = init_c else { return };
    let n8_bound = match (bound_c, bound_zext) {
        (Some(b), _) if b <= 255 => Some(None),
        (None, Some(x)) => Some(Some(x)),
        _ => None,
    };
    let Some(nb) = n8_bound else { return };
    if !(0..255).contains(&i0) {
        return;
    }
    let p8 = f.append_block_param(r.header, IrType::U8);
    let i8v = emit_before_term(f, r.pre, InstData::Iconst(i0), IrType::U8);
    with_args_to(f, r.pre, r.header, |a| a.push(i8v));
    let one = emit_before_term(f, r.latch, InstData::Iconst(1), IrType::U8);
    let n8 = emit_before_term(f, r.latch, InstData::Binary { op: BinOp::Add, lhs: p8, rhs: one }, IrType::U8);
    let b8 = match nb {
        Some(x) => x,
        None => emit_before_term(f, r.latch, InstData::Iconst(bound_c.unwrap()), IrType::U8),
    };
    let nc = emit_before_term(f, r.latch, InstData::Icmp { cond: Cond::Lt, lhs: n8, rhs: b8 }, IrType::Bool);
    with_args_to(f, r.latch, r.header, |a| a.push(n8));
    if let InstData::Branch { cond, .. } = f.inst_data_mut(term) {
        *cond = nc;
    }
    let z = emit_at_start(f, r.header, InstData::Cast { op: CastOp::Zext, arg: p8 }, pty);
    let mut alias = HashMap::new();
    alias.insert(iv.p, z);
    replace_uses(f, &alias);
}

// ----------------------------------------------------------------------------------
// Demanded-bits narrowing of block parameters
// ----------------------------------------------------------------------------------

pub fn narrow_phis(f: &mut IrFunction) -> bool {
    let cfg = Cfg::new(f);
    let uses = analyze_uses(f, &cfg);
    let low_op = |f: &IrFunction, d: &InstData| -> bool {
        match d {
            InstData::Binary { op, rhs, .. } => match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::And | BinOp::Or | BinOp::Xor => true,
                BinOp::Shl => matches!(cst(f, *rhs), Some(k) if (0..8).contains(&k)),
                _ => false,
            },
            _ => false,
        }
    };
    let mut low: HashSet<Value> = HashSet::new();
    for &b in &cfg.rpo {
        if b != f.entry {
            for &p in f.block_params(b) {
                if is_plain_int(f.value_type(p)) && f.value_type(p).width() == Width::W16 && uses.val_live(p) {
                    low.insert(p);
                }
            }
        }
        for &i in f.block_insts(b) {
            if let Some(v) = f.inst_result(i) {
                let ty = f.value_type(v);
                if is_plain_int(ty) && ty.width() == Width::W16 && uses.val_live(v) && low_op(f, f.inst_data(i)) {
                    low.insert(v);
                }
            }
        }
    }
    loop {
        let mut drop = Vec::new();
        for &v in &low {
            let us = uses.users(v);
            let ok = !us.is_empty()
                && us.iter().all(|&u| match f.inst_data(u) {
                    InstData::Cast { op: CastOp::Trunc, .. } => result_ty(f, u).width() == Width::W8,
                    InstData::Binary { op, lhs, rhs } => {
                        let r = f.inst_result(u).unwrap();
                        if !low.contains(&r) {
                            false
                        } else if *op == BinOp::Shl {
                            *lhs == v && *rhs != v
                        } else {
                            true
                        }
                    }
                    InstData::Jump { target, args } => args
                        .iter()
                        .zip(f.block_params(*target))
                        .all(|(a, p)| *a != v || !uses.val_live(*p) || low.contains(p)),
                    InstData::Branch { cond, then_blk, then_args, else_blk, else_args } => {
                        *cond != v
                            && then_args
                                .iter()
                                .zip(f.block_params(*then_blk))
                                .all(|(a, p)| *a != v || !uses.val_live(*p) || low.contains(p))
                            && else_args
                                .iter()
                                .zip(f.block_params(*else_blk))
                                .all(|(a, p)| *a != v || !uses.val_live(*p) || low.contains(p))
                    }
                    _ => false,
                });
            if !ok {
                drop.push(v);
            }
        }
        if drop.is_empty() {
            break;
        }
        for v in drop {
            low.remove(&v);
        }
    }
    let mut alias: HashMap<Value, Value> = HashMap::new();
    let mut changed = false;
    for &b in &cfg.rpo.clone() {
        if b == f.entry {
            continue;
        }
        let params = f.block_params(b).to_vec();
        for (k, &q) in params.iter().enumerate() {
            if !low.contains(&q) {
                continue;
            }
            let q8 = f.append_block_param(b, IrType::U8);
            for &pred in &cfg.preds[b.index()] {
                let a = args_to(f, pred, b).unwrap()[k];
                let t = emit_before_term(f, pred, InstData::Cast { op: CastOp::Trunc, arg: a }, IrType::U8);
                with_args_to(f, pred, b, |args| args.push(t));
            }
            let z = emit_at_start(f, b, InstData::Cast { op: CastOp::Zext, arg: q8 }, f.value_type(q));
            alias.insert(q, z);
            changed = true;
        }
    }
    replace_uses(f, &alias);
    changed
}

// ----------------------------------------------------------------------------------
// LICM
// ----------------------------------------------------------------------------------

/// Values the instruction selector folds into immediates/addresses for free.
fn is_address_const(f: &IrFunction, v: Value, depth: u32) -> bool {
    match def_data(f, v) {
        Some(InstData::Iconst(_)) | Some(InstData::StackAddr(_)) | Some(InstData::SymbolAddr(_)) => true,
        Some(InstData::Binary { op: BinOp::Add | BinOp::Sub, lhs, rhs }) if depth < 4 => {
            is_address_const(f, *lhs, depth + 1) && is_address_const(f, *rhs, depth + 1)
        }
        _ => false,
    }
}

pub fn licm(f: &mut IrFunction) -> bool {
    let mut changed = false;
    let cfg = Cfg::new(f);
    let loops = find_loops(f, &cfg);
    for l in &loops {
        let outside: Vec<Block> =
            cfg.preds[l.header.index()].iter().copied().filter(|p| !l.blocks.contains(p)).collect();
        if outside.len() != 1 {
            continue;
        }
        let pre = outside[0];
        let mut defined_in: HashSet<Value> = HashSet::new();
        for &b in &l.blocks {
            for &p in f.block_params(b) {
                defined_in.insert(p);
            }
            for &i in f.block_insts(b) {
                if let Some(v) = f.inst_result(i) {
                    defined_in.insert(v);
                }
            }
        }
        for &b in &cfg.rpo {
            if !l.blocks.contains(&b) {
                continue;
            }
            let old = f.block_insts(b).to_vec();
            let mut keep = Vec::with_capacity(old.len());
            for i in old {
                let hoistable = match f.inst_data(i) {
                    InstData::Unary { .. } => true,
                    InstData::Binary { lhs, rhs, .. } => {
                        !(is_address_const(f, *lhs, 0) && is_address_const(f, *rhs, 0))
                    }
                    _ => false,
                };
                let mut invariant = hoistable;
                if invariant {
                    let mut d = f.inst_data(i).clone();
                    d.for_each_arg_mut(|v| invariant &= !defined_in.contains(v));
                }
                if invariant {
                    // operands that are constants defined inside the loop travel along
                    let list = f.block_insts_mut(pre);
                    let pos = list.len() - 1;
                    list.insert(pos, i);
                    if let Some(v) = f.inst_result(i) {
                        defined_in.remove(&v);
                    }
                    changed = true;
                } else {
                    keep.push(i);
                }
            }
            *f.block_insts_mut(b) = keep;
        }
    }
    changed
}

/// Late pass (no GVN afterwards): when a loop-carried pointer `q` is advanced by
/// `n = q + c` early in the body and `n` is also used as a memory address, give the
/// back edge its own copy of the increment at the end of the latch. The address uses
/// fold into `q + c` displacement addressing and `q`/`n'` share one register.
fn sink_iv_increments(f: &mut IrFunction) -> bool {
    let cfg = Cfg::new(f);
    let uses = analyze_uses(f, &cfg);
    let loops = find_loops(f, &cfg);
    let mut changed = false;
    for l in &loops {
        if l.latches.len() != 1 {
            continue;
        }
        let latch = l.latches[0];
        let Some(args) = args_to(f, latch, l.header) else { continue };
        let term = f.terminator(latch).unwrap();
        let params = f.block_params(l.header).to_vec();
        for (k, &q) in params.iter().enumerate() {
            let n = args[k];
            let Some(InstData::Binary { op: BinOp::Add, lhs, rhs }) = def_data(f, n).cloned() else { continue };
            if lhs != q || !is_w16(f.value_type(q)) {
                continue;
            }
            let Some(c) = cst(f, rhs) else { continue };
            if !(1..=63).contains(&c) {
                continue;
            }
            let others: Vec<Inst> = uses.users(n).iter().copied().filter(|&u| u != term).collect();
            if others.is_empty() {
                continue;
            }
            let all_mem = others.iter().all(|&u| match f.inst_data(u) {
                InstData::Load { addr, .. } => *addr == n,
                InstData::Store { addr, val, .. } => *addr == n && *val != n,
                _ => false,
            });
            // `n` must reach the terminator only as this one back-edge argument.
            let mut cnt = 0;
            for_each_live_operand(f, term, &uses.live_val, |v| {
                if v == n {
                    cnt += 1
                }
            });
            if !all_mem || cnt != 1 {
                continue;
            }
            let ty = f.value_type(n);
            // Place the increment ahead of the exit test's own computation so the
            // decrement-and-branch pair stays adjacent.
            let (ni, nv) = f.create_inst(InstData::Binary { op: BinOp::Add, lhs: q, rhs }, ty);
            let n2 = nv.unwrap();
            let mut chain: HashSet<Inst> = HashSet::new();
            if let InstData::Branch { cond, .. } = f.inst_data(term) {
                if let Some(ci) = def_inst(f, *cond) {
                    chain.insert(ci);
                    let mut d = f.inst_data(ci).clone();
                    d.for_each_arg_mut(|v| {
                        if let Some(oi) = def_inst(f, *v) {
                            chain.insert(oi);
                        }
                    });
                }
            }
            let list = f.block_insts_mut(latch);
            let mut pos = list.len() - 1;
            while pos > 0 && chain.contains(&list[pos - 1]) {
                pos -= 1;
            }
            list.insert(pos, ni);
            let header = l.header;
            with_args_to(f, latch, header, |a| {
                if a.len() > k && a[k] == n {
                    a[k] = n2
                }
            });
            changed = true;
        }
    }
    changed
}

/// Late pass: constants that the target can only use from a register (XOR masks,
/// multiplier operands, stored values, wide compare operands) are loaded once,
/// ahead of the outermost enclosing loop, instead of on every iteration.
fn hoist_consts(f: &mut IrFunction) -> bool {
    let cfg = Cfg::new(f);
    let uses = analyze_uses(f, &cfg);
    let mut loops = find_loops(f, &cfg);
    loops.sort_by_key(|l| std::cmp::Reverse(l.blocks.len()));
    let mut changed = false;
    let mut moved: HashSet<Inst> = HashSet::new();
    for l in &loops {
        let outside: Vec<Block> =
            cfg.preds[l.header.index()].iter().copied().filter(|p| !l.blocks.contains(p)).collect();
        if outside.len() != 1 {
            continue;
        }
        let pre = outside[0];
        for &b in &cfg.rpo {
            if !l.blocks.contains(&b) {
                continue;
            }
            let old = f.block_insts(b).to_vec();
            let mut keep = Vec::with_capacity(old.len());
            for i in old {
                let mut hoist = false;
                if let (InstData::Iconst(c), Some(v)) = (f.inst_data(i), f.inst_result(i)) {
                    let c = *c;
                    let wide = f.value_type(v).width() == Width::W16;
                    hoist = !moved.contains(&i)
                        && uses.users(v).iter().any(|&u| match f.inst_data(u) {
                            InstData::Binary { op: BinOp::Xor, .. } => {
                                let lo = c & 0xFF;
                                let hi = (c >> 8) & 0xFF;
                                (lo != 0 && lo != 0xFF) || (wide && hi != 0 && hi != 0xFF)
                            }
                            InstData::Binary { op: BinOp::Mul, .. } => c > 0 && (c & (c - 1)) != 0,
                            InstData::Store { val, .. } | InstData::StoreSlot { val, .. } | InstData::HwWrite { val, .. } => {
                                *val == v && (c & 0xFF != 0 || (wide && (c >> 8) & 0xFF != 0))
                            }
                            InstData::Icmp { .. } => wide && (c >> 8) & 0xFF != 0,
                            _ => false,
                        });
                }
                if hoist {
                    let list = f.block_insts_mut(pre);
                    let pos = list.len() - 1;
                    list.insert(pos, i);
                    moved.insert(i);
                    changed = true;
                } else {
                    keep.push(i);
                }
            }
            *f.block_insts_mut(b) = keep;
        }
    }
    changed
}

// ----------------------------------------------------------------------------------
// Driver
// ----------------------------------------------------------------------------------

fn cleanup(mut f: IrFunction) -> IrFunction {
    let tv = super::interp::tv_enabled();
    for _ in 0..12 {
        let a = instcombine(&mut f);
        if tv {
            check(&f, "instcombine");
        }
        let b = gvn(&mut f);
        if tv {
            check(&f, "gvn");
        }
        let c = dce(&mut f);
        if tv {
            check(&f, "dce");
        }
        let p = !skip("thread-paths") && thread_paths(&mut f, opt_level());
        if tv {
            check(&f, "thread-paths");
        }
        let t = !skip("thread") && thread_jumps(&mut f);
        if tv {
            check(&f, "thread");
        }
        f = opt::optimize(f);
        if tv {
            check(&f, "opt");
        }
        if !a && !b && !c && !t && !p {
            break;
        }
    }
    f
}

fn check(f: &IrFunction, stage: &str) {
    if std::env::var_os("IK8B_DEBUG_MID").is_some() {
        eprintln!("=== after {} ===\n{}", stage, super::print::print_function(f));
    }
    if let Err(e) = verify(f) {
        panic!("internal error: IR verification failed after {}: {}\n{}", stage, e, super::print::print_function(f));
    }
    super::interp::tv_check(f, stage);
}

/// Set when `@main` may run more than once (it is called or its address is taken),
/// so its static slots are not known to be zero on entry.
pub static MAIN_REENTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Global optimization level (`-O0` .. `-O3`); 2 by default.
pub static OPT_LEVEL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);

/// Debug knob: `IK8B_SKIP=rotate,ivs,...` disables individual passes.
fn skip(pass: &str) -> bool {
    std::env::var("IK8B_SKIP").map(|v| v.split(',').any(|p| p == pass)).unwrap_or(false)
}

/// Size mode (`-Os`, or the automatic retry when a build does not fit the
/// part's flash): the -O2 pipeline without the transformations that trade code
/// size for speed (path threading, -O3 unrolling and inlining).
pub static SIZE_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn size_mode() -> bool {
    SIZE_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

fn opt_level() -> u8 {
    let l = OPT_LEVEL.load(std::sync::atomic::Ordering::Relaxed);
    if size_mode() { l.min(2) } else { l }
}

/// Scalar cleanup (levels 1 and up).
fn prepare(f: IrFunction, level: u8) -> IrFunction {
    let mut f = opt::optimize(f);
    check(&f, "opt");
    if level == 0 {
        return f;
    }
    set_thread_base(&f);
    f = cleanup(f);
    check(&f, "cleanup");
    f
}

/// Scalar promotion, the loop optimizer and late placement. -O1 runs promotion,
/// rotation, induction-variable optimization, narrowing, invariant motion and
/// increment sinking (with the inliner, path threading and the scalar cleanup this
/// is the -O1 set of GCC: SRA, loop header copying, ivopts, LIM, sinking, inlining of
/// functions called once, dominator-based threading). -O2 adds constant hoisting
/// and larger threading budgets; -O3 adds unrolling and a larger inliner.
fn finish(mut f: IrFunction, level: u8) -> IrFunction {
    if level < 1 {
        return f;
    }
    // Locals whose address only reached now-inlined callees go back to SSA values.
    let zero_init = f.name == "@main" && !MAIN_REENTERED.load(std::sync::atomic::Ordering::Relaxed);
    if !skip("promote") && promote_slots(&mut f, zero_init) {
        check(&f, "promote");
        f = cleanup(f);
        check(&f, "promote-cleanup");
    }
    // Hoist invariants first so address bases are visible to IV strength reduction.
    if !skip("licm0") && licm(&mut f) {
        f = cleanup(f);
        check(&f, "licm0");
    }
    let rots = if skip("rotate") { Vec::new() } else { rotate_loops(&mut f) };
    check(&f, "rotate");
    for r in &rots {
        if !skip("ivs") {
            optimize_ivs(&mut f, r);
        }
        check(&f, "ivs");
    }
    f = cleanup(f);
    check(&f, "ivs-cleanup");

    for _ in 0..4 {
        if skip("narrow") || !narrow_phis(&mut f) {
            break;
        }
        f = cleanup(f);
    }
    check(&f, "narrow");

    if !skip("licm") && licm(&mut f) {
        f = cleanup(f);
    }
    check(&f, "licm");
    if !skip("sink") && sink_iv_increments(&mut f) {
        check(&f, "sink");
    }
    if !skip("thread-late") {
        THREAD_LATE.with(|c| c.set(true));
        if thread_paths(&mut f, level) {
            f = cleanup(f);
        }
        THREAD_LATE.with(|c| c.set(false));
        check(&f, "thread-late");
    }
    if level < 2 {
        // Constant hoisting trades size for speed in loops; it starts at -O2.
        return f;
    }
    if !skip("hoist") && hoist_consts(&mut f) {
        check(&f, "hoist-consts");
    }
    f
}

/// Optimizes one function in isolation.
pub fn run(f: IrFunction, level: u8) -> IrFunction {
    let level = level.min(opt_level());
    finish(prepare(f, level), level)
}

// ----------------------------------------------------------------------------------
// Jump threading
// ----------------------------------------------------------------------------------
//
// A conditional branch is *threaded* along a path when the edge that enters the path
// already decides it: the constants arriving on that edge, propagated through the
// block parameters and pure instructions of the path, fold the condition. The path's
// blocks are duplicated for that entry edge only, so the copy of the branch becomes
// a jump (the next `opt::optimize` folds it) and the test disappears from that path.
// This is the general, multi-block form (the "backward"/FSM threader of GCC, or
// LLVM's jump threading extended to paths): the path may run through blocks whose own
// branch is not decided, including a loop header, which is what turns a
// `loop { switch $state ... $next -> $state }` state machine into direct jumps from
// each case to the next case. Values defined on the path are reconnected to their
// remaining uses with [`SsaBuilder`].
//
// Profitability, not a fixed shape, decides what is threaded: a path of any length
// is taken when the instructions it duplicates fit the level's budget for the work
// the copy saves on each execution (see `ThreadBudget` and `thread_paths`). Two
// rounds run, as in GCC: an early one inside the scalar cleanup that does not cross
// loop headers (the loop passes still need the loops' shape), and a late one after
// the loop optimizer that may cross one header along its back edge. Crossing a
// second header would thread one iteration into the next, i.e. unroll the loop. A
// threading that would make the CFG irreducible (a cycle with two entries) is
// undone: every later pass relies on natural loops.

/// One threading opportunity: the edge `src` → `blocks[0]` (successor `slot` of
/// `src`'s terminator) decides the branch that ends `blocks.last()`.
struct ThreadPath {
    src: Block,
    slot: usize,
    blocks: Vec<Block>,
}

fn edge_of(f: &IrFunction, b: Block, slot: usize) -> Option<(Block, Vec<Value>)> {
    match f.inst_data(f.terminator(b)?) {
        InstData::Jump { target, args } if slot == 0 => Some((*target, args.clone())),
        InstData::Branch { then_blk, then_args, .. } if slot == 0 => Some((*then_blk, then_args.clone())),
        InstData::Branch { else_blk, else_args, .. } if slot == 1 => Some((*else_blk, else_args.clone())),
        _ => None,
    }
}

fn set_edge_target(f: &mut IrFunction, b: Block, slot: usize, to: Block) {
    let t = f.terminator(b).expect("terminated block");
    match f.inst_data_mut(t) {
        InstData::Jump { target, .. } if slot == 0 => *target = to,
        InstData::Branch { then_blk, .. } if slot == 0 => *then_blk = to,
        InstData::Branch { else_blk, .. } if slot == 1 => *else_blk = to,
        _ => unreachable!("no such edge"),
    }
}

fn is_pure_foldable(d: &InstData) -> bool {
    matches!(d, InstData::Binary { .. } | InstData::Unary { .. } | InstData::Icmp { .. } | InstData::Cast { .. })
}

/// Evaluates the path entered through `src`/`slot`. When the path decides its final
/// branch, returns that branch's successor slot and how many instructions of the
/// path the copy saves per execution (folded computations and decided branches).
fn eval_thread_path(f: &IrFunction, src: Block, slot: usize, blocks: &[Block]) -> Option<(usize, usize)> {
    let mut env: HashMap<Value, i64> = HashMap::new();
    let mut saved = 0usize;
    let (first, mut args) = edge_of(f, src, slot)?;
    if first != blocks[0] {
        return None;
    }
    for (idx, &b) in blocks.iter().enumerate() {
        let known = |env: &HashMap<Value, i64>, v: Value| env.get(&v).copied().or_else(|| cst(f, v));
        let params = f.block_params(b).to_vec();
        if params.len() != args.len() {
            return None;
        }
        let incoming: Vec<Option<i64>> = args.iter().map(|&a| known(&env, a)).collect();
        for (p, c) in params.iter().zip(incoming) {
            match c {
                Some(c) => {
                    env.insert(*p, c);
                }
                None => {
                    env.remove(p);
                }
            }
        }
        let insts = f.block_insts(b);
        for &i in &insts[..insts.len().saturating_sub(1)] {
            let d = f.inst_data(i);
            if !is_pure_foldable(d) {
                continue;
            }
            let r = f.inst_result(i)?;
            let ty = f.value_type(r);
            if let Some(c) = super::opt::fold_inst(d, ty, f, &|v| known(&env, v)) {
                env.insert(r, c);
                saved += 1;
            }
        }
        let t = *insts.last()?;
        let last = idx + 1 == blocks.len();
        match f.inst_data(t) {
            InstData::Branch { cond, then_blk, then_args, else_blk, else_args } => {
                let c = known(&env, *cond);
                if last {
                    return c.map(|c| (if c != 0 { 0 } else { 1 }, saved + 1));
                }
                if c.is_some() {
                    saved += 1;
                }
                let next = blocks[idx + 1];
                args = match c {
                    Some(c) if c != 0 && *then_blk == next => then_args.clone(),
                    Some(c) if c == 0 && *else_blk == next => else_args.clone(),
                    Some(_) => return None,
                    None if *then_blk == next && *else_blk != next => then_args.clone(),
                    None if *else_blk == next && *then_blk != next => else_args.clone(),
                    None => return None,
                };
            }
            InstData::Jump { target, args: a } if !last && *target == blocks[idx + 1] => args = a.clone(),
            _ => return None,
        }
    }
    None
}

/// How much duplication a threading may cost.
#[derive(Clone, Copy)]
struct ThreadBudget {
    /// Instructions a path may always duplicate.
    base: usize,
    /// Extra instructions allowed per instruction the copy saves on each execution.
    per_saved: usize,
    /// Whether a path may cross a loop header (late round only).
    cross_header: bool,
}

impl ThreadBudget {
    fn allows(&self, dup: usize, saved: usize) -> bool {
        dup <= self.base + self.per_saved * saved
    }
    /// Upper bound used to stop extending a path.
    fn max(&self) -> usize {
        self.base + self.per_saved * 16
    }
}

/// Whether the final branch of `path` depends on anything from outside the path
/// (an argument of the edge into it, or a value defined before it), i.e. whether
/// extending the path backwards could still decide it.
fn path_depends_on_entry(f: &IrFunction, path: &[Block], inst_block: &[u32]) -> bool {
    let last = *path.last().unwrap();
    let Some(t) = f.terminator(last) else { return false };
    let InstData::Branch { cond, .. } = f.inst_data(t) else { return false };
    let block_of = |v: Value| match f.value_def(v) {
        ValueDef::Param(b, _) => Some(b),
        ValueDef::Result(i) => inst_block.get(i.index()).filter(|&&x| x != u32::MAX).map(|&x| Block(x)),
    };
    // Values the branch needs, chased back through pure computations and the edges
    // between path blocks (a short list: a vector beats a hash set here).
    let mut need: Vec<Value> = vec![*cond];
    let mut k = 0;
    while k < need.len() {
        let v = need[k];
        k += 1;
        let Some(db) = block_of(v) else { continue };
        let Some(pos) = path.iter().position(|&b| b == db) else {
            // Defined before the path: worth chasing if an edge could make it constant.
            let foldable = match f.value_def(v) {
                ValueDef::Param(..) => true,
                ValueDef::Result(i) => is_pure_foldable(f.inst_data(i)),
            };
            if foldable && cst(f, v).is_none() {
                return true;
            }
            continue;
        };
        match f.value_def(v) {
            ValueDef::Param(b, n) => {
                if pos == 0 {
                    return true;
                }
                if let Some(args) = args_to(f, path[pos - 1], b) {
                    let a = args[n as usize];
                    if !need.contains(&a) {
                        need.push(a);
                    }
                }
            }
            ValueDef::Result(i) => {
                if is_pure_foldable(f.inst_data(i)) {
                    f.inst_data(i).clone().for_each_arg_mut(|a| {
                        if !need.contains(a) {
                            need.push(*a);
                        }
                    });
                }
            }
        }
    }
    false
}

/// Finds, for every branch, the shortest profitable path that decides it.
///
/// There is no fixed path length: a path grows backwards (breadth first) while its
/// duplicated size can still pay off, and is taken when the duplicated instructions
/// are within the budget for what the copy saves on each execution. A path crosses
/// at most one loop header, and only when `cross_header` is set, entering it along a
/// back edge: deciding a header's test from outside the loop is rotation, which the
/// loop passes own, and crossing a second header would thread one iteration into the
/// next, i.e. unroll the loop. At most 128 partial paths are explored per branch, which
/// bounds compile time only.
fn find_thread_paths(f: &IrFunction, cfg: &Cfg, budget: ThreadBudget, room: usize, banned: &HashSet<(Block, usize, Vec<Block>)>, only: Option<&HashSet<Block>>) -> Vec<ThreadPath> {
    let mut found: Vec<ThreadPath> = Vec::new();
    let preds = &cfg.preds;
    let cost_of = |b: Block| f.block_insts(b).len();
    let loops = find_loops(f, cfg);
    let is_header = |b: Block| loops.iter().any(|l| l.header == b);
    let entry_ok = |from: Block, to: Block| loops.iter().all(|l| l.header != to || l.blocks.contains(&from));
    let limit = budget.max().min(room);
    let mut inst_block = vec![u32::MAX; f.num_insts()];
    for b in f.blocks() {
        for &i in f.block_insts(b) {
            inst_block[i.index()] = b.0;
        }
    }
    for &b0 in &cfg.rpo {
        let Some(t) = f.terminator(b0) else { continue };
        let InstData::Branch { then_blk, else_blk, .. } = f.inst_data(t) else { continue };
        if then_blk == else_blk || b0 == f.entry || cost_of(b0) > limit || only.map_or(false, |o| !o.contains(&b0)) {
            continue;
        }
        let mut explored = 0usize;
        let b0_cost = cost_of(b0) + if is_header(b0) { f.block_params(b0).len() } else { 0 };
        let mut frontier: Vec<(Vec<Block>, usize, usize)> = vec![(vec![b0], b0_cost, is_header(b0) as usize)];
        'search: while !frontier.is_empty() && explored < 128 {
            let mut next = Vec::new();
            for (path, cost, headers) in frontier {
                explored += 1;
                let head = path[0];
                if headers > 0 && !budget.cross_header {
                    continue;
                }
                let extend = path_depends_on_entry(f, &path, &inst_block);
                for &p in &preds[head.index()] {
                    if !entry_ok(p, head) {
                        continue;
                    }
                    for slot in 0..2 {
                        if edge_of(f, p, slot).map_or(true, |(t, _)| t != head) {
                            continue;
                        }
                        if cost > room || (!banned.is_empty() && banned.contains(&(p, slot, path.clone()))) {
                            continue;
                        }
                        if let Some((_, saved)) = eval_thread_path(f, p, slot, &path) {
                            if budget.allows(cost, saved) {
                                found.push(ThreadPath { src: p, slot, blocks: path.clone() });
                                break 'search;
                            }
                        }
                    }
                    // Copying a loop header adds a back edge that carries all of the
                    // header's parameters: count them as duplicated work too.
                    let c = cost + cost_of(p) + if is_header(p) { f.block_params(p).len() } else { 0 };
                    let h = headers + is_header(p) as usize;
                    if extend && c <= limit && h <= 1 && p != f.entry && !path.contains(&p) {
                        let mut np = Vec::with_capacity(path.len() + 1);
                        np.push(p);
                        np.extend_from_slice(&path);
                        next.push((np, c, h));
                    }
                }
            }
            frontier = next;
        }
    }
    found
}

/// Duplicates `path.blocks` for the entry edge and repairs SSA for every value the
/// path defines.
fn apply_thread_path(f: &mut IrFunction, path: &ThreadPath) {
    let blocks = &path.blocks;
    let mut map: HashMap<Value, Value> = HashMap::new();
    let clones: Vec<Block> = blocks.iter().map(|_| f.new_block()).collect();
    let mut defined: Vec<(Value, Block)> = Vec::new();
    // Block k's copy sees the copies of blocks 0..=k; a use of a value from a later
    // path block (possible around a loop) keeps the original and is repaired below.
    for (k, &b) in blocks.iter().enumerate() {
        for p in f.block_params(b).to_vec() {
            let np = f.append_block_param(clones[k], f.value_type(p));
            map.insert(p, np);
            defined.push((p, b));
        }
        let insts = f.block_insts(b).to_vec();
        for &i in &insts {
            if let Some(r) = f.inst_result(i) {
                defined.push((r, b));
            }
        }
        clone_insts(f, &insts, &mut map, clones[k]);
    }
    // Chain the copies along the path, then enter the first one from `src`.
    for k in 0..blocks.len() - 1 {
        for slot in 0..2 {
            if edge_of(f, clones[k], slot).map_or(false, |(t, _)| t == blocks[k + 1]) {
                set_edge_target(f, clones[k], slot, clones[k + 1]);
            }
        }
    }
    set_edge_target(f, path.src, path.slot, clones[0]);

    // SSA repair: each value defined on the path now has two definitions.
    let clone_of: HashMap<Block, Block> = blocks.iter().copied().zip(clones.iter().copied()).collect();
    let mut users: HashMap<Value, Vec<Block>> = HashMap::new();
    let def_block: HashMap<Value, Block> = defined.iter().copied().collect();
    for b in f.blocks() {
        for &i in f.block_insts(b) {
            let mut d = f.inst_data(i).clone();
            d.for_each_arg_mut(|v| {
                if let Some(&db) = def_block.get(v) {
                    if db != b {
                        users.entry(*v).or_default().push(b);
                    }
                }
            });
        }
    }
    let vars: Vec<Value> = defined.iter().map(|x| x.0).filter(|v| users.contains_key(v)).collect();
    if vars.is_empty() {
        return;
    }
    let cfg = Cfg::new(f);
    let tys: Vec<IrType> = vars.iter().map(|&v| f.value_type(v)).collect();
    let mut ssa = SsaBuilder::new(f, &cfg, tys);
    for (k, &v) in vars.iter().enumerate() {
        let db = def_block[&v];
        ssa.def(k, db, v);
        ssa.def(k, clone_of[&db], map[&v]);
    }
    let mut repl: HashMap<(Block, Value), Value> = HashMap::new();
    for (k, &v) in vars.iter().enumerate() {
        let mut us = users[&v].clone();
        us.sort_by_key(|b| b.index());
        us.dedup();
        for u in us {
            let r = ssa.read_start(f, k, u);
            repl.insert((u, v), r);
        }
    }
    let all: Vec<Block> = f.blocks().collect();
    for b in all {
        for i in f.block_insts(b).to_vec() {
            f.inst_data_mut(i).for_each_arg_mut(|v| {
                if let Some(&r) = repl.get(&(b, *v)) {
                    *v = r;
                }
            });
        }
    }
}

/// True when every retreating edge (in reverse postorder) targets a dominator.
fn is_reducible(f: &IrFunction) -> bool {
    let cfg = Cfg::new(f);
    cfg.rpo.iter().all(|&b| {
        f.successors(b).into_iter().all(|s| cfg.rpo_idx[s.index()] > cfg.rpo_idx[b.index()] || cfg.dominates(s, b))
    })
}

thread_local! {
    /// Set while the late (post loop optimizer) threading round runs.
    static THREAD_LATE: std::cell::Cell<bool> = std::cell::Cell::new(false);
    /// Size of each function at the start of its current optimization phase.
    static THREAD_BASE: std::cell::RefCell<HashMap<String, usize>> = std::cell::RefCell::new(HashMap::new());
}

fn fn_size(f: &IrFunction) -> usize {
    f.blocks().map(|b| f.block_insts(b).len()).sum()
}

fn set_thread_base(f: &IrFunction) {
    THREAD_BASE.with(|m| m.borrow_mut().insert(f.name.clone(), fn_size(f)));
}

pub fn thread_paths(f: &mut IrFunction, level: u8) -> bool {
    if size_mode() {
        return false;
    }
    let late = THREAD_LATE.with(|c| c.get());
    // Budgets in the spirit of LLVM's jump-threading threshold (6 instructions) and
    // GCC's duplication limit (15 statements per thread), plus an allowance per
    // instruction the copy saves on every execution, and a cap on the function's
    // growth. The values were calibrated on the telemetry program and the benchmark
    // suite: larger budgets thread more paths but measured slower, because every
    // extra copy of a loop latch carries the loop's values through another parallel
    // copy and keeps the pointer-rebasing pass from merging the increments.
    let (base, per_saved, growth) = match level {
        0 => return false,
        1 => (6, 2, 4),
        _ => (15, 4, 2),
    };
    let budget = ThreadBudget { base, per_saved, cross_header: late };
    // Threading may grow the function to at most (1 + 1/growth) times its size at
    // the start of the current phase (scalar cleanup, then again after inlining),
    // net of what the following cleanups fold away.
    let size = fn_size(f);
    let base = THREAD_BASE.with(|m| m.borrow().get(&f.name).copied()).unwrap_or(size);
    let allowance = (base + base / growth + 16).saturating_sub(size);
    let mut used = 0usize;
    let mut changed = false;
    let mut banned: HashSet<(Block, usize, Vec<Block>)> = HashSet::new();
    // Rounds: collect every branch's best path, apply those still valid, repeat
    // (a threading can expose new ones through its copies).
    // Later rounds only revisit branches near what the previous round changed.
    let mut only: Option<HashSet<Block>> = None;
    for _round in 0..16 {
        let cfg = Cfg::new(f);
        let paths = find_thread_paths(f, &cfg, budget, allowance.saturating_sub(used), &banned, only.as_ref());
        if paths.is_empty() {
            break;
        }
        let mut touched: HashSet<Block> = HashSet::new();
        let mut applied = false;
        for path in paths {
            let dup: usize = path.blocks.iter().map(|b| f.block_insts(*b).len()).sum();
            if used + dup > allowance {
                continue;
            }
            // Earlier threads of this round may have changed the region.
            if touched.contains(&path.src) || path.blocks.iter().any(|b| touched.contains(b)) {
                continue;
            }
            match eval_thread_path(f, path.src, path.slot, &path.blocks) {
                Some((_, saved)) if budget.allows(dup, saved) => {}
                _ => continue,
            }
            let backup = f.clone();
            apply_thread_path(f, &path);
            if !is_reducible(f) {
                *f = backup;
                banned.insert((path.src, path.slot, path.blocks.clone()));
                continue;
            }
            touched.insert(path.src);
            touched.extend(path.blocks.iter().copied());
            for b in path.blocks.iter() {
                touched.extend(f.successors(*b));
            }
            used += dup;
            applied = true;
            changed = true;
        }
        if !applied {
            break;
        }
        // Branches whose backward search can reach a changed block: those within a
        // few steps downstream of it (new blocks included).
        let mut near: HashSet<Block> = HashSet::new();
        let mut work: Vec<(Block, u32)> = touched.iter().map(|&b| (b, 0)).collect();
        work.extend((cfg.preds.len()..f.num_blocks()).map(|i| (Block(i as u32), 0)));
        while let Some((b, d)) = work.pop() {
            if near.insert(b) && d < 8 {
                for s in f.successors(b) {
                    work.push((s, d + 1));
                }
            }
        }
        only = Some(near);
    }
    changed
}

// A jump into a block that only tests one of its parameters, or a compare of one:
// `&&`, `||` and value-producing conditions lower to a merge block that receives a
// Bool (or a value compared against a constant) as a parameter and branches on it.
// The predecessor can branch itself instead (tail duplication of the test), even when
// what it passes is not a constant.

pub fn thread_jumps(f: &mut IrFunction) -> bool {
    // Uses of each value outside the instruction that defines a block's test.
    let mut use_count: HashMap<Value, usize> = HashMap::new();
    for b in f.blocks() {
        for &i in f.block_insts(b) {
            let mut d = f.inst_data(i).clone();
            d.for_each_arg_mut(|v| *use_count.entry(*v).or_insert(0) += 1);
        }
    }
    let preds = f.predecessors();
    let mut changed = false;
    let blocks: Vec<Block> = f.blocks().collect();
    for m in blocks {
        if m == f.entry {
            continue;
        }
        let insts = f.block_insts(m).to_vec();
        let (test, term) = match insts.len() {
            1 => (None, insts[0]),
            2 => (Some(insts[0]), insts[1]),
            _ => continue,
        };
        let InstData::Branch { cond, then_blk, then_args, else_blk, else_args } = f.inst_data(term).clone() else { continue };
        if then_blk == m || else_blk == m {
            continue;
        }
        let params = f.block_params(m).to_vec();
        // The optional test must be an Icmp whose only use is the branch.
        if let Some(t) = test {
            let ok = matches!(f.inst_data(t), InstData::Icmp { .. })
                && f.inst_result(t) == Some(cond)
                && use_count.get(&cond).copied().unwrap_or(0) == 1;
            if !ok {
                continue;
            }
        } else if !params.contains(&cond) {
            continue;
        }
        // Every parameter must be used only inside `m` (the test and the branch).
        let mut inside: HashMap<Value, usize> = HashMap::new();
        for &i in &insts {
            let mut d = f.inst_data(i).clone();
            d.for_each_arg_mut(|v| *inside.entry(*v).or_insert(0) += 1);
        }
        if params.iter().any(|p| use_count.get(p).copied().unwrap_or(0) != inside.get(p).copied().unwrap_or(0)) {
            continue;
        }
        for &p in &preds[m.index()] {
            if p == m {
                continue;
            }
            let Some(pt) = f.terminator(p) else { continue };
            let InstData::Jump { target, args } = f.inst_data(pt).clone() else { continue };
            if target != m || args.len() != params.len() {
                continue;
            }
            // Substituting an argument for a parameter must not change its type: a
            // u16 passed into an i16 parameter is compared signed inside `m`.
            if params.iter().zip(&args).any(|(&p, &a)| f.value_type(p) != f.value_type(a)) {
                continue;
            }
            let sub: HashMap<Value, Value> = params.iter().copied().zip(args.iter().copied()).collect();
            let map = |v: Value| *sub.get(&v).unwrap_or(&v);
            let new_cond = if let Some(t) = test {
                let mut d = f.inst_data(t).clone();
                d.for_each_arg_mut(|v| *v = map(*v));
                emit_before_term(f, p, d, IrType::Bool)
            } else {
                map(cond)
            };
            let nb = InstData::Branch {
                cond: new_cond,
                then_blk,
                then_args: then_args.iter().map(|&v| map(v)).collect(),
                else_blk,
                else_args: else_args.iter().map(|&v| map(v)).collect(),
            };
            *f.inst_data_mut(pt) = nb;
            changed = true;
        }
        if changed {
            // The use counts and predecessor lists are stale now; the next cleanup
            // round looks again.
            return true;
        }
    }
    changed
}

// ----------------------------------------------------------------------------------
// Scalar promotion of stack slots (mem2reg / SROA)
// ----------------------------------------------------------------------------------
//
// A stack slot whose address never escapes (every use of its address is the
// address of a Load or Store, possibly through `+ constant`) is split into its
// fields (constant offset, scalar type) and each field becomes an SSA value.
// This is what turns `&$state` passed to a function that was later inlined back
// into registers.
//
// A field read before any write on some path needs the slot's initial contents.
// That is only known in `@main` (when it runs once): the startup code clears
// every static slot, so the initial value is 0. Elsewhere such a slot is left in
// memory.

/// (slot, byte offset) of an address value derived from `StackAddr`.
fn slot_addresses(f: &IrFunction) -> HashMap<Value, (StackSlot, i64)> {
    let mut addr: HashMap<Value, (StackSlot, i64)> = HashMap::new();
    let cfg = Cfg::new(f);
    // RPO visits definitions before uses (except through block params, which never
    // carry a promotable address: such a use makes the slot escape below).
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &cfg.rpo {
            for &i in f.block_insts(b) {
                let Some(r) = f.inst_result(i) else { continue };
                if addr.contains_key(&r) {
                    continue;
                }
                let hit = match f.inst_data(i) {
                    InstData::StackAddr(s) => Some((*s, 0)),
                    InstData::Binary { op: BinOp::Add, lhs, rhs } => match (addr.get(lhs), cst(f, *rhs), addr.get(rhs), cst(f, *lhs)) {
                        (Some(&(s, o)), Some(c), _, _) => Some((s, o + c)),
                        (_, _, Some(&(s, o)), Some(c)) => Some((s, o + c)),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(h) = hit {
                    addr.insert(r, h);
                    changed = true;
                }
            }
        }
    }
    addr
}

pub fn promote_slots(f: &mut IrFunction, zero_init: bool) -> bool {
    use super::function::StackSlot as SS;
    let addr = slot_addresses(f);
    if addr.is_empty() {
        return false;
    }
    let preds = f.predecessors();
    if !preds[f.entry.index()].is_empty() {
        return false;
    }
    // Classify every use of an address value.
    let mut escaped: HashSet<SS> = HashSet::new();
    // field -> type (None once inconsistent)
    let mut fields: HashMap<(SS, i64), IrType> = HashMap::new();
    let mut bad_type: HashSet<SS> = HashSet::new();
    let cfg = Cfg::new(f);
    for b in f.blocks() {
        for &i in f.block_insts(b) {
            let d = f.inst_data(i).clone();
            let note_field = |s: SS, o: i64, ty: IrType, fields: &mut HashMap<(SS, i64), IrType>, bad: &mut HashSet<SS>| {
                match fields.get(&(s, o)) {
                    None => {
                        fields.insert((s, o), ty);
                    }
                    Some(&t) if t == ty => {}
                    Some(&t) if t.width() == ty.width() && is_plain_int(t) && is_plain_int(ty) => {}
                    Some(_) => {
                        bad.insert(s);
                    }
                }
            };
            match &d {
                InstData::Load { space: Space::Ram, addr: a } if addr.contains_key(a) => {
                    let (s, o) = addr[a];
                    let ty = result_ty(f, i);
                    note_field(s, o, ty, &mut fields, &mut bad_type);
                }
                InstData::Store { space: Space::Ram, addr: a, val } if addr.contains_key(a) => {
                    let (s, o) = addr[a];
                    if addr.contains_key(val) {
                        escaped.insert(addr[val].0);
                    }
                    let ty = f.value_type(*val);
                    note_field(s, o, ty, &mut fields, &mut bad_type);
                }
                InstData::Binary { op: BinOp::Add, lhs, rhs }
                    if f.inst_result(i).map_or(false, |r| addr.contains_key(&r))
                        && (cst(f, *lhs).is_some() || cst(f, *rhs).is_some()) => {}
                _ => {
                    let mut d2 = d.clone();
                    d2.for_each_arg_mut(|v| {
                        if let Some(&(s, _)) = addr.get(v) {
                            escaped.insert(s);
                        }
                    });
                }
            }
        }
    }
    // Fields must not overlap and must lie inside the slot.
    let mut by_slot: HashMap<SS, Vec<(i64, IrType)>> = HashMap::new();
    for (&(s, o), &t) in &fields {
        by_slot.entry(s).or_default().push((o, t));
    }
    let mut chosen: Vec<(SS, i64, IrType)> = Vec::new();
    for (s, mut fs) in by_slot {
        if escaped.contains(&s) || bad_type.contains(&s) || f.stack_slot(s).space != Space::Ram {
            continue;
        }
        fs.sort_by_key(|x| x.0);
        let size = f.stack_slot(s).size as i64;
        let ok = fs.iter().enumerate().all(|(k, &(o, t))| {
            let end = o + t.bytes().max(1) as i64;
            o >= 0 && end <= size && fs.get(k + 1).map_or(true, |n| n.0 >= end) && t != IrType::Void
        });
        if ok {
            chosen.extend(fs.into_iter().map(|(o, t)| (s, o, t)));
        }
    }
    if chosen.is_empty() {
        return false;
    }
    chosen.sort_by_key(|x| (x.0 .0, x.1));
    let fid: HashMap<(SS, i64), usize> = chosen.iter().enumerate().map(|(k, &(s, o, _))| ((s, o), k)).collect();
    let nf = chosen.len();

    // Must-be-written analysis: is every read preceded by a write on every path?
    if !zero_init {
        let mut out: HashMap<Block, Vec<bool>> = HashMap::new();
        let mut uninit_read: HashSet<usize> = HashSet::new();
        let mut changed = true;
        while changed {
            changed = false;
            uninit_read.clear();
            for &b in &cfg.rpo {
                let mut cur = if b == f.entry {
                    vec![false; nf]
                } else {
                    let mut c = vec![true; nf];
                    for p in &cfg.preds[b.index()] {
                        if let Some(o) = out.get(p) {
                            for k in 0..nf {
                                c[k] &= o[k];
                            }
                        }
                    }
                    c
                };
                for &i in f.block_insts(b) {
                    match f.inst_data(i) {
                        InstData::Load { addr: a, .. } => {
                            if let Some(&k) = addr.get(a).and_then(|x| fid.get(x)) {
                                if !cur[k] {
                                    uninit_read.insert(k);
                                }
                            }
                        }
                        InstData::Store { addr: a, .. } => {
                            if let Some(&k) = addr.get(a).and_then(|x| fid.get(x)) {
                                cur[k] = true;
                            }
                        }
                        _ => {}
                    }
                }
                if out.get(&b) != Some(&cur) {
                    out.insert(b, cur);
                    changed = true;
                }
            }
        }
        // A field that may be read before this call writes it observes what the
        // previous call left in the static frame: it is promoted too, starting
        // from a load of the slot at entry and written back before each return.
        return promote_fields(f, &addr, chosen, &cfg, &uninit_read);
    }
    promote_fields(f, &addr, chosen, &cfg, &HashSet::new())
}

fn retype_value(f: &mut IrFunction, out: &mut Vec<Inst>, v: Value, ty: IrType) -> Value {
    let vt = f.value_type(v);
    if vt == ty {
        return v;
    }
    let mut put = |f: &mut IrFunction, d: InstData, t: IrType| {
        let (i, r) = f.create_inst(d, t);
        out.push(i);
        r.unwrap()
    };
    if ty.width() == Width::W8 {
        let w = put(f, InstData::Cast { op: CastOp::Zext, arg: v }, IrType::U16);
        put(f, InstData::Cast { op: CastOp::Trunc, arg: w }, ty)
    } else {
        let z = put(f, InstData::Iconst(0), ty);
        put(f, InstData::Binary { op: BinOp::Xor, lhs: v, rhs: z }, ty)
    }
}

/// Rewrites the chosen fields into SSA values. Loads become the value reaching them and
/// stores disappear; block parameters are created on demand by [`SsaBuilder`], so only
/// joins where a field is live and carries different values get one.
fn promote_fields(f: &mut IrFunction, addr: &HashMap<Value, (StackSlot, i64)>, chosen: Vec<(StackSlot, i64, IrType)>, cfg: &Cfg, persist: &HashSet<usize>) -> bool {
    let fid: HashMap<(StackSlot, i64), usize> = chosen.iter().enumerate().map(|(k, &(s, o, _))| ((s, o), k)).collect();
    let tys: Vec<IrType> = chosen.iter().map(|x| x.2).collect();
    let field_of = |a: Value| addr.get(&a).and_then(|x| fid.get(x)).copied();
    let mut ssa = SsaBuilder::new(f, cfg, tys.clone());
    // Create the initial values first: the entry block's list is rebuilt below.
    // Persistent fields start from their slot's contents (loaded through a fresh
    // address, which the rewrite below does not treat as a field access).
    let mut init_code: Vec<Inst> = Vec::new();
    for k in 0..tys.len() {
        if persist.contains(&k) {
            let a = field_addr(f, &mut init_code, &chosen, k);
            let v = mk(f, &mut init_code, InstData::Load { space: Space::Ram, addr: a }, tys[k]);
            ssa.set_init(k, v);
        } else {
            ssa.zero(f, k);
        }
    }
    if !init_code.is_empty() {
        let entry = f.entry;
        let list = f.block_insts_mut(entry);
        let rest = std::mem::take(list);
        *list = init_code;
        list.extend(rest);
    }
    // Pass 1: convert each stored value to its field's type and record the value every
    // block leaves in each field (its last store).
    for &b in &cfg.rpo {
        let insts = f.block_insts(b).to_vec();
        let mut new_list: Vec<Inst> = Vec::with_capacity(insts.len());
        for i in insts {
            if let InstData::Store { addr: a, val, .. } = f.inst_data(i).clone() {
                if let Some(k) = field_of(a) {
                    let v = retype_value(f, &mut new_list, val, tys[k]);
                    if let InstData::Store { val, .. } = f.inst_data_mut(i) {
                        *val = v;
                    }
                    ssa.def(k, b, v);
                }
            }
            new_list.push(i);
        }
        *f.block_insts_mut(b) = new_list;
    }
    // Pass 2: each load takes the last store before it in its block, or the value live
    // into the block; the stores are then dropped, except in blocks that jump into a
    // halt loop (see `write_back_before_halt`).
    let halts = halt_blocks(f);
    let halt_jumpers: HashSet<Block> = cfg
        .rpo
        .iter()
        .copied()
        .filter(|&b| matches!(f.terminator(b).map(|t| f.inst_data(t)), Some(InstData::Jump { target, .. }) if halts.contains(target) && *target != b))
        .collect();
    let mut kept: HashMap<Block, HashSet<usize>> = HashMap::new();
    let mut alias: HashMap<Value, Value> = HashMap::new();
    for &b in &cfg.rpo {
        let mut local: HashMap<usize, Value> = HashMap::new();
        let insts = f.block_insts(b).to_vec();
        let mut new_list: Vec<Inst> = Vec::with_capacity(insts.len());
        for i in insts {
            match f.inst_data(i).clone() {
                InstData::Load { addr: a, .. } if field_of(a).is_some() => {
                    let k = field_of(a).unwrap();
                    let cur = match local.get(&k) {
                        Some(&v) => v,
                        None => ssa.read_start(f, k, b),
                    };
                    let r = f.inst_result(i).unwrap();
                    let ty = f.value_type(r);
                    let v = retype_value(f, &mut new_list, cur, ty);
                    alias.insert(r, v);
                }
                InstData::Return { .. } if !persist.is_empty() => {
                    let mut ks: Vec<usize> = persist.iter().copied().collect();
                    ks.sort();
                    for k in ks {
                        let v = match local.get(&k) {
                            Some(&v) => v,
                            None => ssa.read_start(f, k, b),
                        };
                        let a = field_addr(f, &mut new_list, &chosen, k);
                        let (st, _) = f.create_inst(InstData::Store { space: Space::Ram, addr: a, val: v }, IrType::Void);
                        new_list.push(st);
                    }
                    new_list.push(i);
                }
                InstData::Store { addr: a, val, .. } if field_of(a).is_some() => {
                    local.insert(field_of(a).unwrap(), val);
                    if halt_jumpers.contains(&b) {
                        kept.entry(b).or_default().insert(field_of(a).unwrap());
                        new_list.push(i);
                    }
                }
                _ => new_list.push(i),
            }
        }
        *f.block_insts_mut(b) = new_list;
    }
    for &b in &halt_jumpers {
        kept.entry(b).or_default();
    }
    write_back_before_halt(f, &chosen, &mut ssa, &kept);
    replace_uses(f, &alias);
    true
}

/// Emits the address of promoted field `k` (a fresh value, not a field access).
fn field_addr(f: &mut IrFunction, out: &mut Vec<Inst>, chosen: &[(StackSlot, i64, IrType)], k: usize) -> Value {
    let (ss, off, _) = chosen[k];
    let ptr = IrType::Ptr { space: Space::Ram };
    let base = mk(f, out, InstData::StackAddr(ss), ptr);
    if off == 0 {
        base
    } else {
        let o = mk(f, out, InstData::Iconst(off), IrType::U16);
        mk(f, out, InstData::Binary { op: BinOp::Add, lhs: base, rhs: o }, ptr)
    }
}

/// Blocks that halt the program: they only jump to themselves (`loop * { }`).
fn halt_blocks(f: &IrFunction) -> HashSet<Block> {
    f.blocks()
        .filter(|&b| {
            let insts = f.block_insts(b);
            insts.len() == 1 && f.block_params(b).is_empty() && matches!(f.inst_data(insts[0]), InstData::Jump { target, .. } if *target == b)
        })
        .collect()
}

/// A function's locals at a halt are the program's final state: `loop * { }` halts
/// the program, and the simulator (`--peek`, the r16 result mirror of the last store)
/// and the test harness read RAM there. Promotion therefore leaves RAM exactly as the
/// unpromoted program would at a halt: a block that jumps into the halt loop keeps
/// its own stores to promoted fields (so its last store is still the last one) and
/// first writes back every other promoted field; a conditional edge into the halt
/// loop gets a write-back block of its own.
fn write_back_before_halt(f: &mut IrFunction, chosen: &[(StackSlot, i64, IrType)], ssa: &mut SsaBuilder, kept: &HashMap<Block, HashSet<usize>>) {
    let halts = halt_blocks(f);
    if halts.is_empty() {
        return;
    }
    let store = |f: &mut IrFunction, out: &mut Vec<Inst>, a: Value, v: Value| {
        let (i, _) = f.create_inst(InstData::Store { space: Space::Ram, addr: a, val: v }, IrType::Void);
        out.push(i);
    };
    // Blocks that jump into a halt loop: write back the fields they do not store.
    let mut jumpers: Vec<(&Block, &HashSet<usize>)> = kept.iter().collect();
    jumpers.sort_by_key(|x| x.0.index());
    for (&b, stored) in jumpers {
        let mut pre: Vec<Inst> = Vec::new();
        for k in 0..chosen.len() {
            if !stored.contains(&k) {
                let v = ssa.read_start(f, k, b);
                let a = field_addr(f, &mut pre, chosen, k);
                store(f, &mut pre, a, v);
            }
        }
        // Before the block's own code, but after anything in it that the write-back
        // reads (the entry block starts with the fields' initial constants).
        let mut used: HashSet<Value> = HashSet::new();
        for &i in &pre {
            f.inst_data(i).clone().for_each_arg_mut(|v| {
                used.insert(*v);
            });
        }
        let list = f.block_insts(b).to_vec();
        let at = list.iter().rposition(|&i| f.inst_result(i).map_or(false, |r| used.contains(&r))).map_or(0, |p| p + 1);
        let list = f.block_insts_mut(b);
        let rest = list.split_off(at);
        list.extend(pre);
        list.extend(rest);
    }
    // Conditional edges into a halt loop.
    let preds = f.predecessors();
    for &h in &halts {
        for &p in &preds[h.index()] {
            if p == h || kept.contains_key(&p) || matches!(f.terminator(p).map(|t| f.inst_data(t)), Some(InstData::Jump { .. })) {
                continue;
            }
            let vals: Vec<Value> = (0..chosen.len()).map(|k| ssa.read_end(f, k, p)).collect();
            for slot in 0..2 {
                if edge_of(f, p, slot).map_or(true, |(t, _)| t != h) {
                    continue;
                }
                let e = f.new_block();
                let mut code: Vec<Inst> = Vec::new();
                for k in 0..chosen.len() {
                    let a = field_addr(f, &mut code, chosen, k);
                    store(f, &mut code, a, vals[k]);
                }
                let (j, _) = f.create_inst(InstData::Jump { target: h, args: Vec::new() }, IrType::Void);
                code.push(j);
                *f.block_insts_mut(e) = code;
                set_edge_target(f, p, slot, e);
            }
        }
    }
}

// ----------------------------------------------------------------------------------
// On-demand SSA construction
// ----------------------------------------------------------------------------------

/// SSA construction and repair for a set of "variables" whose definitions are known per
/// block, after Braun, Buchwald, Hack, Leißa, Mallon and Zwinkau, *Simple and Efficient
/// Construction of Static Single Assignment Form* (CC 2013).
///
/// A read at the start of a block with one predecessor forwards to the value at the end
/// of that predecessor; at a join it creates a block parameter, memoizes it (which
/// breaks cycles through loops) and fills one argument per incoming edge. Parameters
/// are only created where a read actually reaches, so the result is pruned; parameters
/// whose arguments all agree are trivial and are folded by the next `cleanup`, which
/// makes the result minimal as well.
///
/// Used by scalar promotion (variables = promoted fields) and by jump threading
/// (variables = values whose defining block was duplicated).
pub struct SsaBuilder {
    entry: Block,
    /// Distinct predecessors of every block, unreachable ones included (they still need
    /// an argument for every new parameter).
    preds: Vec<Vec<Block>>,
    reachable: Vec<bool>,
    tys: Vec<IrType>,
    /// Value a block leaves in a variable (its last local definition).
    end: Vec<HashMap<Block, Value>>,
    /// Memoized value live into a block.
    start: Vec<HashMap<Block, Value>>,
    /// Value a variable has on entry to the function (lazily a zero constant).
    init: Vec<Option<Value>>,
}

impl SsaBuilder {
    pub fn new(f: &IrFunction, cfg: &Cfg, tys: Vec<IrType>) -> SsaBuilder {
        let n = f.num_blocks();
        let mut preds = f.predecessors();
        for p in preds.iter_mut() {
            p.sort_by_key(|b| b.index());
            p.dedup();
        }
        let reachable = (0..n).map(|i| cfg.reachable(Block(i as u32))).collect();
        let nv = tys.len();
        SsaBuilder {
            entry: f.entry,
            preds,
            reachable,
            tys,
            end: vec![HashMap::new(); nv],
            start: vec![HashMap::new(); nv],
            init: vec![None; nv],
        }
    }

    /// Records that block `b` leaves `v` in variable `k` (a later call for the same
    /// block overrides an earlier one).
    pub fn def(&mut self, k: usize, b: Block, v: Value) {
        self.end[k].insert(b, v);
    }

    /// Sets the value variable `k` has on function entry (default: zero).
    pub fn set_init(&mut self, k: usize, v: Value) {
        self.init[k] = Some(v);
    }

    fn zero(&mut self, f: &mut IrFunction, k: usize) -> Value {
        if let Some(v) = self.init[k] {
            return v;
        }
        let v = emit_at_start(f, self.entry, InstData::Iconst(0), self.tys[k]);
        self.init[k] = Some(v);
        v
    }

    /// The value of variable `k` at the end of block `b`.
    pub fn read_end(&mut self, f: &mut IrFunction, k: usize, b: Block) -> Value {
        if let Some(&v) = self.end[k].get(&b) {
            return v;
        }
        self.read_start(f, k, b)
    }

    /// The value of variable `k` on entry to block `b`.
    pub fn read_start(&mut self, f: &mut IrFunction, k: usize, b: Block) -> Value {
        if let Some(&v) = self.start[k].get(&b) {
            return v;
        }
        if b == self.entry || !self.reachable[b.index()] {
            // Unreachable code may read anything; the entry reads the initial value.
            return self.zero(f, k);
        }
        let live: Vec<Block> = self.preds[b.index()].iter().copied().filter(|p| self.reachable[p.index()]).collect();
        if live.len() == 1 && self.preds[b.index()].len() == 1 {
            let v = self.read_end(f, k, live[0]);
            self.start[k].insert(b, v);
            return v;
        }
        let p = f.append_block_param(b, self.tys[k]);
        self.start[k].insert(b, p);
        for pred in self.preds[b.index()].clone() {
            let a = if self.reachable[pred.index()] { self.read_end(f, k, pred) } else { self.zero(f, k) };
            with_args_to(f, pred, b, |args| args.push(a));
        }
        p
    }
}

// ----------------------------------------------------------------------------------
// Whole-program driver: inlining
// ----------------------------------------------------------------------------------

fn callees_of(f: &IrFunction, known: &dyn Fn(&str) -> bool) -> Vec<(Block, Inst, String)> {
    let mut out = Vec::new();
    for b in f.blocks() {
        for &i in f.block_insts(b) {
            if let InstData::Call { callee, .. } = f.inst_data(i) {
                if known(callee) {
                    out.push((b, i, callee.clone()));
                }
            }
        }
    }
    out
}

fn inline_cost(f: &IrFunction) -> usize {
    let mut n = 0;
    for b in f.blocks() {
        for &i in f.block_insts(b) {
            match f.inst_data(i) {
                InstData::Iconst(_) | InstData::StackAddr(_) | InstData::SymbolAddr(_) | InstData::Cast { .. }
                | InstData::Jump { .. } | InstData::Return { .. } => {}
                InstData::Call { .. } | InstData::CallIndirect { .. } => n += 4,
                _ => n += 1,
            }
        }
    }
    n
}

/// Replaces the call `call_inst` (in block `b` of `f`) by the body of `g`.
fn inline_call(f: &mut IrFunction, b: Block, call_inst: Inst, g: &IrFunction) {
    let args = match f.inst_data(call_inst) {
        InstData::Call { args, .. } => args.clone(),
        _ => unreachable!(),
    };
    let slot_base = f.import_stack_slots(g);
    let gcfg = Cfg::new(g);

    // Continuation: everything after the call moves to a new block.
    let insts = f.block_insts(b).to_vec();
    let pos = insts.iter().position(|&i| i == call_inst).unwrap();
    let cont = f.new_block();
    *f.block_insts_mut(cont) = insts[pos + 1..].to_vec();
    f.block_insts_mut(b).truncate(pos);
    let result = f.inst_result(call_inst);
    let cont_param = result.map(|r| {
        let ty = f.value_type(r);
        f.append_block_param(cont, ty)
    });

    // Clone the callee's blocks (parameters keep their declared types, so an
    // argument of a different signedness is still seen as the callee declared it).
    let mut bmap: HashMap<Block, Block> = HashMap::new();
    let mut vmap: HashMap<Value, Value> = HashMap::new();
    for &gb in &gcfg.rpo {
        let nb = f.new_block();
        bmap.insert(gb, nb);
        for &p in g.block_params(gb) {
            let np = f.append_block_param(nb, g.value_type(p));
            vmap.insert(p, np);
        }
    }
    for &gb in &gcfg.rpo {
        let nb = bmap[&gb];
        for &gi in g.block_insts(gb) {
            let mut d = g.inst_data(gi).clone();
            d.for_each_arg_mut(|v| *v = vmap[v]);
            let d = match d {
                InstData::StackAddr(s) => InstData::StackAddr(super::function::StackSlot(s.0 + slot_base)),
                InstData::LoadSlot { slot } => InstData::LoadSlot { slot: super::function::StackSlot(slot.0 + slot_base) },
                InstData::StoreSlot { slot, val } => {
                    InstData::StoreSlot { slot: super::function::StackSlot(slot.0 + slot_base), val }
                }
                InstData::Jump { target, args } => InstData::Jump { target: bmap[&target], args },
                InstData::Branch { cond, then_blk, then_args, else_blk, else_args } => InstData::Branch {
                    cond,
                    then_blk: bmap[&then_blk],
                    then_args,
                    else_blk: bmap[&else_blk],
                    else_args,
                },
                InstData::Return { val } => {
                    let mut a = Vec::new();
                    if let Some(cp) = cont_param {
                        let ty = f.value_type(cp);
                        let v = match val {
                            Some(v) if f.value_type(v).width() == ty.width() => v,
                            Some(v) => {
                                // Width mismatch (should not happen): convert explicitly.
                                let vt = f.value_type(v);
                                let op = if vt.width() == Width::W16 {
                                    CastOp::Trunc
                                } else if vt.is_signed() {
                                    CastOp::Sext
                                } else {
                                    CastOp::Zext
                                };
                                f.append_inst(nb, InstData::Cast { op, arg: v }, ty).unwrap()
                            }
                            None => f.append_inst(nb, InstData::Iconst(0), ty).unwrap(),
                        };
                        a.push(v);
                    }
                    InstData::Jump { target: cont, args: a }
                }
                other => other,
            };
            let ty = g.inst_result(gi).map(|v| g.value_type(v)).unwrap_or(IrType::Void);
            if let (Some(old), Some(new)) = (g.inst_result(gi), f.append_inst(nb, d, ty)) {
                vmap.insert(old, new);
            }
        }
    }
    f.append_inst(b, InstData::Jump { target: bmap[&g.entry], args }, IrType::Void);
    if let (Some(r), Some(cp)) = (result, cont_param) {
        let mut alias = HashMap::new();
        alias.insert(r, cp);
        replace_uses(f, &alias);
    }
}

/// Optimizes a whole program: per-function cleanup, bottom-up inlining, then the
/// loop optimizer on what remains. Functions that end up with no callers are dropped.
pub fn run_program(funcs: Vec<IrFunction>) -> HashMap<String, IrFunction> {
    let level = opt_level();
    let reentered = funcs.iter().any(|f| {
        f.blocks().any(|b| {
            f.block_insts(b).iter().any(|&i| match f.inst_data(i) {
                InstData::Call { callee, .. } => callee == "@main",
                InstData::SymbolAddr(s) => s == "@main",
                _ => false,
            })
        })
    });
    MAIN_REENTERED.store(reentered, std::sync::atomic::Ordering::Relaxed);
    super::interp::tv_begin(&funcs);
    let mut map: HashMap<String, IrFunction> = HashMap::new();
    let mut names: Vec<String> = Vec::new();
    for f in funcs {
        names.push(f.name.clone());
        map.insert(f.name.clone(), prepare(f, level));
    }
    if level >= 1 && !skip("inline") {
        inline_program(&mut map, &names);
    }
    let mut out = HashMap::new();
    for n in &names {
        if let Some(f) = map.remove(n) {
            out.insert(n.clone(), finish(f, level));
        }
    }
    out
}

fn inline_program(map: &mut HashMap<String, IrFunction>, names: &[String]) {
    let known: HashSet<String> = names.iter().cloned().collect();
    let is_known = |n: &str| known.contains(n);

    // Call graph facts.
    let mut calls: HashMap<String, Vec<String>> = HashMap::new();
    let mut sites: HashMap<String, usize> = HashMap::new();
    let mut pinned: HashSet<String> = HashSet::new();
    for n in names {
        let f = &map[n];
        let cs = callees_of(f, &is_known);
        for (_, _, c) in &cs {
            *sites.entry(c.clone()).or_insert(0) += 1;
        }
        calls.insert(n.clone(), cs.into_iter().map(|c| c.2).collect());
        for b in f.blocks() {
            for &i in f.block_insts(b) {
                if let InstData::SymbolAddr(s) = f.inst_data(i) {
                    if known.contains(s) {
                        pinned.insert(s.clone());
                    }
                }
            }
        }
        if n == "@main" || n.starts_with("__isr_") || !known.contains("@main") {
            pinned.insert(n.clone());
        }
    }
    // Recursive functions (any cycle through the function) are never inlined.
    let reaches_self = |start: &str| -> bool {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut work: Vec<&str> = calls[start].iter().map(|s| s.as_str()).collect();
        while let Some(x) = work.pop() {
            if x == start {
                return true;
            }
            if seen.insert(x) {
                work.extend(calls[x].iter().map(|s| s.as_str()));
            }
        }
        false
    };
    let recursive: HashSet<String> = names.iter().filter(|n| reaches_self(n)).cloned().collect();

    // Callee-first order.
    let mut order: Vec<String> = Vec::new();
    let mut state: HashMap<&str, u8> = HashMap::new();
    for n in names {
        let mut stack: Vec<(&str, usize)> = vec![(n.as_str(), 0)];
        if state.contains_key(n.as_str()) {
            continue;
        }
        state.insert(n.as_str(), 1);
        while let Some((x, k)) = stack.pop() {
            if k < calls[x].len() {
                stack.push((x, k + 1));
                let c = calls[x][k].as_str();
                if !state.contains_key(c) {
                    state.insert(c, 1);
                    stack.push((c, 0));
                }
            } else {
                order.push(x.to_string());
            }
        }
    }

    let mut inlined_everywhere: HashSet<String> = HashSet::new();
    for n in &order {
        let mut f = map.remove(n).unwrap();
        let mut budget = 64;
        loop {
            let mut did = false;
            for (b, i, c) in callees_of(&f, &is_known) {
                if c == *n || recursive.contains(&c) || c == "@main" || c.starts_with("__isr_") {
                    continue;
                }
                let g = &map[&c];
                let single = sites.get(&c).copied().unwrap_or(0) == 1 && !pinned.contains(&c);
                // -O3 trades size for speed: inline callees up to ten times larger.
                let small = inline_cost(g) <= if opt_level() >= 3 { 64 } else { 6 };
                if !(single || small) || f.num_insts() > 6000 {
                    continue;
                }
                inline_call(&mut f, b, i, g);
                if !pinned.contains(&c) {
                    inlined_everywhere.insert(c.clone());
                }
                did = true;
                break;
            }
            budget -= 1;
            if !did || budget == 0 {
                break;
            }
        }
        check(&f, "inline");
        set_thread_base(&f);
        let f = cleanup(f);
        map.insert(n.clone(), f);
    }
    // Keep what is still reachable from the roots through the remaining calls.
    let _ = inlined_everywhere;
    let mut live: HashSet<String> = HashSet::new();
    let mut work: Vec<String> = pinned.iter().cloned().collect();
    while let Some(x) = work.pop() {
        if !live.insert(x.clone()) {
            continue;
        }
        if let Some(f) = map.get(&x) {
            for (_, _, c) in callees_of(f, &is_known) {
                work.push(c);
            }
        }
    }
    map.retain(|n, _| live.contains(n));
}
