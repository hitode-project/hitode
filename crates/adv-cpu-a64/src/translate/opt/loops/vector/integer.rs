//! Integer values in lanes, comparisons, and the choices that lanes make by them.

use super::{
    Access, Binary, Builder, Cc, FlagKind, IntUnary, Integer, MASKED, Op, OpCode, PackedUnary,
    Shape, Tree, Type, Unary, Value, VecOp, low_mask, ops, packed_binary,
};
use crate::encode::{Arr, Logic, Narrowing, Permute, Same, ShiftImm};

/// The lanes where something holds.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mask {
    None,
    All,
    /// Those of ones in a register, or of zeros.
    Ones(usize),
    Zeros(usize),
}

impl Mask {
    /// The register, and whether its ones are the lanes.
    pub fn register(self) -> Option<(usize, bool)> {
        match self {
            Self::Ones(id) => Some((id, true)),
            Self::Zeros(id) => Some((id, false)),
            Self::None | Self::All => None,
        }
    }
}

impl std::ops::Not for Mask {
    type Output = Self;

    fn not(self) -> Self {
        match self {
            Self::None => Self::All,
            Self::All => Self::None,
            Self::Ones(id) => Self::Zeros(id),
            Self::Zeros(id) => Self::Ones(id),
        }
    }
}

pub(super) struct Comparison {
    operands: Option<(Value, Value)>,
    pub op: Binary,
    pub left: usize,
    pub right: usize,
    pub inverted: bool,
}

