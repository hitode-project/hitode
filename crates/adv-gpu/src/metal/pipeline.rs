use super::*;
use objc2_foundation::NSURL;
use std::hash::{Hash, Hasher};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct EntryKey(u64, u32, Stage);
fn entry_key(entry: &Entry) -> EntryKey {
    EntryKey(entry.shader.identity, entry.index, entry.stage)
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ColorKey {
    format: MTLPixelFormat,
    blend: Option<(BlendComponent, BlendComponent)>,
    write_mask: u8,
}
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct RenderKey {
    vertex: EntryKey,
    fragment: Option<EntryKey>,
    colors: Vec<ColorKey>,
    color_slots: u8,
    depth: MTLPixelFormat,
    stencil: MTLPixelFormat,
    samples: u32,
    alpha_to_coverage: bool,
}
impl RenderKey {
    fn new(desc: &RenderPipelineDesc, color_slots: u8) -> Self {
        let depth = desc
            .depth_stencil
            .and_then(|d| caps::pixel_format(d.format))
            .unwrap_or(MTLPixelFormat::Invalid);
        Self {
            vertex: entry_key(&desc.vertex),
            fragment: desc.fragment.as_ref().map(entry_key),
            colors: desc
                .colors
                .iter()
                .map(|c| ColorKey {
                    format: caps::pixel_format(c.format).unwrap_or(MTLPixelFormat::Invalid),
                    blend: c.blend,
                    write_mask: c.write_mask,
                })
                .collect(),
            color_slots,
            depth,
            stencil: if depth == MTLPixelFormat::Depth32Float_Stencil8 {
                depth
            } else {
                MTLPixelFormat::Invalid
            },
            samples: desc.samples,
            alpha_to_coverage: desc.alpha_to_coverage,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct DepthKey {
    compare: Compare,
    write: bool,
    stencil: Option<(StencilFace, StencilFace)>,
    read_mask: u8,
    write_mask: u8,
}
impl DepthKey {
    fn new(desc: Option<DepthStencil>) -> Self {
        desc.map_or(
            Self {
                compare: Compare::Always,
                write: false,
                stencil: None,
                read_mask: 0,
                write_mask: 0,
            },
            |d| Self {
                compare: d.depth_compare,
                write: d.depth_write,
                stencil: d.stencil,
                read_mask: if d.stencil.is_some() {
                    d.stencil_read_mask
                } else {
                    0
                },
                write_mask: if d.stencil.is_some() {
                    d.stencil_write_mask
                } else {
                    0
                },
            },
        )
    }
}
pub(super) struct RenderState {
    pub raw: Object<dyn MTLRenderPipelineState>,
    device: Weak<DeviceState>,
    key: RenderKey,
}
impl Drop for RenderState {
    fn drop(&mut self) {
        if let Some(device) = self.device.upgrade() {
            let mut pipelines = device.pipelines.lock().unwrap();
            if let std::collections::hash_map::Entry::Occupied(entry) =
                pipelines.render.entry(self.key.clone())
                && entry.get().strong_count() == 0
            {
                entry.remove();
            }
        }
    }
}
pub(super) struct ComputeState {
    pub raw: Object<dyn MTLComputePipelineState>,
    device: Weak<DeviceState>,
    key: EntryKey,
}
impl Drop for ComputeState {
    fn drop(&mut self) {
        if let Some(device) = self.device.upgrade() {
            let mut pipelines = device.pipelines.lock().unwrap();
            if let std::collections::hash_map::Entry::Occupied(entry) =
                pipelines.compute.entry(self.key)
                && entry.get().strong_count() == 0
            {
                entry.remove();
            }
        }
    }
}
#[derive(Default)]
pub(super) struct Pipelines {
    pub(super) render: HashMap<RenderKey, Weak<RenderState>>,
    depth: HashMap<DepthKey, Object<dyn MTLDepthStencilState>>,
    pub(super) compute: HashMap<EntryKey, Weak<ComputeState>>,
}
#[derive(Clone)]
pub(crate) struct RenderPipeline(pub(super) Arc<RenderData>);
pub(super) struct RenderData {
    pub state: Arc<RenderState>,
    pub depth: Object<dyn MTLDepthStencilState>,
    pub raster: Raster,
    pub topology: MTLPrimitiveType,
    /// Vertex, then fragment.
    pub used: [shader::Used; 2],
    pub remap: [Option<Arc<shader::Remapped>>; 2],
    pub sizes: [Option<Box<[Option<u8>]>>; 2],
}
/// Encoder raster state a pipeline implies; passes emit only what changes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Raster {
    pub cull: MTLCullMode,
    pub winding: MTLWinding,
    pub fill: MTLTriangleFillMode,
    pub clip: MTLDepthClipMode,
    pub depth_bias: bool,
}
impl Raster {
    /// A new render encoder's state.
    pub const DEFAULT: Self = Self {
        cull: MTLCullMode::None,
        winding: MTLWinding::Clockwise,
        fill: MTLTriangleFillMode::Fill,
        clip: MTLDepthClipMode::Clip,
        depth_bias: false,
    };
    fn new(p: Primitive, depth_bias: bool) -> Self {
        Self {
            cull: match p.cull {
                Cull::None => MTLCullMode::None,
                Cull::Front => MTLCullMode::Front,
                Cull::Back => MTLCullMode::Back,
            },
            winding: if p.front_ccw {
                MTLWinding::CounterClockwise
            } else {
                MTLWinding::Clockwise
            },
            fill: if p.wireframe {
                MTLTriangleFillMode::Lines
            } else {
                MTLTriangleFillMode::Fill
            },
            clip: if p.unclipped_depth {
                MTLDepthClipMode::Clamp
            } else {
                MTLDepthClipMode::Clip
            },
            depth_bias,
        }
    }
}
#[derive(Clone)]
pub(crate) struct ComputePipeline(pub(super) Arc<ComputeData>);
pub(super) struct ComputeData {
    pub state: Arc<ComputeState>,
    pub workgroup: MTLSize,
    pub threadgroup: Box<[u32]>,
    pub used: shader::Used,
    pub remap: Option<Arc<shader::Remapped>>,
    pub sizes: Option<Box<[Option<u8>]>>,
}

impl Device {
    pub(crate) fn pipeline_identity(&self, desc: &RenderPipelineDesc, slots: u8) -> u64 {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        RenderKey::new(desc, slots).hash(&mut hash);
        hash.finish()
    }
    pub(crate) fn create_render_pipeline(
        &self,
        desc: &RenderPipelineDesc,
        slots: u8,
        _cache: Option<&crate::pipeline::PipelineCache>,
    ) -> Result<crate::RenderPipeline> {
        self.check()?;
        objc2::rc::autoreleasepool(|_| {
            let vertex = desc.vertex.shader.inner.function(&desc.vertex)?;
            let fragment = desc
                .fragment
                .as_ref()
                .map(|e| e.shader.inner.function(e))
                .transpose()?;
            if vertex.stage != Stage::Vertex || fragment.is_some_and(|f| f.stage != Stage::Fragment)
            {
                return Err(Error::Compile("render pipeline: wrong shader stage".into()));
            }
            let used = [
                self.used(&desc.bindings, Stages::VERTEX, vertex)?,
                fragment.map_or(Ok(shader::Used::default()), |f| {
                    self.used(&desc.bindings, Stages::FRAGMENT, f)
                })?,
            ];
            let key = RenderKey::new(desc, slots);
            let depth_key = DepthKey::new(desc.depth_stencil);
            let (cached_state, cached_depth) = {
                let pipelines = self.0.pipelines.lock().unwrap();
                (
                    pipelines.render.get(&key).and_then(Weak::upgrade),
                    pipelines.depth.get(&depth_key).cloned(),
                )
            };
            let descriptor = cached_state.is_none().then(|| {
                let d = MTLRenderPipelineDescriptor::new();
                d.setLabel(Some(&NSString::from_str(desc.label)));
                d.setVertexFunction(Some(&vertex.raw));
                d.setFragmentFunction(
                    fragment
                        .map(|f| {
                            if key.depth == MTLPixelFormat::Invalid {
                                f.depthless.as_ref().unwrap_or(&f.raw)
                            } else {
                                &f.raw
                            }
                        })
                        .map(|f| &**f),
                );
                d.setRasterSampleCount(key.samples as usize);
                d.setAlphaToCoverageEnabled(key.alpha_to_coverage);
                d.setDepthAttachmentPixelFormat(key.depth);
                d.setStencilAttachmentPixelFormat(key.stencil);
                for (i, c) in color_slots(slots).zip(&key.colors) {
                    let color = unsafe { d.colorAttachments().objectAtIndexedSubscript(i) };
                    color.setPixelFormat(c.format);
                    let mask = c.write_mask;
                    color.setWriteMask(MTLColorWriteMask(
                        ((mask & 1) << 3 | (mask & 2) << 1 | (mask & 4) >> 1 | (mask & 8) >> 3)
                            as usize,
                    ));
                    if let Some((rgb, alpha)) = c.blend {
                        color.setBlendingEnabled(true);
                        color.setSourceRGBBlendFactor(factor(rgb.src));
                        color.setDestinationRGBBlendFactor(factor(rgb.dst));
                        color.setRgbBlendOperation(operation(rgb.op));
                        color.setSourceAlphaBlendFactor(factor(alpha.src));
                        color.setDestinationAlphaBlendFactor(factor(alpha.dst));
                        color.setAlphaBlendOperation(operation(alpha.op));
                    }
                }
                d
            });
            let state = match cached_state {
                Some(state) => state,
                None => {
                    let d = descriptor.as_ref().unwrap();
                    let raw = self
                        .0
                        .raw
                        .newRenderPipelineStateWithDescriptor_error(d)
                        .map_err(|e| shader::compile_error("render pipeline", e))?;
                    let mut pipelines = self.0.pipelines.lock().unwrap();
                    if let Some(existing) = pipelines.render.get(&key).and_then(Weak::upgrade) {
                        drop(pipelines);
                        drop(raw);
                        existing
                    } else {
                        let state = Arc::new(RenderState {
                            raw,
                            device: Arc::downgrade(&self.0),
                            key: key.clone(),
                        });
                        pipelines.render.insert(key, Arc::downgrade(&state));
                        state
                    }
                }
            };
            let depth = match cached_depth {
                Some(raw) => raw,
                None => {
                    let d = MTLDepthStencilDescriptor::new();
                    d.setDepthCompareFunction(resource::compare(depth_key.compare));
                    d.setDepthWriteEnabled(depth_key.write);
                    if let Some((front, back)) = depth_key.stencil {
                        for (front_face, face) in [(true, front), (false, back)] {
                            let s = MTLStencilDescriptor::new();
                            s.setStencilCompareFunction(resource::compare(face.compare));
                            s.setStencilFailureOperation(stencil_op(face.fail));
                            s.setDepthFailureOperation(stencil_op(face.depth_fail));
                            s.setDepthStencilPassOperation(stencil_op(face.pass));
                            s.setReadMask(u32::from(depth_key.read_mask));
                            s.setWriteMask(u32::from(depth_key.write_mask));
                            if front_face {
                                d.setFrontFaceStencil(Some(&s));
                            } else {
                                d.setBackFaceStencil(Some(&s));
                            }
                        }
                    }
                    let raw = self
                        .0
                        .raw
                        .newDepthStencilStateWithDescriptor(&d)
                        .ok_or(Error::OutOfMemory(None))?;
                    let mut pipelines = self.0.pipelines.lock().unwrap();
                    pipelines.depth.entry(depth_key).or_insert(raw).clone()
                }
            };
            Ok(crate::RenderPipeline {
                inner: RenderPipeline(Arc::new(RenderData {
                    state,
                    depth,
                    raster: Raster::new(
                        desc.primitive,
                        desc.depth_stencil.is_some_and(|d| d.depth_bias),
                    ),
                    topology: match desc.primitive.topology {
                        Topology::Points => MTLPrimitiveType::Point,
                        Topology::Lines => MTLPrimitiveType::Line,
                        Topology::LineStrip => MTLPrimitiveType::LineStrip,
                        Topology::Triangles => MTLPrimitiveType::Triangle,
                        Topology::TriangleStrip => MTLPrimitiveType::TriangleStrip,
                    },
                    used,
                    remap: [vertex.remap.clone(), fragment.and_then(|f| f.remap.clone())],
                    sizes: [vertex.sizes.clone(), fragment.and_then(|f| f.sizes.clone())],
                })),
            })
        })
    }
    pub(crate) fn create_compute_pipeline(
        &self,
        desc: &ComputePipelineDesc,
        _cache: Option<&crate::pipeline::PipelineCache>,
    ) -> Result<crate::ComputePipeline> {
        self.check()?;
        objc2::rc::autoreleasepool(|_| {
            let entry = desc.entry.shader.inner.function(&desc.entry)?;
            if entry.stage != Stage::Compute {
                return Err(Error::Compile(
                    "compute pipeline: wrong shader stage".into(),
                ));
            }
            let used = self.used(&desc.bindings, Stages::COMPUTE, entry)?;
            let key = entry_key(&desc.entry);
            let cached = self
                .0
                .pipelines
                .lock()
                .unwrap()
                .compute
                .get(&key)
                .and_then(Weak::upgrade);
            let descriptor = cached.is_none().then(|| {
                let d = MTLComputePipelineDescriptor::new();
                d.setLabel(Some(&NSString::from_str(desc.label)));
                d.setComputeFunction(Some(&entry.raw));
                d
            });
            let state = match cached {
                Some(state) => state,
                None => {
                    let d = descriptor.as_ref().unwrap();
                    let raw = self
                        .0
                        .raw
                        .newComputePipelineStateWithDescriptor_options_reflection_error(
                            d,
                            MTLPipelineOption::empty(),
                            None,
                        )
                        .map_err(|e| shader::compile_error("compute pipeline", e))?;
                    let mut pipelines = self.0.pipelines.lock().unwrap();
                    if let Some(existing) = pipelines.compute.get(&key).and_then(Weak::upgrade) {
                        drop(pipelines);
                        drop(raw);
                        existing
                    } else {
                        let state = Arc::new(ComputeState {
                            raw,
                            device: Arc::downgrade(&self.0),
                            key,
                        });
                        pipelines.compute.insert(key, Arc::downgrade(&state));
                        state
                    }
                }
            };
            let [width, height, depth] = entry.workgroup.map(|n| n as usize);
            Ok(crate::ComputePipeline {
                inner: ComputePipeline(Arc::new(ComputeData {
                    state,
                    workgroup: MTLSize {
                        width,
                        height,
                        depth,
                    },
                    threadgroup: entry.threadgroup.clone(),
                    used,
                    remap: entry.remap.clone(),
                    sizes: entry.sizes.clone(),
                })),
            })
        })
    }
    /// Native indices one stage reads; each must be declared in `bindings`.
    fn used(
        &self,
        bindings: &[Binding],
        stage: Stages,
        function: &shader::Function,
    ) -> Result<shader::Used> {
        if let Some(remap) = &function.remap {
            for register in remap.layout.registers.keys() {
                if !bindings.iter().any(|b| {
                    let (group, buffer) = shader::binding_group(b.kind);
                    b.stages.contains(stage)
                        && (group, buffer) == (register.group, register.buffer)
                        && crate::shader::compile::stage_slot(stage, group, b.slot) == register.slot
                }) {
                    return Err(Error::Invalid(format!(
                        "{stage:?} reads a binding the pipeline does not declare"
                    )));
                }
            }
            return Ok(function.used.unwrap());
        }
        let mut declared = shader::Used::default();
        for b in bindings.iter().filter(|b| b.stages.contains(stage)) {
            let (group, buffer) = shader::binding_group(b.kind);
            declared.add(
                group,
                crate::shader::compile::stage_slot(stage, group, b.slot),
                buffer,
                self.caps().limits.max_sampled_images,
            )?;
        }
        let used = function.used.unwrap_or(declared);
        used.check_samplers()?;
        if !declared.contains(used) {
            return Err(Error::Invalid(format!(
                "{stage:?} reads a binding the pipeline does not declare"
            )));
        }
        Ok(used)
    }
}

fn stencil_op(value: StencilOp) -> MTLStencilOperation {
    match value {
        StencilOp::Keep => MTLStencilOperation::Keep,
        StencilOp::Zero => MTLStencilOperation::Zero,
        StencilOp::Replace => MTLStencilOperation::Replace,
        StencilOp::IncrementClamp => MTLStencilOperation::IncrementClamp,
        StencilOp::DecrementClamp => MTLStencilOperation::DecrementClamp,
        StencilOp::Invert => MTLStencilOperation::Invert,
        StencilOp::IncrementWrap => MTLStencilOperation::IncrementWrap,
        StencilOp::DecrementWrap => MTLStencilOperation::DecrementWrap,
    }
}
fn factor(value: Factor) -> MTLBlendFactor {
    match value {
        Factor::Zero => MTLBlendFactor::Zero,
        Factor::One => MTLBlendFactor::One,
        Factor::Src => MTLBlendFactor::SourceColor,
        Factor::OneMinusSrc => MTLBlendFactor::OneMinusSourceColor,
        Factor::SrcAlpha => MTLBlendFactor::SourceAlpha,
        Factor::OneMinusSrcAlpha => MTLBlendFactor::OneMinusSourceAlpha,
        Factor::Dst => MTLBlendFactor::DestinationColor,
        Factor::OneMinusDst => MTLBlendFactor::OneMinusDestinationColor,
        Factor::DstAlpha => MTLBlendFactor::DestinationAlpha,
        Factor::OneMinusDstAlpha => MTLBlendFactor::OneMinusDestinationAlpha,
        Factor::SrcAlphaSaturated => MTLBlendFactor::SourceAlphaSaturated,
        Factor::Constant => MTLBlendFactor::BlendColor,
        Factor::OneMinusConstant => MTLBlendFactor::OneMinusBlendColor,
        Factor::Src1 => MTLBlendFactor::Source1Color,
        Factor::OneMinusSrc1 => MTLBlendFactor::OneMinusSource1Color,
        Factor::Src1Alpha => MTLBlendFactor::Source1Alpha,
        Factor::OneMinusSrc1Alpha => MTLBlendFactor::OneMinusSource1Alpha,
    }
}
fn operation(value: BlendOp) -> MTLBlendOperation {
    match value {
        BlendOp::Add => MTLBlendOperation::Add,
        BlendOp::Subtract => MTLBlendOperation::Subtract,
        BlendOp::ReverseSubtract => MTLBlendOperation::ReverseSubtract,
        BlendOp::Min => MTLBlendOperation::Min,
        BlendOp::Max => MTLBlendOperation::Max,
    }
}

#[derive(Clone)]
pub(crate) struct PipelineCache;
impl PipelineCache {
    pub(crate) fn load(_data: &[u8]) -> crate::pipeline::PipelineCache {
        crate::pipeline::PipelineCache { inner: Self }
    }
    pub(crate) fn serialize(&self) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }
}
pub(super) fn io_error(e: std::io::Error) -> Error {
    Error::Compile(format!("Metal file I/O: {}", e.kind()))
}
// Metal accepts file URLs for libraries and archives. Each operation owns and
// removes its temporary file; no caller cache location is retained here.
pub(super) struct TemporaryFile(pub std::path::PathBuf);
impl TemporaryFile {
    pub fn new() -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "adv-gpu-metal-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(io_error)?;
        Ok(Self(path))
    }
    pub fn url(&self) -> Retained<NSURL> {
        NSURL::fileURLWithPath(&NSString::from_str(self.0.to_str().unwrap()))
    }
}
impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
