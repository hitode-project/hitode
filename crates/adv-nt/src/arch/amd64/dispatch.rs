//! Native Wine syscall exits. SYSCALL has already advanced RIP and copied
//! the return address into RCX, so the first argument lives in R10.
use crate::{
    information::{ProcessRequests, resolve_process},
    process::amd64::{Process64, Thread64},
    protocol::{Request, TerminateProcessRequest},
    server::{self, Connection, Progress, Time},
    status::{self, ACCESS_VIOLATION, Error, Status},
    syscalls::SYSCALLS,
};
use adv_cpu::{GuestVa, amd64::Access};
use adv_machine::amd64::{Machine64, SparseMemory};

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Resume,
    Terminate(u32),
}

pub struct Client<'a> {
    pub connection: &'a mut Connection,
    pub progress: &'a mut dyn Progress,
    pub time: Time,
}

impl ProcessRequests for Client<'_> {
    fn request<R: Request>(&mut self, request: &mut R) -> Result<R::Reply, Error> {
        self.connection
            .request(self.progress, self.time, request, &[], &mut [])
            .map(|(reply, _)| reply)
            .map_err(server::broken)
    }

    fn close(&mut self, handle: u32) -> Result<(), Error> {
        self.connection
            .close(self.progress, self.time, handle)
            .map_err(server::broken)
    }
}

impl Client<'_> {
    /// A null handle ends only the other threads. Use the caller's handle
    /// for the final request so Wine enforces PROCESS_TERMINATE.
    fn terminate(&mut self, pid: u32, handle: u32, code: u32) -> Result<Action, Error> {
        if handle != 0 {
            resolve_process(self, pid, handle)?;
        }
        let reply = self.request(&mut TerminateProcessRequest {
            handle,
            exit_code: code as i32,
            ..Default::default()
        })?;
        status::check(reply.header.error)?;
        if handle == 0 || reply.self_ == 0 {
            Ok(Action::Resume)
        } else {
            Ok(Action::Terminate(code))
        }
    }
}

/// Wine 11's native ALL_SYSCALLS ends at NtWaitForKeyedEvent. The common
/// entries have the same numbers as ALL_SYSCALLS32 but different widths.
pub fn syscall(
    machine: &mut Machine64,
    process: &mut Process64,
    thread: &mut Thread64,
    number: u32,
    mut client: Client<'_>,
) -> Result<Action, String> {
    let Some(&(name, _)) = SYSCALLS
        .get(number as usize)
        .filter(|(name, _)| !name.starts_with("NtWow64"))
    else {
        return Err(format!("unknown AMD64 syscall {number:#x}"));
    };
    let first = machine.state.regs[10];
    let result = match name {
        // TestAlert is a BOOLEAN in DL. Alertable APC delivery is unsupported.
        "NtContinue" if machine.state.regs[2] & 0xff != 0 => {
            Err(Error::Status(status::NOT_SUPPORTED))
        }
        "NtContinue" => match thread.nt_continue(machine, GuestVa(first)) {
            Ok(()) => return Ok(Action::Resume),
            Err(code) => Err(Error::Status(code)),
        },
        "NtCreateUserProcess" => Err(Error::Status(status::NOT_SUPPORTED)),
        "NtTerminateProcess" => {
            client.terminate(process.pid, first as u32, machine.state.regs[2] as u32)
        }
        "NtAllocateVirtualMemory"
        | "NtProtectVirtualMemory"
        | "NtFreeVirtualMemory"
        | "NtQueryVirtualMemory"
        | "NtUnmapViewOfSection" => resolve_process(&mut client, process.pid, first as u32)
            .and_then(|()| memory_service(machine, process, name).map_err(Error::Status))
            .map(|()| Action::Resume),
        _ => return Err(format!("unsupported AMD64 syscall {name} ({number:#x})")),
    };
    let (code, action) = match result {
        Ok(action) => (status::SUCCESS, action),
        Err(Error::Status(code)) => (code, Action::Resume),
        Err(Error::Unsupported(reason)) => return Err(format!("{name}: {reason}")),
    };
    machine.state.regs[0] = u64::from(code);
    Ok(action)
}

