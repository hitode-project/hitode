//! Package C1: pipelines for fixed-function draws, programmable draws and
//! blits, their pipeline keys, and the disk cache
//! (GFX-CACHE-7, GFX-CACHE-8, GFX-CACHE-10) over `Device::pipeline_identity`.
//! Draws and creation-time predictions share recipe jobs across execution and
//! compile threads.

use super::super::{DrawState, Error, ProgrammableDraw};
use super::Gpu;
use std::path::Path;

/// Slots use adv-gpu's numbering per resource kind. WGSL groups identify the
/// kind; record.rs and the owner use these same slot numbers directly.
pub(crate) mod slot {
    /// Fixed-function transform and lighting state, or vertex shader
    /// constants.
    pub const VERTEX_UNIFORMS: u32 = 0;
    /// Texture-stage state and fog, or pixel shader constants.
    pub const FRAGMENT_UNIFORMS: u32 = 1;
    /// D3D9 vertex streams `0..16`, one storage buffer each; shaders pull
    /// their attributes (adv-gpu has no vertex input state). Fixed-function
    /// draws use stream 0 only, as packed [`super::super::super::Vertex`]es.
    pub const STREAMS: u32 = 0;
    /// Sampled images: pixel samplers `s0..s15`, then vertex samplers
    /// `D3DVERTEXTEXTURESAMPLER0..3` at slots `16..20`; fixed stage `n` uses `n`.
    pub const TEXTURES: u32 = 0;
    /// Samplers, in the same order as [`TEXTURES`].
    pub const SAMPLERS: u32 = 0;
}

use super::super::{self as gpu, Attribute, AttributeFormat, Program};
use super::resources::gpu_error;
use adv_gpu::pipeline as p;
use adv_gpu::shader::{ShaderDesc, Source, Stage};
use adv_gpu::{Device, Format, RenderPipeline};
use gpu::compile::{self, Compile, CompileCounters};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_PIPELINES: usize = 2048;
const MAX_ARCHIVE_RECIPES: usize = 512;
const ARCHIVE_LIMIT: usize = 8 << 20;
const ARCHIVE_SAVE_DEBOUNCE: Duration = Duration::from_secs(1);
const MAGIC: &[u8; 8] = b"ADVNAT01";

/// Vertex constants at slot 0 are followed immediately by the 640-byte
/// ProgrammableDraw::parameters block. Slot 1 contains pixel constants.
/// Fixed draws use the 32-byte fixed.wgsl Parameters block at slot 1;
/// Sampling adapters are specialized from the bound images in the pipeline key.
const FIXED: &str = include_str!("../fixed.wgsl");

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
struct Raster {
    topology: gpu::Topology,
    cull: gpu::Cull,
    #[serde(default)]
    opaque_colors: u8,
    color_blend: Option<gpu::Blend>,
    alpha_blend: Option<gpu::Blend>,
    depth: Option<gpu::Compare>,
    depth_write: bool,
    stencil: Option<gpu::Stencil>,
    color_write: u8,
}
impl Raster {
    fn new(s: &DrawState, alpha: impl Iterator<Item = gpu::AlphaMode>) -> Self {
        let opaque_colors = alpha.enumerate().fold(0, |mask, (slot, mode)| {
            mask | (u8::from(mode == gpu::AlphaMode::Opaque) << slot)
        });
        Self {
            topology: s.topology,
            cull: s.cull,
            opaque_colors,
            color_blend: s.blend,
            alpha_blend: s.alpha_blend,
            depth: s.depth,
            depth_write: s.depth_write,
            stencil: s.stencil.map(|mut stencil| {
                stencil.read_mask &= 255;
                stencil.write_mask &= 255;
                stencil
            }),
            color_write: s.color_write,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
enum Kind {
    Fixed(u8),
    Program {
        source: Arc<str>,
        textures: Vec<bool>,
        modes: Vec<u8>,
        streams: Vec<(u32, Vec<Attribute>, bool)>,
    },
    Blit(gpu::Filter, u8),
}
fn default_color_outputs() -> u8 {
    1
}
#[derive(Clone, Serialize, Deserialize)]
struct Recipe {
    kind: Kind,
    raster: Raster,
    colors: Vec<u32>,
    #[serde(default = "default_color_outputs")]
    color_outputs: u8,
    depth: Option<u32>,
}
// Stable archive codes; these are not backend enum discriminants.
const FORMATS: &[Format] = &[
    Format::Bgra8Unorm,
    Format::Rgba8Unorm,
    Format::Depth16Unorm,
    Format::Depth32Float,
    Format::Depth24UnormStencil8,
    Format::Depth32FloatStencil8,
    Format::B5g6r5Unorm,
    Format::Bgr5a1Unorm,
    Format::Bgra4Unorm,
    Format::Abgr4Unorm,
];
fn format_code(format: Format) -> u32 {
    FORMATS
        .iter()
        .position(|f| *f == format)
        .expect("executor attachment format") as u32
}
fn digest(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(Sha256::digest(bytes)[..8].try_into().unwrap())
}
#[derive(Clone, PartialEq, Eq, Hash)]
enum DrawKind {
    Fixed(u8),
    Program(u64),
    Blit(gpu::Filter, u8),
}
#[derive(Clone, PartialEq, Eq, Hash)]
struct StreamKey {
    stride: u32,
    attributes: arrayvec::ArrayVec<Attribute, 16>,
    instance: bool,
}
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    kind: DrawKind,
    raster: Raster,
    colors: arrayvec::ArrayVec<Format, 8>,
    color_outputs: u8,
    depth: Option<Format>,
    streams: arrayvec::ArrayVec<StreamKey, 16>,
    textures: arrayvec::ArrayVec<(bool, u8), 20>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ModernKey {
    state: [u64; 4],
    topology: p::Topology,
    vertex: u64,
    fragment: Option<u64>,
    colors: arrayvec::ArrayVec<Format, { p::MAX_COLOR_TARGETS }>,
    color_slots: Option<u8>,
    depth: Option<Format>,
    samples: u32,
    sample_mask: u32,
}

struct LruCache<K, V> {
    /// Looked up on every draw, so it uses a fast hasher.
    entries: rustc_hash::FxHashMap<K, (V, u64)>,
    clock: u64,
    capacity: usize,
}
impl<K: Clone + Eq + Hash, V> Default for LruCache<K, V> {
    fn default() -> Self {
        Self::new(MAX_PIPELINES)
    }
}
impl<K: Clone + Eq + Hash, V> LruCache<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: rustc_hash::FxHashMap::default(),
            clock: 0,
            capacity,
        }
    }
    fn next_stamp(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn get(&mut self, key: &K) -> Option<&V> {
        let stamp = self.next_stamp();
        let (value, last_used) = self.entries.get_mut(key)?;
        *last_used = stamp;
        Some(value)
    }
    fn insert(&mut self, key: K, value: V) -> Option<(K, V)> {
        let stamp = self.next_stamp();
        if let Some((slot, last_used)) = self.entries.get_mut(&key) {
            *slot = value;
            *last_used = stamp;
            return None;
        }
        let evicted = if self.entries.len() == self.capacity {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k.clone())?;
            self.entries
                .remove(&oldest)
                .map(|(old_value, _)| (oldest, old_value))
        } else {
            None
        };
        self.entries.insert(key, (value, stamp));
        evicted
    }
    fn clear(&mut self) {
        self.entries.clear();
        self.clock = 0;
    }
    fn values(&self) -> impl Iterator<Item = &V> {
        self.entries.values().map(|(value, _)| value)
    }
    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
    #[cfg(test)]
    fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }
}

struct SaveRequest {
    path: PathBuf,
    identity: String,
    recipes: VecDeque<Arc<Recipe>>,
    cache: Arc<p::PipelineCache>,
    persisted: Arc<AtomicU64>,
}

struct PendingSave {
    ready_at: Instant,
    request: SaveRequest,
}

#[derive(Default)]
struct ArchiveSaverState {
    pending: HashMap<PathBuf, PendingSave>,
    writing: Option<PathBuf>,
}

impl ArchiveSaverState {
    fn schedule(&mut self, request: SaveRequest, ready_at: Instant) {
        self.pending
            .insert(request.path.clone(), PendingSave { ready_at, request });
    }

    fn take_ready(&mut self, now: Instant) -> Result<SaveRequest, Option<Duration>> {
        let mut earliest: Option<Instant> = None;
        let mut due_key: Option<PathBuf> = None;
        for (path, entry) in &self.pending {
            if entry.ready_at <= now {
                due_key = Some(path.clone());
                break;
            }
            if earliest.is_none_or(|time| entry.ready_at < time) {
                earliest = Some(entry.ready_at);
            }
        }
        if let Some(key) = due_key {
            let entry = self.pending.remove(&key).unwrap();
            self.writing = Some(key);
            return Ok(entry.request);
        }
        Err(earliest.map(|time| time.saturating_duration_since(now)))
    }
}

fn archive_saver() -> &'static Arc<(Mutex<ArchiveSaverState>, Condvar)> {
    static SAVER: OnceLock<Arc<(Mutex<ArchiveSaverState>, Condvar)>> = OnceLock::new();
    SAVER.get_or_init(|| {
        let shared = Arc::new((Mutex::new(ArchiveSaverState::default()), Condvar::new()));
        let worker = shared.clone();
        let _ = std::thread::Builder::new()
            .name("adv-gpu-archive".into())
            .spawn(move || {
                let (lock, cv) = &*worker;
                loop {
                    let req = {
                        let mut state = lock.lock().unwrap();
                        loop {
                            match state.take_ready(Instant::now()) {
                                Ok(req) => break req,
                                Err(Some(wait)) => {
                                    let (guard, _) = cv.wait_timeout(state, wait).unwrap();
                                    state = guard;
                                }
                                Err(None) => {
                                    state = cv.wait(state).unwrap();
                                }
                            }
                        }
                    };
                    if save_archive(&req.path, &req.identity, &req.recipes, &req.cache, false)
                        .is_ok()
                    {
                        req.persisted
                            .store(req.recipes.len() as u64, Ordering::Relaxed);
                    }
                    let mut state = lock.lock().unwrap();
                    state.writing = None;
                    cv.notify_all();
                }
            });
        shared
    })
}

fn schedule_archive_save(req: SaveRequest) {
    schedule_archive_save_after(req, ARCHIVE_SAVE_DEBOUNCE);
}

fn schedule_archive_save_after(req: SaveRequest, delay: Duration) {
    let (lock, cv) = &**archive_saver();
    let mut state = lock.lock().unwrap();
    state.schedule(req, Instant::now() + delay);
    cv.notify_all();
}

fn wait_archive_save(path: &Path) {
    let (lock, cv) = &**archive_saver();
    let mut state = lock.lock().unwrap();
    state.pending.remove(path);
    while state.writing.as_deref() == Some(path) {
        state = cv.wait(state).unwrap();
    }
}

#[derive(Default)]
pub(super) struct Pipelines {
    /// Looked up on every draw, so it uses a fast hasher inside `LruCache`.
    entries: LruCache<Key, (RenderPipeline, [u8; 32], bool)>,
    modern_entries: LruCache<ModernKey, RenderPipeline>,
    jobs: Arc<Mutex<HashMap<[u8; 32], PipelineJob>>>,
    anticipated: u64,
    cache_hits: u64,
    inexact_sample_mask_pipelines: u64,
    per_sample_uav_pipelines: u64,
    batch: Option<Compile<()>>,
    cache: Option<Arc<p::PipelineCache>>,
    store: Option<Archive>,
    counters: CompileCounters,
    hits: u64,
    misses: u64,
    discarded: u64,
    persisted: Arc<AtomicU64>,
}

