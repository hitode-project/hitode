//! Package C2: attachments whose allocation the GPU owner thread picks.
//!
//! The execution thread holds one handle per swap buffer and per depth
//! buffer and records every frame against it; the owner thread decides,
//! when it encodes, what memory is behind it.
//!
//! # Swap buffers
//!
//! - Private, while [`crate::frame::Presenter::presentable`] says no: a pair
//!   of private (compressed) images, presented as `SwapImage::Private` in
//!   turn. The display may keep the latest one waiting unencoded until its
//!   refresh, so the guest writes the other, repaired like a pool buffer of
//!   age two.
//! - Presentable: a pool from `Device::create_present_pool`. After each
//!   `Present` the owner acquires the next buffer and, before the next pass
//!   on it, copies from the buffer just presented what is not current in it:
//!   whole tiles covering the damage since its age, everything when its content
//!   is undefined (a new buffer, or a change of role). The frame then goes to
//!   the presenter as `SwapImage::Presentable`, with no copy.
//!
//! The guest's damage therefore always describes one frame ago (the
//! recording sees age one), and no frame waits for a buffer on the execution
//! thread. While a pool has no free buffer the owner calls
//! `Presenter::drain` and retries at most every millisecond, leaving the
//! execution thread's chunks queued meanwhile.
//!
//! # Depth buffers
//!
//! A depth buffer starts without memory. A pass whose plan stores depth
//! ([`super::pass::Pass::depth`] or `stencil` with `Store::Store`) gives it a
//! real allocation first. After discard, a real allocation can be reused
//! until it has been idle for 120 frames, including frames that never bind
//! it. Stored contents stay live until consumed or explicitly discarded.

/// Shared by the images of one swap buffer.
pub(crate) struct Swap {
    /// Image identity, in a range adv-gpu image ids never reach.
    pub id: u64,
    pub size: (u32, u32),
    /// The owner thread's half; the execution thread never locks it.
    pub(super) owner: std::sync::Mutex<SwapBacking>,
}

/// The allocation of the current frame, the presented buffers' damage
/// history, and the pool while presentable.
#[derive(Default)]
pub(super) struct SwapBacking {
    current: Option<crate::frame::SwapImage>,
    previous: Option<crate::frame::SwapImage>,
    /// Role changes may repair from an unfinished current buffer. Keep the
    /// last publication separate until the next Present.
    front: Option<adv_gpu::Image>,
    pool: Option<adv_gpu::PresentPool>,
    role: Option<bool>,
    /// Presents of this swap by serial, oldest first.
    history: std::collections::VecDeque<(u64, Region)>,
    /// Reused only by the owner. Age two borrows the last delta directly.
    repair_damage: Region,
    repair_copies: Vec<ImageCopyRegion>,
    /// While private: the latest presented image, and the one before it,
    /// which the next frame writes.
    private: Option<adv_gpu::Image>,
    spare: Option<adv_gpu::Image>,
}

/// Shared by the clones of one depth buffer.
pub(crate) struct DepthBuffer {
    pub size: (u32, u32),
    pub format: super::super::DepthFormat,
    /// The owner thread's half; the execution thread never locks it.
    pub(super) owner: std::sync::Mutex<DepthBacking>,
}

/// Transient or real, whether the frame stored it, whether it holds contents
/// from before, whether the frame needed a real image, and the frames
/// in a row that did not.
#[derive(Default)]
pub(super) struct DepthBacking {
    image: Option<adv_gpu::Image>,
    stored: bool,
    kept: bool,
    needed: bool,
    idle: u32,
    pub(super) tracked: bool,
}
/// Frames that keep an unneeded real depth image. A driver takes milliseconds
/// to allocate one, so a target whose use alternates keeps its image.
pub(super) const DEPTH_IDLE_FRAMES: u32 = 120;

