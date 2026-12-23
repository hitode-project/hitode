//! Proven local texture reads, expressed in source texels and destination pixels.
use super::*;
use crate::shader::{
    Opcode, Register, RegisterKind, Shader, SourceModifier,
    sm::{Inputs, Outputs, PLACED},
};
use adv_device::gpu::{Address, Filter, Sampler, Topology};

pub(in crate::d3d9::recording) use crate::record::damage::sampling::{Mapping, Read};

/// No mapping is inferred from arbitrary shader output or from sampled values.
pub(in crate::d3d9::recording) fn prepare(
    env: &Env<'_>,
    device: &Device,
    operation: &Operation,
    reads: &[Content],
) -> smallvec::SmallVec<[Read; 2]> {
    if !reads
        .iter()
        .any(|k| device.frame.core.damage.tracked_source(k))
    {
        return smallvec::SmallVec::new();
    }
    let result = match operation {
        Operation::Copy {
            source,
            rectangle,
            region,
            filter,
            ..
        } if reads.len() == 1 => {
            let (scale, offset) = adv_device::gpu::BlitMapping::between(*rectangle, *region)
                .sampling(*filter, [source.width(), source.height()]);
            Mapping::new(
                scale,
                offset,
                if *filter == Filter::Linear { 0.5 } else { 0. },
                full(source),
            )
            .map(|mapping| {
                smallvec::smallvec![Read {
                    source: reads[0],
                    mapping,
                }]
            })
        }
        Operation::Draw(draw) => draw_reads(env, device, draw)
            .inspect_err(|why| super::super::trace::unmapped(why))
            .ok(),
        _ => None,
    };
    result.unwrap_or_default()
}

/// One varying component as `scale * varying + offset`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::d3d9) struct Coordinate {
    varying: usize,
    component: usize,
    scale: f64,
    offset: f64,
}
pub(in crate::d3d9) type CoordinatePair = (usize, [Coordinate; 2]);

#[derive(Clone)]
pub(in crate::d3d9) enum CachedCoordinates {
    Static(Option<Arc<[CoordinatePair]>>),
    Dynamic,
}
impl Coordinate {
    fn varying(varying: usize, component: usize) -> Self {
        Self {
            varying,
            component,
            scale: 1.,
            offset: 0.,
        }
    }
    fn affine(self, scale: f64, offset: f64) -> Self {
        Self {
            scale: self.scale * scale,
            offset: self.offset * scale + offset,
            ..self
        }
    }
}

