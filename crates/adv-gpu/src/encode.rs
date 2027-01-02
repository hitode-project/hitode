//! Command encoding, on the GPU owner thread only.
//!
//! One encoder is open per queue at a time and submits in creation order.
//! Vulkan derives layout transitions and barriers from the encoding order
//! and each image's last use. Metal orders conflicting accesses to tracked
//! resources on a single queue. Standalone timestamp markers also order passes
//! that have no resource dependencies.

use crate::pipeline::{ComputePipeline, MAX_COLOR_TARGETS, RenderPipeline};
use crate::queue::QuerySet;
use crate::resource::BufferSlice;
use crate::{Buffer, Extent, Image, ImageView, Rect, Sampler, Span};
use arrayvec::ArrayVec;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Load<T> {
    Load,
    Clear(T),
    /// Contents may be discarded. Use when the pass covers its area opaquely
    /// before reading it.
    DontCare,
    /// The pass never reads or writes this attachment; it is bound only for
    /// pipeline compatibility. Contents are preserved and no tile memory
    /// traffic is paid (`LOAD_OP_NONE`; Metal leaves it unattached; drivers
    /// without load/store op none load it).
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    Store,
    /// Not written by this pass; contents preserved without a store
    /// (`STORE_OP_NONE`).
    None,
    DontCare,
}

pub struct ColorAttachment<'a> {
    pub view: &'a ImageView,
    pub load: Load<[f64; 4]>,
    pub store: Store,
    /// Multisample resolve target, written at the end of the pass.
    pub resolve: Option<&'a ImageView>,
}

/// The view may be larger than the color attachments, as a D3D depth buffer
/// may be; the pass then covers the colors' size.
pub struct DepthAttachment<'a> {
    pub view: &'a ImageView,
    pub depth: (Load<f32>, Store),
    pub stencil: (Load<u32>, Store),
    /// Bound for testing only; allows sampling the same image in the pass.
    pub read_only: bool,
}

pub struct RenderPassDesc<'a> {
    pub colors: ArrayVec<ColorAttachment<'a>, MAX_COLOR_TARGETS>,
    pub depth_stencil: Option<DepthAttachment<'a>>,
    /// The only region the pass may change, normally the damage being redrawn.
    /// Load operations (including `Clear` and `DontCare`), draws and stores
    /// apply inside it only; every attachment keeps its contents outside it.
    /// Metal clamps every scissor to it, and where its load actions would act
    /// on the whole attachment (a `Clear` with an area smaller than the
    /// target) it loads and clears the area with a draw instead; `DontCare`
    /// loads without clearing so contents outside the area stay preserved.
    /// Vulkan passes `area` as `renderArea`, expanded outward to multiples of
    /// [`crate::Limits::render_area_granularity`] (clamped to the attachment
    /// extent) whenever no color attachment has a resolve target. When
    /// expanded, non-transient attachments promote `Clear` and `DontCare`
    /// loads to `Load` (replaying `Clear` inside the original `area` via
    /// `vkCmdClearAttachments`) and promote `DontCare` stores to `Store` so
    /// the expanded border stays intact while draws remain scissored to
    /// `area`; resolve passes are not expanded so undefined transient MSAA
    /// samples are not resolved into the border.
    pub area: Rect,
    /// Write GPU timestamps at the pass's start and end into `(set, first)` and
    /// `(set, first + 1)`. Needs [`crate::Features::TIMESTAMPS`]. Timestamps
    /// measure work: a pass without draws (its loads and stores only) may
    /// report a zero duration, both values equal and otherwise unspecified,
    /// because tile GPUs sample counters only where shader stages run.
    pub timestamps: Option<(&'a QuerySet, u32)>,
    pub label: &'static str,
}

pub struct ComputePassDesc<'a> {
    /// As [`RenderPassDesc::timestamps`]; a pass without dispatches may report
    /// a zero duration.
    pub timestamps: Option<(&'a QuerySet, u32)>,
    pub label: &'static str,
}

