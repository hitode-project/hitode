//! Guest shader identities and bounded device constant register files.
//! Translation is performed at creation; valid but untranslated programs remain
//! queryable objects and carry a diagnostic for the draw frontend.
use super::*;
use crate::shader::Stage;
use adv_device::gpu::compile::{Compile, CompileCounters};
use std::sync::Arc;
pub(super) mod stateblocks;
#[cfg(test)]
mod tests;

const IID_VERTEX: Iid = [
    0x7e, 0x55, 0xc5, 0xef, 0x65, 0x62, 0x13, 0x46, 0x8a, 0x94, 0x43, 0x85, 0x78, 0x89, 0xeb, 0x36,
];
const IID_PIXEL: Iid = [
    0xdc, 0xdb, 0x3b, 0x6d, 0x02, 0x5b, 0x15, 0x44, 0xb8, 0x52, 0xce, 0x5e, 0x8b, 0xcc, 0xb2, 0x89,
];

#[derive(Clone)]
pub(super) struct TranslationJob(pub Compile<Arc<crate::shader::Translation>>);
impl TranslationJob {
    pub fn as_ref(&self) -> Result<&Arc<crate::shader::Translation>, &String> {
        self.0.wait().as_ref()
    }
}
type TranslationKey = (bool, Arc<[u32]>);

