//! Ordered admission, observation and retirement of neutral recording payloads.
use super::*;
use adv_device::surface::{Rect, Region};
use key::hash;
use smallvec::SmallVec;
use std::{marker::PhantomData, sync::OnceLock};

pub(crate) struct Op<'a, P> {
    pub payload: P,
    pub effects: damage::Input<'a>,
    pub bytes: usize,
    pub fresh: bool,
    pub reuse: Option<Reuse<'a>>,
    pub trace: Option<&'a AdmissionTrace<'a>>,
}

/// A command's retained preparation: the slot this occurrence fills, and the
/// core of an earlier occurrence that met other destination versions.
#[derive(Clone, Copy)]
pub(crate) struct Reuse<'a> {
    pub saved: &'a OnceLock<reuse::Saved>,
    pub core: Option<&'a Arc<reuse::Core>>,
}

type AdmissionTrace<'a> = dyn Fn(usize, bool, &Contents) + 'a;

pub(crate) struct Admitted {
    pub key_hashes: u64,
    #[cfg(feature = "d3d9-counters")]
    reused: bool,
    undo: Option<Undo>,
}
struct Undo {
    bytes: usize,
    contents: Vec<(ResourceKey, Option<u128>, bool)>,
}
impl Admitted {
    #[cfg(feature = "d3d9-counters")]
    /// Whether the admission reused an earlier preparation instead of recording.
    pub fn reused(&self) -> bool {
        self.reused
    }

    pub fn at_limit(&self) -> bool {
        self.undo.is_some()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Reason {
    Present { slot: u128, full: bool },
    Readback(ResourceKey),
    Query,
    Map,
    Wait,
    CommandLimit,
    Barrier,
    Release,
}

pub(crate) enum Forgotten {
    Subresource(ResourceKey),
    Allocation((u64, u64)),
}
impl From<ResourceKey> for Forgotten {
    fn from(key: ResourceKey) -> Self {
        Self::Subresource(key)
    }
}
impl From<(u64, u64)> for Forgotten {
    fn from(allocation: (u64, u64)) -> Self {
        Self::Allocation(allocation)
    }
}

/// Moves `items[order[n]]` to `n` for every `n`.
pub(super) fn permute<T>(items: &mut [T], order: &[usize]) {
    for n in 0..order.len() {
        // An item swapped out of an earlier place is where that place's went.
        let mut from = order[n];
        while from < n {
            from = order[from];
        }
        items.swap(n, from);
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Cursor {
    pub ops: usize,
    pub scissors: usize,
}

pub(crate) struct Plan<P> {
    selected: Option<damage::Selection>,
    clipped: bool,
    pub promotions: [u64; 2],
    pub dead_passes: u64,
    payload: PhantomData<fn() -> P>,
}

enum Action<'a> {
    Discard,
    Defer,
    Execute(Option<&'a [ResourceKey]>),
}

pub(crate) struct Planned<'a, P> {
    pub payload: &'a P,
    pub scissors: Option<SmallVec<[Rect; 8]>>,
    pub effective_scissors: Option<SmallVec<[Rect; 8]>>,
    pub clear_mask: u8,
    pub node: Option<usize>,
    pub retains_aspects: bool,
}
impl<P> Plan<P> {
    fn action(&self, recording: &Recording<P>, n: usize) -> Action<'_> {
        if recording.passes.skip(n) {
            Action::Discard
        } else if let (Some(selected), Some(node)) = (&self.selected, recording.nodes[n]) {
            match selected.get(&node) {
                Some(contents) => Action::Execute(Some(contents)),
                None => Action::Defer,
            }
        } else {
            Action::Execute(None)
        }
    }

    /// An entry's payload and scissors in API order. The recording's cursor
    /// identifies the first entry and scissor still to be executed.
    pub fn at<'a>(&self, recording: &'a Recording<P>, n: usize) -> Option<Planned<'a, P>> {
        let payload = recording.commands.get(n)?.as_ref()?;
        let Action::Execute(selected) = self.action(recording, n) else {
            return None;
        };
        let node = recording.nodes[n];
        let clear_mask = recording.passes.clear_mask(n)
            & selected.map_or(7, |keys| keys.iter().fold(0, |mask, key| mask | 1 << key.2));
        let (scissors, effective_scissors) = if self.clipped {
            let scissors = node
                .and_then(|node| recording.damage.clip(node))
                .map(|clips| {
                    clips
                        .iter()
                        .copied()
                        .filter(|&clip| !recording.passes.outside_damage(n, clip))
                        .collect()
                });
            let effective = node
                .and_then(|node| recording.damage.effective_clip(node))
                .map(|clips| {
                    clips
                        .iter()
                        .copied()
                        .filter(|&clip| !recording.passes.outside_damage(n, clip))
                        .collect()
                });
            (scissors, effective)
        } else {
            (None, None)
        };
        Some(Planned {
            payload,
            scissors,
            effective_scissors,
            clear_mask,
            node,
            retains_aspects: recording.passes.retains_aspects(n, selected),
        })
    }
}

