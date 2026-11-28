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

//! Runtime support routines: division, software multiply and the Q8.8
//! fixed-point helpers. Each is emitted at most once, only when called, and
//! advertises exactly which registers it overwrites so callers keep everything
//! else in registers across the call.

use super::isel::{mask, Features};
use super::model::Pass1Inst;

/// Registers a runtime routine may overwrite (arguments/results included).
pub fn clobbers(name: &str, _feat: &Features) -> u32 {
    match name {
        "__udivmodqi4" => mask(&[23, 24, 25]),
        "__divmodqi4" => mask(&[21, 22, 23, 24, 25]),
        "__udivmodhi4" => mask(&[21, 24, 25, 26, 27]),
        "__divmodhi4" => mask(&[20, 21, 22, 23, 24, 25, 26, 27]),
        "__mulqi3" => mask(&[22, 23, 24]),
        "__mulhi3" => mask(&[18, 20, 21, 22, 23, 24, 25]),
        "@__fmul16" => mask(&[0, 18, 19, 20, 21, 22, 23, 24, 25, 26]),
        "@__fdiv16" => mask(&[18, 19, 20, 21, 22, 23, 24, 25, 26]),
        _ => 0xFFFF_FFFF,
    }
}

/// Other routines a routine calls.
pub fn deps(name: &str) -> &'static [&'static str] {
    match name {
        "__divmodqi4" => &["__udivmodqi4"],
        "__divmodhi4" => &["__udivmodhi4"],
        _ => &[],
    }
}

struct Asm {
    o: Vec<Pass1Inst>,
}

impl Asm {
    fn w(&mut self, x: u16) {
        self.o.push(Pass1Inst::Op(x));
    }
    fn lbl(&mut self, s: &str) {
        self.o.push(Pass1Inst::Label(s.to_string()));
    }
    fn rr(&mut self, op: u16, d: u16, r: u16) {
        self.w(op | (d << 4) | ((r & 0x10) << 5) | (r & 0x0F));
    }
    fn add(&mut self, d: u16, r: u16) { self.rr(0x0C00, d, r) }
    fn adc(&mut self, d: u16, r: u16) { self.rr(0x1C00, d, r) }
    fn sub(&mut self, d: u16, r: u16) { self.rr(0x1800, d, r) }
    fn sbc(&mut self, d: u16, r: u16) { self.rr(0x0800, d, r) }
    fn cp(&mut self, d: u16, r: u16) { self.rr(0x1400, d, r) }
    fn cpc(&mut self, d: u16, r: u16) { self.rr(0x0400, d, r) }
    fn eor(&mut self, d: u16, r: u16) { self.rr(0x2400, d, r) }
    fn or(&mut self, d: u16, r: u16) { self.rr(0x2800, d, r) }
    fn mov(&mut self, d: u16, r: u16) { self.rr(0x2C00, d, r) }
    fn rol(&mut self, d: u16) { self.adc(d, d) }
    fn lsl(&mut self, d: u16) { self.add(d, d) }
    fn ldi(&mut self, d: u16, k: u16) {
        self.w(0xE000 | ((k & 0xF0) << 4) | ((d - 16) << 4) | (k & 0x0F));
    }
    fn sbci(&mut self, d: u16, k: u16) {
        self.w(0x4000 | ((k & 0xF0) << 4) | ((d - 16) << 4) | (k & 0x0F));
    }
    fn com(&mut self, d: u16) { self.w(0x9400 | (d << 4)) }
    fn neg(&mut self, d: u16) { self.w(0x9401 | (d << 4)) }
    fn lsr(&mut self, d: u16) { self.w(0x9406 | (d << 4)) }
    fn ror(&mut self, d: u16) { self.w(0x9407 | (d << 4)) }
    fn dec(&mut self, d: u16) { self.w(0x940A | (d << 4)) }
    fn bst(&mut self, r: u16, b: u16) { self.w(0xFA00 | (r << 4) | b) }
    fn sbrc(&mut self, r: u16, b: u16) { self.w(0xFC00 | (r << 4) | b) }
    fn sbrs(&mut self, r: u16, b: u16) { self.w(0xFE00 | (r << 4) | b) }
    fn ret(&mut self) { self.w(0x9508) }
    fn rjmp(&mut self, l: &str) { self.o.push(Pass1Inst::RJumpL(l.to_string())) }
    fn rcall(&mut self, l: &str) { self.o.push(Pass1Inst::RCallL(l.to_string())) }
    /// Branch if SREG bit set / clear.
    fn brbs(&mut self, bit: u8, l: &str) { self.o.push(Pass1Inst::BrbsL(bit, l.to_string())) }
    fn brbc(&mut self, bit: u8, l: &str) { self.o.push(Pass1Inst::BrbcL(bit, l.to_string())) }
    /// 16-bit two's-complement negate of hi:lo (hi must be r16+).
    fn neg16(&mut self, lo: u16, hi: u16) {
        self.com(hi);
        self.neg(lo);
        self.sbci(hi, 0xFF);
    }
}

