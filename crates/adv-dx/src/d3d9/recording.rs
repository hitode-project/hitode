//! Deferred D3D9 commands keep their own data and image leases. Content tracks
//! logical COM subresources, not rotating backend allocations. Complete clears
//! replace dependencies; partial clears and draws retain their previous contents.
//! A flush owns the device until its Present/readback finishes. Busy restores
//! only the unexecuted command, so continuations never replay successful prefixes.
use super::*;
pub use crate::record::Counters;
use crate::record::{self, Cursor, Front as _, ResourceKey as Content};
#[cfg(feature = "d3d9-counters")]
use crate::record::{lookup, lookups};
use crate::shader::Stage;
use rustc_hash::FxHashMap as HashMap;
pub(super) mod damage;
mod encode;
mod fast;
mod key;
mod reuse;
pub mod trace;
pub(super) use fast::IndexCache;
pub(super) use key::{hash, outputs, raster as raster_key};
pub(super) use reuse::{bound, indexed, indexed_up, up};
pub(super) type DrawStateIdentity = (u128, Option<Id>, Option<Id>, Option<Id>, u128, u128);

pub(super) fn draw_state_identity_of(env: &Env<'_>, d: &Device) -> (u128, bool) {
    let hot = d.hot.borrow();
    draw_identity(
        &hot,
        constant_key(env, &hot, Stage::Vertex),
        constant_key(env, &hot, Stage::Pixel),
    )
}

pub(super) fn draw_identity(hot: &HotDevice, vertex: u128, pixel: u128) -> (u128, bool) {
    let identity = (
        hot.fixed_draw_key(),
        hot.shaders.vertex,
        hot.shaders.pixel,
        hot.buffers.declaration,
        vertex,
        pixel,
    );
    if let Some((last, key)) = hot.draw_key.get()
        && last == identity
    {
        return (key, false);
    }
    let key = hash(identity);
    hot.draw_key.set(Some((identity, key)));
    (key, true)
}

pub(super) fn constant_key(env: &Env<'_>, hot: &HotDevice, stage: Stage) -> u128 {
    let usage = hot
        .shaders
        .binding(stage)
        .and_then(|id| shaders::bound(env, id))
        .and_then(|s| s.translation.as_ref().ok())
        .map_or(Default::default(), |t| t.constants);
    let constants = hot.shaders.constants(stage);
    match stage {
        Stage::Vertex => constants.key(usage, &[]),
        Stage::Pixel => constants.key(usage, &shaders::bump_constants(&hot.fixed, usage)),
    }
}

#[cfg(test)]
pub(super) fn draw_key(env: &Env<'_>, pointer: u32) -> u128 {
    draw_state_identity_of(env, device(env, pointer).unwrap()).0
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Reason {
    Present,
    Readback,
    Lock,
    Dc,
    Reset,
    Release,
    Limit,
    Wait,
    Handoff,
    Query,
}
impl crate::record::Front for Payload {
    type Payload = Operation;
    type Sink<'a> = Env<'a>;
    type Completion = Completion;
    type Error = Error;
    type Boundary = (Reason, Option<Content>);

    fn encode(env: &mut Env<'_>, operation: &Operation) -> Result<Completion, Error> {
        execute_gpu(env, operation)
    }

    fn reason((reason, target): Self::Boundary) -> record::Reason {
        match reason {
            Reason::Readback | Reason::Handoff => {
                target.map_or(record::Reason::Wait, record::Reason::Readback)
            }
            Reason::Query => record::Reason::Query,
            Reason::Lock => record::Reason::Map,
            Reason::Wait => record::Reason::Wait,
            Reason::Limit => record::Reason::CommandLimit,
            Reason::Dc | Reason::Reset => record::Reason::Barrier,
            Reason::Release => record::Reason::Release,
            Reason::Present => unreachable!("present planning needs the output slot"),
        }
    }
}

/// Keep the immutable preparation alive until retirement. Most of these
/// commands can be dropped by the damage plan without copying a draw.
#[allow(clippy::large_enum_variant)] // Direct captures must stay allocation-free.
enum PayloadOp {
    Owned(Operation),
    Shared(Arc<key::Prepared>),
}

impl std::ops::Deref for PayloadOp {
    type Target = Operation;

    fn deref(&self) -> &Operation {
        match self {
            Self::Owned(operation) => operation,
            Self::Shared(p) => &p.operation,
        }
    }
}

struct Recorded {
    operation: PayloadOp,
    vertices: Option<std::ops::Range<usize>>,
    prior_queries: u64,
}

struct ReadbackTarget {
    source: Content,
    destination: u32,
    storage: u32,
    version: Option<u128>,
    /// Last readback's uniform background and the pixels drawn over it.
    background: Option<([u64; 4], adv_device::surface::Region)>,
    /// Last complete color clear since that readback. Damage starts there.
    clear: Option<[u64; 4]>,
    damage: adv_device::surface::Region,
    in_flight: Option<u32>,
}

struct ReadbackStream {
    target: Content,
    expected: usize,
    queued: usize,
    submitted_at: Option<usize>,
    resubmitted: bool,
}

enum Handoff {
    Encode,
    Submit,
}

#[derive(Default)]
pub(super) struct Recording {
    core: record::Recording<Recorded>,
    plan: Option<record::Plan<Recorded>>,
    #[cfg(test)]
    separate_draws: bool,
    #[cfg(test)]
    general_draws: bool,
    fast: fast::Cache,
    vertices: Vec<u8>,
    /// The resource version the next readback observes.
    observe: Option<Content>,
    /// First readback and its position in the full recording, across partial flushes.
    readback_history: Vec<(Content, usize)>,
    predicted_readback: Option<ReadbackStream>,
    first_readback: Option<(Content, usize)>,
    reuse: reuse::Cache,
    readback_targets: HashMap<adv_device::gpu::ImageId, ReadbackTarget>,
    verify_image: Option<adv_device::gpu::Image>,
    baseline: Option<adv_device::gpu::Image>,
    pub(super) rotate: bool,
    held_uploads: Vec<(Id, Option<u32>)>,
    binding_cache: Option<key::Bindings>,
    placement: std::cell::RefCell<crate::shader::sm::Scratch>,
    pub(super) active: Option<u64>,
    nonblocking: bool,
    next: u64,
    /// Borrowed surface id of the last successful submission, before FLIP rotation.
    pub(super) submitted: Option<u32>,
    cadence: pacing::Cadence,
    pub(super) last_copy: Option<(u32, presentation::Copy)>,
    presented: Option<(Completion, Option<u64>)>,
    readback: Option<adv_device::gpu::Readback>,
    job: Option<adv_sync::background::Task>,
}
pub(super) fn forget(env: &mut Env<'_>, owner: Id, id: Option<Id>, pointer: u32) {
    if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) {
        let f = &mut d.frame;
        let allocation = id.map(Id::key);
        if let Some(allocation) = allocation {
            d.stale_mips.remove(&allocation);
            f.core.forget(allocation);
            if f.readback_history.iter().any(|(k, _)| k.0 == allocation)
                || f.first_readback.is_some_and(|(k, _)| k.0 == allocation)
            {
                f.reset_prediction();
            }
            if f.observe.is_some_and(|k| k.0 == allocation) {
                f.observe = None;
            }
        }
        f.binding_cache = None;
        f.fast.clear();
        f.reuse.invalidate();
        f.readback_targets
            .retain(|_, r| Some(r.source.0) != allocation && r.destination != pointer);
    }
}
#[allow(clippy::too_many_arguments)]
pub(super) fn readback_regions(
    env: &mut Env<'_>,
    owner: Id,
    source: Id,
    destination: u32,
    storage: u32,
    event: u32,
    image: &adv_device::gpu::Image,
) -> Vec<adv_device::surface::Rect> {
    use adv_device::surface::{Region, rects};
    let source = key::content(env, source, None, 0);
    let f = frame(env, owner);
    let version = f.core.contents.get(&source).copied();
    let size = (image.width(), image.height());
    let mut r = f
        .readback_targets
        .remove(&image.id())
        .filter(|r| {
            r.source == source
                && r.destination == destination
                && r.storage == storage
                && r.in_flight.is_none()
        })
        .unwrap_or_else(|| ReadbackTarget {
            source,
            destination,
            storage,
            version: None,
            background: None,
            clear: None,
            damage: Region::whole(size),
            in_flight: None,
        });
    if let Some(color) = r.clear.take() {
        // A repeated clear also erases the old drawing. Swap the bitmaps
        // so the new footprint survives independently of the union.
        let (old, prior) = r
            .background
            .get_or_insert_with(|| (color, Region::whole(size)));
        std::mem::swap(prior, &mut r.damage);
        if *old == color {
            r.damage.union(prior);
        } else {
            r.damage.reset(size, true);
            *old = color;
        }
    } else if let Some((_, prior)) = &mut r.background {
        prior.union(&r.damage);
    }
    let regions = if r.version.is_some() && r.version == version {
        Vec::new()
    } else {
        rects(&r.damage)
    };
    r.damage.clear();
    r.version = version;
    r.in_flight = Some(event);
    invalidate_readback_destination(env, owner, storage);
    frame(env, owner).readback_targets.insert(image.id(), r);
    regions
}

