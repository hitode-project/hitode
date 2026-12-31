//! Process and thread information, after Wine's `NtQueryInformationProcess`
//! and `NtQueryInformationThread`.

use adv_cpu::PROCESSOR_MASK;
use adv_machine::{Env, Outcome};

use crate::host::{Caller, Host, Reply};
use crate::memory::CURRENT_PROCESS;
use crate::object::{read_u32, write_bytes, write_handle, write_u32};
use crate::protocol::{GetNextThreadRequest, GetProcessInfoRequest, GetThreadInfoRequest};
use crate::section::{IMAGE_INFORMATION_SIZE, PE_IMAGE_INFO_SIZE, image_information};
use crate::server;
use crate::status::{self, Error};

const PROCESS_DEBUG_PORT: u32 = 7;
const PROCESS_ACCESS_TOKEN: u32 = 9;
const PROCESS_DEFAULT_HARD_ERROR_MODE: u32 = 12;
const PROCESS_SESSION_INFORMATION: u32 = 24;
const PROCESS_WOW64_INFORMATION: u32 = 26;
const PROCESS_TLS_INFORMATION: u32 = 35;
const PROCESS_IMAGE_INFORMATION: u32 = 37;
const PROCESS_THREAD_STACK_ALLOCATION: u32 = 41;
const THREAD_WINE_NATIVE_THREAD_NAME: u32 = 1000;

/// ProcessBasicInformation and ProcessWow64Information for an i386 caller.
/// Wine registers a direct server connection as native, even for our initial
/// i386 guest. For that guest use the initialized PEB from its machine.
fn process_pebs(
    wow64: bool,
    current_peb: Option<u32>,
    machine: u16,
    native_peb: u64,
) -> (u32, u32) {
    if let Some(peb) = current_peb {
        return (peb, if wow64 { peb } else { 0 });
    }
    if machine != server::MACHINE_I386 {
        return (0, 0);
    }
    if wow64 && native_peb != 0 {
        let Some(peb) = native_peb
            .checked_add(0x1000)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return (0, 0);
        };
        (peb, peb)
    } else {
        (u32::try_from(native_peb).unwrap_or_default(), 0)
    }
}

fn target_pebs(env: &Env<'_>, reply: &crate::protocol::GetProcessInfoReply) -> (u32, u32) {
    process_pebs(
        env.ext.try_get::<crate::process::Wow64>().is_some(),
        (env.sys.pid == reply.pid).then_some(env.sys.peb),
        reply.machine,
        reply.peb,
    )
}

