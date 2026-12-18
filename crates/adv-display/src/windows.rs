//! Guest windows as compositor layers of their own (WINE-GFX-10). A window's
//! pixels go once into a presentable image; the compositor places and scales
//! it like a native window, apart from the game's scaling and upscaling.
use crate::Rect;
use crate::compositor::{AcquiredImage, LayerId};
use crate::plan::{FrameInfo, Rotation, Scale, Tiles, Transform};
use crate::stages::output;
use adv_gpu::{
    Device, Extent, PresentPool, Queue, RenderPassDesc, RenderPipeline,
    encode::{BufferCopy, ColorAttachment, ImageCopy, Load, Store},
    resource::{BufferDesc, BufferUsage, Memory},
};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone)]
pub enum WindowPixels {
    /// Top-down `Bgra32` rows of `size.0 * 4` bytes.
    Software(Arc<[u8]>),
    /// Snapshot GPU image owned by the display's device (WINE-GFX-10).
    Gpu(adv_gpu::Image),
}

#[derive(Clone)]
pub struct Window {
    pub id: u32,
    pub size: (u32, u32),
    pub pixels: WindowPixels,
    /// Premultiplied alpha in `pixels` instead of opaque fill.
    pub layered: bool,
    /// Changes whenever `pixels` do.
    pub version: u64,
}

#[derive(Default)]
pub(crate) struct Windows {
    /// Each window's images and the version the newest one holds.
    images: HashMap<u32, (PresentPool, u64)>,
    /// The latest encoded frame's windows.
    pub(crate) current: Vec<Window>,
}

impl Windows {
    /// Mark the windows of `info` whose pixels no image holds yet.
    pub(crate) fn changes(&self, info: &mut FrameInfo, windows: &[Window]) {
        for (geometry, window) in info.windows.iter_mut().zip(windows) {
            geometry.changed = self.images.get(&window.id).is_none_or(|(pool, version)| {
                *version != window.version || {
                    let d = pool.description();
                    (d.width, d.height) != window.size
                }
            });
        }
    }

    /// Write the changed windows into images for the compositor, coalescing
    /// their uploads into `ring` and the frame's `encoder`. A window whose
    /// images are all on screen waits for the next frame.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn upload(
        &mut self,
        (device, queue): (&Device, &mut Queue),
        output_pipeline: &RenderPipeline,
        ring: &mut adv_gpu::Ring,
        encoder: &mut Option<adv_gpu::Encoder>,
        spans: &mut Vec<adv_gpu::Span>,
        fallback_buffers: &mut Vec<adv_gpu::Buffer>,
        info: &FrameInfo,
        windows: Vec<Window>,
        images: &mut Vec<AcquiredImage>,
    ) -> adv_gpu::Result<()> {
        self.images
            .retain(|id, _| windows.iter().any(|w| w.id == *id));
        for (geometry, window) in info.windows.iter().zip(&windows) {
            if !geometry.changed {
                continue;
            }
            let (width, height) = window.size;
            let (pool, version) = match self.images.get_mut(&window.id) {
                Some(entry)
                    if {
                        let d = entry.0.description();
                        (d.width, d.height) == window.size
                    } =>
                {
                    entry
                }
                _ => {
                    let pool = device.create_present_pool(&adv_gpu::present::PoolDesc {
                        color: None,
                        width,
                        height,
                        format: adv_gpu::present::COLOR_FORMAT,
                        count: 3,
                        storage: false,
                        label: "guest window",
                    })?;
                    self.images.insert(window.id, (pool, 0));
                    self.images.get_mut(&window.id).unwrap()
                }
            };
            let Some(image) = pool.acquire(queue)? else {
                continue;
            };
            let extent = Extent {
                width,
                height,
                depth_or_layers: 1,
            };
            let enc = encoder.get_or_insert_with(|| queue.encoder("display"));
            match &window.pixels {
                WindowPixels::Software(pixels) => {
                    let swizzle = |bytes: &mut [u8]| {
                        // GDI leaves alpha undefined on non-layered windows; layered windows
                        // carry premultiplied alpha.
                        for (out, pixel) in bytes
                            .as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .zip(pixels.as_chunks::<4>().0)
                        {
                            let a = if window.layered { pixel[3] } else { 255 };
                            *out = if adv_gpu::present::COLOR_FORMAT == adv_gpu::Format::Rgba8Unorm
                            {
                                [pixel[2], pixel[1], pixel[0], a]
                            } else {
                                [pixel[0], pixel[1], pixel[2], a]
                            };
                        }
                    };
                    let dst = ImageCopy {
                        image: image.image(),
                        mip: 0,
                        layer: 0,
                        origin: (0, 0, 0),
                    };
                    match ring.reserve(pixels.len() as u64, 256) {
                        Ok(mut span) => {
                            swizzle(span.bytes());
                            enc.copy_buffer_to_image(
                                BufferCopy {
                                    buffer: span.buffer(),
                                    offset: span.offset(),
                                    row_pitch: width * 4,
                                    rows: height,
                                },
                                dst,
                                extent,
                            );
                            spans.push(span);
                        }
                        Err(adv_gpu::Error::Busy) => {
                            let upload = device.create_buffer(&BufferDesc {
                                size: pixels.len() as u64,
                                usage: BufferUsage::COPY_SRC,
                                memory: Memory::Upload,
                                label: "guest window pixels",
                            })?;
                            // SAFETY: the buffer is new and not submitted yet.
                            swizzle(unsafe { upload.mapped().unwrap().as_mut() });
                            enc.copy_buffer_to_image(
                                BufferCopy {
                                    buffer: &upload,
                                    offset: 0,
                                    row_pitch: width * 4,
                                    rows: height,
                                },
                                dst,
                                extent,
                            );
                            fallback_buffers.push(upload);
                        }
                        Err(error) => return Err(error),
                    }
                }
                WindowPixels::Gpu(source) => {
                    // Render through the output stage so format differences and
                    // opaque back buffers (e.g. D3D9 X8R8G8B8 with alpha=0) become
                    // opaque COLOR_FORMAT layers on every compositor.
                    let whole = Rect {
                        x: 0,
                        y: 0,
                        w: width,
                        h: height,
                    };
                    let tiles = Tiles {
                        size: (width, height),
                        rects: vec![whole],
                    };
                    let mut pass = enc.render_pass(&RenderPassDesc {
                        colors: [ColorAttachment {
                            view: image.image().view(),
                            load: Load::DontCare,
                            store: Store::Store,
                            resolve: None,
                        }]
                        .into_iter()
                        .collect(),
                        depth_stencil: None,
                        area: whole.into(),
                        timestamps: None,
                        label: "guest window gpu",
                    });
                    spans.extend(output::encode(
                        &mut pass,
                        output::Source::Image(source.view()),
                        extent,
                        Transform {
                            rotation: Rotation::None,
                            dst: whole,
                        },
                        Scale::Integer { x: 1, y: 1 },
                        &tiles,
                        (output_pipeline, ring),
                    )?);
                }
            }
            *version = window.version;
            images.push(AcquiredImage {
                layer: LayerId::Window(window.id),
                image,
                acquire: adv_gpu::Token(0),
            });
        }
        self.current = windows;
        Ok(())
    }

    /// An image of window `id` never reached the screen: write it again.
    pub(crate) fn discarded(&mut self, id: u32) {
        if let Some((_, version)) = self.images.get_mut(&id) {
            *version = 0;
        }
    }

    /// The latest windows with their canvas positions, bottom first.
    pub(crate) fn placed<'a>(
        &'a self,
        info: &'a FrameInfo,
    ) -> impl Iterator<Item = ((i32, i32), &'a Window)> {
        info.windows.iter().filter_map(|geometry| {
            let window = self.current.iter().find(|w| w.id == geometry.id)?;
            Some((geometry.at, window))
        })
    }
}

