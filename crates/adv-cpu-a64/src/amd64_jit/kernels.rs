//! Dataflow-verified native NEON kernels for hot AMD64 self-loops.
//!
//! Each detector matches decoded `Amd64Op` dataflow without guest addresses or
//! fixed register numbers, verifies memory bounds, permissions, alignment, and
//! disjointness over the linear window, and always leaves the final iteration
//! for the compiled JIT block so scratch registers, XMM temporaries, and flags
//! remain bit-for-bit identical to the interpreter.

use crate::encode::{Narrowing, Permute, Same, ShiftImm};
use crate::translate::front::amd64::block::{
    Amd64Addr, Amd64Alu, Amd64Block, Amd64Cond, Amd64Op, Amd64SseIntKind as Lane, Amd64SseMoveKind,
    Amd64SseOperand, BlockPrefixCounts,
};
use adv_cpu_core::{
    OperandWidth,
    amd64::{GuestAddressSpace, ScalarState},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Kernel {
    kind: Kind,
    counts: BlockPrefixCounts,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Yuv420Pack(Yuv420Pack),
    Convolve8Horiz(Convolve8Horiz),
    Convolve8Vert(Convolve8Vert),
    BulkCopy128(BulkCopy128),
    BulkFill128(BulkFill128),
}

/// 8x16-byte SSE2 unrolled memory copy loop (`movdqu` loads + `movdqa` stores).
#[derive(Clone, Copy, Debug)]
struct BulkCopy128 {
    src: u8,
    dst: u8,
    len: u8,
}

/// 8x16-byte SSE2 unrolled memory fill loop (`movdqa` stores of one XMM).
#[derive(Clone, Copy, Debug)]
struct BulkFill128 {
    dst: u8,
    len: u8,
    fill_xmm: u8,
}

/// 2x2 planar YUV420 to two rows of packed 32-bit `0x00_V_U_Y` pixels.
#[derive(Clone, Copy, Debug)]
struct Yuv420Pack {
    u_ptr: u8,
    v_off: u8,
    y0_base: u8,
    y1_base: u8,
    y0_odd: u8,
    y1_off: u8,
    dst0: u8,
    dst1_off: u8,
    col_idx: u8,
    count: u8,
}

/// 16-pixel-wide horizontal 8-tap SSSE3 `PMADDUBSW` convolution row loop.
#[derive(Clone, Copy, Debug)]
struct Convolve8Horiz {
    src: u8,
    src_stride: u8,
    dst: u8,
    dst_stride: u8,
    count: u8,
    taps_base: u8,
    taps_off: i64,
    round_xmm: u8,
    avg: bool,
}

/// 16-pixel-wide vertical 8-tap SSSE3 `PMADDUBSW` convolution row loop.
#[derive(Clone, Copy, Debug)]
struct Convolve8Vert {
    src0: u8,
    src1: u8,
    stride: u8,
    stride6: u8,
    dst: u8,
    dst_stride: u8,
    count: u8,
    taps_base: u8,
    taps_off: i64,
    round_xmm: u8,
    avg: bool,
}

impl Kernel {
    pub fn detect(block: &Amd64Block) -> Option<Self> {
        if !block.is_self_loop {
            return None;
        }
        let kind = Yuv420Pack::detect(block)
            .map(Kind::Yuv420Pack)
            .or_else(|| Convolve8Horiz::detect(block).map(Kind::Convolve8Horiz))
            .or_else(|| Convolve8Vert::detect(block).map(Kind::Convolve8Vert))
            .or_else(|| BulkCopy128::detect(block).map(Kind::BulkCopy128))
            .or_else(|| BulkFill128::detect(block).map(Kind::BulkFill128))?;
        Some(Self {
            kind,
            counts: block.total_counts(),
        })
    }

    pub fn counts(self) -> BlockPrefixCounts {
        self.counts
    }

    pub fn run(
        self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        cost: u32,
    ) -> u64 {
        match self.kind {
            Kind::Yuv420Pack(k) => k.run(state, memory, budget, cost),
            Kind::Convolve8Horiz(k) => k.run(state, memory, budget, cost),
            Kind::Convolve8Vert(k) => k.run(state, memory, budget, cost),
            Kind::BulkCopy128(k) => k.run(state, memory, budget, cost),
            Kind::BulkFill128(k) => k.run(state, memory, budget, cost),
        }
    }
}

fn plain(a: Amd64Addr) -> bool {
    !a.gs_relative && !a.rip_relative && !a.addr32
}

fn base_disp(a: Amd64Addr) -> Option<(u8, i64)> {
    (plain(a) && a.index.is_none()).then_some((a.base?, a.disp))
}

fn base_idx(a: Amd64Addr) -> Option<(u8, u8, u8, i64)> {
    plain(a).then_some((a.base?, a.index?, a.scale, a.disp))
}

fn base_idx_unordered(a: Amd64Addr, expected_disp: i64) -> Option<(u8, u8)> {
    let (b, i, scale, disp) = base_idx(a)?;
    (scale == 1 && disp == expected_disp).then_some((b, i))
}

fn other_of(pair: (u8, u8), known: u8) -> Option<u8> {
    if pair.0 == known {
        Some(pair.1)
    } else if pair.1 == known {
        Some(pair.0)
    } else {
        None
    }
}

fn is_lea_add_imm(op: Amd64Op, width: OperandWidth, reg: u8, disp: i64) -> bool {
    matches!(
        op,
        Amd64Op::Lea { dst, addr }
            if dst.index == reg
                && dst.width == width
                && base_disp(addr) == Some((reg, disp))
    )
}

fn is_movzx_byte(op: Amd64Op) -> Option<(u8, Amd64Addr)> {
    match op {
        Amd64Op::Movzx {
            dst,
            src: None,
            addr: Some(a),
            src_width: OperandWidth::Bits8,
        } if dst.width == OperandWidth::Bits32 && plain(a) => Some((dst.index, a)),
        _ => None,
    }
}

fn is_or64(op: Amd64Op, dst_r: u8, src_r: u8) -> bool {
    matches!(
        op,
        Amd64Op::AluRR {
            op: Amd64Alu::Or,
            dst,
            src,
        } if dst.width == OperandWidth::Bits64
            && src.width == OperandWidth::Bits64
            && dst.index == dst_r
            && src.index == src_r
    )
}

fn is_shl64(op: Amd64Op, dst_r: u8, count: u8) -> bool {
    matches!(
        op,
        Amd64Op::ShiftImm {
            op: crate::translate::front::amd64::block::Amd64Shift::Shl,
            dst,
            count: c,
        } if dst.width == OperandWidth::Bits64 && dst.index == dst_r && c == count
    )
}

fn is_add64_reg(op: Amd64Op, reg: u8) -> Option<u8> {
    match op {
        Amd64Op::AluRR {
            op: Amd64Alu::Add,
            dst,
            src,
        } if dst.width == OperandWidth::Bits64
            && src.width == OperandWidth::Bits64
            && dst.index == reg =>
        {
            Some(src.index)
        }
        Amd64Op::Lea { dst, addr } if dst.width == OperandWidth::Bits64 && dst.index == reg => {
            other_of(base_idx_unordered(addr, 0)?, reg)
        }
        _ => None,
    }
}

fn all_distinct(regs: &[u8]) -> bool {
    for (i, &r) in regs.iter().enumerate() {
        if regs[..i].contains(&r) {
            return false;
        }
    }
    true
}

impl Yuv420Pack {
    fn detect(block: &Amd64Block) -> Option<Self> {
        if block.insts.len() != 27 {
            return None;
        }
        let op = |i: usize| block.insts[i].op;

        // 0: movzx tmp_u, byte [u_ptr]
        let (tmp_u, a0) = is_movzx_byte(op(0))?;
        let (u_ptr, 0) = base_disp(a0)? else {
            return None;
        };
        // 1: lea dst0, [dst0 + 8]
        let Amd64Op::Lea {
            dst: dst0_reg,
            addr: a1,
        } = op(1)
        else {
            return None;
        };
        if dst0_reg.width != OperandWidth::Bits64 {
            return None;
        }
        let dst0 = dst0_reg.index;
        if base_disp(a1) != Some((dst0, 8)) {
            return None;
        }
        // 2: movzx tmp_uv, byte [u_ptr + v_off]
        let (tmp_uv, a2) = is_movzx_byte(op(2))?;
        let v_off = other_of(base_idx_unordered(a2, 0)?, u_ptr)?;
        // 3: lea u_ptr, [u_ptr + 1]
        if !is_lea_add_imm(op(3), OperandWidth::Bits64, u_ptr, 1) {
            return None;
        }
        // 4: movzx tmp_px, byte [y0_odd + y1_off]
        let (tmp_px, a4) = is_movzx_byte(op(4))?;
        let (p4a, p4b) = base_idx_unordered(a4, 0)?;
        // 5: lea y0_odd, [y0_odd + 2]
        let Amd64Op::Lea {
            dst: y0_odd_reg,
            addr: a5,
        } = op(5)
        else {
            return None;
        };
        if y0_odd_reg.width != OperandWidth::Bits64 {
            return None;
        }
        let y0_odd = y0_odd_reg.index;
        if base_disp(a5) != Some((y0_odd, 2)) {
            return None;
        }
        let y1_off = other_of((p4a, p4b), y0_odd)?;
        // 6..7: shl tmp_uv, 8; or tmp_uv, tmp_u
        if !is_shl64(op(6), tmp_uv, 8) || !is_or64(op(7), tmp_uv, tmp_u) {
            return None;
        }
        // 8: lea tmp_u(32), [col_idx + col_idx] (or [2*col_idx])
        let Amd64Op::Lea { dst: d8, addr: a8 } = op(8) else {
            return None;
        };
        if d8.width != OperandWidth::Bits32 || d8.index != tmp_u || !plain(a8) || a8.disp != 0 {
            return None;
        }
        let col_idx = match (a8.base, a8.index, a8.scale) {
            (Some(b), Some(i), 1) if b == i => b,
            (None, Some(i), 2) => i,
            _ => return None,
        };
        // 9: shl tmp_uv, 8
        // 10: lea col_idx(32), [col_idx + 1]
        // 11: or tmp_px, tmp_uv
        if !is_shl64(op(9), tmp_uv, 8)
            || !is_lea_add_imm(op(10), OperandWidth::Bits32, col_idx, 1)
            || !is_or64(op(11), tmp_px, tmp_uv)
        {
            return None;
        }
        // 12: movsxd tmp_x2, tmp_u(32)
        let Amd64Op::Movsx {
            dst: d12,
            src: Some(s12),
            addr: None,
            src_width: OperandWidth::Bits32,
        } = op(12)
        else {
            return None;
        };
        if d12.width != OperandWidth::Bits64
            || s12.width != OperandWidth::Bits32
            || s12.index != tmp_u
        {
            return None;
        }
        let tmp_x2 = d12.index;
        // 13: shl tmp_px, 32
        if !is_shl64(op(13), tmp_px, 32) {
            return None;
        }
        // 14: movzx tmp_u, byte [tmp_x2 + y1_base]
        let (r14, a14) = is_movzx_byte(op(14))?;
        if r14 != tmp_u {
            return None;
        }
        let y1_base = other_of(base_idx_unordered(a14, 0)?, tmp_x2)?;
        // 15..16: or tmp_px, tmp_u; or tmp_px, tmp_uv
        if !is_or64(op(15), tmp_px, tmp_u) || !is_or64(op(16), tmp_px, tmp_uv) {
            return None;
        }
        // 17: mov qword [dst0 + dst1_off - 8], tmp_px
        let Amd64Op::MovMR {
            addr: a17,
            src: s17,
        } = op(17)
        else {
            return None;
        };
        if s17.width != OperandWidth::Bits64 || s17.index != tmp_px {
            return None;
        }
        let dst1_off = other_of(base_idx_unordered(a17, -8)?, dst0)?;
        // 18: movzx tmp_px, byte [y0_odd - 2]
        let (r18, a18) = is_movzx_byte(op(18))?;
        if r18 != tmp_px || base_disp(a18) != Some((y0_odd, -2)) {
            return None;
        }
        // 19: movzx tmp_u, byte [tmp_x2 + y0_base]
        let (r19, a19) = is_movzx_byte(op(19))?;
        if r19 != tmp_u {
            return None;
        }
        let y0_base = other_of(base_idx_unordered(a19, 0)?, tmp_x2)?;
        // 20..23: or tmp_px, tmp_uv; shl tmp_px, 32; or tmp_px, tmp_u; or tmp_px, tmp_uv
        if !is_or64(op(20), tmp_px, tmp_uv)
            || !is_shl64(op(21), tmp_px, 32)
            || !is_or64(op(22), tmp_px, tmp_u)
            || !is_or64(op(23), tmp_px, tmp_uv)
        {
            return None;
        }
        // 24: mov qword [dst0 - 8], tmp_px
        let Amd64Op::MovMR {
            addr: a24,
            src: s24,
        } = op(24)
        else {
            return None;
        };
        if s24.width != OperandWidth::Bits64
            || s24.index != tmp_px
            || base_disp(a24) != Some((dst0, -8))
        {
            return None;
        }
        // 25: sub count(64), 1
        let Amd64Op::AluRImm {
            op: Amd64Alu::Sub,
            dst: c_reg,
            imm: 1,
        } = op(25)
        else {
            return None;
        };
        if c_reg.width != OperandWidth::Bits64 {
            return None;
        }
        let count = c_reg.index;
        // 26: jne entry_rip
        if op(26)
            != (Amd64Op::Jcc {
                cc: Amd64Cond::NE,
                target: block.entry_rip,
            })
        {
            return None;
        }

        let written = [
            u_ptr, dst0, y0_odd, col_idx, count, tmp_u, tmp_uv, tmp_px, tmp_x2,
        ];
        let invariant = [v_off, y1_off, y1_base, dst1_off, y0_base];
        if !all_distinct(&written)
            || written.contains(&4)
            || written.iter().any(|r| invariant.contains(r))
        {
            return None;
        }

        Some(Self {
            u_ptr,
            v_off,
            y0_base,
            y1_base,
            y0_odd,
            y1_off,
            dst0,
            dst1_off,
            col_idx,
            count,
        })
    }

    fn run(
        self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        cost: u32,
    ) -> u64 {
        let count = state.regs[self.count as usize];
        let n = count.min(budget / u64::from(cost)).saturating_sub(1);
        if n < 8 {
            return 0;
        }
        let Ok(n_usize) = usize::try_from(n) else {
            return 0;
        };
        let col = state.regs[self.col_idx as usize] as u32;
        // Ensure `2 * (col + k)` stays non-negative in 32-bit signed arithmetic
        // for every accelerated iteration and the final JIT iteration.
        let Some(col_end) = col.checked_add(n as u32).and_then(|c| c.checked_add(1)) else {
            return 0;
        };
        if col_end > (i32::MAX as u32) / 2 {
            return 0;
        }

        let u_addr = state.regs[self.u_ptr as usize];
        let v_addr = u_addr.wrapping_add(state.regs[self.v_off as usize]);
        let y0_even_addr = state.regs[self.y0_base as usize].wrapping_add(u64::from(col) * 2);
        let y1_even_addr = state.regs[self.y1_base as usize].wrapping_add(u64::from(col) * 2);
        let y0_odd_addr = state.regs[self.y0_odd as usize];
        let y1_odd_addr = y0_odd_addr.wrapping_add(state.regs[self.y1_off as usize]);
        // Fast contiguous-row condition: odd Y cursors sit 1 byte past even Y cursors.
        if y0_odd_addr != y0_even_addr.wrapping_add(1)
            || y1_odd_addr != y1_even_addr.wrapping_add(1)
        {
            return 0;
        }
        let dst0_addr = state.regs[self.dst0 as usize];
        let dst1_addr = dst0_addr.wrapping_add(state.regs[self.dst1_off as usize]);

        // Include the final JIT iteration (+1) in the checked ranges so a fault
        // on the trailing iteration cannot observe skipped-iteration scratch state.
        let uv_len = n_usize + 1;
        let y_len = uv_len * 2;
        let dst_len = uv_len * 8;
        let Some(([u_s, v_s, y0_s, y1_s], [d0_s, d1_s])) = memory.window_multi_streams(
            [
                (u_addr, uv_len),
                (v_addr, uv_len),
                (y0_even_addr, y_len),
                (y1_even_addr, y_len),
            ],
            [(dst0_addr, dst_len), (dst1_addr, dst_len)],
            false,
        ) else {
            return 0;
        };

        pack_yuv420_rows(
            &u_s[..n_usize],
            &v_s[..n_usize],
            &y0_s[..n_usize * 2],
            &y1_s[..n_usize * 2],
            &mut d0_s[..n_usize * 8],
            &mut d1_s[..n_usize * 8],
        );

        state.regs[self.u_ptr as usize] = u_addr.wrapping_add(n);
        state.regs[self.dst0 as usize] = dst0_addr.wrapping_add(n * 8);
        state.regs[self.y0_odd as usize] = y0_odd_addr.wrapping_add(n * 2);
        state.regs[self.col_idx as usize] = u64::from(col.wrapping_add(n as u32));
        state.regs[self.count as usize] = count - n;
        n
    }
}

fn pack_yuv420_rows(u: &[u8], v: &[u8], y0: &[u8], y1: &[u8], dst0: &mut [u8], dst1: &mut [u8]) {
    let n = u.len();
    debug_assert_eq!(v.len(), n);
    debug_assert_eq!(y0.len(), n * 2);
    debug_assert_eq!(y1.len(), n * 2);
    debug_assert_eq!(dst0.len(), n * 8);
    debug_assert_eq!(dst1.len(), n * 8);

    let mut i = 0usize;
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // Process 8 chroma samples -> 16 pixels (64 bytes) per row using VST4.
        // SAFETY: AArch64 NEON is mandatory on all supported ARM64 targets;
        // slice bounds are checked by `i + 8 <= n`.
        unsafe {
            let zero = vdupq_n_u8(0);
            while i + 8 <= n {
                let uv_u = vld1_u8(u.as_ptr().add(i));
                let uv_v = vld1_u8(v.as_ptr().add(i));
                let u16v = vcombine_u8(vzip1_u8(uv_u, uv_u), vzip2_u8(uv_u, uv_u));
                let v16v = vcombine_u8(vzip1_u8(uv_v, uv_v), vzip2_u8(uv_v, uv_v));
                let y0v = vld1q_u8(y0.as_ptr().add(i * 2));
                let y1v = vld1q_u8(y1.as_ptr().add(i * 2));
                vst4q_u8(
                    dst0.as_mut_ptr().add(i * 8),
                    uint8x16x4_t(y0v, u16v, v16v, zero),
                );
                vst4q_u8(
                    dst1.as_mut_ptr().add(i * 8),
                    uint8x16x4_t(y1v, u16v, v16v, zero),
                );
                i += 8;
            }
        }
    }
    while i < n {
        let u_b = u[i];
        let v_b = v[i];
        let o = i * 8;
        let yi = i * 2;
        dst0[o..o + 8].copy_from_slice(&[y0[yi], u_b, v_b, 0, y0[yi + 1], u_b, v_b, 0]);
        dst1[o..o + 8].copy_from_slice(&[y1[yi], u_b, v_b, 0, y1[yi + 1], u_b, v_b, 0]);
        i += 1;
    }
}

