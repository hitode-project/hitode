//! Linked bodies share all integer and vector guest registers. x18 is
//! platform-reserved. x30 is scratch between calls to other bodies.
use crate::{
    asm::Asm,
    encode::{
        self as a, Index, Reg,
        Shift::{Lsl, Lsr},
        Size::{W, X},
        VReg,
        VSize::{D, Q},
    },
};
use adv_cpu_core::amd64::Amd64State;
use std::mem::offset_of;

#[derive(Clone, Copy)]
pub(super) enum Address {
    Pointer,
    Offset(i64),
    Stack(i64),
    Indexed(Reg),
}

#[derive(Clone, Copy)]
pub(super) struct Site {
    pub offset: usize,
    pub width: u32,
    pub write: bool,
    pub resume: usize,
    pub checked: Option<crate::asm::Label>,
    pub tlb_rip: Option<u64>,
    pub address: Address,
}

pub(super) const fn r(n: u8) -> Reg {
    Reg::new(n)
}

pub(super) const REPLAY: u64 = 1;
pub(super) const SIMD_VALUE: u64 = 2;
pub(super) const COUNTED: u64 = 4;
pub(super) const GUARD: u64 = 8;
pub(super) const LEGACY: u64 = 16;
pub(super) const GUARD_MID: u64 = 32;

pub(super) const NEXT: Reg = r(5);
pub(super) const FUEL: Reg = r(9);
pub(super) const FLAGS: Reg = r(10);
pub(super) const EA: Reg = r(12);
pub(super) const PTR: Reg = r(14);
pub(super) const BASE: Reg = r(27);
pub(super) const RUN: Reg = r(29);
pub(super) const STACK: Reg = r(30);
pub(super) const RSP: Reg = r(22);
/// Vector registers for the inputs of deferred flags within one unit.
pub(super) const KEPT: std::ops::Range<u8> = 8..16;
/// While translated code runs, the low four bits of FLAGS hold the guest's
/// SF, ZF, CF and OF in the order of NZCV. CF keeps its x86 sense.
pub(super) const OVERFLOW: u32 = 0;
pub(super) const CARRY: u32 = 1;
pub(super) const ZERO: u32 = 2;
pub(super) const SIGN: u32 = 3;
/// This byte has the parity that PF reports.
pub(super) const PARITY: u32 = 32;
/// Bit 4 of this byte is AF. The architectural positions of all six flags
/// are stale until the flags are published.
pub(super) const ADJUST: u32 = 40;
/// Preserve the other bits displaced by the NZCV field.
pub(super) const LOW: u32 = 48;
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
    let parts = [
        value as u16,
        (value >> 16) as u16,
        (value >> 32) as u16,
        (value >> 48) as u16,
    ];
    let zeros = parts.iter().filter(|&&p| p == 0).count();
    let ones = parts.iter().filter(|&&p| p == u16::MAX).count();
    if zeros >= 3 {
        let idx = parts.iter().position(|&p| p != 0).unwrap_or(0);
        a.emit(a::movz(X, rd, parts[idx], (idx * 16) as u32));
        return;
    }
    if ones >= 3 {
        let idx = parts.iter().position(|&p| p != u16::MAX).unwrap_or(0);
        a.emit(a::movn(X, rd, !parts[idx], (idx * 16) as u32));
        return;
    }
    if a::bitmask(X, value).is_some() {
        a.emit(a::orr_imm(X, rd, Reg::ZR, value));
        return;
    }
    if parts[2] == 0 && parts[3] == 0 {
        if parts[1] == u16::MAX {
            a.emit(a::movn(W, rd, !parts[0], 0));
            return;
        }
        if parts[0] == u16::MAX {
            a.emit(a::movn(W, rd, !parts[1], 16));
            return;
        }
        if a::bitmask(W, value).is_some() {
            a.emit(a::orr_imm(W, rd, Reg::ZR, value));
            return;
        }
    }
    if ones > zeros {
        let first = parts.iter().position(|&p| p != u16::MAX).unwrap();
        a.emit(a::movn(X, rd, !parts[first], (first * 16) as u32));
        for (idx, &part) in parts.iter().enumerate().skip(first + 1) {
            if part != u16::MAX {
                a.emit(a::movk(X, rd, part, (idx * 16) as u32));
            }
        }
    } else {
        let first = parts.iter().position(|&p| p != 0).unwrap();
        a.emit(a::movz(X, rd, parts[first], (first * 16) as u32));
        for (idx, &part) in parts.iter().enumerate().skip(first + 1) {
            if part != 0 {
                a.emit(a::movk(X, rd, part, (idx * 16) as u32));
            }
        }
    }
}