/// A resource bound to a slot. Slots persist across pipelines within a pass,
/// like D3D registers, so binding before `set_pipeline` is fine; every slot
/// in the drawing pipeline's binding list must be bound. A uniform slice must
/// cover the shader's block and start at `uniform_offset_alignment`; a
/// storage slice starts at `storage_offset_alignment` and a multiple of the
/// shader's array stride. These are caller contracts, asserted in debug
/// builds only.
///
/// On the modern Vulkan tier every image, buffer and sampler holds a fixed
/// index in one bindless heap (descriptor indexing, update after bind), and
/// `bind` writes that index and any offset into the draw's push constants: no
/// descriptor work per draw. Storage atomics and component pointers into
/// writable storage vectors use classic sets for the whole pipeline. This avoids
/// unsupported heap accesses and stale push-descriptor offsets on tier changes.
/// Older drivers use push descriptors (Adreno 6xx)
/// or descriptor sets cached by content (Mali G76). On Metal each slot owns a
/// fixed argument index; `bind` records the resource and each draw issues
/// direct `set*` calls (`set*BufferOffset` when only the offset moved) for the
/// changed slots its stages read, the cheapest binding on Apple5 (argument
/// buffers are only tier 1 there). Vertex streams bind as storage buffers.
#[derive(Clone, Copy)]
pub enum Bind<'a> {
    Uniform(BufferSlice<'a>),
    Sampled(&'a ImageView),
    Sampler(&'a Sampler),
    StorageImage(&'a ImageView),
    /// A slice at a nonzero offset binds an array, or a struct whose first
    /// member is the array, at a multiple of its stride: the Vulkan heap tier
    /// applies the offset to that array's index.
    StorageBuffer(BufferSlice<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexFormat {
    U16,
    U32,
}

#[derive(Clone, Copy)]
pub struct ImageCopy<'a> {
    pub image: &'a Image,
    pub mip: u32,
    pub layer: u32,
    pub origin: (u32, u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageCopyRegion {
    pub src_mip: u32,
    pub src_layer: u32,
    pub src_origin: (u32, u32, u32),
    pub dst_mip: u32,
    pub dst_layer: u32,
    pub dst_origin: (u32, u32, u32),
    pub size: Extent,
}

#[derive(Clone, Copy)]
pub struct BufferCopy<'a> {
    pub buffer: &'a Buffer,
    pub offset: u64,
    /// Bytes per row and storage rows per layer. Compressed rows count blocks.
    /// Zero selects packed rows.
    pub row_pitch: u32,
    pub rows: u32,
}

pub struct Encoder {
    pub(crate) inner: crate::imp::Encoder,
}

impl Encoder {
    pub fn render_pass<'e>(&'e mut self, desc: &RenderPassDesc<'_>) -> RenderPass<'e> {
        self.render_pass_slots(desc, crate::pipeline::dense_color_slots(desc.colors.len()))
    }
    /// Begin a render pass that never issues occlusion queries, skipping Metal
    /// visibility buffer attachment.
    pub fn render_pass_no_occlusion<'e>(&'e mut self, desc: &RenderPassDesc<'_>) -> RenderPass<'e> {
        let slots = crate::pipeline::dense_color_slots(desc.colors.len());
        #[cfg(target_vendor = "apple")]
        return self.inner.render_pass_with_occlusion(desc, slots, false);
        #[cfg(not(target_vendor = "apple"))]
        self.inner.render_pass(desc, slots, 0)
    }
    /// Color attachments in ascending order of the set bits in `slots`.
    pub fn render_pass_slots<'e>(
        &'e mut self,
        desc: &RenderPassDesc<'_>,
        slots: u8,
    ) -> RenderPass<'e> {
        #[cfg(target_vendor = "apple")]
        return self.inner.render_pass(desc, slots);
        #[cfg(not(target_vendor = "apple"))]
        self.inner.render_pass(desc, slots, 0)
    }
    /// Begin a compact pass with the attachments required by its first pipeline.
    pub fn render_pass_for_pipeline<'e>(
        &'e mut self,
        desc: &RenderPassDesc<'_>,
        slots: u8,
        pipeline: &crate::RenderPipeline,
    ) -> RenderPass<'e> {
        self.render_pass_for_pipeline_with_occlusion(desc, slots, pipeline, true)
    }
    /// Begin a compact pass, attaching Metal visibility state only when
    /// `occlusion` is true and the device has created an occlusion query set.
    pub fn render_pass_for_pipeline_with_occlusion<'e>(
        &'e mut self,
        desc: &RenderPassDesc<'_>,
        slots: u8,
        pipeline: &crate::RenderPipeline,
        occlusion: bool,
    ) -> RenderPass<'e> {
        #[cfg(target_vendor = "apple")]
        {
            let _ = pipeline;
            self.inner
                .render_pass_with_occlusion(desc, slots, occlusion)
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            let _ = occlusion;
            self.inner
                .render_pass(desc, slots, pipeline.inner.attachment_reads())
        }
    }
    pub fn compute_pass<'e>(&'e mut self, desc: &ComputePassDesc<'_>) -> ComputePass<'e> {
        self.inner.compute_pass(desc)
    }
    /// Sample the GPU clock between preceding and subsequent work. The marker
    /// uses a binding-free compute pipeline and writes its result at `first + 1`,
    /// using `first` for the pass-start sample.
    pub fn write_timestamp(
        &mut self,
        set: &QuerySet,
        first: u32,
        pipeline: &ComputePipeline,
    ) -> crate::Result<()> {
        self.inner.timestamp_barrier()?;
        {
            let mut pass = self.compute_pass(&ComputePassDesc {
                timestamps: Some((set, first)),
                label: "timestamp marker",
            });
            pass.set_pipeline(pipeline);
            pass.dispatch(1, 1, 1);
        }
        self.inner.timestamp_barrier()
    }
    pub fn copy_buffer_to_image(&mut self, src: BufferCopy<'_>, dst: ImageCopy<'_>, size: Extent) {
        self.inner.copy_buffer_to_image(src, dst, size)
    }
    /// Upload the four-byte depth aspect and the one-byte stencil aspect.
    pub fn upload_depth_stencil(
        &mut self,
        depth: BufferCopy<'_>,
        stencil: BufferCopy<'_>,
        destination: ImageCopy<'_>,
        size: Extent,
    ) {
        self.inner
            .upload_depth_stencil(depth, stencil, destination, size)
    }
    pub fn copy_image_to_buffer(&mut self, src: ImageCopy<'_>, dst: BufferCopy<'_>, size: Extent) {
        self.inner.copy_image_to_buffer(src, dst, size)
    }
    /// Download the four-byte depth aspect and the one-byte stencil aspect.
    pub fn download_depth_stencil(
        &mut self,
        source: ImageCopy<'_>,
        depth: BufferCopy<'_>,
        stencil: BufferCopy<'_>,
        size: Extent,
    ) {
        self.inner
            .download_depth_stencil(source, depth, stencil, size)
    }
    pub fn copy_image(&mut self, src: ImageCopy<'_>, dst: ImageCopy<'_>, size: Extent) {
        self.inner.copy_image(src, dst, size)
    }
    pub fn copy_image_regions(&mut self, src: &Image, dst: &Image, regions: &[ImageCopyRegion]) {
        self.inner.copy_image_regions(src, dst, regions)
    }
    pub fn copy_buffer(&mut self, src: BufferSlice<'_>, dst: &Buffer, dst_offset: u64) {
        self.inner.copy_buffer(src, dst, dst_offset)
    }
    /// Fill a buffer range with a 32-bit pattern.
    pub fn fill_buffer(&mut self, dst: BufferSlice<'_>, value: u32) {
        self.inner.fill_buffer(dst, value)
    }
    /// Keep ring spans alive until this submission completes.
    pub fn retain(&mut self, span: Span) {
        self.inner.retain(span)
    }
    /// Resolve matching color subresources. The source contents are preserved.
    /// The images need COPY_SRC and COPY_DST usage.
    pub fn resolve(&mut self, source: &ImageView, destination: &ImageView) {
        // Adreno skips a pass that loads and resolves without drawing.
        #[cfg(not(target_vendor = "apple"))]
        return self.inner.resolve(source, destination);
        #[cfg(target_vendor = "apple")]
        self.resolve_pass(source, destination);
    }

    #[cfg(target_vendor = "apple")]
    fn resolve_pass(&mut self, source: &ImageView, destination: &ImageView) {
        let size = source.size();
        let desc = RenderPassDesc {
            colors: [ColorAttachment {
                view: source,
                load: Load::Load,
                store: Store::Store,
                resolve: Some(destination),
            }]
            .into_iter()
            .collect(),
            depth_stencil: None,
            area: Rect {
                x: 0,
                y: 0,
                w: size.width,
                h: size.height,
            },
            timestamps: None,
            label: "resolve",
        };
        drop(self.render_pass(&desc));
    }

    /// Fill the remaining levels of a filterable view from its first level.
    /// The image needs COPY_SRC and COPY_DST usage.
    pub fn generate_mips(&mut self, view: &ImageView) {
        self.inner.generate_mips(view);
    }

    /// Copy query results into `dst` as 64-bit values. They are there when
    /// this submission's token completes; read them on the host, not from
    /// later commands of this encoder (Metal resolves timestamps after the
    /// submission's work, since earlier resolves lose samples).
    pub fn resolve_queries(
        &mut self,
        set: &QuerySet,
        range: std::ops::Range<u32>,
        dst: &Buffer,
        offset: u64,
    ) {
        self.inner.resolve_queries(set, range, dst, offset)
    }
}