pub(super) type PipelineJobs = Arc<Mutex<HashMap<[u8; 32], PipelineJob>>>;
pub(super) type OpenedCache = (PipelineJobs, Option<Arc<p::PipelineCache>>);
pub(super) type PipelineJob = (Compile<Result<Built, Error>>, Option<usize>, bool);

/// Creation-time pipeline state and the same job table used by draws.
#[derive(Clone)]
pub struct Compiler {
    device: Device,
    jobs: Arc<Mutex<HashMap<[u8; 32], PipelineJob>>>,
    counters: CompileCounters,
    recipe: Option<Recipe>,
    sampling: [Option<u8>; 20],
}
impl Compiler {
    pub fn prepare_program(
        &self,
        program: Program,
        slots: &[(bool, u8)],
    ) -> Result<Program, Error> {
        gpu::validate_program(&program)?;
        let Some(mut recipe) = self.recipe.clone() else {
            return Ok(program);
        };
        let Kind::Program {
            source,
            textures,
            modes,
            ..
        } = &mut recipe.kind
        else {
            unreachable!()
        };
        recipe.color_outputs = program.color_outputs;
        *source = program.source.clone();
        *textures = program.textures.clone();
        let Some(sampling) = slots
            .iter()
            .map(|&(vertex, slot)| self.sampling[usize::from(slot) + if vertex { 16 } else { 0 }])
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(program);
        };
        *modes = sampling;
        let encoded = serde_json::to_vec(&recipe).unwrap();
        let key = Sha256::digest(&encoded).into();
        let mut jobs = self.jobs.lock().unwrap();
        if !jobs.contains_key(&key) {
            while jobs.values().filter(|(_, size, _)| size.is_some()).count() == 16
                || jobs
                    .values()
                    .filter_map(|(_, size, _)| *size)
                    .sum::<usize>()
                    + encoded.len()
                    > 32 * 1024 * 1024
            {
                let disposable = *jobs
                    .iter()
                    .find(|(_, (_, size, _))| size.is_some())
                    .unwrap()
                    .0;
                jobs.remove(&disposable);
            }
            // Speculation does not write the persistent driver cache. Only
            // recipes actually demanded by a draw reach the archive.
            let task = speculative_job(
                &self.device,
                Arc::new(recipe),
                None,
                self.counters.clone(),
                encoded.len(),
            );
            jobs.insert(key, (task, Some(encoded.len()), true));
        }
        Ok(program)
    }
}

impl Pipelines {
    #[cfg(test)]
    fn with_capacity(capacity: usize) -> Self {
        let mut pipelines = Self::default();
        pipelines.entries = LruCache::new(capacity);
        pipelines.modern_entries = LruCache::new(capacity);
        pipelines
    }
    pub fn modern(
        &mut self,
        device: &Device,
        draw: &super::modern::ModernDraw,
    ) -> Result<RenderPipeline, Error> {
        let key = ModernKey {
            state: draw.state_ids,
            topology: draw.primitive.topology,
            vertex: draw.vertex.identity(),
            fragment: draw.fragment.as_ref().map(|f| f.identity()),
            colors: draw
                .colors
                .iter()
                .map(|color| color.view.format())
                .collect(),
            color_slots: draw.color_slots,
            depth: draw.depth.as_ref().map(|d| d.view.format()),
            samples: draw.samples,
            sample_mask: draw.sample_mask,
        };
        if let Some(pipeline) = self.modern_entries.get(&key) {
            self.cache_hits += 1;
            return Ok(pipeline.clone());
        }
        if draw.inexact_sample_mask {
            self.inexact_sample_mask_pipelines += 1;
            log::warn!(
                "Metal output-merger mask {:#010x} at {} samples can change pixel input coverage, UAV effects or early depth/stencil writes",
                draw.sample_mask,
                draw.samples,
            );
        }
        let vertex = draw.vertex.clone();
        let per_sample_uav_shader = draw
            .fragment
            .as_ref()
            .filter(|shader| shader.has_per_sample_uav_effects())
            .map(|shader| shader.identity());
        let fragment = draw.fragment.clone();
        let device = device.clone();
        let cache = self.cache.clone();
        let primitive = draw.primitive;
        let colors = draw
            .colors
            .iter()
            .map(|c| p::ColorTarget {
                format: c.view.format(),
                blend: c.blend,
                write_mask: c.write_mask,
            })
            .collect();
        let depth_stencil = draw.depth.as_ref().map(|d| p::DepthStencil {
            format: d.view.format(),
            ..d.state
        });
        let samples = draw.samples;
        let sample_mask = draw.sample_mask;
        let alpha_to_coverage = draw.alpha_to_coverage;
        let color_slots = draw.color_slots;
        let task = Compile::spawn(0, self.counters.clone(), move || {
            let built = device.guard_guest_pipeline(|| {
                let desc = p::RenderPipelineDesc {
                    vertex: vertex.entry(&device)?,
                    fragment: fragment.as_ref().map(|f| f.entry(&device)).transpose()?,
                    bindings: vertex
                        .layout()
                        .chain(fragment.iter().flat_map(|f| f.layout()))
                        .collect(),
                    primitive,
                    colors,
                    depth_stencil,
                    samples,
                    sample_mask,
                    alpha_to_coverage,
                    label: "modern render pipeline",
                };
                let (identity, pipeline) = match color_slots {
                    Some(slots) => (
                        device.pipeline_identity_slots(&desc, slots),
                        device.create_render_pipeline_slots(&desc, slots, cache.as_deref())?,
                    ),
                    None => (
                        device.pipeline_identity(&desc),
                        device.create_render_pipeline(&desc, cache.as_deref())?,
                    ),
                };
                Ok(Built { identity, pipeline })
            });
            Ok(built.map_err(gpu_error))
        });
        self.misses += 1;
        let pipeline = task.wait().clone().map_err(Error::Device)??.pipeline;
        self.modern_entries.insert(key, pipeline.clone());
        if let Some(hash) = per_sample_uav_shader {
            self.per_sample_uav_pipelines += 1;
            log::warn!(
                "Metal pixel shader {hash:016x} performs UAV effects per covered sample ({}x MSAA)",
                draw.samples,
            );
        }
        Ok(pipeline)
    }
    pub fn fixed(
        &mut self,
        device: &Device,
        state: &DrawState,
        colors: &[(Format, gpu::AlphaMode)],
        depth: Option<Format>,
        sampling: u8,
    ) -> Result<RenderPipeline, Error> {
        let raster = Raster::new(state, colors.iter().map(|c| c.1));
        let key = Key {
            kind: DrawKind::Fixed(sampling),
            raster,
            colors: colors.iter().map(|c| c.0).collect(),
            color_outputs: 1,
            depth,
            streams: arrayvec::ArrayVec::new(),
            textures: arrayvec::ArrayVec::new(),
        };
        if let Some((pipeline, _, anticipated)) = self.entries.get(&key) {
            self.cache_hits += 1;
            self.anticipated += u64::from(*anticipated);
            return Ok(pipeline.clone());
        }
        self.demand(
            device,
            key,
            Recipe {
                kind: Kind::Fixed(sampling),
                raster,
                colors: colors.iter().map(|c| format_code(c.0)).collect(),
                color_outputs: 1,
                depth: depth.map(format_code),
            },
        )
    }
    pub fn programmable(
        &mut self,
        device: &Device,
        draw: &ProgrammableDraw,
        state: &DrawState,
        colors: &[(Format, gpu::AlphaMode)],
        depth: Option<Format>,
        sampling: &[u8],
    ) -> Result<RenderPipeline, Error> {
        let raster = Raster::new(state, colors.iter().map(|c| c.1));
        let key = Key {
            kind: DrawKind::Program(draw.program.id),
            raster,
            colors: colors.iter().map(|c| c.0).collect(),
            color_outputs: draw.program.color_outputs,
            depth,
            streams: draw
                .streams
                .iter()
                .map(|s| StreamKey {
                    stride: s.stride,
                    attributes: s.attributes.iter().cloned().collect(),
                    instance: s.instance,
                })
                .collect(),
            textures: draw
                .program
                .textures
                .iter()
                .zip(sampling)
                .map(|(&vs, &mode)| (vs, mode))
                .collect(),
        };
        if let Some((pipeline, _, anticipated)) = self.entries.get(&key) {
            self.cache_hits += 1;
            self.anticipated += u64::from(*anticipated);
            return Ok(pipeline.clone());
        }
        self.demand(
            device,
            key,
            Recipe {
                kind: Kind::Program {
                    source: draw.program.source.clone(),
                    textures: draw.program.textures.clone(),
                    modes: sampling.to_vec(),
                    streams: draw
                        .streams
                        .iter()
                        .map(|s| (s.stride, s.attributes.clone(), s.instance))
                        .collect(),
                },
                raster,
                colors: colors.iter().map(|c| format_code(c.0)).collect(),
                color_outputs: draw.program.color_outputs,
                depth: depth.map(format_code),
            },
        )
    }
    pub fn blit(
        &mut self,
        device: &Device,
        filter: gpu::Filter,
        color: Format,
        sampling: u8,
    ) -> Result<RenderPipeline, Error> {
        let mut state = DrawState::new(1, 1);
        let key = Key {
            kind: DrawKind::Blit(filter, sampling),
            raster: Raster::new(&state, std::iter::empty()),
            colors: [color].into_iter().collect(),
            color_outputs: 1,
            depth: None,
            streams: arrayvec::ArrayVec::new(),
            textures: arrayvec::ArrayVec::new(),
        };
        if let Some((pipeline, _, anticipated)) = self.entries.get(&key) {
            self.cache_hits += 1;
            self.anticipated += u64::from(*anticipated);
            return Ok(pipeline.clone());
        }
        state.texture_op = gpu::TextureOp::Texture;
        state.alpha_texture_op = gpu::TextureOp::Texture;
        self.demand(
            device,
            key,
            Recipe {
                kind: Kind::Blit(filter, sampling),
                raster: Raster::new(&state, std::iter::empty()),
                colors: vec![format_code(color)],
                color_outputs: 1,
                depth: None,
            },
        )
    }
    fn demand(
        &mut self,
        device: &Device,
        key: Key,
        recipe: Recipe,
    ) -> Result<RenderPipeline, Error> {
        let recipe = Arc::new(recipe);
        let encoded = serde_json::to_vec(&*recipe).unwrap();
        let recipe_key: [u8; 32] = Sha256::digest(&encoded).into();
        let (task, anticipated) = {
            let mut jobs = self.jobs.lock().unwrap();
            if let Some((task, size, anticipated)) = jobs.get_mut(&recipe_key) {
                self.hits += 1;
                size.take();
                (task.clone(), *anticipated)
            } else {
                self.misses += 1;
                let task = job(
                    device,
                    recipe.clone(),
                    self.cache.clone(),
                    self.counters.clone(),
                    usize::MAX,
                );
                jobs.insert(recipe_key, (task.clone(), None, false));
                (task, false)
            }
        };
        let built = task.wait().clone().map_err(Error::Device)??;
        let pipeline = built.pipeline;
        self.anticipated += u64::from(anticipated);
        if let Some((_, (_, old_recipe, _))) = self
            .entries
            .insert(key, (pipeline.clone(), recipe_key, anticipated))
            && !self.entries.values().any(|(_, r, _)| *r == old_recipe)
        {
            // Speculative jobs keep their own budget in `prepare_program`.
            self.jobs.lock().unwrap().remove(&old_recipe);
        }
        if let Some(store) = &mut self.store
            && store.remember(recipe, recipe_key, encoded.len(), built.identity)
        {
            self.save();
        }
        Ok(pipeline)
    }
    fn save(&mut self) {
        let Some(store) = &self.store else {
            return;
        };
        let Some(cache) = &self.cache else {
            return;
        };
        schedule_archive_save(SaveRequest {
            path: store.path.clone(),
            identity: store.identity.clone(),
            recipes: store.recipes.clone(),
            cache: cache.clone(),
            persisted: self.persisted.clone(),
        });
    }
    fn open(&mut self, device: &Device, directory: Option<&Path>) {
        // The archive is a best-effort cache; a failed write only costs compiles.
        let _ = self.flush();
        self.jobs = Default::default();
        self.modern_entries.clear();
        self.batch = None;
        self.cache = None;
        self.store = None;
        self.persisted = Arc::new(AtomicU64::new(0));
        let Some(directory) = directory else {
            return;
        };
        let backend = if cfg!(target_vendor = "apple") {
            "metal"
        } else {
            "vulkan"
        };
        let identity = format!(
            "native-2/{backend}/{}/{}/{:x}/{:?}/{}",
            device.caps().adapter,
            device.caps().driver,
            device.caps().modern.bits(),
            Format::Bgra8Unorm,
            std::env::consts::ARCH
        );
        let path = directory.join(format!("{:016x}.native", digest(identity.as_bytes())));
        let archive = load_archive(&path, &identity);
        self.discarded += u64::from(path.exists() && archive.is_none());
        let (recipes, driver) = archive.unwrap_or_default();
        self.persisted = Arc::new(AtomicU64::new(recipes.len() as u64));
        let cache = Arc::new(p::PipelineCache::load(&driver));
        let bytes = serde_json::to_vec(&recipes).unwrap().len();
        for recipe in &recipes {
            self.jobs.lock().unwrap().insert(
                Sha256::digest(serde_json::to_vec(recipe).unwrap()).into(),
                (
                    job(
                        device,
                        recipe.clone(),
                        Some(cache.clone()),
                        self.counters.clone(),
                        usize::MAX,
                    ),
                    None,
                    false,
                ),
            );
        }
        self.batch = Some(compile::prebuild(
            bytes,
            self.jobs
                .lock()
                .unwrap()
                .values()
                .map(|(job, _, _)| job.clone())
                .collect(),
        ));
        self.cache = Some(cache);
        let encoded: Vec<_> = recipes
            .iter()
            .map(|r| serde_json::to_vec(r).unwrap())
            .collect();
        let sizes: VecDeque<_> = encoded.iter().map(Vec::len).collect();
        let bytes = sizes.iter().sum();
        let order: VecDeque<[u8; 32]> = encoded.iter().map(|r| Sha256::digest(r).into()).collect();
        let identities = order.iter().map(|&key| (key, None)).collect();
        self.store = Some(Archive {
            path,
            identity,
            recipes,
            identities,
            order,
            sizes,
            bytes,
        });
    }
    pub(super) fn stats(&self) -> gpu::Stats {
        let (waits, ns) = self.counters.snapshot();
        gpu::Stats {
            pipeline_cache_hits: self.cache_hits,
            inexact_sample_mask_pipelines: self.inexact_sample_mask_pipelines,
            per_sample_uav_pipelines: self.per_sample_uav_pipelines,
            anticipated_pipeline_draws: self.anticipated,
            compile_waits: waits,
            compile_wait_ns: ns,
            prebuild_hits: self.hits,
            prebuild_misses: self.misses,
            persisted_pipelines: self.persisted.load(Ordering::Relaxed),
            discarded_pipelines: self.discarded,
            ..Default::default()
        }
    }
    pub(super) fn jobs(&self) -> Arc<Mutex<HashMap<[u8; 32], PipelineJob>>> {
        self.jobs.clone()
    }
    pub(super) fn counters(&self) -> CompileCounters {
        self.counters.clone()
    }
    pub(super) fn open_cache(&mut self, device: &Device, directory: Option<&Path>) -> OpenedCache {
        self.open(device, directory);
        (self.jobs.clone(), self.cache.clone())
    }
    pub(super) fn flush_cache(&mut self) -> std::io::Result<()> {
        self.flush()
    }
    #[cfg(test)]
    pub(super) fn archive_info(&self) -> Option<(PathBuf, String, usize)> {
        self.store
            .as_ref()
            .map(|s| (s.path.clone(), s.identity.clone(), s.recipes.len()))
    }
    /// The final write supersedes the background one, so only its failure
    /// leaves the archive without the latest recipes.
    fn flush(&mut self) -> std::io::Result<()> {
        if let (Some(store), Some(cache)) = (&self.store, &self.cache) {
            wait_archive_save(&store.path);
            save_archive(&store.path, &store.identity, &store.recipes, cache, true)?;
            self.persisted
                .store(store.recipes.len() as u64, Ordering::Relaxed);
        }
        Ok(())
    }
}
impl Drop for Pipelines {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}
#[derive(Clone)]
pub(super) struct Built {
    pipeline: RenderPipeline,
    identity: u64,
}
fn job(
    device: &Device,
    recipe: Arc<Recipe>,
    cache: Option<Arc<p::PipelineCache>>,
    counters: CompileCounters,
    bytes: usize,
) -> Compile<Result<Built, Error>> {
    let device = device.clone();
    Compile::spawn(bytes, counters, move || {
        Ok(build(&device, &recipe, cache.as_deref()))
    })
}
fn speculative_job(
    device: &Device,
    recipe: Arc<Recipe>,
    cache: Option<Arc<p::PipelineCache>>,
    counters: CompileCounters,
    bytes: usize,
) -> Compile<Result<Built, Error>> {
    let device = device.clone();
    Compile::spawn_background(bytes, counters, move || {
        Ok(build(&device, &recipe, cache.as_deref()))
    })
}
/// Set in a program's sampling flags when its sampler addresses a border:
/// only then does the pipeline carry the shader's border filtering. That
/// code inlines at every sample, and compiled for seconds on Adreno 750.
pub(super) const BORDER_SAMPLING: u8 = 4;
pub(super) fn program_sampling_flags(texture: &gpu::ProgramTexture) -> u8 {
    let border =
        texture.sampler.u == gpu::Address::Border || texture.sampler.v == gpu::Address::Border;
    fixed_sampling_flags(texture.image.as_ref()) | if border { BORDER_SAMPLING } else { 0 }
}
pub(super) fn fixed_sampling_flags(image: Option<&super::Image>) -> u8 {
    image.map_or(0, |image| {
        u8::from(image.alpha_mode() == gpu::AlphaMode::Opaque)
            | (u8::from(super::record::color_format(image) == Format::R8Unorm) << 1)
    })
}
fn sampling_expression(flags: u8) -> &'static str {
    match flags {
        0 => "value",
        1 => "vec4<f32>(value.rgb,1.0)",
        2 => "vec4<f32>(0.0,0.0,0.0,value.r)",
        3 => "vec4<f32>(0.0,0.0,0.0,1.0)",
        _ => unreachable!("sampling flags"),
    }
}

