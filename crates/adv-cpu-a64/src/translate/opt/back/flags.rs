//! Tests read lazy producers; only recovery constructs a guest EFLAGS word.
use super::{
    A, Arch, Asm, Asr, B, C, Cond, Emitter, FlagKind, FlagRecipe, Host, Label, Lsl, Lsr, Reg, S2,
    Size, T, U, W, X, adcs, add_imm, add_immediate, adds, adds_imm, and_imm, ands, cmp, cmp_imm,
    cset, eor, eor_imm, fmov_from_v, fmov_to_v, lsl_imm, lsr_imm, mov, movz, mul, mvn, orr,
    orr_imm, sbcs, sbfx, shiftv, smulh, sub, sub_imm, subs, subs_imm, ubfx,
};
use crate::translate::front::tags::ConditionCode as CC;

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
    NonZero(Size, Reg, bool),
    /// Whether the register is negative is this.
    Sign(Size, Reg, bool),
}

/// The register size an operation of `width` bytes runs in.
fn size(width: u8) -> Size {
    if width == 8 { X } else { W }
}

impl BranchTest {
    /// Branches to `target` if the condition is `when`.
    pub(super) fn branch(self, asm: &mut Asm, when: bool, target: Label) {
        match self {
            Self::Flags(cond) => asm.b_cond(if when { cond } else { cond.invert() }, target),
            Self::NonZero(size, r, is) => asm.cbz(size, is == when, r, target),
            Self::Sign(size, r, is) => {
                asm.tbz(is == when, r, if size == X { 63 } else { 31 }, target)
            }
        }
    }
}

