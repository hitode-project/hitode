//! Win64 NT syscall and Wine unix-call dispatch for the Wine64 session.
//!
//! Wine PE ntdll leaves the guest through `__wine_syscall_dispatcher` and
//! `__wine_unix_call_dispatcher`. This module serves those calls: memory,
//! files, sections, registry, threads, `NtContinue`, and the server protocol.

mod atom;
mod data_reservations;
mod file_information;
mod mapped_files;
mod resource_delete;
mod resource_read;
mod resource_write;
mod scoped_directory;
mod scoped_paths;
mod sync_objects;

use super::syscalls64::SYSCALLS;
use super::wine_server::Client;
use adv_cpu::amd64::{GuestAddressSpace, Permissions, ScalarState};
use adv_nt::protocol::FIXED_SIZE;
use adv_pe::Pe64Image;
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const STATUS_SUCCESS: u32 = 0;
const STATUS_ACCESS_DENIED: u32 = 0xc000_0022;
const STATUS_ACCESS_VIOLATION: u32 = 0xc000_0005;
const STATUS_NOT_IMPLEMENTED: u32 = 0xc000_0002;
const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;
const STATUS_INVALID_PARAMETER: u32 = 0xc000_000d;
const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xc000_0034;
const STATUS_OBJECT_NAME_EXISTS: u32 = 0x4000_0000;
const STATUS_PREDEFINED_HANDLE: u32 = 0x4000_0016;
const STATUS_BUFFER_TOO_SMALL: u32 = 0xc000_0023;
const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
const STATUS_PARTIAL_COPY: u32 = 0x8000_000d;
const STATUS_NO_MORE_ENTRIES: u32 = 0x8000_001a;
const STATUS_INFO_LENGTH_MISMATCH: u32 = 0xc000_0004;
const STATUS_DLL_NOT_FOUND: u32 = 0xc000_0135;
const STATUS_INVALID_INFO_CLASS: u32 = 0xc000_0003;
const MEMORY_BASIC_INFORMATION: u32 = 0;
const MEMORY_WINE_UNIX_FUNCS: u32 = 1000;
const MEMORY_WINE_UNIX_WOW64_FUNCS: u32 = 1001;
const NTDLL_UNIXLIB: u64 = 1;
const PAGE: u64 = 4096;
const SEC_IMAGE: u32 = 0x0100_0000;

const RCX: usize = 1;
const RDX: usize = 2;
const RSP: usize = 4;
const R8: usize = 8;
const R9: usize = 9;

pub enum SyscallEffect {
    Continue,
    Status(u32),
    Yield,
    Sleep {
        until: std::time::Instant,
        alertable: bool,
    },
    ThreadOp(super::wine::ThreadOp),
}

pub struct Nt {
    pub(super) started: std::time::Instant,
    pub next_alloc: u64,
    pub peb: u64,
    pub teb: u64,
    pub image_path: String,
    files: HashMap<u64, File>,
    file_scopes: HashMap<u64, scoped_paths::Scope>,
    file_names: HashMap<u64, String>,
    file_information: HashMap<u64, file_information::OpenInformation>,
    directory_scans: scoped_directory::Scans,
    sections: HashMap<u64, Section>,
    keys: HashSet<u64>,
    process_handles: HashSet<u64>,
    child_handles: HashSet<u64>,
    spawned_processes: std::collections::VecDeque<SpawnedProcess>,
    pub mapped_images: Vec<u64>,
    mapped_names: HashMap<u64, String>,
    pending_pdata: Vec<(u64, u64, u64, Vec<adv_pe::Pe64RuntimeFunction>)>,
    section_views: mapped_files::Views,
    private_data: data_reservations::DataReservations,
    vm_allocs: std::collections::BTreeMap<u64, u64>,
    sync_objects: sync_objects::Objects,
    unix_funcs: HashMap<String, u64>,
    next_handle: u64,
    prefix: PathBuf,
    dist_windows: PathBuf,
    game_root: Option<PathBuf>,
    /// Host folder backing guest `C:\Program Files` (`--install-dir`).
    install_dir: Option<PathBuf>,
    /// Optical discs mounted for `--cdrom` (drive letter → Vfs media).
    optical: Option<adv_os::Vfs>,
    nls_dir: PathBuf,
    pub missing: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct SpawnedProcess {
    pub arch: super::wine::GuestArch,
    pub host_path: Option<PathBuf>,
    pub exe_bytes: Vec<u8>,
    pub exe_name: String,
    pub image_path: String,
    pub command_line: String,
    pub current_dir: String,
    pub environment: Option<Vec<u8>>,
}

#[derive(Clone)]
struct Section {
    bytes: Vec<u8>,
    image: bool,
    name: String,
    backing: Option<std::sync::Arc<mapped_files::Backing>>,
}

impl Nt {
    pub fn new(prefix: PathBuf, dist_windows: PathBuf) -> Self {
        let nls_dir = dist_windows
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .map(|dist| dist.join("share/wine/nls"))
            .unwrap_or_else(|| dist_windows.join("nls"));
        Self {
            started: std::time::Instant::now(),
            next_alloc: 0x0000_0001_0000_0000,
            peb: 0,
            teb: 0,
            image_path: r"\??\C:\windows\system32\app.exe".to_string(),
            files: HashMap::new(),
            file_scopes: HashMap::new(),
            file_names: HashMap::new(),
            file_information: HashMap::new(),
            directory_scans: scoped_directory::Scans::default(),
            sections: HashMap::new(),
            keys: HashSet::new(),
            process_handles: HashSet::new(),
            child_handles: HashSet::new(),
            spawned_processes: std::collections::VecDeque::new(),
            mapped_images: Vec::new(),
            mapped_names: HashMap::new(),
            pending_pdata: Vec::new(),
            section_views: mapped_files::Views::default(),
            private_data: data_reservations::DataReservations::default(),
            vm_allocs: std::collections::BTreeMap::new(),
            sync_objects: sync_objects::Objects::default(),
            unix_funcs: HashMap::new(),
            next_handle: 0x100,
            prefix,
            dist_windows,
            game_root: None,
            install_dir: None,
            optical: None,
            nls_dir,
            missing: Vec::new(),
        }
    }

    pub(super) fn take_pending_pdata(
        &mut self,
    ) -> Vec<(u64, u64, u64, Vec<adv_pe::Pe64RuntimeFunction>)> {
        std::mem::take(&mut self.pending_pdata)
    }

    pub fn note_missing(&mut self, name: impl Into<String>) {
        let name = name.into();
        if !self.missing.contains(&name) {
            if super::wine_fronts::input_trace_enabled() {
                eprintln!("[win64-input] missing: {name}");
            }
            self.missing.push(name);
        }
    }

    pub(super) fn take_spawned_process(&mut self) -> Option<SpawnedProcess> {
        self.spawned_processes.pop_front()
    }

    pub(super) fn is_child_handle(&self, handle: u64) -> bool {
        self.child_handles.contains(&handle)
    }

    pub(super) fn has_child_handles(&self) -> bool {
        !self.child_handles.is_empty()
    }

    pub(super) fn set_game_root(&mut self, root: PathBuf) {
        self.game_root = Some(root);
    }

    pub(super) fn set_install_dir(&mut self, folder: PathBuf) {
        self.install_dir = Some(folder);
    }

