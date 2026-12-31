//! Sections, after Wine's `NtCreateSection` and `virtual_map_image`: the
//! server keeps the section and parses the image headers; the platform maps
//! the image itself and tells the server where the view went.

use adv_machine::layout::PAGE;
use adv_machine::vm::align_up;
use adv_machine::{Env, Outcome};
use adv_pe::{Pe, file_flags};

use crate::host::{Caller, Host, Reply};
use crate::image;
use crate::memory::{self, Memory};
use crate::object::{Attributes, read_i64, read_u32, write_bytes, write_handle, write_u32};
use crate::protocol::{
    CreateMappingRequest, GetImageMapAddressRequest, GetMappingInfoRequest, IsSameMappingRequest,
    MapImageViewRequest, MapViewRequest, OpenMappingRequest, UnmapViewRequest,
};
use crate::server;
use crate::status::{self, Error, Status};
use crate::unixlib;

/// Assembly-supplied binding for mapped images and their retirement.
#[derive(Clone, Copy)]
pub struct ImageBinding {
    pub mapped: fn(&mut Env<'_>, u32, &Pe, Option<&std::path::Path>),
    pub unmapped: fn(&mut Env<'_>, u32),
}

const SEC_IMAGE: u32 = 0x100_0000;
const SECTION_QUERY: u32 = 0x0001;
const SECTION_MAP_WRITE: u32 = 0x0002;
const SECTION_MAP_READ: u32 = 0x0004;
const SECTION_MAP_EXECUTE: u32 = 0x0008;
const FILE_READ_DATA: u32 = 0x0001;
const FILE_WRITE_DATA: u32 = 0x0002;
const IMAGE_NOT_AT_BASE: Status = 0x4000_0003;
pub(crate) const IMAGE_MACHINE_TYPE_MISMATCH: Status = 0x4000_000e;
const SECTION_NOT_IMAGE: Status = 0xc000_0049;
const MAPPED_ALIGNMENT: Status = 0xc000_0220;
/// Views of data sections start at multiples of this.
const ALLOCATION_GRANULARITY: u32 = 0x1_0000;
const MACHINE_I386: u16 = 0x014c;
pub(crate) const MACHINE_AMD64: u16 = 0x8664;
const MACHINE_ARM64: u16 = 0xaa64;
const IMAGE_DYNAMICALLY_RELOCATED: u8 = 0x04;
const COMPLUS_NATIVE_READY: u8 = 0x01;

/// The server selected its native architecture for an AnyCPU executable,
/// while the process is running through the i386 loader.
pub(crate) struct AnyCpu;

/// The parts of `struct pe_image_info` the platform reads.
pub struct ImageInfo {
    pub map_addr: u32,
    pub entry_point: u32,
    pub map_size: u32,
    pub subsystem: u32,
    pub subsystem_minor: u16,
    pub subsystem_major: u16,
    pub image_charact: u16,
    pub dll_charact: u16,
    pub machine: u16,
    image_flags: u8,
}

/// `struct pe_image_info`.
pub const PE_IMAGE_INFO_SIZE: usize = 96;

impl ImageInfo {
    pub(crate) fn parse(bytes: &[u8]) -> ImageInfo {
        let u32_at =
            |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let u16_at = |offset: usize| u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        ImageInfo {
            map_addr: u32_at(8),
            entry_point: u32_at(32),
            map_size: u32_at(36),
            subsystem: u32_at(48),
            subsystem_minor: u16_at(52),
            subsystem_major: u16_at(54),
            image_charact: u16_at(60),
            dll_charact: u16_at(62),
            machine: u16_at(64),
            image_flags: bytes[67],
        }
    }
}

/// SECTION_IMAGE_INFORMATION for `struct pe_image_info`, as Wine's
/// `virtual_fill_image_information`.
pub fn image_information(pe_info: &[u8]) -> [u8; IMAGE_INFORMATION_SIZE] {
    let u32_at =
        |offset: usize| u32::from_le_bytes(pe_info[offset..offset + 4].try_into().unwrap());
    let info = ImageInfo::parse(pe_info);
    let (mut transfer, mut stack_size, mut stack_commit) = (
        u32_at(0).wrapping_add(info.entry_point),
        u32_at(16),
        u32_at(24),
    );
    // A 32-bit process is not told 64-bit values.
    if matches!(info.machine, MACHINE_AMD64 | MACHINE_ARM64) {
        (transfer, stack_size, stack_commit) = (0x8123_1234, 0x10_0000, 0x1_0000);
    }
    let mut out = [0u8; IMAGE_INFORMATION_SIZE];
    let words = [
        (0x00, transfer),
        (0x04, u32_at(44)),
        (0x08, stack_size),
        (0x0c, stack_commit),
        (0x10, info.subsystem),
        (0x24, u32_at(68)),
        (0x28, u32_at(80)),
        (0x2c, u32_at(84)),
    ];
    for (offset, value) in words {
        out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    // Subsystem and OS versions, characteristics and machine are laid out
    // alike in both; then the code flag and the image flags.
    out[0x14..0x22].copy_from_slice(&pe_info[52..66]);
    out[0x22] = pe_info[66] & 1;
    out[0x23] = info.image_flags;
    out
}

pub const IMAGE_INFORMATION_SIZE: usize = 0x30;

/// The machine of the image that the section `mapping` holds.
pub(crate) fn image_machine(env: &mut Env<'_>, mapping: u32) -> Result<u16, Error> {
    let mut request = GetMappingInfoRequest {
        handle: mapping,
        ..Default::default()
    };
    let mut pe_info = [0; PE_IMAGE_INFO_SIZE];
    let (reply, _) = server::request(env, &mut request, &[], &mut pe_info)?;
    status::check(reply.header.error)?;
    Ok(ImageInfo::parse(&pe_info).machine)
}

/// A mapped image view.
pub struct View {
    pub base: u32,
    pub size: u32,
    pub info: ImageInfo,
    /// The image is not at its preferred base.
    pub relocated: bool,
}

/// NtCreateSection(*handle, access, *attributes, *size, protection, flags, file)
pub fn create<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes, size, protection, flags, file] = args else {
        unreachable!()
    };
    let [access, protection, flags, file] = [access, protection, flags, file].map(|arg| arg as u32);
    // A writable view shares the host file's pages, so they must all be there.
    if file != 0
        && flags & SEC_IMAGE == 0
        && matches!(
            protection & 0xff,
            crate::memory::PAGE_READWRITE | crate::memory::PAGE_EXECUTE_READWRITE
        )
        && let Ok(fd) = server::handle_fd(env, file)
        && let Some(outcome) =
            crate::file::network::guest::before_change(env, fd.fd, args, |env, args| {
                create(env, args)
            })
    {
        return outcome;
    }
    let _hold = if file != 0
        && flags & SEC_IMAGE != 0
        && let Ok(fd) = server::handle_fd(env, file)
    {
        match crate::file::network::guest::before_image(env, fd.fd, args, |env, args| {
            create(env, args)
        }) {
            Ok(hold) => hold,
            Err(outcome) => return outcome,
        }
    } else {
        None
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let size = match size {
            0 => 0,
            size => read_i64(env, size)? as u64,
        };
        let attributes = match attributes {
            0 => None,
            attributes => Some(Attributes::read(env, attributes)?),
        };
        let (created, status) = create_mapping(
            env,
            access,
            attributes.as_ref(),
            size,
            protection,
            flags,
            file,
        )?;
        write_handle(env, handle, created)?;
        status::check(status)
    })())
}

