//! Assemble shader state into a neutral GPU command. Guest memory is validated
//! once; raw stream bytes are retained by the command across deferred submits.
use super::*;
use crate::fixed::program as source;
use crate::fixed::{self as fixed_core, Input, Setting, VertexProgram};
use crate::shader::{SamplerDimension, Shader, Translation};
use adv_device::gpu::{
    Attribute, AttributeFormat, IndexBytes, Program, ProgramTexture, ProgrammableDraw, VertexStream,
};
use std::rc::Rc;
mod streams;
pub(super) use streams::{UpSource, VertexLayout};
pub(super) mod warmup;
pub(super) use warmup::warm;
#[cfg(test)]
mod tests;
// Shader identities, input registers and fixed-function variants determine the
// assembled entry points.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ProgramKey {
    vertex: Option<Id>,
    pixel: Option<Id>,
    inputs: Arc<[(u32, AttributeFormat)]>,
    /// Whether the fixed pixel stages combine a second texture stage.
    second: bool,
    features: (u32, bool),
    fixed: u32,
    fixed_vertex: Option<VertexProgram>,
}
impl std::hash::Hash for ProgramKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.vertex.hash(state);
        self.pixel.hash(state);
        self.inputs.hash(state);
        self.second.hash(state);
        self.features.hash(state);
        if self.fixed != 0 {
            self.fixed.hash(state);
        }
        if let Some(vertex) = &self.fixed_vertex {
            vertex.hash(state);
        }
    }
}
#[derive(Default)]
pub(super) struct ProgramCache {
    entries: rustc_hash::FxHashMap<ProgramKey, (Program, u128, u64)>,
    bytes: usize,
    clock: u64,
    warming: rustc_hash::FxHashMap<ProgramKey, adv_device::gpu::compile::Compile<Program>>,
    warming_bytes: usize,
    warming_order: std::collections::VecDeque<(ProgramKey, usize)>,
    /// The last programmable draw's primitive type and user-pointer stride:
    /// an engine keeps drawing the same way, so creation predicts from it.
    last_draw: Option<(i32, Option<u32>)>,
    pub counters: adv_device::gpu::compile::CompileCounters,
}
impl ProgramCache {
    fn get(&mut self, key: &ProgramKey) -> Option<(Program, u128)> {
        self.clock += 1;
        let stamp = self.clock;
        let (program, program_key, last_used) = self.entries.get_mut(key)?;
        *last_used = stamp;
        Some((program.clone(), *program_key))
    }

    fn insert(&mut self, key: ProgramKey, program: Program, program_key: u128) {
        const MAX_ENTRIES: usize = 1024;
        const MAX_BYTES: usize = 32 * 1024 * 1024;
        let size = program.source().len();
        if size > MAX_BYTES {
            return;
        }
        self.clock += 1;
        let stamp = self.clock;
        if let Some((old_program, old_key, last_used)) = self.entries.get_mut(&key) {
            self.bytes = self.bytes - old_program.source().len() + size;
            *old_program = program;
            *old_key = program_key;
            *last_used = stamp;
            return;
        }
        while self.entries.len() == MAX_ENTRIES || self.bytes + size > MAX_BYTES {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, _, ts))| *ts)
                .map(|(k, _)| k.clone())
                .unwrap();
            self.bytes -= self.entries.remove(&oldest).unwrap().0.source().len();
        }
        self.bytes += size;
        self.entries.insert(key, (program, program_key, stamp));
    }
}
pub(super) fn register(registry: &mut Registry) {
    registry.register(set_clip_plane_ABI);
    registry.register(get_clip_plane_ABI);
}
pub(super) fn apply_clip_plane(f: &mut fixed::CachedFixed, index: u32, values: [f32; 4]) -> bool {
    f.state_mut()
        .apply(Setting::ClipPlane(index as usize, values))
        .changed
}
#[win32(d3d9,name="IDirect3DDevice9::SetClipPlane",level=state)]
fn set_clip_plane(env: &mut Env<'_>, this: GuestPtr<()>, index: u32, plane: GuestPtr<f32>) -> u32 {
    if index >= 6 || device(env, this.addr()).is_none() {
        return INVALID;
    }
    let Ok(values) = GuestPtr::<[f32; 4]>::new(plane.addr()).read(env.cpu) else {
        return INVALID;
    };
    change_clip_plane(env, this.addr(), index, values)
}
/// Set plane `index`, which must be below six.
pub(super) fn change_clip_plane(env: &mut Env<'_>, this: u32, index: u32, values: [f32; 4]) -> u32 {
    if values.iter().any(|v| !v.is_finite()) {
        return INVALID;
    }
    fixed::update_fixed(env, this, Ok(Setting::ClipPlane(index as usize, values)))
}
#[win32(d3d9,name="IDirect3DDevice9::GetClipPlane",level=implement)]
fn get_clip_plane(env: &mut Env<'_>, this: GuestPtr<()>, index: u32, plane: GuestPtr<f32>) -> u32 {
    let Some(d) = device(env, this.addr()) else {
        return INVALID;
    };
    let Some(values) = d
        .hot
        .borrow()
        .fixed
        .clip_planes
        .get(index as usize)
        .copied()
    else {
        return INVALID;
    };
    GuestPtr::<[f32; 4]>::new(plane.addr())
        .write(env.cpu, values)
        .map_or(INVALID, |()| 0)
}