fn transfer(a: &mut Asm, state: Reg, load: bool) {
    let pair = if load { a::ldp } else { a::stp };
    let vectors = if load { a::ldp_v } else { a::stp_v };
    for i in (0..16).step_by(2) {
        a.emit(pair(
            X,
            Index::Offset,
            pinned(i),
            pinned(i + 1),
            state,
            i as i32 * 8,
        ));
        a.emit(vectors(
            Q,
            Index::Offset,
            xmm(i),
            xmm(i + 1),
            state,
            (offset_of!(Amd64State, xmm) + i * 16) as i32,
        ));
    }
    if load {
        a.emit(a::ldr(X, FLAGS, state, RFLAGS));
        accept_flags(a, r(4));
    } else {
        publish_flags(a, FLAGS);
        a.emit(a::str(X, FLAGS, state, RFLAGS));
    }
}

/// Take the flags from their architectural bits. NZCV and the registers
/// other than `scratch` stay.
pub(super) fn accept_flags(a: &mut Asm, scratch: Reg) {
    a.emit_all(&[
        a::bfi(X, FLAGS, FLAGS, LOW, 4),
        a::mvn(W, scratch, FLAGS),
        a::ubfx(W, scratch, scratch, 2, 1),
        a::bfi(X, FLAGS, scratch, PARITY, 8),
        // AF is bit 4 of either byte.
        a::bfi(X, FLAGS, FLAGS, ADJUST, 8),
        // SF and ZF are bits 7 and 6, CF is bit 0 and OF is bit 11.
        a::ubfx(W, scratch, FLAGS, 4, 4),
        a::bfi(W, scratch, FLAGS, CARRY, 1),
        a::bfxil(X, scratch, FLAGS, 11, 1),
        a::bfi(X, FLAGS, scratch, 0, 4),
    ]);
}

/// Write the architectural flags to `to`, which may be FLAGS itself. This
/// uses x3 and x4 and keeps NZCV.
pub(super) fn publish_flags(a: &mut Asm, to: Reg) {
    let (from, t) = (r(3), r(4));
    a.emit_all(&[
        a::ubfx(X, t, FLAGS, PARITY, 8),
        a::eor(W, t, t, t, Lsr, 4),
        a::eor(W, t, t, t, Lsr, 2),
        a::eon(W, t, t, t, Lsr, 1),
        a::mov(X, from, FLAGS),
        a::mov(W, to, FLAGS),
        a::bfxil(X, to, from, LOW, 4),
        a::bfi(W, to, t, 2, 1),
        a::bfxil(X, to, from, CARRY, 1),
        a::bfi(W, to, from, 11, 1),
        a::lsr_imm(X, from, from, ZERO),
        a::bfi(W, to, from, 6, 2),
        a::lsr_imm(X, from, from, ADJUST + 4 - ZERO),
        a::bfi(W, to, from, 4, 1),
    ]);
}

/// The owner return PC must be saved before a Tier 1 root calls its stub.
pub(super) const SAVE_LINK: u32 = a::stp(X, Index::Pre, r(29), Reg::LR, SP, -16);

const HOST_SAVE_BYTES: u32 = 5 * 16 + (KEPT.end - KEPT.start) as u32 / 2 * 16;

