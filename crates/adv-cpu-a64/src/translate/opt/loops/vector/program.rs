//! The code of a strip with its registers, and its emission. What needs a guest
//! address or a register of the scalar loop waits until the back end is there.

use super::{Address, BatchBody, BatchEmitter, Shape, Stream, Type, Value, sums};
use crate::encode::*;

pub(super) const ADDRESS: Reg = Reg::new(16);
pub(super) const SCALAR: Reg = Reg::new(16);

#[derive(Clone, Copy)]
pub(super) enum Transfer {
    /// An instruction that takes the host address in `ADDRESS`.
    Host(u32),
    /// One register, which can also take a guest address.
    One(VMem, VReg, bool),
}

impl Transfer {
    pub fn emit(self, emitter: &mut BatchEmitter<'_, '_>, addr: Address) {
        match self {
            Self::Host(word) => {
                emitter.address(addr);
                emitter.asm().emit(word);
            }
            Self::One(size, reg, write) => emitter.transfer(addr, size, reg, write),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Step {
    Word(u32),
    Address(Stream, Transfer),
    AddressShift(Stream, u32, Transfer),
    Gp(Value, VReg, Arr),
    Vector(Value, VReg),
    FpBroadcast(Value, VReg, bool, bool),
    FpScalar(Value, VReg, bool, bool),
    ReduceInit {
        acc: Value,
        dst: VReg,
        double: bool,
        max_strips: u64,
    },
    ReduceFinish {
        acc: Value,
        src: VReg,
        double: bool,
    },
    BailCond(Cond),
    BailNonZero(Reg),
    BailNonZeroX(Reg),
    Imm(u64),
    LaneStore(Stream, u32, VReg),
    Reduce {
        param: Value,
        bits: u32,
        xor: bool,
        negated: bool,
        turn: sums::Turn,
        from: VReg,
    },
    Last(Value, u32, VReg),
    Lanes(VReg, u128),
    RetainLast {
        value: Value,
        bits: u32,
        from: VReg,
        mask: VReg,
        ones: bool,
    },
    Publish(Value, u32, Type, VReg),
    Update(Value, u32, u32),
    Debit(i32),
}

pub(super) struct Program {
    pub shape: Shape,
    /// Whether the last iteration has the first lane.
    pub backwards: bool,
    pub preheader: Vec<Step>,
    pub code: Vec<Step>,
    pub unroll2: Option<Vec<Step>>,
    pub epilogue: Vec<Step>,
}

impl Program {
    pub fn lower_steps(&self, steps: &[Step], emitter: &mut BatchEmitter<'_, '_>, iteration: u32) {
        for &step in steps {
            match step {
                Step::Word(word) => emitter.asm().emit(word),
                Step::Address(stream, transfer) => {
                    let extra = if self.shape.repeat() {
                        iteration
                    } else if stream.stride < 0 {
                        u32::from(self.shape.lanes() - 1)
                    } else {
                        0
                    };
                    let addr = stream
                        .addr
                        .shifted(extra.wrapping_mul(stream.stride as u32));
                    transfer.emit(emitter, addr);
                }
                Step::AddressShift(stream, extra, transfer) => {
                    let addr = stream
                        .addr
                        .shifted(extra.wrapping_mul(stream.stride as u32));
                    transfer.emit(emitter, addr);
                }
                Step::Gp(value, dst, arr) => {
                    let source = emitter.invariant(value, SCALAR);
                    emitter.asm().emit(vdup(arr, dst, source));
                }
                Step::Vector(value, dst) => {
                    let src = emitter.vector_invariant(value, dst);
                    if self.shape == Shape::Packed(8) {
                        emitter.asm().emit(vdup_lane(Arr::D2, dst, src, 0));
                    } else if src != dst {
                        emitter.asm().emit(vmov(true, dst, src));
                    }
                }
                Step::FpBroadcast(value, dst, double, check_exact) => {
                    let src = emitter.vector_invariant(value, dst);
                    if double {
                        emitter.asm().emit(vdup_lane(Arr::D2, dst, src, 0));
                    } else if check_exact {
                        let tmp = VReg::new(28);
                        let gp2 = Reg::new(17);
                        emitter.asm().emit_all(&[
                            unary(crate::encode::Unary::Narrow, tmp, src),
                            unary(crate::encode::Unary::Widen, VReg::new(29), tmp),
                            fmov_from_v(Size::X, SCALAR, src),
                            fmov_from_v(Size::X, gp2, VReg::new(29)),
                            cmp(Size::X, SCALAR, gp2, Shift::Lsl, 0),
                        ]);
                        let bail = emitter.bail();
                        emitter.asm().b_cond(Cond::Ne, bail);
                        emitter.asm().emit(vdup_lane(Arr::S4, dst, tmp, 0));
                    } else {
                        emitter.asm().emit_all(&[
                            unary(crate::encode::Unary::Narrow, dst, src),
                            vdup_lane(Arr::S4, dst, dst, 0),
                        ]);
                    }
                }
                Step::FpScalar(value, dst, double, check_exact) => {
                    let src = emitter.vector_invariant(value, dst);
                    if double {
                        if src != dst {
                            emitter.asm().emit(fmov_d(dst, src));
                        }
                    } else if check_exact {
                        let tmp = VReg::new(28);
                        let gp2 = Reg::new(17);
                        emitter.asm().emit_all(&[
                            unary(crate::encode::Unary::Narrow, tmp, src),
                            unary(crate::encode::Unary::Widen, VReg::new(29), tmp),
                            fmov_from_v(Size::X, SCALAR, src),
                            fmov_from_v(Size::X, gp2, VReg::new(29)),
                            cmp(Size::X, SCALAR, gp2, Shift::Lsl, 0),
                        ]);
                        let bail = emitter.bail();
                        emitter.asm().b_cond(Cond::Ne, bail);
                        emitter.asm().emit(vmov(false, dst, tmp));
                    } else {
                        emitter
                            .asm()
                            .emit(unary(crate::encode::Unary::Narrow, dst, src));
                    }
                }
                Step::ReduceInit {
                    acc,
                    dst,
                    double,
                    max_strips,
                } => {
                    emitter.bail_if_strips_exceed(max_strips);
                    let src = emitter.vector_invariant(acc, VReg::new(29));
                    let tmp = VReg::new(28);
                    let gp2 = Reg::new(17);
                    let bail = emitter.bail();
                    // Verify initial accumulator is a finite exact integer within half
                    // the exact integer range (`2^52` for f64, `2^23` for f32).
                    let half_limit = if double {
                        ((1u64 << 52) as f64).to_bits()
                    } else {
                        ((1u64 << 23) as f64).to_bits()
                    };
                    emitter.asm().emit_all(&[
                        unary(crate::encode::Unary::Frintz, tmp, src),
                        fcmp(tmp, src),
                    ]);
                    emitter.asm().b_cond(Cond::Ne, bail);
                    emitter.asm().emit_all(&[
                        fmov_from_v(Size::X, SCALAR, src),
                        and_imm(Size::X, SCALAR, SCALAR, i64::MAX as u64),
                    ]);
                    emitter.immediate(gp2, half_limit);
                    emitter.asm().emit(cmp(Size::X, SCALAR, gp2, Shift::Lsl, 0));
                    emitter.asm().b_cond(Cond::Hi, bail);
                    // Put `init` in lane 0 and `+0.0` in upper lanes (`fmov_d` / `fcvt s, d`
                    // both zero upper bits).
                    if double {
                        emitter.asm().emit(fmov_d(dst, src));
                    } else {
                        emitter
                            .asm()
                            .emit(unary(crate::encode::Unary::Narrow, dst, src));
                    }
                }
                Step::ReduceFinish { acc, src, double } => {
                    let tmp = VReg::new(28);
                    if double {
                        emitter.asm().emit(sfaddp(true, tmp, src));
                    } else {
                        emitter.asm().emit_all(&[
                            vfaddp(false, tmp, src, src),
                            sfaddp(false, tmp, tmp),
                            unary(crate::encode::Unary::Widen, tmp, tmp),
                        ]);
                    }
                    emitter.write_f64(acc, tmp);
                }
                Step::BailCond(cond) => {
                    let bail = emitter.bail();
                    emitter.asm().b_cond(cond, bail);
                }
                Step::BailNonZero(reg) => {
                    let bail = emitter.bail();
                    emitter.asm().cbz(Size::W, true, reg, bail);
                }
                Step::BailNonZeroX(reg) => {
                    let bail = emitter.bail();
                    emitter.asm().cbz(Size::X, true, reg, bail);
                }
                Step::Imm(bits) => emitter.immediate(SCALAR, bits),
                Step::LaneStore(stream, lane, value) => {
                    emitter.address(stream.addr.shifted(lane.wrapping_mul(stream.stride as u32)));
                    let physical = lane ^ u32::from(stream.stride < 0);
                    let data = Reg::new(17);
                    emitter.asm().emit(vumov(3, data, value, physical));
                    emitter.asm().emit(str(Size::X, data, ADDRESS, 0));
                }
                Step::Publish(value, lane, ty, from) => emitter.publish(value, lane, ty, from),
                Step::Update(value, keep, set) => emitter.update(value, keep, set),
                Step::Debit(cost) => emitter.debit(cost),
                Step::Reduce {
                    param,
                    bits,
                    xor,
                    negated,
                    turn,
                    from,
                } => {
                    let arr = self.shape.arr();
                    turn.emit(emitter, param, bits);
                    if xor {
                        emitter.reduce_xor(param, bits, from, arr);
                    } else {
                        emitter.reduce_sum(param, bits, from, arr, negated);
                    }
                }
                Step::Lanes(dst, all) => emitter.vector_constant(dst, all),
                Step::Last(param, bits, from) => {
                    let last = if self.backwards {
                        0
                    } else {
                        u32::from(self.shape.lanes()) - 1
                    };
                    emitter.retain(param, bits, (from, self.shape.arr().log2(), last));
                }
                Step::RetainLast {
                    value,
                    bits,
                    from,
                    mask,
                    ones,
                } => {
                    let lane = (self.shape.arr().log2(), self.backwards);
                    emitter.retain_last(value, bits, (from, mask, ones), lane);
                }
            }
        }
    }
}

impl BatchBody for Program {
    fn priced(&self) -> bool {
        let writes = |step: &Step| {
            matches!(
                step,
                Step::RetainLast { .. } | Step::Reduce { .. } | Step::Last(..)
            )
        };
        self.code.iter().any(writes)
    }

    fn is_float(&self) -> bool {
        self.shape.is_float()
    }

    fn lower_preheader(&self, emitter: &mut BatchEmitter<'_, '_>) {
        self.lower_steps(&self.preheader, emitter, 0);
    }

    fn lower(&self, emitter: &mut BatchEmitter<'_, '_>) {
        for iteration in 0..=u32::from(self.shape.repeat()) {
            self.lower_steps(&self.code, emitter, iteration);
        }
    }

    fn has_unroll2(&self) -> bool {
        self.unroll2.is_some()
    }

    fn lower_unroll2(&self, emitter: &mut BatchEmitter<'_, '_>) {
        if let Some(steps) = &self.unroll2 {
            self.lower_steps(steps, emitter, 0);
        }
    }

    fn lower_epilogue(&self, emitter: &mut BatchEmitter<'_, '_>) {
        self.lower_steps(&self.epilogue, emitter, 0);
    }
}
