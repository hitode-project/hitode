//! A direct fault joins the sparse TLB path. Split operands, locked
//! stores and misses use the checked memory owner.
use super::{
    abi::{Address, BASE, EA, PTR, RUN, STACK, imm, r},
    lower::Lower,
    shadow::Runtime,
};
use crate::translate::front::amd64::Instruction;
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Cond, Index, Reg,
        Shift::{Lsl, Lsr},
        Size::X,
        VReg,
        VSize::Q,
    },
};
use adv_cpu_core::amd64::{NativeTlb, TLB_BITS};
use std::mem::offset_of;

/// Where the current operand starts.
#[derive(Clone, Copy)]
pub(super) struct Place {
    pub reg: Reg,
    /// The address, where the instruction alone determines it.
    pub fixed: Option<u64>,
}

impl Default for Place {
    fn default() -> Self {
        Self {
            reg: EA,
            fixed: None,
        }
    }
}

/// After the access, x6 is zero only if `address - delta` has no bit of
/// `mask`. Its high bits are those above the aperture, its low bits those
/// below the alignment.
#[derive(Clone, Copy)]
struct Guard {
    mask: u64,
    delta: u32,
}

pub(super) struct Access {
    // A direct fault and an aperture miss join the same TLB lookup.
    soft: Label,
    lookup: Label,
    /// Sorts out a failed guard, which may be a misaligned operand.
    triage: Label,
    direct: Label,
    // A hit completes both operations. A checked miss commits only the first.
    pair: Option<(u32, Label)>,
    address: Address,
    home: Reg,
    rip: u64,
    mask: u64,
    /// The AND which computed x6 for this access, unless it was inherited.
    test: Option<usize>,
    inherited: bool,
    guard: Option<Guard>,
    /// The guard is that of an earlier access, and this one left x6 alone.
    passed: bool,
    /// A later access reads x6, so the cold paths have to restore it.
    carry: bool,
    /// The distance of the next instruction's operand from this one.
    pub follow: Option<u32>,
    /// The index of the first word after the access.
    end: usize,
    /// The exit for an operand which has to be aligned.
    aligned: Option<Label>,
    pub next: Option<u64>,
    /// State changes still due when a store retires its own code at `next`.
    pub commit: Option<[u32; 3]>,
    /// Flags a stop at `next` still has to compute.
    pub owed: Vec<super::flags::Owed>,
    pub completed: usize,
    pub restore_flags: bool,
    pub locked: bool,
    checked: Label,
    done: Label,
    slow: Label,
    word: u32,
    bytes: u32,
    write: bool,
}

const ALIGN: u64 = 15;

impl Access {
    /// Whether x6 still describes the operand of an earlier access.
    pub fn passed(&self) -> bool {
        self.passed
    }
}

/// Whether a word may write a register. Unresolved branches read as zero.
fn writes(word: u32, reg: Reg) -> bool {
    let n = reg.number();
    let memory = word & 0x0a00_0000 == 0x0800_0000;
    word & 31 == n
        || memory && (word >> 5 & 31 == n || word >> 10 & 31 == n)
        // BLR runs code that owns every scratch register.
        || word & 0xffff_fc1f == 0xd63f_0000
}

