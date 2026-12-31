//! Wine's driver modules on the Wine userland (issue #58), as host modules
//! over the host devices. The user driver places windows and gives them
//! surfaces in the process surface store; win32u loads it as Wine's Mac or X11
//! driver. One set of driver functions serves i386 processes and, through
//! [`win64`], AMD64 ones.
#![cfg(unix)]

// adv-nt's server channels link against the server's shim.
#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
use adv_wineserver as _;

use std::borrow::Cow;
use std::path::Path;

use adv_abi::{Env, Outcome, Registry};
use adv_cpu::GuestMem;
use adv_cpu::backend::{Backend, Prot};
use adv_device::surface::{WideMemoryOperations, WideMemoryView};
use adv_machine::amd64::SparseMemory;
use adv_machine::layout::PAGE;
use adv_machine::{CallAbi, Machine, ServiceEnv, ServiceOutcome};

pub mod audio;
mod audio64;
pub mod codec;
mod guest;
pub mod media;
pub mod user;
pub mod user64;
pub mod win64;

/// Architecture-neutral driver entry point running over [`ServiceEnv`].
pub type ServiceHandler = fn(&mut ServiceEnv<'_>) -> ServiceOutcome;

/// What the drivers take from the assembly.
#[derive(Clone, Copy)]
pub struct Provider {
    /// A presentation ended frame `serial`; it may end the run.
    pub completed: fn(&mut ServiceEnv<'_>, u64) -> Option<ServiceOutcome>,
}

/// Zero-copy [`adv_device::surface::SurfaceMemory`] view over any [`GuestMem`].
pub fn surface_memory<'a>(
    mem: &'a mut (dyn GuestMem + 'a),
) -> WideMemoryView<'a, dyn GuestMem + 'a> {
    WideMemoryView::new(
        mem,
        WideMemoryOperations {
            read: |mem, addr, len| {
                if let Some(bytes) = mem.shared_bytes(addr, len) {
                    return Ok(Cow::Borrowed(bytes));
                }
                let mut bytes = vec![0; len];
                mem.read(addr, &mut bytes).map_err(|e| e.to_string())?;
                Ok(Cow::Owned(bytes))
            },
            write: |mem, addr, data| mem.write(addr, data).map_err(|e| e.to_string()),
            writable: |mem, addr, len| {
                if mem.accessible(addr, len, Prot::WRITE) {
                    Ok(())
                } else {
                    Err(format!(
                        "surface memory is not writable at {addr:#x} (+{len})"
                    ))
                }
            },
            copy: |mem, src, dst, len| mem.copy(src, dst, len).map_err(|e| e.to_string()),
        },
    )
}

/// Zero-copy [`adv_device::surface::SurfaceMemory`] view over AMD64 [`SparseMemory`].
pub fn sparse_surface_memory(memory: &mut SparseMemory) -> WideMemoryView<'_, SparseMemory> {
    WideMemoryView::new(
        memory,
        WideMemoryOperations {
            read: |memory, addr, len| {
                if let Some(bytes) = memory.shared_bytes(addr, len) {
                    return Ok(Cow::Borrowed(bytes));
                }
                let mut bytes = vec![0; len];
                memory
                    .read(addr, &mut bytes)
                    .map_err(|e| format!("{e:?}"))?;
                Ok(Cow::Owned(bytes))
            },
            write: |memory, addr, data| memory.write(addr, data).map_err(|e| format!("{e:?}")),
            writable: |memory, addr, len| {
                if memory.accessible(addr, len, Prot::WRITE) {
                    Ok(())
                } else {
                    Err(format!(
                        "surface memory is not writable at {addr:#x} (+{len})"
                    ))
                }
            },
            copy: |memory, src, dst, len| {
                GuestMem::copy(memory, src, dst, len).map_err(|e| e.to_string())
            },
        },
    )
}

/// Active driver call context (arguments, TEB, PEB and 64-bit return value)
/// stored in [`adv_machine::Ext`] across re-entrant Win32/Win64 entries.
#[derive(Clone, Copy, Default)]
pub(crate) struct CallFrame {
    pub args: [u64; 8],
    pub peb: u64,
    pub teb: u64,
    pub result: u64,
}

