//! A validated single-stream fixed draw caches the state that does not depend
//! on guest vertices. Uncached and retained draws still use general preparation.
//! One walk captures bytes, feeds the same xxh3 stream digest and records the
//! projected positions and texture coordinates used by damage analysis.
use super::*;
use adv_device::gpu::{AttributeFormat, ImageId, Topology};
use adv_device::surface::Rect;
use smallvec::SmallVec;
use std::collections::hash_map::Entry;
use std::hash::Hash;
use std::ops::Range;
use xxhash_rust::xxh3::Xxh3;

#[derive(PartialEq, Eq, Hash)]
struct Key {
    request: (i32, u32, u32),
    state: u128,
    attachments: (Option<Id>, Option<Id>, key::TargetKey),
    texture: Option<(Id, ImageId, u8, u32)>,
    samples: SmallVec<[Content; 4]>,
}

pub(super) struct Input {
    key: Key,
    target: Target,
    address: u64,
    available: u32,
    vertices: u32,
}

struct Cached {
    prepared: key::Prepared,
    prefix: Xxh3,
    suffix: Vec<u8>,
    bytes: u32,
    position: usize,
    uv: Option<(usize, usize)>,
    source: Option<Content>,
}

const MAX_STATES: usize = 2048;
const MAX_ENTRY_BYTES: usize = 64 * 1024;
const MAX_GENERATION_BYTES: usize = 8 * 1024 * 1024;

struct Slot<V> {
    value: V,
    bytes: usize,
}

struct GenerationalCache<K, V> {
    states: HashMap<K, Slot<V>>,
    previous: HashMap<K, Slot<V>>,
    states_bytes: usize,
    previous_bytes: usize,
    max_states: usize,
    max_generation_bytes: usize,
}

impl<K, V> Default for GenerationalCache<K, V> {
    fn default() -> Self {
        Self::with_limits(MAX_STATES, MAX_GENERATION_BYTES)
    }
}

impl<K, V> GenerationalCache<K, V> {
    fn with_limits(max_states: usize, max_generation_bytes: usize) -> Self {
        Self {
            states: HashMap::default(),
            previous: HashMap::default(),
            states_bytes: 0,
            previous_bytes: 0,
            max_states,
            max_generation_bytes,
        }
    }

    fn clear(&mut self) {
        self.states.clear();
        self.previous.clear();
        self.states_bytes = 0;
        self.previous_bytes = 0;
    }

    fn rotate(&mut self) {
        std::mem::swap(&mut self.previous, &mut self.states);
        self.previous_bytes = self.states_bytes;
        self.states.clear();
        self.states_bytes = 0;
    }
}

impl<K: Eq + Hash, V> GenerationalCache<K, V> {
    fn get_current<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
    {
        self.states.get(key).map(|slot| &slot.value)
    }

    fn promote<Q: Eq + Hash + ?Sized>(&mut self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
    {
        if self.previous.is_empty() {
            return None;
        }
        let (k, slot) = self.previous.remove_entry(key)?;
        self.previous_bytes -= slot.bytes;
        if self.states.len() >= self.max_states
            || self.states_bytes.saturating_add(slot.bytes) > self.max_generation_bytes
        {
            self.rotate();
        }
        self.states_bytes += slot.bytes;
        Some(&self.states.entry(k).or_insert(slot).value)
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) -> bool {
        if self.max_states == 0 || bytes > self.max_generation_bytes {
            return false;
        }
        if !self.previous.is_empty()
            && let Some(old) = self.previous.remove(&key)
        {
            self.previous_bytes -= old.bytes;
        }
        let len = self.states.len();
        match self.states.entry(key) {
            Entry::Occupied(mut entry) => {
                let next = self.states_bytes - entry.get().bytes + bytes;
                if next <= self.max_generation_bytes {
                    self.states_bytes = next;
                    entry.insert(Slot { value, bytes });
                    return true;
                }
                let (key, old) = entry.remove_entry();
                self.states_bytes -= old.bytes;
                self.rotate();
                self.states_bytes = bytes;
                self.states.insert(key, Slot { value, bytes });
                true
            }
            Entry::Vacant(entry) => {
                if len < self.max_states
                    && self.states_bytes.saturating_add(bytes) <= self.max_generation_bytes
                {
                    self.states_bytes += bytes;
                    entry.insert(Slot { value, bytes });
                    return true;
                }
                let key = entry.into_key();
                self.rotate();
                self.states_bytes = bytes;
                self.states.insert(key, Slot { value, bytes });
                true
            }
        }
    }
}

/// Index order survives changes to vertex positions, constants and targets.
/// A digest indexes the bytes, which are verified before reuse.
#[derive(Default)]
pub(in crate::d3d9) struct IndexCache {
    narrow: Orders,
    wide: Orders,
}

#[derive(Default)]
struct Orders {
    table: GenerationalCache<u128, (Box<[u8]>, buffers::Indices)>,
    missed: bool,
    reused: bool,
    cold_frame: bool,
    rest: u8,
    skip: u8,
}

impl IndexCache {
    /// Allow two consecutive frames to demonstrate reuse. Streams of unique
    /// orders then skip hashing and retention for progressively longer runs.
    pub(super) fn finish(&mut self) {
        for orders in [&mut self.narrow, &mut self.wide] {
            if orders.skip != 0 {
                orders.skip -= 1;
            } else if orders.reused {
                orders.rest = 0;
                orders.cold_frame = false;
            } else if orders.missed {
                if orders.cold_frame {
                    orders.table.clear();
                    orders.rest = (orders.rest * 2).clamp(1, 64);
                    orders.skip = orders.rest;
                }
                orders.cold_frame = !orders.cold_frame;
            }
            orders.missed = false;
            orders.reused = false;
        }
    }