use super::resources::Storage;
use super::{Depth, Image};
use crate::frame::{Presenter, Region, SwapImage};
use adv_gpu::encode::{ImageCopyRegion, Load, Store};
use adv_gpu::resource::{Dimension, ImageDesc, Usage};
use adv_gpu::{Device, Encoder, Extent, Format, Queue};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
/// Images in an executor swap pool: up to two unlatched commits plus one
/// deferred frame can stay leased while the next frame draws or reads back.
pub(super) const SWAP_IMAGES: u32 = 4;

impl Swap {
    pub fn new(size: (u32, u32)) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1 << 63);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            size,
            owner: Mutex::new(SwapBacking::default()),
        }
    }
}

impl DepthBuffer {
    pub fn new(size: (u32, u32), format: super::super::DepthFormat) -> Self {
        Self {
            size,
            format,
            owner: Mutex::new(DepthBacking::default()),
        }
    }
}

pub(super) fn depth_format(format: super::super::DepthFormat) -> Format {
    match format {
        super::super::DepthFormat::Unorm16 => Format::Depth16Unorm,
        super::super::DepthFormat::Float32 => Format::Depth32Float,
        super::super::DepthFormat::Depth24Stencil8 => Format::Depth24UnormStencil8,
    }
}

pub(super) fn image_desc(size: (u32, u32), format: Format, usage: Usage) -> ImageDesc {
    ImageDesc {
        dimension: Dimension::D2,
        size: Extent {
            width: size.0,
            height: size.1,
            depth_or_layers: 1,
        },
        format,
        mips: 1,
        samples: 1,
        usage,
        view_formats: &[],
        label: "executor attachment",
    }
}

impl SwapBacking {
    fn acquire(
        &mut self,
        swap: &Swap,
        queue: &mut Queue,
        presenter: &mut dyn Presenter,
        encoder: &mut Option<Encoder>,
    ) -> adv_gpu::Result<adv_gpu::Image> {
        let presentable = presenter.presentable(swap.size.0, swap.size.1);
        if self
            .current
            .as_ref()
            .is_some_and(|image| matches!(image, SwapImage::Presentable(_)) == presentable)
        {
            return Ok(self.current_image().clone());
        }
        let changed = self.role != Some(presentable);
        if changed {
            self.previous = self.current.take().or_else(|| self.previous.take());
            self.pool = None;
            self.private = None;
            self.spare = None;
            self.history.clear();
            self.role = Some(presentable);
        }
        let mut age = None;
        let current = if presentable {
            if self.pool.is_none() {
                self.pool = Some(queue.device().create_present_pool(
                    &adv_gpu::present::PoolDesc {
                        width: swap.size.0,
                        height: swap.size.1,
                        format: swap_format(),
                        color: None,
                        count: SWAP_IMAGES,
                        storage: false,
                        label: "executor swap",
                    },
                )?);
            }
            let pool = self.pool.as_mut().unwrap();
            let buffer = pool.acquire(queue)?.ok_or(adv_gpu::Error::Busy)?;
            age = buffer.age();
            SwapImage::Presentable(buffer)
        } else if let Some(image) = self.spare.take() {
            age = Some(2);
            SwapImage::Private(image)
        } else {
            SwapImage::Private(queue.device().create_image(&image_desc(
                swap.size,
                swap_format(),
                Usage::COLOR | Usage::SAMPLED | Usage::COPY_SRC | Usage::COPY_DST,
            ))?)
        };
        let image = raw(&current);
        if let Some(previous) = &self.previous
            && raw(previous).id() != image.id()
        {
            let damage = stale(
                &self.history,
                swap.size,
                if changed { None } else { age },
                &mut self.repair_damage,
            );
            if !damage.is_empty() {
                repair_regions(
                    damage,
                    queue.device().caps().swap_copy_granularity,
                    &mut self.repair_copies,
                );
                let encoder = encoder.get_or_insert_with(|| queue.encoder("guest commands"));
                encoder.copy_image_regions(raw(previous), image, &self.repair_copies);
            }
        }
        self.current = Some(current);
        Ok(self.current_image().clone())
    }

