//! CPU stores and GPU images share the same surface identity and cell grid.
use super::{GuestAddr, Rect, Region, Surface, rects};

#[cfg(feature = "gpu")]
use crate::gpu::{Depth, Image, Target};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    /// Preserve pixels outside the write, including the rest of each touched cell.
    Write,
}

/// Coherent copies of one subresource. Coordinates use the transfer layout's
/// units, such as blocks for compressed images. The owner supplies pitches,
/// slices and the transfer function for its CPU layout and GPU backing.
pub struct Residency<I> {
    cpu: bool,
    pub(super) gpu: Option<I>,
    cpu_stale: Region,
    gpu_stale: Region,
    stamp: (u64, u64),
    gpu_writes: u64,
}

/// A storage identity, unique per process, and its CPU write count.
fn stamp() -> (u64, u64) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    (NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), 0)
}

impl<I> Residency<I> {
    pub fn cpu() -> Self {
        Self {
            cpu: true,
            gpu: None,
            cpu_stale: Region::default(),
            gpu_stale: Region::default(),
            stamp: stamp(),
            gpu_writes: 0,
        }
    }

    /// Changes with every CPU write and with replaced storage.
    pub fn cpu_stamp(&self) -> (u64, u64) {
        self.stamp
    }

    /// Changes with every write on either side and with replaced storage.
    pub fn write_stamp(&self) -> (u64, u64, u64) {
        (self.stamp.0, self.stamp.1, self.gpu_writes)
    }

    pub fn has_cpu(&self) -> bool {
        self.cpu
    }

    pub fn native(gpu: I) -> Self {
        Self {
            cpu: false,
            gpu: Some(gpu),
            cpu_stale: Region::default(),
            gpu_stale: Region::default(),
            stamp: stamp(),
            gpu_writes: 0,
        }
    }

    pub fn attach_cpu(&mut self, size: (u32, u32)) {
        self.cpu = true;
        self.cpu_stale = Region::whole(size);
        self.gpu_stale = Region::empty(size);
    }

    pub fn attach_gpu(&mut self, size: (u32, u32), image: I) {
        self.gpu = Some(image);
        self.cpu_stale = Region::empty(size);
        self.gpu_stale = Region::whole(size);
    }

    /// Replace every cell on the GPU without preserving the CPU copy.
    pub fn gpu_overwrite(&mut self) {
        if self.gpu.is_some() && self.cpu {
            let size = self.gpu_stale.size();
            self.gpu_stale = Region::empty(size);
            self.cpu_stale = Region::whole(size);
        }
    }

    pub fn cpu_access<E>(
        &mut self,
        rect: Rect,
        mode: Access,
        transfer: impl FnOnce(&I, &[Rect]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.access(Side::Cpu, rect, mode, transfer)
    }

    pub fn gpu_access<E>(
        &mut self,
        rect: Rect,
        mode: Access,
        transfer: impl FnOnce(&I, &[Rect]) -> Result<(), E>,
    ) -> Result<(), E> {
        self.access(Side::Gpu, rect, mode, transfer)
    }

    fn access<E>(
        &mut self,
        side: Side,
        rect: Rect,
        mode: Access,
        transfer: impl FnOnce(&I, &[Rect]) -> Result<(), E>,
    ) -> Result<(), E> {
        match (side, mode) {
            (Side::Cpu, Access::Write) => self.stamp.1 += 1,
            (Side::Gpu, Access::Write) => self.gpu_writes += 1,
            _ => {}
        }
        let Some(gpu) = self.gpu.as_ref().filter(|_| self.cpu) else {
            return Ok(());
        };
        let (stale, other) = match side {
            Side::Cpu => (&mut self.cpu_stale, &mut self.gpu_stale),
            Side::Gpu => (&mut self.gpu_stale, &mut self.cpu_stale),
        };
        if stale.intersects(rect.into()) {
            let mut needed = Region::empty(stale.size());
            needed.union_clipped(stale, rect.into());
            let parts = rects(&needed);
            transfer(gpu, &parts)?;
            stale.remove(rect.into());
        }
        if mode == Access::Write {
            other.add(rect.into());
        }
        Ok(())
    }

    #[cfg(feature = "gpu")]
    pub(super) fn gpu_current(&self, rect: Rect) -> bool {
        self.gpu.is_some() && (!self.has_cpu() || !self.gpu_stale.intersects(rect.into()))
    }
}

#[derive(Clone, Copy)]
enum Side {
    Cpu,
    Gpu,
}

#[cfg(feature = "gpu")]
type LegacyImage = Image;
#[cfg(not(feature = "gpu"))]
type LegacyImage = ();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackingAddr {
    /// Storage fits inside the 32-bit guest window: `layout.pixels` is the
    /// single source of truth, so direct 32-bit mutations to `layout.pixels`
    /// stay authoritative and can never desync.
    Narrow,
    /// Storage starts at or crosses `2^32`: `layout.pixels` stays `0` so legacy
    /// 32-bit pixel helpers reject it instead of aliasing low guest memory.
    Wide(GuestAddr),
}

pub(super) struct Entry {
    pub(super) layout: Surface,
    backing: BackingAddr,
    /// True when the current CPU storage came from `Surfaces::arena` rather
    /// than caller-owned external memory passed to `rebind` or `import_guest`.
    pub(super) arena_owned: bool,
    pub(super) residency: Residency<LegacyImage>,
    #[cfg(feature = "gpu")]
    pub(super) packed_color: [u32; 4],
    #[cfg(feature = "gpu")]
    depth: Option<Depth>,
}

impl Entry {
    pub(super) fn software(pixels_addr: GuestAddr, mut layout: Surface, arena_owned: bool) -> Self {
        let byte_len = u64::from(layout.pitch) * u64::from(layout.height);
        let backing = match super::range32(pixels_addr, byte_len) {
            Ok(addr32) => {
                layout.pixels = addr32;
                BackingAddr::Narrow
            }
            Err(_) => {
                layout.pixels = 0;
                BackingAddr::Wide(pixels_addr)
            }
        };
        Self {
            layout,
            backing,
            arena_owned,
            residency: Residency::cpu(),
            #[cfg(feature = "gpu")]
            packed_color: [0; 4],
            #[cfg(feature = "gpu")]
            depth: None,
        }
    }