    pub(in crate::d3d9) fn capture(
        &mut self,
        raw: &[u8],
        width: usize,
        decode: impl FnOnce() -> buffers::Indices,
    ) -> buffers::Indices {
        let bytes = raw.len() + raw.len() / width * 4;
        if bytes > MAX_ENTRY_BYTES {
            return decode();
        }
        let orders = if width == 2 {
            &mut self.narrow
        } else {
            &mut self.wide
        };
        if orders.skip != 0 {
            return decode();
        }
        let key = xxhash_rust::xxh3::xxh3_128(raw);
        let table = &mut orders.table;
        if let Some(hit) = table
            .get_current(&key)
            .filter(|(saved, _)| saved.as_ref() == raw)
            .map(|(_, indices)| indices.clone())
            .or_else(|| {
                table
                    .promote(&key)
                    .filter(|(saved, _)| saved.as_ref() == raw)
                    .map(|(_, indices)| indices.clone())
            })
        {
            orders.reused = true;
            return hit;
        }
        orders.missed = true;
        let indices = decode();
        table.insert(key, (raw.into(), indices.clone()), bytes);
        indices
    }
}

#[derive(Default)]
pub(super) struct Cache(GenerationalCache<Key, Cached>);

impl Cache {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    fn get_current(&self, key: &Key) -> Option<&Cached> {
        self.0.get_current(key)
    }

    fn promote(&mut self, key: &Key) -> Option<&Cached> {
        self.0.promote(key)
    }

