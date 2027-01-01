//! Fixed-register lowering. No architectural destination is changed until
//! every faulting input and the complete store have been accepted.
use super::{
    abi::{self, EA, FLAGS, PTR, RUN, imm, r},
    fault::Site,
};
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Cond, Reg,
        Shift::{Lsl, Lsr},
        Size::{W, X},
    },
    translate::front::amd64::{
        ConditionCode, Gpr, Instruction, K, M, R, RflagsBits as F, addr32, gpr, width,
    },
};
use adv_cpu_core::amd64::NativeAperture;
use std::mem::offset_of;

/// Translation needs only geometry, never the owner's mappings.
#[derive(Clone, Copy)]
pub(super) struct Window {
    pub base: u64,
    pub width: usize,
    pub guard_end: usize,
}

impl From<&NativeAperture> for Window {
    fn from(w: &NativeAperture) -> Self {
        Self {
            base: w.guest_base().0,
            width: w.width(),
            guard_end: w.guard_offsets().end,
        }
    }
}

pub(super) struct Lower<'a> {
    pub a: Asm,
    pub window: Option<&'a Window>,
    pub sites: Vec<Site>,
    pub accesses: Vec<super::memory::Access>,
    pub slow: Label,
    pub rip: u64,
    pub elide: bool,
    pub fp_armed: bool,
    pub fp_bounds: bool,
    pub fp_discards: Vec<(Label, Label)>,
    pub stack_offset: Option<i64>,
    /// The operand of the next access, which resets this to x12.
    pub place: super::memory::Place,
    /// Flags the current instruction has to define.
    pub want: u32,
    /// Where it keeps its inputs, to define the others at a stop.
    pub keep: Option<u8>,
    pub zero_upper: u16,
    pub features: adv_cpu_core::HostFeatures,
}

