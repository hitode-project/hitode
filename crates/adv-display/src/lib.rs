//! Presentation planning, stage encoding, pool bookkeeping and compositor ownership.
//!
//! [`plan::plan`] consumes serializable geometry, damage, capabilities and pool
//! state. Executors run its stages and call [`plan::PoolState::after_present`]
//! only after submitting the complete frame. [`stages`] records GPU commands;
//! the owner thread submits them.
//! [`compositor`] attaches presentable images to the system compositor and
//! reports their release; the executor owns them throughout. [`recorder`] stores and replays planner data.

/// One display shader in the format consumed by the target GPU backend.
#[derive(Clone, Copy)]
struct Compiled {
    identity: u64,
    #[cfg(not(target_vendor = "apple"))]
    spirv: &'static [u32],
    #[cfg(target_vendor = "apple")]
    metal: &'static [u8],
    #[cfg(target_vendor = "apple")]
    entries: &'static [adv_gpu::shader::PrecompiledEntry<'static>],
}

impl Compiled {
    fn desc(self, label: &'static str) -> adv_gpu::shader::ShaderDesc<'static> {
        #[cfg(target_vendor = "apple")]
        let source = adv_gpu::shader::Source::Precompiled {
            spirv: &[],
            metal: self.metal,
            entries: self.entries,
        };
        #[cfg(not(target_vendor = "apple"))]
        let source = adv_gpu::shader::Source::Precompiled {
            spirv: self.spirv,
            metal: &[],
            entries: &[],
        };
        adv_gpu::shader::ShaderDesc {
            source,
            identity: self.identity,
            label,
        }
    }
}

macro_rules! compiled_shader {
    ($name:literal) => {
        $crate::Compiled {
            identity: include!(concat!(env!("OUT_DIR"), "/", $name, ".identity.rs")),
            #[cfg(not(target_vendor = "apple"))]
            spirv: &include!(concat!(env!("OUT_DIR"), "/", $name, ".spv.rs")),
            #[cfg(target_vendor = "apple")]
            metal: include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".msl")),
            #[cfg(target_vendor = "apple")]
            entries: &include!(concat!(env!("OUT_DIR"), "/", $name, ".entries.rs")),
        }
    };
}

pub mod compositor;
mod damage;
pub mod display;
pub mod plan;
pub mod recorder;
pub mod stages;
pub mod windows;

/// A rectangle in physical pixels or texels, with its origin at the top left.
/// Display owns this serializable geometry; GPU rectangles remain GPU data.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl From<Rect> for adv_gpu::Rect {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

impl From<adv_gpu::Rect> for Rect {
    fn from(r: adv_gpu::Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

#[cfg(test)]
mod tests;
// Native presentable buffers are supplied by IOSurface or AHardwareBuffer.
// The Vulkan desktop backend exposes private images only.
#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
mod display_tests;
