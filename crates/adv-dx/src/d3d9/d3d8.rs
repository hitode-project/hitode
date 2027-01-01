//! Direct3D 8 as a dialect of the Direct3D 9 host objects.
//!
//! A Direct3D 8 factory or device is a Direct3D 9 one whose objects carry
//! Direct3D 8 vtables and IIDs. A slot whose Direct3D 9 method has the same
//! stack contract and meaning shares that method's thunk (and its direct body);
//! the other slots have handlers here that call the Direct3D 9 Rust functions.
use super::*;
use adv_abi::gfx_iids::{
    IID_IDIRECT3D8, IID_IDIRECT3DBASETEXTURE8, IID_IDIRECT3DDEVICE8, IID_IDIRECT3DINDEXBUFFER8,
    IID_IDIRECT3DRESOURCE8, IID_IDIRECT3DSURFACE8, IID_IDIRECT3DSWAPCHAIN8, IID_IDIRECT3DTEXTURE8,
    IID_IDIRECT3DVERTEXBUFFER8,
};
use adv_abi::types::{D3DADAPTER_IDENTIFIER9, D3DCAPS9, D3DDISPLAYMODE};

/// Direct3D 9 interfaces and the Direct3D 8 interfaces that face them.
/// Declarations, shaders and state blocks have no Direct3D 8 interface: the
/// guest names them by handle, and their objects keep Direct3D 9 vtables.
const FACES: [(&str, &str); 7] = [
    ("IDirect3D9", "IDirect3D8"),
    ("IDirect3DDevice9", "IDirect3DDevice8"),
    ("IDirect3DTexture9", "IDirect3DTexture8"),
    ("IDirect3DSurface9", "IDirect3DSurface8"),
    ("IDirect3DVertexBuffer9", "IDirect3DVertexBuffer8"),
    ("IDirect3DIndexBuffer9", "IDirect3DIndexBuffer8"),
    ("IDirect3DSwapChain9", "IDirect3DSwapChain8"),
];
const IIDS: [(Iid, Iid); 9] = [
    (IID_FACTORY, IID_IDIRECT3D8),
    (IID_DEVICE, IID_IDIRECT3DDEVICE8),
    (resources::IID_RESOURCE, IID_IDIRECT3DRESOURCE8),
    (resources::IID_BASE_TEXTURE, IID_IDIRECT3DBASETEXTURE8),
    (resources::IID_TEXTURE, IID_IDIRECT3DTEXTURE8),
    (resources::IID_SURFACE, IID_IDIRECT3DSURFACE8),
    (buffers::IID_VERTEX, IID_IDIRECT3DVERTEXBUFFER8),
    (buffers::IID_INDEX, IID_IDIRECT3DINDEXBUFFER8),
    (swapchain::IID_SWAP_CHAIN, IID_IDIRECT3DSWAPCHAIN8),
];

/// The vtable and IID an object of `dialect` gets for a Direct3D 9 face.
pub(super) fn face(dialect: Dialect, interface: &'static str, iid: Iid) -> (&'static str, Iid) {
    if dialect == Dialect::D3D9 {
        return (interface, iid);
    }
    let interface = FACES
        .iter()
        .find(|(nine, _)| *nine == interface)
        .map_or(interface, |(_, eight)| eight);
    let iid = IIDS
        .iter()
        .find(|(nine, _)| *nine == iid)
        .map_or(iid, |(_, eight)| *eight);
    (interface, iid)
}

