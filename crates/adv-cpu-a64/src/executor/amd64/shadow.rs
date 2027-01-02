//! The bottom sentinels are permanently empty. A return miss scans up to 3
//! entries below top to resynchronize after unwinding, and pops stale entries
//! whose return slot lies strictly below or at the unwinding RSP.
use super::ShadowReturn;
use super::abi::{NEXT, RSP, RUN, r};
use crate::{
    asm::{Asm, Label},
    encode::{self as a, Cond, Shift::Lsl, Size::X},
    policy::amd64::PAUSE_BURST,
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
    // address. The bottom sentinels therefore fail the ordinary slot check.
    return_slot_rsp: GuestVa(1 << 47),
};
/// Number of empty sentinels below index 0 so 3-deep resync reads stay in bounds.
const SENTINELS: usize = 4;
const CAPACITY: usize = 128;

pub(super) struct Fiber {
    pub bounds: Range<u64>,
    /// Length in bytes of the valid return-slot range starting at `bounds.start`.
    slot_len: u64,
    entries: Box<[ShadowReturn; CAPACITY + SENTINELS]>,
    top: usize,
}

impl Fiber {
    pub fn new(bounds: Range<u64>) -> Self {
        Self {
            slot_len: bounds.end.saturating_sub(7).saturating_sub(bounds.start),
            bounds,
            entries: Box::new([EMPTY; CAPACITY + SENTINELS]),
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
        // Point `base` at the highest sentinel (index `SENTINELS - 1`) so
        // `top - 1`, `top - 2`, and `top - 3` always read valid sentinel slots.
        let base = self.entries.as_mut_ptr().wrapping_add(SENTINELS - 1);
        Runtime {
            top: base.wrapping_add(self.top),
            limit: base.wrapping_add(CAPACITY),
            base,
            low: self.bounds.start,
            slot_len: self.slot_len,
            counters,
            ibt,
            ..Runtime::slice(state, tlb, features)
        }
    }
    pub fn finish(&mut self, runtime: Runtime) {
        let base = self.entries.as_ptr().wrapping_add(SENTINELS - 1) as usize;
        self.top = (runtime.top as usize - base) / size_of::<ShadowReturn>();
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
    base: *const ShadowReturn,
    low: u64,
    slot_len: u64,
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
    pub access_op: u64,
    pub entry_body: usize,
    pub guard_entry: u64,
    pub pauses: u32,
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
            base: std::ptr::null(),
            low: 0,
            slot_len: 0,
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
            access_op: 0,
            entry_body: 0,
            guard_entry: 0,
            pauses: PAUSE_BURST,
            #[cfg(test)]
            rep_blocks: 0,
        }
    }
}

const TOP: u32 = offset_of!(Runtime, top) as u32;
const BASE: u32 = offset_of!(Runtime, base) as u32;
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
        a::sub(X, r(2), RSP, r(2), Lsl, 0),
        a::cmp(X, r(1), r(4), Lsl, 0),
        a::ccmp(X, r(2), r(3), 2, Cond::Lo),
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

fn advance_rsp(a: &mut Asm, cleanup: u16) {
    let bytes = 8 + u32::from(cleanup);
    if bytes >= 4096 {
        a.emit(a::add_imm(X, RSP, RSP, bytes >> 12, true));
    }
    if bytes & 4095 != 0 {
        a.emit(a::add_imm(X, RSP, RSP, bytes & 4095, false));
    }
}

/// Emit the hot inline shadow-stack check for RET. Returns `(miss, hit)` so
/// the caller can emit [`pop_miss`] in the cold section of the unit.
pub(super) fn pop_hot(a: &mut Asm, cleanup: u16) -> (Label, Label) {
    let miss = a.label();
    let hit = a.label();
    a.emit_all(&[
        a::ldr(X, r(2), RUN, TOP),
        a::ldp(X, a::Index::Offset, r(4), r(0), r(2), 8),
        a::cmp(X, r(4), NEXT, Lsl, 0),
        a::ccmp(X, r(0), RSP, 0, Cond::Eq),
    ]);
    a.b_cond(Cond::Ne, miss);
    a.bind(hit);
    // Only push can install a matching pair, always with a live continuation.
    a.emit(a::ldr_indexed(
        X,
        a::Index::Post,
        r(3),
        r(2),
        -(STRIDE as i32),
    ));
    advance_rsp(a, cleanup);
    a.emit_all(&[a::str(X, r(2), RUN, TOP), a::ret(r(3))]);
    (miss, hit)
}

