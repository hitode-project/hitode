//! Shared CPU stores, GPU images and presentation. Graphics fronts name surfaces
//! by id and translate drawing and mapping calls into neutral operations.
//! Pixel storage is named by a guest virtual address that is not limited to
//! 32 bits, so every guest architecture draws through this same store.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod blt;
pub use blt::{Blt, BltError, BltFailure, BltKey, BltRules, BltSurface, MemoryClass};
mod composite;
pub(crate) mod convert;
use convert::{BLACK_PALETTE, decode_pixel};
mod sprite;
pub use sprite::{Sprite, SpriteAlpha, SpriteMode};
mod packed;
mod planes;
#[cfg(feature = "gpu")]
mod render;
mod residency;
pub use planes::{Plane, PlaneSource};
#[cfg(feature = "gpu")]
pub use residency::CpuReadback;
use residency::Entry;
pub use residency::{Access, Residency};
#[cfg(feature = "gpu")]
pub(crate) mod slots;
pub use composite::{Composite, CompositeError, GradientVertex};

type Pixels = Vec<u8>;

/// Guest virtual address of software-surface storage. Distinguishes values
/// whose low 32 bits are equal.
pub type GuestAddr = u64;

/// Convert a 32-bit guest address for a personality that still uses a 4 GiB window.
pub fn address_from_u32(addr: u32) -> GuestAddr {
    GuestAddr::from(addr)
}

/// Reject a surface address that does not fit a 32-bit guest window.
pub fn address32(addr: GuestAddr) -> Result<u32, String> {
    u32::try_from(addr)
        .map_err(|_| format!("surface address {addr:#x} is outside the 32-bit guest window"))
}

/// Reject a guest byte range `[addr, addr + len)` that does not fit inside
/// the 32-bit guest address space `0..2^32`.
pub fn range32(addr: GuestAddr, len: u64) -> Result<u32, String> {
    let end = addr.checked_add(len).ok_or_else(|| {
        format!("surface range {addr:#x}..+{len:#x} overflows 64-bit guest space")
    })?;
    if end > (1u64 << 32) {
        return Err(format!(
            "surface range {addr:#x}..{end:#x} is outside the 32-bit guest window"
        ));
    }
    address32(addr)
}

/// Memory needed by software surfaces. PAL guests with shared storage borrow pixels;
/// other CPU backends can supply an owned buffer at this boundary.
pub trait SurfaceMemory {
    fn read(&self, addr: u32, len: usize) -> Result<Cow<'_, [u8]>, String>;
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), String>;
    fn writable(&self, addr: u32, len: usize) -> Result<(), String>;
    /// Checked byte copy with memmove semantics when the ranges overlap.
    fn copy(&mut self, src: u32, dst: u32, len: usize) -> Result<(), String>;
    /// SRCCOPY row comparison; clipping adapters compare only writable spans.
    fn copy_changed(&mut self, src: u32, dst: u32, len: usize) -> Result<bool, String> {
        self.writable(dst, len)?;
        if self.read(src, len)?.as_ref() == self.read(dst, len)?.as_ref() {
            return Ok(false);
        }
        self.copy(src, dst, len)?;
        Ok(true)
    }
    fn u32(&self, addr: u32) -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            self.read(addr, 4)?.as_ref().try_into().unwrap(),
        ))
    }
    fn put_u32(&mut self, addr: u32, value: u32) -> Result<(), String> {
        self.write(addr, &value.to_le_bytes())
    }

    /// Architecture-width read; 32-bit implementations reject ranges outside `0..2^32`.
    fn read_wide(&self, addr: GuestAddr, len: usize) -> Result<Cow<'_, [u8]>, String> {
        let len64 = u64::try_from(len).map_err(|_| "surface read length overflow".to_string())?;
        self.read(range32(addr, len64)?, len)
    }
    /// Architecture-width write; 32-bit implementations reject ranges outside `0..2^32`.
    fn write_wide(&mut self, addr: GuestAddr, data: &[u8]) -> Result<(), String> {
        let len64 =
            u64::try_from(data.len()).map_err(|_| "surface write length overflow".to_string())?;
        self.write(range32(addr, len64)?, data)
    }
    /// Architecture-width writability check; 32-bit implementations reject ranges outside `0..2^32`.
    fn writable_wide(&self, addr: GuestAddr, len: usize) -> Result<(), String> {
        let len64 =
            u64::try_from(len).map_err(|_| "surface writable length overflow".to_string())?;
        self.writable(range32(addr, len64)?, len)
    }
    /// Checked architecture-width byte copy with memmove semantics when ranges overlap.
    fn copy_wide(&mut self, src: GuestAddr, dst: GuestAddr, len: usize) -> Result<(), String> {
        let len64 = u64::try_from(len).map_err(|_| "surface copy length overflow".to_string())?;
        self.copy(range32(src, len64)?, range32(dst, len64)?, len)
    }
    /// Architecture-width SRCCOPY row comparison.
    fn copy_changed_wide(
        &mut self,
        src: GuestAddr,
        dst: GuestAddr,
        len: usize,
    ) -> Result<bool, String> {
        let len64 = u64::try_from(len).map_err(|_| "surface copy length overflow".to_string())?;
        if let (Ok(src32), Ok(dst32)) = (range32(src, len64), range32(dst, len64)) {
            return self.copy_changed(src32, dst32, len);
        }
        self.writable_wide(dst, len)?;
        if self.read_wide(src, len)?.as_ref() == self.read_wide(dst, len)?.as_ref() {
            return Ok(false);
        }
        self.copy_wide(src, dst, len)?;
        Ok(true)
    }
    fn u32_wide(&self, addr: GuestAddr) -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            self.read_wide(addr, 4)?.as_ref().try_into().unwrap(),
        ))
    }
    fn put_u32_wide(&mut self, addr: GuestAddr, value: u32) -> Result<(), String> {
        self.write_wide(addr, &value.to_le_bytes())
    }
}

pub struct FrameView<'a> {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bgra: &'a [u8],
    pub serial: u64,
}
pub trait Presenter {
    fn present(&mut self, frame: FrameView<'_>) -> Result<(), String>;
}

/// Feeds a store's [`Snapshot`] with what it published, whichever back end
/// presents, so tests read `presenter` the same way with or without `gpu`.
#[cfg(feature = "test-support")]
pub struct PresentedFrames {
    #[cfg(feature = "gpu")]
    capture: crate::gpu::test_support::SurfaceCapture,
}

#[cfg(feature = "test-support")]
impl PresentedFrames {
    /// Create it before the store: the GPU capture precedes other facades.
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "gpu")]
            capture: crate::gpu::test_support::SurfaceCapture::new().unwrap(),
        }
    }

    /// A submitted window for driver fixtures built with the GPU compositor.
    pub fn native_plane(&self, store: &mut SurfaceStore, width: u32, height: u32) -> Option<u32> {
        #[cfg(feature = "gpu")]
        {
            let target = store.gpu.presentation_target(width, height, false).unwrap();
            store
                .gpu
                .clear(&target, Some([1., 0., 0., 1.]), None)
                .unwrap();
            let id = store.insert_native(target).unwrap();
            store.snapshot_plane(id).unwrap();
            Some(id)
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = (store, width, height);
            None
        }
    }

    pub fn update(&mut self, surfaces: &mut SurfaceStore) {
        #[cfg(feature = "gpu")]
        self.capture.update(surfaces);
        #[cfg(not(feature = "gpu"))]
        let _ = surfaces;
    }
}

#[cfg(feature = "test-support")]
impl Default for PresentedFrames {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub frames: u64,
    /// Regions converted during the latest snapshot, for incremental upload.
    pub damage: Region,
}

/// One process-local pixel/target store. Snapshot is neutral device data, so
/// all personality fronts can borrow this type without depending on a host shell.
pub type SurfaceStore = Surfaces<Snapshot>;

/// Assembly-supplied byte access. The store does not know the guest CPU type.
pub type MemoryRead<T> = for<'a> fn(&'a T, u32, usize) -> Result<Cow<'a, [u8]>, String>;
pub struct MemoryOperations<T: ?Sized> {
    pub read: MemoryRead<T>,
    pub write: fn(&mut T, u32, &[u8]) -> Result<(), String>,
    pub writable: fn(&T, u32, usize) -> Result<(), String>,
    pub copy: fn(&mut T, u32, u32, usize) -> Result<(), String>,
}
impl<T: ?Sized> Copy for MemoryOperations<T> {}
impl<T: ?Sized> Clone for MemoryOperations<T> {
    fn clone(&self) -> Self {
        *self
    }
}

/// Stack-only borrowed view: no state allocation or ownership transfer.
pub struct MemoryView<'a, T: ?Sized> {
    value: &'a mut T,
    operations: MemoryOperations<T>,
}
impl<'a, T: ?Sized> MemoryView<'a, T> {
    pub fn new(value: &'a mut T, operations: MemoryOperations<T>) -> Self {
        Self { value, operations }
    }
}
impl<T: ?Sized> SurfaceMemory for MemoryView<'_, T> {
    fn read(&self, addr: u32, len: usize) -> Result<Cow<'_, [u8]>, String> {
        (self.operations.read)(self.value, addr, len)
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        (self.operations.write)(self.value, addr, data)
    }
    fn writable(&self, addr: u32, len: usize) -> Result<(), String> {
        (self.operations.writable)(self.value, addr, len)
    }
    fn copy(&mut self, src: u32, dst: u32, len: usize) -> Result<(), String> {
        (self.operations.copy)(self.value, src, dst, len)
    }
}

/// Assembly-supplied byte access over full 64-bit guest addresses.
pub type WideMemoryRead<T> = for<'a> fn(&'a T, GuestAddr, usize) -> Result<Cow<'a, [u8]>, String>;
pub struct WideMemoryOperations<T: ?Sized> {
    pub read: WideMemoryRead<T>,
    pub write: fn(&mut T, GuestAddr, &[u8]) -> Result<(), String>,
    pub writable: fn(&T, GuestAddr, usize) -> Result<(), String>,
    pub copy: fn(&mut T, GuestAddr, GuestAddr, usize) -> Result<(), String>,
}
impl<T: ?Sized> Copy for WideMemoryOperations<T> {}
impl<T: ?Sized> Clone for WideMemoryOperations<T> {
    fn clone(&self) -> Self {
        *self
    }
}

/// Stack-only borrowed 64-bit view implementing [`SurfaceMemory`].
pub struct WideMemoryView<'a, T: ?Sized> {
    value: &'a mut T,
    operations: WideMemoryOperations<T>,
}
impl<'a, T: ?Sized> WideMemoryView<'a, T> {
    pub fn new(value: &'a mut T, operations: WideMemoryOperations<T>) -> Self {
        Self { value, operations }
    }
}
impl<T: ?Sized> SurfaceMemory for WideMemoryView<'_, T> {
    fn read(&self, addr: u32, len: usize) -> Result<Cow<'_, [u8]>, String> {
        self.read_wide(address_from_u32(addr), len)
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        self.write_wide(address_from_u32(addr), data)
    }
    fn writable(&self, addr: u32, len: usize) -> Result<(), String> {
        self.writable_wide(address_from_u32(addr), len)
    }
    fn copy(&mut self, src: u32, dst: u32, len: usize) -> Result<(), String> {
        self.copy_wide(address_from_u32(src), address_from_u32(dst), len)
    }
    fn read_wide(&self, addr: GuestAddr, len: usize) -> Result<Cow<'_, [u8]>, String> {
        (self.operations.read)(self.value, addr, len)
    }
    fn write_wide(&mut self, addr: GuestAddr, data: &[u8]) -> Result<(), String> {
        (self.operations.write)(self.value, addr, data)
    }
    fn writable_wide(&self, addr: GuestAddr, len: usize) -> Result<(), String> {
        (self.operations.writable)(self.value, addr, len)
    }
    fn copy_wide(&mut self, src: GuestAddr, dst: GuestAddr, len: usize) -> Result<(), String> {
        (self.operations.copy)(self.value, src, dst, len)
    }
}
impl Presenter for Snapshot {
    fn present(&mut self, f: FrameView<'_>) -> Result<(), String> {
        self.width = f.width;
        self.height = f.height;
        self.frames = f.serial;
        self.bgra.resize((f.width * f.height * 4) as usize, 0);
        for y in 0..f.height as usize {
            let n = f.width as usize * 4;
            self.bgra[y * n..(y + 1) * n]
                .copy_from_slice(&f.bgra[y * f.pitch as usize..y * f.pitch as usize + n]);
        }
        Ok(())
    }
}

#[derive(Default, Debug)]
pub struct GraphicsStats {
    pub presentations: u64,
    pub copied_bytes: u64,
    pub software_started: Option<std::time::Instant>,
    pub converted_bytes: u64,
    pub published_frames: u64,
    /// Software flushes: writer wait, message retrieval, timeout, immediate visibility.
    pub software_flushes: [u64; 4],
    pub empty_damage: u64,
    pub host_captures: u64,
    pub coalesced_frames: u64,
    pub converted_pixels: u64,
    pub bytes_blitted: u64,
    pub locks: u64,
    pub unlocks: u64,
    /// Growth of the bounded text patch, rather than one allocation per string.
    pub text_scratch_growths: u64,
    /// Damaged and total pixels summed over software publications.
    pub damaged_pixels: u64,
    pub frame_pixels: u64,
}

#[derive(Clone)]
pub struct PendingFrame {
    width: u32,
    height: u32,
    pub(crate) pitch: u32,
    pub(crate) format: PixelFormat,
    pub(crate) palette: Option<Arc<[[u8; 4]; 256]>>,
    serial: u64,
    published_at: Option<std::time::Instant>,
    pub(crate) pixels: Arc<Pixels>,
    damage: Region,
    #[cfg(not(feature = "gpu"))]
    bottom_up: bool,
    history: DamageHistory,
    video: Arc<[(u64, VideoLayer)]>,
}
impl Default for PendingFrame {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            pitch: 0,
            format: PixelFormat::Bgra32,
            palette: None,
            serial: 0,
            published_at: None,
            pixels: Arc::new(Pixels::new()),
            damage: Region::default(),
            #[cfg(not(feature = "gpu"))]
            bottom_up: false,
            history: DamageHistory::default(),
            video: Arc::from([]),
        }
    }
}
impl PendingFrame {
    #[cfg(not(feature = "gpu"))]
    #[allow(clippy::too_many_arguments)]
    fn store(
        &mut self,
        surface: &Surface,
        pixels: GuestAddr,
        memory: &dyn SurfaceMemory,
        serial: u64,
        history: &DamageHistory,
        damage: &Region,
        planes: &[Plane],
    ) -> Result<u64, String> {
        let full = surface.rect();
        let pitch = surface.pitch;
        let reset = self.width != surface.width
            || self.height != surface.height
            || self.pitch != pitch
            || self.format != surface.format
            || Arc::get_mut(&mut self.pixels).is_none();
        let regions = if reset {
            region((full.w, full.h), full)
        } else {
            damage_since(history, self.serial, serial, full)
        };

        self.width = surface.width;
        self.height = surface.height;
        self.pitch = pitch;
        self.format = surface.format;
        self.palette.clone_from(&surface.palette);
        self.bottom_up = surface.bottom_up;
        self.serial = 0; // A failed write invalidates this private slot's baseline.
        self.history = history.clone();
        self.damage.clone_from(damage);
        if Arc::get_mut(&mut self.pixels).is_none() {
            self.pixels = Arc::new(Pixels::new());
        }
        let output = Arc::get_mut(&mut self.pixels).unwrap();
        output.resize((pitch * surface.height) as usize, 0);
        let mut copied = 0;
        let row = |y: u32| y as usize * pitch as usize..(y as usize + 1) * pitch as usize;
        for r in rects(&regions) {
            for y in r.y..r.y + r.h {
                copied += planes::compose_row(
                    surface,
                    pixels,
                    planes,
                    memory,
                    y,
                    r,
                    &mut output[row(y)],
                )?;
            }
        }
        if verify_software() {
            let mut expected = vec![0; pitch as usize];
            for y in 0..surface.height {
                let n = surface.format.row_bytes(surface.width) as usize;
                planes::compose_row(surface, pixels, planes, memory, y, full, &mut expected)?;
                if output[row(y)][..n] != expected[..n] {
                    return Err("incremental software slot differs from full storage".into());
                }
            }
        }
        self.serial = serial;
        self.published_at = Some(std::time::Instant::now());
        Ok(copied)
    }
    /// Convert only changes since this consumer's last snapshot. History gaps
    /// force a full conversion; each consumer independently owns its baseline.
    pub fn snapshot(&self, out: &mut Snapshot) -> Result<(), String> {
        self.snapshot_with_video(out, true)
    }
    /// Convert the base frame for presentation with separate GPU video overlays.
    pub fn snapshot_base(&self, out: &mut Snapshot) -> Result<(), String> {
        self.snapshot_with_video(out, false)
    }
    fn snapshot_with_video(&self, out: &mut Snapshot, video: bool) -> Result<(), String> {
        if self.width == 0 {
            return Ok(());
        }
        let full = Rect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        };
        let damage = if out.width != self.width
            || out.height != self.height
            || out.bgra.len() != self.width as usize * self.height as usize * 4
            || (video && !self.video.is_empty())
        {
            region((full.w, full.h), full)
        } else {
            damage_since(&self.history, out.frames, self.serial, full)
        };
        out.width = self.width;
        out.height = self.height;
        out.bgra
            .resize(self.width as usize * self.height as usize * 4, 0);
        self.convert(out, &rects(&damage));
        if video {
            self.compose_video(out)?;
        }
        out.frames = self.serial;
        out.damage = damage;
        if verify_software() {
            let mut reference = Snapshot {
                width: self.width,
                height: self.height,
                bgra: vec![0; out.bgra.len()],
                ..Default::default()
            };
            self.convert(&mut reference, &[full]);
            if video {
                self.compose_video(&mut reference)?;
            }
            if reference.bgra != out.bgra {
                return Err("incremental software snapshot differs from full conversion".into());
            }
        }
        Ok(())
    }
    fn convert(&self, out: &mut Snapshot, damage: &[Rect]) {
        convert::convert(
            self.format,
            self.palette.as_deref(),
            self.width,
            self.pitch,
            &self.pixels,
            out,
            damage,
        );
    }
    pub fn damage(&self) -> Vec<Rect> {
        rects(&self.damage)
    }
    pub fn damage_region(&self) -> &Region {
        &self.damage
    }
    /// Changes since an independent software consumer's last complete frame.
    pub fn damage_since(&self, serial: u64) -> Region {
        damage_since(
            &self.history,
            serial,
            self.serial,
            Rect {
                x: 0,
                y: 0,
                w: self.width,
                h: self.height,
            },
        )
    }
    pub fn extent(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    pub fn serial(&self) -> u64 {
        self.serial
    }
    pub fn published_at(&self) -> Option<std::time::Instant> {
        self.published_at
    }
    pub fn video_layers(&self) -> &[(u64, VideoLayer)] {
        &self.video
    }
    pub fn shared_video_layers(&self) -> Arc<[(u64, VideoLayer)]> {
        self.video.clone()
    }
    pub fn hide_cursor(&self) -> bool {
        self.video_cursor_regions()
            .is_ok_and(|regions| regions.iter().any(|region| region.hide_cursor))
    }
    pub fn video_cursor_regions(&self) -> Result<Vec<VideoCursorRegion>, String> {
        let mut regions = Vec::new();
        for (_, layer) in self.video.iter() {
            if let Some(region) = layer
                .layout(self.extent())?
                .cursor_region(layer.hide_cursor)
            {
                regions.push(region);
            }
        }
        Ok(regions)
    }
    fn compose_video(&self, out: &mut Snapshot) -> Result<(), String> {
        for (_, layer) in self.video.iter() {
            layer.compose(out)?;
        }
        Ok(())
    }
}