pub(super) fn invalidate_readback_destination(env: &mut Env<'_>, owner: Id, storage: u32) {
    frame(env, owner)
        .readback_targets
        .retain(|_, r| r.storage != storage);
}

pub(super) fn complete_readback(
    env: &mut Env<'_>,
    owner: Id,
    slot: adv_device::gpu::ImageId,
    event: u32,
    success: bool,
) {
    let targets = &mut frame(env, owner).readback_targets;
    if let Some(r) = targets
        .get_mut(&slot)
        .filter(|r| r.in_flight == Some(event))
    {
        if success {
            r.in_flight = None;
        } else {
            targets.remove(&slot);
        }
    }
}

/// What the frame being presented changed since the previous presentation, when known.
pub(super) fn changed(f: &Recording) -> Option<adv_device::surface::Region> {
    f.core.verify_region.clone()
}
fn frame<'a>(env: &'a mut Env<'_>, owner: Id) -> &'a mut Recording {
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) else {
        unreachable!("retained recording device")
    };
    &mut d.frame
}
fn frame_and_counters<'a>(
    env: &'a mut Env<'_>,
    owner: Id,
) -> (&'a mut Recording, &'a mut Counters) {
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) else {
        unreachable!("retained recording device")
    };
    (&mut d.frame, &mut env.ext.get_mut::<State>().frames)
}
pub(super) fn owner(env: &Env<'_>, id: Id) -> Id {
    match com(env).get_identity(&env.sys.objects, id) {
        Some(Payload::Resource(r)) => r.device,
        Some(Payload::Buffer(b)) => b.device,
        Some(Payload::Declaration(d)) => d.device,
        Some(Payload::Shader(s)) => s.device,
        Some(Payload::StateBlock(b)) => b.device,
        Some(Payload::SwapChain(chain)) => chain.device(),
        Some(Payload::Query(q)) => q.device,
        _ => id,
    }
}
fn token(env: &mut Env<'_>, owner: Id) -> u64 {
    let f = frame(env, owner);
    f.next = f.next.checked_add(1).expect("flush token exhausted");
    f.next
}
pub(super) fn query_pixels(f: &Recording, queries: &mut queries::DeviceState) -> u64 {
    for command in f.core.commands[queries.scanned..].iter().flatten() {
        if let Operation::Draw(draw) = &*command.operation {
            let area = u64::from(draw.target.image.width()) * u64::from(draw.target.image.height());
            queries.pixels = queries.pixels.wrapping_add(area);
        }
    }
    queries.scanned = f.core.commands.len();
    queries.pixels
}
pub(super) fn query_pending(f: &Recording) -> bool {
    !f.core.commands.is_empty() || f.active.is_some()
}
pub(super) fn query_flush(env: &mut Env<'_>, owner: Id) -> Result<(), Error> {
    if frame(env, owner).active.is_some() {
        return Err(Error::Busy);
    }
    if frame(env, owner).core.commands.is_empty() {
        return Ok(());
    }
    let token = token(env, owner);
    let result = flush(env, owner, token, Reason::Query);
    if matches!(result, Err(Error::Busy)) {
        cancel(
            env,
            &Operation::Flush {
                owner,
                token,
                reason: Reason::Query,
            },
        );
    } else {
        unlock(env, owner, token);
    }
    result.map(|_| ())
}
pub(super) fn has_work(env: &mut Env<'_>, owner: Id) -> bool {
    matches!(
        com(env).get_identity(&env.sys.objects, owner),
        Some(Payload::Device(_))
    ) && (!frame(env, owner).core.commands.is_empty()
        || frame(env, owner).active.is_some()
        || restore_operation(env, owner).is_some())
}
/// Whether reading `surface` must first flush recorded work, which then
/// executes only what that read depends on (GFX-REC-5).
pub(super) fn observes(env: &mut Env<'_>, owner: Id, surface: Id) -> bool {
    if !matches!(
        com(env).get_identity(&env.sys.objects, owner),
        Some(Payload::Device(_))
    ) {
        return false;
    }
    let content = key::content(env, surface, None, 0);
    let verify = env.ext.get::<State>().verify_frames;
    let f = frame(env, owner);
    // A worker batch can consume the last recorded draw. The readback
    // still occurred at that position even when no barrier is left.
    if f.core.damage.len() != 0 {
        f.first_readback
            .get_or_insert((content, f.core.damage.len()));
    }
    if f.active.is_some() || f.core.commands.is_empty() {
        return f.active.is_some() || restore_operation(env, owner).is_some();
    }
    let pending = f.core.observes(content, verify);
    if pending {
        f.observe = Some(content);
    }
    pending
}
// A frame may stop rebuilding the whole DISCARD target after a rotating frame.
// Seed such a frame (or an early read) from the last logical backbuffer first.
fn restore_operation(env: &Env<'_>, owner: Id) -> Option<Operation> {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, owner) else {
        return None;
    };
    let source = d.frame.baseline.as_ref()?;
    env.ext.get::<State>().gpu.as_ref()?.check().ok()?;
    let destination = (env.ext.get::<State>().provider.target)(env.ext, d.surface)?;
    if source.shares_storage(&destination.image) {
        return None;
    }
    let rectangle = adv_device::surface::Rect {
        x: 0,
        y: 0,
        w: source.width(),
        h: source.height(),
    };
    Some(Operation::Copy {
        source: source.clone(),
        rectangle,
        destination,
        region: rectangle,
        filter: adv_device::gpu::Filter::Nearest,
        resources: [d.back_buffer?; 2],
        levels: [0; 2],
    })
}
pub(super) fn follow(
    env: &mut Env<'_>,
    outcome: Outcome,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    match outcome {
        Outcome::Return(0) => then(env),
        Outcome::Block {
            wait,
            then: resume,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, r| {
                let outcome = resume(env, r);
                follow(env, outcome, then)
            }),
        },
        other => other,
    }
}
pub(super) fn barrier(
    env: &mut Env<'_>,
    owner: Id,
    reason: Reason,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    if !matches!(
        com(env).get_identity(&env.sys.objects, owner),
        Some(Payload::Device(_))
    ) {
        return then(env);
    }
    if frame(env, owner).core.commands.is_empty() && frame(env, owner).active.is_none() {
        if let Some(operation) = restore_operation(env, owner) {
            let image = damage::image(&operation).unwrap().clone();
            let result = dispatch_now(env, owner, operation);
            return follow(env, result, move |env| {
                frame(env, owner).baseline = Some(image);
                then(env)
            });
        }
        return then(env);
    }
    let token = token(env, owner);
    let result = dispatch_now(
        env,
        owner,
        Operation::Flush {
            owner,
            token,
            reason,
        },
    );
    follow(env, result, then)
}
pub(super) fn record(env: &mut Env<'_>, id: Id, operation: Operation) -> Outcome {
    let owner = owner(env, id);
    if env.ext.get::<State>().gpu.is_none() {
        return Outcome::Return(UNAVAILABLE);
    }
    let prepared = match key::prepare(env, owner, operation) {
        Ok(p) => p,
        Err(e) => return Outcome::Return(e),
    };
    barrier_if_busy(env, owner, move |env| accept(env, owner, prepared))
}
fn barrier_if_busy(
    env: &mut Env<'_>,
    owner: Id,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    if frame(env, owner).active.is_some() {
        barrier(env, owner, Reason::Wait, then)
    } else {
        then(env)
    }
}
fn accept(env: &mut Env<'_>, owner: Id, p: key::Prepared) -> Outcome {
    append_owned(env, owner, p, None)
}
fn append_owned(
    env: &mut Env<'_>,
    owner: Id,
    p: key::Prepared,
    vertices: Option<std::ops::Range<usize>>,
) -> Outcome {
    use std::borrow::Cow;
    if trace::capturing() {
        append(env, owner, Cow::Borrowed(&p), None, None, vertices)
    } else {
        append(env, owner, Cow::Owned(p), None, None, vertices)
    }
}

