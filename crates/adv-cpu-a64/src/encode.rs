//! AArch64 instruction encoders.
//!
//! Each encoder is a `const fn` returning one instruction word, so the
//! translator pays only for shifts and ors. Field ranges are asserted:
//! a silently truncated field would be a wrong instruction.

/// A general-purpose register number. 31 is the zero register or SP,
/// depending on the instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reg(u8);

impl Reg {
    pub const fn new(number: u8) -> Self {
        assert!(number < 32);
        Self(number)
    }

    pub const fn number(self) -> u32 {
        self.0 as u32
    }

    /// The link register.
    pub const LR: Self = Self(30);
    /// The zero register in data-processing operands.
    pub const ZR: Self = Self(31);
}

/// Operand width: the `sf` bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    W,
    X,
}

impl Size {
    const fn sf(self) -> u32 {
        match self {
            Self::W => 0,
            Self::X => 1 << 31,
        }
    }

    const fn bits(self) -> u32 {
        match self {
            Self::W => 32,
            Self::X => 64,
        }
    }
}

/// Shift applied to the second register operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shift {
    Lsl = 0,
    Lsr = 1,
    Asr = 2,
}

const fn wide(base: u32, size: Size, rd: Reg, imm: u16, shift: u32) -> u32 {
    assert!(shift.is_multiple_of(16) && shift < size.bits());
    base | size.sf() | (shift / 16) << 21 | (imm as u32) << 5 | rd.number()
}

/// `movz rd, #imm, lsl #shift`.
pub const fn movz(size: Size, rd: Reg, imm: u16, shift: u32) -> u32 {
    wide(0x5280_0000, size, rd, imm, shift)
}

/// `movn rd, #imm, lsl #shift`.
pub const fn movn(size: Size, rd: Reg, imm: u16, shift: u32) -> u32 {
    wide(0x1280_0000, size, rd, imm, shift)
}

/// `movk rd, #imm, lsl #shift`.
pub const fn movk(size: Size, rd: Reg, imm: u16, shift: u32) -> u32 {
    wide(0x7280_0000, size, rd, imm, shift)
}

const fn shifted(
    base: u32,
    size: Size,
    rd: Reg,
    rn: Reg,
    rm: Reg,
    shift: Shift,
    amount: u32,
) -> u32 {
    assert!(amount < size.bits());
    base | size.sf()
        | (shift as u32) << 22
        | rm.number() << 16
        | amount << 10
        | rn.number() << 5
        | rd.number()
}

/// `add rd, rn, rm, <shift> #amount`.
pub const fn add(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x0B00_0000, size, rd, rn, rm, shift, amount)
}

/// `sub rd, rn, rm, <shift> #amount`.
pub const fn sub(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x4B00_0000, size, rd, rn, rm, shift, amount)
}

/// `cmp rn, rm, <shift> #amount`, which sets NZCV in subtraction sense.
pub const fn cmp(size: Size, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x6B00_0000, size, Reg::ZR, rn, rm, shift, amount)
}

/// `ccmp rn, rm, #nzcv, cond` compares on success and installs NZCV otherwise.
pub const fn ccmp(size: Size, rn: Reg, rm: Reg, nzcv: u32, cond: Cond) -> u32 {
    assert!(nzcv < 16);
    0x7A40_0000 | size.sf() | rm.number() << 16 | (cond as u32) << 12 | rn.number() << 5 | nzcv
}

/// `adds rd, rn, rm, <shift> #amount`, which sets NZCV in addition sense.
pub const fn adds(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x2B00_0000, size, rd, rn, rm, shift, amount)
}

/// `subs rd, rn, rm, <shift> #amount`, which sets NZCV in subtraction sense.
pub const fn subs(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x6B00_0000, size, rd, rn, rm, shift, amount)
}

const fn carrying(base: u32, size: Size, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    base | size.sf() | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// `adcs rd, rn, rm`: `rn + rm + C`, in addition sense.
pub const fn adcs(size: Size, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    carrying(0x3A00_0000, size, rd, rn, rm)
}

/// `sbcs rd, rn, rm`: `rn - rm - !C`, in subtraction sense.
pub const fn sbcs(size: Size, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    carrying(0x7A00_0000, size, rd, rn, rm)
}

/// `ands rd, rn, rm, <shift> #amount`, which clears C and V.
pub const fn ands(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x6A00_0000, size, rd, rn, rm, shift, amount)
}

/// `tst rn, rm, <shift> #amount`.
pub const fn tst(size: Size, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    ands(size, Reg::ZR, rn, rm, shift, amount)
}

/// `cmn rn, rm, <shift> #amount`.
pub const fn cmn(size: Size, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x2B00_0000, size, Reg::ZR, rn, rm, shift, amount)
}

/// `and rd, rn, rm, <shift> #amount`.
pub const fn and(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x0A00_0000, size, rd, rn, rm, shift, amount)
}

/// `bic rd, rn, rm, <shift> #amount`.
pub const fn bic(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x0A20_0000, size, rd, rn, rm, shift, amount)
}

/// `orr rd, rn, rm, <shift> #amount`.
pub const fn orr(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x2A00_0000, size, rd, rn, rm, shift, amount)
}

/// `eor rd, rn, rm, <shift> #amount`.
pub const fn eor(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x4A00_0000, size, rd, rn, rm, shift, amount)
}

/// Exclusive OR with the inverted shifted operand.
pub const fn eon(size: Size, rd: Reg, rn: Reg, rm: Reg, shift: Shift, amount: u32) -> u32 {
    shifted(0x4A20_0000, size, rd, rn, rm, shift, amount)
}

/// `mvn rd, rm`.
pub const fn mvn(size: Size, rd: Reg, rm: Reg) -> u32 {
    shifted(0x2A20_0000, size, rd, Reg::ZR, rm, Shift::Lsl, 0)
}

/// `mov rd, rm` between general registers (not SP).
pub const fn mov(size: Size, rd: Reg, rm: Reg) -> u32 {
    orr(size, rd, Reg::ZR, rm, Shift::Lsl, 0)
}

const fn immediate(base: u32, size: Size, rd: Reg, rn: Reg, imm: u32, shift12: bool) -> u32 {
    assert!(imm < 1 << 12);
    base | size.sf() | (shift12 as u32) << 22 | imm << 10 | rn.number() << 5 | rd.number()
}

/// `add rd, rn, #imm{, lsl #12}`; register 31 is SP on both sides.
pub const fn add_imm(size: Size, rd: Reg, rn: Reg, imm: u32, shift12: bool) -> u32 {
    immediate(0x1100_0000, size, rd, rn, imm, shift12)
}

/// `sub rd, rn, #imm{, lsl #12}`; register 31 is SP on both sides.
pub const fn sub_imm(size: Size, rd: Reg, rn: Reg, imm: u32, shift12: bool) -> u32 {
    immediate(0x5100_0000, size, rd, rn, imm, shift12)
}

/// `cmp rn, #imm{, lsl #12}`.
pub const fn cmp_imm(size: Size, rn: Reg, imm: u32, shift12: bool) -> u32 {
    immediate(0x7100_0000, size, Reg::ZR, rn, imm, shift12)
}

/// `adds rd, rn, #imm{, lsl #12}`.
pub const fn adds_imm(size: Size, rd: Reg, rn: Reg, imm: u32, shift12: bool) -> u32 {
    immediate(0x3100_0000, size, rd, rn, imm, shift12)
}

/// `subs rd, rn, #imm{, lsl #12}`.
pub const fn subs_imm(size: Size, rd: Reg, rn: Reg, imm: u32, shift12: bool) -> u32 {
    immediate(0x7100_0000, size, rd, rn, imm, shift12)
}

/// `cmn rn, #imm{, lsl #12}`.
pub const fn cmn_imm(size: Size, rn: Reg, imm: u32, shift12: bool) -> u32 {
    immediate(0x3100_0000, size, Reg::ZR, rn, imm, shift12)
}

/// Register extension of an extended-register operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extend {
    Uxth = 1,
    Uxtw = 2,
    Uxtx = 3,
    Sxtw = 6,
}

/// `add rd, rn, rm, <extend> #amount`, as in the window form
/// `add x23, x27, w16, uxtw`. Register 31 is SP for `rd` and `rn`.
pub const fn add_ext(size: Size, rd: Reg, rn: Reg, rm: Reg, extend: Extend, amount: u32) -> u32 {
    assert!(amount <= 4);
    0x0B20_0000
        | size.sf()
        | rm.number() << 16
        | (extend as u32) << 13
        | amount << 10
        | rn.number() << 5
        | rd.number()
}

/// `sub rd, rn, rm, <extend> #amount`. Register 31 is SP for `rd` and `rn`.
pub const fn sub_ext(size: Size, rd: Reg, rn: Reg, rm: Reg, extend: Extend, amount: u32) -> u32 {
    add_ext(size, rd, rn, rm, extend, amount) | 0x4000_0000
}

