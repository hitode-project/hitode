//! x19..x26 keep the stack, accumulator and integer argument registers of
//! both ABIs live. Other GPRs and vector destinations commit in Amd64State.
//! x10 always holds the complete architectural RFLAGS at fault sites.
use crate::{
    asm::Asm,
    encode::{self as a, Index, Reg, Size::X},
};
use adv_cpu_core::amd64::Amd64State;
use std::mem::offset_of;

pub(super) const fn r(n: u8) -> Reg {
    Reg::new(n)
}

// Native return codes in x0. Only the first instruction after the entry
// counter increment can replay a RIP already charged by this unit.
pub(super) const REPLAY: u64 = 1;
pub(super) const SIMD_VALUE: u64 = 2;
pub(super) const COUNTED: u64 = 4;

pub(super) const FUEL: Reg = r(9);
pub(super) const FLAGS: Reg = r(10);
pub(super) const G: Reg = r(11);
pub(super) const EA: Reg = r(12);
pub(super) const OFF: Reg = r(13);
pub(super) const PTR: Reg = r(14);
pub(super) const BASE: Reg = r(27);
pub(super) const STATE: Reg = r(28);
pub(super) const RUN: Reg = r(29);
pub(super) const RSP: Reg = r(22);
pub(super) const HOT: [usize; 8] = [0, 1, 2, 4, 6, 7, 8, 9];
const SP: Reg = Reg::ZR;
pub(super) const RIP: u32 = offset_of!(Amd64State, rip) as u32;
const RFLAGS: u32 = offset_of!(Amd64State, rflags) as u32;

pub(super) fn pinned(index: usize) -> Option<Reg> {
    HOT.iter()
        .position(|&i| i == index)
        .map(|n| r(19 + n as u8))
}

pub(super) fn imm(a: &mut Asm, rd: Reg, value: u64) {
    a.emit(a::movz(X, rd, value as u16, 0));
    for shift in [16, 32, 48] {
        let part = (value >> shift) as u16;
        if part != 0 {
            a.emit(a::movk(X, rd, part, shift))
        }
    }
}

pub(super) fn transfer(a: &mut Asm, load: bool) {
    let op = if load { a::ldr } else { a::str };
    for (n, &index) in HOT.iter().enumerate() {
        a.emit(op(X, r(19 + n as u8), STATE, index as u32 * 8));
    }
    a.emit(op(X, FLAGS, STATE, RFLAGS));
}

pub(super) fn enter(a: &mut Asm, guest: u64) {
    for n in (19..=29).step_by(2) {
        a.emit(a::stp(X, Index::Pre, r(n), r(n + 1), SP, -16));
    }
    a.emit_all(&[
        a::mov(X, STATE, r(0)),
        a::mov(X, RUN, r(1)),
        a::mov(X, BASE, r(2)),
        a::mov(X, FUEL, r(3)),
    ]);
    imm(a, G, guest);
    transfer(a, true);
}

pub(super) fn leave(a: &mut Asm) {
    transfer(a, false);
    a.emit(a::str(X, r(8), STATE, RIP));
    for n in (19..=29).step_by(2).rev() {
        a.emit(a::ldp(X, Index::Post, r(n), r(n + 1), SP, 16));
    }
    a.emit(a::ret(Reg::LR));
}