    pub(super) fn current_image(&self) -> &adv_gpu::Image {
        raw(self.current.as_ref().unwrap())
    }

    pub(super) fn front(&self) -> &adv_gpu::Image {
        self.front.as_ref().unwrap()
    }

    pub fn take_present(&mut self) -> SwapImage {
        self.current.take().unwrap()
    }

    pub fn presented(&mut self, image: &SwapImage, damage: &Region, serial: u64) {
        // Keep the latest allocation alive as the source of age repair. A
        // presentable lease itself goes to the compositor, never to this clone.
        self.front = Some(raw(image).clone());
        self.previous = Some(SwapImage::Private(raw(image).clone()));
        if let SwapImage::Private(image) = image {
            self.spare = self.private.replace(image.clone());
        }
        self.history.push_back((serial, damage.clone()));
        if self.history.len() > 8 {
            self.history.pop_front();
        }
    }
}

fn raw(image: &SwapImage) -> &adv_gpu::Image {
    match image {
        SwapImage::Private(image) => image,
        SwapImage::Presentable(image) => image.image(),
    }
}

pub(super) fn resolve(
    image: &Image,
    queue: &mut Queue,
    presenter: &mut dyn Presenter,
    encoder: &mut Option<Encoder>,
) -> adv_gpu::Result<(adv_gpu::Image, adv_gpu::ImageView, u32)> {
    match &image.storage {
        Storage::Fixed { image, view, level } => {
            Ok((image.clone(), view.clone(), level.unwrap_or(0)))
        }
        Storage::Swap(swap) => {
            let image = swap
                .owner
                .lock()
                .unwrap()
                .acquire(swap, queue, presenter, encoder)?;
            let view = image.view().clone();
            Ok((image, view, 0))
        }
    }
}

impl DepthBacking {
    pub fn attachment(
        &mut self,
        depth: &Depth,
        device: &Device,
        plans: &[super::pass::Pass],
    ) -> adv_gpu::Result<adv_gpu::Image> {
        let stores = plans.iter().any(|p| {
            p.depth.1 == Store::Store || depth.format().has_stencil() && p.stencil.1 == Store::Store
        });
        let loads = plans.iter().any(|p| {
            p.depth.0 == Load::Load || depth.format().has_stencil() && p.stencil.0 == Load::Load
        });
        // A pass over part of a real image keeps the contents outside it.
        let (width, height) = depth.0.size;
        let keeps = self.kept
            && plans
                .iter()
                .any(|p| p.area.x != 0 || p.area.y != 0 || p.area.w < width || p.area.h < height);
        let stores = stores || keeps;
        let real = self.stored || stores || loads;
        if self
            .image
            .as_ref()
            .is_none_or(|image| real && image.desc().usage.contains(Usage::TRANSIENT))
        {
            let usage = Usage::DEPTH_STENCIL
                | if real {
                    Usage::empty()
                } else {
                    Usage::TRANSIENT
                };
            self.image = Some(device.create_image(&image_desc(
                depth.0.size,
                depth_format(depth.format()),
                usage,
            ))?);
        }
        self.stored |= stores;
        self.kept |= stores;
        self.needed |= real;
        Ok(self.image.as_ref().unwrap().clone())
    }

    /// Keep aging unneeded allocations even after the last attachment.
    pub fn end_frame(&mut self) -> bool {
        self.idle = if self.needed { 0 } else { self.idle + 1 };
        if self.idle >= DEPTH_IDLE_FRAMES
            && self
                .image
                .as_ref()
                .is_some_and(|image| !image.desc().usage.contains(Usage::TRANSIENT))
        {
            self.image = None;
        }
        // A frame that attached the image without storing ended its contents.
        self.kept = self.stored;
        self.stored = false;
        self.needed = false;
        self.tracked = !self.kept
            && self
                .image
                .as_ref()
                .is_some_and(|image| !image.desc().usage.contains(Usage::TRANSIENT));
        self.tracked
    }