/// Track varyings through MOV, ADD, MUL and MAD with constants as affine
/// forms; other arithmetic and texture results cannot become a coordinate
/// proof. Other pixel arithmetic may consume samples locally. `constant`
/// reads float constant registers the shader does not define.
fn coordinates(
    shader: &Shader,
    vertex: Option<&Shader>,
    constant: &dyn Fn(usize) -> [f32; 4],
) -> Option<Vec<(usize, [Coordinate; 2])>> {
    use Opcode::*;
    if shader.version.major < 2 {
        return None;
    }
    let mut inputs = [[None; 4]; 16];
    let mut textures = [[None; 4]; 8];
    let mut temporary = [[None; 4]; 32];
    for (n, components) in textures.iter_mut().enumerate() {
        for (c, value) in components.iter_mut().enumerate() {
            *value = Some(Coordinate::varying(2 + n, c));
        }
    }
    for (n, input) in inputs.iter_mut().take(2).enumerate() {
        for (c, component) in input.iter_mut().enumerate() {
            *component = Some(Coordinate::varying(n, c));
        }
    }
    if shader.version.major >= 3 {
        inputs = [[None; 4]; 16];
        for d in shader
            .inputs
            .iter()
            .filter(|d| d.register.kind == RegisterKind::Input)
        {
            let varying = if vertex.is_some_and(|v| v.version.major == 3) {
                usize::from(d.register.index)
            } else {
                match (d.usage, d.index) {
                    (10, n @ 0..=1) => usize::from(n),
                    (5, n @ 0..=7) => 2 + usize::from(n),
                    _ => return None,
                }
            };
            if varying >= 10 {
                return None;
            }
            for c in 0..4 {
                inputs.get_mut(usize::from(d.register.index))?[c] =
                    Some(Coordinate::varying(varying, c));
            }
        }
    }
    let defined: Vec<(u16, [f32; 4])> = shader
        .instructions
        .iter()
        .filter(|i| i.opcode == Def)
        .filter_map(|i| {
            let d = i.destination.as_ref()?;
            let value: [u32; 4] = i.immediate.as_slice().try_into().ok()?;
            (d.register.kind == RegisterKind::Float)
                .then(|| (d.register.index, value.map(f32::from_bits)))
        })
        .collect();
    let mut samples = Vec::new();
    for instruction in &shader.instructions {
        if instruction.predicate.is_some()
            || instruction.coissue
            || instruction.destination.as_ref().is_some_and(|d| d.centroid)
        {
            return None;
        }
        if matches!(
            instruction.opcode,
            Call | CallNz
                | Loop
                | Ret
                | EndLoop
                | Label
                | Rep
                | EndRep
                | If
                | Ifc
                | Else
                | EndIf
                | Break
                | Breakc
                | Breakp
                | Dsx
                | Dsy
                | Texldd
                | Texldl
                | Texbem
                | Texbeml
                | Texreg2ar
                | Texreg2gb
                | Texm3x2pad
                | Texm3x2tex
                | Texm3x3pad
                | Texm3x3tex
                | Texm3x3spec
                | Texm3x3vspec
                | Texreg2rgb
                | Texdp3tex
                | Texm3x2depth
                | Texdp3
                | Texm3x3
                | Texdepth
                | Texcoord
                | Phase
        ) {
            return None;
        }
        if matches!(instruction.opcode, Nop | Dcl | Def | Defi | Defb | Texkill) {
            continue;
        }
        let read = |register: Register| match register.kind {
            RegisterKind::Temp => temporary.get(usize::from(register.index)).copied(),
            RegisterKind::Input => inputs.get(usize::from(register.index)).copied(),
            RegisterKind::Address => textures.get(usize::from(register.index)).copied(),
            _ => None,
        };
        // A source as affine forms, or as constant values; NEG keeps either.
        let negated = |s: &crate::shader::Source| match s.modifier {
            SourceModifier::None => Some(1.),
            SourceModifier::Negate => Some(-1.),
            _ => None,
        };
        let affine = |s: &crate::shader::Source| -> [Option<Coordinate>; 4] {
            let (Some(sign), None) = (negated(s), s.relative) else {
                return [None; 4];
            };
            read(s.register).map_or([None; 4], |values| {
                s.swizzle
                    .map(|c| values[usize::from(c)].map(|v| v.affine(sign, 0.)))
            })
        };
        let constant = |s: &crate::shader::Source| -> Option<[f64; 4]> {
            let (Some(sign), None) = (negated(s), s.relative) else {
                return None;
            };
            if s.register.kind != RegisterKind::Float {
                return None;
            }
            let n = s.register.index;
            let value = defined
                .iter()
                .rev()
                .find(|(r, _)| *r == n)
                .map_or_else(|| constant(usize::from(n)), |(_, v)| *v);
            Some(s.swizzle.map(|c| sign * f64::from(value[usize::from(c)])))
        };
        let sources = &instruction.sources;
        let source = sources.first().map(affine);
        if instruction.opcode == Tex {
            if instruction.controls != 0 {
                return None;
            }
            let sampler = instruction.sources.get(1)?;
            if sampler.register.kind != RegisterKind::Sampler || sampler.relative.is_some() {
                return None;
            }
            let source = source?;
            samples.push((
                usize::from(sampler.register.index),
                [source[0]?, source[1]?],
            ));
        }
        let destination = instruction.destination.as_ref()?;
        if destination.relative.is_some() {
            return None;
        }
        let plain =
            !destination.saturate && !destination.partial_precision && destination.shift == 0;
        // value * scale + offset with one affine operand and constant others.
        let combine = |value: [Option<Coordinate>; 4],
                       scale: Option<[f64; 4]>,
                       offset: Option<[f64; 4]>| {
            std::array::from_fn(|c| {
                value[c].map(|v| v.affine(scale.map_or(1., |s| s[c]), offset.map_or(0., |o| o[c])))
            })
        };
        let either = |a: usize, b: usize| {
            let (x, y) = (sources.get(a)?, sources.get(b)?);
            match (constant(x), constant(y)) {
                (None, Some(k)) => Some((affine(x), k)),
                (Some(k), None) => Some((affine(y), k)),
                _ => None,
            }
        };
        let moved = match instruction.opcode {
            _ if !plain => [None; 4],
            Mov => source.unwrap_or([None; 4]),
            Add => either(0, 1).map_or([None; 4], |(v, k)| combine(v, None, Some(k))),
            Mul => either(0, 1).map_or([None; 4], |(v, k)| combine(v, Some(k), None)),
            Mad => match (either(0, 1), sources.get(2).and_then(constant)) {
                (Some((v, k)), Some(o)) => combine(v, Some(k), Some(o)),
                _ => [None; 4],
            },
            _ => [None; 4],
        };
        let values = match destination.register.kind {
            RegisterKind::Temp => temporary.get_mut(usize::from(destination.register.index)),
            RegisterKind::Address => textures.get_mut(usize::from(destination.register.index)),
            _ => None,
        };
        if let Some(values) = values {
            for c in 0..4 {
                if destination.mask & (1 << c) != 0 {
                    values[c] = moved[c];
                }
            }
        }
    }
    Some(samples)
}