fn is_movdqu_load(op: Amd64Op) -> Option<(u8, u8, i64)> {
    match op {
        Amd64Op::SseMove {
            kind: Amd64SseMoveKind::Movdqu,
            dst_xmm: Some(x),
            src_xmm: None,
            addr: Some(a),
            aligned: false,
        } => {
            let (b, d) = base_disp(a)?;
            Some((x, b, d))
        }
        _ => None,
    }
}

fn is_movq_load(op: Amd64Op) -> Option<(u8, Amd64Addr)> {
    match op {
        Amd64Op::SseMove {
            kind: Amd64SseMoveKind::Movsd,
            dst_xmm: Some(x),
            src_xmm: None,
            addr: Some(a),
            aligned: false,
        } if plain(a) => Some((x, a)),
        _ => None,
    }
}

fn is_pmaddubsw_mem(op: Amd64Op, dst_xmm: u8) -> Option<(u8, i64)> {
    match op {
        Amd64Op::SseIntArith {
            kind: Lane::MulAddBytes,
            dst,
            src: Amd64SseOperand::Mem(a),
            aligned: true,
        } if dst == dst_xmm => base_disp(a),
        _ => None,
    }
}

fn is_paddsw_rr(op: Amd64Op, dst_xmm: u8, src_xmm: u8) -> bool {
    matches!(
        op,
        Amd64Op::SseIntArith {
            kind: Lane::Same(Same::Sqadd, 1),
            dst,
            src: Amd64SseOperand::Xmm(s),
            ..
        } if dst == dst_xmm && s == src_xmm
    )
}

fn is_paddsw_any(op: Amd64Op, dst_xmm: u8) -> Option<u8> {
    match op {
        Amd64Op::SseIntArith {
            kind: Lane::Same(Same::Sqadd, 1),
            dst,
            src: Amd64SseOperand::Xmm(s),
            ..
        } if dst == dst_xmm => Some(s),
        _ => None,
    }
}

