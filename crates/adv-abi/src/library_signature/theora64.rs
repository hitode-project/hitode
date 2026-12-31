//! Match the 64-bit integer decoder with a leading allocator argument.
//! The decoder is private to the library. Derive its layout from the
//! initialization, cleanup and packet functions together.
use adv_pe::{Pe64Image, scn};
use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic as M, OpKind, Register as R};

#[derive(Clone, Copy)]
pub struct Layout {
    pub refs: u64,
    pub indices: u64,
    pub keyframe: u64,
    pub pp_level: u64,
    pub output: u64,
    pub callback: u64,
}

#[derive(Clone, Copy)]
pub enum Entry {
    Init,
    Clear,
    Packet,
}

fn operand(i: &Instruction, base: R, op: u32, kind: M) -> Option<u64> {
    (i.mnemonic() == kind
        && i.op_kind(op) == OpKind::Memory
        && i.memory_base() == base
        && i.memory_index() == R::None)
        .then(|| i.memory_displacement64())
}

fn packet(code: &[Instruction]) -> Option<Layout> {
    use R::{R8, RBX, RDX};
    if !code
        .iter()
        .any(|i| i.mnemonic() == M::Mov && i.op0_register() == RBX && i.op1_register() == RDX)
        || !code.iter().any(|i| operand(i, R8, 1, M::Movsxd) == Some(8))
        || !code.iter().any(|i| operand(i, R8, 1, M::Mov) == Some(0))
    {
        return None;
    }
    // A missing reference copies the three 24-byte plane descriptors.
    let moves: Vec<_> = code
        .iter()
        .filter(|i| matches!(i.mnemonic(), M::Movups | M::Movsd))
        .copied()
        .collect();
    let copy = moves.windows(10).find(|w| {
        if w[0].memory_displacement64() > 65536 || w[1].memory_displacement64() > 65536 {
            return false;
        }
        (0..5).all(|j| {
            let kind = if j == 4 { M::Movsd } else { M::Movups };
            let src = operand(&w[2 * j], RBX, 1, kind);
            let dest = operand(&w[2 * j + 1], RBX, 0, kind);
            src.is_some()
                && dest.is_some()
                && w[2 * j].op0_register() == w[2 * j + 1].op1_register()
                && src == Some(w[0].memory_displacement64() + 16 * j as u64)
                && dest == Some(w[1].memory_displacement64() + 16 * j as u64)
        })
    })?;
    let refs = copy[0].memory_displacement64();
    let output = copy[1].memory_displacement64();
    let indices = refs.checked_sub(6 * 4)?;
    let keyframe = code.windows(4).find_map(|w| {
        let k = operand(&w[0], RBX, 1, M::Mov)?;
        if k > 65536 {
            return None;
        }
        (operand(&w[1], RBX, 1, M::Mov) == Some(k + 8)
            && operand(&w[2], RBX, 1, M::Movzx) == Some(k + 25)
            && operand(&w[3], RBX, 1, M::Mov) == Some(60))
        .then_some(k)
    })?;
    if !(refs > 64 && keyframe >= refs + 6 * 72 && output > keyframe + 32 && output < 65536) {
        return None;
    }
    let callback = output + 72;
    let has = |offset, op, kind| {
        code.iter()
            .any(|i| operand(i, RBX, op, kind) == Some(offset))
    };
    if !has(indices, 0, M::Cmp)
        || !has(indices + 4, 0, M::Cmp)
        || !has(indices + 8, 0, M::Mov)
        || !has(keyframe + 16, 0, M::Mov)
        || !has(keyframe + 24, 1, M::Lea)
        || !has(callback, 1, M::Mov)
        || !has(callback + 8, 1, M::Mov)
        || !has(refs + 6 * 72, 1, M::Mov)
    {
        return None;
    }
    Some(Layout {
        refs,
        indices,
        keyframe,
        output,
        callback,
        pp_level: 0,
    })
}

fn init(code: &[Instruction], layout: Layout) -> Option<(u64, u64, u64)> {
    use R::{R15, RBP};
    let fields: Vec<_> = code
        .iter()
        .filter_map(|i| operand(i, RBP, 0, M::Mov))
        .collect();
    // Initialization zeros the postprocessing level, all three scratch pointers
    // and the stripe callback. Quantization follows the eighty tree pointers.
    let post = fields.windows(6).find(|w| {
        w.iter().all(|&k| k <= 65536)
            && w[4] == layout.callback
            && w[5] == layout.callback + 8
            && w[3] + 16 == layout.output
            && w[2] + 8 == w[3]
            && w[1] + 8 == w[2]
    })?;
    let tree = code.iter().find_map(|i| operand(i, RBP, 1, M::Lea))?;
    let quant = code
        .iter()
        .any(|i| operand(i, R15, 1, M::Lea) == Some(80 * 8));
    let limits = code
        .iter()
        .filter_map(|i| operand(i, R15, 1, M::Movups))
        .eq((0..4).map(|n| 80 * 8 + 256 + n * 16));
    let drop = code
        .iter()
        .rev()
        .find(|i| i.is_call_near())?
        .near_branch_target();
    (limits && quant && tree < post[0] && post[0] < layout.output).then_some((tree, drop, post[0]))
}

