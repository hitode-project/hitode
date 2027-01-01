//! Wine owns section handles and view identities. Vm64 owns the native
//! addresses, protections and PE unwind registrations.
use super::*;
use crate::{
    file::volume,
    memory::{self, amd64::permissions},
    protocol::*,
    section::{self, PE_IMAGE_INFO_SIZE, view_access},
};
use adv_cpu::shared_memory::SharedAllocation;
use adv_machine::amd64::{GRANULE, MemoryError, PAGE, Permissions, Placement, RW, USER_END, Vm64};
use std::{
    fs::File,
    ops::Range,
    os::fd::{AsRawFd, BorrowedFd},
    sync::Arc,
};

const SEC_IMAGE: u32 = 0x100_0000;
const IMAGE_NOT_AT_BASE: u32 = 0x4000_0003;

pub(crate) use super::views::View;
use super::views::{Backing, Live, RESERVE};

/// Map the file's own pages. The caller copies the bytes instead when the
/// descriptor cannot be mapped or the view reaches past the file's last page,
/// where a host access would fault.
fn map_live(
    vm: &mut Vm64,
    base: GuestVa,
    len: u64,
    perms: Permissions,
    fd: std::os::fd::RawFd,
    offset: u64,
    copy: bool,
) -> Result<bool, Status> {
    // SAFETY: the caller's cached server handle owns fd through this call.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let Ok(file) = fd.try_clone_to_owned().map(File::from) else {
        return Ok(false);
    };
    if !file.metadata().is_ok_and(|stat| {
        stat.is_file() && stat.len().next_multiple_of(PAGE) >= offset.saturating_add(len)
    }) {
        return Ok(false);
    }
    let Ok(storage) = SharedAllocation::map_file(fd, offset, len as usize, perms.write && !copy)
    else {
        return Ok(false);
    };
    vm.map_pages_with(base, len, perms, |memory| {
        if copy {
            memory.map_copy_on_write(base.0, len, perms, storage)
        } else {
            memory.map_existing_shared(base.0, len, perms, storage)
        }
    })
    .map_err(|_| status::NO_MEMORY)?;
    Ok(true)
}

fn file(env: &mut NtCtx<'_>, handle: u32) -> Result<File, Error> {
    let fd = server::handle_fd(env, handle)?;
    // SAFETY: fd owns the descriptor through the duplication.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd.fd) };
    Ok(borrowed
        .try_clone_to_owned()
        .map_err(|_| status::TOO_MANY_OPENED_FILES)?
        .into())
}

struct Map {
    handle: u32,
    base: u64,
    offset: u64,
    size: u64,
    kind: u32,
    protection: u32,
    limits: (Range<u64>, u64),
    commit: u64,
    machine: u16,
}

fn mapping(
    env: &mut NtCtx<'_>,
    handle: u32,
    access: u32,
) -> Result<(GetMappingInfoReply, [u8; PE_IMAGE_INFO_SIZE]), Error> {
    let mut info = [0; PE_IMAGE_INFO_SIZE];
    let (reply, _) = server::request(
        env,
        &mut GetMappingInfoRequest {
            handle,
            access,
            ..Default::default()
        },
        &[],
        &mut info,
    )?;
    status::check(reply.header.error)?;
    Ok((reply, info))
}

struct Mapped {
    base: GuestVa,
    size: u64,
    code: u32,
    action: Action,
}

fn map(
    env: &mut NtCtx<'_>,
    vm: &mut Vm64,
    process: &mut Process64,
    m: Map,
) -> Result<Mapped, Error> {
    if !m.base.is_multiple_of(GRANULE) || !m.offset.is_multiple_of(GRANULE) {
        return Err(0xc000_0220.into());
    }
    let access = view_access(m.protection)?;
    let (info, pe) = mapping(env, m.handle, access)?;
    let result = if info.flags & SEC_IMAGE != 0 {
        map_image(env, vm, process, &m, info.shared_file, &pe)
    } else {
        map_data(env, vm, process, m, info.size, info.flags)
    };
    if info.shared_file != 0 {
        server::close(env, info.shared_file)?;
    }
    result
}