/// Emits the named runtime routine.
pub fn emit(name: &str) -> Vec<Pass1Inst> {
    let mut a = Asm { o: Vec::new() };
    match name {
        // r24 / r22 -> quotient r24, remainder r25. Clobbers r23.
        "__udivmodqi4" => {
            a.lbl("__udivmodqi4");
            a.sub(25, 25);
            a.ldi(23, 9);
            a.rjmp("__udivmodqi4_ep");
            a.lbl("__udivmodqi4_loop");
            a.rol(25);
            a.cp(25, 22);
            a.brbs(0, "__udivmodqi4_ep");
            a.sub(25, 22);
            a.lbl("__udivmodqi4_ep");
            a.rol(24);
            a.dec(23);
            a.brbc(1, "__udivmodqi4_loop");
            a.com(24);
            a.ret();
        }
        // Signed: quotient sign = sign(a)^sign(b), remainder sign = sign(a).
        "__divmodqi4" => {
            a.lbl("__divmodqi4");
            a.bst(24, 7);
            a.mov(21, 24);
            a.eor(21, 22);
            a.sbrc(24, 7);
            a.neg(24);
            a.sbrc(22, 7);
            a.neg(22);
            a.rcall("__udivmodqi4");
            a.brbc(6, "__divmodqi4_1");
            a.neg(25);
            a.lbl("__divmodqi4_1");
            a.sbrc(21, 7);
            a.neg(24);
            a.ret();
        }
        // r24:r25 / r22:r23 -> quotient r24:r25, remainder r26:r27. Clobbers r21.
        "__udivmodhi4" => {
            a.lbl("__udivmodhi4");
            a.sub(26, 26);
            a.sub(27, 27);
            a.ldi(21, 17);
            a.rjmp("__udivmodhi4_ep");
            a.lbl("__udivmodhi4_loop");
            a.rol(26);
            a.rol(27);
            a.cp(26, 22);
            a.cpc(27, 23);
            a.brbs(0, "__udivmodhi4_ep");
            a.sub(26, 22);
            a.sbc(27, 23);
            a.lbl("__udivmodhi4_ep");
            a.rol(24);
            a.rol(25);
            a.dec(21);
            a.brbc(1, "__udivmodhi4_loop");
            a.com(24);
            a.com(25);
            a.ret();
        }
        "__divmodhi4" => {
            a.lbl("__divmodhi4");
            a.bst(25, 7);
            a.mov(20, 25);
            a.eor(20, 23);
            a.brbc(6, "__divmodhi4_1");
            a.neg16(24, 25);
            a.lbl("__divmodhi4_1");
            a.sbrs(23, 7);
            a.rjmp("__divmodhi4_2");
            a.neg16(22, 23);
            a.lbl("__divmodhi4_2");
            a.rcall("__udivmodhi4");
            a.brbc(6, "__divmodhi4_3");
            a.neg16(26, 27);
            a.lbl("__divmodhi4_3");
            a.sbrs(20, 7);
            a.ret();
            a.neg16(24, 25);
            a.ret();
        }
        // r24 * r22 -> r24 (low byte; valid for signed and unsigned).
        "__mulqi3" => {
            a.lbl("__mulqi3");
            a.mov(23, 24);
            a.eor(24, 24);
            a.lbl("__mulqi3_loop");
            a.sbrc(22, 0);
            a.add(24, 23);
            a.lsl(23);
            a.lsr(22);
            a.brbc(1, "__mulqi3_loop");
            a.ret();
        }
        // r24:r25 * r22:r23 -> r24:r25.
        "__mulhi3" => {
            a.lbl("__mulhi3");
            a.mov(20, 24);
            a.mov(21, 25);
            a.eor(24, 24);
            a.eor(25, 25);
            a.lbl("__mulhi3_loop");
            a.sbrs(22, 0);
            a.rjmp("__mulhi3_skip");
            a.add(24, 20);
            a.adc(25, 21);
            a.lbl("__mulhi3_skip");
            a.lsl(20);
            a.rol(21);
            a.lsr(23);
            a.ror(22);
            a.mov(18, 22);
            a.or(18, 23);
            a.brbc(1, "__mulhi3_loop");
            a.ret();
        }
        _ => {}
    }
    a.o
}

