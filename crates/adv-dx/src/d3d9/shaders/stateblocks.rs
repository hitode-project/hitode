//! State blocks retain precisely the object slots they capture. Recording
//! redirects setters into an isolated snapshot, leaving current device state
//! unchanged until Apply. Capture refreshes only the recorded subset. Apply
//! borrows an immutable snapshot across device updates without copying maps.
//! An unchanged captured subset retains its snapshot, including exact float bits.
use super::*;
use crate::fixed::{Block, Members, Setting, slots::Slots};
use smallvec::SmallVec;
use std::rc::Rc;

const IID_BLOCK: Iid = [
    0x8e, 0x41, 0xe6, 0xb0, 0xce, 0xbb, 0x10, 0x4c, 0xab, 0x3b, 0xab, 0xa8, 0x00, 0xb5, 0xbb, 0xca,
];
#[derive(Clone, Default)]
struct ConstantMask {
    floats: Slots<usize, 4>,
    integers: Slots<usize, 1>,
    booleans: Slots<usize, 1>,
}
impl ConstantMask {
    fn all(stage: Stage) -> Self {
        Self {
            floats: (0..constant_limit(stage, ConstantKind::Float) as usize).collect(),
            integers: (0..16).collect(),
            booleans: (0..16).collect(),
        }
    }
    fn mark(&mut self, kind: ConstantKind, range: std::ops::Range<usize>) {
        match kind {
            ConstantKind::Float => self.floats.extend(range),
            ConstantKind::Integer => self.integers.extend(range),
            ConstantKind::Boolean => self.booleans.extend(range),
        }
    }
}
#[derive(Clone, Default)]
struct Mask {
    dirty: u16,
    vertex: bool,
    pixel: bool,
    vertex_constants: ConstantMask,
    pixel_constants: ConstantMask,
    declaration: bool,
    streams: Slots<usize, 1>,
    frequencies: Slots<usize, 1>,
    indices: bool,
    texture: bool,
    textures: Slots<usize, 1>,
}
#[cfg(feature = "d3d9-counters")]
impl Mask {
    fn items(&self) -> u64 {
        let constants = |m: &ConstantMask| m.floats.len() + m.integers.len() + m.booleans.len();
        ([
            self.vertex,
            self.pixel,
            self.declaration,
            self.indices,
            self.texture,
        ]
        .into_iter()
        .filter(|v| *v)
        .count()
            + self.streams.len()
            + self.frequencies.len()
            + self.textures.len()
            + constants(&self.vertex_constants)
            + constants(&self.pixel_constants)) as u64
    }
}
impl Mask {
    /// The state classes holding at least one member, one bit per class.
    fn classes(&self) -> u16 {
        let constants = |m: &ConstantMask| {
            !(m.floats.is_empty() && m.integers.is_empty() && m.booleans.is_empty())
        };
        [
            self.declaration,
            self.vertex,
            self.pixel,
            !self.streams.is_empty() || !self.frequencies.is_empty(),
            self.indices,
            self.texture || !self.textures.is_empty(),
            constants(&self.vertex_constants),
            constants(&self.pixel_constants),
        ]
        .into_iter()
        .enumerate()
        .fold(0, |bits, (class, member)| {
            bits | (u16::from(member) << (class + 7))
        })
    }
}
pub(in crate::d3d9) struct Snapshot {
    pub(in crate::d3d9) fixed: Block,
    pub(in crate::d3d9) shaders: Bindings,
    buffers: buffers::Bindings,
    texture: Option<Id>,
    mask: Mask,
}
pub(in crate::d3d9) struct HotStateBlock {
    snapshot: Rc<Snapshot>,
    pub(in crate::d3d9) device: Rc<std::cell::RefCell<super::super::HotDevice>>,
    pub(in crate::d3d9) classes: u16,
    pub(in crate::d3d9) fingerprints: [u128; 15],
}
pub(in crate::d3d9) struct StateBlock {
    pointer: u32,
    pub(in crate::d3d9) device: Id,
    /// Whether the block holds a device reference; Direct3D 8 tokens do not.
    holds_device: bool,
    pub(in crate::d3d9) hot: Rc<std::cell::RefCell<HotStateBlock>>,
}
impl HotStateBlock {
    fn dirty(&self, d: &HotDevice) -> u16 {
        let mut classes = self.classes;
        let mut dirty = 0;
        while classes != 0 {
            let class = classes.trailing_zeros() as usize;
            classes &= classes - 1;
            if self.fingerprints[class] != d.fingerprint(class) {
                dirty |= 1 << class;
            }
        }
        dirty
    }

