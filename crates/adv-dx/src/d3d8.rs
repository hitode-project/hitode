//! Direct3D 8 interface adaptation over the shared Direct3D 9 device frontend.
//! Guest-resident wrappers retain COM identities while calls through the backing
//! interfaces preserve guest hooks and the existing GPU command ownership.
//!
//! Cube textures, volume textures and volumes are adapted for completeness, but
//! the Direct3D 9 front publishes none of those interfaces yet, so their
//! wrappers stay unreachable until the host advertises them.
use std::collections::BTreeMap;

use adv_abi::com::{Com, Iid};
use adv_abi::{Conv, Registry};
use adv_cpu::backend::{Backend, GuestExt, Prot};
use adv_machine::{Env, Machine, Outcome};

mod declaration;
mod device;
mod metadata;
mod resources;
mod shaders;
#[cfg(test)]
mod tests;

const INVALID: u32 = 0x8876086c;
const UNAVAILABLE: u32 = 0x8876086a;
const OUT_OF_MEMORY: u32 = 0x8007000e;
const NO_INTERFACE: u32 = 0x80004002;
/// Reported when a reset is refused because DEFAULT resources are still alive.
const DEVICE_LOST: u32 = 0x88760868;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Factory,
    Device,
    Texture,
    CubeTexture,
    VolumeTexture,
    Surface,
    Volume,
    VertexBuffer,
    IndexBuffer,
    SwapChain,
}
impl Kind {
    fn interface9(self) -> &'static str {
        match self {
            Self::Factory => "IDirect3D9",
            Self::Device => "IDirect3DDevice9",
            Self::Texture => "IDirect3DTexture9",
            Self::CubeTexture => "IDirect3DCubeTexture9",
            Self::VolumeTexture => "IDirect3DVolumeTexture9",
            Self::Surface => "IDirect3DSurface9",
            Self::Volume => "IDirect3DVolume9",
            Self::VertexBuffer => "IDirect3DVertexBuffer9",
            Self::IndexBuffer => "IDirect3DIndexBuffer9",
            Self::SwapChain => "IDirect3DSwapChain9",
        }
    }
}
#[derive(Clone, Copy)]
struct Object {
    kind: Kind,
    inner: u32,
    device: u32,
    parent: u32,
    /// Mip level this surface was returned for; 0 for everything else.
    level: u32,
}
struct State {
    com: Com,
    allocator: crate::interop::GuestAllocator,
    tables: BTreeMap<Kind, u32>,
    wrappers: BTreeMap<(Kind, u32), u32>,
    methods: BTreeMap<(&'static str, &'static str), u32>,
    create9: u32,
    devices: BTreeMap<u32, device::Device>,
    /// D3D8 format each backing surface was created with, for ZBIAS scaling.
    surface_formats: BTreeMap<u32, u32>,
}

pub fn register(registry: &mut Registry) {
    registry.add(
        "d3d8.dll",
        "Direct3DCreate8",
        Conv::Stdcall { argc: 1 },
        create,
    );
    for (interface_index, interface) in metadata::INTERFACES.iter().enumerate() {
        for (slot, method) in interface.methods.iter().enumerate() {
            registry.add_with_data(
                "d3d8.dll",
                &format!("{}::{}", interface.name, method.name),
                Conv::Stdcall { argc: method.argc },
                dispatch,
                ((interface_index as u64) << 32) | slot as u64,
            );
        }
    }
}

