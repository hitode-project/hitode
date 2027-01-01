//! Device-owned XAudio2 voice graph. API commands cross the existing audio
//! ownership boundary; buffer consumption and callback records follow device
//! frames, even while the guest worker cannot execute.
mod reverb;

use adv_sync::spsc::{Consumer, Producer, channel};
use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicU64, Ordering},
};

pub struct State {
    pub queued: AtomicU32,
    pub context: AtomicU64,
    pub samples: AtomicU64,
    pub peak: [AtomicU32; 64],
    pub rms: [AtomicU32; 64],
}

impl Default for State {
    fn default() -> Self {
        Self {
            queued: AtomicU32::new(0),
            context: AtomicU64::new(0),
            samples: AtomicU64::new(0),
            peak: std::array::from_fn(|_| AtomicU32::new(0)),
            rms: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }
}

pub struct Buffer {
    pub token: u32,
    samples: Samples,
    pub context: u64,
    pub begin: u32,
    pub end: u32,
    pub loop_begin: u32,
    pub loop_end: u32,
    pub loops: u32,
    pub eos: bool,
    started: bool,
}
impl Buffer {
    pub fn new(
        samples: Vec<f32>,
        context: u64,
        play: [u32; 2],
        region: [u32; 3],
        eos: bool,
    ) -> Self {
        Self {
            token: 0,
            samples: Samples::Owned(samples),
            context,
            begin: play[0],
            end: play[1],
            loop_begin: region[0],
            loop_end: region[1],
            loops: region[2],
            eos,
            started: false,
        }
    }

    /// Share the samples with the execution thread, which refreshes them
    /// from guest memory when `wake` reports the refreshed lead low.
    pub fn share_looping_pcm(
        &mut self,
        format: PcmFormat,
        channels: usize,
        wake: crate::feed::Wake,
    ) -> Arc<LoopingPcm> {
        let Samples::Owned(samples) =
            std::mem::replace(&mut self.samples, Samples::Owned(Vec::new()))
        else {
            unreachable!("a PCM buffer is shared once, before submission");
        };
        let pcm = Arc::new(LoopingPcm {
            samples: samples
                .into_iter()
                .map(|sample| AtomicU32::new(sample.to_bits()))
                .collect(),
            cursor: AtomicU32::new(self.begin),
            end: self.end,
            loop_region: self.loop_begin..self.loop_end,
            format,
            channels,
            refreshed: AtomicU64::new(0),
            // Nothing is refreshed yet: the first pass asks for a refresh.
            feeder: crate::feed::Feeder::new(1.0, wake),
        });
        self.samples = Samples::Looping(pcm.clone());
        pcm
    }
}

enum Samples {
    Owned(Vec<f32>),
    Looping(Arc<LoopingPcm>),
}

impl Samples {
    fn get(&self, index: usize) -> f32 {
        match self {
            Self::Owned(samples) => samples[index],
            Self::Looping(pcm) => f32::from_bits(pcm.samples[index].load(Ordering::Relaxed)),
        }
    }
}

/// Device-readable PCM for a submitted guest ring. The execution owner
/// refreshes the samples ahead of the device cursor, including across wraps.
pub struct LoopingPcm {
    samples: Box<[AtomicU32]>,
    cursor: AtomicU32,
    end: u32,
    loop_region: Range<u32>,
    format: PcmFormat,
    channels: usize,
    /// The voice's played-sample count the refreshed samples reach.
    refreshed: AtomicU64,
    feeder: crate::feed::Feeder,
}

/// How far ahead of the device cursor a refresh reads, so a guest's in-place
/// rewrite sounds within it.
pub const LOOPING_REFRESH_US: u64 = 30_000;

impl LoopingPcm {
    /// On the mixer, after a pass: ask for a refresh once less than half the
    /// refreshed lead is left.
    fn observe(&self, played: u64) {
        let left = self
            .refreshed
            .load(Ordering::Relaxed)
            .saturating_sub(played);
        self.feeder.observe(left as f64);
    }
    /// Whether the mixer asked for a refresh since the last one.
    pub fn wants_refresh(&self) -> bool {
        self.feeder.take()
    }
    /// Re-read the samples a refresh lead ahead of the cursor, `played`
    /// being the voice's played-sample count.
    pub fn refresh(
        &self,
        rate: u32,
        ratio: f32,
        played: u64,
        mut read: impl FnMut(u32, &mut [u8]) -> bool,
    ) {
        // Plus the adjacent sample needed for interpolation.
        let lead =
            (f64::from(rate) * f64::from(ratio) * LOOPING_REFRESH_US as f64 / 1e6).ceil() as u32;
        self.refreshed
            .store(played + u64::from(lead), Ordering::Relaxed);
        self.feeder.set_low(f64::from(lead) / 2.0);
        let lead = lead.saturating_add(1);
        let cursor = self.cursor.load(Ordering::Relaxed).min(self.end);
        self.refresh_range(cursor..cursor.saturating_add(lead).min(self.end), &mut read);
        let after_wrap = lead.saturating_sub(self.loop_region.end.saturating_sub(cursor));
        let start = self.loop_region.start;
        let end = start
            .saturating_add(after_wrap)
            .min(self.loop_region.end)
            .min(self.end);
        self.refresh_range(start..end, &mut read);
    }

