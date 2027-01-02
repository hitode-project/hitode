//! Direct submission of recorded modern commands.
mod damage;
mod observer;

use self::observer::{Allocation, Entry, Observer};
pub(super) use self::{
    damage::{Placement, Sampled},
    observer::{DEPTH, STENCIL, Version},
};
use crate::record;
pub use crate::record::ResourceKey;
use adv_device::{gpu::Image, surface::Region};
use adv_device::{
    gpu::{
        BufferWindow, Dispatch, DispatchArguments, Error, Expand, Gpu, ModernDraw, ModernTransfer,
        QuerySlot, SlotBindings,
    },
    surface::Rect,
};
use adv_gpu::ImageView;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

/// A frame that exceeds either limit is submitted in parts.
const COMMANDS: usize = 4096;
const BYTES: usize = 64 * 1024 * 1024;

pub enum Command {
    Draw(Box<Draw>),
    Expand(Box<Expand>),
    Dispatch(Box<Compute>),
    Resolve {
        source: ImageView,
        destination: ImageView,
    },
    GenerateMips(ImageView),
    Transfer(ModernTransfer),
}

/// A draw with the registers of both stages; bindings sit inline, so one
/// allocation holds the command.
pub struct Draw {
    pub draw: ModernDraw,
    pub vertex: SlotBindings,
    pub fragment: SlotBindings,
    pub statistics: Option<QuerySlot>,
    pub placement: Option<Placement>,
}

pub struct Compute {
    pub pipeline: Arc<Dispatch>,
    pub bindings: SlotBindings,
    pub arguments: DispatchArguments,
}

#[derive(Clone, Copy)]
pub enum Boundary {
    Map,
    Query,
    Flush,
}

impl Command {
    fn encode(&self, gpu: &mut Gpu) -> Result<(), Error> {
        match self {
            Self::Draw(command) => {
                let Draw {
                    draw,
                    vertex,
                    fragment,
                    statistics,
                    placement: _,
                } = &**command;
                match statistics {
                    Some(statistics) => gpu.draw_modern_statistics(
                        draw.clone(),
                        vertex,
                        fragment,
                        statistics.clone(),
                    ),
                    None => gpu.draw_modern(draw.clone(), vertex, fragment),
                }
            }
            Self::Expand(expansion) => gpu.expand((**expansion).clone()),
            Self::Dispatch(compute) => gpu.dispatch(
                &compute.pipeline,
                &compute.bindings,
                compute.arguments.clone(),
            ),
            Self::Resolve {
                source,
                destination,
            } => gpu.resolve(source.clone(), destination.clone()),
            Self::GenerateMips(view) => gpu.generate_mips(view.clone()),
            Self::Transfer(transfer) => gpu.transfer(transfer.clone()),
        }
    }
}

/// Capture has already resolved the resource identities and byte ranges
/// needed by the shaders when it submits these effects.
pub struct Effects<'a> {
    pub bounds: Rect,
    pub reads: &'a [ResourceKey],
    /// Written subresources, and whether the command replaces the contents
    /// of the whole allocation.
    pub writes: &'a [(ResourceKey, bool)],
    pub retained_bytes: usize,
}

#[derive(Default)]
pub struct Recording {
    /// Commands not yet submitted, after those `observer` keeps.
    commands: Vec<Entry>,
    submitted: usize,
    /// Commands whose execution is decided. A submission that found the GPU
    /// busy resumes here.
    decided: usize,
    bytes: usize,
    /// Set whenever `submit` encodes at least one command onto `Gpu`.
    pub(super) gpu_dirty: bool,
    observer: Observer,
    damage: Option<(ResourceKey, Region, Option<Rect>)>,
    verification: Option<Arc<Verification>>,
    verification_serial: u64,
    /// Commands given to the GPU owner.
    #[cfg(test)]
    pub(super) executed: usize,
    #[cfg(test)]
    pub(super) clipped: usize,
    /// Presents that showed a frame.
    #[cfg(test)]
    pub(super) presented: usize,
    #[cfg(feature = "d3d9-counters")]
    pub(super) counters: record::Counters,
}

#[derive(Default)]
struct Verification {
    progress: Mutex<VerificationProgress>,
    #[cfg(feature = "d3d9-counters")]
    mismatches: std::sync::atomic::AtomicU64,
}

type Pixels = (u32, u32, Vec<u8>);

#[derive(Default)]
struct VerificationProgress {
    next: u64,
    previous: Option<Pixels>,
    completed: BTreeMap<u64, (Region, Result<Pixels, Error>)>,
}

impl Recording {
    /// Frame verification executes commands that would only repeat.
    pub(super) fn new(verify: bool) -> Self {
        let mut recording = Self::default();
        recording.observer.verify = verify;
        recording
    }

