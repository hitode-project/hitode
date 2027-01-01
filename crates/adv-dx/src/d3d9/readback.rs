//! Explicit guest readback uses the one background worker and Machine waits.
//! GetRenderTargetData into a plain surface returns early; CPU readers settle it.
//! Staging holds only damaged regions. The owner publishes native BGRA directly
//! from completed staging. Format conversion runs on the background worker.
use super::*;
use adv_abi::types::{D3DLOCKED_RECT, D3DSURFACE_DESC};
use adv_device::{
    gpu::{Image, Readback},
    surface::Rect,
};
use adv_sync::background::{Priority, Task};
use resources::{Kind, Lock, Resource};
use std::sync::mpsc::TrySendError;

#[derive(Clone)]
pub(super) enum LockOutput {
    Win32(GuestPtr<D3DLOCKED_RECT>),
    Win64(adv_abi::guest::GuestPtr64<u8>),
    Internal(Rc<std::cell::Cell<Option<(i32, u64)>>>),
}

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct LockedRect64 {
    Pitch: i32,
    _pad0: u32,
    pBits: u64,
}

impl LockOutput {
    pub(super) fn writable(&self, env: &ServiceEnv<'_>) -> bool {
        match self {
            Self::Win32(out) => env.vm.mem().check_write(u64::from(out.addr()), 8).is_ok(),
            Self::Win64(out) => env.vm.mem().check_write(out.addr(), 16).is_ok(),
            Self::Internal(_) => true,
        }
    }

    pub(super) fn publish(
        &self,
        env: &mut ServiceEnv<'_>,
        pitch: i32,
        bits: u64,
    ) -> Result<(), u32> {
        if !self.writable(env) {
            return Err(INVALID);
        }
        match self {
            Self::Win32(out) => {
                let record = D3DLOCKED_RECT {
                    Pitch: pitch,
                    pBits: u32::try_from(bits).map_err(|_| INVALID)?,
                };
                env.vm
                    .mem_mut()
                    .write(u64::from(out.addr()), bytemuck::bytes_of(&record))
                    .map_err(|_| INVALID)
            }
            Self::Win64(out) => {
                let record = LockedRect64 {
                    Pitch: pitch,
                    _pad0: 0,
                    pBits: bits,
                };
                env.vm
                    .mem_mut()
                    .write(out.addr(), bytemuck::bytes_of(&record))
                    .map_err(|_| INVALID)
            }
            Self::Internal(cell) => {
                cell.set(Some((pitch, bits)));
                Ok(())
            }
        }
    }
}

pub(super) struct PendingTransfer {
    context: u32,
    event: u32,
    owner: Id,
    destination: Id,
    image: Image,
    regions: Vec<Rect>,
    tracked: Option<adv_device::gpu::ImageId>,
    storage: u64,
    length: u32,
    format: u32,
    wide: bool,
    staged_pixels: Option<Vec<u8>>,
    ticket: Option<Readback>,
    job: Option<Task>,
    result: Option<u32>,
    lock_output: Option<LockOutput>,
    /// GetRenderTargetData into a plain surface returned before the copy
    /// finished. CPU readers of the destination settle it first.
    detached: bool,
    /// Who reads which resource back, while text records are on.
    text: Option<(crate::text::Noter, crate::record::ResourceKey)>,
}
impl PendingTransfer {
    pub(super) fn detached(&self) -> bool {
        self.detached
    }
}
pub(super) fn register(registry: &mut Registry) {
    for api in [
        create_offscreen_ABI,
        transfer_detached_ABI,
        front_ABI,
        lock_ABI,
        unlock_ABI,
    ] {
        registry.register(api);
    }
}
pub(super) fn create_offscreen_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    width: u32,
    height: u32,
    format: u32,
    pool: i32,
    shared: bool,
) -> Result<(u32, Id, Option<Target>), u32> {
    if device(env, this).is_none() {
        return Err(INVALID);
    }
    let supported = format::cpu_surface(format) || (pool == 0 && format::planar_420(format));
    if !matches!(pool, 0 | 2 | 3) || !supported || shared {
        let reason = if !supported {
            "pixel format is unsupported (supported: 21/22/23/26/28; DEFAULT: 21/22/23/26/I420/IYUV/YV12/NV12)"
        } else {
            "pool or shared-handle combination is unsupported (supported: DEFAULT/SYSTEMMEM/SCRATCH)"
        };
        adv_abi::warn_unavailable_service(
            env,
            "IDirect3DDevice9::CreateOffscreenPlainSurface",
            &format!("{reason}: format={format}, pool={pool}"),
        );
        return Err(UNAVAILABLE);
    }
    let Some(length) = format::length(format, width, height) else {
        return Err(INVALID);
    };
    let (surface, initial_target) = if pool == 0 {
        let Some(gpu) = env.ext.get::<State>().gpu.as_ref() else {
            adv_abi::warn_unavailable_service(
                env,
                "IDirect3DDevice9::CreateOffscreenPlainSurface",
                "DEFAULT offscreen surface requires the shared GPU backend",
            );
            return Err(UNAVAILABLE);
        };
        let Some(storage) = format::storage(gpu, format, format::Usage::Plain) else {
            adv_abi::warn_unavailable_service(
                env,
                "IDirect3DDevice9::CreateOffscreenPlainSurface",
                &format!("DEFAULT offscreen GPU surface format={format} is unavailable"),
            );
            return Err(UNAVAILABLE);
        };
        let target = match storage.allocate(gpu, width, height, 1) {
            Ok(target) => target,
            Err(error) => {
                return Err(match gpu_error(error) {
                    ServiceOutcome::Return(code) => code,
                    _ => DEVICE_LOST,
                });
            }
        };
        let provider = env.ext.get::<State>().provider;
        match (provider.insert)(env.ext, target.clone()) {
            Ok(surface) => (Some(surface), Some(target)),
            Err(_) => return Err(OUT_OF_MEMORY),
        }
    } else {
        (None, None)
    };
    let Some(storage) = alloc_storage(env, length) else {
        if let Some(surface) = surface {
            let provider = env.ext.get::<State>().provider;
            let _ = (provider.remove)(env.ext, env.vm.mem_mut(), surface);
        }
        return Err(OUT_OF_MEMORY);
    };
    let owner = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let Some((pointer, _)) = resources::make(
        env,
        Resource {
            pointer: 0,
            device: owner,
            kind: Kind::Surface,
            desc: D3DSURFACE_DESC {
                Format: format,
                Type: 1,
                Usage: 0,
                Pool: pool,
                MultiSampleType: 0,
                MultiSampleQuality: 0,
                Width: width,
                Height: height,
            },
            depth: None,
            surface,
            storage,
            owns_surface: surface.is_some(),
            back_buffer: None,
            lockable: false,
            lock: None,
            offscreen_shadow: None,
            container: None,
            levels: Vec::new(),
            level: 0,
            lod: 0,
            common: resources::Common::default(),
            auto_filter: 2,
        },
    ) else {
        return Err(OUT_OF_MEMORY);
    };
    Ok((pointer, owner, initial_target))
}
#[win32(d3d9,name="IDirect3DDevice9::CreateOffscreenPlainSurface",level=implement)]
pub(super) fn create_offscreen(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    format: u32,
    pool: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
) -> Outcome {
    if output.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let (pointer, owner, initial_target) = match env.with_service_env(|env| {
        create_offscreen_op(
            env,
            this.addr(),
            width,
            height,
            format,
            pool,
            !shared.is_null(),
        )
    }) {
        Ok(created) => created,
        Err(code) => return Outcome::Return(code),
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return Outcome::Return(INVALID);
    }
    crate::run_service_with(env, |env| {
        targets::clear_initial(env, owner, initial_target.into_iter().collect())
    })
}
#[win32(d3d9,name="IDirect3DSurface9::LockRect",level=implement)]
fn lock(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<D3DLOCKED_RECT>,
    rect: GuestPtr<RECT>,
    flags: u32,
) -> Outcome {
    let rect = if rect.is_null() {
        None
    } else {
        match rect.read(env.cpu) {
            Ok(rect) => Some(rect),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    crate::run_service_with(env, |env| {
        lock_op(
            env,
            this.addr(),
            LockOutput::Win32(output),
            rect,
            flags,
            false,
        )
    })
}
pub(super) fn lock_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    output: LockOutput,
    rect: Option<RECT>,
    flags: u32,
    internal: bool,
) -> ServiceOutcome {
    if !internal && resources::resource(env, this).is_some_and(|r| dc::leased(env, r)) {
        return ServiceOutcome::Return(INVALID);
    }
    let retry_output = output.clone();
    if let Some(outcome) = settle(env, this, move |env| {
        lock_op(env, this, retry_output, rect, flags, internal)
    }) {
        return outcome;
    }
    if let Some((container, level)) = resources::container_level(env, this) {
        return resources::texture_lock_op(env, container, level, output, rect, flags);
    }
    let Some(r) = resources::resource(env, this) else {
        return ServiceOutcome::Return(INVALID);
    };
    let back_buffer = lockable_back_buffer(env, this, r);
    let offscreen_synced = default_offscreen(r)
        && r.storage != 0
        && (r.offscreen_shadow.is_some() || format::planar_420(r.desc.Format));
    let gpu_lock = back_buffer || r.lockable || (default_offscreen(r) && !offscreen_synced);
    let flags = if r.desc.Usage & 0x200 == 0 {
        flags & !0x2000
    } else {
        flags
    };
    let allowed_flags = 0x10 | 0x800 | 0x8000;
    if r.kind != Kind::Surface || r.lock.is_some() || flags & !allowed_flags != 0 {
        return ServiceOutcome::Return(INVALID);
    }
    if !gpu_lock && !offscreen_synced && (r.desc.Pool < 2 || r.storage == 0) {
        return ServiceOutcome::Return(INVALID);
    }
    let rectangle = match lock_rectangle_value(r.desc.Width, r.desc.Height, rect) {
        Ok(rectangle) => rectangle,
        Err(error) => return ServiceOutcome::Return(error),
    };
    if !output.writable(env) {
        return ServiceOutcome::Return(INVALID);
    }
    let id = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let selected = Lock {
        rectangle,
        flags,
        ready: !gpu_lock,
    };
    if !gpu_lock {
        let owner = r.device;
        let storage = r.storage;
        let (pitch, bits) = locked_rect(r, rectangle);
        set_lock(env, id, Some(selected));
        if let Err(code) = output.publish(env, pitch, bits) {
            set_lock(env, id, None);
            return ServiceOutcome::Return(code);
        }
        if flags & 0x10 == 0 {
            recording::invalidate_readback_destination(env, owner, storage);
        }
        #[cfg(feature = "d3d9-counters")]
        env.ext.get_mut::<State>().frames.mapped(true);
        return ServiceOutcome::Return(0);
    }
    let owner = r.device;
    let format = r.desc.Format;
    let state = env.ext.get::<State>();
    if state.sender.is_none() || state.wake.is_none() {
        return ServiceOutcome::Return(UNAVAILABLE);
    }
    let provider = state.provider;
    let surface = r.surface;
    let Some(length) = format::length(format, r.desc.Width, r.desc.Height) else {
        return ServiceOutcome::Return(INVALID);
    };
    let storage = r.storage;
    if recording::has_work(env, owner) {
        return recording::barrier(env, owner, recording::Reason::Lock, move |env| {
            lock_op(env, this, output, rect, flags, internal)
        });
    }
    let Some(CpuReadback { image, regions }) =
        surface.and_then(|id| (provider.cpu_access)(env.ext, id, rectangle))
    else {
        return ServiceOutcome::Return(INVALID);
    };
    let storage = if storage == 0 {
        let Some(storage) = alloc_storage(env, length) else {
            return ServiceOutcome::Return(OUT_OF_MEMORY);
        };
        if let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.services.objects, id)
        {
            r.storage = storage;
        }
        storage
    } else {
        storage
    };
    if env
        .vm
        .mem()
        .check_write(storage, u64::from(length))
        .is_err()
    {
        return ServiceOutcome::Return(INVALID);
    }
    let event = match retain_transfer(env, owner, id) {
        Ok(event) => event,
        Err(error) => return ServiceOutcome::Return(error),
    };
    set_lock(env, id, Some(selected));
    start(
        env,
        PendingTransfer {
            context: env.context,
            event,
            owner,
            destination: id,
            regions,
            tracked: None,
            image,
            storage,
            length,
            format,
            wide: env.is_64(),
            staged_pixels: None,
            ticket: None,
            job: None,
            result: None,
            lock_output: Some(output),
            detached: false,
            text: recording::text_source(env, id),
        },
        false,
    )
}

