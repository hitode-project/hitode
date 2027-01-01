//! Guest memory and guest calls in the width of the process that loaded the
//! drivers. A handler written over [`ServiceEnv`] serves both i386 and AMD64
//! processes directly against their own [`adv_machine::GuestVm`].
use adv_device::surface::SurfaceMemory;
use adv_machine::layout::PAGE;
use adv_machine::outcome::Resume;
use adv_machine::{CtxId, Ext, ServiceEnv, ServiceOutcome};
use adv_nt::process::{module_base_mem, module_export_mem};
use adv_unix::loader::Libraries;

use crate::win64::{self, Abi, Wide};
use crate::{CallFrame, SLOT, Slots};

/// Whether the process that loaded the drivers is an AMD64 one.
pub(crate) fn wide(ext: &Ext) -> bool {
    ext.try_get::<Wide>().is_some()
}

/// `i386` or `amd64`, whichever the process is.
pub(crate) fn pick<T>(ext: &Ext, i386: T, amd64: T) -> T {
    if wide(ext) { amd64 } else { i386 }
}

/// The `i`th integer argument of the current driver call.
pub(crate) fn arg(env: &ServiceEnv<'_>, i: u32) -> u64 {
    env.ext
        .try_get::<CallFrame>()
        .map_or(0, |frame| frame.args[i as usize])
}

/// The process's PEB.
pub(crate) fn peb(env: &ServiceEnv<'_>) -> u64 {
    env.ext.try_get::<CallFrame>().map_or(0, |frame| frame.peb)
}

/// The calling thread's TEB.
pub(crate) fn teb(env: &ServiceEnv<'_>) -> u64 {
    env.ext.try_get::<CallFrame>().map_or(0, |frame| frame.teb)
}

