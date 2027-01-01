use super::*;
use adv_machine::amd64::{GRANULE, PAGE, USER_END};
use std::ops::Range;

pub(super) struct Limits {
    pub bounds: (Range<u64>, u64),
    pub bounded: bool,
    pub aligned: bool,
    pub machine: u16,
}
pub(super) fn limits(mem: &SparseMemory, ptr: u64, count: u32) -> Result<Limits, Status> {
    let mut limits = GRANULE..USER_END;
    let mut align = GRANULE;
    let mut seen = 0u32;
    let (mut bounded, mut aligned, mut machine) = (false, false, 0);
    for i in 0..u64::from(count) {
        let at = ptr.checked_add(i * 16).ok_or(ACCESS_VIOLATION)?;
        let kind = word(mem, at)? & 0xff;
        if !(1..=6).contains(&kind) || seen & (1 << kind) != 0 {
            return Err(status::INVALID_PARAMETER);
        }
        seen |= 1 << kind;
        let value = wide(mem, at + 8)?;
        if kind == 1 {
            let low = wide(mem, value)?;
            let high = wide(mem, value + 8)?;
            let alignment = wide(mem, value + 16)?;
            bounded = low != 0 || high != 0;
            aligned = alignment != 0;
            if low % GRANULE != 0
                || high >= USER_END
                || (high != 0 && (high <= low || (high + 1) % PAGE != 0))
                || (alignment != 0 && (alignment < GRANULE || !alignment.is_power_of_two()))
            {
                return Err(status::INVALID_PARAMETER);
            }
            limits = low.max(GRANULE)..if high == 0 { USER_END } else { high + 1 };
            align = alignment.max(GRANULE);
        } else if kind == 6 {
            machine = value as u16;
        } else if kind == 5 && value != 0 {
            return Err(status::NOT_SUPPORTED);
        }
    }
    Ok(Limits {
        bounds: (limits, align),
        bounded,
        aligned,
        machine,
    })
}

fn in_out(memory: &SparseMemory, at: u64) -> Result<u64, Status> {
    let mut bytes = [0; 8];
    memory
        .check(at, bytes.len(), Access::Write)
        .map_err(|_| ACCESS_VIOLATION)?;
    memory.read(at, &mut bytes).map_err(|_| ACCESS_VIOLATION)?;
    Ok(u64::from_le_bytes(bytes))
}

/// Keep output validation and publication in the caller. The Wine server
/// checks process access and routes each transfer to the parked target.
pub(super) fn remote(
    process: &mut Process64,
    env: &mut NtCtx<'_>,
    mem: &mut SparseMemory,
    target: u32,
    name: &str,
    a: &Args,
) -> Result<(), Error> {
    match name {
        "NtAllocateVirtualMemory" | "NtProtectVirtualMemory" => {
            const PROCESS_VM_OPERATION: u32 = 0x0008;
            let allocate = name == "NtAllocateVirtualMemory";
            let size_ptr = if allocate { a[3] } else { a[2] };
            let base = in_out(mem, a[1])?;
            let size = in_out(mem, size_ptr)?;
            if !allocate {
                output(mem, a[4], 4)?;
            }
            let info = env.request(&mut crate::protocol::GetObjectInfoRequest {
                handle: a[0] as u32,
                ..Default::default()
            })?;
            status::check(info.header.error)?;
            if info.access & PROCESS_VM_OPERATION == 0 {
                return Err(0xc000_0022.into());
            }
            env.ext
                .get_mut::<server::Link>()
                .progress
                .change_memory(target, &mut |peer, vm| {
                    let (range, old) = if allocate {
                        let range = peer.nt_allocate_virtual_memory(
                            vm,
                            base,
                            size,
                            a[2],
                            a[4] as u32,
                            a[5] as u32,
                        )?;
                        (range, None)
                    } else {
                        let (range, old) =
                            peer.nt_protect_virtual_memory(vm, base, size, a[3] as u32)?;
                        (range, Some(old))
                    };
                    process.write_guest(mem, a[1], &range.start.to_le_bytes())?;
                    process.write_guest(mem, size_ptr, &(range.end - range.start).to_le_bytes())?;
                    if let Some(old) = old {
                        process.write_guest(mem, a[4], &old.to_le_bytes())?;
                    }
                    Ok(())
                })?;
            return Ok(());
        }
        "NtQueryVirtualMemory" => {
            let [_, addr, class, buffer, length, returned, ..] = *a;
            if class as u32 != 0 {
                return Err(status::INVALID_INFO_CLASS.into());
            }
            if length < 48 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            output(mem, buffer, 48)?;
            if returned != 0 {
                output(mem, returned, 8)?;
            }
            let info = env
                .ext
                .get_mut::<server::Link>()
                .progress
                .query_memory(target, addr)
                .ok_or(status::NOT_SUPPORTED)??;
            process.write_guest(mem, buffer, &info.encode())?;
            if returned != 0 {
                process.write_guest(mem, returned, &48u64.to_le_bytes())?;
            }
            return Ok(());
        }
        "NtFlushInstructionCache" => return Ok(()),
        "NtReadVirtualMemory" | "NtWriteVirtualMemory" => (),
        _ => return Err(status::NOT_SUPPORTED.into()),
    }
    let [handle, addr, buffer, size, returned, ..] = *a;
    let handle = handle as u32;
    if returned != 0 {
        output(mem, returned, 8)?;
    }
    let result = (|| -> Result<u64, Error> {
        if size > 64 * 1024 * 1024 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let len = size as usize;
        if name == "NtReadVirtualMemory" {
            output(mem, buffer, len)?;
            let mut bytes = vec![0; len];
            let mut request = crate::protocol::ReadProcessMemoryRequest {
                handle,
                addr,
                ..Default::default()
            };
            let (reply, count) = server::request(env, &mut request, &[], &mut bytes)?;
            status::check(reply.header.error)?;
            process.write_guest(mem, buffer, &bytes[..count])?;
            Ok(count as u64)
        } else {
            mem.check(buffer, len, Access::Read)
                .map_err(|_| ACCESS_VIOLATION)?;
            let mut bytes = vec![0; len];
            mem.read(buffer, &mut bytes).map_err(|_| ACCESS_VIOLATION)?;
            let mut request = crate::protocol::WriteProcessMemoryRequest {
                handle,
                addr,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[&bytes], &mut [])?;
            status::check(reply.header.error)?;
            Ok(reply.written.into())
        }
    })();
    if returned != 0 {
        process.write_guest(
            mem,
            returned,
            &result.as_ref().copied().unwrap_or(0).to_le_bytes(),
        )?;
    }
    result.map(|_| ())
}