fn clear(code: &[Instruction], layout: Layout, tree: u64, drop: u64) -> bool {
    use R::{RBP, RDX};
    let scratch = layout.output - 32;
    code.iter()
        .any(|i| operand(i, RDX, 1, M::Mov) == Some(scratch + 16))
        && code
            .iter()
            .any(|i| operand(i, RBP, 1, M::Lea) == Some(tree))
        && code
            .iter()
            .any(|i| operand(i, RBP, 1, M::Mov) == Some(layout.refs + 6 * 72))
        && code
            .iter()
            .any(|i| i.is_call_near() && i.near_branch_target() == drop)
        && code.iter().any(|i| {
            i.mnemonic() == M::Mov && i.op1_kind() == OpKind::Immediate32 && i.immediate32() == 80
        })
}

pub type Calls = Vec<(u64, u64, Entry)>;

/// Return the decoder layout and direct call sites as image-relative offsets.
pub fn scan(bytes: &[u8]) -> Option<(Layout, Calls)> {
    let image = Pe64Image::parse(bytes).ok()?;
    // th_setup_info contains eighty table pointers, two sets of 64
    // quantizers, then the 64 loop filter limits, copied as four vectors.
    let limits = (80u32 * 8 + 2 * 64 * 2).to_le_bytes();
    if !image.regions().iter().any(|r| {
        r.characteristics & scn::MEM_EXECUTE != 0 && r.data.windows(4).any(|w| w == limits)
    }) {
        return None;
    }
    let functions = image.runtime_functions().ok()?;
    // MSVC emits chained unwind records for disjoint saves in one function.
    let mut bodies = Vec::new();
    let mut calls = Vec::new();
    for region in image
        .regions()
        .iter()
        .filter(|r| r.characteristics & scn::MEM_EXECUTE != 0)
    {
        let start = u64::from(region.rva);
        let end = start + region.data.len() as u64;
        for group in functions.chunk_by(|a, b| a.end_rva == b.begin_rva) {
            let begin = u64::from(group[0].begin_rva);
            if !(start..end).contains(&begin) {
                continue;
            }
            let limit = group.last()?.end_rva;
            let Some(data) = region
                .data
                .get((begin - start) as usize..(u64::from(limit) - start) as usize)
            else {
                continue;
            };
            let code: Vec<_> = Decoder::with_ip(64, data, begin, DecoderOptions::NONE)
                .into_iter()
                .collect();
            calls.extend(
                code.iter()
                    .filter(|i| i.is_call_near() && i.len() == 5)
                    .map(|i| (i.ip(), i.near_branch_target())),
            );
            if code.len() >= 32
                && code.iter().any(|i| {
                    i.mnemonic() == M::Mov
                        && i.op1_register() == R::RDX
                        && matches!(i.op0_register(), R::RBP | R::RBX)
                })
            {
                bodies.push((begin, code));
            }
        }
    }
    let mut packets = bodies
        .iter()
        .filter_map(|(pc, code)| Some((*pc, packet(code)?)));
    let (decode, mut layout) = packets.next()?;
    if packets.next().is_some() {
        return None;
    }
    let mut setups = bodies
        .iter()
        .filter_map(|(pc, code)| Some((*pc, init(code, layout)?)));
    let (create, (tree, drop, pp)) = setups.next()?;
    if setups.next().is_some() {
        return None;
    }
    let mut frees = bodies
        .iter()
        .filter(|(_, code)| clear(code, layout, tree, drop));
    let destroy = frees.next()?.0;
    if frees.next().is_some() {
        return None;
    }
    layout.pp_level = pp;
    let mut bindings = Vec::new();
    for (target, kind) in [
        (create, Entry::Init),
        (destroy, Entry::Clear),
        (decode, Entry::Packet),
    ] {
        let old = bindings.len();
        bindings.extend(
            calls
                .iter()
                .filter(|(_, to)| *to == target)
                .map(|&(pc, to)| (pc, to, kind)),
        );
        if bindings.len() == old {
            return None;
        }
    }
    Some((layout, bindings))
}
