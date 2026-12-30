//! Tests read lazy producers; only recovery constructs a guest EFLAGS word.
use super::{
    A, Asr, B, C, Cond, Emitter, FlagKind, FlagRecipe, Host, Lsl, Lsr, Reg, T, U, VReg, W, X, adcs,
    add_imm, add_immediate, adds, adds_imm, and_imm, ands, cmp, cmp_imm, cset, eor, fmov_from_v,
    fmov_to_v, lsl_imm, lsr_imm, movz, mul, mvn, orr, orr_imm, sbcs, sbfx, shiftv, smulh, sub,
    sub_imm, subs, subs_imm, ubfx,
};
use crate::asm::{Asm, Label};
use crate::translate::front::tags::ConditionCode as CC;

/// Static-dispatch host interface shared by Win32 (`Emitter`) and AMD64
/// (`Amd64SsaEmitter`) lazy-flag code generators.
pub(super) trait FlagAsm {
    fn asm_mut(&mut self) -> &mut Asm;
    fn flag_recipes(&self) -> &[FlagRecipe];
    fn is_amd64(&self) -> bool;
    fn gp_at(&mut self, host: Host, fallback: Reg) -> Reg;
    fn v_at(&mut self, host: Host, fallback: VReg) -> VReg;
    fn imm(&mut self, dst: Reg, value: u64);
}

impl FlagAsm for Emitter<'_> {
    fn asm_mut(&mut self) -> &mut Asm {
        &mut self.asm
    }

    fn flag_recipes(&self) -> &[FlagRecipe] {
        &self.flags
    }

    fn is_amd64(&self) -> bool {
        self.func.guest_mode == adv_cpu_core::GuestMode::Amd64
    }

    fn gp_at(&mut self, host: Host, fallback: Reg) -> Reg {
        Emitter::gp_at(self, host, fallback)
    }

    fn v_at(&mut self, host: Host, fallback: VReg) -> VReg {
        Emitter::v_at(self, host, fallback)
    }

    fn imm(&mut self, dst: Reg, value: u64) {
        Emitter::imm(self, dst, value);
    }
}

// Positive conditions: O, B, E, BE, S, P, L, LE; their partners invert.
// A cleared mask bit selects a recipe over just the needed guest status bits.
const CONDITIONS: [(u8, [Cond; 8]); 22] = {
    use Cond::*;
    [
        (0xd7, [Vs, Hs, Eq, Eq, Mi, Eq, Lt, Le]), // Add
        (0xd7, [Vs, Hs, Eq, Eq, Mi, Eq, Lt, Le]), // ADC
        (0xdf, [Vs, Lo, Eq, Ls, Mi, Eq, Lt, Le]), // Sub
        (0xdf, [Vs, Lo, Eq, Ls, Mi, Eq, Lt, Le]), // SBB
        (0xdf, [Vs, Hs, Eq, Eq, Mi, Eq, Lt, Le]), // Logic
        (0xd5, [Vs, Eq, Eq, Eq, Mi, Eq, Lt, Le]), // Inc
        (0xd5, [Vs, Eq, Eq, Eq, Mi, Eq, Lt, Le]), // Dec
        (0xdf, [Vs, Lo, Eq, Ls, Mi, Eq, Lt, Le]), // Neg
        (0, [Eq; 8]),
        (0, [Eq; 8]),
        (0, [Eq; 8]),
        (0, [Eq; 8]),
        (0x2a, [Eq, Lt, Eq, Le, Eq, Vs, Eq, Eq]), // UCOMISD/UCOMISS
        (0x2a, [Eq, Lt, Eq, Le, Eq, Vs, Eq, Eq]), // COMISD/COMISS
        (0, [Eq; 8]),
        (0, [Eq; 8]),
        (0, [Eq; 8]),
        (0, [Eq; 8]),
        (0, [Eq; 8]),                             // Sahf
        (0x2a, [Eq, Lt, Eq, Le, Eq, Vs, Eq, Eq]), // X87CompareFold
        (0, [Eq; 8]),                             // Double shift
        (0x04, [Eq; 8]),                          // Zero
    ]
};

