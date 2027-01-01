//! Exact comparison of recorded commands.
//!
//! Two commands compare equal when they name the same resources and hold the
//! same values, so they give the same result from the same contents. The
//! caller compares the contents of GPU resources. Both commands keep their
//! resources alive, so an address cannot belong to two of them. Every struct
//! is destructured in full: a new field does not compile until it is compared.

use super::*;

fn bits<const N: usize>(values: &[f32; N]) -> [u32; N] {
    values.map(f32::to_bits)
}

fn same_option<T>(a: Option<&T>, b: Option<&T>, same: impl Fn(&T, &T) -> bool) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same(a, b),
        (None, None) => true,
        _ => false,
    }
}

impl BufferRange {
    pub(in crate::gpu::native) fn same_range(&self, other: &Self) -> bool {
        self.range == other.range && self.buffer.same_buffer(&other.buffer)
    }
}

impl StorageBinding {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Image(a), Self::Image(b)) => a.same_view(b),
            (Self::Buffer(a), Self::Buffer(b)) => a.same_range(b),
            (Self::Window(a), Self::Window(b)) => a.same_content(b),
            // An alias belongs to one command.
            _ => false,
        }
    }
}

impl<T, const N: usize> Slots<T, N> {
    fn same(&self, other: &Self, same: impl Fn(&T, &T) -> bool) -> bool {
        self.0.len() == other.0.len()
            && (self.0.iter().zip(&other.0)).all(|((n, a), (m, b))| n == m && same(a, b))
    }
}

impl SlotBindings {
    pub fn repeats(&self, other: &Self) -> bool {
        let Self {
            uniforms,
            images,
            samplers,
            storage,
        } = self;
        images.same(&other.images, ImageView::same_view)
            && samplers.same(&other.samplers, Sampler::same_sampler)
            && uniforms.same(&other.uniforms, BufferWindow::same_content)
            && storage.same(&other.storage, StorageBinding::same)
    }
}

impl ModernColor {
    fn same(&self, other: &Self) -> bool {
        let Self {
            view,
            blend,
            write_mask,
            load,
            store,
        } = self;
        let keeps = |load: &Load<[f64; 4]>| matches!(load, Load::Load);
        view.same_view(&other.view)
            && *blend == other.blend
            && *write_mask == other.write_mask
            && keeps(load)
            && keeps(&other.load)
            && *store == other.store
    }
}

impl ModernDepth {
    fn same(&self, other: &Self) -> bool {
        let Self {
            view,
            state,
            depth: (depth_load, depth_store),
            stencil: (stencil_load, stencil_store),
            read_only,
        } = self;
        view.same_view(&other.view)
            && *state == other.state
            && matches!((depth_load, &other.depth.0), (Load::Load, Load::Load))
            && matches!((stencil_load, &other.stencil.0), (Load::Load, Load::Load))
            && (*depth_store, *stencil_store) == (other.depth.1, other.stencil.1)
            && *read_only == other.read_only
    }
}

impl ModernDraw {
    /// Whether attachments are all the draw writes and its inputs are known.
    /// Queries, storage writes, and GPU arguments need every execution.
    pub fn repeatable(&self) -> bool {
        self.occlusion.is_none()
            && self.predicate.is_none()
            && matches!(self.arguments, DrawArguments::Direct { .. })
            && self.vertex.writes.is_empty()
            && (self.fragment.as_ref()).is_none_or(|shader| shader.writes.is_empty())
    }