/// NtOpenSection(*handle, access, *attributes)
pub fn open<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes] = args else {
        unreachable!()
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let attributes = Attributes::read(env, attributes)?;
        let opened = open_mapping(env, access as u32, &attributes)?;
        write_handle(env, handle, opened)?;
        Ok(())
    })())
}

/// Opens a named section and returns its handle.
pub fn open_mapping(
    env: &mut impl Caller,
    access: u32,
    attributes: &Attributes,
) -> Result<u32, Error> {
    let mut request = OpenMappingRequest {
        access,
        attributes: attributes.attributes,
        rootdir: attributes.root,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[&attributes.name_bytes()], &mut [])?;
    status::check(reply.header.error)?;
    Ok(reply.handle)
}

// A mapping access check can also allocate a handle to the image's shared file.
fn mapping_info(
    env: &mut Env<'_>,
    handle: u32,
    access: u32,
) -> Result<crate::protocol::GetMappingInfoReply, Error> {
    let mut request = GetMappingInfoRequest {
        handle,
        access,
        ..Default::default()
    };
    let (mut reply, _) = server::request(env, &mut request, &[], &mut [])?;
    if reply.shared_file != 0 {
        server::close(env, std::mem::take(&mut reply.shared_file))?;
    }
    status::check(reply.header.error)?;
    Ok(reply)
}

/// Maps a read-only view of all of data section `mapping`; returns its base
/// and size.
pub fn map_read_only(env: &mut Env<'_>, mapping: u32) -> Result<(u32, u32), Error> {
    let reply = mapping_info(env, mapping, SECTION_MAP_READ)?;
    map_data(
        env,
        mapping,
        reply.size,
        0,
        0,
        crate::memory::PAGE_READONLY,
        (0, 0, 0, 0),
    )
}

const SECTION_BASIC_INFORMATION: u32 = 0;
const SECTION_IMAGE_INFORMATION: u32 = 1;
const BASIC_INFORMATION_SIZE: u32 = 16;

