//! A MIDI synthesizer rendering ahead of device time into a timed stream.
//! Native MIDI output and DirectMusic share it; each brings its own engine.
use crate::{
    AudioControl,
    actor::StreamSink,
    midi::{MidiEvent, SAMPLE_RATE},
    mixer::PcmBlock,
};
use adv_sync::WakeEvent;
use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering::AcqRel},
    },
};

/// How far ahead of device time a synthesizer renders: host callback delay,
/// one callback burst, the 44.1 to 48 kHz converter's lookahead and 10 ms of
/// pump or execution slice jitter.
pub const LEAD_US: u64 = 80_000;
/// Frames in each block handed to the mixer.
pub const BLOCK_FRAMES: usize = 441;
/// A synthesizer this far behind device time starts again a lead ahead of it.
pub const MAX_CATCHUP_US: u64 = 200_000;
/// The lead below which the mixer wakes a synthesizer rendering off the
/// execution thread, which renders back up to `LEAD_US`.
pub const LOW_WATER_US: u64 = LEAD_US / 2;

/// Where a producer hands its blocks and gain.
pub trait Output {
    /// Hand a block at device time `handed_us`; a full queue returns it.
    fn push(&mut self, block: PcmBlock, handed_us: u64) -> Result<(), PcmBlock>;
    fn set_gain(&mut self, stream: u64, gain: [f32; 2]);
}
impl Output for &AudioControl {
    fn push(&mut self, block: PcmBlock, _handed_us: u64) -> Result<(), PcmBlock> {
        self.push_device_pcm(block)
    }
    fn set_gain(&mut self, stream: u64, gain: [f32; 2]) {
        self.set_stereo_gain(stream, gain);
    }
}
impl Output for StreamSink {
    fn push(&mut self, block: PcmBlock, handed_us: u64) -> Result<(), PcmBlock> {
        StreamSink::push(self, block, handed_us)
    }
    fn set_gain(&mut self, _stream: u64, gain: [f32; 2]) {
        StreamSink::set_gain(self, gain);
    }
}

/// The sound generator behind a producer.
pub trait Engine {
    fn event(&mut self, group: u32, event: MidiEvent) -> Result<(), String>;
    /// Writes `frames` interleaved stereo frames into `out`, replacing it.
    fn render(&mut self, frames: usize, out: &mut Vec<f32>);
    /// The gain the mixer applies to the stream.
    fn gain(&self) -> [f32; 2];
}

