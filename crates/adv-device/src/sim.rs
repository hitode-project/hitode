//! Deterministic device simulation. A manual host clock and a scripted output
//! drive `DeviceReader` the way a backend callback does, so every cursor,
//! event and output sample is a function of the script alone.
use crate::clock::HostTime;
use crate::{AudioStream, DeviceReader};
use adv_sync::shared::SharedReadView;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// A host clock that only moves when the script moves it.
#[derive(Clone)]
pub struct SimHost(Arc<AtomicU64>);

impl SimHost {
    pub fn new(start_us: u64) -> Self {
        Self(Arc::new(AtomicU64::new(start_us)))
    }
    pub fn time(&self) -> HostTime {
        HostTime::Manual(self.0.clone())
    }
    pub fn now_us(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
    /// Host time never runs backward.
    pub fn set(&self, us: u64) {
        self.0.fetch_max(us, Ordering::AcqRel);
    }
}

/// One simulated output stream with fixed-size callbacks whose playback
/// timestamp trails the callback by `delay_us`, as CoreAudio reports it.
/// Callbacks run only inside `run_until` and `callback`; between them the
/// device is stalled.
pub struct SimOutput {
    stream: AudioStream,
    host: SimHost,
    rate: u32,
    channels: u16,
    period_frames: usize,
    delay_us: u64,
    reader: Option<DeviceReader>,
    next_callback_us: u64,
    rendered_frames: u64,
    scratch: Vec<f32>,
    /// Every sample this output rendered, interleaved, across opens.
    pub captured: Vec<f32>,
    /// Whether callbacks append to `captured`; off when a test counts what
    /// the callback itself does.
    pub capture: bool,
    /// Where each close cut the capture, in samples, and how many frames
    /// rendered before it were still in flight and so never heard.
    cuts: Vec<(usize, usize)>,
    pub callbacks: u64,
}

impl SimOutput {
    pub fn new(
        stream: AudioStream,
        host: SimHost,
        rate: u32,
        channels: u16,
        period_frames: usize,
        delay_us: u64,
    ) -> Self {
        // Opened by the test when it chooses, as a real output's policy would.
        stream.set_output(Box::new(|_| {}));
        Self {
            stream,
            host,
            rate,
            channels,
            period_frames,
            delay_us,
            reader: None,
            next_callback_us: 0,
            rendered_frames: 0,
            scratch: vec![0.0; period_frames * usize::from(channels)],
            captured: Vec::new(),
            capture: true,
            cuts: Vec::new(),
            callbacks: 0,
        }
    }
    pub fn period_us(&self) -> u64 {
        self.period_frames as u64 * 1_000_000 / u64::from(self.rate)
    }
    pub fn is_open(&self) -> bool {
        self.reader.is_some()
    }
    /// Open the stream at the current host time; its first callback is due now.
    pub fn open(&mut self) -> Result<(), String> {
        self.reader = Some(self.stream.device_reader(self.rate, self.channels)?);
        self.next_callback_us = self.host.now_us();
        self.rendered_frames = 0;
        Ok(())
    }
    /// Open with a different format, as a reopened backend may.
    pub fn reopen_as(&mut self, rate: u32, channels: u16) -> Result<(), String> {
        self.close();
        self.rate = rate;
        self.channels = channels;
        self.scratch = vec![0.0; self.period_frames * usize::from(channels)];
        self.open()
    }
    /// Stop the stream; frames still in flight are dropped unheard.
    pub fn close(&mut self) {
        if self.reader.take().is_none() {
            return;
        }
        let pending_us = (self.next_callback_us + self.delay_us).saturating_sub(self.host.now_us());
        let in_flight = pending_us * u64::from(self.rate) / 1_000_000;
        let frames = in_flight.min(self.rendered_frames) as usize;
        self.cuts.push((self.captured.len(), frames));
    }
    /// Run one callback at the current host time.
    pub fn callback(&mut self) {
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        reader.read_with_clock(&mut self.scratch, self.delay_us, None);
        if self.capture {
            self.captured.extend_from_slice(&self.scratch);
        }
        self.rendered_frames += self.period_frames as u64;
        self.callbacks += 1;
        self.next_callback_us = self.host.now_us() + self.period_us();
    }
    /// Run every callback due before `until_us`, stepping host time to each
    /// callback, then leave host time at `until_us`.
    pub fn run_until(&mut self, until_us: u64) {
        while self.reader.is_some() && self.next_callback_us < until_us {
            self.host.set(self.next_callback_us);
            self.callback();
        }
        self.host.set(until_us);
    }
    /// What a listener heard on one channel: the capture without the frames
    /// each close dropped in flight.
    pub fn heard(&self, channel: usize) -> Vec<f32> {
        let width = usize::from(self.channels);
        let mut heard = Vec::new();
        let mut start = 0;
        for &(end, dropped) in &self.cuts {
            let kept = end.saturating_sub(dropped * width).max(start);
            heard.extend(
                self.captured[start..kept]
                    .iter()
                    .skip(channel)
                    .step_by(width),
            );
            start = end;
        }
        heard.extend(self.captured[start..].iter().skip(channel).step_by(width));
        heard
    }
    /// Captured frames as interleaved samples of one channel.
    pub fn channel(&self, channel: usize) -> Vec<f32> {
        self.captured
            .iter()
            .skip(channel)
            .step_by(usize::from(self.channels))
            .copied()
            .collect()
    }
}

/// Guest memory a ring source reads through a shared alias. Writes model
/// the guest storing into the mapped buffer.
pub struct SimMemory(Vec<AtomicU8>);

impl SimMemory {
    pub fn new(len: usize) -> Arc<Self> {
        Arc::new(Self((0..len).map(|_| AtomicU8::new(0)).collect()))
    }
    pub fn write(&self, offset: usize, bytes: &[u8]) {
        for (index, byte) in bytes.iter().enumerate() {
            self.0[(offset + index) % self.0.len()].store(*byte, Ordering::Relaxed);
        }
    }
}

impl SharedReadView for SimMemory {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn load_u8(&self, index: usize) -> u8 {
        self.0
            .get(index)
            .map_or(0, |byte| byte.load(Ordering::Relaxed))
    }
}

/// 16-bit PCM whose sample in frame `n` encodes `(first + n) % 32768`, so
/// rendered output names the source frames it came from.
pub fn indexed_pcm16(first: u32, frames: u32, channels: u16) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(frames as usize * usize::from(channels) * 2);
    for frame in 0..frames {
        let value = ((first + frame) % 32768) as i16;
        for _ in 0..channels {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    bytes
}

/// The source frame index an `indexed_pcm16` sample decodes to, or `None` for
/// silence.
pub fn source_index(sample: f32) -> Option<u32> {
    let value = (sample * 32768.0).round();
    (value > 0.0).then_some(value as u32)
}