/// NtQuerySection(handle, class, *info, size, *result_size)
pub fn query(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[handle, class, info, size, result_size] = args else {
        unreachable!()
    };
    status::finish((|| {
        let needed = match class {
            SECTION_BASIC_INFORMATION => BASIC_INFORMATION_SIZE,
            SECTION_IMAGE_INFORMATION => IMAGE_INFORMATION_SIZE as u32,
            class => {
                return Err(Error::Unsupported(format!(
                    "section information class {class}"
                )));
            }
        };
        if size < needed {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        let mut request = GetMappingInfoRequest {
            handle,
            access: SECTION_QUERY,
            ..Default::default()
        };
        let mut pe_info = vec![0u8; PE_IMAGE_INFO_SIZE];
        let (reply, _) = server::request(env, &mut request, &[], &mut pe_info)?;
        status::check(reply.header.error)?;
        if class == SECTION_BASIC_INFORMATION {
            let mut out = [0u8; BASIC_INFORMATION_SIZE as usize];
            out[4..8].copy_from_slice(&reply.flags.to_le_bytes());
            out[8..16].copy_from_slice(&reply.size.to_le_bytes());
            write_bytes(env, info, &out)?;
        } else if reply.flags & SEC_IMAGE != 0 {
            write_bytes(env, info, &image_information(&pe_info))?;
        } else {
            return Err(SECTION_NOT_IMAGE.into());
        }
        if result_size != 0 {
            write_u32(env, result_size, needed)?;
        }
        Ok(())
    })())
}

/// Initial page capability ceilings for data section handles created here.
#[derive(Default)]
struct SectionProtections(std::collections::HashMap<u32, std::rc::Rc<SectionState>>);

struct SectionState {
    caps: u8,
    coherent: std::cell::Cell<bool>,
    file: std::cell::Cell<Option<adv_cpu::shared_memory::FileIdentity>>,
    journal_candidate: Option<usize>,
}

impl SectionState {
    fn revoke(&self, cpu: Option<&mut dyn adv_cpu::backend::Guest>) {
        self.coherent.set(false);
        if let Some((file, cpu)) = self.file.get().zip(cpu) {
            cpu.revoke_shared_file_coherence(file);
        }
    }
}

/// Query current handle flags immediately before an inheriting child is created.
pub(crate) fn revoke_inherited_coherence(env: &mut impl Caller) {
    let Some(sections) = env.ext().try_get::<SectionProtections>() else {
        return;
    };
    let sections: Vec<_> = sections
        .0
        .iter()
        .map(|(&handle, state)| (handle, state.clone()))
        .collect();
    for (handle, section) in sections {
        if !section.coherent.get() {
            continue;
        }
        // A zero mask queries the flags, as ObjectHandleFlagInformation does.
        let mut request = crate::protocol::SetHandleInfoRequest {
            handle,
            ..Default::default()
        };
        match server::request(env, &mut request, &[], &mut []) {
            Ok((reply, _))
                if status::check(reply.header.error).is_ok() && reply.old_flags & 1 == 0 => {}
            _ => section.revoke(env.ext_and_guest().1),
        }
    }
}

/// Forgets tracked section protection state when `handle` closes.
pub fn forget(env: &mut impl Caller, handle: u32) {
    if let Some(sections) = env.ext_mut().try_get_mut::<SectionProtections>() {
        sections.0.remove(&handle);
    }
}

/// Copies section state locally, or revokes coherence when a handle leaves.
pub(crate) fn duplicate_handle(
    env: &mut impl Caller,
    src_process: u32,
    src_handle: u32,
    dst_process: u32,
    dst_handle: u32,
    options: u32,
) {
    let Some(section) = env
        .ext()
        .try_get::<SectionProtections>()
        .and_then(|sections| sections.0.get(&src_handle).cloned())
    else {
        return;
    };
    if crate::information::current_process(env, src_process).is_err() {
        return;
    }
    let local = dst_handle != 0 && crate::information::current_process(env, dst_process).is_ok();
    if dst_handle != 0 {
        if local {
            env.ext_mut()
                .get_or_default::<SectionProtections>()
                .0
                .insert(dst_handle, section);
        } else {
            section.revoke(env.ext_and_guest().1);
        }
    }
    if options & 1 != 0 && !(local && src_handle == dst_handle) {
        forget(env, src_handle);
    }
}

/// Creates a section in the server and returns its handle, with
/// OBJECT_NAME_EXISTS when a named section was opened instead.
pub fn create_mapping(
    env: &mut impl Caller,
    access: u32,
    attributes: Option<&Attributes>,
    size: u64,
    protection: u32,
    flags: u32,
    file: u32,
) -> Result<(u32, Status), Error> {
    use crate::memory::*;
    let caps = protection_caps(protection)?;
    let file_access = match protection & 0xff {
        PAGE_READONLY | PAGE_EXECUTE_READ | PAGE_WRITECOPY | PAGE_EXECUTE_WRITECOPY => {
            FILE_READ_DATA
        }
        PAGE_READWRITE | PAGE_EXECUTE_READWRITE if flags & SEC_IMAGE != 0 => FILE_READ_DATA,
        PAGE_READWRITE | PAGE_EXECUTE_READWRITE => FILE_READ_DATA | FILE_WRITE_DATA,
        PAGE_EXECUTE | PAGE_NOACCESS => 0,
        _ => return Err(status::INVALID_PAGE_PROTECTION.into()),
    };
    let prepared_candidate =
        if flags & SEC_IMAGE == 0 && file != 0 && file_access & FILE_WRITE_DATA != 0 {
            crate::journal::prepare_writable_section(env, file)
        } else {
            None
        };
    let objattr = attributes.map(Attributes::wire).unwrap_or_default();
    let mut request = CreateMappingRequest {
        access,
        flags,
        file_access,
        size,
        file_handle: file,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[&objattr], &mut [])?;
    match reply.header.error {
        status::SUCCESS | status::OBJECT_NAME_EXISTS => {
            let journal_candidate = prepared_candidate.and_then(|candidate| {
                crate::journal::commit_writable_section(env, candidate, size)
            });
            if flags & SEC_IMAGE == 0 && reply.header.error == status::SUCCESS {
                env.ext_mut()
                    .get_or_default::<SectionProtections>()
                    .0
                    .insert(
                        reply.handle,
                        std::rc::Rc::new(SectionState {
                            caps,
                            coherent: std::cell::Cell::new(
                                file == 0 && attributes.is_none_or(|a| a.name.is_none()),
                            ),
                            file: std::cell::Cell::new(None),
                            journal_candidate,
                        }),
                    );
            }
            Ok((reply.handle, reply.header.error))
        }
        error => Err(error.into()),
    }
}

fn validate_view_alignment(address: &mut u32, offset: u64, alloc_type: u32) -> Result<(), Status> {
    if alloc_type & 0x800_0000 != 0 {
        *address &= !(PAGE - 1);
    }
    let mask = if alloc_type & (0x4000 | 0x800_0000) != 0 {
        PAGE - 1
    } else {
        ALLOCATION_GRANULARITY - 1
    };
    if (offset as u32) & mask != 0 || *address & mask != 0 {
        return Err(MAPPED_ALIGNMENT);
    }
    Ok(())
}

/// NtMapViewOfSection(handle, process, *base, zero_bits, commit_size,
/// *offset, *size, inherit, allocation_type, protection)
pub fn map_view(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    if args[1] != u32::MAX
        && matches!(
            crate::information::current_process(env, args[1]),
            Err(Error::Status(status::NOT_SUPPORTED))
        )
    {
        return crate::apc::map(env, args, false);
    }
    let &[
        handle,
        process,
        base_out,
        _zero_bits,
        _commit_size,
        offset,
        size_out,
        _inherit,
        alloc_type,
        protection,
    ] = args
    else {
        unreachable!()
    };
    status::finish((|| {
        crate::information::current_process(env, process)?;
        let mut requested_base = read_u32(env, base_out)?;
        let offset = match offset {
            0 => 0,
            offset => {
                u64::from(read_u32(env, offset)?) | u64::from(read_u32(env, offset + 4)?) << 32
            }
        };
        let reply = mapping_info(env, handle, view_access(protection)?)?;
        if reply.flags & SEC_IMAGE == 0 {
            validate_view_alignment(&mut requested_base, offset, alloc_type)?;
            let requested = read_u32(env, size_out)?;
            let (base, size) = map_data(
                env,
                handle,
                reply.size,
                offset,
                requested,
                protection,
                (requested_base, alloc_type, 0, 0),
            )?;
            write_u32(env, base_out, base)?;
            write_u32(env, size_out, size)?;
            return Ok(());
        }
        if offset != 0 {
            return Err(Error::Unsupported(
                "mapping an image view at an offset".into(),
            ));
        }
        let view = map_image_at(env, handle, requested_base)?;
        write_u32(env, base_out, view.base)?;
        write_u32(env, size_out, view.size)?;
        if view.relocated {
            return Err(IMAGE_NOT_AT_BASE.into());
        }
        if view.info.machine != MACHINE_I386 {
            return Err(IMAGE_MACHINE_TYPE_MISMATCH.into());
        }
        Ok(())
    })())
}

/// The section access a view with `protection` needs.
pub(crate) fn view_access(protection: u32) -> Result<u32, Error> {
    use crate::memory::*;
    Ok(match protection {
        PAGE_NOACCESS => SECTION_MAP_READ,
        PAGE_READONLY | PAGE_WRITECOPY => SECTION_MAP_READ,
        PAGE_READWRITE => SECTION_MAP_WRITE,
        PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_WRITECOPY => {
            SECTION_MAP_READ | SECTION_MAP_EXECUTE
        }
        PAGE_EXECUTE_READWRITE => SECTION_MAP_WRITE | SECTION_MAP_EXECUTE,
        _ => return Err(status::INVALID_PAGE_PROTECTION.into()),
    })
}

pub(crate) fn check_protection(
    env: &impl Caller,
    mapping: u32,
    protection: u32,
) -> Result<(), Error> {
    use crate::memory::*;
    let view_caps = protection_caps(protection)?;
    if let Some(sec_caps) = env
        .ext()
        .try_get::<SectionProtections>()
        .and_then(|sections| sections.0.get(&mapping).map(|s| s.caps))
        && view_caps & !sec_caps != 0
    {
        return Err(SECTION_PROTECTION.into());
    }
    Ok(())
}

/// Maps a view of `requested` bytes, or the rest of the section, from
/// `offset` in data section `mapping`. A read-only or read-write view
/// shares the file's pages; a copy-on-write view is a copy
/// of the file's contents.
fn map_data(
    env: &mut Env<'_>,
    mapping: u32,
    section_size: u64,
    offset: u64,
    requested: u32,
    protection: u32,
    (address, kind, low, high): (u32, u32, u32, u32),
) -> Result<(u32, u32), Error> {
    use crate::memory::*;
    check_protection(env, mapping, protection)?;
    let alignment = if kind & 0x4000 != 0 || kind & 0x800_0000 != 0 {
        PAGE
    } else {
        ALLOCATION_GRANULARITY
    };
    if !offset.is_multiple_of(u64::from(alignment)) {
        return Err(MAPPED_ALIGNMENT.into());
    }
    let available = section_size
        .checked_sub(offset)
        .filter(|&available| available > 0)
        .ok_or(status::INVALID_PARAMETER)?;
    let size = match requested {
        0 => u32::try_from(available).map_err(|_| status::INVALID_PARAMETER)?,
        requested if u64::from(requested) > available => {
            return Err(status::INVALID_VIEW_SIZE.into());
        }
        requested => requested,
    };
    let rounded = u32::try_from(u64::from(size).next_multiple_of(u64::from(PAGE)))
        .map_err(|_| status::INVALID_PARAMETER)?;
    let fd = server::handle_fd(env, mapping)?;
    let base = memory::reserve_section(env, address, rounded, kind, low, high)?;
    let source = crate::file::volume::mounts(env)
        .reader(fd.fd)
        .transpose()
        .map_err(|_| status::NO_MEMORY)?;
    let mut rw_journal_mark = None;
    let base = if let Some(source) = source {
        let memory = env.ext.get_or_default::<Memory>();
        memory::map_source_view(
            env.cpu,
            &mut env.sys.vm,
            memory,
            &*source,
            offset,
            protection,
            (base, size),
        )?
    } else {
        match protection & 0xff {
            PAGE_READONLY | PAGE_READWRITE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE => {
                // SAFETY: the server's descriptor stays open while fd lives.
                let file = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd.fd) };
                let (coherent, journal_candidate) = if let Some(section) = env
                    .ext
                    .try_get::<SectionProtections>()
                    .and_then(|sections| sections.0.get(&mapping))
                {
                    if section.coherent.get() {
                        section.file.set(Some(
                            adv_cpu::shared_memory::file_identity(file)
                                .map_err(|_| status::NO_MEMORY)?,
                        ));
                    }
                    (section.coherent.get(), section.journal_candidate)
                } else {
                    (false, None)
                };
                let memory = env.ext.get_or_default::<Memory>();
                let mapped = memory::map_shared_view_at(
                    env.cpu,
                    &mut env.sys.vm,
                    memory,
                    file,
                    offset,
                    protection,
                    (base, size),
                    coherent,
                )?;
                if matches!(protection & 0xff, PAGE_READWRITE | PAGE_EXECUTE_READWRITE)
                    && crate::journal::active(env)
                {
                    let fd_id = if journal_candidate.is_none() {
                        crate::journal::fd_file_id(fd.fd)
                    } else {
                        None
                    };
                    rw_journal_mark = Some((journal_candidate, fd_id));
                }
                mapped
            }
            _ => {
                let bytes = read_fd_range(fd.fd, offset, size as usize)
                    .map_err(|error| Error::Unsupported(format!("section file: {error}")))?;
                let memory = env.ext.get_or_default::<Memory>();
                memory::map_view(
                    env.cpu,
                    &mut env.sys.vm,
                    memory,
                    &bytes,
                    size,
                    protection,
                    base,
                )?
            }
        }
    };
    drop(fd);
    let mut request = MapViewRequest {
        mapping,
        access: view_access(protection)?,
        base: u64::from(base),
        size: u64::from(align_up(size, PAGE)),
        start: offset,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
    if let Err(error) = status::check(reply.header.error) {
        let memory = env.ext.get_or_default::<Memory>();
        memory::remove_view(env.cpu, &mut env.sys.vm, memory, base);
        return Err(error);
    }
    if let Some((candidate, fd_id)) = rw_journal_mark {
        crate::journal::on_map_writable_section(env, candidate, fd_id);
    }
    Ok((base, align_up(size, PAGE)))
}