fn is_psraw7(op: Amd64Op, dst_xmm: u8) -> bool {
    matches!(
        op,
        Amd64Op::SseIntArith {
            kind: Lane::Shift(ShiftImm::Sshr, 1, 7),
            dst,
            ..
        } if dst == dst_xmm
    )
}

fn is_packuswb(op: Amd64Op, dst_xmm: u8, src_xmm: u8) -> bool {
    matches!(
        op,
        Amd64Op::SseIntArith {
            kind: Lane::Pack(Narrowing::Sqxtun, 0),
            dst,
            src: Amd64SseOperand::Xmm(s),
            ..
        } if dst == dst_xmm && s == src_xmm
    )
}

fn is_punpcklbw(op: Amd64Op, dst_xmm: u8, src_xmm: u8) -> bool {
    matches!(
        op,
        Amd64Op::SseIntArith {
            kind: Lane::Unpack(Permute::Zip1, 0),
            dst,
            src: Amd64SseOperand::Xmm(s),
            ..
        } if dst == dst_xmm && s == src_xmm
    )
}

fn is_pavgb_mem(op: Amd64Op, dst_xmm: u8) -> Option<u8> {
    match op {
        Amd64Op::SseIntArith {
            kind: Lane::Same(Same::Urhadd, 0),
            dst,
            src: Amd64SseOperand::Mem(a),
            aligned: true,
        } if dst == dst_xmm => {
            let (b, 0) = base_disp(a)? else {
                return None;
            };
            Some(b)
        }
        _ => None,
    }
}

fn is_movdqa_store(op: Amd64Op, src_xmm: u8) -> Option<u8> {
    match op {
        Amd64Op::SseMove {
            kind: Amd64SseMoveKind::Movdqa,
            dst_xmm: None,
            src_xmm: Some(s),
            addr: Some(a),
            aligned: true,
        } if s == src_xmm => {
            let (b, 0) = base_disp(a)? else {
                return None;
            };
            Some(b)
        }
        _ => None,
    }
}

fn read_uniform_taps(memory: &GuestAddressSpace, taps_addr: u64) -> Option<[i8; 8]> {
    if taps_addr & 15 != 0 {
        return None;
    }
    let raw = memory.window_bytes(taps_addr, 64)?;
    let mut taps = [0i8; 8];
    for k in 0..4 {
        let pair = [raw[k * 16], raw[k * 16 + 1]];
        if raw[k * 16..(k + 1) * 16]
            .as_chunks::<2>()
            .0
            .iter()
            .any(|&c| c != pair)
        {
            return None;
        }
        taps[k * 2] = pair[0] as i8;
        taps[k * 2 + 1] = pair[1] as i8;
    }
    Some(taps)
}

fn uniform_round_i16(xmm: [u8; 16]) -> Option<i16> {
    let first = i16::from_le_bytes([xmm[0], xmm[1]]);
    for &chunk in xmm.as_chunks::<2>().0.iter().skip(1) {
        if i16::from_le_bytes(chunk) != first {
            return None;
        }
    }
    Some(first)
}

impl Convolve8Horiz {
    fn detect(block: &Amd64Block) -> Option<Self> {
        let ops: Vec<Amd64Op> = block
            .insts
            .iter()
            .map(|i| i.op)
            .skip_while(|op| matches!(op, Amd64Op::Nop))
            .collect();
        if ops.len() != 34 && ops.len() != 35 {
            return None;
        }
        let mut e = [0u8; 4];
        let mut o = [0u8; 4];
        let mut src = 0u8;
        let mut taps_base = 0u8;
        let mut taps_off = 0i64;
        for k in 0..4 {
            let base = k * 4;
            let (ek, sb0, d0) = is_movdqu_load(ops[base])?;
            let (ok, sb1, d1) = is_movdqu_load(ops[base + 1])?;
            if d0 != -3 + (k as i64) * 2 || d1 != -2 + (k as i64) * 2 {
                return None;
            }
            let (tb0, to0) = is_pmaddubsw_mem(ops[base + 2], ek)?;
            let (tb1, to1) = is_pmaddubsw_mem(ops[base + 3], ok)?;
            if sb0 != sb1 || tb0 != tb1 || to0 != to1 {
                return None;
            }
            if k == 0 {
                src = sb0;
                taps_base = tb0;
                taps_off = to0;
            } else if sb0 != src || tb0 != taps_base || to0 != taps_off + (k as i64) * 16 {
                return None;
            }
            e[k] = ek;
            o[k] = ok;
        }
        if !is_paddsw_rr(ops[16], e[0], e[2])
            || !is_paddsw_rr(ops[17], e[1], e[3])
            || !is_paddsw_rr(ops[18], e[0], e[1])
            || !is_paddsw_rr(ops[19], o[0], o[2])
            || !is_paddsw_rr(ops[20], o[1], o[3])
            || !is_paddsw_rr(ops[21], o[0], o[1])
        {
            return None;
        }
        let round_xmm = is_paddsw_any(ops[22], e[0])?;
        if !is_paddsw_rr(ops[23], o[0], round_xmm)
            || !is_psraw7(ops[24], e[0])
            || !is_psraw7(ops[25], o[0])
            || !is_packuswb(ops[26], e[0], e[0])
            || !is_packuswb(ops[27], o[0], o[0])
            || !is_punpcklbw(ops[28], e[0], o[0])
        {
            return None;
        }
        let mut cursor = 29;
        let avg = ops.len() == 35;
        let avg_dst = if avg {
            let d = is_pavgb_mem(ops[cursor], e[0])?;
            cursor += 1;
            Some(d)
        } else {
            None
        };
        let src_stride = is_add64_reg(ops[cursor], src)?;
        let dst = is_movdqa_store(ops[cursor + 1], e[0])?;
        if let Some(ad) = avg_dst
            && ad != dst
        {
            return None;
        }
        let dst_stride = is_add64_reg(ops[cursor + 2], dst)?;
        let Amd64Op::DecR(c_reg) = ops[cursor + 3] else {
            return None;
        };
        if c_reg.width != OperandWidth::Bits32 {
            return None;
        }
        let count = c_reg.index;
        if ops[cursor + 4]
            != (Amd64Op::Jcc {
                cc: Amd64Cond::NE,
                target: block.entry_rip,
            })
        {
            return None;
        }

        let xmms = [e[0], e[1], e[2], e[3], o[0], o[1], o[2], o[3], round_xmm];
        let written = [src, dst, count];
        let invariant = [src_stride, dst_stride, taps_base];
        if !all_distinct(&xmms)
            || !all_distinct(&written)
            || written.contains(&4)
            || written.iter().any(|r| invariant.contains(r))
        {
            return None;
        }

        Some(Self {
            src,
            src_stride,
            dst,
            dst_stride,
            count,
            taps_base,
            taps_off,
            round_xmm,
            avg,
        })
    }

    fn run(
        self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        cost: u32,
    ) -> u64 {
        let count = state.regs[self.count as usize] as u32 as u64;
        let n = count.min(budget / u64::from(cost)).saturating_sub(1);
        if n < 2 {
            return 0;
        }
        let src_stride = state.regs[self.src_stride as usize];
        let dst_stride = state.regs[self.dst_stride as usize];
        if src_stride == 0
            || src_stride > 65536
            || dst_stride == 0
            || dst_stride > 65536
            || dst_stride & 15 != 0
        {
            return 0;
        }
        let src = state.regs[self.src as usize];
        let dst = state.regs[self.dst as usize];
        if dst & 15 != 0 {
            return 0;
        }
        let Some(src_start) = src.checked_sub(3) else {
            return 0;
        };
        let Some(taps_addr) = state.regs[self.taps_base as usize].checked_add_signed(self.taps_off)
        else {
            return 0;
        };
        let Some(taps) = read_uniform_taps(memory, taps_addr) else {
            return 0;
        };
        let Some(round) = uniform_round_i16(state.xmm[self.round_xmm as usize]) else {
            return 0;
        };

        // Include the trailing JIT row (+1) in both spans.
        let Some(src_len) = n
            .checked_mul(src_stride)
            .and_then(|v| v.checked_add(23))
            .and_then(|v| usize::try_from(v).ok())
        else {
            return 0;
        };
        let Some(dst_len) = n
            .checked_mul(dst_stride)
            .and_then(|v| v.checked_add(16))
            .and_then(|v| usize::try_from(v).ok())
        else {
            return 0;
        };
        let Some(([src_s, _taps_s], [dst_s])) = memory.window_multi_streams(
            [(src_start, src_len), (taps_addr, 64)],
            [(dst, dst_len)],
            self.avg,
        ) else {
            return 0;
        };

        convolve8_horiz_rows(
            src_s,
            src_stride as usize,
            dst_s,
            dst_stride as usize,
            n as usize,
            taps,
            round,
            self.avg,
        );

        state.regs[self.src as usize] = src.wrapping_add(n * src_stride);
        state.regs[self.dst as usize] = dst.wrapping_add(n * dst_stride);
        state.regs[self.count as usize] = count - n;
        n
    }
}

