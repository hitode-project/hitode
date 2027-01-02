//! Execution/audio ownership boundary. One SPSC producer belongs to the execution
//! thread; the callback exclusively owns Engine. Resource retirement goes back
//! through a second SPSC queue, so the callback never destroys heap buffers.
use crate::{
    clock::{Anchor, PlaybackClock},
    effects::{Chain, Effect},
    lane::{self, Sender, lane},
    mixer::{PcmBlock, PcmMetrics},
    owned::{OwnedItem, OwnedVoice},
    queue::{QueueHandle, QueueVoice},
    resample::Converter,
    ring::{Mark, RingConfig, RingItem, RingState, RingVoice},
};
use adv_sync::{
    WakeEvent,
    spsc::{Consumer, Producer, channel},
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering},
    },
};

const INITIAL_SOURCES: usize = 256;
/// Touches queued between two mixer passes; more make it look at every
/// source once.
const TOUCHES: usize = 1024;
/// Commands the queue to the mixer holds; the execution thread keeps the
/// rest in order until it has room, however many, so sending never fails.
/// They pile up only while a device's callbacks stall, which its output
/// ends within a second.
const COMMANDS: usize = 2048;
/// Events the mixer sends between two pumps of the execution thread.
const EVENTS: usize = 4096;
/// Objects the mixer hands back to be freed off the callback.
const RETIRED: usize = 4096;
/// Room in the retired queue a command needs before the mixer takes it: a
/// lane's items handed before it, each of which may replace a converter or
/// return a block, then the voice and the slot table an insertion replaces.
/// A queue flush returns at most the buffers its queue holds, fewer.
const COMMAND_RETIRES: usize = lane::ITEMS + 2;
const _: () = assert!(3 * crate::queue::QUEUE_BUFFERS <= COMMAND_RETIRES);
const _: () = assert!(COMMAND_RETIRES < RETIRED);
/// Blocks a timed stream may queue; its lane also carries its controls.
const STREAM_BLOCKS: u64 = 128;
const _: () = assert!((STREAM_BLOCKS as usize) < lane::ITEMS);
/// How long started sources wait for a device before the execution thread
/// plays them out by time (Fallback), so a guest waiting on them never hangs.
/// Opening a device takes about 60 ms.
const WAIT_FOR_DEVICE_US: u64 = 500_000;

/// Who advances the mixer timeline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Timeline {
    /// No real output: guest time renders synchronously.
    Virtual,
    /// An output may run but nothing plays and no device runs.
    Idle,
    /// Sources started with no device: they and the device position hold at
    /// the render frontier until one runs.
    Pending,
    /// A device callback renders.
    Live,
    /// The device stopped while sources played: as Pending.
    Lost,
    /// Waiting gave up: the execution thread renders by time and discards.
    Fallback,
}
/// Callback-owned observation only; refill timestamps are sampled by the producer.
#[derive(Default)]
pub(crate) struct Lead {
    last_us: Option<u64>,
    refills: u8,
    interval_us: f64,
    low: bool,
}
impl Lead {
    pub(crate) fn refill(&mut self, now: u64) {
        if let Some(last) = self.last_us {
            let interval = now.saturating_sub(last) as f64;
            self.interval_us = if self.refills == 1 {
                interval
            } else {
                self.interval_us * 0.75 + interval * 0.25
            };
        }
        self.last_us = Some(now);
        self.refills = self.refills.saturating_add(1);
    }
    fn observe(&mut self, lead_us: Option<f64>, counters: &Counters) {
        let ratio = lead_us
            .filter(|_| self.refills >= 4 && self.interval_us > 0.0)
            .map(|lead| lead / self.interval_us);
        let low = ratio.is_some_and(|ratio| ratio < 2.0);
        if let Some(ratio) = ratio {
            counters.min_lead_ratio_permille.fetch_min(
                ((ratio * 1000.0) as u64).min(u64::MAX - 1),
                Ordering::Relaxed,
            );
        }
        if low && !self.low {
            counters.low_lead_events.fetch_add(1, Ordering::Relaxed);
            counters.alarm_epoch.fetch_add(1, Ordering::Relaxed);
        }
        self.low = low;
    }
}
#[derive(Default)]
pub(crate) struct SourceState {
    pub queued_us: AtomicU64,
    pub queued_blocks: AtomicU64,
}

