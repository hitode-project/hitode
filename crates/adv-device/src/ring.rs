//! Audio-owned DMA voice state. The only shared data is a byte-atomic read view.
//! Playing rings stage up to 30 ms (capped at half the ring) of source-rate PCM
//! ahead of playback so the write cursor leads the play cursor without exposing
//! uncommitted guest bytes or rereading guest storage across `SetFrequency`.
//! Unlock may replace unconsumed staged PCM only if the original half-open
//! Lock starts ahead of play and excludes play, even when split at ring end.
use crate::{
    actor::{AudioEvent, Mix, Retired},
    effects::{Chain, Effect},
    lane::Lane,
    position::{Anchor, PositionMap},
    resample::{Converter, PAST_FRAMES},
};
use adv_sync::{shared::SharedReadView, spsc::Producer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

/// A Lock (written) or an Unlock (committed) of `len` bytes at `offset`,
/// handed over at device time `now_us`.
pub(crate) struct Mark {
    pub committed: bool,
    pub lock: (u32, u32),
    pub offset: u32,
    pub len: u32,
    pub now_us: u64,
}
/// What a ring takes from its own queue, in order with its commands.
pub(crate) enum RingItem {
    Mark(Mark),
    /// A new source rate and its converter.
    Retune(u32, Converter),
    /// New effects over the source frames, or none.
    Effects(Option<Box<Chain>>),
    /// New parameters of the effect at an index.
    Effect(usize, Effect),
}
/// Source frames fed to the converter that a ring keeps, to prime the next
/// one. It covers the converter's read-ahead for a 200 kHz source mixed at
/// 44.1 kHz or more, plus its filter's past.
const HISTORY: usize = 2048;
/// Output frames a rate change may drop while priming, about 43 ms at
/// 48 kHz; a lower source rate starts its converter from silence.
const PRIME_LIMIT: u64 = 2048;

const FRONTIER_SET: u64 = 1 << 63;
const FRONTIER_FRAME_BITS: u32 = 48;
const FRONTIER_FRAME_MASK: u64 = (1 << FRONTIER_FRAME_BITS) - 1;
const FRONTIER_TAG_MASK: u64 = (1 << (63 - FRONTIER_FRAME_BITS)) - 1;

pub struct RingState {
    sequence: AtomicU64,
    write_position: AtomicU64,
    minimum_position: AtomicU64,
    bytes: AtomicU32,
    align: AtomicU32,
    looping: AtomicBool,
    generation: AtomicU64,
    map: PositionMap,
    /// An exact ring's write frontier: [`FRONTIER_SET`], the low
    /// [`FRONTIER_TAG_BITS`] of its generation, then the source frame the
    /// client has written up to. Zero for rings that play what they hold.
    frontier: AtomicU64,
}
impl Default for RingState {
    fn default() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            write_position: AtomicU64::new(0),
            minimum_position: AtomicU64::new(0),
            bytes: AtomicU32::new(0),
            align: AtomicU32::new(0),
            looping: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            map: PositionMap::default(),
            frontier: AtomicU64::new(0),
        }
    }
}
impl RingState {
    /// Run `read` until no publication overlapped it.
    fn snapshot<T>(&self, read: impl Fn() -> T) -> T {
        crate::position::snapshot(&self.sequence, read)
    }
    /// Publish that the client of an exact ring, such as a WASAPI render
    /// stream, has written up to absolute source frame `frame` for playback
    /// `generation`. The mixer plays silence past it and its position holds
    /// there.
    pub fn set_frontier(&self, generation: u64, frame: u64) {
        let tag = (generation & FRONTIER_TAG_MASK) << FRONTIER_FRAME_BITS;
        self.frontier.store(
            FRONTIER_SET | tag | (frame & FRONTIER_FRAME_MASK),
            Ordering::Release,
        );
    }
    /// The frame an exact ring of `generation` may play up to: `None` when
    /// the ring is not exact, and the ring start while its client has not
    /// yet published that generation.
    fn limit(&self, generation: u64) -> Option<u64> {
        let frontier = self.frontier.load(Ordering::Acquire);
        let exact =
            (frontier >> FRONTIER_FRAME_BITS) & FRONTIER_TAG_MASK == generation & FRONTIER_TAG_MASK;
        (frontier & FRONTIER_SET != 0).then_some(if exact {
            frontier & FRONTIER_FRAME_MASK
        } else {
            0
        })
    }
    /// Monotonic source byte frontier already consumed from guest ring memory
    /// by the mixer (including resampler lookahead and staging), for the given
    /// playback generation. Returns `None` until the mixer publishes that
    /// generation.
    pub fn consumed(&self, generation: u64) -> Option<u64> {
        let (epoch, write) = self.snapshot(|| {
            (
                self.generation.load(Ordering::Relaxed),
                self.write_position.load(Ordering::Relaxed),
            )
        });
        (epoch == generation).then_some(write)
    }

    /// Whether a one-shot ring of `generation` has played out by device time
    /// `now`: its position passed the end, or the mixer stopped at the end and
    /// that end has reached the device. `None` until the mixer publishes that
    /// generation. It reads the latest segment, whose stop is where mixing
    /// ended.
    pub fn ended(&self, now: u64, generation: u64) -> Option<bool> {
        let now_ns = i128::from(now) * 1_000;
        let (epoch, bytes, align, looping, (anchor, _)) = self.snapshot(|| {
            (
                self.generation.load(Ordering::Relaxed),
                self.bytes.load(Ordering::Relaxed),
                self.align.load(Ordering::Relaxed),
                self.looping.load(Ordering::Relaxed),
                self.map.anchors(now_ns),
            )
        });
        if epoch != generation {
            return None;
        }
        if looping || bytes == 0 {
            return Some(false);
        }
        let frame = if anchor.playing {
            let delta_q32 = (((now_ns - i128::from(anchor.pts_ns)) * i128::from(anchor.frequency))
                << 32)
                .div_euclid(1_000_000_000);
            (i128::from(anchor.phase_q32) + delta_q32).div_euclid(1i128 << 32)
        } else if now_ns < i128::from(anchor.pts_ns) {
            return Some(false);
        } else {
            i128::from(anchor.phase_q32 >> 32)
        };
        Some(frame * i128::from(align.max(1)) >= i128::from(bytes))
    }

    /// The play position at device time `now` in bytes, unwrapped from the
    /// generation's start as the write frontier is. `None` until the mixer
    /// publishes that generation.
    pub fn played(&self, now: u64, generation: u64) -> Option<u64> {
        let (epoch, bytes, align, minimum, looping, (_, chosen)) = self.snapshot(|| {
            (
                self.generation.load(Ordering::Relaxed),
                self.bytes.load(Ordering::Relaxed),
                self.align.load(Ordering::Relaxed),
                self.minimum_position.load(Ordering::Relaxed),
                self.looping.load(Ordering::Relaxed),
                self.map.anchors(i128::from(now) * 1_000),
            )
        });
        (epoch == generation).then(|| {
            interpolate(&chosen, now, align.max(1), bytes, looping)
                .0
                .max(i128::from(minimum))
                .max(0) as u64
        })
    }

    pub fn cursor(&self, now: u64, generation: u64) -> Option<u32> {
        self.cursors_at(now, now, generation).map(|(play, _)| play)
    }

    pub fn cursors(&self, now: u64, generation: u64) -> Option<(u32, u32)> {
        self.cursors_at(now, now, generation)
    }

    /// Read `(play, write)` cursors using separate `play_now` and `write_now`
    /// timestamps (both in microseconds). Play comes from the position map
    /// and never steps back within an epoch; ring writers would take a step
    /// back for a full buffer wrap.
    pub fn cursors_at(&self, play_now: u64, write_now: u64, generation: u64) -> Option<(u32, u32)> {
        let (epoch, bytes, align, write, minimum, looping, (latest, chosen)) =
            self.snapshot(|| {
                (
                    self.generation.load(Ordering::Relaxed),
                    self.bytes.load(Ordering::Relaxed),
                    self.align.load(Ordering::Relaxed),
                    self.write_position.load(Ordering::Relaxed),
                    self.minimum_position.load(Ordering::Relaxed),
                    self.looping.load(Ordering::Relaxed),
                    self.map.anchors(i128::from(play_now) * 1_000),
                )
            });
        if epoch != generation {
            return None;
        }
        if bytes == 0 {
            return Some((0, 0));
        }
        let align = align.max(1);
        let base = |anchor: &Anchor| (anchor.phase_q32 >> 32) * u64::from(align);
        let interp_bytes =
            |anchor: &Anchor, now_us: u64| interpolate(anchor, now_us, align, bytes, looping);
        let (play_raw, draining_end) = interp_bytes(&chosen, play_now);
        if !looping && play_raw >= i128::from(bytes) {
            return Some((0, 0));
        }
        let play_bounded = play_raw.max(i128::from(minimum));
        if !looping && play_bounded >= i128::from(bytes) {
            return Some((0, 0));
        }
        let play = if looping {
            play_bounded.rem_euclid(i128::from(bytes)) as u32 / align * align
        } else {
            play_bounded as u32 / align * align
        };
        let write_cursor = if latest.playing {
            let write_bounded = if write_now == play_now {
                play_bounded
            } else {
                interp_bytes(&latest, write_now)
                    .0
                    .max(i128::from(minimum))
                    .max(play_bounded)
            };
            let base_bytes = base(&latest);
            let mut effective_write = write;
            if write > base_bytes && write_bounded + i128::from(align) > i128::from(write) {
                let lead = write - base_bytes;
                effective_write = (write_bounded + i128::from(lead)) as u64;
            }
            (effective_write % u64::from(bytes)) as u32 / align * align
        } else if draining_end {
            0
        } else {
            play
        };
        Some((play, write_cursor))
    }
}