/// A condition ready to branch on.
pub(super) enum BranchTest {
    Flags(Cond),
    /// Whether the register is nonzero is this.
    NonZero(Reg, bool),
    /// Whether the register is negative is this.
    Sign(Reg, bool),
}

impl BranchTest {
    /// Branches to `target` if the condition is `when`.
    pub(super) fn branch(self, asm: &mut Asm, when: bool, target: Label) {
        match self {
            Self::Flags(cond) => asm.b_cond(if when { cond } else { cond.invert() }, target),
            Self::NonZero(r, is) => asm.cbz(W, is == when, r, target),
            Self::Sign(r, is) => asm.tbz(is == when, r, 31, target),
        }
    }
}

impl Emitter<'_> {
    /// What a branch on `cc` tests: a register itself where that decides it.
    pub(super) fn branch_test(&mut self, flags: Host, cc: CC) -> BranchTest {
        if let Host::Flags(n) = flags
            && let FlagRecipe {
                kind: FlagKind::Logic,
                width: 4,
                a,
                ..
            } = self.flags[n as usize]
            && matches!(cc, CC::e | CC::ne | CC::s | CC::ns)
        {
            let a = self.gp_at(a, T);
            return match cc {
                CC::e | CC::ne => BranchTest::NonZero(a, cc == CC::ne),
                _ => BranchTest::Sign(a, cc == CC::s),
            };
        }
        BranchTest::Flags(self.condition(flags, cc))
    }

    pub(super) fn condition(&mut self, flags: Host, cc: CC) -> Cond {
        condition(self, flags, cc)
    }

    pub(super) fn bit(&mut self, flags: Host, b: u32) {
        bit(self, flags, b);
    }

    pub(super) fn recipe_bit(&mut self, r: FlagRecipe, b: u32) {
        recipe_bit(self, r, b);
    }
}

fn compare_floats<E: FlagAsm>(e: &mut E, kind: FlagKind, width: u8, a: Host, b: Host) {
    let a = e.v_at(a, A);
    let single = kind != FlagKind::X87CompareFold && width == 32;
    if let Host::Constant(bits) = b
        && super::is_fp_zero_const(bits, single)
    {
        e.asm_mut().emit(super::compare_zero(kind, width, a));
        return;
    }
    let b = e.v_at(b, B);
    e.asm_mut().emit(super::compare(kind, width, a, b));
}

pub(super) fn condition<E: FlagAsm>(e: &mut E, flags: Host, cc: CC) -> Cond {
    if let Host::Flags(n) = flags {
        let recipe = e.flag_recipes()[n as usize];
        if let Some(cond) = native(e, recipe, cc) {
            return cond;
        }
    }
    let (bits, invert) = match cc {
        CC::o | CC::no => (&[11][..], cc == CC::no),
        CC::b | CC::ae => (&[0][..], cc == CC::ae),
        CC::e | CC::ne => (&[6][..], cc == CC::ne),
        CC::s | CC::ns => (&[7][..], cc == CC::ns),
        CC::p | CC::np => (&[2][..], cc == CC::np),
        CC::be | CC::a => (&[0, 6][..], cc == CC::a),
        CC::l | CC::ge => (&[7, 11][..], cc == CC::ge),
        CC::le | CC::g => (&[7, 11, 6][..], cc == CC::g),
        CC::None => {
            e.asm_mut().emit(cmp(W, Reg::ZR, Reg::ZR, Lsl, 0));
            return Cond::Ne;
        }
    };
    bit(e, flags, bits[0]);
    for (i, &b) in bits[1..].iter().enumerate() {
        e.asm_mut().emit(fmov_to_v(X, C, T));
        bit(e, flags, b);
        e.asm_mut().emit(fmov_from_v(X, U, C));
        e.asm_mut().emit(if bits[0] == 7 && i == 0 {
            eor(W, T, T, U, Lsl, 0)
        } else {
            orr(W, T, T, U, Lsl, 0)
        });
    }
    e.asm_mut().emit(cmp_imm(W, T, 0, false));
    if invert { Cond::Eq } else { Cond::Ne }
}

