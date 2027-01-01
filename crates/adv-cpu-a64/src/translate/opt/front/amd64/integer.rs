//! Integer instructions. Flags come from the numeric operands, and what an
//! operation leaves unchanged comes from the flags before it.
use super::{Front64, Place, word};
use crate::translate::front::amd64::{Code, ConditionCode, Gpr, K, M};
use crate::translate::opt::ir::*;

const RAX: usize = 0;
const RCX: usize = 1;
const RDX: usize = 2;
const RSP: usize = 4;

fn register(index: usize, width: u8) -> Place {
    Place::Register(Gpr {
        index,
        bits: u32::from(width) * 8,
        shift: 0,
    })
}

impl Front64<'_> {
    /// Operand `n` at `width` bytes, where immediates are sign-extended.
    fn source(&mut self, n: u32, width: u8) -> Option<Value> {
        let i = &self.insns[self.index];
        if matches!(
            i.op_kind(n),
            K::Immediate8
                | K::Immediate8to16
                | K::Immediate8to32
                | K::Immediate8to64
                | K::Immediate16
                | K::Immediate32
                | K::Immediate32to64
                | K::Immediate64
        ) {
            let mask = u64::MAX >> (64 - 8 * u32::from(width));
            let n = i.immediate(n) & mask;
            return Some(self.constant(word(width), n));
        }
        let place = self.place(n)?;
        (place.width() == width).then(|| self.read(place))
    }

    fn flags(&mut self, kind: FlagKind, width: u8, a: Value, b: Value) {
        self.state.flags = self.push(Op::Flags {
            kind,
            width,
            a,
            b,
            prior: Some(self.state.flags),
        });
    }

    /// Sign-extends an operand to its type.
    fn signed(&mut self, value: Value, width: u8) -> Value {
        match width {
            1 => self.unary(IntUnary::SignExtend8, value),
            2 => self.unary(IntUnary::SignExtend16, value),
            _ => value,
        }
    }

    /// Builds the current instruction, or nothing if it has no lowering.
    pub(super) fn instruction(&mut self) -> Option<()> {
        let i = self.insns[self.index];
        // Another thread's accesses may not come between the two of one.
        if i.has_lock_prefix() {
            return None;
        }
        match i.mnemonic() {
            // The operand is a hint, or no operand at all.
            M::Nop | M::Endbr64 | M::Endbr32 => {}
            M::Prefetcht0 | M::Prefetcht1 | M::Prefetcht2 | M::Prefetchnta | M::Prefetchw => {}
            M::Mov => {
                let dst = self.place(0)?;
                let value = self.source(1, dst.width())?;
                self.write(dst, value);
            }
            M::Movzx | M::Movsx | M::Movsxd => self.extend(i.mnemonic() != M::Movzx)?,
            M::Lea => {
                let dst = self.place(0)?;
                let mut value = self.effective(&i);
                if dst.width() != 8 {
                    value = self.unary(IntUnary::Low32, value);
                }
                self.write(dst, value);
            }
            M::Add => self.binary(IntOp::Add, FlagKind::Add)?,
            M::Sub => self.binary(IntOp::Sub, FlagKind::Sub)?,
            M::And => self.binary(IntOp::And, FlagKind::Logic)?,
            M::Or => self.binary(IntOp::Or, FlagKind::Logic)?,
            M::Xor => self.binary(IntOp::Xor, FlagKind::Logic)?,
            M::Adc => self.binary(IntOp::Add, FlagKind::AddCarry)?,
            M::Sbb => self.binary(IntOp::Sub, FlagKind::SubBorrow)?,
            M::Cmp => {
                let left = self.place(0)?;
                let a = self.read(left);
                let b = self.source(1, left.width())?;
                self.flags(FlagKind::Sub, left.width(), a, b);
            }
            M::Test => {
                let left = self.place(0)?;
                let a = self.read(left);
                let b = self.source(1, left.width())?;
                let result = self.int(IntOp::And, a, b);
                self.flags(FlagKind::Logic, left.width(), result, result);
            }
            M::Inc | M::Dec | M::Neg | M::Not => {
                let dst = self.place(0)?;
                let a = self.read(dst);
                let (result, kind) = match i.mnemonic() {
                    M::Inc => (self.int_imm(IntOp::Add, a, 1), Some(FlagKind::Increment)),
                    M::Dec => (self.int_imm(IntOp::Sub, a, 1), Some(FlagKind::Decrement)),
                    M::Neg => (self.unary(IntUnary::Neg, a), Some(FlagKind::Negate)),
                    _ => (self.unary(IntUnary::Not, a), None),
                };
                if let Some(kind) = kind {
                    self.flags(kind, dst.width(), a, a);
                }
                self.write(dst, result);
            }
            M::Shl => self.shift(IntOp::Shl, FlagKind::Shl)?,
            M::Shr => self.shift(IntOp::Shr, FlagKind::Shr)?,
            M::Sar => self.shift(IntOp::Sar, FlagKind::Sar)?,
            M::Rol => self.rotate(FlagKind::Rol)?,
            M::Ror => self.rotate(FlagKind::Ror)?,
            M::Mul => self.wide_multiply(false)?,
            M::Imul if i.op_count() == 1 => self.wide_multiply(true)?,
            M::Imul => {
                let dst = self.place(0)?;
                let width = dst.width();
                let (first, second) = if i.op_count() == 3 { (1, 2) } else { (0, 1) };
                let a = self.source(first, width)?;
                let b = self.source(second, width)?;
                let result = self.int(IntOp::Mul, a, b);
                self.flags(FlagKind::MulSigned, width, a, b);
                self.write(dst, result);
            }
            M::Bt => self.bit_test()?,
            M::Bswap => self.byte_swap()?,
            M::Push => {
                if matches!(i.code(), Code::Push_imm16 | Code::Pushw_imm8) {
                    return None;
                }
                let value = self.source(0, 8)?;
                let top = self.int_imm(IntOp::Sub, self.state.regs[RSP], 8);
                self.state.regs[RSP] = top;
                self.store(top, 8, value);
            }
            M::Pop => {
                let dst = self.place(0)?;
                if !matches!(dst, Place::Register(r) if r.bits == 64) {
                    return None;
                }
                let top = self.state.regs[RSP];
                let value = self.load(Type::I64, 8, top);
                self.state.regs[RSP] = self.int_imm(IntOp::Add, top, 8);
                self.write(dst, value);
            }
            M::Xchg => {
                let (a, b) = (self.place(0)?, self.place(1)?);
                // The memory form is always locked.
                if !matches!((a, b), (Place::Register(_), Place::Register(_))) {
                    return None;
                }
                let (x, y) = (self.read(a), self.read(b));
                self.write(a, y);
                self.write(b, x);
            }
            M::Cbw | M::Cwde | M::Cdqe | M::Cwd | M::Cdq | M::Cqo => self.accumulator(i.code()),
            _ if i.condition_code() == ConditionCode::None => self.simd()?,
            _ => self.conditional(i.condition_code())?,
        }
        Some(())
    }

    fn extend(&mut self, signed: bool) -> Option<()> {
        let (dst, src) = (self.place(0)?, self.place(1)?);
        if src.width() >= dst.width() {
            return None;
        }
        let mut value = self.read(src);
        if signed {
            value = self.signed(value, src.width());
        }
        if dst.width() == 8 {
            value = self.unary(
                if signed {
                    IntUnary::SignWiden
                } else {
                    IntUnary::Widen
                },
                value,
            );
        }
        self.write(dst, value);
        Some(())
    }

    fn binary(&mut self, op: IntOp, kind: FlagKind) -> Option<()> {
        let dst = self.place(0)?;
        let width = dst.width();
        let a = self.read(dst);
        let b = self.source(1, width)?;
        let mut result = self.int(op, a, b);
        if matches!(kind, FlagKind::AddCarry | FlagKind::SubBorrow) {
            let mut carry = self.test(ConditionCode::b);
            if width == 8 {
                carry = self.unary(IntUnary::Widen, carry);
            }
            result = self.int(op, result, carry);
        }
        if kind == FlagKind::Logic {
            self.flags(kind, width, result, result);
        } else {
            self.flags(kind, width, a, b);
        }
        self.write(dst, result);
        Some(())
    }

    /// The count of a shift or rotation: a constant after masking, or CL.
    fn count(&mut self, width: u8) -> Result<u64, Value> {
        let i = &self.insns[self.index];
        if i.op1_kind() == K::Register {
            Err(self.read(register(RCX, 1)))
        } else {
            Ok(i.immediate(1) & if width == 8 { 63 } else { 31 })
        }
    }

    fn shift(&mut self, op: IntOp, kind: FlagKind) -> Option<()> {
        let dst = self.place(0)?;
        let width = dst.width();
        let a = self.read(dst);
        let from = if op == IntOp::Sar {
            self.signed(a, width)
        } else {
            a
        };
        let count = match self.count(width) {
            // The result is still written, and the flags stay.
            Ok(0) => {
                self.write(dst, a);
                return Some(());
            }
            Ok(n) => self.constant(word(width), n),
            Err(count) if width == 8 => self.unary(IntUnary::Widen, count),
            Err(count) => count,
        };
        let result = self.int(op, from, count);
        self.flags(kind, width, a, count);
        self.write(dst, result);
        Some(())
    }

    fn rotate(&mut self, kind: FlagKind) -> Option<()> {
        let dst = self.place(0)?;
        let width = dst.width();
        if width < 4 {
            return None;
        }
        let a = self.read(dst);
        let count = match self.count(width) {
            Ok(0) => {
                self.write(dst, a);
                return Some(());
            }
            Ok(n) => self.constant(word(width), n),
            Err(count) if width == 8 => self.unary(IntUnary::Widen, count),
            Err(count) => count,
        };
        // A rotation to the left is one to the right by the other bits.
        let right = if kind == FlagKind::Ror {
            count
        } else {
            match self.count(width) {
                Ok(n) => self.constant(word(width), u64::from(width) * 8 - n),
                Err(_) => self.unary(IntUnary::Neg, count),
            }
        };
        let result = self.int(IntOp::Ror, a, right);
        self.flags(kind, width, result, count);
        self.write(dst, result);
        Some(())
    }

    /// `MUL` and the `IMUL` that writes both halves of the product.
    fn wide_multiply(&mut self, signed: bool) -> Option<()> {
        let src = self.place(0)?;
        let width = src.width();
        let a = self.read(register(RAX, width));
        let b = self.read(src);
        let (low, high) = if width == 8 {
            let high = if signed {
                IntOp::MulHighSigned
            } else {
                IntOp::MulHighUnsigned
            };
            (self.int(IntOp::Mul, a, b), self.int(high, a, b))
        } else {
            let mut operand = |v| match (width, signed) {
                (4, true) => self.unary(IntUnary::SignWiden, v),
                (4, false) => self.unary(IntUnary::Widen, v),
                (_, true) => self.signed(v, width),
                _ => v,
            };
            let (x, y) = (operand(a), operand(b));
            let product = self.int(IntOp::Mul, x, y);
            let high = self.int_imm(IntOp::Shr, product, u64::from(width) * 8);
            if width == 4 {
                (
                    self.unary(IntUnary::Low32, product),
                    self.unary(IntUnary::Low32, high),
                )
            } else {
                (product, high)
            }
        };
        if signed {
            self.flags(FlagKind::MulSigned, width, a, b);
        } else {
            self.flags(FlagKind::MulUnsigned, width, high, high);
        }
        if width == 1 {
            // The whole product goes to AX.
            self.write(register(RAX, 2), low);
        } else {
            self.write(register(RAX, width), low);
            self.write(register(RDX, width), high);
        }
        Some(())
    }

    fn bit_test(&mut self) -> Option<()> {
        let left = self.place(0)?;
        let width = left.width();
        let a = self.read(left);
        let i = &self.insns[self.index];
        let mask = u64::from(width) * 8 - 1;
        let bit = if i.op1_kind() == K::Register {
            // A register selects a bit outside a memory operand too.
            if !matches!(left, Place::Register(_)) {
                return None;
            }
            let n = self.source(1, width)?;
            self.int_imm(IntOp::And, n, mask)
        } else {
            let n = i.immediate(1) & mask;
            self.constant(word(width), n)
        };
        let bit = self.int(IntOp::Shr, a, bit);
        self.flags(FlagKind::CarryBit, width, bit, bit);
        Some(())
    }

    fn byte_swap(&mut self) -> Option<()> {
        let dst = self.place(0)?;
        let a = self.read(dst);
        let result = match dst.width() {
            4 => self.unary(IntUnary::ByteSwap, a),
            8 => {
                let mut half = |op| {
                    let half = self.unary(op, a);
                    let half = self.unary(IntUnary::ByteSwap, half);
                    self.unary(IntUnary::Widen, half)
                };
                let (low, high) = (half(IntUnary::High32), half(IntUnary::Low32));
                let high = self.int_imm(IntOp::Shl, high, 32);
                self.int(IntOp::Or, low, high)
            }
            _ => return None,
        };
        self.write(dst, result);
        Some(())
    }

    /// Extends the accumulator within itself, or its sign into RDX.
    fn accumulator(&mut self, code: Code) {
        let (from, dst, width) = match code {
            Code::Cbw => (1, RAX, 2),
            Code::Cwde => (2, RAX, 4),
            Code::Cdqe => (4, RAX, 8),
            Code::Cwd => (2, RDX, 2),
            Code::Cdq => (4, RDX, 4),
            _ => (8, RDX, 8),
        };
        let value = self.read(register(RAX, from));
        let mut value = self.signed(value, from);
        if code == Code::Cdqe {
            value = self.unary(IntUnary::SignWiden, value);
        }
        if dst == RDX {
            let sign = if from == 8 { 63 } else { 31 };
            value = self.int_imm(IntOp::Sar, value, sign);
        }
        self.write(register(dst, width), value);
    }

    /// `SETcc` and `CMOVcc`.
    fn conditional(&mut self, cc: ConditionCode) -> Option<()> {
        if cc == ConditionCode::None {
            return None;
        }
        let dst = self.place(0)?;
        match self.insns[self.index].op_count() {
            1 if dst.width() == 1 => {
                let value = self.test(cc);
                self.write(dst, value);
            }
            2 if matches!(dst, Place::Register(_)) && dst.width() > 1 => {
                // A false condition reads memory and clears the upper half
                // of a dword's register too.
                let a = self.source(1, dst.width())?;
                let b = self.read(dst);
                let cond = self.test(cc);
                let value = self.push(Op::Select { cond, a, b });
                self.write(dst, value);
            }
            _ => return None,
        }
        Some(())
    }
}