fn map_data(
    env: &mut NtCtx<'_>,
    vm: &mut Vm64,
    process: &mut Process64,
    m: Map,
    section_size: u64,
    flags: u32,
) -> Result<Mapped, Error> {
    section::check_protection(env, m.handle, m.protection)?;
    let access = view_access(m.protection)?;
    let perms = permissions(m.protection)?;
    let available = section_size
        .checked_sub(m.offset)
        .filter(|n| *n > 0)
        .ok_or(status::INVALID_PARAMETER)?;
    let size = if m.size == 0 { available } else { m.size };
    if size > available || size > USER_END {
        return Err(status::INVALID_VIEW_SIZE.into());
    }
    let rounded = size.next_multiple_of(PAGE);
    if m.commit > rounded {
        return Err(status::INVALID_PARAMETER.into());
    }
    let reserved = flags & RESERVE != 0;
    let placement = if m.base != 0 {
        Placement::Fixed(GuestVa(m.base))
    } else if m.kind & memory::MEM_TOP_DOWN != 0 {
        Placement::ApertureTopDown
    } else {
        Placement::BottomUp
    };
    let fd = server::handle_fd(env, m.handle)?;
    let source = volume::mounts(env)
        .reader(fd.fd)
        .transpose()
        .map_err(|_| status::NO_MEMORY)?;
    let base = vm
        .reserve_in(placement, rounded, m.limits.0, m.limits.1)
        .map_err(|e| {
            if matches!(e, MemoryError::AlreadyMapped(_)) {
                status::CONFLICTING_ADDRESSES
            } else {
                status::NO_MEMORY
            }
        })?;
    let result = (|| {
        let mut view = View::new(m.protection, flags, m.offset, rounded);
        let copy = m.protection & (memory::PAGE_WRITECOPY | memory::PAGE_EXECUTE_WRITECOPY) != 0;
        let live = !reserved
            && source.is_none()
            && map_live(vm, base, rounded, perms, fd.fd, m.offset, copy)?;
        if !reserved && !live {
            vm.commit(base, rounded, RW)
                .map_err(|_| status::NO_MEMORY)?;
        }
        if live {
            view.live = Some(Live::new(
                crate::journal::fd_file_id(fd.fd),
                perms.write && !copy,
            ));
        } else if reserved {
            view.source = Some(Arc::new(file(env, m.handle)?));
        } else if let Some(source) = source {
            let mut buf = [0; 4096];
            let mut n = 0;
            while n < rounded {
                let limit = (rounded - n).min(PAGE) as usize;
                let read = source
                    .read_at(m.offset + n, &mut buf[..limit])
                    .map_err(|_| status::NO_MEMORY)?;
                if read == 0 {
                    break;
                }
                write(&mut vm.memory, base.0 + n, &buf[..read])?;
                n += read as u64;
            }
        } else {
            let bytes = section::read_fd_range(fd.fd, m.offset, rounded as usize)
                .map_err(|_| status::INVALID_VIEW_SIZE)?;
            write(&mut vm.memory, base.0, &bytes)?;
            view.files.push(Backing::new(
                base.0,
                Arc::new(file(env, m.handle)?),
                m.offset,
                bytes,
                flags & 0x0800_0000 != 0,
                perms.write && !copy,
            ));
        }
        if !reserved && !live {
            vm.protect(base, rounded, perms)
                .map_err(|_| status::INVALID_PAGE_PROTECTION)?;
        }
        let reply = env.request(&mut MapViewRequest {
            mapping: m.handle,
            access,
            base: base.0,
            size: rounded,
            start: m.offset,
            ..Default::default()
        })?;
        status::check(reply.header.error)?;
        if reserved && let Err(error) = load_ranges(env, vm, &mut view, base, m.commit) {
            let _ = env.request(&mut UnmapViewRequest {
                base: base.0,
                ..Default::default()
            });
            return Err(error);
        }
        if perms.write && !copy && (live || !view.files.is_empty()) {
            crate::journal::on_map_writable_section(env, None, crate::journal::fd_file_id(fd.fd));
        }
        process.views.insert(base, view);
        Ok(Mapped {
            base,
            size: rounded,
            code: 0,
            action: Action::Resume,
        })
    })();
    if result.is_err() {
        vm.unmap(base).map_err(|_| status::NOT_MAPPED_VIEW)?;
    }
    result
}