fn cached_coordinates(
    pixel: &crate::d3d9::shaders::Shader,
    vertex: Option<&Shader>,
    constant: &dyn Fn(usize) -> [f32; 4],
) -> Option<smallvec::SmallVec<[CoordinatePair; 2]>> {
    let sm3_vs = usize::from(vertex.is_some_and(|v| v.version.major == 3));
    let entry = pixel.sampling_coordinates[sm3_vs].get_or_init(|| {
        let used_external = std::cell::Cell::new(false);
        let result = coordinates(&pixel.parsed, vertex, &|_| {
            used_external.set(true);
            [0.; 4]
        });
        if used_external.get() {
            CachedCoordinates::Dynamic
        } else {
            CachedCoordinates::Static(result.map(Into::into))
        }
    });
    match entry {
        CachedCoordinates::Static(saved) => saved
            .as_ref()
            .map(|slice| smallvec::SmallVec::from_slice(slice)),
        CachedCoordinates::Dynamic => {
            coordinates(&pixel.parsed, vertex, constant).map(smallvec::SmallVec::from_vec)
        }
    }
}

fn draw_vertex_count(draw: &fixed::Draw, has_vertex_shader: bool) -> usize {
    let transformed = draw
        .programmable
        .as_ref()
        .is_some_and(|p| p.parameters[15][0] != 0);
    if let Some(fixed) = &draw.fixed_vertex {
        draw.programmable.as_ref().map_or(0, |p| {
            p.indices.as_ref().map_or(fixed.count as usize, |i| i.len())
        })
    } else if !has_vertex_shader && !transformed {
        draw.vertices.len()
    } else {
        draw.programmable
            .as_ref()
            .map_or(0, |p| p.vertex_count as usize)
    }
}

