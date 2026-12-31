//! Resolve guest resources to typed GPU commands and order staging transfers.
use super::*;

mod draw;
pub(in crate::d3d11) use draw::{BufferCaptures, ShaderVariants};
mod gamma;
mod queries;
use crate::d3d11::{
    desc::{Bind, Texture, Usage},
    recording::{Boundary, Command, Effects, Recording, ResourceKey},
    resource::{self, Backing},
};
use adv_abi::types::D3D11_BOX;
use adv_cpu::GuestMem;
use adv_device::{
    gpu::{BufferRange, BufferWindow, Gpu, ModernTransfer, TransferBuffer, UniformWindow},
    surface::{Access, Rect, Region},
};
use adv_gpu::{
    Buffer, Extent, ImageView,
    resource::{BufferDesc, BufferUsage, Memory},
};
use adv_machine::{
    Ext, Object as WaitObject, ServiceContinuation, ServiceEnv, ServiceOutcome, Wait,
    text_records::{Map, MoveKind, Plane, Store},
};
pub(super) use draw::{
    dispatch, dispatch_args, dispatch_indirect, dispatch_indirect_args, draw, draw_args, draw_auto,
    draw_auto_args, draw_indexed, draw_indexed_args, draw_indexed_indirect,
    draw_indexed_indirect_args, draw_indexed_instanced, draw_indexed_instanced_args, draw_indirect,
    draw_indirect_args, draw_instanced, draw_instanced_args,
};
pub(super) use queries::{
    begin_query, begin_query_args, end_query, end_query_args, get_data, get_data_args,
};
use std::sync::{Arc, mpsc::TryRecvError};

pub(super) struct Execution {
    gpu: Gpu,
    pub(super) wake: Option<adv_sync::WakeEvent>,
    events: Vec<(u32, std::sync::mpsc::Receiver<()>)>,
    present_waits: Vec<PresentWait>,
    pub(super) recording: Recording,
    active_queries: BTreeMap<(u64, u64), u32>,
    zero_constants: Option<UniformWindow>,
    readback_pool: Vec<Buffer>,
    present_target: Option<adv_device::gpu::Target>,
    present_surface: Option<(u32, u32)>,
    present_gamma: Option<u64>,
    gamma: Option<(u64, gamma::Pass)>,
    verify_frames: bool,
    other_presentations: Option<u64>,
    #[cfg(feature = "d3d9-counters")]
    variants: std::cell::Cell<VariantCounters>,
    #[cfg(feature = "d3d9-counters")]
    captures: std::cell::Cell<CaptureCounters>,
    #[cfg(feature = "d3d9-counters")]
    initial_creations: adv_gpu::queue::ResourceCreations,
    #[cfg(feature = "d3d9-counters")]
    initial_descriptor_work: (u64, u64, u64),
}

impl Execution {
    #[cfg(test)]
    pub(super) fn gpu_stats(&self) -> adv_device::gpu::Stats {
        self.gpu.stats()
    }

    pub(super) fn new(gpu: Gpu) -> Self {
        Self {
            #[cfg(feature = "d3d9-counters")]
            initial_creations: gpu.device().resource_creations(),
            #[cfg(feature = "d3d9-counters")]
            initial_descriptor_work: gpu.device().descriptor_work(),
            gpu,
            wake: None,
            events: Vec::new(),
            present_waits: Vec::new(),
            recording: Recording::default(),
            active_queries: BTreeMap::new(),
            zero_constants: None,
            readback_pool: Vec::new(),
            present_target: None,
            present_surface: None,
            present_gamma: None,
            gamma: None,
            verify_frames: std::env::var("ADV_VERIFY_FRAMES").as_deref() == Ok("1"),
            other_presentations: None,
            #[cfg(feature = "d3d9-counters")]
            variants: Default::default(),
            #[cfg(feature = "d3d9-counters")]
            captures: Default::default(),
        }
    }

    #[cfg(feature = "d3d9-counters")]
    fn variant_counts(&self, hit: bool) {
        let mut counts = self.variants.get();
        if hit {
            counts.hits += 1;
        } else {
            counts.misses += 1;
            counts.last_miss_frame = self.recording.counters.presents + 1;
        }
        self.variants.set(counts);
    }

    #[cfg(feature = "d3d9-counters")]
    fn count_capture_bytes(&self, bytes: u64) {
        let mut counts = self.captures.get();
        counts.ring_bytes += bytes;
        self.captures.set(counts);
    }

    #[cfg(feature = "d3d9-counters")]
    fn count_capture_reuse(&self) {
        let mut counts = self.captures.get();
        counts.captures_reused += 1;
        self.captures.set(counts);
    }

    pub(super) fn fork(&self) -> Result<Gpu, adv_device::gpu::Error> {
        self.gpu.fork_front()
    }

    pub(super) fn poll(&self) -> Result<(), adv_device::gpu::Error> {
        self.gpu.poll()
    }

    pub(super) fn completed_events(&mut self) -> Vec<u32> {
        let mut ready = Vec::new();
        self.events
            .retain(|(event, completion)| match completion.try_recv() {
                Ok(()) => {
                    ready.push(*event);
                    false
                }
                Err(TryRecvError::Empty) => true,
                Err(TryRecvError::Disconnected) => false,
            });
        ready
    }

    pub(super) fn trim(&mut self) {
        self.zero_constants = None;
        self.readback_pool.clear();
    }

    fn take_readback_buffer(&mut self, size: u64) -> Result<Buffer, Error> {
        if let Some((index, _)) = self
            .readback_pool
            .iter()
            .enumerate()
            .filter(|(_, b)| b.desc().size >= size)
            .min_by_key(|(_, b)| b.desc().size)
        {
            return Ok(self.readback_pool.swap_remove(index));
        }
        Ok(self.gpu.device().create_buffer(&BufferDesc {
            size,
            usage: BufferUsage::COPY_DST,
            memory: Memory::Readback,
            label: "D3D11 Map readback",
        })?)
    }

    fn return_readback_buffer(&mut self, buffer: Buffer) {
        const MAX_CACHED_READBACK: u64 = 32 * 1024 * 1024;
        if buffer.desc().size <= MAX_CACHED_READBACK && self.readback_pool.len() < 4 {
            self.readback_pool.push(buffer);
        }
    }

    pub(super) fn wake_presents(&mut self, sys: &mut adv_machine::Sys) -> bool {
        let Some(wake) = &self.wake else {
            return false;
        };
        let generation = wake.generation();
        let mut progress = false;
        self.present_waits.retain_mut(|wait| {
            if sys
                .contexts
                .get(wait.context as usize)
                .is_some_and(|c| c.is_done())
            {
                sys.objects.close(wait.event);
                return false;
            }
            if wait.generation.is_some_and(|last| last != generation) {
                wait.generation = None;
                progress |= sys.set_event(wait.event);
            }
            true
        });
        progress
    }

    pub(super) fn wake_presents_services(&mut self, services: &mut adv_machine::Services) -> bool {
        let Some(wake) = &self.wake else {
            return false;
        };
        let generation = wake.generation();
        let mut progress = false;
        for wait in &mut self.present_waits {
            if wait.generation.is_some_and(|last| last != generation) {
                wait.generation = None;
                progress |= services.set_event(wait.event);
            }
        }
        progress
    }

    fn append(
        &mut self,
        command: Command,
        extent: Rect,
        read: Option<ResourceKey>,
        write: ResourceKey,
    ) -> Result<(), Error> {
        self.append_region(command, extent, extent, read, write)
    }

    fn append_region(
        &mut self,
        command: Command,
        extent: Rect,
        bounds: Rect,
        read: Option<ResourceKey>,
        write: ResourceKey,
    ) -> Result<(), Error> {
        let writes = [(write, false)];
        let key = 0;
        self.recording.append(
            &mut self.gpu,
            command,
            Effects {
                extent,
                bounds,
                key,
                reads: read.as_slice(),
                writes: &writes,
                retained_bytes: 0,
            },
        )?;
        Ok(())
    }

    fn barrier(&mut self, reason: Boundary) -> Result<(), Error> {
        self.recording.flush(&mut self.gpu, reason)?;
        Ok(())
    }
}

struct PresentWait {
    context: adv_machine::CtxId,
    event: u32,
    generation: Option<u64>,
}

pub(super) fn wait_for_present(
    env: &mut ServiceEnv<'_>,
    generation: u64,
    then: ServiceContinuation,
) -> ServiceOutcome {
    let event = env.services.objects.insert(WaitObject::Event {
        manual_reset: true,
        signaled: false,
    });
    if event == 0 {
        return ServiceOutcome::Return(crate::dxgi::Error::OutOfMemory.hresult());
    }
    env.ext
        .get_mut::<State>()
        .execution
        .as_mut()
        .unwrap()
        .present_waits
        .push(PresentWait {
            context: env.context,
            event,
            generation: Some(generation),
        });
    ServiceOutcome::block(
        Wait::Object {
            handle: event,
            deadline: None,
        },
        move |env, result| {
            env.services.objects.close(event);
            env.ext
                .get_mut::<State>()
                .execution
                .as_mut()
                .unwrap()
                .present_waits
                .retain(|wait| wait.event != event);
            then(env, result)
        },
    )
}

pub(super) fn enqueue_event(ext: &mut Ext, event: u32) -> Result<(), Error> {
    let execution = execution(ext)?;
    execution.recording.submit(&mut execution.gpu)?;
    let completion = execution.gpu.completion_with_wake(execution.wake.clone())?;
    execution.events.push((event, completion));
    Ok(())
}

pub(super) fn release_presentation(ext: &mut Ext, pointer: u32) {
    let Ok(execution) = execution(ext) else {
        return;
    };
    if let Some((resource, id)) = execution.present_surface
        && resource == pointer
    {
        execution.present_surface = None;
        execution.present_target = None;
        ext.get_mut::<adv_device::surface::SurfaceStore>()
            .delete(id);
    }
}

pub(super) fn execution(ext: &mut Ext) -> Result<&mut Execution, Error> {
    ext.get_mut::<State>()
        .execution
        .as_mut()
        .ok_or(Error::Device)
}

#[cfg(feature = "d3d9-counters")]
pub(super) fn count_map(ext: &mut Ext, constant_time: bool) {
    if let Ok(execution) = execution(ext) {
        execution.recording.counters.mapped(constant_time);
    }
}

#[cfg(feature = "d3d9-counters")]
pub fn frame_counters(ext: &Ext) -> Option<crate::d3d9::FrameCounters> {
    Some(
        ext.try_get::<State>()?
            .execution
            .as_ref()?
            .recording
            .counters,
    )
}

#[cfg(feature = "d3d9-counters")]
#[derive(Clone, Copy, Default)]
pub struct VariantCounters {
    pub hits: u64,
    pub misses: u64,
    pub last_miss_frame: u64,
}

#[cfg(feature = "d3d9-counters")]
pub fn variant_counters(ext: &Ext) -> Option<VariantCounters> {
    Some(ext.try_get::<State>()?.execution.as_ref()?.variants.get())
}

#[cfg(feature = "d3d9-counters")]
#[derive(Clone, Copy, Default)]
pub struct CaptureCounters {
    pub ring_bytes: u64,
    pub captures_reused: u64,
    pub buffers_created: u64,
    pub image_views_created: u64,
    pub device_memory_created: u64,
    pub descriptor_sets_allocated: u64,
    pub descriptor_set_updates: u64,
    pub descriptor_pushes: u64,
}

