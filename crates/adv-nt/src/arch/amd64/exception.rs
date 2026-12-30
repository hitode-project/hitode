//! AMD64 KiUserExceptionDispatcher entry, following Wine 11
//! dlls/ntdll/unix/signal_x86_64.c (exc_stack_layout and context_init_xstate).
//! The guest dispatcher performs PE handler lookup and unwinding.

use crate::context::amd64::{self as context, CONTEXT_ALL, CONTEXT_XSTATE, RSP, State};
use crate::status::{INVALID_PARAMETER, STACK_OVERFLOW, Status};
use std::ops::Range;

const EXCEPTION_SINGLE_STEP: u32 = 0x8000_0004;
const TF: u32 = 0x100;
pub const CONTEXT_EX: usize = context::SIZE;
pub const EXCEPTION_RECORD: usize = 0x4f0;
pub const MACHINE_FRAME: usize = 0x590;
pub const FRAME_SIZE: usize = 0x5c0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestAbi {
    MsX64,
    SysV64,
}

impl GuestAbi {
    pub const fn red_zone(self) -> u64 {
        match self {
            Self::MsX64 => 0,
            Self::SysV64 => 128,
        }
    }
}

pub struct Record<'a> {
    pub code: u32,
    pub flags: u32,
    pub nested: u64,
    pub address: u64,
    pub information: &'a [u64],
}

#[derive(Clone, Copy)]
pub struct Stack {
    /// Lowest usable byte, above the permanent guard.
    pub bottom: u64,
    /// Page boundary of the currently committed part.
    pub limit: u64,
    pub top: u64,
}

#[derive(Debug)]
pub struct Frame {
    pub rsp: u64,
    pub rip: u64,
    pub eflags: u32,
    pub bytes: Vec<u8>,
    /// Retained outside the guest frame for NtContinue's full tag restore.
    pub captured_x87: adv_cpu::X87State,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub status: Status,
    pub exception: u32,
}