impl Convolve8Vert {
    fn detect(block: &Amd64Block) -> Option<Self> {
        let ops: Vec<Amd64Op> = block
            .insts
            .iter()
            .map(|i| i.op)
            .skip_while(|op| matches!(op, Amd64Op::Nop))
            .collect();
        if ops.len() != 49 && ops.len() != 50 {
            return None;
        }
        // 0..=5: movq loads of rows 0..=5 low 8 bytes.
        let (x0, a0) = is_movq_load(ops[0])?;
        let (src0, 0) = base_disp(a0)? else {
            return None;
        };
        let (x1, a1) = is_movq_load(ops[1])?;
        let (src1, 0) = base_disp(a1)? else {
            return None;
        };
        let (x2, a2) = is_movq_load(ops[2])?;
        let (b2, stride, 2, 0) = base_idx(a2)? else {
            return None;
        };
        let (x3, a3) = is_movq_load(ops[3])?;
        let (b3, s3, 2, 0) = base_idx(a3)? else {
            return None;
        };
        let (x4, a4) = is_movq_load(ops[4])?;
        let (b4, s4, 4, 0) = base_idx(a4)? else {
            return None;
        };
        let (x5, a5) = is_movq_load(ops[5])?;
        let (b5, s5, 4, 0) = base_idx(a5)? else {
            return None;
        };
        if b2 != src0
            || b3 != src1
            || b4 != src0
            || b5 != src1
            || s3 != stride
            || s4 != stride
            || s5 != stride
        {
            return None;
        }
        // 6: punpcklbw x0, x1
        if !is_punpcklbw(ops[6], x0, x1) {
            return None;
        }
        // 7: movq x6, [src0 + stride6]
        let (x6, a7) = is_movq_load(ops[7])?;
        let stride6 = other_of(base_idx_unordered(a7, 0)?, src0)?;
        // 8: punpcklbw x2, x3
        if !is_punpcklbw(ops[8], x2, x3) {
            return None;
        }
        // 9: movq x7, [src1 + stride6]
        let (x7, a9) = is_movq_load(ops[9])?;
        if other_of(base_idx_unordered(a9, 0)?, src1) != Some(stride6) {
            return None;
        }
        // 10: punpcklbw x4, x5
        if !is_punpcklbw(ops[10], x4, x5) {
            return None;
        }
        // 11: pmaddubsw x0, [taps + off0]
        let (taps_base, taps_off) = is_pmaddubsw_mem(ops[11], x0)?;
        // 12: movq h0, [src0 + 8]
        let (h0, a12) = is_movq_load(ops[12])?;
        if base_disp(a12) != Some((src0, 8)) {
            return None;
        }
        // 13: pmaddubsw x2, [taps + off0 + 16]
        if is_pmaddubsw_mem(ops[13], x2) != Some((taps_base, taps_off + 16)) {
            return None;
        }
        // 14: punpcklbw x6, x7
        if !is_punpcklbw(ops[14], x6, x7) {
            return None;
        }
        // 15: movq ht1, [src0 + stride + 8] (or [src1 + 8])
        let (ht1, a15) = is_movq_load(ops[15])?;
        let ok_a15 = base_disp(a15) == Some((src1, 8))
            || other_of(base_idx_unordered(a15, 8).unwrap_or((255, 255)), src0) == Some(stride);
        if !ok_a15 {
            return None;
        }
        // 16: pmaddubsw x4, [taps + off0 + 32]
        if is_pmaddubsw_mem(ops[16], x4) != Some((taps_base, taps_off + 32)) {
            return None;
        }
        // 17: punpcklbw h0, ht1
        if !is_punpcklbw(ops[17], h0, ht1) {
            return None;
        }
        // 18: movq h2, [src0 + 2*stride + 8]
        let (h2, a18) = is_movq_load(ops[18])?;
        if base_idx(a18) != Some((src0, stride, 2, 8)) {
            return None;
        }
        // 19: pmaddubsw x6, [taps + off0 + 48]
        if is_pmaddubsw_mem(ops[19], x6) != Some((taps_base, taps_off + 48)) {
            return None;
        }
        // 20: movq ht3, [src1 + 2*stride + 8]
        let (ht3, a20) = is_movq_load(ops[20])?;
        if base_idx(a20) != Some((src1, stride, 2, 8)) {
            return None;
        }
        // 21: punpcklbw h2, ht3
        if !is_punpcklbw(ops[21], h2, ht3) {
            return None;
        }
        // 22: paddsw x2, x6
        // 23: pmaddubsw h0, [taps + off0]
        if !is_paddsw_rr(ops[22], x2, x6)
            || is_pmaddubsw_mem(ops[23], h0) != Some((taps_base, taps_off))
        {
            return None;
        }
        // 24: movq h4, [src0 + 4*stride + 8]
        let (h4, a24) = is_movq_load(ops[24])?;
        if base_idx(a24) != Some((src0, stride, 4, 8)) {
            return None;
        }
        // 25: paddsw x0, x4
        // 26: pmaddubsw h2, [taps + off0 + 16]
        if !is_paddsw_rr(ops[25], x0, x4)
            || is_pmaddubsw_mem(ops[26], h2) != Some((taps_base, taps_off + 16))
        {
            return None;
        }
        // 27: movq ht5, [src1 + 4*stride + 8]
        let (ht5, a27) = is_movq_load(ops[27])?;
        if base_idx(a27) != Some((src1, stride, 4, 8)) {
            return None;
        }
        // 28: punpcklbw h4, ht5
        // 29: paddsw x0, x2
        // 30: paddsw x0, round_xmm
        if !is_punpcklbw(ops[28], h4, ht5) || !is_paddsw_rr(ops[29], x0, x2) {
            return None;
        }
        let round_xmm = is_paddsw_any(ops[30], x0)?;
        // 31: movq h6, [src0 + stride6 + 8]
        let (h6, a31) = is_movq_load(ops[31])?;
        if other_of(base_idx_unordered(a31, 8)?, src0) != Some(stride6) {
            return None;
        }
        // 32: pmaddubsw h4, [taps + off0 + 32]
        if is_pmaddubsw_mem(ops[32], h4) != Some((taps_base, taps_off + 32)) {
            return None;
        }
        // 33: movq ht7, [src1 + stride6 + 8]
        let (ht7, a33) = is_movq_load(ops[33])?;
        if other_of(base_idx_unordered(a33, 8)?, src1) != Some(stride6) {
            return None;
        }
        // 34..=42:
        if !is_psraw7(ops[34], x0)
            || !is_punpcklbw(ops[35], h6, ht7)
            || is_pmaddubsw_mem(ops[36], h6) != Some((taps_base, taps_off + 48))
            || !is_paddsw_rr(ops[37], h2, h6)
            || !is_paddsw_rr(ops[38], h0, h4)
            || !is_paddsw_rr(ops[39], h0, h2)
            || !is_paddsw_rr(ops[40], h0, round_xmm)
            || !is_psraw7(ops[41], h0)
            || !is_packuswb(ops[42], x0, h0)
        {
            return None;
        }
        // 43..=44: add src0, stride; add src1, stride
        if is_add64_reg(ops[43], src0) != Some(stride)
            || is_add64_reg(ops[44], src1) != Some(stride)
        {
            return None;
        }
        let mut cursor = 45;
        let avg = ops.len() == 50;
        let avg_dst = if avg {
            let d = is_pavgb_mem(ops[cursor], x0)?;
            cursor += 1;
            Some(d)
        } else {
            None
        };
        let dst = is_movdqa_store(ops[cursor], x0)?;
        if let Some(ad) = avg_dst
            && ad != dst
        {
            return None;
        }
        let dst_stride = is_add64_reg(ops[cursor + 1], dst)?;
        let Amd64Op::DecR(c_reg) = ops[cursor + 2] else {
            return None;
        };
        if c_reg.width != OperandWidth::Bits32 {
            return None;
        }
        let count = c_reg.index;
        if ops[cursor + 3]
            != (Amd64Op::Jcc {
                cc: Amd64Cond::NE,
                target: block.entry_rip,
            })
        {
            return None;
        }

        // Verify live XMM non-aliasing across the interleaved low/high computations.
        if !all_distinct(&[x0, x1, x2, x3, x4, x5, x6, x7, round_xmm])
            || !all_distinct(&[x0, x2, x4, x6, h0, ht1, round_xmm])
            || !all_distinct(&[x0, x2, x4, h0, h2, ht3, round_xmm])
            || !all_distinct(&[x0, h0, h2, h4, ht5, round_xmm])
            || !all_distinct(&[x0, h0, h2, h4, h6, ht7, round_xmm])
        {
            return None;
        }
        let written = [src0, src1, dst, count];
        let invariant = [stride, stride6, dst_stride, taps_base];
        if !all_distinct(&written)
            || written.contains(&4)
            || written.iter().any(|r| invariant.contains(r))
        {
            return None;
        }

        Some(Self {
            src0,
            src1,
            stride,
            stride6,
            dst,
            dst_stride,
            count,
            taps_base,
            taps_off,
            round_xmm,
            avg,
        })
    }

