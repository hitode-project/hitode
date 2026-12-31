//! Adapt the pointer arguments of shared NT services. Their existing Env
//! owns the Wine channels, descriptor caches, VFS, registry and journal.
//! Only the explicitly listed pointer-free payloads have identical layouts.
//! Addresses in the service scratch area never escape into the native VM.
use super::*;
use crate::object::{IoWrites, read_bytes, write_bytes};
use adv_cpu::backend::Prot;

// The wait continuation owns no guest memory. Publish its outputs when the
// same thread reacquires its address space, just like a deferred IO_STATUS_BLOCK.
#[derive(Default)]
struct Completions(std::collections::HashMap<u32, Vec<(u64, Vec<u8>)>>);

pub(super) fn defer_writes(env: &mut Env<'_>, writes: Vec<(u64, Vec<u8>)>) {
    env.ext
        .get_or_default::<Completions>()
        .0
        .insert(env.context, writes);
}

fn finish(
    process: &mut Process64,
    env: &mut Env<'_>,
    mem: &mut SparseMemory,
    cancel: bool,
) -> Result<(), Status> {
    if let Some(writes) = env
        .ext
        .try_get_mut::<Completions>()
        .and_then(|c| c.0.remove(&env.context))
        && !cancel
    {
        for (ptr, bytes) in writes {
            process.write_guest(mem, ptr, &bytes)?;
        }
    }
    Ok(())
}

enum CopyBack {
    Bytes(u32),
    Read { io: u32, capacity: u32 },
    Handle,
    IoStatus,
}

struct Frame<'a, 'b> {
    env: &'a mut Env<'b>,
    mem: &'a mut SparseMemory,
    guest: &'a [u64],
    slots: [u32; super::super::MAX_ARGUMENTS],
    allocations: Vec<u32>,
    outputs: Vec<(u64, u32, CopyBack)>,
}

impl Drop for Frame<'_, '_> {
    fn drop(&mut self) {
        for (_, at, mode) in &self.outputs {
            if matches!(mode, CopyBack::IoStatus) {
                let fields = &mut self.env.ext.get_mut::<IoWrites>().0;
                fields.remove(at);
                fields.remove(&(at + 4));
            }
        }
        for base in self.allocations.drain(..) {
            let _ = self.env.sys.vm.free(self.env.cpu, base);
        }
    }
}

impl Frame<'_, '_> {
    fn allocate(&mut self, length: u32) -> Result<u32, Status> {
        if length > i32::MAX as u32 {
            return Err(status::NO_MEMORY);
        }
        let ptr = self
            .env
            .sys
            .vm
            .alloc(self.env.cpu, length.max(1), Prot::RW)
            .map_err(|_| status::NO_MEMORY)?;
        self.allocations.push(ptr);
        Ok(ptr)
    }

    fn handles(&mut self, slot: usize, count: u32) -> Result<(), Status> {
        let mut handles = Vec::new();
        for i in 0..count {
            let at = self.guest[slot]
                .checked_add(u64::from(i) * 8)
                .ok_or(ACCESS_VIOLATION)?;
            handles.extend_from_slice(&(wide(self.mem, at)? as u32).to_le_bytes());
        }
        self.slots[slot] = self.store(&handles)?;
        Ok(())
    }

    fn store(&mut self, bytes: &[u8]) -> Result<u32, Status> {
        let at = self.allocate(bytes.len() as u32)?;
        write_bytes(self.env, at, bytes)?;
        Ok(at)
    }

    fn buffer(&mut self, at: u64, length: u32, writable: bool) -> Result<u32, Status> {
        if at == 0 {
            return Ok(0);
        }
        if writable {
            output(self.mem, at, length as usize)?;
        }
        self.mem
            .check(at, length as usize, Access::Read)
            .map_err(|_| ACCESS_VIOLATION)?;
        let ptr = self.allocate(length)?;
        // Preserve untouched tails and output slots on failed calls.
        let mut block = [0; 4096];
        for offset in (0..length).step_by(block.len()) {
            let len = block.len().min((length - offset) as usize);
            self.mem
                .read(at + u64::from(offset), &mut block[..len])
                .map_err(|_| ACCESS_VIOLATION)?;
            write_bytes(self.env, ptr + offset, &block[..len])?;
        }
        if writable {
            self.outputs.push((at, ptr, CopyBack::Bytes(length)));
        }
        Ok(ptr)
    }