/// Reads only the requested `[offset, offset + size)` range from a host file
/// descriptor without reading the rest of the file or moving its file offset.
pub(crate) fn read_fd_range(
    fd: std::os::fd::RawFd,
    offset: u64,
    size: usize,
) -> std::io::Result<Vec<u8>> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileExt;
    if size == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: `fd` is kept open by the caller; `ManuallyDrop` borrows without closing.
    let file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let file_len = file.metadata()?.len();
    let to_read = (size as u64).min(file_len.saturating_sub(offset)) as usize;
    if to_read == 0 {
        return Ok(Vec::new());
    }
    let mut bytes = vec![0u8; to_read];
    let mut read = 0usize;
    while read < to_read {
        match file.read_at(&mut bytes[read..], offset + read as u64) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    bytes.truncate(read);
    Ok(bytes)
}

/// NtUnmapViewOfSection(process, address)
pub fn unmap_view(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    if args[0] != u32::MAX
        && matches!(
            crate::information::current_process(env, args[0]),
            Err(Error::Status(status::NOT_SUPPORTED))
        )
    {
        return crate::apc::unmap(env, args, false);
    }
    let &[process, address] = args else {
        unreachable!()
    };
    status::finish((|| {
        crate::information::current_process(env, process)?;
        let memory = env.ext.get_or_default::<Memory>();
        let base = memory::view_base(memory, address).ok_or(status::NOT_MAPPED_VIEW)?;
        let mut request = UnmapViewRequest {
            base: u64::from(base),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        let memory = env.ext.get_or_default::<Memory>();
        memory::remove_view(env.cpu, &mut env.sys.vm, memory, base);
        if let Some(binding) = env.ext.try_get::<ImageBinding>().copied() {
            (binding.unmapped)(env, base);
        }
        unixlib::forget_image(env, base);
        crate::identity::forget_image(env.ext, base);
        crate::hotpatch::forget(env.ext.get_or_default(), base);
        Ok(())
    })())
}

/// Maps the image of section `mapping`, as Wine's `virtual_map_image`.
/// NtAreMappedFilesTheSame(address1, address2), as Wine's: success when both
/// lie in one view or in image views of one file.
pub fn are_same(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[first, second] = args else {
        unreachable!()
    };
    status::finish((|| {
        let memory = env.ext.get_or_default::<Memory>();
        let (Some(first), Some(second)) = (
            memory::region(memory, first),
            memory::region(memory, second),
        ) else {
            return Err(status::INVALID_ADDRESS.into());
        };
        if first.1 == memory::Kind::Private || second.1 == memory::Kind::Private {
            return Err(status::CONFLICTING_ADDRESSES.into());
        }
        if first.0 == second.0 {
            return Ok(());
        }
        let mut request = IsSameMappingRequest {
            base1: u64::from(first.0),
            base2: u64::from(second.0),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)
    })())
}

fn range_is_free(vm: &adv_machine::vm::Vm, start: u32, size: u32) -> bool {
    start >= ALLOCATION_GRANULARITY
        && start.checked_add(size).is_some()
        && vm.containing(start).is_none()
        && vm
            .next_region(start)
            .is_none_or(|next| next - start >= size)
}

pub fn map_image(env: &mut Env<'_>, mapping: u32) -> Result<View, Error> {
    map_image_at(env, mapping, 0)
}

fn map_image_at(env: &mut Env<'_>, mapping: u32, requested_base: u32) -> Result<View, Error> {
    if requested_base != 0 && !requested_base.is_multiple_of(ALLOCATION_GRANULARITY) {
        return Err(MAPPED_ALIGNMENT.into());
    }
    let mut request = GetMappingInfoRequest {
        handle: mapping,
        access: SECTION_MAP_READ,
        ..Default::default()
    };
    let mut data = vec![0u8; 1024];
    let (reply, size) = server::request(env, &mut request, &[], &mut data)?;
    let result = status::check(reply.header.error).and_then(|()| {
        map_image_inner(
            env,
            mapping,
            requested_base,
            &data[..size],
            reply.shared_file,
        )
    });
    if reply.shared_file != 0 {
        server::close(env, reply.shared_file)?;
    }
    result
}

fn map_image_inner(
    env: &mut Env<'_>,
    mapping: u32,
    requested_base: u32,
    data: &[u8],
    shared_file: u32,
) -> Result<View, Error> {
    if data.len() < PE_IMAGE_INFO_SIZE {
        return Err(Error::Unsupported(
            "mapping a view of a data section".into(),
        ));
    }
    let mut info = ImageInfo::parse(data);
    if info.map_addr == 0
        && info.image_charact & file_flags::DLL != 0
        && info.image_flags & IMAGE_DYNAMICALLY_RELOCATED != 0
    {
        let mut request = GetImageMapAddressRequest {
            handle: mapping,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        if reply.header.error == 0 {
            info.map_addr = reply.addr as u32;
        }
    }

    let fd = server::handle_fd(env, mapping)?;
    let file = crate::file::volume::read_all(&crate::file::volume::mounts(env), fd.fd)
        .map_err(|error| Error::Unsupported(format!("image file: {error}")))?;
    let path = file_path(fd.fd);
    drop(fd);
    let mut pe = Pe::parse(&file).map_err(|_| status::INVALID_IMAGE_FORMAT)?;
    let shared_sections = shared_image_sections(&pe)?;
    let preferred = if info.map_addr != 0 {
        info.map_addr
    } else {
        pe.image_base
    };
    let size = align_up(pe.size_of_image, PAGE);
    let base = if requested_base != 0 {
        if !range_is_free(&env.sys.vm, requested_base, size) {
            return Err(status::CONFLICTING_ADDRESSES.into());
        }
        requested_base
    } else if range_is_free(&env.sys.vm, preferred, size) {
        preferred
    } else {
        memory::find_free(&env.sys.vm, size, false).ok_or(status::NO_MEMORY)?
    };
    // The loader fixes up legacy images when it loads them. A raw section
    // view of one still has its original fixups and preferred ImageBase.
    // For dynamically relocated images, a further view keeps the shared
    // base, and an image displaced by other memory uses its actual base.
    let further_view = env
        .ext
        .try_get::<crate::identity::Images>()
        .and_then(|images| images.0.get(&preferred))
        .is_some_and(|module| path.is_some() && module.path == path);
    let target = if further_view { preferred } else { base };
    if target != pe.image_base && info.image_flags & IMAGE_DYNAMICALLY_RELOCATED != 0 {
        if shared_file != 0
            && pe
                .relocations()
                .map_err(|_| status::INVALID_IMAGE_FORMAT)?
                .iter()
                .any(|&rva| {
                    shared_sections
                        .iter()
                        .any(|section| rva.wrapping_sub(section.rva) < section.size)
                })
        {
            log::warn!(
                "PE relocation targets a shared section whose backing still contains preferred-base pointers"
            );
        }
        pe.rebase(target)
            .map_err(|_| status::INVALID_IMAGE_FORMAT)?;
    }
    let mapped = if shared_file == 0 {
        let memory = env.ext.get_or_default::<Memory>();
        image::map(env.cpu, &mut env.sys.vm, memory, &pe, base)
    } else {
        let fd = server::handle_fd(env, shared_file)?;
        // SAFETY: fd remains alive for the entire mapping call.
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd.fd) };
        let memory = env.ext.get_or_default::<Memory>();
        image::map_with_shared(
            env.cpu,
            &mut env.sys.vm,
            memory,
            &pe,
            base,
            Some((borrowed, &shared_sections)),
        )
    };
    mapped.map_err(|error| Error::Unsupported(format!("mapping image: {error}")))?;
    crate::hotpatch::register(env.cpu, env.ext, base, &file, &pe);

    let mut request = MapImageViewRequest {
        mapping,
        base: u64::from(base),
        size: u64::from(size),
        entry: info.entry_point,
        machine: info.machine,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
    // For an AnyCPU main image the server selects its native machine.
    // The WoW64 process still uses its i386 loader and i386 DLL views.
    if reply.header.error == IMAGE_MACHINE_TYPE_MISMATCH
        && info.machine == MACHINE_I386
        && env.ext.try_get::<crate::process::Wow64>().is_some()
    {
        if info.image_flags & COMPLUS_NATIVE_READY != 0 && info.image_charact & file_flags::DLL == 0
        {
            env.ext.insert(AnyCpu);
        } else if env.ext.try_get::<AnyCpu>().is_none() {
            return Err(reply.header.error.into());
        }
    } else if reply.header.error != 0 && reply.header.error != IMAGE_NOT_AT_BASE {
        return Err(reply.header.error.into());
    }
    for (rva, size) in builtin_code(&file, &pe) {
        env.sys.thunks.register_thunk_pages(base + rva, size);
    }
    bind_builtin_bodies(env, base, &pe);
    let headers = &file[..(pe.size_of_headers as usize).min(file.len())];
    crate::identity::note_image(env.ext, base, size, path.as_deref(), headers);
    crate::directory::bind_find_query(env, base, &pe);
    crate::native::bind(env.cpu, env.sys, env.ext, base, &pe);
    if let Some(binding) = env.ext.try_get::<ImageBinding>().copied() {
        (binding.mapped)(env, base, &pe, path.as_deref());
    }
    unixlib::note_image(env, base, path);
    Ok(View {
        base,
        size,
        relocated: base != preferred,
        info,
    })
}

/// Describes Wine's packed writable shared PE sections in mapping order.
fn shared_image_sections(pe: &Pe) -> Result<Vec<image::SharedSection>, Error> {
    const SHARED_WRITE: u32 = 0x9000_0000;
    let alignment = pe
        .section_alignment
        .max(PAGE)
        .checked_next_power_of_two()
        .ok_or(status::INVALID_IMAGE_FORMAT)?;
    let mut offset = 0u64;
    let mut sections = Vec::new();
    for section in &pe.sections {
        if section.characteristics & SHARED_WRITE != SHARED_WRITE || section.mem_size() == 0 {
            continue;
        }
        let size = align_up(section.mem_size(), PAGE);
        let rva = section.virtual_address;
        if !rva.is_multiple_of(PAGE)
            || rva
                .checked_add(size)
                .is_none_or(|end| end > align_up(pe.size_of_image, PAGE))
        {
            return Err(status::INVALID_IMAGE_FORMAT.into());
        }
        let protection = match memory::section_protection(section.characteristics) {
            memory::PAGE_WRITECOPY => memory::PAGE_READWRITE,
            memory::PAGE_EXECUTE_WRITECOPY => memory::PAGE_EXECUTE_READWRITE,
            other => other,
        };
        sections.push(image::SharedSection {
            rva,
            size,
            offset,
            protection,
        });
        // Wine packs the backing file by SectionAlignment, but only maps guest pages.
        offset += u64::from(section.mem_size()).next_multiple_of(u64::from(alignment));
    }
    Ok(sections)
}

/// Copied host entries retain the body attached to their transport binding.
fn bind_builtin_bodies(env: &mut Env<'_>, base: u32, pe: &Pe) {
    let Ok(exports) = pe.exports() else {
        return;
    };
    for export in exports {
        let adv_pe::ExportTarget::Rva(rva) = export.target else {
            continue;
        };
        let entry = base + rva;
        if !env.sys.thunks.is_thunk_page(entry) {
            continue;
        }
        let mut bytes = [0; 21];
        if env.cpu.read(entry, &mut bytes).is_err()
            || bytes[..7] != [0x8b, 0xff, 0x55, 0x8b, 0xec, 0x5d, 0xba]
            || bytes[11] != 0x68
            || bytes[16..18] != [0xcd, 0x2e]
        {
            continue;
        }
        let word = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let Some(index) = env.sys.thunks.transport_index(word) else {
            continue;
        };
        let Some(&body) = env
            .sys
            .direct_bodies
            .get(&adv_machine::layout::thunk_addr(index))
        else {
            continue;
        };
        let length = match env.sys.thunks.get(index).f.conv {
            adv_machine::Conv::Stdcall { .. } => 21,
            _ => 19,
        };
        env.sys
            .redirects
            .insert(entry, (entry + 6, bytes[..length].into()));
        env.sys.direct_bodies.insert(entry, body);
    }
}

/// Code sections of a builtin image, as (RVA, size). They hold copied host
/// entries (`push token; int`), which translated code calls directly only from registered
/// code pages (A64-CTL-12).
fn builtin_code<'a>(file: &[u8], pe: &'a Pe) -> impl Iterator<Item = (u32, u32)> + 'a {
    let builtin = file.get(0x40..0x51) == Some(b"Wine builtin DLL\0");
    pe.sections
        .iter()
        .filter(move |section| builtin && section.is_executable())
        .map(|section| (section.virtual_address, section.mem_size()))
}

