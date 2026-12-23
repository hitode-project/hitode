use super::pipeline::Compiled;
use super::*;
use arrayvec::ArrayVec;
use ash::vk::Handle;

pub(super) fn group(kind: BindingKind) -> u32 {
    match kind {
        BindingKind::UniformBuffer => 0,
        BindingKind::SampledImage { .. } => 1,
        BindingKind::Sampler { .. } => 2,
        BindingKind::StorageImage { .. } | BindingKind::StorageBuffer { .. } => 3,
    }
}
/// Read-only layouts keep framebuffer compression on tilers that drop it in
/// `GENERAL`; storage images stay in `GENERAL`.
pub(super) fn sampled_layout(format: Format, usage: Usage) -> vk::ImageLayout {
    if format.has_depth() && usage.contains(Usage::DEPTH_STENCIL) {
        vk::ImageLayout::DEPTH_STENCIL_READ_ONLY_OPTIMAL
    } else {
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
    }
}
pub(super) fn descriptor(kind: BindingKind) -> vk::DescriptorType {
    match kind {
        BindingKind::UniformBuffer => vk::DescriptorType::UNIFORM_BUFFER,
        BindingKind::SampledImage { .. } => vk::DescriptorType::SAMPLED_IMAGE,
        BindingKind::Sampler { .. } => vk::DescriptorType::SAMPLER,
        BindingKind::StorageImage { .. } => vk::DescriptorType::STORAGE_IMAGE,
        BindingKind::StorageBuffer { .. } => vk::DescriptorType::STORAGE_BUFFER,
    }
}
pub(super) fn stages(stages: Stages) -> vk::ShaderStageFlags {
    let mut flags = vk::ShaderStageFlags::empty();
    for (public, native) in [
        (Stages::VERTEX, vk::ShaderStageFlags::VERTEX),
        (Stages::FRAGMENT, vk::ShaderStageFlags::FRAGMENT),
        (Stages::COMPUTE, vk::ShaderStageFlags::COMPUTE),
    ] {
        if stages.contains(public) {
            flags |= native;
        }
    }
    flags
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct StorageLayout {
    pub stride: u32,
    pub header: u32,
    pub query_length: bool,
}

/// Where a heap binding's index, and a storage buffer's element offset, live
/// in the push block. Resolved once per compiled pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Field {
    pub(super) word: u32,
    pub(super) shift: u32,
    pub(super) mask: u32,
    /// Push word for the element offset and the shader's array layout.
    pub(super) storage: Option<(u32, StorageLayout)>,
}
/// Heap indices share words when they fit in 16 bits. Each storage offset
/// has its own full word, followed by the element count for compact shaders
/// that query it. Register numbers do not consume gaps.
#[derive(Default, Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct PushLayout {
    /// By group, indexed by slot.
    fields: [Vec<Option<Field>>; 4],
    pub(super) words: usize,
}
impl PushLayout {
    /// `bindings` sorted by `(group, slot)`; `strides` are the storage array
    /// layouts the shaders declare, by slot.
    pub(super) fn new(
        bindings: &[Binding],
        heap: &Heap,
        bytes: u32,
        strides: &HashMap<u32, StorageLayout>,
    ) -> Option<Self> {
        let mut layout = Self::default();
        let mut half = None;
        for binding in bindings {
            let group = group(binding.kind);
            if group == 0 {
                continue;
            }
            let kind = match binding.kind {
                BindingKind::SampledImage { .. } => 0,
                BindingKind::Sampler { .. } => 1,
                BindingKind::StorageImage { .. } => 2,
                _ => 3,
            };
            let packed = heap.counts[kind] <= 65536;
            let (word, shift) = if packed && let Some(word) = half.take() {
                (word, 16)
            } else {
                let word = layout.words as u32;
                layout.words += 1;
                if packed {
                    half = Some(word);
                }
                (word, 0)
            };
            let fields = &mut layout.fields[group as usize];
            let slot = binding.slot as usize;
            if fields.len() <= slot {
                fields.resize(slot + 1, None);
            }
            fields[slot] = Some(Field {
                word,
                shift,
                mask: if packed { 65535 } else { u32::MAX },
                storage: None,
            });
        }
        for binding in bindings {
            if matches!(binding.kind, BindingKind::StorageBuffer { .. })
                && let Some(&storage) = strides.get(&binding.slot)
            {
                let field = layout.fields[3][binding.slot as usize].as_mut().unwrap();
                field.storage = Some((layout.words as u32, storage));
                layout.words += 1 + usize::from(storage.query_length);
            }
        }
        (layout.words * 4 <= bytes as usize).then_some(layout)
    }
    pub(super) fn field(&self, group: u32, slot: u32) -> Option<&Field> {
        self.fields[group as usize].get(slot as usize)?.as_ref()
    }
}

