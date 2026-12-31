//! Guest shadow layouts and coherence for each mapped subresource.
use super::{Access, Error, Map};
use crate::d3d11::{
    abi::D3D11_MAPPED_SUBRESOURCE,
    desc::{Misc, Resource, Usage},
};
use adv_device::surface::{Access as SurfaceAccess, Rect, Residency};
use std::num::NonZeroU32;

#[derive(Clone, Copy)]
pub struct Layout {
    offset: u32,
    row_pitch: u32,
    depth_pitch: u32,
    blocks: (u32, u32),
    depth: u32,
}

impl Layout {
    pub(super) fn rows(self) -> u32 {
        self.blocks.1
    }

    pub fn row_pitch(self) -> u32 {
        self.row_pitch
    }

    pub fn depth_pitch(self) -> u32 {
        self.depth_pitch
    }

    /// The bytes of every slice.
    pub fn size(self) -> u32 {
        self.depth_pitch * self.depth
    }

    pub fn slice(self, storage: u32, depth_slice: u32) -> u32 {
        storage + self.offset + depth_slice * self.depth_pitch
    }

    pub fn depth(self) -> u32 {
        self.depth
    }

    pub(in crate::d3d11) fn full(self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.blocks.0,
            h: self.blocks.1,
        }
    }
}

pub(in crate::d3d11) fn coherent(resource: Resource) -> bool {
    resource.usage() == Usage::Staging || resource.misc().contains(Misc::GDI_COMPATIBLE)
}

pub(in crate::d3d11) fn has_shadow(resource: Resource) -> bool {
    resource.usage() == Usage::Dynamic || coherent(resource)
}

pub struct Layouts {
    resource: Resource,
    layouts: Box<[Layout]>,
    size: u32,
}

impl Layouts {
    pub fn new(resource: Resource, alignment: NonZeroU32) -> Option<Self> {
        if !has_shadow(resource) {
            return None;
        }
        let mut layouts = Vec::with_capacity(resource.subresources() as usize);
        let mut offset = 0u32;
        for subresource in 0..resource.subresources() {
            let (width, height, depth, row_bytes) = match resource {
                Resource::Buffer(buffer) => (buffer.size(), 1, 1, buffer.size()),
                Resource::Texture(texture) => {
                    let mip = subresource % texture.levels();
                    let [width, height, depth] = texture.extent(mip);
                    let format = texture.format();
                    let blocks = (
                        width.div_ceil(u32::from(format.alignment[0])),
                        height.div_ceil(u32::from(format.alignment[1])),
                    );
                    (
                        blocks.0,
                        blocks.1,
                        depth,
                        blocks.0 * u32::from(format.aligned_unit_bytes),
                    )
                }
            };
            let row_pitch = match resource {
                Resource::Buffer(_) => row_bytes,
                Resource::Texture(_) => row_bytes
                    .div_ceil(alignment.get())
                    .checked_mul(alignment.get())?,
            };
            let depth_pitch = row_pitch.checked_mul(height)?;
            layouts.push(Layout {
                offset,
                row_pitch,
                depth_pitch,
                blocks: (width, height),
                depth,
            });
            offset = offset.checked_add(depth_pitch.checked_mul(depth)?)?;
        }
        Some(Self {
            resource,
            layouts: layouts.into_boxed_slice(),
            // The guest heap aligns to 8 bytes, but Map requires 16.
            size: offset.checked_add(8)?,
        })
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    pub fn attach(self, allocation: u32) -> Storage {
        let subresources = self
            .layouts
            .into_iter()
            .map(|layout| Subresource {
                layout,
                dynamic: DynamicResidency::Current,
                needs_zero: false,
                #[cfg(feature = "gpu")]
                mirror_only: false,
                #[cfg(feature = "gpu")]
                shadow_revision: 0,
                #[cfg(feature = "gpu")]
                mapped: false,
                staging: if coherent(self.resource) {
                    (0..layout.depth).map(|_| Residency::cpu()).collect()
                } else {
                    Box::default()
                },
            })
            .collect();
        Storage {
            resource: self.resource,
            allocation,
            subresources,
            #[cfg(feature = "gpu")]
            texture_upload: None,
        }
    }
}

struct Subresource {
    layout: Layout,
    dynamic: DynamicResidency,
    needs_zero: bool,
    #[cfg(feature = "gpu")]
    mirror_only: bool,
    #[cfg(feature = "gpu")]
    shadow_revision: u64,
    #[cfg(feature = "gpu")]
    mapped: bool,
    staging: Box<[Residency<u32>]>,
}

#[derive(PartialEq, Eq)]
enum DynamicResidency {
    Current,
    CpuNewer,
    GpuNewer,
}

pub struct Storage {
    resource: Resource,
    allocation: u32,
    subresources: Box<[Subresource]>,
    /// Dynamic textures have a single subresource. Only a full capture
    /// establishes the identity of the image at the end of the command stream.
    #[cfg(feature = "gpu")]
    texture_upload: Option<TextureUpload>,
}

#[cfg(feature = "gpu")]
#[derive(Clone, Copy)]
pub(in crate::d3d11) enum TextureUpload {
    Probe(u64),
    Content(u64, u128),
    PossibleFill(u64, u128),
    Fill(u64, u64),
    Changing(u8),
}

#[cfg(feature = "gpu")]
impl TextureUpload {
    // Independent lanes let the compiler check a repeated word with SIMD.
    // Every byte, including pitch padding, participates in the comparison.
    fn filled(bytes: &[u8], value: u64) -> bool {
        let (blocks, tail) = bytes.as_chunks::<128>();
        let mut diff = [0u64; 16];
        for block in blocks {
            for (lane, word) in diff.iter_mut().zip(block.as_chunks::<8>().0) {
                *lane |= u64::from_ne_bytes(*word) ^ value;
            }
        }
        diff == [0; 16]
            && tail
                .iter()
                .zip(value.to_ne_bytes().iter().cycle())
                .all(|(a, b)| a == b)
    }