impl Lower<'_> {
    fn crossing(&mut self, at: Reg, width: u32, miss: Label) {
        if width > 1 {
            self.a.emit_all(&[
                a::and_imm(X, r(6), at, 4095),
                a::add_imm(X, r(6), r(6), width - 1, false),
            ]);
            self.a.tbz(true, r(6), 12, miss);
        }
    }

    pub fn aperture(&mut self, miss: Label) {
        if self.window.is_some() {
            self.inside(EA, miss);
        } else {
            self.a.b(miss);
        }
    }

    /// Leave the bits of `mask` that `at` has set in x6. The aperture starts
    /// at a host page, so the offset keeps the alignment.
    fn test(&mut self, at: Reg, delta: u32, mask: u64) -> usize {
        let base = self.window.map_or(0, |w| w.base);
        let mut from = at;
        if mask > ALIGN && base != 0 {
            imm(&mut self.a, r(6), base + u64::from(delta));
            self.a.emit(a::sub(X, r(6), at, r(6), Lsl, 0));
            from = r(6);
        } else if delta != 0 {
            self.a.emit(a::sub_imm(X, r(6), at, delta, false));
            from = r(6);
        }
        self.a.emit(a::and_imm(X, r(6), from, mask));
        self.a.offset() / 4 - 1
    }

    fn above(&self) -> u64 {
        self.window.map_or(0, |w| !(w.width as u64 - 1))
    }

    /// Branch to `miss` unless `at` lies in the aperture.
    pub fn inside(&mut self, at: Reg, miss: Label) {
        let above = self.above();
        self.test(at, 0, above);
        self.a.cbz(X, true, r(6), miss);
    }

    /// Whether x6 already holds `mask` of this operand, or of one so close
    /// below it that the trailing guard covers the difference.
    fn inherit(&mut self, at: Reg, bytes: u32, mask: u64) -> Option<Guard> {
        let slack = self.window.map_or(0, |w| w.guard_end - w.width) as u64;
        let now = self.a.offset() / 4;
        let access = self.accesses.last()?;
        let mut guard = access.guard?;
        let same = access.rip == self.rip && !access.passed;
        let between = access.end..now;
        let kept = |reg| {
            !self.a.words()[between.clone()]
                .iter()
                .any(|&w| writes(w, reg))
        };
        if mask & !ALIGN == 0 || !kept(r(6)) {
            return None;
        }
        if same {
            if access.home != at || !kept(at) {
                return None;
            }
        } else {
            guard.delta += access.follow?;
        }
        let align = mask & ALIGN;
        if guard.delta >= 4096
            || guard.delta != 0 && u64::from(guard.delta + bytes) > slack
            || u64::from(guard.delta) & align != 0
        {
            return None;
        }
        if guard.mask & align != align {
            // The load of an update can answer for the store as well.
            let test = access.test.filter(|_| same)?;
            guard.mask |= align;
            let word = self.a.words()[test];
            let from = r((word >> 5 & 31) as u8);
            self.a.words_mut()[test] = a::and_imm(X, r(6), from, guard.mask);
        }
        let access = self.accesses.last_mut().unwrap();
        if same {
            access.mask |= align;
            access.guard = Some(guard);
        }
        for access in self.accesses.iter_mut().rev() {
            access.carry = true;
            if !access.passed {
                break;
            }
        }
        Some(guard)
    }

    // Split pairs and TLB misses commit just the first guest access, then
    // dispatch the second RIP with its own permission and fuel boundary.
    pub fn pair_access(&mut self, word: u32, first: Reg, write: bool, done: Label) {
        let checked = self.a.label();
        self.crossing(EA, 16, checked);
        self.a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
        self.access(word, 16);
        let soft = self.a.label();
        let site = self.sites.last_mut().unwrap();
        site.checked = Some(soft);
        site.tlb_rip = Some(self.rip);
        let paired = self.a.label();
        self.a.bind(paired);
        let single = if write { a::str } else { a::ldr };
        let access = self.entry(single(X, first, PTR, 0), 8, write, Address::Pointer);
        self.accesses.push(Access {
            soft,
            pair: Some((word, paired)),
            checked,
            done,
            ..access
        });
    }

    fn entry(&mut self, word: u32, bytes: u32, write: bool, address: Address) -> Access {
        Access {
            soft: self.a.label(),
            lookup: self.a.label(),
            triage: self.a.label(),
            direct: self.a.label(),
            pair: None,
            address,
            home: EA,
            rip: self.rip,
            mask: 0,
            test: None,
            inherited: false,
            guard: None,
            passed: false,
            carry: false,
            follow: None,
            end: 0,
            aligned: None,
            next: None,
            commit: None,
            owed: vec![],
            completed: 0,
            restore_flags: false,
            locked: false,
            checked: self.a.label(),
            done: self.a.label(),
            slow: self.slow,
            word,
            bytes,
            write,
        }
    }

    pub fn transfer(&mut self, word: u32, bytes: u32, write: bool, proven: bool) {
        self.guarded(word, bytes, write, proven, None);
    }

    /// Access 16 bytes which have to be aligned. Otherwise stop at `slow`.
    pub fn transfer_aligned(&mut self, word: u32, write: bool, proven: bool) {
        self.guarded(word, 16, write, proven, Some(self.slow));
    }

    fn guarded(
        &mut self,
        word: u32,
        bytes: u32,
        write: bool,
        proven: bool,
        aligned: Option<Label>,
    ) {
        let Place { reg: at, fixed } = std::mem::take(&mut self.place);
        let mut access = self.entry(word, bytes, write, Address::Pointer);
        access.home = at;
        access.aligned = aligned;
        let open = proven || self.elide;
        let split = write
            && bytes > 1
            && aligned.is_none()
            && !fixed.is_some_and(|at| at % 4096 + u64::from(bytes) <= 4096)
            && !self
                .stack_offset
                .is_some_and(|d| bytes <= 8 && d % i64::from(bytes) == 0);
        // An aligned store stays in its page. One test serves both checks.
        // Sixteen bytes are often misaligned, so look at the page itself.
        let wide = split && bytes > 8;
        if self.window.is_some() && (aligned.is_some() || split && !wide) {
            access.mask = u64::from(bytes) - 1;
        }
        if !open {
            access.mask |= self.above();
        }
        if !open && self.window.is_none() {
            if let Some(slow) = aligned {
                self.test(at, 0, ALIGN);
                self.a.cbz(X, true, r(6), slow);
            }
            self.a.b(access.lookup);
        } else if access.mask != 0 {
            if let Some(guard) = self.inherit(at, bytes, access.mask) {
                access.inherited = true;
                access.guard = Some(guard);
            } else {
                access.test = Some(self.test(at, 0, access.mask));
                access.guard = (access.mask > ALIGN).then_some(Guard {
                    mask: access.mask,
                    delta: 0,
                });
            }
            self.a.cbz(X, true, r(6), access.triage);
        }
        if wide {
            self.crossing(at, bytes, access.lookup);
            access.guard = None;
        }
        self.a.bind(access.direct);
        if let Some(word) = indexed(word, at) {
            access.address = Address::Indexed(at);
            self.access(word, bytes);
        } else {
            self.a.emit(a::add(X, PTR, BASE, at, Lsl, 0));
            self.access(word, bytes);
        }
        self.publish(access);
    }

    fn publish(&mut self, mut access: Access) {
        let site = self.sites.last_mut().unwrap();
        site.checked = Some(access.soft);
        site.tlb_rip = Some(self.rip);
        site.address = access.address;
        self.a.bind(access.done);
        access.end = self.a.offset() / 4;
        if access.mask == 0
            && let Some(before) = self.accesses.last()
            && !self.a.words()[before.end..access.end]
                .iter()
                .any(|&w| writes(w, r(6)))
        {
            access.passed = before.guard.is_some();
            access.guard = before.guard;
        }
        self.accesses.push(access);
    }

    pub fn frame(&mut self, reg: Reg, bytes: u32, write: bool) -> bool {
        let Some(d) = self.stack_offset else {
            return false;
        };
        if !matches!(bytes, 4 | 8) || d % i64::from(bytes) != 0 {
            return false;
        }
        let size = if bytes == 8 { X } else { a::Size::W };
        let op = if write { a::str } else { a::ldr };
        let word = if (0..4096 * i64::from(bytes)).contains(&d) {
            op(size, reg, STACK, d as u32)
        } else if (-256..0).contains(&d) {
            let op = if write { a::stur } else { a::ldur };
            op(size, reg, STACK, d as i32)
        } else {
            return false;
        };
        let access = self.entry(op(size, reg, PTR, 0), bytes, write, Address::Stack(d));
        self.a.bind(access.direct);
        self.access(word, bytes);
        self.publish(access);
        true
    }

    pub fn sparse_pointer(&mut self, write: bool, miss: Label) {
        let a = &mut self.a;
        a.emit(a::ldr(X, PTR, RUN, offset_of!(Runtime, tlb) as u32));
        if write {
            const WRITE: usize = offset_of!(NativeTlb, write);
            const { assert!(WRITE.is_multiple_of(4096)) };
            a.emit(a::add_imm(X, PTR, PTR, (WRITE >> 12) as u32, true));
        }
        let hit = a.label();
        a.emit_all(&[
            a::ubfx(X, r(6), EA, 12, TLB_BITS),
            a::add(X, PTR, PTR, r(6), Lsl, 5),
            a::ldr(X, r(6), PTR, 0),
            a::cmp(X, r(6), EA, Lsr, 12),
        ]);
        a.b_cond(Cond::Eq, hit);
        a.emit_all(&[
            a::add_imm(X, PTR, PTR, 16, false),
            a::ldr(X, r(6), PTR, 0),
            a::cmp(X, r(6), EA, Lsr, 12),
        ]);
        a.b_cond(Cond::Ne, miss);
        a.bind(hit);
        a.emit_all(&[a::ldr(X, PTR, PTR, 8), a::add(X, PTR, PTR, EA, Lsl, 0)]);
    }

    /// Return to the main path with the x6 which a later access expects. The
    /// checked owner leaves it nonzero, and that access then tests again.
    fn resume(&mut self, op: &Access, done: Label) {
        if op.carry && op.passed {
            self.a.emit(a::movz(X, r(6), 1, 0));
        } else if let Some(guard) = op.guard.filter(|_| op.carry) {
            self.test(EA, guard.delta, guard.mask);
        }
        self.a.b(done);
    }

    pub fn cold_memory(&mut self, insns: &[Instruction], exit: Label) {
        if self.accesses.is_empty() {
            return;
        }
        let call = self.a.label();
        for op in std::mem::take(&mut self.accesses) {
            let (word, done) = op.pair.unwrap_or((op.word, op.done));
            // A failed guard can only mean that its own operand is misaligned
            // or that the one it was inherited from failed.
            let recheck = op.inherited || op.mask & ALIGN != 0;
            if recheck {
                let above = op.mask & !ALIGN != 0;
                self.a.bind(op.triage);
                if let Some(slow) = op.aligned {
                    self.test(op.home, 0, ALIGN);
                    self.a.cbz(X, true, r(6), slow);
                }
                if above {
                    self.inside(op.home, op.lookup);
                }
                if op.aligned.is_none() && op.write {
                    self.crossing(op.home, op.bytes, op.lookup);
                }
                if op.carry {
                    self.a.emit(a::movz(X, r(6), 1, 0));
                }
                self.a.b(op.direct);
            }
            let a = &mut self.a;
            a.bind(op.soft);
            if let Address::Stack(d) = op.address {
                a.emit(a::sub(X, EA, STACK, BASE, Lsl, 0));
                imm(a, r(6), d as u64);
                a.emit(a::add(X, EA, EA, r(6), Lsl, 0));
            } else if op.home != EA {
                a.emit(a::mov(X, EA, op.home));
            }
            // A patched direct site may later run under a private lease.
            // Workers have no memory owner and the grant proves this
            // original aperture access is open, even on a cold TLB.
            let hit = a.label();
            a.emit(a::ldr(X, r(6), RUN, offset_of!(Runtime, memory) as u32));
            a.cbz(X, true, r(6), hit);
            a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
            a.emit(word);
            self.resume(&op, done);
            if !recheck {
                self.a.bind(op.triage);
            }
            self.a.bind(op.lookup);
            if op.home != EA {
                self.a.emit(a::mov(X, EA, op.home));
            }
            self.a.bind(hit);
            if op.pair.is_none() {
                self.crossing(EA, op.bytes, op.checked);
            }
            // Keep sparse locked stores on the owner's word-atomic path.
            if !op.locked {
                self.sparse_pointer(op.write, op.checked);
                self.a.emit(word);
                self.resume(&op, done);
            }
            let a = &mut self.a;
            a.bind(op.checked);
            a.emit(a::add_imm(
                X,
                PTR,
                RUN,
                offset_of!(Runtime, bytes) as u32,
                false,
            ));
            if op.write {
                a.emit(op.word);
            }
            imm(
                a,
                r(6),
                u64::from(op.bytes)
                    | if op.write { 32 } else { 0 }
                    | if op.next.is_some() { 64 } else { 0 }
                    | if op.locked { 128 } else { 0 },
            );
            a.emit(a::stp(X, Index::Pre, STACK, Reg::ZR, Reg::ZR, -16));
            a.bl(call);
            a.emit(a::ldp(X, Index::Post, STACK, Reg::ZR, Reg::ZR, 16));
            if op.restore_flags {
                let accepted = a.label();
                a.cbz(X, true, r(6), accepted);
                a.emit(a::mov(X, super::abi::FLAGS, r(5)));
                a.b(op.slow);
                a.bind(accepted);
            } else {
                a.cbz(X, false, r(6), op.slow);
            }
            if let Some(next) = op.next {
                a.tbz(false, r(6), 1, op.done);
                if let Some(words) = op.commit {
                    a.emit_all(&words);
                }
                self.settle(insns, &op.owed, None);
                super::tier1::refund_tail(&mut self.a, insns.len() as u32, op.completed);
                imm(&mut self.a, super::abi::NEXT, next);
                self.a.b(exit);
                continue;
            }
            if !op.write {
                a.emit(op.word);
            }
            a.b(op.done);
        }
        self.a.bind(call);
        checked_call(&mut self.a);
    }
}