/// Cold return-miss path: 3-deep shadow resync, canonical check, stale-entry
/// unwinding when RSP is within this fiber's stack, and 2-way IBT lookup.
pub(super) fn pop_miss(
    a: &mut Asm,
    miss: Label,
    hit: Label,
    cleanup: u16,
    exit: Label,
    fault: Label,
) {
    a.bind(miss);
    let hits = [a.label(), a.label(), a.label()];
    for (depth, &matched) in (1i32..=3).zip(&hits) {
        a.emit_all(&[
            a::ldp(
                X,
                a::Index::Offset,
                r(4),
                r(0),
                r(2),
                -(depth * STRIDE as i32) + 8,
            ),
            a::cmp(X, r(4), NEXT, Lsl, 0),
            a::ccmp(X, r(0), RSP, 0, Cond::Eq),
        ]);
        a.b_cond(Cond::Eq, matched);
    }
    check_target(a, fault);
    // Unwind stale shadow entries when RSP lies inside this fiber's stack and
    // has risen to or above the top prediction's return slot.
    let unwind = a.label();
    let unwind_done = a.label();
    a.emit_all(&[
        a::ldp(X, a::Index::Offset, r(0), r(1), RUN, LOW as i32),
        a::sub(X, r(0), RSP, r(0), Lsl, 0),
        a::cmp(X, r(0), r(1), Lsl, 0),
    ]);
    a.b_cond(Cond::Hs, unwind_done);
    a.emit(a::ldr(X, r(1), RUN, BASE));
    a.bind(unwind);
    a.emit(a::cmp(X, r(2), r(1), Lsl, 0));
    a.b_cond(Cond::Ls, unwind_done);
    a.emit_all(&[a::ldr(X, r(0), r(2), 16), a::cmp(X, r(0), RSP, Lsl, 0)]);
    a.b_cond(Cond::Hi, unwind_done);
    a.emit(a::sub_imm(X, r(2), r(2), STRIDE, false));
    a.b(unwind);
    a.bind(unwind_done);
    a.emit(a::str(X, r(2), RUN, TOP));
    advance_rsp(a, cleanup);
    indirect(a, exit);

    for (depth, matched) in (1u32..=3).zip(hits) {
        a.bind(matched);
        a.emit(a::sub_imm(X, r(2), r(2), depth * STRIDE, false));
        a.b(hit);
    }
}

