//! Bounded owned PCM source for host decoders and movies. Buffers are retired to
//! the execution thread; their allocation and destruction never run in a callback.
use crate::lane::{ITEMS, Lane, Sender, lane};
use crate::{
    actor::{Mix, Retired, SourceState},
    mixer::PcmBlock,
    resample::Converter,
};
use adv_sync::spsc::Producer;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// What the front end hands a timed stream through its own SPSC, in order.
pub(crate) enum OwnedItem {
    /// A block and the device time it was handed over.
    Pcm(PcmBlock, u64),
    Pause(bool),
    /// A new source rate and its converter.
    Retune(u32, Converter),
    End,
    /// What wakes the producer that renders it off the execution thread.
    Feed(Arc<crate::feed::Feeder>),
}

const EPS: f64 = 0.000001;

// Keep timeline precision separately from the public integer guest timestamp.
// Overlap only changes this view; callback code never shifts or destroys PCM.
struct Queued {
    pcm: PcmBlock,
    pts: f64,
    first_frame: usize,
}
impl Queued {
    fn frames(&self) -> usize {
        self.pcm.samples.len() / usize::from(self.pcm.channels) - self.first_frame
    }
    fn end(&self) -> f64 {
        self.pts + self.frames() as f64 * 1_000_000.0 / f64::from(self.pcm.sample_rate)
    }
}
pub(crate) struct OwnedVoice {
    pub lead: crate::actor::Lead,
    input: Lane<OwnedItem>,
    queue: VecDeque<Queued>,
    pub state: Arc<SourceState>,
    converter: Converter,
    frequency: u32,
    read_pts: f64,
    initialized: bool,
    pub paused: bool,
    paused_at: Option<f64>,
    pub ended: bool,
    gain: [f32; 2],
    target: [f32; 2],
    gain_frames: u32,
    first_pts: Option<f64>,
    timeline_end: f64,
    rendered_until: f64,
    feeder: Option<Arc<crate::feed::Feeder>>,
}
impl OwnedVoice {
    pub fn new(
        state: Arc<SourceState>,
        rate: u32,
        block: PcmBlock,
    ) -> Result<(Box<Self>, Sender<OwnedItem>), (String, PcmBlock)> {
        let frequency = block.sample_rate;
        let converter = match Converter::new(frequency, rate) {
            Ok(converter) => converter,
            Err(error) => return Err((error, block)),
        };
        let mut queue = VecDeque::with_capacity(128);
        let first_pts = Some(block.guest_pts_us as f64);
        let queued = Queued {
            pts: block.guest_pts_us as f64,
            first_frame: 0,
            pcm: block,
        };
        let timeline_end = queued.end();
        queue.push_back(queued);
        let (producer, input) = lane(ITEMS);
        let voice = Box::new(Self {
            lead: Default::default(),
            input,
            queue,
            state,
            converter,
            frequency,
            read_pts: 0.0,
            initialized: false,
            paused: false,
            paused_at: None,
            ended: false,
            gain: [1.0; 2],
            target: [1.0; 2],
            gain_frames: 0,
            first_pts,
            timeline_end,
            rendered_until: 0.0,
            feeder: None,
        });
        Ok((voice, producer))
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
            self.initialized = false;
            self.converter.reset();
        }
        Ok(())
    }
    pub fn retune(&mut self, frequency: u32, converter: Converter) -> Converter {
        self.frequency = frequency;
        self.initialized = false;
        std::mem::replace(&mut self.converter, converter)
    }
    /// Apply at engine time `now`, in order, the items handed over before
    /// the `through`-th whose earlier commands are among the `commands`
    /// taken; returns the items taken.
    pub(crate) fn take(
        &mut self,
        now: f64,
        retired: &mut Producer<Retired>,
        ends: &AtomicU64,
        through: u64,
        commands: u64,
    ) -> u64 {
        let mut taken = 0;
        while !retired.is_full()
            && let Some(item) = self.input.next(through, commands)
        {
            taken += 1;
            self.apply(item, now, retired, ends);
        }
        taken
    }
    /// Take one item, from the lane or sent as a command when it was full.
    pub(crate) fn apply(
        &mut self,
        item: OwnedItem,
        now: f64,
        retired: &mut Producer<Retired>,
        ends: &AtomicU64,
    ) {
        match item {
            OwnedItem::Pcm(block, refill_us) => match self.push(block) {
                Ok(()) => self.lead.refill(refill_us),
                Err(block) => {
                    self.return_credit(&block);
                    let result = retired.push(Retired::Pcm(block));
                    debug_assert!(result.is_ok());
                }
            },
            OwnedItem::Pause(paused) => self.pause(paused, now),
            OwnedItem::Retune(frequency, converter) => {
                let old = self.retune(frequency, converter);
                let result = retired.push(Retired::Converter(old));
                debug_assert!(result.is_ok());
            }
            OwnedItem::End => {
                self.ended = true;
                ends.fetch_add(1, Ordering::Relaxed);
            }
            OwnedItem::Feed(feeder) => self.feeder = Some(feeder),
        }
    }
    /// Mix one block into `mix`.
    pub(crate) fn mix(&mut self, mix: &mut Mix) {
        let missed = self.render(
            mix.output,
            mix.rate,
            mix.channels,
            mix.pts,
            mix.retired,
            mix.missing,
        );
        mix.missed(missed);
    }
    /// Whether each block must visit it: a running stream reads by time and
    /// an ended one may be revived, while a paused one renders nothing; what
    /// it was handed and has not taken owes a pass.
    pub(crate) fn needs_pass(&self) -> bool {
        !self.paused || self.input.pending()
    }
    /// On the execution thread, free what was handed over and never taken;
    /// returns the items freed.
    pub(crate) fn discard_input(&mut self) -> u64 {
        self.input.discard()
    }
    fn push(&mut self, block: PcmBlock) -> Result<(), PcmBlock> {
        if self.queue.len() == self.queue.capacity() {
            return Err(block);
        }
        let mut pts = block.guest_pts_us as f64;
        let mut first_frame = 0;
        // Host media decoders commonly expose millisecond PTS, and a stream's
        // clock may drift from the device's within its anchor's bound: splice
        // without accumulating either. Larger overlaps keep only the unqueued
        // suffix.
        if (pts - self.timeline_end).abs() <= crate::clock::DRIFT_US as f64 {
            pts = self.timeline_end;
        } else if pts < self.timeline_end {
            first_frame = ((self.timeline_end - pts) * f64::from(block.sample_rate) / 1_000_000.0)
                .round() as usize;
            if first_frame >= block.samples.len() / usize::from(block.channels) {
                return Err(block);
            }
            pts = self.timeline_end;
        }
        self.first_pts.get_or_insert(pts);
        self.ended = false;
        let queued = Queued {
            pcm: block,
            pts,
            first_frame,
        };
        self.timeline_end = queued.end();
        self.queue.push_back(queued);
        Ok(())
    }
    pub fn lead_us(&self) -> Option<f64> {
        // queued_us retains whole-block credit until retirement and includes
        // in-flight commands. Only the unplayed, accepted suffix is usable lead.
        (!self.ended && !self.paused).then(|| {
            self.queue
                .iter()
                .map(|b| (b.end() - b.pts.max(self.rendered_until)).max(0.0))
                .sum()
        })
    }
    /// Wake its producer once its lead falls below the low water.
    pub(crate) fn feed(&self, lead_us: Option<f64>) {
        if let (Some(feeder), Some(lead)) = (&self.feeder, lead_us) {
            feeder.observe(lead);
        }
    }
    pub fn set_gain(&mut self, gain: [f32; 2]) {
        self.target = gain;
        self.gain_frames = (self.converter.rate / 200).max(1);
    }
    pub fn active(&self) -> bool {
        !self.paused
            && self.first_pts.is_some()
            && (!self.queue.is_empty()
                || !self.ended
                || self.rendered_until
                    < self.timeline_end
                        + f64::from(self.converter.tail_frames()) * 1_000_000.0
                            / f64::from(self.converter.rate))
    }
    pub fn shift_timeline(&mut self, delta: f64) {
        for block in &mut self.queue {
            block.pts += delta;
        }
        if let Some(first) = self.first_pts.as_mut() {
            *first += delta;
        }
        self.timeline_end += delta;
        self.rendered_until += delta;
        self.read_pts += delta;
        if let Some(at) = self.paused_at.as_mut() {
            *at += delta;
        }
    }
    pub fn pause(&mut self, paused: bool, now: f64) {
        if paused && !self.paused {
            self.paused_at = Some(now);
        } else if !paused && let Some(at) = self.paused_at.take() {
            self.shift_timeline((now - at).max(0.0));
        }
        self.paused = paused;
    }
    pub(crate) fn return_credit(&self, block: &PcmBlock) {
        self.state
            .queued_us
            .fetch_sub(Self::duration(block), Ordering::Relaxed);
        self.state.queued_blocks.fetch_sub(1, Ordering::Release);
    }
    fn read_block(block: &Queued, pts: f64) -> [f32; 2] {
        // Match the half-open `[block.pts, block.end())` selection at `pts + EPS`
        // with floor indexing so fractional phase offsets never duplicate the
        // tail frame of one block and skip the head frame of the next.
        let frame = (((pts + EPS - block.pts).max(0.0) * f64::from(block.pcm.sample_rate)
            / 1_000_000.0) as usize)
            .min(block.frames() - 1)
            + block.first_frame;
        let channels = usize::from(block.pcm.channels);
        let at = frame * channels;
        let sample = |channel: usize| {
            let value = block.pcm.samples[at + channel.min(channels - 1)];
            if value.is_finite() { value } else { 0.0 }
        };
        [sample(0), sample(1)]
    }
    pub fn duration(block: &PcmBlock) -> u64 {
        block.samples.len() as u64 / u64::from(block.channels) * 1_000_000
            / u64::from(block.sample_rate)
    }
    pub fn render(
        &mut self,
        out: &mut [f32],
        rate: u32,
        channels: u16,
        pts: f64,
        retired: &mut Producer<Retired>,
        missing: &mut [u64],
    ) -> u64 {
        if self.paused || rate != self.converter.rate {
            return 0;
        }
        if rate == self.frequency {
            return self.render_native(out, channels, pts, retired, missing);
        }
        if !self.initialized {
            self.read_pts = pts;
            self.initialized = true;
        }
        let inv_rate = 1_000_000.0 / f64::from(rate);
        let inv_freq = 1_000_000.0 / f64::from(self.frequency);
        let mut cover_idx = 0usize;
        let mut read_idx = 0usize;
        let mut missing_frames = 0;
        for (index, output) in out.chunks_exact_mut(usize::from(channels)).enumerate() {
            let time = pts + index as f64 * inv_rate;
            // Sinc input prefetch may pass an entire block before its output
            // interval is presented. Retire only after presentation passes it;
            // otherwise coverage metrics would report legitimate history missing.
            while self
                .queue
                .front()
                .is_some_and(|block| block.end() <= time + EPS)
                && !retired.is_full()
            {
                let block = self.queue.pop_front().unwrap().pcm;
                self.return_credit(&block);
                let result = retired.push(Retired::Pcm(block));
                debug_assert!(result.is_ok());
                cover_idx = cover_idx.saturating_sub(1);
                read_idx = read_idx.saturating_sub(1);
            }
            while cover_idx < self.queue.len() && self.queue[cover_idx].end() <= time + EPS {
                cover_idx += 1;
            }
            let covered = self
                .queue
                .get(cover_idx)
                .is_some_and(|block| time + EPS >= block.pts && time + EPS < block.end());
            if !covered
                && self.first_pts.is_some_and(|first| time + EPS >= first)
                && (!self.ended || time + EPS < self.timeline_end)
            {
                missing_frames += 1;
                missing[index / 64] |= 1 << (index % 64);
            }
            let sample = self.converter.next(|| {
                while read_idx < self.queue.len()
                    && self.queue[read_idx].end() <= self.read_pts + EPS
                {
                    read_idx += 1;
                }
                let sample = match self.queue.get(read_idx) {
                    Some(block)
                        if self.read_pts + EPS >= block.pts
                            && self.read_pts + EPS < block.end() =>
                    {
                        Self::read_block(block, self.read_pts)
                    }
                    _ => [0.0; 2],
                };
                self.read_pts += inv_freq;
                sample
            });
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
        }
        self.rendered_until = pts + out.len() as f64 / f64::from(channels) * inv_rate;
        missing_frames
    }
    fn render_native(
        &mut self,
        out: &mut [f32],
        channels: u16,
        pts: f64,
        retired: &mut Producer<Retired>,
        missing: &mut [u64],
    ) -> u64 {
        let ch = usize::from(channels);
        if self.paused || ch == 0 {
            return 0;
        }
        let frames = out.len() / ch;
        if frames == 0 {
            return 0;
        }
        let step_us = 1_000_000.0 / f64::from(self.frequency);
        let mut block_idx = 0;
        let mut missing_frames = 0;
        for (index, output) in out.chunks_exact_mut(ch).enumerate() {
            let time = pts + index as f64 * step_us;
            while block_idx < self.queue.len() && self.queue[block_idx].end() <= time + EPS {
                block_idx += 1;
            }
            let sample = match self.queue.get(block_idx) {
                Some(block) if time + EPS >= block.pts && time + EPS < block.end() => {
                    Self::read_block(block, time)
                }
                _ => {
                    if self.first_pts.is_some_and(|first| time + EPS >= first)
                        && (!self.ended || time + EPS < self.timeline_end)
                    {
                        missing_frames += 1;
                        missing[index / 64] |= 1 << (index % 64);
                    }
                    [0.0; 2]
                }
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
        }
        let last_time = pts + (frames - 1) as f64 * step_us;
        while self
            .queue
            .front()
            .is_some_and(|block| block.end() <= last_time + EPS)
            && !retired.is_full()
        {
            let block = self.queue.pop_front().unwrap().pcm;
            self.return_credit(&block);
            let result = retired.push(Retired::Pcm(block));
            debug_assert!(result.is_ok());
        }
        self.rendered_until = pts + frames as f64 * step_us;
        self.read_pts = self.rendered_until;
        self.initialized = true;
        missing_frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_sync::spsc::channel;

    // spec: DEV-AUDIO-5
    #[test]
    fn o1_block_tracking_matches_linear_scan_with_gaps_and_backpressure() {
        let state = Arc::new(SourceState::default());
        let block = |idx: u64, pts_us: u64| PcmBlock {
            stream_id: 1,
            guest_pts_us: pts_us,
            sample_rate: 22_050,
            channels: 2,
            samples: (0..220 * 2)
                .map(|i| (((idx as usize * 31 + i) % 100) as f32 - 50.0) / 100.0)
                .collect(),
        };
        let block_us = 220 * 1_000_000 / 22_050; // ~9977 us
        let (mut voice, _input) = OwnedVoice::new(state, 48_000, block(0, 0))
            .ok()
            .expect("initial voice");
        // Push 16 blocks with an intentional gap after block 4.
        let mut cursor_us = block_us;
        for i in 1..16u64 {
            if i == 5 {
                cursor_us += 25_000; // 25 ms gap
            }
            assert!(voice.push(block(i, cursor_us)).is_ok());
            cursor_us += block_us;
        }
        // Snapshot the exact block timeline before rendering to compute reference coverage.
        let spans: Vec<(f64, f64)> = voice.queue.iter().map(|b| (b.pts, b.end())).collect();
        // Use a tiny retired channel (capacity 4) so backpressure leaves retired blocks
        // at the front of the queue during render.
        let (mut retired_tx, mut retired_rx) = channel(4);
        let mut total_missing = 0u64;
        let mut expected_missing = 0u64;
        let mut nonzero = 0usize;
        for chunk in 0..40u64 {
            let pts = chunk as f64 * 256.0 * 1_000_000.0 / 48_000.0;
            let mut out = [0.0f32; 256 * 2];
            let mut missing = [0u64; 4];
            let missed = voice.render(&mut out, 48_000, 2, pts, &mut retired_tx, &mut missing);
            total_missing += missed;
            nonzero += out.iter().filter(|&&s| s.abs() > 1e-6).count();
            for frame in 0..256 {
                let t = pts + frame as f64 * 1_000_000.0 / 48_000.0;
                let linear_covered = spans
                    .iter()
                    .any(|&(start, end)| t + EPS >= start && t + EPS < end);
                let bit = (missing[frame / 64] >> (frame % 64)) & 1 != 0;
                assert_eq!(bit, !linear_covered, "chunk {chunk} frame {frame} t={t}");
                if !linear_covered {
                    expected_missing += 1;
                }
            }
            // Drain retired channel every 3 chunks to exercise both backpressure and pops.
            if chunk % 3 == 2 {
                while retired_rx.pop().is_some() {}
            }
        }
        assert_eq!(total_missing, expected_missing);
        assert!(total_missing > 0, "gap must register missing frames");
        assert!(nonzero > 1000, "audio must render cleanly across blocks");
    }
}