/// Install after Direct3D 9, using the same assembly-owned guest allocator.
pub fn install<B: Backend>(
    machine: &mut Machine<B>,
    allocator: crate::interop::GuestAllocator,
) -> Result<(), String> {
    let mut tables = BTreeMap::new();
    for interface in metadata::INTERFACES {
        let table = machine
            .sys
            .vm
            .alloc(
                &mut machine.cpu,
                interface.methods.len() as u32 * 4,
                Prot::RW,
            )
            .map_err(|e| e.to_string())?;
        for (slot, method) in interface.methods.iter().enumerate() {
            let name = format!("{}::{}", interface.name, method.name);
            let thunk = machine
                .sys
                .thunks
                .publish(&mut machine.cpu, "d3d8.dll", &name)
                .map_err(|e| e.to_string())?;
            machine
                .cpu
                .write_u32(table + slot as u32 * 4, thunk)
                .map_err(|e| e.to_string())?;
        }
        tables.insert(interface.kind, table);
    }
    let mut methods = BTreeMap::new();
    for signature in adv_abi::signature::com_signatures()
        .iter()
        .filter(|s| s.module.starts_with("IDirect3D") && s.module.ends_with('9'))
    {
        methods.insert(
            (signature.module, signature.name),
            u32::from(signature.com_slot.unwrap()),
        );
    }
    let create9 = machine
        .sys
        .thunks
        .publish(&mut machine.cpu, "d3d9.dll", "Direct3DCreate9")
        .map_err(|e| e.to_string())?;
    let com = Com::new(&mut machine.sys.objects).ok_or("D3D8 COM namespace exhausted")?;
    machine.ext.insert(State {
        com,
        allocator,
        tables,
        wrappers: BTreeMap::new(),
        methods,
        create9,
        devices: BTreeMap::new(),
        surface_formats: BTreeMap::new(),
    });
    Ok(())
}
fn object<'a>(env: &'a Env<'_>, pointer: u32) -> Option<&'a Object> {
    env.ext.get::<State>().com.get(&env.sys.objects, pointer)
}
fn scratch(env: &mut Env<'_>, len: u32) -> Option<u32> {
    (env.ext.get::<State>().allocator.allocate)(env, len)
}
fn free(env: &mut Env<'_>, pointer: u32) {
    (env.ext.get::<State>().allocator.free)(env, pointer);
}
fn call(
    env: &mut Env<'_>,
    inner: u32,
    interface: &'static str,
    method: &'static str,
    mut args: Vec<u32>,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let slot = env
        .ext
        .get::<State>()
        .methods
        .get(&(interface, method))
        .copied();
    let target = slot.and_then(|slot| {
        env.cpu
            .read_u32(inner)
            .ok()
            .and_then(|table| env.cpu.read_u32(table + slot * 4).ok())
    });
    let Some(target) = target.filter(|&target| target != 0) else {
        return then(env, INVALID);
    };
    args.insert(0, inner);
    Outcome::call(target, args, move |env, result| then(env, result.value()))
}
fn forward(
    env: &mut Env<'_>,
    inner: u32,
    interface: &'static str,
    method: &'static str,
    args: Vec<u32>,
) -> Outcome {
    call(env, inner, interface, method, args, |_, result| {
        Outcome::Return(result)
    })
}
fn retain(env: &mut Env<'_>, pointer: u32) -> Option<u32> {
    env.ext
        .get::<State>()
        .com
        .add_ref::<Object>(&mut env.sys.objects, pointer)
}
/// Consume one backing reference, reusing the live wrapper identity.
fn wrap(
    env: &mut Env<'_>,
    kind: Kind,
    inner: u32,
    device: u32,
    parent: u32,
    level: u32,
) -> Result<u32, u32> {
    if inner == 0 {
        return Ok(0);
    }
    // Existing wrappers are handled by returned(), where the surplus backing
    // reference can be released through a guest continuation.
    if env.ext.get::<State>().wrappers.contains_key(&(kind, inner)) {
        return Err(INVALID);
    }
    let pointer = scratch(env, 4).ok_or(OUT_OF_MEMORY)?;
    let state = env.ext.get::<State>();
    let table = state.tables[&kind];
    let iid = metadata::INTERFACES
        .iter()
        .find(|i| i.kind == kind)
        .unwrap()
        .iid;
    let com = state.com;
    if env.cpu.write_u32(pointer, table).is_err() {
        free(env, pointer);
        return Err(OUT_OF_MEMORY);
    }
    let owner =
        if kind == Kind::Device || matches!(kind, Kind::Surface | Kind::Volume) && parent != 0 {
            parent
        } else {
            device
        };
    if owner != 0 && retain(env, owner).is_none() {
        free(env, pointer);
        return Err(INVALID);
    }
    if com
        .create(
            &mut env.sys.objects,
            pointer,
            iid,
            Object {
                kind,
                inner,
                device,
                parent,
                level,
            },
        )
        .is_none()
    {
        free(env, pointer);
        if owner != 0 {
            let _ = com.release::<Object>(&mut env.sys.objects, owner);
        }
        return Err(OUT_OF_MEMORY);
    }
    env.ext
        .get_mut::<State>()
        .wrappers
        .insert((kind, inner), pointer);
    if kind == Kind::Device {
        env.ext
            .get_mut::<State>()
            .devices
            .insert(pointer, device::Device::default());
    }
    Ok(pointer)
}
#[allow(clippy::too_many_arguments)]
fn finish_wrap(
    env: &mut Env<'_>,
    kind: Kind,
    inner: u32,
    device: u32,
    parent: u32,
    output: u32,
    level: u32,
) -> Outcome {
    if let Some(pointer) = env.ext.get::<State>().wrappers.get(&(kind, inner)).copied() {
        if retain(env, pointer).is_none() {
            return call(env, inner, kind.interface9(), "Release", vec![], |_, _| {
                Outcome::Return(OUT_OF_MEMORY)
            });
        }
        if env.cpu.write_u32(output, pointer).is_err() {
            // The getter added one backing reference for this call; the wrapper
            // reference is released on the same path.
            return call(
                env,
                inner,
                kind.interface9(),
                "Release",
                vec![],
                move |env, _| release(env, pointer, INVALID),
            );
        }
        return call(env, inner, kind.interface9(), "Release", vec![], |_, _| {
            Outcome::Return(0)
        });
    }
    match wrap(env, kind, inner, device, parent, level) {
        Ok(pointer) => match env.cpu.write_u32(output, pointer) {
            Ok(()) => {
                if kind == Kind::Device {
                    // A D3D8 device starts with its own defaults, not D3D9's.
                    return device::device_defaults(env, inner, pointer, |_| Outcome::Return(0));
                }
                Outcome::Return(0)
            }
            Err(_) => release(env, pointer, INVALID),
        },
        Err(error) => call(
            env,
            inner,
            kind.interface9(),
            "Release",
            vec![],
            move |_, _| Outcome::Return(error),
        ),
    }
}
#[allow(clippy::too_many_arguments)]
fn returned(
    env: &mut Env<'_>,
    inner: u32,
    interface: &'static str,
    method: &'static str,
    mut args: Vec<u32>,
    output: u32,
    kind: Kind,
    device: u32,
    parent: u32,
) -> Outcome {
    if output == 0 || env.cpu.write_u32(output, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    // A surface getter names the mip level it asks for; the wrapper keeps it so
    // a later copy into a managed texture can address the same level again.
    let level = match method {
        "GetSurfaceLevel" | "GetVolumeLevel" => args.first().copied().unwrap_or(0),
        "GetCubeMapSurface" => args.get(1).copied().unwrap_or(0),
        _ => 0,
    };
    let Some(temp) = scratch(env, 4) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    if env.cpu.write_u32(temp, 0).is_err() {
        free(env, temp);
        return Outcome::Return(OUT_OF_MEMORY);
    }
    args.push(temp);
    call(env, inner, interface, method, args, move |env, result| {
        let pointer = env.cpu.read_u32(temp).unwrap_or(0);
        free(env, temp);
        if result & 0x80000000 != 0 {
            return Outcome::Return(result);
        }
        finish_wrap(env, kind, pointer, device, parent, output, level)
    })
}
fn release(env: &mut Env<'_>, pointer: u32, result: u32) -> Outcome {
    let com = env.ext.get::<State>().com;
    let Some(released) = com.release::<Object>(&mut env.sys.objects, pointer) else {
        return Outcome::Return(INVALID);
    };
    let Some(destroyed) = released.destroyed else {
        return Outcome::Return(result);
    };
    let value = destroyed.value;
    env.ext
        .get_mut::<State>()
        .wrappers
        .remove(&(value.kind, value.inner));
    // The backing surface is going away; a later one may reuse its pointer
    // with a different format.
    if value.kind == Kind::Surface {
        env.ext
            .get_mut::<State>()
            .surface_formats
            .remove(&value.inner);
    }
    for allocation in destroyed.interfaces {
        free(env, allocation);
    }
    let mut backing = vec![(value.inner, value.kind.interface9())];
    if value.kind == Kind::Device
        && let Some(device) = env.ext.get_mut::<State>().devices.remove(&pointer)
    {
        backing.extend(device.backing_objects());
    }
    let owner = if value.kind == Kind::Device
        || matches!(value.kind, Kind::Surface | Kind::Volume) && value.parent != 0
    {
        value.parent
    } else {
        value.device
    };
    release_backing(env, backing, owner, result)
}
fn release_backing(
    env: &mut Env<'_>,
    mut backing: Vec<(u32, &'static str)>,
    owner: u32,
    result: u32,
) -> Outcome {
    let Some((pointer, interface)) = backing.pop() else {
        return if owner == 0 {
            Outcome::Return(result)
        } else {
            release(env, owner, result)
        };
    };
    call(env, pointer, interface, "Release", vec![], move |env, _| {
        release_backing(env, backing, owner, result)
    })
}
fn create(env: &mut Env<'_>) -> Outcome {
    // DirectX 8.0 programs pass 120; the 8.1 SDK passes 220.
    if !matches!(env.arg(0), 120 | 220) {
        return Outcome::Return(0);
    }
    let target = env.ext.get::<State>().create9;
    Outcome::call(target, vec![32], |env, result| {
        let inner = result.value();
        if inner == 0 {
            return Outcome::Return(0);
        }
        match wrap(env, Kind::Factory, inner, 0, 0, 0) {
            Ok(pointer) => Outcome::Return(pointer),
            Err(_) => call(env, inner, "IDirect3D9", "Release", vec![], |_, _| {
                Outcome::Return(0)
            }),
        }
    })
}
fn dispatch(env: &mut Env<'_>) -> Outcome {
    let data = env.sys.thunks.get(env.thunk).f.data;
    let interface = &metadata::INTERFACES[(data >> 32) as usize];
    let method = &interface.methods[data as u32 as usize];
    let args: Vec<u32> = (0..u32::from(method.argc))
        .map(|index| env.arg(index))
        .collect();
    let pointer = args[0];
    let Some(value) = object(env, pointer).filter(|o| o.kind == interface.kind) else {
        return Outcome::Return(INVALID);
    };
    let (inner, device, parent) = (value.inner, value.device, value.parent);
    match method.name {
        "QueryInterface" => {
            if env.cpu.write_u32(args[2], 0).is_err() {
                return Outcome::Return(INVALID);
            }
            let mut iid: Iid = [0; 16];
            if env.cpu.read(args[1], &mut iid).is_err() {
                return Outcome::Return(INVALID);
            }
            let resource = matches!(
                interface.kind,
                Kind::Texture
                    | Kind::CubeTexture
                    | Kind::VolumeTexture
                    | Kind::VertexBuffer
                    | Kind::IndexBuffer
            );
            let texture = matches!(
                interface.kind,
                Kind::Texture | Kind::CubeTexture | Kind::VolumeTexture
            );
            let resource_iid =
                adv_abi::com::parse_guid("{1b36bb7b-09b7-410a-b445-7d1430d7b33f}").unwrap();
            let base_iid =
                adv_abi::com::parse_guid("{b4211cfa-51b9-4a9f-ab78-db99b2bb678e}").unwrap();
            if iid != interface.iid
                && iid != adv_abi::com::IUNKNOWN
                && !(resource && iid == resource_iid)
                && !(texture && iid == base_iid)
            {
                return Outcome::Return(NO_INTERFACE);
            }
            if retain(env, pointer).is_none() {
                return Outcome::Return(OUT_OF_MEMORY);
            }
            if env.cpu.write_u32(args[2], pointer).is_err() {
                return release(env, pointer, INVALID);
            }
            Outcome::Return(0)
        }
        "AddRef" => Outcome::Return(retain(env, pointer).unwrap_or(0)),
        "Release" => {
            let count = env
                .ext
                .get::<State>()
                .com
                .identity::<Object>(&env.sys.objects, pointer)
                .and_then(|id| env.ext.get::<State>().com.references(&env.sys.objects, id))
                .unwrap_or(1)
                .saturating_sub(1);
            release(env, pointer, count)
        }
        "GetDevice" | "GetDirect3D" => {
            let owner = if interface.kind == Kind::Device {
                parent
            } else {
                device
            };
            if env.cpu.write_u32(args[1], 0).is_err() {
                return Outcome::Return(INVALID);
            }
            if owner == 0 || retain(env, owner).is_none() {
                return Outcome::Return(INVALID);
            }
            if env.cpu.write_u32(args[1], owner).is_err() {
                return release(env, owner, INVALID);
            }
            Outcome::Return(0)
        }
        _ if interface.kind == Kind::Factory => device::factory(env, inner, method.name, args),
        _ if interface.kind == Kind::Device => device::dispatch(env, inner, method.name, args),
        _ => resources::dispatch(env, interface.kind, method.name, args),
    }
}
