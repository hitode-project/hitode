//! Resolve guest resources to typed GPU commands and order staging transfers.
use super::*;

mod draw;
pub(in crate::d3d11) use draw::{BufferCaptures, ShaderVariants};
mod gamma;
mod queries;
use crate::d3d11::{
    desc::{Bind, Texture, Usage},
    object::{Observed, PendingStaging, PreReadback, StagingImage},
    recording::{Boundary, Command, DEPTH, Effects, Recording, ResourceKey, STENCIL},
    resource::{self, Backing, GuestRows, Pixels},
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
use std::{
    collections::btree_map::Entry,
    rc::Rc,
    sync::{Arc, mpsc::TryRecvError},
};

pub(super) struct Execution {
    gpu: Gpu,
    pub(super) wake: Option<adv_sync::WakeEvent>,
    events: Vec<(u32, Rc<queries::SharedCompletion>)>,
    present_waits: Vec<PresentWait>,
    map_waits: Vec<Rc<MapWait>>,
    pub(super) recording: Recording,
    active_queries: BTreeMap<(u64, u64), u32>,
    deferred_queries: BTreeMap<(u64, u64), queries::DeferredQuery>,
    /// True when commands have been encoded onto `gpu` since the last submission boundary.
    gpu_queued_since_submit: bool,
    /// Shared completion fence for the most recent submission boundary, while no newer
    /// GPU commands have been encoded since that submission.
    last_completion: Option<Rc<queries::SharedCompletion>>,
    timestamp_disjoint: Option<(u64, bool)>,
    zero_constants: Option<UniformWindow>,
    readback_pool: Vec<Buffer>,
    samplers: rustc_hash::FxHashMap<adv_gpu::resource::SamplerDesc, adv_gpu::Sampler>,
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
        let verify_frames = std::env::var("ADV_VERIFY_FRAMES").as_deref() == Ok("1");
        Self {
            #[cfg(feature = "d3d9-counters")]
            initial_creations: gpu.device().resource_creations(),
            #[cfg(feature = "d3d9-counters")]
            initial_descriptor_work: gpu.device().descriptor_work(),
            gpu,
            wake: None,
            events: Vec::new(),
            present_waits: Vec::new(),
            map_waits: Vec::new(),
            recording: Recording::new(verify_frames),
            active_queries: BTreeMap::new(),
            deferred_queries: BTreeMap::new(),
            gpu_queued_since_submit: false,
            last_completion: None,
            timestamp_disjoint: None,
            zero_constants: None,
            readback_pool: Vec::new(),
            samplers: rustc_hash::FxHashMap::default(),
            present_target: None,
            present_surface: None,
            present_gamma: None,
            gamma: None,
            verify_frames,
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
        let gpu = &self.gpu;
        self.events
            .retain(|(event, completion)| match completion.poll(gpu) {
                Ok(true) => {
                    ready.push(*event);
                    false
                }
                Ok(false) => true,
                Err(_) => false,
            });
        ready
    }

    pub(super) fn sampler(
        &mut self,
        desc: adv_gpu::resource::SamplerDesc,
    ) -> Result<adv_gpu::Sampler, Error> {
        if let Some(sampler) = self.samplers.get(&desc) {
            return Ok(sampler.clone());
        }
        let sampler = self.gpu.device().sampler(&desc)?;
        self.samplers.insert(desc, sampler.clone());
        Ok(sampler)
    }

    pub(super) fn trim(&mut self) {
        self.zero_constants = None;
        self.readback_pool.clear();
        self.prune_completed_queries();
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
            usage: BufferUsage::COPY_SRC | BufferUsage::COPY_DST,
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

    pub(super) fn ready_maps(
        &mut self,
        table: Table,
        objects: &mut adv_machine::Objects,
        contexts: &[adv_machine::sched::Context],
    ) -> smallvec::SmallVec<[u32; 1]> {
        let mut ready = smallvec::SmallVec::new();
        if self.map_waits.is_empty() {
            return ready;
        }
        self.map_waits.retain(|wait| {
            // An exited thread drops its continuation without resuming.
            if Rc::strong_count(wait) == 1 {
                objects.close(wait.event);
                return false;
            }
            if matches!(
                objects.get(wait.event),
                Some(WaitObject::Event {
                    signaled: false,
                    ..
                })
            ) && !matches!(wait.ready(table, objects, contexts), Ok(false))
            {
                ready.push(wait.event);
            }
            true
        });
        ready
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
        bounds: Rect,
        read: Option<ResourceKey>,
        write: ResourceKey,
    ) -> Result<(), Error> {
        self.append_region(command, bounds, read, (write, false))
    }

    /// `write` says whether the command replaces the whole allocation.
    fn append_region(
        &mut self,
        command: Command,
        bounds: Rect,
        read: Option<ResourceKey>,
        write: (ResourceKey, bool),
    ) -> Result<(), Error> {
        self.recording.append(
            &mut self.gpu,
            command,
            Effects {
                bounds,
                reads: read.as_slice(),
                writes: &[write],
                retained_bytes: 0,
            },
        )?;
        Ok(())
    }

    fn note_gpu_queued(&mut self) {
        self.gpu_queued_since_submit = true;
        self.last_completion = None;
    }

    fn note_gpu_submitted(&mut self, completion: Option<Rc<queries::SharedCompletion>>) {
        self.gpu_queued_since_submit = false;
        self.recording.gpu_dirty = false;
        self.last_completion = completion;
    }

    fn has_gpu_queued(&self) -> bool {
        self.gpu_queued_since_submit || self.recording.gpu_dirty
    }

    fn last_or_submit_completion(&mut self) -> Result<Rc<queries::SharedCompletion>, Error> {
        if !self.has_gpu_queued()
            && let Some(completion) = &self.last_completion
        {
            return Ok(completion.clone());
        }
        let completion = Rc::new(queries::SharedCompletion::new(self.gpu.completion()?));
        self.note_gpu_submitted(Some(completion.clone()));
        Ok(completion)
    }

    fn barrier(&mut self, reason: Boundary) -> Result<(), Error> {
        if matches!(reason, Boundary::Flush) {
            self.recording.submit(&mut self.gpu)?;
            self.mark_queries_queued();
            if self.has_queued_queries() {
                self.submit_queued_queries()?;
            } else if self.has_gpu_queued() {
                self.gpu.flush()?;
                self.note_gpu_submitted(None);
            }
            return Ok(());
        }
        self.recording.flush(&mut self.gpu, reason)?;
        self.mark_queries_queued();
        Ok(())
    }

    fn mark_queries_queued(&mut self) {
        for state in self.deferred_queries.values_mut() {
            if matches!(state, queries::DeferredQuery::Unsubmitted) {
                *state = queries::DeferredQuery::Queued;
            }
        }
    }

    fn prune_completed_queries(&mut self) {
        let gpu = &self.gpu;
        self.deferred_queries.retain(|_, state| {
            !matches!(
                state,
                queries::DeferredQuery::Submitted(completion)
                    if matches!(completion.poll(gpu), Ok(true))
            )
        });
    }

    fn complete_queued_queries(&mut self) {
        let gpu = &self.gpu;
        self.deferred_queries.retain(|_, state| match state {
            queries::DeferredQuery::Queued => false,
            queries::DeferredQuery::Submitted(completion) => {
                !matches!(completion.poll(gpu), Ok(true))
            }
            queries::DeferredQuery::Unsubmitted => true,
        });
    }

    fn has_queued_queries(&self) -> bool {
        self.deferred_queries.values().any(|state| {
            matches!(
                state,
                queries::DeferredQuery::Unsubmitted | queries::DeferredQuery::Queued
            )
        })
    }

    fn submit_deferred_queries(&mut self) -> Result<(), Error> {
        self.prune_completed_queries();
        let mut any_unsubmitted = false;
        let mut any_pending = false;
        for state in self.deferred_queries.values() {
            match state {
                queries::DeferredQuery::Unsubmitted => {
                    any_unsubmitted = true;
                    any_pending = true;
                }
                queries::DeferredQuery::Queued => any_pending = true,
                queries::DeferredQuery::Submitted(_) => (),
            }
        }
        if !any_pending {
            return Ok(());
        }
        if any_unsubmitted {
            self.recording.submit(&mut self.gpu)?;
        }
        let completion = self.last_or_submit_completion()?;
        for state in self.deferred_queries.values_mut() {
            if matches!(
                state,
                queries::DeferredQuery::Unsubmitted | queries::DeferredQuery::Queued
            ) {
                *state = queries::DeferredQuery::Submitted(completion.clone());
            }
        }
        Ok(())
    }

    fn attach_completion(&mut self, completion: Rc<queries::SharedCompletion>) {
        self.note_gpu_submitted(Some(completion.clone()));
        self.mark_queries_queued();
        self.prune_completed_queries();
        for state in self.deferred_queries.values_mut() {
            if matches!(state, queries::DeferredQuery::Queued) {
                *state = queries::DeferredQuery::Submitted(completion.clone());
            }
        }
    }

    fn attach_present_completion(&mut self, present_seq: u64) {
        self.attach_completion(Rc::new(queries::SharedCompletion::present(present_seq)));
    }

    fn submit_queued_queries(&mut self) -> Result<(), Error> {
        self.prune_completed_queries();
        if !self
            .deferred_queries
            .values()
            .any(|state| matches!(state, queries::DeferredQuery::Queued))
        {
            return Ok(());
        }
        let completion = self.last_or_submit_completion()?;
        for state in self.deferred_queries.values_mut() {
            if matches!(state, queries::DeferredQuery::Queued) {
                *state = queries::DeferredQuery::Submitted(completion.clone());
            }
        }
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
    execution.mark_queries_queued();
    let completion = Rc::new(queries::SharedCompletion::new(
        execution.gpu.completion_with_wake(execution.wake.clone())?,
    ));
    execution.attach_completion(completion.clone());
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
                Pixels::Packed(bytes),
            )?,
            _ => unreachable!(),
        };
        if let Some(transfer) = transfer {
            execution.gpu.transfer(transfer)?;
            execution.note_gpu_queued();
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

// The copy and its fence stay with the resource. A Map has no effects until
// it can publish in one turn, so overlapping calls can run before it.
struct MapWait {
    event: u32,
    thread: adv_machine::CtxId,
    abandoned: std::cell::Cell<Option<adv_machine::CtxId>>,
    context: u32,
    pointer: u32,
    subresource: u32,
    context_key: (u64, u64),
    resource_key: (u64, u64),
}

impl MapWait {
    fn ready(
        &self,
        table: Table,
        objects: &mut adv_machine::Objects,
        contexts: &[adv_machine::sched::Context],
    ) -> Result<bool, Error> {
        if table.key(objects, self.context) != Some(self.context_key)
            || table.key(objects, self.pointer) != Some(self.resource_key)
        {
            return Err(Error::InvalidArgument);
        }
        let state = table
            .get(objects, self.context)
            .and_then(Object::device)
            .and_then(|device| table.get(objects, device))
            .and_then(Object::device_state)
            .ok_or(Error::InvalidArgument)?;
        if state.multithreaded
            && let Some(WaitObject::Mutex {
                owner: Some(owner), ..
            }) = objects.get(state.thread_lock)
            && *owner != self.thread
            && self.abandoned.get() != Some(*owner)
        {
            // Win32 keeps retired contexts and their mutex owner IDs. Remember
            // that specific ID for the continuation, which has no context list.
            if !contexts.get(*owner as usize).is_some_and(|c| c.is_done()) {
                return Ok(false);
            }
            self.abandoned.set(Some(*owner));
        }
        let object = table.get_mut(objects, self.pointer).unwrap();
        if let Some(pending) = object.pending().get_mut(&self.subresource)
            && pending.readback.is_some()
        {
            match pending.wait(false) {
                Err(Error::Map(map::Error::StillDrawing)) => return Ok(false),
                result => result?,
            }
        }
        Ok(true)
    }

    fn block(
        self: Rc<Self>,
        then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
    ) -> ServiceOutcome {
        ServiceOutcome::block(
            Wait::Object {
                handle: self.event,
                deadline: None,
            },
            move |env, _| {
                let table = table(env);
                // The lock or the pending copy may have changed after the grant.
                let ready = self.ready(table, &mut env.services.objects, &[]);
                if matches!(ready, Ok(false)) {
                    env.services.reset_event(self.event);
                    return self.block(then);
                }
                env.services.objects.close(self.event);
                let Ok(execution) = execution(env.ext) else {
                    return call(Err(Error::Device));
                };
                execution.map_waits.retain(|w| w.event != self.event);
                if let Err(error) = ready.and_then(|_| execution.gpu.check().map_err(Error::from)) {
                    return call(Err(error));
                }
                with_context(env, self.context, then)
            },
        )
    }
}

pub(super) fn wait_for_map(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
    then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let table = table(env);
    let context = context::current_id(env);
    let Ok(device) = device_state(env) else {
        return call(Err(Error::InvalidArgument));
    };
    // Enter spans guest calls. Do not introduce a scheduling point inside
    // the caller's explicit critical section.
    let entered = matches!(env.services.objects.get(device.thread_lock),
        Some(WaitObject::Mutex { owner: Some(owner), .. }) if *owner == env.context);
    let objects = &mut env.services.objects;
    let event = if entered {
        0
    } else {
        objects.insert(WaitObject::Event {
            manual_reset: true,
            signaled: false,
        })
    };
    if event == 0 {
        let object = table.get_mut(objects, pointer).unwrap();
        if let Err(error) = object.pending().get_mut(&subresource).unwrap().wait(true) {
            return call(Err(error));
        }
        return then(env);
    }
    let wait = Rc::new(MapWait {
        event,
        thread: env.context,
        abandoned: Default::default(),
        context,
        pointer,
        subresource,
        context_key: table.key(objects, context).unwrap(),
        resource_key: table.key(objects, pointer).unwrap(),
    });
    let execution = env.ext.get_mut::<State>().execution.as_mut().unwrap();
    execution.map_waits.push(wait.clone());
    wait.block(then)
}

impl PendingStaging {
    pub(super) fn wait(&mut self, wait: bool) -> Result<(), Error> {
        let Some(completion) = &self.ready else {
            return Ok(());
        };
        if wait {
            completion.recv().map_err(|_| Error::Device)?;
        } else {
            match completion.try_recv() {
                Ok(()) => (),
                Err(TryRecvError::Empty) => return Err(map::Error::StillDrawing.into()),
                Err(TryRecvError::Disconnected) => return Err(Error::Device),
            }
        }
        self.ready = None;
        Ok(())
    }
}

impl PreReadback {
    /// The completion orders this CPU read. Only the texels, never pitch
    /// padding, belong to the copy.
    fn publish(&self, mem: &mut dyn GuestMem, dst: u64, pitch: u32) -> Result<(), Error> {
        let source = &self.transfer;
        let len = u64::from(source.row_pitch) * u64::from(source.rows);
        let readback = source.buffer.mapped_prefix(len).unwrap();
        // SAFETY: Map waited for the writing submission and retains the buffer.
        let bytes = unsafe { readback.as_ref() };
        let row = self.row as usize;
        if self.row == pitch && pitch == source.row_pitch {
            return mem.write(dst, bytes).map_err(|_| Error::InvalidArgument);
        }
        let rows = bytes.chunks_exact(source.row_pitch as usize);
        let size = pitch as usize * source.rows as usize;
        if let Some(out) = mem.writable_bytes(dst, size) {
            for (to, from) in out.chunks_exact_mut(pitch as usize).zip(rows) {
                to[..row].copy_from_slice(&from[..row]);
            }
        } else {
            for (i, from) in rows.enumerate() {
                mem.write(dst + i as u64 * u64::from(pitch), &from[..row])
                    .map_err(|_| Error::InvalidArgument)?;
            }
        }
        Ok(())
    }
}

pub(super) fn map_staging(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    subresource: u32,
    access: map::Access,
    wait: bool,
    suspend: bool,
) -> Result<Option<map::MappedSubresource>, Error> {
    let table = table(env);
    let object = table.get_mut(&mut env.services.objects, pointer).unwrap();
    let storage = object.shadow();
    let layout = storage.layout(subresource);
    let base = storage.pointer();
    let Entry::Occupied(mut pending) = object.pending().entry(subresource) else {
        return Ok(None);
    };
    let entry = pending.get_mut();
    // A regular download will order itself after the pending write.
    if entry.readback.is_none() && wait {
        return Ok(None);
    }
    let block_host = wait && (!suspend || execution(env.ext)?.wake.is_none());
    entry.wait(block_host)?;
    let Some(rb) = &entry.readback else {
        pending.remove();
        return Ok(None);
    };
    rb.publish(env.vm.mem_mut(), layout.slice(base, 0), layout.row_pitch())?;
    let rb = pending.remove().readback.unwrap();
    let execution = execution(env.ext)?;
    #[cfg(feature = "d3d9-counters")]
    execution
        .gpu
        .count_readback(u64::from(rb.row) * u64::from(rb.transfer.rows));
    let image = rb.image;
    // A queued upload still owns a GPU read beyond this completion.
    if image != StagingImage::UploadQueued {
        if rb.source.is_some() {
            object.observed().insert(subresource, rb);
        } else {
            execution.return_readback_buffer(rb.transfer.buffer);
        }
    }
    let resource = object.resource().unwrap();
    let storage = object.mapping().unwrap();
    storage.clear_needs_zero(subresource);
    // The whole shadow was just published. If the staging image missed
    // the copy, the next GPU access must upload even a read-only Map.
    let access = if image == StagingImage::Stale || access != map::Access::Read {
        Access::Write
    } else {
        Access::Read
    };
    let mapped = storage.cpu_access(subresource, access, |_, _, _| Ok::<_, Error>(()))?;
    Shadow {
        base,
        layout,
        slice: 0,
        text: shadow_text(env, pointer, subresource),
    }
    .noted(
        env.ext,
        resource,
        subresource,
        &[layout.full()],
        MoveKind::Readback,
    );
    Ok(Some(mapped))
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
        execution.note_gpu_submitted(None);
        execution.complete_queued_queries();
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
    let object = table.get_mut(&mut env.services.objects, pointer).unwrap();
    // A partial overwrite also acquires the previous contents for reading.
    if let (Resource::Texture(texture), Backing::Image(image)) = (resource, backing)
        && let Some(rb) = object
            .pending()
            .get_mut(&subresource)
            .and_then(|e| e.readback.as_mut())
        && rb.image == StagingImage::Stale
    {
        let execution = execution(env.ext)?;
        execution.barrier(Boundary::Map)?;
        execution.gpu.transfer(ModernTransfer::Upload {
            source: rb.transfer.clone(),
            destination: resource::region(image, texture, subresource),
        })?;
        execution.note_gpu_queued();
        execution.recording.replaced(key.0);
        rb.image = StagingImage::UploadQueued;
        object.mapping().unwrap().staging_gpu_overwrite(subresource);
    }
    let store = object.mapping().unwrap();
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
            )?;
            self::execution(env.ext)?.recording.replaced(key.0);
            Ok(())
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
        let pitch = shadow.layout.row_pitch();
        let data = shadow.layout.slice(shadow.base, shadow.slice)
            + u64::from(rect.y) * u64::from(pitch)
            + u64::from(rect.x * unit);
        let rows = GuestRows::new(mem, data, [row.into(), rect.h.into(), 1], (pitch, 0))?;
        let pixels = Pixels::Guest(mem, rows);
        let transfer = match (backing, resource) {
            (Backing::Buffer(destination), Resource::Buffer(_)) => ModernTransfer::CopyBuffer {
                source: BufferRange {
                    buffer: resource::upload(
                        &execution.gpu,
                        &pixels.packed()?,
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
                resource::texture_transfer(&execution.gpu, texture, destination, pixels)?
            }
            (Backing::Blocks(blocks), Resource::Texture(_)) => {
                blocks.write(
                    subresource,
                    [rect.x * 4, rect.y * 4, shadow.slice],
                    [rect.w * 4, rect.h * 4, 1],
                    &pixels.packed()?,
                );
                continue;
            }
            _ => unreachable!(),
        };
        execution.gpu.transfer(transfer)?;
        execution.note_gpu_queued();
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
                let key = key(env, self.pointer, self.subresource);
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
                    )?;
                    execution(env.ext)?.recording.replaced(key.0);
                    Ok::<_, Error>(())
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
        if whole
            && let (Backing::Image(image), Resource::Texture(texture)) = (backing, self.resource)
            && self.pre_readback(
                env,
                texture,
                self,
                resource::region(image, texture, self.subresource),
                StagingImage::Current,
            )?
        {
            return Ok(());
        }
        execution(env.ext)?.barrier(Boundary::Map)?;
        self.complete_staging(env, None)
    }

    fn pre_readback(
        self,
        env: &mut ServiceEnv<'_>,
        texture: Texture,
        from: Self,
        source: adv_device::gpu::ImageRegion,
        image: StagingImage,
    ) -> Result<bool, Error> {
        let format = source.image.desc().format;
        let unit = u32::from(texture.format().aligned_unit_bytes);
        if self.resource.usage() != Usage::Staging
            || !self.resource.cpu_access().read()
            || source.extent.depth_or_layers != 1
            || format.has_stencil()
            || format == adv_gpu::Format::Abgr4Unorm
            || resource::transfer_unit(texture, format) != unit
        {
            return Ok(false);
        }
        let [row, rows, _] = update_layout(self.resource, self.extent());
        let row = row as u32;
        let pitch = resource::CopyPitch::new(format, row).pitch;
        let bytes = u64::from(pitch) * rows;
        let execution = execution(env.ext)?;
        if bytes > execution.gpu.device().caps().limits.max_buffer_size {
            return Ok(false);
        }
        let table = table(env);
        let allocation = key(env, from.pointer, from.subresource).0;
        let execution = self::execution(env.ext)?;
        let observed = execution
            .recording
            .version(allocation)
            .map(|version| Observed {
                version,
                subresource: from.subresource,
                origin: source.origin,
            });
        let object = table
            .get_mut(&mut env.services.objects, self.pointer)
            .unwrap();
        let unread = object
            .pending()
            .get(&self.subresource)
            .and_then(|pending| pending.readback.as_ref())
            .is_some_and(|last| last.source == observed);
        if observed.is_some() && unread {
            return Ok(true);
        }
        let last = object.observed().remove(&self.subresource);
        // The same contents were already read back, so their producers need
        // not run for this copy.
        if let Some(last) = last {
            if observed.is_some() && last.source == observed {
                self.pending(env, None, Some(PreReadback { image, ..last }));
                return Ok(true);
            }
            execution.return_readback_buffer(last.transfer.buffer);
        }
        execution.barrier(Boundary::Map)?;
        let transfer = TransferBuffer {
            buffer: execution.take_readback_buffer(bytes)?,
            offset: 0,
            row_pitch: pitch,
            rows: rows as u32,
        };
        execution.gpu.transfer(ModernTransfer::Download {
            source,
            destination: transfer.clone(),
        })?;
        self.complete_staging(
            env,
            Some(PreReadback {
                transfer,
                row,
                image,
                source: observed,
            }),
        )?;
        Ok(true)
    }

    fn complete_staging(
        self,
        env: &mut ServiceEnv<'_>,
        readback: Option<PreReadback>,
    ) -> Result<(), Error> {
        let execution = execution(env.ext)?;
        let wake = readback.as_ref().and_then(|_| execution.wake.clone());
        let completion = execution.gpu.completion_with_wake(wake)?;
        execution.note_gpu_submitted(None);
        if execution.has_queued_queries() {
            // Attach a shared completion to already-queued deferred queries
            // (reuses `last_submitted` on the GPU owner with no extra submit).
            let shared = Rc::new(queries::SharedCompletion::new(execution.gpu.completion()?));
            execution.attach_completion(shared);
        }
        self.pending(env, Some(completion), readback);
        Ok(())
    }

    fn pending(
        self,
        env: &mut ServiceEnv<'_>,
        ready: Option<std::sync::mpsc::Receiver<()>>,
        readback: Option<PreReadback>,
    ) {
        table(env)
            .get_mut(&mut env.services.objects, self.pointer)
            .unwrap()
            .pending()
            .insert(self.subresource, PendingStaging { ready, readback });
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
    let source_region = |image: &adv_gpu::Image, texture| {
        let mut region = resource::region(image, texture, source.subresource);
        region.origin = origin.into();
        region.extent = Extent {
            width: size[0],
            height: size[1],
            depth_or_layers: size[2],
        };
        region
    };
    let src = source.acquire(env, true)?;
    if let (Resource::Texture(from), Resource::Texture(to)) =
        (source.resource, destination.resource)
    {
        if from.format().parent != to.format().parent
            || from.kind() != to.kind()
            || from.samples() != to.samples()
            || !aligned_box(from, source.extent(), origin, size)
            || !aligned_box(to, destination.extent(), at, size)
        {
            return Err(Error::InvalidArgument);
        }
        // The buffer snapshots the source at this copy. A CPU-only consumer
        // never needs an intermediate staging image.
        if whole
            && destination.resource.usage() == Usage::Staging
            && let Backing::Image(image) = &src
            && resource::backing_format(execution(env.ext)?.gpu.device().caps(), to.format().format)
                == Some(image.desc().format)
            && destination.pre_readback(
                env,
                to,
                source,
                source_region(image, from),
                StagingImage::Stale,
            )?
        {
            return Ok(());
        }
    }
    let dest = destination.acquire(env, !whole)?;
    if let (Backing::Blocks(src), Backing::Blocks(dst)) = (&src, &dest) {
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
        ) => {
            let source_region = source_region(source_image, from);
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
        Rect {
            x: at[0],
            y: at[1],
            w: size[0],
            h: size[1],
        },
        Some(read),
        (write, whole && destination.resource.subresources() == 1),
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
            // A deferred map owns whole slices with a constant row pitch.
            let [row, _, _] = update_layout(location.resource, size);
            let pitch = layout.row_pitch() as usize;
            let pixels = if row as usize == pitch {
                Pixels::Packed(bytes)
            } else {
                Pixels::Pitched {
                    bytes,
                    row: row as usize,
                    pitch,
                }
            };
            backing.upload_texture(gpu, texture, subresource, [0; 3], size, pixels)?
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
            update.upload_guest(env, data.into(), row_pitch, slice_pitch)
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
        upload(env, update, Source::Packed(bytes))
    })
}

/// The part of a subresource an UpdateSubresource replaces.
#[derive(Clone, Copy)]
pub(super) struct Update {
    destination: Location,
    origin: [u32; 3],
    size: [u32; 3],
}

enum Source<'a> {
    Guest(GuestRows),
    Packed(&'a [u8]),
}

impl Source<'_> {
    fn pixels<'a>(&'a self, mem: &'a dyn GuestMem) -> Pixels<'a> {
        match *self {
            Self::Guest(rows) => Pixels::Guest(mem, rows),
            Self::Packed(bytes) => Pixels::Packed(bytes),
        }
    }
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

    pub(super) fn rows(
        self,
        env: &ServiceEnv<'_>,
        data: u64,
        pitches: (u32, u32),
    ) -> Result<GuestRows, Error> {
        GuestRows::new(
            env.vm.mem(),
            data,
            update_layout(self.destination.resource, self.size),
            pitches,
        )
    }

    pub(super) fn upload_guest(
        self,
        env: &mut ServiceEnv<'_>,
        data: u64,
        row_pitch: u32,
        slice_pitch: u32,
    ) -> Result<(), Error> {
        let rows = self.rows(env, data, (row_pitch, slice_pitch))?;
        upload(env, self, Source::Guest(rows))?;
        if crate::text::on_ext(env.ext) {
            self.note(env, data, row_pitch);
        }
        Ok(())
    }

    /// Note for text records that a completed update read its pixels at `data`.
    fn note(&self, env: &ServiceEnv<'_>, data: u64, row_pitch: u32) {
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

fn upload(env: &mut ServiceEnv<'_>, update: Update, source: Source<'_>) -> Result<(), Error> {
    let Update {
        destination,
        origin,
        size,
    } = update;
    let extent = destination.extent();
    let whole = origin == [0; 3] && size == extent;
    let window = |env: &mut ServiceEnv<'_>| {
        let pixels = source.pixels(env.vm.mem());
        execution(env.ext)?
            .gpu
            .uniform_window(size[0], |out| pixels.write(out.len(), out.len(), out))
    };
    const MAX_RENAMED_DEFAULT_BUFFER: u32 = 64 * 1024;
    let is_constant = destination.resource.bind().contains(Bind::CONSTANT);
    let max_renamed = if is_constant {
        2 << 20
    } else {
        MAX_RENAMED_DEFAULT_BUFFER
    };
    let window_buffer = matches!(destination.resource, Resource::Buffer(_))
        && (is_constant
            || (!destination.resource.bind().contains(Bind::UNORDERED)
                && !destination.resource.bind().contains(Bind::STREAM_OUTPUT)
                && !destination
                    .resource
                    .misc()
                    .contains(crate::d3d11::desc::Misc::INDIRECT)
                && !destination.resource.misc().shared()));
    if window_buffer && whole && size[0] > 0 && size[0] <= max_renamed {
        let len = size[0] as usize;
        let padded = size[0].next_multiple_of(4);
        let pixels = source.pixels(env.vm.mem());
        let fresh = execution(env.ext)?.gpu.uniform_window(padded, |out| {
            pixels.write(len, len, &mut out[..len])?;
            out[len..].fill(0);
            Ok::<_, Error>(())
        })?;
        replace_constants(env, destination.pointer, fresh);
        destination.invalidate_indices(env);
        let exec = execution(env.ext)?;
        exec.recording
            .note_retained(&mut exec.gpu, padded as usize)?;
        return Ok(());
    }
    if is_constant {
        let backing = destination.acquire(env, true)?;
        if let Backing::Constant(existing) = &backing
            && let Some(old) = existing.bytes()
            && extent[0] <= MAX_RENAMED_DEFAULT_BUFFER
            && u64::from(size[0]).saturating_mul(2) >= u64::from(extent[0])
        {
            let padded = extent[0].next_multiple_of(4);
            let start = origin[0] as usize;
            let len = size[0] as usize;
            let old_len = old.len().min(padded as usize);
            let pixels = source.pixels(env.vm.mem());
            let fresh = execution(env.ext)?.gpu.uniform_window(padded, |out| {
                out[..old_len].copy_from_slice(&old[..old_len]);
                out[old_len..].fill(0);
                pixels.write(len, len, &mut out[start..start + len])?;
                Ok::<_, Error>(())
            })?;
            replace_constants(env, destination.pointer, fresh);
            let exec = execution(env.ext)?;
            exec.recording
                .note_retained(&mut exec.gpu, padded as usize)?;
            return Ok(());
        }
        let source = window(env)?;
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
    let backing = destination.acquire(env, !whole)?;
    if let (Backing::Constant(existing), Resource::Buffer(_)) = (&backing, destination.resource) {
        if let Some(old) = existing.bytes()
            && extent[0] <= MAX_RENAMED_DEFAULT_BUFFER
            && u64::from(size[0]).saturating_mul(2) >= u64::from(extent[0])
        {
            let padded = extent[0].next_multiple_of(4);
            let start = origin[0] as usize;
            let len = size[0] as usize;
            let old_len = old.len().min(padded as usize);
            let pixels = source.pixels(env.vm.mem());
            let fresh = execution(env.ext)?.gpu.uniform_window(padded, |out| {
                out[..old_len].copy_from_slice(&old[..old_len]);
                out[old_len..].fill(0);
                pixels.write(len, len, &mut out[start..start + len])?;
                Ok::<_, Error>(())
            })?;
            replace_constants(env, destination.pointer, fresh);
            destination.invalidate_indices(env);
            let exec = execution(env.ext)?;
            exec.recording
                .note_retained(&mut exec.gpu, padded as usize)?;
            return Ok(());
        }
        let source = window(env)?;
        let write = key(env, destination.pointer, destination.subresource);
        let range = u64::from(origin[0])..u64::from(origin[0] + size[0]);
        destination.invalidate_indices(env);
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
    let transfer = match (&backing, destination.resource) {
        (Backing::Buffer(buffer), Resource::Buffer(_)) if size[0] > 0 && size[0] <= 2 << 20 => {
            let source = window(env)?;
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
            let bytes = source.pixels(env.vm.mem()).packed()?;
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
        (_, Resource::Texture(texture)) => backing.upload_texture(
            &execution(env.ext)?.gpu,
            texture,
            destination.subresource,
            origin,
            size,
            source.pixels(env.vm.mem()),
        )?,
        _ => unreachable!(),
    };
    if let Some(transfer) = transfer {
        let write = key(env, destination.pointer, destination.subresource);
        execution(env.ext)?.append_region(
            Command::Transfer(transfer),
            Rect {
                x: origin[0],
                y: origin[1],
                w: size[0],
                h: size[1],
            },
            None,
            (write, whole && destination.resource.subresources() == 1),
        )?;
        destination.invalidate_indices(env);
        Ok(())
    } else {
        destination.written(env, &backing, whole)
    }
}

pub(super) fn stage_backing_view_with(
    ext: &mut Ext,
    table: Table,
    objects: &mut adv_machine::Objects,
    view_pointer: u32,
    resource: u32,
    backing: &Backing,
    view: &View,
) -> Result<ImageView, Error> {
    if let Backing::Image(image) = backing {
        let image_id = image.id();
        if let Some(cached) = table
            .get(objects, view_pointer)
            .and_then(|obj| obj.cached_view(image_id))
        {
            return Ok(cached);
        }
        let (resolved, _) = backing.view_staged(&execution(ext)?.gpu, view)?;
        if let Some(obj) = table.get_mut(objects, view_pointer) {
            obj.set_cached_view(image_id, resolved.clone());
        }
        return Ok(resolved);
    }
    let (resolved, uploads) = backing.view_staged(&execution(ext)?.gpu, view)?;
    for upload in uploads {
        let identity = table.allocation_key(objects, resource).unwrap();
        let write = ResourceKey(identity, u64::from(upload.subresource), 0);
        let extent = extent_rect([upload.extent[0], upload.extent[1], 1]);
        execution(ext)?.append(Command::Transfer(upload.transfer), extent, None, write)?;
    }
    Ok(resolved)
}

fn image_view(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    kind: ViewKind,
) -> Result<(ImageView, ResourceKey), Error> {
    let table = table(env);
    let (resource, subresource) = {
        let (resource, view) = context::owned(env, pointer)
            .and_then(Object::view)
            .ok_or(Error::InvalidArgument)?;
        if view.kind() != kind {
            return Err(Error::InvalidArgument);
        }
        (resource, view.subresources().mips.start)
    };
    let desc = description(env, resource)?;
    let key = key(env, resource, subresource);
    let backing = backing(env, resource, desc)?;
    if map::coherent(desc) {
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
    if let Backing::Image(image) = &backing {
        let image_id = image.id();
        if let Some(cached) = table
            .get(&env.services.objects, pointer)
            .and_then(|obj| obj.cached_view(image_id))
        {
            return Ok((cached, key));
        }
    }
    let view = table
        .get(&env.services.objects, pointer)
        .and_then(Object::view)
        .unwrap()
        .1
        .clone();
    Ok((
        stage_backing_view_with(
            env.ext,
            table,
            &mut env.services.objects,
            pointer,
            resource,
            &backing,
            &view,
        )?,
        key,
    ))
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
    let whole = attaches_whole(&view);
    for view in clear_slices(env, pointer, view)? {
        let command = Command::Transfer(ModernTransfer::ClearColor {
            value: color_clear_value(&view, value.map(f64::from)),
            view,
            area: None,
        });
        execution(env.ext)?.append_region(command, extent, None, (key, whole))?;
    }
    Ok(())
}

/// Whether the attachment is everything its image holds.
fn attaches_whole(view: &ImageView) -> bool {
    let desc = view.image().desc();
    desc.mips == 1 && desc.size.depth_or_layers == 1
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
    let (view, mut key) = image_view(env, pointer, ViewKind::DepthStencil)?;
    let split = view.image().desc().format.has_stencil();
    let flags = flags & if split { 3 } else { 1 };
    if flags == 0 {
        return Ok(());
    }
    let extent = view_rect(&view);
    let whole = attaches_whole(&view);
    if split {
        key.2 = [0, DEPTH, STENCIL, DEPTH | STENCIL][flags as usize];
    }
    for view in clear_slices(env, pointer, view)? {
        let command = Command::Transfer(ModernTransfer::ClearDepth {
            view,
            depth: (flags & 1 != 0).then(|| f32::from_bits(depth).clamp(0., 1.)),
            stencil: (flags & 2 != 0).then_some(stencil & 255),
            area: None,
        });
        execution(env.ext)?.append_region(command, extent, None, (key, whole))?;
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
        let whole = attaches_whole(&destination);
        let draw = ModernDraw::packed_resolve(destination, maxima)?;
        return execution(env.ext)?.append_region(
            Command::Draw(Box::new(crate::d3d11::recording::Draw {
                draw,
                vertex: SlotBindings::default(),
                fragment: SlotBindings {
                    images: [source_view].into(),
                    ..Default::default()
                },
                statistics: None,
                placement: None,
            })),
            extent,
            Some(read),
            (write, whole),
        );
    }
    if cfg!(target_vendor = "apple") && resource::image_filter_needed(caps, format) {
        let execution = execution(env.ext)?;
        let pipeline = Arc::new(execution.gpu.prepare_image_filter(format, false, true)?);
        return filter_image(execution, pipeline, source_view, destination, read, write);
    }
    let whole = attaches_whole(&destination);
    execution(env.ext)?.append_region(
        Command::Resolve {
            source: source_view,
            destination,
        },
        extent,
        Some(read),
        (write, whole),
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
    let exec = execution(env.ext)?;
    exec.recording.submit(&mut exec.gpu)?;
    exec.mark_queries_queued();
    if exec.has_queued_queries() {
        exec.submit_queued_queries()?;
    } else if exec.has_gpu_queued() {
        exec.gpu.flush()?;
        exec.note_gpu_submitted(None);
    }
    Ok(())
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
        execution.recording.damage(&execution.gpu, key, size)
    };
    let pixels = damage.as_ref().map_or(0, Region::area);
    let publish = damage.is_some();
    if publish {
        execution.gpu.try_admit_present()?;
        #[cfg(test)]
        {
            execution.recording.presented += 1;
        }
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
    if publish {
        let present_seq = execution.gpu.last_present_seq();
        execution.attach_present_completion(present_seq);
    } else {
        if submitted {
            execution.note_gpu_submitted(None);
        }
        execution.mark_queries_queued();
        if execution.has_queued_queries() {
            execution.submit_queued_queries().map_err(error)?;
        }
    }
    if let Some(target) = target {
        execution.present_target = Some(target);
        execution.present_gamma = revision;
    }
    execution.other_presentations = completed.or(other_presentations);
    execution.recording.presented(key, size, pixels, submitted);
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
    let key = key(env, pointer, 0);
    let execution = execution(env.ext)?;
    execution.recording.submit(&mut execution.gpu)?;
    execution.mark_queries_queued();
    execution.recording.replaced(key.0);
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
    execution.note_gpu_queued();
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
            let command = Command::Transfer(ModernTransfer::ClearColor {
                view: view.clone(),
                value: color_clear_value(view, value),
                area: Some(rect.into()),
            });
            execution.append(command, rect, None, key)?;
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
