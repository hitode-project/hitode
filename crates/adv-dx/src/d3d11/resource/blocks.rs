//! Compressed residency for textures the backend cannot sample in BC form.

use super::*;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

/// A decoded BC subresource upload queued into the caller's command recording so
/// updates execute in strict draw order rather than ahead of recorded draws.
pub struct StagedUpload {
    pub subresource: u32,
    pub extent: [u32; 2],
    pub transfer: adv_device::gpu::ModernTransfer,
}

#[derive(Clone)]
pub struct Blocks {
    desc: Texture,
    data: Arc<Mutex<Data>>,
}

struct CachedView {
    image: Image,
    /// Per-subresource dirty flags: true when `Data::bytes[subresource]` changed
    /// since it was last decoded and uploaded into `image`.
    dirty: Vec<bool>,
}

struct Data {
    bytes: Vec<Option<Vec<u8>>>,
    views: BTreeMap<u32, CachedView>,
    #[cfg(test)]
    decoded_subresources: usize,
}

impl Blocks {
    pub fn new(desc: Texture) -> Self {
        Self {
            desc,
            data: Arc::new(Mutex::new(Data {
                bytes: vec![None; (desc.layers() * desc.levels()) as usize],
                views: BTreeMap::new(),
                #[cfg(test)]
                decoded_subresources: 0,
            })),
        }
    }

    pub fn read(&self, subresource: u32, at: [u32; 3], extent: [u32; 3]) -> Vec<u8> {
        let layout = self.layout(subresource, at, extent);
        let data = self.data.lock().unwrap();
        let mut packed = vec![0; layout.row * layout.rows * extent[2] as usize];
        if let Some(bytes) = &data.bytes[subresource as usize] {
            for (range, row) in layout
                .ranges(extent[2])
                .zip(packed.chunks_exact_mut(layout.row))
            {
                row.copy_from_slice(&bytes[range]);
            }
        }
        packed
    }

    pub fn write(&self, subresource: u32, at: [u32; 3], extent: [u32; 3], packed: &[u8]) {
        let layout = self.layout(subresource, at, extent);
        let mut data = self.data.lock().unwrap();
        let bytes = data.bytes[subresource as usize].get_or_insert_with(|| vec![0; layout.size]);
        for (range, row) in layout
            .ranges(extent[2])
            .zip(packed.chunks_exact(layout.row))
        {
            bytes[range].copy_from_slice(row);
        }
        // Mark only the modified subresource dirty in every cached view image;
        // subsequent uploads stream in draw order so earlier draws still read
        // their original contents while untouched mips/layers stay GPU-resident.
        for cached in data.views.values_mut() {
            cached.dirty[subresource as usize] = true;
        }
    }

    pub fn view_staged(
        &self,
        gpu: &Gpu,
        view: &View,
    ) -> Result<(ImageView, Vec<StagedUpload>), Error> {
        let mut data = self.data.lock().unwrap();
        let format = view.format();
        let bc = native_format(format).unwrap();
        if !data.views.contains_key(&format) {
            let decoded = adv_device::gpu::decoded_bc_format(bc).unwrap();
            let dimension = texture_dimension(self.desc);
            let extent = self.desc.extent(0);
            let image = gpu.device().create_image(&ImageDesc {
                dimension,
                size: Extent {
                    width: extent[0],
                    height: extent[1],
                    depth_or_layers: if dimension == Dimension::D3 {
                        extent[2]
                    } else {
                        self.desc.layers()
                    },
                },
                format: decoded,
                mips: self.desc.levels(),
                samples: 1,
                usage: if cfg!(test) {
                    Usage::SAMPLED | Usage::COPY_DST | Usage::COPY_SRC
                } else {
                    Usage::SAMPLED | Usage::COPY_DST
                },
                view_formats: &[],
                label: "D3D11 decoded BC texture",
            })?;
            let dirty = data.bytes.iter().map(Option::is_some).collect();
            data.views.insert(format, CachedView { image, dirty });
        }
        let Data {
            bytes,
            views,
            #[cfg(test)]
            decoded_subresources,
        } = &mut *data;
        let cached = views.get_mut(&format).unwrap();
        let mut uploads = Vec::new();
        for (subresource, dirty) in cached.dirty.iter_mut().enumerate() {
            if !*dirty {
                continue;
            }
            if let Some(sub_bytes) = &bytes[subresource] {
                let destination = region(&cached.image, self.desc, subresource as u32);
                let extent = destination.extent;
                let pixels = adv_device::gpu::decode_bc(bc, extent, sub_bytes).unwrap();
                let row = pixels.len() as u32 / (extent.height * extent.depth_or_layers);
                let source =
                    transfer_buffer(gpu, row, extent.height, extent.depth_or_layers, &pixels)?;
                uploads.push(StagedUpload {
                    subresource: subresource as u32,
                    extent: [extent.width, extent.height],
                    transfer: adv_device::gpu::ModernTransfer::UploadStaged {
                        source,
                        rows: extent.height,
                        destination,
                    },
                });
                #[cfg(test)]
                {
                    *decoded_subresources += 1;
                }
            }
            *dirty = false;
        }
        let image_view = image_view(&cached.image, view, cached.image.desc().format)?;
        Ok((image_view, uploads))
    }