#[cfg(test)]
type TestExecutionPlan = Vec<(bool, u8, Option<Vec<Rect>>)>;

pub(crate) struct Recording<P> {
    pub commands: Vec<Option<P>>,
    #[cfg(test)]
    pub command_identities: Vec<u128>,
    #[cfg(test)]
    pub test_plan: Option<TestExecutionPlan>,
    nodes: Vec<Option<usize>>,
    passes: passes::Plan,
    pub damage: damage::Analysis,
    pub contents: Contents,
    pub cursor: Cursor,
    pub partial: bool,
    bytes: usize,
    upload: u128,
    last: Option<u128>,
    last_serial: Option<u64>,
    verdict: Option<bool>,
    output_slot: Option<u128>,
    executed: HashMap<u128, Region>,
    pub verify_region: Option<Region>,
    pub previous: Option<(u32, u32, Vec<u8>)>,
}

impl<P> Default for Recording<P> {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            #[cfg(test)]
            command_identities: Vec::new(),
            #[cfg(test)]
            test_plan: None,
            nodes: Vec::new(),
            passes: passes::Plan::default(),
            damage: damage::Analysis::default(),
            contents: Contents::default(),
            cursor: Cursor::default(),
            partial: false,
            bytes: 0,
            upload: 0,
            last: None,
            last_serial: None,
            verdict: None,
            output_slot: None,
            executed: HashMap::default(),
            verify_region: None,
            previous: None,
        }
    }
}

impl<P> Recording<P> {
    #[cfg(feature = "d3d9-counters")]
    pub fn effect_bytes(reads: usize) -> usize {
        passes::Plan::bytes(reads)
    }

    fn would_flush(&self, bytes: usize) -> bool {
        self.commands.len() + 1 >= 4096 || self.bytes + bytes >= 64 * 1024 * 1024
    }