    #[cfg(feature = "gpu")]
    pub(super) fn native(layout: Surface, target: Target) -> Self {
        let depth = target.depth().cloned();
        Self {
            layout,
            backing: BackingAddr::Narrow,
            arena_owned: false,
            residency: Residency::native(target.image),
            packed_color: [0; 4],
            depth,
        }
    }

    pub(super) fn pixels_addr(&self) -> GuestAddr {
        match self.backing {
            BackingAddr::Narrow => super::address_from_u32(self.layout.pixels),
            BackingAddr::Wide(addr) => addr,
        }
    }

    pub(super) fn set_pixels(&mut self, pixels_addr: GuestAddr, byte_len: u64, arena_owned: bool) {
        self.arena_owned = arena_owned;
        match super::range32(pixels_addr, byte_len) {
            Ok(addr32) => {
                self.layout.pixels = addr32;
                self.backing = BackingAddr::Narrow;
            }
            Err(_) => {
                self.layout.pixels = 0;
                self.backing = BackingAddr::Wide(pixels_addr);
            }
        }
    }

    #[cfg(feature = "gpu")]
    pub(super) fn clear_pixels(&mut self) {
        self.layout.pixels = 0;
        self.backing = BackingAddr::Narrow;
        self.arena_owned = false;
    }

    pub(super) fn row_wide(&self, x: u32, y: u32) -> GuestAddr {
        self.layout.row_at(self.pixels_addr(), x, y)
    }

    #[cfg(feature = "gpu")]
    pub(super) fn target(&self) -> Option<Target> {
        self.residency
            .gpu
            .as_ref()
            .map(|image| Target::from_parts(image.clone(), self.depth.clone()))
    }

    #[cfg(feature = "gpu")]
    pub(super) fn replace_target(&mut self, target: Target) {
        self.depth = target.depth().cloned();
        self.residency = Residency::native(target.image);
    }
}

impl std::ops::Deref for Entry {
    type Target = Surface;