fn append(
    env: &mut Env<'_>,
    owner: Id,
    p: std::borrow::Cow<'_, key::Prepared>,
    target: Option<Target>,
    entry: Option<&reuse::Entry>,
    vertices: Option<std::ops::Range<usize>>,
) -> Outcome {
    use std::borrow::Cow;
    #[cfg(feature = "d3d9-counters")]
    let before = lookups();
    #[cfg(feature = "d3d9-counters")]
    lookup(1);
    let upload = match &p.operation {
        Operation::Upload {
            resource, level, ..
        } => Some((*resource, *level)),
        _ => None,
    };
    let effects = p.damage(target.as_ref());
    if crate::text::on(env) {
        let gpu_lost = match com(env).get_identity(&env.sys.objects, owner) {
            Some(Payload::Device(d)) => d.gpu_lost,
            _ => return Outcome::Return(INVALID),
        };
        if gpu_lost {
            if let Some((resource, level)) = upload {
                clear_upload_lock(env, resource, level, false);
            }
            return Outcome::Return(0);
        }
        crate::text::recorded(env, &effects, text_origin(&p.operation));
    }
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) else {
        return Outcome::Return(INVALID);
    };
    if d.gpu_lost {
        if let Some((resource, level)) = upload {
            clear_upload_lock(env, resource, level, false);
        }
        return Outcome::Return(0);
    }
    let f = &mut d.frame;
    let bytes = p.bytes;
    #[cfg(feature = "d3d9-counters")]
    let work_lookups = p.lookups;
    // Detach the borrowed lists so a fresh command can move its payload
    // directly into the recording. A replay still owns its cached payload.
    let effects = record::damage::Input {
        reads: &[],
        samples: &[],
        writes: &[],
        ..effects
    };
    let (operation, reads, samples, writes, traced) = match p {
        Cow::Owned(key::Prepared {
            operation,
            ref reads,
            ref samples,
            ref writes,
            ..
        }) => (PayloadOp::Owned(operation), reads, samples, writes, None),
        Cow::Borrowed(p) => {
            let operation = match (entry, target, &p.operation) {
                (Some(entry), Some(target), Operation::Draw(draw))
                    if draw.target.image.id() == target.image.id()
                        && target.depth().is_none()
                        && draw.target.depth().is_none()
                        && target.extra_colors().is_empty()
                        && draw.target.extra_colors().is_empty() =>
                {
                    PayloadOp::Shared(entry.prepared.clone())
                }
                (_, Some(target), Operation::Draw(draw)) => {
                    let mut draw = draw.clone();
                    draw.target = target;
                    PayloadOp::Owned(Operation::Draw(draw))
                }
                _ => PayloadOp::Owned(p.operation.clone()),
            };
            (operation, &p.reads, &p.samples, &p.writes, Some(p))
        }
    };
    let is_draw = matches!(&*operation, Operation::Draw(_));
    let fixed = matches!(&*operation, Operation::Draw(d) if d.fixed_vertex.is_some() || d.programmable.is_none());
    let captured = vertices.is_some();
    let fresh = matches!(&*operation, Operation::Upload { pixels, .. } if matches!(pixels.key(), UploadKey::Admission(_)));
    #[cfg(feature = "d3d9-counters")]
    let op_bytes = match &*operation {
        Operation::Draw(d) => d.programmable.as_ref().map_or(bytes, |draw| {
            bytes - draw.streams.iter().map(|s| s.bytes.len()).sum::<usize>()
                + std::mem::size_of_val(draw.as_ref())
                + draw.vertex_constants.retained_bytes()
                + draw.pixel_constants.retained_bytes()
                + draw
                    .streams
                    .iter()
                    .map(|s| s.bytes.retained_bytes())
                    .sum::<usize>()
        }),
        _ => bytes,
    };
    let detail = traced.filter(|_| trace::capturing()).map(|p| {
        move |index, reused, contents: &crate::record::Contents| {
            trace::command(index, p, reused, contents)
        }
    });
    // The recorder resolves surface aliases, both color slots and cached draws
    // to the same texture key. Generating a sublevel never dirties its parent.
    if !d.stale_mips.is_empty() {
        for &(crate::record::ResourceKey(allocation, level, aspect), _) in writes {
            if level == 0
                && aspect == 0
                && let Some(stale) = d.stale_mips.get_mut(&allocation)
            {
                *stale = true;
            }
        }
    }
    let admitted = f.core.admit(record::Op {
        payload: Recorded {
            operation,
            vertices,
            prior_queries: d.queries.issued,
        },
        effects: record::damage::Input {
            reads,
            samples,
            writes,
            ..effects
        },
        bytes,
        fresh,
        reuse: entry.map(|entry| record::Reuse {
            saved: &entry.saved,
            core: entry.core.as_ref(),
        }),
        trace: detail
            .as_ref()
            .map(|f| f as &dyn Fn(_, _, &crate::record::Contents)),
    });
    let at_limit = admitted.at_limit();
    let early = if at_limit { None } else { f.readback_prefix() };
    if let Some((resource, level)) = upload {
        // A limit flush keeps the upload reserved while it can suspend.
        if at_limit {
            f.held_uploads.push((resource, level));
        } else {
            clear_upload_lock(env, resource, level, false);
        }
    }
    #[cfg(feature = "d3d9-counters")]
    let work = (!admitted.reused() && is_draw).then_some((
        (record::Recording::<Recorded>::effect_bytes(reads.len())
            + std::mem::size_of::<Operation>()
            + op_bytes) as u64,
        work_lookups + lookups() - before,
    ));
    #[cfg(feature = "d3d9-counters")]
    if let Some((bytes, lookups)) = work {
        let count = &mut env.ext.get_mut::<State>().frames;
        count.recorded_draws += 1;
        count.recorded_draw_bytes += bytes;
        count.recording_lookups += lookups;
    }
    let counters = &mut env.ext.get_mut::<State>().frames;
    counters.recorded_commands += 1;
    counters.fast_path_draws += u64::from(captured);
    counters.general_path_draws += u64::from(is_draw && !captured);
    counters.fixed_draws += u64::from(fixed);
    if is_draw {
        counters.draw_key_hashes += admitted.key_hashes + u64::from(captured);
    }
    if at_limit {
        let outcome = barrier(env, owner, Reason::Limit, |_| Outcome::Return(0));
        // Parking allocation failure rejects the incoming command. Successful
        // prefixes stay committed; older accepted commands retain their order.
        if matches!(outcome, Outcome::Return(OUT_OF_MEMORY)) {
            let f = frame(env, owner);
            let recorded = f.core.reject(admitted);
            if let Some(vertices) = recorded.vertices {
                f.vertices.truncate(vertices.start);
            }
            f.readback_targets.clear();
            let len = f.core.commands.len();
            if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner)
                && d.queries.scanned > len
            {
                if let Operation::Draw(draw) = &*recorded.operation {
                    let area = u64::from(draw.target.image.width())
                        * u64::from(draw.target.image.height());
                    d.queries.pixels = d.queries.pixels.wrapping_sub(area);
                }
                d.queries.scanned = len;
            }
            let counters = &mut env.ext.get_mut::<State>().frames;
            counters.recorded_commands -= 1;
            counters.fast_path_draws -= u64::from(captured);
            counters.general_path_draws -= u64::from(is_draw && !captured);
            counters.fixed_draws -= u64::from(fixed);
            #[cfg(feature = "d3d9-counters")]
            if let Some((bytes, lookups)) = work {
                let count = &mut env.ext.get_mut::<State>().frames;
                count.recorded_draws -= 1;
                count.recorded_draw_bytes -= bytes;
                count.recording_lookups -= lookups;
            }
        }
        outcome
    } else {
        if let Some(target) = early {
            submit_prefix(env, owner, target);
        }
        Outcome::Return(0)
    }
}
impl Recording {
    fn reset_prediction(&mut self) {
        self.readback_history.clear();
        self.first_readback = None;
        self.predicted_readback = None;
    }

