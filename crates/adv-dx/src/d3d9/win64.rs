//! Microsoft x64 entries for Direct3D 9 exports and COM interfaces.
//!
//! They run the full handlers the Win32 entries run, or what those do once they
//! have read their arguments. [`direct::win64`] answers hot device and state-block
//! calls first, and whatever it stops for finishes here, so every body there has
//! an entry.
use super::presentation::{Argument, region_length};
use super::shaders::{ConstantKind, stateblocks};
use super::*;
use crate::fixed::Setting;
use crate::shader::Stage;
use crate::win64::{Call, Entry, Interface, entries, handle, wide_handle};
use adv_abi::com::Iid;
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_abi::types::{
    D3DDEVICE_CREATION_PARAMETERS, D3DDISPLAYMODE, D3DDISPLAYMODEEX, D3DPRESENT_PARAMETERS,
    D3DSURFACE_DESC, D3DVIEWPORT9,
};
use adv_cpu::amd64::Access as Reach;
use adv_machine::{ServiceEnv, ServiceOutcome};

mod device;
mod objects;

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
struct PresentParameters64 {
    BackBufferWidth: u32,
    BackBufferHeight: u32,
    BackBufferFormat: u32,
    BackBufferCount: u32,
    MultiSampleType: i32,
    MultiSampleQuality: u32,
    SwapEffect: i32,
    _pad0: u32,
    hDeviceWindow: Handle64,
    Windowed: i32,
    EnableAutoDepthStencil: i32,
    AutoDepthStencilFormat: u32,
    Flags: u32,
    FullScreen_RefreshRateInHz: u32,
    PresentationInterval: u32,
}
const _: () = assert!(size_of::<PresentParameters64>() == 64);
const _: () = assert!(std::mem::offset_of!(PresentParameters64, hDeviceWindow) == 32);
const _: () = assert!(std::mem::offset_of!(PresentParameters64, Windowed) == 40);

impl PresentParameters64 {
    fn into_nine(self) -> D3DPRESENT_PARAMETERS {
        D3DPRESENT_PARAMETERS {
            BackBufferWidth: self.BackBufferWidth,
            BackBufferHeight: self.BackBufferHeight,
            BackBufferFormat: self.BackBufferFormat,
            BackBufferCount: self.BackBufferCount,
            MultiSampleType: self.MultiSampleType,
            MultiSampleQuality: self.MultiSampleQuality,
            SwapEffect: self.SwapEffect,
            hDeviceWindow: handle(self.hDeviceWindow),
            Windowed: self.Windowed,
            EnableAutoDepthStencil: self.EnableAutoDepthStencil,
            AutoDepthStencilFormat: self.AutoDepthStencilFormat,
            Flags: self.Flags,
            FullScreen_RefreshRateInHz: self.FullScreen_RefreshRateInHz,
            PresentationInterval: self.PresentationInterval,
        }
    }

    fn from_nine(nine: D3DPRESENT_PARAMETERS) -> Self {
        Self {
            BackBufferWidth: nine.BackBufferWidth,
            BackBufferHeight: nine.BackBufferHeight,
            BackBufferFormat: nine.BackBufferFormat,
            BackBufferCount: nine.BackBufferCount,
            MultiSampleType: nine.MultiSampleType,
            MultiSampleQuality: nine.MultiSampleQuality,
            SwapEffect: nine.SwapEffect,
            _pad0: 0,
            hDeviceWindow: wide_handle(nine.hDeviceWindow),
            Windowed: nine.Windowed,
            EnableAutoDepthStencil: nine.EnableAutoDepthStencil,
            AutoDepthStencilFormat: nine.AutoDepthStencilFormat,
            Flags: nine.Flags,
            FullScreen_RefreshRateInHz: nine.FullScreen_RefreshRateInHz,
            PresentationInterval: nine.PresentationInterval,
        }
    }
}

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
struct CreationParameters64 {
    AdapterOrdinal: u32,
    DeviceType: i32,
    hFocusWindow: Handle64,
    BehaviorFlags: u32,
    _pad0: u32,
}
const _: () = assert!(size_of::<CreationParameters64>() == 24);
const _: () = assert!(std::mem::offset_of!(CreationParameters64, hFocusWindow) == 8);
const _: () = assert!(std::mem::offset_of!(CreationParameters64, BehaviorFlags) == 16);

