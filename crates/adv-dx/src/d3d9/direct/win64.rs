//! Microsoft x64 bodies over the calls the Win32 bodies share.
//!
//! Interfaces are the `u32` keys of [`adv_abi::com::InterfaceLayout::Win64`],
//! and memory out of reach stops a call before it changes anything.
use super::*;
use crate::win64::Interface;
use adv_abi::guest::ms_x64::direct::{Body64Fn, Memory64};
use adv_abi::guest::ms_x64::{Callee, Class, DirectBody64, Prototype, Scalar};
use adv_cpu::amd64::Access as Reach;

type Memory<'a, 'b> = &'a mut Memory64<'b>;
type Answer = Result<u64, Stop>;

fn key(bits: u64) -> u32 {
    Interface::from_bits(bits).0
}

fn shared<'a>(memory: &'a Memory64<'_>) -> Result<&'a RefCell<SharedD3D9>, Stop> {
    // SAFETY: `Host::lending` promises live services for as long as `memory`.
    unsafe { state(memory.services()) }
}

fn finish(memory: Memory<'_, '_>, done: Result<Done, Stop>) -> Answer {
    // SAFETY: `Host::lending` promises live services for as long as `memory`.
    Ok(unsafe { report(memory.services(), done?) }.into())
}

/// Answer a setter of device `this`.
fn set(
    memory: Memory<'_, '_>,
    this: u64,
    setter: impl FnOnce(&device::Shared, u32) -> Result<Done, Stop>,
) -> Answer {
    let done = setter(shared(memory)?, key(this));
    finish(memory, done)
}

/// Store what the device has at `at`, or refuse the call.
fn answer<T: bytemuck::Pod>(memory: Memory<'_, '_>, at: u64, value: Option<T>) -> Answer {
    match value {
        Some(value) => memory.store(at, value).map(|()| 0),
        None => Ok(INVALID.into()),
    }
}

fn set_render(memory: Memory<'_, '_>, [this, state, value, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_render(shared, this, Dialect::D3D9, state as u32, value as u32)
    })
}
fn get_render(memory: Memory<'_, '_>, [this, state, out, ..]: [u64; 7]) -> Answer {
    let value = device::get_render(shared(memory)?, key(this), state as u32)?;
    answer(memory, out, value)
}

fn set_stage(memory: Memory<'_, '_>, [this, stage, kind, value, ..]: [u64; 7]) -> Answer {
    let option = [stage, kind, value].map(|word| word as u32);
    set(memory, this, |shared, this| {
        device::set_stage(shared, this, Dialect::D3D9, option)
    })
}
fn get_stage(memory: Memory<'_, '_>, [this, stage, kind, out, ..]: [u64; 7]) -> Answer {
    let (stage, kind) = (stage as u32, kind as u32);
    let value = device::get_stage(shared(memory)?, key(this), Dialect::D3D9, stage, kind)?;
    answer(memory, out, value)
}

fn set_sampler(memory: Memory<'_, '_>, [this, sampler, kind, value, ..]: [u64; 7]) -> Answer {
    let option = [sampler, kind, value].map(|word| word as u32);
    set(memory, this, |shared, this| {
        device::set_sampler(shared, this, option)
    })
}
fn get_sampler(memory: Memory<'_, '_>, [this, sampler, kind, out, ..]: [u64; 7]) -> Answer {
    let value = device::get_sampler(shared(memory)?, key(this), sampler as u32, kind as u32)?;
    answer(memory, out, value)
}

fn set_fvf(memory: Memory<'_, '_>, [this, fvf, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_fvf(shared, this, fvf as u32)
    })
}
fn get_fvf(memory: Memory<'_, '_>, [this, out, ..]: [u64; 7]) -> Answer {
    let value = device::get_fvf(shared(memory)?, key(this))?;
    answer(memory, out, Some(value))
}