    fn predict_readback(&mut self) {
        let Some(first) = self.first_readback.take() else {
            self.reset_prediction();
            return;
        };
        // Only repeat a sequence seen twice. Use the latest command count
        // for the next target, even if the length of its pass varies.
        const MAX_PERIOD: usize = 4;
        let history = &mut self.readback_history;
        if history.len() == 2 * MAX_PERIOD {
            history.remove(0);
        }
        history.push(first);
        self.predicted_readback = (1..=history.len() / 2).find_map(|period| {
            let (previous, last) = history.split_at(history.len() - period);
            let prior = &previous[previous.len() - period..];
            let (target, expected) = last[0];
            prior
                .iter()
                .zip(last)
                .all(|(a, b)| a.0 == b.0)
                .then_some(ReadbackStream {
                    target,
                    expected,
                    queued: 0,
                    submitted_at: None,
                    resubmitted: false,
                })
        });
    }

    fn readback_prefix(&mut self) -> Option<(Content, Handoff)> {
        let stream = self.predicted_readback.as_mut()?;
        if self.first_readback.is_some() {
            return None;
        }
        let end = self.core.damage.readback_prefix(&stream.target)?;
        let recorded = self.core.damage.len();
        if recorded <= stream.queued {
            return None;
        }
        // Start GPU execution once, preferably between passes. When an early
        // sub-pass switch leaves a large multi-batch tail before readback,
        // submit once more halfway through that tail so the GPU does not idle.
        let batch = adv_device::gpu::Gpu::RECORDING_BATCH;
        let action = if stream.submitted_at.is_none()
            && end < stream.expected
            && (end != recorded || end == stream.expected.div_ceil(2))
        {
            stream.submitted_at = Some(recorded);
            Handoff::Submit
        } else if !stream.resubmitted
            && end < stream.expected
            && stream.submitted_at.is_some_and(|at| {
                stream.expected.saturating_sub(at) >= 2 * batch
                    && end >= (at + stream.expected).div_ceil(2)
            })
        {
            stream.resubmitted = true;
            Handoff::Submit
        } else if recorded - stream.queued >= batch {
            Handoff::Encode
        } else {
            return None;
        };
        stream.queued = recorded;
        Some((stream.target, action))
    }
}

/// Hand off the first upload batch directly following readback. Later edits
/// stay batched, and unrelated queued draws never need a dependency scan.
pub(super) fn hand_off_upload(env: &mut Env<'_>, resource: Id, count: usize) {
    let owner = owner(env, resource);
    let f = frame(env, owner);
    if f.core.partial
        && f.core.commands.len() == count
        && f.first_readback
            .is_some_and(|(_, at)| f.core.damage.len() == at + count)
    {
        let target = key::content(env, resource, None, 0);
        submit_prefix(env, owner, (target, Handoff::Encode));
    }
}