pub type FrameProducer = adv_sync::mailbox::Producer<PendingFrame>;
pub type FrameConsumer = adv_sync::mailbox::Consumer<PendingFrame>;
pub fn frame_mailbox() -> (FrameProducer, FrameConsumer) {
    adv_sync::mailbox::channel(std::array::from_fn(|_| PendingFrame::default()))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}
impl Rect {
    pub fn empty(self) -> bool {
        self.w == 0 || self.h == 0
    }
    pub fn union(self, other: Self) -> Self {
        if self.empty() {
            return other;
        }
        if other.empty() {
            return self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self {
            x,
            y,
            w: (self.x + self.w).max(other.x + other.w) - x,
            h: (self.y + self.h).max(other.y + other.h) - y,
        }
    }
    pub fn clipped(self, bounds: Self) -> Self {
        let x = self.x.max(bounds.x);
        let y = self.y.max(bounds.y);
        Self {
            x,
            y,
            w: self
                .x
                .saturating_add(self.w)
                .min(bounds.x + bounds.w)
                .saturating_sub(x),
            h: self
                .y
                .saturating_add(self.h)
                .min(bounds.y + bounds.h)
                .saturating_sub(y),
        }
    }
}
/// Software damage: cells of the surface, never collapsed (#116).
pub use adv_gpu::Region;
impl From<Rect> for adv_gpu::Rect {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}
impl From<adv_gpu::Rect> for Rect {
    fn from(r: adv_gpu::Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}
/// Reusable buffer for [`for_each_part`].
#[derive(Default)]
pub struct PartsScratch(Vec<adv_gpu::Rect>);

/// Visits at most `max` (at least one) disjoint rectangles covering `region`
/// without allocating into `scratch`.
pub fn for_each_part(
    region: &Region,
    max: usize,
    scratch: &mut PartsScratch,
    mut f: impl FnMut(Rect),
) {
    region.parts_into(max, &mut scratch.0);
    for &r in &scratch.0 {
        f(r.into());
    }
}

/// Visits the disjoint rectangles of `region` without allocating.
pub fn for_each_rect(region: &Region, mut f: impl FnMut(Rect)) {
    region.for_each_rect(|r| f(r.into()));
}
/// The disjoint rectangles of `region`.
pub fn rects(region: &Region) -> Vec<Rect> {
    let mut out = Vec::new();
    for_each_rect(region, |r| out.push(r));
    out
}
fn region(size: (u32, u32), rect: Rect) -> Region {
    let mut region = Region::empty(size);
    region.add(rect.into());
    region
}
fn area(region: &Region) -> u64 {
    region.area()
}
#[derive(Clone, Default)]
struct DamageHistory {
    entries: [(u64, Region); 16],
    first: usize,
    len: usize,
}
impl DamageHistory {
    fn clear(&mut self) {
        self.first = 0;
        self.len = 0;
    }
    #[cfg(not(feature = "gpu"))]
    fn push(&mut self, entry: (u64, Region)) {
        self.entries[(self.first + self.len) % 16] = entry;
        if self.len < 16 {
            self.len += 1;
        } else {
            self.first = (self.first + 1) % 16;
        }
    }
    fn iter(&self) -> impl Iterator<Item = &(u64, Region)> {
        (0..self.len).map(|i| &self.entries[(self.first + i) % 16])
    }
}
fn verify_software() -> bool {
    static VERIFY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *VERIFY.get_or_init(|| std::env::var_os("ADV_VERIFY_SOFTWARE_FRAMES").is_some())
}
/// Shrinks declared damage to the cells whose pixels differ from `previous`,
/// the complete last publication in the same layout (DEV-FRAME-10). Rows
/// compare whole first, then in cell-wide segments. Downstream copies,
/// uploads, composition and upscaling then follow what actually changed. A
/// declared rectangle that mostly changed stays whole.
fn refine_damage(
    surface: &Surface,
    pixels: GuestAddr,
    memory: &dyn SurfaceMemory,
    previous: &[u8],
    previous_pitch: u32,
    declared: &Region,
) -> Result<Region, String> {
    use adv_gpu::region::CELL;
    let format = surface.format;
    let mut out = Region::empty(declared.size());
    for r in rects(declared) {
        let total = u64::from(r.w) * u64::from(r.h);
        let mut changed = 0u64;
        let mut cells = Region::empty(declared.size());
        let mut y = r.y;
        while y < r.y + r.h && changed * 4 <= total * 3 {
            let h = CELL.min(r.y + r.h - y);
            for row in y..y + h {
                let start = format.byte_offset(r.x) as usize;
                let n = surface.span(r.x, r.w) as usize;
                let src = memory.read_wide(
                    surface.row_at(pixels, 0, row) + GuestAddr::from(start as u32),
                    n,
                )?;
                let at = row as usize * previous_pitch as usize + start;
                let old = &previous[at..at + n];
                if *src == *old {
                    continue;
                }
                let mut x = r.x;
                while x < r.x + r.w {
                    let cell = Rect {
                        x,
                        y,
                        w: CELL.min(r.x + r.w - x),
                        h,
                    };
                    if !cells.intersects(cell.into()) {
                        let a = (format.byte_offset(x) - format.byte_offset(r.x)) as usize;
                        let b = a + surface.span(x, cell.w) as usize;
                        if src[a..b] != old[a..b] {
                            cells.add(cell.into());
                            changed += u64::from(cell.w) * u64::from(h);
                        }
                    }
                    x += cell.w;
                }
            }
            y += h;
        }
        if changed * 4 > total * 3 {
            out.add(r.into());
        } else {
            out.union(&cells);
        }
    }
    Ok(out)
}

fn damage_since(history: &DamageHistory, since: u64, serial: u64, full: Rect) -> Region {
    let size = (full.w, full.h);
    if since == serial && since != 0 {
        return Region::empty(size);
    }
    if since == 0 || since > serial || history.iter().next().is_none_or(|(n, _)| since < n - 1) {
        return Region::whole(size);
    }
    let mut result = Region::empty(size);
    for (_, damage) in history.iter().filter(|(n, _)| *n > since) {
        result.union(damage);
    }
    result
}
#[derive(Clone)]
pub struct Surface {
    /// Guest address of the first stored row.
    pub pixels: GuestAddr,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bottom_up: bool,
    /// The locked rectangle and whether the lock is read-only.
    pub locked: Option<(Rect, bool)>,
    /// Bumped by every write through the store or a writable lock.
    pub version: u64,
    pub format: PixelFormat,
    /// BGRA entries owned by this surface. Completed frames retain the old Arc
    /// when the live surface changes its table. Non-indexed formats have no table.
    pub palette: Option<Arc<[[u8; 4]; 256]>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra32,
    Bgr24,
    Rgb565,
    Rgb555,
    Indexed8,
    Indexed4,
    Indexed1,
}
impl PixelFormat {
    /// Storage unit; packed indexed formats use a byte containing several pixels.
    pub fn bytes(self) -> u32 {
        match self {
            Self::Bgra32 => 4,
            Self::Bgr24 => 3,
            Self::Indexed8 | Self::Indexed4 | Self::Indexed1 => 1,
            _ => 2,
        }
    }
    pub fn masks(self) -> (u32, u32, u32) {
        match self {
            Self::Bgra32 | Self::Bgr24 => (0xff0000, 0xff00, 0xff),
            Self::Rgb565 => (0xf800, 0x7e0, 0x1f),
            Self::Rgb555 => (0x7c00, 0x3e0, 0x1f),
            Self::Indexed8 | Self::Indexed4 | Self::Indexed1 => (0, 0, 0),
        }
    }
    pub fn decode(self, p: &[u8]) -> [u8; 4] {
        assert!(
            !self.indexed(),
            "indexed decoding requires a surface palette"
        );
        if self == Self::Bgra32 {
            return p[..4].try_into().unwrap();
        }
        if self == Self::Bgr24 {
            return [p[0], p[1], p[2], 0];
        }
        let v = u32::from(u16::from_le_bytes(p[..2].try_into().unwrap()));
        let (r, g) = match self {
            Self::Rgb565 => ((v >> 11) & 31, ((v >> 5) & 63) * 255 / 63),
            Self::Rgb555 => ((v >> 10) & 31, ((v >> 5) & 31) * 255 / 31),
            Self::Bgra32 | Self::Bgr24 | Self::Indexed8 | Self::Indexed4 | Self::Indexed1 => {
                unreachable!()
            }
        };
        [
            ((v & 31) * 255 / 31) as u8,
            g as u8,
            (r * 255 / 31) as u8,
            0,
        ]
    }
    /// Packed pixel, padded to four bytes. Only the first `bytes()` bytes are stored.
    pub fn encode(self, p: [u8; 4]) -> [u8; 4] {
        assert!(
            !self.indexed(),
            "indexed encoding requires a surface palette"
        );
        if matches!(self, Self::Bgra32 | Self::Bgr24) {
            return p;
        }
        let r = u16::from(p[2]) * 31 / 255;
        let b = u16::from(p[0]) * 31 / 255;
        let value = match self {
            Self::Rgb565 => r << 11 | (u16::from(p[1]) * 63 / 255) << 5 | b,
            Self::Rgb555 => r << 10 | (u16::from(p[1]) * 31 / 255) << 5 | b,
            Self::Bgra32 | Self::Bgr24 | Self::Indexed8 | Self::Indexed4 | Self::Indexed1 => {
                unreachable!()
            }
        };
        let [lo, hi] = value.to_le_bytes();
        [lo, hi, 0, 0]
    }
}

fn encode_pixel(format: PixelFormat, palette: Option<&[[u8; 4]; 256]>, pixel: [u8; 4]) -> [u8; 4] {
    if !format.indexed() {
        return format.encode(pixel);
    }
    let mut closest = 0;
    let mut distance = u32::MAX;
    for (index, color) in palette.unwrap_or(&BLACK_PALETTE)[..format.colors()]
        .iter()
        .enumerate()
    {
        let current = (0..3)
            .map(|channel| {
                let difference = i32::from(color[channel]) - i32::from(pixel[channel]);
                (difference * difference) as u32
            })
            .sum();
        if current < distance {
            closest = index as u8;
            distance = current;
            if current == 0 {
                break;
            }
        }
    }
    [closest, 0, 0, 0]
}

/// Destination bounds before clipping. Signed origins preserve the sampling phase
/// when a front clips a scaled transfer against the surface edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlitRect {
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
}

/// A decoder-owned, immutable top-down BGRA image. Presentation does not own a
/// decoder or clock, and retains at most the newest image for each layer.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bgra: Arc<[u8]>,
    #[cfg(feature = "gpu")]
    pub picture: Option<Arc<crate::frame::DecodedPicture>>,
}

impl VideoFrame {
    pub fn from_bgra(width: u32, height: u32, pitch: u32, bgra: Arc<[u8]>) -> Self {
        Self {
            width,
            height,
            pitch,
            bgra,
            #[cfg(feature = "gpu")]
            picture: None,
        }
    }
    pub fn bgra(&self) -> std::borrow::Cow<'_, [u8]> {
        #[cfg(feature = "gpu")]
        if let Some(picture) = &self.picture {
            return std::borrow::Cow::Owned(picture.bgra());
        }
        std::borrow::Cow::Borrowed(&self.bgra)
    }
}

#[derive(Clone, Debug)]
pub struct VideoLayer {
    pub frame: VideoFrame,
    pub source: Rect,
    pub destination: BlitRect,
    /// Opaque video-window border, painted atomically before the decoded image.
    /// When supplied its rectangle covers the owner clip rectangle.
    pub background: Option<(BlitRect, [u8; 4])>,
    /// Owner client bounds, expressed in the presentation canvas.
    pub clip: Rect,
    /// Logical client extent for destination, background and clip coordinates.
    /// The completed base frame may have a different backbuffer resolution.
    pub canvas: (u32, u32),
    pub visible: bool,
    pub hide_cursor: bool,
}

#[cfg(feature = "gpu")]
fn video_layout_matches(a: &Arc<[(u64, VideoLayer)]>, b: &Arc<[(u64, VideoLayer)]>) -> bool {
    if Arc::ptr_eq(a, b) {
        return true;
    }
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|((id_a, la), (id_b, lb))| {
            id_a == id_b
                && la.source == lb.source
                && la.destination == lb.destination
                && la.background == lb.background
                && la.clip == lb.clip
                && la.canvas == lb.canvas
                && la.visible == lb.visible
                && la.hide_cursor == lb.hide_cursor
                && la.frame.width == lb.frame.width
                && la.frame.height == lb.frame.height
                && la.frame.picture.is_some() == lb.frame.picture.is_some()
        })
}

