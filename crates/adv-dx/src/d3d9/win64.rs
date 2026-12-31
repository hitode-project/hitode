//! Microsoft x64 entries for drawing, presenting and device state.
//!
//! They run the full handlers the Win32 entries run, or what those do once they
//! have read their arguments. [`direct::win64`] answers most calls first, and
//! whatever it stops for finishes here, so every body there has an entry.
use super::presentation::{Argument, region_length};
use super::shaders::{ConstantKind, stateblocks};
use super::*;
use crate::fixed::Setting;
use crate::shader::Stage;
use crate::win64::{Call, Interface, bridge, entries, handle};
use adv_abi::GuestReturn;
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_abi::types::{D3DSURFACE_DESC, D3DVIEWPORT9};
use adv_cpu::amd64::Access as Reach;

/// An entry that passes its values to a full handler.
macro_rules! forward {
    ($($name:ident = $handler:path, ($($argument:ident: $type:ty),*);)+) => {$(
        fn $name(
            call: &mut Call<'_>,
            (this, $($argument,)*): (Interface, $($type,)*),
        ) -> Outcome {
            // Draws and flushes may read buffers and levels the caller has locked.
            bridge::beside_storage(call, |env| {
                $handler(env, key(this), $($argument.value()),*).into_outcome()
            })
        }
    )+};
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
    type Value = GuestPtr<()>;
    fn value(self) -> GuestPtr<()> {
        key(self)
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

entries!(pub(crate) fn lookup {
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

forward! {
    set_render = fixed::set_render, (state: i32, value: u32);
    set_stage = fixed::set_stage, (stage: u32, kind: i32, value: u32);
    set_sampler = fixed::set_sampler, (sampler: u32, kind: i32, value: u32);
    set_fvf = fixed::set_fvf, (fvf: u32);
    set_vertex_shader = shaders::set_vertex, (shader: Interface);
    set_pixel_shader = shaders::set_pixel, (shader: Interface);
    set_declaration = declaration::set, (declaration: Interface);
    set_stream = buffers::set_stream,
        (stream: u32, buffer: Interface, offset: u32, stride: u32);
    set_stream_freq = buffers::set_stream_freq, (stream: u32, setting: u32);
    set_indices = buffers::set_indices, (buffer: Interface);
    set_texture = resources::set_texture, (stage: u32, texture: Interface);
    set_npatch = creation::set_npatch, (segments: f32);
    set_target = targets::set, (index: u32, surface: Interface);
    set_depth = depth::set, (surface: Interface);
    begin_scene = super::begin_scene, ();
    end_scene = super::end_scene, ();
    capture = stateblocks::capture, ();
    apply = stateblocks::apply, ();
    draw = buffers::draw, (kind: i32, start: u32, count: u32);
    draw_indexed = buffers::draw_indexed,
        (kind: i32, base: i32, minimum: u32, vertices: u32, start: u32, count: u32);
}

fn status(result: Result<u32, u32>) -> Outcome {
    let (Ok(code) | Err(code)) = result;
    Outcome::Return(code)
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
    value: impl FnOnce(&Env<'_>) -> Option<T>,
) -> Outcome {
    status((|| {
        let value = value(&call.env()).ok_or(INVALID)?;
        call.write(out, value).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

type Word = GuestPtr64<u32>;

fn get_render(call: &mut Call<'_>, (this, state, out): (Interface, i32, Word)) -> Outcome {
    get(call, out, |env| {
        fixed::current(env, this.0)?.render.get(&state).copied()
    })
}
fn get_stage(
    call: &mut Call<'_>,
    (this, stage, kind, out): (Interface, u32, i32, Word),
) -> Outcome {
    get(call, out, |env| {
        fixed::stage_value(&*fixed::current(env, this.0)?, Dialect::D3D9, stage, kind)
    })
}
fn get_sampler(
    call: &mut Call<'_>,
    (this, sampler, kind, out): (Interface, u32, i32, Word),
) -> Outcome {
    get(call, out, |env| {
        fixed::sampler_value(&*fixed::current(env, this.0)?, sampler, kind)
    })
}
fn get_fvf(call: &mut Call<'_>, (this, out): (Interface, Word)) -> Outcome {
    get(call, out, |env| Some(fixed::current(env, this.0)?.fvf))
}
fn get_stream_freq(call: &mut Call<'_>, (this, stream, out): (Interface, u32, Word)) -> Outcome {
    get(call, out, |env| {
        let hot = device(env, this.0)?.hot.borrow();
        hot.buffers.frequencies.get(stream as usize).copied()
    })
}

fn set_viewport(call: &mut Call<'_>, (this, at): (Interface, GuestPtr64<D3DVIEWPORT9>)) -> Outcome {
    status((|| {
        admit(call, this)?;
        let viewport = read(call, at)?;
        Ok(fixed::change_viewport(&mut call.env(), this.0, viewport))
    })())
}
fn get_viewport(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DVIEWPORT9>),
) -> Outcome {
    get(call, out, |env| {
        let viewport = fixed::current(env, this.0)?.viewport;
        Some(fixed::state_map::to_viewport(viewport))
    })
}
fn set_scissor(call: &mut Call<'_>, (this, at): (Interface, GuestPtr64<RECT>)) -> Outcome {
    status((|| {
        admit(call, this)?;
        let scissor = read(call, at)?;
        Ok(fixed::change_scissor(&mut call.env(), this.0, scissor))
    })())
}
fn get_scissor(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<RECT>)) -> Outcome {
    get(call, out, |env| {
        let scissor = fixed::current(env, this.0)?.scissor;
        Some(fixed::state_map::to_scissor(scissor))
    })
}

type Matrix = GuestPtr64<[f32; 16]>;

fn set_transform(call: &mut Call<'_>, (this, kind, at): (Interface, i32, Matrix)) -> Outcome {
    status((|| {
        admit(call, this)?;
        let slot = fixed::transform_slot(kind).ok_or(UNAVAILABLE)?;
        let matrix = read(call, at)?;
        let (env, set) = (&mut call.env(), Setting::Transform);
        Ok(fixed::change_transform(env, this.0, set, slot, matrix))
    })())
}
fn multiply_transform(call: &mut Call<'_>, (this, kind, at): (Interface, i32, Matrix)) -> Outcome {
    status((|| {
        admit(call, this)?;
        let slot = fixed::multiplied_slot(&mut call.env(), kind)?;
        let matrix = read(call, at)?;
        let (env, multiply) = (&mut call.env(), Setting::MultiplyTransform);
        Ok(fixed::change_transform(env, this.0, multiply, slot, matrix))
    })())
}
fn get_transform(call: &mut Call<'_>, (this, kind, out): (Interface, i32, Matrix)) -> Outcome {
    get(call, out, |env| {
        let slot = fixed::transform_slot(kind)?;
        Some(fixed::current(env, this.0)?.transforms[slot as usize])
    })
}

type Plane = GuestPtr64<[f32; 4]>;

fn set_clip_plane(call: &mut Call<'_>, (this, index, at): (Interface, u32, Plane)) -> Outcome {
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
fn get_clip_plane(call: &mut Call<'_>, (this, index, out): (Interface, u32, Plane)) -> Outcome {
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
) -> Outcome {
    status((|| {
        admit(call, this)?;
        let (range, bytes) = constants((stage, kind), start, count)?;
        let mut storage = [0; CONSTANTS];
        let data = &mut storage[..bytes];
        call.read_bytes(at, data).map_err(|_| INVALID)?;
        let env = &mut call.env();
        let com = com(env);
        let Some(Payload::Device(d)) = com.get_mut::<Payload>(&mut env.sys.objects, this.0.into())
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
) -> Outcome {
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
) -> Outcome {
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
) -> Outcome {
    if device(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    match regions(call, named) {
        Ok(regions) => {
            let window = Handle(handle(window));
            // Showing the window may take pixels GDI drew in the caller's memory.
            bridge::with_storage(call, |env| {
                present_with_flags(env, key(this), regions, window, flags)
            })
        }
        Err(code) => Outcome::Return(code),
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
) -> Outcome {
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
) -> Outcome {
    if ex::refuses_present(flags) {
        return Outcome::Return(INVALID);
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
) -> Outcome {
    if swapchain::resolve(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    match regions(call, (source, destination, dirty)) {
        Ok(regions) => {
            let window = Handle(handle(window));
            bridge::with_storage(call, |env| {
                swapchain::present_regions(env, key(this), regions, window, flags)
            })
        }
        Err(code) => Outcome::Return(code),
    }
}

mod bridged;
pub(crate) use bridged::WIN64;

#[cfg(test)]
mod tests;