impl CreationParameters64 {
    fn from_nine(nine: D3DDEVICE_CREATION_PARAMETERS) -> Self {
        Self {
            AdapterOrdinal: nine.AdapterOrdinal,
            DeviceType: nine.DeviceType,
            hFocusWindow: wide_handle(nine.hFocusWindow),
            BehaviorFlags: nine.BehaviorFlags,
            _pad0: 0,
        }
    }
}

trait IntoServiceOutcome {
    fn into_service_outcome(self) -> ServiceOutcome;
}
impl IntoServiceOutcome for u32 {
    fn into_service_outcome(self) -> ServiceOutcome {
        ServiceOutcome::Return(self)
    }
}
impl IntoServiceOutcome for ServiceOutcome {
    fn into_service_outcome(self) -> ServiceOutcome {
        self
    }
}

/// An entry that passes its values to a full handler.
macro_rules! forward {
    ($($name:ident = $handler:path, ($($argument:ident: $type:ty),*);)+) => {$(
        fn $name(
            call: &mut Call<'_>,
            (this, $($argument,)*): (Interface, $($type,)*),
        ) -> ServiceOutcome {
            let env = &mut call.env();
            let outcome = $handler(env, this.0, $($argument.value()),*).into_service_outcome();
            resources::finish_private_releases(env, outcome)
        }
    )+};
}

fn write_interface(call: &mut Call<'_>, out: GuestPtr64<u64>, pointer: u32) -> ServiceOutcome {
    if call.write(out, u64::from(pointer)).is_err() {
        release(&mut call.env(), pointer);
        return ServiceOutcome::Return(INVALID);
    }
    ServiceOutcome::Return(0)
}

fn write_display_mode_ex(
    call: &mut Call<'_>,
    out: GuestPtr64<D3DDISPLAYMODEEX>,
    rotation: GuestPtr64<u32>,
    display: D3DDISPLAYMODE,
) -> ServiceOutcome {
    if out.is_null() {
        return if rotation.is_null() {
            ServiceOutcome::Return(INVALID)
        } else {
            ServiceOutcome::Return(call.write(rotation, 1u32).map_or(INVALID, |()| 0))
        };
    }
    let size = size_of::<D3DDISPLAYMODEEX>() as u32;
    if call.read(out.cast::<u32>()).ok() != Some(size)
        || (!rotation.is_null() && call.check(rotation, Reach::Write).is_err())
    {
        return ServiceOutcome::Return(INVALID);
    }
    let mode = D3DDISPLAYMODEEX {
        Size: size,
        Width: display.Width,
        Height: display.Height,
        RefreshRate: display.RefreshRate,
        Format: display.Format,
        ScanLineOrdering: 1,
    };
    if call.write(out, mode).is_err()
        || (!rotation.is_null() && call.write(rotation, 1u32).is_err())
    {
        return ServiceOutcome::Return(INVALID);
    }
    ServiceOutcome::Return(0)
}

fn query_interface(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, GuestPtr64<u64>),
) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let Ok(iid) = call.read(iid) else {
        return ServiceOutcome::Return(INVALID);
    };
    let pointer = match query_iid(&mut call.env(), this.0, iid) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn add_ref_entry(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(add_ref(&mut call.env(), this.0).unwrap_or(0))
}

fn release_entry(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    let env = &mut call.env();
    let outcome = release_op(env, this.0);
    resources::finish_private_releases(env, outcome)
}

pub(crate) fn lookup(name: &str) -> Option<Entry> {
    hot_table::lookup(name)
        .or_else(|| device::lookup(name))
        .or_else(|| objects::lookup(name))
}

#[cfg(test)]
pub(super) fn all_method_tables() -> Vec<&'static [&'static str]> {
    let mut tables = vec![hot_table::METHODS, device::METHODS, device::EXTRA_METHODS];
    tables.extend(objects::method_tables());
    tables
}

fn key(interface: Interface) -> GuestPtr<()> {
    GuestPtr::new(interface.0)
}