/// Whether a draw takes this path: a shader is bound, or the fixed pixel
/// stages combine a second stage, which only the assembled program draws.
pub(super) fn active(env: &Env<'_>, pointer: u32) -> bool {
    device(env, pointer).is_some_and(|d| {
        let hot = d.hot.borrow();
        hot.shaders.vertex.is_some()
            || hot.shaders.pixel.is_some()
            || fixed_core::features(
                &hot.fixed,
                fixed::layout(env, pointer).ok().map(|l| l.transformed),
                fixed::state_map::rules(&hot),
                hot.stages(),
            ) != 0
            || hot.stages().second().is_some()
    })
}
fn bounds(
    variant: &crate::fixed::VertexProgram,
    f: &fixed::Fixed,
    count: u32,
    fixed_pixel: bool,
) -> fixed::VertexBounds {
    fixed::VertexBounds {
        transforms: (!variant.transformed()).then_some(f.transforms),
        point_scale: variant
            .scaled
            .then(|| [158, 159, 160].map(|k| f32::from_bits(f.render[&k]))),
        count,
        fixed_pixel,
    }
}

fn format(kind: u8) -> Result<AttributeFormat, u32> {
    use AttributeFormat::*;
    Ok(match kind {
        0 => Float1,
        1 => Float2,
        2 => Float3,
        3 => Float4,
        4 => Bgra8Unorm,
        5 => Uint8x4,
        6 => Sint16x2,
        7 => Sint16x4,
        8 => Unorm8x4,
        9 => Snorm16x2,
        10 => Snorm16x4,
        11 => Unorm16x2,
        12 => Unorm16x4,
        13 => Uint10x3,
        14 => Snorm10x3,
        15 => Float16x2,
        16 => Float16x4,
        _ => return Err(INVALID),
    })
}
fn inputs(env: &Env<'_>, hot: &HotDevice, vs: &Shader) -> Result<Vec<Input>, u32> {
    if let Some(id) = hot.buffers.declaration {
        let Some(Payload::Declaration(decl)) = com(env).get_identity(&env.sys.objects, id) else {
            return Err(INVALID);
        };
        return declaration_inputs(&decl.elements, vs);
    }
    if hot.fixed.fvf == 0 {
        return Err(UNAVAILABLE);
    }
    declaration_inputs(&super::declaration::fvf_elements(hot.fixed.fvf), vs)
}
fn declaration_inputs(elements: &[[u8; 8]], vs: &Shader) -> Result<Vec<Input>, u32> {
    let mut result = Vec::new();
    for e in elements.iter().take_while(|e| e[0] != 255) {
        if e[5] != 0 {
            return Err(UNAVAILABLE);
        }
        if e[6] == 9 {
            return Err(INVALID);
        }
        let register = vs
            .inputs
            .iter()
            .find(|i| {
                i.register.kind == crate::shader::RegisterKind::Input
                    && i.usage == e[6]
                    && i.index == e[7]
            })
            .map(|i| u32::from(i.register.index));
        if let Some(register) = register {
            if register >= 16 || result.iter().any(|i: &Input| i.register == register) {
                return Err(INVALID);
            }
            result.push(Input {
                stream: u16::from_le_bytes([e[0], e[1]]) as usize,
                offset: u32::from(u16::from_le_bytes([e[2], e[3]])),
                format: format(e[4])?,
                register,
            });
        }
    }
    if vs
        .inputs
        .iter()
        .filter(|d| d.register.kind == crate::shader::RegisterKind::Input)
        .any(|decl| {
            !result
                .iter()
                .any(|i| i.register == u32::from(decl.register.index))
        })
    {
        return Err(INVALID);
    }
    Ok(result)
}
struct StageProgram {
    id: Id,
    parsed: std::sync::Arc<Shader>,
    translation: std::sync::Arc<Translation>,
}
fn stage(env: &Env<'_>, id: Option<Id>) -> Result<Option<StageProgram>, u32> {
    id.map(|id| {
        let s = shaders::bound(env, id).ok_or(INVALID)?;
        Ok(StageProgram {
            id,
            parsed: s.parsed.clone(),
            translation: s.translation.as_ref().map_err(|_| UNAVAILABLE)?.clone(),
        })
    })
    .transpose()
}
pub(super) fn sampler_slot(sampler: u32) -> Option<usize> {
    match sampler {
        0..=15 => Some(sampler as usize),
        257..=260 => Some(sampler as usize - 241),
        _ => None,
    }
}
// POSITIONT bypasses vertex processing even while a shader remains bound.
// The binding itself stays visible to getters and state blocks.
fn vertex_shader(env: &Env<'_>, hot: &HotDevice) -> Result<Option<Id>, u32> {
    let Some(vertex) = hot.shaders.vertex else {
        return Ok(None);
    };
    let transformed = if let Some(id) = hot.buffers.declaration {
        let Some(Payload::Declaration(declaration)) = com(env).get_identity(&env.sys.objects, id)
        else {
            return Err(INVALID);
        };
        declaration
            .elements
            .iter()
            .take_while(|e| e[0] != 255)
            .any(|e| e[6] == 9 && e[7] == 0)
    } else {
        hot.fixed.fvf & 0x0e == 4
    };
    Ok((!transformed).then_some(vertex))
}

