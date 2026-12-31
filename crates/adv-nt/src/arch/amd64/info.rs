//! Native information classes containing pointers, handles or affinity masks.
use super::*;
use crate::protocol::*;
use adv_cpu::{PROCESSOR_MASK, PROCESSORS};

fn result(
    process: &mut Process64,
    mem: &mut SparseMemory,
    at: u64,
    len: u32,
    returned: u64,
    data: &[u8],
) -> Result<(), Error> {
    if returned != 0 {
        process.write_guest(mem, returned, &(data.len() as u32).to_le_bytes())?;
    }
    if (len as usize) < data.len() {
        return Err(status::INFO_LENGTH_MISMATCH.into());
    }
    Ok(process.write_guest(mem, at, data)?)
}

pub(super) fn clock(
    process: &mut Process64,
    env: &mut Env<'_>,
    machine: &mut Machine64,
    name: &str,
    a: &Args,
) -> Result<Action, Error> {
    let qpc = name == "NtQueryPerformanceCounter";
    let counter = a[0];
    let frequency = if qpc { a[1] } else { 0 };
    if qpc && (counter | frequency) & 3 != 0 {
        return Err(0x8000_0002.into());
    }
    let mem = &mut machine.vm.memory;
    output(mem, counter, 8)?;
    if frequency != 0 {
        output(mem, frequency, 8)?;
    }
    let sample = move |env: &mut Env<'_>| {
        if qpc {
            crate::system::performance_counter(env)
        } else {
            env.sys.clock.system_time()
        }
    };
    let hz = crate::system::TICKS_PER_SECOND.to_le_bytes();
    if let Outcome::Block {
        wait,
        then,
        allow_time_skip,
    } = adv_machine::clock::poll_clock(env, |_, _| Outcome::Return(0))
    {
        // The caller must observe the wake time, including a skipped tick.
        return Ok(Action::Wait(
            wait,
            Box::new(move |env, resume| {
                let outcome = then(env, resume);
                let mut writes = vec![(counter, sample(env).to_le_bytes().to_vec())];
                if frequency != 0 {
                    writes.push((frequency, hz.to_vec()));
                }
                bridge::defer_writes(env, writes);
                outcome
            }),
            allow_time_skip,
        ));
    }
    process.write_guest(mem, counter, &sample(env).to_le_bytes())?;
    if frequency != 0 {
        process.write_guest(mem, frequency, &hz)?;
    }
    machine.state.regs[0] = 0;
    Ok(Action::Resume)
}