#[derive(Default)]
pub(super) struct TranslationCache {
    pub ieee_f32: bool,
    entries: BTreeMap<TranslationKey, (TranslationJob, usize, u64)>,
    bytes: usize,
    clock: u64,
    pub counters: CompileCounters,
    failures: Arc<std::sync::atomic::AtomicU64>,
}
impl TranslationCache {
    fn start(
        &mut self,
        shader: &crate::shader::Shader,
        directory: Option<&std::path::Path>,
    ) -> TranslationJob {
        let key = (self.ieee_f32, Arc::from(shader.bytecode()));
        if let Some((translation, _, last_used)) = self.entries.get_mut(&key) {
            self.clock += 1;
            *last_used = self.clock;
            return translation.clone();
        }
        self.bytes = 0;
        for (tokens, (entry, entry_bytes, _)) in &mut self.entries {
            *entry_bytes = translation_bytes(&tokens.1, entry);
            self.bytes += *entry_bytes;
        }
        let bytes = shader.bytecode().len() * 4 + crate::shader::MAX_TRANSLATION_BYTES;
        let parsed = shader.clone();
        let directory = directory.map(std::path::Path::to_owned);
        let failures = self.failures.clone();
        let ieee_f32 = self.ieee_f32;
        let job = TranslationJob(Compile::spawn(bytes, self.counters.clone(), move || {
            let result = match directory {
                Some(directory) => parsed.translate_cached(&directory, ieee_f32),
                None => parsed.translate(ieee_f32),
            }
            .map(Arc::new)
            .map_err(|e| e.to_string());
            if result.is_err() {
                failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            result
        }));
        const MAX_ENTRIES: usize = 1024;
        const MAX_BYTES: usize = 32 * 1024 * 1024;
        if bytes <= MAX_BYTES {
            while self.entries.len() == MAX_ENTRIES || self.bytes + bytes > MAX_BYTES {
                let oldest = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, _, ts))| *ts)
                    .map(|(k, _)| k.clone())
                    .unwrap();
                let (_, removed_bytes, _) = self.entries.remove(&oldest).unwrap();
                self.bytes -= removed_bytes;
            }
            self.clock += 1;
            self.entries.insert(key, (job.clone(), bytes, self.clock));
            self.bytes += bytes;
        }
        job
    }
    #[cfg(test)]
    fn translate(
        &mut self,
        shader: &crate::shader::Shader,
        directory: Option<&std::path::Path>,
    ) -> Result<Arc<crate::shader::Translation>, String> {
        let job = self.start(shader, directory);
        job.0.wait().clone()
    }
    pub fn failures(&self) -> u64 {
        self.failures.load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn translation_bytes(tokens: &[u32], job: &TranslationJob) -> usize {
    tokens.len() * 4
        + job.0.ready().and_then(|r| r.as_ref().ok()).map_or(
            crate::shader::MAX_TRANSLATION_BYTES,
            |t| {
                t.source.len()
                    + t.samplers.len() * std::mem::size_of::<crate::shader::SamplerBinding>()
            },
        )
}

pub(super) struct Shader {
    pub pointer: u32,
    pub device: Id,
    pub parsed: Arc<crate::shader::Shader>,
    pub translation: TranslationJob,
    pub sampling_coordinates:
        [std::sync::OnceLock<super::recording::damage::sampling::CachedCoordinates>; 2],
}
#[derive(Clone)]
pub(super) struct Registers {
    pub floats: [[f32; 4]; 256],
    pub integers: [[i32; 4]; 16],
    pub booleans: [i32; 16],
}
impl Default for Registers {
    fn default() -> Self {
        Self {
            floats: [[0.; 4]; 256],
            integers: [[0; 4]; 16],
            booleans: [0; 16],
        }
    }
}
type SnapshotCache = std::rc::Rc<
    std::cell::RefCell<
        rustc_hash::FxHashMap<
            (adv_device::constants::ConstantUsage, u128),
            adv_device::gpu::ConstantSnapshot,
        >,
    >,
>;

#[inline(always)]
fn register_hash(n: usize, [x, y, z, w]: [u32; 4]) -> u128 {
    #[inline(always)]
    fn mix(mut v: u64) -> u64 {
        v = (v ^ (v >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        v = (v ^ (v >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        v ^ (v >> 31)
    }
    let idx = (n as u64).wrapping_add(1);
    let p0 = u64::from(x) | (u64::from(y) << 32);
    let p1 = u64::from(z) | (u64::from(w) << 32);
    let lo = mix(p0 ^ idx.wrapping_mul(0x9e37_79b9_7f4a_7c15))
        ^ mix(p1 ^ idx.wrapping_mul(0x517c_c1b7_2722_0a95)).rotate_left(23);
    let hi = mix(p1 ^ idx.wrapping_mul(0x94d0_49bb_1331_11eb))
        ^ mix(p0 ^ idx.wrapping_mul(0xbf58_476d_1ce4_e5b9)).rotate_left(41);
    u128::from(lo) | (u128::from(hi) << 64)
}

#[derive(Default)]
pub(super) struct Constants {
    fingerprint: std::cell::Cell<Option<u128>>,
    registers: Arc<Registers>,
    captured: std::cell::RefCell<Option<Captured>>,
    snapshots: SnapshotCache,
}
#[derive(Clone)]
struct Captured {
    usage: adv_device::constants::ConstantUsage,
    extra: Vec<(usize, [u32; 4])>,
    /// Built when a draw is prepared; a reused draw needs only the key.
    snapshot: Option<adv_device::gpu::ConstantSnapshot>,
    key: u128,
}
impl Clone for Constants {
    fn clone(&self) -> Self {
        Self {
            registers: self.registers.clone(),
            fingerprint: self.fingerprint.clone(),
            captured: std::cell::RefCell::new(self.captured.borrow().clone()),
            snapshots: std::rc::Rc::clone(&self.snapshots),
        }
    }
    fn clone_from(&mut self, source: &Self) {
        self.registers.clone_from(&source.registers);
        self.fingerprint.set(source.fingerprint.get());
        *self.captured.get_mut() = source.captured.borrow().clone();
    }
}
impl std::ops::Deref for Constants {
    type Target = Registers;
    fn deref(&self) -> &Registers {
        &self.registers
    }
}
impl std::ops::DerefMut for Constants {
    fn deref_mut(&mut self) -> &mut Registers {
        self.fingerprint.set(None);
        *self.captured.get_mut() = None;
        Arc::make_mut(&mut self.registers)
    }
}
impl Constants {
    fn invalidate_register(&mut self, register: usize) {
        self.fingerprint.set(None);
        let captured = self.captured.get_mut();
        if captured
            .as_ref()
            .is_some_and(|c| c.usage.registers[register / 64] & (1 << (register % 64)) != 0)
        {
            *captured = None;
        }
    }
    fn read(&self, extra: &[(usize, [u32; 4])], n: usize) -> [u32; 4] {
        match n {
            0..256 => self.floats[n].map(f32::to_bits),
            256..272 => self.integers[n - 256].map(|v| v as u32),
            272..288 => [self.booleans[n - 272] as u32, 0, 0, 0],
            _ => extra
                .iter()
                .find(|(index, _)| *index == n)
                .map_or([0; 4], |(_, v)| *v),
        }
    }
    fn matches_snapshot(
        &self,
        usage: adv_device::constants::ConstantUsage,
        extra: &[(usize, [u32; 4])],
        snap: &adv_device::gpu::ConstantSnapshot,
    ) -> bool {
        for ((_, packed), range) in snap.ranges(usage).zip(usage.ranges()) {
            let start = range.start / 16;
            let end = range.end / 16;
            let float_end = end.min(256);
            let mut offset = 0usize;
            if start < float_end {
                let float_bytes: &[u8] = bytemuck::cast_slice(&self.floats[start..float_end]);
                if packed[..float_bytes.len()] != *float_bytes {
                    return false;
                }
                offset = float_bytes.len();
            }
            for n in start.max(256)..end {
                let word = self.read(extra, n);
                if packed[offset..offset + 16] != *bytemuck::bytes_of(&word) {
                    return false;
                }
                offset += 16;
            }
        }
        true
    }
    fn capture(
        &self,
        usage: adv_device::constants::ConstantUsage,
        extra: &[(usize, [u32; 4])],
        snapshot: bool,
    ) -> std::cell::RefMut<'_, Option<Captured>> {
        use std::hash::{Hash, Hasher};
        let mut captured = self.captured.borrow_mut();
        if !captured
            .as_ref()
            .is_some_and(|c| c.usage == usage && c.extra == extra)
        {
            // The bytes a snapshot's ranges hash, read in place.
            let mut h = xxhash_rust::xxh3::Xxh3::new();
            for range in usage.ranges() {
                range.start.hash(&mut h);
                h.write_usize(range.len());
                let start = range.start / 16;
                let end = range.end / 16;
                let float_end = end.min(256);
                if start < float_end {
                    h.write(bytemuck::cast_slice(&self.floats[start..float_end]));
                }
                for n in start.max(256)..end {
                    h.write(bytemuck::bytes_of(&self.read(extra, n)));
                }
            }
            *captured = Some(Captured {
                usage,
                extra: extra.to_vec(),
                snapshot: None,
                key: h.digest128(),
            });
        }
        let c = captured.as_mut().unwrap();
        if snapshot && c.snapshot.is_none() {
            let taken = if usage == adv_device::constants::ConstantUsage::default() {
                adv_device::gpu::ConstantSnapshot::default()
            } else if let Some(cached) = self
                .snapshots
                .borrow()
                .get(&(usage, c.key))
                .filter(|snap| self.matches_snapshot(usage, extra, snap))
                .cloned()
            {
                cached
            } else {
                let fresh =
                    adv_device::gpu::ConstantSnapshot::capture(usage, |n| self.read(extra, n));
                let mut map = self.snapshots.borrow_mut();
                if map.len() >= 256 {
                    map.clear();
                }
                map.insert((usage, c.key), fresh.clone());
                fresh
            };
            #[cfg(any(test, feature = "d3d9-counters"))]
            {
                let mut h = xxhash_rust::xxh3::Xxh3::new();
                for range in taken.ranges(usage) {
                    range.hash(&mut h);
                }
                debug_assert_eq!(h.digest128(), c.key);
            }
            c.snapshot = Some(taken);
        }
        captured
    }
    pub(super) fn snapshot(
        &self,
        usage: adv_device::constants::ConstantUsage,
        extra: &[(usize, [u32; 4])],
    ) -> (adv_device::gpu::ConstantSnapshot, u128) {
        let captured = self.capture(usage, extra, true);
        let c = captured.as_ref().unwrap();
        (c.snapshot.clone().unwrap(), c.key)
    }
    fn register_bits(&self, n: usize) -> [u32; 4] {
        match n {
            0..256 => self.floats[n].map(f32::to_bits),
            256..272 => self.integers[n - 256].map(|v| v as u32),
            _ => [self.booleans[n - 272] as u32, 0, 0, 0],
        }
    }
    fn recompute(&self) -> u128 {
        (0..288).fold(0, |key, n| key ^ register_hash(n, self.register_bits(n)))
    }
    pub(super) fn fingerprint(&self) -> u128 {
        let key = self.fingerprint.get().unwrap_or_else(|| {
            let key = self.recompute();
            self.fingerprint.set(Some(key));
            key
        });
        #[cfg(any(test, feature = "d3d9-counters"))]
        debug_assert_eq!(key, self.recompute());
        key
    }
    fn write_register(&mut self, n: usize, value: [u32; 4]) -> bool {
        let old = self.register_bits(n);
        if old == value {
            return false;
        }
        let key = self
            .fingerprint
            .get()
            .map(|fp| fp ^ register_hash(n, old) ^ register_hash(n, value));
        self.invalidate_register(n);
        let r = Arc::make_mut(&mut self.registers);
        match n {
            0..256 => r.floats[n] = value.map(f32::from_bits),
            256..272 => r.integers[n - 256] = value.map(|v| v as i32),
            _ => r.booleans[n - 272] = value[0] as i32,
        }
        self.fingerprint.set(key);
        true
    }
    pub(super) fn key(
        &self,
        usage: adv_device::constants::ConstantUsage,
        extra: &[(usize, [u32; 4])],
    ) -> u128 {
        self.capture(usage, extra, false).as_ref().unwrap().key
    }
}

/// Legacy pixel shaders read selected bump registers through their constant
/// block. Draw reuse and the GPU snapshot must see exactly the same words.
pub(super) fn bump_constants(
    fixed: &fixed::Fixed,
    usage: adv_device::constants::ConstantUsage,
) -> smallvec::SmallVec<[(usize, [u32; 4]); 2]> {
    let mut extra = smallvec::SmallVec::new();
    let mask = usage.registers[4] >> 32;
    if mask != 0 {
        for (n, stage) in fixed.stage_slots.iter().enumerate() {
            if mask & (1 << n) != 0 {
                extra.push((288 + n, [7, 8, 9, 10].map(|k| stage[&k])));
            }
            if mask & (1 << (8 + n)) != 0 {
                extra.push((296 + n, [stage[&22], stage[&23], 0, 0]));
            }
        }
    }
    extra
}

#[derive(Clone, Default)]
pub(super) struct Bindings {
    pub vertex: Option<Id>,
    pub pixel: Option<Id>,
    pub vertex_constants: Constants,
    pub pixel_constants: Constants,
    /// Extra pixel/vertex sampler texture slots. Slot zero is represented by
    /// Device::texture so existing fixed-function bindings share one reference.
    pub textures: [Option<Id>; 20],
}
impl Bindings {
    pub(super) fn binding(&self, stage: Stage) -> Option<Id> {
        match stage {
            Stage::Vertex => self.vertex,
            Stage::Pixel => self.pixel,
        }
    }
    pub(super) fn constants(&self, stage: Stage) -> &Constants {
        match stage {
            Stage::Vertex => &self.vertex_constants,
            Stage::Pixel => &self.pixel_constants,
        }
    }
    pub(super) fn constants_mut(&mut self, stage: Stage) -> &mut Constants {
        match stage {
            Stage::Vertex => &mut self.vertex_constants,
            Stage::Pixel => &mut self.pixel_constants,
        }
    }
}
pub(super) fn register(registry: &mut Registry) {
    for api in [
        vertex_query_ABI,
        vertex_add_ref_ABI,
        vertex_release_ABI,
        pixel_query_ABI,
        pixel_add_ref_ABI,
        pixel_release_ABI,
        vertex_device_ABI,
        pixel_device_ABI,
        vertex_function_ABI,
        pixel_function_ABI,
        create_vertex_ABI,
        create_pixel_ABI,
        super::unchanged::unless_unchanged!(set_vertex_ABI, super::unchanged::binding),
        get_vertex_ABI,
        super::unchanged::unless_unchanged!(set_pixel_ABI, super::unchanged::binding),
        get_pixel_ABI,
        set_vertex_f_ABI,
        get_vertex_f_ABI,
        set_vertex_i_ABI,
        get_vertex_i_ABI,
        set_vertex_b_ABI,
        get_vertex_b_ABI,
        set_pixel_f_ABI,
        get_pixel_f_ABI,
        set_pixel_i_ABI,
        get_pixel_i_ABI,
        set_pixel_b_ABI,
        get_pixel_b_ABI,
    ] {
        registry.register(api);
    }
    stateblocks::register(registry);
}
unknown!(
    vertex_query,
    vertex_add_ref,
    vertex_release,
    "IDirect3DVertexShader9::QueryInterface",
    "IDirect3DVertexShader9::AddRef",
    "IDirect3DVertexShader9::Release"
);
unknown!(
    pixel_query,
    pixel_add_ref,
    pixel_release,
    "IDirect3DPixelShader9::QueryInterface",
    "IDirect3DPixelShader9::AddRef",
    "IDirect3DPixelShader9::Release"
);
pub(super) fn bound<'a>(env: &'a ServiceEnv<'_>, id: Id) -> Option<&'a Shader> {
    match com(env).get_identity(&env.services.objects, id)? {
        Payload::Shader(s) => Some(s),
        _ => None,
    }
}
pub(super) fn shader<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<&'a Shader> {
    bound(
        env,
        com(env).identity::<Payload>(&env.services.objects, pointer.into())?,
    )
}
pub(super) fn parent_on_last_public_release(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let s = shader(env, pointer)?;
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == 1).then_some(s.device)
}
pub(super) fn parent_on_first_public_retain(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let s = shader(env, pointer)?;
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == 0).then_some(s.device)
}
fn device_id(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    device(env, pointer)?;
    com(env).identity::<Payload>(&env.services.objects, pointer.into())
}
fn read_tokens(env: &Env<'_>, input: GuestPtr<u32>) -> Result<Vec<u32>, u32> {
    // The frontend owns instruction framing so END-valued immediate/comment
    // words are never mistaken for the end of a shader.
    crate::shader::read_bytecode(|offset| input.offset(offset as u32)?.read(env.cpu))
        .map_err(|_| INVALID)
}
pub(super) fn create_shader_tokens(
    env: &mut ServiceEnv<'_>,
    this: u32,
    tokens: &[u32],
    stage: Stage,
) -> Result<u32, u32> {
    let Some(device) = device_id(env, this) else {
        return Err(INVALID);
    };
    let parsed = match crate::shader::Shader::parse(tokens) {
        Ok(s) if s.stage == stage => s,
        Ok(_) => {
            env.ext.get_mut::<State>().shader_stats.malformed += 1;
            return Err(INVALID);
        }
        Err(error) => {
            env.ext.get_mut::<State>().shader_stats.malformed += 1;
            log::warn!("D3D9 rejected {:?} shader bytecode: {error}", stage);
            return Err(INVALID);
        }
    };
    let state = env.ext.get_mut::<State>();
    let translation = state
        .shader_translations
        .start(&parsed, state.shader_cache.as_deref());
    let model = match (parsed.version.major, parsed.version.minor) {
        (1, minor) => minor as usize - 1,
        (2, minor) => 4 + minor as usize,
        (3, 0) => 6,
        _ => return Err(INVALID),
    };
    log::debug!(
        "D3D9 created {:?} shader {}.{} ({} tokens)",
        stage,
        parsed.version.major,
        parsed.version.minor,
        parsed.bytecode().len()
    );
    if com(env)
        .add_ref_identity(&mut env.services.objects, device)
        .is_none()
    {
        return Err(OUT_OF_MEMORY);
    }
    let (interface, iid) = match stage {
        Stage::Vertex => ("IDirect3DVertexShader9", IID_VERTEX),
        Stage::Pixel => ("IDirect3DPixelShader9", IID_PIXEL),
    };
    let Some((pointer, id)) = object(
        env,
        interface,
        iid,
        Payload::Shader(Shader {
            pointer: 0,
            device,
            parsed: Arc::new(parsed),
            translation,
            sampling_coordinates: Default::default(),
        }),
    ) else {
        let _ = com(env).release_identity(&mut env.services.objects, device);
        return Err(OUT_OF_MEMORY);
    };
    if let Some(Payload::Shader(s)) = com(env).get_identity_mut(&mut env.services.objects, id) {
        s.pointer = pointer;
    }
    direct::register_binding(env, device, id, pointer, direct::BindingKind::Shader(stage));
    let stats = &mut env.ext.get_mut::<State>().shader_stats;
    match stage {
        Stage::Vertex => stats.vertex[model] += 1,
        Stage::Pixel => stats.pixel[model] += 1,
    };
    super::programmable::warm(env, this, Some((stage, id)));
    Ok(pointer)
}
fn create_shader(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    input: GuestPtr<u32>,
    output: GuestPtr<u32>,
    stage: Stage,
) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    if env.with_service_env(|env| device_id(env, this.addr()).is_none()) {
        return INVALID;
    }
    let tokens = match read_tokens(env, input) {
        Ok(v) => v,
        Err(e) => {
            env.ext.get_mut::<State>().shader_stats.malformed += 1;
            return e;
        }
    };
    let pointer =
        match env.with_service_env(|env| create_shader_tokens(env, this.addr(), &tokens, stage)) {
            Ok(pointer) => pointer,
            Err(code) => return code,
        };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
#[win32(d3d9,name="IDirect3DDevice9::CreateVertexShader",level=implement)]
pub(super) fn create_vertex(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    input: GuestPtr<u32>,
    output: GuestPtr<u32>,
) -> u32 {
    create_shader(env, this, input, output, Stage::Vertex)
}
#[win32(d3d9,name="IDirect3DDevice9::CreatePixelShader",level=implement)]
pub(super) fn create_pixel(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    input: GuestPtr<u32>,
    output: GuestPtr<u32>,
) -> u32 {
    create_shader(env, this, input, output, Stage::Pixel)
}
pub(super) fn get_device_op(env: &mut ServiceEnv<'_>, this: u32, stage: Stage) -> Result<u32, u32> {
    let Some(s) = shader(env, this).filter(|s| s.parsed.stage == stage) else {
        return Err(INVALID);
    };
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, s.device) else {
        return Err(INVALID);
    };
    let pointer = d.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
fn get_device(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>, stage: Stage) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| get_device_op(env, this.addr(), stage)) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
#[win32(d3d9,name="IDirect3DVertexShader9::GetDevice",level=implement)]
fn vertex_device(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    get_device(env, this, output, Stage::Vertex)
}
#[win32(d3d9,name="IDirect3DPixelShader9::GetDevice",level=implement)]
fn pixel_device(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    get_device(env, this, output, Stage::Pixel)
}
fn function(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<u8>,
    size: GuestPtr<u32>,
    stage: Stage,
) -> u32 {
    let Some((required, bytes)) = env.with_service_env(|env| {
        let s = shader(env, this.addr()).filter(|s| s.parsed.stage == stage)?;
        let required = s.parsed.bytecode().len() as u32 * 4;
        let bytes: Vec<u8> = if output.is_null() {
            Vec::new()
        } else {
            s.parsed
                .bytecode()
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect()
        };
        Some((required, bytes))
    }) else {
        return INVALID;
    };
    if adv_abi::guest::check_range(env.cpu, size.addr(), 4, Prot::WRITE).is_err() {
        return INVALID;
    }
    if output.is_null() {
        return size.write(env.cpu, required).map_or(INVALID, |()| 0);
    }
    // Native D3D9 writes the complete function and updates pSizeOfData even
    // when its incoming value is smaller. Validate the actual guest span.
    if adv_abi::guest::check_range(env.cpu, output.addr(), required, Prot::WRITE).is_err() {
        return INVALID;
    }
    if env.cpu.write(output.addr(), &bytes).is_err() {
        return INVALID;
    }
    size.write(env.cpu, required).map_or(INVALID, |()| 0)
}
#[win32(d3d9,name="IDirect3DVertexShader9::GetFunction",level=implement)]
fn vertex_function(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<u8>,
    size: GuestPtr<u32>,
) -> u32 {
    function(env, this, output, size, Stage::Vertex)
}
#[win32(d3d9,name="IDirect3DPixelShader9::GetFunction",level=implement)]
fn pixel_function(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<u8>,
    size: GuestPtr<u32>,
) -> u32 {
    function(env, this, output, size, Stage::Pixel)
}
pub(super) fn set_shader_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    pointer: u32,
    stage: Stage,
) -> u32 {
    let Some(id) = device_id(env, this) else {
        return INVALID;
    };
    let new = if pointer == 0 {
        None
    } else {
        let Some(new) = com(env).identity::<Payload>(&env.services.objects, pointer.into()) else {
            return INVALID;
        };
        Some(new)
    };
    let d = device(env, this).unwrap();
    let old = d.hot.borrow().shaders.binding(stage);
    if d.recording.is_none() && old == new {
        return 0;
    }
    let new_ptr = match new {
        Some(new) => {
            let Some(shader) =
                bound(env, new).filter(|s| s.device == id && s.parsed.stage == stage)
            else {
                return INVALID;
            };
            shader.pointer
        }
        None => 0,
    };
    if let Some(code) = stateblocks::record_shader(env, id, stage, new) {
        return code;
    }
    if new != old
        && new.is_some_and(|new| !com(env).retain_internal(&mut env.services.objects, new))
    {
        return OUT_OF_MEMORY;
    }
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, id) else {
        return INVALID;
    };
    d.hot.borrow_mut().bind_shader(stage, new, new_ptr);
    if new != old {
        release_binding(env, old);
    }
    0
}
fn set_shader(env: &mut Env<'_>, this: GuestPtr<()>, pointer: GuestPtr<()>, stage: Stage) -> u32 {
    env.with_service_env(|env| set_shader_op(env, this.addr(), pointer.addr(), stage))
}
pub(super) fn get_shader_op(env: &mut ServiceEnv<'_>, this: u32, stage: Stage) -> Result<u32, u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    let Some(id) = d.hot.borrow().shaders.binding(stage) else {
        return Ok(0);
    };
    let Some(s) = bound(env, id) else {
        return Err(INVALID);
    };
    let pointer = s.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
