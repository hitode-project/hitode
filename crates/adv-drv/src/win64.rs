//! The drivers in an AMD64 process. Its guest runs directly on a [`Machine64`]
//! with [`Services`] and [`Ext`]: handlers execute on [`ServiceEnv`] against
//! [`Vm64`] without any 32-bit [`adv_machine::Machine`].
//!
//! The session owns the threads and the loader. It calls [`install`] once,
//! [`bind_win32u`] when win32u.so is loaded, [`handle`] for every host call,
//! and [`resume`] when a wait that [`Flow::Block`] reported ends. It calls
//! [`preempted`] when it takes the CPU from a thread that did not wait, and
//! [`start_desktop`] where win32u would start explorer.
use std::cmp::Ordering;
use std::collections::HashMap;

use adv_abi::dll64::ModuleImage64;
use adv_cpu::{GuestAbi, GuestMem, GuestVa};
use adv_device::surface::SurfaceMemory;
use adv_machine::amd64::{Amd64State, Machine64, RSP, SparseMemory, Vm64};
use adv_machine::outcome::{Resume, WakeReason};
use adv_machine::sched::Wait;
use adv_machine::{
    CallAbi, CtxId, Ext, ServiceContinuation, ServiceDeferred, ServiceEnv, ServiceOutcome, Services,
};

pub use crate::user::{WindowPlane64, window_planes64};
use crate::{CallFrame, Provider, ServiceHandler};

/// The identifier of every trap [`install`] makes. [`handle`] tells them
/// apart by address.
pub const TRAP: u32 = 0x4452_5600;

/// The win32u.so exports the user driver calls.
const WIN32U: [&str; 9] = [
    "__wine_set_user_driver",
    "NtGdiCreateCompatibleDC",
    "NtGdiDdDDICreateDCFromMemory",
    "NtGdiDeleteObjectApp",
    "NtUserCallHwndParam",
    "NtUserCallTwoParam",
    "NtUserRedrawWindow",
    "window_surface_create",
    "window_surface_release",
];

/// How a function takes its arguments.
pub type Abi = CallAbi;

/// Integer argument registers, and where the stack arguments begin above the
/// return address.
fn abi_places(abi: Abi) -> (&'static [usize], u64) {
    match abi {
        Abi::Unix => (&[7, 6, 2, 1, 8, 9], 0),
        Abi::Windows => (&[1, 2, 8, 9], 32),
    }
}

fn abi_mode(abi: Abi) -> GuestAbi {
    match abi {
        Abi::Unix => GuestAbi::SysV64,
        Abi::Windows => GuestAbi::MsX64,
    }
}

/// A guest call a driver function asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestCall {
    pub target: GuestVa,
    pub abi: Abi,
    pub args: Vec<u64>,
}

struct Trap {
    handler: ServiceHandler,
    abi: Abi,
}

/// A driver call that waits for the guest or for the scheduler.
struct Frame {
    caller: Amd64State,
    /// RSP once the function the driver called has returned, or [`BLOCKED`].
    returned: u64,
    then: ServiceContinuation,
}

/// The [`Frame::returned`] of a call that waits for no function.
const BLOCKED: u64 = 0;

/// The AMD64 process the drivers serve.
#[derive(Default)]
pub(crate) struct Wide {
    pub win32u: HashMap<&'static str, GuestVa>,
    traps: HashMap<u64, Trap>,
    returned: GuestVa,
    frames: HashMap<CtxId, Vec<Frame>>,
}

impl Wide {
    /// The innermost call of `context` that continues at `returned`.
    fn take_frame(&mut self, context: CtxId, returned: u64) -> Option<Frame> {
        let frames = self.frames.get_mut(&context)?;
        let index = frames.iter().rposition(|f| f.returned == returned)?;
        Some(frames.remove(index))
    }

    /// Make traps for `entries`, in order.
    pub fn publish(
        &mut self,
        vm: &mut Vm64,
        abi: Abi,
        entries: &[ServiceHandler],
    ) -> Result<Vec<GuestVa>, String> {
        let base = vm
            .install_thunks(&vec![TRAP; entries.len()])
            .map_err(|e| format!("driver traps: {e:?}"))?;
        Ok(entries
            .iter()
            .enumerate()
            .map(|(index, &handler)| {
                let at = GuestVa(base.0 + 2 * index as u64);
                self.traps.insert(at.0, Trap { handler, abi });
                at
            })
            .collect())
    }
}

