//! A direct fault joins the sparse TLB path. Split operands, locked
//! stores and misses use the checked memory owner.
use super::{
    abi::{BASE, EA, PTR, RUN, STACK, imm, r},
    fault::Address,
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

pub(super) struct Access {
    // A direct fault and an aperture miss join the same TLB lookup.
    soft: Label,
    lookup: Label,
    // A hit completes both operations. A checked miss commits only the first.
    pair: Option<(u32, Label)>,
    address: Address,
    pub next: Option<u64>,
    /// State changes still due when a store retires its own code at `next`.
    pub commit: Option<[u32; 3]>,
    /// Flags a stop at `next` still has to compute.
    pub owed: Vec<super::flags::Owed>,
    pub restore_flags: bool,
    pub locked: bool,
    checked: Label,
    done: Label,
    slow: Label,
    word: u32,
    bytes: u32,
    write: bool,
}

impl Lower<'_> {
    fn crossing(&mut self, width: u32, miss: Label) {
        if width > 1 {
            self.a.emit_all(&[
                a::and_imm(X, r(6), EA, 4095),
                a::add_imm(X, r(6), r(6), width - 1, false),
            ]);
            self.a.tbz(true, r(6), 12, miss);
        }
    }

    pub fn aperture(&mut self, miss: Label) {
        let Some(w) = self.window else {
            self.a.b(miss);
            return;
        };
        let off = if w.base != 0 {
            imm(&mut self.a, r(6), w.base);
            self.a.emit(a::sub(X, r(6), EA, r(6), Lsl, 0));
            r(6)
        } else {
            EA
        };
        self.a
            .emit(a::lsr_imm(X, r(6), off, w.width.trailing_zeros()));
        self.a.cbz(X, true, r(6), miss);
    }

    // Split pairs and TLB misses commit just the first guest access, then
    // dispatch the second RIP with its own permission and fuel boundary.
    pub fn pair_access(&mut self, word: u32, first: Reg, write: bool, done: Label) {
        let checked = self.a.label();
        self.crossing(16, checked);
        self.a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
        self.access(word, 16);
        let soft = self.a.label();
        let site = self.sites.last_mut().unwrap();
        site.checked = Some(soft);
        site.tlb_rip = Some(self.rip);
        let paired = self.a.label();
        self.a.bind(paired);
        let single = if write { a::str } else { a::ldr };
        self.accesses.push(Access {
            soft,
            lookup: self.a.label(),
            pair: Some((word, paired)),
            address: Address::Pointer,
            checked,
            done,
            slow: self.slow,
            word: single(X, first, PTR, 0),
            bytes: 8,
            write,
            next: None,
            commit: None,
            owed: vec![],
            restore_flags: false,
            locked: false,
        });
    }

    pub fn transfer(&mut self, word: u32, bytes: u32, write: bool, proven: bool) {
        let sparse = self.a.label();
        let checked = self.a.label();
        let done = self.a.label();
        if !proven && !self.elide {
            self.aperture(sparse);
        }
        if write
            && !self
                .stack_offset
                .is_some_and(|d| bytes <= 8 && d % i64::from(bytes) == 0)
        {
            self.crossing(bytes, checked);
        }
        let address = if let Some(word) = indexed(word) {
            self.access(word, bytes);
            Address::Indexed(EA)
        } else {
            self.a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
            self.access(word, bytes);
            Address::Pointer
        };
        let soft = self.a.label();
        let site = self.sites.last_mut().unwrap();
        site.checked = Some(soft);
        site.tlb_rip = Some(self.rip);
        site.address = address;
        self.a.bind(done);
        self.accesses.push(Access {
            soft,
            lookup: sparse,
            pair: None,
            address,
            next: None,
            commit: None,
            owed: vec![],
            restore_flags: false,
            locked: false,
            checked,
            done,
            slow: self.slow,
            word,
            bytes,
            write,
        });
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
        self.direct_access(word, op(size, reg, PTR, 0), bytes, write, Address::Stack(d));
        true
    }

    pub fn indexed_load(&mut self, dst: Reg, index: Reg, bytes: u32) {
        let size = if bytes == 8 { X } else { a::Size::W };
        self.direct_access(
            a::with_x_index(a::ldr_reg(size, dst, BASE, index, false)),
            a::ldr(size, dst, PTR, 0),
            bytes,
            false,
            Address::Indexed(index),
        );
    }

    fn direct_access(
        &mut self,
        word: u32,
        checked_word: u32,
        bytes: u32,
        write: bool,
        address: Address,
    ) {
        let checked = self.a.label();
        let done = self.a.label();
        self.access(word, bytes);
        let soft = self.a.label();
        let site = self.sites.last_mut().unwrap();
        site.checked = Some(soft);
        site.tlb_rip = Some(self.rip);
        site.address = address;
        self.a.bind(done);
        self.accesses.push(Access {
            soft,
            lookup: self.a.label(),
            pair: None,
            checked,
            done,
            address,
            slow: self.slow,
            word: checked_word,
            bytes,
            write,
            next: None,
            commit: None,
            owed: vec![],
            restore_flags: false,
            locked: false,
        });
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

    pub fn cold_memory(&mut self, insns: &[Instruction], exit: Label) {
        if self.accesses.is_empty() {
            return;
        }
        let call = self.a.label();
        for op in std::mem::take(&mut self.accesses) {
            let (word, done) = op.pair.unwrap_or((op.word, op.done));
            let a = &mut self.a;
            a.bind(op.soft);
            match op.address {
                Address::Pointer => {}
                Address::Indexed(index) if index == EA => {}
                Address::Indexed(index) => a.emit(a::mov(X, EA, index)),
                Address::Stack(d) => {
                    a.emit(a::sub(X, EA, STACK, BASE, Lsl, 0));
                    imm(a, r(6), d as u64);
                    a.emit(a::add(X, EA, EA, r(6), Lsl, 0));
                }
            }
            // A patched direct site may later run under a private lease.
            // Workers have no memory owner and the grant proves this
            // original aperture access is open, even on a cold TLB.
            a.emit(a::ldr(X, r(6), RUN, offset_of!(Runtime, memory) as u32));
            a.cbz(X, true, r(6), op.lookup);
            a.emit(a::add(X, PTR, BASE, EA, Lsl, 0));
            a.emit(word);
            a.b(done);
            a.bind(op.lookup);
            if op.pair.is_none() {
                self.crossing(op.bytes, op.checked);
            }
            // Keep sparse locked stores on the owner's word-atomic path.
            if !op.locked {
                self.sparse_pointer(op.write, op.checked);
                self.a.emit(word);
                self.a.b(done);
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

/// Turn an access to one register at `[PTR]` into `[BASE, EA]`.
fn indexed(word: u32) -> Option<u32> {
    const UNSIGNED: u32 = 0x3900_0000;
    let register = PTR.number() << 5;
    (word & 0x3b3f_ffe0 == UNSIGNED | register).then_some(
        word & !(1 << 24 | register)
            | 1 << 21
            | EA.number() << 16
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