/// `smull xd, wn, wm`: the signed 64-bit product.
pub const fn smull(rd: Reg, rn: Reg, rm: Reg) -> u32 {
    0x9B20_7C00 | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// `umull xd, wn, wm`: the unsigned 64-bit product.
pub const fn umull(rd: Reg, rn: Reg, rm: Reg) -> u32 {
    0x9BA0_7C00 | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// `smulh xd, xn, xm`: the high 64 bits of the signed 128-bit product.
pub const fn smulh(rd: Reg, rn: Reg, rm: Reg) -> u32 {
    0x9B40_7C00 | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// `umulh xd, xn, xm`: the high 64 bits of the unsigned 128-bit product.
pub const fn umulh(rd: Reg, rn: Reg, rm: Reg) -> u32 {
    0x9BC0_7C00 | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// `mul rd, rn, rm`: the low half of the product.
pub const fn mul(size: Size, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    0x1B00_7C00 | size.sf() | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// `madd rd, rn, rm, ra`: `ra + rn * rm`.
pub const fn madd(size: Size, rd: Reg, rn: Reg, rm: Reg, ra: Reg) -> u32 {
    0x1B00_0000 | size.sf() | rm.number() << 16 | ra.number() << 10 | rn.number() << 5 | rd.number()
}

/// `msub rd, rn, rm, ra`: `ra - rn * rm`.
pub const fn msub(size: Size, rd: Reg, rn: Reg, rm: Reg, ra: Reg) -> u32 {
    0x1B00_8000 | size.sf() | rm.number() << 16 | ra.number() << 10 | rn.number() << 5 | rd.number()
}

const fn source2(opcode: u32, size: Size, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    0x1AC0_0000 | size.sf() | rm.number() << 16 | opcode << 10 | rn.number() << 5 | rd.number()
}

/// `udiv rd, rn, rm`.
pub const fn udiv(size: Size, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    source2(0b10, size, rd, rn, rm)
}

/// `sdiv rd, rn, rm`.
pub const fn sdiv(size: Size, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    source2(0b11, size, rd, rn, rm)
}

/// `lslv`, `lsrv` or `asrv rd, rn, rm`: a shift by `rm` modulo the size.
pub const fn shiftv(size: Size, shift: Shift, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    source2(0b1000 | shift as u32, size, rd, rn, rm)
}

/// `rorv rd, rn, rm`.
pub const fn rorv(size: Size, rd: Reg, rn: Reg, rm: Reg) -> u32 {
    source2(0b1011, size, rd, rn, rm)
}

/// `rev rd, rn`: the bytes reversed.
pub const fn rev(size: Size, rd: Reg, rn: Reg) -> u32 {
    let opcode = match size {
        Size::W => 0x5AC0_0800,
        Size::X => 0xDAC0_0C00,
    };
    opcode | rn.number() << 5 | rd.number()
}

/// `clz rd, rn`.
pub const fn clz(size: Size, rd: Reg, rn: Reg) -> u32 {
    0x5AC0_1000 | size.sf() | rn.number() << 5 | rd.number()
}

/// `rbit rd, rn`.
pub const fn rbit(size: Size, rd: Reg, rn: Reg) -> u32 {
    0x5AC0_0000 | size.sf() | rn.number() << 5 | rd.number()
}

/// `mov rd, rn` where either side may be SP.
pub const fn mov_sp(rd: Reg, rn: Reg) -> u32 {
    add_imm(Size::X, rd, rn, 0, false)
}

/// The `N:immr:imms` field of a logical immediate, if `imm` has one.
pub const fn bitmask(size: Size, imm: u64) -> Option<u32> {
    let imm = match size {
        Size::W if imm >> 32 != 0 => return None,
        Size::W => imm | imm << 32,
        Size::X => imm,
    };
    if imm == 0 || imm == u64::MAX {
        return None;
    }
    // The smallest element whose repetition gives `imm`.
    let mut element = 64;
    while element > 2 {
        let half = element / 2;
        let mask = (1u64 << half) - 1;
        if imm & mask != (imm >> half) & mask {
            break;
        }
        element = half;
    }
    let mask = if element == 64 {
        u64::MAX
    } else {
        (1u64 << element) - 1
    };
    let value = imm & mask;
    let ones = value.count_ones();
    // Rotate right until the run of ones sits at the bottom.
    let mut rotation = 0;
    while rotation < element {
        let rotated = if rotation == 0 {
            value
        } else {
            (value >> rotation | value << (element - rotation)) & mask
        };
        if rotated == (1u64 << ones) - 1 {
            let immr = (element - rotation) % element;
            let n = (element == 64) as u32;
            let imms = (!((element << 1) - 1) & 0x3f) | (ones - 1);
            return Some(n << 12 | immr << 6 | imms);
        }
        rotation += 1;
    }
    None
}

const fn logical(base: u32, size: Size, rd: Reg, rn: Reg, imm: u64) -> u32 {
    let field = match bitmask(size, imm) {
        Some(field) => field,
        None => panic!("not a logical immediate"),
    };
    base | size.sf() | field << 10 | rn.number() << 5 | rd.number()
}

/// `and rd, rn, #imm`; panics unless `imm` is a logical immediate.
pub const fn and_imm(size: Size, rd: Reg, rn: Reg, imm: u64) -> u32 {
    logical(0x1200_0000, size, rd, rn, imm)
}

/// `orr rd, rn, #imm`; panics unless `imm` is a logical immediate.
pub const fn orr_imm(size: Size, rd: Reg, rn: Reg, imm: u64) -> u32 {
    logical(0x3200_0000, size, rd, rn, imm)
}

/// `eor rd, rn, #imm`; panics unless `imm` is a logical immediate.
pub const fn eor_imm(size: Size, rd: Reg, rn: Reg, imm: u64) -> u32 {
    logical(0x5200_0000, size, rd, rn, imm)
}

/// `ands rd, rn, #imm`; panics unless `imm` is a logical immediate.
pub const fn ands_imm(size: Size, rd: Reg, rn: Reg, imm: u64) -> u32 {
    logical(0x7200_0000, size, rd, rn, imm)
}

/// `tst rn, #imm`; panics unless `imm` is a logical immediate.
pub const fn tst_imm(size: Size, rn: Reg, imm: u64) -> u32 {
    ands_imm(size, Reg::ZR, rn, imm)
}

const fn bitfield(base: u32, size: Size, rd: Reg, rn: Reg, immr: u32, imms: u32) -> u32 {
    assert!(immr < size.bits() && imms < size.bits());
    let n = match size {
        Size::W => 0,
        Size::X => 1 << 22,
    };
    base | size.sf() | n | immr << 16 | imms << 10 | rn.number() << 5 | rd.number()
}

/// `sbfx rd, rn, #lsb, #width`.
pub const fn sbfx(size: Size, rd: Reg, rn: Reg, lsb: u32, width: u32) -> u32 {
    assert!(width > 0 && lsb + width <= size.bits());
    bitfield(0x1300_0000, size, rd, rn, lsb, lsb + width - 1)
}

/// `ubfx rd, rn, #lsb, #width`.
pub const fn ubfx(size: Size, rd: Reg, rn: Reg, lsb: u32, width: u32) -> u32 {
    assert!(width > 0 && lsb + width <= size.bits());
    bitfield(0x5300_0000, size, rd, rn, lsb, lsb + width - 1)
}

/// `bfxil rd, rn, #lsb, #width`.
pub const fn bfxil(size: Size, rd: Reg, rn: Reg, lsb: u32, width: u32) -> u32 {
    assert!(width > 0 && lsb + width <= size.bits());
    bitfield(0x3300_0000, size, rd, rn, lsb, lsb + width - 1)
}

/// `bfi rd, rn, #lsb, #width`.
pub const fn bfi(size: Size, rd: Reg, rn: Reg, lsb: u32, width: u32) -> u32 {
    assert!(width > 0 && lsb + width <= size.bits());
    let bits = size.bits();
    bitfield(0x3300_0000, size, rd, rn, (bits - lsb) % bits, width - 1)
}

/// `lsl rd, rn, #shift`.
pub const fn lsl_imm(size: Size, rd: Reg, rn: Reg, shift: u32) -> u32 {
    assert!(shift < size.bits());
    let bits = size.bits();
    bitfield(
        0x5300_0000,
        size,
        rd,
        rn,
        (bits - shift) % bits,
        bits - 1 - shift,
    )
}

/// `lsr rd, rn, #shift`.
pub const fn lsr_imm(size: Size, rd: Reg, rn: Reg, shift: u32) -> u32 {
    bitfield(0x5300_0000, size, rd, rn, shift, size.bits() - 1)
}

/// `asr rd, rn, #shift`.
pub const fn asr_imm(size: Size, rd: Reg, rn: Reg, shift: u32) -> u32 {
    bitfield(0x1300_0000, size, rd, rn, shift, size.bits() - 1)
}

/// `ror rd, rn, #shift`, which is `extr rd, rn, rn, #shift`.
pub const fn ror_imm(size: Size, rd: Reg, rn: Reg, shift: u32) -> u32 {
    assert!(shift < size.bits());
    let n = match size {
        Size::W => 0,
        Size::X => 1 << 22,
    };
    0x1380_0000 | size.sf() | n | rn.number() << 16 | shift << 10 | rn.number() << 5 | rd.number()
}

/// A SIMD and floating-point register number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VReg(u8);

impl VReg {
    pub const fn new(number: u8) -> Self {
        assert!(number < 32);
        Self(number)
    }

    pub const fn number(self) -> u32 {
        self.0 as u32
    }
}

/// Width of a SIMD and floating-point transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VSize {
    S,
    D,
    Q,
}

impl VSize {
    const fn bytes(self) -> u32 {
        match self {
            Self::S => 4,
            Self::D => 8,
            Self::Q => 16,
        }
    }
}

const fn unsigned_offset(base: u32, scale: u32, rt: u32, rn: Reg, offset: u32) -> u32 {
    assert!(offset.is_multiple_of(scale) && offset / scale < 1 << 12);
    base | (offset / scale) << 10 | rn.number() << 5 | rt
}

/// `ldr rt, [rn, #offset]`; `rn` 31 is SP.
pub const fn ldr(size: Size, rt: Reg, rn: Reg, offset: u32) -> u32 {
    match size {
        Size::W => unsigned_offset(0xB940_0000, 4, rt.number(), rn, offset),
        Size::X => unsigned_offset(0xF940_0000, 8, rt.number(), rn, offset),
    }
}

/// Sign-extending load of a byte, halfword or word.
pub const fn ldr_signed(size: Size, bytes: u32, rt: Reg, rn: Reg) -> u32 {
    let base = match (size, bytes) {
        (Size::W, 1) => 0x39c0_0000,
        (Size::W, 2) => 0x79c0_0000,
        (Size::X, 1) => 0x3980_0000,
        (Size::X, 2) => 0x7980_0000,
        (Size::X, 4) => 0xb980_0000,
        _ => panic!("invalid signed load width"),
    };
    base | rn.number() << 5 | rt.number()
}

/// `str rt, [rn, #offset]`; `rn` 31 is SP.
pub const fn str(size: Size, rt: Reg, rn: Reg, offset: u32) -> u32 {
    match size {
        Size::W => unsigned_offset(0xB900_0000, 4, rt.number(), rn, offset),
        Size::X => unsigned_offset(0xF900_0000, 8, rt.number(), rn, offset),
    }
}

/// `ldr rt, [rn, wm, uxtw]`, or scaled by the access size with `scaled`:
/// the window form of a guest access.
pub const fn ldr_reg(size: Size, rt: Reg, rn: Reg, rm: Reg, scaled: bool) -> u32 {
    register_offset(0xB860_4800, size, rt, rn, rm, scaled)
}

/// `str rt, [rn, wm, uxtw]`, or scaled by the access size with `scaled`.
pub const fn str_reg(size: Size, rt: Reg, rn: Reg, rm: Reg, scaled: bool) -> u32 {
    register_offset(0xB820_4800, size, rt, rn, rm, scaled)
}

/// Select an unscaled 64-bit index (LSL #0) for a register-offset
/// load/store encoded with the 32-bit UXTW window helpers.
pub const fn with_x_index(word: u32) -> u32 {
    assert!(word & 0x0000_fc00 == 0x4800);
    word | (1 << 13)
}

/// Narrow window accesses: `[rn, wm, uxtw]` with a byte or halfword.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Narrow {
    /// `ldrb`/`strb`.
    Byte = 0x3860_4800,
    /// `ldrh`/`strh`.
    Half = 0x7860_4800,
    /// `ldrsb` to a W register.
    SignedByte = 0x38E0_4800,
    /// `ldrsh` to a W register.
    SignedHalf = 0x78E0_4800,
}

/// `ldrb`/`ldrh`/`ldrsb`/`ldrsh` `wt, [rn, wm, uxtw]`.
pub const fn ldr_narrow(narrow: Narrow, rt: Reg, rn: Reg, rm: Reg) -> u32 {
    narrow as u32 | rm.number() << 16 | rn.number() << 5 | rt.number()
}

/// `strb`/`strh` `wt, [rn, wm, uxtw]`; panics on a signed form.
pub const fn str_narrow(narrow: Narrow, rt: Reg, rn: Reg, rm: Reg) -> u32 {
    assert!(matches!(narrow, Narrow::Byte | Narrow::Half));
    (narrow as u32 & !(1 << 22)) | rm.number() << 16 | rn.number() << 5 | rt.number()
}

const fn register_offset(base: u32, size: Size, rt: Reg, rn: Reg, rm: Reg, scaled: bool) -> u32 {
    let size = match size {
        Size::W => 0,
        Size::X => 1 << 30,
    };
    base | size | rm.number() << 16 | (scaled as u32) << 12 | rn.number() << 5 | rt.number()
}

/// `ldur rt, [rn, #offset]` with an unscaled signed offset.
pub const fn ldur(size: Size, rt: Reg, rn: Reg, offset: i32) -> u32 {
    unscaled(0xB840_0000, size, rt, rn, offset)
}

/// `stur rt, [rn, #offset]` with an unscaled signed offset.
pub const fn stur(size: Size, rt: Reg, rn: Reg, offset: i32) -> u32 {
    unscaled(0xB800_0000, size, rt, rn, offset)
}

const fn unscaled(base: u32, size: Size, rt: Reg, rn: Reg, offset: i32) -> u32 {
    assert!(offset >= -256 && offset < 256);
    let size = match size {
        Size::W => 0,
        Size::X => 1 << 30,
    };
    base | size | (offset as u32 & 0x1ff) << 12 | rn.number() << 5 | rt.number()
}

/// `ldr st/dt/qt, [rn, #offset]`.
pub const fn ldr_v(size: VSize, rt: VReg, rn: Reg, offset: u32) -> u32 {
    match size {
        VSize::S => unsigned_offset(0xBD40_0000, 4, rt.number(), rn, offset),
        VSize::D => unsigned_offset(0xFD40_0000, 8, rt.number(), rn, offset),
        VSize::Q => unsigned_offset(0x3DC0_0000, 16, rt.number(), rn, offset),
    }
}

/// `str st/dt/qt, [rn, #offset]`.
pub const fn str_v(size: VSize, rt: VReg, rn: Reg, offset: u32) -> u32 {
    match size {
        VSize::S => unsigned_offset(0xBD00_0000, 4, rt.number(), rn, offset),
        VSize::D => unsigned_offset(0xFD00_0000, 8, rt.number(), rn, offset),
        VSize::Q => unsigned_offset(0x3D80_0000, 16, rt.number(), rn, offset),
    }
}

const fn indexed(base: u32, size: Size, index: Index, rt: Reg, rn: Reg, offset: i32) -> u32 {
    assert!(offset >= -256 && offset < 256);
    let index = match index {
        Index::Post => 1,
        Index::Pre => 3,
        Index::Offset => panic!("use the unsigned or unscaled offset forms"),
    };
    let size = match size {
        Size::W => 0x8000_0000,
        Size::X => 0xC000_0000,
    };
    base | size | (offset as u32 & 0x1ff) << 12 | index << 10 | rn.number() << 5 | rt.number()
}

/// `ldr rt, [rn], #offset` or `ldr rt, [rn, #offset]!`; `rn` 31 is SP.
pub const fn ldr_indexed(size: Size, index: Index, rt: Reg, rn: Reg, offset: i32) -> u32 {
    indexed(0x3840_0000, size, index, rt, rn, offset)
}

/// `ldrb wt, [rn], #offset` or `ldrb wt, [rn, #offset]!`.
pub const fn ldrb_indexed(index: Index, rt: Reg, rn: Reg, offset: i32) -> u32 {
    indexed(0x3840_0000, Size::W, index, rt, rn, offset) & !(3 << 30)
}

/// `str rt, [rn], #offset` or `str rt, [rn, #offset]!`; `rn` 31 is SP.
pub const fn str_indexed(size: Size, index: Index, rt: Reg, rn: Reg, offset: i32) -> u32 {
    indexed(0x3800_0000, size, index, rt, rn, offset)
}

/// Addressing of a register pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Index {
    /// `[rn], #offset`.
    Post = 1,
    /// `[rn, #offset]`.
    Offset = 2,
    /// `[rn, #offset]!`.
    Pre = 3,
}

const fn pair(base: u32, scale: u32, index: Index, rt: u32, rt2: u32, rn: Reg, offset: i32) -> u32 {
    assert!(offset % scale as i32 == 0);
    let scaled = offset / scale as i32;
    assert!(scaled >= -64 && scaled < 64);
    base | (index as u32) << 23 | (scaled as u32 & 0x7f) << 15 | rt2 << 10 | rn.number() << 5 | rt
}

/// `stp rt, rt2` with `index` addressing; `rn` 31 is SP.
pub const fn stp(size: Size, index: Index, rt: Reg, rt2: Reg, rn: Reg, offset: i32) -> u32 {
    match size {
        Size::W => pair(0x2800_0000, 4, index, rt.number(), rt2.number(), rn, offset),
        Size::X => pair(0xA800_0000, 8, index, rt.number(), rt2.number(), rn, offset),
    }
}

/// `ldp rt, rt2` with `index` addressing; `rn` 31 is SP.
pub const fn ldp(size: Size, index: Index, rt: Reg, rt2: Reg, rn: Reg, offset: i32) -> u32 {
    stp(size, index, rt, rt2, rn, offset) | 1 << 22
}

/// `stp st/dt/qt, st2/dt2/qt2` with `index` addressing.
pub const fn stp_v(size: VSize, index: Index, rt: VReg, rt2: VReg, rn: Reg, offset: i32) -> u32 {
    let base = match size {
        VSize::S => 0x2C00_0000,
        VSize::D => 0x6C00_0000,
        VSize::Q => 0xAC00_0000,
    };
    pair(
        base,
        size.bytes(),
        index,
        rt.number(),
        rt2.number(),
        rn,
        offset,
    )
}

/// `ldp dt/qt, dt2/qt2` with `index` addressing.
pub const fn ldp_v(size: VSize, index: Index, rt: VReg, rt2: VReg, rn: Reg, offset: i32) -> u32 {
    stp_v(size, index, rt, rt2, rn, offset) | 1 << 22
}

/// Condition codes, by encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cond {
    Eq = 0,
    Ne,
    Hs,
    Lo,
    Mi,
    Pl,
    Vs,
    Vc,
    Hi,
    Ls,
    Ge,
    Lt,
    Gt,
    Le,
}

impl Cond {
    /// The opposite condition.
    pub const fn invert(self) -> Self {
        // Conditions pair up by their low bit; `Le` + 1 would be `al`.
        match self as u8 ^ 1 {
            0 => Self::Eq,
            1 => Self::Ne,
            2 => Self::Hs,
            3 => Self::Lo,
            4 => Self::Mi,
            5 => Self::Pl,
            6 => Self::Vs,
            7 => Self::Vc,
            8 => Self::Hi,
            9 => Self::Ls,
            10 => Self::Ge,
            11 => Self::Lt,
            12 => Self::Gt,
            _ => Self::Le,
        }
    }
}

const fn displacement(offset: i32, bits: u32) -> u32 {
    assert!(offset % 4 == 0);
    let words = offset / 4;
    assert!(words >= -(1 << (bits - 1)) && words < 1 << (bits - 1));
    words as u32 & ((1 << bits) - 1)
}

/// `b` to `offset` bytes from this instruction.
pub const fn b(offset: i32) -> u32 {
    0x1400_0000 | displacement(offset, 26)
}

/// `bl` to `offset` bytes from this instruction.
pub const fn bl(offset: i32) -> u32 {
    0x9400_0000 | displacement(offset, 26)
}

/// `b.cond` to `offset` bytes from this instruction.
pub const fn b_cond(cond: Cond, offset: i32) -> u32 {
    0x5400_0000 | displacement(offset, 19) << 5 | cond as u32
}

/// `cbz` (or `cbnz` when `nonzero`) to `offset` bytes from this instruction.
pub const fn cbz(size: Size, nonzero: bool, rt: Reg, offset: i32) -> u32 {
    0x3400_0000 | size.sf() | (nonzero as u32) << 24 | displacement(offset, 19) << 5 | rt.number()
}

/// `tbz` (or `tbnz` when `nonzero`) on `bit` to `offset` bytes from this
/// instruction.
pub const fn tbz(nonzero: bool, rt: Reg, bit: u32, offset: i32) -> u32 {
    assert!(bit < 64);
    0x3600_0000
        | (bit >> 5) << 31
        | (nonzero as u32) << 24
        | (bit & 31) << 19
        | displacement(offset, 14) << 5
        | rt.number()
}

/// `adr rd`, `offset` bytes from this instruction.
pub const fn adr(rd: Reg, offset: i32) -> u32 {
    assert!(offset >= -(1 << 20) && offset < 1 << 20);
    let imm = offset as u32;
    0x1000_0000 | (imm & 3) << 29 | (imm >> 2 & 0x7ffff) << 5 | rd.number()
}

/// `ldr Xt, label` with a PC-relative literal.
pub const fn ldr_literal(rt: Reg, offset: i32) -> u32 {
    0x5800_0000 | displacement(offset, 19) << 5 | rt.number()
}

/// `csinc rd, rn, rm, cond`.
pub const fn csinc(size: Size, rd: Reg, rn: Reg, rm: Reg, cond: Cond) -> u32 {
    0x1A80_0400
        | size.sf()
        | rm.number() << 16
        | (cond as u32) << 12
        | rn.number() << 5
        | rd.number()
}

/// `cset rd, cond`.
pub const fn cset(size: Size, rd: Reg, cond: Cond) -> u32 {
    csinc(size, rd, Reg::ZR, Reg::ZR, cond.invert())
}

/// `csetm rd, cond`.
pub const fn csetm(size: Size, rd: Reg, cond: Cond) -> u32 {
    0x5a9f_03e0 | size.sf() | (cond.invert() as u32) << 12 | rd.number()
}

/// `csel rd, rn, rm, cond`.
pub const fn csel(size: Size, rd: Reg, rn: Reg, rm: Reg, cond: Cond) -> u32 {
    0x1A80_0000
        | size.sf()
        | rm.number() << 16
        | (cond as u32) << 12
        | rn.number() << 5
        | rd.number()
}

/// `fmov dd, dn`, clearing the upper bits of the destination.
pub const fn fmov_d(rd: VReg, rn: VReg) -> u32 {
    0x1E60_4000 | rn.number() << 5 | rd.number()
}

/// `fcsel dd, dn, dm, cond`.
pub const fn fcsel(rd: VReg, rn: VReg, rm: VReg, cond: Cond) -> u32 {
    0x1E60_0C00 | rm.number() << 16 | (cond as u32) << 12 | rn.number() << 5 | rd.number()
}

/// `cfinv` (FEAT_FlagM): inverts C, which flips the carry sense.
pub const CFINV: u32 = 0xD500_401F;

/// `axflag` (FEAT_FlagM2): converts AArch64 floating-point compare flags to x86-style NZCV.
pub const AXFLAG: u32 = 0xD500_405F;

/// `xaflag` (FEAT_FlagM2): converts x86-style NZCV flags back to AArch64 compare flags.
pub const XAFLAG: u32 = 0xD500_403F;

/// `rmif xn, #rotate, #mask` (FEAT_FlagM): rotates `xn` right and inserts
/// its low four bits into the NZCV bits selected by `mask`.
pub const fn rmif(rn: Reg, rotate: u32, mask: u32) -> u32 {
    assert!(rotate < 64 && mask < 16);
    0xBA00_0400 | rotate << 15 | rn.number() << 5 | mask
}

/// `br rn`.
pub const fn br(rn: Reg) -> u32 {
    0xD61F_0000 | rn.number() << 5
}

/// `blr rn`.
pub const fn blr(rn: Reg) -> u32 {
    0xD63F_0000 | rn.number() << 5
}

/// `mrs rt, nzcv`.
pub const fn mrs_nzcv(rt: Reg) -> u32 {
    0xD53B_4200 | rt.number()
}

/// `mrs rt, cntvct_el0`.
pub const fn mrs_cntvct(rt: Reg) -> u32 {
    0xD53B_E040 | rt.number()
}

/// `mrs rt, fpsr`.
pub const fn mrs_fpsr(rt: Reg) -> u32 {
    0xD53B_4420 | rt.number()
}

/// `mrs rt, fpcr`.
pub const fn mrs_fpcr(rt: Reg) -> u32 {
    0xD53B_4400 | rt.number()
}

/// `msr fpcr, rt`.
pub const fn msr_fpcr(rt: Reg) -> u32 {
    0xD51B_4400 | rt.number()
}

/// Scalar or packed binary32/64 square root.
pub const fn fsqrt(scalar: bool, double: bool, rd: VReg, rn: VReg) -> u32 {
    let base = if scalar { 0x1E21_C000 } else { 0x6EA1_F800 };
    base | (double as u32) << 22 | rn.number() << 5 | rd.number()
}

/// `msr fpsr, rt`.
pub const fn msr_fpsr(rt: Reg) -> u32 {
    0xD51B_4420 | rt.number()
}

/// `msr nzcv, rt`.
pub const fn msr_nzcv(rt: Reg) -> u32 {
    0xD51B_4200 | rt.number()
}

/// `ret rn`.
pub const fn ret(rn: Reg) -> u32 {
    0xD65F_0000 | rn.number() << 5
}

/// `brk #imm`.
pub const fn brk(imm: u16) -> u32 {
    0xD420_0000 | (imm as u32) << 5
}

/// `nop`.
pub const NOP: u32 = 0xD503_201F;

/// `dmb ishst`.
pub const DMB_ISHST: u32 = 0xD503_3ABF;
/// `dmb ish`.
pub const DMB_ISH: u32 = 0xD503_3BBF;

/// A vector arrangement: lane size and count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arr {
    B8,
    B16,
    H4,
    H8,
    S2,
    S4,
    D2,
}