/// Publish SysV driver traps as an array of guest function pointers.
pub(crate) fn unix_table(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
    handlers: &[ServiceHandler],
) -> Result<GuestVa, String> {
    let entries = ext.get_mut::<Wide>().publish(vm, Abi::Unix, handlers)?;
    let mut env = ServiceEnv {
        context: 0,
        vm,
        services,
        ext,
        thunk: 0,
    };
    let table = crate::guest::alloc(&mut env, 8 * entries.len() as u32)?;
    for (index, entry) in entries.iter().enumerate() {
        crate::guest::write_pointer(&mut env, table + 8 * index as u64, entry.0)?;
    }
    Ok(GuestVa(table))
}

/// What [`install`] made for the session to publish.
pub struct Drivers {
    /// The driver images, for the drive's `system32`.
    pub user: ModuleImage64,
    pub audio: ModuleImage64,
    /// [`crate::audio64`]'s Unix call table, which the loader binds to the
    /// module [`crate::audio::MODULE`].
    pub audio_table: GuestVa,
    pub media_tables: [(&'static str, GuestVa); 2],
    /// The start address of explorer's desktop thread, a Windows function of
    /// one argument. [`start_desktop`] creates the thread.
    pub desktop_thread: GuestVa,
}

/// [`Drivers::desktop_thread`], for [`crate::user::start_desktop_service`].
pub(crate) struct DesktopThread(pub GuestVa);

/// Install both drivers for the process `machine` runs, with their state in
/// `services` and `ext`, over its surface store and mixer.
pub fn install<C>(
    machine: &mut Machine64<C>,
    services: &mut Services,
    ext: &mut Ext,
    provider: Provider,
) -> Result<Drivers, String> {
    let wide = Wide {
        returned: machine
            .vm
            .install_thunks(&[TRAP])
            .map_err(|e| format!("driver traps: {e:?}"))?,
        ..Default::default()
    };
    ext.insert(provider);
    ext.insert(wide);
    let user = crate::user64::install(&mut machine.vm, services, ext)?;
    let (audio, audio_table) = crate::audio64::install(&mut machine.vm, services, ext)?;
    let desktop_thread = ext.get::<DesktopThread>().0;
    Ok(Drivers {
        user,
        audio,
        audio_table,
        media_tables: crate::media::install64(&mut machine.vm, services, ext)?,
        desktop_thread,
    })
}

/// Take the functions the user driver calls from win32u.so, once it is loaded
/// and before user32 loads the driver.
pub fn bind_win32u(ext: &mut Ext, export: impl Fn(&[u8]) -> Option<GuestVa>) -> Result<(), String> {
    let bound: Result<_, String> = WIN32U
        .into_iter()
        .map(|name| {
            export(name.as_bytes())
                .map(|at| (name, at))
                .ok_or_else(|| format!("win32u.so does not export {name}"))
        })
        .collect();
    ext.get_mut::<Wide>().win32u = bound?;
    Ok(())
}

/// Run `run` directly over the AMD64 guest's own memory as a [`SurfaceMemory`].
pub fn with_pixels<R>(
    vm: &mut Vm64,
    ext: &mut Ext,
    context: CtxId,
    run: impl FnOnce(&mut Ext, CtxId, &mut dyn SurfaceMemory) -> Result<R, String>,
) -> Result<R, String> {
    let mut memory = crate::sparse_surface_memory(&mut vm.memory);
    run(ext, context, &mut memory)
}

/// Note which windows the thread `context` has drawn into, as the session
/// takes the CPU from it although it does not wait. Those frames are then
/// published when that thread waits, and not half drawn when another does
/// (WINE-GFX-7).
pub fn preempted(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
    context: CtxId,
) -> Result<(), String> {
    let mut env = ServiceEnv {
        context,
        vm,
        services,
        ext,
        thunk: 0,
    };
    crate::user::surface::preempted(&mut env)
}

/// Flush dirty Wine window surfaces written by `context` before parking.
pub fn flush_on_wait(
    vm: &mut Vm64,
    services: &mut Services,
    ext: &mut Ext,
    context: CtxId,
) -> Option<ServiceOutcome> {
    let mut env = ServiceEnv {
        context,
        vm,
        services,
        ext,
        thunk: 0,
    };
    crate::user::flush_on_wait_service(&mut env)
}

/// Start the desktop thread in place of explorer (WINE-GFX-5), and end the
/// calling thread's function as `then` says once the desktop is shown. The
/// thread stands in a host call or in ntdll's system call stub, with its
/// return address at RSP. As after [`handle`], the flow is the session's to
/// follow, and the guest calls return through [`handle`].
pub fn start_desktop<C>(
    machine: &mut Machine64<C>,
    services: &mut Services,
    ext: &mut Ext,
    context: CtxId,
    then: ServiceDeferred,
) -> Result<Flow, String> {
    let frame = Frame {
        caller: machine.state.clone(),
        returned: BLOCKED,
        then: Box::new(move |env, _| crate::user::start_desktop_service(env, then)),
    };
    run(
        machine,
        services,
        ext,
        context,
        [0; 8],
        0,
        frame,
        Resume::Returned(0),
    )
}

/// What the session does once a driver call has run.
#[derive(Debug, PartialEq, Eq)]
pub enum Flow {
    /// Run the guest from the machine's state.
    Run,
    /// Keep the thread off the CPU until `wait` ends, then call [`resume`].
    Block {
        wait: Wait,
        allow_time_skip: bool,
    },
    /// Leave the CPU for the host, then call [`resume`].
    HostRequest,
    ExitThread(u32),
    ExitProcess(u32),
}

/// Run the driver function whose trap the guest reached, or continue the one
/// whose guest call returned. None when the trap is another owner's.
pub fn handle<C>(
    machine: &mut Machine64<C>,
    services: &mut Services,
    ext: &mut Ext,
    context: CtxId,
) -> Result<Option<Flow>, String> {
    let entry = machine.state.rip.wrapping_sub(1);
    let Some(wide) = ext.try_get_mut::<Wide>() else {
        return Ok(None);
    };
    if entry == wide.returned.0 {
        let rsp = machine.state.regs[RSP];
        let frame = wide
            .take_frame(context, rsp)
            .ok_or("unexpected return to a driver")?;
        let rax = machine.state.regs[0];
        let resume = Resume::Returned(rax as u32);
        return run(machine, services, ext, context, [0; 8], rax, frame, resume).map(Some);
    }
    let Some(trap) = wide.traps.get(&entry) else {
        return Ok(None);
    };
    let (handler, abi) = (trap.handler, trap.abi);
    let caller = machine.state.clone();
    // An exception can take the thread out of a function the driver called,
    // which then never returns. A call whose frame this one reuses is such.
    let rsp = caller.regs[RSP];
    let vm = &machine.vm;
    let stack = vm.reservation_id(GuestVa(rsp));
    if let Some(frames) = wide.frames.get_mut(&context) {
        frames.retain(|frame| {
            let at = frame.caller.regs[RSP];
            at > rsp || vm.reservation_id(GuestVa(at)) != stack
        });
    }
    let (registers, first) = abi_places(abi);
    let mut args = [0; 8];
    for (index, arg) in args.iter_mut().enumerate() {
        *arg = match registers.get(index) {
            Some(&register) => caller.regs[register],
            None => {
                let above = 8 + first + 8 * (index - registers.len()) as u64;
                // Not every function has eight arguments, and past the last
                // the stack can end.
                let mut bytes = [0; 8];
                let at = caller.regs[RSP].wrapping_add(above);
                let _ = machine.vm.memory.read(at, &mut bytes);
                u64::from_le_bytes(bytes)
            }
        };
    }
    let frame = Frame {
        caller,
        returned: BLOCKED,
        then: Box::new(move |env, _| handler(env)),
    };
    run(
        machine,
        services,
        ext,
        context,
        args,
        0,
        frame,
        Resume::Returned(0),
    )
    .map(Some)
}

/// Continue the driver call the thread blocked in, now that it is current
/// again. `reason` is ignored after [`Flow::HostRequest`].
pub fn resume<C>(
    machine: &mut Machine64<C>,
    services: &mut Services,
    ext: &mut Ext,
    context: CtxId,
    reason: WakeReason,
) -> Result<Flow, String> {
    let frame = ext
        .get_mut::<Wide>()
        .take_frame(context, BLOCKED)
        .ok_or("no driver call is waiting")?;
    run(
        machine,
        services,
        ext,
        context,
        [0; 8],
        0,
        frame,
        Resume::Woke(reason),
    )
}

/// Drop the driver calls of a thread that ended.
pub fn abandon(ext: &mut Ext, context: CtxId) {
    if let Some(wide) = ext.try_get_mut::<Wide>() {
        wide.frames.remove(&context);
    }
}

#[allow(clippy::too_many_arguments)]
fn run<C>(
    machine: &mut Machine64<C>,
    services: &mut Services,
    ext: &mut Ext,
    context: CtxId,
    args: [u64; 8],
    result: u64,
    frame: Frame,
    resume: Resume,
) -> Result<Flow, String> {
    let Frame { caller, then, .. } = frame;
    let teb = caller.gs_base;
    let peb = pointer(&machine.vm.memory, teb.wrapping_add(0x60))
        .unwrap_or_else(|| ext.try_get::<CallFrame>().map_or(0, |f| f.peb));
    let previous = ext.try_get::<CallFrame>().copied();
    ext.insert(CallFrame {
        args,
        peb,
        teb,
        result,
    });
    let mut outcome = {
        let mut env = ServiceEnv {
            context,
            vm: &mut machine.vm,
            services,
            ext,
            thunk: 0,
        };
        then(&mut env, resume)
    };
    let settled = loop {
        match outcome {
            ServiceOutcome::Return(value) => {
                break Ok(Left::Done(
                    leave(machine, &caller, value.into()).map(|()| Flow::Run),
                ));
            }
            ServiceOutcome::Return64(value) => {
                break Ok(Left::Done(
                    leave(machine, &caller, value).map(|()| Flow::Run),
                ));
            }
            ServiceOutcome::Call {
                target,
                abi,
                args,
                then,
            } => {
                let call = GuestCall {
                    target: GuestVa(target),
                    abi,
                    args,
                };
                let to = ext.get::<Wide>().returned;
                match enter(machine, &caller, &call, to) {
                    Ok(returned) => break Ok(Left::Park(then, returned, Flow::Run)),
                    Err(error) => break Err(error),
                }
            }
            ServiceOutcome::Block {
                wait,
                then,
                allow_time_skip,
            } => {
                let flow = Flow::Block {
                    wait,
                    allow_time_skip,
                };
                break Ok(Left::Park(then, BLOCKED, flow));
            }
            ServiceOutcome::Defer { then } => {
                let mut env = ServiceEnv {
                    context,
                    vm: &mut machine.vm,
                    services,
                    ext,
                    thunk: 0,
                };
                outcome = then(&mut env);
            }
            ServiceOutcome::HostRequest { then } => {
                let then: ServiceContinuation = Box::new(move |env, _| then(env));
                break Ok(Left::Park(then, BLOCKED, Flow::HostRequest));
            }
            ServiceOutcome::ExitThread(code) => {
                abandon(ext, context);
                break Ok(Left::Done(Ok(Flow::ExitThread(code))));
            }
            ServiceOutcome::ExitProcess(code) => {
                break Ok(Left::Done(Ok(Flow::ExitProcess(code))));
            }
            ServiceOutcome::Fail(error) => break Err(error),
        }
    };
    if let Some(prev) = previous {
        ext.insert(prev);
    }
    match settled? {
        Left::Done(result) => result,
        Left::Park(then, returned, flow) => {
            ext.get_mut::<Wide>()
                .frames
                .entry(context)
                .or_default()
                .push(Frame {
                    caller,
                    returned,
                    then,
                });
            Ok(flow)
        }
    }
}

enum Left {
    Done(Result<Flow, String>),
    Park(ServiceContinuation, u64, Flow),
}

/// Enter `call` below the driver function's own frame. Returns RSP once it
/// has returned to `to`.
fn enter<C>(
    machine: &mut Machine64<C>,
    caller: &Amd64State,
    call: &GuestCall,
    to: GuestVa,
) -> Result<u64, String> {
    let (registers, first) = abi_places(call.abi);
    let split = registers.len().min(call.args.len());
    let (direct, stacked) = call.args.split_at(split);
    let mut words = vec![0; first as usize / 8];
    words.extend_from_slice(stacked);
    words.resize(words.len().next_multiple_of(2), 0);
    let returned = (caller.regs[RSP] & !15)
        .checked_sub(8 * words.len() as u64)
        .ok_or("driver call: the guest stack is exhausted")?;
    words.insert(0, to.0);
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let rsp = returned
        .checked_sub(8)
        .ok_or("driver call: the guest stack is exhausted")?;
    machine
        .vm
        .memory
        .write(rsp, &bytes)
        .map_err(|e| format!("driver call: {e:?}"))?;
    let state = &mut machine.state;
    for (&register, &value) in registers.iter().zip(direct) {
        state.regs[register] = value;
    }
    // A variadic System V callee takes the number of its vector arguments.
    state.regs[0] = 0;
    state.regs[RSP] = rsp;
    state.rflags &= !DIRECTION;
    state.rip = call.target.0;
    state.abi = abi_mode(call.abi);
    Ok(returned)
}

const DIRECTION: u64 = 1 << 10;
/// Registers either convention preserves: RBX, RBP, RSI, RDI, R12 to R15 and
/// XMM6 to XMM15. A System V callee may have used some a Windows caller keeps.
const PRESERVED: [usize; 8] = [3, 5, 6, 7, 12, 13, 14, 15];

/// Return `value` to the driver function's caller.
fn leave<C>(machine: &mut Machine64<C>, caller: &Amd64State, value: u64) -> Result<(), String> {
    let rsp = caller.regs[RSP];
    let mut target = [0; 8];
    machine
        .vm
        .memory
        .read(rsp, &mut target)
        .map_err(|e| format!("driver return: {e:?}"))?;
    let state = &mut machine.state;
    for register in PRESERVED {
        state.regs[register] = caller.regs[register];
    }
    state.xmm[6..].copy_from_slice(&caller.xmm[6..]);
    state.regs[0] = value;
    state.regs[RSP] = rsp + 8;
    state.rip = u64::from_le_bytes(target);
    state.abi = caller.abi;
    Ok(())
}

fn word_mem<const N: usize>(memory: &dyn GuestMem, at: u64) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    memory.read(at, &mut bytes).ok().map(|()| bytes)
}

fn pointer_mem(memory: &dyn GuestMem, at: u64) -> Option<u64> {
    word_mem(memory, at).map(u64::from_le_bytes)
}

fn pointer(memory: &SparseMemory, at: u64) -> Option<u64> {
    pointer_mem(memory, at)
}

/// The text of a UNICODE_STRING.
fn unicode_string_mem(memory: &dyn GuestMem, at: u64) -> Option<String> {
    let mut bytes = vec![0; usize::from(u16::from_le_bytes(word_mem(memory, at)?))];
    let text = pointer_mem(memory, at.checked_add(8)?)?;
    memory.read(text, &mut bytes).ok()?;
    let units = bytes.as_chunks::<2>().0.iter();
    let units: Vec<_> = units.map(|&unit| u16::from_le_bytes(unit)).collect();
    Some(String::from_utf16_lossy(&units))
}

/// The LDR_DATA_TABLE_ENTRYs of the PEB at `peb`, in load order. The list is
/// bounded by the address space, so one that misses its head ends as well.
pub(crate) fn modules_mem(memory: &dyn GuestMem, peb: u64) -> impl Iterator<Item = u64> + '_ {
    let head = peb
        .checked_add(0x18)
        .and_then(|ldr| pointer_mem(memory, ldr)?.checked_add(0x10));
    let next = move |at: u64| pointer_mem(memory, at).filter(|&entry| Some(entry) != head);
    std::iter::successors(head.and_then(next), move |&entry| next(entry)).take(65536)
}

