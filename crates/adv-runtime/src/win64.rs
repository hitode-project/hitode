//! Console image mapping, app-local DLL binding, minimal builtin
//! `kernel32.dll` thunks and initial stack geometry for an AMD64 guest.
//! A relocatable EXE uses its preferred base when that range is free;
//! otherwise the loader applies DIR64 relocations at another base.
//! The interpreter and the AArch64 JIT share this loader and executor.
//! Cooperative threads reuse that executor: each thread has its own TEB,
//! stack and static TLS, and waits schedule other ready threads.
//! Console process thunks cover query, module handles, vectored handlers,
//! condition variables, SRW locks and one-time initialization.
//! The JIT shares import binding with the interpreter. Declined
//! instructions, unsupported calls and TLS callbacks run through the
//! interpreter on the same executor.
//! Software surfaces use the shared `adv-device` store through an AMD64
//! guest-memory adapter. The freestanding console still installs no GDI or
//! DirectX fronts. A Wine64 session maps the matching PE modules and Unix
//! libraries, then serves GDI, DirectDraw, Direct3D, DirectSound, WASAPI
//! mmdevapi unix calls, waveOut, XAudio2, DirectShow and input through that
//! same store and `AudioControl`. Guest win32k system calls use those fronts
//! instead of a second device stack.

mod kernel32;
mod lifecycle;
#[path = "win64_seh.rs"]
mod seh;
mod surface;
#[cfg(unix)]
mod syscalls64;
#[cfg(unix)]
mod win32k64;
#[cfg(unix)]
mod wine;
#[cfg(unix)]
mod wine_audio;
#[cfg(unix)]
mod wine_fronts;
#[cfg(unix)]
mod wine_media;
#[cfg(unix)]
mod wine_nt;
#[cfg(unix)]
mod wine_server;
#[cfg(unix)]
pub use wine::{
    CrossArchLaunch, GuestArch, WINE64_COMMAND_LINE_WCHAR_LIMIT, Wine64Options, WineHostBridge,
    WineHostEvent, WineMessageBox, WineOutcome, build_environment_block, command_line_arguments,
    dist_ready, parse_environment_block, resolve_wine_dist, run_wine, run_wine_with_capture,
    run_wine_with_host, run_wine_with_options, win32_dist_ready,
};

use adv_cpu::amd64::{
    GuestAddressSpace, MemoryError, PAGE_SIZE, Permissions, ScalarState, ScalarStep,
    ScalarStepError,
};
use adv_pe::{Export, ExportTarget, ImportName, Pe64Headers, Pe64Image, dir, file_flags, scn};
use kernel32::{Kernel32Host, LoadedModule, Thunk, ThunkOutcome, ThunkTable};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[cfg(all(
    target_arch = "aarch64",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )
))]
mod jit_console;

const PAGE: u64 = PAGE_SIZE as u64;
const ALLOC_GRANULARITY: u64 = 0x10000;
const IMAGE_LIMIT: u64 = 128 << 20;
const STACK_LIMIT: u64 = 16 << 20;
const MAX_MODULES: usize = 64;
const MAX_FORWARDER_DEPTH: usize = 16;
const USER_END: u64 = 1 << 47;

#[derive(Clone, Debug)]
enum ExportLookup {
    Name(String),
    Ordinal(u16),
}

fn parse_forwarder(raw: &str) -> io::Result<(String, ExportLookup)> {
    let Some((dll_part, sym_part)) = raw.rsplit_once('.') else {
        return Err(unsupported("AMD64 forwarded export syntax is invalid"));
    };
    if dll_part.is_empty() || sym_part.is_empty() {
        return Err(unsupported("AMD64 forwarded export syntax is invalid"));
    }
    let dll_lower = dll_part.to_ascii_lowercase();
    let dll_name = if dll_lower.ends_with(".dll") {
        dll_lower
    } else {
        format!("{dll_lower}.dll")
    };
    validate_dll_name(&dll_name)?;
    let target = if let Some(ord_str) = sym_part.strip_prefix('#') {
        let ord = ord_str
            .parse::<u16>()
            .map_err(|_| unsupported("AMD64 forwarded export ordinal is invalid"))?;
        ExportLookup::Ordinal(ord)
    } else {
        ExportLookup::Name(sym_part.to_string())
    };
    Ok((dll_name, target))
}
const STACK_TOP: u64 = USER_END - PAGE;
const ENTRY_FRAME: u64 = 8 + 32; // Return address and four home slots.
const ROOT_RETURN: u64 = USER_END - 8; // Above the stack, never mapped.
const RETIRE_LIMIT: u64 = 1_000_000;
/// Default guest instruction limit for freestanding AMD64 console runs.
pub const DEFAULT_CONSOLE_RETIRE_LIMIT: u64 = RETIRE_LIMIT;

/// Owned file bytes for a candidate AMD64 executable. The pathname is not
/// opened again after probing; only this snapshot supplies layout and data.
pub struct Executable(Box<[u8]>);

/// An open regular file whose machine header was classified as AMD64.
/// Classification and snapshot errors are separate so callers can report
/// AMD64 setup failure without claiming that an ordinary Win32 file ran.
pub struct Amd64Source(File);

impl Amd64Source {
    pub fn probe(mut file: File) -> io::Result<Option<Self>> {
        if !file.metadata()?.is_file() || !is_amd64(&mut file)? {
            return Ok(None);
        }
        Ok(Some(Self(file)))
    }

    pub fn metadata(&self) -> io::Result<Metadata> {
        self.0.metadata()
    }

    pub fn snapshot(self) -> io::Result<Executable> {
        if self.metadata()?.len() > IMAGE_LIMIT {
            return Err(unsupported("AMD64 executable exceeds the file limit"));
        }
        Executable::snapshot(self.0)
    }
}

/// Loaded guest mappings and the frame a caller would create for the entry
/// point. This is layout information, not a completed Windows process.
/// `entry` is the loaded entry after any EXE rebase.
pub struct ConsoleLayout<'a> {
    pub image: Pe64Image<'a>,
    pub entry: u64,
    /// Initially committed guest stack range, with unmapped reserve below it.
    pub stack: Range<u64>,
    stack_reserve_low: u64,
    pub rsp: u64,
}

/// Selects the step backend for the shared AMD64 console executor.
#[derive(Clone, Copy)]
enum ConsoleEngine {
    Interpreter,
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    Jit,
}

/// Distinguishes a guest return from exhaustion of a host execution budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleStop {
    GuestExit(u32),
    TimeLimit,
    InstructionLimit,
}

/// Classify a console startup or execution error for the host report.
pub fn console_failure_reason(error: &io::Error) -> &'static str {
    let message = error.to_string();
    if message == "AMD64 unsupported instruction" {
        "unsupported_instruction"
    } else if message.starts_with("AMD64 memory fault:") {
        "memory_fault"
    } else if error.kind() == io::ErrorKind::InvalidData
        || error.kind() == io::ErrorKind::Unsupported
        || error.kind() == io::ErrorKind::InvalidInput
    {
        "load_failure"
    } else {
        "failed"
    }
}

/// Outcome of the bounded guest entry with the number of retired instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleResult {
    pub stop: ConsoleStop,
    pub instructions: u64,
    pub entry: u64,
}

struct ConsoleRun {
    result: ConsoleResult,
    native_instructions: u64,
    checked_read_instructions: u64,
    checked_write_instructions: u64,
    stats: adv_cpu::amd64_jit::Amd64Stats,
}

/// Outcome of the explicitly selected native console, not the interpreter ABI.
pub struct JitConsoleResult {
    pub outcome: ConsoleResult,
    pub native_instructions: u64,
    pub checked_read_instructions: u64,
    pub checked_write_instructions: u64,
    pub stats: adv_cpu::amd64_jit::Amd64Stats,
}

impl Executable {
    /// Run the native console with no external DLL search directory.
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    pub fn run_jit_console(&self, limit: Duration) -> io::Result<JitConsoleResult> {
        self.run_jit_console_in(limit, None)
    }

    /// Run the native console, resolving single-file app-local AMD64 DLL
    /// imports from `search_dir` when present.
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    pub fn run_jit_console_in(
        &self,
        limit: Duration,
        search_dir: Option<&Path>,
    ) -> io::Result<JitConsoleResult> {
        self.run_jit_console_with_retire_limit(limit, RETIRE_LIMIT, search_dir)
    }

    /// Run the native console with an explicit guest instruction budget.
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    pub fn run_jit_console_with_retire_limit(
        &self,
        limit: Duration,
        retire_limit: u64,
        search_dir: Option<&Path>,
    ) -> io::Result<JitConsoleResult> {
        let run = self.run_console_with_loader(
            limit,
            retire_limit,
            search_dir.map(Path::to_path_buf),
            |name| match search_dir {
                Some(dir) => read_app_local_dll(dir, name),
                None => Ok(None),
            },
            ConsoleEngine::Jit,
        )?;
        Ok(JitConsoleResult {
            outcome: run.result,
            native_instructions: run.native_instructions,
            checked_read_instructions: run.checked_read_instructions,
            checked_write_instructions: run.checked_write_instructions,
            stats: run.stats,
        })
    }

    #[cfg(not(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    )))]
    pub fn run_jit_console(&self, _limit: Duration) -> io::Result<JitConsoleResult> {
        Err(unsupported(
            "AMD64 console JIT requires a supported AArch64 host",
        ))
    }

    #[cfg(not(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    )))]
    pub fn run_jit_console_in(
        &self,
        _limit: Duration,
        _search_dir: Option<&Path>,
    ) -> io::Result<JitConsoleResult> {
        Err(unsupported(
            "AMD64 console JIT requires a supported AArch64 host",
        ))
    }

    #[cfg(not(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    )))]
    pub fn run_jit_console_with_retire_limit(
        &self,
        _limit: Duration,
        _retire_limit: u64,
        _search_dir: Option<&Path>,
    ) -> io::Result<JitConsoleResult> {
        Err(unsupported(
            "AMD64 console JIT requires a supported AArch64 host",
        ))
    }

    /// A short machine probe keeps non-AMD64 inputs on the existing loader path
    /// without reading their entire file. The complete owned bytes are parsed
    /// again before use, independently of the probe.
    pub fn read_amd64(file: File) -> io::Result<Option<Self>> {
        Amd64Source::probe(file)?
            .map(Amd64Source::snapshot)
            .transpose()
    }

    #[cfg(test)]
    fn read_candidate(mut file: impl Read + Seek) -> io::Result<Option<Self>> {
        if is_amd64(&mut file)? {
            Ok(Some(Self::snapshot(file)?))
        } else {
            Ok(None)
        }
    }

    fn snapshot(mut file: impl Read + Seek) -> io::Result<Self> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(IMAGE_LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > IMAGE_LIMIT {
            return Err(unsupported("AMD64 executable exceeds the file limit"));
        }
        Ok(Self(bytes.into_boxed_slice()))
    }

    /// Run a console image with a bounded private guest stack and no
    /// external DLL search directory. A relocatable image may load away
    /// from its preferred address when that range cannot be used.
    pub fn run_console(&self, limit: Duration) -> io::Result<ConsoleResult> {
        self.run_console_in(limit, None)
    }

    /// Run a console image, resolving single-file app-local AMD64 DLL imports
    /// from `search_dir` when present. This path implements no Wine or NT calls.
    pub fn run_console_in(
        &self,
        limit: Duration,
        search_dir: Option<&Path>,
    ) -> io::Result<ConsoleResult> {
        Ok(self
            .run_console_with_loader(
                limit,
                RETIRE_LIMIT,
                search_dir.map(Path::to_path_buf),
                |name| match search_dir {
                    Some(dir) => read_app_local_dll(dir, name),
                    None => Ok(None),
                },
                ConsoleEngine::Interpreter,
            )?
            .result)
    }

    /// Run a console image with an explicit guest instruction budget and
    /// optional app-local DLL search directory.
    pub fn run_console_with_retire_limit(
        &self,
        limit: Duration,
        retire_limit: u64,
        search_dir: Option<&Path>,
    ) -> io::Result<ConsoleResult> {
        Ok(self
            .run_console_with_loader(
                limit,
                retire_limit,
                search_dir.map(Path::to_path_buf),
                |name| match search_dir {
                    Some(dir) => read_app_local_dll(dir, name),
                    None => Ok(None),
                },
                ConsoleEngine::Interpreter,
            )?
            .result)
    }

    fn run_console_with_loader(
        &self,
        limit: Duration,
        retire_limit: u64,
        app_dir: Option<PathBuf>,
        mut load_dll: impl FnMut(&str) -> io::Result<Option<Executable>>,
        engine: ConsoleEngine,
    ) -> io::Result<ConsoleRun> {
        let started = Instant::now();
        let layout = self.console_layout()?;
        let headers = layout.image.headers();
        validate_loader_directories(headers)?;

        let stack_guard = layout.stack_reserve_low - PAGE;
        let peb_base = stack_guard - PAGE;
        let teb_base = peb_base - PAGE;
        let thunk_base = teb_base - PAGE;
        let module_limit = thunk_base - PAGE;
        let exe_size = u64::from(layout.image.mapped_size());
        let mut occupied = Vec::new();
        // Keep stack, TEB, PEB and thunk pages out of image allocation.
        occupied.push(thunk_base..STACK_TOP);
        let exe_base = loaded_exe_base(&layout.image, layout.stack_reserve_low)?;
        if exe_base != headers.image_base {
            let _ = layout.image.relocations_for(exe_base).map_err(invalid_pe)?;
        }
        let exe_entry = exe_base + u64::from(headers.entry_rva);
        occupied.push(exe_base..exe_base + exe_size);
        let mut total_image_bytes = exe_size;

        let mut dll_bytes: Vec<Executable> = Vec::new();
        let mut dll_bases: Vec<u64> = Vec::new();
        let mut by_name: HashMap<String, usize> = HashMap::new();
        let mut pending: Vec<(String, bool)> = Vec::new();
        for module in layout.image.imports().map_err(invalid_pe)? {
            pending.push((module.dll, true));
        }

        let mut builtin_dlls: Vec<String> = Vec::new();
        let mut cursor = 0;
        while cursor < pending.len() {
            let (dll_name, required) = pending[cursor].clone();
            cursor += 1;
            if let Err(err) = validate_dll_name(&dll_name) {
                if required {
                    return Err(err);
                }
                continue;
            }
            let key = dll_name.to_ascii_lowercase();
            if by_name.contains_key(&key) || builtin_dlls.iter().any(|b| b == &key) {
                continue;
            }
            if by_name.len() >= MAX_MODULES {
                return Err(unsupported("AMD64 image exceeds the module limit"));
            }
            let Some(dll_exe) = load_dll(&dll_name)? else {
                if Thunk::is_builtin_dll(&key) {
                    builtin_dlls.push(key);
                    continue;
                }
                if !required {
                    continue;
                }
                return Err(unsupported(
                    "AMD64 console image requires Windows loader services",
                ));
            };
            let dll_image = Pe64Image::parse(&dll_exe.0).map_err(invalid_pe)?;
            let dll_headers = dll_image.headers();
            if !dll_image.is_dll() {
                return Err(unsupported("AMD64 imported module is not a DLL"));
            }
            if dll_headers.entry_rva != 0 && !is_executable_rva(&dll_image, dll_headers.entry_rva) {
                return Err(unsupported("AMD64 DLL entry is not executable"));
            }
            validate_loader_directories(dll_headers)?;
            validate_page_aligned_regions(&dll_image)?;
            let dll_size = u64::from(dll_image.mapped_size());
            total_image_bytes = total_image_bytes
                .checked_add(dll_size)
                .filter(|&total| total <= IMAGE_LIMIT)
                .ok_or_else(|| unsupported("AMD64 loaded images exceed the memory limit"))?;
            let base =
                allocate_module_base(dll_headers.image_base, dll_size, module_limit, &occupied)?;
            if base != dll_headers.image_base {
                // Verify relocations up front before mapping.
                let _ = dll_image.relocations_for(base).map_err(invalid_pe)?;
            }
            for import_module in dll_image.imports().map_err(invalid_pe)? {
                pending.push((import_module.dll, true));
            }
            for export in dll_image.exports().map_err(invalid_pe)? {
                if let ExportTarget::Forwarder(fwd) = export.target
                    && let Ok((fwd_dll, _)) = parse_forwarder(&fwd)
                {
                    pending.push((fwd_dll, false));
                }
            }
            occupied.push(base..base + dll_size);
            let index = dll_bytes.len();
            by_name.insert(key, index);
            dll_bytes.push(dll_exe);
            dll_bases.push(base);
        }

        let dll_images: Vec<Pe64Image<'_>> = dll_bytes
            .iter()
            .map(|exe| Pe64Image::parse(&exe.0).map_err(invalid_pe))
            .collect::<io::Result<_>>()?;
        let dll_exports: Vec<Vec<Export>> = dll_images
            .iter()
            .map(|image| image.exports().map_err(invalid_pe))
            .collect::<io::Result<_>>()?;

        let mut memory =
            GuestAddressSpace::new(((IMAGE_LIMIT + STACK_LIMIT + (2 << 20)) / PAGE) as usize);
        let map_write = Permissions {
            read: true,
            write: true,
            execute: false,
        };

        // Map all modules writable first, apply DIR64 relocations, patch all
        // IAT slots, and then apply final section permissions.
        map_image_writable(&mut memory, &layout.image, exe_base, map_write)?;
        apply_image_relocations(&mut memory, &layout.image, exe_base)?;
        for (image, &base) in dll_images.iter().zip(&dll_bases) {
            map_image_writable(&mut memory, image, base, map_write)?;
            apply_image_relocations(&mut memory, image, base)?;
        }

        let mut thunks = ThunkTable::new(thunk_base);
        bind_imports(
            &mut memory,
            &layout.image,
            exe_base,
            &by_name,
            &dll_bases,
            &dll_exports,
            &mut thunks,
        )?;
        for (image, &base) in dll_images.iter().zip(&dll_bases) {
            bind_imports(
                &mut memory,
                image,
                base,
                &by_name,
                &dll_bases,
                &dll_exports,
                &mut thunks,
            )?;
        }

        let init_order = dll_init_order(&dll_images, &by_name)?;
        let mut tls_array_base = 0u64;
        let mut tls_slot_count = 0u32;
        let mut tls_templates = Vec::new();
        let mut dll_tls_callbacks: Vec<Vec<u64>> = vec![Vec::new(); dll_images.len()];
        for &idx in &init_order {
            dll_tls_callbacks[idx] = setup_module_tls(
                &mut memory,
                &dll_images[idx],
                dll_bases[idx],
                module_limit,
                &mut occupied,
                &mut total_image_bytes,
                &mut tls_array_base,
                &mut tls_slot_count,
                &mut tls_templates,
            )?;
        }
        let exe_tls_callbacks = setup_module_tls(
            &mut memory,
            &layout.image,
            exe_base,
            module_limit,
            &mut occupied,
            &mut total_image_bytes,
            &mut tls_array_base,
            &mut tls_slot_count,
            &mut tls_templates,
        )?;

        protect_image(&mut memory, &layout.image, exe_base)?;
        for (image, &base) in dll_images.iter().zip(&dll_bases) {
            protect_image(&mut memory, image, base)?;
        }

        memory
            .map_zeroed(
                layout.stack.start,
                layout.stack.end - layout.stack.start,
                map_write,
            )
            .map_err(map_error)?;
        // Map minimal Win64 TEB and PEB pages below the stack guard.
        memory
            .map_zeroed(teb_base, 2 * PAGE, map_write)
            .map_err(runtime_error)?;
        init_teb_peb(
            &mut memory,
            teb_base,
            peb_base,
            exe_base,
            layout.stack.end,
            layout.stack.start,
            tls_array_base,
        )?;

        let mut pdata = seh::FunctionTableRegistry::default();
        register_module_pdata(&mut pdata, &layout.image, exe_base)?;
        for (image, &base) in dll_images.iter().zip(&dll_bases) {
            register_module_pdata(&mut pdata, image, base)?;
        }

        let mut loaded_modules: Vec<LoadedModule> = Vec::with_capacity(dll_images.len());
        let mut name_by_idx = vec![String::new(); dll_images.len()];
        for (name, &index) in &by_name {
            name_by_idx[index] = name.clone();
        }
        for (index, ((image, &base), exports)) in dll_images
            .iter()
            .zip(&dll_bases)
            .zip(dll_exports)
            .enumerate()
        {
            let entry_rva = image.headers().entry_rva;
            loaded_modules.push(LoadedModule {
                name: std::mem::take(&mut name_by_idx[index]),
                base,
                size: u64::from(image.mapped_size()),
                entry_va: if entry_rva != 0 {
                    base + u64::from(entry_rva)
                } else {
                    0
                },
                exports,
                ref_count: 1,
                pinned: true,
                thread_calls: true,
            });
        }
        let attach_modules: Vec<lifecycle::ThreadAttachModule> = init_order
            .iter()
            .map(|&idx| lifecycle::ThreadAttachModule {
                base: dll_bases[idx],
                entry: loaded_modules[idx].entry_va,
                tls_callbacks: dll_tls_callbacks[idx].clone(),
            })
            .collect();
        let mut k32 = Kernel32Host::new(
            exe_base,
            teb_base,
            module_limit,
            app_dir,
            loaded_modules,
            occupied,
            total_image_bytes,
            started,
            pdata,
        );
        k32.exe_size = exe_size;
        k32.thunk_base = thunk_base;

        let finish = |exec: &GuestExec<'_>, stop| {
            #[cfg(all(
                target_arch = "aarch64",
                any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                )
            ))]
            let stats = exec
                .jit
                .as_ref()
                .map(jit_console::sync_stats)
                .unwrap_or_default();
            #[cfg(not(all(
                target_arch = "aarch64",
                any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                )
            )))]
            let stats = adv_cpu::amd64_jit::Amd64Stats::default();
            Ok(ConsoleRun {
                result: ConsoleResult {
                    stop,
                    instructions: exec.retired,
                    entry: exe_entry,
                },
                native_instructions: exec.native_instructions,
                checked_read_instructions: exec.checked_read_instructions,
                checked_write_instructions: exec.checked_write_instructions,
                stats,
            })
        };
        let mut exec = GuestExec {
            memory: &mut memory,
            thunks: &mut thunks,
            k32: &mut k32,
            load_dll: &mut load_dll,
            teb_base,
            tls_array_base,
            tls_slot_count,
            stack_end: layout.stack.end,
            stack_reserve_low: layout.stack_reserve_low,
            committed_low: layout.stack.start,
            root_rsp: layout.rsp,
            started,
            limit,
            retire_limit,
            retired: 0,
            exception_depth: 0,
            current: 0,
            drive_depth: 0,
            threads: vec![lifecycle::GuestThread::primary(
                teb_base,
                tls_array_base,
                layout.stack.end,
                layout.stack_reserve_low,
                layout.stack.start,
                layout.rsp,
            )],
            tls_templates,
            attach_modules,
            exe_tls_callbacks: exe_tls_callbacks.clone(),
            exe_base,
            peb_base,
            slice_retired: 0,
            yield_on_quantum: false,
            pending_stop: None,
            tsc: adv_cpu::timestamp::Counter::new(),
            engine,
            native_instructions: 0,
            checked_read_instructions: 0,
            checked_write_instructions: 0,
            #[cfg(all(
                target_arch = "aarch64",
                any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                )
            ))]
            jit: match engine {
                ConsoleEngine::Jit => Some(jit_console::new_block_engine()?),
                ConsoleEngine::Interpreter => None,
            },
        };

        const DLL_PROCESS_ATTACH: u64 = 1;
        for &idx in &init_order {
            let dll_base = dll_bases[idx];
            for &cb in &dll_tls_callbacks[idx] {
                if let CallOutcome::Stopped(stop) =
                    exec.call(cb, [dll_base, DLL_PROCESS_ATTACH, 0])?
                {
                    return finish(&exec, stop);
                }
            }
            let entry_rva = dll_images[idx].headers().entry_rva;
            if entry_rva != 0 {
                let entry = dll_base + u64::from(entry_rva);
                match exec.call(entry, [dll_base, DLL_PROCESS_ATTACH, 0])? {
                    CallOutcome::Returned(val) if val as u32 == 0 => {
                        return Err(runtime_error("AMD64 DLL entry point returned FALSE"));
                    }
                    CallOutcome::Returned(_) => {}
                    CallOutcome::Stopped(stop) => return finish(&exec, stop),
                    CallOutcome::ThreadExit(code) => {
                        return finish(&exec, ConsoleStop::GuestExit(code));
                    }
                    CallOutcome::Yield => {}
                }
            }
        }
        for &cb in &exe_tls_callbacks {
            if let CallOutcome::Stopped(stop) = exec.call(cb, [exe_base, DLL_PROCESS_ATTACH, 0])? {
                return finish(&exec, stop);
            }
        }
        match exec.call(exe_entry, [0, 0, 0])? {
            CallOutcome::Returned(val) => finish(&exec, ConsoleStop::GuestExit(val as u32)),
            CallOutcome::Stopped(stop) => finish(&exec, stop),
            CallOutcome::ThreadExit(code) => {
                exec.complete_thread_exit(code)?;
                loop {
                    if exec.k32.live_thread_count() == 0 {
                        return finish(&exec, ConsoleStop::GuestExit(code));
                    }
                    let live_before = exec.k32.live_thread_count();
                    if let Some(stop) = exec.run_ready_others()? {
                        return finish(&exec, stop);
                    }
                    if exec.k32.live_thread_count() == live_before && !exec.has_other_ready() {
                        return finish(&exec, ConsoleStop::GuestExit(code));
                    }
                }
            }
            CallOutcome::Yield => finish(&exec, ConsoleStop::GuestExit(0)),
        }
    }

    /// Validate layout for the bounded console startup path. The caller must
    /// separately initialize Windows services or refuse unhandled loader features.
    pub fn console_layout(&self) -> io::Result<ConsoleLayout<'_>> {
        let image = Pe64Image::parse(&self.0).map_err(invalid_pe)?;
        let h = image.headers();
        // IMAGE_FILE_EXECUTABLE_IMAGE and IMAGE_SUBSYSTEM_WINDOWS_CUI.
        if image.is_dll() || h.characteristics & 2 == 0 || h.subsystem != 3 {
            return Err(unsupported("AMD64 console executable required"));
        }
        let commit = stack_size(h.stack_commit)?;
        let reserve = stack_size(h.stack_reserve)?;
        if commit > reserve {
            return Err(unsupported("AMD64 stack commit exceeds its reserve"));
        }
        let stack_reserve_low = STACK_TOP - reserve;
        let module_limit = stack_reserve_low - 5 * PAGE;
        let base = h.image_base;
        let size = u64::from(image.mapped_size());
        if base < PAGE || !base.is_multiple_of(PAGE) || size > IMAGE_LIMIT {
            return Err(unsupported("AMD64 preferred image range cannot be mapped"));
        }
        if !preferred_range_fits(base, size, module_limit) && !image_has_relocations(&image) {
            return Err(unsupported("AMD64 preferred image range cannot be mapped"));
        }

        validate_page_aligned_regions(&image)?;
        if !is_executable_rva(&image, h.entry_rva) {
            return Err(unsupported("AMD64 entry is not executable"));
        }

        let loaded = loaded_exe_base(&image, stack_reserve_low)?;
        Ok(ConsoleLayout {
            entry: loaded + u64::from(h.entry_rva),
            image,
            stack: STACK_TOP - commit..STACK_TOP,
            stack_reserve_low,
            rsp: STACK_TOP - ENTRY_FRAME,
        })
    }
}

