//! Vulkan resources, shaders, pipelines and ordered submission. Ownership stays
//! behind reference-counted handles. Android presentable images import GPU and
//! composer-only AHardwareBuffers; submission transfers ownership to FOREIGN
//! and exchanges sync fds through pooled binary semaphores.
//! Android starts device and host-visible blocks at 32 and 8 MiB and grows
//! them up to 128 and 64 MiB. On allocation pressure the queue releases all
//! completed submissions before one retry, without waiting for in-flight work.

use ash::vk;
use gpu_allocator::MemoryLocation;
use gpu_allocator::vulkan::{
    Allocation, AllocationCreateDesc, AllocationScheme, Allocator, AllocatorCreateDesc,
};
use std::collections::{HashMap, VecDeque};
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::caps::*;
use crate::encode::*;
use crate::pipeline::*;
use crate::present::*;
use crate::queue::*;
use crate::resource::*;
use crate::shader::*;
use crate::{Error, Extent, Format, Rect, Result};

fn slot_count(slots: u8) -> usize {
    (u8::BITS - slots.leading_zeros()) as usize
}

fn unused_attachment() -> vk::AttachmentReference {
    vk::AttachmentReference {
        attachment: vk::ATTACHMENT_UNUSED,
        layout: vk::ImageLayout::UNDEFINED,
    }
}

mod binding;
mod encode;
mod formats;
mod open;
mod pipeline;
#[cfg(target_os = "android")]
mod present;
mod queue;
mod resource;
mod ring;
mod shader;
mod texels;
mod video;
pub(crate) use video::VideoPool;

#[derive(Clone)]
pub(crate) struct Device(pub(crate) Arc<Context>);

impl Device {
    #[cfg(feature = "counters")]
    pub(crate) fn resource_creations(&self) -> ResourceCreations {
        self.0.creations.read()
    }

    #[cfg(feature = "counters")]
    pub(crate) fn descriptor_work(&self) -> (u64, u64, u64) {
        (
            self.0.descriptor_allocations.load(Ordering::Relaxed),
            self.0.descriptor_updates.load(Ordering::Relaxed),
            self.0.descriptor_pushes.load(Ordering::Relaxed),
        )
    }

