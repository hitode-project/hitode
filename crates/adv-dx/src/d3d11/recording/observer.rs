//! Follows resource contents across frames to find commands that only
//! reproduce what the GPU already holds.
//!
//! A version names the contents of one allocation. A command that repeats the
//! command at the same position of the previous frame, over inputs of the
//! same versions, gives its outputs the versions it gave them then. Every
//! other write gives a version that was never used. Commands are compared
//! field by field and byte by byte, never by a digest (GFX-REC-14). A changed
//! frame is then limited to the pixels that differ (`damage`).
//!
//! The stencil of an image has its own version once a command names an aspect.
//! A clear of the depth alone then replaces the depth and keeps the stencil.
//!
//! Frames that keep changing are not observed: commands pass through without
//! a comparison, a version, or a retained copy.

use super::{Command, ResourceKey};
use adv_device::surface::{Rect, Region};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

pub(super) type Allocation = (u64, u64);
/// An allocation, or the stencil of one.
pub(super) type Part = (Allocation, bool);

/// The aspects of an image with a stencil that a key names. A key without
/// them names everything in the allocation.
pub(in crate::d3d11) const DEPTH: u8 = 1;
pub(in crate::d3d11) const STENCIL: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::d3d11) struct Version(u64);

/// The most frames to leave unobserved after frames that kept changing.
const REST: u32 = 16;

#[derive(PartialEq, Eq)]
pub(super) struct Write {
    pub(super) part: Part,
    /// The contents the command draws over, unless it replaces them all.
    pub(super) over: Option<Version>,
}

pub(super) struct Entry {
    /// Released after execution unless a later frame can repeat it.
    pub(super) command: Option<Command>,
    pub(super) repeatable: bool,
    pub(super) needed: bool,
    /// Where to run a needed command that is not to run whole.
    pub(super) clips: SmallVec<[Rect; 4]>,
    /// The pixels it can write, and whether its vertices were asked.
    pub(super) bounds: Rect,
    pub(super) placed: bool,
    pub(super) reads: SmallVec<[(Part, Version); 4]>,
    pub(super) writes: SmallVec<[Write; 2]>,
    pub(super) results: SmallVec<[Version; 2]>,
}

pub(super) struct Contents {
    recorded: Version,
    /// What the GPU holds after every submitted command.
    pub(super) submitted: Version,
    /// The pending commands must run to update this allocation.
    pending: bool,
    /// The stencil has a version of its own.
    split: bool,
}

#[derive(Default)]
pub(super) struct Observer {
    last: u64,
    pub(super) versions: FxHashMap<Part, Contents>,
    pub(super) previous: Vec<Entry>,
    /// The version the last presentation showed.
    pub(super) shown: Option<Version>,
    /// Contents the decided commands leave, until they have been submitted.
    decided: Vec<(Part, Version)>,
    /// Commands of this frame that did not run, or ran for a small part.
    pub(super) saved: usize,
    /// Frames left unobserved, and how many the next changing frame adds.
    rest: u32,
    backoff: u32,
    /// A frame repeated since the last one that changed.
    rewarded: bool,
    /// Execute unnecessary commands too, for frame verification.
    pub(super) verify: bool,
    forgotten: FxHashSet<Allocation>,
}

impl Command {
    /// Whether its writes are everything it does and a later command can be
    /// compared to it.
    fn repeatable(&self) -> bool {
        match self {
            Self::Draw(draw) => draw.statistics.is_none() && draw.draw.repeatable(),
            Self::Resolve { .. } => true,
            Self::Transfer(transfer) => transfer.repeatable(),
            Self::Expand(_) | Self::Dispatch(_) | Self::GenerateMips(_) => false,
        }
    }

    pub(super) fn repeats(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Draw(a), Self::Draw(b)) => {
                a.draw.repeats(&b.draw)
                    && a.vertex.repeats(&b.vertex)
                    && a.fragment.repeats(&b.fragment)
            }
            (
                Self::Resolve {
                    source,
                    destination,
                },
                Self::Resolve {
                    source: from,
                    destination: to,
                },
            ) => source.same_view(from) && destination.same_view(to),
            (Self::Transfer(a), Self::Transfer(b)) => a.repeats(b),
            _ => false,
        }
    }
}