/// An explicit DEFAULT plain surface, not a texture level or render target.
pub(super) fn default_offscreen(r: &Resource) -> bool {
    r.kind == Kind::Surface
        && r.container.is_none()
        && r.desc.Pool == 0
        && r.desc.Usage == 0
        && r.depth.is_none()
        && r.owns_surface
        && r.surface.is_some()
}

pub(super) fn invalidate_offscreen_shadow(env: &mut ServiceEnv<'_>, id: Id) {
    if let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.services.objects, id) {
        r.offscreen_shadow = None;
    }
}

const OFFSCREEN_TILE_W: u32 = 64;
const OFFSCREEN_TILE_H: u32 = 32;
const MAX_OFFSCREEN_UPLOAD_RECTS: usize = 16;

/// Tiles covered by a native upload can use its immutable rows as the next
/// comparison source. Untouched tiles retain their original CPU backing.
pub(super) struct Shadow {
    bytes: Vec<u8>,
    tiles: Vec<Option<u8>>,
    patches: Vec<Option<Patch>>,
}

struct Patch {
    rect: Rect,
    live: usize,
    rows: adv_device::gpu::SharedRows,
}

impl From<Vec<u8>> for Shadow {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            tiles: Vec::new(),
            patches: Vec::new(),
        }
    }
}

impl Shadow {
    fn tile(&self, x: u32, y: u32, pitch: usize, bpp: usize) -> (&[u8], usize) {
        let cols = (pitch / bpp).div_ceil(OFFSCREEN_TILE_W as usize);
        let index = (y / OFFSCREEN_TILE_H) as usize * cols + (x / OFFSCREEN_TILE_W) as usize;
        if let Some(&Some(slot)) = self.tiles.get(index) {
            let patch = self.patches[slot as usize].as_ref().unwrap();
            let stride = patch.rows.staged().pitch() as usize;
            let start = (y - patch.rect.y) as usize * stride + (x - patch.rect.x) as usize * bpp;
            (&patch.rows.bytes()[start..], stride)
        } else {
            (&self.bytes[y as usize * pitch + x as usize * bpp..], pitch)
        }
    }