pub(super) fn memory_service(
    machine: &mut Machine64,
    process: &mut Process64,
    name: &str,
    a: &Args,
) -> Result<(), Status> {
    let (rdx, r8, r9) = (a[1], a[2], a[3]);
    if name == "NtFlushInstructionCache" {
        return Ok(());
    } // SparseMemory invalidates code at the write.
    if matches!(name, "NtReadVirtualMemory" | "NtWriteVirtualMemory") {
        let (src, dst) = if name == "NtReadVirtualMemory" {
            (rdx, r8)
        } else {
            (r8, rdx)
        };
        let mem = &mut machine.vm.memory;
        if a[4] != 0 {
            output(mem, a[4], 8)?;
        }
        let bad_src = mem.check(src, r9 as usize, Access::Read).is_err();
        let bad_dst = output(mem, dst, r9 as usize).is_err();
        if bad_src || bad_dst {
            if a[4] != 0 {
                process.write_guest(mem, a[4], &0u64.to_le_bytes())?;
            }
            return Err(if bad_dst && (name == "NtReadVirtualMemory" || !bad_src) {
                ACCESS_VIOLATION
            } else {
                0x8000_000d
            });
        }
        let mut block = [0; 4096];
        let mut done = 0;
        while done < r9 {
            let n = (r9 - done).min(PAGE);
            let off = if dst > src { r9 - done - n } else { done };
            mem.read(src + off, &mut block[..n as usize])
                .map_err(|_| ACCESS_VIOLATION)?;
            process.write_guest(mem, dst + off, &block[..n as usize])?;
            done += n;
        }
        if a[4] != 0 {
            process.write_guest(mem, a[4], &r9.to_le_bytes())?;
        }
        return Ok(());
    }
    if name == "NtQueryVirtualMemory" {
        if matches!(
            r8 as u32,
            crate::unixlib::MEMORY_WINE_UNIX_FUNCS | crate::unixlib::MEMORY_WINE_UNIX_WOW64_FUNCS
        ) {
            if a[4] != 8 {
                return Err(status::INFO_LENGTH_MISMATCH);
            }
            let table = process
                .unix_tables
                .get(&GuestVa(rdx))
                .filter(|_| r8 as u32 == crate::unixlib::MEMORY_WINE_UNIX_FUNCS)
                .ok_or(0xc000_0135u32)?;
            return process.write_guest(&mut machine.vm.memory, r9, &table.0.to_le_bytes());
        }
        let (length, returned) = (a[4], a[5]);
        let mut info = [0; 48];
        let size = match r8 as u32 {
            0 => {
                if length < 48 {
                    return Err(status::INFO_LENGTH_MISMATCH);
                }
                info = process.nt_query_virtual_memory(&machine.vm, rdx)?.encode();
                48
            }
            6 => {
                // MemoryImageInformation
                if length < 24 {
                    return Err(status::INFO_LENGTH_MISMATCH);
                }
                let (base, end) = machine.vm.region(GuestVa(rdx));
                let base = base.ok_or(status::INVALID_ADDRESS)?;
                if process.images.view(base).is_some() {
                    info[..8].copy_from_slice(&base.0.to_le_bytes());
                    info[8..16].copy_from_slice(&(end.0 - base.0).to_le_bytes());
                }
                24
            }
            _ => return Err(status::INVALID_INFO_CLASS),
        };
        let memory = &mut machine.vm.memory;
        process.write_guest(memory, r9, &info[..size])?;
        if returned != 0 {
            process.write_guest(memory, returned, &(size as u64).to_le_bytes())?;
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
    // Check the complete rounded extent, including a zero-size release,
    // before a mutation could invalidate either in/out pointer.
    let begin = base & !(PAGE - 1);
    let changing = match name {
        "NtFreeVirtualMemory" => matches!(
            r9 as u32,
            crate::memory::MEM_RELEASE | crate::memory::MEM_DECOMMIT
        ),
        "NtAllocateVirtualMemory" | "NtAllocateVirtualMemoryEx" if base != 0 => {
            let (kind, prot) = if name == "NtAllocateVirtualMemory" {
                (a[4], a[5])
            } else {
                (r9, a[4])
            };
            kind as u32 & (crate::memory::MEM_RESERVE | crate::memory::MEM_COMMIT)
                == crate::memory::MEM_COMMIT
                && (prot as u32 & crate::memory::PAGE_GUARD != 0
                    || crate::memory::amd64::permissions(prot as u32).is_ok_and(|p| !p.write))
        }
        _ => false,
    };
    if changing {
        let until = if size == 0 && name == "NtFreeVirtualMemory" {
            machine.vm.region(GuestVa(begin)).1.0
        } else {
            base.checked_add(size)
                .and_then(|v| v.checked_next_multiple_of(PAGE))
                .ok_or(status::INVALID_PARAMETER)?
        };
        if [rdx, size_ptr]
            .into_iter()
            .any(|p| p < until && p.saturating_add(8) > begin)
        {
            return Err(ACCESS_VIOLATION);
        }
    }
    let mut old_protect = None;
    let result = match name {
        "NtAllocateVirtualMemory" => {
            let (kind, protect) = (a[4] as u32, a[5] as u32);
            process.nt_allocate_virtual_memory(&mut machine.vm, base, size, r8, kind, protect)
        }
        "NtAllocateVirtualMemoryEx" => {
            let bounds = limits(&machine.vm.memory, a[5], a[6] as u32)?;
            if (base != 0 && (bounds.bounded || bounds.aligned)) || bounds.machine != 0 {
                return Err(status::INVALID_PARAMETER);
            }
            process.allocate_in(
                &mut machine.vm,
                base,
                size,
                r9 as u32,
                a[4] as u32,
                bounds.bounds,
            )
        }
        "NtFlushVirtualMemory" => {
            let begin = base & !(PAGE - 1);
            let (allocation, end) = machine.vm.region(GuestVa(begin));
            let allocation = allocation.ok_or(status::INVALID_PARAMETER)?;
            if size > end.0 - begin {
                return Err(status::INVALID_PARAMETER);
            }
            process.write_guest(&mut machine.vm.memory, rdx, &begin.to_le_bytes())?;
            if size == 0 {
                process.write_guest(
                    &mut machine.vm.memory,
                    r8,
                    &(end.0 - allocation.0).to_le_bytes(),
                )?;
            }
            return Ok(());
        }
        "NtLockVirtualMemory" | "NtUnlockVirtualMemory" => {
            let begin = base & !(PAGE - 1);
            let end = base
                .checked_add(size)
                .and_then(|n| n.checked_next_multiple_of(PAGE))
                .ok_or(status::INVALID_PARAMETER)?;
            process.write_guest(&mut machine.vm.memory, r8, &(end - begin).to_le_bytes())?;
            process.write_guest(&mut machine.vm.memory, rdx, &begin.to_le_bytes())?;
            if end > USER_END
                || (begin..end).step_by(PAGE as usize).any(|at| {
                    !machine
                        .vm
                        .memory
                        .page_permissions(at)
                        .is_some_and(|p| p.read || p.write || p.execute)
                })
            {
                return Err(0xc000_0022);
            }
            return Ok(());
        }
        "NtProtectVirtualMemory" => {
            let old_ptr = a[4];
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
        process.write_guest(memory, rdx, &range.start.to_le_bytes())?;
        process.write_guest(memory, size_ptr, &(range.end - range.start).to_le_bytes())?;
    }
    // Wine writes OldProtect last, which matters when output slots alias.
    if let Some((ptr, old)) = old_protect {
        process.write_guest(memory, ptr, &old.to_le_bytes())?;
    }
    result.map(|_| ())
}

// spec: NT-SYS-2
#[test]
fn image_information_for_private_memory_is_empty() {
    let (mut machine, mut process, _) = crate::process::amd64::tests::syscall_fixture(1);
    let base = machine.state.regs[adv_machine::amd64::RSP];
    let mut args = Args::default();
    args[1..6].copy_from_slice(&[base + 64, 6, base, 24, base + 24]);
    machine.vm.memory.write(base, &[0xff; 32]).unwrap();
    memory_service(&mut machine, &mut process, "NtQueryVirtualMemory", &args).unwrap();
    assert_eq!(read::<24>(&machine.vm.memory, base).unwrap(), [0; 24]);
    assert_eq!(wide(&machine.vm.memory, base + 24).unwrap(), 24);
    args[1] = base - 1;
    assert_eq!(
        memory_service(&mut machine, &mut process, "NtQueryVirtualMemory", &args),
        Err(status::INVALID_ADDRESS)
    );
}