impl Observer {
    fn unique(&mut self) -> Version {
        self.last += 1;
        Version(self.last)
    }

    pub(super) fn resting(&self) -> bool {
        self.rest != 0
    }

    pub(super) fn recorded(&self, part: Part) -> Option<Version> {
        Some(self.versions.get(&part)?.recorded)
    }

    fn contents(&mut self, part: Part) -> &mut Contents {
        let unique = self.unique();
        self.versions.entry(part).or_insert(Contents {
            recorded: unique,
            submitted: unique,
            pending: false,
            split: false,
        })
    }

    #[cfg(test)]
    pub(super) fn version(&mut self, allocation: Allocation) -> Option<Version> {
        if self.resting() {
            return None;
        }
        let contents = self.contents((allocation, false));
        (!contents.split).then_some(contents.recorded)
    }

    pub(super) fn replaced(&mut self, allocation: Allocation) {
        for part in [(allocation, false), (allocation, true)] {
            let version = Version(self.last + 1);
            if let Some(contents) = self.versions.get_mut(&part) {
                self.last += 1;
                contents.recorded = version;
                contents.submitted = version;
            }
        }
    }

    /// The parts that `key` names.
    fn parts(&mut self, key: ResourceKey) -> SmallVec<[Part; 2]> {
        let (depth, stencil) = ((key.0, false), (key.0, true));
        let split = &mut self.contents(depth).split;
        *split |= key.2 != 0;
        match key.2 {
            DEPTH => smallvec::smallvec![depth],
            STENCIL => smallvec::smallvec![stencil],
            _ if *split => smallvec::smallvec![depth, stencil],
            _ => smallvec::smallvec![depth],
        }
    }

    pub(super) fn admit(
        &mut self,
        position: usize,
        command: Command,
        bounds: Rect,
        reads: &[ResourceKey],
        writes: &[(ResourceKey, bool)],
    ) -> Entry {
        let mut entry = Entry {
            clips: SmallVec::new(),
            bounds,
            placed: false,
            repeatable: !self.resting() && command.repeatable(),
            needed: true,
            command: Some(command),
            reads: SmallVec::new(),
            writes: SmallVec::new(),
            results: SmallVec::new(),
        };
        if self.resting() {
            return entry;
        }
        for &key in reads {
            for part in self.parts(key) {
                if !entry.reads.iter().any(|(read, _)| *read == part) {
                    let version = self.contents(part).recorded;
                    entry.reads.push((part, version));
                }
            }
        }
        for &(key, whole) in writes {
            for part in self.parts(key) {
                if !entry.writes.iter().any(|write| write.part == part) {
                    let over = self.contents(part).recorded;
                    let over = (!whole).then_some(over);
                    entry.writes.push(Write { part, over });
                }
            }
        }
        let repeated = self.previous.get(position).filter(|old| {
            entry.repeatable
                && old.reads == entry.reads
                && old.writes == entry.writes
                && (old.command.as_ref().zip(entry.command.as_ref()))
                    .is_some_and(|(old, new)| new.repeats(old))
        });
        if let Some(old) = repeated {
            entry.results = old.results.clone();
        } else {
            for _ in 0..entry.writes.len() {
                self.last += 1;
                entry.results.push(Version(self.last));
            }
        }
        for (write, &result) in entry.writes.iter().zip(&entry.results) {
            if let Some(contents) = self.versions.get_mut(&write.part) {
                contents.recorded = result;
            }
        }
        entry
    }

