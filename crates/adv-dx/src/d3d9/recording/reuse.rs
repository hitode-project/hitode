//! The preceding frame owns shared prepared indexed draws and their immutable
//! effects. Guest-writable inputs are compared with retained bytes before reuse.
use super::*;
use adv_device::gpu::ImageId;
use smallvec::SmallVec;

pub(super) use crate::record::reuse::{Core, Saved};
pub(super) type Cache = crate::record::reuse::Cache<Id, Entry>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Mode {
    Indexed(u32),
    IndexedUp(u32, u32),
    Up(u32),
    Bound(u32),
}
impl Mode {
    fn is_up(self) -> bool {
        matches!(self, Self::Up(_) | Self::IndexedUp(_, _))
    }
    fn indexed_up(self) -> bool {
        matches!(self, Self::IndexedUp(_, _))
    }
}

type SampleBinding = (usize, Id, u32, ImageId, u8);

#[derive(PartialEq, Eq, Hash)]
struct Signature {
    request: (i32, u32, Mode),
    state: [u128; 8],
    target: (Option<Id>, Option<Id>, key::TargetKey),
    textures: SmallVec<[SampleBinding; 2]>,
    reads: SmallVec<[(Option<u128>, bool); 4]>,
    independent: [bool; 3],
}
pub(super) struct Entry {
    signature: Arc<Signature>,
    /// The backoff bucket is a projection of the matched draw state.
    bucket: Option<u128>,
    index_key: u128,
    content_key: u64,
    indices: Option<adv_device::gpu::IndexBytes>,
    pub(super) prepared: Arc<key::Prepared>,
    spans: Arc<fixed::CapturedSpans>,
    pub saved: std::sync::OnceLock<Saved>,
    /// The preparation of an earlier occurrence with other destination versions.
    pub core: Option<Arc<Core>>,
}
#[cfg(test)]
impl Entry {
    pub(super) fn draws_into(&self, image: &adv_device::gpu::Image) -> bool {
        matches!(&self.prepared.operation, Operation::Draw(d) if d.target.image.shares_storage(image))
    }
}
fn signature<'a>(
    env: &'a ServiceEnv<'_>,
    pointer: u32,
    owner: Id,
    request: (i32, u32, Mode),
) -> Result<(&'a Device, Signature, Target), u32> {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, owner) else {
        return Err(INVALID);
    };
    let hot = d.hot.borrow();
    if !hot.scene
        || d.needs_reset
        || d.frame.reuse.disabled
        || d.frame.core.partial
        || d.frame.active.is_some()
    {
        return Err(INVALID);
    }
    if !request.2.is_up() {
        for stream in hot.buffers.streams.iter().filter_map(|s| s.buffer) {
            let Some(Payload::Buffer(b)) = com(env).get_identity(&env.services.objects, stream)
            else {
                return Err(INVALID);
            };
            if b.locks != 0 {
                return Err(INVALID);
            }
        }
    }
    if d.secondary_render_target.is_some() {
        return Err(INVALID);
    }
    let target = targets::draw_target_of(env, d)?;
    let target = if hot.fixed.render[&7] != 0 || hot.fixed.render[&52] != 0 {
        depth::attach(env, pointer, target)?
    } else {
        target
    };
    let mut textures = SmallVec::new();
    let provider_target = env.ext.get::<State>().provider.target;
    let bindings = d.frame.binding_cache.as_ref().unwrap();
    for (slot, id) in hot.sampled_textures(bindings.mask) {
        let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
            return Err(INVALID);
        };
        if resources::sampling_blocked(env, r) {
            return Err(INVALID);
        }
        let image = (provider_target)(env.ext, r.surface.ok_or(INVALID)?)
            .ok_or(INVALID)?
            .image;
        textures.push((slot, id, r.lod, image.id(), image.alpha_mode() as u8));
    }
    // Local sampling proofs depend on which producers precede this draw.
    let mut reads = SmallVec::with_capacity(bindings.samples.len() + 2);
    if let Some(c) = &bindings.output[1] {
        reads.push((
            d.frame.core.contents.get(c).copied(),
            d.frame.core.damage.tracked_source(c),
        ));
    }
    if let Some(c) = &bindings.output[2] {
        reads.push((
            d.frame.core.contents.get(c).copied(),
            d.frame.core.damage.tracked_source(c),
        ));
    }
    for c in bindings.samples.iter() {
        reads.push((
            d.frame.core.contents.get(c).copied(),
            d.frame.core.damage.tracked_source(c),
        ));
    }
    let independent = [
        bindings.output[0].is_some_and(|c| d.frame.core.damage.independent(&c)),
        bindings.output[1].is_some_and(|c| d.frame.core.damage.independent(&c)),
        bindings.output[2].is_some_and(|c| d.frame.core.damage.independent(&c)),
    ];
    // Fixed registers use the same effective draw identity as the fast path.
    // The sampled resources are in textures. UP draws ignore both buffers.
    let up = request.2.is_up();
    let state = [
        hot.fixed_draw_key(),
        hot.fingerprint(7),
        hot.fingerprint(8),
        hot.fingerprint(9),
        if up { 0 } else { hot.fingerprint(10) },
        if up { 0 } else { hot.fingerprint(11) },
        constant_key(env, &hot, Stage::Vertex),
        constant_key(env, &hot, Stage::Pixel),
    ];
    let signature = Signature {
        request,
        state,
        target: (
            d.render_target.or(d.chain.back_buffer),
            d.depth_stencil,
            key::target_key(&target),
        ),
        textures,
        reads,
        independent,
    };
    Ok((d, signature, target))
}
fn combine_span_keys(keys: impl Iterator<Item = u64>) -> u64 {
    let mut iter = keys;
    let Some(mut acc) = iter.next() else {
        return 0;
    };
    for key in iter {
        acc = acc.rotate_left(17) ^ key.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    acc
}

fn spans_content_key(spans: &fixed::CapturedSpans) -> u64 {
    combine_span_keys(spans.iter().map(|span| span.raw_key))
}

fn probe_content_key(
    env: &ServiceEnv<'_>,
    spans: &fixed::CapturedSpans,
    up: Option<u64>,
) -> Option<u64> {
    if spans.is_empty() {
        return Some(0);
    }
    let mem = env.vm.mem();
    let mut acc = 0u64;
    for (n, span) in spans.iter().enumerate() {
        let address = up.unwrap_or(span.address);
        if mem.check_read(address, span.length as u64).is_err() {
            return None;
        }
        let key = if let Some(bytes) = mem.shared_bytes(address, span.length) {
            fixed::raw_hash(bytes)
        } else {
            let mut bytes = vec![0; span.length];
            mem.read(address, &mut bytes).ok()?;
            fixed::raw_hash(&bytes)
        };
        if n == 0 {
            acc = key;
        } else {
            acc = acc.rotate_left(17) ^ key.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }
    Some(acc)
}

fn draw_bucket(d: &Device, request: (i32, u32, Mode)) -> Option<u128> {
    if matches!(request.2, Mode::Indexed(_)) {
        return None;
    }
    let hot = d.hot.borrow();
    if fast::eligible(&hot) && !request.2.indexed_up() {
        return Some(hash((
            request,
            hot.fixed_draw_key(),
            hot.texture.filter(|_| hot.stages().samples(0)),
            d.depth_stencil,
        )));
    }
    if request.2.is_up() {
        return Some(hash((
            request,
            hot.fixed_draw_key(),
            hot.fingerprint(7),
            hot.shaders.vertex,
            hot.shaders.pixel,
            d.depth_stencil,
        )));
    }
    None
}

fn unchanged(env: &ServiceEnv<'_>, spans: &fixed::CapturedSpans, up: Option<u64>) -> bool {
    let mem = env.vm.mem();
    spans.iter().all(|span| {
        let address = up.unwrap_or(span.address);
        if mem.check_read(address, span.length as u64).is_err() {
            return false;
        }
        if let Some(bytes) = mem.shared_bytes(address, span.length) {
            span.matches(bytes)
        } else {
            let mut bytes = vec![0; span.length];
            mem.read(address, &mut bytes).is_ok() && span.matches(&bytes)
        }
    })
}
pub(in crate::d3d9) fn indexed(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    request: (i32, u32, &buffers::Indices),
    build: impl FnOnce(&mut ServiceEnv<'_>) -> Result<fixed::Draw, u32>,
) -> ServiceOutcome {
    draw(
        env,
        pointer,
        (request.0, request.1, Mode::Indexed(request.2.first)),
        Some(&request.2.bytes),
        None,
        build,
    )
}

pub(in crate::d3d9) fn indexed_up(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    request: (i32, u32, &buffers::Indices),
    data: u64,
    stride: u32,
    build: impl FnOnce(&mut ServiceEnv<'_>) -> Result<fixed::Draw, u32>,
) -> ServiceOutcome {
    let Some(up) = u64::from(request.2.first)
        .checked_mul(u64::from(stride))
        .and_then(|offset| data.checked_add(offset))
    else {
        return match build(env) {
            Ok(draw) => {
                let owner = com(env)
                    .identity::<Payload>(&env.services.objects, pointer.into())
                    .unwrap();
                buffers::clear_up_bindings_of(env, owner, true);
                record(env, owner, Operation::Draw(draw))
            }
            Err(code) => ServiceOutcome::Return(code),
        };
    };
    draw(
        env,
        pointer,
        (
            request.0,
            request.1,
            Mode::IndexedUp(request.2.first, stride),
        ),
        Some(&request.2.bytes),
        Some(up),
        build,
    )
}

pub(in crate::d3d9) fn up(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    kind: i32,
    count: u32,
    data: u64,
    stride: u32,
    build: impl FnOnce(&mut ServiceEnv<'_>) -> Result<fixed::Draw, u32>,
) -> ServiceOutcome {
    draw(
        env,
        pointer,
        (kind, count, Mode::Up(stride)),
        None,
        Some(data),
        build,
    )
}

pub(in crate::d3d9) fn bound(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    kind: i32,
    count: u32,
    start: u32,
    build: impl FnOnce(&mut ServiceEnv<'_>) -> Result<fixed::Draw, u32>,
) -> ServiceOutcome {
    draw(
        env,
        pointer,
        (kind, count, Mode::Bound(start)),
        None,
        None,
        build,
    )
}

fn draw(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    request: (i32, u32, Mode),
    indices: Option<&adv_device::gpu::IndexBytes>,
    up: Option<u64>,
    build: impl FnOnce(&mut ServiceEnv<'_>) -> Result<fixed::Draw, u32>,
) -> ServiceOutcome {
    let clear_indexed = request.2.indexed_up();
    let (owner, rests, can_reuse, needs_bind, try_fast) = match device_with_id(env, pointer) {
        Some((owner, d)) => {
            let rests = d
                .render_target
                .or(d.chain.back_buffer)
                .is_some_and(|target| {
                    d.frame.reuse.rests(target)
                        || (d.frame.reuse.has_resting_buckets(target)
                            && draw_bucket(d, request)
                                .is_some_and(|bucket| d.frame.reuse.rests_bucket(target, bucket)))
                });
            let can_reuse = !rests
                && !d.needs_reset
                && !d.frame.reuse.disabled
                && !d.frame.core.partial
                && d.frame.active.is_none();
            let try_fast =
                !clear_indexed && (rests || d.frame.reuse.disabled || d.frame.core.partial);
            let needs_bind = can_reuse && !key::binding_matches(d);
            (Some(owner), rests, can_reuse, needs_bind, try_fast)
        }
        None => (None, false, false, false, false),
    };
    if rests {
        env.ext.get_mut::<State>().frames.rested_draws += 1;
    }
    let fast_input = owner
        .filter(|_| try_fast)
        .and_then(|owner| fast::input(env, pointer, owner, request, up));
    if let (Some(owner), Some(input)) = (owner, &fast_input)
        && let Some((prepared, vertices)) = fast::capture(env, owner, input)
    {
        if up.is_some() {
            buffers::clear_up_bindings_of(env, owner, clear_indexed);
        }
        return append_owned(env, owner, prepared, Some(vertices));
    }
    let signed = match owner {
        Some(owner) if can_reuse && (!needs_bind || key::bind(env, owner).is_ok()) => {
            signature(env, pointer, owner, request)
        }
        _ => Err(INVALID),
    };
    let (d, signature, target) = match signed {
        Ok(signed) => signed,
        Err(_) => {
            return match build(env) {
                Ok(draw) => {
                    let owner = owner.unwrap_or_else(|| {
                        com(env)
                            .identity::<Payload>(&env.services.objects, pointer.into())
                            .unwrap()
                    });
                    if up.is_some() {
                        buffers::clear_up_bindings_of(env, owner, clear_indexed);
                    }
                    if let Some(input) = fast_input {
                        if env.ext.get::<State>().gpu.is_none() {
                            return ServiceOutcome::Return(UNAVAILABLE);
                        }
                        let p = match key::prepare(env, owner, Operation::Draw(draw)) {
                            Ok(p) => p,
                            Err(code) => return ServiceOutcome::Return(code),
                        };
                        fast::remember(env, owner, pointer, input, &p);
                        return accept(env, owner, p);
                    }
                    record(env, owner, Operation::Draw(draw))
                }
                Err(code) => ServiceOutcome::Return(code),
            };
        }
    };
    let owner = owner.unwrap();
    let target_id = d.render_target.or(d.chain.back_buffer).unwrap();
    let (index_key, expected, cached) = d.frame.reuse.lookup(
        target_id,
        |e| *e.signature == signature && e.indices.as_ref() == indices,
        || hash((&signature, indices)),
        |e| e.index_key,
        |e| probe_content_key(env, &e.spans, up),
        |e| unchanged(env, &e.spans, up),
    );
    let reused = cached.is_some();
    let mut replaced = None;
    let entry = if let Some(entry) = cached {
        let same_destination = entry.saved.get().is_none_or(|saved| {
            entry
                .prepared
                .writes
                .iter()
                .zip(&saved.destinations)
                .all(|((content, _), old)| d.frame.core.contents.get(content).copied() == *old)
        });
        // Keep an occurrence's output versions alongside the shared geometry.
        // The same command can occur twice with different destination inputs.
        let rebase = matches!(&entry.prepared.operation, Operation::Draw(draw)
            if !draw.target.image.shares_storage(&target.image));
        if rebase || !same_destination {
            let mut prepared = entry.prepared.clone();
            if rebase && let Operation::Draw(draw) = &mut Arc::make_mut(&mut prepared).operation {
                draw.target = target.clone();
            }
            let saved = std::sync::OnceLock::new();
            if same_destination && let Some(old) = entry.saved.get() {
                let _ = saved.set(old.clone());
            }
            let core = entry
                .saved
                .get()
                .map(|old| old.core.clone())
                .or_else(|| entry.core.clone());
            let updated = Arc::new(Entry {
                signature: entry.signature.clone(),
                bucket: entry.bucket,
                index_key: entry.index_key,
                content_key: entry.content_key,
                indices: entry.indices.clone(),
                prepared,
                spans: entry.spans.clone(),
                saved,
                core,
            });
            replaced = Some(entry);
            updated
        } else {
            entry
        }
    } else {
        let bucket = draw_bucket(d, request);
        *d.hot.borrow().fixed.captures.borrow_mut() = Some(Vec::new());
        let draw = build(env);
        let spans = match com(env).get_identity(&env.services.objects, owner) {
            Some(Payload::Device(d)) => d.hot.borrow().fixed.captures.borrow_mut().take().unwrap(),
            _ => unreachable!(),
        };
        let draw = match draw {
            Ok(draw) => draw,
            Err(code) => return ServiceOutcome::Return(code),
        };
        let prepared = match key::prepare(env, owner, Operation::Draw(draw)) {
            Ok(prepared) => prepared,
            Err(code) => return ServiceOutcome::Return(code),
        };
        let content_key = spans_content_key(&spans);
        Arc::new(Entry {
            signature: Arc::new(signature),
            bucket,
            index_key,
            content_key,
            indices: indices.cloned(),
            prepared: Arc::new(prepared),
            spans: Arc::new(spans),
            saved: Default::default(),
            core: None,
        })
    };
    let counts = &mut env.ext.get_mut::<State>().frames;
    counts.draw_key_hashes += u64::from(!expected);
    counts.reused_draws += u64::from(reused);
    let (released_up, is_busy) = {
        let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, owner)
        else {
            return ServiceOutcome::Return(INVALID);
        };
        let released = if up.is_some() {
            buffers::clear_up_hot(&d.hot, clear_indexed)
        } else {
            (None, None)
        };
        // A whole-frame shortcut must not outlive the frame that proved it.
        if !entry.prepared.skipped_placement {
            d.frame.reuse.remember(
                target_id,
                index_key,
                entry.content_key,
                entry.bucket,
                expected,
                replaced.as_ref().or(reused.then_some(&entry)),
                entry.clone(),
            );
        }
        (released, d.frame.active.is_some())
    };
    buffers::release_up_bindings(env, released_up.0, released_up.1);
    if env.ext.get::<State>().gpu.is_none() {
        return ServiceOutcome::Return(UNAVAILABLE);
    }
    if is_busy {
        barrier(env, owner, Reason::Wait, move |env| {
            append(
                env,
                owner,
                std::borrow::Cow::Borrowed(&entry.prepared),
                Some(target),
                Some(&entry),
                None,
            )
        })
    } else {
        append(
            env,
            owner,
            std::borrow::Cow::Borrowed(&entry.prepared),
            Some(target),
            Some(&entry),
            None,
        )
    }
}