    /// Evict only the tiles the lock touches. A whole-tile replacement need
    /// not copy old pixels. Resolve the capacity bound after all removals.
    fn detach(&mut self, pitch: usize, bpp: usize, rect: Rect, replace: bool) {
        if self.tiles.is_empty() {
            return;
        }
        let cols = (pitch / bpp).div_ceil(OFFSCREEN_TILE_W as usize);
        for (n, x, y) in tiles(rect, cols) {
            if let Some(slot) = self.tiles[n].take() {
                let patch = self.patches[slot as usize].as_mut().unwrap();
                patch.live -= 1;
                if !replace {
                    patch.copy_tile(&mut self.bytes, pitch, bpp, x, y);
                }
            }
        }
        let tile_bytes = OFFSCREEN_TILE_W as usize * OFFSCREEN_TILE_H as usize * bpp;
        for (slot, entry) in self.patches.iter_mut().enumerate() {
            let Some(patch) = entry else { continue };
            if patch.rows.capacity() <= patch.live * tile_bytes * 2 {
                continue;
            }
            if patch.live != 0 {
                for (n, x, y) in tiles(patch.rect, cols) {
                    if self.tiles[n] == Some(slot as u8) {
                        patch.copy_tile(&mut self.bytes, pitch, bpp, x, y);
                        self.tiles[n] = None;
                    }
                }
            }
            *entry = None;
        }
    }

    /// Keep at most one upload batch of distinct mappings per surface.
    fn retain(&mut self, rect: Rect, rows: adv_device::gpu::SharedRows, pitch: usize, bpp: usize) {
        let cols = (pitch / bpp).div_ceil(OFFSCREEN_TILE_W as usize);
        let live =
            rect.w.div_ceil(OFFSCREEN_TILE_W) as usize * rect.h.div_ceil(OFFSCREEN_TILE_H) as usize;
        let slot = self
            .patches
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.patches.len());
        let patch = Patch { rect, rows, live };
        let tile_bytes = OFFSCREEN_TILE_W as usize * OFFSCREEN_TILE_H as usize * bpp;
        if slot == MAX_OFFSCREEN_UPLOAD_RECTS || patch.rows.capacity() > live * tile_bytes * 2 {
            for (_, x, y) in tiles(rect, cols) {
                patch.copy_tile(&mut self.bytes, pitch, bpp, x, y);
            }
            return;
        }
        if self.tiles.is_empty() {
            let bands = (self.bytes.len() / pitch).div_ceil(OFFSCREEN_TILE_H as usize);
            self.tiles.resize(cols * bands, None);
        }
        if slot == self.patches.len() {
            self.patches.push(None);
        }
        self.patches[slot] = Some(patch);
        for (n, _, _) in tiles(rect, cols) {
            self.tiles[n] = Some(slot as u8);
        }
    }
}

fn tiles(rect: Rect, cols: usize) -> impl Iterator<Item = (usize, u32, u32)> {
    (rect.y / OFFSCREEN_TILE_H..(rect.y + rect.h).div_ceil(OFFSCREEN_TILE_H)).flat_map(move |ty| {
        (rect.x / OFFSCREEN_TILE_W..(rect.x + rect.w).div_ceil(OFFSCREEN_TILE_W)).map(move |tx| {
            (
                ty as usize * cols + tx as usize,
                tx * OFFSCREEN_TILE_W,
                ty * OFFSCREEN_TILE_H,
            )
        })
    })
}

impl Patch {
    fn copy_tile(&self, dst: &mut [u8], pitch: usize, bpp: usize, x: u32, y: u32) {
        let width = (self.rect.x + self.rect.w - x).min(OFFSCREEN_TILE_W) as usize * bpp;
        let height = (self.rect.y + self.rect.h - y).min(OFFSCREEN_TILE_H);
        let stride = self.rows.staged().pitch() as usize;
        let src = (y - self.rect.y) as usize * stride + (x - self.rect.x) as usize * bpp;
        let start = y as usize * pitch + x as usize * bpp;
        let bytes = self.rows.bytes();
        for row in 0..height as usize {
            let from = src + row * stride;
            let to = start + row * pitch;
            dst[to..to + width].copy_from_slice(&bytes[from..from + width]);
        }
    }
}

#[inline(always)]
fn slices_equal(a: &[u8], b: &[u8]) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let len = a.len().min(b.len());
        let mut i = 0usize;
        let pa = a.as_ptr();
        let pb = b.as_ptr();
        // SAFETY: all 64-byte and 16-byte loads stay within `a` and `b`, and
        // `vld1q_u8` accepts unaligned byte pointers on AArch64.
        unsafe {
            while i + 64 <= len {
                let d0 = veorq_u8(vld1q_u8(pa.add(i)), vld1q_u8(pb.add(i)));
                let d1 = veorq_u8(vld1q_u8(pa.add(i + 16)), vld1q_u8(pb.add(i + 16)));
                let d2 = veorq_u8(vld1q_u8(pa.add(i + 32)), vld1q_u8(pb.add(i + 32)));
                let d3 = veorq_u8(vld1q_u8(pa.add(i + 48)), vld1q_u8(pb.add(i + 48)));
                let any = vorrq_u8(vorrq_u8(d0, d1), vorrq_u8(d2, d3));
                if vmaxvq_u32(vreinterpretq_u32_u8(any)) != 0 {
                    return false;
                }
                i += 64;
            }
            while i + 16 <= len {
                let d = veorq_u8(vld1q_u8(pa.add(i)), vld1q_u8(pb.add(i)));
                if vmaxvq_u32(vreinterpretq_u32_u8(d)) != 0 {
                    return false;
                }
                i += 16;
            }
        }
        a[i..] == b[i..]
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        a == b
    }
}

fn diff_dirty_rects(
    current: &[u8],
    shadow: &Shadow,
    pitch: usize,
    bytes_per_pixel: usize,
    lock_rect: Rect,
) -> Vec<Rect> {
    let rx = lock_rect.x;
    let ry = lock_rect.y;
    let rx_end = rx + lock_rect.w;
    let ry_end = ry + lock_rect.h;
    let tx0 = rx / OFFSCREEN_TILE_W;
    let tx1 = rx_end.div_ceil(OFFSCREEN_TILE_W);
    let ty0 = ry / OFFSCREEN_TILE_H;
    let ty1 = ry_end.div_ceil(OFFSCREEN_TILE_H);
    let cols = (tx1 - tx0) as usize;
    let rows = (ty1 - ty0) as usize;
    let total_tiles = cols * rows;
    // One region cell represents one upload tile. Keep the sparse set
    // even when its exact decomposition exceeds the command budget.
    use adv_gpu::region::CELL;
    let mut dirty = adv_device::surface::Region::empty(((tx1 - tx0) * CELL, (ty1 - ty0) * CELL));
    let mut dirty_count = 0usize;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for ty in ty0..ty1 {
        let y0 = (ty * OFFSCREEN_TILE_H).max(ry);
        let y1 = ((ty + 1) * OFFSCREEN_TILE_H).min(ry_end);
        for tx in tx0..tx1 {
            let x0 = (tx * OFFSCREEN_TILE_W).max(rx);
            let x1 = ((tx + 1) * OFFSCREEN_TILE_W).min(rx_end);
            let width = (x1 - x0) as usize * bytes_per_pixel;
            let start = y0 as usize * pitch + x0 as usize * bytes_per_pixel;
            let (previous, stride) = shadow.tile(x0, y0, pitch, bytes_per_pixel);
            if (0..(y1 - y0) as usize).all(|row| {
                let from = start + row * pitch;
                let old = row * stride;
                slices_equal(&current[from..from + width], &previous[old..old + width])
            }) {
                continue;
            }
            dirty.add(adv_gpu::Rect {
                x: (tx - tx0) * CELL,
                y: (ty - ty0) * CELL,
                w: CELL,
                h: CELL,
            });
            dirty_count += 1;
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x1);
            max_y = max_y.max(y1);
        }
    }

    if dirty_count == 0 {
        return Vec::new();
    }
    let bbox = Rect {
        x: min_x,
        y: min_y,
        w: max_x - min_x,
        h: max_y - min_y,
    };
    if dirty_count * 5 >= total_tiles * 3 {
        return vec![bbox];
    }

    dirty
        .parts(MAX_OFFSCREEN_UPLOAD_RECTS)
        .into_iter()
        .map(|part| {
            Rect {
                x: (tx0 + part.x / CELL) * OFFSCREEN_TILE_W,
                y: (ty0 + part.y / CELL) * OFFSCREEN_TILE_H,
                w: part.w / CELL * OFFSCREEN_TILE_W,
                h: part.h / CELL * OFFSCREEN_TILE_H,
            }
            .clipped(bbox)
        })
        .collect()
}