    /// Select the pending commands to execute. An allocation that ends with
    /// the contents the GPU holds needs none of its writes, unless a selected
    /// command reads other contents in between or writes it too. Returns
    /// where the image `shown` can differ from what the GPU holds.
    pub(super) fn decide(
        &mut self,
        pending: &mut [Entry],
        shown: Option<(Allocation, (u32, u32))>,
        granularity: (u32, u32),
    ) -> Option<Region> {
        if self.resting() {
            return None;
        }
        let mut unchanged = false;
        for write in pending.iter().flat_map(|entry| &entry.writes) {
            let Some(contents) = self.versions.get_mut(&write.part) else {
                continue;
            };
            contents.pending = contents.recorded != contents.submitted;
            unchanged |= !contents.pending;
            self.decided.push((write.part, contents.recorded));
        }
        if unchanged {
            self.select(pending);
        }
        let damage = self.limit(pending, shown, granularity);
        if self.verify {
            pending.iter_mut().for_each(|entry| entry.needed = true);
        }
        damage
    }

    fn select(&mut self, pending: &mut [Entry]) {
        for entry in pending.iter_mut() {
            entry.needed = !entry.repeatable;
        }
        // A reader follows the commands it depends on, so one reverse pass
        // usually reaches every dependency.
        let mut first = true;
        loop {
            let mut grew = false;
            for entry in pending.iter_mut().rev() {
                let versions = &mut self.versions;
                let needed = entry.needed
                    || entry.writes.iter().any(|write| {
                        (versions.get(&write.part)).is_none_or(|contents| contents.pending)
                    });
                if !needed || entry.needed && !first {
                    continue;
                }
                entry.needed = true;
                let mut select = |part, read: Option<Version>| {
                    if let Some(contents) = versions.get_mut(&part)
                        && !contents.pending
                        && read != Some(contents.submitted)
                    {
                        contents.pending = true;
                        grew = true;
                    }
                };
                for write in &entry.writes {
                    select(write.part, None);
                }
                for &(part, version) in &entry.reads {
                    select(part, Some(version));
                }
            }
            first = false;
            if !grew {
                break;
            }
        }
        self.saved += pending.iter().filter(|entry| !entry.needed).count();
    }

    /// Every decided command has run or was found to be unnecessary.
    pub(super) fn executed(&mut self) {
        for (part, version) in self.decided.drain(..) {
            if let Some(contents) = self.versions.get_mut(&part) {
                contents.submitted = version;
                contents.pending = false;
            }
        }
    }

    pub(super) fn forget(&mut self, allocation: Allocation) {
        if !self.resting() {
            self.forgotten.insert(allocation);
        }
    }

    /// With no command pending, release what destroyed allocations kept.
    pub(super) fn settle(&mut self, commands: &mut [Entry]) {
        if self.forgotten.is_empty() {
            return;
        }
        for &allocation in &self.forgotten {
            self.versions.remove(&(allocation, false));
            self.versions.remove(&(allocation, true));
        }
        for entry in commands.iter_mut().chain(&mut self.previous) {
            let reads = entry.reads.iter().map(|(part, _)| &part.0);
            let writes = entry.writes.iter().map(|write| &write.part.0);
            if reads.chain(writes).any(|a| self.forgotten.contains(a)) {
                entry.command = None;
            }
        }
        self.forgotten.clear();
    }

    /// Stop observing until later frames. Nothing is pending.
    pub(super) fn rest(&mut self) {
        self.backoff = (self.backoff * 2).clamp(1, REST);
        self.rest = self.backoff;
        self.saved = 0;
        self.shown = None;
        self.previous.clear();
        self.versions.clear();
        self.forgotten.clear();
    }

    /// End the frame that `commands` holds, and decide whether to observe the
    /// next one. Observing must save more commands than it compares in vain.
    pub(super) fn presented(&mut self, shown: Allocation, commands: &mut Vec<Entry>) {
        if self.resting() {
            commands.clear();
            self.rest -= 1;
            return;
        }
        self.settle(commands);
        if !self.previous.is_empty() {
            let repeated = self.saved * 2 >= commands.len();
            // One change between repeated frames is an animation at a lower
            // rate than the display, or the start of continuous change.
            if !repeated && !self.rewarded {
                commands.clear();
                self.rest();
                return;
            }
            self.rewarded = repeated;
            self.backoff = 0;
        }
        self.saved = 0;
        self.shown = self.recorded((shown, false));
        std::mem::swap(&mut self.previous, commands);
        commands.clear();
    }
}