fn map_image(
    env: &mut NtCtx<'_>,
    vm: &mut Vm64,
    process: &mut Process64,
    m: &Map,
    shared: u32,
    pe: &[u8],
) -> Result<Mapped, Error> {
    let fd = server::handle_fd(env, m.handle)?;
    let path = section::file_path(fd.fd);
    let bytes = match path.as_ref().and_then(|p| process.builtins.get(p)) {
        Some(image) => image.clone(),
        None => volume::read_all(&volume::mounts(env), fd.fd)
            .map_err(|_| status::INVALID_IMAGE_FORMAT)?,
    };
    let pe32 = section::ImageInfo::parse(pe).machine == server::MACHINE_I386;
    let image = if pe32 {
        adv_pe::Pe64Image::parse_il_only_pe32(&bytes)
    } else {
        adv_pe::Pe64Image::parse(&bytes)
    }
    .map_err(|_| status::INVALID_IMAGE_FORMAT)?;
    let size = u64::from(image.mapped_size());
    if m.offset >= size {
        return Err(status::INVALID_PARAMETER.into());
    }
    if m.machine != 0 && m.machine != section::MACHINE_AMD64 {
        return Err(status::INVALID_IMAGE_FORMAT.into());
    }
    let mut preferred = u64::from_le_bytes(pe[8..16].try_into().unwrap());
    if preferred == 0 && image.is_dll() && pe[67] & 4 != 0 {
        let r = env.request(&mut GetImageMapAddressRequest {
            handle: m.handle,
            ..Default::default()
        })?;
        if r.header.error == 0 {
            preferred = r.addr;
        }
    }
    if preferred == 0 {
        preferred = image.preferred_image_base();
    }
    let placement = image_placement(vm, &image, m.base, preferred, m.kind);
    let mut section_view = View::new(
        memory::PAGE_EXECUTE_WRITECOPY,
        SEC_IMAGE,
        m.offset,
        size - m.offset,
    );
    let shared = if shared != 0 {
        Some(file(env, shared)?)
    } else {
        None
    };
    let view = process
        .images
        .map_bounded(
            vm,
            &image,
            placement,
            m.limits.0.clone(),
            Some(&mut |mem, at, part| {
                let fd = shared.as_ref().ok_or(MemoryError::HostMapping)?;
                let data = section::read_fd_range(fd.as_raw_fd(), part.offset, part.size as usize)
                    .map_err(|_| MemoryError::HostMapping)?;
                mem.map_zeroed(
                    at.0,
                    u64::from(part.size),
                    permissions(part.protection).map_err(|_| MemoryError::HostMapping)?,
                )?;
                mem.write(at.0, &data)?;
                section_view.files.push(Backing::new(
                    at.0,
                    Arc::new(fd.try_clone().map_err(|_| MemoryError::HostMapping)?),
                    part.offset,
                    data,
                    true,
                    true,
                ));
                Ok(())
            }),
        )
        .map_err(|e| match e {
            crate::image64::Error::Memory(MemoryError::AlreadyMapped(_)) => {
                status::CONFLICTING_ADDRESSES
            }
            crate::image64::Error::Memory(MemoryError::PageLimit) => status::NO_MEMORY,
            _ => status::INVALID_IMAGE_FORMAT,
        })?;
    let original = view.base;
    let base = process
        .images
        .trim_prefix(vm, original, m.offset)
        .map_err(|_| status::INVALID_VIEW_SIZE)?;
    section_view.files.retain(|b| b.at >= base.0);
    let size = size - m.offset;
    let result = env
        .request(&mut MapImageViewRequest {
            mapping: m.handle,
            base: base.0,
            size,
            offset: m.offset,
            entry: image.headers().entry_rva,
            machine: section::MACHINE_AMD64,
            ..Default::default()
        })
        .and_then(|r| {
            if r.header.error != IMAGE_NOT_AT_BASE {
                status::check(r.header.error)?;
            }
            Ok(r.header.error)
        });
    if result.is_err() {
        process
            .images
            .unmap(vm, base)
            .map_err(|_| status::NOT_MAPPED_VIEW)?;
    }
    let mut code = result?;
    if pe32 {
        // Wine's load_native_dll widens the PE32 header on this success status.
        code = section::IMAGE_MACHINE_TYPE_MISMATCH;
    }
    if m.offset == 0 {
        section_view.image = path;
    }
    if let Some(path) = &section_view.image
        && let Some(name) = path.file_name().and_then(|s| s.to_str())
        && let Some(&table) = process
            .unix_names
            .get(&name.to_ascii_lowercase())
            .or_else(|| {
                let so = path.with_extension("so");
                process
                    .unix_names
                    .get(&so.file_name()?.to_str()?.to_ascii_lowercase())
            })
    {
        process.register_unix_table(base, table);
    }
    let action = match &section_view.image {
        Some(path) if process.loader.is_some() => Action::Image {
            base,
            path: path.clone(),
            bytes,
        },
        _ => Action::Resume,
    };
    process.views.insert(base, section_view);
    Ok(Mapped {
        base,
        size,
        code,
        action,
    })
}

/// Choose VM placement for a PE32+ image section view.
/// Relocatable DLLs whose preferred base lies outside an active aperture prefer
/// space inside the aperture first, falling back cleanly outside it when full.
fn image_placement(
    vm: &Vm64,
    image: &adv_pe::Pe64Image<'_>,
    requested_base: u64,
    preferred: u64,
    kind: u32,
) -> Placement {
    if requested_base != 0 {
        return Placement::Fixed(GuestVa(requested_base));
    }
    if kind & memory::MEM_TOP_DOWN != 0 {
        return Placement::ApertureTopDown;
    }
    let headers = image.headers();
    let relocatable_dll = image.is_dll()
        && headers.dirs[adv_pe::dir::BASERELOC].is_present()
        && headers.characteristics & adv_pe::file_flags::RELOCS_STRIPPED == 0;
    #[cfg(unix)]
    if relocatable_dll
        && let Some(aperture) = vm.memory.aperture()
        && aperture
            .offset(GuestVa(preferred), image.mapped_size() as usize)
            .is_none()
    {
        return Placement::ApertureTopDown;
    }
    #[cfg(not(unix))]
    let _ = (vm, relocatable_dll);
    Placement::Hint(GuestVa(preferred))
}