    fn input(&mut self, index: usize, len: u32) -> Result<(), Status> {
        self.slots[index] = self.buffer(self.guest[index], len, false)?;
        Ok(())
    }

    fn out(&mut self, index: usize, len: u32) -> Result<(), Status> {
        self.slots[index] = self.buffer(self.guest[index], len, true)?;
        Ok(())
    }

    fn handle(&mut self, index: usize) -> Result<(), Status> {
        let at = self.guest[index];
        if at != 0 {
            output(self.mem, at, 8)?;
            let slot = self.store(&read::<4>(self.mem, at)?)?;
            self.slots[index] = slot;
            self.outputs.push((at, slot, CopyBack::Handle));
        }
        Ok(())
    }

    fn iosb(&mut self, index: usize) -> Result<(), Status> {
        let at = self.guest[index];
        output(self.mem, at, 16)?;
        // The service writes each field separately. Untouched scratch words
        // must not narrow the caller's existing ULONG_PTR or clear padding.
        let slot = self.store(&[0xff; 8])?;
        self.env
            .ext
            .get_or_default::<IoWrites>()
            .0
            .extend([(slot, false), (slot + 4, false)]);
        self.slots[index] = slot;
        self.outputs.push((at, slot, CopyBack::IoStatus));
        Ok(())
    }

    fn string(&mut self, at: u64, out: bool) -> Result<u32, Status> {
        if at == 0 {
            return Ok(0);
        }
        let desc = read::<16>(self.mem, at)?;
        let lengths = u32::from_le_bytes(desc[..4].try_into().unwrap());
        let ptr = u64::from_le_bytes(desc[8..].try_into().unwrap());
        let length = if out { lengths >> 16 } else { lengths & 0xffff };
        if length & 1 != 0 {
            return Err(status::OBJECT_NAME_INVALID);
        }
        if ptr & 1 != 0 {
            return Err(0x8000_0002);
        }
        let data = self.buffer(ptr, length, out)?;
        let slot = self.store([lengths, data].map(u32::to_le_bytes).as_flattened())?;
        if out {
            output(self.mem, at, 2)?;
            self.outputs.push((at, slot, CopyBack::Bytes(2)));
        }
        Ok(slot)
    }

    fn attributes(&mut self, index: usize) -> Result<(), Status> {
        let at = self.guest[index];
        if at == 0 {
            return Ok(());
        }
        let bytes = read::<48>(self.mem, at)?;
        if bytes[..4] != 48u32.to_le_bytes() {
            return Err(status::INVALID_PARAMETER);
        }
        let root = word(self.mem, at + 8)?;
        let name = self.string(wide(self.mem, at + 16)?, false)?;
        let flags = word(self.mem, at + 24)?;
        let sd = wide(self.mem, at + 32)?;
        let security = if sd == 0 { 0 } else { self.security(sd)? };
        self.slots[index] = self.store(
            [24, root, name, flags, security, 0]
                .map(u32::to_le_bytes)
                .as_flattened(),
        )?;
        Ok(())
    }

    fn security(&mut self, at: u64) -> Result<u32, Status> {
        let header = word(self.mem, at)?;
        if header & 255 != 1 {
            return Err(0xc000_0058);
        }
        let control = header >> 16;
        let mut fields = [header & 0x7fff_ffff, 0, 0, 0, 0];
        for (i, slot) in fields[1..].iter_mut().enumerate() {
            if (i == 2 && control & 0x10 == 0) || (i == 3 && control & 4 == 0) {
                continue;
            }
            let n = i as u64 + 1;
            let ptr = if header & 0x8000_0000 != 0 {
                let off = word(self.mem, at.wrapping_add(n * 4))?;
                if off == 0 {
                    continue;
                }
                at.checked_add(u64::from(off)).ok_or(ACCESS_VIOLATION)?
            } else {
                wide(self.mem, at.wrapping_add(n * 8))?
            };
            if ptr != 0 {
                let desc = word(self.mem, ptr)?;
                *slot = self.buffer(
                    ptr,
                    if i < 2 {
                        8 + ((desc >> 8) & 255) * 4
                    } else {
                        desc >> 16
                    },
                    false,
                )?;
            }
        }
        self.store(fields.map(u32::to_le_bytes).as_flattened())
    }