/// The host path of an open file, for finding a builtin image's Unix
/// library next to it.
pub(crate) fn file_path(fd: std::os::fd::RawFd) -> Option<std::path::PathBuf> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut path = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH fills at most PATH_MAX bytes of the buffer.
        if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
            return None;
        }
        let length = path.iter().position(|&byte| byte == 0)?;
        Some(std::ffi::OsStr::from_bytes(&path[..length]).into())
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
    }
}

/// NtCreateSectionEx ignores extended parameters in Wine 11.0.
pub fn create_ex(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    create(env, &std::array::from_fn::<u64, 7, _>(|i| args[i].into()))
}

/// NtMapViewOfSectionEx(section, process, *base, *offset, *size, type,
/// protection, *parameters, count)
pub fn map_view_ex(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    if args[1] != u32::MAX
        && matches!(
            crate::information::current_process(env, args[1]),
            Err(Error::Status(status::NOT_SUPPORTED))
        )
    {
        return crate::apc::map(env, args, true);
    }
    status::finish((|| {
        let offset = if args[3] == 0 {
            0
        } else {
            u64::from(read_u32(env, args[3])?) | u64::from(read_u32(env, args[3] + 4)?) << 32
        };
        let mut present = 0u32;
        let (mut low, mut high, mut alignment, mut machine) = (0, 0, 0, 0);
        if args[8] != 0 && args[7] == 0 {
            return Err(status::INVALID_PARAMETER.into());
        }
        for index in 0..args[8] {
            let parameter = args[7] + index * 16;
            let typ = read_u32(env, parameter)? & 0xff;
            if typ >= 32 || present & (1 << typ) != 0 {
                return Err(status::INVALID_PARAMETER.into());
            }
            present |= 1 << typ;
            let value = read_u32(env, parameter + 8)?;
            match typ {
                1 => {
                    low = read_u32(env, value)?;
                    high = read_u32(env, value + 4)?;
                    alignment = read_u32(env, value + 8)?;
                    if alignment != 0
                        && (!alignment.is_power_of_two() || alignment < ALLOCATION_GRANULARITY)
                        || low != 0
                            && (low >= memory::USER_END || low & (ALLOCATION_GRANULARITY - 1) != 0)
                        || high != 0
                            && (high > memory::USER_END
                                || high <= low
                                || high.wrapping_add(1) & (PAGE - 2) != 0)
                    {
                        return Err(status::INVALID_PARAMETER.into());
                    }
                }
                6 => machine = value as u16,
                2..=5 => (),
                _ => return Err(status::INVALID_PARAMETER.into()),
            }
        }
        if alignment != 0 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let mut address = read_u32(env, args[2])?;
        if address != 0 && (low != 0 || high != 0) {
            return Err(status::INVALID_PARAMETER.into());
        }
        validate_view_alignment(&mut address, offset, args[5])?;
        if args[5] & 0x800_0000 != 0 {
            write_u32(env, args[2], address)?;
        }
        crate::information::current_process(env, args[1])?;
        let reply = mapping_info(env, args[0], view_access(args[6])?)?;
        if reply.flags & SEC_IMAGE != 0 {
            // The image mapper owns relocation, machine checks and builtin images.
            if machine != 0 && machine != MACHINE_I386 {
                return Err(status::NOT_SUPPORTED.into());
            }
            return match map_view(
                env,
                &[
                    args[0], args[1], args[2], 0, 0, args[3], args[4], 1, args[5], args[6],
                ],
            ) {
                Outcome::Return(code) => status::check(code),
                Outcome::Fail(reason) => Err(Error::Unsupported(reason)),
                _ => unreachable!(),
            };
        }
        let requested = read_u32(env, args[4])?;
        let (base, size) = map_data(
            env,
            args[0],
            reply.size,
            offset,
            requested,
            args[6],
            (address, args[5], low, high),
        )?;
        write_u32(env, args[2], base)?;
        write_u32(env, args[4], size)?;
        Ok(())
    })())
}