fn in_out(memory: &SparseMemory, at: u64) -> Result<u64, Status> {
    let mut bytes = [0; 8];
    memory
        .check(at, bytes.len(), Access::Write)
        .map_err(|_| ACCESS_VIOLATION)?;
    memory.read(at, &mut bytes).map_err(|_| ACCESS_VIOLATION)?;
    Ok(u64::from_le_bytes(bytes))
}

fn memory_service(
    machine: &mut Machine64,
    process: &mut Process64,
    name: &str,
) -> Result<(), Status> {
    let regs = &machine.state.regs;
    let (rdx, r8, r9) = (regs[2], regs[8], regs[9]);
    let stack = |i| machine.argument(i).map_err(|_| ACCESS_VIOLATION);
    if name == "NtUnmapViewOfSection" {
        return process.nt_unmap_view_of_section(&mut machine.vm, GuestVa(rdx));
    }
    if name == "NtQueryVirtualMemory" {
        if r8 as u32 != 0 {
            return Err(status::INVALID_INFO_CLASS);
        }
        let (length, returned) = (stack(4)?, stack(5)?);
        if length < 48 {
            return Err(status::INFO_LENGTH_MISMATCH);
        }
        let info = process.nt_query_virtual_memory(&machine.vm, rdx)?.encode();
        let memory = &mut machine.vm.memory;
        memory.write(r9, &info).map_err(|_| ACCESS_VIOLATION)?;
        if returned != 0 {
            memory
                .write(returned, &(info.len() as u64).to_le_bytes())
                .map_err(|_| ACCESS_VIOLATION)?;
        }
        return Ok(());
    }
    let size_ptr = if name == "NtAllocateVirtualMemory" {
        r9
    } else {
        r8
    };
    let base = in_out(&machine.vm.memory, rdx)?;
    let size = in_out(&machine.vm.memory, size_ptr)?;
    let mut old_protect = None;
    let result = match name {
        "NtAllocateVirtualMemory" => {
            let (kind, protect) = (stack(4)? as u32, stack(5)? as u32);
            process.nt_allocate_virtual_memory(&mut machine.vm, base, size, r8, kind, protect)
        }
        "NtProtectVirtualMemory" => {
            let old_ptr = stack(4)?;
            machine
                .vm
                .memory
                .check(old_ptr, 4, Access::Write)
                .map_err(|_| ACCESS_VIOLATION)?;
            let result = process.protect_with_outputs(
                &mut machine.vm,
                base,
                size,
                r9 as u32,
                &[(rdx, 8), (size_ptr, 8), (old_ptr, 4)],
            );
            let old = match &result {
                Ok((_, old)) => *old,
                Err(ACCESS_VIOLATION) => return Err(ACCESS_VIOLATION),
                Err(_) => crate::memory::PAGE_NOACCESS,
            };
            old_protect = Some((old_ptr, old));
            result.map(|(range, _)| range)
        }
        "NtFreeVirtualMemory" => {
            process.nt_free_virtual_memory(&mut machine.vm, base, size, r9 as u32)
        }
        _ => unreachable!(),
    };
    let memory = &mut machine.vm.memory;
    if let Ok(range) = &result {
        memory
            .write(rdx, &range.start.to_le_bytes())
            .map_err(|_| ACCESS_VIOLATION)?;
        memory
            .write(size_ptr, &(range.end - range.start).to_le_bytes())
            .map_err(|_| ACCESS_VIOLATION)?;
    }
    // Wine writes OldProtect last, which matters when output slots alias.
    if let Some((ptr, old)) = old_protect {
        memory
            .write(ptr, &old.to_le_bytes())
            .map_err(|_| ACCESS_VIOLATION)?;
    }
    result.map(|_| ())
}
