use super::*;
use arrayvec::ArrayVec;
use ash::vk::Handle;
use std::hash::{Hash, Hasher};

#[derive(Clone, PartialEq, Eq, Hash)]
struct EntryKey(u64, u32, Stage);
fn entry_key(entry: &Entry) -> EntryKey {
    EntryKey(entry.shader.identity, entry.index, entry.stage)
}
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct RenderKey {
    vertex: EntryKey,
    fragment: Option<EntryKey>,
    bindings: Vec<Binding>,
    primitive: Primitive,
    colors: Vec<ColorTarget>,
    color_slots: u8,
    depth: Option<DepthStencil>,
    samples: u32,
    alpha: bool,
    video: Option<u64>,
}
impl RenderKey {
    fn new(desc: &RenderPipelineDesc, color_slots: u8, modern: Modern) -> Self {
        let mut key = Self {
            vertex: entry_key(&desc.vertex),
            fragment: desc.fragment.as_ref().map(entry_key),
            bindings: desc.bindings.clone(),
            primitive: desc.primitive,
            colors: desc.colors.to_vec(),
            color_slots,
            depth: desc.depth_stencil,
            samples: desc.samples,
            alpha: desc.alpha_to_coverage,
            video: None,
        };
        key.bindings
            .sort_by_key(|b| (binding::group(b.kind), b.slot));
        if modern.contains(Modern::EXTENDED_DYNAMIC_STATE) {
            key.primitive.cull = Cull::None;
            key.primitive.front_ccw = false;
            // EDS1/2 permits list/strip changes within a topology class. Crossing
            // classes requires EDS3's dynamicPrimitiveTopologyUnrestricted.
            key.primitive.topology = match key.primitive.topology {
                Topology::LineStrip => Topology::Lines,
                Topology::TriangleStrip => Topology::Triangles,
                t => t,
            };
            if let Some(depth) = &mut key.depth {
                depth.depth_compare = Compare::Always;
                depth.depth_write = false;
                depth.depth_bias = false;
                depth.stencil = None;
            }
        }
        if let Some(depth) = &mut key.depth {
            depth.stencil_read_mask = 0;
            depth.stencil_write_mask = 0;
        }
        key
    }
}
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct ComputeKey(EntryKey, Vec<Binding>);

#[derive(PartialEq, Eq, Hash)]
struct PipelinePassKey {
    colors: Vec<Format>,
    depth: Option<Format>,
    samples: u32,
    slots: u8,
    reads: u8,
}

enum PipelineKey {
    Render(Box<(RenderKey, u32)>),
    Compute(ComputeKey),
}

#[derive(Default)]
pub(super) struct Pipelines {
    pub(super) render: HashMap<(RenderKey, u32), Weak<Compiled>>,
    pub(super) compute: HashMap<ComputeKey, Weak<Compiled>>,
    passes: HashMap<PipelinePassKey, vk::RenderPass>,
    input_layouts: HashMap<u8, vk::DescriptorSetLayout>,
}
/// A driver pipeline and what binding needs from it, resolved once. Cached
/// weakly on the device and retired when its last handle drops.
pub(super) struct Compiled {
    key: Option<PipelineKey>,
    pub(super) handle: vk::Pipeline,
    pub(super) layout: vk::PipelineLayout,
    pub(super) set_layout: vk::DescriptorSetLayout,
    /// Sorted by `(group, slot)`.
    pub(super) bindings: Vec<Binding>,
    pub(super) push: binding::PushLayout,
    pub(super) storage_window: Vec<u32>,
    /// Use cached sets when a pipeline cannot use the heap or exceeds
    /// the device's push descriptor limit.
    pub(super) classic: bool,
    pub(super) indexed_set: bool,
    /// Native binding number and type in the same order as `bindings`.
    pub(super) descriptors: Vec<(u32, vk::DescriptorType)>,
    /// Indices into bindings, in Vulkan binding-number order.
    pub(super) dynamic_bindings: Vec<usize>,
    /// Bindless tier: uniform slots, one bit each.
    pub(super) uniforms: u64,
    pub(super) ordered: Option<OrderedColor>,
    #[cfg(target_os = "android")]
    pub(super) video: Option<(u32, Arc<VideoPool>)>,
    // Keep `context` last so fields like `video` retire while the device is alive.
    context: Arc<Context>,
}

#[derive(Clone, Copy)]
pub(super) struct OrderedColor {
    pub(super) reads: u8,
    pub(super) set: u32,
    pub(super) layout: vk::DescriptorSetLayout,
    pub(super) push_offset: u32,
}

pub(super) fn input_attachments(
    colors: &[vk::AttachmentReference],
    reads: u8,
) -> ArrayVec<vk::AttachmentReference, 8> {
    colors
        .iter()
        .enumerate()
        .map(|(slot, &color)| {
            if reads & (1 << slot) != 0 {
                color
            } else {
                unused_attachment()
            }
        })
        .collect()
}

impl Compiled {
    /// Destroys a duplicate pipeline that lost a cache race and was never
    /// handed out or bound.
    unsafe fn destroy_unused(mut self) {
        let handle = std::mem::replace(&mut self.handle, vk::Pipeline::null());
        let layout = std::mem::replace(&mut self.layout, vk::PipelineLayout::null());
        let set_layout = std::mem::replace(&mut self.set_layout, vk::DescriptorSetLayout::null());
        self.key = None;
        unsafe {
            self.context.device.destroy_pipeline(handle, None);
            self.context.device.destroy_pipeline_layout(layout, None);
            if set_layout != vk::DescriptorSetLayout::null() {
                self.context
                    .device
                    .destroy_descriptor_set_layout(set_layout, None);
            }
        }
    }
}