    /// The contents end; the image stays for the frames after.
    pub fn discard(&mut self) {
        self.kept = false;
        self.stored = false;
    }
}

pub(super) fn swap_format() -> Format {
    adv_gpu::present::COLOR_FORMAT
}

/// The last publication holds every pixel, so a repair can safely include
/// unchanged neighbours. Native image transfers bypass render-pass alignment.
fn repair_regions(damage: &Region, granularity: (u32, u32), out: &mut Vec<ImageCopyRegion>) {
    out.clear();
    damage.for_each_aligned_rect(granularity, |rect| {
        out.push(ImageCopyRegion {
            src_mip: 0,
            src_layer: 0,
            src_origin: (rect.x, rect.y, 0),
            dst_mip: 0,
            dst_layer: 0,
            dst_origin: (rect.x, rect.y, 0),
            size: Extent {
                width: rect.w,
                height: rect.h,
                depth_or_layers: 1,
            },
        });
    });
}

/// What a buffer of `age` misses: the damage of this swap's presents since
/// the one it holds. Each damage is against the producer's previous frame, so
/// it describes this swap's own history only while no other present came
/// between, as when guest targets rotate (GFX-REC-4, GFX-REC-5); otherwise
/// everything.
fn stale<'a>(
    history: &'a std::collections::VecDeque<(u64, Region)>,
    size: (u32, u32),
    age: Option<u32>,
    scratch: &'a mut Region,
) -> &'a Region {
    let Some(age) = age.map(|age| age as usize).filter(|&age| age > 0) else {
        scratch.reset(size, true);
        return scratch;
    };
    let held = history.len().checked_sub(age);
    if held.is_none_or(|held| {
        history
            .range(held..)
            .zip(history.range(held + 1..))
            .any(|((a, _), (b, _))| *b != a + 1)
    }) {
        scratch.reset(size, true);
        return scratch;
    }
    if age == 2
        && let Some((_, last)) = history.back()
        && last.size() == size
    {
        return last;
    }
    scratch.reset(size, false);
    for (_, old) in history.iter().rev().take(age - 1) {
        scratch.union(old);
    }
    scratch
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_gpu::Rect;

    // spec: GFX-PASS-3
    #[test]
    fn a_real_depth_image_outlives_a_frame_of_partial_passes() {
        let device = match Device::open(&adv_gpu::queue::DeviceOptions {
            software: !cfg!(any(target_vendor = "apple", target_os = "android")),
            validation: !cfg!(target_os = "android"),
            label: "backing test",
            ..Default::default()
        }) {
            Ok((device, _)) => device,
            Err(adv_gpu::Error::Unavailable(_))
                if std::env::var_os("ADV_GPU_REQUIRE_BACKEND").is_none() =>
            {
                return;
            }
            Err(error) => panic!("device: {error}"),
        };
        let depth = Depth(std::sync::Arc::new(DepthBuffer::new(
            (8, 8),
            super::super::super::DepthFormat::Depth24Stencil8,
        )));
        let pass = |area, store| super::super::pass::Pass {
            ops: 0..1,
            area,
            color: (Load::Load, Store::Store),
            depth: (Load::Clear(1.), store),
            stencil: (Load::Clear(0), store),
        };
        let mut backing = DepthBacking::default();
        backing
            .attachment(&depth, &device, &[pass(rect(0, 0, 8, 8), Store::Store)])
            .unwrap();
        backing.end_frame();
        // The area is cleared again before any read, but the rest of the
        // image keeps the first frame's values.
        backing
            .attachment(&depth, &device, &[pass(rect(0, 0, 4, 4), Store::DontCare)])
            .unwrap();
        backing.end_frame();
        assert!(
            backing
                .image
                .as_ref()
                .is_some_and(|image| !image.desc().usage.contains(Usage::TRANSIENT))
        );

        // Frames that load without storing, or do neither, reuse the image
        // until it has been unneeded for a while.
        let mut passes = [pass(rect(0, 0, 8, 8), Store::DontCare)];
        let transient = |backing: &DepthBacking| {
            backing
                .image
                .as_ref()
                .map(|image| image.desc().usage.contains(Usage::TRANSIENT))
        };
        for load in [Load::Load, Load::Clear(1.), Load::Load] {
            passes[0].depth.0 = load;
            backing.attachment(&depth, &device, &passes).unwrap();
            assert_eq!(transient(&backing), Some(false));
            backing.end_frame();
        }
        passes[0].depth.0 = Load::Clear(1.);
        for _ in 0..DEPTH_IDLE_FRAMES {
            backing.attachment(&depth, &device, &passes).unwrap();
            assert_eq!(transient(&backing), Some(false));
            backing.end_frame();
        }
        backing.attachment(&depth, &device, &passes).unwrap();
        assert_eq!(transient(&backing), Some(true));
    }

    fn rect(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    // spec: GFX-REC-5
    #[test]
    fn repair_combines_adjacent_rows_across_presents_before_copying_tiles() {
        let size = (320, 180);
        let mut band = Region::empty(size);
        band.add(rect(0, 0, 320, 40));
        let mut changes = Region::empty(size);
        changes.add(rect(56, 40, 80, 8));
        changes.add(rect(312, 170, 8, 10));
        let history = [(1, Region::whole(size)), (2, band), (3, changes)].into();
        let mut scratch = Region::default();
        let damage = stale(&history, size, Some(3), &mut scratch);
        let mut copies = Vec::new();
        repair_regions(damage, (32, 32), &mut copies);
        assert_eq!(copies.len(), 2);
        for (copy, r) in copies
            .iter()
            .zip([rect(0, 0, 320, 64), rect(288, 160, 32, 20)])
        {
            assert_eq!(copy.src_origin, (r.x, r.y, 0));
            assert_eq!(copy.dst_origin, copy.src_origin);
            assert_eq!((copy.size.width, copy.size.height), (r.w, r.h));
        }
        repair_regions(damage, (1, 1), &mut copies);
        assert_eq!(copies.len(), 3);
        assert!(!damage.intersects(rect(0, 40, 8, 8)));
        repair_regions(
            stale(&history, size, Some(1), &mut scratch),
            (32, 32),
            &mut copies,
        );
        assert!(copies.is_empty());
    }

    // spec: GFX-REC-4, GFX-REC-5
    #[test]
    fn repair_keeps_each_present_since_the_age_apart_and_unknown_content_whole() {
        let size = (64, 64);
        let history = |presents: &[(u64, Rect)]| -> std::collections::VecDeque<_> {
            presents
                .iter()
                .map(|&(serial, r)| {
                    let mut region = Region::empty(size);
                    region.add(r);
                    (serial, region)
                })
                .collect()
        };
        let every = history(&[
            (4, rect(56, 56, 8, 8)),
            (5, rect(0, 0, 3, 3)),
            (6, rect(40, 0, 2, 2)),
        ]);
        let mut scratch = Region::default();
        assert!(std::ptr::eq(
            stale(&every, size, Some(2), &mut scratch),
            &every.back().unwrap().1
        ));
        // Age three misses the last two presents, not the oldest, and the
        // distant regions stay apart.
        assert_eq!(
            stale(&every, size, Some(3), &mut scratch).rects(),
            [rect(0, 0, 8, 8), rect(40, 0, 8, 8)]
        );
        assert!(stale(&every, size, Some(1), &mut scratch).is_empty());
        assert!(stale(&every, size, Some(4), &mut scratch).is_whole());
        assert!(stale(&every, size, None, &mut scratch).is_whole());
        // Rotating with another target: the damage is against frames this
        // swap never held.
        let rotating = history(&[(2, rect(0, 0, 1, 1)), (4, rect(0, 0, 1, 1))]);
        assert!(stale(&rotating, size, Some(2), &mut scratch).is_whole());
        assert!(stale(&rotating, size, Some(1), &mut scratch).is_empty());
    }
}