fn dispatch_uploads(
    env: &mut ServiceEnv<'_>,
    id: Id,
    lock: Lock,
    mut operations: Vec<Operation>,
    mut pending_shadow: Option<Shadow>,
) -> ServiceOutcome {
    while !operations.is_empty() {
        let first = operations.remove(0);
        set_lock(
            env,
            id,
            Some(Lock {
                ready: false,
                ..lock
            }),
        );
        match dispatch(env, id, first) {
            ServiceOutcome::Return(0) => {}
            ServiceOutcome::Block {
                wait,
                then,
                allow_time_skip,
            } => {
                // Leave the CPU shadow invalidated across a suspend boundary so
                // cancellation or intervening GPU writes cannot leave stale pixels.
                let outcome = ServiceOutcome::Block {
                    wait,
                    then,
                    allow_time_skip,
                };
                if operations.is_empty() {
                    return outcome;
                }
                return recording::follow(env, outcome, move |env| {
                    dispatch_uploads(env, id, lock, operations, None)
                });
            }
            other => {
                invalidate_offscreen_shadow(env, id);
                set_lock(
                    env,
                    id,
                    Some(Lock {
                        ready: true,
                        ..lock
                    }),
                );
                return other;
            }
        }
    }
    if let Some(shadow) = pending_shadow.take()
        && let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.services.objects, id)
    {
        r.offscreen_shadow = Some(shadow);
    }
    set_lock(env, id, None);
    ServiceOutcome::Return(0)
}

pub(super) fn lockable_back_buffer(env: &ServiceEnv<'_>, pointer: u32, r: &Resource) -> bool {
    if r.desc.Pool != 0 || r.desc.MultiSampleType != 0 || r.desc.MultiSampleQuality != 0 {
        return false;
    }
    match r.back_buffer {
        Some(resources::BackBuffer::Implicit) => {
            let Some(id) = com(env).identity::<Payload>(&env.services.objects, pointer.into())
            else {
                return false;
            };
            matches!(com(env).get_identity(&env.services.objects, r.device),
                Some(Payload::Device(d)) if d.chain.parameters.Flags & 1 != 0 && d.chain.is_back_buffer(id))
        }
        Some(resources::BackBuffer::Additional(_)) => r.lockable,
        None => false,
    }
}
fn lock_rectangle_value(width: u32, height: u32, rect: Option<RECT>) -> Result<Rect, u32> {
    let Some(rect) = rect else {
        return Ok(Rect {
            x: 0,
            y: 0,
            w: width,
            h: height,
        });
    };
    if rect.left < 0
        || rect.top < 0
        || rect.right <= rect.left
        || rect.bottom <= rect.top
        || rect.right as u32 > width
        || rect.bottom as u32 > height
    {
        return Err(INVALID);
    }
    Ok(Rect {
        x: rect.left as u32,
        y: rect.top as u32,
        w: (rect.right - rect.left) as u32,
        h: (rect.bottom - rect.top) as u32,
    })
}
fn locked_rect(r: &Resource, rectangle: Rect) -> (i32, u64) {
    if format::planar_420(r.desc.Format) {
        return (
            r.desc.Width as i32,
            r.storage + u64::from(rectangle.y * r.desc.Width + rectangle.x),
        );
    }
    let pitch = format::pitch(r.desc.Format, r.desc.Width).unwrap();
    let bytes = format::bytes(r.desc.Format).unwrap();
    (
        pitch as i32,
        r.storage + u64::from(rectangle.y * pitch + rectangle.x * bytes),
    )
}
fn set_lock(env: &mut ServiceEnv<'_>, resource: Id, lock: Option<Lock>) {
    let device = if let Some(Payload::Resource(r)) =
        com(env).get_identity_mut(&mut env.services.objects, resource)
    {
        r.lock = lock;
        Some(r.device)
    } else {
        None
    };
    if let Some(device) = device {
        super::targets::refresh_hot_id(env, device);
        resources::invalidate_hot_texture(env, resource);
    }
}
#[win32(d3d9,name="IDirect3DSurface9::UnlockRect",level=implement)]
pub(super) fn unlock(env: &mut Env<'_>, this: GuestPtr<()>) -> Outcome {
    crate::run_service_with(env, |env| unlock_op(env, this.addr()))
}
pub(super) fn unlock_op(env: &mut ServiceEnv<'_>, this: u32) -> ServiceOutcome {
    if resources::resource(env, this).is_some_and(|r| dc::leased(env, r)) {
        return ServiceOutcome::Return(INVALID);
    }
    unlock_internal(env, this)
}

fn planar_pixels(
    mem: &dyn GuestMem,
    scratch: &mut Vec<u8>,
    address: u64,
    format: u32,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let len = format::length(format, width, height)? as usize;
    // Adjacent guest planes can span several host allocations.
    let bytes = if let Some(bytes) = mem.shared_bytes(address, len) {
        bytes
    } else {
        scratch.resize(len, 0);
        mem.read(address, scratch).ok()?;
        scratch.as_slice()
    };
    crate::dshow::yuv420_to_bgra(format, width, height, bytes).ok()
}