/// An argument as the full handlers take it.
trait Value {
    type Value;
    fn value(self) -> Self::Value;
}
impl Value for Interface {
    type Value = u32;
    fn value(self) -> u32 {
        self.0
    }
}
macro_rules! plain {
    ($($type:ty)+) => {$(
        impl Value for $type {
            type Value = Self;
            fn value(self) -> Self {
                self
            }
        }
    )+};
}
plain!(i32 u32 f32);

mod hot_table {
    use super::*;
    entries!(pub(super) fn lookup {
        "IDirect3DDevice9" {
            SetRenderState => set_render,
            SetTextureStageState => set_stage,
            SetSamplerState => set_sampler,
            SetFVF => set_fvf,
            SetVertexShader => set_vertex_shader,
            SetPixelShader => set_pixel_shader,
            SetVertexDeclaration => set_declaration,
            SetStreamSource => set_stream,
            SetStreamSourceFreq => set_stream_freq,
            SetIndices => set_indices,
            SetTexture => set_texture,
            SetNPatchMode => set_npatch,
            SetRenderTarget => set_target,
            SetDepthStencilSurface => set_depth,
            BeginScene => begin_scene,
            EndScene => end_scene,
            DrawPrimitive => draw,
            DrawIndexedPrimitive => draw_indexed,
            Present => present,
            GetRenderState => get_render,
            GetTextureStageState => get_stage,
            GetSamplerState => get_sampler,
            GetFVF => get_fvf,
            GetStreamSourceFreq => get_stream_freq,
            SetViewport => set_viewport,
            GetViewport => get_viewport,
            SetScissorRect => set_scissor,
            GetScissorRect => get_scissor,
            SetTransform => set_transform,
            GetTransform => get_transform,
            MultiplyTransform => multiply_transform,
            SetClipPlane => set_clip_plane,
            GetClipPlane => get_clip_plane,
            SetVertexShaderConstantF => set_constants(Stage::Vertex, ConstantKind::Float),
            GetVertexShaderConstantF => get_constants(Stage::Vertex, ConstantKind::Float),
            SetVertexShaderConstantI => set_constants(Stage::Vertex, ConstantKind::Integer),
            GetVertexShaderConstantI => get_constants(Stage::Vertex, ConstantKind::Integer),
            SetVertexShaderConstantB => set_constants(Stage::Vertex, ConstantKind::Boolean),
            GetVertexShaderConstantB => get_constants(Stage::Vertex, ConstantKind::Boolean),
            SetPixelShaderConstantF => set_constants(Stage::Pixel, ConstantKind::Float),
            GetPixelShaderConstantF => get_constants(Stage::Pixel, ConstantKind::Float),
            SetPixelShaderConstantI => set_constants(Stage::Pixel, ConstantKind::Integer),
            GetPixelShaderConstantI => get_constants(Stage::Pixel, ConstantKind::Integer),
            SetPixelShaderConstantB => set_constants(Stage::Pixel, ConstantKind::Boolean),
            GetPixelShaderConstantB => get_constants(Stage::Pixel, ConstantKind::Boolean),
        }
        "IDirect3DStateBlock9" {
            Capture => capture,
            Apply => apply,
        }
        "IDirect3DTexture9" {
            GetLevelDesc => get_level_desc,
        }
        "IDirect3DDevice9Ex" {
            PresentEx => present_ex,
        }
        "IDirect3DSwapChain9" {
            Present => present_chain,
        }
    });
}

fn set_vertex_shader(
    call: &mut Call<'_>,
    (this, shader): (Interface, Interface),
) -> ServiceOutcome {
    let env = &mut call.env();
    let outcome =
        ServiceOutcome::Return(shaders::set_shader_op(env, this.0, shader.0, Stage::Vertex));
    resources::finish_private_releases(env, outcome)
}

fn set_pixel_shader(call: &mut Call<'_>, (this, shader): (Interface, Interface)) -> ServiceOutcome {
    let env = &mut call.env();
    let outcome =
        ServiceOutcome::Return(shaders::set_shader_op(env, this.0, shader.0, Stage::Pixel));
    resources::finish_private_releases(env, outcome)
}

fn set_indices(call: &mut Call<'_>, (this, buffer): (Interface, Interface)) -> ServiceOutcome {
    let env = &mut call.env();
    let outcome = ServiceOutcome::Return(buffers::set_indices_from(env, this.0, buffer.0, 0));
    resources::finish_private_releases(env, outcome)
}