fn draw_reads(
    env: &Env<'_>,
    device: &Device,
    draw: &fixed::Draw,
) -> Result<smallvec::SmallVec<[Read; 2]>, &'static str> {
    const UNPLACED: &str = "vertices are not 3 to 64 with one positive w";
    if draw
        .programmable
        .as_ref()
        .is_some_and(|p| p.instance_count != 1 || p.streams.iter().any(|s| s.instance))
    {
        return Err("instanced draw");
    }
    if !matches!(
        draw.state.topology,
        Topology::Triangles | Topology::TriangleStrip
    ) {
        return Err("not a triangle list or strip");
    }
    let hot = device.hot.borrow();
    // Neutral vertices mean POSITIONT bypassed the bound vertex shader.
    let vertex = hot
        .shaders
        .vertex
        .filter(|_| {
            draw.vertices.is_empty()
                && draw
                    .programmable
                    .as_ref()
                    .is_none_or(|p| p.parameters[15][0] == 0)
        })
        .and_then(|id| shaders::bound(env, id));
    if !(3..=64).contains(&draw_vertex_count(draw, vertex.is_some())) {
        return Err(UNPLACED);
    }
    if vertex.is_some_and(|v| {
        v.translation
            .as_ref()
            .ok()
            .is_none_or(|t| !t.samplers.is_empty())
    }) {
        return Err("vertex shader samples or is untranslated");
    }
    let pixel = hot.shaders.pixel.and_then(|id| shaders::bound(env, id));
    let samples = if let Some(pixel) = pixel {
        let constants = draw.programmable.as_ref().map(|p| &p.pixel_constants);
        let constant = |n: usize| constants.map_or([0.; 4], |c| c.register(n).map(f32::from_bits));
        cached_coordinates(pixel, vertex.map(|v| v.parsed.as_ref()), &constant).ok_or_else(
            || {
                if super::super::trace::capturing() {
                    super::super::trace::detail(unmapped_detail(draw, vertex, pixel));
                }
                "pixel shader coordinates are not plain varyings"
            },
        )?
    } else {
        if draw
            .programmable
            .as_ref()
            .is_some_and(|p| p.textures.len() > 1)
        {
            return Err("several textures without a pixel shader");
        }
        smallvec::smallvec![(0, [Coordinate::varying(2, 0), Coordinate::varying(2, 1)])]
    };
    if vertex.is_some_and(|v| v.translation.as_ref().is_err()) {
        return Err("vertex shader is untranslated");
    }
    let mut bindings = smallvec::SmallVec::<[_; 2]>::new();
    for (slot, coordinates) in samples {
        let binding = if let Some(p) = &draw.programmable {
            let ordinal = if let Some(pixel) = pixel {
                pixel
                    .translation
                    .as_ref()
                    .map_err(|_| "pixel shader is untranslated")?
                    .samplers
                    .iter()
                    .position(|s| usize::from(s.index) == slot)
                    .ok_or("sampler is not translated")?
            } else {
                0
            };
            let texture = p.textures.get(ordinal).ok_or("texture is not bound")?;
            (
                texture.image.as_ref().ok_or("texture has no image")?,
                texture.sampler,
            )
        } else {
            (
                draw.image.as_ref().ok_or("texture has no image")?,
                draw.state.sampler,
            )
        };
        let resource = if slot == 0 {
            hot.texture
        } else {
            *hot.shaders
                .textures
                .get(slot)
                .ok_or("texture is not bound")?
        }
        .ok_or("texture is not bound")?;
        bindings.push((resource, coordinates, binding.0, binding.1));
    }
    let refuted = |vertices: &[Vertex]| {
        bindings.iter().any(|&(_, coordinates, image, _)| {
            refuted(vertices, coordinates, [image.width(), image.height()])
        })
    };
    let mut scratch = device.frame.placement.borrow_mut();
    let vertices = vertices(
        draw,
        vertex.map(|v| v.parsed.as_ref()),
        pixel.map(|p| p.parsed.as_ref()),
        &mut scratch,
        refuted,
    )?;
    let mut result = smallvec::SmallVec::new();
    for (resource, coordinates, image, sampler) in bindings {
        let mapping = mapping(&vertices, coordinates, image, sampler).ok_or_else(|| {
            if super::super::trace::capturing() {
                let coordinates: Vec<_> = vertices
                    .iter()
                    .map(|v| (v.position, v.coordinates(coordinates)))
                    .collect();
                super::super::trace::detail(format!("    sampler {sampler:?}: {coordinates:?}"));
            }
            NOT_AFFINE
        })?;
        result.push(Read {
            source: key::content(env, resource, Some(0), 0),
            mapping,
        });
    }
    Ok(result)
}

const NOT_AFFINE: &str = "texels are not an axis-aligned affine map of pixels";

/// What the live debugger shows for a draw whose coordinates are not
/// proven: both programs, the vertices as positioned, and the textures.
fn unmapped_detail(
    draw: &fixed::Draw,
    vertex: Option<&crate::d3d9::shaders::Shader>,
    pixel: &crate::d3d9::shaders::Shader,
) -> String {
    let mut text = vec![format!(
        "    pixel {}",
        super::super::trace::program(&pixel.parsed)
    )];
    text.push(match vertex {
        Some(v) => format!("    vertex {}", super::super::trace::program(&v.parsed)),
        None => format!(
            "    vertex: none, transformed {}",
            draw.programmable
                .as_ref()
                .is_some_and(|p| p.parameters[15][0] != 0)
        ),
    });
    let vertex = vertex.map(|v| v.parsed.as_ref());
    let mut scratch = crate::shader::sm::Scratch::default();
    match vertices(draw, vertex, Some(&pixel.parsed), &mut scratch, |_| false) {
        Ok(vertices) => {
            for v in &vertices {
                text.push(format!(
                    "    vertex at {:?}: t0 {:?} t1 {:?}",
                    v.position, v.varyings[2], v.varyings[3]
                ));
            }
        }
        Err(_) => text.push("    vertices: not positioned".into()),
    }
    for t in draw.programmable.iter().flat_map(|p| &p.textures) {
        text.push(format!(
            "    texture {:?} {:?}",
            t.image.as_ref().map(|i| (i.width(), i.height())),
            t.sampler
        ));
    }
    text.join("\n")
}
struct Vertex {
    position: [f64; 2],
    varyings: [[f32; 4]; 10],
}
impl Vertex {
    fn coordinates(&self, coordinates: [Coordinate; 2]) -> [f64; 2] {
        coordinates.map(|c| f64::from(self.varyings[c.varying][c.component]) * c.scale + c.offset)
    }
}