    pub fn admit(&mut self, op: Op<'_, P>) -> Admitted {
        // A nonblocking Present can be retried after additional draws.
        self.verdict = None;
        let p = &op.effects;
        let retained = op.reuse.and_then(|r| r.saved.get());
        let shared = retained.filter(|saved| {
            p.writes
                .iter()
                .zip(&saved.destinations)
                .all(|((key, _), old)| {
                    self.damage.independent(key) || self.contents.get(key).copied() == *old
                })
        });
        // Retained preparations share the payload of an earlier frame.
        let bytes = if op
            .reuse
            .is_some_and(|r| retained.is_some() || r.core.is_some())
        {
            0
        } else {
            op.bytes
        };
        if let Some(trace) = op.trace {
            trace(self.commands.len(), shared.is_some(), &self.contents);
        }
        let undo = self.would_flush(bytes).then(|| Undo {
            bytes,
            contents: p
                .writes
                .iter()
                .map(|(key, _)| {
                    (
                        *key,
                        self.contents.get(key).copied(),
                        self.contents.had_base(key),
                    )
                })
                .collect(),
        });
        let destinations: Option<SmallVec<[_; 1]>> =
            op.reuse.filter(|r| r.saved.get().is_none()).map(|_| {
                p.writes
                    .iter()
                    .map(|(key, _)| self.contents.get(key).copied())
                    .collect()
            });
        let set = if shared.is_none() {
            self.damage.read_set(p, &self.contents)
        } else {
            None
        };
        let read_versions: damage::Inputs<_> = if let Some(set) = &set {
            set.versions.clone()
        } else if shared.is_none() {
            p.reads
                .iter()
                .map(|key| self.contents.get(key).copied())
                .collect()
        } else {
            damage::Inputs::Empty
        };
        // An earlier occurrence's core holds while this one reads the same versions.
        let core = if shared.is_some() {
            None
        } else {
            op.reuse
                .and_then(|r| r.core.or(retained.map(|saved| &saved.core)))
                .filter(|core| *core.pass.read_versions == *read_versions)
        };
        let mut key_hashes = 0;
        let mut keys = None;
        let (command, attachment, damage) = if let Some(saved) = shared {
            self.damage
                .replay(&saved.core.damage, &saved.keys, p.slot, &self.contents);
            (saved.core.command, saved.core.attachment, None)
        } else if let Some(core) = core {
            let occurrence = self
                .damage
                .keys(p, [core.command, core.attachment], &self.contents);
            self.damage
                .replay(&core.damage, &occurrence, p.slot, &self.contents);
            keys = Some(occurrence);
            (core.command, core.attachment, None)
        } else {
            key_hashes += 1;
            let command = if p.reads.len() < 2 {
                hash((p.key, p.reads, &*read_versions))
            } else {
                let digest = set
                    .as_ref()
                    .map_or_else(|| hash((p.reads, &*read_versions)), |set| set.digest);
                hash((p.key, digest))
            };
            let attachment = p.attachment_command(command, &read_versions);
            let damage = self.damage.record(
                p,
                [command, attachment],
                &self.contents,
                &read_versions,
                set.as_deref(),
                destinations.is_some(),
            );
            let damage = damage.map(|(damage, occurrence)| {
                keys = Some(occurrence);
                damage
            });
            (command, attachment, damage)
        };
        let mut outputs = SmallVec::new();
        for (n, &(key, overwrite)) in p.writes.iter().enumerate() {
            let command = p.write_key(key, if key.2 == 0 { command } else { attachment });
            let slot = self.contents.resolve(key);
            let old = self.contents.slots[slot].1.unwrap_or(0);
            if self.contents.slots[slot].2.is_none() {
                self.contents.slots[slot].2 = Some(old);
                self.contents.touched.push(slot);
            }
            let next = if op.fresh {
                self.upload = self
                    .upload
                    .checked_add(1)
                    .expect("upload content exhausted");
                self.upload
            } else if let Some(saved) =
                shared.filter(|saved| saved.destinations[n].unwrap_or(0) == old)
            {
                saved.outputs[n]
            } else {
                key_hashes += 1;
                if overwrite {
                    hash((key, command))
                } else {
                    hash((old, command))
                }
            };
            self.contents.slots[slot].1 = Some(next);
            if destinations.is_some() {
                outputs.push(next);
            }
        }
        if let Some(saved) = shared {
            self.passes.replay(saved.core.pass.clone());
        } else if let Some(core) = core {
            self.passes.replay(core.pass.clone());
            if let (Some(r), Some(destinations)) = (op.reuse, destinations) {
                let _ = r.saved.set(reuse::Saved {
                    core: core.clone(),
                    keys: keys.unwrap(),
                    destinations,
                    outputs,
                });
            }
        } else {
            let reads = match set {
                Some(set) => damage::Inputs::Many(set.keys.clone()),
                None => p.reads.iter().copied().collect(),
            };
            let pass = self.passes.record(
                p.kind,
                reads,
                read_versions,
                SmallVec::from_slice(p.writes),
                p.bounds,
                destinations.is_some(),
            );
            if let (Some(r), Some(destinations)) = (op.reuse, destinations) {
                let _ = r.saved.set(reuse::Saved {
                    core: Arc::new(reuse::Core {
                        command,
                        attachment,
                        damage: damage.unwrap(),
                        pass: pass.unwrap(),
                    }),
                    keys: keys.unwrap(),
                    destinations,
                    outputs,
                });
            }
        }
        self.bytes += bytes;
        self.commands.push(Some(op.payload));
        self.nodes.push(self.damage.len().checked_sub(1));
        #[cfg(test)]
        self.command_identities.push(command);
        Admitted {
            key_hashes,
            #[cfg(feature = "d3d9-counters")]
            reused: shared.is_some() || core.is_some(),
            undo,
        }
    }