#[cfg(feature = "d3d9-counters")]
pub fn capture_counters(ext: &Ext) -> Option<CaptureCounters> {
    let execution = ext.try_get::<State>()?.execution.as_ref()?;
    let mut counters = execution.captures.get();
    let creations = execution.gpu.device().resource_creations();
    let initial = execution.initial_creations;
    counters.buffers_created = creations.buffers - initial.buffers;
    counters.image_views_created = creations.image_views - initial.image_views;
    counters.device_memory_created = creations.device_memory - initial.device_memory;
    let (sets, updates, pushes) = execution.gpu.device().descriptor_work();
    let (initial_sets, initial_updates, initial_pushes) = execution.initial_descriptor_work;
    counters.descriptor_sets_allocated = sets - initial_sets;
    counters.descriptor_set_updates = updates - initial_updates;
    counters.descriptor_pushes = pushes - initial_pushes;
    Some(counters)
}

#[cfg(feature = "d3d9-counters")]
pub fn traffic(ext: &Ext) -> Option<adv_device::gpu::Traffic> {
    Some(ext.try_get::<State>()?.execution.as_ref()?.gpu.traffic())
}

fn context_device(env: &ServiceEnv<'_>) -> Result<u32, Error> {
    context::owner(env)
}

fn device_state<'a>(env: &'a ServiceEnv<'_>) -> Result<&'a crate::d3d11::object::Device, Error> {
    let object = ops::object(env, table(env), context_device(env)?)?;
    Ok(object.device_state().unwrap())
}

fn null_device(env: &ServiceEnv<'_>) -> Result<bool, Error> {
    Ok(device_state(env)?.null_device)
}

/// [`null_device`] for a caller that holds its context as a value.
fn null_context(env: &ServiceEnv<'_>, context: u32) -> Result<bool, Error> {
    let device = context::bindings::owner(env, context)?;
    Ok(device::state(env, device)?.null_device)
}

fn description(env: &ServiceEnv<'_>, pointer: u32) -> Result<Resource, Error> {
    context::owned(env, pointer)
        .and_then(Object::resource)
        .ok_or(Error::InvalidArgument)
}

fn key(env: &ServiceEnv<'_>, pointer: u32, subresource: u32) -> ResourceKey {
    let identity = table(env)
        .allocation_key(&env.services.objects, pointer)
        .unwrap();
    ResourceKey(identity, u64::from(subresource), 0)
}

pub(super) fn backing(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    resource: Resource,
) -> Result<Backing, Error> {
    let table = table(env);
    let execution = execution(env.ext)?;
    let object = table.get_mut(&mut env.services.objects, pointer).unwrap();
    if let Some(backing) = object.backing().unwrap() {
        return Ok(backing.clone());
    }
    if let Resource::Buffer(buffer) = resource
        && resource.bind().contains(Bind::CONSTANT)
    {
        let shadow = object.mapping().map(|storage| storage.pointer());
        let initial = object.initial_data(0);
        let mem = env.vm.mem();
        let window = execution.gpu.uniform_window(buffer.size(), |out| {
            if let Some(address) = shadow {
                mem.read(address, out).map_err(|_| Error::InvalidArgument)?;
            } else if let Some(initial) = initial {
                out.copy_from_slice(initial);
            } else {
                out.fill(0);
            }
            Ok::<_, Error>(())
        })?;
        object.take_initial_data();
        let backing = Backing::Constant(window);
        *object.backing().unwrap() = Some(backing.clone());
        return Ok(backing);
    }
    let backing = Backing::new(&execution.gpu, resource)?;
    let initial = object.take_initial_data();
    for (index, bytes) in initial.iter().enumerate() {
        let transfer = match (&backing, resource) {
            (Backing::Buffer(buffer), Resource::Buffer(_)) => Some(ModernTransfer::CopyBuffer {
                source: BufferRange {
                    buffer: resource::upload(
                        &execution.gpu,
                        bytes,
                        BufferUsage::COPY_SRC,
                        buffer.desc().size,
                    )?,
                    range: 0..bytes.len() as u64,
                },
                destination: buffer.clone(),
                offset: 0,
            }),
            (_, Resource::Texture(texture)) => backing.upload_texture(
                &execution.gpu,
                texture,
                index as u32,
                [0; 3],
                texture.extent(index as u32 % texture.levels()),
                bytes,
            )?,
            _ => unreachable!(),
        };
        if let Some(transfer) = transfer {
            execution.gpu.transfer(transfer)?;
        }
    }
    // Keep small index tables for vertex bounds. Index-only buffers cannot
    // be shader or stream outputs, so only explicit transfers can replace them.
    if let Resource::Buffer(buffer) = resource
        && buffer.desc().BindFlags == Bind::INDEX
        && buffer.size() <= 64 * 1024
        && matches!(resource.usage(), Usage::Default | Usage::Immutable)
    {
        object.set_initial_data(initial);
    }
    if map::coherent(resource) {
        let storage = object.mapping().unwrap();
        for index in 0..resource.subresources() {
            storage.attach_staging_gpu(index);
        }
    }
    *object.backing().unwrap() = Some(backing.clone());
    Ok(backing)
}

fn replace_constants(env: &mut ServiceEnv<'_>, pointer: u32, window: UniformWindow) {
    let table = table(env);
    let object = table.get_mut(&mut env.services.objects, pointer).unwrap();
    object.take_initial_data();
    *object.backing().unwrap() = Some(Backing::Constant(window));
    if let Some(shadow) = object.mapping() {
        shadow.dynamic_uploaded(0, None);
    }
}

pub(super) fn unmap_buffer(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
) -> Result<(), Error> {
    let resource = context::owned(env, pointer).and_then(Object::resource);
    let Some(resource @ Resource::Buffer(buffer)) = resource else {
        return Ok(());
    };
    if subresource != 0 || resource.usage() != Usage::Dynamic {
        return Ok(());
    }
    table(env)
        .get_mut(&mut env.services.objects, pointer)
        .unwrap()
        .mapping()
        .unwrap()
        .unmap(0);
    if !resource.bind().contains(Bind::CONSTANT) || null_device(env)? {
        return Ok(());
    }
    let address = table(env)
        .get_mut(&mut env.services.objects, pointer)
        .unwrap()
        .mapping()
        .unwrap()
        .pointer();
    let mem = env.vm.mem();
    let write = |out: &mut [u8]| mem.read(address, out).map_err(|_| Error::InvalidArgument);
    let window = execution(env.ext)?
        .gpu
        .uniform_window(buffer.size(), write)?;
    replace_constants(env, pointer, window);
    Ok(())
}

pub(super) fn wait_staging(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
    wait: bool,
) -> Result<(), Error> {
    let table = table(env);
    let pending = table
        .get_mut(&mut env.services.objects, pointer)
        .unwrap()
        .pending();
    let Some(entry) = pending.get_mut(&subresource) else {
        return Ok(());
    };
    if let Some(completion) = entry.ready.as_ref() {
        if wait {
            completion.recv().map_err(|_| Error::Device)?;
        } else {
            match completion.try_recv() {
                Ok(()) => (),
                Err(TryRecvError::Empty) => return Err(map::Error::StillDrawing.into()),
                Err(TryRecvError::Disconnected) => return Err(Error::Device),
            }
        }
        entry.ready = None;
    }
    if entry.readback.is_none() {
        pending.remove(&subresource);
    }
    Ok(())
}

pub(super) fn clear_staging_pending(env: &mut ServiceEnv<'_>, pointer: u32, subresource: u32) {
    let table = table(env);
    let removed = table
        .get_mut(&mut env.services.objects, pointer)
        .unwrap()
        .pending()
        .remove(&subresource);
    if let Some(entry) = removed
        && entry.ready.is_none()
        && let Some(rb) = entry.readback
        && let Ok(exec) = execution(env.ext)
    {
        exec.return_readback_buffer(rb.buffer);
    }
}

pub(super) fn retire_pending(
    ext: &mut Ext,
    mut entry: crate::d3d11::object::PendingStaging,
    wait: bool,
) -> Result<(), Error> {
    if wait && let Some(ready) = entry.ready.take() {
        ready.recv().map_err(|_| Error::Device)?;
    }
    if entry.ready.is_none()
        && let Some(rb) = entry.readback.take()
        && let Ok(exec) = execution(ext)
    {
        exec.return_readback_buffer(rb.buffer);
    }
    Ok(())
}

pub(super) fn finish_pre_readback(
    ext: &mut Ext,
    mem: &mut dyn GuestMem,
    entry: &mut Option<crate::d3d11::object::PendingStaging>,
    resource: Resource,
    subresource: u32,
    shadow: Shadow,
    parts: &[Rect],
) -> Result<bool, Error> {
    let Shadow {
        base,
        layout,
        slice,
        ..
    } = shadow;
    if parts.len() != 1 || parts[0] != layout.full() || layout.depth() != 1 || slice != 0 {
        return Ok(false);
    }
    let Some(pre) = entry.as_ref().and_then(|e| e.readback.as_ref()) else {
        return Ok(false);
    };
    if pre.rows != parts[0].h {
        return Ok(false);
    }
    let mut pending = entry.take().unwrap();
    if let Some(ready) = pending.ready.take() {
        ready.recv().map_err(|_| Error::Device)?;
    }
    let rb = pending.readback.unwrap();
    #[cfg(feature = "d3d9-counters")]
    if let Ok(exec) = execution(ext) {
        exec.gpu.count_readback(rb.bytes);
    }
    let readback = rb.buffer.mapped().unwrap();
    // SAFETY: `ready` completed above and `rb.buffer` stays live through the copy.
    let bytes = unsafe { readback.as_ref() };
    let write_res = if rb.pitch == layout.row_pitch() && rb.row == rb.pitch {
        let len = (u64::from(rb.rows) * u64::from(rb.pitch)) as usize;
        mem.write(layout.slice(base, 0), &bytes[..len])
            .map_err(|_| Error::InvalidArgument)
    } else {
        let mut res = Ok(());
        for line in 0..rb.rows {
            let src = (u64::from(line) * u64::from(rb.pitch)) as usize;
            let dst = layout.slice(base, 0) + u64::from(line) * u64::from(layout.row_pitch());
            if mem.write(dst, &bytes[src..src + rb.row as usize]).is_err() {
                res = Err(Error::InvalidArgument);
                break;
            }
        }
        res
    };
    if let Ok(exec) = execution(ext) {
        exec.return_readback_buffer(rb.buffer);
    }
    write_res?;
    shadow.noted(ext, resource, subresource, parts, MoveKind::Readback);
    Ok(true)
}

fn pixel_region(
    image: &adv_gpu::Image,
    texture: Texture,
    subresource: u32,
    slice: u32,
    rect: Rect,
) -> adv_device::gpu::ImageRegion {
    let mut region = resource::region(image, texture, subresource);
    let format = texture.format();
    let (block_w, block_h) = (
        u32::from(format.alignment[0]),
        u32::from(format.alignment[1]),
    );
    let (x, y) = (rect.x * block_w, rect.y * block_h);
    region.origin = (x, y, slice);
    region.extent = Extent {
        width: (rect.w * block_w).min(region.extent.width - x),
        height: (rect.h * block_h).min(region.extent.height - y),
        depth_or_layers: 1,
    };
    region
}

