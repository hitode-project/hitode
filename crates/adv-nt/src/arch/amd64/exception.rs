//! AMD64 KiUserExceptionDispatcher entry, following Wine 11
//! dlls/ntdll/unix/signal_x86_64.c (exc_stack_layout and context_init_xstate).
//! The guest dispatcher performs PE handler lookup and unwinding.

use crate::context::amd64::{self as context, CONTEXT_ALL, CONTEXT_XSTATE, RSP, State};
use crate::status::{INVALID_PARAMETER, STACK_OVERFLOW, Status};
use crate::{
    process::amd64::{Continuation, Thread64},
    status::ACCESS_VIOLATION,
};
use adv_cpu::GuestVa;
use adv_machine::amd64::{Amd64State, Fault, Machine64, MemoryError, PAGE, Stop64};
use std::ops::Range;

const EXCEPTION_SINGLE_STEP: u32 = 0x8000_0004;
const TF: u32 = 0x100;
pub const CONTEXT_EX: usize = context::SIZE;
pub const EXCEPTION_RECORD: usize = 0x4f0;
pub const MACHINE_FRAME: usize = 0x590;
pub const FRAME_SIZE: usize = 0x5c0;

pub use adv_cpu::GuestAbi;

fn red_zone(abi: GuestAbi) -> u64 {
    match abi {
        GuestAbi::MsX64 => 0,
        GuestAbi::SysV64 => 128,
    }
}

pub struct Record<'a> {
    pub code: u32,
    pub flags: u32,
    pub nested: u64,
    pub address: u64,
    pub information: &'a [u64],
}

/// Exception and dispatch context retained after Wine requests AeDebug.
#[derive(Clone, Debug)]
pub struct PostmortemRecord {
    pub code: u32,
    pub flags: u32,
    pub nested: u64,
    pub address: u64,
    pub information: Vec<u64>,
    pub context: Option<State>,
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
        .checked_sub(red_zone(abi) + u64::from(size))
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

impl Thread64 {
    pub(crate) fn postmortem(
        &self,
        mem: &adv_machine::amd64::SparseMemory,
    ) -> Option<PostmortemRecord> {
        let frame = self.frames.last()?;
        let mut bytes = vec![0; FRAME_SIZE + self.xstate.len()];
        mem.read(frame.context, &mut bytes).ok()?;
        let mut state = State::default();
        let context = context::decode(frame.context, &bytes, Some(&frame.x87), &mut state)
            .ok()
            .map(|_| state);
        let rec = &bytes[EXCEPTION_RECORD..MACHINE_FRAME];
        let word = |at| u32::from_le_bytes(rec[at..at + 4].try_into().unwrap());
        let pointer = |at| u64::from_le_bytes(rec[at..at + 8].try_into().unwrap());
        Some(PostmortemRecord {
            code: word(0),
            flags: word(4),
            nested: pointer(8),
            address: pointer(16),
            information: (0..word(24).min(15) as usize)
                .map(|i| pointer(32 + 8 * i))
                .collect(),
            context,
        })
    }

    pub(crate) fn capture(&self, cpu: &Amd64State) -> State {
        let mut x87 = self.x87.clone();
        x87.regs = cpu.x87_regs;
        x87.control = cpu.x87_control;
        x87.status = cpu.x87_status;
        x87.tag = cpu.x87_tag;
        x87.opcode = cpu.x87_fop;
        State {
            regs: cpu.regs,
            rip: cpu.rip,
            eflags: cpu.rflags as u32,
            cs: cpu.cs,
            ss: cpu.ss,
            segments: [cpu.ds, cpu.es, cpu.fs, cpu.gs],
            debug: self.debug,
            x87,
            xmm: cpu.xmm,
            mxcsr: cpu.mxcsr,
        }
    }

