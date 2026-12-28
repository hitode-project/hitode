//! CPU exceptions, delivered as Wine's i386 signal handler delivers them:
//! the exception record and CONTEXT go on the thread's stack, and the thread
//! resumes in ntdll.dll's `KiUserExceptionDispatcher`, which searches the
//! vectored and frame handlers.

mod mapping;

use adv_cpu::backend::{ArchitecturalState, GuestExt};
use adv_machine::exception::{Checkpoint, Exception};
use adv_machine::{Env, Outcome};

use crate::context;

pub const WINE_STUB: u32 = 0x8000_0100;

/// One session's Wine stubs, shared by its processes and read by the debugger.
#[derive(Default)]
pub struct StubGaps {
    pub called: std::collections::BTreeSet<String>,
    pub last: Option<String>,
    pub failure: Option<String>,
}

fn stub(env: &mut Env<'_>, module: &str, function: &str, terminal: bool) {
    let Some(gaps) = env
        .ext
        .try_get::<std::rc::Rc<std::cell::RefCell<StubGaps>>>()
    else {
        return;
    };
    let name = format!("{}!{function}", module.to_ascii_lowercase());
    let mut gaps = gaps.borrow_mut();
    gaps.called.insert(name.clone());
    gaps.last = Some(name.clone());
    if terminal {
        gaps.failure = Some(name);
    }
}

/// Stub parameters are untrusted guest string pointers.
fn stub_name(cpu: &dyn adv_cpu::backend::Guest, address: u32) -> Option<String> {
    let mut bytes = Vec::new();
    for offset in 0..160 {
        let mut byte = [0];
        cpu.read(address.checked_add(offset)?, &mut byte).ok()?;
        if byte[0] == 0 {
            return String::from_utf8(bytes).ok();
        }
        if !byte[0].is_ascii_graphic() || matches!(byte[0], b'/' | b'\\' | b'!') {
            return None;
        }
        bytes.push(byte[0]);
    }
    None
}

/// Bounded counts of guest exceptions dispatched on this machine (`code -> (count, last_pc)`).
#[derive(Clone, Debug, Default)]
pub struct ExceptionCounts {
    pub entries: std::collections::BTreeMap<u32, (u64, u32)>,
}

/// Last unsupported NT, Unix or driver operation on this machine, recorded only
/// when returning `Outcome::Fail` so reports can classify it without host text.
#[derive(Clone, Debug)]
pub struct LastUnsupported {
    pub subsystem: &'static str,
    pub op: String,
    pub code: Option<String>,
}

/// Why exception dispatch failed before reaching the guest's handler.
#[derive(Clone, Copy, Debug)]
pub struct DispatchFailure {
    pub tag: &'static str,
}

#[derive(Clone)]
pub struct Record {
    pub code: u32,
    pub flags: u32,
    /// A nested EXCEPTION_RECORD, for an exception raised during dispatch.
    pub nested: u32,
    pub address: u32,
    pub count: usize,
    pub information: [u32; 15],
}

// Keep the original registers for reporting only if Wine reaches AeDebug.
// The dispatcher's CONTEXT lives on the faulting thread's stack until then.
#[derive(Default)]
struct DispatchFrames(std::collections::HashMap<u32, (u32, Record)>);

/// Wine attempted to start its automatic debugger for this process.
pub struct Postmortem;

pub(crate) fn postmortem(env: &mut Env<'_>) {
    env.ext.insert(Postmortem);
    let Some((stack, record)) = env
        .ext
        .get_or_default::<DispatchFrames>()
        .0
        .remove(&env.context)
    else {
        return;
    };
    let mut bytes = [0; context::SIZE];
    if let Ok(mut checkpoint) = env.checkpoint()
        && env.cpu.read(stack + CONTEXT, &mut bytes).is_ok()
        && context::decode(&bytes, &mut checkpoint.state).is_ok()
    {
        env.ext.insert(checkpoint);
    }
    env.ext.insert(record);
}

/// Where ntdll.dll takes exceptions and user APCs.
#[derive(Clone, Copy)]
pub struct Dispatchers {
    pub exception: u32,
    pub apc: u32,
}

