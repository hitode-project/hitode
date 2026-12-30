//! Independent packed-byte interpolation in validated AMD64 self-loops.
use crate::encode::{Narrowing, Permute, Same, ShiftImm};
use crate::translate::front::amd64::block::{
    Amd64Alu, Amd64Block, Amd64Cond, Amd64Op, Amd64Reg, Amd64SseIntKind as Lane, Amd64SseMoveKind,
    Amd64SseOperand,
};
use adv_cpu_core::{
    OperandWidth,
    amd64::{GuestAddressSpace, ScalarState},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Blend {
    src: u8,
    dst: u8,
    count: u8,
    zero: u8,
    weight: u8,
    shift: u8,
    rows: Option<Rows>,
}

// Tail test and branch, two advances and a loop test, then six header operations.
pub(super) const ROW_CONTROL: u64 = 2 + 4 + 6;

#[derive(Clone, Copy, Debug)]
struct Rows {
    src: u8,
    dst: u8,
    src_step: u8,
    dst_step: u8,
    width: u8,
    remaining: u8,
    tail: u8,
}

fn tested(op: Amd64Op) -> Option<Amd64Reg> {
    match op {
        Amd64Op::TestRR { lhs, rhs } if lhs == rhs && lhs.width == OperandWidth::Bits32 => {
            Some(lhs)
        }
        _ => None,
    }
}

fn advance(op: Amd64Op) -> Option<(Amd64Reg, Amd64Reg)> {
    match op {
        Amd64Op::AluRR {
            op: Amd64Alu::Add,
            dst,
            src,
        } if dst.width == OperandWidth::Bits64 && src.width == OperandWidth::Bits64 => {
            Some((dst, src))
        }
        _ => None,
    }
}

fn stream(op: Amd64Op, store: bool) -> Option<(u8, u8)> {
    let Amd64Op::SseMove {
        kind: Amd64SseMoveKind::Movsd,
        dst_xmm,
        src_xmm,
        addr: Some(a),
        aligned: false,
    } = op
    else {
        return None;
    };
    if a.index.is_some() || a.disp != 0 || a.rip_relative || a.gs_relative || a.addr32 {
        return None;
    }
    Some((a.base?, if store { src_xmm? } else { dst_xmm? }))
}

fn lane(op: Amd64Op, expected: Lane, dst: u8) -> Option<u8> {
    match op {
        Amd64Op::SseIntArith {
            kind,
            dst: d,
            src: Amd64SseOperand::Xmm(src),
            ..
        } if kind == expected && d == dst => Some(src),
        _ => None,
    }
}

impl Blend {
    // Match dataflow, not register numbers or guest addresses. Every temporary
    // must be defined before use and neither invariant may be overwritten.
    pub fn detect(block: &Amd64Block) -> Option<Self> {
        if !block.is_self_loop {
            return None;
        }
        if block.insts.len() == 15 {
            return Self::fixed_point(block);
        }
        if block.insts.len() != 14 {
            return None;
        }
        let op = |i: usize| block.insts[i].op;
        let (src, a) = stream(op(0), false)?;
        let (dst, b) = stream(op(2), false)?;
        let unpack = Lane::Unpack(Permute::Zip1, 0);
        let zero = lane(op(3), unpack, b)?;
        let weight = lane(op(6), Lane::Same(Same::Mul, 1), b)?;
        let inc = |reg| Amd64Op::AluRImm {
            op: Amd64Alu::Add,
            dst: Amd64Reg::gpr64(reg),
            imm: 8,
        };
        let Amd64Op::AluRImm {
            op: Amd64Alu::Add,
            dst: count,
            imm,
        } = op(12)
        else {
            return None;
        };
        if src == dst
            || [src, dst, count.index].contains(&4)
            || [src, dst].contains(&count.index)
            || count.width != OperandWidth::Bits32
            || imm as u32 != u32::MAX
            || a == b
            || [a, b].contains(&zero)
            || [a, b].contains(&weight)
            || op(1) != inc(src)
            || lane(op(4), unpack, a)? != zero
            || lane(op(5), Lane::Same(Same::Sub, 1), b)? != a
            || lane(op(7), Lane::Shift(ShiftImm::Sshr, 1, 7), b)? != b
            || lane(op(8), Lane::Same(Same::Add, 1), b)? != a
            || lane(op(9), Lane::Pack(Narrowing::Sqxtun, 0), b)? != zero
            || stream(op(10), true)? != (dst, b)
            || op(11) != inc(dst)
            || op(13)
                != (Amd64Op::Jcc {
                    cc: Amd64Cond::NE,
                    target: block.entry_rip,
                })
        {
            return None;
        }
        Some(Self {
            src,
            dst,
            count: count.index,
            zero,
            weight,
            shift: 7,
            rows: None,
        })
    }

    // (src - dst) * weight + (dst << 8), retaining the high byte.
    fn fixed_point(block: &Amd64Block) -> Option<Self> {
        let op = |i: usize| block.insts[i].op;
        let (src, a) = stream(op(0), false)?;
        let (dst, b) = stream(op(1), false)?;
        let unpack = Lane::Unpack(Permute::Zip1, 0);
        let zero = lane(op(2), unpack, a)?;
        let weight = lane(op(5), Lane::Same(Same::Mul, 1), a)?;
        let inc = |reg| Amd64Op::AluRImm {
            op: Amd64Alu::Add,
            dst: Amd64Reg::gpr64(reg),
            imm: 8,
        };
        let Amd64Op::DecR(count) = op(13) else {
            return None;
        };
        if src == dst
            || [src, dst, count.index].contains(&4)
            || [src, dst].contains(&count.index)
            || count.width != OperandWidth::Bits32
            || a == b
            || [a, b].contains(&zero)
            || [a, b].contains(&weight)
            || lane(op(3), unpack, b)? != zero
            || lane(op(4), Lane::Same(Same::Sub, 1), a)? != b
            || lane(op(6), Lane::Shift(ShiftImm::Shl, 1, 8), b)? != b
            || lane(op(7), Lane::Same(Same::Add, 1), a)? != b
            || lane(op(8), Lane::Shift(ShiftImm::Ushr, 1, 8), a)? != a
            || lane(op(9), Lane::Pack(Narrowing::Sqxtun, 0), a)? != zero
            || stream(op(10), true)? != (dst, a)
            || op(11) != inc(src)
            || op(12) != inc(dst)
            || op(14)
                != (Amd64Op::Jcc {
                    cc: Amd64Cond::NE,
                    target: block.entry_rip,
                })
        {
            return None;
        }
        Some(Self {
            src,
            dst,
            count: count.index,
            zero,
            weight,
            shift: 8,
            rows: None,
        })
    }

    // Prove the taken path from one completed row to the next. Only the
    // zero-tail edge is admitted. Neither a call nor a memory access may
    // intervene. Watch all three auxiliary blocks with the inner loop.
    pub fn find_rows(
        &mut self,
        inner: &Amd64Block,
        decode: impl Fn(u64) -> Option<Amd64Block>,
        spans: &mut Vec<(u64, usize)>,
    ) -> Option<()> {
        use Amd64Op::{DecR, Jcc, MovRR};
        let tail = decode(inner.end_rip)?;
        let [test, branch] = tail.insts.as_slice() else {
            return None;
        };
        let odd = tested(test.op)?;
        let Jcc {
            cc: Amd64Cond::E,
            target,
        } = branch.op
        else {
            return None;
        };
        let step = decode(target)?;
        let [d, s, test, branch] = step.insts.as_slice() else {
            return None;
        };
        let (dst, ds) = advance(d.op)?;
        let (src, ss) = advance(s.op)?;
        let left = tested(test.op)?;
        let Jcc {
            cc: Amd64Cond::NE,
            target,
        } = branch.op
        else {
            return None;
        };
        let head = decode(target)?;
        let [dec, d, s, c, test, branch] = head.insts.as_slice() else {
            return None;
        };
        let width = tested(test.op)?;
        let counter = Amd64Reg {
            index: self.count,
            width: OperandWidth::Bits32,
            high_byte: false,
        };
        if head.end_rip != inner.entry_rip
            || dec.op != DecR(left)
            || d.op
                != (MovRR {
                    dst: Amd64Reg::gpr64(self.dst),
                    src: dst,
                })
            || s.op
                != (MovRR {
                    dst: Amd64Reg::gpr64(self.src),
                    src,
                })
            || c.op
                != (MovRR {
                    dst: counter,
                    src: width,
                })
            || !matches!(
                branch.op,
                Jcc {
                    cc: Amd64Cond::E,
                    ..
                }
            )
        {
            return None;
        }
        let written = [
            self.dst, self.src, self.count, dst.index, src.index, left.index,
        ];
        let invariant = [width.index, odd.index, ss.index, ds.index];
        for (i, r) in written.iter().enumerate() {
            if *r == 4 || written[..i].contains(r) || invariant.contains(r) {
                return None;
            }
        }
        self.rows = Some(Rows {
            src: src.index,
            dst: dst.index,
            src_step: ss.index,
            dst_step: ds.index,
            width: width.index,
            remaining: left.index,
            tail: odd.index,
        });
        spans.extend(tail.spans);
        spans.extend(step.spans);
        spans.extend(head.spans);
        Some(())
    }

    fn run_rows(
        self,
        rows: Rows,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        cost: u64,
    ) -> Option<(u64, u64)> {
        let reg = |r: u8| state.regs[r as usize];
        let width = reg(rows.width) as u32 as u64;
        let left = reg(rows.remaining) as u32 as u64;
        let pitch = width * 8;
        let ss = reg(rows.src_step);
        let ds = reg(rows.dst_step);
        // Limit speculative page checks on widely spaced or descending rows.
        let valid_stride = pitch..=pitch * 2;
        let src = reg(rows.src);
        let dst = reg(rows.dst);
        // A quantum can end partway through a row. Both cursors must
        // agree with the counter before using the outer loop's bases.
        let current = reg(self.count) as u32 as u64;
        let skipped = width.checked_sub(current)?;
        let offset = skipped * 8;
        if current == 0
            || left == 0
            || reg(rows.tail) as u32 != 0
            || reg(self.src) != src.checked_add(offset)?
            || reg(self.dst) != dst.checked_add(offset)?
            || !valid_stride.contains(&ss)
            || !valid_stride.contains(&ds)
        {
            return None;
        }
        // Always execute an inner iteration after the batch. Its loads
        // overwrite both XMM temporaries and its ALU reconstructs all flags.
        // Calculate the end relative to the row origin. Only charge for
        // the part after the current cursors.
        let from_origin = budget.checked_add(skipped.checked_mul(cost)?)?;
        let row_cost = width * cost + ROW_CONTROL;
        let count = left.min(from_origin.saturating_sub(cost) / row_cost);
        if count == 0 {
            return None;
        }
        let remaining = from_origin - count * row_cost;
        let extra = width.min(remaining / cost) - 1;
        let end = width * count + extra;
        let bytes = usize::try_from(end.checked_mul(8)?).ok()?;
        // Include the first native iteration in the proof so a fault cannot
        // expose the skipped instructions' stale XMM or flag state.
        let span = |stride: u64| {
            usize::try_from(stride.checked_mul(count)?.checked_add(extra * 8 + 8)?).ok()
        };
        let (input, output) = memory.window_stream_ranges(src, span(ss)?, dst, span(ds)?)?;
        let layout = Layout {
            width: pitch as usize,
            src_stride: ss as usize,
            dst_stride: ds as usize,
        };
        layout.run(
            input,
            output,
            offset as usize..bytes,
            state.xmm[self.weight as usize],
            self.shift,
        );
        state.regs[rows.src as usize] += ss * count;
        state.regs[rows.dst as usize] += ds * count;
        state.regs[self.src as usize] = src + ss * count + extra * 8;
        state.regs[self.dst as usize] = dst + ds * count + extra * 8;
        state.regs[rows.remaining as usize] = left - count;
        state.regs[self.count as usize] = width - extra;
        Some((end - skipped, count))
    }

    pub fn run(
        self,
        state: &mut ScalarState,
        memory: &mut GuestAddressSpace,
        budget: u64,
        cost: u32,
    ) -> (u64, u64) {
        if state.xmm[self.zero as usize][..8] != [0; 8] {
            return (0, 0);
        }
        if let Some(rows) = self.rows
            && let Some(done) = self.run_rows(rows, state, memory, budget, cost.into())
        {
            return done;
        }
        let count = state.regs[self.count as usize] as u32 as u64;
        // The ordinary final iteration reconstructs both XMM temporaries,
        // flags and the branch outcome, including a partial-budget exit.
        let n = count.min(budget / u64::from(cost)).saturating_sub(1);
        if n < 64 {
            return (0, 0);
        }
        let bytes = n as usize * 8;
        let Some((src, dst)) = memory.window_streams(
            state.regs[self.src as usize],
            state.regs[self.dst as usize],
            bytes + 8,
        ) else {
            return (0, 0);
        };
        blend(
            &src[..bytes],
            &mut dst[..bytes],
            state.xmm[self.weight as usize],
            self.shift,
        );
        state.regs[self.src as usize] += bytes as u64;
        state.regs[self.dst as usize] += bytes as u64;
        state.regs[self.count as usize] = count - n;
        (n, 0)
    }
}

pub(super) const PARALLEL_BYTES: usize = 1024 * 1024;
fn blend(src: &[u8], dst: &mut [u8], weight: [u8; 16], shift: u8) {
    assert_eq!(src.len(), dst.len());
    Layout {
        width: src.len(),
        src_stride: src.len(),
        dst_stride: src.len(),
    }
    .run(src, dst, 0..src.len(), weight, shift);
}

#[derive(Clone, Copy)]
struct Layout {
    width: usize,
    src_stride: usize,
    dst_stride: usize,
}

impl Layout {
    fn run(
        self,
        src: &[u8],
        dst: &mut [u8],
        active: std::ops::Range<usize>,
        weight: [u8; 16],
        shift: u8,
    ) {
        if active.is_empty() {
            return;
        }
        // Logical offsets exclude row padding.
        let end = active.end;
        assert!(active.start < self.width);
        let layout = if self.width == self.src_stride && self.width == self.dst_stride {
            Self {
                width: end,
                src_stride: end,
                dst_stride: end,
            }
        } else {
            self
        };
        assert!(
            layout.width > 0
                && layout.width <= layout.src_stride
                && layout.width <= layout.dst_stride
        );
        let last = (end - 1) / layout.width;
        let tail = (end - 1) % layout.width + 1;
        assert!(
            src.len() >= tail
                && dst.len() >= tail
                && last <= (src.len() - tail) / layout.src_stride
                && last <= (dst.len() - tail) / layout.dst_stride
        );
        #[cfg(target_vendor = "apple")]
        if active.len() >= PARALLEL_BYTES {
            const CHUNK: usize = 32 * 1024;
            use std::ffi::c_void;
            struct Work {
                src: *const u8,
                dst: *mut u8,
                active: std::ops::Range<usize>,
                layout: Layout,
                weight: [u8; 16],
                shift: u8,
            }
            unsafe extern "C-unwind" fn apply(ctx: *mut c_void, i: usize) {
                // SAFETY: dispatch_apply_f visits each index exactly once. The
                // caller pins two disjoint spans for this synchronous operation.
                unsafe {
                    let w = &*ctx.cast::<Work>();
                    // Split logical chunks at row boundaries. Only the active
                    // bytes of each row are borrowed, never its padding.
                    let mut pos = w.active.start + i * CHUNK;
                    let end = (pos + CHUNK).min(w.active.end);
                    while pos < end {
                        let row = pos / w.layout.width;
                        let x = pos % w.layout.width;
                        let size = (end - pos).min(w.layout.width - x);
                        lanes(
                            std::slice::from_raw_parts(
                                w.src.add(row * w.layout.src_stride + x),
                                size,
                            ),
                            std::slice::from_raw_parts_mut(
                                w.dst.add(row * w.layout.dst_stride + x),
                                size,
                            ),
                            w.weight,
                            w.shift,
                        );
                        pos += size;
                    }
                }
            }
            let mut work = Work {
                src: src.as_ptr(),
                dst: dst.as_mut_ptr(),
                active,
                layout,
                weight,
                shift,
            };
            // SAFETY: the stack context outlives all callbacks, which write
            // disjoint chunks and finish before the guest thread resumes.
            unsafe {
                dispatch2::DispatchQueue::apply_f(
                    work.active.len().div_ceil(CHUNK),
                    None,
                    (&raw mut work).cast(),
                    apply,
                );
            }
            return;
        }
        for (row, (input, output)) in src
            .chunks(layout.src_stride)
            .zip(dst.chunks_mut(layout.dst_stride))
            .take(last + 1)
            .enumerate()
        {
            let size = if row == last { tail } else { layout.width };
            let start = if row == 0 { active.start } else { 0 };
            lanes(&input[start..size], &mut output[start..size], weight, shift);
        }
    }
}

// When both coefficients fit in bytes, the weighted sum fits in a word.
// For shift 7 the signed difference product is also in [-32640, 32640],
// so distributing the add across the shift preserves arithmetic rounding.
// Shift 8 takes the high byte of a modular sum with reversed coefficients.
fn weighted<const SHIFT: i32>(
    src: &[u8],
    dst: &mut [u8],
    a: std::arch::aarch64::uint8x8_t,
    b: std::arch::aarch64::uint8x8_t,
) {
    use std::arch::aarch64::*;
    let (src, tail) = src.as_chunks::<16>();
    let (dst, end) = dst.as_chunks_mut::<16>();
    // SAFETY: AArch64 NEON. All loads and stores use complete chunks;
    // the remaining bytes, if any, form one complete guest iteration.
    unsafe {
        let aa = vcombine_u8(a, a);
        let bb = vcombine_u8(b, b);
        for (s, d) in src.iter().zip(dst) {
            let x = vld1q_u8(s.as_ptr());
            let y = vld1q_u8(d.as_ptr());
            let bytes;
            if SHIFT == 8 {
                // UZP2 takes the high byte of each sum. Keep both high
                // multiplies on the original vectors. LLVM otherwise
                // extracts their upper halves inside the loop.
                // SAFETY: register-only integer NEON, no memory or flags.
                // The two partial sums cannot alias the inputs.
                std::arch::asm!(
                    "umull  {lo:v}.8h, {x:v}.8b, {a:v}.8b",
                    "umull2 {hi:v}.8h, {x:v}.16b, {a:v}.16b",
                    "umlal  {lo:v}.8h, {y:v}.8b, {b:v}.8b",
                    "umlal2 {hi:v}.8h, {y:v}.16b, {b:v}.16b",
                    "uzp2   {out:v}.16b, {lo:v}.16b, {hi:v}.16b",
                    x = in(vreg) x, y = in(vreg) y,
                    a = in(vreg) aa, b = in(vreg) bb,
                    lo = out(vreg) _, hi = out(vreg) _,
                    out = lateout(vreg) bytes,
                    options(pure, nomem, nostack, preserves_flags)
                );
            } else {
                let lower = vmlal_u8(vmull_u8(vget_low_u8(x), a), vget_low_u8(y), b);
                let upper = vmlal_high_u8(vmull_high_u8(x, aa), y, bb);
                bytes = vshrn_high_n_u16::<SHIFT>(vshrn_n_u16::<SHIFT>(lower), upper);
            }
            vst1q_u8(d.as_mut_ptr(), bytes);
        }
        if tail.len() == 8 && end.len() == 8 {
            let sum = vmlal_u8(
                vmull_u8(vld1_u8(tail.as_ptr()), a),
                vld1_u8(end.as_ptr()),
                b,
            );
            vst1_u8(end.as_mut_ptr(), vshrn_n_u16::<SHIFT>(sum));
        }
    }
}

fn lanes(src: &[u8], dst: &mut [u8], weight: [u8; 16], shift: u8) {
    use std::arch::aarch64::*;
    debug_assert_eq!(src.len(), dst.len());
    // SAFETY: AArch64 NEON, unaligned loads within complete 8-byte chunks.
    // SSE2 low-word multiply and add wrap before unsigned saturation.
    unsafe {
        let words = vreinterpretq_u16_u8(vld1q_u8(weight.as_ptr()));
        // A padded batch can contain many short rows. One complete
        // vector is enough to pair iterations, even with an 8-byte tail.
        if src.len() >= 16 {
            let high = vmaxvq_u16(words);
            // Doubling both 7-bit coefficients makes the sum at most
            // 255 * 256. Its high byte gives the original floor division.
            // At either endpoint one coefficient would need nine bits.
            if ((shift == 7 && high < 128) || (shift == 8 && high < 256)) && vminvq_u16(words) > 0 {
                let w = vmovn_u16(words);
                let zero = vdup_n_u8(0);
                let a = if shift == 7 {
                    vsub_u8(zero, vadd_u8(w, w))
                } else {
                    w
                };
                return weighted::<8>(src, dst, a, vsub_u8(zero, a));
            }
            if shift == 7 && high <= 128 {
                let b = vmovn_u16(words);
                return weighted::<7>(src, dst, vsub_u8(vdup_n_u8(128), b), b);
            }
        }
        let w = vreinterpretq_s16_u16(words);
        for (s, d) in src
            .as_chunks::<8>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<8>().0)
        {
            let a = vreinterpretq_s16_u16(vmovl_u8(vld1_u8(s.as_ptr())));
            let b = vreinterpretq_s16_u16(vmovl_u8(vld1_u8(d.as_ptr())));
            let result = if shift == 7 {
                let product = vmulq_s16(vsubq_s16(b, a), w);
                vqmovun_s16(vsraq_n_s16::<7>(a, product))
            } else {
                let sum = vmlaq_s16(vshlq_n_s16::<8>(b), vsubq_s16(a, b), w);
                vshrn_n_u16::<8>(vreinterpretq_u16_s16(sum))
            };
            vst1_u8(d.as_mut_ptr(), result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: EXEC-AMD64-72
    #[test]
    fn byte_coefficients_match_signed_and_wrapping_words() {
        let src: Vec<u8> = (0..520).map(|i| (i * 73) as u8).collect();
        for shift in [7, 8] {
            for weight in 0..=257u16 {
                let mut w = [0; 16];
                for (i, pair) in w.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let lane = if i == 0 {
                        weight
                    } else {
                        1 + (weight + 17 * i as u16) % 127
                    };
                    pair.copy_from_slice(&lane.to_le_bytes());
                }
                let dst: Vec<u8> = src.iter().map(|x| !x).collect();
                let mut expected = dst.clone();
                for (i, byte) in expected.iter_mut().enumerate() {
                    let a = i16::from(src[i]);
                    let b = i16::from(*byte);
                    let k = i16::from_le_bytes(w.as_chunks::<2>().0[i % 8]);
                    *byte = if shift == 7 {
                        (a + ((b - a).wrapping_mul(k) >> 7)).clamp(0, 255) as u8
                    } else {
                        ((a - b).wrapping_mul(k).wrapping_add(b << 8) as u16 >> 8) as u8
                    };
                }
                for len in [8, 16, 24, 120, 128, 520] {
                    let mut actual = dst.clone();
                    lanes(&src[..len], &mut actual[..len], w, shift);
                    assert_eq!(
                        &actual[..len],
                        &expected[..len],
                        "shift={shift}, weight={weight}, len={len}"
                    );
                    assert_eq!(&actual[len..], &dst[len..]);
                }
            }
        }
    }

    // spec: EXEC-AMD64-72
    #[test]
    fn high_byte_blends_match_every_byte_pair_and_keep_unaligned_tails() {
        let len = 256usize * 256 + 8;
        let src: Vec<_> = (0..len + 3)
            .map(|i| ((i.saturating_sub(3)) >> 8) as u8)
            .collect();
        let input = &src[3..];
        for (shift, weights) in [
            (7, [1u16, 2, 31, 63, 64, 65, 126, 127]),
            (8, [1, 2, 85, 127, 128, 129, 254, 255]),
        ] {
            for rotation in 0..8 {
                let mut w = weights;
                w.rotate_left(rotation);
                let mut dst = vec![0xa5; len + 10];
                for (i, d) in dst[5..5 + len].iter_mut().enumerate() {
                    *d = i as u8;
                }
                lanes(
                    input,
                    &mut dst[5..5 + len],
                    w.map(u16::to_le_bytes).as_flattened().try_into().unwrap(),
                    shift,
                );
                for (i, &x) in input.iter().enumerate() {
                    let y = i as u8;
                    let k = w[i % 8];
                    let (a, b) = if shift == 7 {
                        (128 - k, k)
                    } else {
                        (k, 256 - k)
                    };
                    let sum = u16::from(x) * a + u16::from(y) * b;
                    assert_eq!(dst[i + 5], (sum >> shift) as u8);
                }
                assert_eq!(&dst[..5], &[0xa5; 5]);
                assert_eq!(&dst[len + 5..], &[0xa5; 5]);
            }
        }
    }

    // spec: EXEC-AMD64-72
    #[test]
    fn padded_parallel_rows_preserve_gaps_and_partial_last_row() {
        let layout = Layout {
            width: 4088,
            src_stride: 4096,
            dst_stride: 4224,
        };
        let start = 104;
        let len = PARALLEL_BYTES + start + 24;
        let rows = len.div_ceil(layout.width);
        let src: Vec<_> = (0..rows * layout.src_stride)
            .map(|i| ((i * 13) ^ (i >> 9)) as u8)
            .collect();
        let mut dst = vec![47; rows * layout.dst_stride];
        let mut expected = dst.clone();
        let weight = [0, 0, 64, 0, 128, 0, 32, 0, 17, 0, 42, 0, 100, 0, 10, 0];
        for row in 0..rows {
            let n = layout.width.min(len - row * layout.width);
            let from = row * layout.src_stride;
            let to = row * layout.dst_stride;
            let x = if row == 0 { start } else { 0 };
            lanes(
                &src[from + x..from + n],
                &mut expected[to + x..to + n],
                weight,
                7,
            );
        }
        layout.run(&src, &mut dst, start..len, weight, 7);
        assert!(dst == expected);
    }

    // spec: EXEC-AMD64-72
    #[test]
    fn parallel_strips_match_wrapping_word_arithmetic_including_tail() {
        let size = PARALLEL_BYTES + 24;
        let src: Vec<_> = (0..size).map(|i| (i * 37) as u8).collect();
        let weights = [0u16, 1, 77, 128, 255, 32000, 32768, 65535];
        let mut w = [0; 16];
        for (bytes, value) in w.as_chunks_mut::<2>().0.iter_mut().zip(weights) {
            bytes.copy_from_slice(&value.to_le_bytes());
        }
        for shift in [7, 8] {
            let mut dst: Vec<_> = (0..size).map(|i| (i * 19 + 51) as u8).collect();
            let mut expected = dst.clone();
            for (i, byte) in expected.iter_mut().enumerate() {
                let a = i16::from(src[i]);
                let b = i16::from(*byte);
                let weight = weights[i % 8] as i16;
                *byte = if shift == 7 {
                    (a + ((b - a).wrapping_mul(weight) >> 7)).clamp(0, 255) as u8
                } else {
                    ((a - b).wrapping_mul(weight).wrapping_add(b << 8) as u16 >> 8) as u8
                };
            }
            blend(&src, &mut dst, w, shift);
            assert!(dst == expected);
        }
    }
}