fn native<E: FlagAsm>(e: &mut E, r: FlagRecipe, cc: CC) -> Option<Cond> {
    let FlagRecipe {
        kind, width, a, b, ..
    } = r;
    let cond = native_condition(r, cc)?;
    if kind.floating() {
        compare_floats(e, kind, width, a, b);
    } else {
        arithmetic(e, r, Reg::ZR);
    }
    Some(cond)
}

fn native_condition(r: FlagRecipe, cc: CC) -> Option<Cond> {
    let FlagRecipe { kind, width, .. } = r;
    if cc == CC::None {
        return None;
    }
    let column = (cc as usize - 1) / 2;
    let (mut mask, row) = CONDITIONS[kind as usize];
    if width < 4 && matches!(kind, FlagKind::AddCarry | FlagKind::SubBorrow) {
        mask &= 0x53;
    }
    if mask & (1 << column) == 0 {
        return None;
    }
    Some(if cc as u8 & 1 == 0 {
        row[column].invert()
    } else {
        row[column]
    })
}

/// The arithmetic evaluation sets NZCV. Subsequent bit insertion and
/// register publication must preserve it until the conditional link.
pub(super) fn published_condition(r: FlagRecipe, cc: CC) -> Option<Cond> {
    single_pass(r.kind)
        .then(|| native_condition(r, cc))
        .flatten()
}

fn single_pass(kind: FlagKind) -> bool {
    use FlagKind::*;
    matches!(kind, Add | Sub | Increment | Decrement | Logic | Negate)
}

fn arithmetic<E: FlagAsm>(e: &mut E, r: FlagRecipe, d: Reg) {
    use FlagKind::*;
    let (kind, width, a, b, prior) = (r.kind, r.width, r.a, r.b, r.prior);
    let immediate = r.immediate;
    let subtract = matches!(kind, Sub | SubBorrow | Decrement | Negate);
    let binary = [adds, subs][usize::from(subtract)];
    let imm_op = [adds_imm, subs_imm][usize::from(subtract)];
    if matches!(kind, AddCarry | SubBorrow) {
        prior_bit(e, prior, 0);
        e.asm_mut().emit(if kind == AddCarry {
            cmp_imm(W, T, 1, false)
        } else {
            cmp(W, Reg::ZR, T, Lsl, 0)
        });
    }
    let size = if width == 8 { X } else { W };
    let shift = if width == 8 {
        0
    } else {
        32 - u32::from(width) * 8
    };
    let mut ar = e.gp_at(a, T);
    if kind == Negate {
        e.asm_mut().emit(subs(size, d, Reg::ZR, ar, Lsl, shift));
        if d == T && shift != 0 {
            e.asm_mut().emit(lsr_imm(W, T, T, shift));
        }
        return;
    }
    if shift != 0 {
        e.asm_mut().emit(lsl_imm(W, T, ar, shift));
        ar = T;
    }
    match kind {
        Logic | Zero => e.asm_mut().emit(ands(size, d, ar, ar, Lsl, 0)),
        Increment | Decrement => {
            if shift == 0 {
                e.asm_mut().emit(imm_op(size, d, ar, 1, false));
            } else {
                e.imm(U, 1 << shift);
                e.asm_mut().emit(binary(W, d, ar, U, Lsl, 0));
            }
        }
        Add | Sub if shift == 0 && immediate.and_then(add_immediate).is_some() => {
            let (n, shift) = add_immediate(immediate.unwrap()).unwrap();
            e.asm_mut().emit(imm_op(size, d, ar, n, shift));
        }
        _ => {
            let mut br = e.gp_at(b, U);
            if shift != 0 && matches!(kind, AddCarry | SubBorrow) {
                e.asm_mut().emit(lsl_imm(W, U, br, shift));
                if kind == AddCarry {
                    e.asm_mut().emit(orr_imm(W, U, U, (1 << shift) - 1));
                }
                br = U;
            }
            e.asm_mut().emit(match kind {
                AddCarry => adcs(size, d, ar, br),
                SubBorrow => sbcs(size, d, ar, br),
                _ => binary(size, d, ar, br, Lsl, shift),
            });
        }
    }
    if d == T && shift != 0 {
        e.asm_mut().emit(lsr_imm(W, T, T, shift));
    }
}