    /// A continuation that cannot be parked rejects only the new admission.
    pub fn reject(&mut self, admitted: Admitted) -> P {
        let Undo { bytes, contents } = admitted.undo.unwrap();
        let rejected = self.commands.pop().unwrap().unwrap();
        #[cfg(test)]
        self.command_identities.pop();
        self.nodes.pop();
        self.passes.truncate(self.commands.len());
        self.invalidate_damage();
        self.bytes -= bytes;
        for (key, old, had_base) in contents {
            self.contents.restore(key, old, had_base);
        }
        rejected
    }

    pub fn observes(&self, key: ResourceKey, verify: bool) -> bool {
        if !verify && self.damage.settled(&key) {
            return false;
        }
        self.commands[self.cursor.ops..]
            .iter()
            .zip(&self.nodes[self.cursor.ops..])
            .any(|(op, node)| op.is_some() && node.is_none_or(|n| self.damage.pending(n, &key)))
    }

    pub fn plan(&mut self, reason: Reason, granularity: (u32, u32)) -> Plan<P> {
        let mut plan = self.unclipped_plan();
        match reason {
            Reason::Present { slot, full } => {
                plan.clipped = !full;
                if !full && !self.partial && self.cursor.ops == 0 {
                    plan.dead_passes = self.passes.plan();
                }
                plan.promotions =
                    self.damage
                        .plan(self.last.is_none(), slot, granularity, &self.contents);
                self.output_slot = Some(slot);
                #[cfg(test)]
                if let Some(plan) = &mut self.test_plan {
                    plan.extend(self.nodes.iter().enumerate().map(|(n, node)| {
                        (
                            self.passes.skip(n),
                            self.passes.clear_mask(n),
                            node.and_then(|node| self.damage.clip(node).map(<[_]>::to_vec)),
                        )
                    }));
                }
            }
            Reason::Readback(target) => {
                plan.selected = Some(self.damage.closure(target, &self.nodes))
            }
            Reason::Map | Reason::Barrier | Reason::Release => self.invalidate_damage(),
            Reason::Query | Reason::Wait | Reason::CommandLimit => (),
        }
        plan
    }

    pub fn unclipped_plan(&self) -> Plan<P> {
        Plan {
            selected: None,
            clipped: false,
            promotions: [0; 2],
            dead_passes: 0,
            payload: PhantomData,
        }
    }

    /// The cursor names the completed prefix and the completed scissors of
    /// the next operation. A selective readback leaves other writes queued.
    pub fn retire(&mut self, plan: &Plan<P>, executed: Cursor) {
        for n in self.cursor.ops..executed.ops {
            match plan.action(self, n) {
                Action::Discard => self.commands[n] = None,
                Action::Defer => (),
                Action::Execute(selected) => {
                    if let Some(node) = self.nodes[n] {
                        self.damage.executed(node, selected);
                    }
                    if !self.passes.retains_aspects(n, selected) {
                        self.commands[n] = None;
                    }
                    self.partial = true;
                }
            }
        }
        self.cursor = executed;
    }

    pub fn end(&mut self, plan: Option<Plan<P>>) {
        if plan.is_some_and(|p| p.selected.is_some()) {
            let keep: Vec<_> = self.commands.iter().map(Option::is_some).collect();
            let mut iter = keep.iter().copied();
            self.commands.retain(|_| iter.next().unwrap());
            let mut iter = keep.iter().copied();
            self.nodes.retain(|_| iter.next().unwrap());
            self.passes.retain(&keep);
        } else {
            self.commands.clear();
            self.nodes.clear();
            self.passes.truncate(0);
        }
        self.cursor = Cursor::default();
        if self.commands.is_empty() {
            self.bytes = 0;
        }
    }

    pub fn node(&self, index: usize) -> Option<usize> {
        self.nodes[index]
    }

    pub fn can_merge(&self, first: usize, next: usize) -> bool {
        self.passes.can_merge(first, next)
    }

