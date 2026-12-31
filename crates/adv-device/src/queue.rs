//! Queue source: host PCM handed over whole (waveOut headers, PlaySound) and
//! played in order from the render frontier. Loop groups of several buffers
//! repeat here, so a loop break takes effect at the end of the current pass.
//! Buffers arrive through the source's own SPSC and retire to the execution
//! thread; the callback never allocates or frees them. One position counts
//! both: the front end completes a buffer once the position passes its end.
use crate::{
    actor::{AudioEvent, Mix, Retired},
    position::{Anchor, PositionMap},
    resample::Converter,
};
use adv_sync::spsc::{Consumer, Producer, channel};
use std::{
    collections::VecDeque,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

/// Buffers a queue's SPSC holds before its front keeps the rest.
pub const QUEUE_BUFFERS: usize = 64;
/// Buffers the mixer holds at first; the execution thread gives it more
/// before a loop group could outgrow them.
const READER_BUFFERS: usize = QUEUE_BUFFERS * 2;
/// Completions settled ahead of the play position, or held while the event
/// queue is full.
const PENDING_DONE: usize = 1024;

/// Interleaved samples as `f32` bits, which the execution thread may refresh
/// while the mixer reads them.
pub type Samples = Arc<[AtomicU32]>;

/// One buffer of interleaved samples at the queue's rate and channel count.
pub struct QueueBuffer {
    pub samples: Samples,
    /// Returned in the buffer's completion.
    pub tag: u64,
    /// Starts a loop group that plays `loops` passes.
    pub begin_loop: bool,
    /// Ends the current loop group.
    pub end_loop: bool,
    pub loops: u32,
    /// Device time the front end handed the buffer over. A queue that runs
    /// dry restarts its position and completions from here.
    pub handed_us: u64,
    epoch: u64,
    /// The buffers its queue was handed before it.
    index: u64,
}
impl QueueBuffer {
    pub fn new(
        samples: Vec<f32>,
        tag: u64,
        begin_loop: bool,
        end_loop: bool,
        loops: u32,
        handed_us: u64,
    ) -> Self {
        Self {
            samples: samples
                .into_iter()
                .map(|sample| AtomicU32::new(sample.to_bits()))
                .collect(),
            tag,
            begin_loop,
            end_loop,
            loops,
            handed_us,
            epoch: 0,
            index: 0,
        }
    }
}

/// What the front end and the mixer share: the position map, and for a
/// mirrored queue where reading is.
#[derive(Default)]
pub struct QueueState {
    sequence: AtomicU64,
    /// Buffers the mixer let go of, and buffers whose completion it sent or
    /// discarded, in every epoch.
    released: AtomicU64,
    settled: AtomicU64,
    map: PositionMap,
    mirror: OnceLock<Mirror>,
}

/// A queue whose buffers the execution thread refreshes from guest memory
/// ahead of the mixer, so in-place rewrites sound.
pub struct Mirror {
    /// The next frame read, as the buffer's hand-over index in the high half
    /// and the frame in it in the low half.
    cursor: AtomicU64,
    /// Frames read in the epoch, and the count a refresh reaches.
    read: AtomicU64,
    refreshed: AtomicU64,
    feeder: crate::feed::Feeder,
}
impl Mirror {
    /// Where reading is: the buffer's hand-over index, the frame in it, and
    /// the frames read in the epoch.
    pub fn cursor(&self) -> (u64, usize, u64) {
        let cursor = self.cursor.load(Ordering::Acquire);
        (
            cursor >> 32,
            (cursor & u64::from(u32::MAX)) as usize,
            self.read.load(Ordering::Acquire),
        )
    }
    /// After refreshing `frames` past the frames read at `read`: wake again
    /// once half of them are left.
    pub fn refreshed(&self, read: u64, frames: u64) {
        self.refreshed.store(read + frames, Ordering::Relaxed);
        self.feeder.set_low((frames as f64 / 2.0).max(1.0));
    }
    /// Whether the mixer asked for a refresh since the last one.
    pub fn take(&self) -> bool {
        self.feeder.take()
    }
}
impl QueueState {
    /// The mirror, once the queue is mirrored.
    pub fn mirrored(&self) -> Option<&Mirror> {
        self.mirror.get()
    }
    /// Mirror this queue, waking `wake` for refreshes; the first call sets it.
    pub fn mirror(&self, wake: crate::feed::Wake) -> &Mirror {
        self.mirror.get_or_init(|| Mirror {
            cursor: AtomicU64::new(0),
            read: AtomicU64::new(0),
            refreshed: AtomicU64::new(0),
            // Nothing is refreshed yet: the first block asks.
            feeder: crate::feed::Feeder::new(1.0, wake),
        })
    }
    /// Source frames of `epoch` played by device time `now_us`. Zero until
    /// the mixer renders that epoch; never past what is settled to play.
    pub fn frames(&self, now_us: u64, epoch: u64) -> u64 {
        let now_ns = i128::from(now_us) * 1_000;
        let (latest, anchor) =
            crate::position::snapshot(&self.sequence, || self.map.anchors(now_ns));
        if latest.generation != epoch {
            return 0;
        }
        let phase = if anchor.playing {
            let delta_q32 =
                (((now_ns - i128::from(anchor.start_ns)) * i128::from(anchor.frequency)) << 32)
                    .div_euclid(1_000_000_000);
            (i128::from(anchor.start_phase_q32) + delta_q32).clamp(
                i128::from(anchor.start_phase_q32),
                i128::from(anchor.phase_q32),
            ) as u64
        } else {
            anchor.phase_q32
        };
        phase >> 32
    }
}

/// The execution thread's end of a queue.
pub struct QueueHandle {
    input: Producer<QueueBuffer>,
    pub state: Arc<QueueState>,
    epoch: u64,
    /// Buffers handed to the mixer so far.
    pushed: u64,
    /// Larger storage for the mixer's buffers and completions, and the
    /// storage it outgrew.
    spare: Producer<Storage>,
    outgrown: Consumer<Storage>,
    /// The buffers and completions the mixer's storage holds, once it takes
    /// the spare.
    capacity: (usize, usize),
}
/// A queue's buffers, and the completions settled and not yet sent.
type Storage = (VecDeque<QueueBuffer>, VecDeque<(u64, u64)>);
impl QueueHandle {
    /// Hand `buffer` to the mixer; a full SPSC returns it to retry later.
    pub fn push(&mut self, mut buffer: QueueBuffer) -> Result<(), QueueBuffer> {
        // The mixer keeps a loop group whole until its last pass, and settles
        // its completions together, so its storage must hold every buffer
        // handed over and not let go of, and every completion not yet sent.
        drop(self.outgrown.pop());
        let pushed = self.pushed as usize + 1;
        let held = pushed - self.state.released.load(Ordering::Acquire) as usize;
        let unsent = pushed - self.state.settled.load(Ordering::Acquire) as usize;
        if (held > self.capacity.0 || unsent > self.capacity.1) && !self.spare.is_full() {
            let grow = |held: usize, capacity: usize| {
                if held > capacity {
                    held.next_power_of_two() * 2
                } else {
                    capacity
                }
            };
            self.capacity = (grow(held, self.capacity.0), grow(unsent, self.capacity.1));
            let _ = self.spare.push((
                VecDeque::with_capacity(self.capacity.0),
                VecDeque::with_capacity(self.capacity.1),
            ));
        }
        buffer.epoch = self.epoch;
        buffer.index = self.pushed;
        self.input.push(buffer)?;
        self.pushed += 1;
        Ok(())
    }
    /// Buffers handed to the mixer so far.
    pub fn pushed(&self) -> u64 {
        self.pushed
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub(crate) fn next_epoch(&mut self) -> u64 {
        self.epoch += 1;
        self.epoch
    }
    /// Source frames of the current epoch played by device time `now_us`.
    pub fn frames(&self, now_us: u64) -> u64 {
        self.state.frames(now_us, self.epoch)
    }
}

/// Reads frames in play order, repeating loop groups.
struct Reader {
    input: Consumer<QueueBuffer>,
    buffers: VecDeque<QueueBuffer>,
    /// Larger storage from the execution thread, and where the outgrown
    /// storage goes back to it.
    spare: Consumer<Storage>,
    outgrown: Producer<Storage>,
    state: Arc<QueueState>,
    channels: usize,
    epoch: u64,
    /// The buffer being read and the next frame in it.
    at: usize,
    offset: usize,
    loop_start: Option<usize>,
    /// Passes left in the current loop group, counting the one being read.
    loops: u32,
    /// Source frames read in this epoch.
    read: u64,
    /// Buffers from the front whose completion is settled, and the position
    /// at the end of the last of them.
    announced: usize,
    known: u64,
    /// Completions as (position at the buffer's end, tag), in play order.
    done: VecDeque<(u64, u64)>,
}
impl Reader {
    /// Move to the larger storage the execution thread prepared, if any.
    fn grow(&mut self) {
        if self.outgrown.is_full() {
            return;
        }
        let Some((mut buffers, mut done)) = self.spare.pop() else {
            return;
        };
        if buffers.capacity() > self.buffers.capacity() {
            buffers.extend(self.buffers.drain(..));
            std::mem::swap(&mut self.buffers, &mut buffers);
        }
        if done.capacity() > self.done.capacity() {
            done.extend(self.done.drain(..));
            std::mem::swap(&mut self.done, &mut done);
        }
        let _ = self.outgrown.push((buffers, done));
    }
    fn next(&mut self) -> Option<[f32; 2]> {
        loop {
            if self.at == self.buffers.len() {
                if self.buffers.len() == self.buffers.capacity() {
                    self.grow();
                }
                if self.buffers.len() == self.buffers.capacity() {
                    return None;
                }
                if !self.take() {
                    return None;
                }
                continue;
            }
            let buffer = &self.buffers[self.at];
            if buffer.epoch != self.epoch {
                // Written after a reset this mixer has not seen yet.
                return None;
            }
            if self.offset == 0 && buffer.begin_loop && self.loop_start.is_none() {
                self.loop_start = Some(self.at);
                self.loops = buffer.loops;
            }
            let frames = buffer.samples.len() / self.channels;
            if self.offset < frames {
                let at = self.offset * self.channels;
                let sample = |channel: usize| {
                    let value = f32::from_bits(
                        buffer.samples[at + channel.min(self.channels - 1)].load(Ordering::Relaxed),
                    );
                    if value.is_finite() { value } else { 0.0 }
                };
                let frame = [sample(0), sample(1)];
                self.offset += 1;
                self.read += 1;
                // Complete a buffer with its last frame; a loop group that
                // repeats waits for the next frame, so a break still applies.
                if self.offset == frames && !self.repeats() {
                    self.finish();
                }
                return Some(frame);
            }
            self.finish();
        }
    }
    /// The buffer at `at` ends a loop group with passes left.
    fn repeats(&self) -> bool {
        self.buffers[self.at].end_loop && self.loop_start.is_some() && self.loops > 1
    }
    /// The buffer at `at` was read to its end.
    fn finish(&mut self) {
        let buffer = &self.buffers[self.at];
        if buffer.end_loop
            && let Some(start) = self.loop_start
        {
            let audible = self
                .buffers
                .range(start..=self.at)
                .any(|b| !b.samples.is_empty());
            if self.loops > 1 && audible {
                self.loops -= 1;
                self.at = start;
                self.offset = 0;
                return;
            }
            // Settle the group on its last pass before leaving it.
            self.announce();
            self.loop_start = None;
        }
        self.at += 1;
        self.offset = 0;
    }
    /// Take every buffer handed over so far.
    fn pull(&mut self) {
        self.grow();
        while self.buffers.len() < self.buffers.capacity() && self.take() {}
    }
    /// Take the next buffer handed over, if any. One written before the last
    /// flush joins those it discarded ahead of the play order, which retire
    /// lets go of as the retirement queue has room; its completion is never
    /// sent.
    fn take(&mut self) -> bool {
        let Some(buffer) = self.input.pop() else {
            return false;
        };
        let stale = buffer.epoch < self.epoch;
        self.buffers.push_back(buffer);
        if stale {
            // Every buffer before it is stale too, or it would not be last.
            self.at = self.buffers.len();
            self.announced = self.at;
            self.state.settled.fetch_add(1, Ordering::Release);
        }
        true
    }
    fn frames(&self, range: std::ops::RangeInclusive<usize>) -> u64 {
        self.buffers
            .range(range)
            .map(|buffer| (buffer.samples.len() / self.channels) as u64)
            .sum()
    }
    /// The buffer ending the loop group that starts at `start`, once it was
    /// handed over in this epoch.
    fn group_end(&self, start: usize) -> Option<usize> {
        self.buffers
            .iter()
            .enumerate()
            .skip(start)
            .take_while(|(_, buffer)| buffer.epoch == self.epoch)
            .find(|(_, buffer)| buffer.end_loop)
            .map(|(index, _)| index)
    }
    /// Settle the completions of the buffers next in play order, up to a
    /// loop group with passes left: the position at each one's end is known
    /// before the mixer reaches it.
    fn announce(&mut self) {
        self.pull();
        self.grow();
        while let Some(buffer) = self.buffers.get(self.announced) {
            if buffer.epoch != self.epoch {
                return;
            }
            let current = self.loop_start == Some(self.announced);
            let (end, passes) = if buffer.begin_loop {
                let Some(end) = self.group_end(self.announced) else {
                    return;
                };
                (end, if current { self.loops } else { buffer.loops })
            } else {
                (self.announced, 1)
            };
            let audible = self
                .buffers
                .range(self.announced..=end)
                .any(|buffer| !buffer.samples.is_empty());
            if passes > 1 && audible {
                return;
            }
            if self.done.capacity() - self.done.len() < end + 1 - self.announced {
                // Sent ones make room, or the execution thread gives more.
                return;
            }
            let frames = self.frames(self.announced..=end);
            self.known = if current {
                // On its last pass: from where the pass started.
                let progress = if self.at > self.announced {
                    self.frames(self.announced..=self.at - 1)
                } else {
                    0
                } + self.offset as u64;
                self.read - progress + frames
            } else {
                self.known + frames
            };
            for index in self.announced..=end {
                self.done.push_back((self.known, self.buffers[index].tag));
            }
            self.announced = end + 1;
        }
    }
    /// The position up to which the play order is settled: what was read or
    /// announced, and the rest of a loop pass being read.
    fn settled(&self) -> u64 {
        let settled = self.known.max(self.read);
        match self.loop_start {
            Some(start) if start == self.announced => {
                self.group_end(start).map_or(settled, |end| {
                    settled.max(self.read + self.frames(self.at..=end) - self.offset as u64)
                })
            }
            _ => settled,
        }
    }
    /// When the buffer the next frame comes from was handed over.
    fn next_handed_us(&mut self) -> Option<u64> {
        if self.at == self.buffers.len() && self.buffers.len() < self.buffers.capacity() {
            self.buffers.push_back(self.input.pop()?);
        }
        self.buffers
            .get(self.at)
            .filter(|buffer| buffer.epoch == self.epoch)
            .map(|buffer| buffer.handed_us)
    }
    /// Whether a frame is ready to read now.
    fn ready(&self) -> bool {
        match self.buffers.get(self.at) {
            Some(buffer) => buffer.epoch == self.epoch,
            None => !self.input.is_empty(),
        }
    }
    /// Retire buffers read past that no loop group returns to.
    fn retire(&mut self, retired: &mut Producer<Retired>) {
        self.announce();
        let keep = self.loop_start.unwrap_or(self.at);
        let mut dropped = 0;
        while dropped < keep && !retired.is_full() {
            let buffer = self.buffers.pop_front().unwrap();
            let result = retired.push(Retired::Samples(buffer.samples));
            debug_assert!(result.is_ok());
            dropped += 1;
        }
        self.state
            .released
            .fetch_add(dropped as u64, Ordering::Release);
        self.at -= dropped;
        self.announced -= dropped;
        if let Some(start) = self.loop_start.as_mut() {
            *start -= dropped;
        }
    }
}

pub(crate) struct QueueVoice {
    reader: Reader,
    pub state: Arc<QueueState>,
    converter: Converter,
    frequency: u32,
    /// Source frames played, in 32.32 fixed point.
    phase: u64,
    paused: bool,
    /// The position a pause takes effect at: where the front end reported
    /// it, which may lie ahead of what was rendered.
    pause_at: Option<u64>,
    /// Nothing was ready to play when the position reached the frames read.
    starved: bool,
    /// Starved because every frame handed over was played.
    dry: bool,
    /// Hand-over time of the buffer that restarted a dry queue, until the
    /// next publication turns it into `lead_us`.
    restart_us: Option<u64>,
    /// How far the position runs ahead of the output: from a dry restart, it
    /// counts from the hand-over, as Windows counts frames taken by its
    /// engine, and moves on over what is settled to play next.
    lead_us: f64,
    gain: [f32; 2],
    target: [f32; 2],
    gain_frames: u32,
}
impl QueueVoice {
    pub fn new(
        frequency: u32,
        channels: u16,
        rate: u32,
        gain: [f32; 2],
    ) -> Result<(Box<Self>, QueueHandle), String> {
        if !(1..=8).contains(&channels) {
            return Err("invalid queue channel count".into());
        }
        let converter = Converter::new(frequency, rate)?;
        let (input_tx, input) = channel(QUEUE_BUFFERS);
        let (spare_tx, spare) = channel(1);
        let (outgrown_tx, outgrown) = channel(1);
        let state = Arc::new(QueueState::default());
        let voice = Box::new(Self {
            reader: Reader {
                input,
                buffers: VecDeque::with_capacity(READER_BUFFERS),
                spare,
                outgrown: outgrown_tx,
                state: state.clone(),
                channels: usize::from(channels),
                epoch: 0,
                at: 0,
                offset: 0,
                loop_start: None,
                loops: 0,
                read: 0,
                announced: 0,
                known: 0,
                done: VecDeque::with_capacity(PENDING_DONE),
            },
            state: state.clone(),
            converter,
            frequency,
            phase: 0,
            paused: false,
            pause_at: None,
            starved: true,
            dry: true,
            restart_us: None,
            lead_us: 0.0,
            gain,
            target: gain,
            gain_frames: 0,
        });
        let handle = QueueHandle {
            input: input_tx,
            state,
            epoch: 0,
            pushed: 0,
            spare: spare_tx,
            outgrown,
            capacity: (READER_BUFFERS, PENDING_DONE),
        };
        Ok((voice, handle))
    }
    pub(crate) fn frequency(&self) -> u32 {
        self.frequency
    }
    pub(crate) fn output_rate(&self) -> u32 {
        self.converter.rate
    }
    pub(crate) fn prepare(&mut self, rate: u32, reset: bool) -> Result<(), String> {
        if !self.converter.matches(self.frequency, rate) {
            let converter = Converter::new(self.frequency, rate)?;
            let _ = self.retune(self.frequency, converter);
        } else if reset {
            self.converter.reset();
        }
        Ok(())
    }
    pub(crate) fn retune(&mut self, frequency: u32, converter: Converter) -> Converter {
        self.frequency = frequency;
        std::mem::replace(&mut self.converter, converter)
    }
    pub fn set_gain(&mut self, gain: [f32; 2]) {
        self.target = gain;
        self.gain_frames = (self.converter.rate / 200).max(1);
    }
    /// Exit the current loop group at the end of the pass being played, if
    /// it began with one of the first `handed` buffers: a group handed after
    /// the break was asked for plays its passes.
    pub fn break_loop(&mut self, handed: u64) {
        let reader = &mut self.reader;
        if let Some(start) = reader.loop_start
            && reader.buffers[start].index < handed
        {
            reader.loops = 0;
        }
    }
    /// Pause once the position reaches `at`, or resume with `None`.
    pub fn pause(&mut self, at: Option<u64>) {
        self.paused = at.is_some_and(|at| self.phase >= at << 32);
        self.pause_at = at.filter(|_| !self.paused);
    }
    /// Discard everything queued before epoch `epoch` and start it at zero.
    pub fn flush(&mut self, epoch: u64) {
        let reader = &mut self.reader;
        let stale = reader
            .buffers
            .iter()
            .take_while(|buffer| buffer.epoch < epoch)
            .count();
        // Their completions will never be sent: those settled, and those of
        // buffers not yet settled.
        let settled = reader.done.len() + stale.saturating_sub(reader.announced);
        reader
            .state
            .settled
            .fetch_add(settled as u64, Ordering::Release);
        reader.epoch = epoch;
        // The discarded buffers stay ahead of the play order: retire lets go
        // of them as the retirement queue has room, a block at a time when
        // there are many, rather than freeing any here.
        reader.at = stale;
        reader.offset = 0;
        reader.loop_start = None;
        reader.loops = 0;
        reader.read = 0;
        reader.announced = stale;
        reader.known = 0;
        reader.done.clear();
        reader.pull();
        self.phase = 0;
        self.paused = false;
        self.pause_at = None;
        self.starved = true;
        self.dry = true;
        self.restart_us = None;
        self.converter.reset();
    }
    /// Playing with the position moving.
    pub(crate) fn advancing(&self) -> bool {
        !self.paused && !self.starved
    }
    pub fn active(&self) -> bool {
        !self.paused && (self.reader.ready() || self.phase < self.reader.read << 32)
    }
    /// Mix one block into `mix`, then publish the position it reached and
    /// send the completions it settled.
    pub(crate) fn mix(&mut self, source: u64, mix: &mut Mix) {
        let was_advancing = self.advancing();
        let start_phase_q32 = self.phase_q32();
        let frames = mix.output.len() / usize::from(mix.channels);
        let played = self.render(mix.output, mix.channels, mix.rate, mix.retired);
        self.publish(
            mix.pts,
            mix.step,
            frames,
            played,
            was_advancing,
            start_phase_q32,
        );
        let mut sent = false;
        self.completions(|epoch, tag, frames| {
            let success = mix.send(AudioEvent::Done {
                source,
                epoch,
                tag,
                frames,
            });
            sent |= success;
            success
        });
        if sent {
            mix.wake();
        }
    }
    /// Whether each block must visit it: a paused queue renders nothing,
    /// while a dry one still feeds its converter silence, and completions
    /// not sent owe a pass.
    pub(crate) fn needs_pass(&self) -> bool {
        !self.paused || self.unfinished()
    }
    /// Whether the mixer still owes this queue a pass: completions not sent.
    pub(crate) fn unfinished(&self) -> bool {
        !self.reader.done.is_empty()
    }
    pub(crate) fn phase_q32(&self) -> u64 {
        self.phase
    }
    /// Mix one block; returns the output frames the position moved over.
    pub fn render(
        &mut self,
        out: &mut [f32],
        channels: u16,
        rate: u32,
        retired: &mut Producer<Retired>,
    ) -> usize {
        let step = (u64::from(self.frequency) << 32) / u64::from(rate.max(1));
        if self.paused || rate != self.converter.rate || channels == 0 {
            // Paused, or waiting for a converter at the new output rate.
            self.starved |= !self.paused;
            return 0;
        }
        let native = rate == self.frequency;
        let restart_us = if self.dry {
            self.reader.next_handed_us()
        } else {
            None
        };
        let mut played = 0;
        self.starved = false;
        for output in out.chunks_exact_mut(usize::from(channels)) {
            if self.pause_at.is_some_and(|at| self.phase >= at << 32) {
                self.paused = true;
                self.pause_at = None;
                break;
            }
            let sample = if native {
                match self.reader.next() {
                    Some(sample) => sample,
                    None => {
                        self.starved = true;
                        self.dry = true;
                        break;
                    }
                }
            } else {
                let reader = &mut self.reader;
                self.converter.next(|| reader.next().unwrap_or([0.0; 2]))
            };
            if self.gain_frames != 0 {
                for (gain, target) in self.gain.iter_mut().zip(self.target) {
                    *gain += (target - *gain) / self.gain_frames as f32;
                }
                self.gain_frames -= 1;
            }
            if channels == 1 {
                output[0] += (sample[0] * self.gain[0] + sample[1] * self.gain[1]) * 0.5;
            } else {
                output[0] += sample[0] * self.gain[0];
                output[1] += sample[1] * self.gain[1];
            }
            // The position moves over what was read, up to its last frame.
            let read = self.reader.read << 32;
            if native {
                self.phase += step;
                played += 1;
            } else if self.phase < read {
                self.phase = (self.phase + step).min(read);
                played += 1;
            } else {
                self.starved = true;
                self.dry = true;
            }
        }
        if played != 0 && restart_us.is_some() {
            self.dry = false;
            self.restart_us = restart_us;
        }
        if let Some(mirror) = self.state.mirror.get() {
            let reader = &self.reader;
            let index = reader
                .buffers
                .get(reader.at)
                .map_or(reader.buffers.back().map_or(0, |b| b.index + 1), |b| {
                    b.index
                });
            mirror
                .cursor
                .store(index << 32 | reader.offset as u64, Ordering::Release);
            mirror.read.store(reader.read, Ordering::Release);
            let left = mirror
                .refreshed
                .load(Ordering::Relaxed)
                .saturating_sub(reader.read);
            mirror.feeder.observe(left as f64);
        }
        self.reader.retire(retired);
        played
    }
    /// Publish this block to the position map: `pts_us` and `step_us` time
    /// its output frames, of which the position moved over `played`.
    pub(crate) fn publish(
        &mut self,
        pts_us: f64,
        step_us: f64,
        frames: usize,
        played: usize,
        was_advancing: bool,
        start_phase_q32: u64,
    ) {
        let epoch = self.reader.epoch;
        if let Some(handed_us) = self.restart_us.take() {
            // Count from the hand-over, but never before the last stop.
            let stopped_us = self
                .state
                .map
                .last_end_ns(epoch)
                .map_or(0.0, |end_ns| end_ns as f64 / 1_000.0);
            self.lead_us = pts_us - (handed_us as f64).max(stopped_us).min(pts_us);
        }
        let pts_us = pts_us - self.lead_us;
        let start_ns = (pts_us * 1_000.0).round() as u64;
        let advancing = self.advancing();
        // A buffer may start and finish inside one block.
        let was_advancing = was_advancing || played > 0;
        let end_ns = if advancing {
            ((pts_us + frames as f64 * step_us) * 1_000.0).round() as u64
        } else if was_advancing {
            ((pts_us + played as f64 * step_us) * 1_000.0).round() as u64
        } else {
            self.state.map.last_end_ns(epoch).unwrap_or(start_ns)
        };
        let phase_q32 = if advancing {
            // Ahead of the output by `lead_us`, the position may pass the
            // frames rendered, but only over what is settled to play.
            let lead_q32 =
                (self.lead_us * f64::from(self.frequency) * 4_294_967_296.0 / 1_000_000.0) as u64;
            (self.phase + lead_q32).min(self.reader.settled() << 32)
        } else {
            self.phase
        };
        let anchor = Anchor {
            generation: epoch,
            publish_epoch: 1,
            start_ns,
            start_phase_q32,
            pts_ns: end_ns,
            phase_q32,
            frequency: self.frequency,
            playing: advancing,
        };
        let sequence = &self.state.sequence;
        sequence.fetch_add(1, Ordering::AcqRel);
        std::sync::atomic::fence(Ordering::Release);
        if was_advancing && !advancing {
            // Playing up to where it stopped, then stopped.
            self.state.map.extend(
                Anchor {
                    playing: true,
                    ..anchor
                },
                start_ns,
            );
            self.state.map.extend(
                Anchor {
                    start_phase_q32: anchor.phase_q32,
                    ..anchor
                },
                end_ns,
            );
        } else {
            self.state.map.extend(anchor, start_ns);
        }
        sequence.fetch_add(1, Ordering::Release);
    }
    /// Send the completions settled so far, each with the position at the
    /// end of its buffer. A full event queue keeps the rest for later.
    pub(crate) fn completions(&mut self, mut send: impl FnMut(u64, u64, u64) -> bool) {
        while let Some(&(end, tag)) = self.reader.done.front() {
            if !send(self.reader.epoch, tag, end) {
                return;
            }
            self.reader.done.pop_front();
            self.state.settled.fetch_add(1, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(first: u32, frames: u32) -> QueueBuffer {
        let samples = (first..first + frames)
            .flat_map(|frame| [frame as f32, frame as f32])
            .collect();
        QueueBuffer::new(samples, first.into(), false, false, 0, 0)
    }
    fn render(voice: &mut QueueVoice, retired: &mut Producer<Retired>, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames * 2];
        voice.render(&mut out, 2, 48_000, retired);
        out.chunks(2).map(|frame| frame[0]).collect()
    }

    #[test]
    fn a_loop_group_repeats_whole_and_completes_its_buffers_in_order_once() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        let mut begin = buffer(1, 3);
        begin.begin_loop = true;
        begin.loops = 3;
        let mut end = buffer(4, 2);
        end.end_loop = true;
        handle.push(begin).ok().unwrap();
        handle.push(end).ok().unwrap();
        handle.push(buffer(10, 2)).ok().unwrap();
        let out = render(&mut voice, &mut retired, 20);
        let expected: Vec<f32> = [1., 2., 3., 4., 5.]
            .repeat(3)
            .into_iter()
            .chain([10., 11.])
            .chain([0.0; 3])
            .collect();
        assert_eq!(out, expected);
        let mut done = Vec::new();
        voice.completions(|_, tag, end| {
            done.push((tag, end));
            true
        });
        assert_eq!(done, [(1, 15), (4, 15), (10, 17)]);
    }

    // spec: WINE-AUD-8
    #[test]
    fn a_loop_group_longer_than_the_mixer_first_holds_plays_whole() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, mut freed) = channel(1024);
        // Past both the buffers and the completions the mixer first holds.
        let headers = PENDING_DONE as u32 + 1;
        let mut out = Vec::new();
        for tag in 1..=headers {
            let mut header = buffer(tag, 1);
            header.begin_loop = tag == 1;
            header.loops = 2;
            header.end_loop = tag == headers;
            while let Err(back) = handle.push(header) {
                header = back;
                out.extend(render(&mut voice, &mut retired, 1));
            }
        }
        for _ in 0..16 {
            out.extend(render(&mut voice, &mut retired, 256));
            while freed.pop().is_some() {}
        }
        let played: Vec<f32> = out.into_iter().filter(|&s| s != 0.0).collect();
        let pass: Vec<f32> = (1..=headers).map(|tag| tag as f32).collect();
        assert_eq!(played, pass.repeat(2));
        let mut done = 0;
        voice.completions(|_, _, _| {
            done += 1;
            true
        });
        assert_eq!(done, headers);
    }

    // spec: WINE-AUD-8
    #[test]
    fn a_mirrored_queue_plays_refreshed_samples_and_asks_once_half_the_lead_is_left() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        let state = handle.state.clone();
        let mirror = state.mirror(crate::feed::Wake::None);
        let mut looped = buffer(1, 4);
        looped.begin_loop = true;
        looped.end_loop = true;
        looped.loops = u32::MAX;
        let samples = looped.samples.clone();
        handle.push(looped).ok().unwrap();
        // Nothing is refreshed yet: the first block asks.
        assert_eq!(render(&mut voice, &mut retired, 3), [1., 2., 3.]);
        assert!(mirror.take());
        assert_eq!(mirror.cursor(), (0, 3, 3));
        // The front end rewrites the samples in place, ahead of the reader
        // and across the loop's wrap.
        for (frame, value) in [(3, 40.), (0, 10.), (1, 20.)] {
            for channel in 0..2 {
                samples[frame * 2 + channel].store(f32::to_bits(value), Ordering::Relaxed);
            }
        }
        mirror.refreshed(3, 6);
        assert_eq!(render(&mut voice, &mut retired, 3), [40., 10., 20.]);
        assert_eq!(mirror.cursor(), (0, 2, 6));
        assert!(!mirror.take());
        render(&mut voice, &mut retired, 1);
        assert!(mirror.take());
    }

    #[test]
    fn a_loop_break_ends_the_group_after_the_pass_being_played() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        let mut looped = buffer(1, 4);
        looped.begin_loop = true;
        looped.end_loop = true;
        looped.loops = u32::MAX;
        handle.push(looped).ok().unwrap();
        handle.push(buffer(10, 1)).ok().unwrap();
        assert_eq!(
            render(&mut voice, &mut retired, 6),
            [1., 2., 3., 4., 1., 2.]
        );
        voice.break_loop(handle.pushed());
        assert_eq!(render(&mut voice, &mut retired, 4), [3., 4., 10., 0.]);
    }

    #[test]
    fn a_starved_queue_holds_its_position_and_plays_the_next_buffer_whole() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        handle.push(buffer(1, 2)).ok().unwrap();
        assert_eq!(render(&mut voice, &mut retired, 4), [1., 2., 0., 0.]);
        assert!(!voice.advancing());
        assert_eq!(voice.phase_q32() >> 32, 2);
        handle.push(buffer(3, 2)).ok().unwrap();
        assert_eq!(render(&mut voice, &mut retired, 3), [3., 4., 0.]);
        assert_eq!(voice.phase_q32() >> 32, 4);
    }

    #[test]
    fn a_resampled_queue_reaches_the_end_of_its_last_buffer() {
        // 8 kHz on 44.1 kHz: the per-frame step does not divide a frame.
        let (mut voice, mut handle) = QueueVoice::new(8_000, 2, 44_100, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        handle.push(buffer(1, 800)).ok().unwrap();
        let mut out = vec![0.0; 512 * 2];
        let mut done = Vec::new();
        for _ in 0..12 {
            voice.render(&mut out, 2, 44_100, &mut retired);
            voice.completions(|_, tag, _| {
                done.push(tag);
                true
            });
        }
        assert_eq!(voice.phase_q32() >> 32, 800);
        assert_eq!(done, [1]);
        assert!(!voice.active());
    }

    /// Renders and publishes one 10 ms chunk at 48 kHz presented at `pts`,
    /// returning the completions it sent as (tag, end position).
    fn chunk(voice: &mut QueueVoice, retired: &mut Producer<Retired>, pts: f64) -> Vec<(u64, u64)> {
        let step = 1_000_000.0 / 48_000.0;
        let (was, start) = (voice.advancing(), voice.phase_q32());
        let mut out = vec![0.0; 480 * 2];
        let played = voice.render(&mut out, 2, 48_000, retired);
        voice.publish(pts, step, 480, played, was, start);
        let mut done = Vec::new();
        voice.completions(|_, tag, end| {
            done.push((tag, end));
            true
        });
        done
    }

    #[test]
    fn a_dry_queue_counts_position_and_completion_from_the_hand_over() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        // 10 ms handed over at 1 ms; the mixer reaches it at 21 ms.
        let mut first = buffer(1, 480);
        first.handed_us = 1_000;
        handle.push(first).ok().unwrap();
        assert_eq!(chunk(&mut voice, &mut retired, 21_000.0), [(1, 480)]);
        assert!(chunk(&mut voice, &mut retired, 31_000.0).is_empty());
        assert_eq!(handle.frames(6_000), 240);
        assert_eq!(handle.frames(40_000), 480);
        // Dry until a buffer handed over at 50 ms reaches the mixer at 71 ms.
        let mut second = buffer(481, 480);
        second.handed_us = 50_000;
        handle.push(second).ok().unwrap();
        assert_eq!(chunk(&mut voice, &mut retired, 71_000.0), [(481, 960)]);
        chunk(&mut voice, &mut retired, 81_000.0);
        assert_eq!(handle.frames(50_000), 480);
        assert_eq!(handle.frames(55_000), 720);
        assert_eq!(handle.frames(90_000), 960);
    }

    #[test]
    fn a_buffer_shorter_than_a_block_plays_through_its_time() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        let mut first = buffer(1, 240);
        first.handed_us = 21_000;
        handle.push(first).ok().unwrap();
        chunk(&mut voice, &mut retired, 21_000.0);
        assert_eq!(handle.frames(21_000), 0);
        assert_eq!(handle.frames(23_500), 120);
        assert_eq!(handle.frames(30_000), 240);
    }

    #[test]
    fn the_position_runs_past_the_frames_rendered_over_what_is_settled() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        // 20 ms handed over at 1 ms: the first chunk renders half of it at
        // 21 ms, which the position shows from 1 ms.
        let mut first = buffer(1, 960);
        first.handed_us = 1_000;
        handle.push(first).ok().unwrap();
        chunk(&mut voice, &mut retired, 21_000.0);
        assert_eq!(voice.phase_q32() >> 32, 480);
        assert_eq!(handle.frames(15_000), 672);
        // Never past what was handed over.
        assert_eq!(handle.frames(30_000), 960);
    }

    #[test]
    fn a_pause_takes_effect_at_the_position_reported() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        let mut first = buffer(1, 1_920);
        first.handed_us = 1_000;
        handle.push(first).ok().unwrap();
        chunk(&mut voice, &mut retired, 21_000.0);
        // Paused at 15 ms, ahead of the 480 frames rendered.
        let at = handle.frames(15_000);
        assert_eq!(at, 672);
        voice.pause(Some(at));
        chunk(&mut voice, &mut retired, 31_000.0);
        assert!(!voice.advancing());
        assert_eq!(voice.phase_q32() >> 32, 672);
        assert_eq!(handle.frames(60_000), 672);
        // Resumed, it goes on from there.
        voice.pause(None);
        chunk(&mut voice, &mut retired, 41_000.0);
        assert_eq!(voice.phase_q32() >> 32, 1_152);
        // A pause behind what was rendered stops at once.
        voice.pause(Some(1_000));
        assert!(!voice.advancing());
        assert_eq!(voice.phase_q32() >> 32, 1_152);
    }

    #[test]
    fn completions_settle_before_the_mixer_reaches_them() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        let mut looped = buffer(1, 4);
        looped.begin_loop = true;
        looped.end_loop = true;
        looped.loops = 3;
        handle.push(buffer(100, 2)).ok().unwrap();
        handle.push(looped).ok().unwrap();
        handle.push(buffer(200, 2)).ok().unwrap();
        render(&mut voice, &mut retired, 1);
        let take = |voice: &mut QueueVoice| {
            let mut done = Vec::new();
            voice.completions(|_, tag, end| {
                done.push((tag, end));
                true
            });
            done
        };
        // The group has passes left: what follows it is not settled yet.
        assert_eq!(take(&mut voice), [(100, 2)]);
        // Its last pass settles it and what follows.
        render(&mut voice, &mut retired, 10);
        assert_eq!(take(&mut voice), [(1, 14), (200, 16)]);
    }

    #[test]
    fn a_flush_discards_what_was_queued_before_it() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, _drop) = channel(64);
        handle.push(buffer(1, 4)).ok().unwrap();
        assert_eq!(render(&mut voice, &mut retired, 2), [1., 2.]);
        handle.push(buffer(5, 2)).ok().unwrap();
        let epoch = handle.next_epoch();
        handle.push(buffer(20, 2)).ok().unwrap();
        // The new buffer waits until the mixer takes the reset.
        assert_eq!(render(&mut voice, &mut retired, 3), [3., 4., 5.]);
        assert_eq!(render(&mut voice, &mut retired, 2), [6., 0.]);
        voice.flush(epoch);
        assert_eq!(render(&mut voice, &mut retired, 3), [20., 21., 0.]);
        assert_eq!(voice.phase_q32() >> 32, 2);
    }

    #[test]
    fn a_flush_lets_go_of_more_buffers_than_the_retirement_queue_holds() {
        let (mut voice, mut handle) = QueueVoice::new(48_000, 2, 48_000, [1.0; 2]).unwrap();
        let (mut retired, mut freed) = channel(8);
        // A loop group the mixer holds whole, more than the queue takes.
        for tag in 1..=60 {
            let mut header = buffer(tag, 1);
            header.begin_loop = tag == 1;
            header.loops = 2;
            handle.push(header).ok().unwrap();
        }
        render(&mut voice, &mut retired, 1);
        let epoch = handle.next_epoch();
        handle.push(buffer(100, 2)).ok().unwrap();
        voice.flush(epoch);
        let mut out = Vec::new();
        for _ in 0..10 {
            out.extend(render(&mut voice, &mut retired, 2));
            while freed.pop().is_some() {}
        }
        assert_eq!(&out[..2], [100., 101.]);
        assert_eq!(handle.state.released.load(Ordering::Acquire), 61);
    }
}