pub(super) fn image_information(pe: &[u8]) -> [u8; 64] {
    let mut out = [0; 64];
    let base = u64::from_le_bytes(pe[..8].try_into().unwrap());
    let entry = u32::from_le_bytes(pe[32..36].try_into().unwrap());
    out[..8].copy_from_slice(&base.wrapping_add(u64::from(entry)).to_le_bytes());
    out[8..12].copy_from_slice(&pe[44..48]);
    out[16..32].copy_from_slice(&pe[16..32]);
    out[32..].copy_from_slice(&section::image_information(pe)[16..]);
    out
}

fn query(
    p: &mut Process64,
    env: &mut NtCtx<'_>,
    mem: &mut SparseMemory,
    a: &Args,
) -> Result<(), Error> {
    let len = match a[1] as u32 {
        0 => 24,
        1 => 64,
        _ => return Err(status::INVALID_INFO_CLASS.into()),
    };
    if a[3] < len {
        return Err(status::INFO_LENGTH_MISMATCH.into());
    }
    let (info, pe) = mapping(env, a[0] as u32, 1)?;
    if info.shared_file != 0 {
        server::close(env, info.shared_file)?;
    }
    let mut out = [0; 64];
    if len == 24 {
        out[8..12].copy_from_slice(&info.flags.to_le_bytes());
        out[16..24].copy_from_slice(&info.size.to_le_bytes());
    } else {
        if info.flags & SEC_IMAGE == 0 {
            return Err(0xc000_0049.into());
        }
        out = image_information(&pe);
    }
    p.write_guest(mem, a[2], &out[..len as usize])?;
    if a[4] != 0 {
        p.write_guest(mem, a[4], &len.to_le_bytes())?;
    }
    Ok(())
}

pub(super) fn service(
    env: &mut NtCtx<'_>,
    vm: &mut Vm64,
    p: &mut Process64,
    name: &str,
    a: &Args,
) -> Result<(), Error> {
    match name {
        "NtQuerySection" => query(p, env, &mut vm.memory, a),
        "NtAreMappedFilesTheSame" => {
            let base = |address| -> Result<u64, Status> {
                let (base, _) = vm.region(GuestVa(address));
                let base = base.ok_or(status::INVALID_ADDRESS)?;
                if !p.views.contains_key(&base) && p.images.view(base).is_none() {
                    return Err(status::CONFLICTING_ADDRESSES);
                }
                Ok(base.0)
            };
            let (base1, base2) = (base(a[0])?, base(a[1])?);
            if base1 == base2 {
                return Ok(());
            }
            status::check(
                env.request(&mut IsSameMappingRequest {
                    base1,
                    base2,
                    ..Default::default()
                })?
                .header
                .error,
            )
        }
        "NtUnmapViewOfSection" => {
            resolve_process(env, p.pid, a[0] as u32)?;
            let base = vm.region(GuestVa(a[1])).0.ok_or(status::NOT_MAPPED_VIEW)?;
            if p.views.contains_key(&base) {
                status::check(
                    env.request(&mut UnmapViewRequest {
                        base: base.0,
                        ..Default::default()
                    })?
                    .header
                    .error,
                )?;
            }
            Ok(p.nt_unmap_view_of_section(vm, base)?)
        }
        "NtInitializeNlsFiles" | "NtGetNlsSectionPtr" => {
            use crate::nls;
            let init = name == "NtInitializeNlsFiles";
            let (base, size) = if init { (a[0], 0) } else { (a[3], a[4]) };
            output(&vm.memory, base, 8)?;
            if size != 0 {
                output(&vm.memory, size, 8)?;
            }
            let handle = if init {
                output(&vm.memory, a[1], 4)?;
                let file =
                    nls::open_data_file(env, &format!("{}locale.nls", nls::SYSTEM_DIRECTORY))?;
                let result = nls::create_section(env, None, file);
                server::close(env, file)?;
                result?.0
            } else {
                nls::open_nls(env, a[0] as u32, a[1] as u32)?
            };
            let result = map(
                env,
                vm,
                p,
                Map {
                    handle,
                    base: 0,
                    size: 0,
                    offset: 0,
                    kind: 0,
                    protection: memory::PAGE_READONLY,
                    limits: (GRANULE..USER_END, GRANULE),
                    commit: 0,
                    machine: 0,
                },
            );
            server::close(env, handle)?;
            let Mapped {
                base: at,
                size: len,
                ..
            } = result?;
            p.write_guest(&mut vm.memory, base, &at.0.to_le_bytes())?;
            if size != 0 {
                p.write_guest(&mut vm.memory, size, &len.to_le_bytes())?;
            }
            if init {
                p.write_guest(&mut vm.memory, a[1], &nls::system_locale(env).to_le_bytes())?;
            }
            Ok(())
        }
        _ => unreachable!(),
    }
}