    fn refresh_range(&self, frames: Range<u32>, read: &mut impl FnMut(u32, &mut [u8]) -> bool) {
        let width = self.format.width();
        let mut bytes = [0; 4096];
        let samples = frames.start as usize * self.channels..frames.end as usize * self.channels;
        let mut offset = samples.start * width;
        for chunk in self.samples[samples].chunks(bytes.len() / width) {
            let input = &mut bytes[..chunk.len() * width];
            if read(offset as u32, input) {
                for (sample, source) in chunk.iter().zip(input.chunks_exact(width)) {
                    sample.store(self.format.decode(source).to_bits(), Ordering::Relaxed);
                }
            }
            offset += input.len();
        }
    }
}

#[derive(Clone)]
pub struct Send {
    pub voice: u64,
    pub channels: usize,
    pub matrix: Vec<f32>,
    pub filter: Option<[f32; 3]>,
    pub filter_state: Vec<[f32; 2]>,
}
#[derive(Clone)]
pub enum Effect {
    Meter(bool),
    Reverb {
        enabled: bool,
        channels: usize,
        parameters: Vec<u8>,
    },
    FxReverb,
}

const DEFAULT_SCRATCH_FRAMES: usize = 512;
const DEFAULT_SCRATCH_CHANNELS: usize = 8;
const INITIAL_VOICE_CAPACITY: usize = 128;
const INITIAL_BUFFER_CAPACITY: usize = 64;

pub struct Voice {
    pub id: u64,
    pub channels: usize,
    pub rate: u32,
    pub block_align: u32,
    pub samples_per_block: u32,
    /// Sources precede submix stages; the mastering voice is last.
    pub stage: u64,
    pub callback: u64,
    pub generation: u64,
    pub state: Arc<State>,
    pub sends: Vec<Send>,
    pub effects: Vec<Effect>,
    pub filter_enabled: bool,
    volume: f32,
    channel_volumes: Vec<f32>,
    ratio: f32,
    playing: bool,
    tails: bool,
    position: f64,
    buffers: VecDeque<Buffer>,
    reverbs: Vec<Option<reverb::Reverb>>,
    reverb_rate: u32,
    filter: [f32; 3],
    filter_state: Vec<[f32; 2]>,
    bus_pass: u64,
    bus: Vec<f32>,
}
impl Voice {
    pub fn new(
        id: u64,
        channels: usize,
        rate: u32,
        stage: u64,
        callback: u64,
        state: Arc<State>,
    ) -> Self {
        Self {
            id,
            channels,
            rate,
            block_align: (channels * 2).max(1) as u32,
            samples_per_block: 1,
            stage,
            callback,
            generation: 0,
            state,
            sends: Vec::new(),
            effects: Vec::new(),
            filter_enabled: false,
            volume: 1.0,
            channel_volumes: vec![1.0; channels],
            ratio: 1.0,
            playing: stage != 0,
            tails: false,
            position: 0.0,
            buffers: VecDeque::with_capacity(if stage == 0 {
                INITIAL_BUFFER_CAPACITY
            } else {
                0
            }),
            reverbs: Vec::new(),
            reverb_rate: 0,
            filter: [0.0, 1.0, 1.0],
            filter_state: vec![[0.0; 2]; channels],
            bus_pass: 0,
            bus: Vec::new(),
        }
    }
    fn bytes_required(&self, output_frames: usize, output_rate: u32) -> u32 {
        if self.buffers.back().is_some_and(|buffer| buffer.eos) {
            return 0;
        }
        let mut queued_frames = 0u64;
        for (index, buffer) in self.buffers.iter().enumerate() {
            if buffer.loops == 255 {
                return 0;
            }
            let end = u64::from(buffer.end);
            let start = if index == 0 && buffer.started {
                (self.position.floor() as u64).min(end)
            } else {
                u64::from(buffer.begin).min(end)
            };
            let mut rem = end.saturating_sub(start);
            if buffer.loops > 0 && buffer.loop_end > buffer.loop_begin {
                rem = rem.saturating_add(
                    u64::from(buffer.loops) * u64::from(buffer.loop_end - buffer.loop_begin),
                );
            }
            queued_frames = queued_frames.saturating_add(rem);
        }
        let step = f64::from(self.rate) * f64::from(self.ratio) / f64::from(output_rate.max(1));
        let pass_frames = (output_frames as f64 * step).ceil().max(1.0) as u64;
        let quantum = (u64::from(self.rate) / 100).max(1);
        // Keep ~40 ms queued so async guest callback delivery never starves across
        // host callback and pump boundaries. Require at least one pass of headroom
        // before requesting more to avoid tiny sliver submissions, and cap each
        // request to one pass (or one 10 ms quantum when priming from empty).
        let target = pass_frames.max(quantum * 4);
        if queued_frames + pass_frames > target {
            return 0;
        }
        let want_frames = if queued_frames < quantum {
            quantum.max(pass_frames)
        } else {
            pass_frames
        };
        let blocks = want_frames.div_ceil(u64::from(self.samples_per_block.max(1)));
        blocks
            .saturating_mul(u64::from(self.block_align.max(1)))
            .min(u64::from(u32::MAX)) as u32
    }
}

pub enum Command {
    Create(Box<Voice>),
    Destroy(u64),
    Submit(u64, Buffer),
    Playing(u64, bool),
    Tails(u64),
    Flush(u64),
    Discontinuity(u64),
    ExitLoop(u64),
    Volume(u64, f32),
    Channels(u64, Vec<f32>),
    Ratio(u64, f32),
    Rate(u64, u32),
    Sends(u64, Vec<Send>),
    Effects(u64, Vec<Effect>),
    Effect(u64, usize, Effect),
    EffectEnabled(u64, usize, bool),
    Matrix(u64, u64, Vec<f32>),
    Filter(u64, [f32; 3]),
    SendFilter(u64, u64, [f32; 3]),
    Engine(bool),
    Callbacks(Vec<u64>),
    Commit(u32),
}
enum InternalCommand {
    Public(Command),
    SetEffects(u64, Vec<Effect>, u32, Vec<Option<reverb::Reverb>>),
    InstallReverbs(u64, u32, Vec<Option<reverb::Reverb>>),
}
struct Scheduled {
    set: u32,
    command: InternalCommand,
}
/// A guest callback, recorded in the same order as the processing pass.
pub struct Callback {
    pub voice: u64,
    pub generation: u64,
    pub object: u64,
    pub method: u32,
    pub args: Vec<u64>,
    pub due_us: u64,
}
#[derive(Clone, Copy)]
struct InlineCallback {
    voice: u64,
    generation: u64,
    object: u64,
    method: u32,
    args: [u64; 2],
    args_len: u8,
    due_us: u64,
}
impl InlineCallback {
    fn into_callback(self) -> Callback {
        Callback {
            voice: self.voice,
            generation: self.generation,
            object: self.object,
            method: self.method,
            args: self.args[..usize::from(self.args_len)].to_vec(),
            due_us: self.due_us,
        }
    }
}
// Completed storage and DSP instances are retired to the producer thread so
// the RT audio callback never allocates or drops heap/C resources.
#[allow(dead_code)] // Variants hold retired allocations dropped on the producer thread.
enum Notice {
    Callback(InlineCallback),
    Buffer(Buffer),
    Voice(Box<Voice>),
    Reverb(reverb::Reverb),
    Command(InternalCommand),
    VecF32(Vec<f32>),
    VecU64(Vec<u64>),
    VecSend(Vec<Send>),
    VecEffect(Vec<Effect>),
    VecReverbSlot(Vec<Option<reverb::Reverb>>),
    Effect(Effect),
    RateChanged(u32),
}

fn build_reverbs(
    rate: u32,
    input_channels: usize,
    effects: &[Effect],
) -> Vec<Option<reverb::Reverb>> {
    let mut channels = input_channels;
    let mut reverbs = Vec::with_capacity(effects.len());
    for effect in effects {
        match effect {
            Effect::Reverb {
                channels: next,
                parameters,
                ..
            } => {
                let mut dsp = reverb::Reverb::new(rate, channels, *next);
                dsp.parameters(parameters);
                reverbs.push(Some(dsp));
                channels = *next;
            }
            _ => reverbs.push(None),
        }
    }
    reverbs
}

pub struct Control {
    commands: Producer<Scheduled>,
    events: Consumer<Notice>,
    pending: VecDeque<Scheduled>,
    callbacks: VecDeque<Callback>,
    device_rate: Arc<AtomicU32>,
    prepared_rate: u32,
    voice_reverbs: BTreeMap<u64, (usize, Vec<Effect>)>,
}
impl Control {
    pub fn send(&mut self, set: u32, command: Command) {
        self.drain_notices();
        self.sync_rate();
        let internal = match command {
            Command::Create(mut voice) => {
                let channels = voice
                    .effects
                    .iter()
                    .fold(voice.channels, |channels, effect| match effect {
                        Effect::Reverb { channels, .. } => *channels,
                        _ => channels,
                    });
                voice.channel_volumes.resize(channels, 1.0);
                if voice.stage > 0 {
                    let bus_cap = DEFAULT_SCRATCH_FRAMES * voice.channels.max(channels);
                    voice.bus = Vec::with_capacity(bus_cap);
                }
                let reverbs = build_reverbs(self.prepared_rate, voice.channels, &voice.effects);
                voice.reverbs = reverbs;
                voice.reverb_rate = self.prepared_rate;
                self.voice_reverbs
                    .insert(voice.id, (voice.channels, voice.effects.clone()));
                InternalCommand::Public(Command::Create(voice))
            }
            Command::Destroy(id) => {
                self.voice_reverbs.remove(&id);
                InternalCommand::Public(Command::Destroy(id))
            }
            Command::Effects(id, effects) => {
                let reverbs = if let Some((in_ch, tracked)) = self.voice_reverbs.get_mut(&id) {
                    *tracked = effects.clone();
                    build_reverbs(self.prepared_rate, *in_ch, &effects)
                } else {
                    Vec::new()
                };
                InternalCommand::SetEffects(id, effects, self.prepared_rate, reverbs)
            }
            Command::Effect(id, index, effect) => {
                if let Some((_, tracked)) = self.voice_reverbs.get_mut(&id)
                    && let Some(slot) = tracked.get_mut(index)
                {
                    let mut updated = effect.clone();
                    match (&*slot, &mut updated) {
                        (Effect::Reverb { enabled, .. }, Effect::Reverb { enabled: value, .. }) => {
                            *value = *enabled;
                        }
                        (Effect::Meter(enabled), Effect::Meter(value)) => *value = *enabled,
                        _ => {}
                    }
                    *slot = updated;
                }
                InternalCommand::Public(Command::Effect(id, index, effect))
            }
            Command::EffectEnabled(id, index, enabled) => {
                if let Some((_, tracked)) = self.voice_reverbs.get_mut(&id)
                    && let Some(slot) = tracked.get_mut(index)
                {
                    match slot {
                        Effect::Meter(value) => *value = enabled,
                        Effect::Reverb { enabled: value, .. } => *value = enabled,
                        _ => {}
                    }
                }
                InternalCommand::Public(Command::EffectEnabled(id, index, enabled))
            }
            other => InternalCommand::Public(other),
        };
        self.pending.push_back(Scheduled {
            set,
            command: internal,
        });
        self.maintain();
    }
    fn drain_notices(&mut self) {
        while let Some(notice) = self.events.pop() {
            match notice {
                Notice::Callback(cb) => self.callbacks.push_back(cb.into_callback()),
                Notice::RateChanged(rate) if rate >= 4 => {
                    self.device_rate.store(rate, Ordering::Release);
                }
                // All other variants are retired allocations/DSPs dropped here off the RT thread.
                _ => {}
            }
        }
    }
    fn sync_rate(&mut self) {
        let target = self.device_rate.load(Ordering::Acquire);
        if target < 4 || target == self.prepared_rate {
            return;
        }
        self.prepared_rate = target;
        let rebuilds: Vec<_> = self
            .voice_reverbs
            .iter()
            .filter(|(_, (_, effects))| effects.iter().any(|e| matches!(e, Effect::Reverb { .. })))
            .map(|(&id, (in_ch, effects))| (id, build_reverbs(target, *in_ch, effects)))
            .collect();
        for (id, reverbs) in rebuilds {
            self.pending.push_back(Scheduled {
                set: 0,
                command: InternalCommand::InstallReverbs(id, target, reverbs),
            });
        }
    }
    pub fn maintain(&mut self) {
        self.drain_notices();
        self.sync_rate();
        while let Some(command) = self.pending.pop_front() {
            if let Err(command) = self.commands.push(command) {
                self.pending.push_front(command);
                break;
            }
        }
    }
    pub fn events(&mut self) -> Vec<Callback> {
        self.maintain();
        self.callbacks.drain(..).collect()
    }
}

pub struct Graph {
    pub owner: u64,
    pub generation: u64,
    commands: Consumer<Scheduled>,
    events: Producer<Notice>,
    pending_notices: VecDeque<Notice>,
    pending: Vec<Scheduled>,
    ready_scratch: Vec<InternalCommand>,
    /// Boxed voices are pre-allocated on the control thread and moved back via
    /// `Notice::Voice` on retire so the RT callback never allocates or drops.
    #[allow(clippy::vec_box)]
    voices: Vec<Box<Voice>>,
    callbacks: Vec<u64>,
    running: bool,
    tail_hold: u8,
    wake: crate::feed::Wake,
    emitted: bool,
    render_pass: u64,
    device_rate: Arc<AtomicU32>,
    reported_rate: u32,
    order_scratch: Vec<(u64, usize)>,
    source_bus: Vec<f32>,
    mix_scratch: Vec<f32>,
    copy_scratch: Vec<f32>,
}
impl Graph {
    pub fn new() -> (Control, Box<Self>) {
        Self::new_with_rate(44100)
    }
    pub fn new_with_rate(rate: u32) -> (Control, Box<Self>) {
        let rate = rate.max(4);
        let (tx, rx) = channel(2048);
        let (events, notices) = channel(4096);
        let device_rate = Arc::new(AtomicU32::new(rate));
        (
            Control {
                commands: tx,
                events: notices,
                pending: VecDeque::new(),
                callbacks: VecDeque::new(),
                device_rate: device_rate.clone(),
                prepared_rate: rate,
                voice_reverbs: BTreeMap::new(),
            },
            Box::new(Self {
                owner: 0,
                generation: 0,
                commands: rx,
                events,
                pending_notices: VecDeque::with_capacity(1024),
                pending: Vec::with_capacity(64),
                ready_scratch: Vec::with_capacity(64),
                voices: Vec::with_capacity(INITIAL_VOICE_CAPACITY),
                callbacks: Vec::new(),
                running: true,
                tail_hold: 0,
                wake: crate::feed::Wake::None,
                emitted: false,
                render_pass: 0,
                device_rate,
                reported_rate: rate,
                order_scratch: Vec::with_capacity(INITIAL_VOICE_CAPACITY),
                source_bus: Vec::with_capacity(DEFAULT_SCRATCH_FRAMES * DEFAULT_SCRATCH_CHANNELS),
                mix_scratch: Vec::with_capacity(64),
                copy_scratch: Vec::with_capacity(DEFAULT_SCRATCH_FRAMES * DEFAULT_SCRATCH_CHANNELS),
            }),
        )
    }
    fn emit(&mut self, notice: Notice) {
        self.emitted = true;
        if self.pending_notices.is_empty() {
            if let Err(notice) = self.events.push(notice) {
                self.pending_notices.push_back(notice);
            }
        } else {
            self.pending_notices.push_back(notice);
        }
    }
    fn emit_callback(
        &mut self,
        voice: u64,
        generation: u64,
        object: u64,
        method: u32,
        args: &[u64],
        due_us: u64,
    ) {
        if object == 0 {
            return;
        }
        let mut inline = [0u64; 2];
        let len = args.len().min(2);
        inline[..len].copy_from_slice(&args[..len]);
        self.emit(Notice::Callback(InlineCallback {
            voice,
            generation,
            object,
            method,
            args: inline,
            args_len: len as u8,
            due_us,
        }));
    }
    fn emit_token(&mut self, voice: u64, generation: u64, token: u32, due_us: u64) {
        self.emit(Notice::Callback(InlineCallback {
            voice,
            generation,
            object: 0,
            method: 0,
            args: [token.into(), 0],
            args_len: 1,
            due_us,
        }));
    }
    fn voice_index(&self, id: u64) -> Option<usize> {
        self.voices.iter().position(|voice| voice.id == id)
    }
    pub fn service(&mut self) {
        while let Some(scheduled) = self.commands.pop() {
            if let InternalCommand::Public(Command::Commit(set)) = scheduled.command {
                let mut ready = std::mem::take(&mut self.ready_scratch);
                ready.clear();
                let mut write = 0;
                let len = self.pending.len();
                for read in 0..len {
                    if set == 0 || self.pending[read].set == set {
                        let cmd = std::mem::replace(
                            &mut self.pending[read].command,
                            InternalCommand::Public(Command::Commit(0)),
                        );
                        ready.push(cmd);
                    } else {
                        if write != read {
                            self.pending.swap(write, read);
                        }
                        write += 1;
                    }
                }
                self.pending.truncate(write);
                for command in ready.drain(..) {
                    self.apply(command);
                }
                self.ready_scratch = ready;
            } else if scheduled.set != 0 && self.running {
                self.pending.push(scheduled);
            } else {
                self.apply(scheduled.command);
            }
        }
        self.publish();
    }
    fn apply(&mut self, command: InternalCommand) {
        match command {
            InternalCommand::InstallReverbs(id, rate, mut reverbs) => {
                let Some(pos) = self.voice_index(id) else {
                    self.emit(Notice::VecReverbSlot(reverbs));
                    return;
                };
                let voice = &mut self.voices[pos];
                for (effect, slot) in voice.effects.iter().zip(reverbs.iter_mut()) {
                    if let (Effect::Reverb { parameters, .. }, Some(dsp)) = (effect, slot) {
                        dsp.parameters(parameters);
                    }
                }
                let old = std::mem::replace(&mut voice.reverbs, reverbs);
                voice.reverb_rate = rate;
                if old.capacity() > 0 {
                    self.emit(Notice::VecReverbSlot(old));
                }
            }
            InternalCommand::SetEffects(id, effects, rate, reverbs) => {
                let Some(pos) = self.voice_index(id) else {
                    self.emit(Notice::VecEffect(effects));
                    self.emit(Notice::VecReverbSlot(reverbs));
                    return;
                };
                let voice = &mut self.voices[pos];
                let old_reverbs = std::mem::replace(&mut voice.reverbs, reverbs);
                let old_effects = std::mem::replace(&mut voice.effects, effects);
                voice.reverb_rate = rate;
                if old_reverbs.capacity() > 0 {
                    self.emit(Notice::VecReverbSlot(old_reverbs));
                }
                if old_effects.capacity() > 0 {
                    self.emit(Notice::VecEffect(old_effects));
                }
            }
            InternalCommand::Public(Command::Create(voice)) => {
                if let Some(pos) = self.voice_index(voice.id) {
                    let old = std::mem::replace(&mut self.voices[pos], voice);
                    self.emit(Notice::Voice(old));
                } else {
                    self.voices.push(voice);
                }
            }
            InternalCommand::Public(Command::Destroy(id)) => {
                let mut write = 0;
                let len = self.pending.len();
                for read in 0..len {
                    let drop_it = match &self.pending[read].command {
                        InternalCommand::Public(
                            Command::Playing(voice, _)
                            | Command::Tails(voice)
                            | Command::Volume(voice, _)
                            | Command::Channels(voice, _)
                            | Command::Ratio(voice, _)
                            | Command::Matrix(voice, ..)
                            | Command::Effect(voice, ..)
                            | Command::EffectEnabled(voice, ..)
                            | Command::ExitLoop(voice)
                            | Command::Filter(voice, _)
                            | Command::SendFilter(voice, ..),
                        ) => *voice == id,
                        _ => false,
                    };
                    if drop_it {
                        let removed = std::mem::replace(
                            &mut self.pending[read].command,
                            InternalCommand::Public(Command::Commit(0)),
                        );
                        self.emit(Notice::Command(removed));
                    } else {
                        if write != read {
                            self.pending.swap(write, read);
                        }
                        write += 1;
                    }
                }
                self.pending.truncate(write);
                if let Some(pos) = self.voice_index(id) {
                    let voice = self.voices.swap_remove(pos);
                    self.emit(Notice::Voice(voice));
                }
            }
            InternalCommand::Public(Command::Engine(running)) => self.running = running,
            InternalCommand::Public(Command::Callbacks(callbacks)) => {
                let old = std::mem::replace(&mut self.callbacks, callbacks);
                if old.capacity() > 0 {
                    self.emit(Notice::VecU64(old));
                }
            }
            InternalCommand::Public(command) => {
                let id = match &command {
                    Command::Effect(id, ..)
                    | Command::EffectEnabled(id, ..)
                    | Command::Matrix(id, ..)
                    | Command::Submit(id, _)
                    | Command::Playing(id, _)
                    | Command::Tails(id)
                    | Command::Flush(id)
                    | Command::Discontinuity(id)
                    | Command::ExitLoop(id)
                    | Command::Volume(id, _)
                    | Command::Channels(id, _)
                    | Command::Ratio(id, _)
                    | Command::Rate(id, _)
                    | Command::Sends(id, _)
                    | Command::Effects(id, _)
                    | Command::Filter(id, _)
                    | Command::SendFilter(id, ..) => *id,
                    _ => return,
                };
                let Some(pos) = self.voice_index(id) else {
                    self.emit(Notice::Command(InternalCommand::Public(command)));
                    return;
                };
                match command {
                    Command::Submit(_, buffer) => {
                        self.voices[pos].buffers.push_back(buffer);
                    }
                    Command::Playing(_, playing) => {
                        let voice = &mut self.voices[pos];
                        voice.playing = playing;
                        voice.tails = false;
                    }
                    Command::Tails(_) => {
                        let voice = &mut self.voices[pos];
                        voice.playing = false;
                        voice.tails = true;
                    }
                    Command::Flush(_) => {
                        let keep = usize::from(
                            self.voices[pos].playing
                                && self.voices[pos].buffers.front().is_some_and(|b| b.started),
                        );
                        while self.voices[pos].buffers.len() > keep {
                            let buffer = self.voices[pos].buffers.remove(keep).unwrap();
                            let voice_id = self.voices[pos].id;
                            let voice_gen = self.voices[pos].generation;
                            let voice_cb = self.voices[pos].callback;
                            let token = buffer.token;
                            let context = buffer.context;
                            self.voices[pos]
                                .state
                                .queued
                                .fetch_sub(1, Ordering::Release);
                            self.emit_token(id, voice_gen, token, 0);
                            self.emit_callback(voice_id, voice_gen, voice_cb, 4, &[context], 0);
                            self.emit(Notice::Buffer(buffer));
                        }
                        if keep == 0 {
                            let voice = &mut self.voices[pos];
                            voice.position = 0.0;
                            voice.state.context.store(0, Ordering::Release);
                        }
                    }
                    Command::Discontinuity(_) => {
                        if let Some(buffer) = self.voices[pos].buffers.back_mut() {
                            buffer.eos = true;
                        }
                    }
                    Command::ExitLoop(_) => {
                        if let Some(buffer) = self.voices[pos].buffers.front_mut() {
                            buffer.loops = 0;
                        }
                    }
                    Command::Volume(_, volume) => self.voices[pos].volume = volume,
                    Command::Channels(_, volumes) => {
                        let old = std::mem::replace(&mut self.voices[pos].channel_volumes, volumes);
                        if old.capacity() > 0 {
                            self.emit(Notice::VecF32(old));
                        }
                    }
                    Command::Ratio(_, ratio) => self.voices[pos].ratio = ratio,
                    Command::Rate(_, rate) => self.voices[pos].rate = rate,
                    Command::Sends(_, sends) => {
                        let old = std::mem::replace(&mut self.voices[pos].sends, sends);
                        if old.capacity() > 0 {
                            self.emit(Notice::VecSend(old));
                        }
                    }
                    Command::Matrix(_, destination, matrix) => {
                        let old = if let Some(send) = self.voices[pos]
                            .sends
                            .iter_mut()
                            .find(|s| s.voice == destination)
                        {
                            Some(std::mem::replace(&mut send.matrix, matrix))
                        } else {
                            Some(matrix)
                        };
                        if let Some(old) = old
                            && old.capacity() > 0
                        {
                            self.emit(Notice::VecF32(old));
                        }
                    }
                    Command::EffectEnabled(_, index, enabled) => {
                        match &mut self.voices[pos].effects[index] {
                            Effect::Meter(value) => *value = enabled,
                            Effect::Reverb { enabled: value, .. } => *value = enabled,
                            _ => {}
                        }
                    }
                    Command::Effect(_, index, mut effect) => {
                        let voice = &mut self.voices[pos];
                        match (&voice.effects[index], &mut effect) {
                            (
                                Effect::Reverb { enabled, .. },
                                Effect::Reverb { enabled: value, .. },
                            ) => *value = *enabled,
                            (Effect::Meter(enabled), Effect::Meter(value)) => *value = *enabled,
                            _ => {}
                        }
                        if let Effect::Reverb { parameters, .. } = &effect
                            && let Some(Some(dsp)) = voice.reverbs.get_mut(index)
                        {
                            dsp.parameters(parameters);
                        }
                        let old = std::mem::replace(&mut voice.effects[index], effect);
                        self.emit(Notice::Effect(old));
                    }
                    Command::Effects(_, effects) => {
                        let old_reverbs = std::mem::take(&mut self.voices[pos].reverbs);
                        let old_effects = std::mem::replace(&mut self.voices[pos].effects, effects);
                        if old_reverbs.capacity() > 0 {
                            self.emit(Notice::VecReverbSlot(old_reverbs));
                        }
                        if old_effects.capacity() > 0 {
                            self.emit(Notice::VecEffect(old_effects));
                        }
                    }
                    Command::Filter(_, filter) => {
                        let voice = &mut self.voices[pos];
                        voice.filter = filter;
                        voice.filter_enabled = true;
                    }
                    Command::SendFilter(_, destination, filter) => {
                        if let Some(send) = self.voices[pos]
                            .sends
                            .iter_mut()
                            .find(|s| s.voice == destination)
                        {
                            send.filter = Some(filter);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    pub fn active(&self) -> bool {
        if !self.running {
            return false;
        }
        if self.tail_hold > 0
            || self.callbacks.iter().any(|&cb| cb != 0)
            || !self.pending_notices.is_empty()
        {
            return true;
        }
        self.voices
            .iter()
            .any(|v| v.stage == 0 && (v.playing || v.tails))
    }
    /// Hand the notices on, waking the session for them.
    fn publish(&mut self) {
        while let Some(notice) = self.pending_notices.pop_front() {
            if let Err(notice) = self.events.push(notice) {
                self.pending_notices.push_front(notice);
                break;
            }
            // A notice held back while the queue was full needs a wake too.
            self.emitted = true;
        }
        if std::mem::take(&mut self.emitted) {
            self.wake.wake();
        }
    }
    /// Who drains the notices; nobody until the session sets it.
    pub fn set_wake(&mut self, wake: crate::feed::Wake) {
        self.wake = wake;
    }
    pub fn render(&mut self, output: &mut [f32], channels: u16, rate: u32, pts: f64) {
        self.service();
        if !self.running {
            return;
        }
        let frames = output.len() / usize::from(channels);
        let owner = self.owner;
        let generation = self.generation;
        for cb_idx in 0..self.callbacks.len() {
            let cb = self.callbacks[cb_idx];
            self.emit_callback(owner, generation, cb, 0, &[], pts as u64);
        }
        self.render_pass = self.render_pass.wrapping_add(1);
        if self.render_pass == 0 {
            for voice in &mut self.voices {
                voice.bus_pass = 0;
            }
            self.render_pass = 1;
        }
        let pass = self.render_pass;
        self.order_scratch.clear();
        for (idx, voice) in self.voices.iter().enumerate() {
            if voice.stage == 0 && !voice.playing && !voice.tails {
                continue;
            }
            self.order_scratch.push((voice.stage, idx));
        }
        self.order_scratch.sort_unstable();
        let mut tail_excited = false;
        for index in 0..self.order_scratch.len() {
            let (_, voice_idx) = self.order_scratch[index];
            let (
                id,
                voice_stage,
                voice_channels,
                voice_playing,
                has_reverb_or_filter,
                has_meter,
                from_bus,
            ) = {
                let voice = &self.voices[voice_idx];
                let has_reverb_or_filter = voice.filter_enabled
                    || voice
                        .effects
                        .iter()
                        .any(|effect| matches!(effect, Effect::Reverb { enabled: true, .. }));
                let has_meter = voice
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::Meter(true)));
                let from_bus = voice.stage > 0 && voice.bus_pass == pass;
                (
                    voice.id,
                    voice.stage,
                    voice.channels,
                    voice.playing,
                    has_reverb_or_filter,
                    has_meter,
                    from_bus,
                )
            };
            if voice_stage > 0 && !from_bus && !has_reverb_or_filter && !has_meter {
                continue;
            }
            let needed = frames * voice_channels;
            let mut bus = if from_bus {
                let mut bus = std::mem::take(&mut self.voices[voice_idx].bus);
                if bus.len() != needed {
                    bus.resize(needed, 0.0);
                }
                bus
            } else {
                let mut bus = std::mem::take(&mut self.source_bus);
                bus.clear();
                bus.resize(needed, 0.0);
                bus
            };
            if voice_stage > 0
                && has_reverb_or_filter
                && from_bus
                && bus.iter().any(|sample| sample.abs() > 1e-6)
            {
                tail_excited = true;
            }
            if voice_stage == 0 && voice_playing {
                let (required, voice_gen, voice_cb) = {
                    let voice = &self.voices[voice_idx];
                    (
                        voice.bytes_required(frames, rate),
                        voice.generation,
                        voice.callback,
                    )
                };
                self.emit_callback(id, voice_gen, voice_cb, 0, &[required.into()], pts as u64);
                let inv_rate = 1_000_000.0 / f64::from(rate);
                for frame in 0..frames {
                    let due = (pts + frame as f64 * inv_rate) as u64;
                    loop {
                        let voice = &mut self.voices[voice_idx];
                        let Some(buffer) = voice.buffers.front_mut() else {
                            break;
                        };
                        if !buffer.started {
                            buffer.started = true;
                            voice.position = f64::from(buffer.begin);
                            let context = buffer.context;
                            voice.state.context.store(context, Ordering::Release);
                            self.emit_callback(id, voice_gen, voice_cb, 3, &[context], due);
                            continue;
                        }
                        if buffer.loops > 0 && voice.position >= f64::from(buffer.loop_end) {
                            voice.position -= f64::from(buffer.loop_end - buffer.loop_begin);
                            if buffer.loops != 255 {
                                buffer.loops -= 1;
                            }
                            let context = buffer.context;
                            self.emit_callback(id, voice_gen, voice_cb, 5, &[context], due);
                            continue;
                        }
                        if voice.position >= f64::from(buffer.end) {
                            let buffer = voice.buffers.pop_front().unwrap();
                            voice.state.queued.fetch_sub(1, Ordering::Release);
                            let token = buffer.token;
                            let context = buffer.context;
                            let eos = buffer.eos;
                            if eos {
                                voice.state.samples.store(0, Ordering::Release);
                            }
                            voice.state.context.store(0, Ordering::Release);
                            self.emit_token(id, voice_gen, token, due);
                            self.emit_callback(id, voice_gen, voice_cb, 4, &[context], due);
                            if eos {
                                self.emit_callback(id, voice_gen, voice_cb, 2, &[], due);
                            }
                            self.emit(Notice::Buffer(buffer));
                            continue;
                        }
                        let position = voice.position as usize;
                        let next = (position + 1).min(buffer.end as usize - 1);
                        let fraction = (voice.position - position as f64) as f32;
                        for channel in 0..voice.channels {
                            let a = buffer.samples.get(position * voice.channels + channel);
                            let b = buffer.samples.get(next * voice.channels + channel);
                            bus[frame * voice.channels + channel] = a + (b - a) * fraction;
                        }
                        let step = f64::from(voice.rate) * f64::from(voice.ratio) / f64::from(rate);
                        let before = voice.position as u64;
                        voice.position += step;
                        voice
                            .state
                            .samples
                            .fetch_add(voice.position as u64 - before, Ordering::Release);
                        break;
                    }
                }
                let voice = &self.voices[voice_idx];
                if let Some(buffer) = voice.buffers.front()
                    && let Samples::Looping(pcm) = &buffer.samples
                {
                    pcm.cursor.store(voice.position as u32, Ordering::Relaxed);
                    pcm.observe(voice.state.samples.load(Ordering::Relaxed));
                }
                self.emit_callback(
                    id,
                    voice_gen,
                    voice_cb,
                    1,
                    &[],
                    (pts + frames as f64 * inv_rate) as u64,
                );
            }
            if self.voices[voice_idx].filter_enabled {
                let voice = &mut self.voices[voice_idx];
                for frame in bus.chunks_mut(voice.channels) {
                    for (channel, sample) in frame.iter_mut().enumerate() {
                        *sample =
                            filter_sample(*sample, voice.filter, &mut voice.filter_state[channel]);
                    }
                }
            }
            let rate_mismatch = self.voices[voice_idx].reverb_rate != rate
                && self.voices[voice_idx]
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::Reverb { .. }));
            if rate_mismatch {
                // Never create or drop C reverb DSP on the RT thread; retire old
                // instances and signal the producer to rebuild at the new rate.
                for slot_idx in 0..self.voices[voice_idx].reverbs.len() {
                    if let Some(dsp) = self.voices[voice_idx].reverbs[slot_idx].take() {
                        self.emit(Notice::Reverb(dsp));
                    }
                }
                self.voices[voice_idx].reverb_rate = 0;
                self.device_rate.store(rate, Ordering::Release);
                if self.reported_rate != rate {
                    self.reported_rate = rate;
                    self.emit(Notice::RateChanged(rate));
                }
            }
            let mut output_channels = voice_channels;
            let voice = &mut self.voices[voice_idx];
            for (eff_index, effect) in voice.effects.iter().enumerate() {
                match effect {
                    Effect::Meter(true) => {
                        for channel in 0..output_channels.min(64) {
                            let mut peak = 0.0f32;
                            let mut square = 0.0;
                            for frame in bus.chunks(output_channels) {
                                peak = peak.max(frame[channel].abs());
                                square += frame[channel] * frame[channel];
                            }
                            voice.state.peak[channel].store(peak.to_bits(), Ordering::Release);
                            voice.state.rms[channel].store(
                                (square / frames as f32).sqrt().to_bits(),
                                Ordering::Release,
                            );
                        }
                    }
                    Effect::Reverb {
                        enabled,
                        channels: next,
                        ..
                    } => {
                        if *enabled
                            && voice.reverb_rate == rate
                            && let Some(Some(dsp)) = voice.reverbs.get_mut(eff_index)
                        {
                            self.copy_scratch.clear();
                            self.copy_scratch.resize(frames * *next, 0.0);
                            dsp.process(&mut bus, &mut self.copy_scratch, output_channels, *next);
                            std::mem::swap(&mut bus, &mut self.copy_scratch);
                        } else if output_channels != *next {
                            self.copy_scratch.clear();
                            self.copy_scratch.resize(frames * *next, 0.0);
                            for (input, out_frame) in bus
                                .chunks(output_channels)
                                .zip(self.copy_scratch.chunks_mut(*next))
                            {
                                out_frame[0] = input[0];
                                out_frame[1] = input[output_channels - 1];
                            }
                            std::mem::swap(&mut bus, &mut self.copy_scratch);
                        }
                        output_channels = *next;
                    }
                    _ => {}
                }
            }
            for frame in bus.chunks_mut(output_channels) {
                for (channel, sample) in frame.iter_mut().enumerate() {
                    *sample *= voice.volume * voice.channel_volumes[channel];
                }
            }
            if voice_stage > 0
                && has_reverb_or_filter
                && bus.iter().any(|sample| sample.abs() > 1e-6)
            {
                tail_excited = true;
            }
            if voice_stage == u64::MAX {
                for (frame, source) in output
                    .chunks_mut(usize::from(channels))
                    .zip(bus.chunks(output_channels))
                {
                    for (channel, sample) in frame.iter_mut().enumerate() {
                        *sample += source[channel.min(output_channels - 1)];
                    }
                }
            } else {
                let sends_len = self.voices[voice_idx].sends.len();
                for send_idx in 0..sends_len {
                    let dest_id = self.voices[voice_idx].sends[send_idx].voice;
                    let Some(dest_idx) = self.voice_index(dest_id) else {
                        continue;
                    };
                    if dest_idx == voice_idx || self.voices[dest_idx].stage == 0 {
                        continue;
                    }
                    let (src_voice, dest_voice) = if voice_idx < dest_idx {
                        let (left, right) = self.voices.split_at_mut(dest_idx);
                        (&mut left[voice_idx], &mut right[0])
                    } else {
                        let (left, right) = self.voices.split_at_mut(voice_idx);
                        (&mut right[0], &mut left[dest_idx])
                    };
                    let send = &mut src_voice.sends[send_idx];
                    if dest_voice.bus_pass != pass {
                        dest_voice.bus_pass = pass;
                        dest_voice.bus.clear();
                        dest_voice.bus.resize(frames * send.channels, 0.0);
                    }
                    self.mix_scratch.resize(send.channels, 0.0);
                    for (source, dest) in bus
                        .chunks(output_channels)
                        .zip(dest_voice.bus.chunks_mut(send.channels))
                    {
                        self.mix_scratch.fill(0.0);
                        for (d, value) in self.mix_scratch.iter_mut().enumerate() {
                            for (s, sample) in source.iter().enumerate() {
                                *value += sample * send.matrix[d * output_channels + s];
                            }
                            if let Some(filter) = send.filter {
                                *value = filter_sample(*value, filter, &mut send.filter_state[d]);
                            }
                            dest[d] += *value;
                        }
                    }
                }
            }
            if from_bus {
                self.voices[voice_idx].bus = bus;
            } else {
                self.source_bus = bus;
            }
        }
        if tail_excited {
            // Covers up to ~100 ms reverb pre-delay at 256 frames / 44.1 kHz.
            self.tail_hold = 20;
        } else if self.tail_hold > 0 {
            self.tail_hold -= 1;
        }
        let end_due = (pts + frames as f64 * 1_000_000.0 / f64::from(rate)) as u64;
        for cb_idx in 0..self.callbacks.len() {
            let cb = self.callbacks[cb_idx];
            self.emit_callback(owner, generation, cb, 1, &[], end_due);
        }
        self.publish();
    }
}
fn filter_sample(sample: f32, filter: [f32; 3], state: &mut [f32; 2]) -> f32 {
    state[0] += filter[1] * state[1];
    let high = sample - state[0] - filter[2] * state[1];
    state[1] += filter[1] * high;
    match filter[0] as u32 {
        1 => state[1],
        2 => high,
        3 => high + state[0],
        _ => state[0],
    }
}

#[derive(Clone, Copy)]
pub struct PcmFormat {
    tag: u16,
    bits: u16,
}

impl PcmFormat {
    fn width(self) -> usize {
        usize::from(self.bits) / 8
    }

    fn decode(self, sample: &[u8]) -> f32 {
        match (self.tag, self.bits) {
            (3, 32) => f32::from_le_bytes(sample.try_into().unwrap()),
            (_, 8) => (f32::from(sample[0]) - 128.0) / 128.0,
            (_, 16) => f32::from(i16::from_le_bytes(sample.try_into().unwrap())) / 32768.0,
            (_, 24) => {
                (((i32::from(sample[0]) << 8)
                    | (i32::from(sample[1]) << 16)
                    | (i32::from(sample[2]) << 24))
                    >> 8) as f32
                    / 8388607.0
            }
            _ => (i32::from_le_bytes(sample.try_into().unwrap()) >> 8) as f32 / 8388607.0,
        }
    }
}

enum SourceCodec {
    Pcm(PcmFormat),
    Adpcm {
        decoder: crate::codec::Decoder,
        frames: u16,
        block_align: usize,
        scratch: Vec<u8>,
    },
    Compressed {
        decoder: crate::media::PacketDecoder,
        block_align: usize,
    },
}

/// Persistent per-voice decoder that retains FFmpeg/ADPCM codec contexts and
/// scratch buffers across consecutive `SubmitSourceBuffer` calls.
pub struct SourceDecoder {
    format: Vec<u8>,
    codec: SourceCodec,
    opens: u64,
}

impl SourceDecoder {
    fn build_codec(format: &[u8]) -> Result<SourceCodec, String> {
        if format.len() < 18 {
            return Err("truncated WAVEFORMATEX".into());
        }
        let u16_at = |at| u16::from_le_bytes([format[at], format[at + 1]]);
        let u32_at = |at| u32::from_le_bytes(format[at..at + 4].try_into().unwrap());
        let mut tag = u16_at(0);
        if tag == 0xfffe && format.len() >= 40 {
            tag = u16_at(24);
        }
        let bits = u16_at(14);
        if tag == 3 && bits == 16 {
            tag = 1;
        }
        if tag == 1 || tag == 3 {
            if !matches!((tag, bits), (1, 8 | 16 | 24 | 32) | (3, 32)) {
                return Err("unsupported PCM layout".into());
            }
            return Ok(SourceCodec::Pcm(PcmFormat { tag, bits }));
        }
        if tag == 2 {
            if format.len() < 20 {
                return Err("truncated ADPCM format".into());
            }
            let block_align = usize::from(u16_at(12));
            if block_align == 0 {
                return Err("invalid ADPCM block align".into());
            }
            let frames = u16_at(18);
            let decoder = crate::codec::Decoder::new(crate::codec::DecoderConfig {
                codec: crate::codec::Codec::MicrosoftAdpcm,
                sample_rate: u32_at(4),
                channels: u16_at(2),
                bits_per_sample: bits,
                frames_per_block: frames,
                max_frames_per_packet: usize::from(frames),
            })
            .map_err(|error| error.to_string())?;
            return Ok(SourceCodec::Adpcm {
                decoder,
                frames,
                block_align,
                scratch: Vec::new(),
            });
        }
        let block_align = usize::from(u16_at(12));
        if block_align == 0 {
            return Err("invalid compressed block align".into());
        }
        let codec = crate::media::CodecFormat::Audio {
            format_tag: tag,
            rate: u32_at(4),
            channels: u16_at(2),
            block_align: u16_at(12),
            bits,
            bytes_per_second: u32_at(8),
            extradata: format[18..].to_vec(),
        };
        let decoder = crate::media::PacketDecoder::open(&codec).map_err(|e| e.to_string())?;
        Ok(SourceCodec::Compressed {
            decoder,
            block_align,
        })
    }

    pub fn new(format: &[u8]) -> Result<Self, String> {
        let codec = Self::build_codec(format)?;
        Ok(Self {
            format: format.to_vec(),
            codec,
            opens: 1,
        })
    }

    pub fn open_count(&self) -> u64 {
        self.opens
    }

    pub fn pcm_format(&self) -> Option<PcmFormat> {
        match self.codec {
            SourceCodec::Pcm(format) => Some(format),
            _ => None,
        }
    }

    pub fn reset(&mut self) {
        match &mut self.codec {
            SourceCodec::Pcm(_) => {}
            SourceCodec::Adpcm { scratch, .. } => scratch.clear(),
            SourceCodec::Compressed { decoder, .. } => decoder.reset(),
        }
    }

    pub fn decode_with_format(
        &mut self,
        format: &[u8],
        data: &[u8],
        eos: bool,
    ) -> Result<Vec<f32>, String> {
        if self.format.as_slice() != format {
            self.codec = Self::build_codec(format)?;
            self.format.clear();
            self.format.extend_from_slice(format);
            self.opens += 1;
        }
        self.decode_buffer(data, eos)
    }

    pub fn decode_buffer(&mut self, data: &[u8], eos: bool) -> Result<Vec<f32>, String> {
        match &mut self.codec {
            SourceCodec::Pcm(format) => Ok(data
                .chunks_exact(format.width())
                .map(|sample| format.decode(sample))
                .collect()),
            SourceCodec::Adpcm {
                decoder,
                frames,
                block_align,
                scratch,
            } => {
                scratch.clear();
                for block in data.chunks_exact(*block_align) {
                    decoder
                        .decode_into(
                            block,
                            u64::from(*frames),
                            crate::codec::PcmEncoding::S16Le,
                            scratch,
                        )
                        .map_err(|error| error.to_string())?;
                }
                Ok(scratch
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|bytes| f32::from(i16::from_le_bytes(*bytes)) / 32768.0)
                    .collect())
            }
            SourceCodec::Compressed {
                decoder,
                block_align,
            } => {
                let mut samples = Vec::new();
                for packet in data.chunks(*block_align) {
                    let frames = match decoder.decode(packet, None) {
                        Ok(frames) => frames,
                        Err(error) => {
                            decoder.reset();
                            return Err(error.to_string());
                        }
                    };
                    for frame in frames {
                        if let crate::media::Decoded::Audio(frame) = frame {
                            samples.extend_from_slice(&frame.samples);
                        }
                    }
                }
                if eos {
                    let frames = match decoder.drain() {
                        Ok(frames) => frames,
                        Err(error) => {
                            decoder.reset();
                            return Err(error.to_string());
                        }
                    };
                    for frame in frames {
                        if let crate::media::Decoded::Audio(frame) = frame {
                            samples.extend_from_slice(&frame.samples);
                        }
                    }
                }
                Ok(samples)
            }
        }
    }
}

/// Convert a submitted Windows audio buffer into host PCM before it enters
/// the device queue. Compressed packets use the shared media decoder.
pub fn decode(format: &[u8], data: &[u8]) -> Result<Vec<f32>, String> {
    SourceDecoder::new(format)?.decode_buffer(data, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_graph_with_voices(stopped_sources: u64) -> (Control, Box<Graph>) {
        let (mut control, mut graph) = Graph::new();
        let master = Voice::new(1000, 2, 44100, u64::MAX, 0, Arc::new(State::default()));
        let mut submix = Voice::new(500, 2, 44100, 1, 0, Arc::new(State::default()));
        submix.sends = vec![Send {
            voice: 1000,
            channels: 2,
            matrix: vec![1.0, 0.0, 0.0, 1.0],
            filter: None,
            filter_state: vec![[0.0; 2]; 2],
        }];
        control.send(0, Command::Create(Box::new(master)));
        control.send(0, Command::Create(Box::new(submix)));
        for id in 1..=stopped_sources {
            let mut source = Voice::new(id, 2, 44100, 0, 0, Arc::new(State::default()));
            source.sends = vec![Send {
                voice: 500,
                channels: 2,
                matrix: vec![1.0, 0.0, 0.0, 1.0],
                filter: None,
                filter_state: vec![[0.0; 2]; 2],
            }];
            control.send(0, Command::Create(Box::new(source)));
        }
        graph.service();
        (control, graph)
    }

    // spec: WINE-XAUDIO-1, WINE-XAUDIO-4
    #[test]
    fn active_reflects_playing_tails_callbacks_and_engine_state() {
        let (mut control, mut graph) = make_graph_with_voices(64);
        // 64 stopped source voices + submix + master: idle, allows audio stream teardown.
        assert!(!graph.active());

        // Starting one source voice activates the graph.
        control.send(0, Command::Playing(1, true));
        graph.service();
        assert!(graph.active());

        // Stopping the engine deactivates the graph even while a voice is playing.
        control.send(0, Command::Engine(false));
        graph.service();
        assert!(!graph.active());

        // Restarting the engine restores active state.
        control.send(0, Command::Engine(true));
        graph.service();
        assert!(graph.active());

        // Stopping the source voice returns active() to false.
        control.send(0, Command::Playing(1, false));
        graph.service();
        assert!(!graph.active());

        // Stopping with XAUDIO2_PLAY_TAILS keeps the graph active for effect tails.
        control.send(0, Command::Tails(1));
        graph.service();
        assert!(graph.active());

        // Stopping cleanly clears tails and returns active() to false.
        control.send(0, Command::Playing(1, false));
        graph.service();
        assert!(!graph.active());

        // Registered engine callbacks keep the graph active while running.
        control.send(0, Command::Callbacks(vec![0x1234]));
        graph.service();
        assert!(graph.active());

        control.send(0, Command::Engine(false));
        graph.service();
        assert!(!graph.active());

        control.send(0, Command::Engine(true));
        control.send(0, Command::Callbacks(vec![]));
        graph.service();
        assert!(!graph.active());
    }

    // spec: WINE-XAUDIO-1, WINE-XAUDIO-6
    #[test]
    fn silent_stopped_voices_reuse_scratch_and_preserve_playback_output() {
        let (mut control, mut graph) = make_graph_with_voices(64);
        let mut output = vec![0.0f32; 256 * 2];

        // Capture pre-sized scratch pointers before the first render: steady-state
        // and first-frame renders must reuse the exact buffers with zero allocation.
        let source_ptr = graph.source_bus.as_ptr();
        let submix_idx = graph.voice_index(500).unwrap();
        let master_idx = graph.voice_index(1000).unwrap();
        let submix_ptr = graph.voices[submix_idx].bus.as_ptr();
        let master_ptr = graph.voices[master_idx].bus.as_ptr();
        let order_ptr = graph.order_scratch.as_ptr();

        // Render while all 64 source voices are stopped: zero output and buses untouched.
        graph.render(&mut output, 2, 44100, 0.0);
        assert!(output.iter().all(|&s| s == 0.0));
        assert_eq!(graph.source_bus.len(), 0);
        assert!(graph.voices.iter().all(|v| v.bus.is_empty()));

        // Submit and play on voice 1, verify rendered output matches exact input samples.
        let samples: Vec<f32> = (0..512).map(|i| (i as f32 + 1.0) / 1024.0).collect();
        control.send(
            0,
            Command::Submit(
                1,
                Buffer::new(samples.clone(), 0, [0, 256], [0, 256, 0], true),
            ),
        );
        control.send(0, Command::Playing(1, true));
        output.fill(0.0);
        graph.render(&mut output, 2, 44100, 10_000.0);
        assert!(graph.active());
        for (actual, expected) in output.iter().zip(samples.iter()) {
            assert!((actual - expected).abs() < 1e-6, "{actual} vs {expected}");
        }
        assert_eq!(graph.source_bus.as_ptr(), source_ptr);
        assert_eq!(graph.voices[submix_idx].bus.as_ptr(), submix_ptr);
        assert_eq!(graph.voices[master_idx].bus.as_ptr(), master_ptr);
        assert_eq!(graph.order_scratch.as_ptr(), order_ptr);

        let second: Vec<f32> = vec![0.25; 512];
        control.send(
            0,
            Command::Submit(1, Buffer::new(second, 0, [0, 256], [0, 256, 0], true)),
        );
        output.fill(0.0);
        graph.render(&mut output, 2, 44100, 20_000.0);
        assert!(output.iter().all(|&s| (s - 0.25).abs() < 1e-6));
        assert_eq!(graph.source_bus.as_ptr(), source_ptr);
        assert_eq!(graph.voices[submix_idx].bus.as_ptr(), submix_ptr);
        assert_eq!(graph.voices[master_idx].bus.as_ptr(), master_ptr);
        assert_eq!(graph.order_scratch.as_ptr(), order_ptr);

        // Stop voice 1: output is silent and active() becomes false.
        control.send(0, Command::Playing(1, false));
        output.fill(0.0);
        graph.render(&mut output, 2, 44100, 30_000.0);
        assert!(output.iter().all(|&s| s == 0.0));
        assert!(!graph.active());
    }

    // spec: WINE-XAUDIO-4, WINE-XAUDIO-7
    #[test]
    fn submix_reverb_tail_keeps_graph_active_until_decay() {
        let (mut control, mut graph) = Graph::new();
        let master = Voice::new(3, 1, 44100, u64::MAX, 0, Arc::new(State::default()));
        let mut submix = Voice::new(2, 1, 44100, 1, 0, Arc::new(State::default()));
        submix.effects = vec![Effect::Reverb {
            enabled: true,
            channels: 1,
            parameters: Vec::new(),
        }];
        submix.sends = vec![Send {
            voice: 3,
            channels: 1,
            matrix: vec![1.0],
            filter: None,
            filter_state: vec![[0.0; 2]],
        }];
        let mut source = Voice::new(1, 1, 44100, 0, 0, Arc::new(State::default()));
        source.sends = vec![Send {
            voice: 2,
            channels: 1,
            matrix: vec![1.0],
            filter: None,
            filter_state: vec![[0.0; 2]],
        }];
        for v in [master, submix, source] {
            control.send(0, Command::Create(Box::new(v)));
        }
        graph.service();
        assert!(!graph.active());

        let mut impulse = vec![0.0f32; 1024];
        impulse[0] = 0.5;
        control.send(
            0,
            Command::Submit(1, Buffer::new(impulse, 0, [0, 1024], [0, 1024, 0], true)),
        );
        control.send(0, Command::Playing(1, true));
        let mut output = vec![0.0f32; 1024];
        graph.render(&mut output, 1, 44100, 0.0);
        assert!(graph.active());

        // Stop the source voice: submix reverb tail still rings out and keeps graph active.
        control.send(0, Command::Playing(1, false));
        output.fill(0.0);
        graph.render(&mut output, 1, 44100, 25_000.0);
        assert!(output.iter().any(|s| s.abs() > 1e-6));
        assert!(graph.active());

        // After enough silent blocks for the reverb tail to decay, active() becomes false.
        for block in 0..400 {
            output.fill(0.0);
            graph.render(&mut output, 1, 44100, (block as f64 + 2.0) * 25_000.0);
            if !graph.active() {
                break;
            }
        }
        assert!(!graph.active());
    }

    // spec: WINE-XAUDIO-3
    #[test]
    fn processing_pass_start_reports_bytes_required_for_streaming_voices() {
        let (mut control, mut graph) = Graph::new();
        let master = Voice::new(2, 2, 44100, u64::MAX, 0, Arc::new(State::default()));
        let mut source = Voice::new(1, 2, 44100, 0, 0x1000, Arc::new(State::default()));
        source.block_align = 4; // Stereo 16-bit PCM.
        source.sends = vec![Send {
            voice: 2,
            channels: 2,
            matrix: vec![1.0, 0.0, 0.0, 1.0],
            filter: None,
            filter_state: vec![[0.0; 2]; 2],
        }];
        for v in [master, source] {
            control.send(0, Command::Create(Box::new(v)));
        }
        control.send(0, Command::Playing(1, true));

        let mut output = vec![0.0f32; 256 * 2];
        // First pass with empty queue must ask for one 10 ms quantum (441 frames = 1764 bytes).
        graph.render(&mut output, 2, 48000, 0.0);
        let pass_starts: Vec<u64> = control
            .events()
            .into_iter()
            .filter(|cb| cb.object == 0x1000 && cb.method == 0)
            .map(|cb| cb.args[0])
            .collect();
        assert_eq!(pass_starts, vec![441 * 4]);

        // Feed streaming buffers whenever OnVoiceProcessingPassStart reports BytesRequired > 0
        // across 40 callbacks (two 256-frame chunks per 512-frame 48 kHz callback) and verify
        // steady-state output stays continuous with zero dropouts once primed.
        for cb in 0..40u32 {
            // Submit after each simulated callback pair (async guest worker).
            for chunk in 0..2u32 {
                output.fill(0.0);
                let pts = f64::from(cb * 512 + chunk * 256) * 1_000_000.0 / 48_000.0;
                graph.render(&mut output, 2, 48000, pts);
                if cb >= 4 {
                    assert!(
                        output.iter().all(|&s| (s - 0.5).abs() < 1e-5),
                        "dropout during streaming callback {cb} chunk {chunk}"
                    );
                }
            }
            for event in control.events() {
                if event.object == 0x1000 && event.method == 0 && event.args[0] > 0 {
                    let req_frames = event.args[0] as u32 / 4;
                    assert!((235..=441).contains(&req_frames));
                    let pcm = vec![0.5f32; req_frames as usize * 2];
                    control.send(
                        0,
                        Command::Submit(
                            1,
                            Buffer::new(pcm, 0, [0, req_frames], [0, req_frames, 0], false),
                        ),
                    );
                }
            }
        }

        // An end-of-stream marker suppresses further BytesRequired requests while draining.
        let tail = vec![0.25f32; 100 * 2];
        control.send(
            0,
            Command::Submit(1, Buffer::new(tail, 0, [0, 100], [0, 100, 0], true)),
        );
        output.fill(0.0);
        graph.render(&mut output, 2, 48000, 1_000_000.0);
        let eos_req: Vec<u64> = control
            .events()
            .into_iter()
            .filter(|cb| cb.object == 0x1000 && cb.method == 0)
            .map(|cb| cb.args[0])
            .collect();
        assert_eq!(eos_req, vec![0]);
    }

    // spec: WINE-XAUDIO-7
    #[test]
    fn reverb_is_prebuilt_off_callback_reuses_scratch_and_rebuilds_on_rate_change() {
        let (mut control, mut graph) = Graph::new_with_rate(44100);
        let master = Voice::new(2, 1, 44100, u64::MAX, 0, Arc::new(State::default()));
        let mut source = Voice::new(1, 1, 44100, 0, 0x2000, Arc::new(State::default()));
        source.effects = vec![Effect::Reverb {
            enabled: true,
            channels: 1,
            parameters: Vec::new(),
        }];
        source.sends = vec![Send {
            voice: 2,
            channels: 1,
            matrix: vec![1.0],
            filter: None,
            filter_state: vec![[0.0; 2]],
        }];
        control.send(0, Command::Create(Box::new(master)));
        control.send(0, Command::Create(Box::new(source)));
        graph.service();

        // Reverb DSP must already be constructed off the RT thread before first render.
        let src_idx = graph.voice_index(1).unwrap();
        assert!(graph.voices[src_idx].reverbs[0].is_some());
        assert_eq!(graph.voices[src_idx].reverb_rate, 44100);

        let copy_ptr = graph.copy_scratch.as_ptr();
        let src_bus_ptr = graph.source_bus.as_ptr();
        let mut impulse = vec![0.0f32; 256];
        impulse[0] = 0.5;
        control.send(
            0,
            Command::Submit(1, Buffer::new(impulse, 42, [0, 256], [0, 256, 0], true)),
        );
        control.send(0, Command::Playing(1, true));

        let mut output = vec![0.0f32; 256];
        for i in 0..8 {
            output.fill(0.0);
            graph.render(&mut output, 1, 44100, i as f64 * 5_800.0);
            assert!(
                graph.copy_scratch.as_ptr() == copy_ptr
                    || graph.copy_scratch.as_ptr() == src_bus_ptr,
                "reverb ping-pong must reuse pre-allocated scratch buffers"
            );
            assert!(
                graph.source_bus.as_ptr() == src_bus_ptr || graph.source_bus.as_ptr() == copy_ptr,
                "source bus must not reallocate during reverb render"
            );
        }
        assert!(
            output.iter().any(|s| s.abs() > 1e-6),
            "reverb tail must render"
        );
        let callbacks = control.events();
        assert!(
            callbacks
                .iter()
                .any(|cb| cb.object == 0x2000 && cb.method == 3 && cb.args == vec![42]),
            "inline callback payload must round-trip cleanly"
        );

        // Changing device sample rate during render must NOT construct reverb on RT:
        // it retires the old DSP and signals the producer to rebuild on maintain().
        output.fill(0.0);
        graph.render(&mut output, 1, 48000, 100_000.0);
        assert!(graph.voices[src_idx].reverbs[0].is_none());
        assert_eq!(graph.voices[src_idx].reverb_rate, 0);

        // Producer pumps notices and rebuilds reverb at 48 kHz off the RT thread.
        let _ = control.events();
        graph.service();
        assert!(graph.voices[src_idx].reverbs[0].is_some());
        assert_eq!(graph.voices[src_idx].reverb_rate, 48000);
    }
}