impl Emitter<'_> {
    fn compare_floats(&mut self, kind: FlagKind, width: u8, a: Host, b: Host) {
        let a = self.v_at(a, A);
        let single = kind != FlagKind::X87CompareFold && width == 32;
        if let Host::Constant(bits) = b
            && super::is_fp_zero_const(bits, single)
        {
            self.asm.emit(super::compare_zero(kind, width, a));
            return;
        }
        let b = self.v_at(b, B);
        self.asm.emit(super::compare(kind, width, a, b));
    }

    pub(super) fn condition(&mut self, flags: Host, cc: CC) -> Cond {
        if let Host::Flags(n) = flags
            && let Some(cond) = self.native(self.flags[n as usize], cc)
        {
            return cond;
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
                self.asm.emit(cmp(W, Reg::ZR, Reg::ZR, Lsl, 0));
                return Cond::Ne;
            }
        };
        self.bit(flags, bits[0]);
        for (i, &bit) in bits[1..].iter().enumerate() {
            self.asm.emit(fmov_to_v(X, C, T));
            self.bit(flags, bit);
            self.asm.emit(fmov_from_v(X, U, C));
            self.asm.emit(if bits[0] == 7 && i == 0 {
                eor(W, T, T, U, Lsl, 0)
            } else {
                orr(W, T, T, U, Lsl, 0)
            });
        }
        self.asm.emit(cmp_imm(W, T, 0, false));
        if invert { Cond::Eq } else { Cond::Ne }
    }

    /// What a branch on `cc` tests: a register itself where that decides it.
    pub(super) fn branch_test(&mut self, flags: Host, cc: CC) -> BranchTest {
        if let Host::Flags(n) = flags
            && let FlagRecipe {
                kind: FlagKind::Logic,
                width: width @ (4 | 8),
                a,
                ..
            } = self.flags[n as usize]
            && matches!(cc, CC::e | CC::ne | CC::s | CC::ns)
        {
            let a = self.gp_at(a, T);
            return match cc {
                CC::e | CC::ne => BranchTest::NonZero(size(width), a, cc == CC::ne),
                _ => BranchTest::Sign(size(width), a, cc == CC::s),
            };
        }
        BranchTest::Flags(self.condition(flags, cc))
    }

    fn native(&mut self, r: FlagRecipe, cc: CC) -> Option<Cond> {
        let FlagRecipe {
            kind, width, a, b, ..
        } = r;
        if cc == CC::None {
            return None;
        }
        let column = (cc as usize - 1) / 2;
        let (mut mask, row) = CONDITIONS[kind as usize];
        if matches!(width, 1 | 2) && matches!(kind, FlagKind::AddCarry | FlagKind::SubBorrow) {
            mask &= 0x53;
        }
        if mask & (1 << column) == 0 {
            return None;
        }
        if kind.floating() {
            self.compare_floats(kind, width, a, b);
        } else {
            self.arithmetic(r, Reg::ZR);
        }
        Some(if cc as u8 & 1 == 0 {
            row[column].invert()
        } else {
            row[column]
        })
    }

    fn arithmetic(&mut self, r: FlagRecipe, d: Reg) {
        use FlagKind::*;
        let (kind, width, a, b, prior) = (r.kind, r.width, r.a, r.b, r.prior);
        let immediate = r.immediate;
        let subtract = matches!(kind, Sub | SubBorrow | Decrement | Negate);
        let binary = [adds, subs][usize::from(subtract)];
        let imm_op = [adds_imm, subs_imm][usize::from(subtract)];
        if matches!(kind, AddCarry | SubBorrow) {
            self.prior_bit(prior, 0);
            self.asm.emit(if kind == AddCarry {
                cmp_imm(W, T, 1, false)
            } else {
                cmp(W, Reg::ZR, T, Lsl, 0)
            });
        }
        // A narrow operation runs at the top of a W register.
        let size = size(width);
        let shift = if width == 8 {
            0
        } else {
            32 - u32::from(width) * 8
        };
        let mut ar = self.gp_at(a, T);
        if kind == Negate {
            self.asm.emit(subs(size, d, Reg::ZR, ar, Lsl, shift));
            if d == T && shift != 0 {
                self.asm.emit(lsr_imm(W, T, T, shift));
            }
            return;
        }
        if shift != 0 {
            self.asm.emit(lsl_imm(W, T, ar, shift));
            ar = T;
        }
        match kind {
            Logic | Zero => self.asm.emit(ands(size, d, ar, ar, Lsl, 0)),
            Increment | Decrement => {
                if shift == 0 {
                    self.asm.emit(imm_op(size, d, ar, 1, false));
                } else {
                    self.imm(U, 1 << shift);
                    self.asm.emit(binary(W, d, ar, U, Lsl, 0));
                }
            }
            Add | Sub if shift == 0 && immediate.and_then(add_immediate).is_some() => {
                let (n, shift) = add_immediate(immediate.unwrap()).unwrap();
                self.asm.emit(imm_op(size, d, ar, n, shift));
            }
            _ => {
                let mut br = self.gp_at(b, U);
                if shift != 0 && matches!(kind, AddCarry | SubBorrow) {
                    self.asm.emit(lsl_imm(W, U, br, shift));
                    if kind == AddCarry {
                        self.asm.emit(orr_imm(W, U, U, (1 << shift) - 1));
                    }
                    br = U;
                }
                self.asm.emit(match kind {
                    AddCarry => adcs(size, d, ar, br),
                    SubBorrow => sbcs(size, d, ar, br),
                    _ => binary(size, d, ar, br, Lsl, shift),
                });
            }
        }
        if d == T && shift != 0 {
            self.asm.emit(lsr_imm(W, T, T, shift));
        }
    }

    fn prior_bit(&mut self, prior: Option<Host>, bit: u32) {
        if let Some(p) = prior {
            self.bit(p, bit);
        } else {
            self.asm.emit(movz(W, T, 0, 0));
        }
    }

    pub(super) fn bit(&mut self, flags: Host, bit: u32) {
        let Host::Flags(n) = flags else {
            let r = self.gp_at(flags, T);
            self.asm.emit(ubfx(W, T, r, bit, 1));
            return;
        };
        self.recipe_bit(self.flags[n as usize], bit);
    }

    pub(super) fn recipe_bit(&mut self, mut r: FlagRecipe, bit: u32) {
        use FlagKind::*;
        // A single unchanged bit can span the entire loop, e.g. carry
        // through a chain of increments. Only its producer needs code.
        while match r.kind {
            Increment | Decrement => bit == 0,
            MulSigned | MulUnsigned => !matches!(bit, 0 | 11),
            Rol | Ror => {
                !matches!(bit, 0 | 11)
                    || r.immediate.is_some_and(|count| {
                        let count = count & u64::from(Self::count_mask(r.width));
                        count == 0 || bit == 11 && count != 1
                    })
            }
            CarryBit => bit != 0,
            Zero => bit != 6,
            Sahf | X87CompareFold => bit == 11,
            DoubleShift => matches!(bit, 4 | 11),
            Shl | Shr | Sar => bit == 4,
            Logic => bit == 4 && self.func.arch == Arch::Amd64,
            _ => false,
        } {
            let Some(Host::Flags(n)) = r.prior else {
                self.prior_bit(r.prior, bit);
                return;
            };
            r = self.flags[n as usize];
        }
        let (kind, width, a, b) = (r.kind, r.width, r.a, r.b);
        if kind == Sahf {
            let ar = self.gp_at(a, T);
            self.asm.emit(ubfx(W, T, ar, bit, 1));
            return;
        }
        if kind == DoubleShift {
            if bit == 0 {
                let br = self.gp_at(b, T);
                self.asm.emit(ubfx(W, T, br, width.into(), 1));
            } else {
                let ar = self.gp_at(a, T);
                self.asm.emit(ubfx(W, T, ar, 0, 32));
                self.result_bit(32, bit);
            }
            return;
        }
        if matches!(kind, CarryBit | MulUnsigned) {
            let ar = self.gp_at(a, T);
            if kind == CarryBit {
                self.asm.emit(and_imm(W, T, ar, 1));
            } else {
                self.asm
                    .emit_all(&[cmp_imm(size(width), ar, 0, false), cset(W, T, Cond::Ne)]);
            }
            return;
        }
        if matches!(kind, Rol | Ror) {
            self.rotate_bit(r, bit);
            return;
        }
        if bit == 4 {
            match kind {
                Logic | UnorderedCompare | OrderedCompare => self.imm(T, 0),
                X87CompareFold => self.imm(T, u64::from(width & 1)),
                _ => {
                    self.arithmetic(r, T);
                    let ar = self.gp_at(a, U);
                    self.asm.emit(eor(W, T, T, ar, Lsl, 0));
                    match kind {
                        Increment | Decrement => self.asm.emit(eor_imm(W, T, T, 1)),
                        Negate => {}
                        _ => {
                            let br = self.gp_at(b, U);
                            self.asm.emit(eor(W, T, T, br, Lsl, 0));
                        }
                    }
                    self.asm.emit(ubfx(W, T, T, bit, 1));
                }
            }
            return;
        }
        if matches!(kind, Shl | Shr | Sar) {
            self.shift_bit(r, bit);
            return;
        }
        let cc = match bit {
            0 => CC::b,
            6 => CC::e,
            7 => CC::s,
            11 => CC::o,
            _ => CC::p,
        };
        if let Some(c) = self.native(r, cc) {
            self.asm.emit(cset(W, T, c));
            return;
        }
        let bits = u32::from(width) * 8;
        if kind == MulSigned {
            let a = self.gp_at(a, T);
            let b = self.gp_at(b, U);
            if width == 8 {
                // The product fits when its high half is the low half's sign.
                self.asm.emit_all(&[
                    smulh(S2, a, b),
                    mul(X, T, a, b),
                    cmp(X, S2, T, Asr, 63),
                    cset(W, T, Cond::Ne),
                ]);
                return;
            }
            self.asm.emit_all(&[
                sbfx(X, T, a, 0, bits),
                sbfx(X, U, b, 0, bits),
                mul(X, T, T, U),
                sbfx(X, U, T, 0, bits),
                cmp(X, T, U, Lsl, 0),
                cset(W, T, Cond::Ne),
            ]);
            return;
        }
        if kind.floating() {
            if bit == 6 {
                self.compare_floats(kind, width, a, b);
                self.asm.emit_all(&[
                    cset(W, T, Cond::Eq),
                    cset(W, U, Cond::Vs),
                    orr(W, T, T, U, Lsl, 0),
                ]);
            } else {
                self.asm.emit(movz(W, T, 0, 0));
            }
            return;
        }
        // Arithmetic places the numeric result in T only for parity or a
        // narrow carrying operation's zero test; no guest flags are assembled.
        self.arithmetic(r, T);
        self.result_bit(bits, bit);
    }

    fn result_bit(&mut self, bits: u32, bit: u32) {
        match bit {
            6 if bits == 64 => self
                .asm
                .emit_all(&[cmp_imm(X, T, 0, false), cset(W, T, Cond::Eq)]),
            7 if bits == 64 => self.asm.emit(ubfx(X, T, T, 63, 1)),
            6 => self.asm.emit_all(&[
                ubfx(W, T, T, 0, bits),
                cmp_imm(W, T, 0, false),
                cset(W, T, Cond::Eq),
            ]),
            7 => self.asm.emit(ubfx(W, T, T, bits - 1, 1)),
            _ => self.asm.emit_all(&[
                eor(W, T, T, T, Lsr, 4),
                eor(W, T, T, T, Lsr, 2),
                eor(W, T, T, T, Lsr, 1),
                mvn(W, T, T),
                and_imm(W, T, T, 1),
            ]),
        }
    }

    /// Leaves `r`'s low `bits` in `T`, zero-extended.
    fn field(&mut self, r: Reg, bits: u32) {
        if bits < 64 {
            self.asm.emit(ubfx(W, T, r, 0, bits));
        } else if r != T {
            self.asm.emit(mov(X, T, r));
        }
    }

    /// The bits of a shift count that a guest operation reads.
    fn count_mask(width: u8) -> u32 {
        if width == 8 { 63 } else { 31 }
    }

    fn rotate_bit(&mut self, r: FlagRecipe, bit: u32) {
        // The i386 front end rotates whole registers only.
        let top = if self.func.arch == Arch::Amd64 {
            u32::from(r.width) * 8 - 1
        } else {
            31
        };
        let size = size(r.width);
        let old = self.asm.label();
        let done = self.asm.label();
        if r.immediate.is_none() {
            let count = self.gp_at(r.b, U);
            self.asm
                .emit(and_imm(W, U, count, Self::count_mask(r.width).into()));
            if bit == 11 {
                self.asm.emit(cmp_imm(W, U, 1, false));
                self.asm.b_cond(Cond::Ne, old);
            } else {
                self.asm.cbz(W, false, U, old);
            }
        }
        let result = self.gp_at(r.a, T);
        let carry = if r.kind == FlagKind::Rol { 0 } else { top };
        self.asm.emit(if bit == 0 {
            ubfx(size, T, result, carry, 1)
        } else {
            eor(
                size,
                T,
                result,
                result,
                Lsr,
                if carry == 0 { top } else { 1 },
            )
        });
        if bit == 11 {
            self.asm
                .emit(ubfx(size, T, T, if carry == 0 { 0 } else { top - 1 }, 1));
        }
        if r.immediate.is_none() {
            self.asm.b(done);
            self.asm.bind(old);
            self.prior_bit(r.prior, bit);
            self.asm.bind(done);
        }
    }

    fn shift_bit(&mut self, r: FlagRecipe, bit: u32) {
        let (kind, width, a, b, prior) = (r.kind, r.width, r.a, r.b, r.prior);
        use FlagKind::*;
        let bits = u32::from(width) * 8;
        let size = size(width);
        let old = self.asm.label();
        let done = self.asm.label();
        let count = self.gp_at(b, U);
        self.asm
            .emit(and_imm(W, U, count, Self::count_mask(width).into()));
        self.asm.cbz(W, false, U, old);
        if bit == 11 {
            self.asm.emit(cmp_imm(W, U, 1, false));
            self.asm.b_cond(Cond::Ne, old);
        }
        // An AMD64 shift past a narrow operand clears CF, as the 64-bit
        // shift below does.
        if bit == 0 && kind != Sar && self.func.arch == Arch::I386 {
            self.asm.emit(cmp_imm(W, U, bits, false));
            self.asm.b_cond(Cond::Hi, old);
        }
        let ar = self.gp_at(a, T);
        self.field(ar, bits);
        match bit {
            0 => {
                if kind == Sar {
                    let small = self.asm.label();
                    self.asm.emit(cmp_imm(W, U, bits, false));
                    self.asm.b_cond(Cond::Lo, small);
                    self.asm.emit(ubfx(size, T, T, bits - 1, 1));
                    self.asm.b(done);
                    self.asm.bind(small);
                }
                if kind == Shl {
                    self.asm
                        .emit_all(&[sub(W, U, Reg::ZR, U, Lsl, 0), add_imm(W, U, U, bits, false)]);
                } else {
                    self.asm.emit(sub_imm(W, U, U, 1, false));
                }
                self.asm
                    .emit_all(&[shiftv(X, Lsr, T, T, U), and_imm(W, T, T, 1)]);
            }
            11 => match kind {
                Shl => self
                    .asm
                    .emit_all(&[eor(size, T, T, T, Lsr, 1), ubfx(size, T, T, bits - 2, 1)]),
                Shr => self.asm.emit(ubfx(size, T, T, bits - 1, 1)),
                _ => self.asm.emit(movz(W, T, 0, 0)),
            },
            _ => {
                if kind == Sar && bits < 64 {
                    self.asm.emit(sbfx(X, T, T, 0, bits));
                }
                self.asm.emit(shiftv(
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
                self.result_bit(bits, bit);
            }
        }
        self.asm.b(done);
        self.asm.bind(old);
        self.prior_bit(prior, bit);
        self.asm.bind(done);
    }
}