    fn insert(&mut self, key: Key, value: Cached, bytes: usize) {
        self.0.insert(key, value, bytes);
    }
}

fn base_retained_bytes(p: &key::Prepared, program: &adv_device::gpu::ProgrammableDraw) -> usize {
    let constants: usize = program
        .constant_ranges()
        .map(|(_, bytes)| bytes.len())
        .sum();
    let indices = program
        .indices
        .as_ref()
        .map_or(0, |indices| std::mem::size_of_val(indices.as_slice()));
    let attributes = std::mem::size_of_val(program.streams[0].attributes.as_slice());
    let textures = std::mem::size_of_val(program.textures.as_slice());
    let hazards =
        std::mem::size_of_val(p.reads.as_slice()) + std::mem::size_of_val(p.writes.as_slice());
    std::mem::size_of::<Key>()
        + std::mem::size_of::<Cached>()
        + constants
        + indices
        + attributes
        + textures
        + hazards
}

/// The fast key describes at most one sampled image, in slot zero.
/// Bindings outside the effective fixed cascade stay invisible to it.
pub(super) fn eligible(hot: &HotDevice) -> bool {
    hot.shaders.vertex.is_none()
        && hot.shaders.pixel.is_none()
        && !(hot.shaders.textures[1].is_some() && hot.stages().samples(1))
}

pub(super) fn input(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    owner: Id,
    request: (i32, u32, reuse::Mode),
    up: Option<u64>,
) -> Option<Input> {
    let (kind, count, mode) = request;
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, owner) else {
        return None;
    };
    #[cfg(test)]
    if d.frame.general_draws {
        return None;
    }
    if d.needs_reset
        || d.gpu_lost
        || d.secondary_render_target.is_some()
        || d.frame.active.is_some()
        || trace::capturing()
        || !matches!(kind, 1 | 4..=6)
    {
        return None;
    }
    let hot = d.hot.borrow();
    if !hot.scene || !eligible(&hot) {
        return None;
    }
    let (stride, address, available) = match mode {
        reuse::Mode::Up(stride) => (stride, up.unwrap(), u32::MAX),
        reuse::Mode::Bound(start) => {
            let stream = hot.buffers.streams[0];
            let Payload::Buffer(buffer) =
                com(env).get_identity(&env.services.objects, stream.buffer?)?
            else {
                return None;
            };
            if buffer.locks != 0 {
                return None;
            }
            let offset = start
                .checked_mul(stream.stride)?
                .checked_add(stream.offset)?;
            (
                stream.stride,
                buffer.storage.checked_add(u64::from(offset))?,
                buffer.len.checked_sub(offset)?,
            )
        }
        reuse::Mode::Indexed(_) | reuse::Mode::IndexedUp(_, _) => return None,
    };
    if stride == 0 || stride > 2048 || !stride.is_multiple_of(4) {
        return None;
    }
    let texture = if let Some(id) = hot.texture.filter(|_| hot.stages().samples(0)) {
        let Payload::Resource(resource) = com(env).get_identity(&env.services.objects, id)? else {
            return None;
        };
        if resources::sampling_blocked(env, resource) {
            return None;
        }
        let image = (env.ext.get::<State>().provider.target)(env.ext, resource.surface?)?.image;
        Some((id, image.id(), image.alpha_mode() as u8, resource.lod))
    } else {
        None
    };
    let mut target = targets::draw_target_of(env, d).ok()?;
    let needs_depth = hot.fixed.render[&7] != 0 || hot.fixed.render[&52] != 0;
    let attachments_head = (d.render_target.or(d.chain.back_buffer), d.depth_stencil);
    let binding_ok = key::binding_matches(d);
    let (state, hashed) = {
        drop(hot);
        draw_state_identity_of(env, d)
    };
    let cached_samples = binding_ok
        .then(|| d.frame.binding_cache.as_ref().map(|b| &b.samples))
        .flatten()
        .map(|s| (s.len() <= 4).then(|| SmallVec::from_slice(s)));
    if needs_depth {
        target = depth::attach(env, pointer, target).ok()?;
    }
    let attachments = (
        attachments_head.0,
        attachments_head.1,
        key::target_key(&target),
    );
    if hashed {
        env.ext.get_mut::<State>().frames.draw_key_hashes += 1;
    }
    let samples = match cached_samples {
        Some(Some(samples)) => samples,
        Some(None) => return None,
        None => {
            key::bind(env, owner).ok()?;
            let samples = &frame(env, owner).binding_cache.as_ref()?.samples;
            if samples.len() > 4 {
                return None;
            }
            SmallVec::from_slice(samples)
        }
    };
    Some(Input {
        key: Key {
            request: (kind, count, stride),
            state,
            attachments,
            texture,
            samples,
        },
        target,
        address,
        available,
        vertices: fixed::primitive_length(kind, count).ok()?,
    })
}