/// Shader bindings are ordered vertex first. Guest resource slots put pixel
/// samplers first. A fixed stage can require a binding without reading an image.
struct Samplers {
    slots: smallvec::SmallVec<[(bool, u8); 2]>,
    reads: u32,
}
impl Samplers {
    fn slot(vertex: bool, index: u8) -> usize {
        usize::from(index) + if vertex { 16 } else { 0 }
    }

    fn resolve(
        vs: Option<&Translation>,
        ps: Option<&Translation>,
        stages: fixed_core::Stages,
    ) -> Result<Self, u32> {
        let mut slots = smallvec::SmallVec::new();
        let mut reads = 0;
        for (vertex, program) in [(true, vs), (false, ps)] {
            let Some(program) = program else { continue };
            for sampler in &program.samplers {
                if sampler.dimension != SamplerDimension::D2 {
                    return Err(UNAVAILABLE);
                }
                slots.push((vertex, sampler.index));
                reads |= 1 << Self::slot(vertex, sampler.index);
            }
        }
        if ps.is_none() {
            slots.push((false, 0));
            if stages.second().is_some() {
                slots.push((false, 1));
            }
            reads |= stages.sample_mask();
        }
        Ok(Self { slots, reads })
    }
}

// Shader selection depends on POSITIONT. The fixed cascade contributes
// sampler slots and reads only when no pixel shader is bound.
#[derive(PartialEq, Eq)]
struct ShaderKey {
    shaders: [Option<Id>; 2],
    declaration: Option<Id>,
    fvf: u32,
    fixed_reads: u32,
    second: bool,
}

pub(super) struct ShaderPlan {
    key: ShaderKey,
    vertex: Option<StageProgram>,
    pixel: Option<StageProgram>,
    samplers: Samplers,
}

