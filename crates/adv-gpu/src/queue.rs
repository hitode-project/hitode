//! The device, its single queue, and completion.

use crate::imp;
use crate::pipeline::{
    ComputePipeline, ComputePipelineDesc, PipelineCache, RenderPipeline, RenderPipelineDesc,
};
use crate::present::{PoolDesc, PresentPool};
use crate::resource::{BufferDesc, ImageDesc, SamplerDesc};
use crate::shader::ShaderDesc;
use crate::{Buffer, Caps, Encoder, Image, Result, Ring, Sampler, Shader};
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct DeviceOptions {
    /// A software adapter (lavapipe) for tests and CI.
    pub software: bool,
    /// Validation layers; errors fail the owning test.
    pub validation: bool,
    /// Modern mechanisms to treat as unsupported, forcing their stand-ins.
    /// CI runs lavapipe with all of them masked; reports use it to tell a
    /// driver bug from ours.
    pub disable: crate::caps::Modern,
    pub ring_size: u64,
    pub label: &'static str,
    /// Host cache directory for persistent driver health profiles and crash
    /// sentinels (GFX-CACHE-4); `None` keeps probe results in process memory.
    pub cache_dir: Option<std::path::PathBuf>,
    /// Test-only override for [`crate::Limits::render_area_granularity`], used
    /// to exercise Vulkan partial render-area expansion on software adapters
    /// whose native granularity is `(1, 1)`.
    pub render_area_granularity: Option<(u32, u32)>,
}

/// Shared handle to one GPU device. Creation calls are allowed from any
/// thread; they never encode or submit.
#[derive(Clone)]
pub struct Device {
    pub(crate) inner: crate::imp::Device,
}

/// Adapter identifiers contain model and driver data, never a registry ID or serial.
#[derive(Clone, Debug)]
pub struct AdapterIdentity {
    pub api: &'static str,
    pub name: String,
    pub vendor: String,
    pub device: String,
    pub driver: String,
    pub tier: String,
}

#[cfg(feature = "counters")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceCreations {
    pub buffers: u64,
    pub image_views: u64,
    /// Vulkan memory blocks (including imports), or Metal-owned backing allocations.
    pub device_memory: u64,
}

/// Render passes whose `renderArea` had to be widened to `render_area_granularity`
/// and the attachment ops promoted to preserve pixels in the expanded border.
#[cfg(feature = "counters")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderAreaExpansions {
    pub passes: u64,
    pub promoted_loads: u64,
    pub promoted_stores: u64,
}

#[cfg(feature = "counters")]
#[derive(Default)]
pub(crate) struct CreationCounters {
    pub(crate) buffers: std::sync::atomic::AtomicU64,
    pub(crate) image_views: std::sync::atomic::AtomicU64,
    pub(crate) device_memory: std::sync::atomic::AtomicU64,
}

#[cfg(feature = "counters")]
impl CreationCounters {
    pub(crate) fn read(&self) -> ResourceCreations {
        use std::sync::atomic::Ordering::Relaxed;
        ResourceCreations {
            buffers: self.buffers.load(Relaxed),
            image_views: self.image_views.load(Relaxed),
            device_memory: self.device_memory.load(Relaxed),
        }
    }
}

impl Device {
    /// Open the platform's device and its queue.
    pub fn open(options: &DeviceOptions) -> Result<(Device, Queue)> {
        imp::Device::open(options)
    }

    /// Open the platform's device and queue, then run caller startup `init`
    /// under crash sentinels and progressive Vulkan fallback.
    pub fn open_with<T>(
        options: &DeviceOptions,
        mut init: impl FnMut(Device, Queue) -> Result<T>,
    ) -> Result<T> {
        imp::Device::open_with(options, &mut init)
    }
    #[cfg(feature = "counters")]
    pub fn resource_creations(&self) -> ResourceCreations {
        self.inner.resource_creations()
    }