fn set_viewport(memory: Memory<'_, '_>, [this, at, ..]: [u64; 7]) -> Answer {
    device::admit(shared(memory)?, key(this))?;
    let viewport = memory.load(at)?;
    set(memory, this, |shared, this| {
        device::set_viewport(shared, this, viewport)
    })
}
fn get_viewport(memory: Memory<'_, '_>, [this, out, ..]: [u64; 7]) -> Answer {
    let value = device::get_viewport(shared(memory)?, key(this))?;
    answer(memory, out, Some(value))
}

fn set_scissor(memory: Memory<'_, '_>, [this, at, ..]: [u64; 7]) -> Answer {
    device::admit(shared(memory)?, key(this))?;
    let scissor = memory.load(at)?;
    set(memory, this, |shared, this| {
        device::set_scissor(shared, this, scissor)
    })
}
fn get_scissor(memory: Memory<'_, '_>, [this, out, ..]: [u64; 7]) -> Answer {
    let value = device::get_scissor(shared(memory)?, key(this))?;
    answer(memory, out, Some(value))
}

fn transform(memory: Memory<'_, '_>, [this, kind, at, ..]: [u64; 7], op: MatrixOp) -> Answer {
    let Some(slot) = fixed::transform_slot(kind as i32) else {
        return set(memory, this, |shared, this| {
            device::reject_transform(shared, this, op, kind as u32)
        });
    };
    device::admit(shared(memory)?, key(this))?;
    let matrix: [f32; 16] = memory.load(at)?;
    if !device::finite(&matrix) {
        return Ok(INVALID.into());
    }
    set(memory, this, |shared, this| {
        device::apply_transform(shared, this, op, slot, matrix)
    })
}
fn set_transform(memory: Memory<'_, '_>, inputs: [u64; 7]) -> Answer {
    transform(memory, inputs, MatrixOp::Set)
}
fn multiply_transform(memory: Memory<'_, '_>, inputs: [u64; 7]) -> Answer {
    transform(memory, inputs, MatrixOp::Multiply)
}
fn get_transform(memory: Memory<'_, '_>, [this, kind, out, ..]: [u64; 7]) -> Answer {
    let Some(slot) = fixed::transform_slot(kind as i32) else {
        return Ok(INVALID.into());
    };
    let matrix = device::get_transform(shared(memory)?, key(this), slot)?;
    answer(memory, out, Some(matrix))
}

fn set_clip_plane(memory: Memory<'_, '_>, [this, index, at, ..]: [u64; 7]) -> Answer {
    let index = index as u32;
    if !device::accepts_clip_plane(shared(memory)?, key(this), index)? {
        return Ok(INVALID.into());
    }
    let values: [f32; 4] = memory.load(at)?;
    if !device::finite(&values) {
        return Ok(INVALID.into());
    }
    set(memory, this, |shared, this| {
        device::set_clip_plane(shared, this, index, values)
    })
}
fn get_clip_plane(memory: Memory<'_, '_>, [this, index, out, ..]: [u64; 7]) -> Answer {
    let value = device::get_clip_plane(shared(memory)?, key(this), index as u32)?;
    answer(memory, out, value)
}

/// Shader constants in transit; most calls move a few registers.
type Constants = SmallVec<[u8; 256]>;

const VERTEX: bool = false;
const PIXEL: bool = true;
const FLOAT: u8 = 0;
const INTEGER: u8 = 1;
const BOOLEAN: u8 = 2;

const fn bank<const PIXEL: bool, const KIND: u8>() -> Bank {
    Bank {
        stage: if PIXEL { Stage::Pixel } else { Stage::Vertex },
        kind: match KIND {
            FLOAT => ConstantKind::Float,
            INTEGER => ConstantKind::Integer,
            _ => ConstantKind::Boolean,
        },
    }
}

fn set_constants<const PIXEL: bool, const KIND: u8>(
    memory: Memory<'_, '_>,
    [this, start, at, count, ..]: [u64; 7],
) -> Answer {
    let bank = bank::<PIXEL, KIND>();
    let (start, count) = (start as u32, count as u32);
    let span = device::constant_span(shared(memory)?, key(this), bank, start, count, true)?;
    let (range, bytes) = match span {
        ControlFlow::Continue(span) => span,
        ControlFlow::Break(code) => return Ok(code.into()),
    };
    let mut data = Constants::from_elem(0, bytes as usize);
    memory.read(at, &mut data)?;
    set(memory, this, |shared, this| {
        device::set_constants(shared, this, bank, range, &data)
    })
}