    fn capture(previous: Option<Self>, bytes: &[u8]) -> (Self, bool) {
        use xxhash_rust::xxh3::{xxh3_64, xxh3_128};
        let mut probe = 0;
        if bytes.len() > 4096 {
            // A changed sample rules out reuse. A hit must check the full shadow.
            if let Some(Self::Changing(n)) = previous
                && n > 1
            {
                return (Self::Changing(n - 1), false);
            }
            let mut sample = [0; 256];
            for (i, part) in sample.as_chunks_mut::<16>().0.iter_mut().enumerate() {
                let start = (bytes.len() - 16) * i / 15;
                part.copy_from_slice(&bytes[start..start + 16]);
            }
            probe = xxh3_64(&sample);
            match previous {
                Some(Self::Fill(p, word)) if p == probe => {
                    return if Self::filled(bytes, word) {
                        (Self::Fill(p, word), true)
                    } else {
                        (Self::Changing(8), false)
                    };
                }
                Some(Self::Probe(p)) if p == probe => {
                    // Uniform samples can also be sparse animation. Wait for a
                    // full content match before testing the fill pattern once.
                    if sample
                        .as_chunks::<16>()
                        .0
                        .iter()
                        .all(|part| part[..8] == part[8..])
                    {
                        return (Self::PossibleFill(probe, xxh3_128(bytes)), false);
                    }
                }
                Some(Self::Content(p, _) | Self::PossibleFill(p, _)) if p == probe => {}
                _ => return (Self::Probe(probe), false),
            }
        }
        let digest = xxh3_128(bytes);
        if let Some(Self::Content(_, old) | Self::PossibleFill(_, old)) = previous {
            if old == digest {
                if matches!(previous, Some(Self::PossibleFill(..))) {
                    let word = u64::from_ne_bytes(*bytes.first_chunk().unwrap());
                    if Self::filled(bytes, word) {
                        return (Self::Fill(probe, word), true);
                    }
                }
                return (Self::Content(probe, digest), true);
            }
            // Motion outside the probe should not cost a full scan every frame.
            if bytes.len() > 4096 {
                return (Self::Changing(8), false);
            }
        }
        (Self::Content(probe, digest), false)
    }
}

impl Storage {
    pub(in crate::d3d11) fn allocation(&self) -> u32 {
        self.allocation
    }

    pub fn pointer(&self) -> u32 {
        self.allocation.next_multiple_of(16)
    }