#[derive(Clone, Copy)]
struct Timed {
    at_us: u64,
    seq: u64,
    group: u32,
    /// Who may retract it, and by what key; 0 for nobody.
    owner: u32,
    key: u64,
    event: MidiEvent,
}
impl PartialEq for Timed {
    fn eq(&self, other: &Self) -> bool {
        self.at_us == other.at_us && self.seq == other.seq
    }
}
impl Eq for Timed {}
impl PartialOrd for Timed {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Timed {
    // The earliest event, then the first queued, is the heap's greatest.
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .at_us
            .cmp(&self.at_us)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Events stamped with device time, applied at their frame as the stream
/// renders. The stream's frames count from an origin a lead ahead of the
/// device time it started at.
pub struct Producer {
    stream: u64,
    origin_us: u64,
    frames: u64,
    events: BinaryHeap<Timed>,
    seq: u64,
    pending: Option<PcmBlock>,
    gain: Option<[f32; 2]>,
    scratch: Vec<f32>,
}

impl Producer {
    pub fn new(stream: u64) -> Self {
        Self {
            stream,
            origin_us: 0,
            frames: 0,
            events: BinaryHeap::new(),
            seq: 0,
            pending: None,
            gain: None,
            scratch: Vec::new(),
        }
    }
    /// Renders from `device_now` on, a lead ahead. Queued events stay.
    pub fn start(&mut self, device_now: u64) {
        self.origin_us = device_now + LEAD_US;
        self.frames = 0;
        self.pending = None;
        self.gain = None;
    }
    /// Drops queued events and the block the mixer had no room for.
    pub fn clear(&mut self) {
        self.events.clear();
        self.pending = None;
        self.gain = None;
    }
    /// Queues an event for device time `at_us`; it sounds a lead later.
    pub fn event(&mut self, at_us: u64, group: u32, event: MidiEvent) {
        self.keyed(at_us, group, 0, 0, event);
    }
    /// Queues an event `owner` (not 0) may retract while its key is after a
    /// retraction's.
    pub fn keyed(&mut self, at_us: u64, group: u32, owner: u32, key: u64, event: MidiEvent) {
        self.events.push(Timed {
            at_us,
            seq: self.seq,
            group,
            owner,
            key,
            event,
        });
        self.seq += 1;
    }
    /// Drops `owner`'s queued events keyed after `after`. An event sounds a
    /// lead after its device time, so one still ahead of device time has not.
    pub fn retract(&mut self, owner: u32, after: u64) {
        self.events
            .retain(|event| event.owner != owner || event.key <= after);
    }
    /// Applies the events due by `device_now` without rendering them.
    pub fn apply_due(&mut self, engine: &mut impl Engine, device_now: u64) -> Result<(), String> {
        while let Some(event) = self.events.peek()
            && event.at_us <= device_now
        {
            let event = self.events.pop().unwrap();
            engine.event(event.group, event.event)?;
        }
        Ok(())
    }
    fn frame(&self, at_us: u64) -> u64 {
        (at_us + LEAD_US).saturating_sub(self.origin_us) * u64::from(SAMPLE_RATE) / 1_000_000
    }
    /// Applies the events whose frame the stream has reached.
    fn apply_reached(&mut self, engine: &mut impl Engine) -> Result<Option<u64>, String> {
        while let Some(event) = self.events.peek() {
            let frame = self.frame(event.at_us);
            if frame > self.frames {
                return Ok(Some(frame));
            }
            let event = self.events.pop().unwrap();
            engine.event(event.group, event.event)?;
        }
        Ok(None)
    }
    /// Renders through a lead past `device_now` and hands the blocks to the
    /// mixer; returns the frames rendered.
    pub fn render(
        &mut self,
        engine: &mut impl Engine,
        out: &mut impl Output,
        device_now: u64,
    ) -> Result<u64, String> {
        if let Some(block) = self.pending.take()
            && let Err(block) = out.push(block, device_now)
        {
            self.pending = Some(block);
            return Ok(0);
        }
        let frontier = self.origin_us + self.frames * 1_000_000 / u64::from(SAMPLE_RATE);
        if frontier + MAX_CATCHUP_US < device_now {
            self.apply_due(engine, device_now)?;
            self.origin_us = device_now + LEAD_US;
            self.frames = 0;
        }
        let end = (device_now + LEAD_US).saturating_sub(self.origin_us) * u64::from(SAMPLE_RATE)
            / 1_000_000;
        let gain = engine.gain();
        let mut rendered = 0;
        while self.frames < end {
            let start = self.frames;
            let block_end = (start + BLOCK_FRAMES as u64).min(end);
            let mut samples = Vec::with_capacity((block_end - start) as usize * 2);
            while self.frames < block_end {
                let next = self.apply_reached(engine)?;
                let until = next.map_or(block_end, |frame| frame.min(block_end));
                let frames = (until - self.frames) as usize;
                engine.render(frames, &mut self.scratch);
                samples.extend_from_slice(&self.scratch);
                self.frames = until;
                rendered += frames as u64;
            }
            let block = PcmBlock {
                stream_id: self.stream,
                guest_pts_us: self.origin_us + start * 1_000_000 / u64::from(SAMPLE_RATE),
                sample_rate: SAMPLE_RATE,
                channels: 2,
                samples,
            };
            if let Err(block) = out.push(block, device_now) {
                self.pending = Some(block);
                break;
            }
            if self.gain != Some(gain) {
                out.set_gain(self.stream, gain);
                self.gain = Some(gain);
            }
        }
        // Events right at the frontier.
        self.apply_reached(engine)?;
        self.refresh_gain(gain, out);
        Ok(rendered)
    }
    /// Hands a gain to the mixer now.
    pub fn set_gain(&mut self, gain: [f32; 2], out: &mut impl Output) {
        out.set_gain(self.stream, gain);
        self.gain = Some(gain);
    }
    /// Hands a changed gain to the mixer once the stream has sounded.
    pub fn refresh_gain(&mut self, gain: [f32; 2], out: &mut impl Output) {
        if self.gain.is_some_and(|pushed| pushed != gain) {
            out.set_gain(self.stream, gain);
            self.gain = Some(gain);
        }
    }
}

/// A synthesizer's producer and engine, rendered by the execution thread or,
/// while a device renders, on the mixer's low water by its stream's feeder.
/// Callers lock it to queue events or change the engine.
pub struct Core<E> {
    pub producer: Producer,
    pub engine: E,
    sink: Option<StreamSink>,
    /// Whether its stream's feeder lists it.
    listed: bool,
    /// Frames rendered for the mixer.
    pub rendered: u64,
    /// An engine error off the execution thread, for its next pump.
    error: Option<String>,
}
pub type Shared<E> = Arc<Mutex<Core<E>>>;

impl<E: Engine + Send + 'static> Core<E> {
    pub fn new(stream: u64, engine: E) -> Shared<E> {
        Arc::new(Mutex::new(Self {
            producer: Producer::new(stream),
            engine,
            sink: None,
            listed: false,
            rendered: 0,
            error: None,
        }))
    }
    /// Hand a gain now, through the stream's sink once it has one.
    pub fn set_gain(&mut self, gain: [f32; 2], audio: &AudioControl) {
        match &mut self.sink {
            Some(sink) => self.producer.set_gain(gain, sink),
            None => self.producer.set_gain(gain, &mut &*audio),
        }
    }
    /// Hand a changed gain once the stream has sounded.
    pub fn refresh_gain(&mut self, gain: [f32; 2], audio: &AudioControl) {
        match &mut self.sink {
            Some(sink) => self.producer.refresh_gain(gain, sink),
            None => self.producer.refresh_gain(gain, &mut &*audio),
        }
    }
    /// Forget the stream's lane, as when it is removed.
    pub fn detach(&mut self) {
        self.sink = None;
        self.error = None;
    }
}

/// On the execution thread: render through a lead past `device_now` unless
/// a device renders and the stream's feeder does; whether the execution
/// thread renders it, and so pumps it again. A device that stops wakes the
/// execution thread to take over. The first block creates the stream, whose
/// lane then goes to the feeder.
pub fn pump<E: Engine + Send + 'static>(
    core: &Shared<E>,
    audio: &AudioControl,
    device_now: u64,
) -> Result<bool, String> {
    let mut guard = core.lock().unwrap();
    let Core {
        producer,
        engine,
        sink,
        listed,
        rendered,
        error,
    } = &mut *guard;
    if let Some(error) = error.take() {
        return Err(error);
    }
    if let Some(sink) = sink {
        if sink.device_now().is_some() && audio.stream().shared.feeds.driven() {
            return Ok(false);
        }
        *rendered += producer.render(engine, sink, device_now)?;
        return Ok(true);
    }
    *rendered += producer.render(engine, &mut &*audio, device_now)?;
    if let Some(detached) = audio.detach_stream(producer.stream, LOW_WATER_US as f64) {
        *sink = Some(detached);
        if !std::mem::replace(listed, true) {
            drop(guard);
            audio
                .stream()
                .shared
                .feeds
                .register(Arc::downgrade(core) as Weak<dyn Fed>);
        }
    }
    Ok(true)
}

