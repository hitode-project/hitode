//! The drivers in an AMD64 process. Its guest runs on a [`Machine64`], beside
//! the machine whose environment holds the drivers' state and services. The
//! handlers are the i386 ones: [`handle`] lends them the guest's memory, gives
//! them the arguments of the trap the guest reached, and makes the guest calls
//! they ask for on the calling thread's own stack.
//!
//! The session owns the threads and the loader. It calls [`install`] once,
//! [`bind_win32u`] when win32u.so is loaded, [`handle`] for every host call,
//! and [`resume`] when a wait that [`Flow::Block`] reported ends. It calls
//! [`preempted`] when it takes the CPU from a thread that did not wait, and
//! [`start_desktop`] where win32u would start explorer.
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::Range;

use adv_abi::dll64::ModuleImage64;
use adv_abi::{Env, Handler, Outcome};
use adv_cpu::amd64::Access;
use adv_cpu::backend::{Backend, Guest};
use adv_cpu::{GuestAbi, GuestVa};
use adv_device::surface::{MemoryView, SurfaceMemory};
use adv_machine::amd64::{
    Amd64State, GRANULE, Machine64, Placement, RSP, RW, SparseMemory, USER_END, Vm64,
};
use adv_machine::outcome::{Continuation, Resume, WakeReason};
use adv_machine::sched::Wait;
use adv_machine::{CtxId, Ext, Machine};
use adv_nt::process::Started;

use crate::Provider;
use crate::guest::Target;
pub use crate::user::{WindowPlane64, window_planes64};

/// The identifier of every trap [`install`] makes. [`handle`] tells them
/// apart by address.
pub const TRAP: u32 = 0x4452_5600;
/// Where memory of the drivers' own lies.
pub(crate) const LOW: Range<u64> = GRANULE..1 << 32;
pub(crate) const HIGH: Range<u64> = 1 << 32..USER_END;
/// The target of an [`Outcome::Call`] whose target and arguments, 64 bits
/// wide, [`take_call`] gives.
const GUEST_CALL: u32 = 0xffff_fff0;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abi {
    /// System V, as Wine's Unix libraries.
    Unix,
    /// Microsoft x64, or i386 stdcall.
    Windows,
}

impl Abi {
    /// Integer argument registers, and where the stack arguments begin above
    /// the return address.
    fn places(self) -> (&'static [usize], u64) {
        match self {
            Self::Unix => (&[7, 6, 2, 1, 8, 9], 0),
            Self::Windows => (&[1, 2, 8, 9], 32),
        }
    }

    fn mode(self) -> GuestAbi {
        match self {
            Self::Unix => GuestAbi::SysV64,
            Self::Windows => GuestAbi::MsX64,
        }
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
    handler: Handler,
    abi: Abi,
}

/// A driver call that waits for the guest or for the scheduler.
struct Frame {
    caller: Amd64State,
    /// RSP once the function the driver called has returned, or [`BLOCKED`].
    returned: u64,
    then: Continuation,
}

/// The [`Frame::returned`] of a call that waits for no function.
const BLOCKED: u64 = 0;

/// The AMD64 process the drivers serve.
#[derive(Default)]
pub(crate) struct Wide {
    /// The guest's address space while it is lent, and else what stands in
    /// for it in the machine meanwhile.
    vm: Option<Vm64>,
    spare: Option<Vm64>,
    pub args: [u64; 8],
    call: Option<GuestCall>,
    pub result: u64,
    pub win32u: HashMap<&'static str, GuestVa>,
    /// The blocks of the thread that runs, which every entry to a driver sets.
    pub teb: u64,
    pub peb: u64,
    pub slots: Vec<u32>,
    traps: HashMap<u64, Trap>,
    returned: GuestVa,
    frames: HashMap<CtxId, Vec<Frame>>,
}

const NOT_LENT: &str = "the AMD64 process's memory is not lent to the drivers";

impl Wide {
    pub fn vm(&self) -> Result<&Vm64, String> {
        self.vm.as_ref().ok_or_else(|| NOT_LENT.into())
    }
    pub fn vm_mut(&mut self) -> Result<&mut Vm64, String> {
        self.vm.as_mut().ok_or_else(|| NOT_LENT.into())
    }
    pub fn take_vm(&mut self) -> Result<Vm64, String> {
        self.vm.take().ok_or_else(|| NOT_LENT.into())
    }
    pub fn put_vm(&mut self, vm: Vm64) {
        self.vm = Some(vm);
    }

