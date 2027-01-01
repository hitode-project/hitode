//! Thread registration uses the same Wine socket and distinct request,
//! reply and wait channels for each scheduling slot.
use super::*;
use crate::{context::amd64 as context, protocol::*};
use adv_machine::amd64::{Context64, RSP, Vm64};

pub struct Spawn {
    args: Args,
    attributes: Vec<u8>,
    ceiling: u64,
    outputs: Vec<(u64, u64, usize, u64)>,
    affinity: Option<u64>,
}

impl Spawn {
    pub fn notify(&self) -> bool {
        self.args[6] & 0x22 == 0
    }
    pub(super) fn new(
        env: &mut NtCtx<'_>,
        process: &mut Process64,
        vm: &mut Vm64,
        a: Args,
    ) -> Result<Self, Error> {
        let mem = &vm.memory;
        crate::information::current_process(env, a[3] as u32)?;
        output(mem, a[0], 8)?;
        if a[6] as u32 & !0x67 != 0 {
            return Err(status::NOT_SUPPORTED.into());
        }
        let ceiling = crate::memory::amd64::limit(a[7])?;
        let mut outputs = Vec::new();
        let mut affinity = None;
        if a[10] != 0 {
            let length = wide(mem, a[10])?;
            if length < 8 || !(length - 8).is_multiple_of(32) {
                return Err(status::INVALID_PARAMETER.into());
            }
            mem.check(a[10], length as usize, Access::Read)
                .map_err(|_| ACCESS_VIOLATION)?;
            for index in (8..length).step_by(32) {
                let at = a[10] + index;
                let (kind, size, ptr, returned) = (
                    wide(mem, at)?,
                    wide(mem, at + 8)? as usize,
                    wide(mem, at + 16)?,
                    wide(mem, at + 24)?,
                );
                match kind {
                    0x10003 | 0x10004 => {
                        let n = size.min(if kind == 0x10003 { 16 } else { 8 });
                        output(mem, ptr, n)?;
                        if returned != 0 {
                            output(mem, returned, 8)?;
                        }
                        outputs.push((kind, ptr, n, returned));
                    }
                    0x2000b | 0x3000b => {
                        if size != 16 {
                            return Err(status::INVALID_PARAMETER.into());
                        }
                        let group = read::<16>(mem, ptr)?;
                        let mask = u64::from_le_bytes(group[..8].try_into().unwrap());
                        if group[8..].iter().any(|&x| x != 0)
                            || mask == 0
                            || mask & !u64::from(adv_cpu::PROCESSOR_MASK) != 0
                        {
                            return Err(status::INVALID_PARAMETER.into());
                        }
                        affinity = Some(mask);
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            ceiling,
            outputs,
            affinity,
            attributes: env.within(process, vm, |env| {
                crate::object::Attributes::wire_at(env, a[2])
            })?,
            args: a,
        })
    }

    pub fn prepare(
        &self,
        vm: &mut Vm64,
        p: &Process64,
        exit: GuestVa,
    ) -> Result<Context64<Thread64>, Status> {
        let a = self.args;
        let (mut state, thread) = p
            .prepare_thread(vm, 0, exit, a[8], a[9], self.ceiling)
            .map_err(|_| status::NO_MEMORY)?;
        state.rip = a[4];
        if a[6] & u64::from(crate::thread::THREAD_CREATE_FLAGS_SKIP_LOADER_INIT) == 0
            && let Some((loader, start)) = p.loader
        {
            thread
                .initialize_loader(vm, &mut state, loader, start, a[5])
                .map_err(|_| status::NO_MEMORY)?;
        } else {
            state.regs[1] = a[5];
        }
        Ok(Context64::new(vm, state.capture_architecture(), thread))
    }

    pub fn register(
        self,
        process: &mut Process64,
        env: &mut NtCtx<'_>,
        mem: &mut SparseMemory,
        id: u32,
        thread: &mut Thread64,
    ) -> Result<bool, Error> {
        let a = self.args;
        let flags = a[6] as u32;
        let same =
            if flags & 2 != 0 { 8u16 } else { 0 } | if flags & 0x20 != 0 { 1 << 14 } else { 0 };
        write(mem, thread.teb.0 + 0x17ee, &same.to_le_bytes())?;
        let new = server::prepare_thread(env)?;
        let (r, _) = server::request(
            env,
            &mut NewThreadRequest {
                process: a[3] as u32,
                access: if a[1] as u32 == 0 {
                    0x1fffff
                } else {
                    a[1] as u32
                },
                flags,
                request_fd: new.request_fd(),
                ..Default::default()
            },
            &[&self.attributes],
            &mut [],
        )?;
        status::check(r.header.error)?;
        let result = (|| {
            thread.tid = r.tid;
            write(mem, thread.teb.0 + 0x48, &u64::from(r.tid).to_le_bytes())?;
            let suspended = server::init_thread(env, new, id, r.tid, thread.teb.0, a[4])?;
            if let Some(affinity) = self.affinity {
                status::check(
                    env.request(&mut SetThreadInfoRequest {
                        handle: r.handle,
                        mask: 4,
                        affinity,
                        ..Default::default()
                    })?
                    .header
                    .error,
                )?;
            }
            let client = [u64::from(env.services.pid), u64::from(r.tid)].map(u64::to_le_bytes);
            let teb = thread.teb.0.to_le_bytes();
            for (kind, ptr, size, returned) in self.outputs {
                let bytes = if kind == 0x10003 {
                    client.as_flattened()
                } else {
                    &teb[..]
                };
                process.write_guest(mem, ptr, &bytes[..size])?;
                if returned != 0 {
                    process.write_guest(mem, returned, &(size as u64).to_le_bytes())?;
                }
            }
            process.write_guest(mem, a[0], &u64::from(r.handle).to_le_bytes())?;
            Ok(suspended)
        })();
        if result.is_err() {
            server::disconnect_thread(env, id);
            server::close(env, r.handle)?;
        }
        result
    }
}

/// Stack a native suspend select above any outstanding object wait.
pub fn suspend_signal(env: &mut NtCtx<'_>) -> Result<bool, Error> {
    let mut request = SelectRequest {
        flags: 2,
        cookie: crate::process::signals::COOKIE,
        timeout: 0,
        ..Default::default()
    };
    let (reply, _) = server::request(env, &mut request, &[&[0; 40]], &mut [0; 64])?;
    if reply.signaled == 0 {
        server::begin_suspend_wait(env)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub struct Suspension(Option<crate::ntsync::Waiter>);
impl Suspension {
    pub fn new(tid: u32) -> Self {
        Self(crate::ntsync::suspend_wait(tid))
    }
    pub fn resume(self) {
        if let Some(wait) = self.0 {
            wait.resume();
        }
    }
}

pub(super) fn control(
    process: &mut Process64,
    env: &mut NtCtx<'_>,
    mem: &mut SparseMemory,
    name: &str,
    a: &Args,
) -> Result<Action, Error> {
    let handle = a[0] as u32;
    if matches!(name, "NtGetContextThread" | "NtSetContextThread") {
        let set = name == "NtSetContextThread";
        let target = crate::thread::context_target(env, handle, if set { 16 } else { 8 })?;
        return Ok(Action::Context {
            target,
            set,
            address: GuestVa(a[1]),
        });
    }
    let target =
        if handle == crate::thread::CURRENT_THREAD || handle == 0 && name == "NtTerminateThread" {
            Some(env.context)
        } else {
            crate::thread::context_of(env, handle)?
        };
    if name == "NtTerminateThread" {
        let target = target.ok_or(status::NOT_SUPPORTED)?;
        terminate(env, handle, a[1] as u32)?;
        return Ok(Action::ExitThread(target, a[1] as u32));
    }
    if a[1] != 0 {
        output(mem, a[1], 4)?;
    }
    let (count, action) = if name == "NtSuspendThread" {
        let r = env.request(&mut SuspendThreadRequest {
            handle,
            ..Default::default()
        })?;
        status::check(r.header.error)?;
        (
            r.count,
            if r.count == 0
                && let Some(target) = target
            {
                Action::Suspend(target)
            } else {
                Action::Resume
            },
        )
    } else {
        let r = env.request(&mut ResumeThreadRequest {
            handle,
            ..Default::default()
        })?;
        status::check(r.header.error)?;
        (
            r.count,
            if r.count == 1
                && let Some(target) = target
            {
                Action::ResumeThread(target)
            } else {
                Action::Resume
            },
        )
    };
    if a[1] != 0 {
        process.write_guest(mem, a[1], &count.to_le_bytes())?;
    }
    Ok(action)
}

pub fn terminate(env: &mut NtCtx<'_>, handle: u32, code: u32) -> Result<(), Error> {
    let r = env.request(&mut TerminateThreadRequest {
        handle,
        exit_code: code as i32,
        ..Default::default()
    })?;
    status::check(r.header.error)
}

impl Thread64 {
    pub fn context(
        &mut self,
        process: &mut Process64,
        m: &mut Machine64,
        set: bool,
        address: GuestVa,
    ) -> Result<(), Status> {
        // At entry, RCX points to the user context Wine will restore
        // once it finishes loading DLLs and initializing TLS.
        let initial = process
            .loader
            .filter(|(loader, _)| m.state.rip == loader.0)
            .map(|_| GuestVa(m.state.regs[1]));
        if set {
            return self.set_context(m, address, initial);
        }
        let flags = word(&m.vm.memory, address.0.wrapping_add(0x30))?;
        let mut bytes = context::encode(&self.capture(&m.state), flags)?;
        if let Some(at) = initial {
            m.vm.memory
                .read(at.0, &mut bytes)
                .map_err(|_| ACCESS_VIOLATION)?;
        } else if flags & context::CONTEXT_FLOATING_POINT == context::CONTEXT_FLOATING_POINT {
            bytes[0x108..0x110].copy_from_slice(&m.state.x87_fip.to_le_bytes());
            bytes[0x110..0x118].copy_from_slice(&m.state.x87_fdp.to_le_bytes());
        }
        let mut out = read::<{ context::SIZE }>(&m.vm.memory, address.0)?.to_vec();
        for (group, spans) in [
            (
                context::CONTEXT_CONTROL,
                &[(0x38, 0x3a), (0x42, 0x48), (0x98, 0xa0), (0xf8, 0x100)][..],
            ),
            (context::CONTEXT_INTEGER, &[(0x78, 0x98), (0xa0, 0xf8)][..]),
            (context::CONTEXT_SEGMENTS, &[(0x3a, 0x42)][..]),
            (context::CONTEXT_DEBUG_REGISTERS, &[(0x48, 0x78)][..]),
            (
                context::CONTEXT_FLOATING_POINT,
                &[(0x34, 0x38), (0x100, 0x300)][..],
            ),
        ] {
            if flags & group == group {
                for &(a, b) in spans {
                    out[a..b].copy_from_slice(&bytes[a..b]);
                }
            }
        }
        if flags & context::CONTEXT_XSTATE == context::CONTEXT_XSTATE {
            let n = word(&m.vm.memory, address.0 + context::SIZE as u64 + 4)? as usize;
            if !(context::SIZE + 32..=context::SIZE + 128 + 2176).contains(&n) {
                return Err(status::INVALID_PARAMETER);
            }
            out.resize(n, 0);
            m.vm.memory
                .read(address.0 + context::SIZE as u64, &mut out[context::SIZE..])
                .map_err(|_| ACCESS_VIOLATION)?;
            let xs = context::extension(address.0, &out)?;
            if self.xstate.len() > xs.len() {
                return Err(0x8000_0005);
            }
            let start = n - xs.len();
            out[start..].fill(0);
            out[start..start + self.xstate.len()].copy_from_slice(&self.xstate);
        }
        process.write_guest(&mut m.vm.memory, address.0, &out)
    }

    pub fn raise_exception(
        &mut self,
        m: &mut Machine64,
        dispatcher: GuestVa,
        record: u64,
        context: u64,
    ) -> Result<(), Status> {
        use crate::exception::amd64::Record;
        let before = m.state.clone();
        let saved = (
            self.debug,
            self.x87.clone(),
            self.xstate.clone(),
            self.frames.clone(),
        );
        let mut info = [0u64; 15];
        let request = if record == 0 {
            let name = b"ntdll\0NtApphelpCacheControl\0";
            let at = m.state.regs[RSP]
                .checked_sub(name.len() as u64)
                .ok_or(status::STACK_OVERFLOW)?;
            write(&mut m.vm.memory, at, name)?;
            m.state.regs[RSP] = at;
            info[..2].copy_from_slice(&[at, at + 6]);
            Record {
                code: crate::exception::WINE_STUB,
                flags: 1,
                nested: 0,
                address: m.state.rip,
                information: &info[..2],
            }
        } else {
            let mem = &m.vm.memory;
            let code = word(mem, record)?;
            let count = word(mem, record + 24)? as usize;
            if count > 15 {
                return Err(status::INVALID_PARAMETER);
            }
            for (i, item) in info[..count].iter_mut().enumerate() {
                *item = wide(mem, record + 32 + i as u64 * 8)?;
            }
            let record = Record {
                code,
                flags: word(mem, record + 4)?,
                nested: wide(mem, record + 8)?,
                address: wide(mem, record + 16)?,
                information: &info[..count],
            };
            self.nt_continue(m, GuestVa(context))?;
            record
        };
        if let Err(error) = self.raise(m, dispatcher, request) {
            m.state = before;
            (self.debug, self.x87, self.xstate, self.frames) = saved;
            return Err(error.status);
        }
        Ok(())
    }
}

pub(super) fn queue_apc(env: &mut NtCtx<'_>, a: &[u64]) -> Result<(), Error> {
    let i = a.len() - 4;
    let mut call = [0; 64];
    if a[i] != 0 {
        call[..4].copy_from_slice(&1u32.to_le_bytes());
        if i == 3 {
            let flags = (a[2] as u32 & 1) | ((a[2] as u32 & 0x10000) >> 15);
            call[4..8].copy_from_slice(&flags.to_le_bytes());
        }
        for (slot, v) in call[8..40].as_chunks_mut::<8>().0.iter_mut().zip(&a[i..]) {
            slot.copy_from_slice(&v.to_le_bytes());
        }
    }
    let data = if a[i] != 0 { &call[..] } else { &[] };
    status::check(
        server::request(
            env,
            &mut QueueApcRequest {
                handle: a[0] as u32,
                reserve_handle: if i > 1 { a[1] as u32 } else { 0 },
                ..Default::default()
            },
            &[data],
            &mut [],
        )?
        .0
        .header
        .error,
    )
}

pub fn take_apc(env: &mut NtCtx<'_>) -> Option<crate::sync::UserApc> {
    env.ext
        .try_get_mut::<crate::host::UserApcs>()?
        .0
        .remove(&env.context)
}

impl Thread64 {
    pub fn dispatch_apc(
        &mut self,
        m: &mut Machine64,
        dispatcher: GuestVa,
        apc: crate::sync::UserApc,
    ) -> Result<(), Status> {
        let rsp = m.state.regs[RSP];
        let at = (rsp & !15)
            .checked_sub(0x560)
            .ok_or(status::STACK_OVERFLOW)?;
        if at < self.stack.limit.0 {
            self.grow(&mut m.vm, GuestVa(at & !4095))?;
        }
        let mut frame = [0; 0x560];
        let state = self.capture(&m.state);
        frame[..context::SIZE].copy_from_slice(&context::encode(&state, context::CONTEXT_ALL)?);
        frame[0x108..0x110].copy_from_slice(&m.state.x87_fip.to_le_bytes());
        frame[0x110..0x118].copy_from_slice(&m.state.x87_fdp.to_le_bytes());
        frame[..24].copy_from_slice(apc.args.map(u64::to_le_bytes).as_flattened());
        if apc.flags & 2 != 0 {
            // APC_CALLBACK_DATA points back at the interrupted CONTEXT.
            frame[0x510..0x518].copy_from_slice(&apc.args[1].to_le_bytes());
            frame[0x518..0x520].copy_from_slice(&at.to_le_bytes());
            frame[8..16].copy_from_slice(&(at + 0x510).to_le_bytes());
        }
        frame[24..32].copy_from_slice(&apc.func.to_le_bytes());
        frame[0x4f4..0x4f8].copy_from_slice(&3u32.to_le_bytes());
        frame[0x530..0x538].copy_from_slice(&m.state.rip.to_le_bytes());
        frame[0x548..0x550].copy_from_slice(&rsp.to_le_bytes());
        write(&mut m.vm.memory, at, &frame)?;
        self.frames.push(crate::process::amd64::Continuation {
            context: at,
            abi: m.abi,
            x87: state.x87,
        });
        m.abi = adv_cpu::GuestAbi::MsX64;
        m.state.regs[RSP] = at;
        m.state.rip = dispatcher.0;
        Ok(())
    }
}

/// Stage the full set of per-thread edits before publishing any replacement.
pub fn tls(
    mem: &mut SparseMemory,
    threads: &[(GuestVa, u32)],
    zero: bool,
    at: u64,
    len: u32,
) -> Result<(), Status> {
    let mut edits = Vec::new();
    if zero {
        if len != 4 {
            return Err(status::INVALID_PARAMETER);
        }
        let index = u64::from(word(mem, at)?);
        if index >= 1088 {
            return Err(status::INVALID_PARAMETER);
        }
        for &(teb, _) in threads {
            let slot = if index < 64 {
                teb.0 + 0x1480 + 8 * index
            } else {
                let p = wide(mem, teb.0 + 0x1780)?;
                if p == 0 {
                    continue;
                }
                p.checked_add(8 * (index - 64)).ok_or(ACCESS_VIOLATION)?
            };
            edits.push((slot, vec![0; 8]));
        }
    } else {
        if len < 16 {
            return Err(status::INFO_LENGTH_MISMATCH);
        }
        let header = read::<16>(mem, at)?;
        let [_, op, count, index] = header
            .as_chunks::<4>()
            .0
            .first_chunk::<4>()
            .unwrap()
            .map(u32::from_le_bytes);
        if count == 0 || count > (len - 16) / 24 {
            return Err(status::INFO_LENGTH_MISMATCH);
        }
        if op > 1 {
            return Err(status::INVALID_PARAMETER);
        }
        output(mem, at, 16 + count as usize * 24)?;
        let mut record = at + 16;
        let bytes = u64::from(index) * 8;
        for &(teb, tid) in threads {
            let ptr = teb.0 + 0x58;
            let vector = wide(mem, ptr)?;
            if vector == 0 {
                continue;
            }
            if word(mem, record)? != 0 {
                return Err(status::INVALID_PARAMETER);
            }
            let replacement = wide(mem, record + 8)?;
            let old = if op == 0 {
                let slot = vector.checked_add(bytes).ok_or(ACCESS_VIOLATION)?;
                let old = wide(mem, slot)?;
                edits.push((slot, replacement.to_le_bytes().to_vec()));
                old
            } else {
                mem.check(vector, bytes as usize, Access::Read)
                    .map_err(|_| ACCESS_VIOLATION)?;
                output(mem, replacement, bytes as usize)?;
                let mut copy = vec![0; bytes as usize];
                mem.read(vector, &mut copy).map_err(|_| ACCESS_VIOLATION)?;
                edits.push((replacement, copy));
                edits.push((ptr, replacement.to_le_bytes().to_vec()));
                edits.push((record + 16, u64::from(tid).to_le_bytes().to_vec()));
                vector
            };
            edits.push((record + 8, old.to_le_bytes().to_vec()));
            edits.push((record, 2u32.to_le_bytes().to_vec()));
            record += 24;
            if record == at + 16 + u64::from(count) * 24 {
                break;
            }
        }
    }
    for (ptr, bytes) in &edits {
        output(mem, *ptr, bytes.len())?;
    }
    for (ptr, bytes) in edits {
        write(mem, ptr, &bytes)?;
    }
    Ok(())
}
