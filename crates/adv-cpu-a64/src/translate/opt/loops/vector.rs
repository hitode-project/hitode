//! Replace the integer or floating-point data path of a loop with a vector of
//! guest iterations. Compute only the low bits that stores or sums observe.
//! `sums` has what depends on earlier iterations, and `dot` the loops that only
//! read. The original scalar iteration
//! following the batch region establishes the architectural state. A strip
//! leaves exact only the registers that some iterations do not set, and those
//! that add up a value from each.

use super::{
    Access, Address, BatchBody, BatchEmitter, Block, Cc, Defs, End, FlagKind, FmaOp, FpOp, FpUnary,
    Func, IntOp, IntUnary, Loop, LoopKernel, Op, Plan, SINGLE_A, SINGLE_B, SINGLE_C, SINGLE_EXACT,
    SINGLE_RESULT, Stream, Target, Type, Value, VecOp, VecUnary,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use crate::encode::*;

mod conditional;
mod dot;
mod flow;
mod guarded;
mod sums;
use conditional::Path as ClassPath;
use flow::{Cost, Paths, Tree};

/// The iterations that a case of a strip replaces.
pub(in crate::translate::opt) enum Work {
    Paths([ClassPath; 2]),
    /// How many iterations avoid `BatchBody::through` and how many do not.
    Stores([u32; 2]),
}

pub(in crate::translate::opt) struct Vector;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Scalar(u8),
    Packed(u8),
    /// 4-wide binary32 independent floating-point vector strip (`A64-TR-9`).
    Float32,
    /// 2-wide binary64 independent floating-point vector strip (`A64-TR-9`).
    Float64,
}

impl Shape {
    fn lanes(self) -> u8 {
        match self {
            Self::Scalar(width) => 16 / width,
            Self::Packed(_) | Self::Float64 => 2,
            Self::Float32 => 4,
        }
    }

    fn arr(self) -> Arr {
        match self {
            Self::Scalar(width) => Arr::new(width.trailing_zeros(), true),
            Self::Packed(_) | Self::Float64 => Arr::D2,
            Self::Float32 => Arr::S4,
        }
    }

    fn integers(self) -> Arr {
        if self == Self::Packed(8) {
            Arr::S4
        } else {
            self.arr()
        }
    }

    fn is_float(self) -> bool {
        matches!(self, Self::Float32 | Self::Float64)
    }

    fn repeat(self) -> bool {
        self == Self::Packed(16)
    }
}

fn single_proved(proved: u8) -> bool {
    const REQ: u8 = SINGLE_A | SINGLE_B | SINGLE_RESULT;
    proved & SINGLE_EXACT != 0 || proved & REQ == REQ
}

fn single_fma_proved(proved: u8) -> bool {
    const REQ: u8 = SINGLE_A | SINGLE_B | SINGLE_C | SINGLE_RESULT;
    proved & SINGLE_EXACT != 0 || proved & REQ == REQ
}