    fn members(&self, dirty: u16) -> (Mask, Members) {
        let mut m = self.snapshot.mask.clone();
        let mut fixed = self.snapshot.fixed.members.clone();
        m.dirty = dirty;
        let changed = |class: usize| dirty & (1u16 << class) != 0;
        fixed.retain_classes(m.dirty);
        m.declaration &= changed(7);
        m.vertex &= changed(8);
        m.pixel &= changed(9);
        if !changed(10) {
            m.streams = Default::default();
            m.frequencies = Default::default();
        }
        m.indices &= changed(11);
        m.texture &= changed(12);
        if !changed(12) {
            m.textures = Default::default();
        }
        if !changed(13) {
            m.vertex_constants = Default::default();
        }
        if !changed(14) {
            m.pixel_constants = Default::default();
        }
        (m, fixed)
    }
}
impl Snapshot {
    fn current(env: &ServiceEnv<'_>, id: Id, (mask, fixed): (Mask, Members)) -> Option<Self> {
        let Payload::Device(d) = com(env).get_identity(&env.services.objects, id)? else {
            return None;
        };
        let hot = d.hot.borrow();
        Some(Self {
            fixed: Block::new(&hot.fixed, fixed),
            shaders: hot.shaders.clone(),
            buffers: hot.buffers.clone(),
            texture: hot.texture,
            mask,
        })
    }
    pub(super) fn mark_constants(
        &mut self,
        stage: Stage,
        kind: ConstantKind,
        range: std::ops::Range<usize>,
    ) {
        match stage {
            Stage::Vertex => &mut self.mask.vertex_constants,
            Stage::Pixel => &mut self.mask.pixel_constants,
        }
        .mark(kind, range);
    }
    fn identities(&self) -> Vec<Id> {
        let mut ids = Vec::new();
        for (captured, id) in [
            (self.mask.vertex, self.shaders.vertex),
            (self.mask.pixel, self.shaders.pixel),
            (self.mask.declaration, self.buffers.declaration),
            (self.mask.indices, self.buffers.indices),
            (self.mask.texture, self.texture),
        ] {
            if captured && let Some(id) = id {
                ids.push(id);
            }
        }
        for stream in &self.mask.streams {
            if let Some(id) = self.buffers.streams[stream].buffer {
                ids.push(id);
            }
        }
        for slot in &self.mask.textures {
            if let Some(id) = self.shaders.textures[slot] {
                ids.push(id);
            }
        }
        ids
    }
}
/// Whether a Capture or Apply of the block at `pointer` transfers nothing.
pub(in crate::d3d9) fn unchanged(env: &mut ServiceEnv<'_>, pointer: u32, _capture: bool) -> bool {
    let Some(b) = block(env, pointer) else {
        return false;
    };
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, b.device) else {
        return false;
    };
    let unchanged = d.recording.is_none() && b.hot.borrow().dirty(&d.hot.borrow()) == 0;
    #[cfg(feature = "d3d9-counters")]
    if unchanged && !_capture {
        count_apply(env, 0);
    }
    unchanged
}
pub(in crate::d3d9) fn register(registry: &mut Registry) {
    for api in [
        block_query_ABI,
        block_add_ref_ABI,
        block_release_ABI,
        block_device_ABI,
        super::super::unchanged::unless_unchanged!(
            with_private_releases!(capture_ABI),
            super::super::unchanged::state_block
        ),
        super::super::unchanged::unless_unchanged!(
            with_private_releases!(apply_ABI),
            super::super::unchanged::state_block
        ),
        create_ABI,
        begin_ABI,
        with_private_releases!(end_ABI),
    ] {
        registry.register(api);
    }
}
unknown!(
    block_query,
    block_add_ref,
    block_release,
    "IDirect3DStateBlock9::QueryInterface",
    "IDirect3DStateBlock9::AddRef",
    "IDirect3DStateBlock9::Release"
);
fn block<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<&'a StateBlock> {
    match com(env).get::<Payload>(&env.services.objects, pointer.into())? {
        Payload::StateBlock(b) => Some(b),
        _ => None,
    }
}
fn retain_snapshot(env: &mut ServiceEnv<'_>, snapshot: &Snapshot) -> bool {
    let mut retained = Vec::new();
    for id in snapshot.identities() {
        if !com(env).retain_internal(&mut env.services.objects, id) {
            for id in retained {
                release_binding(env, Some(id));
            }
            return false;
        }
        retained.push(id);
    }
    true
}
struct Change {
    slot: Slot,
    old: Option<Id>,
    new: Option<Id>,
}
impl Change {
    /// Sync only the pointers whose identities changed. The direct path has
    /// already resolved every changed object before committing the transfer.
    fn publish(&self, hot: &mut HotDevice, env: Option<&ServiceEnv<'_>>) {
        let (pointer, len, clean) = match (self.new, env) {
            (None, _) => (0, 0, false),
            (Some(id), None) => {
                let (pointer, clean) = hot.binding_info(id);
                (pointer, 0, clean)
            }
            (Some(id), Some(env)) => match com(env).get_identity(&env.services.objects, id) {
                Some(Payload::Buffer(b)) => (b.pointer, b.len, false),
                Some(Payload::Declaration(d)) => (d.pointer, 0, false),
                Some(Payload::Shader(s)) => (s.pointer, 0, false),
                Some(Payload::Resource(r)) => {
                    (r.pointer, 0, resources::is_texture_clean(env, r.pointer))
                }
                _ => unreachable!(),
            },
        };
        match self.slot {
            Slot::Vertex => hot.vertex_shader_ptr = pointer,
            Slot::Pixel => hot.pixel_shader_ptr = pointer,
            Slot::Declaration => hot.declaration_ptr = pointer,
            Slot::Indices => hot.indices_ptr = pointer,
            Slot::Stream(i) => {
                hot.stream_ptrs[i] = pointer;
                hot.stream_lens[i] = len;
            }
            Slot::Texture => hot.set_texture_slot(0, pointer, clean),
            Slot::TextureAt(i) => hot.set_texture_slot(i, pointer, clean),
        }
    }
}
fn changes(
    hot: &HotDevice,
    snapshot: &Snapshot,
    mask: &Mask,
    apply: bool,
) -> SmallVec<[Change; 4]> {
    let mut pairs = SmallVec::new();
    let mut push = |slot, current, captured| {
        if current != captured {
            let (old, new) = if apply {
                (current, captured)
            } else {
                (captured, current)
            };
            pairs.push(Change { slot, old, new });
        }
    };
    if mask.vertex {
        push(Slot::Vertex, hot.shaders.vertex, snapshot.shaders.vertex);
    }
    if mask.pixel {
        push(Slot::Pixel, hot.shaders.pixel, snapshot.shaders.pixel);
    }
    if mask.declaration {
        push(
            Slot::Declaration,
            hot.buffers.declaration,
            snapshot.buffers.declaration,
        );
    }
    if mask.indices {
        push(Slot::Indices, hot.buffers.indices, snapshot.buffers.indices);
    }
    if mask.texture {
        push(Slot::Texture, hot.texture, snapshot.texture);
    }
    for i in &mask.streams {
        push(
            Slot::Stream(i),
            hot.buffers.streams[i].buffer,
            snapshot.buffers.streams[i].buffer,
        );
    }
    for i in &mask.textures {
        push(
            Slot::TextureAt(i),
            hot.shaders.textures[i],
            snapshot.shaders.textures[i],
        );
    }
    pairs
}
fn retain_changes(env: &mut ServiceEnv<'_>, changes: &[Change]) -> bool {
    for (i, change) in changes.iter().enumerate() {
        if let Some(id) = change.new
            && !com(env).retain_internal(&mut env.services.objects, id)
        {
            for retained in &changes[..i] {
                release_binding(env, retained.new);
            }
            return false;
        }
    }
    true
}
pub(in crate::d3d9) fn release_snapshot(env: &mut ServiceEnv<'_>, snapshot: Snapshot) {
    for id in snapshot.identities() {
        release_binding(env, Some(id));
    }
}
pub(in crate::d3d9) fn destroy(env: &mut ServiceEnv<'_>, block: StateBlock) {
    for id in block.hot.borrow().snapshot.identities() {
        release_binding(env, Some(id));
    }
    if block.holds_device
        && let Some(released) = com(env).release_identity(&mut env.services.objects, block.device)
        && let Some(dead) = released.destroyed
    {
        super::super::destroy(env, dead);
    }
}
/// Make a block the device owns, as a Direct3D 8 token is: it no longer
/// keeps the device alive.
pub(in crate::d3d9) fn detach_device(env: &mut ServiceEnv<'_>, pointer: u32) {
    let Some(Payload::StateBlock(block)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, pointer.into())
    else {
        return;
    };
    if std::mem::take(&mut block.holds_device) {
        let device = block.device;
        let _ = com(env).release_identity(&mut env.services.objects, device);
    }
}
pub(in crate::d3d9) fn has_outstanding(env: &ServiceEnv<'_>, device: Id) -> bool {
    let com = com(env);
    let Some(Payload::Device(d)) = com.get_identity(&env.services.objects, device) else {
        return false;
    };
    d.hot.borrow().children.values().any(|&id| {
        matches!(
            com.get_identity(&env.services.objects, id),
            Some(Payload::StateBlock(_))
        )
    })
}
fn mask(env: &ServiceEnv<'_>, device: Id, kind: i32) -> Option<(Mask, Members)> {
    let Payload::Device(d) = com(env).get_identity(&env.services.objects, device)? else {
        return None;
    };
    let hot = d.hot.borrow();
    let all = kind == 1;
    let vertex = all || kind == 3;
    let pixel = all || kind == 2;
    if !all && !vertex && !pixel {
        return None;
    }
    // SDK vertex-state membership among the render states this frontend stores.
    let vertex_render = [
        9, 22, 28, 29, 34, 35, 36, 37, 38, 48, 136, 137, 139, 140, 141, 142, 143, 145, 146, 147,
        148, 151, 152, 154, 155, 156, 157, 158, 159, 160, 161, 162, 163, 166, 167, 170, 172, 173,
        178, 179, 180, 181, 182, 183, 184,
    ];
    Some((
        Mask {
            dirty: 0,
            vertex,
            pixel,
            vertex_constants: if vertex {
                ConstantMask::all(Stage::Vertex)
            } else {
                ConstantMask::default()
            },
            pixel_constants: if pixel {
                ConstantMask::all(Stage::Pixel)
            } else {
                ConstantMask::default()
            },
            declaration: vertex,
            streams: if all {
                (0..16).collect()
            } else {
                Slots::default()
            },
            frequencies: if vertex {
                (0..16).collect()
            } else {
                Slots::default()
            },
            indices: all,
            texture: all,
            textures: if all {
                (1..20).collect()
            } else {
                Slots::default()
            },
        },
        Members {
            material: vertex,
            lights: if vertex {
                hot.fixed.lights.keys().copied().collect()
            } else {
                Default::default()
            },
            light_enable: if vertex {
                hot.fixed.lights.keys().copied().collect()
            } else {
                Default::default()
            },
            fvf: vertex,
            render: hot
                .fixed
                .render
                .keys()
                .copied()
                .filter(|i| {
                    all || (vertex && vertex_render.contains(i))
                        || (pixel && (matches!(*i, 9 | 36 | 37 | 38) || !vertex_render.contains(i)))
                })
                .collect(),
            stage: hot
                .fixed
                .stage
                .keys()
                .copied()
                .filter(|i| {
                    all || (vertex && matches!(i, 11 | 24)) || (pixel && !matches!(i, 11 | 24))
                })
                .collect(),
            stage_slots: hot
                .fixed
                .stage_slots
                .iter()
                .enumerate()
                .flat_map(|(i, map)| {
                    map.keys()
                        .copied()
                        .filter(move |key| {
                            all || (vertex && matches!(key, 11 | 24))
                                || (pixel && !matches!(key, 11 | 24))
                        })
                        .map(move |key| (i, key))
                })
                .collect(),
            sampler: if pixel {
                hot.fixed.sampler.keys().copied().collect()
            } else {
                Slots::default()
            },
            sampler_slots: hot
                .fixed
                .sampler_slots
                .iter()
                .enumerate()
                .skip(1)
                .filter(|(i, _)| all || (pixel && *i < 16) || (vertex && *i >= 16))
                .flat_map(|(i, map)| map.keys().map(move |&key| (i, key)))
                .collect(),
            viewport: all,
            scissor: all,
            transforms: if all {
                (0..3).collect()
            } else {
                Slots::default()
            },
            clip_planes: if vertex {
                (0..6).collect()
            } else {
                Slots::default()
            },
        },
    ))
}
fn make_op(
    env: &mut ServiceEnv<'_>,
    device: Id,
    snapshot: Snapshot,
    fingerprints: [u128; 15],
) -> Result<u32, u32> {
    let Some(hot_device) = com(env)
        .get_identity(&env.services.objects, device)
        .and_then(|p| match p {
            Payload::Device(d) => Some(Rc::clone(&d.hot)),
            _ => None,
        })
    else {
        release_snapshot(env, snapshot);
        return Err(INVALID);
    };
    if com(env)
        .add_ref_identity(&mut env.services.objects, device)
        .is_none()
    {
        release_snapshot(env, snapshot);
        return Err(OUT_OF_MEMORY);
    }
    let retained = snapshot.identities();
    let hot = Rc::new(std::cell::RefCell::new(HotStateBlock {
        device: hot_device,
        classes: snapshot.mask.classes() | snapshot.fixed.members.classes(),
        snapshot: Rc::new(snapshot),
        fingerprints,
    }));
    let Some((pointer, id)) = object(
        env,
        "IDirect3DStateBlock9",
        IID_BLOCK,
        Payload::StateBlock(Box::new(StateBlock {
            pointer: 0,
            device,
            holds_device: true,
            hot: Rc::clone(&hot),
        })),
    ) else {
        for id in retained {
            release_binding(env, Some(id));
        }
        let _ = com(env).release_identity(&mut env.services.objects, device);
        return Err(OUT_OF_MEMORY);
    };
    if let Some(Payload::StateBlock(b)) = com(env).get_identity_mut(&mut env.services.objects, id) {
        b.pointer = pointer;
    }
    env.ext
        .get::<State>()
        .shared
        .borrow_mut()
        .register_state_block(pointer, hot);
    Ok(pointer)
}
pub(in crate::d3d9) fn create_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    kind: i32,
) -> Result<u32, u32> {
    let Some(id) = device_id(env, this) else {
        return Err(INVALID);
    };
    if device(env, this).unwrap().recording.is_some() {
        return Err(INVALID);
    }
    let Some(mask) = mask(env, id, kind) else {
        return Err(INVALID);
    };
    let snapshot = Snapshot::current(env, id, mask).unwrap();
    if !retain_snapshot(env, &snapshot) {
        return Err(OUT_OF_MEMORY);
    }
    let fingerprints = device(env, this).unwrap().hot.borrow().fingerprints();
    make_op(env, id, snapshot, fingerprints)
}
#[win32(d3d9,name="IDirect3DDevice9::CreateStateBlock",level=implement)]
pub(in crate::d3d9) fn create(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    kind: i32,
    output: GuestPtr<u32>,
) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| create_op(env, this.addr(), kind)) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
pub(in crate::d3d9) fn begin_op(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    let Some(id) = device_id(env, this) else {
        return INVALID;
    };
    if device(env, this).unwrap().recording.is_some() {
        return INVALID;
    }
    let snapshot = Snapshot::current(env, id, (Mask::default(), Members::default())).unwrap();
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, id) else {
        return INVALID;
    };
    d.recording = Some(snapshot);
    d.hot.borrow_mut().recording = true;
    0
}
#[win32(d3d9,name="IDirect3DDevice9::BeginStateBlock",level=state)]
pub(in crate::d3d9) fn begin(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| begin_op(env, this.addr()))
}
pub(in crate::d3d9) fn end_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(id) = device_id(env, this) else {
        return Err(INVALID);
    };
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, id) else {
        return Err(INVALID);
    };
    let Some(snapshot) = d.recording.take() else {
        return Err(INVALID);
    };
    d.hot.borrow_mut().recording = false;
    make_op(env, id, snapshot, [u128::MAX; 15])
}
#[win32(d3d9,name="IDirect3DDevice9::EndStateBlock",level=implement)]
pub(in crate::d3d9) fn end(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| end_op(env, this.addr())) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
pub(in crate::d3d9) fn block_device_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(b) = block(env, this) else {
        return Err(INVALID);
    };
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, b.device) else {
        return Err(INVALID);
    };
    let pointer = d.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