/// The vertices as positioned. A draw's first ones may already disprove its
/// mapping: `refuted` sees them before the rest are computed.
fn vertices(
    draw: &fixed::Draw,
    vertex: Option<&Shader>,
    pixel: Option<&Shader>,
    scratch: &mut crate::shader::sm::Scratch,
    refuted: impl Fn(&[Vertex]) -> bool,
) -> Result<Vec<Vertex>, &'static str> {
    const UNPLACED: &str = "vertices are not 3 to 64 with one positive w";
    let transformed = draw
        .programmable
        .as_ref()
        .is_some_and(|p| p.parameters[15][0] != 0);
    let count = draw_vertex_count(draw, vertex.is_some());
    if !(3..=64).contains(&count) {
        return Err(UNPLACED);
    }
    let mut result = Vec::with_capacity(count);
    let mut common_w = None;
    let mut inputs = smallvec::SmallVec::<[Inputs; 4]>::new();
    while result.len() < count {
        let first = result.len();
        let batch_len = PLACED.min(count - first);
        let mut shaded = match vertex {
            Some(vertex) => {
                inputs.resize_with(batch_len, Inputs::default);
                shade(draw, vertex, first, &mut inputs[..batch_len], scratch).ok_or(UNPLACED)?
            }
            None => smallvec::SmallVec::new(),
        }
        .into_iter();
        for n in first..count.min(first + PLACED) {
            let output = match vertex {
                Some(_) => shaded.next(),
                None => unshaded(draw, transformed, n),
            }
            .ok_or(UNPLACED)?;
            let vertex = placed(draw, (vertex, pixel), output, &mut common_w).ok_or(UNPLACED)?;
            result.push(vertex);
        }
        if result.len() < count && refuted(&result) {
            return Err(NOT_AFFINE);
        }
    }
    Ok(result)
}

/// The vertex shader's outputs for the vertices from `first`.
fn shade(
    draw: &fixed::Draw,
    vertex: &Shader,
    first: usize,
    inputs: &mut [Inputs],
    scratch: &mut crate::shader::sm::Scratch,
) -> Option<smallvec::SmallVec<[Outputs; PLACED]>> {
    let program = draw.programmable.as_ref()?;
    for (n, input) in inputs.iter_mut().enumerate() {
        *input = vertex_input(program, (first + n) as u32)?;
    }
    vertex
        .program()?
        .run_all(inputs, &program.vertex_constants, scratch)
        .ok()
}

/// Vertex `n` of a draw without a vertex shader.
fn unshaded(draw: &fixed::Draw, transformed: bool, n: usize) -> Option<Outputs> {
    Some(if transformed {
        let p = draw.programmable.as_ref()?;
        let index = if draw.fixed_vertex.is_some() {
            super::fixed_index(p, n)
        } else {
            n
        };
        let input = vertex_input(p, index as u32)?;
        let position = if draw.fixed_vertex.is_some() {
            super::fixed_position(draw, n)?.0
        } else {
            crate::fixed::tnl::pretransformed(input.v[0], draw.state.viewport)?
        };
        let mut output = Outputs {
            position,
            colors: [[1.; 4], [0.; 4]],
            ..Default::default()
        };
        for stream in &p.streams {
            for a in &stream.attributes {
                match a.location {
                    1 => output.colors[0] = input.v[1],
                    n @ 2..=9 => output.texcoords[(n - 2) as usize] = input.v[n as usize],
                    _ => {}
                }
            }
        }
        output
    } else {
        let v = draw.vertices.get(n)?;
        let mut output = Outputs {
            position: v.position,
            colors: [v.color, [0.; 4]],
            ..Default::default()
        };
        output.texcoords[0] = [v.uv[0], v.uv[1], 0., 1.];
        if let Some((count, values)) = &draw.texcoords {
            let start = n * count;
            output.texcoords[..*count].copy_from_slice(values.get(start..start + count)?);
        }
        output
    })
}