    /// Vulkan descriptor sets allocated, update calls, and push calls, respectively.
    #[cfg(feature = "counters")]
    pub fn descriptor_work(&self) -> (u64, u64, u64) {
        #[cfg(not(target_vendor = "apple"))]
        return self.inner.descriptor_work();
        #[cfg(target_vendor = "apple")]
        (0, 0, 0)
    }

    /// Render passes expanded to `render_area_granularity` and their promoted
    /// attachment load/store ops.
    #[cfg(feature = "counters")]
    pub fn render_area_expansions(&self) -> RenderAreaExpansions {
        #[cfg(not(target_vendor = "apple"))]
        return self.inner.render_area_expansions();
        #[cfg(target_vendor = "apple")]
        RenderAreaExpansions::default()
    }

    pub fn adapter_identity(&self) -> AdapterIdentity {
        self.inner.adapter_identity()
    }
    pub fn caps(&self) -> &Caps {
        self.inner.caps()
    }
    pub fn create_image(&self, desc: &ImageDesc) -> Result<Image> {
        self.inner.create_image(desc)
    }
    pub fn create_buffer(&self, desc: &BufferDesc) -> Result<Buffer> {
        self.inner.create_buffer(desc)
    }
    pub fn sampler(&self, desc: &SamplerDesc) -> Result<Sampler> {
        self.inner.sampler(desc)
    }
    pub fn create_shader(&self, desc: ShaderDesc<'_>) -> Result<Shader> {
        self.inner.create_shader(desc)
    }
    /// Blocking compile; run it on the compile pool, not the owner thread.
    pub fn create_render_pipeline(
        &self,
        desc: &RenderPipelineDesc,
        cache: Option<&PipelineCache>,
    ) -> Result<RenderPipeline> {
        self.create_render_pipeline_slots(
            desc,
            crate::pipeline::dense_color_slots(desc.colors.len()),
            cache,
        )
    }
    /// Color targets in ascending order of the set bits in `slots`.
    pub fn create_render_pipeline_slots(
        &self,
        desc: &RenderPipelineDesc,
        slots: u8,
        cache: Option<&PipelineCache>,
    ) -> Result<RenderPipeline> {
        self.inner.create_render_pipeline(desc, slots, cache)
    }
    /// Compile once for a pool's immutable video sampler, off the frame path.
    pub fn create_video_pipeline(
        &self,
        desc: &crate::pipeline::VideoPipelineDesc<'_>,
        cache: Option<&PipelineCache>,
    ) -> Result<RenderPipeline> {
        #[cfg(target_os = "android")]
        {
            self.inner.create_video_pipeline(desc, cache)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (desc, cache);
            Err(crate::Error::Unsupported("converted video pools".into()))
        }
    }
    /// Identity of the driver object `desc` needs on this backend (see
    /// [`crate::pipeline`]). Equal identities share one compilation.
    pub fn pipeline_identity(&self, desc: &RenderPipelineDesc) -> u64 {
        self.pipeline_identity_slots(desc, crate::pipeline::dense_color_slots(desc.colors.len()))
    }
    pub fn pipeline_identity_slots(&self, desc: &RenderPipelineDesc, slots: u8) -> u64 {
        self.inner.pipeline_identity(desc, slots)
    }
    pub fn create_compute_pipeline(
        &self,
        desc: &ComputePipelineDesc,
        cache: Option<&PipelineCache>,
    ) -> Result<ComputePipeline> {
        self.inner.create_compute_pipeline(desc, cache)
    }
    /// A new upload ring for one producer thread.
    pub fn ring(&self, size: u64) -> Result<Ring> {
        self.ring_with_resident(size, 0).map(|(ring, _)| ring)
    }