#[cfg(test)]
pub(crate) fn modules(memory: &SparseMemory, peb: u64) -> impl Iterator<Item = u64> + '_ {
    modules_mem(memory, peb)
}

/// The base of the loaded module `name`, from the module list of the PEB at
/// `peb`. As in [`adv_nt::process::module_base`], a module of the system
/// directory goes before a namesake beside the program.
pub fn module_base(memory: &SparseMemory, peb: u64, name: &str) -> Option<u64> {
    module_base_mem(memory, peb, name)
}

/// [`module_base`] over any [`GuestMem`].
pub fn module_base_mem(memory: &dyn GuestMem, peb: u64, name: &str) -> Option<u64> {
    let system = format!("\\windows\\system32\\{}", name.to_ascii_lowercase());
    let mut fallback = None;
    for entry in modules_mem(memory, peb) {
        // LDR_DATA_TABLE_ENTRY: DllBase, FullDllName and BaseDllName.
        let text = |at: u64| unicode_string_mem(memory, entry.checked_add(at)?);
        if !text(0x58).is_some_and(|base_name| base_name.eq_ignore_ascii_case(name)) {
            continue;
        }
        let base = pointer_mem(memory, entry.checked_add(0x30)?)?;
        if text(0x48).is_some_and(|full| {
            full.replace('/', "\\")
                .to_ascii_lowercase()
                .ends_with(&system)
        }) {
            return Some(base);
        }
        fallback.get_or_insert(base);
    }
    fallback
}