impl Arr {
    /// The arrangement with `log2` lanes of bytes, 64 or 128 bits wide.
    pub const fn new(log2: u32, full: bool) -> Self {
        match (log2, full) {
            (0, false) => Self::B8,
            (0, true) => Self::B16,
            (1, false) => Self::H4,
            (1, true) => Self::H8,
            (2, false) => Self::S2,
            (2, true) => Self::S4,
            (3, _) => Self::D2,
            _ => panic!("no such arrangement"),
        }
    }

    const fn q(self) -> u32 {
        match self {
            Self::B16 | Self::H8 | Self::S4 | Self::D2 => 1 << 30,
            _ => 0,
        }
    }

    /// Log2 of the lane size in bytes.
    pub const fn log2(self) -> u32 {
        match self {
            Self::B8 | Self::B16 => 0,
            Self::H4 | Self::H8 => 1,
            Self::S2 | Self::S4 => 2,
            Self::D2 => 3,
        }
    }

    /// Lane size in bits.
    pub const fn bits(self) -> u32 {
        8 << self.log2()
    }
}

/// Three-register integer operations of the same arrangement, by U and
/// opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Same {
    Add = 0x10,
    Sub = 0x20 | 0x10,
    Sqadd = 0x01,
    Uqadd = 0x20 | 0x01,
    Sqsub = 0x05,
    Uqsub = 0x20 | 0x05,
    Cmeq = 0x20 | 0x11,
    Cmgt = 0x06,
    Mul = 0x13,
    Smax = 0x0c,
    Smin = 0x0d,
    Umax = 0x20 | 0x0c,
    Umin = 0x20 | 0x0d,
    Urhadd = 0x20 | 0x02,
    Sshl = 0x08,
    Ushl = 0x20 | 0x08,
    Addp = 0x17,
    Uabd = 0x20 | 0x0e,
}

/// `<op> vd.<arr>, vn.<arr>, vm.<arr>`.
pub const fn vsame(op: Same, arr: Arr, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    let (u, opcode) = ((op as u32) >> 5, op as u32 & 0x1f);
    assert!(
        arr.log2() < 3
            || matches!(
                op,
                Same::Add | Same::Sub | Same::Sshl | Same::Ushl | Same::Uqsub | Same::Cmeq
            )
    );
    0x0E20_0400
        | arr.q()
        | u << 29
        | arr.log2() << 22
        | rm.number() << 16
        | opcode << 11
        | rn.number() << 5
        | rd.number()
}

/// Bitwise operations, by U and the size field that selects them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Logic {
    And = 0,
    Bic = 1,
    Orr = 2,
    Eor = 4,
    Bsl = 5,
    /// Inserts vn where vm is set.
    Bit = 6,
    /// Inserts vn where vm is clear.
    Bif = 7,
}

/// `<op> vd, vn, vm` over 8 or 16 bytes.
pub const fn vlogic(op: Logic, full: bool, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    let (u, size) = ((op as u32) >> 2, op as u32 & 3);
    0x0E20_1C00
        | (full as u32) << 30
        | u << 29
        | size << 22
        | rm.number() << 16
        | rn.number() << 5
        | rd.number()
}

/// `mov vd, vn` over 8 or 16 bytes.
pub const fn vmov(full: bool, rd: VReg, rn: VReg) -> u32 {
    vlogic(Logic::Orr, full, rd, rn, rn)
}

/// Single-precision operations, by U, the size field's high bit and
/// opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Float {
    Fadd = 0x1a,
    Fsub = 0x40 | 0x1a,
    Fmul = 0x20 | 0x1b,
    Fdiv = 0x20 | 0x1f,
    Fcmeq = 0x1c,
    Fcmge = 0x20 | 0x1c,
    Fcmgt = 0x60 | 0x1c,
}

/// `<op> vd.<2s/4s>, vn, vm`.
pub const fn vfloat(op: Float, full: bool, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    let (u, a, opcode) = ((op as u32) >> 5 & 1, (op as u32) >> 6, op as u32 & 0x1f);
    0x0E20_0400
        | (full as u32) << 30
        | u << 29
        | a << 23
        | rm.number() << 16
        | opcode << 11
        | rn.number() << 5
        | rd.number()
}

/// `<op> vd.2d, vn.2d, vm.2d` (`fadd`/`fsub`/`fmul`/`fdiv`).
pub const fn vfloat_2d(op: Float, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    vfloat(op, true, rd, rn, rm) | 1 << 22
}

/// `fmla`/`fmls vd.<4s/2d>, vn, vm`: `vd = vd ± vn * vm`, rounded once.
pub const fn vfmla(double: bool, sub: bool, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    0x4E20_CC00
        | (sub as u32) << 23
        | (double as u32) << 22
        | rm.number() << 16
        | rn.number() << 5
        | rd.number()
}

/// Floating compare masks in .4s/.2d, or the scalar S/D form.
pub const fn vcompare(op: Float, scalar: bool, double: bool, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    assert!(matches!(op, Float::Fcmeq | Float::Fcmge | Float::Fcmgt));
    vfloat(op, true, rd, rn, rm) | (scalar as u32) << 28 | (double as u32) << 22
}

/// Double-precision `fadd`/`fsub`/`fmul`/`fdiv dd, dn, dm`.
pub const fn dfloat(op: Float, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    sfloat(op, rd, rn, rm) | 1 << 22
}

/// `fnmsub dd, dn, dm, da`: dn * dm - da, rounded once.
pub const fn fnmsub(rd: VReg, rn: VReg, rm: VReg, ra: VReg) -> u32 {
    0x1F60_8000 | rm.number() << 16 | ra.number() << 10 | rn.number() << 5 | rd.number()
}

/// `fmadd dd, dn, dm, da`: da + dn * dm, rounded once.
pub const fn fmadd(rd: VReg, rn: VReg, rm: VReg, ra: VReg) -> u32 {
    0x1F40_0000 | rm.number() << 16 | ra.number() << 10 | rn.number() << 5 | rd.number()
}

/// `fmsub dd, dn, dm, da`: da - dn * dm, rounded once.
pub const fn fmsub(rd: VReg, rn: VReg, rm: VReg, ra: VReg) -> u32 {
    0x1F40_8000 | rm.number() << 16 | ra.number() << 10 | rn.number() << 5 | rd.number()
}

/// `fnmsub sd, sn, sm, sa`: sn * sm - sa, rounded once.
pub const fn fnmsub_s(rd: VReg, rn: VReg, rm: VReg, ra: VReg) -> u32 {
    0x1F20_8000 | rm.number() << 16 | ra.number() << 10 | rn.number() << 5 | rd.number()
}

/// `fmadd sd, sn, sm, sa`: sa + sn * sm, rounded once.
pub const fn fmadd_s(rd: VReg, rn: VReg, rm: VReg, ra: VReg) -> u32 {
    0x1F00_0000 | rm.number() << 16 | ra.number() << 10 | rn.number() << 5 | rd.number()
}

/// `fmsub sd, sn, sm, sa`: sa - sn * sm, rounded once.
pub const fn fmsub_s(rd: VReg, rn: VReg, rm: VReg, ra: VReg) -> u32 {
    0x1F00_8000 | rm.number() << 16 | ra.number() << 10 | rn.number() << 5 | rd.number()
}

/// `fneg vd.2d, vn.2d`.
pub const fn vfneg2d(rd: VReg, rn: VReg) -> u32 {
    0x6EE0_F800 | rn.number() << 5 | rd.number()
}

/// `ucvtf dd, xn`.
pub const fn ucvtf(rd: VReg, rn: Reg) -> u32 {
    0x9E63_0000 | rn.number() << 5 | rd.number()
}

/// `fcvtzu xd, dn`.
pub const fn fcvtzu(rd: Reg, rn: VReg) -> u32 {
    0x9E79_0000 | rn.number() << 5 | rd.number()
}

/// `mov dd, vn.d[1]`: the high lane as a scalar, the rest cleared.
pub const fn dup_high(rd: VReg, rn: VReg) -> u32 {
    0x5E18_0400 | rn.number() << 5 | rd.number()
}

/// `fcmp dn, dm`.
pub const fn fcmp(rn: VReg, rm: VReg) -> u32 {
    0x1E60_2000 | rm.number() << 16 | rn.number() << 5
}

/// `fcmpe dn, dm`: also raises invalid for a quiet NaN.
pub const fn fcmpe(rn: VReg, rm: VReg) -> u32 {
    fcmp(rn, rm) | 0x10
}

/// `fcmp dn, #0.0`.
pub const fn fcmp_zero(rn: VReg) -> u32 {
    0x1E60_2008 | rn.number() << 5
}

/// `fcmpe dn, #0.0`: also raises invalid for a quiet NaN.
pub const fn fcmpe_zero(rn: VReg) -> u32 {
    fcmp_zero(rn) | 0x10
}

