//! The Win64 syscall boundary. Wine's generated table counts i386 argument
//! bytes. The common services take the same number of slots on AMD64.
//! SYSCALL has replaced RCX with the return PC, leaving argument zero in R10.
mod caller;
mod creation;
pub use caller::NtCtx;
use caller::settle;
pub mod file;
mod info;
pub(crate) mod section;
pub mod thread;
pub(crate) mod views;
pub use views::{FlushScope, Writeback};
mod virtual_memory;
pub mod win32k;

use crate::{
    information::resolve_process,
    process::amd64::{Process64, Thread64},
    protocol::TerminateProcessRequest,
    server,
    status::{self, ACCESS_VIOLATION, Error, Status},
    syscalls::SYSCALLS,
};
use adv_cpu::{GuestVa, amd64::Access};
use adv_machine::{
    ServiceContinuation, ServiceOutcome,
    amd64::{Machine64, SparseMemory, Vm64},
};

pub enum Action {
    Image {
        base: GuestVa,
        path: std::path::PathBuf,
        bytes: Vec<u8>,
    },
    UnixLibrary {
        base: GuestVa,
        image: std::path::PathBuf,
        output: u64,
    },
    Win32k {
        entry: GuestVa,
        count: usize,
    },
    CallbackReturn {
        ptr: u64,
        len: u32,
        status: u32,
    },
    Desktop,
    Resume,
    Tls {
        zero: bool,
        address: u64,
        len: u32,
    },
    Wait(adv_machine::Wait, ServiceContinuation, bool),
    SpawnThread(Box<thread::Spawn>),
    File(Box<file::Request>),
    Suspend(u32),
    ResumeThread(u32),
    ExitThread(u32, u32),
    ExitOthers,
    Context {
        target: u32,
        set: bool,
        address: GuestVa,
    },
    Raise {
        record: u64,
        context: u64,
    },
    Terminate(u32),
}

type Args = [u64; super::MAX_ARGUMENTS];

fn arguments(machine: &Machine64, count: usize) -> Result<Args, Status> {
    let mut args = [0; super::MAX_ARGUMENTS];
    args[0] = machine.state.regs[10];
    for (i, slot) in args[..count].iter_mut().enumerate().skip(1) {
        *slot = machine.argument(i).map_err(|_| ACCESS_VIOLATION)?;
    }
    Ok(args)
}

fn read<const N: usize>(mem: &SparseMemory, ptr: u64) -> Result<[u8; N], Status> {
    let mut bytes = [0; N];
    mem.read(ptr, &mut bytes).map_err(|_| ACCESS_VIOLATION)?;
    Ok(bytes)
}

fn word(mem: &SparseMemory, ptr: u64) -> Result<u32, Status> {
    Ok(u32::from_le_bytes(read(mem, ptr)?))
}

fn wide(mem: &SparseMemory, ptr: u64) -> Result<u64, Status> {
    Ok(u64::from_le_bytes(read(mem, ptr)?))
}

fn write(mem: &mut SparseMemory, ptr: u64, bytes: &[u8]) -> Result<(), Status> {
    mem.write(ptr, bytes).map_err(|_| ACCESS_VIOLATION)
}

fn output(mem: &SparseMemory, ptr: u64, len: usize) -> Result<(), Status> {
    mem.check(ptr, len, Access::Write)
        .map_err(|_| ACCESS_VIOLATION)
}

const QPC: u32 = {
    let mut i = 0;
    while !matches!(SYSCALLS[i].0.as_bytes(), b"NtQueryPerformanceCounter") {
        i += 1;
    }
    i as u32
};