impl Drop for Compiled {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut pipelines = self.context.pipelines.lock().unwrap();
            match key {
                PipelineKey::Render(key) => {
                    if let std::collections::hash_map::Entry::Occupied(entry) =
                        pipelines.render.entry(*key)
                        && entry.get().strong_count() == 0
                    {
                        entry.remove();
                    }
                }
                PipelineKey::Compute(key) => {
                    if let std::collections::hash_map::Entry::Occupied(entry) =
                        pipelines.compute.entry(key)
                        && entry.get().strong_count() == 0
                    {
                        entry.remove();
                    }
                }
            }
        }
        if self.handle != vk::Pipeline::null() {
            self.context.retire(Retired::Pipeline {
                handle: self.handle,
                layout: self.layout,
                set_layout: self.set_layout,
            });
        }
    }
}

impl Pipelines {
    pub(super) fn destroy(&mut self, device: &ash::Device) {
        unsafe {
            for (_, pass) in self.passes.drain() {
                device.destroy_render_pass(pass, None);
            }
            for (_, layout) in self.input_layouts.drain() {
                device.destroy_descriptor_set_layout(layout, None);
            }
        }
        self.render.clear();
        self.compute.clear();
    }
    fn compatible_pass(
        &mut self,
        context: &Context,
        desc: &RenderPipelineDesc,
        slots: u8,
        reads: u8,
    ) -> Result<vk::RenderPass> {
        let key = PipelinePassKey {
            colors: desc.colors.iter().map(|c| c.format).collect(),
            depth: desc.depth_stencil.map(|d| d.format),
            samples: desc.samples,
            slots,
            reads,
        };
        if let Some(&pass) = self.passes.get(&key) {
            return Ok(pass);
        }
        let attachments: Vec<_> = key
            .colors
            .iter()
            .copied()
            .chain(key.depth)
            .map(|format| {
                vk::AttachmentDescription::default()
                    .format(formats::vk(format))
                    .samples(vk::SampleCountFlags::from_raw(desc.samples))
                    .load_op(vk::AttachmentLoadOp::LOAD)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .stencil_load_op(vk::AttachmentLoadOp::LOAD)
                    .stencil_store_op(vk::AttachmentStoreOp::STORE)
                    .initial_layout(vk::ImageLayout::GENERAL)
                    .final_layout(vk::ImageLayout::GENERAL)
            })
            .collect();
        let mut colors = vec![unused_attachment(); slot_count(slots)];
        for (attachment, slot) in color_slots(slots).enumerate() {
            colors[slot] = vk::AttachmentReference {
                attachment: attachment as u32,
                layout: vk::ImageLayout::GENERAL,
            };
        }
        let depth = vk::AttachmentReference {
            attachment: desc.colors.len() as u32,
            layout: vk::ImageLayout::GENERAL,
        };
        let mut subpass = vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&colors);
        let inputs = input_attachments(&colors, reads);
        if reads != 0 {
            subpass = subpass
                .flags(vk::SubpassDescriptionFlags::RASTERIZATION_ORDER_ATTACHMENT_COLOR_ACCESS_EXT)
                .input_attachments(&inputs);
        }
        if key.depth.is_some() {
            subpass = subpass.depth_stencil_attachment(&depth);
        }
        let pass = context.result("render pass", unsafe {
            context.device.create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachments)
                    .subpasses(&[subpass]),
                None,
            )
        })?;
        self.passes.insert(key, pass);
        Ok(pass)
    }

    fn input_layout(&mut self, context: &Context, reads: u8) -> Result<vk::DescriptorSetLayout> {
        if let Some(&layout) = self.input_layouts.get(&reads) {
            return Ok(layout);
        }
        let inputs: ArrayVec<_, 8> = color_slots(reads)
            .map(|slot| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(slot as u32)
                    .descriptor_count(1)
                    .descriptor_type(vk::DescriptorType::INPUT_ATTACHMENT)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            })
            .collect();
        let layout = context.result("input set layout", unsafe {
            context.device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&inputs),
                None,
            )
        })?;
        self.input_layouts.insert(reads, layout);
        Ok(layout)
    }
}
#[derive(Clone)]
pub(crate) struct RenderPipeline {
    pub(super) compiled: Arc<Compiled>,
    pub(super) dynamic: Dynamic,
}
impl RenderPipeline {
    pub(crate) fn can_share_pass(&self, next: &Self) -> bool {
        // Packed storage copies run once before rendering begins. Ordered
        // blending requires a pass with its own input attachments.
        self.compiled.storage_window.is_empty()
            && self.compiled.ordered.is_none()
            && Arc::ptr_eq(&self.compiled, &next.compiled)
    }

    pub(crate) fn attachment_reads(&self) -> u8 {
        self.compiled.ordered.map_or(0, |ordered| ordered.reads)
    }
}
#[derive(Clone)]
pub(crate) struct ComputePipeline {
    pub(super) compiled: Arc<Compiled>,
}

