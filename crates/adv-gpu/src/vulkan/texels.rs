//! Buffer and image copies through shaders, for formats whose native copy is
//! slow.
//!
//! Adreno 7xx copies its compressed BGRA images through a linear image that
//! the driver allocates and frees for every command: a 1920x1080 copy took
//! 1.9 ms of the recording thread and as long again on the GPU. Declaring view
//! formats avoids that by dropping compression, and drawing then takes two to
//! four times as long. A pass that writes the texels, or a dispatch that reads
//! them, keeps compression and costs the recording thread microseconds.

use super::*;

const SOURCE: &str = "
struct Region { base: u32, pitch: u32, origin: vec2<u32>, size: vec2<u32>, unused: vec2<u32> }
@group(0) @binding(0) var<uniform> region: Region;
@group(1) @binding(1) var image: texture_2d<f32>;
@group(3) @binding(2) var<storage, read_write> texels: array<u32>;
@group(3) @binding(3) var<storage, read> source: array<u32>;

fn index(at: vec2<u32>) -> u32 { return region.base + at.y * region.pitch + at.x; }

@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.5, 1.0);
}
@fragment fn write_image(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
    return unpack4x8unorm(source[index(vec2<u32>(p.xy) - region.origin)]).bgra;
}
@compute @workgroup_size(16, 8) fn read_image(@builtin(global_invocation_id) id: vec3<u32>) {
    if all(id.xy < region.size) {
        let texel = textureLoad(image, vec2<i32>(region.origin + id.xy), 0);
        texels[index(id.xy)] = pack4x8unorm(texel.bgra);
    }
}
";
const GROUP: (u32, u32) = (16, 8);

/// Pipelines for both directions, owned by the queue.
pub(super) struct Texels {
    write: crate::RenderPipeline,
    read: crate::ComputePipeline,
    regions: Mutex<crate::Ring>,
}

impl Texels {
    fn new(device: &crate::Device) -> Result<Self> {
        let shader = device.create_shader(ShaderDesc {
            source: Source::Wgsl(SOURCE),
            identity: 0xca4a_7910,
            label: "texel copy",
        })?;
        let binding = |slot, kind, stages| Binding { slot, kind, stages };
        let uniform = BindingKind::UniformBuffer;
        // Region parameters never use a storage descriptor.
        let (regions, _) =
            device
                .inner
                .ring_with_usage(64 * 1024, 64 * 1024, BufferUsage::UNIFORM)?;
        Ok(Self {
            // One aligned uniform per rectangle, retired with its command buffer.
            regions: Mutex::new(regions),
            write: device.create_render_pipeline(
                &RenderPipelineDesc {
                    vertex: shader.entry("vs", Stage::Vertex)?,
                    fragment: Some(shader.entry("write_image", Stage::Fragment)?),
                    bindings: vec![
                        binding(0, uniform, Stages::FRAGMENT),
                        binding(
                            3,
                            BindingKind::StorageBuffer { writable: false },
                            Stages::FRAGMENT,
                        ),
                    ],
                    primitive: Primitive {
                        topology: Topology::Triangles,
                        cull: Cull::None,
                        front_ccw: false,
                        wireframe: false,
                        unclipped_depth: false,
                    },
                    colors: [ColorTarget {
                        format: Format::Bgra8Unorm,
                        blend: None,
                        write_mask: 15,
                    }]
                    .into_iter()
                    .collect(),
                    depth_stencil: None,
                    samples: 1,
                    sample_mask: u32::MAX,
                    alpha_to_coverage: false,
                    label: "texel upload",
                },
                None,
            )?,
            read: device.create_compute_pipeline(
                &ComputePipelineDesc {
                    entry: shader.entry("read_image", Stage::Compute)?,
                    bindings: vec![
                        binding(0, uniform, Stages::COMPUTE),
                        binding(
                            1,
                            BindingKind::SampledImage {
                                dimension: Dimension::D2,
                                depth: false,
                                multisampled: false,
                            },
                            Stages::COMPUTE,
                        ),
                        binding(
                            2,
                            BindingKind::StorageBuffer { writable: true },
                            Stages::COMPUTE,
                        ),
                    ],
                    label: "texel readback",
                },
                None,
            )?,
        })
    }
}

/// Whether the driver copies this image through memory of its own.
fn staged_by_driver(context: &Context, image: &ImageDesc) -> bool {
    context.shader_copies && image.format == Format::Bgra8Unorm && image.view_formats.is_empty()
}

impl Encoder {
    /// Writes the region with a render pass. False if this copy needs the
    /// native command.
    pub(super) fn write_texels(
        &mut self,
        src: BufferCopy<'_>,
        dst: ImageCopy<'_>,
        size: Extent,
    ) -> bool {
        staged_by_driver(&self.shared.context, dst.image.desc()) && self.draw_texels(src, dst, size)
    }
    /// Reads the region with a dispatch. False if this copy needs the native
    /// command.
    pub(super) fn read_texels(
        &mut self,
        src: ImageCopy<'_>,
        dst: BufferCopy<'_>,
        size: Extent,
    ) -> bool {
        staged_by_driver(&self.shared.context, src.image.desc())
            && self.dispatch_texels(src, dst, size)
    }