#[derive(Clone, Copy)]
pub(super) struct Shadow {
    pub base: u64,
    pub layout: map::Layout,
    pub slice: u32,
    /// How text records name the transfer, while they are on.
    pub text: Option<ShadowText>,
}

/// What text records (WINE-UNIX-8) need to name a shadow transfer: who made
/// it and the subresource the shadow mirrors.
#[derive(Clone, Copy)]
pub(super) struct ShadowText {
    noter: crate::text::Noter,
    key: ResourceKey,
}

pub(super) fn shadow_text(
    env: &ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
) -> Option<ShadowText> {
    Some(ShadowText {
        noter: crate::text::Noter::new_service(env)?,
        key: key(env, pointer, subresource),
    })
}

/// Guest memory a texture subresource is laid out in at `bits`, when its
/// format addresses single pixels.
fn texture_plane(texture: Texture, subresource: u32, bits: u64, row_pitch: u32) -> Option<Plane> {
    let bits = u32::try_from(bits).ok()?;
    let format = texture.format();
    if format.alignment[..2] != [1, 1] {
        return None;
    }
    let [width, height, _] = texture.extent(subresource % texture.levels());
    Some(Plane {
        bits,
        stride: row_pitch as i32,
        bpp: u32::from(format.aligned_unit_bytes) * 8,
        origin: [0, 0],
        size: [width as i32, height as i32],
    })
}

impl Shadow {
    /// Note that `parts` moved between this shadow and its subresource.
    fn noted(
        &self,
        ext: &Ext,
        resource: Resource,
        subresource: u32,
        parts: &[Rect],
        kind: MoveKind,
    ) {
        let (Some(text), Resource::Texture(texture)) = (self.text, resource) else {
            return;
        };
        let bits = self.layout.slice(self.base, self.slice);
        let Some(plane) = texture_plane(texture, subresource, bits, self.layout.row_pitch()) else {
            return;
        };
        let (memory, device) = (Store::Memory(plane), crate::text::resource(text.key));
        let (destination, source) = match kind {
            MoveKind::Upload => (device, memory),
            _ => (memory, device),
        };
        for &rect in parts {
            let map = Some(Map::offset(0, 0));
            text.noter.moved(ext, kind, destination, rect, source, map);
        }
    }
}

pub(super) fn download(
    ext: &mut Ext,
    mem: &mut dyn GuestMem,
    backing: &Backing,
    resource: Resource,
    subresource: u32,
    shadow: Shadow,
    parts: &[Rect],
) -> Result<bool, Error> {
    let Shadow {
        base,
        layout,
        slice,
        ..
    } = shadow;
    let execution = execution(ext)?;
    execution.barrier(Boundary::Map)?;
    let unit = match resource {
        Resource::Buffer(_) => 1,
        Resource::Texture(texture) => u32::from(texture.format().aligned_unit_bytes),
    };
    if let Backing::Blocks(blocks) = backing {
        for &rect in parts {
            let row = rect.w * unit;
            let packed = blocks.read(
                subresource,
                [rect.x * 4, rect.y * 4, slice],
                [rect.w * 4, rect.h * 4, 1],
            );
            for (line, bytes) in packed.chunks_exact(row as usize).enumerate() {
                let dst = layout.slice(base, slice)
                    + u64::from(rect.y + line as u32) * u64::from(layout.row_pitch())
                    + u64::from(rect.x * unit);
                mem.write(dst, bytes).map_err(|_| Error::InvalidArgument)?;
            }
        }
        shadow.noted(ext, resource, subresource, parts, MoveKind::Readback);
        return Ok(false);
    }
    let physical_unit = match (backing, resource) {
        (Backing::Image(image), Resource::Texture(texture)) => {
            resource::transfer_unit(texture, image.desc().format)
        }
        _ => unit,
    };
    let depth_stencil = match (backing, resource) {
        (Backing::Image(image), Resource::Texture(texture))
            if image.desc().format.has_stencil() =>
        {
            Some((texture.format().parent == 44, image.desc().format))
        }
        _ => None,
    };
    struct Plan {
        rect: Rect,
        row: u32,
        transfer_row: u32,
        pitch: u32,
        stencil_pitch: u32,
        depth_offset: u64,
        stencil_offset: u64,
        bytes: u64,
    }
    let mut plans = Vec::with_capacity(parts.len());
    let mut total_size = 0u64;
    let mut readback_bytes = 0u64;
    for &rect in parts {
        if rect.w == 0 || rect.h == 0 {
            continue;
        }
        let row = rect.w * physical_unit;
        let transfer_row = if depth_stencil.is_some() {
            rect.w * 4
        } else {
            row
        };
        let pitch = if let Backing::Image(image) = backing {
            resource::CopyPitch::new(image.desc().format, transfer_row).pitch
        } else {
            row.next_multiple_of(256)
        };
        let depth_size = u64::from(pitch) * u64::from(rect.h);
        let stencil_pitch = if depth_stencil.is_some() {
            rect.w.next_multiple_of(256)
        } else {
            0
        };
        let stencil_size = u64::from(stencil_pitch) * u64::from(rect.h);
        let depth_offset = total_size.next_multiple_of(256);
        let stencil_offset = (depth_offset + depth_size).next_multiple_of(256);
        let bytes = if depth_stencil.is_some() {
            (stencil_offset - depth_offset) + stencil_size
        } else {
            depth_size
        };
        total_size = depth_offset + bytes;
        readback_bytes += u64::from(row) * u64::from(rect.h);
        plans.push(Plan {
            rect,
            row,
            transfer_row,
            pitch,
            stencil_pitch,
            depth_offset,
            stencil_offset,
            bytes,
        });
    }
    if !plans.is_empty() {
        let max_buffer = execution.gpu.device().caps().limits.max_buffer_size;
        let shared_buffer = if total_size <= max_buffer {
            Some(execution.take_readback_buffer(total_size)?)
        } else {
            None
        };
        let mut buffers = Vec::with_capacity(if shared_buffer.is_some() {
            0
        } else {
            plans.len()
        });
        for plan in &mut plans {
            let (buffer, depth_offset, stencil_offset) = if let Some(buffer) = &shared_buffer {
                (buffer.clone(), plan.depth_offset, plan.stencil_offset)
            } else {
                let stencil_offset = plan.stencil_offset - plan.depth_offset;
                plan.depth_offset = 0;
                plan.stencil_offset = stencil_offset;
                let buffer = execution.gpu.device().create_buffer(&BufferDesc {
                    size: plan.bytes,
                    usage: BufferUsage::COPY_DST,
                    memory: Memory::Readback,
                    label: "D3D11 Map readback",
                })?;
                buffers.push(buffer.clone());
                (buffer, 0, stencil_offset)
            };
            let rect = plan.rect;
            let destination = |offset, row_pitch| TransferBuffer {
                buffer: buffer.clone(),
                offset,
                row_pitch,
                rows: rect.h,
            };
            let transfer = match (backing, resource) {
                (Backing::Buffer(source), Resource::Buffer(_)) => ModernTransfer::CopyBuffer {
                    source: BufferRange {
                        buffer: source.clone(),
                        range: rect.x as u64..rect.x as u64 + u64::from(rect.w),
                    },
                    destination: buffer.clone(),
                    offset: depth_offset,
                },
                (Backing::Constant(_), Resource::Buffer(_)) => ModernTransfer::CopyBufferWindow {
                    source: backing
                        .buffer_window(u64::from(rect.x)..u64::from(rect.x) + u64::from(rect.w)),
                    destination: BufferRange {
                        buffer: buffer.clone(),
                        range: depth_offset..depth_offset + u64::from(plan.row),
                    }
                    .into(),
                },
                (Backing::Image(image), Resource::Texture(texture)) if depth_stencil.is_some() => {
                    ModernTransfer::DownloadDepthStencil {
                        source: pixel_region(image, texture, subresource, slice, rect),
                        depth: destination(depth_offset, plan.pitch),
                        stencil: destination(stencil_offset, plan.stencil_pitch),
                    }
                }
                (Backing::Image(image), Resource::Texture(texture)) => ModernTransfer::Download {
                    source: pixel_region(image, texture, subresource, slice, rect),
                    destination: destination(depth_offset, plan.pitch),
                },
                _ => unreachable!(),
            };
            execution.gpu.transfer(transfer)?;
        }
        execution
            .gpu
            .completion()?
            .recv()
            .map_err(|_| Error::Device)?;
        #[cfg(feature = "d3d9-counters")]
        execution.gpu.count_readback(readback_bytes);
        let _ = readback_bytes;
        let mut packed = Vec::new();
        let needs_row_convert = depth_stencil.is_some()
            || matches!(
                (backing, resource),
                (Backing::Image(image), Resource::Texture(_))
                    if physical_unit != unit
                        || image.desc().format == adv_gpu::Format::Abgr4Unorm
            );
        for (index, plan) in plans.iter().enumerate() {
            let buffer = shared_buffer.as_ref().unwrap_or_else(|| &buffers[index]);
            let readback = buffer.mapped().unwrap();
            // SAFETY: the batched transfers have finished and the readback
            // allocation lives through all copies into the guest shadow.
            let bytes = unsafe { readback.as_ref() };
            let rect = plan.rect;
            if !needs_row_convert
                && rect.x == 0
                && plan.pitch == layout.row_pitch()
                && plan.transfer_row == plan.pitch
            {
                let src = plan.depth_offset as usize;
                let dst =
                    layout.slice(base, slice) + u64::from(rect.y) * u64::from(layout.row_pitch());
                let len = (u64::from(rect.h) * u64::from(plan.pitch)) as usize;
                mem.write(dst, &bytes[src..src + len])
                    .map_err(|_| Error::InvalidArgument)?;
                continue;
            }
            for line in 0..rect.h {
                let src = (plan.depth_offset + u64::from(line) * u64::from(plan.pitch)) as usize;
                let dst = layout.slice(base, slice)
                    + u64::from(rect.y + line) * u64::from(layout.row_pitch())
                    + u64::from(rect.x * unit);
                let mut row = &bytes[src..src + plan.transfer_row as usize];
                if let Some((d24, format)) = depth_stencil {
                    let stencil = (plan.stencil_offset
                        + u64::from(line) * u64::from(plan.stencil_pitch))
                        as usize;
                    depth_stencil::pack_row(
                        row,
                        &bytes[stencil..stencil + rect.w as usize],
                        d24,
                        format,
                        &mut packed,
                    );
                    row = &packed;
                } else if let (Backing::Image(image), Resource::Texture(texture)) =
                    (backing, resource)
                    && (physical_unit != unit || image.desc().format == adv_gpu::Format::Abgr4Unorm)
                {
                    resource::readback_row(texture, image.desc().format, row, &mut packed);
                    row = &packed;
                }
                mem.write(dst, row).map_err(|_| Error::InvalidArgument)?;
            }
        }
        if let Some(buf) = shared_buffer {
            execution.return_readback_buffer(buf);
        }
        shadow.noted(ext, resource, subresource, parts, MoveKind::Readback);
        return Ok(true);
    }
    shadow.noted(ext, resource, subresource, parts, MoveKind::Readback);
    Ok(false)
}