/// The address of export `name` of the PE32+ image at `base`, or None for a
/// forwarder.
pub fn module_export(memory: &SparseMemory, base: u64, name: &str) -> Option<u64> {
    module_export_mem(memory, base, name)
}

/// [`module_export`] over any [`GuestMem`].
pub fn module_export_mem(memory: &dyn GuestMem, base: u64, name: &str) -> Option<u64> {
    let rva = |at: u64| word_mem(memory, base.checked_add(at)?).map(u32::from_le_bytes);
    let nt = u64::from(rva(0x3c)?);
    // The export directory, first in the optional header's table, and the
    // size of IMAGE_EXPORT_DIRECTORY. An image without exports has neither.
    let (directory, size) = (rva(nt + 0x88)?, rva(nt + 0x8c)?);
    if directory == 0 || size < 40 {
        return None;
    }
    let at = u64::from(directory);
    let (function_count, count) = (rva(at + 0x14)?, rva(at + 0x18)?);
    let functions = u64::from(rva(at + 0x1c)?);
    let names = u64::from(rva(at + 0x20)?);
    let ordinals = u64::from(rva(at + 0x24)?);
    // The name table is sorted as C strings.
    let (mut low, mut high) = (0, count);
    while low < high {
        let index = low + (high - low) / 2;
        let string = u64::from(rva(names + 4 * u64::from(index))?);
        match compare_name(memory, base.checked_add(string)?, name)? {
            Ordering::Less => low = index + 1,
            Ordering::Greater => high = index,
            Ordering::Equal => {
                let at = base.checked_add(ordinals + 2 * u64::from(index))?;
                let ordinal = u32::from(word_mem(memory, at).map(u16::from_le_bytes)?);
                if ordinal >= function_count {
                    return None;
                }
                let target = rva(functions + 4 * u64::from(ordinal))?;
                let forwarded = (directory..directory.checked_add(size)?).contains(&target);
                return (target != 0 && !forwarded)
                    .then(|| base.checked_add(target.into()))
                    .flatten();
            }
        }
    }
    None
}

/// How the C string at `at` compares with `name`. Reads nothing past the
/// string's end or the first difference: what follows may not be mapped.
fn compare_name(memory: &dyn GuestMem, at: u64, name: &str) -> Option<Ordering> {
    for (at, wanted) in (at..).zip(name.bytes().chain([0])) {
        let [byte] = word_mem(memory, at)?;
        if byte != wanted {
            return Some(byte.cmp(&wanted));
        }
    }
    Some(Ordering::Equal)
}

#[cfg(test)]
mod tests;
