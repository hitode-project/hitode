//! Match the 64-bit libogg packet output function.
//! The stream state is a public structure, so its field offsets are fixed.
//! Require the function to read the packet queue of its first argument, test
//! the gap marker, fill the packet of its second argument and advance.
use adv_pe::{Pe64Image, scn};
use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic as M};
use iced_x86::{InstructionInfoFactory, OpAccess, OpKind, Register as R};
use std::collections::{BTreeMap, BTreeSet};

/// The gap marker of a lacing value.
const GAP: u64 = 0x400;
/// body_returned, lacing_vals, granule_vals, lacing_packet, lacing_returned
/// and packetno of `ogg_stream_state`.
const QUEUE: [u64; 6] = [16, 24, 32, 48, 52, 360];
const ADVANCE: [u64; 3] = [16, 52, 360];
/// packet, bytes, granulepos and packetno of `ogg_packet`.
const OUTPUT: [u64; 4] = [0, 8, 24, 32];

/// One function in address order: up to the first return or jump that no
/// earlier branch passes. Also return its tail calls.
fn body(code: &[u8], base: u64, start: u64) -> Option<(Vec<Instruction>, Vec<u64>)> {
    let data = code.get(start.checked_sub(base)? as usize..)?;
    let mut last = start;
    let mut jumps = Vec::new();
    let mut instructions = Vec::new();
    for i in &mut Decoder::with_ip(64, data, start, DecoderOptions::NONE) {
        if i.is_invalid() || i.ip() >= start + 1024 {
            break;
        }
        instructions.push(i);
        let near = i.op0_kind() == OpKind::NearBranch64;
        let ends = i.next_ip() > last;
        match i.flow_control() {
            FlowControl::ConditionalBranch if near => last = last.max(i.near_branch_target()),
            FlowControl::UnconditionalBranch if near => {
                jumps.push(i.near_branch_target());
                if ends {
                    break;
                }
            }
            FlowControl::Return | FlowControl::Interrupt if ends => break,
            _ => {}
        }
    }
    let end = instructions.last()?.next_ip();
    jumps.retain(|target| !(start..end).contains(target));
    Some((instructions, jumps))
}

fn is_output(code: &[Instruction]) -> bool {
    let (mut stream, mut packet) = (BTreeSet::from([R::RCX]), BTreeSet::from([R::RDX]));
    let (mut reads, mut writes, mut filled) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let mut gap = false;
    let mut info = InstructionInfoFactory::new();
    for i in code {
        if i.mnemonic() == M::Mov
            && i.op0_kind() == OpKind::Register
            && i.op1_kind() == OpKind::Register
        {
            for alias in [&mut stream, &mut packet] {
                if alias.contains(&i.op1_register()) {
                    alias.insert(i.op0_register());
                }
            }
        }
        let last = i.op_count().saturating_sub(1);
        let tested = i.try_immediate(last).unwrap_or_default();
        gap |= match i.mnemonic() {
            M::Test | M::And if matches!(i.op0_register(), R::AH | R::BH | R::CH | R::DH) => {
                tested == GAP >> 8
            }
            M::Test | M::And => tested == GAP,
            M::Bt => tested == u64::from(GAP.trailing_zeros()),
            _ => false,
        };
        for memory in info.info(i).used_memory() {
            if memory.index() != R::None {
                continue;
            }
            let at = memory.displacement();
            let (read, write) = match memory.access() {
                OpAccess::Read | OpAccess::CondRead => (true, false),
                OpAccess::Write | OpAccess::CondWrite => (false, true),
                OpAccess::ReadWrite | OpAccess::ReadCondWrite => (true, true),
                _ => continue,
            };
            if stream.contains(&memory.base()) {
                if read {
                    reads.insert(at);
                }
                if write {
                    writes.insert(at);
                }
            }
            if write && packet.contains(&memory.base()) {
                filled.insert(at);
            }
        }
    }
    gap && QUEUE.iter().all(|at| reads.contains(at))
        && ADVANCE.iter().all(|at| writes.contains(at))
        && OUTPUT.iter().all(|at| filled.contains(at))
}