pub(super) fn service(
    process: &mut Process64,
    env: &mut Env<'_>,
    vm: &mut adv_machine::amd64::Vm64,
    number: usize,
    a: &[u64],
) -> Result<(), Error> {
    let name = SYSCALLS[number].0;
    if name == "NtQueryInformationProcess" && a[1] as u32 == 3 {
        resolve_process(env, process.pid, a[0] as u32)?;
        // VM_COUNTERS_EX adds PrivateUsage to VM_COUNTERS. As on Win32,
        // use guest commitments for working set and pagefile usage.
        let (reserved, committed) = vm.usage();
        let counters = [
            reserved, reserved, 0, committed, committed, 0, 0, 0, 0, committed, committed,
            committed,
        ]
        .map(u64::to_le_bytes);
        let len = a[3] as u32;
        let size = if len == 88 { 88 } else { 96 };
        result(
            process,
            &mut vm.memory,
            a[2],
            len,
            a[4],
            &counters.as_flattened()[..size],
        )?;
        if len as usize != size {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        return Ok(());
    }
    let mem = &mut vm.memory;
    let shared =
        |process: &mut Process64, env: &mut Env<'_>, mem: &mut SparseMemory| match bridge::call(
            process, env, mem, number, a,
        )? {
            Outcome::Return(code) => status::check(code),
            Outcome::Fail(reason) => Err(Error::Unsupported(reason)),
            _ => Err(status::NOT_SUPPORTED.into()),
        };
    let (handle, class) = (a[0] as u32, a[1] as u32);
    if name == "NtQuerySystemInformation" {
        let mut data = [0u8; 64];
        let size = match handle {
            0 | 62 => {
                let pages = crate::system::physical_pages();
                let fields = [0u32, 0, 4096, pages, 1, pages + 1, 65536];
                data[..28].copy_from_slice(fields.map(u32::to_le_bytes).as_flattened());
                data[32..40].copy_from_slice(&65536u64.to_le_bytes());
                data[40..48].copy_from_slice(&(adv_machine::amd64::USER_END - 1).to_le_bytes());
                data[48..56].copy_from_slice(&u64::from(PROCESSOR_MASK).to_le_bytes());
                data[56] = PROCESSORS as u8;
                64
            }
            1 | 63 => {
                shared(process, env, mem)?;
                return Ok(process.write_guest(mem, a[1], &9u16.to_le_bytes())?);
            }
            3 => {
                let now = env.sys.clock.system_time();
                let boot = now.saturating_sub(crate::system::performance_counter(env));
                data[..8].copy_from_slice(&boot.to_le_bytes());
                data[8..16].copy_from_slice(&now.to_le_bytes());
                data[16..24]
                    .copy_from_slice(&read::<8>(mem, u64::from(crate::kuser::ADDRESS) + 32)?);
                if a[2] as u32 > 48 {
                    return Err(status::INFO_LENGTH_MISMATCH.into());
                }
                a[2] as u32 as usize
            }
            5 | 57 => {
                let (bytes, length, code) =
                    crate::system::process_list(env, handle, a[1], a[2] as u32, true)?;
                if !bytes.is_empty() {
                    process.write_guest(mem, a[1], &bytes)?;
                }
                if a[3] != 0 {
                    process.write_guest(mem, a[3], &length.to_le_bytes())?;
                }
                return status::check(code);
            }
            73 => {
                let bytes = crate::system::logical_processors(false, true, u32::MAX);
                return result(process, mem, a[1], a[2] as u32, a[3], &bytes);
            }
            2 | 8 | 21 | 23 | 28 | 35 | 37 | 44 | 58 | 76 | 83 | 102 | 103 | 105 | 149 | 154
            | 175 | 206 | 250 | 1000 => return shared(process, env, mem),
            _ => return Err(status::INVALID_INFO_CLASS.into()),
        };
        return result(process, mem, a[1], a[2] as u32, a[3], &data[..size]);
    }
    if name == "NtQuerySystemInformationEx" {
        let (query, query_len, info, info_len, returned) =
            (a[1], a[2] as u32, a[3], a[4] as u32, a[5]);
        return match handle {
            107 => {
                if query == 0 || query_len < 4 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let relation = word(mem, query)?;
                let bytes = crate::system::logical_processors(true, true, relation);
                result(process, mem, info, info_len, returned, &bytes)
            }
            175 => {
                if query == 0 || query_len < 8 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let target = wide(mem, query)? as u32;
                if target != 0 {
                    crate::information::current_process(env, target)?;
                }
                let length = PROCESSORS * 32;
                if info_len >= length && info == 0 {
                    return Err(ACCESS_VIOLATION.into());
                }
                if returned != 0 {
                    process.write_guest(mem, returned, &length.to_le_bytes())?;
                }
                if info_len < length {
                    return Err(status::BUFFER_TOO_SMALL.into());
                }
                let mut bytes = vec![0; length as usize];
                for index in 0..PROCESSORS {
                    let entry = &mut bytes[index as usize * 32..];
                    entry[..4].copy_from_slice(&32u32.to_le_bytes());
                    entry[8..12].copy_from_slice(&(0x100 + index).to_le_bytes());
                    entry[14] = index as u8;
                    entry[15] = index as u8;
                }
                Ok(process.write_guest(mem, info, &bytes)?)
            }
            83 => {
                if query == 0 || query_len < 2 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                if u16::from_le_bytes(read::<2>(mem, query)?) != 0 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let length = PROCESSORS * 8;
                if returned != 0 {
                    process.write_guest(mem, returned, &length.to_le_bytes())?;
                }
                if info_len < length {
                    return Err(status::BUFFER_TOO_SMALL.into());
                }
                Ok(process.write_guest(mem, info, &vec![0; length as usize])?)
            }
            181 => {
                if query == 0 || query_len < 8 {
                    return Err(status::INVALID_PARAMETER.into());
                }
                let target = wide(mem, query)? as u32;
                let mut machine = 0;
                if target != 0 {
                    let r = env.request(&mut GetProcessInfoRequest {
                        handle: target,
                        ..Default::default()
                    })?;
                    status::check(r.header.error)?;
                    machine = r.machine;
                }
                let machines = [crate::section::MACHINE_AMD64, server::MACHINE_I386];
                let mut bytes = vec![0u8; 4 * (machines.len() + 1)];
                for (index, &supported) in machines.iter().enumerate() {
                    let mut entry = u32::from(supported) | (1 << 17);
                    if index == 0 {
                        entry |= (1 << 16) | (1 << 18);
                    }
                    if supported == machine {
                        entry |= 1 << 19;
                    }
                    bytes[4 * index..4 * index + 4].copy_from_slice(&entry.to_le_bytes());
                }
                if returned != 0 {
                    process.write_guest(mem, returned, &(bytes.len() as u32).to_le_bytes())?;
                }
                if (info_len as usize) < bytes.len() {
                    return Err(status::BUFFER_TOO_SMALL.into());
                }
                Ok(process.write_guest(mem, info, &bytes)?)
            }
            _ => Err(Error::Unsupported(format!(
                "extended system information class {handle}"
            ))),
        };
    }
    let (at, len) = (a[2], a[3] as u32);
    if name == "NtSetInformationThread" && matches!(class, 4 | 5 | 9 | 38) {
        if class == 38 && len != 16 {
            return Err(status::INFO_LENGTH_MISMATCH.into());
        }
        if class != 38 && len != 8 {
            return Err(status::INVALID_PARAMETER.into());
        }
        let value = wide(mem, at)?;
        let mut req = SetThreadInfoRequest {
            handle,
            ..Default::default()
        };
        let mut desc = Vec::new();
        match class {
            4 => {
                req.mask = 4;
                req.affinity = value & u64::from(PROCESSOR_MASK);
                if req.affinity == 0 {
                    return Err(status::INVALID_PARAMETER.into());
                }
            }
            5 => {
                req.mask = 8;
                req.token = value as u32;
            }
            9 => {
                req.mask = 16;
                req.entry_point = value;
            }
            _ => {
                req.mask = 0x20;
                let p = wide(mem, at + 8)?;
                desc.resize(value as u16 as usize, 0);
                mem.read(p, &mut desc).map_err(|_| ACCESS_VIOLATION)?;
            }
        }
        return status::check(
            server::request(env, &mut req, &[&desc], &mut [])?
                .0
                .header
                .error,
        );
    }
    let mut data = [0; 48];
    let size = match name {
        "NtQueryInformationProcess" if matches!(class, 27 | 43) => {
            let mut bytes = vec![0; len.saturating_sub(18).min(65536) as usize];
            let mut request = GetProcessImageNameRequest {
                handle,
                win32: i32::from(class == 43),
                ..Default::default()
            };
            let (reply, n) = server::request(env, &mut request, &[], &mut bytes)?;
            let code = match reply.header.error {
                status::BUFFER_TOO_SMALL => status::INFO_LENGTH_MISMATCH,
                other => other,
            };
            return counted(process, mem, a, reply.len, &bytes[..n], code, true);
        }
        "NtQueryInformationProcess" if class == 37 => {
            resolve_process(env, process.pid, handle)?;
            let base = process.image_base;
            let view = process
                .images
                .view(base)
                .ok_or(status::INVALID_IMAGE_FORMAT)?;
            let nt = base.0 + u64::from(word(mem, base.0 + 0x3c)?);
            let headers = read::<112>(mem, nt)?;
            let optional = &headers[24..];
            let mut image = [0; 64];
            image[..8].copy_from_slice(&view.entry.0.to_le_bytes());
            image[16..24].copy_from_slice(&view.stack_reserve.to_le_bytes());
            image[24..32].copy_from_slice(&view.stack_commit.to_le_bytes());
            image[32..34].copy_from_slice(&view.subsystem.to_le_bytes());
            image[36..38].copy_from_slice(&optional[50..52]); // Subsystem minor, major
            image[38..40].copy_from_slice(&optional[48..50]);
            image[40..44].copy_from_slice(&optional[40..44]); // OS major, minor
            image[44..46].copy_from_slice(&headers[22..24]);
            image[46..48].copy_from_slice(&optional[70..72]);
            image[48..50].copy_from_slice(&headers[4..6]);
            image[50] = u8::from(optional[4..8] != [0; 4]);
            image[51] = u8::from(view.il_only) << 1; // ComPlusILOnly
            image[60..64].copy_from_slice(&optional[64..68]);
            return result(process, mem, at, len, a[4], &image);
        }
        "NtQueryInformationProcess" if matches!(class, 0 | 7 | 21 | 26) => {
            let r = env.request(&mut GetProcessInfoRequest {
                handle,
                ..Default::default()
            })?;
            status::check(r.header.error)?;
            if class == 0 {
                data[..4].copy_from_slice(&r.exit_code.to_le_bytes());
                data[8..16].copy_from_slice(&r.peb.to_le_bytes());
                data[16..24]
                    .copy_from_slice(&(r.affinity & u64::from(PROCESSOR_MASK)).to_le_bytes());
                data[24..28].copy_from_slice(&u32::from(r.base_priority).to_le_bytes());
                data[32..40].copy_from_slice(&u64::from(r.pid).to_le_bytes());
                data[40..].copy_from_slice(&u64::from(r.ppid).to_le_bytes());
                48
            } else {
                let value = match class {
                    21 => r.affinity & u64::from(PROCESSOR_MASK),
                    26 if r.machine == server::MACHINE_I386 => r.peb + 4096,
                    _ => 0,
                };
                data[..8].copy_from_slice(&value.to_le_bytes());
                8
            }
        }
        "NtQueryInformationThread" if matches!(class, 0 | 9 | 30 | 35 | 38) => {
            if class == 35 {
                if len != 4 {
                    return Err(status::INFO_LENGTH_MISMATCH.into());
                }
                output(mem, at, 4)?;
            }
            let mut desc = vec![
                0;
                if class == 38 {
                    len.saturating_sub(16).min(65536) as usize
                } else {
                    0
                }
            ];
            let (r, n) = server::request(
                env,
                &mut GetThreadInfoRequest {
                    handle,
                    access: if class == 9 { 0x40 } else { 0 },
                    ..Default::default()
                },
                &[],
                &mut desc,
            )?;
            if class == 38 {
                return counted(
                    process,
                    mem,
                    a,
                    r.desc_len,
                    &desc[..n],
                    r.header.error,
                    false,
                );
            }
            status::check(r.header.error)?;
            let affinity = r.affinity & u64::from(PROCESSOR_MASK);
            match class {
                0 => {
                    data[..4].copy_from_slice(&r.exit_code.to_le_bytes());
                    data[8..16].copy_from_slice(&r.teb.to_le_bytes());
                    data[16..24].copy_from_slice(&u64::from(r.pid).to_le_bytes());
                    data[24..32].copy_from_slice(&u64::from(r.tid).to_le_bytes());
                    data[32..40].copy_from_slice(&affinity.to_le_bytes());
                    data[40..44].copy_from_slice(&r.priority.to_le_bytes());
                    data[44..].copy_from_slice(&r.base_priority.to_le_bytes());
                    48
                }
                9 => {
                    data[..8].copy_from_slice(&r.entry_point.to_le_bytes());
                    8
                }
                30 => {
                    data[..8].copy_from_slice(&affinity.to_le_bytes());
                    16
                }
                _ => return Ok(process.write_guest(mem, at, &r.suspend_count.to_le_bytes())?),
            }
        }
        "NtQueryObject" if class == 1 => {
            let mut bytes = vec![0; len.saturating_sub(18).min(65536) as usize];
            let (r, n) = server::request(
                env,
                &mut GetObjectNameRequest {
                    handle,
                    ..Default::default()
                },
                &[],
                &mut bytes,
            )?;
            return counted(process, mem, a, r.total, &bytes[..n], r.header.error, true);
        }
        "NtQueryObject" if class == 2 => {
            let mut wire = [0; 108];
            let (r, _) = server::request(
                env,
                &mut GetObjectTypeRequest {
                    handle,
                    ..Default::default()
                },
                &[],
                &mut wire,
            )?;
            status::check(r.header.error)?;
            let mut narrow = [0; 164];
            let used = crate::object::write_object_type_entry(&wire, 0, &mut narrow) as usize;
            let mut bytes = vec![0; used + 8];
            bytes[..4].copy_from_slice(&narrow[..4]);
            bytes[8..16].copy_from_slice(&at.wrapping_add(104).to_le_bytes());
            bytes[16..].copy_from_slice(&narrow[8..used]);
            return result(process, mem, at, len, a[4], &bytes);
        }
        "NtQueryInformationToken" if matches!(class, 1 | 2 | 4 | 5 | 6 | 19 | 25 | 28) => {
            return token(process, env, mem, a);
        }
        "NtQueryInformationToken" if matches!(class, 3 | 8 | 9 | 12 | 18 | 20) => {
            return shared(process, env, mem);
        }
        "NtQueryObject" if matches!(class, 0 | 4) => return shared(process, env, mem),
        "NtQueryInformationThread" if matches!(class, 1 | 12 | 14 | 16 | 17) => {
            return shared(process, env, mem);
        }
        "NtQueryInformationProcess" if matches!(class, 4 | 12 | 18 | 22 | 24 | 31 | 34) => {
            return shared(process, env, mem);
        }
        "NtSetInformationProcess" if matches!(class, 12 | 18 | 22) => {
            return shared(process, env, mem);
        }
        "NtSetInformationThread" if matches!(class, 2 | 3 | 13 | 14 | 17) => {
            return shared(process, env, mem);
        }
        _ => return Err(status::INVALID_INFO_CLASS.into()),
    };
    if name == "NtQueryInformationThread" && matches!(class, 0 | 9 | 30) {
        let copied = size.min(len as usize);
        if at != 0 {
            process.write_guest(mem, at, &data[..copied])?;
        }
        if a[4] != 0 {
            process.write_guest(mem, a[4], &(copied as u32).to_le_bytes())?;
        }
        return Ok(());
    }
    result(process, mem, at, len, a[4], &data[..size])?;
    if name == "NtQueryInformationProcess" && len as usize != size {
        return Err(status::INFO_LENGTH_MISMATCH.into());
    }
    Ok(())
}

