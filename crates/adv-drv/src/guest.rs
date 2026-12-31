//! Guest memory and guest calls in the width of the process that loaded the
//! drivers. A handler written over these serves i386 processes, whose memory
//! is the environment's, and AMD64 ones, whose memory [`crate::win64`] lends
//! it. Structures differ in layout, so a handler asks [`wide`] for theirs.
use adv_abi::{Env, Outcome};
use adv_cpu::GuestVa;
use adv_cpu::backend::Prot;
use adv_device::surface::SurfaceMemory;
use adv_machine::layout::PAGE;
use adv_machine::outcome::Resume;
use adv_machine::{CtxId, Ext};
use adv_nt::process::{module_base, module_export};
use adv_unix::loader::Libraries;

use crate::win64::{self, Abi, Wide};

/// Whether the process that loaded the drivers is an AMD64 one.
pub(crate) fn wide(ext: &Ext) -> bool {
    ext.try_get::<Wide>().is_some()
}

/// `i386` or `amd64`, whichever the process is.
pub(crate) fn pick<T>(ext: &Ext, i386: T, amd64: T) -> T {
    if wide(ext) { amd64 } else { i386 }
}

/// The `i`th integer argument of the current driver call.
pub(crate) fn arg(env: &Env<'_>, i: u32) -> u64 {
    match env.ext.try_get::<Wide>() {
        Some(wide) => wide.args[i as usize],
        None => env.arg(i).into(),
    }
}

/// The process's PEB.
pub(crate) fn peb(env: &Env<'_>) -> u64 {
    match env.ext.try_get::<Wide>() {
        Some(wide) => wide.peb,
        None => env.sys.peb.into(),
    }
}

/// The calling thread's TEB.
pub(crate) fn teb(env: &Env<'_>) -> u64 {
    match env.ext.try_get::<Wide>() {
        Some(wide) => wide.teb,
        None => env.sys.contexts[env.context as usize].teb.into(),
    }
}

/// The calling thread's id.
pub(crate) fn thread_id(env: &mut Env<'_>) -> Result<u64, String> {
    if wide(env.ext) {
        // TEB.ClientId.UniqueThread.
        return read_pointer(env, teb(env) + 0x48);
    }
    adv_nt::server::current_tid(env)
        .map(u64::from)
        .map_err(|e| format!("{e:?}"))
}

/// An i386 address.
fn narrow(at: u64) -> Result<u32, String> {
    u32::try_from(at).map_err(|_| format!("address {at:#x} is outside the i386 address space"))
}

pub(crate) fn read(env: &Env<'_>, at: u64, bytes: &mut [u8]) -> Result<(), String> {
    match env.ext.try_get::<Wide>() {
        Some(wide) => wide
            .vm()?
            .memory
            .read(at, bytes)
            .map_err(|e| format!("{e:?}")),
        None => env.cpu.read(narrow(at)?, bytes).map_err(|e| e.to_string()),
    }
}

pub(crate) fn write(env: &mut Env<'_>, at: u64, bytes: &[u8]) -> Result<(), String> {
    match env.ext.try_get_mut::<Wide>() {
        Some(wide) => wide
            .vm_mut()?
            .memory
            .write(at, bytes)
            .map_err(|e| format!("{e:?}")),
        None => env.cpu.write(narrow(at)?, bytes).map_err(|e| e.to_string()),
    }
}