impl Gpu {
    pub fn compile_handle(
        &self,
        prediction: Option<(
            &super::Target,
            &DrawState,
            &[Option<gpu::ProgramTexture>; 20],
        )>,
        streams: &[gpu::VertexStream],
    ) -> Compiler {
        let recipe = prediction.map(|(target, state, _)| {
            let mut state = *state;
            super::record::normalize(&mut state);
            Recipe {
                kind: Kind::Program {
                    source: "".into(),
                    textures: Vec::new(),
                    modes: Vec::new(),
                    streams: streams
                        .iter()
                        .map(|s| (s.stride, s.attributes.clone(), s.instance))
                        .collect(),
                },
                raster: Raster::new(&state, target.colors().map(|image| image.alpha_mode())),
                colors: target
                    .colors()
                    .map(|image| format_code(super::record::color_format(image)))
                    .collect(),
                color_outputs: 1,
                depth: target
                    .depth
                    .as_ref()
                    .map(|d| format_code(super::backing::depth_format(d.format()))),
            }
        });
        Compiler {
            device: self.device.clone(),
            jobs: self.pipeline_jobs.clone(),
            counters: self.pipeline_counters.clone(),
            recipe,
            sampling: prediction.map_or([None; 20], |(_, _, textures)| {
                std::array::from_fn(|n| textures[n].as_ref().map(program_sampling_flags))
            }),
        }
    }
    pub fn set_pipeline_cache_directory(&mut self, directory: Option<&Path>) {
        let (jobs, cache) = self
            .execution
            .worker
            .set_pipeline_cache_directory(self.facade_id, directory.map(Path::to_path_buf));
        self.pipeline_jobs = jobs;
        self.pipeline_cache = cache;
        self.compute_cache.borrow_mut().clear_pipelines();
    }
    pub fn flush_pipeline_cache(&mut self) -> std::io::Result<()> {
        self.execution.worker.flush_pipeline_cache(self.facade_id)
    }
}