/// Something its stream's feeder renders when the mixer finds it hungry.
pub(crate) trait Fed: Send + Sync {
    fn feed(&self);
}
impl<E: Engine + Send> Fed for Mutex<Core<E>> {
    fn feed(&self) {
        let mut guard = self.lock().unwrap();
        let Core {
            producer,
            engine,
            sink,
            rendered,
            error,
            ..
        } = &mut *guard;
        let Some(sink) = sink else {
            return;
        };
        if error.is_some() || !sink.feeder.take() {
            return;
        }
        if let Some(now) = sink.device_now() {
            match producer.render(engine, sink, now) {
                Ok(frames) => *rendered += frames,
                Err(failed) => {
                    *error = Some(failed);
                    // The execution thread reports it at its next pump.
                    sink.wake();
                }
            }
        }
    }
}

/// What wakes a stream's producer off the execution thread: the mixer marks
/// it hungry once its lead falls below the low water, and signals.
pub(crate) struct Feeder {
    low_us: f64,
    hungry: AtomicBool,
    wake: WakeEvent,
}
impl Feeder {
    pub(crate) fn new(low_us: f64, wake: WakeEvent) -> Self {
        Self {
            low_us,
            hungry: AtomicBool::new(false),
            wake,
        }
    }
    /// On the audio callback: signal once until the producer has rendered.
    pub(crate) fn observe(&self, lead_us: f64) {
        if lead_us < self.low_us && !self.hungry.swap(true, AcqRel) {
            self.wake.notify();
        }
    }
    fn take(&self) -> bool {
        self.hungry.swap(false, AcqRel)
    }
}

