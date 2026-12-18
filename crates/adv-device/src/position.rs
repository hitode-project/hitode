//! Position maps: the source position a mixed source reached over device
//! time, as segments of constant rate, play state, epoch and generation.
//! The mixer writes them; the execution thread reads them under the
//! owner's sequence lock.
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Segments a position map holds: one per mixed block covers more than the
/// longest output delay while the rate changes every block.
const MAP_SEGMENTS: usize = 64;

/// A stretch of a position map with one rate, play state, epoch and
/// generation. Its end anchor is the source phase mixing reached at `end_ns`.
#[derive(Default)]
struct Segment {
    generation: AtomicU64,
    publish_epoch: AtomicU64,
    start_ns: AtomicU64,
    start_phase_q32: AtomicU64,
    end_ns: AtomicU64,
    phase_q32: AtomicU64,
    frequency: AtomicU32,
    playing: AtomicBool,
}

/// A segment as one evaluation reads it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Anchor {
    pub generation: u64,
    pub publish_epoch: u64,
    pub start_ns: u64,
    pub start_phase_q32: u64,
    pub pts_ns: u64,
    pub phase_q32: u64,
    pub frequency: u32,
    pub playing: bool,
}

pub(crate) struct PositionMap {
    /// Segments ever opened; the latest is `segments[(opened - 1) % MAP_SEGMENTS]`.
    opened: AtomicU64,
    segments: [Segment; MAP_SEGMENTS],
}
impl Default for PositionMap {
    fn default() -> Self {
        Self {
            opened: AtomicU64::new(0),
            segments: std::array::from_fn(|_| Segment::default()),
        }
    }
}
impl PositionMap {
    fn segment(&self, index: u64) -> Anchor {
        let segment = &self.segments[(index % MAP_SEGMENTS as u64) as usize];
        Anchor {
            generation: segment.generation.load(Ordering::Relaxed),
            publish_epoch: segment.publish_epoch.load(Ordering::Relaxed),
            start_ns: segment.start_ns.load(Ordering::Relaxed),
            start_phase_q32: segment.start_phase_q32.load(Ordering::Relaxed),
            pts_ns: segment.end_ns.load(Ordering::Relaxed),
            phase_q32: segment.phase_q32.load(Ordering::Relaxed),
            frequency: segment.frequency.load(Ordering::Relaxed),
            playing: segment.playing.load(Ordering::Relaxed),
        }
    }
    /// The latest segment, and the segment of its epoch that device time
    /// `at_ns` falls in, or the earliest of those still held. Earlier epochs
    /// do not count: until a start, seek or stop is heard, its position holds
    /// where the command put it.
    pub(crate) fn anchors(&self, at_ns: i128) -> (Anchor, Anchor) {
        let opened = self.opened.load(Ordering::Relaxed);
        if opened == 0 {
            return (Anchor::default(), Anchor::default());
        }
        let latest = self.segment(opened - 1);
        let mut chosen = latest;
        for index in (opened.saturating_sub(MAP_SEGMENTS as u64)..opened - 1).rev() {
            if i128::from(chosen.start_ns) <= at_ns {
                break;
            }
            let earlier = self.segment(index);
            if earlier.generation != latest.generation
                || earlier.publish_epoch != latest.publish_epoch
            {
                break;
            }
            chosen = earlier;
        }
        (latest, chosen)
    }
    /// Writer only, inside the sequence: move the latest segment's end anchor,
    /// or open a segment at `start_ns` where rate, play state, epoch or
    /// generation changed.
    pub(crate) fn extend(&self, anchor: Anchor, start_ns: u64) {
        let opened = self.opened.load(Ordering::Relaxed);
        let same = opened > 0 && {
            let latest = self.segment(opened - 1);
            latest.generation == anchor.generation
                && latest.publish_epoch == anchor.publish_epoch
                && latest.frequency == anchor.frequency
                && latest.playing == anchor.playing
        };
        let index = if same {
            opened - 1
        } else {
            self.opened.store(opened + 1, Ordering::Relaxed);
            opened
        };
        let segment = &self.segments[(index % MAP_SEGMENTS as u64) as usize];
        if !same {
            segment
                .generation
                .store(anchor.generation, Ordering::Relaxed);
            segment
                .publish_epoch
                .store(anchor.publish_epoch, Ordering::Relaxed);
            segment.start_ns.store(start_ns, Ordering::Relaxed);
            segment
                .start_phase_q32
                .store(anchor.start_phase_q32, Ordering::Relaxed);
            segment.frequency.store(anchor.frequency, Ordering::Relaxed);
            segment.playing.store(anchor.playing, Ordering::Relaxed);
        }
        segment.end_ns.store(anchor.pts_ns, Ordering::Relaxed);
        segment.phase_q32.store(anchor.phase_q32, Ordering::Relaxed);
    }
    /// The latest end anchor of `generation`, if the mixer published it.
    pub(crate) fn last_end_ns(&self, generation: u64) -> Option<u64> {
        let opened = self.opened.load(Ordering::Relaxed);
        (opened > 0)
            .then(|| self.segment(opened - 1))
            .filter(|latest| latest.generation == generation)
            .map(|latest| latest.pts_ns)
    }
}

/// Run `read` until no publication under `sequence` overlapped it.
pub(crate) fn snapshot<T>(sequence: &AtomicU64, read: impl Fn() -> T) -> T {
    loop {
        let start = sequence.load(Ordering::Acquire);
        if start & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        let value = read();
        std::sync::atomic::fence(Ordering::Acquire);
        if sequence.load(Ordering::Relaxed) == start {
            return value;
        }
    }
}