    fn run(
        self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        cost: u32,
    ) -> u64 {
        let count = state.regs[self.count as usize] as u32 as u64;
        let n = count.min(budget / u64::from(cost)).saturating_sub(1);
        if n < 2 {
            return 0;
        }
        let stride = state.regs[self.stride as usize];
        let dst_stride = state.regs[self.dst_stride as usize];
        if stride == 0
            || stride > 65536
            || dst_stride == 0
            || dst_stride > 65536
            || dst_stride & 15 != 0
        {
            return 0;
        }
        let src0 = state.regs[self.src0 as usize];
        let src1 = state.regs[self.src1 as usize];
        let stride6 = state.regs[self.stride6 as usize];
        if src1 != src0.wrapping_add(stride) || stride6 != stride.wrapping_mul(6) {
            return 0;
        }
        let dst = state.regs[self.dst as usize];
        if dst & 15 != 0 {
            return 0;
        }
        let Some(taps_addr) = state.regs[self.taps_base as usize].checked_add_signed(self.taps_off)
        else {
            return 0;
        };
        let Some(taps) = read_uniform_taps(memory, taps_addr) else {
            return 0;
        };
        let Some(round) = uniform_round_i16(state.xmm[self.round_xmm as usize]) else {
            return 0;
        };

        // Include the trailing JIT row (+1): row `n` accesses `src0 + (n + 7) * stride + 0..16`.
        let Some(src_len) = n
            .checked_add(7)
            .and_then(|rows| rows.checked_mul(stride))
            .and_then(|v| v.checked_add(16))
            .and_then(|v| usize::try_from(v).ok())
        else {
            return 0;
        };
        let Some(dst_len) = n
            .checked_mul(dst_stride)
            .and_then(|v| v.checked_add(16))
            .and_then(|v| usize::try_from(v).ok())
        else {
            return 0;
        };
        let Some(([src_s, _taps_s], [dst_s])) = memory.window_multi_streams(
            [(src0, src_len), (taps_addr, 64)],
            [(dst, dst_len)],
            self.avg,
        ) else {
            return 0;
        };

        convolve8_vert_rows(
            src_s,
            stride as usize,
            dst_s,
            dst_stride as usize,
            n as usize,
            taps,
            round,
            self.avg,
        );

        state.regs[self.src0 as usize] = src0.wrapping_add(n * stride);
        state.regs[self.src1 as usize] = src1.wrapping_add(n * stride);
        state.regs[self.dst as usize] = dst.wrapping_add(n * dst_stride);
        state.regs[self.count as usize] = count - n;
        n
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn convolve8_sat_i16x8(
    p: [std::arch::aarch64::int16x8_t; 8],
    f: [std::arch::aarch64::int16x8_t; 8],
    round: std::arch::aarch64::int16x8_t,
) -> std::arch::aarch64::uint8x8_t {
    use std::arch::aarch64::*;
    // SAFETY: Each `u8 * i8` product lies in `[-32640, 32385]`, so `vmulq_s16`
    // is exact and `vqaddq_s16` matches x86 `PMADDUBSW` pairwise saturation.
    // The reduction tree matches `(t0 +_s t2) +_s (t1 +_s t3) +_s round`.
    unsafe {
        let t0 = vqaddq_s16(vmulq_s16(p[0], f[0]), vmulq_s16(p[1], f[1]));
        let t1 = vqaddq_s16(vmulq_s16(p[2], f[2]), vmulq_s16(p[3], f[3]));
        let t2 = vqaddq_s16(vmulq_s16(p[4], f[4]), vmulq_s16(p[5], f[5]));
        let t3 = vqaddq_s16(vmulq_s16(p[6], f[6]), vmulq_s16(p[7], f[7]));
        let s02 = vqaddq_s16(t0, t2);
        let s13 = vqaddq_s16(t1, t3);
        let sum = vqaddq_s16(vqaddq_s16(s02, s13), round);
        vqmovun_s16(vshrq_n_s16::<7>(sum))
    }
}

#[allow(clippy::too_many_arguments)]
fn convolve8_horiz_rows(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    rows: usize,
    taps: [i8; 8],
    round: i16,
    avg: bool,
) {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // SAFETY: caller verified `src.len() >= (rows - 1) * src_stride + 23` and
        // `dst.len() >= (rows - 1) * dst_stride + 16`.
        unsafe {
            let f = std::array::from_fn(|k| vdupq_n_s16(i16::from(taps[k])));
            let rv = vdupq_n_s16(round);
            for r in 0..rows {
                let sp = src.as_ptr().add(r * src_stride);
                let dp = dst.as_mut_ptr().add(r * dst_stride);
                let raw: [uint8x16_t; 8] = std::array::from_fn(|k| vld1q_u8(sp.add(k)));
                let lo_in =
                    std::array::from_fn(|k| vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(raw[k]))));
                let hi_in = std::array::from_fn(|k| vreinterpretq_s16_u16(vmovl_high_u8(raw[k])));
                let lo_out = convolve8_sat_i16x8(lo_in, f, rv);
                let hi_out = convolve8_sat_i16x8(hi_in, f, rv);
                let mut out = vcombine_u8(lo_out, hi_out);
                if avg {
                    out = vrhaddq_u8(out, vld1q_u8(dp));
                }
                vst1q_u8(dp, out);
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        for r in 0..rows {
            let sp = &src[r * src_stride..];
            let dp = &mut dst[r * dst_stride..];
            for x in 0..16 {
                let t0 = (i16::from(sp[x]) * i16::from(taps[0]))
                    .saturating_add(i16::from(sp[x + 1]) * i16::from(taps[1]));
                let t1 = (i16::from(sp[x + 2]) * i16::from(taps[2]))
                    .saturating_add(i16::from(sp[x + 3]) * i16::from(taps[3]));
                let t2 = (i16::from(sp[x + 4]) * i16::from(taps[4]))
                    .saturating_add(i16::from(sp[x + 5]) * i16::from(taps[5]));
                let t3 = (i16::from(sp[x + 6]) * i16::from(taps[6]))
                    .saturating_add(i16::from(sp[x + 7]) * i16::from(taps[7]));
                let sum = t0
                    .saturating_add(t2)
                    .saturating_add(t1.saturating_add(t3))
                    .saturating_add(round);
                let mut px = (sum >> 7).clamp(0, 255) as u8;
                if avg {
                    px = ((u16::from(px) + u16::from(dp[x]) + 1) >> 1) as u8;
                }
                dp[x] = px;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn convolve8_vert_rows(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    rows: usize,
    taps: [i8; 8],
    round: i16,
    avg: bool,
) {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // SAFETY: caller verified `src.len() >= (rows + 6) * src_stride + 16` and
        // `dst.len() >= (rows - 1) * dst_stride + 16`.
        unsafe {
            let f = std::array::from_fn(|k| vdupq_n_s16(i16::from(taps[k])));
            let rv = vdupq_n_s16(round);
            let load_row = |idx: usize| -> (int16x8_t, int16x8_t) {
                let v = vld1q_u8(src.as_ptr().add(idx * src_stride));
                (
                    vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(v))),
                    vreinterpretq_s16_u16(vmovl_high_u8(v)),
                )
            };
            let mut lo = [vdupq_n_s16(0); 8];
            let mut hi = [vdupq_n_s16(0); 8];
            for k in 0..7 {
                let (l, h) = load_row(k);
                lo[k] = l;
                hi[k] = h;
            }
            for r in 0..rows {
                let (l7, h7) = load_row(r + 7);
                lo[7] = l7;
                hi[7] = h7;
                let lo_out = convolve8_sat_i16x8(lo, f, rv);
                let hi_out = convolve8_sat_i16x8(hi, f, rv);
                let mut out = vcombine_u8(lo_out, hi_out);
                let dp = dst.as_mut_ptr().add(r * dst_stride);
                if avg {
                    out = vrhaddq_u8(out, vld1q_u8(dp));
                }
                vst1q_u8(dp, out);
                for k in 0..7 {
                    lo[k] = lo[k + 1];
                    hi[k] = hi[k + 1];
                }
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        for r in 0..rows {
            let dp = &mut dst[r * dst_stride..];
            for x in 0..16 {
                let at = |k: usize| i16::from(src[(r + k) * src_stride + x]);
                let t0 = (at(0) * i16::from(taps[0])).saturating_add(at(1) * i16::from(taps[1]));
                let t1 = (at(2) * i16::from(taps[2])).saturating_add(at(3) * i16::from(taps[3]));
                let t2 = (at(4) * i16::from(taps[4])).saturating_add(at(5) * i16::from(taps[5]));
                let t3 = (at(6) * i16::from(taps[6])).saturating_add(at(7) * i16::from(taps[7]));
                let sum = t0
                    .saturating_add(t2)
                    .saturating_add(t1.saturating_add(t3))
                    .saturating_add(round);
                let mut px = (sum >> 7).clamp(0, 255) as u8;
                if avg {
                    px = ((u16::from(px) + u16::from(dp[x]) + 1) >> 1) as u8;
                }
                dp[x] = px;
            }
        }
    }
}

fn is_movdqa_store_disp(op: Amd64Op) -> Option<(u8, u8, i64)> {
    match op {
        Amd64Op::SseMove {
            kind: Amd64SseMoveKind::Movdqa,
            dst_xmm: None,
            src_xmm: Some(s),
            addr: Some(a),
            aligned: true,
        } => {
            let (base, disp) = base_disp(a)?;
            Some((s, base, disp))
        }
        _ => None,
    }
}

fn is_add64_imm(op: Amd64Op, imm: u64) -> Option<u8> {
    match op {
        Amd64Op::AluRImm {
            op: Amd64Alu::Add,
            dst,
            imm: v,
        } if dst.width == OperandWidth::Bits64 && v == imm => Some(dst.index),
        Amd64Op::Lea { dst, addr }
            if dst.width == OperandWidth::Bits64
                && base_disp(addr) == Some((dst.index, imm as i64)) =>
        {
            Some(dst.index)
        }
        _ => None,
    }
}

fn is_sub64_imm(op: Amd64Op, imm: u64) -> Option<u8> {
    match op {
        Amd64Op::AluRImm {
            op: Amd64Alu::Sub,
            dst,
            imm: v,
        } if dst.width == OperandWidth::Bits64 && v == imm => Some(dst.index),
        _ => None,
    }
}

fn is_cmp64_imm(op: Amd64Op, reg: u8, imm: u64) -> bool {
    matches!(
        op,
        Amd64Op::AluRImm {
            op: Amd64Alu::Cmp,
            dst,
            imm: v,
        } if dst.width == OperandWidth::Bits64 && dst.index == reg && v == imm
    )
}

impl BulkCopy128 {
    fn detect(block: &Amd64Block) -> Option<Self> {
        let ops: Vec<Amd64Op> = block
            .insts
            .iter()
            .map(|i| i.op)
            .skip_while(|op| matches!(op, Amd64Op::Nop))
            .collect();
        if ops.len() != 21 {
            return None;
        }
        let mut src = 0u8;
        let mut dst = 0u8;
        for half in 0..2usize {
            let base = half * 8;
            let disp_base = (half as i64) * 64;
            let mut xmms = [0u8; 4];
            for k in 0..4usize {
                let (x, sb, d) = is_movdqu_load(ops[base + k])?;
                if d != disp_base + (k as i64) * 16 {
                    return None;
                }
                if half == 0 && k == 0 {
                    src = sb;
                } else if sb != src {
                    return None;
                }
                xmms[k] = x;
            }
            if !all_distinct(&xmms) {
                return None;
            }
            for k in 0..4usize {
                let (x, db, d) = is_movdqa_store_disp(ops[base + 4 + k])?;
                if x != xmms[k] || d != disp_base + (k as i64) * 16 {
                    return None;
                }
                if half == 0 && k == 0 {
                    dst = db;
                } else if db != dst {
                    return None;
                }
            }
        }
        let a16 = is_add64_imm(ops[16], 128)?;
        let a17 = is_add64_imm(ops[17], 128)?;
        if !((a16 == dst && a17 == src) || (a16 == src && a17 == dst)) {
            return None;
        }
        let len = is_sub64_imm(ops[18], 128)?;
        if !is_cmp64_imm(ops[19], len, 128)
            || ops[20]
                != (Amd64Op::Jcc {
                    cc: Amd64Cond::AE,
                    target: block.entry_rip,
                })
        {
            return None;
        }
        if !all_distinct(&[src, dst, len]) || [src, dst, len].contains(&4) {
            return None;
        }
        Some(Self { src, dst, len })
    }

    fn run(
        self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        cost: u32,
    ) -> u64 {
        let len = state.regs[self.len as usize];
        let iters = len / 128;
        let n = iters.min(budget / u64::from(cost)).saturating_sub(1);
        if n < 2 {
            return 0;
        }
        let src = state.regs[self.src as usize];
        let dst = state.regs[self.dst as usize];
        if dst & 15 != 0 {
            return 0;
        }
        let Some(total_bytes) = n
            .checked_add(1)
            .and_then(|k| k.checked_mul(128))
            .and_then(|b| usize::try_from(b).ok())
        else {
            return 0;
        };
        let Some(([src_s], [dst_s])) =
            memory.window_multi_streams([(src, total_bytes)], [(dst, total_bytes)], false)
        else {
            return 0;
        };
        let copy_bytes = (n as usize) * 128;
        dst_s[..copy_bytes].copy_from_slice(&src_s[..copy_bytes]);
        let advance = n * 128;
        state.regs[self.src as usize] = src.wrapping_add(advance);
        state.regs[self.dst as usize] = dst.wrapping_add(advance);
        state.regs[self.len as usize] = len - advance;
        n
    }
}

impl BulkFill128 {
    fn detect(block: &Amd64Block) -> Option<Self> {
        let ops: Vec<Amd64Op> = block
            .insts
            .iter()
            .map(|i| i.op)
            .skip_while(|op| matches!(op, Amd64Op::Nop))
            .collect();
        if ops.len() != 12 {
            return None;
        }
        let (fill_xmm, dst, d0) = is_movdqa_store_disp(ops[0])?;
        if d0 != 0 {
            return None;
        }
        for (k, &op) in ops.iter().enumerate().take(8).skip(1) {
            let (x, db, d) = is_movdqa_store_disp(op)?;
            if x != fill_xmm || db != dst || d != (k as i64) * 16 {
                return None;
            }
        }
        if is_add64_imm(ops[8], 128) != Some(dst) {
            return None;
        }
        let len = is_sub64_imm(ops[9], 128)?;
        if !is_cmp64_imm(ops[10], len, 128)
            || ops[11]
                != (Amd64Op::Jcc {
                    cc: Amd64Cond::AE,
                    target: block.entry_rip,
                })
        {
            return None;
        }
        if dst == len || dst == 4 || len == 4 {
            return None;
        }
        Some(Self { dst, len, fill_xmm })
    }

    fn run(
        self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        cost: u32,
    ) -> u64 {
        let len = state.regs[self.len as usize];
        let iters = len / 128;
        let n = iters.min(budget / u64::from(cost)).saturating_sub(1);
        if n < 2 {
            return 0;
        }
        let dst = state.regs[self.dst as usize];
        if dst & 15 != 0 {
            return 0;
        }
        let Some(total_bytes) = n
            .checked_add(1)
            .and_then(|k| k.checked_mul(128))
            .and_then(|b| usize::try_from(b).ok())
        else {
            return 0;
        };
        let Some(([], [dst_s])) = memory.window_multi_streams([], [(dst, total_bytes)], false)
        else {
            return 0;
        };
        let fill_bytes = (n as usize) * 128;
        let pat = state.xmm[self.fill_xmm as usize];
        if pat.iter().all(|&b| b == pat[0]) {
            dst_s[..fill_bytes].fill(pat[0]);
        } else {
            for chunk in dst_s[..fill_bytes].as_chunks_mut::<16>().0 {
                *chunk = pat;
            }
        }
        let advance = n * 128;
        state.regs[self.dst as usize] = dst.wrapping_add(advance);
        state.regs[self.len as usize] = len - advance;
        n
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Amd64BlockEngine, Amd64SliceOutcome};
    use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions, ScalarState};

    const RX: Permissions = Permissions {
        read: true,
        write: false,
        execute: true,
    };
    const RW: Permissions = Permissions {
        read: true,
        write: true,
        execute: false,
    };

    const YUV: &[u8] = &[
        0x0f, 0xb6, 0x07, 0x4d, 0x8d, 0x40, 0x08, 0x0f, 0xb6, 0x1c, 0x37, 0x48, 0x8d, 0x7f, 0x01,
        0x0f, 0xb6, 0x2c, 0x0a, 0x48, 0x8d, 0x52, 0x02, 0x48, 0xc1, 0xe3, 0x08, 0x48, 0x09, 0xc3,
        0x43, 0x8d, 0x04, 0x24, 0x48, 0xc1, 0xe3, 0x08, 0x45, 0x8d, 0x64, 0x24, 0x01, 0x48, 0x09,
        0xdd, 0x4c, 0x63, 0xf0, 0x48, 0xc1, 0xe5, 0x20, 0x43, 0x0f, 0xb6, 0x04, 0x1e, 0x48, 0x09,
        0xc5, 0x48, 0x09, 0xdd, 0x4b, 0x89, 0x6c, 0x08, 0xf8, 0x0f, 0xb6, 0x6a, 0xfe, 0x43, 0x0f,
        0xb6, 0x04, 0x16, 0x48, 0x09, 0xdd, 0x48, 0xc1, 0xe5, 0x20, 0x48, 0x09, 0xc5, 0x48, 0x09,
        0xdd, 0x49, 0x89, 0x68, 0xf8, 0x49, 0x83, 0xed, 0x01, 0x75, 0x9b, 0xc3,
    ];

    const HORIZ: &[u8] = &[
        0xf3, 0x41, 0x0f, 0x6f, 0x40, 0xfd, 0xf3, 0x41, 0x0f, 0x6f, 0x48, 0xfe, 0x66, 0x41, 0x0f,
        0x38, 0x04, 0x42, 0x10, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x4a, 0x10, 0xf3, 0x41, 0x0f, 0x6f,
        0x50, 0xff, 0xf3, 0x41, 0x0f, 0x6f, 0x18, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x52, 0x20, 0x66,
        0x41, 0x0f, 0x38, 0x04, 0x5a, 0x20, 0xf3, 0x41, 0x0f, 0x6f, 0x60, 0x01, 0xf3, 0x41, 0x0f,
        0x6f, 0x68, 0x02, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x62, 0x30, 0x66, 0x41, 0x0f, 0x38, 0x04,
        0x6a, 0x30, 0xf3, 0x41, 0x0f, 0x6f, 0x70, 0x03, 0xf3, 0x41, 0x0f, 0x6f, 0x78, 0x04, 0x66,
        0x41, 0x0f, 0x38, 0x04, 0x72, 0x40, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x7a, 0x40, 0x66, 0x0f,
        0xed, 0xc4, 0x66, 0x0f, 0xed, 0xd6, 0x66, 0x0f, 0xed, 0xc2, 0x66, 0x0f, 0xed, 0xcd, 0x66,
        0x0f, 0xed, 0xdf, 0x66, 0x0f, 0xed, 0xcb, 0x66, 0x41, 0x0f, 0xed, 0xc0, 0x66, 0x41, 0x0f,
        0xed, 0xc8, 0x66, 0x0f, 0x71, 0xe0, 0x07, 0x66, 0x0f, 0x71, 0xe1, 0x07, 0x66, 0x0f, 0x67,
        0xc0, 0x66, 0x0f, 0x67, 0xc9, 0x66, 0x0f, 0x60, 0xc1, 0x4d, 0x01, 0xd8, 0x66, 0x41, 0x0f,
        0x7f, 0x01, 0x4d, 0x01, 0xe1, 0xff, 0xc9, 0x0f, 0x85, 0x4e, 0xff, 0xff, 0xff, 0xc3,
    ];

    const HORIZ_AVG: &[u8] = &[
        0xf3, 0x41, 0x0f, 0x6f, 0x40, 0xfd, 0xf3, 0x41, 0x0f, 0x6f, 0x48, 0xfe, 0x66, 0x41, 0x0f,
        0x38, 0x04, 0x42, 0x10, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x4a, 0x10, 0xf3, 0x41, 0x0f, 0x6f,
        0x50, 0xff, 0xf3, 0x41, 0x0f, 0x6f, 0x18, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x52, 0x20, 0x66,
        0x41, 0x0f, 0x38, 0x04, 0x5a, 0x20, 0xf3, 0x41, 0x0f, 0x6f, 0x60, 0x01, 0xf3, 0x41, 0x0f,
        0x6f, 0x68, 0x02, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x62, 0x30, 0x66, 0x41, 0x0f, 0x38, 0x04,
        0x6a, 0x30, 0xf3, 0x41, 0x0f, 0x6f, 0x70, 0x03, 0xf3, 0x41, 0x0f, 0x6f, 0x78, 0x04, 0x66,
        0x41, 0x0f, 0x38, 0x04, 0x72, 0x40, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x7a, 0x40, 0x66, 0x0f,
        0xed, 0xc4, 0x66, 0x0f, 0xed, 0xd6, 0x66, 0x0f, 0xed, 0xc2, 0x66, 0x0f, 0xed, 0xcd, 0x66,
        0x0f, 0xed, 0xdf, 0x66, 0x0f, 0xed, 0xcb, 0x66, 0x41, 0x0f, 0xed, 0xc0, 0x66, 0x41, 0x0f,
        0xed, 0xc8, 0x66, 0x0f, 0x71, 0xe0, 0x07, 0x66, 0x0f, 0x71, 0xe1, 0x07, 0x66, 0x0f, 0x67,
        0xc0, 0x66, 0x0f, 0x67, 0xc9, 0x66, 0x0f, 0x60, 0xc1, 0x66, 0x41, 0x0f, 0xe0, 0x01, 0x4d,
        0x01, 0xd8, 0x66, 0x41, 0x0f, 0x7f, 0x01, 0x4d, 0x01, 0xe1, 0xff, 0xc9, 0x0f, 0x85, 0x49,
        0xff, 0xff, 0xff, 0xc3,
    ];

    const VERT: &[u8] = &[
        0xf3, 0x0f, 0x7e, 0x06, 0xf3, 0x0f, 0x7e, 0x0f, 0xf3, 0x42, 0x0f, 0x7e, 0x14, 0x56, 0xf3,
        0x42, 0x0f, 0x7e, 0x1c, 0x57, 0xf3, 0x42, 0x0f, 0x7e, 0x24, 0x96, 0xf3, 0x42, 0x0f, 0x7e,
        0x2c, 0x97, 0x66, 0x0f, 0x60, 0xc1, 0xf3, 0x42, 0x0f, 0x7e, 0x34, 0x1e, 0x66, 0x0f, 0x60,
        0xd3, 0xf3, 0x42, 0x0f, 0x7e, 0x3c, 0x1f, 0x66, 0x0f, 0x60, 0xe5, 0x66, 0x41, 0x0f, 0x38,
        0x04, 0x40, 0x20, 0xf3, 0x0f, 0x7e, 0x4e, 0x08, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x50, 0x30,
        0x66, 0x0f, 0x60, 0xf7, 0xf3, 0x0f, 0x7e, 0x5f, 0x08, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x60,
        0x40, 0x66, 0x0f, 0x60, 0xcb, 0xf3, 0x42, 0x0f, 0x7e, 0x5c, 0x56, 0x08, 0x66, 0x41, 0x0f,
        0x38, 0x04, 0x70, 0x50, 0xf3, 0x42, 0x0f, 0x7e, 0x6c, 0x57, 0x08, 0x66, 0x0f, 0x60, 0xdd,
        0x66, 0x0f, 0xed, 0xd6, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x48, 0x20, 0xf3, 0x42, 0x0f, 0x7e,
        0x6c, 0x96, 0x08, 0x66, 0x0f, 0xed, 0xc4, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x58, 0x30, 0xf3,
        0x42, 0x0f, 0x7e, 0x7c, 0x97, 0x08, 0x66, 0x0f, 0x60, 0xef, 0x66, 0x0f, 0xed, 0xc2, 0x66,
        0x41, 0x0f, 0xed, 0xc1, 0xf3, 0x42, 0x0f, 0x7e, 0x7c, 0x1e, 0x08, 0x66, 0x41, 0x0f, 0x38,
        0x04, 0x68, 0x40, 0xf3, 0x42, 0x0f, 0x7e, 0x74, 0x1f, 0x08, 0x66, 0x0f, 0x71, 0xe0, 0x07,
        0x66, 0x0f, 0x60, 0xfe, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x78, 0x50, 0x66, 0x0f, 0xed, 0xdf,
        0x66, 0x0f, 0xed, 0xcd, 0x66, 0x0f, 0xed, 0xcb, 0x66, 0x41, 0x0f, 0xed, 0xc9, 0x66, 0x0f,
        0x71, 0xe1, 0x07, 0x66, 0x0f, 0x67, 0xc1, 0x4c, 0x01, 0xd6, 0x4c, 0x01, 0xd7, 0x66, 0x41,
        0x0f, 0x7f, 0x01, 0x4d, 0x01, 0xe1, 0xff, 0xc9, 0x0f, 0x85, 0x02, 0xff, 0xff, 0xff, 0xc3,
    ];

    const VERT_AVG: &[u8] = &[
        0xf3, 0x0f, 0x7e, 0x06, 0xf3, 0x0f, 0x7e, 0x0f, 0xf3, 0x42, 0x0f, 0x7e, 0x14, 0x56, 0xf3,
        0x42, 0x0f, 0x7e, 0x1c, 0x57, 0xf3, 0x42, 0x0f, 0x7e, 0x24, 0x96, 0xf3, 0x42, 0x0f, 0x7e,
        0x2c, 0x97, 0x66, 0x0f, 0x60, 0xc1, 0xf3, 0x42, 0x0f, 0x7e, 0x34, 0x1e, 0x66, 0x0f, 0x60,
        0xd3, 0xf3, 0x42, 0x0f, 0x7e, 0x3c, 0x1f, 0x66, 0x0f, 0x60, 0xe5, 0x66, 0x41, 0x0f, 0x38,
        0x04, 0x40, 0x20, 0xf3, 0x0f, 0x7e, 0x4e, 0x08, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x50, 0x30,
        0x66, 0x0f, 0x60, 0xf7, 0xf3, 0x0f, 0x7e, 0x5f, 0x08, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x60,
        0x40, 0x66, 0x0f, 0x60, 0xcb, 0xf3, 0x42, 0x0f, 0x7e, 0x5c, 0x56, 0x08, 0x66, 0x41, 0x0f,
        0x38, 0x04, 0x70, 0x50, 0xf3, 0x42, 0x0f, 0x7e, 0x6c, 0x57, 0x08, 0x66, 0x0f, 0x60, 0xdd,
        0x66, 0x0f, 0xed, 0xd6, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x48, 0x20, 0xf3, 0x42, 0x0f, 0x7e,
        0x6c, 0x96, 0x08, 0x66, 0x0f, 0xed, 0xc4, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x58, 0x30, 0xf3,
        0x42, 0x0f, 0x7e, 0x7c, 0x97, 0x08, 0x66, 0x0f, 0x60, 0xef, 0x66, 0x0f, 0xed, 0xc2, 0x66,
        0x41, 0x0f, 0xed, 0xc1, 0xf3, 0x42, 0x0f, 0x7e, 0x7c, 0x1e, 0x08, 0x66, 0x41, 0x0f, 0x38,
        0x04, 0x68, 0x40, 0xf3, 0x42, 0x0f, 0x7e, 0x74, 0x1f, 0x08, 0x66, 0x0f, 0x71, 0xe0, 0x07,
        0x66, 0x0f, 0x60, 0xfe, 0x66, 0x41, 0x0f, 0x38, 0x04, 0x78, 0x50, 0x66, 0x0f, 0xed, 0xdf,
        0x66, 0x0f, 0xed, 0xcd, 0x66, 0x0f, 0xed, 0xcb, 0x66, 0x41, 0x0f, 0xed, 0xc9, 0x66, 0x0f,
        0x71, 0xe1, 0x07, 0x66, 0x0f, 0x67, 0xc1, 0x4c, 0x01, 0xd6, 0x4c, 0x01, 0xd7, 0x66, 0x41,
        0x0f, 0xe0, 0x01, 0x66, 0x41, 0x0f, 0x7f, 0x01, 0x4d, 0x01, 0xe1, 0xff, 0xc9, 0x0f, 0x85,
        0xfd, 0xfe, 0xff, 0xff, 0xc3,
    ];

    fn map_code(mem: &mut GuestAddressSpace, base: u64, code: &[u8]) {
        mem.map_zeroed(base, PAGE_SIZE as u64, RW).unwrap();
        mem.write(base, code).unwrap();
        mem.protect(base, PAGE_SIZE as u64, RX).unwrap();
    }

    fn write_taps(mem: &mut GuestAddressSpace, base: u64, taps: [i8; 8]) {
        let mut buf = [0u8; 64];
        for k in 0..4 {
            for p in 0..8 {
                buf[k * 16 + p * 2] = taps[k * 2] as u8;
                buf[k * 16 + p * 2 + 1] = taps[k * 2 + 1] as u8;
            }
        }
        mem.write(base, &buf).unwrap();
    }

    fn round_vec(v: i16) -> [u8; 16] {
        let [lo, hi] = v.to_le_bytes();
        [
            lo, hi, lo, hi, lo, hi, lo, hi, lo, hi, lo, hi, lo, hi, lo, hi,
        ]
    }

    // spec: EXEC-AMD64-72
    #[test]
    fn yuv420_pack_kernel_matches_interpreter_with_tails_budgets_and_overlap() {
        const CODE: u64 = 0x1000_0000;
        const PLANES: u64 = 0x1010_0000;
        const DST: u64 = 0x1020_0000;
        let mut engine = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(true)
            .with_tier2_threshold(0);

        for &(count, overlap, budget_iters) in
            &[(137u64, false, 137u64), (35, false, 20), (19, true, 19)]
        {
            let setup = || {
                let mut mem = GuestAddressSpace::new_windowed(64);
                map_code(&mut mem, CODE, YUV);
                mem.map_zeroed(PLANES, 8 * PAGE_SIZE as u64, RW).unwrap();
                mem.map_zeroed(DST, 8 * PAGE_SIZE as u64, RW).unwrap();
                let data: Vec<u8> = (0..8 * PAGE_SIZE)
                    .map(|i| ((i * 73) ^ (i >> 3) ^ 0x5a) as u8)
                    .collect();
                mem.write(PLANES, &data).unwrap();
                mem.write(DST, &data).unwrap();
                mem
            };
            let mut mem_j = setup();
            let mut mem_i = setup();
            let y0 = PLANES;
            let y1 = PLANES + 512;
            let u = PLANES + 2048;
            let v = PLANES + 3072;
            let dst0 = if overlap { PLANES + 16 } else { DST };
            let dst1 = dst0 + 1920 * 4;

            let mut st_j = ScalarState::new(CODE);
            st_j.regs[7] = u;
            st_j.regs[6] = v.wrapping_sub(u);
            st_j.regs[2] = y0 + 1;
            st_j.regs[1] = y1.wrapping_sub(y0);
            st_j.regs[8] = dst0;
            st_j.regs[9] = dst1.wrapping_sub(dst0);
            st_j.regs[10] = y0;
            st_j.regs[11] = y1;
            st_j.regs[12] = 0;
            st_j.regs[13] = count;
            let mut st_i = st_j.clone();

            let budget = budget_iters * 27;
            for _ in 0..budget {
                st_i.step(&mut mem_i).unwrap();
            }
            let before = engine.stats.kernel_iterations;
            let out = engine
                .run_slice(&mut st_j, &mut mem_j, budget, 0, 0, 0, None)
                .unwrap();
            assert!(
                matches!(out, Amd64SliceOutcome::BudgetExhausted { retired } if retired == budget)
            );
            let expected_kernel = if overlap { 0 } else { budget_iters - 1 };
            assert_eq!(engine.stats.kernel_iterations - before, expected_kernel);
            assert_eq!(st_j.regs, st_i.regs);
            assert_eq!(st_j.rip, st_i.rip);
            assert_eq!(st_j.rflags, st_i.rflags);
            for base in [PLANES, DST] {
                let mut got = vec![0u8; 8 * PAGE_SIZE];
                let mut want = vec![0u8; 8 * PAGE_SIZE];
                mem_j.read(base, &mut got).unwrap();
                mem_i.read(base, &mut want).unwrap();
                assert_eq!(got, want);
            }
        }
    }

    // spec: EXEC-AMD64-72
    #[test]
    fn convolve8_horiz_and_vert_kernels_match_interpreter_with_saturation_and_faults() {
        const CODE_H: u64 = 0x1100_0000;
        const CODE_HA: u64 = 0x1101_0000;
        const CODE_V: u64 = 0x1102_0000;
        const CODE_VA: u64 = 0x1103_0000;
        const SRC: u64 = 0x1110_0000;
        const DST: u64 = 0x1120_0000;
        const TAPS: u64 = 0x1130_0000;

        let mut engine = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(true)
            .with_tier2_threshold(0);

        // Include extreme taps exercising positive/negative i16 saturation in PMADDUBSW & PADDSW.
        let tap_sets: [[i8; 8]; 3] = [
            [-6, 12, -24, 124, 34, -18, 9, -3],
            [127, 127, 127, 127, 127, 127, 127, 127],
            [-128, -128, 127, -128, -128, 127, -128, 127],
        ];

        for (code_addr, code, is_vert, avg, insts) in [
            (CODE_H, HORIZ, false, false, 34u64),
            (CODE_HA, HORIZ_AVG, false, true, 35u64),
            (CODE_V, VERT, true, false, 49u64),
            (CODE_VA, VERT_AVG, true, true, 50u64),
        ] {
            for (ti, &taps) in tap_sets.iter().enumerate() {
                for &(rows, overlap, unaligned, budget_rows) in &[
                    (19u64, false, false, 19u64),
                    (16, false, false, 11),
                    (10, true, false, 10),
                    (8, false, true, 8),
                ] {
                    if ti > 0 && (overlap || unaligned || budget_rows != rows) {
                        continue;
                    }
                    let setup = || {
                        let mut mem = GuestAddressSpace::new_windowed(64);
                        map_code(&mut mem, code_addr, code);
                        mem.map_zeroed(SRC, 4 * PAGE_SIZE as u64, RW).unwrap();
                        mem.map_zeroed(DST, 4 * PAGE_SIZE as u64, RW).unwrap();
                        mem.map_zeroed(TAPS, PAGE_SIZE as u64, RW).unwrap();
                        let src_bytes: Vec<u8> = (0..4 * PAGE_SIZE)
                            .map(|i| match i % 17 {
                                0 => 0,
                                1 => 255,
                                2 => 128,
                                _ => ((i * 53 + ti * 19) ^ (i >> 4)) as u8,
                            })
                            .collect();
                        let dst_bytes: Vec<u8> = (0..4 * PAGE_SIZE)
                            .map(|i| ((i * 29 + 11) ^ (i >> 3)) as u8)
                            .collect();
                        mem.write(SRC, &src_bytes).unwrap();
                        mem.write(DST, &dst_bytes).unwrap();
                        write_taps(&mut mem, TAPS + if is_vert { 32 } else { 16 }, taps);
                        mem
                    };
                    let mut mem_j = setup();
                    let mut mem_i = setup();
                    let src_stride = 48u64;
                    let dst_stride = 32u64;
                    let dst_ptr = if unaligned {
                        DST + 1
                    } else if overlap {
                        SRC + 64
                    } else {
                        DST
                    };
                    let mut st_j = ScalarState::new(code_addr);
                    if is_vert {
                        st_j.regs[6] = SRC;
                        st_j.regs[7] = SRC + src_stride;
                        st_j.regs[10] = src_stride;
                        st_j.regs[11] = src_stride * 6;
                        st_j.regs[8] = TAPS;
                        st_j.regs[9] = dst_ptr;
                        st_j.regs[12] = dst_stride;
                        st_j.regs[1] = rows;
                        st_j.xmm[9] = round_vec(64);
                    } else {
                        st_j.regs[8] = SRC + 16;
                        st_j.regs[9] = dst_ptr;
                        st_j.regs[10] = TAPS;
                        st_j.regs[11] = src_stride;
                        st_j.regs[12] = dst_stride;
                        st_j.regs[1] = rows;
                        st_j.xmm[8] = round_vec(64);
                    }
                    let mut st_i = st_j.clone();
                    let budget = budget_rows * insts;
                    let before = engine.stats.kernel_iterations;
                    let out = engine
                        .run_slice(&mut st_j, &mut mem_j, budget, 0, 0, 0, None)
                        .unwrap();
                    if unaligned {
                        assert!(matches!(out, Amd64SliceOutcome::Fault { .. }));
                        assert_eq!(engine.stats.kernel_iterations - before, 0);
                        let mut interp_fault = false;
                        for _ in 0..budget {
                            if st_i.step(&mut mem_i).is_err() {
                                interp_fault = true;
                                break;
                            }
                        }
                        assert!(interp_fault);
                        assert_eq!(st_j.rip, st_i.rip);
                        continue;
                    }
                    for _ in 0..budget {
                        st_i.step(&mut mem_i).unwrap();
                    }
                    assert!(
                        matches!(out, Amd64SliceOutcome::BudgetExhausted { retired } if retired == budget),
                        "is_vert={is_vert} avg={avg} out={out:?}"
                    );
                    let expected_kernel = if overlap { 0 } else { budget_rows - 1 };
                    assert_eq!(
                        engine.stats.kernel_iterations - before,
                        expected_kernel,
                        "is_vert={is_vert} avg={avg} overlap={overlap}"
                    );
                    assert_eq!(st_j.regs, st_i.regs);
                    assert_eq!(st_j.xmm, st_i.xmm);
                    assert_eq!(st_j.rip, st_i.rip);
                    assert_eq!(st_j.rflags, st_i.rflags);
                    for base in [SRC, DST] {
                        let mut got = vec![0u8; 4 * PAGE_SIZE];
                        let mut want = vec![0u8; 4 * PAGE_SIZE];
                        mem_j.read(base, &mut got).unwrap();
                        mem_i.read(base, &mut want).unwrap();
                        assert_eq!(got, want, "is_vert={is_vert} avg={avg} ti={ti}");
                    }
                }
            }
        }
    }

    const COPY128: &[u8] = &[
        0xf3, 0x0f, 0x6f, 0x0e, 0xf3, 0x0f, 0x6f, 0x56, 0x10, 0xf3, 0x0f, 0x6f, 0x5e, 0x20, 0xf3,
        0x0f, 0x6f, 0x66, 0x30, 0x66, 0x0f, 0x7f, 0x0f, 0x66, 0x0f, 0x7f, 0x57, 0x10, 0x66, 0x0f,
        0x7f, 0x5f, 0x20, 0x66, 0x0f, 0x7f, 0x67, 0x30, 0xf3, 0x0f, 0x6f, 0x4e, 0x40, 0xf3, 0x0f,
        0x6f, 0x56, 0x50, 0xf3, 0x0f, 0x6f, 0x5e, 0x60, 0xf3, 0x0f, 0x6f, 0x66, 0x70, 0x66, 0x0f,
        0x7f, 0x4f, 0x40, 0x66, 0x0f, 0x7f, 0x57, 0x50, 0x66, 0x0f, 0x7f, 0x5f, 0x60, 0x66, 0x0f,
        0x7f, 0x67, 0x70, 0x48, 0x81, 0xc7, 0x80, 0x00, 0x00, 0x00, 0x48, 0x81, 0xc6, 0x80, 0x00,
        0x00, 0x00, 0x49, 0x81, 0xe9, 0x80, 0x00, 0x00, 0x00, 0x49, 0x81, 0xf9, 0x80, 0x00, 0x00,
        0x00, 0x73, 0x94, 0xc3,
    ];

    const FILL128: &[u8] = &[
        0x66, 0x0f, 0x7f, 0x2f, 0x66, 0x0f, 0x7f, 0x6f, 0x10, 0x66, 0x0f, 0x7f, 0x6f, 0x20, 0x66,
        0x0f, 0x7f, 0x6f, 0x30, 0x66, 0x0f, 0x7f, 0x6f, 0x40, 0x66, 0x0f, 0x7f, 0x6f, 0x50, 0x66,
        0x0f, 0x7f, 0x6f, 0x60, 0x66, 0x0f, 0x7f, 0x6f, 0x70, 0x48, 0x81, 0xc7, 0x80, 0x00, 0x00,
        0x00, 0x49, 0x81, 0xe9, 0x80, 0x00, 0x00, 0x00, 0x49, 0x81, 0xf9, 0x80, 0x00, 0x00, 0x00,
        0x73, 0xc2, 0xc3,
    ];

    // spec: EXEC-AMD64-72
    #[test]
    fn bulk_copy128_and_fill128_kernels_match_interpreter_with_overlap_budget_and_faults() {
        const CODE_C: u64 = 0x1200_0000;
        const CODE_F: u64 = 0x1201_0000;
        const SRC: u64 = 0x1210_0000;
        const DST: u64 = 0x1220_0000;
        let mut engine = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(true)
            .with_tier2_threshold(0);

        for &(iters, overlap, unaligned, budget_iters) in &[
            (40u64, false, false, 40u64),
            (30, false, false, 17),
            (12, true, false, 12),
            (6, false, true, 6),
        ] {
            let setup = || {
                let mut mem = GuestAddressSpace::new_windowed(64);
                map_code(&mut mem, CODE_C, COPY128);
                mem.map_zeroed(SRC, 4 * PAGE_SIZE as u64, RW).unwrap();
                mem.map_zeroed(DST, 4 * PAGE_SIZE as u64, RW).unwrap();
                let data: Vec<u8> = (0..4 * PAGE_SIZE)
                    .map(|i| ((i * 41 + 7) ^ (i >> 3)) as u8)
                    .collect();
                mem.write(SRC, &data).unwrap();
                mem
            };
            let mut mem_j = setup();
            let mut mem_i = setup();
            let mut st_j = ScalarState::new(CODE_C);
            st_j.regs[6] = SRC + 3;
            st_j.regs[7] = if unaligned {
                DST + 1
            } else if overlap {
                SRC + 128
            } else {
                DST
            };
            st_j.regs[9] = iters * 128 + 37;
            let mut st_i = st_j.clone();
            let budget = budget_iters * 21;
            let before = engine.stats.kernel_iterations;
            let out = engine
                .run_slice(&mut st_j, &mut mem_j, budget, 0, 0, 0, None)
                .unwrap();
            if unaligned {
                assert!(matches!(out, Amd64SliceOutcome::Fault { .. }));
                assert_eq!(engine.stats.kernel_iterations - before, 0);
                continue;
            }
            for _ in 0..budget {
                st_i.step(&mut mem_i).unwrap();
            }
            assert!(
                matches!(out, Amd64SliceOutcome::BudgetExhausted { retired } if retired == budget)
            );
            assert_eq!(
                engine.stats.kernel_iterations - before,
                if overlap { 0 } else { budget_iters - 1 }
            );
            assert_eq!(st_j.regs, st_i.regs);
            assert_eq!(st_j.xmm, st_i.xmm);
            assert_eq!(st_j.rflags, st_i.rflags);
            for base in [SRC, DST] {
                let mut got = vec![0u8; 4 * PAGE_SIZE];
                let mut want = vec![0u8; 4 * PAGE_SIZE];
                mem_j.read(base, &mut got).unwrap();
                mem_i.read(base, &mut want).unwrap();
                assert_eq!(got, want);
            }
        }

        for (pat, unaligned, budget_iters) in [
            ([0x5au8; 16], false, 35u64),
            (
                [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
                false,
                20,
            ),
            ([0u8; 16], true, 6),
        ] {
            let setup = || {
                let mut mem = GuestAddressSpace::new_windowed(64);
                map_code(&mut mem, CODE_F, FILL128);
                mem.map_zeroed(DST, 4 * PAGE_SIZE as u64, RW).unwrap();
                mem
            };
            let mut mem_j = setup();
            let mut mem_i = setup();
            let mut st_j = ScalarState::new(CODE_F);
            st_j.regs[7] = if unaligned { DST + 4 } else { DST };
            st_j.regs[9] = 35 * 128 + 19;
            st_j.xmm[5] = pat;
            let mut st_i = st_j.clone();
            let budget = budget_iters * 12;
            let before = engine.stats.kernel_iterations;
            let out = engine
                .run_slice(&mut st_j, &mut mem_j, budget, 0, 0, 0, None)
                .unwrap();
            if unaligned {
                assert!(matches!(out, Amd64SliceOutcome::Fault { .. }));
                assert_eq!(engine.stats.kernel_iterations - before, 0);
                continue;
            }
            for _ in 0..budget {
                st_i.step(&mut mem_i).unwrap();
            }
            assert!(
                matches!(out, Amd64SliceOutcome::BudgetExhausted { retired } if retired == budget)
            );
            assert_eq!(engine.stats.kernel_iterations - before, budget_iters - 1);
            assert_eq!(st_j.regs, st_i.regs);
            assert_eq!(st_j.rflags, st_i.rflags);
            let mut got = vec![0u8; 4 * PAGE_SIZE];
            let mut want = vec![0u8; 4 * PAGE_SIZE];
            mem_j.read(DST, &mut got).unwrap();
            mem_i.read(DST, &mut want).unwrap();
            assert_eq!(got, want);
        }
    }
}