/// Direct3D 8 slots served by the Direct3D 9 method of the same name: same
/// stack words, same structures, same reference counting.
const SHARED: [(&str, &[&str]); 7] = [
    (
        "IDirect3D8",
        &[
            "QueryInterface",
            "AddRef",
            "Release",
            "RegisterSoftwareDevice",
            "GetAdapterCount",
            "GetAdapterDisplayMode",
            "CheckDeviceType",
            "CheckDeviceFormat",
            "CheckDepthStencilMatch",
            "GetAdapterMonitor",
        ],
    ),
    (
        "IDirect3DDevice8",
        &[
            "QueryInterface",
            "AddRef",
            "Release",
            "TestCooperativeLevel",
            "GetAvailableTextureMem",
            "GetDirect3D",
            "GetCreationParameters",
            "SetCursorProperties",
            "SetCursorPosition",
            "ShowCursor",
            "Present",
            "UpdateTexture",
            "GetDepthStencilSurface",
            "BeginScene",
            "EndScene",
            "Clear",
            "SetTransform",
            "GetTransform",
            "MultiplyTransform",
            "SetViewport",
            "GetViewport",
            "SetMaterial",
            "GetMaterial",
            "SetLight",
            "GetLight",
            "LightEnable",
            "GetLightEnable",
            "SetClipPlane",
            "GetClipPlane",
            "BeginStateBlock",
            "SetClipStatus",
            "GetClipStatus",
            "GetTexture",
            "SetTexture",
            "ValidateDevice",
            "SetPaletteEntries",
            "GetPaletteEntries",
            "SetCurrentTexturePalette",
            "GetCurrentTexturePalette",
            "DrawPrimitive",
            "DrawPrimitiveUP",
            "DrawIndexedPrimitiveUP",
            "SetPixelShader",
            "DrawRectPatch",
            "DrawTriPatch",
            "DeletePatch",
        ],
    ),
    (
        "IDirect3DTexture8",
        &[
            "QueryInterface",
            "AddRef",
            "Release",
            "GetDevice",
            "SetPrivateData",
            "GetPrivateData",
            "FreePrivateData",
            "SetPriority",
            "GetPriority",
            "PreLoad",
            "GetType",
            "SetLOD",
            "GetLOD",
            "GetLevelCount",
            "GetSurfaceLevel",
            "LockRect",
            "UnlockRect",
            "AddDirtyRect",
        ],
    ),
    (
        "IDirect3DSurface8",
        &[
            "QueryInterface",
            "AddRef",
            "Release",
            "GetDevice",
            "SetPrivateData",
            "GetPrivateData",
            "FreePrivateData",
            "GetContainer",
            "LockRect",
            "UnlockRect",
        ],
    ),
    ("IDirect3DVertexBuffer8", BUFFER),
    ("IDirect3DIndexBuffer8", BUFFER),
    (
        "IDirect3DSwapChain8",
        &["QueryInterface", "AddRef", "Release", "GetBackBuffer"],
    ),
];
const BUFFER: &[&str] = &[
    "QueryInterface",
    "AddRef",
    "Release",
    "GetDevice",
    "SetPrivateData",
    "GetPrivateData",
    "FreePrivateData",
    "SetPriority",
    "GetPriority",
    "PreLoad",
    "GetType",
    "Lock",
    "Unlock",
    "GetDesc",
];
/// Shared slots whose Direct3D 9 method has another name.
const RENAMED: [(&str, &str); 4] = [
    (
        "IDirect3DDevice8::SetVertexShaderConstant",
        "IDirect3DDevice9::SetVertexShaderConstantF",
    ),
    (
        "IDirect3DDevice8::GetVertexShaderConstant",
        "IDirect3DDevice9::GetVertexShaderConstantF",
    ),
    (
        "IDirect3DDevice8::SetPixelShaderConstant",
        "IDirect3DDevice9::SetPixelShaderConstantF",
    ),
    (
        "IDirect3DDevice8::GetPixelShaderConstant",
        "IDirect3DDevice9::GetPixelShaderConstantF",
    ),
];

/// The module and method a Direct3D 8 slot's thunk is published under.
fn source(interface: &'static str, method: &str) -> (&'static str, String) {
    let name = format!("{interface}::{method}");
    if let Some((_, nine)) = RENAMED.iter().find(|(eight, _)| *eight == name) {
        return ("d3d9.dll", (*nine).to_owned());
    }
    let shared = SHARED
        .iter()
        .find(|(eight, _)| *eight == interface)
        .is_some_and(|(_, methods)| methods.contains(&method));
    if shared {
        let nine = FACES
            .iter()
            .find(|(_, eight)| *eight == interface)
            .unwrap()
            .0;
        ("d3d9.dll", format!("{nine}::{method}"))
    } else {
        ("d3d8.dll", name)
    }
}