/// Heap entries per kind. Sampled images follow guest content, so they take
/// the most a 16-bit packed index addresses; samplers, storage images and
/// storage buffers are host-owned and few.
const CAPACITY: [u32; 4] = [65536, 1024, 1024, 1024];
// Copy-only buffers can outlive their submission in a staging pool. Their
// optional descriptors may only use headroom above the regular heap.
const COPY_SLOTS: u32 = 64;

pub(super) struct Heap {
    device: ash::Device,
    pub(super) counts: [u32; 4],
    pub(super) layout: vk::DescriptorSetLayout,
    pub(super) uniform_layout: vk::DescriptorSetLayout,
    pub(super) set: vk::DescriptorSet,
    pool: vk::DescriptorPool,
    uniforms: vk::DescriptorPool,
    state: Mutex<HeapState>,
}
struct HeapState {
    free: [Vec<u32>; 4],
    copies: Vec<u32>,
}
impl Heap {
    pub(super) fn new(
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        device: &ash::Device,
        shader_copies: bool,
    ) -> Result<Self> {
        let mut indexing = vk::PhysicalDeviceDescriptorIndexingProperties::default();
        unsafe {
            instance.get_physical_device_properties2(
                physical,
                &mut vk::PhysicalDeviceProperties2::default().push_next(&mut indexing),
            );
        }
        let limits = [
            indexing
                .max_descriptor_set_update_after_bind_sampled_images
                .min(indexing.max_per_stage_descriptor_update_after_bind_sampled_images),
            indexing
                .max_descriptor_set_update_after_bind_samplers
                .min(indexing.max_per_stage_descriptor_update_after_bind_samplers),
            indexing
                .max_descriptor_set_update_after_bind_storage_images
                .min(indexing.max_per_stage_descriptor_update_after_bind_storage_images),
            indexing
                .max_descriptor_set_update_after_bind_storage_buffers
                .min(indexing.max_per_stage_descriptor_update_after_bind_storage_buffers),
        ];
        let per_kind = indexing.max_per_stage_update_after_bind_resources / 4;
        let regular: [u32; 4] =
            std::array::from_fn(|kind| limits[kind].min(CAPACITY[kind]).min(per_kind));
        let mut counts = regular;
        if shader_copies {
            let spare = indexing
                .max_update_after_bind_descriptors_in_all_pools
                .saturating_sub(regular.iter().sum());
            counts[3] = (regular[3] + COPY_SLOTS.min(spare))
                .min(limits[3])
                .min(per_kind);
        }
        let kinds = [
            vk::DescriptorType::SAMPLED_IMAGE,
            vk::DescriptorType::SAMPLER,
            vk::DescriptorType::STORAGE_IMAGE,
            vk::DescriptorType::STORAGE_BUFFER,
        ];
        let bindings: Vec<_> = kinds
            .iter()
            .enumerate()
            .map(|(i, &kind)| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(i as u32)
                    .descriptor_type(kind)
                    .descriptor_count(counts[i])
                    .stage_flags(vk::ShaderStageFlags::ALL)
            })
            .collect();
        let flags = [vk::DescriptorBindingFlags::UPDATE_AFTER_BIND
            | vk::DescriptorBindingFlags::PARTIALLY_BOUND
            | vk::DescriptorBindingFlags::UPDATE_UNUSED_WHILE_PENDING; 4];
        let mut flags_info =
            vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&flags);
        let mut heap = Self {
            device: device.clone(),
            counts,
            layout: vk::DescriptorSetLayout::null(),
            uniform_layout: vk::DescriptorSetLayout::null(),
            set: vk::DescriptorSet::null(),
            pool: vk::DescriptorPool::null(),
            uniforms: vk::DescriptorPool::null(),
            state: Mutex::new(HeapState {
                free: regular.map(|n| (0..n).rev().collect()),
                copies: (regular[3]..counts[3]).rev().collect(),
            }),
        };
        unsafe {
            heap.layout = device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default()
                        .flags(vk::DescriptorSetLayoutCreateFlags::UPDATE_AFTER_BIND_POOL)
                        .bindings(&bindings)
                        .push_next(&mut flags_info),
                    None,
                )
                .map_err(|e| vk_error_at(e, "heap layout"))?;
            let sizes: Vec<_> = kinds
                .iter()
                .enumerate()
                .map(|(i, &ty)| vk::DescriptorPoolSize {
                    ty,
                    descriptor_count: counts[i],
                })
                .collect();
            heap.pool = device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .flags(vk::DescriptorPoolCreateFlags::UPDATE_AFTER_BIND)
                        .max_sets(1)
                        .pool_sizes(&sizes),
                    None,
                )
                .map_err(|e| vk_error_at(e, "heap pool"))?;
            heap.set = device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(heap.pool)
                        .set_layouts(&[heap.layout]),
                )
                .map_err(|e| vk_error_at(e, "heap set"))?[0];
            // Uniforms use one dynamic descriptor written once per buffer/block size.
            // Separate uniform sets let offsets change without descriptor allocation or
            // updates; descriptor indexing forbids dynamic descriptors in the heap.
            heap.uniform_layout = device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                        vk::DescriptorSetLayoutBinding::default()
                            .binding(0)
                            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                            .descriptor_count(1)
                            .stage_flags(vk::ShaderStageFlags::ALL),
                    ]),
                    None,
                )
                .map_err(|e| vk_error_at(e, "uniform layout"))?;
            heap.uniforms = device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                        .max_sets(4096)
                        .pool_sizes(&[vk::DescriptorPoolSize {
                            ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC,
                            descriptor_count: 4096,
                        }]),
                    None,
                )
                .map_err(|e| vk_error_at(e, "uniform pool"))?;
            Ok(heap)
        }
    }
    #[cfg(test)]
    pub(super) fn used(&self, kind: usize) -> usize {
        let state = self.state.lock().unwrap();
        let copies = if kind == 3 { state.copies.len() } else { 0 };
        self.counts[kind] as usize - state.free[kind].len() - copies
    }
    pub(super) fn insert(
        &self,
        context: &Context,
        kind: usize,
        buffer: Option<vk::DescriptorBufferInfo>,
        image: Option<vk::DescriptorImageInfo>,
    ) -> Result<u32> {
        self.try_insert(context, kind, buffer, image, false)
            .ok_or_else(|| Error::OutOfMemory(Some("bindless heap".into())))
    }
    pub(super) fn try_insert(
        &self,
        context: &Context,
        kind: usize,
        buffer: Option<vk::DescriptorBufferInfo>,
        image: Option<vk::DescriptorImageInfo>,
        optional: bool,
    ) -> Option<u32> {
        let mut state = self.state.lock().unwrap();
        let index = if optional {
            state.copies.pop()?
        } else {
            state.free[kind].pop()?
        };
        let mut write = vk::WriteDescriptorSet::default()
            .dst_set(self.set)
            .dst_binding(kind as u32)
            .dst_array_element(index)
            .descriptor_type(
                [
                    vk::DescriptorType::SAMPLED_IMAGE,
                    vk::DescriptorType::SAMPLER,
                    vk::DescriptorType::STORAGE_IMAGE,
                    vk::DescriptorType::STORAGE_BUFFER,
                ][kind],
            );
        let buffers = buffer.into_iter().collect::<Vec<_>>();
        let images = image.into_iter().collect::<Vec<_>>();
        if !buffers.is_empty() {
            write = write.buffer_info(&buffers);
        } else {
            write = write.image_info(&images);
        }
        unsafe {
            context.update_descriptor_sets(&[write]);
        }
        Some(index)
    }
    pub(super) fn free(&self, kind: usize, index: u32) {
        let mut state = self.state.lock().unwrap();
        if kind == 3 && index >= CAPACITY[3] {
            state.copies.push(index);
        } else {
            state.free[kind].push(index);
        }
    }
    /// Restores ascending allocation order (`0, 1, 2, ...`) once startup
    /// canaries have reaped every temporary descriptor.
    pub(super) fn reset_free_order(&self) {
        let mut state = self.state.lock().unwrap();
        let copies = state.copies.len();
        state.copies.sort_unstable_by(|a, b| b.cmp(a));
        for (kind, list) in state.free.iter_mut().enumerate() {
            let total = list.len() + if kind == 3 { copies } else { 0 };
            debug_assert_eq!(total, self.counts[kind] as usize);
            let tail = list.len().saturating_sub(8);
            list[tail..].sort_unstable_by(|a, b| b.cmp(a));
        }
    }
    pub(super) fn uniform(
        &self,
        context: &Context,
        buffer: vk::Buffer,
        size: u64,
    ) -> Result<vk::DescriptorSet> {
        let _lock = self.state.lock().unwrap();
        let set = context.result("uniform descriptor set", unsafe {
            context.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.uniforms)
                    .set_layouts(&[self.uniform_layout]),
            )
        })?[0];
        let info = [vk::DescriptorBufferInfo::default()
            .buffer(buffer)
            .range(size)];
        unsafe {
            context.update_descriptor_sets(&[vk::WriteDescriptorSet::default()
                .dst_set(set)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .buffer_info(&info)]);
        }
        Ok(set)
    }
    pub(super) fn free_uniform(&self, context: &Context, set: vk::DescriptorSet) {
        let _lock = self.state.lock().unwrap();
        unsafe {
            let _ = context.device.free_descriptor_sets(self.uniforms, &[set]);
        }
    }
}
impl Drop for Heap {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_descriptor_pool(self.uniforms, None);
            self.device
                .destroy_descriptor_set_layout(self.uniform_layout, None);
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device.destroy_descriptor_set_layout(self.layout, None);
        }
    }
}

