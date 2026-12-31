//! Process startup, what Wine's ntdll.so does before the first instruction
//! of ntdll.dll runs (`start_main_thread` and `init_syscall_frame`), and
//! process exit.
//!
//! ntdll.dll is mapped at its preferred base and its dispatcher pointers are
//! bound to the platform's thunks. The main thread starts in
//! `LdrInitializeThunk` with the CONTEXT that `NtContinue` later resumes at
//! `RtlUserThreadStart`, as in Wine.

#[path = "arch/amd64/process.rs"]
pub mod amd64;
pub(crate) mod creation;
mod desktop_tls;
pub use desktop_tls::init_desktop_tls;
pub mod signals;
pub(crate) use creation::respawn;
pub use creation::{Child, Children};

use std::collections::HashMap;
use std::path::Path;

use adv_cpu::backend::{ArchitecturalState, Backend, Guest, GuestExt, MemFault};
use adv_cpu::{GuestMem, GuestMemExt, PROCESSOR_MASK, PROCESSORS};
use adv_machine::layout::{DEFAULT_STACK, PAGE, teb};
use adv_machine::{CtxId, Env, Machine, Sys};
use adv_pe::{ExportTarget, Pe, PeError};

use crate::environment::Environment;
use crate::file::{self, Files};
use crate::memory::{self, Kind, Memory, PAGE_GUARD_READWRITE, PAGE_READWRITE};
use crate::params::{self, Startup};
use crate::protocol::{InitProcessDoneRequest, TerminateProcessRequest};
use crate::section::{self, View};
use crate::server::{self, Connection, FirstThread, Link, Progress};
use crate::{
    context, debug, dispatch, exception, image, kuser, nls, registry, status, system, win32k,
};

/// An i386 process with a paired native PEB on a Win64 server.
pub(crate) struct Wow64;

/// TEB.WOW32Reserved: stubs that cannot reach the dispatcher pointer call
/// through this field.
const TEB_SYSCALL_DISPATCHER: u32 = 0xc0;
/// TEB.ActivationContextStack, its FrameListCache, and the pointer to it.
const TEB_ACTIVATION_CONTEXT_STACK: u32 = 0x184;
const TEB_ACTIVATION_FRAME_LIST: u32 = 0x188;
const TEB_ACTIVATION_CONTEXT_STACK_POINTER: u32 = 0x1a8;
/// TEB.StaticUnicodeString and the 261 characters of its buffer.
const TEB_STATIC_UNICODE_STRING: u32 = 0xbf8;
const TEB_STATIC_UNICODE_BUFFER: u32 = 0xc00;
const STATIC_UNICODE_BUFFER_SIZE: u32 = 261 * 2;
/// A thread's TEB and the debug buffers ntdll.dll keeps after it.
const TEB_PAGES: u32 = 2;
/// The process block holds the PEB and the debug channel table ntdll.dll
/// reads at `PEB + PAGE`.
const BLOCK_SIZE: u32 = 2 * PAGE;

const VER_PLATFORM_WIN32_NT: u32 = 2;

/// PEB fields (i386) the platform sets, as Wine's `init_peb` and
/// `load_global_options` do.
mod peb {
    pub const IMAGE_BASE_ADDRESS: u32 = 0x08;
    pub const LDR: u32 = 0x0c;
    pub const PROCESS_PARAMETERS: u32 = 0x10;
    pub const API_SET_MAP: u32 = 0x38;
    pub const NUMBER_OF_PROCESSORS: u32 = 0x64;
    pub const HEAP_SEGMENT_RESERVE: u32 = 0x78;
    pub const HEAP_SEGMENT_COMMIT: u32 = 0x7c;
    pub const HEAP_DECOMMIT_TOTAL_FREE_THRESHOLD: u32 = 0x80;
    pub const HEAP_DECOMMIT_FREE_BLOCK_THRESHOLD: u32 = 0x84;
    pub const OS_MAJOR_VERSION: u32 = 0xa4;
    pub const OS_MINOR_VERSION: u32 = 0xa8;
    /// With OSCSDVersion, zero, in its high half.
    pub const OS_BUILD_NUMBER: u32 = 0xac;
    pub const OS_PLATFORM_ID: u32 = 0xb0;
    pub const IMAGE_SUBSYSTEM: u32 = 0xb4;
    pub const IMAGE_SUBSYSTEM_MAJOR: u32 = 0xb8;
    pub const IMAGE_SUBSYSTEM_MINOR: u32 = 0xbc;
    pub const ACTIVE_PROCESS_AFFINITY_MASK: u32 = 0xc0;
    pub const SESSION_ID: u32 = 0x1d4;
}

/// PEB_LDR_DATA and LDR_DATA_TABLE_ENTRY fields (i386) that ntdll's loader keeps.
mod ldr {
    pub const IN_LOAD_ORDER: u32 = 0x0c;
    pub const DLL_BASE: u32 = 0x18;
    pub const FULL_DLL_NAME: u32 = 0x24;
    pub const BASE_DLL_NAME: u32 = 0x2c;
    pub const TLS_INDEX: u32 = 0x3a;
}