fn prior_bit<E: FlagAsm>(e: &mut E, prior: Option<Host>, b: u32) {
    if let Some(p) = prior {
        bit(e, p, b);
    } else {
        e.asm_mut().emit(movz(W, T, 0, 0));
    }
}

pub(super) fn bit<E: FlagAsm>(e: &mut E, flags: Host, b: u32) {
    let Host::Flags(n) = flags else {
        let r = e.gp_at(flags, T);
        e.asm_mut().emit(ubfx(W, T, r, b, 1));
        return;
    };
    let recipe = e.flag_recipes()[n as usize];
    recipe_bit(e, recipe, b);
}

/// Materialize all six arithmetic flags (`CF/PF/AF/ZF/SF/OF`) into `base_reg`
/// using a single `arithmetic` evaluation instead of six separate `bit` calls.
/// All six bits are replaced. Other bits in `base_reg` are preserved.
/// `base_reg` must not alias `T`, `U`, or any operand register in `r`.
/// Returns `false` if `r.kind` is not handled by the single-pass fast path.
pub(super) fn materialize_arith<E: FlagAsm>(e: &mut E, r: FlagRecipe, base_reg: Reg) -> bool {
    use crate::encode::bfi;
    use FlagKind::*;
    if !single_pass(r.kind) {
        return false;
    }
    // Preserved bits must be computed before `arithmetic` because `prior_bit`
    // clobbers `T`, `U`, and NZCV.
    match r.kind {
        Increment | Decrement => {
            prior_bit(e, r.prior, 0);
            e.asm_mut().emit(bfi(X, base_reg, T, 0, 1));
        }
        Logic => {
            e.asm_mut().emit(bfi(X, base_reg, Reg::ZR, 0, 1));
            e.asm_mut().emit(bfi(X, base_reg, Reg::ZR, 11, 1));
            prior_bit(e, r.prior, 4);
            e.asm_mut().emit(bfi(X, base_reg, T, 4, 1));
        }
        _ => {}
    }

    // Single evaluation: sets exact NZCV for `r.width` and leaves unshifted result in `T`.
    arithmetic(e, r, T);

    // Extract NZCV-derived bits using `U` (`cset`/`bfi` preserve NZCV and `T`).
    match r.kind {
        Add => {
            e.asm_mut().emit(cset(W, U, Cond::Hs));
            e.asm_mut().emit(bfi(X, base_reg, U, 0, 1));
        }
        Sub | Negate => {
            e.asm_mut().emit(cset(W, U, Cond::Lo));
            e.asm_mut().emit(bfi(X, base_reg, U, 0, 1));
        }
        Increment | Decrement | Logic => {}
        _ => unreachable!(),
    }
    e.asm_mut().emit(cset(W, U, Cond::Eq));
    e.asm_mut().emit(bfi(X, base_reg, U, 6, 1));
    e.asm_mut().emit(cset(W, U, Cond::Mi));
    e.asm_mut().emit(bfi(X, base_reg, U, 7, 1));
    if r.kind != Logic {
        e.asm_mut().emit(cset(W, U, Cond::Vs));
        e.asm_mut().emit(bfi(X, base_reg, U, 11, 1));
    }

    // PF (bit 2) computed from `T` into `U` so `T` remains intact for AF.
    e.asm_mut().emit_all(&[
        eor(W, U, T, T, Lsr, 4),
        eor(W, U, U, U, Lsr, 2),
        crate::encode::eon(W, U, U, U, Lsr, 1),
        bfi(X, base_reg, U, 2, 1),
    ]);

    // AF (bit 4) for non-Logic ops: `(result ^ a ^ b)[4]`.
    if r.kind != Logic {
        let ar = e.gp_at(r.a, U);
        // Only bit 4 is observed. Fold an immediate into the first XOR,
        // including the implicit one in INC/DEC.
        let rhs = match r.kind {
            Increment | Decrement | Negate => Some(0),
            _ => r.immediate,
        };
        let xor = if rhs.is_some_and(|n| n & 16 != 0) {
            crate::encode::eon
        } else {
            eor
        };
        e.asm_mut().emit(xor(W, T, T, ar, Lsl, 0));
        if rhs.is_none() {
            let br = e.gp_at(r.b, U);
            e.asm_mut().emit(eor(W, T, T, br, Lsl, 0));
        }
        e.asm_mut().emit(ubfx(W, T, T, 4, 1));
        e.asm_mut().emit(bfi(X, base_reg, T, 4, 1));
    }
    true
}

