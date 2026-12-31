//! MMX values stay in the canonical x87 image, so x87 value exits, FXSAVE
//! and fault recovery need no second copy. Lane operations run at XMM width
//! on zero-extended operands.
use super::{A, integer, madd_bytes, packed_shift};
use crate::{
    asm::Label,
    encode::{
        self as a,
        Arr::{self, *},
        Logic, Narrowing, Permute, Reg,
        Size::{W, X},
        VMem, VReg,
    },
    executor::amd64::{
        abi::{pinned, r, xmm},
        lower::Lower,
    },
    translate::front::amd64::{Instruction, K, M, gpr},
};
use adv_cpu_core::amd64::Amd64State;
use std::mem::offset_of;

// The memory source arrives in v1, the packed helpers use v0 and v2-v4, and
// a unit can hold floating-point bounds in v6-v7.
const S: VReg = VReg::new(1);
const D: VReg = VReg::new(5);
// Address and transfer sequences preserve x2-x4.
const REGS: Reg = r(2);
const STATUS: Reg = r(3);
const STATE: Reg = r(4);

const SLOTS: u32 = offset_of!(Amd64State, x87_regs) as u32;
const STATUS_WORD: u32 = offset_of!(Amd64State, x87_status) as u32;
const TAG_WORD: u32 = offset_of!(Amd64State, x87_tag) as u32;

const fn slot(n: usize) -> i32 {
    (n * size_of::<adv_cpu_core::X87Register>()) as i32
}

fn selected(i: &Instruction) -> bool {
    i.mnemonic() == M::Emms || i.op0_register().is_mm() || i.op1_register().is_mm()
}

impl Lower<'_> {
    /// Memory faults leave through the ordinary replay edge before any store
    /// to the x87 image. A pending x87 exception takes the exact exit first.
    pub fn mmx(&mut self, i: &Instruction, exact: Label) -> bool {
        if !selected(i) {
            return false;
        }
        let op = i.mnemonic();
        // The entry frame keeps the state pointer at the stack top.
        self.a.emit_all(&[
            a::ldr(X, STATE, Reg::ZR, 0),
            a::ldrh(STATUS, STATE, STATUS_WORD),
            a::and_imm(W, r(5), STATUS, 0x80),
        ]);
        self.a.cbz(W, true, r(5), exact);
        if op == M::Emms {
            self.a
                .emit_all(&[a::movz(W, r(0), 0xffff, 0), a::strh(r(0), STATE, TAG_WORD)]);
            return true;
        }
        let enter = [
            a::bfi(W, STATUS, Reg::ZR, 11, 3),
            a::strh(STATUS, STATE, STATUS_WORD),
            a::strh(Reg::ZR, STATE, TAG_WORD),
        ];
        self.a.emit(a::add_imm(X, REGS, STATE, SLOTS, false));
        let (dest, source) = (i.op0_register(), i.op1_register());
        if dest.is_mm() {
            self.mmx_result(i, exact);
            let at = slot(dest.number());
            self.a.emit_all(&[
                a::vstur(VMem::D, D, REGS, at),
                a::movz(W, r(0), 0xffff, 0),
                a::sturh(r(0), REGS, at + 8),
            ]);
        } else {
            let from = slot(source.number());
            let size = if op == M::Movd { W } else { X };
            if i.op0_kind() == K::Memory {
                let bytes = if op == M::Movd { 4 } else { 8 };
                self.a.emit(a::ldur(size, r(1), REGS, from));
                self.address(i);
                self.memory(r(1), bytes, true, self.proven(i, bytes));
                let access = self.accesses.last_mut().unwrap();
                access.next = Some(i.next_ip());
                access.commit = Some(enter);
            } else if dest.is_xmm() {
                self.a
                    .emit(a::vldur(VMem::D, xmm(dest.number()), REGS, from));
            } else {
                self.a
                    .emit(a::ldur(size, pinned(gpr(dest).index), REGS, from));
            }
        }
        self.a.emit_all(&enter);
        true
    }

    /// Leave the new significand in the low half of `D`.
    fn mmx_result(&mut self, i: &Instruction, exact: Label) {
        let op = i.mnemonic();
        let source = i.op1_register();
        let count = (i.op1_kind() == K::Immediate8).then(|| u32::from(i.immediate8()));
        let s = if source.is_mm() {
            self.a
                .emit(a::vldur(VMem::D, S, REGS, slot(source.number())));
            S
        } else if source.is_gpr() {
            let size = if op == M::Movd { W } else { X };
            self.a
                .emit(a::fmov_to_v(size, S, pinned(gpr(source).index)));
            S
        } else if count.is_some() {
            A
        } else {
            self.vector_source(
                i,
                if source.is_xmm() {
                    8
                } else {
                    i.memory_size().size() as u32
                },
                false,
            )
        };
        if matches!(op, M::Movd | M::Movq | M::Movdq2q) {
            self.a.emit(a::vmov(false, D, s));
            return;
        }
        let a = &mut self.a;
        a.emit(a::vldur(VMem::D, D, REGS, slot(i.op0_register().number())));
        if let Some((op, arr)) = integer(op) {
            a.emit(a::vsame(op, arr, D, D, s));
            return;
        }
        match op {
            M::Psllw
            | M::Pslld
            | M::Psllq
            | M::Psrlw
            | M::Psrld
            | M::Psrlq
            | M::Psraw
            | M::Psrad => packed_shift(a, op, D, s, count),
            M::Pand => a.emit(a::vlogic(Logic::And, false, D, D, s)),
            M::Pandn => a.emit(a::vlogic(Logic::Bic, false, D, s, D)),
            M::Por => a.emit(a::vlogic(Logic::Orr, false, D, D, s)),
            M::Pxor => a.emit(a::vlogic(Logic::Eor, false, D, D, s)),
            M::Pmulhw | M::Pmulhuw => a.emit_all(&[
                a::vmull(op == M::Pmulhw, H4, A, D, s),
                a::vshrn(H4, D, A, 16),
            ]),
            M::Pmaddubsw => madd_bytes(a, D, s),
            M::Packuswb => a.emit_all(&[
                a::vins(3, D, 1, s, 0),
                a::vnarrow(Narrowing::Sqxtun, B8, D, D),
            ]),
            M::Punpcklbw | M::Punpckhbw => a.emit(interleave(op == M::Punpckhbw, B8, s)),
            M::Punpcklwd | M::Punpckhwd => a.emit(interleave(op == M::Punpckhwd, H4, s)),
            M::Punpckldq | M::Punpckhdq => a.emit(interleave(op == M::Punpckhdq, S2, s)),
            // Decoding admits no other form.
            _ => a.b(exact),
        }
    }
}

fn interleave(high: bool, arr: Arr, s: VReg) -> u32 {
    let op = if high { Permute::Zip2 } else { Permute::Zip1 };
    a::vpermute(op, arr, D, D, s)
}