/// `struct exc_stack_layout`: the arguments, the record, the CONTEXT and its
/// CONTEXT_EX, 64-byte aligned.
const RECORD: u32 = 0x08;
const CONTEXT: u32 = 0x58;
const LAYOUT_SIZE: u32 = 0x340;
/// Single step, direction and alignment check are clear in the dispatcher.
const DISPATCH_CLEARED_FLAGS: u32 = 0x100 | 0x400 | 0x4_0000;

/// The machine's exception handler for NT processes.
pub fn deliver(env: &mut Env<'_>, event: Exception, mut checkpoint: Checkpoint) -> Outcome {
    if matches!(event, Exception::Trap { vector: 41, .. }) {
        return fastfail(env, checkpoint);
    }
    if matches!(event, Exception::Trap { vector: 45, .. })
        && matches!(checkpoint.state.regs[0], 1 | 3 | 4 | 5)
    {
        checkpoint.state.eip += 1;
        return Outcome::ResumeExecution(checkpoint);
    }
    // Wine's i386 KiUserExceptionDispatcher places an unreachable `int3`
    // immediately after `call RtlDispatchException` (offset +13). Native
    // Windows calls `NtContinue(context, FALSE)` when an inline hook of that
    // call returns TRUE (`al != 0`).
    if let Exception::Trap { vector: 3, pc } = event
        && let Some(&Dispatchers {
            exception: dispatcher,
            ..
        }) = env.ext.try_get::<Dispatchers>()
        && pc.wrapping_sub(1) == dispatcher.wrapping_add(13)
        && checkpoint.state.regs[0] & 0xff != 0
        && let Ok(ctx_ptr) = env.cpu.read_u32(checkpoint.state.regs[4].wrapping_add(4))
    {
        return resume(env, &[ctx_ptr, 0]);
    }
    if let Exception::Fault(ref fault) = event
        && let adv_cpu::backend::FaultKind::Write(address) = fault.kind
        && crate::memory::write_watch_fault(env, address)
    {
        return Outcome::ResumeExecution(checkpoint);
    }
    if let Exception::Fault(ref fault) = event
        && let adv_cpu::backend::FaultKind::Read(address) = fault.kind
        && crate::hotpatch::hides(env, address)
    {
        return crate::hotpatch::read(env, checkpoint, address);
    }
    let guard_fault = match event {
        Exception::Fault(ref fault) => match fault.kind {
            adv_cpu::backend::FaultKind::Read(address)
            | adv_cpu::backend::FaultKind::Write(address)
            | adv_cpu::backend::FaultKind::Fetch(address) => {
                crate::memory::guard_page_fault(env, address)
            }
            _ => false,
        },
        _ => false,
    };
    let mut record = match mapping::map(env.cpu, &event, &checkpoint.state) {
        Ok(record) => record,
        Err(reason) => return Outcome::Fail(reason),
    };
    if guard_fault {
        record.code = 0x8000_0001; // STATUS_GUARD_PAGE_VIOLATION
    }
    if (record.code == 0xc000_0005 || record.code == 0x8000_0001)
        && record.information[0] == 8
        && env
            .ext
            .get_or_default::<crate::memory::Memory>()
            .execute_readable
    {
        record.information[0] = 0;
    }
    mapping::normalize_context(&record, &mut checkpoint.state);
    if record.code == 0x8000_0004 {
        // An execution breakpoint is a fault: RF lets its instruction run.
        let [.., dr6, dr7] = env.cpu.debug_registers();
        if (0..4).any(|slot| dr6 >> slot & 1 != 0 && dr7 >> (16 + 4 * slot) & 3 == 0) {
            checkpoint.state.eflags |= 1 << 16;
        }
    }
    enter_dispatcher(env, checkpoint, &record, &[])
}

const STATUS_STACK_BUFFER_OVERRUN: u32 = 0xc000_0409;