fn get_shader(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>, stage: Stage) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| get_shader_op(env, this.addr(), stage)) {
        Ok(0) => return 0,
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
#[win32(d3d9,name="IDirect3DDevice9::SetVertexShader",level=state)]
pub(super) fn set_vertex(env: &mut Env<'_>, this: GuestPtr<()>, pointer: GuestPtr<()>) -> u32 {
    set_shader(env, this, pointer, Stage::Vertex)
}
#[win32(d3d9,name="IDirect3DDevice9::GetVertexShader",level=implement)]
pub(super) fn get_vertex(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    get_shader(env, this, output, Stage::Vertex)
}
#[win32(d3d9,name="IDirect3DDevice9::SetPixelShader",level=state)]
pub(super) fn set_pixel(env: &mut Env<'_>, this: GuestPtr<()>, pointer: GuestPtr<()>) -> u32 {
    set_shader(env, this, pointer, Stage::Pixel)
}
#[win32(d3d9,name="IDirect3DDevice9::GetPixelShader",level=implement)]
pub(super) fn get_pixel(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    get_shader(env, this, output, Stage::Pixel)
}
pub(super) fn release_binding(env: &mut ServiceEnv<'_>, id: Option<Id>) {
    if let Some(id) = id
        && let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id)
    {
        destroy(env, dead);
    }
}
pub(super) fn release_bindings(env: &mut ServiceEnv<'_>, bindings: Bindings) {
    release_binding(env, bindings.vertex);
    release_binding(env, bindings.pixel);
    for id in bindings.textures {
        release_binding(env, id);
    }
}
pub(super) fn reset_bindings(env: &mut ServiceEnv<'_>, id: Id) {
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, id) else {
        return;
    };
    let (old, recording) = {
        let mut hot = d.hot.borrow_mut();
        let old = std::mem::take(&mut hot.shaders);
        hot.vertex_shader_ptr = 0;
        hot.pixel_shader_ptr = 0;
        hot.texture_ptrs = [0; 20];
        hot.texture_clean = 0;
        hot.recording = false;
        hot.refresh_all();
        (old, d.recording.take())
    };
    release_bindings(env, old);
    if let Some(recording) = recording {
        stateblocks::release_snapshot(env, recording);
    }
}
#[derive(Clone, Copy)]
pub(super) enum ConstantKind {
    Float,
    Integer,
    Boolean,
}
pub(super) fn constant_width(kind: ConstantKind) -> u32 {
    match kind {
        ConstantKind::Boolean => 4,
        _ => 16,
    }
}
pub(super) fn constant_limit(stage: Stage, kind: ConstantKind) -> u32 {
    match kind {
        ConstantKind::Float => match stage {
            Stage::Vertex => 256,
            Stage::Pixel => 224,
        },
        _ => 16,
    }
}
pub(super) fn constant_range(start: u32, count: u32, limit: u32) -> Option<std::ops::Range<usize>> {
    let end = start.checked_add(count)?;
    (start <= limit && end <= limit).then_some(start as usize..end as usize)
}
pub(super) fn apply_constants(
    constants: &mut Constants,
    range: std::ops::Range<usize>,
    data: &[u8],
    kind: ConstantKind,
) -> bool {
    let width = constant_width(kind) as usize;
    let mut changed = false;
    for (register, bytes) in range.zip(data.chunks_exact(width)) {
        match kind {
            ConstantKind::Float => {
                let value = std::array::from_fn(|i| {
                    u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
                });
                changed |= constants.write_register(register, value);
            }
            ConstantKind::Integer => {
                let value = std::array::from_fn(|i| {
                    i32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
                });
                changed |= constants.write_register(register + 256, value.map(|v| v as u32));
            }
            ConstantKind::Boolean => {
                let value = i32::from_le_bytes(bytes.try_into().unwrap());
                changed |= constants.write_register(register + 272, [value as u32, 0, 0, 0]);
            }
        }
    }
    changed
}
pub(super) fn read_constants(
    constants: &Constants,
    range: std::ops::Range<usize>,
    output: &mut [u8],
    kind: ConstantKind,
) {
    let width = constant_width(kind) as usize;
    for (register, slot) in range.zip(output.chunks_exact_mut(width)) {
        match kind {
            ConstantKind::Float => {
                for (i, &value) in constants.floats[register].iter().enumerate() {
                    slot[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
            ConstantKind::Integer => {
                for (i, &value) in constants.integers[register].iter().enumerate() {
                    slot[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
            ConstantKind::Boolean => {
                slot.copy_from_slice(&constants.booleans[register].to_le_bytes());
            }
        }
    }
}
fn constants_set(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    start: u32,
    input: GuestPtr<u8>,
    count: u32,
    stage: Stage,
    kind: ConstantKind,
) -> u32 {
    env.with_service_env(|env| {
        constants_set_op(
            env,
            this.addr(),
            start,
            u64::from(input.addr()),
            count,
            stage,
            kind,
        )
    })
}
pub(super) fn constants_set_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    start: u32,
    input: u64,
    count: u32,
    stage: Stage,
    kind: ConstantKind,
) -> u32 {
    let Some(id) = device_id(env, this) else {
        return INVALID;
    };
    let Some(range) = constant_range(start, count, constant_limit(stage, kind)) else {
        return INVALID;
    };
    let bytes = count * constant_width(kind);
    if env.vm.mem().check_read(input, u64::from(bytes)).is_err() {
        return INVALID;
    }
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, id) else {
        return INVALID;
    };
    let mut storage;
    let data: &[u8] = if bytes == 0 {
        &[]
    } else if let Some(shared) = env.vm.mem().shared_bytes(input, bytes as usize) {
        shared
    } else {
        storage = [0u8; 4096];
        let data = &mut storage[..bytes as usize];
        if env.vm.mem().read(input, data).is_err() {
            return INVALID;
        }
        data
    };
    change_constants(d, range, data, stage, kind);
    0
}
/// Store the `data` of a [`constant_range`] in the device or its recording.
pub(super) fn change_constants(
    d: &mut Device,
    range: std::ops::Range<usize>,
    data: &[u8],
    stage: Stage,
    kind: ConstantKind,
) {
    if let Some(recording) = d.recording.as_mut() {
        recording.mark_constants(stage, kind, range.clone());
        apply_constants(recording.shaders.constants_mut(stage), range, data, kind);
    } else {
        let mut hot = d.hot.borrow_mut();
        let changed = apply_constants(hot.shaders.constants_mut(stage), range, data, kind);
        if changed {
            hot.touch(13 + usize::from(stage == Stage::Pixel));
        }
    }
}
fn constants_get(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    start: u32,
    output: GuestPtr<u8>,
    count: u32,
    stage: Stage,
    kind: ConstantKind,
) -> u32 {
    env.with_service_env(|env| {
        constants_get_op(
            env,
            this.addr(),
            start,
            u64::from(output.addr()),
            count,
            stage,
            kind,
        )
    })
}
pub(super) fn constants_get_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    start: u32,
    output: u64,
    count: u32,
    stage: Stage,
    kind: ConstantKind,
) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    let Some(range) = constant_range(start, count, constant_limit(stage, kind)) else {
        return INVALID;
    };
    let bytes = range.len() * constant_width(kind) as usize;
    let mut storage = [0u8; 4096];
    read_constants(
        d.hot.borrow().shaders.constants(stage),
        range,
        &mut storage[..bytes],
        kind,
    );
    if env.vm.mem().check_write(output, bytes as u64).is_err() {
        return INVALID;
    }
    if bytes == 0 {
        return 0;
    }
    env.vm
        .mem_mut()
        .write(output, &storage[..bytes])
        .map_or(INVALID, |()| 0)
}
macro_rules! constant_api {
    ($set:ident,$get:ident,$set_name:tt,$get_name:tt,$stage:ident,$kind:ident,$ty:ty) => {
        #[win32(d3d9,name=$set_name,level=state)]
        pub(super) fn $set(
            env: &mut Env<'_>,
            this: GuestPtr<()>,
            start: u32,
            input: GuestPtr<$ty>,
            count: u32,
        ) -> u32 {
            constants_set(
                env,
                this,
                start,
                input.cast(),
                count,
                Stage::$stage,
                ConstantKind::$kind,
            )
        }
        #[win32(d3d9,name=$get_name,level=implement)]
        pub(super) fn $get(
            env: &mut Env<'_>,
            this: GuestPtr<()>,
            start: u32,
            output: GuestPtr<$ty>,
            count: u32,
        ) -> u32 {
            constants_get(
                env,
                this,
                start,
                output.cast(),
                count,
                Stage::$stage,
                ConstantKind::$kind,
            )
        }
    };
}
constant_api!(
    set_vertex_f,
    get_vertex_f,
    "IDirect3DDevice9::SetVertexShaderConstantF",
    "IDirect3DDevice9::GetVertexShaderConstantF",
    Vertex,
    Float,
    f32
);
constant_api!(
    set_vertex_i,
    get_vertex_i,
    "IDirect3DDevice9::SetVertexShaderConstantI",
    "IDirect3DDevice9::GetVertexShaderConstantI",
    Vertex,
    Integer,
    i32
);
constant_api!(
    set_vertex_b,
    get_vertex_b,
    "IDirect3DDevice9::SetVertexShaderConstantB",
    "IDirect3DDevice9::GetVertexShaderConstantB",
    Vertex,
    Boolean,
    i32
);
constant_api!(
    set_pixel_f,
    get_pixel_f,
    "IDirect3DDevice9::SetPixelShaderConstantF",
    "IDirect3DDevice9::GetPixelShaderConstantF",
    Pixel,
    Float,
    f32
);
constant_api!(
    set_pixel_i,
    get_pixel_i,
    "IDirect3DDevice9::SetPixelShaderConstantI",
    "IDirect3DDevice9::GetPixelShaderConstantI",
    Pixel,
    Integer,
    i32
);
constant_api!(
    set_pixel_b,
    get_pixel_b,
    "IDirect3DDevice9::SetPixelShaderConstantB",
    "IDirect3DDevice9::GetPixelShaderConstantB",
    Pixel,
    Boolean,
    i32
);