    pub fn call(&mut self, target: Target, args: Vec<u64>, then: Continuation) -> Outcome {
        self.call = Some(GuestCall {
            target: GuestVa(target.address),
            abi: target.abi,
            args,
        });
        Outcome::Call {
            target: GUEST_CALL,
            args: Vec::new(),
            then,
            stack: None,
            unwindable: false,
        }
    }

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
        entries: &[Handler],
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

/// `bytes` of zeroed read-write memory within `range`.
pub(crate) fn reserve(vm: &mut Vm64, bytes: u32, range: Range<u64>) -> Result<u64, String> {
    let size = u64::from(bytes.max(1));
    let at = vm
        .reserve_in(Placement::ApertureTopDown, size, range, GRANULE)
        .map_err(|e| format!("driver memory: {e:?}"))?;
    if let Err(error) = vm.commit(at, size, RW) {
        vm.unmap(at).map_err(|e| format!("{e:?}"))?;
        return Err(format!("driver memory: {error:?}"));
    }
    Ok(at.0)
}

/// Pixels of an AMD64 process's windows, above 4 GiB, and those of the
/// surfaces the services' own machine holds, below.
pub(crate) struct Pixels<'a> {
    pub low: MemoryView<'a, dyn Guest + 'a>,
    pub high: High<'a>,
}

/// The process's memory, which the driver has or a call that is running.
pub(crate) enum High<'a> {
    Lent(&'a mut SparseMemory),
    /// Borrowed for each access alone: the pixels below may lie there too.
    Caller(&'a RefCell<SparseMemory>),
}

impl High<'_> {
    fn with<T>(&self, run: impl FnOnce(&SparseMemory) -> T) -> T {
        match self {
            Self::Lent(memory) => run(memory),
            Self::Caller(memory) => run(&memory.borrow()),
        }
    }
}

impl SurfaceMemory for Pixels<'_> {
    fn read(&self, addr: u32, len: usize) -> Result<Cow<'_, [u8]>, String> {
        self.low.read(addr, len)
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        self.low.write(addr, data)
    }
    fn writable(&self, addr: u32, len: usize) -> Result<(), String> {
        self.low.writable(addr, len)
    }
    fn copy(&mut self, src: u32, dst: u32, len: usize) -> Result<(), String> {
        self.low.copy(src, dst, len)
    }
    fn read_wide(&self, addr: u64, len: usize) -> Result<Cow<'_, [u8]>, String> {
        if let Ok(addr) = u32::try_from(addr) {
            return self.low.read(addr, len);
        }
        let mut bytes = vec![0; len];
        self.high
            .with(|memory| memory.read(addr, &mut bytes))
            .map_err(|e| format!("window pixels: {e:?}"))?;
        Ok(bytes.into())
    }
    fn write_wide(&mut self, addr: u64, data: &[u8]) -> Result<(), String> {
        match u32::try_from(addr) {
            Ok(addr) => self.low.write(addr, data),
            Err(_) => match &mut self.high {
                High::Lent(memory) => memory.write(addr, data),
                High::Caller(memory) => memory.borrow_mut().write(addr, data),
            }
            .map_err(|e| format!("window pixels: {e:?}")),
        }
    }
    fn writable_wide(&self, addr: u64, len: usize) -> Result<(), String> {
        match u32::try_from(addr) {
            Ok(addr) => self.low.writable(addr, len),
            Err(_) => self
                .high
                .with(|memory| memory.check(addr, len, Access::Write))
                .map_err(|e| format!("window pixels: {e:?}")),
        }
    }
    fn copy_wide(&mut self, src: u64, dst: u64, len: usize) -> Result<(), String> {
        if let (Ok(src), Ok(dst)) = (u32::try_from(src), u32::try_from(dst)) {
            return self.low.copy(src, dst, len);
        }
        let bytes = self.read_wide(src, len)?.into_owned();
        self.write_wide(dst, &bytes)
    }
}