pub(super) fn recipe_bit<E: FlagAsm>(e: &mut E, r: FlagRecipe, b: u32) {
    let (kind, width, a, b_op, prior) = (r.kind, r.width, r.a, r.b, r.prior);
    use FlagKind::*;
    if matches!(kind, Increment | Decrement) && b == 0
        || matches!(kind, MulSigned | MulUnsigned | Rol | Ror) && !matches!(b, 0 | 11)
        || kind == CarryBit && b != 0
        || kind == Zero && b != 6
        || matches!(kind, Sahf | X87CompareFold) && b == 11
    {
        prior_bit(e, prior, b);
        return;
    }
    if kind == Sahf {
        let ar = e.gp_at(a, T);
        e.asm_mut().emit(ubfx(W, T, ar, b, 1));
        return;
    }
    if kind == DoubleShift {
        match b {
            0 => {
                let br = e.gp_at(b_op, T);
                e.asm_mut().emit(ubfx(W, T, br, width.into(), 1));
            }
            4 | 11 => prior_bit(e, prior, b),
            _ => {
                let ar = e.gp_at(a, T);
                e.asm_mut().emit(ubfx(W, T, ar, 0, 32));
                result_bit(e, 32, b);
            }
        }
        return;
    }
    if matches!(kind, CarryBit | MulUnsigned) {
        let ar = e.gp_at(a, T);
        if kind == CarryBit {
            e.asm_mut().emit(and_imm(W, T, ar, 1));
        } else {
            let size = if width == 8 { X } else { W };
            e.asm_mut()
                .emit_all(&[cmp_imm(size, ar, 0, false), cset(W, T, Cond::Ne)]);
        }
        return;
    }
    if matches!(kind, Rol | Ror) {
        rotate_bit(e, r, b);
        return;
    }
    if b == 4 {
        // AF depends only on carry or borrow out of the low nibble.
        // With a constant RHS we can test that nibble directly, without
        // rebuilding the full result or loading a sign-extended immediate.
        let rhs = match kind {
            Add | Sub => r.immediate,
            Increment | Decrement => Some(1),
            _ => None,
        };
        if e.is_amd64()
            && let Some(rhs) = rhs
        {
            let low = (rhs & 15) as u32;
            if low == 0 {
                e.imm(T, 0);
                return;
            }
            let ar = e.gp_at(a, T);
            let add = matches!(kind, Add | Increment);
            let threshold = if add { 16 - low } else { low };
            if threshold == 1 {
                e.asm_mut().emit(crate::encode::tst_imm(W, ar, 15));
                e.asm_mut()
                    .emit(cset(W, T, if add { Cond::Ne } else { Cond::Eq }));
            } else {
                e.asm_mut().emit_all(&[
                    and_imm(W, T, ar, 15),
                    cmp_imm(W, T, threshold, false),
                    cset(W, T, if add { Cond::Hs } else { Cond::Lo }),
                ]);
            }
            return;
        }
        match kind {
            Shl | Shr | Sar => prior_bit(e, prior, b),
            Logic if e.is_amd64() => prior_bit(e, prior, b),
            Logic | UnorderedCompare | OrderedCompare => e.imm(T, 0),
            X87CompareFold => e.imm(T, u64::from(width & 1)),
            _ => {
                arithmetic(e, r, T);
                let ar = e.gp_at(a, U);
                e.asm_mut().emit(eor(W, T, T, ar, Lsl, 0));
                if matches!(kind, Increment | Decrement) {
                    e.asm_mut().emit(super::eor_imm(W, T, T, 1));
                } else if kind != Negate {
                    let br = e.gp_at(b_op, U);
                    e.asm_mut().emit(eor(W, T, T, br, Lsl, 0));
                }
                e.asm_mut().emit(ubfx(W, T, T, b, 1));
            }
        }
        return;
    }
    if matches!(kind, Shl | Shr | Sar) {
        shift_bit(e, r, b);
        return;
    }
    let cc = match b {
        0 => CC::b,
        6 => CC::e,
        7 => CC::s,
        11 => CC::o,
        _ => CC::p,
    };
    if let Some(c) = native(e, r, cc) {
        e.asm_mut().emit(cset(W, T, c));
        return;
    }
    let bits = u32::from(width) * 8;
    if kind == MulSigned {
        let ar = e.gp_at(a, T);
        let br = e.gp_at(b_op, U);
        if bits == 64 {
            e.asm_mut().emit_all(&[
                fmov_to_v(X, C, ar),
                mul(X, T, ar, br),
                sbfx(X, T, T, 63, 1),
                fmov_to_v(X, A, T),
                fmov_from_v(X, T, C),
                smulh(T, T, br),
                fmov_from_v(X, U, A),
                cmp(X, T, U, Lsl, 0),
                cset(W, T, Cond::Ne),
            ]);
        } else {
            e.asm_mut().emit_all(&[
                sbfx(X, T, ar, 0, bits),
                sbfx(X, U, br, 0, bits),
                mul(X, T, T, U),
                sbfx(X, U, T, 0, bits),
                cmp(X, T, U, Lsl, 0),
                cset(W, T, Cond::Ne),
            ]);
        }
        return;
    }
    if kind.floating() {
        if b == 6 {
            compare_floats(e, kind, width, a, b_op);
            e.asm_mut().emit_all(&[
                cset(W, T, Cond::Eq),
                cset(W, U, Cond::Vs),
                orr(W, T, T, U, Lsl, 0),
            ]);
        } else {
            e.asm_mut().emit(movz(W, T, 0, 0));
        }
        return;
    }
    // Arithmetic places the numeric result in T only for parity or a
    // narrow carrying operation's zero test; no guest flags are assembled.
    arithmetic(e, r, T);
    result_bit(e, bits, b);
}