fn get_constants<const PIXEL: bool, const KIND: u8>(
    memory: Memory<'_, '_>,
    [this, start, out, count, ..]: [u64; 7],
) -> Answer {
    let bank = bank::<PIXEL, KIND>();
    let (start, count) = (start as u32, count as u32);
    let span = device::constant_span(shared(memory)?, key(this), bank, start, count, false)?;
    let (range, bytes) = match span {
        ControlFlow::Continue(span) => span,
        ControlFlow::Break(code) => return Ok(code.into()),
    };
    memory.check(out, bytes as usize, Reach::Write)?;
    let mut data = Constants::from_elem(0, bytes as usize);
    device::get_constants(shared(memory)?, key(this), bank, range, &mut data)?;
    memory.write(out, &data)?;
    Ok(0)
}

fn set_vertex_shader(memory: Memory<'_, '_>, [this, shader, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_shader(shared, this, Stage::Vertex, key(shader))
    })
}
fn set_pixel_shader(memory: Memory<'_, '_>, [this, shader, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_shader(shared, this, Stage::Pixel, key(shader))
    })
}
fn set_vertex_declaration(memory: Memory<'_, '_>, [this, pointer, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_vertex_declaration(shared, this, key(pointer))
    })
}

fn set_stream_source(
    memory: Memory<'_, '_>,
    [this, stream, buffer, offset, stride, ..]: [u64; 7],
) -> Answer {
    let source = [stream as u32, key(buffer), offset as u32, stride as u32];
    set(memory, this, |shared, this| {
        device::set_stream_source(shared, this, source)
    })
}
fn set_stream_source_freq(memory: Memory<'_, '_>, [this, stream, setting, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_stream_source_freq(shared, this, stream as u32, setting as u32)
    })
}
fn get_stream_source_freq(memory: Memory<'_, '_>, [this, stream, out, ..]: [u64; 7]) -> Answer {
    let value = device::get_stream_source_freq(shared(memory)?, key(this), stream as u32)?;
    answer(memory, out, value)
}
fn set_indices(memory: Memory<'_, '_>, [this, buffer, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_indices(shared, this, key(buffer), None)
    })
}
fn set_texture(memory: Memory<'_, '_>, [this, stage, texture, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_texture(shared, this, stage as u32, key(texture))
    })
}

fn begin_scene(memory: Memory<'_, '_>, [this, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_scene(shared, this, true)
    })
}
fn end_scene(memory: Memory<'_, '_>, [this, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_scene(shared, this, false)
    })
}

fn capture(memory: Memory<'_, '_>, [this, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::update_state_block(shared, this, false)
    })
}
fn apply(memory: Memory<'_, '_>, [this, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::update_state_block(shared, this, true)
    })
}

fn set_npatch_mode(memory: Memory<'_, '_>, [this, segments, ..]: [u64; 7]) -> Answer {
    set(memory, this, |shared, this| {
        device::set_npatch_mode(shared, this, f32::from_bits(segments as u32))
    })
}

fn get_level_desc(memory: Memory<'_, '_>, [this, level, out, ..]: [u64; 7]) -> Answer {
    let value = device::level_desc(shared(memory)?, key(this), level as u32)?;
    answer(memory, out, value)
}

/// Bind a method that takes `parameters` after `this`.
const fn method(call: Body64Fn, parameters: &[Class]) -> DirectBody64 {
    let mut all = [Class::Integer; 7];
    let mut index = 0;
    while index < parameters.len() {
        all[index + 1] = parameters[index];
        index += 1;
    }
    let prototype = Prototype {
        callee: Callee::Method,
        result: Some(Class::Integer),
        parameters: all.split_at(parameters.len() + 1).0,
        variadic: false,
    };
    DirectBody64::bind(call, &prototype).unwrap()
}