    #[cfg(feature = "d3d9-counters")]
    pub fn count_indirect_readback(&mut self, bytes: u64) {
        self.counters.readback_bytes += bytes;
        self.counters.flushes[1] += 1;
        log::debug!(
            "D3D11 indirect argument readbacks: {}; readback bytes: {}",
            self.counters.flushes[1],
            self.counters.readback_bytes
        );
    }

    pub fn append(
        &mut self,
        gpu: &mut Gpu,
        command: Command,
        effects: Effects<'_>,
    ) -> Result<(), Error> {
        if let Command::Transfer(ModernTransfer::CopyBufferWindow {
            destination: BufferWindow::Uniform(window),
            ..
        }) = &command
        {
            window.mark_gpu_written();
        }
        // An upload keeps its bytes for as long as the command.
        let uploaded = match &command {
            Command::Transfer(ModernTransfer::CopyBufferWindow { source, .. }) => {
                source.bytes().map_or(0, <[u8]>::len)
            }
            _ => 0,
        };
        let bytes = effects.retained_bytes + uploaded + size_of::<Command>();
        if self.commands.len() + 1 >= COMMANDS || self.bytes + bytes >= BYTES {
            self.submit(gpu)?;
            self.commands.clear();
            (self.submitted, self.decided, self.bytes) = (0, 0, 0);
            self.observer.rest();
        }
        let entry = self.observer.admit(
            self.commands.len(),
            command,
            effects.bounds,
            effects.reads,
            effects.writes,
        );
        self.commands.push(entry);
        self.bytes += bytes;
        if self.observer.resting() {
            for &(key, _) in effects.writes {
                self.written(key, effects.bounds);
            }
        }
        Ok(())
    }

    /// Account for host-renamed upload window bytes outside recorded commands so
    /// burst updates flush before resident upload memory grows unbounded.
    pub(super) fn note_retained(&mut self, gpu: &mut Gpu, bytes: usize) -> Result<(), Error> {
        if self.bytes.saturating_add(bytes) >= BYTES {
            self.submit(gpu)?;
            self.commands.clear();
            (self.submitted, self.decided, self.bytes) = (0, 0, 0);
            self.observer.rest();
        }
        self.bytes = self.bytes.saturating_add(bytes);
        Ok(())
    }

    /// Whether any recorded commands have not yet been encoded onto `Gpu`.
    pub(super) fn has_unsubmitted(&self) -> bool {
        self.submitted < self.commands.len()
    }

    /// Whether commands are compared, so their placement can matter.
    pub(super) fn observes(&self) -> bool {
        !self.observer.resting()
    }

    #[cfg(test)]
    pub(super) fn tracked(&self) -> usize {
        self.observer.versions.len()
    }

    /// Drops the history of a destroyed allocation; identities are never reused.
    pub(super) fn forget(&mut self, allocation: Allocation) {
        self.observer.forget(allocation);
    }

    /// The contents changed in submission order, outside recorded commands.
    pub(super) fn replaced(&mut self, allocation: Allocation) {
        debug_assert_eq!(self.submitted, self.commands.len());
        self.observer.replaced(allocation);
    }

    /// Names the contents the recorded commands leave in an allocation. Equal
    /// versions name equal contents. `None` while contents are not followed.
    pub(super) fn version(&mut self, allocation: Allocation) -> Option<Version> {
        self.observer.version(allocation)
    }

    pub fn flush(&mut self, gpu: &mut Gpu, boundary: Boundary) -> Result<(), Error> {
        self.submit(gpu)?;
        if matches!(boundary, Boundary::Flush) {
            gpu.flush()?;
        }
        Ok(())
    }

    /// What changed in the presented image since the last presentation.
    pub(super) fn damage(
        &mut self,
        gpu: &Gpu,
        key: ResourceKey,
        size: (u32, u32),
    ) -> Option<Region> {
        self.decide(gpu);
        // A busy GPU left commands that were decided before these.
        if self.observes() {
            for n in self.decided..self.commands.len() {
                let (bounds, writes) = (self.commands[n].bounds, &self.commands[n].writes);
                if writes.iter().any(|write| write.part.0 == key.0) {
                    self.written(key, bounds);
                }
            }
        }
        let (shown, now) = (self.observer.shown, self.observer.recorded((key.0, false)));
        if shown.is_some()
            && shown == now
            && let Some((old, damage, _)) = &self.damage
            && *old == key
            && damage.size() == size
        {
            return None;
        }
        match &self.damage {
            Some((old, damage, _)) if *old == key && damage.size() == size => {
                (!damage.is_empty()).then(|| damage.clone())
            }
            _ => Some(Region::whole(size)),
        }
    }

    pub(super) fn written(&mut self, key: ResourceKey, bounds: Rect) {
        if let Some((old, damage, last)) = &mut self.damage
            && *old == key
            && *last != Some(bounds)
        {
            damage.add(bounds.into());
            *last = Some(bounds);
        }
    }

