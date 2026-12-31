//! DirectDraw 8-bit palettes use the indexed surface store's color table.
use super::{ComState, INVALID, Kind, State};
use crate::argument::{Arguments, CallError};
#[cfg(feature = "gpu")]
use adv_abi::{Api, ImplementationLevel, Registry, com::QueryError};
use adv_abi::{Env, Outcome};
#[cfg(feature = "gpu")]
use adv_cpu::backend::Backend;
use adv_device::surface::{Presenter, SurfaceStore, Surfaces};
#[cfg(feature = "gpu")]
use adv_machine::{Machine, thunk::Conv};
use adv_machine::{Objects, ServiceEnv};

const OUT_OF_MEMORY: u32 = 0x8007000e;
const IID: [u8; 16] = [
    0x84, 0xdb, 0x14, 0x6c, 0x33, 0xa7, 0xce, 0x11, 0xa5, 0x21, 0, 0x20, 0xaf, 0x0b, 0xe5, 0x60,
];

#[cfg(feature = "gpu")]
const METHODS: [(&str, u8); 7] = [
    ("IDirectDrawPalette::QueryInterface", 3),
    ("IDirectDrawPalette::AddRef", 1),
    ("IDirectDrawPalette::Release", 1),
    ("IDirectDrawPalette::GetCaps", 2),
    ("IDirectDrawPalette::GetEntries", 5),
    ("IDirectDrawPalette::Initialize", 4),
    ("IDirectDrawPalette::SetEntries", 5),
];

pub(super) struct Palette {
    #[cfg(feature = "gpu")]
    flags: u32,
    entries: [[u8; 4]; 256],
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn register(registry: &mut Registry) {
    for (slot, (name, argc)) in METHODS.into_iter().enumerate() {
        registry.register_with_data(
            Api {
                module: "ddraw.dll",
                name,
                conv: Conv::Stdcall { argc },
                handler: dispatch,
                level: ImplementationLevel::Implement,
            },
            slot as u64,
        );
    }
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn install<B: Backend>(machine: &mut Machine<B>) -> Result<(), String> {
    let (state, store) = machine.ext.get2_installed_mut::<State, SurfaceStore>();
    let mut memory = crate::win32_surface_memory(&mut machine.cpu);
    let table = store.alloc(METHODS.len() as u32 * 4, &mut memory)?;
    for (slot, (name, _)) in METHODS.into_iter().enumerate() {
        let thunk = machine
            .sys
            .thunks
            .publish(&mut machine.cpu, "ddraw.dll", name)
            .map_err(|e| e.to_string())?;
        let mut memory = crate::win32_surface_memory(&mut machine.cpu);
        memory
            .arg_put_u32(table + slot as u32 * 4, thunk)
            .map_err(|_| "unable to write palette vtable")?;
    }
    state.draw.palette_table = table;
    Ok(())
}

pub(in crate::ddraw) fn create_palette_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    flags: u32,
    entries: [[u8; 4]; 256],
    outer: bool,
) -> Result<Result<u32, u32>, CallError> {
    super::enter_win64(env, 4);
    let result = (|| {
        let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
        let mut memory = crate::surface_memory(env.vm.mem_mut());
        let draw = &mut state.draw;
        let Some(com) = draw.com else {
            return Ok(Err(super::INVALID_OBJECT));
        };
        if !matches!(
            com.get::<ComState>(&env.services.objects, this.into()),
            Some(owner) if matches!(owner.kind, Kind::Device) && owner.initialized
        ) {
            return Ok(Err(INVALID));
        }
        if outer {
            return Ok(Err(0x8004_0110));
        }
        if flags & 4 == 0 || flags & !(4 | 0x10 | 0x40) != 0 {
            return Ok(Err(INVALID));
        }
        let palette = Palette {
            #[cfg(feature = "gpu")]
            flags,
            entries,
        };
        let table = draw.palette_table;
        let table64 = draw.win64.as_ref().map_or(0, |w| w.palette);
        let pointer = draw.alloc_interface(store, table, table64, &mut memory)?;
        if com
            .create(&mut env.services.objects, pointer.into(), IID, palette)
            .is_none()
        {
            draw.free_interface(store, pointer);
            return Ok(Err(OUT_OF_MEMORY));
        }
        Ok(Ok(pointer))
    })();
    super::leave_win64(env);
    result
}

pub(in crate::ddraw) fn get_palette_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let draw = &env.ext.get::<State>().draw;
    let Some(com) = draw.com else {
        return Err(super::INVALID_OBJECT);
    };
    let Some(sid) = draw.surface_id(&env.services.objects, this) else {
        return Err(super::INVALID_OBJECT);
    };
    let palette = draw.surface_palettes.get(&sid).copied().unwrap_or(0);
    if palette == 0 {
        return Err(0x8876_023c);
    }
    com.add_ref::<Palette>(&mut env.services.objects, palette.into());
    Ok(palette)
}