/// Complete the single-output QPC syscall without entering the server or
/// constructing a continuation. The caller records the clock observation.
/// A decline leaves both memory and clock untouched for the ordinary call.
#[inline]
pub fn try_counter(
    machine: &mut Machine64,
    process: &Process64,
    number: u32,
    clock: &adv_machine::Clock,
    context: u32,
) -> bool {
    if number != QPC {
        return false;
    }
    let counter = machine.state.regs[10];
    if machine.state.regs[2] != 0
        || counter & 3 != 0
        || clock.is_virtual()
        || process.tracks_store(counter, 8)
    {
        return false;
    }
    let Some(out) = machine.vm.memory.writable_bytes(counter, 8) else {
        return false;
    };
    // SAFETY: the execution owner holds the clock for the entire read.
    let Some(us) =
        (unsafe { adv_machine::Clock::body_poll(clock.body_pointer(), clock.epoch_us, context) })
    else {
        return false;
    };
    let ticks = us * (crate::system::TICKS_PER_SECOND / 1_000_000);
    out.copy_from_slice(&ticks.to_le_bytes());
    machine.state.regs[0] = 0;
    true
}

// spec: PROC-CLOCK-3, NAT-BODY-2
#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
#[test]
fn counter_reentry_leaves_the_waiting_read_to_dispatch() {
    use adv_machine::{Clock, Ext, Services, Wait, clock::POLL_STREAK};
    let (mut m, mut process, mut thread) = crate::process::amd64::tests::syscall_fixture(1);
    let at = m.state.regs[4];
    m.state.regs[10] = at;
    let clock = Clock::virtual_time();
    let before = clock.now_us();
    assert!(!try_counter(&mut m, &process, QPC, &clock, 0));
    assert_eq!(clock.now_us(), before);

    let mut clock = Clock::real();
    clock.pause();
    for _ in 1..POLL_STREAK {
        assert!(try_counter(&mut m, &process, QPC, &clock, 0));
    }
    assert_eq!(wide(&m.vm.memory, at).unwrap(), clock.qpc());
    write(&mut m.vm.memory, at, &[0; 8]).unwrap();
    m.state.regs[0] = QPC.into();
    assert!(!try_counter(&mut m, &process, QPC, &clock, 0));
    assert_eq!(m.state.regs[0], u64::from(QPC));
    let mut env = NtCtx {
        context: 0,
        services: &mut Services::new(clock),
        ext: &mut Ext::default(),
    };
    assert!(matches!(
        syscall(&mut m, &mut process, &mut thread, QPC, &mut env),
        Ok(Action::Wait(Wait::ClockPoll(_), _, _))
    ));
    assert_eq!(wide(&m.vm.memory, at).unwrap(), 0);
}

/// Operations which consume or destroy a file-backed view require preceding
/// shared stores to be visible first.
pub fn observes_views(number: u32) -> bool {
    SYSCALLS.get(number as usize).is_some_and(|&(name, _)| {
        matches!(
            name,
            "NtReadFile"
                | "NtWriteFile"
                | "NtQueryInformationFile"
                | "NtSetInformationFile"
                | "NtCreateSection"
                | "NtFlushBuffersFile"
                | "NtMapViewOfSection"
                | "NtMapViewOfSectionEx"
                | "NtFlushVirtualMemory"
                | "NtUnmapViewOfSection"
                | "NtTerminateProcess"
                | "NtTerminateThread"
                | "NtProtectVirtualMemory"
                | "NtRaiseException"
        )
    })
}

/// Runs the body both architectures share, straight on the process's memory.
fn shared(
    env: &mut NtCtx<'_>,
    process: &mut Process64,
    vm: &mut Vm64,
    number: usize,
    args: &[u64],
) -> Result<ServiceOutcome, Error> {
    let call = super::TABLE[number].ok_or(status::NOT_IMPLEMENTED)?;
    let name = SYSCALLS[number].0;
    let body = call
        .direct
        .ok_or_else(|| Error::Unsupported(format!("unsupported AMD64 syscall {name}")))?;
    let io = status_block(name).map(|index| args[index]);
    if let Some(io) = io {
        // The server may finish the request before anything is written here.
        vm.memory
            .check(io, 16, Access::Write)
            .map_err(|_| status::ACCESS_VIOLATION)?;
    }
    let outcome = env.run(process, vm, |env| body(env, args));
    // A directory notification notes its own request, whose status block
    // other requests may share.
    if let Some(io) = io
        && name != "NtNotifyChangeDirectoryFile"
        && matches!(
            outcome,
            ServiceOutcome::Block { .. } | ServiceOutcome::Return(status::PENDING)
        )
    {
        crate::file::note_pending(env, io);
    }
    Ok(outcome)
}