pub(super) fn remember(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    pointer: u32,
    input: Input,
    p: &key::Prepared,
) {
    if p.skipped_placement || p.reads.len() > 4 {
        return;
    }
    let Operation::Draw(draw) = &p.operation else {
        return;
    };
    let (Some(fixed), Some(program)) = (&draw.fixed_vertex, &draw.programmable) else {
        return;
    };
    let [stream] = program.streams.as_slice() else {
        return;
    };
    if stream.instance
        || program.instance_count != 1
        || stream.stride != input.key.request.2
        || program.parameters[2][3] != 0
        || program.vertex_count != input.vertices
        || stream.bytes.content_key().is_none()
        || fixed.point_scale.is_some()
    {
        return;
    }
    // The cache only takes layouts whose complete fixed input is on stream zero.
    let Ok(layout) = fixed::layout(env, pointer) else {
        return;
    };
    if layout.streams[0] != 0
        || layout.color.is_some() && layout.streams[1] != 0
        || layout.normal.is_some_and(|(s, _)| s != 0)
        || layout.specular.is_some_and(|(s, _)| s != 0)
        || layout.texcoords.iter().flatten().any(|&(s, _, _)| s != 0)
    {
        return;
    }
    let position = layout.position as usize;
    let uv = stream
        .attributes
        .iter()
        .find(|a| a.location == 2)
        .map(|a| (a.offset as usize, (a.format.size() as usize / 4).min(2)));
    let samples_supported = stream.attributes.iter().all(|a| {
        matches!(
            a.format,
            AttributeFormat::Float1
                | AttributeFormat::Float2
                | AttributeFormat::Float3
                | AttributeFormat::Float4
                | AttributeFormat::Bgra8Unorm
        )
    });
    let source = input
        .key
        .texture
        .filter(|_| {
            samples_supported
                && matches!(
                    draw.state.topology,
                    Topology::Triangles | Topology::TriangleStrip
                )
        })
        .map(|(id, ..)| key::content(env, id, Some(0), 0));
    let base_bytes = base_retained_bytes(p, program);
    let index_bytes = program
        .indices
        .as_ref()
        .map_or(0, |indices| std::mem::size_of_val(indices.as_slice()));
    // Reject oversized payloads (such as large expanded triangle fans) before
    // building the serialized suffix or cloning the prepared draw.
    if base_bytes.saturating_add(index_bytes) > MAX_ENTRY_BYTES {
        return;
    }
    let prefix = key::fixed_prefix(draw, &p.writes);
    let suffix = key::fixed_suffix(draw);
    let retained_bytes = base_bytes.saturating_add(suffix.len());
    if retained_bytes > MAX_ENTRY_BYTES {
        return;
    }
    let bytes = stream.bytes.len() as u32;
    let mut prepared = p.clone();
    prepared.samples.clear();
    let Operation::Draw(draw) = &mut prepared.operation else {
        unreachable!()
    };
    Arc::make_mut(draw.programmable.as_mut().unwrap()).streams[0].bytes = Default::default();
    frame(env, owner).fast.insert(
        input.key,
        Cached {
            prepared,
            prefix,
            suffix,
            bytes,
            position,
            uv,
            source,
        },
        retained_bytes,
    );
}

pub(super) fn capture(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    input: &Input,
) -> Option<(key::Prepared, Range<usize>)> {
    let com = com(env);
    let Some(Payload::Device(d)) = com.get_identity_mut(&mut env.services.objects, owner) else {
        return None;
    };
    let f = &mut d.frame;
    let mem = env.vm.mem();
    if let Some(cached) = f.fast.get_current(&input.key) {
        return capture_cached(mem, &mut f.vertices, &f.core.damage, input, cached);
    }
    let cached = f.fast.promote(&input.key)?;
    capture_cached(mem, &mut f.vertices, &f.core.damage, input, cached)
}