impl Builder<'_> {
    pub fn scalar(&mut self, v: Value, mask: u32) -> Option<usize> {
        let v = self.resolve(v);
        if mask == 0 {
            return Some(self.constant(0));
        }
        if let Some(&id) = self.mapped.get(&(v, mask)) {
            return Some(id);
        }
        // Shared operands may be wanted under very many masks.
        if self.mapped.len() > MASKED {
            return None;
        }
        let id = self.scalar_op(v, mask)?;
        self.mapped.insert((v, mask), id);
        Some(id)
    }

    fn scalar_op(&mut self, v: Value, mask: u32) -> Option<usize> {
        let defs = self.values.defs;
        let arr = self.shape.integers();
        let bits = arr.bits();
        if let Some(n) = defs.constant(v) {
            if self.shape == Shape::Packed(8) && self.values.func.ty(v) == Type::I32 {
                let word = u128::from(n as u32);
                return Some(self.constant(word | word << 32));
            }
            return Some(self.constant(n));
        }
        // Each dword holds independent byte, word or dword lanes. Combine
        // four such results without mixing bits between guest iterations.
        if self.shape == Shape::Scalar(4)
            && let Some(Op::Vec(VecOp::Same(op, log, _), a, b)) = defs.op(v)
            && let Some(op) = ops::same_lanes(op, log)
        {
            let a = self.scalar(a, u32::MAX)?;
            let b = self.scalar(b, u32::MAX)?;
            return Some(self.binary(Binary::Same(op, ops::vectors(log)), a, b));
        }
        if self.values.func.ty(v) != Type::I32 {
            return None;
        }
        if defs.invariant(&self.values.loop_.blocks, v)
            || self.values.stable.get(&v).is_some_and(|m| mask & !m == 0)
        {
            return Some(self.emit(OpCode::Broadcast(v), vec![]));
        }
        if let Some(id) = self.running(v, mask)? {
            return Some(id);
        }
        if let Some(tree) = self.values.paths.selects.get(&v) {
            return self.choose(tree, mask);
        }
        Some(match defs.op(v)? {
            Op::Load { .. } => {
                if let Some(&input) = self.mapped.get(&(v, u32::MAX)) {
                    return Some(input);
                }
                if self.shape != Shape::Packed(8) {
                    return None;
                }
                let narrow = self
                    .values
                    .loop_
                    .streams
                    .iter()
                    .find(|s| s.access == Access::Load(v))?;
                let (wide, shift) = self.values.loop_.covering_read(*narrow)?;
                let input = self.packed(wide)?;
                if shift == 0 {
                    input
                } else {
                    self.emit(
                        OpCode::Unary(Unary::Shift(ShiftImm::Ushr, Arr::D2, shift)),
                        vec![input],
                    )
                }
            }
            Op::Bits { value, .. } if self.shape == Shape::Packed(8) => self.packed(value)?,
            Op::Test { .. } => {
                let (lanes, ones) = self.condition(v)?.register()?;
                let one = self.constant(1);
                let op = if ones { Logic::And } else { Logic::Bic };
                self.binary(Binary::Logic(op), one, lanes)
            }
            Op::Int(op, a, b) => match ops::integer(op)? {
                Integer::Logic(kind) => {
                    let (of_a, of_b) = if kind == Logic::And {
                        // Lanes hold anything where they are not asked, so
                        // one side must be right where the other is not.
                        let (sa, sb) = (self.values.may_set(a), self.values.may_set(b));
                        (mask & sb, mask & (sa | !sb))
                    } else {
                        (mask, mask)
                    };
                    let a = self.scalar(a, of_a)?;
                    let b = self.scalar(b, of_b)?;
                    self.dword(OpCode::Binary(Binary::Logic(kind)), vec![a, b])
                }
                Integer::Same(kind) => {
                    let demand = u32::MAX >> mask.leading_zeros();
                    let a = self.scalar(a, demand)?;
                    let b = self.scalar(b, demand)?;
                    self.dword(OpCode::Binary(Binary::Same(kind, arr)), vec![a, b])
                }
                Integer::Left => {
                    let shift = defs.constant(b)? as u32 & 31;
                    if shift >= bits {
                        self.constant(0)
                    } else {
                        let a = self.scalar(a, mask >> shift)?;
                        self.shift(ShiftImm::Shl, shift, a)
                    }
                }
                Integer::Right { signed } => {
                    let shift = defs.constant(b)? as u32 & 31;
                    let input = self.values.may_set(a);
                    let signed = signed && input >> 31 != 0;
                    if bits < 32 && ((input >> bits) != 0 || signed) {
                        return None;
                    }
                    let op = if signed {
                        ShiftImm::Sshr
                    } else {
                        ShiftImm::Ushr
                    };
                    let a = self.scalar(a, if signed { u32::MAX } else { mask << shift })?;
                    if shift >= bits {
                        self.constant(0)
                    } else {
                        self.shift(op, shift, a)
                    }
                }
            },
            Op::IntUnary(IntUnary::Not, a) => {
                let a = self.scalar(a, mask)?;
                self.dword(OpCode::Unary(Unary::Not), vec![a])
            }
            Op::IntUnary(op, a) => {
                let (width, signed) = ops::extension(op)?;
                let low = low_mask(width);
                let sign = if signed && mask & !low != 0 {
                    1 << (width * 8 - 1)
                } else {
                    0
                };
                let a = self.scalar(a, mask & low | sign)?;
                if mask & !low == 0 {
                    a
                } else if signed {
                    let shift = bits - u32::from(width) * 8;
                    let a = self.shift(ShiftImm::Shl, shift, a);
                    self.shift(ShiftImm::Sshr, shift, a)
                } else {
                    let b = self.constant(u128::from(low));
                    self.binary(Binary::Logic(Logic::And), a, b)
                }
            }
            Op::Select { cond, a, b } => self.select(cond, a, b, mask)?,
            _ => return None,
        })
    }

    pub fn compare(&mut self, test: Value) -> Option<Comparison> {
        let Op::Test { flags, cond } = self.values.defs.op(self.resolve(test))? else {
            return None;
        };
        let Op::Flags {
            kind, width, a, b, ..
        } = self.values.defs.op(self.resolve(flags))?
        else {
            return None;
        };
        let equal = matches!(cond, Cc::e | Cc::ne);
        let sign = matches!(cond, Cc::s | Cc::ns);
        let signed = matches!(cond, Cc::l | Cc::le | Cc::g | Cc::ge);
        if !(equal || sign || signed || matches!(cond, Cc::b | Cc::be | Cc::a | Cc::ae)) {
            return None;
        }
        let whole = low_mask(width);
        if kind == FlagKind::Add {
            // An addition carries if one side exceeds the room over the other.
            let arr = self.shape.integers();
            if !matches!(cond, Cc::b | Cc::ae) || arr.bits() != u32::from(width) * 8 {
                return None;
            }
            let a = self.scalar(a, whole)?;
            return Some(Comparison {
                operands: None,
                op: Binary::UnsignedGt(arr),
                left: self.scalar(b, whole)?,
                right: self.emit(OpCode::Unary(Unary::Not), vec![a]),
                inverted: cond == Cc::ae,
            });
        }
        // A result of zero has these bits of `a` clear. A shift by zero keeps
        // older flags.
        let count = self.values.defs.constant(b).map(|n| n as u32 & 31);
        let (b, tested) = match kind {
            FlagKind::Sub => (Some(b), whole),
            // These are the flags of a comparison with zero.
            FlagKind::Logic => (None, whole),
            FlagKind::Shr if equal => (None, whole & u32::MAX << count.filter(|&n| n != 0)?),
            FlagKind::Shl if equal => (None, whole >> count.filter(|&n| n != 0)?),
            _ => return None,
        };
        let b = b.filter(|&b| !sign || self.values.defs.constant(b) != Some(0));
        let arr = self.shape.integers();
        if arr.bits() < u32::from(width) * 8 {
            let omitted = !low_mask((arr.bits() / 8) as u8);
            let set = self.values.may_set(a) | b.map_or(0, |b| self.values.may_set(b));
            if signed || sign || set & omitted != 0 {
                return None;
            }
        }
        let mut left = self.scalar(a, tested)?;
        if tested != whole {
            let bits = self.constant(u128::from(tested));
            left = self.binary(Binary::Logic(Logic::And), left, bits);
        }
        let mut right = match b {
            Some(b) => Some(self.scalar(b, whole)?),
            None => None,
        };
        if sign && let Some(b) = right.take() {
            left = self.binary(Binary::Same(Same::Sub, arr), left, b);
        }
        // Narrow guest compares shift their operands, so those vector
        // operands cannot also supply the value of a min/max.
        let shift = arr.bits().saturating_sub(u32::from(width) * 8);
        let mut operands = b.filter(|_| shift == 0).map(|b| (a, b));
        left = self.shift(ShiftImm::Shl, shift, left);
        let mut right = match right {
            Some(right) => self.shift(ShiftImm::Shl, shift, right),
            None => self.constant(0),
        };
        if matches!(cond, Cc::l | Cc::ge | Cc::b | Cc::ae | Cc::s | Cc::ns) {
            std::mem::swap(&mut left, &mut right);
            operands = operands.map(|(a, b)| (b, a));
        }
        Some(Comparison {
            operands: operands.filter(|_| !sign),
            op: if equal {
                Binary::Same(Same::Cmeq, arr)
            } else if signed || sign {
                Binary::Same(Same::Cmgt, arr)
            } else {
                Binary::UnsignedGt(arr)
            },
            left,
            right,
            inverted: matches!(cond, Cc::ne | Cc::ge | Cc::le | Cc::ae | Cc::be | Cc::ns),
        })
    }

    /// The lanes where `test` holds.
    pub fn condition(&mut self, test: Value) -> Option<Mask> {
        if let Some(&mask) = self.conditions.get(&test) {
            return Some(mask);
        }
        let compared = self.compare(test)?;
        Some(self.compared(test, &compared))
    }

    fn compared(&mut self, test: Value, compared: &Comparison) -> Mask {
        let &Comparison {
            op,
            left,
            right,
            inverted,
            ..
        } = compared;
        if let Some(&mask) = self.conditions.get(&test) {
            return mask;
        }
        let id = self.binary(op, left, right);
        let mask = if inverted {
            Mask::Zeros(id)
        } else {
            Mask::Ones(id)
        };
        self.conditions.insert(test, mask);
        mask
    }

    fn and_masks(&mut self, a: Mask, b: Mask) -> Mask {
        let (op, a, b) = match (a, b) {
            (Mask::None, _) | (_, Mask::None) => return Mask::None,
            (Mask::All, other) | (other, Mask::All) => return other,
            (Mask::Ones(a), Mask::Ones(b)) => (Logic::And, a.min(b), a.max(b)),
            (Mask::Zeros(a), Mask::Zeros(b)) => (Logic::Orr, a.min(b), a.max(b)),
            (Mask::Ones(a), Mask::Zeros(b)) | (Mask::Zeros(b), Mask::Ones(a)) => (Logic::Bic, a, b),
        };
        let key = (op as u32, a, b);
        let id = if let Some(&id) = self.masks.get(&key) {
            id
        } else {
            let id = self.binary(Binary::Logic(op), a, b);
            self.masks.insert(key, id);
            id
        };
        if op == Logic::Orr {
            Mask::Zeros(id)
        } else {
            Mask::Ones(id)
        }
    }

    /// The lanes that take a leaf that holds.
    pub fn mask_for(&mut self, tree: &Tree<bool>) -> Option<Mask> {
        Some(match tree {
            Tree::Leaf(true) => Mask::All,
            Tree::Leaf(false) => Mask::None,
            Tree::Test(cond, sides) => {
                let cond = self.condition(*cond)?;
                let (yes, no) = (self.mask_for(&sides[0])?, self.mask_for(&sides[1])?);
                match (yes, no) {
                    (Mask::All, no) => !self.and_masks(!cond, !no),
                    (yes, Mask::All) => !self.and_masks(cond, !yes),
                    (yes, no) => {
                        let (yes, no) = (self.and_masks(cond, yes), self.and_masks(!cond, no));
                        !self.and_masks(!yes, !no)
                    }
                }
            }
        })
    }

    pub fn blend(&mut self, mask: Mask, yes: usize, no: usize) -> usize {
        let (mask, yes, no) = match mask {
            Mask::All => return yes,
            Mask::None => return no,
            Mask::Ones(mask) => (mask, yes, no),
            Mask::Zeros(mask) => (mask, no, yes),
        };
        self.emit(OpCode::Blend, vec![mask, yes, no])
    }

    pub fn choose(&mut self, tree: &Tree<Value>, mask: u32) -> Option<usize> {
        match tree {
            &Tree::Leaf(value) => self.scalar(value, mask),
            Tree::Test(cond, sides) => {
                if let [Tree::Leaf(yes), Tree::Leaf(no)] = **sides {
                    return self.select(*cond, yes, no, mask);
                }
                let cond = self.condition(*cond)?;
                let yes = self.choose(&sides[0], mask)?;
                let no = self.choose(&sides[1], mask)?;
                Some(self.blend(cond, yes, no))
            }
        }
    }

    fn select(&mut self, test: Value, mut t: Value, mut f: Value, mask: u32) -> Option<usize> {
        let compared = self.compare(test)?;
        let &Comparison {
            operands,
            op,
            left,
            right,
            inverted,
        } = &compared;
        if inverted {
            std::mem::swap(&mut t, &mut f);
        }
        let arr = self.shape.integers();
        if let Some((a, b)) = operands
            && ((t, f) == (a, b) || (t, f) == (b, a))
        {
            let op = match (op, t == a) {
                (Binary::Same(Same::Cmgt, _), true) => Some(Same::Smax),
                (Binary::Same(Same::Cmgt, _), false) => Some(Same::Smin),
                (Binary::UnsignedGt(_), true) => Some(Same::Umax),
                (Binary::UnsignedGt(_), false) => Some(Same::Umin),
                _ => None,
            };
            if let Some(op) = op {
                return Some(self.binary(Binary::Same(op, arr), left, right));
            }
        }
        let cond = self.compared(test, &compared);
        let t = self.scalar(t, mask)?;
        let f = self.scalar(f, mask)?;
        Some(self.blend(if inverted { !cond } else { cond }, t, f))
    }

    /// Produce the two low dwords consumed by the final interleave. Both
    /// inputs can share a conversion, including across independent packs.
    fn narrow(&mut self, value: usize, op: Narrowing, log: u8) -> usize {
        if let Some(source) = self.defining(value) {
            if source.op == OpCode::Constant(0) {
                return value;
            }
            // Discarding exactly the low half of a lane already puts it in
            // range for the matching signed or unsigned saturation.
            if let OpCode::Unary(Unary::Shift(shift, arr, n)) = source.op
                && n == 8 << log
                && arr.bits() == 2 * n
                && matches!(
                    (shift, op),
                    (ShiftImm::Ushr, Narrowing::Sqxtun) | (ShiftImm::Sshr, Narrowing::Sqxtn)
                )
            {
                let input = source.inputs[0];
                let lanes = Arr::new(u32::from(log), true);
                return self.binary(Binary::Permute(Permute::Uzp2, lanes), input, input);
            }
        }
        self.emit(
            OpCode::Unary(Unary::Narrow(op, Arr::new(u32::from(log), false))),
            vec![value],
        )
    }

    pub fn packed(&mut self, v: Value) -> Option<usize> {
        let v = self.resolve(v);
        if let Some(&id) = self.mapped.get(&(v, u32::MAX)) {
            return Some(id);
        }
        let full = self.shape == Shape::Packed(16);
        let defs = self.values.defs;
        let id = if let Some(bits) = defs.constant(v) {
            self.constant(bits)
        } else if self.values.func.ty(v) != Type::V128 {
            return None;
        } else if defs.invariant(&self.values.loop_.blocks, v)
            || self.values.stable.get(&v) == Some(&u32::MAX)
        {
            self.emit(OpCode::Broadcast(v), vec![])
        } else {
            match defs.op(v)? {
                Op::Bits { value, .. } if !full => {
                    let input = self.scalar(value, u32::MAX)?;
                    let low = self.constant(0xffff_ffff);
                    self.binary(Binary::Logic(Logic::And), input, low)
                }
                Op::Load { .. } if !full => self.scalar(v, u32::MAX)?,
                Op::VecUnary(op, a) => match ops::packed_unary(op, full)? {
                    PackedUnary::Low => self.packed(a)?,
                    PackedUnary::ShuffleWords(imm) => {
                        let mut a = self.packed(a)?;
                        // The table can select bytes in either dword directly
                        // and supplies zero for out-of-range indices.
                        let mut mask = [0xff; 16];
                        if let Some(and) = self.defining(a)
                            && and.op == OpCode::Binary(Binary::Logic(Logic::And))
                            && let Some(bits) = self.defining(and.inputs[1])
                            && let OpCode::Constant(bits) = bits.op
                            && bits.to_le_bytes().iter().all(|&b| b == 0 || b == 0xff)
                        {
                            mask = bits.to_le_bytes();
                            a = and.inputs[0];
                        }
                        let source = self.high_dword(a).unwrap_or(a);
                        let offset = if source != a { 4 } else { 0 };
                        let indices = std::array::from_fn(|i| {
                            let word = (i % 8) / 2;
                            let byte = i % 2 + 2 * usize::from((imm >> (2 * word)) & 3);
                            let index = i / 8 * 8 + byte;
                            if mask[index] == 0 || byte + offset >= 8 {
                                0xff
                            } else {
                                (index + offset) as u8
                            }
                        });
                        let table =
                            self.emit(OpCode::Constant(u128::from_le_bytes(indices)), vec![]);
                        self.binary(Binary::Table, source, table)
                    }
                    PackedUnary::Shift(_, _, 0) => self.packed(a)?,
                    PackedUnary::Shift(op, arr, n)
                        if n >= arr.bits() && !matches!(op, ShiftImm::Sshr) =>
                    {
                        self.constant(0)
                    }
                    PackedUnary::Shift(op, arr, n) => {
                        let a = self.packed(a)?;
                        self.emit(
                            OpCode::Unary(Unary::Shift(op, arr, n.min(arr.bits()))),
                            vec![a],
                        )
                    }
                },
                Op::Vec(op, a, b) => {
                    let kind = packed_binary(op, full)?;
                    let mut a = self.packed(a)?;
                    let mut b = self.packed(b)?;
                    match op {
                        VecOp::AndNot(_) => std::mem::swap(&mut a, &mut b),
                        VecOp::Unpack(_, log, _) => {
                            // The low and high projections share these two
                            // interleaves. Keep both visible to value numbering.
                            let arr = Arr::new(u32::from(log), true);
                            (a, b) = (
                                self.binary(Binary::Permute(Permute::Zip1, arr), a, b),
                                self.binary(Binary::Permute(Permute::Zip2, arr), a, b),
                            );
                        }
                        VecOp::Pack(narrow, log, _) => {
                            a = self.narrow(a, narrow, log);
                            b = self.narrow(b, narrow, log);
                        }
                        _ => (),
                    }
                    self.binary(kind, a, b)
                }
                _ => return None,
            }
        };
        self.mapped.insert((v, u32::MAX), id);
        Some(id)
    }
}