/// Turn an access to one register at `[PTR]` into `[BASE, at]`.
fn indexed(word: u32, at: Reg) -> Option<u32> {
    const UNSIGNED: u32 = 0x3900_0000;
    let register = PTR.number() << 5;
    (word & 0x3b3f_ffe0 == UNSIGNED | register).then_some(
        word & !(1 << 24 | register)
            | 1 << 21
            | at.number() << 16
            | 0b011 << 13
            | 1 << 11
            | BASE.number() << 5,
    )
}

unsafe extern "C" fn checked(run: *mut Runtime, addr: u64, op: usize) -> u64 {
    // SAFETY: enter_native lends the owner exclusively to this invocation.
    let run = unsafe { &mut *run };
    let memory = unsafe { &mut *run.memory };
    let data = &mut run.bytes[..op & 31];
    let generation = memory.code_generation();
    let result = if op & 32 != 0 {
        // A code write must return to dispatch before the next instruction.
        if op & 64 == 0 && memory.overlaps_code(addr, data.len()) {
            return 0;
        }
        if op & 128 != 0 {
            memory.write_locked(addr, data)
        } else {
            memory.write(addr, data)
        }
    } else {
        memory.read(addr, data)
    };
    if result.is_err() {
        return 0;
    }
    memory.fill_tlb(addr);
    if memory.code_generation() == generation {
        1
    } else {
        2
    }
}