/// `__fastfail` (`int 0x29`) bypasses user handlers and ends the process.
fn fastfail(env: &mut Env<'_>, checkpoint: Checkpoint) -> Outcome {
    env.ext.insert(Record {
        code: STATUS_STACK_BUFFER_OVERRUN,
        flags: 1,
        nested: 0,
        address: checkpoint.state.eip,
        count: 0,
        information: [0; 15],
    });
    env.ext.insert(checkpoint);
    if env.ext.try_get::<crate::server::Link>().is_some() {
        let _ = crate::process::terminate(env, &[0, STATUS_STACK_BUFFER_OVERRUN]);
        return crate::process::terminate(
            env,
            &[crate::memory::CURRENT_PROCESS, STATUS_STACK_BUFFER_OVERRUN],
        );
    }
    Outcome::ExitProcess(STATUS_STACK_BUFFER_OVERRUN)
}

/// Resumes the thread in the dispatcher with `record` and the CONTEXT of
/// `checkpoint` on its stack.
fn enter_dispatcher(
    env: &mut Env<'_>,
    mut checkpoint: Checkpoint,
    record: &Record,
    tail: &[u8],
) -> Outcome {
    {
        let counts = env.ext.get_or_default::<ExceptionCounts>();
        if let Some((count, last_pc)) = counts.entries.get_mut(&record.code) {
            *count = count.saturating_add(1);
            *last_pc = record.address;
        } else if counts.entries.len() < 32 {
            counts.entries.insert(record.code, (1, record.address));
        }
    }
    let Some(&Dispatchers {
        exception: dispatcher,
        ..
    }) = env.ext.try_get::<Dispatchers>()
    else {
        env.ext.insert(record.clone());
        env.ext.insert(checkpoint);
        env.ext.insert(DispatchFailure {
            tag: "no_exception_dispatcher",
        });
        return Outcome::Fail("no exception dispatcher".into());
    };

    let sp = checkpoint.state.regs[4];
    let Some(stack) = sp
        .checked_sub(LAYOUT_SIZE + tail.len() as u32)
        .map(|sp| sp & !63)
    else {
        env.ext.insert(record.clone());
        env.ext.insert(checkpoint);
        env.ext.insert(DispatchFailure {
            tag: "invalid_stack_pointer",
        });
        return Outcome::Fail(format!(
            "exception {:#010x}: invalid stack pointer {sp:#010x}",
            record.code
        ));
    };
    // NT-SYS-6: Like Wine's last stack page, this guard cannot grow.
    // Do not dispatch another exception on the same exhausted stack.
    let thread = &env.sys.contexts[env.context as usize];
    if (thread.stack_lo - adv_machine::layout::PAGE..=thread.stack_hi).contains(&sp)
        && stack < thread.stack_lo
    {
        env.ext.insert(Record {
            code: crate::status::STACK_OVERFLOW,
            flags: 0,
            nested: 0,
            address: record.address,
            count: 0,
            information: [0; 15],
        });
        env.ext.insert(checkpoint);
        env.ext.insert(DispatchFailure {
            tag: "stack_overflow_during_dispatch",
        });
        return Outcome::Fail(format!(
            "exception stack overflow while delivering {:#010x} at {:#010x}, parameters {:x?}",
            record.code,
            record.address,
            &record.information[..record.count]
        ));
    }
    let mut frame = vec![0u8; LAYOUT_SIZE as usize + tail.len()];
    let mut put = |offset: u32, value: u32| {
        let offset = offset as usize;
        frame[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    put(0, stack + RECORD);
    put(4, stack + CONTEXT);
    put(RECORD, record.code);
    put(RECORD + 4, record.flags);
    put(RECORD + 8, record.nested);
    put(RECORD + 0xc, record.address);
    put(RECORD + 0x10, record.count as u32);
    for (index, value) in record.information[..record.count].iter().enumerate() {
        put(RECORD + 0x14 + 4 * index as u32, *value);
    }
    put_context(env, &mut frame, CONTEXT as usize, &checkpoint.state);
    frame[LAYOUT_SIZE as usize..].copy_from_slice(tail);
    if let Err(error) = env.cpu.write(stack, &frame) {
        let message = format!(
            "exception {:#010x} at {:#010x}, parameters {:x?}, registers {:x?}: could not write frame: {error}",
            record.code,
            record.address,
            &record.information[..record.count],
            checkpoint.state.regs
        );
        env.ext.insert(record.clone());
        env.ext.insert(checkpoint);
        env.ext.insert(DispatchFailure {
            tag: "unwritable_exception_frame",
        });
        return Outcome::Fail(message);
    }
    debug_assert_eq!(env.cpu.read_u32(stack).ok(), Some(stack + RECORD));

    env.ext
        .get_or_default::<DispatchFrames>()
        .0
        .insert(env.context, (stack, record.clone()));
    let state = &mut checkpoint.state;
    state.regs[4] = stack;
    state.eip = dispatcher;
    state.eflags &= !DISPATCH_CLEARED_FLAGS;
    Outcome::ResumeExecution(checkpoint)
}

/// Writes `state` as a CONTEXT at `offset` of `frame`, followed by its
/// CONTEXT_EX without extended state, as Wine's `context_init_xstate`.
pub fn put_context(env: &mut Env<'_>, frame: &mut [u8], offset: usize, state: &ArchitecturalState) {
    frame[offset..offset + context::SIZE].copy_from_slice(&context::encode(state));
    context::load_debug(env, env.context, &mut frame[offset..offset + context::SIZE]);
    let size = context::SIZE as u32;
    let extension = offset + context::SIZE;
    for (field, value) in [
        (0, size.wrapping_neg()),
        (4, size + 24),
        (8, size.wrapping_neg()),
        (12, size),
        (20, 25),
    ] {
        frame[extension + field..extension + field + 4].copy_from_slice(&value.to_le_bytes());
    }
}

/// NtContinue(*context, alertable): resumes the thread with the given
/// CONTEXT, after an APC that is due when alertable.
pub fn resume(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[context, alertable] = args else {
        unreachable!()
    };
    let mut bytes = [0u8; context::SIZE];
    if env.cpu.read(context, &mut bytes).is_err() {
        return Outcome::Return(crate::status::ACCESS_VIOLATION);
    }
    let mut state = match env.checkpoint() {
        Ok(checkpoint) => checkpoint.state,
        Err(error) => return Outcome::Fail(format!("NtContinue: {error}")),
    };
    if let Err(error) = context::decode(&bytes, &mut state) {
        return Outcome::Fail(format!("NtContinue: {error}"));
    }
    if let Some(frames) = env.ext.try_get_mut::<DispatchFrames>() {
        frames.0.remove(&env.context);
    }
    context::save_debug(env, env.context, &bytes);
    if alertable as u8 != 0 {
        return crate::sync::continue_alertable(env, state);
    }
    resume_with(env, state)
}

/// Resumes the thread with `state`.
pub fn resume_with(env: &mut Env<'_>, state: Box<ArchitecturalState>) -> Outcome {
    match env.checkpoint() {
        Ok(mut checkpoint) => {
            checkpoint.state = state;
            Outcome::ResumeExecution(checkpoint)
        }
        Err(error) => Outcome::Fail(format!("NtContinue: {error}")),
    }
}

const MAXIMUM_PARAMETERS: usize = 15;

/// NtRaiseException(*record, *context, first_chance)
pub fn raise(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[record, context, first_chance] = args else {
        unreachable!()
    };
    let mut bytes = [0u8; 0x50];
    let mut image = [0u8; context::SIZE];
    if env.cpu.read(record, &mut bytes).is_err() || env.cpu.read(context, &mut image).is_err() {
        return Outcome::Return(crate::status::ACCESS_VIOLATION);
    }
    let word = |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let count = (word(0x10) as usize).min(MAXIMUM_PARAMETERS);
    let mut information = [0; MAXIMUM_PARAMETERS];
    for (index, value) in information[..count].iter_mut().enumerate() {
        *value = word(0x14 + 4 * index);
    }
    let raised = Record {
        code: word(0),
        flags: word(4),
        nested: word(8),
        address: word(0xc),
        count,
        information,
    };
    if raised.code == WINE_STUB
        && count == 2
        && let (Some(module), Some(function)) = (
            stub_name(env.cpu, information[0]),
            stub_name(env.cpu, information[1]),
        )
    {
        stub(env, &module, &function, first_chance == 0);
    }
    let mut checkpoint = match env.checkpoint() {
        Ok(checkpoint) => checkpoint,
        Err(error) => return Outcome::Fail(format!("NtRaiseException: {error}")),
    };
    if let Err(error) = context::decode(&image, &mut checkpoint.state) {
        return Outcome::Fail(format!("NtRaiseException: {error}"));
    }
    if first_chance == 0 {
        // Retain the terminal record for reports; no ordinary exception is captured.
        let message = format!(
            "unhandled exception {:#010x} at {:#010x}, parameters {:x?}",
            raised.code,
            raised.address,
            &raised.information[..count]
        );
        let code = raised.code;
        env.ext.insert(raised);
        env.ext.insert(checkpoint);
        if crate::hotpatch::respawn(env) {
            // Its copy runs instead (WINE-SRC-6): the process ends as if
            // the unhandled exception filter had ended it.
            return Outcome::host_request(move |env| {
                let _ = crate::process::terminate(env, &[0, code]);
                crate::process::terminate(env, &[crate::memory::CURRENT_PROCESS, code])
            });
        }
        return Outcome::Fail(message);
    }
    context::save_debug(env, env.context, &image);
    enter_dispatcher(env, checkpoint, &raised, &[])
}

/// NtContinueEx(*context, argument_or_alertable)
pub fn resume_ex(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let alertable = if args[1] > 0xff {
        match crate::object::read_u32(env, args[1] + 4) {
            Ok(flags) => flags & 1,
            Err(code) => return Outcome::Return(code),
        }
    } else {
        u32::from(args[1] != 0)
    };
    resume(env, &[args[0], alertable])
}

/// Wine's generated syscall stubs raise EXCEPTION_WINE_STUB.
pub fn syscall_stub(env: &mut Env<'_>, _: &[u32]) -> Outcome {
    let number = env.cpu.reg(adv_cpu::backend::Reg::Eax) as usize;
    let name = crate::syscalls::SYSCALLS[number].0;
    let mut checkpoint = match env.checkpoint() {
        Ok(checkpoint) => checkpoint,
        Err(error) => return Outcome::Fail(format!("stub context: {error}")),
    };
    checkpoint.state.eip = match crate::object::read_u32(env, checkpoint.state.regs[4]) {
        Ok(address) => address,
        Err(code) => return Outcome::Return(code),
    };
    checkpoint.state.regs[4] += 4;
    stub(env, "ntdll", name, false);
    let tail = format!("ntdll\0{name}\0").into_bytes();
    let stack = (checkpoint.state.regs[4] - LAYOUT_SIZE - tail.len() as u32) & !63;
    let mut information = [0; 15];
    information[0] = stack + LAYOUT_SIZE;
    information[1] = stack + LAYOUT_SIZE + 6;
    let record = Record {
        code: WINE_STUB,
        flags: 1,
        nested: 0,
        address: checkpoint.state.eip,
        count: 2,
        information,
    };
    enter_dispatcher(env, checkpoint, &record, &tail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::Cpu;
    use adv_machine::{Clock, Machine, layout::PARK_ADDR};

    #[test]
    fn fastfail_trap_bypasses_dispatcher_and_exits_with_stack_buffer_overrun() {
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, true).unwrap(),
            crate::dispatch::Platform,
            Clock::virtual_time(),
        )
        .unwrap();
        let main = machine.spawn("main", PARK_ADDR, &[], 0x1_0000).unwrap();
        let outcome = machine
            .visit_context(Some(main), |env| {
                let checkpoint = env.checkpoint().unwrap();
                deliver(
                    env,
                    Exception::Trap {
                        pc: 0x1000,
                        vector: 41,
                    },
                    checkpoint,
                )
            })
            .unwrap();
        assert!(matches!(outcome, Outcome::ExitProcess(0xc000_0409)));
    }
}