pub(super) fn unlock_internal(env: &mut ServiceEnv<'_>, this: u32) -> ServiceOutcome {
    if let Some((container, level)) = resources::container_level(env, this) {
        return resources::texture_unlock_internal(env, container, level);
    }
    let Some(r) = resources::resource(env, this) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(lock) = r.lock.filter(|lock| lock.ready) else {
        return ServiceOutcome::Return(INVALID);
    };
    if r.kind != Kind::Surface {
        return ServiceOutcome::Return(INVALID);
    }
    let id = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    if r.desc.Pool >= 2 || lock.flags & 0x10 != 0 {
        if lock.flags & 0x10 != 0
            && default_offscreen(r)
            && r.storage != 0
            && r.offscreen_shadow.is_some()
            && let Some(pitch) = format::pitch(r.desc.Format, r.desc.Width)
            && let Some(bpp) = format::bytes(r.desc.Format)
        {
            let rect = lock.rectangle;
            let row_bytes = (rect.w * bpp) as usize;
            let x_off = (rect.x * bpp) as usize;
            let pitch = pitch as usize;
            let storage = r.storage;
            let Some(Payload::Resource(r)) =
                com(env).get_identity_mut(&mut env.services.objects, id)
            else {
                unreachable!()
            };
            let shadow = r.offscreen_shadow.as_mut().unwrap();
            shadow.detach(pitch, bpp as usize, rect, false);
            let restore: Vec<(u64, Vec<u8>)> = (rect.y..rect.y + rect.h)
                .filter_map(|y| {
                    let off = y as usize * pitch + x_off;
                    let expected = &shadow.bytes[off..off + row_bytes];
                    let addr = storage + off as u64;
                    let differs = match env.vm.mem().shared_bytes(addr, row_bytes) {
                        Some(actual) => actual != expected,
                        None => true,
                    };
                    differs.then(|| (addr, expected.to_vec()))
                })
                .collect();
            for (addr, bytes) in restore {
                if env.vm.mem_mut().write(addr, &bytes).is_err() {
                    invalidate_offscreen_shadow(env, id);
                    break;
                }
            }
        }
        set_lock(env, id, None);
        return ServiceOutcome::Return(0);
    }
    let is_offscreen = default_offscreen(r);
    if !lockable_back_buffer(env, this, r) && !r.lockable && !is_offscreen {
        return ServiceOutcome::Return(INVALID);
    }
    let provider = env.ext.get::<State>().provider;
    let surface = r.surface;
    let width = r.desc.Width;
    let height = r.desc.Height;
    let storage_base = r.storage;
    // Planar locks expose the original contiguous luma and chroma planes. Only the
    // image sampled by StretchRect needs conversion to the GPU target format.
    if format::planar_420(r.desc.Format) {
        let planar = r.desc.Format;
        let Some(target) =
            surface.and_then(|sid| (provider.gpu_access)(env, sid, None, Access::Write))
        else {
            return ServiceOutcome::Return(INVALID);
        };
        let state = env.ext.get_mut::<State>();
        let Some(pixels) = planar_pixels(
            env.vm.mem(),
            &mut state.upload_scratch,
            storage_base,
            planar,
            width,
            height,
        ) else {
            return ServiceOutcome::Return(INVALID);
        };
        let key = UploadKey::Admission(state.admit_upload());
        return dispatch_uploads(
            env,
            id,
            lock,
            vec![Operation::Upload {
                resource: id,
                level: None,
                rectangle: full(&target.image),
                target,
                pixels: Pixels::Host(Arc::new(pixels), key),
                pitch: width * 4,
                guest: None,
            }],
            None,
        );
    }
    let pitch = format::pitch(r.desc.Format, width).unwrap();
    let bytes_per_pixel = format::bytes(r.desc.Format).unwrap();
    let row = format::pitch(r.desc.Format, lock.rectangle.w).unwrap();
    let size = (lock.rectangle.h - 1) * pitch + row;
    let (_, address) = locked_rect(r, lock.rectangle);
    let format = r.desc.Format;
    if env.vm.mem().check_read(address, u64::from(size)).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let mut pending_shadow = None;
    if is_offscreen && storage_base != 0 {
        let full_len = (height * pitch) as usize;
        let full_rect = Rect {
            x: 0,
            y: 0,
            w: width,
            h: height,
        };
        let existing_shadow = match com(env).get_identity_mut(&mut env.services.objects, id) {
            Some(Payload::Resource(r)) => r.offscreen_shadow.take(),
            _ => None,
        };
        if let Some(mut shadow) = existing_shadow.filter(|s| s.bytes.len() == full_len)
            && env
                .vm
                .mem()
                .check_read(storage_base, full_len as u64)
                .is_ok()
        {
            let mut owned_current = Vec::new();
            let current: &[u8] =
                if let Some(shared) = env.vm.mem().shared_bytes(storage_base, full_len) {
                    shared
                } else {
                    owned_current.resize(full_len, 0);
                    if env.vm.mem().read(storage_base, &mut owned_current).is_err() {
                        return ServiceOutcome::Return(INVALID);
                    }
                    &owned_current
                };
            let dirty_rects = diff_dirty_rects(
                current,
                &shadow,
                pitch as usize,
                bytes_per_pixel as usize,
                lock.rectangle,
            );
            if dirty_rects.is_empty() {
                if let Some(Payload::Resource(r)) =
                    com(env).get_identity_mut(&mut env.services.objects, id)
                {
                    r.offscreen_shadow = Some(shadow);
                }
                set_lock(env, id, None);
                return ServiceOutcome::Return(0);
            }
            // Resolve writes before borrowing guest memory for all copies. No
            // callback can remap the guest window while the rows are borrowed.
            let mut targets = Vec::with_capacity(dirty_rects.len());
            for rect in dirty_rects {
                let Some(target) = surface
                    .and_then(|sid| (provider.gpu_access)(env, sid, Some(rect), Access::Write))
                else {
                    return ServiceOutcome::Return(INVALID);
                };
                targets.push((rect, target));
            }
            let current = if owned_current.is_empty() {
                let Some(current) = env.vm.mem().shared_bytes(storage_base, full_len) else {
                    return ServiceOutcome::Return(INVALID);
                };
                current
            } else {
                &owned_current
            };
            let state = env.ext.get_mut::<State>();
            let Some(gpu) = state.gpu.as_mut() else {
                return ServiceOutcome::Return(UNAVAILABLE);
            };
            let native = format::texel(format);
            let mut operations = Vec::with_capacity(targets.len());
            for (rect, target) in targets {
                let start = rect.y * pitch + rect.x * bytes_per_pixel;
                let rect_addr = storage_base + u64::from(start);
                let guest = format::plane(format, rect_addr, pitch, (rect.w, rect.h));
                let row = rect.w * bytes_per_pixel;
                let whole_tiles = rect.x.is_multiple_of(OFFSCREEN_TILE_W)
                    && rect.y.is_multiple_of(OFFSCREEN_TILE_H)
                    && (rect.w.is_multiple_of(OFFSCREEN_TILE_W) || rect.x + rect.w == width)
                    && (rect.h.is_multiple_of(OFFSCREEN_TILE_H) || rect.y + rect.h == height);
                shadow.detach(pitch as usize, bytes_per_pixel as usize, rect, whole_tiles);
                let (pixels, upload_pitch) =
                    if whole_tiles && native == Some(target.image.texel_format()) {
                        let rows = match gpu.stage_shared_rows(
                            row,
                            rect.h,
                            &current[start as usize..],
                            pitch as usize,
                        ) {
                            Ok(rows) => rows,
                            Err(error) => return gpu_error(error),
                        };
                        let staged = rows.staged().clone();
                        shadow.retain(rect, rows, pitch as usize, bytes_per_pixel as usize);
                        state.upload_admission += 1;
                        (
                            Pixels::Staged(staged, UploadKey::Admission(state.upload_admission)),
                            row,
                        )
                    } else {
                        for y in 0..rect.h {
                            let begin = (start + y * pitch) as usize;
                            let range = begin..begin + row as usize;
                            shadow.bytes[range.clone()].copy_from_slice(&current[range]);
                        }
                        let Some(snapshot) = format::snapshot_with_hash(
                            env.vm.mem(),
                            gpu,
                            &mut state.upload_admission,
                            &mut state.upload_scratch,
                            (format, rect_addr, pitch),
                            (rect.w, rect.h),
                            (&target.image, rect),
                            false,
                        ) else {
                            return ServiceOutcome::Return(INVALID);
                        };
                        snapshot
                    };
                operations.push(Operation::Upload {
                    resource: id,
                    level: None,
                    target,
                    pixels,
                    pitch: upload_pitch,
                    rectangle: rect,
                    guest,
                });
            }
            let count = operations.len();
            let outcome = dispatch_uploads(env, id, lock, operations, Some(shadow));
            if matches!(outcome, ServiceOutcome::Return(0)) {
                recording::hand_off_upload(env, id, count);
            }
            return outcome;
        } else if lock.rectangle == full_rect
            && env
                .vm
                .mem()
                .check_read(storage_base, full_len as u64)
                .is_ok()
        {
            let mut shadow = vec![0u8; full_len];
            if env.vm.mem().read(storage_base, &mut shadow).is_ok() {
                pending_shadow = Some(shadow.into());
            }
        }
    }
    let Some(target) =
        surface.and_then(|id| (provider.gpu_access)(env, id, Some(lock.rectangle), Access::Write))
    else {
        return ServiceOutcome::Return(INVALID);
    };
    let state = env.ext.get_mut::<State>();
    let Some(gpu) = state.gpu.as_mut() else {
        return ServiceOutcome::Return(UNAVAILABLE);
    };
    let guest = format::plane(format, address, pitch, (lock.rectangle.w, lock.rectangle.h));
    let Some((pixels, pitch)) = format::snapshot(
        env.vm.mem(),
        gpu,
        &mut state.upload_admission,
        &mut state.upload_scratch,
        (format, address, pitch),
        (lock.rectangle.w, lock.rectangle.h),
        (&target.image, lock.rectangle),
    ) else {
        return ServiceOutcome::Return(INVALID);
    };
    dispatch_uploads(
        env,
        id,
        lock,
        vec![Operation::Upload {
            resource: id,
            level: None,
            target,
            pixels,
            pitch,
            rectangle: lock.rectangle,
            guest,
        }],
        pending_shadow,
    )
}

