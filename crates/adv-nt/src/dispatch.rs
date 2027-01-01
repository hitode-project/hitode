//! The two entries through which ntdll.dll leaves the guest.
//!
//! Wine's ntdll.dll calls into its Unix side, ntdll.so, through function
//! pointers that ntdll.so stores in it at startup: one for system calls and
//! one for Unix library calls. Here both are Hitode thunks, so a system call
//! is a single host call with no Unix side in between.

#[path = "arch/amd64/dispatch.rs"]
pub mod amd64;

use std::sync::LazyLock;
use std::time::Instant;

use adv_cpu::backend::Reg;
use adv_machine::{Conv, Env, HostFn, Outcome, Resolver, ServiceEnv, ServiceOutcome};

use crate::syscalls::SYSCALLS;
use crate::{
    atom, counters, debug, directory, exception, file, information, kuser, memory, nls, object,
    process, registry, section, server, sync, system, thread, token, unix, unixlib, win32k,
};

/// A system call, given its argument slots.
struct Syscall {
    win32: Win32Call,
    /// The body AMD64 callers run, unless `amd64` has one of its own.
    direct: Option<fn(&mut ServiceEnv<'_>, &[u64]) -> ServiceOutcome>,
}

#[derive(Clone, Copy)]
enum Win32Call {
    /// Takes i386 stack slots.
    Narrow(fn(&mut Env<'_>, &[u32]) -> Outcome),
    /// Is written over [`crate::host::Host`], whose slots hold any address.
    Wide(fn(&mut Env<'_>, &[u64]) -> Outcome),
}

/// A call only i386 processes make here.
const fn win32(call: fn(&mut Env<'_>, &[u32]) -> Outcome) -> Syscall {
    Syscall {
        win32: Win32Call::Narrow(call),
        direct: None,
    }
}

/// One body for both architectures.
macro_rules! shared {
    ($call:path) => {
        Syscall {
            win32: Win32Call::Wide(|env, args| $call(env, args)),
            direct: Some(|env, args| $call(env, args)),
        }
    };
}

/// An i386 body, and one for the classes whose layout AMD64 shares.
macro_rules! split {
    ($win32:path, $direct:path) => {
        Syscall {
            win32: Win32Call::Narrow($win32),
            direct: Some(|env, args| $direct(env, args)),
        }
    };
}

const IMPLEMENTED: &[(&str, Syscall)] = &[
    ("NtAcceptConnectPort", win32(sync::port_stub)),
    ("NtAccessCheck", win32(object::access_check)),
    (
        "NtAccessCheckAndAuditAlarm",
        win32(object::access_check_audit),
    ),
    (
        "NtAccessCheckByTypeAndAuditAlarm",
        win32(object::access_check_by_type_audit),
    ),
    ("NtAddAtom", shared!(atom::add)),
    ("NtAdjustGroupsToken", win32(token::adjust_groups)),
    ("NtAdjustPrivilegesToken", shared!(token::adjust_privileges)),
    (
        "NtAlertMultipleThreadByThreadId",
        shared!(sync::alert_multiple),
    ),
    ("NtAlertResumeThread", win32(thread::resume)),
    ("NtAlertThread", win32(thread::not_implemented)),
    ("NtAlertThreadByThreadId", shared!(sync::alert_thread)),
    (
        "NtAllocateLocallyUniqueId",
        shared!(token::allocate_locally_unique_id),
    ),
    ("NtAllocateReserveObject", win32(object::allocate_reserve)),
    ("NtAllocateUuids", win32(token::allocate_uuids)),
    ("NtAllocateVirtualMemory", win32(memory::allocate)),
    ("NtAllocateVirtualMemoryEx", win32(memory::allocate_ex)),
    ("NtApphelpCacheControl", win32(exception::syscall_stub)),
    ("NtAreMappedFilesTheSame", win32(section::are_same)),
    ("NtAssignProcessToJobObject", win32(sync::assign_job)),
    ("NtCallbackReturn", win32(win32k::callback_return)),
    ("NtCancelIoFile", shared!(file::cancel)),
    ("NtCancelIoFileEx", shared!(file::cancel_ex)),
    ("NtCancelSynchronousIoFile", shared!(file::cancel_sync)),
    ("NtCancelTimer", shared!(sync::cancel_timer)),
    ("NtClearEvent", shared!(sync::clear_event)),
    ("NtClose", shared!(object::close)),
    ("NtCloseObjectAuditAlarm", win32(object::close_audit)),
    ("NtCommitTransaction", win32(sync::commit_transaction)),
    ("NtCompareObjects", win32(object::compare)),
    ("NtCompareTokens", win32(token::compare)),
    ("NtCompleteConnectPort", win32(sync::port_stub)),
    ("NtConnectPort", win32(sync::port_stub)),
    ("NtContinue", win32(exception::resume)),
    ("NtContinueEx", win32(exception::resume_ex)),
    (
        "NtConvertBetweenAuxiliaryCounterAndPerformanceCounter",
        win32(sync::convert_counter),
    ),
    ("NtCreateDebugObject", win32(sync::create_debug)),
    ("NtCreateDirectoryObject", shared!(object::create_directory)),
    ("NtCreateEvent", shared!(sync::create_event)),
    ("NtCreateFile", shared!(file::create)),
    ("NtCreateIoCompletion", win32(sync::create_completion)),
    ("NtCreateJobObject", win32(sync::create_job)),
    ("NtCreateKey", shared!(registry::create)),
    ("NtCreateKeyTransacted", win32(registry::create_transacted)),
    ("NtCreateKeyedEvent", shared!(sync::create_keyed_event)),
    ("NtCreateLowBoxToken", win32(token::create_low_box)),
    ("NtCreateMailslotFile", shared!(file::create_mailslot)),
    ("NtCreateMutant", shared!(sync::create_mutant)),
    ("NtCreateNamedPipeFile", shared!(file::create_named_pipe)),
    ("NtCreatePagingFile", win32(memory::create_paging_file)),
    ("NtCreatePort", win32(sync::port_stub)),
    ("NtCreateProcessEx", win32(exception::syscall_stub)),
    ("NtCreateSection", shared!(section::create)),
    ("NtCreateSectionEx", win32(section::create_ex)),
    ("NtCreateSemaphore", shared!(sync::create_semaphore)),
    (
        "NtCreateSymbolicLinkObject",
        shared!(object::create_symlink),
    ),
    ("NtCreateThread", win32(thread::not_implemented)),
    ("NtCreateThreadEx", win32(thread::create)),
    ("NtCreateTimer", shared!(sync::create_timer)),
    ("NtCreateToken", win32(token::create)),
    ("NtCreateTransaction", win32(sync::create_transaction)),
    ("NtCreateUserProcess", win32(process::create_user_process)),
    ("NtDebugActiveProcess", win32(debug::attach)),
    ("NtDebugContinue", win32(debug::continue_event)),
    ("NtDelayExecution", shared!(sync::delay)),
    ("NtDeleteAtom", shared!(atom::delete)),
    ("NtDeleteFile", shared!(file::delete)),
    ("NtDeleteKey", shared!(registry::delete)),
    ("NtDeleteValueKey", shared!(registry::delete_value)),
    ("NtDeviceIoControlFile", shared!(file::device_control)),
    ("NtDisplayString", shared!(system::display_string)),
    ("NtDuplicateObject", shared!(object::duplicate)),
    ("NtDuplicateToken", win32(token::duplicate)),
    ("NtEnumerateKey", shared!(registry::enumerate)),
    ("NtEnumerateValueKey", shared!(registry::enumerate_value)),
    ("NtFilterToken", win32(token::filter)),
    ("NtFindAtom", shared!(atom::find)),
    ("NtFlushBuffersFile", shared!(file::flush)),
    ("NtFlushBuffersFileEx", shared!(file::flush_ex)),
    (
        "NtFlushInstructionCache",
        win32(memory::flush_instruction_cache),
    ),
    ("NtFlushKey", shared!(registry::flush)),
    (
        "NtFlushProcessWriteBuffers",
        shared!(memory::flush_write_buffers),
    ),
    ("NtFlushVirtualMemory", win32(memory::flush_virtual)),
    ("NtFreeVirtualMemory", win32(memory::free)),
    ("NtFsControlFile", shared!(file::control)),
    ("NtGetContextThread", win32(thread::get_context)),
    (
        "NtGetCurrentProcessorNumber",
        shared!(thread::processor_number),
    ),
    ("NtGetNextProcess", win32(information::next_process)),
    ("NtGetNextThread", shared!(information::next_thread)),
    ("NtGetNlsSectionPtr", win32(nls::section)),
    ("NtGetWriteWatch", win32(memory::get_write_watch)),
    (
        "NtImpersonateAnonymousToken",
        win32(token::impersonate_anonymous),
    ),
    ("NtImpersonateClientOfPort", win32(sync::port_stub)),
    ("NtInitializeNlsFiles", win32(nls::initialize)),
    (
        "NtInitiatePowerAction",
        win32(system::initiate_power_action),
    ),
    ("NtIsProcessInJob", win32(sync::process_in_job)),
    ("NtListenPort", win32(sync::port_stub)),
    ("NtLoadDriver", win32(system::load_driver)),
    ("NtLoadKey", win32(registry::load)),
    ("NtLoadKey2", win32(registry::load)),
    ("NtLoadKeyEx", win32(registry::load)),
    ("NtLockFile", shared!(file::lock)),
    ("NtLockVirtualMemory", win32(memory::lock_virtual)),
    ("NtMakePermanentObject", win32(object::make_permanent)),
    ("NtMakeTemporaryObject", win32(object::make_temporary)),
    (
        "NtMapUserPhysicalPagesScatter",
        win32(exception::syscall_stub),
    ),
    ("NtMapViewOfSection", win32(section::map_view)),
    ("NtMapViewOfSectionEx", win32(section::map_view_ex)),
    ("NtNotifyChangeDirectoryFile", shared!(file::notify_change)),
    ("NtNotifyChangeKey", shared!(registry::notify_change)),
    (
        "NtNotifyChangeMultipleKeys",
        shared!(registry::notify_change_multiple),
    ),
    ("NtOpenDirectoryObject", shared!(object::open_directory)),
    ("NtOpenEvent", shared!(sync::open_event)),
    ("NtOpenFile", shared!(file::open)),
    ("NtOpenIoCompletion", win32(sync::open_completion)),
    ("NtOpenJobObject", win32(sync::open_job)),
    ("NtOpenKey", shared!(registry::open)),
    ("NtOpenKeyEx", shared!(registry::open_ex)),
    ("NtOpenKeyTransacted", shared!(registry::open)),
    ("NtOpenKeyTransactedEx", shared!(registry::open_ex)),
    ("NtOpenKeyedEvent", shared!(sync::open_keyed_event)),
    ("NtOpenMutant", shared!(sync::open_mutant)),
    ("NtOpenProcess", shared!(information::open_process)),
    ("NtOpenProcessToken", shared!(token::open_process)),
    ("NtOpenProcessTokenEx", shared!(token::open_process_ex)),
    ("NtOpenSection", shared!(section::open)),
    ("NtOpenSemaphore", shared!(sync::open_semaphore)),
    ("NtOpenSymbolicLinkObject", shared!(object::open_symlink)),
    ("NtOpenThread", shared!(information::open_thread)),
    ("NtOpenThreadToken", shared!(token::open_thread)),
    ("NtOpenThreadTokenEx", shared!(token::open_thread_ex)),
    ("NtOpenTimer", shared!(sync::open_timer)),
    ("NtPowerInformation", shared!(system::power_information)),
    ("NtPrivilegeCheck", win32(token::privilege_check)),
    ("NtProtectVirtualMemory", win32(memory::protect)),
    ("NtPulseEvent", shared!(sync::pulse_event)),
    ("NtQueryAttributesFile", shared!(file::query_attributes)),
    ("NtQueryDefaultLocale", shared!(nls::default_locale)),
    (
        "NtQueryDefaultUILanguage",
        shared!(nls::default_ui_language),
    ),
    ("NtQueryDirectoryFile", shared!(directory::query)),
    ("NtQueryDirectoryObject", win32(object::query_directory)),
    ("NtQueryEaFile", shared!(file::query_ea)),
    ("NtQueryEvent", shared!(sync::query_event)),
    (
        "NtQueryFullAttributesFile",
        shared!(file::query_full_attributes),
    ),
    ("NtQueryInformationAtom", shared!(atom::query)),
    ("NtQueryInformationFile", shared!(file::query)),
    ("NtQueryInformationJobObject", win32(sync::query_job)),
    (
        "NtQueryInformationProcess",
        split!(information::query_process, information::query_process_plain),
    ),
    (
        "NtQueryInformationThread",
        split!(information::query_thread, information::query_thread_plain),
    ),
    (
        "NtQueryInformationToken",
        split!(token::query, token::query_plain),
    ),
    (
        "NtQueryInstallUILanguage",
        shared!(nls::install_ui_language),
    ),
    ("NtQueryIoCompletion", win32(sync::query_completion)),
    ("NtQueryKey", shared!(registry::query)),
    ("NtQueryLicenseValue", win32(registry::query_license)),
    ("NtQueryMultipleValueKey", win32(registry::stub_success)),
    ("NtQueryMutant", shared!(sync::query_mutant)),
    ("NtQueryObject", shared!(object::query)),
    (
        "NtQueryPerformanceCounter",
        win32(system::query_performance_counter),
    ),
    ("NtQuerySection", win32(section::query)),
    ("NtQuerySecurityObject", win32(object::query_security)),
    ("NtQuerySemaphore", shared!(sync::query_semaphore)),
    ("NtQuerySymbolicLinkObject", shared!(object::query_symlink)),
    (
        "NtQuerySystemEnvironmentValue",
        win32(system::query_environment),
    ),
    (
        "NtQuerySystemEnvironmentValueEx",
        win32(system::query_environment_ex),
    ),
    ("NtQuerySystemInformation", shared!(system::query)),
    ("NtQuerySystemInformationEx", win32(system::query_ex)),
    ("NtQuerySystemTime", win32(system::query_time)),
    ("NtQueryTimer", shared!(sync::query_timer)),
    (
        "NtQueryTimerResolution",
        shared!(system::query_timer_resolution),
    ),
    ("NtQueryValueKey", shared!(registry::query_value)),
    ("NtQueryVirtualMemory", win32(memory::query)),
    ("NtQueryVolumeInformationFile", shared!(file::query_volume)),
    ("NtQueueApcThread", win32(sync::queue_apc)),
    ("NtQueueApcThreadEx", win32(sync::queue_apc_ex)),
    ("NtQueueApcThreadEx2", win32(sync::queue_apc_ex2)),
    ("NtRaiseException", win32(exception::raise)),
    ("NtRaiseHardError", shared!(system::raise_hard_error)),
    ("NtReadFile", shared!(file::read)),
    ("NtReadFileScatter", shared!(file::read_scatter)),
    ("NtReadRequestData", win32(sync::port_stub)),
    ("NtReadVirtualMemory", win32(memory::read_virtual)),
    (
        "NtRegisterThreadTerminatePort",
        win32(thread::not_implemented),
    ),
    ("NtReleaseKeyedEvent", shared!(sync::release_keyed_event)),
    ("NtReleaseMutant", shared!(sync::release_mutant)),
    ("NtReleaseSemaphore", shared!(sync::release_semaphore)),
    ("NtRemoveIoCompletion", win32(sync::remove_completion)),
    ("NtRemoveIoCompletionEx", win32(sync::remove_completion_ex)),
    ("NtRemoveProcessDebug", win32(debug::detach)),
    ("NtRenameKey", win32(registry::rename)),
    ("NtReplaceKey", win32(registry::stub_success)),
    ("NtReplyPort", win32(sync::port_stub)),
    ("NtReplyWaitReceivePort", win32(sync::port_stub)),
    ("NtReplyWaitReceivePortEx", win32(sync::port_stub)),
    ("NtRequestWaitReplyPort", win32(sync::port_stub)),
    ("NtResetEvent", shared!(sync::reset_event)),
    ("NtResetWriteWatch", win32(memory::reset_write_watch)),
    ("NtRestoreKey", win32(registry::stub_success)),
    ("NtResumeProcess", win32(process::resume)),
    ("NtResumeThread", win32(thread::resume)),
    ("NtRollbackTransaction", win32(sync::rollback_transaction)),
    ("NtSaveKey", win32(registry::save)),
    ("NtSecureConnectPort", win32(sync::port_stub)),
    ("NtSetContextThread", win32(thread::set_context)),
    ("NtSetDebugFilterState", win32(debug::set_filter)),
    ("NtSetDefaultLocale", win32(nls::set_default_locale)),
    ("NtSetDefaultUILanguage", win32(nls::set_ui_language)),
    ("NtSetEaFile", shared!(file::set_ea)),
    ("NtSetEvent", shared!(sync::set_event)),
    ("NtSetEventBoostPriority", win32(sync::boost_event)),
    ("NtSetInformationDebugObject", win32(sync::set_debug_object)),
    ("NtSetInformationFile", shared!(file::set)),
    ("NtSetInformationJobObject", win32(sync::set_job)),
    ("NtSetInformationKey", win32(registry::stub_success)),
    ("NtSetInformationObject", shared!(object::set)),
    (
        "NtSetInformationProcess",
        split!(information::set_process, information::set_process_plain),
    ),
    (
        "NtSetInformationThread",
        split!(information::set_thread, information::set_thread_plain),
    ),
    ("NtSetInformationToken", win32(token::set)),
    (
        "NtSetInformationVirtualMemory",
        win32(memory::set_information),
    ),
    ("NtSetIntervalProfile", win32(sync::set_interval_profile)),
    ("NtSetIoCompletion", win32(sync::set_completion)),
    ("NtSetIoCompletionEx", win32(sync::set_completion_ex)),
    ("NtSetLdtEntries", win32(memory::set_ldt_entries)),
    ("NtSetSecurityObject", win32(object::set_security)),
    ("NtSetSystemInformation", win32(system::set)),
    ("NtSetSystemTime", win32(system::set_time)),
    (
        "NtSetThreadExecutionState",
        shared!(system::set_execution_state),
    ),
    ("NtSetTimer", shared!(sync::set_timer)),
    (
        "NtSetTimerResolution",
        shared!(system::set_timer_resolution),
    ),
    ("NtSetValueKey", shared!(registry::set_value)),
    ("NtSetVolumeInformationFile", shared!(file::set_volume)),
    ("NtShutdownSystem", win32(system::shutdown)),
    (
        "NtSignalAndWaitForSingleObject",
        shared!(sync::signal_and_wait),
    ),
    ("NtSuspendProcess", win32(process::suspend)),
    ("NtSuspendThread", win32(thread::suspend)),
    ("NtSystemDebugControl", win32(system::debug_control)),
    ("NtTerminateJobObject", win32(sync::terminate_job)),
    ("NtTerminateProcess", win32(process::terminate)),
    ("NtTerminateThread", win32(thread::terminate)),
    ("NtTestAlert", shared!(sync::test_alert)),
    ("NtTraceControl", win32(debug::trace_control)),
    ("NtTraceEvent", win32(exception::syscall_stub)),
    ("NtUnloadDriver", win32(system::unload_driver)),
    ("NtUnloadKey", win32(registry::unload)),
    ("NtUnlockFile", shared!(file::unlock)),
    ("NtUnlockVirtualMemory", win32(memory::unlock_virtual)),
    ("NtUnmapViewOfSection", win32(section::unmap_view)),
    ("NtUnmapViewOfSectionEx", win32(section::unmap_view_ex)),
    ("NtWaitForAlertByThreadId", shared!(sync::wait_alert)),
    ("NtWaitForDebugEvent", win32(sync::wait_debug_event)),
    ("NtWaitForKeyedEvent", shared!(sync::wait_keyed_event)),
    ("NtWaitForMultipleObjects", shared!(sync::wait_multiple)),
    ("NtWaitForMultipleObjects32", win32(exception::syscall_stub)),
    ("NtWaitForSingleObject", shared!(sync::wait_single)),
    ("NtWorkerFactoryWorkerReady", win32(exception::syscall_stub)),
    ("NtWow64AllocateVirtualMemory64", win32(memory::allocate64)),
    (
        "NtWow64GetNativeSystemInformation",
        win32(system::query_native),
    ),
    (
        "NtWow64IsProcessorFeaturePresent",
        win32(kuser::is_processor_feature_present),
    ),
    (
        "NtWow64QueryInformationProcess64",
        win32(information::query_process64),
    ),
    ("NtWow64ReadVirtualMemory64", win32(memory::read_virtual64)),
    (
        "NtWow64WriteVirtualMemory64",
        win32(memory::write_virtual64),
    ),
    ("NtWriteFile", shared!(file::write)),
    ("NtWriteFileGather", shared!(file::write_gather)),
    ("NtWriteRequestData", win32(sync::port_stub)),
    ("NtWriteVirtualMemory", win32(memory::write_virtual)),
    ("NtYieldExecution", shared!(sync::yield_execution)),
];

/// The implementation of each system call, by number.
static TABLE: LazyLock<[Option<&Syscall>; SYSCALLS.len()]> = LazyLock::new(|| {
    let mut table = [None; SYSCALLS.len()];
    for (name, call) in IMPLEMENTED {
        let number = SYSCALLS
            .iter()
            .position(|(known, _)| known == name)
            .unwrap_or_else(|| panic!("{name} is not a system call"));
        table[number] = Some(call);
    }
    table
});

/// The first number of the win32k table, which `win32u.so` registers.
const WIN32K_FIRST: usize = 0x1000;

/// No system call takes more arguments.
const MAX_ARGUMENTS: usize = 16;

/// The module the dispatchers are registered under; it stands in for
/// ntdll.so.
pub const MODULE: &str = "ntdll.so";
pub const SYSCALL: &str = "__wine_syscall_dispatcher";
pub const UNIX_CALL: &str = "__wine_unix_call_dispatcher";
/// ntdll.dll's own `__wine_unixlib_handle`, which serves its calls into
/// ntdll.so; no Unix library's table sits at this address.
pub const NTDLL_UNIXLIB: u32 = 1;

/// The host functions of the NT platform.
pub struct Platform;

impl Resolver for Platform {
    fn host_fn(&self, module: &str, name: &str) -> Option<HostFn> {
        if module == crate::native::MODULE {
            return crate::native::host_fn(name);
        }
        if module != MODULE {
            return None;
        }
        let (conv, handler, data): (_, fn(&mut Env<'_>) -> Outcome, u64) = match name {
            // The system call stub pops its own arguments.
            SYSCALL => (Conv::Cdecl { argc: 0 }, syscall, 0),
            directory::FIND_QUERY => (Conv::Stdcall { argc: 11 }, directory::find_query, 0),
            // (handle: u64, code: u32, params: *mut c_void)
            UNIX_CALL => (Conv::Stdcall { argc: 4 }, unix_call, 0),
            _ => {
                let number = SYSCALLS.iter().position(|&(syscall, _)| syscall == name)?;
                (
                    Conv::Cdecl {
                        argc: (SYSCALLS[number].1 / 4) as u8,
                    },
                    unix_syscall,
                    number as u64,
                )
            }
        };
        Some(HostFn {
            leaf: None,
            conv,
            handler,
            data,
            trace: false,
            guest: None,
        })
    }

    fn provides(&self, module: &str) -> bool {
        module == MODULE || module == crate::native::MODULE
    }
}

/// Entered from a stub in ntdll.dll with the system call number in EAX, the
/// stub's return address at `[esp]` and its caller's frame above it, so
/// argument `i` is `env.arg(i + 1)`.
fn syscall(env: &mut Env<'_>) -> Outcome {
    let since = (env.sys.diagnostics() != 0).then(Instant::now);
    let number = env.cpu.reg(Reg::Eax) as usize;
    let outcome = dispatch_syscall(env, number, 1);
    counters::syscall(env, number as u32, since);
    outcome
}

/// Entered directly from a Wine Unix library's cdecl import of an `ntdll.so`
/// system call, with the system call number stored in the thunk's `data` and
/// argument `i` at `env.arg(i)`.
fn unix_syscall(env: &mut Env<'_>) -> Outcome {
    let since = (env.sys.diagnostics() != 0).then(Instant::now);
    let number = env.sys.thunks.get(env.thunk).f.data as usize;
    let outcome = dispatch_syscall(env, number, 0);
    counters::syscall(env, number as u32, since);
    outcome
}

fn extract_numeric_code(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    for (needle, prefix) in [
        ("class ", "class:"),
        ("level ", "level:"),
        ("type ", "type:"),
        ("code ", "code:"),
        ("os error ", "errno:"),
    ] {
        if let Some((_, tail)) = lower.split_once(needle) {
            let token: String = tail
                .chars()
                .take_while(|c| c.is_ascii_hexdigit() || *c == 'x')
                .collect();
            if !token.is_empty() && token.len() <= 16 {
                return Some(format!("{prefix}{token}"));
            }
        }
    }
    None
}

fn note_unsupported(
    env: &mut Env<'_>,
    subsystem: &'static str,
    op: String,
    code: Option<String>,
    outcome: &Outcome,
) {
    if let Outcome::Fail(message) = outcome
        && env.ext.try_get::<crate::exception::Record>().is_none()
    {
        env.ext.insert(crate::exception::LastUnsupported {
            subsystem,
            op,
            code: code.or_else(|| extract_numeric_code(message)),
        });
    }
}

fn dispatch_syscall(env: &mut Env<'_>, number: usize, arg_offset: u32) -> Outcome {
    if number >= WIN32K_FIRST {
        kuser::refresh(env);
        server::set_time(env);
        let outcome = win32k::call(env, number as u32);
        note_unsupported(
            env,
            "win32k_syscall",
            format!("win32k_{number:#x}"),
            None,
            &outcome,
        );
        return outcome;
    }
    let Some(&(name, bytes)) = SYSCALLS.get(number) else {
        let outcome = Outcome::Fail(format!("unknown system call {number:#x}"));
        note_unsupported(
            env,
            "nt_syscall",
            format!("syscall_{number:#x}"),
            Some("unknown_syscall".into()),
            &outcome,
        );
        return outcome;
    };
    let Some(call) = TABLE[number] else {
        let outcome = Outcome::Fail(format!("system call {name} is not implemented"));
        note_unsupported(
            env,
            "nt_syscall",
            name.to_owned(),
            Some("not_implemented".into()),
            &outcome,
        );
        return outcome;
    };
    crate::file::invalidate_syscall(name);
    kuser::refresh(env);
    server::set_time(env);
    let mut args = [0; MAX_ARGUMENTS];
    let args = &mut args[..bytes as usize / 4];
    for (index, arg) in args.iter_mut().enumerate() {
        *arg = env.arg(index as u32 + arg_offset);
    }
    let outcome = match call.win32 {
        Win32Call::Narrow(call) => call(env, args),
        Win32Call::Wide(call) => {
            let mut wide = [0; MAX_ARGUMENTS];
            for (slot, &arg) in wide.iter_mut().zip(&*args) {
                *slot = arg.into();
            }
            call(env, &wide[..args.len()])
        }
    };
    let outcome = server::boundary(env, outcome);
    note_unsupported(env, "nt_syscall", name.to_owned(), None, &outcome);
    outcome
}

fn unix_call(env: &mut Env<'_>) -> Outcome {
    let since = (env.sys.diagnostics() != 0).then(Instant::now);
    let (handle, high, code, args) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3));
    let outcome = match (handle, high) {
        (NTDLL_UNIXLIB, 0) => unix::call(env, code, args),
        // Any other handle is a Unix library's table, which only i386
        // addresses fill.
        (funcs, 0) => unixlib::call(env, funcs, code, args),
        _ => Outcome::Return(crate::status::INVALID_HANDLE),
    };
    counters::unix(env, handle, code, since);
    let outcome = server::boundary(env, outcome);
    if matches!(outcome, Outcome::Fail(_)) {
        let lib = if handle == NTDLL_UNIXLIB {
            "ntdll.so".to_owned()
        } else {
            env.ext
                .try_get::<crate::unixlib::Names>()
                .and_then(|names| names.0.get(&handle).cloned())
                .unwrap_or_else(|| "unixlib".to_owned())
        };
        note_unsupported(
            env,
            "unix_call",
            format!("{lib}:{code}"),
            Some(format!("code:{code}")),
            &outcome,
        );
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-UNIX-2
    #[test]
    fn ntdll_so_syscalls_bind_directly_as_cdecl_host_functions() {
        let open_ex = Platform
            .host_fn(MODULE, "NtOpenKeyEx")
            .expect("NtOpenKeyEx should bind directly on ntdll.so");
        let expected_number = SYSCALLS
            .iter()
            .position(|&(name, _)| name == "NtOpenKeyEx")
            .unwrap();
        assert_eq!(open_ex.conv, Conv::Cdecl { argc: 4 });
        assert_eq!(open_ex.data, expected_number as u64);

        let enum_key = Platform
            .host_fn(MODULE, "NtEnumerateKey")
            .expect("NtEnumerateKey should bind directly on ntdll.so");
        assert_eq!(enum_key.conv, Conv::Cdecl { argc: 6 });

        assert!(Platform.host_fn(MODULE, "RtlInitUnicodeString").is_none());
        assert!(Platform.host_fn("other.so", "NtOpenKeyEx").is_none());
    }
}