fn submit_prefix(env: &mut Env<'_>, owner: Id, (target, action): (Content, Handoff)) {
    frame(env, owner).observe = Some(target);
    let token = token(env, owner);
    let result = flush(env, owner, token, Reason::Handoff);
    // On Busy, unlock retains the unexecuted suffix for the next barrier
    // without parking the producer.
    unlock(env, owner, token);
    match result.and_then(|_| {
        let gpu = env.ext.get_mut::<State>().gpu.as_mut().unwrap();
        match action {
            Handoff::Submit => gpu.flush(),
            Handoff::Encode => {
                gpu.hand_off();
                Ok(())
            }
        }
    }) {
        Ok(()) => (),
        Err(Error::Busy) => frame(env, owner).predicted_readback = None,
        Err(_) => {
            lose(env, owner);
        }
    }
}
fn enter(env: &mut Env<'_>, owner: Id, token: u64, reason: Reason) -> Result<(), Error> {
    match frame(env, owner).active {
        Some(n) if n != token => Err(Error::Busy),
        Some(_) => Ok(()),
        None => {
            let granularity = env.ext.get::<State>().gpu.as_ref().map_or((1, 1), |gpu| {
                gpu.device().caps().limits.render_area_granularity
            });
            let (f, counters) = frame_and_counters(env, owner);
            f.active = Some(token);
            let counter_reason = if matches!(reason, Reason::Query) {
                Reason::Wait
            } else {
                reason
            };
            trace::flush(counter_reason, f.core.commands.len());
            if !matches!(reason, Reason::Present) {
                let reason = Payload::reason((reason, f.observe.take()));
                if matches!(
                    reason,
                    record::Reason::Map | record::Reason::Barrier | record::Reason::Release
                ) {
                    f.readback_targets.clear();
                }
                f.plan = Some(f.core.plan(reason, granularity));
                f.reuse.invalidate();
            }
            counters.flushes[counter_reason as usize] += 1;
            Ok(())
        }
    }
}
pub(super) fn flush(
    env: &mut Env<'_>,
    owner: Id,
    token: u64,
    reason: Reason,
) -> Result<Completion, Error> {
    enter(env, owner, token, reason)?;
    if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner)
        && d.queries.active != 0
    {
        query_pixels(&d.frame, &mut d.queries);
    }
    if !frame(env, owner).rotate
        && let Some(operation) = restore_operation(env, owner)
    {
        Payload::encode(env, &operation)?;
        let image = damage::image(&operation).unwrap();
        let f = frame(env, owner);
        f.baseline = Some(image.clone());
        f.readback_targets.remove(&image.id());
    }
    loop {
        let f = frame(env, owner);
        if f.core.cursor.ops == f.core.commands.len() {
            let surface = match com(env).get_identity(&env.sys.objects, owner) {
                Some(Payload::Device(d)) => d.surface,
                _ => unreachable!(),
            };
            frame(env, owner).baseline =
                (env.ext.get::<State>().provider.target)(env.ext, surface).map(|t| t.image);
            return Ok(Completion::Command);
        }
        #[cfg(test)]
        let separate_draws = f.separate_draws;
        #[cfg(not(test))]
        let separate_draws = false;
        if !separate_draws && !env.ext.get::<State>().verify_frames {
            match encode::run(env, owner) {
                Ok(true) => continue,
                Ok(false) => (),
                Err(Error::Device(_)) => return Ok(lose(env, owner)),
                Err(error) => return Err(error),
            }
        }
        let f = frame(env, owner);
        let head = f.core.cursor.ops;
        let Some(planned) = f.plan.as_ref().unwrap().at(&f.core, head) else {
            f.core.retire(
                f.plan.as_ref().unwrap(),
                Cursor {
                    ops: head + 1,
                    scissors: 0,
                },
            );
            continue;
        };
        let (node, scissors, mask, retains_aspects) = (
            planned.node,
            planned.scissors,
            planned.clear_mask,
            planned.retains_aspects,
        );
        let mut command = f.core.commands[head].take().unwrap();
        let original = if let PayloadOp::Owned(Operation::Clear {
            target,
            outputs,
            rectangle,
            color,
            depth,
            stencil,
        }) = &mut command.operation
        {
            let rest = (
                color.filter(|_| mask & 1 == 0),
                depth.filter(|_| mask & 2 == 0),
                stencil.filter(|_| mask & 4 == 0),
            );
            let original =
                (retains_aspects && rest != (None, None, None)).then(|| Operation::Clear {
                    target: target.clone(),
                    outputs: *outputs,
                    rectangle: *rectangle,
                    color: *color,
                    depth: *depth,
                    stencil: *stencil,
                });
            if original.is_some() {
                f.core.commands[head] = Some(Recorded {
                    prior_queries: command.prior_queries,
                    operation: PayloadOp::Owned(Operation::Clear {
                        target: target.clone(),
                        outputs: *outputs,
                        rectangle: *rectangle,
                        color: rest.0,
                        depth: rest.1,
                        stencil: rest.2,
                    }),
                    vertices: None,
                });
            }
            *color = color.filter(|_| mask & 1 != 0);
            *depth = depth.filter(|_| mask & 2 != 0);
            *stencil = stencil.filter(|_| mask & 4 != 0);
            original
        } else {
            None
        };
        // The retained template survives a busy draw. Only the encoder
        // materializes the captured vertices.
        let captured = if let (Some(range), Operation::Draw(draw)) =
            (&command.vertices, &*command.operation)
        {
            let mut draw = draw.clone();
            fast::materialize(&mut draw, &f.vertices[range.clone()]);
            Some(Operation::Draw(draw))
        } else {
            None
        };
        let operation = captured.as_ref().unwrap_or(&command.operation);
        let mut cursor = f.core.cursor;
        let result = if let Some(scissors) = &scissors {
            let remaining = &scissors[cursor.scissors..];
            if let Operation::Draw(draw) = operation {
                if remaining.is_empty() {
                    Ok(Completion::Command)
                } else {
                    let result = execute_draw_clips(env, draw, remaining);
                    if result.is_ok() {
                        for &clip in remaining {
                            submitted(env, owner, node, &command.operation, Some(clip));
                        }
                    }
                    result
                }
            } else {
                let mut result = Ok(Completion::Command);
                for &clip in remaining {
                    env.ext
                        .get_mut::<State>()
                        .gpu
                        .as_mut()
                        .unwrap()
                        .set_clip(Some(clip));
                    result = Payload::encode(env, operation);
                    env.ext
                        .get_mut::<State>()
                        .gpu
                        .as_mut()
                        .unwrap()
                        .set_clip(None);
                    if result.is_err() {
                        break;
                    }
                    submitted(env, owner, node, &command.operation, Some(clip));
                    cursor.scissors += 1;
                }
                result
            }
        } else {
            let result = Payload::encode(env, operation);
            if result.is_ok() {
                submitted(env, owner, node, &command.operation, None);
            }
            result
        };
        match result {
            Err(Error::Busy) => {
                let f = frame(env, owner);
                if let Some(original) = original {
                    command.operation = PayloadOp::Owned(original);
                }
                f.core.commands[head] = Some(command);
                f.core.retire(f.plan.as_ref().unwrap(), cursor);
                return Err(Error::Busy);
            }
            Err(Error::Device(_)) => return Ok(lose(env, owner)),
            result => {
                if let Operation::Upload {
                    resource, level, ..
                } = &*command.operation
                {
                    release_upload(env, owner, *resource, *level, false);
                }
                let f = frame(env, owner);
                f.core.retire(
                    f.plan.as_ref().unwrap(),
                    Cursor {
                        ops: head + 1,
                        scissors: 0,
                    },
                );
                result?;
            }
        }
    }
}
fn lose(env: &mut Env<'_>, owner: Id) -> Completion {
    if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) {
        d.gpu_lost = true;
        d.frame.core.lose();
        d.frame.reset_prediction();
        d.frame.observe = None;
        d.frame.vertices.clear();
    }
    Completion::Command
}