/// The body for a Direct3D 9 method, by its registered name. Direct3D 8 has no
/// 64-bit version.
pub(crate) fn lookup(name: &str) -> Option<DirectBody64> {
    use Class::{F32, Integer};
    macro_rules! bodies {
        ($($face:literal { $($method:ident($($class:ident),*) => $body:expr),+ $(,)? })+) => {
            match name {
                $($(concat!($face, "::", stringify!($method)) => {
                    const { method($body, &[$($class),*]) }
                })+)+
                _ => return None,
            }
        };
    }
    Some(bodies! {
        "IDirect3DDevice9" {
            SetRenderState(Integer, Integer) => set_render,
            GetRenderState(Integer, Integer) => get_render,
            SetTextureStageState(Integer, Integer, Integer) => set_stage,
            GetTextureStageState(Integer, Integer, Integer) => get_stage,
            SetSamplerState(Integer, Integer, Integer) => set_sampler,
            GetSamplerState(Integer, Integer, Integer) => get_sampler,
            SetFVF(Integer) => set_fvf,
            GetFVF(Integer) => get_fvf,
            SetViewport(Integer) => set_viewport,
            GetViewport(Integer) => get_viewport,
            SetScissorRect(Integer) => set_scissor,
            GetScissorRect(Integer) => get_scissor,
            SetTransform(Integer, Integer) => set_transform,
            GetTransform(Integer, Integer) => get_transform,
            MultiplyTransform(Integer, Integer) => multiply_transform,
            SetClipPlane(Integer, Integer) => set_clip_plane,
            GetClipPlane(Integer, Integer) => get_clip_plane,
            SetVertexShaderConstantF(Integer, Integer, Integer) => set_constants::<VERTEX, FLOAT>,
            GetVertexShaderConstantF(Integer, Integer, Integer) => get_constants::<VERTEX, FLOAT>,
            SetVertexShaderConstantI(Integer, Integer, Integer) => set_constants::<VERTEX, INTEGER>,
            GetVertexShaderConstantI(Integer, Integer, Integer) => get_constants::<VERTEX, INTEGER>,
            SetVertexShaderConstantB(Integer, Integer, Integer) => set_constants::<VERTEX, BOOLEAN>,
            GetVertexShaderConstantB(Integer, Integer, Integer) => get_constants::<VERTEX, BOOLEAN>,
            SetPixelShaderConstantF(Integer, Integer, Integer) => set_constants::<PIXEL, FLOAT>,
            GetPixelShaderConstantF(Integer, Integer, Integer) => get_constants::<PIXEL, FLOAT>,
            SetPixelShaderConstantI(Integer, Integer, Integer) => set_constants::<PIXEL, INTEGER>,
            GetPixelShaderConstantI(Integer, Integer, Integer) => get_constants::<PIXEL, INTEGER>,
            SetPixelShaderConstantB(Integer, Integer, Integer) => set_constants::<PIXEL, BOOLEAN>,
            GetPixelShaderConstantB(Integer, Integer, Integer) => get_constants::<PIXEL, BOOLEAN>,
            SetVertexShader(Integer) => set_vertex_shader,
            SetPixelShader(Integer) => set_pixel_shader,
            SetVertexDeclaration(Integer) => set_vertex_declaration,
            SetStreamSource(Integer, Integer, Integer, Integer) => set_stream_source,
            SetStreamSourceFreq(Integer, Integer) => set_stream_source_freq,
            GetStreamSourceFreq(Integer, Integer) => get_stream_source_freq,
            SetIndices(Integer) => set_indices,
            SetTexture(Integer, Integer) => set_texture,
            BeginScene() => begin_scene,
            EndScene() => end_scene,
            SetNPatchMode(F32) => set_npatch_mode,
        }
        "IDirect3DStateBlock9" {
            Capture() => capture,
            Apply() => apply,
        }
        "IDirect3DTexture9" {
            GetLevelDesc(Integer, Integer) => get_level_desc,
        }
    })
}

#[cfg(test)]
mod tests;