    pub(super) fn draw_texels(
        &mut self,
        src: BufferCopy<'_>,
        dst: ImageCopy<'_>,
        size: Extent,
    ) -> bool {
        let Some((texels, view, region)) = self.texel_copy(src, dst, size, Usage::COLOR) else {
            return false;
        };
        let area = Rect {
            x: dst.origin.0,
            y: dst.origin.1,
            w: size.width,
            h: size.height,
        };
        let desc = RenderPassDesc {
            colors: [ColorAttachment {
                view: &view,
                load: Load::DontCare,
                store: Store::Store,
                resolve: None,
            }]
            .into_iter()
            .collect(),
            depth_stencil: None,
            area,
            timestamps: None,
            label: "texel upload",
        };
        let mut pass = self.render_pass(&desc, 1, 0);
        pass.set_pipeline(&texels.write);
        pass.bind(
            0,
            Bind::Uniform(
                region
                    .buffer()
                    .slice(region.offset()..region.offset() + region.len()),
            ),
        );
        pass.bind(
            3,
            Bind::StorageBuffer(src.buffer.slice(0..src.buffer.desc().size)),
        );
        pass.draw(0..3, 0..1);
        drop(pass);
        self.retain(region);
        true
    }

    pub(super) fn dispatch_texels(
        &mut self,
        src: ImageCopy<'_>,
        dst: BufferCopy<'_>,
        size: Extent,
    ) -> bool {
        let Some((texels, view, region)) = self.texel_copy(dst, src, size, Usage::SAMPLED) else {
            return false;
        };
        let mut pass = self.compute_pass(&ComputePassDesc {
            timestamps: None,
            label: "texel readback",
        });
        pass.set_pipeline(&texels.read);
        pass.bind(
            0,
            Bind::Uniform(
                region
                    .buffer()
                    .slice(region.offset()..region.offset() + region.len()),
            ),
        );
        pass.bind(1, Bind::Sampled(&view));
        pass.bind(
            2,
            Bind::StorageBuffer(dst.buffer.slice(0..dst.buffer.desc().size)),
        );
        pass.dispatch(
            size.width.div_ceil(GROUP.0),
            size.height.div_ceil(GROUP.1),
            1,
        );
        drop(pass);
        self.retain(region);
        true
    }

    /// The pipelines, view and parameters of one copy, or `None` where the
    /// native command has to serve it.
    fn texel_copy(
        &mut self,
        buffer: BufferCopy<'_>,
        image: ImageCopy<'_>,
        size: Extent,
        usage: Usage,
    ) -> Option<(Arc<Texels>, crate::ImageView, crate::Span)> {
        let desc = image.image.desc();
        let pitch = if buffer.row_pitch == 0 {
            size.width * 4
        } else {
            buffer.row_pitch
        };
        if !self.ready()
            || desc.dimension != Dimension::D2
            || desc.samples != 1
            || size.depth_or_layers != 1
            || !desc.usage.contains(usage)
            || buffer.buffer.desc().size
                > u64::from(self.shared.context.native_limits.max_storage_buffer_range)
            || !buffer.buffer.desc().usage.contains(BufferUsage::STORAGE)
            || !buffer.offset.is_multiple_of(4)
            || !pitch.is_multiple_of(4)
        {
            return None;
        }
        // A copy-only buffer can still use the native transfer when the
        // optional shader path has no free descriptor.
        buffer.buffer.inner.0.try_storage_index(true)?;
        let device = crate::Device {
            inner: Device(self.shared.context.clone()),
        };
        let texels = self
            .shared
            .texels
            .get_or_init(|| Texels::new(&device).ok().map(Arc::new))
            .clone()?;
        let view = image
            .image
            .create_view(&ViewDesc {
                format: None,
                dimension: Some(Dimension::D2),
                mips: image.mip..image.mip + 1,
                layers: image.layer..image.layer + 1,
                plane: 0,
            })
            .ok()?;
        let words = [
            u32::try_from(buffer.offset / 4).ok()?,
            pitch / 4,
            image.origin.0,
            image.origin.1,
            size.width,
            size.height,
            0,
            0,
        ];
        let alignment = self
            .shared
            .context
            .native_limits
            .min_uniform_buffer_offset_alignment;
        let mut region = texels
            .regions
            .lock()
            .unwrap()
            .reserve(size_of_val(&words) as u64, alignment)
            .ok()?;
        for (bytes, word) in region.bytes().as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *bytes = word.to_le_bytes();
        }
        Some((texels, view, region))
    }
}