fn submitted(
    env: &mut Env<'_>,
    owner: Id,
    node: Option<usize>,
    operation: &Operation,
    clip: Option<adv_device::surface::Rect>,
) {
    let Some(image) = damage::image(operation) else {
        return;
    };
    let area = clip.unwrap_or(adv_device::surface::Rect {
        x: 0,
        y: 0,
        w: image.width(),
        h: image.height(),
    });
    let area = match operation {
        Operation::Clear { rectangle, .. } | Operation::Upload { rectangle, .. } => {
            area.clipped(*rectangle)
        }
        Operation::Copy { region, .. } => area.clipped(*region),
        _ => area,
    };
    let vertices = match operation {
        Operation::Draw(d) => d
            .programmable
            .as_ref()
            .map_or(d.vertices.len() as u64, |p| {
                u64::from(p.vertex_count) * u64::from(p.instance_count)
            }),
        _ => 0,
    };
    let aspects = match operation {
        Operation::Clear {
            color,
            depth,
            stencil,
            ..
        } => {
            u8::from(color.is_some())
                | u8::from(depth.is_some()) << 1
                | u8::from(stencil.is_some()) << 2
        }
        _ => 7,
    };
    match operation {
        Operation::Clear {
            target,
            color: Some(color),
            ..
        } => {
            let f = frame(env, owner);
            let damage_area = node
                .and_then(|n| f.core.damage.write_bounds(n))
                .map_or(area, |r| area.clipped(r));
            for img in target.colors() {
                if let Some(readback) = f.readback_targets.get_mut(&img.id()) {
                    if damage_area == damage::full(img) {
                        readback.clear = Some(color.map(f64::to_bits));
                        readback.damage.clear();
                    } else {
                        readback.damage.add(damage_area.into());
                    }
                }
            }
        }
        Operation::Draw(d) if d.state.color_write != 0 => {
            let f = frame(env, owner);
            let damage_area = node
                .and_then(|n| f.core.damage.write_bounds(n))
                .map_or(area, |r| area.clipped(r));
            for (slot, img) in d.target.colors().enumerate() {
                let written = if slot == 0 {
                    d.programmable
                        .as_ref()
                        .is_none_or(|p| p.program.color_outputs & 1 != 0)
                } else {
                    d.programmable
                        .as_ref()
                        .is_some_and(|p| p.program.color_outputs & (1 << slot) != 0)
                };
                if written && let Some(readback) = f.readback_targets.get_mut(&img.id()) {
                    readback.damage.add(damage_area.into());
                }
            }
        }
        Operation::Upload { .. } | Operation::Copy { .. } => {
            let f = frame(env, owner);
            let damage_area = node
                .and_then(|n| f.core.damage.write_bounds(n))
                .map_or(area, |r| area.clipped(r));
            if let Some(readback) = f.readback_targets.get_mut(&image.id()) {
                readback.damage.add(damage_area.into());
            }
        }
        _ => {}
    }
    let (f, counters) = frame_and_counters(env, owner);
    f.core.submitted(
        node,
        (hash(image.id()), (image.width(), image.height())),
        area,
        aspects,
        vertices,
        counters,
    );
}
fn clear_upload_lock(env: &mut Env<'_>, resource: Id, level: Option<u32>, dirty: bool) {
    if let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.sys.objects, resource) {
        if let Some(n) = level {
            if let Some(l) = r.levels.get_mut(n as usize) {
                l.lock = None;
                if dirty {
                    l.mark_all();
                }
            }
        } else {
            r.lock = None;
            if dirty {
                r.offscreen_shadow = None;
            }
        }
    }
    if dirty {
        resources::invalidate_hot_texture(env, resource);
    }
}
fn release_upload(env: &mut Env<'_>, owner: Id, resource: Id, level: Option<u32>, dirty: bool) {
    let held = &mut frame(env, owner).held_uploads;
    if let Some(n) = held.iter().position(|v| *v == (resource, level)) {
        held.swap_remove(n);
        clear_upload_lock(env, resource, level, dirty);
    }
}
pub(super) fn unlock(env: &mut Env<'_>, owner: Id, token: u64) {
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) else {
        unreachable!()
    };
    if d.frame.active == Some(token) {
        if d.queries.active != 0 {
            query_pixels(&d.frame, &mut d.queries);
        }
        let f = &mut d.frame;
        let held = std::mem::take(&mut f.held_uploads);
        f.active = None;
        f.core.end(f.plan.take());
        // A selective flush (including a Busy handoff) can leave earlier
        // writes queued. Only queries before the oldest survivor are ready.
        d.queries.submitted = f
            .core
            .commands
            .first()
            .and_then(Option::as_ref)
            .map_or(d.queries.issued, |command| command.prior_queries);
        d.queries.scanned = f.core.commands.len();
        if f.core.commands.is_empty() {
            f.vertices.clear();
        }
        for (resource, level) in held {
            clear_upload_lock(env, resource, level, true);
        }
    }
}
pub(super) fn cancel(env: &mut Env<'_>, operation: &Operation) {
    if let Operation::Flush { owner, token, .. } | Operation::Present { owner, token, .. } =
        operation
        && matches!(
            com(env).get_identity(&env.sys.objects, *owner),
            Some(Payload::Device(_))
        )
    {
        let f = frame(env, *owner);
        if f.active == Some(*token) {
            f.active = None;
            f.core.cancel();
            f.reset_prediction();
            f.observe = None;
            f.last_copy = None;
            f.readback_targets.clear();
            f.plan = None;
            f.rotate = false;
            f.verify_image = None;
            f.presented = None;
            if let Some(ticket) = f.readback.take() {
                ticket.cancel();
            }
            f.job = None;
            let held = std::mem::take(&mut f.held_uploads);
            for (resource, level) in held {
                clear_upload_lock(env, resource, level, true);
            }
            if let Operation::Present {
                target: swapchain::SwapTarget::Additional(chain_id),
                ..
            } = operation
                && let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                    com(env).get_identity_mut(&mut env.sys.objects, *chain_id)
            {
                chain.last_copy = None;
            }
        }
    }
}
/// Who reads `resource` back and its content, while text records are on.
pub(super) fn text_source(
    env: &Env<'_>,
    resource: Id,
) -> Option<(crate::text::Noter, crate::record::ResourceKey)> {
    Some((
        crate::text::Noter::new(env)?,
        key::content(env, resource, None, 0),
    ))
}

/// What an operation reads that its damage effects do not name.
fn text_origin(operation: &Operation) -> crate::text::Origin {
    match operation {
        Operation::Upload { guest, .. } => crate::text::Origin {
            upload: *guest,
            copy: None,
        },
        Operation::Copy {
            source,
            rectangle,
            region,
            filter,
            ..
        } => {
            let (scale, offset) = adv_device::gpu::BlitMapping::between(*rectangle, *region)
                .sampling(*filter, [source.width(), source.height()]);
            crate::text::Origin {
                upload: None,
                copy: Some(adv_machine::text_records::Map { scale, offset }),
            }
        }
        _ => Default::default(),
    }
}

