//! Wine 11 AMD64_CONTEXT. Integer registers follow x86 encoding order. RSP
//! belongs to CONTROL, while RBP belongs to INTEGER. FXSAVE stores logical
//! ST slots and an abridged bitmap indexed by physical register.

use super::{get, put, word};
use crate::status::{INVALID_PARAMETER, Status};
use adv_cpu::{X87Register, X87State, backend::ArchitecturalState};

pub const SIZE: usize = 0x4d0;
pub const CONTEXT_AMD64: u32 = 0x0010_0000;
pub const CONTEXT_CONTROL: u32 = CONTEXT_AMD64 | 1;
pub const CONTEXT_INTEGER: u32 = CONTEXT_AMD64 | 2;
pub const CONTEXT_SEGMENTS: u32 = CONTEXT_AMD64 | 4;
pub const CONTEXT_FLOATING_POINT: u32 = CONTEXT_AMD64 | 8;
pub const CONTEXT_DEBUG_REGISTERS: u32 = CONTEXT_AMD64 | 0x10;
pub const CONTEXT_FULL: u32 = CONTEXT_CONTROL | CONTEXT_INTEGER | CONTEXT_FLOATING_POINT;
pub const CONTEXT_ALL: u32 = CONTEXT_FULL | CONTEXT_SEGMENTS | CONTEXT_DEBUG_REGISTERS;
pub const CONTEXT_XSTATE: u32 = CONTEXT_AMD64 | 0x40;
pub const RSP: usize = 4;
const BUFFER_OVERFLOW: Status = 0x8000_0005;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub regs: [u64; 16],
    pub rip: u64,
    pub eflags: u32,
    pub cs: u16,
    pub ss: u16,
    /// DS, ES, FS, GS selectors. The FS/GS bases live outside CONTEXT.
    pub segments: [u16; 4],
    /// DR0, DR1, DR2, DR3, DR6 and DR7 in wire order.
    pub debug: [u64; 6],
    pub x87: X87State,
    pub xmm: [[u8; 16]; 16],
    pub mxcsr: u32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            regs: [0; 16],
            rip: 0,
            eflags: 0x202,
            cs: 0x33,
            ss: 0x2b,
            segments: [0x2b, 0x2b, 0x53, 0x2b],
            debug: [0; 6],
            x87: X87State::default(),
            xmm: [[0; 16]; 16],
            mxcsr: 0x1f80,
        }
    }
}

fn valid(flags: u32) -> bool {
    flags & CONTEXT_AMD64 != 0
        && flags & !(CONTEXT_ALL | CONTEXT_XSTATE) == 0
        && flags != CONTEXT_AMD64
}

