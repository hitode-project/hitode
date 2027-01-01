use super::*;
use ash::vk::Handle;

pub(crate) struct Buffer(
    pub(super) Arc<BufferCore>,
    std::sync::OnceLock<Box<crate::Buffer>>,
);
impl Clone for Buffer {
    fn clone(&self) -> Self {
        Self(self.0.clone(), std::sync::OnceLock::new())
    }
}
pub(super) struct BufferCore {
    pub(super) context: Arc<Context>,
    pub(super) handle: vk::Buffer,
    desc: BufferDesc,
    allocation: Option<Allocation>,
    pub(super) uniforms: Mutex<HashMap<u64, vk::DescriptorSet>>,
    // One descriptor covers the whole buffer for the allocation's lifetime.
    pub(super) storage: OnceLock<u32>,
}
impl BufferCore {
    // COPY buffers only need a heap entry if a shader performs the copy.
    pub(super) fn storage_index(&self) -> Result<u32> {
        self.try_storage_index(false)
            .ok_or_else(|| Error::OutOfMemory(Some("bindless heap".into())))
    }
    pub(super) fn try_storage_index(&self, optional: bool) -> Option<u32> {
        if let Some(&index) = self.storage.get() {
            return Some(index);
        }
        let Some(heap) = &self.context.heap else {
            return Some(0);
        };
        let index = heap.try_insert(
            &self.context,
            3,
            Some(
                vk::DescriptorBufferInfo::default()
                    .buffer(self.handle)
                    .range(self.desc.size),
            ),
            None,
            optional,
        )?;
        if self.storage.set(index).is_err() {
            heap.free(3, index);
        }
        Some(*self.storage.get().unwrap())
    }
}
impl Drop for BufferCore {
    fn drop(&mut self) {
        self.context.retire(Retired::Buffer {
            handle: self.handle,
            allocation: self.allocation.take().unwrap(),
            storage: self.storage.take(),
            uniforms: self
                .uniforms
                .get_mut()
                .unwrap()
                .drain()
                .map(|(_, set)| set)
                .collect(),
        });
    }
}
impl Buffer {
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn desc(&self) -> &BufferDesc {
        &self.0.desc
    }
    pub(crate) fn mapped(&self, len: u64) -> Option<std::ptr::NonNull<[u8]>> {
        if self.0.desc.memory == Memory::Device {
            return None;
        }
        let pointer = self.0.allocation.as_ref()?.mapped_ptr()?;
        if self.0.desc.memory == Memory::Readback
            && let Some(range) = self.noncoherent(0..len)
        {
            // SAFETY: the range lies in this buffer's mapped allocation.
            unsafe {
                self.0
                    .context
                    .device
                    .invalidate_mapped_memory_ranges(&[range])
            }
            .expect("invalidate readback memory");
        }
        Some(std::ptr::NonNull::slice_from_raw_parts(
            pointer.cast(),
            len as usize,
        ))
    }
    pub(crate) fn flush(&self, ranges: impl IntoIterator<Item = std::ops::Range<u64>>) {
        let ranges: Vec<_> = ranges
            .into_iter()
            .filter_map(|range| self.noncoherent(range))
            .collect();
        if !ranges.is_empty() {
            // SAFETY: every range lies in this buffer's mapped allocation.
            unsafe { self.0.context.device.flush_mapped_memory_ranges(&ranges) }
                .expect("flush shared memory");
        }
    }
    /// `range` of the buffer as atom-aligned device memory, or `None` where
    /// the memory is coherent and needs no flush or invalidation.
    fn noncoherent(&self, range: std::ops::Range<u64>) -> Option<vk::MappedMemoryRange<'static>> {
        let allocation = self.0.allocation.as_ref()?;
        if allocation
            .memory_properties()
            .contains(vk::MemoryPropertyFlags::HOST_COHERENT)
            || range.is_empty()
        {
            return None;
        }
        // Host allocations are atom-aligned, so rounding out stays inside it.
        let atom = self.0.context.atom;
        let start = (allocation.offset() + range.start) / atom * atom;
        let end = (allocation.offset() + range.end).next_multiple_of(atom);
        Some(
            vk::MappedMemoryRange::default()
                .memory(unsafe { allocation.memory() })
                .offset(start)
                .size(end - start),
        )
    }
    pub(crate) fn slice(&self, range: std::ops::Range<u64>) -> BufferSlice<'_> {
        BufferSlice {
            buffer: self.1.get_or_init(|| {
                Box::new(crate::Buffer {
                    inner: self.clone(),
                })
            }),
            offset: range.start,
            size: range.end - range.start,
        }
    }
}