/// Surface upload retries reserve the existing lock. Failure leaves it usable
/// for retry; cancellation of its guest continuation releases the reservation.
pub(super) fn upload_failed(env: &mut ServiceEnv<'_>, operation: &Operation, cancelled: bool) {
    recording::cancel(env, operation);
    if let Operation::Upload {
        resource, level, ..
    } = operation
    {
        if let Some(Payload::Resource(r)) =
            com(env).get_identity_mut(&mut env.services.objects, *resource)
        {
            if let Some(level) = level {
                if let Some(selected) = r.levels.get_mut(*level as usize) {
                    selected.mark_all();
                    if cancelled {
                        selected.lock = None;
                    } else if let Some(lock) = &mut selected.lock {
                        lock.ready = true;
                    }
                }
            } else if cancelled {
                r.lock = None;
                r.offscreen_shadow = None;
            } else {
                r.offscreen_shadow = None;
                if let Some(lock) = &mut r.lock {
                    lock.ready = true;
                }
            }
        }
        resources::invalidate_hot_texture(env, *resource);
    }
}
#[win32(d3d9,name="IDirect3DDevice9::GetRenderTargetData",level=implement)]
pub(super) fn transfer_detached(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<()>,
    destination: GuestPtr<()>,
) -> Outcome {
    crate::run_service_with(env, |env| {
        read_target(env, this.addr(), source.addr(), destination.addr())
    })
}
pub(super) fn read_target(
    env: &mut ServiceEnv<'_>,
    this: u32,
    source: u32,
    destination: u32,
) -> ServiceOutcome {
    if let Some(outcome) = settle(env, destination, move |env| {
        read_target(env, this, source, destination)
    }) {
        return outcome;
    }
    let Some(owner) = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .filter(|_| device(env, this).is_some())
    else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(src) = resources::resource(env, source) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(dst) = resources::resource(env, destination) else {
        return ServiceOutcome::Return(INVALID);
    };
    if src.device != owner
        || dst.device != owner
        || src.kind != Kind::Surface
        || dst.kind != Kind::Surface
        || src.desc.Pool != 0
        || src.desc.Usage & 1 == 0
        || dst.desc.Pool != 2
        || dc::leased(env, src)
        || resources::locked(env, dst)
        || src.desc.Width != dst.desc.Width
        || src.desc.Height != dst.desc.Height
        || src.desc.Format != dst.desc.Format
    {
        return ServiceOutcome::Return(INVALID);
    }
    let format = dst.desc.Format;
    let detach = dst.container.is_none();
    let Some(length) = format::length(format, dst.desc.Width, dst.desc.Height) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(storage) = resources::storage(env, dst) else {
        return ServiceOutcome::Return(INVALID);
    };
    let surface = src.surface;
    let id = com(env)
        .identity::<Payload>(&env.services.objects, source.into())
        .unwrap();
    recording::trace::readback(env, id);
    if detach
        && !crate::text::on_ext(env.ext)
        && let Some((rows, _)) = recording::pending_upload(env, owner, id, None)
        && rows.bytes().len() == length as usize
        && let Some(dst) = env.vm.mem_mut().writable_bytes(storage, length as usize)
    {
        if format::alpha_mode(format) == adv_device::gpu::AlphaMode::Opaque {
            for (out, &[b, g, r, _]) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(rows.bytes().as_chunks::<4>().0)
            {
                *out = [b, g, r, 255];
            }
        } else {
            dst.copy_from_slice(rows.bytes());
        }
        recording::invalidate_readback_destination(env, owner, storage);
        return ServiceOutcome::Return(0);
    }
    if recording::observes(env, owner, id) {
        return recording::barrier(env, owner, recording::Reason::Readback, move |env| {
            read_target(env, this, source, destination)
        });
    }
    let provider = env.ext.get::<State>().provider;
    let Some(image) = surface
        .and_then(|id| (provider.gpu_access)(env, id, None, Access::Read))
        .map(|t| t.image)
    else {
        return ServiceOutcome::Return(INVALID);
    };
    enqueue_readback(
        env,
        owner,
        image,
        Some(id),
        destination,
        storage,
        length,
        format,
        detach,
    )
}