forward! {
    set_render = fixed::set_render_op, (state: i32, value: u32);
    set_stage = fixed::set_stage_op, (stage: u32, kind: i32, value: u32);
    set_sampler = fixed::set_sampler_op, (sampler: u32, kind: i32, value: u32);
    set_fvf = fixed::set_fvf_op, (fvf: u32);
    set_declaration = declaration::set_op, (declaration: Interface);
    set_stream = buffers::set_stream_op,
        (stream: u32, buffer: Interface, offset: u32, stride: u32);
    set_stream_freq = buffers::set_stream_freq_op, (stream: u32, setting: u32);
    set_texture = resources::set_texture_op, (stage: u32, texture: Interface);
    set_npatch = creation::set_npatch_op, (segments: f32);
    set_target = targets::set_op, (index: u32, surface: Interface);
    set_depth = depth::set_op, (surface: Interface);
    begin_scene = super::begin_scene_op, ();
    end_scene = super::end_scene_op, ();
    capture = stateblocks::capture_op, ();
    apply = stateblocks::apply_op, ();
    draw = buffers::draw_op, (kind: i32, start: u32, count: u32);
    draw_indexed = buffers::draw_indexed_op,
        (kind: i32, base: i32, minimum: u32, vertices: u32, start: u32, count: u32);
}

fn status(result: Result<u32, u32>) -> ServiceOutcome {
    let (Ok(code) | Err(code)) = result;
    ServiceOutcome::Return(code)
}

/// Settle that `this` is a device, before anything its caller points to is read.
fn admit(call: &mut Call<'_>, this: Interface) -> Result<(), u32> {
    device(&call.env(), this.0).map(|_| ()).ok_or(INVALID)
}

fn read<T: bytemuck::Pod>(call: &mut Call<'_>, at: GuestPtr64<T>) -> Result<T, u32> {
    call.read(at).map_err(|_| INVALID)
}