pub struct RingConfig {
    pub view: Arc<dyn SharedReadView>,
    pub bytes: u32,
    pub channels: u16,
    pub bits: u16,
    pub float: bool,
    pub frequency: u32,
    pub output_rate: u32,
    pub notifications: Vec<(u32, u32)>,
}
#[derive(Clone, Copy, Default)]
struct Written {
    generation: u32,
    turn: u32,
    mask: u64,
}
struct StagingWindow<'a> {
    valid: &'a [u64],
    len: usize,
    start: u64,
    end: u64,
    converter: u64,
    refresh_future: bool,
}
impl StagingWindow<'_> {
    fn horizon(&self) -> u64 {
        self.end.max(self.converter)
    }
    fn is_valid(&self, frame: u64) -> bool {
        self.len != 0
            && frame >= self.start
            && frame < self.end
            && ((self.valid[((frame as usize) & (self.len - 1)) / 64]
                >> (((frame as usize) & (self.len - 1)) % 64))
                & 1
                != 0)
    }
    fn can_refresh(&self, frame: u64) -> bool {
        self.refresh_future && frame >= self.converter
    }
    fn refresh_range(&self, start: u64, count: u64) -> std::ops::Range<u64> {
        if !self.refresh_future {
            return 0..0;
        }
        start.max(self.converter).max(self.start)..(start + count).min(self.end)
    }
}
#[derive(Clone, Copy)]
struct MarkSpan {
    playing: bool,
    generation: u32,
    current: u64,
    total: u64,
    frame: u64,
    count: u64,
}
#[derive(Clone, Copy, Default)]
struct Coverage {
    // A wrapped staging window can defer a frozen next-turn frame by one more turn.
    epochs: [Written; 3],
    pending: u64,
}
impl Coverage {
    fn mark(&mut self, generation: u32, turn: u32, mask: u64) {
        if let Some(epoch) = self
            .epochs
            .iter_mut()
            .find(|epoch| epoch.generation == generation && epoch.turn == turn)
        {
            epoch.mask |= mask;
            return;
        }
        let oldest = self
            .epochs
            .iter_mut()
            .min_by_key(|e| (e.generation == generation, e.turn))
            .unwrap();
        *oldest = Written {
            generation,
            turn,
            mask,
        };
    }
    fn covers(&self, generation: u32, turn: u32, bit: u32) -> bool {
        self.epochs.iter().any(|epoch| {
            epoch.generation == generation && epoch.turn >= turn && epoch.mask & (1 << bit) != 0
        })
    }
}
/// Where a ring reads its source frames from: the guest buffer and its
/// format, the frames staged ahead of the play position, and which parts
/// of a streaming buffer were written in this generation.
struct Source {
    view: Arc<dyn SharedReadView>,
    bytes: u32,
    channels: u16,
    bits: u16,
    float: bool,
    staged: Vec<[f32; 2]>,
    staged_valid: Vec<u64>,
    staged_missing: Vec<u64>,
    staged_start: u64,
    staged_end: u64,
    looping: bool,
    generation: u64,
    written: Vec<Coverage>,
    streaming: bool,
}
impl Source {
    /// The frame at `source_frame`, staged or read from the guest buffer.
    fn read(&self, source_frame: u64, total_frames: u64) -> [f32; 2] {
        let (staged, range, valid) = (
            &self.staged,
            self.staged_start..self.staged_end,
            &self.staged_valid,
        );
        let (streaming, generation, written) = (self.streaming, self.generation, &self.written);
        let index = (source_frame as usize) & staged.len().wrapping_sub(1);
        if !staged.is_empty()
            && range.contains(&source_frame)
            && (valid[index / 64] >> (index % 64)) & 1 != 0
        {
            if streaming {
                let pos = source_frame % total_frames;
                if !written[pos as usize / 64].covers(
                    generation as u32,
                    (source_frame / total_frames) as u32,
                    (pos % 64) as u32,
                ) {
                    return [0.0; 2];
                }
            }
            return staged[index];
        }
        self.read_checked(source_frame).0
    }
    /// The frame at `frame` read from the guest buffer, and whether a
    /// streaming buffer had not written it this generation.
    fn read_checked(&self, frame: u64) -> ([f32; 2], bool) {
        let (view, bytes, channels, bits, float) = (
            self.view.as_ref(),
            self.bytes,
            self.channels,
            self.bits,
            self.float,
        );
        let (looping, streaming, generation, written) =
            (self.looping, self.streaming, self.generation, &self.written);
        let align = u32::from(channels) * u32::from(bits) / 8;
        let frames = u64::from(bytes / align);
        if !looping && frame >= frames {
            return ([0.0; 2], false);
        }
        let position = frame % frames;
        let cell = written[position as usize / 64];
        if streaming
            && !cell.covers(
                generation as u32,
                (frame / frames) as u32,
                (position % 64) as u32,
            )
        {
            return ([0.0; 2], true);
        }
        let at = position as usize * align as usize;
        // A stereo PCM16 frame occupies a single aligned shared word. Read
        // both samples together instead of fetching that word for each byte.
        if bits == 16 && channels == 2 {
            let mut pair = [0; 4];
            view.copy_into(at, &mut pair);
            let [a, b, c, d] = pair;
            return (
                [i16::from_le_bytes([a, b]), i16::from_le_bytes([c, d])]
                    .map(|s| f32::from(s) / 32768.0),
                false,
            );
        }
        let bytes_per_sample = usize::from(bits) / 8;
        let sample = |channel: usize| {
            let at = at + channel.min(usize::from(channels) - 1) * bytes_per_sample;
            match (float, bits) {
                (true, 32) => {
                    let value = f32::from_le_bytes([
                        view.load_u8(at),
                        view.load_u8(at + 1),
                        view.load_u8(at + 2),
                        view.load_u8(at + 3),
                    ]);
                    if value.is_finite() { value } else { 0.0 }
                }
                (_, 8) => (f32::from(view.load_u8(at)) - 128.0) / 128.0,
                (_, 16) => {
                    f32::from(i16::from_le_bytes([view.load_u8(at), view.load_u8(at + 1)]))
                        / 32768.0
                }
                (_, 24) => {
                    let raw = (i32::from(view.load_u8(at)) << 8)
                        | (i32::from(view.load_u8(at + 1)) << 16)
                        | (i32::from(view.load_u8(at + 2)) << 24);
                    (raw as f32) / 2147483648.0
                }
                _ => {
                    i32::from_le_bytes([
                        view.load_u8(at),
                        view.load_u8(at + 1),
                        view.load_u8(at + 2),
                        view.load_u8(at + 3),
                    ]) as f32
                        / 2147483648.0
                }
            }
        };
        let stereo = if channels == 1 {
            [sample(0); 2]
        } else if channels == 2 {
            [sample(0), sample(1)]
        } else {
            let center = if channels >= 3 {
                sample(2) * 0.707_106_77
            } else {
                0.0
            };
            let back_l = if channels >= 5 { sample(4) * 0.5 } else { 0.0 };
            let back_r = if channels >= 6 { sample(5) * 0.5 } else { 0.0 };
            let side_l = if channels >= 7 { sample(6) * 0.5 } else { 0.0 };
            let side_r = if channels >= 8 { sample(7) * 0.5 } else { 0.0 };
            [
                sample(0) + center + back_l + side_l,
                sample(1) + center + back_r + side_r,
            ]
        };
        (stereo, false)
    }
}

pub struct RingVoice {
    pub(crate) lead: crate::actor::Lead,
    /// The front end's Locks, Unlocks and rate changes.
    items: Option<Lane<RingItem>>,
    /// Where it reads its source frames from.
    source: Source,
    /// What each source frame goes through once, on its way to the converter.
    effects: Option<Box<Chain>>,
    frequency: u32,
    converter: Converter,
    phase: u64,
    minimum_position: u64,
    converter_frame: u64,
    /// The last source frames fed, by frame, and the run of frames kept.
    history: Vec<[f32; 2]>,
    history_range: std::ops::Range<u64>,
    /// How far the phase leads the centre of the converter's next output,
    /// in 32.32 source frames: the fraction dropped when the converter
    /// started on a whole frame, or what priming left.
    lag: i64,
    pub playing: bool,
    draining: u32,
    /// Absolute source frames of a generation known to be written, until the
    /// next change to the coverage.
    covered_run: Option<(u32, std::ops::Range<u64>)>,
    committed: Vec<Coverage>,
    partial_commits: bool,
    initial_partial: bool,
    notifications: Vec<(u32, u32)>,
    pending_notices: [u64; 16],
    /// Start phase and per-output-frame step of the last rendered chunk,
    /// which time each notification crossed in it.
    chunk_phase: u64,
    chunk_step: u64,
    gain: [f32; 2],
    target_gain: [f32; 2],
    gain_frames: u32,
    pub missing_frames: u64,
    pub audible: bool,
    /// An exact ring's write frontier, as an absolute source frame: past it
    /// the voice plays silence and its position holds.
    limit: Option<u64>,
    /// The position reached the write frontier.
    starved: bool,
    /// Stop once the position reaches the write frontier.
    drain: bool,
}

