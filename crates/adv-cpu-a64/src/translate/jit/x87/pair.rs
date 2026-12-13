//! What each instruction of an x87 run does to values held as exact pairs
//! of doubles (A64F-FP-7).
//!
//! A host register holds a zero or a normal extended value `x` as its
//! high lane `h`, `x` rounded to 53 bits, and its low lane `l = x - h`,
//! exactly; zeros keep `l` zero. The exponent of `x` is within -959 and
//! 1022, so both lanes are normal doubles. An infinity is held as `h = ±∞`
//! with `l` zero: loads, copies, comparisons, sign changes, stores and
//! publication keep it native, while arithmetic whose result guard sees it
//! leaves for the integer path, which bails. A value whose low lane is known
//! to be zero at translation time is narrow.
//!
//! Arithmetic runs natively under the control word the guest had when the unit
//! was translated, if it masks precision (`PM`, bit 5), rounds to nearest and
//! has precision 24, 53 or 64; a run checks the control word is still that one.
//! Fast paths hold only finite zeros/normals well inside x87's extended
//! exponent range, or infinities, and bail to generic/interpreter for
//! IE/DE/ZE/OE/UE. Precision 53 takes narrow operands and rounds once in
//! binary64. Precision 24 also needs single-exact operands, then rounds that
//! double's significand to 24 bits in integers, keeping the extended exponent
//! range; binary64 is wide enough that the second rounding is innocuous for
//! these operations. Precision 64 approximates the exact result as `H + t` from
//! fused and error-free operations, rounds `t` to the 64-bit grid of `H` with a
//! magic constant, and leaves for the integer path unless the error bound keeps
//! that rounding and the inexact flag certain. The integer path also takes
//! every other case, in cold code, through the extended encoding.

use adv_cpu_core::floating::fast::{Fast, Op as Arith, PE, SINGLE_TAIL, Source};

use crate::asm::Label;
use crate::encode::Shift::Lsl;
use crate::encode::Size::{W, X};
use crate::encode::*;
use crate::runtime;

use super::super::{Translator, X0, X1, X2, X3, X5, X13, X16, X17};
use super::cache::StatusRecipe;
use super::{C0, C1, C2, C3, V0, V1, V2, V3, V4, V5, X7, X8, X15, X87};

const V6: VReg = VReg::new(6);
/// The lowest and the span of biased binary64 exponents a run holds.
const LOW: u32 = 64;
const SPAN: u32 = 1981;
/// The biased exponents of `H` the precision-64 path takes, so that every
/// error term it needs exact stays normal.
const WIDE_LOW: u32 = 123;
const WIDE_SPAN: u32 = 1920;
const FRACTION: u64 = (1 << 52) - 1;

/// Host register `n` of the cache.
const fn v(n: u8) -> VReg {
    VReg::new(24 + n)
}

/// The precision a control word lets arithmetic run natively in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Precision {
    Single,
    Double,
    Extended,
}

fn precision(control: u16) -> Option<Precision> {
    if control & 0x20 == 0 || control >> 10 & 3 != 0 {
        return None;
    }
    match control >> 8 & 3 {
        0 => Some(Precision::Single),
        2 => Some(Precision::Double),
        3 => Some(Precision::Extended),
        _ => None,
    }
}

/// An arithmetic instruction on the integer path, in cold code.
pub(in super::super) struct Generic {
    label: Label,
    join: Label,
    op: Arith,
    reverse: bool,
    /// The host registers of the destination and the source, `None` for
    /// a memory source in d1.
    dest: u8,
    source: Option<u8>,
    to: u8,
    /// Whether the run takes C1 from a recipe after the join.
    deferred: bool,
    /// Whether the run takes the result as narrow.
    narrow: bool,
    /// Whether the run takes the result as 24-bit single-exact.
    single_exact: bool,
    /// Whether the run takes the result as an exact binary32 zero/normal.
    f32_normal: bool,
}

/// An operand: its high lane, and statically tracked exactness facts.
/// `f32_normal` also holds for binary32 infinities: narrowing one is exact
/// and raises nothing, and single-precision arithmetic on one fails its
/// result guard.
#[derive(Clone, Copy)]
struct Operand {
    high: VReg,
    reg: Option<u8>,
    narrow: bool,
    single_exact: bool,
    f32_normal: bool,
}