mod depth_stencil;

pub(super) fn staging_access(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    resource: Resource,
    subresource: u32,
    backing: &Backing,
    access: Access,
) -> Result<(), Error> {
    if !map::coherent(resource) {
        return Ok(());
    }
    let key = key(env, pointer, subresource);
    let text = shadow_text(env, pointer, subresource);
    let table = table(env);
    let store = table
        .get_mut(&mut env.services.objects, pointer)
        .unwrap()
        .mapping()
        .unwrap();
    let base = store.pointer();
    if store.take_needs_zero(subresource) {
        let layout = store.layout(subresource);
        env.vm
            .mem_mut()
            .fill(layout.slice(base, 0), 0, layout.size() as usize)
            .map_err(|_| Error::InvalidArgument)?;
    }
    let mut transfer_error = None;
    let result = store.staging_gpu_access(subresource, access, |layout, slice, parts| {
        let result = (|| {
            let execution = execution(env.ext)?;
            if let Resource::Texture(texture) = resource {
                let [width, height, _] = texture.extent(subresource % texture.levels());
                execution
                    .recording
                    .written(key, extent_rect([width, height, 1]));
            }
            upload_shadow(
                env.ext,
                env.vm.mem(),
                backing,
                resource,
                subresource,
                Shadow {
                    base,
                    layout,
                    slice,
                    text,
                },
                parts,
            )
        })();
        result.map_err(|error| {
            transfer_error = Some(error);
            map::Error::InvalidArgument
        })
    });
    if let Some(error) = transfer_error {
        return Err(error);
    }
    Ok(result?)
}

fn upload_shadow(
    ext: &mut Ext,
    mem: &dyn GuestMem,
    backing: &Backing,
    resource: Resource,
    subresource: u32,
    shadow: Shadow,
    parts: &[Rect],
) -> Result<(), Error> {
    let execution = execution(ext)?;
    execution.barrier(Boundary::Map)?;
    for &rect in parts {
        let unit = match resource {
            Resource::Buffer(_) => 1,
            Resource::Texture(texture) => u32::from(texture.format().aligned_unit_bytes),
        };
        let row = rect.w * unit;
        let mut bytes = vec![0u8; (row * rect.h) as usize];
        for (line, output) in bytes.chunks_exact_mut(row as usize).enumerate() {
            let address = shadow.layout.slice(shadow.base, shadow.slice)
                + u64::from(rect.y + line as u32) * u64::from(shadow.layout.row_pitch())
                + u64::from(rect.x * unit);
            mem.read(address, output)
                .map_err(|_| Error::InvalidArgument)?;
        }
        let transfer = match (backing, resource) {
            (Backing::Buffer(destination), Resource::Buffer(_)) => ModernTransfer::CopyBuffer {
                source: BufferRange {
                    buffer: resource::upload(
                        &execution.gpu,
                        &bytes,
                        BufferUsage::COPY_SRC,
                        u64::from(row).next_multiple_of(4),
                    )?,
                    range: 0..u64::from(row),
                },
                destination: destination.clone(),
                offset: rect.x as u64,
            },
            (Backing::Image(image), Resource::Texture(texture)) => {
                let destination = pixel_region(image, texture, subresource, shadow.slice, rect);
                resource::texture_transfer(&execution.gpu, texture, destination, &bytes)?
            }
            (Backing::Blocks(blocks), Resource::Texture(_)) => {
                blocks.write(
                    subresource,
                    [rect.x * 4, rect.y * 4, shadow.slice],
                    [rect.w * 4, rect.h * 4, 1],
                    &bytes,
                );
                continue;
            }
            _ => unreachable!(),
        };
        execution.gpu.transfer(transfer)?;
    }
    shadow.noted(ext, resource, subresource, parts, MoveKind::Upload);
    Ok(())
}

#[derive(Clone, Copy)]
struct Location {
    pointer: u32,
    subresource: u32,
    resource: Resource,
}

impl Location {
    fn new(env: &ServiceEnv<'_>, pointer: u32, subresource: u32) -> Result<Self, Error> {
        Self::of(env, context::current_id(env), (pointer, subresource))
    }

    /// [`Self::new`] for a caller that holds its context as a value.
    fn of(
        env: &ServiceEnv<'_>,
        context: u32,
        (pointer, subresource): (u32, u32),
    ) -> Result<Self, Error> {
        let resource = context::bindings::owned(env, context, pointer)
            .and_then(Object::resource)
            .ok_or(Error::InvalidArgument)?;
        if subresource >= resource.subresources() {
            return Err(Error::InvalidArgument);
        }
        Ok(Self {
            pointer,
            subresource,
            resource,
        })
    }

    fn extent(self) -> [u32; 3] {
        match self.resource {
            Resource::Buffer(buffer) => [buffer.size(), 1, 1],
            Resource::Texture(texture) => texture.extent(self.subresource % texture.levels()),
        }
    }

    fn acquire(self, env: &mut ServiceEnv<'_>, read: bool) -> Result<Backing, Error> {
        let backing = backing(env, self.pointer, self.resource)?;
        if read {
            if self.resource.usage() == Usage::Dynamic
                && !self.resource.bind().contains(Bind::CONSTANT)
            {
                let text = shadow_text(env, self.pointer, self.subresource);
                let table = table(env);
                let shadow = table
                    .get_mut(&mut env.services.objects, self.pointer)
                    .unwrap()
                    .mapping()
                    .unwrap();
                let base = shadow.pointer();
                shadow.sync_dynamic(self.subresource, |layout, slice, parts| {
                    upload_shadow(
                        env.ext,
                        env.vm.mem(),
                        &backing,
                        self.resource,
                        self.subresource,
                        Shadow {
                            base,
                            layout,
                            slice,
                            text,
                        },
                        parts,
                    )
                })?;
            } else {
                staging_access(
                    env,
                    self.pointer,
                    self.resource,
                    self.subresource,
                    &backing,
                    Access::Read,
                )?;
            }
        }
        Ok(backing)
    }

    fn invalidate_indices(self, env: &mut ServiceEnv<'_>) {
        if self.resource.bind().contains(Bind::INDEX) {
            table(env)
                .get_mut(&mut env.services.objects, self.pointer)
                .unwrap()
                .take_initial_data();
        }
    }

    fn written(
        self,
        env: &mut ServiceEnv<'_>,
        backing: &Backing,
        whole: bool,
    ) -> Result<(), Error> {
        if self.resource.usage() == Usage::Dynamic {
            let table = table(env);
            table
                .get_mut(&mut env.services.objects, self.pointer)
                .unwrap()
                .mapping()
                .unwrap()
                .dynamic_gpu_write(self.subresource);
            return Ok(());
        }
        self.invalidate_indices(env);
        if !map::coherent(self.resource) {
            return Ok(());
        }
        if whole {
            let table = table(env);
            table
                .get_mut(&mut env.services.objects, self.pointer)
                .unwrap()
                .mapping()
                .unwrap()
                .staging_gpu_overwrite(self.subresource);
        } else {
            staging_access(
                env,
                self.pointer,
                self.resource,
                self.subresource,
                backing,
                Access::Write,
            )?;
        }
        if matches!(backing, Backing::Blocks(_)) {
            return Ok(());
        }
        let execution = execution(env.ext)?;
        execution.barrier(Boundary::Map)?;
        let mut pre_readback = None;
        if whole
            && self.resource.usage() == Usage::Staging
            && self.resource.cpu_access().read()
            && let (Backing::Image(image), Resource::Texture(texture)) = (backing, self.resource)
            && !image.desc().format.has_stencil()
            && image.desc().format != adv_gpu::Format::Abgr4Unorm
        {
            let unit = u32::from(texture.format().aligned_unit_bytes);
            let physical_unit = resource::transfer_unit(texture, image.desc().format);
            let [w, h, d] = texture.extent(self.subresource % texture.levels());
            let fmt = texture.format();
            let bw = w.div_ceil(u32::from(fmt.alignment[0]));
            let bh = h.div_ceil(u32::from(fmt.alignment[1]));
            if d == 1 && physical_unit == unit && bw > 0 && bh > 0 {
                let row = bw * unit;
                let pitch = resource::CopyPitch::new(image.desc().format, row).pitch;
                let bytes = u64::from(pitch) * u64::from(bh);
                if bytes <= execution.gpu.device().caps().limits.max_buffer_size {
                    let buffer = execution.take_readback_buffer(bytes)?;
                    let rect = Rect {
                        x: 0,
                        y: 0,
                        w: bw,
                        h: bh,
                    };
                    execution.gpu.transfer(ModernTransfer::Download {
                        source: pixel_region(image, texture, self.subresource, 0, rect),
                        destination: TransferBuffer {
                            buffer: buffer.clone(),
                            offset: 0,
                            row_pitch: pitch,
                            rows: bh,
                        },
                    })?;
                    pre_readback = Some(crate::d3d11::object::PreReadback {
                        buffer,
                        pitch,
                        row,
                        rows: bh,
                        #[cfg(feature = "d3d9-counters")]
                        bytes: u64::from(row) * u64::from(bh),
                    });
                }
            }
        }
        let completion = execution.gpu.completion()?;
        let table = table(env);
        table
            .get_mut(&mut env.services.objects, self.pointer)
            .unwrap()
            .pending()
            .insert(
                self.subresource,
                crate::d3d11::object::PendingStaging {
                    ready: Some(completion),
                    readback: pre_readback,
                },
            );
        Ok(())
    }
}

fn extent_rect(size: [u32; 3]) -> Rect {
    Rect {
        x: 0,
        y: 0,
        w: size[0],
        h: size[1],
    }
}