/// Build the Direct3D 8 vtables next to the Direct3D 9 ones.
pub(super) fn install<B: Backend>(
    machine: &mut Machine<B>,
    tables: &mut BTreeMap<&'static str, u32>,
) -> Result<(), String> {
    for (_, interface) in FACES {
        let signatures: Vec<_> = adv_abi::signature::com_signatures()
            .iter()
            .filter(|s| s.module == interface)
            .collect();
        if signatures.is_empty() {
            return Err(format!("missing COM metadata: {interface}"));
        }
        let table = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, signatures.len() as u32 * 4, Prot::RW)
            .map_err(|e| e.to_string())?;
        for signature in signatures {
            let (module, method) = source(interface, signature.name);
            let thunk = machine
                .sys
                .thunks
                .publish(&mut machine.cpu, module, &method)
                .map_err(|e| e.to_string())?;
            if let Some(body) = direct::lookup(&method)
                && let Some(index) = machine.sys.thunks.published_index(module, &method)
            {
                machine.sys.bind_thunk_body(index, body);
            }
            let slot = signature.com_slot.unwrap();
            machine
                .cpu
                .write_u32(table + u32::from(slot) * 4, thunk)
                .map_err(|e| e.to_string())?;
        }
        tables.insert(interface, table);
    }
    Ok(())
}

pub(super) fn register(registry: &mut Registry) {
    for api in [
        create_ABI,
        identifier_ABI,
        mode_count_ABI,
        mode_ABI,
        check_multisample_ABI,
        factory_caps_ABI,
        create_device_ABI,
    ] {
        registry.register(api);
    }
    device::register(registry);
    objects::register(registry);
    state::register(registry);
    state::register_bindings(registry);
    handles::register(registry);
    copy::register(registry);
}

#[win32(d3d8, name = "Direct3DCreate8", level = implement)]
fn create(env: &mut Env<'_>, version: u32) -> GuestPtr<()> {
    // D3D_SDK_VERSION 220 (the DirectX 8.1 SDK); 120 is DirectX 8.0.
    if !matches!(version, 120 | 220) {
        return GuestPtr::new(0);
    }
    let factory = env.with_service_env(|env| {
        object(
            env,
            "IDirect3D9",
            IID_FACTORY,
            Payload::Factory(Dialect::D3D8),
        )
    });
    GuestPtr::new(factory.map_or(0, |(pointer, _)| pointer))
}