pub(crate) fn read_u32(env: &Env<'_>, at: u64) -> Result<u32, String> {
    let mut bytes = [0; 4];
    read(env, at, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

pub(crate) fn write_u32(env: &mut Env<'_>, at: u64, value: u32) -> Result<(), String> {
    write(env, at, &value.to_le_bytes())
}

/// A pointer, handle or other pointer-sized field.
pub(crate) fn read_pointer(env: &Env<'_>, at: u64) -> Result<u64, String> {
    if !wide(env.ext) {
        return read_u32(env, at).map(u64::from);
    }
    let mut bytes = [0; 8];
    read(env, at, &mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

pub(crate) fn write_pointer(env: &mut Env<'_>, at: u64, value: u64) -> Result<(), String> {
    if wide(env.ext) {
        write(env, at, &value.to_le_bytes())
    } else {
        write_u32(env, at, narrow(value)?)
    }
}

pub(crate) fn write_words(env: &mut Env<'_>, at: u64, words: &[u32]) -> Result<(), String> {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    write(env, at, &bytes)
}

/// Fields of a structure at `at`, each a pointer or a 32-bit word at its offset.
pub(crate) enum Field {
    Word(u32),
    Pointer(u64),
}

pub(crate) fn write_fields(
    env: &mut Env<'_>,
    at: u64,
    fields: &[(u32, Field)],
) -> Result<(), String> {
    for (offset, field) in fields {
        let at = at + u64::from(*offset);
        match *field {
            Field::Word(value) => write_u32(env, at, value)?,
            Field::Pointer(value) => write_pointer(env, at, value)?,
        }
    }
    Ok(())
}

pub(crate) fn fill(env: &mut Env<'_>, at: u64, value: u8, len: usize) -> Result<(), String> {
    if wide(env.ext) {
        let chunk = vec![value; len.min(1 << 16)];
        let mut done = 0;
        while done < len {
            let part = chunk.len().min(len - done);
            write(env, at + done as u64, &chunk[..part])?;
            done += part;
        }
        return Ok(());
    }
    env.cpu
        .fill_memory(narrow(at)?, value, len)
        .map_err(|e| e.to_string())
}

/// Zeroed memory the guest keeps, such as pixels it draws into. In an AMD64
/// process it lies above 4 GiB, where no address of the services' own machine
/// can be mistaken for it.
pub(crate) fn alloc(env: &mut Env<'_>, bytes: u32) -> Result<u64, String> {
    match env.ext.try_get_mut::<Wide>() {
        Some(wide) => win64::reserve(wide.vm_mut()?, bytes, win64::HIGH),
        None => env
            .sys
            .vm
            .alloc(env.cpu, bytes, Prot::RW)
            .map(u64::from)
            .map_err(|e| e.to_string()),
    }
}

/// Zeroed memory at an address both widths can hold in 32 bits, for the
/// parameters of calls the driver makes.
pub(crate) fn alloc_low(env: &mut Env<'_>, bytes: u32) -> Result<u32, String> {
    match env.ext.try_get_mut::<Wide>() {
        Some(wide) => win64::reserve(wide.vm_mut()?, bytes, win64::LOW).map(|at| at as u32),
        None => env
            .sys
            .vm
            .alloc(env.cpu, bytes, Prot::RW)
            .map_err(|e| e.to_string()),
    }
}

pub(crate) fn free(env: &mut Env<'_>, at: u64) -> Result<(), String> {
    match env.ext.try_get_mut::<Wide>() {
        Some(wide) => wide
            .vm_mut()?
            .unmap(GuestVa(at))
            .map_err(|e| format!("{e:?}")),
        None => env
            .sys
            .vm
            .free(env.cpu, narrow(at)?)
            .map_err(|e| e.to_string()),
    }
}

/// A 64-byte block for a call's parameters. See [`crate::slot`].
pub(crate) fn slot(env: &mut Env<'_>) -> Result<u32, String> {
    let Some(wide) = env.ext.try_get_mut::<Wide>() else {
        return crate::slot(env);
    };
    if let Some(slot) = wide.slots.pop() {
        return Ok(slot);
    }
    let page = win64::reserve(wide.vm_mut()?, PAGE, win64::LOW)? as u32;
    wide.slots
        .extend((1..PAGE / crate::SLOT).map(|index| page + index * crate::SLOT));
    Ok(page)
}

pub(crate) fn free_slot(env: &mut Env<'_>, slot: u32) {
    match env.ext.try_get_mut::<Wide>() {
        Some(wide) => wide.slots.push(slot),
        None => crate::free_slot(env, slot),
    }
}

/// A guest function and the convention it takes its arguments in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub address: u64,
    pub abi: Abi,
}

/// The export `name` of the loaded system module `module`.
pub(crate) fn export(env: &Env<'_>, module: &str, name: &str) -> Option<Target> {
    module_named(env, module).and_then(|base| export_at(env, base, name))
}

pub(crate) fn module_named(env: &Env<'_>, module: &str) -> Option<u64> {
    match env.ext.try_get::<Wide>() {
        Some(wide) => win64::module_base(&wide.vm().ok()?.memory, wide.peb, module),
        None => module_base(env.cpu, env.sys.peb, module).map(u64::from),
    }
}

pub(crate) fn export_at(env: &Env<'_>, base: u64, name: &str) -> Option<Target> {
    let address = match env.ext.try_get::<Wide>() {
        Some(wide) => win64::module_export(&wide.vm().ok()?.memory, base, name)?,
        None => module_export(env.cpu, narrow(base).ok()?, name)?.into(),
    };
    Some(Target {
        address,
        abi: Abi::Windows,
    })
}

/// win32u.so's export `name`, which the driver calls as its Unix side would.
pub(crate) fn win32u(env: &Env<'_>, name: &str) -> Result<Target, String> {
    let address = match env.ext.try_get::<Wide>() {
        Some(wide) => wide.win32u.get(name).map(|at| at.0),
        None => env.ext.try_get::<Libraries>().and_then(|libraries| {
            libraries
                .0
                .iter()
                .find(|library| library.path.ends_with("win32u.so"))?
                .symbol(name)
                .map(u64::from)
        }),
    };
    address
        .map(|address| Target {
            address,
            abi: Abi::Unix,
        })
        .ok_or_else(|| format!("{}: win32u.so does not export {name}", crate::user::MODULE))
}

/// Call `target(args...)` on the current guest thread.
pub(crate) fn call<A: Into<u64>>(
    env: &mut Env<'_>,
    target: Target,
    args: impl IntoIterator<Item = A>,
    then: impl FnOnce(&mut Env<'_>, Resume) -> Outcome + 'static,
) -> Outcome {
    let args = args.into_iter().map(Into::into);
    if let Some(wide) = env.ext.try_get_mut::<Wide>() {
        return wide.call(target, args.collect(), Box::new(then));
    }
    let args: Result<Vec<u32>, String> = args.map(narrow).collect();
    match (narrow(target.address), args) {
        (Ok(address), Ok(args)) => match target.abi {
            Abi::Windows => Outcome::call(address, args, then),
            Abi::Unix => Outcome::call_aligned(env, address, args, then),
        },
        (Err(error), _) | (_, Err(error)) => Outcome::Fail(error),
    }
}

/// The whole result of the guest call that just returned.
pub(crate) fn returned(env: &Env<'_>, resume: Resume) -> u64 {
    match env.ext.try_get::<Wide>() {
        Some(wide) => wide.result,
        None => resume.value().into(),
    }
}

/// Tell the scheduler that throttles idle polling about work. It schedules no
/// thread of an AMD64 process, whose contexts the services' machine lacks.
pub(crate) fn poll_work(env: &mut Env<'_>) {
    if !wide(env.ext) {
        env.sys.poll_work();
    }
}

/// Run `run` over every pixel a store surface or a window plane can have.
pub(crate) fn with_pixels<R>(
    env: &mut Env<'_>,
    run: impl FnOnce(&mut Ext, CtxId, &mut dyn SurfaceMemory) -> Result<R, String>,
) -> Result<R, String> {
    let provider = *env.ext.get::<crate::Provider>();
    let mut low = (provider.memory)(env.cpu);
    if !wide(env.ext) {
        return run(env.ext, env.context, &mut low);
    }
    let mut vm = match env.ext.get_mut::<Wide>().take_vm() {
        Ok(vm) => vm,
        Err(error) => {
            // The window services also run within a call that has the memory.
            let caller = (provider.caller)(env.ext).ok_or(error)?;
            let high = win64::High::Caller(&caller);
            return run(env.ext, env.context, &mut win64::Pixels { low, high });
        }
    };
    let high = win64::High::Lent(&mut vm.memory);
    let result = run(env.ext, env.context, &mut win64::Pixels { low, high });
    env.ext.get_mut::<Wide>().put_vm(vm);
    result
}