/// One captured window's top-down `Bgra32` pixels for [`overlay`].
pub(crate) struct CaptureWindow {
    pub(crate) at: (i32, i32),
    pub(crate) size: (u32, u32),
    pub(crate) layered: bool,
    pub(crate) pixels: CapturePixels,
}

pub(crate) enum CapturePixels {
    Software(Arc<[u8]>),
    Readback(adv_gpu::Buffer),
}

/// Draw `windows` into `bgra`, a top-down capture of a `canvas`, at their
/// canvas positions: what the guest would see on its own screen.
pub(crate) fn overlay(bgra: &mut [u8], canvas: (u32, u32), windows: &[CaptureWindow]) {
    for window in windows {
        let (x, y) = window.at;
        let (width, height) = window.size;
        let left = x.clamp(0, canvas.0 as i32);
        let right = (i64::from(x) + i64::from(width)).clamp(0, i64::from(canvas.0)) as i32;
        if left >= right {
            continue;
        }
        let readback_bgra;
        let pixels: &[u8] = match &window.pixels {
            CapturePixels::Software(bytes) => bytes,
            CapturePixels::Readback(buffer) => {
                // SAFETY: the caller waits for the capture submission token before overlay.
                let mut bytes = unsafe { buffer.mapped().unwrap().as_ref() }.to_vec();
                for pixel in bytes.as_chunks_mut::<4>().0 {
                    if adv_gpu::present::COLOR_FORMAT == adv_gpu::Format::Rgba8Unorm {
                        pixel.swap(0, 2);
                    }
                    if !window.layered {
                        pixel[3] = 255;
                    }
                }
                readback_bgra = bytes;
                &readback_bgra
            }
        };
        for row in 0..height as i32 {
            let target = y + row;
            if target < 0 || target >= canvas.1 as i32 {
                continue;
            }
            let from = (row as usize * width as usize + (left - x) as usize) * 4;
            let to = (target as usize * canvas.0 as usize + left as usize) * 4;
            let len = (right - left) as usize * 4;
            if window.layered {
                for (dst, src) in bgra[to..to + len]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(pixels[from..from + len].as_chunks::<4>().0)
                {
                    let inv = 255 - u32::from(src[3]);
                    for (d, s) in dst[..3].iter_mut().zip(&src[..3]) {
                        *d = s.saturating_add(((u32::from(*d) * inv + 127) / 255) as u8);
                    }
                    dst[3] = 255;
                }
            } else {
                bgra[to..to + len].copy_from_slice(&pixels[from..from + len]);
                for pixel in bgra[to..to + len].as_chunks_mut::<4>().0 {
                    pixel[3] = 255;
                }
            }
        }
    }
}