#[win32(d3d8, name = "IDirect3D8::GetAdapterIdentifier", level = implement)]
fn identifier(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    flags: u32,
    output: GuestPtr<AdapterIdentifier>,
) -> u32 {
    let Some(scratch) = Scratch::<D3DADAPTER_IDENTIFIER9>::new(env) else {
        return OUT_OF_MEMORY;
    };
    let code = capabilities::identifier(env, this, adapter, flags, scratch.pointer());
    scratch.finish(env, code, output, |nine| AdapterIdentifier {
        Driver: nine.Driver,
        Description: nine.Description,
        DriverVersion: nine.DriverVersion,
        VendorId: nine.VendorId,
        DeviceId: nine.DeviceId,
        SubSysId: nine.SubSysId,
        Revision: nine.Revision,
        DeviceIdentifier: nine.DeviceIdentifier,
        WHQLLevel: nine.WHQLLevel,
    })
}
/// Direct3D 8 lists every display format's modes together; the adapter
/// describes the one X8R8G8B8 desktop mode.
#[win32(d3d8, name = "IDirect3D8::GetAdapterModeCount", level = implement)]
fn mode_count(env: &mut Env<'_>, this: GuestPtr<()>, adapter: u32) -> u32 {
    capabilities::mode_count(env, this, adapter, 22)
}
#[win32(d3d8, name = "IDirect3D8::EnumAdapterModes", level = implement)]
fn mode(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    index: u32,
    output: GuestPtr<D3DDISPLAYMODE>,
) -> u32 {
    capabilities::mode(env, this, adapter, 22, index, output)
}
#[win32(d3d8, name = "IDirect3D8::CheckDeviceMultiSampleType", level = implement)]
fn check_multisample(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    format: u32,
    windowed: i32,
    samples: i32,
) -> u32 {
    let none = GuestPtr::new(0);
    capabilities::check_multisample(env, this, adapter, kind, format, windowed, samples, none)
}
#[win32(d3d8, name = "IDirect3D8::GetDeviceCaps", level = implement)]
fn factory_caps(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    output: GuestPtr<Caps>,
) -> u32 {
    let Some(scratch) = Scratch::<D3DCAPS9>::new(env) else {
        return OUT_OF_MEMORY;
    };
    let code = capabilities::factory_caps(env, this, adapter, kind, scratch.pointer());
    scratch.finish(env, code, output, caps)
}
/// D3DCAPS8 is the first 212 bytes of D3DCAPS9, limited to the shader models
/// Direct3D 8 names, with the two capabilities Direct3D 9 retired.
pub(super) fn caps(nine: D3DCAPS9) -> Caps {
    let mut eight: Caps = bytemuck::pod_read_unaligned(&bytemuck::bytes_of(&nine)[..212]);
    eight.VertexShaderVersion = eight.VertexShaderVersion.min(0xfffe_0101);
    eight.MaxVertexShaderConst = eight.MaxVertexShaderConst.min(96);
    eight.PixelShaderVersion = eight.PixelShaderVersion.min(0xffff_0104);
    eight.PrimitiveMiscCaps &= !capabilities::MRT_CAPS;
    eight.RasterCaps |= 0x4000; // D3DPRASTERCAPS_ZBIAS
    eight.Caps2 &= !capabilities::CAN_AUTOGEN_MIPMAP;
    eight.Caps2 |= 0x8_0000; // D3DCAPS2_CANRENDERWINDOWED
    eight
}
#[win32(d3d8, name = "IDirect3D8::CreateDevice", level = implement)]
fn create_device(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    focus: Handle,
    flags: u32,
    parameters: GuestPtr<PresentParameters>,
    output: GuestPtr<u32>,
) -> Outcome {
    let parameters = Presentation::Eight(parameters);
    create_device_from(env, this, adapter, kind, focus, flags, parameters, output)
}

/// A Direct3D 9 query's result, written to guest scratch memory and then
/// converted into the Direct3D 8 structure the guest asked for.
struct Scratch<T> {
    pointer: u32,
    kind: std::marker::PhantomData<T>,
}
impl<T: bytemuck::Pod> Scratch<T> {
    fn new(env: &mut Env<'_>) -> Option<Self> {
        Some(Self {
            pointer: env.with_service_env(|env| alloc(env, std::mem::size_of::<T>() as u32))?,
            kind: std::marker::PhantomData,
        })
    }
    fn pointer(&self) -> GuestPtr<T> {
        GuestPtr::new(self.pointer)
    }
    fn release(self, env: &mut Env<'_>) {
        env.with_service_env(|env| free(env, self.pointer));
    }
    /// Release the scratch, converting its value into `output` on success.
    fn finish<U: bytemuck::Pod>(
        self,
        env: &mut Env<'_>,
        code: u32,
        output: GuestPtr<U>,
        convert: impl FnOnce(T) -> U,
    ) -> u32 {
        let value = self.pointer().read(env.cpu);
        self.release(env);
        match value {
            Ok(value) if code == 0 => match output.write(env.cpu, convert(value)) {
                Ok(()) => 0,
                Err(_) => INVALID,
            },
            _ => code,
        }
    }
}