    /// A transient upload ring and its backing buffer. The last `resident`
    /// bytes belong to the caller and are outside the ring's FIFO.
    pub fn ring_with_resident(&self, size: u64, resident: u64) -> Result<(Ring, Buffer)> {
        if size == 0 {
            return Err(crate::Error::Invalid("ring size must be nonzero".into()));
        }
        let capacity = size
            .checked_add(resident)
            .ok_or_else(|| crate::Error::Invalid("ring backing size overflow".into()))?;
        self.inner.ring(size, capacity)
    }
    pub fn create_present_pool(&self, desc: &PoolDesc) -> Result<PresentPool> {
        PresentPool::new(self, desc)
    }
    pub fn create_query_set(&self, kind: QueryKind, count: u32) -> Result<QuerySet> {
        self.inner.create_query_set(kind, count)
    }
    /// Set once the device is lost; see [`crate::Error::DeviceLost`].
    pub fn lost(&self) -> Option<String> {
        self.inner.lost()
    }
    /// Latest GPU-completed submission token when readable lock-free without
    /// polling the queue (e.g. Metal's `MTLSharedEvent::signaledValue`).
    pub fn completed_token(&self) -> Option<Token> {
        #[cfg(target_vendor = "apple")]
        {
            Some(Token(self.inner.completed_token()))
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            None
        }
    }
    /// Guards a background shader or pipeline build with a persistent crash
    /// sentinel when `cache_dir` is configured, blocking repeats after a
    /// driver compiler crash on this adapter and driver version.
    pub fn guard_compile<T>(&self, probe: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.inner.guard_compile(probe, f)
    }
    /// Guards a guest shader or render-pipeline build: arms a crash sentinel
    /// and demotes one Vulkan tier step for the next launch if the driver
    /// crashes or rejects valid lowered SPIR-V.
    pub fn guard_guest_pipeline<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.inner.guard_guest_pipeline(f)
    }
}

/// Completion of one submission. Tokens are ordered: a completed token implies
/// every earlier one completed. Backed by a timeline semaphore on Vulkan
/// (a fence pool on older drivers) and an `MTLSharedEvent` on Metal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Token(pub u64);

/// Outcome of a staged guest encoder handed off across a presenter call.
pub enum StagedOutcome {
    /// Presenter did not consume the staged encoder; caller still owns it.
    StillStaged(Box<Encoder>),
    /// Presenter consumed and submitted the staged encoder as `Token`.
    Submitted(Token),
    /// Presenter consumed the staged encoder but dropped it without submitting.
    ConsumedWithoutSubmit,
    /// No encoder was staged and no submission occurred.
    None,
}

/// The device's only queue, owned by the GPU owner thread.
pub struct Queue {
    pub(crate) inner: crate::imp::Queue,
    pub(crate) last_submitted: Token,
    pub(crate) staged_consumed: bool,
}

