//! Shaders enter as naga IR. Backends lower IR to SPIR-V or MSL.
//!
//! - Guest shaders: the D3D9 translator emits WGSL today and keeps doing so;
//!   [`Source::Wgsl`] parses it. A D3D10/11 front end produces a
//!   [`naga::Module`] directly, or SPIR-V that naga's SPIR-V front end reads
//!   into one before it reaches this crate.
//! - Host shaders (fixed function, ingest, composition, upscalers) are WGSL,
//!   precompiled at build time through `precompile` into both outputs. Only the target format is loaded as
//!   [`Source::Precompiled`], so a launch never pays for their translation.

#[cfg(feature = "backend")]
use crate::Result;

#[cfg(all(feature = "backend", any(not(target_vendor = "apple"), test)))]
pub(crate) mod blend;
#[cfg(any(feature = "backend", feature = "precompile"))]
pub(crate) mod compile;
#[cfg(any(feature = "precompile", all(test, feature = "backend")))]
pub use compile::{PrecompileOptions, Precompiled, precompile, precompile_with};

#[non_exhaustive]
pub enum Source<'a> {
    Wgsl(&'a str),
    Ir(Box<naga::Module>),
    /// IR with stage-local registers compacted by the caller. The backend may
    /// remap their native indices and use indirect resource tables. Set the
    /// pipeline before binding its registers, and record one draw per render
    /// pass so a packed window can copy its inputs before rendering begins.
    /// Give read-only storage buffers copy-source usage for this path.
    CompactIr(Box<naga::Module>),
    /// Build-time output: SPIR-V words for Vulkan, MSL source or a Metal
    /// library for Metal, declaring the argument indices
    /// [`crate::pipeline::Binding`] lists. Only the current backend's half is
    /// read. The reserved converted-video pair (group 4) is already combined
    /// in SPIR-V; backend lowering retargets it to the pool's descriptor set.
    Precompiled {
        spirv: &'a [u32],
        metal: &'a [u8],
        /// Metal loads exactly the entry points in `Precompiled::entries`.
        entries: &'a [PrecompiledEntry<'a>],
    },
}

/// One entry point of [`Source::Precompiled`], with what Metal libraries do
/// not record.
#[derive(Clone, Copy, Debug)]
pub struct PrecompiledEntry<'a> {
    /// The WGSL name pipelines ask for.
    pub name: &'a str,
    /// The Metal function; naga renames reserved words such as `main`.
    pub function: &'a str,
    /// `[1; 3]` outside compute.
    pub workgroup: [u32; 3],
    /// Bytes of each threadgroup argument, in declaration order.
    pub threadgroup: &'a [u32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Stage {
    Vertex,
    Fragment,
    Compute,
}

pub struct ShaderDesc<'a> {
    pub source: Source<'a>,
    /// Content hash used by pipeline and disk caches (GFX-CACHE-8). The caller
    /// supplies it so equal sources hash once.
    pub identity: u64,
    pub label: &'static str,
}

/// A validated module, ready for pipelines on this device. Clone shares it.
#[cfg(feature = "backend")]
#[derive(Clone)]
pub struct Shader {
    /// [`ShaderDesc::identity`].
    pub(crate) identity: u64,
    pub(crate) inner: crate::imp::Shader,
}

#[cfg(feature = "backend")]
impl Shader {
    pub fn entry(&self, name: &str, stage: Stage) -> Result<Entry> {
        self.inner.entry(name, stage)
    }
}

#[cfg(feature = "backend")]
#[derive(Clone)]
pub struct Entry {
    pub shader: Shader,
    pub index: u32,
    pub stage: Stage,
}