pub(super) fn map_view(
    env: &mut NtCtx<'_>,
    m: &mut Machine64,
    p: &mut Process64,
    name: &str,
    a: &Args,
) -> Result<Action, Error> {
    let vm = &mut m.vm;
    resolve_process(env, p.pid, a[1] as u32)?;
    let base = wide(&vm.memory, a[2])?;
    let (off, size, kind, prot, limits, commit, machine) = if name == "NtMapViewOfSectionEx" {
        let ext = virtual_memory::limits(&vm.memory, a[7], a[8] as u32)?;
        if ext.aligned || base != 0 && ext.bounded || a[5] & 0x40000000 != 0 {
            return Err(status::INVALID_PARAMETER.into());
        }
        (a[3], a[4], a[5], a[6], ext.bounds, 0, ext.machine)
    } else {
        let limit = memory::amd64::limit(a[3]).map_err(|_| status::INVALID_PARAMETER_4)?;
        if (a[3] >= 32 && base & !a[3] != 0) || (a[3] != 0 && base >= limit) {
            return Err(status::INVALID_PARAMETER_4.into());
        }
        if a[8] & 0x40000000 != 0 {
            return Err(0xc000_00f7.into());
        }
        (a[5], a[6], a[8], a[9], (GRANULE..limit, GRANULE), a[4], 0)
    };
    output(&vm.memory, a[2], 8)?;
    output(&vm.memory, size, 8)?;
    let req = Map {
        handle: a[0] as u32,
        base,
        commit,
        machine,
        size: wide(&vm.memory, size)?,
        offset: if off == 0 { 0 } else { wide(&vm.memory, off)? },
        kind: kind as u32,
        protection: prot as u32,
        limits,
    };
    let Mapped {
        base: at,
        size: len,
        code,
        action,
    } = map(env, vm, p, req)?;
    p.write_guest(&mut vm.memory, a[2], &at.0.to_le_bytes())?;
    p.write_guest(&mut vm.memory, size, &len.to_le_bytes())?;
    m.state.regs[0] = code.into();
    Ok(action)
}