impl Lower<'_> {
    pub fn read(&mut self, reg: Gpr, to: Reg) {
        let source = abi::pinned(reg.index);
        if reg.bits < 32 {
            self.a.emit(a::ubfx(X, to, source, reg.shift, reg.bits))
        } else if source != to || reg.bits == 32 && self.zero_upper & (1 << reg.index) == 0 {
            self.a
                .emit(a::mov(if reg.bits == 32 { W } else { X }, to, source))
        }
    }

    pub fn write(&mut self, reg: Gpr, from: Reg) {
        let dst = abi::pinned(reg.index);
        if reg.bits < 32 {
            self.a.emit(a::bfi(X, dst, from, reg.shift, reg.bits))
        } else if dst != from || reg.bits == 32 {
            self.a
                .emit(a::mov(if reg.bits == 32 { W } else { X }, dst, from))
        }
    }

    /// Compute the operand address in `to`, at the width of the last step.
    fn effective(&mut self, i: &Instruction, to: Reg, last: a::Size) {
        let size = if addr32(i) { W } else { X };
        let base = i.memory_base();
        let index = i.memory_index();
        let disp = i.memory_displacement64();
        // The destination may be one of the inputs until the last step.
        let (first, step) = if index == R::None {
            (to, last)
        } else {
            (EA, size)
        };
        let mut sum = first;
        if base == R::None || i.is_ip_rel_memory_operand() {
            imm(
                &mut self.a,
                first,
                if step == W { disp as u32 as u64 } else { disp },
            )
        } else {
            let src = abi::pinned(gpr(base).index);
            if disp == 0 {
                if index == R::None {
                    self.a.emit(a::mov(step, first, src));
                } else {
                    sum = src;
                }
            } else if let Some((v, shift)) = super::flags::immediate((disp as i64).unsigned_abs()) {
                let f = if (disp as i64) < 0 {
                    a::sub_imm
                } else {
                    a::add_imm
                };
                self.a.emit(f(step, first, src, v, shift));
            } else {
                imm(&mut self.a, r(6), disp);
                self.a.emit(a::add(step, first, src, r(6), Lsl, 0));
            }
        }
        if index != R::None {
            self.a.emit(a::add(
                last,
                to,
                sum,
                abi::pinned(gpr(index).index),
                Lsl,
                i.memory_index_scale().trailing_zeros(),
            ));
        }
    }

    pub fn address(&mut self, i: &Instruction) {
        self.effective(i, EA, if addr32(i) { W } else { X });
        if i.mnemonic() != M::Lea && matches!(i.memory_segment(), R::FS | R::GS) {
            let field = if i.memory_segment() == R::FS {
                offset_of!(super::shadow::Runtime, fs_base)
            } else {
                offset_of!(super::shadow::Runtime, gs_base)
            };
            self.a.emit_all(&[
                a::ldr(X, r(6), RUN, field as u32),
                a::add(X, EA, EA, r(6), Lsl, 0),
            ]);
        }
    }

    /// Where the operand starts. A register that holds the whole address
    /// serves as it is, as long as the instruction leaves it alone.
    fn place(&self, i: &Instruction) -> super::memory::Place {
        let mut place = super::memory::Place::default();
        let base = i.memory_base();
        if matches!(i.memory_segment(), R::FS | R::GS) || i.memory_index() != R::None {
            return place;
        }
        if base == R::None || i.is_ip_rel_memory_operand() {
            place.fixed = Some(i.memory_displacement64());
        } else if i.memory_displacement64() == 0
            && (base.is_gpr64() || self.zero_upper & (1 << gpr(base).index) != 0)
        {
            place.reg = abi::pinned(gpr(base).index);
        }
        place
    }

    /// Locate the operand for the next access without copying a register.
    /// Use `address` where the code reads x12 itself.
    pub fn operand(&mut self, i: &Instruction) {
        let place = self.place(i);
        if place.reg == EA {
            self.address(i);
        }
        self.place = place;
    }

    pub fn proven(&self, i: &Instruction, bytes: u32) -> bool {
        let Some(window) = self.window else {
            return false;
        };
        let base = window.base;
        let covers = |lo: u64, hi: u64| {
            lo >= base
                && hi
                    .checked_add(bytes as u64 - 1)
                    .is_some_and(|last| last - base < window.guard_end as u64)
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

    pub fn access(&mut self, word: u32, width: u32) {
        self.sites.push(Site {
            offset: self.a.offset(),

            width,
            resume: 0,
            checked: None,
            tlb_rip: None,
            address: super::fault::Address::Pointer,
        });
        self.a.emit(word)
    }

    pub fn memory(&mut self, reg: Reg, bytes: u32, write: bool, proven: bool) {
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
        self.transfer(word, bytes, write, proven);
    }

    pub fn source(&mut self, i: &Instruction, n: u32, to: Reg) {
        match i.op_kind(n) {
            K::Register => self.read(gpr(i.op_register(n)), to),
            K::Memory => {
                self.operand(i);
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
            C::p | C::np => {
                self.a.emit_all(&[
                    a::ubfx(X, r(5), FLAGS, abi::PARITY, 8),
                    a::eor(W, r(5), r(5), r(5), Lsr, 4),
                    a::eor(W, r(5), r(5), r(5), Lsr, 2),
                    a::eor(W, r(5), r(5), r(5), Lsr, 1),
                    a::tst_imm(W, r(5), 1),
                ]);
                return if c == C::p { Cond::Eq } else { Cond::Ne };
            }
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
        if matches!(c, C::o | C::b | C::e | C::be | C::s | C::l | C::le) {
            Cond::Ne
        } else {
            Cond::Eq
        }
    }

    pub fn stage_flags(&mut self, i: &Instruction) {
        if i.op0_kind() == K::Memory {
            self.a.emit(a::mov(X, r(5), FLAGS));
        }
    }

    pub fn commit_result(&mut self, i: &Instruction) {
        if i.op0_kind() != K::Memory {
            self.write(gpr(i.op0_register()), r(2));
            return;
        }
        // The load has succeeded, but a read-only destination can still
        // reject the store. Only the refusal edge needs the old flags.
        self.place = self.place(i);
        self.memory(r(2), width(i) / 8, true, self.proven(i, width(i) / 8));
        let access = self.accesses.last_mut().unwrap();
        access.next = Some(i.next_ip());
        access.restore_flags = true;
    }

    pub fn scalar(&mut self, i: &Instruction) {
        match i.mnemonic() {
            M::Sfence => return self.a.emit(a::DMB_ISHST),
            M::Mfence => return self.a.emit(a::DMB_ISH),
            M::Nop
            | M::Endbr64
            | M::Endbr32
            | M::Rdsspd
            | M::Rdsspq
            | M::Pause
            | M::Lfence
            | M::Prefetcht0
            | M::Prefetcht1
            | M::Prefetcht2
            | M::Prefetchnta
            | M::Prefetchw => return,
            _ => {}
        }
        if matches!(i.mnemonic(), M::Mov | M::Movnti) && width(i) >= 32 {
            let bytes = width(i) / 8;
            if i.op0_kind() == K::Memory {
                let src = if i.op1_kind() == K::Register {
                    abi::pinned(gpr(i.op1_register()).index)
                } else {
                    self.source(i, 1, r(1));
                    r(1)
                };
                if !self.frame(src, bytes, true) {
                    self.operand(i);
                    self.memory(src, bytes, true, self.proven(i, bytes));
                }
                self.accesses.last_mut().unwrap().next = Some(i.next_ip());
            } else {
                let dst = abi::pinned(gpr(i.op0_register()).index);
                if i.op1_kind() != K::Memory || !self.frame(dst, bytes, false) {
                    self.source(i, 1, dst);
                }
            }
            return;
        }
        let bits = width(i);
        let op = i.mnemonic();
        let size = if bits == 64 { X } else { W };
        if op == M::Lea {
            if bits >= 32 {
                let last = if addr32(i) { W } else { size };
                self.effective(i, abi::pinned(gpr(i.op0_register()).index), last);
            } else {
                self.address(i);
                self.write(gpr(i.op0_register()), EA);
            }
            return;
        }
        if bits >= 32 && i.op_count() == 2 && i.condition_code() != ConditionCode::None {
            let dst = abi::pinned(gpr(i.op0_register()).index);
            let src = if i.op1_kind() == K::Register {
                abi::pinned(gpr(i.op1_register()).index)
            } else {
                self.source(i, 1, r(1));
                r(1)
            };
            let c = self.condition(i.condition_code());
            self.a.emit(a::csel(size, dst, src, dst, c));
            return;
        }
        if op == M::Movzx && bits >= 32 {
            // UBFX and byte/halfword loads already zero the whole destination.
            self.source(i, 1, abi::pinned(gpr(i.op0_register()).index));
            return;
        }
        if matches!(op, M::Movsx | M::Movsxd) && bits >= 32 {
            let dst = abi::pinned(gpr(i.op0_register()).index);
            if i.op1_kind() == K::Memory {
                let bytes = i.memory_size().size() as u32;
                self.operand(i);
                if bytes * 8 == bits {
                    self.memory(dst, bytes, false, self.proven(i, bytes));
                } else {
                    self.transfer(
                        a::ldr_signed(size, bytes, dst, PTR),
                        bytes,
                        false,
                        self.proven(i, bytes),
                    );
                }
            } else {
                let src = gpr(i.op1_register());
                self.a.emit(a::sbfx(
                    size,
                    dst,
                    abi::pinned(src.index),
                    src.shift,
                    src.bits,
                ));
            }
            return;
        }
        if matches!(op, M::Movzx | M::Movsx | M::Movsxd) {
            self.source(i, 1, r(1));
            if op != M::Movzx {
                let from = if i.op1_kind() == K::Memory {
                    i.memory_size().size() as u32 * 8
                } else {
                    gpr(i.op1_register()).bits
                };
                self.a.emit(a::sbfx(X, r(1), r(1), 0, from));
            }
            self.write(gpr(i.op0_register()), r(1));
            return;
        }
        if op == M::Mov || (i.condition_code() != ConditionCode::None && i.op_count() == 1) {
            let mut value = r(1);
            if op == M::Mov {
                // Both a narrow store and BFI ignore the upper bits.
                value = self.alu_input(i, 1, false);
            } else {
                let c = self.condition(i.condition_code());
                self.a.emit(a::cset(W, r(1), c));
            }
            if i.op0_kind() == K::Memory {
                self.operand(i);
                self.memory(value, bits / 8, true, self.proven(i, bits / 8));
                self.accesses.last_mut().unwrap().next = Some(i.next_ip());
            } else {
                self.write(gpr(i.op0_register()), value);
            }
            return;
        }
        if bits >= 32 && i.op0_kind() == K::Register && matches!(op, M::And | M::Or | M::Xor) {
            self.fast_alu(i, self.want & F::ZF != 0);
            return self.logic_flags(op, bits, abi::pinned(gpr(i.op0_register()).index), true);
        }
        let immediate = super::flags::alu_immediate(i);
        // The bit above a narrow sum or difference holds its carry. The
        // other flags and the destination only depend on the low bits.
        let narrow = (self.want & F::CF != 0 || self.keep.is_some())
            && !matches!(op, M::And | M::Or | M::Xor | M::Test);
        let y = if immediate.is_none() && i.op_count() > 1 {
            self.alu_input(i, 1, narrow)
        } else {
            r(1)
        };
        let x = self.alu_input(i, 0, narrow);
        let store = !matches!(op, M::Cmp | M::Test);
        if store {
            self.stage_flags(i);
        }
        if matches!(op, M::Add | M::Sub | M::Cmp | M::Inc | M::Dec | M::Neg) {
            self.keep_inputs(i, x, y);
        }
        match op {
            M::Neg => self.alu_operand(M::Sub, bits, [Reg::ZR, x, r(2)], None),
            M::Not => self.a.emit(a::mvn(X, r(2), x)),
            M::Bswap if bits == 16 => imm(&mut self.a, r(2), 0),
            M::Bswap => self.a.emit(a::rev(size, r(2), x)),
            _ if i.condition_code() != ConditionCode::None => {
                let c = self.condition(i.condition_code());
                self.a.emit(a::csel(X, r(2), y, x, c));
            }
            _ => {
                let direct = store
                    && bits >= 32
                    && i.op0_kind() == K::Register
                    && self.keep.is_none()
                    && self.want & F::AF == 0;
                let z = if direct { x } else { r(2) };
                self.alu_operand(op, bits, [x, y, z], immediate);
                if direct {
                    return;
                }
            }
        }
        self.keep_result(r(2));
        if store {
            self.commit_result(i);
        }
    }

    // Narrow operands need extraction for a comparison or a carry. Other
    // users can read low bytes and words straight from their pinned GPR.
    pub fn alu_register(i: &Instruction, n: u32, narrow: bool) -> Reg {
        if i.op_kind(n) == K::Register {
            let reg = gpr(i.op_register(n));
            if reg.shift == 0 && (reg.bits >= 32 || !narrow) {
                return abi::pinned(reg.index);
            }
        }
        r(n as u8)
    }

    pub fn alu_input(&mut self, i: &Instruction, n: u32, narrow: bool) -> Reg {
        let reg = Self::alu_register(i, n, narrow);
        if reg == r(n as u8) {
            self.source(i, n, reg);
        }
        reg
    }

    /// Inputs x0,x1, result x2. AF is undefined for logic and stays intact.
    pub fn alu(&mut self, op: M, bits: u32) {
        self.alu_operand(op, bits, [r(0), r(1), r(2)], None)
    }

    pub fn alu_operand(
        &mut self,
        op: M,
        bits: u32,
        [x, y, z]: [Reg; 3],
        immediate: Option<(u32, bool)>,
    ) {
        let size = if bits == 64 { X } else { W };
        let sub = matches!(op, M::Sub | M::Sbb | M::Cmp | M::Dec);
        let flagm = self.features.contains(adv_cpu_core::HostFeatures::FLAGM);
        let a = &mut self.a;
        if let Some((v, shift)) = immediate {
            let emit = if sub { a::subs_imm } else { a::adds_imm };
            a.emit(emit(size, z, x, v, shift));
        } else if matches!(op, M::Adc | M::Sbb) {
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
        self.alu_flags(op, bits, [x, y, z], immediate);
    }

    pub fn alu_flags(
        &mut self,
        op: M,
        bits: u32,
        [x, y, z]: [Reg; 3],
        immediate: Option<(u32, bool)>,
    ) {
        let sub = matches!(op, M::Sub | M::Sbb | M::Cmp | M::Dec);
        if matches!(op, M::And | M::Or | M::Xor | M::Test) {
            return self.logic_flags(op, bits, z, bits >= 32 && matches!(op, M::And | M::Test));
        }
        let a = &mut self.a;
        let want = self.want;
        if want & F::CF != 0 && !matches!(op, M::Inc | M::Dec) {
            if bits < 32 {
                a.emit(a::lsr_imm(W, r(3), z, bits))
            } else {
                a.emit(a::cset(W, r(3), if sub { Cond::Lo } else { Cond::Hs }))
            }
            a.emit(a::bfi(X, FLAGS, r(3), 0, 1));
        }
        if immediate.is_none() && (want & F::AF != 0 || bits < 32 && want & F::OF != 0) {
            a.emit(a::eor(X, r(3), x, y, Lsl, 0));
        }
        if want & F::OF != 0 {
            if bits < 32 {
                if let Some((v, shift)) = immediate {
                    // Only one direction of sign change can overflow.
                    let negative = (v << if shift { 12 } else { 0 }) >> (bits - 1) & 1 != 0;
                    let (one, zero) = if negative != sub { (x, z) } else { (z, x) };
                    a.emit(a::bic(W, r(4), one, zero, Lsl, 0));
                } else {
                    a.emit(a::eor(X, r(4), x, z, Lsl, 0));
                    let emit = if sub { a::and } else { a::bic };
                    a.emit(emit(W, r(4), r(4), r(3), Lsl, 0));
                }
                a.emit(a::lsr_imm(W, r(4), r(4), bits - 1));
            } else {
                a.emit(a::cset(W, r(4), Cond::Vs))
            }
            a.emit(a::bfi(X, FLAGS, r(4), 11, 1));
        }
        if want & F::AF != 0 {
            // AF = bit 4 of (left ^ right ^ result).
            a.emit(a::eor(
                W,
                r(3),
                if immediate.is_some() { x } else { r(3) },
                z,
                Lsl,
                0,
            ));
            if let Some((v, false)) = immediate
                && v & 16 != 0
            {
                a.emit(a::eor_imm(W, r(3), r(3), 16));
            }
            a.emit_all(&[a::lsr_imm(W, r(3), r(3), 4), a::bfi(X, FLAGS, r(3), 4, 1)]);
        }
        self.define_result(bits, z, bits >= 32);
    }

    pub fn logic_flags(&mut self, op: M, bits: u32, z: Reg, compared: bool) {
        // A comparison against zero also clears AF. Logical operations preserve it.
        let clear = u16::from(self.want & F::CF != 0)
            | u16::from(op == M::Cmp && self.want & F::AF != 0) << 4
            | u16::from(self.want & F::OF != 0) << 11;
        if clear.is_power_of_two() {
            self.a
                .emit(a::bfi(X, FLAGS, Reg::ZR, clear.trailing_zeros(), 1));
        } else if clear != 0 {
            self.a.emit_all(&[
                a::movz(W, r(3), clear, 0),
                a::bic(X, FLAGS, FLAGS, r(3), Lsl, 0),
            ]);
        }
        self.define_result(bits, z, compared);
    }

    pub fn result_flags(&mut self, bits: u32) {
        self.define_result(bits, r(2), false);
    }

    fn define_result(&mut self, bits: u32, z: Reg, compared: bool) {
        let size = if bits == 64 { X } else { W };
        let want = self.want;
        let a = &mut self.a;
        let nz = want & (F::ZF | F::SF);
        if want & F::ZF != 0 && !compared {
            // Align the guest sign bit with N, dropping any higher bits.
            a.emit(a::adds(
                size,
                Reg::ZR,
                Reg::ZR,
                z,
                Lsl,
                32u32.saturating_sub(bits),
            ));
        }
        if nz == F::ZF | F::SF {
            // N and Z have the same order as SF and ZF.
            a.emit_all(&[
                a::mrs_nzcv(r(3)),
                a::lsr_imm(W, r(3), r(3), 30),
                a::bfi(X, FLAGS, r(3), 6, 2),
            ]);
        } else if nz == F::ZF {
            a.emit_all(&[a::cset(W, r(3), Cond::Eq), a::bfi(X, FLAGS, r(3), 6, 1)]);
        } else if nz == F::SF {
            a.emit_all(&[
                a::lsr_imm(size, r(3), z, bits - 1),
                a::bfi(X, FLAGS, r(3), 7, 1),
            ]);
        }
        if want & F::PF != 0 {
            a.emit(a::bfi(X, FLAGS, z, abi::PARITY, 8));
        }
    }
}