fn submit_copy(
    env: &mut ServiceEnv<'_>,
    source: Location,
    destination: Location,
    origin: [u32; 3],
    at: [u32; 3],
    size: [u32; 3],
) -> Result<(), Error> {
    if size.contains(&0) {
        return Ok(());
    }
    let in_bounds = |origin: [u32; 3], extent: [u32; 3]| {
        (0..3).all(|axis| {
            origin[axis]
                .checked_add(size[axis])
                .is_some_and(|end| end <= extent[axis])
        })
    };
    if !in_bounds(origin, source.extent())
        || !in_bounds(at, destination.extent())
        || destination.resource.usage() == Usage::Immutable
        || (source.pointer == destination.pointer && source.subresource == destination.subresource)
    {
        return Err(Error::InvalidArgument);
    }
    let whole = at == [0; 3] && size == destination.extent();
    let src = source.acquire(env, true)?;
    let dest = destination.acquire(env, !whole)?;
    if let (
        Backing::Blocks(src),
        Backing::Blocks(dst),
        Resource::Texture(from),
        Resource::Texture(to),
    ) = (&src, &dest, source.resource, destination.resource)
    {
        if from.format().parent != to.format().parent
            || from.kind() != to.kind()
            || !aligned_box(from, source.extent(), origin, size)
            || !aligned_box(to, destination.extent(), at, size)
        {
            return Err(Error::InvalidArgument);
        }
        let bytes = src.read(source.subresource, origin, size);
        dst.write(destination.subresource, at, size, &bytes);
        return destination.written(env, &dest, whole);
    }
    let transfer = match (&src, &dest, source.resource, destination.resource) {
        (
            Backing::Buffer(source),
            Backing::Buffer(destination),
            Resource::Buffer(_),
            Resource::Buffer(_),
        ) => ModernTransfer::CopyBuffer {
            source: BufferRange {
                buffer: source.clone(),
                range: u64::from(origin[0])..u64::from(origin[0] + size[0]),
            },
            destination: destination.clone(),
            offset: u64::from(at[0]),
        },
        (
            Backing::Constant(_) | Backing::Buffer(_),
            Backing::Constant(_) | Backing::Buffer(_),
            Resource::Buffer(_),
            Resource::Buffer(_),
        ) => ModernTransfer::CopyBufferWindow {
            source: src.buffer_window(u64::from(origin[0])..u64::from(origin[0] + size[0])),
            destination: dest.buffer_window(u64::from(at[0])..u64::from(at[0] + size[0])),
        },
        (
            Backing::Image(source_image),
            Backing::Image(destination_image),
            Resource::Texture(from),
            Resource::Texture(to),
        ) if from.format().parent == to.format().parent
            && from.kind() == to.kind()
            && from.samples() == to.samples()
            && aligned_box(from, source.extent(), origin, size)
            && aligned_box(to, destination.extent(), at, size) =>
        {
            let mut source_region = resource::region(source_image, from, source.subresource);
            source_region.origin = origin.into();
            source_region.extent = Extent {
                width: size[0],
                height: size[1],
                depth_or_layers: size[2],
            };
            let mut destination_region =
                resource::region(destination_image, to, destination.subresource);
            destination_region.origin = at.into();
            destination_region.extent = source_region.extent;
            if source_image.desc().format.has_depth() != destination_image.desc().format.has_depth()
            {
                if from.samples() != 1 {
                    return Err(Error::InvalidArgument);
                }
                let row = size[0] * u32::from(from.format().aligned_unit_bytes);
                let row_pitch = row.next_multiple_of(256);
                let rows = size[1];
                let buffer = execution(env.ext)?
                    .gpu
                    .device()
                    .create_buffer(&BufferDesc {
                        size: u64::from(row_pitch) * u64::from(rows) * u64::from(size[2]),
                        usage: BufferUsage::COPY_SRC | BufferUsage::COPY_DST,
                        memory: Memory::Device,
                        label: "D3D11 depth/color bit copy",
                    })?;
                ModernTransfer::CopyImageBits {
                    source: source_region,
                    scratch: TransferBuffer {
                        buffer,
                        offset: 0,
                        row_pitch,
                        rows,
                    },
                    destination: destination_region,
                }
            } else {
                ModernTransfer::CopyImage {
                    source: source_region,
                    destination: destination_region,
                }
            }
        }
        _ => return Err(Error::InvalidArgument),
    };
    let read = key(env, source.pointer, source.subresource);
    let write = key(env, destination.pointer, destination.subresource);
    execution(env.ext)?.append_region(
        Command::Transfer(transfer),
        extent_rect(destination.extent()),
        Rect {
            x: at[0],
            y: at[1],
            w: size[0],
            h: size[1],
        },
        Some(read),
        write,
    )?;
    destination.written(env, &dest, whole)
}

pub(super) fn copy_resource(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, destination, source) = (env.arg(0), env.arg(1), env.arg(2));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            copy_resource_args(env, destination, source)
        })
    })
}

pub(super) fn copy_resource_args(
    env: &mut ServiceEnv<'_>,
    destination: u32,
    source: u32,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    if description(env, source)?.subresources() != description(env, destination)?.subresources() {
        return Err(Error::InvalidArgument);
    }
    for subresource in 0..description(env, source)?.subresources() {
        let source = Location::new(env, source, subresource)?;
        let destination = Location::new(env, destination, subresource)?;
        let size = source.extent();
        if destination.extent() != size {
            return Err(Error::InvalidArgument);
        }
        submit_copy(env, source, destination, [0; 3], [0; 3], size)?;
        note_copy(env, source, destination, [0; 3], [0; 3], size);
    }
    Ok(())
}

/// Note for text records a completed copy of `size` from `origin` in
/// `source` to `at` in `destination`.
fn note_copy(
    env: &ServiceEnv<'_>,
    source: Location,
    destination: Location,
    origin: [u32; 3],
    at: [u32; 3],
    size: [u32; 3],
) {
    if !crate::text::on_ext(env.ext) || !matches!(destination.resource, Resource::Texture(_)) {
        return;
    }
    let read = key(env, source.pointer, source.subresource);
    let write = key(env, destination.pointer, destination.subresource);
    let rect = Rect {
        x: at[0],
        y: at[1],
        w: size[0],
        h: size[1],
    };
    let offset = Map::offset(
        origin[0] as i32 - at[0] as i32,
        origin[1] as i32 - at[1] as i32,
    );
    crate::text::drew_service(
        env,
        MoveKind::DeviceCopy,
        rect,
        &[(write, false)],
        &[read],
        |_| Some(offset),
    );
}

pub(super) fn write_dynamic(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
    bytes: &[u8],
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let location = Location::new(env, pointer, subresource)?;
    let size = location.extent();
    let table = table(env);
    let shadow = table
        .get_mut(&mut env.services.objects, pointer)
        .unwrap()
        .mapping()
        .unwrap();
    let layout = shadow.layout(subresource);
    let base = layout.slice(shadow.pointer(), 0);
    env.vm
        .mem_mut()
        .write(base, bytes)
        .map_err(|_| Error::InvalidArgument)?;
    shadow.shadow_written(subresource);
    if location.resource.bind().contains(Bind::CONSTANT) {
        let window = execution(env.ext)?.gpu.uniform_window(size[0], |out| {
            out.copy_from_slice(bytes);
            Ok::<_, Error>(())
        })?;
        replace_constants(env, pointer, window);
        return Ok(());
    }
    let backing = location.acquire(env, false)?;
    let gpu = &execution(env.ext)?.gpu;
    let transfer = match (&backing, location.resource) {
        (Backing::Buffer(buffer), Resource::Buffer(_)) => Some(ModernTransfer::CopyBuffer {
            source: BufferRange {
                buffer: resource::upload(gpu, bytes, BufferUsage::COPY_SRC, buffer.desc().size)?,
                range: 0..bytes.len() as u64,
            },
            destination: buffer.clone(),
            offset: 0,
        }),
        (_, Resource::Texture(texture)) => {
            let format = texture.format();
            let row = size[0].div_ceil(u32::from(format.alignment[0]))
                * u32::from(format.aligned_unit_bytes);
            let rows = size[1].div_ceil(u32::from(format.alignment[1]));
            let mut packed = Vec::with_capacity((row * rows * size[2]) as usize);
            for z in 0..size[2] {
                for y in 0..rows {
                    let offset = (z * layout.depth_pitch() + y * layout.row_pitch()) as usize;
                    packed.extend_from_slice(&bytes[offset..offset + row as usize]);
                }
            }
            backing.upload_texture(gpu, texture, subresource, [0; 3], size, &packed)?
        }
        _ => unreachable!(),
    };
    if let Some(transfer) = transfer {
        let write = key(env, pointer, subresource);
        execution(env.ext)?.append(Command::Transfer(transfer), extent_rect(size), None, write)?;
        if let Resource::Texture(texture) = location.resource
            && crate::text::on_ext(env.ext)
            && let Some(plane) = texture_plane(texture, subresource, base, layout.row_pitch())
        {
            crate::text::uploaded_service(env, plane, write, extent_rect(size));
        }
    }
    table
        .get_mut(&mut env.services.objects, pointer)
        .unwrap()
        .mapping()
        .unwrap()
        .dynamic_uploaded(subresource, None);
    Ok(())
}

fn aligned_box(texture: Texture, full: [u32; 3], at: [u32; 3], size: [u32; 3]) -> bool {
    (0..3).all(|axis| {
        let align = u32::from(texture.format().alignment[axis]);
        at[axis].is_multiple_of(align)
            && (size[axis].is_multiple_of(align) || at[axis] + size[axis] == full[axis])
    })
}

fn box_extent(input: D3D11_BOX) -> ([u32; 3], [u32; 3]) {
    (
        [input.left, input.top, input.front],
        [
            input.right.saturating_sub(input.left),
            input.bottom.saturating_sub(input.top),
            input.back.saturating_sub(input.front),
        ],
    )
}

pub(super) fn copy_region(env: &mut Env<'_>) -> Result<(), Error> {
    let [context, dst, dst_sub, x, y, z, src, src_sub, area] =
        std::array::from_fn(|i| env.arg(i as u32));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            if null_device(env)? {
                return Ok(());
            }
            let area = (area != 0).then(|| read(env, area)).transpose()?;
            copy_region_args(env, dst, dst_sub, [x, y, z], src, src_sub, area)
        })
    })
}

pub(super) fn copy_region_args(
    env: &mut ServiceEnv<'_>,
    dst: u32,
    dst_sub: u32,
    at: [u32; 3],
    src: u32,
    src_sub: u32,
    area: Option<D3D11_BOX>,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let destination = Location::new(env, dst, dst_sub)?;
    let source = Location::new(env, src, src_sub)?;
    let (origin, size) = area.map_or(([0; 3], source.extent()), box_extent);
    submit_copy(env, source, destination, origin, at, size)?;
    note_copy(env, source, destination, origin, at, size);
    Ok(())
}

pub(super) fn update_resource(env: &mut Env<'_>) -> Result<(), Error> {
    let [
        context,
        resource,
        subresource,
        area,
        data,
        row_pitch,
        slice_pitch,
    ] = std::array::from_fn(|i| env.arg(i as u32));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            if null_device(env)? {
                return Ok(());
            }
            let area = (area != 0).then(|| read(env, area)).transpose()?;
            let Some(update) = Update::new(env, context, (resource, subresource), area)? else {
                return Ok(());
            };
            let pixels = Pixels::Guest {
                data: u64::from(data),
                row_pitch,
                slice_pitch,
            };
            upload(env, update, pixels)?;
            if crate::text::on_ext(env.ext) {
                update.note(env, u64::from(data), row_pitch);
            }
            Ok(())
        })
    })
}

pub(super) fn update_packed(
    env: &mut ServiceEnv<'_>,
    context: u32,
    target: (u32, u32),
    area: Option<D3D11_BOX>,
    bytes: &[u8],
) -> Result<(), Error> {
    context::with_context(env, context, |env| {
        let Some(update) = Update::new(env, context, target, area)? else {
            return Ok(());
        };
        upload(env, update, Pixels::Packed(bytes.to_vec()))
    })
}

/// The part of a subresource an UpdateSubresource replaces.
#[derive(Clone, Copy)]
pub(super) struct Update {
    destination: Location,
    origin: [u32; 3],
    size: [u32; 3],
}

/// The pixels of an [`Update`].
pub(super) enum Pixels {
    /// Rows a caller laid out in guest memory.
    Guest {
        data: u64,
        row_pitch: u32,
        slice_pitch: u32,
    },
    /// Rows with nothing between them, already read from the caller.
    Packed(Vec<u8>),
}