fn capture_cached(
    mem: &dyn adv_cpu::GuestMem,
    vertices: &mut Vec<u8>,
    damage: &crate::record::damage::Analysis,
    input: &Input,
    cached: &Cached,
) -> Option<(key::Prepared, Range<usize>)> {
    let Operation::Draw(draw) = &cached.prepared.operation else {
        unreachable!()
    };
    if draw
        .image
        .as_ref()
        .is_some_and(|i| i.shares_storage(&input.target.image))
        || input.available < cached.bytes
        || mem
            .check_read(input.address, u64::from(cached.bytes))
            .is_err()
    {
        return None;
    }
    let raw = mem.shared_bytes(input.address, cached.bytes as usize)?;
    let program = draw.programmable.as_ref().unwrap();
    let fixed = draw.fixed_vertex.as_ref().unwrap();
    let clip_count = program
        .indices
        .as_ref()
        .map_or(input.vertices as usize, |i| i.len());
    let sampling = cached.source.filter(|_| {
        (3..=64).contains(&clip_count)
            && cached
                .prepared
                .reads
                .iter()
                .any(|k| damage.tracked_source(k))
    });
    let mut fit = SmallVec::<[([f64; 2], [f64; 2]); 64]>::new();
    let mut bounds = (clip_count <= 64).then(damage::Bounds::default);
    let mut common_w = None;
    let mut samples_valid = sampling.is_some();
    let from = vertices.len();
    vertices.extend_from_slice(raw);
    let geometry = xxhash_rust::xxh3::xxh3_128(raw);
    if bounds.is_some() || samples_valid {
        for vertex in raw.chunks(input.key.request.2 as usize) {
            if bounds.is_none() && !samples_valid {
                break;
            }
            let at = cached.position;
            let position = std::array::from_fn(|c| {
                if c == 3 && fixed.transforms.is_some() {
                    1.
                } else {
                    float(vertex, at + c * 4)
                }
            });
            let Some((clip, _)) =
                crate::fixed::tnl::clip(position, fixed.transforms.as_ref(), draw.state.viewport)
            else {
                bounds = None;
                samples_valid = false;
                break;
            };
            let screen = damage::screen(clip, draw.state.viewport);
            if let Some(b) = &mut bounds {
                if clip.into_iter().all(f32::is_finite)
                    && clip[3] > 0.
                    && screen.into_iter().all(f32::is_finite)
                {
                    b.add(screen);
                } else {
                    bounds = None;
                }
            }
            if samples_valid {
                let w = clip[3];
                samples_valid = w.is_finite()
                    && w > 0.
                    && common_w.is_none_or(|previous| previous == w)
                    && screen.into_iter().all(f32::is_finite);
                common_w = Some(w);
                if samples_valid {
                    let uv = cached.uv.map_or([0.; 2], |(offset, width)| {
                        std::array::from_fn(|c| {
                            if c < width {
                                f64::from(float(vertex, offset + c * 4)) + 0.
                            } else {
                                0.
                            }
                        })
                    });
                    fit.push((screen.map(f64::from), uv));
                }
            }
        }
    }
    let mut p = cached.prepared.clone();
    if let Operation::Draw(draw) = &mut p.operation
        && !draw.target.same_attachments(&input.target)
    {
        draw.target = input.target.clone();
    }
    p.key = key::fixed_key(cached.prefix.clone(), geometry, &cached.suffix);
    #[cfg(feature = "d3d9-counters")]
    {
        p.lookups = 0;
    }
    let full = Rect {
        x: 0,
        y: 0,
        w: draw.target.image.width(),
        h: draw.target.image.height(),
    };
    p.bounds = bounds.map_or(full, |b| b.rectangle(draw, 1.));
    if samples_valid
        && let Some(source) = sampling
        && let Some(binding) = program.textures.first()
        && let Some(image) = &binding.image
    {
        let vertices =
            (0..clip_count).map(|n| fit[program.indices.as_ref().map_or(n, |i| i[n] as usize)]);
        if let Some(mapping) = damage::sampling::fit(vertices, image, binding.sampler) {
            p.samples.push(damage::sampling::Read { source, mapping });
        }
    }
    Some((p, from..vertices.len()))
}

fn float(vertex: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(vertex[offset..offset + 4].try_into().unwrap())
}