    pub fn repeats(&self, other: &Self) -> bool {
        let Self {
            state_ids,
            vertex,
            fragment,
            colors,
            color_slots,
            depth,
            samples,
            sample_mask,
            inexact_sample_mask,
            alpha_to_coverage,
            primitive,
            area,
            viewport,
            scissor,
            stencil_reference,
            blend_constant,
            depth_bias,
            arguments,
            index,
            occlusion: _,
            predicate: _,
        } = self;
        let arguments = match (arguments, &other.arguments) {
            (
                DrawArguments::Direct {
                    vertices,
                    instances,
                    base_vertex,
                },
                DrawArguments::Direct {
                    vertices: v,
                    instances: i,
                    base_vertex: b,
                },
            ) => vertices == v && instances == i && base_vertex == b,
            _ => false,
        };
        self.repeatable()
            && other.repeatable()
            && arguments
            && *state_ids == other.state_ids
            && Arc::ptr_eq(vertex, &other.vertex)
            && same_option(fragment.as_ref(), other.fragment.as_ref(), Arc::ptr_eq)
            && colors.len() == other.colors.len()
            && colors.iter().zip(&other.colors).all(|(a, b)| a.same(b))
            && *color_slots == other.color_slots
            && same_option(depth.as_ref(), other.depth.as_ref(), ModernDepth::same)
            && *samples == other.samples
            && *sample_mask == other.sample_mask
            && *inexact_sample_mask == other.inexact_sample_mask
            && *alpha_to_coverage == other.alpha_to_coverage
            && *primitive == other.primitive
            && *area == other.area
            && bits(viewport) == bits(&other.viewport)
            && *scissor == other.scissor
            && *stencil_reference == other.stencil_reference
            && bits(blend_constant) == bits(&other.blend_constant)
            && bits(depth_bias) == bits(&other.depth_bias)
            && same_option(index.as_ref(), other.index.as_ref(), |(a, f), (b, g)| {
                f == g && a.same_content(b)
            })
    }
}

impl ImageRegion {
    fn same(&self, other: &Self) -> bool {
        let Self {
            image,
            mip,
            layer,
            origin,
            extent,
        } = self;
        image.id() == other.image.id()
            && (*mip, *layer) == (other.mip, other.layer)
            && *origin == other.origin
            && *extent == other.extent
    }
}

impl ModernTransfer {
    /// Whether the destination is all the transfer writes and its inputs are
    /// known. A streamed upload gives its staging memory back instead.
    pub fn repeatable(&self) -> bool {
        match self {
            Self::CopyImage { .. }
            | Self::CopyBuffer { .. }
            | Self::ClearColor { .. }
            | Self::ClearDepth { .. } => true,
            Self::CopyBufferWindow { destination, .. } => {
                matches!(destination, BufferWindow::Native(_))
            }
            Self::CopyImageBits { .. }
            | Self::Upload { .. }
            | Self::UploadStaged { .. }
            | Self::UploadDepthStencil { .. }
            | Self::Download { .. }
            | Self::DownloadDepthStencil { .. }
            | Self::FillBuffer { .. } => false,
        }
    }

    pub fn repeats(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::CopyImage {
                    source,
                    destination,
                },
                Self::CopyImage {
                    source: from,
                    destination: to,
                },
            ) => source.same(from) && destination.same(to),
            (
                Self::CopyBuffer {
                    source,
                    destination,
                    offset,
                },
                Self::CopyBuffer {
                    source: from,
                    destination: to,
                    offset: at,
                },
            ) => source.same_range(from) && destination.same_buffer(to) && offset == at,
            (
                Self::CopyBufferWindow {
                    source,
                    destination: BufferWindow::Native(destination),
                },
                Self::CopyBufferWindow {
                    source: from,
                    destination: BufferWindow::Native(to),
                },
            ) => destination.same_range(to) && source.same_content(from),
            (
                Self::ClearColor { view, value, area },
                Self::ClearColor {
                    view: v,
                    value: c,
                    area: a,
                },
            ) => view.same_view(v) && value.map(f64::to_bits) == c.map(f64::to_bits) && area == a,
            (
                Self::ClearDepth {
                    view,
                    depth,
                    stencil,
                    area,
                },
                Self::ClearDepth {
                    view: v,
                    depth: d,
                    stencil: s,
                    area: a,
                },
            ) => {
                view.same_view(v)
                    && depth.map(f32::to_bits) == d.map(f32::to_bits)
                    && stencil == s
                    && area == a
            }
            _ => false,
        }
    }
}