/// One bound resource: the descriptor the fallback tiers write and the heap
/// index and offset the bindless tier pushes. A zero handle is unbound.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(super) struct Bound {
    handle: u64,
    offset: u64,
    size: u64,
    layout: i32,
    index: u32,
}
impl Bound {
    fn buffer_info(&self) -> vk::DescriptorBufferInfo {
        vk::DescriptorBufferInfo::default()
            .buffer(vk::Buffer::from_raw(self.handle))
            .offset(self.offset)
            .range(self.size)
    }
    fn image_info(&self, kind: BindingKind) -> vk::DescriptorImageInfo {
        if matches!(kind, BindingKind::Sampler { .. }) {
            return vk::DescriptorImageInfo::default().sampler(vk::Sampler::from_raw(self.handle));
        }
        vk::DescriptorImageInfo::default()
            .image_view(vk::ImageView::from_raw(self.handle))
            .image_layout(vk::ImageLayout::from_raw(self.layout))
    }
}

pub(super) fn bind_input_attachments(
    encoder: &mut Encoder,
    layout: vk::PipelineLayout,
    ordered: super::pipeline::OrderedColor,
    views: &[vk::ImageView; 8],
    constant: [f32; 4],
) -> Result<()> {
    let mut key = ArrayVec::<Bound, 9>::new();
    key.push(Bound {
        handle: ordered.layout.as_raw(),
        ..Bound::default()
    });
    key.extend(color_slots(ordered.reads).map(|slot| Bound {
        handle: views[slot].as_raw(),
        ..Bound::default()
    }));
    let (set, fresh) = encoder.descriptor_set(ordered.layout, &key, false)?;
    let device = &encoder.shared.context.device;
    unsafe {
        if fresh {
            let images: ArrayVec<_, 8> = color_slots(ordered.reads)
                .map(|slot| {
                    vk::DescriptorImageInfo::default()
                        .image_view(views[slot])
                        .image_layout(vk::ImageLayout::GENERAL)
                })
                .collect();
            let writes: ArrayVec<_, 8> = color_slots(ordered.reads)
                .zip(&images)
                .map(|(slot, info)| {
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(slot as u32)
                        .descriptor_type(vk::DescriptorType::INPUT_ATTACHMENT)
                        .image_info(std::slice::from_ref(info))
                })
                .collect();
            encoder.shared.context.update_descriptor_sets(&writes);
        }
        device.cmd_bind_descriptor_sets(
            encoder.command,
            vk::PipelineBindPoint::GRAPHICS,
            layout,
            ordered.set,
            &[set],
            &[],
        );
        let bytes = constant.map(f32::to_ne_bytes);
        device.cmd_push_constants(
            encoder.command,
            layout,
            vk::ShaderStageFlags::ALL,
            ordered.push_offset,
            bytes.as_flattened(),
        );
    }
    Ok(())
}