impl RingVoice {
    pub fn new(config: RingConfig) -> Result<Box<Self>, String> {
        Self::with_staging(config, true)
    }
    pub(crate) fn with_staging(config: RingConfig, stage_lead: bool) -> Result<Box<Self>, String> {
        let align = u32::from(config.channels) * u32::from(config.bits) / 8;
        let valid_sample = (!config.float && matches!(config.bits, 8 | 16 | 24 | 32))
            || (config.float && config.bits == 32);
        if !(1..=8).contains(&config.channels)
            || !valid_sample
            || config.bytes == 0
            || config.bytes as usize > config.view.len()
            || !config.bytes.is_multiple_of(align)
            || config.notifications.len() > 1024
            || config
                .notifications
                .iter()
                .any(|&(offset, _)| offset != u32::MAX && offset >= config.bytes)
        {
            return Err("invalid shared PCM voice".into());
        }
        let frames = config.bytes / align;
        let max_lead = if stage_lead {
            Self::staged_lead_frames(u64::from(frames), config.frequency.max(200_000)) as usize
        } else {
            0
        };
        let staged_cap = if max_lead == 0 {
            0
        } else {
            max_lead.next_power_of_two()
        };
        let coverage_words = frames.div_ceil(64) as usize;
        Ok(Box::new(Self {
            source: Source {
                view: config.view,
                bytes: config.bytes,
                channels: config.channels,
                bits: config.bits,
                float: config.float,
                staged: vec![[0.0; 2]; staged_cap],
                staged_valid: vec![0; staged_cap.div_ceil(64)],
                staged_missing: vec![0; staged_cap.div_ceil(64)],
                staged_start: 0,
                staged_end: 0,
                looping: false,
                generation: 0,
                written: vec![Coverage::default(); coverage_words],
                streaming: false,
            },
            lead: Default::default(),
            items: None,
            effects: None,
            frequency: config.frequency,
            converter: Converter::new(config.frequency, config.output_rate)?,
            phase: 0,
            minimum_position: 0,
            converter_frame: 0,
            history: vec![[0.0; 2]; HISTORY],
            history_range: 0..0,
            lag: 0,
            playing: false,
            draining: 0,
            covered_run: None,
            committed: vec![Coverage::default(); coverage_words],
            partial_commits: false,
            initial_partial: false,
            notifications: config.notifications,
            pending_notices: [0; 16],
            chunk_phase: 0,
            chunk_step: 0,
            gain: [1.0; 2],
            target_gain: [1.0; 2],
            gain_frames: 0,
            missing_frames: 0,
            audible: false,
            limit: None,
            drain: false,
            starved: false,
        }))
    }
    /// Source frames staged ahead of playback: 30 ms capped at half the ring.
    pub const fn staged_lead_frames(frames: u64, frequency: u32) -> u64 {
        let half = frames / 2;
        if half == 0 {
            return 0;
        }
        let wanted = frequency as u64 * 30 / 1_000;
        let wanted = if wanted == 0 { 1 } else { wanted };
        if wanted < half { wanted } else { half }
    }
    fn align(&self) -> u32 {
        u32::from(self.source.channels) * u32::from(self.source.bits) / 8
    }
    fn frames(&self) -> u64 {
        u64::from(self.source.bytes / self.align())
    }
    pub fn position(&self) -> u32 {
        (((self.phase >> 32) % self.frames()) * u64::from(self.align())) as u32
    }
    pub fn total_position(&self) -> u64 {
        (self.phase >> 32) * u64::from(self.align())
    }
    /// Exact 32.32 fixed-point source frame phase for sub-frame cursor interpolation.
    pub(crate) fn phase_q32(&self) -> u64 {
        self.phase
    }
    /// Monotonic source byte frontier of host staging (for staged rings) or
    /// resampler consumption (for unbuffered rings). Explicit future unlocks
    /// may refresh unconsumed frames within the staging window without moving
    /// this frontier backward.
    pub(crate) fn total_write_position(&self) -> u64 {
        let mut frame = self.phase >> 32;
        if self.playing {
            frame = if self.source.staged.is_empty() {
                frame.max(self.converter_frame)
            } else {
                frame.max(self.source.staged_end)
            };
        }
        frame * u64::from(self.align())
    }
    pub fn minimum_position(&self) -> u64 {
        self.minimum_position
    }
    fn clear_staged(&mut self, frame: u64) {
        self.source.staged_start = frame;
        self.source.staged_end = frame;
        self.converter_frame = frame;
        self.history_range = frame..frame;
        self.lag = self.phase.wrapping_sub(frame << 32) as i64;
        self.source.staged_valid.fill(0);
        self.source.staged_missing.fill(0);
        if let Some(effects) = &mut self.effects {
            effects.reset();
        }
    }
    fn is_staged_valid(&self, frame: u64) -> bool {
        if self.source.staged.is_empty()
            || frame < self.source.staged_start
            || frame >= self.source.staged_end
        {
            return false;
        }
        let idx = (frame as usize) & (self.source.staged.len() - 1);
        (self.source.staged_valid[idx / 64] >> (idx % 64)) & 1 != 0
    }
    fn is_staged_missing(&self, frame: u64) -> bool {
        if !self.is_staged_valid(frame) {
            return false;
        }
        let idx = (frame as usize) & (self.source.staged.len() - 1);
        (self.source.staged_missing[idx / 64] >> (idx % 64)) & 1 != 0
    }
    fn can_freeze(&self, frame: u64) -> bool {
        if !self.partial_commits {
            return true;
        }
        let total = self.frames();
        let pos = frame % total;
        self.committed[pos as usize / 64].covers(
            self.source.generation as u32,
            (frame / total) as u32,
            (pos % 64) as u32,
        )
    }
    fn try_freeze_frame(&mut self, frame: u64) {
        let idx = (frame as usize) & (self.source.staged.len() - 1);
        let word = idx / 64;
        let bit = 1u64 << (idx % 64);
        if self.source.staged_valid[word] & bit != 0 || !self.can_freeze(frame) {
            return;
        }
        let (sample, absent) = self.source.read_checked(frame);
        self.source.staged[idx] = sample;
        self.source.staged_valid[word] |= bit;
        if absent {
            self.source.staged_missing[word] |= bit;
        } else {
            self.source.staged_missing[word] &= !bit;
        }
    }
    fn refresh_staged(&mut self) {
        if !self.playing || self.source.staged.is_empty() {
            return;
        }
        for frame in self.source.staged_start..self.source.staged_end {
            self.try_freeze_frame(frame);
        }
    }
    fn clear_staged_range(&mut self, range: std::ops::Range<u64>) {
        if self.source.staged.is_empty() {
            return;
        }
        let mask = self.source.staged.len() - 1;
        for frame in range {
            let idx = frame as usize & mask;
            let bit = 1u64 << (idx % 64);
            self.source.staged_valid[idx / 64] &= !bit;
            self.source.staged_missing[idx / 64] &= !bit;
        }
    }
    fn stage_ahead(&mut self) {
        let play_frame = self.phase >> 32;
        self.clear_staged_range(self.source.staged_start..play_frame.min(self.source.staged_end));
        if self.source.staged_start < play_frame {
            self.source.staged_start = play_frame;
        }
        if self.source.staged_end < self.source.staged_start {
            self.source.staged_end = self.source.staged_start;
        }
        if self.converter_frame < self.source.staged_start {
            self.converter_frame = self.source.staged_start;
        }
        if !self.playing
            || self.source.staged.is_empty()
            || (!self.source.looping && play_frame >= self.frames())
        {
            return;
        }
        let lead = Self::staged_lead_frames(self.frames(), self.frequency);
        let mut target =
            (play_frame + lead).min(self.source.staged_start + self.source.staged.len() as u64);
        if !self.source.looping {
            target = target.min(self.frames());
        }
        while self.source.staged_end < target {
            let frame = self.source.staged_end;
            self.source.staged_end += 1;
            self.try_freeze_frame(frame);
        }
    }
    /// Contiguous coverage from the playback phase, bounded to one ring traversal.
    /// Playback only shortens the run found last, so it resumes at its end.
    pub(crate) fn lead_us(&mut self) -> Option<f64> {
        if !self.source.streaming || !self.playing {
            return None;
        }
        let total = self.frames();
        let first = self.phase >> 32;
        let limit = if self.source.looping {
            total
        } else {
            total.saturating_sub(first)
        };
        let generation = self.source.generation as u32;
        let run = self
            .covered_run
            .take()
            .filter(|(of, run)| *of == generation && run.start <= first && first <= run.end);
        let mut covered = run.map_or(0, |(_, run)| run.end - first);
        while covered < limit {
            let frame = first + covered;
            let position = frame % total;
            let bit = (position % 64) as u32;
            let run = (64 - u64::from(bit))
                .min(total - position)
                .min(limit - covered);
            let mask = self.source.written[position as usize / 64]
                .epochs
                .iter()
                .filter(|e| e.generation == generation && e.turn >= (frame / total) as u32)
                .fold(0, |mask, e| mask | e.mask);
            let available = u64::from((mask >> bit).trailing_ones()).min(run);
            covered += available;
            if available < run {
                break;
            }
        }
        self.covered_run = Some((generation, first..first + covered));
        let covered = covered.min(limit);
        let fraction = (self.phase & 0xffff_ffff) as f64 / 4294967296.0;
        Some((covered as f64 - fraction).max(0.0) * 1_000_000.0 / f64::from(self.frequency))
    }
    pub fn output_rate(&self) -> u32 {
        self.converter.rate
    }
    pub fn frequency(&self) -> u32 {
        self.frequency
    }
    pub(crate) fn prepare(&mut self, rate: u32, reset: bool) -> Result<(), String> {
        if !self.converter.matches(self.frequency, rate) {
            let converter = Converter::new(self.frequency, rate)?;
            let _ = self.retune(self.frequency, converter);
        } else if reset {
            self.converter_frame = self.phase >> 32;
            self.lag = (self.phase & u64::from(u32::MAX)) as i64;
            self.converter.reset();
            self.stage_ahead();
        }
        Ok(())
    }
    pub fn alignment(&self) -> u32 {
        self.align()
    }
    pub(crate) fn set_limit(&mut self, limit: Option<u64>) {
        self.limit = limit;
    }
    /// Playing with the position moving: not held at an exact ring's frontier.
    pub(crate) fn advancing(&self) -> bool {
        self.playing && !self.starved
    }
    fn held(&self, frame: u64) -> bool {
        self.limit.is_some_and(|limit| frame >= limit)
    }
    pub fn active(&self) -> bool {
        self.playing || self.draining != 0
    }
    pub fn set_notifications(&mut self, entries: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
        self.pending_notices.fill(0);
        std::mem::replace(&mut self.notifications, entries)
    }
    pub(crate) fn retune(&mut self, frequency: u32, converter: Converter) -> Converter {
        let centre = self.phase.wrapping_sub(self.lag as u64);
        self.frequency = frequency;
        self.converter_frame = self.phase >> 32;
        self.lag = (self.phase & u64::from(u32::MAX)) as i64;
        self.draining = 0;
        let old = std::mem::replace(&mut self.converter, converter);
        self.stage_ahead();
        if self.playing {
            self.prime(centre);
        }
        old
    }
    /// Fill the fresh converter's past with the frames fed before the play
    /// position and drop the output they lead to, so its next output centres
    /// near `centre`, the 32.32 source frame the old one's would have, instead
    /// of rising from silence. Without that past, or past the work limit, it
    /// starts from silence.
    fn prime(&mut self, centre: u64) {
        let start = self.converter_frame;
        let Some(from) = start.checked_sub(PAST_FRAMES) else {
            return;
        };
        // The outputs that bring the centre from `from` nearest to `centre`.
        let Some(past) = centre.checked_sub(from << 32) else {
            return;
        };
        let frequency = u128::from(self.frequency) << 32;
        let skip = ((u128::from(past) * u128::from(self.converter.rate) + frequency / 2)
            / frequency) as u64;
        let kept = &self.history_range;
        if !self.converter.resamples()
            || skip > PRIME_LIMIT
            || from < kept.start
            || kept.end < start
            || kept.end - from > HISTORY as u64
        {
            return;
        }
        let total = self.frames();
        let limit = self.limit;
        let Self {
            converter,
            converter_frame,
            history,
            history_range,
            source,
            effects,
            ..
        } = self;
        let mut frame = from;
        for _ in 0..skip {
            converter.next(|| {
                let source_frame = frame;
                if source_frame < start {
                    frame += 1;
                    return history[source_frame as usize & (HISTORY - 1)];
                }
                if limit.is_some_and(|limit| source_frame >= limit) {
                    return [0.0; 2];
                }
                frame += 1;
                Self::feed(source, effects, history, history_range, source_frame, total)
            });
        }
        *converter_frame = frame;
        let step = (u64::from(self.frequency) << 32) / u64::from(self.converter.rate);
        let primed = (from << 32).wrapping_add(skip.wrapping_mul(step));
        self.lag = self.phase.wrapping_sub(primed) as i64;
    }
    /// The source frame `frame` for the converter, kept to prime a later one.
    /// A frame fed again after a rate change keeps what its effects made of it.
    fn feed(
        source: &Source,
        effects: &mut Option<Box<Chain>>,
        history: &mut [[f32; 2]],
        range: &mut std::ops::Range<u64>,
        frame: u64,
        total: u64,
    ) -> [f32; 2] {
        let mut sample = source.read(frame, total);
        if let Some(effects) = effects {
            if range.contains(&frame) {
                return history[frame as usize & (HISTORY - 1)];
            }
            sample = effects.process(sample);
        }
        Self::record(history, range, frame, sample);
        sample
    }
    /// Keep `sample`, fed as source frame `frame`, to prime a later
    /// converter. A frame out of sequence starts the run anew.
    fn record(
        history: &mut [[f32; 2]],
        range: &mut std::ops::Range<u64>,
        frame: u64,
        sample: [f32; 2],
    ) {
        if frame < range.start || frame > range.end {
            range.start = frame;
        }
        history[frame as usize & (HISTORY - 1)] = sample;
        range.end = frame + 1;
    }
    pub fn set_position(&mut self, bytes: u32) {
        self.draining = 0;
        self.pending_notices.fill(0);
        let frame = u64::from(bytes / self.align());
        self.phase = frame << 32;
        self.minimum_position = frame * u64::from(self.align());
        self.clear_staged(frame);
        self.converter.reset();
        self.stage_ahead();
    }
    pub fn play(&mut self, looping: bool) {
        self.drain = false;
        let was_playing = self.playing;
        if !was_playing {
            self.minimum_position = self.total_position();
        }
        self.draining = 0;
        if !was_playing && self.source.written.iter().any(|cell| cell.pending != 0) {
            self.source.generation = (self.source.generation + 1) % u64::from(u32::MAX);
            let frames = self.frames();
            self.initial_partial = self.source.written.iter().enumerate().any(|(index, cell)| {
                let length = (frames - index as u64 * 64).min(64);
                let full = if length == 64 {
                    u64::MAX
                } else {
                    (1 << length) - 1
                };
                cell.pending != full
            });
            let committed_full = self.committed.iter().enumerate().all(|(index, cell)| {
                let length = (frames - index as u64 * 64).min(64);
                let full = if length == 64 {
                    u64::MAX
                } else {
                    (1 << length) - 1
                };
                cell.pending == full
            });
            self.partial_commits = !committed_full;
            let generation = self.source.generation as u32;
            self.covered_run = None;
            for cell in &mut self.source.written {
                if cell.pending != 0 {
                    cell.mark(generation, 0, cell.pending);
                    cell.pending = 0;
                }
            }
            for cell in &mut self.committed {
                if cell.pending != 0 {
                    cell.mark(generation, 0, cell.pending);
                    cell.pending = 0;
                }
            }
        }
        if was_playing && self.source.looping != looping && self.source.staged_end > self.frames() {
            let boundary = self.frames().max(self.source.staged_start);
            if looping {
                self.clear_staged_range(boundary..self.source.staged_end);
                self.source.staged_end = self.source.staged_end.min(boundary);
                self.converter_frame = self.converter_frame.min(self.source.staged_end);
            } else if !self.source.staged.is_empty() {
                let mask = self.source.staged.len() - 1;
                for frame in boundary..self.source.staged_end {
                    let idx = (frame as usize) & mask;
                    let bit = 1u64 << (idx % 64);
                    self.source.staged[idx] = [0.0; 2];
                    self.source.staged_valid[idx / 64] |= bit;
                    self.source.staged_missing[idx / 64] &= !bit;
                }
            }
        }
        self.source.looping = looping;
        self.playing = true;
        if !was_playing {
            self.clear_staged(self.phase >> 32);
        }
        self.stage_ahead();
    }
    pub fn stop(&mut self) {
        self.drain = false;
        self.playing = false;
        self.draining = 0;
        self.audible = false;
        self.clear_staged(self.phase >> 32);
        self.converter.reset();
    }
    /// Stop once the position reaches the write frontier, playing out what
    /// the resampler read ahead; a ring with no frontier stops now.
    pub fn drain(&mut self) {
        if self.limit.is_some() {
            self.drain = true;
        } else {
            self.stop();
        }
    }
    fn finish_drain(&mut self) {
        if self.drain && self.held(self.phase >> 32) {
            self.stop();
        }
    }
    pub fn set_gain(&mut self, gain: [f32; 2]) {
        self.target_gain = gain;
        self.gain_frames = (self.converter.rate / 200).max(1);
    }
    // An exclusive end at play is allowed. Both pieces use the original Lock.
    fn future_lock(&self, (offset, len): (u32, u32)) -> bool {
        let total = self.frames();
        let start = u64::from(offset / self.align());
        let dist = (start + total - (self.phase >> 32) % total) % total;
        self.playing && start < total && dist > 0 && dist + u64::from(len / self.align()) <= total
    }
    fn mark_coverage(
        cells: &mut [Coverage],
        window: &StagingWindow<'_>,
        span: MarkSpan,
        check_cells: bool,
    ) {
        let cur_turn = span.current / span.total;
        let cur_rem = span.current % span.total;
        let horizon = window.horizon();
        let (mut frame, mut count) = (span.frame, span.count);
        while count != 0 {
            frame %= span.total;
            let bit = (frame % 64) as u32;
            if !span.playing {
                let run = (64 - u64::from(bit)).min(count).min(span.total - frame);
                let mask = if run == 64 {
                    u64::MAX
                } else {
                    ((1 << run) - 1) << bit
                };
                cells[frame as usize / 64].pending |= mask;
                frame += run;
                count -= run;
                continue;
            }
            let base_turn = cur_turn + u64::from(frame < cur_rem);
            let base_frame = base_turn * span.total + frame;
            if base_frame < horizon {
                let is_covered = check_cells
                    && cells[frame as usize / 64].covers(span.generation, base_turn as u32, bit);
                let next_turn = !window.can_refresh(base_frame)
                    && (base_frame < window.converter || window.is_valid(base_frame) || is_covered);
                let turn = base_turn + u64::from(next_turn);
                cells[frame as usize / 64].mark(span.generation, turn as u32, 1u64 << bit);
                frame += 1;
                count -= 1;
            } else {
                let end = if frame < cur_rem { cur_rem } else { span.total };
                let run = (64 - u64::from(bit)).min(count).min(end - frame);
                let mask = if run == 64 {
                    u64::MAX
                } else {
                    ((1 << run) - 1) << bit
                };
                cells[frame as usize / 64].mark(span.generation, base_turn as u32, mask);
                frame += run;
                count -= run;
            }
        }
    }
    pub(crate) fn attach_items(&mut self, items: Lane<RingItem>) {
        self.items = Some(items);
    }
    /// Apply, in order, the items handed over before the `through`-th whose
    /// earlier commands are among the `commands` taken, while `retired` has
    /// room for a replaced converter. Returns the items taken.
    pub(crate) fn take_items(
        &mut self,
        through: u64,
        commands: u64,
        retired: &mut Producer<Retired>,
    ) -> u64 {
        let mut count = 0;
        while !retired.is_full()
            && let Some(item) = self
                .items
                .as_mut()
                .and_then(|items| items.next(through, commands))
        {
            count += 1;
            self.apply(item, retired);
        }
        count
    }
    /// Take one item, from the lane or sent as a command when it was full.
    pub(crate) fn apply(&mut self, item: RingItem, retired: &mut Producer<Retired>) {
        match item {
            RingItem::Mark(mark) if mark.committed => {
                self.commit_piece(mark.offset, mark.len, mark.lock)
            }
            RingItem::Mark(mark) => {
                if mark.len != 0 {
                    self.lead.refill(mark.now_us);
                }
                self.written(mark.offset, mark.len);
            }
            RingItem::Retune(frequency, converter) => {
                let old = self.retune(frequency, converter);
                let result = retired.push(Retired::Converter(old));
                debug_assert!(result.is_ok());
            }
            RingItem::Effects(effects) => {
                if let Some(old) = std::mem::replace(&mut self.effects, effects) {
                    let result = retired.push(Retired::Effects(old));
                    debug_assert!(result.is_ok());
                }
            }
            RingItem::Effect(index, effect) => {
                if let Some(effects) = &mut self.effects {
                    effects.set(index, effect);
                }
            }
        }
    }
    /// Mix one block into `mix`, then publish to `state` the position it
    /// reached and send the notifications it crossed.
    pub(crate) fn mix(
        &mut self,
        source: u64,
        state: &RingState,
        generation: u64,
        publish_epoch: u64,
        mix: &mut Mix,
    ) {
        let (pts, step) = (mix.pts, mix.step);
        let before = self.missing_frames;
        let was_playing = self.advancing();
        let start_phase_q32 = self.phase_q32();
        self.set_limit(state.limit(generation));
        let played_frames = self.render(mix.output, mix.channels, mix.rate, mix.missing);
        let playing = self.advancing();
        mix.missed(self.missing_frames - before);
        mix.audible += u64::from(self.audible);
        let due = pts + mix.output.len() as f64 / f64::from(mix.channels) * step;
        let start_ns = (pts * 1_000.0).round() as u64;
        let state_pts_ns = if playing {
            (due * 1_000.0).round() as u64
        } else if was_playing {
            ((pts + played_frames as f64 * step) * 1_000.0).round() as u64
        } else {
            state.map.last_end_ns(generation).unwrap_or(start_ns)
        };
        let state_pts = state_pts_ns / 1_000;
        state.sequence.fetch_add(1, Ordering::AcqRel);
        std::sync::atomic::fence(Ordering::Release);
        let anchor = Anchor {
            generation,
            publish_epoch,
            start_ns,
            start_phase_q32,
            pts_ns: state_pts_ns,
            phase_q32: self.phase_q32(),
            frequency: self.frequency(),
            playing,
        };
        if was_playing && !playing {
            // Playing up to where it stopped, then stopped.
            state.map.extend(
                Anchor {
                    playing: true,
                    ..anchor
                },
                start_ns,
            );
            state.map.extend(
                Anchor {
                    start_phase_q32: anchor.phase_q32,
                    ..anchor
                },
                state_pts_ns,
            );
        } else {
            state.map.extend(anchor, start_ns);
        }
        state
            .write_position
            .store(self.total_write_position(), Ordering::Relaxed);
        state
            .minimum_position
            .store(self.minimum_position(), Ordering::Relaxed);
        state.bytes.store(self.source.bytes, Ordering::Relaxed);
        state.align.store(self.alignment(), Ordering::Relaxed);
        state.looping.store(self.source.looping, Ordering::Relaxed);
        state.generation.store(generation, Ordering::Relaxed);
        state.sequence.fetch_add(1, Ordering::Release);
        let mut sent = false;
        self.notifications(|event, frames, stop| {
            let success = mix.send(AudioEvent::Notification {
                source,
                generation,
                event,
                due_us: state_pts,
                crossed_us: (pts + f64::from(frames) * step).ceil() as u64,
                stop,
            });
            sent |= success;
            success
        });
        if sent {
            mix.wake();
        }
    }
    /// Whether each block must visit it: it renders, or it still owes a
    /// pass for items or notifications.
    pub(crate) fn needs_pass(&self) -> bool {
        self.active() || self.unfinished()
    }
    /// Whether the mixer still owes this voice a pass: items not taken yet,
    /// or notifications not sent.
    pub(crate) fn unfinished(&self) -> bool {
        self.pending_notices.iter().any(|&word| word != 0)
            || self.items.as_ref().is_some_and(Lane::pending)
    }
    /// On the execution thread, drop the items never taken; returns how many.
    pub(crate) fn discard_items(&mut self) -> u64 {
        self.items.as_mut().map_or(0, Lane::discard)
    }
    /// Called at a successful Lock, including outstanding locks whose contents
    /// remain hardware-visible. Full preload stays a static loop; streaming is
    /// learned from partial preload, refill notifications and an active refill.
    pub fn written(&mut self, offset: u32, len: u32) {
        if len == 0 {
            return;
        }
        if self.playing
            && self.initial_partial
            && self.notifications.len() >= 2
            && len < self.source.bytes
        {
            self.source.streaming = true;
        }
        self.mark_range(offset, len, (offset, len), false);
    }
    /// Called at Unlock once guest PCM bytes are written into shared storage,
    /// freezing newly committed frames inside the active staging window.
    pub fn committed(&mut self, offset: u32, len: u32) {
        self.commit_piece(offset, len, (offset, len));
    }
    fn commit_piece(&mut self, offset: u32, len: u32, lock: (u32, u32)) {
        if len == 0 {
            return;
        }
        if self.playing && len < self.source.bytes {
            self.partial_commits = true;
        }
        self.mark_range(offset, len, lock, true);
    }
    fn mark_range(&mut self, offset: u32, len: u32, lock: (u32, u32), commit: bool) {
        let align = self.align();
        let span = MarkSpan {
            playing: self.playing,
            generation: self.source.generation as u32,
            current: self.phase >> 32,
            total: self.frames(),
            frame: u64::from(offset / align),
            count: u64::from(len / align),
        };
        let future = self.future_lock(lock);
        let refresh = {
            let window = StagingWindow {
                valid: &self.source.staged_valid,
                len: self.source.staged.len(),
                start: self.source.staged_start,
                end: self.source.staged_end,
                converter: self.converter_frame,
                refresh_future: future,
            };
            self.covered_run = None;
            Self::mark_coverage(&mut self.source.written, &window, span, !commit);
            if !commit {
                return;
            }
            Self::mark_coverage(&mut self.committed, &window, span, false);
            let dist = (span.frame + span.total - span.current % span.total) % span.total;
            window.refresh_range(span.current + dist, span.count)
        };
        self.clear_staged_range(refresh);
        self.refresh_staged();
    }
    fn render_native(&mut self, out: &mut [f32], channels: u16, missing: &mut [u64]) -> usize {
        self.audible = false;
        if !self.playing || channels == 0 {
            if !self.playing {
                self.draining = 0;
            }
            return 0;
        }
        self.stage_ahead();
        let first = self.phase >> 32;
        (self.chunk_phase, self.chunk_step) = (self.phase, 1 << 32);
        let total = self.frames();
        let mut played_frames = 0;
        self.starved = false;
        for (index, output) in out.chunks_exact_mut(usize::from(channels)).enumerate() {
            let frame = self.phase >> 32;
            if !self.source.looping && frame >= total {
                self.playing = false;
                for (i, &(offset, _)) in self.notifications.iter().enumerate() {
                    if offset == u32::MAX {
                        self.pending_notices[i / 64] |= 1 << (i % 64);
                    }
                }
                break;
            }
            if self.held(frame) {
                self.starved = true;
                break;
            }
            if self.source.streaming {
                let position = frame % total;
                let cell = self.source.written[position as usize / 64];
                let covered = cell.covers(
                    self.source.generation as u32,
                    (frame / total) as u32,
                    (position % 64) as u32,
                );
                let absent = !covered || self.is_staged_missing(frame);
                self.missing_frames += u64::from(absent);
                if absent {
                    missing[index / 64] |= 1 << (index % 64);
                }
            }
            let sample = Self::feed(
                &self.source,
                &mut self.effects,
                &mut self.history,
                &mut self.history_range,
                frame,
                total,
            );
            if self.gain_frames != 0 {
                for (gain, target) in self.gain.iter_mut().zip(self.target_gain) {
                    *gain += (target - *gain) / self.gain_frames as f32;
                }
                self.gain_frames -= 1;
            }
            let sample = [sample[0] * self.gain[0], sample[1] * self.gain[1]];
            self.audible |= sample[0].abs() > 0.00001 || sample[1].abs() > 0.00001;
            if channels == 1 {
                output[0] += (sample[0] + sample[1]) * 0.5;
            } else {
                output[0] += sample[0];
                output[1] += sample[1];
            }
            played_frames += 1;
            self.phase = self.phase.wrapping_add(1u64 << 32);
            self.converter_frame = self.phase >> 32;
        }
        self.finish_drain();
        self.stage_ahead();
        self.crossed_notifications(first, self.phase >> 32);
        played_frames
    }
    pub fn render(
        &mut self,
        out: &mut [f32],
        channels: u16,
        rate: u32,
        missing: &mut [u64],
    ) -> usize {
        if rate == self.frequency && rate == self.converter.rate {
            return self.render_native(out, channels, missing);
        }
        self.audible = false;
        if !self.active() || channels == 0 || rate != self.converter.rate {
            return 0;
        }
        self.stage_ahead();
        let first = self.phase >> 32;
        let step = (u64::from(self.frequency) << 32) / u64::from(rate);
        (self.chunk_phase, self.chunk_step) = (self.phase, step);
        let total = self.frames();
        let mut played_frames = 0;
        let limit = self.limit;
        self.starved = false;
        for (index, output) in out.chunks_exact_mut(usize::from(channels)).enumerate() {
            let frame = self.phase >> 32;
            if self.playing && !self.source.looping && frame >= total {
                self.playing = false;
                self.draining = self.converter.tail_frames();
                for (i, &(offset, _)) in self.notifications.iter().enumerate() {
                    if offset == u32::MAX {
                        self.pending_notices[i / 64] |= 1 << (i % 64);
                    }
                }
            }
            if !self.active() {
                break;
            }
            self.stage_ahead();
            let position = frame % total;
            let cell = self.source.written[position as usize / 64];
            let covered = cell.covers(
                self.source.generation as u32,
                (frame / total) as u32,
                (position % 64) as u32,
            );
            let absent = self.playing
                && self.source.streaming
                && (!covered || self.is_staged_missing(frame));
            self.missing_frames += u64::from(absent);
            if absent {
                missing[index / 64] |= 1 << (index % 64);
            }
            let sample = self.converter.next(|| {
                let source_frame = self.converter_frame;
                if limit.is_some_and(|limit| source_frame >= limit) {
                    return [0.0; 2];
                }
                self.converter_frame += 1;
                Self::feed(
                    &self.source,
                    &mut self.effects,
                    &mut self.history,
                    &mut self.history_range,
                    source_frame,
                    total,
                )
            });
            for (gain, target) in self.gain.iter_mut().zip(self.target_gain) {
                if self.gain_frames != 0 {
                    *gain += (target - *gain) / self.gain_frames as f32;
                }
            }
            self.gain_frames = self.gain_frames.saturating_sub(1);
            let sample = [sample[0] * self.gain[0], sample[1] * self.gain[1]];
            self.audible |= sample.iter().any(|value| value.abs() > 0.00001);
            if channels == 1 {
                output[0] += (sample[0] + sample[1]) * 0.5;
            } else {
                output[0] += sample[0];
                output[1] += sample[1];
            }
            if self.playing && self.held(frame) {
                self.starved = true;
            } else if self.playing {
                played_frames += 1;
                self.phase = self.phase.wrapping_add(step);
            } else {
                self.draining = self.draining.saturating_sub(1);
            }
        }
        self.finish_drain();
        self.stage_ahead();
        self.crossed_notifications(first, self.phase >> 32);
        played_frames
    }
    fn crossed_notifications(&mut self, first: u64, last: u64) {
        let total = self.frames();
        for (i, &(offset, _)) in self.notifications.iter().enumerate() {
            if offset == u32::MAX || (!self.source.looping && first >= total) {
                continue;
            }
            let offset = u64::from(offset / self.align());
            let occurrence = first / total * total + offset;
            let occurrence = if occurrence < first {
                occurrence + total
            } else {
                occurrence
            };
            if occurrence < last {
                self.pending_notices[i / 64] |= 1 << (i % 64);
            }
        }
    }
    /// Output frames into the last rendered chunk at which its play position
    /// reached `offset`, or for the stop event, the end of a one-shot buffer.
    /// A crossing left from an earlier chunk whose event queue was full
    /// counts from the chunk's start.
    fn crossed_frames(&self, offset: u32) -> u32 {
        let total = self.frames();
        if self.chunk_step == 0 || total == 0 {
            return 0;
        }
        let first = self.chunk_phase >> 32;
        let occurrence = if offset == u32::MAX {
            if self.source.looping || first >= total {
                return 0;
            }
            total
        } else {
            let occurrence = first / total * total + u64::from(offset / self.align());
            let occurrence = if occurrence < first {
                occurrence + total
            } else {
                occurrence
            };
            if occurrence >= self.phase >> 32 {
                return 0;
            }
            occurrence
        };
        ((occurrence << 32).saturating_sub(self.chunk_phase)).div_ceil(self.chunk_step) as u32
    }
    /// Returns pending notifications, each with the output frame of the last
    /// chunk at which it was crossed and whether it is the stop event, without
    /// allocation. A saturated event queue leaves the bit set so a later
    /// callback can retry instead of losing it.
    pub fn notifications(&mut self, mut send: impl FnMut(u32, u32, bool) -> bool) {
        for word in 0..self.pending_notices.len() {
            while self.pending_notices[word] != 0 {
                let bit = self.pending_notices[word].trailing_zeros() as usize;
                let (offset, event) = self.notifications[word * 64 + bit];
                if !send(event, self.crossed_frames(offset), offset == u32::MAX) {
                    return;
                }
                self.pending_notices[word] &= !(1 << bit);
            }
        }
    }
}