// Wine protocol 930, get_mapping_committed_range / add_mapping_committed_range.
// These two requests are absent from the common generated subset.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct GetRange {
    header: RequestHeader,
    pad: u32,
    base: u64,
    offset: u64,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct RangeReply {
    header: ReplyHeader,
    size: u64,
    committed: i32,
    pad: u32,
}
impl Request for GetRange {
    const NUMBER: i32 = 72;
    type Reply = RangeReply;
    fn header(&mut self) -> &mut RequestHeader {
        &mut self.header
    }
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct AddRange {
    header: RequestHeader,
    pad: u32,
    base: u64,
    offset: u64,
    size: u64,
}
impl Request for AddRange {
    const NUMBER: i32 = 73;
    type Reply = MapViewReply;
    fn header(&mut self) -> &mut RequestHeader {
        &mut self.header
    }
}
fn load_ranges(
    env: &mut NtCtx<'_>,
    vm: &mut Vm64,
    view: &mut View,
    base: GuestVa,
    commit: u64,
) -> Result<(), Error> {
    if commit != 0 {
        status::check(
            env.request(&mut AddRange {
                base: base.0,
                size: commit.next_multiple_of(PAGE),
                ..Default::default()
            })?
            .header
            .error,
        )?;
    }
    let mut offset = 0;
    while offset < view.length {
        let r = env.request(&mut GetRange {
            base: base.0,
            offset,
            ..Default::default()
        })?;
        status::check(r.header.error)?;
        if r.size == 0 || r.size > view.length - offset {
            return Err(status::INVALID_VIEW_SIZE.into());
        }
        if r.committed != 0 {
            let mut cursor = offset;
            while cursor < offset + r.size {
                let page = GuestVa(base.0 + cursor);
                let end = (vm.run_end(page).0 - base.0).min(offset + r.size);
                if vm.memory.page_permissions(page.0).is_none() {
                    view.commit(vm, base.0, cursor, end - cursor, view.protection)?;
                }
                cursor = end;
            }
        }
        offset += r.size;
    }
    Ok(())
}

pub(super) fn commit_if_reserved(
    env: &mut NtCtx<'_>,
    vm: &mut Vm64,
    p: &mut Process64,
    name: &str,
    a: &Args,
) -> Result<bool, Error> {
    let (size, kind, prot) = match name {
        "NtAllocateVirtualMemory" => (a[3], a[4], a[5]),
        "NtAllocateVirtualMemoryEx" => (a[2], a[3], a[4]),
        _ => return Ok(false),
    };
    if kind != u64::from(memory::MEM_COMMIT) {
        return Ok(false);
    }
    let at = wide(&vm.memory, a[1])?;
    let Some(base) = vm.region(GuestVa(at)).0 else {
        return Ok(false);
    };
    let Some(view) = p.views.get_mut(&base).filter(|v| v.flags & RESERVE != 0) else {
        return Ok(false);
    };
    let n = wide(&vm.memory, size)?;
    let start = at & !(PAGE - 1);
    let end = at
        .checked_add(n)
        .and_then(|v| v.checked_next_multiple_of(PAGE))
        .filter(|&v| n != 0 && v <= base.0 + view.length)
        .ok_or(status::INVALID_PARAMETER)?;
    let prot = prot as u32;
    let perm = permissions(prot)?;
    for ptr in [a[1], size] {
        output(&vm.memory, ptr, 8)?;
        if (!perm.write || prot & memory::PAGE_GUARD != 0) && ptr < end && ptr + 8 > start {
            return Err(ACCESS_VIOLATION.into());
        }
    }
    view.validate(prot)?;
    let offset = start - base.0;
    status::check(
        env.request(&mut AddRange {
            base: base.0,
            offset,
            size: end - start,
            ..Default::default()
        })?
        .header
        .error,
    )?;
    view.commit(vm, base.0, offset, end - start, prot)?;
    for (&peer, view) in &mut p.views {
        if peer != base && view.flags & RESERVE != 0 {
            load_ranges(env, vm, view, peer, 0)?;
        }
    }
    p.write_guest(&mut vm.memory, a[1], &start.to_le_bytes())?;
    p.write_guest(&mut vm.memory, size, &(end - start).to_le_bytes())?;
    Ok(true)
}

// spec: WINE-SYS-3, NT-FILE-1
#[cfg(test)]
#[test]
fn live_views_share_file_pages_and_suspend_read_ahead() {
    use super::views::written_directly;
    use std::os::unix::fs::FileExt;
    let path = std::env::temp_dir().join(format!("adv-live-view-{}", std::process::id()));
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    file.write_all_at(&[1; 5000], 0).unwrap();
    let fd = file.as_raw_fd();
    let mut machine = adv_machine::amd64::Machine64::new(16);
    let vm = &mut machine.vm;
    let mut place = |copy, len| {
        let base = vm.reserve(Placement::BottomUp, len).unwrap();
        let live = map_live(vm, base, len, RW, fd, 0, copy).unwrap();
        live.then_some(base.0)
    };
    // The last partial page is mapped. A page past it would fault the host.
    assert_eq!(place(false, 3 * PAGE), None);
    let shared = place(false, 2 * PAGE).unwrap();
    let copy = place(true, 2 * PAGE).unwrap();
    let mem = &mut machine.vm.memory;
    mem.write(shared, b"live").unwrap();
    let mut bytes = [0; 4];
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"live");
    // The copy follows other owners until its own first store.
    assert_eq!(&read::<4>(mem, copy).unwrap(), b"live");
    mem.write(copy, b"mine").unwrap();
    file.write_all_at(b"next", 0).unwrap();
    assert_eq!(&read::<4>(mem, copy).unwrap(), b"mine");
    assert_eq!(&read::<4>(mem, shared).unwrap(), b"next");
    // Read-ahead has no revision for a store through the view.
    let id = crate::journal::fd_file_id(fd);
    let reader = Live::new(id, false);
    assert!(!written_directly(fd));
    let writers = [Live::new(id, true), Live::new(id, true)];
    assert!(written_directly(fd));
    let [first, second] = writers;
    drop((reader, first));
    assert!(written_directly(fd));
    drop(second);
    assert!(!written_directly(fd));
}

/// A process with a free granule of its page limit, and that much room.
#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
fn roomy(pid: u32) -> (Machine64, Process64) {
    let (mut machine, mut process, _) = crate::process::amd64::tests::syscall_fixture(pid);
    let second = machine.state.regs[adv_machine::amd64::RSP] + GRANULE;
    process
        .nt_free_virtual_memory(&mut machine.vm, second, GRANULE, memory::MEM_RELEASE)
        .unwrap();
    (machine, process)
}

/// A file of one page that starts with `bytes`.
#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
fn page_file(name: &str, bytes: &[u8], writable: bool) -> (File, File) {
    use std::os::unix::fs::FileExt;
    let path = std::env::temp_dir().join(format!("adv-section-{name}-{}", std::process::id()));
    let file = File::create_new(&path).unwrap();
    file.set_len(PAGE).unwrap();
    file.write_all_at(bytes, 0).unwrap();
    let view = File::options().read(true).write(writable).open(&path);
    std::fs::remove_file(path).unwrap();
    (file, view.unwrap())
}