fn is_system_module_path(full: &str, name: &str) -> bool {
    let normalized: String = full
        .chars()
        .map(|c| {
            if c == '/' {
                '\\'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    let suffix = name.to_ascii_lowercase();
    let Some(dir) = normalized.strip_suffix(&suffix) else {
        return false;
    };
    dir.ends_with("\\windows\\system32\\") || dir.ends_with("\\windows\\syswow64\\")
}

/// The base of the loaded module `name` (case-insensitive), from the PEB's
/// load-order list as Wine's loader keeps it. When both a game-local proxy DLL
/// and the system image share a base name, prefer the system image.
pub fn module_base(cpu: &dyn Guest, peb: u32, name: &str) -> Option<u32> {
    let head = cpu.read_u32(peb + peb::LDR).ok()? + ldr::IN_LOAD_ORDER;
    let mut entry = cpu.read_u32(head).ok()?;
    let mut fallback = None;
    // The list is bounded by the address space; a cycle that misses the
    // head ends at the bound.
    for _ in 0..65536 {
        if entry == head {
            break;
        }
        if read_unicode_string(cpu, entry + ldr::BASE_DLL_NAME)?.eq_ignore_ascii_case(name) {
            let base = cpu.read_u32(entry + ldr::DLL_BASE).ok()?;
            if read_unicode_string(cpu, entry + ldr::FULL_DLL_NAME)
                .is_some_and(|full| is_system_module_path(&full, name))
            {
                return Some(base);
            }
            fallback.get_or_insert(base);
        }
        entry = cpu.read_u32(entry).ok()?;
    }
    fallback
}

/// Architecture-neutral 32-bit [`module_base`] over [`GuestMem`].
pub fn module_base_mem(mem: &dyn GuestMem, peb: u32, name: &str) -> Option<u32> {
    let head = mem
        .read_u32(u64::from(peb) + u64::from(peb::LDR))
        .ok()?
        .checked_add(ldr::IN_LOAD_ORDER)?;
    let mut entry = mem.read_u32(u64::from(head)).ok()?;
    let mut fallback = None;
    for _ in 0..65536 {
        if entry == head {
            break;
        }
        if read_unicode_string_mem(mem, entry.checked_add(ldr::BASE_DLL_NAME)?)?
            .eq_ignore_ascii_case(name)
        {
            let base = mem
                .read_u32(u64::from(entry.checked_add(ldr::DLL_BASE)?))
                .ok()?;
            if read_unicode_string_mem(mem, entry.checked_add(ldr::FULL_DLL_NAME)?)
                .is_some_and(|full| is_system_module_path(&full, name))
            {
                return Some(base);
            }
            fallback.get_or_insert(base);
        }
        entry = mem.read_u32(u64::from(entry)).ok()?;
    }
    fallback
}

/// Architecture-neutral 32-bit [`module_export`] over [`GuestMem`].
pub fn module_export_mem(mem: &dyn GuestMem, base: u32, name: &str) -> Option<u32> {
    let nt = base.checked_add(mem.read_u32(u64::from(base) + 0x3c).ok()?)?;
    let (rva, size) = (
        mem.read_u32(u64::from(nt) + 0x78).ok()?,
        mem.read_u32(u64::from(nt) + 0x7c).ok()?,
    );
    let directory = base.checked_add(rva)?;
    let count = mem.read_u32(u64::from(directory) + 0x18).ok()?;
    let [functions, names, ordinals] = [0x1c, 0x20, 0x24].map(|at| {
        mem.read_u32(u64::from(directory) + at)
            .map_or(0, |rva| base.wrapping_add(rva))
    });
    let mut wanted = name.as_bytes().to_vec();
    wanted.push(0);
    let mut text = vec![0; wanted.len()];
    let (mut low, mut high) = (0, count);
    while low < high {
        let index = low + (high - low) / 2;
        let name_rva = mem.read_u32(u64::from(names) + 4 * u64::from(index)).ok()?;
        mem.read(u64::from(base) + u64::from(name_rva), &mut text)
            .ok()?;
        match text.as_slice().cmp(&wanted) {
            std::cmp::Ordering::Less => low = index + 1,
            std::cmp::Ordering::Greater => high = index,
            std::cmp::Ordering::Equal => {
                let ordinal = u32::from(
                    mem.read_u16(u64::from(ordinals) + 2 * u64::from(index))
                        .ok()?,
                );
                let target = mem
                    .read_u32(u64::from(functions) + 4 * u64::from(ordinal))
                    .ok()?;
                return (!(rva..rva.checked_add(size)?).contains(&target))
                    .then_some(base.wrapping_add(target));
            }
        }
    }
    None
}

fn read_unicode_string_mem(mem: &dyn GuestMem, at: u32) -> Option<String> {
    let length = usize::from(mem.read_u16(u64::from(at)).ok()?);
    let buffer = mem.read_u32(u64::from(at) + 4).ok()?;
    let mut bytes = vec![0; length];
    mem.read(u64::from(buffer), &mut bytes).ok()?;
    let (units, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = units.iter().map(|&unit| u16::from_le_bytes(unit)).collect();
    Some(String::from_utf16_lossy(&units))
}

/// A PE image in Wine's loader-owned load-order list.
pub struct LoadedModule {
    pub base: u32,
    pub size: u32,
    pub name: String,
}

/// Observe Wine's loaded PE images without running guest code.
pub fn loaded_modules(cpu: &dyn Guest, peb: u32) -> Result<Vec<LoadedModule>, String> {
    let read = |at| cpu.read_u32(at).map_err(|e| e.to_string());
    let mut modules = Vec::new();
    for entry in loader_entries(cpu, peb)? {
        modules.push(LoadedModule {
            base: read(entry + ldr::DLL_BASE)?,
            size: read(entry + 0x20)?, // LDR_DATA_TABLE_ENTRY.SizeOfImage
            name: read_unicode_string(cpu, entry + ldr::BASE_DLL_NAME)
                .ok_or("unreadable loader module name")?,
        });
    }
    Ok(modules)
}

fn loader_entries(cpu: &dyn Guest, peb: u32) -> Result<Vec<u32>, String> {
    let read = |at| cpu.read_u32(at).map_err(|e| e.to_string());
    let loader = read(peb + peb::LDR)?;
    if loader == 0 {
        return Ok(Vec::new());
    }
    let head = loader
        .checked_add(ldr::IN_LOAD_ORDER)
        .ok_or("invalid loader address")?;
    let mut entry = read(head)?;
    let mut entries = Vec::new();
    // As module_base: reads of guest-owned lists must be bounded.
    for _ in 0..65536 {
        if entry == head {
            return Ok(entries);
        }
        entry
            .checked_add(ldr::TLS_INDEX + 1)
            .ok_or("invalid loader entry")?;
        entries.push(entry);
        entry = read(entry)?;
    }
    Err("Wine loader list did not terminate".into())
}

/// The address of the named export of the image mapped at `base`, if it
/// exports the name and does not forward it.
pub fn module_export(cpu: &dyn Guest, base: u32, name: &str) -> Option<u32> {
    let nt = base + cpu.read_u32(base + 0x3c).ok()?;
    // The export directory and its size, in the PE32 optional header.
    let (rva, size) = (cpu.read_u32(nt + 0x78).ok()?, cpu.read_u32(nt + 0x7c).ok()?);
    let directory = base + rva;
    let count = cpu.read_u32(directory + 0x18).ok()?;
    let [functions, names, ordinals] =
        [0x1c, 0x20, 0x24].map(|at| cpu.read_u32(directory + at).map_or(0, |rva| base + rva));
    // The name table is sorted, and the loader binary-searches it. Comparing
    // the guest bytes with the name and its terminator orders C strings.
    let mut wanted = name.as_bytes().to_vec();
    wanted.push(0);
    let mut text = vec![0; wanted.len()];
    let (mut low, mut high) = (0, count);
    while low < high {
        let index = low + (high - low) / 2;
        cpu.read(base + cpu.read_u32(names + 4 * index).ok()?, &mut text)
            .ok()?;
        match text.as_slice().cmp(&wanted) {
            std::cmp::Ordering::Less => low = index + 1,
            std::cmp::Ordering::Greater => high = index,
            std::cmp::Ordering::Equal => {
                let ordinal = u32::from(cpu.read_u16(ordinals + 2 * index).ok()?);
                let target = cpu.read_u32(functions + 4 * ordinal).ok()?;
                return (!(rva..rva + size).contains(&target)).then_some(base + target);
            }
        }
    }
    None
}

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const SYNCHRONIZE: u32 = 0x10_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_DELETE: u32 = 4;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
/// STANDARD_RIGHTS_REQUIRED, SECTION_QUERY, SECTION_MAP_READ and
/// SECTION_MAP_EXECUTE, as Wine opens images.
const SECTION_ACCESS: u32 = 0xf_0000 | 1 | 4 | 8;
const SEC_IMAGE: u32 = 0x100_0000;
const IMAGE_FILE_DLL: u16 = 0x2000;

/// x87 control word and MXCSR of a new thread.
const FPU_CONTROL: u16 = 0x27f;
const MXCSR: u32 = 0x1f80;
const EFLAGS: u32 = 0x202;
/// The stack space `init_syscall_frame` leaves above the start ESP.
const STACK_TOP_RESERVE: u32 = 16;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ntdll.dll: {0}")]
    Pe(#[from] PeError),
    #[error("ntdll.dll: {0}")]
    Image(#[from] image::Error),
    #[error("ntdll.dll exports no {0}")]
    Export(&'static str),
    #[error("no address space for the process block")]
    AddressSpace,
    #[error(transparent)]
    Memory(#[from] MemFault),
    #[error("{0}")]
    Context(String),
    #[error("server: {0}")]
    Server(#[from] server::Error),
    #[error("{0} failed with status {1:#x}")]
    Status(&'static str, u32),
}

/// The mapped ntdll.dll. The process keeps a copy, where the Unix side
/// finds the exports it shares with ntdll.so.
#[derive(Clone)]
pub struct Ntdll {
    pub base: u32,
    exports: HashMap<String, u32>,
}

impl Ntdll {
    /// The address of a named export that is not forwarded.
    pub fn export(&self, name: &'static str) -> Result<u32, Error> {
        self.exports.get(name).copied().ok_or(Error::Export(name))
    }

    /// The address of the named export, if it is one and not forwarded.
    pub fn get(&self, name: &str) -> Option<u32> {
        self.exports.get(name).copied()
    }
}

pub struct Process {
    pub ntdll: Ntdll,
    pub peb: u32,
    pub main: CtxId,
    /// The process and main thread as the server registered them.
    pub thread: FirstThread,
}

/// API set contracts a device front hosts in place of Wine's default module.
/// Each contract omits its last version number, which the loader ignores.
pub struct ApiSetHost(pub &'static [(&'static str, &'static str)]);

impl ApiSetHost {
    fn apply(&self, map: &mut Vec<u8>) -> Result<(), Error> {
        for &(contract, host) in self.0 {
            Self::apply_one(map, contract, host).ok_or_else(|| {
                Error::Context(format!(
                    "apisetschema.dll has no replaceable host for {contract}"
                ))
            })?;
        }
        Ok(())
    }

    fn apply_one(map: &mut Vec<u8>, contract: &str, host: &str) -> Option<()> {
        let field =
            |at: usize| Some(u32::from_le_bytes(map.get(at..at + 4)?.try_into().ok()?) as usize);
        let wide = |name: &str| {
            name.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let contract = wide(contract);
        let entries = field(16)?;
        for i in 0..field(12)? {
            let entry = entries + 24 * i;
            let start = field(entry + 4)?;
            // As Wine's `get_apiset_entry`: compare only the hashed part.
            if map.get(start..start + field(entry + 12)?)? != contract {
                continue;
            }
            let value = field(entry + 16)?;
            // Preserve importer-specific overrides and shared string storage.
            if field(entry + 20)? != 1 || field(value + 8)? != 0 {
                return None;
            }
            let host = wide(host);
            let offset = map.len() as u32;
            let slot = map.get_mut(value + 12..value + 20)?;
            slot[..4].copy_from_slice(&offset.to_le_bytes());
            slot[4..].copy_from_slice(&(host.len() as u32).to_le_bytes());
            map.extend(host);
            let size = map.len() as u32;
            map[4..8].copy_from_slice(&size.to_le_bytes());
            return Some(());
        }
        None
    }
}

/// Connects to the server at `socket`, maps ntdll.dll and prepares the main
/// thread, which runs once the machine does. `machine` must use
/// [`dispatch::Platform`]; `apisets` is Wine's apisetschema.dll; `prefix` is the Wine prefix whose drives the
/// process sees; `progress` runs the server whenever the process waits for
/// it.
/// apisetschema.dll's `.apiset` section, when it holds a version 6 map.
fn api_set_map(dll: &[u8]) -> Result<&[u8], Error> {
    let pe =
        Pe::parse(dll).map_err(|error| Error::Context(format!("apisetschema.dll: {error}")))?;
    api_set_section(dll, &pe.sections)
}

fn api_set_section<'a>(dll: &'a [u8], sections: &[adv_pe::Section]) -> Result<&'a [u8], Error> {
    let invalid = || Error::Context("apisetschema.dll holds no API set map".into());
    let section = sections
        .iter()
        .find(|section| section.name == ".apiset")
        .ok_or_else(invalid)?;
    let start = section.raw_offset as usize;
    let map = dll
        .get(start..start + section.virtual_size as usize)
        .ok_or_else(invalid)?;
    let field = |offset: usize| u32::from_le_bytes(map[offset..offset + 4].try_into().unwrap());
    if map.len() < 8 || field(0) != 6 || field(4) as usize > map.len() {
        return Err(invalid());
    }
    Ok(map)
}

fn main_section(env: &mut impl crate::host::Caller, image: &str) -> Result<u32, status::Error> {
    let name: Vec<u16> = format!(r"\??\{image}").encode_utf16().collect();
    let file = file::open_path(
        env,
        name,
        GENERIC_READ | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_DELETE,
        FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE,
    )?;
    let mapping = section::create_mapping(
        env,
        SECTION_ACCESS,
        None,
        0,
        memory::PAGE_EXECUTE_READ,
        SEC_IMAGE,
        file,
    );
    server::close(env, file)?;
    Ok(mapping?.0)
}

/// Maps the main image as Wine's `load_main_exe` does: through a section of
/// the file, so the server knows the process's image. `hold` is the image's
/// preferred range, held until the view is placed so that nothing opening
/// the file allocates there first.
fn load_main_image(env: &mut Env<'_>, image: &str, hold: Option<u32>) -> Result<View, Error> {
    let failed = |what: &str, error: status::Error| match error {
        status::Error::Status(code) => Error::Status("main image", code),
        status::Error::Unsupported(reason) => Error::Context(format!("{what}: {reason}")),
    };
    let mapping = main_section(env, image).map_err(|error| failed("main image section", error))?;
    if let Some(base) = hold {
        env.sys.vm.release_reservation(base);
    }
    let view = match section::image_machine(env, mapping) {
        Ok(section::MACHINE_AMD64) => Err(status::INVALID_IMAGE_WIN_64.into()),
        _ => section::map_image(env, mapping),
    };
    server::close(env, mapping).map_err(|error| failed("main image", error))?;
    let view = view.map_err(|error| failed("main image view", error))?;
    if view.info.image_charact & IMAGE_FILE_DLL != 0 {
        return Err(Error::Status("main image", status::INVALID_IMAGE_FORMAT));
    }
    Ok(view)
}

/// The main image's preferred range and its thread's stack size, as Wine's
/// `virtual_alloc_thread_stack` sizes it: the image's reserve, and no less
/// than the default. The thread exists before the image is mapped, so its
/// file is read through the prefix.
fn main_image_layout(
    prefix: &Path,
    image: &str,
    mounts: Option<&file::volume::Mounts>,
) -> (Option<(u32, u32)>, u32) {
    use std::os::fd::AsRawFd;
    let devices = prefix.join("dosdevices");
    let name: Vec<u16> = format!(r"\??\{image}").encode_utf16().collect();
    let mounts = mounts.cloned().unwrap_or_default();
    let lookup = mounts
        .lookup(&devices, &name)
        .unwrap_or_else(|| crate::path::lookup(&devices, &name));
    let pe = match lookup {
        Ok(crate::path::Lookup::Found(host)) => file::bundled::open(&host)
            .ok()
            .and_then(|file| file::volume::read_all(&mounts, file.as_raw_fd()).ok())
            .and_then(|bytes| Pe::parse(&bytes).ok()),
        _ => None,
    };
    let range = pe.as_ref().map(|pe| (pe.image_base, pe.size_of_image));
    let stack = pe.map_or(0, |pe| pe.stack_reserve).max(DEFAULT_STACK);
    (range, stack)
}

pub(crate) const DISPLAY_DEVICE: &str = r"\Registry\Machine\System\CurrentControlSet\Control\Video\{00000000-0000-0000-0000-000000000000}\0000";

pub fn start<B: Backend>(
    machine: &mut Machine<B>,
    ntdll: &[u8],
    apisets: &[u8],
    startup: &Startup<'_>,
    prefix: &Path,
    socket: &Path,
    mut progress: Box<dyn Progress>,
) -> Result<Process, Error> {
    // Connecting needs the server to run; `progress` drives it.
    let time = server::Time::now(&mut machine.sys.clock);
    let (connection, registered) = Connection::connect(socket, &mut *progress, time)?;
    start_connected(
        machine,
        ntdll,
        apisets,
        startup,
        prefix,
        progress,
        (connection, registered),
    )
}

pub fn start_connected<B: Backend>(
    machine: &mut Machine<B>,
    ntdll: &[u8],
    apisets: &[u8],
    startup: &Startup<'_>,
    prefix: &Path,
    progress: Box<dyn Progress>,
    (connection, registered): (Connection, FirstThread),
) -> Result<Process, Error> {
    let time = server::Time::now(&mut machine.sys.clock);
    machine.sys.pid = registered.pid;
    let wow64 = registered.machines.first() == Some(&section::MACHINE_AMD64);
    if wow64 {
        machine.ext.insert(Wow64);
        machine
            .ext
            .get_or_default::<file::volume::Mounts>()
            .enable_wow64();
    }
    let pe = Pe::parse(ntdll)?;
    let base = pe.image_base;
    let mut memory = Memory::default();
    image::map(
        &mut machine.cpu,
        &mut machine.sys.vm,
        &mut memory,
        &pe,
        base,
    )?;
    crate::hotpatch::register(&mut machine.cpu, &mut machine.ext, base, ntdll, &pe);
    let exports = pe
        .exports()?
        .into_iter()
        .filter_map(|export| match (export.name, export.target) {
            (Some(name), ExportTarget::Rva(rva)) => Some((name, base + rva)),
            _ => None,
        })
        .collect();
    let ntdll = Ntdll { base, exports };

    let syscall = machine.resolve_import(dispatch::MODULE, dispatch::SYSCALL)?;
    let unix_call = machine.resolve_import(dispatch::MODULE, dispatch::UNIX_CALL)?;
    machine
        .cpu
        .write_u32(ntdll.export(dispatch::SYSCALL)?, syscall)?;
    machine
        .cpu
        .write_u32(ntdll.export(dispatch::UNIX_CALL)?, unix_call)?;
    // ntdll.dll only passes it back to the dispatcher.
    machine.cpu.write(
        ntdll.export("__wine_unixlib_handle")?,
        &u64::from(dispatch::NTDLL_UNIXLIB).to_le_bytes(),
    )?;

    // Windows maps the main image when it creates the process, before any
    // allocation. Its range stays held until the image is mapped there, so
    // bottom-up allocations fill around it as they do on Windows.
    let (image_range, stack_size) = main_image_layout(
        prefix,
        startup.image,
        machine.ext.try_get::<file::volume::Mounts>(),
    );
    let image_hold = image_range
        .filter(|&(base, size)| machine.sys.vm.reserve_at(base, size))
        .map(|(base, _)| base);
    // The server addresses the native PEB and derives PEB32 one page later.
    let native_page = if wow64 { PAGE } else { 0 };
    let block = memory::allocate_committed(
        &mut machine.cpu,
        &mut machine.sys.vm,
        &mut memory,
        BLOCK_SIZE + native_page,
    )
    .ok_or(Error::AddressSpace)?;
    // Zeroed, the debug channel table is empty and every channel is off.
    let peb = block + native_page;
    machine.sys.peb = peb;
    let app_name = startup.image.rsplit(['\\', '/']).next().unwrap_or_default();
    machine.cpu.write(
        peb + PAGE,
        &debug::table(startup.debug, app_name, PAGE as usize),
    )?;
    let (major, minor, build) = startup.profile.windows.version();
    for (offset, value) in [
        (peb::NUMBER_OF_PROCESSORS, PROCESSORS),
        (peb::ACTIVE_PROCESS_AFFINITY_MASK, PROCESSOR_MASK),
        (peb::HEAP_SEGMENT_RESERVE, 0x10_0000),
        (peb::HEAP_SEGMENT_COMMIT, 0x1_0000),
        (peb::HEAP_DECOMMIT_TOTAL_FREE_THRESHOLD, 0x1_0000),
        (peb::HEAP_DECOMMIT_FREE_BLOCK_THRESHOLD, 0x1000),
        (peb::OS_MAJOR_VERSION, major),
        (peb::OS_MINOR_VERSION, minor),
        (peb::OS_BUILD_NUMBER, build),
        (peb::OS_PLATFORM_ID, VER_PLATFORM_WIN32_NT),
        (peb::SESSION_ID, registered.session_id),
    ] {
        machine.cpu.write_u32(peb + offset, value)?;
    }
    // As Wine's `load_apiset_dll`: the map that resolves `api-ms-win-*`
    // names, which holds offsets from its own start.
    let mut map = api_set_map(apisets)?.to_vec();
    if let Some(hosts) = machine.ext.try_get::<ApiSetHost>() {
        hosts.apply(&mut map)?;
    }
    let at = memory::allocate_committed(
        &mut machine.cpu,
        &mut machine.sys.vm,
        &mut memory,
        map.len() as u32,
    )
    .ok_or(Error::AddressSpace)?;
    machine.cpu.write(at, &map)?;
    machine.cpu.write_u32(peb + peb::API_SET_MAP, at)?;

    // ntdll.dll keeps each thread's debug buffers after its TEB.
    machine.sys.teb_pages = TEB_PAGES;
    machine.sys.loader_manages_tls = true;
    let ldr_initialize_thunk = ntdll.export("LdrInitializeThunk")?;
    let main = new_context(
        &mut machine.cpu,
        &mut machine.sys,
        &mut memory,
        ldr_initialize_thunk,
        syscall,
        registered.tid,
        stack_size,
    )?;
    let teb = machine.sys.contexts[main as usize].teb;
    machine.ext.insert(memory);
    let features = machine.cpu.cpuid_features();
    kuser::map(
        &mut machine.cpu,
        features,
        system::physical_pages(),
        startup.profile.windows,
    )?;
    debug_assert_eq!(machine.cpu.read_u32(teb + teb::PEB)?, peb);

    let region = startup.profile.region.unwrap_or(startup.locale);
    nls::set_locales(&mut machine.ext, startup.locale, region);
    machine.ext.insert(Files {
        dosdevices: prefix.join("dosdevices"),
    });
    machine.ext.insert(Link::new(
        connection,
        progress,
        time,
        main,
        registered.tid,
        &mut machine.sys,
    ));
    machine.ext.insert(ntdll.clone());
    machine.ext.insert(win32k::Dispatcher(
        ntdll.export("KiUserCallbackDispatcher")?,
    ));
    machine.ext.insert(exception::Dispatchers {
        exception: ntdll.export("KiUserExceptionDispatcher")?,
        apc: ntdll.export("KiUserApcDispatcher")?,
    });
    machine.sys.exception_handler = Some(exception::deliver);
    machine.sys.context_run = Some(kuser::refresh);

    let (view, initial) = machine
        .visit_context(Some(main), |env| {
            let mut handles = [0; 3];
            for (index, (fd, access)) in [
                (startup.stdin, GENERIC_READ),
                (startup.stdout, GENERIC_WRITE),
                (startup.stderr, GENERIC_WRITE),
            ]
            .into_iter()
            .enumerate()
            {
                if let Some(fd) = fd {
                    handles[index] =
                        server::fd_to_handle(env, fd, access | SYNCHRONIZE).map_err(|error| {
                            match error {
                                status::Error::Status(code) => {
                                    Error::Status("standard handle", code)
                                }
                                status::Error::Unsupported(reason) => Error::Context(reason),
                            }
                        })?;
                }
            }
            crate::timezone::select(env, &startup.profile.time_zone, region).map_err(|error| {
                match error {
                    status::Error::Status(code) => Error::Status("time zone", code),
                    status::Error::Unsupported(reason) => Error::Context(reason),
                }
            })?;
            // As Wine's `build_initial_params`, once the server is there.
            let mut environment = Environment::new(startup.environment);
            environment.add_dynamic();
            environment.add_registry(env).map_err(|error| match error {
                status::Error::Status(code) => Error::Status("environment", code),
                status::Error::Unsupported(reason) => Error::Context(reason),
            })?;
            environment.add_overrides(&startup.profile.variables);
            let environment = environment.block();
            let child = if registered.info_size != 0 {
                let mut request = crate::protocol::GetStartupInfoRequest::default();
                let mut bytes = vec![0; registered.info_size as usize];
                let (reply, size) = server::request(env, &mut request, &[], &mut bytes)
                    .map_err(|error| Error::Context(format!("startup info: {error:?}")))?;
                if reply.header.error != 0 {
                    return Err(Error::Status("startup info", reply.header.error));
                }
                bytes.truncate(size);
                Some((bytes, reply.info_size))
            } else {
                None
            };
            let size = child.as_ref().map_or_else(
                || params::size(startup, &environment),
                |(bytes, _)| params::child_size(bytes),
            );
            let _host_size = params::size(startup, &environment);
            let memory = env.ext.get_mut::<Memory>();
            let parameters = memory::allocate_committed(env.cpu, &mut env.sys.vm, memory, size)
                .ok_or(Error::AddressSpace)?;
            env.cpu
                .write_u32(env.sys.peb + peb::PROCESS_PARAMETERS, parameters)?;
            env.cpu.write(
                parameters,
                &match &child {
                    Some((bytes, info_size)) => params::child_block(bytes, *info_size, parameters)?,
                    None => params::build(startup, &environment, parameters, env.sys.pid, handles),
                },
            )?;
            // win32u looks the driver up under the desktop's display
            // device, the null GUID while no explorer names another.
            registry::set_volatile_string(
                env,
                DISPLAY_DEVICE,
                "GraphicsDriver",
                startup.graphics_driver,
            )
            .map_err(|error| match error {
                status::Error::Status(code) => Error::Status("graphics driver", code),
                status::Error::Unsupported(reason) => Error::Context(reason),
            })?;
            if !startup.fonts.is_empty() {
                let fonts = crate::environment::user_key(env)
                    .map(|user| format!(r"{user}\Software\Wine\Fonts"))
                    .and_then(|key| {
                        registry::set_volatile_string(env, &key, "Path", startup.fonts)
                    });
                fonts.map_err(|error| match error {
                    status::Error::Status(code) => Error::Status("font path", code),
                    status::Error::Unsupported(reason) => Error::Context(reason),
                })?;
            }
            crate::file::mount_drives(env).map_err(|error| match error {
                status::Error::Status(code) => Error::Status("drive letters", code),
                status::Error::Unsupported(reason) => Error::Context(reason),
            })?;
            let view = load_main_image(env, startup.image, image_hold)?;
            // Wine's get_initial_console marks a console program started with
            // redirected handles so its children inherit a windowless shell.
            const IMAGE_SUBSYSTEM_WINDOWS_CUI: u32 = 3;
            const CONSOLE_HANDLE_SHELL_NO_WINDOW: u32 = (-4i32) as u32;
            if child.is_none() && view.info.subsystem == IMAGE_SUBSYSTEM_WINDOWS_CUI {
                env.cpu
                    .write_u32(parameters + 0x10, CONSOLE_HANDLE_SHELL_NO_WINDOW)?;
            }
            let state = env
                .cpu
                .capture_architecture()
                .map_err(|error| Error::Context(error.to_string()))?;
            Ok::<_, Error>((view, state))
        })
        .map_err(Error::Context)??;
    for (offset, value) in [
        (peb::IMAGE_BASE_ADDRESS, view.base),
        (peb::IMAGE_SUBSYSTEM, view.info.subsystem),
        (
            peb::IMAGE_SUBSYSTEM_MAJOR,
            u32::from(view.info.subsystem_major),
        ),
        (
            peb::IMAGE_SUBSYSTEM_MINOR,
            u32::from(view.info.subsystem_minor),
        ),
    ] {
        machine.cpu.write_u32(peb + offset, value)?;
    }

    let start = ThreadStart {
        initial,
        ldr_initialize_thunk,
        rtl_user_thread_start: ntdll.export("RtlUserThreadStart")?,
        desktop_entry: machine.ext.try_get::<DesktopThread>().map(|entry| entry.0),
        syscall,
    };
    // The main thread's argument is the PEB.
    write_start_context(
        &mut machine.cpu,
        &machine.sys,
        &start,
        main,
        view.base + view.info.entry_point,
        peb,
    )?;
    machine.ext.insert(start);

    if wow64 {
        // Wine's server addresses PEB64 even when i386 initialized the image.
        for (native, guest) in amd64::PEB_FIELDS {
            let value = machine.cpu.read_u32(peb + guest)?;
            machine.cpu.write_u32(block + native, value)?;
        }
    }

    let mut done = InitProcessDoneRequest {
        teb: u64::from(teb),
        peb: u64::from(block),
        ..Default::default()
    };
    let (reply, _) = machine.ext.get_mut::<Link>().call(
        main,
        Some(&mut machine.cpu),
        &mut done,
        &[],
        &mut [],
    )?;
    if reply.header.error != 0 {
        return Err(Error::Status("init_process_done", reply.header.error));
    }
    if reply.suspend != 0 {
        machine
            .visit_context(Some(main), signals::suspend)
            .map_err(Error::Context)?
            .map_err(|e| Error::Context(format!("suspend: {e:?}")))?;
    }
    Ok(Process {
        ntdll,
        peb,
        main,
        thread: registered,
    })
}

/// What every thread starts from, as Wine's `call_init_thunk` prepares it.
pub struct ThreadStart {
    /// The registers of a thread that has not run, under the start CONTEXT
    /// of every thread.
    initial: ArchitecturalState,
    ldr_initialize_thunk: u32,
    rtl_user_thread_start: u32,
    desktop_entry: Option<u32>,
    /// The system call entry, which each TEB holds.
    syscall: u32,
}

/// Creates the machine context of thread `tid`, which starts in
/// `LdrInitializeThunk` once [`write_start_context`] has written its
/// CONTEXT.
///
/// As Wine's `call_init_thunk`, the start CONTEXT tops the stack, and
/// LdrInitializeThunk(context, 0, 0, 0) is called under it, so the stack
/// ntdll.dll clears before it continues lies below the CONTEXT.
fn new_context(
    cpu: &mut dyn Guest,
    sys: &mut Sys,
    memory: &mut Memory,
    ldr_initialize_thunk: u32,
    syscall: u32,
    tid: u32,
    stack_size: u32,
) -> Result<CtxId, MemFault> {
    let context = sys.spawn(cpu, "thread", ldr_initialize_thunk, &[], stack_size)?;
    if let Err(error) = initialize_context(cpu, sys, memory, context, tid, syscall) {
        sys.terminate_context_stopped(context, status::ACCESS_VIOLATION);
        return Err(error);
    }
    Ok(context)
}

fn initialize_context(
    cpu: &mut dyn Guest,
    sys: &mut Sys,
    memory: &mut Memory,
    context: CtxId,
    tid: u32,
    syscall: u32,
) -> Result<(), MemFault> {
    let thread = &sys.contexts[context as usize];
    let (teb, stack_base, stack_lo) = (thread.teb, thread.stack_hi, thread.stack_lo);
    // The machine's stack: a guard page under the committed pages.
    let stack = stack_lo - PAGE;
    let mut pages = vec![Some(PAGE_READWRITE); ((stack_base - stack) / PAGE) as usize];
    pages[0] = Some(PAGE_GUARD_READWRITE);
    init_teb(cpu, teb, tid, syscall)?;

    let start_context = start_context(stack_base);
    let frame = start_context - 20;
    let return_address = cpu.read_u32(stack_base - STACK_TOP_RESERVE - 4)?;
    for (index, value) in [return_address, start_context, 0, 0, 0]
        .into_iter()
        .enumerate()
    {
        cpu.write_u32(frame + 4 * index as u32, value)?;
    }
    sys.set_start_stack(context, frame);
    memory.insert(stack, Kind::Private, PAGE_READWRITE, pages);
    Ok(())
}

/// Drop per-thread records before the machine reuses the TEB and stack.
pub(crate) fn forget_stack(env: &mut Env<'_>, context: CtxId) {
    let thread = &env.sys.contexts[context as usize];
    let (stack, end) = (thread.stack_lo - PAGE, thread.stack_hi);
    crate::information::forget_tls(env.ext, thread.teb);
    if let Some(memory) = env.ext.try_get_mut::<Memory>() {
        memory.forget(stack, end);
    }
}

fn start_context(stack_base: u32) -> u32 {
    ((stack_base - STACK_TOP_RESERVE) & !3) - context::SIZE as u32
}

/// The user driver's entry for explorer's desktop thread.
pub struct DesktopThread(pub u32);

/// Writes the CONTEXT that LdrInitializeThunk resumes with NtContinue.
fn write_start_context(
    cpu: &mut dyn Guest,
    sys: &Sys,
    start: &ThreadStart,
    context: CtxId,
    entry: u32,
    argument: u32,
) -> Result<(), MemFault> {
    let stack_base = sys.contexts[context as usize].stack_hi;
    let mut state = start.initial.clone();
    state.eip = start.rtl_user_thread_start;
    state.regs = [0; 8];
    state.regs[0] = entry;
    state.regs[3] = argument;
    state.regs[4] = stack_base - STACK_TOP_RESERVE;
    // Explorer keeps the regular loader frame for suspension but enters
    // the driver directly. Application RtlUserThreadStart hooks may need
    // the caller's loader lock. Pass the argument in the reserved stack area.
    if start.desktop_entry == Some(entry) {
        state.eip = entry;
        cpu.write_u32(state.regs[4] + 4, argument)?;
    }
    state.eflags = EFLAGS;
    state.x87.control = FPU_CONTROL;
    state.mxcsr = MXCSR;
    cpu.write(start_context(stack_base), &context::encode(&state))
}

/// Creates thread `tid` of the process, which runs entry(argument) once
/// the loader has attached it.
pub fn create_thread(
    env: &mut Env<'_>,
    tid: u32,
    entry: u32,
    argument: u32,
    stack_size: u32,
) -> Result<CtxId, status::Error> {
    let Env { cpu, sys, ext, .. } = env;
    let start = ext.get::<ThreadStart>();
    let (ldr_initialize_thunk, syscall) = (start.ldr_initialize_thunk, start.syscall);
    let context = sys
        .spawn(
            *cpu,
            "thread",
            ldr_initialize_thunk,
            &[],
            stack_size.max(DEFAULT_STACK),
        )
        .map_err(|_| status::NO_MEMORY)?;
    let initialized = initialize_context(*cpu, sys, ext.get_mut::<Memory>(), context, tid, syscall)
        .and_then(|()| {
            write_start_context(
                *cpu,
                sys,
                ext.get::<ThreadStart>(),
                context,
                entry,
                argument,
            )
        });
    if let Err(error) = initialized {
        forget_stack(env, context);
        env.sys
            .terminate_context_stopped(context, status::ACCESS_VIOLATION);
        return Err(status::Error::Unsupported(format!(
            "thread initialization: {error}"
        )));
    }
    Ok(context)
}

/// The TEB fields Wine's `init_teb` sets beyond the machine's, and the
/// thread's server id and system call entry.
fn init_teb(cpu: &mut dyn Guest, teb: u32, tid: u32, syscall: u32) -> Result<(), MemFault> {
    let frames = teb + TEB_ACTIVATION_FRAME_LIST;
    for (offset, value) in [
        (teb::THREAD_ID, tid),
        (TEB_SYSCALL_DISPATCHER, syscall),
        (
            TEB_ACTIVATION_CONTEXT_STACK_POINTER,
            teb + TEB_ACTIVATION_CONTEXT_STACK,
        ),
        (TEB_ACTIVATION_FRAME_LIST, frames),
        (TEB_ACTIVATION_FRAME_LIST + 4, frames),
        (TEB_STATIC_UNICODE_STRING, STATIC_UNICODE_BUFFER_SIZE << 16),
        (
            TEB_STATIC_UNICODE_STRING + 4,
            teb + TEB_STATIC_UNICODE_BUFFER,
        ),
    ] {
        cpu.write_u32(teb + offset, value)?;
    }
    Ok(())
}

/// What follows once the desktop exists.
pub type Started = Box<dyn FnOnce(&mut Env<'_>) -> adv_machine::Outcome>;

/// Starts explorer's desktop in this process: a thread of its own creates
/// and shows the desktop window and serves its messages, as explorer's
/// desktop thread does. The crate with a user driver installs it.
#[derive(Clone, Copy)]
pub struct Desktop(pub fn(&mut Env<'_>, Started) -> adv_machine::Outcome);

/// `ImagePathName` and `CommandLine` in `RTL_USER_PROCESS_PARAMETERS` (i386).
const PARAMS_IMAGE: u32 = 0x38;
const PARAMS_COMMAND_LINE: u32 = 0x40;

/// NtCreateUserProcess starts a child on the session's server. The runtime
/// creates a separate machine for the child between execution slices.
/// When win32u starts explorer for its desktop, [`Desktop`] first makes the
/// desktop here, which win32u's next request then finds.
pub fn create_user_process(env: &mut Env<'_>, args: &[u32]) -> adv_machine::Outcome {
    let refuse = |_: &mut Env<'_>| adv_machine::Outcome::Return(status::NOT_SUPPORTED);
    let params = args[8];
    let text = |at| read_unicode_string(env.cpu, params + at).unwrap_or_default();
    let desktop = text(PARAMS_IMAGE)
        .to_ascii_lowercase()
        .ends_with("\\explorer.exe")
        && text(PARAMS_COMMAND_LINE).ends_with(" /desktop");
    if desktop && let Some(&Desktop(start)) = env.ext.try_get::<Desktop>() {
        return start(env, Box::new(refuse));
    }
    // Decline Wine's automatic postmortem debugger. Its filter then exits
    // with the original exception status, including the WINE-SRC-6 retry path.
    if auto_debugger(&text(PARAMS_IMAGE), &text(PARAMS_COMMAND_LINE), env.sys.pid) {
        crate::exception::postmortem(env);
        return refuse(env);
    }
    creation::create(env, args)
}

pub(crate) fn auto_debugger(image: &str, command: &str, current: u32) -> bool {
    image.to_ascii_lowercase().ends_with("\\winedbg.exe")
        && command.rsplit_once(" --auto ").is_some_and(|(_, args)| {
            let mut fields = args.split_ascii_whitespace();
            fields.next().and_then(|s| s.parse::<u32>().ok()) == Some(current)
                && fields.next().is_some_and(|s| s.parse::<i32>().is_ok())
                && fields.next().is_none()
        })
}

fn read_unicode_string(cpu: &dyn Guest, at: u32) -> Option<String> {
    let length = usize::from(cpu.read_u16(at).ok()?);
    let buffer = cpu.read_u32(at + 4).ok()?;
    let mut bytes = vec![0; length];
    cpu.read(buffer, &mut bytes).ok()?;
    let (units, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = units.iter().map(|&unit| u16::from_le_bytes(unit)).collect();
    Some(String::from_utf16_lossy(&units))
}

/// NtTerminateProcess(process, exit_code): ntdll.dll first ends the other
/// threads (process 0), then the process itself.
pub fn terminate(env: &mut Env<'_>, args: &[u32]) -> adv_machine::Outcome {
    let &[process, exit_code] = args else {
        unreachable!()
    };
    // A crash ends the process with its exception code. When the crash may
    // come from a hook that refused INT3 slack, a copy runs (WINE-SRC-6).
    if process == memory::CURRENT_PROCESS
        && exit_code >= 0xc000_0000
        && crate::hotpatch::respawn(env)
    {
        return adv_machine::Outcome::host_request(move |env| {
            terminate(env, &[process, exit_code])
        });
    }
    let mut request = TerminateProcessRequest {
        handle: process,
        exit_code: exit_code as i32,
        ..Default::default()
    };
    let reply = match server::request(env, &mut request, &[], &mut []) {
        Ok((reply, _)) => reply,
        Err(error) => return status::finish(Err(error)),
    };
    if reply.self_ == 0 {
        return adv_machine::Outcome::Return(reply.header.error);
    }
    if process == 0 {
        // The server has killed every thread but the caller's; their
        // contexts end where they stand, as `terminate_thread` ends one.
        let others: Vec<_> = (0..env.sys.contexts.len() as u32)
            .filter(|&context| {
                context != env.context && !env.sys.contexts[context as usize].is_done()
            })
            .collect();
        for context in others {
            server::end_thread(env, context);
            env.sys.terminate_context(context, exit_code);
        }
        return adv_machine::Outcome::Return(reply.header.error);
    }
    adv_machine::Outcome::ExitProcess(exit_code)
}

/// NtSuspendProcess(process)
pub fn suspend(env: &mut Env<'_>, args: &[u32]) -> adv_machine::Outcome {
    status::finish((|| {
        let mut request = crate::protocol::SuspendProcessRequest {
            handle: args[0],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        Ok(())
    })())
}

/// NtResumeProcess(process)
pub fn resume(env: &mut Env<'_>, args: &[u32]) -> adv_machine::Outcome {
    status::finish((|| {
        let mut request = crate::protocol::ResumeProcessRequest {
            handle: args[0],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        Ok(())
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{CURRENT_PROCESS, MEM_COMMIT, MEM_RESERVE};
    use adv_cpu::Cpu;
    use adv_cpu::backend::Prot;
    use adv_machine::{Clock, Outcome, layout::PARK_ADDR};

    // spec: WINE-AUD-11
    #[test]
    fn multimedia_api_sets_map_to_winmmbase_and_preserve_shared_strings() {
        let wide = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let contracts = [
            "api-ms-win-mm-time-l1-1-0",
            "api-ms-win-mm-mme-l1-1-0",
            "api-ms-win-mm-misc-l1-1-1",
        ];
        let hashed = |length: u32| length - wide("-0").len() as u32;
        let mut map = vec![0u8; 28 + contracts.len() * 24 + contracts.len() * 20];
        let mut names = Vec::new();
        for contract in contracts {
            let offset = map.len() as u32;
            let value = wide(contract);
            map.extend(&value);
            names.push((offset, value.len() as u32));
        }
        let original = map.len() as u32;
        let old_host = wide("winmm.dll");
        map.extend(&old_host);
        for (index, &(name_offset, name_length)) in names.iter().enumerate() {
            let entry = 28 + index * 24;
            let value = 28 + contracts.len() * 24 + index * 20;
            for (at, n) in [
                (entry + 4, name_offset),
                (entry + 8, name_length),
                (entry + 12, hashed(name_length)),
                (entry + 16, value as u32),
                (entry + 20, 1),
                (value + 12, original),
                (value + 16, old_host.len() as u32),
            ] {
                map[at..at + 4].copy_from_slice(&n.to_le_bytes());
            }
        }
        for (at, n) in [
            (0, 6),
            (4, map.len() as u32),
            (12, contracts.len() as u32),
            (16, 28),
        ] {
            map[at..at + 4].copy_from_slice(&n.to_le_bytes());
        }

        let host = ApiSetHost(&[
            ("api-ms-win-mm-time-l1-1", "winmmbase.dll"),
            ("api-ms-win-mm-mme-l1-1", "winmmbase.dll"),
            ("api-ms-win-mm-misc-l1-1", "winmmbase.dll"),
        ]);
        let original_end = map.len();
        host.apply(&mut map).unwrap();

        assert_eq!(&map[original as usize..original_end], old_host);
        for index in 0..contracts.len() {
            let value = 28 + contracts.len() * 24 + index * 20;
            let offset =
                u32::from_le_bytes(map[value + 12..value + 16].try_into().unwrap()) as usize;
            let length =
                u32::from_le_bytes(map[value + 16..value + 20].try_into().unwrap()) as usize;
            assert_eq!(&map[offset..offset + length], wide("winmmbase.dll"));
        }
        assert_eq!(
            u32::from_le_bytes(map[4..8].try_into().unwrap()) as usize,
            map.len()
        );
        let absent = ApiSetHost(&[("api-ms-win-mm-misc-l2-1", "winmmbase.dll")]);
        assert!(matches!(absent.apply(&mut map), Err(Error::Context(_))));
    }

    // spec: NT-PROC-2, NT-PROC-4
    #[test]
    fn wine_thread_capacity_returns_a_status_and_reuses_the_last_teb() {
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, true).unwrap(),
            crate::dispatch::Platform,
            Clock::virtual_time(),
        )
        .unwrap();
        machine.sys.teb_pages = TEB_PAGES;
        let fixed = adv_machine::layout::teb_capacity(TEB_PAGES) as usize;
        let limit = adv_machine::layout::MAX_CONTEXTS;
        for _ in 0..limit {
            machine.spawn("live", PARK_ADDR, &[], 0).unwrap();
        }
        assert_eq!(machine.sys.contexts[fixed - 1].teb, 0x7ff0_1000);
        let overflow = machine.sys.contexts[fixed].teb;
        assert!(overflow < adv_machine::layout::DYN_END);
        assert!(machine.sys.vm.region(overflow).is_some());
        assert!(machine.cpu.read_u32(overflow).is_ok());
        assert!(machine.cpu.read_u32(overflow + TEB_PAGES * PAGE).is_err());
        machine
            .visit_context(Some(0), |env| {
                let info = env.sys.vm.alloc(env.cpu, PAGE, Prot::RW).unwrap();
                let query = [CURRENT_PROCESS, overflow, 0, info, 28, 0];
                assert!(matches!(
                    crate::memory::query(env, &query),
                    Outcome::Return(status::SUCCESS)
                ));
                assert_eq!(env.cpu.read_u32(info).unwrap(), overflow);
                assert_eq!(env.cpu.read_u32(info + 4).unwrap(), overflow);
                assert_eq!(env.cpu.read_u32(info + 8).unwrap(), PAGE_READWRITE);
                assert_eq!(env.cpu.read_u32(info + 12).unwrap(), TEB_PAGES * PAGE);
                assert_eq!(env.cpu.read_u32(info + 16).unwrap(), MEM_COMMIT);
                assert_eq!(env.cpu.read_u32(info + 20).unwrap(), PAGE_READWRITE);
                assert_eq!(env.cpu.read_u32(info + 24).unwrap(), Kind::Private as u32);
                let tail = overflow + TEB_PAGES * PAGE;
                let tail_query = [CURRENT_PROCESS, tail, 0, info, 28, 0];
                assert!(matches!(
                    crate::memory::query(env, &tail_query),
                    Outcome::Return(status::SUCCESS)
                ));
                assert_eq!(env.cpu.read_u32(info + 16).unwrap(), MEM_RESERVE);

                let handle = env.sys.vm.alloc(env.cpu, PAGE, Prot::RW).unwrap();
                env.cpu.write_u32(handle, u32::MAX).unwrap();
                let args = [handle, 0, 0, CURRENT_PROCESS, PARK_ADDR, 0, 0, 0, 0, 0, 0];
                assert!(matches!(
                    crate::thread::create(env, &args),
                    Outcome::Return(status::NO_MEMORY)
                ));
                assert_eq!(env.cpu.read_u32(handle).unwrap(), u32::MAX);
            })
            .unwrap();
        let last = limit - 1;
        let teb = machine.sys.contexts[last as usize].teb;
        assert!(machine.sys.terminate_context_stopped(last, 0));
        let replacement = machine.spawn("replacement", PARK_ADDR, &[], 0).unwrap();
        assert_eq!(replacement, limit);
        assert_eq!(machine.sys.contexts[replacement as usize].teb, teb);
        assert!(machine.sys.terminate_context_stopped(replacement, 0));
        assert!(machine.sys.terminate_context_stopped(fixed as u32, 0));
        // Spawning one thread reclaims both retired dynamic TEBs and reuses the higher
        // reservation, leaving `teb` unmapped so ThreadZeroTlsCell must skip retired contexts.
        let reclaimed = machine.spawn("reclaimed", PARK_ADDR, &[], 0).unwrap();
        assert!(machine.sys.vm.region(teb).is_none());
        assert!(machine.cpu.read_u32(teb).is_err());
        machine
            .visit_context(Some(0), |env| {
                let slot_index = env.sys.vm.alloc(env.cpu, PAGE, Prot::RW).unwrap();
                env.cpu.write_u32(slot_index, 3).unwrap();
                env.cpu
                    .write_u32(slot_index + 0xe10 + 12, 0x1234_5678)
                    .unwrap();
                let live_teb = env.sys.contexts[0].teb;
                let peer_teb = env.sys.contexts[reclaimed as usize].teb;
                env.cpu.write_u32(peer_teb + 0xe10 + 12, 1).unwrap();
                env.cpu
                    .write_u32(live_teb + 0xe10 + 12, 0xdead_beef)
                    .unwrap();
                assert!(matches!(
                    crate::information::set_thread(env, &[u32::MAX - 1, 8, slot_index, 4]),
                    Outcome::Return(status::NOT_IMPLEMENTED)
                ));
                assert_eq!(env.cpu.read_u32(peer_teb + 0xe10 + 12).unwrap(), 1);
                assert!(matches!(
                    crate::information::set_thread(env, &[u32::MAX - 1, 10, slot_index, 4]),
                    Outcome::Return(status::SUCCESS)
                ));
                assert_eq!(env.cpu.read_u32(peer_teb + 0xe10 + 12).unwrap(), 0);
                assert_eq!(env.cpu.read_u32(live_teb + 0xe10 + 12).unwrap(), 0);
                assert_eq!(
                    env.cpu.read_u32(slot_index + 0xe10 + 12).unwrap(),
                    0x1234_5678
                );
            })
            .unwrap();
    }

    // spec: NT-PROC-2
    #[test]
    fn an_ended_threads_stack_can_be_allocated_again() {
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, true).unwrap(),
            crate::dispatch::Platform,
            Clock::virtual_time(),
        )
        .unwrap();
        let main = machine.spawn("main", PARK_ADDR, &[], 0x1_0000).unwrap();
        machine.ext.insert(Memory::default());
        machine
            .visit_context(Some(main), |env| {
                let args = env.sys.vm.alloc(env.cpu, PAGE, Prot::RW).unwrap();
                // A hole under the stack lets a reservation start below it.
                let hole = env.sys.vm.first_free();
                assert!(env.sys.vm.reserve_at(hole, 0x8_0000));
                let memory = env.ext.get_mut::<Memory>();
                let thread =
                    new_context(env.cpu, env.sys, memory, PARK_ADDR, 0, 0, DEFAULT_STACK).unwrap();
                let stack = env.sys.contexts[thread as usize].stack_lo - PAGE;
                assert_eq!(stack, hole + 0x8_0000);
                env.sys.vm.free(env.cpu, hole).unwrap();
                server::end_thread(env, thread);
                assert!(env.sys.terminate_context(thread, 0));
                // The next thread's creation reclaims the stack.
                env.sys.spawn(env.cpu, "next", PARK_ADDR, &[], 0).unwrap();
                let mut allocate = |base: u32, size: u32, kind: u32| {
                    env.cpu.write_u32(args, base).unwrap();
                    env.cpu.write_u32(args + 4, size).unwrap();
                    let call = [CURRENT_PROCESS, args, 0, args + 4, kind, PAGE_READWRITE];
                    match memory::allocate(env, &call) {
                        Outcome::Return(status) => status,
                        _ => panic!("allocation did not return"),
                    }
                };
                assert_eq!(allocate(stack - 0x4_0000, 0x10_0000, MEM_RESERVE), 0);
                assert_eq!(allocate(stack + 0x1_0000, 0x1_0000, MEM_COMMIT), 0);
            })
            .unwrap();
    }

    // spec: NT-PROC-2
    #[test]
    fn module_base_prefers_system_image_over_proxy_dll() {
        let mut cpu = Cpu::new(PARK_ADDR, true).unwrap();
        let page = 0x0010_0000;
        cpu.map(page, 0x2000, Prot::RW).unwrap();
        let peb = page;
        let ldr = page + 0x100;
        let head = ldr + ldr::IN_LOAD_ORDER;
        let proxy = page + 0x200;
        let system = page + 0x300;
        let custom = page + 0x400;
        let mut strings = page + 0x1000;
        let mut write_unicode = |cpu: &mut Cpu, dst: u32, text: &str| {
            let units: Vec<u16> = text.encode_utf16().collect();
            let bytes = (units.len() * 2) as u16;
            cpu.write(dst, &bytes.to_le_bytes()).unwrap();
            cpu.write(dst + 2, &bytes.to_le_bytes()).unwrap();
            cpu.write_u32(dst + 4, strings).unwrap();
            for unit in units {
                cpu.write(strings, &unit.to_le_bytes()).unwrap();
                strings += 2;
            }
        };
        let mut write_entry =
            |cpu: &mut Cpu, entry: u32, next: u32, base: u32, full: &str, name: &str| {
                cpu.write_u32(entry, next).unwrap();
                cpu.write_u32(entry + ldr::DLL_BASE, base).unwrap();
                write_unicode(cpu, entry + ldr::FULL_DLL_NAME, full);
                write_unicode(cpu, entry + ldr::BASE_DLL_NAME, name);
            };

        cpu.write_u32(peb + peb::LDR, ldr).unwrap();
        cpu.write_u32(head, proxy).unwrap();
        write_entry(
            &mut cpu,
            proxy,
            system,
            0x7a67_0000,
            r"C:\app\WINMM.dll",
            "WINMM.dll",
        );
        write_entry(
            &mut cpu,
            system,
            custom,
            0x7a46_0000,
            r"C:\windows\system32\winmm.dll",
            "winmm.dll",
        );
        write_entry(
            &mut cpu,
            custom,
            head,
            0x1000_0000,
            r"C:\app\custom.dll",
            "custom.dll",
        );

        assert_eq!(module_base(&cpu, peb, "winmm.dll"), Some(0x7a46_0000));
        assert_eq!(module_base(&cpu, peb, "custom.dll"), Some(0x1000_0000));
        assert_eq!(module_base(&cpu, peb, "missing.dll"), None);
    }
}