#[allow(clippy::too_many_arguments)]
fn enqueue_readback(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    image: adv_device::gpu::Image,
    source: Option<Id>,
    destination_ptr: u32,
    storage: u64,
    length: u32,
    format: u32,
    detach: bool,
) -> ServiceOutcome {
    let state = env.ext.get::<State>();
    if state.sender.is_none() || state.wake.is_none() {
        return ServiceOutcome::Return(UNAVAILABLE);
    }
    if env
        .vm
        .mem()
        .check_write(storage, u64::from(length))
        .is_err()
    {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = destination_ptr;
    let destination = com(env)
        .identity::<Payload>(&env.services.objects, destination_ptr.into())
        .unwrap();
    let destination = resources::binding_owner(env, destination);
    let event = match retain_transfer(env, owner, destination) {
        Ok(event) => event,
        Err(error) => return ServiceOutcome::Return(error),
    };
    let regions = if let Some(source) = source {
        recording::readback_regions(env, owner, source, pointer, storage, event, &image)
    } else {
        recording::invalidate_readback_destination(env, owner, storage);
        vec![full(&image)]
    };
    let tracked = source.map(|_| image.id());
    let text = source.and_then(|source| recording::text_source(env, source));
    let transfer = PendingTransfer {
        context: env.context,
        event,
        owner,
        destination,
        image,
        regions,
        tracked,
        storage,
        length,
        format,
        wide: env.is_64(),
        staged_pixels: None,
        ticket: None,
        job: None,
        result: None,
        lock_output: None,
        detached: false,
        text,
    };
    start(env, transfer, detach)
}
/// Wait for a detached readback into `pointer`'s resource, then retry.
pub(super) fn settle(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    retry: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> Option<ServiceOutcome> {
    let state = env.ext.try_get::<State>()?;
    if state.transfers.iter().all(|t| !t.detached) {
        return None;
    }
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    let id = resources::binding_owner(env, id);
    loop {
        let pos = env
            .ext
            .get::<State>()
            .transfers
            .iter()
            .position(|t| t.detached && t.destination == id)?;
        if env.is_64()
            && env.ext.get::<State>().transfers[pos]
                .staged_pixels
                .is_some()
        {
            let mut transfer = env.ext.get_mut::<State>().transfers.swap_remove(pos);
            if let Some(pixels) = transfer.staged_pixels.take()
                && transfer.result == Some(0)
            {
                let res = publish_pixels(env, &transfer, std::borrow::Cow::Owned(pixels));
                transfer.result = Some(res);
            }
            cleanup(env, transfer);
            continue;
        }
        let event = env.ext.get::<State>().transfers[pos].event;
        // Completion closes the transfer's own handle; this alias keeps the
        // event alive for the waiter.
        let handle = env.services.objects.duplicate(event)?;
        return Some(ServiceOutcome::block(
            Wait::Object {
                handle,
                deadline: None,
            },
            move |env, _| {
                env.services.objects.close(handle);
                retry(env)
            },
        ));
    }
}
fn retain_transfer(env: &mut ServiceEnv<'_>, owner: Id, destination: Id) -> Result<u32, u32> {
    if !com(env).retain_internal(&mut env.services.objects, owner) {
        return Err(OUT_OF_MEMORY);
    }
    if !com(env).retain_internal(&mut env.services.objects, destination) {
        let _ = com(env).release_internal(&mut env.services.objects, owner);
        return Err(OUT_OF_MEMORY);
    }
    let event = env.services.objects.insert(Object::Event {
        manual_reset: true,
        signaled: false,
    });
    if event == 0 {
        for id in [destination, owner] {
            let _ = com(env).release_internal(&mut env.services.objects, id);
        }
        return Err(OUT_OF_MEMORY);
    }
    Ok(event)
}
fn full(image: &Image) -> Rect {
    Rect {
        x: 0,
        y: 0,
        w: image.width(),
        h: image.height(),
    }
}

fn start(env: &mut ServiceEnv<'_>, mut transfer: PendingTransfer, detach: bool) -> ServiceOutcome {
    if transfer.regions.is_empty() {
        transfer.result = Some(0);
        cleanup(env, transfer);
        return ServiceOutcome::Return(0);
    }
    // Even a blocking call orders its copy before another guest thread runs.
    if advance(env, &mut transfer) {
        env.services.set_event(transfer.event);
    } else if transfer.ticket.is_none() {
        let gpu = env.ext.get_mut::<State>().gpu.as_mut().unwrap();
        match gpu.snapshot_readback_regions(&transfer.image, &transfer.regions) {
            Ok(image) => transfer.image = image,
            Err(_) => {
                transfer.result = Some(DEVICE_LOST);
                env.services.set_event(transfer.event);
            }
        }
    } else if detach {
        transfer.detached = true;
        env.ext.get_mut::<State>().transfers.push(transfer);
        return ServiceOutcome::Return(0);
    }
    let event = transfer.event;
    env.ext.get_mut::<State>().transfers.push(transfer);
    ServiceOutcome::block(
        Wait::Object {
            handle: event,
            deadline: None,
        },
        move |env, _| {
            let index = env
                .ext
                .get::<State>()
                .transfers
                .iter()
                .position(|p| p.event == event)
                .expect("owned map wait");
            let mut transfer = env.ext.get_mut::<State>().transfers.swap_remove(index);
            let mut result = transfer
                .result
                .expect("readback signals only on typed completion");
            if let Some(pixels) = transfer.staged_pixels.take()
                && result == 0
            {
                result = publish_pixels(env, &transfer, std::borrow::Cow::Owned(pixels));
                transfer.result = Some(result);
            }
            if let Some(output) = transfer.lock_output.clone() {
                result = publish_lock(env, transfer.destination, output, result);
                // Published locks belong to the Resource. Failed or cancelled
                // unpublished locks are still cleared by cleanup below.
                if result == 0 {
                    transfer.lock_output = None;
                }
            }
            cleanup(env, transfer);
            ServiceOutcome::Return(result)
        },
    )
}
fn publish_lock(env: &mut ServiceEnv<'_>, resource: Id, output: LockOutput, result: u32) -> u32 {
    if result != 0 {
        return result;
    }
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, resource) else {
        return INVALID;
    };
    let Some(lock) = r.lock else {
        return INVALID;
    };
    let (pitch, bits) = locked_rect(r, lock.rectangle);
    set_lock(
        env,
        resource,
        Some(Lock {
            ready: true,
            ..lock
        }),
    );
    if let Err(code) = output.publish(env, pitch, bits) {
        set_lock(env, resource, None);
        return code;
    }
    #[cfg(feature = "d3d9-counters")]
    env.ext.get_mut::<State>().frames.mapped(false);
    0
}
fn cleanup(env: &mut ServiceEnv<'_>, transfer: PendingTransfer) {
    if transfer.result.is_none()
        && let Some(ticket) = &transfer.ticket
    {
        ticket.cancel();
    }
    if let Some(slot) = transfer.tracked {
        recording::complete_readback(
            env,
            transfer.owner,
            slot,
            transfer.event,
            transfer.result == Some(0),
        );
    }
    release_transfer(
        env,
        transfer.event,
        transfer.destination,
        transfer.owner,
        transfer.lock_output.is_some(),
    );
}
fn release_transfer(
    env: &mut ServiceEnv<'_>,
    event: u32,
    destination: Id,
    owner: Id,
    unpublished_lock: bool,
) {
    if unpublished_lock {
        set_lock(env, destination, None);
    }
    env.services.objects.close(event);
    for id in [destination, owner] {
        if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id) {
            destroy(env, dead);
        }
    }
}
pub(super) fn abandon_thread(env: &mut ServiceEnv<'_>) {
    let context = env.context;
    let cancelled: Vec<_> = env
        .ext
        .get_mut::<State>()
        .transfers
        .extract_if(.., |transfer| {
            !transfer.detached && transfer.context == context
        })
        .collect();
    for transfer in cancelled {
        cleanup(env, transfer);
    }
}
pub(super) fn cancel_pending(env: &mut ServiceEnv<'_>) {
    for transfer in std::mem::take(&mut env.ext.get_mut::<State>().transfers) {
        cleanup(env, transfer);
    }
}
pub(super) fn pump(env: &mut ServiceEnv<'_>, ended: impl Fn(u32) -> bool) -> bool {
    let transfers = std::mem::take(&mut env.ext.get_mut::<State>().transfers);
    let mut progress = false;
    for mut transfer in transfers {
        // A detached readback outlives its calling thread; the copy belongs
        // to the destination surface.
        if !transfer.detached && ended(transfer.context) {
            cleanup(env, transfer);
            continue;
        }
        if transfer.result.is_none() && advance(env, &mut transfer) {
            env.services.set_event(transfer.event);
            progress = true;
            if transfer.detached && transfer.staged_pixels.is_none() {
                cleanup(env, transfer);
                continue;
            }
        }
        env.ext.get_mut::<State>().transfers.push(transfer);
    }
    progress
}

/// Start, submit and poll one readback; true once it has a result.
fn advance(env: &mut ServiceEnv<'_>, transfer: &mut PendingTransfer) -> bool {
    if transfer.ticket.is_none() {
        let wake = env.ext.get::<State>().wake.clone();
        let mut gpu = env
            .ext
            .get_mut::<State>()
            .gpu
            .take()
            .expect("installed readback GPU");
        let result = gpu.readback_regions(&transfer.image, &transfer.regions, wake);
        env.ext.get_mut::<State>().gpu = Some(gpu);
        match result {
            Ok(mut ticket) => {
                env.ext.get_mut::<State>().frames.readback_bytes += transfer
                    .regions
                    .iter()
                    .map(|r| u64::from(r.w) * u64::from(r.h) * 4)
                    .sum::<u64>();
                let format = transfer.format;
                if !ticket.native_bgra()
                    || !matches!(
                        format::texel(format),
                        Some(
                            adv_device::gpu::TexelFormat::Bgra8
                                | adv_device::gpu::TexelFormat::Bgrx8
                        )
                    )
                {
                    let job = ticket
                        .take_completion_job_with(move |pixels| {
                            format::readback(format, pixels)
                                .ok_or_else(|| Error::Invalid("invalid readback pixels".into()))
                        })
                        .unwrap();
                    transfer.job = Some(Task::new(job).finish_on_shutdown().without_wake());
                }
                transfer.ticket = Some(ticket);
            }
            Err(Error::Busy) => {}
            Err(_) => transfer.result = Some(DEVICE_LOST),
        }
    }
    // Transfer::finish wakes the owner after publishing the mapping. Leave
    // the shared worker available to other tasks until that notification.
    if transfer.ticket.as_ref().is_some_and(|t| !t.copy_finished()) {
        return false;
    }
    if let Some(job) = transfer.job.take() {
        let sender = env.ext.get::<State>().sender.clone().unwrap();
        match sender.borrow_mut().try_submit(Priority::Urgent, job) {
            Ok(_) => {}
            Err(TrySendError::Full(job)) => transfer.job = Some(job),
            Err(TrySendError::Disconnected(_)) => {
                transfer.ticket.as_ref().unwrap().cancel();
                transfer.result = Some(DEVICE_LOST);
            }
        }
    }
    if transfer.result.is_none()
        && let Some(ticket) = &transfer.ticket
    {
        if transfer.wide && !env.is_64() {
            if let Some(result) = ticket.poll_with(|pixels| pixels.into_owned()) {
                match result {
                    Ok(pixels) => {
                        transfer.staged_pixels = Some(pixels);
                        transfer.result = Some(0);
                    }
                    Err(_) => transfer.result = Some(DEVICE_LOST),
                }
            }
        } else if let Some(result) =
            ticket.poll_with(|pixels| publish_pixels(env, transfer, pixels))
        {
            transfer.result = Some(result.unwrap_or(DEVICE_LOST));
        }
    }
    transfer.result.is_some()
}