// spec: WINE-SYS-3, WINE-SYS-20, A64-CTL-10
#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
#[test]
fn code_in_a_live_view_follows_what_another_process_stores() {
    use adv_machine::amd64::Stop64;
    // mov eax,1; int3
    let code = [0xb8, 1, 0, 0, 0, 0xcc];
    for protection in [
        memory::PAGE_EXECUTE_READ,
        memory::PAGE_EXECUTE_READWRITE,
        memory::PAGE_EXECUTE_WRITECOPY,
    ] {
        let (file, view) = page_file("code", &code, true);
        let map = |pid, protection: u32| {
            let (mut machine, mut process) = roomy(pid);
            let copy = protection == memory::PAGE_EXECUTE_WRITECOPY;
            let perms = permissions(protection).unwrap();
            let base = machine.vm.reserve(Placement::BottomUp, PAGE).unwrap();
            let fd = view.as_raw_fd();
            assert!(map_live(&mut machine.vm, base, PAGE, perms, fd, 0, copy).unwrap());
            let mut view = View::new(protection, 0, 0, PAGE);
            let id = crate::journal::fd_file_id(fd);
            view.live = Some(Live::new(id, perms.write && !copy));
            process.views.insert(base, view);
            (machine, process, base.0)
        };
        let (mut runner, mut running, at) = map(1, protection);
        let (mut writer, mut writing, target) = map(2, memory::PAGE_READWRITE);
        let mut run = |refresh| {
            runner.state.rip = at;
            let stop = running.execute(&mut runner, refresh).unwrap();
            assert!(matches!(stop, Stop64::Breakpoint), "{stop:?}");
            runner.state.regs[0]
        };
        assert_eq!(run(true), 1);
        // The writer stores from its own code: mov byte [rcx+1],2; int3
        let stub = writer.vm.reserve(Placement::BottomUp, PAGE).unwrap();
        let rwx = permissions(memory::PAGE_EXECUTE_READWRITE).unwrap();
        writer.vm.commit(stub, PAGE, rwx).unwrap();
        let store = [0xc6, 0x41, 1, 2, 0xcc];
        writer.vm.memory.write(stub.0, &store).unwrap();
        writer.state.rip = stub.0;
        writer.state.regs[1] = target;
        let stop = writing.execute(&mut writer, true).unwrap();
        assert!(matches!(stop, Stop64::Breakpoint), "{stop:?}");
        assert_eq!(run(true), 2, "{protection:#x}");
        assert_eq!(run(false), 2);
        // So does a write that goes past every view.
        std::os::unix::fs::FileExt::write_all_at(&file, &[3], 1).unwrap();
        assert_eq!(run(true), 3, "{protection:#x}");
    }
}

// spec: WINE-SYS-3, NT-SYS-2
#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
#[test]
fn a_copied_view_of_a_read_only_file_changes_its_protection_both_ways() {
    let (_, view) = page_file("copy", b"file", false);
    let (mut machine, mut process) = roomy(1);
    let vm = &mut machine.vm;
    let base = vm.reserve(Placement::BottomUp, PAGE).unwrap();
    assert!(map_live(vm, base, PAGE, RW, view.as_raw_fd(), 0, true).unwrap());
    let mut live = View::new(memory::PAGE_WRITECOPY, 0, 0, PAGE);
    live.live = Some(Live::new(None, false));
    process.views.insert(base, live);
    let mut protect = |vm: &mut Vm64, protection| {
        process
            .nt_protect_virtual_memory(vm, base.0, PAGE, protection)
            .map(|(_, old)| old)
    };
    assert_eq!(
        protect(vm, memory::PAGE_READONLY),
        Ok(memory::PAGE_WRITECOPY)
    );
    assert!(vm.memory.write(base.0, b"no").is_err());
    assert!(protect(vm, memory::PAGE_READWRITE).is_err());
    assert!(vm.memory.write(base.0, b"no").is_err());
    assert_eq!(
        protect(vm, memory::PAGE_WRITECOPY),
        Ok(memory::PAGE_READONLY)
    );
    vm.memory.write(base.0, b"mine").unwrap();
    assert_eq!(&read::<4>(&vm.memory, base.0).unwrap(), b"mine");
    let mut bytes = [0; 4];
    std::os::unix::fs::FileExt::read_exact_at(&view, &mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"file");
}

