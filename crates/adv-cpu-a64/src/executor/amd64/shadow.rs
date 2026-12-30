//! The bottom entry is permanently empty. A miss never pops a prediction.
use super::ShadowReturn;
use super::abi::{NEXT, RSP, RUN, r};
use crate::{
    asm::{Asm, Label},
    encode::{self as a, Cond, Shift::Lsl, Size::X},
};
use adv_cpu_core::GuestVa;
use std::{
    mem::{offset_of, size_of},
    ops::Range,
};

const EMPTY: ShadowReturn = ShadowReturn {
    host_continuation: 0,
    guest_return_rip: GuestVa(0),
    return_slot_rsp: GuestVa(0),
};
pub(super) struct Fiber {
    pub bounds: Range<u64>,
    entries: Box<[ShadowReturn; 129]>,
    top: usize,
}

impl Fiber {
    pub fn new(bounds: Range<u64>) -> Self {
        Self {
            bounds,
            entries: Box::new([EMPTY; 129]),
            top: 0,
        }
    }
    #[cfg(test)]
    pub fn depth(&self) -> usize {
        self.top
    }

    pub fn begin(
        &mut self,
        state: &adv_cpu_core::amd64::Amd64State,
        ibt: *const Target,
        tlb: *const adv_cpu_core::amd64::NativeTlb,
        features: adv_cpu_core::HostFeatures,
        counters: *mut u32,
    ) -> Runtime {
        let base = self.entries.as_mut_ptr();
        Runtime {
            top: base.wrapping_add(self.top),
            limit: base.wrapping_add(self.entries.len() - 1),
            low: self.bounds.start,
            high: self.bounds.end,
            counters,
            ibt,
            ..Runtime::slice(state, tlb, features)
        }
    }
    pub fn finish(&mut self, runtime: Runtime) {
        self.top =
            (runtime.top as usize - self.entries.as_ptr() as usize) / size_of::<ShadowReturn>();
    }
}

#[repr(C)]
pub(super) struct Runtime {
    top: *mut ShadowReturn,
    limit: *const ShadowReturn,
    low: u64,
    high: u64,
    pub counters: *mut u32,
    pub tlb: *const adv_cpu_core::amd64::NativeTlb,
    pub memory: *mut adv_cpu_core::amd64::SparseMemory,
    pub bytes: [u8; 16],
    pub remaining: u64,
    pub fp: super::fp::Control,
    pub gs_base: u64,
    pub fs_base: u64,
    ibt: *const Target,
}
impl Runtime {
    pub fn slice(
        state: &adv_cpu_core::amd64::Amd64State,
        tlb: *const adv_cpu_core::amd64::NativeTlb,
        features: adv_cpu_core::HostFeatures,
    ) -> Self {
        Self {
            top: std::ptr::null_mut(),
            limit: std::ptr::null(),
            low: 0,
            high: 0,
            counters: std::ptr::null_mut(),
            tlb,
            memory: std::ptr::null_mut(),
            bytes: [0; 16],
            remaining: 0,
            fp: super::fp::Control::new(state.mxcsr, features),
            gs_base: state.gs_base,
            fs_base: state.fs_base,
            ibt: std::ptr::null(),
        }
    }
}

const TOP: u32 = offset_of!(Runtime, top) as u32;
const LIMIT: u32 = offset_of!(Runtime, limit) as u32;
const LOW: u32 = offset_of!(Runtime, low) as u32;
const HIGH: u32 = offset_of!(Runtime, high) as u32;
const STRIDE: u32 = size_of::<ShadowReturn>() as u32;

/// x0 holds the return RIP. RSP already names the committed guest slot.
pub(super) fn push(a: &mut Asm, continuation: Label) {
    let skip = a.label();
    a.emit_all(&[
        a::ldr(X, r(1), RUN, TOP),
        a::ldr(X, r(2), RUN, LIMIT),
        a::cmp(X, r(1), r(2), Lsl, 0),
    ]);
    a.b_cond(Cond::Hs, skip);
    a.emit_all(&[a::ldr(X, r(2), RUN, LOW), a::cmp(X, RSP, r(2), Lsl, 0)]);
    a.b_cond(Cond::Lo, skip);
    a.emit_all(&[
        a::ldr(X, r(2), RUN, HIGH),
        a::sub(X, r(3), r(2), RSP, Lsl, 0),
        a::cmp(X, RSP, r(2), Lsl, 0),
    ]);
    a.b_cond(Cond::Hs, skip);
    a.emit(a::cmp_imm(X, r(3), 8, false));
    a.b_cond(Cond::Lo, skip);
    a.adr(r(2), continuation);
    a.emit_all(&[
        a::add_imm(X, r(1), r(1), STRIDE, false),
        a::stp(X, a::Index::Offset, r(2), r(0), r(1), 0),
        a::str(X, RSP, r(1), 16),
        a::str(X, r(1), RUN, TOP),
    ]);
    a.bind(skip);
}

/// x5 holds the checked return RIP, x1 the pre-pop RSP.
pub(super) fn pop(a: &mut Asm, miss: Label) {
    a.emit_all(&[
        a::ldr(X, r(2), RUN, TOP),
        a::ldp(X, a::Index::Offset, r(3), r(4), r(2), 0),
    ]);
    a.cbz(X, false, r(3), miss);
    a.emit(a::eor(X, r(4), r(4), NEXT, Lsl, 0));
    a.cbz(X, true, r(4), miss);
    a.emit_all(&[
        a::ldr(X, r(4), r(2), 16),
        a::eor(X, r(4), r(4), r(1), Lsl, 0),
    ]);
    a.cbz(X, true, r(4), miss);
    a.emit_all(&[
        a::sub_imm(X, r(2), r(2), STRIDE, false),
        a::str(X, r(2), RUN, TOP),
        a::ret(r(3)),
    ]);
}

pub(super) const SLOTS: usize = 1024;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Target {
    pub rip: u64,
    pub body: usize,
}

/// A zero body is an empty slot, including at guest RIP zero.
pub(super) fn indirect(a: &mut Asm, miss: Label) {
    a.emit_all(&[
        a::ldr(X, r(1), RUN, offset_of!(Runtime, ibt) as u32),
        a::and_imm(X, r(2), NEXT, (SLOTS - 1) as u64),
        a::add(X, r(1), r(1), r(2), Lsl, 4),
        a::ldp(X, a::Index::Offset, r(2), r(3), r(1), 0),
        a::eor(X, r(2), NEXT, r(2), Lsl, 0),
    ]);
    a.cbz(X, true, r(2), miss);
    a.cbz(X, false, r(3), miss);
    a.emit(a::br(r(3)));
}