fn float_op(op: FpOp) -> Float {
    match op {
        FpOp::Add => Float::Fadd,
        FpOp::Sub => Float::Fsub,
        FpOp::Mul => Float::Fmul,
        FpOp::Div => Float::Fdiv,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unary {
    Not,
    Shift(ShiftImm, Arr, u32),
    Narrow(Narrowing, Arr),
    FpNeg(bool),
    FpAbs(bool),
    FpToInt(bool, u8),
    IntToFp32,
    Int32ToFp64,
    Widen2sTo2d,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Binary {
    Same(Same, Arr),
    Logic(Logic),
    UnsignedGt(Arr),
    Table,
    Permute(Permute, Arr),
    Fp(FpOp, bool),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Memory {
    stream: Stream,
    count: usize,
}

#[derive(PartialEq, Eq)]
enum OpCode {
    Load(Memory),
    Store(Memory),
    Broadcast(Value),
    /// What a register that changes holds before the strip.
    Current(Value),
    /// The bytes of a vector.
    Lanes(u128),
    /// This many bytes over and over, where the read of this iteration is.
    Before(Stream, u32, u32),
    /// The bytes of one vector that another selects.
    Select,
    /// The last bytes of one vector, then the first of another.
    Slide(u32),
    BroadcastExactF32(Value),
    ScalarInvariant(Value, bool),
    ScalarConstant(u64),
    Constant(u128),
    Unary(Unary),
    Binary(Binary),
    FpMulElem {
        double: bool,
    },
    FpFma {
        sub: bool,
        double: bool,
    },
    ReduceAdd {
        double: bool,
    },
    CheckNormal {
        double: bool,
        strict_min_exp: bool,
    },
    CheckMulUnderflow {
        double: bool,
        div: bool,
    },
    CheckIntRange {
        double: bool,
        rounding: u8,
    },
    Blend,
    /// What every lane retires.
    Charge(i32),
    /// The sum of what each lane retires.
    ChargeLanes,
    ClassTest(u8),
    LaneStore(Stream, u32),
    /// The rest runs only if a lane stores: those of ones in a mask, or the
    /// others.
    AnyStores {
        ones: bool,
    },
    /// The store of a value in the lanes that store.
    Guarded,
    /// The low bits of a register from the last lane that stores.
    Retain(Value, u32),
    /// The low bits of a register from the last lane of ones in a mask, or
    /// of zeros.
    RetainLast(Value, u32, bool),
    /// Combines all lanes with the low bits of a register.
    Reduce {
        param: Value,
        bits: u32,
        xor: bool,
        negated: bool,
        turn: sums::Turn,
    },
    /// Sets the low bits of a register to the lane of the last iteration.
    Last(Value, u32),
    Publish(Value, u32, Type),
    Update(Value, u32, u32),
    Debit(i32),
}

struct Inst {
    op: OpCode,
    inputs: Vec<usize>,
    outputs: Vec<usize>,
}

#[derive(Clone, Copy)]
enum Transfer {
    /// An instruction that takes the host address in `ADDRESS`.
    Host(u32),
    /// One register, which can also take a guest address.
    One(VMem, VReg, bool),
}

impl Transfer {
    fn emit(self, emitter: &mut BatchEmitter<'_, '_>, addr: Address) {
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
enum Step {
    Word(u32),
    Address(Stream, Transfer),
    Cursor(Address, Reg),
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
    ClassTest(Reg, VReg),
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

const ADDRESS: Reg = Reg::new(16);
const SCALAR: Reg = Reg::new(16);

struct AllocatedCode {
    preheader: Vec<Step>,
    body: Vec<Step>,
    unroll2: Option<Vec<Step>>,
    epilogue: Vec<Step>,
    stored: Option<guarded::Stored>,
}

struct Program {
    shape: Shape,
    /// Whether the last iteration has the first lane.
    backwards: bool,
    preheader: Vec<Step>,
    code: Vec<Step>,
    unroll2: Option<Vec<Step>>,
    epilogue: Vec<Step>,
}

impl Program {
    fn lower_steps(&self, steps: &[Step], emitter: &mut BatchEmitter<'_, '_>, iteration: u32) {
        for &step in steps {
            match step {
                Step::Word(word) => emitter.asm().emit(word),
                Step::Cursor(addr, reg) => emitter.address_in(reg, addr),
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
                Step::ClassTest(dst, mask) => {
                    let tmp = VReg::new(28);
                    emitter.asm().emit_all(&[
                        vpermute(Permute::Uzp1, Arr::S4, tmp, mask, mask),
                        vumov(3, dst, tmp, 0),
                    ]);
                }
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

    fn advances_pointers(&self) -> bool {
        self.preheader.iter().any(|s| matches!(s, Step::Cursor(..)))
            && self
                .code
                .iter()
                .all(|s| matches!(s, Step::Word(_) | Step::Debit(_)))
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

impl LoopKernel for Vector {
    fn recognize(&self, func: &Func, loop_: &Loop) -> Option<Plan> {
        let defs = Defs::new(func);
        if loop_.trip.again == Cc::e {
            return None;
        }
        let groups = loop_.groups();
        let has_write = loop_.streams.iter().any(|s| s.write());
        if has_write
            && loop_.streams.iter().any(|s| s.write() && s.width == 8)
            && let Some(plan) = conditional::recognize(func, loop_, &defs, &groups)
        {
            return Some(plan);
        }
        let fits = |group: &[(usize, Stream)]| {
            // Full vectors use the twelve allocator slots directly. Narrower
            // columns need an interleaved transfer, which takes at most four.
            let limit = if group[0].1.width == 16 { 12 } else { 4 };
            group.len() <= limit
        };
        let whole = |group: &[(usize, Stream)]| {
            let s = group[0].1;
            s.stride == 0 || s.stride.unsigned_abs() == group.len() as u32 * u32::from(s.width)
        };
        if !groups
            .iter()
            .all(|group| whole(group) && (!has_write || fits(group)))
        {
            return None;
        }
        let paths = Paths::new(func, loop_)?;
        if paths.guard.is_some() && !func.resident {
            return None;
        }
        let values = Values::new(func, loop_, &defs, &paths, &groups)?;
        if !has_write
            && values.reduction.is_none()
            && values.sums.is_empty()
            && values.retained.is_empty()
        {
            return None;
        }
        let has_fp = values.reduction.is_some()
            || loop_.blocks.iter().any(|&b| {
                func.blocks[b.0 as usize].insts.iter().any(|&(r, op)| {
                    r.is_some_and(|v| func.ty(v) == Type::F64)
                        || matches!(op, Op::X87Store { .. } | Op::X87Load { .. })
                })
            });
        if !has_fp && let Some(plan) = dot::recognize(&values, &paths, &groups) {
            return Some(plan);
        }
        if !groups.iter().all(|group| fits(group)) {
            return None;
        }
        let width = loop_.streams.iter().map(|s| s.width).max()?;
        let shapes = if has_fp {
            if paths.branches
                || loop_
                    .streams
                    .iter()
                    .any(|s| s.write() && !matches!(s.width, 4 | 8))
            {
                return None;
            }
            if let Some(red) = values.reduction {
                if red.single {
                    vec![Shape::Float32]
                } else {
                    vec![Shape::Float64]
                }
            } else {
                vec![Shape::Float32, Shape::Float64]
            }
        } else if width >= 8 {
            if paths.branches
                || !matches!(width, 8 | 16)
                || groups
                    .iter()
                    .any(|g| g[0].1.stride != 0 && g[0].1.width != width)
            {
                return None;
            }
            vec![Shape::Packed(width)]
        } else {
            vec![Shape::Scalar(1), Shape::Scalar(2), Shape::Scalar(4)]
        };
        for shape in shapes {
            if matches!(shape, Shape::Scalar(w) if w < width) {
                continue;
            }
            if !values.echoes.is_empty() && shape != Shape::Scalar(width) {
                break;
            }
            let mut builder = Builder::new(&values, shape);
            if let Some(allocated) = builder.build(&groups) {
                let mut inputs: Vec<Value> = builder
                    .insts
                    .iter()
                    .filter_map(|i| match i.op {
                        OpCode::Broadcast(v)
                        | OpCode::Current(v)
                        | OpCode::BroadcastExactF32(v)
                        | OpCode::ScalarInvariant(v, _) => Some(v),
                        _ => None,
                    })
                    .collect();
                if let Some(red) = values.reduction {
                    inputs.push(red.param);
                }
                let program = Program {
                    shape,
                    backwards: values.backwards(),
                    preheader: allocated.preheader,
                    code: allocated.body,
                    unroll2: allocated.unroll2,
                    epilogue: allocated.epilogue,
                };
                let exclusive = paths.guard.as_ref().map(|guard| guard.stream);
                let echoes = values.echoes.values().map(|echo| echo.groups).collect();
                let body: Box<dyn BatchBody> = match (allocated.stored, paths.guard) {
                    (Some(stored), Some(guard)) => Box::new(guarded::Body {
                        program,
                        guard,
                        stored,
                    }),
                    _ => Box::new(program),
                };
                return Some(Plan {
                    name: "V",
                    lanes: shape.lanes(),
                    inputs,
                    arm_pairs: false,
                    exclusive,
                    echoes,
                    body,
                });
            }
        }
        None
    }
}

/// Statically proved exact-integer floating-point reduction (`acc += term`)
/// eligible for bit-exact vector reassociation.
#[derive(Clone, Copy)]
struct FpReduction {
    param: Value,
    next: Value,
    term: Value,
    single: bool,
    max_term: u128,
}

/// The original scalar iteration can reconstitute an overwritten value if
/// none of its new bits depends on bits changed by earlier iterations.
struct Values<'a> {
    func: &'a Func,
    defs: &'a Defs,
    loop_: &'a Loop,
    paths: &'a Paths,
    stable: BTreeMap<Value, u32>,
    /// Registers that some iterations leave alone, with what each iteration
    /// leaves in them. A strip leaves them exact.
    retained: BTreeMap<Value, Tree<Value>>,
    /// Registers that add up a value from each iteration, left exact too.
    sums: BTreeMap<Value, sums::Sum>,
    /// What an iteration makes of such a register, with the register.
    totals: BTreeMap<Value, Value>,
    /// Reads of what earlier iterations of the strip store.
    echoes: BTreeMap<Value, sums::Echo>,
    reduction: Option<FpReduction>,
    known: Known,
}

/// How many pairs of a value and a mask a loop may take to vectorize.
const MASKED: usize = 1024;

/// What `Values` has found. Definitions share operands, so a walk without
/// this could visit one many times.
#[derive(Default)]
struct Known {
    may_set: RefCell<BTreeMap<Value, u32>>,
    unchanged: RefCell<BTreeMap<(Value, Value), u32>>,
    independent: RefCell<BTreeMap<(Value, u32), bool>>,
}

fn remember<K: Ord + Copy, T: Copy>(
    known: &RefCell<BTreeMap<K, T>>,
    key: K,
    find: impl FnOnce() -> T,
) -> T {
    if let Some(&found) = known.borrow().get(&key) {
        return found;
    }
    let found = find();
    known.borrow_mut().insert(key, found);
    found
}

impl<'a> Values<'a> {
    fn new(
        func: &'a Func,
        loop_: &'a Loop,
        defs: &'a Defs,
        paths: &'a Paths,
        groups: &[Vec<(usize, Stream)>],
    ) -> Option<Self> {
        let mut values = Self {
            func,
            defs,
            loop_,
            paths,
            stable: BTreeMap::new(),
            retained: BTreeMap::new(),
            sums: BTreeMap::new(),
            totals: BTreeMap::new(),
            echoes: BTreeMap::new(),
            reduction: None,
            known: Known::default(),
        };
        let mut exact_int_facts: Option<Vec<Option<(u128, bool)>>> = None;
        for &(p, a) in &loop_.carried {
            let mask = if p == a {
                u32::MAX
            } else if func.ty(p) == Type::F64 {
                // Count loop-body uses of `p`. A loop-carried F64 with zero
                // loop-body uses (e.g. a saved C1 operand for the exit record)
                // has no loop-carried data dependence and is refreshed by the
                // scalar tail iteration before loop exit.
                let mut body_uses = 0usize;
                for &b in &loop_.blocks {
                    for &(_, op) in &func.blocks[b.0 as usize].insts {
                        for u in op.uses() {
                            if u == p {
                                body_uses += 1;
                            }
                        }
                    }
                }
                if body_uses == 0 {
                    continue;
                }
                // Only admit a single loop-carried FP addition whose term is
                // statically proved to be a non-negative-zero exact integer;
                // general floating-point reductions are NEVER reassociated.
                if values.reduction.is_some() || body_uses != 1 {
                    return None;
                }
                let (term, single) = match defs.op(a)? {
                    Op::Fp(FpOp::Add, lhs, rhs, _) if lhs == p && rhs != p => (rhs, false),
                    Op::Fp(FpOp::Add, lhs, rhs, _) if rhs == p && lhs != p => (lhs, false),
                    Op::X87Single(FpOp::Add, lhs, rhs, _) if lhs == p && rhs != p => (rhs, true),
                    Op::X87Single(FpOp::Add, lhs, rhs, _) if rhs == p && lhs != p => (lhs, true),
                    _ => return None,
                };
                let facts = exact_int_facts.get_or_insert_with(|| {
                    crate::translate::opt::front::passes::exact_integer_facts(func)
                });
                let (max_term, f32_exact) = (*facts.get(term.0 as usize)?)?;
                if max_term == 0 {
                    return None;
                }
                if single && (!f32_exact || max_term > (1u128 << 20)) {
                    return None;
                }
                if !single && max_term > (1u128 << 48) {
                    return None;
                }
                values.reduction = Some(FpReduction {
                    param: p,
                    next: a,
                    term,
                    single,
                    max_term,
                });
                continue;
            } else if loop_.ivs.iter().any(|iv| iv.base == p) {
                continue;
            } else {
                let mask = values.unchanged(p, a);
                if let Some(sum) = values.sum(p, a).filter(|_| func.resident) {
                    values.totals.extend(sum.totals.iter().map(|&v| (v, p)));
                    values.sums.insert(p, sum);
                } else if mask != u32::MAX && func.ty(p) == Type::I32 && values.passes(p, a) {
                    if !func.resident {
                        return None;
                    }
                    let left = values.expand(p, a, &Cell::new(256))?;
                    values.retained.insert(p, left);
                }
                mask
            };
            values.stable.insert(p, mask);
        }

        for &b in &loop_.blocks {
            let data = &func.blocks[b.0 as usize];
            if data.pcs.iter().any(|pc| func.calls.contains(pc)) {
                return None;
            }
            for &(_, op) in &data.insts {
                let allowed = match op {
                    Op::Int(IntOp::Shl | IntOp::Shr | IntOp::Sar | IntOp::Ror, _, b) => {
                        defs.constant(b).is_some()
                    }
                    Op::Int(
                        IntOp::Add | IntOp::Sub | IntOp::And | IntOp::Or | IntOp::Xor | IntOp::Mul,
                        ..,
                    )
                    | Op::IntUnary(
                        IntUnary::Not
                        | IntUnary::ZeroExtend8
                        | IntUnary::ZeroExtend16
                        | IntUnary::SignExtend8
                        | IntUnary::SignExtend16,
                        _,
                    )
                    | Op::Flags {
                        kind:
                            FlagKind::Add
                            | FlagKind::AddCarry
                            | FlagKind::Sub
                            | FlagKind::SubBorrow
                            | FlagKind::Increment
                            | FlagKind::Decrement
                            | FlagKind::Logic
                            | FlagKind::Shl
                            | FlagKind::Shr
                            | FlagKind::Sar
                            | FlagKind::Rol
                            | FlagKind::Ror
                            | FlagKind::MulSigned,
                        ..
                    }
                    | Op::Load { .. }
                    | Op::Store { .. }
                    | Op::PageCross { .. }
                    | Op::Aligned { .. }
                    | Op::FrameDisjoint { .. }
                    | Op::Validate
                    | Op::FpValidate { .. }
                    | Op::Constant(..)
                    | Op::Test { .. }
                    | Op::Select { .. }
                    | Op::X87Load { .. }
                    | Op::X87Single(..)
                    | Op::Fp(..)
                    | Op::Fma {
                        op: FmaOp::Add | FmaOp::RevSub,
                        ..
                    }
                    | Op::FpUnary(FpUnary::Neg | FpUnary::Abs, _)
                    | Op::FromInt(_)
                    | Op::X87Store { .. }
                    | Op::X87StoreC1 { .. } => true,
                    Op::Bits { to, value } => to != Type::F64 && func.ty(value) != Type::F64,
                    Op::Vec(op, ..) => {
                        packed_binary(op, false).is_some() || packed_binary(op, true).is_some()
                    }
                    Op::VecUnary(VecUnary::Low64 | VecUnary::ShiftImm(_, 0..=2, _, _), _) => true,
                    _ => false,
                };
                if !allowed {
                    return None;
                }
            }
        }
        let End::Branch { taken, fall, .. } = &func.blocks[loop_.latch.0 as usize].end else {
            unreachable!()
        };
        let exit = if loop_.latch_taken { fall } else { taken };
        let mut observed = loop_.carried.iter().map(|&(_, a)| a).collect::<Vec<_>>();
        observed.extend(
            loop_
                .flag_carried
                .iter()
                .filter_map(|&(p, a)| (p != a).then_some(a)),
        );
        // The latch's fall path may be a direct record or the remainder of
        // the form. Every edge argument on that path is a scalar result.
        observed.extend(&exit.args);
        let mut pending = vec![exit.block];
        let mut seen = vec![false; func.blocks.len()];
        while let Some(b) = pending.pop() {
            let i = b.0 as usize;
            if loop_.blocks.contains(&b) || std::mem::replace(&mut seen[i], true) {
                continue;
            }
            let data = &func.blocks[i];
            for (_, op) in &data.insts {
                observed.extend(op.uses());
            }
            if let Some(head) = data.head {
                observed.extend(func.records[head.record.0 as usize].uses());
            }
            match data.end {
                End::Exit(id) => observed.extend(func.records[id.0 as usize].uses()),
                End::Branch { cond, .. } => observed.push(cond),
                _ => {}
            }
            for edge in data.end.targets() {
                observed.extend(&edge.args);
                pending.push(edge.block);
            }
        }
        for v in observed {
            if let Some(red) = values.reduction
                && (v == red.next || v == red.param)
            {
                if !values.independent(red.term, u32::MAX) {
                    return None;
                }
                continue;
            }
            if !values.independent(v, u32::MAX) {
                return None;
            }
        }
        if loop_.streams.iter().any(|s| s.write()) {
            values.find_echoes(groups);
        }
        Some(values)
    }

    /// Whether some lanes choose `p` for `v`.
    fn passes(&self, p: Value, v: Value) -> bool {
        let mut seen = BTreeSet::new();
        let mut next = vec![v];
        while let Some(v) = next.pop() {
            if v == p {
                return true;
            }
            if seen.insert(v)
                && let Some(tree) = self.paths.selects.get(&v)
            {
                next.extend(tree.leaves());
            }
        }
        false
    }

    /// The value `v` as a choice between `p` and other values, if that takes
    /// no more than `budget` steps.
    fn expand(&self, p: Value, v: Value, budget: &Cell<u32>) -> Option<Tree<Value>> {
        budget.set(budget.get().checked_sub(1)?);
        if v == p || !self.passes(p, v) {
            return Some(Tree::Leaf(v));
        }
        self.paths.selects[&v].graft(&|&v| self.expand(p, v, budget))
    }

    /// The bits of `p` that `a` always has.
    fn unchanged(&self, p: Value, a: Value) -> u32 {
        remember(&self.known.unchanged, (p, a), || self.find_unchanged(p, a))
    }

    fn find_unchanged(&self, p: Value, a: Value) -> u32 {
        if p == a {
            return u32::MAX;
        }
        if let Some(tree) = self.paths.selects.get(&a) {
            return tree.fold(&|&v| self.unchanged(p, v), &|a, b| a & b);
        }
        let Some(Op::Int(IntOp::Or, l, r)) = self.defs.op(a) else {
            return 0;
        };
        for (old, fresh) in [(l, r), (r, l)] {
            if let Some(Op::Int(IntOp::And, x, mask)) = self.defs.op(old)
                && let Some(mask) = self.defs.constant(mask)
            {
                let retained = self.unchanged(p, x) & mask as u32 & !self.may_set(fresh);
                if retained != 0 {
                    return retained;
                }
            }
        }
        self.defs
            .constant(r)
            .map_or(0, |set| self.unchanged(p, l) & !(set as u32))
    }

    /// The bits of `v` that can be ones, and any below them.
    fn may_set(&self, v: Value) -> u32 {
        remember(&self.known.may_set, v, || self.find_may_set(v))
    }

    fn find_may_set(&self, v: Value) -> u32 {
        if let Some(tree) = self.paths.selects.get(&v) {
            return tree.fold(&|&v| self.may_set(v), &|a, b| a | b);
        }
        match self.defs.op(v) {
            Some(Op::Constant(_, n)) => n as u32,
            Some(Op::Load { width: 1, .. } | Op::IntUnary(IntUnary::ZeroExtend8, _)) => 255,
            Some(Op::Load { width: 2, .. } | Op::IntUnary(IntUnary::ZeroExtend16, _)) => 65535,
            Some(Op::Int(IntOp::And, a, b)) => self.may_set(a) & self.may_set(b),
            Some(Op::Int(IntOp::Or | IntOp::Xor, a, b)) => self.may_set(a) | self.may_set(b),
            Some(Op::Int(op @ (IntOp::Add | IntOp::Mul), a, b)) => {
                let (a, b) = (self.may_set(a), self.may_set(b));
                let most = if op == IntOp::Add {
                    a.checked_add(b)
                } else {
                    a.checked_mul(b)
                };
                most.map_or(u32::MAX, |n| u32::MAX.unbounded_shr(n.leading_zeros()))
            }
            Some(Op::Int(op @ (IntOp::Shl | IntOp::Shr), a, b)) => {
                self.defs.constant(b).map_or(u32::MAX, |n| {
                    if op == IntOp::Shl {
                        self.may_set(a).wrapping_shl(n as u32)
                    } else {
                        self.may_set(a).wrapping_shr(n as u32)
                    }
                })
            }
            _ => u32::MAX,
        }
    }

    fn independent(&self, v: Value, bits: u32) -> bool {
        if self.known.independent.borrow().len() > MASKED {
            return false;
        }
        let find = || self.find_independent(v, bits);
        remember(&self.known.independent, (v, bits), find)
    }

    fn find_independent(&self, v: Value, bits: u32) -> bool {
        if bits == 0
            || self.defs.invariant(&self.loop_.blocks, v)
            || self.retained.contains_key(&v)
            || self.sums.contains_key(&v)
        {
            return true;
        }
        if let Some(&stable) = self.stable.get(&v) {
            return bits & !stable == 0;
        }
        if self.loop_.ivs.iter().any(|iv| iv.base == v) {
            return true;
        }
        if let Some(tree) = self.paths.selects.get(&v) {
            return tree.all(&|&v| self.independent(v, bits), &|cond| {
                self.independent(cond, u32::MAX)
            });
        }
        match self.defs.op(v) {
            Some(Op::Load { .. }) => true,
            Some(Op::Int(IntOp::And, a, b)) => {
                self.independent(a, bits & self.may_set(b))
                    && self.independent(b, bits & self.may_set(a))
            }
            Some(Op::Int(IntOp::Xor, a, b)) => {
                self.independent(a, bits) && self.independent(b, bits)
            }
            Some(Op::Int(IntOp::Or, a, b)) => {
                // The scalar tail sets constant bits regardless of skipped iterations.
                let set = self.defs.constant(b).unwrap_or(0) as u32;
                self.independent(a, bits & !set) && self.independent(b, bits)
            }
            Some(Op::Int(IntOp::Shl, a, b)) if self.defs.constant(b).is_some() => {
                self.independent(a, bits >> (self.defs.constant(b).unwrap() as u32 & 31))
            }
            Some(Op::Int(IntOp::Shr | IntOp::Sar, a, b)) if self.defs.constant(b).is_some() => {
                let n = self.defs.constant(b).unwrap() as u32 & 31;
                let high = if matches!(self.defs.op(v), Some(Op::Int(IntOp::Sar, ..)))
                    && bits.leading_zeros() < n
                {
                    1 << 31
                } else {
                    0
                };
                self.independent(a, (bits << n) | high)
            }
            Some(Op::IntUnary(IntUnary::ZeroExtend8 | IntUnary::SignExtend8, a)) => {
                self.independent(a, bits & 255 | (u32::from(bits > 255) * 128))
            }
            Some(Op::IntUnary(IntUnary::ZeroExtend16 | IntUnary::SignExtend16, a)) => {
                self.independent(a, bits & 65535 | (u32::from(bits > 65535) * 32768))
            }
            Some(op) => op.uses().all(|v| self.independent(v, u32::MAX)),
            None => false,
        }
    }
}

/// The lanes where something holds.
#[derive(Clone, Copy, PartialEq)]
enum Mask {
    None,
    All,
    /// Those of ones in a register, or of zeros.
    Ones(usize),
    Zeros(usize),
}

impl Mask {
    /// The register, and whether its ones are the lanes.
    fn register(self) -> Option<(usize, bool)> {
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

struct Comparison {
    operands: Option<(Value, Value)>,
    op: Binary,
    left: usize,
    right: usize,
    inverted: bool,
}

struct Builder<'a> {
    values: &'a Values<'a>,
    shape: Shape,
    mapped: BTreeMap<(Value, u32), usize>,
    checked: BTreeSet<usize>,
    insts: Vec<Inst>,
    memory_order: bool,
    cursors: Vec<Stream>,
    next: usize,
    bindings: BTreeMap<Value, Value>,
    conditions: BTreeMap<Value, Mask>,
    masks: BTreeMap<(u32, usize, usize), usize>,
    /// What each iteration adds to a register, and the register after it.
    /// Nothing while that is being found.
    totals: BTreeMap<Value, Option<sums::Running>>,
}

impl<'a> Builder<'a> {
    fn new(values: &'a Values<'a>, shape: Shape) -> Self {
        Self {
            values,
            shape,
            mapped: BTreeMap::new(),
            checked: BTreeSet::new(),
            insts: Vec::new(),
            memory_order: false,
            cursors: Vec::new(),
            next: 0,
            bindings: BTreeMap::new(),
            conditions: BTreeMap::new(),
            masks: BTreeMap::new(),
            totals: BTreeMap::new(),
        }
    }

    /// Starts expressions over with other values for block parameters.
    fn bind(&mut self, bindings: &BTreeMap<Value, Value>, mapped: &BTreeMap<(Value, u32), usize>) {
        // Consecutive tests on the same edge bindings see the same SSA
        // values, including any expressions already reduced to lane masks.
        if self.bindings == *bindings {
            return;
        }
        self.bindings.clone_from(bindings);
        self.mapped.clone_from(mapped);
        self.conditions.clear();
    }

    fn resolve(&self, value: Value) -> Value {
        self.bindings.get(&value).copied().unwrap_or(value)
    }

    fn read_inputs(&mut self, groups: &[Vec<(usize, Stream)>]) -> Option<()> {
        for group in groups {
            let stream = group[0].1;
            if stream.write()
                || self.values.echoes(group)
                || self.shape == Shape::Packed(8)
                    && group
                        .iter()
                        .all(|&(_, s)| self.values.loop_.covering_read(s).is_some())
            {
                continue;
            }
            self.memory_shape(stream, group.len())?;
            let memory = Memory {
                stream,
                count: group.len(),
            };
            let range = self.next..self.next + memory.count;
            self.next = range.end;
            for (&(_, s), id) in group.iter().zip(range.clone()) {
                let Access::Load(v) = s.access else {
                    unreachable!()
                };
                self.mapped.insert((v, u32::MAX), id);
            }
            self.insts.push(Inst {
                op: OpCode::Load(memory),
                inputs: vec![],
                outputs: range.collect(),
            });
        }
        Some(())
    }

    fn build(&mut self, groups: &[Vec<(usize, Stream)>]) -> Option<AllocatedCode> {
        self.read_inputs(groups)?;
        // Emit the entire read set and all computations + pre-store lane
        // validations (`A64-OPT-10`) before any store commits.
        let mut pending_stores = Vec::new();
        for group in groups {
            let stream = group[0].1;
            if !stream.write() {
                continue;
            }
            if let Some(guard) = &self.values.paths.guard
                && stream.width == guard.stream.width
                && group.iter().any(|(_, s)| s.addr == guard.stream.addr)
            {
                if group.len() != 1 {
                    return None;
                }
                self.memory_shape(stream, 1)?;
                continue;
            }
            self.memory_shape(stream, group.len())?;
            let mut inputs = Vec::new();
            for &(_, s) in group {
                let Access::Store(v) = s.access else {
                    unreachable!()
                };
                let value = match self.shape {
                    Shape::Scalar(_) => self.scalar(v, low_mask(s.width))?,
                    Shape::Packed(_) => self.packed(v)?,
                    Shape::Float32 | Shape::Float64 => self.float_store(v, s.width)?,
                };
                inputs.push(value);
            }
            pending_stores.push((
                Memory {
                    stream,
                    count: group.len(),
                },
                inputs,
            ));
        }
        let mut reduction_term = None;
        if let Some(red) = self.values.reduction {
            let double = self.shape == Shape::Float64;
            if red.single == double {
                return None;
            }
            let term = self.float_val(red.term, false, !double)?;
            self.mapped.insert((red.next, u32::MAX), term);
            reduction_term = Some((term, double));
        }
        if self.shape.is_float() {
            // Every potentially-failing FP op in the loop body must be covered
            // by our validated data path so no exception can be skipped.
            for &b in &self.values.loop_.blocks {
                for &(res, op) in &self.values.func.blocks[b.0 as usize].insts {
                    if let Op::FpValidate { values, .. } = op {
                        if values
                            .into_iter()
                            .flatten()
                            .any(|v| !self.mapped.contains_key(&(v, u32::MAX)))
                        {
                            return None;
                        }
                        continue;
                    }
                    if op.can_fail()
                        && !matches!(
                            op,
                            Op::Load { .. }
                                | Op::Store { .. }
                                | Op::PageCross { .. }
                                | Op::FrameDisjoint { .. }
                        )
                    {
                        let v = res?;
                        if !self.mapped.contains_key(&(v, u32::MAX)) {
                            return None;
                        }
                    }
                }
            }
        }
        for (memory, inputs) in pending_stores {
            self.insts.push(Inst {
                op: OpCode::Store(memory),
                inputs,
                outputs: vec![],
            });
        }
        if let Some((term, double)) = reduction_term {
            self.insts.push(Inst {
                op: OpCode::ReduceAdd { double },
                inputs: vec![term],
                outputs: vec![],
            });
        }
        let values = self.values;
        let stored = if let Some(guard) = &values.paths.guard {
            let stores = guard.value.map(&|v| Some(Tree::Leaf(v.is_some())))?;
            self.mask_for(&stores)?
        } else {
            Mask::None
        };
        if values
            .paths
            .guard
            .as_ref()
            .is_none_or(|guard| guard.charges.is_none())
        {
            self.charge(&values.paths.cost)?;
        }
        for (&param, sum) in &values.sums {
            self.sum(param, sum)?;
        }
        let mut with_store = Vec::new();
        for (&param, left) in &values.retained {
            let lanes = left.map(&|&v| Some(Tree::Leaf(v != param)))?;
            let lanes = self.mask_for(&lanes)?;
            if lanes == stored {
                with_store.push((param, left));
                continue;
            }
            let (bits, value) = self.retained(param, left)?;
            let (mask, ones) = lanes.register()?;
            self.effect(OpCode::RetainLast(param, bits, ones), vec![value, mask]);
        }
        if let Some(guard) = &values.paths.guard {
            let (mask, ones) = stored.register()?;
            let at = self.insts.len();
            self.effect(OpCode::AnyStores { ones }, vec![mask]);
            let value = guard.value.map(&|v| v.map(Tree::Leaf))?;
            let value = self.choose(&value, low_mask(guard.stream.width))?;
            let retained = with_store
                .into_iter()
                .map(|(param, left)| Some((param, self.retained(param, left)?)))
                .collect::<Option<Vec<_>>>()?;
            self.effect(OpCode::Guarded, vec![value]);
            for (param, (bits, value)) in retained {
                self.effect(OpCode::Retain(param, bits), vec![value]);
            }
            self.defer_loads(at);
        }
        // Before the strip changes them.
        self.insts
            .sort_by_key(|inst| !matches!(inst.op, OpCode::Current(_) | OpCode::Before(..)));
        self.retain_live();
        self.memory_order = self.preserves_memory_order();
        self.allocate()
    }

    /// Moves the loads that nothing before `at` uses after it, unless they
    /// would pass a store.
    fn defer_loads(&mut self, at: usize) {
        let (before, _) = self.insts.split_at(at);
        if before
            .iter()
            .any(|inst| matches!(inst.op, OpCode::Store(_)))
        {
            return;
        }
        let used = before
            .iter()
            .flat_map(|inst| inst.inputs.iter().copied())
            .collect::<BTreeSet<_>>();
        let rest = self.insts.split_off(at + 1);
        let late = |inst: &mut Inst| {
            matches!(inst.op, OpCode::Load(_)) && !inst.outputs.iter().any(|v| used.contains(v))
        };
        let late = self.insts.extract_if(.., late).collect::<Vec<_>>();
        self.insts.extend(late);
        self.insts.extend(rest);
    }

    fn effect(&mut self, op: OpCode, inputs: Vec<usize>) {
        self.insts.push(Inst {
            op,
            inputs,
            outputs: Vec::new(),
        });
    }

    /// A transpose at the loads cancels the inverse transpose at the stores
    /// if every column follows the same lane-local expression. Walk the live
    /// operands together, including their order, back to complete input groups.
    fn preserves_memory_order(&self) -> bool {
        let width = match self.shape {
            Shape::Scalar(w) | Shape::Packed(w @ 8) => w,
            _ => return false,
        };
        if !self
            .insts
            .iter()
            .any(|i| matches!(i.op, OpCode::Store(m) if m.count > 1))
        {
            return false;
        }
        let mut producer = vec![0; self.next];
        let mut pending = Vec::new();
        for (n, inst) in self.insts.iter().enumerate() {
            for &id in &inst.outputs {
                producer[id] = n;
            }
            match inst.op {
                OpCode::Store(m) if m.stream.width == width => pending.push(inst.inputs.clone()),
                OpCode::Charge(_) => (),
                _ if inst.outputs.is_empty() => return false,
                _ => (),
            }
        }
        let mut seen = BTreeSet::new();
        while let Some(group) = pending.pop() {
            if seen.contains(&group) {
                continue;
            }
            let source = |id: usize| &self.insts[producer[id]];
            let first = source(group[0]);
            if group.iter().any(|&id| source(id).op != first.op) {
                return false;
            }
            match first.op {
                OpCode::Load(m) if m.stream.stride != 0 => {
                    if m.stream.width != width || first.outputs != group {
                        return false;
                    }
                }
                OpCode::Load(m) if m.count == 1 && m.stream.width <= width => (),
                OpCode::Broadcast(_) => (),
                OpCode::Constant(bits) if width < 8 || bits.rotate_left(64) == bits => (),
                OpCode::Unary(Unary::Not) | OpCode::Binary(Binary::Logic(_)) | OpCode::Blend => (),
                OpCode::Binary(Binary::Same(Same::Addp, _)) => return false,
                OpCode::Unary(Unary::Shift(_, arr, _))
                | OpCode::Binary(Binary::Same(_, arr) | Binary::UnsignedGt(arr))
                    if arr.bits() <= u32::from(width) * 8 => {}
                _ => return false,
            }
            for i in 0..first.inputs.len() {
                pending.push(group.iter().map(|&id| source(id).inputs[i]).collect());
            }
            seen.insert(group);
        }
        true
    }

    fn retain_live(&mut self) {
        let mut live = vec![false; self.next];
        self.insts = std::mem::take(&mut self.insts)
            .into_iter()
            .rev()
            .filter(|inst| {
                let needed = inst.outputs.is_empty() || inst.outputs.iter().any(|&v| live[v]);
                if needed {
                    for &v in &inst.inputs {
                        live[v] = true;
                    }
                }
                needed
            })
            .collect();
        self.insts.reverse();
    }

    fn memory_shape(&self, stream: Stream, count: usize) -> Option<()> {
        if self.shape.is_float() {
            let elem_ok = match (self.shape, stream.write()) {
                (Shape::Float32, false) => matches!(stream.width, 1 | 2 | 4),
                (Shape::Float32, true) => stream.width == 4,
                (Shape::Float64, false) => matches!(stream.width, 1 | 2 | 4 | 8),
                (Shape::Float64, true) => matches!(stream.width, 4 | 8),
                _ => unreachable!(),
            };
            if !elem_ok {
                return None;
            }
            if stream.stride == 0 {
                let expected = if self.shape == Shape::Float64 { 8 } else { 4 };
                return (stream.width == expected).then_some(());
            }
        }
        if stream.stride == 0 {
            return matches!(stream.width, 1 | 2 | 4 | 8 | 16).then_some(());
        }
        let bytes = match self.shape {
            Shape::Packed(_) => 16,
            Shape::Scalar(_) | Shape::Float32 | Shape::Float64 => {
                u32::from(self.shape.lanes()) * u32::from(stream.width)
            }
        };
        if count == 1 {
            if self.shape == Shape::Float64 && !stream.write() {
                matches!(bytes, 2 | 4 | 8 | 16).then_some(())
            } else {
                matches!(bytes, 4 | 8 | 16).then_some(())
            }
        } else {
            matches!(bytes, 8 | 16).then_some(())
        }
    }

    fn emit(&mut self, op: OpCode, inputs: Vec<usize>) -> usize {
        // Key packed arithmetic by the actual vector operands. Guest values
        // from different arms or different dwords can name the same work.
        if self.shape == Shape::Packed(8)
            && matches!(
                op,
                OpCode::Unary(_) | OpCode::Binary(_) | OpCode::Constant(_) | OpCode::Broadcast(_)
            )
            && let Some(prior) = self
                .insts
                .iter()
                .rev()
                .find(|i| i.op == op && i.inputs == inputs)
        {
            return prior.outputs[0];
        }
        let id = self.next;
        self.next += 1;
        self.insts.push(Inst {
            op,
            inputs,
            outputs: vec![id],
        });
        id
    }

    fn defining(&self, id: usize) -> Option<&Inst> {
        self.insts.iter().rev().find(|i| i.outputs == [id])
    }

    /// The unshifted source of a high dword, including a broadcast that
    /// already provides the same value in both halves.
    fn high_dword(&self, id: usize) -> Option<usize> {
        let def = self.defining(id)?;
        match def.op {
            OpCode::Unary(Unary::Shift(ShiftImm::Ushr, Arr::D2, 32)) => Some(def.inputs[0]),
            OpCode::Constant(n) if n.rotate_left(32) == n => Some(id),
            OpCode::Broadcast(v) if self.values.func.ty(v) == Type::I32 => Some(id),
            _ => None,
        }
    }

    /// Keep lane-wise integer expressions in their original dwords until
    /// a consumer needs a particular one. This lets both projections share
    /// the arithmetic, even when the guest computed them independently.
    fn dword(&mut self, op: OpCode, mut inputs: Vec<usize>) -> usize {
        if self.shape != Shape::Packed(8) {
            return self.emit(op, inputs);
        }
        if inputs.iter().all(|&v| self.high_dword(v).is_some()) {
            let mut shifted = false;
            for input in &mut inputs {
                let full = self.high_dword(*input).unwrap();
                shifted |= full != *input;
                *input = full;
            }
            if shifted {
                let value = self.emit(op, inputs);
                return self.emit(
                    OpCode::Unary(Unary::Shift(ShiftImm::Ushr, Arr::D2, 32)),
                    vec![value],
                );
            }
        }
        self.emit(op, inputs)
    }

    fn constant(&mut self, n: u128) -> usize {
        // Packed constants describe the whole register, so a table with
        // different indices in each half can use the same allocator.
        let bits = if self.shape == Shape::Packed(8) {
            u128::from(n as u64) | (n << 64)
        } else {
            n
        };
        self.emit(OpCode::Constant(bits), vec![])
    }

    fn binary(&mut self, op: Binary, a: usize, b: usize) -> usize {
        self.emit(OpCode::Binary(op), vec![a, b])
    }

    fn shift(&mut self, op: ShiftImm, bits: u32, a: usize) -> usize {
        if bits == 0 {
            a
        } else {
            self.dword(
                OpCode::Unary(Unary::Shift(op, self.shape.integers(), bits)),
                vec![a],
            )
        }
    }

    fn scalar(&mut self, v: Value, mask: u32) -> Option<usize> {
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
            && let Some(Op::Vec(VecOp::Same(op, log @ 0..=2, _), a, b)) = defs.op(v)
            && !matches!(op, Same::Addp | Same::Sshl | Same::Ushl)
        {
            let a = self.scalar(a, u32::MAX)?;
            let b = self.scalar(b, u32::MAX)?;
            return Some(self.binary(Binary::Same(op, Arr::new(u32::from(log), true)), a, b));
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
            Op::Int(op, a, b) => match op {
                IntOp::And | IntOp::Or | IntOp::Xor => {
                    let (a, b, kind) = match op {
                        IntOp::And => {
                            // Lanes hold anything where they are not asked, so
                            // one side must be right where the other is not.
                            let (sa, sb) = (self.values.may_set(a), self.values.may_set(b));
                            (
                                self.scalar(a, mask & sb)?,
                                self.scalar(b, mask & (sa | !sb))?,
                                Logic::And,
                            )
                        }
                        IntOp::Or => (self.scalar(a, mask)?, self.scalar(b, mask)?, Logic::Orr),
                        _ => (self.scalar(a, mask)?, self.scalar(b, mask)?, Logic::Eor),
                    };
                    self.dword(OpCode::Binary(Binary::Logic(kind)), vec![a, b])
                }
                IntOp::Add | IntOp::Sub | IntOp::Mul => {
                    let kind = match op {
                        IntOp::Add => Same::Add,
                        IntOp::Sub => Same::Sub,
                        _ => Same::Mul,
                    };
                    let demand = u32::MAX >> mask.leading_zeros();
                    let a = self.scalar(a, demand)?;
                    let b = self.scalar(b, demand)?;
                    self.dword(OpCode::Binary(Binary::Same(kind, arr)), vec![a, b])
                }
                IntOp::Shl => {
                    let shift = defs.constant(b)? as u32 & 31;
                    if shift >= bits {
                        self.constant(0)
                    } else {
                        let a = self.scalar(a, mask >> shift)?;
                        self.shift(ShiftImm::Shl, shift, a)
                    }
                }
                IntOp::Shr | IntOp::Sar => {
                    let shift = defs.constant(b)? as u32 & 31;
                    let input = self.values.may_set(a);
                    let signed = op == IntOp::Sar && input >> 31 != 0;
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
                _ => return None,
            },
            Op::IntUnary(op, a) => match op {
                IntUnary::Not => {
                    let a = self.scalar(a, mask)?;
                    self.dword(OpCode::Unary(Unary::Not), vec![a])
                }
                IntUnary::ZeroExtend8
                | IntUnary::ZeroExtend16
                | IntUnary::SignExtend8
                | IntUnary::SignExtend16 => {
                    let width = if matches!(op, IntUnary::ZeroExtend8 | IntUnary::SignExtend8) {
                        1
                    } else {
                        2
                    };
                    let low = low_mask(width);
                    let signed = matches!(op, IntUnary::SignExtend8 | IntUnary::SignExtend16);
                    let a = self.scalar(
                        a,
                        mask & low
                            | if signed && mask & !low != 0 {
                                1 << (width * 8 - 1)
                            } else {
                                0
                            },
                    )?;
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
                _ => return None,
            },
            Op::Select { cond, a, b } => self.select(cond, a, b, mask)?,
            _ => return None,
        })
    }

    fn compare(&mut self, test: Value) -> Option<Comparison> {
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
    fn condition(&mut self, test: Value) -> Option<Mask> {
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
    fn mask_for(&mut self, tree: &Tree<bool>) -> Option<Mask> {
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

    fn blend(&mut self, mask: Mask, yes: usize, no: usize) -> usize {
        let (mask, yes, no) = match mask {
            Mask::All => return yes,
            Mask::None => return no,
            Mask::Ones(mask) => (mask, yes, no),
            Mask::Zeros(mask) => (mask, no, yes),
        };
        self.emit(OpCode::Blend, vec![mask, yes, no])
    }

    fn choose(&mut self, tree: &Tree<Value>, mask: u32) -> Option<usize> {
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

    /// What every lane retires, and what each retires beyond that.
    fn cost(&mut self, cost: &Cost) -> Option<(i32, Option<usize>)> {
        let arr = self.shape.arr();
        let mut fixed = cost.fixed;
        let mut total = None;
        for (cond, sides) in &cost.tests {
            let cond = self.condition(*cond)?;
            let sides = [self.cost(&sides[0])?, self.cost(&sides[1])?];
            let least = sides[0].0.min(sides[1].0);
            fixed += least;
            let mut beyond = [None; 2];
            for ((side, lanes), beyond) in sides.into_iter().zip(&mut beyond) {
                *beyond = lanes;
                if side != least {
                    let more = self.constant((side - least) as u128);
                    *beyond = Some(lanes.map_or(more, |lanes| {
                        self.binary(Binary::Same(Same::Add, arr), lanes, more)
                    }));
                }
            }
            let Some(lanes) = self.either(cond, beyond) else {
                continue;
            };
            total = Some(total.map_or(lanes, |total| {
                self.binary(Binary::Same(Same::Add, arr), total, lanes)
            }));
        }
        Some((fixed, total))
    }

    fn charge(&mut self, cost: &Cost) -> Option<()> {
        // A lane holds what an iteration retires beyond the least.
        let lane = u32::MAX >> 32u32.saturating_sub(self.shape.arr().bits());
        if (cost.most() - cost.least()) as u32 > lane {
            return None;
        }
        let (fixed, lanes) = self.cost(cost)?;
        if fixed != 0 {
            self.effect(OpCode::Charge(fixed), Vec::new());
        }
        if let Some(lanes) = lanes {
            self.effect(OpCode::ChargeLanes, vec![lanes]);
        }
        Some(())
    }

    /// What the lanes that set `param` leave in its low bits, and how many.
    fn retained(&mut self, param: Value, left: &Tree<Value>) -> Option<(u32, usize)> {
        let values = self.values;
        let Shape::Scalar(width) = self.shape else {
            return None;
        };
        let lane = low_mask(width);
        let set = left.map(&|&v| (v != param).then_some(Tree::Leaf(v)))?;
        let fits = set.fold(&|&v| values.may_set(v), &|a, b| a | b) & !lane == 0;
        let (bits, mask) = match values.stable[&param] {
            0 if fits => (32, lane),
            0xffff_0000 if width >= 2 => (16, 0xffff),
            0xffff_ff00 => (8, 0xff),
            _ => return None,
        };
        Some((bits, self.choose(&set, mask)?))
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

    fn packed(&mut self, v: Value) -> Option<usize> {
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
                Op::VecUnary(VecUnary::Low64, a) if !full => self.packed(a)?,
                Op::Bits { value, .. } if !full => {
                    let input = self.scalar(value, u32::MAX)?;
                    let low = self.constant(0xffff_ffff);
                    self.binary(Binary::Logic(Logic::And), input, low)
                }
                Op::VecUnary(VecUnary::Shuffle(1, imm, false), a) if !full => {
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
                    let table = self.emit(OpCode::Constant(u128::from_le_bytes(indices)), vec![]);
                    self.binary(Binary::Table, source, table)
                }
                Op::Load { .. } if !full => self.scalar(v, u32::MAX)?,
                Op::VecUnary(VecUnary::ShiftImm(op, log, n, q), a) if q == full && log <= 2 => {
                    let arr = Arr::new(u32::from(log), true);
                    let n = u32::from(n);
                    if n == 0 {
                        self.packed(a)?
                    } else if n >= arr.bits() && !matches!(op, ShiftImm::Sshr) {
                        self.constant(0)
                    } else {
                        let a = self.packed(a)?;
                        self.emit(
                            OpCode::Unary(Unary::Shift(op, arr, n.min(arr.bits()))),
                            vec![a],
                        )
                    }
                }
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

    fn known_exact_f32(&self, v: Value) -> bool {
        let v = self.resolve(v);
        let defs = self.values.defs;
        if let Some(bits) = defs.constant(v) {
            let f = f64::from_bits(bits as u64);
            return f64::from(f as f32).to_bits() == f.to_bits();
        }
        match defs.op(v) {
            Some(
                Op::X87Load { single: true, .. } | Op::X87Single(..) | Op::Fma { single: true, .. },
            ) => true,
            Some(Op::FpUnary(FpUnary::Neg | FpUnary::Abs, a)) => self.known_exact_f32(a),
            _ => false,
        }
    }

    fn float_store(&mut self, v: Value, width: u8) -> Option<usize> {
        let v = self.resolve(v);
        let double = self.shape == Shape::Float64;
        // Direct F64 store (`FSTP m64`) in a 2-wide binary64 strip.
        if double && width == 8 && self.values.func.ty(v) == Type::F64 {
            return self.float_val(v, false, false);
        }
        // Only admit explicit `Op::X87Store` conversions here; never reuse a
        // raw `Op::Load` from `self.mapped`, whose packed lane width may differ
        // from the FP strip's store narrowing layout (e.g. 2×u32 vs 2×i64 XTN).
        let Op::X87Store {
            value,
            width: sw,
            rounding,
            integer,
            proved,
        } = self.values.defs.op(v)?
        else {
            return None;
        };
        if let Some(&id) = self.mapped.get(&(v, u32::MAX)) {
            return Some(id);
        }
        if sw != width {
            return None;
        }
        let id = if integer {
            if width != 4 {
                return None;
            }
            // `proved` proves the rounded integer fits in i32, not that `value`
            // is binary32-exact; `.4s` broadcasts must still prove exactness.
            let src = self.float_val(value, !proved, false)?;
            if !proved {
                self.effect(OpCode::CheckIntRange { double, rounding }, vec![src]);
            }
            self.emit(OpCode::Unary(Unary::FpToInt(double, rounding)), vec![src])
        } else {
            let expected_width = if double { 8 } else { 4 };
            if width != expected_width {
                return None;
            }
            let src = self.float_val(value, !proved, false)?;
            if !proved {
                self.effect(
                    OpCode::CheckNormal {
                        double,
                        strict_min_exp: false,
                    },
                    vec![src],
                );
            }
            src
        };
        self.mapped.insert((v, u32::MAX), id);
        Some(id)
    }

    fn float_val(&mut self, v: Value, need_check: bool, exact_f32: bool) -> Option<usize> {
        let v = self.resolve(v);
        let double = self.shape == Shape::Float64;
        if let Some(&id) = self.mapped.get(&(v, u32::MAX)) {
            if need_check && self.checked.insert(id) {
                self.effect(
                    OpCode::CheckNormal {
                        double,
                        strict_min_exp: false,
                    },
                    vec![id],
                );
            }
            return Some(id);
        }
        let defs = self.values.defs;
        if let Some(bits) = defs.constant(v) {
            let f = f64::from_bits(bits as u64);
            if !double && f64::from(f as f32).to_bits() != f.to_bits() {
                return None;
            }
            if need_check && (!f.is_finite() || (f != 0.0 && f.is_subnormal())) {
                return None;
            }
            let packed = if double {
                bits & u128::from(u64::MAX)
            } else {
                u128::from((f as f32).to_bits())
            };
            let id = self.constant(packed);
            self.mapped.insert((v, u32::MAX), id);
            return Some(id);
        }
        if defs.invariant(&self.values.loop_.blocks, v)
            || self.values.stable.get(&v) == Some(&u32::MAX)
        {
            let id = if !double && !(exact_f32 || self.known_exact_f32(v)) {
                self.emit(OpCode::BroadcastExactF32(v), vec![])
            } else {
                self.emit(OpCode::Broadcast(v), vec![])
            };
            if need_check && self.checked.insert(id) {
                self.effect(
                    OpCode::CheckNormal {
                        double,
                        strict_min_exp: false,
                    },
                    vec![id],
                );
            }
            self.mapped.insert((v, u32::MAX), id);
            return Some(id);
        }
        let id = match defs.op(v)? {
            Op::X87Load {
                bits,
                single,
                proved,
                ..
            } => {
                if !double && !single {
                    return None;
                }
                let raw = *self.mapped.get(&(bits, u32::MAX))?;
                if double && single {
                    // 4-byte f32 stream loaded as 2×f32 into low 64 bits; only
                    // admit proved f32->f64 loads so subnormal f32 cannot hide.
                    if !proved {
                        return None;
                    }
                    self.emit(OpCode::Unary(Unary::Widen2sTo2d), vec![raw])
                } else {
                    if !proved && self.checked.insert(raw) {
                        self.effect(
                            OpCode::CheckNormal {
                                double,
                                strict_min_exp: false,
                            },
                            vec![raw],
                        );
                    }
                    raw
                }
            }
            Op::FromInt(a) => {
                // Full 32-bit signed integer stream (`fild dword ptr [esi]`) is exact in binary64.
                if double
                    && matches!(defs.op(a), Some(Op::Load { width: 4, .. }))
                    && let Some(&int_vec) = self.mapped.get(&(a, u32::MAX))
                {
                    let id = self.emit(OpCode::Unary(Unary::Int32ToFp64), vec![int_vec]);
                    self.mapped.insert((v, u32::MAX), id);
                    return Some(id);
                }
                // Small integer stream loads (u8/u16/i8/i16) are exact in both binary32 and binary64.
                let (src_val, sign_ext_bits) = match defs.op(a) {
                    Some(Op::Load { width: 1 | 2, .. }) => (a, 0u32),
                    Some(Op::IntUnary(IntUnary::ZeroExtend8 | IntUnary::ZeroExtend16, inner))
                        if self.mapped.contains_key(&(inner, u32::MAX)) =>
                    {
                        (inner, 0)
                    }
                    Some(Op::IntUnary(IntUnary::SignExtend8, inner))
                        if self.mapped.contains_key(&(inner, u32::MAX)) =>
                    {
                        (inner, 24)
                    }
                    Some(Op::IntUnary(IntUnary::SignExtend16, inner))
                        if self.mapped.contains_key(&(inner, u32::MAX)) =>
                    {
                        (inner, 16)
                    }
                    _ => return None,
                };
                let mut int_vec = *self.mapped.get(&(src_val, u32::MAX))?;
                if sign_ext_bits != 0 {
                    let shifted = self.emit(
                        OpCode::Unary(Unary::Shift(ShiftImm::Shl, Arr::S4, sign_ext_bits)),
                        vec![int_vec],
                    );
                    int_vec = self.emit(
                        OpCode::Unary(Unary::Shift(ShiftImm::Sshr, Arr::S4, sign_ext_bits)),
                        vec![shifted],
                    );
                }
                if double {
                    let f32s = self.emit(OpCode::Unary(Unary::IntToFp32), vec![int_vec]);
                    self.emit(OpCode::Unary(Unary::Widen2sTo2d), vec![f32s])
                } else {
                    self.emit(OpCode::Unary(Unary::IntToFp32), vec![int_vec])
                }
            }
            Op::X87Single(op, a, b, proved) if !double => {
                let proved_all = single_proved(proved);
                let a_exact = proved & (SINGLE_A | SINGLE_EXACT) != 0;
                let b_exact = proved & (SINGLE_B | SINGLE_EXACT) != 0;
                if op == FpOp::Mul
                    && let Some((vec_val, scalar_val, scalar_exact)) =
                        self.mul_by_scalar_pair(a, a_exact, b, b_exact)
                {
                    let vec_exact = if vec_val == a { a_exact } else { b_exact };
                    let av = self.float_val(vec_val, !vec_exact, vec_exact)?;
                    let sv = if proved_all {
                        self.float_scalar(scalar_val, false, scalar_exact)?
                    } else {
                        self.float_val(scalar_val, !scalar_exact, scalar_exact)?
                    };
                    let res = self.emit(OpCode::FpMulElem { double: false }, vec![av, sv]);
                    if !proved_all {
                        self.checked.insert(res);
                        self.effect(
                            OpCode::CheckNormal {
                                double: false,
                                strict_min_exp: true,
                            },
                            vec![res],
                        );
                        self.effect(
                            OpCode::CheckMulUnderflow {
                                double: false,
                                div: false,
                            },
                            vec![res, av, sv],
                        );
                    }
                    res
                } else {
                    let av = self.float_val(a, !a_exact, a_exact)?;
                    let bv = self.float_val(b, !b_exact, b_exact)?;
                    let res = self.binary(Binary::Fp(op, false), av, bv);
                    if !proved_all {
                        // Exclude min-normal exponent 1 (2^-126) just like scalar
                        // `x87_single`, so tininess-before-rounding cannot round a
                        // subnormal product/quotient up to 2^-126 and hide from checks.
                        self.checked.insert(res);
                        self.effect(
                            OpCode::CheckNormal {
                                double: false,
                                strict_min_exp: true,
                            },
                            vec![res],
                        );
                        if matches!(op, FpOp::Mul | FpOp::Div) {
                            self.effect(
                                OpCode::CheckMulUnderflow {
                                    double: false,
                                    div: op == FpOp::Div,
                                },
                                vec![res, av, bv],
                            );
                        }
                    }
                    res
                }
            }
            Op::Fp(op, a, b, proved) if double => {
                if op == FpOp::Mul
                    && let Some((vec_val, scalar_val, _)) =
                        self.mul_by_scalar_pair(a, false, b, false)
                {
                    let av = self.float_val(vec_val, !proved, false)?;
                    let sv = if proved {
                        self.float_scalar(scalar_val, true, false)?
                    } else {
                        self.float_val(scalar_val, !proved, false)?
                    };
                    let res = self.emit(OpCode::FpMulElem { double: true }, vec![av, sv]);
                    if !proved {
                        self.checked.insert(res);
                        self.effect(
                            OpCode::CheckNormal {
                                double: true,
                                strict_min_exp: true,
                            },
                            vec![res],
                        );
                        self.effect(
                            OpCode::CheckMulUnderflow {
                                double: true,
                                div: false,
                            },
                            vec![res, av, sv],
                        );
                    }
                    res
                } else {
                    let av = self.float_val(a, !proved, false)?;
                    let bv = self.float_val(b, !proved, false)?;
                    let res = self.binary(Binary::Fp(op, true), av, bv);
                    if !proved {
                        // Exclude min-normal exponent 1 (2^-1022) so tininess-before-
                        // rounding cannot round a subnormal result up to 2^-1022.
                        self.checked.insert(res);
                        self.effect(
                            OpCode::CheckNormal {
                                double: true,
                                strict_min_exp: true,
                            },
                            vec![res],
                        );
                        if matches!(op, FpOp::Mul | FpOp::Div) {
                            self.effect(
                                OpCode::CheckMulUnderflow {
                                    double: true,
                                    div: op == FpOp::Div,
                                },
                                vec![res, av, bv],
                            );
                        }
                    }
                    res
                }
            }
            Op::Fma {
                op: fma_op @ (FmaOp::Add | FmaOp::RevSub),
                a,
                b,
                c,
                single,
                proved,
            } if single == !double
                && if single {
                    single_fma_proved(proved)
                } else {
                    proved & SINGLE_RESULT != 0
                } =>
            {
                let av = self.float_val(a, false, single)?;
                let bv = self.float_val(b, false, single)?;
                let cv = self.float_val(c, false, single)?;
                self.emit(
                    OpCode::FpFma {
                        sub: fma_op == FmaOp::RevSub,
                        double,
                    },
                    vec![av, bv, cv],
                )
            }
            Op::FpUnary(op @ (FpUnary::Neg | FpUnary::Abs), a) => {
                let av = self.float_val(a, need_check, exact_f32)?;
                self.emit(
                    OpCode::Unary(if op == FpUnary::Neg {
                        Unary::FpNeg(double)
                    } else {
                        Unary::FpAbs(double)
                    }),
                    vec![av],
                )
            }
            _ => return None,
        };
        self.mapped.insert((v, u32::MAX), id);
        Some(id)
    }

    fn is_scalar_invariant(&self, v: Value) -> bool {
        let v = self.resolve(v);
        if self.mapped.contains_key(&(v, u32::MAX)) {
            return false;
        }
        let defs = self.values.defs;
        defs.constant(v).is_some()
            || defs.invariant(&self.values.loop_.blocks, v)
            || self.values.stable.get(&v) == Some(&u32::MAX)
    }

    fn mul_by_scalar_pair(
        &self,
        a: Value,
        a_exact: bool,
        b: Value,
        b_exact: bool,
    ) -> Option<(Value, Value, bool)> {
        let a_inv = self.is_scalar_invariant(a);
        let b_inv = self.is_scalar_invariant(b);
        if b_inv && !a_inv {
            Some((a, b, b_exact))
        } else if a_inv && !b_inv {
            Some((b, a, a_exact))
        } else {
            None
        }
    }

    fn float_scalar(&mut self, v: Value, double: bool, exact_f32: bool) -> Option<usize> {
        let v = self.resolve(v);
        let defs = self.values.defs;
        if let Some(bits) = defs.constant(v) {
            let f = f64::from_bits(bits as u64);
            if !double && f64::from(f as f32).to_bits() != f.to_bits() {
                return None;
            }
            let packed = if double {
                bits as u64
            } else {
                u64::from((f as f32).to_bits())
            };
            return Some(self.emit(OpCode::ScalarConstant(packed), vec![]));
        }
        let check_exact = !double && !(exact_f32 || self.known_exact_f32(v));
        Some(self.emit(OpCode::ScalarInvariant(v, check_exact), vec![]))
    }

    fn is_hoistable(&self, op: &OpCode) -> bool {
        matches!(
            op,
            OpCode::Constant(_)
                | OpCode::Broadcast(_)
                | OpCode::Lanes(_)
                | OpCode::BroadcastExactF32(_)
                | OpCode::ScalarInvariant(_, _)
                | OpCode::ScalarConstant(_)
        ) || matches!(op, OpCode::Load(mem) if mem.stream.stride == 0 && mem.count == 1)
    }

    fn emit_inst(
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
                    if matches!(self.shape, Shape::Packed(_)) && bits.rotate_left(32) == bits {
                        code.push(Step::Imm(bits as u32 as u64));
                        code.push(Step::Word(vdup(Arr::S4, target(), SCALAR)));
                    } else {
                        code.push(Step::Imm(bits as u64));
                        code.push(Step::Word(vdup(self.shape.arr(), target(), SCALAR)));
                    }
                    if matches!(self.shape, Shape::Packed(_)) {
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
                Unary::Narrow(op, arr) => {
                    code.push(Step::Word(vnarrow(op, arr, target(), read(0))))
                }
                Unary::Shift(op, arr, n) => {
                    code.push(Step::Word(vshift(op, arr, target(), read(0), n)));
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
                let word = match op {
                    Binary::Same(op, arr) => vsame(op, arr, target(), read(0), read(1)),
                    Binary::Logic(op) => vlogic(op, true, target(), read(0), read(1)),
                    Binary::Table => vtbl(true, 1, target(), read(0), read(1)),
                    Binary::UnsignedGt(arr) => {
                        vsame(Same::Cmgt, arr, target(), read(0), read(1)) | 1 << 29
                    }
                    Binary::Permute(op, arr) => vpermute(op, arr, target(), read(0), read(1)),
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
            OpCode::ClassTest(test) => code.push(Step::ClassTest(Reg::new(test), read(0))),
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

    fn alloc_slots(owners: &mut [Option<usize>; 12], outputs: &[usize]) -> Option<Vec<usize>> {
        if outputs.len() > 1 {
            // Prefer consecutive slots so LD2/LD3/LD4 transfers need zero temporary moves.
            let n = outputs.len();
            if let Some(start) =
                (0..=12 - n).find(|&s| owners[s..s + n].iter().all(Option::is_none))
            {
                let mut slots = Vec::with_capacity(n);
                for (k, &v) in outputs.iter().enumerate() {
                    owners[start + k] = Some(v);
                    slots.push(start + k);
                }
                return Some(slots);
            }
        }
        let mut slots = Vec::with_capacity(outputs.len());
        for &v in outputs {
            let slot = owners.iter().position(Option::is_none)?;
            owners[slot] = Some(v);
            slots.push(slot);
        }
        Some(slots)
    }

    fn try_allocate(
        &self,
        hoist_limit: usize,
        shared: &[conditional::Input],
    ) -> Option<AllocatedCode> {
        let mut last = vec![0; self.next];
        for (i, inst) in self.insts.iter().enumerate() {
            for &v in inst.inputs.iter().chain(&inst.outputs) {
                last[v] = i;
            }
        }

        let mut owners = [None; 12];
        let mut locations = vec![VReg::new(0); self.next];
        let mut preheader = Vec::new();
        let mut epilogue = Vec::new();
        let mut pinned = vec![false; 12];
        owners[..shared.len()].fill(Some(usize::MAX));
        pinned[..shared.len()].fill(true);

        // Reserve dedicated register for exact-integer FP reduction accumulator.
        let acc_reg = if let Some(red) = self.values.reduction {
            let slot = owners.iter().position(Option::is_none)?;
            owners[slot] = Some(usize::MAX);
            pinned[slot] = true;
            let reg = VReg::new(16 + slot as u8);
            let double = self.shape == Shape::Float64;
            let half_limit: u128 = if double { 1u128 << 52 } else { 1u128 << 23 };
            let per_strip = u128::from(self.shape.lanes()).saturating_mul(red.max_term);
            let max_strips = (half_limit / per_strip) as u64;
            if max_strips == 0 {
                return None;
            }
            preheader.push(Step::ReduceInit {
                acc: red.param,
                dst: reg,
                double,
                max_strips,
            });
            epilogue.push(Step::ReduceFinish {
                acc: red.param,
                src: reg,
                double,
            });
            Some(reg)
        } else {
            None
        };

        // Hoist FpNeg/FpAbs sign-bit mask out of the inner loop into preheader.
        let sign_mask_double = self.insts.iter().find_map(|inst| match inst.op {
            OpCode::Unary(Unary::FpNeg(d) | Unary::FpAbs(d)) => Some(d),
            _ => None,
        });
        let has_count4 = self
            .insts
            .iter()
            .any(|inst| matches!(inst.op, OpCode::Load(m) | OpCode::Store(m) if m.count == 4));
        let sign_mask_reg = if let Some(double) = sign_mask_double {
            // `v31` is untouched unless temporary LD4/ST4 uses `v28..v31`.
            let reg = if !has_count4 {
                VReg::new(31)
            } else if let Some(slot) = owners.iter().position(Option::is_none) {
                owners[slot] = Some(usize::MAX);
                pinned[slot] = true;
                VReg::new(16 + slot as u8)
            } else {
                VReg::new(28)
            };
            if reg != VReg::new(28) {
                if double {
                    preheader.push(Step::Word(movz(Size::X, SCALAR, 0x8000, 48)));
                    preheader.push(Step::Word(vdup(Arr::D2, reg, SCALAR)));
                } else {
                    preheader.push(Step::Word(movz(Size::W, SCALAR, 0x8000, 16)));
                    preheader.push(Step::Word(vdup(Arr::S4, reg, SCALAR)));
                }
                Some(reg)
            } else {
                None
            }
        } else {
            None
        };

        // Hoist loop-invariant constants, broadcasts, scalar invariants, and
        // `stride == 0` LD1R loads into preheader up to `hoist_limit`.
        let mut hoisted = vec![false; self.insts.len()];
        let mut hoisted_count = 0usize;
        for (i, inst) in self.insts.iter().enumerate() {
            if !shared.is_empty()
                && let Some(input) = conditional::Input::of(inst)
                && let Some(slot) = shared.iter().position(|&key| key == input)
            {
                locations[inst.outputs[0]] = VReg::new(16 + slot as u8);
                hoisted[i] = true;
                continue;
            }
            if hoisted_count >= hoist_limit
                || !self.is_hoistable(&inst.op)
                || inst.outputs.len() != 1
            {
                continue;
            }
            if let Some(slot) = owners.iter().position(Option::is_none) {
                let v = inst.outputs[0];
                owners[slot] = Some(usize::MAX);
                pinned[slot] = true;
                locations[v] = VReg::new(16 + slot as u8);
                hoisted[i] = true;
                hoisted_count += 1;
                self.emit_inst(&mut preheader, inst, &locations, sign_mask_reg, acc_reg, 0);
            }
        }

        // Allocate the single-strip body.
        let mut body_owners = owners;
        let mut body = Vec::new();
        let mut stored = None::<guarded::Stored>;
        for (i, inst) in self.insts.iter().enumerate() {
            if hoisted[i] {
                continue;
            }
            let mut freed = None;
            for (slot, owner) in body_owners.iter_mut().enumerate() {
                if !pinned[slot] && owner.is_some_and(|v| last[v] <= i) {
                    if owner.is_some_and(|v| inst.inputs.contains(&v)) {
                        freed = Some(slot);
                    }
                    *owner = None;
                }
            }
            // A blend that overwrites an input needs no copy.
            let slots = if let (OpCode::Blend, Some(slot)) = (&inst.op, freed) {
                body_owners[slot] = Some(inst.outputs[0]);
                vec![slot]
            } else {
                Self::alloc_slots(&mut body_owners, &inst.outputs)?
            };
            for (&v, slot) in inst.outputs.iter().zip(slots) {
                locations[v] = VReg::new(16 + slot as u8);
            }
            let input = |n: usize| locations[inst.inputs[n]];
            match (&inst.op, &mut stored) {
                (OpCode::AnyStores { ones }, stored) => {
                    *stored = Some(guarded::Stored::new(input(0), *ones));
                }
                (OpCode::Guarded, Some(stored)) => {
                    let stream = self.values.paths.guard.as_ref().unwrap().stream;
                    let memory = Memory { stream, count: 1 };
                    stored.value = input(0);
                    self.memory(&mut stored.whole, memory, &[input(0)], 0);
                }
                (OpCode::Retain(value, bits), Some(stored)) => {
                    stored.retained.push((*value, *bits, input(0)));
                }
                (_, stored) => {
                    let code = stored
                        .as_mut()
                        .map_or(&mut body, |stored| &mut stored.steps);
                    self.emit_inst(code, inst, &locations, sign_mask_reg, acc_reg, 0);
                }
            }
        }

        // Attempt 2× strip unrolling for eligible FP vector strips without
        // increasing register pressure (must fit cleanly in remaining `v16..v27`).
        let unroll2 = if self.shape.is_float() && !self.shape.repeat() {
            self.try_allocate_unroll2(
                &hoisted,
                &owners,
                &pinned,
                &locations,
                sign_mask_reg,
                acc_reg,
            )
        } else {
            None
        };

        Some(AllocatedCode {
            preheader,
            body,
            unroll2,
            epilogue,
            stored,
        })
    }

    fn can_pair_memory(&self, memory: Memory) -> Option<VSize> {
        let s = memory.stream;
        if memory.count != 1 || s.stride == 0 {
            return None;
        }
        let log = s.width.trailing_zeros();
        let (work, bytes) = match self.shape {
            Shape::Float32 => (2, s.width * 4),
            Shape::Float64 => (if s.write() { 3 } else { log }, s.width * 2),
            _ => return None,
        };
        if work != log {
            return None;
        }
        match bytes {
            8 => Some(VSize::D),
            16 => Some(VSize::Q),
            _ => None,
        }
    }

    fn try_allocate_unroll2(
        &self,
        hoisted: &[bool],
        base_owners: &[Option<usize>; 12],
        pinned: &[bool],
        base_locations: &[VReg],
        sign_mask_reg: Option<VReg>,
        acc_reg: Option<VReg>,
    ) -> Option<Vec<Step>> {
        // Only unroll straight-line FP strips (no control-flow charge/publish ops).
        let body_indices: Vec<usize> = (0..self.insts.len()).filter(|&i| !hoisted[i]).collect();
        if body_indices.is_empty()
            || body_indices.iter().any(|&i| {
                matches!(
                    self.insts[i].op,
                    OpCode::Charge(_)
                        | OpCode::ClassTest(_)
                        | OpCode::LaneStore(..)
                        | OpCode::Publish(..)
                        | OpCode::Update(..)
                        | OpCode::Debit(_)
                        | OpCode::AnyStores { .. }
                        | OpCode::Guarded
                        | OpCode::Retain(..)
                        | OpCode::RetainLast(..)
                        | OpCode::Reduce { .. }
                        | OpCode::Last(..)
                        | OpCode::ChargeLanes
                )
            })
        {
            return None;
        }

        // Build interleaved 2× schedule: each body instruction `i` runs for
        // strip 0 (`step_idx = 2*k`) and strip 1 (`step_idx = 2*k + 1`).
        // All loads, computations, and validations for BOTH strips execute
        // BEFORE any store or reduction update commits.
        let n_vals = self.next;
        let total_vals = n_vals * 2;
        let mut last = vec![0usize; total_vals];
        for (k, &orig_i) in body_indices.iter().enumerate() {
            let inst = &self.insts[orig_i];
            for copy in 0..2usize {
                let step_idx = k * 2 + copy;
                let off = copy * n_vals;
                for &v in &inst.inputs {
                    let mapped = if self
                        .insts
                        .iter()
                        .enumerate()
                        .any(|(ii, x)| hoisted[ii] && x.outputs.contains(&v))
                    {
                        v
                    } else {
                        v + off
                    };
                    last[mapped] = step_idx;
                }
                for &v in &inst.outputs {
                    last[v + off] = step_idx;
                }
            }
        }

        let mut owners = *base_owners;
        let mut locs0 = base_locations.to_vec();
        let mut locs1 = base_locations.to_vec();
        let mut code = Vec::new();
        let lanes = u32::from(self.shape.lanes());

        for (k, &orig_i) in body_indices.iter().enumerate() {
            let inst = &self.insts[orig_i];
            let step0 = k * 2;
            let step1 = k * 2 + 1;

            // Free values dead at or before step0.
            for (slot, owner) in owners.iter_mut().enumerate() {
                if !pinned[slot] && owner.is_some_and(|v| last[v] <= step0) {
                    *owner = None;
                }
            }

            // Paired contiguous `Load` -> single `LDP`!
            if let OpCode::Load(memory) = inst.op
                && let Some(vsize) = self.can_pair_memory(memory)
            {
                let v0 = inst.outputs[0];
                let v1 = v0 + n_vals;
                let s0 = owners.iter().position(Option::is_none)?;
                owners[s0] = Some(v0);
                let s1 = owners.iter().position(Option::is_none)?;
                owners[s1] = Some(v1);
                let r0 = VReg::new(16 + s0 as u8);
                let r1 = VReg::new(16 + s1 as u8);
                locs0[v0] = r0;
                locs1[v0] = r1;
                let s = memory.stream;
                if s.stride > 0 {
                    code.push(Step::AddressShift(
                        s,
                        0,
                        Transfer::Host(ldp_v(vsize, Index::Offset, r0, r1, ADDRESS, 0)),
                    ));
                } else {
                    code.push(Step::AddressShift(
                        s,
                        2 * lanes - 1,
                        Transfer::Host(ldp_v(vsize, Index::Offset, r1, r0, ADDRESS, 0)),
                    ));
                }
                continue;
            }

            // Paired contiguous `Store` -> single `STP`!
            if let OpCode::Store(memory) = inst.op
                && let Some(vsize) = self.can_pair_memory(memory)
            {
                let r0 = locs0[inst.inputs[0]];
                let r1 = locs1[inst.inputs[0]];
                let s = memory.stream;
                if s.stride > 0 {
                    code.push(Step::AddressShift(
                        s,
                        0,
                        Transfer::Host(stp_v(vsize, Index::Offset, r0, r1, ADDRESS, 0)),
                    ));
                } else {
                    code.push(Step::AddressShift(
                        s,
                        2 * lanes - 1,
                        Transfer::Host(stp_v(vsize, Index::Offset, r1, r0, ADDRESS, 0)),
                    ));
                }
                continue;
            }

            // Allocate outputs for strip 0 and emit strip 0.
            let outs0: Vec<usize> = inst.outputs.clone();
            let slots0 = Self::alloc_slots(&mut owners, &outs0)?;
            for (&v, slot) in outs0.iter().zip(slots0) {
                locs0[v] = VReg::new(16 + slot as u8);
            }
            self.emit_inst(&mut code, inst, &locs0, sign_mask_reg, acc_reg, 0);

            // Free values dead at or before step1.
            for (slot, owner) in owners.iter_mut().enumerate() {
                if !pinned[slot] && owner.is_some_and(|v| last[v] <= step1) {
                    *owner = None;
                }
            }

            // Allocate outputs for strip 1 and emit strip 1.
            let outs1: Vec<usize> = inst.outputs.iter().map(|&v| v + n_vals).collect();
            let slots1 = Self::alloc_slots(&mut owners, &outs1)?;
            for (&v, slot) in inst.outputs.iter().zip(slots1) {
                locs1[v] = VReg::new(16 + slot as u8);
            }
            self.emit_inst(&mut code, inst, &locs1, sign_mask_reg, acc_reg, lanes);
        }

        Some(code)
    }

    fn allocate(&mut self) -> Option<AllocatedCode> {
        // Each complete forward stream can carry its checked host pointer in
        // batch scratch instead of rebuilding a guest address at each access.
        if self.shape == Shape::Packed(16) || self.memory_order {
            self.cursors.extend(
                self.insts
                    .iter()
                    .filter_map(|inst| match inst.op {
                        OpCode::Load(m) | OpCode::Store(m)
                            if m.stream.stride > 0 && m.count.is_multiple_of(2) =>
                        {
                            Some(m.stream)
                        }
                        _ => None,
                    })
                    .take(3),
            );
        }
        let max_hoist = self
            .insts
            .iter()
            .filter(|i| self.is_hoistable(&i.op) && i.outputs.len() == 1)
            .count();
        for limit in (0..=max_hoist).rev() {
            if let Some(mut allocated) = self.try_allocate(limit, &[]) {
                for (slot, stream) in self.cursors.iter().enumerate() {
                    allocated
                        .preheader
                        .push(Step::Cursor(stream.addr, Reg::new(slot as u8)));
                }
                return Some(allocated);
            }
        }
        None
    }

    fn memory(&self, code: &mut Vec<Step>, memory: Memory, regs: &[VReg], extra_shift: u32) {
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
        if (self.shape == Shape::Packed(16) || self.memory_order) && regs.len() > 1 {
            let pair = if write { stp_v } else { ldp_v };
            if let Some(slot) = self.cursors.iter().position(|&stream| stream == s) {
                let ptr = Reg::new(slot as u8);
                let mut rest = regs;
                while let [a, b, tail @ ..] = rest {
                    if rest.len() >= 4
                        && rest[..4]
                            .iter()
                            .enumerate()
                            .all(|(i, r)| r.number() == a.number() + i as u32)
                    {
                        code.push(Step::Word(vtransfer_four_post(write, *a, ptr)));
                        rest = &rest[4..];
                    } else {
                        code.push(Step::Word(pair(VSize::Q, Index::Post, *a, *b, ptr, 32)));
                        rest = tail;
                    }
                }
                return;
            }
            for (i, chunk) in regs.chunks(2).enumerate() {
                let offset = (i * 32) as i32;
                let word = if let &[a, b] = chunk {
                    pair(VSize::Q, Index::Offset, a, b, ADDRESS, offset)
                } else if write {
                    vstr(VMem::Q, chunk[0], ADDRESS, offset as u32)
                } else {
                    vldr(VMem::Q, chunk[0], ADDRESS, offset as u32)
                };
                if i == 0 {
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

fn packed_binary(op: VecOp, full: bool) -> Option<Binary> {
    Some(match op {
        VecOp::Unpack(op @ (Permute::Zip1 | Permute::Zip2), log, false) if !full && log < 2 => {
            Binary::Permute(op, Arr::D2)
        }
        VecOp::Pack(_, _, false) if !full => Binary::Permute(Permute::Zip1, Arr::S4),
        VecOp::And(q) if q == full => Binary::Logic(Logic::And),
        VecOp::AndNot(q) if q == full => Binary::Logic(Logic::Bic),
        VecOp::Or(q) if q == full => Binary::Logic(Logic::Orr),
        VecOp::Xor(q) if q == full => Binary::Logic(Logic::Eor),
        VecOp::Same(op, log, q)
            if q == full && log <= 2 && !matches!(op, Same::Addp | Same::Sshl | Same::Ushl) =>
        {
            Binary::Same(op, Arr::new(u32::from(log), true))
        }
        _ => return None,
    })
}

fn low_mask(width: u8) -> u32 {
    u32::MAX >> (32 - u32::from(width) * 8)
}