/// Keep the command flush, any dirty uploads and the final publication under
/// the same admission policy. No guest code runs until this call returns.
pub(super) fn try_present(
    env: &mut Env<'_>,
    owner: Id,
    submit: impl FnOnce(&mut Env<'_>) -> Outcome,
) -> Outcome {
    let Some(gpu) = env.ext.get::<State>().gpu.as_ref() else {
        return Outcome::Return(UNAVAILABLE);
    };
    let previous = gpu.replace_nonblocking_admission(true);
    frame(env, owner).nonblocking = true;
    let result = submit(env);
    frame(env, owner).nonblocking = false;
    env.ext
        .get::<State>()
        .gpu
        .as_ref()
        .unwrap()
        .replace_nonblocking_admission(previous);
    result
}

/// A busy encoder retains the unexecuted command suffix. Once published,
/// diagnostic readback must resume internally instead of presenting twice.
pub(super) fn retry_present(env: &mut Env<'_>, owner: Id, operation: &Operation) -> bool {
    let f = frame(env, owner);
    if !f.nonblocking || f.presented.is_some() {
        return false;
    }
    cancel(env, operation);
    true
}

pub(super) fn present_operation(
    env: &mut Env<'_>,
    owner: Id,
    target: swapchain::SwapTarget,
    hwnd: u32,
    surface: u32,
    deadline: Option<u64>,
    repeat_slot: Option<pacing::Slot>,
    copy: Option<presentation::Copy>,
) -> Outcome {
    dirty::flush_all(env, owner, move |env| {
        if crate::text::on(env) {
            note_present(env, owner, target, copy);
        }
        let token = token(env, owner);
        dispatch_now(
            env,
            owner,
            Operation::Present {
                owner,
                target,
                hwnd,
                token,
                surface,
                deadline,
                repeat_slot,
                copy,
            },
        )
    })
}

/// Note for text records that the swap chain shows its back buffer in its window.
fn note_present(
    env: &Env<'_>,
    owner: Id,
    target: swapchain::SwapTarget,
    copy: Option<presentation::Copy>,
) {
    let (back_buffer, p) = match target {
        swapchain::SwapTarget::Implicit => {
            let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, owner) else {
                return;
            };
            let Some(back_buffer) = d.all_back_buffers().next() else {
                return;
            };
            (back_buffer, d.parameters)
        }
        swapchain::SwapTarget::Additional(chain_id) => {
            let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                com(env).get_identity(&env.sys.objects, chain_id)
            else {
                return;
            };
            let Some(back_buffer) = chain.all_back_buffers().next() else {
                return;
            };
            (back_buffer, chain.parameters)
        }
    };
    let whole = |w, h| adv_device::surface::Rect { x: 0, y: 0, w, h };
    let (destination, map) = match copy {
        Some(copy) => match copy.mapping([p.BackBufferWidth, p.BackBufferHeight]) {
            Some(rects) => rects,
            None => return,
        },
        // A flip shows the whole back buffer over the whole client area.
        None => {
            let provider = env.ext.get::<State>().provider;
            let Some((w, h)) = (provider.window)(env.ext, &env.sys.objects, p.hDeviceWindow, None)
            else {
                return;
            };
            let destination = whole(w, h);
            let Some(map) =
                crate::text::rect_map(destination, whole(p.BackBufferWidth, p.BackBufferHeight))
            else {
                return;
            };
            (destination, map)
        }
    };
    let source = key::content(env, back_buffer, None, 0);
    let source = crate::text::resource(source);
    crate::text::presented(env, source, p.hDeviceWindow, destination, map);
}