// spec: A64-AMD64-2, NT-PROC-2
#[cfg(all(test, unix))]
#[test]
fn relocatable_dll_prefers_aperture_then_falls_back_above_while_preserving_fixed_and_stripped() {
    use adv_machine::amd64::Machine64;
    use adv_pe::{Pe64Image, dir, file_flags, scn};

    fn synthetic_pe64_dll(image_base: u64, size_of_image: u32, relocatable: bool) -> Vec<u8> {
        let mut buf = vec![0u8; 0x600];
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        // COFF header at 0x84: AMD64, 1 section, OptionalHeader size 0xf0.
        buf[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        buf[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        buf[0x94..0x96].copy_from_slice(&0xf0u16.to_le_bytes());
        let mut chars = file_flags::DLL | 0x0002; // EXECUTABLE_IMAGE
        if !relocatable {
            chars |= file_flags::RELOCS_STRIPPED;
        }
        buf[0x96..0x98].copy_from_slice(&chars.to_le_bytes());
        // Optional header PE32+ at 0x98.
        buf[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
        buf[0x98 + 16..0x98 + 20].copy_from_slice(&0x1000u32.to_le_bytes()); // EntryPoint
        buf[0x98 + 24..0x98 + 32].copy_from_slice(&image_base.to_le_bytes()); // ImageBase
        buf[0x98 + 32..0x98 + 36].copy_from_slice(&0x1000u32.to_le_bytes()); // SectionAlignment
        buf[0x98 + 36..0x98 + 40].copy_from_slice(&0x200u32.to_le_bytes()); // FileAlignment
        buf[0x98 + 56..0x98 + 60].copy_from_slice(&size_of_image.to_le_bytes()); // SizeOfImage
        buf[0x98 + 60..0x98 + 64].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfHeaders
        buf[0x98 + 108..0x98 + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
        if relocatable {
            let reloc_dir = 0x98 + 112 + dir::BASERELOC * 8;
            // Empty valid reloc block at RVA 0x1000, size 8.
            buf[reloc_dir..reloc_dir + 4].copy_from_slice(&0x1000u32.to_le_bytes());
            buf[reloc_dir + 4..reloc_dir + 8].copy_from_slice(&8u32.to_le_bytes());
            buf[0x200..0x204].copy_from_slice(&0x1000u32.to_le_bytes());
            buf[0x204..0x208].copy_from_slice(&8u32.to_le_bytes());
        }
        // Section header at 0x98 + 0xf0 = 0x188.
        let sh = 0x188;
        buf[sh..sh + 5].copy_from_slice(b".text");
        buf[sh + 8..sh + 12].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualSize
        buf[sh + 12..sh + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
        buf[sh + 16..sh + 20].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfRawData
        buf[sh + 20..sh + 24].copy_from_slice(&0x200u32.to_le_bytes()); // PointerToRawData
        buf[sh + 36..sh + 40].copy_from_slice(&(scn::MEM_READ | scn::MEM_EXECUTE).to_le_bytes());
        buf
    }

    let ap_width = 8 * GRANULE;
    let mut m = Machine64::with_aperture(64, GuestVa(0), ap_width as usize).unwrap();
    let mut images = crate::image64::Images64::default();

    // Relocatable DLL with preferred base above aperture prefers the aperture first.
    let high_base = 0x1_8000_0000;
    let reloc_bytes = synthetic_pe64_dll(high_base, (2 * GRANULE) as u32, true);
    let reloc_dll = Pe64Image::parse(&reloc_bytes).unwrap();
    let placement = image_placement(&m.vm, &reloc_dll, 0, high_base, 0);
    assert!(matches!(placement, Placement::ApertureTopDown));
    let mapped = images
        .map_bounded(&mut m.vm, &reloc_dll, placement, GRANULE..USER_END, None)
        .unwrap();
    assert_eq!(mapped.base.0 + 2 * GRANULE, ap_width);

    // A relocatable DLL larger than the remaining aperture falls back cleanly above it.
    let big_bytes = synthetic_pe64_dll(high_base, (6 * GRANULE) as u32, true);
    let big_dll = Pe64Image::parse(&big_bytes).unwrap();
    let big_placement = image_placement(&m.vm, &big_dll, 0, high_base, 0);
    assert!(matches!(big_placement, Placement::ApertureTopDown));
    let spilled = images
        .map_bounded(&mut m.vm, &big_dll, big_placement, GRANULE..USER_END, None)
        .unwrap();
    assert!(spilled.base.0 >= ap_width);

    // Relocatable DLL whose preferred base is already inside the aperture keeps Hint.
    let in_aperture_base = GRANULE;
    assert!(matches!(
        image_placement(&m.vm, &reloc_dll, 0, in_aperture_base, 0),
        Placement::Hint(GuestVa(b)) if b == in_aperture_base
    ));

    // Non-relocatable DLL keeps Hint at its preferred base even outside the aperture.
    let stripped_bytes = synthetic_pe64_dll(high_base, (2 * GRANULE) as u32, false);
    let stripped_dll = Pe64Image::parse(&stripped_bytes).unwrap();
    assert!(matches!(
        image_placement(&m.vm, &stripped_dll, 0, high_base, 0),
        Placement::Hint(GuestVa(b)) if b == high_base
    ));

    // Explicit caller base always stays Fixed.
    assert!(matches!(
        image_placement(&m.vm, &reloc_dll, high_base, high_base, 0),
        Placement::Fixed(GuestVa(b)) if b == high_base
    ));

    // The same file at the same base is still another mapping.
    let at = Placement::Fixed(GuestVa(0x2_0000_0000));
    let mut map = || {
        let view = images.map(&mut m.vm, &reloc_dll, at).unwrap();
        let (base, mapping) = (view.base, view.mapping);
        images.unmap(&mut m.vm, base).unwrap();
        (base, mapping)
    };
    let (first, again) = (map(), map());
    assert_eq!(first.0, again.0);
    assert_ne!(first.1, again.1);
}
