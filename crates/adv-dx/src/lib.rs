//! COM device fronts: the interface semantics and object state of DirectX devices (locks,
//! reference counts, vtables in guest memory). Pixels, mixing and decoding belong to
//! adv-device. DirectDraw and D3D9 receive allocator, DC and window services from
//! assembly; other fronts use adv-os process state.

pub mod d3d11;
#[cfg(feature = "gpu")]
pub mod d3d9;
pub mod ddraw;
pub mod dmsynth;
pub mod dshow;
pub mod dsound;
pub mod dxgi;
#[cfg(feature = "gpu")]
pub(crate) mod fixed;
pub(crate) mod pacing;
#[cfg(feature = "gpu")]
pub(crate) mod record;
pub mod shader;
pub(crate) mod text;
pub mod wmvcore;
pub mod xaudio2;

pub mod argument;
pub mod interop;
pub mod refcounts;
pub mod win64;

#[cfg(test)]
extern crate self as adv_dx;
#[cfg(test)]
mod test_support;

#[cfg(feature = "gpu")]
pub mod vulkan;

/// Zero-copy [`adv_device::surface::SurfaceMemory`] view over any [`adv_cpu::GuestMem`].
pub fn surface_memory<'a>(
    mem: &'a mut (dyn adv_cpu::GuestMem + 'a),
) -> adv_device::surface::WideMemoryView<'a, dyn adv_cpu::GuestMem + 'a> {
    use adv_cpu::backend::Prot;
    use adv_device::surface::{WideMemoryOperations, WideMemoryView};
    use std::borrow::Cow;
    WideMemoryView::new(
        mem,
        WideMemoryOperations {
            read: |mem, addr, len| {
                if let Some(bytes) = mem.shared_bytes(addr, len) {
                    return Ok(Cow::Borrowed(bytes));
                }
                let mut bytes = vec![0; len];
                mem.read(addr, &mut bytes).map_err(|e| e.to_string())?;
                Ok(Cow::Owned(bytes))
            },
            write: |mem, addr, data| mem.write(addr, data).map_err(|e| e.to_string()),
            writable: |mem, addr, len| {
                if mem.accessible(addr, len, Prot::WRITE) {
                    Ok(())
                } else {
                    Err(format!(
                        "surface memory is not writable at {addr:#x} (+{len})"
                    ))
                }
            },
            copy: |mem, src, dst, len| mem.copy(src, dst, len).map_err(|e| e.to_string()),
        },
    )
}

/// Borrow a Win32 [`adv_cpu::backend::Guest`] as a [`adv_device::surface::MemoryView`].
pub(crate) fn win32_surface_memory<'a>(
    cpu: &'a mut (dyn adv_cpu::backend::Guest + 'a),
) -> adv_device::surface::MemoryView<'a, dyn adv_cpu::backend::Guest + 'a> {
    use adv_cpu::backend::Prot;
    adv_device::surface::MemoryView::new(
        cpu,
        adv_device::surface::MemoryOperations {
            read: |cpu, addr, len| {
                adv_abi::guest::check_range(cpu, addr, len as u32, Prot::READ)
                    .map_err(|e| e.to_string())?;
                let mut bytes = vec![0u8; len];
                cpu.read(addr, &mut bytes).map_err(|e| e.to_string())?;
                Ok(std::borrow::Cow::Owned(bytes))
            },
            write: |cpu, addr, data| {
                adv_abi::guest::check_range(cpu, addr, data.len() as u32, Prot::WRITE)
                    .map_err(|e| e.to_string())?;
                cpu.write(addr, data).map_err(|e| e.to_string())
            },
            writable: |cpu, addr, len| {
                adv_abi::guest::check_range(cpu, addr, len as u32, Prot::WRITE)
                    .map_err(|e| e.to_string())
            },
            copy: |cpu, src, dst, len| {
                adv_abi::guest::check_range(cpu, src, len as u32, Prot::READ)
                    .map_err(|e| e.to_string())?;
                adv_abi::guest::check_range(cpu, dst, len as u32, Prot::WRITE)
                    .map_err(|e| e.to_string())?;
                let mut bytes = vec![0u8; len];
                cpu.read(src, &mut bytes).map_err(|e| e.to_string())?;
                cpu.write(dst, &bytes).map_err(|e| e.to_string())
            },
        },
    )
}

/// Run a [`adv_machine::ServiceEnv`] closure from a Win32 [`adv_machine::Env`]
/// handler, adapting [`adv_machine::ServiceOutcome`] back to [`adv_machine::Outcome`].
pub fn run_service_with<F>(env: &mut adv_machine::Env<'_>, f: F) -> adv_machine::Outcome
where
    F: FnOnce(&mut adv_machine::ServiceEnv<'_>) -> adv_machine::ServiceOutcome,
{
    let outcome = env.with_service_env(f);
    adapt_service_outcome(env, outcome)
}

/// Adapt an architecture-neutral [`adv_machine::ServiceOutcome`] to a Win32
/// [`adv_machine::Outcome`].
pub fn adapt_service_outcome(
    env: &adv_machine::Env<'_>,
    outcome: adv_machine::ServiceOutcome,
) -> adv_machine::Outcome {
    use adv_machine::{CallAbi, Outcome, ServiceOutcome};
    match outcome {
        ServiceOutcome::Return(value) => Outcome::Return(value),
        ServiceOutcome::Return64(value) => Outcome::Return64(value),
        ServiceOutcome::Call {
            target,
            abi,
            args,
            then,
        } => {
            let Ok(target32) = u32::try_from(target) else {
                return Outcome::Fail(format!(
                    "address {target:#x} is outside the i386 address space"
                ));
            };
            let args32: Result<Vec<u32>, _> = args
                .into_iter()
                .map(|arg| {
                    u32::try_from(arg)
                        .map_err(|_| format!("address {arg:#x} is outside the i386 address space"))
                })
                .collect();
            let args32 = match args32 {
                Ok(args) => args,
                Err(error) => return Outcome::Fail(error),
            };
            let cont = move |env: &mut adv_machine::Env<'_>, resume: adv_machine::Resume| {
                run_service_with(env, move |senv| then(senv, resume))
            };
            match abi {
                CallAbi::Windows => Outcome::call(target32, args32, cont),
                CallAbi::Unix => Outcome::call_aligned(env, target32, args32, cont),
            }
        }
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                run_service_with(env, move |senv| then(senv, resume))
            }),
        },
        ServiceOutcome::Defer { then } => Outcome::Defer {
            then: Box::new(move |env| run_service_with(env, then)),
        },
        ServiceOutcome::HostRequest { then } => Outcome::HostRequest {
            then: Box::new(move |env| run_service_with(env, then)),
        },
        ServiceOutcome::ExitThread(code) => Outcome::ExitThread(code),
        ServiceOutcome::ExitProcess(code) => Outcome::ExitProcess(code),
        ServiceOutcome::Fail(error) => Outcome::Fail(error),
    }
}