pub enum AudioEvent {
    Notification {
        source: u64,
        generation: u64,
        event: u32,
        /// Device time once the mixed block that crossed the position has played.
        due_us: u64,
        /// Device time the play position reached the notification's offset.
        crossed_us: u64,
        /// The buffer stopped at its end, rather than crossing an offset.
        stop: bool,
    },
    Released {
        source: u64,
    },
    /// A queue buffer, or a loop group's buffers in order, settled to end
    /// at a position: done once the queue's position reaches it.
    Done {
        source: u64,
        epoch: u64,
        tag: u64,
        /// Source frames of the epoch at the buffer's end.
        frames: u64,
    },
}
impl AudioEvent {
    /// Process namespacing uses the upper half of each source identity.
    pub fn owner(&self) -> u32 {
        let source = match self {
            Self::Notification { source, .. }
            | Self::Released { source }
            | Self::Done { source, .. } => *source,
        };
        (source >> 32) as u32
    }
}
pub(crate) enum Retired {
    XAudio(Box<crate::xaudio2::Graph>),
    Ring(Box<RingVoice>, Arc<RingState>, GainFollower),
    Owned(Box<OwnedVoice>, GainFollower),
    Queue(Box<QueueVoice>, GainFollower),
    Pcm(PcmBlock),
    Samples(crate::queue::Samples),
    Converter(Converter),
    Effects(Box<Chain>),
    Notices(Vec<(u32, u32)>),
    Slots(Vec<Option<Voice>>, Vec<u64>),
}
/// Larger source slots and their listing, allocated off the callback.
struct Growth {
    slots: Vec<Option<Voice>>,
    live: Vec<u64>,
}
enum Command {
    Insert(Voice, Option<Growth>),
    Play(u64, bool, u64, Option<u32>),
    Epoch(u64, u64),
    Stop(u64, Option<u64>),
    /// Stop a ring once it plays out what it was given, keeping what it
    /// played on the position map until it is heard.
    Drain(u64),
    Position(u64, u32, Option<u64>),
    Prepare(u64, Converter),
    Notices(u64, Vec<(u32, u32)>),
    Remove(u64),
    Suspend(bool),
    QueueFlush(u64, u64),
    /// A queue's loop break and the buffers it was handed before.
    BreakLoop(u64, u64),
    QueuePause(u64, Option<u64>),
    /// A ring's item that found its lane full, in order with its commands.
    RingItem(u64, RingItem),
    /// A timed stream's item that found its lane full.
    OwnedItem(u64, OwnedItem),
    /// Takes a command slot and changes nothing, as tests fill the queue.
    #[cfg(any(test, feature = "test-support"))]
    Nothing(u64),
}
impl Command {
    fn source(&self) -> Option<u64> {
        match self {
            Command::Insert(voice, _) => Some(voice.source()),
            Command::Play(id, ..)
            | Command::Epoch(id, ..)
            | Command::Stop(id, ..)
            | Command::Drain(id)
            | Command::Position(id, ..)
            | Command::Prepare(id, ..)
            | Command::Notices(id, ..)
            | Command::Remove(id)
            | Command::QueueFlush(id, _)
            | Command::BreakLoop(id, _)
            | Command::QueuePause(id, _)
            | Command::RingItem(id, _)
            | Command::OwnedItem(id, _) => Some(*id),
            #[cfg(any(test, feature = "test-support"))]
            Command::Nothing(id) => Some(*id),
            Command::Suspend(_) => None,
        }
    }
}
/// What a source shares with the mixer outside its queues. Its gain is set
/// by the execution thread without a command; the mixer takes it once it
/// took every command sent before it, so it keeps its place among them.
/// `touched` is set while the mixer was told to look at the source.
#[derive(Default)]
struct SourceShared {
    /// Both channels' gains as `f32` bits, the left one low.
    bits: AtomicU64,
    /// Commands sent before it.
    after: AtomicU64,
    writes: AtomicU64,
    touched: AtomicBool,
}
impl SourceShared {
    fn set(&self, gain: [f32; 2], sent: u64) {
        self.after.store(sent, Ordering::Relaxed);
        self.bits.store(
            u64::from(gain[0].to_bits()) | u64::from(gain[1].to_bits()) << 32,
            Ordering::Release,
        );
        self.writes.fetch_add(1, Ordering::Release);
    }
}
/// The mixer's end of a source's shared state: the gain writes it has taken.
pub(crate) struct GainFollower {
    shared: Arc<SourceShared>,
    seen: u64,
}
impl GainFollower {
    fn new() -> (Self, Arc<SourceShared>) {
        let shared = Arc::new(SourceShared::default());
        (
            Self {
                shared: shared.clone(),
                seen: 0,
            },
            shared,
        )
    }
    /// The gain written since the last call, once `taken` commands cover it.
    fn take(&mut self, taken: u64) -> Option<[f32; 2]> {
        let writes = self.shared.writes.load(Ordering::Acquire);
        if writes == self.seen {
            return None;
        }
        let bits = self.shared.bits.load(Ordering::Acquire);
        if self.shared.after.load(Ordering::Relaxed) > taken {
            return None;
        }
        self.seen = writes;
        Some([
            f32::from_bits(bits as u32),
            f32::from_bits((bits >> 32) as u32),
        ])
    }
    /// A gain written and not taken yet.
    fn pending(&self) -> bool {
        self.shared.writes.load(Ordering::Acquire) != self.seen
    }
    /// Clear the touch before taking what it announced, so a later hand-over
    /// touches the source again.
    fn untouch(&self) {
        self.shared.touched.swap(false, Ordering::AcqRel);
    }
}
/// A command, its source's slot, and the items its ring had handed over
/// when it was sent: the mixer applies those first, keeping their order.
struct Stamped {
    command: Command,
    slot: Option<usize>,
    items: u64,
}
pub(crate) enum Voice {
    XAudio {
        source: u64,
        graph: Box<crate::xaudio2::Graph>,
    },
    Ring {
        source: u64,
        voice: Box<RingVoice>,
        state: Arc<RingState>,
        generation: u64,
        publish_epoch: u64,
        gain: GainFollower,
    },
    Owned {
        source: u64,
        voice: Box<OwnedVoice>,
        gain: GainFollower,
    },
    Queue {
        source: u64,
        voice: Box<QueueVoice>,
        gain: GainFollower,
    },
}
/// What a mix block hands each source it visits.
pub(crate) struct Mix<'a> {
    pub output: &'a mut [f32],
    pub channels: u16,
    pub rate: u32,
    /// Engine time of the block's first frame, and of one frame.
    pub pts: f64,
    pub step: f64,
    /// Output frames a source missed, one bit each.
    pub missing: &'a mut [u64; 4],
    pub retired: &'a mut Producer<Retired>,
    events: &'a mut Producer<AudioEvent>,
    shared: &'a Shared,
    /// Rings playing audibly in the block.
    pub audible: u64,
}
impl Mix<'_> {
    /// Send `event` to the execution thread; whether there was room.
    pub fn send(&mut self, event: AudioEvent) -> bool {
        self.events.push(event).is_ok()
    }
    /// Wake the execution thread for the events sent.
    pub fn wake(&self) {
        if let Some(waker) = self.shared.waker.get() {
            waker.signal();
        }
    }
    /// Count source frames a source had nothing for.
    pub fn missed(&self, frames: u64) {
        self.shared
            .counters
            .missing_stream_frames
            .fetch_add(frames, Ordering::Relaxed);
    }
}
impl Voice {
    /// Mix one block.
    fn mix(&mut self, mix: &mut Mix) {
        match self {
            Self::XAudio { graph, .. } => graph.render(mix.output, mix.channels, mix.rate, mix.pts),
            Self::Ring {
                source,
                voice,
                state,
                generation,
                publish_epoch,
                ..
            } => voice.mix(*source, state, *generation, *publish_epoch, mix),
            Self::Queue { source, voice, .. } => voice.mix(*source, mix),
            Self::Owned { voice, .. } => voice.mix(mix),
        }
    }
    /// Apply the gain set since the last pass, once the commands sent before
    /// it ran.
    fn follow_gain(&mut self, taken: u64) {
        match self {
            Self::XAudio { .. } => {}
            Self::Ring { voice, gain, .. } => {
                if let Some(value) = gain.take(taken) {
                    voice.set_gain(value)
                }
            }
            Self::Owned { voice, gain, .. } => {
                if let Some(value) = gain.take(taken) {
                    voice.set_gain(value)
                }
            }
            Self::Queue { voice, gain, .. } => {
                if let Some(value) = gain.take(taken) {
                    voice.set_gain(value)
                }
            }
        }
    }
    fn source(&self) -> u64 {
        match self {
            Self::Ring { source, .. }
            | Self::Owned { source, .. }
            | Self::Queue { source, .. }
            | Self::XAudio { source, .. } => *source,
        }
    }
    fn active(&self) -> bool {
        match self {
            Self::XAudio { graph, .. } => graph.active(),
            Self::Ring { voice, .. } => voice.active(),
            Self::Owned { voice, .. } => voice.active(),
            Self::Queue { voice, .. } => voice.active(),
        }
    }
    fn untouch(&self) {
        match self {
            Self::XAudio { .. } => {}
            Self::Ring { gain, .. } | Self::Owned { gain, .. } | Self::Queue { gain, .. } => {
                gain.untouch()
            }
        }
    }
    /// Whether the mixer must keep visiting it each block: each kind says
    /// when it needs a pass, a gain waits to be taken, or it waits for a
    /// converter at the output rate.
    fn listed(&self, rate: u32) -> bool {
        self.output_rate().is_some_and(|output| output != rate)
            || match self {
                Self::XAudio { .. } => true,
                Self::Ring { voice, gain, .. } => voice.needs_pass() || gain.pending(),
                Self::Owned { voice, gain, .. } => voice.needs_pass() || gain.pending(),
                Self::Queue { voice, gain, .. } => voice.needs_pass() || gain.pending(),
            }
    }
    fn output_rate(&self) -> Option<u32> {
        match self {
            Self::XAudio { .. } => None,
            Self::Ring { voice, .. } => Some(voice.output_rate()),
            Self::Owned { voice, .. } => Some(voice.output_rate()),
            Self::Queue { voice, .. } => Some(voice.output_rate()),
        }
    }
    fn retire(self) -> Retired {
        match self {
            Self::XAudio { graph, .. } => Retired::XAudio(graph),
            Self::Ring {
                voice, state, gain, ..
            } => Retired::Ring(voice, state, gain),
            Self::Owned { voice, gain, .. } => Retired::Owned(voice, gain),
            Self::Queue { voice, gain, .. } => Retired::Queue(voice, gain),
        }
    }
}
#[derive(Default)]
struct Counters {
    queued_blocks: AtomicU64,
    queued_source_frames: AtomicU64,
    playback_starts: AtomicU64,
    flushes: AtomicU64,
    ends: AtomicU64,
    removals: AtomicU64,
    max_stream_queue_us: AtomicU64,
    missing_stream_frames: AtomicU64,
    missing_output_frames: AtomicU64,
    alarm_epoch: AtomicU64,
    low_lead_events: AtomicU64,
    min_lead_ratio_permille: AtomicU64,
    active_sources: AtomicU64,
    audible_sources: AtomicU64,
    /// Sources the last block visited.
    visited_sources: AtomicU64,
    output_samples: AtomicU64,
    nonzero_samples: AtomicU64,
}
pub(crate) struct Shared {
    engine: AtomicPtr<Engine>,
    pub(crate) clock: Arc<PlaybackClock>,
    rate: AtomicU32,
    prepare_pending: AtomicBool,
    prepare_source: AtomicU64,
    suspended: AtomicBool,
    desired_active: AtomicU64,
    pending_commands: AtomicU64,
    active_until_us: AtomicU64,
    timeline: std::sync::atomic::AtomicU8,
    /// Host time Pending or Lost began.
    waiting_since_us: AtomicU64,
    /// The output could not open a device since the last one ran.
    open_failed: AtomicBool,
    /// More sources were touched than the touch queue held: the mixer looks
    /// at every source once.
    touch_overflow: AtomicBool,
    /// Commands the execution thread has sent, for items handed off it.
    sent: AtomicU64,
    /// Synthesizers rendering off the execution thread.
    pub(crate) feeds: crate::synth::Feeds,
    waker: OnceLock<WakeEvent>,
    /// The real output's device policy, run on the execution thread when a
    /// guest sets up audio (`true`: open ahead of playback) or a source
    /// waits for a device.
    output: OnceLock<Box<dyn Fn(bool) + Send + Sync>>,
    counters: Counters,
    milestones: OnceLock<Arc<crate::Milestones>>,
}
impl Shared {
    pub(crate) fn timeline(&self) -> Timeline {
        match self.timeline.load(Ordering::Acquire) {
            0 => Timeline::Virtual,
            1 => Timeline::Idle,
            2 => Timeline::Pending,
            3 => Timeline::Live,
            4 => Timeline::Lost,
            _ => Timeline::Fallback,
        }
    }
    fn set_timeline(&self, timeline: Timeline) {
        if matches!(timeline, Timeline::Pending | Timeline::Lost) {
            self.waiting_since_us
                .store(self.clock.host_now_us(), Ordering::Relaxed);
        }
        self.timeline.store(timeline as u8, Ordering::Release);
    }
}
impl Drop for Shared {
    fn drop(&mut self) {
        let ptr = *self.engine.get_mut();
        if !ptr.is_null() {
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }
}
struct Control {
    commands: Producer<Stamped>,
    events: Consumer<AudioEvent>,
    retired: Consumer<Retired>,
    backlog: VecDeque<Stamped>,
    /// Every source in the mixer.
    sources: BTreeMap<u64, Entry>,
    /// Commands sent so far.
    sent: u64,
    /// The mixer's free slots.
    free: BTreeSet<usize>,
    /// Slots of sources handed something outside the command queue.
    touches: Producer<usize>,
    voice_capacity: usize,
    output_rate: u32,
    pending_events: VecDeque<AudioEvent>,
    retired_owners: BTreeSet<u32>,
    guest_us: u64,
    device_us: u64,
}
impl Control {
    fn enqueue(&mut self, command: Command, slot: Option<usize>, shared: &Shared) {
        let entry = command
            .source()
            .and_then(|source| self.sources.get(&source));
        let items = entry.map_or(0, |entry| match &entry.kind {
            Kind::Ring { items, .. } => items.handed(),
            Kind::Owned { input, .. } => input.handed(),
            _ => 0,
        });
        // An insertion goes to the slot its source was given.
        let slot = slot.or_else(|| entry.map(|entry| entry.slot));
        let stamped = Stamped {
            command,
            slot,
            items,
        };
        shared.pending_commands.fetch_add(1, Ordering::Release);
        if !self.backlog.is_empty() {
            self.backlog.push_back(stamped);
        } else if let Err(stamped) = self.commands.push(stamped) {
            self.backlog.push_back(stamped);
        }
        self.sent += 1;
        shared.sent.store(self.sent, Ordering::Release);
    }
    /// Tell the mixer to look at `source`, once until it does.
    fn touch(&mut self, source: u64, overflow: &AtomicBool) {
        if let Some(entry) = self.sources.get(&source)
            && let Some(shared) = entry.kind.gain()
            && !shared.touched.swap(true, Ordering::AcqRel)
            && self.touches.push(entry.slot).is_err()
        {
            overflow.store(true, Ordering::Release);
        }
    }
}
/// The execution thread's record of a source in the mixer: its slot, the
/// rate its converter takes, and its own ends of what it is handed.
struct Entry {
    slot: usize,
    frequency: u32,
    kind: Kind,
}
enum Kind {
    /// A ring, its frame size, and its queue of Locks, Unlocks and rate
    /// changes.
    Ring {
        align: u32,
        items: Sender<RingItem>,
        gain: Arc<SourceShared>,
    },
    Queue {
        gain: Arc<SourceShared>,
    },
    /// A timed stream and its queue of PCM, pauses, rate changes and end.
    Owned {
        state: Arc<SourceState>,
        input: Input,
        gain: Arc<SourceShared>,
        /// Maps its guest timestamps onto device time.
        anchor: Anchor,
    },
    XAudio,
}
/// A timed stream's end of its lane: on the execution thread, or with a
/// producer off it behind a gate.
enum Input {
    Here(Sender<OwnedItem>),
    Away(Arc<Gate>),
}
impl Input {
    fn handed(&self) -> u64 {
        match self {
            Input::Here(sender) => sender.handed(),
            Input::Away(gate) => gate.handed.load(Ordering::Acquire),
        }
    }
}
/// Closes a timed stream's lane to its producer before the stream's removal
/// is sent, so nothing is handed after it.
#[derive(Default)]
struct Gate {
    open: std::sync::Mutex<bool>,
    handed: AtomicU64,
}

impl Kind {
    fn gain(&self) -> Option<&Arc<SourceShared>> {
        match self {
            Kind::Ring { gain, .. } | Kind::Queue { gain } | Kind::Owned { gain, .. } => Some(gain),
            Kind::XAudio => None,
        }
    }
}
/// Clone only within the execution thread. The SPSC endpoint itself is never cloned.
#[derive(Clone)]
pub struct AudioControl {
    local: Rc<RefCell<Control>>,
    stream: crate::AudioStream,
}
impl AudioControl {
    pub fn new(device_allowed: bool) -> Self {
        Self::with_host_time(device_allowed, crate::clock::HostTime::monotonic())
    }
    /// A control whose playback clock reads `host`, such as the manual
    /// source a simulated device steps.
    pub fn with_host_time(device_allowed: bool, host: crate::clock::HostTime) -> Self {
        let (commands_tx, commands_rx) = channel(COMMANDS);
        let (events_tx, events_rx) = channel(EVENTS);
        let (retired_tx, retired_rx) = channel(RETIRED);
        let (touches_tx, touches_rx) = channel(TOUCHES);
        let clock = Arc::new(PlaybackClock::with_host_time(device_allowed, host));
        let timeline = if device_allowed {
            Timeline::Idle
        } else {
            Timeline::Virtual
        };
        let shared = Arc::new(Shared {
            milestones: OnceLock::new(),
            engine: AtomicPtr::new(std::ptr::null_mut()),
            clock,
            rate: AtomicU32::new(44100),
            prepare_pending: AtomicBool::new(false),
            prepare_source: AtomicU64::new(0),
            suspended: AtomicBool::new(false),
            desired_active: AtomicU64::new(0),
            pending_commands: AtomicU64::new(0),
            active_until_us: AtomicU64::new(0),
            timeline: std::sync::atomic::AtomicU8::new(timeline as u8),
            waiting_since_us: AtomicU64::new(0),
            open_failed: AtomicBool::new(false),
            touch_overflow: AtomicBool::new(false),
            sent: AtomicU64::new(0),
            feeds: crate::synth::Feeds::new(),
            waker: OnceLock::new(),
            output: OnceLock::new(),
            counters: Counters {
                min_lead_ratio_permille: AtomicU64::new(u64::MAX),
                ..Counters::default()
            },
        });
        let engine = Box::new(Engine {
            commands: commands_rx,
            events: events_tx,
            retired: retired_tx,
            voices: (0..INITIAL_SOURCES).map(|_| None).collect(),
            live: vec![0; INITIAL_SOURCES / 64],
            touches: touches_rx,
            suspended: false,
            cursor_us: 0.0,
            virtual_us: 0,
            rate: 44100,
            channels: 2,
            notification_retry: None,
            taken: 0,
            #[cfg(test)]
            observe_lead: true,
        });
        shared
            .engine
            .store(Box::into_raw(engine), Ordering::Release);
        let stream = crate::AudioStream { shared };
        Self {
            local: Rc::new(RefCell::new(Control {
                commands: commands_tx,
                events: events_rx,
                retired: retired_rx,
                backlog: VecDeque::new(),
                sources: BTreeMap::new(),
                sent: 0,
                free: (0..INITIAL_SOURCES).collect(),
                touches: touches_tx,
                voice_capacity: INITIAL_SOURCES,
                output_rate: 44100,
                pending_events: VecDeque::new(),
                retired_owners: BTreeSet::new(),
                guest_us: 0,
                device_us: 0,
            })),
            stream,
        }
    }
    pub fn set_milestones(&self, milestones: Arc<crate::Milestones>) {
        let _ = self.stream.shared.milestones.set(milestones);
    }
    pub fn stream(&self) -> crate::AudioStream {
        self.stream.clone()
    }
    fn send(&self, command: Command) {
        self.send_to(command, None);
    }
    /// Insert `voice` in its source's slot, or else the lowest free one,
    /// doubling the slots when none is free, and record it as `kind`
    /// converting from `frequency`.
    fn insert_voice(&self, voice: Voice, frequency: u32, kind: Kind) {
        let source = voice.source();
        let local = self.local.borrow_mut();
        let capacity = local.voice_capacity;
        let slot = local
            .sources
            .get(&source)
            .map(|entry| entry.slot)
            .or_else(|| local.free.first().copied())
            .unwrap_or(capacity);
        let grows = slot == capacity;
        let growth = grows.then(|| Growth {
            slots: (0..capacity * 2).map(|_| None).collect(),
            live: vec![0; capacity * 2 / 64],
        });
        drop(local);
        self.send_to(Command::Insert(voice, growth), Some(slot));
        let mut local = self.local.borrow_mut();
        local.free.remove(&slot);
        if grows {
            local.free.extend(capacity + 1..capacity * 2);
            local.voice_capacity *= 2;
        }
        local.sources.insert(
            source,
            Entry {
                slot,
                frequency,
                kind,
            },
        );
        drop(local);
        self.warm();
    }
    /// After a removal was sent: forget the source; a later insertion may
    /// take its slot.
    fn forget(local: &mut Control, source: u64) {
        if let Some(entry) = local.sources.remove(&source) {
            local.free.insert(entry.slot);
        }
    }
    /// Send `command`, to `slot` when it inserts a source.
    fn send_to(&self, command: Command, slot: Option<usize>) {
        // Source admission has already serviced the lane. Preserve its checked slot.
        if !matches!(command, Command::Insert(..)) {
            self.maintain();
        }
        self.local
            .borrow_mut()
            .enqueue(command, slot, &self.stream.shared);
        if let Some(mut reader) = self.stream.claim() {
            reader.engine.service(&reader.shared);
        }
        self.want_device();
    }
    /// Open the real output's device ahead of playback, as a guest sets up
    /// audio: it creates a buffer, voice or stream, or opens an output.
    pub fn warm(&self) {
        if let Some(output) = self.stream.shared.output.get() {
            output(true);
        }
    }
    /// Ask the real output for a device now, rather than at its next
    /// update, once a source waits for one.
    fn want_device(&self) {
        let shared = &self.stream.shared;
        if shared.timeline() == Timeline::Pending
            && let Some(output) = shared.output.get()
        {
            output(false);
        }
    }
    pub fn maintain(&self) {
        let mut local = self.local.borrow_mut();
        while let Some(retired) = local.retired.pop() {
            // Destruction happens here, on the producer/execution thread.
            match retired {
                Retired::Ring(mut v, s, g) => {
                    let freed = v.discard_items();
                    self.stream
                        .shared
                        .pending_commands
                        .fetch_sub(freed, Ordering::Release);
                    drop((v, s, g));
                }
                Retired::XAudio(v) => drop(v),
                Retired::Owned(mut v, g) => {
                    let freed = v.discard_input();
                    self.stream
                        .shared
                        .pending_commands
                        .fetch_sub(freed, Ordering::Release);
                    drop((v, g));
                }
                Retired::Queue(v, g) => drop((v, g)),
                Retired::Pcm(v) => drop(v),
                Retired::Samples(v) => drop(v),
                Retired::Converter(v) => drop(v),
                Retired::Effects(v) => drop(v),
                Retired::Notices(v) => drop(v),
                Retired::Slots(v, live) => drop((v, live)),
            }
        }
        while let Some(event) = local.events.pop() {
            if !local.retired_owners.contains(&event.owner()) {
                local.pending_events.push_back(event);
            }
        }
        let shared = &self.stream.shared;
        let rate = shared.rate.load(Ordering::Acquire);
        if rate != local.output_rate {
            for stamped in &mut local.backlog {
                match &mut stamped.command {
                    Command::Insert(Voice::Ring { voice, .. }, _) => {
                        let _ = voice.prepare(rate, false);
                    }
                    Command::Insert(Voice::Owned { voice, .. }, _) => {
                        let _ = voice.prepare(rate, false);
                    }
                    Command::Insert(Voice::Queue { voice, .. }, _) => {
                        let _ = voice.prepare(rate, false);
                    }
                    _ => {}
                }
            }
            local.output_rate = rate;
        }
        while let Some(stamped) = local.backlog.pop_front() {
            if let Err(stamped) = local.commands.push(stamped) {
                local.backlog.push_front(stamped);
                break;
            }
        }
        if shared.prepare_pending.load(Ordering::Acquire)
            && shared.prepare_pending.swap(false, Ordering::AcqRel)
        {
            let source = shared.prepare_source.load(Ordering::Relaxed);
            let frequency = local.sources.get(&source).map(|entry| entry.frequency);
            if let Some(frequency) = frequency
                && let Ok(converter) = Converter::new(frequency, rate)
            {
                local.enqueue(Command::Prepare(source, converter), None, shared);
            }
        }
    }
    pub fn take_events(&self) -> Vec<AudioEvent> {
        self.maintain();
        self.local.borrow_mut().pending_events.drain(..).collect()
    }
    /// Drain only one process's notices and release acknowledgements. Other
    /// processes keep their events even when this frontend pumps first.
    /// The process's buffer notifications and releases. Queue completions
    /// stay for [`Self::take_queue_events`].
    pub fn take_events_for_owner(&self, owner: u32) -> Vec<AudioEvent> {
        self.take_events_where(|event| {
            event.owner() == owner && !matches!(event, AudioEvent::Done { .. })
        })
    }
    /// The process's queue completions, in the order the mixer sent them.
    pub fn take_queue_events(&self, owner: u32) -> Vec<AudioEvent> {
        self.take_events_where(|event| {
            event.owner() == owner && matches!(event, AudioEvent::Done { .. })
        })
    }
    fn take_events_where(&self, take: impl Fn(&AudioEvent) -> bool) -> Vec<AudioEvent> {
        self.maintain();
        let mut local = self.local.borrow_mut();
        let mut events = Vec::new();
        for _ in 0..local.pending_events.len() {
            let event = local.pending_events.pop_front().unwrap();
            if take(&event) {
                events.push(event);
            } else {
                local.pending_events.push_back(event);
            }
        }
        events
    }
    /// Retire every source owned by an exiting process, including movie PCM.
    /// Its events stop at once; its sources go as the mixer takes the
    /// removals, and their storage is freed back on the execution thread.
    pub fn remove_owner(&self, owner: u32) {
        self.maintain();
        let sources: Vec<u64> = {
            let mut local = self.local.borrow_mut();
            local.retired_owners.insert(owner);
            local.pending_events.retain(|event| event.owner() != owner);
            // Buffers first, then timed streams, each by source.
            let mut sources: Vec<(bool, u64)> = local
                .sources
                .iter()
                .filter(|(source, _)| (*source >> 32) as u32 == owner)
                .map(|(&source, entry)| (matches!(entry.kind, Kind::Owned { .. }), source))
                .collect();
            sources.sort_unstable();
            sources.into_iter().map(|(_, source)| source).collect()
        };
        for source in sources {
            self.remove_pcm(source);
        }
        self.maintain();
    }
    pub fn playback_clock(&self) -> Arc<PlaybackClock> {
        self.stream.shared.clock.clone()
    }
    pub fn device_connected(&self) -> bool {
        self.stream.shared.timeline() == Timeline::Live
    }
    pub fn sync_clock(&self, guest_us: u64) {
        self.maintain();
        if let Some(mut reader) = self.stream.claim() {
            let shared = &reader.shared;
            match shared.timeline() {
                Timeline::Virtual => reader.engine.advance_virtual(guest_us, shared),
                Timeline::Idle if !shared.clock.uses_device_time() => {
                    // A queue can turn active without a command: let it
                    // start waiting for a device before time moves on.
                    reader.engine.service(shared);
                    if shared.timeline() == Timeline::Idle {
                        reader.engine.advance_virtual(guest_us, shared);
                    }
                }
                Timeline::Pending | Timeline::Lost
                    if !shared.suspended.load(Ordering::Acquire)
                        && (shared.open_failed.load(Ordering::Acquire)
                            || shared.clock.host_now_us()
                                >= shared.waiting_since_us.load(Ordering::Relaxed)
                                    + WAIT_FOR_DEVICE_US) =>
                {
                    shared.clock.release_hold();
                    shared.set_timeline(Timeline::Fallback);
                }
                _ => {}
            }
            if shared.timeline() == Timeline::Fallback {
                let now = shared.clock.now_us(guest_us);
                reader.engine.advance_virtual(now, shared);
                if !reader.engine.any_active() {
                    shared.set_timeline(Timeline::Idle);
                }
            }
            reader.engine.service(shared);
        }
        self.want_device();
        let mut local = self.local.borrow_mut();
        local.guest_us = guest_us;
        local.device_us = self.stream.shared.clock.now_us(guest_us);
    }
    /// Device playback timestamp sampled by the latest `sync_clock`.
    pub fn device_time_us(&self) -> u64 {
        self.local.borrow().device_us
    }
    pub fn active(&self) -> bool {
        self.stream.active()
    }
    pub fn suspend(&self, suspended: bool) {
        let shared = &self.stream.shared;
        shared.clock.suspend_device(suspended);
        shared.suspended.store(suspended, Ordering::Release);
        let timeline = shared.timeline();
        if !suspended && matches!(timeline, Timeline::Pending | Timeline::Lost) {
            // A session pause does not count as waiting for a device.
            shared.set_timeline(timeline);
        }
        self.send(Command::Suspend(suspended));
    }
    pub fn add_ring(&self, source: u64, config: RingConfig) -> Result<Arc<RingState>, String> {
        self.maintain();
        self.add_ring_with_gain(source, config, [1.0; 2])
    }
    pub fn add_ring_with_gain(
        &self,
        source: u64,
        config: RingConfig,
        gain: [f32; 2],
    ) -> Result<Arc<RingState>, String> {
        self.insert_ring(source, config, true, gain)
    }
    /// Add a shared PCM ring whose caller owns packet holding (such as WASAPI
    /// `IAudioRenderClient`), without pre-staging DirectSound write-cursor lead.
    pub fn add_unbuffered_ring(
        &self,
        source: u64,
        config: RingConfig,
    ) -> Result<Arc<RingState>, String> {
        self.maintain();
        self.insert_ring(source, config, false, [1.0; 2])
    }
    fn insert_ring(
        &self,
        source: u64,
        mut config: RingConfig,
        stage_lead: bool,
        gain: [f32; 2],
    ) -> Result<Arc<RingState>, String> {
        let local = self.local.borrow();
        if local.retired_owners.contains(&((source >> 32) as u32)) {
            return Err("audio process owner has exited".into());
        }
        drop(local);
        config.output_rate = self.stream.shared.rate.load(Ordering::Acquire);
        let frequency = config.frequency;
        let align = u32::from(config.channels) * u32::from(config.bits) / 8;
        let mut voice = RingVoice::with_staging(config, stage_lead)?;
        if gain != [1.0; 2] {
            voice.set_gain(gain);
        }
        let (items, lane) = lane(lane::ITEMS);
        voice.attach_items(lane);
        let state = Arc::new(RingState::default());
        let (follower, gain) = GainFollower::new();
        let ring = Voice::Ring {
            source,
            voice,
            state: state.clone(),
            generation: 0,
            publish_epoch: 1,
            gain: follower,
        };
        let kind = Kind::Ring { align, items, gain };
        self.insert_voice(ring, frequency, kind);
        Ok(state)
    }
    pub fn play_ring(&self, source: u64, looping: bool, generation: u64) {
        self.play_ring_at(source, looping, generation, None)
    }
    /// The start, position and notification epoch in one command.
    pub fn play_ring_at(&self, source: u64, looping: bool, generation: u64, position: Option<u32>) {
        self.send(Command::Play(source, looping, generation, position))
    }
    pub fn change_generation(&self, source: u64, generation: u64) {
        self.send(Command::Epoch(source, generation))
    }
    pub fn stop_ring(&self, source: u64) {
        self.send(Command::Stop(source, None))
    }
    /// Stop a ring once its written frames have played, as a drained WASAPI
    /// stream whose last frames the resampler may still hold: the position
    /// reaches them as they are heard.
    pub fn drain_ring(&self, source: u64) {
        self.send(Command::Drain(source))
    }
    /// The stop and notification epoch in one command.
    pub fn stop_ring_generation(&self, source: u64, generation: u64) {
        self.send(Command::Stop(source, Some(generation)))
    }
    pub fn set_position(&self, source: u64, position: u32) {
        self.position(source, position, None)
    }
    /// The seek and notification epoch in one command.
    pub fn seek_ring(&self, source: u64, position: u32, generation: u64) {
        self.position(source, position, Some(generation))
    }
    fn position(&self, source: u64, position: u32, generation: Option<u64>) {
        self.send(Command::Position(source, position, generation))
    }
    pub fn written(&self, source: u64, offset: u32, len: u32) {
        let align = match self.local.borrow().sources.get(&source) {
            Some(Entry {
                kind: Kind::Ring { align, .. },
                ..
            }) => Some(*align),
            _ => None,
        };
        if let Some(align) = align {
            self.stream
                .shared
                .counters
                .queued_blocks
                .fetch_add(1, Ordering::Relaxed);
            self.stream
                .shared
                .counters
                .queued_source_frames
                .fetch_add(u64::from(len / align), Ordering::Relaxed);
        }
        let now_us = self
            .stream
            .shared
            .clock
            .now_us(self.local.borrow().guest_us);
        self.mark(
            source,
            Mark {
                committed: false,
                lock: (offset, len),
                offset,
                len,
                now_us,
            },
        )
    }
    pub fn committed(&self, source: u64, offset: u32, len: u32) {
        self.commit_piece(source, offset, len, (offset, len))
    }
    pub fn commit_piece(&self, source: u64, offset: u32, len: u32, lock: (u32, u32)) {
        self.mark(
            source,
            Mark {
                committed: true,
                lock,
                offset,
                len,
                now_us: 0,
            },
        )
    }
    /// Hand a Lock or an Unlock to ring `source` behind its earlier items.
    fn mark(&self, source: u64, mark: Mark) {
        self.hand_ring(source, RingItem::Mark(mark));
    }
    /// Hand `item` to ring `source` behind its earlier ones and the commands
    /// sent before it; there is nothing to hand once it is gone. Items count
    /// as pending commands until the mixer takes them. A full lane sends the
    /// item as a command: lane items after it wait for the commands sent
    /// before them, so the order holds.
    fn hand_ring(&self, source: u64, item: RingItem) {
        self.maintain();
        let shared = &self.stream.shared;
        let mut local = self.local.borrow_mut();
        let after = local.sent;
        let Some(Entry {
            kind: Kind::Ring { items, .. },
            ..
        }) = local.sources.get_mut(&source)
        else {
            return;
        };
        shared.pending_commands.fetch_add(1, Ordering::Release);
        if let Err(item) = items.push(after, item) {
            shared.pending_commands.fetch_sub(1, Ordering::Release);
            local.enqueue(Command::RingItem(source, item), None, shared);
        }
        local.touch(source, &shared.touch_overflow);
        drop(local);
        if let Some(mut reader) = self.stream.claim() {
            reader.engine.service(&reader.shared);
        }
        self.want_device();
    }
    pub fn set_notifications(&self, source: u64, entries: Vec<(u32, u32)>) {
        self.send(Command::Notices(source, entries))
    }
    /// A ring takes the rate change in order with its Locks and commands,
    /// a timed stream behind its PCM. The position runs on through it in the
    /// same playback generation. A refused change leaves the rate.
    pub fn set_frequency(&self, source: u64, frequency: u32) -> Result<(), String> {
        let converter = Converter::new(frequency, self.stream.shared.rate.load(Ordering::Acquire))?;
        if self.owned(source) {
            if self
                .hand_over(source, OwnedItem::Retune(frequency, converter))
                .is_some()
            {
                return Err("a timed stream fed off the execution thread keeps its rate".into());
            }
        } else {
            self.hand_ring(source, RingItem::Retune(frequency, converter));
        }
        if let Some(entry) = self.local.borrow_mut().sources.get_mut(&source) {
            entry.frequency = frequency;
        }
        Ok(())
    }
    /// Run a ring's source frames through `effects`, in place of the ones
    /// before. They start silent at each start and seek.
    pub fn set_effects(&self, source: u64, effects: Option<Box<Chain>>) {
        self.hand_ring(source, RingItem::Effects(effects));
    }
    /// Change the parameters of a ring's effect at `index`, of the same kind.
    pub fn set_effect(&self, source: u64, index: usize, effect: Effect) {
        self.hand_ring(source, RingItem::Effect(index, effect));
    }
    pub fn set_gain(&self, source: u64, gain: f32) {
        self.set_stereo_gain(source, [gain; 2])
    }
    /// Takes effect after the commands sent before it; there is nothing to
    /// set once the source is gone.
    pub fn set_stereo_gain(&self, source: u64, gain: [f32; 2]) {
        let mut local = self.local.borrow_mut();
        let sent = local.sent;
        if let Some(shared) = local
            .sources
            .get(&source)
            .and_then(|entry| entry.kind.gain())
        {
            shared.set(gain, sent);
            local.touch(source, &self.stream.shared.touch_overflow);
        }
    }
    /// Add a queue source playing `channels` interleaved channels at
    /// `frequency`, for PCM handed over whole such as waveOut headers.
    pub fn add_queue(
        &self,
        source: u64,
        frequency: u32,
        channels: u16,
        gain: [f32; 2],
    ) -> Result<QueueHandle, String> {
        self.maintain();
        if self
            .local
            .borrow()
            .retired_owners
            .contains(&((source >> 32) as u32))
        {
            return Err("audio process owner has exited".into());
        }
        let rate = self.stream.shared.rate.load(Ordering::Acquire);
        let (voice, handle) = QueueVoice::new(frequency, channels, rate, gain)?;
        let (follower, gain) = GainFollower::new();
        let queue = Voice::Queue {
            source,
            voice,
            gain: follower,
        };
        self.insert_voice(queue, frequency, Kind::Queue { gain });
        Ok(handle)
    }
    /// Discard everything `queue` holds; its position restarts at zero.
    pub fn flush_queue(&self, source: u64, queue: &mut QueueHandle) {
        let epoch = queue.next_epoch();
        self.send(Command::QueueFlush(source, epoch))
    }
    /// End the loop group `queue` is playing after the pass being played.
    pub fn break_loop(&self, source: u64, queue: &QueueHandle) {
        self.send(Command::BreakLoop(source, queue.pushed()))
    }
    /// Send `source` a command that changes nothing, taking a command slot
    /// behind what the source was handed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn send_nothing(&self, source: u64) {
        self.send(Command::Nothing(source))
    }
    /// Pause a queue once its position reaches `at` frames, as reported to
    /// the guest, or resume it with `None`.
    pub fn pause_queue(&self, source: u64, at: Option<u64>) {
        self.send(Command::QueuePause(source, at))
    }
    /// Pause or resume the timed stream `source`; there is nothing to pause
    /// once it is gone, nor on a stream fed off the execution thread.
    pub fn pause_pcm(&self, source: u64, paused: bool, _guest_us: u64) {
        let _ = self.hand_over(source, OwnedItem::Pause(paused));
    }
    /// All queued PCM has been consumed by the mixer.
    pub fn pcm_drained(&self, source: u64) -> bool {
        match self.local.borrow().sources.get(&source) {
            Some(Entry {
                kind: Kind::Owned { state, .. },
                ..
            }) => state.queued_blocks.load(Ordering::Acquire) == 0,
            _ => true,
        }
    }
    /// Whether `source` is a timed stream.
    fn owned(&self, source: u64) -> bool {
        matches!(
            self.local.borrow().sources.get(&source),
            Some(Entry {
                kind: Kind::Owned { .. },
                ..
            })
        )
    }
    /// End the timed stream `source` after its PCM; there is nothing to end
    /// once it is gone, nor on a stream fed off the execution thread.
    pub fn end_pcm(&self, source: u64) {
        let _ = self.hand_over(source, OwnedItem::End);
    }
    /// Hand `item` to the timed stream `source` behind what it already has,
    /// as [`Self::hand_ring`] does; `item` comes back when the execution
    /// thread does not feed such a stream.
    fn hand_over(&self, source: u64, item: OwnedItem) -> Option<OwnedItem> {
        self.maintain();
        let shared = &self.stream.shared;
        let mut local = self.local.borrow_mut();
        let after = local.sent;
        let Some(Entry {
            kind:
                Kind::Owned {
                    input: Input::Here(input),
                    ..
                },
            ..
        }) = local.sources.get_mut(&source)
        else {
            return Some(item);
        };
        shared.pending_commands.fetch_add(1, Ordering::Release);
        if let Err(item) = input.push(after, item) {
            shared.pending_commands.fetch_sub(1, Ordering::Release);
            local.enqueue(Command::OwnedItem(source, item), None, shared);
        }
        local.touch(source, &shared.touch_overflow);
        drop(local);
        if let Some(mut reader) = self.stream.claim() {
            reader.engine.service(&reader.shared);
        }
        self.want_device();
        None
    }
    /// Close a timed stream's lane to a producer off the execution thread.
    fn close_input(&self, source: u64) {
        if let Some(Entry {
            kind:
                Kind::Owned {
                    input: Input::Away(gate),
                    ..
                },
            ..
        }) = self.local.borrow().sources.get(&source)
        {
            *gate.open.lock().unwrap() = false;
        }
    }
    pub fn flush_pcm(&self, source: u64) {
        self.remove_pcm(source);
        self.stream
            .shared
            .counters
            .flushes
            .fetch_add(1, Ordering::Relaxed);
    }
    pub fn remove_pcm(&self, source: u64) {
        self.close_input(source);
        self.send(Command::Remove(source));
        Self::forget(&mut self.local.borrow_mut(), source);
    }
    pub fn output_rate(&self) -> u32 {
        self.stream.shared.rate.load(Ordering::Acquire).max(1)
    }
    pub fn add_xaudio(&self, source: u64, graph: Box<crate::xaudio2::Graph>) {
        self.maintain();
        self.insert_voice(Voice::XAudio { source, graph }, 0, Kind::XAudio);
    }
    pub fn push_pcm(&self, block: PcmBlock) -> Result<(), PcmBlock> {
        self.push_pcm_inner(block, false)
    }
    /// Push PCM whose `guest_pts_us` is already anchored to `device_time_us()`,
    /// keeping continuous host synthesizers immune to guest clock clamps/skips.
    pub fn push_device_pcm(&self, block: PcmBlock) -> Result<(), PcmBlock> {
        self.push_pcm_inner(block, true)
    }
    fn push_pcm_inner(&self, mut block: PcmBlock, device_pts: bool) -> Result<(), PcmBlock> {
        if self
            .local
            .borrow()
            .retired_owners
            .contains(&((block.stream_id >> 32) as u32))
        {
            return Err(block);
        }
        if block.sample_rate == 0
            || block.channels == 0
            || block.channels > 8
            || block.samples.is_empty()
            || !block
                .samples
                .len()
                .is_multiple_of(usize::from(block.channels))
        {
            return Err(block);
        }
        let duration = OwnedVoice::duration(&block);
        let frames = block.samples.len() as u64 / u64::from(block.channels);
        if duration > 2_000_000 {
            return Err(block);
        }
        let (guest_now, device_now) = {
            let local = self.local.borrow();
            (local.guest_us, local.device_us)
        };
        let refill_us = self.stream.shared.clock.now_us(guest_now);
        // Both sides of the clock translation were sampled by sync_clock.
        // Sampling only device time here would add producer work to each PTS.
        let translate = !device_pts && self.stream.shared.clock.device_allowed();
        let source = block.stream_id;
        let existing = match self.local.borrow_mut().sources.get_mut(&source) {
            Some(Entry {
                frequency,
                kind: Kind::Owned { state, anchor, .. },
                ..
            }) => {
                if translate {
                    block.guest_pts_us =
                        anchor.device_time(block.guest_pts_us, guest_now, device_now);
                }
                Some((*frequency, state.clone()))
            }
            _ => None,
        };
        let queue_us;
        if let Some((frequency, state)) = existing {
            if frequency != block.sample_rate
                || state.queued_blocks.load(Ordering::Acquire) >= STREAM_BLOCKS
                || state.queued_us.load(Ordering::Relaxed) + duration > 2_000_000
            {
                return Err(block);
            }
            queue_us = state.queued_us.fetch_add(duration, Ordering::Relaxed) + duration;
            state.queued_blocks.fetch_add(1, Ordering::Release);
            if let Some(item) = self.hand_over(source, OwnedItem::Pcm(block, refill_us)) {
                let OwnedItem::Pcm(block, _) = item else {
                    unreachable!("PCM item")
                };
                state.queued_us.fetch_sub(duration, Ordering::Relaxed);
                state.queued_blocks.fetch_sub(1, Ordering::Release);
                return Err(block);
            }
        } else {
            let mut anchor = Anchor::default();
            if translate {
                block.guest_pts_us = anchor.device_time(block.guest_pts_us, guest_now, device_now);
            }
            let frequency = block.sample_rate;
            queue_us = duration;
            let state = Arc::new(SourceState::default());
            state.queued_us.store(duration, Ordering::Relaxed);
            state.queued_blocks.store(1, Ordering::Relaxed);
            let (mut voice, input) = match OwnedVoice::new(
                state.clone(),
                self.stream.shared.rate.load(Ordering::Acquire),
                block,
            ) {
                Ok(voice) => voice,
                Err((_, block)) => return Err(block),
            };
            voice.lead.refill(refill_us);
            self.maintain();
            let (follower, gain) = GainFollower::new();
            let owned = Voice::Owned {
                source,
                voice,
                gain: follower,
            };
            let kind = Kind::Owned {
                state,
                input: Input::Here(input),
                gain,
                anchor,
            };
            self.insert_voice(owned, frequency, kind);
            self.stream
                .shared
                .counters
                .playback_starts
                .fetch_add(1, Ordering::Relaxed);
        }
        self.stream
            .shared
            .counters
            .queued_blocks
            .fetch_add(1, Ordering::Relaxed);
        self.stream
            .shared
            .counters
            .queued_source_frames
            .fetch_add(frames, Ordering::Relaxed);
        self.stream
            .shared
            .counters
            .max_stream_queue_us
            .fetch_max(queue_us, Ordering::Relaxed);
        Ok(())
    }
    /// Hand a timed stream's lane to a producer off the execution thread,
    /// woken when the stream's lead falls below `low_us`.
    pub(crate) fn detach_stream(&self, source: u64, low_us: f64) -> Option<StreamSink> {
        self.maintain();
        let shared = &self.stream.shared;
        let mut local = self.local.borrow_mut();
        let after = local.sent;
        let Some(Entry {
            frequency,
            kind: Kind::Owned {
                state, input, gain, ..
            },
            ..
        }) = local.sources.get_mut(&source)
        else {
            return None;
        };
        let feeder = Arc::new(crate::feed::Feeder::new(
            low_us,
            crate::feed::Wake::Thread(shared.feeds.wake()),
        ));
        let Input::Here(sender) = input else {
            return None;
        };
        shared.pending_commands.fetch_add(1, Ordering::Release);
        if sender.push(after, OwnedItem::Feed(feeder.clone())).is_err() {
            shared.pending_commands.fetch_sub(1, Ordering::Release);
            return None;
        }
        let gate = Arc::new(Gate {
            open: std::sync::Mutex::new(true),
            handed: AtomicU64::new(sender.handed()),
        });
        let Input::Here(sender) = std::mem::replace(input, Input::Away(gate.clone())) else {
            unreachable!("detached above")
        };
        Some(StreamSink {
            input: sender,
            gate,
            frequency: *frequency,
            state: state.clone(),
            gain: gain.clone(),
            shared: shared.clone(),
            feeder,
        })
    }
}