#[win32(d3d9,name="IDirect3DStateBlock9::GetDevice",level=implement)]
fn block_device(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| block_device_op(env, this.addr())) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
pub(in crate::d3d9) fn capture_op(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    update(env, this, false)
}
#[win32(d3d9,name="IDirect3DStateBlock9::Capture",level=state)]
pub(in crate::d3d9) fn capture(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| capture_op(env, this.addr()))
}
fn copy_constants(stage: Stage, target: &mut Constants, source: &Constants, mask: &ConstantMask) {
    // A complete stage owns an immutable register file until its next write.
    // Partial state blocks must still preserve every unselected register.
    if mask.floats.len() == constant_limit(stage, ConstantKind::Float) as usize
        && mask.integers.len() == 16
        && mask.booleans.len() == 16
    {
        target.clone_from(source);
        return;
    }
    for i in &mask.floats {
        target.write_register(i, source.register_bits(i));
    }
    for i in &mask.integers {
        target.write_register(i + 256, source.register_bits(i + 256));
    }
    for i in &mask.booleans {
        target.write_register(i + 272, source.register_bits(i + 272));
    }
}
pub(in crate::d3d9) fn apply_op(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    update(env, this, true)
}
#[win32(d3d9,name="IDirect3DStateBlock9::Apply",level=state)]
pub(in crate::d3d9) fn apply(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| apply_op(env, this.addr()))
}