/// The calling thread's id.
pub(crate) fn thread_id(env: &mut ServiceEnv<'_>) -> Result<u64, String> {
    if env.is_64() {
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

pub(crate) fn read(env: &ServiceEnv<'_>, at: u64, bytes: &mut [u8]) -> Result<(), String> {
    env.mem().read(at, bytes).map_err(|e| e.to_string())
}

pub(crate) fn write(env: &mut ServiceEnv<'_>, at: u64, bytes: &[u8]) -> Result<(), String> {
    env.mem_mut().write(at, bytes).map_err(|e| e.to_string())
}

pub(crate) fn read_u32(env: &ServiceEnv<'_>, at: u64) -> Result<u32, String> {
    let mut bytes = [0; 4];
    read(env, at, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

pub(crate) fn write_u32(env: &mut ServiceEnv<'_>, at: u64, value: u32) -> Result<(), String> {
    write(env, at, &value.to_le_bytes())
}

/// A pointer, handle or other pointer-sized field.
pub(crate) fn read_pointer(env: &ServiceEnv<'_>, at: u64) -> Result<u64, String> {
    if !env.is_64() {
        return read_u32(env, at).map(u64::from);
    }
    let mut bytes = [0; 8];
    read(env, at, &mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

pub(crate) fn write_pointer(env: &mut ServiceEnv<'_>, at: u64, value: u64) -> Result<(), String> {
    if env.is_64() {
        write(env, at, &value.to_le_bytes())
    } else {
        write_u32(env, at, narrow(value)?)
    }
}

pub(crate) fn write_words(env: &mut ServiceEnv<'_>, at: u64, words: &[u32]) -> Result<(), String> {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    write(env, at, &bytes)
}

/// Fields of a structure at `at`, each a pointer or a 32-bit word at its offset.
pub(crate) enum Field {
    Word(u32),
    Pointer(u64),
}

pub(crate) fn write_fields(
    env: &mut ServiceEnv<'_>,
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

pub(crate) fn fill(env: &mut ServiceEnv<'_>, at: u64, value: u8, len: usize) -> Result<(), String> {
    env.mem_mut()
        .fill(at, value, len)
        .map_err(|e| e.to_string())
}

/// Zeroed page-aligned memory the guest keeps, such as pixels it draws into.
/// In an AMD64 process it lies above 4 GiB.
pub(crate) fn alloc(env: &mut ServiceEnv<'_>, bytes: u32) -> Result<u64, String> {
    env.vm
        .alloc_storage(bytes.max(1), PAGE)
        .map_err(|e| e.to_string())
}

/// Zeroed memory at an address both widths can hold in 32 bits, for the
/// parameters of calls the driver makes.
pub(crate) fn alloc_low(env: &mut ServiceEnv<'_>, bytes: u32) -> Result<u32, String> {
    env.vm.alloc_low(bytes.max(1)).map_err(|e| e.to_string())
}

pub(crate) fn free(env: &mut ServiceEnv<'_>, at: u64) -> Result<(), String> {
    env.vm.free_storage(at);
    Ok(())
}

/// A 64-byte block for a call's parameters. See [`crate::slot`].
pub(crate) fn slot(env: &mut ServiceEnv<'_>) -> Result<u32, String> {
    if let Some(slot) = env.ext.get_or_default::<Slots>().0.pop() {
        return Ok(slot);
    }
    let page = env.vm.alloc_low(PAGE).map_err(|e| e.to_string())?;
    let slots = &mut env.ext.get_mut::<Slots>().0;
    slots.extend((1..PAGE / SLOT).map(|index| page + index * SLOT));
    Ok(page)
}

pub(crate) fn free_slot(env: &mut ServiceEnv<'_>, slot: u32) {
    env.ext.get_or_default::<Slots>().0.push(slot);
}

/// A guest function and the convention it takes its arguments in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub address: u64,
    pub abi: Abi,
}

/// The export `name` of the loaded system module `module`.
pub(crate) fn export(env: &ServiceEnv<'_>, module: &str, name: &str) -> Option<Target> {
    module_named(env, module).and_then(|base| export_at(env, base, name))
}

pub(crate) fn module_named(env: &ServiceEnv<'_>, module: &str) -> Option<u64> {
    if env.is_64() {
        win64::module_base_mem(env.mem(), peb(env), module)
    } else {
        // DirectX can request a user32 call outside a driver CallFrame.
        module_base_mem(env.mem(), env.services.peb, module).map(u64::from)
    }
}

pub(crate) fn export_at(env: &ServiceEnv<'_>, base: u64, name: &str) -> Option<Target> {
    let address = if env.is_64() {
        win64::module_export_mem(env.mem(), base, name)?
    } else {
        module_export_mem(env.mem(), narrow(base).ok()?, name)?.into()
    };
    Some(Target {
        address,
        abi: Abi::Windows,
    })
}

/// win32u.so's export `name`, which the driver calls as its Unix side would.
pub(crate) fn win32u(env: &ServiceEnv<'_>, name: &str) -> Result<Target, String> {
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
    _env: &mut ServiceEnv<'_>,
    target: Target,
    args: impl IntoIterator<Item = A>,
    then: impl FnOnce(&mut ServiceEnv<'_>, Resume) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let args: Vec<u64> = args.into_iter().map(Into::into).collect();
    ServiceOutcome::call(target.address, target.abi, args, then)
}

/// The whole result of the guest call that just returned.
pub(crate) fn returned(env: &ServiceEnv<'_>, resume: Resume) -> u64 {
    if env.is_64() {
        env.ext
            .try_get::<CallFrame>()
            .map_or_else(|| u64::from(resume.value()), |frame| frame.result)
    } else {
        resume.value().into()
    }
}

/// Tell the scheduler that throttles idle polling about work.
pub(crate) fn poll_work(env: &mut ServiceEnv<'_>) {
    env.services.note_poll_work();
}

/// Run `run` directly over the current guest's memory.
pub(crate) fn with_pixels<R>(
    env: &mut ServiceEnv<'_>,
    run: impl FnOnce(&mut Ext, CtxId, &mut dyn SurfaceMemory) -> Result<R, String>,
) -> Result<R, String> {
    let mut memory = crate::surface_memory(env.vm.mem_mut());
    run(env.ext, env.context, &mut memory)
}
