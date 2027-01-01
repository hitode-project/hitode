//! Device layer: the audio engine (with execution/audio ownership transfer) and the
//! software surfaces every graphics front draws into. Surface pixels are named
//! by guest addresses that are not limited to 32 bits, so every guest
//! architecture uses this same store.
mod actor;
#[cfg(target_os = "android")]
pub mod android_asset;
#[cfg(feature = "device")]
mod capture;
pub mod clock;
pub mod codec;
pub mod codec_kernel;
pub mod codec_workers;
pub mod constants;
#[cfg(feature = "device")]
mod device;
pub mod effects;
pub mod feed;
#[cfg(feature = "gpu")]
pub mod frame;
#[cfg(feature = "gpu")]
pub mod gpu;
mod lane;
pub mod media;
pub mod midi;
pub mod mixer;
mod owned;
mod position;
pub mod queue;
mod resample;
pub mod ring;
#[cfg(feature = "test-support")]
pub mod sim;
pub mod surface;
pub mod synth;
pub mod text;
pub mod theora;
pub mod ui;
pub mod vorbis;
pub mod xaudio2;
pub use actor::{AudioControl, AudioEvent};
#[cfg(feature = "device")]
pub use device::{Metrics, Output};
pub use mixer::PcmMetrics;
pub use ring::RingState;

/// Sendable frontend/callback handle. All mutable DSP state has a single owner.
#[derive(Clone)]
pub struct AudioStream {
    pub(crate) shared: std::sync::Arc<actor::Shared>,
}
pub struct DeviceReader {
    pub(crate) engine: std::mem::ManuallyDrop<Box<actor::Engine>>,
    pub(crate) shared: std::sync::Arc<actor::Shared>,
    pub(crate) channels: u16,
    pub(crate) device_time: bool,
    pub(crate) device_origin_us: f64,
    pub(crate) native_clock: bool,
    pub(crate) native_drain_us: f64,
    /// The largest callback this stream has asked for, in frames.
    pub(crate) native_window: usize,
    /// The last native position published and the host time it was read at.
    pub(crate) native_published: Option<(f64, u64)>,
}
#[derive(Clone, Copy, Debug)]
pub struct DeviceRead {
    pub first_pts_us: u64,
    pub missing_output_frames: u64,
    pub missing_stream_frames: u64,
}

/// A consumed-frame observation from the current device stream's own epoch.
#[derive(Clone, Copy, Debug)]
pub struct DeviceClock {
    pub consumed_frames: u64,
    pub queued_frames: u32,
}

/// Set-once guest events shared by every process of a run.
pub struct Milestones {
    pub started: std::time::Instant,
    pub window: std::sync::OnceLock<u64>,
    pub audio: std::sync::OnceLock<u64>,
    pub video: std::sync::OnceLock<u64>,
    pub input: std::sync::OnceLock<u64>,
}
impl Default for Milestones {
    fn default() -> Self {
        Self {
            started: std::time::Instant::now(),
            window: Default::default(),
            audio: Default::default(),
            video: Default::default(),
            input: Default::default(),
        }
    }
}
impl Milestones {
    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}