/// A timed stream's lane in the hands of a producer off the execution
/// thread, such as a synthesizer rendering on the mixer's low water.
pub struct StreamSink {
    input: Sender<OwnedItem>,
    gate: Arc<Gate>,
    frequency: u32,
    state: Arc<SourceState>,
    gain: Arc<SourceShared>,
    shared: Arc<Shared>,
    #[cfg_attr(not(feature = "device"), allow(dead_code))]
    pub(crate) feeder: Arc<crate::feed::Feeder>,
}
impl StreamSink {
    /// Hand a block whose timestamp is device time, at device time
    /// `handed_us`; a full or closed lane returns it.
    pub fn push(&mut self, block: PcmBlock, handed_us: u64) -> Result<(), PcmBlock> {
        let duration = OwnedVoice::duration(&block);
        let frames = block.samples.len() as u64 / u64::from(block.channels.max(1));
        let open = self.gate.open.lock().unwrap();
        let state = &self.state;
        if !*open
            || block.sample_rate != self.frequency
            || block.samples.is_empty()
            || state.queued_blocks.load(Ordering::Acquire) >= STREAM_BLOCKS
            || state.queued_us.load(Ordering::Relaxed) + duration > 2_000_000
        {
            return Err(block);
        }
        let queue_us = state.queued_us.fetch_add(duration, Ordering::Relaxed) + duration;
        state.queued_blocks.fetch_add(1, Ordering::Release);
        let shared = &self.shared;
        shared.pending_commands.fetch_add(1, Ordering::Release);
        let after = shared.sent.load(Ordering::Acquire);
        if let Err(item) = self.input.push(after, OwnedItem::Pcm(block, handed_us)) {
            shared.pending_commands.fetch_sub(1, Ordering::Release);
            state.queued_us.fetch_sub(duration, Ordering::Relaxed);
            state.queued_blocks.fetch_sub(1, Ordering::Release);
            let OwnedItem::Pcm(block, _) = item else {
                unreachable!("PCM item")
            };
            return Err(block);
        }
        self.gate
            .handed
            .store(self.input.handed(), Ordering::Release);
        drop(open);
        let counters = &shared.counters;
        counters.queued_blocks.fetch_add(1, Ordering::Relaxed);
        counters
            .queued_source_frames
            .fetch_add(frames, Ordering::Relaxed);
        counters
            .max_stream_queue_us
            .fetch_max(queue_us, Ordering::Relaxed);
        Ok(())
    }
    /// Set the stream's gain behind the commands sent so far.
    pub fn set_gain(&self, gain: [f32; 2]) {
        self.gain
            .set(gain, self.shared.sent.load(Ordering::Acquire));
    }
    /// Wake the execution thread.
    #[cfg_attr(not(feature = "device"), allow(dead_code))]
    pub(crate) fn wake(&self) {
        if let Some(waker) = self.shared.waker.get() {
            waker.signal();
        }
    }
    /// Device time while a device renders, which the mixer's low water
    /// follows; otherwise the execution thread renders by its own time.
    pub fn device_now(&self) -> Option<u64> {
        (self.shared.timeline() == Timeline::Live && self.shared.clock.uses_device_time())
            .then(|| self.shared.clock.now_us(0))
    }
}

