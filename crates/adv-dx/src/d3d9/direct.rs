//! Direct bodies for hot D3D9 COM state setters, getters, and state
//! blocks (A64-CALL-2). Bodies read and mutate shared `HotDevice` and
//! `HotStateBlock` storage via `Services::d3d9_state`, and return `Stop::Guest`
//! or `Stop::Slow` before any mutation whenever the full ABI path is required.
//!
//! The bodies here only adapt the Win32 convention and guest memory: every
//! call's behavior is in [`device`], compiled once however many entries use it.
use super::shaders::ConstantKind;
use super::*;
use crate::shader::Stage;
use adv_abi::com::BindingReferences;
use adv_abi::types::{D3DSURFACE_DESC, D3DVIEWPORT9};
use adv_cpu::body;
use adv_cpu::body::{EAX, Input, Mem, Ret, Stop};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::ops::ControlFlow;
use std::rc::Rc;

mod device;
pub(super) mod win64;
use device::{Bank, Done, MatrixOp};

#[derive(Default)]
pub(super) struct SharedD3D9 {
    devices: Vec<(u32, Rc<RefCell<HotDevice>>)>,
    state_blocks: FxHashMap<u32, Rc<RefCell<shaders::stateblocks::HotStateBlock>>>,
    texture_descs: FxHashMap<u32, SmallVec<[D3DSURFACE_DESC; 1]>>,
}