/// Register use as in `x87`, with v0 to v6 scratch.
impl Translator<'_> {
    fn x87_narrow(&self, n: u8) -> bool {
        self.x87.model.narrow & (1 << n) != 0
    }

    fn x87_single_exact(&self, n: u8) -> bool {
        self.x87.model.single_exact & (1 << n) != 0
    }

    fn x87_f32_normal(&self, n: u8) -> bool {
        self.x87.model.f32_normal & (1 << n) != 0
    }

    /// Records host register `n` as holding a new value and updates its
    /// static exactness facts.
    fn x87_written(&mut self, n: u8, narrow: bool, single_exact: bool, f32_normal: bool) {
        let model = &mut self.x87.model;
        let bit = 1u8 << n;
        model.narrow = model.narrow & !bit | u8::from(narrow) << n;
        model.single_exact = model.single_exact & !bit | u8::from(single_exact) << n;
        model.f32_normal = model.f32_normal & !bit | u8::from(f32_normal) << n;
    }

    fn operand(&self, i: u8) -> Operand {
        let n = self.x87.model.reg(i);
        Operand {
            high: v(n),
            reg: Some(n),
            narrow: self.x87_narrow(n),
            single_exact: self.x87_single_exact(n),
            f32_normal: self.x87_f32_normal(n),
        }
    }

    /// Defers clearing C1 (`status_recipe = C1Zero`).
    fn set_c1_zero(&mut self) {
        self.x87.model.status_recipe = StatusRecipe::C1Zero;
    }

    /// Materializes a lazy C1 / C0–C3 recipe into `status` (`w13` or `w14`).
    ///
    /// Preserves `X4`, `X5`, `X6`, `X7`, `X8`, `X9`, `X10`, `X11`, `X12`,
    /// `X15`, `V1`, `V7`, `V16–V23`, and `V24–V31` so it is safe in hot code,
    /// reconciles, exits, and fault stubs.
    pub(super) fn emit_materialize_status_recipe(&mut self, recipe: StatusRecipe, status: Reg) {
        match recipe {
            StatusRecipe::Materialized => {}
            StatusRecipe::C1Zero => {
                self.emit(and_imm(W, status, status, u64::from(!C1)));
            }
            StatusRecipe::C1Round {
                op,
                single,
                a,
                b,
                r,
            } => {
                let (va, vb, vr) = (v(a), v(b), v(r));
                // Compute an exact-sign/exact-zero error term in x16: exact(op(a, b)) - r.
                match op {
                    Arith::Add | Arith::Sub => {
                        let rhs = if op == Arith::Sub {
                            self.emit(unary(Unary::Fneg, V5, vb));
                            V5
                        } else {
                            vb
                        };
                        if single {
                            self.emit(dfloat(Float::Fadd, V4, va, rhs));
                            self.two_sum(va, rhs, V4, V3);
                            self.emit_all(&[
                                dfloat(Float::Fsub, V2, V4, vr),
                                dfloat(Float::Fadd, V3, V2, V3),
                                fmov_from_v(X, X16, V3),
                            ]);
                        } else {
                            self.two_sum(va, rhs, vr, V3);
                            self.emit(fmov_from_v(X, X16, V3));
                        }
                    }
                    Arith::Mul => {
                        self.emit_all(&[fnmsub(V3, va, vb, vr), fmov_from_v(X, X16, V3)]);
                    }
                    Arith::Div => {
                        self.emit_all(&[
                            fmsub(V3, vr, vb, va),
                            fmov_from_v(X, X16, V3),
                            fmov_from_v(X, X17, vb),
                            and_imm(X, X17, X17, 1 << 63),
                            eor(X, X16, X16, X17, Lsl, 0),
                        ]);
                    }
                }
                // Branchless C1 = (error != 0) && (sign(r) != sign(error)).
                self.emit_all(&[
                    lsl_imm(X, X17, X16, 1),
                    cmp_imm(X, X17, 0, false),
                    cset(W, X0, Cond::Ne),
                    fmov_from_v(X, X17, vr),
                    eor(X, X17, X17, X16, Lsl, 0),
                    lsr_imm(X, X17, X17, 63),
                    and(W, X17, X17, X0, Lsl, 0),
                    bfi(W, status, X17, 9, 1),
                ]);
            }
            StatusRecipe::C1Store { reg } => {
                self.emit_all(&[
                    unary(Unary::Narrow, V2, v(reg)),
                    unary(Unary::Widen, V2, V2),
                    unary(Unary::Fabs, V2, V2),
                    unary(Unary::Fabs, V3, v(reg)),
                    fcmp(V2, V3),
                    cset(W, X16, Cond::Gt),
                    bfi(W, status, X16, 9, 1),
                ]);
            }
            StatusRecipe::Compare {
                a,
                b,
                a_narrow,
                b_narrow,
            } => {
                self.emit(fcmp(v(a), v(b)));
                if !(a_narrow && b_narrow) {
                    let decided = self.asm.label();
                    self.asm.b_cond(Cond::Ne, decided);
                    if !a_narrow {
                        self.emit(dup_high(V2, v(a)));
                    } else {
                        self.emit(vzero(false, V2));
                    }
                    if !b_narrow {
                        self.emit(dup_high(V3, v(b)));
                    } else {
                        self.emit(vzero(false, V3));
                    }
                    self.emit(fcmp(V2, V3));
                    self.asm.bind(decided);
                }
                self.emit_all(&[
                    cset(W, X16, Cond::Eq),
                    cset(W, X17, Cond::Mi),
                    movz(W, X2, (C0 | C1 | C2 | C3) as u16, 0),
                    bic(W, status, status, X2, Lsl, 0),
                    orr(W, status, status, X16, Lsl, 14),
                    orr(W, status, status, X17, Lsl, 8),
                ]);
            }
        }
    }

    /// What cached instruction `x` does once its values are in host
    /// registers; whether it records the instruction pointer and opcode, and
    /// its integer path if any. C1 need not be
    /// computed when `c1_dead`.
    pub(super) fn pair_body(
        &mut self,
        x: X87,
        bail: Label,
        c1_dead: bool,
        can_keep_nzcv: bool,
    ) -> (bool, Option<Generic>) {
        let mut generic = None;
        match x.fast {
            Fast::Leaf(m) => {
                self.pair_leaf(m, x, bail);
                return (false, None);
            }
            Fast::Load80 => {
                let to = self.x87_alloc();
                self.pair_m80(false, bail);
                let (zero, done) = self.pair_from_extended(X0, X1, to, false, None, bail);
                self.asm.bind(zero);
                self.pair_zero(X1, to, bail);
                self.asm.bind(done);
                self.x87.model.push();
                self.x87_set(0, to, false, false, false);
                self.set_c1_zero();
            }
            Fast::Store80 => {
                self.pair_to_extended(self.x87.model.reg(0), X0, X1);
                self.pair_m80(true, bail);
                self.x87_pop();
                self.set_c1_zero();
            }
            Fast::Wait | Fast::LoadControl | Fast::StoreControl | Fast::StoreStatus => {
                if x.fast == Fast::StoreStatus {
                    self.x87_status();
                }
                let metadata = self.x87_body(x, bail);
                if x.fast == Fast::LoadControl {
                    self.x87.guarded = false;
                    self.emit(mov(W, X8, X0));
                }
                return (metadata, None);
            }
            Fast::Load(Source::St(index)) => {
                self.x87_push_copy(index);
                self.set_c1_zero();
            }
            Fast::Load(source) => {
                let to = self.x87_alloc();
                self.memory_bounded(source, v(to), (LOW, SPAN), true, bail);
                self.x87.model.push();
                let f32_exact = matches!(source, Source::F32 | Source::I16);
                self.x87_set(0, to, true, f32_exact, f32_exact);
                self.set_c1_zero();
            }
            Fast::Constant(one) => {
                let to = self.x87_alloc();
                if one {
                    self.emit_all(&[movz(X, X16, 0x3ff0, 48), fmov_to_v(X, v(to), X16)]);
                } else {
                    self.emit(vzero(false, v(to)));
                }
                self.x87.model.push();
                self.x87_set(0, to, true, true, true);
                self.set_c1_zero();
            }
            Fast::Store {
                width,
                integer,
                pop,
            } => self.pair_store(width, integer, pop, bail, c1_dead && self.x87.pe),
            Fast::StoreSt { index, pop } => {
                self.x87_copy(index, 0);
                self.set_c1_zero();
                if pop {
                    self.x87_pop();
                }
            }
            Fast::Arith {
                op,
                dest,
                source,
                reverse,
                pop,
            } => generic = Some(self.pair_arith(op, dest, source, reverse, pop, bail, c1_dead)),
            Fast::Compare { source, pops } => {
                if x.flag_compare().is_some() {
                    self.pair_fcomi(source, pops, can_keep_nzcv);
                } else {
                    self.pair_compare(source, pops, bail);
                }
            }
            Fast::Exchange(index) => {
                self.x87_exchange(index);
                self.set_c1_zero();
            }
            Fast::Negate | Fast::Absolute => {
                let from = self.x87.model.reg(0);
                let to = self.x87_alloc();
                if x.fast == Fast::Negate {
                    // Pair slots hold only zeros, normals (exponents in [64..2045])
                    // and infinities; `pair_from_extended` and `memory_bounded`
                    // reject NaNs, so `fneg v.2d` matches x86 `fchs` even under
                    // FPCR.AH=1. Switch to bitwise EOR if NaNs are ever admitted.
                    self.emit(vfneg2d(v(to), v(from)));
                } else {
                    // Both lanes take the sign of the high one off.
                    self.emit_all(&[
                        fmov_from_v(X, X16, v(from)),
                        and_imm(X, X16, X16, 1 << 63),
                        vdup(Arr::D2, V0, X16),
                        vlogic(Logic::Eor, true, v(to), v(from), V0),
                    ]);
                }
                let narrow = self.x87_narrow(from);
                let single_exact = self.x87_single_exact(from);
                let f32_normal = self.x87_f32_normal(from);
                self.x87_set(0, to, narrow, single_exact, f32_normal);
                self.set_c1_zero();
            }
            Fast::Round | Fast::Sqrt | Fast::Scale | Fast::Examine => unreachable!("not cached"),
        }
        (true, generic)
    }

    /// Publish the run's x87 image around its arithmetic leaf, keeping the run open.
    fn pair_leaf(&mut self, m: crate::translate::front::tags::Mnemonic, x: X87, bail: Label) {
        self.x87_publish(self.x87.model, X13);
        if self.vector.dirty != 0 {
            self.emit(msr_nzcv(super::X4));
            self.flush_simd();
            self.emit(mrs_nzcv(super::X4));
        }
        self.x87_leaf_call(m, x, bail);
    }

    pub(super) fn x87_leaf_call(
        &mut self,
        m: crate::translate::front::tags::Mnemonic,
        x: X87,
        bail: Label,
    ) {
        use crate::encode::Index::{Offset, Post, Pre};
        let code = match m {
            crate::translate::front::tags::Mnemonic::Fsin => {
                crate::translate::front::tags::Code::Fsin
            }
            crate::translate::front::tags::Mnemonic::Fcos => {
                crate::translate::front::tags::Code::Fcos
            }
            crate::translate::front::tags::Mnemonic::Fsincos => {
                crate::translate::front::tags::Code::Fsincos
            }
            crate::translate::front::tags::Mnemonic::Fptan => {
                crate::translate::front::tags::Code::Fptan
            }
            crate::translate::front::tags::Mnemonic::Fpatan => {
                crate::translate::front::tags::Code::Fpatan
            }
            crate::translate::front::tags::Mnemonic::F2xm1 => {
                crate::translate::front::tags::Code::F2xm1
            }
            crate::translate::front::tags::Mnemonic::Fyl2x => {
                crate::translate::front::tags::Code::Fyl2x
            }
            crate::translate::front::tags::Mnemonic::Fyl2xp1 => {
                crate::translate::front::tags::Code::Fyl2xp1
            }
            crate::translate::front::tags::Mnemonic::Fscale => {
                crate::translate::front::tags::Code::Fscale
            }
            crate::translate::front::tags::Mnemonic::Fprem => {
                crate::translate::front::tags::Code::Fprem
            }
            _ => crate::translate::front::tags::Code::Fprem1,
        };
        let sp = Reg::new(31);
        self.emit_all(&[
            stp(X, Pre, super::X4, X5, sp, -48),
            stp(X, Offset, super::super::X9, super::super::X10, sp, 16),
            stp(X, Offset, super::super::X11, super::super::X12, sp, 32),
        ]);
        self.emit(mov(X, X0, X5));
        self.mov_imm(X1, code as u32);
        self.mov_imm(X2, self.trace.insts[self.index].pc);
        self.mov_imm(X3, u32::from(x.opcode.unwrap()));
        let call = adv_cpu_core::floating::x87_leaf as *const () as u64;
        self.emit(movz(X, X16, call as u16, 0));
        for shift in [16, 32, 48] {
            self.emit(movk(X, X16, (call >> shift) as u16, shift));
        }
        self.emit(blr(X16));
        self.emit_all(&[
            ldp(X, Offset, super::super::X11, super::super::X12, sp, 32),
            ldp(X, Offset, super::super::X9, super::super::X10, sp, 16),
            ldp(X, Post, super::X4, X5, sp, 48),
        ]);
        self.asm.cbz(W, true, X0, bail);
        self.x87.model = super::cache::Model::default();
        self.x87.guarded = false;
        self.vector = super::super::simd::Vector::default();
        self.emit_all(&[
            ldrh(X13, X5, runtime::X87_STATUS),
            ldrh(X8, X5, runtime::X87_CONTROL),
            ubfx(W, super::X15, X13, 11, 3),
        ]);
    }

    /// A ten-byte operand uses one page and two exact-width accesses.
    fn pair_m80(&mut self, store: bool, bail: Label) {
        let (fail, ready) = (self.asm.label(), self.asm.label());
        self.emit_all(&[
            add_imm(W, X16, super::X6, 9, false),
            eor(W, X16, X16, super::X6, Lsl, 0),
        ]);
        self.asm.tbz(true, X16, 12, bail);
        if self.checking {
            self.emit(msr_nzcv(super::X4));
            self.checked_base(super::X6, store, false, X2, fail);
            self.emit(mrs_nzcv(super::X4));
        } else {
            self.emit(mov(X, X2, self.data_view()));
        }
        self.emit(add_imm(W, X3, super::X6, 8, false));
        self.site();
        self.emit(if store {
            str_reg(X, X0, X2, super::X6, false)
        } else {
            ldr_reg(X, X0, X2, super::X6, false)
        });
        self.site();
        self.emit(if store {
            str_narrow(Narrow::Half, X1, X2, X3)
        } else {
            ldr_narrow(Narrow::Half, X1, X2, X3)
        });
        self.asm.b(ready);
        self.asm.bind(fail);
        self.emit(mrs_nzcv(super::X4));
        self.asm.b(bail);
        self.asm.bind(ready);
    }

    /// ST(i) = the new value in host register `n`.
    fn x87_set(&mut self, i: u8, n: u8, narrow: bool, single_exact: bool, f32_normal: bool) {
        self.x87.model.set(i, super::cache::Slot::Dirty(n));
        self.x87_written(n, narrow, single_exact, f32_normal);
    }

    fn pair_store(&mut self, width: u8, integer: bool, pop: bool, bail: Label, skip: bool) {
        let n = self.x87.model.reg(0);
        if width == 4 && !integer && self.x87_f32_normal(n) {
            // Known exact binary32 zero or normal: narrowing is exact under every
            // rounding mode and never raises PE, UE, or OE.
            self.emit_all(&[unary(Unary::Narrow, V0, v(n)), fmov_from_v(W, X2, V0)]);
            if !skip {
                self.set_c1_zero();
            } else {
                self.x87.model.status_recipe = StatusRecipe::Materialized;
            }
            self.x87_store_access(width);
            if pop {
                self.x87_pop();
            }
            return;
        }
        // With PE proven, a narrow binary32 store leaves C1 to a recipe.
        let defer = !skip && self.x87.pe && width == 4 && !integer && self.x87_narrow(n);
        let skip = skip || defer;
        if skip && (width != 8 || integer || !self.x87_narrow(n)) {
            // Even sticky PE must be masked; for floats the fast result
            // also needs round-to-nearest when the store can lose bits.
            if !integer {
                self.emit(ubfx(W, X16, X8, 10, 2));
                self.asm.cbz(W, true, X16, bail);
            }
            self.x87_require_bit(X8, 5, bail);
        }
        if width == 8 && !integer {
            // The high lane is the value rounded to nearest; a low lane
            // that is not zero makes it inexact, rounded up when its sign
            // differs.
            self.emit(fmov_from_v(X, X2, v(n)));
            if !skip && !self.x87_narrow(n) {
                self.emit_all(&[
                    vumov(3, X16, v(n), 1),
                    lsl_imm(X, X17, X16, 1),
                    cmp_imm(X, X17, 0, false),
                    cset(W, X3, Cond::Ne),
                    eor(X, X17, X16, X2, Lsl, 0),
                    lsr_imm(X, X7, X17, 63),
                ]);
                self.store_rounding(width);
                self.store_flags(bail);
                self.x87.model.status_recipe = StatusRecipe::Materialized;
            } else if !skip {
                self.set_c1_zero();
            } else {
                self.x87.model.status_recipe = StatusRecipe::Materialized;
            }
        } else {
            // The sticky double: the top 53 bits of the value, the lowest
            // ORed with the rest. A low lane of the other sign takes one
            // unit off the high lane's magnitude.
            let sticky = !self.x87_narrow(n);
            if !sticky {
                self.emit(vmov(false, V0, v(n)));
            } else {
                self.emit_all(&[
                    fmov_from_v(X, X16, v(n)),
                    vumov(3, X17, v(n), 1),
                    lsl_imm(X, X0, X17, 1),
                    cmp_imm(X, X0, 0, false),
                    cset(W, X3, Cond::Ne),
                    eor(X, X0, X17, X16, Lsl, 0),
                    lsr_imm(X, X0, X0, 63),
                    and(W, X0, X0, X3, Lsl, 0),
                    sub(X, X16, X16, X0, Lsl, 0),
                    orr(X, X16, X16, X3, Lsl, 0),
                    fmov_to_v(X, V0, X16),
                ]);
            }
            self.store_sticky(width, integer, bail, !skip, sticky, true);
            if !skip {
                self.store_flags(bail);
            }
            self.x87.model.status_recipe = if defer {
                StatusRecipe::C1Store { reg: n }
            } else {
                StatusRecipe::Materialized
            };
        }
        self.x87_store_access(width);
        if pop {
            self.x87_pop();
        }
    }

    fn pair_compare(&mut self, source: Source, pops: u8, bail: Label) {
        let a = self.operand(0);
        if let Source::St(i) = source {
            let b = self.operand(i);
            self.x87.model.status_recipe = StatusRecipe::Compare {
                a: a.reg.expect("ST(0) is resident"),
                b: b.reg.expect("ST(i) is resident"),
                a_narrow: a.narrow,
                b_narrow: b.narrow,
            };
            if pops == 2 {
                self.x87_free(1);
            }
            for _ in 0..pops {
                self.x87_pop();
            }
            return;
        }
        self.memory_bounded(source, V1, (1, 2045), true, bail);
        let b = Operand {
            high: V1,
            reg: None,
            narrow: true,
            single_exact: matches!(source, Source::F32 | Source::I16),
            f32_normal: matches!(source, Source::F32 | Source::I16),
        };
        // The high lanes order the values unless equal; the low ones then.
        self.emit(fcmp(a.high, b.high));
        if !(a.narrow && b.narrow) {
            let decided = self.asm.label();
            self.asm.b_cond(Cond::Ne, decided);
            self.low(a, V2);
            self.low(b, V3);
            self.emit(fcmp(V2, V3));
            self.asm.bind(decided);
        }
        self.emit_all(&[
            cset(W, X16, Cond::Eq),
            cset(W, X17, Cond::Mi),
            movz(W, X2, (C0 | C1 | C2 | C3) as u16, 0),
            bic(W, X13, X13, X2, Lsl, 0),
            orr(W, X13, X13, X16, Lsl, 14),
            orr(W, X13, X13, X17, Lsl, 8),
        ]);
        self.x87.model.status_recipe = StatusRecipe::Materialized;
        if pops == 2 {
            self.x87_free(1);
        }
        for _ in 0..pops {
            self.x87_pop();
        }
    }

    /// Native `fcomi`/`fucomi`/`fcomip`/`fucomip` inside an x87 run (A64-FLAG-6).
    ///
    /// Resident pair slots hold no NaNs, so comparisons are always ordered, clear `OF`/`SF`/`AF`/`PF`, and preserve `SW.C1`.
    fn pair_fcomi(&mut self, source: Source, pops: u8, can_keep_nzcv: bool) {
        let Source::St(i) = source else {
            unreachable!("fcomi only compares registers");
        };
        let a = self.operand(0);
        let b = self.operand(i);
        self.emit(fcmp(a.high, b.high));
        if !(a.narrow && b.narrow) {
            let decided = self.asm.label();
            self.asm.b_cond(Cond::Ne, decided);
            self.low(a, V2);
            self.low(b, V3);
            self.emit(fcmp(V2, V3));
            self.asm.bind(decided);
        }
        self.emit_all(&[
            movz(W, super::super::X10, 1, 0),
            movz(W, super::super::X11, 0, 0),
        ]);
        if self.features.flagm2 {
            self.emit(AXFLAG);
            if can_keep_nzcv {
                self.x87.nzcv_in_host = true;
            } else {
                self.emit(mrs_nzcv(super::X4));
            }
        } else {
            self.emit_all(&[
                mrs_nzcv(super::X4),
                and_imm(W, super::X4, super::X4, 0x7fff_ffff),
            ]);
        }
        if pops == 1 {
            self.x87_pop();
        }
    }

    /// The low lane of `operand` as a scalar in `d`.
    fn low(&mut self, operand: Operand, d: VReg) {
        match operand.reg {
            Some(n) if !operand.narrow => self.emit(dup_high(d, v(n))),
            _ => self.emit(vzero(false, d)),
        }
    }

    /// Caches whether w8's control word matches in its unused bit 16.
    /// Generic arithmetic reloads w8 and refreshes the bit before rejoining.
    pub(super) fn pair_control(&mut self) {
        let Some(control) = self.facts.control().map(u32::from) else {
            return;
        };
        self.x87.guarded = true;
        if control >> 12 != 0 {
            self.emit(sub_imm(W, X16, X8, control >> 12, true));
            self.emit(sub_imm(W, X16, X16, control & 0xfff, false));
        } else {
            self.emit(sub_imm(W, X16, X8, control, false));
        }
        // Cyclic runs restore the cached bit with the word; only the low
        // half (the architectural word) decides a fresh comparison.
        self.emit_all(&[
            tst_imm(W, X16, 0xffff),
            cset(W, X16, Cond::Eq),
            bfi(W, X8, X16, 16, 1),
        ]);
    }

    pub(super) fn pair_precision(&self) -> bool {
        self.facts.control().and_then(precision).is_some()
    }

    fn pair_guard(&mut self, to: Label) {
        if self.x87.control_stable {
            return;
        }
        if !self.x87.guarded {
            self.pair_control();
        }
        self.x87_require_bit(X8, 16, to);
    }

    #[allow(clippy::too_many_arguments)]
    fn pair_arith(
        &mut self,
        op: Arith,
        dest: u8,
        source: Source,
        reverse: bool,
        pop: bool,
        bail: Label,
        c1_dead: bool,
    ) -> Generic {
        let d = self.operand(dest);
        let s = match source {
            Source::St(i) => self.operand(i),
            source => {
                // In the range of the values a run holds, so that error terms stay exact.
                self.memory_bounded(source, V1, (LOW, SPAN), false, bail);
                let f32_exact = matches!(source, Source::F32 | Source::I16);
                Operand {
                    high: V1,
                    reg: None,
                    narrow: true,
                    single_exact: f32_exact,
                    f32_normal: f32_exact,
                }
            }
        };
        let to = self.x87_alloc();
        let precision = self.facts.control().and_then(precision);
        // A deferred C1 recomputes from its operands: a memory operand
        // moves to a free host register the recipe then holds.
        let s = match self.x87_spare(1 << to) {
            Some(n)
                if s.reg.is_none()
                    && self.x87.pe
                    && matches!(precision, Some(Precision::Single | Precision::Double)) =>
            {
                self.emit(vmov(true, v(n), s.high));
                Operand {
                    high: v(n),
                    reg: Some(n),
                    ..s
                }
            }
            _ => s,
        };
        let (label, join) = (self.asm.label(), self.asm.label());
        let (a, b) = if reverse { (s, d) } else { (d, s) };
        let f32_normal = match precision {
            Some(Precision::Single) => self.pair_double(op, a, b, to, label, c1_dead, true),
            Some(Precision::Double) => self.pair_double(op, a, b, to, label, c1_dead, false),
            Some(Precision::Extended) => {
                self.pair_extended(op, a, b, to, label, c1_dead);
                self.x87.model.status_recipe = StatusRecipe::Materialized;
                false
            }
            None => {
                self.x87.model.status_recipe = StatusRecipe::Materialized;
                self.asm.b(label);
                false
            }
        };
        self.asm.bind(join);
        let deferred =
            matches!(self.x87.model.status_recipe, StatusRecipe::C1Round { r, .. } if r == to);
        let narrow = matches!(precision, Some(Precision::Single | Precision::Double));
        let single_exact = precision == Some(Precision::Single);
        self.x87_set(dest, to, narrow, single_exact, f32_normal);
        if pop {
            self.x87_pop();
        }
        Generic {
            label,
            join,
            op,
            reverse,
            dest: d.reg.expect("the destination is a register"),
            source: s.reg,
            to,
            deferred,
            narrow,
            single_exact,
            f32_normal,
        }
    }

    /// Precision 53, or 24 when `single`: narrow operands, one rounding,
    /// the error from the residual, then for 24 the significand rounded.
    /// When `single` and both operands are exact binary32 zeros/normals,
    /// executes directly in single precision with an exponent guard so x87's
    /// 15-bit exponent and subnormal boundary stay exact.
    /// Returns whether the result is statically guaranteed to be an exact
    /// binary32 zero or normal (`f32_normal`). Falls through to the join.
    #[allow(clippy::too_many_arguments)]
    fn pair_double(
        &mut self,
        op: Arith,
        a: Operand,
        b: Operand,
        to: u8,
        generic: Label,
        c1_dead: bool,
        single: bool,
    ) -> bool {
        self.pair_guard(generic);
        let float = match op {
            Arith::Add => Float::Fadd,
            Arith::Sub => Float::Fsub,
            Arith::Mul => Float::Fmul,
            Arith::Div => Float::Fdiv,
        };
        let r = v(to);
        let skip = c1_dead && self.x87.pe;
        let can_defer_c1 = !skip
            && self.x87.pe
            && a.reg.is_some()
            && b.reg.is_some()
            && a.narrow
            && b.narrow
            && (!single || (a.single_exact && b.single_exact));
        if single && a.f32_normal && b.f32_normal && (skip || can_defer_c1) {
            // Exact binary32 operands under PC24 with PE already set: compute
            // in single precision and guard biased f32 exponent in [2..=254]
            // (rejecting subnormal/min-normal boundary {0, 1} and Inf/NaN 255
            // to `generic`, preserving x87's 15-bit extended exponent).
            let (zero, join) = (self.asm.label(), self.asm.label());
            self.emit_all(&[
                unary(Unary::Narrow, V0, a.high),
                unary(Unary::Narrow, V1, b.high),
                sfloat(float, r, V0, V1),
                fmov_from_v(W, X16, r),
                lsl_imm(W, X17, X16, 1),
            ]);
            self.asm.cbz(W, false, X17, zero);
            self.emit_all(&[
                ubfx(W, X17, X16, 23, 8),
                sub_imm(W, X17, X17, 2, false),
                cmp_imm(W, X17, 252, false),
            ]);
            self.asm.b_cond(Cond::Hi, generic);
            // Scalar FCVT Dd, Sn clears d[1] under FPCR.NEP = 0.
            self.emit(unary(Unary::Widen, r, r));
            self.asm.b(join);
            self.asm.bind(zero);
            self.exact_zero(op, a, b, generic);
            self.emit(unary(Unary::Widen, r, r));
            self.asm.bind(join);
            self.x87.model.status_recipe = if can_defer_c1 {
                StatusRecipe::C1Round {
                    op,
                    single: true,
                    a: a.reg.expect("resident operand"),
                    b: b.reg.expect("resident operand"),
                    r: to,
                }
            } else {
                StatusRecipe::Materialized
            };
            return true;
        }
        match (a.narrow, b.narrow) {
            (true, true) => {}
            (false, true) => self.emit(vumov(3, X16, a.high, 1)),
            (true, false) => self.emit(vumov(3, X16, b.high, 1)),
            (false, false) => self.emit_all(&[
                vumov(3, X16, a.high, 1),
                vumov(3, X17, b.high, 1),
                orr(X, X16, X16, X17, Lsl, 0),
            ]),
        }
        if !(a.narrow && b.narrow) {
            self.emit(lsl_imm(X, X16, X16, 1));
            self.asm.cbz(X, true, X16, generic);
        }
        if single {
            match (a.single_exact, b.single_exact) {
                (true, true) => {}
                (false, true) => {
                    self.emit_all(&[
                        fmov_from_v(X, X16, a.high),
                        and_imm(X, X16, X16, SINGLE_TAIL),
                    ]);
                    self.asm.cbz(X, true, X16, generic);
                }
                (true, false) => {
                    self.emit_all(&[
                        fmov_from_v(X, X16, b.high),
                        and_imm(X, X16, X16, SINGLE_TAIL),
                    ]);
                    self.asm.cbz(X, true, X16, generic);
                }
                (false, false) => {
                    self.emit_all(&[
                        fmov_from_v(X, X16, a.high),
                        fmov_from_v(X, X17, b.high),
                        orr(X, X16, X16, X17, Lsl, 0),
                        and_imm(X, X16, X16, SINGLE_TAIL),
                    ]);
                    self.asm.cbz(X, true, X16, generic);
                }
            }
        }
        let (zero, exact, join) = (self.asm.label(), self.asm.label(), self.asm.label());
        let round = if single { self.asm.label() } else { join };
        self.emit(dfloat(float, r, a.high, b.high));
        // Rounding to 24 bits may carry into the next binade.
        let span = if single { SPAN - 1 } else { SPAN };
        self.pair_range(r, zero, (LOW, span), generic);
        if skip || can_defer_c1 {
            if single {
                self.pair_single(r, join, true, true);
            }
            self.asm.b(join);
            self.asm.bind(zero);
            self.exact_zero(op, a, b, generic);
            self.asm.bind(join);
            self.x87.model.status_recipe = if can_defer_c1 {
                StatusRecipe::C1Round {
                    op,
                    single,
                    a: a.reg.expect("resident operand"),
                    b: b.reg.expect("resident operand"),
                    r: to,
                }
            } else {
                StatusRecipe::Materialized
            };
            return false;
        }
        self.x87.model.status_recipe = StatusRecipe::Materialized;
        if c1_dead {
            self.asm.tbz(true, X13, 5, round);
        }
        // x16 the bits of the error, whose sign is that of exact - rounded.
        match op {
            Arith::Add | Arith::Sub => {
                let b = if op == Arith::Sub {
                    self.emit(unary(Unary::Fneg, V5, b.high));
                    V5
                } else {
                    b.high
                };
                self.two_sum(a.high, b, r, V3);
                self.emit(fmov_from_v(X, X16, V3));
            }
            Arith::Mul => self.emit_all(&[fnmsub(V3, a.high, b.high, r), fmov_from_v(X, X16, V3)]),
            Arith::Div => self.emit_all(&[
                fmsub(V3, r, b.high, a.high),
                fmov_from_v(X, X16, V3),
                fmov_from_v(X, X17, b.high),
                and_imm(X, X17, X17, 1 << 63),
                eor(X, X16, X16, X17, Lsl, 0),
            ]),
        }
        self.emit(lsl_imm(X, X17, X16, 1));
        self.asm.cbz(X, false, X17, exact);
        self.inexact(r, c1_dead);
        self.asm.b(round);
        self.asm.bind(exact);
        if !c1_dead {
            self.clear_c1();
        }
        if single {
            self.asm.bind(round);
            self.pair_single(r, join, c1_dead, false);
        }
        self.asm.b(join);
        self.asm.bind(zero);
        self.exact_zero(op, a, b, generic);
        if !c1_dead {
            self.clear_c1();
        }
        self.asm.bind(join);
        false
    }

    /// Rounds the significand of the double in `r` to 24 bits, to nearest
    /// even; a change sets PE and, unless `c1_dead`, C1 if it grew. Uses
    /// x0, x1, x3 and x17.
    fn pair_single(&mut self, r: VReg, join: Label, c1_dead: bool, skip: bool) {
        self.emit(fmov_from_v(X, X0, r));
        if !skip {
            self.emit(and_imm(X, X3, X0, SINGLE_TAIL));
            self.asm.cbz(X, false, X3, join);
        }
        self.mov_imm(X1, (1 << 28) - 1);
        self.emit_all(&[
            ubfx(X, X17, X0, 29, 1),
            add(X, X1, X0, X1, Lsl, 0),
            add(X, X1, X1, X17, Lsl, 0),
            and_imm(X, X1, X1, !SINGLE_TAIL),
        ]);
        if !skip {
            self.emit(orr_imm(W, X13, X13, u64::from(PE)));
        }
        if !c1_dead {
            self.emit_all(&[
                cmp(X, X1, X0, Lsl, 0),
                cset(W, X17, Cond::Hi),
                bfi(W, X13, X17, 9, 1),
            ]);
        }
        self.emit(fmov_to_v(X, r, X1));
    }

    /// Sets PE and, unless `c1_dead`, C1 from the error bits in x16 and
    /// the result's sign in `r`; uses x17.
    fn inexact(&mut self, r: VReg, c1_dead: bool) {
        self.emit(orr_imm(W, X13, X13, u64::from(PE)));
        if !c1_dead {
            self.emit_all(&[
                fmov_from_v(X, X17, r),
                eor(X, X17, X17, X16, Lsl, 0),
                lsr_imm(X, X17, X17, 63),
                bfi(W, X13, X17, 9, 1),
            ]);
        }
    }

    /// TwoSum: `s` = a + b rounded, `e` the exact rest; uses d0.
    fn two_sum(&mut self, a: VReg, b: VReg, s: VReg, e: VReg) {
        crate::translate::lower::fp_class::two_sum_error(self.asm, a, b, s, e, V0);
    }

    /// Branches to `zero` for a zero in `r`, else to `out` unless its
    /// biased exponent is within `bounds`; leaves its bits in x16 and the
    /// exponent in w7.
    fn pair_range(&mut self, r: VReg, zero: Label, bounds: (u32, u32), out: Label) {
        self.emit_all(&[fmov_from_v(X, X16, r), lsl_imm(X, X17, X16, 1)]);
        self.asm.cbz(X, false, X17, zero);
        self.emit_all(&[
            ubfx(X, X7, X16, 52, 11),
            sub_imm(W, X17, X7, bounds.0, false),
            cmp_imm(W, X17, bounds.1, false),
        ]);
        self.asm.b_cond(Cond::Hi, out);
    }

    /// A zero result is exact unless a product or quotient underflowed.
    fn exact_zero(&mut self, op: Arith, a: Operand, b: Operand, generic: Label) {
        match op {
            Arith::Add | Arith::Sub => {}
            Arith::Mul => {
                let ok = self.asm.label();
                self.emit(fcmp_zero(a.high));
                self.asm.b_cond(Cond::Eq, ok);
                self.emit(fcmp_zero(b.high));
                self.asm.b_cond(Cond::Ne, generic);
                self.asm.bind(ok);
            }
            Arith::Div => {
                // A zero over an infinity is exact too, but deferred C1
                // recomputes its error as zero times infinity.
                self.emit(fcmp_zero(a.high));
                self.asm.b_cond(Cond::Ne, generic);
                self.emit_all(&[
                    fmov_from_v(X, X16, b.high),
                    lsl_imm(X, X16, X16, 1),
                    movz(X, X17, 0xffe0, 48),
                    cmp(X, X16, X17, Lsl, 0),
                ]);
                self.asm.b_cond(Cond::Eq, generic);
            }
        }
    }

    /// Precision 64. `H + t` approximates the exact result; x3 is zero
    /// when it is exact. Falls through to the join.
    fn pair_extended(
        &mut self,
        op: Arith,
        a: Operand,
        b: Operand,
        to: u8,
        generic: Label,
        c1_dead: bool,
    ) {
        self.pair_guard(generic);
        let (al, bl) = (
            (!a.narrow).then(|| {
                self.low(a, V2);
                V2
            }),
            (!b.narrow).then(|| {
                self.low(b, V3);
                V3
            }),
        );
        // The low lanes are known zero, or x3 tells.
        let known = al.is_none() && bl.is_none() && op != Arith::Div;
        match (al, bl) {
            (None, None) => {}
            (Some(l), None) | (None, Some(l)) => {
                self.emit_all(&[fmov_from_v(X, X3, l), lsl_imm(X, X3, X3, 1)]);
            }
            (Some(_), Some(_)) => self.emit_all(&[
                fmov_from_v(X, X3, V2),
                fmov_from_v(X, X17, V3),
                orr(X, X3, X3, X17, Lsl, 0),
                lsl_imm(X, X3, X3, 1),
            ]),
        }
        // H in `high`, t in d5; d4 holds the first rounded result, the
        // sum's for a zero.
        let high = match op {
            Arith::Mul => {
                self.emit_all(&[
                    dfloat(Float::Fmul, V4, a.high, b.high),
                    fnmsub(V5, a.high, b.high, V4),
                ]);
                match (al, bl) {
                    (None, None) => {}
                    (Some(al), None) => self.emit(fmadd(V5, al, b.high, V5)),
                    (None, Some(bl)) => self.emit(fmadd(V5, a.high, bl, V5)),
                    (Some(al), Some(bl)) => self.emit_all(&[
                        dfloat(Float::Fmul, V6, a.high, bl),
                        fmadd(V6, al, b.high, V6),
                        dfloat(Float::Fadd, V5, V5, V6),
                    ]),
                }
                V4
            }
            Arith::Add | Arith::Sub => {
                let (bh, bl) = if op == Arith::Sub {
                    self.emit(unary(Unary::Fneg, V6, b.high));
                    if let Some(bl) = bl {
                        self.emit(unary(Unary::Fneg, bl, bl));
                    }
                    (V6, bl)
                } else {
                    (b.high, bl)
                };
                self.emit(dfloat(Float::Fadd, V4, a.high, bh));
                self.two_sum(a.high, bh, V4, V5);
                let m = match (al, bl) {
                    (None, None) => None,
                    (Some(l), None) | (None, Some(l)) => Some(l),
                    (Some(al), Some(bl)) => {
                        self.emit(dfloat(Float::Fadd, al, al, bl));
                        Some(al)
                    }
                };
                match m {
                    None => V4,
                    Some(m) => {
                        // TwoSum(s, e + m) into d6 and d5.
                        self.emit_all(&[
                            dfloat(Float::Fadd, V5, V5, m),
                            dfloat(Float::Fadd, V6, V4, V5),
                        ]);
                        self.two_sum(V4, V5, V6, V3);
                        self.emit(vmov(false, V5, V3));
                        V6
                    }
                }
            }
            Arith::Div => {
                self.emit_all(&[
                    dfloat(Float::Fdiv, V4, a.high, b.high),
                    fmsub(V5, V4, b.high, a.high),
                    fmov_from_v(X, X17, V5),
                ]);
                if al.is_none() && bl.is_none() {
                    self.emit(lsl_imm(X, X3, X17, 1));
                } else {
                    self.emit(orr(X, X3, X3, X17, Lsl, 1));
                }
                if let Some(al) = al {
                    self.emit(dfloat(Float::Fadd, V5, V5, al));
                }
                if let Some(bl) = bl {
                    self.emit(fmsub(V5, V4, bl, V5));
                }
                self.emit(dfloat(Float::Fdiv, V5, V5, b.high));
                V4
            }
        };
        let r = v(to);
        let (zero, aligned, join) = (self.asm.label(), self.asm.label(), self.asm.label());
        self.pair_range(high, zero, (WIDE_LOW, WIDE_SPAN), generic);
        // Below a power of two the grid is finer: the integer path.
        self.emit(tst_imm(X, X16, FRACTION));
        self.asm.b_cond(Cond::Ne, aligned);
        self.emit_all(&[fmov_from_v(X, X17, V5), lsl_imm(X, X0, X17, 1)]);
        self.asm.cbz(X, false, X0, aligned);
        self.emit_all(&[eor(X, X17, X17, X16, Lsl, 0), cmp_imm(X, X17, 0, false)]);
        self.asm.b_cond(Cond::Mi, generic);
        self.asm.bind(aligned);
        // M = 1.5 * 2^(e - 11) rounds t to the multiples of 2^(e - 63);
        // d2 the rounded t, d0 the rest.
        self.emit_all(&[
            sub_imm(X, X17, X7, 11, false),
            lsl_imm(X, X17, X17, 52),
            orr_imm(X, X17, X17, 1 << 51),
            fmov_to_v(X, V0, X17),
            dfloat(Float::Fadd, V2, V5, V0),
            dfloat(Float::Fsub, V2, V2, V0),
            dfloat(Float::Fsub, V0, V5, V2),
            dfloat(Float::Fadd, r, high, V2),
            dfloat(Float::Fsub, V3, r, high),
            dfloat(Float::Fsub, V3, V2, V3),
            vins(3, r, 1, V3, 0),
            fmov_from_v(X, X16, V0),
        ]);
        let (certain, exact) = (self.asm.label(), self.asm.label());
        let skip = c1_dead && self.x87.pe;
        if !known {
            self.asm.cbz(X, false, X3, certain);
            // An approximate rest near half a unit could round either way.
            self.emit_all(&[
                and_imm(X, X17, X16, !(1 << 63)),
                sub_imm(X, X0, X7, 64, false),
                lsl_imm(X, X0, X0, 52),
                movz(X, X1, 1, 32),
                sub(X, X0, X0, X1, Lsl, 0),
                cmp(X, X17, X0, Lsl, 0),
            ]);
            self.asm.b_cond(Cond::Hs, generic);
            if !skip {
                if c1_dead {
                    self.asm.tbz(true, X13, 5, join);
                }
                // Nor can a rest near zero tell whether the result is exact.
                self.emit_all(&[
                    sub_imm(X, X0, X7, 84, false),
                    lsl_imm(X, X0, X0, 52),
                    cmp(X, X17, X0, Lsl, 0),
                ]);
                self.asm.b_cond(Cond::Lo, generic);
                self.inexact(high, c1_dead);
                self.asm.b(join);
            }
        }
        self.asm.bind(certain);
        if !skip {
            if c1_dead {
                self.asm.tbz(true, X13, 5, join);
            }
            self.emit(lsl_imm(X, X17, X16, 1));
            self.asm.cbz(X, false, X17, exact);
            self.inexact(high, c1_dead);
            self.asm.b(join);
            self.asm.bind(exact);
            if !c1_dead {
                self.clear_c1();
            }
        }
        self.asm.b(join);
        self.asm.bind(zero);
        self.exact_zero(op, a, b, generic);
        self.emit(vmov(false, r, V4));
        if !c1_dead {
            self.clear_c1();
        }
        self.asm.bind(join);
    }

    /// The integer path of an arithmetic instruction, which goes on at
    /// its join or bails.
    pub(super) fn pair_generic(&mut self, g: Generic, bail: Label) {
        self.asm.bind(g.label);
        match g.source {
            Some(n) => self.pair_to_extended(n, X2, X3),
            None => self.extended(V1, X2, X3),
        }
        self.pair_to_extended(g.dest, X0, X1);
        // The integer path takes no infinities.
        for sexp in [X1, X3] {
            self.emit_all(&[and_imm(W, X16, sexp, 0x7fff), eor_imm(W, X16, X16, 0x7fff)]);
            self.asm.cbz(W, false, X16, bail);
        }
        let known = self
            .x87
            .control_stable
            .then(|| self.facts.control())
            .flatten();
        self.wide_ops(g.op, g.reverse, bail, known);
        if g.single_exact {
            self.emit(tst_imm(X, X0, (1 << 40) - 1));
            self.asm.b_cond(Cond::Ne, bail);
        }
        if g.f32_normal {
            let f32_ok = self.asm.label();
            self.asm.cbz(X, false, X0, f32_ok);
            let below = 0x3fff - 126;
            self.emit_all(&[
                and_imm(W, X17, X1, 0x7fff),
                sub_imm(W, X17, X17, below >> 12, true),
                sub_imm(W, X17, X17, below & 0xfff, false),
                cmp_imm(W, X17, 253, false),
            ]);
            self.asm.b_cond(Cond::Hi, bail);
            self.asm.bind(f32_ok);
        }
        if let Some(x87) = self.x87_stubs() {
            self.emit(movz(W, X2, u16::from(g.narrow), 0));
            self.far_call(x87.pair_from_extended);
            self.asm.cbz(W, true, X0, bail);
            self.emit(vmov(true, v(g.to), V0));
        } else {
            let (zero, done) = self.pair_from_extended(X0, X1, g.to, g.narrow, None, bail);
            self.asm.bind(zero);
            self.pair_zero(X1, g.to, bail);
            self.asm.bind(done);
        }
        self.emit(ldrh(X8, X5, runtime::X87_CONTROL));
        if !self.x87.control_stable {
            self.pair_control();
            if g.deferred {
                // The recipe assumes the precision of the fact's control word.
                self.x87_require_bit(X8, 16, bail);
            }
        }
        self.asm.b(g.join);
    }

    /// The extended encoding of host register `n` in `sig` and `sexp`;
    /// uses x16, x17, d0 and d1.
    pub(super) fn pair_to_extended(&mut self, n: u8, sig: Reg, sexp: Reg) {
        if let Some(x87) = self.x87_stubs() {
            self.emit(vmov(true, V0, v(n)));
            self.far_call(x87.pair_to_extended);
            if sig != X0 {
                self.emit(mov(X, sig, X0));
            }
            if sexp != X1 {
                self.emit(mov(X, sexp, X1));
            }
            return;
        }
        let (zero, infinity, case_a, sign, done) = (
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
        );
        self.emit_all(&[fmov_from_v(X, X16, v(n)), lsl_imm(X, X17, X16, 1)]);
        self.asm.cbz(X, false, X17, zero);
        self.emit(ubfx(X, X17, X16, 52, 11));
        self.emit(cmp_imm(W, X17, 2047, false));
        self.asm.b_cond(Cond::Eq, infinity);
        // l * 2^(64 - e) in `sig` is an integer, negated for a negative h.
        self.emit_all(&[
            movz(W, sexp, 2110, 0),
            sub(W, sexp, sexp, X17, Lsl, 0),
            lsl_imm(X, sexp, sexp, 52),
            fmov_to_v(X, V0, sexp),
            dup_high(V1, v(n)),
            dfloat(Float::Fmul, V1, V1, V0),
            fcvt_int(X, true, sig, V1),
        ]);
        let positive = self.asm.label();
        self.asm.tbz(false, X16, 63, positive);
        self.emit(sub(X, sig, Reg::ZR, sig, Lsl, 0));
        self.asm.bind(positive);
        // The extended exponent of h; h's significand at the top.
        self.emit_all(&[
            add_imm(W, sexp, X17, 15360 >> 12, true),
            add_imm(W, sexp, sexp, 15360 & 0xfff, false),
            lsl_imm(X, X17, X16, 11),
            orr_imm(X, X17, X17, 1 << 63),
        ]);
        // Below a power of two the value has the next lower exponent, and
        // the rest alone is its significand.
        self.asm.tbz(false, sig, 63, case_a);
        self.emit(tst_imm(X, X16, FRACTION));
        self.asm.b_cond(Cond::Ne, case_a);
        self.emit(sub_imm(W, sexp, sexp, 1, false));
        self.asm.b(sign);
        self.asm.bind(case_a);
        self.emit(add(X, sig, X17, sig, Shift::Asr, 1));
        self.asm.bind(sign);
        self.emit_all(&[lsr_imm(X, X17, X16, 63), orr(W, sexp, sexp, X17, Lsl, 15)]);
        self.asm.b(done);
        self.asm.bind(infinity);
        self.emit_all(&[
            movz(X, sig, 0x8000, 48),
            movz(W, sexp, 0x7fff, 0),
            lsr_imm(X, X17, X16, 63),
            orr(W, sexp, sexp, X17, Lsl, 15),
        ]);
        self.asm.b(done);
        self.asm.bind(zero);
        self.emit_all(&[
            movz(X, sig, 0, 0),
            lsr_imm(X, sexp, X16, 63),
            lsl_imm(W, sexp, sexp, 15),
        ]);
        self.asm.bind(done);
    }

    /// Host register `n` = the extended value in `sig` and `sexp`, an
    /// infinity included, branching to `fail` unless a run may hold it, or
    /// when the value comes from the register `entry` past TOP at entry, an
    /// infinity whose tag is not special, or when `narrow` and
    /// its low lane would not be zero; uses x16, x17, d0 and d1.
    /// Converts a nonzero value, leaving the zero and completion labels
    /// for the caller to bind around `pair_zero` and any zero-tag checks.
    pub(super) fn pair_from_extended(
        &mut self,
        sig: Reg,
        sexp: Reg,
        n: u8,
        narrow: bool,
        entry: Option<usize>,
        fail: Label,
    ) -> (Label, Label) {
        let (zero, outside, done) = (self.asm.label(), self.asm.label(), self.asm.label());
        self.emit(and_imm(W, X17, sexp, 0x7fff));
        self.asm.cbz(X, false, sig, zero);
        // Callers fail to cold code, beyond tbz reach.
        self.emit(tst_imm(X, sig, 1 << 63));
        self.asm.b_cond(Cond::Eq, fail);
        // The scale 2^(e - 63) with the value's sign, as a double.
        let below = 0x3fff - 1023 + LOW;
        self.emit_all(&[
            sub_imm(W, X17, X17, below >> 12, true),
            sub_imm(W, X17, X17, below & 0xfff, false),
            cmp_imm(W, X17, SPAN, false),
        ]);
        self.asm.b_cond(Cond::Hi, outside);
        self.emit_all(&[
            add_imm(W, X17, X17, LOW - 63, false),
            lsl_imm(X, X17, X17, 52),
            lsr_imm(W, X16, sexp, 15),
            orr(X, X17, X17, X16, Lsl, 63),
            fmov_to_v(X, V0, X17),
            // The significand rounded to 53 bits, nearest even, and the
            // signed rest.
            ubfx(X, X16, sig, 11, 1),
            add(X, X16, sig, X16, Lsl, 0),
            add_imm(X, X16, X16, 0x3ff, false),
            and_imm(X, X16, X16, !0x7ff),
            sub(X, X16, sig, X16, Lsl, 0),
        ]);
        if narrow {
            self.asm.cbz(X, true, X16, fail);
        }
        self.emit_all(&[
            ucvtf(v(n), sig),
            dfloat(Float::Fmul, v(n), v(n), V0),
            scvtf(X, V1, X16),
            dfloat(Float::Fmul, V1, V1, V0),
            vins(3, v(n), 1, V1, 0),
        ]);
        self.asm.b(done);
        // Only an infinity lies outside: the largest exponent, no fraction.
        self.asm.bind(outside);
        self.emit_all(&[and_imm(W, X17, sexp, 0x7fff), eor_imm(W, X17, X17, 0x7fff)]);
        self.asm.cbz(W, true, X17, fail);
        self.emit(lsl_imm(X, X16, sig, 1));
        self.asm.cbz(X, true, X16, fail);
        if let Some(r) = entry {
            // Publication would retag it special, so it must be already.
            self.emit_all(&[
                add_imm(W, X16, X15, r as u32, false),
                and_imm(W, X16, X16, 7),
                lsl_imm(W, X16, X16, 1),
                ldrh(X17, X5, runtime::X87_TAG),
                shiftv(W, Shift::Lsr, X17, X17, X16),
                and_imm(W, X17, X17, 3),
                eor_imm(W, X17, X17, 2),
            ]);
            self.asm.cbz(W, true, X17, fail);
        }
        self.emit_all(&[
            lsr_imm(W, X16, sexp, 15),
            lsl_imm(X, X16, X16, 63),
            movz(X, X17, 0x7ff0, 48),
            orr(X, X16, X16, X17, Lsl, 0),
            fmov_to_v(X, v(n), X16),
        ]);
        self.asm.b(done);
        (zero, done)
    }

    pub(super) fn pair_zero(&mut self, sexp: Reg, n: u8, fail: Label) {
        self.emit(and_imm(W, X17, sexp, 0x7fff));
        self.asm.cbz(W, true, X17, fail);
        self.emit_all(&[
            lsr_imm(W, X16, sexp, 15),
            lsl_imm(X, X16, X16, 63),
            fmov_to_v(X, v(n), X16),
        ]);
    }
}
