//! Guest-independent programmable drawing. Vertex storage is uploaded unchanged;
//! the GPU vertex fetcher and a small unpack expression produce shader inputs.
use super::{ConstantSnapshot, Image, Sampler, VertexBytes};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AttributeFormat {
    Float1,
    Float2,
    Float3,
    Float4,
    Bgra8Unorm,
    Uint8x4,
    Sint16x2,
    Sint16x4,
    Unorm8x4,
    Snorm16x2,
    Snorm16x4,
    Unorm16x2,
    Unorm16x4,
    Uint10x3,
    Snorm10x3,
    Float16x2,
    Float16x4,
}
impl AttributeFormat {
    pub fn size(self) -> u32 {
        match self {
            Self::Float1
            | Self::Bgra8Unorm
            | Self::Uint8x4
            | Self::Sint16x2
            | Self::Unorm8x4
            | Self::Snorm16x2
            | Self::Unorm16x2
            | Self::Uint10x3
            | Self::Snorm10x3
            | Self::Float16x2 => 4,
            Self::Float2 | Self::Sint16x4 | Self::Snorm16x4 | Self::Unorm16x4 | Self::Float16x4 => {
                8
            }
            Self::Float3 => 12,
            Self::Float4 => 16,
        }
    }

    pub fn wgsl_type(self) -> &'static str {
        match self {
            Self::Float1 => "f32",
            Self::Float2 | Self::Snorm16x2 | Self::Unorm16x2 | Self::Float16x2 => "vec2<f32>",
            Self::Float3 => "vec3<f32>",
            Self::Uint8x4 => "vec4<u32>",
            Self::Sint16x2 => "vec2<i32>",
            Self::Sint16x4 => "vec4<i32>",
            Self::Uint10x3 | Self::Snorm10x3 => "u32",
            _ => "vec4<f32>",
        }
    }
    pub fn unpack(self, value: &str) -> String {
        match self {
            Self::Float1 => format!("vec4<f32>({value},0.0,0.0,1.0)"),
            Self::Float2 | Self::Snorm16x2 | Self::Unorm16x2 | Self::Float16x2 => {
                format!("vec4<f32>({value},0.0,1.0)")
            }
            Self::Float3 => format!("vec4<f32>({value},1.0)"),
            Self::Bgra8Unorm => format!("{value}.bgra"),
            Self::Sint16x2 => format!("vec4<f32>(vec2<f32>({value}),0.0,1.0)"),
            Self::Sint16x4 | Self::Uint8x4 => format!("vec4<f32>({value})"),
            Self::Uint10x3 => format!(
                "vec4<f32>(vec3<f32>(vec3<u32>({value}&1023u,({value}>>10u)&1023u,({value}>>20u)&1023u)),1.0)"
            ),
            Self::Snorm10x3 => format!(
                "vec4<f32>(max(vec3<f32>(vec3<i32>(bitcast<i32>({value}<<22u)>>22,bitcast<i32>({value}<<12u)>>22,bitcast<i32>({value}<<2u)>>22))/511.0,vec3<f32>(-1.0)),1.0)"
            ),
            _ => value.to_owned(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Attribute {
    pub location: u32,
    pub offset: u32,
    pub format: AttributeFormat,
}
#[derive(Clone)]
pub struct VertexStream {
    pub instance: bool,
    pub bytes: VertexBytes,
    pub stride: u32,
    pub attributes: Vec<Attribute>,
}
/// Four-vector packing keeps bool/int constants portable to uniform-buffer GL.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ConstantBlock {
    pub floats: [[f32; 4]; 256],
    pub integers: [[i32; 4]; 16],
    pub booleans: [[i32; 4]; 16],
    pub bump_matrix: [[f32; 4]; 8],
    pub bump_luminance: [[f32; 4]; 8],
}
impl Default for ConstantBlock {
    fn default() -> Self {
        bytemuck::Zeroable::zeroed()
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Program {
    pub(super) id: u64,
    pub(super) writes_depth: bool,
    /// Bitmask of fragment `@location(n)` color outputs declared by `fragment_main`.
    pub color_outputs: u8,
    /// Complete WGSL with vertex_main and fragment_main entry points.
    pub(super) source: Arc<str>,
    pub(super) validation_error: Option<Arc<str>>,
    /// (binding ordinal, vertex visibility); each image uses two group-1 slots.
    pub textures: Vec<bool>,
    /// External register usage; hand-authored programs default to complete blocks.
    pub constants: [crate::constants::ConstantUsage; 2],
}
#[derive(Clone)]
pub struct ProgramTexture {
    pub image: Option<Image>,
    pub sampler: Sampler,
}
#[derive(Clone)]
pub struct ProgrammableDraw {
    pub instance_count: u32,
    pub program: Program,
    pub streams: Vec<VertexStream>,
    pub indices: Option<super::IndexBytes>,
    pub vertex_count: u32,
    pub vertex_constants: ConstantSnapshot,
    pub pixel_constants: ConstantSnapshot,
    pub textures: Vec<ProgramTexture>,
    /// Viewport, fixed texture/alpha operations and alpha test, then reserved.
    pub parameters: [[u32; 4]; 40],
}

fn fragment_color_outputs(module: &naga::Module) -> u8 {
    let Some(entry) = module
        .entry_points
        .iter()
        .find(|entry| entry.stage == naga::ShaderStage::Fragment && entry.name == "fragment_main")
    else {
        return 1;
    };
    let Some(result) = &entry.function.result else {
        return 0;
    };
    let mut mask = 0u8;
    match &result.binding {
        Some(naga::Binding::Location { location, .. }) if *location < 8 => {
            mask |= 1 << *location;
        }
        None => {
            if let naga::TypeInner::Struct { members, .. } = &module.types[result.ty].inner {
                for member in members {
                    if let Some(naga::Binding::Location { location, .. }) = &member.binding
                        && *location < 8
                    {
                        mask |= 1 << *location;
                    }
                }
            }
        }
        _ => {}
    }
    mask
}

impl Program {
    pub(super) const MAX_SOURCE_LEN: usize = 4 * 1024 * 1024;
    pub fn source(&self) -> &str {
        &self.source
    }
    pub fn new(source: Arc<str>, textures: Vec<bool>) -> Self {
        static NEXT_PROGRAM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        // Conservative: a false match only keeps a bound depth attachment.
        let writes_depth = source.contains("frag_depth");
        let (color_outputs, validation_error) = match super::program_module(&source) {
            Ok(module) => (fragment_color_outputs(&module), None),
            Err(error) => (1, Some(Arc::from(error.to_string()))),
        };
        Self {
            writes_depth,
            color_outputs,
            id: NEXT_PROGRAM.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            source,
            validation_error,
            textures,
            constants: [crate::constants::ConstantUsage::ALL; 2],
        }
    }
}

impl ProgrammableDraw {
    pub fn constant_ranges(&self) -> impl Iterator<Item = (usize, &[u8])> + Clone {
        [&self.vertex_constants, &self.pixel_constants]
            .into_iter()
            .enumerate()
            .flat_map(|(stage, block)| {
                block
                    .ranges(self.program.constants[stage])
                    .map(move |(offset, bytes)| {
                        (stage * std::mem::size_of::<ConstantBlock>() + offset, bytes)
                    })
            })
            .chain(std::iter::once((
                2 * std::mem::size_of::<ConstantBlock>(),
                bytemuck::bytes_of(&self.parameters),
            )))
    }
}