    fn layout(&self, subresource: u32, at: [u32; 3], extent: [u32; 3]) -> BlockRows {
        let [width, height, depth] = self.desc.extent(subresource % self.desc.levels());
        let unit = self.desc.format().aligned_unit_bytes as usize;
        let pitch = width.div_ceil(4) as usize * unit;
        let slice = height.div_ceil(4) as usize * pitch;
        BlockRows {
            row: extent[0].div_ceil(4) as usize * unit,
            rows: extent[1].div_ceil(4) as usize,
            pitch,
            slice,
            offset: at[2] as usize * slice
                + (at[1] / 4) as usize * pitch
                + (at[0] / 4) as usize * unit,
            size: depth as usize * slice,
        }
    }
}

struct BlockRows {
    row: usize,
    rows: usize,
    pitch: usize,
    slice: usize,
    offset: usize,
    size: usize,
}

impl BlockRows {
    fn ranges(&self, slices: u32) -> impl Iterator<Item = std::ops::Range<usize>> {
        (0..slices as usize).flat_map(move |z| {
            (0..self.rows).map(move |y| {
                let at = self.offset + z * self.slice + y * self.pitch;
                at..at + self.row
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::d3d11::caps::{Coverage, Report};
    use adv_abi::types::{D3D11_TEXTURE2D_DESC, DXGI_SAMPLE_DESC};

    fn solid_bc1(rgb565: u16) -> [u8; 8] {
        let [lo, hi] = rgb565.to_le_bytes();
        // color0 = rgb565, color1 = 0, all 16 pixel indices = 0 (selects color0).
        [lo, hi, 0, 0, 0, 0, 0, 0]
    }

    fn read_subresource(gpu: &Gpu, image: &Image, mip: u32, layer: u32) -> Vec<u8> {
        let width = (image.desc().size.width >> mip).max(1);
        let height = (image.desc().size.height >> mip).max(1);
        let pitch = width * 4;
        let len = (pitch * height) as usize;
        let buf = gpu
            .device()
            .create_buffer(&BufferDesc {
                size: u64::from(pitch * height),
                usage: BufferUsage::COPY_DST,
                memory: Memory::Readback,
                label: "bc1 readback",
            })
            .unwrap();
        gpu.copy_image_to_buffer(image, mip, layer, buf.clone(), pitch)
            .unwrap();
        let done = gpu.completion().unwrap();
        done.recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        // SAFETY: `done` signaled GPU completion of `copy_image_to_buffer`.
        unsafe { &buf.mapped().unwrap().as_ref()[..len] }.to_vec()
    }

    // spec: GFX-CAP-5, GFX-REC-7
    #[test]
    fn partial_bc1_subresource_write_updates_only_dirty_subresource_and_preserves_others() {
        let gpu = match Gpu::request(!cfg!(any(target_vendor = "apple", target_os = "android"))) {
            Ok(gpu) => gpu,
            Err(_) if std::env::var_os("ADV_GPU_REQUIRE_BACKEND").is_none() => return,
            Err(error) => panic!("open gpu: {error:?}"),
        };
        let caps = gpu.device().caps();
        let production = crate::d3d11::caps::production_formats(caps);
        let formats = production.iter().map(|row| row.path()).collect::<Vec<_>>();
        let coverage = Coverage {
            formats: &formats,
            ..Coverage::production()
        };
        let report = Report::derive(caps, coverage).unwrap();
        let desc = Texture::new_2d(
            D3D11_TEXTURE2D_DESC {
                Width: 4,
                Height: 4,
                MipLevels: 2,
                ArraySize: 2,
                Format: 71, // DXGI_FORMAT_BC1_UNORM
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: 0,     // D3D11_USAGE_DEFAULT
                BindFlags: 8, // D3D11_BIND_SHADER_RESOURCE
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
            false,
            &report,
        )
        .unwrap();
        let view = View::new(
            ViewKind::ShaderResource,
            Resource::Texture(desc),
            None,
            &report,
        )
        .unwrap();

        let red = solid_bc1(0xf800);
        let green = solid_bc1(0x07e0);
        let blue = solid_bc1(0x001f);
        let white = solid_bc1(0xffff);
        let yellow = solid_bc1(0xffe0);

        let blocks = Blocks::new(desc);
        // Subresource index = layer * levels + mip:
        // 0 = (layer 0, mip 0, 4x4), 1 = (layer 0, mip 1, 2x2)
        // 2 = (layer 1, mip 0, 4x4), 3 = (layer 1, mip 1, 2x2)
        blocks.write(0, [0, 0, 0], [4, 4, 1], &red);
        blocks.write(1, [0, 0, 0], [2, 2, 1], &green);
        blocks.write(2, [0, 0, 0], [4, 4, 1], &blue);
        blocks.write(3, [0, 0, 0], [2, 2, 1], &white);

        let (_, uploads) = blocks.view_staged(&gpu, &view).ok().expect("staged view");
        assert_eq!(uploads.len(), 4);
        for upload in uploads {
            gpu.transfer(upload.transfer).unwrap();
        }
        let (image_id_initial, decoded_initial) = {
            let data = blocks.data.lock().unwrap();
            (data.views[&71].image.id(), data.decoded_subresources)
        };
        assert_eq!(decoded_initial, 4);

        // Second view with no writes must decode zero additional subresources.
        let (_, uploads) = blocks.view_staged(&gpu, &view).ok().expect("staged view");
        assert!(uploads.is_empty());
        assert_eq!(blocks.data.lock().unwrap().decoded_subresources, 4);

        // Update ONLY subresource 1 (layer 0, mip 1) to yellow.
        blocks.write(1, [0, 0, 0], [2, 2, 1], &yellow);
        let (_, uploads) = blocks.view_staged(&gpu, &view).ok().expect("staged view");
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].subresource, 1);
        let (image_after, decoded_after) = {
            let data = blocks.data.lock().unwrap();
            (data.views[&71].image.clone(), data.decoded_subresources)
        };
        // Before the caller submits the staged transfer in command-stream order,
        // the GPU image still holds the prior contents (green) so earlier recorded
        // draws never sample the later UpdateSubresource write.
        assert_eq!(
            read_subresource(&gpu, &image_after, 1, 0),
            [0, 255, 0, 255].repeat(4)
        );
        for upload in uploads {
            gpu.transfer(upload.transfer).unwrap();
        }
        assert_eq!(
            image_after.id(),
            image_id_initial,
            "partial write must update existing GPU image in place"
        );
        assert_eq!(
            decoded_after, 5,
            "partial write must decode and upload only the 1 modified subresource"
        );

        // Verify GPU pixels across all 4 subresources: only subresource 1 changed.
        assert_eq!(
            read_subresource(&gpu, &image_after, 0, 0),
            [255, 0, 0, 255].repeat(16)
        );
        assert_eq!(
            read_subresource(&gpu, &image_after, 1, 0),
            [255, 255, 0, 255].repeat(4)
        );
        assert_eq!(
            read_subresource(&gpu, &image_after, 0, 1),
            [0, 0, 255, 255].repeat(16)
        );
        assert_eq!(
            read_subresource(&gpu, &image_after, 1, 1),
            [255, 255, 255, 255].repeat(4)
        );
    }
}