    /// Consume CPU faults and guest breakpoints. Host calls, budget exits and
    /// unsupported instructions stay visible to the execution owner.
    pub fn deliver<C>(
        &mut self,
        machine: &mut Machine64<C>,
        dispatcher: GuestVa,
        stop: Stop64,
    ) -> Result<bool, Failure> {
        let mut info = [0; 2];
        let mut count = 0;
        let code = match stop {
            Stop64::Breakpoint => 0x8000_0003,
            Stop64::Backend(adv_cpu::amd64::Exit64::Fault(adv_cpu::amd64::Fault64 {
                kind: adv_cpu::amd64::FaultKind64::SingleStep,
                ..
            })) => EXCEPTION_SINGLE_STEP,
            Stop64::Fault(Fault::IntegerOverflow) => 0xc000_0095,
            Stop64::Fault(Fault::DivideError) => 0xc000_0094,
            Stop64::Fault(Fault::InvalidEncoding) => 0xc000_001d,
            Stop64::Fault(Fault::SimdException) => 0xc000_02b4,
            Stop64::Fault(
                Fault::GeneralProtection | Fault::MisalignedSimd(_) | Fault::NonCanonicalTarget(_),
            ) => {
                info = [0, u64::MAX];
                count = 2;
                ACCESS_VIOLATION
            }
            Stop64::Fault(fault @ (Fault::Fetch(e) | Fault::Read(e) | Fault::Write(e))) => {
                let address = match e {
                    MemoryError::PermissionDenied { address, .. }
                    | MemoryError::Unmapped(address)
                    | MemoryError::NonCanonical(address) => address,
                    _ => return Ok(false),
                };
                info = [
                    match fault {
                        Fault::Write(_) => 1,
                        Fault::Fetch(_) => 8,
                        _ => 0,
                    },
                    address,
                ];
                count = 2;
                let fail = |status| Failure {
                    status,
                    exception: 0x8000_0001,
                };
                let page = GuestVa(address & !(PAGE - 1));
                if page >= self.stack.bottom
                    && page.0 == self.stack.limit.0 - PAGE
                    && machine.vm.is_guard(page)
                {
                    self.grow(&mut machine.vm, page).map_err(fail)?;
                    return Ok(true);
                }
                if machine
                    .vm
                    .take_guard(GuestVa(address))
                    .map_err(|_| fail(ACCESS_VIOLATION))?
                {
                    0x8000_0001
                } else {
                    ACCESS_VIOLATION
                }
            }
            _ => return Ok(false),
        };
        // Wine protects user pointers in Unix libraries with _setjmp. An
        // access violation returns there after ordinary stack growth failed.
        if code == ACCESS_VIOLATION && machine.abi == GuestAbi::SysV64 && self.unix_jump != 0 {
            let mut buf = [0; 64];
            machine
                .vm
                .memory
                .read(std::mem::take(&mut self.unix_jump), &mut buf)
                .map_err(|_| Failure {
                    status: ACCESS_VIOLATION,
                    exception: code,
                })?;
            for (i, bytes) in [3, 5, 12, 13, 14, 15, RSP]
                .into_iter()
                .zip(buf.as_chunks::<8>().0)
            {
                machine.state.regs[i] = u64::from_le_bytes(*bytes);
            }
            machine.state.rip = u64::from_le_bytes(buf[56..].try_into().unwrap());
            machine.state.regs[0] = 1;
            return Ok(true);
        }
        let state = self.capture(&machine.state);
        let record = Record {
            code,
            flags: 0,
            nested: 0,
            address: state.rip,
            information: &info[..count],
        };
        self.raise(machine, dispatcher, record)
    }

    pub(crate) fn raise<C>(
        &mut self,
        machine: &mut Machine64<C>,
        dispatcher: GuestVa,
        record: Record<'_>,
    ) -> Result<bool, Failure> {
        let code = record.code;
        let state = self.capture(&machine.state);
        let stack = Stack {
            bottom: self.stack.bottom.0,
            limit: self.stack.limit.0,
            top: self.stack.top.0,
        };
        let xstate = self.xstate.clone();
        let mut frame = dispatch(
            &state,
            machine.abi,
            dispatcher.0,
            record,
            &xstate,
            stack,
            |range| self.grow(&mut machine.vm, GuestVa(range.start)),
        )?;
        // FXSAVE64 uses the complete 64-bit instruction and data pointers.
        frame.bytes[0x108..0x110].copy_from_slice(&machine.state.x87_fip.to_le_bytes());
        frame.bytes[0x110..0x118].copy_from_slice(&machine.state.x87_fdp.to_le_bytes());
        machine
            .vm
            .memory
            .write(frame.rsp, &frame.bytes)
            .map_err(|_| Failure {
                status: ACCESS_VIOLATION,
                exception: code,
            })?;
        self.frames.push(Continuation {
            context: frame.rsp,
            abi: machine.abi,
            x87: frame.captured_x87,
        });
        machine.abi = GuestAbi::MsX64;
        machine.state.regs[RSP] = frame.rsp;
        machine.state.rip = frame.rip;
        machine.state.rflags = u64::from(frame.eflags);
        Ok(true)
    }

    /// NtContinue reads the edited guest CONTEXT, including any requested
    /// extension, and publishes only a fully validated candidate.
    pub fn nt_continue<C>(
        &mut self,
        machine: &mut Machine64<C>,
        address: GuestVa,
    ) -> Result<(), Status> {
        self.set_context(machine, address, None)
    }