pub(super) fn materialize(draw: &mut fixed::Draw, bytes: &[u8]) {
    let program = Arc::make_mut(draw.programmable.as_mut().unwrap());
    program.streams[0].bytes = bytes.to_vec().into();
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: GFX-REC-1
    #[test]
    fn changing_index_orders_rest_and_recover_cross_frame_hits() {
        let mut cache = IndexCache::default();
        let capture = |cache: &mut IndexCache, value: u16| {
            cache.capture(&value.to_le_bytes(), 2, || {
                buffers::Indices::new([u32::from(value)].into_iter())
            })
        };
        for i in 0..2 {
            capture(&mut cache, i);
            cache.finish();
        }
        assert_eq!(cache.narrow.skip, 1);
        capture(&mut cache, 3);
        assert!(cache.narrow.table.states.is_empty());
        cache.finish();
        capture(&mut cache, 4);
        cache.finish();
        assert_eq!(
            cache
                .capture(&4u16.to_le_bytes(), 2, || unreachable!())
                .first,
            4
        );
        cache.finish();
        assert_eq!(cache.narrow.rest, 0);
    }

    fn lookup<'a, K: Eq + Hash, V>(
        cache: &'a mut GenerationalCache<K, V>,
        key: &K,
    ) -> Option<&'a V> {
        if cache.get_current(key).is_some() {
            cache.get_current(key)
        } else {
            cache.promote(key)
        }
    }

    fn assert_invariants<K, V>(cache: &GenerationalCache<K, V>) {
        let states_sum: usize = cache.states.values().map(|slot| slot.bytes).sum();
        let previous_sum: usize = cache.previous.values().map(|slot| slot.bytes).sum();
        assert_eq!(cache.states_bytes, states_sum);
        assert_eq!(cache.previous_bytes, previous_sum);
        assert!(cache.states.len() <= cache.max_states);
        assert!(cache.previous.len() <= cache.max_states);
        assert!(cache.states_bytes <= cache.max_generation_bytes);
        assert!(cache.previous_bytes <= cache.max_generation_bytes);
    }

    #[test]
    // spec: GFX-REC-11
    fn generational_cache_rotates_at_max_states_promotes_warm_and_evicts_cold() {
        let mut cache = GenerationalCache::<u32, u32>::default();
        let entry_bytes = 1024;
        let max = MAX_STATES as u32;

        // Fill generation 0 to exact MAX_STATES capacity.
        for k in 0..max {
            assert!(cache.insert(k, k * 10, entry_bytes));
        }
        assert_eq!(cache.states.len(), MAX_STATES);
        assert_eq!(cache.previous.len(), 0);
        assert_invariants(&cache);

        // Inserting one more rotates generation 0 into `previous`.
        assert!(cache.insert(max, max * 10, entry_bytes));
        assert_eq!(cache.states.len(), 1);
        assert_eq!(cache.previous.len(), MAX_STATES);
        assert_invariants(&cache);

        // Promote a hot entry from `previous` into `states`; leave `0` cold.
        assert_eq!(cache.get_current(&42), None);
        assert_eq!(cache.promote(&42), Some(&420));
        assert_eq!(cache.get_current(&42), Some(&420));
        assert_eq!(cache.states.len(), 2);
        assert_eq!(cache.previous.len(), MAX_STATES - 1);
        assert_invariants(&cache);

        // Fill generation 1 to capacity and trigger a second rotation.
        for k in (max + 1)..(2 * max) {
            assert!(cache.insert(k, k * 10, entry_bytes));
        }
        assert_invariants(&cache);

        // Cold entry `0` from generation 0 is evicted; promoted entry `42` survives in `previous`.
        assert_eq!(lookup(&mut cache, &0), None);
        assert_eq!(cache.get_current(&42), None);
        assert_eq!(cache.promote(&42), Some(&420));
        assert_eq!(cache.get_current(&42), Some(&420));
        assert_invariants(&cache);
    }

    #[test]
    // spec: GFX-REC-11
    fn generational_cache_enforces_byte_budget_and_rejects_oversized_entries() {
        let mut cache = GenerationalCache::<u32, u32>::with_limits(16, 100);

        // Single entry larger than generation budget is rejected without disturbing state.
        assert!(!cache.insert(99, 99, 101));
        assert_eq!(cache.states.len(), 0);
        assert_invariants(&cache);

        // Two 40-byte entries fit (80 <= 100); a third triggers byte-budget rotation.
        assert!(cache.insert(1, 10, 40));
        assert!(cache.insert(2, 20, 40));
        assert_eq!(cache.states_bytes, 80);
        assert!(cache.insert(3, 30, 40));
        assert_eq!(cache.states.len(), 1);
        assert_eq!(cache.states_bytes, 40);
        assert_eq!(cache.previous.len(), 2);
        assert_eq!(cache.previous_bytes, 80);
        assert_invariants(&cache);

        // Re-inserting a key present in `previous` moves it cleanly without double-counting.
        assert!(cache.insert(1, 11, 50));
        assert_eq!(cache.states_bytes, 90);
        assert_eq!(cache.previous_bytes, 40);
        assert_invariants(&cache);

        // Updating an existing key in `states` past the byte budget rotates cleanly.
        assert!(cache.insert(1, 12, 80));
        assert_eq!(cache.states.len(), 1);
        assert_eq!(cache.states_bytes, 80);
        assert_eq!(cache.previous.len(), 1);
        assert_eq!(cache.previous_bytes, 40);
        assert_eq!(cache.get_current(&1), Some(&12));
        assert_eq!(cache.promote(&3), Some(&30));
        assert_invariants(&cache);
    }
}