pub(super) fn present(env: &mut Env<'_>, operation: &Operation) -> Result<Completion, Error> {
    let Operation::Present {
        owner,
        target,
        hwnd,
        token,
        surface,
        deadline,
        repeat_slot,
        copy,
    } = operation
    else {
        unreachable!()
    };
    env.ext
        .get::<State>()
        .gpu
        .as_ref()
        .ok_or_else(|| Error::Unavailable("D3D9 GPU is absent".into()))?
        .check()?;
    enter(env, *owner, *token, Reason::Present)?;
    let flip = presentation::prepare_flip(env, *owner, *target)?;
    let presentation = hash((hwnd, surface, copy.map(presentation::Copy::key)));
    let copy_baseline = copy.map(|copy| (*surface, copy));
    let verify = env.ext.get::<State>().verify_frames;
    let output = env.ext.get::<State>().provider.presentation_serial;
    let (submitted, last_copy) = match target {
        swapchain::SwapTarget::Implicit => {
            let f = frame(env, *owner);
            (f.submitted, f.last_copy)
        }
        swapchain::SwapTarget::Additional(chain_id) => {
            match com(env).get_identity(&env.sys.objects, *chain_id) {
                Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) => {
                    (chain.submitted, chain.last_copy)
                }
                _ => return Err(Error::Invalid("swap chain no longer exists".into())),
            }
        }
    };
    let serial = submitted.and_then(|front| output(env.ext, *hwnd, front));
    // A tap can end between Presents. Discard the run it interrupted,
    // including a long static image, before observing the new one.
    let interrupted = pacing::take_input(env.ext);
    let f = frame(env, *owner);
    if interrupted || flip || verify || !f.core.same_output(presentation, serial) {
        f.cadence = pacing::Cadence::default();
    }
    let repeat = !flip && f.core.repeated(presentation, serial);
    if repeat && !verify {
        // A Present with no backbuffer work can itself be a guest clock.
        let repeat_slot = repeat_slot.filter(|_| {
            let back = match target {
                swapchain::SwapTarget::Implicit => {
                    match com(env).get_identity(&env.sys.objects, *owner) {
                        Some(Payload::Device(d)) => d.back_buffer,
                        _ => None,
                    }
                }
                swapchain::SwapTarget::Additional(chain_id) => {
                    match com(env).get_identity(&env.sys.objects, *chain_id) {
                        Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) => {
                            chain.back_buffer
                        }
                        _ => None,
                    }
                }
            };
            let Some(id) = back else {
                return false;
            };
            let content = key::content(env, id, None, 0);
            let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, *owner) else {
                return false;
            };
            d.frame.core.contents.had_base(&content)
        });
        let provider = env.ext.get::<State>().provider;
        // COPY presents the preserved destination, even on an elided frame.
        let front = submitted.unwrap();
        let serial = (provider.repeat)(env.ext, front)?;
        env.ext.get_mut::<State>().frames.eliminated_frames += 1;
        finish(
            env,
            *owner,
            *target,
            *token,
            presentation,
            copy_baseline,
            Some(serial),
        );
        let cadence = &mut frame(env, *owner).cadence;
        if let Some(slot) = repeat_slot {
            let extra = cadence.extra();
            if extra != 0 {
                return Ok(Completion::Repeated {
                    serial,
                    deadline: *deadline,
                    extension: pacing::Extension { slot, extra },
                });
            }
        } else {
            cadence.publish(false);
        }
        return Ok(Completion::Presented(serial, *deadline));
    }
    if frame(env, *owner).plan.is_none() {
        let state = env.ext.get::<State>();
        let provider = state.provider;
        let granularity = state.gpu.as_ref().map_or((1, 1), |gpu| {
            gpu.device().caps().limits.render_area_granularity
        });
        let image = (provider.target)(env.ext, *surface).unwrap().image;
        let slot = hash(image.id());
        let size = (image.width(), image.height());
        let (f, counters) = frame_and_counters(env, *owner);
        // A DONOTWAIT retry can follow other guest draws. Execute whole commands
        // on the same target so abandoning this plan preserves the completed prefix.
        let full = verify || f.nonblocking;
        let plan = f
            .core
            .plan(record::Reason::Present { slot, full }, granularity);
        f.rotate = !matches!(target, swapchain::SwapTarget::Additional(_))
            && !flip
            && !f.nonblocking
            && f.core.rotatable(slot);
        if verify && copy.is_none() {
            f.verify_image = Some(image);
        }
        let force = flip || submitted.is_none() || f.core.force_present();
        f.core.present_damage(
            &plan,
            size,
            copy.is_some(),
            |delta, current| {
                if let Some(copy) = copy {
                    // The private front survives intervening publications. The
                    // surface provider handles a change of published source.
                    copy.damage(
                        last_copy.map(|(_, copy)| copy),
                        delta,
                        current
                            && !flip
                            && delta.is_some()
                            && last_copy.is_some_and(|(old, _)| old == *surface),
                    )
                } else if force {
                    adv_device::surface::Region::whole(size)
                } else {
                    delta
                        .cloned()
                        .unwrap_or_else(|| adv_device::surface::Region::empty(size))
                }
            },
            counters,
        );
        f.plan = Some(plan);
    }
    flush(env, *owner, *token, Reason::Present)?;
    if matches!(com(env).get_identity(&env.sys.objects,*owner),Some(Payload::Device(d)) if d.gpu_lost)
    {
        unlock(env, *owner, *token);
        return Err(Error::Device("recorded D3D9 device lost".into()));
    }
    let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, *owner) else {
        unreachable!()
    };
    if d.frame.presented.is_none() {
        env.ext
            .get::<State>()
            .gpu
            .as_ref()
            .ok_or_else(|| Error::Unavailable("D3D9 GPU is absent".into()))?
            .admit_present_with_limit(d.max_latency, false)?;
        let completion = Payload::encode(env, operation)?;
        let Completion::Presented(serial, _) = completion else {
            unreachable!()
        };
        let front = if copy.is_some() {
            match target {
                swapchain::SwapTarget::Implicit => {
                    let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, *owner)
                    else {
                        unreachable!()
                    };
                    d.front.unwrap()
                }
                swapchain::SwapTarget::Additional(chain_id) => {
                    let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                        com(env).get_identity(&env.sys.objects, *chain_id)
                    else {
                        unreachable!()
                    };
                    chain.front.unwrap()
                }
            }
        } else {
            *surface
        };
        match target {
            swapchain::SwapTarget::Implicit => {
                if let Some(Payload::Device(d)) =
                    com(env).get_identity_mut(&mut env.sys.objects, *owner)
                {
                    d.frame.submitted = Some(front);
                }
            }
            swapchain::SwapTarget::Additional(chain_id) => {
                if let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                    com(env).get_identity_mut(&mut env.sys.objects, *chain_id)
                {
                    chain.submitted = Some(front);
                }
            }
        }
        let visible = output(env.ext, *hwnd, front).map(|_| serial);
        frame(env, *owner).presented = Some((completion, visible));
    }
    if verify {
        verify_pixels(env, *owner, *target, *surface, copy.is_some(), repeat)?;
    }
    let (completion, serial) = frame(env, *owner).presented.take().unwrap();
    frame(env, *owner)
        .cadence
        .publish(serial.is_some() && repeat_slot.is_some());
    finish(
        env,
        *owner,
        *target,
        *token,
        presentation,
        copy_baseline,
        serial,
    );
    if flip {
        if matches!(target, swapchain::SwapTarget::Implicit) {
            frame(env, *owner).baseline = None;
        }
        presentation::flip(env, *owner, *target, copy.is_some());
    }
    Ok(completion)
}
fn finish(
    env: &mut Env<'_>,
    owner: Id,
    target: swapchain::SwapTarget,
    token: u64,
    presentation: u128,
    copy: Option<(u32, presentation::Copy)>,
    serial: Option<u64>,
) {
    let (f, counters) = frame_and_counters(env, owner);
    f.core.finish_metrics(counters);
    unlock(env, owner, token);
    match target {
        swapchain::SwapTarget::Implicit => {
            let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner)
            else {
                unreachable!()
            };
            d.present_count = d.present_count.wrapping_add(1);
            d.frame.last_copy = copy;
        }
        swapchain::SwapTarget::Additional(chain_id) => {
            if let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                com(env).get_identity_mut(&mut env.sys.objects, chain_id)
            {
                chain.present_count = chain.present_count.wrapping_add(1);
                chain.last_copy = copy;
            }
        }
    }
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) else {
        unreachable!()
    };
    let f = &mut d.frame;
    f.predict_readback();
    f.core.finish(presentation, serial);
    f.rotate = false;
    f.verify_image = None;
    f.reuse.finish();
    env.ext.get_mut::<State>().indices.finish();
}
fn verify_pixels(
    env: &mut Env<'_>,
    owner: Id,
    target: swapchain::SwapTarget,
    surface: u32,
    copy: bool,
    repeat: bool,
) -> Result<(), Error> {
    use adv_sync::background::{Priority, Task};
    let state = env.ext.get::<State>();
    let sender = state.sender.clone().ok_or_else(|| {
        Error::Unavailable("frame verification requires the background service".into())
    })?;
    let wake = state.wake.clone();
    let provider = state.provider;
    if frame(env, owner).readback.is_none() {
        let surface = if copy {
            match target {
                swapchain::SwapTarget::Implicit => {
                    match com(env).get_identity(&env.sys.objects, owner) {
                        Some(Payload::Device(d)) => d.front.unwrap(),
                        _ => unreachable!(),
                    }
                }
                swapchain::SwapTarget::Additional(chain_id) => {
                    match com(env).get_identity(&env.sys.objects, chain_id) {
                        Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) => {
                            chain.front.unwrap()
                        }
                        _ => unreachable!(),
                    }
                }
            }
        } else {
            surface
        };
        let image = if let Some(image) = frame(env, owner).verify_image.clone() {
            image
        } else {
            (provider.target)(env.ext, surface)
                .ok_or_else(|| Error::Invalid("verification image missing".into()))?
                .image
        };
        let mut ticket = env
            .ext
            .get_mut::<State>()
            .gpu
            .as_mut()
            .unwrap()
            .readback(&image, wake)?;
        let job = Task::new(ticket.take_completion_job().unwrap())
            .finish_on_shutdown()
            .without_wake();
        let f = frame(env, owner);
        f.readback = Some(ticket);
        f.job = Some(job);
    }
    if let Some(job) = frame(env, owner).job.take() {
        match sender.borrow_mut().try_submit(Priority::Urgent, job) {
            Ok(_) => {}
            Err(std::sync::mpsc::TrySendError::Full(job)) => {
                frame(env, owner).job = Some(job);
                return Err(Error::Busy);
            }
            Err(_) => return Err(Error::Device("frame verification service stopped".into())),
        }
    }
    let (f, counters) = frame_and_counters(env, owner);
    let ticket = f.readback.as_mut().unwrap();
    let Some(pixels) = ticket.poll() else {
        return Err(Error::Busy);
    };
    let pixels = (ticket.width, ticket.height, pixels?);
    f.readback = None;
    if f.core.verify(pixels, repeat, counters) {
        log::warn!("D3D9 frame pixel verification mismatch outside damage");
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
impl Recording {
    fn commands(&self) -> impl DoubleEndedIterator<Item = &Operation> {
        self.core
            .commands
            .iter()
            .flatten()
            .map(|command| &*command.operation)
    }

    pub(super) fn force_limit(&mut self) {
        self.core.set_bytes(64 * 1024 * 1024);
    }
}

#[cfg(test)]
pub(super) fn command_keys(env: &mut Env<'_>, pointer: u32) -> Vec<u128> {
    let owner = com(env)
        .identity::<Payload>(&env.sys.objects, pointer)
        .unwrap();
    let commands = std::mem::take(&mut frame(env, owner).core.commands);
    let mut keys = Vec::new();
    for mut command in commands.into_iter().flatten() {
        let prepared = key::prepare(env, owner, (*command.operation).clone())
            .ok()
            .unwrap();
        keys.push(prepared.key);
        command.operation = PayloadOp::Owned(prepared.operation);
        frame(env, owner).core.commands.push(Some(command));
    }
    keys
}