/// The slots `live` lists, in slot order.
fn listed(live: &[u64]) -> impl Iterator<Item = usize> + '_ {
    live.iter().enumerate().flat_map(|(index, &word)| {
        let mut word = word;
        std::iter::from_fn(move || {
            (word != 0).then(|| {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                index * 64 + bit
            })
        })
    })
}
pub(crate) struct Engine {
    commands: Consumer<Stamped>,
    events: Producer<AudioEvent>,
    retired: Producer<Retired>,
    voices: Vec<Option<Voice>>,
    /// The slots each block visits, one bit each, in slot order.
    live: Vec<u64>,
    touches: Consumer<usize>,
    suspended: bool,
    cursor_us: f64,
    virtual_us: u64,
    rate: u32,
    channels: u16,
    notification_retry: Option<AudioEvent>,
    /// Commands taken so far.
    taken: u64,
    #[cfg(test)]
    observe_lead: bool,
}
impl Engine {
    fn service(&mut self, shared: &Shared) {
        if let Some(event) = self.notification_retry.take() {
            if let Err(event) = self.events.push(event) {
                self.notification_retry = Some(event);
                return;
            }
            if let Some(waker) = shared.waker.get() {
                waker.signal();
            }
        }
        let mut processed = 0;
        while self.retired.available() >= COMMAND_RETIRES && self.notification_retry.is_none() {
            let Some(Stamped {
                mut command,
                slot: at,
                items,
            }) = self.commands.pop()
            else {
                break;
            };
            processed += 1;
            self.taken += 1;
            if let Command::Insert(_, growth) = &mut command
                && let Some(Growth {
                    mut slots,
                    mut live,
                }) = growth.take()
            {
                for (new, old) in slots.iter_mut().zip(&mut self.voices) {
                    *new = old.take();
                }
                live[..self.live.len()].copy_from_slice(&self.live);
                let old = std::mem::replace(&mut self.voices, slots);
                let old_live = std::mem::replace(&mut self.live, live);
                self.retire(Retired::Slots(old, old_live));
            }
            match at.and_then(|i| self.voices[i].as_mut()) {
                Some(Voice::Ring { voice, .. }) => {
                    processed += voice.take_items(items, self.taken, &mut self.retired);
                }
                Some(Voice::Owned { voice, .. }) => {
                    processed += voice.take(
                        self.cursor_us,
                        &mut self.retired,
                        &shared.counters.ends,
                        items,
                        self.taken,
                    );
                }
                _ => {}
            }
            if let Some(i) = at {
                self.list(i);
            }
            match command {
                Command::Insert(voice, _) => {
                    if let Some(old) = self.voices[at.unwrap()].replace(voice) {
                        self.retire(old.retire());
                    }
                }
                Command::Remove(source) => {
                    if let Some(i) = at {
                        let old = self.voices[i].take().unwrap().retire();
                        self.retire(old);
                        self.live[i / 64] &= !(1 << (i % 64));
                        shared.counters.removals.fetch_add(1, Ordering::Relaxed);
                    }
                    let event = AudioEvent::Released { source };
                    if let Err(event) = self.events.push(event) {
                        self.notification_retry = Some(event);
                    }
                    if let Some(waker) = shared.waker.get() {
                        waker.signal();
                    }
                }
                Command::Suspend(suspended) => self.suspended = suspended,
                Command::Prepare(_, converter) => {
                    // A rate change can overlap an already published command.
                    // Repair that converter without changing the source's frequency or epoch.
                    let old = match at.and_then(|i| self.voices[i].as_mut()) {
                        Some(Voice::Ring { voice, .. })
                            if voice.output_rate() != self.rate
                                && converter.matches(voice.frequency(), self.rate) =>
                        {
                            voice.retune(voice.frequency(), converter)
                        }
                        Some(Voice::Owned { voice, .. })
                            if voice.output_rate() != self.rate
                                && converter.matches(voice.frequency(), self.rate) =>
                        {
                            voice.retune(voice.frequency(), converter)
                        }
                        Some(Voice::Queue { voice, .. })
                            if voice.output_rate() != self.rate
                                && converter.matches(voice.frequency(), self.rate) =>
                        {
                            voice.retune(voice.frequency(), converter)
                        }
                        _ => converter,
                    };
                    self.retire(Retired::Converter(old));
                }
                command => {
                    if let Some(voice) = at.and_then(|i| self.voices[i].as_mut()) {
                        match (voice, command) {
                            (
                                Voice::Ring {
                                    voice,
                                    generation,
                                    publish_epoch,
                                    ..
                                },
                                Command::Play(_, looping, epoch, position),
                            ) => {
                                let reset =
                                    position.is_some() || *generation != epoch || !voice.playing;
                                if let Some(position) = position {
                                    voice.stop();
                                    voice.set_position(position);
                                }
                                *generation = epoch;
                                if reset {
                                    *publish_epoch = publish_epoch.wrapping_add(1).max(1);
                                }
                                voice.play(looping);
                                shared
                                    .counters
                                    .playback_starts
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            (
                                Voice::Ring {
                                    generation,
                                    publish_epoch,
                                    ..
                                },
                                Command::Epoch(_, epoch),
                            ) => {
                                if *generation != epoch {
                                    *generation = epoch;
                                    *publish_epoch = publish_epoch.wrapping_add(1).max(1);
                                }
                            }
                            (
                                Voice::Ring {
                                    voice,
                                    generation,
                                    publish_epoch,
                                    ..
                                },
                                Command::Stop(_, epoch),
                            ) => {
                                voice.stop();
                                if let Some(epoch) = epoch {
                                    *generation = epoch;
                                }
                                *publish_epoch = publish_epoch.wrapping_add(1).max(1);
                            }
                            (Voice::Ring { voice, .. }, Command::Drain(_)) => voice.drain(),
                            (
                                Voice::Ring {
                                    voice,
                                    generation,
                                    publish_epoch,
                                    ..
                                },
                                Command::Position(_, position, epoch),
                            ) => {
                                voice.set_position(position);
                                if let Some(epoch) = epoch {
                                    *generation = epoch;
                                }
                                *publish_epoch = publish_epoch.wrapping_add(1).max(1);
                            }
                            (Voice::Ring { voice, .. }, Command::Notices(_, entries)) => {
                                let old = voice.set_notifications(entries);
                                self.retire(Retired::Notices(old));
                            }
                            (Voice::Queue { voice, .. }, Command::QueuePause(_, at)) => {
                                voice.pause(at)
                            }
                            (Voice::Queue { voice, .. }, Command::QueueFlush(_, epoch)) => {
                                voice.flush(epoch)
                            }
                            (Voice::Queue { voice, .. }, Command::BreakLoop(_, handed)) => {
                                voice.break_loop(handed)
                            }
                            (Voice::Ring { voice, .. }, Command::RingItem(_, item)) => {
                                voice.apply(item, &mut self.retired)
                            }
                            (Voice::Owned { voice, .. }, Command::OwnedItem(_, item)) => voice
                                .apply(
                                    item,
                                    self.cursor_us,
                                    &mut self.retired,
                                    &shared.counters.ends,
                                ),
                            (_, command) => self.retire_command(command),
                        }
                    } else {
                        self.retire_command(command);
                    }
                }
            }
        }
        // Sources handed something outside the command queue join the
        // listing. A touch may come before its source's insertion, which
        // lists the source itself.
        if shared.touch_overflow.load(Ordering::Acquire)
            && shared.touch_overflow.swap(false, Ordering::Acquire)
        {
            while self.touches.pop().is_some() {}
            for i in 0..self.voices.len() {
                if self.voices[i].is_some() {
                    self.list(i);
                }
            }
        }
        while let Some(i) = self.touches.pop() {
            if self.voices.get(i).is_some_and(Option::is_some) {
                self.list(i);
            }
        }
        // Listed rings and timed streams take what their own lane holds
        // behind the commands taken, and each listed source the gain set
        // since.
        for i in listed(&self.live) {
            let Some(voice) = self.voices[i].as_mut() else {
                continue;
            };
            voice.untouch();
            voice.follow_gain(self.taken);
            match voice {
                Voice::XAudio { graph, .. } => graph.service(),
                Voice::Ring { voice, .. } => {
                    processed += voice.take_items(u64::MAX, self.taken, &mut self.retired)
                }
                Voice::Owned { voice, .. } => {
                    processed += voice.take(
                        self.cursor_us,
                        &mut self.retired,
                        &shared.counters.ends,
                        u64::MAX,
                        self.taken,
                    )
                }
                _ => {}
            }
        }
        // A source at another output rate stays listed until repaired.
        if let Some(voice) = listed(&self.live)
            .filter_map(|i| self.voices[i].as_ref())
            .find(|voice| voice.output_rate().is_some_and(|rate| rate != self.rate))
        {
            shared
                .prepare_source
                .store(voice.source(), Ordering::Relaxed);
            if !shared.prepare_pending.swap(true, Ordering::AcqRel)
                && let Some(waker) = shared.waker.get()
            {
                waker.signal();
            }
        }
        let active = self.active_count();
        if shared.desired_active.load(Ordering::Relaxed) != active {
            shared.desired_active.store(active, Ordering::Release);
            shared
                .counters
                .active_sources
                .store(active, Ordering::Relaxed);
        }
        match shared.timeline() {
            Timeline::Idle if active != 0 && shared.output.get().is_some() => {
                // A source started without a device: it and the device
                // position hold at the render frontier until a device runs.
                // With no real output, such as a headless run, guest time
                // plays it.
                let now = shared.clock.now_us(self.virtual_us);
                self.cursor_us = self.cursor_us.max(now as f64);
                shared.clock.set_live_limit(self.cursor_us as u64);
                shared.set_timeline(Timeline::Pending);
            }
            Timeline::Pending | Timeline::Lost if active == 0 => {
                // Every waiting source stopped.
                shared.clock.release_hold();
                shared.set_timeline(Timeline::Idle);
            }
            _ => {}
        }
        if processed != 0 {
            shared
                .pending_commands
                .fetch_sub(processed, Ordering::Release);
        }
    }
    /// Free what a command that found no source for it carries, off the
    /// callback.
    fn retire_command(&mut self, command: Command) {
        match command {
            Command::Notices(_, entries) => self.retire(Retired::Notices(entries)),
            Command::RingItem(_, RingItem::Retune(_, converter))
            | Command::OwnedItem(_, OwnedItem::Retune(_, converter)) => {
                self.retire(Retired::Converter(converter))
            }
            Command::RingItem(_, RingItem::Effects(Some(effects))) => {
                self.retire(Retired::Effects(effects))
            }
            Command::OwnedItem(_, OwnedItem::Pcm(block, _)) => self.retire(Retired::Pcm(block)),
            _ => {}
        }
    }
    fn retire(&mut self, value: Retired) {
        let result = self.retired.push(value);
        debug_assert!(result.is_ok());
    }
    /// Visit slot `i` from this block on.
    fn list(&mut self, i: usize) {
        self.live[i / 64] |= 1 << (i % 64);
    }
    fn any_active(&self) -> bool {
        listed(&self.live).any(|i| self.voices[i].as_ref().is_some_and(Voice::active))
    }
    fn active_count(&self) -> u64 {
        listed(&self.live)
            .filter(|&i| self.voices[i].as_ref().is_some_and(Voice::active))
            .count() as u64
    }
    fn prepare(&mut self, rate: u32, channels: u16, new_device_epoch: bool) -> Result<(), String> {
        // The physical backend owns one reader per stream, so reacquiring after
        // device time starts means a new consumed-frame epoch. Reuse its kernel
        // and buffers, but reset history just as a fresh converter did. Virtual
        // pulls retain history only while the output configuration is unchanged.
        let reset = new_device_epoch || channels != self.channels;
        for voice in self.voices.iter_mut().flatten() {
            match voice {
                Voice::XAudio { .. } => {}
                Voice::Ring { voice, .. } => voice.prepare(rate, reset)?,
                Voice::Owned { voice, .. } => voice.prepare(rate, reset)?,
                Voice::Queue { voice, .. } => voice.prepare(rate, reset)?,
            }
        }
        self.rate = rate;
        self.channels = channels;
        Ok(())
    }
    /// Stop visiting the sources that rendering would do nothing for.
    fn prune(&mut self) {
        for index in 0..self.live.len() {
            let mut word = self.live[index];
            let mut keep = word;
            while word != 0 {
                let bit = word.trailing_zeros();
                word &= word - 1;
                let i = index * 64 + bit as usize;
                if !self.voices[i]
                    .as_ref()
                    .is_some_and(|voice| voice.listed(self.rate))
                {
                    keep &= !(1 << bit);
                }
            }
            self.live[index] = keep;
        }
    }
    fn advance_virtual(&mut self, now: u64, shared: &Shared) {
        let delta = now.saturating_sub(self.cursor_us as u64);
        self.virtual_us = now;
        if delta == 0 {
            return;
        }
        if !self.any_active() {
            self.cursor_us = now as f64;
            return;
        }
        let mut scratch = [0.0f32; 512];
        let mut frames = delta * u64::from(self.rate) / 1_000_000;
        while frames > 0 {
            let count = frames.min(256) as usize;
            self.render(&mut scratch[..count * 2], 2, 0.0, shared);
            frames -= count as u64;
        }
        // Rendering moved the cursor over whole frames; the time short of
        // the next frame carries over to the next call.
        if self.suspended {
            self.cursor_us = now as f64;
        }
    }
    fn render(&mut self, out: &mut [f32], channels: u16, extra_drain_us: f64, shared: &Shared) {
        out.fill(0.0);
        if self.suspended {
            return;
        }
        let missing_before = shared
            .counters
            .missing_stream_frames
            .load(Ordering::Relaxed);
        let first_pts = self.cursor_us;
        let active_before = self.any_active();
        shared
            .counters
            .visited_sources
            .store(listed(&self.live).count() as u64, Ordering::Relaxed);
        let step = 1_000_000.0 / f64::from(self.rate);
        let mut audible = 0;
        for (chunk, output) in out.chunks_mut(256 * usize::from(channels)).enumerate() {
            let pts = first_pts + (chunk * 256) as f64 * step;
            let mut missing = [0u64; 4];
            let mut mix = Mix {
                output,
                channels,
                rate: self.rate,
                pts,
                step,
                missing: &mut missing,
                retired: &mut self.retired,
                events: &mut self.events,
                shared,
                audible: 0,
            };
            for i in listed(&self.live) {
                if let Some(voice) = self.voices[i].as_mut() {
                    voice.mix(&mut mix);
                }
            }
            audible += mix.audible;
            shared.counters.missing_output_frames.fetch_add(
                missing
                    .iter()
                    .map(|b| u64::from(b.count_ones()))
                    .sum::<u64>(),
                Ordering::Relaxed,
            );
        }
        for sample in out.iter_mut() {
            *sample = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        shared
            .counters
            .output_samples
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        let nonzero = out.iter().filter(|value| value.abs() > 0.00001).count() as u64;
        shared
            .counters
            .nonzero_samples
            .fetch_add(nonzero, Ordering::Relaxed);
        if nonzero != 0
            && let Some(milestones) = shared.milestones.get()
        {
            milestones.audio.get_or_init(|| milestones.elapsed_ms());
        }
        self.cursor_us += out.len() as f64 / f64::from(channels) * step;
        let active = self.active_count();
        if shared.desired_active.load(Ordering::Relaxed) != active {
            shared.desired_active.store(active, Ordering::Release);
            shared
                .counters
                .active_sources
                .store(active, Ordering::Relaxed);
        }
        if active_before && shared.clock.uses_device_time() {
            shared
                .active_until_us
                .store((self.cursor_us + extra_drain_us) as u64, Ordering::Release);
        }
        shared
            .counters
            .audible_sources
            .store(audible, Ordering::Relaxed);
        #[cfg(test)]
        let observe = self.observe_lead;
        #[cfg(not(test))]
        let observe = true;
        if observe {
            self.observe(shared, missing_before);
        }
        self.prune();
    }
    /// Once per callback, including callbacks larger than a 256-frame mix
    /// block, before the sources stopped this block leave the listing.
    fn observe(&mut self, shared: &Shared, missing_before: u64) {
        for i in listed(&self.live) {
            let Some(voice) = self.voices[i].as_mut() else {
                continue;
            };
            match voice {
                Voice::XAudio { .. } => {}
                Voice::Ring { voice, .. } => {
                    let lead = voice.lead_us();
                    voice.lead.observe(lead, &shared.counters);
                }
                Voice::Owned { voice, .. } => {
                    let lead = voice.lead_us();
                    voice.lead.observe(lead, &shared.counters);
                    voice.feed(lead);
                }
                Voice::Queue { .. } => {}
            }
        }
        // Every missing output frame also increments a stream counter.
        if shared
            .counters
            .missing_stream_frames
            .load(Ordering::Relaxed)
            > missing_before
        {
            shared.counters.alarm_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl crate::AudioStream {
    /// The output failed to open a device: sources waiting for one play out
    /// by time instead.
    #[cfg(feature = "device")]
    pub(crate) fn report_open_failure(&self) {
        self.shared.open_failed.store(true, Ordering::Release);
    }
    pub fn rendered_samples(&self) -> (u64, u64) {
        (
            self.shared.counters.output_samples.load(Ordering::Relaxed),
            self.shared.counters.nonzero_samples.load(Ordering::Relaxed),
        )
    }
    /// The execution thread's wake, for a low-water event it serves.
    pub fn execution_wake(&self) -> crate::feed::Wake {
        self.shared
            .waker
            .get()
            .cloned()
            .map_or(crate::feed::Wake::None, crate::feed::Wake::Execution)
    }
    pub fn set_waker(&self, waker: WakeEvent) -> Result<(), WakeEvent> {
        self.shared.waker.set(waker)
    }
    /// Monotonic observation epoch, readable without synchronizing with the callback.
    pub fn alarm_epoch(&self) -> u64 {
        self.shared.counters.alarm_epoch.load(Ordering::Relaxed)
    }
    pub fn metrics(&self) -> PcmMetrics {
        let c = &self.shared.counters;
        let min_ratio = c.min_lead_ratio_permille.load(Ordering::Relaxed);
        PcmMetrics {
            low_lead_events: c.low_lead_events.load(Ordering::Relaxed),
            min_lead_ratio_permille: if min_ratio == u64::MAX { 0 } else { min_ratio },
            queued_blocks: c.queued_blocks.load(Ordering::Relaxed),
            queued_source_frames: c.queued_source_frames.load(Ordering::Relaxed),
            playback_starts: c.playback_starts.load(Ordering::Relaxed),
            flushes: c.flushes.load(Ordering::Relaxed),
            ends: c.ends.load(Ordering::Relaxed),
            removals: c.removals.load(Ordering::Relaxed),
            max_stream_queue_us: c.max_stream_queue_us.load(Ordering::Relaxed),
            missing_stream_frames: c.missing_stream_frames.load(Ordering::Relaxed),
            missing_output_frames: c.missing_output_frames.load(Ordering::Relaxed),
        }
    }
    pub fn active(&self) -> bool {
        !self.shared.suspended.load(Ordering::Acquire)
            && (self.shared.pending_commands.load(Ordering::Acquire) != 0
                || self.shared.desired_active.load(Ordering::Acquire) != 0
                || self.shared.clock.now_us(0)
                    < self.shared.active_until_us.load(Ordering::Acquire))
    }
    /// Run `output`'s device policy as guests set up audio; the first
    /// output registered keeps it. A stream with no output runs on guest
    /// time.
    #[cfg(any(feature = "device", feature = "test-support", test))]
    pub(crate) fn set_output(&self, output: Box<dyn Fn(bool) + Send + Sync>) {
        let _ = self.shared.output.set(output);
    }
    #[cfg(feature = "device")]
    pub(crate) fn is_suspended(&self) -> bool {
        self.shared.suspended.load(Ordering::Acquire)
    }
    fn claim(&self) -> Option<crate::DeviceReader> {
        if self.shared.engine.load(Ordering::Acquire).is_null() {
            return None;
        }
        let ptr = self
            .shared
            .engine
            .swap(std::ptr::null_mut(), Ordering::AcqRel);
        if ptr.is_null() {
            return None;
        }
        Some(crate::DeviceReader {
            engine: std::mem::ManuallyDrop::new(unsafe { Box::from_raw(ptr) }),
            shared: self.shared.clone(),
            channels: 2,
            device_time: false,
            device_origin_us: 0.0,
            native_clock: false,
            native_drain_us: 0.0,
            native_window: 0,
            native_published: None,
        })
    }
    pub fn device_reader(&self, rate: u32, channels: u16) -> Result<crate::DeviceReader, String> {
        if rate == 0 || channels == 0 || channels > 8 {
            return Err("invalid device format".into());
        }
        // Without a device, the execution thread holds the engine only while
        // it services commands or renders by time; a stream opening meanwhile
        // waits for it, however long the execution thread takes.
        let mut reader = loop {
            if let Some(reader) = self.claim() {
                break reader;
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        };
        if self.shared.clock.uses_device_time() && self.shared.timeline() == Timeline::Idle {
            // Nothing played while the device was away: restart at the device
            // position. Started sources instead resume where they held.
            let now = self.shared.clock.now_us(reader.engine.cursor_us as u64) as f64;
            let delta = (now - reader.engine.cursor_us).max(0.0);
            for voice in reader.engine.voices.iter_mut().flatten() {
                if let Voice::Owned { voice, .. } = voice
                    && voice.paused
                {
                    voice.shift_timeline(delta);
                }
            }
            reader.engine.cursor_us = now;
        }
        reader.engine.service(&self.shared);
        reader
            .engine
            .prepare(rate, channels, self.shared.clock.uses_device_time())?;
        self.shared.rate.store(rate, Ordering::Release);
        reader.channels = channels;
        if let Some(anchored) = self
            .shared
            .clock
            .start_device_anchored(reader.engine.cursor_us as u64)
        {
            reader.device_time = true;
            if (anchored as f64) > reader.engine.cursor_us {
                reader.engine.cursor_us = anchored as f64;
            }
            reader.device_origin_us = reader.engine.cursor_us;
            self.shared
                .clock
                .set_live_limit(reader.engine.cursor_us as u64);
            self.shared.open_failed.store(false, Ordering::Release);
            self.shared.set_timeline(Timeline::Live);
        } else {
            reader.device_time = false;
            reader.device_origin_us = reader.engine.cursor_us;
        }
        Ok(reader)
    }
    pub fn read_stereo(&self, out: &mut [f32], rate: u32) {
        self.read_interleaved(out, rate, 2);
    }
    pub fn read_interleaved(&self, out: &mut [f32], rate: u32, channels: u16) {
        out.fill(0.0);
        if let Ok(mut reader) = self.device_reader(rate, channels) {
            reader.read(out, 0);
        }
    }
}
/// A native clock reads its position a burst at a time: AAudio's hardware
/// takes larger bursts than the callbacks, so the reading saws by up to a
/// burst against host time while the device plays steadily. Follow it a
/// quarter at a time, which keeps the device rate and filters the saw, and
/// take a reading more than two callbacks away as it is, such as after an
/// xrun.
fn smooth_native_position(
    previous: Option<(f64, u64)>,
    position_us: f64,
    host_us: u64,
    window_us: f64,
) -> f64 {
    let Some((published, at)) = previous else {
        return position_us;
    };
    let predicted = published + host_us.saturating_sub(at) as f64;
    let error = position_us - predicted;
    if error.abs() > 2.0 * window_us {
        position_us
    } else {
        predicted + error / 4.0
    }
}

impl crate::DeviceReader {
    /// Native DAC consumption and mixer write position are separate. Padding
    /// is the existing queue before this callback, not its writable frame count.
    pub fn read_with_clock(
        &mut self,
        out: &mut [f32],
        delay_us: u64,
        clock: Option<crate::DeviceClock>,
    ) -> crate::DeviceRead {
        if let Some(clock) = clock {
            let mut consumed = self.device_origin_us
                + clock.consumed_frames as f64 * 1_000_000.0 / f64::from(self.engine.rate);
            if !self.native_clock {
                self.engine.cursor_us = consumed
                    + f64::from(clock.queued_frames) * 1_000_000.0 / f64::from(self.engine.rate);
                self.native_clock = true;
            } else if consumed > self.engine.cursor_us {
                // Hardware XRuns advance frames_read() across unrendered silence;
                // re-anchor the stream origin so the guest playback clock never
                // permanently overtakes the mixer frontier and lets circular
                // writers overwrite unplayed ring PCM.
                self.device_origin_us -= consumed - self.engine.cursor_us;
                consumed = self.engine.cursor_us;
            }
            // The device trails the mixer by one callback, as on every
            // platform; frames queued beyond it, such as a deep Legacy or
            // Bluetooth FIFO, are output latency (C12). AAudio sometimes
            // splits a burst into shorter callbacks, so the window is the
            // largest callback the stream has asked for.
            self.native_window = self
                .native_window
                .max(out.len() / usize::from(self.channels));
            let window_us = self.native_window as f64 * 1_000_000.0 / f64::from(self.engine.rate);
            let lag_us = (self.engine.cursor_us - consumed).max(0.0);
            let queued_us = (lag_us - window_us).max(0.0);
            self.native_drain_us = queued_us;
            self.shared.clock.set_queued_latency(queued_us as u64);
            if self.device_time {
                let host_us = self.shared.clock.host_now_us();
                let position = smooth_native_position(
                    self.native_published,
                    consumed + queued_us,
                    host_us,
                    window_us,
                );
                self.native_published = Some((position, host_us));
                self.shared.clock.publish_device(position as u64, 0);
            }
        }
        self.read(out, delay_us)
    }
    pub fn read(&mut self, out: &mut [f32], delay_us: u64) -> crate::DeviceRead {
        let first = self.engine.cursor_us as u64;
        if !out.len().is_multiple_of(usize::from(self.channels)) {
            out.fill(0.0);
            return crate::DeviceRead {
                first_pts_us: first,
                missing_output_frames: self
                    .shared
                    .counters
                    .missing_output_frames
                    .load(Ordering::Relaxed),
                missing_stream_frames: self
                    .shared
                    .counters
                    .missing_stream_frames
                    .load(Ordering::Relaxed),
            };
        }
        if self.device_time && !self.native_clock {
            self.shared.clock.publish_device(first, delay_us);
        }
        self.engine.service(&self.shared);
        self.engine
            .render(out, self.channels, self.native_drain_us, &self.shared);
        if self.device_time {
            self.shared
                .clock
                .set_live_limit(self.engine.cursor_us as u64);
        }
        crate::DeviceRead {
            first_pts_us: first,
            missing_output_frames: self
                .shared
                .counters
                .missing_output_frames
                .load(Ordering::Relaxed),
            missing_stream_frames: self
                .shared
                .counters
                .missing_stream_frames
                .load(Ordering::Relaxed),
        }
    }
}
impl Drop for crate::DeviceReader {
    fn drop(&mut self) {
        if self.device_time {
            // Sources still playing hold, with the device position capped at
            // the render frontier, until a device runs again.
            if self.engine.any_active() {
                self.shared.set_timeline(Timeline::Lost);
                // Producers this device fed render on the execution thread.
                if let Some(waker) = self.shared.waker.get() {
                    waker.signal();
                }
            } else {
                self.shared.clock.clear_live_limit();
                self.shared.set_timeline(Timeline::Idle);
            }
        }
        // Move the existing allocation, without allocating or dropping Engine.
        let engine = unsafe { std::mem::ManuallyDrop::take(&mut self.engine) };
        self.shared
            .engine
            .store(Box::into_raw(engine), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_sync::shared::SharedReadView;

    struct Samples;
    impl SharedReadView for Samples {
        fn len(&self) -> usize {
            1000
        }
        fn load_u8(&self, _: usize) -> u8 {
            192
        }
    }

    fn drain(control: &AudioControl, reader: &mut crate::DeviceReader) {
        for _ in 0..4 {
            reader.read(&mut [], 0);
            control.maintain();
        }
    }

    #[test]
    fn ring_control_and_epoch_past_the_queue_capacity_apply_in_order() {
        for operation in 0..3 {
            let control = AudioControl::new(false);
            control
                .add_ring(
                    1,
                    RingConfig {
                        view: Arc::new(Samples),
                        bytes: 1000,
                        channels: 1,
                        bits: 8,
                        float: false,
                        frequency: 1000,
                        output_rate: 44100,
                        notifications: vec![],
                    },
                )
                .unwrap();
            control.play_ring(1, true, 1);
            let mut reader = control.stream().device_reader(1000, 2).unwrap();
            // A command that changes nothing only takes a command slot.
            for _ in 0..6143 {
                control.send_nothing(1);
            }
            let submit = |epoch| match operation {
                0 => control.seek_ring(1, 100, epoch),
                1 => control.stop_ring_generation(1, epoch),
                _ => control.play_ring_at(1, true, epoch, Some(50)),
            };
            submit(2);
            submit(3);
            drain(&control, &mut reader);
            let Voice::Ring {
                voice, generation, ..
            } = reader.engine.voices[0].as_ref().unwrap()
            else {
                panic!("ring")
            };
            assert_eq!(*generation, 3);
            match operation {
                0 => assert_eq!(voice.position(), 100),
                1 => assert!(!voice.playing),
                _ => {
                    assert_eq!(voice.position(), 50);
                    assert!(voice.playing);
                }
            }
        }
    }

    fn streaming_ring(control: &AudioControl) {
        control
            .add_ring(
                1,
                RingConfig {
                    view: Arc::new(Samples),
                    bytes: 1000,
                    channels: 1,
                    bits: 8,
                    float: false,
                    frequency: 1000,
                    output_rate: 44100,
                    notifications: vec![(0, 1), (500, 2)],
                },
            )
            .unwrap();
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn guest_audio_setup_and_a_waiting_source_run_the_device_policy_at_once() {
        let control = AudioControl::new(true);
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        control.stream().set_output(Box::new({
            let calls = calls.clone();
            move |warm| calls.lock().unwrap().push(warm)
        }));
        control.sync_clock(0);
        assert!(calls.lock().unwrap().is_empty(), "no audio call, no device");
        streaming_ring(&control);
        assert_eq!(*calls.lock().unwrap(), [true], "a buffer opens ahead");
        control.play_ring(1, true, 1);
        assert_eq!(control.stream.shared.timeline(), Timeline::Pending);
        let calls = calls.lock().unwrap();
        assert!(calls.len() > 1 && !calls[1..].contains(&true));
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn a_stream_without_an_output_plays_on_guest_time_at_once() {
        let control = AudioControl::new(true);
        streaming_ring(&control);
        control.play_ring(1, true, 1);
        control.sync_clock(0);
        control.sync_clock(20_000);
        assert_eq!(control.stream.shared.timeline(), Timeline::Idle);
        assert_eq!(control.playback_clock().now_us(20_000), 20_000);
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn each_block_visits_only_the_sources_it_renders_or_owes_a_pass() {
        let control = AudioControl::new(false);
        // More rings than the first slots hold, three of them playing.
        for source in 1..=300 {
            control
                .add_ring(
                    source,
                    RingConfig {
                        view: Arc::new(Samples),
                        bytes: 1000,
                        channels: 1,
                        bits: 8,
                        float: false,
                        frequency: 1000,
                        output_rate: 44100,
                        notifications: vec![],
                    },
                )
                .unwrap();
        }
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        let visited = |reader: &mut crate::DeviceReader| {
            reader.read(&mut [0.0; 64], 0);
            control.maintain();
            control
                .stream
                .shared
                .counters
                .visited_sources
                .load(Ordering::Relaxed)
        };
        assert_eq!(
            visited(&mut reader),
            300,
            "each inserted ring publishes once"
        );
        assert_eq!(visited(&mut reader), 0);
        for source in [7, 150, 299] {
            control.play_ring(source, true, 1);
        }
        assert_eq!(visited(&mut reader), 3);
        assert_eq!(visited(&mut reader), 3);
        // A gain and a Lock on a stopped ring visit it for one block.
        control.set_gain(42, 0.5);
        control.written(42, 0, 100);
        assert_eq!(visited(&mut reader), 4);
        assert_eq!(visited(&mut reader), 3);
        // A stopped ring leaves after the block that publishes the stop.
        control.stop_ring(150);
        assert_eq!(visited(&mut reader), 3);
        assert_eq!(visited(&mut reader), 2);
    }

    fn ring_state(reader: &crate::DeviceReader) -> (u32, u64, bool) {
        match reader.engine.voices[0].as_ref() {
            Some(Voice::Ring {
                voice, generation, ..
            }) => (voice.frequency(), *generation, voice.playing),
            _ => panic!("ring"),
        }
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_drained_ring_keeps_its_position_until_what_it_played_is_heard() {
        let control = AudioControl::new(false);
        let config = || RingConfig {
            view: Arc::new(Samples),
            bytes: 1000,
            channels: 1,
            bits: 8,
            float: false,
            frequency: 1000,
            output_rate: 1000,
            notifications: vec![],
        };
        let drained = control.add_ring(1, config()).unwrap();
        let stopped = control.add_ring(2, config()).unwrap();
        control.play_ring(1, true, 1);
        control.play_ring(2, true, 1);
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        // 100 ms of output, of which 50 ms is heard.
        reader.read(&mut [0.0; 200], 0);
        assert_eq!(drained.played(50_000, 1), Some(50));
        control.drain_ring(1);
        control.stop_ring(2);
        reader.read(&mut [0.0; 200], 0);
        assert_eq!(drained.played(50_000, 1), Some(50));
        assert_eq!(drained.played(150_000, 1), Some(100));
        // A guest's stop holds where it put the position at once.
        assert_eq!(stopped.played(50_000, 1), Some(100));
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_drained_resampled_ring_plays_out_what_the_resampler_read_ahead() {
        let control = AudioControl::new(false);
        let state = control
            .add_ring(
                1,
                RingConfig {
                    view: Arc::new(Samples),
                    bytes: 1000,
                    channels: 1,
                    bits: 8,
                    float: false,
                    frequency: 44_100,
                    output_rate: 48_000,
                    notifications: vec![],
                },
            )
            .unwrap();
        state.set_frontier(1, 480);
        control.play_ring(1, true, 1);
        let mut reader = control.stream().device_reader(48_000, 2).unwrap();
        // The mixer reads the last written frame, ahead in its staging and
        // resampler, before it plays it.
        while state.consumed(1).unwrap_or(0) < 480 {
            reader.read(&mut [0.0; 64], 0);
        }
        control.drain_ring(1);
        for _ in 0..4 {
            reader.read(&mut [0.0; 256], 0);
        }
        assert_eq!(state.played(1_000_000, 1), Some(480));
        assert!(!ring_state(&reader).2, "stopped at the frontier");
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_write_during_a_drain_carries_on_without_losing_the_tail() {
        // Audible output frames of 960 frames written at once, or as 480,
        // a drain and 480 more before the tail played out.
        let audible = |split: bool| {
            let control = AudioControl::new(false);
            let state = control
                .add_ring(
                    1,
                    RingConfig {
                        view: Arc::new(Samples),
                        bytes: 1000,
                        channels: 1,
                        bits: 8,
                        float: false,
                        frequency: 44_100,
                        output_rate: 48_000,
                        notifications: vec![],
                    },
                )
                .unwrap();
            state.set_frontier(1, if split { 480 } else { 960 });
            control.play_ring(1, true, 1);
            let mut reader = control.stream().device_reader(48_000, 2).unwrap();
            let mut out = Vec::new();
            let mut read = |reader: &mut crate::DeviceReader, frames: usize| {
                let mut block = vec![0.0; frames * 2];
                reader.read(&mut block, 0);
                out.extend(block.chunks(2).map(|frame| frame[0]));
            };
            if split {
                while state.consumed(1).unwrap_or(0) < 480 {
                    read(&mut reader, 32);
                }
                control.drain_ring(1);
                state.set_frontier(1, 960);
                control.play_ring_at(1, true, 1, None);
            }
            for _ in 0..8 {
                read(&mut reader, 256);
            }
            out.iter().filter(|sample| sample.abs() > 0.01).count()
        };
        assert_eq!(audible(true), audible(false));
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_rate_change_waits_for_the_commands_sent_before_it() {
        let control = AudioControl::new(false);
        streaming_ring(&control);
        control.play_ring(1, true, 1);
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        drain(&control, &mut reader);
        // The stop waits in the backlog behind a full command lane.
        for _ in 0..3000 {
            control.send_nothing(1);
        }
        control.stop_ring_generation(1, 3);
        control.set_frequency(1, 2000).unwrap();
        reader.read(&mut [], 0);
        assert_eq!(ring_state(&reader), (1000, 1, true));
        drain(&control, &mut reader);
        assert_eq!(ring_state(&reader), (2000, 3, false));
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_rate_change_past_a_full_lane_keeps_its_order_and_a_refused_one_the_rate() {
        let control = AudioControl::new(false);
        streaming_ring(&control);
        control.play_ring(1, true, 1);
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        drain(&control, &mut reader);
        assert!(control.set_frequency(1, 0).is_err());
        drain(&control, &mut reader);
        assert_eq!(ring_state(&reader), (1000, 1, true));
        // The lane is full: the change goes as a command, behind the Unlocks
        // handed before it and ahead of those handed after.
        for _ in 0..lane::ITEMS {
            control.committed(1, 0, 0);
        }
        control.set_frequency(1, 2000).unwrap();
        control.set_frequency(1, 3000).unwrap();
        control.committed(1, 0, 0);
        reader.read(&mut [], 0);
        assert_eq!(ring_state(&reader).0, 3000);
        drain(&control, &mut reader);
        assert_eq!(ring_state(&reader), (3000, 1, true));
        assert_eq!(
            control
                .stream
                .shared
                .pending_commands
                .load(Ordering::Acquire),
            0
        );
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_gain_waits_for_the_commands_sent_before_it() {
        let control = AudioControl::new(false);
        streaming_ring(&control);
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        drain(&control, &mut reader);
        // A full command lane leaves one command behind in the backlog.
        for _ in 0..=COMMANDS {
            control.send_nothing(2);
        }
        control.set_stereo_gain(1, [0.25, 0.5]);
        let seen = |reader: &crate::DeviceReader| match reader.engine.voices[0].as_ref() {
            Some(Voice::Ring { gain, .. }) => gain.seen,
            _ => panic!("ring"),
        };
        reader.read(&mut [], 0);
        assert_eq!(seen(&reader), 0, "taken before the backlog it follows");
        drain(&control, &mut reader);
        assert_eq!(seen(&reader), 1);
        // The same value set again is taken again, as its command was.
        control.set_stereo_gain(1, [0.25, 0.5]);
        reader.read(&mut [], 0);
        assert_eq!(seen(&reader), 2);
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_loop_break_leaves_a_loop_group_handed_after_it() {
        let control = AudioControl::new(false);
        let mut reader = control.stream().device_reader(1000, 1).unwrap();
        let mut queue = control.add_queue(1, 1000, 1, [1.0; 2]).unwrap();
        let group = |value: f32, loops: u32| {
            crate::queue::QueueBuffer::new(vec![value; 300], 0, true, true, loops, 0)
        };
        queue.push(group(0.25, 2)).ok().unwrap();
        drain(&control, &mut reader);
        // The break waits in the backlog behind a full command lane.
        while control.local.borrow().backlog.is_empty() {
            control.send_nothing(2);
        }
        control.break_loop(1, &queue);
        queue.push(group(0.5, 3)).ok().unwrap();
        let tail = crate::queue::QueueBuffer::new(vec![0.75; 10], 0, false, false, 0, 0);
        queue.push(tail).ok().unwrap();
        // The first group plays out its two passes and the second starts
        // before the break reaches the mixer.
        let mut out = vec![0.0f32; 700];
        reader.read(&mut out, 0);
        let count = |out: &[f32], value: f32| out.iter().filter(|&&sample| sample == value).count();
        assert_eq!((count(&out, 0.25), count(&out, 0.5)), (600, 100));
        drain(&control, &mut reader);
        let mut rest = vec![0.0f32; 1500];
        reader.read(&mut rest, 0);
        out.extend(rest);
        assert_eq!(
            (count(&out, 0.25), count(&out, 0.5), count(&out, 0.75)),
            (600, 900, 10)
        );
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn locks_keep_their_order_around_play_outside_the_command_queue() {
        let control = AudioControl::new(false);
        streaming_ring(&control);
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        // Saturate the command lane; Locks and Unlocks do not take its slots.
        for _ in 0..=COMMANDS {
            control.send_nothing(2);
        }
        drain(&control, &mut reader);
        // A partial preload while stopped, Play, then a refill while playing.
        // Only that order makes the ring streaming, with a lead to report.
        control.written(1, 0, 500);
        control.committed(1, 0, 500);
        control.play_ring(1, true, 1);
        control.written(1, 500, 250);
        control.committed(1, 500, 250);
        reader.read(&mut [0.0; 20], 0);
        let Some(Voice::Ring { voice, .. }) = reader.engine.voices[0].as_mut() else {
            panic!("ring")
        };
        assert!(voice.lead_us().is_some());
        for _ in 0..=COMMANDS {
            control.send_nothing(2);
        }
        control.written(1, 750, 250);
        control.committed(1, 750, 250);
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_flushed_stream_leaves_nothing_pending() {
        let control = AudioControl::new(false);
        assert!(control.push_pcm(pcm(1, 0, 100)).is_ok());
        // The device holds the engine, so later blocks wait in the stream's SPSC.
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        for at in 1..4 {
            assert!(control.push_pcm(pcm(1, at * 100_000, 100)).is_ok());
        }
        let pending = || {
            control
                .stream
                .shared
                .pending_commands
                .load(Ordering::Acquire)
        };
        assert_eq!(pending(), 3);
        control.flush_pcm(1);
        reader.read(&mut [], 0);
        assert!(reader.engine.voices.iter().all(Option::is_none));
        // The untaken blocks are freed with the voice, on this thread.
        control.maintain();
        assert_eq!(pending(), 0);
        assert!(!control.stream().active());
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_timed_stream_past_a_full_lane_takes_its_items_in_order() {
        let control = AudioControl::new(false);
        assert!(control.push_pcm(pcm(1, 0, 100)).is_ok());
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        // The device holds the engine: the lane fills and the rest go as
        // commands, the last pause leaving the stream paused.
        for i in 0..lane::ITEMS + 9 {
            control.pause_pcm(1, i % 2 == 0, 0);
        }
        control.end_pcm(1);
        reader.read(&mut [], 0);
        let Some(Voice::Owned { voice, .. }) = reader.engine.voices[0].as_ref() else {
            panic!("PCM")
        };
        assert!(voice.paused && voice.ended);
        assert_eq!(
            control
                .stream
                .shared
                .pending_commands
                .load(Ordering::Acquire),
            0
        );
    }

    // spec: DEV-AUDIO-2
    #[test]
    fn a_timed_stream_takes_its_items_behind_the_commands_sent_before_them() {
        let control = AudioControl::new(false);
        let block = PcmBlock {
            stream_id: 1,
            guest_pts_us: 0,
            sample_rate: 1000,
            channels: 1,
            samples: vec![0.5; 1000],
        };
        assert!(control.push_pcm(block).is_ok());
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        drain(&control, &mut reader);
        // The stream's last command waits in the backlog behind a full lane.
        while control.local.borrow().backlog.is_empty() {
            control.send_nothing(1);
        }
        control.pause_pcm(1, true, 0);
        let paused = |reader: &crate::DeviceReader| match reader.engine.voices[0].as_ref() {
            Some(Voice::Owned { voice, .. }) => voice.paused,
            _ => panic!("PCM"),
        };
        reader.read(&mut [], 0);
        assert!(!paused(&reader), "taken before the backlog it follows");
        drain(&control, &mut reader);
        assert!(paused(&reader));
    }

    #[test]
    fn pcm_lifecycle_commands_past_the_queue_capacity_take_effect_in_order() {
        let control = AudioControl::new(false);
        assert!(
            control
                .push_pcm(PcmBlock {
                    stream_id: 1,
                    guest_pts_us: 0,
                    sample_rate: 1000,
                    channels: 1,
                    samples: vec![0.5; 1000],
                })
                .is_ok()
        );
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        // A command that changes nothing only takes a command slot.
        for _ in 0..6144 {
            control.send_nothing(1);
        }
        // The end travels behind the stream's own PCM, not in the full
        // command lane; it takes effect once the mixer takes it.
        control.end_pcm(1);
        control.flush_pcm(1);
        assert!(!control.owned(1));
        let Voice::Owned { voice, .. } = reader.engine.voices[0].as_ref().unwrap() else {
            panic!("PCM")
        };
        assert!(!voice.ended);
        drain(&control, &mut reader);
        assert!(reader.engine.voices.iter().all(Option::is_none));
        assert!(!control.owned(1));
        assert_eq!(control.stream().metrics().ends, 1);
        assert_eq!(control.stream().metrics().flushes, 1);
        assert!(
            control
                .take_events()
                .iter()
                .any(|event| matches!(event, AudioEvent::Released { source: 1 }))
        );
    }

    fn pcm(source: u64, pts: u64, frames: usize) -> PcmBlock {
        PcmBlock {
            stream_id: source,
            guest_pts_us: pts,
            sample_rate: 1000,
            channels: 1,
            samples: (0..frames).map(|i| (i % 17) as f32 / 32.0).collect(),
        }
    }

    // spec: DEV-AUDIO-5
    #[test]
    fn low_water_wakes_a_handed_stream_once_until_it_refills() {
        let control = AudioControl::new(false);
        assert!(control.push_pcm(pcm(1, 0, 600)).is_ok());
        let mut sink = control.detach_stream(1, 200_000.0).unwrap();
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        reader.read(&mut [0.0; 200], 0);
        assert!(!sink.feeder.take(), "500 ms of lead is above the low water");
        reader.read(&mut [0.0; 700], 0);
        reader.read(&mut [0.0; 2], 0);
        assert!(sink.feeder.take(), "150 ms of lead is below it");
        assert!(!sink.feeder.take(), "one event until the producer takes it");
        reader.read(&mut [0.0; 2], 0);
        assert!(sink.feeder.take(), "taking it rearms the event");
        assert!(sink.push(pcm(1, 600_000, 300), 0).is_ok());
        reader.read(&mut [0.0; 2], 0);
        assert!(!sink.feeder.take(), "a refill lifts the lead above it");
        assert_eq!(control.stream().metrics().missing_stream_frames, 0);
    }

    // spec: DEV-AUDIO-5
    #[test]
    fn low_water_skips_paused_and_ended_streams() {
        for end in [false, true] {
            let control = AudioControl::new(false);
            assert!(control.push_pcm(pcm(1, 0, 300)).is_ok());
            if end {
                control.end_pcm(1);
            } else {
                control.pause_pcm(1, true, 0);
            }
            let sink = control.detach_stream(1, 200_000.0).unwrap();
            let mut reader = control.stream().device_reader(1000, 2).unwrap();
            for _ in 0..4 {
                reader.read(&mut [0.0; 200], 0);
            }
            assert!(!sink.feeder.take());
        }
    }

    fn headroom_fixture(ring: bool) -> (AudioControl, crate::DeviceReader) {
        let control = AudioControl::new(false);
        if ring {
            control
                .add_ring(
                    1,
                    RingConfig {
                        view: Arc::new(Samples),
                        bytes: 1000,
                        channels: 1,
                        bits: 8,
                        float: false,
                        frequency: 1000,
                        output_rate: 44100,
                        notifications: vec![(0, 1), (500, 2)],
                    },
                )
                .unwrap();
            control.written(1, 0, 600);
            control.play_ring(1, true, 1);
        } else {
            assert!(control.push_pcm(pcm(1, 0, 600)).is_ok());
        }
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        for n in 1..=3 {
            reader.read(&mut [0.0; 200], 0);
            control.local.borrow_mut().guest_us = n * 100_000;
            if ring {
                control.written(1, 500 + n as u32 * 100, 100);
            } else {
                assert!(control.push_pcm(pcm(1, 500_000 + n * 100_000, 100)).is_ok());
            }
            reader.read(&mut [], 0);
            assert_eq!(control.stream().alarm_epoch(), 0);
        }
        (control, reader)
    }

    // spec: MEDIA-AUDIO-4
    #[test]
    fn headroom_transitions_rearm_for_ring_and_owned() {
        for ring in [true, false] {
            let (control, mut reader) = headroom_fixture(ring);
            assert_eq!(control.stream().metrics().min_lead_ratio_permille, 6000);
            reader.read(&mut [0.0; 800], 0); // Exactly twice the period is not low.
            assert_eq!(control.stream().alarm_epoch(), 0);
            reader.read(&mut [0.0; 2], 0);
            assert_eq!(control.stream().alarm_epoch(), 1);
            assert_eq!(control.stream().metrics().min_lead_ratio_permille, 1990);
            reader.read(&mut [0.0; 100], 0);
            assert_eq!(control.stream().alarm_epoch(), 1);
            control.local.borrow_mut().guest_us = 751_000;
            if ring {
                control.written(1, 900, 300);
            } else {
                assert!(control.push_pcm(pcm(1, 900_000, 300)).is_ok());
            }
            reader.read(&mut [], 0); // Recovered, including coverage across ring wrap.
            assert_eq!(control.stream().alarm_epoch(), 1);
            reader.read(&mut [0.0; 200], 0);
            assert_eq!(control.stream().alarm_epoch(), 2);
            assert_eq!(control.stream().metrics().low_lead_events, 2);
            assert_eq!(control.stream().metrics().missing_stream_frames, 0);
        }
    }

    // spec: MEDIA-AUDIO-4
    #[test]
    fn headroom_warmup_ema_and_zero_minimum_are_distinct() {
        let counters = Counters {
            min_lead_ratio_permille: AtomicU64::new(u64::MAX),
            ..Default::default()
        };
        let mut lead = Lead::default();
        for now in [0, 100, 200] {
            lead.refill(now);
            lead.observe(Some(0.0), &counters);
            assert_eq!(counters.alarm_epoch.load(Ordering::Relaxed), 0);
        }
        lead.refill(300);
        lead.observe(Some(0.0), &counters);
        lead.observe(Some(1000.0), &counters);
        assert_eq!(counters.min_lead_ratio_permille.load(Ordering::Relaxed), 0);
        lead.refill(500);
        assert_eq!(lead.interval_us, 125.0);
        lead.observe(Some(249.0), &counters);
        assert_eq!(counters.alarm_epoch.load(Ordering::Relaxed), 2);
    }

    // spec: MEDIA-AUDIO-4
    #[test]
    fn headroom_excludes_ended_paused_and_static_voices() {
        let (control, mut reader) = headroom_fixture(false);
        control.pause_pcm(1, true, 300_000);
        reader.read(&mut [0.0; 2000], 0);
        assert_eq!(control.stream().alarm_epoch(), 0);
        control.pause_pcm(1, false, 1_300_000);
        control.end_pcm(1);
        reader.read(&mut [0.0; 4000], 0);
        assert_eq!(control.stream().alarm_epoch(), 0);
        assert_eq!(control.stream().metrics().missing_stream_frames, 0);

        let control = AudioControl::new(false);
        control
            .add_ring(
                1,
                RingConfig {
                    view: Arc::new(Samples),
                    bytes: 1000,
                    channels: 1,
                    bits: 8,
                    float: false,
                    frequency: 1000,
                    output_rate: 44100,
                    notifications: vec![],
                },
            )
            .unwrap();
        for now in [0, 100_000, 200_000, 300_000] {
            control.local.borrow_mut().guest_us = now;
            control.written(1, 0, 1000);
        }
        control.play_ring(1, false, 1);
        let mut reader = control.stream().device_reader(1000, 2).unwrap();
        reader.read(&mut [0.0; 4000], 0);
        assert_eq!(control.stream().alarm_epoch(), 0);
        assert_eq!(control.stream().metrics().min_lead_ratio_permille, 0);
    }

    // spec: MEDIA-AUDIO-4
    #[test]
    fn missing_pcm_alarms_once_per_callback_even_across_mix_chunks() {
        for ring in [true, false] {
            let (control, mut reader) = headroom_fixture(ring);
            reader.read(&mut [0.0; 1400], 0); // 100 missing frames, three chunks.
            let metrics = control.stream().metrics();
            assert_eq!(metrics.missing_stream_frames, 100);
            assert_eq!(metrics.missing_output_frames, 100);
            assert_eq!(metrics.low_lead_events, 1);
            assert_eq!(control.stream().alarm_epoch(), 2);
            reader.read(&mut [0.0; 1024], 0);
            assert_eq!(control.stream().alarm_epoch(), 3);
        }
    }

    // spec: MEDIA-AUDIO-4
    #[test]
    fn monitoring_preserves_output_bits_cursors_and_notifications() {
        for ring in [true, false] {
            let (observed, mut a) = headroom_fixture(ring);
            let (reference, mut b) = headroom_fixture(ring);
            b.engine.observe_lead = false; // Test-only: production is always on.
            for n in 0..12 {
                for control in [&observed, &reference] {
                    control.local.borrow_mut().guest_us = 300_000 + n * 137_000;
                    if n == 3 {
                        control.set_stereo_gain(1, [0.3, 0.7]);
                    }
                    if n == 5 {
                        if ring {
                            control.written(1, 900, 500);
                        } else {
                            assert!(control.push_pcm(pcm(1, 900_000, 500)).is_ok());
                        }
                    }
                    if n == 7 {
                        control.set_frequency(1, 1300).unwrap();
                    }
                    if n == 9 {
                        if ring {
                            control.stop_ring(1);
                        } else {
                            control.end_pcm(1);
                        }
                    }
                }
                let mut left = [0.0; 274];
                let mut right = [0.0; 274];
                let ar = a.read(&mut left, 0);
                let br = b.read(&mut right, 0);
                assert_eq!(left.map(f32::to_bits), right.map(f32::to_bits));
                assert_eq!(ar.first_pts_us, br.first_pts_us);
                assert_eq!(ar.missing_stream_frames, br.missing_stream_frames);
                assert_eq!(ar.missing_output_frames, br.missing_output_frames);
                if ring {
                    let state = |reader: &crate::DeviceReader| {
                        let Voice::Ring { voice, .. } = reader.engine.voices[0].as_ref().unwrap()
                        else {
                            panic!()
                        };
                        (voice.total_position(), voice.position(), voice.playing)
                    };
                    assert_eq!(state(&a), state(&b));
                }
                let notices = |control: &AudioControl| {
                    control
                        .take_events()
                        .into_iter()
                        .map(|event| match event {
                            AudioEvent::Notification {
                                source,
                                generation,
                                event,
                                due_us,
                                ..
                            } => (source, generation, event.into(), due_us),
                            AudioEvent::Released { source } => (source, 0, 0, 0),
                            AudioEvent::Done {
                                source,
                                epoch,
                                tag,
                                frames,
                            } => (source, epoch, tag, frames),
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(notices(&observed), notices(&reference));
            }
            assert!(observed.stream().alarm_epoch() > 0);
            assert_eq!(reference.stream().alarm_epoch(), 0);
        }
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn ring_cursors_preserve_staged_lead_across_callback_boundaries_and_jitter() {
        let control = AudioControl::new(true);
        let state = control
            .add_ring(
                1,
                RingConfig {
                    view: Arc::new(Samples),
                    bytes: 400,
                    channels: 2,
                    bits: 16,
                    float: false,
                    frequency: 1000,
                    output_rate: 1000,
                    notifications: vec![],
                },
            )
            .unwrap();
        control.play_ring(1, true, 1);
        let mut reader = control.stream().device_reader(1000, 2).unwrap();

        // Mix 10 frames (40 bytes) starting at cursor 0 (due at 10_000 us, staged through 160).
        reader.read(&mut [0.0; 20], 0);
        assert_eq!(state.cursors(0, 1), Some((0, 160)));
        assert_eq!(state.cursors(5_000, 1), Some((20, 160)));
        // At now == due (10_000 us), play reaches 40 while write stays 120 bytes (30 ms) ahead.
        assert_eq!(state.cursors(10_000, 1), Some((40, 160)));
        // Under 10 ms of callback jitter (now = 20_000 us), play advances smoothly to 80 while
        // write remains at exact committed byte 160 without collapsing to play or exposing 164.
        assert_eq!(state.cursors(20_000, 1), Some((80, 160)));

        // Non-looping seek clamps play at minimum before pts and resets to (0, 0) once ended.
        control.stop_ring_generation(1, 2);
        control.play_ring_at(1, false, 3, Some(48));
        reader.read(&mut [0.0; 20], 0);
        assert_eq!(state.cursors(0, 3), Some((48, 208)));
        reader.read(&mut [0.0; 200], 0);
        assert_eq!(state.cursors(500_000, 3), Some((0, 0)));
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn deep_native_fifo_bounds_guest_clock_lag_and_preserves_drain() {
        const RATE: u32 = 44_100;
        const BURST: usize = 1_473; // 33.4 ms Android Legacy/Bluetooth burst
        const RING_FRAMES: usize = 8_820; // 200 ms streaming DirectSound ring
        const RING_BYTES: u32 = (RING_FRAMES * 4) as u32;
        struct RingSamples;
        impl SharedReadView for RingSamples {
            fn len(&self) -> usize {
                RING_BYTES as usize
            }
            fn load_u8(&self, _: usize) -> u8 {
                0
            }
        }
        let host = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let control =
            AudioControl::with_host_time(true, crate::clock::HostTime::Manual(host.clone()));
        let state = control
            .add_ring(
                1,
                RingConfig {
                    view: Arc::new(RingSamples),
                    bytes: RING_BYTES,
                    channels: 2,
                    bits: 16,
                    float: false,
                    frequency: RATE,
                    output_rate: RATE,
                    notifications: vec![],
                },
            )
            .unwrap();
        control.written(1, 0, RING_BYTES);
        control.committed(1, 0, RING_BYTES);
        control.play_ring(1, true, 1);
        let stream = control.stream();
        let clock = control.playback_clock();
        let mut reader = stream.device_reader(RATE, 2).unwrap();
        let mut out = vec![0.0f32; BURST * 2];

        // Simulate Android Legacy AudioTrack pre-filling 3 bursts (100.2 ms)
        // while frames_read() stays at 0, then steady state with 4419 queued frames.
        for prefill in 0..3u32 {
            reader.read_with_clock(
                &mut out,
                0,
                Some(crate::DeviceClock {
                    consumed_frames: 0,
                    queued_frames: prefill * BURST as u32,
                }),
            );
        }
        let mut consumed = 0u64;
        for _ in 0..10 {
            host.fetch_add(
                BURST as u64 * 1_000_000 / u64::from(RATE),
                Ordering::Relaxed,
            );
            reader.read_with_clock(
                &mut out,
                0,
                Some(crate::DeviceClock {
                    consumed_frames: consumed,
                    queued_frames: (BURST * 3) as u32,
                }),
            );
            consumed += BURST as u64;
        }

        // The guest clock trails the mixer frontier by one burst, not the
        // full 133.6 ms downstream FIFO, which counts as output latency.
        let now = clock.now_us(0);
        assert_eq!(
            clock.output_latency_us() / 1_000,
            66,
            "two bursts queued beyond the window"
        );
        let (play, write) = state.cursors(now, 1).expect("live ring cursors");
        let gap_bytes = (write + RING_BYTES - play) % RING_BYTES;
        let staged_bytes = (RATE * 30 / 1_000) * 4;
        assert!(
            gap_bytes >= staged_bytes,
            "write lead {gap_bytes} must preserve the 30 ms staged window ({staged_bytes} bytes)"
        );
        assert!(
            gap_bytes < RING_BYTES / 2,
            "write-play gap {gap_bytes} must stay well below half a 200 ms ring (not 164 ms)"
        );

        // Stopping must keep AudioStream::active() true for the full downstream FIFO drain.
        control.stop_ring_generation(1, 2);
        reader.read_with_clock(
            &mut out,
            0,
            Some(crate::DeviceClock {
                consumed_frames: consumed,
                queued_frames: (BURST * 3) as u32,
            }),
        );
        assert!(
            stream.active(),
            "stream must stay active while deep FIFO drains"
        );
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn a_stream_opening_while_the_execution_thread_holds_the_engine_waits_for_it() {
        let control = AudioControl::new(true);
        let stream = control.stream();
        let held = stream.claim().unwrap();
        let opening = std::thread::spawn({
            let stream = stream.clone();
            move || stream.device_reader(48_000, 2).map(drop)
        });
        // Longer than any bound a waiting stream could give up after.
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(held);
        assert_eq!(opening.join().unwrap(), Ok(()));
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn a_native_position_follows_the_device_without_its_burst_saw() {
        const WINDOW: f64 = 4_000.0;
        let mut published = None;
        let mut worst = 0.0f64;
        for k in 0..2_000u64 {
            // Callbacks every 4 ms; every few the reading runs 2.6 ms ahead
            // for one callback, and the device runs 35 ppm fast.
            let host = k * 4_000;
            let saw = [0.0, 0.0, 0.0, 2_600.0, 0.0, 1_300.0][(k % 6) as usize];
            let position = host as f64 * 1.000_035 + saw;
            let p = super::smooth_native_position(published, position, host, WINDOW);
            published = Some((p, host));
            if k > 200 {
                worst = worst.max((p - host as f64 * 1.000_035).abs());
            }
        }
        // A timed stream re-anchors once device time strays past DRIFT_US.
        assert!(
            worst < crate::clock::DRIFT_US as f64 / 2.0,
            "smoothed position strays {worst} us from the device"
        );
        // A reading more than two callbacks off, as after an xrun, is taken as it is.
        let (p, host) = published.unwrap();
        assert_eq!(
            super::smooth_native_position(published, p + 9_000.0, host, WINDOW),
            p + 9_000.0
        );
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn a_short_native_callback_keeps_the_device_one_burst_behind() {
        const BURST: usize = 192;
        let host = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let control =
            AudioControl::with_host_time(true, crate::clock::HostTime::Manual(host.clone()));
        let clock = control.playback_clock();
        let mut reader = control.stream().device_reader(48_000, 2).unwrap();
        let mut consumed = 0u64;
        let mut callback = |frames: usize, consumed: u64| {
            host.fetch_add(4_000, Ordering::Relaxed);
            reader.read_with_clock(
                &mut vec![0.0f32; frames * 2],
                0,
                Some(crate::DeviceClock {
                    consumed_frames: consumed,
                    queued_frames: BURST as u32,
                }),
            );
            clock.now_us(0)
        };
        for _ in 0..10 {
            callback(BURST, consumed);
            consumed += BURST as u64;
        }
        let before = callback(BURST, consumed);
        consumed += BURST as u64;
        // AAudio split the next burst; the device still played 4 ms.
        assert_eq!(callback(64, consumed) - before, 4_000);
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn native_clock_xrun_overrun_reanchors_without_overtaking_mixer_frontier() {
        const RATE: u32 = 48_000;
        const BURST: usize = 192; // 4 ms low-latency AAudio burst
        const RING_BYTES: u32 = RATE * 4; // 1.0 s ring

        struct RingSamples;
        impl SharedReadView for RingSamples {
            fn len(&self) -> usize {
                RING_BYTES as usize
            }
            fn load_u8(&self, index: usize) -> u8 {
                if index.is_multiple_of(2) { 0 } else { 0x40 }
            }
        }

        let control = AudioControl::new(true);
        let state = control
            .add_ring(
                1,
                RingConfig {
                    view: Arc::new(RingSamples),
                    bytes: RING_BYTES,
                    channels: 2,
                    bits: 16,
                    float: false,
                    frequency: RATE,
                    output_rate: RATE,
                    notifications: vec![],
                },
            )
            .unwrap();
        control.written(1, 0, RING_BYTES);
        control.committed(1, 0, RING_BYTES);
        control.play_ring(1, true, 1);
        let stream = control.stream();
        let clock = control.playback_clock();
        let mut reader = stream.device_reader(RATE, 2).unwrap();
        let mut out = vec![0.0f32; BURST * 2];

        // Steady state: 10 callbacks (40 ms mixed, 8 ms queued in AAudio).
        let mut consumed = 0u64;
        for _ in 0..10 {
            reader.read_with_clock(
                &mut out,
                0,
                Some(crate::DeviceClock {
                    consumed_frames: consumed,
                    queued_frames: (BURST * 2) as u32,
                }),
            );
            consumed += BURST as u64;
        }

        // Simulate an AAudio XRun where frames_read() jumps 100 ms past rendered frames.
        consumed += u64::from(RATE) / 10;
        let read = reader.read_with_clock(
            &mut out,
            0,
            Some(crate::DeviceClock {
                consumed_frames: consumed,
                queued_frames: 0,
            }),
        );
        let mixed_end_us = read.first_pts_us + (BURST as u64 * 1_000_000 / u64::from(RATE));
        let now = clock.now_us(0);
        assert!(
            now <= mixed_end_us,
            "XRun clock {now} must not overtake mixer frontier {mixed_end_us}"
        );
        let (play, write) = state.cursors(now, 1).expect("live ring cursors");
        let staged_bytes = (RATE * 30 / 1_000) * 4;
        let gap_bytes = (write + RING_BYTES - play) % RING_BYTES;
        assert!(
            gap_bytes >= staged_bytes,
            "write lead {gap_bytes} must stay >= 30 ms staged window ({staged_bytes}) after XRun"
        );
        // Subsequent callbacks after the XRun stay anchored to the mixer frontier.
        consumed += BURST as u64;
        let next = reader.read_with_clock(
            &mut out,
            0,
            Some(crate::DeviceClock {
                consumed_frames: consumed,
                queued_frames: 0,
            }),
        );
        let next_end_us = next.first_pts_us + (BURST as u64 * 1_000_000 / u64::from(RATE));
        assert!(
            clock.now_us(0) <= next_end_us,
            "post-XRun clock must remain bounded by mixer frontier"
        );
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn resampled_ring_play_cursor_never_steps_backward_across_callbacks() {
        const SRC_RATE: u32 = 44_100;
        const OUT_RATE: u32 = 48_000;
        const RING_BYTES: u32 = SRC_RATE * 4;
        const CALLBACK_FRAMES: usize = 512;

        struct RingSamples;
        impl SharedReadView for RingSamples {
            fn len(&self) -> usize {
                RING_BYTES as usize
            }
            fn load_u8(&self, _index: usize) -> u8 {
                0
            }
        }

        let control = AudioControl::new(false);
        let view = Arc::new(RingSamples);
        let state = control
            .add_ring(
                1,
                RingConfig {
                    view,
                    bytes: RING_BYTES,
                    channels: 2,
                    bits: 16,
                    float: false,
                    frequency: SRC_RATE,
                    output_rate: OUT_RATE,
                    notifications: vec![],
                },
            )
            .unwrap();
        control.written(1, 0, RING_BYTES);
        control.committed(1, 0, RING_BYTES);
        control.play_ring(1, true, 1);
        let mut reader = control.stream().device_reader(OUT_RATE, 2).unwrap();
        let mut out = vec![0.0f32; CALLBACK_FRAMES * 2];

        // Sample across 300 resampled callbacks (3.2 s) using a 10 ms quantized
        // play timestamp while callbacks publish at 512/48000 s (10.667 ms).
        let mut prev_play = 0u32;
        let mut sampled_now = 0u64;
        for step in 0..300u64 {
            let read = reader.read(&mut out, 0);
            // Sample immediately after callback publication at the same quantized
            // timestamp as before the callback, then advance to the new tick.
            for now in [sampled_now, read.first_pts_us] {
                let q_play = now - now % 10_000;
                let (play, _) = state.cursors_at(q_play, now, 1).expect("live ring cursors");
                let forward = (play + RING_BYTES - prev_play) % RING_BYTES;
                assert!(
                    forward < RING_BYTES / 2,
                    "callback {step} stepped play cursor backward: {prev_play} -> {play}"
                );
                prev_play = play;
            }
            sampled_now = read.first_pts_us;
        }

        // An explicit seek without a new generation starts a new epoch at the seek.
        control.set_position(1, 0);
        let after_seek = reader.read(&mut out, 0);
        let (play, _) = state
            .cursors_at(after_seek.first_pts_us, after_seek.first_pts_us, 1)
            .expect("cursors after seek");
        assert!(
            play < 4_000,
            "explicit seek to 0 must move the play cursor there, got {play}"
        );
    }

    // spec: DEV-AUDIO-1
    #[test]
    fn unbuffered_resampled_ring_consumed_includes_resampler_lookahead() {
        const SRC_RATE: u32 = 44_100;
        const OUT_RATE: u32 = 48_000;
        const RING_FRAMES: u32 = 3_072;
        const RING_BYTES: u32 = RING_FRAMES * 4;
        const CALLBACK_FRAMES: usize = 512;

        struct RingSamples;
        impl SharedReadView for RingSamples {
            fn len(&self) -> usize {
                RING_BYTES as usize
            }
            fn load_u8(&self, _index: usize) -> u8 {
                0
            }
        }

        let control = AudioControl::new(true);
        let state = control
            .add_unbuffered_ring(
                1,
                RingConfig {
                    view: Arc::new(RingSamples),
                    bytes: RING_BYTES,
                    channels: 2,
                    bits: 16,
                    float: false,
                    frequency: SRC_RATE,
                    output_rate: OUT_RATE,
                    notifications: vec![],
                },
            )
            .unwrap();
        control.play_ring_at(1, true, 1, Some(0));
        assert_eq!(state.consumed(1), None);

        let mut reader = control.stream().device_reader(OUT_RATE, 2).unwrap();
        let mut out = vec![0.0f32; CALLBACK_FRAMES * 2];

        // Even with a 45 ms downstream hardware delay, consumed() reports the
        // mixer's actual source read frontier including SincFixedOut lookahead.
        reader.read(&mut out, 45_000);
        let first = state.consumed(1).expect("published consumed frontier") / 4;
        let phase_frames =
            (u64::from(CALLBACK_FRAMES as u32) * u64::from(SRC_RATE)) / u64::from(OUT_RATE);
        assert!(
            first > phase_frames + 100,
            "consumed frontier {first} must include resampler lookahead beyond phase {phase_frames}"
        );

        let mut prev = first;
        for _ in 0..20 {
            reader.read(&mut out, 45_000);
            let next = state.consumed(1).expect("monotonic consumed frontier") / 4;
            assert!(
                next > prev,
                "consumed frontier must advance monotonically across callbacks ({prev} -> {next})"
            );
            prev = next;
        }
    }
}