    pub(super) fn mount_cdrom(
        &mut self,
        letter: char,
        image: &Path,
        codepage: u32,
    ) -> std::io::Result<()> {
        let letter = letter.to_ascii_uppercase();
        if !letter.is_ascii_alphabetic() || letter == 'C' {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Wine64 --cdrom drive must be a letter other than C",
            ));
        }
        if self.optical.is_none() {
            let mut cfg = adv_os::OsConfig::new("", "", "");
            cfg.guest_root = r"C:\".into();
            cfg.codepage = codepage;
            self.optical = Some(adv_os::Vfs::new(&cfg));
        }
        let vfs = self.optical.as_mut().expect("optical Vfs just inserted");
        vfs.mount_disc(letter, image).map_err(|error| {
            std::io::Error::new(error.kind(), format!("Wine64 --cdrom {letter}: {error}"))
        })
    }

    pub(super) fn module_for_address(&self, address: u64) -> Option<(&str, u64)> {
        let mut best: Option<(u64, &str)> = None;
        for (&base, name) in &self.mapped_names {
            if base <= address && best.is_none_or(|(b, _)| base > b) {
                best = Some((base, name.as_str()));
            }
        }
        best.map(|(base, name)| (name, address - base))
    }

    pub(super) fn open_media(&self, path: &str) -> Option<std::fs::File> {
        let path = path.strip_prefix(r".\").unwrap_or(path);
        let file = scoped_paths::open_with_roots(
            &self.prefix,
            &self.dist_windows,
            self.game_root.as_deref(),
            self.install_dir.as_deref(),
            self.optical.as_ref(),
            path,
            scoped_paths::OpenSpec::read_only(),
        )
        .ok()?
        .file;
        file.metadata().ok()?.is_file().then_some(file)
    }

    pub(super) fn media_event(&mut self, ready: bool) -> Option<u64> {
        self.sync_objects.alloc_local_event(true, ready)
    }

    pub(super) fn release_media_event(&mut self, handle: u64) {
        self.sync_objects.remove(handle);
    }

    pub(super) fn has_sync_object(&self, handle: u64) -> bool {
        self.sync_objects.raw(handle).is_some()
    }

    pub(super) fn server_wait_poll_state(&self, handles: &[u64]) -> Option<(u64, bool)> {
        self.sync_objects.server_wait_poll_state(handles)
    }

    pub(super) fn note_sync_global_change(&mut self) {
        self.sync_objects.note_global_signal();
    }

    pub(super) fn is_local_event(&self, handle: u64) -> bool {
        self.sync_objects.is_local_event(handle)
    }

    pub(super) fn local_event_signaled(&self, handle: u64) -> Option<bool> {
        self.sync_objects.local_event_signaled(handle)
    }

    pub(super) fn consume_local_event(&mut self, handle: u64) {
        self.sync_objects.consume_local_event(handle);
    }

    pub(super) fn set_local_event_state(&mut self, handle: u64, signaled: bool) -> Option<bool> {
        self.sync_objects.set_local_event_state(handle, signaled)
    }

    pub(super) fn signal_event(&mut self, handle: u64, client: Option<&mut Client>) -> bool {
        self.signal_event_handle(handle, client)
    }

    pub(super) fn poll_sync_handles_immediate(
        &self,
        handles: &[u64],
        wait_all: bool,
        client: &mut Client,
    ) -> Result<u32, String> {
        self.poll_sync_immediate(handles, wait_all, client)
    }

    pub(super) fn poll_sync_handle(
        &self,
        memory: &GuestAddressSpace,
        handle: u64,
        client: Option<&mut Client>,
    ) -> Result<Option<u32>, String> {
        let Some(client) = client else {
            return Ok(Some(STATUS_NOT_IMPLEMENTED));
        };
        let _ = memory;
        if !self.has_sync_object(handle) {
            return Ok(None);
        }
        Ok(Some(self.poll_sync_immediate(&[handle], false, client)?))
    }

    pub(super) fn record_bootstrap_image(&mut self, base: u64, size: u64, file: &File) {
        let backing = mapped_files::Backing::from_file(file);
        self.section_views.record(base, size, true, backing);
    }

    pub(super) fn duplicate_nt_handle(
        &mut self,
        handle: u64,
        access: u32,
        attributes: u32,
        options: u32,
        client: Option<&mut Client>,
    ) -> Result<Result<u64, u32>, String> {
        let close_source = options & 1 != 0;
        if let Some(client) = client
            && let Some((code, new_handle)) =
                self.duplicate_server_sync(handle, access, attributes, options, client)?
        {
            return Ok(if code & 0x8000_0000 == 0 {
                Ok(new_handle)
            } else {
                Err(code)
            });
        }
        if self.sync_objects.is_local_event(handle) {
            let Some(alias) = self.sync_objects.alias_local_event(handle) else {
                return Ok(Err(adv_nt::status::NO_MEMORY));
            };
            if close_source {
                self.sync_objects.remove(handle);
            }
            return Ok(Ok(alias));
        }
        if let Some(file) = self.files.get(&handle) {
            let Ok(cloned) = file.try_clone() else {
                return Ok(Err(STATUS_INVALID_HANDLE));
            };
            let scope = self.file_scopes.get(&handle).copied();
            let name = self.file_names.get(&handle).cloned();
            let info = self.file_information.get(&handle).cloned();
            let new_handle = self.alloc_handle();
            self.directory_scans.register(new_handle, access, &cloned);
            self.files.insert(new_handle, cloned);
            if let Some(scope) = scope {
                self.file_scopes.insert(new_handle, scope);
            }
            if let Some(name) = name {
                self.file_names.insert(new_handle, name);
            }
            if let Some(info) = info {
                self.file_information.insert(new_handle, info);
            }
            if close_source {
                self.files.remove(&handle);
                self.file_scopes.remove(&handle);
                self.file_names.remove(&handle);
                self.file_information.remove(&handle);
                self.directory_scans.forget(handle);
            }
            return Ok(Ok(new_handle));
        }
        if let Some(section) = self.sections.get(&handle).cloned() {
            let new_handle = self.alloc_handle();
            self.sections.insert(new_handle, section);
            if close_source {
                self.sections.remove(&handle);
                self.process_handles.remove(&handle);
                self.child_handles.remove(&handle);
            }
            return Ok(Ok(new_handle));
        }
        Ok(Err(STATUS_INVALID_HANDLE))
    }

    pub(super) fn close_nt_handle(
        &mut self,
        handle: u64,
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        if self.sync_objects.is_local_event(handle) {
            self.sync_objects.remove(handle);
            return Ok(STATUS_SUCCESS);
        }
        if let Some(raw) = self.sync_objects.raw(handle) {
            let Some(client) = client else {
                return Ok(STATUS_NOT_IMPLEMENTED);
            };
            let status = client.close_handle(raw).map_err(|e| e.to_string())?;
            if status & 0x8000_0000 == 0 {
                self.sync_objects.remove(handle);
                self.sync_objects.note_global_signal();
            }
            return Ok(status);
        }
        if self
            .file_information
            .get(&handle)
            .is_some_and(file_information::OpenInformation::delete_on_close)
        {
            resource_delete::complete_delete_on_close(self, handle);
        }
        self.files.remove(&handle);
        self.file_scopes.remove(&handle);
        self.file_names.remove(&handle);
        self.file_information.remove(&handle);
        self.directory_scans.forget(handle);
        self.sections.remove(&handle);
        self.process_handles.remove(&handle);
        self.child_handles.remove(&handle);
        if self.keys.remove(&handle)
            && let Some(client) = client
        {
            let _ = client.close_handle(handle as u32);
        }
        Ok(STATUS_SUCCESS)
    }

    pub fn syscall(
        &mut self,
        memory: &mut GuestAddressSpace,
        state: &mut ScalarState,
        client: Option<&mut Client>,
    ) -> Result<SyscallEffect, String> {
        let number = state.regs[0] as usize;
        let Some(&(name, _)) = SYSCALLS.get(number) else {
            self.note_missing(format!("syscall {number}"));
            return Ok(SyscallEffect::Status(STATUS_NOT_IMPLEMENTED));
        };
        if name == "NtQueryDirectoryFile" {
            return Ok(SyscallEffect::Status(scoped_directory::query(
                self, memory, state,
            )));
        }
        if name == "NtFlushBuffersFile" {
            return Ok(SyscallEffect::Status(resource_write::flush(
                self,
                memory,
                state.regs[RCX],
                state.regs[RDX],
            )));
        }
        let args = match syscall_args(memory, state) {
            Ok(args) => args,
            Err(_) => return Ok(SyscallEffect::Status(STATUS_ACCESS_VIOLATION)),
        };
        let effect = match name {
            "NtAllocateVirtualMemory" => SyscallEffect::Status(self.allocate(memory, &args)?),
            "NtAllocateVirtualMemoryEx" => {
                // NtAllocateVirtualMemoryEx omits ZeroBits:
                // (process, base_ptr, size_ptr, alloc_type, protect, ext_params, ext_count).
                let mapped = [args[0], args[1], 0, args[2], args[3], args[4], 0, 0];
                SyscallEffect::Status(self.allocate(memory, &mapped)?)
            }
            "NtFreeVirtualMemory" => SyscallEffect::Status(self.free_data(memory, &args)?),
            "NtProtectVirtualMemory" => SyscallEffect::Status(self.protect(memory, &args)?),
            "NtQueryVirtualMemory" => SyscallEffect::Status(self.query_virtual(memory, &args)?),
            "NtReadVirtualMemory" => SyscallEffect::Status(self.read_virtual(memory, &args)?),
            "NtWriteVirtualMemory" => SyscallEffect::Status(self.write_virtual(memory, &args)?),
            "NtContinue" | "NtContinueEx" => {
                restore_context(memory, state, args[0])?;
                SyscallEffect::Continue
            }
            "NtTerminateProcess" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::TerminateProcess {
                    handle: args[0],
                    exit_code: args[1] as u32,
                })
            }
            "NtTerminateThread" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::TerminateThread {
                    handle: args[0],
                    exit_code: args[1] as u32,
                })
            }
            "NtClose" => SyscallEffect::Status(self.close_nt_handle(args[0], client)?),
            "NtCreateNamedPipeFile" => SyscallEffect::Status(self.create_named_pipe(
                memory,
                &args,
                state.regs[RSP],
                client,
            )?),
            "NtCreateFile" => {
                // CreateOptions is the ninth parameter, past the common
                // eight-slot decoder. Record it for the buffered-seek gate,
                // without changing how existing scoped opens are processed.
                let options = state.regs[RSP]
                    .checked_add(0x48)
                    .and_then(|slot| read_u32(memory, slot).ok())
                    .unwrap_or(0);
                SyscallEffect::Status(self.create_file(memory, &args, true, options)?)
            }
            "NtOpenFile" => {
                SyscallEffect::Status(self.create_file(memory, &args, false, args[5] as u32)?)
            }
            "NtReadFile" => match resource_read::read(self, memory, &args, state.regs[RSP]) {
                Some(status) => SyscallEffect::Status(status),
                None => SyscallEffect::Status(self.read_file(memory, &args)?),
            },
            "NtWriteFile" => match resource_write::write(self, memory, &args, state.regs[RSP]) {
                Some(status) => SyscallEffect::Status(status),
                None => SyscallEffect::Status(self.write_file(memory, &args)?),
            },
            "NtQueryInformationFile" => {
                SyscallEffect::Status(file_information::query(self, memory, &args))
            }
            "NtSetInformationFile" => {
                SyscallEffect::Status(file_information::set(self, memory, &args))
            }
            "NtQueryVolumeInformationFile" => {
                SyscallEffect::Status(file_information::query_volume(self, memory, &args))
            }
            "NtQueryAttributesFile" | "NtQueryFullAttributesFile" => {
                SyscallEffect::Status(file_information::query_attributes(
                    self,
                    memory,
                    args[0],
                    args[1],
                    name == "NtQueryFullAttributesFile",
                ))
            }
            "NtDeleteFile" => SyscallEffect::Status(resource_delete::delete(self, memory, args[0])),
            "NtQueryInformationProcess" => {
                SyscallEffect::Status(self.query_process(memory, &args)?)
            }
            "NtQueryInformationThread" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::QueryInfo {
                    handle: args[0],
                    class: args[1] as u32,
                    info_ptr: args[2],
                    len: args[3] as u32,
                    ret_len_ptr: args[4],
                })
            }
            "NtSetInformationThread" => SyscallEffect::ThreadOp(super::wine::ThreadOp::SetInfo {
                handle: args[0],
                class: args[1] as u32,
                info_ptr: args[2],
                len: args[3] as u32,
            }),
            "NtQuerySystemInformationEx" if args[0] as u32 == 107 => {
                let status = if args[1] == 0 || (args[2] as u32) < 4 {
                    adv_nt::status::INVALID_PARAMETER
                } else {
                    let bytes = adv_nt::system::logical_processors64(read_u32(memory, args[1])?);
                    if args[5] != 0 {
                        write_u32(memory, args[5], bytes.len() as u32)?;
                    }
                    if (args[4] as u32 as usize) < bytes.len() {
                        adv_nt::status::INFO_LENGTH_MISMATCH
                    } else if !bytes.is_empty() && memory.write(args[3], &bytes).is_err() {
                        adv_nt::status::ACCESS_VIOLATION
                    } else {
                        STATUS_SUCCESS
                    }
                };
                SyscallEffect::Status(status)
            }
            "NtQuerySystemInformation" => SyscallEffect::Status(self.query_system(memory, &args)?),
            "NtAddAtom" | "NtFindAtom" => {
                let add = name == "NtAddAtom";
                SyscallEffect::Status(atom::lookup(
                    memory,
                    args[0],
                    args[1] as u32,
                    args[2],
                    |name| match client {
                        Some(c) => c.lookup_atom(name, add).map_err(|error| error.to_string()),
                        None => Ok((STATUS_NOT_IMPLEMENTED, 0)),
                    },
                )?)
            }
            "NtDeleteAtom" => {
                SyscallEffect::Status(atom::delete(args[0] as u16, |value| match client {
                    Some(c) => c.delete_atom(value).map_err(|error| error.to_string()),
                    None => Ok(STATUS_NOT_IMPLEMENTED),
                })?)
            }
            "NtQuerySystemTime" => SyscallEffect::Status(self.query_time(memory, args[0])?),
            "NtQueryPerformanceCounter" => {
                SyscallEffect::Status(self.query_counter(memory, &args)?)
            }
            "NtDelayExecution" => {
                let alertable = args[0] as u8 != 0;
                let now_inst = std::time::Instant::now();
                match super::wine::parse_nt_timeout(memory, args[1], now_inst) {
                    Ok(Some(until)) if until > now_inst => {
                        SyscallEffect::Sleep { until, alertable }
                    }
                    Ok(_) => SyscallEffect::Yield,
                    Err(status) => SyscallEffect::Status(status),
                }
            }
            "NtYieldExecution" => SyscallEffect::Yield,
            "NtCreateKeyedEvent" | "NtCreateDirectoryObject" => {
                SyscallEffect::Status(self.dummy_handle(memory, args[0])?)
            }
            "NtOpenSection" | "NtQueryDirectoryObject" => {
                if args[0] != 0 {
                    let _ = write_u64(memory, args[0], 0);
                }
                SyscallEffect::Status(STATUS_OBJECT_NAME_NOT_FOUND)
            }
            "NtCreateEvent"
            | "NtOpenEvent"
            | "NtSetEvent"
            | "NtSetEventBoostPriority"
            | "NtResetEvent"
            | "NtClearEvent"
            | "NtPulseEvent"
            | "NtQueryEvent" => {
                SyscallEffect::Status(self.event_call(name, memory, &args, client)?)
            }
            "NtWaitForSingleObject" | "NtWaitForMultipleObjects" => SyscallEffect::Status(
                self.sync_wait(name, memory, &args, client)?
                    .unwrap_or(STATUS_SUCCESS),
            ),
            "NtWaitForKeyedEvent" | "NtReleaseKeyedEvent" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::WaitKeyed {
                    handle: args[0],
                    key: args[1],
                    alertable: args[2] as u8 != 0,
                    timeout_ptr: args[3],
                    is_release: name == "NtReleaseKeyedEvent",
                })
            }
            "NtOpenDirectoryObject"
            | "NtCreateMutant"
            | "NtReleaseMutant"
            | "NtOpenMutant"
            | "NtCreateSemaphore"
            | "NtOpenSemaphore"
            | "NtReleaseSemaphore"
            | "NtCreateTimer"
            | "NtOpenTimer"
            | "NtSetTimer"
            | "NtCancelTimer"
            | "NtQueryTimer" => SyscallEffect::Status(self.sync_call(name, memory, &args, client)?),
            "NtQueryDefaultLocale" | "NtQueryDefaultUILanguage" | "NtQueryInstallUILanguage" => {
                SyscallEffect::Status(self.query_locale(memory, &args, name)?)
            }
            "NtSetValueKey" => SyscallEffect::Status(self.set_value(memory, &args, client)?),
            "NtOpenKey" | "NtOpenKeyEx" => {
                SyscallEffect::Status(self.open_key(memory, &args, client)?)
            }
            "NtCreateKey" => SyscallEffect::Status(self.create_key(memory, &args, client)?),
            "NtQueryValueKey" => SyscallEffect::Status(self.query_value(memory, &args, client)?),
            "NtEnumerateKey" => SyscallEffect::Status(self.enumerate_key(memory, &args, client)?),
            "NtQueryKey" => SyscallEffect::Status(self.query_key(memory, &args, client)?),
            "NtEnumerateValueKey" => {
                SyscallEffect::Status(self.enumerate_value_key(memory, &args, client)?)
            }
            "NtCreateSection" => SyscallEffect::Status(self.create_section(memory, &args)?),
            "NtMapViewOfSection" | "NtMapViewOfSectionEx" => SyscallEffect::Status(self.map_view(
                memory,
                &args,
                name == "NtMapViewOfSectionEx",
            )?),
            "NtUnmapViewOfSection" | "NtUnmapViewOfSectionEx" => {
                let flags = if name == "NtUnmapViewOfSectionEx" {
                    args[2] as u32
                } else {
                    0
                };
                SyscallEffect::Status(self.unmap_data_view(memory, args[0], args[1], flags))
            }
            "NtAreMappedFilesTheSame" => {
                SyscallEffect::Status(self.are_mapped_files_same(memory, args[0], args[1]))
            }
            "NtQuerySection" => SyscallEffect::Status(self.query_section(memory, &args)?),
            "NtDuplicateObject" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::DuplicateHandle {
                    src_process: args[0],
                    src_handle: args[1],
                    dst_process: args[2],
                    dst_handle_ptr: args[3],
                    access: args[4] as u32,
                    attributes: args[5] as u32,
                    options: args[6] as u32,
                })
            }
            "NtRaiseHardError" => SyscallEffect::Status(STATUS_SUCCESS),
            "NtRaiseException" => SyscallEffect::ThreadOp(super::wine::ThreadOp::RaiseException {
                exc_rec_ptr: args[0],
                ctx_ptr: args[1],
                first_chance: args[2] as u8 != 0,
            }),
            "NtQueryInformationToken" => SyscallEffect::Status(self.query_token(memory, &args)?),
            "NtOpenProcessToken" => SyscallEffect::Status(self.dummy_handle(memory, args[2])?),
            "NtOpenProcessTokenEx" | "NtOpenThreadToken" => {
                SyscallEffect::Status(self.dummy_handle(memory, args[3])?)
            }
            "NtOpenThreadTokenEx" => SyscallEffect::Status(self.dummy_handle(memory, args[4])?),
            "NtSetInformationProcess" if args[1] as u32 == 41 => SyscallEffect::Status(
                self.reserve_thread_stack(memory, args[0], args[2], args[3] as u32),
            ),
            "NtSetInformationProcess" | "NtFlushInstructionCache" => {
                SyscallEffect::Status(STATUS_SUCCESS)
            }
            "NtSetThreadExecutionState" => {
                if args[1] != 0 {
                    let _ = write_u32(memory, args[1], 0x8000_0000);
                }
                SyscallEffect::Status(STATUS_SUCCESS)
            }
            "NtTestAlert" => SyscallEffect::ThreadOp(super::wine::ThreadOp::TestAlert),
            "NtAlertThread" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::AlertThread { handle: args[0] })
            }
            "NtQueueApcThread" => SyscallEffect::ThreadOp(super::wine::ThreadOp::QueueApc {
                handle: args[0],
                routine: args[1],
                arg1: args[2],
                arg2: args[3],
                arg3: args[4],
            }),
            "NtWaitForAlertByThreadId" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::WaitAlertById {
                    address: args[0],
                    timeout_ptr: args[1],
                })
            }
            "NtAlertThreadByThreadId" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::AlertById {
                    tid: args[0] as u32,
                })
            }
            "NtAlertMultipleThreadByThreadId" => {
                SyscallEffect::ThreadOp(super::wine::ThreadOp::AlertMultipleById {
                    tids_ptr: args[0],
                    count: args[1] as u32,
                })
            }
            "NtGetContextThread" => SyscallEffect::ThreadOp(super::wine::ThreadOp::GetContext {
                handle: args[0],
                ctx_ptr: args[1],
            }),
            "NtSetContextThread" => SyscallEffect::ThreadOp(super::wine::ThreadOp::SetContext {
                handle: args[0],
                ctx_ptr: args[1],
            }),
            "NtInitializeNlsFiles" => SyscallEffect::Status(self.init_nls(memory, &args)?),
            "NtGetNlsSectionPtr" => SyscallEffect::Status(self.nls_section(memory, &args)?),
            "NtFsControlFile" => SyscallEffect::Status(STATUS_NOT_IMPLEMENTED),
            "NtCreateThreadEx" => {
                let mut full = [0u64; 11];
                full[..8].copy_from_slice(&args);
                for (i, slot) in full.iter_mut().enumerate().skip(8) {
                    *slot = state.regs[RSP]
                        .checked_add(0x28 + (i as u64 - 4) * 8)
                        .and_then(|addr| read_u64(memory, addr).ok())
                        .unwrap_or(0);
                }
                SyscallEffect::ThreadOp(super::wine::ThreadOp::CreateThreadEx { args: full })
            }
            "NtOpenThread" => SyscallEffect::ThreadOp(super::wine::ThreadOp::OpenThread {
                handle_out: args[0],
                client_id_ptr: args[3],
            }),
            "NtSuspendThread" => SyscallEffect::ThreadOp(super::wine::ThreadOp::SuspendThread {
                handle: args[0],
                prev_count_ptr: args[1],
            }),
            "NtResumeThread" => SyscallEffect::ThreadOp(super::wine::ThreadOp::ResumeThread {
                handle: args[0],
                prev_count_ptr: args[1],
            }),
            "NtGetNextThread" => SyscallEffect::ThreadOp(super::wine::ThreadOp::GetNextThread {
                prev: args[1],
                out_handle: args[5],
            }),
            "NtCreateUserProcess" => {
                SyscallEffect::Status(self.create_user_process(memory, state, &args)?)
            }
            "NtOpenProcess" => {
                // Only the current process can be opened in this session;
                // other pids stay honestly unimplemented.
                let foreign = args[3] != 0
                    && read_u64(memory, args[3]).is_ok_and(|raw| {
                        let pid = raw as u32;
                        pid != 0 && client.as_ref().is_some_and(|c| c.pid != pid)
                    });
                if foreign {
                    SyscallEffect::Status(STATUS_NOT_IMPLEMENTED)
                } else if args[0] == 0
                    || memory
                        .check(args[0], 8, adv_cpu::amd64::Access::Write)
                        .is_err()
                {
                    SyscallEffect::Status(STATUS_ACCESS_VIOLATION)
                } else {
                    let handle = self.next_handle;
                    self.next_handle += 4;
                    match write_u64(memory, args[0], handle) {
                        Ok(()) => {
                            self.process_handles.insert(handle);
                            SyscallEffect::Status(STATUS_SUCCESS)
                        }
                        Err(_) => SyscallEffect::Status(STATUS_ACCESS_VIOLATION),
                    }
                }
            }
            _ => {
                self.note_missing(name);
                SyscallEffect::Status(STATUS_NOT_IMPLEMENTED)
            }
        };
        Ok(effect)
    }

    pub fn note_unix(&mut self, name: &str, funcs: u64) {
        self.unix_funcs
            .insert(name.trim_end_matches(".so").to_ascii_lowercase(), funcs);
    }

    pub fn unix_stem(&self, handle: u64) -> Option<&str> {
        self.unix_funcs
            .iter()
            .find_map(|(k, &v)| (v == handle).then_some(k.as_str()))
    }

    pub fn note_image(&mut self, base: u64, name: &str) {
        if !self.mapped_images.contains(&base) {
            self.mapped_images.push(base);
        }
        self.mapped_names.insert(base, name.to_string());
    }

    pub fn unix_call(
        &mut self,
        memory: &mut GuestAddressSpace,
        state: &ScalarState,
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let handle = state.regs[RCX];
        let code = state.regs[RDX] as u32;
        let args = state.regs[R8];
        if handle != 0 && handle != NTDLL_UNIXLIB && !self.is_ntdll_unix(handle) {
            return Ok(self.module_unix_call(handle, code, args));
        }
        match code {
            0 => self.load_so_dll(memory, args),
            1 => Ok(STATUS_SUCCESS),
            2 => debug_write(memory, args),
            3 => server_call(memory, args, client),
            4 => fd_to_handle(memory, args),
            5 => handle_to_fd(memory, args),
            6 => Ok(1),
            7 => system_time(memory, args),
            _ => {
                self.note_missing(format!("unix call {code}"));
                Ok(STATUS_NOT_IMPLEMENTED)
            }
        }
    }

    fn is_ntdll_unix(&self, handle: u64) -> bool {
        self.unix_funcs.get("ntdll").copied() == Some(handle)
    }

    fn module_unix_call(&mut self, handle: u64, code: u32, _args: u64) -> u32 {
        // win32u's Unix init only registers its syscall table. The session
        // serves those win32k calls through the shared fronts.
        if self.unix_funcs.get("win32u").copied() == Some(handle) && code == 0 {
            return STATUS_SUCCESS;
        }
        if let Some(stem) = self
            .unix_funcs
            .iter()
            .find_map(|(k, &v)| (v == handle).then_some(k.clone()))
        {
            if super::wine_fronts::input_trace_enabled() {
                eprintln!("[win64-input] unix_call dll={stem} code={code}");
            }
            // Network/DNS unixlibs have no process_attach at index 0; every
            // entry is a live host query that expects populated output buffers.
            // Returning STATUS_SUCCESS leaves output structs (e.g. ADDRINFOA)
            // uninitialized and causes callers to dereference garbage pointers.
            if matches!(stem.as_str(), "ws2_32" | "dnsapi" | "nsiproxy") {
                self.note_missing(format!("unixlib {stem} call {code}"));
                return STATUS_NOT_IMPLEMENTED;
            }
            // Explicit init stubs: process_attach (0) and process_detach (1)
            // do not write caller output buffers. Served tables (winegstreamer,
            // mmdevapi audio drivers) never reach here. Every other known
            // unixlib entry used to return STATUS_SUCCESS silently and leave
            // guests reading uninitialized memory.
            if matches!(code, 0 | 1) {
                return STATUS_SUCCESS;
            }
            self.note_missing(format!("unixlib {stem} call {code}"));
            return STATUS_NOT_IMPLEMENTED;
        }
        self.note_missing(format!("unixlib {handle:#x} call {code}"));
        STATUS_NOT_IMPLEMENTED
    }

    fn load_so_dll(&mut self, memory: &mut GuestAddressSpace, args: u64) -> Result<u32, String> {
        let name = unicode_string(memory, args)?;
        let stem = dll_stem(&name);
        let module = read_u64(memory, args + 16).unwrap_or(0);
        let Some(&funcs) = self.unix_funcs.get(&stem) else {
            return Ok(STATUS_DLL_NOT_FOUND);
        };
        if module != 0 {
            write_u64(memory, module, funcs)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn vm_alloc_overlap_end(&self, base: u64, end: u64) -> Option<u64> {
        let (&start, &size) = self.vm_allocs.range(..end).next_back()?;
        let alloc_end = start.saturating_add(size);
        (alloc_end > base).then_some(alloc_end)
    }

    fn vm_alloc_at(&self, address: u64) -> Option<(u64, u64)> {
        let (&start, &size) = self.vm_allocs.range(..=address).next_back()?;
        (address < start.saturating_add(size)).then_some((start, size))
    }

    pub(super) fn ensure_reserved_page(
        &mut self,
        memory: &mut GuestAddressSpace,
        address: u64,
    ) -> bool {
        if memory.page_permissions(address).is_some() {
            return false;
        }
        let Some((alloc_base, alloc_size)) = self.vm_alloc_at(address) else {
            return false;
        };
        let page = address & !(PAGE - 1);
        let end = alloc_base.saturating_add(alloc_size);
        if page < alloc_base || page >= end {
            return false;
        }
        memory
            .map_zeroed(
                page,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .is_ok()
    }

    fn allocate(&mut self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u32, String> {
        let base_ptr = args[1];
        let size_ptr = args[3];
        let mut size = read_u64(memory, size_ptr)?;
        let requested = read_u64(memory, base_ptr)?;
        let flags = args[4] as u32;
        let protect = args[5] as u32;
        let tracked = self.private_data.contains(requested);
        // Only ordinary non-executable application data enters this tier.
        if tracked
            || (requested == 0
                && args[0] == u64::MAX
                && args[2] == 0
                && protect == data_reservations::PAGE_READWRITE
                && flags == data_reservations::MEM_RESERVE)
        {
            if args[0] != u64::MAX || args[2] != 0 {
                return Ok(STATUS_INVALID_PARAMETER);
            }
            match self
                .private_data
                .allocate_with_protect(memory, requested, size, flags, protect)
            {
                Ok((base, len)) => {
                    write_u64(memory, base_ptr, base)?;
                    write_u64(memory, size_ptr, len)?;
                    return Ok(STATUS_SUCCESS);
                }
                Err(status) => return Ok(status),
            }
        }
        if size == 0 {
            return Ok(STATUS_INVALID_PARAMETER);
        }
        let protect = args[5] as u32;
        size = size.div_ceil(PAGE) * PAGE;
        let mut base = requested & !(PAGE - 1);
        if requested == 0 {
            base = self.next_alloc;
            loop {
                let Some(end) = base.checked_add(size) else {
                    return Ok(adv_nt::status::NO_MEMORY);
                };
                let mapped = memory.next_mapped_page(base).filter(|&page| page < end);
                let blocked_until = [
                    self.private_data.overlap_end(base, end),
                    self.section_views.overlap_end(base, end),
                    self.vm_alloc_overlap_end(base, end),
                    mapped.map(|page| page.saturating_add(PAGE)),
                ]
                .into_iter()
                .flatten()
                .max();
                match blocked_until {
                    None => break,
                    Some(next) => {
                        base = next.div_ceil(PAGE) * PAGE;
                    }
                }
            }
            self.next_alloc = base.saturating_add(size);
        }
        if self.private_data.overlaps(base, size) {
            return Ok(adv_nt::status::CONFLICTING_ADDRESSES);
        }
        let is_reserve = flags & data_reservations::MEM_RESERVE != 0;
        let want_commit = flags & data_reservations::MEM_COMMIT != 0;
        let perms = Permissions {
            read: (protect & 0xff) != 0x01,
            write: protect & 0xcc != 0 || protect & 0x04 != 0,
            execute: protect & 0xf0 != 0,
        };
        if requested != 0 && is_reserve {
            let Some(end) = base.checked_add(size) else {
                return Ok(adv_nt::status::NO_MEMORY);
            };
            if self.section_views.overlap_end(base, end).is_some()
                || self.vm_alloc_overlap_end(base, end).is_some()
                || memory.next_mapped_page(base).is_some_and(|p| p < end)
            {
                return Ok(adv_nt::status::CONFLICTING_ADDRESSES);
            }
        }
        if is_reserve && !want_commit {
            if let Some((alloc_base, alloc_size)) = self.vm_alloc_at(base) {
                let end = base.saturating_add(size);
                let alloc_end = alloc_base.saturating_add(alloc_size);
                if end <= alloc_end {
                    return Ok(adv_nt::status::CONFLICTING_ADDRESSES);
                }
            }
            if requested == 0 || self.vm_alloc_at(base).is_none() {
                self.vm_allocs.insert(base, size);
            }
            write_u64(memory, base_ptr, base)?;
            write_u64(memory, size_ptr, size)?;
            return Ok(STATUS_SUCCESS);
        }
        if want_commit {
            if let Some((alloc_base, alloc_size)) = self.vm_alloc_at(base) {
                let end = base.saturating_add(size);
                let alloc_end = alloc_base.saturating_add(alloc_size);
                if base < alloc_base || end > alloc_end {
                    return Ok(adv_nt::status::CONFLICTING_ADDRESSES);
                }
            }
            let end = base.saturating_add(size);
            let mut cur = base;
            while cur < end {
                let next_mapped = memory
                    .next_mapped_page(cur)
                    .filter(|&p| p < end)
                    .unwrap_or(end);
                if cur < next_mapped {
                    memory
                        .map_zeroed(cur, next_mapped - cur, perms)
                        .map_err(|error| format!("NtAllocateVirtualMemory: {error:?}"))?;
                }
                cur = next_mapped.saturating_add(PAGE);
            }
            if requested == 0 || is_reserve {
                self.vm_allocs.insert(base, size);
            }
            write_u64(memory, base_ptr, base)?;
            write_u64(memory, size_ptr, size)?;
            return Ok(STATUS_SUCCESS);
        }
        if self.vm_alloc_at(base).is_none() {
            self.vm_allocs.insert(base, size);
        }
        write_u64(memory, base_ptr, base)?;
        write_u64(memory, size_ptr, size)?;
        Ok(STATUS_SUCCESS)
    }

    fn free_data(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        let free_type = args[3] as u32;
        if free_type == data_reservations::MEM_DECOMMIT {
            if let Ok(base) = read_u64(memory, args[1])
                && !self.private_data.contains(base)
                && let Some((alloc_base, alloc_size)) = self.vm_alloc_at(base)
            {
                let req_size = read_u64(memory, args[2]).unwrap_or(0);
                let (start, end) = if req_size == 0 {
                    (alloc_base, alloc_base.saturating_add(alloc_size))
                } else {
                    let s = base & !(PAGE - 1);
                    let e = base
                        .saturating_add(req_size)
                        .div_ceil(PAGE)
                        .saturating_mul(PAGE)
                        .min(alloc_base.saturating_add(alloc_size));
                    (s, e)
                };
                let mut cur = start;
                while let Some(page) = memory.next_mapped_page(cur).filter(|&p| p < end) {
                    let mut run_end = page.saturating_add(PAGE);
                    while run_end < end && memory.page_permissions(run_end).is_some() {
                        run_end = run_end.saturating_add(PAGE);
                    }
                    let _ = memory.unmap(page, run_end - page);
                    cur = run_end;
                }
                write_u64(memory, args[1], start)?;
                write_u64(memory, args[2], end.saturating_sub(start))?;
                return Ok(STATUS_SUCCESS);
            }
            return self.decommit_data(memory, args[0], args[1], args[2]);
        }
        let base = read_u64(memory, args[1])?;
        if !self.private_data.contains(base) {
            if free_type == data_reservations::MEM_RELEASE
                && let Some((alloc_base, alloc_size)) = self.vm_alloc_at(base)
            {
                let end = alloc_base.saturating_add(alloc_size);
                let mut cur = alloc_base;
                while let Some(page) = memory.next_mapped_page(cur).filter(|&p| p < end) {
                    let mut run_end = page.saturating_add(PAGE);
                    while run_end < end && memory.page_permissions(run_end).is_some() {
                        run_end = run_end.saturating_add(PAGE);
                    }
                    let _ = memory.unmap(page, run_end - page);
                    cur = run_end;
                }
                self.vm_allocs.remove(&alloc_base);
            }
            return Ok(STATUS_SUCCESS);
        }
        if args[0] != u64::MAX {
            return Ok(STATUS_INVALID_PARAMETER);
        }
        let size = read_u64(memory, args[2])?;
        match self.private_data.release(memory, base, size, free_type) {
            Ok(()) => Ok(STATUS_SUCCESS),
            Err(status) => Ok(status),
        }
    }

    fn protect(&mut self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u32, String> {
        let address = read_u64(memory, args[1])?;
        let requested_size = read_u64(memory, args[2])?;
        let prot = args[3] as u32;
        if self.private_data.contains(address) {
            if args[0] != u64::MAX || args[4] == 0 {
                return Ok(STATUS_INVALID_PARAMETER);
            }
            return match self
                .private_data
                .protect(memory, address, requested_size, prot)
            {
                Ok((base, size, old)) => {
                    write_u64(memory, args[1], base)?;
                    write_u64(memory, args[2], size)?;
                    write_u32(memory, args[4], old)?;
                    Ok(STATUS_SUCCESS)
                }
                Err(status) => Ok(status),
            };
        }
        let base = address & !(PAGE - 1);
        let Some(end) = address
            .checked_add(requested_size.max(1))
            .and_then(|v| v.checked_add(PAGE - 1))
            .map(|v| v & !(PAGE - 1))
        else {
            return Ok(STATUS_INVALID_PARAMETER);
        };
        let size = (end - base).max(PAGE);
        if self.private_data.overlaps(base, size) {
            return Ok(adv_nt::status::CONFLICTING_ADDRESSES);
        }
        let old = memory
            .page_permissions(base)
            .map(win_protect)
            .unwrap_or(0x04);
        if memory.page_permissions(base).is_some() {
            memory
                .protect(
                    base,
                    size,
                    Permissions {
                        read: (prot & 0xff) != 0x01,
                        write: prot & 0xcc != 0 || prot & 0x04 != 0,
                        execute: prot & 0xf0 != 0,
                    },
                )
                .map_err(|error| format!("NtProtectVirtualMemory: {error:?}"))?;
        }
        write_u64(memory, args[1], base)?;
        write_u64(memory, args[2], size)?;
        if args[4] != 0 {
            write_u32(memory, args[4], old)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn query_virtual(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        const USER_MAX_END: u64 = 0x0000_7fff_ffff_0000;
        let class = args[2] as u32;
        let info = args[3];
        if class == MEMORY_WINE_UNIX_WOW64_FUNCS {
            return Ok(STATUS_DLL_NOT_FOUND);
        }
        if class == MEMORY_WINE_UNIX_FUNCS {
            if args[4] != 8 {
                return Ok(STATUS_INFO_LENGTH_MISMATCH);
            }
            let module = args[1];
            let Some(name) = self.mapped_names.get(&module).cloned() else {
                return Ok(STATUS_DLL_NOT_FOUND);
            };
            let Some(&funcs) = self.unix_funcs.get(&dll_stem(&name)) else {
                return Ok(STATUS_DLL_NOT_FOUND);
            };
            if info != 0 {
                write_u64(memory, info, funcs)?;
            }
            if args[5] != 0 {
                write_u64(memory, args[5], 8)?;
            }
            return Ok(STATUS_SUCCESS);
        }
        if class != MEMORY_BASIC_INFORMATION {
            return Ok(STATUS_INVALID_INFO_CLASS);
        }
        if args[4] < 48 {
            return Ok(STATUS_INFO_LENGTH_MISMATCH);
        }
        let page = args[1] & !(PAGE - 1);
        if page >= USER_MAX_END {
            return Ok(STATUS_INVALID_PARAMETER);
        }
        if let Some(region) = self.private_data.info(memory, page) {
            if info != 0 {
                write_u64(memory, info, region.base)?;
                write_u64(memory, info + 8, region.allocation)?;
                write_u32(memory, info + 16, data_reservations::PAGE_READWRITE)?;
                write_u64(memory, info + 24, region.len)?;
                write_u32(memory, info + 32, region.state)?;
                write_u32(memory, info + 36, region.protect)?;
                write_u32(memory, info + 40, 0x20000)?; // MEM_PRIVATE
            }
            if args[5] != 0 {
                write_u64(memory, args[5], 48)?;
            }
            return Ok(STATUS_SUCCESS);
        }
        let Some(perms) = memory.page_permissions(page) else {
            if let Some((alloc_base, alloc_size)) = self.vm_alloc_at(page) {
                let alloc_end = alloc_base.saturating_add(alloc_size).min(USER_MAX_END);
                let end = memory
                    .next_mapped_page(page)
                    .unwrap_or(alloc_end)
                    .min(alloc_end);
                if info != 0 {
                    write_u64(memory, info, page)?;
                    write_u64(memory, info + 8, alloc_base)?;
                    write_u32(memory, info + 16, 0x04)?;
                    write_u64(memory, info + 24, end.saturating_sub(page).max(PAGE))?;
                    write_u32(memory, info + 32, data_reservations::MEM_RESERVE)?;
                    write_u32(memory, info + 36, 0)?;
                    write_u32(memory, info + 40, 0x20000)?;
                }
            } else {
                let next_used = [
                    memory.next_mapped_page(page),
                    self.private_data.next_base(page),
                    self.section_views.next_base(page),
                    self.vm_allocs.range(page..).next().map(|(&b, _)| b),
                    Some(USER_MAX_END),
                ]
                .into_iter()
                .flatten()
                .filter(|&addr| addr > page)
                .min()
                .unwrap_or(USER_MAX_END)
                .min(USER_MAX_END);
                if info != 0 {
                    write_u64(memory, info, page)?;
                    write_u64(memory, info + 8, 0)?;
                    write_u32(memory, info + 16, 0)?;
                    write_u64(memory, info + 24, next_used - page)?;
                    write_u32(memory, info + 32, 0x10000)?;
                    write_u32(memory, info + 36, 0)?;
                    write_u32(memory, info + 40, 0)?;
                }
            }
            if args[5] != 0 {
                write_u64(memory, args[5], 48)?;
            }
            return Ok(STATUS_SUCCESS);
        };
        let (allocation, bound_end, mem_type) =
            if let Some((base, end, is_image)) = self.section_views.region_at(page) {
                (
                    base,
                    end.min(USER_MAX_END),
                    if is_image { 0x100_0000 } else { 0x4_0000 },
                )
            } else if let Some((base, size)) = self.vm_alloc_at(page) {
                (base, base.saturating_add(size).min(USER_MAX_END), 0x2_0000)
            } else {
                let mut allocation = page;
                while allocation >= PAGE && memory.page_permissions(allocation - PAGE).is_some() {
                    allocation -= PAGE;
                }
                let image = {
                    let mut mz = [0u8; 2];
                    memory.read(allocation, &mut mz).is_ok() && mz == *b"MZ"
                };
                (
                    allocation,
                    USER_MAX_END,
                    if image { 0x100_0000 } else { 0x2_0000 },
                )
            };
        let protect = win_protect(perms);
        let mut end = page + PAGE;
        while end < bound_end && memory.page_permissions(end) == Some(perms) {
            end += PAGE;
        }
        if info != 0 {
            write_u64(memory, info, page)?;
            write_u64(memory, info + 8, allocation)?;
            write_u32(memory, info + 16, protect)?;
            write_u64(memory, info + 24, end - page)?;
            write_u32(memory, info + 32, 0x1000)?;
            write_u32(memory, info + 36, protect)?;
            write_u32(memory, info + 40, mem_type)?;
        }
        if args[5] != 0 {
            write_u64(memory, args[5], 48)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn is_current_process(&self, handle: u64) -> bool {
        handle == u64::MAX || self.process_handles.contains(&handle)
    }

    fn copy_virtual(
        &self,
        memory: &mut GuestAddressSpace,
        process: u64,
        src: u64,
        dst: u64,
        size: u64,
        out_len: u64,
    ) -> Result<u32, String> {
        if !self.is_current_process(process) {
            return Ok(STATUS_INVALID_HANDLE);
        }
        if out_len != 0
            && memory
                .check(out_len, 8, adv_cpu::amd64::Access::Write)
                .is_err()
        {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        const CHUNK: usize = 64 * 1024;
        let mut buf = vec![0u8; (size as usize).min(CHUNK)];
        let mut copied = 0u64;
        while copied < size {
            let step = (size - copied).min(CHUNK as u64) as usize;
            let Some(s) = src.checked_add(copied) else {
                break;
            };
            let Some(d) = dst.checked_add(copied) else {
                break;
            };
            if memory.read(s, &mut buf[..step]).is_err() || memory.write(d, &buf[..step]).is_err() {
                // Retry page-by-page so a partial readable/writable prefix still copies.
                let mut offset = 0usize;
                while offset < step {
                    let page_rem = (PAGE - ((s + offset as u64) & (PAGE - 1))) as usize;
                    let sub = (step - offset).min(page_rem);
                    if memory.read(s + offset as u64, &mut buf[..sub]).is_err()
                        || memory.write(d + offset as u64, &buf[..sub]).is_err()
                    {
                        break;
                    }
                    offset += sub;
                }
                copied += offset as u64;
                if out_len != 0 {
                    let _ = write_u64(memory, out_len, copied);
                }
                return Ok(STATUS_PARTIAL_COPY);
            }
            copied += step as u64;
        }
        if out_len != 0 {
            write_u64(memory, out_len, copied)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn read_virtual(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        self.copy_virtual(memory, args[0], args[1], args[2], args[3], args[4])
    }

    fn write_virtual(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        self.copy_virtual(memory, args[0], args[2], args[1], args[3], args[4])
    }

    fn open_key(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let Some(client) = client else {
            return Ok(STATUS_NOT_IMPLEMENTED);
        };
        let (parent, attributes, name) = object_attributes(memory, args[2])?;
        let (error, hkey) = client
            .open_key(parent, args[1] as u32, attributes | 0x40, &name)
            .map_err(|error| error.to_string())?;
        if matches!(error, STATUS_SUCCESS | STATUS_PREDEFINED_HANDLE) && hkey != 0 {
            self.keys.insert(u64::from(hkey));
            if args[0] != 0 {
                write_u64(memory, args[0], u64::from(hkey))?;
            }
        }
        Ok(error)
    }

    fn create_key(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let Some(client) = client else {
            return Ok(STATUS_NOT_IMPLEMENTED);
        };
        let (parent, attributes, name) = object_attributes(memory, args[2])?;
        let mut wire = Vec::new();
        // Wine NtCreateKey opens an existing key and ignores case.
        for value in [parent, attributes | 0x40 | 0x80, 0, name.len() as u32] {
            wire.extend_from_slice(&value.to_le_bytes());
        }
        wire.extend_from_slice(&name);
        while wire.len() % 4 != 0 {
            wire.push(0);
        }
        let class = unicode_string_bytes(memory, args[4])?;
        let (mut error, hkey) = client
            .create_key(args[1] as u32, args[5] as u32, &wire, &class)
            .map_err(|error| error.to_string())?;
        let disposition = if error == STATUS_OBJECT_NAME_EXISTS {
            error = STATUS_SUCCESS;
            2
        } else {
            1
        };
        if error == STATUS_SUCCESS && hkey != 0 {
            self.keys.insert(u64::from(hkey));
            if args[0] != 0 {
                write_u64(memory, args[0], u64::from(hkey))?;
            }
            if args[6] != 0 {
                write_u32(memory, args[6], disposition)?;
            }
        }
        Ok(error)
    }

    fn set_value(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let Some(client) = client else {
            return Ok(STATUS_SUCCESS);
        };
        let name = unicode_string_bytes(memory, args[1])?;
        let kind = args[3] as i32;
        let data_ptr = args[4];
        let size = args[5] as u32 as usize;
        if size > 1024 * 1024 {
            return Ok(STATUS_INVALID_PARAMETER);
        }
        let mut data = vec![0u8; size];
        if size != 0 {
            if data_ptr == 0 {
                return Ok(STATUS_ACCESS_VIOLATION);
            }
            memory
                .read(data_ptr, &mut data)
                .map_err(|error| format!("{error:?}"))?;
        }
        client
            .set_key_value(args[0] as u32, kind, &name, &data)
            .map_err(|error| error.to_string())
    }

    fn query_value(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let Some(client) = client else {
            return Ok(STATUS_NOT_IMPLEMENTED);
        };
        let name = unicode_string_bytes(memory, args[1])?;
        let class = args[2] as u32;
        let info = args[3];
        let length = args[4] as u32;
        let (minimum, name_at, data_at) = match class {
            0 => (12u32, Some(12u64), None),
            1 => (20u32, Some(20u64), Some(20u64 + name.len() as u64)),
            2 => (12u32, None, Some(12u64)),
            3 => (8u32, None, Some(8u64)),
            _ => return Ok(STATUS_INVALID_PARAMETER),
        };
        let fixed = minimum
            + if name_at.is_some() {
                name.len() as u32
            } else {
                0
            };
        let mut data = vec![0; 65536];
        let (error, kind, total, size) = client
            .key_value(args[0] as u32, &name, &mut data)
            .map_err(|error| error.to_string())?;
        if error != 0 {
            return Ok(error);
        }
        let needed = fixed + if class == 0 { 0 } else { total };
        if args[5] != 0 {
            write_u32(memory, args[5], needed)?;
        }
        if info != 0 && length != 0 {
            let header: Vec<u32> = match class {
                0 => vec![0, kind as u32, name.len() as u32],
                1 => vec![
                    0,
                    kind as u32,
                    20 + name.len() as u32,
                    total,
                    name.len() as u32,
                ],
                2 => vec![0, kind as u32, total],
                _ => vec![kind as u32, total],
            };
            let header_bytes: Vec<u8> = header.iter().flat_map(|v| v.to_le_bytes()).collect();
            let header_copy = header_bytes.len().min(length as usize);
            memory
                .write(info, &header_bytes[..header_copy])
                .map_err(|error| format!("{error:?}"))?;
            if let Some(at) = name_at
                && length > minimum
            {
                let count = name.len().min((length - minimum) as usize);
                if count != 0 {
                    memory
                        .write(info + at, &name[..count])
                        .map_err(|error| format!("{error:?}"))?;
                }
            }
            if let Some(at) = data_at
                && length > fixed
            {
                let copy = size.min((length - fixed) as usize);
                if copy != 0 {
                    memory
                        .write(info + at, &data[..copy])
                        .map_err(|error| format!("{error:?}"))?;
                }
            }
        }
        if length < minimum {
            Ok(STATUS_BUFFER_TOO_SMALL)
        } else if length < needed {
            Ok(STATUS_BUFFER_OVERFLOW)
        } else {
            Ok(STATUS_SUCCESS)
        }
    }

    fn enumerate_key(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let index = args[1] as u32;
        if index == u32::MAX {
            return Ok(STATUS_NO_MORE_ENTRIES);
        }
        self.key_information(
            memory,
            args[0] as u32,
            index as i32,
            args[2] as i32,
            args[3],
            args[4] as u32,
            args[5],
            client,
        )
    }

    fn query_key(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        self.key_information(
            memory,
            args[0] as u32,
            -1,
            args[1] as i32,
            args[2],
            args[3] as u32,
            args[4],
            client,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn key_information(
        &mut self,
        memory: &mut GuestAddressSpace,
        key: u32,
        index: i32,
        class: i32,
        info: u64,
        length: u32,
        result_length: u64,
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let Some(client) = client else {
            return Ok(STATUS_NOT_IMPLEMENTED);
        };
        let fixed: u32 = match class {
            0 => 16, // KeyBasicInformation
            1 => 24, // KeyNodeInformation
            2 => 44, // KeyFullInformation
            3 => 4,  // KeyNameInformation
            4 => 40, // KeyCachedInformation
            _ => return Ok(STATUS_INVALID_PARAMETER),
        };
        let mut data = vec![0u8; length.saturating_sub(fixed) as usize];
        let (reply, size) = client
            .enum_key(key, index, class, &mut data)
            .map_err(|error| error.to_string())?;
        if reply.header.error != STATUS_SUCCESS {
            return Ok(reply.header.error);
        }
        if info != 0 && size != 0 && length > fixed {
            memory
                .write(info + u64::from(fixed), &data[..size])
                .map_err(|error| format!("{error:?}"))?;
        }
        let (low, high) = (reply.modif as u32, (reply.modif >> 32) as u32);
        let size_u32 = size as u32;
        let header: Vec<u32> = match class {
            0 => vec![low, high, 0, reply.namelen],
            2 => vec![
                low,
                high,
                0,
                if size_u32 != 0 { fixed } else { u32::MAX },
                size_u32,
                reply.subkeys as u32,
                reply.max_subkey as u32,
                reply.max_class as u32,
                reply.values as u32,
                reply.max_value as u32,
                reply.max_data as u32,
            ],
            1 => {
                let (class_offset, class_length) = if reply.namelen < size_u32 {
                    (fixed + reply.namelen, size_u32 - reply.namelen)
                } else {
                    (u32::MAX, 0)
                };
                vec![low, high, 0, class_offset, class_length, reply.namelen]
            }
            3 => vec![reply.namelen],
            _ => vec![
                low,
                high,
                0,
                reply.subkeys as u32,
                reply.max_subkey as u32,
                reply.values as u32,
                reply.max_value as u32,
                reply.max_data as u32,
                reply.namelen,
            ],
        };
        let header_bytes: Vec<u8> = header.iter().flat_map(|v| v.to_le_bytes()).collect();
        if info != 0 && length != 0 {
            let copy = header_bytes.len().min(length as usize);
            memory
                .write(info, &header_bytes[..copy])
                .map_err(|error| format!("{error:?}"))?;
        }
        let needed = fixed + reply.total;
        if result_length != 0 {
            write_u32(memory, result_length, needed)?;
        }
        if length < fixed {
            Ok(STATUS_BUFFER_TOO_SMALL)
        } else if length < needed {
            Ok(STATUS_BUFFER_OVERFLOW)
        } else {
            Ok(STATUS_SUCCESS)
        }
    }

    fn enumerate_value_key(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        client: Option<&mut Client>,
    ) -> Result<u32, String> {
        let Some(client) = client else {
            return Ok(STATUS_NOT_IMPLEMENTED);
        };
        let key = args[0] as u32;
        let index = args[1] as i32;
        let class = args[2] as u32;
        let info = args[3];
        let length = args[4] as u32;
        let result_length = args[5];
        let fixed: u32 = match class {
            0 => 12, // KeyValueBasicInformation
            1 => 20, // KeyValueFullInformation
            2 => 12, // KeyValuePartialInformation
            _ => return Ok(STATUS_INVALID_PARAMETER),
        };
        let mut data = vec![0u8; length.saturating_sub(fixed) as usize];
        let (reply, size) = client
            .enum_key_value(key, index, class as i32, &mut data)
            .map_err(|error| error.to_string())?;
        if reply.header.error != STATUS_SUCCESS {
            return Ok(reply.header.error);
        }
        if info != 0 && size != 0 && length > fixed {
            memory
                .write(info + u64::from(fixed), &data[..size])
                .map_err(|error| format!("{error:?}"))?;
        }
        let kind = reply.r#type as u32;
        let data_length = (size as u32).saturating_sub(reply.namelen.min(size as u32));
        let header: Vec<u32> = match class {
            0 => vec![0, kind, reply.namelen],
            1 => vec![0, kind, fixed + reply.namelen, data_length, reply.namelen],
            _ => vec![0, kind, data_length],
        };
        let header_bytes: Vec<u8> = header.iter().flat_map(|v| v.to_le_bytes()).collect();
        if info != 0 && length != 0 {
            let copy = header_bytes.len().min(length as usize);
            memory
                .write(info, &header_bytes[..copy])
                .map_err(|error| format!("{error:?}"))?;
        }
        let needed = fixed + reply.total;
        if result_length != 0 {
            write_u32(memory, result_length, needed)?;
        }
        if length < fixed {
            Ok(STATUS_BUFFER_TOO_SMALL)
        } else if length < needed {
            Ok(STATUS_BUFFER_OVERFLOW)
        } else {
            Ok(STATUS_SUCCESS)
        }
    }

    fn open_guest_path(
        &self,
        memory: &GuestAddressSpace,
        attributes: u64,
        path: &str,
        spec: scoped_paths::OpenSpec,
    ) -> Result<scoped_paths::Opened, u32> {
        let root = if attributes == 0 {
            0
        } else {
            read_u64(memory, attributes + 8).map_err(|_| STATUS_ACCESS_VIOLATION)?
        };
        if root == 0 {
            return scoped_paths::open_with_roots(
                &self.prefix,
                &self.dist_windows,
                self.game_root.as_deref(),
                self.install_dir.as_deref(),
                self.optical.as_ref(),
                path,
                spec,
            );
        }
        let file = self.files.get(&root).ok_or(STATUS_INVALID_HANDLE)?;
        let scope = *self.file_scopes.get(&root).ok_or(STATUS_INVALID_HANDLE)?;
        let mut opened = scoped_paths::open_relative(file, scope, path, spec)?;
        let parent = self
            .file_information
            .get(&root)
            .and_then(|info| info.name());
        opened.name = scoped_paths::join_names(parent, opened.name.as_deref());
        Ok(opened)
    }

    fn create_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        create_file: bool,
        options: u32,
    ) -> Result<u32, String> {
        let path = object_name(memory, args[2])?;
        if options & 0x1000 != 0 && (options & 0x1 != 0 || args[1] & 0x1001_0000 == 0) {
            return Ok(STATUS_ACCESS_DENIED);
        }
        // Stack slots for ULONG arguments may keep unrelated high bits.
        let disposition = if create_file { args[7] as u32 } else { 1 };
        let spec = match scoped_paths::OpenSpec::from_disposition(create_file, disposition, args[1])
        {
            Ok(spec) => spec.with_create_options(options),
            Err(status) => return Ok(status),
        };
        let file = self.open_guest_path(memory, args[2], &path, spec);
        match file {
            Ok(opened) => {
                if options & 0x1000 != 0 {
                    if opened.scope != scoped_paths::Scope::Prefix
                        || !opened
                            .name
                            .as_deref()
                            .is_some_and(|name| name.starts_with('\\'))
                    {
                        return Ok(STATUS_ACCESS_DENIED);
                    }
                    if !opened
                        .file
                        .metadata()
                        .is_ok_and(|metadata| metadata.is_file())
                    {
                        return Ok(STATUS_NOT_IMPLEMENTED);
                    }
                }
                let handle = self.alloc_handle();
                self.directory_scans
                    .register(handle, args[1] as u32, &opened.file);
                self.files.insert(handle, opened.file);
                self.file_scopes.insert(handle, opened.scope);
                self.file_names.insert(handle, path);
                let mut info =
                    file_information::OpenInformation::new(opened.name, args[1] as u32, options);
                if options & 0x1000 != 0 {
                    info.mark_delete_on_close();
                }
                self.file_information.insert(handle, info);
                write_u64(memory, args[0], handle)?;
                if args[3] != 0 {
                    write_u64(memory, args[3], 0)?;
                    write_u64(memory, args[3] + 8, 1)?;
                }
                Ok(STATUS_SUCCESS)
            }
            Err(status) => Ok(status),
        }
    }

    fn read_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        let Some(file) = self.files.get_mut(&args[0]) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        if args[7] != 0 {
            let offset = read_u64(memory, args[7]).unwrap_or(0);
            let _ = file.seek(SeekFrom::Start(offset));
        }
        let len = args[6] as u32 as usize;
        if len > 16 * 1024 * 1024 {
            return Ok(STATUS_INVALID_PARAMETER);
        }
        let mut buf = vec![0; len];
        let n = file.read(&mut buf).map_err(|error| error.to_string())?;
        memory
            .write(args[5], &buf[..n])
            .map_err(|error| format!("{error:?}"))?;
        if args[4] != 0 {
            write_u64(memory, args[4], 0)?;
            write_u64(memory, args[4] + 8, n as u64)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn write_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        let Some(file) = self.files.get_mut(&args[0]) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        let len = args[6] as u32 as usize;
        if len > 16 * 1024 * 1024 {
            return Ok(STATUS_INVALID_PARAMETER);
        }
        let mut buf = vec![0; len];
        memory
            .read(args[5], &mut buf)
            .map_err(|error| format!("{error:?}"))?;
        let n = file.write(&buf).map_err(|error| error.to_string())?;
        if args[4] != 0 {
            write_u64(memory, args[4], 0)?;
            write_u64(memory, args[4] + 8, n as u64)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn create_user_process(
        &mut self,
        memory: &mut GuestAddressSpace,
        state: &ScalarState,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        const PS_ATTRIBUTE_IMAGE_NAME: u64 = 0x20005;
        const PS_ATTRIBUTE_CLIENT_ID: u64 = 0x10003;
        const PS_ATTRIBUTE_IMAGE_INFO: u64 = 0x00006;
        const STATUS_INVALID_IMAGE_FORMAT: u32 = 0xc000_007b;

        let proc_out = args[0];
        let thread_out = args[1];
        if proc_out == 0
            || thread_out == 0
            || memory
                .check(proc_out, 8, adv_cpu::amd64::Access::Write)
                .is_err()
            || memory
                .check(thread_out, 8, adv_cpu::amd64::Access::Write)
                .is_err()
        {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        let rsp = state.regs[RSP];
        let params_ptr = read_u64(memory, rsp + 0x48).unwrap_or(0);
        let create_info_ptr = read_u64(memory, rsp + 0x50).unwrap_or(0);
        let attr_list_ptr = read_u64(memory, rsp + 0x58).unwrap_or(0);

        let read_utf16_bytes =
            |mem: &GuestAddressSpace, ptr: u64, byte_len: usize| -> Option<String> {
                if ptr == 0 || byte_len == 0 || byte_len > 65536 || !byte_len.is_multiple_of(2) {
                    return None;
                }
                let mut raw = vec![0u8; byte_len];
                mem.read(ptr, &mut raw).ok()?;
                let units: Vec<u16> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .take_while(|&u| u != 0)
                    .collect();
                Some(String::from_utf16_lossy(&units))
            };

        let read_param_us =
            |mem: &GuestAddressSpace, base: u64, off: u64, normalized: bool| -> Option<String> {
                let mut hdr = [0u8; 16];
                mem.read(base.checked_add(off)?, &mut hdr).ok()?;
                let len = u16::from_le_bytes(hdr[0..2].try_into().unwrap()) as usize;
                let mut buf = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
                if buf == 0 || len == 0 {
                    return None;
                }
                if !normalized {
                    buf = base.checked_add(buf)?;
                }
                read_utf16_bytes(mem, buf, len)
            };

        let mut current_dir = r"C:\".to_string();
        let mut param_image = String::new();
        let mut command_line = String::new();
        let mut environment: Option<Vec<u8>> = None;
        if params_ptr != 0 {
            let flags = read_u32(memory, params_ptr + 8).unwrap_or(0);
            let normalized = (flags & 1) != 0;
            if let Some(dir) = read_param_us(memory, params_ptr, 0x38, normalized)
                && !dir.is_empty()
            {
                current_dir = dir;
            }
            if let Some(img) = read_param_us(memory, params_ptr, 0x60, normalized) {
                param_image = img;
            }
            if let Some(cmd) = read_param_us(memory, params_ptr, 0x70, normalized) {
                command_line = cmd;
            }
            let mut env_ptr = read_u64(memory, params_ptr + 0x80).unwrap_or(0);
            if env_ptr != 0 {
                if !normalized {
                    env_ptr = params_ptr.wrapping_add(env_ptr);
                }
                let max_env = read_u64(memory, params_ptr + 0x3f0).unwrap_or(0).min(65536) as usize;
                let mut buf = Vec::new();
                let limit_units = if max_env >= 4 { max_env / 2 } else { 32768 };
                let mut prev_zero = false;
                for i in 0..limit_units {
                    let mut u = [0u8; 2];
                    if memory.read(env_ptr + i as u64 * 2, &mut u).is_err() {
                        break;
                    }
                    buf.extend_from_slice(&u);
                    let is_zero = u == [0, 0];
                    if is_zero && prev_zero {
                        break;
                    }
                    prev_zero = is_zero;
                }
                if buf.len() >= 4 {
                    if !buf.ends_with(&[0, 0, 0, 0]) {
                        buf.extend_from_slice(&[0, 0, 0, 0]);
                    }
                    environment = Some(buf);
                }
            }
        }

        let mut attr_image: Option<String> = None;
        let mut client_id_out: Option<u64> = None;
        let mut image_info_out: Option<(u64, usize)> = None;
        if attr_list_ptr != 0 {
            let total = read_u64(memory, attr_list_ptr).unwrap_or(0).min(4096);
            let mut off = 8u64;
            while off + 32 <= total {
                let attr = read_u64(memory, attr_list_ptr + off).unwrap_or(0);
                let size = read_u64(memory, attr_list_ptr + off + 8).unwrap_or(0) as usize;
                let val_ptr = read_u64(memory, attr_list_ptr + off + 16).unwrap_or(0);
                match attr {
                    PS_ATTRIBUTE_IMAGE_NAME => {
                        attr_image = read_utf16_bytes(memory, val_ptr, size);
                    }
                    PS_ATTRIBUTE_CLIENT_ID if val_ptr != 0 && size >= 16 => {
                        client_id_out = Some(val_ptr);
                    }
                    PS_ATTRIBUTE_IMAGE_INFO if val_ptr != 0 && size >= 64 => {
                        image_info_out = Some((val_ptr, size));
                    }
                    _ => {}
                }
                off += 32;
            }
        }

        let target_path = attr_image
            .or_else(|| (!param_image.is_empty()).then_some(param_image.clone()))
            .unwrap_or_else(|| self.image_path.clone());
        let target_name = target_path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if target_name == "winedbg.exe" {
            return Ok(STATUS_NOT_IMPLEMENTED);
        }
        let mut opened = match scoped_paths::open_with_roots(
            &self.prefix,
            &self.dist_windows,
            self.game_root.as_deref(),
            self.install_dir.as_deref(),
            self.optical.as_ref(),
            &target_path,
            scoped_paths::OpenSpec::read_only(),
        ) {
            Ok(opened) => opened,
            Err(status) => return Ok(status),
        };
        let mut exe_bytes = Vec::new();
        if opened.file.read_to_end(&mut exe_bytes).is_err() {
            return Ok(STATUS_INVALID_IMAGE_FORMAT);
        }
        let (arch, info_bytes) = if let Ok(pe) = Pe64Image::parse(&exe_bytes) {
            (
                super::wine::GuestArch::Amd64,
                section_image_info(&exe_bytes, &pe),
            )
        } else if let Ok(pe32) = adv_pe::Pe::parse(&exe_bytes) {
            (
                super::wine::GuestArch::I386,
                section_image_info_pe32(&exe_bytes, &pe32),
            )
        } else {
            return Ok(STATUS_INVALID_IMAGE_FORMAT);
        };
        if let Some((out, _)) = image_info_out {
            let _ = memory.write(out, &info_bytes);
        }
        let host_path = scoped_paths::resolve_host_path(
            &self.prefix,
            &self.dist_windows,
            self.game_root.as_deref(),
            self.install_dir.as_deref(),
            &target_path,
        );
        let dos_image = if !param_image.is_empty() {
            param_image
        } else {
            target_path
                .strip_prefix(r"\??\")
                .unwrap_or(&target_path)
                .to_string()
        };
        let exe_name = dos_image
            .rsplit(['\\', '/'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("child.exe")
            .to_string();
        if command_line.is_empty() {
            command_line = dos_image.clone();
        }
        let proc_handle = self.next_handle;
        self.next_handle += 4;
        let thread_handle = self.next_handle;
        self.next_handle += 4;
        self.child_handles.insert(proc_handle);
        self.child_handles.insert(thread_handle);
        write_u64(memory, proc_out, proc_handle)?;
        write_u64(memory, thread_out, thread_handle)?;
        if let Some(cid_ptr) = client_id_out {
            let idx = self.spawned_processes.len() as u64 + 1;
            let _ = write_u64(memory, cid_ptr, 0x100 + idx * 8);
            let _ = write_u64(memory, cid_ptr + 8, 0x104 + idx * 8);
        }
        if create_info_ptr != 0 {
            let _ = write_u32(memory, create_info_ptr + 8, 7); // PsCreateSuccess
        }
        if super::wine_fronts::input_trace_enabled() {
            eprintln!(
                "[win64-input] spawn_process image={dos_image:?} cmd={command_line:?} dir={current_dir:?}"
            );
        }
        self.spawned_processes.push_back(SpawnedProcess {
            arch,
            host_path,
            exe_bytes,
            exe_name,
            image_path: dos_image,
            command_line,
            current_dir,
            environment,
        });
        Ok(STATUS_SUCCESS)
    }

    fn query_process(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        let class = args[1];
        let info = args[2];
        let length = args[3];
        match class {
            0 => {
                if info != 0 {
                    write_u64(memory, info + 8, self.peb)?;
                    write_u64(memory, info + 16, u64::MAX)?;
                    write_u64(memory, info + 24, 8)?;
                    write_u64(memory, info + 32, 1)?;
                    write_u64(memory, info + 40, 0)?;
                }
                if args[4] != 0 {
                    write_u64(memory, args[4], 48)?;
                }
            }
            7 | 31 => {
                if info != 0 {
                    write_u32(memory, info, 0)?;
                }
            }
            27 | 43 => {
                let path = if class == 43 {
                    self.image_path
                        .strip_prefix(r"\??\")
                        .unwrap_or(&self.image_path)
                        .to_string()
                } else {
                    self.image_path.clone()
                };
                let needed = 16 + (path.encode_utf16().count() as u64 + 1) * 2;
                if args[4] != 0 {
                    write_u64(memory, args[4], needed)?;
                }
                if info != 0 && length >= needed {
                    write_unicode(memory, info, &path)?;
                } else if length < needed {
                    return Ok(STATUS_INFO_LENGTH_MISMATCH);
                }
            }
            37 => {
                let mut bytes = Vec::new();
                if let Ok(mut opened) = scoped_paths::open_with_roots(
                    &self.prefix,
                    &self.dist_windows,
                    self.game_root.as_deref(),
                    self.install_dir.as_deref(),
                    self.optical.as_ref(),
                    &self.image_path,
                    scoped_paths::OpenSpec::read_only(),
                ) && opened.file.read_to_end(&mut bytes).is_ok()
                    && let Ok(pe) = Pe64Image::parse(&bytes)
                {
                    if info != 0 && length >= 64 {
                        let image = section_image_info(&bytes, &pe);
                        memory
                            .write(info, &image)
                            .map_err(|error| format!("{error:?}"))?;
                    }
                    if args[4] != 0 {
                        write_u64(memory, args[4], 64)?;
                    }
                }
            }
            _ => {
                if info != 0 && length != 0 {
                    let zeros = vec![0u8; length.min(256) as usize];
                    memory
                        .write(info, &zeros)
                        .map_err(|error| format!("{error:?}"))?;
                }
            }
        }
        Ok(STATUS_SUCCESS)
    }

    fn query_system(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        if matches!(args[0] as u32, 44 | 102) {
            let zone = adv_nt::timezone::regional_default(0x411).unwrap().encode();
            let size = if args[0] as u32 == 44 {
                adv_nt::timezone::STATIC_SIZE
            } else {
                zone.len()
            };
            if args[3] != 0 {
                write_u32(memory, args[3], size as u32)?;
            }
            if (args[2] as u32) < size as u32 {
                return Ok(adv_nt::status::INFO_LENGTH_MISMATCH);
            }
            return Ok(if memory.write(args[1], &zone[..size]).is_ok() {
                STATUS_SUCCESS
            } else {
                adv_nt::status::ACCESS_VIOLATION
            });
        }
        if args[0] as u32 == 23 {
            // One SYSTEM_INTERRUPT_INFORMATION per advertised processor.
            let mut bytes = [0; adv_nt::system::INTERRUPT_SIZE];
            if args[3] != 0 {
                write_u32(memory, args[3], bytes.len() as u32)?;
            }
            if (args[2] as u32) < bytes.len() as u32 {
                return Ok(adv_nt::status::INFO_LENGTH_MISMATCH);
            }
            adv_nt::system::interrupt_information(&mut bytes).map_err(|e| format!("{e:?}"))?;
            return Ok(if memory.write(args[1], &bytes).is_ok() {
                STATUS_SUCCESS
            } else {
                adv_nt::status::ACCESS_VIOLATION
            });
        }
        if args[0] == 0 {
            if args[3] != 0 {
                write_u32(memory, args[3], 64)?;
            }
            if args[2] < 64 {
                return Ok(adv_nt::status::INFO_LENGTH_MISMATCH);
            }
            if args[1] != 0 {
                memory
                    .write(args[1], &[0u8; 64])
                    .map_err(|error| format!("{error:?}"))?;
                // Win64 SYSTEM_BASIC_INFORMATION (64 bytes):
                // +0x04 KeMaximumIncrement, +0x08 PageSize, +0x0c..+0x14 physical page bounds,
                // +0x18 AllocationGranularity (ULONG_PTR), +0x20 LowestUserAddress,
                // +0x28 HighestUserAddress, +0x30 ActiveProcessorsAffinityMask,
                // +0x38 NumberOfProcessors.
                write_u32(memory, args[1] + 4, 156_250)?;
                write_u32(memory, args[1] + 8, PAGE as u32)?;
                write_u32(memory, args[1] + 12, 0x40000)?;
                write_u32(memory, args[1] + 16, 1)?;
                write_u32(memory, args[1] + 20, 0x40000)?;
                write_u64(memory, args[1] + 24, 0x10000)?;
                write_u64(memory, args[1] + 32, 0x10000)?;
                write_u64(memory, args[1] + 40, 0x7fff_fffe_ffff)?;
                write_u64(memory, args[1] + 48, 1)?;
                memory
                    .write(args[1] + 56, &[1])
                    .map_err(|error| format!("{error:?}"))?;
            }
            return Ok(STATUS_SUCCESS);
        }
        if args[0] == 1 {
            if args[3] != 0 {
                write_u32(memory, args[3], 12)?;
            }
            if args[2] < 12 {
                return Ok(adv_nt::status::INFO_LENGTH_MISMATCH);
            }
            if args[1] != 0 {
                // SYSTEM_CPU_INFORMATION (12 bytes):
                // +0x00 ProcessorArchitecture (9 = PROCESSOR_ARCHITECTURE_AMD64)
                // +0x02 ProcessorLevel (6 = Family 6)
                // +0x04 ProcessorRevision (model/stepping)
                // +0x06 MaximumProcessors (1)
                // +0x08 ProcessorFeatureBits
                let mut cpu = [0u8; 12];
                cpu[0..2].copy_from_slice(&9u16.to_le_bytes());
                cpu[2..4].copy_from_slice(&6u16.to_le_bytes());
                cpu[4..6].copy_from_slice(&0x0900u16.to_le_bytes());
                cpu[6..8].copy_from_slice(&1u16.to_le_bytes());
                memory
                    .write(args[1], &cpu)
                    .map_err(|error| format!("{error:?}"))?;
            }
            return Ok(STATUS_SUCCESS);
        }
        if args[3] != 0 {
            write_u32(memory, args[3], 64)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn query_time(&mut self, memory: &mut GuestAddressSpace, out: u64) -> Result<u32, String> {
        if out != 0 {
            write_u64(memory, out, windows_time())?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn query_counter(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        // Wine's PE RtlQueryPerformanceFrequency returns 10 MHz without
        // consulting the syscall. Use the same origin as shared interrupt time.
        if memory
            .check(args[0], 8, adv_cpu::amd64::Access::Write)
            .is_err()
            || (args[1] != 0
                && memory
                    .check(args[1], 8, adv_cpu::amd64::Access::Write)
                    .is_err())
        {
            return Ok(STATUS_ACCESS_VIOLATION);
        }
        let ticks = self.started.elapsed().as_nanos() / 100;
        write_u64(memory, args[0], ticks as u64)?;
        if args[1] != 0 {
            write_u64(memory, args[1], 10_000_000)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn query_token(&self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u32, String> {
        // S-1-5-21-0-0-0-1000 matching Wine's default HKCU user hive.
        const USER_SID: [u8; 28] = [
            1, 5, 0, 0, 0, 0, 0, 5, // Revision=1, SubAuthCount=5, SECURITY_NT_AUTHORITY
            21, 0, 0, 0, // 21
            0, 0, 0, 0, // 0
            0, 0, 0, 0, // 0
            0, 0, 0, 0, // 0
            0xe8, 0x03, 0, 0, // 1000
        ];
        // S-1-16-12288 (SECURITY_MANDATORY_HIGH_RID).
        const HIGH_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 16, 0, 0x30, 0, 0];
        let class = args[1] as u32;
        let info = args[2];
        let length = args[3] as u32;
        let ret_len = args[4];
        match class {
            // TokenUser (1): TOKEN_USER { SID_AND_ATTRIBUTES { PSID (8), DWORD (4), pad (4) } }
            1 => {
                let needed = 16 + USER_SID.len() as u32;
                if ret_len != 0 {
                    write_u32(memory, ret_len, needed)?;
                }
                if length < needed {
                    return Ok(adv_nt::status::BUFFER_TOO_SMALL);
                }
                if info == 0 {
                    return Ok(adv_nt::status::ACCESS_VIOLATION);
                }
                write_u64(memory, info, info + 16)?;
                write_u64(memory, info + 8, 0)?;
                memory
                    .write(info + 16, &USER_SID)
                    .map_err(|e| format!("{e:?}"))?;
                Ok(STATUS_SUCCESS)
            }
            // TokenGroups (2) | TokenPrivileges (3): empty list (DWORD count = 0).
            2 | 3 => {
                let needed = 4u32;
                if ret_len != 0 {
                    write_u32(memory, ret_len, needed)?;
                }
                if length < needed {
                    return Ok(adv_nt::status::BUFFER_TOO_SMALL);
                }
                if info == 0 {
                    return Ok(adv_nt::status::ACCESS_VIOLATION);
                }
                write_u32(memory, info, 0)?;
                Ok(STATUS_SUCCESS)
            }
            // TokenOwner (4) | TokenPrimaryGroup (5): PSID (8) + SID bytes.
            4 | 5 => {
                let needed = 8 + USER_SID.len() as u32;
                if ret_len != 0 {
                    write_u32(memory, ret_len, needed)?;
                }
                if length < needed {
                    return Ok(adv_nt::status::BUFFER_TOO_SMALL);
                }
                if info == 0 {
                    return Ok(adv_nt::status::ACCESS_VIOLATION);
                }
                write_u64(memory, info, info + 8)?;
                memory
                    .write(info + 8, &USER_SID)
                    .map_err(|e| format!("{e:?}"))?;
                Ok(STATUS_SUCCESS)
            }
            // TokenType (8), TokenImpersonationLevel (9), TokenSessionId (12),
            // TokenElevationType (18), TokenElevation (20).
            8 | 9 | 12 | 18 | 20 => {
                let needed = 4u32;
                if ret_len != 0 {
                    write_u32(memory, ret_len, needed)?;
                }
                if length < needed {
                    return Ok(adv_nt::status::BUFFER_TOO_SMALL);
                }
                if info == 0 {
                    return Ok(adv_nt::status::ACCESS_VIOLATION);
                }
                let value = match class {
                    9 => 2, // SecurityImpersonation
                    _ => 1,
                };
                write_u32(memory, info, value)?;
                Ok(STATUS_SUCCESS)
            }
            // TokenIntegrityLevel (25): SID_AND_ATTRIBUTES (16) + HIGH_SID (12).
            25 => {
                let needed = 16 + HIGH_SID.len() as u32;
                if ret_len != 0 {
                    write_u32(memory, ret_len, needed)?;
                }
                if length < needed {
                    return Ok(adv_nt::status::BUFFER_TOO_SMALL);
                }
                if info == 0 {
                    return Ok(adv_nt::status::ACCESS_VIOLATION);
                }
                write_u64(memory, info, info + 16)?;
                write_u64(memory, info + 8, 0x60)?;
                memory
                    .write(info + 16, &HIGH_SID)
                    .map_err(|e| format!("{e:?}"))?;
                Ok(STATUS_SUCCESS)
            }
            _ => Ok(adv_nt::status::INVALID_INFO_CLASS),
        }
    }

    fn query_locale(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        name: &str,
    ) -> Result<u32, String> {
        let out = if name == "NtQueryDefaultLocale" {
            args[1]
        } else {
            args[0]
        };
        if out != 0 {
            if name == "NtQueryDefaultLocale" {
                write_u32(memory, out, 0x0411)?;
            } else {
                memory
                    .write(out, &0x0411u16.to_le_bytes())
                    .map_err(|error| format!("{error:?}"))?;
            }
        }
        Ok(STATUS_SUCCESS)
    }

    fn are_mapped_files_same(&self, memory: &GuestAddressSpace, first: u64, second: u64) -> u32 {
        if memory.page_permissions(first).is_none() || memory.page_permissions(second).is_none() {
            return adv_nt::status::INVALID_ADDRESS;
        }
        if self.private_data.contains(first) || self.private_data.contains(second) {
            return adv_nt::status::CONFLICTING_ADDRESSES;
        }
        match self.section_views.compare(first, second) {
            Some(true) => STATUS_SUCCESS,
            Some(false) => 0xc000_00d4, // STATUS_NOT_SAME_DEVICE
            // Bootstrap images and private allocations do not yet have a
            // reliable section provenance record. Do not compare their names.
            None => STATUS_NOT_IMPLEMENTED,
        }
    }

    fn create_section(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        let file_handle = args[6];
        let attributes = args[5] as u32;
        let mut bytes = Vec::new();
        let mut backing = None;
        if file_handle != 0 {
            let Some(file) = self.files.get_mut(&file_handle) else {
                return Ok(STATUS_INVALID_HANDLE);
            };
            backing = mapped_files::Backing::from_file(file);
            file.seek(SeekFrom::Start(0))
                .map_err(|error| error.to_string())?;
            file.read_to_end(&mut bytes)
                .map_err(|error| error.to_string())?;
        }
        let handle = self.alloc_handle();
        let name = self
            .file_names
            .get(&file_handle)
            .cloned()
            .unwrap_or_default();
        self.sections.insert(
            handle,
            Section {
                bytes,
                image: attributes & SEC_IMAGE != 0,
                name,
                backing,
            },
        );
        write_u64(memory, args[0], handle)?;
        Ok(STATUS_SUCCESS)
    }

    fn map_view(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
        extended: bool,
    ) -> Result<u32, String> {
        let Some(section) = self.sections.get(&args[0]) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        let image = section.image;
        let base_ptr = args[2];
        if !image {
            // Ex has a different argument layout and additional mapping modes.
            // Do not create an owned data view from the standard call's slots.
            if extended {
                return Ok(STATUS_NOT_IMPLEMENTED);
            }
            if args[1] != u64::MAX {
                return Ok(STATUS_INVALID_HANDLE);
            }
            let bytes = section.bytes.clone();
            let backing = section.backing.clone();
            return self.map_data_view(memory, base_ptr, args[6], args[5], &bytes, backing);
        }
        let bytes = section.bytes.clone();
        let section_name = section.name.clone();
        let backing = section.backing.clone();
        let size_ptr = args[6];
        let mut size = if size_ptr != 0 {
            read_u64(memory, size_ptr)?
        } else {
            0
        };
        if image && let Ok(pe) = Pe64Image::parse(&bytes) {
            size = u64::from(pe.mapped_size());
            let mut base = if base_ptr != 0 {
                read_u64(memory, base_ptr)?
            } else {
                0
            };
            if base == 0 {
                base = pe.headers().image_base;
                if memory.page_permissions(base).is_some() && !same_mapped_image(memory, base, &pe)
                {
                    base = self.next_alloc;
                    self.next_alloc += size.div_ceil(PAGE) * PAGE;
                }
            }
            if self.private_data.overlaps(base, size) {
                return Ok(adv_nt::status::CONFLICTING_ADDRESSES);
            }
            // A second view of an already mapped image must keep snapped imports.
            let fresh = memory.page_permissions(base).is_none();
            if fresh {
                if base != pe.headers().image_base && (pe.headers().characteristics & 0x0001) != 0 {
                    return Ok(adv_nt::status::CONFLICTING_ADDRESSES);
                }
                map_pe_bytes(memory, &pe, base, &bytes)?;
                if base != pe.headers().image_base {
                    if pe.headers().dirs[5].is_present() {
                        for fixup in pe
                            .relocations_for(base)
                            .map_err(|error| error.to_string())?
                        {
                            write_u64(memory, base + u64::from(fixup.rva), fixup.value)?;
                        }
                    } else {
                        // Pure RIP-relative / resource-only PE32+ image with no .reloc
                        // directory and without IMAGE_FILE_RELOCS_STRIPPED: advertise the
                        // actual mapped base in OptionalHeader.ImageBase.
                        let rva = u64::from(pe.headers().nt_headers) + 48;
                        write_u64(memory, base + rva, base)?;
                    }
                }
                if !self.mapped_images.contains(&base) {
                    self.mapped_images.push(base);
                }
                if !section_name.is_empty() {
                    self.mapped_names.insert(base, section_name.clone());
                }
            }
            if base_ptr != 0 {
                write_u64(memory, base_ptr, base)?;
            }
            if size_ptr != 0 {
                write_u64(memory, size_ptr, size)?;
            }
            if fresh {
                self.section_views.record(base, size, true, backing);
                if pe.headers().dirs[3].rva != 0
                    && let Ok(functions) = pe.runtime_functions()
                    && !functions.is_empty()
                {
                    let pdata_va = base + u64::from(pe.headers().dirs[3].rva);
                    self.pending_pdata.push((base, size, pdata_va, functions));
                }
            }
            return Ok(STATUS_SUCCESS);
        }
        if size == 0 {
            size = (bytes.len() as u64).max(PAGE);
        }
        size = size.div_ceil(PAGE) * PAGE;
        let mut base = if base_ptr != 0 {
            read_u64(memory, base_ptr)?
        } else {
            0
        };
        if base == 0 {
            base = self.next_alloc;
            self.next_alloc += size;
        }
        if self.private_data.overlaps(base, size) {
            return Ok(adv_nt::status::CONFLICTING_ADDRESSES);
        }
        let fresh = memory.page_permissions(base).is_none();
        if fresh {
            memory
                .map_zeroed(
                    base,
                    size,
                    Permissions {
                        read: true,
                        write: true,
                        execute: false,
                    },
                )
                .map_err(|error| format!("NtMapViewOfSection: {error:?}"))?;
        }
        if !bytes.is_empty() {
            let n = bytes.len().min(size as usize);
            memory
                .write(base, &bytes[..n])
                .map_err(|error| format!("{error:?}"))?;
        }
        if base_ptr != 0 {
            write_u64(memory, base_ptr, base)?;
        }
        if size_ptr != 0 {
            write_u64(memory, size_ptr, size)?;
        }
        if fresh {
            self.section_views.record(base, size, false, backing);
        }
        Ok(STATUS_SUCCESS)
    }

    fn query_section(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        let Some(section) = self.sections.get(&args[0]) else {
            return Ok(STATUS_INVALID_HANDLE);
        };
        if args[1] == 1
            && args[2] != 0
            && let Ok(pe) = Pe64Image::parse(&section.bytes)
        {
            let image = section_image_info(&section.bytes, &pe);
            memory
                .write(args[2], &image)
                .map_err(|error| format!("{error:?}"))?;
            if args[4] != 0 {
                write_u64(memory, args[4], image.len() as u64)?;
            }
        }
        let _ = STATUS_INFO_LENGTH_MISMATCH;
        let _ = STATUS_INVALID_PARAMETER;
        Ok(STATUS_SUCCESS)
    }

    fn dummy_handle(&mut self, memory: &mut GuestAddressSpace, out: u64) -> Result<u32, String> {
        let handle = self.alloc_handle();
        if out != 0 {
            write_u64(memory, out, handle)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn alloc_handle(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle += 4;
        handle
    }

    fn init_nls(&mut self, memory: &mut GuestAddressSpace, args: &[u64; 8]) -> Result<u32, String> {
        let Ok(bytes) = std::fs::read(self.nls_dir.join("locale.nls")) else {
            return Ok(STATUS_OBJECT_NAME_NOT_FOUND);
        };
        let base = self.map_bytes(memory, &bytes)?;
        if args[0] != 0 {
            write_u64(memory, args[0], base)?;
        }
        if args[1] != 0 {
            write_u32(memory, args[1], 0x0411)?;
        }
        if args[2] != 0 {
            write_u64(memory, args[2], bytes.len() as u64)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn nls_section(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: &[u64; 8],
    ) -> Result<u32, String> {
        let name = match args[0] as u32 {
            9 => "sortdefault.nls".to_string(),
            10 => "l_intl.nls".to_string(),
            11 => format!("c_{:03}.nls", args[1] as u32),
            12 => match args[1] as u32 {
                1 => "normnfc.nls".to_string(),
                2 => "normnfd.nls".to_string(),
                5 => "normnfkc.nls".to_string(),
                6 => "normnfkd.nls".to_string(),
                13 => "normidna.nls".to_string(),
                _ => return Ok(STATUS_OBJECT_NAME_NOT_FOUND),
            },
            _ => return Ok(STATUS_INVALID_PARAMETER),
        };
        let path = self.nls_dir.join(&name);
        let Ok(bytes) = std::fs::read(&path) else {
            return Ok(STATUS_OBJECT_NAME_NOT_FOUND);
        };
        let base = self.map_bytes(memory, &bytes)?;
        if args[3] != 0 {
            write_u64(memory, args[3], base)?;
        }
        if args[4] != 0 {
            write_u64(memory, args[4], bytes.len() as u64)?;
        }
        Ok(STATUS_SUCCESS)
    }

    fn map_bytes(&mut self, memory: &mut GuestAddressSpace, bytes: &[u8]) -> Result<u64, String> {
        let size = (bytes.len() as u64).div_ceil(PAGE) * PAGE;
        let base = self.next_alloc;
        if self.private_data.overlaps(base, size.max(PAGE)) {
            return Err("data mapping overlaps a private reservation".into());
        }
        self.next_alloc += size.max(PAGE);
        memory
            .map_zeroed(
                base,
                size.max(PAGE),
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .map_err(|error| format!("map nls: {error:?}"))?;
        if !bytes.is_empty() {
            memory
                .write(base, bytes)
                .map_err(|error| format!("{error:?}"))?;
        }
        Ok(base)
    }
}

fn section_image_info(bytes: &[u8], pe: &Pe64Image<'_>) -> [u8; 64] {
    let headers = pe.headers();
    let mut info = [0u8; 64];
    let transfer = headers.image_base + u64::from(headers.entry_rva);
    info[0..8].copy_from_slice(&transfer.to_le_bytes());
    info[0x10..0x18].copy_from_slice(&headers.stack_reserve.to_le_bytes());
    info[0x18..0x20].copy_from_slice(&headers.stack_commit.to_le_bytes());
    info[0x20..0x24].copy_from_slice(&u32::from(headers.subsystem).to_le_bytes());
    let opt = headers.nt_headers as usize + 24;
    let major_os = read_opt_u16(bytes, opt + 40);
    let minor_os = read_opt_u16(bytes, opt + 42);
    let major_sub = read_opt_u16(bytes, opt + 48);
    let minor_sub = read_opt_u16(bytes, opt + 50);
    let checksum = read_opt_u32(bytes, opt + 64);
    info[0x24..0x26].copy_from_slice(&minor_sub.to_le_bytes());
    info[0x26..0x28].copy_from_slice(&major_sub.to_le_bytes());
    info[0x28..0x2a].copy_from_slice(&major_os.to_le_bytes());
    info[0x2a..0x2c].copy_from_slice(&minor_os.to_le_bytes());
    info[0x2c..0x2e].copy_from_slice(&headers.characteristics.to_le_bytes());
    info[0x2e..0x30].copy_from_slice(&headers.dll_characteristics.to_le_bytes());
    info[0x30..0x32].copy_from_slice(&0x8664u16.to_le_bytes());
    info[0x32] = 1;
    info[0x38..0x3c].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    info[0x3c..0x40].copy_from_slice(&checksum.to_le_bytes());
    info
}

fn section_image_info_pe32(bytes: &[u8], pe: &adv_pe::Pe) -> [u8; 64] {
    let mut info = [0u8; 64];
    let transfer = u64::from(pe.image_base.wrapping_add(pe.entry_rva));
    info[0..8].copy_from_slice(&transfer.to_le_bytes());
    info[0x10..0x18].copy_from_slice(&u64::from(pe.stack_reserve).to_le_bytes());
    info[0x18..0x20].copy_from_slice(&u64::from(pe.stack_commit).to_le_bytes());
    info[0x20..0x24].copy_from_slice(&u32::from(pe.subsystem).to_le_bytes());
    let opt = pe.nt_headers as usize + 24;
    let major_os = read_opt_u16(bytes, opt + 40);
    let minor_os = read_opt_u16(bytes, opt + 42);
    let major_sub = read_opt_u16(bytes, opt + 48);
    let minor_sub = read_opt_u16(bytes, opt + 50);
    let checksum = read_opt_u32(bytes, opt + 64);
    info[0x24..0x26].copy_from_slice(&minor_sub.to_le_bytes());
    info[0x26..0x28].copy_from_slice(&major_sub.to_le_bytes());
    info[0x28..0x2a].copy_from_slice(&major_os.to_le_bytes());
    info[0x2a..0x2c].copy_from_slice(&minor_os.to_le_bytes());
    info[0x2c..0x2e].copy_from_slice(&pe.characteristics.to_le_bytes());
    info[0x2e..0x30].copy_from_slice(&pe.dll_characteristics.to_le_bytes());
    info[0x30..0x32].copy_from_slice(&0x014cu16.to_le_bytes());
    info[0x32] = 1;
    info[0x38..0x3c].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    info[0x3c..0x40].copy_from_slice(&checksum.to_le_bytes());
    info
}

fn read_opt_u16(bytes: &[u8], offset: usize) -> u16 {
    bytes
        .get(offset..offset + 2)
        .and_then(|slice| slice.try_into().ok())
        .map(u16::from_le_bytes)
        .unwrap_or(0)
}

fn read_opt_u32(bytes: &[u8], offset: usize) -> u32 {
    bytes
        .get(offset..offset + 4)
        .and_then(|slice| slice.try_into().ok())
        .map(u32::from_le_bytes)
        .unwrap_or(0)
}

pub fn map_pe_bytes(
    memory: &mut GuestAddressSpace,
    image: &Pe64Image<'_>,
    base: u64,
    _file: &[u8],
) -> Result<(), String> {
    for region in image.regions() {
        let address = base + u64::from(region.rva);
        let size = u64::from(region.virtual_size).div_ceil(PAGE) * PAGE;
        if size == 0 {
            continue;
        }
        if memory.page_permissions(address).is_none() {
            memory
                .map_zeroed(
                    address,
                    size,
                    Permissions {
                        read: true,
                        write: true,
                        execute: true,
                    },
                )
                .map_err(|error| format!("map PE: {error:?}"))?;
        }
        if !region.data.is_empty() {
            memory
                .write(address, region.data)
                .map_err(|error| format!("map PE: {error:?}"))?;
        }
    }
    Ok(())
}

fn syscall_args(memory: &GuestAddressSpace, state: &ScalarState) -> Result<[u64; 8], String> {
    let mut args = [0u64; 8];
    args[0] = state.regs[RCX];
    args[1] = state.regs[RDX];
    args[2] = state.regs[R8];
    args[3] = state.regs[R9];
    for (index, slot) in args.iter_mut().enumerate().skip(4) {
        *slot = read_u64(memory, state.regs[RSP] + 0x28 + (index as u64 - 4) * 8).unwrap_or(0);
    }
    Ok(args)
}

fn restore_context(
    memory: &GuestAddressSpace,
    state: &mut ScalarState,
    context: u64,
) -> Result<(), String> {
    let flags = read_u32(memory, context + 0x30)?;
    if flags == 0 || flags & 0x2 != 0 {
        state.regs[0] = read_u64(memory, context + 0x78)?;
        state.regs[RCX] = read_u64(memory, context + 0x80)?;
        state.regs[RDX] = read_u64(memory, context + 0x88)?;
        state.regs[3] = read_u64(memory, context + 0x90)?;
        state.regs[5] = read_u64(memory, context + 0xa0)?;
        state.regs[6] = read_u64(memory, context + 0xa8)?;
        state.regs[7] = read_u64(memory, context + 0xb0)?;
        for index in 0..8 {
            state.regs[8 + index] = read_u64(memory, context + 0xb8 + index as u64 * 8)?;
        }
    }
    if flags == 0 || flags & 0x1 != 0 {
        state.regs[RSP] = read_u64(memory, context + 0x98)?;
        state.rip = read_u64(memory, context + 0xf8)?;
        state.cs = read_u16(memory, context + 0x38)?;
        state.ss = read_u16(memory, context + 0x42)?;
        let eflags = read_u32(memory, context + 0x44)?;
        if eflags != 0 {
            state.rflags = u64::from(eflags) | 0x2;
        }
    }
    if flags == 0 || flags & 0x4 != 0 {
        state.ds = read_u16(memory, context + 0x3a)?;
        state.es = read_u16(memory, context + 0x3c)?;
        state.fs = read_u16(memory, context + 0x3e)?;
        state.gs = read_u16(memory, context + 0x40)?;
    }
    if flags & 0x8 != 0 {
        let mxcsr = read_u32(memory, context + 0x34)?;
        let flt_mxcsr = read_u32(memory, context + 0x118)?;
        let resolved = if mxcsr != 0 { mxcsr } else { flt_mxcsr };
        if resolved != 0 {
            state.mxcsr = resolved;
        }
        for (index, slot) in state.xmm.iter_mut().enumerate() {
            memory
                .read(context + 0x1a0 + index as u64 * 16, slot)
                .map_err(|error| format!("{error:?}"))?;
        }
    }
    Ok(())
}

fn server_call(
    memory: &mut GuestAddressSpace,
    request: u64,
    client: Option<&mut Client>,
) -> Result<u32, String> {
    let Some(client) = client else {
        return Ok(STATUS_NOT_IMPLEMENTED);
    };
    let mut fixed = [0u8; FIXED_SIZE];
    memory
        .read(request, &mut fixed)
        .map_err(|error| format!("{error:?}"))?;
    let count = read_u32(memory, request + 64)?;
    let reply_ptr = read_u64(memory, request + 72)?;
    let mut data = Vec::new();
    for index in 0..count.min(5) {
        let vector = request + 80 + u64::from(index) * 16;
        let pointer = read_u64(memory, vector)?;
        let size = read_u32(memory, vector + 8)? as usize;
        let mut bytes = vec![0; size];
        if size != 0 {
            memory
                .read(pointer, &mut bytes)
                .map_err(|error| format!("{error:?}"))?;
        }
        data.push(bytes);
    }
    let reply_size = u32::from_le_bytes(fixed[8..12].try_into().unwrap()) as usize;
    let mut reply = vec![0; reply_size];
    let parts: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    let size = client
        .call_raw(&mut fixed, &parts, &mut reply)
        .map_err(|error| error.to_string())?;
    memory
        .write(request, &fixed)
        .map_err(|error| format!("{error:?}"))?;
    if size != 0 && reply_ptr != 0 {
        memory
            .write(reply_ptr, &reply[..size])
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(u32::from_le_bytes(fixed[..4].try_into().unwrap()))
}

fn debug_write(memory: &GuestAddressSpace, args: u64) -> Result<u32, String> {
    let pointer = read_u64(memory, args)?;
    let length = read_u32(memory, args + 8)? as usize;
    let mut bytes = vec![0; length.min(4096)];
    if !bytes.is_empty() {
        let _ = memory.read(pointer, &mut bytes);
    }
    let line = String::from_utf8_lossy(&bytes);
    eprint!("{line}");
    Ok(bytes.len() as u32)
}

fn same_mapped_image(memory: &GuestAddressSpace, base: u64, pe: &Pe64Image<'_>) -> bool {
    let mut mz = [0u8; 2];
    if memory.read(base, &mut mz).is_err() || mz != *b"MZ" {
        return false;
    }
    let mut lfanew = [0u8; 4];
    if memory.read(base + 0x3c, &mut lfanew).is_err() {
        return false;
    }
    let nt = base + u64::from(u32::from_le_bytes(lfanew));
    let mut stamp = [0u8; 4];
    let mut size = [0u8; 4];
    if memory.read(nt + 8, &mut stamp).is_err() || memory.read(nt + 24 + 56, &mut size).is_err() {
        return false;
    }
    u32::from_le_bytes(stamp) == pe.headers().timestamp
        && u32::from_le_bytes(size) == pe.headers().size_of_image
}

fn win_protect(p: Permissions) -> u32 {
    match (p.read, p.write, p.execute) {
        (_, true, true) => 0x40,       // PAGE_EXECUTE_READWRITE
        (true, false, true) => 0x20,   // PAGE_EXECUTE_READ
        (false, false, true) => 0x10,  // PAGE_EXECUTE
        (_, true, false) => 0x04,      // PAGE_READWRITE
        (true, false, false) => 0x02,  // PAGE_READONLY
        (false, false, false) => 0x01, // PAGE_NOACCESS
    }
}

fn dll_stem(name: &str) -> String {
    let file = name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    for ext in [".dll", ".drv", ".so"] {
        if let Some(stem) = file.strip_suffix(ext) {
            return stem.to_string();
        }
    }
    file
}

fn object_attributes(
    memory: &GuestAddressSpace,
    attributes: u64,
) -> Result<(u32, u32, Vec<u8>), String> {
    if attributes == 0 {
        return Ok((0, 0x40, Vec::new()));
    }
    let parent = read_u64(memory, attributes + 8)? as u32;
    let name = read_u64(memory, attributes + 16)?;
    let flags = read_u32(memory, attributes + 24)?;
    Ok((parent, flags, unicode_string_bytes(memory, name)?))
}

fn unicode_string_bytes(memory: &GuestAddressSpace, string: u64) -> Result<Vec<u8>, String> {
    if string == 0 {
        return Ok(Vec::new());
    }
    let length = read_u16(memory, string)? as usize;
    let buffer = read_u64(memory, string + 8)?;
    let mut bytes = vec![0; length];
    if length != 0 {
        memory
            .read(buffer, &mut bytes)
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(bytes)
}

fn unicode_string(memory: &GuestAddressSpace, string: u64) -> Result<String, String> {
    if string == 0 {
        return Ok(String::new());
    }
    let length = read_u16(memory, string)? as usize;
    let buffer = read_u64(memory, string + 8)?;
    let mut bytes = vec![0; length];
    if length != 0 {
        memory
            .read(buffer, &mut bytes)
            .map_err(|error| format!("{error:?}"))?;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    Ok(String::from_utf16_lossy(&units))
}

fn fd_to_handle(memory: &mut GuestAddressSpace, args: u64) -> Result<u32, String> {
    let handle = read_u64(memory, args + 16).unwrap_or(0);
    if handle != 0 {
        write_u64(memory, handle, 0x20)?;
    }
    Ok(STATUS_SUCCESS)
}

fn handle_to_fd(memory: &mut GuestAddressSpace, args: u64) -> Result<u32, String> {
    let unix_fd = read_u64(memory, args + 16).unwrap_or(0);
    if unix_fd != 0 {
        write_u32(memory, unix_fd, 1)?;
    }
    Ok(STATUS_SUCCESS)
}

fn system_time(memory: &mut GuestAddressSpace, args: u64) -> Result<u32, String> {
    if args != 0 {
        write_u64(memory, args, windows_time())?;
    }
    Ok(STATUS_SUCCESS)
}

pub(super) fn windows_time() -> u64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 / 100)
        .unwrap_or(0);
    unix + 116_444_736_000_000_000
}

fn object_name(memory: &GuestAddressSpace, attributes: u64) -> Result<String, String> {
    if attributes == 0 {
        return Ok(String::new());
    }
    let name = read_u64(memory, attributes + 16)?;
    if name == 0 {
        return Ok(String::new());
    }
    let length = read_u16(memory, name)? as usize;
    let buffer = read_u64(memory, name + 8)?;
    let mut bytes = vec![0; length];
    memory
        .read(buffer, &mut bytes)
        .map_err(|error| format!("{error:?}"))?;
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    Ok(String::from_utf16_lossy(&units))
}

fn write_unicode(memory: &mut GuestAddressSpace, string: u64, text: &str) -> Result<(), String> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    memory
        .write(string + 16, &bytes)
        .map_err(|error| format!("{error:?}"))?;
    memory
        .write(
            string,
            &((bytes.len() as u16).saturating_sub(2)).to_le_bytes(),
        )
        .map_err(|error| format!("{error:?}"))?;
    memory
        .write(string + 2, &(bytes.len() as u16).to_le_bytes())
        .map_err(|error| format!("{error:?}"))?;
    write_u64(memory, string + 8, string + 16)
}

fn read_u16(memory: &GuestAddressSpace, address: u64) -> Result<u16, String> {
    let mut bytes = [0; 2];
    memory
        .read(address, &mut bytes)
        .map_err(|error| format!("{error:?}"))?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32(memory: &GuestAddressSpace, address: u64) -> Result<u32, String> {
    let mut bytes = [0; 4];
    memory
        .read(address, &mut bytes)
        .map_err(|error| format!("{error:?}"))?;
    Ok(u32::from_le_bytes(bytes))
}
fn read_u64(memory: &GuestAddressSpace, address: u64) -> Result<u64, String> {
    let mut bytes = [0; 8];
    memory
        .read(address, &mut bytes)
        .map_err(|error| format!("{error:?}"))?;
    Ok(u64::from_le_bytes(bytes))
}
fn write_u32(memory: &mut GuestAddressSpace, address: u64, value: u32) -> Result<(), String> {
    memory
        .write(address, &value.to_le_bytes())
        .map_err(|error| format!("{error:?}"))
}
fn write_u64(memory: &mut GuestAddressSpace, address: u64, value: u64) -> Result<(), String> {
    memory
        .write(address, &value.to_le_bytes())
        .map_err(|error| format!("{error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: EXEC-AMD64-66
    #[test]
    fn performance_counter_uses_wine_ticks_from_the_session_clock() {
        let mut nt = Nt::new(PathBuf::new(), PathBuf::new());
        let mut memory = GuestAddressSpace::new(1);
        memory
            .map_zeroed(
                PAGE,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let mut args = [PAGE, PAGE + 8, 0, 0, 0, 0, 0, 0];
        nt.started -= std::time::Duration::from_secs(2);
        let before = nt.started.elapsed().as_nanos() / 100;
        assert_eq!(
            nt.query_counter(&mut memory, &args).unwrap(),
            STATUS_SUCCESS
        );
        let after = nt.started.elapsed().as_nanos() / 100;
        let value = read_u64(&memory, PAGE).unwrap();
        assert!((before..=after).contains(&u128::from(value)));
        assert_eq!(read_u64(&memory, PAGE + 8).unwrap(), 10_000_000);
        args[1] = 2 * PAGE;
        assert_eq!(
            nt.query_counter(&mut memory, &args).unwrap(),
            STATUS_ACCESS_VIOLATION
        );
        assert_eq!(read_u64(&memory, PAGE).unwrap(), value);
        args[1] = 0;
        assert_eq!(
            nt.query_counter(&mut memory, &args).unwrap(),
            STATUS_SUCCESS
        );
        assert!(read_u64(&memory, PAGE).unwrap() >= value);
    }

    #[test]
    fn query_system_basic_information_uses_win64_offsets_and_checks_length() {
        let mut nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        let mut memory = GuestAddressSpace::new(4 * 1024 * 1024);
        let buf = 0x1000_0000u64;
        let ret_len = 0x1000_0100u64;
        memory
            .map_zeroed(
                buf,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();

        // Buffer too small returns STATUS_INFO_LENGTH_MISMATCH and reports 64.
        let status = nt
            .query_system(&mut memory, &[0, buf, 44, ret_len, 0, 0, 0, 0])
            .unwrap();
        assert_eq!(status, STATUS_INFO_LENGTH_MISMATCH);
        assert_eq!(read_u32(&memory, ret_len).unwrap(), 64);

        // Full 64-byte buffer populates Win64 SYSTEM_BASIC_INFORMATION offsets.
        let status = nt
            .query_system(&mut memory, &[0, buf, 64, ret_len, 0, 0, 0, 0])
            .unwrap();
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(read_u32(&memory, ret_len).unwrap(), 64);
        assert_eq!(read_u32(&memory, buf + 8).unwrap(), PAGE as u32);
        assert_eq!(read_u64(&memory, buf + 24).unwrap(), 0x10000);
        assert_eq!(read_u64(&memory, buf + 32).unwrap(), 0x10000);
        assert_eq!(read_u64(&memory, buf + 40).unwrap(), 0x7fff_fffe_ffff);
        assert_eq!(read_u64(&memory, buf + 48).unwrap(), 1);
        let mut procs = [0u8; 1];
        memory.read(buf + 56, &mut procs).unwrap();
        assert_eq!(procs[0], 1);

        // SystemCpuInformation (class 1, 12 bytes) reports AMD64 and 1 processor.
        let status = nt
            .query_system(&mut memory, &[1, buf, 8, ret_len, 0, 0, 0, 0])
            .unwrap();
        assert_eq!(status, STATUS_INFO_LENGTH_MISMATCH);
        assert_eq!(read_u32(&memory, ret_len).unwrap(), 12);

        let status = nt
            .query_system(&mut memory, &[1, buf, 12, ret_len, 0, 0, 0, 0])
            .unwrap();
        assert_eq!(status, STATUS_SUCCESS);
        let mut cpu = [0u8; 12];
        memory.read(buf, &mut cpu).unwrap();
        assert_eq!(u16::from_le_bytes([cpu[0], cpu[1]]), 9);
        assert_eq!(u16::from_le_bytes([cpu[6], cpu[7]]), 1);
    }

    #[test]
    fn query_token_reports_win64_user_sid_and_buffer_sizes() {
        let nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        let mut memory = GuestAddressSpace::new(4 * 1024 * 1024);
        let buf = 0x1000_0000u64;
        let ret_len = 0x1000_0100u64;
        memory
            .map_zeroed(
                buf,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();

        // Buffer too small reports 44 bytes (16-byte SID_AND_ATTRIBUTES + 28-byte SID).
        let status = nt
            .query_token(&mut memory, &[u64::MAX - 5, 1, buf, 16, ret_len, 0, 0, 0])
            .unwrap();
        assert_eq!(status, adv_nt::status::BUFFER_TOO_SMALL);
        assert_eq!(read_u32(&memory, ret_len).unwrap(), 44);

        // Full buffer writes PSID pointing to buf + 16 and SID S-1-5-21-0-0-0-1000.
        let status = nt
            .query_token(&mut memory, &[u64::MAX - 5, 1, buf, 64, ret_len, 0, 0, 0])
            .unwrap();
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(read_u32(&memory, ret_len).unwrap(), 44);
        assert_eq!(read_u64(&memory, buf).unwrap(), buf + 16);
        assert_eq!(read_u64(&memory, buf + 8).unwrap(), 0);
        let mut sid = [0u8; 28];
        memory.read(buf + 16, &mut sid).unwrap();
        assert_eq!(sid[0], 1); // revision
        assert_eq!(sid[1], 5); // sub-authority count
        assert_eq!(sid[7], 5); // SECURITY_NT_AUTHORITY
        assert_eq!(u32::from_le_bytes(sid[8..12].try_into().unwrap()), 21);
        assert_eq!(u32::from_le_bytes(sid[24..28].try_into().unwrap()), 1000);
    }

    #[test]
    fn ensure_reserved_page_commits_only_within_registered_reservation() {
        let mut nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        let mut memory = GuestAddressSpace::new(4 * 1024 * 1024);
        let base_ptr = 0x2000_0000u64;
        let size_ptr = 0x2000_0008u64;
        memory
            .map_zeroed(
                base_ptr,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();

        // Reserve a 3-page region at a fixed base (goes through the general vm_allocs path).
        let region_base = 0x1_06a8_a000u64;
        write_u64(&mut memory, base_ptr, region_base).unwrap();
        write_u64(&mut memory, size_ptr, 3 * PAGE).unwrap();
        let status = nt
            .allocate(
                &mut memory,
                &[
                    u64::MAX,
                    base_ptr,
                    0,
                    size_ptr,
                    u64::from(data_reservations::MEM_RESERVE),
                    0x04,
                    0,
                    0,
                ],
            )
            .unwrap();
        assert_eq!(status, STATUS_SUCCESS);
        assert!(memory.page_permissions(region_base + 2 * PAGE).is_none());

        // Overlapping pure reserve returns STATUS_CONFLICTING_ADDRESSES.
        write_u64(&mut memory, base_ptr, region_base).unwrap();
        write_u64(&mut memory, size_ptr, PAGE).unwrap();
        let status = nt
            .allocate(
                &mut memory,
                &[
                    u64::MAX,
                    base_ptr,
                    0,
                    size_ptr,
                    u64::from(data_reservations::MEM_RESERVE),
                    0x04,
                    0,
                    0,
                ],
            )
            .unwrap();
        assert_eq!(status, adv_nt::status::CONFLICTING_ADDRESSES);

        // ensure_reserved_page maps an uncommitted page inside the reservation once.
        assert!(nt.ensure_reserved_page(&mut memory, region_base + 2 * PAGE + 0x18));
        assert!(memory.page_permissions(region_base + 2 * PAGE).is_some());
        assert!(!nt.ensure_reserved_page(&mut memory, region_base + 2 * PAGE + 0x18));
        assert!(!nt.ensure_reserved_page(&mut memory, region_base + 3 * PAGE));
    }

    #[test]
    fn query_and_protect_virtual_memory_report_full_free_spans_and_previous_protect() {
        let mut nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        let mut memory = GuestAddressSpace::new(4 * 1024 * 1024);
        let scratch = 0x2000_0000u64;
        memory
            .map_zeroed(
                scratch,
                2 * PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();

        // Free query above mapped scratch returns the full contiguous MEM_FREE span.
        let mbi = scratch + 0x100;
        let query_addr = 0x3000_0000u64;
        assert_eq!(
            nt.query_virtual(&mut memory, &[u64::MAX, query_addr, 0, mbi, 48, 0, 0, 0])
                .unwrap(),
            STATUS_SUCCESS
        );
        assert_eq!(read_u64(&memory, mbi).unwrap(), query_addr);
        assert!(read_u64(&memory, mbi + 24).unwrap() > 16 * PAGE);
        assert_eq!(read_u32(&memory, mbi + 32).unwrap(), 0x10000); // MEM_FREE

        // NtProtectVirtualMemory updates permissions across pages and reports oldProtect.
        let base_ptr = scratch + 0x200;
        let size_ptr = scratch + 0x208;
        let old_ptr = scratch + 0x210;
        let target = scratch + PAGE;
        write_u64(&mut memory, base_ptr, target + 0x123).unwrap();
        write_u64(&mut memory, size_ptr, 0x200).unwrap();
        assert_eq!(
            nt.protect(
                &mut memory,
                &[u64::MAX, base_ptr, size_ptr, 0x40, old_ptr, 0, 0, 0]
            )
            .unwrap(),
            STATUS_SUCCESS
        );
        assert_eq!(read_u32(&memory, old_ptr).unwrap(), 0x04); // PAGE_READWRITE
        assert_eq!(
            nt.query_virtual(&mut memory, &[u64::MAX, target, 0, mbi, 48, 0, 0, 0])
                .unwrap(),
            STATUS_SUCCESS
        );
        assert_eq!(read_u32(&memory, mbi + 36).unwrap(), 0x40); // PAGE_EXECUTE_READWRITE
    }

    // spec: EXEC-AMD64-80
    #[test]
    fn read_write_virtual_memory_and_network_unixlib_guards() {
        let mut nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        let mut memory = GuestAddressSpace::new(4 * 1024 * 1024);
        let scratch = 0x2000_0000u64;
        memory
            .map_zeroed(
                scratch,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        memory.write(scratch + 0x100, b"hello-win64").unwrap();
        let written_ptr = scratch + 0x300;
        assert_eq!(
            nt.read_virtual(
                &mut memory,
                &[
                    u64::MAX,
                    scratch + 0x100,
                    scratch + 0x200,
                    11,
                    written_ptr,
                    0,
                    0,
                    0
                ]
            )
            .unwrap(),
            STATUS_SUCCESS
        );
        let mut out = [0u8; 11];
        memory.read(scratch + 0x200, &mut out).unwrap();
        assert_eq!(&out, b"hello-win64");
        assert_eq!(read_u64(&memory, written_ptr).unwrap(), 11);

        // Network/DNS unixlibs must not report STATUS_SUCCESS with uninitialized outputs.
        nt.note_unix("ws2_32.so", 0x7f00_1000);
        nt.note_unix("dnsapi.so", 0x7f00_2000);
        nt.note_unix("win32u.so", 0x7f00_3000);
        nt.note_unix("winecoreaudio.so", 0x7f00_4000);
        nt.note_unix("winevulkan.so", 0x7f00_5000);
        assert_eq!(
            nt.module_unix_call(0x7f00_1000, 0, 0),
            STATUS_NOT_IMPLEMENTED
        );
        assert_eq!(
            nt.module_unix_call(0x7f00_2000, 1, 0),
            STATUS_NOT_IMPLEMENTED
        );
        // Audio driver PE modules use `.drv` extensions and must map to their Unix stem.
        assert_eq!(dll_stem(r"C:\windows\system32\winepulse.drv"), "winepulse");
        assert_eq!(dll_stem("WINEALSA.DRV"), "winealsa");
        assert_eq!(dll_stem("winecoreaudio.so"), "winecoreaudio");
        assert_eq!(nt.module_unix_call(0x7f00_3000, 0, 0), STATUS_SUCCESS);
        // Documented process_attach / process_detach stubs stay successful.
        assert_eq!(nt.module_unix_call(0x7f00_4000, 0, 0), STATUS_SUCCESS);
        assert_eq!(nt.module_unix_call(0x7f00_4000, 1, 0), STATUS_SUCCESS);
        // Non-init entries on unserved unixlibs must not silently succeed.
        assert_eq!(
            nt.module_unix_call(0x7f00_4000, 3, 0),
            STATUS_NOT_IMPLEMENTED
        );
        assert_eq!(
            nt.module_unix_call(0x7f00_5000, 2, 0),
            STATUS_NOT_IMPLEMENTED
        );
        assert!(
            nt.missing
                .iter()
                .any(|m| m == "unixlib winecoreaudio call 3")
        );
        assert!(nt.missing.iter().any(|m| m == "unixlib winevulkan call 2"));
    }

    #[test]
    fn create_user_process_records_pe32_child_with_host_path_for_cross_arch_handoff() {
        let dir = std::env::temp_dir().join(format!(
            "hitode-win64-cross-arch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let prefix = dir.join("prefix");
        let game = dir.join("game");
        std::fs::create_dir_all(prefix.join("drive_c/windows/system32")).unwrap();
        std::fs::create_dir_all(&game).unwrap();
        let child_exe = game.join("child32.exe");
        let pe32 = adv_pe::write::DllWriter::new("child32.exe", 0x0040_0000)
            .finish()
            .unwrap();
        std::fs::write(&child_exe, &pe32).unwrap();

        let mut nt = Nt::new(prefix.clone(), prefix.join("drive_c/windows/system32"));
        nt.set_game_root(game.clone());
        let mut memory = GuestAddressSpace::new(4 * 1024 * 1024);
        let base = 0x2000_0000u64;
        memory
            .map_zeroed(
                base,
                PAGE * 4,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();

        let write_utf16 = |mem: &mut GuestAddressSpace, addr: u64, s: &str| -> u16 {
            let bytes: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
            mem.write(addr, &bytes).unwrap();
            mem.write(addr + bytes.len() as u64, &[0, 0]).unwrap();
            bytes.len() as u16
        };

        let proc_out = base + 0x10;
        let thread_out = base + 0x20;
        let img_str = base + 0x100;
        let img_len = write_utf16(&mut memory, img_str, r"\??\C:\child32.exe");
        let cmd_str = base + 0x200;
        let cmd_len = write_utf16(&mut memory, cmd_str, "\"C:\\child32.exe\" --from-win64");
        let params_ptr = base + 0x1000;
        memory.write(params_ptr + 8, &1u32.to_le_bytes()).unwrap(); // normalized
        // CommandLine UNICODE_STRING at params + 0x70
        memory
            .write(params_ptr + 0x70, &cmd_len.to_le_bytes())
            .unwrap();
        memory
            .write(params_ptr + 0x72, &(cmd_len + 2).to_le_bytes())
            .unwrap();
        memory
            .write(params_ptr + 0x78, &cmd_str.to_le_bytes())
            .unwrap();

        let info_out = base + 0x2000;
        let attr_list = base + 0x2100;
        // TotalLength = 8 + 2 * 32 = 72
        memory.write(attr_list, &72u64.to_le_bytes()).unwrap();
        // PS_ATTRIBUTE_IMAGE_NAME
        memory
            .write(attr_list + 8, &0x20005u64.to_le_bytes())
            .unwrap();
        memory
            .write(attr_list + 16, &u64::from(img_len).to_le_bytes())
            .unwrap();
        memory
            .write(attr_list + 24, &img_str.to_le_bytes())
            .unwrap();
        // PS_ATTRIBUTE_IMAGE_INFO
        memory
            .write(attr_list + 40, &0x00006u64.to_le_bytes())
            .unwrap();
        memory.write(attr_list + 48, &64u64.to_le_bytes()).unwrap();
        memory
            .write(attr_list + 56, &info_out.to_le_bytes())
            .unwrap();

        let mut state = ScalarState::new(0);
        let rsp = base + 0x3000;
        state.regs[RSP] = rsp;
        memory.write(rsp + 0x48, &params_ptr.to_le_bytes()).unwrap();
        memory.write(rsp + 0x58, &attr_list.to_le_bytes()).unwrap();

        let status = nt
            .create_user_process(
                &mut memory,
                &state,
                &[proc_out, thread_out, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        assert_eq!(status, STATUS_SUCCESS);
        let mut info = [0u8; 64];
        memory.read(info_out, &mut info).unwrap();
        assert_eq!(u16::from_le_bytes([info[0x30], info[0x31]]), 0x014c);

        let spawned = nt.take_spawned_process().expect("spawned PE32 child");
        assert_eq!(spawned.arch, crate::win64::GuestArch::I386);
        assert_eq!(
            spawned
                .host_path
                .as_deref()
                .and_then(|p| p.canonicalize().ok()),
            child_exe.canonicalize().ok()
        );
        assert_eq!(
            crate::win64::command_line_arguments(&spawned.command_line),
            "--from-win64"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