/// Build a frame from an interrupted context. The caller supplies the original
/// context RIP (already adjusted for a breakpoint) and the ABI at that RIP.
/// Grow the stack before the caller publishes the frame or changes registers.
pub fn dispatch(
    state: &State,
    abi: GuestAbi,
    dispatcher: u64,
    record: Record<'_>,
    xstate: &[u8],
    stack: Stack,
    grow: impl FnOnce(Range<u64>) -> Result<(), Status>,
) -> Result<Frame, Failure> {
    let fail = |status| Failure {
        status,
        exception: record.code,
    };
    if record.information.len() > 15 {
        return Err(fail(INVALID_PARAMETER));
    }
    if !xstate.is_empty() {
        context::validate_xstate(xstate).map_err(fail)?;
    }
    let size = xstate
        .len()
        .checked_add(FRAME_SIZE)
        .and_then(|size| u32::try_from(size).ok())
        .ok_or_else(|| fail(INVALID_PARAMETER))?;
    let original_rsp = state.regs[RSP];
    let rsp = original_rsp
        .checked_sub(abi.red_zone() + u64::from(size))
        .map(|addr| addr & !63)
        .ok_or_else(|| fail(STACK_OVERFLOW))?;
    // NT-SYS-6: Never ask the VM to commit the permanent stack guard.
    if rsp < stack.bottom || original_rsp > stack.top {
        return Err(fail(STACK_OVERFLOW));
    }
    if rsp < stack.limit {
        grow((rsp & !0xfff)..stack.limit).map_err(fail)?;
    }

    let mut bytes = vec![0; size as usize];
    bytes[..context::SIZE].copy_from_slice(&context::encode(state, CONTEXT_ALL).map_err(fail)?);
    if record.code == EXCEPTION_SINGLE_STEP {
        bytes[0x44..0x48].copy_from_slice(&(state.eflags & !TF).to_le_bytes());
    }
    let legacy = (-(context::SIZE as i32)) as u32;
    let (all_len, offset, length) = if xstate.is_empty() {
        // Wine's no-XSTATE sentinel excludes CONTEXT_EX's alignment padding.
        (context::SIZE as u32 + 24, 0, 25)
    } else {
        bytes[FRAME_SIZE..].copy_from_slice(xstate);
        bytes[0x30..0x34].copy_from_slice(&(CONTEXT_ALL | CONTEXT_XSTATE).to_le_bytes());
        (size, (FRAME_SIZE - CONTEXT_EX) as u32, xstate.len() as u32)
    };
    let ex = [
        legacy,
        all_len,
        legacy,
        context::SIZE as u32,
        offset,
        length,
    ];
    bytes[CONTEXT_EX..CONTEXT_EX + 24].copy_from_slice(ex.map(u32::to_le_bytes).as_flattened());
    let rec = &mut bytes[EXCEPTION_RECORD..MACHINE_FRAME];
    rec[..4].copy_from_slice(&record.code.to_le_bytes());
    rec[4..8].copy_from_slice(&record.flags.to_le_bytes());
    rec[8..16].copy_from_slice(&record.nested.to_le_bytes());
    rec[16..24].copy_from_slice(&record.address.to_le_bytes());
    rec[24..28].copy_from_slice(&(record.information.len() as u32).to_le_bytes());
    for (i, value) in record.information.iter().enumerate() {
        let at = 32 + i * 8;
        rec[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    // Wine fills only RIP and RSP in the machine frame.
    let machine = &mut bytes[MACHINE_FRAME..FRAME_SIZE];
    machine[..8].copy_from_slice(&state.rip.to_le_bytes());
    machine[24..32].copy_from_slice(&original_rsp.to_le_bytes());
    Ok(Frame {
        rsp,
        rip: dispatcher,
        eflags: state.eflags & !(TF | 0x400 | 0x40000),
        bytes,
        captured_x87: state.x87.clone(),
    })
}

/// Wine 11 ntdll/unixlib.h, unix_unwind_builtin_dll. Both pointers are guest
/// addresses. The Unix callback handles frames in the builtin ELF library.
pub struct UnwindBuiltinDll {
    pub unwind_type: u32,
    pub dispatch: u64,
    pub context: u64,
}

impl UnwindBuiltinDll {
    pub const UNIX_CALL: u32 = 1;

    pub fn encode(&self) -> [u8; 24] {
        let mut params = [0; 24];
        params[..4].copy_from_slice(&self.unwind_type.to_le_bytes());
        params[8..16].copy_from_slice(&self.dispatch.to_le_bytes());
        params[16..24].copy_from_slice(&self.context.to_le_bytes());
        params
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOP: u64 = 0x4_0000_0000;
    const STACK: Stack = Stack {
        bottom: TOP - 0x10000,
        limit: TOP - 0x1000,
        top: TOP,
    };
    const DISPATCHER: u64 = 0x1_8000_1000;
    const RECORD: Record<'static> = Record {
        code: 0xc000_0005,
        flags: 1,
        nested: 0x2_0000_1000,
        address: 0x3_0000_2000,
        information: &[1, 0x4_0000_4000],
    };

    fn state() -> State {
        let mut s = State {
            rip: RECORD.address,
            eflags: 0x40702,
            ..State::default()
        };
        s.regs[RSP] = TOP - 13;
        s
    }

    fn read(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    // spec: NT-PROC-2, NT-SYS-7
    #[test]
    fn wine_layout_keeps_interrupted_control_state_and_red_zone() {
        let s = state();
        for (abi, red) in [(GuestAbi::MsX64, 0), (GuestAbi::SysV64, 128)] {
            let f = dispatch(&s, abi, DISPATCHER, RECORD, &[], STACK, |_| unreachable!()).unwrap();
            assert_eq!(f.rsp, (s.regs[RSP] - red - 0x5c0) & !63);
            assert_eq!((f.rip, f.eflags), (DISPATCHER, 0x202));
            assert_eq!(f.bytes.len(), 0x5c0);
            for at in [0x98, 0x5a8] {
                assert_eq!(read(&f.bytes, at), s.regs[RSP]);
            }
            for at in [0xf8, 0x590] {
                assert_eq!(read(&f.bytes, at), s.rip);
            }
            assert_eq!(read(&f.bytes, 0x4d0), 0x0000_04e8_ffff_fb30);
            assert_eq!(read(&f.bytes, 0x4d8), 0x0000_04d0_ffff_fb30);
            assert_eq!(read(&f.bytes, 0x4e0), 25 << 32);
            assert_eq!(read(&f.bytes, 0x4f0), 0x1_c000_0005);
            assert_eq!(read(&f.bytes, 0x4f8), RECORD.nested);
            assert_eq!(read(&f.bytes, 0x500), RECORD.address);
            assert_eq!(read(&f.bytes, 0x508), 2);
            assert_eq!(read(&f.bytes, 0x510), 1);
            assert_eq!(read(&f.bytes, 0x518), RECORD.information[1]);
            let mut resumed = State::default();
            assert_eq!(
                context::decode(f.rsp, &f.bytes, Some(&f.captured_x87), &mut resumed),
                Ok(None)
            );
            assert_eq!(resumed, s);
        }
    }

    // spec: NT-PROC-2, WINE-THR-5
    #[test]
    fn single_step_frame_clears_only_tf_in_saved_flags_and_carries_debug_state() {
        let mut s = state();
        s.segments = [0x2b, 0x2b, 0x63, 0];
        s.debug = [0x2_0000_1000, 0, 0, 0, 0x4000, 0x401];
        s.x87.regs[0] = adv_cpu::X87Register::from_parts(0x1234, 0xffff);
        s.x87.set_physical_tag(0, 0);
        let step = Record {
            code: EXCEPTION_SINGLE_STEP,
            ..RECORD
        };
        let f = dispatch(
            &s,
            GuestAbi::MsX64,
            DISPATCHER,
            step,
            &[],
            STACK,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(f.eflags, 0x202);
        assert_eq!(&f.bytes[0x30..0x34], &CONTEXT_ALL.to_le_bytes());
        assert_eq!(&f.bytes[0x44..0x48], &(s.eflags & !TF).to_le_bytes());
        assert_eq!(read(&f.bytes, 0x48), s.debug[0]);
        let mut resumed = State::default();
        context::decode(f.rsp, &f.bytes, Some(&f.captured_x87), &mut resumed).unwrap();
        s.eflags &= !TF;
        assert_eq!(resumed, s);
    }

    // spec: NT-PROC-2
    #[test]
    fn xstate_offsets_are_relative_to_context_ex_and_validated_before_resume() {
        let s = state();
        let mut extension = [0; 320];
        extension[0] = 4; // AVX
        extension[64..].fill(0x4a);
        let mut f = dispatch(
            &s,
            GuestAbi::SysV64,
            DISPATCHER,
            RECORD,
            &extension,
            STACK,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(f.rsp, (s.regs[RSP] - 128 - 0x5c0 - 320) & !63);
        assert_eq!(read(&f.bytes, 0x4e0), 320 << 32 | 0xf0);
        assert_eq!(&f.bytes[0x5c0..], &extension);
        let mut resumed = State::default();
        assert_eq!(
            context::decode(f.rsp, &f.bytes, Some(&f.captured_x87), &mut resumed),
            Ok(Some(extension.as_slice()))
        );
        assert_eq!(resumed, s);
        f.bytes[0x4e0] = 0;
        let mut target = State::default();
        assert_eq!(
            context::decode(f.rsp, &f.bytes, Some(&f.captured_x87), &mut target),
            Err(INVALID_PARAMETER)
        );
        assert_eq!(target, State::default());
    }

    #[test]
    fn grow_only_usable_pages_and_stop_at_the_permanent_guard() {
        let mut s = state();
        s.regs[RSP] = STACK.limit + 8;
        let mut growth = None;
        dispatch(
            &s,
            GuestAbi::MsX64,
            DISPATCHER,
            RECORD,
            &[],
            STACK,
            |range| {
                growth = Some(range);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(growth, Some(STACK.limit - 4096..STACK.limit));
        for rsp in [STACK.bottom + 0x5c0, 1] {
            s.regs[RSP] = rsp;
            let error = dispatch(
                &s,
                GuestAbi::SysV64,
                DISPATCHER,
                RECORD,
                &[],
                STACK,
                |_| unreachable!(),
            )
            .unwrap_err();
            assert_eq!(
                error,
                Failure {
                    status: STACK_OVERFLOW,
                    exception: RECORD.code
                }
            );
        }
    }

    #[test]
    fn unwind_descriptor_uses_native_width_guest_addresses() {
        let request = UnwindBuiltinDll {
            unwind_type: 2,
            dispatch: TOP,
            context: TOP - 0x600,
        };
        let params = request.encode();
        assert_eq!(read(&params, 0), 2);
        assert_eq!(read(&params, 8), request.dispatch);
        assert_eq!(read(&params, 16), request.context);
    }
}
