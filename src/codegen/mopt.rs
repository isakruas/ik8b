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

//! Machine-level rewrites that run on virtual registers, before allocation.

use super::mir::*;

/// `t = x >> 1` followed by a branch on bit 0 of `x`: the shift already left
/// that bit in the carry flag, so branch on carry instead. `x` then dies at the
/// copy and the allocator folds `t` onto it (the classic CRC/LFSR inner loop).
fn carry_branches(mf: &mut MFunc) {
    let n = mf.insts.len();
    for i in 0..n {
        let (r, set, t, f) = match &mf.insts[i] {
            MI::BrSkip { skip: Skip::RegBit { r, bit: 0, set }, t, f } => (*r, *set, *t, *f),
            _ => continue,
        };
        // Nearest flag-writing instruction above the branch, same block.
        let mut j = i;
        let mut found = None;
        while j > 0 {
            j -= 1;
            let inst = &mf.insts[j];
            if matches!(inst, MI::Label(_)) || inst.is_terminator() {
                break;
            }
            let mut defines_r = false;
            inst.operands(&mut |o| match o {
                Opnd::Byte(b, Role::Def | Role::UseDef, _) => defines_r |= b.norm() == r.norm(),
                Opnd::Word(u, Role::Def | Role::UseDef, _) => {
                    defines_r |= lo(u) == r.norm() || hi(u) == r.norm()
                }
                _ => {}
            });
            if matches!(inst, MI::Call { .. } | MI::ParCopy(_) | MI::Raw { .. }) || defines_r {
                break;
            }
            if inst.writes_flags() {
                found = Some(j);
                break;
            }
        }
        let Some(j) = found else { continue };
        let ok = match &mf.insts[j] {
            // 16-bit: movw t, x ; lsr/asr t.hi ; ror t.lo
            MI::R1(Op1::Ror, b) if j >= 2 => match (&mf.insts[j - 1], &mf.insts[j - 2]) {
                (MI::R1(Op1::Lsr | Op1::Asr, bh), MI::Movw(tu, xu)) => {
                    lo(*tu) == b.norm() && hi(*tu) == bh.norm() && lo(*xu) == r.norm() && tu != xu
                }
                _ => false,
            },
            // 8-bit: mov t, x ; lsr/asr t
            MI::R1(Op1::Lsr | Op1::Asr, b) if j >= 1 => match &mf.insts[j - 1] {
                MI::RR(Op2::Mov, d, s) => d.norm() == b.norm() && s.norm() == r.norm() && d.norm() != s.norm(),
                _ => false,
            },
            _ => false,
        };
        if ok {
            mf.insts[i] = MI::Br { cc: CC { bit: 0, set }, t, f };
        }
    }
}

pub fn run(mf: &mut MFunc) {
    carry_branches(mf);
}