    fn deref(&self) -> &Surface {
        &self.layout
    }
}

impl std::ops::DerefMut for Entry {
    fn deref_mut(&mut self) -> &mut Surface {
        &mut self.layout
    }
}

use super::{Presenter, SurfaceMemory, Surfaces};

impl<P: Presenter> Surfaces<P> {
    /// Move each `chain` surface's storage to the one before it and the
    /// first's to the last. Memory and any GPU copy travel together, so a
    /// flipped-in surface presents what was drawn into it.
    pub fn rotate(&mut self, chain: &[u32]) {
        let mut rotated = false;
        for pair in chain.windows(2) {
            if pair[0] == pair[1] {
                continue;
            }
            rotated = true;
            let mut first = self.surfaces.remove(&pair[0]).unwrap();
            let second = self.surfaces.get_mut(&pair[1]).unwrap();
            std::mem::swap(&mut first.layout.pixels, &mut second.layout.pixels);
            std::mem::swap(&mut first.backing, &mut second.backing);
            std::mem::swap(&mut first.arena_owned, &mut second.arena_owned);
            std::mem::swap(&mut first.residency, &mut second.residency);
            #[cfg(feature = "gpu")]
            {
                std::mem::swap(&mut first.packed_color, &mut second.packed_color);
                std::mem::swap(&mut first.depth, &mut second.depth);
            }
            self.surfaces.insert(pair[0], first);
            // Queued software frames travel with the storage they were recorded from.
            if let Some(pending) = self.software_pending.as_mut() {
                if pending.source == pair[0] {
                    pending.source = pair[1];
                } else if pending.source == pair[1] {
                    pending.source = pair[0];
                }
            }
        }
        if !rotated {
            return;
        }
        // Invalidate software publication baselines for rotated surfaces so flipping
        // back to an unchanged buffer never skips publishing it over the screen.
        // Preserve native_source and its last submitted front across valid
        // native-to-native Flip chains so incremental Flip damage (GFX-D3D7-8) and
        // intervening layer republications stay intact, clearing them only if
        // rotation replaced native_source with a non-native backing.
        for &id in chain {
            #[cfg(feature = "gpu")]
            {
                self.software_slots.remove(&id);
                if self.native_source == Some(id) && !self.is_native(id) {
                    self.native_source = None;
                    self.native_publication = None;
                }
                if self.native_source != Some(id) {
                    self.windows.fronts.remove(&id);
                }
                if self.software_source == Some(id) {
                    self.software_video = None;
                }
            }
            if self.software_source == Some(id) {
                self.software_source = None;
                self.damage_history.clear();
            }
        }
    }

    /// See [`Residency::cpu_stamp`]. It travels with the storage.
    pub fn cpu_stamp(&self, id: u32) -> Option<(u64, u64)> {
        Some(self.surfaces.get(&id)?.residency.cpu_stamp())
    }

    /// See [`Residency::write_stamp`]. It travels with the storage.
    pub fn write_stamp(&self, id: u32) -> Option<(u64, u64, u64)> {
        Some(self.surfaces.get(&id)?.residency.write_stamp())
    }

    #[cfg(feature = "gpu")]
    pub(super) fn is_native(&self, id: u32) -> bool {
        self.surfaces
            .get(&id)
            .is_some_and(|entry| entry.residency.gpu.is_some())
    }

    /// Synchronize the touched cells before returning the CPU layout.
    /// Readback orders queued producers before the copy. A write preserves
    /// the rest of each touched cell.
    pub fn cpu_access(
        &mut self,
        id: u32,
        rect: Rect,
        access: Access,
        memory: &mut dyn SurfaceMemory,
    ) -> Result<&Surface, String> {
        let entry = self.surfaces.get_mut(&id).ok_or("unknown surface")?;
        #[cfg(feature = "gpu")]
        {
            let size = (entry.layout.width, entry.layout.height);
            if !entry.residency.has_cpu() {
                let bytes = entry.layout.pitch * entry.layout.height;
                let addr = self.arena.alloc(bytes, memory)?;
                entry.set_pixels(addr, u64::from(bytes), true);
                entry.residency.attach_cpu(size);
            }
            let pixels_addr = entry.pixels_addr();
            let layout = &entry.layout;
            entry.residency.cpu_access(rect, access, |image, parts| {
                let mut ticket = self
                    .gpu
                    .readback_regions(image, parts, None)
                    .map_err(gpu_error)?;
                ticket.take_completion_job().unwrap()();
                let pixels = ticket.poll().unwrap().map_err(gpu_error)?;
                let bytes = layout.format.bytes() as usize;
                let mut offset = 0usize;
                let mut row = Vec::new();
                for part in parts {
                    let row_src_bytes = part.w as usize * 4;
                    if entry.packed_color[0] == 0 && bytes == 4 {
                        for y in part.y..part.y + part.h {
                            let end = offset + row_src_bytes;
                            layout.write_pixels_at(
                                pixels_addr,
                                memory,
                                part.x,
                                y,
                                &pixels[offset..end],
                            )?;
                            offset = end;
                        }
                    } else {
                        row.reserve(part.w as usize * bytes);
                        for y in part.y..part.y + part.h {
                            let end = offset + row_src_bytes;
                            row.clear();
                            for pixel in pixels[offset..end].as_chunks::<4>().0 {
                                if entry.packed_color[0] != 0 {
                                    let raw = super::render::pack_color(*pixel, entry.packed_color);
                                    row.extend_from_slice(&raw.to_le_bytes());
                                } else {
                                    row.extend_from_slice(&pixel[..bytes]);
                                }
                            }
                            layout.write_pixels_at(pixels_addr, memory, part.x, y, &row)?;
                            offset = end;
                        }
                    }
                }
                Ok::<(), String>(())
            })?;
        }
        #[cfg(not(feature = "gpu"))]
        let _ = (rect, access, memory);
        Ok(&entry.layout)
    }

