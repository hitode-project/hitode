//! Neutral GPU drawing and ownership of submitted resources. This module has
//! no guest addresses, Windows handles, COM layouts or D3D state identifiers.
//! Apple device requests, native draws, copies and compilation drain their
//! autoreleased temporaries on the calling thread.
use crate::surface::Rect;
pub use adv_gpu::pipeline::Topology as ModernTopology;
pub use adv_gpu::shader::Stage as ShaderStage;
pub use adv_gpu::{Caps, Features};

mod constant_snapshot;
pub use constant_snapshot::ConstantSnapshot;
pub mod compile;
mod depth;
mod index_bytes;
mod line;
pub use line::Inclusive;
pub const PACKED_WGSL: &str = include_str!("gpu/packed.wgsl");
pub use index_bytes::IndexBytes;

pub(crate) mod native;
mod programmable;

mod vertex_bytes;

pub use depth::{DepthFormat, Stencil, StencilFace, StencilOp};
#[cfg(feature = "test-support")]
pub use native::test_support;

pub use native::{
    BlitMapping, BlockTexture, BufferRange, BufferWindow, CapturedWindow, Depth, Dispatch,
    DispatchArguments, DrawArguments, Expand, ExpansionBinding, ExpansionDispatch, ExpansionDraw,
    ExpansionPrelude, ExpansionRegion, ExpansionWindow, Gpu, Image, ImageAlias, ImageId,
    ImageRegion, ModernColor, ModernDepth, ModernDraw, ModernShader, ModernTransfer, Predicate,
    QuerySlot, Readback, SlotBindings, Slots, Staged, StorageBinding, Target, TimestampDisjoint,
    TransferBuffer, UniformWindow, UploadShadow, decode_bc, decoded_bc_format,
};
pub use programmable::{
    Attribute, AttributeFormat, ConstantBlock, Program, ProgramTexture, ProgrammableDraw,
    VertexStream,
};

/// Validate guest-derived source before handing it to the device.
pub fn validate_program(program: &Program) -> Result<(), Error> {
    match &program.validation_error {
        Some(error) => Err(Error::Invalid(error.to_string())),
        None => Ok(()),
    }
}
pub(super) fn program_module(source: &str) -> Result<naga::Module, Error> {
    if source.len() > Program::MAX_SOURCE_LEN {
        return Err(Error::Invalid("program source exceeds limit".into()));
    }
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|e| Error::Invalid(e.emit_to_string(source)))?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|e| Error::Invalid(e.emit_to_string(source)))?;
    for (stage, name) in [
        (naga::ShaderStage::Vertex, "vertex_main"),
        (naga::ShaderStage::Fragment, "fragment_main"),
    ] {
        if !module
            .entry_points
            .iter()
            .any(|e| e.stage == stage && e.name == name)
        {
            return Err(Error::Invalid(format!("program has no {name}")));
        }
    }
    Ok(module)
}

pub use vertex_bytes::VertexBytes;
#[derive(Clone, Copy, Debug)]
pub enum GpuBackend {
    Automatic,
    Vulkan,
    Metal,
}

/// Guest texel layouts accepted by texture creation and raw staging.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexelFormat {
    Bgra8,
    Bgrx8,
    B5g6r5,
    Bgra4,
    A8,
}

impl TexelFormat {
    pub fn bytes(self) -> u32 {
        match self {
            Self::A8 => 1,
            Self::B5g6r5 | Self::Bgra4 => 2,
            Self::Bgra8 | Self::Bgrx8 => 4,
        }
    }
}

/// Whether sampled alpha is stored or implicitly one (RGBX color images).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlphaMode {
    #[default]
    Stored,
    Opaque,
}