fn save_rest(a: &mut Asm) {
    a.emit(a::sub_imm(X, SP, SP, HOST_SAVE_BYTES, false));
    let mut off = 0i32;
    for n in (19..29).step_by(2) {
        a.emit(a::stp(X, Index::Offset, r(n), r(n + 1), SP, off));
        off += 16;
    }
    for n in KEPT.step_by(2) {
        a.emit(a::stp_v(
            D,
            Index::Offset,
            VReg::new(n),
            VReg::new(n + 1),
            SP,
            off,
        ));
        off += 16;
    }
    debug_assert_eq!(off as u32, HOST_SAVE_BYTES);
}

fn restore_host(a: &mut Asm) {
    let mut off = 0i32;
    for n in (19..29).step_by(2) {
        a.emit(a::ldp(X, Index::Offset, r(n), r(n + 1), SP, off));
        off += 16;
    }
    for n in KEPT.step_by(2) {
        a.emit(a::ldp_v(
            D,
            Index::Offset,
            VReg::new(n),
            VReg::new(n + 1),
            SP,
            off,
        ));
        off += 16;
    }
    debug_assert_eq!(off as u32, HOST_SAVE_BYTES);
    a.emit_all(&[
        a::add_imm(X, SP, SP, HOST_SAVE_BYTES, false),
        a::ldp(X, Index::Post, r(29), Reg::LR, SP, 16),
    ]);
}

/// Start `f(state, runtime, base, fuel) -> leave` around a body that owns the
/// registers itself (`translate::opt::back::amd64`). `base` is the host
/// address of the guest address `guest`.
pub(super) fn enter_private(a: &mut Asm, guest: u64) {
    a.emit(SAVE_LINK);
    save_rest(a);
    a.emit_all(&[
        a::mov(X, r(28), r(0)),
        a::mov(X, RUN, r(1)),
        a::mov(X, BASE, r(2)),
        a::mov(X, FUEL, r(3)),
    ]);
    if guest != 0 {
        imm(a, r(4), guest);
        a.emit(a::sub(X, BASE, BASE, r(4), Lsl, 0));
    }
}

/// Return the body's x0, with its fuel in the runtime.
pub(super) fn leave_private(a: &mut Asm) {
    let remaining = offset_of!(super::shadow::Runtime, remaining) as u32;
    a.emit(a::str(X, FUEL, RUN, remaining));
    restore_host(a);
    a.emit(a::ret(Reg::LR));
}

/// Between linked bodies, move the guest registers to the state and leave
/// its address in x6. The owner's registers stay.
fn publish_linked(a: &mut Asm) {
    a.emit(a::ldr(X, STATE, SP, 0));
    transfer(a, STATE, false);
}

/// Undo [`publish_linked`] with the state as it is now.
fn reload_linked(a: &mut Asm) {
    a.emit(a::ldr(X, STATE, SP, 0));
    transfer(a, STATE, true);
}

pub(super) fn enter(a: &mut Asm, guest: u64) {
    a.emit(SAVE_LINK);
    enter_body(a, guest);
}

fn enter_body(a: &mut Asm, guest: u64) {
    save_rest(a);
    a.emit_all(&[
        a::stp(X, Index::Pre, r(0), Reg::ZR, SP, -16),
        a::mov(X, RUN, r(1)),
        a::mov(X, FUEL, r(3)),
        a::str(
            X,
            r(4),
            RUN,
            offset_of!(super::shadow::Runtime, memory) as u32,
        ),
    ]);
    if guest == 0 {
        a.emit(a::mov(X, BASE, r(2)));
    } else {
        imm(a, BASE, guest);
        a.emit(a::sub(X, BASE, r(2), BASE, Lsl, 0));
    }
    transfer(a, r(0), true);
}

