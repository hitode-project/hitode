//! What the device offers beyond the platform baseline (see the crate docs).
//! Optional features select faster paths or enable later front ends.

use crate::Format;

#[derive(Clone, Debug)]
pub struct Caps {
    pub features: Features,
    /// 32-bit shader arithmetic preserves infinities and NaNs.
    pub ieee_f32: bool,
    /// Modern mechanisms the backend uses natively on this device. Everything
    /// absent runs through its stand-in; callers see the same API and
    /// behavior either way. For reports and the flight recorder only.
    pub modern: Modern,
    pub limits: Limits,
    /// Tile size for conservative swap-buffer transfers. Unit dimensions
    /// keep native partial copies on devices that need no workaround.
    pub swap_copy_granularity: (u32, u32),
    /// Adapter name and driver version, for reports and the flight recorder.
    pub adapter: String,
    pub driver: String,
    /// Filled by the backend at open; read through [`Caps::format`].
    pub(crate) formats: Vec<(Format, FormatCaps, u32)>,
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct Features: u64 {
        /// Half precision arithmetic in shaders, outside buffer and stage
        /// interfaces: phones lack 16-bit storage access (validation layers
        /// catch such a shader in CI).
        const SHADER_F16 = 1 << 0;
        /// Subgroup (SIMD-group) operations and barriers.
        const SUBGROUP = 1 << 1;
        /// 8×8 half precision cooperative or SIMD-group matrices.
        const MATRIX_F16_8X8 = 1 << 2;
        /// Attachments that live only in tile memory (memoryless, lazily allocated).
        const TRANSIENT_ATTACHMENTS = 1 << 3;
        /// GPU timestamps at pass boundaries, for the cost model.
        const TIMESTAMPS = 1 << 5;
        /// Presentable buffers the system compositor can scan out
        /// (AHardwareBuffer or IOSurface).
        const PRESENTABLE_BUFFERS = 1 << 6;
        /// Occlusion queries with exact sample counts.
        const OCCLUSION_QUERIES = 1 << 7;
        /// Pipeline caches that persist across launches.
        const PIPELINE_CACHE = 1 << 8;
        /// BC1–BC7 sampling in hardware. Without it, front ends decode on upload.
        const BC_TEXTURES = 1 << 9;
        /// Indirect draws and dispatches.
        const INDIRECT = 1 << 10;
        /// Multisampled render targets and resolves.
        const MULTISAMPLE = 1 << 11;
        /// 8-bit integer dot products (CuNNy's quantized layers on Adreno,
        /// which has no cooperative matrices).
        const INT8_DOT_PRODUCT = 1 << 12;
        /// Hardware weighted texture sampling (`VK_QCOM_image_processing`).
        const WEIGHTED_SAMPLING = 1 << 13;
        /// Tile shaders and imageblocks (Metal) for passes that stay in tile memory.
        const TILE_SHADERS = 1 << 14;
        /// Sampling decoder output with an external YCbCr format.
        const YCBCR_SAMPLING = 1 << 15;
        const DUAL_SOURCE_BLEND = 1 << 16;
        const MULTIPLE_VIEWPORTS = 1 << 17;
        const DEPTH_CLAMP = 1 << 18;
        const STANDARD_SAMPLE_LOCATIONS = 1 << 19;
        /// R32 integer image atomics.
        const IMAGE_ATOMICS = 1 << 20;
        /// Native clipping primitive and fragment invocation queries.
        const PIPELINE_STATISTICS_QUERY = 1 << 21;
        const CLIP_DISTANCES = 1 << 22;
        const WIREFRAME = 1 << 23;
        /// Sample-frequency fragments read the entire primitive coverage at
        /// the pixel before applying the fragment shader's output mask.
        const FULL_SAMPLE_COVERAGE = 1 << 24;
        // Reserved for D3D10/11 front ends. No backend sets these yet; Metal has
        // no geometry stage, so a front end emulates it with compute plus
        // indirect draws instead of waiting for this bit.
        const GEOMETRY_SHADER = 1 << 32;
        const TESSELLATION = 1 << 33;
        const STREAM_OUTPUT = 1 << 34;
    }
}

bitflags::bitflags! {
    /// Modern Vulkan mechanisms, each chosen independently at [`crate::Device::open`]
    /// (see the crate docs for the stand-ins). A feature is used only when the
    /// driver reports it, the backend's quirk table does not mark that driver
    /// version as broken for it, and [`crate::queue::DeviceOptions::disable`]
    /// does not mask it. Metal reports none: its baseline needs no stand-ins.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Modern: u32 {
        const DYNAMIC_RENDERING = 1 << 0;
        const SYNCHRONIZATION2 = 1 << 1;
        const TIMELINE_SEMAPHORES = 1 << 2;
        /// Descriptor indexing: one bindless heap, indices in push constants.
        const BINDLESS = 1 << 3;
        /// The first stand-in for bindless; without it, cached descriptor sets.
        const PUSH_DESCRIPTORS = 1 << 4;
        /// Extended dynamic state 1 and 2.
        const EXTENDED_DYNAMIC_STATE = 1 << 5;
        const LOAD_STORE_OP_NONE = 1 << 6;
    }
}