/// An output on screen, if its w is finite, positive and `common_w`.
fn placed(
    draw: &fixed::Draw,
    (vertex, pixel): (Option<&Shader>, Option<&Shader>),
    mut output: Outputs,
    common_w: &mut Option<f32>,
) -> Option<Vertex> {
    let w = output.position[3];
    if !w.is_finite() || w <= 0. || common_w.is_some_and(|old| old != w) {
        return None;
    }
    *common_w = Some(w);
    let viewport = draw.state.viewport;
    if vertex.is_some() {
        output.position[0] += w / viewport.width;
        output.position[1] -= w / viewport.height;
    }
    let position = [
        f64::from(viewport.x + (output.position[0] / w + 1.) * viewport.width * 0.5),
        f64::from(viewport.y + (1. - output.position[1] / w) * viewport.height * 0.5),
    ];
    if position.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut varyings = std::array::from_fn(|i| {
        if i < 2 {
            output.colors[i]
        } else {
            output.texcoords[i - 2]
        }
    });
    if let (Some(vertex), Some(pixel)) = (vertex, pixel)
        && vertex.version.major == 3
        && pixel.version.major == 3
    {
        for input in pixel
            .inputs
            .iter()
            .filter(|d| d.register.kind == RegisterKind::Input)
        {
            let output_register = vertex
                .outputs
                .iter()
                .find(|o| o.usage == input.usage && o.index == input.index)?;
            *varyings.get_mut(usize::from(input.register.index))? = *output
                .generic
                .get(usize::from(output_register.register.index))?;
        }
    }
    Some(Vertex { position, varyings })
}

/// Whether these vertices of a draw rule out [`fit`] for all of them. A map
/// within `FIT` texels of every vertex is within `FIT` of a line between two
/// of them, so none is further than twice that from the line.
fn refuted(vertices: &[Vertex], coordinates: [Coordinate; 2], size: [u32; 2]) -> bool {
    (0..2).any(|axis| {
        let size = f64::from(size[axis]);
        let points = || {
            vertices
                .iter()
                .map(|v| (v.position[axis], v.coordinates(coordinates)[axis] * size))
        };
        let (Some(low), Some(high)) = (
            points().min_by(|a, b| a.0.total_cmp(&b.0)),
            points().max_by(|a, b| a.0.total_cmp(&b.0)),
        ) else {
            return false;
        };
        low.0 != high.0 && {
            let scale = (high.1 - low.1) / (high.0 - low.0);
            points()
                .any(|(at, texel)| (texel - (low.1 + (at - low.0) * scale)).abs() > 2. * FIT + 1e-6)
        }
    })
}

/// Largest distance in texels between a vertex and the proven map.
const FIT: f64 = 1. / 256.;

fn mapping(
    vertices: &[Vertex],
    coordinates: [Coordinate; 2],
    image: &Image,
    sampler: Sampler,
) -> Option<Mapping> {
    let vertices = vertices
        .iter()
        .map(|v| (v.position, v.coordinates(coordinates)));
    fit(vertices, image, sampler)
}

pub(in crate::d3d9::recording) fn fit(
    vertices: impl Iterator<Item = ([f64; 2], [f64; 2])> + Clone,
    image: &Image,
    sampler: Sampler,
) -> Option<Mapping> {
    let address = [sampler.u, sampler.v];
    if sampler.first_level != 0 || sampler.mip.is_some() || address.contains(&Address::Border) {
        return None;
    }
    let mut scale = [0.; 2];
    let mut offset = [0.; 2];
    let mut residual = 0.0f64;
    for axis in 0..2 {
        let (low, a) = vertices
            .clone()
            .min_by(|a, b| a.0[axis].total_cmp(&b.0[axis]))?;
        let (high, b) = vertices
            .clone()
            .max_by(|a, b| a.0[axis].total_cmp(&b.0[axis]))?;
        if low[axis] == high[axis] {
            return None;
        }
        let a = a[axis];
        let b = b[axis];
        let size = f64::from(if axis == 0 {
            image.width()
        } else {
            image.height()
        });
        // The proof covers the source and one texel past each edge, including
        // repeat samples from the adjacent periods.
        if !a.is_finite() || !b.is_finite() || a.min(b) * size < -1. || a.max(b) * size > size + 1.
        {
            return None;
        }
        scale[axis] = (b - a) * size / (high[axis] - low[axis]);
        offset[axis] = a * size - low[axis] * scale[axis];
        // Equal homogeneous w makes the interpolation error no larger than
        // its largest vertex error. Allow rounding in tessellated rectangles.
        for (position, value) in vertices.clone() {
            let texel = value[axis] * size;
            let error = (texel - (position[axis] * scale[axis] + offset[axis])).abs();
            if !(0. ..=FIT).contains(&error) || !(-1. ..=size + 1.).contains(&texel) {
                return None;
            }
            // In the base period, a linear mirror tap one texel across the
            // edge reads the same edge texel as clamp.
            if address[axis] == Address::Mirror && !(0. ..=size).contains(&texel) {
                return None;
            }
            residual = residual.max(error);
        }
    }
    let mut mapping = Mapping::new(
        scale,
        offset,
        residual
            + if sampler.min == Filter::Linear || sampler.mag == Filter::Linear {
                0.5
            } else {
                0.
            },
        full(image),
    )?;
    mapping.repeat = [
        sampler.u == Address::Repeat && image.width() > 1,
        sampler.v == Address::Repeat && image.height() > 1,
    ];
    Some(mapping)
}