/// `fcmp sn, sm`.
pub const fn fcmps(rn: VReg, rm: VReg) -> u32 {
    0x1E20_2000 | rm.number() << 16 | rn.number() << 5
}

/// `fcmpe sn, sm`: also raises invalid for a quiet NaN.
pub const fn fcmpes(rn: VReg, rm: VReg) -> u32 {
    fcmps(rn, rm) | 0x10
}

/// `fcmp sn, #0.0`.
pub const fn fcmps_zero(rn: VReg) -> u32 {
    0x1E20_2008 | rn.number() << 5
}

/// `fcmpe sn, #0.0`: also raises invalid for a quiet NaN.
pub const fn fcmpes_zero(rn: VReg) -> u32 {
    fcmps_zero(rn) | 0x10
}

/// Vector `faddp vd.<4s/2d>, vn, vm`.
pub const fn vfaddp(double: bool, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    0x6E20_D400 | (double as u32) << 22 | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// Scalar pairwise `faddp sd, vn.2s` or `faddp dd, vn.2d`.
pub const fn sfaddp(double: bool, rd: VReg, rn: VReg) -> u32 {
    0x7E30_D800 | (double as u32) << 22 | rn.number() << 5 | rd.number()
}

/// Scalar `fmin`/`fmax sd, sn, sm` or `dd, dn, dm`.
pub const fn fminmax(max: bool, double: bool, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    let op = if max { 0x4800 } else { 0x5800 };
    0x1E20_0000 | (double as u32) << 22 | op | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// Vector `fmin`/`fmax vd.<2s/4s/2d>, vn, vm`.
pub const fn vfminmax(max: bool, full: bool, double: bool, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    assert!(!double || full);
    0x0E20_F400
        | (full as u32) << 30
        | (!max as u32) << 23
        | (double as u32) << 22
        | rm.number() << 16
        | rn.number() << 5
        | rd.number()
}

/// Scalar `frecpe` (`!sqrt`) or `frsqrte` (`sqrt`) `sd/dd, sn/dn`.
pub const fn sfrecpe(sqrt: bool, double: bool, rd: VReg, rn: VReg) -> u32 {
    0x5EA1_D800 | (sqrt as u32) << 29 | (double as u32) << 22 | rn.number() << 5 | rd.number()
}

/// Vector `frecpe` (`!sqrt`) or `frsqrte` (`sqrt`) `vd.<2s/4s/2d>, vn`.
pub const fn vfrecpe(sqrt: bool, full: bool, double: bool, rd: VReg, rn: VReg) -> u32 {
    assert!(!double || full);
    0x0EA1_D800
        | (full as u32) << 30
        | (sqrt as u32) << 29
        | (double as u32) << 22
        | rn.number() << 5
        | rd.number()
}

/// Scalar `frint32z`/`frint32x`/`frint64z`/`frint64x sd/dd, sn/dn` (FEAT_FRINTTS).
pub const fn sfrint_ts(bits64: bool, double: bool, truncate: bool, rd: VReg, rn: VReg) -> u32 {
    0x1E28_4000
        | (double as u32) << 22
        | (bits64 as u32) << 16
        | (!truncate as u32) << 15
        | rn.number() << 5
        | rd.number()
}

/// Vector `frint64z` (`truncate`) or `frint64x` (`!truncate`) `vd.2s/4s/2d, vn.2s/4s/2d` (FEAT_FRINTTS).
pub const fn vfrint64(full: bool, double: bool, truncate: bool, rd: VReg, rn: VReg) -> u32 {
    assert!(!double || full);
    0x0E21_F800
        | (full as u32) << 30
        | (!truncate as u32) << 29
        | (double as u32) << 22
        | rn.number() << 5
        | rd.number()
}

/// `tbl vd.<8b/16b>, {vn.16b{, v(n+1).16b}}, vm.<8b/16b>` for 1 or 2 table registers.
pub const fn vtbl(full: bool, regs: u32, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    assert!(regs == 1 || regs == 2);
    0x0E00_0000
        | (full as u32) << 30
        | rm.number() << 16
        | (regs - 1) << 13
        | rn.number() << 5
        | rd.number()
}

/// Vector by-element `fmul vd.<2s/4s/2d>, vn, vm.<s/d>[lane]`.
pub const fn vfmul_elem(full: bool, double: bool, rd: VReg, rn: VReg, rm: VReg, lane: u32) -> u32 {
    assert!(!double || full);
    assert!(lane < if double { 2 } else { 4 });
    let (h, l) = if double {
        (lane, 0)
    } else {
        (lane >> 1, lane & 1)
    };
    0x0F80_9000
        | (full as u32) << 30
        | (double as u32) << 22
        | l << 21
        | rm.number() << 16
        | h << 11
        | rn.number() << 5
        | rd.number()
}

/// Scalar by-element `fmul sd/dd, sn/dn, vm.<s/d>[lane]`.
pub const fn sfmul_elem(double: bool, rd: VReg, rn: VReg, rm: VReg, lane: u32) -> u32 {
    vfmul_elem(true, double, rd, rn, rm, lane) | 1 << 28
}

/// One-operand scalar floating-point operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unary {
    /// `fabs dd, dn`.
    Fabs = 0x1E60_C000,
    /// `fneg dd, dn`.
    Fneg = 0x1E61_4000,
    /// `frintn dd, dn`: to the nearest integer, ties to even.
    Frintn = 0x1E64_4000,
    /// `frintm dd, dn`: toward negative infinity.
    Frintm = 0x1E65_4000,
    /// `frintp dd, dn`: toward positive infinity.
    Frintp = 0x1E64_C000,
    /// `frintz dd, dn`: toward zero.
    Frintz = 0x1E65_C000,
    /// `fcvt dd, sn`.
    Widen = 0x1E22_C000,
    /// `fcvt sd, dn`.
    Narrow = 0x1E62_4000,
}

pub const fn unary(op: Unary, rd: VReg, rn: VReg) -> u32 {
    op as u32 | rn.number() << 5 | rd.number()
}

/// `scvtf dd, wn` (`W`) or `scvtf dd, xn` (`X`).
pub const fn scvtf(size: Size, rd: VReg, rn: Reg) -> u32 {
    0x1E62_0000 | size.sf() | rn.number() << 5 | rd.number()
}

/// `scvtf sd, wn` (`W`) or `scvtf sd, xn` (`X`).
pub const fn scvtf_s(size: Size, rd: VReg, rn: Reg) -> u32 {
    0x1E22_0000 | size.sf() | rn.number() << 5 | rd.number()
}

/// `fcvtns` (nearest) or `fcvtzs` (`truncate`) from `dn` to `wd`/`xd`.
pub const fn fcvt_int(size: Size, truncate: bool, rd: Reg, rn: VReg) -> u32 {
    fcvt_int_mode(size, if truncate { 3 } else { 0 }, rd, rn)
}

/// `fcvtns`/`fcvtms`/`fcvtps`/`fcvtzs` from `dn` to `wd`/`xd` for x87 RC 0..=3.
pub const fn fcvt_int_mode(size: Size, rounding: u8, rd: Reg, rn: VReg) -> u32 {
    let base = match rounding {
        0 => 0x1E60_0000, // fcvtns (nearest even)
        1 => 0x1E70_0000, // fcvtms (floor, -Inf)
        2 => 0x1E68_0000, // fcvtps (ceil, +Inf)
        _ => 0x1E78_0000, // fcvtzs (toward zero)
    };
    base | size.sf() | rn.number() << 5 | rd.number()
}

/// `fcvtns`/`fcvtms`/`fcvtps`/`fcvtzs` from `sn` to `wd`/`xd` for x87 RC 0..=3.
pub const fn fcvt_int_s_mode(size: Size, rounding: u8, rd: Reg, rn: VReg) -> u32 {
    fcvt_int_mode(size, rounding, rd, rn) & !(1 << 22)
}

/// `fcmgt sd, sn, sm`: the scalar compare, all ones when greater.
pub const fn sfcmgt(rd: VReg, rn: VReg, rm: VReg) -> u32 {
    vfloat(Float::Fcmgt, true, rd, rn, rm) | 1 << 28
}

/// `fcvtns` (nearest) or `fcvtzs` (`truncate`) `vd.2s/4s, vn.2s/4s`.
pub const fn vtoint(truncate: bool, full: bool, rd: VReg, rn: VReg) -> u32 {
    let base = if truncate { 0x0EA1_B800 } else { 0x0E21_A800 };
    base | (full as u32) << 30 | rn.number() << 5 | rd.number()
}

/// `frint32z` (`truncate`) or `frint32x` (`!truncate`) `vd.2s/4s/2d, vn.2s/4s/2d` (FEAT_FRINTTS).
pub const fn vfrint32(full: bool, double: bool, truncate: bool, rd: VReg, rn: VReg) -> u32 {
    0x0E21_E800
        | (full as u32) << 30
        | (!truncate as u32) << 29
        | (double as u32) << 22
        | rn.number() << 5
        | rd.number()
}

/// `fcvtns`/`fcvtms`/`fcvtps`/`fcvtzs vd.<4s/2d>, vn.<4s/2d>` for x87 RC 0..=3.
pub const fn vfcvt_int_mode(double: bool, rounding: u8, rd: VReg, rn: VReg) -> u32 {
    let base = match rounding {
        0 => 0x4E21_A800, // fcvtns (nearest even)
        1 => 0x4E21_B800, // fcvtms (floor, -Inf)
        2 => 0x4EA1_A800, // fcvtps (ceil, +Inf)
        _ => 0x4EA1_B800, // fcvtzs (toward zero)
    };
    base | (double as u32) << 22 | rn.number() << 5 | rd.number()
}

/// `fcvtzs vd.2d, vn.2d`.
pub const fn vfcvtzs_2d(rd: VReg, rn: VReg) -> u32 {
    vfcvt_int_mode(true, 3, rd, rn)
}

/// `fcvtns vd.2d, vn.2d`.
pub const fn vfcvtns_2d(rd: VReg, rn: VReg) -> u32 {
    vfcvt_int_mode(true, 0, rd, rn)
}

/// `xtn vd.2s, vn.2d` (extract low 32 bits of each 64-bit lane, zeroing upper 64 bits).
pub const fn vxtn_2s(rd: VReg, rn: VReg) -> u32 {
    0x0EA1_2800 | rn.number() << 5 | rd.number()
}

/// `scvtf vd.4s, vn.4s`.
pub const fn vfromint(rd: VReg, rn: VReg) -> u32 {
    0x4E21_D800 | rn.number() << 5 | rd.number()
}

/// `sxtl vd.2d, vn.2s` (`sshll vd.2d, vn.2s, #0`).
pub const fn vsxtl_2d(rd: VReg, rn: VReg) -> u32 {
    0x0F20_A400 | rn.number() << 5 | rd.number()
}

/// `sxtl`/`uxtl vd.<2×arr>, vn.<arr>` on the low half, or `sxtl2`/`uxtl2`
/// on the high half when `arr` is 128 bits wide.
pub const fn vxtl(signed: bool, arr: Arr, rd: VReg, rn: VReg) -> u32 {
    assert!(arr.log2() < 3);
    0x0F00_A400
        | arr.q()
        | (!signed as u32) << 29
        | arr.bits() << 16
        | rn.number() << 5
        | rd.number()
}

/// `scvtf vd.2d, vn.2d`.
pub const fn vfromint_2d(rd: VReg, rn: VReg) -> u32 {
    0x4E61_D800 | rn.number() << 5 | rd.number()
}

/// `fcvtl vd.2d, vn.2s`.
pub const fn vwiden(rd: VReg, rn: VReg) -> u32 {
    0x0E61_7800 | rn.number() << 5 | rd.number()
}

/// `fcvtn vd.2s, vn.2d` (narrows two f64 lanes to f32, zeroing upper 64 bits).
pub const fn vnarrow_f(rd: VReg, rn: VReg) -> u32 {
    0x0E61_6800 | rn.number() << 5 | rd.number()
}

/// `ext vd.16b, vn.16b, vm.16b, #bytes`.
pub const fn vext(rd: VReg, rn: VReg, rm: VReg, bytes: u32) -> u32 {
    0x6E00_0000 | rm.number() << 16 | bytes << 11 | rn.number() << 5 | rd.number()
}

/// `umaxv sd, vn.4s`.
pub const fn umaxv(rd: VReg, rn: VReg) -> u32 {
    0x6EB0_A800 | rn.number() << 5 | rd.number()
}

/// `uaddlv <v>d, vn.<t>`: the sum of all lanes, in one twice as wide.
pub const fn uaddlv(arr: Arr, rd: VReg, rn: VReg) -> u32 {
    0x2E30_3800 | arr.q() | arr.log2() << 22 | rn.number() << 5 | rd.number()
}

/// `<op> sd, sn, sm`: the scalar single-precision form.
pub const fn sfloat(op: Float, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    let opcode = match op {
        Float::Fadd => 0x2800,
        Float::Fsub => 0x3800,
        Float::Fmul => 0x0800,
        Float::Fdiv => 0x1800,
        _ => panic!("no scalar form"),
    };
    0x1E20_0000 | opcode | rm.number() << 16 | rn.number() << 5 | rd.number()
}

/// Permutes, by opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permute {
    Uzp1 = 1,
    Trn1 = 2,
    Zip1 = 3,
    Uzp2 = 5,
    Trn2 = 6,
    Zip2 = 7,
}

/// `<op> vd.<arr>, vn.<arr>, vm.<arr>`.
pub const fn vpermute(op: Permute, arr: Arr, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    0x0E00_0800
        | arr.q()
        | arr.log2() << 22
        | rm.number() << 16
        | (op as u32) << 12
        | rn.number() << 5
        | rd.number()
}

/// Narrowing moves, by U and opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Narrowing {
    Xtn = 0x12,
    Sqxtn = 0x14,
    Sqxtun = 0x20 | 0x12,
}

/// `<op> vd.<arr>, vn.<2×arr>`, into the high half of vd (the `2` form)
/// when `arr` is 128 bits wide.
pub const fn vnarrow(op: Narrowing, arr: Arr, rd: VReg, rn: VReg) -> u32 {
    let (u, opcode) = ((op as u32) >> 5, op as u32 & 0x1f);
    assert!(arr.log2() < 3);
    0x0E20_0800
        | arr.q()
        | u << 29
        | arr.log2() << 22
        | opcode << 12
        | rn.number() << 5
        | rd.number()
}

/// `not vd, vn` over 8 or 16 bytes.
pub const fn vnot(full: bool, rd: VReg, rn: VReg) -> u32 {
    0x2E20_5800 | (full as u32) << 30 | rn.number() << 5 | rd.number()
}

/// Shifts by an immediate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftImm {
    Shl,
    Ushr,
    Sshr,
}

