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
    // A successful guest stack read can never start at a noncanonical
    // address. The bottom entry therefore fails the ordinary slot check.
    return_slot_rsp: GuestVa(1 << 47),
};
pub(super) struct Fiber {
    pub bounds: Range<u64>,
    /// Exclusive upper bound for the start of an eight-byte return slot.
    slot_end: u64,
    entries: Box<[ShadowReturn; 129]>,
    top: usize,
}

impl Fiber {
    pub fn new(bounds: Range<u64>) -> Self {
        Self {
            slot_end: bounds.end.saturating_sub(7),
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
        counters: *mut u64,
    ) -> Runtime {
        let base = self.entries.as_mut_ptr();
        Runtime {
            top: base.wrapping_add(self.top),
            limit: base.wrapping_add(self.entries.len() - 1),
            low: self.bounds.start,
            slot_end: self.slot_end,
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

/// Linked calls update these only when a loop runs. Ordinary dispatch
/// lends one pointer instead of clearing and folding counters per slice.
#[derive(Default)]
pub(super) struct LoopCounts {
    pub kernel_runs: u64,
    pub kernel_iterations: u64,
    pub ssa_runs: u64,
    pub ssa_iterations: u64,
}

#[repr(C)]
pub(super) struct Runtime {
    top: *mut ShadowReturn,
    limit: *const ShadowReturn,
    low: u64,
    slot_end: u64,
    pub counters: *mut u64,
    pub tlb: *const adv_cpu_core::amd64::NativeTlb,
    pub memory: *mut adv_cpu_core::amd64::SparseMemory,
    pub bytes: [u8; 16],
    pub remaining: u64,
    pub fp: super::fp::Control,
    pub gs_base: u64,
    pub fs_base: u64,
    ibt: *const Target,
    pub counts: *mut LoopCounts,
    pub redirects: *mut super::memory::Redirects,
    pub access_end: usize,
    #[cfg(test)]
    pub rep_blocks: u64,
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
            slot_end: 0,
            counters: std::ptr::null_mut(),
            tlb,
            memory: std::ptr::null_mut(),
            bytes: [0; 16],
            remaining: 0,
            fp: super::fp::Control::new(state.mxcsr, features),
            gs_base: state.gs_base,
            fs_base: state.fs_base,
            ibt: std::ptr::null(),
            counts: std::ptr::null_mut(),
            redirects: std::ptr::null_mut(),
            access_end: 0,
            #[cfg(test)]
            rep_blocks: 0,
        }
    }
}

const TOP: u32 = offset_of!(Runtime, top) as u32;
const LOW: u32 = offset_of!(Runtime, low) as u32;
const STRIDE: u32 = size_of::<ShadowReturn>() as u32;

/// x0 holds the return RIP. Only record canonical continuations so a
/// matching RET can use the CALL's proof. The guest slot is already written.
pub(super) fn push(a: &mut Asm, continuation: Label, rip: u64) {
    if adv_cpu_core::amd64::check_target(rip).is_err() {
        return;
    }
    let skip = a.label();
    a.emit_all(&[
        a::ldp(X, a::Index::Offset, r(1), r(4), RUN, TOP as i32),
        a::ldp(X, a::Index::Offset, r(2), r(3), RUN, LOW as i32),
        a::cmp(X, r(1), r(4), Lsl, 0),
        a::ccmp(X, RSP, r(2), 0, Cond::Lo),
        a::ccmp(X, RSP, r(3), 2, Cond::Hs),
    ]);
    a.b_cond(Cond::Hs, skip);
    a.adr(r(2), continuation);
    a.emit_all(&[
        a::stp(X, a::Index::Pre, r(2), r(0), r(1), STRIDE as i32),
        a::str(X, RSP, r(1), 16),
        a::str(X, r(1), RUN, TOP),
    ]);
    a.bind(skip);
}

/// NEXT holds the return RIP. Neither stack changes until the target is valid.
pub(super) fn pop(a: &mut Asm, cleanup: u16, exit: Label, fault: Label) {
    let advance = |a: &mut Asm| {
        let bytes = 8 + u32::from(cleanup);
        if bytes >= 4096 {
            a.emit(a::add_imm(X, RSP, RSP, bytes >> 12, true));
        }
        if bytes & 4095 != 0 {
            a.emit(a::add_imm(X, RSP, RSP, bytes & 4095, false));
        }
    };
    let miss = a.label();
    a.emit_all(&[
        a::ldr(X, r(2), RUN, TOP),
        a::ldp(X, a::Index::Offset, r(4), r(0), r(2), 8),
        a::cmp(X, r(4), NEXT, Lsl, 0),
        a::ccmp(X, r(0), RSP, 0, Cond::Eq),
    ]);
    a.b_cond(Cond::Ne, miss);
    // Only push can install a matching pair, always with a live continuation.
    a.emit(a::ldr_indexed(
        X,
        a::Index::Post,
        r(3),
        r(2),
        -(STRIDE as i32),
    ));
    advance(a);
    a.emit_all(&[a::str(X, r(2), RUN, TOP), a::ret(r(3))]);
    a.bind(miss);
    check_target(a, fault);
    advance(a);
    indirect(a, exit);
}

pub(super) fn check_target(a: &mut Asm, fault: Label) {
    a.emit(a::sbfx(X, r(0), NEXT, 0, 48));
    a.emit(a::cmp(X, NEXT, r(0), Lsl, 0));
    a.b_cond(Cond::Ne, fault);
}

pub(super) const SLOTS: usize = 1 << u16::BITS;
const PAGE_SHIFT: u32 = 12;

/// Keep page-aligned destinations apart. The generated lookup uses UXTH
/// to truncate the same hash while scaling it to the size of a target.
pub(super) fn slot(rip: u64) -> usize {
    ((rip ^ (rip >> PAGE_SHIFT)) as u16) as usize
}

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
        a::eor(X, r(2), NEXT, NEXT, a::Shift::Lsr, PAGE_SHIFT),
        a::add_ext(X, r(1), r(1), r(2), a::Extend::Uxth, 4),
        a::ldp(X, a::Index::Offset, r(2), r(3), r(1), 0),
        a::eor(X, r(2), NEXT, r(2), Lsl, 0),
    ]);
    a.cbz(X, true, r(2), miss);
    a.cbz(X, false, r(3), miss);
    a.emit(a::br(r(3)));
}