fn result_bit<E: FlagAsm>(e: &mut E, bits: u32, b: u32) {
    let size = if bits == 64 { X } else { W };
    match b {
        6 => {
            if bits < 64 {
                e.asm_mut().emit(ubfx(size, T, T, 0, bits));
            }
            e.asm_mut()
                .emit_all(&[cmp_imm(size, T, 0, false), cset(W, T, Cond::Eq)]);
        }
        7 => e.asm_mut().emit(ubfx(size, T, T, bits - 1, 1)),
        _ => e.asm_mut().emit_all(&[
            eor(W, T, T, T, Lsr, 4),
            eor(W, T, T, T, Lsr, 2),
            eor(W, T, T, T, Lsr, 1),
            mvn(W, T, T),
            and_imm(W, T, T, 1),
        ]),
    }
}

fn rotate_bit<E: FlagAsm>(e: &mut E, r: FlagRecipe, b: u32) {
    let size = if r.width == 8 { X } else { W };
    let mask = if r.width == 8 { 63 } else { 31 };
    let old = e.asm_mut().label();
    let done = e.asm_mut().label();
    if let Some(count) = r.immediate {
        let count = count & mask;
        if count == 0 || b == 11 && count != 1 {
            prior_bit(e, r.prior, b);
            return;
        }
    } else {
        let count = e.gp_at(r.b, U);
        e.asm_mut().emit(and_imm(W, U, count, mask));
        if b == 11 {
            e.asm_mut().emit(cmp_imm(W, U, 1, false));
            e.asm_mut().b_cond(Cond::Ne, old);
        } else {
            e.asm_mut().cbz(W, false, U, old);
        }
    }
    let result = e.gp_at(r.a, T);
    let carry = if r.kind == FlagKind::Rol {
        0
    } else {
        mask as u32
    };
    e.asm_mut().emit(if b == 0 {
        ubfx(size, T, result, carry, 1)
    } else {
        eor(
            size,
            T,
            result,
            result,
            Lsr,
            mask as u32 - if carry == 0 { 0 } else { mask as u32 - 1 },
        )
    });
    if b == 11 {
        e.asm_mut().emit(ubfx(
            size,
            T,
            T,
            if carry == 0 { 0 } else { mask as u32 - 1 },
            1,
        ));
    }
    if r.immediate.is_none() {
        e.asm_mut().b(done);
        e.asm_mut().bind(old);
        prior_bit(e, r.prior, b);
        e.asm_mut().bind(done);
    }
}

