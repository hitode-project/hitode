//! Memory DCs in the AMD64 process. Wine's PE32+ DirectX images do not
//! import the memory DC functions themselves. The two D3DKMT exports of
//! gdi32 forward to win32u's NtGdiDdDDI entries. Surface pixels live directly
//! in the 64-bit guest address space, so `NtGdiDdDDICreateDCFromMemory` wraps
//! `surface.pixels` zero-copy with no staging or mirroring.
use super::{DcCreated, DcFinished, DcSurface, Env, GDI32, HashMap};
use adv_drv::win64::{module_base_mem, module_export_mem};
use adv_machine::{CallAbi, Resume, ServiceContinuation, ServiceEnv, ServiceOutcome};
use std::collections::BTreeMap;

/// Parked [`ServiceContinuation`]s for Win64 front waits bridged through
/// [`super::session`].
#[derive(Default)]
pub(super) struct PendingFrontWaits {
    pub(super) waits: BTreeMap<u32, (ServiceContinuation, Option<Resume>)>,
}

impl PendingFrontWaits {
    pub(super) fn abandon(&mut self, context: u32) {
        self.waits.remove(&context);
    }
}

pub(super) struct Dcs {
    peb: u64,
    gdi: Option<Gdi>,
    live: HashMap<u32, Dc>,
    opening: Vec<(u32, Opening)>,
    closing: Vec<(u32, Closing)>,
    discarded: Vec<Discard>,
}

enum Discard {
    Device(u64),
    Memory([u64; 2]),
}

struct Opening {
    then: DcCreated,
    device: u64,
    handles: Option<[u64; 2]>,
}

struct Closing {
    handles: [u64; 2],
    then: DcFinished,
}

struct Dc {
    handles: [u64; 2],
}

#[derive(Clone, Copy)]
struct Gdi {
    compatible: u64,
    delete: u64,
    create: u64,
    flush: u64,
    destroy: u64,
}

impl Dcs {
    pub(super) fn new(peb: u64) -> Self {
        Self {
            peb,
            gdi: None,
            live: HashMap::new(),
            opening: Vec::new(),
            closing: Vec::new(),
            discarded: Vec::new(),
        }
    }

    pub(super) fn discard(&mut self, dc: u32) {
        if let Some(dc) = self.live.remove(&dc) {
            self.discarded.push(Discard::Memory(dc.handles));
        }
    }

    fn bind(env: &mut ServiceEnv<'_>) -> Result<Gdi, String> {
        if let Some(gdi) = env.ext.get::<Self>().gdi {
            return Ok(gdi);
        }
        let peb = env.ext.get::<Self>().peb;
        let mem = env.vm.mem();
        let module =
            |name| module_base_mem(mem, peb, name).ok_or_else(|| format!("{name} is not loaded"));
        let export = |base, name| {
            module_export_mem(mem, base, name).ok_or_else(|| format!("missing Win64 export {name}"))
        };
        let gdi32 = module(GDI32)?;
        let win32u = module("win32u.dll")?;
        let gdi = Gdi {
            compatible: export(gdi32, "CreateCompatibleDC")?,
            delete: export(gdi32, "DeleteDC")?,
            create: export(win32u, "NtGdiDdDDICreateDCFromMemory")?,
            flush: export(gdi32, "GdiFlush")?,
            destroy: export(win32u, "NtGdiDdDDIDestroyDCFromMemory")?,
        };
        env.ext.get_mut::<Self>().gdi = Some(gdi);
        Ok(gdi)
    }
}

fn call_value(
    code: u64,
    argument: u64,
    then: impl FnOnce(&mut ServiceEnv<'_>, u32) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    ServiceOutcome::call(code, CallAbi::Windows, [argument], move |env, resume| {
        then(env, resume.value())
    })
}

fn call_record(
    env: &mut ServiceEnv<'_>,
    code: u64,
    words: &[u64],
    then: impl FnOnce(&mut ServiceEnv<'_>, u32, u64) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let mut bytes = Vec::with_capacity(words.len() * 8);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    let Ok(at) = env.vm.alloc_storage(bytes.len() as u32, 16) else {
        return ServiceOutcome::Fail("memory DC scratch allocation failed".into());
    };
    if let Err(error) = env.vm.mem_mut().write(at, &bytes) {
        env.vm.free_storage(at);
        return ServiceOutcome::Fail(format!("memory DC scratch write: {error:?}"));
    }
    ServiceOutcome::call(code, CallAbi::Windows, [at], move |env, resume| {
        let outcome = then(env, resume.value(), at);
        env.vm.free_storage(at);
        outcome
    })
}

// A dying thread cannot run more guest code. Complete interrupted ownership
// changes on the fronts, leaving published DCs available to other threads.
pub(super) fn abandon(env: &mut Env<'_>) {
    env.with_service_env(abandon_service);
}