impl Update {
    /// Validate an update of `target`, or `None` where nothing is to change.
    pub(super) fn new(
        env: &ServiceEnv<'_>,
        context: u32,
        target: (u32, u32),
        area: Option<D3D11_BOX>,
    ) -> Result<Option<Self>, Error> {
        if null_context(env, context)? {
            return Ok(None);
        }
        let destination = Location::of(env, context, target)?;
        let extent = destination.extent();
        let (origin, size) = area.map_or(([0; 3], extent), box_extent);
        if size.contains(&0) {
            return Ok(None);
        }
        if (0..3).any(|i| {
            origin[i]
                .checked_add(size[i])
                .is_none_or(|end| end > extent[i])
        }) || destination.resource.usage() != Usage::Default
        {
            return Err(Error::InvalidArgument);
        }
        if let Resource::Texture(texture) = destination.resource
            && !aligned_box(texture, extent, origin, size)
        {
            return Err(Error::InvalidArgument);
        }
        Ok(Some(Self {
            destination,
            origin,
            size,
        }))
    }

    /// Note for text records that a completed update read its pixels at `data`.
    pub(super) fn note(&self, env: &ServiceEnv<'_>, data: u64, row_pitch: u32) {
        let Self {
            destination,
            origin,
            size,
        } = *self;
        let Resource::Texture(texture) = destination.resource else {
            return;
        };
        if let Some(mut plane) = texture_plane(texture, destination.subresource, data, row_pitch) {
            plane.size = [size[0] as i32, size[1] as i32];
            let write = key(env, destination.pointer, destination.subresource);
            let rect = Rect {
                x: origin[0],
                y: origin[1],
                w: size[0],
                h: size[1],
            };
            crate::text::uploaded_service(env, plane, write, rect);
        }
    }

    /// Bytes in a row, rows in a slice, and slices.
    pub(super) fn layout(&self) -> [u64; 3] {
        update_layout(self.destination.resource, self.size)
    }
}

fn update_layout(resource: Resource, size: [u32; 3]) -> [u64; 3] {
    let Resource::Texture(texture) = resource else {
        return [size[0].into(), 1, 1];
    };
    let format = texture.format();
    let units = u64::from(size[0].div_ceil(format.alignment[0].into()));
    let rows = size[1].div_ceil(format.alignment[1].into());
    let row = units * u64::from(format.aligned_unit_bytes);
    [row, rows.into(), size[2].into()]
}

pub(super) fn upload(
    env: &mut ServiceEnv<'_>,
    update: Update,
    pixels: Pixels,
) -> Result<(), Error> {
    let [row, rows, slices] = update.layout();
    let Update {
        destination,
        origin,
        size,
    } = update;
    let extent = destination.extent();
    if destination.resource.bind().contains(Bind::CONSTANT) {
        let mem = env.vm.mem();
        let source = execution(env.ext)?
            .gpu
            .uniform_window(size[0], |out| match &pixels {
                Pixels::Guest { data, .. } => {
                    mem.read(*data, out).map_err(|_| Error::InvalidArgument)
                }
                Pixels::Packed(bytes) => {
                    out.copy_from_slice(bytes);
                    Ok(())
                }
            })?;
        if size == extent {
            replace_constants(env, destination.pointer, source);
            return Ok(());
        }
        let backing = destination.acquire(env, true)?;
        let write = key(env, destination.pointer, destination.subresource);
        let range = u64::from(origin[0])..u64::from(origin[0] + size[0]);
        return execution(env.ext)?.append(
            Command::Transfer(ModernTransfer::CopyBufferWindow {
                source: BufferWindow::Uniform(source),
                destination: backing.buffer_window(range),
            }),
            extent_rect(extent),
            Some(write),
            write,
        );
    }
    let whole = origin == [0; 3] && size == extent;
    let backing = destination.acquire(env, !whole)?;
    let transfer = match (&backing, destination.resource) {
        (Backing::Buffer(buffer), Resource::Buffer(_)) if size[0] > 0 && size[0] <= 2 << 20 => {
            let mem = env.vm.mem();
            let source = execution(env.ext)?
                .gpu
                .uniform_window(size[0], |out| match &pixels {
                    Pixels::Guest { data, .. } => {
                        mem.read(*data, out).map_err(|_| Error::InvalidArgument)
                    }
                    Pixels::Packed(bytes) => {
                        out.copy_from_slice(bytes);
                        Ok(())
                    }
                })?;
            Some(ModernTransfer::CopyBufferWindow {
                source: BufferWindow::Uniform(source),
                destination: BufferRange {
                    buffer: buffer.clone(),
                    range: u64::from(origin[0])..u64::from(origin[0] + size[0]),
                }
                .into(),
            })
        }
        (Backing::Buffer(buffer), Resource::Buffer(_)) => {
            let bytes = match pixels {
                Pixels::Guest { data, .. } => {
                    let mut out = vec![0u8; size[0] as usize];
                    read_bytes_into(env, data, &mut out)?;
                    out
                }
                Pixels::Packed(bytes) => bytes,
            };
            let source = resource::upload(
                &execution(env.ext)?.gpu,
                &bytes,
                BufferUsage::COPY_SRC,
                u64::from(size[0]).next_multiple_of(4),
            )?;
            Some(ModernTransfer::CopyBuffer {
                source: BufferRange {
                    buffer: source,
                    range: 0..u64::from(size[0]),
                },
                destination: buffer.clone(),
                offset: u64::from(origin[0]),
            })
        }
        (_, Resource::Texture(texture)) => {
            let packed = match pixels {
                Pixels::Packed(bytes) => bytes,
                Pixels::Guest {
                    data,
                    row_pitch,
                    slice_pitch,
                } => {
                    let row_len = row as usize;
                    let total = (slices as usize)
                        .checked_mul(rows as usize)
                        .and_then(|n| n.checked_mul(row_len))
                        .ok_or(Error::InvalidArgument)?;
                    let mut packed = vec![0u8; total];
                    let mut dst = 0usize;
                    for z in 0..slices {
                        for y in 0..rows {
                            let offset = z * u64::from(slice_pitch) + y * u64::from(row_pitch);
                            let addr = data.checked_add(offset).ok_or(Error::InvalidArgument)?;
                            read_bytes_into(env, addr, &mut packed[dst..dst + row_len])?;
                            dst += row_len;
                        }
                    }
                    packed
                }
            };
            backing.upload_texture(
                &execution(env.ext)?.gpu,
                texture,
                destination.subresource,
                origin,
                size,
                &packed,
            )?
        }
        _ => unreachable!(),
    };
    if let Some(transfer) = transfer {
        let write = key(env, destination.pointer, destination.subresource);
        execution(env.ext)?.append_region(
            Command::Transfer(transfer),
            extent_rect(extent),
            Rect {
                x: origin[0],
                y: origin[1],
                w: size[0],
                h: size[1],
            },
            None,
            write,
        )?;
        destination.invalidate_indices(env);
        Ok(())
    } else {
        destination.written(env, &backing, whole)
    }
}

pub(super) fn stage_backing_view(
    env: &mut ServiceEnv<'_>,
    resource: u32,
    backing: &Backing,
    view: &View,
) -> Result<ImageView, Error> {
    let (resolved, uploads) = backing.view_staged(&execution(env.ext)?.gpu, view)?;
    for upload in uploads {
        let write = key(env, resource, upload.subresource);
        let extent = extent_rect([upload.extent[0], upload.extent[1], 1]);
        execution(env.ext)?.append(Command::Transfer(upload.transfer), extent, None, write)?;
    }
    Ok(resolved)
}

fn image_view(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    kind: ViewKind,
) -> Result<(ImageView, ResourceKey), Error> {
    let (resource, view) = context::owned(env, pointer)
        .and_then(Object::view)
        .ok_or(Error::InvalidArgument)?;
    if view.kind() != kind {
        return Err(Error::InvalidArgument);
    }
    let view = view.clone();
    let desc = description(env, resource)?;
    let subresource = view.subresources().mips.start;
    let key = key(env, resource, subresource);
    let backing = backing(env, resource, desc)?;
    if map::coherent(desc) {
        let table = table(env);
        let object = table.get_mut(&mut env.services.objects, resource).unwrap();
        if *object.dc().unwrap() != 0 {
            return Err(Error::InvalidArgument);
        }
        let access = if kind == ViewKind::ShaderResource {
            Access::Read
        } else {
            Access::Write
        };
        staging_access(env, resource, desc, subresource, &backing, access)?;
    }
    Ok((stage_backing_view(env, resource, &backing, &view)?, key))
}

fn view_rect(view: &ImageView) -> Rect {
    let extent = view.size();
    extent_rect([extent.width, extent.height, 1])
}

pub(super) fn clear_color(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, pointer, value_ptr) = (env.arg(0), env.arg(1), env.arg(2));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            if null_device(env)? {
                return Ok(());
            }
            let value = read::<[f32; 4]>(env, value_ptr)?;
            clear_color_args(env, pointer, value)
        })
    })
}

pub(super) fn clear_color_args(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    value: [f32; 4],
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let (view, key) = image_view(env, pointer, ViewKind::RenderTarget)?;
    let extent = view_rect(&view);
    for view in clear_slices(env, pointer, view)? {
        let command = Command::Transfer(ModernTransfer::ClearColor {
            value: color_clear_value(&view, value.map(f64::from)),
            view,
            area: None,
        });
        execution(env.ext)?.append(command, extent, None, key)?;
    }
    Ok(())
}

fn clear_slices(
    env: &ServiceEnv<'_>,
    pointer: u32,
    view: ImageView,
) -> Result<Vec<ImageView>, Error> {
    let (_, desc) = context::owned(env, pointer).and_then(Object::view).unwrap();
    let layers = desc.attachment_layers().len();
    if layers == 1 {
        return Ok(vec![view]);
    }
    (0..layers as u32)
        .map(|layer| draw::attachment_layer(&view, desc, layer))
        .collect()
}

pub(super) fn clear_depth(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, pointer, flags, depth, stencil) =
        (env.arg(0), env.arg(1), env.arg(2), env.arg(3), env.arg(4));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            clear_depth_args(env, pointer, flags, depth, stencil)
        })
    })
}

pub(super) fn clear_depth_args(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    flags: u32,
    depth: u32,
    stencil: u32,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let (view, key) = image_view(env, pointer, ViewKind::DepthStencil)?;
    let extent = view_rect(&view);
    for view in clear_slices(env, pointer, view)? {
        let command = Command::Transfer(ModernTransfer::ClearDepth {
            view,
            depth: (flags & 1 != 0).then(|| f32::from_bits(depth).clamp(0., 1.)),
            stencil: (flags & 2 != 0).then_some(stencil & 255),
        });
        execution(env.ext)?.append(command, extent, None, key)?;
    }
    Ok(())
}

fn resolve_view(
    env: &mut ServiceEnv<'_>,
    location: Location,
    format: adv_gpu::Format,
) -> Result<ImageView, Error> {
    let Backing::Image(image) = location.acquire(env, false)? else {
        return Err(Error::InvalidArgument);
    };
    let Resource::Texture(texture) = location.resource else {
        return Err(Error::InvalidArgument);
    };
    let region = resource::region(&image, texture, location.subresource);
    let format = if format == adv_gpu::Format::A8Unorm {
        adv_gpu::Format::R8Unorm
    } else {
        format
    };
    Ok(image.create_view(&adv_gpu::resource::ViewDesc {
        format: (image.desc().format != format).then_some(format),
        dimension: None,
        mips: region.mip..region.mip + 1,
        layers: region.layer..region.layer + 1,
        plane: 0,
    })?)
}