/// Return the direct calls to packet output as image-relative call sites and
/// targets.
pub fn scan(bytes: &[u8]) -> Vec<(u64, u64)> {
    let Ok(image) = Pe64Image::parse(bytes) else {
        return Vec::new();
    };
    let Ok(functions) = image.runtime_functions() else {
        return Vec::new();
    };
    let mut calls = BTreeMap::<u64, Vec<u64>>::new();
    let regions: Vec<_> = image
        .regions()
        .iter()
        .filter(|r| r.characteristics & scn::MEM_EXECUTE != 0)
        .collect();
    let find = |rva: u64| {
        regions
            .iter()
            .find(|r| (u64::from(r.rva)..u64::from(r.rva) + r.data.len() as u64).contains(&rva))
    };
    for f in functions {
        let begin = u64::from(f.begin_rva);
        let Some(data) = find(begin).and_then(|r| {
            r.data
                .get((f.begin_rva - r.rva) as usize..f.end_rva.checked_sub(r.rva)? as usize)
        }) else {
            continue;
        };
        for i in &mut Decoder::with_ip(64, data, begin, DecoderOptions::NONE) {
            if i.is_call_near() && i.len() == 5 {
                calls
                    .entry(i.near_branch_target())
                    .or_default()
                    .push(i.ip());
            }
        }
    }
    let function = |rva| body(find(rva)?.data, find(rva)?.rva.into(), rva);
    let output = |target| {
        function(target).is_some_and(|(code, tails)| {
            is_output(&code)
                || tails
                    .into_iter()
                    .filter_map(function)
                    .any(|(code, _)| is_output(&code))
        })
    };
    calls
        .into_iter()
        .filter(|&(target, _)| output(target))
        .flat_map(|(target, sites)| sites.into_iter().map(move |site| (site, target)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_pe::{Pe64RuntimeFunction, write64::DllWriter64};

    // Functions authored for this test, at 16-byte boundaries.
    /// `caller` calls `output`, `near_miss` and `reset`.
    const CALLER: [u8; 24] = [
        0x48, 0x83, 0xec, 0x28, 0xe8, 0x17, 0, 0, 0, 0xe8, 0x92, 0, 0, 0, 0xe8, 0xbd, 0, 0, 0,
        0x48, 0x83, 0xc4, 0x28, 0xc3,
    ];
    /// Set the third argument and jump to `TAKE`.
    const OUTPUT: [u8; 8] = [0x41, 0xb8, 1, 0, 0, 0, 0xeb, 8];
    /// Return one packet through the queue fields.
    const TAKE: [u8; 103] = [
        0x49, 0x89, 0xc9, 0x44, 0x8b, 0x51, 0x34, 0x44, 0x39, 0x51, 0x30, 0x7e, 0x57, 0x48, 0x8b,
        0x41, 0x18, 0x42, 0x8b, 4, 0x90, 0xa9, 0, 4, 0, 0, 0x74, 0x0f, 0x41, 0xff, 0x41, 0x34,
        0x49, 0xff, 0x81, 0x68, 1, 0, 0, 0x83, 0xc8, 0xff, 0xc3, 0x89, 0x42, 8, 0x49, 0x63, 0x41,
        0x10, 0x49, 3, 1, 0x48, 0x89, 2, 0x49, 0x8b, 0x41, 0x20, 0x4a, 0x8b, 4, 0xd0, 0x48, 0x89,
        0x42, 0x18, 0x49, 0x8b, 0x81, 0x68, 1, 0, 0, 0x48, 0x89, 0x42, 0x20, 0x41, 1, 0x41, 0x10,
        0x41, 0xff, 0x41, 0x34, 0x49, 0xff, 0x81, 0x68, 1, 0, 0, 0xb8, 1, 0, 0, 0, 0xc3, 0x31,
        0xc0, 0xc3,
    ];
    /// Use the same queue fields without filling a packet.
    const NEAR_MISS: [u8; 34] = [
        0x8b, 0x41, 0x34, 0x8b, 0x41, 0x30, 0x48, 0x8b, 0x41, 0x18, 0x48, 0x8b, 0x41, 0x20, 0xa9,
        0, 4, 0, 0, 0x83, 0x41, 0x10, 1, 0xff, 0x41, 0x34, 0x48, 0xff, 0x81, 0x68, 1, 0, 0, 0xc3,
    ];
    /// Clear the queue.
    const RESET: [u8; 16] = [
        0x31, 0xc0, 0x89, 0x41, 0x10, 0x89, 0x41, 0x34, 0x48, 0x89, 0x81, 0x68, 1, 0, 0, 0xc3,
    ];

    fn image(take: &[u8]) -> Vec<u8> {
        let mut code = Vec::new();
        for function in [&CALLER[..], &OUTPUT, take, &NEAR_MISS, &RESET] {
            code.extend(function);
            code.resize(code.len().next_multiple_of(16), 0xcc);
        }
        let mut image = DllWriter64::new("ogg.dll", 0x1_8000_0000);
        let begin_rva = image.next_rva();
        let size = code.len() as u32;
        image
            .section(".text", code, size, scn::MEM_EXECUTE | scn::MEM_READ)
            .unwrap();
        // sub rsp, 40
        let unwind_data = image
            .section(".rdata", vec![1, 4, 1, 0, 4, 0x42, 0, 0], 8, scn::MEM_READ)
            .unwrap();
        let end_rva = begin_rva + CALLER.len() as u32;
        image
            .runtime_functions(&[Pe64RuntimeFunction {
                begin_rva,
                end_rva,
                unwind_data,
            }])
            .unwrap();
        image.finish().unwrap()
    }

    // spec: CODEC-MAP-1
    #[test]
    fn finds_calls_to_the_function_that_fills_a_packet() {
        assert_eq!(scan(&image(&TAKE)), [(0x1004, 0x1020)]);
        // Without the gap marker test the function is another queue.
        let mut other = TAKE;
        let at = other.windows(4).position(|w| w == [0, 4, 0, 0]).unwrap();
        other[at + 1] = 8;
        assert_eq!(scan(&image(&other)), []);
        assert_eq!(scan(b"not an image"), []);
    }
}
