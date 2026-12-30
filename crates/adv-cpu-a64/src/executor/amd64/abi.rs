//! Linked bodies share all integer and vector guest registers. x18 is
//! platform-reserved. x30 is scratch between calls to other bodies.
use crate::{
    asm::Asm,
    encode::{self as a, Index, Reg, Shift::Lsl, Size::X, VReg, VSize::Q},
};
use adv_cpu_core::amd64::Amd64State;
use std::mem::offset_of;

pub(super) const fn r(n: u8) -> Reg {
    Reg::new(n)
}

pub(super) const REPLAY: u64 = 1;
pub(super) const SIMD_VALUE: u64 = 2;
pub(super) const COUNTED: u64 = 4;
pub(super) const GUARD: u64 = 8;
pub(super) const LEGACY: u64 = 16;

pub(super) const NEXT: Reg = r(5);
pub(super) const FUEL: Reg = r(9);
pub(super) const FLAGS: Reg = r(10);
pub(super) const EA: Reg = r(12);
pub(super) const PTR: Reg = r(14);
pub(super) const BASE: Reg = r(27);
pub(super) const RUN: Reg = r(29);
pub(super) const STACK: Reg = r(30);
pub(super) const RSP: Reg = r(22);
const SP: Reg = Reg::ZR;
const STATE: Reg = r(6);
const RIP: u32 = offset_of!(Amd64State, rip) as u32;
const RFLAGS: u32 = offset_of!(Amd64State, rflags) as u32;

pub(super) const fn pinned(index: usize) -> Reg {
    r([19, 20, 21, 7, 22, 8, 23, 24, 25, 26, 11, 13, 15, 16, 17, 28][index])
}

pub(super) const fn xmm(index: usize) -> VReg {
    VReg::new(16 + index as u8)
}

pub(super) fn imm(a: &mut Asm, rd: Reg, value: u64) {
    let start = (value.trailing_zeros() / 16 * 16).min(48);
    a.emit(a::movz(X, rd, (value >> start) as u16, start));
    for shift in (start + 16..64).step_by(16) {
        let part = (value >> shift) as u16;
        if part != 0 {
            a.emit(a::movk(X, rd, part, shift))
        }
    }
}

fn transfer(a: &mut Asm, load: bool) {
    let pair = if load { a::ldp } else { a::stp };
    let vectors = if load { a::ldp_v } else { a::stp_v };
    for i in (0..16).step_by(2) {
        a.emit(pair(
            X,
            Index::Offset,
            pinned(i),
            pinned(i + 1),
            STATE,
            i as i32 * 8,
        ));
        a.emit(vectors(
            Q,
            Index::Offset,
            xmm(i),
            xmm(i + 1),
            STATE,
            (offset_of!(Amd64State, xmm) + i * 16) as i32,
        ));
    }
    let op = if load { a::ldr } else { a::str };
    a.emit(op(X, FLAGS, STATE, RFLAGS));
}

pub(super) fn enter(a: &mut Asm, guest: u64) {
    for n in (19..=29).step_by(2) {
        a.emit(a::stp(X, Index::Pre, r(n), r(n + 1), SP, -16));
    }
    a.emit_all(&[
        a::stp(X, Index::Pre, r(0), Reg::ZR, SP, -16),
        a::mov(X, STATE, r(0)),
        a::mov(X, RUN, r(1)),
        a::mov(X, FUEL, r(3)),
        a::str(
            X,
            r(4),
            RUN,
            offset_of!(super::shadow::Runtime, memory) as u32,
        ),
    ]);
    imm(a, BASE, guest);
    a.emit(a::sub(X, BASE, r(2), BASE, Lsl, 0));
    transfer(a, true);
}

pub(super) fn leave(a: &mut Asm) {
    a.emit(a::ldp(X, Index::Post, STATE, Reg::ZR, SP, 16));
    transfer(a, false);
    a.emit(a::str(X, NEXT, STATE, RIP));
    for n in (19..=29).step_by(2).rev() {
        a.emit(a::ldp(X, Index::Post, r(n), r(n + 1), SP, 16));
    }
    a.emit(a::ret(Reg::LR));
}