struct Archive {
    path: PathBuf,
    identity: String,
    recipes: VecDeque<Arc<Recipe>>,
    identities: HashMap<[u8; 32], Option<u64>>,
    order: VecDeque<[u8; 32]>,
    sizes: VecDeque<usize>,
    bytes: usize,
}
impl Archive {
    fn remember(&mut self, recipe: Arc<Recipe>, key: [u8; 32], size: usize, identity: u64) -> bool {
        if let Some(stored) = self.identities.get_mut(&key) {
            *stored = Some(identity);
            return false;
        }
        if size > ARCHIVE_LIMIT / 2
            || self
                .identities
                .values()
                .any(|&stored| stored == Some(identity))
        {
            return false;
        }
        while self.recipes.len() == MAX_ARCHIVE_RECIPES || self.bytes + size > ARCHIVE_LIMIT / 2 {
            self.recipes.pop_front().unwrap();
            self.identities.remove(&self.order.pop_front().unwrap());
            self.bytes -= self.sizes.pop_front().unwrap();
        }
        self.recipes.push_back(recipe);
        self.identities.insert(key, Some(identity));
        self.order.push_back(key);
        self.sizes.push_back(size);
        self.bytes += size;
        true
    }
}
#[derive(Serialize, Deserialize)]
struct Disk {
    version: u32,
    identity: String,
    recipes: VecDeque<Arc<Recipe>>,
}
#[derive(Serialize)]
struct DiskRef<'a> {
    version: u32,
    identity: &'a str,
    recipes: &'a VecDeque<Arc<Recipe>>,
}
const ARCHIVE_VERSION: u32 = 3;
const ARCHIVE_HEADER: usize = 8 + 32 + 4;
fn load_archive(path: &Path, identity: &str) -> Option<(VecDeque<Arc<Recipe>>, Vec<u8>)> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if !(ARCHIVE_HEADER as u64..=ARCHIVE_LIMIT as u64).contains(&len) {
        return None;
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(ARCHIVE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 != len
        || &bytes[..8] != MAGIC
        || Sha256::digest(&bytes[40..]).as_slice() != &bytes[8..40]
    {
        return None;
    }
    let meta_len = u32::from_le_bytes(bytes[40..44].try_into().ok()?) as usize;
    let meta_end = ARCHIVE_HEADER.checked_add(meta_len)?;
    if meta_end > bytes.len() {
        return None;
    }
    let disk: Disk = serde_json::from_slice(&bytes[ARCHIVE_HEADER..meta_end]).ok()?;
    if disk.version != ARCHIVE_VERSION
        || disk.identity != identity
        || disk.recipes.len() > MAX_ARCHIVE_RECIPES
        || disk.recipes.iter().any(|r| !valid_recipe(r))
    {
        return None;
    }
    Some((disk.recipes, bytes[meta_end..].to_vec()))
}
fn valid_recipe(recipe: &Recipe) -> bool {
    !recipe.colors.is_empty()
        && recipe.colors.len() <= p::MAX_COLOR_TARGETS
        && recipe.colors.iter().all(|&f| f < 2)
        && recipe
            .depth
            .is_none_or(|f| (2..FORMATS.len() as u32).contains(&f))
        && recipe.raster.stencil.is_none_or(|_| {
            recipe
                .depth
                .is_some_and(|f| FORMATS[f as usize].has_stencil())
        })
        && recipe.raster.color_write <= 15
        && match &recipe.kind {
            Kind::Program {
                source,
                textures,
                modes,
                streams,
            } => {
                gpu::program_module(source).is_ok()
                    && textures.iter().filter(|&&vs| vs).count() <= 4
                    && textures.iter().filter(|&&vs| !vs).count() <= 16
                    && modes.len() == textures.len()
                    && modes.iter().all(|&m| m <= 3 | BORDER_SAMPLING)
                    && streams.len() <= 16
                    && streams.iter().map(|s| s.1.len()).sum::<usize>() <= 16
                    && streams.iter().all(|(stride, attrs, _)| {
                        *stride <= 2048
                            && stride.is_multiple_of(4)
                            && !attrs.is_empty()
                            && attrs.iter().all(|a| {
                                a.location < 16
                                    && a.offset.is_multiple_of(4)
                                    && a.offset
                                        .checked_add(a.format.size())
                                        .is_some_and(|end| *stride == 0 || end <= *stride)
                            })
                    })
            }
            Kind::Fixed(flags) | Kind::Blit(_, flags) => *flags <= 3,
        }
}
fn save_archive(
    path: &Path,
    identity: &str,
    recipes: &VecDeque<Arc<Recipe>>,
    cache: &p::PipelineCache,
    sync: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    let meta = serde_json::to_vec(&DiskRef {
        version: ARCHIVE_VERSION,
        identity,
        recipes,
    })?;
    let driver = cache.serialize().map_err(std::io::Error::other)?;
    let meta_len = u32::try_from(meta.len()).map_err(|_| std::io::ErrorKind::InvalidData)?;
    if ARCHIVE_HEADER
        .saturating_add(meta.len())
        .saturating_add(driver.len())
        > ARCHIVE_LIMIT
    {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut hash = Sha256::new();
    hash.update(meta_len.to_le_bytes());
    hash.update(&meta);
    hash.update(&driver);
    let checksum = hash.finalize();
    let directory = path.parent().unwrap();
    std::fs::create_dir_all(directory)?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let temporary = directory.join(format!(
        ".native-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(MAGIC)?;
        file.write_all(&checksum)?;
        file.write_all(&meta_len.to_le_bytes())?;
        file.write_all(&meta)?;
        file.write_all(&driver)?;
        if sync {
            file.sync_all()?;
        }
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result?;
    let mut partitions: Vec<_> = std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|s| s == "native"))
        .collect();
    partitions.sort_by_key(|entry| entry.metadata().and_then(|m| m.modified()).ok());
    let remove = partitions.len().saturating_sub(4);
    for old in partitions.into_iter().take(remove) {
        let _ = std::fs::remove_file(old.path());
    }
    Ok(())
}

fn build(
    device: &Device,
    recipe: &Recipe,
    cache: Option<&p::PipelineCache>,
) -> Result<Built, Error> {
    let source = match &recipe.kind {
        Kind::Fixed(flags) | Kind::Blit(_, flags) => fixed_source(*flags)?,
        Kind::Program {
            source,
            textures,
            modes,
            streams,
        } => program_source(source, textures, modes, streams)?,
    };
    let bindings = bindings(&source)?;
    let r = recipe.raster;
    let source_identity = digest(source.as_bytes());
    device
        .guard_guest_pipeline(|| {
            let shader = device.create_shader(ShaderDesc {
                source: Source::Wgsl(&source),
                identity: source_identity,
                label: "native executor",
            })?;
            let desc = p::RenderPipelineDesc {
                vertex: shader.entry("vertex_main", Stage::Vertex)?,
                fragment: Some(shader.entry("fragment_main", Stage::Fragment)?),
                bindings,
                primitive: p::Primitive {
                    topology: match r.topology {
                        gpu::Topology::Points => p::Topology::Points,
                        gpu::Topology::Lines => p::Topology::Lines,
                        gpu::Topology::LineStrip => p::Topology::LineStrip,
                        gpu::Topology::Triangles => p::Topology::Triangles,
                        gpu::Topology::TriangleStrip => p::Topology::TriangleStrip,
                    },
                    cull: match r.cull {
                        gpu::Cull::None => p::Cull::None,
                        gpu::Cull::Clockwise => p::Cull::Back,
                        gpu::Cull::CounterClockwise => p::Cull::Front,
                    },
                    front_ccw: true,
                    wireframe: false,
                    unclipped_depth: false,
                },
                colors: recipe
                    .colors
                    .iter()
                    .enumerate()
                    .map(|(slot, &f)| p::ColorTarget {
                        format: FORMATS[f as usize],
                        blend: r.color_blend.map(|b| {
                            let opaque = r.opaque_colors & (1 << slot) != 0;
                            (blend(b, opaque), blend(r.alpha_blend.unwrap_or(b), opaque))
                        }),
                        write_mask: if slot < 8 && recipe.color_outputs & (1 << slot) != 0 {
                            r.color_write
                        } else {
                            0
                        },
                    })
                    .collect(),
                depth_stencil: recipe.depth.map(|f| p::DepthStencil {
                    format: FORMATS[f as usize],
                    depth_compare: compare(r.depth.unwrap_or(gpu::Compare::Always)),
                    depth_write: r.depth_write && r.depth.is_some(),
                    stencil: r.stencil.map(|s| (stencil(s.front), stencil(s.back))),
                    stencil_read_mask: r.stencil.map_or(255, |s| s.read_mask as u8),
                    stencil_write_mask: r.stencil.map_or(255, |s| s.write_mask as u8),
                    depth_bias: false,
                }),
                samples: 1,
                sample_mask: u32::MAX,
                alpha_to_coverage: false,
                label: "native executor",
            };
            // Backend identity removes dynamic state from its driver-object key; the
            // device shares that compilation while retaining each description's state.
            let identity = device.pipeline_identity(&desc);
            let pipeline = device.create_render_pipeline(&desc, cache)?;
            Ok(Built { pipeline, identity })
        })
        .map_err(gpu_error)
}
fn compare(c: gpu::Compare) -> p::Compare {
    match c {
        gpu::Compare::Never => p::Compare::Never,
        gpu::Compare::Less => p::Compare::Less,
        gpu::Compare::Equal => p::Compare::Equal,
        gpu::Compare::LessEqual => p::Compare::LessEqual,
        gpu::Compare::Greater => p::Compare::Greater,
        gpu::Compare::NotEqual => p::Compare::NotEqual,
        gpu::Compare::GreaterEqual => p::Compare::GreaterEqual,
        gpu::Compare::Always => p::Compare::Always,
    }
}
fn stencil(s: gpu::StencilFace) -> p::StencilFace {
    let op = |op| match op {
        gpu::StencilOp::Keep => p::StencilOp::Keep,
        gpu::StencilOp::Zero => p::StencilOp::Zero,
        gpu::StencilOp::Replace => p::StencilOp::Replace,
        gpu::StencilOp::IncrementClamp => p::StencilOp::IncrementClamp,
        gpu::StencilOp::DecrementClamp => p::StencilOp::DecrementClamp,
        gpu::StencilOp::Invert => p::StencilOp::Invert,
        gpu::StencilOp::IncrementWrap => p::StencilOp::IncrementWrap,
        gpu::StencilOp::DecrementWrap => p::StencilOp::DecrementWrap,
    };
    p::StencilFace {
        compare: compare(s.compare),
        fail: op(s.fail),
        depth_fail: op(s.depth_fail),
        pass: op(s.pass),
    }
}
fn blend(b: gpu::Blend, opaque: bool) -> p::BlendComponent {
    let factor = |f| match f {
        gpu::Factor::DestinationAlpha if opaque => p::Factor::One,
        gpu::Factor::OneMinusDestinationAlpha | gpu::Factor::SourceAlphaSaturated if opaque => {
            p::Factor::Zero
        }
        gpu::Factor::Zero => p::Factor::Zero,
        gpu::Factor::One => p::Factor::One,
        gpu::Factor::SourceColor => p::Factor::Src,
        gpu::Factor::OneMinusSourceColor => p::Factor::OneMinusSrc,
        gpu::Factor::SourceAlpha => p::Factor::SrcAlpha,
        gpu::Factor::OneMinusSourceAlpha => p::Factor::OneMinusSrcAlpha,
        gpu::Factor::DestinationColor => p::Factor::Dst,
        gpu::Factor::OneMinusDestinationColor => p::Factor::OneMinusDst,
        gpu::Factor::DestinationAlpha => p::Factor::DstAlpha,
        gpu::Factor::OneMinusDestinationAlpha => p::Factor::OneMinusDstAlpha,
        gpu::Factor::SourceAlphaSaturated => p::Factor::SrcAlphaSaturated,
        gpu::Factor::Constant => p::Factor::Constant,
        gpu::Factor::OneMinusConstant => p::Factor::OneMinusConstant,
    };
    p::BlendComponent {
        src: factor(b.source),
        dst: factor(b.destination),
        op: match b.operation {
            gpu::BlendOp::Add => p::BlendOp::Add,
            gpu::BlendOp::Subtract => p::BlendOp::Subtract,
            gpu::BlendOp::ReverseSubtract => p::BlendOp::ReverseSubtract,
            gpu::BlendOp::Minimum => p::BlendOp::Min,
            gpu::BlendOp::Maximum => p::BlendOp::Max,
        },
    }
}
fn fixed_source(sampling: u8) -> Result<String, Error> {
    let adapter = if sampling == 0 {
        String::new()
    } else {
        format!(
            "texel = {};",
            sampling_expression(sampling).replace("value", "texel")
        )
    };
    let source = format!("{}\n{}", border_source("image", ""), FIXED)
        .replace("adv_border_sample(image, ", "adv_border_sample(")
        .replace(
            "@group(0) @binding(0)",
            &format!("@group(1) @binding({})", slot::TEXTURES),
        )
        .replace(
            "@group(0) @binding(1)",
            &format!("@group(2) @binding({})", slot::SAMPLERS),
        )
        .replace(
            "@group(0) @binding(2)",
            &format!("@group(0) @binding({})", slot::FRAGMENT_UNIFORMS),
        )
        .replace(
            "if (parameters.alpha_op & 0x80000000u) != 0u { texel.a = 1.0; }",
            &adapter,
        )
        .replace("parameters.alpha_op & 0x7fffffffu", "parameters.alpha_op");
    pulling(
        &source,
        &[(
            40,
            vec![
                Attribute {
                    location: 0,
                    offset: 0,
                    format: AttributeFormat::Float4,
                },
                Attribute {
                    location: 1,
                    offset: 16,
                    format: AttributeFormat::Float4,
                },
                Attribute {
                    location: 2,
                    offset: 32,
                    format: AttributeFormat::Float2,
                },
            ],
            false,
        )],
    )
}

fn program_source(
    source: &str,
    textures: &[bool],
    modes: &[u8],
    streams: &[(u32, Vec<Attribute>, bool)],
) -> Result<String, Error> {
    let mut source = source.to_owned();
    // Frontend programs share parameters between stages. Append them to the
    // vertex constant block, preserving both public constant block layouts.
    let declaration = "@group(0) @binding(0) var<uniform> vs_constants:ShaderConstants;";
    if source.contains(declaration) {
        source = source.replace(declaration, "struct AdvVertexUniforms { constants:ShaderConstants, parameters:DrawParameters }\n@group(0) @binding(0) var<uniform> adv_vertex:AdvVertexUniforms;");
        source = source
            .replace(
                "@group(0) @binding(2) var<uniform> draw_parameters:DrawParameters;",
                "",
            )
            .replace("vs_constants.", "adv_vertex.constants.")
            .replace("draw_parameters.", "adv_vertex.parameters.");
    }
    let module = parse(&source)?;
    let mut replacements = Vec::new();
    let border = source
        .find(gpu::BORDER_WGSL)
        .map(|start| start..start + gpu::BORDER_WGSL.len());
    if let Some(range) = &border {
        replacements.push((range.clone(), String::new()));
    }
    let tokens = tokens(&source);
    let mut pixel = 0;
    let mut vertex = 16;
    for (ordinal, &vs) in textures.iter().enumerate() {
        let n = if vs {
            let n = vertex;
            vertex += 1;
            n
        } else {
            let n = pixel;
            pixel += 1;
            n
        };
        for (handle, global) in module.global_variables.iter() {
            let _ = handle;
            let Some(binding) = &global.binding else {
                continue;
            };
            if binding.group != 1 || binding.binding / 2 != ordinal as u32 {
                continue;
            }
            let group = if binding.binding % 2 == 0 { 1 } else { 2 };
            let slot = if group == 1 {
                slot::TEXTURES + n
            } else {
                slot::SAMPLERS + n
            };
            // Locate the binding attributes of this global in token space;
            // comments and whitespace have no semantic effect.
            let name = global.name.as_deref().unwrap();
            let index = tokens
                .windows(2)
                .position(|t| t[0].0 == "var" && t[1].0 == name)
                .unwrap()
                + 1;
            let start = tokens[..index]
                .windows(2)
                .rposition(|t| t[0].0 == "@" && t[1].0 == "group")
                .unwrap();
            let end = tokens[start..index]
                .iter()
                .position(|t| t.0 == "var")
                .map(|i| start + i)
                .unwrap();
            replacements.push((
                tokens[start].1..tokens[end].1,
                format!("@group({group}) @binding({slot}) "),
            ));
            if group == 1 && border.is_some() {
                let suffix = format!("_native_{ordinal}");
                for (i, token) in tokens.iter().enumerate() {
                    if token.0 == "adv_border_sample"
                        && tokens.get(i + 2).is_some_and(|t| t.0 == name)
                        && border.as_ref().is_none_or(|r| !r.contains(&token.1))
                    {
                        replacements.push((token.1..token.2, format!("adv_border_sample{suffix}")));
                        replacements.push((tokens[i + 2].1..tokens[i + 3].2, String::new()));
                    }
                }
                replacements.push((source.len()..source.len(), border_source(name, &suffix)));
            }
            // The frontend guards border filtering with the sampler's draw
            // parameters. Without a border in the key the guard is false, so
            // compilers drop the branch before inlining it at every sample.
            if group == 1 && modes[ordinal] & BORDER_SAMPLING == 0 {
                for function in ["_sample_", "_sample_grad_"] {
                    let function = name.replace("_image_", function);
                    if !source.contains(&format!("fn {function}(")) {
                        continue;
                    }
                    let body = function_body(&source, &function);
                    let guard = "(config.x&3u)!=0u";
                    let mut at = body.start;
                    while let Some(found) = source[at..body.end].find(guard) {
                        let start = at + found;
                        replacements.push((start..start + guard.len(), "false".into()));
                        at = start + guard.len();
                    }
                }
            }
            let alpha_flags = modes[ordinal] & !BORDER_SAMPLING;
            if group == 1 && alpha_flags != 0 {
                let alpha = name.replace("_image_", "_alpha_");
                if source.contains(&format!("fn {alpha}(")) {
                    let body = function_body(&source, &alpha);
                    let value = sampling_expression(alpha_flags);
                    replacements.push((body, format!("return {value};")));
                } else {
                    // Hand-authored programs use ordinary texture operations.
                    for (i, token) in tokens.iter().enumerate() {
                        if (token.0.starts_with("textureSample") || token.0 == "textureLoad")
                            && tokens.get(i + 1).is_some_and(|t| t.0 == "(")
                            && tokens.get(i + 2).is_some_and(|t| t.0 == name)
                        {
                            let close = closing(&tokens, i + 1, "(", ")");
                            let range = token.1..tokens[close].2;
                            replacements.push((
                                range.clone(),
                                format!("adv_texel_{ordinal}({})", &source[range]),
                            ));
                        }
                    }
                    let value = sampling_expression(alpha_flags);
                    replacements.push((source.len()..source.len(), format!("\nfn adv_texel_{ordinal}(value:vec4<f32>)->vec4<f32>{{return {value};}}\n")));
                }
            }
        }
    }
    replace(&mut source, replacements);
    pulling(&source, streams)
}

// Resource arguments to shared border helpers produce invalid SPIR-V in the
// native translator. Specialize the same filtering code for each bound image.
fn border_source(image: &str, suffix: &str) -> String {
    let mut source = gpu::BORDER_WGSL
        .replace("image: texture_2d<f32>, ", "")
        .replace("adv_border_texel(image, ", "adv_border_texel(")
        .replace("adv_border_level(image, ", "adv_border_level(");
    let edits = tokens(&source)
        .into_iter()
        .filter_map(|(token, start, end)| {
            if token == "image" {
                Some((start..end, image.to_owned()))
            } else if [
                "adv_address_texel",
                "adv_border_texel",
                "adv_border_level",
                "adv_border_sample",
            ]
            .contains(&token)
            {
                Some((start..end, format!("{token}{suffix}")))
            } else {
                None
            }
        })
        .collect();
    replace(&mut source, edits);
    source
}

fn parse(source: &str) -> Result<naga::Module, Error> {
    naga::front::wgsl::parse_str(source).map_err(|e| Error::Invalid(e.emit_to_string(source)))
}
// The wrapper edits only the validated vertex entry's header. Its body and
// the frontend's attribute unpack expressions are retained verbatim.
fn pulling(source: &str, streams: &[(u32, Vec<Attribute>, bool)]) -> Result<String, Error> {
    use naga::{Binding, BuiltIn, TypeInner};
    let module = parse(source)?;
    let entry = module
        .entry_points
        .iter()
        .find(|e| e.name == "vertex_main" && e.stage == naga::ShaderStage::Vertex)
        .ok_or_else(|| Error::Invalid("program has no vertex_main".into()))?;
    let fetch = |binding: &Binding| -> Result<String, Error> {
        match binding {
            Binding::BuiltIn(BuiltIn::VertexIndex) => Ok("adv_vertex_index".into()),
            Binding::BuiltIn(BuiltIn::InstanceIndex) => Ok("adv_instance_index".into()),
            Binding::Location { location, .. } => {
                for (n, (stride, attrs, instance)) in streams.iter().enumerate() {
                    if let Some(a) = attrs.iter().find(|a| a.location == *location) {
                        if !stride.is_multiple_of(4)
                            || !a.offset.is_multiple_of(4)
                            || (*stride != 0
                                && a.offset
                                    .checked_add(a.format.size())
                                    .is_none_or(|end| end > *stride))
                        {
                            return Err(Error::Invalid(
                                "vertex attribute outside stream stride".into(),
                            ));
                        }
                        return Ok(fetch(n, *stride, a, *instance));
                    }
                }
                Err(Error::Invalid(
                    "vertex input has no stream attribute".into(),
                ))
            }
            _ => Err(Error::Invalid("unsupported vertex builtin".into())),
        }
    };
    let mut arguments = Vec::new();
    for argument in &entry.function.arguments {
        if let Some(binding) = &argument.binding {
            arguments.push(fetch(binding)?);
        } else if let TypeInner::Struct { members, .. } = &module.types[argument.ty].inner {
            let values = members
                .iter()
                .map(|m| fetch(m.binding.as_ref().unwrap()))
                .collect::<Result<Vec<_>, _>>()?;
            arguments.push(format!(
                "{}({})",
                module.types[argument.ty].name.as_ref().unwrap(),
                values.join(",")
            ));
        } else {
            return Err(Error::Invalid("unbound vertex input".into()));
        }
    }
    let tokens = tokens(source);
    let function = tokens
        .windows(2)
        .position(|t| t[0].0 == "fn" && t[1].0 == "vertex_main")
        .unwrap();
    let open = function + 2;
    let close = closing(&tokens, open, "(", ")");
    let body = close + tokens[close..].iter().position(|t| t.0 == "{").unwrap();
    let mut result = source.to_owned();
    let mut edits = vec![(
        tokens[function + 1].1..tokens[function + 1].2,
        "adv_guest_vertex".into(),
    )];
    let vertex = tokens[..function]
        .windows(2)
        .rposition(|t| t[0].0 == "@" && t[1].0 == "vertex")
        .unwrap();
    edits.push((tokens[vertex].1..tokens[vertex + 1].2, String::new()));
    let mut at = open;
    while at < body {
        if tokens[at].0 == "@" {
            let end = if tokens.get(at + 2).is_some_and(|t| t.0 == "(") {
                closing(&tokens, at + 2, "(", ")")
            } else {
                at + 1
            };
            edits.push((tokens[at].1..tokens[end].2, String::new()));
            at = end + 1;
        } else {
            at += 1;
        }
    }
    let output = source[tokens[close].2..tokens[body].1].trim();
    replace(&mut result, edits);
    for n in 0..streams.len() {
        result.push_str(&format!(
            "\n@group(3) @binding({}) var<storage,read> adv_stream_{n}:array<u32>;\n",
            slot::STREAMS + n as u32
        ));
    }
    result.push_str(&format!("\n@vertex fn vertex_main(@builtin(vertex_index) adv_vertex_index:u32,@builtin(instance_index) adv_instance_index:u32) {output} {{ return adv_guest_vertex({}); }}\n", arguments.join(",")));
    Ok(result)
}
fn fetch(stream: usize, stride: u32, attribute: &Attribute, instance: bool) -> String {
    use AttributeFormat as A;
    let index = if instance {
        "adv_instance_index"
    } else {
        "adv_vertex_index"
    };
    let word = |n| {
        format!(
            "adv_stream_{stream}[{index}*{}u+{}u]",
            stride / 4,
            attribute.offset / 4 + n
        )
    };
    let floats = |n| {
        (0..n)
            .map(|i| format!("bitcast<f32>({})", word(i)))
            .collect::<Vec<_>>()
            .join(",")
    };
    match attribute.format {
        A::Float1 => format!("bitcast<f32>({})", word(0)),
        A::Float2 => format!("vec2<f32>({})", floats(2)),
        A::Float3 => format!("vec3<f32>({})", floats(3)),
        A::Float4 => format!("vec4<f32>({})", floats(4)),
        A::Bgra8Unorm | A::Unorm8x4 => format!("unpack4x8unorm({})", word(0)),
        A::Uint8x4 => format!(
            "vec4<u32>({w}&255u,({w}>>8u)&255u,({w}>>16u)&255u,{w}>>24u)",
            w = word(0)
        ),
        A::Sint16x2 | A::Sint16x4 => {
            let n = if attribute.format == A::Sint16x2 {
                2
            } else {
                4
            };
            let values = (0..n)
                .map(|i| {
                    if i % 2 == 0 {
                        format!("bitcast<i32>({}<<16u)>>16", word(i / 2))
                    } else {
                        format!("bitcast<i32>({})>>16", word(i / 2))
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("vec{n}<i32>({values})")
        }
        A::Snorm16x2 => format!("unpack2x16snorm({})", word(0)),
        A::Snorm16x4 => format!(
            "vec4<f32>(unpack2x16snorm({}),unpack2x16snorm({}))",
            word(0),
            word(1)
        ),
        A::Unorm16x2 => format!("unpack2x16unorm({})", word(0)),
        A::Unorm16x4 => format!(
            "vec4<f32>(unpack2x16unorm({}),unpack2x16unorm({}))",
            word(0),
            word(1)
        ),
        A::Float16x2 => format!("unpack2x16float({})", word(0)),
        A::Float16x4 => format!(
            "vec4<f32>(unpack2x16float({}),unpack2x16float({}))",
            word(0),
            word(1)
        ),
        A::Uint10x3 | A::Snorm10x3 => word(0),
    }
}
fn bindings(source: &str) -> Result<Vec<p::Binding>, Error> {
    use naga::{AddressSpace, TypeInner};
    let module = parse(source)?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::SHADER_FLOAT16_IN_FLOAT32,
    )
    .validate(&module)
    .map_err(|e| Error::Invalid(e.emit_to_string(source)))?;
    let mut bindings = Vec::new();
    for (handle, variable) in module.global_variables.iter() {
        let Some(binding) = &variable.binding else {
            continue;
        };
        let mut stages = p::Stages::empty();
        for (n, entry) in module.entry_points.iter().enumerate() {
            if !info.get_entry_point(n)[handle].is_empty() {
                stages |= match entry.stage {
                    naga::ShaderStage::Vertex => p::Stages::VERTEX,
                    naga::ShaderStage::Fragment => p::Stages::FRAGMENT,
                    _ => p::Stages::COMPUTE,
                };
            }
        }
        if stages.is_empty() {
            continue;
        }
        let (group, kind) = match variable.space {
            AddressSpace::Uniform => (0, p::BindingKind::UniformBuffer),
            AddressSpace::Storage { access } if !access.contains(naga::StorageAccess::STORE) => {
                (3, p::BindingKind::StorageBuffer { writable: false })
            }
            AddressSpace::Handle => match module.types[variable.ty].inner {
                TypeInner::Image {
                    dim: naga::ImageDimension::D2,
                    arrayed: false,
                    class:
                        naga::ImageClass::Sampled {
                            kind: naga::ScalarKind::Float,
                            multi: false,
                        },
                } => (
                    1,
                    p::BindingKind::SampledImage {
                        dimension: adv_gpu::resource::Dimension::D2,
                        depth: false,
                        multisampled: false,
                    },
                ),
                TypeInner::Sampler { comparison: false } => {
                    (2, p::BindingKind::Sampler { comparison: false })
                }
                _ => return Err(Error::Invalid("unsupported pipeline binding".into())),
            },
            _ => return Err(Error::Invalid("unsupported pipeline binding".into())),
        };
        if group != binding.group || binding.binding >= [2, 20, 20, 16][group as usize] {
            return Err(Error::Invalid(
                "pipeline binding is outside executor slots".into(),
            ));
        }
        bindings.push(p::Binding {
            slot: binding.binding,
            kind,
            stages,
        });
    }
    Ok(bindings)
}
fn replace(source: &mut String, mut edits: Vec<(std::ops::Range<usize>, String)>) {
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0.start));
    for (range, text) in edits {
        source.replace_range(range, &text);
    }
}
// Token offsets let header edits respect arbitrary whitespace and comments.
fn tokens(source: &str) -> Vec<(&str, usize, usize)> {
    let bytes = source.as_bytes();
    let mut result = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if source[at..].starts_with("//") {
            at = source[at..].find('\n').map_or(bytes.len(), |n| at + n);
            continue;
        }
        if source[at..].starts_with("/*") {
            let mut depth = 1;
            at += 2;
            while depth != 0 {
                if source[at..].starts_with("/*") {
                    depth += 1;
                    at += 2;
                } else if source[at..].starts_with("*/") {
                    depth -= 1;
                    at += 2;
                } else {
                    at += source[at..].chars().next().unwrap().len_utf8();
                }
            }
            continue;
        }
        let start = at;
        if bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_' {
            while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                at += 1;
            }
        } else {
            at += source[at..].chars().next().unwrap().len_utf8();
        }
        result.push((&source[start..at], start, at));
    }
    result
}
fn closing(tokens: &[(&str, usize, usize)], open: usize, left: &str, right: &str) -> usize {
    let mut depth = 0;
    for (i, token) in tokens.iter().enumerate().skip(open) {
        if token.0 == left {
            depth += 1;
        } else if token.0 == right {
            depth -= 1;
            if depth == 0 {
                return i;
            }
        }
    }
    unreachable!("validated shader delimiter")
}
fn function_body(source: &str, name: &str) -> std::ops::Range<usize> {
    let tokens = tokens(source);
    let start = tokens
        .windows(2)
        .position(|t| t[0].0 == "fn" && t[1].0 == name)
        .unwrap();
    let open = start + tokens[start..].iter().position(|t| t.0 == "{").unwrap();
    tokens[open].2..tokens[closing(&tokens, open, "{", "}")].1
}