fn shift_bit<E: FlagAsm>(e: &mut E, r: FlagRecipe, b: u32) {
    let (kind, width, a, b_op, prior) = (r.kind, r.width, r.a, r.b, r.prior);
    use FlagKind::*;
    let bits = u32::from(width) * 8;
    let size = if width == 8 { X } else { W };
    let mask = if width == 8 { 63 } else { 31 };
    let old = e.asm_mut().label();
    let done = e.asm_mut().label();
    let count = e.gp_at(b_op, U);
    e.asm_mut().emit(and_imm(W, U, count, mask));
    e.asm_mut().cbz(W, false, U, old);
    if b == 11 {
        e.asm_mut().emit(cmp_imm(W, U, 1, false));
        e.asm_mut().b_cond(Cond::Ne, old);
    }
    if b == 0 && kind != Sar {
        e.asm_mut().emit(cmp_imm(W, U, bits, false));
        e.asm_mut().b_cond(Cond::Hi, old);
    }
    let ar = e.gp_at(a, T);
    if bits < 64 {
        e.asm_mut().emit(ubfx(X, T, ar, 0, bits));
    } else if ar != T {
        e.asm_mut().emit(super::mov(X, T, ar));
    }
    match b {
        0 => {
            if kind == Sar {
                let small = e.asm_mut().label();
                e.asm_mut().emit(cmp_imm(W, U, bits, false));
                e.asm_mut().b_cond(Cond::Lo, small);
                e.asm_mut().emit(ubfx(size, T, T, bits - 1, 1));
                e.asm_mut().b(done);
                e.asm_mut().bind(small);
            }
            if kind == Shl {
                e.asm_mut()
                    .emit_all(&[sub(W, U, Reg::ZR, U, Lsl, 0), add_imm(W, U, U, bits, false)]);
            } else {
                e.asm_mut().emit(sub_imm(W, U, U, 1, false));
            }
            e.asm_mut()
                .emit_all(&[shiftv(X, Lsr, T, T, U), and_imm(W, T, T, 1)]);
        }
        11 => match kind {
            Shl => e
                .asm_mut()
                .emit_all(&[eor(size, T, T, T, Lsr, 1), ubfx(size, T, T, bits - 2, 1)]),
            Shr => e.asm_mut().emit(ubfx(size, T, T, bits - 1, 1)),
            _ => e.asm_mut().emit(movz(W, T, 0, 0)),
        },
        _ => {
            if kind == Sar && bits < 64 {
                e.asm_mut().emit(sbfx(X, T, T, 0, bits));
            }
            e.asm_mut().emit(shiftv(
                X,
                match kind {
                    Shl => Lsl,
                    Shr => Lsr,
                    _ => Asr,
                },
                T,
                T,
                U,
            ));
            result_bit(e, bits, b);
        }
    }
    e.asm_mut().b(done);
    e.asm_mut().bind(old);
    prior_bit(e, prior, b);
    e.asm_mut().bind(done);
}