    pub(in crate::d3d11) fn mark_needs_zero(&mut self) {
        for sub in &mut self.subresources {
            sub.needs_zero = true;
        }
    }

    pub(in crate::d3d11) fn clear_needs_zero(&mut self, subresource: u32) {
        self.subresources[subresource as usize].needs_zero = false;
    }

    pub(in crate::d3d11) fn take_needs_zero(&mut self, subresource: u32) -> bool {
        std::mem::take(&mut self.subresources[subresource as usize].needs_zero)
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn mirror_only(&self, subresource: u32) -> bool {
        self.subresources[subresource as usize].mirror_only
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn set_mirror_only(&mut self, subresource: u32, value: bool) {
        self.subresources[subresource as usize].mirror_only = value;
    }

    pub(in crate::d3d11) fn initialize<E>(
        &mut self,
        subresource: u32,
        bytes: &[u8],
        mut write: impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let entry = &mut self.subresources[subresource as usize];
        entry.needs_zero = false;
        #[cfg(feature = "gpu")]
        {
            entry.mirror_only = false;
        }
        let layout = entry.layout;
        let row_bytes = bytes.len() / (layout.rows() * layout.depth) as usize;
        for (i, row) in bytes.chunks_exact(row_bytes).enumerate() {
            let y = i as u32 % layout.rows();
            let z = i as u32 / layout.rows();
            write(layout.slice(self.pointer(), z) + y * layout.row_pitch, row)?;
        }
        Ok(())
    }

    pub(in crate::d3d11) fn layout(&self, subresource: u32) -> Layout {
        self.subresources[subresource as usize].layout
    }

    pub fn map(
        &mut self,
        subresource: u32,
        mode: u32,
        flags: u32,
        busy: bool,
        download: impl FnMut(Layout, u32, &[Rect]) -> Result<(), Error>,
    ) -> Result<D3D11_MAPPED_SUBRESOURCE, Error> {
        let request = Map::admit(self.resource, subresource, mode, flags)?;
        request.check_busy(busy)?;
        let mut download = download;
        if let Map::Staging { access, .. } = request {
            let access = match access {
                Access::Read => SurfaceAccess::Read,
                Access::Write | Access::ReadWrite => SurfaceAccess::Write,
            };
            return self.cpu_access(subresource, access, &mut download);
        }
        let entry = &mut self.subresources[subresource as usize];
        if entry.dynamic == DynamicResidency::GpuNewer {
            let layout = entry.layout;
            for slice in 0..layout.depth {
                download(layout, slice, &[layout.full()])?;
            }
        }
        entry.dynamic = DynamicResidency::CpuNewer;
        #[cfg(feature = "gpu")]
        {
            entry.shadow_revision += 1;
            entry.mapped = true;
        }
        Ok(self.mapped(subresource))
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn capture_revision(&self) -> Option<u64> {
        let entry = &self.subresources[0];
        (!entry.mapped).then_some(entry.shadow_revision)
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn unmap(&mut self, subresource: u32) {
        self.subresources[subresource as usize].mapped = false;
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn shadow_written(&mut self, subresource: u32) {
        self.subresources[subresource as usize].shadow_revision += 1;
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn dynamic_shadow_stale(&self, subresource: u32) -> bool {
        self.subresources[subresource as usize].dynamic == DynamicResidency::GpuNewer
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn dynamic_cpu_newer(&self, subresource: u32) -> bool {
        self.subresources[subresource as usize].dynamic == DynamicResidency::CpuNewer
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn dynamic_gpu_write(&mut self, subresource: u32) {
        self.texture_upload = None;
        self.subresources[subresource as usize].dynamic = DynamicResidency::GpuNewer;
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn texture_capture(
        &self,
        shadow: Option<&[u8]>,
    ) -> (Option<TextureUpload>, bool) {
        let Some(bytes) = shadow else {
            return (None, false);
        };
        let (upload, reuse) = TextureUpload::capture(self.texture_upload, bytes);
        (Some(upload), reuse)
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn dynamic_uploaded(
        &mut self,
        subresource: u32,
        identity: Option<TextureUpload>,
    ) {
        self.texture_upload = identity;
        self.subresources[subresource as usize].dynamic = DynamicResidency::Current;
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn sync_dynamic<E>(
        &mut self,
        subresource: u32,
        mut upload: impl FnMut(Layout, u32, &[Rect]) -> Result<(), E>,
    ) -> Result<(), E> {
        let entry = &mut self.subresources[subresource as usize];
        if entry.dynamic == DynamicResidency::CpuNewer {
            let layout = entry.layout;
            for slice in 0..layout.depth {
                upload(layout, slice, &[layout.full()])?;
            }
            self.dynamic_uploaded(subresource, None);
        }
        Ok(())
    }

    fn mapped(&self, subresource: u32) -> D3D11_MAPPED_SUBRESOURCE {
        let layout = self.layout(subresource);
        D3D11_MAPPED_SUBRESOURCE {
            pData: layout.slice(self.pointer(), 0),
            RowPitch: layout.row_pitch,
            DepthPitch: layout.depth_pitch,
        }
    }

    pub(in crate::d3d11) fn cpu_access<E>(
        &mut self,
        index: u32,
        access: SurfaceAccess,
        mut download: impl FnMut(Layout, u32, &[Rect]) -> Result<(), E>,
    ) -> Result<D3D11_MAPPED_SUBRESOURCE, E> {
        let subresource = &mut self.subresources[index as usize];
        let layout = subresource.layout;
        for slice in &mut subresource.staging {
            slice.cpu_access(layout.full(), access, |&slice, parts| {
                download(layout, slice, parts)
            })?;
        }
        Ok(self.mapped(index))
    }

    pub fn attach_staging_gpu(&mut self, subresource: u32) {
        let subresource = &mut self.subresources[subresource as usize];
        for (index, slice) in subresource.staging.iter_mut().enumerate() {
            slice.attach_gpu(subresource.layout.blocks, index as u32);
        }
    }

    #[cfg(feature = "gpu")]
    pub(in crate::d3d11) fn staging_gpu_overwrite(&mut self, subresource: u32) {
        let entry = &mut self.subresources[subresource as usize];
        entry.needs_zero = false;
        entry.mirror_only = false;
        for slice in &mut entry.staging {
            slice.gpu_overwrite();
        }
    }

    pub fn staging_gpu_access(
        &mut self,
        subresource: u32,
        access: SurfaceAccess,
        mut upload: impl FnMut(Layout, u32, &[Rect]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let subresource = &mut self.subresources[subresource as usize];
        #[cfg(feature = "gpu")]
        if access == SurfaceAccess::Write {
            subresource.mirror_only = false;
        }
        let layout = subresource.layout;
        for slice in &mut subresource.staging {
            slice.gpu_access(layout.full(), access, |&slice, parts| {
                upload(layout, slice, parts)
            })?;
        }
        Ok(())
    }
}

// spec: GFX-REC-7
#[cfg(all(test, feature = "gpu"))]
#[test]
fn texture_probes_reject_motion_but_never_admit_reuse_alone() {
    use TextureUpload::*;
    let mut bytes = [0; 8192];
    let mut previous = None;
    for frame in 0..16 {
        bytes[0] = frame;
        let (upload, hit) = TextureUpload::capture(previous, &bytes);
        assert!(matches!(upload, Probe(_)) && !hit);
        previous = Some(upload);
    }
    let (known, hit) = TextureUpload::capture(previous, &bytes);
    assert!(!hit);
    assert!(TextureUpload::capture(Some(known), &bytes).1);
    bytes[128] = 1;
    let (changed, hit) = TextureUpload::capture(Some(known), &bytes);
    assert!(matches!(changed, Changing(_)) && !hit);

    let mut fill = [1, 2, 3, 4u8].repeat(2050);
    let (probe, _) = TextureUpload::capture(None, &fill);
    let (candidate, hit) = TextureUpload::capture(Some(probe), &fill);
    assert!(matches!(candidate, PossibleFill(..)) && !hit);
    let (known, hit) = TextureUpload::capture(Some(candidate), &fill);
    assert!(matches!(known, Fill(..)) && hit);
    assert!(TextureUpload::capture(Some(known), &fill).1);
    fill[672] ^= 1;
    assert!(!TextureUpload::capture(Some(known), &fill).1);
}