impl Queue {
    pub(crate) fn new(inner: crate::imp::Queue) -> Self {
        Self {
            inner,
            last_submitted: Token(0),
            staged_consumed: false,
        }
    }
    pub fn device(&self) -> &Device {
        self.inner.device()
    }
    /// Stage an open encoder so the next [`Queue::encoder`] call appends to
    /// the same command buffer instead of starting a second submission.
    pub fn stage_encoder(&mut self, encoder: Encoder) {
        self.staged_consumed = false;
        self.inner.stage_encoder(encoder);
    }
    /// Reclaim a staged encoder if no subsequent caller consumed it.
    pub fn take_staged_encoder(&mut self) -> Option<Encoder> {
        self.staged_consumed = false;
        self.inner.take_staged_encoder()
    }
    /// Inspect what happened to a staged encoder after a presenter hand-off.
    pub fn take_staged_outcome(&mut self, prev_token: Token) -> StagedOutcome {
        if let Some(encoder) = self.inner.take_staged_encoder() {
            self.staged_consumed = false;
            return StagedOutcome::StillStaged(Box::new(encoder));
        }
        let consumed = std::mem::take(&mut self.staged_consumed);
        if self.last_submitted > prev_token {
            return StagedOutcome::Submitted(self.last_submitted);
        }
        if consumed {
            StagedOutcome::ConsumedWithoutSubmit
        } else {
            StagedOutcome::None
        }
    }
    /// Token assigned to the most recent submission on this queue.
    pub fn last_submitted_token(&self) -> Token {
        self.last_submitted
    }
    /// Begin the next encoder. Only one is open at a time.
    pub fn encoder(&mut self, label: &'static str) -> Encoder {
        if let Some(encoder) = self.inner.take_staged_encoder() {
            self.staged_consumed = true;
            return encoder;
        }
        self.inner.encoder(label)
    }
    /// Submit, returning the token that completes when the GPU finishes it.
    /// Never blocks on the GPU.
    pub fn submit(&mut self, encoder: Encoder) -> Result<Token> {
        let token = self.inner.submit(encoder)?;
        self.last_submitted = token;
        self.staged_consumed = false;
        Ok(token)
    }
    /// The latest completed token. Retires ring spans and a bounded budget of
    /// deferred destructions up to it. Never blocks.
    pub fn poll(&mut self) -> Result<Token> {
        self.inner.poll()
    }
    /// Retires all completed deferred destructions and idle scratch pools
    /// without blocking on pending GPU work.
    pub fn trim(&mut self) -> Result<Token> {
        self.inner.trim()
    }
    /// Waits for all submitted GPU work to finish and drains all deferred
    /// destructions unconditionally.
    pub fn wait_idle(&mut self) -> Result<()> {
        self.inner.wait_idle()
    }
    /// Block until `token` completes or `timeout` passes. For readbacks the
    /// guest must wait for; never on a frame path.
    pub fn wait(&mut self, token: Token, timeout: Duration) -> Result<bool> {
        self.inner.wait(token, timeout)
    }
    /// Run `callback` once `token` completes. An already retired token may
    /// run it inline; device loss drops callbacks for unfinished work.
    pub fn on_complete(&mut self, token: Token, callback: Box<dyn FnOnce() + Send>) {
        self.inner.on_complete(token, callback)
    }
    /// Completion callbacks on the main thread, for compositors whose commits
    /// belong there (Core Animation).
    #[cfg(target_vendor = "apple")]
    pub fn main_notifier(&self) -> MainNotifier {
        MainNotifier {
            inner: self.inner.main_notifier(),
        }
    }
}

/// Runs completion callbacks on the main thread; any thread may register.
#[cfg(target_vendor = "apple")]
pub struct MainNotifier {
    inner: imp::MainNotifier,
}
#[cfg(target_vendor = "apple")]
impl MainNotifier {
    /// Run `callback` on the main thread once `token` completes.
    pub fn on_complete(&self, token: Token, callback: Box<dyn FnOnce() + Send>) {
        self.inner.on_complete(token, callback)
    }
}

/// A system compositor fence: a sync file descriptor on Android. Other
/// platforms have no compositor fences, and no value of this type exists
/// there.
pub struct Fence {
    pub(crate) inner: crate::imp::Fence,
}

impl Fence {
    #[cfg(target_os = "android")]
    pub fn into_fd(self) -> std::os::fd::OwnedFd {
        self.inner.0
    }
    #[cfg(target_os = "android")]
    pub fn from_fd(fd: std::os::fd::OwnedFd) -> Self {
        Self {
            inner: imp::Fence(fd),
        }
    }
    pub fn duplicate(&self) -> Result<Self> {
        Ok(Self {
            inner: self.inner.duplicate()?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum QueryKind {
    Occlusion,
    Timestamp,
    /// Two consecutive u64 values: clipping primitives, fragment invocations.
    PipelineStatistics,
}

pub struct QuerySet {
    pub(crate) inner: crate::imp::QuerySet,
}

impl QuerySet {
    /// Nanoseconds per timestamp tick.
    pub fn period(&self) -> f64 {
        self.inner.period()
    }
}
