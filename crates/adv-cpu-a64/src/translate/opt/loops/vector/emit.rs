//! The host instructions for one instruction of a strip.

use super::{
    ADDRESS, Binary, Builder, FpOp, Inst, Memory, OpCode, SCALAR, Shape, Step, Transfer, Type,
    Unary,
};
use crate::encode::*;

fn float_op(op: FpOp) -> Float {
    match op {
        FpOp::Add => Float::Fadd,
        FpOp::Sub => Float::Fsub,
        FpOp::Mul => Float::Fmul,
        FpOp::Div => Float::Fdiv,
    }
}

impl Builder<'_> {
    pub fn emit_inst(
        &self,
        code: &mut Vec<Step>,
        inst: &Inst,
        locations: &[VReg],
        sign_mask_reg: Option<VReg>,
        acc_reg: Option<VReg>,
        extra_shift: u32,
    ) {
        let target = || locations[inst.outputs[0]];
        let read = |n: usize| locations[inst.inputs[n]];
        match inst.op {
            OpCode::Load(memory) => {
                let regs = inst
                    .outputs
                    .iter()
                    .map(|&v| locations[v])
                    .collect::<Vec<_>>();
                self.memory(code, memory, &regs, extra_shift);
            }
            OpCode::Store(memory) => {
                let regs = inst
                    .inputs
                    .iter()
                    .map(|&v| locations[v])
                    .collect::<Vec<_>>();
                self.memory(code, memory, &regs, extra_shift);
            }
            OpCode::Broadcast(v) => match self.shape {
                Shape::Scalar(_) => {
                    code.push(Step::Gp(v, target(), self.shape.arr()));
                }
                Shape::Packed(_) if self.values.func.ty(v) == Type::I32 => {
                    code.push(Step::Gp(v, target(), Arr::S4));
                }
                Shape::Packed(_) => code.push(Step::Vector(v, target())),
                Shape::Float32 => code.push(Step::FpBroadcast(v, target(), false, false)),
                Shape::Float64 => code.push(Step::FpBroadcast(v, target(), true, false)),
            },
            OpCode::BroadcastExactF32(v) => {
                code.push(Step::FpBroadcast(v, target(), false, true));
            }
            OpCode::ScalarInvariant(v, check_exact) => {
                code.push(Step::FpScalar(
                    v,
                    target(),
                    self.shape == Shape::Float64,
                    check_exact,
                ));
            }
            OpCode::ScalarConstant(bits) => {
                if bits == 0 {
                    code.push(Step::Word(vzero(false, target())));
                } else {
                    code.push(Step::Imm(bits));
                    let size = if self.shape == Shape::Float64 {
                        Size::X
                    } else {
                        Size::W
                    };
                    code.push(Step::Word(fmov_to_v(size, target(), SCALAR)));
                }
            }
            OpCode::Current(value) => code.push(Step::Gp(value, target(), self.shape.arr())),
            OpCode::Before(stream, iteration, bytes) => {
                let arr = match bytes {
                    1 => Arr::B16,
                    2 => Arr::H8,
                    4 => Arr::S4,
                    _ => Arr::D2,
                };
                let load = Transfer::Host(vld1r(arr, target(), ADDRESS));
                code.push(Step::AddressShift(stream, iteration, load));
            }
            OpCode::Select => {
                code.push(Step::Word(vtbl(true, 1, target(), read(0), read(1))));
            }
            OpCode::Lanes(all) => code.push(Step::Lanes(target(), all)),
            OpCode::Slide(bytes) => {
                code.push(Step::Word(vext(target(), read(0), read(1), bytes)));
            }
            OpCode::Constant(bits) => {
                if bits == 0 {
                    code.push(Step::Word(vzero(true, target())));
                } else {
                    code.push(Step::Imm(bits as u64));
                    code.push(Step::Word(vdup(self.shape.arr(), target(), SCALAR)));
                    if self.shape == Shape::Packed(16) {
                        let high = (bits >> 64) as u64;
                        if high != bits as u64 {
                            code.push(Step::Imm(high));
                            code.push(Step::Word(vins_general(3, target(), 1, SCALAR)));
                        }
                    }
                }
            }
            OpCode::Unary(op) => match op {
                Unary::Not => code.push(Step::Word(vnot(true, target(), read(0)))),
                Unary::Shift(op, arr, n) => {
                    code.push(Step::Word(vshift(op, arr, target(), read(0), n)));
                }
                Unary::ShuffleWords(imm) => {
                    let mut index = 0u64;
                    for word in 0..4 {
                        let byte = u64::from(2 * (imm >> (2 * word) & 3));
                        index |= (byte | ((byte + 1) << 8)) << (16 * word);
                    }
                    let table = VReg::new(28);
                    code.push(Step::Imm(index));
                    code.push(Step::Word(fmov_to_v(Size::X, table, SCALAR)));
                    code.push(Step::Imm(index + 0x0808_0808_0808_0808));
                    code.push(Step::Word(vins_general(3, table, 1, SCALAR)));
                    code.push(Step::Word(
                        0x4e00_0000
                            | (table.number() << 16)
                            | (read(0).number() << 5)
                            | target().number(),
                    ));
                }
                Unary::FpNeg(double) | Unary::FpAbs(double) => {
                    let logic = if matches!(op, Unary::FpNeg(_)) {
                        Logic::Eor
                    } else {
                        Logic::Bic
                    };
                    if let Some(mask_reg) = sign_mask_reg {
                        code.push(Step::Word(vlogic(logic, true, target(), read(0), mask_reg)));
                    } else {
                        let tmp = VReg::new(28);
                        if double {
                            code.push(Step::Word(movz(Size::X, SCALAR, 0x8000, 48)));
                            code.push(Step::Word(vdup(Arr::D2, tmp, SCALAR)));
                        } else {
                            code.push(Step::Word(movz(Size::W, SCALAR, 0x8000, 16)));
                            code.push(Step::Word(vdup(Arr::S4, tmp, SCALAR)));
                        }
                        code.push(Step::Word(vlogic(logic, true, target(), read(0), tmp)));
                    }
                }
                Unary::FpToInt(double, rounding) => {
                    code.push(Step::Word(vfcvt_int_mode(
                        double,
                        rounding,
                        target(),
                        read(0),
                    )));
                }
                Unary::IntToFp32 => {
                    code.push(Step::Word(vfromint(target(), read(0))));
                }
                Unary::Int32ToFp64 => {
                    let t = target();
                    code.push(Step::Word(vsxtl_2d(t, read(0))));
                    code.push(Step::Word(vfromint_2d(t, t)));
                }
                Unary::Widen2sTo2d => {
                    code.push(Step::Word(vwiden(target(), read(0))));
                }
            },
            OpCode::Binary(op) => {
                let x = VReg::new(28);
                let y = VReg::new(29);
                let word = match op {
                    Binary::Same(op, arr) => vsame(op, arr, target(), read(0), read(1)),
                    Binary::Logic(op) => vlogic(op, true, target(), read(0), read(1)),
                    Binary::UnsignedGt(arr) => {
                        vsame(Same::Cmgt, arr, target(), read(0), read(1)) | 1 << 29
                    }
                    Binary::Unpack(op, log) => {
                        let arr = Arr::new(u32::from(log), true);
                        code.push(Step::Word(vpermute(
                            Permute::Zip1,
                            arr,
                            x,
                            read(0),
                            read(1),
                        )));
                        code.push(Step::Word(vpermute(
                            Permute::Zip2,
                            arr,
                            y,
                            read(0),
                            read(1),
                        )));
                        vpermute(op, Arr::D2, target(), x, y)
                    }
                    Binary::Pack(op, log) => {
                        let narrow = Arr::new(u32::from(log), false);
                        code.push(Step::Word(vnarrow(op, narrow, x, read(0))));
                        code.push(Step::Word(vnarrow(op, narrow, y, read(1))));
                        vpermute(Permute::Zip1, Arr::S4, target(), x, y)
                    }
                    Binary::Fp(fp, double) => {
                        if double {
                            vfloat_2d(float_op(fp), target(), read(0), read(1))
                        } else {
                            vfloat(float_op(fp), true, target(), read(0), read(1))
                        }
                    }
                };
                code.push(Step::Word(word));
            }
            OpCode::FpMulElem { double } => {
                code.push(Step::Word(vfmul_elem(
                    true,
                    double,
                    target(),
                    read(0),
                    read(1),
                    0,
                )));
            }
            OpCode::FpFma { sub, double } => {
                let t = target();
                let (ra, rb, rc) = (read(0), read(1), read(2));
                if t == ra || t == rb {
                    let tmp = VReg::new(28);
                    code.push(Step::Word(vmov(true, tmp, rc)));
                    code.push(Step::Word(vfmla(double, sub, tmp, ra, rb)));
                    code.push(Step::Word(vmov(true, t, tmp)));
                } else {
                    if t != rc {
                        code.push(Step::Word(vmov(true, t, rc)));
                    }
                    code.push(Step::Word(vfmla(double, sub, t, ra, rb)));
                }
            }
            OpCode::ReduceAdd { double } => {
                let acc = acc_reg.expect("reduction accumulator allocated");
                let term = read(0);
                let word = if double {
                    vfloat_2d(Float::Fadd, acc, acc, term)
                } else {
                    vfloat(Float::Fadd, true, acc, acc, term)
                };
                code.push(Step::Word(word));
            }
            OpCode::CheckNormal {
                double,
                strict_min_exp,
            } => {
                let src = read(0);
                let gp2 = Reg::new(17);
                if !double {
                    let (lo_imm, span_imm) = if strict_min_exp {
                        (0x0200u16, 0xfd00u16)
                    } else {
                        (0x0100u16, 0xfe00u16)
                    };
                    let (t1, t2, t3) = (VReg::new(28), VReg::new(29), VReg::new(30));
                    code.push(Step::Word(vshift(ShiftImm::Shl, Arr::S4, t1, src, 1)));
                    code.push(Step::Word(vzero(true, t2)));
                    code.push(Step::Word(vsame(Same::Cmeq, Arr::S4, t2, t1, t2)));
                    code.push(Step::Word(movz(Size::W, SCALAR, lo_imm, 16)));
                    code.push(Step::Word(vdup(Arr::S4, t3, SCALAR)));
                    code.push(Step::Word(vsame(Same::Sub, Arr::S4, t1, t1, t3)));
                    code.push(Step::Word(vlogic(Logic::Bic, true, t1, t1, t2)));
                    code.push(Step::Word(umaxv(t1, t1)));
                    code.push(Step::Word(fmov_from_v(Size::W, SCALAR, t1)));
                    code.push(Step::Word(movz(Size::W, gp2, span_imm, 16)));
                    code.push(Step::Word(cmp(Size::W, SCALAR, gp2, Shift::Lsl, 0)));
                    code.push(Step::BailCond(Cond::Hs));
                } else {
                    let (lo_exp, span_exp) = if strict_min_exp { (2, 2045) } else { (1, 2046) };
                    for lane in 0..2u32 {
                        code.push(Step::Word(vumov(3, SCALAR, src, lane)));
                        code.push(Step::Word(lsl_imm(Size::X, SCALAR, SCALAR, 1)));
                        code.push(Step::Word(lsr_imm(Size::X, gp2, SCALAR, 53)));
                        code.push(Step::Word(sub_imm(Size::W, gp2, gp2, lo_exp, false)));
                        code.push(Step::Word(cmp_imm(Size::X, SCALAR, 0, false)));
                        code.push(Step::Word(csel(Size::W, gp2, Reg::ZR, gp2, Cond::Eq)));
                        code.push(Step::Word(cmp_imm(Size::W, gp2, span_exp, false)));
                        code.push(Step::BailCond(Cond::Hs));
                    }
                }
            }
            OpCode::CheckMulUnderflow { double, div } => {
                let (res, a, b) = (read(0), read(1), read(2));
                let (t1, t2, t3) = (VReg::new(28), VReg::new(29), VReg::new(30));
                let arr = if double { Arr::D2 } else { Arr::S4 };
                code.push(Step::Word(vzero(true, t3)));
                code.push(Step::Word(vshift(ShiftImm::Shl, arr, t1, res, 1)));
                code.push(Step::Word(vsame(Same::Cmeq, arr, t1, t1, t3)));
                code.push(Step::Word(vshift(ShiftImm::Shl, arr, t2, a, 1)));
                code.push(Step::Word(vsame(Same::Cmeq, arr, t2, t2, t3)));
                code.push(Step::Word(vlogic(Logic::Bic, true, t1, t1, t2)));
                if !div {
                    code.push(Step::Word(vshift(ShiftImm::Shl, arr, t2, b, 1)));
                    code.push(Step::Word(vsame(Same::Cmeq, arr, t2, t2, t3)));
                    code.push(Step::Word(vlogic(Logic::Bic, true, t1, t1, t2)));
                }
                if double {
                    let gp2 = Reg::new(17);
                    code.push(Step::Word(vumov(3, SCALAR, t1, 0)));
                    code.push(Step::Word(vumov(3, gp2, t1, 1)));
                    code.push(Step::Word(orr(Size::X, SCALAR, SCALAR, gp2, Shift::Lsl, 0)));
                    code.push(Step::BailNonZeroX(SCALAR));
                } else {
                    code.push(Step::Word(umaxv(t1, t1)));
                    code.push(Step::Word(fmov_from_v(Size::W, SCALAR, t1)));
                    code.push(Step::BailNonZero(SCALAR));
                }
            }
            OpCode::CheckIntRange { double, rounding } => {
                let src = read(0);
                let gp2 = Reg::new(17);
                if !double {
                    let tmp = VReg::new(28);
                    code.push(Step::Word(vshift(ShiftImm::Shl, Arr::S4, tmp, src, 1)));
                    code.push(Step::Word(umaxv(tmp, tmp)));
                    code.push(Step::Word(fmov_from_v(Size::W, SCALAR, tmp)));
                    code.push(Step::Word(movz(Size::W, gp2, 0x9e00, 16)));
                    code.push(Step::Word(cmp(Size::W, SCALAR, gp2, Shift::Lsl, 0)));
                    code.push(Step::BailCond(Cond::Hs));
                } else {
                    let hi_imm = if rounding == 3 { 0x41e0 } else { 0x41df };
                    code.push(Step::Word(movz(Size::W, gp2, hi_imm, 16)));
                    for lane in 0..2u32 {
                        code.push(Step::Word(vumov(3, SCALAR, src, lane)));
                        code.push(Step::Word(ubfx(Size::X, SCALAR, SCALAR, 32, 31)));
                        code.push(Step::Word(cmp(Size::W, SCALAR, gp2, Shift::Lsl, 0)));
                        code.push(Step::BailCond(Cond::Hs));
                    }
                }
            }
            OpCode::ClassTest(test) => {
                let r = Reg::new(test);
                let tmp = VReg::new(28);
                code.push(Step::Word(vpermute(
                    Permute::Uzp1,
                    Arr::S4,
                    tmp,
                    read(0),
                    read(0),
                )));
                code.push(Step::Word(vumov(3, r, tmp, 0)));
            }
            OpCode::LaneStore(stream, lane) => code.push(Step::LaneStore(stream, lane, read(0))),
            OpCode::Publish(v, lane, ty) => code.push(Step::Publish(v, lane, ty, read(0))),
            OpCode::Update(v, keep, set) => code.push(Step::Update(v, keep, set)),
            OpCode::Debit(cost) => code.push(Step::Debit(cost)),
            OpCode::AnyStores { .. } | OpCode::Guarded | OpCode::Retain(..) => {
                unreachable!("`guarded::Stored` holds these")
            }
            OpCode::Reduce {
                param,
                bits,
                xor,
                negated,
                turn,
            } => code.push(Step::Reduce {
                param,
                bits,
                xor,
                negated,
                turn,
                from: read(0),
            }),
            OpCode::Last(param, bits) => code.push(Step::Last(param, bits, read(0))),
            OpCode::RetainLast(value, bits, ones) => code.push(Step::RetainLast {
                value,
                bits,
                from: read(0),
                mask: read(1),
                ones,
            }),
            OpCode::Charge(cost) => {
                let lanes = if self.shape.repeat() {
                    1
                } else {
                    self.shape.lanes()
                };
                code.push(Step::Debit(cost * i32::from(lanes)));
            }
            OpCode::ChargeLanes => {
                use crate::translate::lower::X5;
                let sum = VReg::new(28);
                code.extend(
                    [
                        uaddlv(self.shape.arr(), sum, read(0)),
                        fmov_from_v(Size::X, SCALAR, sum),
                        add(Size::X, X5, X5, SCALAR, Shift::Lsl, 0),
                    ]
                    .map(Step::Word),
                );
            }
            OpCode::Blend => {
                let (mask, yes, no, out) = (read(0), read(1), read(2), target());
                let word = if out == yes {
                    vlogic(Logic::Bif, true, out, no, mask)
                } else if out == no {
                    vlogic(Logic::Bit, true, out, yes, mask)
                } else {
                    if out != mask {
                        code.push(Step::Word(vmov(true, out, mask)));
                    }
                    vlogic(Logic::Bsl, true, out, yes, no)
                };
                code.push(Step::Word(word));
            }
        }
    }

    pub fn memory(&self, code: &mut Vec<Step>, memory: Memory, regs: &[VReg], extra_shift: u32) {
        let s = memory.stream;
        let write = s.write();
        let mut log = s.width.trailing_zeros();
        let emit_addr = |code: &mut Vec<Step>, transfer: Transfer| {
            if extra_shift == 0 {
                code.push(Step::Address(s, transfer));
            } else {
                let extra = if s.stride < 0 {
                    extra_shift + u32::from(self.shape.lanes() - 1)
                } else {
                    extra_shift
                };
                code.push(Step::AddressShift(s, extra, transfer));
            }
        };
        if s.stride == 0 {
            let dst = regs[0];
            let arr = self.shape.arr();
            if memory.count == 1 && u32::from(s.width) == (1u32 << arr.log2()) {
                emit_addr(code, Transfer::Host(vld1r(arr, dst, ADDRESS)));
                return;
            }
            let size = match s.width {
                1 => VMem::B,
                2 => VMem::H,
                4 => VMem::S,
                8 => VMem::D,
                16 => VMem::Q,
                _ => unreachable!(),
            };
            emit_addr(code, Transfer::One(size, dst, false));
            if s.width < 16 {
                code.push(Step::Word(vdup_lane(arr, dst, dst, 0)));
            }
            return;
        }
        // Adjacent full vectors are already packed. Use the allocated registers
        // directly, without interleaving lanes or moving through temporaries.
        if self.shape == Shape::Packed(16) && regs.len() > 1 {
            let pair = if write { stp_v } else { ldp_v };
            for (i, chunk) in regs.chunks(2).enumerate() {
                let offset = (i * 32) as i32;
                let word = if let &[a, b] = chunk {
                    pair(VSize::Q, Index::Offset, a, b, ADDRESS, offset)
                } else if write {
                    vstr(VMem::Q, chunk[0], ADDRESS, offset as u32)
                } else {
                    vldr(VMem::Q, chunk[0], ADDRESS, offset as u32)
                };
                if regs.len() == 1 {
                    emit_addr(code, Transfer::One(VMem::Q, chunk[0], write));
                } else if i == 0 {
                    emit_addr(code, Transfer::Host(word));
                } else {
                    code.push(Step::Word(word));
                }
            }
            return;
        }
        let (work, bytes) = match self.shape {
            Shape::Scalar(w) => (w.trailing_zeros(), s.width * self.shape.lanes()),
            Shape::Packed(_) => (log, 16),
            Shape::Float32 => (2, s.width * 4),
            Shape::Float64 => (if write { 3 } else { log.max(2) }, s.width * 2),
        };
        let consecutive = regs
            .iter()
            .enumerate()
            .all(|(i, r)| r.number() == regs[0].number() + i as u32);
        let temporary = work != log && (write || memory.count != 1) || !consecutive;
        let first = if temporary { VReg::new(28) } else { regs[0] };
        let transfer = |first| {
            if memory.count == 1 {
                let size = match bytes {
                    2 => VMem::H,
                    4 => VMem::S,
                    8 => VMem::D,
                    16 => VMem::Q,
                    _ => unreachable!(),
                };
                Transfer::One(size, first, write)
            } else {
                let arr = Arr::new(log, bytes == 16);
                let op = if write {
                    vst_interleaved_arr
                } else {
                    vld_interleaved
                };
                Transfer::Host(op(memory.count as u32, arr, first, ADDRESS))
            }
        };
        let instruction = transfer(first);
        if !write {
            emit_addr(code, instruction);
        }
        let elem = log;
        for (i, &target) in regs.iter().enumerate() {
            let mem = VReg::new(first.number() as u8 + i as u8);
            log = elem;
            if write {
                let mut src = target;
                for width in (log..work).rev() {
                    code.push(Step::Word(vnarrow(
                        Narrowing::Xtn,
                        Arr::new(width, false),
                        mem,
                        src,
                    )));
                    src = mem;
                }
                if src != mem {
                    code.push(Step::Word(vmov(true, mem, src)));
                }
            } else {
                let mut src = mem;
                while log < work {
                    // USHLL with shift zero, over the low half of the source.
                    let word =
                        0x2F00_A400 | ((8 << log) << 16) | (src.number() << 5) | target.number();
                    code.push(Step::Word(word));
                    src = target;
                    log += 1;
                }
                if src != target {
                    code.push(Step::Word(vmov(true, target, src)));
                }
            }
        }
        if write {
            emit_addr(code, instruction);
        }
    }
}