pub(super) fn resolve(env: &mut Env<'_>) -> Result<(), Error> {
    let [context, dst, dst_sub, src, src_sub, dxgi] = std::array::from_fn(|i| env.arg(i as u32));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            resolve_args(env, dst, dst_sub, src, src_sub, dxgi)
        })
    })
}

pub(super) fn resolve_args(
    env: &mut ServiceEnv<'_>,
    dst: u32,
    dst_sub: u32,
    src: u32,
    src_sub: u32,
    dxgi: u32,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let dest = Location::new(env, dst, dst_sub)?;
    if dest.resource.usage() != Usage::Default {
        return Err(Error::InvalidArgument);
    }
    let source = Location::new(env, src, src_sub)?;
    let format = resource::backing_format(execution(env.ext)?.gpu.device().caps(), dxgi)
        .ok_or(Error::InvalidArgument)?;
    let source_view = resolve_view(env, source, format)?;
    let destination = resolve_view(env, dest, format)?;
    let read = key(env, source.pointer, source.subresource);
    let write = key(env, dest.pointer, dest.subresource);
    let extent = view_rect(&destination);
    let caps = execution(env.ext)?.gpu.device().caps();
    if let Some(maxima) = resource::packed_resolve(caps, dxgi, format) {
        use adv_device::gpu::{ModernDraw, SlotBindings};
        let draw = ModernDraw::packed_resolve(destination, maxima)?;
        return execution(env.ext)?.append(
            Command::Draw(Box::new(crate::d3d11::recording::Draw {
                draw,
                vertex: SlotBindings::default(),
                fragment: SlotBindings {
                    images: [source_view].into(),
                    ..Default::default()
                },
                statistics: None,
            })),
            extent,
            Some(read),
            write,
        );
    }
    if cfg!(target_vendor = "apple") && resource::image_filter_needed(caps, format) {
        let execution = execution(env.ext)?;
        let pipeline = Arc::new(execution.gpu.prepare_image_filter(format, false, true)?);
        return filter_image(execution, pipeline, source_view, destination, read, write);
    }
    execution(env.ext)?.append(
        Command::Resolve {
            source: source_view,
            destination,
        },
        extent,
        Some(read),
        write,
    )
}

pub(super) fn generate_mips(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, pointer) = (env.arg(0), env.arg(1));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| generate_mips_args(env, pointer))
    })
}

pub(super) fn generate_mips_args(env: &mut ServiceEnv<'_>, pointer: u32) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let (mut view, key) = image_view(env, pointer, ViewKind::ShaderResource)?;
    let format = view.format();
    if resource::image_filter_needed(execution(env.ext)?.gpu.device().caps(), format) {
        let (resource, desc) = context::owned(env, pointer).and_then(Object::view).unwrap();
        let range = desc.subresources().clone();
        let Resource::Texture(texture) = description(env, resource)? else {
            unreachable!()
        };
        let image = view.image();
        let dimension = image.desc().dimension;
        let volume = dimension == adv_gpu::resource::Dimension::D3;
        let pipeline = Arc::new(
            execution(env.ext)?
                .gpu
                .prepare_image_filter(format, volume, false)?,
        );
        for layer in range.layers {
            for mip in range.mips.start + 1..range.mips.end {
                let slice = |mip| {
                    image.create_view(&adv_gpu::resource::ViewDesc {
                        format: (format != image.desc().format).then_some(format),
                        dimension: (dimension == adv_gpu::resource::Dimension::Cube)
                            .then_some(adv_gpu::resource::Dimension::D2),
                        mips: mip..mip + 1,
                        layers: layer..layer + 1,
                        plane: 0,
                    })
                };
                let subresource = layer * texture.levels() + mip;
                let read = self::key(env, resource, subresource - 1);
                let write = self::key(env, resource, subresource);
                filter_image(
                    execution(env.ext)?,
                    pipeline.clone(),
                    slice(mip - 1)?,
                    slice(mip)?,
                    read,
                    write,
                )?;
            }
        }
        return Ok(());
    }
    if view.format() == adv_gpu::Format::A8Unorm {
        let (_, desc) = context::owned(env, pointer).and_then(Object::view).unwrap();
        view = resource::image_view(view.image(), desc, adv_gpu::Format::R8Unorm)?;
    }
    let extent = view_rect(&view);
    execution(env.ext)?.append(Command::GenerateMips(view), extent, Some(key), key)
}

fn filter_image(
    execution: &mut Execution,
    pipeline: Arc<adv_device::gpu::Dispatch>,
    source: ImageView,
    destination: ImageView,
    read: ResourceKey,
    write: ResourceKey,
) -> Result<(), Error> {
    use adv_device::gpu::{DispatchArguments, SlotBindings, StorageBinding};
    let size = destination.size();
    let volume = destination.image().desc().dimension == adv_gpu::resource::Dimension::D3;
    let group = if volume { 4 } else { 8 };
    execution.append(
        Command::Dispatch(Box::new(crate::d3d11::recording::Compute {
            pipeline,
            bindings: SlotBindings {
                images: [source].into(),
                storage: [StorageBinding::Image(destination)].into(),
                ..Default::default()
            },
            arguments: DispatchArguments::Direct([
                size.width.div_ceil(group),
                size.height.div_ceil(group),
                if volume {
                    size.depth_or_layers.div_ceil(4)
                } else {
                    1
                },
            ]),
        })),
        extent_rect([size.width, size.height, 1]),
        Some(read),
        write,
    )
}

pub(super) fn flush_shared(env: &mut ServiceEnv<'_>) -> Result<(), Error> {
    execution(env.ext)?.barrier(Boundary::Flush)
}

pub(super) fn flush(env: &mut Env<'_>) -> Result<(), Error> {
    let context = env.arg(0);
    env.with_service_env(|env| context::with_context(env, context, flush_args))
}

pub(super) fn flush_args(env: &mut ServiceEnv<'_>) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    execution(env.ext)?.barrier(Boundary::Flush)
}

pub(super) fn clear_uav_uint(env: &mut Env<'_>) -> Result<(), Error> {
    clear_uav(env, true)
}

pub(super) fn clear_uav_float(env: &mut Env<'_>) -> Result<(), Error> {
    clear_uav(env, false)
}

fn clear_uav(env: &mut Env<'_>, integer: bool) -> Result<(), Error> {
    let (context, pointer, raw_ptr) = (env.arg(0), env.arg(1), env.arg(2));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            if null_device(env)? {
                return Ok(());
            }
            let raw = read::<[u32; 4]>(env, raw_ptr)?;
            clear_uav_args(env, pointer, raw, integer)
        })
    })
}

pub(super) fn clear_uav_args(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    raw: [u32; 4],
    integer: bool,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let (pointer, view) = context::owned(env, pointer)
        .and_then(Object::view)
        .ok_or(Error::InvalidArgument)?;
    let view = view.clone();
    if view.kind() != ViewKind::UnorderedAccess {
        return Err(Error::InvalidArgument);
    }
    let desc = description(env, pointer)?;
    let key = key(env, pointer, view.subresources().mips.start);
    let backing = backing(env, pointer, desc)?;
    uav::clear(execution(env.ext)?, key, desc, &view, backing, raw, integer)
}

mod uav;

pub(super) fn caps(ext: &Ext) -> Option<&adv_gpu::Caps> {
    ext.get::<State>()
        .execution
        .as_ref()
        .map(|execution| execution.gpu.device().caps())
}

/// How text records name `buffer`'s first subresource.
pub(super) fn text_store(env: &ServiceEnv<'_>, buffer: u32) -> Store {
    crate::text::resource(key(env, buffer, 0))
}

pub(super) fn present(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    source: [u32; 2],
    serial: u64,
    first: bool,
) -> Result<(bool, Option<u64>), adv_device::gpu::Error> {
    use adv_device::gpu::{Error as GpuError, Filter, Image};
    use adv_device::surface::SurfaceStore;
    let error = |error: Error| GpuError::Device(format!("D3D11 present: {:#x}", error.hresult()));
    let object = ops::object(env, table(env), pointer).map_err(error)?;
    let description = object
        .resource()
        .ok_or_else(|| error(Error::InvalidArgument))?;
    let device = object.device().unwrap();
    let Backing::Image(mut image) = backing(env, pointer, description).map_err(error)? else {
        return Err(error(Error::InvalidArgument));
    };
    let key = key(env, pointer, 0);
    let size = (source[0], source[1]);
    let other_presentations = env
        .ext
        .try_get::<SurfaceStore>()
        .map(|store| store.stats.presentations);
    let gamma = crate::dxgi::output_gamma(env.ext, device);
    let revision = gamma.map(|(revision, _)| revision);
    let gamma_update = gamma
        .filter(|(revision, _)| {
            env.ext
                .get::<State>()
                .execution
                .as_ref()
                .unwrap()
                .gamma
                .as_ref()
                .is_none_or(|(old, pass)| old != revision || pass.size() != size)
        })
        .map(|(_, curve)| *curve);
    let shared = env
        .ext
        .get::<crate::dxgi::swap::Services>()
        .completed
        .is_some();
    let (state, mut store) = if shared {
        let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
        (state, Some(store))
    } else {
        (env.ext.get_mut::<State>(), None)
    };
    let execution = state
        .execution
        .as_mut()
        .ok_or_else(|| error(Error::Device))?;
    let damage = if first
        || execution.other_presentations != other_presentations
        || execution.present_gamma != revision
    {
        Some(Region::whole(size))
    } else {
        execution.recording.damage(key, size)
    };
    let pixels = damage.as_ref().map_or(0, Region::area);
    let publish = damage.is_some();
    if publish {
        execution.gpu.try_admit_present()?;
    }
    if let Some(curve) = gamma_update {
        let pass = gamma::Pass::new(&execution.gpu, size, curve).map_err(error)?;
        execution.gamma = Some((revision.unwrap(), pass));
    } else if revision.is_none() {
        execution.gamma = None;
    }
    let target = execution
        .present_target
        .as_ref()
        .filter(|target| (target.image.width(), target.image.height()) == size)
        .cloned();
    let new_target = target.is_none();
    let (target, submitted) = execution.gpu.with_nonblocking_admission(|gpu| {
        let commands = execution.recording.submit(gpu)?;
        if !publish && !execution.verify_frames {
            if commands {
                gpu.flush()?;
            }
            return Ok((None, commands));
        }
        if image.desc().samples > 1 {
            let resolved = gpu
                .device()
                .create_image(&adv_gpu::resource::ImageDesc {
                    samples: 1,
                    usage: adv_gpu::resource::Usage::COLOR
                        | adv_gpu::resource::Usage::SAMPLED
                        | adv_gpu::resource::Usage::COPY_SRC
                        | adv_gpu::resource::Usage::COPY_DST,
                    ..*image.desc()
                })
                .map_err(|error| GpuError::Device(error.to_string()))?;
            gpu.resolve(image.view().clone(), resolved.view().clone())?;
            image = resolved;
        }
        let target = match target {
            Some(target) => target,
            None => gpu.presentation_target(size.0, size.1, false)?,
        };
        let copies = if execution.verify_frames {
            vec![extent_rect([size.0, size.1, 1]).into()]
        } else {
            damage.as_ref().unwrap().rects()
        };
        let source = if let Some((_, pass)) = &execution.gamma {
            pass.apply(gpu, &image, &copies)?;
            pass.image.clone()
        } else {
            Image::from_native(image)
        };
        for rect in copies {
            gpu.blit(
                &source,
                rect.into(),
                &target.image,
                rect.into(),
                Filter::Nearest,
            )?;
        }
        if execution.verify_frames {
            let changed = damage.clone().unwrap_or_else(|| Region::empty(size));
            execution
                .recording
                .verify(gpu, &target.image, changed, execution.wake.clone())?;
        }
        Ok((Some(target), true))
    })?;
    let gpu = &mut execution.gpu;
    let completed = if let Some(damage) = damage {
        let target = target.as_ref().unwrap();
        if let Some(store) = &mut store {
            let id = if let Some((_, id)) = execution.present_surface {
                if new_target {
                    store
                        .replace_native(id, target.clone())
                        .map_err(GpuError::Invalid)?;
                }
                id
            } else {
                store
                    .insert_native(target.clone())
                    .map_err(GpuError::Invalid)?
            };
            gpu.with_nonblocking_admission(|gpu| store.present_native(id, Some(damage), gpu))
                .map_err(GpuError::Invalid)?;
            execution.present_surface = Some((pointer, id));
            Some(store.stats.presentations)
        } else {
            gpu.present_admitted(&target.image, damage, serial, Arc::new([]), Arc::new([]));
            None
        }
    } else if let Some(store) = &mut store {
        let (_, id) = execution.present_surface.unwrap();
        Some(store.repeat_native_frame(id)?)
    } else {
        None
    };
    if let Some(target) = target {
        execution.present_target = Some(target);
        execution.present_gamma = revision;
    }
    execution.other_presentations = completed.or(other_presentations);
    let serial = completed.unwrap_or(serial);
    execution
        .recording
        .presented(key, size, serial, pixels, submitted);
    ops::object(env, table(env), device)
        .map_err(error)?
        .device_state()
        .unwrap()
        .captures
        .borrow_mut()
        .clear();
    Ok((publish, completed))
}