/// Dropping a pass ends it.
pub struct RenderPass<'e> {
    pub(crate) inner: crate::imp::RenderPass<'e>,
}

impl RenderPass<'_> {
    pub fn set_pipeline(&mut self, pipeline: &RenderPipeline) {
        self.inner.set_pipeline(pipeline)
    }
    pub fn bind(&mut self, slot: u32, resource: Bind<'_>) {
        self.inner.bind(slot, resource)
    }
    /// Bind a compacted vertex register in the vertex-only bank.
    pub fn bind_vertex(&mut self, slot: u32, resource: Bind<'_>) {
        self.inner.bind_vertex(slot, resource)
    }

    /// Bind this buffer's prebuilt converted-video set. Set its pool's video
    /// pipeline first. No descriptor is written on the encoding path.
    pub fn bind_video(&mut self, image: &crate::PresentImage) {
        #[cfg(target_os = "android")]
        self.inner.bind_video(image);
        #[cfg(not(target_os = "android"))]
        {
            let _ = image;
            unreachable!("converted video pipelines are unsupported on this backend");
        }
    }
    pub fn set_index_buffer(&mut self, buffer: BufferSlice<'_>, format: IndexFormat) {
        self.inner.set_index_buffer(buffer, format)
    }
    pub fn set_viewport(&mut self, x: f32, y: f32, w: f32, h: f32, min_depth: f32, max_depth: f32) {
        self.inner.set_viewport(x, y, w, h, min_depth, max_depth)
    }
    /// Clamped to the pass area.
    pub fn set_scissor(&mut self, rect: Rect) {
        self.inner.set_scissor(rect)
    }
    pub fn set_stencil_reference(&mut self, value: u32) {
        self.inner.set_stencil_reference(value)
    }
    pub fn set_blend_constant(&mut self, rgba: [f32; 4]) {
        self.inner.set_blend_constant(rgba)
    }
    pub fn set_depth_bias(&mut self, constant: f32, slope: f32, clamp: f32) {
        self.inner.set_depth_bias(constant, slope, clamp)
    }
    pub fn draw(&mut self, vertices: std::ops::Range<u32>, instances: std::ops::Range<u32>) {
        self.inner.draw(vertices, instances)
    }
    pub fn draw_indexed(
        &mut self,
        indices: std::ops::Range<u32>,
        base_vertex: i32,
        instances: std::ops::Range<u32>,
    ) {
        self.inner.draw_indexed(indices, base_vertex, instances)
    }
    /// Needs [`crate::Features::INDIRECT`].
    pub fn draw_indirect(&mut self, args: BufferSlice<'_>, indexed: bool) {
        self.inner.draw_indirect(args, indexed)
    }
    pub fn begin_occlusion(&mut self, set: &QuerySet, index: u32) {
        self.inner.begin_occlusion(set, index)
    }
    pub fn end_occlusion(&mut self) {
        self.inner.end_occlusion()
    }
    /// Bracket raster work with a native pipeline statistics query.
    #[cfg(not(target_vendor = "apple"))]
    pub fn begin_statistics(&mut self, set: &QuerySet, index: u32) {
        self.inner.begin_statistics(set, index)
    }
    #[cfg(not(target_vendor = "apple"))]
    pub fn end_statistics(&mut self) {
        self.inner.end_statistics()
    }
}

pub struct ComputePass<'e> {
    pub(crate) inner: crate::imp::ComputePass<'e>,
}

impl ComputePass<'_> {
    pub fn set_pipeline(&mut self, pipeline: &ComputePipeline) {
        self.inner.set_pipeline(pipeline)
    }
    pub fn bind(&mut self, slot: u32, resource: Bind<'_>) {
        self.inner.bind(slot, resource)
    }
    pub fn dispatch(&mut self, x: u32, y: u32, z: u32) {
        self.inner.dispatch(x, y, z)
    }
    /// Needs [`crate::Features::INDIRECT`]. Tile lists use this.
    pub fn dispatch_indirect(&mut self, args: BufferSlice<'_>) {
        self.inner.dispatch_indirect(args)
    }
    /// Indirect dispatch that writes disjoint outputs from the previous
    /// dispatch in the same pass, skipping the inter-dispatch memory barrier.
    pub fn dispatch_indirect_unordered(&mut self, args: BufferSlice<'_>) {
        self.inner.dispatch_indirect_unordered(args)
    }
}