pub(crate) struct Image {
    pub(super) core: Arc<ImageCore>,
    default: std::sync::OnceLock<Arc<crate::ImageView>>,
}
impl Clone for Image {
    fn clone(&self) -> Self {
        Self {
            core: self.core.clone(),
            default: self
                .default
                .get()
                .cloned()
                .map(std::sync::OnceLock::from)
                .unwrap_or_default(),
        }
    }
}
pub(super) struct ImageCore {
    // Release pool resources while the device is still alive.
    pub(super) video: Option<Arc<VideoPool>>,
    pub(super) context: Arc<Context>,
    pub(super) handle: vk::Image,
    pub(super) desc: ImageDesc,
    pub(super) usage: vk::ImageUsageFlags,
    pub(super) conversion: Option<vk::SamplerYcbcrConversion>,
    pub(super) allocation: Option<ImageAllocation>,
    pub(super) states: Mutex<Vec<ImageState>>,
    pub(super) views: Mutex<HashMap<(ViewDesc, ViewLayout), Arc<ViewCore>>>,
}
pub(crate) enum ImageAllocation {
    Private(Allocation),
    #[cfg(target_os = "android")]
    Present(vk::DeviceMemory),
}
#[derive(Clone, Copy)]
pub(super) struct ImageState {
    pub(super) layout: vk::ImageLayout,
    pub(super) access: vk::AccessFlags2,
    pub(super) stage: vk::PipelineStageFlags2,
    #[cfg(target_os = "android")]
    pub(super) family: u32,
}
impl Default for ImageState {
    fn default() -> Self {
        Self {
            layout: vk::ImageLayout::UNDEFINED,
            access: vk::AccessFlags2::empty(),
            stage: vk::PipelineStageFlags2::TOP_OF_PIPE,
            #[cfg(target_os = "android")]
            family: vk::QUEUE_FAMILY_IGNORED,
        }
    }
}
#[cfg(target_os = "android")]
impl ImageState {
    pub(super) fn queue_families(&self, layout: vk::ImageLayout, family: u32) -> (u32, u32) {
        if layout == vk::ImageLayout::PRESENT_SRC_KHR {
            (family, vk::QUEUE_FAMILY_FOREIGN_EXT)
        } else if self.family == vk::QUEUE_FAMILY_FOREIGN_EXT {
            (vk::QUEUE_FAMILY_FOREIGN_EXT, family)
        } else {
            (vk::QUEUE_FAMILY_IGNORED, vk::QUEUE_FAMILY_IGNORED)
        }
    }
}
impl Drop for ImageCore {
    fn drop(&mut self) {
        self.views.get_mut().unwrap().clear();
        self.context.retire(Retired::Image {
            handle: self.handle,
            allocation: self.allocation.take().unwrap(),
            conversion: if self.video.is_some() {
                None
            } else {
                self.conversion
            },
        });
    }
}
#[derive(Clone)]
pub(crate) struct ImageView(pub(super) Arc<ViewCore>, crate::Image);
pub(super) struct ViewCore {
    context: Arc<Context>,
    usage: Usage,
    pub(super) handle: vk::ImageView,
    pub(super) desc: ViewDesc,
    pub(super) format: Format,
    /// The heap entry, taken when a pipeline first samples the view: views
    /// used only to copy or render never hold one.
    pub(super) sampled: std::sync::OnceLock<u32>,
    pub(super) storage: Option<u32>,
}
impl ViewCore {
    /// The view's sampled heap entry, inserting it on first use. Without a
    /// heap, shaders bind descriptor sets and the index is unused.
    pub(super) fn sampled_index(&self) -> Result<u32> {
        if let Some(&index) = self.sampled.get() {
            return Ok(index);
        }
        let context = &self.context;
        let Some(heap) = &context.heap else {
            return Ok(0);
        };
        let index = heap.insert(
            context,
            0,
            None,
            Some(
                vk::DescriptorImageInfo::default()
                    .image_view(self.handle)
                    .image_layout(binding::sampled_layout(self.format, self.usage)),
            ),
        )?;
        if self.sampled.set(index).is_err() {
            heap.free(0, index);
        }
        Ok(*self.sampled.get().unwrap())
    }
}
impl Drop for ViewCore {
    fn drop(&mut self) {
        self.context.retire(Retired::View {
            handle: self.handle,
            sampled: self.sampled.get().copied(),
            storage: self.storage,
        });
    }
}
impl Image {
    pub(super) fn wrap(core: ImageCore) -> Result<crate::Image> {
        let image = Self {
            core: Arc::new(core),
            default: std::sync::OnceLock::new(),
        };
        let default = image.default_view(
            &ViewDesc {
                format: None,
                dimension: None,
                mips: 0..image.desc().mips,
                layers: 0..layers(image.desc()),
                plane: 0,
            },
            ViewLayout::default(),
        )?;
        let _ = image.default.set(Arc::new(default));
        Ok(crate::Image { inner: image })
    }
    #[cfg(target_os = "android")]
    pub(crate) fn cpu_written(&self) {
        self.core.states.lock().unwrap()[0] = ImageState {
            layout: vk::ImageLayout::GENERAL,
            family: vk::QUEUE_FAMILY_FOREIGN_EXT,
            access: vk::AccessFlags2::HOST_WRITE,
            stage: vk::PipelineStageFlags2::HOST,
        };
    }
    pub(crate) fn desc(&self) -> &ImageDesc {
        &self.core.desc
    }
    pub(crate) fn view(&self) -> &crate::ImageView {
        self.default.get_or_init(|| {
            self.default_view(
                &ViewDesc {
                    format: None,
                    dimension: None,
                    mips: 0..self.desc().mips,
                    layers: 0..layers(self.desc()),
                    plane: 0,
                },
                ViewLayout::default(),
            )
            .map(Arc::new)
            .expect("default image view")
        })
    }
    pub(crate) fn id(&self) -> u64 {
        self.core.handle.as_raw()
    }
    pub(crate) fn create_view(
        &self,
        desc: &ViewDesc,
        layout: ViewLayout,
    ) -> Result<crate::ImageView> {
        if self.desc().format.planes() > 1 && self.core.conversion.is_some() {
            return Err(Error::Unavailable(
                "plane views require mutable multi-planar images".into(),
            ));
        }
        self.default_view(desc, layout)
    }
    fn default_view(&self, desc: &ViewDesc, layout: ViewLayout) -> Result<crate::ImageView> {
        let mut views = self.core.views.lock().unwrap();
        let native = match views.entry((desc.clone(), layout)) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
            std::collections::hash_map::Entry::Vacant(entry) => entry
                .insert(Arc::new(self.create_native_view(desc, layout)?))
                .clone(),
        };
        // The allocation owns the cached native views. Only public views
        // carry the image back-reference.
        let image = crate::Image {
            inner: Image {
                core: self.core.clone(),
                default: std::sync::OnceLock::new(),
            },
        };
        Ok(crate::ImageView {
            inner: ImageView(native, image),
        })
    }
    fn create_native_view(&self, desc: &ViewDesc, layout: ViewLayout) -> Result<ViewCore> {
        let planar = self.core.desc.format == Format::Nv12 && self.core.conversion.is_none();
        if planar
            && (desc.plane > 1
                || desc
                    .format
                    .is_some_and(|f| f != [Format::R8Unorm, Format::Rg8Unorm][desc.plane as usize]))
        {
            return Err(Error::Invalid("NV12 plane view".into()));
        }
        let format = if planar {
            [Format::R8Unorm, Format::Rg8Unorm][desc.plane as usize]
        } else {
            desc.format.unwrap_or(self.core.desc.format)
        };
        if !planar
            && format != self.core.desc.format
            && !self.core.desc.view_formats.contains(&format)
            && (self.core.desc.format, format) != (Format::A8Unorm, Format::R8Unorm)
        {
            return Err(Error::Invalid(
                "image view format not declared in view_formats".into(),
            ));
        }
        let image = &self.core.desc;
        let dimension = desc.dimension.unwrap_or(image.dimension);
        let volume_slice = image.dimension == Dimension::D3 && dimension == Dimension::D2;
        let layer_count = if volume_slice && desc.mips.end <= image.mips {
            (image.size.depth_or_layers >> desc.mips.start).max(1)
        } else {
            layers(image)
        };
        if desc.mips.is_empty()
            || desc.mips.end > self.core.desc.mips
            || desc.layers.is_empty()
            || desc.layers.end > layer_count
            || (volume_slice && (desc.mips.len() != 1 || desc.layers.len() != 1))
        {
            return Err(Error::Invalid("image view subresources".into()));
        }
        let view_type = match dimension {
            Dimension::D1 => {
                if layout.array || desc.layers.len() > 1 {
                    vk::ImageViewType::TYPE_1D_ARRAY
                } else {
                    vk::ImageViewType::TYPE_1D
                }
            }
            Dimension::D2 => {
                if layout.array || desc.layers.len() > 1 {
                    vk::ImageViewType::TYPE_2D_ARRAY
                } else {
                    vk::ImageViewType::TYPE_2D
                }
            }
            Dimension::D3 => vk::ImageViewType::TYPE_3D,
            Dimension::Cube => {
                if layout.array || desc.layers.len() > 6 {
                    vk::ImageViewType::CUBE_ARRAY
                } else {
                    vk::ImageViewType::CUBE
                }
            }
        };
        let aspect = if planar {
            [vk::ImageAspectFlags::PLANE_0, vk::ImageAspectFlags::PLANE_1][desc.plane as usize]
        } else {
            match desc.plane {
                0 => formats::aspect(format),
                1 if format.has_stencil() => vk::ImageAspectFlags::STENCIL,
                2 if format.has_stencil() => vk::ImageAspectFlags::DEPTH,
                _ => return Err(Error::Invalid("image view aspect".into())),
            }
        };
        let caps = self.core.context.caps.format(format);
        if caps.is_empty() {
            return Err(Error::Unavailable(format!("image view format {format:?}")));
        }
        let mut allowed = vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT;
        for (cap, usage) in [
            (FormatCaps::SAMPLED, vk::ImageUsageFlags::SAMPLED),
            (FormatCaps::COLOR, vk::ImageUsageFlags::COLOR_ATTACHMENT),
            (
                FormatCaps::ORDERED_BLEND,
                vk::ImageUsageFlags::INPUT_ATTACHMENT,
            ),
            (
                FormatCaps::DEPTH_STENCIL,
                vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
            ),
            (FormatCaps::STORAGE, vk::ImageUsageFlags::STORAGE),
        ] {
            if caps.contains(cap) {
                allowed |= usage;
            }
        }
        let mut view_usage = self.core.usage & allowed;
        if volume_slice {
            view_usage &=
                vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::INPUT_ATTACHMENT;
        }
        let swizzle_alpha =
            format == Format::A8Unorm && view_usage.contains(vk::ImageUsageFlags::SAMPLED);
        if (!planar && desc.plane != 0)
            || swizzle_alpha
            || layout.components != ViewComponents::Identity
        {
            view_usage &= vk::ImageUsageFlags::SAMPLED;
        }
        if !view_usage.intersects(
            vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::STORAGE
                | vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        ) {
            return Err(Error::Unavailable(format!(
                "image view usage for {format:?}"
            )));
        }
        let mut usage = vk::ImageViewUsageCreateInfo::default().usage(view_usage);
        let mut conversion = vk::SamplerYcbcrConversionInfo::default().conversion(
            self.core
                .conversion
                .unwrap_or(vk::SamplerYcbcrConversion::null()),
        );
        let mut info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(self.core.handle)
            .view_type(view_type)
            .format(formats::vk(format))
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(aspect)
                    .base_mip_level(desc.mips.start)
                    .level_count(desc.mips.end - desc.mips.start)
                    .base_array_layer(desc.layers.start)
                    .layer_count(desc.layers.end - desc.layers.start),
            );
        use vk::ComponentSwizzle as Swizzle;
        if !planar && desc.plane == 1 {
            info = info.components(vk::ComponentMapping {
                r: Swizzle::ZERO,
                g: Swizzle::R,
                b: Swizzle::ZERO,
                a: Swizzle::ONE,
            });
        } else if swizzle_alpha {
            info = info.components(vk::ComponentMapping {
                r: Swizzle::ZERO,
                g: Swizzle::ZERO,
                b: Swizzle::ZERO,
                a: Swizzle::R,
            });
        } else if layout.components == ViewComponents::Rgb {
            info = info.components(vk::ComponentMapping {
                a: Swizzle::ONE,
                ..Default::default()
            });
        } else if layout.components == ViewComponents::Alpha {
            info = info.components(vk::ComponentMapping {
                r: Swizzle::ZERO,
                g: Swizzle::ZERO,
                b: Swizzle::ZERO,
                a: Swizzle::A,
            });
        }
        if self.core.conversion.is_some() {
            info = info.push_next(&mut conversion);
        }
        let handle = self.core.context.result("image view", unsafe {
            self.core.context.device.create_image_view(&info, None)
        })?;
        #[cfg(feature = "counters")]
        self.core
            .context
            .creations
            .image_views
            .fetch_add(1, Ordering::Relaxed);
        let mut core = ViewCore {
            sampled: std::sync::OnceLock::new(),
            storage: None,
            context: self.core.context.clone(),
            usage: self.core.desc.usage,
            handle,
            desc: desc.clone(),
            format,
        };
        if let Some(heap) = &self.core.context.heap
            && view_usage.contains(vk::ImageUsageFlags::STORAGE)
        {
            core.storage = Some(
                heap.insert(
                    &self.core.context,
                    2,
                    None,
                    Some(
                        vk::DescriptorImageInfo::default()
                            .image_view(handle)
                            .image_layout(vk::ImageLayout::GENERAL),
                    ),
                )?,
            );
        }
        Ok(core)
    }
}
pub(super) fn layers(desc: &ImageDesc) -> u32 {
    if desc.dimension == Dimension::D3 {
        1
    } else {
        desc.size.depth_or_layers
    }
}
impl ImageView {
    pub(crate) fn same_view(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn format(&self) -> Format {
        self.0.format
    }
    pub(crate) fn image(&self) -> &crate::Image {
        &self.1
    }
    pub(crate) fn size(&self) -> Extent {
        let desc = self.1.desc();
        let chroma = desc.format.planes() > 1 && self.0.desc.plane == 1;
        let width = if chroma {
            desc.size.width.div_ceil(2)
        } else {
            desc.size.width
        };
        let height = if chroma {
            desc.size.height.div_ceil(2)
        } else {
            desc.size.height
        };
        Extent {
            width: (width >> self.0.desc.mips.start).max(1),
            height: (height >> self.0.desc.mips.start).max(1),
            depth_or_layers: if desc.dimension == Dimension::D3
                && self.0.desc.dimension != Some(Dimension::D2)
            {
                (desc.size.depth_or_layers >> self.0.desc.mips.start).max(1)
            } else {
                self.0.desc.layers.end - self.0.desc.layers.start
            },
        }
    }
}
#[derive(Clone)]
pub(crate) struct Sampler(pub(super) Arc<SamplerCore>);
impl Sampler {
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
pub(crate) struct SamplerCore {
    context: Arc<Context>,
    pub(super) handle: vk::Sampler,
    pub(super) index: Option<u32>,
}
impl Drop for SamplerCore {
    fn drop(&mut self) {
        self.context.retire(Retired::Sampler {
            handle: self.handle,
            index: self.index,
        });
    }
}
#[derive(Clone)]
pub(crate) struct QuerySet(pub(super) Arc<QueryCore>);
pub(super) struct QueryCore {
    pub(super) context: Arc<Context>,
    pub(super) handle: vk::QueryPool,
    pub(super) kind: QueryKind,
    period: f64,
}
impl QuerySet {
    pub(crate) fn period(&self) -> f64 {
        self.0.period
    }
}
impl Drop for QueryCore {
    fn drop(&mut self) {
        self.context.retire(Retired::Query(self.handle));
    }
}

impl Device {
    pub(crate) fn create_buffer(&self, desc: &BufferDesc) -> Result<crate::Buffer> {
        if desc.size == 0 {
            return Err(Error::Invalid("zero buffer size".into()));
        }
        let requested = desc.usage;
        let mut desc = *desc;
        if self.0.shader_copies
            && desc.size <= u64::from(self.0.native_limits.max_storage_buffer_range)
            && requested.intersects(BufferUsage::COPY_SRC | BufferUsage::COPY_DST)
        {
            desc.usage |= BufferUsage::STORAGE;
        }
        let mut usage = vk::BufferUsageFlags::empty();
        for (public, native) in [
            (BufferUsage::VERTEX, vk::BufferUsageFlags::VERTEX_BUFFER),
            (BufferUsage::INDEX, vk::BufferUsageFlags::INDEX_BUFFER),
            (BufferUsage::UNIFORM, vk::BufferUsageFlags::UNIFORM_BUFFER),
            (BufferUsage::STORAGE, vk::BufferUsageFlags::STORAGE_BUFFER),
            (BufferUsage::INDIRECT, vk::BufferUsageFlags::INDIRECT_BUFFER),
            (BufferUsage::COPY_SRC, vk::BufferUsageFlags::TRANSFER_SRC),
            (BufferUsage::COPY_DST, vk::BufferUsageFlags::TRANSFER_DST),
        ] {
            if desc.usage.contains(public) {
                usage |= native;
            }
        }
        let handle = self.0.result(&format!("buffer: {}", desc.label), unsafe {
            self.0.device.create_buffer(
                &vk::BufferCreateInfo::default().size(desc.size).usage(usage),
                None,
            )
        })?;
        #[cfg(feature = "counters")]
        self.0.creations.buffers.fetch_add(1, Ordering::Relaxed);
        let requirements = unsafe { self.0.device.get_buffer_memory_requirements(handle) };
        let allocation = match self
            .0
            .allocate(requirements, desc.memory, true, false, desc.label)
        {
            Ok(a) => a,
            Err(e) => {
                unsafe {
                    self.0.device.destroy_buffer(handle, None);
                }
                return Err(e);
            }
        };
        if let Err(e) = self.0.result("bind buffer memory", unsafe {
            self.0
                .device
                .bind_buffer_memory(handle, allocation.memory(), allocation.offset())
        }) {
            unsafe {
                self.0.device.destroy_buffer(handle, None);
            }
            self.0.free(allocation);
            return Err(e);
        }
        let core = BufferCore {
            context: self.0.clone(),
            handle,
            desc,
            allocation: Some(allocation),
            uniforms: Mutex::new(HashMap::new()),
            storage: OnceLock::new(),
        };
        if requested.contains(BufferUsage::STORAGE) {
            core.storage_index()?;
        }
        Ok(crate::Buffer {
            inner: Buffer(Arc::new(core), std::sync::OnceLock::new()),
        })
    }
    pub(crate) fn create_image(&self, desc: &ImageDesc) -> Result<crate::Image> {
        if desc.format == Format::Nv21 {
            return Err(Error::Invalid(
                "NV21 images come from presentable pools".into(),
            ));
        }
        if self.caps().format(desc.format).is_empty() {
            return Err(Error::Unavailable(format!(
                "image format {:?}",
                desc.format
            )));
        }
        let mut usage = vk::ImageUsageFlags::empty();
        for (public, native) in [
            (Usage::SAMPLED, vk::ImageUsageFlags::SAMPLED),
            (Usage::COLOR, vk::ImageUsageFlags::COLOR_ATTACHMENT),
            (Usage::INPUT_COLOR, vk::ImageUsageFlags::INPUT_ATTACHMENT),
            (
                Usage::DEPTH_STENCIL,
                vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
            ),
            (Usage::STORAGE, vk::ImageUsageFlags::STORAGE),
            (Usage::COPY_SRC, vk::ImageUsageFlags::TRANSFER_SRC),
            (Usage::COPY_DST, vk::ImageUsageFlags::TRANSFER_DST),
        ] {
            if desc.usage.contains(public) {
                usage |= native;
            }
        }
        // Vulkan views require a viewable usage even on a copy-only image.
        if !usage.intersects(
            vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::STORAGE
                | vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        ) {
            let caps = self.caps().format(desc.format);
            usage |= if caps.contains(FormatCaps::SAMPLED) {
                vk::ImageUsageFlags::SAMPLED
            } else if caps.contains(FormatCaps::COLOR) {
                vk::ImageUsageFlags::COLOR_ATTACHMENT
            } else if caps.contains(FormatCaps::DEPTH_STENCIL) {
                vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
            } else {
                vk::ImageUsageFlags::STORAGE
            };
        }
        let lazy = desc.usage.contains(Usage::TRANSIENT)
            && self
                .caps()
                .features
                .contains(Features::TRANSIENT_ATTACHMENTS);
        if lazy {
            usage |= vk::ImageUsageFlags::TRANSIENT_ATTACHMENT;
        }
        // Only images that declare other view formats are mutable, and they
        // name the list so drivers can keep framebuffer compression.
        let mut flags = vk::ImageCreateFlags::empty();
        let view_formats: Vec<vk::Format> = std::iter::once(desc.format)
            .chain(desc.view_formats.iter().copied())
            .map(formats::vk)
            .collect();
        let mut format_list = vk::ImageFormatListCreateInfo::default().view_formats(&view_formats);
        if !desc.view_formats.is_empty() {
            flags |= vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE;
        }
        if desc.dimension == Dimension::Cube {
            flags |= vk::ImageCreateFlags::CUBE_COMPATIBLE;
        }
        if desc.dimension == Dimension::D3 && usage.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        {
            flags |= vk::ImageCreateFlags::TYPE_2D_ARRAY_COMPATIBLE;
        }
        let image_type = match desc.dimension {
            Dimension::D1 => vk::ImageType::TYPE_1D,
            Dimension::D3 => vk::ImageType::TYPE_3D,
            _ => vk::ImageType::TYPE_2D,
        };
        let extent = vk::Extent3D {
            width: desc.size.width,
            height: desc.size.height,
            depth: if desc.dimension == Dimension::D3 {
                desc.size.depth_or_layers
            } else {
                1
            },
        };
        let mut info = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(image_type)
            .format(formats::vk(desc.format))
            .extent(extent)
            .mip_levels(desc.mips)
            .array_layers(layers(desc))
            .samples(vk::SampleCountFlags::from_raw(desc.samples))
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage);
        // The list is core from 1.2; older drivers get the flag alone.
        if !desc.view_formats.is_empty() && self.0.api >= vk::API_VERSION_1_2 {
            info = info.push_next(&mut format_list);
        }
        let handle = self
            .0
            .result("image", unsafe { self.0.device.create_image(&info, None) })?;
        let requirements = unsafe { self.0.device.get_image_memory_requirements(handle) };
        let allocation =
            match self
                .0
                .allocate(requirements, Memory::Device, false, lazy, desc.label)
            {
                Ok(a) => a,
                Err(e) => {
                    unsafe {
                        self.0.device.destroy_image(handle, None);
                    }
                    return Err(e);
                }
            };
        if let Err(e) = self.0.result("bind image memory", unsafe {
            self.0
                .device
                .bind_image_memory(handle, allocation.memory(), allocation.offset())
        }) {
            unsafe {
                self.0.device.destroy_image(handle, None);
            }
            self.0.free(allocation);
            return Err(e);
        }
        let mut core = ImageCore {
            context: self.0.clone(),
            handle,
            desc: *desc,
            usage,
            conversion: None,
            video: None,
            allocation: Some(ImageAllocation::Private(allocation)),
            views: Default::default(),
            states: Mutex::new(vec![
                ImageState::default();
                (desc.mips * layers(desc)) as usize
            ]),
        };
        if desc.format.planes() > 1 {
            let features = unsafe {
                self.0.instance.get_physical_device_format_properties(
                    self.0.physical,
                    formats::vk(desc.format),
                )
            }
            .optimal_tiling_features;
            let location = if features.contains(vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES) {
                vk::ChromaLocation::MIDPOINT
            } else {
                vk::ChromaLocation::COSITED_EVEN
            };
            // The default view exposes the original channels; color conversion
            // remains shader policy, since the API carries no video color space.
            let info = vk::SamplerYcbcrConversionCreateInfo::default()
                .format(formats::vk(desc.format))
                .ycbcr_model(vk::SamplerYcbcrModelConversion::RGB_IDENTITY)
                .ycbcr_range(vk::SamplerYcbcrRange::ITU_FULL)
                .x_chroma_offset(location)
                .y_chroma_offset(location)
                .chroma_filter(vk::Filter::NEAREST);
            core.conversion = Some(self.0.result("ycbcr conversion", unsafe {
                self.0.device.create_sampler_ycbcr_conversion(&info, None)
            })?);
        }
        Image::wrap(core)
    }
    pub(crate) fn sampler(&self, desc: &SamplerDesc) -> Result<crate::Sampler> {
        let mut cache = self.0.samplers.lock().unwrap();
        if let Some(sampler) = cache.get(desc).and_then(Weak::upgrade) {
            return Ok(crate::Sampler {
                inner: Sampler(sampler),
            });
        }
        if desc.anisotropy > 1 && !self.0.anisotropy {
            return Err(Error::Unavailable("samplerAnisotropy".into()));
        }
        if desc.address.contains(&Address::MirrorOnce) && !self.0.mirror_clamp {
            return Err(Error::Unavailable("samplerMirrorClampToEdge".into()));
        }
        let filter = |f| match f {
            Filter::Nearest => vk::Filter::NEAREST,
            Filter::Linear => vk::Filter::LINEAR,
        };
        let address = |a| match a {
            Address::Repeat => vk::SamplerAddressMode::REPEAT,
            Address::Mirror => vk::SamplerAddressMode::MIRRORED_REPEAT,
            Address::Clamp => vk::SamplerAddressMode::CLAMP_TO_EDGE,
            Address::Border => vk::SamplerAddressMode::CLAMP_TO_BORDER,
            Address::MirrorOnce => vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE,
        };
        let lod_bias = f32::from(desc.lod_bias) / 256.0;
        if lod_bias != 0.0 && lod_bias.abs() > self.0.native_limits.max_sampler_lod_bias {
            return Err(Error::Invalid(format!(
                "sampler LOD bias {lod_bias} exceeds limit {}",
                self.0.native_limits.max_sampler_lod_bias
            )));
        }
        let info = vk::SamplerCreateInfo::default()
            .min_filter(filter(desc.min))
            .mag_filter(filter(desc.mag))
            .mipmap_mode(if desc.mip == Filter::Nearest {
                vk::SamplerMipmapMode::NEAREST
            } else {
                vk::SamplerMipmapMode::LINEAR
            })
            .address_mode_u(address(desc.address[0]))
            .address_mode_v(address(desc.address[1]))
            .address_mode_w(address(desc.address[2]))
            .mip_lod_bias(lod_bias)
            .min_lod(f32::from(desc.lod_min) / 256.0)
            .max_lod(f32::from(desc.lod_max) / 256.0)
            .anisotropy_enable(desc.anisotropy > 1)
            .max_anisotropy(
                f32::from(desc.anisotropy)
                    .max(1.0)
                    .min(self.0.max_anisotropy),
            )
            .compare_enable(desc.compare.is_some())
            .compare_op(compare(desc.compare.unwrap_or(Compare::Always)))
            .border_color(match desc.border {
                BorderColor::TransparentBlack => vk::BorderColor::FLOAT_TRANSPARENT_BLACK,
                BorderColor::OpaqueBlack => vk::BorderColor::FLOAT_OPAQUE_BLACK,
                BorderColor::OpaqueWhite => vk::BorderColor::FLOAT_OPAQUE_WHITE,
            });
        let handle = self.0.result("sampler", unsafe {
            self.0.device.create_sampler(&info, None)
        })?;
        let mut core = SamplerCore {
            index: None,
            context: self.0.clone(),
            handle,
        };
        if let Some(heap) = &self.0.heap {
            core.index = Some(heap.insert(
                &self.0,
                1,
                None,
                Some(vk::DescriptorImageInfo::default().sampler(handle)),
            )?);
        }
        let sampler = Arc::new(core);
        cache.insert(*desc, Arc::downgrade(&sampler));
        Ok(crate::Sampler {
            inner: Sampler(sampler),
        })
    }
    pub(crate) fn create_query_set(
        &self,
        kind: QueryKind,
        count: u32,
    ) -> Result<crate::queue::QuerySet> {
        let feature = match kind {
            QueryKind::Timestamp => Features::TIMESTAMPS,
            QueryKind::Occlusion => Features::OCCLUSION_QUERIES,
            QueryKind::PipelineStatistics => Features::PIPELINE_STATISTICS_QUERY,
        };
        if !self.caps().features.contains(feature) {
            return Err(Error::Unavailable(format!("{kind:?} queries")));
        }
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(match kind {
                QueryKind::Timestamp => vk::QueryType::TIMESTAMP,
                QueryKind::Occlusion => vk::QueryType::OCCLUSION,
                QueryKind::PipelineStatistics => vk::QueryType::PIPELINE_STATISTICS,
            })
            .query_count(count)
            .pipeline_statistics(if kind == QueryKind::PipelineStatistics {
                vk::QueryPipelineStatisticFlags::CLIPPING_PRIMITIVES
                    | vk::QueryPipelineStatisticFlags::FRAGMENT_SHADER_INVOCATIONS
            } else {
                vk::QueryPipelineStatisticFlags::empty()
            });
        let handle = self.0.result("query pool", unsafe {
            self.0.device.create_query_pool(&info, None)
        })?;
        let period = unsafe {
            self.0
                .instance
                .get_physical_device_properties(self.0.physical)
        }
        .limits
        .timestamp_period as f64;
        Ok(crate::queue::QuerySet {
            inner: QuerySet(Arc::new(QueryCore {
                context: self.0.clone(),
                handle,
                period,
                kind,
            })),
        })
    }
}
pub(super) fn compare(c: Compare) -> vk::CompareOp {
    match c {
        Compare::Never => vk::CompareOp::NEVER,
        Compare::Less => vk::CompareOp::LESS,
        Compare::Equal => vk::CompareOp::EQUAL,
        Compare::LessEqual => vk::CompareOp::LESS_OR_EQUAL,
        Compare::Greater => vk::CompareOp::GREATER,
        Compare::NotEqual => vk::CompareOp::NOT_EQUAL,
        Compare::GreaterEqual => vk::CompareOp::GREATER_OR_EQUAL,
        Compare::Always => vk::CompareOp::ALWAYS,
    }
}