    /// Attach a GPU backing image if `id` does not have one yet.
    #[cfg(feature = "gpu")]
    pub(super) fn ensure_gpu(&mut self, id: u32) -> Result<(), String> {
        let entry = self.surfaces.get_mut(&id).ok_or("unknown surface")?;
        if entry.residency.gpu.is_none() {
            let layout = &entry.layout;
            let image = match self
                .gpu
                .packed_target(layout.width, layout.height, entry.packed_color)
                .map_err(gpu_error)?
            {
                Some(image) => image,
                None => {
                    self.gpu
                        .target(layout.width, layout.height, false)
                        .map_err(gpu_error)?
                        .image
                }
            };
            entry
                .residency
                .attach_gpu((layout.width, layout.height), image);
        }
        Ok(())
    }

    /// Obtain the current GPU copy, uploading only the requested stale cells.
    /// Packed render targets use a blendable packed attachment or BGRA backing.
    #[cfg(feature = "gpu")]
    pub fn gpu_access(
        &mut self,
        id: u32,
        rect: Rect,
        access: Access,
        memory: &dyn SurfaceMemory,
    ) -> Result<Image, String> {
        self.ensure_gpu(id)?;
        let entry = self.surfaces.get_mut(&id).ok_or("unknown surface")?;
        let pixels_addr = entry.pixels_addr();
        let layout = &entry.layout;
        entry.residency.gpu_access(rect, access, |image, parts| {
            let bytes = layout.format.bytes() as usize;
            let native = image.packed_attachment_format();
            let pitch = if native.is_some() { 2 } else { 4 };
            let direct_bgra = native.is_none() && entry.packed_color[0] == 0 && bytes == 4;
            let mut pixels = Vec::new();
            for part in parts {
                if direct_bgra && !layout.bottom_up && part.x == 0 && layout.pitch == part.w * 4 {
                    let len = (part.w * part.h * 4) as usize;
                    let raw = memory.read_wide(layout.row_at(pixels_addr, 0, part.y), len)?;
                    self.gpu
                        .upload(image, *part, part.w * 4, &raw)
                        .map_err(gpu_error)?;
                    continue;
                }
                let needed = (part.w * part.h * pitch) as usize;
                pixels.clear();
                pixels.reserve(needed);
                if direct_bgra {
                    for y in part.y..part.y + part.h {
                        let row = layout.read_pixels_at(pixels_addr, memory, part.x, y, part.w)?;
                        pixels.extend_from_slice(&row);
                    }
                } else {
                    for y in part.y..part.y + part.h {
                        let row = layout.read_pixels_at(pixels_addr, memory, part.x, y, part.w)?;
                        for pixel in row.chunks_exact(bytes) {
                            if let Some(format) = native {
                                let raw = u16::from_le_bytes(pixel.try_into().unwrap());
                                let native = if format == adv_gpu::Format::Abgr4Unorm {
                                    raw.rotate_left(4)
                                } else {
                                    raw
                                };
                                pixels.extend_from_slice(&native.to_le_bytes());
                            } else if entry.packed_color[0] != 0 {
                                let raw = u16::from_le_bytes(pixel.try_into().unwrap());
                                pixels.extend_from_slice(&super::render::unpack_color(
                                    raw,
                                    entry.packed_color,
                                ));
                            } else {
                                pixels.extend_from_slice(pixel);
                                pixels.resize(pixels.len() + 4 - bytes, 0);
                            }
                        }
                    }
                }
                self.gpu
                    .upload(image, *part, part.w * pitch, &pixels)
                    .map_err(gpu_error)?;
            }
            Ok::<(), String>(())
        })?;
        Ok(entry.residency.gpu.as_ref().unwrap().clone())
    }
}

#[cfg(feature = "gpu")]
fn gpu_error(error: crate::gpu::Error) -> String {
    error.to_string()
}

/// A CPU snapshot of GPU-current cells. The worker owns this version while
/// the frontend waits to publish it into a temporary mapping.
#[cfg(feature = "gpu")]
pub struct CpuReadback {
    pub image: Image,
    pub regions: Vec<Rect>,
}

#[cfg(feature = "gpu")]
impl CpuReadback {
    pub fn new(image: Image, rect: Rect) -> Self {
        let regions = rects(&super::region((image.width(), image.height()), rect));
        Self { image, regions }
    }
}

#[cfg(feature = "gpu")]
impl<P: Presenter> Surfaces<P> {
    /// Plan the read phase of a temporary CPU mapping. Its rows are published
    /// by the frontend after its already-admitted producers and the copy finish.
    pub fn cpu_readback(&self, id: u32, rect: Rect) -> Option<CpuReadback> {
        let entry = self.surfaces.get(&id)?;
        if !entry.residency.gpu_current(rect) {
            return None;
        }
        let image = entry.residency.gpu.as_ref()?.clone();
        Some(CpuReadback::new(image, rect))
    }
}

#[cfg(all(test, feature = "gpu"))]
mod tests {
    use super::*;
    use crate::gpu::Gpu;