/// NtUnmapViewOfSectionEx(process, address, flags)
pub fn unmap_view_ex(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    if args[0] != u32::MAX
        && matches!(
            crate::information::current_process(env, args[0]),
            Err(Error::Status(status::NOT_SUPPORTED))
        )
    {
        return crate::apc::unmap(env, args, true);
    }
    if args[2] & !3 != 0 {
        return Outcome::Return(status::INVALID_PARAMETER);
    }
    if args[2] & 2 == 0 {
        return unmap_view(env, &args[..2]);
    }
    status::finish((|| {
        crate::information::current_process(env, args[0])?;
        let memory = env.ext.get_or_default::<Memory>();
        let base = memory::view_base(memory, args[1]).ok_or(status::NOT_MAPPED_VIEW)?;
        if !memory::replaced_placeholder(memory, base) {
            return Err(status::CONFLICTING_ADDRESSES.into());
        }
        let mut request = UnmapViewRequest {
            base: u64::from(base),
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        memory::preserve_view(env, base);
        crate::hotpatch::forget(env.ext.get_or_default(), base);
        Ok(())
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_pe::{scn, write::DllWriter};

    #[test]
    // spec: WINE-SYS-3
    fn shared_sections_use_page_extents_and_aligned_file_offsets() {
        let mut writer = DllWriter::new("views.dll", 0x400000);
        let shared = 0x1000_0000 | scn::MEM_WRITE | scn::MEM_READ;
        writer.section(".one", vec![1], 1, shared).unwrap();
        writer
            .section(".two", vec![2], PAGE, shared | scn::MEM_EXECUTE)
            .unwrap();
        let mut pe = Pe::parse(&writer.finish().unwrap()).unwrap();
        pe.section_alignment = 0x10000;
        let ranges = shared_image_sections(&pe).unwrap();
        assert_eq!(ranges[0].size, PAGE);
        assert_eq!(ranges[0].protection, memory::PAGE_READWRITE);
        assert_eq!(ranges[1].offset, 0x10000);
        assert_eq!(ranges[1].rva + ranges[1].size, pe.size_of_image);
        assert_eq!(ranges[1].protection, memory::PAGE_EXECUTE_READWRITE);
        pe.section_alignment = u32::MAX;
        assert!(shared_image_sections(&pe).is_err());
    }

    #[test]
    // spec: A64-CTL-12
    fn builtin_images_register_only_their_code_sections() {
        let mut writer = DllWriter::new("hostfront.dll", 0x1000_0000);
        let code = writer
            .section(
                ".text",
                vec![0xc3],
                0x2000,
                scn::CNT_CODE | scn::MEM_EXECUTE | scn::MEM_READ,
            )
            .unwrap();
        writer
            .section(".data", vec![0], 0x1000, scn::MEM_READ | scn::MEM_WRITE)
            .unwrap();
        let mut file = writer.finish().unwrap();
        let pe = Pe::parse(&file).unwrap();
        assert_eq!(builtin_code(&file, &pe).count(), 0);
        file[0x40..0x51].copy_from_slice(b"Wine builtin DLL\0");
        let pe = Pe::parse(&file).unwrap();
        assert_eq!(
            builtin_code(&file, &pe).collect::<Vec<_>>(),
            [(code, 0x2000)]
        );
    }

    #[test]
    // spec: WINE-SYS-3
    fn cow_partial_view_read_stays_within_bounds_and_preserves_file_position() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::fd::AsRawFd;

        let path = std::env::temp_dir().join(format!("adv-nt-cow-range-{}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let page = 65_536usize;
        for marker in 1u8..=4 {
            file.write_all(&vec![marker; page]).unwrap();
        }
        file.seek(SeekFrom::Start(123)).unwrap();

        // Reading only page 1 returns exactly 64 KiB of page 1 without moving the fd cursor.
        let view = read_fd_range(file.as_raw_fd(), page as u64, page).unwrap();
        assert_eq!(view.len(), page);
        assert!(view.iter().all(|&b| b == 2));
        assert_eq!(file.stream_position().unwrap(), 123);

        // A view crossing EOF returns only the available tail bytes.
        let tail = read_fd_range(file.as_raw_fd(), (4 * page - 1000) as u64, page).unwrap();
        assert_eq!(tail.len(), 1000);
        assert!(tail.iter().all(|&b| b == 4));

        // A view starting at or past EOF returns empty bytes.
        assert!(
            read_fd_range(file.as_raw_fd(), (4 * page) as u64, page)
                .unwrap()
                .is_empty()
        );
        assert!(
            read_fd_range(file.as_raw_fd(), (8 * page) as u64, page)
                .unwrap()
                .is_empty()
        );
        assert_eq!(file.stream_position().unwrap(), 123);

        let _ = std::fs::remove_file(path);
    }
}