/// Chunk-shared Tier 1 entry stub: saves host state, loads guest registers,
/// and branches to `Runtime::entry_body`.
pub(super) fn stubs(guest: u64) -> (Vec<u32>, usize, [usize; 4], usize) {
    let mut a = Asm::new();
    enter(&mut a, guest);
    a.emit_all(&[
        a::ldr(
            X,
            NEXT,
            RUN,
            offset_of!(super::shadow::Runtime, entry_body) as u32,
        ),
        a::br(NEXT),
    ]);
    let exit_zero = a.label();
    a.bind(exit_zero);
    a.emit(a::movz(X, r(0), 0, 0));
    let exit = a.offset();
    a.emit(a::str(
        X,
        FUEL,
        RUN,
        offset_of!(super::shadow::Runtime, remaining) as u32,
    ));
    super::fp::restore(&mut a);
    leave(&mut a);
    let memory = super::memory::stubs(&mut a);
    let ret_miss = super::shadow::ret_miss_stub(&mut a, exit_zero);
    (a.finish(), exit, memory, ret_miss)
}

/// Call `f(state, runtime, fuel, argument) -> remaining fuel` between two
/// linked bodies. The guest registers live in the state during the call. The
/// flags compare the remaining fuel with the fuel before it.
///
/// When `fp_clean` is true, `f` never touches FPCR/FPSR so host FP state
/// save/restore is omitted completely. Otherwise FPCR/FPSR are saved and
/// restored only when `Runtime::fp.active != 0`.
pub(super) fn call(a: &mut Asm, f: usize, argument: u64, fp_clean: bool) {
    // The registers of the first three guest integers survive the call.
    let (fpcr, fpsr, fuel) = (pinned(0), pinned(1), pinned(2));
    publish_linked(a);
    if !fp_clean {
        let active = offset_of!(super::shadow::Runtime, fp.active) as u32;
        let host_fpcr = offset_of!(super::shadow::Runtime, fp.host_fpcr) as u32;
        let skip = a.label();
        a.emit(a::ldr(W, r(4), RUN, active));
        a.cbz(W, false, r(4), skip);
        a.emit_all(&[
            a::mrs_fpcr(fpcr),
            a::mrs_fpsr(fpsr),
            a::ldr(W, r(4), RUN, host_fpcr),
            a::msr_fpcr(r(4)),
        ]);
        a.bind(skip);
    }
    a.emit_all(&[
        a::mov(X, fuel, FUEL),
        a::mov(X, r(0), STATE),
        a::mov(X, r(1), RUN),
        a::mov(X, r(2), FUEL),
    ]);
    imm(a, r(3), argument);
    imm(a, r(4), f as u64);
    a.emit(a::blr(r(4)));
    if !fp_clean {
        let active = offset_of!(super::shadow::Runtime, fp.active) as u32;
        let skip = a.label();
        a.emit(a::ldr(W, r(4), RUN, active));
        a.cbz(W, false, r(4), skip);
        a.emit_all(&[a::msr_fpcr(fpcr), a::msr_fpsr(fpsr)]);
        a.bind(skip);
    }
    a.emit_all(&[a::mov(X, FUEL, r(0)), a::cmp(X, FUEL, fuel, Lsl, 0)]);
    reload_linked(a);
}

/// A Tier 1 latch has already committed the preceding iteration. A miss
/// returns at its head. A hit continues from the exact exit of the form.
pub(super) fn cached_loop(rip: u64, helper: usize) -> Vec<u32> {
    let mut a = Asm::new();
    let exit = a.label();
    call(&mut a, helper, rip, false);
    a.emit(a::ldr(X, NEXT, STATE, RIP));
    a.b_cond(a::Cond::Eq, exit);
    super::shadow::indirect(&mut a, exit);
    a.bind(exit);
    a.emit(a::str(
        X,
        FUEL,
        RUN,
        offset_of!(super::shadow::Runtime, remaining) as u32,
    ));
    super::fp::restore(&mut a);
    imm(&mut a, r(0), 0);
    leave(&mut a);
    a.finish()
}

pub(super) fn leave(a: &mut Asm) {
    a.emit(a::ldp(X, Index::Post, STATE, Reg::ZR, SP, 16));
    transfer(a, STATE, false);
    a.emit(a::str(X, NEXT, STATE, RIP));
    restore_host(a);
    a.emit(a::ret(Reg::LR));
}