fn qword(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// Encode the fixed CONTEXT. For CONTEXT_XSTATE the caller appends
/// CONTEXT_EX and the aligned extension, as in the exception frame.
pub fn encode(state: &State, flags: u32) -> Result<[u8; SIZE], Status> {
    if !valid(flags) {
        return Err(INVALID_PARAMETER);
    }
    let mut bytes = [0; SIZE];
    put(&mut bytes, 0x30, flags);
    if flags & CONTEXT_CONTROL == CONTEXT_CONTROL {
        bytes[0x38..0x3a].copy_from_slice(&state.cs.to_le_bytes());
        bytes[0x42..0x44].copy_from_slice(&state.ss.to_le_bytes());
        put(&mut bytes, 0x44, state.eflags);
        bytes[0x98..0xa0].copy_from_slice(&state.regs[RSP].to_le_bytes());
        bytes[0xf8..0x100].copy_from_slice(&state.rip.to_le_bytes());
    }
    if flags & CONTEXT_SEGMENTS == CONTEXT_SEGMENTS {
        bytes[0x3a..0x42].copy_from_slice(state.segments.map(u16::to_le_bytes).as_flattened());
    }
    if flags & CONTEXT_DEBUG_REGISTERS == CONTEXT_DEBUG_REGISTERS {
        bytes[0x48..0x78].copy_from_slice(state.debug.map(u64::to_le_bytes).as_flattened());
    }
    if flags & CONTEXT_INTEGER == CONTEXT_INTEGER {
        for (i, value) in state.regs.iter().enumerate() {
            if i != RSP {
                let at = 0x78 + i * 8;
                bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
        }
    }
    if flags & CONTEXT_FLOATING_POINT == CONTEXT_FLOATING_POINT {
        put(&mut bytes, 0x34, state.mxcsr);
        let fp = &mut bytes[0x100..0x300];
        let x87 = &state.x87;
        fp[..2].copy_from_slice(&x87.control.to_le_bytes());
        fp[2..4].copy_from_slice(&x87.status.to_le_bytes());
        fp[6..8].copy_from_slice(&x87.opcode.to_le_bytes());
        put(fp, 8, x87.ip);
        fp[12..14].copy_from_slice(&x87.cs.to_le_bytes());
        put(fp, 16, x87.dp);
        fp[20..22].copy_from_slice(&x87.ds.to_le_bytes());
        put(fp, 24, state.mxcsr);
        put(fp, 28, 0xffff);
        for (logical, slot) in fp[32..160].as_chunks_mut::<16>().0.iter_mut().enumerate() {
            let physical = x87.physical_index(logical);
            slot[..10].copy_from_slice(&x87.regs[physical].0);
        }
        for physical in 0..8 {
            fp[4] |= u8::from(x87.physical_tag(physical) != 3) << physical;
        }
        fp[160..416].copy_from_slice(state.xmm.as_flattened());
    }
    Ok(bytes)
}

fn restore_fp(fp: &[u8], captured: Option<&X87State>, state: &mut State) -> Result<(), Status> {
    // NtSetContextThread imports FltSave, including its copy of MXCSR.
    let mxcsr = get(fp, 24);
    let opcode = word(fp, 6);
    if mxcsr & !0xffff != 0 || opcode & !0x7ff != 0 {
        return Err(INVALID_PARAMETER);
    }
    state.mxcsr = mxcsr;
    state.xmm.as_flattened_mut().copy_from_slice(&fp[160..416]);
    let x87 = &mut state.x87;
    let mask = ArchitecturalState::WRITABLE_X87_CONTROL;
    x87.control = (word(fp, 0) & mask) | (x87.control & !mask);
    x87.status = word(fp, 2);
    x87.opcode = opcode;
    x87.ip = get(fp, 8);
    x87.cs = word(fp, 12);
    x87.dp = get(fp, 16);
    x87.ds = word(fp, 20);
    for (logical, slot) in fp[32..160].as_chunks::<16>().0.iter().enumerate() {
        let physical = x87.physical_index(logical);
        let value = X87Register(slot[..10].try_into().unwrap());
        // Keep full captured tags on unedited registers, including MMX aliases.
        let tag = if fp[4] & (1 << physical) == 0 {
            3
        } else if let Some(saved) = captured
            && saved.regs[physical] == value
            && saved.physical_tag(physical) != 3
        {
            saved.physical_tag(physical)
        } else {
            value.tag()
        };
        x87.regs[physical] = value;
        x87.set_physical_tag(physical, tag);
    }
    Ok(())
}

/// Wine 11's extended feature set (AVX, MPX and AVX-512). Standard offsets
/// are relative to the XSAVE header, after the 512-byte legacy save area.
/// Compacted layouts pack only the selected components, all multiples of 64.
pub(crate) fn validate_xstate(xs: &[u8]) -> Result<(), Status> {
    const COMPACTED: u64 = 1 << 63;
    const COMPONENTS: [(usize, usize); 6] = [
        (64, 256),
        (448, 64),
        (512, 64),
        (576, 64),
        (640, 512),
        (1152, 1024),
    ];
    if !(64..=2176).contains(&xs.len()) {
        return Err(INVALID_PARAMETER);
    }
    let mask = qword(xs, 0);
    let compact = qword(xs, 8);
    if mask & !0xff != 0
        || compact & !(COMPACTED | 0xff) != 0
        || (compact != 0 && (compact & COMPACTED == 0 || mask & !3 & !compact != 0))
    {
        return Err(INVALID_PARAMETER);
    }
    let mut packed = 64;
    for (index, (offset, size)) in COMPONENTS.into_iter().enumerate() {
        let bit = 1 << (index + 2);
        let start = if compact == 0 { offset } else { packed };
        if mask & bit != 0 && xs.len() < start + size {
            return Err(BUFFER_OVERFLOW);
        }
        if compact & bit != 0 {
            packed += size;
        }
    }
    Ok(())
}

pub(crate) fn extension(address: u64, bytes: &[u8]) -> Result<&[u8], Status> {
    let ex = bytes.get(SIZE..SIZE + 32).ok_or(INVALID_PARAMETER)?;
    let offset = usize::try_from(get(ex, 16) as i32).map_err(|_| INVALID_PARAMETER)?;
    let at = SIZE + offset;
    let end = at
        .checked_add(get(ex, 20) as usize)
        .ok_or(INVALID_PARAMETER)?;
    let start = address.checked_add(at as u64).ok_or(INVALID_PARAMETER)?;
    let legacy = (-(SIZE as i32)) as u32;
    if offset < 32
        || !start.is_multiple_of(64)
        || address.checked_add(end as u64).is_none()
        || get(ex, 0) != legacy
        || get(ex, 4) as usize != end
        || get(ex, 8) != legacy
        || get(ex, 12) as usize != SIZE
    {
        return Err(INVALID_PARAMETER);
    }
    let xs = bytes.get(at..end).ok_or(INVALID_PARAMETER)?;
    validate_xstate(xs)?;
    Ok(xs)
}

/// Validate the guest CONTEXT at `address` before publishing any NtContinue
/// edits. Pass the original x87 snapshot for a captured context, or None for
/// guest-authored bytes. FXSAVE alone cannot distinguish MMX tags from NaNs.
/// The caller restores the returned optional XSAVE extension alongside the state.
pub fn decode<'a>(
    address: u64,
    bytes: &'a [u8],
    captured: Option<&X87State>,
    state: &mut State,
) -> Result<Option<&'a [u8]>, Status> {
    if bytes.len() < SIZE {
        return Err(INVALID_PARAMETER);
    }
    let flags = get(bytes, 0x30);
    if !valid(flags) {
        return Err(INVALID_PARAMETER);
    }
    let xstate = if flags & CONTEXT_XSTATE == CONTEXT_XSTATE {
        Some(extension(address, bytes)?)
    } else {
        None
    };
    let mut next = state.clone();
    if flags & CONTEXT_CONTROL == CONTEXT_CONTROL {
        next.rip = qword(bytes, 0xf8);
        next.regs[RSP] = qword(bytes, 0x98);
        next.eflags = get(bytes, 0x44);
        if next.rip >> 47 != 0
            || next.regs[RSP] >> 47 != 0
            || word(bytes, 0x38) != state.cs
            || word(bytes, 0x42) != state.ss
            || (next.eflags ^ state.eflags) & !(ArchitecturalState::WRITABLE_EFLAGS | 0x40000) != 0
        {
            return Err(INVALID_PARAMETER);
        }
    }
    if flags & CONTEXT_SEGMENTS == CONTEXT_SEGMENTS {
        next.segments = std::array::from_fn(|i| word(bytes, 0x3a + 2 * i));
    }
    if flags & CONTEXT_DEBUG_REGISTERS == CONTEXT_DEBUG_REGISTERS {
        next.debug = std::array::from_fn(|i| qword(bytes, 0x48 + 8 * i));
    }
    if flags & CONTEXT_INTEGER == CONTEXT_INTEGER {
        for (i, value) in next.regs.iter_mut().enumerate() {
            if i != RSP {
                *value = qword(bytes, 0x78 + i * 8);
            }
        }
    }
    if flags & CONTEXT_FLOATING_POINT == CONTEXT_FLOATING_POINT {
        restore_fp(&bytes[0x100..0x300], captured, &mut next)?;
    }
    *state = next;
    Ok(xstate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> State {
        let mut state = State {
            regs: std::array::from_fn(|i| 0x1_0000_0000 + i as u64),
            rip: 0x7fff_1234_5678,
            eflags: 0x246,
            mxcsr: 0x5fa1,
            xmm: std::array::from_fn(|i| [i as u8 + 1; 16]),
            ..State::default()
        };
        state.x87.set_top(5);
        state.x87.opcode = 0x345;
        for i in 0..8 {
            let value = match i {
                0 => X87Register::default(),
                1 => X87Register::from_parts(0xc001_2345_6789_abcd, 0x7fff),
                _ => X87Register::from_parts(0x8000_0000_0000_0000 + i as u64, 0x3fff),
            };
            state.x87.regs[i] = value;
            if i != 3 {
                state.x87.set_physical_tag(i, value.tag());
            }
        }
        state
    }

    // spec: NT-PROC-2
    #[test]
    fn round_trip_preserves_top_tags_empty_payloads_and_all_xmm() {
        let source = snapshot();
        let bytes = encode(&source, CONTEXT_FULL).unwrap();
        assert_eq!(bytes[0x104], 0xf7);
        assert_eq!(bytes[0x120..0x12a], source.x87.regs[5].0);
        assert_eq!(bytes[0x290..0x2a0], [16; 16]);
        assert_eq!(get(&bytes, 0x34), source.mxcsr);
        let mut target = State::default();
        decode(0x10000, &bytes, None, &mut target).unwrap();
        assert_eq!(target, source);
    }

    // spec: NT-PROC-2
    #[test]
    fn context_groups_do_not_restore_each_others_registers() {
        let source = snapshot();
        for flags in [CONTEXT_INTEGER, CONTEXT_CONTROL, CONTEXT_FLOATING_POINT] {
            let mut bytes = encode(&source, flags).unwrap();
            let mut target = State::default();
            if flags != CONTEXT_CONTROL {
                bytes[0xf8..0x100].fill(0xff);
            }
            if flags != CONTEXT_FLOATING_POINT {
                bytes[0x118..0x11c].fill(0xff);
            }
            decode(0x10000, &bytes, None, &mut target).unwrap();
            assert_eq!(
                target.regs[RSP] == source.regs[RSP],
                flags == CONTEXT_CONTROL
            );
            assert_eq!(target.rip == source.rip, flags == CONTEXT_CONTROL);
            assert_eq!(target.regs[5] == source.regs[5], flags == CONTEXT_INTEGER);
            assert_eq!(target.x87 == source.x87, flags == CONTEXT_FLOATING_POINT);
            assert_eq!(target.xmm == source.xmm, flags == CONTEXT_FLOATING_POINT);
        }
    }

    // spec: NT-PROC-2, WINE-THR-5
    #[test]
    fn rtl_capture_flags_and_debug_only_restores_are_independent() {
        let mut source = snapshot();
        source.segments = [0x23, 0x2b, 0x63, 0];
        source.debug = [0x1_0000_0000, 2, 3, 4, 0xffff_0ff0, 0x401];
        let bytes = encode(&source, 0x10000f).unwrap();
        assert_eq!(word(&bytes, 0x3e), 0x63);
        assert_eq!(&bytes[0x48..0x78], &[0; 48]);
        let mut target = State {
            debug: [1; 6],
            ..State::default()
        };
        decode(0x10000, &bytes, None, &mut target).unwrap();
        assert_eq!(target.segments, source.segments);
        assert_eq!(target.debug, [1; 6]);
        let bytes = encode(&source, CONTEXT_DEBUG_REGISTERS).unwrap();
        assert_eq!(qword(&bytes, 0x48), source.debug[0]);
        assert_eq!(qword(&bytes, 0x68), source.debug[4]);
        assert_eq!(qword(&bytes, 0x70), source.debug[5]);
        decode(0x10000, &bytes, None, &mut target).unwrap();
        assert_eq!(target, source);
    }

    // spec: NT-PROC-2
    #[test]
    fn captured_mmx_tags_survive_a_fresh_target_and_edits_to_other_slots() {
        let mut source = snapshot();
        source.x87.tag = 0;
        source.x87.regs = std::array::from_fn(|i| X87Register::from_parts(i as u64 + 1, 0xffff));
        let mut bytes = encode(&source, CONTEXT_FLOATING_POINT).unwrap();
        let mut target = State::default();
        decode(0x10000, &bytes, Some(&source.x87), &mut target).unwrap();
        assert_eq!(target.x87, source.x87);
        target.x87 = X87State::default();
        bytes[0x120..0x12a].fill(0); // ST(0) is physical register 5.
        bytes[0x104] &= !2; // Physical register 1 is now empty.
        decode(0x10000, &bytes, Some(&source.x87), &mut target).unwrap();
        assert_eq!(target.x87.tag, (1 << 10) | (3 << 2));
        assert_eq!(target.x87.regs[1], source.x87.regs[1]);
        assert_eq!(target.x87.regs[5], X87Register::default());
    }

    fn extended_context(flags: u32, size: usize) -> Vec<u8> {
        let mut bytes = encode(&snapshot(), flags).unwrap().to_vec();
        let end = SIZE + 32 + size;
        bytes.resize(end, 0);
        let ex = &mut bytes[SIZE..];
        put(ex, 0, (-(SIZE as i32)) as u32);
        put(ex, 4, end as u32);
        put(ex, 8, (-(SIZE as i32)) as u32);
        put(ex, 12, SIZE as u32);
        put(ex, 16, 32);
        put(ex, 20, size as u32);
        bytes
    }

    // spec: NT-PROC-2
    #[test]
    fn xstate_only_preserves_every_legacy_group() {
        let mut bytes = extended_context(CONTEXT_XSTATE, 320);
        assert_eq!(get(&bytes, 0x30), 0x100040);
        bytes[0x4f0] = 4; // AVX
        bytes[0x530..].fill(0xa5);
        let mut target = snapshot();
        target.regs[0] = 42;
        target.debug[5] = 0x401;
        let original = target.clone();
        assert_eq!(
            decode(0x10010, &bytes, None, &mut target),
            Ok(Some(&bytes[0x4f0..]))
        );
        assert_eq!(target, original);
        assert_eq!(
            decode(0x10000, &bytes, None, &mut target),
            Err(INVALID_PARAMETER)
        );
        assert_eq!(
            decode(0x10010, &bytes[..SIZE], None, &mut target),
            Err(INVALID_PARAMETER)
        );
        assert_eq!(target, original);
    }

    // spec: NT-PROC-2
    #[test]
    fn xstate_must_be_aligned_at_the_guest_address() {
        let bytes = extended_context(CONTEXT_ALL | CONTEXT_XSTATE, 64);
        let mut target = State::default();
        // 0x10010 + 0x4f0 = 0x10500, a 64-byte boundary.
        assert_eq!(
            decode(0x10010, &bytes, None, &mut target),
            Ok(Some(&bytes[0x4f0..]))
        );
        assert_eq!(target, snapshot());
        for address in [0x10000, u64::MAX - 0x4ef] {
            assert_eq!(
                decode(address, &bytes, None, &mut target),
                Err(INVALID_PARAMETER)
            );
        }
    }

    // spec: NT-PROC-2
    #[test]
    fn incomplete_standard_and_compacted_features_fail_before_register_edits() {
        for (feature, compact, needed) in [
            (2, 0u64, 320),
            (5, 0, 640),
            (5, (1 << 63) | (1 << 5) | (1 << 2), 384),
            (7, 0, 2176),
        ] {
            for size in [64, needed - 1, needed] {
                let mut bytes = extended_context(CONTEXT_ALL | CONTEXT_XSTATE, size);
                bytes[0x4f0] = 1 << feature;
                bytes[0x4f8..0x500].copy_from_slice(&compact.to_le_bytes());
                let mut target = State::default();
                let result = decode(0x10010, &bytes, None, &mut target);
                if size < needed {
                    assert_eq!(result, Err(BUFFER_OVERFLOW));
                    assert_eq!(target, State::default());
                } else {
                    assert_eq!(result, Ok(Some(&bytes[0x4f0..])));
                    assert_eq!(target, snapshot());
                }
            }
        }
    }

    // spec: NT-PROC-2
    #[test]
    fn invalid_continuations_publish_nothing() {
        for offset in [0x30, 0x38, 0x44, 0x98, 0xf8, 0x118] {
            let mut bytes = encode(&snapshot(), CONTEXT_FULL).unwrap();
            bytes[offset..offset + 8].fill(0xff);
            let mut target = State::default();
            assert_eq!(
                decode(0x10000, &bytes, None, &mut target),
                Err(INVALID_PARAMETER)
            );
            assert_eq!(target, State::default());
        }
    }
}