/// Visible geometry in completed-frame pixels, shared by software capture and
/// the GPU presenter. UVs crop the immutable decoder image without repacking it.
/// The decoded layers' planes over a base of `extent`, as the native display
/// composes them. Taking a picture remains the compositor's action.
#[cfg(feature = "gpu")]
fn video_planes(
    video: &[(u64, VideoLayer)],
    extent: (u32, u32),
) -> Arc<[crate::frame::VideoPlane]> {
    video
        .iter()
        .filter_map(|(id, layer)| {
            let picture = layer.frame.picture.as_ref()?;
            let mapped;
            let layer = if layer.canvas != extent {
                mapped = layer.mapped(extent).expect("validated video mapping");
                &mapped
            } else {
                layer
            };
            let layout = layer.layout(extent).expect("validated video geometry");
            if layout.video.is_none() && layout.background.is_none() {
                return None;
            }
            let region = layout.video.unwrap_or(VideoRegion {
                destination: Rect::default(),
                source_uv: [0.0; 4],
            });
            Some(crate::frame::VideoPlane {
                id: *id,
                picture: picture.clone(),
                geometry: crate::frame::VideoGeometry {
                    source: (layer.frame.width, layer.frame.height),
                    destination: adv_gpu::Rect {
                        x: region.destination.x,
                        y: region.destination.y,
                        w: region.destination.w,
                        h: region.destination.h,
                    },
                    source_uv: region.source_uv,
                    background: layout.background.map(|(r, c)| {
                        (
                            adv_gpu::Rect {
                                x: r.x,
                                y: r.y,
                                w: r.w,
                                h: r.h,
                            },
                            c,
                        )
                    }),
                    clip: adv_gpu::Rect {
                        x: layer.clip.x,
                        y: layer.clip.y,
                        w: layer.clip.w,
                        h: layer.clip.h,
                    },
                    hide_cursor: layer.hide_cursor,
                },
            })
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub struct VideoRegion {
    pub destination: Rect,
    pub source_uv: [f32; 4],
}
#[derive(Clone, Copy, Debug)]
pub struct VideoLayout {
    pub video: Option<VideoRegion>,
    pub background: Option<(Rect, [u8; 4])>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoCursorRegion {
    pub rectangle: Rect,
    pub hide_cursor: bool,
}
impl VideoCursorRegion {
    /// Regions are ordered like paint commands; the uppermost window owns the
    /// cursor, including when that window explicitly leaves its cursor visible.
    pub fn hidden_at(regions: &[Self], x: i32, y: i32) -> bool {
        regions
            .iter()
            .rev()
            .find(|region| {
                let dx = i64::from(x) - i64::from(region.rectangle.x);
                let dy = i64::from(y) - i64::from(region.rectangle.y);
                dx >= 0
                    && dy >= 0
                    && dx < i64::from(region.rectangle.w)
                    && dy < i64::from(region.rectangle.h)
            })
            .is_some_and(|region| region.hide_cursor)
    }
}
impl VideoLayout {
    pub fn cursor_region(&self, hide_cursor: bool) -> Option<VideoCursorRegion> {
        self.background
            .map(|(rect, _)| rect)
            .or_else(|| self.video.map(|video| video.destination))
            .map(|rectangle| VideoCursorRegion {
                rectangle,
                hide_cursor,
            })
    }
}
impl VideoLayer {
    /// The composed layer as top-down BGRA of the canvas size, over black.
    pub fn image(&self) -> Result<Vec<u8>, String> {
        let (width, height) = self.canvas;
        size(width, height)?;
        let mut out = Snapshot {
            width,
            height,
            bgra: [0, 0, 0, 0xff].repeat(width as usize * height as usize),
            ..Default::default()
        };
        self.compose(&mut out)?;
        Ok(out.bgra)
    }

    pub fn layout(&self, extent: (u32, u32)) -> Result<VideoLayout, String> {
        self.validate()?;
        let mapped;
        let layer = if self.canvas != extent {
            mapped = self.mapped(extent)?;
            &mapped
        } else {
            self
        };
        let video = layer.clipped_rect(extent).map(|rect| {
            let sx = f64::from(layer.source.w) / f64::from(layer.destination.w);
            let sy = f64::from(layer.source.h) / f64::from(layer.destination.h);
            VideoRegion {
                destination: rect,
                source_uv: [
                    ((f64::from(layer.source.x)
                        + (f64::from(rect.x) - layer.destination.x as f64) * sx)
                        / f64::from(layer.frame.width)) as f32,
                    ((f64::from(layer.source.y)
                        + (f64::from(rect.y) - layer.destination.y as f64) * sy)
                        / f64::from(layer.frame.height)) as f32,
                    (f64::from(rect.w) * sx / f64::from(layer.frame.width)) as f32,
                    (f64::from(rect.h) * sy / f64::from(layer.frame.height)) as f32,
                ],
            }
        });
        Ok(VideoLayout {
            video,
            background: layer.background.and_then(|(rect, color)| {
                layer.clip_rectangle(rect, extent).map(|rect| (rect, color))
            }),
        })
    }
    pub fn validate(&self) -> Result<(), String> {
        size(self.frame.width, self.frame.height)?;
        size(self.canvas.0, self.canvas.1)?;
        let row = self
            .frame
            .width
            .checked_mul(4)
            .ok_or("video row overflow")?;
        let bytes = u64::from(self.frame.pitch) * u64::from(self.frame.height - 1) + u64::from(row);
        #[cfg(feature = "gpu")]
        let yuv = self.frame.picture.is_some();
        #[cfg(not(feature = "gpu"))]
        let yuv = false;
        if !yuv && (self.frame.pitch < row || bytes > self.frame.bgra.len() as u64) {
            return Err("invalid video frame layout".into());
        }
        if self.source.w == 0
            || self.source.h == 0
            || self
                .source
                .x
                .checked_add(self.source.w)
                .is_none_or(|x| x > self.frame.width)
            || self
                .source
                .y
                .checked_add(self.source.h)
                .is_none_or(|y| y > self.frame.height)
            || self
                .destination
                .x
                .checked_add(i64::from(self.destination.w))
                .is_none()
            || self
                .destination
                .y
                .checked_add(i64::from(self.destination.h))
                .is_none()
        {
            return Err("invalid video rectangle".into());
        }
        if let Some((rect, _)) = self.background
            && (rect.x > i64::from(self.clip.x)
                || rect.y > i64::from(self.clip.y)
                || rect
                    .x
                    .checked_add(i64::from(rect.w))
                    .is_none_or(|right| right < i64::from(self.clip.x) + i64::from(self.clip.w))
                || rect
                    .y
                    .checked_add(i64::from(rect.h))
                    .is_none_or(|bottom| bottom < i64::from(self.clip.y) + i64::from(self.clip.h)))
        {
            return Err("video background does not cover owner clip".into());
        }
        Ok(())
    }
    pub fn clipped_rect(&self, extent: (u32, u32)) -> Option<Rect> {
        self.clip_rectangle(self.destination, extent)
    }
    fn map_rectangle(&self, rectangle: BlitRect, extent: (u32, u32)) -> Result<BlitRect, String> {
        fn coordinate(value: i64, logical: u32, actual: u32) -> Result<i64, String> {
            if logical == 0 {
                return Err("empty logical video canvas".into());
            }
            i64::try_from((i128::from(value) * i128::from(actual)).div_euclid(i128::from(logical)))
                .map_err(|_| "video coordinate overflow".into())
        }
        let x = coordinate(rectangle.x, self.canvas.0, extent.0)?;
        let y = coordinate(rectangle.y, self.canvas.1, extent.1)?;
        let right = coordinate(
            rectangle
                .x
                .checked_add(i64::from(rectangle.w))
                .ok_or("video rectangle overflow")?,
            self.canvas.0,
            extent.0,
        )?;
        let bottom = coordinate(
            rectangle
                .y
                .checked_add(i64::from(rectangle.h))
                .ok_or("video rectangle overflow")?,
            self.canvas.1,
            extent.1,
        )?;
        Ok(BlitRect {
            x,
            y,
            w: u32::try_from(right - x).map_err(|_| "video width overflow")?,
            h: u32::try_from(bottom - y).map_err(|_| "video height overflow")?,
        })
    }
    fn mapped(&self, extent: (u32, u32)) -> Result<Self, String> {
        size(extent.0, extent.1)?;
        let mut layer = self.clone();
        layer.destination = self.map_rectangle(self.destination, extent)?;
        layer.background = self
            .background
            .map(|(rect, color)| self.map_rectangle(rect, extent).map(|rect| (rect, color)))
            .transpose()?;
        let clip = self.map_rectangle(
            BlitRect {
                x: i64::from(self.clip.x),
                y: i64::from(self.clip.y),
                w: self.clip.w,
                h: self.clip.h,
            },
            extent,
        )?;
        layer.clip = Rect {
            x: u32::try_from(clip.x).map_err(|_| "video clip overflow")?,
            y: u32::try_from(clip.y).map_err(|_| "video clip overflow")?,
            w: clip.w,
            h: clip.h,
        };
        layer.canvas = extent;
        Ok(layer)
    }
    fn clip_rectangle(&self, destination: BlitRect, extent: (u32, u32)) -> Option<Rect> {
        if self.canvas != extent {
            return self
                .mapped(extent)
                .ok()?
                .clip_rectangle(self.map_rectangle(destination, extent).ok()?, extent);
        }
        if !self.visible || destination.w == 0 || destination.h == 0 {
            return None;
        }
        let left = destination.x.max(i64::from(self.clip.x)).max(0);
        let top = destination.y.max(i64::from(self.clip.y)).max(0);
        let right = destination
            .x
            .checked_add(i64::from(destination.w))?
            .min(i64::from(self.clip.x) + i64::from(self.clip.w))
            .min(i64::from(self.canvas.0.min(extent.0)));
        let bottom = destination
            .y
            .checked_add(i64::from(destination.h))?
            .min(i64::from(self.clip.y) + i64::from(self.clip.h))
            .min(i64::from(self.canvas.1.min(extent.1)));
        (right > left && bottom > top).then_some(Rect {
            x: left as u32,
            y: top as u32,
            w: (right - left) as u32,
            h: (bottom - top) as u32,
        })
    }
    fn pixel<'a>(&self, pixels: &'a [u8], x: u32, y: u32) -> &'a [u8] {
        // Sample pixel centres, matching the host GPU's nearest texture sampler.
        // Clipping keeps the original destination origin and sampling phase.
        let sx = u64::from(self.source.x)
            + (((i64::from(x) - self.destination.x) as u64 * 2 + 1) * u64::from(self.source.w))
                / (u64::from(self.destination.w) * 2);
        let sy = u64::from(self.source.y)
            + (((i64::from(y) - self.destination.y) as u64 * 2 + 1) * u64::from(self.source.h))
                / (u64::from(self.destination.h) * 2);
        let at = sy as usize * self.frame.pitch as usize + sx as usize * 4;
        &pixels[at..at + 4]
    }
    fn compose(&self, out: &mut Snapshot) -> Result<(), String> {
        self.validate()?;
        if self.canvas != (out.width, out.height) {
            return self.mapped((out.width, out.height))?.compose(out);
        }
        if let Some((background, color)) = self.background
            && let Some(rect) = self.clip_rectangle(background, (out.width, out.height))
        {
            for y in rect.y..rect.y + rect.h {
                for x in rect.x..rect.x + rect.w {
                    let at = (y as usize * out.width as usize + x as usize) * 4;
                    out.bgra[at..at + 4].copy_from_slice(&color);
                }
            }
        }
        let Some(rect) = self.clipped_rect((out.width, out.height)) else {
            return Ok(());
        };
        let pixels = self.frame.bgra();
        for y in rect.y..rect.y + rect.h {
            for x in rect.x..rect.x + rect.w {
                let at = (y as usize * out.width as usize + x as usize) * 4;
                out.bgra[at..at + 4].copy_from_slice(self.pixel(&pixels, x, y));
            }
        }
        Ok(())
    }
    /// The shell uploads this clipped patch through its existing opaque pipeline.
    /// CPU work touches decoded video only; a native base image stays on the GPU.
    pub fn rasterize(
        &self,
        extent: (u32, u32),
        out: &mut Snapshot,
    ) -> Result<Option<Rect>, String> {
        self.validate()?;
        if self.canvas != extent {
            return self.mapped(extent)?.rasterize(extent, out);
        }
        let video = self.clipped_rect(extent);
        let Some(rect) = self
            .background
            .and_then(|(rect, _)| self.clip_rectangle(rect, extent))
            .or(video)
        else {
            return Ok(None);
        };
        out.width = rect.w;
        out.height = rect.h;
        out.bgra.resize(rect.w as usize * rect.h as usize * 4, 0);
        let pixels = self.frame.bgra();
        for y in 0..rect.h {
            for x in 0..rect.w {
                let at = (y as usize * rect.w as usize + x as usize) * 4;
                let dx = rect.x + x;
                let dy = rect.y + y;
                if video.is_some_and(|v| dx >= v.x && dx < v.x + v.w && dy >= v.y && dy < v.y + v.h)
                {
                    out.bgra[at..at + 4].copy_from_slice(self.pixel(&pixels, dx, dy));
                } else {
                    out.bgra[at..at + 4].copy_from_slice(&self.background.unwrap().1);
                }
            }
        }
        Ok(Some(rect))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sampling {
    #[default]
    Nearest,
    /// Select the source pixel containing the destination pixel's centre.
    PixelCentre,
    /// Combine decoded color channels when reducing, selecting pixel centres
    /// on an enlarged axis. Palette indices are never combined as colors.
    AndColour,
    OrColour,
    And,
    Or,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BlitOptions {
    pub mirror_x: bool,
    pub mirror_y: bool,
    pub sampling: Sampling,
    /// Inclusive source color key: raw source pixels in range are not copied.
    pub key: Option<(u32, u32)>,
    /// Destination pixels outside this rectangle are left untouched; the
    /// source still maps onto the whole destination rectangle.
    pub clip: Option<Rect>,
}

/// The written part of `dr` as (left, top, right, bottom): inside `d` and
/// the optional clip. Empty when right <= left or bottom <= top.
fn written(dr: BlitRect, d: &Surface, clip: Option<Rect>) -> Result<(i64, i64, i64, i64), String> {
    let mut bounds = (0, 0, i64::from(d.width), i64::from(d.height));
    if let Some(c) = clip {
        bounds = (
            bounds.0.max(i64::from(c.x)),
            bounds.1.max(i64::from(c.y)),
            bounds.2.min(i64::from(c.x) + i64::from(c.w)),
            bounds.3.min(i64::from(c.y) + i64::from(c.h)),
        );
    }
    let overflow = || "destination overflow".to_string();
    Ok((
        dr.x.max(bounds.0),
        dr.y.max(bounds.1),
        dr.x.checked_add(i64::from(dr.w))
            .ok_or_else(overflow)?
            .min(bounds.2),
        dr.y.checked_add(i64::from(dr.h))
            .ok_or_else(overflow)?
            .min(bounds.3),
    ))
}

impl Surface {
    pub fn decode_pixel(&self, raw: &[u8]) -> [u8; 4] {
        decode_pixel(self.format, self.palette.as_deref(), raw)
    }
    /// Packed pixel, with indexed colors chosen by nearest RGB distance.
    /// Equal distances choose the first palette entry; alpha is not compared.
    pub fn encode_pixel(&self, pixel: [u8; 4]) -> [u8; 4] {
        encode_pixel(self.format, self.palette.as_deref(), pixel)
    }
    pub fn rect(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        }
    }
    pub fn row(&self, x: u32, y: u32) -> GuestAddr {
        self.row_at(self.pixels, x, y)
    }
    /// Guest address of `(x, y)` relative to an architecture-width base `pixels`.
    pub fn row_at(&self, pixels: GuestAddr, x: u32, y: u32) -> GuestAddr {
        let row = if self.bottom_up {
            self.height - 1 - y
        } else {
            y
        };
        pixels
            + GuestAddr::from(row) * GuestAddr::from(self.pitch)
            + GuestAddr::from(self.format.byte_offset(x))
    }
}

struct Arena {
    free: Vec<(GuestAddr, u64)>,
    regions: Vec<(GuestAddr, u64)>,
    capacity: u64,
}
const ARENA_GROWTH_BYTES: u32 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct ArenaUsage {
    pub capacity: u64,
    pub free: u64,
    pub largest_free: u32,
    pub pixel_bytes: u64,
    pub live_surfaces: usize,
}
fn merge_ranges(ranges: &mut Vec<(GuestAddr, u64)>) {
    ranges.sort_unstable();
    let mut merged: Vec<(GuestAddr, u64)> = Vec::with_capacity(ranges.len());
    for &(start, len) in ranges.iter() {
        if len == 0 {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && last.0.checked_add(last.1) == Some(start)
            && let Some(combined) = last.1.checked_add(len)
        {
            last.1 = combined;
            continue;
        }
        merged.push((start, len));
    }
    *ranges = merged;
}

impl Arena {
    fn contains(&self, address: GuestAddr, bytes: u64) -> bool {
        bytes != 0
            && address.checked_add(bytes).is_some_and(|end| {
                self.regions
                    .iter()
                    .any(|&(base, len)| address >= base && end <= base + len)
            })
    }
    fn new(start: GuestAddr, len: u64) -> Result<Self, String> {
        start.checked_add(len).ok_or("arena overflow")?;
        if start == 0 || !start.is_multiple_of(16) || len == 0 {
            return Err("arena must be non-null, aligned and nonempty".into());
        }
        Ok(Self {
            free: vec![(start, len)],
            regions: vec![(start, len)],
            capacity: len,
        })
    }
    fn extend(&mut self, start: GuestAddr, len: u64) -> Result<(), String> {
        let end = start.checked_add(len).ok_or("arena overflow")?;
        let new_capacity = self.capacity.checked_add(len).ok_or("arena overflow")?;
        if start == 0
            || len == 0
            || !start.is_multiple_of(16)
            || !len.is_multiple_of(16)
            || self
                .regions
                .iter()
                .any(|&(base, length)| start < base + length && base < end)
        {
            return Err("invalid or overlapping arena extension".into());
        }
        self.regions.push((start, len));
        merge_ranges(&mut self.regions);
        self.capacity = new_capacity;
        self.release(start, len);
        Ok(())
    }
    fn alloc(&mut self, n: u32, m: &mut dyn SurfaceMemory) -> Result<GuestAddr, String> {
        let n = u64::from(n.checked_add(15).ok_or("allocation overflow")? & !15);
        let index = self
            .free
            .iter()
            .position(|(_, len)| *len >= n)
            .ok_or("surface arena exhausted")?;
        let (p, len) = self.free[index];
        m.writable_wide(p, n as usize)?;
        self.free[index] = (p + n, len - n);
        if len == n {
            self.free.remove(index);
        }
        Ok(p)
    }
    fn release(&mut self, p: GuestAddr, n: u64) {
        if n == 0 {
            return;
        }
        let Some(aligned) = n.checked_next_multiple_of(16) else {
            return;
        };
        if p.checked_add(aligned).is_none() {
            return;
        }
        self.free.push((p, aligned));
        merge_ranges(&mut self.free);
    }
}

/// Layers, the base extent they were mapped to, and their planes.
#[cfg(feature = "gpu")]
type NativeVideo = (
    Arc<[(u64, VideoLayer)]>,
    (u32, u32),
    Arc<[crate::frame::VideoPlane]>,
);
/// The planes' pixels as last read, positioned in the base window.
#[cfg(feature = "gpu")]
#[derive(Default)]
struct Windows {
    /// A submitted front is either still held by its swap or frozen for reuse.
    fronts: BTreeMap<u32, crate::gpu::Image>,
    layers: Arc<[crate::frame::WindowLayer]>,
    /// No frame carried `layers` yet.
    unshown: bool,
    /// The last version a read gave.
    version: u64,
}
pub struct Surfaces<P: Presenter> {
    pub presenter: P,
    pub milestones: Option<Arc<crate::Milestones>>,
    #[cfg(feature = "gpu")]
    gpu: crate::gpu::Gpu,
    #[cfg(feature = "gpu")]
    software_slots: BTreeMap<u32, slots::Slots>,
    #[cfg(feature = "gpu")]
    software_video: Option<Arc<[(u64, VideoLayer)]>>,
    /// The planes last built from `video_layers`, for the base extent.
    #[cfg(feature = "gpu")]
    native_video: NativeVideo,
    /// The native surface last presented, when it is the current base.
    #[cfg(feature = "gpu")]
    native_source: Option<u32>,
    /// Execution-wide submission that last published this store's native base.
    #[cfg(feature = "gpu")]
    native_publication: Option<u64>,
    #[cfg(feature = "gpu")]
    video_base: Option<crate::gpu::Target>,
    #[cfg(feature = "gpu")]
    windows: Windows,
    pub stats: GraphicsStats,
    /// Display size: the primary surface's size.
    pub width: u32,
    pub height: u32,
    /// Format of the primary surface and of surfaces that do not name one.
    pub display_format: PixelFormat,
    /// True while an exclusive graphics front owns the display mode.
    exclusive_display_mode: bool,
    arena: Arena,
    /// Next id; surfaces and device contexts share the numbering.
    next: u32,
    surfaces: BTreeMap<u32, Entry>,
    damage_history: DamageHistory,
    software_source: Option<u32>,
    software_pending: Option<SoftwareFrame>,
    flush_pending: Arc<AtomicBool>,

    primary: Option<u32>,
    deferred_presentation: bool,
    pending_frame: Option<PendingFrame>,
    retained_frame: Option<PendingFrame>,
    video_layers: Arc<[(u64, VideoLayer)]>,
    /// Windows shown over the base, bottom first, and the base window's size
    /// they are placed in.
    planes: Vec<Plane>,
    plane_canvas: (u32, u32),
    /// Base pixels that planes changed, exposed or covered since the last
    /// publication. Plane pixels are not base memory, so this damage is never
    /// refined against it.
    plane_damage: Vec<Rect>,
    captured_serial: u64,
    conversion: Snapshot,
    blit_row: Vec<u8>,
    blit_columns: Vec<usize>,
    blit_sample: Vec<u8>,
    blit_source: Vec<u8>,
    text_patch: Vec<u8>,
    frame_mailbox: Option<(FrameProducer, adv_sync::WakeEvent)>,
}

struct SoftwareFrame {
    source: u32,
    writer: u32,
    started: std::time::Instant,
    damage: Region,
}

#[derive(Clone, Copy)]
pub enum FlushReason {
    Wait,
    Message,
    Timeout,
    Immediate,
}

impl<P: Presenter> Surfaces<P> {
    #[cfg(feature = "gpu")]
    pub fn device(&self) -> &adv_gpu::Device {
        self.gpu.device()
    }

    /// A store whose pixels and front objects live in the 32-bit guest range `arena..arena + len`.
    pub fn new(
        width: u32,
        height: u32,
        arena: u32,
        len: u32,
        presenter: P,
    ) -> Result<Self, String> {
        let start = address_from_u32(arena);
        let length = u64::from(len);
        range32(start, length)?;
        Self::new_wide(width, height, start, length, presenter)
    }

    /// A store whose pixels and front objects live in the architecture-width guest range `arena..arena + len`.
    pub fn new_wide(
        width: u32,
        height: u32,
        arena: GuestAddr,
        len: u64,
        presenter: P,
    ) -> Result<Self, String> {
        size(width, height)?;
        Ok(Self {
            presenter,
            milestones: None,
            #[cfg(feature = "gpu")]
            gpu: crate::gpu::Gpu::execution(false).map_err(|e| e.to_string())?,
            #[cfg(feature = "gpu")]
            software_slots: BTreeMap::new(),
            #[cfg(feature = "gpu")]
            software_video: None,
            #[cfg(feature = "gpu")]
            native_video: (Arc::from([]), (0, 0), Arc::from([])),
            #[cfg(feature = "gpu")]
            native_source: None,
            #[cfg(feature = "gpu")]
            native_publication: None,
            #[cfg(feature = "gpu")]
            video_base: None,
            #[cfg(feature = "gpu")]
            windows: Windows::default(),
            stats: GraphicsStats::default(),
            width,
            height,
            display_format: PixelFormat::Bgra32,
            exclusive_display_mode: false,
            arena: Arena::new(arena, len)?,
            next: 16,
            surfaces: BTreeMap::new(),
            damage_history: DamageHistory::default(),
            software_source: None,
            software_pending: None,
            flush_pending: Arc::default(),

            primary: None,
            deferred_presentation: false,
            pending_frame: None,
            retained_frame: None,
            video_layers: Arc::from([]),
            planes: Vec::new(),
            plane_canvas: (0, 0),
            plane_damage: Vec::new(),
            captured_serial: 0,
            conversion: Snapshot::default(),
            blit_row: Vec::new(),
            blit_columns: Vec::new(),
            blit_sample: Vec::new(),
            blit_source: Vec::new(),
            text_patch: Vec::new(),
            frame_mailbox: None,
        })
    }

    /// A fresh id for a surface or a device context.
    pub fn new_id(&mut self) -> u32 {
        let id = self.next;
        self.next += 1;
        id
    }

    pub fn get(&self, id: u32) -> Option<&Surface> {
        self.surfaces.get(&id).map(|entry| &entry.layout)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Surface> {
        self.surfaces.get_mut(&id).map(|entry| &mut entry.layout)
    }

    /// Full architecture-width guest virtual address of surface `id`'s first stored row.
    pub fn pixels_addr(&self, id: u32) -> Option<GuestAddr> {
        self.surfaces.get(&id).map(Entry::pixels_addr)
    }

    /// 32-bit guest virtual address of surface `id`'s first stored row, rejecting
    /// surfaces whose extent does not fit inside `0..2^32`.
    pub fn pixels_addr32(&self, id: u32) -> Result<u32, String> {
        let entry = self
            .surfaces
            .get(&id)
            .ok_or_else(|| "unknown surface".to_string())?;
        let bytes = u64::from(entry.pitch) * u64::from(entry.height);
        range32(entry.pixels_addr(), bytes)
    }

    /// Full architecture-width guest virtual address of `(x, y)` in surface `id`.
    pub fn row_addr(&self, id: u32, x: u32, y: u32) -> Option<GuestAddr> {
        self.surfaces.get(&id).map(|entry| entry.row_wide(x, y))
    }

    /// Cold allocation diagnostics. Released pixels remain reusable in the
    /// process pool; mappings belong to the assembly's guest address space.
    pub fn arena_usage(&self) -> ArenaUsage {
        ArenaUsage {
            capacity: self.arena.capacity,
            free: self.arena.free.iter().map(|&(_, len)| len).sum(),
            largest_free: u32::try_from(self.arena_largest_free()).unwrap_or(u32::MAX),
            pixel_bytes: self
                .surfaces
                .values()
                .filter(|s| s.pixels_addr() != 0)
                .map(|s| u64::from(s.pitch) * u64::from(s.height))
                .sum(),
            live_surfaces: self.surfaces.len(),
        }
    }

    /// Full 64-bit size of the largest contiguous free block in the arena.
    pub fn arena_largest_free(&self) -> u64 {
        self.arena
            .free
            .iter()
            .map(|&(_, len)| len)
            .max()
            .unwrap_or(0)
    }

    /// Bytes to map when an allocation does not fit a reusable block. A zero
    /// request fits now; None means the requested byte size overflows.
    /// Mapping limits remain with the caller's shared guest address space.
    pub fn arena_growth(&self, needed: u32) -> Option<u32> {
        let needed = needed.checked_add(15)? & !15;
        if self
            .arena
            .free
            .iter()
            .any(|&(_, len)| len >= u64::from(needed))
        {
            return Some(0);
        }
        Some(needed.max(ARENA_GROWTH_BYTES))
    }

    /// Adopt a disjoint, already mapped 32-bit guest range into the same allocator.
    /// The caller must retire its mapping if this validation fails.
    pub fn extend_arena(&mut self, address: u32, length: u32) -> Result<(), String> {
        let start = address_from_u32(address);
        let len = u64::from(length);
        range32(start, len)?;
        self.extend_arena_wide(start, len)
    }

    /// Adopt a disjoint, already mapped architecture-width guest range into the same allocator.
    /// The caller must retire its mapping if this validation fails.
    pub fn extend_arena_wide(&mut self, address: GuestAddr, length: u64) -> Result<(), String> {
        self.arena.extend(address, length)
    }

    /// Whether the arena already holds at least one region above 4 GiB.
    pub fn is_wide_arena(&self) -> bool {
        self.arena
            .regions
            .iter()
            .any(|&(base, _)| base >= (1u64 << 32))
    }

    /// Replace an empty Win32 bootstrap arena with a 64-bit guest range.
    pub fn reset_arena_wide(&mut self, address: GuestAddr, length: u64) -> Result<(), String> {
        if !self.surfaces.is_empty() {
            return Err("cannot reset arena with live surfaces".into());
        }
        self.arena = Arena::new(address, length)?;
        Ok(())
    }

    pub fn set_palette(
        &mut self,
        id: u32,
        start: u32,
        entries: &[[u8; 4]],
        m: &dyn SurfaceMemory,
    ) -> Result<usize, String> {
        self.flush(m, FlushReason::Immediate)?;
        let surface = self
            .surfaces
            .get_mut(&id)
            .ok_or("unknown palette surface")?;
        if !surface.format.indexed() {
            return Err("surface is not indexed".into());
        }
        let start = start.min(surface.format.colors() as u32) as usize;
        let count = entries.len().min(surface.format.colors() - start);
        if count != 0 {
            let table = surface
                .palette
                .get_or_insert_with(|| Arc::new(BLACK_PALETTE));
            Arc::make_mut(table)[start..start + count].copy_from_slice(&entries[..count]);
            surface.version = surface.version.wrapping_add(1);
        }
        Ok(count)
    }

    pub fn palette_entries(&self, id: u32, start: u32, count: u32) -> Option<&[[u8; 4]]> {
        let surface = self.surfaces.get(&id)?;
        if !surface.format.indexed() {
            return None;
        }
        let start = start.min(surface.format.colors() as u32) as usize;
        let count = (count as usize).min(surface.format.colors() - start);
        Some(&surface.palette.as_deref().unwrap_or(&BLACK_PALETTE)[start..start + count])
    }

    pub fn contains(&self, id: u32) -> bool {
        self.surfaces.contains_key(&id)
    }

    /// The primary surface, if one exists yet.
    pub fn primary_id(&self) -> Option<u32> {
        self.primary
    }

    /// Stops treating the primary surface as the display; it stays an
    /// ordinary surface and the next primary is created anew.
    pub fn detach_primary(&mut self) -> Option<u32> {
        self.primary.take()
    }

    /// Source of the newest submitted base, including a queued software frame.
    pub fn base_source(&self) -> Option<u32> {
        if let Some(pending) = &self.software_pending {
            return Some(pending.source);
        }
        #[cfg(feature = "gpu")]
        if self.native_source.is_some() {
            return self.native_source;
        }
        self.software_source
    }

    /// Drop cached presentation/publication state tied to `id`'s previous backing,
    /// residency, or geometry so later layer updates and presentations rebuild cleanly.
    fn invalidate_surface_presentation(&mut self, id: u32) {
        #[cfg(feature = "gpu")]
        {
            self.software_slots.remove(&id);
            self.windows.fronts.remove(&id);
            if self.native_source == Some(id) {
                self.native_source = None;
                self.native_publication = None;
            }
            if self.software_source == Some(id) {
                self.software_video = None;
            }
        }
        if self.software_source == Some(id) {
            self.software_source = None;
            self.damage_history.clear();
        }
        // A pending frame cannot outlive the pixels it would publish.
        if self
            .software_pending
            .as_ref()
            .is_some_and(|p| p.source == id)
        {
            self.take_software_frame();
        }
    }

    /// Delete surface `id` and free its pixels.
    pub fn delete(&mut self, id: u32) -> bool {
        let Some(s) = self.surfaces.remove(&id) else {
            return false;
        };
        self.invalidate_surface_presentation(id);
        // Imported guest storage is retired by its frontend owner, not returned
        // to the surface allocator's free list.
        let byte_len = u64::from(s.pitch) * u64::from(s.height);
        let pixels = s.pixels_addr();
        if s.arena_owned && s.residency.has_cpu() && self.arena.contains(pixels, byte_len) {
            self.arena.release(pixels, byte_len);
        }
        true
    }

    /// Guest memory from the arena for 32-bit front objects (COM objects, vtables).
    /// Rejects allocations whose extent crosses or exceeds `2^32` without leaking them.
    pub fn alloc(&mut self, n: u32, m: &mut dyn SurfaceMemory) -> Result<u32, String> {
        let aligned = u64::from(n.checked_add(15).ok_or("allocation overflow")? & !15);
        let addr = self.alloc_wide(n, m)?;
        match range32(addr, aligned) {
            Ok(addr32) => Ok(addr32),
            Err(error) => {
                self.arena.release(addr, aligned);
                Err(error)
            }
        }
    }

    /// Guest memory from the arena at an architecture-width address.
    pub fn alloc_wide(&mut self, n: u32, m: &mut dyn SurfaceMemory) -> Result<GuestAddr, String> {
        self.arena.alloc(n, m)
    }

    pub fn release(&mut self, p: u32, n: u32) {
        let start = address_from_u32(p);
        let len = u64::from(n);
        if range32(start, len).is_ok() {
            self.release_wide(start, len);
        }
    }

    pub fn release_wide(&mut self, p: GuestAddr, n: u64) {
        self.arena.release(p, n);
    }

    pub fn set_deferred_presentation(&mut self, enabled: bool) -> Result<(), String> {
        if !enabled {
            self.capture_complete()?;
        }
        self.deferred_presentation = enabled;
        Ok(())
    }

    /// Publish a movie sample or a layout/visibility change independently of a
    /// game Present. The retained base remains immutable beneath every layer.
    pub fn set_video_layer(
        &mut self,
        key: u64,
        layer: Option<VideoLayer>,
        m: &dyn SurfaceMemory,
    ) -> Result<u64, String> {
        let has_frame = layer.is_some();
        if let Some(layer) = &layer {
            layer.validate()?;
        } else if !self.video_layers.iter().any(|(id, _)| *id == key) {
            return Ok(self.stats.presentations);
        }
        self.flush(m, FlushReason::Immediate)?;
        #[cfg(feature = "gpu")]
        let video_canvas = layer
            .as_ref()
            .or_else(|| {
                self.video_layers
                    .iter()
                    .find(|(id, _)| *id == key)
                    .map(|(_, layer)| layer)
            })
            .unwrap()
            .canvas;
        let serial = self
            .stats
            .presentations
            .checked_add(1)
            .ok_or("presentation serial exhausted")?;
        let mut video = self.video_layers.to_vec();
        video.retain(|(id, _)| *id != key);
        if let Some(layer) = layer {
            video.push((key, layer));
            video.sort_by_key(|(id, _)| *id);
        }
        self.video_layers = Arc::from(video);
        #[cfg(feature = "gpu")]
        self.present_video(m, serial, video_canvas)?;
        if self.retained_frame.is_none() {
            let (width, height) = self
                .video_layers
                .last()
                .map_or((self.width, self.height), |(_, v)| v.canvas);
            let mut frame = PendingFrame {
                width,
                height,
                pitch: width * 4,
                ..Default::default()
            };
            Arc::make_mut(&mut frame.pixels).resize(frame.pitch as usize * height as usize, 0);
            self.retained_frame = Some(frame);
        }
        let frame = self.retained_frame.as_mut().unwrap();
        frame.serial = serial;
        frame.published_at = Some(std::time::Instant::now());
        frame.history.clear(); // Video composition and removal always rebuild the base.
        frame.damage = Region::whole((frame.width, frame.height));
        frame.video = self.video_layers.clone();
        // The native display keeps showing the software base beneath the
        // layers; later samples publish over it again.
        #[cfg(not(feature = "gpu"))]
        {
            self.software_source = None;
        }
        self.stats.presentations = serial;
        if let Some((mailbox, wake)) = &mut self.frame_mailbox {
            let overwritten = mailbox.publish(|slot| *slot = frame.clone());
            self.stats.coalesced_frames += u64::from(overwritten);
            if !overwritten {
                wake.signal();
            }
        } else {
            if self
                .pending_frame
                .as_ref()
                .is_some_and(|old| old.serial != self.captured_serial)
            {
                self.stats.coalesced_frames += 1;
            }
            self.pending_frame = Some(frame.clone());
            #[cfg(feature = "gpu")]
            let host_video = self
                .video_layers
                .iter()
                .any(|(_, layer)| layer.frame.picture.is_some());
            #[cfg(not(feature = "gpu"))]
            let host_video = false;
            if !self.deferred_presentation && !host_video {
                self.capture_complete()?;
            }
        }
        if has_frame && let Some(milestones) = &self.milestones {
            milestones.video.get_or_init(|| milestones.elapsed_ms());
        }
        Ok(serial)
    }

    /// Record `planes` over the base, bottom first, with `damage` drawn
    /// inside them, in pixels of a base window of `extent` (WINE-GFX-10).
    /// [`Self::present_planes`] shows what changed.
    pub fn set_planes(
        &mut self,
        planes: Vec<Plane>,
        damage: &[Rect],
        extent: (u32, u32),
        m: &dyn SurfaceMemory,
    ) -> Result<(), String> {
        for plane in &planes {
            plane.validate_guest_extent()?;
        }
        #[cfg(feature = "gpu")]
        self.record_windows(&planes, damage, m)?;
        #[cfg(not(feature = "gpu"))]
        {
            // Without a host compositor, publications compose the planes.
            let _ = m;
            let full = Rect {
                x: 0,
                y: 0,
                w: extent.0,
                h: extent.1,
            };
            let moved = |from: &[Plane], to: &[Plane]| {
                from.iter()
                    .enumerate()
                    .filter(|&(i, plane)| to.get(i) != Some(plane))
                    .map(|(_, plane)| plane.visible(extent))
                    .collect::<Vec<_>>()
            };
            let mut changed = moved(&self.planes, &planes);
            changed.extend(moved(&planes, &self.planes));
            changed.extend(damage.iter().map(|r| r.clipped(full)));
            changed.retain(|r| !r.empty());
            self.plane_damage.extend(changed);
        }
        self.planes = planes;
        self.plane_canvas = extent;
        Ok(())
    }

    /// Read the pixels of planes that are new, moved or inside `damage`;
    /// the others keep their layers.
    #[cfg(feature = "gpu")]
    fn record_windows(
        &mut self,
        planes: &[Plane],
        damage: &[Rect],
        m: &dyn SurfaceMemory,
    ) -> Result<(), String> {
        let drawn = |p: &Plane| {
            damage.iter().any(|r| {
                let (x, y) = (i64::from(r.x), i64::from(r.y));
                x < i64::from(p.x) + i64::from(p.width)
                    && i64::from(p.x) < x + i64::from(r.w)
                    && y < i64::from(p.y) + i64::from(p.height)
                    && i64::from(p.y) < y + i64::from(r.h)
            })
        };
        let mut windows = Vec::with_capacity(planes.len());
        for plane in planes {
            let kept = self
                .windows
                .layers
                .iter()
                .find(|w| w.id == plane.id)
                .filter(|_| match plane.source {
                    PlaneSource::Guest { .. } | PlaneSource::GuestWide { .. } => {
                        self.planes.contains(plane) && !drawn(plane)
                    }
                    PlaneSource::Native { .. } => self.planes.iter().any(|old| {
                        old.id == plane.id
                            && old.source == plane.source
                            && (old.width, old.height) == (plane.width, plane.height)
                    }),
                });
            let layer = match kept {
                Some(window) => crate::frame::WindowLayer {
                    at: (plane.x, plane.y),
                    ..window.clone()
                },
                None => {
                    let pixels = match plane.source.guest_pixels() {
                        Some((pixels, pitch)) => {
                            let row = usize::try_from(
                                u64::from(plane.width)
                                    .checked_mul(4)
                                    .ok_or("plane row overflow")?,
                            )
                            .map_err(|_| "plane row overflow")?;
                            let total = row
                                .checked_mul(plane.height as usize)
                                .ok_or("plane size overflow")?;
                            if total > isize::MAX as usize {
                                return Err("plane size overflow".into());
                            }
                            let mut bytes = Vec::new();
                            bytes
                                .try_reserve_exact(total)
                                .map_err(|_| "plane buffer allocation failed".to_string())?;
                            for y in 0..plane.height {
                                let offset = GuestAddr::from(y)
                                    .checked_mul(GuestAddr::from(pitch))
                                    .ok_or("plane address overflow")?;
                                let at =
                                    pixels.checked_add(offset).ok_or("plane address overflow")?;
                                at.checked_add(row as u64).ok_or("plane address overflow")?;
                                bytes.extend_from_slice(&m.read_wide(at, row)?);
                            }
                            self.stats.copied_bytes += bytes.len() as u64;
                            crate::frame::WindowPixels::Software(bytes.into())
                        }
                        None => {
                            let PlaneSource::Native { surface, .. } = plane.source else {
                                unreachable!();
                            };
                            let image = self.front_image(surface)?;
                            let snapshot =
                                if (image.width(), image.height()) == (plane.width, plane.height) {
                                    image
                                } else {
                                    self.snapshot(&image, plane.width, plane.height)?
                                };
                            crate::frame::WindowPixels::Gpu(snapshot.native_image().unwrap())
                        }
                    };
                    self.windows.version += 1;
                    crate::frame::WindowLayer {
                        id: plane.id,
                        at: (plane.x, plane.y),
                        width: plane.width,
                        height: plane.height,
                        pixels,
                        layered: plane.layered,
                        version: self.windows.version,
                    }
                }
            };
            windows.push(layer);
        }
        let key = |w: &crate::frame::WindowLayer| (w.id, w.at, w.layered, w.version);
        if !windows
            .iter()
            .map(key)
            .eq(self.windows.layers.iter().map(key))
        {
            self.windows.layers = windows.into();
            self.windows.unshown = true;
        }
        Ok(())
    }

    /// The windows positioned in a base of `canvas` pixels, as frames carry
    /// them: a back buffer of another size than its window moves them too.
    #[cfg(feature = "gpu")]
    fn window_layers(&mut self, canvas: (u32, u32)) -> Arc<[crate::frame::WindowLayer]> {
        self.windows.unshown = false;
        let windows = &self.windows.layers;
        let extent = self.plane_canvas;
        if canvas == extent || windows.is_empty() {
            return windows.clone();
        }
        let scale = |at: i32, to: u32, from: u32| {
            (i64::from(at) * i64::from(to) / i64::from(from.max(1))) as i32
        };
        windows
            .iter()
            .map(|w| crate::frame::WindowLayer {
                at: (
                    scale(w.at.0, canvas.0, extent.0),
                    scale(w.at.1, canvas.1, extent.1),
                ),
                ..w.clone()
            })
            .collect()
    }

    /// Present recorded plane changes that no publication carried yet, over
    /// the base that shows (WINE-GFX-10).
    pub fn present_planes(&mut self, context: u32, m: &dyn SurfaceMemory) -> Result<(), String> {
        #[cfg(feature = "gpu")]
        {
            let _ = context;
            // A pending software flush carries them.
            if !self.windows.unshown || self.software_pending.is_some() {
                return Ok(());
            }
            let serial = self
                .stats
                .presentations
                .checked_add(1)
                .ok_or("presentation serial exhausted")?;
            if self.republish(m, serial, false)? {
                self.stats.presentations = serial;
                // A software base publishes again.
                self.stats.published_frames += u64::from(self.native_source.is_none());
            }
            Ok(())
        }
        #[cfg(not(feature = "gpu"))]
        {
            let base = self
                .software_pending
                .as_ref()
                .map(|pending| pending.source)
                .or(self.software_source)
                .filter(|id| self.surfaces.contains_key(id));
            match base {
                Some(base) if !self.plane_damage.is_empty() => {
                    self.present_from(context, base, m, Rect::default())
                }
                _ => {
                    self.plane_damage.clear();
                    Ok(())
                }
            }
        }
    }

    /// Pin pixels and overlay metadata together for an explicit capture.
    pub fn latest_frame(&self) -> Option<&PendingFrame> {
        self.frame_mailbox
            .as_ref()
            .and_then(|(mailbox, _)| mailbox.latest())
            .or(self.pending_frame.as_ref())
    }

    pub fn has_pending_frame(&self) -> bool {
        self.frame_mailbox
            .as_ref()
            .and_then(|(mailbox, _)| mailbox.latest())
            .or(self.pending_frame.as_ref())
            .as_ref()
            .is_some_and(|f| f.serial != self.captured_serial)
    }

    /// Materialize the newest complete frame once, including after the guest stops
    /// producing frames. Raw pixels are owned, so later guest writes or surface
    /// release cannot turn this into a partially drawn frame.
    pub fn capture_latest(&mut self, m: &dyn SurfaceMemory) -> Result<bool, String> {
        self.flush(m, FlushReason::Immediate)?;
        self.capture_complete()
    }
    fn capture_complete(&mut self) -> Result<bool, String> {
        let Some(frame) = self
            .frame_mailbox
            .as_ref()
            .and_then(|(mailbox, _)| mailbox.latest())
            .or(self.pending_frame.as_ref())
            .filter(|f| f.serial != self.captured_serial)
        else {
            return Ok(false);
        };

        let mut snapshot = std::mem::take(&mut self.conversion);
        frame.snapshot(&mut snapshot)?;
        if frame.format != PixelFormat::Bgra32 {
            self.stats.converted_pixels += area(&snapshot.damage);
        }
        let result = self.presenter.present(FrameView {
            width: snapshot.width,
            height: snapshot.height,
            pitch: snapshot.width * 4,
            bgra: &snapshot.bgra,
            serial: frame.serial,
        });
        self.stats.converted_bytes += area(&snapshot.damage) * 4;
        self.conversion = snapshot;
        result?;
        self.captured_serial = frame.serial;
        self.stats.host_captures += 1;
        Ok(true)
    }
    pub fn live_surfaces(&self) -> usize {
        self.surfaces.len()
    }
    pub fn set_frame_mailbox(&mut self, mailbox: FrameProducer, wake: adv_sync::WakeEvent) {
        self.frame_mailbox = Some((mailbox, wake));
        self.deferred_presentation = true;
    }
    /// Move the shell's single producer to the next foreground process. The
    /// receiving process continues the sequence observed by the same consumer.
    /// Without a mailbox, carry the capture policy and sequence instead.
    /// Both stores must be between execution leases during this handoff.
    pub fn transfer_frame_mailbox_to(
        &mut self,
        destination: &mut Self,
        m: &dyn SurfaceMemory,
    ) -> Result<bool, String> {
        if destination.frame_mailbox.is_some() {
            return Err("destination already owns a frame mailbox".into());
        }
        self.flush(m, FlushReason::Immediate)?;
        let endpoint = self.frame_mailbox.take();
        let transferred = endpoint.is_some();
        let serial = self
            .stats
            .presentations
            .max(destination.stats.presentations);
        destination.stats.presentations = serial;
        // A process-local pending frame may carry a smaller sequence. Clear it
        // before adopting the shared output so delayed captures cannot regress.
        destination.pending_frame = None;
        destination.software_source = None;
        destination.damage_history.clear();
        self.software_source = None;
        destination.captured_serial = serial;
        destination.frame_mailbox = endpoint;
        #[cfg(feature = "gpu")]
        {
            self.native_publication = None;
            destination.native_publication = None;
        }
        destination.deferred_presentation = self.deferred_presentation;
        // The former foreground can keep producing its local pending frame.
        self.deferred_presentation = true;
        Ok(transferred)
    }
    /// Mark whether an exclusive front owns the display mode and geometry.
    pub fn set_exclusive_display_mode(&mut self, exclusive: bool) {
        self.exclusive_display_mode = exclusive;
    }
    /// Whether an exclusive front currently owns the display mode.
    pub fn exclusive_display_mode(&self) -> bool {
        self.exclusive_display_mode
    }
    /// Update the default window size for GDI presentation without modifying
    /// an active primary surface or an exclusive display mode.
    pub fn sync_window_size(&mut self, width: u32, height: u32) -> Result<(), String> {
        size(width, height)?;
        if self.primary.is_none() && !self.exclusive_display_mode {
            self.width = width;
            self.height = height;
        }
        Ok(())
    }
    /// Resize the display; an existing primary surface keeps its overlapping pixels.
    pub fn configure_window(
        &mut self,
        width: u32,
        height: u32,
        m: &mut dyn SurfaceMemory,
    ) -> Result<(), String> {
        size(width, height)?;
        if (self.width, self.height) != (width, height) {
            self.flush(m, FlushReason::Immediate)?;
        }
        self.width = width;
        self.height = height;
        let Some(primary) = self.primary else {
            return Ok(());
        };
        let old = self.surfaces[&primary].layout.clone();
        if old.width == width && old.height == height {
            return Ok(());
        }
        if old.locked.is_some() {
            return Err("primary surface is locked during window resize".into());
        }
        let new = self.create(width, height, false, old.format, m)?;
        self.surfaces
            .get_mut(&new)
            .unwrap()
            .palette
            .clone_from(&old.palette);
        let rect = Rect {
            x: 0,
            y: 0,
            w: old.width.min(width),
            h: old.height.min(height),
        };
        #[cfg(feature = "gpu")]
        if self.is_native(primary) {
            let source = self.cpu_access(primary, rect, Access::Read, m)?.clone();
            let source_pixels = self.surfaces[&primary].pixels_addr();
            let dst_rect = BlitRect {
                x: i64::from(rect.x),
                y: i64::from(rect.y),
                w: rect.w,
                h: rect.h,
            };
            self.blit_surface(
                &source,
                source_pixels,
                rect,
                new,
                dst_rect,
                BlitOptions::default(),
                m,
            )?;
        } else {
            self.copy(primary, rect, new, rect, m)?;
        }
        #[cfg(not(feature = "gpu"))]
        self.copy(primary, rect, new, rect, m)?;
        let surface = self.surfaces.remove(&new).unwrap();
        let replaced = self.surfaces.insert(primary, surface).unwrap();
        self.invalidate_surface_presentation(primary);
        let old_bytes = u64::from(replaced.pitch) * u64::from(replaced.height);
        let old_pixels = replaced.pixels_addr();
        if replaced.arena_owned
            && replaced.residency.has_cpu()
            && self.arena.contains(old_pixels, old_bytes)
        {
            self.arena.release(old_pixels, old_bytes);
        }
        Ok(())
    }
    /// Point surface `id` at existing writable 32-bit guest pixels with a new layout,
    /// returning its store-owned storage. The caller keeps that memory alive
    /// until it deletes or rebinds the surface again.
    pub fn rebind(
        &mut self,
        id: u32,
        pixels: u32,
        (width, height, pitch): (u32, u32, u32),
        format: PixelFormat,
        m: &mut dyn SurfaceMemory,
    ) -> Result<(), String> {
        let bytes = pitch.checked_mul(height).ok_or("surface overflow")?;
        let base = address_from_u32(pixels);
        range32(base, u64::from(bytes))?;
        self.rebind_wide(id, base, (width, height, pitch), format, m)
    }
    /// Point surface `id` at existing writable architecture-width guest pixels with a new layout,
    /// returning its store-owned storage.
    pub fn rebind_wide(
        &mut self,
        id: u32,
        pixels: GuestAddr,
        (width, height, pitch): (u32, u32, u32),
        format: PixelFormat,
        m: &mut dyn SurfaceMemory,
    ) -> Result<(), String> {
        size(width, height)?;
        let bytes = pitch.checked_mul(height).ok_or("surface overflow")?;
        let end = pixels
            .checked_add(u64::from(bytes))
            .ok_or("surface overflow")?;
        if pixels == 0
            || pitch < format.row_bytes(width)
            || self
                .arena
                .regions
                .iter()
                .any(|&(base, len)| pixels < base + len && base < end)
        {
            return Err("invalid external surface storage".into());
        }
        m.writable_wide(pixels, bytes as usize)?;
        let s = self.surfaces.get_mut(&id).ok_or("unknown surface")?;
        if s.locked.is_some() {
            return Err("surface is locked".into());
        }
        let old = (
            s.pixels_addr(),
            u64::from(s.pitch) * u64::from(s.height),
            s.arena_owned && s.residency.has_cpu(),
        );
        (s.width, s.height, s.pitch, s.format) = (width, height, pitch, format);
        s.set_pixels(pixels, u64::from(bytes), false);
        s.version += 1;
        s.residency = residency::Residency::cpu();
        self.invalidate_surface_presentation(id);
        if old.2 && self.arena.contains(old.0, old.1) {
            self.arena.release(old.0, old.1);
        }
        Ok(())
    }
    /// Register existing writable guest pixels without copying or clearing them.
    /// The caller keeps that memory alive until it deletes the surface. Imported
    /// memory must lie outside the arena, so deletion never transfers it there.
    pub fn import_guest(
        &mut self,
        surface: Surface,
        m: &mut dyn SurfaceMemory,
    ) -> Result<u32, String> {
        let pixels = surface.pixels;
        self.import_guest_wide(pixels, surface, m)
    }
    /// Register existing writable architecture-width guest pixels without copying or clearing them.
    pub fn import_guest_wide(
        &mut self,
        pixels: GuestAddr,
        surface: Surface,
        m: &mut dyn SurfaceMemory,
    ) -> Result<u32, String> {
        size(surface.width, surface.height)?;
        let row = surface.format.row_bytes(surface.width);
        let bytes = surface
            .pitch
            .checked_mul(surface.height)
            .ok_or("surface overflow")?;
        let end = pixels
            .checked_add(u64::from(bytes))
            .ok_or("surface overflow")?;
        if pixels == 0
            || surface.pitch < row
            || self
                .arena
                .regions
                .iter()
                .any(|&(base, len)| pixels < base + len && base < end)
        {
            return Err("invalid external surface storage".into());
        }
        m.writable_wide(pixels, bytes as usize)?;
        let id = self.new_id();
        self.surfaces
            .insert(id, Entry::software(pixels, surface, false));
        Ok(id)
    }
    /// A zeroed surface; returns its id.
    pub fn create(
        &mut self,
        w: u32,
        h: u32,
        bottom_up: bool,
        format: PixelFormat,
        m: &mut dyn SurfaceMemory,
    ) -> Result<u32, String> {
        size(w, h)?;
        let pitch = (format.row_bytes(w) + 3) & !3;
        let bytes = pitch.checked_mul(h).ok_or("surface overflow")?;
        let p = self.arena.alloc(bytes, m)?;
        // Reused storage must not expose pixels from a previously deleted object.
        let zero = [0u8; 4096];
        let mut offset = 0;
        while offset < bytes {
            let n = (bytes - offset).min(4096);
            if let Err(error) = m.write_wide(p + GuestAddr::from(offset), &zero[..n as usize]) {
                self.arena.release(p, u64::from(bytes));
                return Err(error);
            }
            offset += n;
        }
        let id = self.new_id();
        self.surfaces.insert(
            id,
            Entry::software(
                p,
                Surface {
                    pixels: 0,
                    width: w,
                    height: h,
                    pitch,
                    bottom_up,
                    locked: None,
                    version: 0,
                    format,
                    palette: format.indexed().then(|| Arc::new(BLACK_PALETTE)),
                },
                true,
            ),
        );
        Ok(id)
    }
    /// The primary (display) surface, created on first use in the display size and format.
    pub fn primary(&mut self, m: &mut dyn SurfaceMemory) -> Result<u32, String> {
        if let Some(id) = self.primary {
            return Ok(id);
        }
        let id = self.create(self.width, self.height, false, self.display_format, m)?;
        self.primary = Some(id);
        Ok(id)
    }
    /// Hand surface `id` to the frame mailbox, the pending frame or the presenter.
    pub fn present(&mut self, id: u32, m: &dyn SurfaceMemory, damage: Rect) -> Result<(), String> {
        self.present_from(0, id, m, damage)
    }
    pub fn present_from(
        &mut self,
        context: u32,
        id: u32,
        m: &dyn SurfaceMemory,
        damage: Rect,
    ) -> Result<(), String> {
        #[cfg(feature = "gpu")]
        if self.is_native(id) {
            return Err("native surface requires GPU presentation".into());
        }
        let full = self.surfaces[&id].rect();
        let damage = damage.clipped(full);
        if damage.empty() && self.plane_damage.is_empty() {
            self.stats.empty_damage += 1;
        } else if self.frame_mailbox.is_some() {
            if self
                .software_pending
                .as_ref()
                .is_some_and(|p| p.source != id)
            {
                self.flush(m, FlushReason::Immediate)?;
            }
            let pending = self.software_pending.get_or_insert_with(|| {
                self.flush_pending.store(true, Ordering::Relaxed);
                SoftwareFrame {
                    source: id,
                    writer: context,
                    started: std::time::Instant::now(),
                    damage: Region::empty((full.w, full.h)),
                }
            });
            pending.writer = context;
            if !damage.empty() {
                pending.damage.add(damage.into());
            }
        } else {
            return self.publish_software(id, m, region((full.w, full.h), damage));
        }
        if self.software_expired() {
            self.flush(m, FlushReason::Timeout)?;
        }
        Ok(())
    }
    /// Shared with message services that must leave a writer's flush to its owner.
    pub fn flush_pending(&self) -> Arc<AtomicBool> {
        self.flush_pending.clone()
    }
    fn take_software_frame(&mut self) -> Option<SoftwareFrame> {
        let frame = self.software_pending.take()?;
        self.flush_pending.store(false, Ordering::Relaxed);
        Some(frame)
    }
    fn software_expired(&self) -> bool {
        self.software_pending
            .as_ref()
            .is_some_and(|p| p.started.elapsed() >= std::time::Duration::from_millis(50))
    }
    /// Only the drawing context ends a frame; other waits can enforce the age bound.
    pub fn flush_context(
        &mut self,
        context: u32,
        m: &dyn SurfaceMemory,
        reason: FlushReason,
    ) -> Result<bool, String> {
        if self
            .software_pending
            .as_ref()
            .is_some_and(|p| p.writer == context)
        {
            self.flush(m, reason)
        } else if matches!(reason, FlushReason::Wait) && self.software_expired() {
            self.flush(m, FlushReason::Timeout)
        } else {
            Ok(false)
        }
    }
    pub fn flush(&mut self, m: &dyn SurfaceMemory, reason: FlushReason) -> Result<bool, String> {
        let Some(pending) = self.take_software_frame() else {
            return Ok(false);
        };
        let before = self.stats.published_frames;
        self.publish_software(pending.source, m, pending.damage)?;
        self.stats.software_flushes[reason as usize] += 1;
        Ok(self.stats.published_frames != before)
    }
    #[cfg(not(feature = "gpu"))]
    fn publish_software(
        &mut self,
        id: u32,
        m: &dyn SurfaceMemory,
        damage: Region,
    ) -> Result<(), String> {
        let s = &self.surfaces[&id];
        let latest = self.retained_frame.as_ref();
        let reset = self.software_source != Some(id)
            || latest.is_none_or(|f| {
                f.extent() != (s.width, s.height)
                    || f.pitch != s.pitch
                    || f.format != s.format
                    || f.bottom_up != s.bottom_up
                    || f.palette != s.palette
                    || !Arc::ptr_eq(&f.video, &self.video_layers)
            });
        let damage = if reset {
            Region::whole((s.width, s.height))
        } else {
            damage
        };
        if reset {
            self.damage_history.clear();
        }
        let frame_pixels = u64::from(s.width) * u64::from(s.height);
        let mut damage = match latest {
            Some(previous) if !reset => refine_damage(
                s,
                s.pixels_addr(),
                m,
                &previous.pixels,
                previous.pitch,
                &damage,
            )?,
            _ => damage,
        };
        for r in self.plane_damage.drain(..) {
            damage.add(r.into());
        }
        if damage.is_empty() {
            self.stats.empty_damage += 1;
            return Ok(());
        }
        self.stats.presentations += 1;
        self.stats
            .software_started
            .get_or_insert_with(std::time::Instant::now);
        self.software_source = Some(id);
        self.stats.damaged_pixels += area(&damage);
        self.stats.frame_pixels += frame_pixels;
        self.damage_history
            .push((self.stats.presentations, damage.clone()));
        // Retire our latest reference before recycling the writer's private slot.
        self.retained_frame = None;
        if let Some((mailbox, wake)) = &mut self.frame_mailbox {
            let overwritten = mailbox.try_publish(|frame| {
                self.stats.copied_bytes += frame.store(
                    s,
                    s.pixels_addr(),
                    m,
                    self.stats.presentations,
                    &self.damage_history,
                    &damage,
                    &self.planes,
                )?;
                frame.video = self.video_layers.clone();
                self.retained_frame = Some(frame.clone());
                Ok::<(), String>(())
            })?;
            self.stats.published_frames += 1;
            self.stats.coalesced_frames += u64::from(overwritten);
            if !overwritten {
                wake.signal();
            }
            return Ok(());
        }
        {
            if self
                .pending_frame
                .as_ref()
                .is_some_and(|f| f.serial != self.captured_serial)
            {
                self.stats.coalesced_frames += 1;
            }
            let frame = self.pending_frame.get_or_insert_with(PendingFrame::default);
            // Retiring this reference before writing keeps the pending slot's
            // raw buffer reusable when no consumer still owns the previous base.
            self.retained_frame = None;
            self.stats.copied_bytes += frame.store(
                s,
                s.pixels_addr(),
                m,
                self.stats.presentations,
                &self.damage_history,
                &damage,
                &self.planes,
            )?;
            frame.video = self.video_layers.clone();
            self.retained_frame = Some(frame.clone());
        }
        self.stats.published_frames += 1;
        if !self.deferred_presentation {
            self.capture_complete()?;
        }
        Ok(())
    }

    #[cfg(feature = "gpu")]
    fn publish_software(
        &mut self,
        id: u32,
        m: &dyn SurfaceMemory,
        damage: Region,
    ) -> Result<(), String> {
        let s = &self.surfaces[&id];
        let s_pixels = s.pixels_addr();
        let layout_changed = self
            .software_slots
            .get(&id)
            .is_none_or(|slots| !slots.matches(s, s_pixels));
        if layout_changed {
            self.software_slots
                .insert(id, self.gpu.software_slots(s, s_pixels)?);
        }
        let slots = &self.software_slots[&id];
        let previous = slots.previous();
        let whole = layout_changed
            || previous.is_none()
            || self.software_source != Some(id)
            || !slots.palette_matches(s)
            || self
                .software_video
                .as_ref()
                .is_none_or(|video| !video_layout_matches(video, &self.video_layers));
        let damage = if whole {
            Region::whole((s.width, s.height))
        } else {
            refine_damage(
                s,
                s_pixels,
                m,
                previous.expect("published software slot"),
                s.pitch,
                &damage,
            )?
        };
        if damage.is_empty() && !self.windows.unshown {
            self.stats.empty_damage += 1;
            return Ok(());
        }
        let serial = self.stats.presentations + 1;
        let extent = (s.width, s.height);
        let video = self.native_video(extent);
        let windows = self.window_layers(extent);
        let s = &self.surfaces[&id];
        let damaged = area(&damage);
        self.stats.copied_bytes += self.gpu.publish_software(
            self.software_slots.get_mut(&id).unwrap(),
            s,
            s.pixels_addr(),
            m,
            damage,
            whole,
            serial,
            video,
            windows,
        )?;
        self.software_video = Some(self.video_layers.clone());
        self.software_source = Some(id);
        self.native_source = None;
        self.video_base = None;
        self.stats.presentations = serial;
        self.stats.published_frames += 1;
        self.stats.damaged_pixels += damaged;
        self.stats.frame_pixels += u64::from(s.width) * u64::from(s.height);
        self.stats
            .software_started
            .get_or_insert_with(std::time::Instant::now);
        Ok(())
    }

    /// A GPU-backed entry in the same surface-id space. Its pixels are not mapped
    /// in guest memory until the API frontend explicitly requests a lock/readback.
    #[cfg(feature = "gpu")]
    pub fn create_native(
        &mut self,
        gpu: &crate::gpu::Gpu,
        width: u32,
        height: u32,
        depth: bool,
    ) -> Result<u32, String> {
        size(width, height)?;

        let target = gpu
            .presentation_target(width, height, depth)
            .map_err(|error| error.to_string())?;
        self.insert_native(target)
    }

    /// Adopt an already created device target into the one shared id space.
    #[cfg(feature = "gpu")]
    pub fn insert_native(&mut self, target: crate::gpu::Target) -> Result<u32, String> {
        let width = target.image.width();
        let height = target.image.height();
        size(width, height)?;
        let id = self.new_id();
        self.surfaces.insert(
            id,
            Entry::native(
                Surface {
                    pixels: 0,
                    width,
                    height,
                    pitch: width * 4,
                    bottom_up: false,
                    locked: None,
                    version: 0,
                    format: PixelFormat::Bgra32,
                    palette: None,
                },
                target,
            ),
        );
        Ok(id)
    }

    #[cfg(feature = "gpu")]
    pub fn native_target(&self, id: u32) -> Option<crate::gpu::Target> {
        self.surfaces.get(&id)?.target()
    }

    /// Reset/replace storage while preserving the logical surface id. All old
    /// frames retain their own images; their pixels cannot observe the new target.
    #[cfg(feature = "gpu")]
    pub fn replace_native(
        &mut self,
        id: u32,
        target: crate::gpu::Target,
    ) -> Result<crate::gpu::Target, String> {
        let old = self.native_target(id).ok_or("unknown native surface")?;
        let surface = self.surfaces.get_mut(&id).unwrap();
        if surface.locked.is_some() {
            return Err("native surface is locked during replacement".into());
        }
        let byte_len = u64::from(surface.pitch) * u64::from(surface.height);
        let pixels = surface.pixels_addr();
        if surface.arena_owned
            && surface.residency.has_cpu()
            && self.arena.contains(pixels, byte_len)
        {
            self.arena.release(pixels, byte_len);
        }
        surface.clear_pixels();
        surface.width = target.image.width();
        surface.height = target.image.height();
        surface.pitch = surface.width * 4;
        surface.version = surface.version.wrapping_add(1);

        surface.replace_target(target);
        self.invalidate_surface_presentation(id);
        Ok(old)
    }

    /// Whether `id` has submitted a native frame since its last replacement.
    pub fn has_native_front(&self, id: u32) -> bool {
        #[cfg(feature = "gpu")]
        {
            self.windows.fronts.contains_key(&id)
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = id;
            false
        }
    }

    #[cfg(feature = "gpu")]
    fn snapshot(
        &mut self,
        source: &crate::gpu::Image,
        w: u32,
        h: u32,
    ) -> Result<crate::gpu::Image, String> {
        let target = self.gpu.target(w, h, false).map_err(|e| e.to_string())?;
        self.gpu
            .blit(
                source,
                Rect {
                    x: 0,
                    y: 0,
                    w: source.width(),
                    h: source.height(),
                },
                &target.image,
                Rect { x: 0, y: 0, w, h },
                crate::gpu::Filter::Linear,
            )
            .map_err(|e| e.to_string())?;
        Ok(target.image)
    }

    /// Freeze a non-base Present before the guest writes its next frame, even
    /// if the window is temporarily hidden or covered.
    #[cfg(feature = "gpu")]
    pub fn snapshot_plane(&mut self, id: u32) -> Result<(), String> {
        let source = self
            .native_target(id)
            .ok_or("unknown native surface")?
            .image;
        let image = self.snapshot(&source, source.width(), source.height())?;
        self.windows.fronts.insert(id, image);
        Ok(())
    }

    #[cfg(feature = "gpu")]
    /// Freeze the last submission before another Present can recycle its image.
    pub fn front_image(&mut self, id: u32) -> Result<crate::gpu::Image, String> {
        let front = self
            .windows
            .fronts
            .get_mut(&id)
            .ok_or("surface has no submitted front")?;
        self.gpu.snapshot_front(front).map_err(|e| e.to_string())?;
        Ok(front.clone())
    }

    /// Restore the last submitted content of a window promoted to base.
    pub fn present_native_stored(&mut self, id: u32) -> Result<(), String> {
        #[cfg(feature = "gpu")]
        {
            let image = self.front_image(id)?;
            self.publish_native(id, &image, None, None)
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = id;
            Err("native surface requires GPU presentation".into())
        }
    }

    /// Damage is relative to the preceding publication of this surface.
    #[cfg(feature = "gpu")]
    pub fn present_native(
        &mut self,
        id: u32,
        damage: Option<Region>,
        gpu: &mut crate::gpu::Gpu,
    ) -> Result<(), String> {
        let image = self
            .native_target(id)
            .ok_or("unknown native surface")?
            .image;
        self.publish_native(id, &image, damage, Some(gpu))?;
        self.windows.fronts.insert(id, image);
        Ok(())
    }

    #[cfg(feature = "gpu")]
    fn publish_native(
        &mut self,
        id: u32,
        image: &crate::gpu::Image,
        damage: Option<Region>,
        gpu: Option<&mut crate::gpu::Gpu>,
    ) -> Result<(), String> {
        let extent = (image.width(), image.height());
        let serial = self
            .stats
            .presentations
            .checked_add(1)
            .ok_or("presentation serial exhausted")?;
        let damage = damage
            .filter(|_| {
                self.native_source == Some(id) && self.native_publication == self.gpu.publication()
            })
            .unwrap_or_else(|| Region::whole(extent));
        let video = self.native_video(extent);
        let windows = self.window_layers(extent);
        gpu.unwrap_or(&mut self.gpu)
            .present(image, damage, serial, video, windows)
            .map_err(|error| error.to_string())?;
        // A later native Present supersedes software work still waiting to publish.
        self.take_software_frame();
        self.software_source = None;
        self.native_source = Some(id);
        self.native_publication = self.gpu.publication();
        self.video_base = None;
        self.stats.presentations = serial;
        Ok(())
    }

    #[cfg(feature = "gpu")]
    fn native_video(&mut self, extent: (u32, u32)) -> Arc<[crate::frame::VideoPlane]> {
        let (layers, at, planes) = &mut self.native_video;
        if !Arc::ptr_eq(layers, &self.video_layers) || *at != extent {
            *planes = video_planes(&self.video_layers, extent);
            *layers = self.video_layers.clone();
            *at = extent;
        }
        planes.clone()
    }

    /// Show changed video layers over the unchanged base. A layer that
    /// moved, appeared or went away redraws the base beneath it.
    #[cfg(feature = "gpu")]
    fn present_video(
        &mut self,
        m: &dyn SurfaceMemory,
        serial: u64,
        video_canvas: (u32, u32),
    ) -> Result<(), String> {
        let extent = if let Some(extent) = self.base_extent() {
            self.video_base = None;
            extent
        } else {
            video_canvas
        };
        let before = self.native_video.2.clone();
        let video = self.native_video(extent);
        let whole = before.len() != video.len()
            || before
                .iter()
                .zip(video.iter())
                .any(|(a, b)| a.id != b.id || a.geometry != b.geometry);
        if self.republish(m, serial, whole)? {
            return Ok(());
        }
        let new_base = self
            .video_base
            .as_ref()
            .is_none_or(|base| (base.image.width(), base.image.height()) != extent);
        if new_base {
            let base = self
                .gpu
                .target(extent.0, extent.1, false)
                .map_err(|e| e.to_string())?;
            self.gpu
                .clear(&base, Some([0.0, 0.0, 0.0, 1.0]), None)
                .map_err(|e| e.to_string())?;
            self.video_base = Some(base);
        }
        let windows = self.window_layers(extent);
        let damage = if whole || new_base {
            Region::whole(extent)
        } else {
            Region::empty(extent)
        };
        self.gpu
            .present(
                &self.video_base.as_ref().unwrap().image,
                damage,
                serial,
                video,
                windows,
            )
            .map_err(|e| e.to_string())?;
        if self.video_layers.is_empty() {
            self.video_base = None;
        }
        Ok(())
    }

    #[cfg(feature = "gpu")]
    fn base_extent(&self) -> Option<(u32, u32)> {
        if let Some(id) = self.native_source {
            let image = self.surfaces.get(&id)?.residency.gpu.as_ref()?;
            Some((image.width(), image.height()))
        } else {
            let s = self.surfaces.get(&self.software_source?)?;
            Some((s.width, s.height))
        }
    }

    /// Present the base that shows again with the current layers over it,
    /// all of it changed when `whole`. Returns whether a base shows.
    #[cfg(feature = "gpu")]
    fn republish(
        &mut self,
        m: &dyn SurfaceMemory,
        serial: u64,
        whole: bool,
    ) -> Result<bool, String> {
        let Some(extent) = self.base_extent() else {
            return Ok(false);
        };
        let whole = whole
            || (self.native_source.is_some() && self.native_publication != self.gpu.publication());
        let damage = if whole {
            Region::whole(extent)
        } else {
            Region::empty(extent)
        };
        let video = self.native_video(extent);
        let windows = self.window_layers(extent);
        if let Some(id) = self.native_source {
            let front = self.front_image(id)?;
            self.gpu
                .present(&front, damage, serial, video, windows)
                .map_err(|error| error.to_string())?;
            self.native_publication = self.gpu.publication();
        } else if let Some(id) = self.software_source {
            let s = &self.surfaces[&id];
            let s_pixels = s.pixels_addr();
            let layout_changed = self
                .software_slots
                .get(&id)
                .is_none_or(|slots| !slots.matches(s, s_pixels));
            if layout_changed {
                self.software_slots
                    .insert(id, self.gpu.software_slots(s, s_pixels)?);
            }
            let damage = if layout_changed {
                Region::whole(extent)
            } else {
                damage
            };
            self.stats.copied_bytes += self.gpu.publish_software(
                self.software_slots.get_mut(&id).unwrap(),
                s,
                s_pixels,
                m,
                damage,
                whole || layout_changed,
                serial,
                video,
                windows,
            )?;
            self.software_video = Some(self.video_layers.clone());
        }
        Ok(true)
    }

    /// Request an explicit diagnostic transfer of a native surface.
    #[cfg(feature = "gpu")]
    pub fn readback_native(
        &self,
        id: u32,
        gpu: &mut crate::gpu::Gpu,
    ) -> Result<crate::gpu::Readback, String> {
        let target = self.native_target(id).ok_or("unknown native surface")?;
        gpu.readback(&target.image, None)
            .map_err(|error| error.to_string())
    }

    /// A frame is a baseline for eliminating Present only on shared output
    /// and after it has carried the latest window layers.
    #[cfg(feature = "gpu")]
    pub fn output_serial(&self) -> Option<u64> {
        let shared = match self.gpu.publication() {
            Some(current) => {
                self.native_source.is_some() && self.native_publication == Some(current)
            }
            None => !self.deferred_presentation || self.frame_mailbox.is_some(),
        };
        (!self.windows.unshown && shared).then_some(self.stats.presentations)
    }

    /// Advance guest presentation accounting while retaining the visible frame.
    #[cfg(feature = "gpu")]
    pub fn repeat_native_frame(&mut self, id: u32) -> Result<u64, crate::gpu::Error> {
        if !self.is_native(id) {
            return Err(crate::gpu::Error::Invalid(
                "unknown repeated surface".into(),
            ));
        }
        let serial =
            self.stats.presentations.checked_add(1).ok_or_else(|| {
                crate::gpu::Error::Invalid("presentation serial exhausted".into())
            })?;
        // Only a repeated base supersedes pending software work for the base.
        if self.native_source == Some(id) {
            self.take_software_frame();
        }
        self.stats.presentations = serial;
        Ok(serial)
    }

    /// Draw a counted text run through the cached backend. Scratch storage is
    /// bounded and reused; no surface payload or guest object is created.
    pub fn draw_text(
        &mut self,
        id: u32,
        memory: &mut dyn SurfaceMemory,
        text: &mut crate::text::Text,
        font: &crate::text::FontRequest,
        paint: crate::text::Paint<'_>,
    ) -> Result<bool, String> {
        use crate::text::{Horizontal, Pixels, Vertical};
        #[cfg(feature = "gpu")]
        if self.is_native(id) {
            return Err("native text target requires an explicit GPU text command".into());
        }
        let (surface, surface_pixels) = {
            let entry = self.surfaces.get(&id).ok_or("unknown text surface")?;
            (entry.layout.clone(), entry.pixels_addr())
        };
        if surface.locked.is_some() {
            return Err("text surface is locked".into());
        }
        if font.baseline_angle != 0 || font.glyph_angle != 0 || font.face.starts_with('@') {
            return Err("rotated or vertical text is not supported".into());
        }
        let size = text.extent(font, paint.input).map_err(|e| e.to_string())?;
        let metrics = text.metrics(font).map_err(|e| e.to_string())?;
        let x = i64::from(paint.origin.x)
            - match paint.horizontal {
                Horizontal::Left => 0,
                Horizontal::Center => i64::from(size.width) / 2,
                Horizontal::Right => i64::from(size.width),
            };
        let y = i64::from(paint.origin.y)
            - match paint.vertical {
                Vertical::Top => 0,
                Vertical::Baseline => i64::from(metrics.ascent),
                Vertical::Bottom => i64::from(metrics.height),
            };
        // Conservative ink bounds include italics, underline and fallback glyphs.
        let mx = i64::from(metrics.maximum_width).abs().max(1) * 2;
        let my = i64::from(metrics.height).abs().max(1) * 2;
        let (mut left, mut top, mut right, mut bottom) = (
            x - mx,
            y - my,
            x + i64::from(size.width) + mx,
            y + i64::from(size.height) + my,
        );
        if let Some(rect) = paint.fill {
            left = left.min(i64::from(rect.left));
            top = top.min(i64::from(rect.top));
            right = right.max(i64::from(rect.right));
            bottom = bottom.max(i64::from(rect.bottom));
        }
        if let Some(rect) = paint.clip {
            left = left.max(i64::from(rect.left));
            top = top.max(i64::from(rect.top));
            right = right.min(i64::from(rect.right));
            bottom = bottom.min(i64::from(rect.bottom));
        }
        left = left.max(0);
        top = top.max(0);
        right = right.min(i64::from(surface.width));
        bottom = bottom.min(i64::from(surface.height));
        if left >= right || top >= bottom {
            return Ok(false);
        }
        let bounds = Rect {
            x: left as u32,
            y: top as u32,
            w: (right - left) as u32,
            h: (bottom - top) as u32,
        };
        if surface.format == PixelFormat::Indexed1 {
            return self.draw_monochrome_text(
                id,
                &surface,
                surface_pixels,
                bounds,
                memory,
                text,
                font,
                paint,
            );
        }
        let row = usize::try_from(bounds.w).unwrap() * surface.format.bytes() as usize;
        let indexed = surface.format.indexed();
        let paint_format = if indexed {
            PixelFormat::Bgra32
        } else {
            surface.format
        };
        let paint_row = bounds.w as usize * paint_format.bytes() as usize;
        let pitch = (paint_row + 3) & !3;
        let paint_len = pitch
            .checked_mul(bounds.h as usize)
            .ok_or("text patch exceeds allocation limit")?;
        let original_len = if indexed { row * bounds.h as usize } else { 0 };
        let len = paint_len
            .checked_add(original_len)
            .filter(|&n| n <= 32 * 1024 * 1024)
            .ok_or("text patch exceeds allocation limit")?;
        if len > self.text_patch.capacity() {
            self.text_patch.reserve_exact(len - self.text_patch.len());
            self.stats.text_scratch_growths += 1;
        }
        if len > self.text_patch.len() {
            self.text_patch.resize(len, 0);
        }
        let (bytes, original_indices) = self.text_patch[..len].split_at_mut(paint_len);
        for y in 0..bounds.h {
            let addr = surface.row_at(surface_pixels, bounds.x, bounds.y + y);
            memory.writable_wide(addr, surface.span(bounds.x, bounds.w) as usize)?;
            let source =
                surface.read_pixels_at(surface_pixels, memory, bounds.x, bounds.y + y, bounds.w)?;
            let destination = &mut bytes[y as usize * pitch..y as usize * pitch + paint_row];
            if indexed {
                original_indices[y as usize * row..y as usize * row + row].copy_from_slice(&source);
                for (pixel, index) in destination
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(source.iter())
                {
                    *pixel = surface.decode_pixel(&[*index]);
                }
            } else {
                destination.copy_from_slice(&source);
            }
        }
        text.paint(
            font,
            paint,
            Pixels {
                bounds,
                pitch: pitch as u32,
                format: paint_format,
                bytes,
            },
        )
        .map_err(|e| e.to_string())?;
        if indexed {
            // Quantize the same antialiased RGB output through this surface's
            // own table. Retain untouched indices even when multiple entries
            // have equal RGB values. Compact in place, with no per-pixel allocation.
            for y in 0..bounds.h as usize {
                let painted = &mut bytes[y * pitch..y * pitch + paint_row];
                for (x, &original) in original_indices[y * row..y * row + row].iter().enumerate() {
                    let pixel: [u8; 4] = painted[x * 4..x * 4 + 4].try_into().unwrap();
                    painted[x] = if pixel[..3] == surface.decode_pixel(&[original])[..3] {
                        original
                    } else {
                        surface.encode_pixel(pixel)[0]
                    };
                }
            }
        }
        let changed = (0..bounds.h).try_fold(false, |changed, y| {
            let original =
                surface.read_pixels_at(surface_pixels, memory, bounds.x, bounds.y + y, bounds.w)?;
            Ok::<bool, String>(
                changed
                    || original.as_ref() != &bytes[y as usize * pitch..y as usize * pitch + row],
            )
        })?;
        if changed {
            for y in 0..bounds.h {
                surface.write_pixels_at(
                    surface_pixels,
                    memory,
                    bounds.x,
                    bounds.y + y,
                    &bytes[y as usize * pitch..y as usize * pitch + row],
                )?;
            }
            self.surfaces.get_mut(&id).unwrap().version += 1;
        }
        Ok(changed)
    }
    /// Fill a rectangle with a packed pixel in the destination's own format.
    pub fn fill_raw(
        &mut self,
        dst: u32,
        rect: Rect,
        value: u32,
        m: &mut dyn SurfaceMemory,
    ) -> Result<(), String> {
        #[cfg(feature = "gpu")]
        if self.is_native(dst) {
            return Err("native fill requires a GPU drawing command".into());
        }
        self.fill_cpu(dst, rect, value, m)
    }

    fn fill_cpu(
        &mut self,
        dst: u32,
        rect: Rect,
        value: u32,
        m: &mut dyn SurfaceMemory,
    ) -> Result<(), String> {
        let (d, d_pixels) = {
            let entry = self
                .surfaces
                .get(&dst)
                .ok_or("unknown destination surface")?;
            (entry.layout.clone(), entry.pixels_addr())
        };
        if rect.x.checked_add(rect.w).is_none_or(|x| x > d.width)
            || rect.y.checked_add(rect.h).is_none_or(|y| y > d.height)
        {
            return Err("destination rectangle outside surface".into());
        }
        if rect.w == 0 || rect.h == 0 {
            return Ok(());
        }
        if d.format.packed() {
            for y in rect.y..rect.y + rect.h {
                m.writable_wide(
                    d.row_at(d_pixels, rect.x, y),
                    d.span(rect.x, rect.w) as usize,
                )?;
                m.read_wide(
                    d.row_at(d_pixels, rect.x, y),
                    d.span(rect.x, rect.w) as usize,
                )?;
            }
            let indices = vec![value as u8; rect.w as usize];
            for y in rect.y..rect.y + rect.h {
                d.write_pixels_at(d_pixels, m, rect.x, y, &indices)?;
            }
            self.surfaces.get_mut(&dst).unwrap().version += 1;
            return Ok(());
        }
        let bytes = d.format.bytes() as usize;
        let color = value.to_le_bytes();
        self.blit_row.resize(rect.w as usize * bytes, 0);
        for pixel in self.blit_row.chunks_exact_mut(bytes) {
            pixel.copy_from_slice(&color[..bytes]);
        }
        for y in rect.y..rect.y + rect.h {
            m.write_wide(d.row_at(d_pixels, rect.x, y), &self.blit_row)?;
        }
        self.surfaces.get_mut(&dst).unwrap().version += 1;
        Ok(())
    }

    /// Copy or scale a rectangle, converting when the formats differ.
    pub fn copy(
        &mut self,
        src: u32,
        sr: Rect,
        dst: u32,
        dr: Rect,
        m: &mut dyn SurfaceMemory,
    ) -> Result<Rect, String> {
        self.blit(
            src,
            sr,
            dst,
            BlitRect {
                x: i64::from(dr.x),
                y: i64::from(dr.y),
                w: dr.w,
                h: dr.h,
            },
            BlitOptions::default(),
            m,
        )
    }

    /// Scale from an in-bounds source rectangle into a destination rectangle that
    /// may extend beyond the surface. Clipping does not change the scale or phase.
    pub fn blit(
        &mut self,
        src: u32,
        sr: Rect,
        dst: u32,
        dr: BlitRect,
        options: BlitOptions,
        m: &mut dyn SurfaceMemory,
    ) -> Result<Rect, String> {
        #[cfg(feature = "gpu")]
        if self.is_native(src) || self.is_native(dst) {
            return Err("native blit requires GPU copy or explicit asynchronous readback".into());
        }
        let (s, s_pixels) = {
            let entry = self.surfaces.get(&src).ok_or("unknown source surface")?;
            (entry.layout.clone(), entry.pixels_addr())
        };
        self.blit_surface(&s, s_pixels, sr, dst, dr, options, m)
    }

    /// Borrow external 32-bit pixels for this operation only. No id, storage or guest
    /// allocation is adopted. Palette and row order use the same blit kernel.
    pub fn blit_from(
        &mut self,
        source: &Surface,
        sr: Rect,
        dst: u32,
        dr: BlitRect,
        options: BlitOptions,
        m: &mut dyn SurfaceMemory,
    ) -> Result<Rect, String> {
        if source.width == 0 || source.height == 0 {
            return Err("empty external surface".into());
        }
        size(source.width, source.height)?;
        let row_bytes = source.format.row_bytes(source.width);
        let extent = u64::from(source.height - 1)
            .checked_mul(u64::from(source.pitch))
            .and_then(|offset| offset.checked_add(u64::from(row_bytes)))
            .ok_or("invalid external surface layout")?;
        range32(source.pixels, extent)?;
        self.blit_from_wide(source.pixels, source, sr, dst, dr, options, m)
    }

    /// Borrow external architecture-width pixels for this operation only.
    #[allow(clippy::too_many_arguments)]
    pub fn blit_from_wide(
        &mut self,
        source_pixels: GuestAddr,
        source: &Surface,
        sr: Rect,
        dst: u32,
        dr: BlitRect,
        options: BlitOptions,
        m: &mut dyn SurfaceMemory,
    ) -> Result<Rect, String> {
        if source.width == 0 || source.height == 0 {
            return Err("empty external surface".into());
        }
        size(source.width, source.height)?;
        let row_bytes = source.format.row_bytes(source.width);
        if source.pitch < row_bytes
            || source_pixels == 0
            || (source.format.indexed() && source.palette.is_none())
            || u64::from(source.height - 1)
                .checked_mul(u64::from(source.pitch))
                .and_then(|offset| offset.checked_add(u64::from(row_bytes)))
                .and_then(|length| source_pixels.checked_add(length))
                .is_none()
        {
            return Err("invalid external surface layout".into());
        }
        if sr
            .x
            .checked_add(sr.w)
            .is_none_or(|right| right > source.width)
            || sr
                .y
                .checked_add(sr.h)
                .is_none_or(|bottom| bottom > source.height)
        {
            return Err("source rectangle outside surface".into());
        }
        #[cfg(feature = "gpu")]
        if self.is_native(dst) {
            return Err("native blit requires GPU copy or explicit asynchronous readback".into());
        }
        let d = self
            .surfaces
            .get(&dst)
            .ok_or("unknown destination surface")?;
        let left = dr.x.max(0);
        let top = dr.y.max(0);
        let right =
            dr.x.checked_add(i64::from(dr.w))
                .ok_or("destination overflow")?
                .min(i64::from(d.width));
        let bottom =
            dr.y.checked_add(i64::from(dr.h))
                .ok_or("destination overflow")?
                .min(i64::from(d.height));
        if right <= left || bottom <= top || sr.w == 0 || sr.h == 0 {
            return Ok(Rect::default());
        }
        // Validate every source/destination row before the first write. DIB
        // padding is not part of a pixel and need not be readable or writable.
        for y in sr.y..sr.y + sr.h {
            m.read_wide(
                source.row_at(source_pixels, sr.x, y),
                source.span(sr.x, sr.w) as usize,
            )?;
        }
        for y in top..bottom {
            m.writable_wide(
                d.row_wide(left as u32, y as u32),
                d.span(left as u32, (right - left) as u32) as usize,
            )?;
        }
        self.blit_surface(source, source_pixels, sr, dst, dr, options, m)
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_surface(
        &mut self,
        s: &Surface,
        s_pixels: GuestAddr,
        sr: Rect,
        dst: u32,
        dr: BlitRect,
        options: BlitOptions,
        m: &mut dyn SurfaceMemory,
    ) -> Result<Rect, String> {
        let (d, d_pixels) = {
            let entry = self
                .surfaces
                .get(&dst)
                .ok_or("unknown destination surface")?;
            (entry.layout.clone(), entry.pixels_addr())
        };
        if sr.x.checked_add(sr.w).is_none_or(|right| right > s.width)
            || sr
                .y
                .checked_add(sr.h)
                .is_none_or(|bottom| bottom > s.height)
        {
            return Err("source rectangle outside surface".into());
        }
        let (left, top, right, bottom) = written(dr, &d, options.clip)?;
        if sr.w == 0 || sr.h == 0 || dr.w == 0 || dr.h == 0 || right <= left || bottom <= top {
            return Ok(Rect::default());
        }
        let clipped = Rect {
            x: left as u32,
            y: top as u32,
            w: (right - left) as u32,
            h: (bottom - top) as u32,
        };
        let ox = (left - dr.x) as u32;
        let oy = (top - dr.y) as u32;
        if let Some(key) = options.key {
            if s.format.packed() || d.format.packed() {
                return Err("color-keyed blits of packed pixels are unavailable".into());
            }
            return self.blit_keyed(s, s_pixels, sr, &d, d_pixels, dr, clipped, key, m);
        }
        if s.format.packed() || d.format.packed() {
            return self.blit_packed(s, s_pixels, sr, dst, &d, d_pixels, dr, options, m);
        }
        let sb = s.format.bytes() as usize;
        let db = d.format.bytes() as usize;
        let unscaled = sr.w == dr.w && sr.h == dr.h;
        let same_encoding =
            s.format == d.format && (s.format != PixelFormat::Indexed8 || s.palette == d.palette);
        let colour = matches!(options.sampling, Sampling::AndColour | Sampling::OrColour);
        let sample_bytes = if colour { 4 } else { sb };
        let same_samples = same_encoding && (!colour || s.format == PixelFormat::Bgra32);
        let same_layout = s_pixels == d_pixels
            && s.pitch == d.pitch
            && s.height == d.height
            && s.bottom_up == d.bottom_up
            && s.format == d.format;
        let aliases = s_pixels < d_pixels.saturating_add(u64::from(d.pitch) * u64::from(d.height))
            && d_pixels < s_pixels.saturating_add(u64::from(s.pitch) * u64::from(s.height));
        let remap: Option<[u8; 256]> = (s.format == PixelFormat::Indexed8
            && d.format == PixelFormat::Indexed8
            && !same_encoding
            && !colour)
            .then(|| {
                std::array::from_fn(|index| d.encode_pixel(s.decode_pixel(&[index as u8]))[0])
            });
        let mut damage = clipped;
        let mut copied_rows = clipped.h;
        if unscaled
            && !options.mirror_x
            && !options.mirror_y
            && same_encoding
            && (!aliases || same_layout)
        {
            damage = Rect::default();
            copied_rows = 0;
            // Logical row order is independent of top-down/bottom-up storage.
            for row in 0..clipped.h {
                let y = if same_layout && clipped.y > sr.y + oy {
                    clipped.h - 1 - row
                } else {
                    row
                };
                let src = s.row_at(s_pixels, sr.x + ox, sr.y + oy + y);
                let dst = d.row_at(d_pixels, clipped.x, clipped.y + y);
                let n = clipped.w as usize * sb;
                if m.copy_changed_wide(src, dst, n)? {
                    damage = damage.union(Rect {
                        y: clipped.y + y,
                        h: 1,
                        ..clipped
                    });
                    copied_rows += 1;
                }
            }
        } else if unscaled && !options.mirror_x && !aliases {
            // Every sampling mode reduces to one source texel at equal size.
            // Avoid the generic reduction/sampling buffers for common 24-bit
            // DIB -> 32-bit display transfers. Y reversal is still row-only.
            self.blit_row.resize(clipped.w as usize * db, 0);
            for y in 0..clipped.h {
                let sy = if options.mirror_y {
                    sr.h - 1 - (oy + y)
                } else {
                    oy + y
                };
                let input = m.read_wide(
                    s.row_at(s_pixels, sr.x + ox, sr.y + sy),
                    clipped.w as usize * sb,
                )?;
                match (s.format, d.format) {
                    (PixelFormat::Bgr24, PixelFormat::Bgra32) => {
                        for (src, dst) in input
                            .as_chunks::<3>()
                            .0
                            .iter()
                            .zip(self.blit_row.as_chunks_mut::<4>().0)
                        {
                            *dst = [src[0], src[1], src[2], 0];
                        }
                    }
                    (PixelFormat::Indexed8, PixelFormat::Bgra32) => {
                        let palette = s.palette.as_deref().unwrap_or(&BLACK_PALETTE);
                        for (&src, dst) in input.iter().zip(self.blit_row.as_chunks_mut::<4>().0) {
                            *dst = palette[src as usize];
                        }
                    }
                    _ => {
                        for (src, dst) in input
                            .chunks_exact(sb)
                            .zip(self.blit_row.chunks_exact_mut(db))
                        {
                            if let Some(remap) = &remap {
                                dst[0] = remap[src[0] as usize];
                            } else {
                                dst.copy_from_slice(&d.encode_pixel(s.decode_pixel(src))[..db]);
                            }
                        }
                    }
                }
                m.write_wide(d.row_at(d_pixels, clipped.x, clipped.y + y), &self.blit_row)?;
            }
        } else {
            // A scaled/mirrored overlap can overwrite pixels needed by a later
            // sample in either direction. Preserve the complete original rectangle.
            let overlap = aliases
                && (!same_layout
                    || (clipped.x < sr.x + sr.w
                        && sr.x < clipped.x + clipped.w
                        && clipped.y < sr.y + sr.h
                        && sr.y < clipped.y + clipped.h));
            let input_stride = sr.w as usize * sb;
            if overlap {
                self.blit_source.resize(input_stride * sr.h as usize, 0);
                for y in 0..sr.h {
                    let row = m.read_wide(s.row_at(s_pixels, sr.x, sr.y + y), input_stride)?;
                    self.blit_source[y as usize * input_stride..(y as usize + 1) * input_stride]
                        .copy_from_slice(row.as_ref());
                }
            }
            self.blit_sample
                .resize(clipped.w as usize * sample_bytes, 0);
            if !same_samples {
                self.blit_row.resize(clipped.w as usize * db, 0);
            }
            let mut previous = None;
            for y in 0..clipped.h {
                let rows = sample_range(oy + y, sr.h, dr.h, options.sampling);
                if previous != Some(rows) {
                    self.blit_sample.fill(
                        if matches!(options.sampling, Sampling::And | Sampling::AndColour) {
                            255
                        } else {
                            0
                        },
                    );
                    for sy in rows.0..rows.1 {
                        let sy = if options.mirror_y { sr.h - 1 - sy } else { sy };
                        let input = if overlap {
                            Cow::Borrowed(
                                &self.blit_source
                                    [sy as usize * input_stride..(sy as usize + 1) * input_stride],
                            )
                        } else {
                            m.read_wide(s.row_at(s_pixels, sr.x, sr.y + sy), input_stride)?
                        };
                        if colour {
                            self.blit_row.resize(sr.w as usize * 4, 0);
                            for (packed, decoded) in input
                                .chunks_exact(sb)
                                .zip(self.blit_row.as_chunks_mut::<4>().0)
                            {
                                *decoded = s.decode_pixel(packed);
                            }
                            sample_row(
                                &self.blit_row,
                                &mut self.blit_sample,
                                4,
                                ox,
                                sr.w,
                                dr.w,
                                options,
                            );
                        } else {
                            sample_row(
                                input.as_ref(),
                                &mut self.blit_sample,
                                sb,
                                ox,
                                sr.w,
                                dr.w,
                                options,
                            );
                        }
                    }
                    if !same_samples {
                        self.blit_row.resize(clipped.w as usize * db, 0);
                        for (input, output) in self
                            .blit_sample
                            .chunks_exact(sample_bytes)
                            .zip(self.blit_row.chunks_exact_mut(db))
                        {
                            if let Some(remap) = &remap {
                                output[0] = remap[input[0] as usize];
                            } else {
                                let pixel = if colour {
                                    input.try_into().unwrap()
                                } else {
                                    s.decode_pixel(input)
                                };
                                output.copy_from_slice(&d.encode_pixel(pixel)[..db]);
                            }
                        }
                    }
                    previous = Some(rows);
                }
                let output = if same_samples {
                    &self.blit_sample
                } else {
                    &self.blit_row
                };
                m.write_wide(d.row_at(d_pixels, clipped.x, clipped.y + y), output)?;
            }
        }
        if !damage.empty() {
            self.surfaces.get_mut(&dst).unwrap().version += 1;
        }
        self.stats.bytes_blitted +=
            u64::from(clipped.w) * u64::from(copied_rows) * u64::from(d.format.bytes());
        Ok(damage)
    }
}

fn sample_range(at: u32, src: u32, dst: u32, sampling: Sampling) -> (u32, u32) {
    let start = if src == dst {
        at
    } else if sampling == Sampling::PixelCentre
        || (src < dst && matches!(sampling, Sampling::AndColour | Sampling::OrColour))
    {
        ((u64::from(at) * u64::from(src) + u64::from(src / 2)) / u64::from(dst)) as u32
    } else {
        (u64::from(at) * u64::from(src) / u64::from(dst)) as u32
    };
    let end = if matches!(sampling, Sampling::Nearest | Sampling::PixelCentre) || src <= dst {
        start + 1
    } else {
        (u64::from(at + 1) * u64::from(src) / u64::from(dst)) as u32
    };
    (start, end)
}

fn sample_row(
    input: &[u8],
    output: &mut [u8],
    bytes: usize,
    offset: u32,
    src_width: u32,
    dst_width: u32,
    options: BlitOptions,
) {
    if src_width == dst_width && !options.mirror_x && options.sampling == Sampling::Nearest {
        let start = offset as usize * bytes;
        output.copy_from_slice(&input[start..start + output.len()]);
        return;
    }
    for (x, pixel) in output.chunks_exact_mut(bytes).enumerate() {
        let (start, end) = sample_range(offset + x as u32, src_width, dst_width, options.sampling);
        for sx in start..end {
            let sx = if options.mirror_x {
                src_width - 1 - sx
            } else {
                sx
            } as usize
                * bytes;
            let sample = &input[sx..sx + bytes];
            match options.sampling {
                Sampling::Nearest | Sampling::PixelCentre => pixel.copy_from_slice(sample),
                Sampling::And | Sampling::AndColour => {
                    pixel.iter_mut().zip(sample).for_each(|(p, s)| *p &= s)
                }
                Sampling::Or | Sampling::OrColour => {
                    pixel.iter_mut().zip(sample).for_each(|(p, s)| *p |= s)
                }
            }
        }
    }
}

impl<P: Presenter> std::ops::Index<u32> for Surfaces<P> {
    type Output = Surface;

    fn index(&self, id: u32) -> &Surface {
        &self.surfaces[&id]
    }
}

/// Check surface dimensions; returns the byte size at 32 bits per pixel.
pub fn size(w: u32, h: u32) -> Result<u32, String> {
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Err("invalid surface dimensions".into());
    }
    w.checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or("surface overflow".into())
}

/// Copies the nearest source pixel unless its raw value lies in the key range.
/// Source rows are read before the first write, so overlapping surfaces work.
impl<P: Presenter> Surfaces<P> {
    /// Source rows are snapshotted before any write, since source and
    /// destination may alias. Scratch storage is reused across calls.
    #[allow(clippy::too_many_arguments)]
    fn blit_keyed(
        &mut self,
        s: &Surface,
        s_pixels: GuestAddr,
        sr: Rect,
        d: &Surface,
        d_pixels: GuestAddr,
        dr: BlitRect,
        clipped: Rect,
        (low, high): (u32, u32),
        m: &mut dyn SurfaceMemory,
    ) -> Result<Rect, String> {
        let (sb, db) = (s.format.bytes() as usize, d.format.bytes() as usize);
        let sample = |offset: i64, size: u32, out: u32, from: u32| {
            from + (offset as u64 * u64::from(size) / u64::from(out)) as u32
        };
        self.blit_columns.clear();
        self.blit_columns.extend((0..clipped.w).map(|x| {
            (sample(i64::from(clipped.x + x) - dr.x, sr.w, dr.w, sr.x) - sr.x) as usize * sb
        }));
        let stride = sr.w as usize * sb;
        self.blit_source.resize(stride * clipped.h as usize, 0);
        for (y, input) in self.blit_source.chunks_exact_mut(stride).enumerate() {
            let row = sample(i64::from(clipped.y + y as u32) - dr.y, sr.h, dr.h, sr.y);
            input.copy_from_slice(m.read_wide(s.row_at(s_pixels, sr.x, row), stride)?.as_ref());
        }
        // X8R8G8B8 keys compare color bits only.
        let mask = if s.format == PixelFormat::Bgra32 {
            0x00ff_ffff
        } else {
            u32::MAX
        };
        let (low, high) = (low & mask, high & mask);
        let same =
            s.format == d.format && (s.format != PixelFormat::Indexed8 || s.palette == d.palette);
        for (y, input) in self.blit_source.chunks_exact(stride).enumerate() {
            let address = d.row_at(d_pixels, clipped.x, clipped.y + y as u32);
            self.blit_row.clear();
            self.blit_row
                .extend_from_slice(m.read_wide(address, clipped.w as usize * db)?.as_ref());
            for (out, &column) in self.blit_row.chunks_exact_mut(db).zip(&self.blit_columns) {
                let pixel = &input[column..column + sb];
                let mut raw = [0; 4];
                raw[..sb].copy_from_slice(pixel);
                if (low..=high).contains(&(u32::from_le_bytes(raw) & mask)) {
                    continue;
                }
                if same {
                    out.copy_from_slice(pixel);
                } else {
                    out.copy_from_slice(&d.encode_pixel(s.decode_pixel(pixel))[..db]);
                }
            }
            m.write_wide(address, &self.blit_row)?;
        }
        Ok(clipped)
    }
}

#[cfg(test)]
mod arena_wide_tests {
    use super::*;

    struct VirtualMemory;
    impl SurfaceMemory for VirtualMemory {
        fn read(&self, _: u32, _: usize) -> Result<Cow<'_, [u8]>, String> {
            unreachable!()
        }
        fn write(&mut self, _: u32, _: &[u8]) -> Result<(), String> {
            unreachable!()
        }
        fn writable(&self, _: u32, _: usize) -> Result<(), String> {
            unreachable!()
        }
        fn copy(&mut self, _: u32, _: u32, _: usize) -> Result<(), String> {
            unreachable!()
        }
        fn writable_wide(&self, _: GuestAddr, _: usize) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn arena_release_merges_adjacent_ranges_exceeding_u32_max_without_overflow() {
        let base: GuestAddr = 0x1_0000_0000;
        let three_gib: u64 = 0xc000_0000;
        let mut arena = Arena::new(base, three_gib).unwrap();
        // Adopting an adjacent 3 GiB range merges into a single 6 GiB (> u32::MAX) free extent.
        arena.extend(base + three_gib, three_gib).unwrap();
        assert_eq!(arena.capacity, 0x1_8000_0000);
        assert_eq!(arena.free, [(base, 0x1_8000_0000)]);

        // Allocating across the merged extent and releasing back coalesces cleanly again.
        let mut memory = VirtualMemory;
        let first = arena.alloc(0x1000, &mut memory).unwrap();
        let second = arena.alloc(0x2000, &mut memory).unwrap();
        assert_eq!(first, base);
        assert_eq!(second, base + 0x1000);
        arena.release(second, 0x2000);
        arena.release(first, 0x1000);
        assert_eq!(arena.free, [(base, 0x1_8000_0000)]);

        // Releasing a range whose length cannot round up or whose end overflows u64 is ignored safely.
        arena.release(u64::MAX - 16, 32);
        arena.release(base, u64::MAX);
        arena.release(base, 0);
        assert_eq!(arena.free, [(base, 0x1_8000_0000)]);
    }

    #[test]
    fn arena_alloc_above_4gib_works_and_checked_u32_shim_rejects_without_leaking() {
        let base: GuestAddr = 0x2_0000_0000;
        let mut store =
            SurfaceStore::new_wide(4, 4, base, 0x1_8000_0000, Snapshot::default()).unwrap();
        let mut memory = VirtualMemory;
        let addr = store.alloc_wide(64, &mut memory).unwrap();
        assert_eq!(addr, base);
        assert!(address32(addr).is_err());
        store.release_wide(addr, 64);
        assert_eq!(store.arena_largest_free(), 0x1_8000_0000);
        assert_eq!(store.arena_usage().largest_free, u32::MAX);

        // The 32-bit compatibility shim rejects >4 GiB allocations and returns them to the arena.
        assert!(store.alloc(64, &mut memory).is_err());
        assert_eq!(store.arena_usage().free, 0x1_8000_0000);
        assert_eq!(store.arena_largest_free(), 0x1_8000_0000);
    }

    struct NarrowOnlyMemory;
    impl SurfaceMemory for NarrowOnlyMemory {
        fn read(&self, addr: u32, len: usize) -> Result<Cow<'_, [u8]>, String> {
            assert_ne!(addr, 0, "legacy helper aliased guest address 0");
            Ok(Cow::Owned(vec![0; len]))
        }
        fn write(&mut self, addr: u32, _: &[u8]) -> Result<(), String> {
            assert_ne!(addr, 0, "legacy helper aliased guest address 0");
            Ok(())
        }
        fn writable(&self, addr: u32, _: usize) -> Result<(), String> {
            assert_ne!(addr, 0, "legacy helper aliased guest address 0");
            Ok(())
        }
        fn copy(&mut self, src: u32, dst: u32, _: usize) -> Result<(), String> {
            assert_ne!(src, 0);
            assert_ne!(dst, 0);
            Ok(())
        }
    }

    #[test]
    fn narrow_boundaries_reject_ranges_crossing_4gib_without_leaking() {
        // Exact boundary 0xffff_fff0 + 16 == 2^32 fits; + 32 crosses 2^32.
        assert_eq!(range32(0xffff_fff0, 16).unwrap(), 0xffff_fff0);
        assert!(range32(0xffff_fff0, 32).is_err());
        assert!(range32(0x1_0000_0000, 0).is_err());
        assert!(range32(u64::MAX, 1).is_err());

        // Default SurfaceMemory *_wide shims validate full [addr, addr + len) on all operands.
        let mut narrow = NarrowOnlyMemory;
        assert!(narrow.read_wide(0xffff_fff0, 16).is_ok());
        assert!(narrow.read_wide(0xffff_fff0, 32).is_err());
        assert!(narrow.write_wide(0xffff_fff0, &[0; 32]).is_err());
        assert!(narrow.writable_wide(0xffff_fff0, 32).is_err());
        assert!(narrow.copy_wide(0xffff_fff0, 0x1000, 32).is_err());
        assert!(narrow.copy_wide(0x1000, 0xffff_fff0, 32).is_err());
        assert!(narrow.copy_changed_wide(0xffff_fff0, 0x1000, 32).is_err());
        assert!(narrow.copy_changed_wide(0x1000, 0xffff_fff0, 32).is_err());

        // 32-bit store construction and extension reject ranges crossing 2^32.
        assert!(SurfaceStore::new(4, 4, 0xffff_fff0, 32, Snapshot::default()).is_err());
        let mut store32 = SurfaceStore::new(4, 4, 0x1000, 0x1000, Snapshot::default()).unwrap();
        assert!(store32.extend_arena(0xffff_fff0, 32).is_err());

        // Arena straddling 2^32: wide alloc succeeds, 32-bit alloc rejects and returns bytes.
        let mut crossing =
            SurfaceStore::new_wide(2, 2, 0xffff_fff0, 64, Snapshot::default()).unwrap();
        let mut vmem = VirtualMemory;
        assert!(crossing.alloc(32, &mut vmem).is_err());
        assert_eq!(crossing.arena_usage().free, 64);
        assert_eq!(crossing.arena_largest_free(), 64);

        // Surface created straddling 2^32 rejects pixels_addr32 and legacy narrow pixel helpers.
        let mut crossing_bytes = std::collections::BTreeMap::<GuestAddr, Vec<u8>>::new();
        crossing_bytes.insert(0xffff_fff0, vec![0; 64]);
        let mut wide_mem = WideMemoryView::new(
            &mut crossing_bytes,
            WideMemoryOperations {
                read: |m, addr, len| {
                    let base = 0xffff_fff0u64;
                    let off = (addr - base) as usize;
                    Ok(Cow::Borrowed(&m[&base][off..off + len]))
                },
                write: |m, addr, data| {
                    let base = 0xffff_fff0u64;
                    let off = (addr - base) as usize;
                    m.get_mut(&base).unwrap()[off..off + data.len()].copy_from_slice(data);
                    Ok(())
                },
                writable: |_, _, _| Ok(()),
                copy: |_, _, _, _| Ok(()),
            },
        );
        let id = crossing
            .create(4, 2, false, PixelFormat::Bgra32, &mut wide_mem)
            .unwrap();
        assert_eq!(crossing.pixels_addr(id), Some(0xffff_fff0));
        assert_eq!(crossing[id].pixels, 0xffff_fff0);
        assert!(crossing.pixels_addr32(id).is_err());
        let mut scratch = Vec::new();
        // Row 1 starts at 0x1_0000_0000: narrow memory rejects it while wide memory serves it.
        assert!(crossing[id].read_pixels(&narrow, 0, 1, 1).is_err());
        assert!(
            crossing[id]
                .read_pixels_into(&narrow, 0, 1, 1, &mut scratch)
                .is_err()
        );
        assert!(
            crossing[id]
                .write_pixels(&mut narrow, 0, 1, &[1, 2, 3, 4])
                .is_err()
        );
        assert!(
            crossing[id]
                .write_pixels_with_scratch(&mut narrow, 0, 1, &[1, 2, 3, 4], &mut scratch)
                .is_err()
        );
        // Wide memory can read and write rows straddling 2^32.
        crossing[id]
            .write_pixels(&mut wide_mem, 0, 1, &[9, 8, 7, 6])
            .unwrap();
        assert_eq!(
            crossing[id]
                .read_pixels(&wide_mem, 0, 1, 1)
                .unwrap()
                .as_ref(),
            &[9, 8, 7, 6]
        );

        // 32-bit rebind rejects ranges crossing 2^32, and narrow memory rejects
        // import_guest / blit_from crossing 2^32.
        let mut store = SurfaceStore::new(2, 2, 0x1000, 0x1000, Snapshot::default()).unwrap();
        let dst = store
            .create(2, 2, false, PixelFormat::Bgra32, &mut narrow)
            .unwrap();
        assert!(
            store
                .rebind(dst, 0xffff_fff0, (4, 2, 16), PixelFormat::Bgra32, &mut vmem)
                .is_err()
        );
        let bad_surface = Surface {
            pixels: 0xffff_fff0,
            width: 4,
            height: 2,
            pitch: 16,
            bottom_up: false,
            locked: None,
            version: 0,
            format: PixelFormat::Bgra32,
            palette: None,
        };
        assert!(
            store
                .import_guest(bad_surface.clone(), &mut narrow)
                .is_err()
        );
        assert!(
            store
                .blit_from(
                    &bad_surface,
                    Rect {
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1
                    },
                    dst,
                    BlitRect {
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1
                    },
                    BlitOptions::default(),
                    &mut narrow,
                )
                .is_err()
        );
    }

    #[test]
    fn coalesced_arena_regions_do_not_leak_spanning_surface_on_delete() {
        let base: GuestAddr = 0x1_0000_0000;
        let mut store = SurfaceStore::new_wide(2, 4, base, 16, Snapshot::default()).unwrap();
        // Extend with an adjacent 16-byte segment so a 32-byte surface spans both.
        store.extend_arena_wide(base + 16, 16).unwrap();
        assert_eq!(store.arena.regions, [(base, 32)]);
        assert_eq!(store.arena.free, [(base, 32)]);

        let mut buf = vec![0u8; 32];
        let mut mem = WideMemoryView::new(
            &mut buf,
            WideMemoryOperations {
                read: |m, addr, len| {
                    let off = (addr - 0x1_0000_0000) as usize;
                    Ok(Cow::Borrowed(&m[off..off + len]))
                },
                write: |m, addr, data| {
                    let off = (addr - 0x1_0000_0000) as usize;
                    m[off..off + data.len()].copy_from_slice(data);
                    Ok(())
                },
                writable: |_, _, _| Ok(()),
                copy: |_, _, _, _| Ok(()),
            },
        );
        let id = store
            .create(2, 4, false, PixelFormat::Bgra32, &mut mem)
            .unwrap();
        assert_eq!(store.pixels_addr(id), Some(base));
        assert_eq!(store.arena_usage().free, 0);

        assert!(store.delete(id));
        assert_eq!(store.arena_usage().free, 32);
        assert_eq!(store.arena_largest_free(), 32);
    }

    #[test]
    fn planes_reject_u64_and_32_bit_address_wraparound() {
        let mut store = SurfaceStore::new(4, 4, 0x1000, 0x1000, Snapshot::default()).unwrap();
        let mem = NarrowOnlyMemory;
        let wide_wrap = Plane {
            id: 1,
            source: PlaneSource::GuestWide {
                pixels: u64::MAX - 16,
                pitch: 16,
            },
            x: 0,
            y: 0,
            width: 4,
            height: 2,
            layered: false,
        };
        assert!(
            store
                .set_planes(vec![wide_wrap], &[], (4, 4), &mem)
                .is_err()
        );

        let narrow_wrap = Plane {
            id: 2,
            source: PlaneSource::Guest {
                pixels: 0xffff_fff0,
                pitch: 16,
            },
            x: 0,
            y: 0,
            width: 4,
            height: 2,
            layered: false,
        };
        assert!(
            store
                .set_planes(vec![narrow_wrap], &[], (4, 4), &mem)
                .is_err()
        );

        // Oversized dimensions whose product exceeds isize::MAX must fail cleanly before allocation.
        let huge_wide = Plane {
            id: 3,
            source: PlaneSource::GuestWide {
                pixels: 0x1_0000_0000,
                pitch: 0xc000_0000,
            },
            x: 0,
            y: 0,
            width: 0x3000_0000,
            height: 0xc000_0000,
            layered: false,
        };
        assert!(
            store
                .set_planes(vec![huge_wide], &[], (4, 4), &mem)
                .is_err()
        );
        let huge_narrow = Plane {
            id: 4,
            source: PlaneSource::Guest {
                pixels: 0x1000,
                pitch: 0xc000_0000,
            },
            x: 0,
            y: 0,
            width: 0x3000_0000,
            height: 0xc000_0000,
            layered: false,
        };
        assert!(
            store
                .set_planes(vec![huge_narrow], &[], (4, 4), &mem)
                .is_err()
        );
    }

    #[test]
    fn arena_rejects_null_base_address() {
        assert!(Arena::new(0, 4096).is_err());
        assert!(SurfaceStore::new(4, 4, 0, 4096, Snapshot::default()).is_err());
        assert!(SurfaceStore::new_wide(4, 4, 0, 4096, Snapshot::default()).is_err());
        let mut store = SurfaceStore::new(4, 4, 16, 4096, Snapshot::default()).unwrap();
        assert!(store.extend_arena(0, 4096).is_err());
        assert!(store.extend_arena_wide(0, 4096).is_err());
    }
}

#[cfg(all(test, feature = "gpu"))]
mod video_layout_tests {
    use super::*;

    fn sample_layer(pixel: u8, dest_x: i64, visible: bool) -> VideoLayer {
        VideoLayer {
            frame: VideoFrame {
                width: 16,
                height: 16,
                pitch: 16 * 4,
                bgra: Arc::from(vec![pixel; 16 * 16 * 4]),
                picture: None,
            },
            source: Rect {
                x: 0,
                y: 0,
                w: 16,
                h: 16,
            },
            destination: BlitRect {
                x: dest_x,
                y: 0,
                w: 16,
                h: 16,
            },
            background: None,
            clip: Rect {
                x: 0,
                y: 0,
                w: 64,
                h: 64,
            },
            canvas: (64, 64),
            visible,
            hide_cursor: false,
        }
    }

    // spec: DEV-FRAME-6 DEV-FRAME-10
    #[test]
    fn unchanged_video_layer_layout_matches_across_frame_pixel_updates() {
        let a: Arc<[(u64, VideoLayer)]> = Arc::from([(1, sample_layer(10, 4, true))]);
        let b: Arc<[(u64, VideoLayer)]> = Arc::from([(1, sample_layer(200, 4, true))]);
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(video_layout_matches(&a, &b));

        // Moving, hiding, adding, or removing a layer invalidates the layout.
        let moved: Arc<[(u64, VideoLayer)]> = Arc::from([(1, sample_layer(200, 8, true))]);
        assert!(!video_layout_matches(&a, &moved));
        let hidden: Arc<[(u64, VideoLayer)]> = Arc::from([(1, sample_layer(200, 4, false))]);
        assert!(!video_layout_matches(&a, &hidden));
        let removed: Arc<[(u64, VideoLayer)]> = Arc::from([]);
        assert!(!video_layout_matches(&a, &removed));
    }
}