/// D3DPRESENT_PARAMETERS as d3d8.h declares it.
#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct PresentParameters {
    pub BackBufferWidth: u32,
    pub BackBufferHeight: u32,
    pub BackBufferFormat: u32,
    pub BackBufferCount: u32,
    pub MultiSampleType: i32,
    pub SwapEffect: i32,
    pub hDeviceWindow: u32,
    pub Windowed: i32,
    pub EnableAutoDepthStencil: i32,
    pub AutoDepthStencilFormat: u32,
    pub Flags: u32,
    pub FullScreen_RefreshRateInHz: u32,
    pub FullScreen_PresentationInterval: u32,
}
const _: () = assert!(std::mem::size_of::<PresentParameters>() == 52);
/// D3DSURFACE_DESC as d3d8.h declares it: Size replaces MultiSampleQuality.
#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct SurfaceDesc {
    pub Format: u32,
    pub Type: i32,
    pub Usage: u32,
    pub Pool: i32,
    pub Size: u32,
    pub MultiSampleType: i32,
    pub Width: u32,
    pub Height: u32,
}
const _: () = assert!(std::mem::size_of::<SurfaceDesc>() == 32);
/// D3DADAPTER_IDENTIFIER8: the Direct3D 9 record without DeviceName.
#[allow(non_snake_case)]
#[repr(C, packed(4))]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct AdapterIdentifier {
    pub Driver: [i8; 512],
    pub Description: [i8; 512],
    pub DriverVersion: i64,
    pub VendorId: u32,
    pub DeviceId: u32,
    pub SubSysId: u32,
    pub Revision: u32,
    pub DeviceIdentifier: [u32; 4],
    pub WHQLLevel: u32,
}
const _: () = assert!(std::mem::size_of::<AdapterIdentifier>() == 1068);
const _: () = assert!(std::mem::offset_of!(AdapterIdentifier, DriverVersion) == 1024);
/// D3DCAPS8: the first 53 fields of D3DCAPS9.
#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct Caps {
    pub DeviceType: i32,
    pub AdapterOrdinal: u32,
    pub Caps: u32,
    pub Caps2: u32,
    pub Caps3: u32,
    pub PresentationIntervals: u32,
    pub CursorCaps: u32,
    pub DevCaps: u32,
    pub PrimitiveMiscCaps: u32,
    pub RasterCaps: u32,
    pub Rest: [u32; 39],
    pub VertexShaderVersion: u32,
    pub MaxVertexShaderConst: u32,
    pub PixelShaderVersion: u32,
    pub MaxPixelShaderValue: f32,
}
const _: () = assert!(std::mem::size_of::<Caps>() == 212);
const _: () = assert!(std::mem::offset_of!(Caps, VertexShaderVersion) == 196);