impl SharedD3D9 {
    pub(super) fn register_device(&mut self, pointer: u32, device: Rc<RefCell<HotDevice>>) {
        if let Some(entry) = self.devices.iter_mut().find(|(p, _)| *p == pointer) {
            entry.1 = device;
        } else {
            self.devices.push((pointer, device));
        }
    }
    pub(super) fn remove_device(&mut self, pointer: u32) {
        if let Some(pos) = self.devices.iter().position(|(p, _)| *p == pointer) {
            self.devices.swap_remove(pos);
        }
    }
    pub(super) fn register_state_block(
        &mut self,
        pointer: u32,
        block: Rc<RefCell<shaders::stateblocks::HotStateBlock>>,
    ) {
        self.state_blocks.insert(pointer, block);
    }
    pub(super) fn remove_state_block(&mut self, pointer: u32) {
        self.state_blocks.remove(&pointer);
    }
    pub(super) fn register_texture(&mut self, pointer: u32, descs: SmallVec<[D3DSURFACE_DESC; 1]>) {
        self.texture_descs.insert(pointer, descs);
    }
    pub(super) fn remove_texture(&mut self, pointer: u32) {
        self.texture_descs.remove(&pointer);
    }
    fn device(&self, pointer: u32) -> Option<&Rc<RefCell<HotDevice>>> {
        self.devices
            .iter()
            .find(|(p, _)| *p == pointer)
            .map(|(_, d)| d)
    }
    fn state_block(
        &self,
        pointer: u32,
    ) -> Option<&Rc<RefCell<shaders::stateblocks::HotStateBlock>>> {
        self.state_blocks.get(&pointer)
    }
    fn texture_desc(&self, pointer: u32, level: u32) -> Option<Option<D3DSURFACE_DESC>> {
        self.texture_descs
            .get(&pointer)
            .map(|levels| levels.get(level as usize).copied())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BindingKind {
    Shader(Stage),
    Texture,
}

struct Binding {
    pointer: u32,
    kind: BindingKind,
    refs: Rc<BindingReferences>,
    clean: bool,
}

/// Only live, canonical pointers belonging to this device enter its table.
pub(super) fn register_binding(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    id: Id,
    pointer: u32,
    kind: BindingKind,
) {
    let Some(refs) = com(env).share_bindings(&mut env.services.objects, id) else {
        return;
    };
    let clean = kind != BindingKind::Texture || resources::is_texture_clean(env, pointer);
    if let Some(Payload::Device(device)) = com(env).get_identity(&env.services.objects, owner) {
        device.hot.borrow_mut().bindings.insert(
            id,
            Binding {
                pointer,
                kind,
                refs,
                clean,
            },
        );
    }
}

pub(super) struct HotDevice {
    pub(super) children: BTreeMap<u32, Id>,
    bindings: FxHashMap<Id, Binding>,
    pub(super) pointer: u32,
    pub(super) scene: bool,
    pub(super) fixed: fixed::CachedFixed,
    pub(super) shaders: shaders::Bindings,
    pub(super) buffers: buffers::Bindings,
    pub(super) texture: Option<Id>,
    pub(super) versions: [u64; 15],
    pub(super) target_version: u64,
    fingerprints: [Cell<u128>; 15],
    dirty_fingerprints: Cell<u32>,
    pub(super) shader_plan: RefCell<Option<Rc<programmable::ShaderPlan>>>,
    pub(super) vertex_layout: RefCell<Option<Rc<programmable::VertexLayout>>>,
    pub(super) program_hit:
        RefCell<Option<(programmable::ProgramKey, adv_device::gpu::Program, u128)>>,
    pub(super) draw_key: std::cell::Cell<Option<(recording::DrawStateIdentity, u128)>>,
    pub(super) target_size: Option<(u32, u32)>,
    pub(super) recording: bool,
    pub(super) stream_ptrs: [u32; 16],
    pub(super) stream_lens: [u32; 16],
    pub(super) indices_ptr: u32,
    pub(super) declaration_ptr: u32,
    pub(super) vertex_shader_ptr: u32,
    pub(super) pixel_shader_ptr: u32,
    pub(super) texture_ptrs: [u32; 20],
    pub(super) texture_clean: u32,
    /// Depth each Direct3D 8 ZBIAS step moves, from the bound depth format.
    pub(super) zbias_scale: Option<f32>,
    /// Unavailable options already reported by the full handler.
    pub(super) reported: rustc_hash::FxHashSet<[u32; 4]>,
}

impl HotDevice {
    pub(super) fn new(fixed: fixed::CachedFixed) -> Self {
        let mut hot = Self {
            children: BTreeMap::new(),
            bindings: Default::default(),
            pointer: 0,
            scene: false,
            fixed,
            shaders: shaders::Bindings::default(),
            buffers: buffers::Bindings::default(),
            texture: None,
            versions: [0; 15],
            target_version: 0,
            fingerprints: std::array::from_fn(|_| Cell::new(0)),
            dirty_fingerprints: Cell::new(0),
            shader_plan: Default::default(),
            vertex_layout: Default::default(),
            program_hit: Default::default(),
            draw_key: Default::default(),
            target_size: None,
            recording: false,
            stream_ptrs: [0; 16],
            stream_lens: [0; 16],
            indices_ptr: 0,
            declaration_ptr: 0,
            vertex_shader_ptr: 0,
            pixel_shader_ptr: 0,
            texture_ptrs: [0; 20],
            texture_clean: 0,
            zbias_scale: None,
            reported: Default::default(),
        };
        hot.refresh_all();
        hot
    }
    fn fixed_bindings(&self) -> Option<[bool; 2]> {
        self.shaders
            .pixel
            .is_none()
            .then_some([self.texture.is_some(), self.shaders.textures[1].is_some()])
    }
    pub(super) fn stages(&self) -> crate::fixed::Stages {
        self.fixed_bindings()
            .map(|bound| self.fixed.stages(bound))
            .unwrap_or_default()
    }
    pub(super) fn sampled_textures(&self, mask: u32) -> impl Iterator<Item = (usize, Id)> + '_ {
        std::iter::once(self.texture)
            .chain(self.shaders.textures[1..].iter().copied())
            .enumerate()
            .filter_map(move |(slot, id)| {
                id.filter(|_| mask & (1 << slot) != 0).map(|id| (slot, id))
            })
    }
    pub(super) fn fixed_draw_key(&self) -> u128 {
        self.fixed.draw_key(self.fixed_bindings())
    }
    pub(super) fn class_key(&self, class: usize) -> u128 {
        use recording::hash;
        let f = &self.fixed;
        match class {
            0..=6 => f.class_key(class),
            7 => hash((f.fvf, self.buffers.declaration)),
            8 => hash(self.shaders.vertex),
            9 => hash(self.shaders.pixel),
            10 => hash((
                self.buffers.streams.map(|s| (s.buffer, s.offset, s.stride)),
                self.buffers.frequencies,
            )),
            11 => hash((self.buffers.indices, self.buffers.base_vertex)),
            12 => hash((self.texture, self.shaders.textures)),
            13 => self.shaders.vertex_constants.fingerprint(),
            14 => self.shaders.pixel_constants.fingerprint(),
            _ => unreachable!(),
        }
    }
    pub(super) fn fingerprint(&self, class: usize) -> u128 {
        let bit = 1u32 << class;
        let dirty = self.dirty_fingerprints.get();
        if dirty & bit != 0 {
            let key = self.class_key(class);
            self.fingerprints[class].set(key);
            self.dirty_fingerprints.set(dirty & !bit);
            key
        } else {
            self.fingerprints[class].get()
        }
    }
    pub(super) fn fingerprints(&self) -> [u128; 15] {
        std::array::from_fn(|class| self.fingerprint(class))
    }
    pub(super) fn touch(&mut self, class: usize) {
        self.versions[class] += 1;
        self.dirty_fingerprints
            .set(self.dirty_fingerprints.get() | (1u32 << class));
    }
    pub(super) fn refresh_all(&mut self) {
        self.dirty_fingerprints
            .set((1u32 << self.fingerprints.len()) - 1);
    }
    pub(super) fn remove_child(&mut self, pointer: u32) -> Option<Id> {
        let id = self.children.remove(&pointer)?;
        self.bindings.remove(&id);
        Some(id)
    }

    fn replace_binding(
        &self,
        old: Option<Id>,
        pointer: u32,
        kind: BindingKind,
    ) -> Result<Option<Id>, Stop> {
        let (new, refs) = if pointer == 0 {
            (None, None)
        } else {
            let id = *self.children.get(&pointer).ok_or(Stop::Guest)?;
            let binding = self.bindings.get(&id).ok_or(Stop::Guest)?;
            if binding.kind != kind || !binding.clean {
                return Err(Stop::Guest);
            }
            (Some(id), Some(binding.refs.as_ref()))
        };
        let old = old.map(|id| self.binding_refs(id)).transpose()?;
        BindingReferences::replace(&[(old, refs)])
            .then_some(new)
            .ok_or(Stop::Guest)
    }

    fn binding_refs(&self, id: Id) -> Result<&BindingReferences, Stop> {
        self.bindings
            .get(&id)
            .map(|b| b.refs.as_ref())
            .ok_or(Stop::Guest)
    }

    pub(super) fn transfer_bindings(
        &self,
        changes: impl IntoIterator<Item = (Option<Id>, Option<Id>)>,
    ) -> Result<(), Stop> {
        let incoming = |id| {
            self.bindings
                .get(&id)
                .filter(|b| b.clean)
                .map(|b| b.refs.as_ref())
                .ok_or(Stop::Guest)
        };
        let mut counts = SmallVec::<[_; 4]>::new();
        for (old, new) in changes {
            counts.push((
                old.map(|id| self.binding_refs(id)).transpose()?,
                new.map(incoming).transpose()?,
            ));
        }
        BindingReferences::replace(&counts)
            .then_some(())
            .ok_or(Stop::Guest)
    }

    pub(super) fn binding_info(&self, id: Id) -> (u32, bool) {
        let binding = &self.bindings[&id];
        (binding.pointer, binding.clean)
    }

    pub(super) fn bind_shader(&mut self, stage: Stage, id: Option<Id>, pointer: u32) {
        match stage {
            Stage::Vertex => {
                self.shaders.vertex = id;
                self.vertex_shader_ptr = pointer;
            }
            Stage::Pixel => {
                self.shaders.pixel = id;
                self.pixel_shader_ptr = pointer;
            }
        }
        self.touch(8 + usize::from(stage == Stage::Pixel));
    }

    pub(super) fn bind_texture(&mut self, slot: usize, id: Option<Id>, pointer: u32, clean: bool) {
        if slot == 0 {
            self.texture = id;
        } else {
            self.shaders.textures[slot] = id;
        }
        self.set_texture_slot(slot, pointer, clean);
        self.touch(12);
    }

    pub(super) fn clear_texture_clean(&mut self, pointer: u32) {
        if let Some(binding) = self
            .children
            .get(&pointer)
            .and_then(|id| self.bindings.get_mut(id))
        {
            binding.clean = false;
        }
        for (slot, &bound) in self.texture_ptrs.iter().enumerate() {
            if bound == pointer {
                self.texture_clean &= !(1 << slot);
            }
        }
    }
    pub(super) fn set_texture_slot(&mut self, slot: usize, pointer: u32, clean: bool) {
        if pointer != 0
            && let Some(binding) = self
                .children
                .get(&pointer)
                .and_then(|id| self.bindings.get_mut(id))
        {
            binding.clean = clean;
        }
        self.texture_ptrs[slot] = pointer;
        if pointer != 0 && clean {
            self.texture_clean |= 1 << slot;
        } else {
            self.texture_clean &= !(1 << slot);
        }
    }
}

pub(super) fn body_services(
    _sys: &adv_machine::Sys,
    ext: &adv_machine::Ext,
    services: &mut adv_cpu::body::Services,
) {
    body_services_ext(ext, services);
}

pub(crate) fn body_services_ext(ext: &adv_machine::Ext, services: &mut adv_cpu::body::Services) {
    if let Some(state) = ext.try_get::<State>() {
        services.d3d9_state = Rc::as_ptr(&state.shared).cast();
    }
}

fn shared<M: Mem>(mem: &M) -> Result<&RefCell<SharedD3D9>, Stop> {
    // SAFETY: `mem.services()` carries live machine-owned pointers.
    unsafe { state(mem.services()) }
}

/// The devices of the machine whose `services` these are.
///
/// # Safety
/// `services` must be a live machine's, which must outlive the reference.
unsafe fn state<'a>(services: body::Services) -> Result<&'a RefCell<SharedD3D9>, Stop> {
    let ptr = services.d3d9_state.cast::<RefCell<SharedD3D9>>();
    if ptr.is_null() {
        return Err(Stop::Guest);
    }
    // SAFETY: `d3d9::install` hooks `Services::d3d9_state` to `State::shared`,
    // whose `Rc` outlives every machine execution turn.
    Ok(unsafe { &*ptr })
}

/// Answer a call, first reporting any state change as guest work.
fn finish<M: Mem>(mem: &M, done: Result<Done, Stop>) -> Result<Ret, Stop> {
    // SAFETY: `mem.services()` carries live machine-owned pointers.
    Ok(unsafe { report(mem.services(), done?) }.into())
}

/// The code of a finished call, whose state change is guest work.
///
/// # Safety
/// `services` must be a live machine's.
unsafe fn report(services: body::Services, done: Done) -> u32 {
    if done.changed {
        // SAFETY: as this function requires.
        unsafe { adv_machine::service::work(services) };
    }
    done.code
}

/// Store a getter's result at `at`.
fn store<M: Mem>(mem: &mut M, at: u32, bytes: &[u8]) -> Result<Ret, Stop> {
    let out = mem.output(at, bytes.len() as u32).map_err(|_| Stop::Slow)?;
    // SAFETY: `mem.output` checked `bytes.len()` writable bytes, and `bytes`
    // is a host value outside guest memory.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()) };
    mem.commit()?;
    Ok(0u32.into())
}

/// [`store`] a value the device has, or refuse the call.
fn answer<M: Mem, T: bytemuck::Pod>(mem: &mut M, at: u32, value: Option<T>) -> Result<Ret, Stop> {
    match value {
        Some(value) => store(mem, at, bytemuck::bytes_of(&value)),
        None => Ok(INVALID.into()),
    }
}

fn read_f32s<M: Mem, const N: usize>(mem: &mut M, at: u32) -> Result<[f32; N], Stop> {
    let ptr = mem.input(at, (N * 4) as u32).map_err(|_| Stop::Slow)?;
    // SAFETY: `mem.input` checked `N * 4` readable bytes.
    Ok(unsafe { ptr.cast::<[f32; N]>().read_unaligned() })
}

body!(pub(super) SET_RENDER = set_render, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn set_render<M: Mem>(mem: &mut M, [this, state, value, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(
        mem,
        device::set_render(shared(mem)?, this, Dialect::D3D9, state, value),
    )
}

body!(pub(super) SET_RENDER8 = set_render8, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn set_render8<M: Mem>(mem: &mut M, [this, state, value, ..]: [u32; 7]) -> Result<Ret, Stop> {
    // SOFTWAREVERTEXPROCESSING is device creation state, not fixed state.
    if state == SOFTWARE_VERTEX_PROCESSING {
        return Err(Stop::Guest);
    }
    finish(
        mem,
        device::set_render(shared(mem)?, this, Dialect::D3D8, state, value),
    )
}

/// D3DRS_SOFTWAREVERTEXPROCESSING, which Direct3D 9 made a device method.
pub(super) const SOFTWARE_VERTEX_PROCESSING: u32 = 153;
/// D3DRS_DEBUGMONITORTOKEN, which Direct3D 8 reads without an answer.
pub(super) const DEBUG_MONITOR_TOKEN: u32 = 165;

body!(pub(super) GET_RENDER = get_render, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn get_render<M: Mem>(mem: &mut M, [this, state, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let value = device::get_render(shared(mem)?, this, state)?;
    answer(mem, output, value)
}

body!(pub(super) GET_RENDER8 = get_render8, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn get_render8<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    if matches!(args[1], SOFTWARE_VERTEX_PROCESSING | DEBUG_MONITOR_TOKEN) {
        return Err(Stop::Guest);
    }
    get_render(mem, args)
}

body!(pub(super) SET_STAGE = set_stage, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
fn set_stage<M: Mem>(mem: &mut M, [this, stage, kind, value, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let option = [stage, kind, value];
    finish(
        mem,
        device::set_stage(shared(mem)?, this, Dialect::D3D9, option),
    )
}

body!(pub(super) SET_STAGE8 = set_stage8, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
fn set_stage8<M: Mem>(mem: &mut M, [this, stage, kind, value, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let option = [stage, kind, value];
    finish(
        mem,
        device::set_stage(shared(mem)?, this, Dialect::D3D8, option),
    )
}

body!(pub(super) GET_STAGE = get_stage, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
fn get_stage<M: Mem>(mem: &mut M, [this, stage, kind, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let value = device::get_stage(shared(mem)?, this, Dialect::D3D9, stage, kind)?;
    answer(mem, output, value)
}

body!(pub(super) GET_STAGE8 = get_stage8, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
fn get_stage8<M: Mem>(mem: &mut M, [this, stage, kind, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let value = device::get_stage(shared(mem)?, this, Dialect::D3D8, stage, kind)?;
    answer(mem, output, value)
}

body!(pub(super) SET_SAMPLER = set_sampler, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
fn set_sampler<M: Mem>(
    mem: &mut M,
    [this, sampler, kind, value, ..]: [u32; 7],
) -> Result<Ret, Stop> {
    finish(
        mem,
        device::set_sampler(shared(mem)?, this, [sampler, kind, value]),
    )
}

body!(pub(super) GET_SAMPLER = get_sampler, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
fn get_sampler<M: Mem>(
    mem: &mut M,
    [this, sampler, kind, output, ..]: [u32; 7],
) -> Result<Ret, Stop> {
    let value = device::get_sampler(shared(mem)?, this, sampler, kind)?;
    answer(mem, output, value)
}

body!(pub(super) SET_FVF = set_fvf, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn set_fvf<M: Mem>(mem: &mut M, [this, fvf, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(mem, device::set_fvf(shared(mem)?, this, fvf))
}

body!(pub(super) GET_FVF = get_fvf, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn get_fvf<M: Mem>(mem: &mut M, [this, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let value = device::get_fvf(shared(mem)?, this)?;
    store(mem, output, bytemuck::bytes_of(&value))
}

body!(pub(super) SET_VIEWPORT = set_viewport, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn set_viewport<M: Mem>(mem: &mut M, [this, input, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let bytes = mem.read::<24>(input).map_err(|_| Stop::Slow)?;
    let viewport = bytemuck::pod_read_unaligned(&bytes);
    finish(mem, device::set_viewport(shared(mem)?, this, viewport))
}

body!(pub(super) GET_VIEWPORT = get_viewport, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn get_viewport<M: Mem>(mem: &mut M, [this, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let value = device::get_viewport(shared(mem)?, this)?;
    store(mem, output, bytemuck::bytes_of(&value))
}

body!(pub(super) SET_SCISSOR = set_scissor, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn set_scissor<M: Mem>(mem: &mut M, [this, input, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let bytes = mem.read::<16>(input).map_err(|_| Stop::Slow)?;
    let scissor = bytemuck::pod_read_unaligned(&bytes);
    finish(mem, device::set_scissor(shared(mem)?, this, scissor))
}

body!(pub(super) GET_SCISSOR = get_scissor, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn get_scissor<M: Mem>(mem: &mut M, [this, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let value = device::get_scissor(shared(mem)?, this)?;
    store(mem, output, bytemuck::bytes_of(&value))
}

fn transform<M: Mem>(
    mem: &mut M,
    [this, kind, input, ..]: [u32; 7],
    op: MatrixOp,
) -> Result<Ret, Stop> {
    let Some(slot) = fixed::transform_slot(kind as i32) else {
        return finish(mem, device::reject_transform(shared(mem)?, this, op, kind));
    };
    let matrix = read_f32s(mem, input)?;
    if !device::finite(&matrix) {
        return Ok(INVALID.into());
    }
    finish(
        mem,
        device::apply_transform(shared(mem)?, this, op, slot, matrix),
    )
}
body!(pub(super) SET_TRANSFORM = set_transform, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn set_transform<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    transform(mem, args, MatrixOp::Set)
}

body!(pub(super) GET_TRANSFORM = get_transform, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn get_transform<M: Mem>(mem: &mut M, [this, kind, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let Some(slot) = fixed::transform_slot(kind as i32) else {
        return Ok(INVALID.into());
    };
    let matrix = device::get_transform(shared(mem)?, this, slot)?;
    store(mem, output, bytemuck::bytes_of(&matrix))
}

body!(pub(super) MULTIPLY_TRANSFORM = multiply_transform, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn multiply_transform<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    transform(mem, args, MatrixOp::Multiply)
}

body!(pub(super) SET_CLIP_PLANE = set_clip_plane, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn set_clip_plane<M: Mem>(mem: &mut M, [this, index, input, ..]: [u32; 7]) -> Result<Ret, Stop> {
    if !device::accepts_clip_plane(shared(mem)?, this, index)? {
        return Ok(INVALID.into());
    }
    let values = read_f32s(mem, input)?;
    if !device::finite(&values) {
        return Ok(INVALID.into());
    }
    finish(
        mem,
        device::set_clip_plane(shared(mem)?, this, index, values),
    )
}

body!(pub(super) GET_CLIP_PLANE = get_clip_plane, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn get_clip_plane<M: Mem>(mem: &mut M, [this, index, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let value = device::get_clip_plane(shared(mem)?, this, index)?;
    answer(mem, output, value)
}

fn set_constants<M: Mem>(
    mem: &mut M,
    [this, start, input, count, ..]: [u32; 7],
    stage: Stage,
    kind: ConstantKind,
) -> Result<Ret, Stop> {
    let bank = Bank { stage, kind };
    let (range, bytes) = match device::constant_span(shared(mem)?, this, bank, start, count, true)?
    {
        ControlFlow::Continue(span) => span,
        ControlFlow::Break(code) => return Ok(code.into()),
    };
    let ptr = mem.input(input, bytes).map_err(|_| Stop::Slow)?;
    // SAFETY: `mem.input(input, bytes)` checked `bytes` readable bytes.
    let data = unsafe { std::slice::from_raw_parts(ptr, bytes as usize) };
    finish(
        mem,
        device::set_constants(shared(mem)?, this, bank, range, data),
    )
}

fn get_constants<M: Mem>(
    mem: &mut M,
    [this, start, output, count, ..]: [u32; 7],
    stage: Stage,
    kind: ConstantKind,
) -> Result<Ret, Stop> {
    let bank = Bank { stage, kind };
    let (range, bytes) = match device::constant_span(shared(mem)?, this, bank, start, count, false)?
    {
        ControlFlow::Continue(span) => span,
        ControlFlow::Break(code) => return Ok(code.into()),
    };
    let out = mem.output(output, bytes).map_err(|_| Stop::Slow)?;
    // SAFETY: `mem.output(output, bytes)` checked `bytes` writable bytes.
    let out = unsafe { std::slice::from_raw_parts_mut(out, bytes as usize) };
    device::get_constants(shared(mem)?, this, bank, range, out)?;
    mem.commit()?;
    Ok(0u32.into())
}

fn set_vertex_f<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    set_constants(mem, args, Stage::Vertex, ConstantKind::Float)
}
fn get_vertex_f<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    get_constants(mem, args, Stage::Vertex, ConstantKind::Float)
}
fn set_vertex_i<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    set_constants(mem, args, Stage::Vertex, ConstantKind::Integer)
}
fn get_vertex_i<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    get_constants(mem, args, Stage::Vertex, ConstantKind::Integer)
}
fn set_vertex_b<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    set_constants(mem, args, Stage::Vertex, ConstantKind::Boolean)
}
fn get_vertex_b<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    get_constants(mem, args, Stage::Vertex, ConstantKind::Boolean)
}
fn set_pixel_f<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    set_constants(mem, args, Stage::Pixel, ConstantKind::Float)
}
fn get_pixel_f<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    get_constants(mem, args, Stage::Pixel, ConstantKind::Float)
}
fn set_pixel_i<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    set_constants(mem, args, Stage::Pixel, ConstantKind::Integer)
}
fn get_pixel_i<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    get_constants(mem, args, Stage::Pixel, ConstantKind::Integer)
}
fn set_pixel_b<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    set_constants(mem, args, Stage::Pixel, ConstantKind::Boolean)
}
fn get_pixel_b<M: Mem>(mem: &mut M, args: [u32; 7]) -> Result<Ret, Stop> {
    get_constants(mem, args, Stage::Pixel, ConstantKind::Boolean)
}

body!(pub(super) SET_VERTEX_F = set_vertex_f, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) GET_VERTEX_F = get_vertex_f, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) SET_VERTEX_I = set_vertex_i, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) GET_VERTEX_I = get_vertex_i, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) SET_VERTEX_B = set_vertex_b, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) GET_VERTEX_B = get_vertex_b, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) SET_PIXEL_F = set_pixel_f, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) GET_PIXEL_F = get_pixel_f, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) SET_PIXEL_I = set_pixel_i, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) GET_PIXEL_I = get_pixel_i, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) SET_PIXEL_B = set_pixel_b, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
body!(pub(super) GET_PIXEL_B = get_pixel_b, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);

body!(pub(super) SET_VERTEX_SHADER = set_vertex_shader, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn set_vertex_shader<M: Mem>(mem: &mut M, [this, pointer, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(
        mem,
        device::set_shader(shared(mem)?, this, Stage::Vertex, pointer),
    )
}

body!(pub(super) SET_PIXEL_SHADER = set_pixel_shader, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn set_pixel_shader<M: Mem>(mem: &mut M, [this, pointer, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(
        mem,
        device::set_shader(shared(mem)?, this, Stage::Pixel, pointer),
    )
}

body!(pub(super) SET_VERTEX_DECLARATION = set_vertex_declaration, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn set_vertex_declaration<M: Mem>(mem: &mut M, [this, pointer, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(
        mem,
        device::set_vertex_declaration(shared(mem)?, this, pointer),
    )
}

body!(pub(super) SET_STREAM_SOURCE = set_stream_source, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3), Input::Stack(4)], outputs: EAX, pop: 20);
fn set_stream_source<M: Mem>(
    mem: &mut M,
    [this, stream, pointer, offset, stride, ..]: [u32; 7],
) -> Result<Ret, Stop> {
    let source = [stream, pointer, offset, stride];
    finish(mem, device::set_stream_source(shared(mem)?, this, source))
}

body!(pub(super) SET_STREAM_SOURCE8 = set_stream_source8, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2), Input::Stack(3)], outputs: EAX, pop: 16);
/// Direct3D 8 streams have no offset.
fn set_stream_source8<M: Mem>(
    mem: &mut M,
    [this, stream, pointer, stride, ..]: [u32; 7],
) -> Result<Ret, Stop> {
    set_stream_source(mem, [this, stream, pointer, 0, stride, 0, 0])
}

body!(pub(super) SET_STREAM_SOURCE_FREQ = set_stream_source_freq, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn set_stream_source_freq<M: Mem>(
    mem: &mut M,
    [this, stream, setting, ..]: [u32; 7],
) -> Result<Ret, Stop> {
    finish(
        mem,
        device::set_stream_source_freq(shared(mem)?, this, stream, setting),
    )
}

body!(pub(super) GET_STREAM_SOURCE_FREQ = get_stream_source_freq, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn get_stream_source_freq<M: Mem>(
    mem: &mut M,
    [this, stream, output, ..]: [u32; 7],
) -> Result<Ret, Stop> {
    let value = device::get_stream_source_freq(shared(mem)?, this, stream)?;
    answer(mem, output, value)
}

body!(pub(super) SET_INDICES = set_indices, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn set_indices<M: Mem>(mem: &mut M, [this, pointer, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(mem, device::set_indices(shared(mem)?, this, pointer, None))
}

body!(pub(super) SET_INDICES8 = set_indices8, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn set_indices8<M: Mem>(mem: &mut M, [this, pointer, base, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(
        mem,
        device::set_indices(shared(mem)?, this, pointer, Some(base)),
    )
}

body!(pub(super) SET_TEXTURE = set_texture, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn set_texture<M: Mem>(mem: &mut M, [this, stage, pointer, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(mem, device::set_texture(shared(mem)?, this, stage, pointer))
}

body!(pub(super) BEGIN_SCENE = begin_scene, inputs: &[Input::Stack(0)], outputs: EAX, pop: 4);
fn begin_scene<M: Mem>(mem: &mut M, [this, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(mem, device::set_scene(shared(mem)?, this, true))
}

body!(pub(super) END_SCENE = end_scene, inputs: &[Input::Stack(0)], outputs: EAX, pop: 4);
fn end_scene<M: Mem>(mem: &mut M, [this, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(mem, device::set_scene(shared(mem)?, this, false))
}

body!(pub(super) STATEBLOCK_CAPTURE = stateblock_capture, inputs: &[Input::Stack(0)], outputs: EAX, pop: 4);
fn stateblock_capture<M: Mem>(mem: &mut M, [this, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(mem, device::update_state_block(shared(mem)?, this, false))
}

body!(pub(super) STATEBLOCK_APPLY = stateblock_apply, inputs: &[Input::Stack(0)], outputs: EAX, pop: 4);
fn stateblock_apply<M: Mem>(mem: &mut M, [this, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(mem, device::update_state_block(shared(mem)?, this, true))
}

body!(pub(super) SET_NPATCH_MODE = set_npatch_mode, inputs: &[Input::Stack(0), Input::Stack(1)], outputs: EAX, pop: 8);
fn set_npatch_mode<M: Mem>(mem: &mut M, [this, segments, ..]: [u32; 7]) -> Result<Ret, Stop> {
    finish(
        mem,
        device::set_npatch_mode(shared(mem)?, this, f32::from_bits(segments)),
    )
}

body!(pub(super) GET_LEVEL_DESC = get_level_desc, inputs: &[Input::Stack(0), Input::Stack(1), Input::Stack(2)], outputs: EAX, pop: 12);
fn get_level_desc<M: Mem>(mem: &mut M, [this, level, output, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let value = device::level_desc(shared(mem)?, this, level)?;
    answer(mem, output, value)
}

pub(super) fn lookup(method: &str) -> Option<adv_cpu::body::DirectBody> {
    Some(match method {
        "IDirect3DDevice9::SetRenderState" => SET_RENDER.direct,
        "IDirect3DDevice8::SetRenderState" => SET_RENDER8.direct,
        "IDirect3DDevice8::GetRenderState" => GET_RENDER8.direct,
        "IDirect3DDevice8::SetTextureStageState" => SET_STAGE8.direct,
        "IDirect3DDevice8::GetTextureStageState" => GET_STAGE8.direct,
        "IDirect3DDevice9::GetRenderState" => GET_RENDER.direct,
        "IDirect3DDevice9::SetTextureStageState" => SET_STAGE.direct,
        "IDirect3DDevice9::GetTextureStageState" => GET_STAGE.direct,
        "IDirect3DDevice9::SetSamplerState" => SET_SAMPLER.direct,
        "IDirect3DDevice9::GetSamplerState" => GET_SAMPLER.direct,
        "IDirect3DDevice9::SetFVF" => SET_FVF.direct,
        "IDirect3DDevice9::GetFVF" => GET_FVF.direct,
        "IDirect3DDevice9::SetViewport" => SET_VIEWPORT.direct,
        "IDirect3DDevice9::GetViewport" => GET_VIEWPORT.direct,
        "IDirect3DDevice9::SetScissorRect" => SET_SCISSOR.direct,
        "IDirect3DDevice9::GetScissorRect" => GET_SCISSOR.direct,
        "IDirect3DDevice9::SetTransform" => SET_TRANSFORM.direct,
        "IDirect3DDevice9::GetTransform" => GET_TRANSFORM.direct,
        "IDirect3DDevice9::MultiplyTransform" => MULTIPLY_TRANSFORM.direct,
        "IDirect3DDevice9::SetClipPlane" => SET_CLIP_PLANE.direct,
        "IDirect3DDevice9::GetClipPlane" => GET_CLIP_PLANE.direct,
        "IDirect3DDevice9::SetVertexShaderConstantF" => SET_VERTEX_F.direct,
        "IDirect3DDevice9::GetVertexShaderConstantF" => GET_VERTEX_F.direct,
        "IDirect3DDevice9::SetVertexShaderConstantI" => SET_VERTEX_I.direct,
        "IDirect3DDevice9::GetVertexShaderConstantI" => GET_VERTEX_I.direct,
        "IDirect3DDevice9::SetVertexShaderConstantB" => SET_VERTEX_B.direct,
        "IDirect3DDevice9::GetVertexShaderConstantB" => GET_VERTEX_B.direct,
        "IDirect3DDevice9::SetPixelShaderConstantF" => SET_PIXEL_F.direct,
        "IDirect3DDevice9::GetPixelShaderConstantF" => GET_PIXEL_F.direct,
        "IDirect3DDevice9::SetPixelShaderConstantI" => SET_PIXEL_I.direct,
        "IDirect3DDevice9::GetPixelShaderConstantI" => GET_PIXEL_I.direct,
        "IDirect3DDevice9::SetPixelShaderConstantB" => SET_PIXEL_B.direct,
        "IDirect3DDevice9::GetPixelShaderConstantB" => GET_PIXEL_B.direct,
        "IDirect3DDevice9::SetVertexShader" => SET_VERTEX_SHADER.direct,
        "IDirect3DDevice9::SetPixelShader" => SET_PIXEL_SHADER.direct,
        "IDirect3DDevice9::SetVertexDeclaration" => SET_VERTEX_DECLARATION.direct,
        "IDirect3DDevice9::SetStreamSource" => SET_STREAM_SOURCE.direct,
        "IDirect3DDevice8::SetStreamSource" => SET_STREAM_SOURCE8.direct,
        "IDirect3DDevice8::SetIndices" => SET_INDICES8.direct,
        "IDirect3DDevice9::SetStreamSourceFreq" => SET_STREAM_SOURCE_FREQ.direct,
        "IDirect3DDevice9::GetStreamSourceFreq" => GET_STREAM_SOURCE_FREQ.direct,
        "IDirect3DDevice9::SetIndices" => SET_INDICES.direct,
        "IDirect3DDevice9::SetTexture" => SET_TEXTURE.direct,
        "IDirect3DDevice9::BeginScene" => BEGIN_SCENE.direct,
        "IDirect3DDevice9::EndScene" => END_SCENE.direct,
        "IDirect3DStateBlock9::Capture" => STATEBLOCK_CAPTURE.direct,
        "IDirect3DStateBlock9::Apply" => STATEBLOCK_APPLY.direct,
        "IDirect3DDevice9::SetNPatchMode" => SET_NPATCH_MODE.direct,
        "IDirect3DTexture9::GetLevelDesc" => GET_LEVEL_DESC.direct,
        _ => return None,
    })
}