fn checked_call(a: &mut Asm) {
    let sp = Reg::ZR;
    // x6 carries the descriptor and result. x18 is never touched.
    for n in (0..18).step_by(2) {
        a.emit(a::stp(X, Index::Pre, r(n), r(n + 1), sp, -16));
    }
    for n in (0..8).chain(16..32).step_by(2) {
        a.emit(a::stp_v(
            Q,
            Index::Pre,
            VReg::new(n),
            VReg::new(n + 1),
            sp,
            -32,
        ));
    }
    a.emit_all(&[
        a::mrs_fpsr(r(3)),
        a::mrs_fpcr(r(4)),
        a::stp(X, Index::Pre, r(3), r(4), sp, -16),
        a::stp(X, Index::Pre, Reg::LR, Reg::ZR, sp, -16),
        a::msr_fpcr(Reg::ZR),
        a::mov(X, r(0), RUN),
        a::mov(X, r(1), EA),
        a::mov(X, r(2), r(6)),
    ]);
    imm(a, r(3), checked as *const () as usize as u64);
    a.emit_all(&[
        a::blr(r(3)),
        a::mov(X, r(6), r(0)),
        a::ldp(X, Index::Post, Reg::LR, Reg::ZR, sp, 16),
        a::ldp(X, Index::Post, r(3), r(4), sp, 16),
        a::msr_fpcr(r(4)),
        a::msr_fpsr(r(3)),
    ]);
    for n in (0..8).chain(16..32).rev().filter(|n| n % 2 == 0) {
        a.emit(a::ldp_v(
            Q,
            Index::Post,
            VReg::new(n),
            VReg::new(n + 1),
            sp,
            32,
        ));
    }
    for n in (0..18).step_by(2).rev() {
        a.emit(a::ldp(
            X,
            Index::Post,
            if n == 6 { Reg::ZR } else { r(n) },
            r(n + 1),
            sp,
            16,
        ));
    }
    a.emit(a::ret(Reg::LR));
}