/// What [`install`] made for the session to publish.
pub struct Drivers {
    /// The driver images, for the drive's `system32`.
    pub user: ModuleImage64,
    pub audio: ModuleImage64,
    /// [`crate::audio64`]'s Unix call table, which the loader binds to the
    /// module [`crate::audio::MODULE`].
    pub audio_table: GuestVa,
    /// The start address of explorer's desktop thread, a Windows function of
    /// one argument. [`start_desktop`] creates the thread.
    pub desktop_thread: GuestVa,
}

/// [`Drivers::desktop_thread`], for [`crate::user::start_desktop`].
pub(crate) struct DesktopThread(pub GuestVa);

/// Install both drivers for the process `machine` runs, with their state in
/// `env`, over its surface store and mixer.
pub fn install<C>(
    machine: &mut Machine64<C>,
    env: &mut Env<'_>,
    provider: Provider,
) -> Result<Drivers, String> {
    let mut wide = Wide {
        spare: Some(Vm64::new(SparseMemory::new(0))),
        ..Wide::default()
    };
    wide.returned = machine
        .vm
        .install_thunks(&[TRAP])
        .map_err(|e| format!("driver traps: {e:?}"))?;
    env.ext.insert(provider);
    env.ext.insert(wide);
    let user = crate::user64::install(&mut machine.vm, env)?;
    let (audio, audio_table) = crate::audio64::install(&mut machine.vm, env)?;
    let desktop_thread = env.ext.get::<DesktopThread>().0;
    Ok(Drivers {
        user,
        audio,
        audio_table,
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

/// Run `run` with the process's memory lent to the drivers, as any call into
/// [`crate::user`] needs that reads window pixels or makes a guest call.
/// A guest call it asks for is [`take_call`]'s.
pub fn lend<R>(vm: &mut Vm64, env: &mut Env<'_>, run: impl FnOnce(&mut Env<'_>) -> R) -> R {
    lend_to(vm, env, |env| env.ext, run)
}

/// [`lend`] to the services' whole machine, which goes on with calls that
/// waited, such as a Direct3D one that shows a window.
pub fn lend_machine<B: Backend, R>(
    vm: &mut Vm64,
    services: &mut Machine<B>,
    run: impl FnOnce(&mut Machine<B>) -> R,
) -> R {
    lend_to(vm, services, |services| &mut services.ext, run)
}

fn lend_to<T, R>(
    vm: &mut Vm64,
    services: &mut T,
    ext: impl for<'a> Fn(&'a mut T) -> &'a mut Ext,
    run: impl FnOnce(&mut T) -> R,
) -> R {
    let wide = ext(services).get_mut::<Wide>();
    let spare = wide.spare.take().expect("AMD64 memory is lent already");
    wide.vm = Some(std::mem::replace(vm, spare));
    let result = run(services);
    let wide = ext(services).get_mut::<Wide>();
    let lent = wide.vm.take().expect("a lent address space came back");
    wide.spare = Some(std::mem::replace(vm, lent));
    result
}

/// Run `run` over the memory every surface of the store lies in, as a flush of
/// a pending frame needs.
pub fn with_pixels<R>(
    vm: &mut Vm64,
    env: &mut Env<'_>,
    run: impl FnOnce(&mut Ext, CtxId, &mut dyn SurfaceMemory) -> Result<R, String>,
) -> Result<R, String> {
    lend(vm, env, |env| crate::guest::with_pixels(env, run))
}

/// The guest call an [`Outcome::Call`] to `target` stands for, if a driver
/// function made it. Pass RAX to [`call_returned`] before its continuation.
pub fn take_call(ext: &mut Ext, target: u32) -> Option<GuestCall> {
    (target == GUEST_CALL).then(|| ext.try_get_mut::<Wide>()?.call.take())?
}

/// Record a guest call's whole result.
pub fn call_returned(ext: &mut Ext, rax: u64) {
    ext.get_mut::<Wide>().result = rax;
}

/// Note which windows the thread `env` names has drawn into, as the session
/// takes the CPU from it although it does not wait. Those frames are then
/// published when that thread waits, and not half drawn when another does
/// (WINE-GFX-7).
pub fn preempted(vm: &mut Vm64, env: &mut Env<'_>) -> Result<(), String> {
    lend(vm, env, crate::user::surface::preempted)
}

/// Start the desktop thread in place of explorer (WINE-GFX-5), and end the
/// calling thread's function as `then` says once the desktop is shown. The
/// thread stands in a host call or in ntdll's system call stub, with its
/// return address at RSP. As after [`handle`], the flow is the session's to
/// follow, and the guest calls return through [`handle`].
pub fn start_desktop<C>(
    machine: &mut Machine64<C>,
    env: &mut Env<'_>,
    then: Started,
) -> Result<Flow, String> {
    let frame = Frame {
        caller: machine.state.clone(),
        returned: BLOCKED,
        then: Box::new(move |env, _| crate::user::start_desktop(env, then)),
    };
    run(machine, env, frame, Resume::Returned(0))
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
/// whose guest call returned. `env` is the services' environment, with the
/// thread as its context. None when the trap is another owner's.
pub fn handle<C>(machine: &mut Machine64<C>, env: &mut Env<'_>) -> Result<Option<Flow>, String> {
    let entry = machine.state.rip.wrapping_sub(1);
    let Some(wide) = env.ext.try_get_mut::<Wide>() else {
        return Ok(None);
    };
    if entry == wide.returned.0 {
        let rsp = machine.state.regs[RSP];
        let frame = wide
            .take_frame(env.context, rsp)
            .ok_or("unexpected return to a driver")?;
        let rax = machine.state.regs[0];
        wide.result = rax;
        let resume = Resume::Returned(rax as u32);
        return run(machine, env, frame, resume).map(Some);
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
    if let Some(frames) = wide.frames.get_mut(&env.context) {
        frames.retain(|frame| {
            let at = frame.caller.regs[RSP];
            at > rsp || vm.reservation_id(GuestVa(at)) != stack
        });
    }
    let (registers, first) = abi.places();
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
    wide.args = args;
    let frame = Frame {
        caller,
        returned: BLOCKED,
        then: Box::new(move |env, _| handler(env)),
    };
    run(machine, env, frame, Resume::Returned(0)).map(Some)
}

/// Continue the driver call the thread blocked in, now that it is current
/// again. `reason` is ignored after [`Flow::HostRequest`].
pub fn resume<C>(
    machine: &mut Machine64<C>,
    env: &mut Env<'_>,
    reason: WakeReason,
) -> Result<Flow, String> {
    let frame = env
        .ext
        .get_mut::<Wide>()
        .take_frame(env.context, BLOCKED)
        .ok_or("no driver call is waiting")?;
    run(machine, env, frame, Resume::Woke(reason))
}

/// Drop the driver calls of a thread that ended.
pub fn abandon(ext: &mut Ext, context: CtxId) {
    if let Some(wide) = ext.try_get_mut::<Wide>() {
        wide.frames.remove(&context);
    }
}

fn run<C>(
    machine: &mut Machine64<C>,
    env: &mut Env<'_>,
    frame: Frame,
    resume: Resume,
) -> Result<Flow, String> {
    let Frame { caller, then, .. } = frame;
    let wide = env.ext.get_mut::<Wide>();
    wide.teb = caller.gs_base;
    if let Some(peb) = pointer(&machine.vm.memory, wide.teb.wrapping_add(0x60)) {
        wide.peb = peb;
    }
    let mut outcome = lend(&mut machine.vm, env, |env| then(env, resume));
    let (then, returned, flow) = loop {
        match outcome {
            Outcome::Return(value) => {
                return leave(machine, &caller, value.into()).map(|()| Flow::Run);
            }
            Outcome::Return64(value) => {
                return leave(machine, &caller, value).map(|()| Flow::Run);
            }
            Outcome::Call { target, then, .. } => {
                let call = take_call(env.ext, target)
                    .ok_or_else(|| format!("driver call to the i386 address {target:#x}"))?;
                let to = env.ext.get::<Wide>().returned;
                let returned = enter(machine, &caller, &call, to)?;
                break (then, returned, Flow::Run);
            }
            Outcome::Block {
                wait,
                then,
                allow_time_skip,
            } => {
                let flow = Flow::Block {
                    wait,
                    allow_time_skip,
                };
                break (then, BLOCKED, flow);
            }
            Outcome::Defer { then } => outcome = lend(&mut machine.vm, env, then),
            Outcome::HostRequest { then } => {
                let then: Continuation = Box::new(move |env, _| then(env));
                break (then, BLOCKED, Flow::HostRequest);
            }
            Outcome::ExitThread(code) => {
                abandon(env.ext, env.context);
                return Ok(Flow::ExitThread(code));
            }
            Outcome::ExitProcess(code) => return Ok(Flow::ExitProcess(code)),
            Outcome::Fail(error) => return Err(error),
            _ => return Err("a driver function ended in an i386 way".into()),
        }
    };
    let wide = env.ext.get_mut::<Wide>();
    wide.frames.entry(env.context).or_default().push(Frame {
        caller,
        returned,
        then,
    });
    Ok(flow)
}

/// Enter `call` below the driver function's own frame. Returns RSP once it
/// has returned to `to`.
fn enter<C>(
    machine: &mut Machine64<C>,
    caller: &Amd64State,
    call: &GuestCall,
    to: GuestVa,
) -> Result<u64, String> {
    let (registers, first) = call.abi.places();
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
    state.abi = call.abi.mode();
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

fn word<const N: usize>(memory: &SparseMemory, at: u64) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    memory.read(at, &mut bytes).ok().map(|()| bytes)
}

fn pointer(memory: &SparseMemory, at: u64) -> Option<u64> {
    word(memory, at).map(u64::from_le_bytes)
}

/// The text of a UNICODE_STRING.
fn unicode_string(memory: &SparseMemory, at: u64) -> Option<String> {
    let mut bytes = vec![0; usize::from(u16::from_le_bytes(word(memory, at)?))];
    let text = pointer(memory, at.checked_add(8)?)?;
    memory.read(text, &mut bytes).ok()?;
    let units = bytes.as_chunks::<2>().0.iter();
    let units: Vec<_> = units.map(|&unit| u16::from_le_bytes(unit)).collect();
    Some(String::from_utf16_lossy(&units))
}

/// The LDR_DATA_TABLE_ENTRYs of the PEB at `peb`, in load order. The list is
/// bounded by the address space, so one that misses its head ends as well.
pub(crate) fn modules(memory: &SparseMemory, peb: u64) -> impl Iterator<Item = u64> {
    let head = peb
        .checked_add(0x18)
        .and_then(|ldr| pointer(memory, ldr)?.checked_add(0x10));
    let next = move |at: u64| pointer(memory, at).filter(|&entry| Some(entry) != head);
    std::iter::successors(head.and_then(next), move |&entry| next(entry)).take(65536)
}

/// The base of the loaded module `name`, from the module list of the PEB at
/// `peb`. As in [`adv_nt::process::module_base`], a module of the system
/// directory goes before a namesake beside the program.
pub(crate) fn module_base(memory: &SparseMemory, peb: u64, name: &str) -> Option<u64> {
    let system = format!("\\windows\\system32\\{}", name.to_ascii_lowercase());
    let mut fallback = None;
    for entry in modules(memory, peb) {
        // LDR_DATA_TABLE_ENTRY: DllBase, FullDllName and BaseDllName.
        let text = |at: u64| unicode_string(memory, entry.checked_add(at)?);
        if !text(0x58).is_some_and(|base_name| base_name.eq_ignore_ascii_case(name)) {
            continue;
        }
        let base = pointer(memory, entry.checked_add(0x30)?)?;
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
pub(crate) fn module_export(memory: &SparseMemory, base: u64, name: &str) -> Option<u64> {
    let rva = |at: u64| word(memory, base.checked_add(at)?).map(u32::from_le_bytes);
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
                let ordinal = u32::from(word(memory, at).map(u16::from_le_bytes)?);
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
fn compare_name(memory: &SparseMemory, at: u64, name: &str) -> Option<Ordering> {
    for (at, wanted) in (at..).zip(name.bytes().chain([0])) {
        let [byte] = word(memory, at)?;
        if byte != wanted {
            return Some(byte.cmp(&wanted));
        }
    }
    Some(Ordering::Equal)
}

#[cfg(test)]
mod tests;