fn counted(
    process: &mut Process64,
    mem: &mut SparseMemory,
    a: &[u64],
    total: u32,
    bytes: &[u8],
    code: u32,
    nul: bool,
) -> Result<(), Error> {
    let header = 16;
    let extra = if nul && total != 0 { 2 } else { 0 };
    let needed = header + total + extra;
    if a[4] != 0 {
        process.write_guest(mem, a[4], &needed.to_le_bytes())?;
    }
    status::check(code)?;
    if (a[3] as u32) < needed || a[2] == 0 {
        return Err(if nul {
            status::INFO_LENGTH_MISMATCH
        } else {
            status::BUFFER_TOO_SMALL
        }
        .into());
    }
    let mut value = vec![0; needed as usize];
    if total != 0 || !nul {
        value[..4].copy_from_slice(&(total | ((total + extra) << 16)).to_le_bytes());
        value[8..16].copy_from_slice(&a[2].wrapping_add(u64::from(header)).to_le_bytes());
        value[header as usize..][..bytes.len()].copy_from_slice(bytes);
    }
    Ok(process.write_guest(mem, a[2], &value)?)
}

fn token(
    process: &mut Process64,
    env: &mut Env<'_>,
    mem: &mut SparseMemory,
    a: &[u64],
) -> Result<(), Error> {
    let (handle, class, at, len) = (a[0] as u32, a[1] as u32, a[2], a[3] as u32);
    let mut data = vec![0; len.min(65536) as usize];
    let (header, total, attrs, code) = match class {
        19 => {
            if len < 8 {
                if a[4] != 0 {
                    process.write_guest(mem, a[4], &8u32.to_le_bytes())?;
                }
                return Err(status::BUFFER_TOO_SMALL.into());
            }
            output(mem, at, 8)?;
            if a[4] != 0 {
                output(mem, a[4], 4)?;
            }
            let r = env.request(&mut CreateLinkedTokenRequest {
                handle,
                ..Default::default()
            })?;
            status::check(r.header.error)?;
            let published = result(
                process,
                mem,
                at,
                len,
                a[4],
                &u64::from(r.linked).to_le_bytes(),
            );
            if published.is_err() {
                let _ = server::close(env, r.linked);
            }
            return published;
        }
        2 | 28 => {
            let (r, _) = server::request(
                env,
                &mut GetTokenGroupsRequest {
                    handle,
                    attr_mask: if class == 28 { 0xc0000000 } else { 0 },
                    ..Default::default()
                },
                &[],
                &mut data,
            )?;
            (8 + 4 * r.attr_len, r.sid_len, r.attr_len, r.header.error)
        }
        6 => {
            let (r, _) = server::request(
                env,
                &mut GetTokenDefaultDaclRequest {
                    handle,
                    ..Default::default()
                },
                &[],
                &mut data,
            )?;
            (8, r.acl_len, 0, r.header.error)
        }
        25 => {
            data = vec![1, 1, 0, 0, 0, 0, 0, 16, 0, 0x30, 0, 0];
            (16, 12, 0, 0)
        }
        _ => {
            let (r, _) = server::request(
                env,
                &mut GetTokenSidRequest {
                    handle,
                    which_sid: class,
                    ..Default::default()
                },
                &[],
                &mut data,
            )?;
            (
                if class == 1 { 16 } else { 8 },
                r.sid_len,
                0,
                r.header.error,
            )
        }
    };
    let size = header + total;
    if a[4] != 0 {
        process.write_guest(mem, a[4], &size.to_le_bytes())?;
    }
    status::check(code)?;
    if len < size {
        return Err(status::BUFFER_TOO_SMALL.into());
    }
    let mut bytes = vec![0; size as usize];
    let mut ptr = at.wrapping_add(header.into());
    if matches!(class, 2 | 28) {
        bytes[..4].copy_from_slice(&(attrs / 4).to_le_bytes());
        let mut offset = attrs as usize;
        for (entry, attr) in bytes[8..header as usize]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(data.as_chunks::<4>().0)
        {
            entry[..8].copy_from_slice(&ptr.to_le_bytes());
            entry[8..12].copy_from_slice(attr);
            let n = 8 + 4 * data[offset + 1] as usize;
            ptr = ptr.wrapping_add(n as u64);
            offset += n;
        }
    } else if total != 0 {
        bytes[..8].copy_from_slice(&ptr.to_le_bytes());
        if class == 25 {
            bytes[8] = 0x60;
        }
    }
    bytes[header as usize..].copy_from_slice(&data[attrs as usize..(attrs + total) as usize]);
    Ok(process.write_guest(mem, at, &bytes)?)
}