    /// The pixels a draw can change, including its rasterization margin.
    pub fn draw_bounds(&self, n: usize) -> Option<Rect> {
        self.passes.draw_bounds(n)
    }

    /// Execute the live draws from `start` in `order`, which holds each
    /// one's offset from `start`. Identities and damage stay per command.
    pub fn reorder(&mut self, start: usize, order: &[usize]) {
        let range = start..start + order.len();
        permute(&mut self.commands[range.clone()], order);
        permute(&mut self.nodes[range], order);
        self.passes.reorder(start, order);
    }

    pub fn forget(&mut self, resource: impl Into<Forgotten>) {
        let resource = resource.into();
        let matches = |key: &ResourceKey| match resource {
            Forgotten::Subresource(candidate) => candidate == *key,
            Forgotten::Allocation(allocation) => allocation == key.0,
        };
        if self.contents.forget(matches) {
            self.partial = true;
            self.last = None;
        }
        self.damage.forget(matches);
    }

    pub fn invalidate_damage(&mut self) {
        self.damage.invalidate();
        self.nodes.fill(None);
    }

    pub fn cancel(&mut self) {
        self.partial = true;
        self.passes.truncate(self.commands.len());
        self.last = None;
        self.invalidate_damage();
        self.verdict = None;
    }

    pub fn lose(&mut self) {
        self.damage.invalidate();
        self.commands.clear();
        self.nodes.clear();
        self.passes.truncate(0);
        self.cursor = Cursor::default();
    }

    pub fn same_output(&self, identity: u128, serial: Option<u64>) -> bool {
        !self.partial
            && self.last == Some(identity)
            && self.last_serial.is_some()
            && self.last_serial == serial
    }

    pub fn repeated(&mut self, identity: u128, serial: Option<u64>) -> bool {
        // A retry can follow another publisher even if the recorded writes
        // did not change. Recheck ownership on every attempt.
        self.same_output(identity, serial)
            && *self
                .verdict
                .get_or_insert_with(|| self.contents.unchanged())
    }

    pub fn force_present(&self) -> bool {
        self.last.is_none()
    }

    pub fn holds(&self, key: ResourceKey, slot: u128) -> bool {
        self.damage.holds(&key, slot)
    }

    pub fn overwritten(&self, key: ResourceKey) -> bool {
        self.damage.overwritten(&key)
    }

    pub fn rotatable(&self, slot: u128) -> bool {
        !self.force_present() && !self.partial && self.damage.rotatable(slot)
    }

    /// Whether the analysis knows what this frame changed on `slot`.
    pub fn tracks(&self, slot: u128) -> bool {
        self.damage.changed.contains_key(&slot)
    }

    /// Everything written to `content` on `slot` since its output was last
    /// published: `pending` from earlier frames and this frame's changes. A
    /// write whose changes the analysis lost counts as the whole output.
    pub fn written(
        &self,
        slot: u128,
        content: Option<&ResourceKey>,
        size: (u32, u32),
        pending: Option<Region>,
    ) -> Option<Region> {
        let changed = match self.damage.changed.get(&slot) {
            Some(changed) => changed.clone(),
            None if content.is_some_and(|key| self.contents.had_base(key)) => Region::whole(size),
            None => return pending,
        };
        Some(match pending {
            Some(mut pending) => {
                pending.union(&changed);
                pending
            }
            None => changed,
        })
    }

    pub fn present_damage(
        &mut self,
        plan: &Plan<P>,
        size: (u32, u32),
        copy: bool,
        published: impl FnOnce(Option<&Region>, bool) -> Region,
        counters: &mut Counters,
    ) {
        let force = self.force_present();
        let slot = self.output_slot.unwrap();
        let delta = self.damage.changed.get(&slot);
        self.verify_region = Some(published(delta, !force && !self.partial));
        trace::present(
            self.partial,
            force,
            copy,
            plan.promotions,
            &self.damage.execution,
        );
        let whole = if force {
            Some(1)
        } else if self.verify_region.as_ref().is_some_and(Region::is_whole) {
            Some(if self.partial {
                0
            } else if copy {
                2
            } else {
                3
            })
        } else {
            None
        };
        #[cfg(feature = "d3d9-counters")]
        {
            counters.eliminated_passes += plan.dead_passes;
        }
        if let Some(cause) = whole {
            counters.whole[cause] += 1;
        }
        counters.intermediate_promotions += plan.promotions[0];
        counters.promotions += plan.promotions[1];
        let executed = self
            .damage
            .execution
            .get(&slot)
            .filter(|region| !region.is_whole());
        if !plan.clipped || executed.is_none() {
            counters.full_executions += 1;
        } else {
            counters.clipped_executions += 1;
        }
        let area = executed.map_or(u64::from(size.0) * u64::from(size.1), Region::area);
        counters.clipped_area_sum += area as f64 / (f64::from(size.0) * f64::from(size.1));
    }