pub(in crate::ddraw) fn set_palette_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    pointer: u32,
) -> Result<u32, CallError> {
    let result = (|| {
        let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
        let memory = crate::surface_memory(env.vm.mem_mut());
        let draw = &mut state.draw;
        let Some(com) = draw.com else {
            return Ok(super::INVALID_OBJECT);
        };
        let Some(sid) = draw.surface_id(&env.services.objects, this) else {
            return Ok(super::INVALID_OBJECT);
        };
        if !store[sid].format.indexed() {
            return Ok(INVALID);
        }
        let colors = if pointer == 0 {
            vec![[0, 0, 0, 255]; 256]
        } else {
            let Some(palette) = com.get::<Palette>(&env.services.objects, pointer.into()) else {
                return Ok(INVALID);
            };
            convert(&palette.entries)
        };
        store.set_palette(sid, 0, &colors, &memory)?;
        let previous = if pointer == 0 {
            draw.surface_palettes.remove(&sid)
        } else {
            com.add_ref::<Palette>(&mut env.services.objects, pointer.into());
            draw.surface_palettes.insert(sid, pointer)
        };
        if let Some(previous) = previous {
            release(draw, &mut env.services.objects, store, previous);
        }
        Ok(0)
    })();
    super::leave_win64(env);
    result
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn query_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    iid: [u8; 16],
) -> Result<u32, u32> {
    let Some(com) = env.ext.try_get::<State>().and_then(|s| s.draw.com) else {
        return Err(super::INVALID_OBJECT);
    };
    match com.query::<Palette>(&mut env.services.objects, this.into(), iid) {
        Ok(pointer) => Ok(pointer as u32),
        Err(QueryError::NoInterface) => Err(0x8000_4002),
        Err(QueryError::ReferenceLimit) => Err(OUT_OF_MEMORY),
        Err(QueryError::InvalidObject) => Err(super::INVALID_OBJECT),
    }
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn add_ref_op(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    env.ext
        .try_get::<State>()
        .and_then(|s| s.draw.com)
        .and_then(|com| com.add_ref::<Palette>(&mut env.services.objects, this.into()))
        .unwrap_or(0)
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn release_op(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    if env.ext.try_get::<State>().is_none() {
        return 0;
    }
    let refs = {
        let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
        release(&mut state.draw, &mut env.services.objects, store, this)
    };
    super::leave_win64(env);
    refs
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn get_caps_op(env: &ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(com) = env.ext.try_get::<State>().and_then(|s| s.draw.com) else {
        return Err(super::INVALID_OBJECT);
    };
    let Some(palette) = com.get::<Palette>(&env.services.objects, this.into()) else {
        return Err(super::INVALID_OBJECT);
    };
    Ok(palette.flags)
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn initialize_op(env: &ServiceEnv<'_>, this: u32) -> u32 {
    let Some(com) = env.ext.try_get::<State>().and_then(|s| s.draw.com) else {
        return super::INVALID_OBJECT;
    };
    if com
        .get::<Palette>(&env.services.objects, this.into())
        .is_none()
    {
        return super::INVALID_OBJECT;
    }
    super::ALREADY_INITIALIZED
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn get_entries_op(
    env: &ServiceEnv<'_>,
    this: u32,
    flags: u32,
    start: u32,
    count: u32,
) -> Result<Vec<[u8; 4]>, u32> {
    let Some(com) = env.ext.try_get::<State>().and_then(|s| s.draw.com) else {
        return Err(super::INVALID_OBJECT);
    };
    let Some(palette) = com.get::<Palette>(&env.services.objects, this.into()) else {
        return Err(super::INVALID_OBJECT);
    };
    let (start, count) = (start as usize, count as usize);
    if flags != 0 || start.saturating_add(count) > 256 {
        return Err(INVALID);
    }
    Ok(palette.entries[start..start + count].to_vec())
}

#[cfg(feature = "gpu")]
pub(in crate::ddraw) fn set_entries_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    flags: u32,
    start: u32,
    data: &[[u8; 4]],
) -> Result<u32, CallError> {
    if env.ext.try_get::<State>().is_none() {
        return Ok(super::INVALID_OBJECT);
    }
    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
    let memory = crate::surface_memory(env.vm.mem_mut());
    let draw = &mut state.draw;
    let Some(com) = draw.com else {
        return Ok(super::INVALID_OBJECT);
    };
    let Some(palette) = com.get_mut::<Palette>(&mut env.services.objects, this.into()) else {
        return Ok(super::INVALID_OBJECT);
    };
    let (start, count) = (start as usize, data.len());
    if flags != 0 || start.saturating_add(count) > 256 {
        return Ok(INVALID);
    }
    palette.entries[start..start + count].copy_from_slice(data);
    let colors = convert(&palette.entries[start..start + count]);
    for (&sid, _) in draw.surface_palettes.iter().filter(|&(_, &p)| p == this) {
        store.set_palette(sid, start as u32, &colors, &memory)?;
    }
    Ok(0)
}

pub(super) fn surface_api(env: &mut Env<'_>, method: &str, args: &[u32]) -> Outcome {
    outcome(env, |state, store, objects, memory| {
        let draw = &mut state.draw;
        let com = draw.com.unwrap();
        match method {
            "CreatePalette" => {
                memory.arg_put_u32(args[3], 0)?;
                if !matches!(com.get::<ComState>(objects, args[0].into()), Some(owner) if matches!(owner.kind, Kind::Device) && owner.initialized)
                {
                    return Ok(INVALID);
                }
                if args[4] != 0 {
                    return Ok(0x80040110);
                }
                let flags = args[1];
                if flags & 4 == 0 || flags & !(4 | 0x10 | 0x40) != 0 {
                    return Ok(INVALID);
                }
                let entries = bytemuck::pod_read_unaligned(&memory.arg_read(args[2], 1024)?);
                let palette = Palette {
                    #[cfg(feature = "gpu")]
                    flags,
                    entries,
                };
                let table = draw.palette_table;
                let pointer = draw.alloc_interface(store, table, 0, memory)?;
                if com.create(objects, pointer.into(), IID, palette).is_none() {
                    draw.free_interface(store, pointer);
                    return Ok(OUT_OF_MEMORY);
                }
                memory.arg_put_u32(args[3], pointer)?;
            }
            "GetPalette" => {
                let Some(sid) = draw.surface_id(objects, args[0]) else {
                    return Ok(INVALID);
                };
                let palette = draw.surface_palettes.get(&sid).copied().unwrap_or(0);
                memory.arg_put_u32(args[1], palette)?;
                if palette == 0 {
                    return Ok(0x8876023c);
                }
                com.add_ref::<Palette>(objects, palette.into());
            }
            "SetPalette" => {
                let Some(sid) = draw.surface_id(objects, args[0]) else {
                    return Ok(INVALID);
                };
                if !store[sid].format.indexed() {
                    return Ok(INVALID);
                }
                let pointer = args[1];
                let colors = if pointer == 0 {
                    vec![[0, 0, 0, 255]; 256]
                } else {
                    let Some(palette) = com.get::<Palette>(objects, pointer.into()) else {
                        return Ok(INVALID);
                    };
                    convert(&palette.entries)
                };
                store.set_palette(sid, 0, &colors, memory)?;
                let previous = if pointer == 0 {
                    draw.surface_palettes.remove(&sid)
                } else {
                    com.add_ref::<Palette>(objects, pointer.into());
                    draw.surface_palettes.insert(sid, pointer)
                };
                if let Some(previous) = previous {
                    release(draw, objects, store, previous);
                }
            }
            _ => unreachable!(),
        }
        Ok(0)
    })
}

#[cfg(feature = "gpu")]
fn dispatch(env: &mut Env<'_>) -> Outcome {
    let slot = env.sys.thunks.get(env.thunk).f.data as usize;
    let mut args = [0; 5];
    for (n, word) in args.iter_mut().take(METHODS[slot].1 as usize).enumerate() {
        *word = env.arg(n as u32);
    }
    outcome(env, |state, store, objects, memory| {
        let draw = &mut state.draw;
        let com = draw.com.unwrap();
        let this = args[0];
        match slot {
            0 => {
                memory.arg_put_u32(args[2], 0)?;
                let iid = memory.arg_read(args[1], 16)?.as_ref().try_into().unwrap();
                match com.query::<Palette>(objects, this.into(), iid) {
                    Ok(pointer) => memory.arg_put_u32(args[2], pointer as u32)?,
                    Err(QueryError::NoInterface) => return Ok(0x80004002),
                    Err(QueryError::ReferenceLimit) => return Ok(OUT_OF_MEMORY),
                    Err(QueryError::InvalidObject) => return Ok(INVALID),
                }
            }
            1 => return Ok(com.add_ref::<Palette>(objects, this.into()).unwrap_or(0)),
            2 => return Ok(release(draw, objects, store, this)),
            3..=6 => {
                let Some(palette) = com.get_mut::<Palette>(objects, this.into()) else {
                    return Ok(INVALID);
                };
                match slot {
                    3 => memory.arg_put_u32(args[1], palette.flags)?,
                    5 => return Ok(super::ALREADY_INITIALIZED),
                    4 | 6 => {
                        let (start, count) = (args[2] as usize, args[3] as usize);
                        if args[1] != 0 || start + count > 256 {
                            return Ok(INVALID);
                        }
                        let entries = &mut palette.entries[start..start + count];
                        if slot == 4 {
                            memory.arg_write(args[4], bytemuck::cast_slice(entries))?;
                        } else {
                            let data = memory.arg_read(args[4], count * 4)?;
                            entries.copy_from_slice(bytemuck::cast_slice(&data));
                            let colors = convert(entries);
                            for (&sid, _) in
                                draw.surface_palettes.iter().filter(|&(_, &p)| p == this)
                            {
                                store.set_palette(sid, start as u32, &colors, memory)?;
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }
        Ok(0)
    })
}

fn convert(entries: &[[u8; 4]]) -> Vec<[u8; 4]> {
    entries.iter().map(|&[r, g, b, _]| [b, g, r, 255]).collect()
}

fn outcome(
    env: &mut Env<'_>,
    call: impl FnOnce(
        &mut State,
        &mut SurfaceStore,
        &mut Objects,
        &mut dyn adv_device::surface::SurfaceMemory,
    ) -> Result<u32, CallError>,
) -> Outcome {
    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
    let mut memory = crate::win32_surface_memory(env.cpu);
    match call(state, store, &mut env.sys.objects, &mut memory) {
        Ok(hr) => Outcome::Return(hr),
        Err(error) => error.outcome(env),
    }
}

pub(in crate::ddraw) fn release(
    draw: &mut crate::ddraw::DirectDraw,
    objects: &mut Objects,
    store: &mut Surfaces<impl Presenter>,
    pointer: u32,
) -> u32 {
    let released = draw
        .com
        .and_then(|com| com.release::<Palette>(objects, pointer.into()));
    let Some(released) = released else {
        return 0;
    };
    if released.destroyed.is_some() {
        draw.free_interface(store, pointer);
    }
    released.references
}