/// Where a device's present parameters live, in its dialect's layout.
#[derive(Clone, Copy)]
pub(super) enum Presentation {
    Nine(GuestPtr<D3DPRESENT_PARAMETERS>),
    Eight(GuestPtr<PresentParameters>),
}
const COPY_VSYNC: i32 = 4;
const RATE_UNLIMITED: u32 = 0x7fff_ffff;
const INTERVAL_IMMEDIATE: u32 = 0x8000_0000;
impl Presentation {
    /// The parameters in Direct3D 9 terms. A Direct3D 8 window presents
    /// without waiting for vertical blank unless it asked for COPY_VSYNC.
    pub(super) fn read(
        self,
        cpu: &dyn adv_cpu::backend::Guest,
    ) -> Result<D3DPRESENT_PARAMETERS, u32> {
        let eight = match self {
            Self::Nine(pointer) => return pointer.read(cpu).map_err(|_| INVALID),
            Self::Eight(pointer) => pointer.read(cpu).map_err(|_| INVALID)?,
        };
        let windowed = eight.Windowed != 0;
        if windowed && eight.FullScreen_PresentationInterval != 0 {
            return Err(INVALID);
        }
        let interval = match (windowed, eight.SwapEffect) {
            (true, COPY_VSYNC) => 1,
            (true, _) => INTERVAL_IMMEDIATE,
            (false, _) => eight.FullScreen_PresentationInterval,
        };
        Ok(D3DPRESENT_PARAMETERS {
            BackBufferWidth: eight.BackBufferWidth,
            BackBufferHeight: eight.BackBufferHeight,
            BackBufferFormat: eight.BackBufferFormat,
            BackBufferCount: eight.BackBufferCount,
            MultiSampleType: eight.MultiSampleType,
            MultiSampleQuality: 0,
            SwapEffect: if eight.SwapEffect == COPY_VSYNC {
                3
            } else {
                eight.SwapEffect
            },
            hDeviceWindow: eight.hDeviceWindow,
            Windowed: eight.Windowed,
            EnableAutoDepthStencil: eight.EnableAutoDepthStencil,
            AutoDepthStencilFormat: eight.AutoDepthStencilFormat,
            Flags: eight.Flags,
            FullScreen_RefreshRateInHz: match eight.FullScreen_RefreshRateInHz {
                RATE_UNLIMITED => 0,
                rate => rate,
            },
            PresentationInterval: interval,
        })
    }
    pub(super) fn writable(self, cpu: &dyn adv_cpu::backend::Guest) -> bool {
        let (address, len) = match self {
            Self::Nine(pointer) => (pointer.addr(), std::mem::size_of::<D3DPRESENT_PARAMETERS>()),
            Self::Eight(pointer) => (pointer.addr(), std::mem::size_of::<PresentParameters>()),
        };
        adv_abi::guest::check_range(cpu, address, len as u32, Prot::WRITE).is_ok()
    }
    /// Return the completed parameters. Direct3D 8 keeps its own spellings
    /// of the swap effect, refresh rate and interval it passed in.
    pub(super) fn write(
        self,
        cpu: &mut dyn adv_cpu::backend::Guest,
        nine: D3DPRESENT_PARAMETERS,
    ) -> Result<(), ()> {
        match self {
            Self::Nine(pointer) => pointer.write(cpu, nine).map_err(drop),
            Self::Eight(pointer) => {
                let eight = pointer.read(cpu).map_err(drop)?;
                let completed = PresentParameters {
                    BackBufferWidth: nine.BackBufferWidth,
                    BackBufferHeight: nine.BackBufferHeight,
                    BackBufferFormat: nine.BackBufferFormat,
                    BackBufferCount: nine.BackBufferCount,
                    hDeviceWindow: nine.hDeviceWindow,
                    AutoDepthStencilFormat: nine.AutoDepthStencilFormat,
                    ..eight
                };
                pointer.write(cpu, completed).map_err(drop)
            }
        }
    }
}

mod copy;
mod device;
mod handles;
mod objects;
mod state;
mod vsd;
pub(super) use handles::{Handles, release as release_handles};
#[cfg(test)]
pub(super) mod tests;

/// Run `then` on the outcome `outcome` ends with, after any guest call,
/// wait or deferral it starts.
pub(super) fn after(
    env: &mut Env<'_>,
    outcome: Outcome,
    then: impl FnOnce(&mut Env<'_>, Outcome) -> Outcome + 'static,
) -> Outcome {
    match outcome {
        Outcome::Call {
            target,
            args,
            then: resume,
            stack,
            unwindable,
        } => Outcome::Call {
            target,
            args,
            stack,
            unwindable,
            then: Box::new(move |env, value| {
                let outcome = resume(env, value);
                after(env, outcome, then)
            }),
        },
        Outcome::Block {
            wait,
            then: resume,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, value| {
                let outcome = resume(env, value);
                after(env, outcome, then)
            }),
        },
        Outcome::Defer { then: resume } => Outcome::defer(move |env| {
            let outcome = resume(env);
            after(env, outcome, then)
        }),
        outcome => then(env, outcome),
    }
}
