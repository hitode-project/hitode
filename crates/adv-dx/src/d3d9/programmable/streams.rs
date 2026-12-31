//! Immutable stream capture shared by translated and generated shaders.
//! A fixed UP record may need padding between vertices for GPU vertex fetch.
use super::*;

/// The declaration determines which streams to capture and their byte
/// extents. Stride, instance rates, backing buffers and locks are draw state.
pub(in crate::d3d9) struct VertexLayout {
    pub(super) key: VertexKey,
    pub(super) inputs: Vec<Input>,
    pub(super) formats: Arc<[(u32, AttributeFormat)]>,
    streams: smallvec::SmallVec<[Stream; 1]>,
}

struct Stream {
    slot: usize,
    minimum: u32,
    attributes: Vec<Attribute>,
}

impl VertexLayout {
    pub(super) fn new(key: VertexKey, inputs: Vec<Input>) -> Self {
        let mut streams = smallvec::SmallVec::new();
        for slot in 0..16 {
            let attributes: Vec<_> = inputs
                .iter()
                .filter(|i| i.stream == slot)
                .map(|i| Attribute {
                    location: i.register,
                    offset: i.offset,
                    format: i.format,
                })
                .collect();
            if let Some(minimum) = attributes.iter().map(|a| a.offset + a.format.size()).max() {
                streams.push(Stream {
                    slot,
                    minimum,
                    attributes,
                });
            }
        }
        let formats = inputs.iter().map(|i| (i.register, i.format)).collect();
        Self {
            key,
            inputs,
            formats,
            streams,
        }
    }
}

pub(super) fn capture(
    env: &ServiceEnv<'_>,
    hot: &HotDevice,
    layout: &VertexLayout,
    up: Option<(u64, u32)>,
    start: u32,
    vertices: std::ops::RangeInclusive<u32>,
    instanced: bool,
    fixed: bool,
) -> Result<Vec<VertexStream>, u32> {
    let (first, last) = vertices.into_inner();
    let mut streams = Vec::with_capacity(layout.streams.len());
    let mut total = 0u32;
    for spec in &layout.streams {
        let (n, minimum) = (spec.slot, spec.minimum);
        let (data, stride, available) = if let Some((data, stride)) = up {
            if n != 0 || data == 0 || stride == 0 {
                return Err(INVALID);
            }
            (data, stride, u32::MAX)
        } else {
            let stream = hot.buffers.streams[n];
            let Some(Payload::Buffer(buffer)) = stream
                .buffer
                .and_then(|id| com(env).get_identity(&env.services.objects, id))
            else {
                return Err(INVALID);
            };
            if buffer.locks != 0 || stream.offset > buffer.len {
                return Err(INVALID);
            }
            (
                buffer
                    .storage
                    .checked_add(u64::from(stream.offset))
                    .ok_or(INVALID)?,
                stream.stride,
                buffer.len - stream.offset,
            )
        };
        let unaligned_up = fixed && up.is_some() && !stride.is_multiple_of(4);
        if stride > 2048
            || (!unaligned_up && !stride.is_multiple_of(4))
            || (stride != 0 && stride < minimum)
        {
            return Err(INVALID);
        }
        let instance = instanced && hot.buffers.frequencies[n] & buffers::INSTANCE_DATA != 0;
        let (start, first, last) = if instance {
            (0, 0, buffers::instances(&hot.buffers) - 1)
        } else {
            (start, first, last)
        };
        let offset = u64::from(start)
            .checked_add(u64::from(first))
            .and_then(|v| v.checked_mul(u64::from(stride)))
            .ok_or(INVALID)?;
        let bytes = (last - first)
            .checked_mul(stride)
            .and_then(|v| v.checked_add(minimum))
            .ok_or(INVALID)?;
        if up.is_none()
            && offset
                .checked_add(u64::from(bytes))
                .is_none_or(|end| end > u64::from(available))
        {
            return Err(INVALID);
        }
        let upload_stride = stride.next_multiple_of(4);
        let upload_bytes = if unaligned_up {
            (last - first + 1)
                .checked_mul(upload_stride)
                .ok_or(INVALID)?
        } else {
            bytes
        };
        total = total
            .checked_add(upload_bytes)
            .filter(|&v| v <= 16 * 1024 * 1024)
            .ok_or(INVALID)?;
        let at = data.checked_add(offset).ok_or(INVALID)?;
        env.vm
            .mem()
            .check_read(at, u64::from(bytes))
            .map_err(|_| INVALID)?;
        let repack = unaligned_up.then_some((stride as usize, upload_stride as usize));
        let mut raw = hot.fixed.capture_stream(env, at, bytes, repack)?;
        if instanced && stride != 0 && !bytes.is_multiple_of(stride) {
            // Metal bounds vertex fetches by complete strides, including the
            // final record whose unused trailing bytes need no guest storage.
            raw.resize(bytes.next_multiple_of(stride) as usize, 0);
        }
        streams.push(VertexStream {
            instance,
            bytes: raw,
            stride: upload_stride,
            attributes: spec.attributes.clone(),
        });
    }
    Ok(streams)
}