fn abandon_service(env: &mut ServiceEnv<'_>) {
    let context = env.context;
    if let Some(waits) = env.ext.try_get_mut::<PendingFrontWaits>() {
        waits.abandon(context);
    }
    while let Some(open) = take(&mut env.ext.get_mut::<Dcs>().opening, context) {
        let discarded = &mut env.ext.get_mut::<Dcs>().discarded;
        if open.device != 0 {
            discarded.push(Discard::Device(open.device));
        }
        if let Some(handles) = open.handles {
            discarded.push(Discard::Memory(handles));
        }
        (open.then)(env, Err("thread exited during GetDC".into()));
    }
    while let Some(Closing { handles, then }) = take(&mut env.ext.get_mut::<Dcs>().closing, context)
    {
        env.ext
            .get_mut::<Dcs>()
            .discarded
            .push(Discard::Memory(handles));
        then(env, Err("thread exited during ReleaseDC".into()));
    }
}

fn take<T>(calls: &mut Vec<(u32, T)>, context: u32) -> Option<T> {
    let index = calls.iter().rposition(|(id, _)| *id == context)?;
    Some(calls.remove(index).1)
}

fn opening<'a>(env: &'a mut ServiceEnv<'_>) -> &'a mut Opening {
    let calls = &mut env.ext.get_mut::<Dcs>().opening;
    &mut calls
        .iter_mut()
        .rev()
        .find(|(id, _)| *id == env.context)
        .unwrap()
        .1
}

fn opened(env: &mut ServiceEnv<'_>, result: Result<u32, String>) -> ServiceOutcome {
    let open = take(&mut env.ext.get_mut::<Dcs>().opening, env.context).unwrap();
    (open.then)(env, result)
}

pub(super) fn create(
    env: &mut ServiceEnv<'_>,
    surface: DcSurface,
    format: u32,
    then: DcCreated,
) -> ServiceOutcome {
    let gdi = match Dcs::bind(env) {
        Ok(gdi) => gdi,
        Err(error) => return then(env, Err(error)),
    };
    env.ext.get_mut::<Dcs>().opening.push((
        env.context,
        Opening {
            then,
            device: 0,
            handles: None,
        },
    ));
    acquire(env, gdi, surface, format)
}

fn acquire(env: &mut ServiceEnv<'_>, gdi: Gdi, surface: DcSurface, format: u32) -> ServiceOutcome {
    // Retire guest objects left by cancelled calls before creating new DCs.
    if let Some(object) = env.ext.get_mut::<Dcs>().discarded.pop() {
        return match object {
            Discard::Device(device) => call_value(gdi.delete, device, move |env, _| {
                acquire(env, gdi, surface, format)
            }),
            Discard::Memory(handles) => {
                call_record(env, gdi.destroy, &handles, move |env, _, _| {
                    acquire(env, gdi, surface, format)
                })
            }
        };
    }
    call_value(gdi.compatible, 0, move |env, device| {
        if device == 0 {
            return opened(env, Err("CreateCompatibleDC failed".into()));
        }
        opening(env).device = u64::from(device);
        // D3DKMT_CREATEDCFROMMEMORY: pMemory, four DWORDs, hDeviceDc,
        // pColorTable, hDc and hBitmap.
        let desc = [
            surface.pixels,
            u64::from(format) | u64::from(surface.width) << 32,
            u64::from(surface.height) | u64::from(surface.pitch) << 32,
            u64::from(device),
            0,
            0,
            0,
        ];
        call_record(env, gdi.create, &desc, move |env, status, at| {
            let result = if status == 0 {
                let mut raw = [0u8; 16];
                env.vm
                    .mem()
                    .read(at + 40, &mut raw)
                    .map(|()| {
                        [
                            u64::from_le_bytes(raw[..8].try_into().unwrap()),
                            u64::from_le_bytes(raw[8..].try_into().unwrap()),
                        ]
                    })
                    .map_err(|error| format!("memory DC handles: {error:?}"))
            } else {
                Err(format!("D3DKMTCreateDCFromMemory: {status:#x}"))
            };
            opening(env).handles = result.as_ref().ok().copied();
            call_value(gdi.delete, u64::from(device), move |env, _| {
                let result = result.map(|handles| {
                    let dc = handles[0] as u32;
                    env.ext.get_mut::<Dcs>().live.insert(dc, Dc { handles });
                    dc
                });
                opened(env, result)
            })
        })
    })
}

pub(super) fn flush(env: &mut ServiceEnv<'_>, dc: u32, then: DcFinished) -> ServiceOutcome {
    let state = env.ext.get::<Dcs>();
    if !state.live.contains_key(&dc) {
        return then(env, Err(format!("{dc:#x} is not a lent memory DC")));
    }
    let flush = state.gdi.unwrap().flush;
    call_value(flush, 0, move |env, _| then(env, Ok(())))
}

pub(super) fn release(env: &mut ServiceEnv<'_>, dc: u32, then: DcFinished) -> ServiceOutcome {
    let state = env.ext.get_mut::<Dcs>();
    let Some(Dc { handles }) = state.live.remove(&dc) else {
        return then(env, Err(format!("{dc:#x} is not a lent memory DC")));
    };
    let destroy = state.gdi.unwrap().destroy;
    state.closing.push((env.context, Closing { handles, then }));
    call_record(env, destroy, &handles, move |env, status, _| {
        let result = match status {
            0 => Ok(()),
            status => Err(format!("D3DKMTDestroyDCFromMemory: {status:#x}")),
        };
        let Closing { then, .. } =
            take(&mut env.ext.get_mut::<Dcs>().closing, env.context).unwrap();
        then(env, result)
    })
}