fn update(env: &mut ServiceEnv<'_>, pointer: u32, apply: bool) -> u32 {
    let Some(b) = block(env, pointer) else {
        return INVALID;
    };
    let block = Rc::clone(&b.hot);
    block
        .borrow_mut()
        .update(apply, Some(env))
        .map_or_else(|code| code, |_| 0)
}

impl HotStateBlock {
    /// The ABI and direct body use one membership plan and commit. With no
    /// ServiceEnv only transfers that need no object destruction can be committed.
    pub(in crate::d3d9) fn update(
        &mut self,
        apply: bool,
        mut env: Option<&mut ServiceEnv<'_>>,
    ) -> Result<bool, u32> {
        let mut device = self.device.borrow_mut();
        let hot = &mut *device;
        if hot.recording {
            return Err(INVALID);
        }
        let dirty = self.dirty(hot);
        if dirty == 0 {
            #[cfg(feature = "d3d9-counters")]
            if apply && let Some(env) = env {
                count_apply(env, 0);
            }
            return Ok(false);
        }
        let (mask, fixed) = self.members(dirty);
        let changes = changes(hot, &self.snapshot, &mask, apply);
        if let Some(env) = env.as_deref_mut() {
            if !retain_changes(env, &changes) {
                return Err(OUT_OF_MEMORY);
            }
        } else {
            hot.transfer_bindings(changes.iter().map(|c| (c.old, c.new)))
                .map_err(|_| INVALID)?;
        }
        if apply {
            let snapshot = &self.snapshot;
            snapshot.fixed.apply(hot.fixed.state_mut(), &fixed);
            transfer(
                (&mut hot.shaders, &mut hot.buffers, &mut hot.texture),
                (&snapshot.shaders, &snapshot.buffers, snapshot.texture),
                &mask,
            );
            for change in &changes {
                change.publish(hot, env.as_deref());
            }
            for class in 0..15 {
                if mask.dirty & (1 << class) != 0 {
                    hot.touch(class);
                }
            }
            #[cfg(feature = "d3d9-counters")]
            if let Some(env) = env.as_deref_mut() {
                count_apply(env, mask.items() + fixed.len() as u64);
            }
        } else {
            let snapshot =
                Rc::get_mut(&mut self.snapshot).expect("capture has exclusive snapshot ownership");
            snapshot.fixed.capture(&hot.fixed, &fixed);
            transfer(
                (
                    &mut snapshot.shaders,
                    &mut snapshot.buffers,
                    &mut snapshot.texture,
                ),
                (&hot.shaders, &hot.buffers, hot.texture),
                &mask,
            );
        }
        self.fingerprints = hot.fingerprints();
        drop(device);
        if let Some(env) = env {
            for change in &changes {
                release_binding(env, change.old);
            }
        }
        Ok(true)
    }
}
#[cfg(feature = "d3d9-counters")]
fn count_apply(env: &mut ServiceEnv<'_>, items: u64) {
    let count = &mut env.ext.get_mut::<State>().frames;
    count.stateblock_applies += 1;
    count.stateblock_items += items;
}
fn transfer(
    target: (&mut Bindings, &mut buffers::Bindings, &mut Option<Id>),
    source: (&Bindings, &buffers::Bindings, Option<Id>),
    mask: &Mask,
) {
    let (shaders, buffers, texture) = target;
    let (source_shaders, source_buffers, source_texture) = source;
    if mask.vertex {
        shaders.vertex = source_shaders.vertex;
    }
    if mask.pixel {
        shaders.pixel = source_shaders.pixel;
    }
    copy_constants(
        Stage::Vertex,
        &mut shaders.vertex_constants,
        &source_shaders.vertex_constants,
        &mask.vertex_constants,
    );
    copy_constants(
        Stage::Pixel,
        &mut shaders.pixel_constants,
        &source_shaders.pixel_constants,
        &mask.pixel_constants,
    );
    if mask.declaration {
        buffers.declaration = source_buffers.declaration;
    }
    for i in &mask.streams {
        buffers.streams[i] = source_buffers.streams[i];
    }
    for i in &mask.frequencies {
        buffers.frequencies[i] = source_buffers.frequencies[i];
    }
    if mask.indices {
        buffers.indices = source_buffers.indices;
        buffers.base_vertex = source_buffers.base_vertex;
    }
    if mask.texture {
        *texture = source_texture;
    }
    for slot in &mask.textures {
        shaders.textures[slot] = source_shaders.textures[slot];
    }
}
#[derive(Clone, Copy)]
enum Slot {
    Vertex,
    Pixel,
    Declaration,
    Indices,
    Texture,
    TextureAt(usize),
    Stream(usize),
}
fn slot(snapshot: &Snapshot, slot: Slot) -> (bool, Option<Id>) {
    match slot {
        Slot::Vertex => (snapshot.mask.vertex, snapshot.shaders.vertex),
        Slot::Pixel => (snapshot.mask.pixel, snapshot.shaders.pixel),
        Slot::Declaration => (snapshot.mask.declaration, snapshot.buffers.declaration),
        Slot::Indices => (snapshot.mask.indices, snapshot.buffers.indices),
        Slot::Texture => (snapshot.mask.texture, snapshot.texture),
        Slot::TextureAt(i) => (
            snapshot.mask.textures.contains(&i),
            snapshot.shaders.textures[i],
        ),
        Slot::Stream(i) => (
            snapshot.mask.streams.contains(&i),
            snapshot.buffers.streams[i].buffer,
        ),
    }
}
fn record(env: &mut ServiceEnv<'_>, device: Id, key: Slot, new: Option<Id>) -> Option<u32> {
    record_with(env, device, key, new, 0)
}
fn record_with(
    env: &mut ServiceEnv<'_>,
    device: Id,
    key: Slot,
    new: Option<Id>,
    base_vertex: u32,
) -> Option<u32> {
    let Payload::Device(d) = com(env).get_identity(&env.services.objects, device)? else {
        return None;
    };
    let (captured, old) = slot(d.recording.as_ref()?, key);
    let old = if captured { old } else { None };
    if new != old && new.is_some_and(|id| !com(env).retain_internal(&mut env.services.objects, id))
    {
        return Some(OUT_OF_MEMORY);
    }
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, device)
    else {
        return Some(INVALID);
    };
    let r = d.recording.as_mut().unwrap();
    match key {
        Slot::Vertex => {
            r.mask.vertex = true;
            r.shaders.vertex = new;
        }
        Slot::Pixel => {
            r.mask.pixel = true;
            r.shaders.pixel = new;
        }
        Slot::Declaration => {
            r.mask.declaration = true;
            r.buffers.declaration = new;
            r.fixed.record(Setting::Fvf(0));
        }
        Slot::Indices => {
            r.mask.indices = true;
            r.buffers.indices = new;
            r.buffers.base_vertex = base_vertex;
        }
        Slot::Texture => {
            r.mask.texture = true;
            r.texture = new;
        }
        Slot::TextureAt(i) => {
            r.mask.textures.insert(i);
            r.shaders.textures[i] = new;
        }
        Slot::Stream(i) => {
            r.mask.streams.insert(i);
            r.buffers.streams[i].buffer = new;
        }
    }
    if new != old {
        release_binding(env, old);
    }
    Some(0)
}
pub(in crate::d3d9) fn record_shader(
    env: &mut ServiceEnv<'_>,
    device: Id,
    stage: Stage,
    new: Option<Id>,
) -> Option<u32> {
    record(
        env,
        device,
        match stage {
            Stage::Vertex => Slot::Vertex,
            Stage::Pixel => Slot::Pixel,
        },
        new,
    )
}
pub(in crate::d3d9) fn record_declaration(
    env: &mut ServiceEnv<'_>,
    device: Id,
    new: Option<Id>,
) -> Option<u32> {
    record(env, device, Slot::Declaration, new)
}
pub(in crate::d3d9) fn record_indices(
    env: &mut ServiceEnv<'_>,
    device: Id,
    new: Option<Id>,
    base_vertex: u32,
) -> Option<u32> {
    record_with(env, device, Slot::Indices, new, base_vertex)
}
pub(in crate::d3d9) fn record_texture(
    env: &mut ServiceEnv<'_>,
    device: Id,
    new: Option<Id>,
) -> Option<u32> {
    record(env, device, Slot::Texture, new)
}
pub(in crate::d3d9) fn record_texture_slot(
    env: &mut ServiceEnv<'_>,
    device: Id,
    index: usize,
    new: Option<Id>,
) -> Option<u32> {
    if index == 0 {
        return record_texture(env, device, new);
    }
    if index >= 20 {
        return Some(INVALID);
    }
    record(env, device, Slot::TextureAt(index), new)
}
pub(in crate::d3d9) fn record_frequency(snapshot: &mut Snapshot, stream: usize, setting: u32) {
    snapshot.mask.frequencies.insert(stream);
    snapshot.mask.dirty |= 1 << 10;
    snapshot.buffers.frequencies[stream] = setting;
}
pub(in crate::d3d9) fn record_stream(
    env: &mut ServiceEnv<'_>,
    device: Id,
    index: u32,
    stream: buffers::Stream,
) -> Option<u32> {
    if index >= 16 {
        return Some(INVALID);
    }
    let result = record(env, device, Slot::Stream(index as usize), stream.buffer)?;
    if result == 0
        && let Some(Payload::Device(d)) =
            com(env).get_identity_mut(&mut env.services.objects, device)
    {
        d.recording.as_mut().unwrap().buffers.streams[index as usize] = stream;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "d3d9-counters")]
    #[test]
    // spec: GFX-REC-8, GFX-SHADER-4
    fn d3d9_differential_stateblock_work_counts_class_members_and_unchanged_reapplication() {
        let mut m = crate::d3d9::tests::machine();
        m.sys.objects = Objects::default();
        m.ext.get_mut::<State>().com = Com::new(&mut m.sys.objects).unwrap();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (pointer, id, _, _) = crate::d3d9::tests::setup(&mut env);
        let output = GuestPtr::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
        assert_eq!(create(&mut env, GuestPtr::new(pointer), 1, output), 0);
        let this = GuestPtr::new(output.read(env.cpu).unwrap());
        // The render class: render states, material and lights.
        let render_items = env.with_service_env(|e| {
            let mask = &block(e, this.addr())
                .unwrap()
                .hot
                .borrow()
                .snapshot
                .fixed
                .members;
            (mask.render.len()
                + usize::from(mask.material)
                + mask.lights.len()
                + mask.light_enable.len()) as u64
        });
        assert_eq!(capture(&mut env, this), 0);
        let Some(Payload::Device(d)) = env
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut env.sys.objects, id)
        else {
            panic!()
        };
        let mut hot = d.hot.borrow_mut();
        let fixed = &mut *hot.fixed;
        let z_enable = 1 - fixed.render[&7];
        fixed.render.insert(7, z_enable);
        hot.touch(0);
        drop(hot);
        assert_eq!(apply(&mut env, this), 0);
        assert_eq!(apply(&mut env, this), 0);
        let work = env.ext.get::<State>().frames;
        assert_eq!(work.stateblock_applies, 2);
        assert_eq!(work.stateblock_items, render_items);
    }

    #[test]
    // spec: GFX-SHADER-4
    fn unchanged_subset_refreshes_fingerprints_without_replacing_capture_storage() {
        let mut m = crate::d3d9::tests::machine();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (pointer, _, _, _) = crate::d3d9::tests::setup(&mut env);
        let this = GuestPtr::new(pointer);
        let output = GuestPtr::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
        assert_eq!(begin(&mut env, this), 0);
        assert_eq!(fixed::set_render(&mut env, this, 22, 3), 0);
        assert_eq!(end(&mut env, this, output), 0);
        let this_block = GuestPtr::new(output.read(env.cpu).unwrap());
        assert_eq!(capture(&mut env, this_block), 0);
        let saved = env.with_service_env(|e| {
            Rc::as_ptr(&block(e, this_block.addr()).unwrap().hot.borrow().snapshot)
        });
        assert_eq!(fixed::set_render(&mut env, this, 14, 0), 0);
        assert_eq!(capture(&mut env, this_block), 0);
        env.with_service_env(|e| {
            let b = block(e, this_block.addr()).unwrap();
            assert_eq!(Rc::as_ptr(&b.hot.borrow().snapshot), saved);
            assert_eq!(
                b.hot.borrow().fingerprints,
                device(e, pointer).unwrap().hot.borrow().fingerprints()
            );
        });
        assert_eq!(fixed::set_render(&mut env, this, 14, 1), 0);
        assert_eq!(apply(&mut env, this_block), 0);
        env.with_service_env(|e| {
            assert_eq!(
                block(e, this_block.addr())
                    .unwrap()
                    .hot
                    .borrow()
                    .fingerprints,
                device(e, pointer).unwrap().hot.borrow().fingerprints()
            );
        });
        assert_eq!(fixed::set_render(&mut env, this, 22, 1), 0);
        assert_eq!(apply(&mut env, this_block), 0);
        assert_eq!(
            env.with_service_env(|e| device(e, pointer).unwrap().hot.borrow().fixed.render[&22]),
            3
        );
        assert_eq!(
            env.with_service_env(|e| device(e, pointer).unwrap().hot.borrow().fixed.render[&14]),
            1
        );
    }

    #[test]
    // spec: GFX-REC-11, GFX-SHADER-4
    fn d3d9_reuse_stateblock_members_preserve_capture_apply_and_membership() {
        let mut m = crate::d3d9::tests::machine();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (pointer, _, _, _) = crate::d3d9::tests::setup(&mut env);
        let this = GuestPtr::new(pointer);
        let output = GuestPtr::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
        assert_eq!(begin(&mut env, this), 0);
        assert_eq!(fixed::set_render(&mut env, this, 22, 3), 0);
        assert_eq!(end(&mut env, this, output), 0);
        let block_pointer = output.read(env.cpu).unwrap();
        let block_this = GuestPtr::new(block_pointer);
        assert_eq!(capture(&mut env, block_this), 0);
        for _ in 0..3 {
            assert_eq!(fixed::set_render(&mut env, this, 14, 0), 0);
            assert_eq!(apply(&mut env, block_this), 0);
            assert_eq!(
                env.with_service_env(|e| device(e, pointer).unwrap().hot.borrow().fixed.render[&14]),
                0
            );
            assert_eq!(fixed::set_render(&mut env, this, 22, 1), 0);
            assert_eq!(apply(&mut env, block_this), 0);
            assert_eq!(
                env.with_service_env(|e| device(e, pointer).unwrap().hot.borrow().fixed.render[&22]),
                3
            );
            assert_eq!(capture(&mut env, block_this), 0);
        }
        assert_eq!(fixed::set_render(&mut env, this, 22, 2), 0);
        assert_eq!(capture(&mut env, block_this), 0);
        assert_eq!(fixed::set_render(&mut env, this, 22, 1), 0);
        assert_eq!(apply(&mut env, block_this), 0);
        assert_eq!(
            env.with_service_env(|e| device(e, pointer).unwrap().hot.borrow().fixed.render[&22]),
            2
        );
    }

    fn fingerprint(d: &super::super::super::Device) -> u128 {
        let hot = d.hot.borrow();
        super::super::super::recording::hash((
            hot.fixed.fingerprint(),
            hot.shaders
                .vertex_constants
                .floats
                .map(|r| r.map(f32::to_bits)),
            hot.shaders.vertex_constants.integers,
            hot.shaders.vertex_constants.booleans,
            hot.shaders
                .pixel_constants
                .floats
                .map(|r| r.map(f32::to_bits)),
            hot.shaders.pixel_constants.integers,
            hot.shaders.pixel_constants.booleans,
        ))
    }

    #[test]
    // spec: GFX-SHADER-4
    fn partial_and_complete_members_match_full_apply_and_capture_reuses_storage() {
        let mut m = super::super::super::tests::machine();
        m.sys.objects = Objects::default();
        m.ext.get_mut::<State>().com = Com::new(&mut m.sys.objects).unwrap();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (pointer, id, _, _) = super::super::super::tests::setup(&mut env);
        let output = GuestPtr::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
        assert_eq!(create(&mut env, GuestPtr::new(pointer), 1, output), 0);
        let this = GuestPtr::new(output.read(env.cpu).unwrap());
        assert_eq!(capture(&mut env, this), 0);
        let saved = env.with_service_env(|e| {
            Rc::as_ptr(&block(e, this.addr()).unwrap().hot.borrow().snapshot)
        });
        let Some(Payload::Device(d)) = env
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut env.sys.objects, id)
        else {
            panic!()
        };
        {
            let mut hot = d.hot.borrow_mut();
            let z_enable = 1 - hot.fixed.render[&7];
            hot.fixed.render.insert(7, z_enable);
            hot.touch(0);
        }
        env.with_service_env(|e| {
            let b = block(e, this.addr()).unwrap();
            let d = device(e, pointer).unwrap();
            let dirty = b.hot.borrow().dirty(&d.hot.borrow());
            let (mask, members) = b.hot.borrow().members(dirty);
            assert!(members.render.contains(&7));
            assert_eq!(mask.dirty, 1);
        });
        assert_eq!(capture(&mut env, this), 0);
        assert_eq!(
            env.with_service_env(|e| {
                Rc::as_ptr(&block(e, this.addr()).unwrap().hot.borrow().snapshot)
            }),
            saved
        );
        let expected = env.with_service_env(|e| fingerprint(device(e, pointer).unwrap()));
        let Some(Payload::Device(d)) = env
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut env.sys.objects, id)
        else {
            panic!()
        };
        {
            let mut hot = d.hot.borrow_mut();
            let fixed = &mut *hot.fixed;
            for value in fixed.render.values_mut() {
                *value ^= 1;
            }
            for map in std::iter::once(&mut fixed.stage)
                .chain(&mut fixed.stage_slots)
                .chain(std::iter::once(&mut fixed.sampler))
                .chain(fixed.sampler_slots.iter_mut().skip(1))
            {
                for value in map.values_mut() {
                    *value ^= 1;
                }
            }
            fixed.fvf ^= 4;
            fixed.viewport.min_depth = -0.;
            fixed.scissor.x = 1;
            fixed.scissor.w -= 1;
            fixed.transforms.fill([2.; 16]);
            fixed.clip_planes.fill([3.; 4]);
            let shaders = &mut hot.shaders;
            for (constants, limit) in [
                (&mut shaders.vertex_constants, 256),
                (&mut shaders.pixel_constants, 224),
            ] {
                constants.floats[..limit].fill([f32::from_bits(0x7fc0_1234); 4]);
                constants.integers.fill([-7; 4]);
                constants.booleans.fill(-1);
            }
            hot.refresh_all();
        }
        assert_eq!(apply(&mut env, this), 0);
        assert_eq!(
            env.with_service_env(|e| fingerprint(device(e, pointer).unwrap())),
            expected
        );
        let versions = env.with_service_env(|e| device(e, pointer).unwrap().hot.borrow().versions);
        assert_eq!(apply(&mut env, this), 0);
        assert_eq!(
            env.with_service_env(|e| device(e, pointer).unwrap().hot.borrow().versions),
            versions
        );
        // Mutate after Capture, then compare the optimized path with full transfer.
        let Some(Payload::Device(d)) = env
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut env.sys.objects, id)
        else {
            panic!()
        };
        {
            let mut hot = d.hot.borrow_mut();
            hot.shaders.vertex_constants.floats[3][0] = -0.;
            hot.touch(13);
        }
        let snapshot = env
            .with_service_env(|e| Rc::clone(&block(e, this.addr()).unwrap().hot.borrow().snapshot));
        let Some(Payload::Device(d)) = env
            .ext
            .get::<State>()
            .com
            .get_identity_mut(&mut env.sys.objects, id)
        else {
            panic!()
        };
        {
            let mut hot = d.hot.borrow_mut();
            let hot = &mut *hot;
            snapshot
                .fixed
                .apply(hot.fixed.state_mut(), &snapshot.fixed.members);
            transfer(
                (&mut hot.shaders, &mut hot.buffers, &mut hot.texture),
                (&snapshot.shaders, &snapshot.buffers, snapshot.texture),
                &snapshot.mask,
            );
        }
        assert_eq!(fingerprint(d), expected);
        drop(snapshot);
        assert_eq!(apply(&mut env, this), 0);
        assert_eq!(
            env.with_service_env(|e| fingerprint(device(e, pointer).unwrap())),
            expected
        );
    }
}