/// Write what `value` finds, or refuse the call.
fn get<T: bytemuck::Pod>(
    call: &mut Call<'_>,
    out: GuestPtr64<T>,
    value: impl FnOnce(&ServiceEnv<'_>) -> Option<T>,
) -> ServiceOutcome {
    status((|| {
        let value = value(&call.env()).ok_or(INVALID)?;
        call.write(out, value).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

type Word = GuestPtr64<u32>;

fn get_render(call: &mut Call<'_>, (this, state, out): (Interface, i32, Word)) -> ServiceOutcome {
    get(call, out, |env| {
        fixed::current(env, this.0)?.render.get(&state).copied()
    })
}
fn get_stage(
    call: &mut Call<'_>,
    (this, stage, kind, out): (Interface, u32, i32, Word),
) -> ServiceOutcome {
    get(call, out, |env| {
        fixed::stage_value(&*fixed::current(env, this.0)?, Dialect::D3D9, stage, kind)
    })
}
fn get_sampler(
    call: &mut Call<'_>,
    (this, sampler, kind, out): (Interface, u32, i32, Word),
) -> ServiceOutcome {
    get(call, out, |env| {
        fixed::sampler_value(&*fixed::current(env, this.0)?, sampler, kind)
    })
}
fn get_fvf(call: &mut Call<'_>, (this, out): (Interface, Word)) -> ServiceOutcome {
    get(call, out, |env| Some(fixed::current(env, this.0)?.fvf))
}
fn get_stream_freq(
    call: &mut Call<'_>,
    (this, stream, out): (Interface, u32, Word),
) -> ServiceOutcome {
    get(call, out, |env| {
        let hot = device(env, this.0)?.hot.borrow();
        hot.buffers.frequencies.get(stream as usize).copied()
    })
}

fn set_viewport(
    call: &mut Call<'_>,
    (this, at): (Interface, GuestPtr64<D3DVIEWPORT9>),
) -> ServiceOutcome {
    status((|| {
        admit(call, this)?;
        let viewport = read(call, at)?;
        Ok(fixed::change_viewport(&mut call.env(), this.0, viewport))
    })())
}
fn get_viewport(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DVIEWPORT9>),
) -> ServiceOutcome {
    get(call, out, |env| {
        let viewport = fixed::current(env, this.0)?.viewport;
        Some(fixed::state_map::to_viewport(viewport))
    })
}
fn set_scissor(call: &mut Call<'_>, (this, at): (Interface, GuestPtr64<RECT>)) -> ServiceOutcome {
    status((|| {
        admit(call, this)?;
        let scissor = read(call, at)?;
        Ok(fixed::change_scissor(&mut call.env(), this.0, scissor))
    })())
}
fn get_scissor(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<RECT>)) -> ServiceOutcome {
    get(call, out, |env| {
        let scissor = fixed::current(env, this.0)?.scissor;
        Some(fixed::state_map::to_scissor(scissor))
    })
}

type Matrix = GuestPtr64<[f32; 16]>;

fn set_transform(
    call: &mut Call<'_>,
    (this, kind, at): (Interface, i32, Matrix),
) -> ServiceOutcome {
    status((|| {
        admit(call, this)?;
        let slot = fixed::transform_slot(kind).ok_or(UNAVAILABLE)?;
        let matrix = read(call, at)?;
        let (env, set) = (&mut call.env(), Setting::Transform);
        Ok(fixed::change_transform(env, this.0, set, slot, matrix))
    })())
}
fn multiply_transform(
    call: &mut Call<'_>,
    (this, kind, at): (Interface, i32, Matrix),
) -> ServiceOutcome {
    status((|| {
        admit(call, this)?;
        let slot = fixed::multiplied_slot(&mut call.env(), kind)?;
        let matrix = read(call, at)?;
        let (env, multiply) = (&mut call.env(), Setting::MultiplyTransform);
        Ok(fixed::change_transform(env, this.0, multiply, slot, matrix))
    })())
}
fn get_transform(
    call: &mut Call<'_>,
    (this, kind, out): (Interface, i32, Matrix),
) -> ServiceOutcome {
    get(call, out, |env| {
        let slot = fixed::transform_slot(kind)?;
        Some(fixed::current(env, this.0)?.transforms[slot as usize])
    })
}

type Plane = GuestPtr64<[f32; 4]>;

fn set_clip_plane(
    call: &mut Call<'_>,
    (this, index, at): (Interface, u32, Plane),
) -> ServiceOutcome {
    status((|| {
        admit(call, this)?;
        if index >= 6 {
            return Err(INVALID);
        }
        let values = read(call, at)?;
        let env = &mut call.env();
        Ok(programmable::change_clip_plane(env, this.0, index, values))
    })())
}
fn get_clip_plane(
    call: &mut Call<'_>,
    (this, index, out): (Interface, u32, Plane),
) -> ServiceOutcome {
    get(call, out, |env| {
        let fixed = fixed::current(env, this.0)?;
        fixed.clip_planes.get(index as usize).copied()
    })
}

/// The registers a constant call names and their size in guest memory.
fn constants(
    (stage, kind): (Stage, ConstantKind),
    start: u32,
    count: u32,
) -> Result<(std::ops::Range<usize>, usize), u32> {
    let limit = shaders::constant_limit(stage, kind);
    let range = shaders::constant_range(start, count, limit).ok_or(INVALID)?;
    let bytes = range.len() * shaders::constant_width(kind) as usize;
    Ok((range, bytes))
}
/// Every register of the largest bank.
const CONSTANTS: usize = 4096;

fn set_constants(
    call: &mut Call<'_>,
    stage: Stage,
    kind: ConstantKind,
    (this, start, at, count): (Interface, u32, GuestPtr64<u8>, u32),
) -> ServiceOutcome {
    status((|| {
        admit(call, this)?;
        let (range, bytes) = constants((stage, kind), start, count)?;
        let mut storage = [0; CONSTANTS];
        let data = &mut storage[..bytes];
        call.read_bytes(at, data).map_err(|_| INVALID)?;
        let env = &mut call.env();
        let com = com(env);
        let Some(Payload::Device(d)) =
            com.get_mut::<Payload>(&mut env.services.objects, this.0.into())
        else {
            return Err(INVALID);
        };
        shaders::change_constants(d, range, data, stage, kind);
        Ok(0)
    })())
}
fn get_constants(
    call: &mut Call<'_>,
    stage: Stage,
    kind: ConstantKind,
    (this, start, out, count): (Interface, u32, GuestPtr64<u8>, u32),
) -> ServiceOutcome {
    status((|| {
        admit(call, this)?;
        let (range, bytes) = constants((stage, kind), start, count)?;
        let mut storage = [0; CONSTANTS];
        let data = &mut storage[..bytes];
        {
            let env = &call.env();
            let hot = device(env, this.0).ok_or(INVALID)?.hot.borrow();
            shaders::read_constants(hot.shaders.constants(stage), range, data, kind);
        }
        call.write_bytes(out, data).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn get_level_desc(
    call: &mut Call<'_>,
    (this, level, out): (Interface, u32, GuestPtr64<D3DSURFACE_DESC>),
) -> ServiceOutcome {
    get(call, out, |env| {
        let texture = resources::resource(env, this.0)?;
        if texture.kind != resources::Kind::Texture {
            return None;
        }
        Some(texture.public_levels().get(level as usize)?.desc)
    })
}

/// The regions a present names, in 64-bit memory.
type Named = (GuestPtr64<RECT>, GuestPtr64<RECT>, GuestPtr64<()>);

/// Read all a present names. The full handler reads less for some swap effects,
/// but refuses with the same code before it would tell the difference.
fn regions(call: &mut Call<'_>, (source, destination, dirty): Named) -> Result<Regions, u32> {
    let mut rect = |at: GuestPtr64<RECT>| {
        if at.is_null() {
            return Ok(None);
        }
        call.read(at).map(Some).map_err(|_| INVALID)
    };
    let (source, destination) = (rect(source)?, rect(destination)?);
    let dirty = if dirty.is_null() {
        None
    } else {
        let header = call.read(dirty.cast()).map_err(|_| INVALID)?;
        let length = region_length(header)? as usize;
        call.range(dirty, length, Reach::Read)
            .map_err(|_| INVALID)?;
        Some(())
    };
    Ok(Regions {
        source: Argument::Read(source),
        destination: Argument::Read(destination),
        dirty: Argument::Read(dirty),
    })
}

fn present_device(
    call: &mut Call<'_>,
    this: Interface,
    window: Handle64,
    named: Named,
    flags: u32,
) -> ServiceOutcome {
    if device(&call.env(), this.0).is_none() {
        return ServiceOutcome::Return(INVALID);
    }
    match regions(call, named) {
        Ok(regions) => {
            let window = Handle(handle(window));
            present_with_flags(&mut call.env(), key(this), regions, window, flags)
        }
        Err(code) => ServiceOutcome::Return(code),
    }
}

fn present(
    call: &mut Call<'_>,
    (this, source, destination, window, dirty): (
        Interface,
        GuestPtr64<RECT>,
        GuestPtr64<RECT>,
        Handle64,
        GuestPtr64<()>,
    ),
) -> ServiceOutcome {
    present_device(call, this, window, (source, destination, dirty), 0)
}

fn present_ex(
    call: &mut Call<'_>,
    (this, source, destination, window, dirty, flags): (
        Interface,
        GuestPtr64<RECT>,
        GuestPtr64<RECT>,
        Handle64,
        GuestPtr64<()>,
        u32,
    ),
) -> ServiceOutcome {
    if ex::refuses_present(flags) {
        return ServiceOutcome::Return(INVALID);
    }
    present_device(call, this, window, (source, destination, dirty), flags)
}

fn present_chain(
    call: &mut Call<'_>,
    (this, source, destination, window, dirty, flags): (
        Interface,
        GuestPtr64<RECT>,
        GuestPtr64<RECT>,
        Handle64,
        GuestPtr64<()>,
        u32,
    ),
) -> ServiceOutcome {
    if swapchain::resolve(&call.env(), this.0).is_none() {
        return ServiceOutcome::Return(INVALID);
    }
    match regions(call, (source, destination, dirty)) {
        Ok(regions) => {
            let window = Handle(handle(window));
            swapchain::present_regions(&mut call.env(), this.0, regions, window, flags)
        }
        Err(code) => ServiceOutcome::Return(code),
    }
}

#[cfg(test)]
mod tests;