/// NtQueryInformationProcess(process, class, *info, size, *result_size)
pub fn query_process(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[process, class, info, size, result_size] = args else {
        unreachable!()
    };
    if PLAIN_PROCESS_CLASSES.contains(&class) {
        return query_process_plain(
            env,
            &[process, class, info, size, result_size].map(u64::from),
        );
    }
    status::finish((|| {
        if matches!(class, 27 | 43) {
            let mut bytes = vec![0; size.saturating_sub(10) as usize];
            let mut request = crate::protocol::GetProcessImageNameRequest {
                handle: process,
                win32: i32::from(class == 43),
                ..Default::default()
            };
            let (reply, count) = server::request(env, &mut request, &[], &mut bytes)?;
            if result_size != 0 {
                write_u32(env, result_size, 10 + reply.len)?;
            }
            if reply.header.error == 0xc000_0023 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            status::check(reply.header.error)?;
            write_u32(env, info, reply.len | ((reply.len + 2) << 16))?;
            write_u32(env, info + 4, info + 8)?;
            write_bytes(env, info + 8, &bytes[..count])?;
            write_bytes(env, info + 8 + count as u32, &[0; 2])?;
            return Ok(());
        }
        if class == 30 {
            if size != 0 && info & 3 != 0 {
                return Err(0x8000_0002.into());
            }
            if result_size != 0 {
                let value = crate::object::read_u32(env, result_size)?;
                write_u32(env, result_size, value)?;
            }
            if size != 4 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            let mut request = crate::protocol::GetProcessDebugInfoRequest {
                handle: process,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            write_u32(env, info, reply.debug)?;
            if result_size != 0 {
                write_u32(env, result_size, 4)?;
            }
            return status::check(reply.header.error);
        }
        if class == 20 {
            if result_size != 0 {
                write_u32(env, result_size, 4)?;
            }
            if size < 4 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            if info == 0 {
                return Err(status::ACCESS_VIOLATION.into());
            }
            current_process(env, process)?;
            // Wine leaves the handle-count field unset.
            write_u32(env, info, 0)?;
            if size > 4 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            return Ok(());
        }
        if class == u32::MAX {
            return Err(status::INVALID_INFO_CLASS.into());
        }
        if matches!(class, 0 | 2) {
            let length = if class == 0 { 24 } else { 48 };
            if result_size != 0 {
                write_u32(env, result_size, length)?;
            }
            if size < length {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            if info == 0 {
                return Err(status::ACCESS_VIOLATION.into());
            }
            let mut request = GetProcessInfoRequest {
                handle: process,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            let result = status::check(reply.header.error);
            if result.is_err() && size > length {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            result?;
            let mut bytes = vec![0; length as usize];
            if class == 0 {
                for (index, value) in [
                    reply.exit_code as u32,
                    target_pebs(env, &reply).0,
                    reply.affinity as u32 & PROCESSOR_MASK,
                    u32::from(reply.base_priority),
                    reply.pid,
                    reply.ppid,
                ]
                .into_iter()
                .enumerate()
                {
                    bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
            write_bytes(env, info, &bytes)?;
            if size > length {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            return Ok(());
        }
        if matches!(class, 7 | 21 | 26) && size != 4 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        if class != PROCESS_WOW64_INFORMATION {
            current_process(env, process)?;
        }
        if class == 3 {
            let length = if size == 44 { 44 } else { 48 };
            if result_size != 0 {
                write_u32(env, result_size, length)?;
            }
            if size < 44 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            let (reserved, committed) = crate::memory::usage(env);
            let mut bytes = [0u8; 48];
            for (offset, value) in [
                (0, reserved),
                (4, reserved),
                (12, committed),
                (16, committed),
                (36, committed),
                (40, committed),
                (44, committed),
            ] {
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            write_bytes(env, info, &bytes[..(size as usize).min(48)])?;
            if size != 44 && size != 48 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            return Ok(());
        }
        let bytes = match class {
            PROCESS_DEBUG_PORT => vec![0; 4],
            PROCESS_WOW64_INFORMATION => {
                let peb = if process == CURRENT_PROCESS {
                    if env.ext.try_get::<crate::process::Wow64>().is_some() {
                        env.sys.peb
                    } else {
                        0
                    }
                } else {
                    let mut request = GetProcessInfoRequest {
                        handle: process,
                        ..Default::default()
                    };
                    let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                    status::check(reply.header.error)?;
                    target_pebs(env, &reply).1
                };
                peb.to_le_bytes().to_vec()
            }
            21 => {
                let mut request = GetProcessInfoRequest {
                    handle: process,
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                status::check(reply.header.error)?;
                (reply.affinity as u32 & PROCESSOR_MASK)
                    .to_le_bytes()
                    .to_vec()
            }
            PROCESS_IMAGE_INFORMATION => {
                if size as usize != IMAGE_INFORMATION_SIZE {
                    return Err(status::INFO_LENGTH_MISMATCH.into());
                }
                let mut request = GetProcessInfoRequest {
                    handle: process,
                    ..Default::default()
                };
                let mut pe_info = vec![0u8; PE_IMAGE_INFO_SIZE];
                let (reply, _) = server::request(env, &mut request, &[], &mut pe_info)?;
                status::check(reply.header.error)?;
                image_information(&pe_info).to_vec()
            }
            class => {
                return Err(Error::Unsupported(format!(
                    "process information class {class}"
                )));
            }
        };
        if size as usize != bytes.len() {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        write_bytes(env, info, &bytes)?;
        if result_size != 0 {
            write_u32(env, result_size, bytes.len() as u32)?;
        }
        Ok(())
    })())
}

/// The process classes whose layout both architectures share.
const PLAIN_PROCESS_CLASSES: [u32; 7] = [4, PROCESS_DEFAULT_HARD_ERROR_MODE, 18, 22, 24, 31, 34];

/// NtQueryInformationProcess for [`PLAIN_PROCESS_CLASSES`].
pub(crate) fn query_process_plain<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[process, class, info, size, result_size] = args else {
        unreachable!()
    };
    let [process, class, size] = [process, class, size].map(|arg| arg as u32);
    status::finish((|| {
        if class == 18 {
            if result_size != 0 {
                write_u32(env, result_size, 2)?;
            }
            if size != 2 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            if info == 0 {
                return Err(status::ACCESS_VIOLATION.into());
            }
            let mut request = GetProcessInfoRequest {
                handle: process,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)?;
            write_bytes(env, info, &[0, reply.priority as u8])?;
            return Ok(());
        }
        if class == PROCESS_SESSION_INFORMATION {
            if result_size != 0 {
                write_u32(env, result_size, 4)?;
            }
            if size != 4 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            let mut request = GetProcessInfoRequest {
                handle: process,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)?;
            write_u32(env, info, reply.session_id)?;
            return Ok(());
        }
        if class == 4 {
            const LENGTH: u32 = 32;
            if result_size != 0 {
                write_u32(env, result_size, LENGTH)?;
            }
            if size < LENGTH {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            if info == 0 {
                return Err(status::ACCESS_VIOLATION.into());
            }
            let mut request = GetProcessInfoRequest {
                handle: process,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            let result = status::check(reply.header.error);
            if result.is_err() && size > LENGTH {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            result?;
            let mut bytes = [0; LENGTH as usize];
            bytes[..8].copy_from_slice(&reply.start_time.to_le_bytes());
            bytes[8..16].copy_from_slice(&reply.end_time.to_le_bytes());
            write_bytes(env, info, &bytes)?;
            if size > LENGTH {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            return Ok(());
        }
        if size != 4 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        current_process(env, process)?;
        let value = match class {
            34 => match env.ext().try_get::<ExecuteFlags>() {
                Some(flags) => flags.0,
                None => {
                    if env
                        .ext_mut()
                        .get_or_default::<crate::memory::Memory>()
                        .execute_readable
                    {
                        2u32
                    } else {
                        1u32
                    }
                }
            },
            22 => {
                let mut request = GetProcessInfoRequest {
                    handle: process,
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                status::check(reply.header.error)?;
                u32::from(reply.disable_boost)
            }
            31 => {
                let mut request = crate::protocol::GetProcessDebugInfoRequest {
                    handle: process,
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                if reply.header.error != 0xc000_0353 {
                    status::check(reply.header.error)?;
                }
                reply.debug_children as u32
            }
            PROCESS_DEFAULT_HARD_ERROR_MODE => {
                env.ext().try_get::<ErrorMode>().map_or(0, |mode| mode.0)
            }
            _ => return Err(status::INVALID_INFO_CLASS.into()),
        };
        write_u32(env, info, value)?;
        if result_size != 0 {
            write_u32(env, result_size, 4)?;
        }
        Ok(())
    })())
}

/// The process's hard error mode, which Wine's ntdll.so keeps in a global.
struct ErrorMode(u32);

/// NtSetInformationProcess(process, class, *info, size)
pub fn set_process(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[process, class, info, size] = args else {
        unreachable!()
    };
    if matches!(class, 12 | 18 | 22) {
        return set_process_plain(env, &[process, class, info, size].map(u64::from));
    }
    status::finish((|| match class {
        PROCESS_ACCESS_TOKEN => {
            if size != 8 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            let bytes = crate::object::read_bytes(env, info, 8)?;
            let token = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            let mut request = crate::protocol::SetProcessInfoRequest {
                handle: process,
                token,
                mask: 0x10,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)
        }
        34 => {
            if size != 4 {
                return Err(status::INVALID_PARAMETER.into());
            }
            if env
                .ext
                .try_get::<ExecuteFlags>()
                .is_some_and(|flags| flags.0 & 8 != 0)
            {
                return Err(0xc000_0022.into());
            }
            let flags = crate::object::read_u32(env, info)?;
            if !matches!(flags & 3, 1 | 2) {
                return Err(status::INVALID_PARAMETER.into());
            }
            crate::memory::set_execute(env, flags & 2 != 0)?;
            env.ext.insert(ExecuteFlags(flags));
            Ok(())
        }
        PROCESS_TLS_INFORMATION => set_process_tls(env, process, info, size),
        PROCESS_THREAD_STACK_ALLOCATION => {
            let stack = match size {
                12 => info,
                28 => info + 16,
                _ => return Err(status::INFO_LENGTH_MISMATCH.into()),
            };
            let reserve = crate::object::read_u32(env, stack)?;
            let zero_bits = crate::object::read_u32(env, stack + 4)?;
            let scratch = env
                .sys
                .services
                .guest_words
                .allocate(env.cpu, &mut env.sys.vm)
                .ok_or(status::NO_MEMORY)?;
            let scratch_addr = u32::try_from(scratch.address).map_err(|_| status::NO_MEMORY)?;
            scratch.set_limit(reserve);
            let result = crate::memory::allocate(
                env,
                &[
                    CURRENT_PROCESS,
                    scratch_addr,
                    zero_bits,
                    scratch_addr + 4,
                    crate::memory::MEM_RESERVE,
                    crate::memory::PAGE_READWRITE,
                ],
            );
            match result {
                Outcome::Return(status::SUCCESS) => {
                    write_u32(env, stack + 8, scratch.load())?;
                    Ok(())
                }
                Outcome::Return(code) => Err(code.into()),
                _ => unreachable!(),
            }
        }
        class => Err(Error::Unsupported(format!(
            "setting process information class {class}"
        ))),
    })())
}

/// NtSetInformationProcess for the classes both architectures share.
pub(crate) fn set_process_plain<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[process, class, info, size] = args else {
        unreachable!()
    };
    let [process, class, size] = [process, class, size].map(|arg| arg as u32);
    status::finish((|| match class {
        18 => {
            if size != 2 {
                return Err(status::INVALID_PARAMETER.into());
            }
            let mut bytes = [0; 2];
            env.load(info, &mut bytes)?;
            let mut request = crate::protocol::SetProcessInfoRequest {
                handle: process,
                priority: i32::from(bytes[1]),
                mask: 1,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)
        }
        22 => {
            if size != 4 {
                return Err(status::INVALID_PARAMETER.into());
            }
            let mut request = crate::protocol::SetProcessInfoRequest {
                handle: process,
                disable_boost: crate::object::read_u32(env, info)? as i32,
                mask: 4,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)
        }
        PROCESS_DEFAULT_HARD_ERROR_MODE => {
            if size != 4 {
                return Err(status::INVALID_PARAMETER.into());
            }
            let mode = crate::object::read_u32(env, info)?;
            env.ext_mut().insert(ErrorMode(mode));
            Ok(())
        }
        _ => Err(status::INVALID_INFO_CLASS.into()),
    })())
}

/// A caller-supplied TLS vector can omit the loader's capacity header.
/// PreviousCount still tells us how many slots were copied into it.
#[derive(Default)]
struct ReplacedTls(std::collections::HashMap<u32, (u32, u32)>);

pub(crate) fn forget_tls(ext: &mut adv_machine::Ext, teb: u32) {
    if let Some(vectors) = ext.try_get_mut::<ReplacedTls>() {
        vectors.0.remove(&teb);
    }
}

pub(crate) fn tls_capacity(env: &Env<'_>, teb: u32, vector: u32) -> Option<u32> {
    if let Some(capacity) = vector.checked_sub(8).and_then(|at| read_u32(env, at).ok())
        && capacity != 0
    {
        return Some(capacity);
    }
    let &(address, copied) = env.ext.try_get::<ReplacedTls>()?.0.get(&teb)?;
    (address == vector).then_some(copied)
}

/// ProcessTlsInformation replaces one static TLS slot (0) or the vector
/// itself (1). Each initialized thread consumes one THREAD_TLS_INFORMATION.
fn set_process_tls(env: &mut Env<'_>, process: u32, info: u32, size: u32) -> Result<(), Error> {
    use adv_machine::layout::teb;
    current_process(env, process)?;
    if size < 16 || info.checked_add(size).is_none() {
        return Err(status::INFO_LENGTH_MISMATCH.into());
    }
    let operation = read_u32(env, info + 4)?;
    let count = read_u32(env, info + 8)?;
    let index = read_u32(env, info + 12)?;
    if count == 0 || count > (size - 16) / 12 {
        return Err(status::INFO_LENGTH_MISMATCH.into());
    }
    if operation > 1 {
        return Err(status::INVALID_PARAMETER.into());
    }
    let bytes = index.checked_mul(4).ok_or(status::INVALID_PARAMETER)?;
    let tebs: Vec<_> = env.sys.active_contexts().map(|thread| thread.teb).collect();
    let mut record = info + 16;
    for teb in tebs {
        let vector = read_u32(env, teb + teb::TLS_POINTER)?;
        if vector == 0 {
            continue;
        }
        if read_u32(env, record)? != 0 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let replacement = read_u32(env, record + 4)?;
        let capacity = tls_capacity(env, teb, vector).ok_or(status::ACCESS_VIOLATION)?;
        let old = if operation == 0 {
            if index >= capacity {
                return Err(status::INVALID_PARAMETER.into());
            }
            let slot = vector.checked_add(bytes).ok_or(status::ACCESS_VIOLATION)?;
            let old = read_u32(env, slot)?;
            write_u32(env, slot, replacement)?;
            old
        } else {
            // For a vector replacement the index field is PreviousCount.
            if index > capacity {
                return Err(status::INVALID_PARAMETER.into());
            }
            let tid = read_u32(env, teb + teb::THREAD_ID)?;
            env.cpu
                .copy_memory(vector, replacement, bytes as usize)
                .map_err(|_| status::ACCESS_VIOLATION)?;
            write_u32(env, teb + teb::TLS_POINTER, replacement)?;
            env.ext
                .get_or_default::<ReplacedTls>()
                .0
                .insert(teb, (replacement, index));
            write_u32(env, record + 8, tid)?;
            vector
        };
        write_u32(env, record + 4, old)?;
        write_u32(env, record, 2)?;
        record += 12;
        if record == info + 16 + count * 12 {
            break;
        }
    }
    Ok(())
}

const THREAD_BASIC_INFORMATION: u32 = 0;
const THREAD_TIMES: u32 = 1;
const THREAD_PRIORITY: u32 = 2;
const THREAD_BASE_PRIORITY: u32 = 3;
const THREAD_AFFINITY_MASK: u32 = 4;
const THREAD_IMPERSONATION_TOKEN: u32 = 5;
const THREAD_ZERO_TLS_CELL: u32 = 10;
const THREAD_BASIC_INFORMATION_SIZE: usize = 28;
const THREAD_AM_I_LAST_THREAD: u32 = 12;
const GET_THREAD_INFO_FLAG_LAST: u32 = 0x04;

/// NtQueryInformationThread(thread, class, *info, size, *result_size)
pub fn query_thread(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[thread, class, info, size, result_size] = args else {
        unreachable!()
    };
    if matches!(class, 1 | 12 | 14 | 16 | 17) {
        return query_thread_plain(
            env,
            &[thread, class, info, size, result_size].map(u64::from),
        );
    }
    status::finish((|| {
        if class == 30 {
            let mut request = GetThreadInfoRequest {
                handle: thread,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)?;
            let mut bytes = [0; 12];
            bytes[..4].copy_from_slice(&(reply.affinity as u32 & PROCESSOR_MASK).to_le_bytes());
            let count = size.min(12);
            if info != 0 {
                write_bytes(env, info, &bytes[..count as usize])?;
            }
            if result_size != 0 {
                write_u32(env, result_size, count)?;
            }
            return Ok(());
        }
        if class == 38 {
            let mut bytes = vec![0; size.saturating_sub(8) as usize];
            let mut request = GetThreadInfoRequest {
                handle: thread,
                ..Default::default()
            };
            let (reply, count) = server::request(env, &mut request, &[], &mut bytes)?;
            let code = if info == 0 {
                0xc000_0023
            } else {
                reply.header.error
            };
            if result_size != 0 && matches!(code, 0 | 0xc000_0023) {
                write_u32(env, result_size, 8 + reply.desc_len)?;
            }
            status::check(code)?;
            write_u32(env, info, reply.desc_len | (reply.desc_len << 16))?;
            write_u32(env, info + 4, info + 8)?;
            write_bytes(env, info + 8, &bytes[..count])?;
            return Ok(());
        }
        if class == 6 {
            if size != 12 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            let selector = crate::object::read_u32(env, info)?;
            if selector >> 16 != 0 {
                return Err(0xc000_0001.into());
            }
            let mut request = GetThreadInfoRequest {
                handle: thread,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)?;
            let state = env
                .cpu
                .capture_architecture()
                .map_err(|error| Error::Unsupported(error.to_string()))?;
            let selector = selector as u16 | 3;
            let (base, limit, access, granularity) = if selector == 3 {
                (0u32, 0u32, 0u32, 0u32)
            } else if selector == state.selectors[1] | 3 {
                (0, 0xfffff, 0xfa, 0xc)
            } else if selector == state.selectors[3] | 3 {
                (0, 0xfffff, 0xf2, 0xc)
            } else if selector == state.selectors[4] | 3 {
                (reply.teb as u32, 0xfff, 0xf2, 0x4)
            } else {
                return Err(0xc000_0001.into());
            };
            let low = (limit & 0xffff) | (base << 16);
            let high = ((base >> 16) & 0xff)
                | (access << 8)
                | (limit & 0xf0000)
                | (granularity << 20)
                | (base & 0xff000000);
            write_u32(env, info + 4, low)?;
            write_u32(env, info + 8, high)?;
            if result_size != 0 {
                write_u32(env, result_size, 8)?;
            }
            return Ok(());
        }
        if class == 9 {
            let mut request = GetThreadInfoRequest {
                handle: thread,
                access: 0x40,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)?;
            let count = size.min(4);
            if info != 0 {
                let entry = (reply.entry_point as u32).to_le_bytes();
                write_bytes(env, info, &entry[..count as usize])?;
            }
            if result_size != 0 {
                write_u32(env, result_size, count)?;
            }
            return Ok(());
        }
        match class {
            7 | 8 | 10 | 11 | 15 => return Err(status::NOT_IMPLEMENTED.into()),
            13 => return Err(status::INVALID_INFO_CLASS.into()),
            THREAD_PRIORITY | THREAD_BASE_PRIORITY | THREAD_IMPERSONATION_TOKEN => {
                return Err(status::NOT_IMPLEMENTED.into());
            }
            THREAD_BASIC_INFORMATION | THREAD_AFFINITY_MASK => {}
            class => {
                return Err(Error::Unsupported(format!(
                    "thread information class {class}"
                )));
            }
        }
        let mut request = GetThreadInfoRequest {
            handle: thread,
            access: if class == THREAD_AFFINITY_MASK {
                0x40
            } else {
                0
            },
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        if class == THREAD_AFFINITY_MASK {
            let affinity = reply.affinity as u32 & PROCESSOR_MASK;
            let count = size.min(4);
            if info != 0 {
                write_bytes(env, info, &affinity.to_le_bytes()[..count as usize])?;
            }
            if result_size != 0 {
                write_u32(env, result_size, count)?;
            }
            return Ok(());
        }
        // ExitStatus, TebBaseAddress, ClientId, AffinityMask, Priority and
        // BasePriority.
        let fields = [
            reply.exit_code as u32,
            reply.teb as u32,
            reply.pid,
            reply.tid,
            reply.affinity as u32 & PROCESSOR_MASK,
            reply.priority as u32,
            reply.base_priority as u32,
        ];
        let bytes: Vec<u8> = fields
            .iter()
            .flat_map(|field| field.to_le_bytes())
            .collect();
        let count = (size as usize).min(THREAD_BASIC_INFORMATION_SIZE);
        if info != 0 {
            write_bytes(env, info, &bytes[..count])?;
        }
        if result_size != 0 {
            write_u32(env, result_size, count as u32)?;
        }
        Ok(())
    })())
}

/// NtQueryInformationThread for the classes both architectures share.
pub(crate) fn query_thread_plain<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[thread, class, info, size, result_size] = args else {
        unreachable!()
    };
    let [thread, class, size] = [thread, class, size].map(|arg| arg as u32);
    status::finish((|| {
        if matches!(class, 14 | 16 | 17) {
            if class == 14 && size != 4 || class == 16 && size != 4 || class == 17 && size != 1 {
                return Err(status::INFO_LENGTH_MISMATCH.into());
            }
            if class == 16 {
                if info == 0 {
                    return Err(0xc000_0022.into());
                }
                write_u32(env, info, 0)?;
            } else {
                let mut request = GetThreadInfoRequest {
                    handle: thread,
                    access: if class == 17 { 0x40 } else { 0 },
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                status::check(reply.header.error)?;
                let value = match class {
                    14 => u32::from(reply.flags & 8 != 0),
                    _ => u32::from(reply.flags & 1 != 0),
                };
                let count = size.min(if class == 17 { 1 } else { 4 });
                if info != 0 {
                    write_bytes(env, info, &value.to_le_bytes()[..count as usize])?;
                }
            }
            if result_size != 0 {
                write_u32(env, result_size, size.min(if class == 17 { 1 } else { 4 }))?;
            }
            return Ok(());
        }
        if class == THREAD_TIMES {
            let mut request = crate::protocol::GetThreadTimesRequest {
                handle: thread,
                ..Default::default()
            };
            let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
            status::check(reply.header.error)?;
            // Guest threads have no Unix thread whose CPU times Wine can query.
            let mut bytes = [0; 32];
            bytes[..8].copy_from_slice(&reply.creation_time.to_le_bytes());
            bytes[8..16].copy_from_slice(&reply.exit_time.to_le_bytes());
            let count = (size as usize).min(bytes.len());
            if info != 0 {
                write_bytes(env, info, &bytes[..count])?;
            }
            if result_size != 0 {
                write_u32(env, result_size, count as u32)?;
            }
            return Ok(());
        }
        if class != THREAD_AM_I_LAST_THREAD {
            return Err(status::INVALID_INFO_CLASS.into());
        }
        let mut request = GetThreadInfoRequest {
            handle: thread,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        if size != 4 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        let last = u32::from(reply.flags & GET_THREAD_INFO_FLAG_LAST != 0);
        write_u32(env, info, last)?;
        if result_size != 0 {
            write_u32(env, result_size, 4)?;
        }
        Ok(())
    })())
}

/// NtGetNextThread(process, thread, access, attributes, flags, *handle)
pub fn next_thread<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[process, last, access, attributes, flags, handle] = args else {
        unreachable!()
    };
    let [process, last, access, attributes, flags] =
        [process, last, access, attributes, flags].map(|arg| arg as u32);
    status::finish((|| {
        let mut request = GetNextThreadRequest {
            process,
            last,
            access,
            attributes,
            flags,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        let next = if reply.header.error == status::SUCCESS {
            reply.handle
        } else {
            0
        };
        write_handle(env, handle, next)?;
        status::check(reply.header.error)
    })())
}

/// The flags of the OBJECT_ATTRIBUTES at `attributes`, which opening by a
/// client ID takes nothing else from.
fn object_flags(env: &impl Host, attributes: u64) -> Result<u32, status::Status> {
    if attributes == 0 {
        return Ok(0);
    }
    read_u32(env, attributes + 3 * env.pointer())
}

/// NtOpenProcess(*handle, access, *attributes, *client_id)
pub fn open_process<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes, id] = args else {
        unreachable!()
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let attributes = object_flags(env, attributes)?;
        let mut request = crate::protocol::OpenProcessRequest {
            pid: crate::object::read_u32(env, id)?,
            access: access as u32,
            attributes,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)?;
        write_handle(env, handle, reply.handle)?;
        Ok(())
    })())
}

/// NtOpenThread(*handle, access, *attributes, *client_id)
pub fn open_thread<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[handle, access, attributes, id] = args else {
        unreachable!()
    };
    status::finish((|| {
        write_handle(env, handle, 0)?;
        let attributes = object_flags(env, attributes)?;
        let mut request = crate::protocol::OpenThreadRequest {
            tid: crate::object::read_u32(env, id + env.pointer())?,
            access: access as u32,
            attributes,
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        write_handle(env, handle, reply.handle)?;
        status::check(reply.header.error)
    })())
}

/// Resolve a real handle for this machine's process, preserving invalid-handle failures.
pub fn current_process(env: &mut impl Caller, handle: u32) -> Result<(), Error> {
    let pid = env.services().pid;
    resolve_process(env, pid, handle)
}

/// Makes a request with no data either way.
pub(crate) fn ask<R: crate::protocol::Request>(
    env: &mut impl Caller,
    request: &mut R,
) -> Result<R::Reply, Error> {
    server::request(env, request, &[], &mut []).map(|(reply, _)| reply)
}

pub(crate) fn resolve_process(
    client: &mut impl Caller,
    pid: u32,
    handle: u32,
) -> Result<(), Error> {
    if process_id(client, pid, handle, false)? != pid {
        return Err(status::NOT_SUPPORTED.into());
    }
    Ok(())
}

pub(crate) fn process_id(
    client: &mut impl Caller,
    pid: u32,
    handle: u32,
    require_query: bool,
) -> Result<u32, Error> {
    if handle == CURRENT_PROCESS {
        return Ok(pid);
    }
    let mut request = GetProcessInfoRequest {
        handle,
        ..Default::default()
    };
    let mut reply = ask(client, &mut request)?;
    if !require_query && reply.header.error == 0xc000_0022 {
        // Operation rights need not include query rights.
        let mut duplicate = crate::protocol::DupHandleRequest {
            src_process: CURRENT_PROCESS,
            src_handle: handle,
            dst_process: CURRENT_PROCESS,
            access: 0x1000,
            ..Default::default()
        };
        let duplicate = ask(client, &mut duplicate)?;
        status::check(duplicate.header.error)?;
        request.handle = duplicate.handle;
        let result = ask(client, &mut request);
        server::close(client, duplicate.handle)?;
        reply = result?;
    }
    status::check(reply.header.error)?;
    Ok(reply.pid)
}

/// NtSetInformationThread(thread, class, *info, size)
pub fn set_thread(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[thread, class, info, size] = args else {
        unreachable!()
    };
    if matches!(class, 2 | 3 | 13 | 14 | 17) {
        return set_thread_plain(env, &[thread, class, info, size].map(u64::from));
    }
    status::finish((|| {
        let mut request = crate::protocol::SetThreadInfoRequest {
            handle: thread,
            ..Default::default()
        };
        let mut description = Vec::new();
        match class {
            0 | 1 | 6 | 7 | 8 | 11 | 12 | 15 => return Err(status::NOT_IMPLEMENTED.into()),
            4 | 5 | 9 => {
                if size != 4 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let value = crate::object::read_u32(env, info)?;
                match class {
                    4 => {
                        request.affinity = u64::from(value & PROCESSOR_MASK);
                        request.mask = 4;
                        if request.affinity == 0 {
                            return Err(status::INVALID_PARAMETER.into());
                        }
                    }
                    5 => {
                        request.token = value;
                        request.mask = 8;
                    }
                    9 => {
                        request.entry_point = u64::from(value);
                        request.mask = 0x10;
                    }
                    _ => unreachable!(),
                }
            }
            THREAD_ZERO_TLS_CELL => {
                if thread != crate::thread::CURRENT_THREAD {
                    return Err(status::NOT_IMPLEMENTED.into());
                }
                if size != 4 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let index = crate::object::read_u32(env, info)?;
                if index >= 1088 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let tebs: Vec<u32> = env
                    .sys
                    .active_contexts()
                    .map(|context| context.teb)
                    .collect();
                for teb in tebs {
                    let slot = if index < 64 {
                        teb + 0xe10 + index * 4
                    } else {
                        let expansion = crate::object::read_u32(env, teb + 0xf94)?;
                        if expansion == 0 {
                            continue;
                        }
                        expansion + (index - 64) * 4
                    };
                    write_u32(env, slot, 0)?;
                }
                return Ok(());
            }
            30 => {
                if size != 12 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                if info == 0 {
                    return Err(status::ACCESS_VIOLATION.into());
                }
                let value = crate::object::read_u32(env, info)?;
                if value == 0
                    || value & !PROCESSOR_MASK != 0
                    || crate::object::read_u32(env, info + 4)? != 0
                    || crate::object::read_u32(env, info + 8)? != 0
                {
                    return Err(status::INVALID_PARAMETER.into());
                }
                request.affinity = u64::from(value);
                request.mask = 4;
            }
            38 => {
                if size != 8 {
                    return Err(status::INFO_LENGTH_MISMATCH.into());
                }
                description = crate::object::read_unicode_string(env, info)?
                    .iter()
                    .flat_map(|unit| unit.to_le_bytes())
                    .collect();
                request.mask = 0x20;
            }
            THREAD_WINE_NATIVE_THREAD_NAME => {
                if size != 8 {
                    return Err(status::INFO_LENGTH_MISMATCH.into());
                }
                let mut query = GetThreadInfoRequest {
                    handle: thread,
                    access: 0,
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut query, &[], &mut [])?;
                if reply.header.error == 0 && reply.pid == env.sys.pid {
                    let length = crate::object::read_u32(env, info)? & 0xffff;
                    let buffer = crate::object::read_u32(env, info + 4)?;
                    let byte_len = (length & !1) as usize;
                    if byte_len != 0 {
                        let mut bytes = vec![0; byte_len];
                        env.cpu
                            .read(buffer, &mut bytes)
                            .map_err(|_| status::ACCESS_VIOLATION)?;
                        let units: Vec<u16> = bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|&pair| u16::from_le_bytes(pair))
                            .collect();
                        let name = String::from_utf16_lossy(&units);
                        if !name.is_empty()
                            && let Some(ctx) =
                                env.sys.contexts.iter_mut().find(|c| c.tid == reply.tid)
                        {
                            ctx.name = name;
                        }
                    }
                }
                return Ok(());
            }
            class => {
                return Err(Error::Unsupported(format!(
                    "setting thread information class {class}"
                )));
            }
        }
        let (reply, _) = server::request(env, &mut request, &[&description], &mut [])?;
        status::check(reply.header.error)
    })())
}

/// NtSetInformationThread for the classes both architectures share.
pub(crate) fn set_thread_plain<H: Host>(env: &mut H, args: &[u64]) -> Reply<H> {
    let &[thread, class, info, size] = args else {
        unreachable!()
    };
    let [thread, class, size] = [thread, class, size].map(|arg| arg as u32);
    status::finish((|| {
        let mut request = crate::protocol::SetThreadInfoRequest {
            handle: thread,
            ..Default::default()
        };
        match class {
            2 | 3 | 14 => {
                if size != 4 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let value = read_u32(env, info)? as i32;
                match class {
                    2 => {
                        request.priority = value;
                        request.mask = 1;
                    }
                    3 => {
                        request.base_priority = value;
                        request.mask = 2;
                    }
                    _ => {
                        request.disable_boost = value;
                        request.mask = 0x80;
                    }
                }
            }
            17 => {
                if size != 0 {
                    return Err(status::INFO_LENGTH_MISMATCH.into());
                }
                request.mask = 0x40;
            }
            13 => {
                if size != 4 {
                    return Err(status::INFO_LENGTH_MISMATCH.into());
                }
                if crate::object::read_u32(env, info)? > 32 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                return Ok(());
            }
            _ => return Err(status::INVALID_INFO_CLASS.into()),
        }
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        status::check(reply.header.error)
    })())
}

struct ExecuteFlags(u32);

/// NtGetNextProcess(process, access, attributes, flags, *handle)
pub fn next_process(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    status::finish((|| {
        let mut request = crate::protocol::GetNextProcessRequest {
            last: args[0],
            access: args[1],
            attributes: args[2],
            flags: args[3],
            ..Default::default()
        };
        let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
        write_u32(
            env,
            args[4],
            if reply.header.error == 0 {
                reply.handle
            } else {
                0
            },
        )?;
        status::check(reply.header.error)
    })())
}

/// NtWow64QueryInformationProcess64 returns Wine's 64-bit basic record.
pub fn query_process64(env: &mut Env<'_>, args: &[u32]) -> Outcome {
    let &[process, class, info, size, returned] = args else {
        unreachable!()
    };
    if class != 0 {
        return Outcome::Return(status::NOT_IMPLEMENTED);
    }
    status::finish((|| {
        let mut len = 48;
        let mut result = status::INFO_LENGTH_MISMATCH;
        if size >= 48 {
            if info == 0 {
                result = status::ACCESS_VIOLATION;
                len = 0;
            } else {
                let mut request = GetProcessInfoRequest {
                    handle: process,
                    ..Default::default()
                };
                let (reply, _) = server::request(env, &mut request, &[], &mut [])?;
                result = reply.header.error;
                if result == 0 {
                    let mut data = [0; 48];
                    data[..4].copy_from_slice(&reply.exit_code.to_le_bytes());
                    data[8..16].copy_from_slice(&u64::from(reply.peb as u32).to_le_bytes());
                    data[16..24].copy_from_slice(
                        &(reply.affinity & u64::from(PROCESSOR_MASK)).to_le_bytes(),
                    );
                    data[24..28].copy_from_slice(&u32::from(reply.base_priority).to_le_bytes());
                    data[32..40].copy_from_slice(&u64::from(reply.pid).to_le_bytes());
                    data[40..48].copy_from_slice(&u64::from(reply.ppid).to_le_bytes());
                    write_bytes(env, info, &data)?;
                }
            }
            if size > 48 {
                result = status::INFO_LENGTH_MISMATCH;
            }
        }
        if returned != 0 {
            write_u32(env, returned, len)?;
        }
        status::check(result)
    })())
}

// spec: NT-PROC-2
#[test]
fn basic_and_wow64_queries_return_the_initialized_i386_peb() {
    let x86 = server::MACHINE_I386;
    let amd64 = crate::section::MACHINE_AMD64;
    assert_eq!(process_pebs(false, None, x86, 0x70000), (0x70000, 0));
    assert_eq!(process_pebs(true, None, x86, 0x70000), (0x71000, 0x71000));
    assert_eq!(process_pebs(true, None, x86, 0), (0, 0));
    assert_eq!(process_pebs(true, None, amd64, 0x1_0007_0000), (0, 0));
    assert_eq!(
        process_pebs(true, Some(0x71000), amd64, 0x70000),
        (0x71000, 0x71000)
    );
}
