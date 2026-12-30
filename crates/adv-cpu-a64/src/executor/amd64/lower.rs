//! Fixed-register lowering. No architectural destination is changed until
//! every faulting input and the complete store have been accepted.
use super::{
    abi::{self, BASE, EA, FLAGS, G, OFF, PTR, STATE, imm, r},
    fault::Site,
};
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Cond, Reg,
        Shift::{Lsl, Lsr},
        Size::{W, X},
    },
    translate::front::amd64::{ConditionCode, Gpr, Instruction, K, M, R, addr32, gpr, width},
};
use adv_cpu_core::amd64::{Amd64State, NativeAperture};
use std::mem::offset_of;

pub(super) struct Lower<'a> {
    pub a: Asm,
    pub window: Option<&'a NativeAperture>,
    pub sites: Vec<Site>,
    pub slow: Label,
    pub rip: u64,
    pub elide: bool,
    pub fp_armed: bool,
    pub stack_offset: Option<i64>,
    pub dead_flags: bool,
    pub features: adv_cpu_core::HostFeatures,
}

impl Lower<'_> {
    pub fn read(&mut self, reg: Gpr, to: Reg) {
        let source = abi::pinned(reg.index).unwrap_or_else(|| {
            self.a.emit(a::ldr(X, to, STATE, reg.index as u32 * 8));
            to
        });
        if reg.bits < 32 {
            self.a.emit(a::ubfx(X, to, source, reg.shift, reg.bits))
        } else if source != to || reg.bits == 32 {
            self.a
                .emit(a::mov(if reg.bits == 32 { W } else { X }, to, source))
        }
    }

    pub fn write(&mut self, reg: Gpr, from: Reg) {
        let pinned = abi::pinned(reg.index);
        let dst = pinned.unwrap_or(r(7));
        if reg.bits < 32 {
            if pinned.is_none() {
                self.a.emit(a::ldr(X, dst, STATE, reg.index as u32 * 8))
            }
            self.a.emit(a::bfi(X, dst, from, reg.shift, reg.bits))
        } else {
            self.a
                .emit(a::mov(if reg.bits == 32 { W } else { X }, dst, from))
        }
        if pinned.is_none() {
            self.a.emit(a::str(X, dst, STATE, reg.index as u32 * 8))
        }
    }

    pub fn address(&mut self, i: &Instruction) {
        if let Some(delta) = self.stack_offset {
            super::tier2::folded_address(self, delta);
            return;
        }
        let size = if addr32(i) { W } else { X };
        let base = i.memory_base();
        let disp = i.memory_displacement64();
        if base == R::None || i.is_ip_rel_memory_operand() {
            imm(
                &mut self.a,
                EA,
                if size == W { disp as u32 as u64 } else { disp },
            )
        } else {
            self.read(gpr(base), EA);
            if disp != 0 {
                imm(&mut self.a, r(6), disp);
                self.a.emit(a::add(size, EA, EA, r(6), Lsl, 0));
            }
        }
        if i.memory_index() != R::None {
            self.read(gpr(i.memory_index()), r(6));
            self.a.emit(a::add(
                size,
                EA,
                EA,
                r(6),
                Lsl,
                i.memory_index_scale().trailing_zeros(),
            ));
        }
        if i.mnemonic() != M::Lea && matches!(i.memory_segment(), R::FS | R::GS) {
            let field = if i.memory_segment() == R::FS {
                offset_of!(Amd64State, fs_base)
            } else {
                offset_of!(Amd64State, gs_base)
            };
            self.a.emit_all(&[
                a::ldr(X, r(6), STATE, field as u32),
                a::add(X, EA, EA, r(6), Lsl, 0),
            ]);
        }
    }

    pub fn proven(&self, i: &Instruction, bytes: u32) -> bool {
        let Some(window) = self.window else {
            return false;
        };
        let base = window.guest_base().0;
        let covers = |lo: u64, hi: u64| {
            lo >= base
                && hi
                    .checked_add(bytes as u64 - 1)
                    .is_some_and(|last| last - base < window.guard_offsets().end as u64)
        };
        if matches!(i.memory_segment(), R::GS | R::FS) {
            return false;
        }
        if i.is_ip_rel_memory_operand()
            || (i.memory_base() == R::None && i.memory_index() == R::None)
        {
            let at = i.memory_displacement64();
            return covers(at, at);
        }
        addr32(i) && covers(0, u32::MAX.into())
    }

    /// Subtraction in X width rejects both below-base and above-window EAs.
    /// The guard leaves NZCV alone. Stores crossing a guest page replay
    /// through the page owner before *either* page is modified.
    pub fn guard(&mut self, bytes: u32, write: bool, proven: bool) {
        let Some(window) = self.window else {
            self.a.b(self.slow);
            return;
        };
        let offset = if window.guest_base().0 != 0 {
            self.a.emit(a::sub(X, OFF, EA, G, Lsl, 0));
            OFF
        } else {
            EA
        };
        if !proven && !self.elide {
            self.a
                .emit(a::lsr_imm(X, r(6), offset, window.width().trailing_zeros()));
            self.a.cbz(X, true, r(6), self.slow);
        }
        if write && bytes > 1 {
            self.a.emit_all(&[
                a::and_imm(X, r(6), offset, 4095),
                a::add_imm(X, r(6), r(6), bytes - 1, false),
                a::lsr_imm(X, r(6), r(6), 12),
            ]);
            self.a.cbz(X, true, r(6), self.slow);
        }
        self.a.emit(a::add(X, PTR, BASE, offset, Lsl, 0));
    }

    pub fn access(&mut self, word: u32, width: u32) {
        self.sites.push(Site {
            offset: self.a.offset(),
            rip: self.rip,
            width,
            resume: 0,
            store_next: None,
        });
        self.a.emit(word)
    }

    pub fn memory(&mut self, reg: Reg, bytes: u32, write: bool, proven: bool) {
        self.guard(bytes, write, proven);
        let word = match (write, bytes) {
            (true, 1) => a::strb(reg, PTR, 0),
            (false, 1) => a::ldrb(reg, PTR, 0),
            (true, 2) => a::strh(reg, PTR, 0),
            (false, 2) => a::ldrh(reg, PTR, 0),
            (true, 4) => a::str(W, reg, PTR, 0),
            (false, 4) => a::ldr(W, reg, PTR, 0),
            (true, 8) => a::str(X, reg, PTR, 0),
            (false, 8) => a::ldr(X, reg, PTR, 0),
            _ => unreachable!(),
        };
        if !write && self.features.contains(adv_cpu_core::HostFeatures::RCPC) {
            // LDAPR has a natural alignment requirement. Preserve unaligned MOV.
            let ordinary = self.a.label();
            let done = self.a.label();
            if bytes > 1 {
                self.a.emit(a::and_imm(X, r(6), EA, u64::from(bytes - 1)));
                self.a.cbz(X, true, r(6), ordinary);
            }
            self.access(
                0x38bf_c000 | bytes.trailing_zeros() << 30 | PTR.number() << 5 | reg.number(),
                bytes,
            );
            self.a.b(done);
            self.a.bind(ordinary);
            self.access(word, bytes);
            self.a.bind(done);
        } else {
            self.access(word, bytes);
        }
    }

    pub fn source(&mut self, i: &Instruction, n: u32, to: Reg) {
        match i.op_kind(n) {
            K::Register => self.read(gpr(i.op_register(n)), to),
            K::Memory => {
                self.address(i);
                let bytes = i.memory_size().size() as u32;
                self.memory(to, bytes, false, self.proven(i, bytes))
            }
            // iced sign-extends these to u64. Keep only the guest operand
            // bits so the bit above a narrow result holds the actual carry.
            K::Immediate8to16 => imm(&mut self.a, to, u64::from(i.immediate8to16() as u16)),
            K::Immediate8to32 => imm(&mut self.a, to, u64::from(i.immediate8to32() as u32)),
            _ => imm(&mut self.a, to, i.immediate(n)),
        }
    }

    pub fn condition(&mut self, c: ConditionCode) -> Cond {
        use ConditionCode as C;
        let bit = match c {
            C::o | C::no => 11,
            C::b | C::ae => 0,
            C::e | C::ne => 6,
            C::s | C::ns => 7,
            C::p | C::np => 2,
            C::be | C::a => {
                self.a.emit(a::orr(X, r(5), FLAGS, FLAGS, Lsr, 6));
                0
            }
            C::l | C::ge | C::le | C::g => {
                self.a.emit(a::eor(X, r(5), FLAGS, FLAGS, Lsr, 4));
                if matches!(c, C::le | C::g) {
                    self.a.emit(a::orr(X, r(5), r(5), FLAGS, Lsl, 1))
                }
                7
            }
            C::None => unreachable!(),
        };
        let from = if matches!(c, C::be | C::a | C::l | C::ge | C::le | C::g) {
            r(5)
        } else {
            FLAGS
        };
        self.a.emit(a::tst_imm(X, from, 1 << bit));
        if matches!(c, C::o | C::b | C::e | C::be | C::s | C::p | C::l | C::le) {
            Cond::Ne
        } else {
            Cond::Eq
        }
    }

    pub fn scalar(&mut self, i: &Instruction) {
        if matches!(i.mnemonic(), M::Nop | M::Endbr64) {
            return;
        }
        if i.mnemonic() == M::Lea {
            self.address(i);
            self.write(gpr(i.op0_register()), EA);
            return;
        }
        if matches!(i.mnemonic(), M::Inc | M::Dec) {
            imm(&mut self.a, r(1), 1)
        } else {
            self.source(i, 1, r(1))
        }
        let bits = width(i);
        if i.op0_kind() == K::Memory {
            self.address(i);
            self.memory(r(1), bits / 8, true, self.proven(i, bits / 8));
            self.sites.last_mut().unwrap().store_next = Some(i.next_ip());
            return;
        }
        let dst = gpr(i.op0_register());
        if i.mnemonic() == M::Mov {
            self.write(dst, r(1));
            return;
        }
        self.read(dst, r(0));
        if i.condition_code() != ConditionCode::None {
            let cond = self.condition(i.condition_code());
            self.a.emit(a::csel(X, r(2), r(1), r(0), cond));
        } else {
            self.alu(i.mnemonic(), bits);
        }
        if !matches!(i.mnemonic(), M::Cmp | M::Test) {
            self.write(dst, r(2))
        }
    }

    /// Inputs x0,x1, result x2. AF is undefined for logic and stays intact.
    pub fn alu(&mut self, op: M, bits: u32) {
        let size = if bits == 64 { X } else { W };
        let sub = matches!(op, M::Sub | M::Sbb | M::Cmp | M::Dec);
        let logic = matches!(op, M::And | M::Or | M::Xor | M::Test);
        let x = r(0);
        let y = r(1);
        let z = r(2);
        let flagm = self.features.contains(adv_cpu_core::HostFeatures::FLAGM);
        let a = &mut self.a;
        if matches!(op, M::Adc | M::Sbb) {
            if flagm {
                a.emit(a::rmif(FLAGS, 63, 2));
                if sub {
                    a.emit(a::CFINV)
                }
            } else {
                a.emit(a::and_imm(X, r(3), FLAGS, 1));
                if sub {
                    a.emit(a::subs(X, Reg::ZR, Reg::ZR, r(3), Lsl, 0))
                } else {
                    a.emit(a::cmp_imm(X, r(3), 1, false))
                }
            }
            a.emit(if sub {
                a::sbcs(size, z, x, y)
            } else {
                a::adcs(size, z, x, y)
            })
        } else {
            let emit = match op {
                M::And | M::Test => a::ands,
                M::Or => a::orr,
                M::Xor => a::eor,
                M::Sub | M::Cmp | M::Dec => a::subs,
                _ => a::adds,
            };
            a.emit(emit(size, z, x, y, Lsl, 0))
        }
        if self.dead_flags {
            return;
        }
        if logic {
            a.emit_all(&[
                a::bfi(X, FLAGS, Reg::ZR, 0, 1),
                a::bfi(X, FLAGS, Reg::ZR, 11, 1),
            ]);
        } else {
            if !matches!(op, M::Inc | M::Dec) {
                if bits < 32 {
                    a.emit(a::lsr_imm(W, r(3), z, bits))
                } else {
                    a.emit(a::cset(W, r(3), if sub { Cond::Lo } else { Cond::Hs }))
                }
                a.emit(a::bfi(X, FLAGS, r(3), 0, 1));
            }
            a.emit(a::eor(X, r(3), x, y, Lsl, 0));
            if bits < 32 {
                a.emit(a::eor(X, r(4), x, z, Lsl, 0));
                let emit = if sub { a::and } else { a::bic };
                a.emit_all(&[
                    emit(W, r(4), r(4), r(3), Lsl, 0),
                    a::lsr_imm(W, r(4), r(4), bits - 1),
                ]);
            } else {
                a.emit(a::cset(W, r(4), Cond::Vs))
            }
            a.emit_all(&[
                a::bfi(X, FLAGS, r(4), 11, 1),
                a::eor(W, r(3), r(3), z, Lsl, 0),
                a::lsr_imm(W, r(3), r(3), 4),
                a::bfi(X, FLAGS, r(3), 4, 1),
            ]);
        }
        self.result_flags(bits);
    }

    pub fn result_flags(&mut self, bits: u32) {
        let size = if bits == 64 { X } else { W };
        let z = r(2);
        let a = &mut self.a;
        if bits < 32 && self.features.contains(adv_cpu_core::HostFeatures::FLAGM) {
            // SETF8 / SETF16 computes Z from exactly the destination width.
            a.emit(0x3a00_080d | u32::from(bits == 16) << 14 | z.number() << 5);
        } else {
            if bits < 32 {
                a.emit(a::ubfx(W, z, z, 0, bits));
            }
            a.emit(a::cmp_imm(size, z, 0, false));
        }
        a.emit_all(&[
            a::cset(W, r(3), Cond::Eq),
            a::bfi(X, FLAGS, r(3), 6, 1),
            a::lsr_imm(size, r(3), z, bits - 1),
            a::bfi(X, FLAGS, r(3), 7, 1),
            a::eor(W, r(3), z, z, Lsr, 4),
            a::eor(W, r(3), r(3), r(3), Lsr, 2),
            a::eon(W, r(3), r(3), r(3), Lsr, 1),
            a::bfi(X, FLAGS, r(3), 2, 1),
        ]);
    }
}
