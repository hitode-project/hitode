//! Shared AArch64 ABI, Software TLB emitters and block output metadata for
//! AMD64 native code produced by both Tier-1 (`translate::jit::amd64`) and
//! Tier-2 SSA (`translate::opt::back::amd64`).

use crate::asm::Asm;
use crate::encode::{self, Arr, Permute, Reg, VReg};

pub mod abi;
pub mod mem;

pub use abi::{
    Amd64Exit, Amd64FaultKind, Amd64Runtime, emit_entry_trampoline, emit_exit_trampoline,
    emit_kernel_trampoline, emit_mem_read_trampoline, emit_mem_write_trampoline,
};

/// Direct branch/jump/call site recorded in emitted block code for patching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Amd64LinkSite {
    /// Byte offset of the patchable `b` instruction from block entry.
    pub offset: usize,
    /// Guest target RIP this site transfers to.
    pub target_rip: u64,
    /// Whether this site is a taken conditional edge, fallthrough, jump or call.
    pub kind: Amd64LinkKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Amd64LinkKind {
    Jump,
    BranchTaken,
    BranchFallthrough,
    Call,
    Fallthrough,
}

#[derive(Clone, Debug)]
pub struct CompiledAmd64Block {
    pub words: Vec<u32>,
    pub links: Vec<Amd64LinkSite>,
    pub inst_count: u32,
    pub is_self_loop: bool,
    pub optimized: bool,
    /// Code size before out-of-line stubs, including any profiling probe.
    pub body_bytes: usize,
    pub spill_cells: usize,
    pub memory_ops: usize,
    /// Block identifier baked into `words` at each `id_sites` entry.
    pub block_id: u32,
    /// Word indices of `block_id` immediates that a disk reload must rewrite.
    pub id_sites: Vec<u32>,
}

/// Pack the sixteen byte sign bits into a zero-extended AMD64 register.
pub fn emit_byte_mask(a: &mut Asm, dst: Reg, src: VReg) {
    emit_lane_mask(a, dst, src, Arr::B16);
}

/// PMOVMSKB followed by a mask keeping the last byte of each lane.
/// A short arrangement selects just the low eight bytes of the input.
pub fn emit_lane_mask(a: &mut Asm, dst: Reg, src: VReg, lanes: Arr) {
    // Both backends reserve V17. Start at the requested lane size so
    // unselected bits never enter the sum. Each USRA doubles the lane
    // width, placing the right sign bits beside the left ones.
    let tmp = VReg::new(17);
    a.emit(encode::vshift(
        encode::ShiftImm::Ushr,
        lanes,
        tmp,
        src,
        lanes.bits() - 1,
    ));
    for size in lanes.log2()..3 {
        a.emit(encode::vusra(Arr::new(size + 1, true), tmp, tmp, 7 << size));
    }
    let full = matches!(lanes, Arr::B16 | Arr::H8 | Arr::S4 | Arr::D2);
    if full {
        a.emit(encode::vins(0, tmp, 1, tmp, 8));
    }
    a.emit(encode::vumov(u32::from(full), dst, tmp, 0));
    // The sign of each lane belongs to its last byte in the x86 mask.
    if lanes.bits() != 8 {
        a.emit(encode::lsl_imm(
            encode::Size::W,
            dst,
            dst,
            lanes.bits() / 8 - 1,
        ));
    }
}

/// Narrow both sources without destroying a still-live upper half.
/// Repeated inputs need only one saturating narrow and a lane broadcast.
pub fn emit_pack(a: &mut Asm, op: encode::Narrowing, size: u8, dst: VReg, left: VReg, right: VReg) {
    let out = if dst == right && left != right {
        VReg::new(18)
    } else {
        dst
    };
    a.emit(encode::vnarrow(op, Arr::new(size.into(), false), out, left));
    if left == right {
        a.emit(encode::vdup_lane(Arr::D2, dst, out, 0));
    } else {
        a.emit(encode::vnarrow(op, Arr::new(size.into(), true), out, right));
        if out != dst {
            a.emit(encode::vmov(true, dst, out));
        }
    }
}

/// PMADDUBSW: unsigned bytes of `left` times signed bytes of `right`, with
/// adjacent products summed under signed 16-bit saturation. Each product fits
/// in 16 bits, so only the pairwise sum saturates. `dst` may alias either
/// source; `lo` and `hi` must not.
pub fn emit_mul_add_bytes(a: &mut Asm, dst: VReg, left: VReg, right: VReg, lo: VReg, hi: VReg) {
    a.emit(encode::vxtl(false, Arr::B8, lo, left));
    a.emit(encode::vxtl(true, Arr::B8, hi, right));
    a.emit(encode::vsame(encode::Same::Mul, Arr::H8, lo, lo, hi));
    a.emit(encode::vxtl(true, Arr::B16, hi, right));
    a.emit(encode::vxtl(false, Arr::B16, dst, left));
    a.emit(encode::vsame(encode::Same::Mul, Arr::H8, dst, dst, hi));
    a.emit(encode::vpermute(Permute::Uzp1, Arr::H8, hi, lo, dst));
    a.emit(encode::vpermute(Permute::Uzp2, Arr::H8, dst, lo, dst));
    a.emit(encode::vsame(encode::Same::Sqadd, Arr::H8, dst, hi, dst));
}

