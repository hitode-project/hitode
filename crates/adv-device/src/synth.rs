//! A MIDI synthesizer rendering ahead of device time into a timed stream.
//! Native MIDI output and DirectMusic share it; each brings its own engine.
use crate::{
    AudioControl,
    midi::{MidiEvent, SAMPLE_RATE},
    mixer::PcmBlock,
};
use std::{cmp::Ordering, collections::BinaryHeap};

/// How far ahead of device time a synthesizer renders: host callback delay,
/// one callback burst, the 44.1 to 48 kHz converter's lookahead and 10 ms of
/// pump or execution slice jitter.
pub const LEAD_US: u64 = 80_000;
/// Frames in each block handed to the mixer.
pub const BLOCK_FRAMES: usize = 441;
/// A synthesizer this far behind device time starts again a lead ahead of it.
pub const MAX_CATCHUP_US: u64 = 200_000;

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
        self.events.push(Timed {
            at_us,
            seq: self.seq,
            group,
            event,
        });
        self.seq += 1;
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
        audio: &AudioControl,
        device_now: u64,
    ) -> Result<u64, String> {
        if let Some(block) = self.pending.take()
            && let Err(block) = audio.push_device_pcm(block)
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
            if let Err(block) = audio.push_device_pcm(block) {
                self.pending = Some(block);
                break;
            }
            if self.gain != Some(gain) {
                audio.set_stereo_gain(self.stream, gain);
                self.gain = Some(gain);
            }
        }
        // Events right at the frontier.
        self.apply_reached(engine)?;
        self.refresh_gain(gain, audio);
        Ok(rendered)
    }
    /// Hands a gain to the mixer now.
    pub fn set_gain(&mut self, gain: [f32; 2], audio: &AudioControl) {
        audio.set_stereo_gain(self.stream, gain);
        self.gain = Some(gain);
    }
    /// Hands a changed gain to the mixer once the stream has sounded.
    pub fn refresh_gain(&mut self, gain: [f32; 2], audio: &AudioControl) {
        if self.gain.is_some_and(|pushed| pushed != gain) {
            audio.set_stereo_gain(self.stream, gain);
            self.gain = Some(gain);
        }
    }
}