/// Pipeline state that commands set, resolved at creation so `set_pipeline`
/// emits only what differs from the pass's previous pipeline. Every pipeline
/// of a device declares the same dynamic states, so state carries over.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Dynamic {
    cull: vk::CullModeFlags,
    front: vk::FrontFace,
    topology: vk::PrimitiveTopology,
    depth_test: bool,
    depth_write: bool,
    depth_compare: vk::CompareOp,
    stencil_test: bool,
    depth_bias: bool,
    stencil: [(vk::StencilOp, vk::StencilOp, vk::StencilOp, vk::CompareOp); 2],
    read_mask: u32,
    write_mask: u32,
}
impl Dynamic {
    fn new(desc: &RenderPipelineDesc) -> Self {
        let depth = desc.depth_stencil;
        let face = |f: StencilFace| {
            (
                stencil_op(f.fail),
                stencil_op(f.pass),
                stencil_op(f.depth_fail),
                resource::compare(f.compare),
            )
        };
        let keep = StencilFace {
            compare: Compare::Always,
            fail: StencilOp::Keep,
            depth_fail: StencilOp::Keep,
            pass: StencilOp::Keep,
        };
        let (front, back) = depth.and_then(|d| d.stencil).unwrap_or((keep, keep));
        Self {
            cull: cull(desc.primitive.cull),
            front: winding(desc.primitive.front_ccw),
            topology: topology(desc.primitive.topology),
            depth_test: depth.is_some(),
            depth_write: depth.is_some_and(|d| d.depth_write),
            depth_compare: resource::compare(depth.map_or(Compare::Always, |d| d.depth_compare)),
            stencil_test: depth.is_some_and(|d| d.stencil.is_some()),
            depth_bias: depth.is_some_and(|d| d.depth_bias),
            stencil: [face(front), face(back)],
            read_mask: depth.map_or(255, |d| d.stencil_read_mask as u32),
            write_mask: depth.map_or(255, |d| d.stencil_write_mask as u32),
        }
    }
    pub(super) fn emit(&self, context: &Context, command: vk::CommandBuffer, old: Option<&Self>) {
        macro_rules! changed {
            ($($field:ident),+) => { old.is_none_or(|o| $(o.$field != self.$field)||+) };
        }
        let device = &context.device;
        unsafe {
            if let Some(eds) = &context.eds {
                if old.is_none() {
                    (eds.primitive_restart)(command, vk::FALSE);
                    (eds.rasterizer_discard)(command, vk::FALSE);
                }
                if changed!(cull) {
                    (eds.cull)(command, self.cull);
                }
                if changed!(front) {
                    (eds.front)(command, self.front);
                }
                if changed!(topology) {
                    (eds.topology)(command, self.topology);
                }
                if changed!(depth_test) {
                    (eds.depth_test)(command, self.depth_test.into());
                }
                if changed!(depth_write) {
                    (eds.depth_write)(command, self.depth_write.into());
                }
                if changed!(depth_compare) {
                    (eds.depth_compare)(command, self.depth_compare);
                }
                if changed!(stencil_test) {
                    (eds.stencil_test)(command, self.stencil_test.into());
                }
                if changed!(depth_bias) {
                    (eds.depth_bias)(command, self.depth_bias.into());
                }
                if changed!(stencil) {
                    for (face, (fail, pass, depth_fail, compare)) in [
                        (vk::StencilFaceFlags::FRONT, self.stencil[0]),
                        (vk::StencilFaceFlags::BACK, self.stencil[1]),
                    ] {
                        (eds.stencil_op)(command, face, fail, pass, depth_fail, compare);
                    }
                }
            }
            if changed!(read_mask) {
                device.cmd_set_stencil_compare_mask(
                    command,
                    vk::StencilFaceFlags::FRONT_AND_BACK,
                    self.read_mask,
                );
            }
            if changed!(write_mask) {
                device.cmd_set_stencil_write_mask(
                    command,
                    vk::StencilFaceFlags::FRONT_AND_BACK,
                    self.write_mask,
                );
            }
        }
    }
}

fn exceeds_descriptor_limits(bindings: &[Binding], limits: &vk::PhysicalDeviceLimits) -> bool {
    let counts = |stage: Stages| {
        let mut counts = [0; 5];
        for binding in bindings.iter().filter(|b| b.stages.intersects(stage)) {
            let kind = match binding.kind {
                BindingKind::UniformBuffer => 0,
                BindingKind::SampledImage { .. } => 1,
                BindingKind::Sampler { .. } => 2,
                BindingKind::StorageImage { .. } => 3,
                BindingKind::StorageBuffer { .. } => 4,
            };
            counts[kind] += 1;
        }
        counts
    };
    let exceeds = |counts: [u32; 5], limits: [u32; 5]| {
        counts
            .into_iter()
            .zip(limits)
            .any(|(count, limit)| count > limit)
    };
    exceeds(
        counts(Stages::all()),
        [
            limits.max_descriptor_set_uniform_buffers,
            limits.max_descriptor_set_sampled_images,
            limits.max_descriptor_set_samplers,
            limits.max_descriptor_set_storage_images,
            limits.max_descriptor_set_storage_buffers,
        ],
    ) || [Stages::VERTEX, Stages::FRAGMENT, Stages::COMPUTE]
        .into_iter()
        .any(|stage| {
            let counts = counts(stage);
            exceeds(
                counts,
                [
                    limits.max_per_stage_descriptor_uniform_buffers,
                    limits.max_per_stage_descriptor_sampled_images,
                    limits.max_per_stage_descriptor_samplers,
                    limits.max_per_stage_descriptor_storage_images,
                    limits.max_per_stage_descriptor_storage_buffers,
                ],
            ) || counts.into_iter().sum::<u32>() - counts[2] > limits.max_per_stage_resources
        })
}

fn pack_storage(
    bindings: &mut Vec<Binding>,
    entries: &[&Entry],
    limits: &vk::PhysicalDeviceLimits,
) -> Vec<u32> {
    let total = bindings
        .iter()
        .filter(|b| matches!(b.kind, BindingKind::StorageBuffer { .. }))
        .count();
    let mut overflow = if total > limits.max_descriptor_set_storage_buffers as usize {
        Stages::all()
    } else {
        Stages::empty()
    };
    for stage in [Stages::VERTEX, Stages::FRAGMENT, Stages::COMPUTE] {
        let stage_bindings = bindings.iter().filter(|b| b.stages.contains(stage));
        let buffers = stage_bindings
            .clone()
            .filter(|b| matches!(b.kind, BindingKind::StorageBuffer { .. }));
        if buffers.count() > limits.max_per_stage_descriptor_storage_buffers as usize
            || stage_bindings
                .filter(|b| !matches!(b.kind, BindingKind::Sampler { .. }))
                .count()
                > limits.max_per_stage_resources as usize
        {
            overflow |= stage;
        }
    }
    if overflow.is_empty() {
        return Vec::new();
    }
    let mut stages = Stages::empty();
    let mut slots = Vec::new();
    bindings.retain(|b| {
        if b.stages.intersects(overflow)
            && b.kind == (BindingKind::StorageBuffer { writable: false })
            && entries
                .iter()
                .any(|e| e.shader.inner.window_register(b.slot))
        {
            stages |= b.stages;
            slots.push(b.slot);
            false
        } else {
            true
        }
    });
    if !slots.is_empty() {
        bindings.push(Binding {
            slot: binding::STORAGE_WINDOW,
            kind: BindingKind::StorageBuffer { writable: false },
            stages,
        });
    }
    slots
}