/// Bindings of one pass. Slots persist across pipelines, as D3D registers
/// do. `bind` and `flush` hash nothing, clone nothing and lock only when a
/// slot changes to a resource that needs a layout transition or a new
/// uniform descriptor.
#[derive(Default)]
pub(super) struct Bindings {
    /// By group, indexed by slot.
    slots: [Vec<Bound>; 4],
    /// The pipeline layout `push` follows.
    layout: vk::PipelineLayout,
    // Bindless tier.
    heap_bound: bool,
    push: Vec<u32>,
    push_dirty: (usize, usize),
    uniform_sets: Vec<vk::DescriptorSet>,
    uniform_dirty: u64,
    // Push-descriptor and cached-set tiers.
    dirty: [[u128; 4]; 4],
    changed: bool,
    pushed_layout: vk::PipelineLayout,
    values: Vec<Bound>,
    dynamic_offsets: Vec<u32>,
}
/// The portable group-3 slot after both compact storage register ranges.
pub(super) const STORAGE_WINDOW: u32 = 2 * crate::pipeline::VERTEX_BINDING_BASES[3];
const CLEAN: (usize, usize) = (usize::MAX, 0);
impl Bindings {
    pub(super) fn clear(&mut self) {
        for slots in &mut self.slots {
            slots.clear();
        }
        self.layout = vk::PipelineLayout::null();
        self.heap_bound = false;
        self.push.clear();
        self.push_dirty = (0, 0);
        self.uniform_sets.clear();
        self.uniform_dirty = 0;
        self.dirty = [[0; 4]; 4];
        self.changed = false;
        self.pushed_layout = vk::PipelineLayout::null();
        self.values.clear();
    }
    pub(super) fn pipeline(&mut self, compiled: &Compiled) {
        if self.layout == compiled.layout {
            return;
        }
        self.layout = compiled.layout;
        self.changed = true;
        self.push.clear();
        self.push.resize(compiled.push.words, 0);
        for binding in &compiled.bindings {
            let group = group(binding.kind);
            let bound = self.slots[group as usize]
                .get(binding.slot as usize)
                .copied();
            if let (Some(field), Some(bound)) = (compiled.push.field(group, binding.slot), bound) {
                self.encode(field, &bound);
            }
        }
        self.push_dirty = (0, self.push.len());
    }
    fn set_word(&mut self, word: usize, value: u32) {
        if self.push[word] != value {
            self.push[word] = value;
            self.push_dirty = (self.push_dirty.0.min(word), self.push_dirty.1.max(word + 1));
        }
    }
    fn encode(&mut self, field: &Field, bound: &Bound) {
        debug_assert!(bound.index <= field.mask);
        let word = field.word as usize;
        self.set_word(
            word,
            (self.push[word] & !(field.mask << field.shift)) | (bound.index << field.shift),
        );
        if let Some((word, storage)) = field.storage {
            let word = word as usize;
            let stride = u64::from(storage.stride);
            debug_assert!(
                bound.offset.is_multiple_of(stride),
                "storage offset {} is not a multiple of the array stride {stride}",
                bound.offset
            );
            debug_assert!(
                bound.offset == 0 || storage.header == 0,
                "storage offset {} on a struct whose members precede its array",
                bound.offset
            );
            self.set_word(word, (bound.offset / stride) as u32);
            if storage.query_length {
                let bytes = bound.size.saturating_sub(u64::from(storage.header));
                self.set_word(word + 1, (bytes / stride) as u32);
            }
        }
    }
    pub(super) fn bind(
        &mut self,
        encoder: &mut Encoder,
        compiled: Option<&Compiled>,
        slot: u32,
        resource: Bind<'_>,
        mut preamble: impl FnMut(&mut Encoder) -> Option<vk::CommandBuffer>,
    ) {
        if !encoder.ready() {
            return;
        }
        let (group, bound) = match resource {
            Bind::Uniform(slice) | Bind::StorageBuffer(slice) => {
                let core = &slice.buffer.inner.0;
                let storage = matches!(resource, Bind::StorageBuffer(_));
                debug_assert!(slice.offset.is_multiple_of(u64::from(if storage {
                    encoder.shared.context.caps.limits.storage_offset_alignment
                } else {
                    encoder.shared.context.caps.limits.uniform_offset_alignment
                })));
                (
                    if storage { 3 } else { 0 },
                    Bound {
                        handle: core.handle.as_raw(),
                        offset: slice.offset,
                        size: slice.size,
                        layout: 0,
                        index: if storage {
                            match core.storage_index() {
                                Ok(index) => index,
                                Err(error) => {
                                    encoder.error = Some(error);
                                    return;
                                }
                            }
                        } else {
                            0
                        },
                    },
                )
            }
            Bind::Sampled(view) | Bind::StorageImage(view) => {
                let sampled = matches!(resource, Bind::Sampled(_));
                let core = &view.inner.0;
                debug_assert!(
                    !sampled || view.image().inner.core.conversion.is_none(),
                    "YCbCr images need a combined immutable sampler"
                );
                let layout = if sampled {
                    sampled_layout(core.format, view.image().desc().usage)
                } else {
                    vk::ImageLayout::GENERAL
                };
                let index = if sampled {
                    match core.sampled_index() {
                        Ok(index) => index,
                        Err(error) => {
                            encoder.error = Some(error);
                            return;
                        }
                    }
                } else {
                    core.storage.unwrap_or(0)
                };
                (
                    if sampled { 1 } else { 3 },
                    Bound {
                        handle: core.handle.as_raw(),
                        offset: 0,
                        size: 0,
                        layout: layout.as_raw(),
                        index,
                    },
                )
            }
            Bind::Sampler(sampler) => (
                2,
                Bound {
                    handle: sampler.inner.0.handle.as_raw(),
                    index: sampler.inner.0.index.unwrap_or(0),
                    ..Bound::default()
                },
            ),
        };
        debug_assert!(slot <= STORAGE_WINDOW, "slot {slot}");
        let slots = &mut self.slots[group as usize];
        if slots.len() <= slot as usize {
            slots.resize(slot as usize + 1, Bound::default());
        }
        let old = std::mem::replace(&mut slots[slot as usize], bound);
        if old == bound {
            return;
        }
        if let Bind::Sampled(view) | Bind::StorageImage(view) = resource {
            let layout = vk::ImageLayout::from_raw(bound.layout);
            let desc = &view.inner.0.desc;
            let core = &view.image().inner.core;
            let states = core.states.lock().unwrap();
            let stale = desc.layers.clone().any(|layer| {
                desc.mips
                    .clone()
                    .any(|mip| states[(layer * core.desc.mips + mip) as usize].layout != layout)
            });
            drop(states);
            let writable = group == 3
                && compiled.is_none_or(|pipeline| {
                    pipeline
                        .bindings
                        .binary_search_by_key(&(group, slot), |b| (self::group(b.kind), b.slot))
                        .ok()
                        .is_none_or(|index| {
                            matches!(
                                pipeline.bindings[index].kind,
                                BindingKind::StorageImage { writable: true, .. }
                            )
                        })
                });
            if stale || writable {
                // Inside an active render pass the barrier goes to the pass preamble.
                let command = encoder.command;
                if let Some(cb) = preamble(encoder) {
                    encoder.command = cb;
                }
                let write = if writable {
                    vk::AccessFlags2::SHADER_WRITE
                } else {
                    vk::AccessFlags2::empty()
                };
                encoder.view_transition(
                    &view.inner,
                    layout,
                    vk::AccessFlags2::SHADER_READ | write,
                    vk::PipelineStageFlags2::ALL_GRAPHICS | vk::PipelineStageFlags2::COMPUTE_SHADER,
                );
                encoder.command = command;
            }
        }
        let context = &encoder.shared.context;
        if context.heap.is_none() || compiled.is_none_or(|p| p.classic) {
            self.dirty[group as usize][(slot / 128) as usize] |= 1 << (slot % 128);
            self.changed = true;
        }
        let Some(heap) = &context.heap else {
            return;
        };
        if let Bind::Uniform(slice) = resource {
            // Ring uploads move the offset every draw; the descriptor depends
            // only on the buffer and the block size.
            if old.handle != bound.handle || old.size != bound.size {
                let mut sets = slice.buffer.inner.0.uniforms.lock().unwrap();
                let set = match sets.get(&bound.size) {
                    Some(&set) => set,
                    None => match heap.uniform(context, slice.buffer.inner.0.handle, bound.size) {
                        Ok(set) => *sets.entry(bound.size).or_insert(set),
                        Err(error) => {
                            drop(sets);
                            encoder.error = Some(error);
                            return;
                        }
                    },
                };
                if self.uniform_sets.len() <= slot as usize {
                    self.uniform_sets
                        .resize(slot as usize + 1, vk::DescriptorSet::null());
                }
                self.uniform_sets[slot as usize] = set;
            }
            debug_assert!(slot < 64);
            self.uniform_dirty |= 1 << slot;
        } else if let Some(field) = compiled.and_then(|c| c.push.field(group, slot)) {
            self.encode(field, &bound);
        }
    }
    pub(super) fn prepare_storage_window(
        &mut self,
        encoder: &mut Encoder,
        compiled: &Compiled,
    ) -> Result<()> {
        let slots = &compiled.storage_window;
        let context = encoder.shared.context.clone();
        let limit = u64::from(context.native_limits.max_storage_buffer_range);
        let mut words = Vec::with_capacity(slots.len() * 2);
        let mut end = (slots.len() * 8) as u64;
        for &slot in slots {
            let size = self.slots[3][slot as usize].size / 4;
            let start = end;
            end += size * 4;
            if end > limit {
                return Err(Error::Invalid(
                    "packed storage window exceeds the device range".into(),
                ));
            }
            words.extend([(start / 4) as u32, size as u32]);
        }
        // Every copy and draw is ordered on this queue. The barriers below
        // protect reuse even within one submission.
        let buffer = {
            let mut window = encoder.shared.storage_window.lock().unwrap();
            if window
                .as_ref()
                .is_none_or(|buffer| buffer.desc().size < end)
            {
                *window = Some(Device(context.clone()).create_buffer(&BufferDesc {
                    size: end,
                    usage: BufferUsage::STORAGE | BufferUsage::COPY_DST,
                    memory: Memory::Device,
                    label: "packed storage window",
                })?);
            }
            window.as_ref().unwrap().clone()
        };
        let window = buffer.inner.0.handle;
        encoder.synced = false;
        encoder.memory_barrier();
        unsafe {
            let metadata = std::slice::from_raw_parts(
                words.as_ptr().cast::<u8>(),
                std::mem::size_of_val(words.as_slice()),
            );
            context
                .device
                .cmd_update_buffer(encoder.command, window, 0, metadata);
            for (&slot, &[dst_offset, count]) in slots.iter().zip(words.as_chunks::<2>().0) {
                let source = self.slots[3][slot as usize];
                if count != 0 {
                    context.device.cmd_copy_buffer(
                        encoder.command,
                        vk::Buffer::from_raw(source.handle),
                        window,
                        &[vk::BufferCopy {
                            src_offset: source.offset,
                            dst_offset: u64::from(dst_offset) * 4,
                            size: u64::from(count) * 4,
                        }],
                    );
                }
            }
        }
        encoder.synced = false;
        encoder.memory_barrier();
        self.bind(
            encoder,
            Some(compiled),
            STORAGE_WINDOW,
            Bind::StorageBuffer(buffer.slice(0..buffer.desc().size)),
            |_| None,
        );
        Ok(())
    }