impl Modern {
    /// What GPU tests mask: `ADV_GPU_TEST_DISABLE=all` masks everything, so
    /// one test binary covers both tiers, and flag names such as
    /// `BINDLESS | PUSH_DESCRIPTORS` mask a subset. Only tests and probes call it.
    #[doc(hidden)]
    pub fn from_test_env() -> Self {
        match std::env::var("ADV_GPU_TEST_DISABLE").as_deref() {
            Ok("all") => Self::all(),
            Ok(names) => bitflags::parser::from_str(names)
                .unwrap_or_else(|_| panic!("ADV_GPU_TEST_DISABLE: unknown flags {names:?}")),
            Err(_) => Self::empty(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_image_2d: u32,
    pub max_image_3d: u32,
    pub max_image_layers: u32,
    pub max_color_attachments: u32,
    pub max_color_bytes_per_sample: u32,
    pub max_fragment_input_components: u32,
    pub max_framebuffer_layers: u32,
    pub max_uniform_buffer_bytes: u32,
    pub max_viewports: u32,
    pub max_buffer_size: u64,
    /// Per stage, per binding kind. D3D11 needs 14 uniform buffers, 128 sampled
    /// images, 16 samplers and 8 (11.1: 64) storage bindings.
    pub max_uniform_buffers: u32,
    pub max_sampled_images: u32,
    pub max_samplers: u32,
    pub max_storage_bindings: u32,
    pub max_workgroup_storage: u32,
    pub max_workgroup_invocations: u32,
    pub uniform_offset_alignment: u32,
    pub storage_offset_alignment: u32,
    /// Bitmask of supported sample counts (bit n = 2^n samples).
    pub sample_counts: u32,
    /// Hardware tile or bin size in pixels, for aligning damage tiles
    /// (`VK_QCOM_tile_properties`, Apple's tile size, otherwise Vulkan's render
    /// area granularity, at least the architecture's largest tile on Mali);
    /// `(0, 0)` when unknown.
    pub tile: (u32, u32),
    /// Optimal render-pass `renderArea` granularity in pixels (Vulkan's
    /// `vkGetRenderAreaGranularity`, at least the architecture's largest tile
    /// on Mali); `(1, 1)` where partial render areas have no granularity
    /// constraint.
    pub render_area_granularity: (u32, u32),
    /// Push-constant bytes per draw (Vulkan); bindless indices live there.
    pub push_constant_bytes: u32,
    /// Maximum absolute `SamplerDesc::lod_bias` supported in hardware (`0.0`
    /// when hardware sampler LOD bias is unavailable).
    pub max_sampler_lod_bias: f32,
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct FormatCaps: u32 {
        const SAMPLED = 1 << 0;
        const FILTERED = 1 << 1;
        const COLOR = 1 << 2;
        const BLEND = 1 << 3;
        const DEPTH_STENCIL = 1 << 4;
        const STORAGE = 1 << 5;
        /// Typed loads from a storage image.
        const STORAGE_READ = 1 << 9;
        /// This block-compressed format can back a volume texture.
        const BC_VOLUME = 1 << 10;
        /// Atomic operations on this storage image format.
        const STORAGE_ATOMIC = 1 << 11;
        /// The compact fragment path can blend into this single-sample target
        /// with an ordered input attachment read.
        const ORDERED_BLEND = 1 << 12;
        const PRESENTABLE = 1 << 6;
        /// Presentable buffers of this format are losslessly compressed, so
        /// rendering into them costs what a private image costs.
        const PRESENTABLE_COMPRESSED = 1 << 8;
        /// The display controller can scan this format directly.
        const SCANOUT = 1 << 7;
    }
}

impl Caps {
    /// Capability snapshot from device limits and format reports, suitable
    /// for deriving front-end limits without opening a GPU device.
    pub fn from_reported_formats(
        limits: Limits,
        features: Features,
        formats: Vec<(Format, FormatCaps, u32)>,
    ) -> Self {
        Self {
            features,
            ieee_f32: false,
            modern: Modern::empty(),
            swap_copy_granularity: (1, 1),
            limits,
            adapter: String::new(),
            driver: String::new(),
            formats,
        }
    }

    pub fn format(&self, format: Format) -> FormatCaps {
        self.formats
            .iter()
            .find(|(f, ..)| *f == format)
            .map_or(FormatCaps::empty(), |&(_, caps, _)| caps)
    }

    /// Attachment sample counts as a bitmask. Zero when the format is not renderable.
    pub fn format_sample_counts(&self, format: Format) -> u32 {
        self.formats
            .iter()
            .find(|(f, ..)| *f == format)
            .map_or(0, |&(_, _, samples)| samples)
    }
}