/// A segment's play position at `now_us` in bytes, and whether a one-shot
/// end is still draining toward the device.
fn interpolate(
    anchor: &Anchor,
    now_us: u64,
    align: u32,
    bytes: u32,
    looping: bool,
) -> (i128, bool) {
    let now_ns = i128::from(now_us) * 1_000;
    let base = (anchor.phase_q32 >> 32) * u64::from(align);
    let draining_end = !looping && base >= u64::from(bytes) && now_ns < i128::from(anchor.pts_ns);
    let pos = if anchor.playing || draining_end {
        // A playing segment runs from its start anchor, which stays put while
        // mixing extends it, so the position never steps back; a draining end
        // runs back from where mixing stopped.
        let (from_ns, from_phase) = if anchor.playing {
            (anchor.start_ns, anchor.start_phase_q32)
        } else {
            (anchor.pts_ns, anchor.phase_q32)
        };
        let delta_ns = now_ns - i128::from(from_ns);
        let delta_q32 = ((delta_ns * i128::from(anchor.frequency)) << 32).div_euclid(1_000_000_000);
        let frame = (i128::from(from_phase) + delta_q32).div_euclid(1i128 << 32);
        frame * i128::from(align)
    } else {
        i128::from(base)
    };
    (pos, draining_end)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Silence;
    impl SharedReadView for Silence {
        fn len(&self) -> usize {
            131
        }
        fn load_u8(&self, _: usize) -> u8 {
            128
        }
    }
    /// One second of 16-bit mono at 22050 Hz: a 441 Hz sine at half scale,
    /// or with `dc` a constant half scale.
    struct Tone {
        dc: bool,
    }
    impl SharedReadView for Tone {
        fn len(&self) -> usize {
            22050 * 2
        }
        fn load_u8(&self, index: usize) -> u8 {
            let frame = index / 2;
            let value = if self.dc {
                0.5
            } else {
                0.5 * (std::f64::consts::TAU * 441.0 * frame as f64 / 22050.0).sin()
            };
            let sample = (value * 32767.0).round() as i16;
            sample.to_le_bytes()[index % 2]
        }
    }

    /// Float mono frames.
    struct Frames(Vec<f32>);
    impl SharedReadView for Frames {
        fn len(&self) -> usize {
            self.0.len() * 4
        }
        fn load_u8(&self, index: usize) -> u8 {
            self.0[index / 4].to_le_bytes()[index % 4]
        }
    }

    // spec: DEV-AUDIO-15
    #[test]
    fn effects_run_once_over_each_source_frame_before_the_rate() {
        let echo = [Effect::Echo(crate::effects::Echo {
            wet_dry_mix: 50.0,
            feedback: 50.0,
            left_ms: 10.0,
            right_ms: 10.0,
            swap: false,
        })];
        let dry: Vec<f32> = (0..22050)
            .map(|frame| 0.5 * (frame as f32 * 0.05).sin())
            .collect();
        let mut chain = Chain::new(&echo, 1, 22050);
        let wet = dry.iter().map(|&s| chain.process([s; 2])[0]).collect();
        let voice = |frames: Vec<f32>| {
            RingVoice::new(RingConfig {
                bytes: frames.len() as u32 * 4,
                view: Arc::new(Frames(frames)),
                channels: 1,
                bits: 32,
                float: true,
                frequency: 22050,
                output_rate: 44100,
                notifications: Vec::new(),
            })
            .unwrap()
        };
        let run = |voice: &mut RingVoice| {
            let mut sound = Vec::new();
            for frequency in [22050, 44100, 30000, 22050] {
                drop(voice.retune(frequency, Converter::new(frequency, 44100).unwrap()));
                let mut block = [0.0; 1024];
                voice.render(&mut block, 2, 44100, &mut [0; 4]);
                sound.extend(block);
            }
            sound
        };
        let mut plain = voice(wet);
        let mut effected = voice(dry);
        effected.effects = Some(Box::new(Chain::new(&echo, 1, 22050)));
        plain.play(false);
        effected.play(false);
        let expected = run(&mut plain);
        assert!(expected.iter().any(|sample| sample.abs() > 0.1));
        assert_eq!(run(&mut effected), expected);
        // A seek forgets the echoes so far.
        plain.set_position(0);
        effected.set_position(0);
        assert_eq!(run(&mut effected), run(&mut plain));
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_stop_event_is_timed_where_a_one_shot_buffer_ends() {
        for (frequency, output_rate, end) in [(22050, 22050, 100), (22050, 44100, 200)] {
            let mut voice = RingVoice::new(RingConfig {
                view: Arc::new(Tone { dc: true }),
                bytes: 200,
                channels: 1,
                bits: 16,
                float: false,
                frequency,
                output_rate,
                notifications: vec![(u32::MAX, 7)],
            })
            .unwrap();
            voice.play(false);
            voice.render(&mut [0.0; 256], 1, output_rate, &mut [0; 4]);
            let mut sent = Vec::new();
            voice.notifications(|event, frames, stop| {
                assert!(stop);
                sent.push((event, frames));
                true
            });
            assert_eq!(sent, [(7, end)], "{output_rate} Hz output");
        }
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_rate_change_runs_the_output_on_without_a_dip_or_a_skip() {
        for dc in [true, false] {
            let mut voice = RingVoice::new(RingConfig {
                view: Arc::new(Tone { dc }),
                bytes: 22050 * 2,
                channels: 1,
                bits: 16,
                float: false,
                frequency: 22050,
                output_rate: 44100,
                notifications: vec![],
            })
            .unwrap();
            voice.play(true);
            let mut missing = [0u64; 4];
            let mut out = vec![0.0f32; 4096];
            voice.render(&mut out, 1, 44100, &mut missing);
            let mut last = out[out.len() - 1];
            // Up, down, to the output rate and away from it, back to the
            // source rate, and a small Doppler step.
            for frequency in [23000, 21000, 44100, 23000, 22050, 22100] {
                // The sine's steepest step, with a quarter for the filter.
                let steepest =
                    0.5 * std::f32::consts::TAU * 441.0 * frequency as f32 / 22050.0 / 44100.0;
                drop(voice.retune(frequency, Converter::new(frequency, 44100).unwrap()));
                out.fill(0.0);
                voice.render(&mut out, 1, 44100, &mut missing);
                for (index, &sample) in out.iter().enumerate() {
                    if dc {
                        assert!(
                            (sample - 0.5).abs() < 0.005,
                            "{frequency} Hz output {index} at {sample}"
                        );
                    } else {
                        assert!(
                            (sample - last).abs() < steepest * 1.25,
                            "{frequency} Hz output {index} jumps from {last} to {sample}"
                        );
                    }
                    last = sample;
                }
            }
        }
    }

    // spec: MEDIA-AUDIO-4
    #[test]
    fn lead_matches_frame_coverage_across_wrap_generations_and_partial_words() {
        let mut voice = RingVoice::new(RingConfig {
            view: Arc::new(Silence),
            bytes: 131,
            channels: 1,
            bits: 8,
            float: false,
            frequency: 1000,
            output_rate: 1000,
            notifications: vec![],
        })
        .unwrap();
        voice.playing = true;
        voice.source.streaming = true;
        voice.source.generation = 7;
        for (cell, mask) in voice
            .source
            .written
            .iter_mut()
            .zip([u64::MAX, u64::MAX ^ (1 << 20), 7])
        {
            cell.epochs = [
                Written {
                    generation: 7,
                    turn: 2,
                    mask,
                },
                Written {
                    generation: 7,
                    turn: 3,
                    mask: 0xffff,
                },
                Written::default(),
            ];
        }
        for looping in [false, true] {
            voice.source.looping = looping;
            for first in 0..524 {
                voice.phase = (first << 32) | 0x4000_0000;
                let limit = if looping {
                    131
                } else {
                    131u64.saturating_sub(first)
                };
                let count = (0..limit)
                    .take_while(|n| {
                        let frame = first + n;
                        let pos = frame % 131;
                        voice.source.written[pos as usize / 64].covers(
                            7,
                            (frame / 131) as u32,
                            (pos % 64) as u32,
                        )
                    })
                    .count();
                assert_eq!(
                    voice.lead_us(),
                    Some((count as f64 - 0.25).max(0.0) * 1000.0)
                );
            }
        }
        voice.source.generation = 8;
        assert_eq!(voice.lead_us(), Some(0.0));
        voice.playing = false;
        assert_eq!(voice.lead_us(), None);
    }

    struct BytesView(Vec<u8>);
    impl SharedReadView for BytesView {
        fn len(&self) -> usize {
            self.0.len()
        }
        fn load_u8(&self, offset: usize) -> u8 {
            self.0[offset]
        }
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn stereo_pcm16_reads_one_frame_at_its_byte_offset() {
        struct Pairs;
        impl SharedReadView for Pairs {
            fn len(&self) -> usize {
                8
            }
            fn load_u8(&self, _: usize) -> u8 {
                panic!("expected a frame copy")
            }
            fn copy_into(&self, at: usize, out: &mut [u8]) {
                assert_eq!(at, 4);
                out.copy_from_slice(&[0, 0x80, 0, 0x40]);
            }
        }
        let voice = RingVoice::new(RingConfig {
            view: Arc::new(Pairs),
            bytes: 8,
            channels: 2,
            bits: 16,
            float: false,
            frequency: 44100,
            output_rate: 48000,
            notifications: vec![],
        })
        .unwrap();
        assert_eq!(voice.source.read_checked(1), ([-1.0, 0.5], false));
    }

    #[test]
    fn extended_pcm_float_and_multichannel_rings_render_expected_stereo_levels() {
        // 24-bit stereo: [+0.5, -0.25]
        let mut pcm24 = Vec::new();
        pcm24.extend_from_slice(&0x400000i32.to_le_bytes()[0..3]);
        pcm24.extend_from_slice(&(-0x200000i32).to_le_bytes()[0..3]);
        pcm24.extend_from_slice(&[0; 6]);
        let mut v24 = RingVoice::new(RingConfig {
            view: Arc::new(BytesView(pcm24)),
            bytes: 12,
            channels: 2,
            bits: 24,
            float: false,
            frequency: 1000,
            output_rate: 1000,
            notifications: vec![],
        })
        .unwrap();
        v24.written(0, 12);
        v24.play(false);
        let mut out = [0.0; 2];
        v24.render(&mut out, 2, 1000, &mut [0]);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 0.25).abs() < 1e-5);

        // 32-bit float 6-channel (FL=0.25, FR=-0.25, FC=0.5, LFE=0.9, BL=0.2, BR=-0.2), +NaN guard
        let mut flt6 = Vec::new();
        for s in [
            0.25f32,
            -0.25,
            0.5,
            0.9,
            0.2,
            -0.2,
            f32::NAN,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
        ] {
            flt6.extend_from_slice(&s.to_le_bytes());
        }
        let mut v6 = RingVoice::new(RingConfig {
            view: Arc::new(BytesView(flt6)),
            bytes: 48,
            channels: 6,
            bits: 32,
            float: true,
            frequency: 1000,
            output_rate: 1000,
            notifications: vec![],
        })
        .unwrap();
        v6.written(0, 48);
        v6.play(false);
        let mut out6 = [0.0; 4];
        v6.render(&mut out6, 2, 1000, &mut [0]);
        let expected_l = 0.25 + 0.5 * 0.707_106_77 + 0.2 * 0.5;
        let expected_r = -0.25 + 0.5 * 0.707_106_77 - 0.2 * 0.5;
        assert!((out6[0] - expected_l).abs() < 1e-5);
        assert!((out6[1] - expected_r).abs() < 1e-5);
        assert_eq!(out6[2], 0.0);
    }

    use std::sync::atomic::AtomicI16;
    struct MutableRing(Vec<AtomicI16>);
    impl SharedReadView for MutableRing {
        fn len(&self) -> usize {
            self.0.len() * 2
        }
        fn load_u8(&self, offset: usize) -> u8 {
            self.0[offset / 2].load(Ordering::Relaxed).to_le_bytes()[offset % 2]
        }
    }
    fn preloaded(frames_written: u32) -> (Box<RingVoice>, Arc<MutableRing>) {
        streaming_ring(8192, frames_written)
    }
    fn streaming_ring(frames: u32, frames_written: u32) -> (Box<RingVoice>, Arc<MutableRing>) {
        let data = Arc::new(MutableRing(
            (0..frames).map(|_| AtomicI16::new(1000)).collect(),
        ));
        let mut voice = RingVoice::new(RingConfig {
            view: data.clone(),
            bytes: frames * 2,
            channels: 1,
            bits: 16,
            float: false,
            frequency: 48000,
            output_rate: 48000,
            notifications: vec![(frames / 2, 1), (frames * 3 / 2, 1)],
        })
        .unwrap();
        voice.written(0, frames_written * 2);
        voice.committed(0, frames_written * 2);
        voice.play(true);
        (voice, data)
    }
    // spec: DEV-AUDIO-1
    #[test]
    fn deferred_wrapped_write_keeps_current_turn_in_the_same_coverage_word() {
        let (mut voice, _) = streaming_ring(64, 63);
        let mut miss = [0];
        voice.render(&mut [0.; 32], 1, 48000, &mut miss);
        voice.written(0, 16 * 2);
        voice.committed(0, 16 * 2);
        voice.render(&mut [0.; 16], 1, 48000, &mut miss);
        // The write covers play, so the frozen head now belongs to turn 2.
        voice.written(0, 49 * 2);
        voice.committed(0, 49 * 2);
        assert_eq!(voice.lead_us(), Some(312.5));
        let mut out = [0.; 15];
        voice.render(&mut out, 1, 48000, &mut miss);
        assert_eq!(out, [1000. / 32768.; 15]);
        assert_eq!(miss, [0]);
    }
    // spec: DEV-AUDIO-1
    #[test]
    fn committed_future_unlock_refreshes_prestaged_samples_without_turn_skew() {
        let (mut voice, data) = preloaded(4512);
        // Advance to frame 3072 so stage_ahead() pre-stages [3072..4512) (416 frames past 4096).
        let mut buf = vec![0.0f32; 3072];
        let mut miss = [0u64; 64];
        voice.render(&mut buf, 1, 48000, &mut miss);
        assert_eq!(voice.phase >> 32, 3072);
        assert_eq!(voice.source.staged_end, 4512);

        // Guest explicitly unlocks second half [4096..8192) strictly ahead of play_frame 3072.
        voice.written(4096 * 2, 4096 * 2);
        for slot in &data.0[4096..8192] {
            slot.store(16384, Ordering::Relaxed);
        }
        voice.stage_ahead();
        assert!(voice.is_staged_valid(4096));
        assert_eq!(voice.source.read(4096, 8192)[0], 1000.0 / 32768.0);
        voice.committed(4096 * 2, 4096 * 2);

        // Write cursor stays monotonic at 4512 frames.
        assert_eq!(voice.total_write_position(), 4512 * 2);

        // Render [3072..4608): [3072..4096) keeps old samples, [4096..4608) plays new 16384 (~0.5)
        // with no stale slice at [4096..4512).
        let mut next = vec![0.0f32; 1536];
        voice.render(&mut next, 1, 48000, &mut miss);
        let expected_old = 1000.0 / 32768.0;
        let expected_new = 16384.0 / 32768.0;
        assert!((next[0] - expected_old).abs() < 1e-4);
        assert!((next[1023] - expected_old).abs() < 1e-4);
        assert!(
            (next[1024] - expected_new).abs() < 1e-4,
            "frame 4096 stayed stale: {}",
            next[1024]
        );
        assert!(
            (next[1440] - expected_new).abs() < 1e-4,
            "frame 4512 mismatch: {}",
            next[1440]
        );

        assert!(voice.source.streaming);
        for n in [3584, 4096] {
            voice.render(&mut vec![0.; n], 1, 48000, &mut miss);
        }
        assert_eq!(voice.phase >> 32, 8192 + 4096);
        assert_eq!(voice.lead_us(), Some(0.));
        miss.fill(0);
        next.fill(0.);
        voice.render(&mut next[..416], 1, 48000, &mut miss);
        assert!(next[..416].iter().all(|&x| x == 0.));
        assert!((0..416).all(|i| miss[i / 64] & (1 << (i % 64)) != 0));
    }
    // spec: DEV-AUDIO-1, DEV-AUDIO-11
    #[test]
    fn split_unlock_covering_play_preserves_staged_next_turn() {
        let (mut voice, data) = preloaded(8192);
        let mut miss = [0; 64];
        for _ in 0..2 {
            voice.render(&mut [0.; 3584], 1, 48000, &mut miss);
        }
        assert_eq!(voice.source.staged_end, 8608);
        let lock = (7000 * 2, (8192 - 7000 + 512) * 2);
        voice.written(lock.0, lock.1);
        for slot in &data.0[..512] {
            slot.store(16384, Ordering::Relaxed);
        }
        voice.commit_piece(lock.0, (8192 - 7000) * 2, lock);
        voice.commit_piece(0, 512 * 2, lock);
        let mut out = [0.; 1440];
        voice.render(&mut out, 1, 48000, &mut miss);
        assert!(
            out[1024..]
                .iter()
                .all(|&x| (x - 1000. / 32768.).abs() < 1e-4)
        );
        // Frozen turn-1 frames [0..416) were not refreshed, so their unlock targets turn 2.
        let generation = voice.source.generation as u32;
        for frame in 0..416u32 {
            let cell = frame as usize / 64;
            let bit = frame % 64;
            assert!(voice.source.written[cell].covers(generation, 2, bit));
            assert!(voice.committed[cell].covers(generation, 2, bit));
        }
        for frame in 416..512u32 {
            let cell = frame as usize / 64;
            let bit = frame % 64;
            assert!(voice.source.written[cell].covers(generation, 1, bit));
            assert!(voice.committed[cell].covers(generation, 1, bit));
            assert!(!voice.committed[cell].covers(generation, 2, bit));
        }
    }
    // spec: DEV-AUDIO-1
    #[test]
    fn lock_render_unlock_keeps_written_and_committed_on_same_turn() {
        let (mut voice, data) = preloaded(4512);
        let mut miss = [0u64; 64];
        voice.render(&mut vec![0.0f32; 3072], 1, 48000, &mut miss);
        assert_eq!(voice.phase >> 32, 3072);

        // Lock [4096..4512) while strictly ahead of play, write new PCM, then
        // advance play to 4096 before Unlock so future_lock turns false.
        voice.written(4096 * 2, 416 * 2);
        for slot in &data.0[4096..4512] {
            slot.store(16384, Ordering::Relaxed);
        }
        voice.render(&mut vec![0.0f32; 1024], 1, 48000, &mut miss);
        assert_eq!(voice.phase >> 32, 4096);
        voice.committed(4096 * 2, 416 * 2);

        let expected_old = 1000.0 / 32768.0;
        let expected_new = 16384.0 / 32768.0;

        // Current turn still plays the pre-staged old samples.
        let mut cur = vec![0.0f32; 416];
        miss.fill(0);
        voice.render(&mut cur, 1, 48000, &mut miss);
        assert!(cur.iter().all(|&x| (x - expected_old).abs() < 1e-4));

        // Advance to turn 1 frame 4096 and verify the new samples play with 0 missing frames.
        for n in [3680, 4096] {
            voice.render(&mut vec![0.0f32; n], 1, 48000, &mut miss);
        }
        assert_eq!(voice.phase >> 32, 8192 + 4096);
        let mut next = vec![0.0f32; 416];
        miss.fill(0);
        voice.render(&mut next, 1, 48000, &mut miss);
        assert!(next.iter().all(|&x| (x - expected_new).abs() < 1e-4));
        assert!(miss.iter().all(|&word| word == 0));
    }
    // spec: DEV-AUDIO-1
    #[test]
    fn resampled_unlock_preserves_next_turn_for_converter_consumed_frames() {
        let data = Arc::new(MutableRing(
            (0..8192).map(|_| AtomicI16::new(1000)).collect(),
        ));
        let mut voice = RingVoice::new(RingConfig {
            view: data.clone(),
            bytes: 8192 * 2,
            channels: 1,
            bits: 16,
            float: false,
            frequency: 48000,
            output_rate: 44100,
            notifications: vec![(4096, 1), (12288, 1)],
        })
        .unwrap();
        voice.written(0, 4512 * 2);
        voice.committed(0, 4512 * 2);
        voice.play(true);

        let mut miss = [0u64; 64];
        voice.render(&mut vec![0.0f32; 3072], 1, 44100, &mut miss);
        let play = voice.phase >> 32;
        let consumed = voice.converter_frame;
        assert!(consumed > play + 16);

        // Lock and immediately Unlock frames already consumed by the resampler.
        let start = (play + 1) as u32;
        let count = (consumed - (play + 1)) as u32;
        voice.written(start * 2, count * 2);
        for slot in &data.0[start as usize..(start + count) as usize] {
            slot.store(16384, Ordering::Relaxed);
        }
        voice.committed(start * 2, count * 2);

        // Both written and committed coverage must record turn 1 for consumed frames.
        let generation = voice.source.generation as u32;
        for frame in start..start + count {
            let cell = frame as usize / 64;
            let bit = frame % 64;
            assert!(voice.source.written[cell].covers(generation, 1, bit));
            assert!(voice.committed[cell].covers(generation, 1, bit));
        }
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn resampled_unlock_across_ring_wrap_preserves_turn_two_for_consumed_frames() {
        let data = Arc::new(MutableRing(
            (0..8192).map(|_| AtomicI16::new(1000)).collect(),
        ));
        let mut voice = RingVoice::new(RingConfig {
            view: data.clone(),
            bytes: 8192 * 2,
            channels: 1,
            bits: 16,
            float: false,
            frequency: 48000,
            output_rate: 44100,
            notifications: vec![(4096, 1), (12288, 1)],
        })
        .unwrap();
        voice.written(0, 8192 * 2);
        voice.committed(0, 8192 * 2);
        voice.play(true);

        let mut miss = [0u64; 64];
        // Advance until play is near the end of turn 0 while converter_frame has crossed 8192.
        while voice.converter_frame <= 8192 {
            voice.render(&mut [0.0f32; 8], 1, 44100, &mut miss);
        }
        let play = voice.phase >> 32;
        assert!(play < 8192);
        let wrapped_consumed = (voice.converter_frame - 8192) as u32;
        assert!(wrapped_consumed > 0);

        voice.written(0, (wrapped_consumed + 16) * 2);
        for slot in &data.0[..(wrapped_consumed + 16) as usize] {
            slot.store(16384, Ordering::Relaxed);
        }
        voice.committed(0, (wrapped_consumed + 16) * 2);

        let generation = voice.source.generation as u32;
        for frame in 0..wrapped_consumed {
            let cell = frame as usize / 64;
            let bit = frame % 64;
            assert!(voice.source.written[cell].covers(generation, 2, bit));
            assert!(voice.committed[cell].covers(generation, 2, bit));
        }
        for frame in wrapped_consumed..wrapped_consumed + 16 {
            let cell = frame as usize / 64;
            let bit = frame % 64;
            assert!(voice.source.written[cell].covers(generation, 1, bit));
            assert!(voice.committed[cell].covers(generation, 1, bit));
        }
    }
}
