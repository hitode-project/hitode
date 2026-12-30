//! Hot D3D9 calls beneath their entries.
//!
//! An entry decodes its convention's arguments and moves guest memory; each
//! call here takes decoded values and returns its results by value. Nothing
//! here is generic over the memory form or the guest architecture, so every
//! entry shares one compiled copy.
//!
//! A call returns [`Stop`] before any mutation when the full handler must run.
use super::*;
use std::ops::{ControlFlow, Range};

pub(super) type Shared = RefCell<SharedD3D9>;

/// A finished call: its result code, and whether it changed any state, which
/// the entry reports as guest work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Done {
    pub(super) code: u32,
    pub(super) changed: bool,
}

impl Done {
    const fn ok(changed: bool) -> Self {
        Self { code: 0, changed }
    }
    const fn unchanged(code: u32) -> Self {
        Self {
            code,
            changed: false,
        }
    }
}

type Call = Result<Done, Stop>;

fn read<R>(
    shared: &Shared,
    this: u32,
    f: impl FnOnce(&HotDevice) -> Result<R, Stop>,
) -> Result<R, Stop> {
    let shared = shared.borrow();
    let hot = shared.device(this).ok_or(Stop::Guest)?.borrow();
    f(&hot)
}

fn write(shared: &Shared, this: u32, f: impl FnOnce(&mut HotDevice) -> Call) -> Call {
    let shared = shared.borrow();
    let mut hot = shared.device(this).ok_or(Stop::Guest)?.borrow_mut();
    f(&mut hot)
}

/// [`write`] outside state-block recording, which the full handler owns.
fn set(shared: &Shared, this: u32, f: impl FnOnce(&mut HotDevice) -> Call) -> Call {
    write(shared, this, |hot| {
        if hot.recording {
            return Err(Stop::Guest);
        }
        f(hot)
    })
}

/// Settle that a setter of device `this` can finish here, before its entry
/// reads what the caller points to.
pub(super) fn admit(shared: &Shared, this: u32) -> Result<(), Stop> {
    read(shared, this, |hot| {
        if hot.recording {
            Err(Stop::Guest)
        } else {
            Ok(())
        }
    })
}

/// The first unavailable rejection of each option takes the full handler,
/// which reports it; repeats return the code here.
fn reject(hot: &mut HotDevice, option: [u32; 4], code: u32) -> Call {
    if code == UNAVAILABLE && hot.reported.insert(option) {
        return Err(Stop::Guest);
    }
    Ok(Done::unchanged(code))
}

/// Mark `class` changed when `changed`.
fn touched(hot: &mut HotDevice, class: usize, changed: bool) -> Done {
    if changed {
        hot.touch(class);
    }
    Done::ok(changed)
}

pub(super) fn set_render(
    shared: &Shared,
    this: u32,
    dialect: Dialect,
    state: u32,
    value: u32,
) -> Call {
    set(shared, this, |hot| {
        match fixed::apply_render(&mut hot.fixed, dialect, state as i32, value) {
            Ok(changed) => Ok(touched(hot, 0, changed)),
            Err(code) => reject(hot, [0, 0, state, value], code),
        }
    })
}

pub(super) fn get_render(shared: &Shared, this: u32, state: u32) -> Result<Option<u32>, Stop> {
    read(shared, this, |hot| {
        Ok(hot.fixed.render.get(&(state as i32)).copied())
    })
}

pub(super) fn set_stage(
    shared: &Shared,
    this: u32,
    dialect: Dialect,
    [stage, kind, value]: [u32; 3],
) -> Call {
    set(shared, this, |hot| {
        match fixed::apply_stage(&mut hot.fixed, dialect, stage, kind as i32, value) {
            Ok(Some(class)) => Ok(touched(hot, class, true)),
            Ok(None) => Ok(Done::ok(false)),
            Err(code) => reject(hot, [1, stage, kind, value], code),
        }
    })
}

pub(super) fn get_stage(
    shared: &Shared,
    this: u32,
    dialect: Dialect,
    stage: u32,
    kind: u32,
) -> Result<Option<u32>, Stop> {
    read(shared, this, |hot| {
        Ok(fixed::stage_value(&hot.fixed, dialect, stage, kind as i32))
    })
}