/// PSADBW: each 64-bit half receives the sum of its eight absolute byte
/// differences. `dst` may alias either source.
pub fn emit_sad_bytes(a: &mut Asm, dst: VReg, left: VReg, right: VReg) {
    a.emit(encode::vsame(
        encode::Same::Uabd,
        Arr::B16,
        dst,
        left,
        right,
    ));
    a.emit(encode::vaddlp(Arr::B16, dst, dst));
    a.emit(encode::vaddlp(Arr::H8, dst, dst));
    a.emit(encode::vaddlp(Arr::S4, dst, dst));
}

/// PSHUFB: each byte of `index` selects a byte of `table`, or zero when its
/// top bit is set. TBL zeroes indexes from 16, so bits 4 to 6 are cleared
/// first. `dst` may alias either source; `tmp` must not.
pub fn emit_shuffle_bytes(a: &mut Asm, dst: VReg, table: VReg, index: VReg, tmp: VReg) {
    a.emit(encode::vmovi_bytes(tmp, 0x8f));
    a.emit(encode::vlogic(encode::Logic::And, true, tmp, index, tmp));
    a.emit(encode::vtbl(true, 1, dst, table, tmp));
}

/// PMULHRSW: signed word products, rounded and shifted right by 15, keeping
/// the low 16 bits, so `-32768 * -32768` wraps to `0x8000` as on x86. `dst`
/// may alias either source; `lo` and `hi` must not.
pub fn emit_mul_high_round(a: &mut Asm, dst: VReg, left: VReg, right: VReg, lo: VReg, hi: VReg) {
    a.emit(encode::vmull(true, Arr::H4, lo, left, right));
    a.emit(encode::vmull(true, Arr::H8, hi, left, right));
    a.emit(encode::vrshrn(Arr::H4, dst, lo, 15));
    a.emit(encode::vrshrn(Arr::H8, dst, hi, 15));
}

/// PALIGNR: bytes from `imm` up of the 32-byte value `high:low`, zero past
/// its end. `dst` may alias either source; `tmp` must not alias `high`.
pub fn emit_align(a: &mut Asm, dst: VReg, high: VReg, low: VReg, imm: u8, tmp: VReg) {
    match imm {
        0..16 => a.emit(encode::vext(dst, low, high, u32::from(imm))),
        16..32 => {
            a.emit(encode::vzero(true, tmp));
            a.emit(encode::vext(dst, high, tmp, u32::from(imm - 16)));
        }
        _ => a.emit(encode::vzero(true, dst)),
    }
}

/// SHUFPS selects the low two lanes from left and the high two from right.
/// PSHUFD uses the same selection with both inputs bound to the source.
pub fn emit_shuffle32(a: &mut Asm, dst: VReg, left: VReg, right: VReg, imm: u8) {
    match imm {
        0x4e => a.emit(encode::vext(dst, left, right, 8)),
        0x39 | 0x93 if left == right => {
            a.emit(encode::vext(dst, left, right, u32::from(imm & 3) * 4))
        }
        0x50 | 0xfa if left == right => {
            let op = if imm == 0x50 {
                Permute::Zip1
            } else {
                Permute::Zip2
            };
            a.emit(encode::vpermute(op, Arr::S4, dst, left, right));
        }
        0x88 => a.emit(encode::vpermute(Permute::Uzp1, Arr::S4, dst, left, right)),
        0xdd => a.emit(encode::vpermute(Permute::Uzp2, Arr::S4, dst, left, right)),
        0x44 => a.emit(encode::vpermute(Permute::Zip1, Arr::D2, dst, left, right)),
        0xee => a.emit(encode::vpermute(Permute::Zip2, Arr::D2, dst, left, right)),
        0x00 | 0x55 | 0xaa | 0xff if left == right => {
            a.emit(encode::vdup_lane(Arr::S4, dst, left, u32::from(imm & 3)))
        }
        0xe4 if left == right => {
            if dst != left {
                a.emit(encode::vmov(true, dst, left));
            }
        }
        _ => {
            // v18 is outside both register pools and the v16/v17 spill pair.
            let tmp = VReg::new(18);
            // Start with a fully defined vector to avoid a dependency on
            // the previous use of the scratch register.
            a.emit(encode::vdup_lane(Arr::S4, tmp, left, u32::from(imm & 3)));
            for lane in 1..4 {
                let src = if lane < 2 { left } else { right };
                let from = u32::from(imm >> (2 * lane)) & 3;
                if src != left || from != u32::from(imm & 3) {
                    a.emit(encode::vins(2, tmp, lane, src, from));
                }
            }
            a.emit(encode::vmov(true, dst, tmp));
        }
    }
}