/// Chunk-shared cold return-miss handler for `ret` (`cleanup == 0`).
/// Inputs: `NEXT` = return RIP, `RSP` = return slot RSP, `x2` = `RUN.top`,
/// `x1` = unit's fault landing pad. Jumps directly to `exit` on IBT miss.
pub(super) fn ret_miss_stub(a: &mut Asm, exit: Label) -> usize {
    let entry = a.offset();
    let hits = [a.label(), a.label(), a.label()];
    let hit_pop = a.label();
    let fault = a.label();
    for (depth, &matched) in (1i32..=3).zip(&hits) {
        a.emit_all(&[
            a::ldp(
                X,
                a::Index::Offset,
                r(4),
                r(0),
                r(2),
                -(depth * STRIDE as i32) + 8,
            ),
            a::cmp(X, r(4), NEXT, Lsl, 0),
            a::ccmp(X, r(0), RSP, 0, Cond::Eq),
        ]);
        a.b_cond(Cond::Eq, matched);
    }
    check_target(a, fault);
    let unwind = a.label();
    let unwind_done = a.label();
    a.emit_all(&[
        a::ldp(X, a::Index::Offset, r(0), r(1), RUN, LOW as i32),
        a::sub(X, r(0), RSP, r(0), Lsl, 0),
        a::cmp(X, r(0), r(1), Lsl, 0),
    ]);
    a.b_cond(Cond::Hs, unwind_done);
    a.emit(a::ldr(X, r(1), RUN, BASE));
    a.bind(unwind);
    a.emit(a::cmp(X, r(2), r(1), Lsl, 0));
    a.b_cond(Cond::Ls, unwind_done);
    a.emit_all(&[a::ldr(X, r(0), r(2), 16), a::cmp(X, r(0), RSP, Lsl, 0)]);
    a.b_cond(Cond::Hi, unwind_done);
    a.emit(a::sub_imm(X, r(2), r(2), STRIDE, false));
    a.b(unwind);
    a.bind(unwind_done);
    a.emit(a::str(X, r(2), RUN, TOP));
    advance_rsp(a, 0);
    indirect(a, exit);

    a.bind(fault);
    a.emit(a::br(r(1)));

    for (depth, matched) in (1u32..=3).zip(hits) {
        a.bind(matched);
        a.emit(a::sub_imm(X, r(2), r(2), depth * STRIDE, false));
        a.b(hit_pop);
    }
    a.bind(hit_pop);
    a.emit(a::ldr_indexed(
        X,
        a::Index::Post,
        r(3),
        r(2),
        -(STRIDE as i32),
    ));
    advance_rsp(a, 0);
    a.emit_all(&[a::str(X, r(2), RUN, TOP), a::ret(r(3))]);
    entry
}

pub(super) fn check_target(a: &mut Asm, fault: Label) {
    a.emit(a::sbfx(X, r(0), NEXT, 0, 48));
    a.emit(a::cmp(X, NEXT, r(0), Lsl, 0));
    a.b_cond(Cond::Ne, fault);
}

/// 2-way set-associative indirect branch target table (32,768 sets × 2 ways,
/// 65,536 total slots = 1 MiB, 64 × 16 KiB pages to stay inside Apple Silicon
/// L1 dTLB while retaining low conflict rate).
const SET_BITS: u32 = 15;
pub(super) const SETS: usize = 1 << SET_BITS;
pub(super) const WAYS: usize = 2;
pub(super) const SLOTS: usize = SETS * WAYS;
const HASH_SHIFT: u32 = 13;

/// Fold high address bits and drop bit 0 so 16-byte aligned functions spread
/// evenly across the 15-bit set index.
pub(super) const fn slot(rip: u64) -> usize {
    (((rip ^ (rip >> HASH_SHIFT)) >> 1) as usize) & (SETS - 1)
}

/// Non-canonical sentinel RIPs whose `slot()` differs from the set they sit in,
/// so no 64-bit `NEXT` (canonical or non-canonical) can ever match an empty
/// slot in `shadow::indirect`.
const EMPTY_RIP_NZ: u64 = 1 << 47;
const EMPTY_RIP_ZERO: u64 = (1 << 47) | 2;
const _: () = {
    assert!(slot(EMPTY_RIP_NZ) == 0);
    assert!(slot(EMPTY_RIP_ZERO) != 0);
};

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Target {
    pub rip: u64,
    pub body: usize,
}

impl Target {
    const EMPTY_NZ: Self = Self {
        rip: EMPTY_RIP_NZ,
        body: 0,
    };
    const EMPTY_ZERO: Self = Self {
        rip: EMPTY_RIP_ZERO,
        body: 0,
    };

    const fn empty(set: usize) -> Self {
        if set == 0 {
            Self::EMPTY_ZERO
        } else {
            Self::EMPTY_NZ
        }
    }
}

#[derive(Default)]
pub(super) struct Ibt {
    entries: Vec<Target>,
}

impl Ibt {
    pub fn ensure(&mut self) {
        if self.entries.len() != SLOTS {
            self.entries.resize(SLOTS, Target::EMPTY_NZ);
            self.entries[0] = Target::EMPTY_ZERO;
            self.entries[1] = Target::EMPTY_ZERO;
        }
    }

    pub fn clear(&mut self) {
        self.entries.fill(Target::EMPTY_NZ);
        if self.entries.len() >= WAYS {
            self.entries[0] = Target::EMPTY_ZERO;
            self.entries[1] = Target::EMPTY_ZERO;
        }
    }