pub(super) fn set_sampler(shared: &Shared, this: u32, [sampler, kind, value]: [u32; 3]) -> Call {
    set(shared, this, |hot| {
        match fixed::apply_sampler(&mut hot.fixed, sampler, kind as i32, value) {
            Ok(changed) => Ok(touched(hot, 2, changed)),
            Err(code) => reject(hot, [2, sampler, kind, value], code),
        }
    })
}

pub(super) fn get_sampler(
    shared: &Shared,
    this: u32,
    sampler: u32,
    kind: u32,
) -> Result<Option<u32>, Stop> {
    read(shared, this, |hot| {
        Ok(fixed::sampler_value(&hot.fixed, sampler, kind as i32))
    })
}

pub(super) fn set_fvf(shared: &Shared, this: u32, fvf: u32) -> Call {
    if fvf == 0 {
        return read(shared, this, |_| Ok(Done::ok(false)));
    }
    set(shared, this, |hot| {
        if hot.buffers.declaration.is_some() {
            return Err(Stop::Guest);
        }
        let changed = hot.fixed.fvf != fvf;
        if changed {
            hot.fixed.state_mut().apply(crate::fixed::Setting::Fvf(fvf));
        }
        Ok(touched(hot, 7, changed))
    })
}

pub(super) fn get_fvf(shared: &Shared, this: u32) -> Result<u32, Stop> {
    read(shared, this, |hot| Ok(hot.fixed.fvf))
}

pub(super) fn set_viewport(shared: &Shared, this: u32, viewport: D3DVIEWPORT9) -> Call {
    set(shared, this, |hot| {
        let target = hot.target_size.ok_or(Stop::Guest)?;
        Ok(
            match fixed::apply_viewport(&mut hot.fixed, viewport, target) {
                Ok(changed) => touched(hot, 3, changed),
                Err(code) => Done::unchanged(code),
            },
        )
    })
}

pub(super) fn get_viewport(shared: &Shared, this: u32) -> Result<D3DVIEWPORT9, Stop> {
    read(shared, this, |hot| {
        Ok(fixed::state_map::to_viewport(hot.fixed.viewport))
    })
}

pub(super) fn set_scissor(shared: &Shared, this: u32, rect: RECT) -> Call {
    set(shared, this, |hot| {
        Ok(match fixed::apply_scissor(&mut hot.fixed, rect) {
            Ok(changed) => touched(hot, 4, changed),
            Err(code) => Done::unchanged(code),
        })
    })
}