pub(super) fn capture(ext: &mut Ext) -> Result<adv_device::frame::Waker, Error> {
    Ok(execution(ext)?.gpu.waker())
}

pub(super) fn copy_capture(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    description: Resource,
    frame: &adv_device::frame::Captured,
) -> Result<(), Error> {
    use adv_device::gpu::Image;
    use adv_gpu::resource::Usage as GpuUsage;
    let Resource::Texture(texture) = description else {
        return Err(Error::InvalidArgument);
    };
    if texture.layers() != 1 || texture.levels() != 1 || texture.samples() != 1 {
        return Err(Error::InvalidArgument);
    }
    let location = Location {
        pointer,
        subresource: 0,
        resource: description,
    };
    let dest = location.acquire(env, false)?;
    let Backing::Image(image) = &dest else {
        return Err(Error::InvalidArgument);
    };
    let execution = execution(env.ext)?;
    execution.recording.submit(&mut execution.gpu)?;
    let gpu = &mut execution.gpu;
    let source = gpu.image(frame.width, frame.height)?;
    let source_rect = extent_rect([frame.width, frame.height, 1]);
    gpu.upload(&source, source_rect, frame.width * 4, &frame.bgra)?;
    let converted = gpu.device().create_image(&adv_gpu::resource::ImageDesc {
        usage: GpuUsage::COLOR | GpuUsage::COPY_SRC,
        ..*image.desc()
    })?;
    gpu.point_copy(&source, &Image::from_native(converted.clone()))?;
    gpu.transfer(ModernTransfer::CopyImage {
        source: resource::region(&converted, texture, 0),
        destination: resource::region(image, texture, 0),
    })?;
    location.written(env, &dest, true)
}

pub(super) fn clear_view(env: &mut Env<'_>) -> Result<(), Error> {
    let [context, pointer, value_ptr, rectangles, count] =
        std::array::from_fn(|i| env.arg(i as u32));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            if null_device(env)? {
                return Ok(());
            }
            let value = read::<[f32; 4]>(env, value_ptr)?;
            let rects = if count == 0 {
                Vec::new()
            } else {
                array::<RECT>(env, rectangles, count)?
            };
            clear_view_args(env, pointer, value, &rects)
        })
    })
}

pub(super) fn clear_view_args(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    value: [f32; 4],
    rects: &[RECT],
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    let value = value.map(f64::from);
    let kind = context::owned(env, pointer)
        .and_then(Object::view)
        .map(|(_, view)| view.kind())
        .ok_or(Error::InvalidArgument)?;
    if matches!(kind, ViewKind::DepthStencil | ViewKind::ShaderResource) {
        return Err(Error::InvalidArgument);
    }
    let (view, key) = image_view(env, pointer, kind)?;
    let extent = view_rect(&view);
    let rectangles = if rects.is_empty() {
        vec![extent]
    } else {
        rects
            .iter()
            .copied()
            .map(|rect| {
                let left = rect.left.max(0);
                let top = rect.top.max(0);
                Rect {
                    x: left as u32,
                    y: top as u32,
                    w: rect.right.saturating_sub(left).max(0) as u32,
                    h: rect.bottom.saturating_sub(top).max(0) as u32,
                }
                .clipped(extent)
            })
            .collect()
    };
    let views = clear_slices(env, pointer, view)?;
    let execution = execution(env.ext)?;
    for rect in rectangles.into_iter().filter(|rect| !rect.empty()) {
        for view in &views {
            let writes = [(key, false)];
            let command = Command::Transfer(ModernTransfer::ClearColor {
                view: view.clone(),
                value: color_clear_value(view, value),
                area: Some(rect.into()),
            });
            execution.recording.append(
                &mut execution.gpu,
                command,
                Effects {
                    extent,
                    bounds: rect,
                    key: 0,
                    reads: &[],
                    writes: &writes,
                    retained_bytes: 0,
                },
            )?;
        }
    }
    Ok(())
}

fn color_clear_value(view: &ImageView, mut value: [f64; 4]) -> [f64; 4] {
    if view.image().desc().format == adv_gpu::Format::A8Unorm {
        value[0] = value[3];
    }
    value
}

pub(super) fn check(ext: &Ext) -> Result<(), Error> {
    if let Some(execution) = ext.get::<State>().execution.as_ref() {
        execution.gpu.check()?;
    }
    Ok(())
}

fn stream_cursor(env: &mut ServiceEnv<'_>, pointer: u32) -> Result<BufferRange, Error> {
    let cursor = table(env)
        .get_mut(&mut env.services.objects, pointer)
        .and_then(Object::stream_cursor)
        .ok_or(Error::InvalidArgument)?;
    let buffer = if let Some(buffer) = cursor {
        buffer.clone()
    } else {
        let usage = BufferUsage::STORAGE | BufferUsage::COPY_DST;
        let buffer = resource::upload(&execution(env.ext)?.gpu, &[], usage, 4)?;
        *cursor = Some(buffer.clone());
        buffer
    };
    Ok(BufferRange {
        buffer,
        range: 0..4,
    })
}

pub(super) fn reset_stream_cursors(
    env: &mut ServiceEnv<'_>,
    context: u32,
    output: &super::super::state::StreamOutput,
) -> Result<(), Error> {
    if null_context(env, context)? {
        return Ok(());
    }
    for (&pointer, offset) in output.buffers.iter().zip(output.offsets) {
        if pointer == 0 || offset == u32::MAX {
            continue;
        }
        let cursor = stream_cursor(env, pointer)?;
        let key = key(env, pointer, 0);
        let transfer = ModernTransfer::FillBuffer {
            destination: cursor,
            value: offset,
        };
        execution(env.ext)?.append(
            Command::Transfer(transfer),
            extent_rect([4, 1, 1]),
            None,
            key,
        )?;
    }
    Ok(())
}

pub(super) fn counter_buffer(env: &mut ServiceEnv<'_>, pointer: u32) -> Result<Buffer, Error> {
    let table = table(env);
    let counter = table
        .get_mut(&mut env.services.objects, pointer)
        .and_then(Object::counter)
        .ok_or(Error::InvalidArgument)?;
    if let Some(buffer) = counter {
        return Ok(buffer.clone());
    }
    let usage = BufferUsage::STORAGE | BufferUsage::COPY_SRC | BufferUsage::COPY_DST;
    let buffer = resource::upload(&execution(env.ext)?.gpu, &[], usage, 4)?;
    *counter = Some(buffer.clone());
    Ok(buffer)
}

pub(super) fn reset_counter_values(
    env: &mut ServiceEnv<'_>,
    context: u32,
    counters: impl IntoIterator<Item = (u32, u32)>,
) -> Result<(), Error> {
    if null_context(env, context)? {
        return Ok(());
    }
    for (pointer, value) in counters {
        if value == u32::MAX
            || !context::bindings::owned(env, context, pointer)
                .and_then(Object::view)
                .is_some_and(|(_, view)| view.has_counter())
        {
            continue;
        }
        let buffer = counter_buffer(env, pointer)?;
        let key = key(env, pointer, 0);
        let command = Command::Transfer(ModernTransfer::FillBuffer {
            destination: BufferRange {
                buffer,
                range: 0..4,
            },
            value,
        });
        execution(env.ext)?.append(command, extent_rect([4, 1, 1]), None, key)?;
    }
    Ok(())
}

pub(super) fn copy_structure_count(env: &mut Env<'_>) -> Result<(), Error> {
    let (context, destination, offset, view) = (env.arg(0), env.arg(1), env.arg(2), env.arg(3));
    env.with_service_env(|env| {
        context::with_context(env, context, |env| {
            copy_structure_count_args(env, destination, offset, view)
        })
    })
}

pub(super) fn copy_structure_count_args(
    env: &mut ServiceEnv<'_>,
    destination: u32,
    offset: u32,
    view: u32,
) -> Result<(), Error> {
    if null_device(env)? {
        return Ok(());
    }
    if !context::owned(env, view)
        .and_then(Object::view)
        .is_some_and(|(_, view)| view.has_counter())
    {
        return Err(Error::InvalidArgument);
    }
    let desc = description(env, destination)?;
    let Resource::Buffer(buffer) = desc else {
        return Err(Error::InvalidArgument);
    };
    if !offset.is_multiple_of(4)
        || offset.checked_add(4).is_none_or(|end| end > buffer.size())
        || desc.usage() == Usage::Immutable
    {
        return Err(Error::InvalidArgument);
    }
    let location = Location::new(env, destination, 0)?;
    let backing = location.acquire(env, true)?;
    let counter = counter_buffer(env, view)?;
    let source = key(env, view, 0);
    let target = key(env, destination, 0);
    let command = Command::Transfer(ModernTransfer::CopyBufferWindow {
        source: BufferRange {
            buffer: counter,
            range: 0..4,
        }
        .into(),
        destination: backing.buffer_window(u64::from(offset)..u64::from(offset) + 4),
    });
    execution(env.ext)?.append(
        command,
        extent_rect(location.extent()),
        Some(source),
        target,
    )?;
    location.written(env, &backing, false)
}