fn layouts(
    context: &Context,
    bindings: &[Binding],
    descriptors: &[(u32, vk::DescriptorType)],
    video: Option<&Arc<VideoPool>>,
    classic: bool,
    indexed_set: bool,
    ordered: Option<OrderedColor>,
) -> Result<(vk::PipelineLayout, vk::DescriptorSetLayout)> {
    let (mut sets, own) = if let Some(heap) = context.heap.as_ref().filter(|_| !classic) {
        let count = bindings
            .iter()
            .filter(|b| b.kind == BindingKind::UniformBuffer)
            .map(|b| b.slot + 1)
            .max()
            .unwrap_or(0);
        let mut sets = vec![heap.layout];
        sets.extend(std::iter::repeat_n(heap.uniform_layout, count as usize));
        (sets, vk::DescriptorSetLayout::null())
    } else {
        let native: Vec<_> = bindings
            .iter()
            .zip(descriptors)
            .map(|(b, &(number, ty))| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(number)
                    .descriptor_count(1)
                    .descriptor_type(ty)
                    .stage_flags(binding::stages(b.stages))
            })
            .collect();
        let flags = if indexed_set {
            vk::DescriptorSetLayoutCreateFlags::UPDATE_AFTER_BIND_POOL
        } else if !classic && context.caps.modern.contains(Modern::PUSH_DESCRIPTORS) {
            vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR
        } else {
            vk::DescriptorSetLayoutCreateFlags::empty()
        };
        let set = context.result("descriptor set layout", unsafe {
            context.device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default()
                    .flags(flags)
                    .bindings(&native),
                None,
            )
        })?;
        (vec![set], set)
    };
    if let Some(video) = video {
        let limit = unsafe {
            context
                .instance
                .get_physical_device_properties(context.physical)
        }
        .limits
        .max_bound_descriptor_sets;
        if sets.len() as u32 == limit {
            if own != vk::DescriptorSetLayout::null() {
                unsafe {
                    context.device.destroy_descriptor_set_layout(own, None);
                }
            }
            return Err(Error::Invalid(
                "video set exceeds descriptor-set limit".into(),
            ));
        }
        sets.push(video.resources.layout);
    }
    if let Some(ordered) = ordered {
        sets.push(ordered.layout);
    }
    let push = [vk::PushConstantRange {
        stage_flags: vk::ShaderStageFlags::ALL,
        offset: 0,
        size: context.caps.limits.push_constant_bytes,
    }];
    let mut info = vk::PipelineLayoutCreateInfo::default().set_layouts(&sets);
    if !classic && context.heap.is_some() || ordered.is_some() {
        info = info.push_constant_ranges(&push);
    }
    match context.result("pipeline layout", unsafe {
        context.device.create_pipeline_layout(&info, None)
    }) {
        Ok(layout) => Ok((layout, own)),
        Err(e) => {
            if own != vk::DescriptorSetLayout::null() {
                unsafe {
                    context.device.destroy_descriptor_set_layout(own, None);
                }
            }
            Err(e)
        }
    }
}
impl Device {
    pub(crate) fn pipeline_identity(&self, desc: &RenderPipelineDesc, slots: u8) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        RenderKey::new(desc, slots, self.caps().modern).hash(&mut hasher);
        if desc.sample_mask != u32::MAX {
            desc.sample_mask.hash(&mut hasher);
        }
        hasher.finish()
    }
    pub(crate) fn create_render_pipeline(
        &self,
        desc: &RenderPipelineDesc,
        slots: u8,
        cache: Option<&crate::pipeline::PipelineCache>,
    ) -> Result<crate::RenderPipeline> {
        self.render_pipeline(desc, slots, cache, None)
    }
    #[cfg(target_os = "android")]
    pub(crate) fn create_video_pipeline(
        &self,
        desc: &VideoPipelineDesc<'_>,
        cache: Option<&crate::pipeline::PipelineCache>,
    ) -> Result<crate::RenderPipeline> {
        if !Arc::ptr_eq(&self.0, &desc.pool.device.inner.0) {
            return Err(Error::Invalid(
                "video pool belongs to another device".into(),
            ));
        }
        let video = desc
            .pool
            .video
            .as_ref()
            .ok_or_else(|| Error::Unsupported("pool has no converted video sampler".into()))?;
        self.render_pipeline(
            desc.pipeline,
            dense_color_slots(desc.pipeline.colors.len()),
            cache,
            Some(video),
        )
    }
    fn render_pipeline(
        &self,
        desc: &RenderPipelineDesc,
        slots: u8,
        cache: Option<&crate::pipeline::PipelineCache>,
        video: Option<&Arc<VideoPool>>,
    ) -> Result<crate::RenderPipeline> {
        let mut key = RenderKey::new(desc, slots, self.caps().modern);
        key.video = video.map(|v| v.resources.layout.as_raw());
        let key = (key, desc.sample_mask);
        let reads = if desc.samples == 1
            && desc
                .fragment
                .as_ref()
                .is_some_and(|ps| ps.shader.inner.compact())
        {
            color_slots(slots)
                .zip(&desc.colors)
                .filter(|(_, color)| {
                    color.blend.is_some()
                        && self
                            .caps()
                            .format(color.format)
                            .contains(FormatCaps::ORDERED_BLEND)
                })
                .fold(0, |mask, (slot, _)| mask | 1 << slot)
        } else {
            0
        };
        let (cached, input_layout, render_pass) = {
            let mut pipelines = self.0.pipelines.lock().unwrap();
            if let Some(compiled) = pipelines.render.get(&key).and_then(Weak::upgrade) {
                (Some(compiled), None, None)
            } else {
                let input_layout = if reads != 0 {
                    Some(pipelines.input_layout(&self.0, reads)?)
                } else {
                    None
                };
                let render_pass =
                    if self.caps().modern.contains(Modern::DYNAMIC_RENDERING) && reads == 0 {
                        None
                    } else {
                        Some(pipelines.compatible_pass(&self.0, desc, slots, reads)?)
                    };
                (None, input_layout, render_pass)
            }
        };
        let compiled = match cached {
            Some(compiled) => compiled,
            None => {
                // VkPipelineCache is internally synchronized for pipeline creation
                // and reads; hold the mutex only for one-time lazy handle init.
                let cache_handle = match cache {
                    Some(c) => c.inner.0.lock().unwrap().handle(&self.0)?,
                    None => vk::PipelineCache::null(),
                };
                let entries: Vec<&Entry> = std::iter::once(&desc.vertex)
                    .chain(&desc.fragment)
                    .collect();
                let ordered = input_layout.map(|layout| (desc, slots, reads, layout));
                let mut compiled = self.compile(
                    &key.0.bindings,
                    &entries,
                    video,
                    ordered,
                    |layout, stages| {
                        self.compile_render(
                            desc,
                            (slots, reads),
                            layout,
                            stages,
                            cache_handle,
                            render_pass,
                        )
                    },
                )?;
                let mut pipelines = self.0.pipelines.lock().unwrap();
                if let Some(existing) = pipelines.render.get(&key).and_then(Weak::upgrade) {
                    drop(pipelines);
                    // SAFETY: this duplicate pipeline was never handed out or bound.
                    unsafe { compiled.destroy_unused() };
                    existing
                } else {
                    compiled.key = Some(PipelineKey::Render(Box::new(key.clone())));
                    let compiled = Arc::new(compiled);
                    pipelines.render.insert(key, Arc::downgrade(&compiled));
                    compiled
                }
            }
        };
        Ok(crate::RenderPipeline {
            inner: RenderPipeline {
                compiled,
                dynamic: Dynamic::new(desc),
            },
        })
    }
    pub(crate) fn create_compute_pipeline(
        &self,
        desc: &ComputePipelineDesc,
        cache: Option<&crate::pipeline::PipelineCache>,
    ) -> Result<crate::ComputePipeline> {
        let mut bindings = desc.bindings.clone();
        bindings.sort_by_key(|b| (binding::group(b.kind), b.slot));
        let key = ComputeKey(entry_key(&desc.entry), bindings);
        let cached = self
            .0
            .pipelines
            .lock()
            .unwrap()
            .compute
            .get(&key)
            .and_then(Weak::upgrade);
        let compiled = match cached {
            Some(compiled) => compiled,
            None => {
                let cache_handle = match cache {
                    Some(c) => c.inner.0.lock().unwrap().handle(&self.0)?,
                    None => vk::PipelineCache::null(),
                };
                let mut compiled =
                    self.compile(&key.1, &[&desc.entry], None, None, |layout, stages| {
                        let info = vk::ComputePipelineCreateInfo::default()
                            .stage(stages[0])
                            .layout(layout);
                        let created = unsafe {
                            self.0
                                .device
                                .create_compute_pipelines(cache_handle, &[info], None)
                        };
                        self.0.result(
                            &format!("compute pipeline: {}", desc.label),
                            created.map(|h| h[0]).map_err(|(_, error)| error),
                        )
                    })?;
                let mut pipelines = self.0.pipelines.lock().unwrap();
                if let Some(existing) = pipelines.compute.get(&key).and_then(Weak::upgrade) {
                    drop(pipelines);
                    // SAFETY: this duplicate pipeline was never handed out or bound.
                    unsafe { compiled.destroy_unused() };
                    existing
                } else {
                    compiled.key = Some(PipelineKey::Compute(key.clone()));
                    let compiled = Arc::new(compiled);
                    pipelines.compute.insert(key, Arc::downgrade(&compiled));
                    compiled
                }
            }
        };
        Ok(crate::ComputePipeline {
            inner: ComputePipeline { compiled },
        })
    }
    /// The push layout, shader stages and pipeline layout for `bindings`
    /// (sorted), then the driver pipeline from `build`.
    fn compile(
        &self,
        bindings: &[Binding],
        entries: &[&Entry],
        video: Option<&Arc<VideoPool>>,
        ordered: Option<(&RenderPipelineDesc, u8, u8, vk::DescriptorSetLayout)>,
        build: impl FnOnce(
            vk::PipelineLayout,
            &[vk::PipelineShaderStageCreateInfo<'_>],
        ) -> Result<vk::Pipeline>,
    ) -> Result<Compiled> {
        let push = self
            .0
            .heap
            .as_ref()
            .filter(|_| {
                !entries
                    .iter()
                    .any(|e| e.shader.inner.requires_storage_sets())
            })
            .filter(|_| {
                let slots = self
                    .0
                    .max_heap_uniform_slots
                    .saturating_sub(u32::from(video.is_some() || ordered.is_some()));
                bindings
                    .iter()
                    .all(|b| b.kind != BindingKind::UniformBuffer || b.slot < slots)
            })
            .and_then(|heap| {
                let mut strides = HashMap::new();
                for entry in entries {
                    for (&slot, &storage) in entry.shader.inner.storage_strides(entry.index) {
                        let shared = strides.entry(slot).or_insert(storage);
                        shared.query_length |= storage.query_length;
                    }
                }
                let bytes = self.0.caps.limits.push_constant_bytes;
                let bytes = if ordered.is_some() {
                    (bytes - 16) & !15
                } else {
                    bytes
                };
                binding::PushLayout::new(bindings, heap, bytes, &strides)
            });
        let heap = push.is_some();
        let push = push.unwrap_or_default();
        let mut bindings = bindings.to_vec();
        let ordered_layout = ordered.map(|(_, _, reads, layout)| {
            let uniforms = bindings
                .iter()
                .filter(|b| b.kind == BindingKind::UniformBuffer)
                .map(|b| b.slot + 1)
                .max()
                .unwrap_or(0);
            OrderedColor {
                reads,
                set: 1 + if heap { uniforms } else { 0 },
                layout,
                push_offset: if heap {
                    (self.0.caps.limits.push_constant_bytes - 16) & !15
                } else {
                    0
                },
            }
        });
        let blend = ordered
            .zip(ordered_layout)
            .map(
                |((desc, slots, reads, _), pass)| crate::shader::blend::AttachmentBlend {
                    colors: &desc.colors,
                    slots,
                    reads,
                    alpha_to_coverage: desc.alpha_to_coverage,
                    set: pass.set,
                    push_offset: pass.push_offset,
                },
            );
        let compact = entries.iter().all(|e| e.shader.inner.compact());
        let indexed_set = !heap
            && compact
            && self.0.heap.is_some()
            && exceeds_descriptor_limits(&bindings, &self.0.native_limits);
        let storage_window = if !heap && compact && !indexed_set {
            pack_storage(&mut bindings, entries, &self.0.native_limits)
        } else {
            Vec::new()
        };
        if compact
            && !heap
            && !indexed_set
            && exceeds_descriptor_limits(&bindings, &self.0.native_limits)
        {
            return Err(Error::Unsupported(
                "compact pipeline exceeds the device descriptor limits".into(),
            ));
        }
        let classic = !heap
            && (self.0.heap.is_some()
                || (self.0.caps.modern.contains(Modern::PUSH_DESCRIPTORS)
                    && bindings.len() as u32 > self.0.max_push_descriptors));
        // Compact IR lowers after both stages and the packed window are known.
        // Give it consecutive binding numbers so the driver need not allocate
        // layout entries for the gaps between the guest's register banks.
        let dense = compact && !heap;
        let mut descriptors: Vec<_> = bindings
            .iter()
            .enumerate()
            .map(|(index, b)| {
                let number = if dense {
                    index as u32
                } else {
                    b.slot * 4 + binding::group(b.kind)
                };
                (number, binding::descriptor(b.kind))
            })
            .collect();
        let mut dynamic_bindings = Vec::new();
        let cached_sets = classic || !self.0.caps.modern.contains(Modern::PUSH_DESCRIPTORS);
        if dense && !indexed_set && cached_sets {
            // Dynamic offsets let ring windows share a descriptor while retaining
            // each binding's range. Push and indexed layouts use ordinary types.
            let limits = &self.0.native_limits;
            let mut uniforms = limits.max_descriptor_set_uniform_buffers_dynamic;
            let mut storage = limits.max_descriptor_set_storage_buffers_dynamic;
            for (index, (_, ty)) in descriptors.iter_mut().enumerate() {
                match *ty {
                    vk::DescriptorType::UNIFORM_BUFFER if uniforms != 0 => {
                        *ty = vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC;
                        uniforms -= 1;
                    }
                    vk::DescriptorType::STORAGE_BUFFER if storage != 0 => {
                        *ty = vk::DescriptorType::STORAGE_BUFFER_DYNAMIC;
                        storage -= 1;
                    }
                    _ => continue,
                }
                dynamic_bindings.push(index);
            }
        }
        let video = video.map(|pool| {
            let set = if heap {
                1 + bindings
                    .iter()
                    .filter(|b| b.kind == BindingKind::UniformBuffer)
                    .map(|b| b.slot + 1)
                    .max()
                    .unwrap_or(0)
            } else {
                1
            };
            (set, pool.clone())
        });
        let modules = entries
            .iter()
            .map(|e| {
                e.shader.inner.stage(
                    e,
                    heap.then_some(&push),
                    video.as_ref().map(|v| v.0),
                    if dense { &bindings } else { &[] },
                    &storage_window,
                    blend,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let stages: Vec<_> = modules.iter().map(|m| m.info()).collect();
        let (layout, set_layout) = layouts(
            &self.0,
            &bindings,
            &descriptors,
            video.as_ref().map(|v| &v.1),
            classic,
            indexed_set,
            ordered_layout,
        )?;
        let handle = match build(layout, &stages) {
            Ok(handle) => handle,
            Err(error) => {
                unsafe {
                    self.0.device.destroy_pipeline_layout(layout, None);
                    if set_layout != vk::DescriptorSetLayout::null() {
                        self.0
                            .device
                            .destroy_descriptor_set_layout(set_layout, None);
                    }
                }
                return Err(error);
            }
        };
        let uniforms = bindings
            .iter()
            .filter(|b| b.kind == BindingKind::UniformBuffer)
            .fold(0, |mask, b| mask | 1 << b.slot);
        Ok(Compiled {
            key: None,
            handle,
            layout,
            set_layout,
            bindings,
            push,
            storage_window,
            classic,
            indexed_set,
            descriptors,
            dynamic_bindings,
            uniforms,
            ordered: ordered_layout,
            #[cfg(target_os = "android")]
            video,
            context: self.0.clone(),
        })
    }
    fn compile_render(
        &self,
        desc: &RenderPipelineDesc,
        (slots, reads): (u8, u8),
        layout: vk::PipelineLayout,
        stages: &[vk::PipelineShaderStageCreateInfo<'_>],
        cache: vk::PipelineCache,
        render_pass: Option<vk::RenderPass>,
    ) -> Result<vk::Pipeline> {
        let context = &self.0;
        let modern = self.caps().modern;
        let vertex = vk::PipelineVertexInputStateCreateInfo::default();
        let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(topology(desc.primitive.topology));
        let viewport = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .depth_clamp_enable(desc.primitive.unclipped_depth)
            .polygon_mode(if desc.primitive.wireframe {
                vk::PolygonMode::LINE
            } else {
                vk::PolygonMode::FILL
            })
            .cull_mode(cull(desc.primitive.cull))
            .front_face(winding(desc.primitive.front_ccw))
            .depth_bias_enable(desc.depth_stencil.is_some_and(|d| d.depth_bias))
            .line_width(1.0);
        let sample_mask = [desc.sample_mask, u32::MAX];
        let mut multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::from_raw(desc.samples))
            .alpha_to_coverage_enable(desc.alpha_to_coverage && reads & 1 == 0);
        if desc.sample_mask != u32::MAX {
            multisample = multisample.sample_mask(&sample_mask);
        }
        let mut depth = vk::PipelineDepthStencilStateCreateInfo::default();
        if let Some(d) = desc.depth_stencil {
            depth = depth
                .depth_test_enable(true)
                .depth_write_enable(d.depth_write)
                .depth_compare_op(resource::compare(d.depth_compare));
            if let Some((front, back)) = d.stencil {
                depth = depth
                    .stencil_test_enable(true)
                    .front(stencil(front, d))
                    .back(stencil(back, d));
            }
        }
        let mut attachments =
            vec![vk::PipelineColorBlendAttachmentState::default(); slot_count(slots)];
        let mut formats = vec![vk::Format::UNDEFINED; slot_count(slots)];
        for (slot, c) in color_slots(slots).zip(&desc.colors) {
            let mut attachment = vk::PipelineColorBlendAttachmentState::default()
                .color_write_mask(vk::ColorComponentFlags::from_raw(c.write_mask as u32));
            if let Some((rgb, alpha)) = c.blend.filter(|_| reads & (1 << slot) == 0) {
                attachment = attachment
                    .blend_enable(true)
                    .src_color_blend_factor(factor(rgb.src))
                    .dst_color_blend_factor(factor(rgb.dst))
                    .color_blend_op(blend_op(rgb.op))
                    .src_alpha_blend_factor(factor(alpha.src))
                    .dst_alpha_blend_factor(factor(alpha.dst))
                    .alpha_blend_op(blend_op(alpha.op));
            }
            attachments[slot] = attachment;
            formats[slot] = formats::vk(c.format);
        }
        let mut blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
        if reads != 0 {
            blend = blend.flags(
                vk::PipelineColorBlendStateCreateFlags::RASTERIZATION_ORDER_ATTACHMENT_ACCESS_EXT,
            );
        }
        let mut dynamic = vec![
            vk::DynamicState::VIEWPORT,
            vk::DynamicState::SCISSOR,
            vk::DynamicState::BLEND_CONSTANTS,
            vk::DynamicState::STENCIL_REFERENCE,
            vk::DynamicState::STENCIL_COMPARE_MASK,
            vk::DynamicState::STENCIL_WRITE_MASK,
            vk::DynamicState::DEPTH_BIAS,
        ];
        if modern.contains(Modern::EXTENDED_DYNAMIC_STATE) {
            dynamic.extend([
                vk::DynamicState::CULL_MODE,
                vk::DynamicState::FRONT_FACE,
                vk::DynamicState::PRIMITIVE_TOPOLOGY,
                vk::DynamicState::DEPTH_TEST_ENABLE,
                vk::DynamicState::DEPTH_WRITE_ENABLE,
                vk::DynamicState::DEPTH_COMPARE_OP,
                vk::DynamicState::STENCIL_TEST_ENABLE,
                vk::DynamicState::STENCIL_OP,
                vk::DynamicState::DEPTH_BIAS_ENABLE,
                vk::DynamicState::PRIMITIVE_RESTART_ENABLE,
                vk::DynamicState::RASTERIZER_DISCARD_ENABLE,
            ]);
        }
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
        let mut rendering =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
        if let Some(d) = desc.depth_stencil {
            if d.format.has_depth() {
                rendering = rendering.depth_attachment_format(formats::vk(d.format));
            }
            if d.format.has_stencil() {
                rendering = rendering.stencil_attachment_format(formats::vk(d.format));
            }
        }
        let mut info = vk::GraphicsPipelineCreateInfo::default()
            .stages(stages)
            .vertex_input_state(&vertex)
            .input_assembly_state(&assembly)
            .viewport_state(&viewport)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .depth_stencil_state(&depth)
            .color_blend_state(&blend)
            .dynamic_state(&dynamic)
            .layout(layout);
        if let Some(pass) = render_pass {
            info = info.render_pass(pass);
        } else {
            info = info.push_next(&mut rendering);
        }
        let created = unsafe {
            context
                .device
                .create_graphics_pipelines(cache, &[info], None)
        };
        context.result(
            &format!("graphics pipeline: {}", desc.label),
            created.map(|h| h[0]).map_err(|(_, error)| error),
        )
    }
}
pub(super) fn topology(t: Topology) -> vk::PrimitiveTopology {
    match t {
        Topology::Points => vk::PrimitiveTopology::POINT_LIST,
        Topology::Lines => vk::PrimitiveTopology::LINE_LIST,
        Topology::LineStrip => vk::PrimitiveTopology::LINE_STRIP,
        Topology::Triangles => vk::PrimitiveTopology::TRIANGLE_LIST,
        Topology::TriangleStrip => vk::PrimitiveTopology::TRIANGLE_STRIP,
    }
}
pub(super) fn cull(c: Cull) -> vk::CullModeFlags {
    match c {
        Cull::None => vk::CullModeFlags::NONE,
        Cull::Front => vk::CullModeFlags::FRONT,
        Cull::Back => vk::CullModeFlags::BACK,
    }
}
pub(super) fn winding(ccw: bool) -> vk::FrontFace {
    if ccw {
        vk::FrontFace::COUNTER_CLOCKWISE
    } else {
        vk::FrontFace::CLOCKWISE
    }
}
fn factor(f: Factor) -> vk::BlendFactor {
    match f {
        Factor::Zero => vk::BlendFactor::ZERO,
        Factor::One => vk::BlendFactor::ONE,
        Factor::Src => vk::BlendFactor::SRC_COLOR,
        Factor::OneMinusSrc => vk::BlendFactor::ONE_MINUS_SRC_COLOR,
        Factor::SrcAlpha => vk::BlendFactor::SRC_ALPHA,
        Factor::OneMinusSrcAlpha => vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
        Factor::Dst => vk::BlendFactor::DST_COLOR,
        Factor::OneMinusDst => vk::BlendFactor::ONE_MINUS_DST_COLOR,
        Factor::DstAlpha => vk::BlendFactor::DST_ALPHA,
        Factor::OneMinusDstAlpha => vk::BlendFactor::ONE_MINUS_DST_ALPHA,
        Factor::SrcAlphaSaturated => vk::BlendFactor::SRC_ALPHA_SATURATE,
        Factor::Constant => vk::BlendFactor::CONSTANT_COLOR,
        Factor::OneMinusConstant => vk::BlendFactor::ONE_MINUS_CONSTANT_COLOR,
        Factor::Src1 => vk::BlendFactor::SRC1_COLOR,
        Factor::OneMinusSrc1 => vk::BlendFactor::ONE_MINUS_SRC1_COLOR,
        Factor::Src1Alpha => vk::BlendFactor::SRC1_ALPHA,
        Factor::OneMinusSrc1Alpha => vk::BlendFactor::ONE_MINUS_SRC1_ALPHA,
    }
}
fn blend_op(op: BlendOp) -> vk::BlendOp {
    match op {
        BlendOp::Add => vk::BlendOp::ADD,
        BlendOp::Subtract => vk::BlendOp::SUBTRACT,
        BlendOp::ReverseSubtract => vk::BlendOp::REVERSE_SUBTRACT,
        BlendOp::Min => vk::BlendOp::MIN,
        BlendOp::Max => vk::BlendOp::MAX,
    }
}
pub(super) fn stencil_op(op: StencilOp) -> vk::StencilOp {
    match op {
        StencilOp::Keep => vk::StencilOp::KEEP,
        StencilOp::Zero => vk::StencilOp::ZERO,
        StencilOp::Replace => vk::StencilOp::REPLACE,
        StencilOp::IncrementClamp => vk::StencilOp::INCREMENT_AND_CLAMP,
        StencilOp::DecrementClamp => vk::StencilOp::DECREMENT_AND_CLAMP,
        StencilOp::Invert => vk::StencilOp::INVERT,
        StencilOp::IncrementWrap => vk::StencilOp::INCREMENT_AND_WRAP,
        StencilOp::DecrementWrap => vk::StencilOp::DECREMENT_AND_WRAP,
    }
}
fn stencil(f: StencilFace, d: DepthStencil) -> vk::StencilOpState {
    vk::StencilOpState::default()
        .fail_op(stencil_op(f.fail))
        .pass_op(stencil_op(f.pass))
        .depth_fail_op(stencil_op(f.depth_fail))
        .compare_op(resource::compare(f.compare))
        .compare_mask(d.stencil_read_mask as u32)
        .write_mask(d.stencil_write_mask as u32)
}

#[derive(Clone)]
pub(crate) struct PipelineCache(Arc<Mutex<CacheState>>);
struct CacheState {
    data: Vec<u8>,
    device: Option<(Arc<Context>, vk::PipelineCache)>,
}
impl PipelineCache {
    pub(crate) fn load(data: &[u8]) -> crate::pipeline::PipelineCache {
        crate::pipeline::PipelineCache {
            inner: Self(Arc::new(Mutex::new(CacheState {
                data: data.to_vec(),
                device: None,
            }))),
        }
    }
    pub(crate) fn serialize(&self) -> Result<Vec<u8>> {
        let (context, handle) = {
            let state = self.0.lock().unwrap();
            let Some((context, handle)) = &state.device else {
                return Ok(state.data.clone());
            };
            (context.clone(), *handle)
        };
        let mut data = context.cache_prefix.to_vec();
        data.extend(context.result("pipeline cache data", unsafe {
            context.device.get_pipeline_cache_data(handle)
        })?);
        Ok(data)
    }
}
fn cache_data<'a>(data: &'a [u8], prefix: &[u8; 28]) -> Option<&'a [u8]> {
    if data.get(..28)? != prefix {
        return None;
    }
    let native = data.get(28..)?;
    let read = |offset| {
        native
            .get(offset..offset + 4)
            .map(|v| u32::from_le_bytes(v.try_into().unwrap()))
    };
    let size = read(0)? as usize;
    if size != 32
        || native.len() < size
        || read(4)? != 1
        || read(8)? != u32::from_le_bytes(prefix[16..20].try_into().unwrap())
        || read(12)? != u32::from_le_bytes(prefix[20..24].try_into().unwrap())
        || native.get(16..32)? != &prefix[..16]
    {
        return None;
    }
    Some(native)
}
impl CacheState {
    fn handle(&mut self, context: &Arc<Context>) -> Result<vk::PipelineCache> {
        if let Some((owner, handle)) = &self.device {
            if Arc::ptr_eq(owner, context) {
                return Ok(*handle);
            }
            return Err(Error::Invalid(
                "pipeline cache belongs to another device".into(),
            ));
        }
        let data = cache_data(&self.data, &context.cache_prefix).unwrap_or(&[]);
        let raw = unsafe {
            context.device.create_pipeline_cache(
                &vk::PipelineCacheCreateInfo::default().initial_data(data),
                None,
            )
        };
        let handle = match raw {
            Ok(handle) => handle,
            Err(
                error @ (vk::Result::ERROR_OUT_OF_HOST_MEMORY
                | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY),
            ) => {
                return Err(context
                    .result::<()>("pipeline cache", Err(error))
                    .unwrap_err());
            }
            Err(_) if !data.is_empty() => context.result("pipeline cache", unsafe {
                context
                    .device
                    .create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None)
            })?,
            Err(error) => {
                return Err(context
                    .result::<()>("pipeline cache", Err(error))
                    .unwrap_err());
            }
        };
        self.data.clear();
        self.device = Some((context.clone(), handle));
        Ok(handle)
    }
}
impl Drop for CacheState {
    fn drop(&mut self) {
        if let Some((context, handle)) = &self.device {
            unsafe {
                context.device.destroy_pipeline_cache(*handle, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: GFX-CACHE-8
    #[test]
    fn cache_prefix_and_native_header_are_checked_before_driver_use() {
        let mut prefix = [7; 28];
        prefix[16..20].copy_from_slice(&17u32.to_le_bytes());
        prefix[20..24].copy_from_slice(&19u32.to_le_bytes());
        let mut data = prefix.to_vec();
        for value in [32u32, 1, 17, 19] {
            data.extend(value.to_le_bytes());
        }
        data.extend(&prefix[..16]);
        assert_eq!(cache_data(&data, &prefix), Some(&data[28..]));
        for end in 0..data.len() {
            assert!(cache_data(&data[..end], &prefix).is_none());
        }
        for index in 0..data.len() {
            let mut corrupt = data.clone();
            corrupt[index] ^= 1;
            assert!(cache_data(&corrupt, &prefix).is_none());
        }
    }
}