/// Run a [`ServiceHandler`] from a Win32 [`Env`] thunk, capturing `argc`
/// integer arguments and adapting [`ServiceOutcome`] back to [`Outcome`].
pub(crate) fn run_service(
    env: &mut Env<'_>,
    argc: usize,
    handler: fn(&mut ServiceEnv<'_>) -> ServiceOutcome,
) -> Outcome {
    let mut args = [0u64; 8];
    for (i, slot) in args.iter_mut().take(argc.min(8)).enumerate() {
        *slot = u64::from(env.arg(i as u32));
    }
    let frame = CallFrame {
        args,
        peb: u64::from(env.sys.peb),
        teb: env
            .sys
            .contexts
            .get(env.context as usize)
            .map_or(0, |c| u64::from(c.teb)),
        result: 0,
    };
    run_service_frame(env, frame, handler)
}

/// Run a closure taking [`ServiceEnv`] from a Win32 [`Env`], preserving any
/// enclosing [`CallFrame`].
pub(crate) fn run_service_with<F>(env: &mut Env<'_>, f: F) -> Outcome
where
    F: FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome,
{
    let frame = CallFrame {
        args: [0; 8],
        peb: u64::from(env.sys.peb),
        teb: env
            .sys
            .contexts
            .get(env.context as usize)
            .map_or(0, |c| u64::from(c.teb)),
        result: 0,
    };
    run_service_frame(env, frame, f)
}

fn run_service_frame<F>(env: &mut Env<'_>, frame: CallFrame, f: F) -> Outcome
where
    F: FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome,
{
    let previous = env.ext.try_get::<CallFrame>().copied();
    env.ext.insert(frame);
    let outcome = env.with_service_env(f);
    match previous {
        Some(prev) => {
            env.ext.insert(prev);
        }
        None => {
            env.ext.insert(CallFrame::default());
        }
    }
    adapt_service_outcome(env, outcome)
}

pub(crate) fn adapt_service_outcome(env: &Env<'_>, outcome: ServiceOutcome) -> Outcome {
    match outcome {
        ServiceOutcome::Return(value) => Outcome::Return(value),
        ServiceOutcome::Return64(value) => Outcome::Return64(value),
        ServiceOutcome::Call {
            target,
            abi,
            args,
            then,
        } => {
            let Ok(target32) = u32::try_from(target) else {
                return Outcome::Fail(format!(
                    "address {target:#x} is outside the i386 address space"
                ));
            };
            let args32: Result<Vec<u32>, _> = args
                .into_iter()
                .map(|arg| {
                    u32::try_from(arg)
                        .map_err(|_| format!("address {arg:#x} is outside the i386 address space"))
                })
                .collect();
            let args32 = match args32 {
                Ok(args) => args,
                Err(error) => return Outcome::Fail(error),
            };
            let cont = move |env: &mut Env<'_>, resume: adv_machine::Resume| {
                let frame = CallFrame {
                    args: [0; 8],
                    peb: u64::from(env.sys.peb),
                    teb: env
                        .sys
                        .contexts
                        .get(env.context as usize)
                        .map_or(0, |c| u64::from(c.teb)),
                    result: u64::from(resume.value()),
                };
                run_service_frame(env, frame, move |senv| then(senv, resume))
            };
            match abi {
                CallAbi::Windows => Outcome::call(target32, args32, cont),
                CallAbi::Unix => Outcome::call_aligned(env, target32, args32, cont),
            }
        }
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let frame = CallFrame {
                    args: [0; 8],
                    peb: u64::from(env.sys.peb),
                    teb: env
                        .sys
                        .contexts
                        .get(env.context as usize)
                        .map_or(0, |c| u64::from(c.teb)),
                    // A wake returns no value.
                    result: 0,
                };
                run_service_frame(env, frame, move |senv| then(senv, resume))
            }),
        },
        ServiceOutcome::Defer { then } => Outcome::Defer {
            then: Box::new(move |env| run_service_with(env, then)),
        },
        ServiceOutcome::HostRequest { then } => Outcome::HostRequest {
            then: Box::new(move |env| run_service_with(env, then)),
        },
        ServiceOutcome::ExitThread(code) => Outcome::ExitThread(code),
        ServiceOutcome::ExitProcess(code) => Outcome::ExitProcess(code),
        ServiceOutcome::Fail(error) => Outcome::Fail(error),
    }
}

pub fn register(registry: &mut Registry) {
    audio::register(registry);
    media::register(registry);
    user::register(registry);
}

/// Install the drivers over the surface store and put their images on
/// drive C: at `drive`. Call before the process starts with [`user::MODULE`] as its
/// graphics driver.
pub fn install<B: Backend>(
    machine: &mut Machine<B>,
    drive: &Path,
    provider: Provider,
) -> Result<(), String> {
    machine.ext.insert(provider);
    machine
        .ext
        .insert(adv_nt::process::Desktop(user::start_desktop));
    let image = user::image(machine)?;
    adv_unix::builtin::install(drive, &image).map_err(|e| e.to_string())?;
    audio::install(machine, drive)?;
    Ok(())
}

/// Free 64-byte blocks of guest memory below 4 GiB.
#[derive(Default)]
pub(crate) struct Slots(pub(crate) Vec<u32>);

pub(crate) const SLOT: u32 = 64;

/// A 64-byte block of guest memory for a call's in and out parameters.
pub fn slot(env: &mut Env<'_>) -> Result<u32, String> {
    if let Some(slot) = env.ext.get_or_default::<Slots>().0.pop() {
        return Ok(slot);
    }
    let page = env
        .sys
        .vm
        .alloc(env.cpu, PAGE, Prot::RW)
        .map_err(|e| e.to_string())?;
    let slots = &mut env.ext.get_mut::<Slots>().0;
    slots.extend((1..PAGE / SLOT).map(|index| page + index * SLOT));
    Ok(page)
}

/// Give back a block from [`slot`].
pub fn free_slot(env: &mut Env<'_>, slot: u32) {
    env.ext.get_or_default::<Slots>().0.push(slot);
}

pub fn write_words(env: &mut Env<'_>, at: u32, words: &[u32]) -> Result<(), String> {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    env.cpu.write(at, &bytes).map_err(|e| e.to_string())
}