    pub fn as_ptr(&self) -> *const Target {
        self.entries.as_ptr()
    }

    #[cfg(test)]
    pub fn bodies(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries.iter().map(|t| t.body)
    }

    pub fn lookup(&self, rip: u64) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        let base = slot(rip) * WAYS;
        for way in 0..WAYS {
            let t = self.entries[base + way];
            if t.rip == rip && t.body != 0 {
                return t.body;
            }
        }
        0
    }

    /// Ensures `(rip, body)` is present in the 2-way IBT in a single set probe.
    /// Returns `true` when it was missing or stale and had to be inserted.
    pub fn ensure_present(&mut self, rip: u64, body: usize) -> bool {
        if body == 0 {
            return false;
        }
        self.ensure();
        let base = slot(rip) * WAYS;
        if self.entries[base].rip == rip && self.entries[base].body == body {
            return false;
        }
        if self.entries[base + 1].rip == rip && self.entries[base + 1].body == body {
            return false;
        }
        if self.entries[base].rip == rip && self.entries[base].body != 0 {
            self.entries[base].body = body;
            return true;
        }
        if self.entries[base + 1].rip == rip && self.entries[base + 1].body != 0 {
            let prev = self.entries[base];
            self.entries[base] = Target { rip, body };
            self.entries[base + 1] = prev;
            return true;
        }
        if self.entries[base].body != 0 {
            self.entries[base + 1] = self.entries[base];
        }
        self.entries[base] = Target { rip, body };
        true
    }

    pub fn insert(&mut self, rip: u64, body: usize) {
        if body == 0 {
            return;
        }
        self.ensure();
        let base = slot(rip) * WAYS;
        if self.entries[base].rip == rip && self.entries[base].body != 0 {
            self.entries[base].body = body;
            return;
        }
        if self.entries[base + 1].rip == rip && self.entries[base + 1].body != 0 {
            let prev = self.entries[base];
            self.entries[base] = Target { rip, body };
            self.entries[base + 1] = prev;
            return;
        }
        if self.entries[base].body != 0 {
            self.entries[base + 1] = self.entries[base];
        }
        self.entries[base] = Target { rip, body };
    }

    pub fn update(&mut self, rip: u64, body: usize) {
        if self.entries.is_empty() || body == 0 {
            return;
        }
        let base = slot(rip) * WAYS;
        for way in 0..WAYS {
            if self.entries[base + way].rip == rip && self.entries[base + way].body != 0 {
                self.entries[base + way].body = body;
                return;
            }
        }
        self.insert(rip, body);
    }

    pub fn remove(&mut self, rip: u64) {
        if self.entries.is_empty() {
            return;
        }
        let set = slot(rip);
        let base = set * WAYS;
        for way in 0..WAYS {
            if self.entries[base + way].rip == rip {
                self.entries[base + way] = Target::empty(set);
            }
        }
    }
}

/// 2-way set-associative IBT probe. Empty slots hold a sentinel RIP that
/// hashes to a different set, so a RIP match guarantees a live target body.
pub(super) fn indirect(a: &mut Asm, miss: Label) {
    let way1 = a.label();
    a.emit_all(&[
        a::ldr(X, r(1), RUN, offset_of!(Runtime, ibt) as u32),
        a::eor(X, r(2), NEXT, NEXT, a::Shift::Lsr, HASH_SHIFT),
        a::ubfx(X, r(2), r(2), 1, SET_BITS),
        a::add(X, r(1), r(1), r(2), Lsl, 5),
        a::ldp(X, a::Index::Offset, r(2), r(3), r(1), 0),
        a::cmp(X, r(2), NEXT, Lsl, 0),
    ]);
    a.b_cond(Cond::Ne, way1);
    a.emit(a::br(r(3)));
    a.bind(way1);
    a.emit_all(&[
        a::ldp(X, a::Index::Offset, r(2), r(3), r(1), 16),
        a::cmp(X, r(2), NEXT, Lsl, 0),
    ]);
    a.b_cond(Cond::Ne, miss);
    a.emit(a::br(r(3)));
}
