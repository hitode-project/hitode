use super::{
    Cc, ConditionCode, EBP, ESI, ESP, FlagKind, Front, IntOp, IntUnary, M, Mem, Mode, Op, Part,
    Reject, Src, Type, Value, decode,
};
use crate::translate::front::decode::{Alu, Narrow8or16, ShiftKind};
use crate::translate::front::forms::{Count, Integer, Parts};
use crate::translate::front::tags::Mnemonic;

impl Front<'_> {
    pub(super) fn instruction(&mut self) -> Result<(), Reject> {
        use decode::Op as D;
        let inst = self.unit.trace.insts[self.index];
        let locked = inst.locked.is_some();
        if inst.call.is_some() || locked && self.checked.is_none() {
            return Err(Reject::Helper(self.index));
        }
        if let (Some(src), D::Call(bits) | D::Jmp(bits)) = (inst.expects, inst.op) {
            let value = self.src(src)?;
            let pc = inst.pc.into();
            self.func.push(
                self.block,
                Op::Expect {
                    value,
                    bits: bits.into(),
                    pc,
                },
            );
        }
        let eax_before = self.state.regs[0];
        let is_fnstsw_ax = matches!(
            inst.op,
            D::X87(x) if x.fast == adv_cpu_core::floating::fast::Fast::StoreStatus && x.mem.is_none()
        );
        let result = self.instruction_body(inst);
        if locked && let Some((width, addr, _)) = self.pending_store {
            let pc = inst.pc.into();
            self.func.push(self.block, Op::Private { addr, width, pc });
        }
        if result.is_ok() && !is_fnstsw_ax && self.state.regs[0] != eax_before {
            self.state.ax_x87_cmp = None;
        }
        result
    }

    fn instruction_body(
        &mut self,
        inst: crate::translate::front::trace::Inst,
    ) -> Result<(), Reject> {
        use decode::Op as D;
        match inst.op {
            D::X87(x) => self.x87(x)?,
            D::Fild64(mem, _, opcode) => self.fild64(mem, opcode)?,
            // DF is clear throughout the form (`Assumed::forward`).
            D::Nop | D::Jmp(_) | D::Jcc(Cc::Flags(_), _) | D::Direction(false) => {}
            D::Mov(dst, src) => {
                let value = self.src(src)?;
                self.put(dst, value)?;
            }
            D::Lea(dst, mem) if !mem.fs => {
                self.state.regs[dst as usize] = self.address(mem)?;
            }
            D::Alu(alu, dst, src) => self.alu(alu, part(dst), part(src), 4)?,
            D::Carry(sub, dst, src) => self.binary(
                if sub { M::Sbb } else { M::Adc },
                Part::Reg(dst),
                part(src),
                4,
            )?,
            D::Step(up, dst) => self.unary(if up { M::Inc } else { M::Dec }, Part::Reg(dst), 4)?,
            D::StepMemory(up, mem) => {
                self.unary(if up { M::Inc } else { M::Dec }, Part::Mem(mem), 4)?
            }
            D::Neg(dst) => self.unary(M::Neg, Part::Reg(dst), 4)?,
            D::Not(dst) => self.unary(M::Not, Part::Reg(dst), 4)?,
            D::Narrow(alu, width, dst, src) => {
                if let Some(alu) = alu {
                    self.alu(alu, dst, src, width)?;
                } else {
                    let value = self.part(src, width)?;
                    self.put_part(dst, width, value)?;
                }
            }
            D::NarrowStep(up, width, dst) => {
                self.unary(if up { M::Inc } else { M::Dec }, dst, width)?
            }
            D::Extend(dst, src, signed) => {
                let (src, width) = match src {
                    Narrow8or16::Byte(r) => (Part::Reg(r), 1),
                    Narrow8or16::Word(r) => (Part::Reg(r), 2),
                    Narrow8or16::Mem(mem, word) => (Part::Mem(mem), if word { 2 } else { 1 }),
                };
                let value = self.extend(src, width, signed)?;
                self.state.regs[dst as usize] = value;
            }
            D::Cdq => {
                let count = self.imm(31);
                self.state.regs[2] = self.int(IntOp::Sar, self.state.regs[0], count);
            }
            D::Imul(dst, src, imm) => {
                let a = match imm {
                    Some(n) => self.imm(n),
                    None => self.state.regs[dst as usize],
                };
                let b = self.src(src)?;
                let result = self.int(IntOp::Mul, a, b);
                self.flags(FlagKind::MulSigned, 4, a, b);
                self.state.regs[dst as usize] = result;
            }
            D::Shift(kind, dst, count) => {
                let count = match count {
                    Some(n) => self.imm(n),
                    None => self.state.regs[1],
                };
                self.shift(kind, part(dst), count, 4)?;
            }
            D::Cmov(cc, dst, src) => {
                self.cmov(cc, Part::Reg(dst), part(src), 4)?;
            }
            D::Setcc(cc, dst) => self.setcc(cc, Part::Reg(dst))?,
            D::Parts(p) => self.parts(p)?,
            D::Integer(Integer::Xchg(dst, src)) => {
                self.exchange(part(dst), Part::Reg(src), 4)?;
            }
            D::Integer(Integer::Exchange(M::Xchg, dst, src, width)) => {
                self.exchange(dst, Part::Reg(src), width)?;
            }
            D::Integer(Integer::Cbw) => {
                let value = self.extend(Part::Reg(0), 1, true)?;
                self.put_part(Part::Reg(0), 2, value)?;
            }
            D::Integer(Integer::Cwd) => {
                let value = self.extend(Part::Reg(0), 2, true)?;
                let count = self.imm(31);
                let value = self.int(IntOp::Sar, value, count);
                self.put_part(Part::Reg(2), 2, value)?;
            }
            D::Integer(Integer::NarrowNeg(dst, width)) => {
                self.unary(M::Neg, Part::Reg(dst), width)?;
            }
            D::Integer(Integer::MemoryNeg(dst, width)) => self.unary(M::Neg, dst, width)?,
            D::Integer(Integer::Complement(dst, width)) => self.unary(M::Not, dst, width)?,
            D::Integer(Integer::ClearWord(dst)) => {
                let zero = self.imm(0);
                self.put_part(Part::Reg(dst), 2, zero)?;
            }
            D::Integer(Integer::Exchange(kind, dst, src, width)) => {
                self.exchange_add(kind, dst, src, width)?;
            }
            D::Integer(Integer::Xadd(dst, src)) => {
                self.exchange_add(M::Xadd, part(dst), src, 4)?;
            }
            D::Integer(Integer::Scan(reverse, dst, src, width)) => {
                let value = self.part(part(src), width)?;
                let old = self.part(Part::Reg(dst), width)?;
                let zeros =
                    |f: &mut Self, value| f.value(Op::IntUnary(IntUnary::LeadingZeros, value));
                let index = if reverse {
                    let last = self.imm(31);
                    let zeros = zeros(self, value);
                    self.int(IntOp::Xor, zeros, last)
                } else {
                    let value = self.value(Op::IntUnary(IntUnary::ReverseBits, value));
                    zeros(self, value)
                };
                self.flags(FlagKind::Zero, 4, value, value);
                let cond = self.test(ConditionCode::e);
                let (a, b) = (old, index);
                let value = self.value(Op::Select { cond, a, b });
                self.put_part(Part::Reg(dst), width, value)?;
            }
            // An index in a register reaches past an operand in memory.
            D::Integer(Integer::Bit(kind, dst, index, width))
                if matches!((dst, index), (Part::Reg(_), _) | (_, Part::Imm(_))) =>
            {
                let value = self.part(dst, width)?;
                let index = self.part(index, width)?;
                let mask = self.imm(u32::from(width) * 8 - 1);
                let index = self.int(IntOp::And, index, mask);
                let bit = self.int(IntOp::Shr, value, index);
                self.flags(FlagKind::CarryBit, 4, bit, bit);
                if kind != M::Bt {
                    let one = self.imm(1);
                    let bit = self.int(IntOp::Shl, one, index);
                    let result = match kind {
                        M::Bts => self.int(IntOp::Or, value, bit),
                        M::Btc => self.int(IntOp::Xor, value, bit),
                        _ => {
                            let rest = self.value(Op::IntUnary(IntUnary::Not, bit));
                            self.int(IntOp::And, value, rest)
                        }
                    };
                    self.put_part(dst, width, result)?;
                }
            }
            D::Integer(Integer::CarryFlag(kind)) => {
                let carry = match kind {
                    M::Clc => self.imm(0),
                    M::Stc => self.imm(1),
                    _ => self.test(ConditionCode::ae),
                };
                self.flags(FlagKind::CarryBit, 4, carry, carry);
            }
            D::Integer(Integer::Through(left, dst, count)) => {
                self.rotate_through(left, Part::Reg(dst), count)?;
            }
            D::Integer(Integer::Lea16(dst, mem)) if !mem.fs => {
                let value = self.address(mem)?;
                self.put_part(Part::Reg(dst), 2, value)?;
            }
            D::Integer(Integer::Touch(mem)) => {
                self.read(mem, 1, Type::I32)?;
            }
            D::Integer(Integer::Quotient(src, signed, width, _)) => {
                self.narrow_quotient(src, signed, width)?;
            }
            // Two or three operands.
            D::Integer(Integer::Product(dst, Some((src, by)), _, width @ 1..=2)) => {
                let a = self.extend(src, width, true)?;
                let b = match by {
                    Some(by) => self.imm(adv_cpu_core::integer::signed(by, width) as u32),
                    None => self.extend(dst, width, true)?,
                };
                let product = self.int(IntOp::Mul, a, b);
                self.flags(FlagKind::MulSigned, width, a, b);
                self.put_part(dst, width, product)?;
            }
            // AL into AX.
            D::Integer(Integer::Product(src, None, signed, width @ 1..=2)) => {
                let a = self.extend(Part::Reg(0), width, signed)?;
                let b = self.extend(src, width, signed)?;
                let product = self.int(IntOp::Mul, a, b);
                let count = self.imm(u32::from(width) * 8);
                let high = self.int(IntOp::Shr, product, count);
                if signed {
                    self.flags(FlagKind::MulSigned, width, a, b);
                } else {
                    self.flags(FlagKind::MulUnsigned, 4, high, high);
                }
                self.put_part(Part::Reg(0), 2, product)?;
                if width == 2 {
                    self.put_part(Part::Reg(2), 2, high)?;
                }
            }
            D::Integer(Integer::Cmov(cc, dst, src, width)) => self.cmov(cc, dst, src, width)?,
            D::Integer(Integer::Set(cc, dst)) => self.setcc(cc, dst)?,
            D::Integer(Integer::Extend(dst, src, width, dst_width, signed)) => {
                let value = self.extend(src, width, signed)?;
                self.put_part(dst, dst_width, value)?;
            }
            D::Integer(Integer::TestBit(src, bit)) => {
                let value = self.src(src)?;
                let bit = self.imm(u32::from(bit));
                let value = self.int(IntOp::Shr, value, bit);
                self.flags(FlagKind::CarryBit, 4, value, value);
            }
            D::Integer(Integer::Bswap(dst)) => {
                self.state.regs[dst as usize] = self.value(Op::IntUnary(
                    IntUnary::ByteSwap,
                    self.state.regs[dst as usize],
                ));
            }
            D::Integer(Integer::Multiply(src, signed)) => {
                let a = self.state.regs[0];
                let b = self.src(src)?;
                let high = self.int(
                    if signed {
                        IntOp::MulHighSigned
                    } else {
                        IntOp::MulHighUnsigned
                    },
                    a,
                    b,
                );
                self.state.regs[0] = self.int(IntOp::Mul, a, b);
                self.state.regs[2] = high;
                if signed {
                    self.flags(FlagKind::MulSigned, 4, a, b);
                } else {
                    self.flags(FlagKind::MulUnsigned, 4, high, high);
                }
            }
            D::Integer(Integer::NarrowShift(kind, dst, width, count)) => {
                if count != 0 {
                    let count = self.imm(count);
                    self.shift(kind, Part::Reg(dst), count, width)?;
                }
            }
            D::Push(src) => {
                let value = self.src(src)?;
                self.push(value)?;
            }
            D::Strings(s) if let Some(width) = s.load() => {
                let mem = Mem {
                    base: Some(ESI),
                    index: None,
                    scale: 1,
                    address_bits: 32,
                    disp: 0,
                    fs: false,
                };
                let value = self.part(Part::Mem(mem), width)?;
                self.put_part(Part::Reg(0), width, value)?;
                let width = self.imm(width.into());
                self.state.regs[ESI as usize] =
                    self.int(IntOp::Add, self.state.regs[ESI as usize], width);
            }
            D::Pop(dst) => {
                let value = self.pop()?;
                self.state.regs[dst as usize] = value;
            }
            D::Call(_) if inst.mode != Mode::Real => {
                let ret = self.imm(inst.next_pc);
                self.push(ret)?;
            }
            D::Ret(release) if matches!(inst.mode, Mode::Inline(_)) => {
                let known = self
                    .scope_access
                    .is_some_and(|access| access[self.index].is_some())
                    || self.models[self.index].returns(inst.mode, &self.offsets[self.index]);
                if !known && self.checked.is_none() {
                    return Err(Reject::Dynamic(self.index));
                }
                let value = self.pop()?;
                if let (false, Mode::Inline(bits)) = (known, inst.mode) {
                    let pc = inst.pc.into();
                    self.func.push(
                        self.block,
                        Op::Expect {
                            value,
                            bits: bits.into(),
                            pc,
                        },
                    );
                }
                if release != 0 {
                    let release = self.imm(u32::from(release));
                    self.state.regs[ESP as usize] =
                        self.int(IntOp::Add, self.state.regs[ESP as usize], release);
                }
            }
            D::Leave => {
                self.state.regs[ESP as usize] = self.state.regs[EBP as usize];
                let mem = Mem {
                    base: Some(EBP),
                    index: None,
                    scale: 1,
                    address_bits: 32,
                    disp: 0,
                    fs: false,
                };
                let value = self.read(mem, 4, Type::I32)?;
                let four = self.imm(4);
                self.state.regs[ESP as usize] =
                    self.int(IntOp::Add, self.state.regs[ESP as usize], four);
                self.state.regs[EBP as usize] = value;
            }
            D::Integer(Integer::Divide(src, signed, _)) => {
                let divisor = self.src(src)?;
                let lo = self.bits(Type::I64, self.state.regs[0]);
                let hi = self.bits(Type::I64, self.state.regs[2]);
                let shift = self.constant(Type::I64, 32);
                let hi = self.int(IntOp::Shl, hi, shift);
                let dividend = self.int(IntOp::Or, lo, hi);
                let proved = signed && self.division_safe[self.index];
                let quotient = self.value(Op::Div {
                    signed,
                    dividend,
                    divisor,
                    proved,
                });
                self.state.regs[0] = quotient;
                self.state.regs[2] = self.value(Op::Remainder {
                    quotient,
                    dividend,
                    divisor,
                });
            }
            D::Integer(Integer::Sahf) => {
                if let Some((a, b, ordered, top)) = self.state.ax_x87_cmp
                    && self.at.x87.status & 0x8000 == 0
                {
                    // Fold `fcom`/`fucom`/`ftst` + `fnstsw ax` + `sahf` directly into
                    // a floating-point compare recipe. When AX is dead after `sahf`,
                    // dead-code elimination drops the `fnstsw` status assembly.
                    let meta = (u8::from(ordered) << 1) | ((top >> 1) & 1);
                    self.flags(FlagKind::X87CompareFold, meta, a, b);
                } else {
                    let eight = self.imm(8);
                    let ah = self.int(IntOp::Shr, self.state.regs[0], eight);
                    let mask = self.imm(0xff);
                    let ah = self.int(IntOp::And, ah, mask);
                    self.flags(FlagKind::Sahf, 1, ah, ah);
                }
            }
            D::Value(_) => {
                if let Some(vx) = super::x87::value_x87(self.unit, self.index) {
                    self.x87_value(vx)?;
                } else {
                    return Err(Reject::Helper(self.index));
                }
            }
            D::Body(_) | D::Syscall => return Err(Reject::Helper(self.index)),
            D::Simd(s) => self.simd(s)?,
            _ => return Err(Reject::Unsupported(self.index)),
        }
        Ok(())
    }

    fn src(&mut self, src: Src) -> Result<Value, Reject> {
        self.part(part(src), 4)
    }
    fn put(&mut self, dst: Src, value: Value) -> Result<(), Reject> {
        self.put_part(part(dst), 4, value)
    }
    fn part(&mut self, src: Part, width: u8) -> Result<Value, Reject> {
        if let Some(bits) = self.models[self.index].read(src, width, &self.offsets[self.index]) {
            return Ok(self.imm(bits));
        }
        let value = match src {
            Part::Reg(r) => {
                let (r, shift) = register(r, width);
                let mut value = self.state.regs[r as usize];
                if shift != 0 {
                    let count = self.imm(shift);
                    value = self.int(IntOp::Shr, value, count);
                }
                value
            }
            Part::Imm(n) => self.imm(n),
            Part::Mem(mem) => self.read(mem, width, Type::I32)?,
        };
        Ok(self.mask(value, width))
    }
    pub(super) fn put_part(&mut self, dst: Part, width: u8, value: Value) -> Result<(), Reject> {
        match dst {
            Part::Reg(r) => {
                let (r, shift) = register(r, width);
                if r == 0 {
                    self.state.ax_x87_cmp = None;
                }
                let result = if width == 4 {
                    value
                } else {
                    let mask = self.imm(!(((1u32 << (width * 8)) - 1) << shift));
                    let old = self.int(IntOp::And, self.state.regs[r as usize], mask);
                    let value = self.mask(value, width);
                    let count = self.imm(shift);
                    let value = self.int(IntOp::Shl, value, count);
                    self.int(IntOp::Or, old, value)
                };
                self.state.regs[r as usize] = result;
            }
            Part::Mem(mem) => self.write(mem, width, value)?,
            Part::Imm(_) => unreachable!("decoded destination"),
        }
        Ok(())
    }
    fn flags(&mut self, kind: FlagKind, width: u8, a: Value, b: Value) {
        self.state.flags = self.value(Op::Flags {
            kind,
            width,
            a,
            b,
            prior: Some(self.state.flags),
        });
    }
    fn alu(&mut self, alu: Alu, dst: Part, src: Part, width: u8) -> Result<(), Reject> {
        self.binary(
            match alu {
                Alu::Add => M::Add,
                Alu::Sub => M::Sub,
                Alu::And => M::And,
                Alu::Or => M::Or,
                Alu::Xor => M::Xor,
                Alu::Cmp => M::Cmp,
                Alu::Test => M::Test,
            },
            dst,
            src,
            width,
        )
    }
    fn binary(&mut self, kind: M, dst: Part, src: Part, width: u8) -> Result<(), Reject> {
        let a = self.part(dst, width)?;
        let b = self.part(src, width)?;
        let op = match kind {
            M::Add | M::Adc => IntOp::Add,
            M::Sub | M::Sbb | M::Cmp => IntOp::Sub,
            M::And | M::Test => IntOp::And,
            M::Or => IntOp::Or,
            M::Xor => IntOp::Xor,
            _ => return Err(Reject::Unsupported(self.index)),
        };
        let mut result = self.int(op, a, b);
        let flag = match kind {
            M::Add => FlagKind::Add,
            M::Adc => FlagKind::AddCarry,
            M::Sub | M::Cmp => FlagKind::Sub,
            M::Sbb => FlagKind::SubBorrow,
            _ => FlagKind::Logic,
        };
        if matches!(kind, M::Adc | M::Sbb) {
            let carry = self.value(Op::Test {
                flags: self.state.flags,
                cond: ConditionCode::b,
            });
            result = self.int(op, result, carry);
        }
        self.flags(
            flag,
            width,
            if flag == FlagKind::Logic { result } else { a },
            b,
        );
        if !matches!(kind, M::Cmp | M::Test) {
            self.put_part(dst, width, result)?;
        }
        Ok(())
    }
    fn unary(&mut self, kind: M, dst: Part, width: u8) -> Result<(), Reject> {
        let a = self.part(dst, width)?;
        let one = self.imm(1);
        let result = match kind {
            M::Inc => self.int(IntOp::Add, a, one),
            M::Dec => self.int(IntOp::Sub, a, one),
            M::Not => self.value(Op::IntUnary(IntUnary::Not, a)),
            M::Neg => self.value(Op::IntUnary(IntUnary::Neg, a)),
            _ => return Err(Reject::Unsupported(self.index)),
        };
        if kind != M::Not {
            self.flags(
                match kind {
                    M::Inc => FlagKind::Increment,
                    M::Dec => FlagKind::Decrement,
                    _ => FlagKind::Negate,
                },
                width,
                a,
                one,
            );
        }
        self.put_part(dst, width, result)
    }
    fn extend(&mut self, src: Part, width: u8, signed: bool) -> Result<Value, Reject> {
        let value = self.part(src, width)?;
        let op = match (signed, width) {
            (true, 1) => IntUnary::SignExtend8,
            (true, 2) => IntUnary::SignExtend16,
            (false, 1) => IntUnary::ZeroExtend8,
            (false, 2) => IntUnary::ZeroExtend16,
            _ => return Ok(value),
        };
        Ok(self.value(Op::IntUnary(op, value)))
    }
    fn cmov(&mut self, cc: ConditionCode, dst: Part, src: Part, width: u8) -> Result<(), Reject> {
        // x86 reads the source even when the condition is false.
        let a = self.part(src, width)?;
        let b = self.part(dst, width)?;
        let cond = self.value(Op::Test {
            flags: self.state.flags,
            cond: cc,
        });
        let value = self.value(Op::Select { cond, a, b });
        self.put_part(dst, width, value)
    }

    fn setcc(&mut self, cc: ConditionCode, dst: Part) -> Result<(), Reject> {
        let value = self.value(Op::Test {
            flags: self.state.flags,
            cond: cc,
        });
        self.put_part(dst, 1, value)
    }

    fn test(&mut self, cond: ConditionCode) -> Value {
        let flags = self.state.flags;
        self.value(Op::Test { flags, cond })
    }

    /// `xadd` or `cmpxchg`.
    fn exchange_add(&mut self, kind: M, dst: Part, src: u8, width: u8) -> Result<(), Reject> {
        let (src, eax) = (Part::Reg(src), Part::Reg(0));
        let old = self.part(dst, width)?;
        let new = self.part(src, width)?;
        if kind == M::Xadd {
            let sum = self.int(IntOp::Add, old, new);
            self.flags(FlagKind::Add, width, old, new);
            self.put_part(src, width, old)?;
            return self.put_part(dst, width, sum);
        }
        let expected = self.part(eax, width)?;
        self.flags(FlagKind::Sub, width, expected, old);
        let cond = self.test(ConditionCode::e);
        let (a, b) = (new, old);
        let value = self.value(Op::Select { cond, a, b });
        // It writes its operand either way.
        self.put_part(dst, width, value)?;
        let a = self.part(eax, width)?;
        let value = self.value(Op::Select { cond, a, b });
        self.put_part(eax, width, value)
    }

    /// `rcl` or `rcr` of a dword by 1 to 31.
    fn rotate_through(&mut self, left: bool, dst: Part, n: u32) -> Result<(), Reject> {
        let value = self.part(dst, 4)?;
        let carry = self.test(ConditionCode::b);
        let (first, last) = if left {
            (IntOp::Shl, IntOp::Shr)
        } else {
            (IntOp::Shr, IntOp::Shl)
        };
        let count = self.imm(n);
        let moved = self.int(first, value, count);
        let at = self.imm(if left { n - 1 } else { 32 - n });
        let carry_in = self.int(IntOp::Shl, carry, at);
        let mut result = self.int(IntOp::Or, moved, carry_in);
        if n > 1 {
            let count = self.imm(33 - n);
            let around = self.int(last, value, count);
            result = self.int(IntOp::Or, result, around);
        }
        let at = self.imm(if left { 32 - n } else { n - 1 });
        let out = self.int(IntOp::Shr, value, at);
        if n > 1 {
            self.flags(FlagKind::CarryBit, 4, out, out);
        } else {
            // OF is whether the sign changed. What `ror` leaves has CF as its
            // top bit, and OF is whether the next one differs.
            let (one, thirty, top) = (self.imm(1), self.imm(30), self.imm(31));
            let out = self.int(IntOp::And, out, one);
            let turned = self.int(IntOp::Xor, value, result);
            let changed = self.int(IntOp::Shr, turned, top);
            let second = self.int(IntOp::Xor, out, changed);
            let second = self.int(IntOp::Shl, second, thirty);
            let first = self.int(IntOp::Shl, out, top);
            let rotated = self.int(IntOp::Or, first, second);
            self.flags(FlagKind::Ror, 4, rotated, one);
        }
        self.put_part(dst, 4, result)
    }

    /// `rol` or `ror` of a byte or word.
    fn narrow_rotate(
        &mut self,
        left: bool,
        dst: Part,
        count: Value,
        width: u8,
    ) -> Result<(), Reject> {
        let value = self.part(dst, width)?;
        // The operand repeated turns as the operand does.
        let copies = self.imm(if width == 1 { 0x0101_0101 } else { 0x0001_0001 });
        let repeated = self.int(IntOp::Mul, value, copies);
        let right = if left {
            self.value(Op::IntUnary(IntUnary::Neg, count))
        } else {
            count
        };
        // Its own end bits are also those of the whole.
        let result = self.int(IntOp::Ror, repeated, right);
        let kind = if left { FlagKind::Rol } else { FlagKind::Ror };
        self.flags(kind, 4, result, count);
        self.put_part(dst, width, result)
    }

    fn narrow_quotient(&mut self, src: Part, signed: bool, width: u8) -> Result<(), Reject> {
        let divisor = self.extend(src, width, signed)?;
        let dividend = if width == 1 {
            self.extend(Part::Reg(0), 2, signed)?
        } else {
            let low = self.part(Part::Reg(0), 2)?;
            let high = self.part(Part::Reg(2), 2)?;
            let count = self.imm(16);
            let high = self.int(IntOp::Shl, high, count);
            self.int(IntOp::Or, high, low)
        };
        let widen = if signed {
            IntUnary::SignWiden
        } else {
            IntUnary::Widen
        };
        let dividend = self.value(Op::IntUnary(widen, dividend));
        let quotient = self.value(Op::Div {
            signed,
            dividend,
            divisor,
            proved: false,
        });
        // One that does not fit raises #DE too.
        let narrow = match (signed, width) {
            (true, 1) => IntUnary::SignExtend8,
            (true, _) => IntUnary::SignExtend16,
            (false, 1) => IntUnary::ZeroExtend8,
            (false, _) => IntUnary::ZeroExtend16,
        };
        let low = self.value(Op::IntUnary(narrow, quotient));
        let value = self.int(IntOp::Xor, quotient, low);
        let pc = self.unit.trace.insts[self.index].pc.into();
        self.func
            .push(self.block, Op::Expect { value, bits: 0, pc });
        let remainder = self.value(Op::Remainder {
            quotient,
            dividend,
            divisor,
        });
        self.put_part(Part::Reg(0), width, quotient)?;
        // AH is register 4 among the bytes.
        self.put_part(Part::Reg(if width == 1 { 4 } else { 2 }), width, remainder)
    }

    fn exchange(&mut self, a: Part, b: Part, width: u8) -> Result<(), Reject> {
        let (x, y) = (self.part(a, width)?, self.part(b, width)?);
        self.put_part(a, width, y)?;
        self.put_part(b, width, x)
    }

    fn parts(&mut self, p: Parts) -> Result<(), Reject> {
        let kind = match p.kind {
            Mnemonic::Shl | Mnemonic::Sal => ShiftKind::Shl,
            Mnemonic::Shr => ShiftKind::Shr,
            Mnemonic::Sar => ShiftKind::Sar,
            Mnemonic::Rol => ShiftKind::Rol,
            Mnemonic::Ror => ShiftKind::Ror,
            Mnemonic::Rcl | Mnemonic::Rcr if p.width == 4 => {
                let Some(Count::Imm(n @ 1..)) = p.count else {
                    return Err(Reject::Unsupported(self.index));
                };
                return self.rotate_through(p.kind == Mnemonic::Rcl, p.dst, n.into());
            }
            Mnemonic::Shld | Mnemonic::Shrd => return self.double_shift(p),
            kind => {
                let (source, _) = p.source.ok_or(Reject::Unsupported(self.index))?;
                return self.binary(kind, p.dst, source, p.width);
            }
        };
        let count = match p.count {
            Some(Count::Imm(n)) if n != 0 => self.imm(n.into()),
            Some(Count::Cl) => self.state.regs[1],
            _ => return Err(Reject::Unsupported(self.index)),
        };
        if p.width < 4 && matches!(kind, ShiftKind::Rol | ShiftKind::Ror) {
            return self.narrow_rotate(kind == ShiftKind::Rol, p.dst, count, p.width);
        }
        self.shift(kind, p.dst, count, p.width)
    }

    /// `shld` or `shrd` of dwords by a constant, as fixed-point products use it.
    fn double_shift(&mut self, p: Parts) -> Result<(), Reject> {
        let (Some((source, 4)), Some(Count::Imm(n @ 2..))) = (p.source, p.count) else {
            return Err(Reject::Unsupported(self.index));
        };
        let right = if p.kind == Mnemonic::Shrd { n } else { 32 - n };
        let (a, b) = (self.part(p.dst, 4)?, self.part(source, 4)?);
        let (low, high) = if p.kind == Mnemonic::Shrd {
            (a, b)
        } else {
            (b, a)
        };
        let (right, left) = (self.imm(right.into()), self.imm((32 - right).into()));
        let low = self.int(IntOp::Shr, low, right);
        let high = self.int(IntOp::Shl, high, left);
        let result = self.int(IntOp::Or, high, low);
        // The last bit shifted out: from the bottom for `shrd`, else the top.
        let carry = if p.kind == Mnemonic::Shrd {
            n - 1
        } else {
            32 - n
        };
        self.flags(FlagKind::DoubleShift, carry, result, a);
        self.put_part(p.dst, 4, result)
    }

    fn shift(&mut self, kind: ShiftKind, dst: Part, count: Value, width: u8) -> Result<(), Reject> {
        let a = self.part(dst, width)?;
        let (op, flag) = match kind {
            ShiftKind::Shl => (IntOp::Shl, FlagKind::Shl),
            ShiftKind::Shr => (IntOp::Shr, FlagKind::Shr),
            ShiftKind::Sar => (IntOp::Sar, FlagKind::Sar),
            ShiftKind::Rol | ShiftKind::Ror => {
                let right = if kind == ShiftKind::Rol {
                    self.value(Op::IntUnary(IntUnary::Neg, count))
                } else {
                    count
                };
                let result = self.int(IntOp::Ror, a, right);
                let flag = if kind == ShiftKind::Rol {
                    FlagKind::Rol
                } else {
                    FlagKind::Ror
                };
                self.flags(flag, width, result, count);
                return self.put_part(dst, width, result);
            }
        };
        let input = if kind == ShiftKind::Sar && width < 4 {
            let extend = if width == 1 {
                IntUnary::SignExtend8
            } else {
                IntUnary::SignExtend16
            };
            self.value(Op::IntUnary(extend, a))
        } else {
            a
        };
        let result = self.int(op, input, count);
        self.flags(flag, width, a, count);
        self.put_part(dst, width, result)
    }
    fn push(&mut self, value: Value) -> Result<(), Reject> {
        let mem = Mem {
            base: Some(ESP),
            index: None,
            scale: 1,
            address_bits: 32,
            disp: (-4i32) as u32,
            fs: false,
        };
        self.write(mem, 4, value)?;
        let four = self.imm(4);
        self.state.regs[ESP as usize] = self.int(IntOp::Sub, self.state.regs[ESP as usize], four);
        Ok(())
    }
    fn pop(&mut self) -> Result<Value, Reject> {
        let mem = Mem {
            base: Some(ESP),
            index: None,
            scale: 1,
            address_bits: 32,
            disp: 0,
            fs: false,
        };
        let value = self.read(mem, 4, Type::I32)?;
        let four = self.imm(4);
        self.state.regs[ESP as usize] = self.int(IntOp::Add, self.state.regs[ESP as usize], four);
        Ok(value)
    }
}

pub(super) fn part(src: Src) -> Part {
    match src {
        Src::Reg(r) => Part::Reg(r),
        Src::Imm(n) => Part::Imm(n),
        Src::Mem(mem) => Part::Mem(mem),
    }
}
fn register(r: u8, width: u8) -> (u8, u32) {
    if width == 1 && r >= 4 {
        (r - 4, 8)
    } else {
        (r, 0)
    }
}