pub(super) fn get_scissor(shared: &Shared, this: u32) -> Result<RECT, Stop> {
    read(shared, this, |hot| {
        Ok(fixed::state_map::to_scissor(hot.fixed.scissor))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MatrixOp {
    Set,
    Multiply,
}

/// Refuse transform state `kind`, which has no slot.
pub(super) fn reject_transform(shared: &Shared, this: u32, op: MatrixOp, kind: u32) -> Call {
    let option = [3 + u32::from(op == MatrixOp::Multiply), 0, kind, 0];
    write(shared, this, |hot| reject(hot, option, UNAVAILABLE))
}

/// Whether every value is finite. The device takes no others, and an entry
/// refuses them before it needs the device.
pub(super) fn finite(values: &[f32]) -> bool {
    values.iter().all(|v| v.is_finite())
}

/// Set or multiply transform `slot` by a [`finite`] matrix.
pub(super) fn apply_transform(
    shared: &Shared,
    this: u32,
    op: MatrixOp,
    slot: crate::fixed::Transform,
    matrix: [f32; 16],
) -> Call {
    set(shared, this, |hot| {
        let changed = match op {
            MatrixOp::Set => fixed::apply_transform(&mut hot.fixed, slot, matrix),
            MatrixOp::Multiply => fixed::multiply_transform_cached(&mut hot.fixed, slot, matrix),
        };
        Ok(touched(hot, 5, changed))
    })
}

pub(super) fn get_transform(
    shared: &Shared,
    this: u32,
    slot: crate::fixed::Transform,
) -> Result<[f32; 16], Stop> {
    read(shared, this, |hot| Ok(hot.fixed.transforms[slot as usize]))
}

/// Whether plane `index` exists, before the entry reads its values.
pub(super) fn accepts_clip_plane(shared: &Shared, this: u32, index: u32) -> Result<bool, Stop> {
    read(shared, this, |hot| {
        if index >= 6 {
            Ok(false)
        } else if hot.recording {
            Err(Stop::Guest)
        } else {
            Ok(true)
        }
    })
}

/// Set plane `index`, which [`accepts_clip_plane`] took, to [`finite`] values.
pub(super) fn set_clip_plane(shared: &Shared, this: u32, index: u32, values: [f32; 4]) -> Call {
    set(shared, this, |hot| {
        let changed = programmable::apply_clip_plane(&mut hot.fixed, index, values);
        Ok(touched(hot, 6, changed))
    })
}

pub(super) fn get_clip_plane(
    shared: &Shared,
    this: u32,
    index: u32,
) -> Result<Option<[f32; 4]>, Stop> {
    read(shared, this, |hot| {
        Ok(hot.fixed.clip_planes.get(index as usize).copied())
    })
}

/// One of the constant register files.
#[derive(Clone, Copy)]
pub(super) struct Bank {
    pub(super) stage: Stage,
    pub(super) kind: ConstantKind,
}

/// The registers a constant call names and their size in guest memory. An
/// invalid or empty range ends the call with its code.
pub(super) fn constant_span(
    shared: &Shared,
    this: u32,
    bank: Bank,
    start: u32,
    count: u32,
    write: bool,
) -> Result<ControlFlow<u32, (Range<usize>, u32)>, Stop> {
    let recording = read(shared, this, |hot| Ok(hot.recording))?;
    let limit = shaders::constant_limit(bank.stage, bank.kind);
    let Some(range) = shaders::constant_range(start, count, limit) else {
        return Ok(ControlFlow::Break(INVALID));
    };
    let bytes = count * shaders::constant_width(bank.kind);
    if bytes == 0 {
        return Ok(ControlFlow::Break(0));
    }
    if write && recording {
        return Err(Stop::Guest);
    }
    Ok(ControlFlow::Continue((range, bytes)))
}

pub(super) fn set_constants(
    shared: &Shared,
    this: u32,
    bank: Bank,
    range: Range<usize>,
    data: &[u8],
) -> Call {
    set(shared, this, |hot| {
        let constants = hot.shaders.constants_mut(bank.stage);
        let changed = shaders::apply_constants(constants, range, data, bank.kind);
        let class = 13 + usize::from(bank.stage == Stage::Pixel);
        Ok(touched(hot, class, changed))
    })
}

pub(super) fn get_constants(
    shared: &Shared,
    this: u32,
    bank: Bank,
    range: Range<usize>,
    output: &mut [u8],
) -> Result<(), Stop> {
    read(shared, this, |hot| {
        shaders::read_constants(hot.shaders.constants(bank.stage), range, output, bank.kind);
        Ok(())
    })
}

pub(super) fn set_shader(shared: &Shared, this: u32, stage: Stage, pointer: u32) -> Call {
    set(shared, this, |hot| {
        let current = match stage {
            Stage::Vertex => hot.vertex_shader_ptr,
            Stage::Pixel => hot.pixel_shader_ptr,
        };
        if pointer == current {
            return Ok(Done::ok(false));
        }
        let new = hot.replace_binding(
            hot.shaders.binding(stage),
            pointer,
            BindingKind::Shader(stage),
        )?;
        hot.bind_shader(stage, new, pointer);
        Ok(Done::ok(true))
    })
}

/// Only rebinding the current declaration completes here.
pub(super) fn set_vertex_declaration(shared: &Shared, this: u32, pointer: u32) -> Call {
    read(shared, this, |hot| {
        if !hot.recording && pointer == hot.declaration_ptr && hot.fixed.fvf == 0 {
            Ok(Done::ok(false))
        } else {
            Err(Stop::Guest)
        }
    })
}

/// Only the current buffer's offset and stride change here.
pub(super) fn set_stream_source(
    shared: &Shared,
    this: u32,
    [stream, pointer, offset, stride]: [u32; 4],
) -> Call {
    write(shared, this, |hot| {
        let Some(current) = hot.stream_ptrs.get(stream as usize).copied() else {
            return Ok(Done::unchanged(INVALID));
        };
        if hot.recording || pointer != current {
            return Err(Stop::Guest);
        }
        if pointer == 0 {
            return Ok(Done::ok(false));
        }
        if offset > hot.stream_lens[stream as usize] || stride > 2048 {
            return Ok(Done::unchanged(INVALID));
        }
        let source = &mut hot.buffers.streams[stream as usize];
        let changed = (source.offset, source.stride) != (offset, stride);
        source.offset = offset;
        source.stride = stride;
        Ok(touched(hot, 10, changed))
    })
}

pub(super) fn set_stream_source_freq(
    shared: &Shared,
    this: u32,
    stream: u32,
    setting: u32,
) -> Call {
    write(shared, this, |hot| {
        match buffers::check_stream_freq(stream, setting) {
            Err(code) => return Ok(Done::unchanged(code)),
            Ok(false) => return Err(Stop::Guest),
            Ok(true) => {}
        }
        if hot.recording {
            return Err(Stop::Guest);
        }
        let slot = &mut hot.buffers.frequencies[stream as usize];
        let changed = std::mem::replace(slot, setting) != setting;
        Ok(touched(hot, 10, changed))
    })
}

pub(super) fn get_stream_source_freq(
    shared: &Shared,
    this: u32,
    stream: u32,
) -> Result<Option<u32>, Stop> {
    read(shared, this, |hot| {
        Ok(hot.buffers.frequencies.get(stream as usize).copied())
    })
}

/// Only rebinding the current indices completes here. Direct3D 8 also names
/// the base vertex.
pub(super) fn set_indices(shared: &Shared, this: u32, pointer: u32, base: Option<u32>) -> Call {
    read(shared, this, |hot| {
        if hot.recording
            || pointer != hot.indices_ptr
            || base.is_some_and(|base| base != hot.buffers.base_vertex)
        {
            Err(Stop::Guest)
        } else {
            Ok(Done::ok(false))
        }
    })
}

pub(super) fn set_texture(shared: &Shared, this: u32, stage: u32, pointer: u32) -> Call {
    write(shared, this, |hot| {
        let Some(slot) = programmable::sampler_slot(stage) else {
            return Ok(Done::unchanged(INVALID));
        };
        if hot.recording {
            return Err(Stop::Guest);
        }
        if pointer == hot.texture_ptrs[slot] {
            if pointer != 0 && hot.texture_clean & (1 << slot) == 0 {
                return Err(Stop::Guest);
            }
            return Ok(Done::ok(false));
        }
        let old = if slot == 0 {
            hot.texture
        } else {
            hot.shaders.textures[slot]
        };
        let new = hot.replace_binding(old, pointer, BindingKind::Texture)?;
        hot.bind_texture(slot, new, pointer, true);
        Ok(Done::ok(true))
    })
}

pub(super) fn set_scene(shared: &Shared, this: u32, begin: bool) -> Call {
    write(shared, this, |hot| {
        if hot.scene == begin {
            return Ok(Done::unchanged(INVALID));
        }
        hot.scene = begin;
        Ok(Done::ok(true))
    })
}

/// Capture or apply state block `this`.
pub(super) fn update_state_block(shared: &Shared, this: u32, apply: bool) -> Call {
    if apply && cfg!(feature = "d3d9-counters") {
        return Err(Stop::Guest);
    }
    let shared = shared.borrow();
    let mut block = shared.state_block(this).ok_or(Stop::Guest)?.borrow_mut();
    block
        .update(apply, None)
        .map(Done::ok)
        .map_err(|_| Stop::Guest)
}

pub(super) fn set_npatch_mode(shared: &Shared, this: u32, segments: f32) -> Call {
    let code = if segments != 0.0 { UNAVAILABLE } else { 0 };
    read(shared, this, |_| Ok(Done::unchanged(code)))
}

/// The description of a level of texture `this`, or `None` past its last.
pub(super) fn level_desc(
    shared: &Shared,
    this: u32,
    level: u32,
) -> Result<Option<D3DSURFACE_DESC>, Stop> {
    shared.borrow().texture_desc(this, level).ok_or(Stop::Guest)
}

#[cfg(test)]
mod tests;