/// The producers an audio stream feeds off the execution thread, on its
/// synthesizer thread or, under a simulated device, after each callback.
pub(crate) struct Feeds {
    wake: OnceLock<WakeEvent>,
    fed: Mutex<Vec<Weak<dyn Fed>>>,
    /// Whether any producer registered, read without the lock.
    any: AtomicBool,
    driven: OnceLock<()>,
}
impl Feeds {
    pub(crate) fn new() -> Self {
        Self {
            wake: OnceLock::new(),
            fed: Mutex::new(Vec::new()),
            any: AtomicBool::new(false),
            driven: OnceLock::new(),
        }
    }
    pub(crate) fn wake(&self) -> WakeEvent {
        self.wake
            .get_or_init(|| WakeEvent::new().expect("synthesizer wake"))
            .clone()
    }
    fn driven(&self) -> bool {
        self.driven.get().is_some()
    }
    fn register(&self, fed: Weak<dyn Fed>) {
        self.fed.lock().unwrap().push(fed);
        self.any.store(true, std::sync::atomic::Ordering::Release);
    }
    /// Render every hungry producer.
    pub(crate) fn feed(&self) {
        if !self.any.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let fed: Vec<Arc<dyn Fed>> = {
            let mut list = self.fed.lock().unwrap();
            list.retain(|fed| fed.strong_count() > 0);
            list.iter().filter_map(Weak::upgrade).collect()
        };
        for fed in fed {
            fed.feed();
        }
    }
}

impl Drop for Feeds {
    fn drop(&mut self) {
        if let Some(wake) = self.wake.get() {
            wake.notify();
        }
    }
}

impl crate::AudioStream {
    /// Feed this stream's synthesizers on their own thread, for a real device.
    #[cfg(feature = "device")]
    pub(crate) fn feed_on_thread(&self) {
        if self.shared.feeds.driven.set(()).is_err() {
            return;
        }
        let shared = Arc::downgrade(&self.shared);
        let wake = self.shared.feeds.wake();
        std::thread::Builder::new()
            .name("adv-synth".into())
            .spawn(move || {
                #[cfg(target_vendor = "apple")]
                // SAFETY: sets the QoS of this synthesizer thread only.
                unsafe {
                    unsafe extern "C" {
                        fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
                    }
                    pthread_set_qos_class_self_np(0x21, 0);
                }
                loop {
                    let _ = wake.wait(None);
                    // The stream's end wakes this thread to exit.
                    let Some(shared) = shared.upgrade() else {
                        break;
                    };
                    shared.feeds.feed();
                }
            })
            .expect("synthesizer thread");
    }
    /// Feed this stream's synthesizers after each simulated callback.
    #[cfg(feature = "test-support")]
    pub(crate) fn feed_after_callbacks(&self) {
        let _ = self.shared.feeds.driven.set(());
    }
    /// Render the hungry synthesizers now, as a simulated device does.
    #[cfg(feature = "test-support")]
    pub(crate) fn feed_now(&self) {
        self.shared.feeds.feed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retract_drops_only_the_owners_events_keyed_after() {
        let mut producer = Producer::new(1);
        producer.event(10, 0, MidiEvent::Silence);
        producer.keyed(20, 0, 7, 100, MidiEvent::Silence);
        producer.keyed(30, 0, 7, 200, MidiEvent::Silence);
        producer.keyed(40, 0, 8, 300, MidiEvent::Silence);
        producer.retract(7, 100);
        let mut left: Vec<u64> = producer.events.iter().map(|event| event.at_us).collect();
        left.sort_unstable();
        assert_eq!(left, [10, 20, 40]);
    }
}