fn is_executable_rva(image: &Pe64Image<'_>, rva: u32) -> bool {
    image.regions().iter().any(|r| {
        r.characteristics & scn::MEM_EXECUTE != 0 && rva >= r.rva && rva - r.rva < r.virtual_size
    })
}

enum CallOutcome {
    Returned(u64),
    Stopped(ConsoleStop),
    ThreadExit(u32),
    Yield,
}

enum DispatchResult {
    Handled,
    Unhandled,
    Stopped(ConsoleStop),
}

enum StepError {
    Guest(ScalarStepError),
}

struct GuestExec<'a> {
    memory: &'a mut GuestAddressSpace,
    thunks: &'a mut ThunkTable,
    k32: &'a mut Kernel32Host,
    load_dll: &'a mut dyn FnMut(&str) -> io::Result<Option<Executable>>,
    teb_base: u64,
    tls_array_base: u64,
    tls_slot_count: u32,
    stack_end: u64,
    stack_reserve_low: u64,
    committed_low: u64,
    root_rsp: u64,
    started: Instant,
    limit: Duration,
    retire_limit: u64,
    retired: u64,
    exception_depth: u32,
    current: usize,
    drive_depth: u32,
    threads: Vec<lifecycle::GuestThread>,
    tls_templates: Vec<lifecycle::StaticTlsTemplate>,
    attach_modules: Vec<lifecycle::ThreadAttachModule>,
    exe_tls_callbacks: Vec<u64>,
    exe_base: u64,
    peb_base: u64,
    slice_retired: u64,
    yield_on_quantum: bool,
    pending_stop: Option<ConsoleStop>,
    tsc: adv_cpu::timestamp::Counter,
    engine: ConsoleEngine,
    native_instructions: u64,
    checked_read_instructions: u64,
    checked_write_instructions: u64,
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    jit: Option<adv_cpu::amd64_jit::Amd64BlockEngine>,
}