    // spec: DEV-FRAME-5 DEV-FRAME-13
    #[test]
    fn access_sequences_match_a_single_copy_and_transfer_only_stale_cells() {
        let gpu = Gpu::execution(false).unwrap();
        let size = (539, 26);
        let image = gpu.target(size.0, size.1, false).unwrap().image;
        let mut resident = Residency::cpu();
        resident.attach_gpu(size, image);
        let (width, height) = size;
        let columns = width.div_ceil(8);
        let cells = (columns * height.div_ceil(8)) as usize;
        let pixel_count = (width * height) as usize;
        let mut pixels = [vec![0; pixel_count], vec![u32::MAX; pixel_count]];
        let mut original = vec![0; pixel_count];
        let mut stale = [vec![false; cells], vec![true; cells]];
        let mut seed = 0x8431b5c2u32;
        let mut random = |n| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) % n
        };
        let mut transferred = [0; 2];
        for value in 1..=1800 {
            let side = random(2) as usize;
            let other = 1 - side;
            let mode = if random(2) == 0 {
                Access::Read
            } else {
                Access::Write
            };
            let x = random(width);
            let y = random(height);
            let rect = Rect {
                x,
                y,
                w: 1 + random((width - x).min(11)),
                h: 1 + random((height - y).min(11)),
            };
            let mut expected = stale[side].clone();
            for (cell, needed) in expected.iter_mut().enumerate() {
                let x = (cell as u32 % columns) * 8;
                let y = (cell as u32 / columns) * 8;
                *needed &= !(Rect { x, y, w: 8, h: 8 }).clipped(rect).empty();
            }
            let mut copied = vec![false; cells];
            let mut count = 0;
            resident
                .access([Side::Cpu, Side::Gpu][side], rect, mode, |_, parts| {
                    for part in parts {
                        for y in part.y..part.y + part.h {
                            for x in part.x..part.x + part.w {
                                let pixel = (y * width + x) as usize;
                                pixels[side][pixel] = pixels[other][pixel];
                            }
                        }
                        for y in part.y / 8..(part.y + part.h).div_ceil(8) {
                            for x in part.x / 8..(part.x + part.w).div_ceil(8) {
                                let cell = (y * columns + x) as usize;
                                assert!(!copied[cell]);
                                copied[cell] = true;
                                count += 1;
                            }
                        }
                    }
                    Ok::<(), ()>(())
                })
                .unwrap();
            assert_eq!(copied, expected);
            transferred[side] += count;
            for y in rect.y..rect.y + rect.h {
                for x in rect.x..rect.x + rect.w {
                    let pixel = (y * width + x) as usize;
                    let cell = ((y / 8) * columns + x / 8) as usize;
                    assert_eq!(pixels[side][pixel], original[pixel]);
                    stale[side][cell] = false;
                    if mode == Access::Write {
                        pixels[side][pixel] = value;
                        original[pixel] = value;
                        stale[other][cell] = true;
                    }
                }
            }
            for (cell, (&cpu, &gpu)) in stale[0].iter().zip(&stale[1]).enumerate() {
                let rect = Rect {
                    x: cell as u32 % columns * 8,
                    y: cell as u32 / columns * 8,
                    w: 1,
                    h: 1,
                };
                assert!(!(cpu && gpu));
                assert_eq!(resident.cpu_stale.intersects(rect.into()), cpu);
                assert_eq!(resident.gpu_stale.intersects(rect.into()), gpu);
            }
        }
        assert!(transferred.into_iter().all(|count| count > 100));
    }
}