    pub(super) fn verify(
        &mut self,
        gpu: &mut Gpu,
        image: &Image,
        damage: Region,
        wake: Option<adv_sync::WakeEvent>,
    ) -> Result<(), Error> {
        let history = self
            .verification
            .get_or_insert_with(Default::default)
            .clone();
        let (width, height) = (image.width(), image.height());
        let serial = self.verification_serial;
        gpu.observe_readback(image, move |pixels| {
            let mut progress = history.progress.lock().unwrap();
            progress
                .completed
                .insert(serial, (damage, pixels.map(|bytes| (width, height, bytes))));
            // The GPU listener can deliver completions concurrently with a
            // poll on the owner thread. Compare them in stream order.
            loop {
                let next = progress.next;
                let Some((damage, pixels)) = progress.completed.remove(&next) else {
                    break;
                };
                progress.next += 1;
                match pixels {
                    Ok(pixels) => {
                        if record::Recording::<Command>::verify_pixels(
                            &mut progress.previous,
                            pixels,
                            &damage,
                            false,
                        ) {
                            #[cfg(feature = "d3d9-counters")]
                            history
                                .mismatches
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            log::warn!("D3D11 frame pixel verification mismatch outside damage");
                        }
                    }
                    Err(error) => {
                        progress.previous = None;
                        log::warn!("D3D11 frame verification readback failed: {error}");
                    }
                }
            }
            if let Some(wake) = wake {
                wake.signal();
            }
        })?;
        self.verification_serial += 1;
        Ok(())
    }

    pub(super) fn presented(
        &mut self,
        key: ResourceKey,
        size: (u32, u32),
        _pixels: u64,
        _submitted: bool,
    ) {
        debug_assert_eq!(self.submitted, self.commands.len());
        self.observer.presented(key.0, &mut self.commands);
        (self.submitted, self.decided, self.bytes) = (0, 0, 0);
        match &mut self.damage {
            Some((old, damage, last)) if damage.size() == size => {
                *old = key;
                *last = None;
                damage.clear();
            }
            _ => self.damage = Some((key, Region::empty(size), None)),
        }
        #[cfg(feature = "d3d9-counters")]
        {
            let c = &mut self.counters;
            c.presents += 1;
            c.flushes[0] += u64::from(_submitted);
            c.eliminated_frames += u64::from(_pixels == 0 && !_submitted);
            c.changed_pixels += _pixels;
            c.damage_pixels += _pixels;
            if let Some(verification) = &self.verification {
                c.verification_mismatches = verification
                    .mismatches
                    .load(std::sync::atomic::Ordering::Relaxed);
            }
            log::debug!(
                "D3D11 recording: presents {}; present flushes {}; wait flushes {}; static frames {}; published pixels {}; verification mismatches {}",
                c.presents,
                c.flushes[0],
                c.flushes[7],
                c.eliminated_frames,
                c.changed_pixels,
                c.verification_mismatches
            );
        }
    }

    /// Find what the pending commands have to change.
    fn decide(&mut self, gpu: &Gpu) {
        if self.submitted != self.decided || self.decided == self.commands.len() {
            return;
        }
        self.decided = self.commands.len();
        let changed = self.observer.decide(
            &mut self.commands[self.submitted..],
            (self.damage.as_ref()).map(|(key, damage, _)| (key.0, damage.size())),
            gpu.device().caps().limits.render_area_granularity,
        );
        if let (Some(changed), Some((_, damage, last))) = (changed, &mut self.damage) {
            damage.union(&changed);
            *last = None;
        }
    }

    /// Executes the recorded commands, except those whose results the GPU
    /// already holds. Returns whether any command was executed.
    pub(super) fn submit(&mut self, gpu: &mut Gpu) -> Result<bool, Error> {
        let mut executed = false;
        while self.submitted < self.commands.len() {
            self.decide(gpu);
            while self.submitted < self.decided {
                let entry = &mut self.commands[self.submitted];
                if entry.needed {
                    let command = entry.command.as_ref().unwrap();
                    if entry.clips.is_empty() {
                        command.encode(gpu)?;
                    }
                    // A clip that ran is not repeated if the next one finds
                    // the GPU busy.
                    while let Some(&clip) = entry.clips.last() {
                        command.encode_within(gpu, clip)?;
                        #[cfg(test)]
                        {
                            self.clipped += 1;
                        }
                        entry.clips.pop();
                    }
                    executed = true;
                    #[cfg(test)]
                    {
                        self.executed += 1;
                    }
                    if !entry.repeatable {
                        entry.command = None;
                    }
                }
                self.submitted += 1;
            }
            self.observer.executed();
        }
        if self.observer.resting() {
            self.commands.clear();
            (self.submitted, self.decided, self.bytes) = (0, 0, 0);
        }
        if executed {
            self.gpu_dirty = true;
        }
        self.observer.settle(&mut self.commands);
        Ok(executed)
    }
}

#[cfg(test)]
mod tests;
