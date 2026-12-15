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

/// What a platform's output delivers: callback sizes and wake-up offsets from
/// the nominal callback time, each repeated in order, and how it reports
/// playback time. Offsets never reorder callbacks.
#[derive(Clone, Debug)]
pub struct Platform {
    pub rate: u32,
    pub frames: &'static [usize],
    pub jitter_us: &'static [u64],
    pub timing: Timing,
}

/// CoreAudio on macOS: fixed 512-frame callbacks with light scheduling jitter.
pub const MACOS: Platform = Platform {
    rate: 48_000,
    frames: &[512],
    jitter_us: &[0, 300, 100, 500],
    timing: Timing::Delay { delay_us: 12_000 },
};
/// iOS speaker: 1024-frame callbacks.
pub const IOS: Platform = Platform {
    rate: 48_000,
    frames: &[1024],
    jitter_us: &[0, 900, 200, 1_500],
    timing: Timing::Delay { delay_us: 20_000 },
};
/// iOS on a Bluetooth route: the same callbacks behind a long output latency.
pub const IOS_BLUETOOTH: Platform = Platform {
    rate: 48_000,
    frames: &[1024],
    jitter_us: &[0, 900, 200, 1_500],
    timing: Timing::Delay { delay_us: 180_000 },
};
/// AAudio low-latency: 192-frame bursts, at times two back to back, with the
/// device clock reporting consumed frames behind a two-burst FIFO.
pub const ANDROID: Platform = Platform {
    rate: 48_000,
    frames: &[192],
    jitter_us: &[0, 1_200, 0, 3_900, 0, 500, 2_000, 0],
    timing: Timing::Native { queued_frames: 384 },
};
/// AAudio on a deep-FIFO route (Bluetooth or offload): large callbacks with
/// 160 ms written but unplayed.
pub const ANDROID_DEEP_FIFO: Platform = Platform {
    rate: 48_000,
    frames: &[960, 960, 1_920],
    jitter_us: &[0, 4_000, 1_000],
    timing: Timing::Native {
        queued_frames: 7_680,
    },
};

/// One simulated output stream. Callbacks run only inside `run_until` and
/// `callback`; between them the device is stalled.
pub struct SimOutput {
    stream: AudioStream,
    host: SimHost,
    rate: u32,
    channels: u16,
    period_frames: usize,
    frames: Vec<usize>,
    jitter_us: Vec<u64>,
    sequence: usize,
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
        timing: Timing,
    ) -> Self {
        Self {
            stream,
            host,
            rate,
            channels,
            period_frames,
            frames: vec![period_frames],
            jitter_us: vec![0],
            sequence: 0,
            timing,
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
    /// An output with a platform's rate, callback cadence and timing.
    pub fn on(stream: AudioStream, host: SimHost, platform: &Platform, channels: u16) -> Self {
        let mut out = Self::new(
            stream,
            host,
            platform.rate,
            channels,
            platform.frames[0],
            platform.timing,
        );
        out.set_platform(platform);
        out
    }
    /// Take a platform's cadence and timing, as after a route change; the rate
    /// changes on the next open.
    pub fn set_platform(&mut self, platform: &Platform) {
        self.rate = platform.rate;
        self.timing = platform.timing;
        self.period_frames = platform.frames[0];
        self.frames = platform.frames.to_vec();
        self.jitter_us = platform.jitter_us.to_vec();
        let largest = self
            .frames
            .iter()
            .copied()
            .max()
            .unwrap_or(self.period_frames);
        self.scratch = vec![0.0; largest * usize::from(self.channels)];
    }
    pub fn period_us(&self) -> u64 {
        self.period_frames as u64 * 1_000_000 / u64::from(self.rate)
    }
    fn frames_us(&self, frames: usize) -> u64 {
        frames as u64 * 1_000_000 / u64::from(self.rate)
    }
    /// Host time of the next callback while open.
    pub fn next_callback_us(&self) -> u64 {
        self.next_callback_us
    }
    pub fn is_open(&self) -> bool {
        self.reader.is_some()
    }
    /// Open the stream at the current host time; its first callback is due now.
    pub fn open(&mut self) -> Result<(), String> {
        let reader = self.stream.device_reader(self.rate, self.channels)?;
        self.stream.feed_after_callbacks();
        self.reader = Some(reader);
        self.next_callback_us = self.host.now_us();
        self.rendered_frames = 0;
        self.sequence = 0;
        Ok(())
    }
    /// Open with a different format, as a reopened backend may.
    pub fn reopen_as(&mut self, rate: u32, channels: u16) -> Result<(), String> {
        self.close();
        self.rate = rate;
        self.channels = channels;
        let largest = self
            .frames
            .iter()
            .copied()
            .max()
            .unwrap_or(self.period_frames);
        self.scratch = vec![0.0; largest * usize::from(channels)];
        self.open()
    }
    /// Stop the stream; frames still in flight are dropped unheard.
    pub fn close(&mut self) {
        if self.reader.take().is_none() {
            return;
        }
        let in_flight = match self.timing {
            Timing::Native { queued_frames } => u64::from(queued_frames),
            Timing::Delay { delay_us } => {
                let pending_us =
                    (self.next_callback_us + delay_us).saturating_sub(self.host.now_us());
                pending_us * u64::from(self.rate) / 1_000_000
            }
        };
        let frames = in_flight.min(self.rendered_frames) as usize;
        self.cuts.push((self.captured.len(), frames));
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
        let frames = self.frames[self.sequence % self.frames.len()];
        let samples = &mut self.scratch[..frames * usize::from(self.channels)];
        reader.read_with_clock(samples, delay_us, clock);
        // Synthesizers rendering off the execution thread catch up at once.
        self.stream.feed_now();
        if self.capture {
            self.captured.extend_from_slice(samples);
        }
        // The next callback is due one buffer after this one's nominal time,
        // offset by its own jitter.
        let jitter = |sequence: usize| self.jitter_us[sequence % self.jitter_us.len()];
        let nominal = self.host.now_us().saturating_sub(jitter(self.sequence));
        self.rendered_frames += frames as u64;
        self.callbacks += 1;
        self.sequence += 1;
        self.next_callback_us = nominal + self.frames_us(frames) + jitter(self.sequence);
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
