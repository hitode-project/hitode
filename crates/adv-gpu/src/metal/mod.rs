//! Metal resources and encoding on one hazard-tracked command queue.
//! Command buffers retain their Metal references; ring reservations additionally
//! remain owned until the shared event reaches their last submission.

use crate::caps::*;
use crate::encode::*;
use crate::pipeline::*;
use crate::present::*;
use crate::queue::*;
use crate::resource::*;
use crate::shader::*;
use crate::{Error, Extent, Format, Rect, Result};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::{NSRange, NSString, ns_string};
use objc2_metal::*;
use std::collections::{HashMap, VecDeque};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

type Object<T> = Retained<ProtocolObject<T>>;

mod caps;
pub use caps::MetalFamily;
mod clear;
mod encode;
mod pipeline;
mod present;
mod queue;
mod resource;
mod ring;
mod shader;

pub(crate) use encode::{ComputePass, Encoder, RenderPass};
pub(crate) use pipeline::{ComputePipeline, PipelineCache, RenderPipeline};
pub(crate) use present::{Fence, PresentBuffer};
use queue::QueryData;
pub(crate) use queue::{MainNotifier, QuerySet, Queue};
pub(crate) use resource::{Buffer, Image, ImageView, Sampler};
pub(crate) use ring::{Ring, Span};
pub(crate) use shader::Shader;

#[derive(Clone)]
pub(crate) struct Device(Arc<DeviceState>);

struct DeviceState {
    #[cfg(feature = "counters")]
    creations: Arc<crate::queue::CreationCounters>,
    raw: Object<dyn MTLDevice>,
    caps: Caps,
    event: Object<dyn MTLSharedEvent>,
    lost: Arc<OnceLock<String>>,
    samplers: Mutex<HashMap<SamplerDesc, Sampler>>,
    rings: Mutex<Vec<Weak<Mutex<ring::State>>>>,
    clears: Mutex<HashMap<clear::Key, Arc<clear::Pipeline>>>,
    /// Metal's initial depth-stencil state; encoders cannot be reset to nil.
    default_depth: Object<dyn MTLDepthStencilState>,
    pipelines: Mutex<pipeline::Pipelines>,
    resolve_pool: Mutex<encode::ResolveScratchPool>,
    /// True once any `QueryKind::Occlusion` set has been created on this device.
    occlusion_queries: AtomicBool,
}

/// Apply a static debug label without allocating an autoreleased `NSString`
/// on hot Metal command buffer and encoder paths.
pub(super) fn set_label(label: &'static str, apply: impl FnOnce(&NSString)) {
    let static_label = match label {
        "guest commands" => Some(ns_string!("guest commands")),
        "guest modern pass" => Some(ns_string!("guest modern pass")),
        "guest pass" => Some(ns_string!("guest pass")),
        "guest dispatch" => Some(ns_string!("guest dispatch")),
        "clear modern color" => Some(ns_string!("clear modern color")),
        "clear modern depth and stencil" => Some(ns_string!("clear modern depth and stencil")),
        "display frame" => Some(ns_string!("display frame")),
        "display target" => Some(ns_string!("display target")),
        "submission boundary" => Some(ns_string!("submission boundary")),
        "timestamp marker" => Some(ns_string!("timestamp marker")),
        _ => None,
    };
    if let Some(ns) = static_label {
        apply(ns);
    } else {
        let owned = NSString::from_str(label);
        apply(&owned);
    }
}

impl Device {
    #[cfg(feature = "counters")]
    pub(crate) fn resource_creations(&self) -> crate::queue::ResourceCreations {
        self.0.creations.read()
    }

    #[cfg(feature = "counters")]
    fn count_device_memory(&self) {
        self.0
            .creations
            .device_memory
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn new_texture(&self, desc: &MTLTextureDescriptor) -> Option<Object<dyn MTLTexture>> {
        let texture = self.0.raw.newTextureWithDescriptor(desc)?;
        #[cfg(feature = "counters")]
        if desc.storageMode() != MTLStorageMode::Memoryless {
            self.count_device_memory();
        }
        Some(texture)
    }

    fn new_buffer(
        &self,
        length: usize,
        options: MTLResourceOptions,
    ) -> Option<Object<dyn MTLBuffer>> {
        let buffer = self.0.raw.newBufferWithLength_options(length, options)?;
        #[cfg(feature = "counters")]
        self.0
            .creations
            .buffers
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "counters")]
        self.count_device_memory();
        Some(buffer)
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn adapter_identity(&self) -> crate::queue::AdapterIdentity {
        let caps = self.caps();
        let vendor = if self.0.raw.supportsFamily(MTLGPUFamily::Apple1) {
            "apple"
        } else if caps.adapter.contains("AMD") {
            "amd"
        } else if caps.adapter.contains("Intel") {
            "intel"
        } else {
            "unknown"
        };
        crate::queue::AdapterIdentity {
            api: "metal",
            name: caps.adapter.clone(),
            vendor: vendor.into(),
            device: caps.adapter.clone(),
            driver: caps.driver.clone(),
            tier: "metal".into(),
        }
    }

    pub(crate) fn guard_compile<T>(
        &self,
        _probe: &str,
        f: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        f()
    }

    pub(crate) fn guard_guest_pipeline<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        f()
    }

    pub(crate) fn open_with<T>(
        options: &DeviceOptions,
        init: &mut dyn FnMut(crate::Device, crate::Queue) -> Result<T>,
    ) -> Result<T> {
        let (device, queue) = Self::open(options)?;
        init(device, queue)
    }

    pub(crate) fn caps(&self) -> &Caps {
        &self.0.caps
    }
    pub(crate) fn lost(&self) -> Option<String> {
        self.0.lost.get().cloned()
    }
    fn check(&self) -> Result<()> {
        match self.lost() {
            Some(reason) => Err(Error::DeviceLost(reason)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