/// The argument of a file call that points to its IO_STATUS_BLOCK.
fn status_block(name: &str) -> Option<usize> {
    Some(match name {
        "NtFlushBuffersFile"
        | "NtCancelIoFile"
        | "NtUnlockFile"
        | "NtQueryEaFile"
        | "NtQueryInformationFile"
        | "NtQueryVolumeInformationFile"
        | "NtSetInformationFile" => 1,
        "NtCancelIoFileEx" | "NtCancelSynchronousIoFile" => 2,
        "NtCreateFile" | "NtCreateNamedPipeFile" | "NtCreateMailslotFile" | "NtOpenFile" => 3,
        "NtReadFile"
        | "NtReadFileScatter"
        | "NtWriteFile"
        | "NtWriteFileGather"
        | "NtQueryDirectoryFile"
        | "NtDeviceIoControlFile"
        | "NtFsControlFile"
        | "NtFlushBuffersFileEx"
        | "NtNotifyChangeDirectoryFile"
        | "NtLockFile" => 4,
        _ => return None,
    })
}

pub fn syscall(
    machine: &mut Machine64,
    process: &mut Process64,
    thread: &mut Thread64,
    number: u32,
    env: &mut NtCtx<'_>,
) -> Result<Action, String> {
    if number >= 0x1000 {
        return win32k::syscall(process, machine, env, number);
    }
    let number = number as usize;
    let Some(&(name, bytes)) = SYSCALLS
        .get(number)
        .filter(|(name, _)| !name.starts_with("NtWow64"))
    else {
        return Err(format!("unknown AMD64 syscall {number:#x}"));
    };
    let count = bytes as usize / 4;
    server::set_time(env);
    crate::file::invalidate_syscall(name);
    let result = (|| {
        let a = arguments(machine, count)?;
        if matches!(name, "NtReadFile" | "NtWriteFile" | "NtFlushBuffersFile")
            && let Some(action) = file::prepare(env, machine, process, name, &a)?
        {
            return Ok(action);
        }
        match name {
            "NtContinue" | "NtContinueEx" => {
                let test = if name == "NtContinueEx" && a[1] > 255 {
                    word(&machine.vm.memory, a[1].wrapping_add(4))? & 1
                } else {
                    a[1] as u8 as u32
                };
                thread.nt_continue(machine, GuestVa(a[0]))?;
                if test != 0 {
                    let outcome = env.run(process, &mut machine.vm, |env| {
                        crate::sync::test_alert(env, &[])
                    });
                    return settle(env.context, outcome);
                }
                return Ok(Action::Resume);
            }
            "NtRaiseException" => {
                let code = word(&machine.vm.memory, a[0])?;
                if a[2] as u8 == 0 {
                    return Ok(Action::Terminate(code));
                }
                return Ok(Action::Raise {
                    record: a[0],
                    context: a[1],
                });
            }
            "NtApphelpCacheControl" => {
                return Ok(Action::Raise {
                    record: 0,
                    context: 0,
                });
            }
            "NtCallbackReturn" => {
                return Ok(Action::CallbackReturn {
                    ptr: a[0],
                    len: a[1] as u32,
                    status: a[2] as u32,
                });
            }
            "NtQueueApcThread" | "NtQueueApcThreadEx" | "NtQueueApcThreadEx2" => {
                thread::queue_apc(env, &a[..count])?;
            }
            "NtSetInformationThread" if a[1] as u32 == 10 => {
                if a[0] as u32 != crate::thread::CURRENT_THREAD {
                    return Err(status::NOT_IMPLEMENTED.into());
                }
                return Ok(Action::Tls {
                    zero: true,
                    address: a[2],
                    len: a[3] as u32,
                });
            }
            "NtSetInformationProcess" if a[1] as u32 == 35 => {
                resolve_process(env, process.pid, a[0] as u32)?;
                return Ok(Action::Tls {
                    zero: false,
                    address: a[2],
                    len: a[3] as u32,
                });
            }
            "NtCreateThreadEx" => {
                return Ok(Action::SpawnThread(Box::new(thread::Spawn::new(
                    env,
                    process,
                    &mut machine.vm,
                    a,
                )?)));
            }
            "NtTerminateThread"
            | "NtSuspendThread"
            | "NtResumeThread"
            | "NtAlertResumeThread"
            | "NtGetContextThread"
            | "NtSetContextThread" => {
                let action = thread::control(process, env, &mut machine.vm.memory, name, &a)?;
                machine.state.regs[0] = 0;
                return Ok(action);
            }
            "NtCreateUserProcess" => {
                return creation::create(env, process, &mut machine.vm, thread, &a);
            }
            "NtTerminateProcess" => {
                let handle = a[0] as u32;
                let reply = env.request(&mut TerminateProcessRequest {
                    handle,
                    exit_code: a[1] as i32,
                    ..Default::default()
                })?;
                status::check(reply.header.error)?;
                if handle == 0 {
                    machine.state.regs[0] = 0;
                    return Ok(Action::ExitOthers);
                }
                if reply.self_ != 0 {
                    return Ok(Action::Terminate(a[1] as u32));
                }
            }
            "NtAllocateVirtualMemory"
            | "NtProtectVirtualMemory"
            | "NtFreeVirtualMemory"
            | "NtQueryVirtualMemory"
            | "NtReadVirtualMemory"
            | "NtWriteVirtualMemory"
            | "NtLockVirtualMemory"
            | "NtUnlockVirtualMemory"
            | "NtFlushVirtualMemory"
            | "NtFlushInstructionCache"
            | "NtAllocateVirtualMemoryEx" => {
                let target = crate::information::process_id(
                    env,
                    process.pid,
                    a[0] as u32,
                    name == "NtQueryVirtualMemory",
                )?;
                if target != process.pid {
                    virtual_memory::remote(process, env, &mut machine.vm.memory, target, name, &a)?;
                    machine.state.regs[0] = 0;
                    return Ok(Action::Resume);
                }
                if name == "NtQueryVirtualMemory"
                    && a[2] as u32 == crate::unixlib::MEMORY_WINE_UNIX_FUNCS
                    && a[4] == 8
                    && !process.unix_tables.contains_key(&GuestVa(a[1]))
                    && let Some(image) = process
                        .views
                        .get(&GuestVa(a[1]))
                        .and_then(|v| v.image.as_ref())
                {
                    output(&machine.vm.memory, a[3], 8)?;
                    return Ok(Action::UnixLibrary {
                        base: GuestVa(a[1]),
                        image: image.clone(),
                        output: a[3],
                    });
                }
                if !section::commit_if_reserved(env, &mut machine.vm, process, name, &a)? {
                    virtual_memory::memory_service(machine, process, name, &a)?;
                }
            }
            "NtMapViewOfSection" | "NtMapViewOfSectionEx" => {
                return section::map_view(env, machine, process, name, &a);
            }
            "NtQuerySection"
            | "NtUnmapViewOfSection"
            | "NtAreMappedFilesTheSame"
            | "NtInitializeNlsFiles"
            | "NtGetNlsSectionPtr" => {
                section::service(env, &mut machine.vm, process, name, &a)?;
            }
            "NtQueryPerformanceCounter" | "NtQuerySystemTime" => {
                return info::clock(process, env, machine, name, &a);
            }
            "NtQuerySystemInformation"
            | "NtQuerySystemInformationEx"
            | "NtQueryInformationThread"
            | "NtQueryInformationProcess"
            | "NtQueryInformationToken"
            | "NtQueryObject"
            | "NtSetInformationThread"
            | "NtSetInformationProcess" => {
                info::service(process, env, &mut machine.vm, number, &a[..count])?;
            }
            _ => {
                let outcome = shared(env, process, &mut machine.vm, number, &a[..count])?;
                let action = settle(env.context, outcome)?;
                if !matches!(action, Action::Resume) {
                    return Ok(action);
                }
            }
        }
        machine.state.regs[0] = 0;
        Ok(Action::Resume)
    })();
    match result {
        Err(Error::Status(code)) => {
            machine.state.regs[0] = u64::from(code);
            Ok(Action::Resume)
        }
        Err(Error::Unsupported(reason)) => Err(format!("{name}: {reason}")),
        Ok(action) => Ok(action),
    }
}