fn publish_pixels(
    env: &mut ServiceEnv<'_>,
    transfer: &PendingTransfer,
    pixels: std::borrow::Cow<'_, [u8]>,
) -> u32 {
    let bytes = format::bytes(transfer.format).unwrap();
    let pitch = transfer.image.width() * bytes;
    let expected: u32 = transfer.regions.iter().map(|r| r.w * r.h * bytes).sum();
    if pixels.len() != expected as usize {
        return DEVICE_LOST;
    }
    // Another guest context can change protection while the wait is parked.
    if env
        .vm
        .mem()
        .check_write(transfer.storage, u64::from(transfer.length))
        .is_err()
    {
        return INVALID;
    }
    // Keep the checked destination borrowed across all the packed regions.
    // Shared or watched storage still needs the backend's individual writes.
    let mut input = pixels.as_ref();
    let rows = transfer.regions.iter().flat_map(|r| {
        let (region, rest) = input.split_at((r.w * r.h * bytes) as usize);
        input = rest;
        let start = (r.y * pitch + r.x * bytes) as usize;
        let row_bytes = if r.w * bytes == pitch {
            region.len()
        } else {
            (r.w * bytes) as usize
        };
        region
            .chunks_exact(row_bytes)
            .enumerate()
            .map(move |(y, row)| (start + y * pitch as usize, row))
    });
    if let Some(dst) = env
        .vm
        .mem_mut()
        .writable_bytes(transfer.storage, transfer.length as usize)
    {
        for (offset, row) in rows {
            dst[offset..offset + row.len()].copy_from_slice(row);
        }
    } else {
        for (offset, row) in rows {
            if env
                .vm
                .mem_mut()
                .write(transfer.storage + offset as u64, row)
                .is_err()
            {
                return INVALID;
            }
        }
    }
    if transfer.regions.len() == 1
        && transfer.regions[0] == full(&transfer.image)
        && pixels.len() == transfer.length as usize
        && let Some(Payload::Resource(r)) =
            com(env).get_identity_mut(&mut env.services.objects, transfer.destination)
        && default_offscreen(r)
    {
        r.offscreen_shadow = Some(pixels.into_owned().into());
    }
    if let Some((noter, source)) = transfer.text
        && let Ok(bits) = u32::try_from(transfer.storage)
    {
        let plane = adv_machine::text_records::Plane {
            bits,
            stride: pitch as i32,
            bpp: bytes * 8,
            origin: [0, 0],
            size: [transfer.image.width(), transfer.image.height()].map(|v| v as i32),
        };
        let (destination, source) = (
            adv_machine::text_records::Store::Memory(plane),
            crate::text::resource(source),
        );
        let map = Some(adv_machine::text_records::Map::offset(0, 0));
        for &rect in &transfer.regions {
            let readback = adv_machine::text_records::MoveKind::Readback;
            noter.moved(env.ext, readback, destination, rect, source, map);
        }
    }
    0
}

#[cfg(test)]
mod tests;

#[win32(d3d9, name = "IDirect3DDevice9::GetFrontBufferData", level = implement)]
pub(super) fn front(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    chain: u32,
    destination: GuestPtr<()>,
) -> Outcome {
    crate::run_service_with(env, |env| {
        if chain != 0 {
            return ServiceOutcome::Return(INVALID);
        }
        let Some(owner) = com(env)
            .identity::<Payload>(&env.services.objects, this.addr().into())
            .filter(|_| device(env, this.addr()).is_some())
        else {
            return ServiceOutcome::Return(INVALID);
        };
        front_target(
            env,
            owner,
            swapchain::SwapTarget::Implicit,
            destination.addr(),
        )
    })
}

pub(super) fn front_target(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    target: swapchain::SwapTarget,
    destination: u32,
) -> ServiceOutcome {
    if let Some(outcome) = settle(env, destination, move |env| {
        front_target(env, owner, target, destination)
    }) {
        return outcome;
    }
    if matches!(
        com(env).get_identity(&env.services.objects, owner),
        Some(Payload::Device(_))
    ) {
        return recording::barrier(env, owner, recording::Reason::Readback, move |env| {
            read_front_target(env, owner, target, destination)
        });
    }
    ServiceOutcome::Return(INVALID)
}

fn read_front_target(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    target: swapchain::SwapTarget,
    destination: u32,
) -> ServiceOutcome {
    let Some(chain) = swapchain::chain(env, owner, target) else {
        return ServiceOutcome::Return(INVALID);
    };
    let (submitted, initial, back) = (chain.submitted, chain.surface, chain.back_buffer);
    if let Some(back) = back {
        recording::trace::readback(env, back);
    }
    let Some(dst) = resources::resource(env, destination) else {
        return ServiceOutcome::Return(INVALID);
    };
    if dst.device != owner
        || dst.kind != Kind::Surface
        || dst.desc.Pool != 2
        || dst.desc.Format != 21
        || resources::locked(env, dst)
    {
        return ServiceOutcome::Return(INVALID);
    }
    let format = dst.desc.Format;
    let detach = dst.container.is_none();
    let (dst_width, dst_height) = (dst.desc.Width, dst.desc.Height);
    let Some(length) = format::length(format, dst_width, dst_height) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(storage) = resources::storage(env, dst) else {
        return ServiceOutcome::Return(INVALID);
    };
    let provider = env.ext.get::<State>().provider;
    let image = if let Some(id) = submitted {
        match (provider.front_image)(env.ext, id) {
            Ok(image) => image,
            Err(error) => return gpu_error(Error::Device(error)),
        }
    } else {
        // Before the first Present there is no published swap image to resolve.
        let Some(target) = (provider.gpu_access)(env, initial, None, Access::Read) else {
            return ServiceOutcome::Return(INVALID);
        };
        target.image
    };
    if (dst_width, dst_height) != (image.width(), image.height()) {
        let (display_w, display_h, _) = (provider.display)(env.ext);
        if (dst_width, dst_height) == (display_w, display_h) {
            adv_abi::warn_unavailable_service(
                env,
                "IDirect3DDevice9::GetFrontBufferData",
                "desktop-sized front-buffer capture outside the device surface is unavailable",
            );
        }
        return ServiceOutcome::Return(INVALID);
    }
    enqueue_readback(
        env,
        owner,
        image,
        None,
        destination,
        storage,
        length,
        format,
        detach,
    )
}