    pub(crate) fn set_context<C>(
        &mut self,
        machine: &mut Machine64<C>,
        address: GuestVa,
        initial: Option<GuestVa>,
    ) -> Result<(), Status> {
        let mut bytes = vec![0; context::SIZE];
        let read = |bytes: &mut [u8]| {
            machine
                .vm
                .memory
                .read(address.0, bytes)
                .map_err(|_| ACCESS_VIOLATION)
        };
        read(&mut bytes)?;
        let flags = u32::from_le_bytes(bytes[0x30..0x34].try_into().unwrap());
        if flags & CONTEXT_XSTATE == CONTEXT_XSTATE {
            bytes.resize(CONTEXT_EX + 32, 0);
            read(&mut bytes)?;
            let len = u32::from_le_bytes(bytes[CONTEXT_EX + 4..CONTEXT_EX + 8].try_into().unwrap())
                as usize;
            if !(CONTEXT_EX + 32..=FRAME_SIZE + 2176).contains(&len) {
                return Err(INVALID_PARAMETER);
            }
            bytes.resize(len, 0);
            read(&mut bytes)?;
        }
        let mut next = self.capture(&machine.state);
        let mut startup = [0; context::SIZE];
        if let Some(at) = initial {
            machine
                .vm
                .memory
                .read(at.0, &mut startup)
                .map_err(|_| ACCESS_VIOLATION)?;
            context::decode(at.0, &startup, None, &mut next)?;
        }
        // Dispatch frames grow downwards. Restoring RSP above a frame
        // leaves it and all inner dispatches, even for an edited copy.
        // Returning to the frame itself still runs its Windows dispatcher.
        let unwind = if flags & context::CONTEXT_CONTROL == context::CONTEXT_CONTROL {
            let rsp = u64::from_le_bytes(bytes[0x98..0xa0].try_into().unwrap());
            self.frames.iter().position(|frame| frame.context < rsp)
        } else {
            None
        };
        // A floating-point-only update can use a captured frame's full x87
        // tags without leaving the current dispatcher.
        let saved = if flags & context::CONTEXT_FLOATING_POINT == context::CONTEXT_FLOATING_POINT {
            unwind
                .map(|i| &self.frames[i])
                .or_else(|| self.frames.iter().rfind(|frame| frame.context == address.0))
                .map(|frame| &frame.x87)
        } else {
            None
        };
        let xs = context::decode(address.0, &bytes, saved, &mut next)?;
        if next.segments.iter().any(|&s| s != 0 && s & 3 != 3)
            || next.debug[..4].iter().any(|&a| a >> 47 != 0)
            || next.debug[4..].iter().any(|&v| v > u64::from(u32::MAX))
        {
            return Err(INVALID_PARAMETER);
        }
        if initial.is_some() {
            let mut image = context::encode(&next, CONTEXT_ALL)?;
            let fp = if flags & context::CONTEXT_FLOATING_POINT == context::CONTEXT_FLOATING_POINT {
                &bytes[..]
            } else {
                &startup[..]
            };
            image[0x108..0x118].copy_from_slice(&fp[0x108..0x118]);
            // Wine's signal_start_thread zeros 15 pages below the CONTEXT page;
            // commit down to that boundary if SetThreadContext lowered RSP.
            let rsp = next.regs[RSP];
            if rsp > self.stack.bottom.0 && rsp <= self.stack.top.0 {
                let context = rsp.saturating_sub(context::SIZE as u64) & !15;
                let low = (context & !(PAGE - 1))
                    .saturating_sub(15 * PAGE)
                    .max(self.stack.bottom.0);
                if low < self.stack.limit.0 {
                    self.grow(&mut machine.vm, GuestVa(low))?;
                }
            }
            Self::place_initial_context(
                &mut machine.vm,
                &mut machine.state,
                next.regs[RSP],
                &image,
            )
            .map_err(|_| ACCESS_VIOLATION)?;
        }
        if let Some(xs) = xs {
            self.xstate = xs.to_vec();
        }
        if initial.is_some() {
            return Ok(());
        }
        if let Some(i) = unwind {
            machine.abi = self.frames[i].abi;
            self.frames.truncate(i);
        }
        let cpu = &mut machine.state;
        cpu.regs = next.regs;
        cpu.rip = next.rip;
        cpu.rflags = u64::from(next.eflags);
        [cpu.ds, cpu.es, cpu.fs, cpu.gs] = next.segments;
        cpu.xmm = next.xmm;
        cpu.mxcsr = next.mxcsr;
        cpu.x87_regs = next.x87.regs;
        cpu.x87_tag = next.x87.tag;
        cpu.x87_control = next.x87.control;
        cpu.x87_status = next.x87.status;
        if flags & context::CONTEXT_FLOATING_POINT == context::CONTEXT_FLOATING_POINT {
            cpu.x87_fop = next.x87.opcode;
            cpu.x87_fip = u64::from_le_bytes(bytes[0x108..0x110].try_into().unwrap());
            cpu.x87_fdp = u64::from_le_bytes(bytes[0x110..0x118].try_into().unwrap());
        }
        self.x87 = next.x87;
        self.debug = next.debug;
        Ok(())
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
