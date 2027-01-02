//! Fixed-register lowering. No architectural destination is changed until
//! every faulting input and the complete store have been accepted.
use super::abi::{self, ADJUST, CARRY, EA, FLAGS, OVERFLOW, PTR, RUN, SIGN, Site, ZERO, imm, r};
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
    pub stack_alignment: Option<i64>,
    /// The operand of the next access, which resets this to x12.
    pub place: super::memory::Place,
    pub reuse: super::memory::Reuse,
    /// Flags the current instruction has to define.
    pub want: u32,
    /// Flags whose value in FLAGS no longer matters behind it.
    pub spare: u32,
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
            write: false,
            resume: 0,
            checked: None,
            tlb_rip: None,
            address: abi::Address::Pointer,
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

    /// The bit of FLAGS that decides a condition on its own, and whether it
    /// has to be set.
    pub fn flag_bit(c: ConditionCode) -> Option<(u32, bool)> {
        use ConditionCode as C;
        Some(match c {
            C::o | C::no => (OVERFLOW, c == C::o),
            C::b | C::ae => (CARRY, c == C::b),
            C::e | C::ne => (ZERO, c == C::e),
            C::s | C::ns => (SIGN, c == C::s),
            _ => return None,
        })
    }

    pub fn condition(&mut self, c: ConditionCode) -> Cond {
        use ConditionCode as C;
        if let Some((bit, set)) = Self::flag_bit(c) {
            self.a.emit(a::tst_imm(X, FLAGS, 1 << bit));
            return if set { Cond::Ne } else { Cond::Eq };
        }
        match c {
            C::p | C::np => {
                self.a.emit_all(&[
                    a::ubfx(X, r(5), FLAGS, abi::PARITY, 8),
                    a::eor(W, r(5), r(5), r(5), Lsr, 4),
                    a::eor(W, r(5), r(5), r(5), Lsr, 2),
                    a::eor(W, r(5), r(5), r(5), Lsr, 1),
                    a::tst_imm(W, r(5), 1),
                ]);
                if c == C::p { Cond::Eq } else { Cond::Ne }
            }
            C::be | C::a => {
                self.a.emit(a::tst_imm(X, FLAGS, 1 << CARRY | 1 << ZERO));
                if c == C::be { Cond::Ne } else { Cond::Eq }
            }
            _ => {
                if self.features.contains(adv_cpu_core::HostFeatures::FLAGM) {
                    self.a.emit(a::rmif(FLAGS, 0, 15));
                } else {
                    self.a
                        .emit_all(&[a::lsl_imm(W, r(5), FLAGS, NZCV), a::msr_nzcv(r(5))]);
                }
                match c {
                    C::l => Cond::Lt,
                    C::ge => Cond::Ge,
                    C::le => Cond::Le,
                    C::g => Cond::Gt,
                    _ => unreachable!(),
                }
            }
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

    /// Bounded spin-yield for PAUSE: after `PAUSE_BURST` executions in a slice,
    /// exit cleanly to the owner so ready peer threads and interrupts run
    /// promptly without distorting instruction counts.
    pub fn pause(&mut self, exit: Label) {
        let pauses = offset_of!(super::shadow::Runtime, pauses) as u32;
        self.a.emit_all(&[
            a::ldr(W, r(6), RUN, pauses),
            a::sub_imm(W, r(6), r(6), 1, false),
            a::str(W, r(6), RUN, pauses),
        ]);
        self.a.cbz(W, false, r(6), exit);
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
                self.operand(i);
                self.memory(src, bytes, true, self.proven(i, bytes));
                self.accesses.last_mut().unwrap().next = Some(i.next_ip());
            } else {
                let dst = abi::pinned(gpr(i.op0_register()).index);
                self.source(i, 1, dst);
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
        if bits >= 32
            && i.op0_kind() == K::Register
            && i.op1_kind() == K::Register
            && i.op0_register() == i.op1_register()
            && matches!(op, M::Xor | M::Sub)
            && self.keep.is_none()
        {
            let dst = abi::pinned(gpr(i.op0_register()).index);
            self.a.emit(a::movz(size, dst, 0, 0));
            if self.want != 0 {
                self.settle_zero(op, self.want);
            }
            return;
        }
        if bits >= 32 && i.op0_kind() == K::Register && matches!(op, M::And | M::Or | M::Xor) {
            let set = self.want & (F::ZF | F::SF) != 0 && nibble(self.want) != 1 << SIGN;
            self.fast_alu(i, set, false, false);
            return self.logic_flags(op, bits, abi::pinned(gpr(i.op0_register()).index), true);
        }
        if bits >= 32
            && i.op0_kind() == K::Register
            && op == M::Test
            && self.keep.is_none()
            && self.want & (F::ZF | F::SF) != 0
            && nibble(self.want) != 1 << SIGN
        {
            let need_z = self.want & F::PF != 0;
            self.fast_alu(i, true, !need_z, false);
            return self.logic_flags(op, bits, if need_z { r(6) } else { Reg::ZR }, true);
        }
        let immediate = super::flags::alu_immediate(i);
        // The bit above a narrow sum with a carry holds the next one. All
        // other flags and the destination only depend on the low bits.
        let narrow = self.want & F::CF != 0 && matches!(op, M::Adc | M::Sbb);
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
                let direct =
                    store && bits >= 32 && i.op0_kind() == K::Register && self.keep.is_none();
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
        let sub = subtracts(op);
        let mut inputs = None;
        if z == x && self.want & F::AF != 0 && !logical(op) {
            self.mix(r(2), x, y, immediate);
            inputs = Some(r(2));
        }
        let flagm = self.features.contains(adv_cpu_core::HostFeatures::FLAGM);
        let a = &mut self.a;
        if op == M::Cmp
            && bits < 32
            && self.want & (F::PF | F::AF) == 0
            && self.want & (F::CF | F::OF) != 0
        {
            // Nothing needs the difference itself.
        } else if let Some((v, shift)) = immediate {
            let emit = match (sub, bits < 32) {
                (true, true) => a::sub_imm,
                (false, true) => a::add_imm,
                (true, false) => a::subs_imm,
                _ => a::adds_imm,
            };
            a.emit(emit(size, z, x, v, shift));
        } else if matches!(op, M::Adc | M::Sbb) {
            if flagm {
                a.emit(a::rmif(FLAGS, 0, 2));
                if sub {
                    a.emit(a::CFINV)
                }
            } else {
                a.emit(a::and_imm(X, r(3), FLAGS, 1 << CARRY));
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
        self.define_flags(op, bits, [x, y, z], immediate, inputs);
    }

    /// Combine the operands so that the result completes AF in bit 4.
    fn mix(&mut self, to: Reg, x: Reg, y: Reg, immediate: Option<(u32, bool)>) {
        self.a.emit(match immediate {
            Some((v, false)) if v & 16 != 0 => a::eor_imm(W, to, x, 16),
            Some(_) => a::mov(W, to, x),
            None => a::eor(W, to, x, y, Lsl, 0),
        });
    }

    /// The flags of the operation that has just left `z` and, from 32 bits
    /// up, NZCV.
    pub fn alu_flags(
        &mut self,
        op: M,
        bits: u32,
        operands: [Reg; 3],
        immediate: Option<(u32, bool)>,
    ) {
        self.define_flags(op, bits, operands, immediate, None);
    }

    fn define_flags(
        &mut self,
        op: M,
        bits: u32,
        [x, y, z]: [Reg; 3],
        immediate: Option<(u32, bool)>,
        inputs: Option<Reg>,
    ) {
        if logical(op) {
            return self.logic_flags(op, bits, z, bits >= 32 && matches!(op, M::And | M::Test));
        }
        let sub = subtracts(op);
        if bits >= 32 {
            self.pack(sub);
        } else if self.want & (F::CF | F::OF) == 0 {
            self.sign_and_zero(bits, z, false);
        } else if matches!(op, M::Adc | M::Sbb) {
            self.narrow_carry(sub, bits, [x, y, z]);
        } else {
            // The same operation at the top of a word gives exact NZCV.
            let up = 32 - bits;
            let a = &mut self.a;
            let x = if x == Reg::ZR {
                x
            } else {
                a.emit(a::lsl_imm(W, r(3), x, up));
                r(3)
            };
            let emit = if sub { a::subs } else { a::adds };
            let (y, shift) = if let Some((v, shift)) = immediate {
                let v = (v << if shift { 12 } else { 0 }) << up;
                a.emit(a::movz(W, r(4), (v >> 16) as u16, 16));
                (r(4), 0)
            } else {
                (y, up)
            };
            a.emit(emit(W, Reg::ZR, x, y, Lsl, shift));
            self.pack(sub);
        }
        if self.want & F::AF != 0 {
            let inputs = inputs.unwrap_or_else(|| {
                match immediate {
                    // The result can take a clear bit 4 as it is.
                    Some((v, shift)) if shift || v & 16 == 0 => return x,
                    _ => self.mix(r(3), x, y, immediate),
                }
                r(3)
            });
            self.a.emit_all(&[
                a::eor(W, r(3), inputs, z, Lsl, 0),
                a::bfi(X, FLAGS, r(3), ADJUST, 8),
            ]);
        }
        self.parity(z);
    }

    /// The bit above a narrow ADC or SBB of extended operands is its carry.
    fn narrow_carry(&mut self, sub: bool, bits: u32, [x, y, z]: [Reg; 3]) {
        if self.want & F::CF != 0 {
            self.a.emit_all(&[
                a::lsr_imm(W, r(3), z, bits),
                a::bfi(X, FLAGS, r(3), CARRY, 1),
            ]);
        }
        if self.want & F::OF != 0 {
            let emit = if sub { a::and } else { a::bic };
            self.a.emit_all(&[
                a::eor(W, r(3), x, y, Lsl, 0),
                a::eor(W, r(4), x, z, Lsl, 0),
                emit(W, r(4), r(4), r(3), Lsl, 0),
                a::lsr_imm(W, r(4), r(4), bits - 1),
                a::bfi(X, FLAGS, r(4), OVERFLOW, 1),
            ]);
        }
        let (want, spare) = (self.want, self.spare);
        self.want &= F::ZF | F::SF;
        self.spare = 0;
        self.sign_and_zero(bits, z, false);
        (self.want, self.spare) = (want, spare);
    }

    /// Move the wanted flags from NZCV to FLAGS. C has the inverted sense of
    /// a subtraction if `sub` is set.
    pub fn pack(&mut self, sub: bool) {
        let want = nibble(self.want);
        if want == 0 {
            return;
        }
        if want.is_power_of_two() {
            let cond = match want.trailing_zeros() {
                OVERFLOW => Cond::Vs,
                CARRY if sub => Cond::Lo,
                CARRY => Cond::Hs,
                ZERO => Cond::Eq,
                _ => Cond::Mi,
            };
            return self.a.emit_all(&[
                a::cset(W, r(3), cond),
                a::bfi(X, FLAGS, r(3), want.trailing_zeros(), 1),
            ]);
        }
        self.a.emit(a::mrs_nzcv(r(3)));
        if sub && want & 1 << CARRY != 0 {
            self.a.emit(a::eor_imm(W, r(3), r(3), 1 << (NZCV + CARRY)));
        }
        self.insert_flags(r(3));
    }

    /// Copy the wanted flags from bits 28 to 31 of `from`. They may take
    /// neighbors along whose value in FLAGS no longer matters.
    pub fn insert_flags(&mut self, from: Reg) {
        let want = nibble(self.want);
        let free = want | nibble(self.spare);
        let mut at = 0;
        while want >> at != 0 {
            at += (want >> at).trailing_zeros();
            // A field from the bottom needs no shift.
            if free & ((1 << at) - 1) == (1 << at) - 1 {
                at = 0;
            }
            let width = (free >> at).trailing_ones();
            // Leave out what lies above the last wanted bit.
            let width = width.min(u32::BITS - want.leading_zeros() - at);
            if at == 0 {
                self.a.emit(a::bfxil(X, FLAGS, from, NZCV, width));
            } else {
                self.a.emit_all(&[
                    a::lsr_imm(W, r(4), from, NZCV + at),
                    a::bfi(X, FLAGS, r(4), at, width),
                ]);
            }
            at += width;
        }
    }

    /// Settle the status flags of a `cmp`/`sub`/`test`/`and`/`or`/`xor`/`dec`/`inc`
    /// producer on a branch arm where `ZF == 1` is guaranteed: every defined
    /// flag is an exact constant, avoiding `mrs nzcv` and operand reads.
    pub fn settle_zero(&mut self, op: M, bits: u32) {
        const { assert!(ADJUST == abi::PARITY + 8) };
        let want = nibble(bits);
        if want != 0 {
            let free = want | nibble(self.spare);
            if want == 1 << ZERO {
                self.a.emit(a::orr_imm(X, FLAGS, FLAGS, 1 << ZERO));
            } else if want & (1 << ZERO) == 0 {
                let mut at = 0;
                while want >> at != 0 {
                    at += (want >> at).trailing_zeros();
                    let w = (free >> at)
                        .trailing_ones()
                        .min(u32::BITS - want.leading_zeros() - at);
                    self.a.emit(a::bfi(X, FLAGS, Reg::ZR, at, w));
                    at += w;
                }
            } else {
                let mut lo = ZERO;
                while lo > 0 && free & (1 << (lo - 1)) != 0 {
                    lo -= 1;
                }
                let mut hi = ZERO + 1;
                while hi < 4 && free & (1 << hi) != 0 {
                    hi += 1;
                }
                let cover = ((1u32 << hi) - 1) & !((1u32 << lo) - 1);
                let covered = want & cover;
                let c_lo = covered.trailing_zeros();
                let c_hi = u32::BITS - covered.leading_zeros();
                if c_lo == ZERO && c_hi == ZERO + 1 {
                    self.a.emit(a::orr_imm(X, FLAGS, FLAGS, 1 << ZERO));
                } else {
                    self.a.emit_all(&[
                        a::movz(W, r(3), 1u16 << (ZERO - c_lo), 0),
                        a::bfi(X, FLAGS, r(3), c_lo, c_hi - c_lo),
                    ]);
                }
                let mut rem = want & !cover;
                while rem != 0 {
                    let bit = rem.trailing_zeros();
                    self.a.emit(a::bfi(X, FLAGS, Reg::ZR, bit, 1));
                    rem &= rem - 1;
                }
            }
        }
        let pf = bits & F::PF != 0;
        let af = bits & F::AF != 0;
        if pf && af {
            if op == M::Inc {
                self.a.emit_all(&[
                    a::movz(W, r(3), 0x1000, 0),
                    a::bfi(X, FLAGS, r(3), abi::PARITY, 16),
                ]);
            } else {
                self.a.emit(a::bfi(X, FLAGS, Reg::ZR, abi::PARITY, 16));
            }
        } else if pf {
            self.a.emit(a::bfi(X, FLAGS, Reg::ZR, abi::PARITY, 8));
        } else if af {
            if op == M::Inc {
                self.a
                    .emit_all(&[a::movz(W, r(3), 0x10, 0), a::bfi(X, FLAGS, r(3), ADJUST, 8)]);
            } else {
                self.a.emit(a::bfi(X, FLAGS, Reg::ZR, ADJUST, 8));
            }
        }
    }

    pub fn logic_flags(&mut self, op: M, bits: u32, z: Reg, compared: bool) {
        // A comparison against zero also clears AF. Logical operations preserve it.
        if op == M::Cmp && self.want & F::AF != 0 {
            self.a.emit(a::bfi(X, FLAGS, Reg::ZR, ADJUST, 8));
        }
        if self.want & (F::ZF | F::SF) != 0 {
            self.sign_and_zero(bits, z, compared);
        } else {
            match nibble(self.want) {
                0 => {}
                want => {
                    let width = want.count_ones();
                    self.a
                        .emit(a::bfi(X, FLAGS, Reg::ZR, want.trailing_zeros(), width));
                }
            }
        }
        self.parity(z);
    }

    /// ZF, SF and PF of a shift result.
    pub fn result_flags(&mut self, bits: u32) {
        let (want, spare) = (self.want, self.spare);
        self.want &= F::ZF | F::SF | F::PF;
        self.spare &= !want;
        self.sign_and_zero(bits, r(2), false);
        self.parity(r(2));
        (self.want, self.spare) = (want, spare);
    }

    pub fn parity(&mut self, z: Reg) {
        if self.want & F::PF != 0 {
            self.a.emit(a::bfi(X, FLAGS, z, abi::PARITY, 8));
        }
    }

    /// The flags of a result that can neither carry nor overflow. NZCV
    /// already has them if `compared` is set.
    fn sign_and_zero(&mut self, bits: u32, z: Reg, compared: bool) {
        let size = if bits == 64 { X } else { W };
        if nibble(self.want) == 1 << SIGN {
            return self.a.emit_all(&[
                a::lsr_imm(size, r(3), z, bits - 1),
                a::bfi(X, FLAGS, r(3), SIGN, 1),
            ]);
        }
        if nibble(self.want) != 0 && !compared {
            // Align the guest sign bit with N, dropping any higher bits.
            self.a.emit(a::adds(
                size,
                Reg::ZR,
                Reg::ZR,
                z,
                Lsl,
                32u32.saturating_sub(bits),
            ));
        }
        self.pack(false);
    }
}

/// The lowest bit of NZCV in its system register.
pub(super) const NZCV: u32 = 28;

fn logical(op: M) -> bool {
    matches!(op, M::And | M::Or | M::Xor | M::Test)
}

fn subtracts(op: M) -> bool {
    matches!(op, M::Sub | M::Sbb | M::Cmp | M::Dec)
}

/// Where FLAGS holds SF, ZF, CF and OF.
pub(super) fn nibble(flags: u32) -> u32 {
    [
        (F::OF, OVERFLOW),
        (F::CF, CARRY),
        (F::ZF, ZERO),
        (F::SF, SIGN),
    ]
    .iter()
    .filter(|(flag, _)| flags & flag != 0)
    .fold(0, |all, (_, bit)| all | 1 << bit)
}