/// `<op> vd.<arr>, vn.<arr>, #shift`: `shl` takes 0 to the lane size
/// minus 1, the right shifts 1 to the lane size.
pub const fn vshift(op: ShiftImm, arr: Arr, rd: VReg, rn: VReg, shift: u32) -> u32 {
    let bits = arr.bits();
    let (u, opcode, immhb) = match op {
        ShiftImm::Shl => {
            assert!(shift < bits);
            (0, 0x0a, bits + shift)
        }
        ShiftImm::Ushr | ShiftImm::Sshr => {
            assert!(shift >= 1 && shift <= bits);
            (
                (op as u32 == ShiftImm::Ushr as u32) as u32,
                0,
                2 * bits - shift,
            )
        }
    };
    0x0F00_0400 | arr.q() | u << 29 | immhb << 16 | opcode << 11 | rn.number() << 5 | rd.number()
}

/// Unsigned shift right and accumulate, with the same immediate as USHR.
pub const fn vusra(arr: Arr, rd: VReg, rn: VReg, shift: u32) -> u32 {
    vshift(ShiftImm::Ushr, arr, rd, rn, shift) | (1 << 12)
}

/// `shrn vd.<arr>, vn.<2×arr>, #shift`, or `shrn2` when `arr` is 128 bits
/// wide.
pub const fn vshrn(arr: Arr, rd: VReg, rn: VReg, shift: u32) -> u32 {
    let bits = arr.bits();
    assert!(arr.log2() < 3 && shift >= 1 && shift <= bits);
    0x0F00_8400 | arr.q() | (2 * bits - shift) << 16 | rn.number() << 5 | rd.number()
}

/// `rshrn vd.<arr>, vn.<2×arr>, #shift`, or `rshrn2` when `arr` is 128
/// bits wide: `shrn` that adds half of the dropped unit first.
pub const fn vrshrn(arr: Arr, rd: VReg, rn: VReg, shift: u32) -> u32 {
    vshrn(arr, rd, rn, shift) | 1 << 11
}

/// `uaddlp vd.<2×arr>, vn.<arr>`: sums adjacent unsigned lanes.
pub const fn vaddlp(arr: Arr, rd: VReg, rn: VReg) -> u32 {
    0x2E20_2800 | arr.q() | arr.log2() << 22 | rn.number() << 5 | rd.number()
}

/// `smull`/`umull vd.<2×arr>, vn.<arr>, vm.<arr>` on the low half, or
/// `smull2`/`umull2` on the high half when `arr` is 128 bits wide.
pub const fn vmull(signed: bool, arr: Arr, rd: VReg, rn: VReg, rm: VReg) -> u32 {
    assert!(arr.log2() < 3);
    0x0E20_C000
        | arr.q()
        | (!signed as u32) << 29
        | arr.log2() << 22
        | rm.number() << 16
        | rn.number() << 5
        | rd.number()
}

const fn imm5(log2: u32, index: u32) -> u32 {
    assert!(index < 16 >> log2);
    (index << 1 | 1) << log2
}

/// `dup vd.<arr>, wn` (or `xn` for 64-bit lanes).
pub const fn vdup(arr: Arr, rd: VReg, rn: Reg) -> u32 {
    0x0E00_0C00 | arr.q() | imm5(arr.log2(), 0) << 16 | rn.number() << 5 | rd.number()
}

/// `dup vd.<arr>, vn.<element>[lane]`.
pub const fn vdup_lane(arr: Arr, rd: VReg, rn: VReg, lane: u32) -> u32 {
    0x0E00_0400 | arr.q() | imm5(arr.log2(), lane) << 16 | rn.number() << 5 | rd.number()
}

/// `mov vd.<lane>[to], vn.<lane>[from]` with lanes of `1 << log2` bytes.
pub const fn vins(log2: u32, rd: VReg, to: u32, rn: VReg, from: u32) -> u32 {
    0x6E00_0400 | imm5(log2, to) << 16 | (from << log2) << 11 | rn.number() << 5 | rd.number()
}

/// `mov vd.<lane>[to], wn` (or `xn`) with lanes of `1 << log2` bytes.
pub const fn vins_general(log2: u32, rd: VReg, to: u32, rn: Reg) -> u32 {
    0x4E00_1C00 | imm5(log2, to) << 16 | rn.number() << 5 | rd.number()
}

/// `umov wd, vn.<lane>[index]` (`xd` for 64-bit lanes).
pub const fn vumov(log2: u32, rd: Reg, rn: VReg, index: u32) -> u32 {
    let q = if log2 == 3 { 1 << 30 } else { 0 };
    0x0E00_3C00 | q | imm5(log2, index) << 16 | rn.number() << 5 | rd.number()
}

/// `fmov sd, wn` (`W`) or `fmov dd, xn` (`X`): zeroes the rest of vd.
pub const fn fmov_to_v(size: Size, rd: VReg, rn: Reg) -> u32 {
    let base = match size {
        Size::W => 0x1E27_0000,
        Size::X => 0x9E67_0000,
    };
    base | rn.number() << 5 | rd.number()
}

/// `fmov wd, sn` (`W`) or `fmov xd, dn` (`X`).
pub const fn fmov_from_v(size: Size, rd: Reg, rn: VReg) -> u32 {
    let base = match size {
        Size::W => 0x1E26_0000,
        Size::X => 0x9E66_0000,
    };
    base | rn.number() << 5 | rd.number()
}

/// `movi vd.16b, #imm`.
pub const fn vmovi_bytes(rd: VReg, imm: u8) -> u32 {
    let imm = imm as u32;
    0x4F00_E400 | (imm >> 5) << 16 | (imm & 0x1f) << 5 | rd.number()
}

/// `movi vd.2d, #0`, or `movi dd, #0` unless `full`.
pub const fn vzero(full: bool, rd: VReg) -> u32 {
    0x2F00_E400 | (full as u32) << 30 | rd.number()
}

/// Width of a SIMD and floating-point register access: B, H, S, D or Q.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VMem {
    B,
    H,
    S,
    D,
    Q,
}

impl VMem {
    /// The `size` and load `opc` fields.
    const fn fields(self) -> u32 {
        match self {
            Self::B => 1 << 22,
            Self::H => 1 << 30 | 1 << 22,
            Self::S => 2 << 30 | 1 << 22,
            Self::D => 3 << 30 | 1 << 22,
            Self::Q => 3 << 22,
        }
    }

    pub const fn bytes(self) -> u32 {
        match self {
            Self::B => 1,
            Self::H => 2,
            Self::S => 4,
            Self::D => 8,
            Self::Q => 16,
        }
    }
}

/// `ldr st/dt/qt, [rn, wm, uxtw]`: the window form of a guest access.
pub const fn vldr_reg(size: VMem, rt: VReg, rn: Reg, rm: Reg) -> u32 {
    0x3C20_4800 | size.fields() | rm.number() << 16 | rn.number() << 5 | rt.number()
}

/// `str st/dt/qt, [rn, wm, uxtw]`.
pub const fn vstr_reg(size: VMem, rt: VReg, rn: Reg, rm: Reg) -> u32 {
    vldr_reg(size, rt, rn, rm) & !(1 << 22)
}

/// `st2/st3/st4 {vt.16b, ...}, [rn]`: interleave 16 pixels.
pub const fn vst_interleaved(channels: u32, rt: VReg, rn: Reg) -> u32 {
    let op = match channels {
        2 => 0x8000,
        3 => 0x4000,
        4 => 0,
        _ => panic!("invalid channel count"),
    };
    0x4C00_0000 | op | rn.number() << 5 | rt.number()
}

/// `st2/st3/st4 {vt.<arr>, ...}, [rn]`: interleave 2, 3, or 4 structures.
pub const fn vst_interleaved_arr(channels: u32, arr: Arr, rt: VReg, rn: Reg) -> u32 {
    vld_interleaved(channels, arr, rt, rn) & !(1 << 22)
}

/// `ld2/ld3/ld4 {vt.<arr>, ...}, [rn]`: de-interleave 2, 3, or 4 structures.
pub const fn vld_interleaved(channels: u32, arr: Arr, rt: VReg, rn: Reg) -> u32 {
    let op = match channels {
        2 => 0x8000,
        3 => 0x4000,
        4 => 0,
        _ => panic!("invalid channel count"),
    };
    0x0C40_0000 | arr.q() | op | arr.log2() << 10 | rn.number() << 5 | rt.number()
}

/// `ld2/ld3/ld4 {vt.<arr>, ...}, [rn], #imm`: post-increment de-interleaved load.
pub const fn vld_interleaved_post(channels: u32, arr: Arr, rt: VReg, rn: Reg) -> u32 {
    vld_interleaved(channels, arr, rt, rn) | 0x009F_0000
}

/// `ld1/st1 {vt.16b, ..., vt+3.16b}, [rn], #64`: four consecutive vectors.
pub const fn vtransfer_four_post(write: bool, rt: VReg, rn: Reg) -> u32 {
    let base = if write { 0x4C9F_2000 } else { 0x4CDF_2000 };
    base | rn.number() << 5 | rt.number()
}

/// `ld1r {vt.<arr>}, [rn]`: load one element and replicate to every lane.
pub const fn vld1r(arr: Arr, rt: VReg, rn: Reg) -> u32 {
    0x0D40_C000 | arr.q() | arr.log2() << 10 | rn.number() << 5 | rt.number()
}

/// `ldrb wt, [rn, #offset]`, unsigned byte offset.
pub const fn ldrb(rt: Reg, rn: Reg, offset: u32) -> u32 {
    unsigned_offset(0x3940_0000, 1, rt.number(), rn, offset)
}

/// `strb wt, [rn, #offset]`, unsigned byte offset.
pub const fn strb(rt: Reg, rn: Reg, offset: u32) -> u32 {
    unsigned_offset(0x3900_0000, 1, rt.number(), rn, offset)
}

/// `ldur st/dt/qt, [rn, #offset]` with an unscaled signed offset.
pub const fn vldur(size: VMem, rt: VReg, rn: Reg, offset: i32) -> u32 {
    assert!(offset >= -256 && offset < 256);
    0x3C00_0000 | size.fields() | (offset as u32 & 0x1ff) << 12 | rn.number() << 5 | rt.number()
}

/// `stur st/dt/qt, [rn, #offset]`.
pub const fn vstur(size: VMem, rt: VReg, rn: Reg, offset: i32) -> u32 {
    vldur(size, rt, rn, offset) & !(1 << 22)
}

/// `ldr st/dt/qt, [rn, #offset]`, scaled by the width.
pub const fn vldr(size: VMem, rt: VReg, rn: Reg, offset: u32) -> u32 {
    unsigned_offset(
        0x3D00_0000 | size.fields(),
        size.bytes(),
        rt.number(),
        rn,
        offset,
    )
}

/// `str st/dt/qt, [rn, #offset]`, scaled by the width.
pub const fn vstr(size: VMem, rt: VReg, rn: Reg, offset: u32) -> u32 {
    vldr(size, rt, rn, offset) & !(1 << 22)
}

/// `ldrh wt, [rn, #offset]`, scaled by 2.
pub const fn ldrh(rt: Reg, rn: Reg, offset: u32) -> u32 {
    unsigned_offset(0x7940_0000, 2, rt.number(), rn, offset)
}

/// `strh wt, [rn, #offset]`, scaled by 2.
pub const fn strh(rt: Reg, rn: Reg, offset: u32) -> u32 {
    unsigned_offset(0x7900_0000, 2, rt.number(), rn, offset)
}

/// `sturh wt, [rn, #offset]` with an unscaled signed offset.
pub const fn sturh(rt: Reg, rn: Reg, offset: i32) -> u32 {
    assert!(offset >= -256 && offset < 256);
    0x7800_0000 | (offset as u32 & 0x1ff) << 12 | rn.number() << 5 | rt.number()
}

#[cfg(test)]
mod tests {
    use super::Extend::*;
    use super::Shift::*;
    use super::Size::*;
    use super::*;

    const fn r(number: u8) -> Reg {
        Reg::new(number)
    }

    const fn v(number: u8) -> VReg {
        VReg::new(number)
    }

    const SP: Reg = Reg::new(31);

