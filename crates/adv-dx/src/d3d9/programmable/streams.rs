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

#[derive(Clone, Copy)]
pub(in crate::d3d9) enum UpSource {
    Win32(GuestPtr<u8>, u32),
    Win64(adv_abi::guest::GuestPtr64<u8>, u32),
}

impl UpSource {
    pub(super) fn stride(self) -> u32 {
        match self {
            Self::Win32(_, stride) | Self::Win64(_, stride) => stride,
        }
    }
}

pub(super) fn capture(
    env: &Env<'_>,
    hot: &HotDevice,
    layout: &VertexLayout,
    up: Option<UpSource>,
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
        if let Some(UpSource::Win64(data, stride)) = up {
            if n != 0 || data.is_null() || stride == 0 {
                return Err(INVALID);
            }
            let unaligned_up = fixed && !stride.is_multiple_of(4);
            if stride > 2048 || (!unaligned_up && !stride.is_multiple_of(4)) || stride < minimum {
                return Err(INVALID);
            }
            let offset = u64::from(start)
                .checked_add(u64::from(first))
                .and_then(|v| v.checked_mul(u64::from(stride)))
                .ok_or(INVALID)?;
            let bytes = (last - first)
                .checked_mul(stride)
                .and_then(|v| v.checked_add(minimum))
                .ok_or(INVALID)?;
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
            let at = data.addr().checked_add(offset).ok_or(INVALID)?;
            let space = crate::win64::caller_memory(env.ext).ok_or(INVALID)?;
            let mut raw = vec![0u8; bytes as usize];
            space.borrow().read(at, &mut raw).map_err(|_| INVALID)?;
            let packed = if unaligned_up {
                let stride = stride as usize;
                let aligned = upload_stride as usize;
                let mut packed = vec![0; raw.len().div_ceil(stride) * aligned];
                for (source, dst) in raw.chunks(stride).zip(packed.chunks_mut(aligned)) {
                    dst[..source.len()].copy_from_slice(source);
                }
                packed
            } else {
                raw
            };
            let key = xxhash_rust::xxh3::xxh3_128(&packed);
            streams.push(VertexStream {
                instance: false,
                bytes: adv_device::gpu::VertexBytes::captured(packed, key),
                stride: upload_stride,
                attributes: spec.attributes.clone(),
            });
            continue;
        }
        let (data, stride, available) = if let Some(UpSource::Win32(data, stride)) = up {
            if n != 0 || data.is_null() || stride == 0 {
                return Err(INVALID);
            }
            (data.addr(), stride, u32::MAX)
        } else {
            let stream = hot.buffers.streams[n];
            let Some(Payload::Buffer(buffer)) = stream
                .buffer
                .and_then(|id| com(env).get_identity(&env.sys.objects, id))
            else {
                return Err(INVALID);
            };
            if buffer.locks != 0 || stream.offset > buffer.len {
                return Err(INVALID);
            }
            (
                buffer.storage.checked_add(stream.offset).ok_or(INVALID)?,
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
        let offset = start
            .checked_add(first)
            .and_then(|v| v.checked_mul(stride))
            .ok_or(INVALID)?;
        let bytes = (last - first)
            .checked_mul(stride)
            .and_then(|v| v.checked_add(minimum))
            .ok_or(INVALID)?;
        if offset.checked_add(bytes).is_none_or(|end| end > available) {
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
        adv_abi::guest::check_range(env.cpu, at, bytes, Prot::READ).map_err(|_| INVALID)?;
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