    #[cfg(feature = "counters")]
    pub(crate) fn render_area_expansions(&self) -> crate::queue::RenderAreaExpansions {
        crate::queue::RenderAreaExpansions {
            passes: self.0.expanded_passes.load(Ordering::Relaxed),
            promoted_loads: self.0.promoted_loads.load(Ordering::Relaxed),
            promoted_stores: self.0.promoted_stores.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

const QUALCOMM: u32 = 0x5143;
const ARM: u32 = 0x13b5;

pub(crate) struct Context {
    #[cfg(feature = "counters")]
    creations: CreationCounters,
    #[cfg(feature = "counters")]
    descriptor_allocations: AtomicU64,
    #[cfg(feature = "counters")]
    descriptor_updates: AtomicU64,
    #[cfg(feature = "counters")]
    descriptor_pushes: AtomicU64,
    #[cfg(feature = "counters")]
    expanded_passes: AtomicU64,
    #[cfg(feature = "counters")]
    promoted_loads: AtomicU64,
    #[cfg(feature = "counters")]
    promoted_stores: AtomicU64,
    _entry: ash::Entry,
    instance: ash::Instance,
    debug: Option<(ash::ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    family: u32,
    caps: Caps,
    memory: vk::PhysicalDeviceMemoryProperties,
    /// `nonCoherentAtomSize`, the granularity of flushes and invalidations.
    atom: u64,
    allocator: Mutex<Option<Allocator>>,
    lost: AtomicBool,
    /// The token the next submission takes, and the encoders still open:
    /// each may submit a use of an object dropped now.
    next: AtomicU64,
    open: AtomicU64,
    completed: AtomicU64,
    queue: OnceLock<Weak<queue::Shared>>,
    retired: Mutex<VecDeque<(u64, Retired)>>,
    /// Serializes `Shared::poll` and `Context::reap` so any caller returning
    /// `Token(T)` observes completed `drop(retired_resources)` and `destroy()`
    /// without blocking `submit()` or foreground `retire()`.
    reaping: Mutex<()>,
    passes: Mutex<encode::LegacyPassCache>,
    samplers: Mutex<HashMap<SamplerDesc, Weak<SamplerCore>>>,
    rings: Mutex<Vec<Weak<ring::RingCore>>>,
    dynamic: ash::khr::dynamic_rendering::Device,
    sync2: ash::khr::synchronization2::Device,
    timeline: ash::khr::timeline_semaphore::Device,
    timeline_semaphore: vk::Semaphore,
    api: u32,
    anisotropy: bool,
    /// Copies of [`texels`] replace native ones that the driver stages.
    shader_copies: bool,
    max_anisotropy: f32,
    mirror_clamp: bool,
    pipelines: Mutex<pipeline::Pipelines>,
    spirv_cache: Mutex<shader::SpirvCache>,
    heap: Option<binding::Heap>,
    max_heap_uniform_slots: u32,
    native_limits: vk::PhysicalDeviceLimits,
    max_push_descriptors: u32,
    push: ash::khr::push_descriptor::Device,
    /// Set when extended dynamic state is in use.
    eds: Option<Eds>,
    cache_prefix: [u8; 28],
    health_dir: Option<std::path::PathBuf>,
    caller_disable: Modern,
    active_mask: crate::health::Mask,
    degraded: crate::health::Mask,
    crashed: bool,
    demoted: AtomicBool,
    #[cfg(target_os = "android")]
    ahb: ash::android::external_memory_android_hardware_buffer::Device,
    #[cfg(target_os = "android")]
    ahb_ubwc: bool,
    #[cfg(target_os = "android")]
    semaphore_fd: ash::khr::external_semaphore_fd::Device,
    #[cfg(target_os = "android")]
    video_format: Option<video::VideoFormat>,
}

/// A GPU object whose last handle dropped. Encoders hold no references:
/// destruction waits for the submission that may have used it instead.
pub(super) enum Retired {
    Buffer {
        handle: vk::Buffer,
        allocation: Allocation,
        storage: Option<u32>,
        uniforms: Vec<vk::DescriptorSet>,
    },
    Image {
        handle: vk::Image,
        allocation: resource::ImageAllocation,
        conversion: Option<vk::SamplerYcbcrConversion>,
    },
    View {
        handle: vk::ImageView,
        sampled: Option<u32>,
        storage: Option<u32>,
    },
    Sampler {
        handle: vk::Sampler,
        index: Option<u32>,
    },
    Pipeline {
        handle: vk::Pipeline,
        layout: vk::PipelineLayout,
        set_layout: vk::DescriptorSetLayout,
    },
    Video(video::Resources),
    #[cfg(target_os = "android")]
    VideoDescriptors(vk::DescriptorPool),
    Query(vk::QueryPool),
    #[cfg(target_os = "android")]
    Semaphore(vk::Semaphore),
}

/// Extended dynamic state entry points: core on 1.3, else the extensions.
pub(super) struct Eds {
    cull: vk::PFN_vkCmdSetCullMode,
    front: vk::PFN_vkCmdSetFrontFace,
    topology: vk::PFN_vkCmdSetPrimitiveTopology,
    depth_test: vk::PFN_vkCmdSetDepthTestEnable,
    depth_write: vk::PFN_vkCmdSetDepthWriteEnable,
    depth_compare: vk::PFN_vkCmdSetDepthCompareOp,
    stencil_test: vk::PFN_vkCmdSetStencilTestEnable,
    stencil_op: vk::PFN_vkCmdSetStencilOp,
    depth_bias: vk::PFN_vkCmdSetDepthBiasEnable,
    primitive_restart: vk::PFN_vkCmdSetPrimitiveRestartEnable,
    rasterizer_discard: vk::PFN_vkCmdSetRasterizerDiscardEnable,
}
impl Eds {
    fn load(instance: &ash::Instance, device: &ash::Device, api: u32) -> Self {
        if api >= vk::API_VERSION_1_3 {
            let f = device.fp_v1_3();
            return Self {
                cull: f.cmd_set_cull_mode,
                front: f.cmd_set_front_face,
                topology: f.cmd_set_primitive_topology,
                depth_test: f.cmd_set_depth_test_enable,
                depth_write: f.cmd_set_depth_write_enable,
                depth_compare: f.cmd_set_depth_compare_op,
                stencil_test: f.cmd_set_stencil_test_enable,
                stencil_op: f.cmd_set_stencil_op,
                depth_bias: f.cmd_set_depth_bias_enable,
                primitive_restart: f.cmd_set_primitive_restart_enable,
                rasterizer_discard: f.cmd_set_rasterizer_discard_enable,
            };
        }
        let one = ash::ext::extended_dynamic_state::Device::new(instance, device);
        let two = ash::ext::extended_dynamic_state2::Device::new(instance, device);
        let (one, two) = (one.fp(), two.fp());
        Self {
            cull: one.cmd_set_cull_mode_ext,
            front: one.cmd_set_front_face_ext,
            topology: one.cmd_set_primitive_topology_ext,
            depth_test: one.cmd_set_depth_test_enable_ext,
            depth_write: one.cmd_set_depth_write_enable_ext,
            depth_compare: one.cmd_set_depth_compare_op_ext,
            stencil_test: one.cmd_set_stencil_test_enable_ext,
            stencil_op: one.cmd_set_stencil_op_ext,
            depth_bias: two.cmd_set_depth_bias_enable_ext,
            primitive_restart: two.cmd_set_primitive_restart_enable_ext,
            rasterizer_discard: two.cmd_set_rasterizer_discard_enable_ext,
        }
    }
}

/// Maximum retired heavy Vulkan objects destroyed per non-blocking active
/// frame `poll()` call; blocking waits, `wait_idle()`, `trim()`, OOM recovery,
/// and `Drop` drain 100% unconditionally.
pub(super) const REAP_BUDGET_PER_POLL: usize = 16;

const LOST: &str = "Vulkan device lost";

impl Context {
    unsafe fn allocate_descriptor_sets(
        &self,
        info: &vk::DescriptorSetAllocateInfo<'_>,
    ) -> std::result::Result<Vec<vk::DescriptorSet>, vk::Result> {
        let sets = unsafe { self.device.allocate_descriptor_sets(info) }?;
        #[cfg(feature = "counters")]
        self.descriptor_allocations
            .fetch_add(sets.len() as u64, Ordering::Relaxed);
        Ok(sets)
    }

    unsafe fn update_descriptor_sets(&self, writes: &[vk::WriteDescriptorSet<'_>]) {
        unsafe { self.device.update_descriptor_sets(writes, &[]) };
        #[cfg(feature = "counters")]
        self.descriptor_updates.fetch_add(1, Ordering::Relaxed);
    }

    /// Device loss is reported by submit, wait and poll only.
    fn check(&self) -> Result<()> {
        if self.lost.load(Ordering::Relaxed) {
            return Err(Error::DeviceLost(LOST.into()));
        }
        Ok(())
    }
    pub(super) fn poll_timeline(&self) -> Result<Option<u64>> {
        if self.timeline_semaphore == vk::Semaphore::null() {
            return Ok(None);
        }
        let completed = self.result("semaphore counter", unsafe {
            if self.api >= vk::API_VERSION_1_2 {
                self.device
                    .get_semaphore_counter_value(self.timeline_semaphore)
            } else {
                self.timeline
                    .get_semaphore_counter_value(self.timeline_semaphore)
            }
        })?;
        self.completed.fetch_max(completed, Ordering::Release);
        Ok(Some(completed))
    }
    fn result<T>(&self, op: &str, result: std::result::Result<T, vk::Result>) -> Result<T> {
        result.map_err(|error| {
            if error == vk::Result::ERROR_DEVICE_LOST {
                self.lost.store(true, Ordering::Relaxed);
            }
            vk_error_at(error, op)
        })
    }
    pub(super) fn retire(&self, item: Retired) {
        // Submit advances `next` before closing its encoder, so reading
        // `open` first never misses that encoder's token.
        let open = self.open.load(Ordering::Acquire);
        let token = self.next.load(Ordering::Acquire) - 1 + open;
        let mut retired = self.retired.lock().unwrap();
        let token = retired.back().map_or(token, |(last, _)| token.max(*last));
        retired.push_back((token, item));
    }
    /// Destroys objects whose last possible use has completed. Drains the ready
    /// prefix under `retired` and frees handles outside it so foreground drops
    /// calling `retire` never block on batch destruction, while `reaping`
    /// ensures concurrent `poll`/`reap` callers do not return before ongoing
    /// destruction finishes.
    pub(super) fn reap(&self, completed: u64) {
        let _reaping = self.reaping.lock().unwrap();
        self.reap_locked(completed, None);
    }
    pub(super) fn reap_locked(&self, completed: u64, budget: Option<usize>) -> usize {
        let ready: Vec<Retired> = {
            let mut retired = self.retired.lock().unwrap();
            let count = retired
                .iter()
                .take_while(|(token, _)| *token <= completed)
                .count();
            let take = budget.map_or(count, |limit| count.min(limit));
            if take == 0 {
                return 0;
            }
            retired.drain(..take).map(|(_, item)| item).collect()
        };
        let destroyed = ready.len();
        for item in ready {
            self.destroy(item);
        }
        destroyed
    }
    fn destroy(&self, item: Retired) {
        let heap = self.heap.as_ref();
        unsafe {
            match item {
                Retired::Buffer {
                    handle,
                    allocation,
                    storage,
                    uniforms,
                } => {
                    if let Some(heap) = heap {
                        for set in uniforms {
                            heap.free_uniform(self, set);
                        }
                        if let Some(index) = storage {
                            heap.free(3, index);
                        }
                    }
                    self.device.destroy_buffer(handle, None);
                    self.free(allocation);
                }
                Retired::Image {
                    handle,
                    allocation,
                    conversion,
                } => {
                    self.device.destroy_image(handle, None);
                    if let Some(conversion) = conversion {
                        self.device
                            .destroy_sampler_ycbcr_conversion(conversion, None);
                    }
                    match allocation {
                        resource::ImageAllocation::Private(allocation) => self.free(allocation),
                        #[cfg(target_os = "android")]
                        resource::ImageAllocation::Present(memory) => {
                            self.device.free_memory(memory, None);
                        }
                    }
                }
                Retired::View {
                    handle,
                    sampled,
                    storage,
                } => {
                    if let Some(heap) = heap {
                        for (kind, index) in [(0, sampled), (2, storage)] {
                            if let Some(index) = index {
                                heap.free(kind, index);
                            }
                        }
                    }
                    let removed = self.passes.lock().unwrap().remove_view(handle);
                    for pass in removed {
                        self.device.destroy_framebuffer(pass.framebuffer, None);
                        self.device.destroy_render_pass(pass.pass, None);
                    }
                    self.device.destroy_image_view(handle, None);
                }
                Retired::Sampler { handle, index } => {
                    if let (Some(heap), Some(index)) = (heap, index) {
                        heap.free(1, index);
                    }
                    self.device.destroy_sampler(handle, None);
                }
                Retired::Pipeline {
                    handle,
                    layout,
                    set_layout,
                } => {
                    self.device.destroy_pipeline(handle, None);
                    self.device.destroy_pipeline_layout(layout, None);
                    if set_layout != vk::DescriptorSetLayout::null() {
                        self.device.destroy_descriptor_set_layout(set_layout, None);
                    }
                }
                Retired::Video(resources) => resources.destroy(&self.device),
                #[cfg(target_os = "android")]
                Retired::VideoDescriptors(pool) => self.device.destroy_descriptor_pool(pool, None),
                Retired::Query(handle) => self.device.destroy_query_pool(handle, None),
                #[cfg(target_os = "android")]
                Retired::Semaphore(handle) => self.device.destroy_semaphore(handle, None),
            }
        }
    }
    fn allocate(
        &self,
        mut requirements: vk::MemoryRequirements,
        memory: Memory,
        linear: bool,
        lazy: bool,
        name: &str,
    ) -> Result<Allocation> {
        // Upload memory is never flushed, so it must be coherent. Memory the
        // CPU reads wants a cached type, flushed or invalidated where it is
        // not coherent; the first preference outranks the second. The type
        // bits decide alone: the allocator's host locations demand coherence.
        let visible = vk::MemoryPropertyFlags::HOST_VISIBLE;
        let coherent = vk::MemoryPropertyFlags::HOST_COHERENT;
        let cached = vk::MemoryPropertyFlags::HOST_CACHED;
        let (required, preferred, location) = match memory {
            Memory::Device => (
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                [vk::MemoryPropertyFlags::DEVICE_LOCAL; 2],
                MemoryLocation::GpuOnly,
            ),
            Memory::Upload => (visible | coherent, [cached; 2], MemoryLocation::Unknown),
            Memory::Shared | Memory::Readback => {
                (visible, [cached, coherent], MemoryLocation::Unknown)
            }
        };
        let mask = |flags| {
            self.memory
                .memory_types_as_slice()
                .iter()
                .enumerate()
                .fold(0, |bits, (i, ty)| {
                    bits | if ty.property_flags.contains(flags) {
                        1 << i
                    } else {
                        0
                    }
                })
        };
        requirements.memory_type_bits &= mask(required);
        // Flushed and invalidated ranges round out to atoms, so host
        // allocations start and end on atoms: rounding never reaches a
        // neighbor's bytes or past its block.
        if memory != Memory::Device {
            requirements.size = requirements.size.next_multiple_of(self.atom);
            requirements.alignment = requirements.alignment.max(self.atom);
        }
        let mut prefer = |flags| {
            let types = requirements.memory_type_bits & mask(flags);
            if types != 0 {
                requirements.memory_type_bits = types;
            }
        };
        for flags in preferred {
            prefer(flags);
        }
        if lazy {
            prefer(vk::MemoryPropertyFlags::LAZILY_ALLOCATED);
        }
        let try_alloc = |requirements| {
            let mut allocator = self.allocator.lock().unwrap();
            let allocator = allocator.as_mut().unwrap();
            #[cfg(feature = "counters")]
            let capacity = allocator.capacity();
            let allocation = allocator
                .allocate(&AllocationCreateDesc {
                    name,
                    requirements,
                    location,
                    linear,
                    allocation_scheme: AllocationScheme::GpuAllocatorManaged,
                })
                .map_err(|error| allocation_error(error, linear, requirements.size))?;
            // A successful suballocation adds at most one block. Frees use the same lock.
            #[cfg(feature = "counters")]
            if allocator.capacity() > capacity {
                self.creations.device_memory.fetch_add(1, Ordering::Relaxed);
            }
            Ok(allocation)
        };
        match try_alloc(requirements) {
            Err(Error::OutOfMemory(_)) => {
                // Refresh fences or the timeline and release completed submissions
                // before retrying. The allocator lock was dropped by try_alloc.
                if let Some(queue) = self.queue.get().and_then(Weak::upgrade) {
                    queue.poll_with_budget(None)?;
                } else {
                    self.reap(self.completed.load(Ordering::Acquire));
                }
                try_alloc(requirements)
            }
            other => other,
        }
    }
    fn free(&self, allocation: Allocation) {
        let _ = self
            .allocator
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .free(allocation);
    }
}

fn allocation_error(error: gpu_allocator::AllocationError, linear: bool, bytes: u64) -> Error {
    use gpu_allocator::AllocationError;
    match error {
        // The allocator also returns this before calling Vulkan for oversized requests.
        AllocationError::OutOfMemory => {
            let resource = if linear { "buffer" } else { "image" };
            Error::OutOfMemory(Some(format!("{resource} allocation: {bytes}")))
        }
        // gpu-allocator 0.28 wraps host OOM in Internal at vkAllocateMemory.
        AllocationError::Internal(message)
            if message == "Unexpected error in vkAllocateMemory: ERROR_OUT_OF_HOST_MEMORY" =>
        {
            vk_error_at(vk::Result::ERROR_OUT_OF_HOST_MEMORY, "allocate memory")
        }
        _ => Error::Unavailable(format!("memory allocation: {error}")),
    }
}

fn vk_error_at(error: vk::Result, op: &str) -> Error {
    match error {
        vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY => {
            // Keep the call but omit resource labels from OOM reports.
            let call = op.split(':').next().unwrap();
            Error::OutOfMemory(Some(format!("Vulkan ({call}): {error:?}")))
        }
        vk::Result::ERROR_DEVICE_LOST => Error::DeviceLost(LOST.into()),
        _ => Error::Unavailable(format!("Vulkan ({op}): {error:?}")),
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // Every handle is gone, so nothing records; wait for the GPU.
        let _ = unsafe { self.device.device_wait_idle() };
        self.reap(u64::MAX);
        for (_, pass) in self.passes.get_mut().unwrap().drain() {
            unsafe {
                self.device.destroy_framebuffer(pass.framebuffer, None);
                self.device.destroy_render_pass(pass.pass, None);
            }
        }
        self.pipelines.get_mut().unwrap().destroy(&self.device);
        self.heap.take();
        self.allocator.get_mut().unwrap().take();
        unsafe {
            if self.timeline_semaphore != vk::Semaphore::null() {
                self.device.destroy_semaphore(self.timeline_semaphore, None);
            }
            self.device.destroy_device(None);
            if let Some((debug, messenger)) = &self.debug {
                debug.destroy_debug_utils_messenger(*messenger, None);
            }
            self.instance.destroy_instance(None);
        }
    }
}

impl Device {
    pub(crate) fn adapter_identity(&self) -> crate::queue::AdapterIdentity {
        let caps = self.caps();
        let id = |at| u32::from_le_bytes(self.0.cache_prefix[at..at + 4].try_into().unwrap());
        crate::queue::AdapterIdentity {
            api: "vulkan",
            name: caps.adapter.clone(),
            vendor: format!("0x{:04x}", id(16)),
            device: format!("0x{:04x}", id(20)),
            driver: caps.driver.clone(),
            tier: crate::health::format_tier(caps.modern, self.0.degraded, self.0.crashed),
        }
    }
    pub(crate) fn caps(&self) -> &Caps {
        &self.0.caps
    }
    pub(crate) fn lost(&self) -> Option<String> {
        self.0.lost.load(Ordering::Relaxed).then(|| LOST.into())
    }
    pub(crate) fn guard_compile<T>(&self, probe: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
        crate::health::guard_compile(self.0.health_dir.as_deref(), &self.0.cache_prefix, probe, f)
    }
    pub(crate) fn guard_guest_pipeline<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        crate::health::guard_guest_pipeline(
            self.0.health_dir.as_deref(),
            &self.0.cache_prefix,
            self.0.caller_disable,
            self.0.active_mask,
            self.0.degraded,
            &self.0.demoted,
            f,
        )
    }
}

pub(crate) use pipeline::{ComputePipeline, PipelineCache, RenderPipeline};
pub(crate) use shader::Shader;

pub(crate) use encode::{ComputePass, Encoder, RenderPass};
pub(crate) use queue::Queue;
pub(crate) use resource::{Buffer, Image, ImageView, QuerySet, Sampler, SamplerCore};
pub(crate) use ring::{Ring, Span};

/// A sync file descriptor from or for the system compositor.
#[cfg(target_os = "android")]
pub(crate) struct Fence(pub(crate) std::os::fd::OwnedFd);
#[cfg(target_os = "android")]
impl Fence {
    pub(crate) fn duplicate(&self) -> Result<Self> {
        self.0
            .try_clone()
            .map(Self)
            .map_err(|e| Error::Unavailable(format!("sync fd: {e}")))
    }
}
/// No compositor fences exist without presentable buffers.
#[cfg(not(target_os = "android"))]
pub(crate) enum Fence {}
#[cfg(not(target_os = "android"))]
impl Fence {
    pub(crate) fn wait_cpu(self) {
        match self {}
    }
    pub(crate) fn duplicate(&self) -> Result<Self> {
        match *self {}
    }
}

#[cfg(target_os = "android")]
pub(crate) use present::PresentBuffer;
/// Other Vulkan targets have no presentable formats.
#[cfg(not(target_os = "android"))]
pub(crate) struct PresentBuffer;
#[cfg(not(target_os = "android"))]
impl PresentBuffer {
    pub(crate) fn new(_device: &Device, _desc: &PoolDesc) -> Result<(crate::Image, Self)> {
        unreachable!("no presentable Vulkan formats on this target")
    }
    pub(crate) fn write(&self, _f: impl FnOnce(&mut [PlaneMut<'_>])) {
        unreachable!("no presentable Vulkan formats on this target")
    }
    pub(crate) fn export(&self) -> Export<'_> {
        unreachable!("no presentable Vulkan formats on this target")
    }
}

#[cfg(test)]
mod tests;
