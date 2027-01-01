//! The bottom entry is permanently empty. A miss never pops a prediction.
use super::ShadowReturn;
use super::abi::{NEXT, RSP, RUN, r};
use crate::{
    asm::{Asm, Label},
    encode::{self as a, Cond, Shift::Lsl, Size::X},
    translate::front::amd64::{Instruction, K, M, R, gpr, trace, width},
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
    pub counts: *mut super::store::LoopCounts,
    pub entries: *const rustc_hash::FxHashMap<u64, super::store::Entry>,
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
            entries: std::ptr::null(),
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
    a.emit(a::sbfx(X, r(0), NEXT, 0, 48));
    a.emit(a::cmp(X, NEXT, r(0), Lsl, 0));
    a.b_cond(Cond::Ne, fault);
    advance(a);
    indirect(a, exit);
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

/// A monomorphic counted call to a register-only leaf. Its only store is
/// the return slot, so proving that slot private, readable, writable and
/// disjoint from the target proves every paired RET for the whole slice.
pub(super) struct CallLoop {
    leaf: Vec<Instruction>,
    dec: Instruction,
    exit: u64,
    counters: [usize; 3],
}

impl CallLoop {
    pub fn discover(
        memory: &mut adv_cpu_core::amd64::SparseMemory,
        state: &adv_cpu_core::amd64::Amd64State,
        call: &Instruction,
        counters: impl FnOnce(u64, u64) -> Option<[usize; 3]>,
    ) -> Option<Self> {
        if call.mnemonic() != M::Call || memory.aperture().is_none() {
            return None;
        }
        let source = match call.op0_kind() {
            K::Register => call.op0_register(),
            K::Memory
                if call.memory_base().is_gpr64()
                    && call.memory_index() == R::None
                    && !matches!(call.memory_segment(), R::FS | R::GS) =>
            {
                call.memory_base()
            }
            _ => return None,
        };
        let base = state.regs[gpr(source).index];
        let target = if call.op0_kind() == K::Memory {
            let mut bytes = [0; 8];
            memory
                .read(base.wrapping_add(call.memory_displacement64()), &mut bytes)
                .ok()?;
            u64::from_le_bytes(bytes)
        } else {
            base
        };
        let tail = trace(memory, call.next_ip());
        let [dec, jump] = tail.as_slice() else {
            return None;
        };
        let ctr = dec.op0_register().full_register();
        if dec.mnemonic() != M::Dec
            || !ctr.is_gpr64()
            || width(dec) < 32
            || ctr == source
            || ctr == R::RSP
            || jump.mnemonic() != M::Jne
            || jump.near_branch_target() != call.ip()
        {
            return None;
        }
        let counters = counters(target, call.next_ip())?;
        let mut leaf = trace(memory, target);
        let ret = leaf.pop()?;
        if ret.mnemonic() != M::Ret || ret.op_count() != 0 || leaf.is_empty() {
            return None;
        }
        for i in &leaf {
            let dst = i.op0_register().full_register();
            if !dst.is_gpr64()
                || width(i) < 32
                || [source, ctr, R::RSP].contains(&dst)
                || !matches!(i.mnemonic(), M::Add | M::Sub | M::Inc | M::Dec)
                || i.op_count() > 1 && matches!(i.op1_kind(), K::Memory | K::Register)
            {
                return None;
            }
        }
        // Only the final carry survives the caller's decrement.
        if let Some(n) = leaf
            .iter()
            .rposition(|i| matches!(i.mnemonic(), M::Add | M::Sub))
            && leaf[n + 1..]
                .iter()
                .any(|i| i.op0_register().full_register() == leaf[n].op0_register().full_register())
        {
            return None;
        }
        Some(Self {
            leaf,
            dec: *dec,
            exit: jump.next_ip(),
            counters,
        })
    }

    pub fn emit(&self, l: &mut super::lower::Lower<'_>, call: &Instruction, exit: Label) -> Label {
        use super::abi::{BASE, EA, FUEL, PTR, imm, pinned};
        use a::Size::W;
        let fallback = l.a.label();
        let count = self.leaf.len() as u32 + 4;
        let size = if width(&self.dec) == 64 { X } else { W };
        let ctr = pinned(gpr(self.dec.op0_register()).index);
        l.a.emit(a::cmp_imm(X, FUEL, count, false));
        l.a.b_cond(Cond::Lo, fallback);
        l.a.cbz(size, false, ctr, fallback);
        if call.op0_kind() == K::Memory {
            l.address(call);
            l.aperture(fallback);
            // Both operands are eight bytes. Their starts must differ by
            // at least eight in either direction, including across wrap.
            l.a.emit_all(&[
                a::sub(X, r(0), EA, RSP, Lsl, 0),
                a::add_imm(X, r(0), r(0), 15, false),
                a::cmp_imm(X, r(0), 14, false),
            ]);
            l.a.b_cond(Cond::Ls, fallback);
            l.a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
            l.access(a::ldr(X, NEXT, PTR, 0), 8);
            l.sites.last_mut().unwrap().tlb_rip = Some(call.ip());
        } else {
            l.read(gpr(call.op0_register()), NEXT);
        }
        imm(&mut l.a, r(0), self.leaf[0].ip());
        l.a.emit(a::cmp(X, NEXT, r(0), Lsl, 0));
        l.a.b_cond(Cond::Ne, fallback);
        l.a.emit(a::subs_imm(X, EA, RSP, 8, false));
        l.a.b_cond(Cond::Lo, fallback);
        l.a.emit(a::tst_imm(X, EA, 7));
        l.a.b_cond(Cond::Ne, fallback);
        l.a.emit_all(&[
            a::ldp(X, a::Index::Offset, r(1), r(2), RUN, LOW as i32),
            a::cmp(X, EA, r(1), Lsl, 0),
            a::ccmp(X, EA, r(2), 2, Cond::Hs),
        ]);
        l.a.b_cond(Cond::Hs, fallback);
        l.aperture(fallback);
        imm(&mut l.a, r(0), call.next_ip());
        l.a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
        // A successful aligned store through the protected view also
        // guarantees readability. A fault retries the ordinary CALL.
        l.access(a::str(X, r(0), PTR, 0), 8);
        l.sites.last_mut().unwrap().tlb_rip = Some(call.ip());
        imm(&mut l.a, r(0), u64::from(count));
        l.a.emit_all(&[
            a::mov(size, r(1), ctr),
            a::udiv(X, NEXT, FUEL, r(0)),
            a::cmp(X, NEXT, r(1), Lsl, 0),
            a::csel(X, NEXT, NEXT, r(1), Cond::Lo),
            a::msub(X, FUEL, NEXT, r(0), FUEL),
            a::sub(size, ctr, ctr, NEXT, Lsl, 0),
            a::ldr(X, r(4), RUN, offset_of!(Runtime, counters) as u32),
        ]);
        for index in self.counters {
            super::tier1::increment(&mut l.a, index, Some(NEXT));
        }
        let head = l.a.label();
        l.a.bind(head);
        for op in &self.leaf {
            l.fast_alu(op, false);
        }
        l.a.emit(a::subs_imm(X, NEXT, NEXT, 1, false));
        l.a.b_cond(Cond::Ne, head);
        if let Some(add) = self
            .leaf
            .iter()
            .rev()
            .find(|i| matches!(i.mnemonic(), M::Add | M::Sub))
        {
            l.materialize(add);
        }
        l.materialize(&self.dec);
        imm(&mut l.a, NEXT, self.exit);
        l.a.cbz(size, false, ctr, exit);
        imm(&mut l.a, NEXT, call.ip());
        l.a.b(exit);
        l.a.bind(fallback);
        fallback
    }
}