/// Clip-space position, RGBA diffuse color and normalized texture coordinates.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    pub position: [f32; 4],
    pub color: [f32; 4],
    pub uv: [f32; 2],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Topology {
    Points,
    Lines,
    LineStrip,
    Triangles,
    TriangleStrip,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Cull {
    None,
    Clockwise,
    CounterClockwise,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Factor {
    Zero,
    One,
    SourceColor,
    OneMinusSourceColor,
    SourceAlpha,
    OneMinusSourceAlpha,
    DestinationColor,
    OneMinusDestinationColor,
    DestinationAlpha,
    OneMinusDestinationAlpha,
    SourceAlphaSaturated,
    Constant,
    OneMinusConstant,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum BlendOp {
    Add,
    Subtract,
    ReverseSubtract,
    Minimum,
    Maximum,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Blend {
    pub source: Factor,
    pub destination: Factor,
    pub operation: BlendOp,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Compare {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Filter {
    Nearest,
    Linear,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Address {
    Clamp,
    Repeat,
    Mirror,
    Border,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Sampler {
    pub min: Filter,
    pub mag: Filter,
    /// None clamps sampling to the most detailed permitted level.
    pub mip: Option<Filter>,
    pub first_level: u32,
    pub u: Address,
    pub v: Address,
    /// Border color, packed RGBA with red in the least significant byte.
    pub border_color: u32,
}
/// Shared portable border sampling source for composed shader modules.
pub const BORDER_WGSL: &str = include_str!("gpu/border.wgsl");
pub fn sampler_parameters(sampler: Sampler) -> [u32; 4] {
    let mode = |a| match a {
        Address::Repeat => 0,
        Address::Mirror => 1,
        Address::Clamp => 2,
        Address::Border => 3,
    };
    [
        u32::from(sampler.u == Address::Border)
            | (u32::from(sampler.v == Address::Border) << 1)
            | (mode(sampler.u) << 4)
            | (mode(sampler.v) << 6),
        sampler.border_color,
        sampler.first_level,
        u32::from(sampler.min == Filter::Linear)
            | (u32::from(sampler.mag == Filter::Linear) << 1)
            | (u32::from(sampler.mip == Some(Filter::Linear)) << 2)
            | (u32::from(sampler.mip.is_some()) << 3),
    ]
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TextureOp {
    Color,
    Texture,
    Multiply,
    Add,
    Subtract,
    /// D3DTOP_MODULATE2X: the product doubled, then saturated.
    Multiply2x,
    /// D3DTOP_MODULATE4X: the product quadrupled, then saturated.
    Multiply4x,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub minimum_depth: f32,
    pub maximum_depth: f32,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrawState {
    pub topology: Topology,
    /// Include the terminal pixel of aliased line segments. Other topologies ignore it.
    pub last_pixel: bool,
    pub cull: Cull,
    pub blend: Option<Blend>,
    /// None uses the color blend component for alpha too.
    pub alpha_blend: Option<Blend>,
    pub blend_constant: Option<u32>,
    pub depth: Option<Compare>,
    pub depth_write: bool,
    pub stencil: Option<Stencil>,
    pub stencil_reference: u32,
    pub viewport: Viewport,
    pub scissor: Option<Rect>,
    pub sampler: Sampler,
    pub texture_op: TextureOp,
    pub alpha_texture_op: TextureOp,
    /// RGBA write mask in bits 0..3.
    pub color_write: u8,
    pub alpha_test: Compare,
    pub alpha_reference: f32,
}
impl DrawState {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            topology: Topology::Triangles,
            last_pixel: true,
            cull: Cull::None,
            blend: None,
            alpha_blend: None,
            blend_constant: None,
            depth: None,
            depth_write: false,
            stencil: None,
            stencil_reference: 0,
            viewport: Viewport {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
                minimum_depth: 0.0,
                maximum_depth: 1.0,
            },
            scissor: None,
            sampler: Sampler {
                mip: None,
                first_level: 0,
                min: Filter::Nearest,
                mag: Filter::Nearest,
                u: Address::Clamp,
                v: Address::Clamp,
                border_color: 0,
            },
            texture_op: TextureOp::Color,
            alpha_texture_op: TextureOp::Color,
            color_write: 15,
            alpha_test: Compare::Always,
            alpha_reference: 0.0,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub passes: u64,
    pub color_loads: u64,
    pub depth_loads: u64,
    pub merged_clears: u64,
    pub submissions: u64,
    pub draws: u64,
    pub vertices: u64,
    pub readbacks: u64,
    pub image_copy_bytes: u64,
    pub native_frames: u64,
    pub native_frame_allocations: u64,
    pub vertex_buffer_allocations: u64,
    pub ring_bytes: u64,
    pub ring_busy: u64,
    pub buffer_writes: u64,
    pub last_flush_buffer_writes: u64,
    pub bind_group_creations: u64,
    pub pipeline_cache_hits: u64,
    /// Compiled pipelines subject to Metal sample-mask emulation limits.
    pub inexact_sample_mask_pipelines: u64,
    /// Metal multisample pipelines retaining native execution for dependent pixel UAV effects.
    pub per_sample_uav_pipelines: u64,
    /// Draws using a pipeline first compiled by a creation-time prediction.
    pub anticipated_pipeline_draws: u64,
    pub compile_waits: u64,
    pub compile_wait_ns: u64,
    pub prebuild_hits: u64,
    pub prebuild_misses: u64,
    pub persisted_pipelines: u64,
    pub discarded_pipelines: u64,
}

/// Guest command stream traffic, shared by the graphics facades of one GPU owner.
#[cfg(feature = "graphics-counters")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    pub submissions: u64,
    pub upload_bytes: u64,
    pub readback_bytes: u64,
    pub expanded_passes: u64,
    pub promoted_loads: u64,
    pub promoted_stores: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Unavailable(String),
    Invalid(String),
    Device(String),
    Busy,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(s) => write!(f, "GPU unavailable: {s}"),
            Self::Invalid(s) => write!(f, "invalid GPU request: {s}"),
            Self::Device(s) => f.write_str(s),
            Self::Busy => f.write_str("GPU command resource budget exhausted"),
        }
    }
}
impl std::error::Error for Error {}
