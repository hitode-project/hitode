//! Deterministic device simulation. A manual host clock and a scripted output
//! drive `DeviceReader` the way a backend callback does, so every cursor,
//! event and output sample is a function of the script alone.
use crate::clock::HostTime;
use crate::{AudioStream, DeviceClock, DeviceReader};
use adv_sync::shared::SharedReadView;
use std::path::Path;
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
    pub fn advance(&self, us: u64) {
        self.0.fetch_add(us, Ordering::AcqRel);
    }
}

/// How a backend reports playback time to the reader.
#[derive(Clone, Copy, Debug)]
pub enum Timing {
    /// CoreAudio-style: the playback timestamp is the callback timestamp plus
    /// `delay_us`.
    Delay { delay_us: u64 },
    /// AAudio-style: the device reports consumed frames and keeps
    /// `queued_frames` written but unplayed.
    Native { queued_frames: u32 },
}

/// One simulated output stream. Callbacks run only inside `run_until` and
/// `callback`; between them the device is stalled.
pub struct SimOutput {
    stream: AudioStream,
    host: SimHost,
    rate: u32,
    channels: u16,
    period_frames: usize,
    timing: Timing,
    reader: Option<DeviceReader>,
    next_callback_us: u64,
    rendered_frames: u64,
    scratch: Vec<f32>,
    /// Every sample this output rendered, interleaved, across opens.
    pub captured: Vec<f32>,
    /// Whether callbacks append to `captured`; off when a test counts what
    /// the callback itself does.
    pub capture: bool,
    pub callbacks: u64,
}

impl SimOutput {
    pub fn new(
        stream: AudioStream,
        host: SimHost,
        rate: u32,
        channels: u16,
        period_frames: usize,
        timing: Timing,
    ) -> Self {
        Self {
            stream,
            host,
            rate,
            channels,
            period_frames,
            timing,
            reader: None,
            next_callback_us: 0,
            rendered_frames: 0,
            scratch: vec![0.0; period_frames * usize::from(channels)],
            captured: Vec::new(),
            capture: true,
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
        let reader = self.stream.device_reader(self.rate, self.channels)?;
        self.reader = Some(reader);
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
    pub fn close(&mut self) {
        self.reader = None;
    }
    /// Run one callback at the current host time.
    pub fn callback(&mut self) {
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        let clock = match self.timing {
            Timing::Delay { .. } => None,
            Timing::Native { queued_frames } => Some(DeviceClock {
                consumed_frames: self
                    .rendered_frames
                    .saturating_sub(u64::from(queued_frames)),
                queued_frames: self.rendered_frames.min(u64::from(queued_frames)) as u32,
            }),
        };
        let delay_us = match self.timing {
            Timing::Delay { delay_us } => delay_us,
            Timing::Native { .. } => 0,
        };
        reader.read_with_clock(&mut self.scratch, delay_us, clock);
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

/// A float sample that carries source frame `index` exactly, for sources
/// longer than `indexed_pcm16` can number. Exact up to 2^20 frames.
pub fn indexed_f32(index: u32) -> f32 {
    index as f32 / 1_048_576.0
}

/// The source frame index an `indexed_f32` sample carries, or `None` for
/// silence.
pub fn f32_index(sample: f32) -> Option<u32> {
    let value = (sample * 1_048_576.0).round();
    (value > 0.0).then_some(value as u32)
}

/// Collapse a decoded channel into `start-end` runs of consecutive source
/// frames and `silence:N` runs, one per line.
pub fn runs(samples: &[f32]) -> String {
    runs_by(samples, source_index)
}

/// [`runs`] with the sample decoding given.
pub fn runs_by(samples: &[f32], index: impl Fn(f32) -> Option<u32>) -> String {
    let mut lines = Vec::new();
    let mut at = 0;
    while at < samples.len() {
        match index(samples[at]) {
            None => {
                let start = at;
                while at < samples.len() && index(samples[at]).is_none() {
                    at += 1;
                }
                lines.push(format!("silence:{}", at - start));
            }
            Some(first) => {
                let mut last = first;
                at += 1;
                while at < samples.len() && index(samples[at]) == Some(last + 1) {
                    last += 1;
                    at += 1;
                }
                lines.push(format!("{first}-{last}"));
            }
        }
    }
    lines.join("\n")
}

/// Compare `actual` with the golden file at `path`. With
/// `ADV_UPDATE_GOLDEN=1` the file is rewritten instead.
pub fn golden(path: &Path, actual: &str) {
    let actual = format!("{}\n", actual.trim_end());
    if std::env::var_os("ADV_UPDATE_GOLDEN").is_some_and(|value| value == "1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("golden {}: {error}", path.display()));
    if expected != actual {
        let first = expected
            .lines()
            .zip(actual.lines())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
        panic!(
            "golden {} differs at line {}:\n expected: {:?}\n actual:   {:?}",
            path.display(),
            first + 1,
            expected.lines().nth(first),
            actual.lines().nth(first),
        );
    }
}