    fn finish(&mut self, process: &mut Process64) -> Result<(), Status> {
        for &(at, ptr, ref format) in &self.outputs {
            match format {
                CopyBack::Bytes(_) | CopyBack::Read { .. } => {
                    let len = match *format {
                        CopyBack::Bytes(n) => n,
                        CopyBack::Read { io, capacity } => {
                            let n = crate::object::read_u32(self.env, io + 4)?;
                            if n == u32::MAX {
                                continue;
                            }
                            n.min(capacity)
                        }
                        _ => unreachable!(),
                    };
                    for offset in (0..len).step_by(4096) {
                        let bytes = read_bytes(self.env, ptr + offset, (len - offset).min(4096))?;
                        process.write_guest(self.mem, at + u64::from(offset), &bytes)?;
                    }
                }
                CopyBack::Handle | CopyBack::IoStatus => {
                    let value = crate::object::read_u32(self.env, ptr)?;
                    if matches!(format, CopyBack::Handle) {
                        process.write_guest(self.mem, at, &u64::from(value).to_le_bytes())?;
                    } else {
                        if self.env.ext.get::<IoWrites>().0[&ptr] || value != u32::MAX {
                            process.write_guest(self.mem, at, &value.to_le_bytes())?;
                        }
                        let info = crate::object::read_u32(self.env, ptr + 4)?;
                        if self.env.ext.get::<IoWrites>().0[&(ptr + 4)] || info != u32::MAX {
                            process.write_guest(
                                self.mem,
                                at + 8,
                                &u64::from(info).to_le_bytes(),
                            )?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn attributes(
    env: &mut Env<'_>,
    mem: &mut SparseMemory,
    a: &[u64],
) -> Result<Vec<u8>, Error> {
    if a[2] == 0 {
        return Ok(Vec::new());
    }
    let mut f = Frame {
        env,
        mem,
        guest: a,
        slots: [0; super::super::MAX_ARGUMENTS],
        allocations: Vec::new(),
        outputs: Vec::new(),
    };
    f.attributes(2)?;
    Ok(crate::object::Attributes::read(f.env, f.slots[2])?.wire())
}

pub(super) fn call(
    process: &mut Process64,
    env: &mut Env<'_>,
    mem: &mut SparseMemory,
    number: usize,
    a: &[u64],
) -> Result<Outcome, Error> {
    let name = SYSCALLS[number].0;
    let mut f = Frame {
        env,
        mem,
        guest: a,
        slots: [0; super::super::MAX_ARGUMENTS],
        allocations: Vec::new(),
        outputs: Vec::new(),
    };
    for (slot, &value) in f.slots.iter_mut().zip(a) {
        *slot = value as u32;
    }
    let size = |i: usize| a[i] as u32;
    match name {
        "NtClose"
        | "NtFlushKey"
        | "NtDeleteKey"
        | "NtDeleteAtom"
        | "NtGetCurrentProcessorNumber"
        | "NtFlushProcessWriteBuffers"
        | "NtRaiseHardError" => {}
        "NtGetNextThread" => f.handle(5)?,
        "NtDuplicateObject" => f.handle(3)?,
        "NtOpenProcess" | "NtOpenThread" => {
            f.handle(0)?;
            f.attributes(2)?;
            let ids = read::<16>(f.mem, a[3])?;
            f.slots[3] = f.store(&[&ids[..4], &ids[8..12]].concat())?;
        }
        "NtCreateEvent"
        | "NtOpenEvent"
        | "NtCreateMutant"
        | "NtOpenMutant"
        | "NtCreateSemaphore"
        | "NtOpenSemaphore"
        | "NtCreateTimer"
        | "NtOpenTimer"
        | "NtCreateKeyedEvent"
        | "NtOpenKeyedEvent"
        | "NtCreateDirectoryObject"
        | "NtOpenDirectoryObject"
        | "NtOpenSymbolicLinkObject"
        | "NtCreateSymbolicLinkObject"
        | "NtCreateKey"
        | "NtOpenKey"
        | "NtOpenKeyEx"
        | "NtCreateFile"
        | "NtCreateNamedPipeFile"
        | "NtCreateMailslotFile"
        | "NtOpenFile"
        | "NtCreateSection"
        | "NtOpenSection" => {
            f.handle(0)?;
            f.attributes(2)?;
            // The prefix's i386 wineboot populated KnownDlls with PE32 images.
            // Let the native loader search the process's own system directory.
            if name == "NtOpenDirectoryObject"
                && let Some(path) = crate::object::Attributes::read(f.env, f.slots[2])?.name
                && String::from_utf16_lossy(&path).eq_ignore_ascii_case(r"\KnownDlls")
            {
                return Err(status::OBJECT_NAME_NOT_FOUND.into());
            }
            match name {
                "NtCreateKey" => {
                    f.slots[4] = f.string(a[4], false)?;
                    f.out(6, 4)?;
                }
                "NtCreateSymbolicLinkObject" => f.slots[3] = f.string(a[3], false)?,
                "NtCreateFile" => {
                    f.iosb(3)?;
                    f.input(4, 8)?;
                    f.input(9, size(10))?;
                }
                "NtCreateNamedPipeFile" => {
                    f.iosb(3)?;
                    f.input(13, 8)?;
                }
                "NtCreateMailslotFile" => {
                    f.iosb(3)?;
                    f.input(7, 8)?;
                }
                "NtOpenFile" => f.iosb(3)?,
                "NtCreateSection" => f.input(3, 8)?,
                _ => {}
            }
        }
        "NtSetEvent" | "NtResetEvent" | "NtPulseEvent" | "NtReleaseMutant" => f.out(1, 4)?,
        "NtClearEvent"
        | "NtTestAlert"
        | "NtAlertThread"
        | "NtAlertThreadByThreadId"
        | "NtNotifyChangeKey"
        | "NtNotifyChangeMultipleKeys" => {}
        "NtReleaseSemaphore" => f.out(2, 4)?,
        "NtQueryEvent" | "NtQueryMutant" | "NtQuerySemaphore" | "NtQueryTimer" => {
            f.out(2, size(3))?;
            f.out(4, 4)?;
        }
        "NtSetTimer" => {
            if a[2] != 0 {
                return Err(status::NOT_SUPPORTED.into());
            }
            f.input(1, 8)?;
            f.out(6, 1)?;
        }
        "NtCancelTimer" => f.out(1, 1)?,
        "NtWaitForSingleObject" => f.input(2, 8)?,
        "NtAlertMultipleThreadByThreadId" => f.handles(0, size(1))?,
        "NtWaitForMultipleObjects" => {
            if !(1..=64).contains(&size(0)) {
                return Err(0xc000_00ef.into());
            }
            f.handles(1, size(0))?;
            f.input(4, 8)?;
        }
        "NtSignalAndWaitForSingleObject" => f.input(3, 8)?,
        "NtDelayExecution" | "NtWaitForAlertByThreadId" => f.input(1, 8)?,
        "NtWaitForKeyedEvent" | "NtReleaseKeyedEvent" => {
            f.input(3, 8)?;
            return Ok(crate::sync::keyed_event64(
                f.env,
                &f.slots[..4],
                if name == "NtWaitForKeyedEvent" { 4 } else { 5 },
                a[1],
            ));
        }
        "NtSetInformationObject" => f.input(2, size(3))?,
        "NtQuerySymbolicLinkObject" => {
            f.slots[1] = f.string(a[1], true)?;
            f.out(2, 4)?;
        }
        "NtReadFile"
        | "NtWriteFile"
        | "NtQueryDirectoryFile"
        | "NtDeviceIoControlFile"
        | "NtFsControlFile" => {
            if a[2] != 0 || a[3] != 0 {
                return Err(status::NOT_SUPPORTED.into());
            }
            f.iosb(4)?;
            match name {
                "NtReadFile" | "NtWriteFile" => {
                    if name == "NtReadFile" {
                        f.out(5, size(6))?;
                        if a[5] != 0 {
                            f.outputs.last_mut().unwrap().2 = CopyBack::Read {
                                io: f.slots[4],
                                capacity: size(6),
                            };
                        }
                    } else if let Err(code) = f.input(5, size(6)) {
                        return Err(if code == ACCESS_VIOLATION {
                            crate::file::invalid_write_buffer(f.env, a[1] as u32)
                        } else {
                            code.into()
                        });
                    }
                    f.input(7, 8)?;
                    f.input(8, 4)?;
                }
                "NtQueryDirectoryFile" => {
                    f.out(5, size(6))?;
                    f.slots[9] = f.string(a[9], false)?;
                }
                _ => {
                    f.input(6, size(7))?;
                    f.out(8, size(9))?;
                }
            }
        }
        "NtDeleteFile" | "NtQueryAttributesFile" | "NtQueryFullAttributesFile" => {
            f.attributes(0)?;
            if name != "NtDeleteFile" {
                f.out(
                    1,
                    if name == "NtQueryAttributesFile" {
                        40
                    } else {
                        56
                    },
                )?;
            }
        }
        "NtFlushBuffersFile" | "NtCancelIoFile" => f.iosb(1)?,
        "NtFlushBuffersFileEx" => f.iosb(4)?,
        "NtNotifyChangeDirectoryFile" => {
            if a[2] != 0 || a[3] != 0 {
                return Err(status::NOT_SUPPORTED.into());
            }
            f.iosb(4)?;
            f.out(5, size(6))?;
        }
        "NtLockFile" => {
            if a[2] != 0 || a[4] != 0 || a[7] != 0 {
                return Err(status::NOT_IMPLEMENTED.into());
            }
            f.input(5, 8)?;
            f.input(6, 8)?;
        }
        "NtUnlockFile" => {
            f.iosb(1)?;
            f.input(2, 8)?;
            f.input(3, 8)?;
        }
        "NtCancelSynchronousIoFile" => {
            // The server identifies the request by its service IOSB. Only
            // a null guest pointer cancels every request on the thread.
            if a[1] != 0 {
                f.slots[1] = f
                    .env
                    .ext
                    .try_get::<PendingIo>()
                    .and_then(|pending| {
                        pending.0.iter().find(|item| {
                            item.blocked
                                && item.outputs.iter().any(|&(at, _, ref mode)| {
                                    at == a[1] && matches!(mode, CopyBack::IoStatus)
                                })
                        })
                    })
                    .map_or(u32::MAX, |item| item.iosb);
            }
            f.iosb(2)?;
        }
        "NtQueryInformationFile" | "NtQueryVolumeInformationFile" => {
            f.iosb(1)?;
            f.out(2, size(3))?;
        }
        "NtSetInformationFile" => {
            f.iosb(1)?;
            if size(4) == 30 {
                let code = if size(3) < 16 {
                    0xc000_00f1
                } else {
                    let desc = read::<16>(f.mem, a[2])?;
                    f.env
                        .request(&mut crate::protocol::SetCompletionInfoRequest {
                            handle: size(0),
                            chandle: u32::from_le_bytes(desc[..4].try_into().unwrap()),
                            ckey: u64::from_le_bytes(desc[8..].try_into().unwrap()),
                            ..Default::default()
                        })?
                        .header
                        .error
                };
                process.write_guest(f.mem, a[1], &code.to_le_bytes())?;
                process.write_guest(f.mem, a[1] + 8, &0u64.to_le_bytes())?;
                return Ok(Outcome::Return(code));
            }
            if size(4) == 10 {
                if size(3) < 24 {
                    return Err(status::INFO_LENGTH_MISMATCH.into());
                }
                f.mem
                    .check(a[2], size(3) as usize, Access::Read)
                    .map_err(|_| ACCESS_VIOLATION)?;
                let n = word(f.mem, a[2] + 16)?;
                if n == 0 || n % 2 != 0 || n > size(3) - 20 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let mut rename = vec![0; 12 + n as usize];
                rename[..4].copy_from_slice(&read::<4>(f.mem, a[2])?);
                rename[4..8].copy_from_slice(&read::<4>(f.mem, a[2] + 8)?);
                f.mem
                    .read(a[2] + 16, &mut rename[8..])
                    .map_err(|_| ACCESS_VIOLATION)?;
                rename.resize(rename.len().max(16), 0);
                f.slots[2] = f.store(&rename)?;
                f.slots[3] = rename.len() as u32;
            } else {
                f.input(2, size(3))?;
            }
        }
        "NtSetValueKey" => {
            f.slots[1] = f.string(a[1], false)?;
            f.input(4, size(5))?;
        }
        "NtDeleteValueKey" => f.slots[1] = f.string(a[1], false)?,
        "NtQueryValueKey" | "NtEnumerateKey" | "NtEnumerateValueKey" => {
            if name == "NtQueryValueKey" {
                f.slots[1] = f.string(a[1], false)?;
            }
            f.out(3, size(4))?;
            f.out(5, 4)?;
        }
        "NtQueryKey"
        | "NtQueryInformationAtom"
        | "NtQueryInformationToken"
        | "NtQueryObject"
        | "NtQueryInformationProcess"
        | "NtQueryInformationThread" => {
            f.out(2, size(3))?;
            f.out(4, 4)?;
        }
        "NtSetInformationProcess" | "NtSetInformationThread" => f.input(2, size(3))?,
        "NtQuerySystemInformation" => {
            f.out(1, size(2))?;
            f.out(3, 4)?;
        }
        "NtOpenProcessToken"
        | "NtOpenProcessTokenEx"
        | "NtOpenThreadToken"
        | "NtOpenThreadTokenEx" => f.handle(a.len() - 1)?,
        "NtAdjustPrivilegesToken" => {
            if a[1] as u8 == 0 {
                let count = word(f.mem, a[2])?;
                f.input(
                    2,
                    count
                        .checked_mul(12)
                        .and_then(|n| n.checked_add(4))
                        .ok_or(status::INVALID_PARAMETER)?,
                )?;
            }
            f.out(4, size(3))?;
            f.out(5, 4)?;
        }
        "NtAllocateLocallyUniqueId" => f.out(0, 8)?,
        "NtQueryDefaultLocale" | "NtSetThreadExecutionState" => f.out(1, 4)?,
        "NtQueryDefaultUILanguage" | "NtQueryInstallUILanguage" => f.out(0, 2)?,
        "NtAddAtom" | "NtFindAtom" => {
            if a[0] >= 65536 {
                f.input(0, size(1))?;
            }
            f.out(2, 2)?;
        }
        "NtDisplayString" => f.slots[0] = f.string(a[0], false)?,
        "NtQueryTimerResolution" => {
            for i in 0..3 {
                f.out(i, 4)?;
            }
        }
        "NtSetTimerResolution" => f.out(2, 4)?,
        "NtPowerInformation" => {
            f.input(1, size(2))?;
            f.out(3, size(4))?;
        }
        _ => {
            return Err(Error::Unsupported(format!(
                "unsupported AMD64 syscall {name}"
            )));
        }
    }
    let body = super::super::TABLE[number].ok_or(status::NOT_IMPLEMENTED)?;
    let outcome = body(f.env, &f.slots[..a.len()]);
    file::sync_write(f.env, process, f.mem)?;
    let io = f
        .outputs
        .iter()
        .find_map(|&(_, ptr, ref mode)| matches!(mode, CopyBack::IoStatus).then_some(ptr));
    if let Some(iosb) = io
        && (matches!(outcome, Outcome::Block { .. })
            || matches!(outcome, Outcome::Return(0x103))
                && crate::object::read_u32(f.env, iosb)? == u32::MAX)
    {
        let pending = Pending {
            context: f.env.context,
            iosb,
            blocked: matches!(outcome, Outcome::Block { .. }),
            outputs: std::mem::take(&mut f.outputs),
            allocations: std::mem::take(&mut f.allocations),
        };
        f.env.ext.get_or_default::<PendingIo>().0.push(pending);
    } else {
        f.finish(process)?;
    }
    Ok(outcome)
}

// A server operation retains its service pointers until the terminal wake or
// system APC. Move the allocations back into a Frame to publish and free once.
#[derive(Default)]
struct PendingIo(Vec<Pending>);
struct Pending {
    context: u32,
    iosb: u32,
    blocked: bool,
    allocations: Vec<u32>,
    outputs: Vec<(u64, u32, CopyBack)>,
}

pub fn complete_io(
    process: &mut Process64,
    env: &mut Env<'_>,
    mem: &mut SparseMemory,
    terminal: bool,
    cancel: bool,
) -> Result<(), Status> {
    if terminal || cancel {
        finish(process, env, mem, cancel)?;
    }
    file::sync_write(env, process, mem)?;
    let Some(list) = env.ext.try_get_mut::<PendingIo>() else {
        return Ok(());
    };
    let pending = std::mem::take(&mut list.0);
    let mut status = Ok(());
    for item in pending {
        let discard = cancel && item.context == env.context;
        let ready = if item.blocked {
            terminal && item.context == env.context
        } else {
            crate::object::read_u32(env, item.iosb).is_ok_and(|v| v != u32::MAX && v != 0x103)
        };
        if !discard && !ready {
            env.ext.get_mut::<PendingIo>().0.push(item);
            continue;
        }
        if discard {
            crate::file::forget_read(env, item.iosb);
        }
        let mut frame = Frame {
            env,
            mem,
            guest: &[],
            slots: [0; super::super::MAX_ARGUMENTS],
            allocations: item.allocations,
            outputs: item.outputs,
        };
        if !discard {
            status = status.and(frame.finish(process));
        }
    }
    status
}