    /// Every case pairs an encoder call with the assembly clang encoded.
    fn cases() -> Vec<(u32, &'static str)> {
        vec![
            (ccmp(X, r(8), r(1), 2, Cond::Ls), "ccmp x8, x1, #2, ls"),
            (ccmp(W, r(7), r(3), 4, Cond::Ne), "ccmp w7, w3, #4, ne"),
            (eon(X, r(5), r(6), r(7), Lsr, 12), "eon x5, x6, x7, lsr #12"),
            (
                with_x_index(ldr_reg(X, r(0), r(27), r(16), false)),
                "ldr x0, [x27, x16]",
            ),
            (vnarrow_f(v(0), v(1)), "fcvtn v0.2s, v1.2d"),
            (vusra(Arr::H8, v(17), v(17), 7), "usra v17.8h, v17.8h, #7"),
            (movz(W, r(19), 0xffff, 16), "movz w19, #0xffff, lsl #16"),
            (movz(X, r(0), 0x1234, 0), "movz x0, #0x1234"),
            (movz(X, r(27), 1, 48), "movz x27, #0x1, lsl #48"),
            (movk(W, r(1), 7, 0), "movk w1, #0x7"),
            (movk(X, r(0), 0xbeef, 32), "movk x0, #0xbeef, lsl #32"),
            (add(W, r(19), r(19), r(20), Lsl, 0), "add w19, w19, w20"),
            (add(X, r(23), r(27), r(23), Lsl, 0), "add x23, x27, x23"),
            (add(X, r(0), r(1), r(2), Lsl, 3), "add x0, x1, x2, lsl #3"),
            (sub(W, r(0), r(1), r(2), Asr, 31), "sub w0, w1, w2, asr #31"),
            (sub(X, r(5), r(6), r(7), Lsr, 12), "sub x5, x6, x7, lsr #12"),
            (ret(Reg::LR), "ret"),
            (ret(r(1)), "ret x1"),
            (brk(0), "brk #0x0"),
            (brk(0xf00d), "brk #0xf00d"),
            (NOP, "nop"),
            (
                ldr_reg(W, r(19), r(27), r(20), false),
                "ldr w19, [x27, w20, uxtw]",
            ),
            (
                ldr_reg(X, r(0), r(27), r(16), true),
                "ldr x0, [x27, w16, uxtw #3]",
            ),
            (
                str_reg(W, r(1), r(27), r(16), false),
                "str w1, [x27, w16, uxtw]",
            ),
            (
                str_reg(W, r(1), r(27), r(16), true),
                "str w1, [x27, w16, uxtw #2]",
            ),
            (ldur(W, r(19), r(23), -4), "ldur w19, [x23, #-4]"),
            (ldur(X, r(0), r(24), 255), "ldur x0, [x24, #255]"),
            (stur(W, r(19), r(23), -256), "stur w19, [x23, #-256]"),
            (cmp(W, r(20), r(21), Lsl, 0), "cmp w20, w21"),
            (cmn(X, r(0), r(1), Lsl, 2), "cmn x0, x1, lsl #2"),
            (and(W, r(0), r(1), r(2), Lsl, 0), "and w0, w1, w2"),
            (bic(W, r(4), r(4), r(5), Lsl, 0), "bic w4, w4, w5"),
            (orr(W, r(3), r(3), r(4), Lsl, 11), "orr w3, w3, w4, lsl #11"),
            (eor(W, r(4), r(4), r(4), Lsr, 4), "eor w4, w4, w4, lsr #4"),
            (mov(X, r(17), r(1)), "mov x17, x1"),
            (
                add_imm(W, r(16), r(23), 4095, false),
                "add w16, w23, #0xfff",
            ),
            (add_imm(X, r(0), r(1), 1, true), "add x0, x1, #0x1, lsl #12"),
            (sub_imm(X, SP, SP, 160, false), "sub sp, sp, #0xa0"),
            (cmp_imm(W, r(0), 0x3c, false), "cmp w0, #0x3c"),
            (
                add_ext(X, r(23), r(27), r(16), Uxtw, 0),
                "add x23, x27, w16, uxtw",
            ),
            (
                add_ext(X, r(0), r(27), r(1), Uxtw, 2),
                "add x0, x27, w1, uxtw #2",
            ),
            (
                add_ext(X, r(1), r(1), r(2), Uxth, 4),
                "add x1, x1, w2, uxth #4",
            ),
            (mov_sp(r(16), SP), "mov x16, sp"),
            (mov_sp(SP, r(16)), "mov sp, x16"),
            (and_imm(W, r(3), r(2), 0xc0), "and w3, w2, #0xc0"),
            (and_imm(W, r(4), r(11), 0x10), "and w4, w11, #0x10"),
            (eor_imm(W, r(4), r(4), 1), "eor w4, w4, #0x1"),
            (
                orr_imm(X, r(0), r(1), 0xffff_0000_ffff_0000),
                "orr x0, x1, #0xffff0000ffff0000",
            ),
            (
                and_imm(X, r(5), r(6), 0x5555_5555_5555_5555),
                "and x5, x6, #0x5555555555555555",
            ),
            (
                and_imm(X, r(5), r(6), 0x8000_0000_0000_0001),
                "and x5, x6, #0x8000000000000001",
            ),
            (ubfx(W, r(3), r(1), 11, 1), "ubfx w3, w1, #11, #1"),
            (ubfx(X, r(3), r(1), 32, 32), "lsr x3, x1, #32"),
            (bfi(W, r(19), r(0), 8, 8), "bfi w19, w0, #8, #8"),
            (lsl_imm(W, r(2), r(2), 24), "lsl w2, w2, #24"),
            (lsr_imm(W, r(2), r(1), 24), "lsr w2, w1, #24"),
            (lsl_imm(X, r(0), r(1), 32), "lsl x0, x1, #32"),
            (ldr(X, r(0), r(29), 0), "ldr x0, [x29]"),
            (ldr(W, r(1), r(0), 36), "ldr w1, [x0, #0x24]"),
            (str(X, r(16), r(29), 32), "str x16, [x29, #0x20]"),
            (str(W, r(4), r(0), 16380), "str w4, [x0, #0x3ffc]"),
            (ldr_v(VSize::D, v(8), SP, 8), "ldr d8, [sp, #0x8]"),
            (str_v(VSize::Q, v(16), r(16), 112), "str q16, [x16, #0x70]"),
            (
                stp(X, Index::Pre, r(29), r(30), SP, -160),
                "stp x29, x30, [sp, #-0xa0]!",
            ),
            (
                ldp(X, Index::Post, r(29), r(30), SP, 160),
                "ldp x29, x30, [sp], #0xa0",
            ),
            (
                stp(X, Index::Offset, r(19), r(20), SP, 16),
                "stp x19, x20, [sp, #0x10]",
            ),
            (
                ldp(W, Index::Offset, r(19), r(20), r(0), 0),
                "ldp w19, w20, [x0]",
            ),
            (
                stp(W, Index::Offset, r(23), r(24), r(0), 16),
                "stp w23, w24, [x0, #0x10]",
            ),
            (
                stp_v(VSize::D, Index::Offset, v(8), v(9), SP, 96),
                "stp d8, d9, [sp, #0x60]",
            ),
            (
                ldp_v(VSize::Q, Index::Offset, v(22), v(23), r(16), 96),
                "ldp q22, q23, [x16, #0x60]",
            ),
            (b(8), "b #8"),
            (b(-0x800_0000), "b #-134217728"),
            (bl(0x7ff_fffc), "bl #134217724"),
            (b_cond(Cond::Ne, -8), "b.ne #-8"),
            (b_cond(Cond::Le, 0x100), "b.le #256"),
            (cbz(W, false, r(1), 16), "cbz w1, #16"),
            (cbz(X, true, r(9), -4), "cbnz x9, #-4"),
            (tbz(true, r(9), 63, 32), "tbnz x9, #63, #32"),
            (tbz(false, r(1), 4, -32), "tbz w1, #4, #-32"),
            (adr(r(17), 12), "adr x17, #12"),
            (adr(r(0), -1), "adr x0, #-1"),
            (br(r(17)), "br x17"),
            (blr(r(16)), "blr x16"),
            (mrs_nzcv(r(1)), "mrs x1, NZCV"),
            (msr_nzcv(r(2)), "msr NZCV, x2"),
            (adds(W, r(19), r(19), r(20), Lsl, 0), "adds w19, w19, w20"),
            (
                subs(W, r(16), r(16), r(17), Lsl, 24),
                "subs w16, w16, w17, lsl #24",
            ),
            (ands(W, r(22), r(22), r(25), Lsl, 0), "ands w22, w22, w25"),
            (tst(W, r(19), r(19), Lsl, 0), "tst w19, w19"),
            (adds_imm(W, r(20), r(20), 1, false), "adds w20, w20, #0x1"),
            (
                subs_imm(W, r(21), r(21), 0x10, true),
                "subs w21, w21, #0x10, lsl #12",
            ),
            (cmn_imm(W, r(19), 4, false), "cmn w19, #0x4"),
            (ands_imm(W, r(19), r(19), 0xff), "ands w19, w19, #0xff"),
            (tst_imm(W, r(20), 0x8000_0000), "tst w20, #0x80000000"),
            (sbfx(W, r(16), r(19), 0, 8), "sxtb w16, w19"),
            (sbfx(W, r(16), r(19), 8, 8), "sbfx w16, w19, #8, #8"),
            (cset(W, r(17), Cond::Hs), "cset w17, hs"),
            (csinc(X, r(0), r(1), r(2), Cond::Gt), "csinc x0, x1, x2, gt"),
            (
                csel(W, r(19), r(16), r(19), Cond::Lo),
                "csel w19, w16, w19, lo",
            ),
            (CFINV, "cfinv"),
            (mvn(W, r(19), r(20)), "mvn w19, w20"),
            (
                ldr_narrow(Narrow::Byte, r(19), r(27), r(16)),
                "ldrb w19, [x27, w16, uxtw]",
            ),
            (
                ldr_narrow(Narrow::Half, r(6), r(27), r(16)),
                "ldrh w6, [x27, w16, uxtw]",
            ),
            (
                ldr_narrow(Narrow::SignedByte, r(20), r(27), r(22)),
                "ldrsb w20, [x27, w22, uxtw]",
            ),
            (
                ldr_narrow(Narrow::SignedHalf, r(16), r(27), r(16)),
                "ldrsh w16, [x27, w16, uxtw]",
            ),
            (
                str_narrow(Narrow::Byte, r(6), r(27), r(16)),
                "strb w6, [x27, w16, uxtw]",
            ),
            (
                str_narrow(Narrow::Half, r(19), r(27), r(25)),
                "strh w19, [x27, w25, uxtw]",
            ),
            (rmif(r(17), 63, 2), "rmif x17, #63, #0x2"),
            (adcs(W, r(25), r(25), r(21)), "adcs w25, w25, w21"),
            (sbcs(W, r(0), r(1), r(17)), "sbcs w0, w1, w17"),
            (
                sub_ext(X, r(17), r(16), r(16), Extend::Sxtw, 0),
                "sub x17, x16, w16, sxtw",
            ),
            (smull(r(16), r(21), r(6)), "smull x16, w21, w6"),
            (shiftv(W, Lsl, r(6), r(19), r(16)), "lslv w6, w19, w16"),
            (shiftv(W, Lsr, r(17), r(20), r(17)), "lsrv w17, w20, w17"),
            (shiftv(W, Asr, r(6), r(26), r(16)), "asrv w6, w26, w16"),
            (rorv(W, r(6), r(25), r(17)), "rorv w6, w25, w17"),
            (udiv(X, r(17), r(16), r(6)), "udiv x17, x16, x6"),
            (sdiv(X, r(17), r(16), r(15)), "sdiv x17, x16, x15"),
            (msub(X, r(15), r(17), r(6), r(16)), "msub x15, x17, x6, x16"),
            (umull(r(16), r(19), r(6)), "umull x16, w19, w6"),
            (umulh(r(16), r(0), r(2)), "umulh x16, x0, x2"),
            (smulh(r(16), r(0), r(2)), "smulh x16, x0, x2"),
            (fcsel(v(3), v(4), v(5), Cond::Ne), "fcsel d3, d4, d5, ne"),
            (fmov_d(v(3), v(4)), "fmov d3, d4"),
            (mrs_fpsr(r(17)), "mrs x17, fpsr"),
            (mul(X, r(0), r(1), r(2)), "mul x0, x1, x2"),
            (mul(W, r(0), r(1), r(2)), "mul w0, w1, w2"),
            (dfloat(Float::Fadd, v(0), v(1), v(2)), "fadd d0, d1, d2"),
            (dfloat(Float::Fsub, v(0), v(1), v(2)), "fsub d0, d1, d2"),
            (dfloat(Float::Fmul, v(0), v(1), v(2)), "fmul d0, d1, d2"),
            (dfloat(Float::Fdiv, v(0), v(1), v(2)), "fdiv d0, d1, d2"),
            (fnmsub(v(4), v(1), v(2), v(3)), "fnmsub d4, d1, d2, d3"),
            (fmadd(v(2), v(3), v(4), v(5)), "fmadd d2, d3, d4, d5"),
            (fmsub(v(2), v(3), v(4), v(5)), "fmsub d2, d3, d4, d5"),
            (fnmsub_s(v(4), v(1), v(2), v(3)), "fnmsub s4, s1, s2, s3"),
            (fmadd_s(v(2), v(3), v(4), v(5)), "fmadd s2, s3, s4, s5"),
            (fmsub_s(v(2), v(3), v(4), v(5)), "fmsub s2, s3, s4, s5"),
            (vfneg2d(v(2), v(3)), "fneg v2.2d, v3.2d"),
            (ucvtf(v(2), r(16)), "ucvtf d2, x16"),
            (fcvtzu(r(16), v(2)), "fcvtzu x16, d2"),
            (dup_high(v(2), v(3)), "mov d2, v3.d[1]"),
            (fcmp(v(1), v(2)), "fcmp d1, d2"),
            (fcmp_zero(v(1)), "fcmp d1, #0.0"),
            (unary(Unary::Fabs, v(0), v(1)), "fabs d0, d1"),
            (unary(Unary::Fneg, v(0), v(1)), "fneg d0, d1"),
            (unary(Unary::Frintn, v(0), v(1)), "frintn d0, d1"),
            (unary(Unary::Frintm, v(0), v(1)), "frintm d0, d1"),
            (unary(Unary::Frintp, v(0), v(1)), "frintp d0, d1"),
            (unary(Unary::Frintz, v(0), v(1)), "frintz d0, d1"),
            (unary(Unary::Widen, v(0), v(1)), "fcvt d0, s1"),
            (unary(Unary::Narrow, v(0), v(1)), "fcvt s0, d1"),
            (scvtf(W, v(0), r(1)), "scvtf d0, w1"),
            (scvtf(X, v(0), r(1)), "scvtf d0, x1"),
            (fcvt_int(X, true, r(0), v(1)), "fcvtzs x0, d1"),
            (fcvt_int(X, false, r(0), v(1)), "fcvtns x0, d1"),
            (fcvt_int(W, true, r(0), v(1)), "fcvtzs w0, d1"),
            (fcvt_int(W, false, r(0), v(1)), "fcvtns w0, d1"),
            (fcvt_int_mode(X, 1, r(0), v(1)), "fcvtms x0, d1"),
            (fcvt_int_mode(X, 2, r(0), v(1)), "fcvtps x0, d1"),
            (fcvt_int_mode(W, 1, r(0), v(1)), "fcvtms w0, d1"),
            (fcvt_int_mode(W, 2, r(0), v(1)), "fcvtps w0, d1"),
            (msr_fpsr(Reg::ZR), "msr fpsr, xzr"),
            (umaxv(v(0), v(0)), "umaxv s0, v0.4s"),
            (uaddlv(Arr::B16, v(28), v(17)), "uaddlv h28, v17.16b"),
            (uaddlv(Arr::H8, v(28), v(17)), "uaddlv s28, v17.8h"),
            (uaddlv(Arr::S4, v(28), v(17)), "uaddlv d28, v17.4s"),
            (vfromint(v(0), v(1)), "scvtf v0.4s, v1.4s"),
            (vwiden(v(0), v(1)), "fcvtl v0.2d, v1.2s"),
            (vext(v(0), v(1), v(2), 3), "ext v0.16b, v1.16b, v2.16b, #3"),
            (vtoint(false, false, v(0), v(1)), "fcvtns v0.2s, v1.2s"),
            (vtoint(true, false, v(0), v(1)), "fcvtzs v0.2s, v1.2s"),
            (vtoint(true, true, v(0), v(1)), "fcvtzs v0.4s, v1.4s"),
            (
                vfrint32(true, false, true, v(0), v(1)),
                "frint32z v0.4s, v1.4s",
            ),
            (
                vfrint32(false, false, true, v(0), v(1)),
                "frint32z v0.2s, v1.2s",
            ),
            (
                vfrint32(true, true, true, v(0), v(1)),
                "frint32z v0.2d, v1.2d",
            ),
            (
                vfrint32(true, false, false, v(0), v(1)),
                "frint32x v0.4s, v1.4s",
            ),
            (
                vfrint32(false, false, false, v(0), v(1)),
                "frint32x v0.2s, v1.2s",
            ),
            (
                vfrint32(true, true, false, v(0), v(1)),
                "frint32x v0.2d, v1.2d",
            ),
            (vfcvtzs_2d(v(0), v(1)), "fcvtzs v0.2d, v1.2d"),
            (vfcvtns_2d(v(0), v(1)), "fcvtns v0.2d, v1.2d"),
            (vxtn_2s(v(0), v(1)), "xtn v0.2s, v1.2d"),
            (sfcmgt(v(0), v(1), v(2)), "fcmgt s0, s1, s2"),
            (
                vfloat(Float::Fcmgt, false, v(0), v(1), v(2)),
                "fcmgt v0.2s, v1.2s, v2.2s",
            ),
            (
                vshift(ShiftImm::Shl, Arr::S2, v(0), v(1), 1),
                "shl v0.2s, v1.2s, #1",
            ),
            (
                vsame(Same::Uqsub, Arr::S2, v(0), v(5), v(0)),
                "uqsub v0.2s, v5.2s, v0.2s",
            ),
            (rev(W, r(19), r(22)), "rev w19, w22"),
            (clz(X, r(17), r(17)), "clz x17, x17"),
            (clz(W, r(6), r(6)), "clz w6, w6"),
            (rbit(W, r(6), r(7)), "rbit w6, w7"),
            (rbit(X, r(16), r(17)), "rbit x16, x17"),
            (
                vsame(Same::Uqsub, Arr::D2, v(3), v(4), v(5)),
                "uqsub v3.2d, v4.2d, v5.2d",
            ),
            (
                vcompare(Float::Fcmeq, false, false, v(3), v(4), v(5)),
                "fcmeq v3.4s, v4.4s, v5.4s",
            ),
            (
                vcompare(Float::Fcmgt, false, false, v(3), v(4), v(5)),
                "fcmgt v3.4s, v4.4s, v5.4s",
            ),
            (
                vcompare(Float::Fcmge, false, false, v(3), v(4), v(5)),
                "fcmge v3.4s, v4.4s, v5.4s",
            ),
            (
                vcompare(Float::Fcmeq, false, true, v(3), v(4), v(5)),
                "fcmeq v3.2d, v4.2d, v5.2d",
            ),
            (
                vcompare(Float::Fcmgt, false, true, v(3), v(4), v(5)),
                "fcmgt v3.2d, v4.2d, v5.2d",
            ),
            (
                vcompare(Float::Fcmge, false, true, v(3), v(4), v(5)),
                "fcmge v3.2d, v4.2d, v5.2d",
            ),
            (
                vcompare(Float::Fcmeq, true, false, v(3), v(4), v(5)),
                "fcmeq s3, s4, s5",
            ),
            (
                vcompare(Float::Fcmgt, true, false, v(3), v(4), v(5)),
                "fcmgt s3, s4, s5",
            ),
            (
                vcompare(Float::Fcmge, true, false, v(3), v(4), v(5)),
                "fcmge s3, s4, s5",
            ),
            (
                vcompare(Float::Fcmeq, true, true, v(3), v(4), v(5)),
                "fcmeq d3, d4, d5",
            ),
            (
                vcompare(Float::Fcmgt, true, true, v(3), v(4), v(5)),
                "fcmgt d3, d4, d5",
            ),
            (
                vcompare(Float::Fcmge, true, true, v(3), v(4), v(5)),
                "fcmge d3, d4, d5",
            ),
            (asr_imm(W, r(16), r(3), 7), "asr w16, w3, #7"),
            (ror_imm(W, r(19), r(19), 29), "ror w19, w19, #29"),
            (ror_imm(X, r(1), r(2), 63), "ror x1, x2, #63"),
            (
                adds(W, r(16), Reg::ZR, r(21), Lsr, 3),
                "adds w16, wzr, w21, lsr #3",
            ),
            (
                ldr_indexed(W, Index::Post, r(19), r(23), 4),
                "ldr w19, [x23], #4",
            ),
            (
                str_indexed(W, Index::Pre, r(16), r(23), -4),
                "str w16, [x23, #-4]!",
            ),
            (
                ldr_indexed(X, Index::Pre, r(0), r(28), -256),
                "ldr x0, [x28, #-256]!",
            ),
            (
                str_indexed(X, Index::Post, r(1), r(28), 255),
                "str x1, [x28], #255",
            ),
            (
                vsame(Same::Add, Arr::H4, v(8), v(9), v(0)),
                "add v8.4h, v9.4h, v0.4h",
            ),
            (
                vsame(Same::Sub, Arr::D2, v(16), v(17), v(1)),
                "sub v16.2d, v17.2d, v1.2d",
            ),
            (
                vsame(Same::Sqadd, Arr::B16, v(0), v(1), v(2)),
                "sqadd v0.16b, v1.16b, v2.16b",
            ),
            (
                vsame(Same::Uqadd, Arr::B8, v(8), v(8), v(0)),
                "uqadd v8.8b, v8.8b, v0.8b",
            ),
            (
                vsame(Same::Sqsub, Arr::H8, v(3), v(4), v(5)),
                "sqsub v3.8h, v4.8h, v5.8h",
            ),
            (
                vsame(Same::Uqsub, Arr::H4, v(9), v(10), v(11)),
                "uqsub v9.4h, v10.4h, v11.4h",
            ),
            (
                vsame(Same::Cmeq, Arr::S2, v(12), v(13), v(14)),
                "cmeq v12.2s, v13.2s, v14.2s",
            ),
            (
                vsame(Same::Cmgt, Arr::B8, v(15), v(8), v(1)),
                "cmgt v15.8b, v8.8b, v1.8b",
            ),
            (
                vsame(Same::Mul, Arr::H8, v(20), v(21), v(22)),
                "mul v20.8h, v21.8h, v22.8h",
            ),
            (
                vsame(Same::Smax, Arr::H4, v(0), v(1), v(2)),
                "smax v0.4h, v1.4h, v2.4h",
            ),
            (
                vsame(Same::Smin, Arr::H4, v(0), v(1), v(2)),
                "smin v0.4h, v1.4h, v2.4h",
            ),
            (
                vsame(Same::Umax, Arr::B16, v(0), v(1), v(2)),
                "umax v0.16b, v1.16b, v2.16b",
            ),
            (
                vsame(Same::Umin, Arr::B8, v(0), v(1), v(2)),
                "umin v0.8b, v1.8b, v2.8b",
            ),
            (
                vsame(Same::Urhadd, Arr::B8, v(8), v(9), v(10)),
                "urhadd v8.8b, v9.8b, v10.8b",
            ),
            (
                vsame(Same::Sshl, Arr::S4, v(1), v(2), v(3)),
                "sshl v1.4s, v2.4s, v3.4s",
            ),
            (
                vsame(Same::Ushl, Arr::D2, v(1), v(2), v(3)),
                "ushl v1.2d, v2.2d, v3.2d",
            ),
            (
                vsame(Same::Addp, Arr::S4, v(0), v(0), v(0)),
                "addp v0.4s, v0.4s, v0.4s",
            ),
            (
                vlogic(Logic::And, false, v(8), v(9), v(10)),
                "and v8.8b, v9.8b, v10.8b",
            ),
            (
                vlogic(Logic::Bic, true, v(16), v(1), v(16)),
                "bic v16.16b, v1.16b, v16.16b",
            ),
            (
                vlogic(Logic::Orr, true, v(0), v(1), v(2)),
                "orr v0.16b, v1.16b, v2.16b",
            ),
            (
                vlogic(Logic::Eor, false, v(8), v(8), v(15)),
                "eor v8.8b, v8.8b, v15.8b",
            ),
            (
                vlogic(Logic::Bsl, true, v(0), v(1), v(2)),
                "bsl v0.16b, v1.16b, v2.16b",
            ),
            (
                vlogic(Logic::Bit, true, v(0), v(1), v(2)),
                "bit v0.16b, v1.16b, v2.16b",
            ),
            (
                vlogic(Logic::Bif, true, v(0), v(1), v(2)),
                "bif v0.16b, v1.16b, v2.16b",
            ),
            (vmov(false, v(9), v(8)), "mov v9.8b, v8.8b"),
            (
                vfloat(Float::Fadd, true, v(16), v(17), v(18)),
                "fadd v16.4s, v17.4s, v18.4s",
            ),
            (
                vfloat(Float::Fsub, true, v(0), v(1), v(2)),
                "fsub v0.4s, v1.4s, v2.4s",
            ),
            (
                vfloat(Float::Fmul, false, v(0), v(1), v(2)),
                "fmul v0.2s, v1.2s, v2.2s",
            ),
            (
                vfloat(Float::Fdiv, true, v(0), v(1), v(2)),
                "fdiv v0.4s, v1.4s, v2.4s",
            ),
            (
                vfloat(Float::Fcmeq, true, v(0), v(1), v(2)),
                "fcmeq v0.4s, v1.4s, v2.4s",
            ),
            (
                vfloat(Float::Fcmge, true, v(0), v(1), v(2)),
                "fcmge v0.4s, v1.4s, v2.4s",
            ),
            (
                vfloat(Float::Fcmgt, true, v(0), v(1), v(2)),
                "fcmgt v0.4s, v1.4s, v2.4s",
            ),
            (sfloat(Float::Fadd, v(0), v(16), v(1)), "fadd s0, s16, s1"),
            (sfloat(Float::Fsub, v(0), v(16), v(1)), "fsub s0, s16, s1"),
            (sfloat(Float::Fmul, v(0), v(16), v(1)), "fmul s0, s16, s1"),
            (sfloat(Float::Fdiv, v(0), v(16), v(1)), "fdiv s0, s16, s1"),
            (
                vpermute(Permute::Zip1, Arr::B8, v(8), v(8), v(0)),
                "zip1 v8.8b, v8.8b, v0.8b",
            ),
            (
                vpermute(Permute::Zip2, Arr::H8, v(16), v(16), v(17)),
                "zip2 v16.8h, v16.8h, v17.8h",
            ),
            (
                vpermute(Permute::Uzp1, Arr::S4, v(0), v(1), v(2)),
                "uzp1 v0.4s, v1.4s, v2.4s",
            ),
            (
                vpermute(Permute::Uzp2, Arr::H8, v(0), v(1), v(2)),
                "uzp2 v0.8h, v1.8h, v2.8h",
            ),
            (
                vpermute(Permute::Trn1, Arr::S2, v(0), v(1), v(2)),
                "trn1 v0.2s, v1.2s, v2.2s",
            ),
            (
                vpermute(Permute::Trn2, Arr::D2, v(0), v(1), v(2)),
                "trn2 v0.2d, v1.2d, v2.2d",
            ),
            (
                vnarrow(Narrowing::Xtn, Arr::H4, v(0), v(1)),
                "xtn v0.4h, v1.4s",
            ),
            (
                vnarrow(Narrowing::Sqxtn, Arr::B8, v(8), v(0)),
                "sqxtn v8.8b, v0.8h",
            ),
            (
                vnarrow(Narrowing::Sqxtn, Arr::H8, v(16), v(1)),
                "sqxtn2 v16.8h, v1.4s",
            ),
            (
                vnarrow(Narrowing::Sqxtun, Arr::B16, v(0), v(2)),
                "sqxtun2 v0.16b, v2.8h",
            ),
            (vnot(true, v(0), v(1)), "mvn v0.16b, v1.16b"),
            (
                vshift(ShiftImm::Shl, Arr::H4, v(8), v(9), 3),
                "shl v8.4h, v9.4h, #3",
            ),
            (
                vshift(ShiftImm::Shl, Arr::D2, v(16), v(16), 63),
                "shl v16.2d, v16.2d, #63",
            ),
            (
                vshift(ShiftImm::Ushr, Arr::S4, v(0), v(1), 32),
                "ushr v0.4s, v1.4s, #32",
            ),
            (
                vshift(ShiftImm::Sshr, Arr::H8, v(0), v(1), 1),
                "sshr v0.8h, v1.8h, #1",
            ),
            (vshrn(Arr::H4, v(8), v(0), 16), "shrn v8.4h, v0.4s, #16"),
            (vshrn(Arr::H8, v(16), v(1), 16), "shrn2 v16.8h, v1.4s, #16"),
            (
                vmull(true, Arr::H4, v(0), v(8), v(9)),
                "smull v0.4s, v8.4h, v9.4h",
            ),
            (
                vmull(false, Arr::H8, v(1), v(16), v(17)),
                "umull2 v1.4s, v16.8h, v17.8h",
            ),
            (vdup(Arr::H4, v(0), r(16)), "dup v0.4h, w16"),
            (vdup(Arr::D2, v(1), r(17)), "dup v1.2d, x17"),
            (vdup_lane(Arr::H4, v(8), v(9), 3), "dup v8.4h, v9.h[3]"),
            (vdup_lane(Arr::S4, v(16), v(17), 2), "dup v16.4s, v17.s[2]"),
            (vins(2, v(0), 3, v(17), 1), "mov v0.s[3], v17.s[1]"),
            (vins(3, v(16), 1, v(1), 0), "mov v16.d[1], v1.d[0]"),
            (vins(1, v(8), 2, v(9), 7), "mov v8.h[2], v9.h[7]"),
            (vins_general(1, v(8), 3, r(16)), "mov v8.h[3], w16"),
            (vins_general(2, v(16), 0, r(19)), "mov v16.s[0], w19"),
            (vumov(1, r(19), v(8), 3), "umov w19, v8.h[3]"),
            (vumov(3, r(16), v(17), 1), "mov x16, v17.d[1]"),
            (fmov_to_v(W, v(8), r(19)), "fmov s8, w19"),
            (fmov_to_v(X, v(9), r(16)), "fmov d9, x16"),
            (fmov_from_v(W, r(20), v(10)), "fmov w20, s10"),
            (fmov_from_v(X, r(16), v(17)), "fmov x16, d17"),
            (vzero(true, v(16)), "movi v16.2d, #0000000000000000"),
            (vzero(false, v(8)), "movi d8, #0000000000000000"),
            (
                vldr_reg(VMem::S, v(8), r(27), r(16)),
                "ldr s8, [x27, w16, uxtw]",
            ),
            (
                vldr_reg(VMem::D, v(0), r(27), r(19)),
                "ldr d0, [x27, w19, uxtw]",
            ),
            (
                vldr_reg(VMem::Q, v(17), r(27), r(16)),
                "ldr q17, [x27, w16, uxtw]",
            ),
            (
                vstr_reg(VMem::S, v(8), r(27), r(16)),
                "str s8, [x27, w16, uxtw]",
            ),
            (
                vstr_reg(VMem::D, v(9), r(27), r(16)),
                "str d9, [x27, w16, uxtw]",
            ),
            (
                vstr_reg(VMem::Q, v(23), r(27), r(16)),
                "str q23, [x27, w16, uxtw]",
            ),
            (vldur(VMem::D, v(8), r(5), -8), "ldur d8, [x5, #-8]"),
            (vstur(VMem::D, v(15), r(5), 255), "stur d15, [x5, #255]"),
            (vstur(VMem::Q, v(16), r(5), 3), "stur q16, [x5, #3]"),
            (vldr(VMem::Q, v(16), r(5), 64), "ldr q16, [x5, #64]"),
            (vstr(VMem::D, v(8), r(5), 184), "str d8, [x5, #184]"),
            (vldr(VMem::S, v(0), r(5), 4), "ldr s0, [x5, #4]"),
            (ldrh(r(16), r(5), 362), "ldrh w16, [x5, #362]"),
            (strh(Reg::ZR, r(5), 364), "strh wzr, [x5, #364]"),
            (sturh(r(17), r(5), -3), "sturh w17, [x5, #-3]"),
            (
                vfloat_2d(Float::Fadd, v(1), v(2), v(3)),
                "fadd v1.2d, v2.2d, v3.2d",
            ),
            (
                vfloat_2d(Float::Fsub, v(1), v(2), v(3)),
                "fsub v1.2d, v2.2d, v3.2d",
            ),
            (
                vfloat_2d(Float::Fmul, v(1), v(2), v(3)),
                "fmul v1.2d, v2.2d, v3.2d",
            ),
            (
                vfloat_2d(Float::Fdiv, v(1), v(2), v(3)),
                "fdiv v1.2d, v2.2d, v3.2d",
            ),
            (
                vfmla(false, false, v(1), v(2), v(3)),
                "fmla v1.4s, v2.4s, v3.4s",
            ),
            (
                vfmla(false, true, v(1), v(2), v(3)),
                "fmls v1.4s, v2.4s, v3.4s",
            ),
            (
                vfmla(true, false, v(1), v(2), v(3)),
                "fmla v1.2d, v2.2d, v3.2d",
            ),
            (
                vfmla(true, true, v(1), v(2), v(3)),
                "fmls v1.2d, v2.2d, v3.2d",
            ),
            (vfcvt_int_mode(false, 0, v(1), v(2)), "fcvtns v1.4s, v2.4s"),
            (vfcvt_int_mode(false, 1, v(1), v(2)), "fcvtms v1.4s, v2.4s"),
            (vfcvt_int_mode(false, 2, v(1), v(2)), "fcvtps v1.4s, v2.4s"),
            (vfcvt_int_mode(false, 3, v(1), v(2)), "fcvtzs v1.4s, v2.4s"),
            (vfcvt_int_mode(true, 1, v(1), v(2)), "fcvtms v1.2d, v2.2d"),
            (vfcvt_int_mode(true, 2, v(1), v(2)), "fcvtps v1.2d, v2.2d"),
            (ldrb(r(16), r(29), 0x10), "ldrb w16, [x29, #0x10]"),
            (strb(Reg::ZR, r(29), 0x10), "strb wzr, [x29, #0x10]"),
            (fminmax(false, false, v(0), v(1), v(2)), "fmin s0, s1, s2"),
            (fminmax(true, false, v(0), v(1), v(2)), "fmax s0, s1, s2"),
            (fminmax(false, true, v(3), v(4), v(5)), "fmin d3, d4, d5"),
            (fminmax(true, true, v(3), v(4), v(5)), "fmax d3, d4, d5"),
            (
                vfminmax(false, false, false, v(0), v(1), v(2)),
                "fmin v0.2s, v1.2s, v2.2s",
            ),
            (
                vfminmax(true, false, false, v(0), v(1), v(2)),
                "fmax v0.2s, v1.2s, v2.2s",
            ),
            (
                vfminmax(false, true, false, v(0), v(1), v(2)),
                "fmin v0.4s, v1.4s, v2.4s",
            ),
            (
                vfminmax(true, true, false, v(0), v(1), v(2)),
                "fmax v0.4s, v1.4s, v2.4s",
            ),
            (
                vfminmax(false, true, true, v(3), v(4), v(5)),
                "fmin v3.2d, v4.2d, v5.2d",
            ),
            (
                vfminmax(true, true, true, v(3), v(4), v(5)),
                "fmax v3.2d, v4.2d, v5.2d",
            ),
            (sfrecpe(false, false, v(0), v(1)), "frecpe s0, s1"),
            (sfrecpe(false, true, v(2), v(3)), "frecpe d2, d3"),
            (sfrecpe(true, false, v(0), v(1)), "frsqrte s0, s1"),
            (sfrecpe(true, true, v(2), v(3)), "frsqrte d2, d3"),
            (
                vfrecpe(false, false, false, v(0), v(1)),
                "frecpe v0.2s, v1.2s",
            ),
            (
                vfrecpe(false, true, false, v(0), v(1)),
                "frecpe v0.4s, v1.4s",
            ),
            (
                vfrecpe(false, true, true, v(2), v(3)),
                "frecpe v2.2d, v3.2d",
            ),
            (
                vfrecpe(true, false, false, v(0), v(1)),
                "frsqrte v0.2s, v1.2s",
            ),
            (
                vfrecpe(true, true, false, v(0), v(1)),
                "frsqrte v0.4s, v1.4s",
            ),
            (
                vfrecpe(true, true, true, v(2), v(3)),
                "frsqrte v2.2d, v3.2d",
            ),
            (AXFLAG, "axflag"),
            (XAFLAG, "xaflag"),
            (sfrint_ts(false, false, true, v(0), v(1)), "frint32z s0, s1"),
            (
                sfrint_ts(false, false, false, v(0), v(1)),
                "frint32x s0, s1",
            ),
            (sfrint_ts(true, false, true, v(0), v(1)), "frint64z s0, s1"),
            (sfrint_ts(true, false, false, v(0), v(1)), "frint64x s0, s1"),
            (sfrint_ts(false, true, true, v(2), v(3)), "frint32z d2, d3"),
            (sfrint_ts(false, true, false, v(2), v(3)), "frint32x d2, d3"),
            (sfrint_ts(true, true, true, v(2), v(3)), "frint64z d2, d3"),
            (sfrint_ts(true, true, false, v(2), v(3)), "frint64x d2, d3"),
            (
                vfrint64(false, false, true, v(0), v(1)),
                "frint64z v0.2s, v1.2s",
            ),
            (
                vfrint64(true, false, true, v(0), v(1)),
                "frint64z v0.4s, v1.4s",
            ),
            (
                vfrint64(true, true, true, v(2), v(3)),
                "frint64z v2.2d, v3.2d",
            ),
            (
                vfrint64(false, false, false, v(0), v(1)),
                "frint64x v0.2s, v1.2s",
            ),
            (
                vfrint64(true, false, false, v(0), v(1)),
                "frint64x v0.4s, v1.4s",
            ),
            (
                vfrint64(true, true, false, v(2), v(3)),
                "frint64x v2.2d, v3.2d",
            ),
            (
                vtbl(false, 1, v(0), v(1), v(2)),
                "tbl v0.8b, { v1.16b }, v2.8b",
            ),
            (
                vtbl(true, 1, v(0), v(1), v(2)),
                "tbl v0.16b, { v1.16b }, v2.16b",
            ),
            (
                vtbl(false, 2, v(0), v(1), v(3)),
                "tbl v0.8b, { v1.16b, v2.16b }, v3.8b",
            ),
            (
                vtbl(true, 2, v(0), v(1), v(3)),
                "tbl v0.16b, { v1.16b, v2.16b }, v3.16b",
            ),
            (
                vld_interleaved(2, Arr::S4, v(0), r(16)),
                "ld2 { v0.4s, v1.4s }, [x16]",
            ),
            (
                vld_interleaved(3, Arr::S4, v(2), r(17)),
                "ld3 { v2.4s, v3.4s, v4.4s }, [x17]",
            ),
            (
                vld_interleaved(4, Arr::B16, v(0), r(16)),
                "ld4 { v0.16b, v1.16b, v2.16b, v3.16b }, [x16]",
            ),
            (
                vld_interleaved(2, Arr::D2, v(4), r(16)),
                "ld2 { v4.2d, v5.2d }, [x16]",
            ),
            (
                vld_interleaved_post(2, Arr::S4, v(0), r(16)),
                "ld2 { v0.4s, v1.4s }, [x16], #32",
            ),
            (
                vld_interleaved_post(3, Arr::S4, v(2), r(17)),
                "ld3 { v2.4s, v3.4s, v4.4s }, [x17], #48",
            ),
            (
                vld_interleaved_post(4, Arr::B16, v(0), r(16)),
                "ld4 { v0.16b, v1.16b, v2.16b, v3.16b }, [x16], #64",
            ),
            (
                vtransfer_four_post(false, v(16), r(0)),
                "ld1 { v16.16b, v17.16b, v18.16b, v19.16b }, [x0], #64",
            ),
            (
                vtransfer_four_post(true, v(20), r(1)),
                "st1 { v20.16b, v21.16b, v22.16b, v23.16b }, [x1], #64",
            ),
            (vld1r(Arr::S4, v(0), r(16)), "ld1r { v0.4s }, [x16]"),
            (vld1r(Arr::D2, v(1), r(17)), "ld1r { v1.2d }, [x17]"),
            (vld1r(Arr::B16, v(2), r(0)), "ld1r { v2.16b }, [x0]"),
            (
                vfmul_elem(false, false, v(0), v(1), v(2), 3),
                "fmul v0.2s, v1.2s, v2.s[3]",
            ),
            (
                vfmul_elem(true, false, v(0), v(1), v(17), 2),
                "fmul v0.4s, v1.4s, v17.s[2]",
            ),
            (
                vfmul_elem(true, true, v(3), v(4), v(20), 1),
                "fmul v3.2d, v4.2d, v20.d[1]",
            ),
            (
                sfmul_elem(false, v(0), v(1), v(2), 3),
                "fmul s0, s1, v2.s[3]",
            ),
            (
                sfmul_elem(true, v(3), v(4), v(20), 1),
                "fmul d3, d4, v20.d[1]",
            ),
            (fcmps(v(1), v(2)), "fcmp s1, s2"),
            (fcmpes(v(1), v(2)), "fcmpe s1, s2"),
            (fcmps_zero(v(1)), "fcmp s1, #0.0"),
            (fcvt_int_s_mode(W, 0, r(0), v(1)), "fcvtns w0, s1"),
            (fcvt_int_s_mode(X, 3, r(0), v(1)), "fcvtzs x0, s1"),
            (fcvt_int_s_mode(W, 1, r(0), v(1)), "fcvtms w0, s1"),
            (fcvt_int_s_mode(X, 2, r(0), v(1)), "fcvtps x0, s1"),
            (scvtf_s(W, v(0), r(1)), "scvtf s0, w1"),
            (scvtf_s(X, v(0), r(1)), "scvtf s0, x1"),
            (fcmpe_zero(v(1)), "fcmpe d1, #0.0"),
            (fcmpes_zero(v(1)), "fcmpe s1, #0.0"),
            (
                stp_v(VSize::S, Index::Offset, v(0), v(1), r(16), 16),
                "stp s0, s1, [x16, #0x10]",
            ),
            (
                ldp_v(VSize::S, Index::Offset, v(2), v(3), r(17), -8),
                "ldp s2, s3, [x17, #-0x8]",
            ),
            (vfaddp(false, v(0), v(1), v(2)), "faddp v0.4s, v1.4s, v2.4s"),
            (vfaddp(true, v(0), v(1), v(2)), "faddp v0.2d, v1.2d, v2.2d"),
            (sfaddp(false, v(0), v(1)), "faddp s0, v1.2s"),
            (sfaddp(true, v(0), v(1)), "faddp d0, v1.2d"),
            (
                vst_interleaved_arr(2, Arr::S4, v(0), r(16)),
                "st2 { v0.4s, v1.4s }, [x16]",
            ),
            (
                vst_interleaved_arr(3, Arr::S4, v(2), r(17)),
                "st3 { v2.4s, v3.4s, v4.4s }, [x17]",
            ),
            (
                vst_interleaved_arr(4, Arr::D2, v(0), r(16)),
                "st4 { v0.2d, v1.2d, v2.2d, v3.2d }, [x16]",
            ),
            (vsxtl_2d(v(0), v(1)), "sxtl v0.2d, v1.2s"),
            (vxtl(true, Arr::B8, v(0), v(1)), "sxtl v0.8h, v1.8b"),
            (vxtl(true, Arr::B16, v(0), v(1)), "sxtl2 v0.8h, v1.16b"),
            (vxtl(false, Arr::B8, v(0), v(1)), "uxtl v0.8h, v1.8b"),
            (vxtl(false, Arr::B16, v(0), v(1)), "uxtl2 v0.8h, v1.16b"),
            (vmovi_bytes(v(0), 0x8f), "movi v0.16b, #0x8f"),
            (vrshrn(Arr::H4, v(0), v(1), 15), "rshrn v0.4h, v1.4s, #15"),
            (vrshrn(Arr::H8, v(0), v(1), 15), "rshrn2 v0.8h, v1.4s, #15"),
            (vfromint_2d(v(0), v(1)), "scvtf v0.2d, v1.2d"),
        ]
    }

