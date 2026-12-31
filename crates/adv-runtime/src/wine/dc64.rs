//! Memory DCs in the AMD64 process. Wine's PE32+ DirectX images do not
//! import the memory DC functions themselves. The two D3DKMT exports of
//! gdi32 forward to win32u's NtGdiDdDDI entries.
use super::{DcCreated, DcFinished, DcSurface, Env, GDI32, HashMap, Outcome};
use adv_abi::guest::GuestPtr64;
use adv_drv::win64::{module_base, module_export};
use adv_dx::win64::{
    DcPixels,
    GuestArgument::{Record, Value},
    call_guest, caller_memory,
};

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
    pixels: DcPixels,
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

    fn bind(env: &mut Env<'_>) -> Result<Gdi, String> {
        let memory = caller_memory(env.ext).unwrap();
        let state = env.ext.get_mut::<Self>();
        if let Some(gdi) = state.gdi {
            return Ok(gdi);
        }
        let memory = memory.borrow();
        let module = |name| {
            module_base(&memory, state.peb, name).ok_or_else(|| format!("{name} is not loaded"))
        };
        let export = |base, name| {
            module_export(&memory, base, name).ok_or_else(|| format!("missing Win64 export {name}"))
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
        state.gdi = Some(gdi);
        Ok(gdi)
    }
}

// A dying thread cannot run more guest code. Complete interrupted ownership
// changes on the fronts, leaving published DCs available to other threads.
pub(super) fn abandon(env: &mut Env<'_>) {
    let context = env.context;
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

fn opening<'a>(env: &'a mut Env<'_>) -> &'a mut Opening {
    let calls = &mut env.ext.get_mut::<Dcs>().opening;
    &mut calls
        .iter_mut()
        .rev()
        .find(|(id, _)| *id == env.context)
        .unwrap()
        .1
}

fn opened(env: &mut Env<'_>, result: Result<u32, String>) -> Outcome {
    let open = take(&mut env.ext.get_mut::<Dcs>().opening, env.context).unwrap();
    (open.then)(env, result)
}

pub(super) fn create(
    env: &mut Env<'_>,
    surface: DcSurface,
    format: u32,
    then: DcCreated,
) -> Outcome {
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

fn acquire(env: &mut Env<'_>, gdi: Gdi, surface: DcSurface, format: u32) -> Outcome {
    // Retire guest objects left by cancelled calls before lending more pixels.
    if let Some(object) = env.ext.get_mut::<Dcs>().discarded.pop() {
        let (code, argument) = match &object {
            Discard::Device(device) => (gdi.delete, Value(*device)),
            Discard::Memory(handles) => (gdi.destroy, Record(handles)),
        };
        return call_guest(env, code, argument, move |env, _, _| {
            acquire(env, gdi, surface, format)
        });
    }
    let pixels = match DcPixels::lend(env, surface) {
        Ok(pixels) => pixels,
        Err(error) => return opened(env, Err(error)),
    };
    call_guest(env, gdi.compatible, Value(0), move |env, device, _| {
        if device == 0 {
            return opened(env, Err("CreateCompatibleDC failed".into()));
        }
        opening(env).device = device.into();
        // D3DKMT_CREATEDCFROMMEMORY: pMemory, four DWORDs, hDeviceDc,
        // pColorTable, hDc and hBitmap.
        let desc = [
            pixels.address(),
            u64::from(format) | u64::from(surface.width) << 32,
            u64::from(surface.height) | u64::from(surface.pitch) << 32,
            device.into(),
            0,
            0,
            0,
        ];
        call_guest(env, gdi.create, Record(&desc), move |env, status, at| {
            let result = if status == 0 {
                let memory = caller_memory(env.ext).unwrap();
                GuestPtr64::<[u64; 2]>::new(at + 40)
                    .read(&memory.borrow())
                    .map_err(|error| format!("memory DC handles: {error:?}"))
            } else {
                Err(format!("D3DKMTCreateDCFromMemory: {status:#x}"))
            };
            opening(env).handles = result.as_ref().ok().copied();
            call_guest(env, gdi.delete, Value(device.into()), move |env, _, _| {
                let result = result.map(|handles| {
                    let dc = handles[0] as u32;
                    env.ext
                        .get_mut::<Dcs>()
                        .live
                        .insert(dc, Dc { handles, pixels });
                    dc
                });
                opened(env, result)
            })
        })
    })
}

pub(super) fn flush(env: &mut Env<'_>, dc: u32, then: DcFinished) -> Outcome {
    let state = env.ext.get::<Dcs>();
    if !state.live.contains_key(&dc) {
        return then(env, Err(format!("{dc:#x} is not a lent memory DC")));
    }
    call_guest(env, state.gdi.unwrap().flush, Value(0), move |env, _, _| {
        then(env, Ok(()))
    })
}

pub(super) fn release(env: &mut Env<'_>, dc: u32, then: DcFinished) -> Outcome {
    let state = env.ext.get_mut::<Dcs>();
    let Some(Dc { handles, pixels }) = state.live.remove(&dc) else {
        return then(env, Err(format!("{dc:#x} is not a lent memory DC")));
    };
    let destroy = state.gdi.unwrap().destroy;
    state.closing.push((env.context, Closing { handles, then }));
    call_guest(env, destroy, Record(&handles), move |env, status, _| {
        let result = pixels.reclaim(env).and_then(|()| match status {
            0 => Ok(()),
            status => Err(format!("D3DKMTDestroyDCFromMemory: {status:#x}")),
        });
        let Closing { then, .. } =
            take(&mut env.ext.get_mut::<Dcs>().closing, env.context).unwrap();
        then(env, result)
    })
}