    /// Makes the bindings visible to the next draw or dispatch. False if the
    /// encoder failed.
    pub(super) fn flush(
        &mut self,
        encoder: &mut Encoder,
        compiled: &Compiled,
        point: vk::PipelineBindPoint,
    ) -> bool {
        if !encoder.ready() {
            return false;
        }
        debug_assert!(
            compiled
                .bindings
                .iter()
                .all(|b| self.slots[group(b.kind) as usize]
                    .get(b.slot as usize)
                    .is_some_and(|v| v.handle != 0)),
            "a pipeline binding has no resource"
        );
        if !compiled.classic && encoder.shared.context.heap.is_some() {
            self.flush_heap(&encoder.shared.context, encoder.command, compiled, point);
            return true;
        }
        self.heap_bound = false;
        if !self.changed || compiled.bindings.is_empty() {
            return true;
        }
        if let Err(error) = self.flush_sets(encoder, compiled, point) {
            encoder.error = Some(error);
            return false;
        }
        true
    }
    fn flush_heap(
        &mut self,
        context: &Context,
        command: vk::CommandBuffer,
        compiled: &Compiled,
        point: vk::PipelineBindPoint,
    ) {
        let device = &context.device;
        unsafe {
            if !self.heap_bound {
                let set = context.heap.as_ref().unwrap().set;
                device.cmd_bind_descriptor_sets(command, point, compiled.layout, 0, &[set], &[]);
                self.heap_bound = true;
                self.uniform_dirty |= compiled.uniforms;
            }
            let mut uniforms = self.uniform_dirty & compiled.uniforms;
            self.uniform_dirty &= !uniforms;
            while uniforms != 0 {
                let slot = uniforms.trailing_zeros();
                uniforms &= uniforms - 1;
                let offset = self.slots[0][slot as usize].offset;
                debug_assert!(offset <= u64::from(u32::MAX));
                device.cmd_bind_descriptor_sets(
                    command,
                    point,
                    compiled.layout,
                    slot + 1,
                    &[self.uniform_sets[slot as usize]],
                    &[offset as u32],
                );
            }
            let (start, end) = std::mem::replace(&mut self.push_dirty, CLEAN);
            if start < end {
                let words = &self.push[start..end];
                // SAFETY: initialized u32 words, copied by the driver now.
                let bytes = std::slice::from_raw_parts(
                    words.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(words),
                );
                device.cmd_push_constants(
                    command,
                    compiled.layout,
                    vk::ShaderStageFlags::ALL,
                    (start * 4) as u32,
                    bytes,
                );
            }
        }
    }
    fn flush_sets(
        &mut self,
        encoder: &mut Encoder,
        compiled: &Compiled,
        point: vk::PipelineBindPoint,
    ) -> Result<()> {
        let push = !compiled.classic
            && encoder
                .shared
                .context
                .caps
                .modern
                .contains(Modern::PUSH_DESCRIPTORS);
        let all = !push || self.pushed_layout != compiled.layout;
        let set = if push {
            vk::DescriptorSet::null()
        } else {
            // The set layout leads the key, so one arena serves every pipeline.
            self.values.clear();
            self.values.push(Bound {
                handle: compiled.set_layout.as_raw(),
                ..Bound::default()
            });
            for b in &compiled.bindings {
                self.values
                    .push(self.slots[group(b.kind) as usize][b.slot as usize]);
            }
            self.dynamic_offsets.clear();
            for &index in &compiled.dynamic_bindings {
                let offset = &mut self.values[index + 1].offset;
                // Vulkan takes 32-bit dynamic offsets. The descriptor retains the high bits.
                self.dynamic_offsets.push(*offset as u32);
                *offset &= !u64::from(u32::MAX);
            }
            let (set, new) =
                encoder.descriptor_set(compiled.set_layout, &self.values, compiled.indexed_set)?;
            if !new {
                unsafe {
                    encoder.shared.context.device.cmd_bind_descriptor_sets(
                        encoder.command,
                        point,
                        compiled.layout,
                        0,
                        &[set],
                        &self.dynamic_offsets,
                    );
                }
                self.changed = false;
                return Ok(());
            }
            set
        };
        let context = &encoder.shared.context;
        let written = compiled.bindings.iter().enumerate().filter(|&(_, b)| {
            all || self.dirty[group(b.kind) as usize][(b.slot / 128) as usize]
                & (1 << (b.slot % 128))
                != 0
        });
        // Fixed-size batches keep the descriptor infos on the stack.
        let mut buffers = ArrayVec::<vk::DescriptorBufferInfo, 32>::new();
        let mut images = ArrayVec::<vk::DescriptorImageInfo, 32>::new();
        let mut batch = ArrayVec::<(usize, &Binding), 32>::new();
        let mut written = written.peekable();
        while written.peek().is_some() {
            batch.clear();
            buffers.clear();
            images.clear();
            batch.extend(written.by_ref().take(32));
            for &(index, b) in &batch {
                let bound = if push {
                    &self.slots[group(b.kind) as usize][b.slot as usize]
                } else {
                    &self.values[index + 1]
                };
                match b.kind {
                    BindingKind::UniformBuffer | BindingKind::StorageBuffer { .. } => {
                        buffers.push(bound.buffer_info())
                    }
                    kind => images.push(bound.image_info(kind)),
                }
            }
            let (mut nb, mut ni) = (0, 0);
            let writes: ArrayVec<_, 32> = batch
                .iter()
                .map(|&(index, b)| {
                    let (number, ty) = compiled.descriptors[index];
                    let write = vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(number)
                        .descriptor_type(ty);
                    match b.kind {
                        BindingKind::UniformBuffer | BindingKind::StorageBuffer { .. } => {
                            nb += 1;
                            write.buffer_info(&buffers[nb - 1..nb])
                        }
                        _ => {
                            ni += 1;
                            write.image_info(&images[ni - 1..ni])
                        }
                    }
                })
                .collect();
            unsafe {
                if push {
                    context.push.cmd_push_descriptor_set(
                        encoder.command,
                        point,
                        compiled.layout,
                        0,
                        &writes,
                    );
                    #[cfg(feature = "counters")]
                    context.descriptor_pushes.fetch_add(1, Ordering::Relaxed);
                } else {
                    context.update_descriptor_sets(&writes);
                }
            }
        }
        if !push {
            unsafe {
                context.device.cmd_bind_descriptor_sets(
                    encoder.command,
                    point,
                    compiled.layout,
                    0,
                    &[set],
                    &self.dynamic_offsets,
                );
            }
        }
        self.changed = false;
        self.dirty = [[0; 4]; 4];
        self.pushed_layout = compiled.layout;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct DescriptorArena {
    pools: [Vec<vk::DescriptorPool>; 2],
    /// Keyed by the set layout followed by the bound values.
    sets: HashMap<Vec<Bound>, vk::DescriptorSet>,
}
impl DescriptorArena {
    pub(super) fn reset(&mut self, context: &Context) -> Result<()> {
        for &pool in self.pools.iter().flatten() {
            context.result("reset descriptor pool", unsafe {
                context
                    .device
                    .reset_descriptor_pool(pool, vk::DescriptorPoolResetFlags::empty())
            })?;
        }
        self.sets.clear();
        Ok(())
    }
    pub(super) fn destroy(&mut self, context: &Context) {
        for pool in self.pools.iter_mut().flat_map(|pools| pools.drain(..)) {
            unsafe {
                context.device.destroy_descriptor_pool(pool, None);
            }
        }
    }
    pub(super) fn get(
        &mut self,
        context: &Context,
        layout: vk::DescriptorSetLayout,
        key: &[Bound],
        indexed: bool,
    ) -> Result<(vk::DescriptorSet, bool)> {
        if let Some(&set) = self.sets.get(key) {
            return Ok((set, false));
        }
        let allocate = |pool| unsafe {
            context.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&[layout]),
            )
        };
        let pools = &mut self.pools[usize::from(indexed)];
        for &pool in pools.iter() {
            match allocate(pool) {
                Ok(sets) => {
                    self.sets.insert(key.to_vec(), sets[0]);
                    return Ok((sets[0], true));
                }
                Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY | vk::Result::ERROR_FRAGMENTED_POOL) => {}
                Err(error) => return context.result("allocate descriptor sets", Err(error)),
            }
        }
        // Every pool holds every kind: a set may only come from a pool sized
        // for its descriptor types, whichever layout first needed a pool.
        let sizes = [
            vk::DescriptorType::UNIFORM_BUFFER,
            vk::DescriptorType::SAMPLED_IMAGE,
            vk::DescriptorType::SAMPLER,
            vk::DescriptorType::STORAGE_IMAGE,
            vk::DescriptorType::STORAGE_BUFFER,
            vk::DescriptorType::INPUT_ATTACHMENT,
            vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC,
            vk::DescriptorType::STORAGE_BUFFER_DYNAMIC,
        ]
        .map(|ty| vk::DescriptorPoolSize {
            ty,
            descriptor_count: 1024,
        });
        let flags = if indexed {
            vk::DescriptorPoolCreateFlags::UPDATE_AFTER_BIND
        } else {
            vk::DescriptorPoolCreateFlags::empty()
        };
        let pool = context.result("descriptor pool", unsafe {
            context.device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(flags)
                    .max_sets(256)
                    .pool_sizes(&sizes),
                None,
            )
        })?;
        pools.push(pool);
        let set = context.result("allocate descriptor sets", allocate(pool))?[0];
        self.sets.insert(key.to_vec(), set);
        Ok((set, true))
    }
}