    pub fn submitted(
        &mut self,
        node: Option<usize>,
        (slot, size): (u128, (u32, u32)),
        area: Rect,
        aspects: u8,
        vertices: u64,
        counters: &mut Counters,
    ) {
        self.executed
            .entry(slot)
            .or_insert_with(|| Region::empty(size))
            .add(area.into());
        let repeated = node.is_some_and(|n| self.damage.submitted(n, area, aspects, vertices));
        counters.submissions += 1;
        counters.submitted_pixels += u64::from(area.w) * u64::from(area.h);
        counters.submitted_vertices += vertices;
        if repeated {
            counters.repeated_vertices += vertices;
        }
    }

    pub fn finish_metrics(&self, counters: &mut Counters) {
        let delta = self.output_slot.and_then(|s| self.damage.changed.get(&s));
        let executed = self
            .output_slot
            .and_then(|s| self.executed.get(&s))
            .cloned();
        let execution_area = executed.as_ref().map_or(0, Region::area);
        let extra = match (executed, delta) {
            (Some(mut r), Some(delta)) => {
                r.intersect(delta);
                execution_area - r.area()
            }
            _ => execution_area,
        };
        counters.presents += 1;
        counters.changed_pixels += delta.map_or(0, Region::area);
        counters.executed_pixels += execution_area;
        counters.extra_pixels += extra;
        #[cfg(feature = "d3d9-counters")]
        {
            counters.damage_pixels += self.verify_region.as_ref().map_or(0, Region::area);
        }
        trace::work(&self.damage.work, self.damage.planned);
        trace::frame_end();
    }

    pub fn finish(&mut self, identity: u128, serial: Option<u64>) {
        self.damage.finish();
        self.verify_region = None;
        self.output_slot = None;
        self.executed.clear();
        self.last = Some(identity);
        self.last_serial = serial;
        self.contents.reset();
        #[cfg(test)]
        self.command_identities.clear();
        self.partial = false;
        self.verdict = None;
    }

    pub fn verify(
        &mut self,
        pixels: (u32, u32, Vec<u8>),
        repeat: bool,
        counters: &mut Counters,
    ) -> bool {
        let mismatch = Self::verify_pixels(
            &mut self.previous,
            pixels,
            self.verify_region.as_ref().unwrap(),
            repeat,
        );
        counters.verification_mismatches += u64::from(mismatch);
        mismatch
    }

    pub fn verify_pixels(
        previous: &mut Option<(u32, u32, Vec<u8>)>,
        pixels: (u32, u32, Vec<u8>),
        damage: &Region,
        repeat: bool,
    ) -> bool {
        let mismatch = previous.as_ref().is_some_and(|previous| {
            previous.0 == pixels.0
                && previous.1 == pixels.1
                && pixels
                    .2
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(previous.2.as_chunks::<4>().0)
                    .enumerate()
                    .any(|(n, (a, b))| {
                        let (x, y) = (n as u32 % pixels.0, n as u32 / pixels.0);
                        a != b && (repeat || !damage.intersects(Rect { x, y, w: 1, h: 1 }.into()))
                    })
        });
        *previous = Some(pixels);
        mismatch
    }

    #[cfg(test)]
    pub fn set_bytes(&mut self, bytes: usize) {
        self.bytes = bytes;
    }

    #[cfg(test)]
    pub fn last_serial(&self) -> Option<u64> {
        self.last_serial
    }
}

#[cfg(test)]
#[path = "planner_tests.rs"]
mod tests;