/// Signed Q8.8 multiply and divide (`@__fmul16`, `@__fdiv16`): arguments in
/// r24:r25 and r22:r23, result in r24:r25.
pub fn fixed_point_runtime() -> Vec<Pass1Inst> {
    let mut o: Vec<Pass1Inst> = Vec::new();
    let rr = |op: u16, d: u8, r: u8| -> u16 {
        op | ((d as u16) << 4) | (((r & 0x10) as u16) << 5) | (r & 0x0F) as u16
    };
    macro_rules! op { ($w:expr) => { o.push(Pass1Inst::Op($w)); } }
    macro_rules! lbl { ($s:expr) => { o.push(Pass1Inst::Label($s.to_string())); } }
    macro_rules! rjmp { ($s:expr) => { o.push(Pass1Inst::RJumpL($s.to_string())); } }
    macro_rules! abs16 {
        ($lo:expr, $hi:expr, $skip:expr) => {{
            op!(0xFE00 | (($hi as u16) << 4) | 7); // SBRS hi,7
            rjmp!($skip);
            op!(0x9400 | (($hi as u16) << 4)); // COM hi
            op!(0x9401 | (($lo as u16) << 4)); // NEG lo
            op!(0x4F0F | ((($hi - 16) as u16) << 4)); // SBCI hi,0xFF
            lbl!($skip);
        }};
    }
    macro_rules! cneg16 {
        ($lo:expr, $hi:expr, $sign:expr, $skip:expr) => {{
            op!(0xFE00 | (($sign as u16) << 4) | 7); // SBRS sign,7
            rjmp!($skip);
            op!(0x9400 | (($hi as u16) << 4));
            op!(0x9401 | (($lo as u16) << 4));
            op!(0x4F0F | ((($hi - 16) as u16) << 4));
            lbl!($skip);
        }};
    }

    // @__fmul16: a = r24:r25, b = r22:r23, product bytes p0..p3 = r18..r21, sign = r26.
    lbl!("@__fmul16");
    op!(rr(0x2C00, 26, 25));
    op!(rr(0x2400, 26, 23));
    abs16!(24u8, 25u8, "__fmul16_absa");
    abs16!(22u8, 23u8, "__fmul16_absb");
    op!(rr(0x9C00, 24, 22)); // mul a0,b0
    op!(rr(0x2C00, 18, 0));
    op!(rr(0x2C00, 19, 1));
    op!(rr(0x9C00, 25, 23)); // mul a1,b1
    op!(rr(0x2C00, 20, 0));
    op!(rr(0x2C00, 21, 1));
    op!(rr(0x9C00, 24, 23)); // mul a0,b1
    op!(rr(0x0C00, 19, 0));
    op!(rr(0x1C00, 20, 1));
    op!(rr(0x2400, 0, 0));
    op!(rr(0x1C00, 21, 0));
    op!(rr(0x9C00, 25, 22)); // mul a1,b0
    op!(rr(0x0C00, 19, 0));
    op!(rr(0x1C00, 20, 1));
    op!(rr(0x2400, 0, 0));
    op!(rr(0x1C00, 21, 0));
    op!(0x2411); // clr r1
    op!(rr(0x2C00, 24, 19));
    op!(rr(0x2C00, 25, 20));
    cneg16!(24u8, 25u8, 26u8, "__fmul16_sgn");
    op!(0x9508);

    // @__fdiv16: q0=r24, q1=r25, d=r22:r23, q2=r18, rem=r19:r20, cnt=r21, sign=r26.
    lbl!("@__fdiv16");
    op!(rr(0x2C00, 26, 25));
    op!(rr(0x2400, 26, 23));
    abs16!(24u8, 25u8, "__fdiv16_absa");
    abs16!(22u8, 23u8, "__fdiv16_absb");
    op!(rr(0x2C00, 18, 25));
    op!(rr(0x2C00, 25, 24));
    op!(rr(0x2400, 24, 24));
    op!(rr(0x2400, 19, 19));
    op!(rr(0x2400, 20, 20));
    op!(0xE000 | (1 << 8) | (((21 - 16) as u16) << 4) | 8); // ldi r21, 24
    lbl!("__fdiv16_loop");
    op!(rr(0x0C00, 24, 24));
    op!(rr(0x1C00, 25, 25));
    op!(rr(0x1C00, 18, 18));
    op!(rr(0x1C00, 19, 19));
    op!(rr(0x1C00, 20, 20));
    op!(rr(0x1400, 19, 22));
    op!(rr(0x0400, 20, 23));
    o.push(Pass1Inst::BrbsL(0, "__fdiv16_skip".to_string()));
    op!(rr(0x1800, 19, 22));
    op!(rr(0x0800, 20, 23));
    op!(0x6001 | (((24 - 16) as u16) << 4)); // ori q0,1
    lbl!("__fdiv16_skip");
    op!(0x940A | ((21u16) << 4));
    o.push(Pass1Inst::BrbcL(1, "__fdiv16_loop".to_string()));
    cneg16!(24u8, 25u8, 26u8, "__fdiv16_sgn");
    op!(0x9508);

    o
}