#[cfg(test)]
mod tests {
    use super::super::resources::tests::{open, render_stream, sample, upload_chunk};
    use super::*;
    use gpu::{ConstantBlock, ConstantSnapshot, VertexBytes, VertexStream};

    const BGRA: &[(Format, gpu::AlphaMode)] = &[(Format::Bgra8Unorm, gpu::AlphaMode::Stored)];

    fn source(format: AttributeFormat) -> Arc<str> {
        format!(
            r#"
struct V {{ @builtin(position) position:vec4<f32>, @location(0) color:vec4<f32> }}
@vertex fn vertex_main(@builtin(vertex_index) n:u32, @location(0) a:{ty})->V {{
    let positions=array<vec2<f32>,3>(vec2<f32>(-1.0,-1.0),vec2<f32>(3.0,-1.0),vec2<f32>(-1.0,3.0));
    return V(vec4<f32>(positions[n],0.0,1.0),{value});
}}
@fragment fn fragment_main(v:V)->@location(0) vec4<f32> {{ return v.color; }}
"#,
            ty = format.wgsl_type(),
            value = format.unpack("a")
        )
        .into()
    }
    fn draw(format: AttributeFormat, bytes: Vec<u8>) -> ProgrammableDraw {
        ProgrammableDraw {
            instance_count: 1,
            program: Program::new(source(format), vec![]),
            streams: vec![VertexStream {
                instance: false,
                bytes: VertexBytes::from(bytes),
                stride: format.size(),
                attributes: vec![Attribute {
                    location: 0,
                    offset: 0,
                    format,
                }],
            }],
            indices: None,
            vertex_count: 3,
            vertex_constants: ConstantSnapshot::default(),
            pixel_constants: ConstantSnapshot::default(),
            textures: vec![],
            parameters: [[0; 4]; 40],
        }
    }
    // spec: GFX-INPUT-1, GFX-CACHE-8, GFX-METAL-1
    #[test]
    fn every_recipe_and_attribute_fetch_compiles_and_executes() {
        let Some((mut gpu, mut queue, consumer)) = open() else {
            return;
        };
        let image = gpu.image(1, 1).unwrap();
        gpu.upload(
            &image,
            gpu::Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            4,
            &[255; 4],
        )
        .unwrap();
        upload_chunk(&mut gpu, &mut queue, &consumer);
        assert_eq!(sample(&mut gpu, &mut queue, &image), [255; 4]);
        for filter in [gpu::Filter::Nearest, gpu::Filter::Linear] {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            gpu.execution
                .worker
                .inspect_pipelines(gpu.facade_id, move |pipelines, device| {
                    tx.send(
                        pipelines
                            .blit(device, filter, Format::Bgra8Unorm, 0)
                            .unwrap(),
                    )
                    .unwrap();
                });
            let pipeline = rx.recv().unwrap();
            let target = gpu.target_levels(1, 1, 1).unwrap();
            assert_eq!(
                super::super::resources::tests::render(
                    &mut gpu,
                    &mut queue,
                    &target.image,
                    &pipeline,
                    &image,
                    bytemuck::cast_slice(&[1u32, 1, 7, 0, 0, 0, 0, 0])
                ),
                [255; 4]
            );
        }
        use AttributeFormat as A;
        for (format, packed, expected) in [
            (
                A::Float1,
                bytemuck::cast_slice(&[0.25f32]).to_vec(),
                [0, 0, 64, 255],
            ),
            (
                A::Float2,
                bytemuck::cast_slice(&[0.25f32, 0.5]).to_vec(),
                [0, 128, 64, 255],
            ),
            (
                A::Float3,
                bytemuck::cast_slice(&[0.25f32, 0.5, 0.75]).to_vec(),
                [191, 128, 64, 255],
            ),
            (
                A::Float4,
                bytemuck::cast_slice(&[0.25f32, 0.5, 0.75, 1.0]).to_vec(),
                [191, 128, 64, 255],
            ),
            (A::Bgra8Unorm, vec![11, 22, 33, 44], [11, 22, 33, 44]),
            (A::Uint8x4, vec![0, 1, 0, 1], [0, 255, 0, 255]),
            (
                A::Sint16x2,
                bytemuck::cast_slice(&[1i16, 0]).to_vec(),
                [0, 0, 255, 255],
            ),
            (
                A::Sint16x4,
                bytemuck::cast_slice(&[-1i16, 0, 1, 1]).to_vec(),
                [255, 0, 0, 255],
            ),
            (A::Unorm8x4, vec![11, 22, 33, 44], [33, 22, 11, 44]),
            (
                A::Snorm16x2,
                bytemuck::cast_slice(&[16384i16, -16384]).to_vec(),
                [0, 0, 128, 255],
            ),
            (
                A::Snorm16x4,
                bytemuck::cast_slice(&[16384i16, -16384, 32767, 32767]).to_vec(),
                [255, 0, 128, 255],
            ),
            (
                A::Unorm16x2,
                bytemuck::cast_slice(&[16384u16, 32768]).to_vec(),
                [0, 128, 64, 255],
            ),
            (
                A::Unorm16x4,
                bytemuck::cast_slice(&[16384u16, 32768, 49152, 65535]).to_vec(),
                [191, 128, 64, 255],
            ),
            (
                A::Uint10x3,
                (1u32 << 10).to_le_bytes().to_vec(),
                [0, 255, 0, 255],
            ),
            (
                A::Snorm10x3,
                (512u32 | (255 << 10) | (511 << 20)).to_le_bytes().to_vec(),
                [255, 127, 0, 255],
            ),
            (
                A::Float16x2,
                bytemuck::cast_slice(&[0x3400u16, 0x3800]).to_vec(),
                [0, 128, 64, 255],
            ),
            (
                A::Float16x4,
                bytemuck::cast_slice(&[0x3400u16, 0x3800, 0x3a00, 0x3c00]).to_vec(),
                [191, 128, 64, 255],
            ),
        ] {
            let stride = format.size() + 8;
            let mut raw = vec![0; stride as usize * 3];
            raw[..4].fill(0xa5);
            raw[4..4 + packed.len()].copy_from_slice(&packed);
            // With an instance stream, all three vertices must fetch the first
            // attribute, including its nonzero offset and padded stride.
            let mut draw = draw(format, raw.clone());
            draw.streams[0].instance = true;
            draw.streams[0].stride = stride;
            draw.streams[0].attributes[0].offset = 4;
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let draw_clone = draw.clone();
            gpu.execution
                .worker
                .inspect_pipelines(gpu.facade_id, move |pipelines, device| {
                    let sampling: arrayvec::ArrayVec<_, 20> = draw_clone
                        .textures
                        .iter()
                        .map(program_sampling_flags)
                        .collect();
                    let p = pipelines
                        .programmable(
                            device,
                            &draw_clone,
                            &DrawState::new(1, 1),
                            BGRA,
                            None,
                            &sampling,
                        )
                        .unwrap();
                    tx.send(p).unwrap();
                });
            let pipeline = rx.recv().unwrap();
            let target = gpu.target_levels(1, 1, 1).unwrap();
            let result = render_stream(
                &mut gpu,
                &mut queue,
                &target.image,
                &pipeline,
                &[&image],
                [&[], &[0; 32]],
                &raw,
            );
            assert_eq!(result, expected, "{format:?}");
        }
    }
    // spec: GFX-COPY-1
    #[test]
    fn programmable_constants_border_helpers_and_per_slot_adapters_execute() {
        let Some((mut gpu, mut queue, consumer)) = open() else {
            return;
        };
        let alpha = gpu.texture(1, 1, 1, gpu::TexelFormat::A8).unwrap();
        let opaque = gpu.texture(1, 1, 1, gpu::TexelFormat::Bgrx8).unwrap();
        let rect = gpu::Rect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        };
        gpu.upload_alpha(&alpha, rect, 1, &[77]).unwrap();
        gpu.upload(&opaque, rect, 4, &[11, 22, 33, 0]).unwrap();
        upload_chunk(&mut gpu, &mut queue, &consumer);
        let mut source = String::from(
            r#"
struct ShaderConstants { f:array<vec4<f32>,256>, i:array<vec4<i32>,16>, b:array<vec4<i32>,16>, bump_matrix:array<vec4<f32>,8>, bump_luminance:array<vec4<f32>,8> }
struct DrawParameters { values:array<vec4<u32>,40> }
@group(0) @binding(0) var<uniform> vs_constants:ShaderConstants;
@group(0) @binding(1) var<uniform> ps_constants:ShaderConstants;
@group(0) @binding(2) var<uniform> draw_parameters:DrawParameters;
@group(1) @binding(0) var ps_image_0:texture_2d<f32>;
@group(1) @binding(1) var ps_sampler_0:sampler;
@group(1) @binding(2) var ps_image_1:texture_2d<f32>;
@group(1) @binding(3) var ps_sampler_1:sampler;
fn ps_alpha_0(value:vec4<f32>)->vec4<f32> { return value; }
fn ps_alpha_1(value:vec4<f32>)->vec4<f32> { return value; }
struct V { @builtin(position) position:vec4<f32>, @location(0) uv:vec2<f32> }
@vertex fn vertex_main(@location(0) position:vec4<f32>, @location(1) uv:vec2<f32>)->V {
    return V(position + vs_constants.f[0], uv + vec2<f32>(bitcast<f32>(draw_parameters.values[0].x)));
}
@fragment fn fragment_main(v:V)->@location(0) vec4<f32> {
    let a = ps_alpha_0(textureSample(ps_image_0,ps_sampler_0,v.uv));
    let c = ps_alpha_1(adv_border_sample(ps_image_1,v.uv,0.0,0u,0u,0u,0u));
    return vec4<f32>(c.rgb,a.a*c.a) * ps_constants.f[0];
}
"#,
        );
        source.push_str(gpu::BORDER_WGSL);
        let vertices = [
            gpu::Vertex {
                position: [-1., -1., 0., 1.],
                color: [1.; 4],
                uv: [0., 1.],
            },
            gpu::Vertex {
                position: [3., -1., 0., 1.],
                color: [1.; 4],
                uv: [2., 1.],
            },
            gpu::Vertex {
                position: [-1., 3., 0., 1.],
                color: [1.; 4],
                uv: [0., -1.],
            },
        ];
        let raw = bytemuck::cast_slice(&vertices);
        let mut draw = draw(AttributeFormat::Float4, raw.to_vec());
        draw.program = Program::new(source.into(), vec![false, false]);
        draw.streams[0].stride = 40;
        draw.streams[0].attributes = vec![
            Attribute {
                location: 0,
                offset: 0,
                format: AttributeFormat::Float4,
            },
            Attribute {
                location: 1,
                offset: 32,
                format: AttributeFormat::Float2,
            },
        ];
        let state = DrawState::new(1, 1);
        draw.textures = vec![
            gpu::ProgramTexture {
                image: Some(alpha.clone()),
                sampler: state.sampler,
            },
            gpu::ProgramTexture {
                image: Some(opaque.clone()),
                sampler: state.sampler,
            },
        ];
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let draw_clone = draw.clone();
        gpu.execution
            .worker
            .inspect_pipelines(gpu.facade_id, move |pipelines, device| {
                let sampling: arrayvec::ArrayVec<_, 20> = draw_clone
                    .textures
                    .iter()
                    .map(program_sampling_flags)
                    .collect();
                let p = pipelines
                    .programmable(device, &draw_clone, &state, BGRA, None, &sampling)
                    .unwrap();
                tx.send(p).unwrap();
            });
        let pipeline = rx.recv().unwrap();
        let target = gpu.target_levels(1, 1, 1).unwrap();
        let mut vertex = bytemuck::bytes_of(&ConstantBlock::default()).to_vec();
        vertex.extend_from_slice(bytemuck::bytes_of(&draw.parameters));
        let mut pixel = ConstantBlock::default();
        pixel.floats[0] = [1.; 4];
        assert_eq!(
            render_stream(
                &mut gpu,
                &mut queue,
                &target.image,
                &pipeline,
                &[&alpha, &opaque],
                [&vertex, bytemuck::bytes_of(&pixel)],
                raw
            ),
            [11, 22, 33, 77]
        );
    }

    #[test]
    fn border_filtering_is_compiled_only_for_border_samplers() {
        let mut source = String::from(
            r#"
struct DrawParameters { values:array<vec4<u32>,40> }
@group(0) @binding(2) var<uniform> draw_parameters:DrawParameters;
@group(1) @binding(0) var ps_image_0:texture_2d<f32>;
@group(1) @binding(1) var ps_sampler_0:sampler;
fn ps_sample_0(coord:vec4<f32>)->vec4<f32> {
let config=draw_parameters.values[16];
if (config.x&3u)!=0u {return adv_border_sample(ps_image_0,coord.xy,0.0,config.x,config.y,config.z,config.w);}
return textureSample(ps_image_0,ps_sampler_0,coord.xy);}
struct V { @builtin(position) position:vec4<f32>, @location(0) uv:vec2<f32> }
@vertex fn vertex_main(@location(0) position:vec4<f32>)->V { return V(position, position.xy); }
@fragment fn fragment_main(v:V)->@location(0) vec4<f32> { return ps_sample_0(vec4<f32>(v.uv,0.0,0.0)); }
"#,
        );
        source.push_str(gpu::BORDER_WGSL);
        let streams = [(
            16,
            vec![Attribute {
                location: 0,
                offset: 0,
                format: AttributeFormat::Float4,
            }],
            false,
        )];
        let guard = "(config.x&3u)!=0u";
        let plain = program_source(&source, &[false], &[0], &streams).unwrap();
        assert!(!plain.contains(guard));
        let border = program_source(&source, &[false], &[BORDER_SAMPLING], &streams).unwrap();
        assert!(border.contains(guard));
    }

    // spec: GFX-CACHE-7, GFX-CACHE-10
    #[test]
    fn dual_output_draw_reuses_its_predicted_pipeline() {
        let Some((mut gpu, _queue, _consumer)) = open() else {
            return;
        };
        let target = gpu
            .target(1, 1, false)
            .unwrap()
            .with_extra_colors([gpu.target(1, 1, false).unwrap().image])
            .unwrap();
        let mut draw = draw(AttributeFormat::Float4, vec![0; 48]);
        let source = r#"
@vertex fn vertex_main(@location(0) pos:vec4<f32>) -> @builtin(position) vec4<f32> { return pos; }
struct Colors { @location(0) a:vec4<f32>, @location(1) b:vec4<f32> }
@fragment fn fragment_main() -> Colors { return Colors(vec4<f32>(1.), vec4<f32>(0.)); }
"#;
        let state = DrawState::new(1, 1);
        let textures = std::array::from_fn(|_| None);
        let compiler = gpu.compile_handle(Some((&target, &state, &textures)), &draw.streams);
        draw.program = compiler
            .prepare_program(Program::new(source.into(), vec![]), &[])
            .unwrap();
        gpu.draw_programmable(&target, &draw, &state).unwrap();
        let stats = gpu.stats();
        assert_eq!(stats.anticipated_pipeline_draws, 1);
        assert_eq!(stats.prebuild_misses, 0);
        assert_eq!(gpu.pipeline_jobs.lock().unwrap().len(), 1);
    }

    // spec: GFX-CACHE-7, GFX-CACHE-8, GFX-CACHE-10
    #[test]
    fn a_different_draw_compiles_only_its_recipe_and_does_not_archive_the_prediction() {
        let Some((mut gpu, _queue, _consumer)) = open() else {
            return;
        };
        let directory =
            std::env::temp_dir().join(format!("adv-anticipated-cache-{}", std::process::id()));
        gpu.set_pipeline_cache_directory(Some(&directory));
        let target = gpu.target(1, 1, false).unwrap();
        let mut draw = draw(AttributeFormat::Float4, vec![0; 48]);
        let mut state = DrawState::new(1, 1);
        let textures = std::array::from_fn(|_| {
            Some(gpu::ProgramTexture {
                image: None,
                sampler: state.sampler,
            })
        });
        let compiler = gpu.compile_handle(Some((&target, &state, &textures)), &draw.streams);
        let program = draw.program.clone();
        draw.program = std::thread::spawn(move || compiler.prepare_program(program, &[]).unwrap())
            .join()
            .unwrap();
        let anticipated = gpu
            .pipeline_jobs
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .0
            .clone();
        anticipated.resolve().as_ref().unwrap().as_ref().unwrap();
        assert_eq!(gpu.pipeline_jobs.lock().unwrap().len(), 1);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        gpu.execution
            .worker
            .inspect_pipelines(gpu.facade_id, move |p, _| {
                tx.send(p.archive_info().unwrap()).unwrap();
            });
        assert_eq!(rx.recv().unwrap().2, 0);
        state.color_write = 1;
        gpu.draw_programmable(&target, &draw, &state).unwrap();
        assert_eq!(gpu.stats().anticipated_pipeline_draws, 0);
        assert_eq!(gpu.stats().prebuild_misses, 1);
        let jobs = gpu.pipeline_jobs.lock().unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(
            jobs.values().filter(|(_, size, _)| size.is_some()).count(),
            1
        );
        drop(jobs);
        gpu.flush_pipeline_cache().unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        gpu.execution
            .worker
            .inspect_pipelines(gpu.facade_id, move |p, _| {
                tx.send(p.archive_info().unwrap()).unwrap();
            });
        let (path, identity, _) = rx.recv().unwrap();
        let (recipes, _) = load_archive(&path, &identity).unwrap();
        assert_eq!(recipes.len(), 1);
        assert_eq!(recipes[0].raster.color_write, 1);
        gpu.set_pipeline_cache_directory(None);
        std::fs::remove_dir_all(directory).unwrap();
    }

    // spec: GFX-CACHE-7, GFX-CACHE-8, GFX-CACHE-9, GFX-CACHE-10
    #[test]
    fn archives_round_trip_share_demand_and_discard_corruption() {
        let Some((mut gpu, mut queue, consumer)) = open() else {
            return;
        };
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "adv-native-cache-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        gpu.set_pipeline_cache_directory(Some(&directory));
        let image = gpu.image(1, 1).unwrap();
        gpu.upload(
            &image,
            gpu::Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            4,
            &[11, 22, 33, 44],
        )
        .unwrap();
        upload_chunk(&mut gpu, &mut queue, &consumer);
        assert_eq!(sample(&mut gpu, &mut queue, &image), [11, 22, 33, 44]);
        let draw = draw(AttributeFormat::Float4, vec![0; 48]);
        gpu.execution
            .worker
            .inspect_pipelines(gpu.facade_id, move |pipelines, device| {
                let sampling: arrayvec::ArrayVec<_, 20> =
                    draw.textures.iter().map(program_sampling_flags).collect();
                pipelines
                    .programmable(device, &draw, &DrawState::new(1, 1), BGRA, None, &sampling)
                    .unwrap();
            });
        gpu.flush_pipeline_cache().unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        gpu.execution
            .worker
            .inspect_pipelines(gpu.facade_id, move |p, _| {
                let store = p.store.as_ref().unwrap();
                tx.send((
                    store.path.clone(),
                    store.identity.clone(),
                    store.recipes.clone(),
                ))
                .unwrap();
            });
        let (path, identity, saved_recipes) = rx.recv().unwrap();
        let (loaded, driver) = load_archive(&path, &identity).unwrap();
        let expected_meta = serde_json::to_vec(&Disk {
            version: ARCHIVE_VERSION,
            identity: identity.clone(),
            recipes: loaded.clone(),
        })
        .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            (ARCHIVE_HEADER + expected_meta.len() + driver.len()) as u64
        );
        assert_eq!(loaded.len(), 2);
        assert_eq!(gpu.stats().persisted_pipelines, loaded.len() as u64);
        assert!(load_archive(&path, "another driver").is_none());
        let mut warmed = Pipelines::default();
        warmed.open(&gpu.device, Some(&directory));
        assert_eq!(warmed.jobs.lock().unwrap().len(), 2);
        let task = warmed
            .jobs
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .0
            .clone();
        let background = task.clone();
        let worker = std::thread::spawn(move || {
            background.resolve().as_ref().unwrap().as_ref().unwrap();
        });
        warmed
            .fixed(&gpu.device, &DrawState::new(1, 1), BGRA, None, 0)
            .unwrap();
        worker.join().unwrap();
        assert!(task.ready().unwrap().as_ref().unwrap().is_ok());
        assert_eq!(warmed.hits, 1);
        warmed.flush().unwrap();
        drop(warmed);
        let mut bytes = std::fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&path, bytes).unwrap();
        assert!(load_archive(&path, &identity).is_none());
        let mut malformed = saved_recipes;
        let program = malformed
            .iter_mut()
            .find(|r| matches!(r.kind, Kind::Program { .. }))
            .unwrap();
        let mut bordered = (**program).clone();
        if let Kind::Program { modes, .. } = &mut bordered.kind {
            modes.fill(3 | BORDER_SAMPLING);
        }
        assert!(
            valid_recipe(&bordered),
            "border sampling survives the archive"
        );
        let Kind::Program { source, .. } = &mut Arc::make_mut(program).kind else {
            unreachable!()
        };
        *source = "invalid WGSL".into();
        // Keep a valid driver blob and checksum while corrupting a recipe.
        let disk = Disk {
            version: ARCHIVE_VERSION,
            identity: identity.clone(),
            recipes: malformed,
        };
        let meta = serde_json::to_vec(&disk).unwrap();
        let meta_len = (meta.len() as u32).to_le_bytes();
        let body = [meta_len.as_slice(), &meta, &driver].concat();
        let checksum = Sha256::digest(&body);
        std::fs::write(
            &path,
            [MAGIC.as_slice(), checksum.as_slice(), &body].concat(),
        )
        .unwrap();
        assert!(load_archive(&path, &identity).is_none());
        // Legacy version-2 JSON archives are rejected cleanly.
        let legacy = serde_json::to_vec(&serde_json::json!({
            "version": 2,
            "identity": identity,
            "recipes": [],
            "driver": [1, 2, 3],
        }))
        .unwrap();
        let checksum = Sha256::digest(&legacy);
        std::fs::write(
            &path,
            [MAGIC.as_slice(), checksum.as_slice(), &legacy].concat(),
        )
        .unwrap();
        assert!(load_archive(&path, &identity).is_none());
        let mut rejected = Pipelines::default();
        rejected.open(&gpu.device, Some(&directory));
        assert_eq!(rejected.discarded, 1);
        assert!(rejected.jobs.lock().unwrap().is_empty());
        rejected
            .fixed(&gpu.device, &DrawState::new(1, 1), BGRA, None, 0)
            .unwrap();
        rejected.flush().unwrap();
        drop(rejected);
        gpu.set_pipeline_cache_directory(None);
        std::fs::remove_dir_all(directory).unwrap();
    }

    // spec: GFX-CACHE-1
    #[test]
    fn pipeline_cache_evicts_least_recently_used_entry_at_capacity() {
        let mut cache: LruCache<usize, usize> = LruCache::default();
        for id in 0..MAX_PIPELINES {
            assert!(cache.insert(id, id).is_none());
        }
        assert_eq!(cache.len(), MAX_PIPELINES);
        // Touch the oldest entry so it stays resident while entry 1 becomes LRU.
        assert_eq!(cache.get(&0), Some(&0));
        let evicted = cache.insert(MAX_PIPELINES, MAX_PIPELINES);
        assert_eq!(evicted, Some((1, 1)));
        assert_eq!(cache.len(), MAX_PIPELINES);
        assert!(cache.contains_key(&0));
        assert!(!cache.contains_key(&1));
        assert!(cache.contains_key(&MAX_PIPELINES));
    }

    // spec: GFX-CACHE-1
    #[test]
    fn lru_eviction_releases_evicted_pipeline_jobs_and_handles() {
        let Some((gpu, _queue, _consumer)) = open() else {
            return;
        };
        let mut pipelines = Pipelines::with_capacity(2);
        let state_for = |mask: u8| {
            let mut state = DrawState::new(1, 1);
            state.color_write = mask;
            state
        };
        drop(
            pipelines
                .fixed(&gpu.device, &state_for(1), BGRA, None, 0)
                .unwrap(),
        );
        drop(
            pipelines
                .fixed(&gpu.device, &state_for(2), BGRA, None, 0)
                .unwrap(),
        );
        // Touch mask 1 so mask 2 becomes the least recently used entry.
        drop(
            pipelines
                .fixed(&gpu.device, &state_for(1), BGRA, None, 0)
                .unwrap(),
        );
        assert_eq!(pipelines.cache_hits, 1);
        assert_eq!(pipelines.misses, 2);

        // Inserting a third variant evicts mask 2 from both `entries` and `jobs`.
        drop(
            pipelines
                .fixed(&gpu.device, &state_for(4), BGRA, None, 0)
                .unwrap(),
        );
        assert_eq!(pipelines.entries.len(), 2);
        assert_eq!(pipelines.jobs.lock().unwrap().len(), 2);
        assert_eq!(pipelines.misses, 3);

        // Mask 1 still hits; requesting evicted mask 2 must recompile instead of
        // finding a lingering job or entry.
        drop(
            pipelines
                .fixed(&gpu.device, &state_for(1), BGRA, None, 0)
                .unwrap(),
        );
        assert_eq!(pipelines.cache_hits, 2);
        drop(
            pipelines
                .fixed(&gpu.device, &state_for(2), BGRA, None, 0)
                .unwrap(),
        );
        assert_eq!(pipelines.misses, 4);
        assert_eq!(pipelines.entries.len(), 2);
        assert_eq!(pipelines.jobs.lock().unwrap().len(), 2);
    }

    // spec: GFX-CACHE-8, GFX-CACHE-9
    #[test]
    fn periodic_archive_saves_debounce_and_coalesce_while_flush_bypasses() {
        let mut state = ArchiveSaverState::default();
        let path = PathBuf::from("debounced.native");
        let cache = Arc::new(p::PipelineCache::load(&[]));
        let recipe = |color_write: u8| {
            let mut draw_state = DrawState::new(1, 1);
            draw_state.color_write = color_write;
            Recipe {
                kind: Kind::Fixed(0),
                raster: Raster::new(&draw_state, std::iter::once(gpu::AlphaMode::Stored)),
                colors: vec![format_code(Format::Bgra8Unorm)],
                color_outputs: 1,
                depth: None,
            }
        };
        let t0 = Instant::now();
        state.schedule(
            SaveRequest {
                path: path.clone(),
                identity: "id".into(),
                recipes: VecDeque::from([Arc::new(recipe(1))]),
                cache: cache.clone(),
                persisted: Arc::new(AtomicU64::new(0)),
            },
            t0 + ARCHIVE_SAVE_DEBOUNCE,
        );
        let half = ARCHIVE_SAVE_DEBOUNCE / 2;
        assert_eq!(state.take_ready(t0 + half).err(), Some(Some(half)));
        // A burst update coalesces into one pending save and resets the quiet window.
        state.schedule(
            SaveRequest {
                path: path.clone(),
                identity: "id".into(),
                recipes: VecDeque::from([Arc::new(recipe(1)), Arc::new(recipe(2))]),
                cache,
                persisted: Arc::new(AtomicU64::new(0)),
            },
            t0 + half + ARCHIVE_SAVE_DEBOUNCE,
        );
        assert_eq!(
            state.take_ready(t0 + ARCHIVE_SAVE_DEBOUNCE).err(),
            Some(Some(half))
        );
        let ready = state
            .take_ready(t0 + half + ARCHIVE_SAVE_DEBOUNCE)
            .expect("coalesced save should become ready after quiet period");
        assert_eq!(ready.recipes.len(), 2);
        assert_eq!(state.writing.as_deref(), Some(path.as_path()));
        assert!(state.pending.is_empty());

        let Some((gpu, _queue, _consumer)) = open() else {
            return;
        };
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let directory = std::env::temp_dir().join(format!(
            "adv-debounce-cache-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut pipelines = Pipelines::default();
        pipelines.open(&gpu.device, Some(&directory));
        let (archive_path, identity, _) = pipelines.archive_info().unwrap();
        for mask in [1u8, 2u8] {
            let mut draw_state = DrawState::new(1, 1);
            draw_state.color_write = mask;
            pipelines
                .fixed(&gpu.device, &draw_state, BGRA, None, 0)
                .unwrap();
        }
        // Periodic saves remain queued behind the debounce window during the burst.
        assert!(
            archive_saver()
                .0
                .lock()
                .unwrap()
                .pending
                .contains_key(&archive_path)
        );
        assert!(!archive_path.exists());

        // `flush()` cancels the debounced entry and persists synchronously right away.
        let started = Instant::now();
        pipelines.flush().unwrap();
        assert!(started.elapsed() < ARCHIVE_SAVE_DEBOUNCE);
        assert!(
            !archive_saver()
                .0
                .lock()
                .unwrap()
                .pending
                .contains_key(&archive_path)
        );
        assert_eq!(pipelines.stats().persisted_pipelines, 2);
        let (loaded, _) = load_archive(&archive_path, &identity).unwrap();
        assert_eq!(loaded.len(), 2);
        drop(pipelines);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