#[cfg(test)]
mod tests {
    use super::*;
    // spec: GFX-REC-4
    #[test]
    fn constant_arithmetic_keeps_coordinates_affine() {
        // texld r0, t0, s0; mov oC0, r0
        let shader = Shader::parse(&[
            0xffff0200, 0x03000042, 0x800f0000, 0xb0e40000, 0xa0e40800, 0x02000001, 0x800f0800,
            0x80e40000, 0xffff,
        ])
        .unwrap();
        let register = |kind, index| Register { kind, index };
        let temp = register(RegisterKind::Temp, 1);
        let with = |opcode, operands: &[Register]| {
            // OP r1, operands...; texld r0, r1, s0; mov oC0, r0
            let mut s = shader.clone();
            let mut op = s.instructions[0].clone();
            op.opcode = opcode;
            op.destination.as_mut().unwrap().register = temp;
            op.sources = operands
                .iter()
                .map(|&r| crate::shader::Source {
                    register: r,
                    ..shader.instructions[0].sources[0].clone()
                })
                .collect();
            s.instructions.insert(0, op);
            s.instructions[1].sources[0].register = temp;
            s
        };
        let t0 = shader.instructions[0].sources[0].register;
        let c = |n| register(RegisterKind::Float, n);
        let constant = |n: usize| [[0.25, 0.5, 0., 0.], [2., 4., 0., 0.]][n];
        let proof = |s: &Shader| coordinates(s, None, &constant).map(|v| v[0].1);
        let affine = |scale: f64, offset: f64| Coordinate {
            scale,
            offset,
            ..Coordinate::varying(2, 0)
        };
        let [x, y] = proof(&with(Opcode::Add, &[t0, c(0)])).unwrap();
        assert_eq!(x, affine(1., 0.25));
        assert_eq!(
            y,
            Coordinate {
                offset: 0.5,
                ..Coordinate::varying(2, 1)
            }
        );
        assert_eq!(
            proof(&with(Opcode::Add, &[c(0), t0])).unwrap()[0],
            affine(1., 0.25)
        );
        assert_eq!(
            proof(&with(Opcode::Mul, &[t0, c(1)])).unwrap()[0],
            affine(2., 0.)
        );
        assert_eq!(
            proof(&with(Opcode::Mad, &[t0, c(1), c(0)])).unwrap()[0],
            affine(2., 0.25)
        );
        // Two varyings, or a varying times itself, are not one affine form.
        assert!(proof(&with(Opcode::Add, &[t0, t0])).is_none());
        assert!(proof(&with(Opcode::Mul, &[t0, t0])).is_none());
        // A shader DEF wins over the draw's constant.
        let mut defined = with(Opcode::Add, &[t0, c(0)]);
        let mut def = defined.instructions[0].clone();
        def.opcode = Opcode::Def;
        def.destination.as_mut().unwrap().register = c(0);
        def.sources.clear();
        def.immediate = [1f32, 1., 0., 0.].map(f32::to_bits).to_vec();
        defined.instructions.insert(0, def);
        assert_eq!(proof(&defined).unwrap()[0], affine(1., 1.));
    }
    // spec: GFX-REC-4
    #[test]
    fn only_direct_coordinates_preserve_a_local_sampling_proof() {
        let shader = Shader::parse(&[
            0xffff0200, 0x03000042, 0x800f0000, 0xb0e40000, 0xa0e40800, 0x02000001, 0x800f0800,
            0x80e40000, 0xffff,
        ])
        .unwrap();
        assert_eq!(coordinates(&shader, None, &|_| [0.; 4]).unwrap().len(), 1);
        let mut moved = shader.clone();
        let mut mov = shader.instructions[1].clone();
        mov.destination.as_mut().unwrap().register = Register {
            kind: RegisterKind::Temp,
            index: 1,
        };
        mov.sources[0] = shader.instructions[0].sources[0].clone();
        moved.instructions.insert(0, mov);
        moved.instructions[1].sources[0].register = Register {
            kind: RegisterKind::Temp,
            index: 1,
        };
        assert_eq!(
            coordinates(&moved, None, &|_| [0.; 4]),
            coordinates(&shader, None, &|_| [0.; 4])
        );
        let mut dependent = shader.clone();
        let mut next = dependent.instructions[0].clone();
        next.sources[0].register = Register {
            kind: RegisterKind::Temp,
            index: 0,
        };
        dependent.instructions.insert(1, next);
        assert!(coordinates(&dependent, None, &|_| [0.; 4]).is_none());
        for opcode in [Opcode::Dsx, Opcode::Dsy, Opcode::Texldd, Opcode::If] {
            let mut nonlocal = shader.clone();
            nonlocal.instructions[1].opcode = opcode;
            assert!(coordinates(&nonlocal, None, &|_| [0.; 4]).is_none());
        }
        let mut centroid = shader.clone();
        centroid.instructions[0]
            .destination
            .as_mut()
            .unwrap()
            .centroid = true;
        assert!(coordinates(&centroid, None, &|_| [0.; 4]).is_none());
        for controls in [1, 2] {
            let mut projected = shader.clone();
            projected.instructions[0].controls = controls;
            assert!(coordinates(&projected, None, &|_| [0.; 4]).is_none());
        }
    }
    // spec: GFX-REC-4
    #[test]
    fn clamped_edges_reach_every_pixel_beyond_the_source() {
        // Four texels magnified 32 times and shifted left: the leftmost
        // destination pixels read the clamped edge texel.
        let m = Mapping {
            scale: [1. / 32., 1. / 32.],
            offset: [-0.75, -0.75],
            radius: 0.5,
            repeat: [false; 2],
            source: Rect {
                x: 0,
                y: 0,
                w: 4,
                h: 3,
            },
        };
        let bounds = Rect {
            x: 0,
            y: 0,
            w: 128,
            h: 96,
        };
        let edge = Rect {
            x: 0,
            y: 1,
            w: 1,
            h: 1,
        };
        assert_eq!(m.map(edge, bounds).x, 0);
        let right = Rect { x: 3, ..edge };
        let r = m.map(right, bounds);
        assert_eq!(r.x + r.w, 128);
        let corner = Rect {
            x: 0,
            y: 0,
            w: 8,
            h: 8,
        };
        assert_eq!(
            m.unmap(corner),
            Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1
            }
        );
    }

    // spec: GFX-REC-4
    #[test]
    fn first_vertices_refute_only_what_no_vertex_can_repair() {
        let coordinates = [Coordinate::varying(2, 0), Coordinate::varying(2, 1)];
        // A strip along x whose texels follow its pixels, bent by `error`
        // texels at every other vertex.
        let strip = |count: usize, error: f64| -> Vec<Vertex> {
            (0..count)
                .map(|n| {
                    let at = [n as f64 * 7., (n % 2) as f64 * 9.];
                    let bent = if n % 2 == 0 { error } else { -error };
                    let mut varyings = [[0.; 4]; 10];
                    varyings[2][0] = ((at[0] * 0.5 + 3. + bent) / 256.) as f32;
                    varyings[2][1] = ((at[1] * 2. + 1.) / 128.) as f32;
                    Vertex {
                        position: at,
                        varyings,
                    }
                })
                .collect()
        };
        let refuted = |v: &[Vertex]| refuted(v, coordinates, [256, 128]);
        // Every error the proof accepts passes, however few vertices show it.
        for count in 1..=16 {
            assert!(!refuted(&strip(count, 0.)));
            assert!(!refuted(&strip(count, FIT)));
        }
        assert!(refuted(&strip(16, 3. * FIT)));
        // One column of a grid says nothing about its other axis yet.
        let column: Vec<_> = strip(16, 0.)
            .into_iter()
            .map(|v| Vertex {
                position: [5., v.position[1]],
                ..v
            })
            .collect();
        assert!(!refuted(&column));
    }

    // spec: GFX-REC-4 GFX-REC-5
    #[test]
    fn linear_repeat_reaches_the_opposite_edge() {
        let m = Mapping {
            scale: [1.; 2],
            offset: [-0.25, 0.],
            radius: 0.5,
            repeat: [true, false],
            source: Rect {
                x: 0,
                y: 0,
                w: 8,
                h: 8,
            },
        };
        let bounds = Rect { w: 6, ..m.source };
        let edge = Rect {
            x: 7,
            y: 2,
            w: 1,
            h: 1,
        };
        let changed = m.map(edge, bounds);
        assert_eq!((changed.x, changed.w), (0, 1));
        let read = m.unmap(changed);
        assert_eq!((read.x, read.w), (0, 8));
        let middle = m.map(Rect { x: 2, ..edge }, bounds);
        assert_eq!((middle.x, middle.w), (1, 3));
    }
}