impl GuestExec<'_> {
    fn step_guest(&mut self, state: &mut ScalarState) -> Result<ScalarStep, StepError> {
        state.step(self.memory).map_err(StepError::Guest)
    }

    fn call(&mut self, entry: u64, args: [u64; 3]) -> io::Result<CallOutcome> {
        self.call_at(entry, [args[0], args[1], args[2], 0], self.root_rsp)
    }

    fn call_at(&mut self, entry: u64, args: [u64; 4], frame_rsp: u64) -> io::Result<CallOutcome> {
        const RCX: usize = 1;
        const RDX: usize = 2;
        const RSP: usize = 4;
        const R8: usize = 8;
        const R9: usize = 9;
        self.ensure_stack_committed(frame_rsp)?;
        self.memory
            .write(frame_rsp, &ROOT_RETURN.to_le_bytes())
            .map_err(runtime_error)?;
        let mut state = ScalarState::new(entry);
        state.regs[RSP] = frame_rsp;
        state.regs[RCX] = args[0];
        state.regs[RDX] = args[1];
        state.regs[R8] = args[2];
        state.regs[R9] = args[3];
        state.gs_base = self.teb_base;
        state.tsc = self.tsc.clone();
        self.drive(&mut state, frame_rsp)
    }

    fn drive(&mut self, state: &mut ScalarState, frame_rsp: u64) -> io::Result<CallOutcome> {
        self.drive_depth = self.drive_depth.saturating_add(1);
        let result = self.drive_loop(state, frame_rsp);
        self.drive_depth = self.drive_depth.saturating_sub(1);
        result
    }

    fn maybe_grow_stack(
        &mut self,
        state: &ScalarState,
        previous_rsp: u64,
        map_write: Permissions,
    ) -> io::Result<bool> {
        const RSP: usize = 4;
        let rsp = state.regs[RSP];
        if rsp < self.committed_low
            && (self.committed_low..self.stack_end).contains(&previous_rsp)
            && let Some(adjacent) = self.committed_low.checked_sub(PAGE)
            && rsp >= adjacent
            && adjacent >= self.stack_reserve_low
        {
            self.memory
                .map_zeroed(adjacent, PAGE, map_write)
                .map_err(runtime_error)?;
            self.committed_low = adjacent;
            self.memory
                .write(self.teb_base + 0x10, &self.committed_low.to_le_bytes())
                .map_err(runtime_error)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn handle_thunk(
        &mut self,
        state: &mut ScalarState,
        frame_rsp: u64,
        thunk: Thunk,
    ) -> io::Result<Option<CallOutcome>> {
        const RSP: usize = 4;
        match self.k32.dispatch(thunk, state, self.memory, self.thunks)? {
            ThunkOutcome::Continue => {
                let id = self.threads[self.current].id;
                if self.k32.thread_is_exited(id) && !self.threads[self.current].exited {
                    return self
                        .exit_current_thread(self.k32.thread_exit_code(id))
                        .map(Some);
                }
            }
            ThunkOutcome::Exit(exit_code) => {
                return Ok(Some(CallOutcome::Stopped(ConsoleStop::GuestExit(
                    exit_code,
                ))));
            }
            ThunkOutcome::RaiseException {
                code,
                flags,
                address,
                params,
            } => match self.dispatch_exception(state, code, flags, address, &params)? {
                DispatchResult::Handled => {}
                DispatchResult::Unhandled => {
                    return Ok(Some(CallOutcome::Stopped(ConsoleStop::GuestExit(code))));
                }
                DispatchResult::Stopped(stop) => {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
            },
            ThunkOutcome::UnwindEx {
                target_frame,
                target_ip,
                exception_record,
                return_value,
                context_record,
            } => {
                if let Some(stop) = self.unwind_ex(
                    state,
                    target_frame,
                    target_ip,
                    exception_record,
                    return_value,
                    context_record,
                )? {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
            }
            ThunkOutcome::LoadLibrary { name, flags } => {
                if let Some(stop) = self.load_library(state, &name, flags)? {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
            }
            ThunkOutcome::FreeLibrary { handle } => {
                if let Some(stop) = self.free_library(state, handle)? {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
            }
            ThunkOutcome::CallFlsCallback { callback, value } => {
                let sub_rsp = ((state.regs[RSP].saturating_sub(0x40)) & !0xf).wrapping_sub(8);
                if let CallOutcome::Stopped(stop) =
                    self.call_at(callback, [value, 0, 0, 0], sub_rsp)?
                {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
                state.regs[0] = 1;
            }
            ThunkOutcome::RunCallbacks {
                callbacks,
                stop_on_nonzero,
                exit_after,
            } => {
                let sub_rsp = ((state.regs[RSP].saturating_sub(0x40)) & !0xf).wrapping_sub(8);
                let mut final_ret = 0u64;
                for cb in callbacks {
                    match self.call_at(cb, [0, 0, 0, 0], sub_rsp)? {
                        CallOutcome::Stopped(stop) => {
                            return Ok(Some(CallOutcome::Stopped(stop)));
                        }
                        CallOutcome::ThreadExit(code) => {
                            return Ok(Some(CallOutcome::ThreadExit(code)));
                        }
                        CallOutcome::Yield => {}
                        CallOutcome::Returned(val) => {
                            if stop_on_nonzero && (val as i32) != 0 {
                                final_ret = u64::from(val as u32);
                                break;
                            }
                        }
                    }
                }
                if let Some(code) = exit_after {
                    return Ok(Some(CallOutcome::Stopped(ConsoleStop::GuestExit(code))));
                }
                state.regs[0] = final_ret;
            }
            ThunkOutcome::Qsort {
                base,
                nmemb,
                size,
                compar,
            } => {
                let sub_rsp = ((state.regs[RSP].saturating_sub(0x40)) & !0xf).wrapping_sub(8);
                if let Some(stop) = self.run_qsort(base, nmemb, size, compar, sub_rsp)? {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
            }
            ThunkOutcome::Bsearch {
                key,
                base,
                nmemb,
                size,
                compar,
            } => {
                let sub_rsp = ((state.regs[RSP].saturating_sub(0x40)) & !0xf).wrapping_sub(8);
                match self.run_bsearch(key, base, nmemb, size, compar, sub_rsp)? {
                    Ok(found) => state.regs[0] = found,
                    Err(stop) => return Ok(Some(CallOutcome::Stopped(stop))),
                }
            }
            ThunkOutcome::CreateThread {
                start,
                param,
                flags,
                stack_size,
                thread_id_ptr,
            } => {
                state.regs[0] =
                    self.create_guest_thread(start, param, flags, stack_size, thread_id_ptr)?;
            }
            ThunkOutcome::ExitThread(code) => {
                return self.exit_current_thread(code).map(Some);
            }
            ThunkOutcome::Wait {
                handles,
                wait_all,
                timeout_ms,
            } => {
                match self.wait_for_handles(state, frame_rsp, &handles, wait_all, timeout_ms)? {
                    Some(result) => state.regs[0] = result,
                    None => return Ok(Some(CallOutcome::Yield)),
                }
                if let Some(stop) = self.take_process_stop() {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
            }
            ThunkOutcome::Sleep { milliseconds } => {
                self.k32.add_sleep(milliseconds);
                if let Some(stop) = self.run_ready_others()? {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
                state.regs[0] = 0;
            }
            ThunkOutcome::SwitchToThread => {
                let switched = self.has_other_ready();
                if let Some(stop) = self.run_ready_others()? {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
                state.regs[0] = u64::from(switched);
            }
            ThunkOutcome::EnterCriticalSection { cs_ptr } => {
                if !self.enter_critical_section_wait(state, frame_rsp, cs_ptr)? {
                    return Ok(Some(CallOutcome::Yield));
                }
                if let Some(stop) = self.take_process_stop() {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
            }
            ThunkOutcome::SleepCond {
                cv,
                lock,
                timeout_ms,
            } => match self.sleep_condition(state, frame_rsp, cv, lock, timeout_ms)? {
                Some(ok) => state.regs[0] = u64::from(ok),
                None => return Ok(Some(CallOutcome::Yield)),
            },
            ThunkOutcome::AcquireSrw { lock, exclusive } => {
                if !self.acquire_srw_wait(state, frame_rsp, lock, exclusive)? {
                    return Ok(Some(CallOutcome::Yield));
                }
            }
            ThunkOutcome::InitOnce {
                once,
                func,
                param,
                context,
            } => {
                match self.run_init_once(state, frame_rsp, once, func, param, context)? {
                    Some(ok) => state.regs[0] = u64::from(ok),
                    None => return Ok(Some(CallOutcome::Yield)),
                }
                if let Some(stop) = self.take_process_stop() {
                    return Ok(Some(CallOutcome::Stopped(stop)));
                }
            }
            ThunkOutcome::WakeCond { cv, all } => {
                self.wake_condition(cv, all);
                state.regs[0] = 0;
            }
        }
        if state.rip == ROOT_RETURN {
            if state.regs[RSP] != frame_rsp + 8 {
                return Err(unsupported(match self.engine {
                    ConsoleEngine::Interpreter => "AMD64 guest did not return from its root entry",
                    #[cfg(all(
                        target_arch = "aarch64",
                        any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos",
                            target_os = "ios"
                        )
                    ))]
                    ConsoleEngine::Jit => "AMD64 JIT did not return from the console entry",
                }));
            }
            return Ok(Some(CallOutcome::Returned(state.regs[0])));
        }
        Ok(None)
    }

    fn step_one_interpreter(
        &mut self,
        state: &mut ScalarState,
        frame_rsp: u64,
        map_write: Permissions,
        count_as_interp_fallback: bool,
    ) -> io::Result<Option<CallOutcome>> {
        const RSP: usize = 4;
        let previous_rsp = state.regs[RSP];
        state.tsc = self.tsc.clone();
        let step = match self.step_guest(state) {
            Ok(step) => {
                self.tsc = state.tsc.clone();
                step
            }
            Err(StepError::Guest(err)) => {
                if let Some((code, params)) = fault_to_exception(&err) {
                    let fault_rip = state.rip;
                    match self.dispatch_exception(state, code, 0, fault_rip, &params)? {
                        DispatchResult::Handled => return Ok(None),
                        DispatchResult::Stopped(stop) => {
                            return Ok(Some(CallOutcome::Stopped(stop)));
                        }
                        DispatchResult::Unhandled => {}
                    }
                }
                return Err(guest_error(err));
            }
        };
        self.retired += 1;
        #[cfg(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        ))]
        if count_as_interp_fallback && let Some(jit) = self.jit.as_mut() {
            jit.stats.interpreter_instructions += 1;
            jit.stats.guest_instructions += 1;
        }
        let _ = count_as_interp_fallback;
        if let Some(stop) = self.maybe_yield(state, frame_rsp)? {
            return Ok(Some(stop));
        }
        if state.rip == ROOT_RETURN {
            if step != ScalarStep::Returned || state.regs[RSP] != frame_rsp + 8 {
                return Err(unsupported(match self.engine {
                    ConsoleEngine::Interpreter => "AMD64 guest did not return from its root entry",
                    #[cfg(all(
                        target_arch = "aarch64",
                        any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos",
                            target_os = "ios"
                        )
                    ))]
                    ConsoleEngine::Jit => "AMD64 JIT did not return from the console entry",
                }));
            }
            return Ok(Some(CallOutcome::Returned(state.regs[0])));
        }
        if let Some(thunk) = self.thunks.lookup(state.rip) {
            return self.handle_thunk(state, frame_rsp, thunk);
        }
        // A completed stack-pointer decrement may open one reserved page.
        // Existing data accesses are never retried to grow the stack.
        self.maybe_grow_stack(state, previous_rsp, map_write)?;
        Ok(None)
    }

    fn drive_loop(&mut self, state: &mut ScalarState, frame_rsp: u64) -> io::Result<CallOutcome> {
        let map_write = Permissions {
            read: true,
            write: true,
            execute: false,
        };

        while self.retired < self.retire_limit {
            if self.started.elapsed() >= self.limit {
                return Ok(CallOutcome::Stopped(ConsoleStop::TimeLimit));
            }
            match self.engine {
                ConsoleEngine::Interpreter => {
                    if let Some(outcome) =
                        self.step_one_interpreter(state, frame_rsp, map_write, false)?
                    {
                        return Ok(outcome);
                    }
                }
                #[cfg(all(
                    target_arch = "aarch64",
                    any(
                        target_os = "linux",
                        target_os = "android",
                        target_os = "macos",
                        target_os = "ios"
                    )
                ))]
                ConsoleEngine::Jit => {
                    if let Some(thunk) = self.thunks.lookup(state.rip) {
                        if let Some(outcome) = self.handle_thunk(state, frame_rsp, thunk)? {
                            return Ok(outcome);
                        }
                        continue;
                    }
                    let slice_budget = (self.retire_limit - self.retired)
                        .min(if self.has_other_progress() {
                            lifecycle::QUANTUM.saturating_sub(self.slice_retired).max(1)
                        } else {
                            65_536
                        })
                        .min(65_536);
                    let thunk_range = self.k32.thunk_base..self.k32.thunk_base + PAGE;
                    state.tsc = self.tsc.clone();
                    let outcome = {
                        let jit = self.jit.as_mut().ok_or_else(|| {
                            unsupported("AMD64 JIT memory step ran before the translator started")
                        })?;
                        let res = jit_console::run_slice(
                            jit,
                            self.memory,
                            state,
                            slice_budget,
                            frame_rsp,
                            self.committed_low,
                            self.stack_end,
                            Some(thunk_range),
                        )?;
                        self.native_instructions = jit.stats.native_instructions;
                        self.checked_read_instructions = jit.stats.checked_read_instructions;
                        self.checked_write_instructions = jit.stats.checked_write_instructions;
                        res
                    };
                    self.tsc = state.tsc.clone();
                    match outcome {
                        adv_cpu::amd64_jit::Amd64SliceOutcome::ThunkEntry { retired } => {
                            self.retired += retired;
                            if retired > 0 {
                                self.slice_retired = self.slice_retired.saturating_add(retired - 1);
                                if let Some(stop) = self.maybe_yield(state, frame_rsp)? {
                                    return Ok(stop);
                                }
                            }
                            if let Some(thunk) = self.thunks.lookup(state.rip)
                                && let Some(out) = self.handle_thunk(state, frame_rsp, thunk)?
                            {
                                return Ok(out);
                            }
                        }
                        adv_cpu::amd64_jit::Amd64SliceOutcome::RootReturn { retired } => {
                            self.retired += retired;
                            self.slice_retired = self.slice_retired.saturating_add(retired);
                            let interp_start = Instant::now();
                            let out =
                                self.step_one_interpreter(state, frame_rsp, map_write, true)?;
                            if let Some(jit) = self.jit.as_mut() {
                                jit.stats.interpreter_execution_time += interp_start.elapsed();
                            }
                            if let Some(out) = out {
                                return Ok(out);
                            }
                        }
                        adv_cpu::amd64_jit::Amd64SliceOutcome::Fallback { retired, .. } => {
                            self.retired += retired;
                            self.slice_retired = self.slice_retired.saturating_add(retired);
                            let interp_start = Instant::now();
                            let out =
                                self.step_one_interpreter(state, frame_rsp, map_write, true)?;
                            if let Some(jit) = self.jit.as_mut() {
                                jit.stats.interpreter_execution_time += interp_start.elapsed();
                            }
                            if let Some(out) = out {
                                return Ok(out);
                            }
                        }
                        adv_cpu::amd64_jit::Amd64SliceOutcome::StackGrowth {
                            prev_rsp,
                            retired,
                        } => {
                            self.retired += retired;
                            if retired > 0 {
                                self.slice_retired = self.slice_retired.saturating_add(retired - 1);
                            }
                            self.maybe_grow_stack(state, prev_rsp, map_write)?;
                            if retired > 0
                                && let Some(stop) = self.maybe_yield(state, frame_rsp)?
                            {
                                return Ok(stop);
                            }
                        }
                        adv_cpu::amd64_jit::Amd64SliceOutcome::Fault { error, retired } => {
                            self.retired += retired;
                            self.slice_retired = self.slice_retired.saturating_add(retired);
                            if let Some((code, params)) = fault_to_exception(&error) {
                                let fault_rip = state.rip;
                                match self.dispatch_exception(state, code, 0, fault_rip, &params)? {
                                    DispatchResult::Handled => continue,
                                    DispatchResult::Stopped(stop) => {
                                        return Ok(CallOutcome::Stopped(stop));
                                    }
                                    DispatchResult::Unhandled => {}
                                }
                            }
                            return Err(guest_error(error));
                        }
                        adv_cpu::amd64_jit::Amd64SliceOutcome::BudgetPartial {
                            remaining,
                            retired,
                        } => {
                            self.retired += retired;
                            let at_retire_limit =
                                self.retire_limit.saturating_sub(self.retired) <= remaining;
                            let at_quantum = self.has_other_progress()
                                && self
                                    .slice_retired
                                    .saturating_add(retired)
                                    .saturating_add(remaining)
                                    >= lifecycle::QUANTUM;
                            if retired > 0 {
                                self.slice_retired = self.slice_retired.saturating_add(retired - 1);
                                if let Some(stop) = self.maybe_yield(state, frame_rsp)? {
                                    return Ok(stop);
                                }
                            }
                            if at_retire_limit || at_quantum || retired == 0 {
                                for _ in 0..remaining {
                                    if self.retired >= self.retire_limit {
                                        break;
                                    }
                                    if self.started.elapsed() >= self.limit {
                                        return Ok(CallOutcome::Stopped(ConsoleStop::TimeLimit));
                                    }
                                    let interp_start = Instant::now();
                                    let out = self
                                        .step_one_interpreter(state, frame_rsp, map_write, true)?;
                                    if let Some(jit) = self.jit.as_mut() {
                                        jit.stats.interpreter_execution_time +=
                                            interp_start.elapsed();
                                    }
                                    if let Some(out) = out {
                                        return Ok(out);
                                    }
                                }
                            }
                        }
                        adv_cpu::amd64_jit::Amd64SliceOutcome::BudgetExhausted { retired } => {
                            self.retired += retired;
                            if retired > 0 {
                                self.slice_retired = self.slice_retired.saturating_add(retired - 1);
                                if let Some(stop) = self.maybe_yield(state, frame_rsp)? {
                                    return Ok(stop);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(CallOutcome::Stopped(ConsoleStop::InstructionLimit))
    }

    fn ensure_stack_committed(&mut self, target_rsp: u64) -> io::Result<()> {
        let map_write = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        while target_rsp < self.committed_low {
            let Some(adjacent) = self.committed_low.checked_sub(PAGE) else {
                return Err(runtime_error("AMD64 guest stack overflow"));
            };
            if adjacent < self.stack_reserve_low {
                return Err(runtime_error("AMD64 guest stack overflow"));
            }
            self.memory
                .map_zeroed(adjacent, PAGE, map_write)
                .map_err(runtime_error)?;
            self.committed_low = adjacent;
            self.memory
                .write(self.teb_base + 0x10, &self.committed_low.to_le_bytes())
                .map_err(runtime_error)?;
        }
        Ok(())
    }

    fn ensure_exception_scratch(&mut self) -> io::Result<u64> {
        if self.k32.exception_scratch != 0 {
            return Ok(self.k32.exception_scratch);
        }
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let base = self
            .k32
            .alloc_pages(self.memory, ALLOC_GRANULARITY, PAGE, rw)?
            .ok_or_else(|| runtime_error("AMD64 exception scratch allocation failed"))?;
        self.k32.exception_scratch = base;
        Ok(base)
    }

    fn dispatch_exception(
        &mut self,
        state: &mut ScalarState,
        code: u32,
        flags: u32,
        address: u64,
        params: &[u64],
    ) -> io::Result<DispatchResult> {
        const MAX_EXCEPTION_DEPTH: u32 = 8;
        if self.exception_depth >= MAX_EXCEPTION_DEPTH {
            return Err(runtime_error("AMD64 SEH nested exception depth exceeded"));
        }
        self.exception_depth += 1;
        let result = self.dispatch_exception_inner(state, code, flags, address, params);
        self.exception_depth -= 1;
        result
    }

    fn dispatch_exception_inner(
        &mut self,
        state: &mut ScalarState,
        code: u32,
        flags: u32,
        address: u64,
        params: &[u64],
    ) -> io::Result<DispatchResult> {
        const RSP: usize = 4;
        const MAX_FRAMES: usize = 64;
        let scratch = self.ensure_exception_scratch()?;
        let exc_rec_va = scratch;
        let live_ctx_va = scratch + 0x100;
        let unwind_ctx_va = scratch + 0x600;
        let disp_ctx_va = scratch + 0xb00;
        let exc_ptrs_va = scratch + 0xb80;

        seh::write_exception_record(self.memory, exc_rec_va, code, flags, address, params)?;
        seh::write_context(self.memory, live_ctx_va, state)?;
        seh::write_context(self.memory, unwind_ctx_va, state)?;

        let sub_rsp = ((state.regs[RSP].saturating_sub(0x40)) & !0xf).wrapping_sub(8);
        self.memory
            .write(exc_ptrs_va, &exc_rec_va.to_le_bytes())
            .map_err(runtime_error)?;
        self.memory
            .write(exc_ptrs_va + 8, &live_ctx_va.to_le_bytes())
            .map_err(runtime_error)?;
        if let Some(result) =
            self.run_vectored_handlers(state, live_ctx_va, exc_ptrs_va, sub_rsp, false)?
        {
            return Ok(result);
        }

        for _ in 0..MAX_FRAMES {
            let mut probe = ScalarState::new(0);
            seh::read_context(self.memory, unwind_ctx_va, &mut probe)?;
            let control_pc = probe.rip;
            if control_pc == 0 || control_pc == ROOT_RETURN {
                break;
            }
            if let Some((image_base, entry_va, _)) =
                self.k32.pdata.lookup(self.memory, control_pc)?
            {
                let res = seh::virtual_unwind(
                    self.memory,
                    1,
                    image_base,
                    control_pc,
                    entry_va,
                    unwind_ctx_va,
                )?;
                if res.handler_va != 0 {
                    seh::write_dispatcher_context(
                        self.memory,
                        disp_ctx_va,
                        control_pc,
                        image_base,
                        entry_va,
                        res.establisher_frame,
                        live_ctx_va,
                        res.handler_va,
                        res.handler_data_va,
                    )?;
                    match self.call_at(
                        res.handler_va,
                        [exc_rec_va, res.establisher_frame, live_ctx_va, disp_ctx_va],
                        sub_rsp,
                    )? {
                        CallOutcome::Stopped(stop) => return Ok(DispatchResult::Stopped(stop)),
                        CallOutcome::ThreadExit(code) => {
                            return Ok(DispatchResult::Stopped(ConsoleStop::GuestExit(code)));
                        }
                        CallOutcome::Yield => {}
                        CallOutcome::Returned(disp) => match disp as u32 {
                            0 => {
                                seh::read_context(self.memory, live_ctx_va, state)?;
                                return Ok(DispatchResult::Handled);
                            }
                            1 => {}
                            _ => {
                                return Err(runtime_error(
                                    "unsupported Win64 SEH handler disposition",
                                ));
                            }
                        },
                    }
                }
            } else {
                // Leaf function without .pdata: pop return address.
                let mut ret_buf = [0u8; 8];
                if probe.regs[RSP] >= self.stack_end
                    || self.memory.read(probe.regs[RSP], &mut ret_buf).is_err()
                {
                    break;
                }
                probe.rip = u64::from_le_bytes(ret_buf);
                probe.regs[RSP] = probe.regs[RSP].wrapping_add(8);
                seh::write_context(self.memory, unwind_ctx_va, &probe)?;
            }
        }

        if let Some(result) =
            self.run_vectored_handlers(state, live_ctx_va, exc_ptrs_va, sub_rsp, true)?
        {
            return Ok(result);
        }

        if self.k32.unhandled_filter != 0 {
            match self.call_at(self.k32.unhandled_filter, [exc_ptrs_va, 0, 0, 0], sub_rsp)? {
                CallOutcome::Stopped(stop) => return Ok(DispatchResult::Stopped(stop)),
                CallOutcome::ThreadExit(code) => {
                    return Ok(DispatchResult::Stopped(ConsoleStop::GuestExit(code)));
                }
                CallOutcome::Yield => {}
                CallOutcome::Returned(val) if val as i32 == -1 => {
                    seh::read_context(self.memory, live_ctx_va, state)?;
                    return Ok(DispatchResult::Handled);
                }
                CallOutcome::Returned(_) => {}
            }
        }

        Ok(DispatchResult::Unhandled)
    }

    fn unwind_ex(
        &mut self,
        state: &mut ScalarState,
        target_frame: u64,
        target_ip: u64,
        exception_record: u64,
        return_value: u64,
        context_record: u64,
    ) -> io::Result<Option<ConsoleStop>> {
        const RSP: usize = 4;
        const MAX_FRAMES: usize = 64;
        const STATUS_UNWIND: u32 = 0xC000_0027;
        const EXCEPTION_UNWINDING: u32 = 0x02;
        const EXCEPTION_TARGET_UNWIND: u32 = 0x20;

        let scratch = self.ensure_exception_scratch()?;
        let ctx_va = if context_record != 0 {
            context_record
        } else {
            scratch + 0x600
        };
        let disp_ctx_va = scratch + 0xb00;
        let (exc_rec_va, base_flags) = if exception_record != 0 {
            let mut flags_buf = [0u8; 4];
            self.memory
                .read(exception_record + 4, &mut flags_buf)
                .map_err(runtime_error)?;
            (exception_record, u32::from_le_bytes(flags_buf))
        } else {
            seh::write_exception_record(
                self.memory,
                scratch,
                STATUS_UNWIND,
                EXCEPTION_UNWINDING,
                state.rip,
                &[],
            )?;
            (scratch, EXCEPTION_UNWINDING)
        };

        seh::write_context(self.memory, ctx_va, state)?;
        let sub_rsp = ((state.regs[RSP].saturating_sub(0x40)) & !0xf).wrapping_sub(8);

        for _ in 0..MAX_FRAMES {
            let mut probe = ScalarState::new(0);
            seh::read_context(self.memory, ctx_va, &mut probe)?;
            let control_pc = probe.rip;
            if control_pc == 0 || control_pc == ROOT_RETURN {
                break;
            }
            if let Some((image_base, entry_va, _)) =
                self.k32.pdata.lookup(self.memory, control_pc)?
            {
                let res =
                    seh::virtual_unwind(self.memory, 2, image_base, control_pc, entry_va, ctx_va)?;
                let is_target = target_frame != 0 && res.establisher_frame == target_frame;
                if res.handler_va != 0 {
                    let flags = base_flags
                        | EXCEPTION_UNWINDING
                        | if is_target {
                            EXCEPTION_TARGET_UNWIND
                        } else {
                            0
                        };
                    self.memory
                        .write(exc_rec_va + 4, &flags.to_le_bytes())
                        .map_err(runtime_error)?;
                    seh::write_dispatcher_context(
                        self.memory,
                        disp_ctx_va,
                        control_pc,
                        image_base,
                        entry_va,
                        res.establisher_frame,
                        ctx_va,
                        res.handler_va,
                        res.handler_data_va,
                    )?;
                    if let CallOutcome::Stopped(stop) = self.call_at(
                        res.handler_va,
                        [exc_rec_va, res.establisher_frame, ctx_va, disp_ctx_va],
                        sub_rsp,
                    )? {
                        return Ok(Some(stop));
                    }
                }
                if is_target {
                    seh::write_context(self.memory, ctx_va, &probe)?;
                    break;
                }
            } else {
                let mut ret_buf = [0u8; 8];
                if probe.regs[RSP] >= self.stack_end
                    || self.memory.read(probe.regs[RSP], &mut ret_buf).is_err()
                {
                    break;
                }
                probe.rip = u64::from_le_bytes(ret_buf);
                probe.regs[RSP] = probe.regs[RSP].wrapping_add(8);
                seh::write_context(self.memory, ctx_va, &probe)?;
            }
        }

        seh::read_context(self.memory, ctx_va, state)?;
        state.regs[0] = return_value;
        if target_ip != 0 {
            state.rip = target_ip;
        }
        Ok(None)
    }

    fn load_library(
        &mut self,
        state: &mut ScalarState,
        name: &str,
        flags: u32,
    ) -> io::Result<Option<ConsoleStop>> {
        const RSP: usize = 4;
        const DLL_PROCESS_ATTACH: u64 = 1;
        const LOAD_LIBRARY_SEARCH_APPLICATION_DIR: u32 = 0x200;
        const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x1000;
        const ALLOWED_FLAGS: u32 =
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;

        if flags & !ALLOWED_FLAGS != 0 {
            self.k32
                .set_last_error(self.memory, kernel32::ERROR_INVALID_PARAMETER)?;
            state.regs[0] = 0;
            return Ok(None);
        }
        if validate_dll_name(name).is_err() {
            self.k32
                .set_last_error(self.memory, kernel32::ERROR_MOD_NOT_FOUND)?;
            state.regs[0] = 0;
            return Ok(None);
        }

        let key = name.to_ascii_lowercase();
        let key_with_dll = if key.ends_with(".dll") {
            key.clone()
        } else {
            format!("{key}.dll")
        };
        if let Some(existing) = self
            .k32
            .modules
            .iter_mut()
            .find(|m| m.name == key || m.name == key_with_dll)
        {
            existing.ref_count = existing.ref_count.saturating_add(1);
            state.regs[0] = existing.base;
            return Ok(None);
        }

        let first_exe = match (self.load_dll)(name)? {
            Some(exe) => Some(exe),
            None if key != key_with_dll => (self.load_dll)(&key_with_dll)?,
            None => None,
        };
        let Some(first_exe) = first_exe else {
            if let Some(handle) = kernel32::builtin_module_handle(&key_with_dll) {
                state.regs[0] = handle;
                return Ok(None);
            }
            self.k32
                .set_last_error(self.memory, kernel32::ERROR_MOD_NOT_FOUND)?;
            state.regs[0] = 0;
            return Ok(None);
        };

        let mut new_bytes: Vec<Executable> = Vec::new();
        let mut new_bases: Vec<u64> = Vec::new();
        let mut new_names: Vec<String> = Vec::new();
        let mut by_name: HashMap<String, usize> = HashMap::new();
        let mut all_bases: Vec<u64> = Vec::new();
        let mut all_exports: Vec<Vec<Export>> = Vec::new();
        for m in &self.k32.modules {
            by_name.insert(m.name.clone(), all_bases.len());
            all_bases.push(m.base);
            all_exports.push(m.exports.clone());
        }
        let existing_count = all_bases.len();

        let mut pending: Vec<(String, Option<Executable>, bool)> =
            vec![(key_with_dll.clone(), Some(first_exe), true)];
        let mut cursor = 0;
        while cursor < pending.len() {
            let dll_name = pending[cursor].0.clone();
            let preloaded = pending[cursor].1.take();
            let required = pending[cursor].2;
            cursor += 1;
            if validate_dll_name(&dll_name).is_err() {
                if required {
                    self.k32
                        .set_last_error(self.memory, kernel32::ERROR_MOD_NOT_FOUND)?;
                    state.regs[0] = 0;
                    return Ok(None);
                }
                continue;
            }
            let dep_key = dll_name.to_ascii_lowercase();
            if by_name.contains_key(&dep_key) {
                continue;
            }
            let dll_exe = match preloaded {
                Some(exe) => exe,
                None => match (self.load_dll)(&dll_name)? {
                    Some(exe) => exe,
                    None if Thunk::is_builtin_dll(&dep_key) => continue,
                    None if !required => continue,
                    None => {
                        self.k32
                            .set_last_error(self.memory, kernel32::ERROR_MOD_NOT_FOUND)?;
                        state.regs[0] = 0;
                        return Ok(None);
                    }
                },
            };
            if self.k32.modules.len() + new_bytes.len() >= MAX_MODULES {
                return Err(unsupported("AMD64 image exceeds the module limit"));
            }
            let dll_image = Pe64Image::parse(&dll_exe.0).map_err(invalid_pe)?;
            let dll_headers = dll_image.headers();
            if !dll_image.is_dll() {
                return Err(unsupported("AMD64 imported module is not a DLL"));
            }
            if dll_headers.entry_rva != 0 && !is_executable_rva(&dll_image, dll_headers.entry_rva) {
                return Err(unsupported("AMD64 DLL entry is not executable"));
            }
            validate_loader_directories(dll_headers)?;
            validate_page_aligned_regions(&dll_image)?;
            let dll_size = u64::from(dll_image.mapped_size());
            let next_total = self
                .k32
                .total_mapped
                .checked_add(dll_size)
                .filter(|&total| total <= IMAGE_LIMIT)
                .ok_or_else(|| unsupported("AMD64 loaded images exceed the memory limit"))?;
            let base = allocate_module_base(
                dll_headers.image_base,
                dll_size,
                self.k32.module_limit,
                &self.k32.occupied,
            )?;
            if base != dll_headers.image_base {
                let _ = dll_image.relocations_for(base).map_err(invalid_pe)?;
            }
            for import_module in dll_image.imports().map_err(invalid_pe)? {
                pending.push((import_module.dll, None, true));
            }
            let exports = dll_image.exports().map_err(invalid_pe)?;
            for export in &exports {
                if let ExportTarget::Forwarder(fwd) = &export.target
                    && let Ok((fwd_dll, _)) = parse_forwarder(fwd)
                {
                    pending.push((fwd_dll, None, false));
                }
            }
            self.k32.occupied.push(base..base + dll_size);
            self.k32.total_mapped = next_total;
            by_name.insert(dep_key.clone(), all_bases.len());
            all_bases.push(base);
            all_exports.push(exports);
            new_names.push(dep_key);
            new_bases.push(base);
            new_bytes.push(dll_exe);
        }

        let new_images: Vec<Pe64Image<'_>> = new_bytes
            .iter()
            .map(|exe| Pe64Image::parse(&exe.0).map_err(invalid_pe))
            .collect::<io::Result<_>>()?;
        let map_write = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        for (image, &base) in new_images.iter().zip(&new_bases) {
            map_image_writable(self.memory, image, base, map_write)?;
            apply_image_relocations(self.memory, image, base)?;
        }
        for (image, &base) in new_images.iter().zip(&new_bases) {
            bind_imports(
                self.memory,
                image,
                base,
                &by_name,
                &all_bases,
                &all_exports,
                self.thunks,
            )?;
        }

        let mut local_by_name = HashMap::new();
        for (i, n) in new_names.iter().enumerate() {
            local_by_name.insert(n.clone(), i);
        }
        let init_order = dll_init_order(&new_images, &local_by_name)?;
        let prev_tls_array = self.tls_array_base;
        let mut tls_callbacks: Vec<Vec<u64>> = vec![Vec::new(); new_images.len()];
        for &idx in &init_order {
            tls_callbacks[idx] = setup_module_tls(
                self.memory,
                &new_images[idx],
                new_bases[idx],
                self.k32.module_limit,
                &mut self.k32.occupied,
                &mut self.k32.total_mapped,
                &mut self.tls_array_base,
                &mut self.tls_slot_count,
                &mut self.tls_templates,
            )?;
        }
        self.republish_static_tls()?;
        if prev_tls_array == 0 && self.tls_array_base != 0 {
            self.memory
                .write(self.teb_base + 0x58, &self.tls_array_base.to_le_bytes())
                .map_err(runtime_error)?;
        }

        for (image, &base) in new_images.iter().zip(&new_bases) {
            protect_image(self.memory, image, base)?;
            register_module_pdata(&mut self.k32.pdata, image, base)?;
        }

        let new_entries: Vec<(u64, u64)> = new_images
            .iter()
            .zip(&new_bases)
            .map(|(img, &base)| {
                let rva = img.headers().entry_rva;
                (base, if rva != 0 { base + u64::from(rva) } else { 0 })
            })
            .collect();
        for (i, (name, (base, entry_va))) in new_names
            .into_iter()
            .zip(new_entries.iter().copied())
            .enumerate()
        {
            self.k32.modules.push(LoadedModule {
                name,
                base,
                size: u64::from(new_images[existing_count + i].mapped_size()),
                entry_va,
                exports: std::mem::take(&mut all_exports[existing_count + i]),
                ref_count: 1,
                pinned: false,
                thread_calls: true,
            });
            self.attach_modules.push(lifecycle::ThreadAttachModule {
                base,
                entry: entry_va,
                tls_callbacks: tls_callbacks[i].clone(),
            });
        }

        let sub_rsp = ((state.regs[RSP].saturating_sub(0x40)) & !0xf).wrapping_sub(8);
        for &idx in &init_order {
            let (base, entry_va) = new_entries[idx];
            for &cb in &tls_callbacks[idx] {
                if let CallOutcome::Stopped(stop) =
                    self.call_at(cb, [base, DLL_PROCESS_ATTACH, 0, 0], sub_rsp)?
                {
                    return Ok(Some(stop));
                }
            }
            if entry_va != 0 {
                match self.call_at(entry_va, [base, DLL_PROCESS_ATTACH, 0, 0], sub_rsp)? {
                    CallOutcome::ThreadExit(code) => {
                        return Ok(Some(ConsoleStop::GuestExit(code)));
                    }
                    CallOutcome::Yield => {}
                    CallOutcome::Returned(val) if val as u32 == 0 => {
                        self.k32.modules.retain(|m| m.base != base);
                        self.k32
                            .set_last_error(self.memory, kernel32::ERROR_MOD_NOT_FOUND)?;
                        state.regs[0] = 0;
                        return Ok(None);
                    }
                    CallOutcome::Returned(_) => {}
                    CallOutcome::Stopped(stop) => return Ok(Some(stop)),
                }
            }
        }

        state.regs[0] = new_bases[0];
        Ok(None)
    }

    fn free_library(
        &mut self,
        state: &mut ScalarState,
        handle: u64,
    ) -> io::Result<Option<ConsoleStop>> {
        const RSP: usize = 4;
        const DLL_PROCESS_DETACH: u64 = 0;

        if handle == self.k32.exe_base || kernel32::builtin_dll_for_handle(handle).is_some() {
            state.regs[0] = 1;
            return Ok(None);
        }
        let Some(idx) = self.k32.modules.iter().position(|m| m.base == handle) else {
            self.k32
                .set_last_error(self.memory, kernel32::ERROR_INVALID_HANDLE)?;
            state.regs[0] = 0;
            return Ok(None);
        };
        if self.k32.modules[idx].pinned {
            state.regs[0] = 1;
            return Ok(None);
        }
        self.k32.modules[idx].ref_count = self.k32.modules[idx].ref_count.saturating_sub(1);
        if self.k32.modules[idx].ref_count == 0 {
            let removed = self.k32.modules.remove(idx);
            if removed.entry_va != 0 {
                let sub_rsp = ((state.regs[RSP].saturating_sub(0x40)) & !0xf).wrapping_sub(8);
                if let CallOutcome::Stopped(stop) = self.call_at(
                    removed.entry_va,
                    [removed.base, DLL_PROCESS_DETACH, 0, 0],
                    sub_rsp,
                )? {
                    return Ok(Some(stop));
                }
            }
            #[cfg(all(
                target_arch = "aarch64",
                any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                )
            ))]
            if let Some(jit) = self.jit.as_mut() {
                jit.invalidate_range(removed.base, removed.size);
            }
        }
        state.regs[0] = 1;
        Ok(None)
    }

    fn run_qsort(
        &mut self,
        base: u64,
        nmemb: u64,
        size: u64,
        compar: u64,
        sub_rsp: u64,
    ) -> io::Result<Option<ConsoleStop>> {
        const MAX_SORT_BYTES: u64 = 16 << 20;
        if nmemb <= 1 || size == 0 || base == 0 || compar == 0 {
            return Ok(None);
        }
        nmemb
            .checked_mul(size)
            .filter(|&v| v <= MAX_SORT_BYTES)
            .ok_or_else(|| runtime_error("CRT qsort array exceeds limit"))?;
        let n = nmemb as usize;
        let elem_size = size as usize;
        let mut buf_a = vec![0u8; elem_size];
        let mut buf_b = vec![0u8; elem_size];

        let swap_elems = |memory: &mut GuestAddressSpace,
                          i: usize,
                          j: usize,
                          a: &mut [u8],
                          b: &mut [u8]|
         -> io::Result<()> {
            if i == j {
                return Ok(());
            }
            let pa = base.wrapping_add((i as u64).wrapping_mul(size));
            let pb = base.wrapping_add((j as u64).wrapping_mul(size));
            memory.read(pa, a).map_err(runtime_error)?;
            memory.read(pb, b).map_err(runtime_error)?;
            memory.write(pa, b).map_err(runtime_error)?;
            memory.write(pb, a).map_err(runtime_error)?;
            Ok(())
        };

        for start in (0..n / 2).rev() {
            let mut root = start;
            loop {
                let left = root * 2 + 1;
                if left >= n {
                    break;
                }
                let mut largest = root;
                let pa = base.wrapping_add((left as u64).wrapping_mul(size));
                let pb = base.wrapping_add((largest as u64).wrapping_mul(size));
                match self.call_at(compar, [pa, pb, 0, 0], sub_rsp)? {
                    CallOutcome::Stopped(stop) => return Ok(Some(stop)),
                    CallOutcome::Returned(v) if (v as i32) > 0 => largest = left,
                    CallOutcome::Returned(_) => {}
                    CallOutcome::ThreadExit(_) | CallOutcome::Yield => {}
                }
                let right = left + 1;
                if right < n {
                    let pa = base.wrapping_add((right as u64).wrapping_mul(size));
                    let pb = base.wrapping_add((largest as u64).wrapping_mul(size));
                    match self.call_at(compar, [pa, pb, 0, 0], sub_rsp)? {
                        CallOutcome::Stopped(stop) => return Ok(Some(stop)),
                        CallOutcome::Returned(v) if (v as i32) > 0 => largest = right,
                        CallOutcome::Returned(_) => {}
                        CallOutcome::ThreadExit(_) | CallOutcome::Yield => {}
                    }
                }
                if largest == root {
                    break;
                }
                swap_elems(self.memory, root, largest, &mut buf_a, &mut buf_b)?;
                root = largest;
            }
        }

        for end in (1..n).rev() {
            swap_elems(self.memory, 0, end, &mut buf_a, &mut buf_b)?;
            let mut root = 0;
            loop {
                let left = root * 2 + 1;
                if left >= end {
                    break;
                }
                let mut largest = root;
                let pa = base.wrapping_add((left as u64).wrapping_mul(size));
                let pb = base.wrapping_add((largest as u64).wrapping_mul(size));
                match self.call_at(compar, [pa, pb, 0, 0], sub_rsp)? {
                    CallOutcome::Stopped(stop) => return Ok(Some(stop)),
                    CallOutcome::Returned(v) if (v as i32) > 0 => largest = left,
                    CallOutcome::Returned(_) => {}
                    CallOutcome::ThreadExit(_) | CallOutcome::Yield => {}
                }
                let right = left + 1;
                if right < end {
                    let pa = base.wrapping_add((right as u64).wrapping_mul(size));
                    let pb = base.wrapping_add((largest as u64).wrapping_mul(size));
                    match self.call_at(compar, [pa, pb, 0, 0], sub_rsp)? {
                        CallOutcome::Stopped(stop) => return Ok(Some(stop)),
                        CallOutcome::Returned(v) if (v as i32) > 0 => largest = right,
                        CallOutcome::Returned(_) => {}
                        CallOutcome::ThreadExit(_) | CallOutcome::Yield => {}
                    }
                }
                if largest == root {
                    break;
                }
                swap_elems(self.memory, root, largest, &mut buf_a, &mut buf_b)?;
                root = largest;
            }
        }
        Ok(None)
    }

    fn run_bsearch(
        &mut self,
        key: u64,
        base: u64,
        nmemb: u64,
        size: u64,
        compar: u64,
        sub_rsp: u64,
    ) -> io::Result<Result<u64, ConsoleStop>> {
        if nmemb == 0 || size == 0 || key == 0 || base == 0 || compar == 0 {
            return Ok(Ok(0));
        }
        let mut lo = 0u64;
        let mut hi = nmemb;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let elem = base.wrapping_add(mid.wrapping_mul(size));
            match self.call_at(compar, [key, elem, 0, 0], sub_rsp)? {
                CallOutcome::Stopped(stop) => return Ok(Err(stop)),
                CallOutcome::ThreadExit(_) | CallOutcome::Yield => return Ok(Ok(0)),
                CallOutcome::Returned(v) => {
                    let cmp = v as i32;
                    if cmp < 0 {
                        hi = mid;
                    } else if cmp > 0 {
                        lo = mid + 1;
                    } else {
                        return Ok(Ok(elem));
                    }
                }
            }
        }
        Ok(Ok(0))
    }

    fn take_process_stop(&mut self) -> Option<ConsoleStop> {
        self.pending_stop.take()
    }

    fn thread_live(&self, index: usize) -> bool {
        let thread = &self.threads[index];
        !thread.exited
            && !self.k32.thread_is_exited(thread.id)
            && self.k32.thread_suspend_count(thread.id) == 0
    }

    fn thread_runnable(&self, index: usize) -> bool {
        let thread = &self.threads[index];
        self.thread_live(index) && !thread.waiting && (!thread.started || thread.saved.is_some())
    }

    fn has_other_ready(&self) -> bool {
        self.threads
            .iter()
            .enumerate()
            .any(|(index, _)| index != self.current && self.thread_runnable(index))
    }

    fn has_other_progress(&self) -> bool {
        self.threads.iter().enumerate().any(|(index, thread)| {
            index != self.current
                && self.thread_live(index)
                && (self.thread_runnable(index) || thread.waiting)
        })
    }

    fn save_current_bounds(&mut self) {
        if let Some(thread) = self.threads.get_mut(self.current) {
            thread.teb_base = self.teb_base;
            thread.tls_array_base = self.tls_array_base;
            thread.stack_end = self.stack_end;
            thread.stack_reserve_low = self.stack_reserve_low;
            thread.committed_low = self.committed_low;
            thread.root_rsp = self.root_rsp;
            thread.exception_depth = self.exception_depth;
        }
    }

    fn activate(&mut self, index: usize) -> io::Result<()> {
        self.save_current_bounds();
        let thread = self
            .threads
            .get(index)
            .ok_or_else(|| runtime_error("AMD64 thread index is invalid"))?;
        self.current = index;
        self.teb_base = thread.teb_base;
        self.tls_array_base = thread.tls_array_base;
        self.stack_end = thread.stack_end;
        self.stack_reserve_low = thread.stack_reserve_low;
        self.committed_low = thread.committed_low;
        self.root_rsp = thread.root_rsp;
        self.exception_depth = thread.exception_depth;
        self.k32.teb_base = thread.teb_base;
        self.k32.current_thread_id = thread.id;
        Ok(())
    }

    fn maybe_yield(
        &mut self,
        state: &mut ScalarState,
        frame_rsp: u64,
    ) -> io::Result<Option<CallOutcome>> {
        self.slice_retired = self.slice_retired.saturating_add(1);
        if self.slice_retired < lifecycle::QUANTUM {
            return Ok(None);
        }
        self.slice_retired = 0;
        if !self.has_other_progress() {
            return Ok(None);
        }
        if self.yield_on_quantum && self.drive_depth == 1 {
            self.save_resume(state, frame_rsp);
            return Ok(Some(CallOutcome::Yield));
        }
        if self.drive_depth > 1 {
            return Ok(None);
        }
        if let Some(stop) = self.run_ready_others()? {
            return Ok(Some(CallOutcome::Stopped(stop)));
        }
        state.gs_base = self.teb_base;
        Ok(None)
    }

    fn save_resume(&mut self, state: &ScalarState, frame_rsp: u64) {
        self.threads[self.current].saved = Some(state.clone());
        self.threads[self.current].saved_frame_rsp = frame_rsp;
    }

    fn run_ready_others(&mut self) -> io::Result<Option<ConsoleStop>> {
        if !self.has_other_progress() {
            return Ok(None);
        }
        let origin = self.current;
        let previous_yield = self.yield_on_quantum;
        self.yield_on_quantum = true;
        let count = self.threads.len();
        for offset in 1..=count {
            let index = (origin + offset) % count;
            if index == origin {
                continue;
            }
            if self.k32.thread_is_exited(self.threads[index].id) {
                self.threads[index].exited = true;
                self.threads[index].saved = None;
                self.threads[index].waiting = false;
                self.threads[index].wait = None;
                continue;
            }
            if !(self.thread_runnable(index)
                || self.thread_live(index) && self.threads[index].waiting)
            {
                continue;
            }
            self.activate(index)?;
            let outcome = self.resume_thread()?;
            match outcome {
                CallOutcome::Stopped(stop) => {
                    self.pending_stop = Some(stop);
                    self.yield_on_quantum = previous_yield;
                    let _ = self.activate(origin);
                    return Ok(Some(stop));
                }
                CallOutcome::ThreadExit(code) => {
                    self.complete_thread_exit(code)?;
                }
                CallOutcome::Returned(value) => {
                    self.complete_thread_exit(value as u32)?;
                }
                CallOutcome::Yield => {}
            }
        }
        self.yield_on_quantum = previous_yield;
        self.activate(origin)?;
        Ok(self.pending_stop)
    }

    fn resume_thread(&mut self) -> io::Result<CallOutcome> {
        if !self.threads[self.current].started {
            return self.start_worker();
        }
        if self.threads[self.current].waiting || self.threads[self.current].wait.is_some() {
            return self.retry_wait();
        }
        if self.threads[self.current].saved.is_some() {
            return self.resume_saved();
        }
        Ok(CallOutcome::Yield)
    }

    fn retry_wait(&mut self) -> io::Result<CallOutcome> {
        let wait = self.threads[self.current].wait.clone();
        match wait {
            Some(lifecycle::ThreadWait::Handles { handles, wait_all }) => {
                if let Some(result) = self.k32.try_wait_handles(&handles, wait_all) {
                    self.threads[self.current].waiting = false;
                    self.threads[self.current].wait = None;
                    let mut state = self.threads[self.current]
                        .saved
                        .take()
                        .ok_or_else(|| runtime_error("AMD64 wait resumed without saved state"))?;
                    state.regs[0] = result;
                    state.gs_base = self.teb_base;
                    let frame_rsp = self.threads[self.current].saved_frame_rsp;
                    self.drive(&mut state, frame_rsp)
                } else {
                    Ok(CallOutcome::Yield)
                }
            }
            Some(lifecycle::ThreadWait::CriticalSection { cs_ptr }) => {
                if !self.k32.critical_section_busy(self.memory, cs_ptr)? {
                    self.k32.enter_critical_section(self.memory, cs_ptr)?;
                    self.threads[self.current].waiting = false;
                    self.threads[self.current].wait = None;
                    self.resume_saved()
                } else {
                    Ok(CallOutcome::Yield)
                }
            }
            Some(lifecycle::ThreadWait::Cond {
                cv: _,
                lock,
                woken,
                timed_out,
            }) => {
                if !woken && !timed_out {
                    return Ok(CallOutcome::Yield);
                }
                if !self.try_reacquire_cond_lock(lock)? {
                    return Ok(CallOutcome::Yield);
                }
                self.threads[self.current].waiting = false;
                self.threads[self.current].wait = None;
                let mut state = self.threads[self.current]
                    .saved
                    .take()
                    .ok_or_else(|| runtime_error("AMD64 wait resumed without saved state"))?;
                state.regs[0] = u64::from(woken && !timed_out);
                if timed_out {
                    self.k32.set_last_error(self.memory, 1460)?;
                }
                state.gs_base = self.teb_base;
                let frame_rsp = self.threads[self.current].saved_frame_rsp;
                self.drive(&mut state, frame_rsp)
            }
            Some(lifecycle::ThreadWait::Srw { lock, exclusive }) => {
                if self.k32.try_acquire_srw(lock, exclusive) {
                    self.threads[self.current].waiting = false;
                    self.threads[self.current].wait = None;
                    self.resume_saved()
                } else {
                    Ok(CallOutcome::Yield)
                }
            }
            Some(lifecycle::ThreadWait::InitOnce {
                once,
                func,
                param,
                context,
            }) => {
                let frame_rsp = self.threads[self.current].saved_frame_rsp;
                let mut state = self.threads[self.current]
                    .saved
                    .take()
                    .ok_or_else(|| runtime_error("AMD64 wait resumed without saved state"))?;
                state.gs_base = self.teb_base;
                match self.run_init_once(&mut state, frame_rsp, once, func, param, context)? {
                    Some(ok) => {
                        self.threads[self.current].waiting = false;
                        self.threads[self.current].wait = None;
                        state.regs[0] = u64::from(ok);
                        self.drive(&mut state, frame_rsp)
                    }
                    None => Ok(CallOutcome::Yield),
                }
            }
            None => {
                self.threads[self.current].waiting = false;
                self.resume_saved()
            }
        }
    }

    fn start_worker(&mut self) -> io::Result<CallOutcome> {
        self.threads[self.current].started = true;
        const DLL_THREAD_ATTACH: u64 = lifecycle::DLL_THREAD_ATTACH;
        let modules = self.attach_modules.clone();
        for module in modules {
            for callback in module.tls_callbacks {
                match self.call(callback, [module.base, DLL_THREAD_ATTACH, 0])? {
                    CallOutcome::Stopped(stop) => return Ok(CallOutcome::Stopped(stop)),
                    CallOutcome::ThreadExit(code) => return Ok(CallOutcome::ThreadExit(code)),
                    CallOutcome::Returned(_) => {}
                    CallOutcome::Yield => return Ok(CallOutcome::Yield),
                }
            }
            if module.entry != 0 && self.k32.thread_calls_enabled(module.base) {
                match self.call(module.entry, [module.base, DLL_THREAD_ATTACH, 0])? {
                    CallOutcome::Stopped(stop) => return Ok(CallOutcome::Stopped(stop)),
                    CallOutcome::ThreadExit(code) => return Ok(CallOutcome::ThreadExit(code)),
                    CallOutcome::Returned(_) => {}
                    CallOutcome::Yield => return Ok(CallOutcome::Yield),
                }
            }
        }
        for &callback in &self.exe_tls_callbacks.clone() {
            match self.call(callback, [self.exe_base, DLL_THREAD_ATTACH, 0])? {
                CallOutcome::Stopped(stop) => return Ok(CallOutcome::Stopped(stop)),
                CallOutcome::ThreadExit(code) => return Ok(CallOutcome::ThreadExit(code)),
                CallOutcome::Returned(_) => {}
                CallOutcome::Yield => return Ok(CallOutcome::Yield),
            }
        }
        let start = self.threads[self.current].start;
        let param = self.threads[self.current].param;
        self.call(start, [param, 0, 0])
    }

    fn resume_saved(&mut self) -> io::Result<CallOutcome> {
        let mut state = self.threads[self.current]
            .saved
            .take()
            .ok_or_else(|| runtime_error("AMD64 thread resumed without saved state"))?;
        state.gs_base = self.teb_base;
        let frame_rsp = self.threads[self.current].saved_frame_rsp;
        self.drive(&mut state, frame_rsp)
    }

    fn complete_thread_exit(&mut self, code: u32) -> io::Result<()> {
        let id = self.threads[self.current].id;
        self.threads[self.current].exited = true;
        self.threads[self.current].saved = None;
        self.threads[self.current].waiting = false;
        self.threads[self.current].wait = None;
        self.k32.mark_thread_exited(id, code);
        const DLL_THREAD_DETACH: u64 = lifecycle::DLL_THREAD_DETACH;
        for module in self.attach_modules.clone() {
            if module.entry != 0 && self.k32.thread_calls_enabled(module.base) {
                let _ = self.call(module.entry, [module.base, DLL_THREAD_DETACH, 0])?;
            }
        }
        Ok(())
    }

    fn exit_current_thread(&mut self, code: u32) -> io::Result<CallOutcome> {
        let live = self.threads.iter().filter(|thread| !thread.exited).count();
        if live <= 1 {
            return Ok(CallOutcome::Stopped(ConsoleStop::GuestExit(code)));
        }
        Ok(CallOutcome::ThreadExit(code))
    }

    fn wait_for_handles(
        &mut self,
        state: &mut ScalarState,
        frame_rsp: u64,
        handles: &[u64],
        wait_all: bool,
        timeout_ms: u32,
    ) -> io::Result<Option<u64>> {
        loop {
            if let Some(result) = self.k32.try_wait_handles(handles, wait_all) {
                return Ok(Some(result));
            }
            if timeout_ms == 0 {
                return Ok(Some(0x102));
            }
            if self.yield_on_quantum {
                self.save_resume(state, frame_rsp);
                self.threads[self.current].waiting = true;
                self.threads[self.current].wait = Some(lifecycle::ThreadWait::Handles {
                    handles: handles.to_vec(),
                    wait_all,
                });
                return Ok(None);
            }
            if !self.has_other_progress() {
                return Ok(Some(0x102));
            }
            if let Some(stop) = self.run_ready_others()? {
                self.pending_stop = Some(stop);
                return Ok(Some(0x102));
            }
            state.gs_base = self.teb_base;
        }
    }

    fn enter_critical_section_wait(
        &mut self,
        state: &mut ScalarState,
        frame_rsp: u64,
        cs_ptr: u64,
    ) -> io::Result<bool> {
        loop {
            if !self.k32.critical_section_busy(self.memory, cs_ptr)? {
                self.k32.enter_critical_section(self.memory, cs_ptr)?;
                return Ok(true);
            }
            if self.yield_on_quantum {
                self.save_resume(state, frame_rsp);
                self.threads[self.current].waiting = true;
                self.threads[self.current].wait =
                    Some(lifecycle::ThreadWait::CriticalSection { cs_ptr });
                return Ok(false);
            }
            if !self.has_other_progress() {
                self.k32.enter_critical_section(self.memory, cs_ptr)?;
                return Ok(true);
            }
            if let Some(stop) = self.run_ready_others()? {
                self.pending_stop = Some(stop);
                return Ok(true);
            }
            state.gs_base = self.teb_base;
        }
    }

    fn run_vectored_handlers(
        &mut self,
        state: &mut ScalarState,
        live_ctx_va: u64,
        exc_ptrs_va: u64,
        sub_rsp: u64,
        cont: bool,
    ) -> io::Result<Option<DispatchResult>> {
        for func in self.k32.vectored_handlers(cont) {
            match self.call_at(func, [exc_ptrs_va, 0, 0, 0], sub_rsp)? {
                CallOutcome::Stopped(stop) => return Ok(Some(DispatchResult::Stopped(stop))),
                CallOutcome::ThreadExit(code) => {
                    return Ok(Some(DispatchResult::Stopped(ConsoleStop::GuestExit(code))));
                }
                CallOutcome::Yield => {}
                CallOutcome::Returned(val) if val as i32 == -1 => {
                    seh::read_context(self.memory, live_ctx_va, state)?;
                    return Ok(Some(DispatchResult::Handled));
                }
                CallOutcome::Returned(_) => {}
            }
        }
        Ok(None)
    }

    fn release_cond_lock(&mut self, lock: lifecycle::CondLock) -> io::Result<()> {
        match lock {
            lifecycle::CondLock::CriticalSection(cs_ptr) => {
                self.k32.leave_critical_section(self.memory, cs_ptr)
            }
            lifecycle::CondLock::Srw { lock, exclusive } => {
                self.k32.release_srw(lock, exclusive);
                Ok(())
            }
        }
    }

    fn try_reacquire_cond_lock(&mut self, lock: lifecycle::CondLock) -> io::Result<bool> {
        match lock {
            lifecycle::CondLock::CriticalSection(cs_ptr) => {
                if self.k32.critical_section_busy(self.memory, cs_ptr)? {
                    Ok(false)
                } else {
                    self.k32.enter_critical_section(self.memory, cs_ptr)?;
                    Ok(true)
                }
            }
            lifecycle::CondLock::Srw { lock, exclusive } => {
                Ok(self.k32.try_acquire_srw(lock, exclusive))
            }
        }
    }

    fn cond_wait_flags(&self) -> (bool, bool) {
        match self.threads[self.current].wait {
            Some(lifecycle::ThreadWait::Cond {
                woken, timed_out, ..
            }) => (woken, timed_out),
            _ => (false, false),
        }
    }

    fn sleep_condition(
        &mut self,
        state: &mut ScalarState,
        frame_rsp: u64,
        cv: u64,
        lock: lifecycle::CondLock,
        timeout_ms: u32,
    ) -> io::Result<Option<bool>> {
        self.release_cond_lock(lock)?;
        self.threads[self.current].wait = Some(lifecycle::ThreadWait::Cond {
            cv,
            lock,
            woken: false,
            timed_out: timeout_ms == 0,
        });
        loop {
            let (woken, timed_out) = self.cond_wait_flags();
            if woken || timed_out {
                if !self.try_reacquire_cond_lock(lock)? {
                    if self.yield_on_quantum {
                        self.save_resume(state, frame_rsp);
                        self.threads[self.current].waiting = true;
                        return Ok(None);
                    }
                    if !self.has_other_progress() {
                        match lock {
                            lifecycle::CondLock::CriticalSection(cs_ptr) => {
                                self.k32.enter_critical_section(self.memory, cs_ptr)?;
                            }
                            lifecycle::CondLock::Srw { lock, exclusive } => {
                                let _ = self.k32.try_acquire_srw(lock, exclusive);
                            }
                        }
                    } else {
                        if let Some(stop) = self.run_ready_others()? {
                            self.pending_stop = Some(stop);
                        }
                        state.gs_base = self.teb_base;
                        continue;
                    }
                }
                self.threads[self.current].waiting = false;
                self.threads[self.current].wait = None;
                if timed_out && !woken {
                    self.k32.set_last_error(self.memory, 1460)?;
                    return Ok(Some(false));
                }
                return Ok(Some(true));
            }
            if self.yield_on_quantum {
                self.save_resume(state, frame_rsp);
                self.threads[self.current].waiting = true;
                return Ok(None);
            }
            if !self.has_other_progress() {
                if let Some(lifecycle::ThreadWait::Cond { timed_out, .. }) =
                    &mut self.threads[self.current].wait
                {
                    *timed_out = true;
                }
                continue;
            }
            if let Some(stop) = self.run_ready_others()? {
                self.pending_stop = Some(stop);
            }
            state.gs_base = self.teb_base;
        }
    }

    fn acquire_srw_wait(
        &mut self,
        state: &mut ScalarState,
        frame_rsp: u64,
        lock: u64,
        exclusive: bool,
    ) -> io::Result<bool> {
        loop {
            if self.k32.try_acquire_srw(lock, exclusive) {
                return Ok(true);
            }
            if self.yield_on_quantum {
                self.save_resume(state, frame_rsp);
                self.threads[self.current].waiting = true;
                self.threads[self.current].wait =
                    Some(lifecycle::ThreadWait::Srw { lock, exclusive });
                return Ok(false);
            }
            if !self.has_other_progress() {
                return Ok(self.k32.try_acquire_srw(lock, exclusive));
            }
            if let Some(stop) = self.run_ready_others()? {
                self.pending_stop = Some(stop);
                return Ok(true);
            }
            state.gs_base = self.teb_base;
        }
    }

    fn run_init_once(
        &mut self,
        state: &mut ScalarState,
        frame_rsp: u64,
        once: u64,
        func: u64,
        param: u64,
        context: u64,
    ) -> io::Result<Option<bool>> {
        loop {
            if let Some(done) = self.k32.once_done(once) {
                if context != 0 {
                    self.memory
                        .write(context, &done.to_le_bytes())
                        .map_err(runtime_error)?;
                }
                return Ok(Some(true));
            }
            if let Some(owner) = self.k32.once_running(once) {
                if owner == self.threads[self.current].id {
                    return Ok(Some(false));
                }
                if self.yield_on_quantum {
                    self.save_resume(state, frame_rsp);
                    self.threads[self.current].waiting = true;
                    self.threads[self.current].wait = Some(lifecycle::ThreadWait::InitOnce {
                        once,
                        func,
                        param,
                        context,
                    });
                    return Ok(None);
                }
                if !self.has_other_progress() {
                    return Ok(Some(false));
                }
                if let Some(stop) = self.run_ready_others()? {
                    self.pending_stop = Some(stop);
                }
                state.gs_base = self.teb_base;
                continue;
            }
            self.k32.once_begin(once);
            let scratch = self.ensure_exception_scratch()?;
            let slot = scratch + 0xc00;
            self.memory
                .write(slot, &0u64.to_le_bytes())
                .map_err(runtime_error)?;
            let sub_rsp = ((state.regs[4].saturating_sub(0x40)) & !0xf).wrapping_sub(8);
            match self.call_at(func, [once, param, slot, 0], sub_rsp)? {
                CallOutcome::Stopped(stop) => {
                    self.k32.once_finish(once, false, 0);
                    self.pending_stop = Some(stop);
                    return Ok(Some(false));
                }
                CallOutcome::ThreadExit(code) => {
                    self.k32.once_finish(once, false, 0);
                    self.pending_stop = Some(ConsoleStop::GuestExit(code));
                    return Ok(Some(false));
                }
                CallOutcome::Yield => {
                    self.k32.once_finish(once, false, 0);
                    return Ok(Some(false));
                }
                CallOutcome::Returned(value) => {
                    let mut buf = [0u8; 8];
                    self.memory.read(slot, &mut buf).map_err(runtime_error)?;
                    let ctx = u64::from_le_bytes(buf);
                    let ok = value as u32 != 0;
                    self.k32.once_finish(once, ok, ctx);
                    if ok && context != 0 {
                        self.memory
                            .write(context, &ctx.to_le_bytes())
                            .map_err(runtime_error)?;
                    }
                    return Ok(Some(ok));
                }
            }
        }
    }

    fn wake_condition(&mut self, cv: u64, all: bool) {
        for thread in &mut self.threads {
            if let Some(lifecycle::ThreadWait::Cond {
                cv: wait_cv,
                woken,
                timed_out,
                ..
            }) = &mut thread.wait
                && *wait_cv == cv
                && !*woken
                && !*timed_out
            {
                *woken = true;
                thread.waiting = false;
                if !all {
                    break;
                }
            }
        }
    }

    fn create_guest_thread(
        &mut self,
        start: u64,
        param: u64,
        flags: u32,
        stack_size: u64,
        thread_id_ptr: u64,
    ) -> io::Result<u64> {
        if self.threads.len() >= lifecycle::MAX_THREADS {
            self.k32
                .set_last_error(self.memory, kernel32::ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let commit = stack_size
            .max(lifecycle::THREAD_STACK_COMMIT)
            .checked_next_multiple_of(PAGE)
            .unwrap_or(lifecycle::THREAD_STACK_COMMIT);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let Some(stack_base) = self
            .k32
            .alloc_pages(self.memory, ALLOC_GRANULARITY, commit, rw)?
        else {
            self.k32
                .set_last_error(self.memory, kernel32::ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        let Some(teb_base) = self
            .k32
            .alloc_pages(self.memory, ALLOC_GRANULARITY, PAGE, rw)?
        else {
            return Ok(0);
        };
        let tls_array_base = if self.tls_slot_count == 0 {
            0
        } else {
            self.clone_static_tls()?
        };
        let (id, handle) = self.k32.alloc_thread_ids();
        let stack_end = stack_base + commit;
        let root_rsp = (stack_end - 8) & !0xf;
        let root_rsp = root_rsp - 8;
        init_thread_teb(
            self.memory,
            teb_base,
            self.peb_base,
            self.exe_base,
            stack_end,
            stack_base,
            tls_array_base,
        )?;
        self.memory
            .write(teb_base + 0x48, &u64::from(id).to_le_bytes())
            .map_err(runtime_error)?;
        let suspend = u32::from(flags & lifecycle::CREATE_SUSPENDED != 0);
        self.k32.register_thread(id, handle, suspend);
        self.threads.push(lifecycle::GuestThread {
            id,
            teb_base,
            tls_array_base,
            stack_end,
            stack_reserve_low: stack_base,
            committed_low: stack_base,
            root_rsp,
            start,
            param,
            saved: None,
            saved_frame_rsp: root_rsp,
            started: false,
            exited: false,
            waiting: false,
            wait: None,
            exception_depth: 0,
        });
        if thread_id_ptr != 0 {
            self.memory
                .write(thread_id_ptr, &id.to_le_bytes())
                .map_err(runtime_error)?;
        }
        self.k32.set_last_error(self.memory, 0)?;
        Ok(handle)
    }

    fn clone_static_tls(&mut self) -> io::Result<u64> {
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let array = self
            .k32
            .alloc_pages(self.memory, ALLOC_GRANULARITY, PAGE, rw)?
            .ok_or_else(|| runtime_error("AMD64 thread TLS array allocation failed"))?;
        for template in self.tls_templates.clone() {
            let block = self
                .k32
                .alloc_pages(self.memory, ALLOC_GRANULARITY, template.block_size, rw)?
                .ok_or_else(|| runtime_error("AMD64 thread TLS block allocation failed"))?;
            self.memory
                .write(block, &template.bytes)
                .map_err(runtime_error)?;
            self.memory
                .write(array + u64::from(template.slot) * 8, &block.to_le_bytes())
                .map_err(runtime_error)?;
        }
        Ok(array)
    }

    fn republish_static_tls(&mut self) -> io::Result<()> {
        if self.tls_templates.is_empty() {
            return Ok(());
        }
        let templates = self.tls_templates.clone();
        for index in 0..self.threads.len() {
            if index == self.current {
                continue;
            }
            let array = self.threads[index].tls_array_base;
            if array == 0 {
                continue;
            }
            for template in &templates {
                let mut slot = [0u8; 8];
                if self
                    .memory
                    .read(array + u64::from(template.slot) * 8, &mut slot)
                    .is_ok()
                    && u64::from_le_bytes(slot) != 0
                {
                    continue;
                }
                let rw = Permissions {
                    read: true,
                    write: true,
                    execute: false,
                };
                let Some(block) = self.k32.alloc_pages(
                    self.memory,
                    ALLOC_GRANULARITY,
                    template.block_size,
                    rw,
                )?
                else {
                    continue;
                };
                self.memory
                    .write(block, &template.bytes)
                    .map_err(runtime_error)?;
                self.memory
                    .write(array + u64::from(template.slot) * 8, &block.to_le_bytes())
                    .map_err(runtime_error)?;
            }
        }
        Ok(())
    }
}

fn fault_to_exception(err: &ScalarStepError) -> Option<(u32, Vec<u64>)> {
    const STATUS_ACCESS_VIOLATION: u32 = 0xC000_0005;
    const STATUS_DATATYPE_MISALIGNMENT: u32 = 0x8000_0002;
    const STATUS_FLOAT_INVALID_OPERATION: u32 = 0xC000_0090;
    const STATUS_INTEGER_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
    match err {
        ScalarStepError::DivideError => Some((STATUS_INTEGER_DIVIDE_BY_ZERO, Vec::new())),
        ScalarStepError::Read(
            MemoryError::Unmapped(addr) | MemoryError::PermissionDenied { address: addr, .. },
        ) => Some((STATUS_ACCESS_VIOLATION, vec![0, *addr])),
        ScalarStepError::Write(
            MemoryError::Unmapped(addr) | MemoryError::PermissionDenied { address: addr, .. },
        ) => Some((STATUS_ACCESS_VIOLATION, vec![1, *addr])),
        ScalarStepError::Fetch(
            MemoryError::Unmapped(addr) | MemoryError::PermissionDenied { address: addr, .. },
        ) => Some((STATUS_ACCESS_VIOLATION, vec![8, *addr])),
        ScalarStepError::MisalignedSimd(_) => Some((STATUS_DATATYPE_MISALIGNMENT, Vec::new())),
        ScalarStepError::SimdException => Some((STATUS_FLOAT_INVALID_OPERATION, Vec::new())),
        _ => None,
    }
}

fn dll_init_order(
    dll_images: &[Pe64Image<'_>],
    by_name: &HashMap<String, usize>,
) -> io::Result<Vec<usize>> {
    let mut deps = Vec::with_capacity(dll_images.len());
    for image in dll_images {
        let mut list = Vec::new();
        for imp in image.imports().map_err(invalid_pe)? {
            if let Some(&dep) = by_name.get(&imp.dll.to_ascii_lowercase()) {
                list.push(dep);
            }
        }
        for exp in image.exports().map_err(invalid_pe)? {
            if let ExportTarget::Forwarder(fwd) = exp.target
                && let Ok((fwd_dll, _)) = parse_forwarder(&fwd)
                && let Some(&dep) = by_name.get(&fwd_dll)
            {
                list.push(dep);
            }
        }
        deps.push(list);
    }
    fn visit(idx: usize, deps: &[Vec<usize>], visited: &mut [bool], out: &mut Vec<usize>) {
        if visited[idx] {
            return;
        }
        visited[idx] = true;
        for &dep in &deps[idx] {
            visit(dep, deps, visited, out);
        }
        out.push(idx);
    }
    let mut visited = vec![false; dll_images.len()];
    let mut order = Vec::with_capacity(dll_images.len());
    for i in 0..dll_images.len() {
        visit(i, &deps, &mut visited, &mut order);
    }
    Ok(order)
}

#[allow(clippy::too_many_arguments)]
fn setup_module_tls(
    memory: &mut GuestAddressSpace,
    image: &Pe64Image<'_>,
    actual_base: u64,
    module_limit: u64,
    occupied: &mut Vec<Range<u64>>,
    total_image_bytes: &mut u64,
    tls_array_base: &mut u64,
    tls_slot_count: &mut u32,
    tls_templates: &mut Vec<lifecycle::StaticTlsTemplate>,
) -> io::Result<Vec<u64>> {
    let Some(tls) = image.tls().map_err(invalid_pe)? else {
        return Ok(Vec::new());
    };
    let rw = Permissions {
        read: true,
        write: true,
        execute: false,
    };
    if *tls_array_base == 0 {
        *total_image_bytes = total_image_bytes
            .checked_add(PAGE)
            .filter(|&total| total <= IMAGE_LIMIT)
            .ok_or_else(|| unsupported("AMD64 TLS array exceeds the memory limit"))?;
        let array_base = allocate_module_base(ALLOC_GRANULARITY, PAGE, module_limit, occupied)?;
        memory
            .map_zeroed(array_base, PAGE, rw)
            .map_err(runtime_error)?;
        occupied.push(array_base..array_base + PAGE);
        *tls_array_base = array_base;
    }
    let slot = *tls_slot_count;
    if u64::from(slot) * 8 + 8 > PAGE {
        return Err(unsupported("AMD64 static TLS slot limit exceeded"));
    }
    *tls_slot_count += 1;

    let delta = actual_base.wrapping_sub(image.headers().image_base);
    if tls.index_va != 0 {
        memory
            .write(tls.index_va.wrapping_add(delta), &slot.to_le_bytes())
            .map_err(runtime_error)?;
    }

    let raw_len = tls.raw_end_va.saturating_sub(tls.raw_start_va);
    let total_len = raw_len
        .checked_add(u64::from(tls.zero_fill))
        .ok_or_else(|| unsupported("AMD64 static TLS block size overflows"))?;
    let block_size = total_len
        .max(PAGE)
        .checked_next_multiple_of(PAGE)
        .ok_or_else(|| unsupported("AMD64 static TLS block size overflows"))?;
    *total_image_bytes = total_image_bytes
        .checked_add(block_size)
        .filter(|&total| total <= IMAGE_LIMIT)
        .ok_or_else(|| unsupported("AMD64 static TLS block exceeds the memory limit"))?;
    let block_base = allocate_module_base(ALLOC_GRANULARITY, block_size, module_limit, occupied)?;
    memory
        .map_zeroed(block_base, block_size, rw)
        .map_err(runtime_error)?;
    occupied.push(block_base..block_base + block_size);

    let mut template = vec![0u8; block_size as usize];
    if raw_len > 0 {
        memory
            .read(
                tls.raw_start_va.wrapping_add(delta),
                &mut template[..raw_len as usize],
            )
            .map_err(runtime_error)?;
        memory.write(block_base, &template).map_err(runtime_error)?;
    }
    memory
        .write(
            *tls_array_base + u64::from(slot) * 8,
            &block_base.to_le_bytes(),
        )
        .map_err(runtime_error)?;
    tls_templates.push(lifecycle::StaticTlsTemplate {
        slot,
        bytes: template,
        block_size,
    });

    let callbacks = image.tls_callbacks(&tls).map_err(invalid_pe)?;
    Ok(callbacks
        .into_iter()
        .map(|cb| cb.wrapping_add(delta))
        .collect())
}

fn validate_loader_directories(headers: &Pe64Headers) -> io::Result<()> {
    // Import and TLS RVAs can carry real entries even when their advisory size
    // is zero. Reject one-sided directories and unsupported loader tables.
    let imports = headers.dirs[dir::IMPORT];
    let tls = headers.dirs[dir::TLS];
    const CLR: usize = 14;
    if (imports.rva == 0) != (imports.size == 0)
        || (tls.rva == 0) != (tls.size == 0)
        || [dir::LOAD_CONFIG, dir::BOUND_IMPORT, dir::DELAY_IMPORT, CLR]
            .iter()
            .any(|&i| {
                let directory = headers.dirs[i];
                directory.rva != 0 || directory.size != 0
            })
    {
        return Err(unsupported(
            "AMD64 console image requires Windows loader services",
        ));
    }
    Ok(())
}

fn validate_page_aligned_regions(image: &Pe64Image<'_>) -> io::Result<()> {
    if image.regions().iter().any(|r| {
        !u64::from(r.rva).is_multiple_of(PAGE) || !u64::from(r.virtual_size).is_multiple_of(PAGE)
    }) {
        return Err(unsupported("AMD64 image regions must be page-aligned"));
    }
    Ok(())
}

fn validate_dll_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.bytes().any(|b| matches!(b, b'/' | b'\\' | b':' | 0))
    {
        return Err(unsupported("AMD64 import name must be a single file name"));
    }
    Ok(())
}

fn read_app_local_dll(dir: &Path, name: &str) -> io::Result<Option<Executable>> {
    validate_dll_name(name)?;
    let exact = dir.join(name);
    let candidate = match fs::metadata(&exact) {
        Ok(meta) if meta.is_file() => Some(exact),
        Ok(_) => return Err(unsupported("AMD64 imported DLL must be a regular file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut found = None;
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let file_name = entry.file_name();
                if file_name
                    .to_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(name))
                {
                    if !entry.metadata()?.is_file() {
                        return Err(unsupported("AMD64 imported DLL must be a regular file"));
                    }
                    found = Some(entry.path());
                    break;
                }
            }
            found
        }
        Err(err) => return Err(err),
    };
    let Some(path) = candidate else {
        return Ok(None);
    };
    let file = File::open(path)?;
    let Some(source) = Amd64Source::probe(file)? else {
        return Err(unsupported("AMD64 imported module is not an AMD64 PE"));
    };
    Ok(Some(source.snapshot()?))
}

fn overlaps(occupied: &[Range<u64>], range: &Range<u64>) -> bool {
    occupied
        .iter()
        .any(|used| range.start < used.end && used.start < range.end)
}

fn loaded_exe_base(image: &Pe64Image<'_>, stack_reserve_low: u64) -> io::Result<u64> {
    let headers = image.headers();
    let size = u64::from(image.mapped_size());
    let stack_guard = stack_reserve_low - PAGE;
    let thunk_base = stack_guard - 3 * PAGE;
    let module_limit = thunk_base - PAGE;
    let occupied = thunk_base..STACK_TOP;
    allocate_module_base(
        headers.image_base,
        size,
        module_limit,
        std::slice::from_ref(&occupied),
    )
}

fn allocate_module_base(
    preferred: u64,
    size: u64,
    stack_guard: u64,
    occupied: &[Range<u64>],
) -> io::Result<u64> {
    if preferred >= PAGE
        && preferred.is_multiple_of(PAGE)
        && preferred
            .checked_add(size)
            .is_some_and(|end| end <= stack_guard)
        && !overlaps(occupied, &(preferred..preferred + size))
    {
        return Ok(preferred);
    }
    let start = preferred
        .max(ALLOC_GRANULARITY)
        .checked_next_multiple_of(ALLOC_GRANULARITY)
        .unwrap_or(ALLOC_GRANULARITY);
    for initial in [start, ALLOC_GRANULARITY] {
        let mut candidate = initial;
        while let Some(end) = candidate.checked_add(size) {
            if end > stack_guard {
                break;
            }
            if let Some(conflict) = occupied
                .iter()
                .find(|used| candidate < used.end && used.start < end)
            {
                let Some(next) = conflict.end.checked_next_multiple_of(ALLOC_GRANULARITY) else {
                    break;
                };
                if next <= candidate {
                    break;
                }
                candidate = next;
            } else {
                return Ok(candidate);
            }
        }
    }
    Err(unsupported("AMD64 module address space exhausted"))
}

fn preferred_range_fits(base: u64, size: u64, module_limit: u64) -> bool {
    base.checked_add(size)
        .is_some_and(|end| end <= module_limit)
}

fn image_has_relocations(image: &Pe64Image<'_>) -> bool {
    let headers = image.headers();
    headers.dirs[dir::BASERELOC].is_present()
        && headers.characteristics & file_flags::RELOCS_STRIPPED == 0
}

fn apply_image_relocations(
    memory: &mut GuestAddressSpace,
    image: &Pe64Image<'_>,
    base: u64,
) -> io::Result<()> {
    if base == image.headers().image_base {
        return Ok(());
    }
    for fixup in image.relocations_for(base).map_err(invalid_pe)? {
        memory
            .write(base + u64::from(fixup.rva), &fixup.value.to_le_bytes())
            .map_err(runtime_error)?;
    }
    Ok(())
}

fn map_image_writable(
    memory: &mut GuestAddressSpace,
    image: &Pe64Image<'_>,
    base: u64,
    map_write: Permissions,
) -> io::Result<()> {
    for region in image.regions() {
        let address = base + u64::from(region.rva);
        let size = u64::from(region.virtual_size);
        memory
            .map_zeroed(address, size, map_write)
            .map_err(map_error)?;
        memory.write(address, region.data).map_err(map_error)?;
    }
    Ok(())
}

fn protect_image(
    memory: &mut GuestAddressSpace,
    image: &Pe64Image<'_>,
    base: u64,
) -> io::Result<()> {
    for region in image.regions() {
        let address = base + u64::from(region.rva);
        let size = u64::from(region.virtual_size);
        memory
            .protect(
                address,
                size,
                Permissions {
                    read: region.characteristics & scn::MEM_READ != 0,
                    write: region.characteristics & scn::MEM_WRITE != 0,
                    execute: region.characteristics & scn::MEM_EXECUTE != 0,
                },
            )
            .map_err(map_error)?;
    }
    Ok(())
}

fn resolve_export_target(
    start_dll: &str,
    start_sym: ExportLookup,
    by_name: &HashMap<String, usize>,
    dll_bases: &[u64],
    dll_exports: &[Vec<Export>],
    thunks: &mut ThunkTable,
) -> io::Result<u64> {
    let mut cur_dll = start_dll.to_string();
    let mut cur_sym = start_sym;
    for _ in 0..MAX_FORWARDER_DEPTH {
        if let Some(&dll_index) = by_name.get(&cur_dll) {
            let dll_base = dll_bases[dll_index];
            let exports = &dll_exports[dll_index];
            let export = match &cur_sym {
                ExportLookup::Name(name) => exports
                    .iter()
                    .find(|entry| entry.name.as_deref() == Some(name.as_str())),
                ExportLookup::Ordinal(ordinal) => {
                    exports.iter().find(|entry| entry.ordinal == *ordinal)
                }
            }
            .ok_or_else(|| unsupported("AMD64 imported symbol not found"))?;
            match &export.target {
                ExportTarget::Rva(rva) => return Ok(dll_base + u64::from(*rva)),
                ExportTarget::Forwarder(fwd) => {
                    let (next_dll, next_sym) = parse_forwarder(fwd)?;
                    cur_dll = next_dll;
                    cur_sym = next_sym;
                }
            }
        } else if Thunk::is_builtin_dll(&cur_dll) {
            let thunk = match &cur_sym {
                ExportLookup::Name(name) => Thunk::resolve(&cur_dll, name)
                    .ok_or_else(|| unsupported("AMD64 imported builtin symbol is not supported"))?,
                ExportLookup::Ordinal(_) => {
                    return Err(unsupported(
                        "AMD64 builtin ordinal imports are not supported",
                    ));
                }
            };
            return thunks.register(thunk);
        } else {
            return Err(unsupported("AMD64 imported DLL not loaded"));
        }
    }
    Err(unsupported(
        "AMD64 forwarded export chain exceeded depth limit",
    ))
}

fn bind_imports(
    memory: &mut GuestAddressSpace,
    image: &Pe64Image<'_>,
    module_base: u64,
    by_name: &HashMap<String, usize>,
    dll_bases: &[u64],
    dll_exports: &[Vec<Export>],
    thunks: &mut ThunkTable,
) -> io::Result<()> {
    for import_module in image.imports().map_err(invalid_pe)? {
        let key = import_module.dll.to_ascii_lowercase();
        if !by_name.contains_key(&key) && !Thunk::is_builtin_dll(&key) {
            return Err(unsupported("AMD64 imported DLL not loaded"));
        }
        for import in import_module.imports {
            let lookup = match &import.name {
                ImportName::Name { name, .. } => ExportLookup::Name(name.clone()),
                ImportName::Ordinal(ordinal) => ExportLookup::Ordinal(*ordinal),
            };
            let target_va =
                resolve_export_target(&key, lookup, by_name, dll_bases, dll_exports, thunks)?;
            memory
                .write(
                    module_base + u64::from(import.iat_rva),
                    &target_va.to_le_bytes(),
                )
                .map_err(runtime_error)?;
        }
    }
    Ok(())
}

fn register_module_pdata(
    pdata: &mut seh::FunctionTableRegistry,
    image: &Pe64Image<'_>,
    base: u64,
) -> io::Result<()> {
    let functions = image.runtime_functions().map_err(invalid_pe)?;
    if !functions.is_empty() {
        let pdata_rva = image.headers().dirs[dir::EXCEPTION].rva;
        pdata.add_static(seh::StaticModulePdata {
            image_base: base,
            image_size: u64::from(image.mapped_size()),
            pdata_va: base + u64::from(pdata_rva),
            functions,
        });
    }
    Ok(())
}

fn init_teb_peb(
    memory: &mut GuestAddressSpace,
    teb_base: u64,
    peb_base: u64,
    image_base: u64,
    stack_base: u64,
    stack_limit: u64,
    tls_array_base: u64,
) -> io::Result<()> {
    init_thread_teb(
        memory,
        teb_base,
        peb_base,
        image_base,
        stack_base,
        stack_limit,
        tls_array_base,
    )?;
    memory
        .write(teb_base + 0x48, &1u64.to_le_bytes())
        .map_err(runtime_error)
}

fn init_thread_teb(
    memory: &mut GuestAddressSpace,
    teb_base: u64,
    peb_base: u64,
    image_base: u64,
    stack_base: u64,
    stack_limit: u64,
    tls_array_base: u64,
) -> io::Result<()> {
    for (offset, value) in [
        (0x00u64, u64::MAX),    // NT_TIB64.ExceptionList
        (0x08, stack_base),     // NT_TIB64.StackBase
        (0x10, stack_limit),    // NT_TIB64.StackLimit
        (0x30, teb_base),       // NT_TIB64.Self
        (0x40, 1),              // ClientId.UniqueProcess
        (0x48, 1),              // ClientId.UniqueThread
        (0x58, tls_array_base), // TEB64.ThreadLocalStoragePointer
        (0x60, peb_base),       // TEB64.ProcessEnvironmentBlock
    ] {
        memory
            .write(teb_base + offset, &value.to_le_bytes())
            .map_err(runtime_error)?;
    }
    // PEB64.ImageBaseAddress
    memory
        .write(peb_base + 0x10, &image_base.to_le_bytes())
        .map_err(runtime_error)?;
    Ok(())
}

fn is_amd64(file: &mut (impl Read + Seek)) -> io::Result<bool> {
    file.rewind()?;
    let mut dos = [0; 64];
    if !prefix(file, &mut dos)? || &dos[..2] != b"MZ" {
        return Ok(false);
    }
    let nt = u32::from_le_bytes(dos[0x3c..].try_into().unwrap());
    file.seek(SeekFrom::Start(u64::from(nt)))?;
    let mut coff = [0; 6];
    Ok(prefix(file, &mut coff)? && &coff == b"PE\0\0\x64\x86")
}

fn prefix(file: &mut impl Read, bytes: &mut [u8]) -> io::Result<bool> {
    match file.read_exact(bytes) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

fn stack_size(bytes: u64) -> io::Result<u64> {
    bytes
        .max(PAGE)
        .checked_next_multiple_of(PAGE)
        .filter(|size| *size <= STACK_LIMIT)
        .ok_or_else(|| unsupported("AMD64 stack exceeds its limit"))
}

fn invalid_pe(error: adv_pe::PeError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn map_error(error: impl std::fmt::Debug) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("AMD64 image map failed: {error:?}"),
    )
}

fn runtime_error(error: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("AMD64 guest: {error:?}"))
}

fn unsupported(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

fn memory_fault(error: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("AMD64 memory fault: {error:?}"))
}

fn guest_error(error: ScalarStepError) -> io::Error {
    match error {
        ScalarStepError::Unsupported(_)
        | ScalarStepError::InvalidEncoding
        | ScalarStepError::Incomplete => unsupported("AMD64 unsupported instruction"),
        ScalarStepError::Read(_)
        | ScalarStepError::Write(_)
        | ScalarStepError::Fetch(_)
        | ScalarStepError::NonCanonicalTarget(_) => memory_fault(error),
        other => runtime_error(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const BASE: u64 = 0x140000000;
    const OPTIONAL: usize = 0x98;
    const SECTION: usize = OPTIONAL + 0xf0;

    fn put(v: &mut [u8], offset: usize, data: &[u8]) {
        v[offset..offset + data.len()].copy_from_slice(data);
    }

    fn console_image() -> Vec<u8> {
        let mut v = vec![0; 0x400];
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &0x80u32.to_le_bytes());
        put(&mut v, 0x80, b"PE\0\0\x64\x86\x01\0");
        put(&mut v, 0x94, b"\xf0\0\x22\0");
        put(&mut v, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut v, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [(32, 0x1000u32), (36, 0x200), (56, 0x2000), (60, 0x200)] {
            put(&mut v, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut v, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut v, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        put(&mut v, SECTION, b".text\0\0\0");
        for (offset, value) in [
            (8, 1u32),
            (12, 0x1000),
            (16, 0x200),
            (20, 0x200),
            (36, scn::MEM_READ | scn::MEM_EXECUTE),
        ] {
            put(&mut v, SECTION + offset, &value.to_le_bytes());
        }
        v[0x200] = 0xc3;
        v
    }

    fn kernel32_exit_image(code: u32) -> Vec<u8> {
        let mut v = vec![0; 0x800];
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &0x80u32.to_le_bytes());
        put(&mut v, 0x80, b"PE\0\0\x64\x86\x02\0");
        put(&mut v, 0x94, b"\xf0\0\x22\0");
        put(&mut v, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut v, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x3000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut v, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut v, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut v, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8, &0x2100u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8 + 4, &16u32.to_le_bytes());
        put(&mut v, SECTION, b".text\0\0\0");
        for (offset, value) in [
            (8, 0x200u32),
            (12, 0x1000),
            (16, 0x200),
            (20, 0x200),
            (36, scn::MEM_READ | scn::MEM_EXECUTE),
        ] {
            put(&mut v, SECTION + offset, &value.to_le_bytes());
        }
        put(&mut v, SECTION + 40, b".rdata\0\0");
        for (offset, value) in [
            (8, 0x400u32),
            (12, 0x2000),
            (16, 0x400),
            (20, 0x400),
            (36, scn::MEM_READ),
        ] {
            put(&mut v, SECTION + 40 + offset, &value.to_le_bytes());
        }
        put(
            &mut v,
            0x200,
            &[
                0x48, 0x83, 0xec, 0x28, // sub rsp, 40
                0xb9, 0, 0, 0, 0, // mov ecx, code
                0xff, 0x15, 0xf1, 0x10, 0x00, 0x00, // call [rip+0x10f1] -> IAT
            ],
        );
        put(&mut v, 0x205, &code.to_le_bytes());
        put(&mut v, 0x400, &0x2080u32.to_le_bytes());
        put(&mut v, 0x400 + 12, &0x2040u32.to_le_bytes());
        put(&mut v, 0x400 + 16, &0x2100u32.to_le_bytes());
        put(&mut v, 0x440, b"KERNEL32.dll\0");
        put(&mut v, 0x480, &0x2180u64.to_le_bytes());
        put(&mut v, 0x500, &0x2180u64.to_le_bytes());
        put(&mut v, 0x582, b"ExitProcess\0");
        v
    }

    #[test]
    fn candidate_uses_owned_bytes_and_high_guest_entry() {
        let mut file = console_image();
        let snapshot = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        file[0x200] = 0xcc;
        let layout = snapshot.console_layout().unwrap();
        assert_eq!(layout.entry, BASE + 0x1000);
        assert_eq!(layout.rsp % 16, 8);
        assert_eq!(layout.stack.end - layout.rsp, ENTRY_FRAME);
        assert_eq!(layout.stack.end - layout.stack.start, PAGE);
        let mut instruction = [0];
        layout.image.read(0x1000, &mut instruction).unwrap();
        assert_eq!(instruction, [0xc3]);
    }

    #[test]
    fn probe_keeps_i386_on_its_existing_path() {
        let mut file = console_image();
        put(&mut file, 0x84, &0x14cu16.to_le_bytes());
        assert!(
            Executable::read_candidate(Cursor::new(&file))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn malformed_amd64_never_gets_a_console_layout() {
        let mut file = console_image();
        put(&mut file, OPTIONAL, &0x10bu16.to_le_bytes());
        let snapshot = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert!(snapshot.console_layout().is_err());
    }

    #[test]
    fn refuses_unmapped_entry_and_invalid_stack() {
        for (offset, patch) in [
            (OPTIONAL + 16, 4u32.to_le_bytes().to_vec()),
            (OPTIONAL + 80, 0x9000u64.to_le_bytes().to_vec()),
            (OPTIONAL + 24, (STACK_TOP - PAGE).to_le_bytes().to_vec()),
        ] {
            let mut file = console_image();
            put(&mut file, offset, &patch);
            let snapshot = Executable::read_candidate(Cursor::new(&file))
                .unwrap()
                .unwrap();
            assert!(snapshot.console_layout().is_err(), "field at {offset:#x}");
        }
    }

    #[test]
    fn console_result_is_a_completed_guest_return() {
        let mut file = console_image();
        put(&mut file, 0x200, &[0xb8, 0x49, 0, 0, 0, 0xc3]); // mov eax, 73; ret
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let exit = exe
            .run_console_with_retire_limit(Duration::from_secs(1), 2, None)
            .unwrap();
        assert_eq!(
            exit,
            ConsoleResult {
                stop: ConsoleStop::GuestExit(73),
                instructions: 2,
                entry: BASE + 0x1000
            }
        );
    }

    // spec: EXEC-AMD64-54
    #[test]
    fn console_cpuid_and_rdtsc_return_the_profile_and_advance_the_timestamp() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0x31, 0xc0, // xor eax, eax
                0x0f, 0xa2, // cpuid
                0x83, 0xf8, 0x01, // cmp eax, 1
                0x75, 0x1f, // jne fail
                0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
                0x0f, 0xa2, // cpuid
                0xf7, 0xc2, 0x00, 0x00, 0x00, 0x04, // test edx, 1 << 26
                0x74, 0x10, // jz fail
                0x0f, 0x31, // rdtsc
                0x89, 0xc3, // mov ebx, eax
                0x0f, 0x31, // rdtsc
                0x39, 0xd8, // cmp eax, ebx
                0x76, 0x06, // jbe fail
                0xb8, 0x2a, 0x00, 0x00, 0x00, // mov eax, 42
                0xc3, // ret
                0x31, 0xc0, // xor eax, eax
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_console(Duration::from_secs(1)).unwrap().stop,
            ConsoleStop::GuestExit(42)
        );
    }

    // spec: A64A-AMD64-31 EXEC-AMD64-26 EXEC-AMD64-54
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_cpuid_and_rdtsc_return_the_profile_and_advance_the_timestamp() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, // mov rax, 0
                0x0f, 0xa2, // cpuid
                0x49, 0xb8, 1, 0, 0, 0, 0, 0, 0, 0, // mov r8, 1
                0x44, 0x39, 0xc0, // cmp eax, r8d
                0x75, 0x35, // jne fail
                0x48, 0xb8, 1, 0, 0, 0, 0, 0, 0, 0, // mov rax, 1
                0x0f, 0xa2, // cpuid
                0x49, 0xb8, 0, 0, 0, 0x04, 0, 0, 0, 0, // mov r8, 1 << 26
                0x4c, 0x21, 0xc2, // and rdx, r8
                0x48, 0x85, 0xd2, // test rdx, rdx
                0x74, 0x17, // je fail
                0x0f, 0x31, // rdtsc
                0x49, 0x89, 0xc1, // mov r9, rax
                0x0f, 0x31, // rdtsc
                0x4c, 0x39, 0xc8, // cmp rax, r9
                0x72, 0x0b, // jb fail
                0x48, 0xb8, 0x2a, 0, 0, 0, 0, 0, 0, 0,    // mov rax, 42
                0xc3, // ret
                0x31, 0xc0, // xor eax, eax
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(42));
        assert_eq!(result.outcome.instructions, 18);
        assert_eq!(result.native_instructions, 17);
        assert_eq!(result.checked_read_instructions, 0);
        assert_eq!(result.checked_write_instructions, 0);
    }

    // spec: A64A-AMD64-32 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_mov_imm32_zero_extends_the_guest_exit_code() {
        let mut file = console_image();
        put(&mut file, 0x200, &[0xb8, 0x49, 0, 0, 0, 0xc3]); // mov eax, 73; ret
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(73));
        assert_eq!(result.outcome.instructions, 2);
        assert_eq!(result.native_instructions, 1);
    }

    // spec: A64A-AMD64-23 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_and_or32_zero_extend_and_combine_bits() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0x48, 0xb8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // movabs rax, -1
                0xb9, 0x41, 0, 0, 0, // mov ecx, 0x41
                0x21, 0xc8, // and eax, ecx
                0xba, 0x08, 0, 0, 0, // mov edx, 8
                0x09, 0xd0, // or eax, edx
                0x49, 0xb8, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, // movabs r8, high mask
                0x4c, 0x85, 0xc0, // test rax, r8
                0x75, 0x01, // jne fail
                0xc3, // ret
                0x31, 0xc0, // xor eax, eax
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(73));
        assert_eq!(result.outcome.instructions, 9);
        assert_eq!(result.native_instructions, 8);
    }

    // spec: A64A-AMD64-13 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_carry_rel32_branches_on_borrow() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 1, 0, 0, 0, // mov eax, 1
                0xb9, 2, 0, 0, 0, // mov ecx, 2
                0x29, 0xc8, // sub eax, ecx
                0x0f, 0x82, 0x06, 0, 0, 0, // jb success
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0xb8, 0x49, 0, 0, 0, // success: mov eax, 73
                0x0f, 0x83, 0x01, 0, 0, 0,    // jae fail
                0xc3, // ret
                0xb8, 0, 0, 0, 0,    // fail: mov eax, 0
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(73));
        assert_eq!(result.outcome.instructions, 7);
        assert_eq!(result.native_instructions, 6);
    }

    // spec: A64A-AMD64-13 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_unsigned_above_branches_on_carry_and_zero() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 5, 0, 0, 0, // mov eax, 5
                0xb9, 3, 0, 0, 0, // mov ecx, 3
                0x39, 0xc8, // cmp eax, ecx
                0x0f, 0x87, 0x06, 0, 0, 0, // ja success
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0xb8, 0x49, 0, 0, 0, // success: mov eax, 73
                0xb9, 0x49, 0, 0, 0, // mov ecx, 73
                0x39, 0xc8, // cmp eax, ecx
                0x0f, 0x86, 0x06, 0, 0, 0, // jbe done
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0xc3, // done: ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(73));
        assert_eq!(result.outcome.instructions, 9);
        assert_eq!(result.native_instructions, 8);
    }

    // spec: A64A-AMD64-13 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_signed_less_branches_on_sign_and_overflow() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 0x00, 0x00, 0x00, 0x80, // mov eax, i32::MIN
                0xb9, 1, 0, 0, 0, // mov ecx, 1
                0x39, 0xc8, // cmp eax, ecx
                0x0f, 0x8c, 0x06, 0, 0, 0, // jl success
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0xb8, 0x49, 0, 0, 0, // success: mov eax, 73
                0xb9, 0x49, 0, 0, 0, // mov ecx, 73
                0x39, 0xc8, // cmp eax, ecx
                0x0f, 0x8d, 0x06, 0, 0, 0, // jge done
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0xc3, // done: ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(73));
        assert_eq!(result.outcome.instructions, 9);
        assert_eq!(result.native_instructions, 8);
    }

    // spec: A64A-AMD64-13 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_signed_greater_branches_on_zero_sign_and_overflow() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 1, 0, 0, 0, // mov eax, 1
                0xb9, 0x00, 0x00, 0x00, 0x80, // mov ecx, i32::MIN
                0x39, 0xc8, // cmp eax, ecx
                0x0f, 0x8f, 0x06, 0, 0, 0, // jg success
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0xb8, 0x49, 0, 0, 0, // success: mov eax, 73
                0xb9, 0x49, 0, 0, 0, // mov ecx, 73
                0x39, 0xc8, // cmp eax, ecx
                0x0f, 0x8e, 0x06, 0, 0, 0, // jle done
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0xc3, // done: ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(73));
        assert_eq!(result.outcome.instructions, 9);
        assert_eq!(result.native_instructions, 8);
    }

    // spec: A64A-AMD64-12 A64A-AMD64-13 A64A-AMD64-14 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_parity_conditions_cover_jump_set_and_move() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 3, 0, 0, 0, // mov eax, 3
                0x85, 0xc0, // test eax, eax: nonzero, ZF clear, PF set
                0x0f, 0x8a, 0x06, 0, 0, 0, // jp parity
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0x0f, 0x9a, 0xc2, // parity: setp dl
                0xb9, 1, 0, 0, 0, // mov ecx, 1
                0x39, 0xca, // cmp edx, ecx
                0x0f, 0x84, 0x06, 0, 0, 0, // je matched
                0xb8, 0, 0, 0, 0,    // mov eax, 0
                0xc3, // ret
                0xb8, 0, 0, 0, 0, // matched: mov eax, 0
                0xb9, 0x49, 0, 0, 0, // mov ecx, 73
                0x48, 0x0f, 0x4a, 0xc1, // cmovp rax, rcx
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(73));
        assert_eq!(result.outcome.instructions, 11);
        assert_eq!(result.native_instructions, 10);
    }

    // spec: A64A-AMD64-9 A64A-AMD64-33 A64A-AMD64-34 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_register_integer_forms_reach_the_guest_exit() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 5, 0, 0, 0, // mov eax, 5
                0x83, 0xc0, 3, // add eax, 3
                0xc1, 0xe0, 2, // shl eax, 2
                0xff, 0xc0, // inc eax
                0x6b, 0xc0, 2, // imul eax, eax, 2
                0x0f, 0xc8, // bswap eax
                0xc1, 0xe8, 24,   // shr eax, 24
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(0x42));
        assert_eq!(result.outcome.instructions, 8);
        assert_eq!(result.native_instructions, 7);
    }

    // spec: EXEC-AMD64-26 A64A-AMD64-15
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_memory_integer_forms_reach_the_guest_exit() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 0x40, 0, 0, 0,    // mov eax, 64
                0x50, // push rax
                0xb8, 0, 0, 0, 0, // mov eax, 0
                0x03, 0x04, 0x24, // add eax, [rsp]
                0x83, 0x04, 0x24, 0x02, // add dword [rsp], 2
                0x2b, 0x04, 0x24, // sub eax, [rsp]
                0x59, // pop rcx
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(0xffff_fffe));
        assert_eq!(result.outcome.instructions, 8);
        assert_eq!(result.native_instructions, 2);
        assert_eq!(result.checked_read_instructions, 4);
        assert_eq!(result.checked_write_instructions, 2);
    }

    // spec: EXEC-AMD64-26 A64A-AMD64-15 A64A-AMD64-30 A64A-AMD64-34
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_div_and_indirect_call_reach_the_guest_exit() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 100, 0, 0, 0, // mov eax, 100
                0x31, 0xd2, // xor edx, edx
                0xb9, 7, 0, 0, 0, // mov ecx, 7
                0xf7, 0xf1, // div ecx
                0x6b, 0xc0, 3, // imul eax, eax, 3
                0x48, 0x8d, 0x0d, 0x0b, 0, 0, 0, // lea rcx, [rip+0x0b]
                0xff, 0x11, // call [rcx]
                0xc3, // ret
                0, 0, 0, 0, 0, 0, 0, 0, // padding before the pointer
            ],
        );
        // LEA ends at offset 24, so disp 11 reaches the pointer at offset 35.
        let pointer = 0x200 + 35;
        let callee = pointer + 8;
        put(
            &mut file,
            pointer,
            &(0x1_4000_0000u64 + 0x1000 + (callee - 0x200) as u64).to_le_bytes(),
        );
        put(
            &mut file,
            callee,
            &[
                0x83, 0xc0, 1,    // add eax, 1
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(43));
        assert_eq!(result.outcome.instructions, 10);
        assert_eq!(result.native_instructions, 7);
        assert_eq!(result.checked_read_instructions, 2);
        assert_eq!(result.checked_write_instructions, 1);
    }

    // spec: EXEC-AMD64-17
    #[test]
    fn bounded_console_reports_only_completed_instructions_at_each_limit() {
        let mut file = console_image();
        // mov eax, 4; sub eax, 1; jne to sub; ret
        put(
            &mut file,
            0x200,
            &[0xb8, 4, 0, 0, 0, 0x83, 0xe8, 1, 0x75, 0xfb, 0xc3],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        for (duration, stop, instructions) in [
            (Duration::ZERO, ConsoleStop::TimeLimit, 0),
            (Duration::MAX, ConsoleStop::InstructionLimit, 3),
        ] {
            assert_eq!(
                exe.run_console_with_retire_limit(duration, 3, None)
                    .unwrap(),
                ConsoleResult {
                    stop,
                    instructions,
                    entry: BASE + 0x1000
                },
            );
        }
    }

    // spec: EXEC-AMD64-18
    #[test]
    fn completed_stack_decrement_commits_one_reserved_page_for_local_values() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0x48, 0x81, 0xec, 0x48, 0x10, 0, 0, // sub rsp, 4168
                0x48, 0xc7, 0x04, 0x24, 26, 0, 0, 0, // mov qword [rsp], 26
                0x8b, 0x04, 0x24, // mov eax, [rsp]
                0x48, 0x81, 0xc4, 0x48, 0x10, 0, 0,    // add rsp, 4168
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.console_layout().unwrap().stack,
            STACK_TOP - PAGE..STACK_TOP
        );
        assert_eq!(
            exe.run_console(Duration::from_secs(1)).unwrap(),
            ConsoleResult {
                stop: ConsoleStop::GuestExit(26),
                instructions: 5,
                entry: BASE + 0x1000,
            }
        );
    }

    fn frame_bytes(size: u32) -> Vec<u8> {
        let mut code = Vec::new();
        if size <= 127 {
            code.extend_from_slice(&[0x48, 0x83, 0xec, size as u8]);
        } else {
            code.extend_from_slice(&[0x48, 0x81, 0xec]);
            code.extend_from_slice(&size.to_le_bytes());
        }
        code.extend_from_slice(&[
            0x48, 0xc7, 0x04, 0x24, 26, 0, 0, 0, // mov qword [rsp], 26
            0x8b, 0x04, 0x24, // mov eax, [rsp]
        ]);
        if size <= 127 {
            code.extend_from_slice(&[0x48, 0x83, 0xc4, size as u8]);
        } else {
            code.extend_from_slice(&[0x48, 0x81, 0xc4]);
            code.extend_from_slice(&size.to_le_bytes());
        }
        code.push(0xc3);
        code
    }

    // spec: EXEC-AMD64-18
    #[test]
    fn stack_frames_of_56_136_and_4096_bytes_store_a_local() {
        for size in [56u32, 136, 4096] {
            let mut file = console_image();
            put(&mut file, 0x200, &frame_bytes(size));
            let exe = Executable::read_candidate(Cursor::new(&file))
                .unwrap()
                .unwrap();
            assert_eq!(
                exe.run_console(Duration::from_secs(1)).unwrap().stop,
                ConsoleStop::GuestExit(26),
                "frame {size}"
            );
        }
    }

    // spec: EXEC-AMD64-18
    #[test]
    fn failed_store_below_the_stack_does_not_commit_a_page() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0x48, 0x8d, 0x84, 0x24, 0x00, 0xf0, 0xff, 0xff, // lea rax, [rsp-4096]
                0x48, 0xc7, 0x00, 1, 0, 0, 0, // mov qword [rax], 1
                0xc3,
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert!(exe.run_console(Duration::from_secs(1)).is_err());

        let mut file = console_image();
        put(&mut file, 0x200, &frame_bytes(4096));
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_console(Duration::from_secs(1)).unwrap().stop,
            ConsoleStop::GuestExit(26)
        );
    }

    // spec: A64A-AMD64-9 A64A-AMD64-10 A64A-AMD64-27 EXEC-AMD64-18 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_runs_56_136_and_4096_byte_frames() {
        for size in [56u32, 136, 4096] {
            let mut file = console_image();
            put(&mut file, 0x200, &frame_bytes(size));
            let exe = Executable::read_candidate(Cursor::new(&file))
                .unwrap()
                .unwrap();
            let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
            assert_eq!(
                result.outcome.stop,
                ConsoleStop::GuestExit(26),
                "frame {size}"
            );
            assert_eq!(result.outcome.instructions, 5);
            assert_eq!(result.native_instructions, 2);
            assert_eq!(result.checked_read_instructions, 1);
            assert_eq!(result.checked_write_instructions, 1);
        }

        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0x55, // push rbp
                0x48, 0x89, 0xe5, // mov rbp, rsp
                0x48, 0x83, 0xec, 56, // sub rsp, 56
                0x48, 0xc7, 0x04, 0x24, 26, 0, 0, 0, // mov qword [rsp], 26
                0x8b, 0x04, 0x24, // mov eax, [rsp]
                0x48, 0x89, 0xec, // mov rsp, rbp
                0x5d, // pop rbp
                0xc3,
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(26));
    }

    // spec: EXEC-AMD64-18 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_failed_store_below_the_stack_does_not_commit_a_page() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0x48, 0x8d, 0x84, 0x24, 0x00, 0xf0, 0xff, 0xff, // lea rax, [rsp-4096]
                0x48, 0xc7, 0x00, 1, 0, 0, 0, // mov qword [rax], 1
                0xc3,
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert!(exe.run_jit_console(Duration::from_secs(1)).is_err());

        let mut file = console_image();
        put(&mut file, 0x200, &frame_bytes(4096));
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_jit_console(Duration::from_secs(1))
                .unwrap()
                .outcome
                .stop,
            ConsoleStop::GuestExit(26)
        );
    }

    // spec: EXEC-AMD64-18 EXEC-AMD64-22 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_reads_the_shared_teb_and_updates_stack_limit() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0x65, 0x48, 0x8b, 0x04, 0x25, 0x60, 0, 0, 0, // mov rax, gs:[0x60]
                0x48, 0x8b, 0x40, 0x10, // mov rax, [rax+0x10]
                0x48, 0xba, 0x00, 0x00, 0x00, 0x40, 0x01, 0, 0, 0, // movabs rdx, BASE
                0x48, 0x39, 0xd0, // cmp rax, rdx
                0x74, 0x06, // je +6
                0xb8, 0x01, 0, 0, 0,    // mov eax, 1
                0xc3, // ret
                0x65, 0x48, 0x8b, 0x0c, 0x25, 0x10, 0, 0, 0, // mov rcx, gs:[0x10]
                0x48, 0x81, 0xec, 0x48, 0x10, 0, 0, // sub rsp, 4168
                0x65, 0x48, 0x8b, 0x04, 0x25, 0x10, 0, 0, 0, // mov rax, gs:[0x10]
                0x48, 0x81, 0xc4, 0x48, 0x10, 0, 0, // add rsp, 4168
                0x48, 0x29, 0xc1, // sub rcx, rax
                0x48, 0xc1, 0xe9, 0x08, // shr rcx, 8
                0x48, 0x89, 0xc8, // mov rax, rcx
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_console(Duration::from_secs(1)).unwrap().stop,
            ConsoleStop::GuestExit(16)
        );
        assert_eq!(
            exe.run_jit_console(Duration::from_secs(1))
                .unwrap()
                .outcome
                .stop,
            ConsoleStop::GuestExit(16)
        );
    }

    #[test]
    fn refuses_one_sided_loader_directories() {
        for (directory, rva, size) in [
            (dir::TLS, 0x1100u32, 0u32),
            (dir::TLS, 0, 40),
            (dir::LOAD_CONFIG, 0x1100, 4),
            (dir::DELAY_IMPORT, 0x1100, 0),
            (14, 0x1100, 0),
            (dir::IMPORT, 0x1100, 0),
            (dir::IMPORT, 0, 20),
        ] {
            let mut file = console_image();
            put(&mut file, OPTIONAL + 108, &16u32.to_le_bytes());
            let at = OPTIONAL + 112 + directory * 8;
            put(&mut file, at, &rva.to_le_bytes());
            put(&mut file, at + 4, &size.to_le_bytes());
            let exe = Executable::read_candidate(Cursor::new(&file))
                .unwrap()
                .unwrap();
            assert_eq!(
                exe.run_console(Duration::from_secs(1)).unwrap_err().kind(),
                io::ErrorKind::Unsupported,
                "directory {directory}: {rva:#x}+{size:#x}",
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_section(
        v: &mut [u8],
        index: usize,
        name: &[u8; 8],
        vsize: u32,
        rva: u32,
        raw_size: u32,
        raw_off: u32,
        chars: u32,
    ) {
        let base = SECTION + index * 40;
        put(v, base, name);
        for (offset, value) in [
            (8, vsize),
            (12, rva),
            (16, raw_size),
            (20, raw_off),
            (36, chars),
        ] {
            put(v, base + offset, &value.to_le_bytes());
        }
    }

    fn tls_callback_image() -> Vec<u8> {
        let mut exe = vec![0; 0x800];
        put(&mut exe, 0, b"MZ");
        put(&mut exe, 0x3c, &0x80u32.to_le_bytes());
        put(&mut exe, 0x80, b"PE\0\0\x64\x86\x03\0");
        put(&mut exe, 0x94, b"\xf0\0\x22\0");
        put(&mut exe, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut exe, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 24, &BASE.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x4000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut exe, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut exe, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut exe, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut exe, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 9 * 8, &0x2000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 112 + 9 * 8 + 4, &40u32.to_le_bytes());
        write_section(
            &mut exe,
            0,
            b".text\0\0\0",
            0x100,
            0x1000,
            0x200,
            0x200,
            scn::MEM_READ | scn::MEM_EXECUTE,
        );
        write_section(
            &mut exe,
            1,
            b".rdata\0\0",
            0x100,
            0x2000,
            0x200,
            0x400,
            scn::MEM_READ,
        );
        write_section(
            &mut exe,
            2,
            b".data\0\0\0",
            0x100,
            0x3000,
            0x200,
            0x600,
            scn::MEM_READ | scn::MEM_WRITE,
        );
        put(&mut exe, 0x400, &(BASE + 0x2040).to_le_bytes());
        put(&mut exe, 0x408, &(BASE + 0x2044).to_le_bytes());
        put(&mut exe, 0x410, &(BASE + 0x3004).to_le_bytes());
        put(&mut exe, 0x418, &(BASE + 0x2060).to_le_bytes());
        put(&mut exe, 0x440, &11u32.to_le_bytes());
        put(&mut exe, 0x460, &(BASE + 0x1040).to_le_bytes());
        put(&mut exe, 0x600, &11u32.to_le_bytes());
        // Entry: mov eax, [rip+0x1ffa] ; ret. The loaded dword starts at 11.
        put(&mut exe, 0x200, &[0x8b, 0x05, 0xfa, 0x1f, 0x00, 0x00, 0xc3]);
        // TLS callback: mov dword [rip+0x1fb6], 77 ; ret
        put(
            &mut exe,
            0x240,
            &[
                0xc7, 0x05, 0xb6, 0x1f, 0x00, 0x00, 0x4d, 0x00, 0x00, 0x00, 0xc3,
            ],
        );
        exe
    }

    // spec: EXEC-AMD64-27
    #[test]
    fn interpreter_runs_tls_callback_before_returning_the_updated_value() {
        let exe = Executable::read_candidate(Cursor::new(tls_callback_image()))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_console(Duration::from_secs(1)).unwrap().stop,
            ConsoleStop::GuestExit(77)
        );
    }

    // spec: EXEC-AMD64-26 EXEC-AMD64-27
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_runs_tls_callback_before_returning_the_updated_value() {
        let exe = Executable::read_candidate(Cursor::new(tls_callback_image()))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_jit_console(Duration::from_secs(1))
                .unwrap()
                .outcome
                .stop,
            ConsoleStop::GuestExit(77)
        );
    }

    // spec: EXEC-AMD64-25 EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_runs_import_bearing_images() {
        let file = kernel32_exit_image(47);
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_console(Duration::from_secs(1)).unwrap().stop,
            ConsoleStop::GuestExit(47)
        );
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(47));
    }

    // spec: EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_falls_back_to_the_interpreter_for_a_declined_call() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 0x2a, 0x00, 0x00, 0x00, // mov eax, 42
                0x40, 0xe8, 0x01, 0x00, 0x00, 0x00, // rex call helper
                0xc3, // ret
                0xc3, // helper: ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_console(Duration::from_secs(1)).unwrap().stop,
            ConsoleStop::GuestExit(42)
        );
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(42));
    }

    // spec: EXEC-AMD64-26
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_console_falls_back_to_the_interpreter_for_a_declined_simd_op() {
        let mut file = console_image();
        put(
            &mut file,
            0x200,
            &[
                0xb8, 0x2a, 0x00, 0x00, 0x00, // mov eax, 42
                0x66, 0x0f, 0x6e, 0xc0, // movd xmm0, eax
                0x66, 0x0f, 0x38, 0x1e, 0xc0, // pabsd xmm0, xmm0 (interpreter fallback)
                0x31, 0xc0, // xor eax, eax
                0x66, 0x0f, 0x7e, 0xc0, // movd eax, xmm0
                0xc3, // ret
            ],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_console(Duration::from_secs(1)).unwrap().stop,
            ConsoleStop::GuestExit(42)
        );
        let result = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(result.outcome.stop, ConsoleStop::GuestExit(42));
        assert_eq!(result.outcome.instructions, 6);
        assert_eq!(result.native_instructions, 4);
    }

    // spec: EXEC-AMD64-55
    #[test]
    fn console_failures_distinguish_instruction_memory_and_load_causes() {
        let mut unsupported_image = console_image();
        put(&mut unsupported_image, 0x200, &[0x0f, 0x05, 0xc3]); // syscall; ret
        let unsupported = Executable::read_candidate(Cursor::new(&unsupported_image))
            .unwrap()
            .unwrap()
            .run_console(Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(unsupported.to_string(), "AMD64 unsupported instruction");
        assert_eq!(
            console_failure_reason(&unsupported),
            "unsupported_instruction"
        );

        let mut fault_image = console_image();
        put(
            &mut fault_image,
            0x200,
            &[0x8b, 0x04, 0x25, 0, 0, 0, 0, 0xc3],
        ); // mov eax, [0]
        let fault = Executable::read_candidate(Cursor::new(&fault_image))
            .unwrap()
            .unwrap()
            .run_console(Duration::from_secs(1))
            .unwrap_err();
        assert!(
            fault.to_string().starts_with("AMD64 memory fault:"),
            "{fault}"
        );
        assert_eq!(console_failure_reason(&fault), "memory_fault");

        let mut bad = console_image();
        put(&mut bad, OPTIONAL, &0x10bu16.to_le_bytes());
        let load = Executable::read_candidate(Cursor::new(&bad))
            .unwrap()
            .unwrap()
            .run_console(Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(console_failure_reason(&load), "load_failure");
    }

    // spec: EXEC-AMD64-26 EXEC-AMD64-55
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_failures_distinguish_instruction_and_memory_causes() {
        let mut unsupported_image = console_image();
        put(&mut unsupported_image, 0x200, &[0x0f, 0x05, 0xc3]);
        let unsupported = match Executable::read_candidate(Cursor::new(&unsupported_image))
            .unwrap()
            .unwrap()
            .run_jit_console(Duration::from_secs(1))
        {
            Err(error) => error,
            Ok(_) => panic!("JIT accepted an unsupported instruction"),
        };
        assert_eq!(
            console_failure_reason(&unsupported),
            "unsupported_instruction"
        );

        let mut fault_image = console_image();
        put(
            &mut fault_image,
            0x200,
            &[0x8b, 0x04, 0x25, 0, 0, 0, 0, 0xc3],
        );
        let fault = match Executable::read_candidate(Cursor::new(&fault_image))
            .unwrap()
            .unwrap()
            .run_jit_console(Duration::from_secs(1))
        {
            Err(error) => error,
            Ok(_) => panic!("JIT accepted a memory fault as success"),
        };
        assert_eq!(console_failure_reason(&fault), "memory_fault");
    }

    #[test]
    fn refuses_a_non_root_return() {
        let mut file = console_image();
        put(&mut file, 0x200, &[0x48, 0xb8]); // movabs rax, ROOT_RETURN
        put(&mut file, 0x202, &ROOT_RETURN.to_le_bytes());
        // mov [rsp+8], rax; add rsp, 8; ret (a different stack slot)
        put(
            &mut file,
            0x20a,
            &[0x48, 0x89, 0x44, 0x24, 8, 0x48, 0x83, 0xc4, 8, 0xc3],
        );
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        assert_eq!(
            exe.run_console(Duration::from_secs(1))
                .unwrap_err()
                .to_string(),
            "AMD64 guest did not return from its root entry",
        );
    }

    const COLLIDE: u64 = STACK_TOP - PAGE;

    fn reloc_blocks(fixups: &[u32]) -> Vec<u8> {
        let mut pages: Vec<(u32, Vec<u32>)> = Vec::new();
        for &rva in fixups {
            let page = rva & !0xfff;
            if let Some((_, entries)) = pages.iter_mut().find(|(at, _)| *at == page) {
                entries.push(rva);
            } else {
                pages.push((page, vec![rva]));
            }
        }
        let mut bytes = Vec::new();
        for (page, entries) in pages {
            let mut block = Vec::new();
            block.extend_from_slice(&page.to_le_bytes());
            let size = 8 + entries.len() * 2 + usize::from(entries.len() % 2 == 1) * 2;
            block.extend_from_slice(&(size as u32).to_le_bytes());
            for &rva in &entries {
                let entry = (10u16 << 12) | (rva as u16 & 0xfff);
                block.extend_from_slice(&entry.to_le_bytes());
            }
            if entries.len() % 2 == 1 {
                block.extend_from_slice(&0u16.to_le_bytes());
            }
            bytes.extend_from_slice(&block);
        }
        bytes
    }

    fn pointer_image(preferred: u64, reloc: bool) -> Vec<u8> {
        let sections = if reloc { 3u16 } else { 2 };
        let mut v = vec![0; if reloc { 0xc00 } else { 0x800 }];
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &0x80u32.to_le_bytes());
        put(&mut v, 0x80, b"PE\0\0\x64\x86");
        put(&mut v, 0x86, &sections.to_le_bytes());
        put(&mut v, 0x94, b"\xf0\0\x22\0");
        put(&mut v, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut v, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 24, &preferred.to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, if reloc { 0x5000 } else { 0x4000 }),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut v, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut v, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut v, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        write_section(
            &mut v,
            0,
            b".text\0\0\0",
            0x20,
            0x1000,
            0x200,
            0x200,
            scn::MEM_READ | scn::MEM_EXECUTE,
        );
        write_section(
            &mut v,
            1,
            b".data\0\0\0",
            0x20,
            0x3000,
            0x200,
            0x400,
            scn::MEM_READ | scn::MEM_WRITE,
        );
        put(&mut v, 0x400, &(preferred + 0x3008).to_le_bytes());
        put(&mut v, 0x408, &61u32.to_le_bytes());
        put(
            &mut v,
            0x200,
            &[
                0x48, 0x8b, 0x05, 0xf9, 0x1f, 0, 0, // mov rax, [rip+0x1ff9] -> 0x3000
                0x8b, 0x00, // mov eax, [rax]
                0xc3,
            ],
        );
        if reloc {
            let relocs = reloc_blocks(&[0x3000]);
            write_section(
                &mut v,
                2,
                b".reloc\0\0",
                relocs.len() as u32,
                0x4000,
                0x200,
                0x600,
                scn::MEM_READ,
            );
            put(
                &mut v,
                OPTIONAL + 112 + dir::BASERELOC * 8,
                &0x4000u32.to_le_bytes(),
            );
            put(
                &mut v,
                OPTIONAL + 112 + dir::BASERELOC * 8 + 4,
                &(relocs.len() as u32).to_le_bytes(),
            );
            put(&mut v, 0x600, &relocs);
        }
        v
    }

    fn tls_image_at(preferred: u64, reloc: bool) -> Vec<u8> {
        let mut exe = tls_callback_image();
        if preferred != BASE {
            put(&mut exe, OPTIONAL + 24, &preferred.to_le_bytes());
            for (offset, rva) in [
                (0x400, 0x2040u64),
                (0x408, 0x2044),
                (0x410, 0x3004),
                (0x418, 0x2060),
                (0x460, 0x1040),
            ] {
                put(&mut exe, offset, &(preferred + rva).to_le_bytes());
            }
        }
        if !reloc {
            return exe;
        }
        // Four section headers need SizeOfHeaders 0x400, so move the raw pages.
        let text = exe[0x200..0x400].to_vec();
        let rdata = exe[0x400..0x600].to_vec();
        let data = exe[0x600..0x800].to_vec();
        exe.resize(0xc00, 0);
        exe[0x200..0x400].fill(0);
        exe[0x400..0x600].copy_from_slice(&text);
        exe[0x600..0x800].copy_from_slice(&rdata);
        exe[0x800..0xa00].copy_from_slice(&data);
        put(&mut exe, 0x86, &4u16.to_le_bytes());
        put(&mut exe, OPTIONAL + 56, &0x5000u32.to_le_bytes());
        put(&mut exe, OPTIONAL + 60, &0x400u32.to_le_bytes());
        put(&mut exe, SECTION + 20, &0x400u32.to_le_bytes());
        put(&mut exe, SECTION + 40 + 20, &0x600u32.to_le_bytes());
        put(&mut exe, SECTION + 80 + 20, &0x800u32.to_le_bytes());
        let relocs = reloc_blocks(&[0x2000, 0x2008, 0x2010, 0x2018, 0x2060]);
        write_section(
            &mut exe,
            3,
            b".reloc\0\0",
            relocs.len() as u32,
            0x4000,
            0x200,
            0xa00,
            scn::MEM_READ,
        );
        put(
            &mut exe,
            OPTIONAL + 112 + dir::BASERELOC * 8,
            &0x4000u32.to_le_bytes(),
        );
        put(
            &mut exe,
            OPTIONAL + 112 + dir::BASERELOC * 8 + 4,
            &(relocs.len() as u32).to_le_bytes(),
        );
        put(&mut exe, 0xa00, &relocs);
        exe
    }

    fn kernel32_image(preferred: u64, reloc: bool, symbols: &[&str], code: &[u8]) -> Vec<u8> {
        let mut v = vec![0; if reloc { 0xe00 } else { 0xc00 }];
        put(&mut v, 0, b"MZ");
        put(&mut v, 0x3c, &0x80u32.to_le_bytes());
        put(&mut v, 0x80, b"PE\0\0\x64\x86");
        put(&mut v, 0x86, &(if reloc { 3u16 } else { 2 }).to_le_bytes());
        put(&mut v, 0x94, b"\xf0\0\x22\0");
        put(&mut v, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut v, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 24, &preferred.to_le_bytes());
        let iat_size = ((symbols.len() + 1) * 8) as u32;
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, if reloc { 0x5000 } else { 0x4000 }),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut v, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut v, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut v, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8, &0x2100u32.to_le_bytes());
        put(&mut v, OPTIONAL + 112 + 12 * 8 + 4, &iat_size.to_le_bytes());
        write_section(
            &mut v,
            0,
            b".text\0\0\0",
            0x200,
            0x1000,
            0x200,
            0x200,
            scn::MEM_READ | scn::MEM_EXECUTE,
        );
        write_section(
            &mut v,
            1,
            b".rdata\0\0",
            0x400,
            0x2000,
            0x400,
            0x400,
            scn::MEM_READ,
        );
        put(&mut v, 0x200, code);
        put(&mut v, 0x400, &0x2080u32.to_le_bytes());
        put(&mut v, 0x400 + 12, &0x2040u32.to_le_bytes());
        put(&mut v, 0x400 + 16, &0x2100u32.to_le_bytes());
        put(&mut v, 0x440, b"KERNEL32.dll\0");
        let mut name_rva = 0x2180u32;
        for (i, sym) in symbols.iter().enumerate() {
            let slot_off = i * 8;
            put(&mut v, 0x480 + slot_off, &u64::from(name_rva).to_le_bytes());
            put(&mut v, 0x500 + slot_off, &u64::from(name_rva).to_le_bytes());
            let raw = 0x400 + (name_rva - 0x2000) as usize;
            put(&mut v, raw + 2, sym.as_bytes());
            v[raw + 2 + sym.len()] = 0;
            name_rva = (name_rva + 2 + sym.len() as u32 + 1 + 1) & !1;
        }
        if reloc {
            write_section(
                &mut v,
                2,
                b".reloc\0\0",
                8,
                0x4000,
                0x200,
                0x800,
                scn::MEM_READ,
            );
            // An empty relocation directory is enough to mark the image relocatable.
            put(
                &mut v,
                OPTIONAL + 112 + dir::BASERELOC * 8,
                &0x4000u32.to_le_bytes(),
            );
            put(
                &mut v,
                OPTIONAL + 112 + dir::BASERELOC * 8 + 4,
                &8u32.to_le_bytes(),
            );
            put(&mut v, 0x800, &0x1000u32.to_le_bytes());
            put(&mut v, 0x804, &8u32.to_le_bytes());
        }
        v
    }

    fn emit_call_iat(code: &mut Vec<u8>, index: usize) {
        let iat_rva = 0x2100i32 + (index as i32) * 8;
        let next_rip = 0x1000i32 + (code.len() as i32) + 6;
        let disp = iat_rva - next_rip;
        code.extend_from_slice(&[0xff, 0x15]);
        code.extend_from_slice(&disp.to_le_bytes());
    }

    fn run_bytes(bytes: Vec<u8>) -> io::Result<ConsoleResult> {
        Executable::read_candidate(Cursor::new(&bytes))
            .unwrap()
            .unwrap()
            .run_console(Duration::from_secs(1))
    }

    // spec: EXEC-AMD64-58
    #[test]
    fn preferred_console_image_still_loads_above_four_gibibytes() {
        let result = run_bytes(pointer_image(BASE, false)).unwrap();
        assert_eq!(result.stop, ConsoleStop::GuestExit(61));
        assert_eq!(result.entry, BASE + 0x1000);
    }

    // spec: EXEC-AMD64-58
    #[test]
    fn relocatable_exe_loads_at_a_different_base_and_uses_the_relocated_pointer() {
        let result = run_bytes(pointer_image(COLLIDE, true)).unwrap();
        assert_eq!(result.stop, ConsoleStop::GuestExit(61));
        assert_eq!(result.entry, ALLOC_GRANULARITY + 0x1000);
    }

    // spec: EXEC-AMD64-58
    #[test]
    fn relocatable_layout_entry_is_the_loaded_entry() {
        let file = pointer_image(COLLIDE, true);
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();
        let layout = exe.console_layout().unwrap();
        assert_eq!(layout.entry, ALLOC_GRANULARITY + 0x1000);
        assert_ne!(layout.entry, COLLIDE + 0x1000);
    }

    // spec: EXEC-AMD64-58
    #[test]
    fn unrebased_exe_fails_when_preferred_range_cannot_be_mapped() {
        let error = run_bytes(pointer_image(COLLIDE, false)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    // spec: EXEC-AMD64-58 EXEC-AMD64-27
    #[test]
    fn relocated_exe_resolves_static_tls_at_the_loaded_base() {
        let result = run_bytes(tls_image_at(COLLIDE, true)).unwrap();
        assert_eq!(result.stop, ConsoleStop::GuestExit(77));
        assert_eq!(result.entry, ALLOC_GRANULARITY + 0x1000);
    }

    // spec: EXEC-AMD64-58 EXEC-AMD64-25
    #[test]
    fn relocated_exe_binds_imports_and_publishes_the_loaded_image_base() {
        let mut code = vec![0x48, 0x83, 0xec, 0x28];
        code.extend_from_slice(&[0x31, 0xc9]); // xor ecx, ecx
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[
            0x48, 0x89, 0xc3, // mov rbx, rax
            0x65, 0x48, 0x8b, 0x04, 0x25, 0x60, 0, 0, 0, // mov rax, gs:[0x60]
            0x48, 0x3b, 0x58, 0x10, // cmp rbx, [rax+0x10]
            0x0f, 0x94, 0xc0, // sete al
            0x0f, 0xb6, 0xc0, // movzx eax, al
            0x83, 0xf0, 0x01, // xor eax, 1  -> 0 on match
            0x48, 0x83, 0xc4, 0x28, 0xc3,
        ]);
        let result =
            run_bytes(kernel32_image(COLLIDE, true, &["GetModuleHandleA"], &code)).unwrap();
        assert_eq!(result.stop, ConsoleStop::GuestExit(0));
        assert_eq!(result.entry, ALLOC_GRANULARITY + 0x1000);
    }

    // spec: EXEC-AMD64-58
    #[test]
    fn console_keeps_equal_low_words_as_distinct_guest_addresses() {
        let mut code = vec![0x48, 0x83, 0xec, 0x28];
        code.extend_from_slice(&[
            0x31, 0xc9, // xor ecx, ecx  first allocation anywhere
            0xba, 0x00, 0x10, 0, 0, // mov edx, 0x1000
            0x41, 0xb8, 0x00, 0x30, 0, 0, // mov r8d, MEM_COMMIT|MEM_RESERVE
            0x41, 0xb9, 0x04, 0, 0, 0, // mov r9d, PAGE_READWRITE
        ]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[
            0x48, 0x89, 0xc3, // mov rbx, rax  low mapping
            0xc7, 0x03, 0x51, 0, 0, 0, // mov dword [rbx], 0x51
            0x48, 0x89, 0xd9, // mov rcx, rbx
            0x48, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x01, 0, 0, 0, // movabs rax, 4GiB
            0x48, 0x01, 0xc1, // add rcx, rax  same low 32 bits
            0xba, 0x00, 0x10, 0, 0, 0x41, 0xb8, 0x00, 0x30, 0, 0, 0x41, 0xb9, 0x04, 0, 0, 0,
        ]);
        emit_call_iat(&mut code, 0);
        code.extend_from_slice(&[
            0x48, 0x85, 0xc0, // test rax, rax
            0x74, 0x35, // jz fail
            0x48, 0x89, 0xc1, // mov rcx, rax
            0x48, 0x89, 0xc8, // mov rax, rcx
            0x48, 0x29, 0xd8, // sub rax, rbx
            0x48, 0xba, 0x00, 0x00, 0x00, 0x00, 0x01, 0, 0, 0, // movabs rdx, 4GiB
            0x48, 0x39, 0xd0, // cmp rax, rdx
            0x75, 0x1d, // jne fail
            0xc7, 0x01, 0x62, 0, 0, 0, // mov dword [rcx], 0x62
            0x81, 0x3b, 0x51, 0, 0, 0, // cmp dword [rbx], 0x51
            0x75, 0x0f, // jne fail
            0x81, 0x39, 0x62, 0, 0, 0, // cmp dword [rcx], 0x62
            0x75, 0x07, // jne fail
            0x31, 0xc0, // xor eax, eax
            0x48, 0x83, 0xc4, 0x28, 0xc3, 0xb8, 0x01, 0, 0, 0, 0x48, 0x83, 0xc4, 0x28, 0xc3,
        ]);
        let result = run_bytes(kernel32_image(BASE, false, &["VirtualAlloc"], &code)).unwrap();
        assert_eq!(result.stop, ConsoleStop::GuestExit(0));
        assert_eq!(result.entry, BASE + 0x1000);
    }

    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    fn minimal_export_dll(ret_val: u32) -> Vec<u8> {
        let mut dll = vec![0u8; 0xa00];
        put(&mut dll, 0, b"MZ");
        put(&mut dll, 0x3c, &0x80u32.to_le_bytes());
        put(&mut dll, 0x80, b"PE\0\0\x64\x86\x03\0");
        put(&mut dll, 0x94, b"\xf0\0\x22\x20"); // IMAGE_FILE_DLL
        put(&mut dll, OPTIONAL, &0x20bu16.to_le_bytes());
        put(&mut dll, OPTIONAL + 16, &0x1020u32.to_le_bytes()); // DllMain
        put(&mut dll, OPTIONAL + 24, &(BASE + 0x0010_0000).to_le_bytes());
        for (offset, value) in [
            (32, 0x1000u32),
            (36, 0x200),
            (56, 0x4000),
            (60, 0x200),
            (108, 16),
        ] {
            put(&mut dll, OPTIONAL + offset, &value.to_le_bytes());
        }
        put(&mut dll, OPTIONAL + 68, &3u16.to_le_bytes());
        put(&mut dll, OPTIONAL + 72, &0x8000u64.to_le_bytes());
        put(&mut dll, OPTIONAL + 80, &0x1000u64.to_le_bytes());
        // Export directory at RVA 0x2000 (size 0x80).
        put(&mut dll, OPTIONAL + 112, &0x2000u32.to_le_bytes());
        put(&mut dll, OPTIONAL + 112 + 4, &0x80u32.to_le_bytes());
        // Base relocation directory at RVA 0x3000 (empty 8-byte block).
        put(
            &mut dll,
            OPTIONAL + 112 + dir::BASERELOC * 8,
            &0x3000u32.to_le_bytes(),
        );
        put(
            &mut dll,
            OPTIONAL + 112 + dir::BASERELOC * 8 + 4,
            &8u32.to_le_bytes(),
        );
        write_section(
            &mut dll,
            0,
            b".text\0\0\0",
            0x100,
            0x1000,
            0x200,
            0x200,
            scn::MEM_READ | scn::MEM_EXECUTE,
        );
        write_section(
            &mut dll,
            1,
            b".rdata\0\0",
            0x100,
            0x2000,
            0x200,
            0x400,
            scn::MEM_READ,
        );
        write_section(
            &mut dll,
            2,
            b".reloc\0\0",
            8,
            0x3000,
            0x200,
            0x600,
            scn::MEM_READ,
        );
        put(&mut dll, 0x600, &0x1000u32.to_le_bytes());
        put(&mut dll, 0x604, &8u32.to_le_bytes());
        // 0x1000: fn_val -> mov eax, ret_val; ret
        let mut fn_code = vec![0xb8];
        fn_code.extend_from_slice(&ret_val.to_le_bytes());
        fn_code.push(0xc3);
        put(&mut dll, 0x200, &fn_code);
        // 0x1020: DllMain -> mov eax, 1; ret
        put(&mut dll, 0x220, &[0xb8, 1, 0, 0, 0, 0xc3]);
        // Export directory at file offset 0x400 (RVA 0x2000).
        put(&mut dll, 0x400 + 12, &0x2050u32.to_le_bytes()); // Name RVA
        put(&mut dll, 0x400 + 16, &1u32.to_le_bytes()); // Base
        put(&mut dll, 0x400 + 20, &1u32.to_le_bytes()); // NumberOfFunctions
        put(&mut dll, 0x400 + 24, &1u32.to_le_bytes()); // NumberOfNames
        put(&mut dll, 0x400 + 28, &0x2030u32.to_le_bytes()); // AddressOfFunctions
        put(&mut dll, 0x400 + 32, &0x2034u32.to_le_bytes()); // AddressOfNames
        put(&mut dll, 0x400 + 36, &0x2038u32.to_le_bytes()); // AddressOfNameOrdinals
        put(&mut dll, 0x430, &0x1000u32.to_le_bytes()); // fn_val RVA
        put(&mut dll, 0x434, &0x2060u32.to_le_bytes()); // "fn_val\0" RVA
        put(&mut dll, 0x438, &0u16.to_le_bytes()); // ordinal index 0
        put(&mut dll, 0x450, b"mod.dll\0");
        put(&mut dll, 0x460, b"fn_val\0");
        dll
    }

    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_load_library_free_library_and_reload_invalidates_cached_code() {
        let dir =
            std::env::temp_dir().join(format!("hitode-win64-jit-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mod.dll"), minimal_export_dll(77)).unwrap();

        let emit_lea_rcx_rva = |code: &mut Vec<u8>, rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x0d]);
            code.extend_from_slice(&(rva - next_rip).to_le_bytes());
        };
        let emit_lea_rdx_rva = |code: &mut Vec<u8>, rva: i32| {
            let next_rip = 0x1000i32 + (code.len() as i32) + 7;
            code.extend_from_slice(&[0x48, 0x8d, 0x15]);
            code.extend_from_slice(&(rva - next_rip).to_le_bytes());
        };
        let mut code = vec![0x48, 0x83, 0xec, 0x28];
        emit_lea_rcx_rva(&mut code, 0x2280); // "mod.dll"
        emit_call_iat(&mut code, 0); // LoadLibraryA
        code.extend_from_slice(&[0x48, 0x89, 0xc3, 0x48, 0x89, 0xd9]); // mov rbx, rax; mov rcx, rbx
        emit_lea_rdx_rva(&mut code, 0x2290); // "fn_val"
        emit_call_iat(&mut code, 1); // GetProcAddress
        code.extend_from_slice(&[0xff, 0xd0, 0x89, 0xc6]); // call rax; mov esi, eax
        code.extend_from_slice(&[0x48, 0x89, 0xd9]); // mov rcx, rbx
        emit_call_iat(&mut code, 2); // FreeLibrary
        emit_lea_rcx_rva(&mut code, 0x2280); // "mod.dll"
        emit_call_iat(&mut code, 0); // LoadLibraryA
        code.extend_from_slice(&[0x48, 0x89, 0xc1]); // mov rcx, rax
        emit_lea_rdx_rva(&mut code, 0x2290); // "fn_val"
        emit_call_iat(&mut code, 1); // GetProcAddress
        code.extend_from_slice(&[0xff, 0xd0, 0x01, 0xf0]); // call rax; add eax, esi
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]);

        let mut bytes = kernel32_image(
            BASE,
            false,
            &["LoadLibraryA", "GetProcAddress", "FreeLibrary"],
            &code,
        );
        put(&mut bytes, 0x680, b"mod.dll\0");
        put(&mut bytes, 0x690, b"fn_val\0");
        let exe = Executable::read_candidate(Cursor::new(&bytes))
            .unwrap()
            .unwrap();
        let interp = exe
            .run_console_in(Duration::from_secs(2), Some(&dir))
            .unwrap();
        let jit = exe
            .run_jit_console_in(Duration::from_secs(2), Some(&dir))
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(interp.stop, ConsoleStop::GuestExit(154));
        assert_eq!(jit.outcome.stop, interp.stop);
        assert_eq!(jit.outcome.instructions, interp.instructions);
        assert!(
            jit.stats.code_invalidations > 0,
            "FreeLibrary should invalidate cached DLL blocks"
        );
    }

    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_tls_callbacks_and_cooperative_threads_match_interpreter() {
        let tls_exe = Executable::read_candidate(Cursor::new(tls_callback_image()))
            .unwrap()
            .unwrap();
        assert_eq!(
            tls_exe
                .run_jit_console(Duration::from_secs(1))
                .unwrap()
                .outcome,
            tls_exe.run_console(Duration::from_secs(1)).unwrap()
        );

        let mut code = vec![0x48, 0x83, 0xec, 0x38]; // sub rsp, 0x38
        code.extend_from_slice(&[0x31, 0xc9, 0x31, 0xd2]); // xor ecx, ecx; xor edx, edx
        let next_rip = 0x1000i32 + (code.len() as i32) + 7;
        let worker_rva = 0x1080i32;
        code.extend_from_slice(&[0x4c, 0x8d, 0x05]); // lea r8, [rip + worker]
        code.extend_from_slice(&(worker_rva - next_rip).to_le_bytes());
        code.extend_from_slice(&[0x41, 0xb9, 10, 0, 0, 0]); // mov r9d, 10
        code.extend_from_slice(&[0xc7, 0x44, 0x24, 0x20, 0, 0, 0, 0]); // flags = 0
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]); // tid = NULL
        emit_call_iat(&mut code, 0); // CreateThread
        code.extend_from_slice(&[0x48, 0x89, 0xc3]); // mov rbx, rax
        emit_call_iat(&mut code, 1); // SwitchToThread
        code.extend_from_slice(&[0x48, 0x89, 0xd9, 0xba, 0xff, 0xff, 0xff, 0xff]);
        emit_call_iat(&mut code, 2); // WaitForSingleObject(rbx, INFINITE)
        code.extend_from_slice(&[0x48, 0x89, 0xd9, 0x48, 0x8d, 0x54, 0x24, 0x20]);
        emit_call_iat(&mut code, 3); // GetExitCodeThread(rbx, rsp+0x20)
        code.extend_from_slice(&[0x8b, 0x44, 0x24, 0x20, 0x83, 0xc0, 12]);
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x38, 0xc3]);
        assert!(code.len() <= 0x80);
        code.resize(0x80, 0x90);
        // worker(rcx=10): sum += 3 ten times -> returns 30.
        code.extend_from_slice(&[
            0x31, 0xc0, // xor eax, eax
            0x49, 0x89, 0xca, // mov r10, rcx
            0x83, 0xc0, 0x03, // add eax, 3
            0x49, 0xff, 0xca, // dec r10
            0x75, 0xf8, // jnz -8
            0xc3, // ret
        ]);
        let bytes = kernel32_image(
            BASE,
            false,
            &[
                "CreateThread",
                "SwitchToThread",
                "WaitForSingleObject",
                "GetExitCodeThread",
            ],
            &code,
        );
        let exe = Executable::read_candidate(Cursor::new(&bytes))
            .unwrap()
            .unwrap();
        let interp = exe.run_console(Duration::from_secs(2)).unwrap();
        let jit = exe.run_jit_console(Duration::from_secs(2)).unwrap();
        assert_eq!(interp.stop, ConsoleStop::GuestExit(42));
        assert_eq!(jit.outcome, interp);
    }

    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    fn jit_seh_recovers_hardware_fault_from_compiled_block() {
        let mut code = vec![0x48, 0x83, 0xec, 0x28]; // sub rsp, 0x28
        code.extend_from_slice(&[0xb9, 1, 0, 0, 0]); // mov ecx, 1 (first handler)
        let next_rip = 0x1000i32 + (code.len() as i32) + 7;
        code.extend_from_slice(&[0x48, 0x8d, 0x15]); // lea rdx, [rip + 0x1040]
        code.extend_from_slice(&(0x1040i32 - next_rip).to_le_bytes());
        emit_call_iat(&mut code, 0); // AddVectoredExceptionHandler
        code.extend_from_slice(&[
            0x31, 0xc0, // xor eax, eax
            0x31, 0xc9, // xor ecx, ecx
            0x8b, 0x01, // mov eax, [rcx]  (faults: 2 bytes; handler sets rip+=2, rax=42)
            0x48, 0x83, 0xc4, 0x28, 0xc3,
        ]);
        assert!(code.len() <= 0x40);
        code.resize(0x40, 0x90);
        // VEH handler(rcx = EXCEPTION_POINTERS*)
        code.extend_from_slice(&[
            0x48, 0x8b, 0x41, 0x08, // mov rax, [rcx+8]  (ContextRecord)
            0x48, 0x83, 0x80, 0xf8, 0x00, 0x00, 0x00, 0x02, // add qword [rax+0xf8], 2 (Rip)
            0x48, 0xc7, 0x80, 0x78, 0x00, 0x00, 0x00, 42, 0, 0,
            0, // mov qword [rax+0x78], 42 (Rax)
            0xb8, 0xff, 0xff, 0xff, 0xff, // mov eax, EXCEPTION_CONTINUE_EXECUTION (-1)
            0xc3,
        ]);
        let bytes = kernel32_image(BASE, false, &["AddVectoredExceptionHandler"], &code);
        let exe = Executable::read_candidate(Cursor::new(&bytes))
            .unwrap()
            .unwrap();
        let interp = exe.run_console(Duration::from_secs(1)).unwrap();
        let jit = exe.run_jit_console(Duration::from_secs(1)).unwrap();
        assert_eq!(interp.stop, ConsoleStop::GuestExit(42));
        assert_eq!(jit.outcome.stop, interp.stop);
    }

    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    #[test]
    // spec: EXEC-AMD64-72
    fn jit_configurable_retire_limit_supports_small_cutoff_and_over_1m_loop() {
        // mov ecx, 400_000; xor eax, eax; loop: add eax, 1; dec ecx; jnz loop; sub eax, 399_958; ret
        let mut code = vec![0xb9];
        code.extend_from_slice(&400_000u32.to_le_bytes());
        code.extend_from_slice(&[0x31, 0xc0, 0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9, 0x2d]);
        code.extend_from_slice(&399_958u32.to_le_bytes());
        code.push(0xc3);
        let mut file = console_image();
        put(&mut file, 0x200, &code);
        let exe = Executable::read_candidate(Cursor::new(&file))
            .unwrap()
            .unwrap();

        let small_interp = exe
            .run_console_with_retire_limit(Duration::from_secs(1), 50, None)
            .unwrap();
        let small_jit = exe
            .run_jit_console_with_retire_limit(Duration::from_secs(1), 50, None)
            .unwrap();
        assert_eq!(small_interp.stop, ConsoleStop::InstructionLimit);
        assert_eq!(small_interp.instructions, 50);
        assert_eq!(small_jit.outcome, small_interp);

        let full_jit = exe
            .run_jit_console_with_retire_limit(Duration::from_secs(5), 2_000_000, None)
            .unwrap();
        assert_eq!(full_jit.outcome.stop, ConsoleStop::GuestExit(42));
        assert_eq!(full_jit.outcome.instructions, 1_200_004);
        assert_eq!(full_jit.native_instructions, 1_200_003);
    }
}