fn shader_plan(env: &Env<'_>, hot: &HotDevice) -> Result<Rc<ShaderPlan>, u32> {
    let stages = hot.stages();
    let key = ShaderKey {
        shaders: [hot.shaders.vertex, hot.shaders.pixel],
        declaration: hot.buffers.declaration,
        fvf: hot.fixed.fvf,
        fixed_reads: stages.sample_mask(),
        second: stages.second().is_some(),
    };
    if let Some(plan) = hot.shader_plan.borrow().as_ref().filter(|p| p.key == key) {
        return Ok(plan.clone());
    }
    let vertex = stage(env, vertex_shader(env, hot)?)?;
    let pixel = stage(env, hot.shaders.pixel)?;
    let samplers = Samplers::resolve(
        vertex.as_ref().map(|s| s.translation.as_ref()),
        pixel.as_ref().map(|s| s.translation.as_ref()),
        stages,
    )?;
    let plan = Rc::new(ShaderPlan {
        key,
        vertex,
        pixel,
        samplers,
    });
    hot.shader_plan.replace(Some(plan.clone()));
    Ok(plan)
}

pub(super) fn sample_mask(env: &Env<'_>, hot: &HotDevice) -> Result<u32, u32> {
    if hot.shaders.vertex.is_none() && hot.shaders.pixel.is_none() {
        return Ok(hot.stages().sample_mask());
    }
    Ok(shader_plan(env, hot)?.samplers.reads)
}

#[derive(PartialEq, Eq)]
enum VertexKey {
    Shader(Id, Option<Id>, u32),
    Fixed(fixed_core::VertexLayout),
}

fn vertex_layout(
    env: &Env<'_>,
    hot: &HotDevice,
    vs: Option<&StageProgram>,
    fixed: Option<fixed_core::VertexLayout>,
) -> Result<Rc<VertexLayout>, u32> {
    let key = match vs {
        Some(vs) => VertexKey::Shader(vs.id, hot.buffers.declaration, hot.fixed.fvf),
        None => VertexKey::Fixed(fixed.unwrap()),
    };
    if let Some(layout) = hot.vertex_layout.borrow().as_ref().filter(|l| l.key == key) {
        return Ok(layout.clone());
    }
    let inputs = match vs {
        Some(vs) => inputs(env, hot, &vs.parsed)?,
        None => fixed_core::inputs(fixed.unwrap()),
    };
    let layout = Rc::new(VertexLayout::new(key, inputs));
    hot.vertex_layout.replace(Some(layout.clone()));
    Ok(layout)
}