    // spec: A64-TR-1
    #[test]
    fn encoders_match_clang_vectors_and_cover_every_vector() {
        let text = include_str!("../testdata/encode.tsv");
        let mut vectors = std::collections::HashMap::new();
        for line in text
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            let (word, asm) = line.split_once('\t').expect("word<TAB>assembly");
            let word = u32::from_str_radix(word, 16).expect("hex word");
            assert!(vectors.insert(asm, word).is_none(), "duplicate {asm}");
        }
        for (word, asm) in cases() {
            let expected = vectors
                .remove(asm)
                .unwrap_or_else(|| panic!("no vector for {asm}"));
            assert_eq!(word, expected, "{asm}: {word:08x} != {expected:08x}");
        }
        assert!(
            vectors.is_empty(),
            "vectors without a case: {:?}",
            vectors.keys()
        );
    }

    #[test]
    fn bitmask_rejects_values_without_a_rotated_run() {
        for (size, imm) in [
            (W, 0),
            (W, 0xffff_ffff),
            (W, 0xffff_f12a),
            (W, 1 << 32),
            (X, 0x5),
        ] {
            assert_eq!(bitmask(size, imm), None, "{imm:#x}");
        }
    }

    #[test]
    fn conditions_invert_in_pairs() {
        for (cond, inverse) in [
            (Cond::Eq, Cond::Ne),
            (Cond::Hs, Cond::Lo),
            (Cond::Hi, Cond::Ls),
            (Cond::Gt, Cond::Le),
        ] {
            assert_eq!(cond.invert(), inverse);
            assert_eq!(inverse.invert(), cond);
        }
    }

    #[test]
    fn movn_encodes_inverted_wide_immediates() {
        assert_eq!(movn(X, r(0), 0, 0), 0x9280_0000);
        assert_eq!(movn(X, r(1), 0x1234, 16), 0x92a2_4681);
        assert_eq!(movn(W, r(3), 0x000f, 16), 0x12a0_01e3);
    }

    #[test]
    #[should_panic]
    fn out_of_range_shift_is_rejected() {
        let _ = add(W, r(0), r(0), r(0), Lsl, 32);
    }
}