pub(super) fn prepare(
    env: &mut Env<'_>,
    pointer: u32,
    kind: i32,
    count: u32,
    up: Option<(GuestPtr<u8>, u32)>,
    indices: Option<&buffers::Indices>,
    start: u32,
) -> Result<fixed::Draw, u32> {
    prepare_source(
        env,
        pointer,
        kind,
        count,
        up.map(|(data, stride)| UpSource::Win32(data, stride)),
        indices,
        start,
    )
}
pub(super) fn prepare_up64(
    env: &mut Env<'_>,
    pointer: u32,
    kind: i32,
    count: u32,
    data: adv_abi::guest::GuestPtr64<u8>,
    stride: u32,
    indices: Option<&buffers::Indices>,
) -> Result<fixed::Draw, u32> {
    prepare_source(
        env,
        pointer,
        kind,
        count,
        Some(UpSource::Win64(data, stride)),
        indices,
        0,
    )
}
fn prepare_source(
    env: &mut Env<'_>,
    pointer: u32,
    kind: i32,
    count: u32,
    up: Option<UpSource>,
    indices: Option<&buffers::Indices>,
    start: u32,
) -> Result<fixed::Draw, u32> {
    let result = prepare_checked(env, pointer, kind, count, up, indices, start);
    if let Err(code) = result
        && code == UNAVAILABLE
    {
        let detail = device(env, pointer)
            .map(|d| {
                let hot = d.hot.borrow();
                [hot.shaders.vertex, hot.shaders.pixel]
                    .into_iter()
                    .flatten()
                    .filter_map(|id| shaders::bound(env, id))
                    .filter_map(|s| s.translation.as_ref().err().cloned())
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        adv_abi::warn_unavailable(
            env,
            "IDirect3DDevice9::DrawPrimitive",
            &format!("programmable shader/declaration unavailable: {detail}"),
        );
    }
    result
}
fn color_features(
    ps: Option<&Shader>,
    constants: &shaders::Registers,
    secondary: bool,
) -> Result<u32, u32> {
    let bound = if secondary { 3 } else { 1 };
    let colors = match ps {
        Some(shader) => shader
            .active_color_outputs(bound, &constants.booleans, &constants.integers)
            .ok_or(UNAVAILABLE)?,
        None => 1,
    };
    Ok((if colors & 1 == 0 {
        source::OMIT_PRIMARY_COLOR
    } else {
        0
    }) | (if colors & 2 != 0 {
        source::SECOND_COLOR_TARGET
    } else {
        0
    }))
}
pub(super) fn raster_parameters(
    fixed: &fixed::Fixed,
    stages: fixed_core::Stages,
    lowered: &fixed_core::Lowered,
) -> [[u32; 4]; 40] {
    let v = lowered.state.viewport;
    let mut parameters = [[0; 4]; 40];
    parameters[0] = [
        v.width.to_bits(),
        v.height.to_bits(),
        v.x.to_bits(),
        v.y.to_bits(),
    ];
    parameters[1] = [
        op(lowered.state.texture_op),
        op(lowered.state.alpha_texture_op),
        compare(lowered.state.alpha_test),
        lowered.state.alpha_reference.to_bits(),
    ];
    parameters[13] = stages.second().unwrap_or_default();
    parameters[36] = fixed_core::tnl::color(fixed.render[&60]).map(f32::to_bits);
    parameters[37] = stages.first();
    parameters[38] = lowered.raster_parameters;
    parameters[3] = [fixed.render[&152], fixed.render[&28], fixed.render[&35], 0];
    for n in 0..6 {
        parameters[4 + n] = fixed.clip_planes[n].map(f32::to_bits);
    }
    let color = fixed.render[&34];
    parameters[10] = [
        ((color >> 16) & 255) as f32 / 255.,
        ((color >> 8) & 255) as f32 / 255.,
        (color & 255) as f32 / 255.,
        1.,
    ]
    .map(f32::to_bits);
    parameters[11] = [
        fixed.render[&36],
        fixed.render[&37],
        fixed.render[&38],
        fixed.render[&154],
    ];
    parameters[12] = [
        fixed.render[&155],
        fixed.render[&166],
        fixed.render[&156],
        0,
    ];
    parameters
}

fn prepare_checked(
    env: &mut Env<'_>,
    pointer: u32,
    kind: i32,
    count: u32,
    up: Option<UpSource>,
    indices: Option<&buffers::Indices>,
    start: u32,
) -> Result<fixed::Draw, u32> {
    let d = device(env, pointer).ok_or(INVALID)?;
    let needs_reset = d.needs_reset;
    let hot_cell = d.hot.clone();
    let hot = hot_cell.borrow();
    let (vs_id, ps_id) = (hot.shaders.vertex, hot.shaders.pixel);
    let stages = hot.stages();
    // Like Wine's DrawPrimitiveUP, allow immediate draws between scenes.
    if needs_reset || (!hot.scene && (up.is_none() || indices.is_some())) {
        return Err(INVALID);
    }
    if vs_id.is_none() && ps_id.is_none() && hot.fixed.render[&152] != 0 {
        return Err(UNAVAILABLE);
    }
    let plan = shader_plan(env, &hot)?;
    let (vs, ps) = (&plan.vertex, &plan.pixel);
    let vt = vs.as_ref().map(|s| s.translation.as_ref());
    let pt = ps.as_ref().map(|s| s.translation.as_ref());
    let length = fixed::primitive_length(kind, count)?;
    if indices.is_some_and(|i| i.bytes.len() != length as usize) {
        return Err(INVALID);
    }
    let instanced = indices.is_some()
        && up.is_none()
        && hot.buffers.frequencies[0] & buffers::INDEXED_DATA != 0;
    let instance_count = if instanced {
        buffers::instances(&hot.buffers)
    } else {
        1
    };
    let fixed_layout = if vs.is_none() {
        let mut layout = fixed::layout(env, pointer).map_err(|e| e.code)?;
        if let Some(up) = up
            && hot.buffers.declaration.is_none()
        {
            let stride = up.stride();
            // A trailing FVF input outside the UP record has the default
            // components. A partial input is still an invalid stride.
            for coordinate in &mut layout.texcoords {
                if coordinate.is_some_and(|(_, offset, _)| offset >= stride) {
                    *coordinate = None;
                }
            }
        }
        Some(layout)
    } else {
        None
    };
    if instanced
        && let Some(layout) = fixed_layout
        && (fixed_core::features(
            &hot.fixed,
            Some(layout.transformed),
            fixed::state_map::rules(&hot),
            stages,
        ) != 0
            || layout.specular.is_some())
    {
        return Err(UNAVAILABLE);
    }
    let topology = fixed::topology(kind)?;
    let variant = fixed_layout
        .map(|layout| VertexProgram::new(layout, &hot.fixed, topology))
        .transpose()
        .map_err(fixed::Rejected::from)
        .map_err(|e| e.code)?;
    let mut output_indices = indices.map(|i| i.bytes.clone());
    let first = indices.map_or(0, |i| i.first);
    let last = match &output_indices {
        Some(i) => first
            .checked_add(i.maximum().ok_or(INVALID)?)
            .ok_or(INVALID)?,
        None => length - 1,
    };
    let mut vertex_count = last - first + 1;
    let layout = vertex_layout(env, &hot, vs.as_ref(), fixed_layout)?;
    let input_spec = &layout.inputs;
    if up.is_some() && fixed_layout.is_some() && input_spec.iter().any(|i| i.stream != 0) {
        return Err(UNAVAILABLE);
    }
    let mut streams = streams::capture(
        env,
        &hot,
        &layout,
        up,
        start,
        first..=last,
        instanced,
        fixed_layout.is_some(),
    )?;
    let (target, image, raster) =
        fixed::prepare_state(env, pointer, topology, variant).map_err(|e| e.code)?;
    let lowered = &raster.lowered;
    let features = lowered.program.features
        | color_features(
            ps.as_ref().map(|s| s.parsed.as_ref()),
            &hot.shaders.pixel_constants,
            !target.extra_colors().is_empty(),
        )?;
    let variant = lowered.program.vertex;
    let mut usage = [vt, pt].map(|t| t.map_or(Default::default(), |t| t.constants));
    let extra = shaders::bump_constants(&hot.fixed, usage[1]);
    let (pixel_constants, pixel_key) = hot.shaders.pixel_constants.snapshot(usage[1], &extra);
    let (vertex_constants, vertex_key) = if let Some(variant) = &variant {
        let (snapshot, registers) = variant
            .constants(&hot.fixed)
            .map_err(fixed::Rejected::from)
            .map_err(|e| e.code)?;
        usage[0] = registers;
        // POSITIONT can bypass a still-bound shader. Keep the same state
        // identity as the recording and reuse probes.
        (
            snapshot,
            recording::constant_key(env, &hot, crate::shader::Stage::Vertex),
        )
    } else {
        hot.shaders.vertex_constants.snapshot(usage[0], &[])
    };
    let (recording_key, hashed) = recording::draw_identity(&hot, vertex_key, pixel_key);
    env.ext.get_mut::<State>().frames.draw_key_hashes += u64::from(hashed);
    let mut draw = fixed::Draw {
        target,
        image,
        state: lowered.state,
        raster_key: Some(raster.raster_key),
        vertices: Arc::default(),
        texcoords: None,
        programmable: None,
        recording_key,
        program_key: 0,
        fixed_vertex: variant
            .as_ref()
            .map(|v| bounds(v, &hot.fixed, length, ps.is_none())),
    };
    let simple_fixed = vs_id.is_none()
        && ps_id.is_none()
        && features == 0
        && !instanced
        && stages.second().is_none();
    if simple_fixed && matches!(kind, 2 | 3) {
        fixed::prepare_lines(&mut draw, &streams, output_indices.as_ref(), length)?;
        return Ok(draw);
    }
    let expand_points = kind == 1 && !simple_fixed;
    if vs.is_some() {
        env.ext.get_mut::<State>().programs.last_draw = Some((kind, up.map(UpSource::stride)));
    }
    if kind == 6 {
        let original = output_indices
            .take()
            .unwrap_or_else(|| (0..length).collect::<IndexBytes>());
        let mut fan = Vec::with_capacity(count as usize * 3);
        for n in 1..original.len() - 1 {
            fan.extend_from_slice(&[original[0], original[n], original[n + 1]]);
        }
        output_indices = Some(fan.into());
    }
    if expand_points {
        let mut budget = 0usize;
        for stream in &mut streams {
            let width = stream
                .attributes
                .iter()
                .map(|a| a.offset + a.format.size())
                .max()
                .unwrap_or(0) as usize;
            let stride = if stream.stride == 0 {
                width
            } else {
                stream.stride as usize
            };
            let size = (vertex_count as usize)
                .checked_mul(6)
                .and_then(|v| v.checked_mul(stride))
                .ok_or(INVALID)?;
            budget = budget
                .checked_add(size)
                .filter(|v| *v <= 16 * 1024 * 1024)
                .ok_or(INVALID)?;
            stream.bytes = std::mem::take(&mut stream.bytes).points(
                vertex_count,
                stream.stride as usize,
                width,
            );
            stream.stride = stride as u32;
        }
        vertex_count = vertex_count.checked_mul(6).ok_or(INVALID)?;
        output_indices = None;
        draw.state.topology = adv_device::gpu::Topology::Triangles;
        draw.state.cull = adv_device::gpu::Cull::None;
        draw.raster_key = None;
    }
    let Samplers { slots, reads } = &plan.samplers;
    let mut bindings = Vec::with_capacity(slots.len());
    for &(vertex, index) in slots {
        let slot = Samplers::slot(vertex, index);
        bindings.push(if !vertex && ps.is_none() && index == 0 {
            ProgramTexture {
                image: draw.image.clone(),
                sampler: draw.state.sampler,
            }
        } else if reads & (1 << slot) != 0 {
            texture(env, &hot, slot, &draw.state)?
        } else {
            ProgramTexture {
                image: None,
                sampler: draw.state.sampler,
            }
        });
    }
    let second = stages.second();

    let mut parameters = raster.parameters;
    parameters[2][0] = u32::from(
        draw.image
            .as_ref()
            .is_some_and(|i| i.alpha_mode() == adv_device::gpu::AlphaMode::Opaque),
    );
    parameters[2][3] = u32::from(expand_points);
    parameters[15][0] = fixed_layout.map_or(0, |l| if l.transformed { 1 } else { 2 });
    for (ordinal, binding) in bindings.iter().enumerate() {
        parameters[16 + ordinal] = adv_device::gpu::sampler_parameters(binding.sampler);
        if binding
            .image
            .as_ref()
            .is_some_and(|i| i.alpha_mode() == adv_device::gpu::AlphaMode::Opaque)
        {
            parameters[14][0] |= 1 << ordinal;
        }
    }
    let key = ProgramKey {
        vertex: vs.as_ref().map(|s| s.id),
        pixel: ps.as_ref().map(|s| s.id),
        inputs: layout.formats.clone(),
        second: second.is_some(),
        features: (hot.fixed.render[&152], hot.fixed.render[&28] != 0),
        fixed: features,
        fixed_vertex: variant,
    };
    let generated = u64::from(key.fixed_vertex.is_some());
    let local_hit = hot
        .program_hit
        .borrow()
        .as_ref()
        .filter(|(cached_key, _, _)| cached_key == &key)
        .map(|(_, program, program_key)| (program.clone(), *program_key));
    drop(hot);
    let report = env.ext.get_mut::<State>();
    let (program, program_key) = if let Some(hit) = local_hit {
        report.frames.fixed_shader_cache_hits += generated;
        hit
    } else {
        let cache = &mut report.programs;
        let hit = if let Some(hit) = cache.get(&key) {
            report.frames.fixed_shader_cache_hits += generated;
            hit
        } else {
            let prepared = cache.warming.remove(&key).and_then(|job| {
                let at = cache
                    .warming_order
                    .iter()
                    .position(|(k, _)| k == &key)
                    .unwrap();
                cache.warming_bytes -= cache.warming_order.remove(at).unwrap().1;
                job.wait().as_ref().ok().cloned()
            });
            let program = if let Some(program) = prepared {
                program
            } else {
                let source = source::build_with_fixed(
                    [
                        vs.as_ref().map(|s| s.parsed.as_ref()),
                        ps.as_ref().map(|s| s.parsed.as_ref()),
                    ],
                    [vt, pt],
                    input_spec,
                    slots,
                    (second.is_some(), key.features.0, key.features.1, key.fixed),
                    key.fixed_vertex.as_ref(),
                )?;
                let mut program = Program::new(source.into(), slots.iter().map(|s| s.0).collect());
                program.constants = usage;
                report.frames.fixed_shaders_built += generated;
                program
            };
            let program_key = recording::hash(&key);
            report.frames.draw_key_hashes += 1;
            cache.insert(key.clone(), program.clone(), program_key);
            (program, program_key)
        };
        *hot_cell.borrow().program_hit.borrow_mut() = Some((key, hit.0.clone(), hit.1));
        hit
    };
    draw.program_key = program_key;
    draw.programmable = Some(Arc::new(ProgrammableDraw {
        instance_count,
        program,
        streams,
        indices: output_indices,
        vertex_count,
        vertex_constants,
        pixel_constants,
        textures: bindings,
        parameters,
    }));
    Ok(draw)
}
fn texture(
    env: &Env<'_>,
    hot: &HotDevice,
    slot: usize,
    state: &adv_device::gpu::DrawState,
) -> Result<ProgramTexture, u32> {
    // Extended slots share the same resource ownership rules as stage zero.
    let id = if slot == 0 {
        hot.texture
    } else {
        *hot.shaders.textures.get(slot).ok_or(INVALID)?
    };
    let Some(id) = id else {
        return Ok(ProgramTexture {
            image: None,
            sampler: state.sampler,
        });
    };
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.sys.objects, id) else {
        return Err(INVALID);
    };
    if resources::sampling_blocked(env, r) {
        return Err(INVALID);
    }
    let image = (env.ext.get::<State>().provider.target)(env.ext, r.surface.ok_or(INVALID)?)
        .ok_or(INVALID)?
        .image;
    let mut sampler = hot
        .fixed
        .program_sampler(slot)
        .map_err(fixed::Rejected::from)
        .map_err(|e| e.code)?;
    sampler.first_level = if sampler.mip.is_none() {
        r.lod
    } else {
        r.lod.max(sampler.first_level)
    }
    .min(image.mip_levels() - 1);
    Ok(ProgramTexture {
        image: Some(image),
        sampler,
    })
}
fn op(o: adv_device::gpu::TextureOp) -> u32 {
    use adv_device::gpu::TextureOp::*;
    match o {
        Color => 0,
        Texture => 1,
        Multiply => 2,
        Add => 3,
        Subtract => 4,
        Multiply2x => 5,
        Multiply4x => 6,
    }
}
fn compare(o: adv_device::gpu::Compare) -> u32 {
    use adv_device::gpu::Compare::*;
    match o {
        Never => 0,
        Less => 1,
        Equal => 2,
        LessEqual => 3,
        Greater => 4,
        NotEqual => 5,
        GreaterEqual => 6,
        Always => 7,
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn key(id: u32) -> ProgramKey {
        ProgramKey {
            vertex: None,
            pixel: None,
            inputs: Arc::default(),
            second: false,
            features: (id, false),
            fixed: id,
            fixed_vertex: None,
        }
    }

    // spec: GFX-CACHE-1 GFX-CACHE-5
    #[test]
    fn program_cache_lru_keeps_hot_entry_and_evicts_least_recently_used() {
        let mut cache = ProgramCache::default();
        for i in 0..1024u32 {
            let prog = Program::new(Arc::from(format!("// shader {i}")), Vec::new());
            cache.insert(key(i), prog, u128::from(i));
        }
        assert_eq!(cache.entries.len(), 1024);
        // Refresh key(0); key(1) becomes the least recently used entry.
        assert_eq!(cache.get(&key(0)).unwrap().1, 0);
        cache.insert(
            key(1024),
            Program::new(Arc::from("// new"), Vec::new()),
            1024,
        );
        assert_eq!(cache.entries.len(), 1024);
        assert!(cache.get(&key(0)).is_some());
        assert!(cache.get(&key(1)).is_none());
        assert!(cache.get(&key(1024)).is_some());
    }
}
