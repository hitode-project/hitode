//! DirectSound PCM buffers. Guest-visible clocks stay independent of device consumption.
use crate::argument::CallError;
use adv_abi::{GuestPtr, Registry, guest::check_range, win32};
use adv_cpu::backend::{Backend, Guest, GuestExt, Prot};
use adv_device::{AudioControl, AudioEvent, RingState, ring::RingConfig};
use adv_machine::{Conv, Env, Machine, Objects, Outcome, Wait};
use adv_os::Heaps;
use adv_os::com::{Com, ComIdentity, QueryError};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

mod capture;
mod enumeration;
mod spatial;
use spatial::{Deferred, Listener, Source, Vector};

const INVALID: u32 = 0x80070057;
/// The largest secondary buffer Windows accepts.
const DSBSIZE_MAX: u32 = 0x0fff_ffff;
const UNSUPPORTED: u32 = 0x80004001;
const NO_INTERFACE: u32 = 0x80004002;
const OUT_OF_MEMORY: u32 = 0x8007000e;
const INVALID_CALL: u32 = 0x88780032;
const NO_DRIVER: u32 = 0x88780078;
const CONTROL_UNAVAILABLE: u32 = 0x8878001e;
const PRIORITY_NEEDED: u32 = 0x8878_0046;
const ALLOCATED: u32 = 0x8878_000a;
/// DSSCL_NORMAL, the level below which formats and memory stay fixed.
const NORMAL: u32 = 1;
const OBJECT_NOT_FOUND: u32 = 0x88781161;
const CLASS_NOT_REGISTERED: u32 = 0x80040154;
const CTRL_3D: u32 = 0x10;
const CTRL_PAN: u32 = 0x40;
const CTRL_FREQUENCY: u32 = 0x20;
const CTRL_VOLUME: u32 = 0x80;
const CTRL_FX: u32 = 0x200;
const MUTE_3D_AT_MAX_DISTANCE: u32 = 0x20000;
const LOC_DEFER: u32 = 0x40000;
const MAX_FX_DESCRIPTORS: u32 = 64;
const DEVICE: &[(&str, u8)] = &[
    ("QueryInterface", 3),
    ("AddRef", 1),
    ("Release", 1),
    ("CreateSoundBuffer", 4),
    ("GetCaps", 2),
    ("DuplicateSoundBuffer", 3),
    ("SetCooperativeLevel", 3),
    ("Compact", 1),
    ("GetSpeakerConfig", 2),
    ("SetSpeakerConfig", 2),
    ("Initialize", 2),
    ("VerifyCertification", 2),
];
const BUFFER: &[(&str, u8)] = &[
    ("QueryInterface", 3),
    ("AddRef", 1),
    ("Release", 1),
    ("GetCaps", 2),
    ("GetCurrentPosition", 3),
    ("GetFormat", 4),
    ("GetVolume", 2),
    ("GetPan", 2),
    ("GetFrequency", 2),
    ("GetStatus", 2),
    ("Initialize", 3),
    ("Lock", 8),
    ("Play", 4),
    ("SetCurrentPosition", 2),
    ("SetFormat", 2),
    ("SetVolume", 2),
    ("SetPan", 2),
    ("SetFrequency", 2),
    ("Stop", 1),
    ("Unlock", 5),
    ("Restore", 1),
    ("SetFX", 4),
    ("AcquireResources", 4),
    ("GetObjectInPath", 5),
];
const NOTIFY: &[(&str, u8)] = &[
    ("QueryInterface", 3),
    ("AddRef", 1),
    ("Release", 1),
    ("SetNotificationPositions", 3),
];
const LISTENER: &[(&str, u8)] = &[
    ("QueryInterface", 3),
    ("AddRef", 1),
    ("Release", 1),
    ("GetAllParameters", 2),
    ("GetDistanceFactor", 2),
    ("GetDopplerFactor", 2),
    ("GetOrientation", 3),
    ("GetPosition", 2),
    ("GetRolloffFactor", 2),
    ("GetVelocity", 2),
    ("SetAllParameters", 3),
    ("SetDistanceFactor", 3),
    ("SetDopplerFactor", 3),
    ("SetOrientation", 8),
    ("SetPosition", 5),
    ("SetRolloffFactor", 3),
    ("SetVelocity", 5),
    ("CommitDeferredSettings", 1),
];
const BUFFER_3D: &[(&str, u8)] = &[
    ("QueryInterface", 3),
    ("AddRef", 1),
    ("Release", 1),
    ("GetAllParameters", 2),
    ("GetConeAngles", 3),
    ("GetConeOrientation", 2),
    ("GetConeOutsideVolume", 2),
    ("GetMaxDistance", 2),
    ("GetMinDistance", 2),
    ("GetMode", 2),
    ("GetPosition", 2),
    ("GetVelocity", 2),
    ("SetAllParameters", 3),
    ("SetConeAngles", 4),
    ("SetConeOrientation", 5),
    ("SetConeOutsideVolume", 3),
    ("SetMaxDistance", 3),
    ("SetMinDistance", 3),
    ("SetMode", 3),
    ("SetPosition", 5),
    ("SetVelocity", 5),
];
const PROPERTIES: &[(&str, u8)] = &[
    ("QueryInterface", 3),
    ("AddRef", 1),
    ("Release", 1),
    ("Get", 8),
    ("Set", 7),
    ("QuerySupport", 4),
];
/// The interfaces whose method tables the front allocates, by table index.
const INTERFACES: [(&str, &[(&str, u8)]); 8] = [
    ("IDirectSound8", DEVICE),
    ("IDirectSoundBuffer8", BUFFER),
    ("IDirectSoundNotify", NOTIFY),
    ("IDirectSound3DListener", LISTENER),
    ("IDirectSound3DBuffer", BUFFER_3D),
    ("IKsPropertySet", PROPERTIES),
    ("IDirectSoundCapture", capture::CAPTURE),
    ("IDirectSoundFullDuplex", capture::DUPLEX),
];
const IID_DEVICE: [u8; 16] = [
    0x83, 0xfa, 0x9a, 0x27, 0x81, 0x49, 0xce, 0x11, 0xa5, 0x21, 0, 0x20, 0xaf, 0x0b, 0xe5, 0x60,
];
const IID_DEVICE8: [u8; 16] = [
    0x93, 0x7e, 0x0a, 0xc5, 0x95, 0xf3, 0x34, 0x48, 0x9e, 0xf6, 0x7f, 0xa9, 0x9d, 0xe5, 0x09, 0x66,
];
const CLSID_DEVICE: [u8; 16] = [
    0x46, 0xd9, 0xd4, 0x47, 0xe8, 0x62, 0xcf, 0x11, 0x93, 0xbc, 0x44, 0x45, 0x53, 0x54, 0, 0,
];
const CLSID_DEVICE8: [u8; 16] = [
    0x3f, 0xcc, 0x01, 0x39, 0xb5, 0x84, 0xa4, 0x4f, 0xba, 0x35, 0xaa, 0x81, 0x72, 0xb8, 0xa0, 0x9b,
];
/// The classes `CoCreateInstance` activates through this front.
pub const CLASSES: [[u8; 16]; 5] = [
    CLSID_DEVICE,
    CLSID_DEVICE8,
    capture::CLSID_CAPTURE,
    capture::CLSID_CAPTURE8,
    capture::CLSID_DUPLEX,
];
const IID_BUFFER: [u8; 16] = [
    0x85, 0xfa, 0x9a, 0x27, 0x81, 0x49, 0xce, 0x11, 0xa5, 0x21, 0, 0x20, 0xaf, 0x0b, 0xe5, 0x60,
];
const IID_BUFFER8: [u8; 16] = [
    0x49, 0xa4, 0x25, 0x68, 0x24, 0x75, 0x82, 0x4d, 0x92, 0x0f, 0x50, 0xe3, 0x6a, 0xb3, 0xab, 0x1e,
];
const IID_NOTIFY: [u8; 16] = [
    0x83, 0x07, 0x21, 0xb0, 0xcd, 0x89, 0xd0, 0x11, 0xaf, 8, 0, 0xa0, 0xc9, 0x25, 0xcd, 0x16,
];
const IID_LISTENER: [u8; 16] = [
    0x84, 0xfa, 0x9a, 0x27, 0x81, 0x49, 0xce, 0x11, 0xa5, 0x21, 0, 0x20, 0xaf, 0x0b, 0xe5, 0x60,
];
const IID_BUFFER_3D: [u8; 16] = [
    0x86, 0xfa, 0x9a, 0x27, 0x81, 0x49, 0xce, 0x11, 0xa5, 0x21, 0, 0x20, 0xaf, 0x0b, 0xe5, 0x60,
];
const IID_PROPERTIES: [u8; 16] = [
    0x30, 0xac, 0xef, 0x31, 0x5c, 0x51, 0xd0, 0x11, 0xa9, 0xaa, 0, 0xaa, 0, 0x61, 0xbe, 0x93,
];
/// E_PROP_ID_UNSUPPORTED: no driver property set is available.
const PROPERTY_UNSUPPORTED: u32 = 0x8007_0490;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Extensible {
    valid_bits: u16,
    channel_mask: u32,
}

#[derive(Clone, Copy, Debug)]
struct Format {
    rate: u32,
    channels: u16,
    bits: u16,
    float: bool,
    extensible: Option<Extensible>,
}
impl Default for Format {
    fn default() -> Self {
        Self {
            rate: 44100,
            channels: 2,
            bits: 16,
            float: false,
            extensible: None,
        }
    }
}
/// The WAVEFORMATEX at `pointer` as Windows keeps it: PCM-style formats
/// without their extra bytes, WAVEFORMATEXTENSIBLE with them.
fn described(cpu: &dyn Guest, pointer: u32) -> Result<Vec<u8>, CallError> {
    check_range(cpu, pointer, 18, Prot::READ)?;
    let mut b = vec![0; 18];
    cpu.read(pointer, &mut b)?;
    if b[..2] == [0xfe, 0xff] {
        let extra = u32::from(u16::from_le_bytes([b[16], b[17]]));
        check_range(cpu, pointer, 18 + extra, Prot::READ)?;
        b.resize(18 + extra as usize, 0);
        cpu.read(pointer, &mut b)?;
    } else {
        b[16..].fill(0);
    }
    Ok(b)
}

/// Whether the WAVEFORMATEX header in `b` is self-consistent, as both
/// buffer creation and primary SetFormat require.
fn consistent(b: &[u8]) -> bool {
    let half = |at: usize| u32::from(u16::from_le_bytes([b[at], b[at + 1]]));
    let (channels, align, bits) = (half(2), half(12), half(14));
    bits >= 8
        && bits % 8 == 0
        && channels != 0
        && b[4..8] != [0; 4]
        && b[8..12] != [0; 4]
        && align == channels * bits / 8
}

/// Check a secondary buffer's format as Windows does: an inconsistent
/// description is invalid, and only a consistent one Windows cannot mix is a
/// bad format.
fn secondary_format(cpu: &dyn Guest, pointer: u32) -> Result<Result<Format, u32>, CallError> {
    const PCM_SUBTYPE_TAIL: [u8; 12] = [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];
    if pointer == 0 {
        return Ok(Err(INVALID));
    }
    check_range(cpu, pointer, 18, Prot::READ)?;
    let mut b = [0; 18];
    cpu.read(pointer, &mut b)?;
    let half = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let (tag, channels, bits, extra) = (half(0), half(2), half(14), half(16));
    if !matches!(tag, 1 | 3 | 0xfffe) {
        return Ok(Err(UNSUPPORTED));
    }
    if !consistent(&b) || (channels > 2 && tag != 0xfffe) {
        return Ok(Err(INVALID));
    }
    if tag == 0xfffe {
        if extra < 22 {
            return Ok(Err(INVALID));
        }
        check_range(cpu, pointer, 40, Prot::READ)?;
        let mut x = [0; 40];
        cpu.read(pointer, &mut x)?;
        let known = x[28..40] == PCM_SUBTYPE_TAIL && matches!(x[24..28], [1 | 3, 0, 0, 0]);
        if extra > 22 && !(known && extra == 40) {
            return Ok(Err(CONTROL_UNAVAILABLE));
        }
        if !known || u16::from_le_bytes([x[18], x[19]]) > bits {
            return Ok(Err(INVALID));
        }
    }
    Ok(Format::read(cpu, pointer).map_err(|_| 0x88780064))
}
impl Format {
    fn align(self) -> u32 {
        u32::from(self.channels) * u32::from(self.bits) / 8
    }
    fn read(cpu: &dyn Guest, ptr: u32) -> Result<Self, String> {
        const SUBTYPE_TAIL: [u8; 12] = [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];
        let mut b = [0; 16];
        cpu.read(ptr, &mut b).map_err(|e| e.to_string())?;
        let tag = u16::from_le_bytes(b[..2].try_into().unwrap());
        let channels = u16::from_le_bytes(b[2..4].try_into().unwrap());
        let rate = u32::from_le_bytes(b[4..8].try_into().unwrap());
        let block_align = u16::from_le_bytes(b[12..14].try_into().unwrap());
        let bits = u16::from_le_bytes(b[14..16].try_into().unwrap());
        let (float, extensible) = if tag == 0xfffe {
            let mut ext = [0; 40];
            cpu.read(ptr, &mut ext).map_err(|e| e.to_string())?;
            let cb_size = u16::from_le_bytes(ext[16..18].try_into().unwrap());
            let valid_bits = u16::from_le_bytes(ext[18..20].try_into().unwrap());
            let channel_mask = u32::from_le_bytes(ext[20..24].try_into().unwrap());
            let sub_tag = u32::from_le_bytes(ext[24..28].try_into().unwrap());
            if cb_size < 22 || ext[28..40] != SUBTYPE_TAIL || !matches!(sub_tag, 1 | 3) {
                return Err("unsupported extensible PCM subformat".into());
            }
            if valid_bits > bits || (sub_tag == 3 && !matches!(valid_bits, 0 | 32)) {
                return Err("unsupported extensible sample width".into());
            }
            (
                sub_tag == 3,
                Some(Extensible {
                    valid_bits: if valid_bits == 0 { bits } else { valid_bits },
                    channel_mask,
                }),
            )
        } else if matches!(tag, 1 | 3) {
            (tag == 3, None)
        } else {
            return Err("unsupported PCM format".into());
        };
        let f = Self {
            rate,
            channels,
            bits,
            float,
            extensible,
        };
        let valid_bits =
            (!f.float && matches!(f.bits, 8 | 16 | 24 | 32)) || (f.float && f.bits == 32);
        if !(1..=8).contains(&f.channels)
            || !valid_bits
            || !(100..=200000).contains(&f.rate)
            || u32::from(block_align) != f.align()
        {
            return Err("unsupported PCM format".into());
        }
        Ok(f)
    }
    fn bytes(self) -> Vec<u8> {
        const SUBTYPE_TAIL: [u8; 12] = [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];
        let mut b = vec![0; if self.extensible.is_some() { 40 } else { 18 }];
        let tag: u16 = if self.extensible.is_some() {
            0xfffe
        } else if self.float {
            3
        } else {
            1
        };
        b[..2].copy_from_slice(&tag.to_le_bytes());
        b[2..4].copy_from_slice(&self.channels.to_le_bytes());
        b[4..8].copy_from_slice(&self.rate.to_le_bytes());
        b[8..12].copy_from_slice(&(self.rate * self.align()).to_le_bytes());
        b[12..14].copy_from_slice(&(self.align() as u16).to_le_bytes());
        b[14..16].copy_from_slice(&self.bits.to_le_bytes());
        if let Some(ext) = self.extensible {
            b[16..18].copy_from_slice(&22u16.to_le_bytes());
            b[18..20].copy_from_slice(&ext.valid_bits.to_le_bytes());
            b[20..24].copy_from_slice(&ext.channel_mask.to_le_bytes());
            b[24..28].copy_from_slice(&(if self.float { 3u32 } else { 1u32 }).to_le_bytes());
            b[28..40].copy_from_slice(&SUBTYPE_TAIL);
        }
        b
    }
}
#[derive(Clone, Copy)]
enum Kind {
    Device {
        initialized: bool,
        version8: bool,
    },
    Buffer,
    Notify(u32),
    /// The listener of a primary buffer, or the 3D control of a secondary one.
    Spatial(u32),
    /// A buffer's IKsPropertySet, which supports no property set.
    Properties,
    /// An uninitialized DirectSoundCapture or DirectSoundFullDuplex object.
    Capture,
    Duplex,
}
struct Object {
    kind: Kind,
    pointer: u32,
    /// A device's primary buffer, which it keeps alive at zero references.
    primary: u32,
    /// A device's cooperative level, DSSCL_NORMAL until set.
    level: u32,
    notify: u32,
    spatial: u32,
    properties: u32,
    buffer: Option<Buffer>,
}
struct ChunkDump {
    writer: std::io::BufWriter<std::fs::File>,
    path: std::path::PathBuf,
    bytes: u64,
}
#[derive(Clone)]
struct SampleStorage {
    id: u64,
    addr: u32,
    #[allow(dead_code)]
    len: u32,
    read_alias: Arc<dyn adv_sync::shared::SharedReadView>,
}

struct StorageRecord {
    addr: u32,
    live_buffers: usize,
    pending_voices: std::collections::BTreeSet<u64>,
}

struct Buffer {
    audio_id: u64,
    voice: Option<Arc<RingState>>,
    playback_clock: Arc<adv_device::clock::PlaybackClock>,
    generation: u64,
    storage: Option<SampleStorage>,
    len: u32,
    flags: u32,
    format: Format,
    /// The format as the caller described it, which GetFormat returns.
    described: Vec<u8>,
    /// A primary buffer's device cooperative level.
    level: u32,
    /// The playback rate, which a 3D source's Doppler shift may change.
    frequency: u32,
    volume: i32,
    pan: i32,
    spatial: Option<Deferred<Source>>,
    playing: bool,
    looping: bool,
    retuned: bool,
    min_lead_bytes: u32,
    base: u32,
    anchor: u64,
    last_play_us: std::sync::atomic::AtomicU64,
    queued_frames: u64,
    notice_bytes: u64,
    notifications: Vec<(u32, u32)>,
    /// Whether a deferred buffer has its voice, which it reports as
    /// DSBSTATUS_LOCSOFTWARE once AcquireResources or Play allocated it.
    acquired: bool,
    /// Locked pieces as (offset, length). Like Windows, a buffer holds any
    /// number of disjoint locks, each unlocked by its start.
    locks: Vec<(u32, u32)>,
    trace_pcm: Option<Vec<u8>>,
    trace_generation: u64,
    trace_chunks: Option<ChunkDump>,
}
impl Buffer {
    fn storage_addr(&self) -> u32 {
        self.storage.as_ref().map_or(0, |s| s.addr)
    }
    fn stereo_gain(&self) -> [f32; 2] {
        let db = |value: i32| {
            if value <= -10000 {
                0.0
            } else {
                10f32.powf(value as f32 / 2000.0)
            }
        };
        let gain = db(self.volume);
        [gain * db(-self.pan.max(0)), gain * db(self.pan.min(0))]
    }
    fn progress(&self, now: u64) -> u64 {
        u64::from(self.base)
            + if self.playing {
                now.saturating_sub(self.anchor)
                    .saturating_mul(u64::from(self.frequency))
                    / 1_000_000
                    * u64::from(self.format.align())
            } else {
                0
            }
    }
    /// Whether a playing one-shot buffer has played out by device time `now`:
    /// once the mixer's end for this generation reached the device, so status
    /// and cursors agree, or by the front's prediction until the mixer has
    /// published the generation.
    fn finished(&self, now: u64) -> bool {
        if self.looping || self.len == 0 {
            return false;
        }
        self.voice
            .as_ref()
            .filter(|_| self.playback_clock.uses_device_time())
            .and_then(|voice| voice.ended(now, self.generation))
            .unwrap_or_else(|| self.progress(now) >= u64::from(self.len))
    }
    /// Whether the play cursor moves in 10 ms mixer blocks (matching Windows
    /// DirectSound): a live looping buffer of at least 200 ms, so full-ring
    /// writers such as Wine's DSoundRender see zero free space between ticks
    /// and sleep instead of busy-spinning on microsecond cursor advances.
    fn quantized(&self, device_connected: bool) -> bool {
        let bytes_per_sec = u64::from(self.frequency) * u64::from(self.format.align().max(1));
        device_connected
            && self.playing
            && self.looping
            && bytes_per_sec > 0
            && u64::from(self.len) * 5 >= bytes_per_sec
    }
    /// The device time a quantized play cursor is read at. Clamped against the
    /// last observed play timestamp so enabling quantization on device attach
    /// never rewinds an already-reported play cursor.
    fn quantized_play_us(&self, now: u64) -> u64 {
        (now - now % 10_000).max(self.last_play_us.load(std::sync::atomic::Ordering::Relaxed))
    }
    fn cursors(&self, now: u64, device_connected: bool) -> (u32, u32) {
        let play_now = if self.quantized(device_connected) {
            let play_now = self.quantized_play_us(now);
            self.last_play_us
                .fetch_max(play_now, std::sync::atomic::Ordering::Relaxed);
            play_now
        } else if device_connected && self.playing && self.looping {
            self.last_play_us
                .fetch_max(now, std::sync::atomic::Ordering::Relaxed);
            now
        } else {
            if self.playing {
                self.last_play_us
                    .fetch_max(now, std::sync::atomic::Ordering::Relaxed);
            }
            now
        };
        if self.playback_clock.uses_device_time()
            && let Some((play, write)) = self
                .voice
                .as_ref()
                .and_then(|voice| voice.cursors_at(play_now, now, self.generation))
        {
            return (
                play,
                if device_connected {
                    write
                } else if !self.playing || self.finished(now) {
                    play
                } else {
                    self.staged_lead(play, 0)
                },
            );
        }
        if self.len == 0 {
            return (0, 0);
        }
        if device_connected && self.playing && !self.retuned {
            // A fresh Play or SetCurrentPosition has not been mixed yet; hold
            // play at the start anchor and expose the initial staged lead so
            // neither cursor jumps or inverts when the first callback runs.
            let play = self.base;
            return (play, self.staged_lead(play, 0));
        }
        let progress = self.progress(now);
        if !self.looping && progress >= u64::from(self.len) {
            return (0, 0);
        }
        let align = self.format.align().max(1);
        let play = ((progress % u64::from(self.len)) as u32) / align * align;
        let write = if !self.playing {
            play
        } else if device_connected {
            let elapsed = progress.saturating_sub(u64::from(self.base));
            let carried = u64::from(self.min_lead_bytes).saturating_sub(elapsed);
            self.staged_lead(play, carried)
        } else {
            self.staged_lead(play, 0)
        };
        (play, write)
    }
    /// Without a live mixer frontier (or before the first callback), a playing
    /// buffer's write cursor leads its play cursor by the staged source window
    /// (up to 30 ms, capped at half the buffer); a stopped buffer's equals it.
    fn staged_lead(&self, play: u32, min_bytes: u64) -> u32 {
        if !self.playing || self.len == 0 {
            return play;
        }
        let align = u64::from(self.format.align().max(1));
        let frames = u64::from(self.len) / align;
        let lead = adv_device::ring::RingVoice::staged_lead_frames(frames, self.frequency) * align;
        let lead = lead
            .max(min_bytes)
            .min(u64::from(self.len.saturating_sub(align as u32)));
        let write = if self.looping {
            u64::from(play) + lead
        } else {
            (u64::from(play) + lead).min(u64::from(self.len))
        };
        (write % u64::from(self.len)) as u32
    }
    fn cursor(&self, now: u64, device_connected: bool) -> u32 {
        self.cursors(now, device_connected).0
    }
    fn stop(&mut self, now: u64, device_connected: bool) {
        self.base = self
            .cursor(now, device_connected)
            .min(self.len.saturating_sub(self.format.align()));
        self.playing = false;
        self.retuned = false;
        self.min_lead_bytes = 0;
        self.last_play_us
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
}
/// Optional deterministic decoder validation, before host volume or resampling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcmDigest {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub bytes: u32,
    pub fnv1a64: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioSourceStatus {
    pub buffers: u64,
    pub playing: u64,
    pub looping: u64,
    pub locked: u64,
}

enum CreateFailure {
    Argument,
    InvalidObject,
    Uninitialized,
    Aggregation,
    Description,
    Flags,
    Format,
    Size,
    Effects,
    SourceId,
    ComAllocation,
    GuestReservation,
    SharedMapping,
    PcmInitialization,
    MixerAdmission,
}

const CREATE_FAILURES: [&str; CreateFailure::MixerAdmission as usize + 1] = [
    "argument",
    "invalid_object",
    "uninitialized",
    "aggregation",
    "description",
    "flags",
    "format",
    "size",
    "effects",
    "source_id",
    "com_allocation",
    "guest_reservation",
    "shared_mapping",
    "pcm_initialization",
    "mixer_admission",
];

pub struct Sound {
    pub enabled: bool,
    tables: [u32; INTERFACES.len()],
    listener: Deferred<Listener>,
    com: Com,
    /// Non-owning iteration index; payload and all references live in Objects.
    buffer_ids: BTreeMap<u64, ComIdentity<Object>>,
    create_failures: [u64; CREATE_FAILURES.len()],
    pub audio: AudioControl,
    owner: u32,
    next_audio_id: u64,
    next_storage_id: u64,
    storage_records: BTreeMap<u64, StorageRecord>,
    pending_release: BTreeMap<u64, (u64, bool)>,
    pending_notices: Vec<(u64, u32, u64, u64, u64)>,
    ready_notices: Vec<u32>,
    pub queued_samples: u64,
    pub nonzero_samples: u64,
    pub capture_digests: bool,
    pub digests: Vec<PcmDigest>,
    trace: Option<std::io::BufWriter<std::fs::File>>,
    trace_pcm_dir: Option<std::path::PathBuf>,
    trace_pcm_chunks: bool,
    pub(crate) playback_clock: Arc<adv_device::clock::PlaybackClock>,
    host: Host,
}

/// What a userland other than the built-in one answers for the front.
#[derive(Clone, Copy, Default)]
pub struct Host {
    /// Guest storage for objects; the process heap when absent.
    pub allocator: Option<crate::interop::GuestAllocator>,
    /// Notification events; machine events when absent.
    pub events: Option<Events>,
}

/// Notification events that are not machine objects.
#[derive(Clone, Copy)]
pub struct Events {
    /// Whether `handle` may receive position notifications.
    pub valid: fn(&mut Env<'_>, u32) -> bool,
    /// Signal `handle` with audio wake priority.
    pub signal: fn(&mut Env<'_>, u32) -> Result<(), String>,
}
impl Sound {
    pub fn create_buffer_failures(&self) -> impl Iterator<Item = (&'static str, u64)> {
        CREATE_FAILURES.into_iter().zip(self.create_failures)
    }

    /// A mixer stream id for another front's owned PCM (movie audio).
    pub(crate) fn allocate_audio_id(&mut self) -> Option<u64> {
        let id = self.next_audio_id;
        self.next_audio_id = self.next_source_id()?;
        Some(id)
    }

    fn next_source_id(&self) -> Option<u64> {
        self.next_audio_id
            .checked_add(1)
            .filter(|next| (next >> 32) as u32 == self.owner)
    }

    fn buffer<'a>(&self, objects: &'a Objects, pointer: u32) -> Option<&'a Buffer> {
        self.com.get::<Object>(objects, pointer)?.buffer.as_ref()
    }

    fn buffers<'a>(&'a self, objects: &'a Objects) -> impl Iterator<Item = &'a Buffer> {
        self.buffer_ids
            .values()
            .filter_map(|&id| self.com.get_identity(objects, id)?.buffer.as_ref())
    }

    pub fn source_status(&self, objects: &Objects, guest_now: u64) -> AudioSourceStatus {
        let now = self.playback_clock.now_us(guest_now);
        let mut status = AudioSourceStatus::default();
        for buffer in self.buffers(objects).filter(|buffer| buffer.len != 0) {
            status.buffers += 1;
            status.locked += u64::from(!buffer.locks.is_empty());
            if buffer.playing && (buffer.looping || buffer.progress(now) < u64::from(buffer.len)) {
                status.playing += 1;
                status.looping += u64::from(buffer.looping);
            }
        }
        status
    }
}
const TOP_CREATORS: [&str; 3] = ["#1", "DirectSoundCreate", "DirectSoundCreate8"];

fn method_name(data: u64) -> Option<&'static str> {
    let kind = (data >> 32) as u32;
    let hi = ((data >> 16) & 0xffff) as usize;
    let lo = (data & 0xffff) as usize;
    match kind {
        1 => TOP_CREATORS.get(lo).copied(),
        2 => INTERFACES
            .get(hi)
            .and_then(|(_, m)| m.get(lo))
            .map(|&(n, _)| n),
        3 => capture::CREATORS.get(lo).map(|&(n, _)| n),
        _ => None,
    }
}

pub fn register(reg: &mut Registry) {
    enumeration::register(reg, true);
    for (idx, name) in TOP_CREATORS.into_iter().enumerate() {
        reg.add_with_data(
            "dsound.dll",
            name,
            Conv::Stdcall { argc: 3 },
            call,
            (1u64 << 32) | (idx as u64),
        );
    }
    for (iface_idx, (prefix, methods)) in INTERFACES.iter().enumerate() {
        for (method_idx, &(name, argc)) in methods.iter().enumerate() {
            reg.add_with_data(
                "dsound.dll",
                &format!("{prefix}::{name}"),
                Conv::Stdcall { argc },
                call,
                (2u64 << 32) | ((iface_idx as u64) << 16) | (method_idx as u64),
            );
        }
    }
    for (idx, &(name, argc)) in capture::CREATORS.iter().enumerate() {
        reg.add_with_data(
            "dsound.dll",
            name,
            Conv::Stdcall { argc },
            call,
            (3u64 << 32) | (idx as u64),
        );
    }
    crate::refcounts::install(reg, "dsound.dll");
}

/// The same no-driver failure used before the device personality is installed.
/// Kept in the DirectSound front; runtime compatibility assembly owns no API behavior.
pub fn register_unavailable(registry: &mut Registry) {
    enumeration::register(registry, false);
    registry.register(unavailable_create_ABI);
    registry.register(unavailable_create8_ABI);
    registry.add(
        "dsound.dll",
        "#1",
        unavailable_create_ABI.conv,
        unavailable_create_ABI.handler,
    );
}

#[win32(dsound, name = "DirectSoundCreate", level = safe_fail)]
fn unavailable_create(
    env: &mut Env<'_>,
    _device: GuestPtr<()>,
    output: GuestPtr<u32>,
    _outer: GuestPtr<()>,
) -> Outcome {
    if let Err(error) = env.cpu.write_u32(output.addr(), 0) {
        return Outcome::Fail(error.to_string());
    }
    Outcome::Return(0x8878_0078)
}

#[win32(dsound, name = "DirectSoundCreate8", level = safe_fail)]
fn unavailable_create8(
    env: &mut Env<'_>,
    device: GuestPtr<()>,
    output: GuestPtr<u32>,
    outer: GuestPtr<()>,
) -> Outcome {
    unavailable_create(env, device, output, outer)
}
pub fn install<B: Backend>(m: &mut Machine<B>) -> Result<(), String> {
    let audio = AudioControl::new(!m.sys.clock.is_virtual());
    install_audio(m, audio, false, Host::default())
}

/// Install process-local COM objects over the session's existing audio stream.
/// The process identity must be assigned before this call.
pub fn install_with_audio<B: Backend>(
    m: &mut Machine<B>,
    audio: AudioControl,
) -> Result<(), String> {
    install_audio(m, audio, true, Host::default())
}

/// Install the front over `audio` with `host`'s storage and events, for a
/// userland whose process heap and events are not the built-in stack's.
pub fn install_on_host<B: Backend>(
    m: &mut Machine<B>,
    audio: AudioControl,
    host: Host,
) -> Result<(), String> {
    install_audio(m, audio, true, host)
}

fn install_audio<B: Backend>(
    m: &mut Machine<B>,
    audio: AudioControl,
    shared: bool,
    host: Host,
) -> Result<(), String> {
    let trace = std::env::var_os("ADV_AUDIO_TRACE")
        .map(|path| {
            let mut path = std::path::PathBuf::from(path);
            if shared {
                // Child installation must not truncate the live parent's
                // diagnostics when both inherit the same host environment.
                let mut name = path
                    .file_name()
                    .ok_or("invalid ADV_AUDIO_TRACE path")?
                    .to_os_string();
                name.push(format!(".pid-{:08x}", m.sys.pid));
                path.set_file_name(name);
            }
            std::fs::File::create(&path)
                .map(std::io::BufWriter::new)
                .map_err(|error| format!("cannot create ADV_AUDIO_TRACE {path:?}: {error}"))
        })
        .transpose()?;
    let trace_pcm_dir = if trace.is_some() {
        std::env::var_os("ADV_AUDIO_DUMP_DIR")
            .map(|path| {
                let mut path = std::path::PathBuf::from(path);
                if shared {
                    path.push(format!("pid-{:08x}", m.sys.pid));
                }
                std::fs::create_dir_all(&path)
                    .map(|()| std::path::PathBuf::from(&path))
                    .map_err(|error| format!("cannot create ADV_AUDIO_DUMP_DIR {path:?}: {error}"))
            })
            .transpose()?
    } else {
        None
    };
    let mut tables = [0; INTERFACES.len()];
    for (i, (prefix, methods)) in INTERFACES.into_iter().enumerate() {
        let table = m
            .sys
            .vm
            .alloc(&mut m.cpu, 4096, Prot::RW)
            .map_err(|e| e.to_string())?;
        for (slot, (name, _)) in methods.iter().enumerate() {
            let function = m
                .resolve_import("dsound.dll", &format!("{prefix}::{name}"))
                .map_err(|e| e.to_string())?;
            m.cpu
                .write_u32(table + slot as u32 * 4, function)
                .map_err(|e| e.to_string())?;
        }
        tables[i] = table;
    }
    let playback_clock = audio.playback_clock();
    let com = Com::new(&mut m.sys.objects).ok_or("audio object namespace exhausted")?;
    m.ext.insert(Sound {
        enabled: false,
        tables,
        listener: Deferred::new(Listener::default()),
        com,
        buffer_ids: BTreeMap::new(),
        create_failures: [0; CREATE_FAILURES.len()],
        audio,
        owner: m.sys.pid,
        next_audio_id: (u64::from(m.sys.pid) << 32) | 1,
        next_storage_id: 1,
        storage_records: BTreeMap::new(),
        pending_release: BTreeMap::new(),
        pending_notices: Vec::new(),
        ready_notices: Vec::new(),
        queued_samples: 0,
        nonzero_samples: 0,
        capture_digests: false,
        digests: Vec::new(),
        trace,
        trace_pcm_dir,
        trace_pcm_chunks: std::env::var_os("ADV_AUDIO_DUMP_CHUNKS").is_some(),
        playback_clock,
        host,
    });
    let classes = m.ext.get_or_default::<adv_os::com::ClassFactories>();
    classes.register(CLSID_DEVICE, create_class);
    classes.register(CLSID_DEVICE8, create_class8);
    classes.register(capture::CLSID_CAPTURE, capture::create_class);
    classes.register(capture::CLSID_CAPTURE8, capture::create_class);
    classes.register(capture::CLSID_DUPLEX, capture::create_duplex_class);
    Ok(())
}

/// Queue source retirement before releasing an exiting machine's guest memory.
/// The supervisor retries a false result after servicing the shared audio stream.
pub fn shutdown(ext: &mut adv_machine::Ext) -> bool {
    let Some(sound) = ext.try_get_mut::<Sound>() else {
        return true;
    };
    sound.enabled = false;
    sound.pending_notices.clear();
    sound.ready_notices.clear();
    sound.audio.remove_owner(sound.owner)
}

fn create_class(e: &mut Env<'_>, iid: [u8; 16], outer: u32, output: u32) -> Outcome {
    create_com_device(e, iid, outer, output, false)
}

fn create_class8(e: &mut Env<'_>, iid: [u8; 16], outer: u32, output: u32) -> Outcome {
    create_com_device(e, iid, outer, output, true)
}

fn create_com_device(
    e: &mut Env<'_>,
    iid: [u8; 16],
    outer: u32,
    output: u32,
    version8: bool,
) -> Outcome {
    if outer != 0 {
        return Outcome::Return(0x8004_0110);
    }
    if let Some(refused) = clear_output(e, output) {
        return refused;
    }
    if iid != adv_os::com::IUNKNOWN && iid != IID_DEVICE && !(version8 && iid == IID_DEVICE8) {
        return Outcome::Return(NO_INTERFACE);
    }
    let kind = Kind::Device {
        initialized: false,
        version8,
    };
    activate_object(e, kind, iid, output)
}
/// Like Windows, a class factory refuses a missing output and clears a given
/// one before checking the interface.
fn clear_output(e: &mut Env<'_>, output: u32) -> Option<Outcome> {
    if output == 0 {
        return Some(Outcome::Return(INVALID));
    }
    e.cpu
        .write_u32(output, 0)
        .err()
        .map(|error| Outcome::Fail(error.to_string()))
}
/// Publish a new `kind` object at `output` through the interface `iid`.
fn activate_object(e: &mut Env<'_>, kind: Kind, iid: [u8; 16], output: u32) -> Outcome {
    let ptr = match object(e, kind, false, None, false) {
        Ok(Some(ptr)) => ptr,
        Ok(None) => return Outcome::Return(OUT_OF_MEMORY),
        Err(error) => return Outcome::Fail(error),
    };
    // The requested interface takes the creation reference, so IUnknown
    // starts with its own count of one.
    let com = e.ext.get::<Sound>().com;
    let target = com.query::<Object>(&mut e.sys.objects, ptr, iid);
    release(e, ptr);
    let Ok(target) = target else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    if let Err(error) = e.cpu.write_u32(output, target) {
        release(e, target);
        return Outcome::Fail(error.to_string());
    }
    Outcome::Return(0)
}
fn alloc(e: &mut Env<'_>, len: u32) -> Option<u32> {
    if let Some(allocator) = e.ext.get::<Sound>().host.allocator {
        return (allocator.allocate)(e, len);
    }
    let heaps = e.ext.get_mut::<Heaps>();
    heaps.alloc(e.cpu, &mut e.sys.vm, heaps.process_heap, len, true)
}
fn free(e: &mut Env<'_>, ptr: u32) {
    if let Some(allocator) = e.ext.get::<Sound>().host.allocator {
        return (allocator.free)(e, ptr);
    }
    let heaps = e.ext.get_mut::<Heaps>();
    heaps.free(e.cpu, &mut e.sys.vm, heaps.process_heap, ptr);
}

/// Signal position notifications on the calling thread.
fn notify(e: &mut Env<'_>, handles: Vec<u32>) -> Result<(), String> {
    match e.ext.get::<Sound>().host.events {
        Some(events) => handles
            .into_iter()
            .try_for_each(|handle| (events.signal)(e, handle)),
        None => {
            for handle in handles {
                e.sys
                    .set_event_with_priority(handle, adv_machine::WakePriority::Audio);
            }
            Ok(())
        }
    }
}
fn release(e: &mut Env<'_>, ptr: u32) -> u32 {
    let s = e.ext.get_mut::<Sound>();
    let Some(released) = s.com.release::<Object>(&mut e.sys.objects, ptr) else {
        return 0;
    };
    let Some(destroyed) = released.destroyed else {
        return released.references;
    };
    retire(e, destroyed);
    0
}
/// Free what a destroyed object held. A device ends its primary buffer.
fn retire(e: &mut Env<'_>, destroyed: adv_abi::com::Destroyed<Object>) {
    let primary = destroyed.value.primary;
    if primary != 0 {
        let com = e.ext.get::<Sound>().com;
        if let Some(id) = com.identity::<Object>(&e.sys.objects, primary)
            && let Some(Some(ended)) = com.release_internal(&mut e.sys.objects, id)
        {
            retire(e, ended);
        }
    }
    let s = e.ext.get_mut::<Sound>();
    if let Some(buffer) = destroyed.value.buffer {
        s.buffer_ids.remove(&buffer.audio_id);
        if let Some(storage) = buffer.storage {
            let queued = s.audio.remove_pcm(buffer.audio_id);
            s.pending_release
                .insert(buffer.audio_id, (storage.id, queued));
            if let Some(record) = s.storage_records.get_mut(&storage.id) {
                record.live_buffers = record.live_buffers.saturating_sub(1);
                record.pending_voices.insert(buffer.audio_id);
            }
        }
    }
    // Retire later allocations first so failed creation restores the free-list head.
    let mut interfaces = destroyed.interfaces;
    interfaces.sort_by_key(|pointer| *pointer == destroyed.value.pointer);
    for pointer in interfaces {
        free(e, pointer);
    }
}
/// An interface pointer whose method table is `INTERFACES[table]`.
fn interface(e: &mut Env<'_>, table: usize) -> Result<Option<u32>, String> {
    let Some(ptr) = alloc(e, 8) else {
        return Ok(None);
    };
    if let Err(error) = e.cpu.write_u32(ptr, e.ext.get::<Sound>().tables[table]) {
        free(e, ptr);
        return Err(error.to_string());
    }
    Ok(Some(ptr))
}
/// The 3D interface a buffer created with `flags` exposes, by table index:
/// every primary buffer the listener, a secondary buffer with `CTRL_3D` its
/// 3D control.
fn spatial_interface(flags: u32) -> Option<(usize, [u8; 16])> {
    if flags & 1 != 0 {
        Some((3, IID_LISTENER))
    } else if flags & CTRL_3D != 0 {
        Some((4, IID_BUFFER_3D))
    } else {
        None
    }
}
/// `primary` buffers have no IDirectSoundBuffer8, as on Windows.
fn object(
    e: &mut Env<'_>,
    kind: Kind,
    with_notify: bool,
    spatial: Option<(usize, [u8; 16])>,
    primary: bool,
) -> Result<Option<u32>, String> {
    let i = match kind {
        Kind::Device { .. } => 0,
        Kind::Buffer => 1,
        Kind::Capture => 6,
        Kind::Duplex => 7,
        Kind::Notify(_) | Kind::Spatial(_) | Kind::Properties => {
            unreachable!("aliases belong to the buffer")
        }
    };
    let Some(ptr) = interface(e, i)? else {
        return Ok(None);
    };
    // Like Windows, the IUnknown of every non-buffer object and every buffer
    // alias keep their own reference counts. IUnknown reuses its object's
    // method table.
    let separate = if i != 1 {
        [Some((i, adv_os::com::IUNKNOWN)), None, None]
    } else {
        [
            Some((5, IID_PROPERTIES)),
            with_notify.then_some((2, IID_NOTIFY)),
            spatial,
        ]
    };
    let mut aliases = Vec::new();
    for (table, iid) in separate.into_iter().flatten() {
        match interface(e, table) {
            Ok(Some(alias)) => aliases.push((alias, iid)),
            failed => {
                for &(alias, _) in &aliases {
                    free(e, alias);
                }
                free(e, ptr);
                return failed.map(|_| None);
            }
        }
    }
    let alias_of = |iid: [u8; 16]| {
        aliases
            .iter()
            .find(|&&(_, known)| known == iid)
            .map_or(0, |&(alias, _)| alias)
    };
    let (notify, spatial, properties) = (
        alias_of(IID_NOTIFY),
        spatial.map_or(0, |(_, iid)| alias_of(iid)),
        alias_of(IID_PROPERTIES),
    );
    let com = e.ext.get::<Sound>().com;
    let (iid, iid8) = match kind {
        Kind::Device { version8, .. } => (IID_DEVICE, version8.then_some(IID_DEVICE8)),
        Kind::Buffer => (IID_BUFFER, (!primary).then_some(IID_BUFFER8)),
        _ => (capture::primary(kind), None),
    };
    let Some(id) = com.create(
        &mut e.sys.objects,
        ptr,
        iid,
        Object {
            kind,
            pointer: ptr,
            primary: 0,
            level: NORMAL,
            notify,
            spatial,
            properties,
            buffer: None,
        },
    ) else {
        for &(alias, _) in &aliases {
            free(e, alias);
        }
        free(e, ptr);
        return Ok(None);
    };
    if let Some(iid8) = iid8
        && !com.register_interface(&mut e.sys.objects, id, iid8, ptr)
    {
        for &(alias, _) in &aliases {
            free(e, alias);
        }
        release(e, ptr);
        return Ok(None);
    }
    for (at, &(alias, iid)) in aliases.iter().enumerate() {
        if !com.register_separate(&mut e.sys.objects, id, iid, alias) {
            // Registered aliases are released with the owner. A failed
            // registration leaves the remaining allocations outside the table
            // and the unpublished owner holds one ref.
            for &(rest, _) in &aliases[at..] {
                free(e, rest);
            }
            release(e, ptr);
            return Ok(None);
        }
    }
    com.enable_guest(e, id);
    Ok(Some(ptr))
}
/// The shared buffer always owns an empty effects chain. Nonempty requests fail
/// without publishing an effect object or discarding a requested DSP as success.
fn empty_fx(e: &mut Env<'_>, pointer: u32, name: &str) -> Result<u32, CallError> {
    let args: [u32; 5] = std::array::from_fn(|i| e.arg(i as u32));
    let com = e.ext.get::<Sound>().com;
    let Some(buffer) = com
        .get::<Object>(&e.sys.objects, pointer)
        .and_then(|object| object.buffer.as_ref())
    else {
        return Ok(INVALID);
    };
    let (flags, len, format) = (buffer.flags, buffer.len, buffer.format);
    if flags & CTRL_FX == 0 {
        return Ok(CONTROL_UNAVAILABLE);
    }
    if name == "GetObjectInPath" {
        if args[1] == 0 || args[3] == 0 || args[4] == 0 {
            return Ok(INVALID);
        }
        for address in [args[1], args[3]] {
            check_range(e.cpu, address, 16, Prot::READ)?;
        }
        check_range(e.cpu, args[4], 4, Prot::WRITE)?;
        // The native empty-chain failure preserves *ppObject, including a
        // caller's sentinel. No interface reference or COM header is allocated.
        return Ok(OBJECT_NOT_FOUND);
    }
    let playing = buffer.playing
        && (buffer.looping
            || buffer.len == 0
            || buffer.progress(e.sys.clock.now_us()) < u64::from(buffer.len));
    if playing || !buffer.locks.is_empty() {
        return Ok(INVALID_CALL);
    }
    let count = args[1];
    // Like Windows, a count and its arrays come together or not at all.
    if (count == 0) != (args[2] == 0) || (count == 0 && args[3] != 0) {
        return Ok(INVALID);
    }
    if count == 0 {
        // No DSP, interface, array or per-effect allocation exists to retire.
        return Ok(0);
    }
    let api = "dsound.dll!IDirectSoundBuffer8::SetFX";
    if count > MAX_FX_DESCRIPTORS {
        adv_abi::warn_unavailable(
            e,
            api,
            "effect descriptor count exceeds the bounded 64-effect profile; no chain was changed",
        );
        return Ok(UNSUPPORTED);
    }
    if args[2] == 0 {
        return Ok(INVALID);
    }
    check_range(e.cpu, args[2], count * 32, Prot::READ)?;
    if args[3] != 0 {
        check_range(e.cpu, args[3], count * 4, Prot::WRITE)?;
    }
    let mut registered_class = false;
    for index in 0..count {
        let mut descriptor = [0; 32];
        e.cpu.read(args[2] + index * 32, &mut descriptor)?;
        let word = |offset| u32::from_le_bytes(descriptor[offset..offset + 4].try_into().unwrap());
        if word(0) != 32 || word(4) & !3 != 0 || word(4) == 3 || word(24) != 0 || word(28) != 0 {
            return Ok(INVALID);
        }
        let class: [u8; 16] = descriptor[8..24].try_into().unwrap();
        registered_class |= e
            .ext
            .try_get::<adv_os::com::ClassFactories>()
            .is_some_and(|factories| factories.get(&class).is_some());
    }
    if args[3] != 0 {
        for index in 0..count {
            e.cpu.write_u32(args[3] + index * 4, 5)?; // DSFXR_UNKNOWN
        }
    }
    let hr = if registered_class {
        UNSUPPORTED
    } else {
        CLASS_NOT_REGISTERED
    };
    adv_abi::warn_unavailable(
        e,
        api,
        &format!(
            "nonempty effect DSP is unavailable; chain remains empty: count={count}, flags=0x{flags:08x}, bytes={len}, PCM rate={}, channels={}, bits={}, HRESULT=0x{hr:08x}",
            format.rate, format.channels, format.bits,
        ),
    );
    Ok(hr)
}

fn result(e: &mut Env<'_>) -> Result<u32, CallError> {
    let fallback: String;
    let name = match method_name(e.sys.thunks.get(e.thunk).f.data) {
        Some(name) => name,
        None => {
            fallback = e.sys.thunks.get(e.thunk).name.clone();
            fallback.rsplit("::").next().unwrap_or("")
        }
    };
    let a = e.arg(0);
    let b = e.arg(1);
    let c = e.arg(2);
    let now = e
        .ext
        .get::<Sound>()
        .playback_clock
        .now_us(e.sys.clock.now_us());
    if e.ext.get::<Sound>().trace.is_some() {
        let args: [u32; 8] = std::array::from_fn(|i| e.arg(i as u32));
        let ctx = e.context;
        let caller = e.caller();
        let files: Vec<_> = if matches!(name, "Play" | "Stop" | "SetCurrentPosition" | "Release") {
            e.sys
                .objects
                .hosts::<adv_os::vfs::FileObj>()
                .map(|(handle, file)| {
                    let native = &file.file;
                    (
                        handle,
                        file.guest_path.clone(),
                        native.stream_position().ok(),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let s = e.ext.get_mut::<Sound>();
        let snapshot = s.buffer(&e.sys.objects, a).map(|buf| {
            (
                buf.storage_addr(),
                buf.len,
                buf.playing,
                buf.base,
                buf.queued_frames,
            )
        });
        let connected = s.audio.device_connected();
        let cursor = s
            .buffer(&e.sys.objects, a)
            .map(|buf| buf.cursor(now, connected));
        if let Some(trace) = s.trace.as_mut() {
            let _ = writeln!(
                trace,
                "api us={now} ctx={ctx} caller={caller:08x} method={name} args={args:08x?} buffer={snapshot:?} cursor={cursor:?} files={files:?}"
            );
            if matches!(name, "Play" | "Stop" | "Release") {
                let _ = trace.flush();
            }
        }
    }
    if matches!(name, "#1" | "DirectSoundCreate" | "DirectSoundCreate8") {
        e.cpu.write_u32(b, 0)?;
        if c != 0 {
            return Ok(0x80040110);
        }
        if let Err(hr) = enumeration::check_playback_device(e, a) {
            return Ok(hr);
        }
        let Some(obj) = object(
            e,
            Kind::Device {
                initialized: true,
                version8: name == "DirectSoundCreate8",
            },
            false,
            None,
            false,
        )?
        else {
            return Ok(OUT_OF_MEMORY);
        };
        e.cpu.write_u32(b, obj)?;
        return Ok(0);
    }
    if let Some(hr) = capture::create(e, name)? {
        return Ok(hr);
    }
    let com = e.ext.get::<Sound>().com;
    let Some(obj) = com.get::<Object>(&e.sys.objects, a) else {
        if name == "CreateSoundBuffer" {
            count_create_failure(e, CreateFailure::InvalidObject);
        }
        return Ok(INVALID);
    };
    let kind = if a == obj.notify {
        Kind::Notify(obj.pointer)
    } else if a == obj.spatial {
        Kind::Spatial(obj.pointer)
    } else if a == obj.properties {
        Kind::Properties
    } else {
        obj.kind
    };
    if name == "AddRef" {
        return Ok(com.add_ref::<Object>(&mut e.sys.objects, a).unwrap_or(0));
    }
    if name == "Release" {
        return Ok(release(e, a));
    }
    if name == "QueryInterface" {
        e.cpu.write_u32(c, 0)?;
        let mut iid = [0; 16];
        e.cpu.read(b, &mut iid)?;
        let ptr = match com.query::<Object>(&mut e.sys.objects, a, iid) {
            Ok(ptr) => ptr,
            Err(QueryError::NoInterface) => return Ok(NO_INTERFACE),
            Err(QueryError::ReferenceLimit) => return Ok(OUT_OF_MEMORY),
            Err(QueryError::InvalidObject) => return Ok(INVALID),
        };
        e.cpu.write_u32(c, ptr)?;
        return Ok(0);
    }
    match kind {
        Kind::Properties => return Ok(PROPERTY_UNSUPPORTED),
        Kind::Capture | Kind::Duplex => return capture::method(e, kind, name),
        _ => {}
    }
    if let Kind::Device {
        initialized,
        version8,
    } = kind
    {
        if name == "Initialize" {
            if initialized {
                return Ok(0x88780082);
            }
            if let Err(hr) = enumeration::check_playback_device(e, b) {
                return Ok(hr);
            }
            com.get_mut::<Object>(&mut e.sys.objects, a).unwrap().kind = Kind::Device {
                initialized: true,
                version8,
            };
            return Ok(0);
        }
        if !initialized {
            if name == "CreateSoundBuffer" {
                count_create_failure(e, CreateFailure::Uninitialized);
            }
            return Ok(0x887800aa);
        }
        return match name {
            "CreateSoundBuffer" => {
                if e.arg(3) != 0 {
                    count_create_failure(e, CreateFailure::Aggregation);
                    return Ok(0x80040110);
                }
                check_range(e.cpu, b, 4, Prot::READ)?;
                let size = e.cpu.read_u32(b)?;
                if !matches!(size, 20 | 36) {
                    e.cpu.write_u32(c, 0)?;
                    count_create_failure(e, CreateFailure::Description);
                    return Ok(INVALID);
                }
                check_range(e.cpu, b, size, Prot::READ)?;
                let flags = e.cpu.read_u32(b + 4)?;
                let fx = flags & CTRL_FX != 0;
                check_range(e.cpu, c, 4, Prot::WRITE)?;
                if !fx {
                    e.cpu.write_u32(c, 0)?;
                }
                // Software PCM supports 3D and an empty FX chain, without
                // hardware voices or effect-DSP constructors. Like Windows,
                // a primary buffer ignores DSBCAPS_LOCHARDWARE.
                let ignored = if flags & 1 != 0 { 0x4 } else { 0 };
                let unsupported = flags
                    & !ignored
                    & !(0x1
                        | 0x2
                        | 0x8
                        | CTRL_3D
                        | 0x20
                        | 0x40
                        | 0x80
                        | 0x100
                        | CTRL_FX
                        | 0x4000
                        | 0x8000
                        | 0x10000
                        | MUTE_3D_AT_MAX_DISTANCE
                        | LOC_DEFER
                        | 0x80000);
                if flags & LOC_DEFER != 0 && flags & 0xc != 0 {
                    count_create_failure(e, CreateFailure::Flags);
                    return Ok(INVALID); // Deferred and fixed allocation are mutually exclusive.
                }
                if flags & (CTRL_3D | MUTE_3D_AT_MAX_DISTANCE) == MUTE_3D_AT_MAX_DISTANCE {
                    count_create_failure(e, CreateFailure::Flags);
                    return Ok(INVALID);
                }
                if unsupported != 0 {
                    count_create_failure(e, CreateFailure::Flags);
                    let api = format!("dsound.dll!{}", e.sys.thunks.get(e.thunk).name);
                    adv_abi::warn_unavailable(
                        e,
                        &api,
                        &format!(
                            "software PCM buffer flags are unsupported: flags=0x{flags:08x}, unsupported_mask=0x{unsupported:08x}; hardware voices are unavailable (HRESULT=0x80004001)"
                        ),
                    );
                    return Ok(UNSUPPORTED);
                }
                let len = e.cpu.read_u32(b + 8)?;
                let fp = e.cpu.read_u32(b + 16)?;
                let primary = flags & 1 != 0;
                if fx && (!version8 || primary) {
                    count_create_failure(e, CreateFailure::Effects);
                    return Ok(if !version8 { 0x887800be } else { INVALID });
                }
                if fx {
                    check_range(e.cpu, fp, 16, Prot::READ)?;
                }
                let format = if primary {
                    if fp != 0 {
                        count_create_failure(e, CreateFailure::Format);
                        return Ok(INVALID);
                    }
                    // Each device has one primary buffer, and later requests
                    // return it whatever they describe.
                    let existing = com
                        .get::<Object>(&e.sys.objects, a)
                        .map_or(0, |o| o.primary);
                    if existing != 0 {
                        if com
                            .add_ref::<Object>(&mut e.sys.objects, existing)
                            .is_none()
                        {
                            count_create_failure(e, CreateFailure::ComAllocation);
                            return Ok(OUT_OF_MEMORY);
                        }
                        e.cpu.write_u32(c, existing)?;
                        return Ok(0);
                    }
                    Format::default()
                } else {
                    match secondary_format(e.cpu, fp)? {
                        Ok(f) => f,
                        Err(hr) => {
                            count_create_failure(e, CreateFailure::Format);
                            return Ok(hr);
                        }
                    }
                };
                let format_bytes = if primary {
                    format.bytes()
                } else {
                    described(e.cpu, fp)?
                };
                let level = com
                    .get::<Object>(&e.sys.objects, a)
                    .map_or(NORMAL, |o| o.level);
                // DirectSound 8 takes 3D sources in mono and without pan
                // control; earlier versions take either.
                if version8
                    && !primary
                    && flags & CTRL_3D != 0
                    && (format.channels != 1 || flags & CTRL_PAN != 0)
                {
                    count_create_failure(e, CreateFailure::Format);
                    return Ok(INVALID);
                }
                if (!primary && (len == 0 || len > DSBSIZE_MAX)) || (primary && len != 0) {
                    count_create_failure(e, CreateFailure::Size);
                    return Ok(INVALID);
                }
                // Like Windows, a length between whole frames rounds up to one.
                let len = len.next_multiple_of(format.align().max(1));
                if fx {
                    if e.cpu.read_u32(fp + 8)? != format.rate * format.align() {
                        count_create_failure(e, CreateFailure::Format);
                        return Ok(0x88780064); // DSERR_BADFORMAT, no publication.
                    }
                    // Effects take 8- or 16-bit PCM, as on Windows.
                    if !matches!(format.bits, 8 | 16) || format.float {
                        count_create_failure(e, CreateFailure::Effects);
                        let api = format!("dsound.dll!{}", e.sys.thunks.get(e.thunk).name);
                        adv_abi::warn_unavailable(
                            e,
                            &api,
                            &format!(
                                "CTRLFX empty-chain profile requires 8- or 16-bit PCM: flags=0x{flags:08x}, bytes={len}, rate={}, channels={}, bits={} (HRESULT=0x80004001)",
                                format.rate, format.channels, format.bits,
                            ),
                        );
                        return Ok(UNSUPPORTED);
                    }
                    if u64::from(len) * 1000
                        < u64::from(format.rate) * u64::from(format.align()) * 150
                    {
                        count_create_failure(e, CreateFailure::Effects);
                        return Ok(0x887800b4); // DSERR_BUFFERTOOSMALL; preserve output.
                    }
                    e.cpu.write_u32(c, 0)?;
                }
                let audio_id = e.ext.get::<Sound>().next_audio_id;
                let Some(next_audio_id) = e.ext.get::<Sound>().next_source_id() else {
                    count_create_failure(e, CreateFailure::SourceId);
                    return Ok(OUT_OF_MEMORY);
                };
                let Some(ptr) = object(
                    e,
                    Kind::Buffer,
                    flags & 0x100 != 0,
                    spatial_interface(flags),
                    primary,
                )
                .inspect_err(|_| count_create_failure(e, CreateFailure::ComAllocation))?
                else {
                    count_create_failure(e, CreateFailure::ComAllocation);
                    return Ok(OUT_OF_MEMORY);
                };
                let (base, region) = if primary {
                    (0, None)
                } else {
                    let mapped_len = adv_machine::vm::align_up(len, 4096);
                    let Some(base) = e.sys.vm.reserve(mapped_len) else {
                        count_create_failure(e, CreateFailure::GuestReservation);
                        release(e, ptr);
                        return Ok(OUT_OF_MEMORY);
                    };
                    let region = match e.cpu.map_shared_audio(base, mapped_len) {
                        Ok(region) => region,
                        Err(error) => {
                            count_create_failure(e, CreateFailure::SharedMapping);
                            let _ = e.sys.vm.free(e.cpu, base);
                            release(e, ptr);
                            return Err(CallError::Fail(format!("shared audio mapping: {error}")));
                        }
                    };
                    (base, Some(region))
                };
                if !primary && format.bits == 8 {
                    const SILENCE_CHUNK: [u8; 4096] = [128; 4096];
                    let mut written = 0u32;
                    let mut write_err = None;
                    while written < len {
                        let chunk = (len - written).min(SILENCE_CHUNK.len() as u32) as usize;
                        if let Err(error) = e.cpu.write(base + written, &SILENCE_CHUNK[..chunk]) {
                            write_err = Some(error);
                            break;
                        }
                        written += chunk as u32;
                    }
                    if let Some(error) = write_err {
                        count_create_failure(e, CreateFailure::PcmInitialization);
                        e.sys
                            .vm
                            .free(e.cpu, base)
                            .map_err(|error| error.to_string())?;
                        release(e, ptr);
                        return Err(CallError::Fail(error.to_string()));
                    }
                }
                let s = e.ext.get_mut::<Sound>();
                let spatial = (!primary && flags & CTRL_3D != 0)
                    .then(|| Deferred::new(Source::new(format.rate)));
                let gain = spatial
                    .as_ref()
                    .and_then(|source| {
                        spatial::output(
                            &s.listener.applied,
                            &source.applied,
                            0,
                            flags & MUTE_3D_AT_MAX_DISTANCE != 0,
                        )
                    })
                    .map_or([1.0; 2], |output| output.gains);
                let voice = region
                    .as_ref()
                    .map(|region| {
                        s.audio.add_ring_with_gain(
                            audio_id,
                            RingConfig {
                                view: region.read_alias.clone(),
                                bytes: len,
                                channels: format.channels,
                                bits: format.bits,
                                float: format.float,
                                frequency: format.rate,
                                output_rate: 44100,
                                notifications: Vec::new(),
                            },
                            gain,
                        )
                    })
                    .transpose();
                let voice = match voice {
                    Ok(voice) => voice,
                    Err(error) => {
                        if let Some(trace) = s.trace.as_mut() {
                            let _ = writeln!(trace, "create-buffer rejected: {error}");
                        }
                        count_create_failure(e, CreateFailure::MixerAdmission);
                        // add_ring publishes nothing on failure, so there is no
                        // callback-owned alias requiring deferred retirement.
                        if base != 0 {
                            e.sys
                                .vm
                                .free(e.cpu, base)
                                .map_err(|error| error.to_string())?;
                        }
                        release(e, ptr);
                        return Ok(OUT_OF_MEMORY);
                    }
                };
                s.next_audio_id = next_audio_id;
                let sample_storage = region.map(|region| {
                    let storage_id = s.next_storage_id;
                    s.next_storage_id += 1;
                    s.storage_records.insert(
                        storage_id,
                        StorageRecord {
                            addr: base,
                            live_buffers: 1,
                            pending_voices: std::collections::BTreeSet::new(),
                        },
                    );
                    SampleStorage {
                        id: storage_id,
                        addr: base,
                        len,
                        read_alias: region.read_alias,
                    }
                });
                let id = com.identity::<Object>(&e.sys.objects, ptr).unwrap();
                com.get_identity_mut(&mut e.sys.objects, id).unwrap().buffer = Some(Buffer {
                    audio_id,
                    voice,
                    playback_clock: s.playback_clock.clone(),
                    generation: 0,
                    storage: sample_storage,
                    len,
                    flags,
                    format,
                    described: format_bytes,
                    level,
                    frequency: format.rate,
                    volume: 0,
                    pan: 0,
                    spatial,
                    playing: false,
                    looping: false,
                    retuned: false,
                    min_lead_bytes: 0,
                    base: 0,
                    anchor: now,
                    last_play_us: std::sync::atomic::AtomicU64::new(0),
                    queued_frames: 0,
                    notice_bytes: 0,
                    notifications: Vec::new(),
                    acquired: false,
                    locks: Vec::new(),
                    trace_pcm: None,
                    trace_generation: 0,
                    trace_chunks: None,
                });
                s.buffer_ids.insert(audio_id, id);
                if primary {
                    // The device keeps its primary buffer at zero references.
                    if !com.retain_internal(&mut e.sys.objects, id) {
                        count_create_failure(e, CreateFailure::ComAllocation);
                        release(e, ptr);
                        return Ok(OUT_OF_MEMORY);
                    }
                    com.get_mut::<Object>(&mut e.sys.objects, a)
                        .unwrap()
                        .primary = ptr;
                }
                e.cpu.write_u32(c, ptr)?;
                Ok(0)
            }
            "DuplicateSoundBuffer" => {
                if c == 0 {
                    return Ok(INVALID);
                }
                e.cpu.write_u32(c, 0)?;
                if b == 0 {
                    return Ok(INVALID);
                }
                let Some(orig_id) = com.identity::<Object>(&e.sys.objects, b) else {
                    return Ok(INVALID);
                };
                let (
                    orig_storage,
                    orig_len,
                    orig_flags,
                    orig_format,
                    orig_vol,
                    orig_pan,
                    orig_freq,
                    orig_spatial,
                ) = match com
                    .get_identity(&e.sys.objects, orig_id)
                    .and_then(|o| o.buffer.as_ref())
                {
                    Some(buf) => (
                        buf.storage.clone(),
                        buf.len,
                        buf.flags,
                        buf.format,
                        buf.volume,
                        buf.pan,
                        buf.frequency,
                        buf.spatial.map(|source| Deferred::new(source.applied)),
                    ),
                    None => return Ok(INVALID),
                };
                if orig_flags & (1 | CTRL_FX) != 0 {
                    // Cannot duplicate primary or effects-capable buffers.
                    return Ok(INVALID_CALL);
                }
                let Some(sample_storage) = orig_storage else {
                    return Ok(INVALID_CALL);
                };
                let audio_id = e.ext.get::<Sound>().next_audio_id;
                let Some(next_audio_id) = e.ext.get::<Sound>().next_source_id() else {
                    return Ok(OUT_OF_MEMORY);
                };
                let Some(ptr) = object(
                    e,
                    Kind::Buffer,
                    orig_flags & 0x100 != 0,
                    spatial_interface(orig_flags),
                    false,
                )?
                else {
                    return Ok(OUT_OF_MEMORY);
                };
                let s = e.ext.get_mut::<Sound>();
                let orig_described = com
                    .get_identity(&e.sys.objects, orig_id)
                    .and_then(|o| o.buffer.as_ref())
                    .map_or_else(|| orig_format.bytes(), |b| b.described.clone());
                let storage_id = sample_storage.id;
                let view = sample_storage.read_alias.clone();
                let mut dup_buffer = Buffer {
                    audio_id,
                    voice: None,
                    playback_clock: s.playback_clock.clone(),
                    generation: 0,
                    storage: Some(sample_storage),
                    len: orig_len,
                    flags: orig_flags,
                    format: orig_format,
                    described: orig_described,
                    level: NORMAL,
                    frequency: orig_freq,
                    volume: orig_vol,
                    pan: orig_pan,
                    spatial: orig_spatial,
                    playing: false,
                    looping: false,
                    retuned: false,
                    min_lead_bytes: 0,
                    base: 0,
                    anchor: now,
                    last_play_us: std::sync::atomic::AtomicU64::new(0),
                    queued_frames: 0,
                    notice_bytes: 0,
                    notifications: Vec::new(),
                    acquired: false,
                    locks: Vec::new(),
                    trace_pcm: None,
                    trace_generation: 0,
                    trace_chunks: None,
                };
                let voice = match s.audio.add_ring_with_gain(
                    audio_id,
                    RingConfig {
                        view,
                        bytes: orig_len,
                        channels: orig_format.channels,
                        bits: orig_format.bits,
                        float: orig_format.float,
                        frequency: orig_freq,
                        output_rate: 44100,
                        notifications: Vec::new(),
                    },
                    mix(&s.listener.applied, &dup_buffer).0,
                ) {
                    Ok(voice) => voice,
                    Err(error) => {
                        if let Some(trace) = s.trace.as_mut() {
                            let _ = writeln!(trace, "duplicate-buffer rejected: {error}");
                        }
                        release(e, ptr);
                        return Ok(OUT_OF_MEMORY);
                    }
                };
                s.next_audio_id = next_audio_id;
                if let Some(record) = s.storage_records.get_mut(&storage_id) {
                    record.live_buffers += 1;
                }
                dup_buffer.voice = Some(voice);
                let id = com.identity::<Object>(&e.sys.objects, ptr).unwrap();
                com.get_identity_mut(&mut e.sys.objects, id).unwrap().buffer = Some(dup_buffer);
                s.buffer_ids.insert(audio_id, id);
                e.cpu.write_u32(c, ptr)?;
                Ok(0)
            }
            "GetCaps" => {
                if e.cpu.read_u32(b)? < 96 {
                    return Ok(INVALID);
                }
                let mut caps = [0u8; 96];
                for (off, value) in [(0, 96u32), (4, 0xf3f), (8, 100), (12, 200000), (16, 1)] {
                    caps[off..off + 4].copy_from_slice(&value.to_le_bytes());
                }
                e.cpu.write(b, &caps)?;
                Ok(0)
            }
            "SetCooperativeLevel" => {
                if !(1..=4).contains(&c) {
                    return Ok(INVALID);
                }
                let device = com.get_mut::<Object>(&mut e.sys.objects, a).unwrap();
                device.level = c;
                let primary = device.primary;
                if let Some(buffer) = com
                    .get_mut::<Object>(&mut e.sys.objects, primary)
                    .and_then(|o| o.buffer.as_mut())
                {
                    buffer.level = c;
                }
                Ok(0)
            }
            "GetSpeakerConfig" => {
                e.cpu.write_u32(b, 4)?;
                Ok(0)
            }
            "SetSpeakerConfig" => Ok(if b & 0xff == 4 { 0 } else { UNSUPPORTED }),
            "Compact" => Ok(
                if com.get::<Object>(&e.sys.objects, a).unwrap().level == NORMAL {
                    PRIORITY_NEEDED
                } else {
                    0
                },
            ),
            "VerifyCertification" => {
                e.cpu.write_u32(b, 1)?;
                Ok(0)
            }
            _ => Err(CallError::Fail(format!(
                "unimplemented audio method {}",
                e.sys.thunks.get(e.thunk).name
            ))),
        };
    }
    if let Kind::Notify(parent) = kind {
        if name != "SetNotificationPositions" {
            return Err(CallError::Fail(format!(
                "unimplemented audio method {}",
                e.sys.thunks.get(e.thunk).name
            )));
        }
        if b > 1024 {
            return Ok(INVALID);
        }
        let buffer = e.ext.get::<Sound>().buffer(&e.sys.objects, parent).unwrap();
        let len = buffer.len;
        if buffer.playing {
            return Ok(INVALID_CALL);
        }
        let mut entries = Vec::new();
        for i in 0..b {
            let offset = e.cpu.read_u32(c + i * 8)?;
            let handle = e.cpu.read_u32(c + i * 8 + 4)?;
            let event = match e.ext.get::<Sound>().host.events {
                Some(events) => (events.valid)(e, handle),
                None => matches!(
                    e.sys.objects.get(handle),
                    Some(adv_machine::Object::Event { .. })
                ),
            };
            if (offset != u32::MAX && offset >= len) || !event {
                return Ok(INVALID);
            }
            entries.push((offset, handle));
        }
        let buffer = com
            .get_mut::<Object>(&mut e.sys.objects, parent)
            .unwrap()
            .buffer
            .as_mut()
            .unwrap();
        buffer.notifications = entries;
        let s = e.ext.get_mut::<Sound>();
        s.audio
            .set_notifications(buffer.audio_id, buffer.notifications.clone());
        if let Some(trace) = s.trace.as_mut() {
            let _ = writeln!(
                trace,
                "notifications us={now} id={parent:08x} entries={:?}",
                buffer.notifications
            );
        }
        return Ok(0);
    }
    if let Kind::Spatial(parent) = kind {
        return spatial_call(e, name, parent, now);
    }
    if matches!(name, "SetFX" | "GetObjectInPath") {
        return empty_fx(e, a, name);
    }
    if name == "AcquireResources" {
        let flags = com
            .get::<Object>(&e.sys.objects, a)
            .unwrap()
            .buffer
            .as_ref()
            .unwrap()
            .flags;
        if flags & LOC_DEFER == 0 {
            return Ok(INVALID_CALL);
        }
        if b & !6 != 0 || b == 6 || c != 0 {
            return Ok(INVALID);
        }
        if b == 2 {
            adv_abi::warn_unavailable(
                e,
                "dsound.dll!IDirectSoundBuffer8::AcquireResources",
                "deferred hardware voices are unavailable",
            );
            return Ok(INVALID_CALL);
        }
        // The software PCM backing is already reserved and the FX chain is
        // empty. No hardware/DSP resource is claimed and nothing starts playing.
        let object = com.get_mut::<Object>(&mut e.sys.objects, a).unwrap();
        object.buffer.as_mut().unwrap().acquired = true;
        return Ok(0);
    }
    if name == "Play" {
        let flags = com
            .get::<Object>(&e.sys.objects, a)
            .unwrap()
            .buffer
            .as_ref()
            .unwrap()
            .flags;
        let allocation = e.arg(3) & !1;
        if b != 0
            || (flags & LOC_DEFER == 0 && (c != 0 || allocation != 0))
            || !matches!(allocation, 0 | 2 | 4)
        {
            return Ok(INVALID);
        }
        if allocation == 2 {
            adv_abi::warn_unavailable(
                e,
                "dsound.dll!IDirectSoundBuffer8::Play",
                "deferred hardware voices are unavailable",
            );
            return Ok(INVALID_CALL);
        }
    }
    let args: [u32; 8] = std::array::from_fn(|i| e.arg(i as u32));
    if matches!(name, "GetCurrentPosition" | "GetStatus") {
        e.sys.poll_observation(adv_machine::Observation::Clock);
    }
    let s = e.ext.get_mut::<Sound>();
    let buf = com
        .get_mut::<Object>(&mut e.sys.objects, a)
        .unwrap()
        .buffer
        .as_mut()
        .unwrap();
    let value = match name {
        "GetCaps" => {
            if e.cpu.read_u32(b)? < 20 {
                return Ok(INVALID);
            }
            let flags = if buf.flags & LOC_DEFER != 0 {
                buf.flags
            } else {
                buf.flags | 8
            };
            for (i, v) in [20, flags, buf.len, 0, 0].into_iter().enumerate() {
                e.cpu.write_u32(b + i as u32 * 4, v)?;
            }
            0
        }
        "GetCurrentPosition" => {
            let (play, write) = buf.cursors(now, s.audio.device_connected());
            if b != 0 {
                e.cpu.write_u32(b, play)?;
            }
            if c != 0 {
                e.cpu.write_u32(c, write)?;
            }
            0
        }
        "GetFormat" => {
            let bytes = buf.described.clone();
            let needed = bytes.len() as u32;
            if args[3] != 0 {
                e.cpu.write_u32(args[3], needed)?;
            }
            if b != 0 {
                if c < needed {
                    return Ok(INVALID);
                }
                e.cpu.write(b, &bytes)?;
            }
            0
        }
        "GetVolume" | "GetPan" | "GetFrequency" | "GetStatus" => {
            // Like Windows, volume and pan need their controls before the
            // output is checked, and a primary's frequency is never available.
            let control = match name {
                "GetVolume" => CTRL_VOLUME,
                "GetPan" => CTRL_PAN,
                _ => 0,
            };
            if buf.flags & control != control {
                return Ok(CONTROL_UNAVAILABLE);
            }
            if b == 0 {
                return Ok(INVALID);
            }
            if name == "GetFrequency" && buf.flags & 1 != 0 && buf.flags & CTRL_FREQUENCY == 0 {
                return Ok(CONTROL_UNAVAILABLE);
            }
            let value = match name {
                "GetVolume" => buf.volume as u32,
                "GetPan" => buf.pan as u32,
                "GetFrequency" => buf
                    .spatial
                    .map_or(buf.frequency, |source| source.applied.frequency),
                _ => {
                    u32::from(buf.playing && !buf.finished(now))
                        | if buf.playing && buf.looping { 4 } else { 0 }
                        | if buf.acquired { 0x10 } else { 0 }
                }
            };
            e.cpu.write_u32(b, value)?;
            0
        }
        "SetVolume" => {
            if buf.flags & CTRL_VOLUME == 0 {
                return Ok(CONTROL_UNAVAILABLE);
            }
            if !(-10000..=0).contains(&(b as i32)) {
                return Ok(INVALID);
            }
            buf.volume = b as i32;
            spatialize(&s.audio, &s.listener.applied, buf, now);
            0
        }
        "SetPan" => {
            // A primary checks the control first, a secondary the range.
            let primary = buf.flags & 1 != 0;
            if primary && buf.flags & CTRL_PAN == 0 {
                return Ok(CONTROL_UNAVAILABLE);
            }
            if !(-10000..=10000).contains(&(b as i32)) {
                return Ok(INVALID);
            }
            if buf.flags & CTRL_PAN == 0 {
                return Ok(CONTROL_UNAVAILABLE);
            }
            buf.pan = b as i32;
            spatialize(&s.audio, &s.listener.applied, buf, now);
            0
        }
        "SetFrequency" => {
            if buf.flags & 1 != 0 || buf.flags & CTRL_FREQUENCY == 0 {
                return Ok(CONTROL_UNAVAILABLE);
            }
            let freq = if b == 0 { buf.format.rate } else { b };
            if !(100..=200000).contains(&freq) {
                return Ok(INVALID);
            }
            // A 3D source keeps the requested rate and plays it Doppler-shifted.
            let rate = match buf.spatial.as_mut() {
                Some(source) => {
                    source.set(spatial::IMMEDIATE, |source| source.frequency = freq);
                    mix(&s.listener.applied, buf).1
                }
                None => freq,
            };
            if (buf.spatial.is_none() || rate != buf.frequency) && !retune(&s.audio, buf, rate, now)
            {
                return Ok(INVALID_CALL);
            }
            0
        }
        "SetFormat" => {
            if buf.flags & 1 == 0 {
                return Ok(INVALID_CALL);
            }
            if buf.level == NORMAL {
                return Ok(PRIORITY_NEEDED);
            }
            if b == 0 {
                return Ok(INVALID);
            }
            // Like Windows, the primary keeps any consistent format as given;
            // the mixer's output does not depend on it.
            let bytes = described(e.cpu, b)?;
            let channels = u16::from_le_bytes([bytes[2], bytes[3]]);
            let extensible = bytes[..2] == [0xfe, 0xff];
            let overwide = extensible
                && bytes.len() >= 20
                && u16::from_le_bytes([bytes[18], bytes[19]])
                    > u16::from_le_bytes([bytes[14], bytes[15]]);
            if !consistent(&bytes) || overwide {
                return Ok(INVALID);
            }
            if channels > 2 && !extensible {
                return Ok(ALLOCATED);
            }
            if let Ok(format) = Format::read(e.cpu, b) {
                buf.format = format;
                buf.frequency = format.rate;
            }
            buf.described = bytes;
            0
        }
        "SetCurrentPosition" => {
            if b >= buf.len {
                return Ok(INVALID);
            }
            let base = b / buf.format.align() * buf.format.align();
            let generation = buf.generation.wrapping_add(1);
            if !s.audio.seek_ring(buf.audio_id, base, generation) {
                return Ok(INVALID_CALL);
            }
            buf.base = base;
            buf.anchor = now;
            buf.last_play_us
                .store(0, std::sync::atomic::Ordering::Relaxed);
            buf.retuned = false;
            buf.min_lead_bytes = 0;
            buf.queued_frames = 0;
            buf.notice_bytes = u64::from(buf.base);
            buf.generation = generation;
            0
        }
        "Play" => {
            buf.acquired |= buf.flags & LOC_DEFER != 0;
            let ended = buf.finished(now);
            let starting = !buf.playing || ended;
            let generation = if starting {
                buf.generation.wrapping_add(1)
            } else {
                buf.generation
            };
            let base = if ended { 0 } else { buf.base };
            if starting {
                // A fresh start is a new playback generation. A naturally ended
                // buffer can retain unconsumed PCM in the device latency window;
                // it must not survive reuse of the same DirectSound object.
                if let Some(trace) = s.trace.as_mut() {
                    let mut bytes = vec![0; buf.len as usize];
                    if buf.len != 0 {
                        e.cpu
                            .read(buf.storage_addr(), &mut bytes)
                            .map_err(|error| error.to_string())?;
                    }
                    let hash = bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
                        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
                    });
                    buf.trace_generation += 1;
                    let generation = buf.trace_generation;
                    let _ = writeln!(
                        trace,
                        "start us={now} id={a:08x} generation={generation} storage={:08x} bytes={} hash={hash:016x} base={} loop={} rate={} channels={} bits={}",
                        buf.storage_addr(),
                        buf.len,
                        base,
                        args[3] & 1,
                        buf.frequency,
                        buf.format.channels,
                        buf.format.bits
                    );
                    if buf.len != 0
                        && let Some(dir) = s.trace_pcm_dir.as_ref()
                    {
                        let path = dir.join(format!("{now}-{a:08x}-{generation}-{hash:016x}.pcm"));
                        std::fs::write(&path, &bytes).map_err(|error| {
                            format!("cannot write audio diagnostic {path:?}: {error}")
                        })?;
                        let _ = writeln!(
                            trace,
                            "dump us={now} id={a:08x} generation={generation} path={path:?}"
                        );
                        if s.trace_pcm_chunks {
                            let path = dir.join(format!("chunks-{now}-{a:08x}-{generation}.pcm"));
                            let file = std::fs::File::create(&path).map_err(|error| {
                                format!("cannot write audio chunks {path:?}: {error}")
                            })?;
                            buf.trace_chunks = Some(ChunkDump {
                                writer: std::io::BufWriter::new(file),
                                path,
                                bytes: 0,
                            });
                        }
                    }
                    buf.trace_pcm = Some(bytes);
                    let _ = trace.flush();
                }
                if s.capture_digests && s.digests.len() < 4 && buf.len != 0 {
                    let mut bytes = vec![0; buf.len as usize];
                    e.cpu
                        .read(buf.storage_addr(), &mut bytes)
                        .map_err(|error| error.to_string())?;
                    let hash = bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
                        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
                    });
                    s.digests.push(PcmDigest {
                        sample_rate: buf.format.rate,
                        channels: buf.format.channels,
                        bits_per_sample: buf.format.bits,
                        bytes: buf.len,
                        fnv1a64: hash,
                    });
                }
            }
            let looping = args[3] & 1 != 0;
            if !s
                .audio
                .play_ring_at(buf.audio_id, looping, generation, ended.then_some(0))
            {
                return Ok(INVALID_CALL);
            }
            if starting {
                buf.base = base;
                buf.anchor = now;
                buf.last_play_us
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                buf.retuned = false;
                buf.min_lead_bytes = 0;
                buf.queued_frames = 0;
                buf.notice_bytes = u64::from(base);
            }
            buf.generation = generation;
            buf.playing = true;
            buf.looping = looping;
            0
        }
        "Stop" => {
            let generation = buf.generation.wrapping_add(1);
            if !s.audio.stop_ring_generation(buf.audio_id, generation) {
                return Ok(INVALID_CALL);
            }
            buf.stop(now, s.audio.device_connected());
            buf.generation = generation;
            for &(offset, handle) in &buf.notifications {
                if offset == u32::MAX {
                    s.ready_notices.push(handle);
                }
            }
            0
        }
        "Restore" => 0,
        "Initialize" => 0x88780082,
        "Lock" => {
            if buf.len == 0 {
                return Ok(INVALID_CALL);
            }
            // Like Windows, the first address and size are required, and
            // every output given is cleared before the range is checked.
            let [p1, n1_out, p2, n2_out] = [args[3], args[4], args[5], args[6]];
            if p1 == 0 {
                return Ok(INVALID);
            }
            e.cpu.write_u32(p1, 0)?;
            if n1_out == 0 {
                return Ok(INVALID);
            }
            for output in [n1_out, p2, n2_out] {
                if output != 0 {
                    e.cpu.write_u32(output, 0)?;
                }
            }
            let flags = args[7];
            if flags & !3 != 0 {
                return Ok(INVALID);
            }
            let offset = if flags & 1 != 0 {
                buf.cursors(now, s.audio.device_connected()).1
            } else {
                b
            };
            // DSBLOCK_ENTIREBUFFER takes the whole length from the offset.
            let len = if flags & 2 != 0 { buf.len } else { c };
            if offset >= buf.len || len == 0 || len > buf.len {
                return Ok(INVALID);
            }
            let n1 = len.min(buf.len - offset);
            let n2 = len - n1;
            let pieces = [(offset, n1), (0, n2)];
            let overlaps = |&(at, n): &(u32, u32)| {
                n != 0
                    && buf
                        .locks
                        .iter()
                        .any(|&(other, m)| at < other + m && other < at + n)
            };
            if pieces.iter().any(overlaps) {
                return Ok(INVALID);
            }
            let Some(storage) = buf.storage.as_ref() else {
                return Ok(INVALID_CALL);
            };
            let address2 = if n2 != 0 { storage.addr } else { 0 };
            for (output, value) in [
                (p1, storage.addr + offset),
                (n1_out, n1),
                (p2, address2),
                (n2_out, n2),
            ] {
                if output != 0 {
                    e.cpu.write_u32(output, value)?;
                }
            }
            buf.locks
                .extend(pieces.into_iter().filter(|&(_, n)| n != 0));
            let storage_id = storage.id;
            let buf_audio_id = buf.audio_id;
            if s.storage_records
                .get(&storage_id)
                .is_some_and(|record| record.live_buffers <= 1)
            {
                s.audio.written(buf_audio_id, offset, len);
            } else {
                for &ident in s.buffer_ids.values() {
                    if let Some(other) = s
                        .com
                        .get_identity(&e.sys.objects, ident)
                        .and_then(|obj| obj.buffer.as_ref())
                        && other.storage.as_ref().is_some_and(|st| st.id == storage_id)
                    {
                        s.audio.written(other.audio_id, offset, len);
                    }
                }
            }
            0
        }
        "Unlock" => {
            // Each address ends the lock starting there, whatever its size;
            // the first one matching no lock stops with the earlier ones ended.
            let storage_addr = buf.storage_addr();
            let storage_id = buf.storage.as_ref().map(|storage| storage.id);
            let buf_audio_id = buf.audio_id;
            let mut ended = [(0u32, 0u32); 2];
            let mut ended_len = 0usize;
            let mut result = 0;
            for (address, size) in [(b, c), (args[3], args[4])] {
                if address == 0 {
                    continue;
                }
                let at = address.wrapping_sub(storage_addr);
                let Some(i) = buf.locks.iter().position(|&(start, _)| start == at) else {
                    result = INVALID;
                    break;
                };
                let (start, n) = buf.locks.swap_remove(i);
                ended[ended_len] = (start, size.min(n));
                ended_len += 1;
            }
            let ended = &ended[..ended_len];
            if let Some(dump) = buf.trace_chunks.as_mut() {
                let file_offset = dump.bytes;
                for &(start, len) in ended {
                    if len != 0 {
                        let mut bytes = vec![0; len as usize];
                        e.cpu
                            .read(storage_addr + start, &mut bytes)
                            .map_err(|error| error.to_string())?;
                        dump.writer
                            .write_all(&bytes)
                            .map_err(|error| error.to_string())?;
                        dump.bytes += u64::from(len);
                    }
                }
                if let (Some(trace), Some(&(start, _))) = (s.trace.as_mut(), ended.first()) {
                    let _ = writeln!(
                        trace,
                        "dma-write us={now} id={a:08x} generation={} byte_offset={start} count={} file_offset={file_offset} path={:?}",
                        buf.trace_generation,
                        ended.iter().map(|&(_, len)| len).sum::<u32>(),
                        dump.path
                    );
                }
            }
            if let Some(storage_id) = storage_id {
                if s.storage_records
                    .get(&storage_id)
                    .is_some_and(|record| record.live_buffers <= 1)
                {
                    for &(start, len) in ended {
                        if len != 0 {
                            s.audio.committed(buf_audio_id, start, len);
                        }
                    }
                } else {
                    for &ident in s.buffer_ids.values() {
                        if let Some(other) = s
                            .com
                            .get_identity(&e.sys.objects, ident)
                            .and_then(|obj| obj.buffer.as_ref())
                            && other.storage.as_ref().is_some_and(|st| st.id == storage_id)
                        {
                            for &(start, len) in ended {
                                if len != 0 {
                                    s.audio.committed(other.audio_id, start, len);
                                }
                            }
                        }
                    }
                }
            }
            result
        }
        _ => {
            return Err(CallError::Fail(format!(
                "unimplemented audio method {}",
                e.sys.thunks.get(e.thunk).name
            )));
        }
    };
    let ready = std::mem::take(&mut s.ready_notices);
    notify(e, ready)?;
    Ok(value)
}
/// A deferred change to a buffer's 3D parameters.
type SourceUpdate = Box<dyn Fn(&mut Source)>;

/// `IDirectSound3DListener` on a primary buffer and `IDirectSound3DBuffer`
/// on a secondary one; `parent` is the buffer's own interface.
fn spatial_call(e: &mut Env<'_>, name: &str, parent: u32, now: u64) -> Result<u32, CallError> {
    let args: [u32; 8] = std::array::from_fn(|i| e.arg(i as u32));
    let float = |i: usize| f32::from_bits(args[i]);
    let vector = |i: usize| Vector::from_words([args[i], args[i + 1], args[i + 2]]);
    let com = e.ext.get::<Sound>().com;
    let Some(id) = com.identity::<Object>(&e.sys.objects, parent) else {
        return Ok(INVALID);
    };
    let primary = com
        .get_identity(&e.sys.objects, id)
        .and_then(|object| object.buffer.as_ref())
        .is_some_and(|buffer| buffer.flags & 1 != 0);
    // Getters write one value to the first argument's pointer.
    let out = args[1];
    if name.starts_with("Get") && (out == 0 || (name == "GetConeAngles" && args[2] == 0)) {
        return Ok(INVALID);
    }
    // Setters end with the apply flag.
    let apply = match name {
        "SetOrientation" => Some(args[7]),
        "SetPosition" | "SetVelocity" | "SetConeOrientation" => Some(args[4]),
        "SetConeAngles" => Some(args[3]),
        _ if name.starts_with("Set") => Some(args[2]),
        _ => None,
    };
    if apply.is_some_and(|apply| apply > spatial::DEFERRED) {
        return Ok(INVALID);
    }
    let apply = apply.unwrap_or(spatial::IMMEDIATE);
    let write_float = |cpu: &mut dyn Guest, value: f32| cpu.write_u32(out, value.to_bits());
    let valid_size = |cpu: &dyn Guest, at: u32| {
        at != 0
            && cpu
                .read_u32(at)
                .is_ok_and(|size| size == spatial::PARAMETERS)
    };

    if primary {
        let listener = e.ext.get::<Sound>().listener.applied;
        let changed = |e: &mut Env<'_>, change: &dyn Fn(&mut Listener)| {
            e.ext.get_mut::<Sound>().listener.set(apply, change)
        };
        let applied = match name {
            "GetAllParameters" => {
                if !valid_size(e.cpu, out) {
                    return Ok(INVALID);
                }
                listener.write(e.cpu, out)?;
                false
            }
            "GetDistanceFactor" => write_float(e.cpu, listener.distance_factor).map(|()| false)?,
            "GetDopplerFactor" => write_float(e.cpu, listener.doppler_factor).map(|()| false)?,
            "GetRolloffFactor" => write_float(e.cpu, listener.rolloff_factor).map(|()| false)?,
            "GetOrientation" => {
                if args[2] == 0 {
                    return Ok(INVALID);
                }
                listener.front.write(e.cpu, out)?;
                listener.top.write(e.cpu, args[2])?;
                false
            }
            "GetPosition" => listener.position.write(e.cpu, out).map(|()| false)?,
            "GetVelocity" => listener.velocity.write(e.cpu, out).map(|()| false)?,
            "SetAllParameters" => {
                if !valid_size(e.cpu, out) {
                    return Ok(INVALID);
                }
                let Some(new) = Listener::read(e.cpu, out)?.checked() else {
                    return Ok(INVALID);
                };
                changed(e, &|listener| *listener = new)
            }
            "SetDistanceFactor" => {
                let factor = float(1);
                if factor.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
                    return Ok(INVALID);
                }
                changed(e, &|listener| listener.distance_factor = factor)
            }
            "SetDopplerFactor" | "SetRolloffFactor" => {
                let factor = float(1);
                if !(0.0..=10.0).contains(&factor) {
                    return Ok(INVALID);
                }
                if name == "SetDopplerFactor" {
                    changed(e, &|listener| listener.doppler_factor = factor)
                } else {
                    changed(e, &|listener| listener.rolloff_factor = factor)
                }
            }
            "SetOrientation" => {
                let Some((front, top)) = spatial::orientation(vector(1), vector(4)) else {
                    return Ok(INVALID);
                };
                changed(e, &|listener| (listener.front, listener.top) = (front, top))
            }
            "SetPosition" => {
                let position = vector(1);
                changed(e, &|listener| listener.position = position)
            }
            "SetVelocity" => {
                let velocity = vector(1);
                changed(e, &|listener| listener.velocity = velocity)
            }
            "CommitDeferredSettings" => {
                let s = e.ext.get_mut::<Sound>();
                s.listener.commit();
                for id in s.buffer_ids.values().copied().collect::<Vec<_>>() {
                    if let Some(source) = com
                        .get_identity_mut(&mut e.sys.objects, id)
                        .and_then(|object| object.buffer.as_mut())
                        .and_then(|buffer| buffer.spatial.as_mut())
                    {
                        source.commit();
                    }
                }
                true
            }
            _ => {
                return Err(CallError::Fail(format!(
                    "unimplemented audio method IDirectSound3DListener::{name}"
                )));
            }
        };
        if applied {
            let s = e.ext.get_mut::<Sound>();
            for id in s.buffer_ids.values().copied().collect::<Vec<_>>() {
                if let Some(buffer) = com
                    .get_identity_mut(&mut e.sys.objects, id)
                    .and_then(|object| object.buffer.as_mut())
                    .filter(|buffer| buffer.spatial.is_some())
                {
                    spatialize(&s.audio, &s.listener.applied, buffer, now);
                }
            }
        }
        return Ok(0);
    }

    let source = com
        .get_identity(&e.sys.objects, id)
        .and_then(|object| object.buffer.as_ref())
        .and_then(|buffer| buffer.spatial)
        .ok_or("3D control of a buffer without 3D processing")?;
    let current = source.applied;
    let mut update: Option<SourceUpdate> = None;
    match name {
        "GetAllParameters" => {
            if !valid_size(e.cpu, out) {
                return Ok(INVALID);
            }
            current.write(e.cpu, out)?;
        }
        "GetConeAngles" => {
            e.cpu.write_u32(out, current.inside_cone)?;
            e.cpu.write_u32(args[2], current.outside_cone)?;
        }
        "GetConeOrientation" => current.cone.write(e.cpu, out)?,
        "GetConeOutsideVolume" => e.cpu.write_u32(out, current.cone_outside_volume as u32)?,
        "GetMaxDistance" => write_float(e.cpu, current.max_distance)?,
        "GetMinDistance" => write_float(e.cpu, current.min_distance)?,
        "GetMode" => e.cpu.write_u32(out, current.mode)?,
        "GetPosition" => current.position.write(e.cpu, out)?,
        "GetVelocity" => current.velocity.write(e.cpu, out)?,
        "SetAllParameters" => {
            if !valid_size(e.cpu, out) {
                return Ok(INVALID);
            }
            let new = Source::read(e.cpu, out, current.frequency)?;
            update = Some(Box::new(move |source| {
                *source = Source {
                    frequency: source.frequency,
                    ..new
                }
            }));
        }
        "SetConeAngles" => {
            let (inside, outside) = (args[1], args[2]);
            update = Some(Box::new(move |source| {
                (source.inside_cone, source.outside_cone) = (inside, outside)
            }));
        }
        "SetConeOrientation" => {
            let cone = vector(1);
            update = Some(Box::new(move |source| source.cone = cone));
        }
        "SetConeOutsideVolume" => {
            let volume = args[1] as i32;
            update = Some(Box::new(move |source| source.cone_outside_volume = volume));
        }
        "SetMaxDistance" => {
            let distance = float(1);
            update = Some(Box::new(move |source| source.max_distance = distance));
        }
        "SetMinDistance" => {
            let distance = float(1);
            update = Some(Box::new(move |source| source.min_distance = distance));
        }
        "SetMode" => {
            let mode = args[1];
            update = Some(Box::new(move |source| source.mode = mode));
        }
        "SetPosition" => {
            let position = vector(1);
            update = Some(Box::new(move |source| source.position = position));
        }
        "SetVelocity" => {
            let velocity = vector(1);
            update = Some(Box::new(move |source| source.velocity = velocity));
        }
        _ => {
            return Err(CallError::Fail(format!(
                "unimplemented audio method IDirectSound3DBuffer::{name}"
            )));
        }
    }
    let Some(update) = update else {
        return Ok(0);
    };
    // Each setter checks the parameters as they would be after it.
    let mut checked = current;
    update(&mut checked);
    if !checked.valid() {
        return Ok(INVALID);
    }
    let s = e.ext.get_mut::<Sound>();
    let buffer = com
        .get_identity_mut(&mut e.sys.objects, id)
        .and_then(|object| object.buffer.as_mut())
        .unwrap();
    if buffer.spatial.as_mut().unwrap().set(apply, update) {
        spatialize(&s.audio, &s.listener.applied, buffer, now);
    }
    Ok(0)
}
/// The stereo gains and playback rate of `buf`: its 3D output, or its
/// volume and pan when it has no 3D processing.
fn mix(listener: &Listener, buf: &Buffer) -> ([f32; 2], u32) {
    let Some(source) = buf.spatial.as_ref() else {
        return (buf.stereo_gain(), buf.frequency);
    };
    let mute = buf.flags & MUTE_3D_AT_MAX_DISTANCE != 0;
    match spatial::output(listener, &source.applied, buf.volume, mute) {
        Some(output) => (output.gains, output.rate),
        None => (buf.stereo_gain(), source.applied.frequency),
    }
}
/// Sends `buf`'s gains and rate to the mixer. A rate change the mixer
/// refuses under backpressure keeps the previous rate.
fn spatialize(audio: &AudioControl, listener: &Listener, buf: &mut Buffer, now: u64) {
    let (gains, rate) = mix(listener, buf);
    audio.set_stereo_gain(buf.audio_id, gains);
    if rate != buf.frequency {
        retune(audio, buf, rate, now);
    }
}
/// Restarts `buf`'s playback clock at `rate` from its current position.
fn retune(audio: &AudioControl, buf: &mut Buffer, rate: u32, now: u64) -> bool {
    let connected = audio.device_connected();
    let (base, write) = buf.cursors(now, connected);
    let generation = buf.generation.wrapping_add(1);
    if audio
        .set_frequency_generation(buf.audio_id, rate, generation)
        .is_err()
    {
        return false;
    }
    if buf.playing && buf.len != 0 {
        buf.retuned = true;
        buf.min_lead_bytes =
            ((u64::from(write) + u64::from(buf.len) - u64::from(base)) % u64::from(buf.len)) as u32;
    } else {
        buf.retuned = false;
        buf.min_lead_bytes = 0;
    }
    buf.base = base;
    buf.anchor = now;
    buf.last_play_us
        .store(0, std::sync::atomic::Ordering::Relaxed);
    buf.frequency = rate;
    buf.queued_frames = 0;
    buf.notice_bytes = u64::from(buf.base);
    buf.generation = generation;
    true
}
fn count_create_failure(e: &mut Env<'_>, reason: CreateFailure) {
    e.ext.get_mut::<Sound>().create_failures[reason as usize] += 1;
}

fn call(e: &mut Env<'_>) -> Outcome {
    let now = e.sys.clock.now_us();
    let audio = &e.ext.get::<Sound>().audio;
    audio.sync_clock(now);
    let method = &e.sys.thunks.get(e.thunk).name;
    let create = method.ends_with("::CreateSoundBuffer");
    if (create || method.ends_with("::DuplicateSoundBuffer")) && !audio.can_insert_source() {
        return Outcome::Block {
            wait: Wait::Until(now + 1000),
            then: Box::new(|e, _| call(e)),
            allow_time_skip: false,
        };
    }
    match result(e) {
        Ok(v) => Outcome::Return(v),
        Err(err) => {
            if create && matches!(&err, CallError::Argument(_)) {
                count_create_failure(e, CreateFailure::Argument);
            }
            err.outcome(e)
        }
    }
}

/// Service device notifications and retirements. The callback owns a PCM read alias.
pub fn pump<B: Backend>(m: &mut Machine<B>) -> Result<Option<u64>, String> {
    let guest_now = m.sys.clock.now_us();
    let mut fired = Vec::new();
    let s = m.ext.get_mut::<Sound>();
    s.audio.sync_clock(guest_now);
    for (&source, (_, queued)) in &mut s.pending_release {
        if !*queued {
            *queued = s.audio.remove_pcm(source);
        }
    }
    (s.queued_samples, s.nonzero_samples) = s.audio.stream().rendered_samples();
    let now = s.playback_clock.now_us(guest_now);
    for event in s.audio.take_events_for_owner(s.owner) {
        match event {
            AudioEvent::Notification {
                source,
                generation,
                event,
                due_us,
                crossed_us,
            } => {
                if s.playback_clock.uses_device_time() {
                    s.pending_notices
                        .push((source, event, due_us, crossed_us, generation));
                }
            }
            // Queue completions are taken by waveOut.
            AudioEvent::Done { .. } => {}
            AudioEvent::Released { source } => {
                if let Some((storage_id, _)) = s.pending_release.remove(&source) {
                    let should_free = if let Some(record) = s.storage_records.get_mut(&storage_id) {
                        record.pending_voices.remove(&source);
                        record.live_buffers == 0 && record.pending_voices.is_empty()
                    } else {
                        false
                    };
                    if should_free && let Some(record) = s.storage_records.remove(&storage_id) {
                        m.sys
                            .vm
                            .free(&mut m.cpu, record.addr)
                            .map_err(|error| error.to_string())?;
                    }
                }
            }
        }
    }
    let mut next = None;
    if !s.playback_clock.uses_device_time() {
        for &identity in s.buffer_ids.values() {
            let buffer = s
                .com
                .get_identity_mut(&mut m.sys.objects, identity)
                .unwrap()
                .buffer
                .as_mut()
                .unwrap();
            if !buffer.playing || buffer.len == 0 {
                continue;
            }
            let progress = buffer.progress(now).min(if buffer.looping {
                u64::MAX
            } else {
                u64::from(buffer.len)
            });
            let total = u64::from(buffer.len);
            for &(offset, event) in &buffer.notifications {
                let signal = if offset == u32::MAX {
                    !buffer.looping && progress >= total
                } else {
                    let at = buffer.notice_bytes / total * total + u64::from(offset);
                    let at = if at < buffer.notice_bytes {
                        at + total
                    } else {
                        at
                    };
                    at < progress
                };
                if signal {
                    s.ready_notices.push(event);
                    next = Some(guest_now);
                }
            }
            buffer.notice_bytes = progress;
        }
        fired.append(&mut s.ready_notices);
    }
    let connected = s.audio.device_connected();
    s.pending_notices
        .retain(|&(source, event, due, crossed, generation)| {
            let Some(buffer) = s
                .buffer_ids
                .get(&source)
                .and_then(|&id| s.com.get_identity(&m.sys.objects, id)?.buffer.as_ref())
                .filter(|buffer| buffer.generation == generation)
            else {
                return false;
            };
            // A quantized play cursor steps in 10 ms blocks. Signal at the
            // first step past the crossing, so the cursor the guest reads has
            // reached the notification and a refill keyed on
            // GetCurrentPosition never picks the segment playing.
            let (visible, due) = if buffer.quantized(connected) {
                (
                    buffer.quantized_play_us(now),
                    crossed.div_ceil(10_000) * 10_000,
                )
            } else {
                (now, due)
            };
            if due <= visible {
                fired.push(event);
                if let Some(trace) = s.trace.as_mut() {
                    let _ = writeln!(
                        trace,
                        "dma-notice us={now} source={source} event={event:08x} due={due}"
                    );
                }
                next = Some(guest_now);
                false
            } else {
                let deadline = guest_now + due - now;
                next = Some(next.map_or(deadline, |previous: u64| previous.min(deadline)));
                true
            }
        });
    for &identity in s.buffer_ids.values() {
        let buffer = s
            .com
            .get_identity_mut(&mut m.sys.objects, identity)
            .unwrap()
            .buffer
            .as_mut()
            .unwrap();
        if buffer.playing && buffer.finished(now) {
            buffer.playing = false;
            buffer.base = 0;
        }
    }
    // A headless virtual device needs only the next source boundary. The real
    // callback wakes execution when notifications/retirements are available.
    if !s.playback_clock.uses_device_time() {
        for buffer in s
            .buffers(&m.sys.objects)
            .filter(|buffer| buffer.playing && buffer.len != 0)
        {
            let progress = buffer.progress(now);
            let total = u64::from(buffer.len);
            let mut boundary = if buffer.looping { None } else { Some(total) };
            for &(offset, _) in &buffer.notifications {
                if offset == u32::MAX {
                    continue;
                }
                let at = progress / total * total + u64::from(offset);
                let at = if at <= progress { at + total } else { at };
                boundary = Some(boundary.map_or(at, |old| old.min(at)));
            }
            if let Some(boundary) = boundary {
                let frames = boundary.saturating_sub(progress) / u64::from(buffer.format.align());
                let delay = (frames * 1_000_000).div_ceil(u64::from(buffer.frequency));
                let deadline = guest_now + delay.max(1);
                next = Some(next.map_or(deadline, |old| old.min(deadline)));
            }
        }
    }
    let events = s.host.events;
    match events {
        Some(events) => m.visit_context(None, |env| {
            fired
                .into_iter()
                .try_for_each(|handle| (events.signal)(env, handle))
        })??,
        None => {
            for event in fired {
                m.sys
                    .set_event_with_priority(event, adv_machine::WakePriority::Audio);
            }
        }
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::JitCpu;
    use adv_cpu::backend::Reg;
    use adv_machine::{Clock, Object as WaitObject};
    mod deferred;
    mod empty_fx;
    mod lifetime;
    const DATA: u32 = 0x500000;
    const STACK: u32 = 0x600000;

    fn machine() -> Machine<JitCpu> {
        machine_with_limits(adv_machine::ObjectLimits::default())
    }
    fn machine_with_limits(limits: adv_machine::ObjectLimits) -> Machine<JitCpu> {
        machine_for_process(limits, 0x1000, None)
    }
    fn machine_for_process(
        limits: adv_machine::ObjectLimits,
        pid: u32,
        audio: Option<AudioControl>,
    ) -> Machine<JitCpu> {
        let mut reg = Registry::default();
        crate::test_support::register(&mut reg);
        register(&mut reg);
        let mut m = Machine::new(
            JitCpu::new(adv_machine::layout::PARK_ADDR, true).unwrap(),
            reg,
            Clock::virtual_time(),
        )
        .unwrap();
        m.sys.set_process_identity(pid).unwrap();
        m.sys.objects = Objects::with_limits(limits);
        crate::test_support::install(&mut m);
        match audio {
            Some(audio) => install_with_audio(&mut m, audio).unwrap(),
            None => install(&mut m).unwrap(),
        }
        m.ext.get_mut::<Sound>().enabled = true;
        m.cpu.map(DATA, 4096, Prot::RW).unwrap();
        m.cpu.map(STACK, 4096, Prot::RW).unwrap();
        m
    }

    #[test]
    fn child_sound_uses_shared_output_with_independent_source_namespace() {
        let mut parent = machine();
        let audio = parent.ext.get::<Sound>().audio.clone();
        let mut child =
            machine_for_process(adv_machine::ObjectLimits::default(), 0x2000, Some(audio));
        assert!(Arc::ptr_eq(
            &parent.ext.get::<Sound>().playback_clock,
            &child.ext.get::<Sound>().playback_clock,
        ));
        let format = Format {
            rate: 1000,
            channels: 1,
            bits: 8,
            ..Format::default()
        };
        let parent_buffer = buffer(&mut parent, format, 1000);
        let child_buffer = buffer(&mut child, format, 1000);
        let parent_source = parent
            .ext
            .get::<Sound>()
            .buffer(&parent.sys.objects, parent_buffer)
            .unwrap()
            .audio_id;
        let child_source = child
            .ext
            .get::<Sound>()
            .buffer(&child.sys.objects, child_buffer)
            .unwrap()
            .audio_id;
        assert_eq!(parent_source, (0x1000_u64 << 32) | 1);
        assert_eq!(child_source, (0x2000_u64 << 32) | 1);
        let parent_movie = parent.ext.get_mut::<Sound>().allocate_audio_id().unwrap();
        let child_movie = child.ext.get_mut::<Sound>().allocate_audio_id().unwrap();
        assert_eq!(parent_movie, (0x1000_u64 << 32) | 2);
        assert_eq!(child_movie, (0x2000_u64 << 32) | 2);
        assert!(shutdown(&mut parent.ext));
        drop(parent);
        assert_eq!(
            invoke(
                &mut child,
                "IDirectSoundBuffer8::Play",
                &[child_buffer, 0, 0, 1]
            ),
            0
        );
        pump(&mut child).unwrap();
        assert!(child.ext.get::<Sound>().audio.active());
    }
    // spec: EXEC-CORE-4
    #[test]
    fn directsound_binding_marks_dispatch() {
        use adv_cpu::backend::asm::Asm;
        let mut m = machine();
        let pointer = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            1000,
        );
        let code_at = 0x0040_0000;
        m.cpu.map(code_at, 4096, Prot::RX).unwrap();
        let target = m
            .resolve_import("dsound.dll", "IDirectSoundBuffer8::GetStatus")
            .unwrap();
        let mut code = Asm::new(code_at);
        code.push_imm(DATA).push_imm(pointer).call(target).ret();
        m.cpu.write(code_at, &code.bytes).unwrap();
        let thread = m.spawn("audio marker", code_at, &[], 65536).unwrap();
        assert!(matches!(
            m.run_virtual(10_000),
            adv_machine::RunResult::Exited(_)
        ));
        assert!(m.sys.audio_called_after(thread, 0));
    }

    fn invoke(m: &mut Machine<JitCpu>, name: &str, args: &[u32]) -> u32 {
        m.ext.get::<Sound>().audio.sync_clock(m.sys.clock.now_us());
        with_call(m, name, args, result).unwrap()
    }

    fn with_call<T>(
        m: &mut Machine<JitCpu>,
        name: &str,
        args: &[u32],
        handler: impl FnOnce(&mut Env<'_>) -> T,
    ) -> T {
        m.resolve_import("dsound.dll", name).unwrap();
        let thunk = m
            .sys
            .thunks
            .iter()
            .find(|(_, t)| t.module == "dsound.dll" && t.name == name)
            .unwrap()
            .0;
        m.cpu.set_reg(Reg::Esp, STACK);
        m.cpu.write(STACK, &[0; 40]).unwrap();
        for (i, &arg) in args.iter().enumerate() {
            m.cpu.write_u32(STACK + 4 + i as u32 * 4, arg).unwrap();
        }
        handler(&mut Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk,
        })
    }
    fn device(m: &mut Machine<JitCpu>) -> u32 {
        assert_eq!(invoke(m, "DirectSoundCreate", &[0, DATA + 128, 0]), 0);
        m.cpu.read_u32(DATA + 128).unwrap()
    }
    fn activate(
        m: &mut Machine<JitCpu>,
        class: [u8; 16],
        iid: [u8; 16],
        outer: u32,
        output: u32,
    ) -> Outcome {
        crate::test_support::activate(
            &mut Env {
                context: m.sys.current,
                cpu: &mut m.cpu,
                sys: &mut m.sys,
                ext: &mut m.ext,
                thunk: 0,
            },
            class,
            iid,
            outer,
            output,
        )
    }
    #[test]
    fn com_activation_uses_the_same_audio_owner_and_requires_initialize() {
        let mut m = machine();
        let owners = m.sys.objects.object_count();
        // Windows SDK dsound.h: use the external GUID here so a shared typo in
        // registration and the fixture cannot make activation falsely pass.
        let sdk_device8 = [
            0x3f, 0xcc, 0x01, 0x39, 0xb5, 0x84, 0xa4, 0x4f, 0xba, 0x35, 0xaa, 0x81, 0x72, 0xb8,
            0xa0, 0x9b,
        ];
        for (class, iid) in [(CLSID_DEVICE, IID_DEVICE), (sdk_device8, IID_DEVICE8)] {
            assert!(matches!(
                activate(&mut m, class, iid, 0, DATA + 128),
                Outcome::Return(0)
            ));
            let ptr = m.cpu.read_u32(DATA + 128).unwrap();
            assert_ne!(ptr, 0);
            assert_eq!(m.sys.objects.object_count(), owners + 1);
            assert_eq!(
                invoke(&mut m, "IDirectSound8::GetCaps", &[ptr, 0]),
                0x887800aa
            );
            m.ext.get_mut::<Sound>().enabled = false;
            assert_eq!(
                invoke(&mut m, "IDirectSound8::Initialize", &[ptr, 0]),
                0x88780078
            );
            m.ext.get_mut::<Sound>().enabled = true;
            assert_eq!(invoke(&mut m, "IDirectSound8::Initialize", &[ptr, 0]), 0);
            assert_eq!(
                invoke(&mut m, "IDirectSound8::Initialize", &[ptr, 0]),
                0x88780082
            );
            let unknown = query(&mut m, ptr, &adv_os::com::IUNKNOWN);
            assert_ne!(unknown, ptr);
            assert_eq!(invoke(&mut m, "IDirectSound8::Release", &[unknown]), 0);
            m.cpu.write_u32(DATA, 96).unwrap();
            assert_eq!(invoke(&mut m, "IDirectSound8::GetCaps", &[ptr, DATA]), 0);
            assert_eq!(invoke(&mut m, "IDirectSound8::Release", &[ptr]), 0);
            assert_eq!(m.sys.objects.object_count(), owners);
        }
        let direct = device(&mut m);
        assert_eq!(
            invoke(&mut m, "IDirectSound8::Initialize", &[direct, 0]),
            0x88780082
        );
        assert_eq!(invoke(&mut m, "IDirectSound8::Release", &[direct]), 0);
    }
    // spec: DEV-AUDIO-9
    #[test]
    fn class_constructor_failures_do_not_allocate_or_leak() {
        let mut m = machine();
        let owners = m.sys.objects.object_count();
        // Like Windows, aggregation is refused first and the output is
        // cleared before the interface is checked.
        for (class, iid, outer, expected, left) in [
            (CLSID_DEVICE, [0xff; 16], 0, NO_INTERFACE, 0),
            (CLSID_DEVICE, IID_DEVICE8, 0, NO_INTERFACE, 0),
            (capture::CLSID_CAPTURE, IID_DEVICE, 0, NO_INTERFACE, 0),
            (CLSID_DEVICE, IID_DEVICE, DATA, 0x80040110, 0xdeadbeef),
        ] {
            m.cpu.write_u32(DATA + 128, 0xdeadbeef).unwrap();
            assert!(
                matches!(activate(&mut m, class, iid, outer, DATA + 128), Outcome::Return(hr) if hr == expected)
            );
            assert_eq!(m.cpu.read_u32(DATA + 128).unwrap(), left);
            assert_eq!(m.sys.objects.object_count(), owners);
        }
        assert!(matches!(
            activate(&mut m, CLSID_DEVICE, IID_PROPERTIES, 0, 0),
            Outcome::Return(INVALID)
        ));
        assert!(matches!(
            activate(&mut m, CLSID_DEVICE, IID_DEVICE, 0, 0x700000),
            Outcome::Fail(_)
        ));
        assert_eq!(m.sys.objects.object_count(), owners);
    }
    fn buffer(m: &mut Machine<JitCpu>, format: Format, bytes: u32) -> u32 {
        let device = device(m);
        m.cpu.write(DATA + 64, &format.bytes()).unwrap();
        for (i, value) in [20, 0x1e8, bytes, 0, DATA + 64].into_iter().enumerate() {
            m.cpu.write_u32(DATA + i as u32 * 4, value).unwrap();
        }
        assert_eq!(
            invoke(
                m,
                "IDirectSound8::CreateSoundBuffer",
                &[device, DATA, DATA + 128, 0]
            ),
            0
        );
        m.cpu.read_u32(DATA + 128).unwrap()
    }
    // spec: DEV-AUDIO-7
    #[test]
    fn secondary_buffer_sizes_follow_windows_limits() {
        let mut m = machine();
        let d = device(&mut m);
        m.cpu.write(DATA + 64, &Format::default().bytes()).unwrap();
        // A static buffer holding a whole track: 48 MiB is above the old cap.
        for (bytes, expected) in [(0, INVALID), (48 << 20, 0), (DSBSIZE_MAX + 1, INVALID)] {
            for (i, value) in [20, 0x8002, bytes, 0, DATA + 64].into_iter().enumerate() {
                m.cpu.write_u32(DATA + i as u32 * 4, value).unwrap();
            }
            m.cpu.write_u32(DATA + 128, 0xdeadbeef).unwrap();
            let hr = invoke(
                &mut m,
                "IDirectSound8::CreateSoundBuffer",
                &[d, DATA, DATA + 128, 0],
            );
            assert_eq!(hr, expected, "{bytes} bytes");
            if expected == 0 {
                assert_ne!(m.cpu.read_u32(DATA + 128).unwrap(), 0);
            }
        }
        assert_eq!(
            m.ext.get::<Sound>().create_failures[CreateFailure::Size as usize],
            2
        );
    }
    // spec: PERS-SCOPE-12
    #[test]
    fn inaccessible_argument_pointers_answer_invalid_param() {
        let mut m = machine();
        let d = device(&mut m);
        let name = "IDirectSound8::GetCaps";
        m.resolve_import("dsound.dll", name).unwrap();
        let thunk = m
            .sys
            .thunks
            .iter()
            .find(|(_, t)| t.module == "dsound.dll" && t.name == name)
            .unwrap()
            .0;
        for caps in [0, 0x10] {
            m.cpu.set_reg(Reg::Esp, STACK);
            m.cpu.write_u32(STACK + 4, d).unwrap();
            m.cpu.write_u32(STACK + 8, caps).unwrap();
            let outcome = call(&mut Env {
                context: m.sys.current,
                cpu: &mut m.cpu,
                sys: &mut m.sys,
                ext: &mut m.ext,
                thunk,
            });
            assert!(
                matches!(outcome, Outcome::Return(INVALID)),
                "caps {caps:#x}"
            );
        }
        let warnings = &m.ext.get::<adv_abi::ApiDiagnostics>().warnings;
        assert!(warnings.contains_key(&(
            format!("dsound.dll!{name}"),
            "inaccessible argument (guest memory fault at 0x00000000 (+4)); returning E_INVALIDARG"
                .to_owned()
        )));
    }
    // spec: PERS-SCOPE-13
    #[test]
    fn interfaces_keep_windows_reference_counts() {
        let mut m = machine();
        let owners = m.sys.objects.object_count();
        let add = |m: &mut Machine<JitCpu>, p: u32| invoke(m, "IDirectSound8::AddRef", &[p]);
        let release = |m: &mut Machine<JitCpu>, p: u32| invoke(m, "IDirectSound8::Release", &[p]);
        assert_eq!(invoke(&mut m, "DirectSoundCreate8", &[0, DATA + 128, 0]), 0);
        let ds8 = m.cpu.read_u32(DATA + 128).unwrap();
        // IDirectSound and IDirectSound8 share a count; IUnknown has its own.
        assert_eq!(add(&mut m, ds8), 2);
        assert_eq!(query(&mut m, ds8, &IID_DEVICE), ds8);
        assert_eq!(add(&mut m, ds8), 4);
        let unknown = query(&mut m, ds8, &adv_os::com::IUNKNOWN);
        assert_ne!(unknown, ds8);
        assert_eq!(add(&mut m, unknown), 2);
        for expected in (0..4).rev() {
            assert_eq!(release(&mut m, ds8), expected);
        }
        assert_eq!(m.sys.objects.object_count(), owners + 1);
        assert_eq!(release(&mut m, unknown), 1);
        assert_eq!(release(&mut m, unknown), 0);
        assert_eq!(m.sys.objects.object_count(), owners);

        // The listener and IKsPropertySet count apart from their buffer.
        let device = device(&mut m);
        for (i, value) in [20, 0x11, 0, 0, 0].into_iter().enumerate() {
            m.cpu.write_u32(DATA + i as u32 * 4, value).unwrap();
        }
        let args = [device, DATA, DATA + 128, 0];
        assert_eq!(invoke(&mut m, "IDirectSound8::CreateSoundBuffer", &args), 0);
        let primary = m.cpu.read_u32(DATA + 128).unwrap();
        let listener = query(&mut m, primary, &IID_LISTENER);
        assert_eq!(query(&mut m, listener, &IID_BUFFER), primary);
        assert_eq!(release(&mut m, primary), 1);
        let properties = query(&mut m, listener, &IID_PROPERTIES);
        let get = [properties, DATA, 0, 0, 0, DATA + 64, 4, DATA + 128];
        assert_eq!(
            invoke(&mut m, "IKsPropertySet::Get", &get),
            PROPERTY_UNSUPPORTED
        );
        for pointer in [properties, listener, primary] {
            assert_eq!(release(&mut m, pointer), 0);
        }
        assert_eq!(release(&mut m, device), 0);
        assert_eq!(m.sys.objects.object_count(), owners);
    }
    // spec: DEV-AUDIO-8
    #[test]
    fn capture_and_full_duplex_find_no_driver_as_windows_does() {
        let mut m = machine();
        let owners = m.sys.objects.object_count();
        let mark = |m: &mut Machine<JitCpu>| m.cpu.write_u32(DATA + 128, 0xdead_beef).unwrap();
        let out = |m: &mut Machine<JitCpu>| m.cpu.read_u32(DATA + 128).unwrap();
        for name in ["DirectSoundCaptureCreate", "DirectSoundCaptureCreate8"] {
            assert_eq!(invoke(&mut m, name, &[0, 0, 0]), INVALID);
            mark(&mut m);
            assert_eq!(invoke(&mut m, name, &[0, DATA + 128, DATA]), 0x8004_0110);
            assert_eq!(out(&mut m), 0xdead_beef);
            assert_eq!(invoke(&mut m, name, &[0, DATA + 128, 0]), NO_DRIVER);
            assert_eq!(out(&mut m), 0);
        }
        let duplex = |m: &mut Machine<JitCpu>, outputs: [u32; 3], outer: u32| {
            let [fd, cb, b] = outputs;
            let args = [0, 0, DATA, DATA, 0, 1, fd, cb, b, outer];
            invoke(m, "DirectSoundFullDuplexCreate", &args)
        };
        assert_eq!(duplex(&mut m, [0, DATA + 132, DATA + 136], 0), INVALID);
        mark(&mut m);
        assert_eq!(
            duplex(&mut m, [DATA + 128, DATA + 132, DATA + 136], DATA),
            0x8004_0110
        );
        assert_eq!(out(&mut m), 0);
        assert_eq!(duplex(&mut m, [DATA + 128, 0, 0], 0), INVALID);
        assert_eq!(
            duplex(&mut m, [DATA + 128, DATA + 132, DATA + 136], 0),
            NO_DRIVER
        );

        // The classes make real, uninitialized objects with Windows counts.
        let activate = |m: &mut Machine<JitCpu>, class, iid, outer, output| match activate(
            m, class, iid, outer, output,
        ) {
            Outcome::Return(hr) => hr,
            _ => panic!("class activation did not return"),
        };
        let clsid_capture = capture::CLSID_CAPTURE;
        let iid_capture = capture::primary(Kind::Capture);
        let unknown = adv_os::com::IUNKNOWN;
        assert_eq!(
            activate(&mut m, clsid_capture, iid_capture, DATA, DATA + 128),
            0x8004_0110
        );
        assert_eq!(
            activate(&mut m, clsid_capture, IID_DEVICE, 0, DATA + 128),
            NO_INTERFACE
        );
        assert_eq!(
            activate(&mut m, clsid_capture, iid_capture, 0, DATA + 128),
            0
        );
        let dsc = out(&mut m);
        let release =
            |m: &mut Machine<JitCpu>, p: u32| invoke(m, "IDirectSoundCapture::Release", &[p]);
        assert_eq!(
            invoke(&mut m, "IDirectSoundCapture::GetCaps", &[dsc, DATA]),
            0x8878_00aa
        );
        assert_eq!(
            invoke(&mut m, "IDirectSoundCapture::Initialize", &[dsc, 0]),
            NO_DRIVER
        );
        let args = [dsc, DATA, DATA + 128, 0];
        assert_eq!(
            invoke(&mut m, "IDirectSoundCapture::CreateCaptureBuffer", &args),
            0x8878_00aa
        );
        let dsc_unknown = query(&mut m, dsc, &unknown);
        assert_ne!(dsc_unknown, dsc);
        assert_eq!(release(&mut m, dsc), 0);
        assert_eq!(release(&mut m, dsc_unknown), 0);
        assert_eq!(m.sys.objects.object_count(), owners);

        let clsid_duplex = capture::CLSID_DUPLEX;
        assert_eq!(
            activate(&mut m, clsid_duplex, unknown, DATA, DATA + 128),
            0x8004_0110
        );
        assert_eq!(
            activate(&mut m, clsid_duplex, IID_DEVICE8, 0, DATA + 128),
            NO_INTERFACE
        );
        let iid_duplex = capture::primary(Kind::Duplex);
        assert_eq!(activate(&mut m, clsid_duplex, iid_duplex, 0, DATA + 128), 0);
        let dsfd = out(&mut m);
        let add =
            |m: &mut Machine<JitCpu>, p: u32| invoke(m, "IDirectSoundFullDuplex::AddRef", &[p]);
        assert_eq!(add(&mut m, dsfd), 2);
        let dsfd_unknown = query(&mut m, dsfd, &unknown);
        assert_eq!(add(&mut m, dsfd_unknown), 2);
        // Uninitialized, it exposes neither the render nor the capture device.
        m.cpu.write(DATA + 256, &IID_DEVICE8).unwrap();
        let args = [dsfd, DATA + 256, DATA + 128];
        assert_eq!(
            invoke(&mut m, "IDirectSoundFullDuplex::QueryInterface", &args),
            NO_INTERFACE
        );
        let init = [dsfd, 0, 0, DATA, DATA, 0, 1, 0, 0];
        assert_eq!(
            invoke(&mut m, "IDirectSoundFullDuplex::Initialize", &init),
            INVALID
        );
        let init = [dsfd, 0, 0, DATA, DATA, 0, 1, DATA + 132, DATA + 136];
        assert_eq!(
            invoke(&mut m, "IDirectSoundFullDuplex::Initialize", &init),
            NO_DRIVER
        );
        for (pointer, expected) in [(dsfd, 1), (dsfd, 0), (dsfd_unknown, 1), (dsfd_unknown, 0)] {
            assert_eq!(
                invoke(&mut m, "IDirectSoundFullDuplex::Release", &[pointer]),
                expected
            );
        }
        assert_eq!(m.sys.objects.object_count(), owners);
    }
    // spec: DEV-AUDIO-10, DEV-AUDIO-12
    #[test]
    fn each_device_has_one_primary_buffer_that_outlives_its_references() {
        let mut m = machine();
        let owners = m.sys.objects.object_count();
        let device = device(&mut m);
        let call = |m: &mut Machine<JitCpu>, name: &str, args: &[u32]| invoke(m, name, args);
        let create = |m: &mut Machine<JitCpu>, format: u32| {
            m.cpu.write(DATA, &[0; 20]).unwrap();
            for (at, value) in [(0, 20), (4, 0x81), (16, format)] {
                m.cpu.write_u32(DATA + at, value).unwrap();
            }
            let hr = invoke(
                m,
                "IDirectSound::CreateSoundBuffer",
                &[device, DATA, DATA + 128, 0],
            );
            (hr, m.cpu.read_u32(DATA + 128).unwrap())
        };
        // A primary buffer takes no format.
        assert_eq!(create(&mut m, DATA + 64).0, INVALID);
        let (hr, primary) = create(&mut m, 0);
        assert_eq!(hr, 0);
        assert_eq!(create(&mut m, 0), (0, primary));
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::Release", &[primary]), 1);
        m.cpu.write(DATA + 256, &IID_BUFFER8).unwrap();
        let args = [primary, DATA + 256, DATA + 128];
        assert_eq!(
            call(&mut m, "IDirectSoundBuffer8::QueryInterface", &args),
            NO_INTERFACE
        );
        // At zero references the device still owns it.
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::Release", &[primary]), 0);
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::AddRef", &[primary]), 1);
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::Release", &[primary]), 0);
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::Release", &[primary]), 0);
        assert_eq!(create(&mut m, 0), (0, primary));
        // Formats and memory stay fixed below DSSCL_PRIORITY.
        let format = DATA + 64;
        m.cpu.write(format, &[0; 18]).unwrap();
        for (at, value) in [
            (0, (2 << 16) | 1),
            (4, 44100),
            (8, 44100 * 4 + 1),
            (12, (16 << 16) | 4),
        ] {
            m.cpu.write_u32(format + at, value).unwrap();
        }
        let set = [primary, format];
        assert_eq!(
            call(&mut m, "IDirectSound::Compact", &[device]),
            PRIORITY_NEEDED
        );
        assert_eq!(
            call(&mut m, "IDirectSoundBuffer8::SetFormat", &set),
            PRIORITY_NEEDED
        );
        assert_eq!(
            call(&mut m, "IDirectSound::SetCooperativeLevel", &[device, 0, 2]),
            0
        );
        assert_eq!(call(&mut m, "IDirectSound::Compact", &[device]), 0);
        // The primary keeps a consistent format exactly as given.
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::SetFormat", &set), 0);
        let get = [primary, DATA + 300, 18, 0];
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::GetFormat", &get), 0);
        assert_eq!(m.cpu.read_u32(DATA + 308).unwrap(), 44100 * 4 + 1);
        m.cpu.write_u32(format, (4 << 16) | 1).unwrap();
        m.cpu.write_u32(format + 12, (16 << 16) | 8).unwrap();
        assert_eq!(
            call(&mut m, "IDirectSoundBuffer8::SetFormat", &set),
            ALLOCATED
        );
        m.cpu.write_u32(format + 12, (16 << 16) | 7).unwrap();
        assert_eq!(
            call(&mut m, "IDirectSoundBuffer8::SetFormat", &set),
            INVALID
        );
        // A secondary length between whole frames rounds up to one.
        m.cpu.write_u32(format, (2 << 16) | 1).unwrap();
        m.cpu.write_u32(format + 12, (16 << 16) | 4).unwrap();
        for (at, value) in [(4, 0), (8, 4097), (16, format)] {
            m.cpu.write_u32(DATA + at, value).unwrap();
        }
        let args = [device, DATA, DATA + 128, 0];
        assert_eq!(call(&mut m, "IDirectSound::CreateSoundBuffer", &args), 0);
        let secondary = m.cpu.read_u32(DATA + 128).unwrap();
        // Controls the buffers were not created with are unavailable.
        let unavailable = CONTROL_UNAVAILABLE;
        let out = DATA + 220;
        for (name, args, expected) in [
            ("GetVolume", [primary, out], 0),
            ("GetPan", [primary, out], unavailable),
            ("GetFrequency", [primary, out], unavailable),
            ("SetFrequency", [primary, 22050], unavailable),
            ("SetVolume", [secondary, 0], unavailable),
            ("SetPan", [secondary, 20000], INVALID),
            ("SetPan", [secondary, 0], unavailable),
            ("SetFrequency", [secondary, 22050], unavailable),
            ("GetFrequency", [secondary, out], 0),
        ] {
            let full = format!("IDirectSoundBuffer8::{name}");
            assert_eq!(call(&mut m, &full, &args), expected, "{name}");
        }
        m.cpu.write_u32(DATA + 200, 20).unwrap();
        let caps = [secondary, DATA + 200];
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::GetCaps", &caps), 0);
        assert_eq!(m.cpu.read_u32(DATA + 208).unwrap(), 4100);
        assert_eq!(
            call(&mut m, "IDirectSoundBuffer8::Release", &[secondary]),
            0
        );
        assert_eq!(call(&mut m, "IDirectSoundBuffer8::Release", &[primary]), 0);
        assert_eq!(call(&mut m, "IDirectSound::Release", &[device]), 0);
        assert_eq!(m.sys.objects.object_count(), owners);
    }
    // spec: DEV-AUDIO-6
    #[test]
    fn three_d_controls_follow_windows_and_drive_the_mix() {
        let mut m = machine();
        let device = device(&mut m);
        assert_eq!(invoke(&mut m, "DirectSoundCreate8", &[0, DATA + 128, 0]), 0);
        let device8 = m.cpu.read_u32(DATA + 128).unwrap();
        let create = |m: &mut Machine<JitCpu>, device: u32, flags: u32, channels: u16| {
            let format = Format {
                rate: 22050,
                channels,
                bits: 16,
                ..Format::default()
            };
            m.cpu.write(DATA + 64, &format.bytes()).unwrap();
            let (bytes, at) = if flags & 1 != 0 {
                (0, 0)
            } else {
                (22050 * 2 * u32::from(channels), DATA + 64)
            };
            for (i, value) in [20, flags, bytes, 0, at].into_iter().enumerate() {
                m.cpu.write_u32(DATA + i as u32 * 4, value).unwrap();
            }
            let hr = invoke(
                m,
                "IDirectSound8::CreateSoundBuffer",
                &[device, DATA, DATA + 128, 0],
            );
            (hr, m.cpu.read_u32(DATA + 128).unwrap())
        };
        let f = |value: f32| value.to_bits();
        let read_vector = |m: &Machine<JitCpu>| {
            Vector::from_words(std::array::from_fn(|i| {
                m.cpu.read_u32(DATA + 160 + i as u32 * 4).unwrap()
            }))
        };

        // The calls a game makes when it enables 3D sound, with Windows'
        // results: a zero orientation is rejected and the default stays.
        let (hr, primary) = create(&mut m, device, 0x91, 0);
        assert_eq!(hr, 0);
        let listener = query(&mut m, primary, &IID_LISTENER);
        let call = |m: &mut Machine<JitCpu>, name: &str, args: &[u32]| {
            invoke(m, &format!("IDirectSound3DListener::{name}"), args)
        };
        assert_eq!(call(&mut m, "SetPosition", &[listener, 0, 0, 0, 0]), 0);
        assert_eq!(call(&mut m, "SetVelocity", &[listener, 0, 0, 0, 0]), 0);
        let zero = [listener, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(call(&mut m, "SetOrientation", &zero), INVALID);
        let parallel = [listener, f(1.0), f(1.0), f(1.0), f(1.0), f(1.0), f(1.0), 0];
        assert_eq!(call(&mut m, "SetOrientation", &parallel), INVALID);
        assert_eq!(
            call(&mut m, "SetPosition", &[listener, f(9.0), 0, 0, 2]),
            INVALID
        );
        assert_eq!(
            call(&mut m, "SetRolloffFactor", &[listener, f(10.5), 0]),
            INVALID
        );
        let skewed = [listener, 0, 0, f(3.0), 0, f(1.0), f(1.0), 0];
        assert_eq!(call(&mut m, "SetOrientation", &skewed), 0);
        assert_eq!(
            call(
                &mut m,
                "GetOrientation",
                &[listener, DATA + 160, DATA + 176]
            ),
            0
        );
        assert_eq!(read_vector(&m), Vector::from_words([0, 0, f(1.0)]));
        // Deferred settings stay invisible until the listener commits them.
        assert_eq!(
            call(
                &mut m,
                "SetPosition",
                &[listener, f(1.0), f(2.0), f(3.0), 1]
            ),
            0
        );
        assert_eq!(call(&mut m, "GetPosition", &[listener, DATA + 160]), 0);
        assert_eq!(read_vector(&m), Vector::default());
        assert_eq!(call(&mut m, "CommitDeferredSettings", &[listener]), 0);
        assert_eq!(call(&mut m, "GetPosition", &[listener, DATA + 160]), 0);
        assert_eq!(
            read_vector(&m),
            Vector::from_words([f(1.0), f(2.0), f(3.0)])
        );
        assert_eq!(call(&mut m, "SetPosition", &[listener, 0, 0, 0, 0]), 0);

        // Creation rules: DirectSound 8 takes mono 3D sources without pan.
        assert_eq!(create(&mut m, device, 0x20000, 1).0, INVALID);
        assert_eq!(create(&mut m, device, 0x10, 2).0, 0);
        assert_eq!(create(&mut m, device, 0x50, 1).0, 0);
        assert_eq!(create(&mut m, device8, 0x10, 2).0, INVALID);
        assert_eq!(create(&mut m, device8, 0x50, 1).0, INVALID);
        assert_eq!(create(&mut m, device8, 0x20010, 1).0, 0);

        let (hr, source) = create(&mut m, device, 0x100b0, 1);
        assert_eq!(hr, 0);
        let control = query(&mut m, source, &IID_BUFFER_3D);
        let call = |m: &mut Machine<JitCpu>, name: &str, args: &[u32]| {
            invoke(m, &format!("IDirectSound3DBuffer::{name}"), args)
        };
        m.cpu.write_u32(DATA + 192, spatial::PARAMETERS).unwrap();
        assert_eq!(call(&mut m, "GetAllParameters", &[control, DATA + 192]), 0);
        let defaults = Source::read(&m.cpu, DATA + 192, 22050).unwrap();
        assert_eq!(defaults, Source::new(22050));
        assert_eq!(defaults.cone, Vector::from_words([0, 0, f(1.0)]));
        assert_eq!(
            call(&mut m, "SetConeAngles", &[control, 270, 90, 0]),
            INVALID
        );
        assert_eq!(call(&mut m, "SetMode", &[control, 3, 0]), INVALID);
        assert_eq!(
            call(&mut m, "SetConeOrientation", &[control, 0, 0, 0, 0]),
            INVALID
        );
        assert_eq!(call(&mut m, "SetMaxDistance", &[control, f(0.5), 0]), 0);
        assert_eq!(call(&mut m, "SetMaxDistance", &[control, f(1e9), 0]), 0);

        // An approaching source plays faster while reporting its own rate.
        assert_eq!(call(&mut m, "SetPosition", &[control, 0, 0, f(10.0), 0]), 0);
        assert_eq!(
            call(&mut m, "SetVelocity", &[control, 0, 0, f(-36.0), 0]),
            0
        );
        let playing = |m: &Machine<JitCpu>, buffer: u32| {
            let sound = m.ext.get::<Sound>();
            let buffer = sound.buffer(&m.sys.objects, buffer).unwrap();
            (buffer.frequency, mix(&sound.listener.applied, buffer).0)
        };
        assert_eq!(playing(&m, source).0, (22050.0f32 * 360.0 / 324.0) as u32);
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::GetFrequency",
                &[source, DATA + 128]
            ),
            0
        );
        assert_eq!(m.cpu.read_u32(DATA + 128).unwrap(), 22050);
        // A source to the right plays from the right speaker only.
        assert_eq!(call(&mut m, "SetVelocity", &[control, 0, 0, 0, 0]), 0);
        assert_eq!(call(&mut m, "SetPosition", &[control, f(1.0), 0, 0, 0]), 0);
        let right = |(rate, [left, right]): (u32, [f32; 2])| {
            rate == 22050 && left < 1e-3 && (right - 1.0).abs() < 1e-6
        };
        assert!(right(playing(&m, source)));

        // A duplicate carries the 3D parameters.
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::DuplicateSoundBuffer",
                &[device, source, DATA + 128]
            ),
            0
        );
        let duplicate = m.cpu.read_u32(DATA + 128).unwrap();
        let copy = query(&mut m, duplicate, &IID_BUFFER_3D);
        assert_eq!(call(&mut m, "GetPosition", &[copy, DATA + 160]), 0);
        assert_eq!(read_vector(&m), Vector::from_words([f(1.0), 0, 0]));
        assert!(right(playing(&m, duplicate)));
    }
    fn query(m: &mut Machine<JitCpu>, object: u32, iid: &[u8; 16]) -> u32 {
        m.cpu.write(DATA + 256, iid).unwrap();
        assert_eq!(
            invoke(
                m,
                "IDirectSoundBuffer8::QueryInterface",
                &[object, DATA + 256, DATA + 128]
            ),
            0
        );
        m.cpu.read_u32(DATA + 128).unwrap()
    }
    fn position(m: &mut Machine<JitCpu>, buffer: u32) -> u32 {
        assert_eq!(
            invoke(
                m,
                "IDirectSoundBuffer8::GetCurrentPosition",
                &[buffer, DATA + 128, 0]
            ),
            0
        );
        m.cpu.read_u32(DATA + 128).unwrap()
    }
    fn write_cursor(m: &mut Machine<JitCpu>, buffer: u32) -> u32 {
        assert_eq!(
            invoke(
                m,
                "IDirectSoundBuffer8::GetCurrentPosition",
                &[buffer, 0, DATA + 132]
            ),
            0
        );
        m.cpu.read_u32(DATA + 132).unwrap()
    }
    fn advance(m: &mut Machine<JitCpu>, us: u64) {
        m.sys.clock.advance_to(m.sys.clock.now_us() + us);
    }

    #[test]
    fn notification_and_buffer_interfaces_share_identity_and_count_apart() {
        let mut m = machine();
        let b = buffer(&mut m, Format::default(), 400);
        let before = m.sys.objects.object_count();
        let notify = query(&mut m, b, &IID_NOTIFY);
        assert_ne!(notify, b);
        assert_eq!(query(&mut m, b, &IID_NOTIFY), notify);
        assert_eq!(query(&mut m, notify, &adv_os::com::IUNKNOWN), b);
        assert_eq!(query(&mut m, b, &IID_BUFFER8), b);
        assert_eq!(m.sys.objects.object_count(), before);
        assert!(m.sys.objects.close(notify).is_none());
        for (pointer, remaining) in [(b, 2), (notify, 1), (b, 1), (b, 0), (notify, 0)] {
            assert_eq!(
                invoke(&mut m, "IDirectSoundBuffer8::Release", &[pointer]),
                remaining
            );
        }
        assert_eq!(m.sys.objects.object_count(), before - 1);
        assert!(m.ext.get::<Sound>().buffer(&m.sys.objects, b).is_none());
        assert!(m.ext.get::<Heaps>().owner(&m.cpu, b).is_none());
        assert!(m.ext.get::<Heaps>().owner(&m.cpu, notify).is_none());
        assert_eq!(
            invoke(&mut m, "IDirectSoundNotify::AddRef", &[notify]),
            INVALID
        );
        pump(&mut m).unwrap();
        assert!(m.ext.get::<Sound>().pending_release.is_empty());
    }

    fn heap_next(m: &mut Machine<JitCpu>) -> u32 {
        let heaps = m.ext.get_mut::<Heaps>();
        let pointer = heaps
            .alloc(&mut m.cpu, &mut m.sys.vm, heaps.process_heap, 4, false)
            .unwrap();
        assert!(heaps.free(&mut m.cpu, &mut m.sys.vm, heaps.process_heap, pointer));
        pointer
    }

    #[test]
    fn failed_device_and_notification_publication_reclaims_every_header() {
        use adv_machine::ObjectLimits;
        for limits in [
            ObjectLimits {
                objects: 0,
                ..ObjectLimits::default()
            },
            ObjectLimits {
                aliases: 0,
                ..ObjectLimits::default()
            },
            ObjectLimits {
                references: 1,
                ..ObjectLimits::default()
            },
        ] {
            let mut m = machine_with_limits(limits);
            let next = heap_next(&mut m);
            for _ in 0..64 {
                m.cpu.write_u32(DATA + 128, 0xcccccccc).unwrap();
                assert_eq!(
                    invoke(&mut m, "DirectSoundCreate", &[0, DATA + 128, 0]),
                    OUT_OF_MEMORY
                );
                assert_eq!(m.cpu.read_u32(DATA + 128).unwrap(), 0);
                assert_eq!(m.sys.objects.object_count(), 0);
                assert_eq!(heap_next(&mut m), next);
            }
        }
        for limits in [
            ObjectLimits {
                objects: 1,
                ..ObjectLimits::default()
            },
            // A device holds two aliases; a notifying buffer needs three.
            ObjectLimits {
                aliases: 3,
                ..ObjectLimits::default()
            },
            ObjectLimits {
                references: 3,
                ..ObjectLimits::default()
            },
        ] {
            let mut m = machine_with_limits(limits);
            let d = device(&mut m);
            let next = heap_next(&mut m);
            m.cpu.write(DATA + 64, &Format::default().bytes()).unwrap();
            for (i, value) in [20, 0x100, 400, 0, DATA + 64].into_iter().enumerate() {
                m.cpu.write_u32(DATA + i as u32 * 4, value).unwrap();
            }
            for _ in 0..64 {
                assert_eq!(
                    invoke(
                        &mut m,
                        "IDirectSound8::CreateSoundBuffer",
                        &[d, DATA, DATA + 128, 0]
                    ),
                    OUT_OF_MEMORY
                );
                assert_eq!(m.cpu.read_u32(DATA + 128).unwrap(), 0);
                assert_eq!(m.sys.objects.object_count(), 1);
                assert_eq!(heap_next(&mut m), next);
                assert!(m.ext.get::<Sound>().buffer_ids.is_empty());
                assert!(m.ext.get::<Sound>().pending_release.is_empty());
            }
        }
    }

    #[test]
    fn rejected_ring_creation_reclaims_common_object_headers_and_mapping() {
        let mut m = machine();
        let d = device(&mut m);
        m.cpu.write(DATA + 64, &Format::default().bytes()).unwrap();
        for (i, value) in [20, 0x100, 400, 0, DATA + 64].into_iter().enumerate() {
            m.cpu.write_u32(DATA + i as u32 * 4, value).unwrap();
        }
        let next_header = heap_next(&mut m);
        let next_mapping = m.sys.vm.alloc(&mut m.cpu, 4096, Prot::RW).unwrap();
        m.sys.vm.free(&mut m.cpu, next_mapping).unwrap();
        let audio = m.ext.get::<Sound>().audio.clone();
        let _reader = audio.stream().device_reader(44100, 2).unwrap();
        // A loop break means nothing to a ring: it only takes a command slot.
        for _ in 0..7000 {
            audio.break_loop(0);
        }
        // Reject mixer insertion directly to exercise cleanup after allocation.
        for _ in 0..32 {
            assert_eq!(
                invoke(
                    &mut m,
                    "IDirectSound8::CreateSoundBuffer",
                    &[d, DATA, DATA + 128, 0]
                ),
                OUT_OF_MEMORY
            );
            assert_eq!(m.cpu.read_u32(DATA + 128).unwrap(), 0);
            assert_eq!(m.sys.objects.object_count(), 1);
            assert_eq!(heap_next(&mut m), next_header);
            assert!(m.sys.vm.region(next_mapping).is_none());
            assert!(m.cpu.read_u8(next_mapping).is_err());
            let probe = m.sys.vm.alloc(&mut m.cpu, 4096, Prot::RW).unwrap();
            assert_eq!(probe, next_mapping);
            m.sys.vm.free(&mut m.cpu, probe).unwrap();
        }
        let sound = m.ext.get::<Sound>();
        assert!(sound.buffer_ids.is_empty());
        assert!(sound.pending_release.is_empty());
        assert_eq!(
            sound.create_failures[CreateFailure::MixerAdmission as usize],
            32
        );
    }

    // spec: DEV-AUDIO-11
    #[test]
    fn wrap_lock_aliases_guest_storage_and_rejects_invalid_unlock() {
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            100,
        );
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Lock",
                &[b, 90, 20, DATA + 128, DATA + 132, DATA + 136, DATA + 140, 0]
            ),
            0
        );
        let p1 = m.cpu.read_u32(DATA + 128).unwrap();
        let p2 = m.cpu.read_u32(DATA + 136).unwrap();
        assert_eq!(m.cpu.read_u32(DATA + 132).unwrap(), 10);
        assert_eq!(m.cpu.read_u32(DATA + 140).unwrap(), 10);
        assert_eq!(p1, p2 + 90);
        m.cpu.write(p1, &[255; 10]).unwrap();
        m.cpu.write(p2, &[0; 10]).unwrap();
        // A lock overlapping one held fails and clears every output.
        let lock = |m: &mut Machine<JitCpu>, at: u32, n: u32| {
            let outputs = [DATA + 128, DATA + 132, DATA + 136, DATA + 140];
            for output in outputs {
                m.cpu.write_u32(output, 0xdead_beef).unwrap();
            }
            let hr = invoke(
                m,
                "IDirectSoundBuffer8::Lock",
                &[b, at, n, outputs[0], outputs[1], outputs[2], outputs[3], 0],
            );
            (hr, outputs.map(|output| m.cpu.read_u32(output).unwrap()))
        };
        assert_eq!(lock(&mut m, 5, 10), (INVALID, [0; 4]));
        // Disjoint locks coexist, and each address ends its own lock.
        let (hr, [middle, ..]) = lock(&mut m, 40, 10);
        assert_eq!((hr, middle), (0, p2 + 40));
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Unlock",
                &[b, middle, 10, 0, 0]
            ),
            0
        );
        // Windows ignores the sizes given to Unlock.
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Unlock", &[b, p1, 11, p2, 10]),
            0
        );
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Unlock", &[b, p1, 9, p2, 10]),
            INVALID
        );
        assert!(
            m.ext
                .get::<Sound>()
                .buffer(&m.sys.objects, b)
                .unwrap()
                .locks
                .is_empty()
        );
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Lock",
                &[b, 0, 20, 0, DATA + 132, 0, 0, 0]
            ),
            INVALID
        );
        assert!(
            m.ext
                .get::<Sound>()
                .buffer(&m.sys.objects, b)
                .unwrap()
                .locks
                .is_empty()
        );
    }
    #[test]
    fn outstanding_write_lock_and_failed_unlock_do_not_freeze_playback() {
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            100,
        );
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Lock",
                &[b, 0, 100, DATA + 128, DATA + 132, 0, 0, 0]
            ),
            0
        );
        let data = m.cpu.read_u32(DATA + 128).unwrap();
        m.cpu.write(data, &[192; 100]).unwrap();
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Unlock",
                &[b, DATA + 128, 100, 0, 0]
            ),
            INVALID
        );
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]),
            0
        );
        pump(&mut m).unwrap();
        let stream = m.ext.get::<Sound>().audio.stream();
        let mut out = [0.0; 40];
        stream.read_stereo(&mut out, 1000);
        assert_eq!(
            out, [0.5; 40],
            "outstanding Lock writes must be device-visible"
        );
        advance(&mut m, 25_000);
        assert_eq!(position(&mut m, b), 25);
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Unlock", &[b, data, 100, 0, 0]),
            0
        );
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Unlock", &[b, data, 100, 0, 0]),
            INVALID
        );
    }
    #[test]
    // spec: DEV-AUDIO-1
    fn cursor_frequency_stop_restart_are_guest_clock_driven() {
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 2,
                bits: 16,
                ..Format::default()
            },
            400,
        );
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]),
            0
        );
        advance(&mut m, 25_000);
        assert_eq!(position(&mut m, b), 100);
        // Without live output the write cursor leads by 30 ms, as on Windows.
        assert_eq!(write_cursor(&mut m, b), 220);
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::SetFrequency", &[b, 2000]),
            0
        );
        advance(&mut m, 25_000);
        assert_eq!(position(&mut m, b), 300);
        // At 2000 Hz this 100-frame buffer is 50 ms long, so the 30 ms lead caps at half the
        // buffer (50 frames = 200 bytes): (300 + 200) % 400 == 100.
        assert_eq!(write_cursor(&mut m, b), 100);
        invoke(&mut m, "IDirectSoundBuffer8::Stop", &[b]);
        advance(&mut m, 500_000);
        assert_eq!(position(&mut m, b), 300);
        assert_eq!(write_cursor(&mut m, b), 300);
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]);
        advance(&mut m, 25_000);
        assert_eq!(position(&mut m, b), 100);
        invoke(&mut m, "IDirectSoundBuffer8::SetCurrentPosition", &[b, 399]);
        assert_eq!(position(&mut m, b), 396);
    }

    #[test]
    // spec: DEV-AUDIO-1
    fn live_write_cursor_releases_each_half_only_after_the_mixer_reads_it() {
        let audio = AudioControl::new(true);
        let mut m = machine_for_process(
            adv_machine::ObjectLimits::default(),
            0x1000,
            Some(audio.clone()),
        );
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            64,
        );
        let storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, b)
            .unwrap()
            .storage_addr();
        m.cpu.write(storage, &[192; 64]).unwrap();
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]),
            0
        );
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        let cursors = |m: &mut Machine<JitCpu>| {
            assert_eq!(
                invoke(
                    m,
                    "IDirectSoundBuffer8::GetCurrentPosition",
                    &[b, DATA + 124, DATA + 128]
                ),
                0
            );
            (
                m.cpu.read_u32(DATA + 124).unwrap(),
                m.cpu.read_u32(DATA + 128).unwrap(),
            )
        };

        // Immediately after Play, 30 frames are staged ahead of play, so the first 32-byte half
        // is not yet completely released.
        assert_eq!(cursors(&mut m), (0, 30));
        let mut first = [0.0; 2];
        reader.read(&mut first, 1_000_000);
        assert_eq!(first, [0.5; 2]);
        assert_eq!(cursors(&mut m).1, 31);
        let mut first_tail = [0.0; 2];
        reader.read(&mut first_tail, 1_000_000);
        assert_eq!(first_tail, [0.5; 2]);
        assert_eq!(cursors(&mut m).1, 32);
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Lock",
                &[b, 0, 1, DATA + 128, DATA + 132, 0, 0, 1]
            ),
            0
        );
        let pointer = m.cpu.read_u32(DATA + 128).unwrap();
        assert_eq!(pointer, storage + 32);
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Unlock",
                &[b, pointer, 0, 0, 0]
            ),
            0
        );

        // Refill the released first half while frames 2..32 are still staged in the mixer.
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Lock",
                &[b, 0, 32, DATA + 128, DATA + 132, 0, 0, 0]
            ),
            0
        );
        let pointer = m.cpu.read_u32(DATA + 128).unwrap();
        m.cpu.write(pointer, &[64; 32]).unwrap();
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Unlock",
                &[b, pointer, 32, 0, 0]
            ),
            0
        );
        let mut second = [0.0; 64];
        reader.read(&mut second, 1_000_000);
        assert_eq!(second, [0.5; 64]);
        assert_eq!(cursors(&mut m).1, 0);
        let mut second_tail = [0.0; 60];
        reader.read(&mut second_tail, 1_000_000);
        assert_eq!(second_tail, [0.5; 60]);
        let mut wrapped = [0.0; 16];
        reader.read(&mut wrapped, 1_000_000);
        assert_eq!(wrapped, [-0.5; 16]);
    }

    #[test]
    fn unsigned_mono_and_signed_stereo_pcm_are_read_from_shared_guest_memory() {
        for format in [
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            Format {
                rate: 1000,
                channels: 2,
                bits: 16,
                ..Format::default()
            },
        ] {
            let mut m = machine();
            let b = buffer(&mut m, format, format.align() * 100);
            let ptr = m
                .ext
                .get::<Sound>()
                .buffer(&m.sys.objects, b)
                .unwrap()
                .storage_addr();
            let bytes = if format.bits == 8 {
                vec![192; 100]
            } else {
                [16384i16, -8192]
                    .into_iter()
                    .flat_map(i16::to_le_bytes)
                    .cycle()
                    .take(400)
                    .collect()
            };
            m.cpu.write(ptr, &bytes).unwrap();
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]);
            assert!(
                pump(&mut m).unwrap().is_none(),
                "a static loop needs no execution-side polling"
            );
            let stream: adv_device::AudioStream = m.ext.get::<Sound>().audio.stream();
            let mut out = [0.0; 40];
            stream.read_stereo(&mut out, 1000);
            for frame in out.as_chunks::<2>().0 {
                assert_eq!(frame[0], 0.5);
                assert_eq!(frame[1], if format.channels == 1 { 0.5 } else { -0.25 });
            }
            // Frames 20..50 are already staged ahead of the play cursor; guest writes take effect
            // starting at the write cursor (frame 50).
            m.cpu
                .write(
                    ptr,
                    &vec![if format.bits == 8 { 128 } else { 0 }; bytes.len()],
                )
                .unwrap();
            let mut staged = [0.0; 60];
            stream.read_stereo(&mut staged, 1000);
            for frame in staged.as_chunks::<2>().0 {
                assert_eq!(frame[0], 0.5);
                assert_eq!(frame[1], if format.channels == 1 { 0.5 } else { -0.25 });
            }
            stream.read_stereo(&mut out, 1000);
            assert_eq!(
                out, [0.0; 40],
                "guest writes ahead of the write cursor stay visible through the read alias"
            );
            assert_eq!(stream.rendered_samples(), (140, 100));
        }
    }
    #[test]
    fn volume_and_pan_preserve_pending_pcm_when_device_lags_guest() {
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            100,
        );
        let ptr = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, b)
            .unwrap()
            .storage_addr();
        m.cpu.write(ptr, &[192; 100]).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]);
        pump(&mut m).unwrap();
        let stream: adv_device::AudioStream = m.ext.get::<Sound>().audio.stream();
        let mut first = [0.0; 20];
        stream.read_stereo(&mut first, 1000);
        assert_eq!(first, [0.5; 20]);
        // Guest is at 20 ms, while the device has consumed only through 10 ms.
        advance(&mut m, 20_000);
        pump(&mut m).unwrap();
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::SetVolume",
                &[b, (-2000i32) as u32]
            ),
            0
        );
        pump(&mut m).unwrap();
        let mut faded = [0.0; 40];
        stream.read_stereo(&mut faded, 1000);
        assert!(
            faded.iter().all(|value| *value >= 0.049 && *value <= 0.5)
                && faded[10..].iter().all(|value| (*value - 0.05).abs() < 1e-6),
            "volume change introduced a silent gap: {faded:?}"
        );
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::SetPan", &[b, 10000]),
            0
        );
        let mut panned = [0.0; 20];
        stream.read_stereo(&mut panned, 1000);
        assert!(
            panned[10..]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|frame| frame[0] == 0.0 && (frame[1] - 0.05).abs() < 1e-6)
        );
        invoke(
            &mut m,
            "IDirectSoundBuffer8::SetVolume",
            &[b, (-10000i32) as u32],
        );
        let mut muted = [1.0; 20];
        stream.read_stereo(&mut muted, 1000);
        assert!(muted.iter().all(|value| *value >= 0.0 && *value <= 0.05));
        assert_eq!(muted[10..], [0.0; 10]);
    }
    #[test]
    // spec: DEV-AUDIO-1
    fn stop_seek_and_buffer_reuse_cannot_emit_an_older_voice_generation() {
        let mut m = machine();
        let format = Format {
            rate: 1000,
            channels: 1,
            bits: 8,
            ..Format::default()
        };
        let voice = buffer(&mut m, format, 1000);
        let music = buffer(&mut m, format, 1000);
        let voice_storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, voice)
            .unwrap()
            .storage_addr();
        let music_storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, music)
            .unwrap()
            .storage_addr();
        m.cpu.write(voice_storage, &[192; 1000]).unwrap();
        m.cpu.write(music_storage, &[160; 1000]).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[voice, 0, 0, 0]);
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[music, 0, 0, 1]);
        pump(&mut m).unwrap();
        let stream: adv_device::AudioStream = m.ext.get::<Sound>().audio.stream();
        let mut out = [0.0; 20];
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out, [0.75; 20]);
        advance(&mut m, 10_000);
        invoke(&mut m, "IDirectSoundBuffer8::Stop", &[voice]);
        invoke(
            &mut m,
            "IDirectSoundBuffer8::Lock",
            &[voice, 0, 1000, DATA + 128, DATA + 132, 0, 0, 2],
        );
        let pointer = m.cpu.read_u32(DATA + 128).unwrap();
        m.cpu.write(pointer, &[64; 1000]).unwrap();
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Unlock",
                &[voice, pointer, 1000, 0, 0]
            ),
            0
        );
        invoke(
            &mut m,
            "IDirectSoundBuffer8::SetCurrentPosition",
            &[voice, 0],
        );
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[voice, 0, 0, 0]);
        pump(&mut m).unwrap();
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out, [-0.25; 20]);
        invoke(&mut m, "IDirectSoundBuffer8::Stop", &[voice]);
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out, [0.25; 20]);
    }
    #[test]
    fn restarting_a_naturally_ended_buffer_discards_its_unconsumed_old_tail() {
        let mut m = machine();
        let format = Format {
            rate: 1000,
            channels: 1,
            bits: 8,
            ..Format::default()
        };
        let voice = buffer(&mut m, format, 30);
        let storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, voice)
            .unwrap()
            .storage_addr();
        m.cpu.write(storage, &[192; 30]).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[voice, 0, 0, 0]);
        pump(&mut m).unwrap();
        advance(&mut m, 30_000);
        // No callback has consumed the first generation and no pump has normalized
        // natural completion yet. The new Play must not inherit its queued PCM.
        m.cpu.write(storage, &[64; 30]).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[voice, 0, 0, 0]);
        pump(&mut m).unwrap();
        let stream: adv_device::AudioStream = m.ext.get::<Sound>().audio.stream();
        let mut out = [0.0; 80];
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out[..60], [-0.5; 60]);
        assert_eq!(out[60..], [0.0; 20]);
    }
    #[test]
    fn seeking_a_playing_voice_discards_prefetch_from_the_previous_cursor() {
        let mut m = machine();
        let voice = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            1000,
        );
        let storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, voice)
            .unwrap()
            .storage_addr();
        m.cpu.write(storage, &[192; 500]).unwrap();
        m.cpu.write(storage + 500, &[64; 500]).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[voice, 0, 0, 0]);
        pump(&mut m).unwrap();
        let stream: adv_device::AudioStream = m.ext.get::<Sound>().audio.stream();
        let mut out = [0.0; 20];
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out, [0.5; 20]);
        advance(&mut m, 10_000);
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::SetCurrentPosition",
                &[voice, 500]
            ),
            0
        );
        pump(&mut m).unwrap();
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out, [-0.5; 20]);
        assert_eq!(position(&mut m, voice), 500);
    }
    #[test]
    // spec: DEV-AUDIO-1
    fn releasing_a_voice_cannot_leak_its_queue_into_the_next_buffer() {
        let mut m = machine();
        let format = Format {
            rate: 1000,
            channels: 1,
            bits: 8,
            ..Format::default()
        };
        let voice = buffer(&mut m, format, 1000);
        let music = buffer(&mut m, format, 1000);
        let voice_storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, voice)
            .unwrap()
            .storage_addr();
        let music_storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, music)
            .unwrap()
            .storage_addr();
        m.cpu.write(voice_storage, &[192; 1000]).unwrap();
        m.cpu.write(music_storage, &[160; 1000]).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[voice, 0, 0, 0]);
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[music, 0, 0, 1]);
        pump(&mut m).unwrap();
        assert_eq!(invoke(&mut m, "IDirectSoundBuffer8::Release", &[voice]), 0);
        let next_voice = buffer(&mut m, format, 1000);
        let next_storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, next_voice)
            .unwrap()
            .storage_addr();
        m.cpu.write(next_storage, &[64; 1000]).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[next_voice, 0, 0, 0]);
        pump(&mut m).unwrap();
        let stream: adv_device::AudioStream = m.ext.get::<Sound>().audio.stream();
        let mut out = [0.0; 20];
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out, [-0.25; 20]);
    }
    #[test]
    // spec: DEV-AUDIO-2
    fn a_single_release_reclaims_its_mapping_after_a_saturated_command_lane_recovers() {
        let mut m = machine();
        let voice = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            1000,
        );
        let (source, storage) = {
            let buffer = &m.ext.get::<Sound>().buffer(&m.sys.objects, voice).unwrap();
            (buffer.audio_id, buffer.storage_addr())
        };
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[voice, 0, 0, 1]);
        let audio = m.ext.get::<Sound>().audio.clone();
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        for _ in 0..7000 {
            audio.set_gain(source, 0.5);
        }
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Release", &[voice]),
            0,
            "COM references are released exactly once"
        );
        assert!(
            m.ext
                .get::<Sound>()
                .com
                .get::<Object>(&m.sys.objects, voice)
                .is_none()
        );
        assert!(
            m.cpu.read_u8(storage).is_ok(),
            "mapping stays alive until the callback releases the alias"
        );
        let mut output = [0.0; 512];
        for _ in 0..8 {
            reader.read(&mut output, 0);
            pump(&mut m).unwrap();
        }
        assert!(m.ext.get::<Sound>().pending_release.is_empty());
        assert!(
            m.cpu.read_u8(storage).is_err(),
            "the pending removal is retried internally, without a second Release call"
        );
    }
    #[test]
    // spec: DEV-AUDIO-2
    fn saturated_controls_preserve_buffer_state_and_stop_notifications() {
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            1000,
        );
        let source = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, b)
            .unwrap()
            .audio_id;
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]),
            0
        );
        let event = m.sys.objects.insert(WaitObject::Event {
            manual_reset: false,
            signaled: false,
        });
        let sound = m.ext.get::<Sound>();
        sound
            .com
            .get_mut::<Object>(&mut m.sys.objects, b)
            .unwrap()
            .buffer
            .as_mut()
            .unwrap()
            .notifications
            .push((u32::MAX, event));
        let audio = sound.audio.clone();
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        // A loop break means nothing to a ring: it only takes a command slot.
        for _ in 0..6144 {
            assert!(audio.break_loop(source));
        }
        assert!(!audio.break_loop(source));
        let before = {
            let buf = m.ext.get::<Sound>().buffer(&m.sys.objects, b).unwrap();
            (
                buf.playing,
                buf.looping,
                buf.base,
                buf.anchor,
                buf.frequency,
                buf.generation,
            )
        };
        // A rate change takes no command slot; it waits behind the ring's
        // Locks and Unlocks instead.
        while audio.committed(source, 0, 0) {}
        for (name, args) in [
            ("Stop", vec![b]),
            ("SetCurrentPosition", vec![b, 100]),
            ("Play", vec![b, 0, 0, 0]),
            ("SetFrequency", vec![b, 2000]),
        ] {
            assert_eq!(
                invoke(&mut m, &format!("IDirectSoundBuffer8::{name}"), &args),
                INVALID_CALL,
                "{name} must report backpressure"
            );
            let buf = m.ext.get::<Sound>().buffer(&m.sys.objects, b).unwrap();
            assert_eq!(
                (
                    buf.playing,
                    buf.looping,
                    buf.base,
                    buf.anchor,
                    buf.frequency,
                    buf.generation
                ),
                before
            );
        }
        assert!(m.ext.get::<Sound>().ready_notices.is_empty());
        for _ in 0..4 {
            reader.read(&mut [0.0; 2], 0);
            audio.maintain();
        }
        assert_eq!(invoke(&mut m, "IDirectSoundBuffer8::Stop", &[b]), 0);
        reader.read(&mut [0.0; 2], 0);
        pump(&mut m).unwrap();
        assert!(!audio.active());
        assert!(matches!(
            m.sys.objects.get(event),
            Some(WaitObject::Event { signaled: true, .. })
        ));
    }

    #[test]
    fn seek_with_one_command_slot_commits_position_and_generation_together() {
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            1000,
        );
        let (source, voice) = {
            let buf = m.ext.get::<Sound>().buffer(&m.sys.objects, b).unwrap();
            (buf.audio_id, buf.voice.clone().unwrap())
        };
        let audio = m.ext.get::<Sound>().audio.clone();
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        // A loop break means nothing to a ring: it only takes a command slot.
        for _ in 0..6143 {
            assert!(audio.break_loop(source));
        }
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::SetCurrentPosition", &[b, 100]),
            0
        );
        let generation = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, b)
            .unwrap()
            .generation;
        for _ in 0..4 {
            reader.read(&mut [0.0; 2], 0);
            audio.maintain();
        }
        assert_eq!(voice.cursor(0, generation), Some(100));
    }
    #[test]
    // spec: DEV-AUDIO-2
    fn notifications_wrap_and_natural_stop_signal_real_events() {
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            100,
        );
        let notify = query(&mut m, b, &IID_NOTIFY);
        let at_zero = m.sys.objects.insert(WaitObject::Event {
            manual_reset: true,
            signaled: false,
        });
        let at_end = m.sys.objects.insert(WaitObject::Event {
            manual_reset: true,
            signaled: false,
        });
        for (i, value) in [0, at_zero, u32::MAX, at_end].into_iter().enumerate() {
            m.cpu.write_u32(DATA + 300 + i as u32 * 4, value).unwrap();
        }
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundNotify::SetNotificationPositions",
                &[notify, 2, DATA + 300]
            ),
            0
        );
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 0]);
        advance(&mut m, 1_000);
        pump(&mut m).unwrap();
        assert!(matches!(
            m.sys.objects.get(at_zero),
            Some(WaitObject::Event { signaled: true, .. })
        ));
        assert!(matches!(
            m.sys.objects.get(at_end),
            Some(WaitObject::Event {
                signaled: false,
                ..
            })
        ));
        advance(&mut m, 100_000);
        assert_eq!(pump(&mut m).unwrap(), Some(m.sys.clock.now_us()));
        assert!(matches!(
            m.sys.objects.get(at_end),
            Some(WaitObject::Event { signaled: true, .. })
        ));
        assert_eq!(position(&mut m, b), 0);
        assert!(
            !m.ext
                .get::<Sound>()
                .buffer(&m.sys.objects, b)
                .unwrap()
                .playing
        );
        assert_eq!(invoke(&mut m, "IDirectSoundBuffer8::Release", &[b]), 0);
        assert!(m.ext.get::<Sound>().buffer(&m.sys.objects, b).is_some());
        assert_eq!(invoke(&mut m, "IDirectSoundNotify::Release", &[notify]), 0);
        assert!(m.ext.get::<Sound>().buffer(&m.sys.objects, b).is_none());
    }
    #[test]
    fn headless_streaming_stays_bounded_without_device_consumption() {
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            100,
        );
        let ptr = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, b)
            .unwrap()
            .storage_addr();
        m.cpu.write(ptr, &[192; 100]).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]);
        for _ in 0..1000 {
            pump(&mut m).unwrap();
            advance(&mut m, 10_000);
        }
        assert!(m.ext.get::<Sound>().nonzero_samples > 19000);
        assert_eq!(position(&mut m, b), 0);
        assert_eq!(invoke(&mut m, "IDirectSoundBuffer8::Release", &[b]), 0);
        assert!(!m.ext.get::<Sound>().audio.active());
    }
    #[test]
    fn guest_calls_com_vtable_and_stdcall_restores_stack() {
        use iced_x86::code_asm::*;
        let mut m = machine();
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            100,
        );
        let code = 0x400000;
        m.cpu.map(code, 4096, Prot::RX).unwrap();
        let mut a = CodeAssembler::new(32).unwrap();
        a.mov(ebx, esp).unwrap();
        a.mov(eax, b).unwrap();
        a.mov(ecx, dword_ptr(eax)).unwrap();
        a.push(1).unwrap();
        a.push(0).unwrap();
        a.push(0).unwrap();
        a.push(eax).unwrap();
        a.call(dword_ptr(ecx + 12 * 4)).unwrap();
        a.sub(ebx, esp).unwrap();
        a.mov(dword_ptr((DATA + 512) as i32), ebx).unwrap();
        a.ret().unwrap();
        m.cpu
            .write(code, &a.assemble(u64::from(code)).unwrap())
            .unwrap();
        m.spawn("audio-com", code, &[], 65536).unwrap();
        assert!(matches!(m.run(), adv_machine::RunResult::Exited(0)));
        assert_eq!(m.cpu.read_u32(DATA + 512).unwrap(), 0);
        assert!(
            m.ext
                .get::<Sound>()
                .buffer(&m.sys.objects, b)
                .unwrap()
                .playing
        );
    }

    #[test]
    fn duplicate_sound_buffer_plays_concurrently_and_controls_independently() {
        let mut m = machine();
        let dev = device(&mut m);
        let format = Format {
            rate: 1000,
            channels: 1,
            bits: 8,
            ..Format::default()
        };
        let orig = buffer(&mut m, format, 100);
        let orig_storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, orig)
            .unwrap()
            .storage_addr();
        m.cpu.write(orig_storage, &[192; 100]).unwrap(); // amplitude 0.5

        // Duplicate orig -> dup
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::DuplicateSoundBuffer",
                &[dev, orig, DATA + 128]
            ),
            0
        );
        let dup = m.cpu.read_u32(DATA + 128).unwrap();
        assert_ne!(orig, dup);

        // Both can play simultaneously
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[orig, 0, 0, 1]);
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[dup, 0, 0, 1]);
        pump(&mut m).unwrap();
        let stream: adv_device::AudioStream = m.ext.get::<Sound>().audio.stream();
        let mut out = [0.0; 20];
        stream.read_stereo(&mut out, 1000);
        assert_eq!(
            out, [1.0; 20],
            "both voices play concurrently and mix: 0.5 + 0.5 = 1.0"
        );

        // Stop orig, dup keeps playing
        invoke(&mut m, "IDirectSoundBuffer8::Stop", &[orig]);
        pump(&mut m).unwrap();
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out, [0.5; 20], "dup continues playing after orig stops");

        // Adjust volume on dup, orig is unaffected
        invoke(
            &mut m,
            "IDirectSoundBuffer8::SetVolume",
            &[dup, (-600i32) as u32],
        );
        assert_eq!(
            m.ext
                .get::<Sound>()
                .buffer(&m.sys.objects, dup)
                .unwrap()
                .volume,
            -600
        );
        assert_eq!(
            m.ext
                .get::<Sound>()
                .buffer(&m.sys.objects, orig)
                .unwrap()
                .volume,
            0
        );

        // Seek on dup, orig cursor is unaffected
        invoke(
            &mut m,
            "IDirectSoundBuffer8::SetCurrentPosition",
            &[dup, 50],
        );
        assert_eq!(position(&mut m, dup), 50);
        assert_eq!(position(&mut m, orig), 0);

        // Lock & Unlock on orig writes to shared storage and affects both
        invoke(
            &mut m,
            "IDirectSoundBuffer8::Lock",
            &[orig, 0, 100, DATA + 132, DATA + 136, 0, 0, 2],
        );
        let p1 = m.cpu.read_u32(DATA + 132).unwrap();
        assert_eq!(p1, orig_storage);
        // Lock on dup while orig is locked must be independent (orig is locked, dup is not)
        assert!(
            !m.ext
                .get::<Sound>()
                .buffer(&m.sys.objects, orig)
                .unwrap()
                .locks
                .is_empty()
        );
        assert!(
            m.ext
                .get::<Sound>()
                .buffer(&m.sys.objects, dup)
                .unwrap()
                .locks
                .is_empty()
        );

        // Write new samples via orig lock
        m.cpu.write(p1, &[128; 100]).unwrap(); // silence
        invoke(
            &mut m,
            "IDirectSoundBuffer8::Unlock",
            &[orig, p1, 100, 0, 0],
        );

        // Lock dup to verify it points to the exact same shared memory
        invoke(
            &mut m,
            "IDirectSoundBuffer8::Lock",
            &[dup, 0, 100, DATA + 140, DATA + 144, 0, 0, 2],
        );
        let dup_p1 = m.cpu.read_u32(DATA + 140).unwrap();
        assert_eq!(dup_p1, orig_storage);
        invoke(
            &mut m,
            "IDirectSoundBuffer8::Unlock",
            &[dup, dup_p1, 100, 0, 0],
        );

        // Clean up
        invoke(&mut m, "IDirectSoundBuffer8::Release", &[orig]);
        invoke(&mut m, "IDirectSoundBuffer8::Release", &[dup]);
        invoke(&mut m, "IDirectSound8::Release", &[dev]);
    }

    #[test]
    fn releasing_original_keeps_duplicate_alive_for_playback_lock_and_further_cloning() {
        let mut m = machine();
        let dev = device(&mut m);
        let format = Format {
            rate: 1000,
            channels: 1,
            bits: 8,
            ..Format::default()
        };
        let orig = buffer(&mut m, format, 100);
        let storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, orig)
            .unwrap()
            .storage_addr();
        m.cpu.write(storage, &[192; 100]).unwrap();

        // Duplicate orig -> dup1
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::DuplicateSoundBuffer",
                &[dev, orig, DATA + 128]
            ),
            0
        );
        let dup1 = m.cpu.read_u32(DATA + 128).unwrap();

        // Release original buffer
        assert_eq!(invoke(&mut m, "IDirectSoundBuffer8::Release", &[orig]), 0);
        pump(&mut m).unwrap();

        // Storage MUST still be mapped and valid in guest memory
        assert!(m.cpu.read_u8(storage).is_ok());

        // dup1 can still play
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[dup1, 0, 0, 1]);
        pump(&mut m).unwrap();
        let stream: adv_device::AudioStream = m.ext.get::<Sound>().audio.stream();
        let mut out = [0.0; 20];
        stream.read_stereo(&mut out, 1000);
        assert_eq!(out, [0.5; 20]);

        // dup1 can still Lock and write
        invoke(
            &mut m,
            "IDirectSoundBuffer8::Lock",
            &[dup1, 0, 100, DATA + 132, DATA + 136, 0, 0, 2],
        );
        let p = m.cpu.read_u32(DATA + 132).unwrap();
        assert_eq!(p, storage);
        m.cpu.write(p, &[255; 100]).unwrap(); // amplitude ~1.0
        invoke(&mut m, "IDirectSoundBuffer8::Unlock", &[dup1, p, 100, 0, 0]);

        // dup1 can be cloned to dup2 even after original is long dead!
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::DuplicateSoundBuffer",
                &[dev, dup1, DATA + 140]
            ),
            0
        );
        let dup2 = m.cpu.read_u32(DATA + 140).unwrap();
        invoke(&mut m, "IDirectSoundBuffer8::Play", &[dup2, 0, 0, 1]);
        pump(&mut m).unwrap();

        // Now test saturated retirement when releasing remaining clones
        let audio = m.ext.get::<Sound>().audio.clone();
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        for _ in 0..7000 {
            audio.set_gain(1, 0.5);
        }

        // Release dup1
        assert_eq!(invoke(&mut m, "IDirectSoundBuffer8::Release", &[dup1]), 0);
        pump(&mut m).unwrap();
        // dup2 is still alive, so storage MUST NOT be freed yet
        assert!(m.cpu.read_u8(storage).is_ok());

        // Release dup2
        assert_eq!(invoke(&mut m, "IDirectSoundBuffer8::Release", &[dup2]), 0);

        // Drain reader & pump to let retirement complete
        let mut output = [0.0; 512];
        for _ in 0..8 {
            reader.read(&mut output, 0);
            pump(&mut m).unwrap();
        }

        assert!(m.ext.get::<Sound>().pending_release.is_empty());
        assert!(m.ext.get::<Sound>().storage_records.is_empty());
        assert!(
            m.cpu.read_u8(storage).is_err(),
            "shared storage reclaimed exactly once after all clones release"
        );
    }

    #[test]
    fn duplicate_sound_buffer_rejects_primary_buffer_and_invalid_args() {
        let mut m = machine();
        let dev = device(&mut m);
        let objects = m.sys.objects.object_count();
        let header = heap_next(&mut m);
        // Invalid structure size is distinct from an unsupported capability.
        m.cpu.write_u32(DATA, 19).unwrap();
        // A 3D hardware voice, which Windows also refuses with E_NOTIMPL.
        m.cpu.write_u32(DATA + 4, 0x14).unwrap();
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::CreateSoundBuffer",
                &[dev, DATA, DATA + 128, 0]
            ),
            INVALID
        );
        assert!(
            m.ext
                .get_or_default::<adv_abi::ApiDiagnostics>()
                .warnings
                .is_empty()
        );
        m.cpu.write_u32(DATA, 20).unwrap();
        for _ in 0..128 {
            m.cpu.write_u32(DATA + 128, 0xcccccccc).unwrap();
            assert_eq!(
                invoke(
                    &mut m,
                    "IDirectSound8::CreateSoundBuffer",
                    &[dev, DATA, DATA + 128, 0]
                ),
                UNSUPPORTED
            );
            assert_eq!(m.cpu.read_u32(DATA + 128).unwrap(), 0);
        }
        let diagnostics = m.ext.get::<adv_abi::ApiDiagnostics>();
        assert_eq!(diagnostics.warnings.len(), 1);
        let ((api, reason), count) = diagnostics.warnings.first_key_value().unwrap();
        assert_eq!(api, "dsound.dll!IDirectSound8::CreateSoundBuffer");
        assert!(reason.contains("flags=0x00000014"));
        assert!(reason.contains("unsupported_mask=0x00000004"));
        assert!(reason.contains("HRESULT=0x80004001"));
        assert_eq!(*count, 128);
        assert_eq!(m.sys.objects.object_count(), objects);
        assert_eq!(heap_next(&mut m), header);
        assert!(m.ext.get::<Sound>().buffer_ids.is_empty());
        // A primary buffer ignores DSBCAPS_LOCHARDWARE, as on Windows.
        // spec: DEV-AUDIO-9
        m.cpu.write_u32(DATA, 20).unwrap();
        m.cpu.write_u32(DATA + 4, 5).unwrap(); // PRIMARYBUFFER | LOCHARDWARE
        m.cpu.write_u32(DATA + 8, 0).unwrap();
        m.cpu.write_u32(DATA + 12, 0).unwrap();
        m.cpu.write_u32(DATA + 16, 0).unwrap();
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::CreateSoundBuffer",
                &[dev, DATA, DATA + 128, 0]
            ),
            0
        );
        let primary = m.cpu.read_u32(DATA + 128).unwrap();
        assert_eq!(m.ext.get::<adv_abi::ApiDiagnostics>().warnings.len(), 1);
        assert_eq!(
            *m.ext
                .get::<adv_abi::ApiDiagnostics>()
                .warnings
                .values()
                .next()
                .unwrap(),
            128
        );
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::DuplicateSoundBuffer",
                &[dev, primary, DATA + 132]
            ),
            0x88780032, // DSERR_INVALIDCALL
        );
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::DuplicateSoundBuffer",
                &[dev, primary, 0]
            ),
            INVALID,
        );
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::DuplicateSoundBuffer",
                &[dev, 0, DATA + 132]
            ),
            INVALID,
        );
        invoke(&mut m, "IDirectSoundBuffer8::Release", &[primary]);
        invoke(&mut m, "IDirectSound8::Release", &[dev]);
    }

    #[test]
    // spec: DEV-AUDIO-1
    fn live_cursors_hold_staged_window_before_first_callback_and_across_seek() {
        let audio = AudioControl::new(true);
        let mut m = machine_for_process(
            adv_machine::ObjectLimits::default(),
            0x1000,
            Some(audio.clone()),
        );
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 2,
                bits: 16,
                ..Format::default()
            },
            400,
        );
        let storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, b)
            .unwrap()
            .storage_addr();
        let first_half: Vec<u8> = 16384i16
            .to_le_bytes()
            .into_iter()
            .cycle()
            .take(200)
            .collect();
        let second_half: Vec<u8> = (-16384i16)
            .to_le_bytes()
            .into_iter()
            .cycle()
            .take(200)
            .collect();
        m.cpu.write(storage, &first_half).unwrap();
        m.cpu.write(storage + 200, &second_half).unwrap();

        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        reader.read(&mut [0.0; 4000], 0);
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]),
            0
        );
        let cursors = |m: &mut Machine<JitCpu>| {
            assert_eq!(
                invoke(
                    m,
                    "IDirectSoundBuffer8::GetCurrentPosition",
                    &[b, DATA + 124, DATA + 128]
                ),
                0
            );
            (
                m.cpu.read_u32(DATA + 124).unwrap(),
                m.cpu.read_u32(DATA + 128).unwrap(),
            )
        };

        // Before the first callback services Play, play stays anchored at base (0) while write
        // already exposes the initial 30 ms (120-byte) staged lead, even if guest time advances.
        advance(&mut m, 15_000);
        assert_eq!(cursors(&mut m), (0, 120));

        // First callback mixes 10 frames (40 bytes) and stages 30 frames ahead (write = 160).
        let mut out = [0.0; 20];
        reader.read(&mut out, 1_000_000);
        assert!(out.iter().all(|&sample| (sample - 0.5).abs() < 1e-6));
        assert_eq!(cursors(&mut m), (0, 160));

        // Seeking mid-playback discards the old generation's staged tail and immediately reports
        // the new staged window [200, 320) before the next callback arrives.
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::SetCurrentPosition", &[b, 200]),
            0
        );
        advance(&mut m, 15_000);
        assert_eq!(cursors(&mut m), (200, 320));

        reader.read(&mut out, 1_000_000);
        assert!(out.iter().all(|&sample| (sample + 0.5).abs() < 1e-6));
        assert_eq!(cursors(&mut m), (200, 360));
    }

    #[test]
    // spec: DEV-AUDIO-1
    fn retune_resamples_staged_source_frames_without_rereading_or_rewinding_write_cursor() {
        let audio = AudioControl::new(true);
        let mut m = machine_for_process(
            adv_machine::ObjectLimits::default(),
            0x1000,
            Some(audio.clone()),
        );
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            200,
        );
        let storage = m
            .ext
            .get::<Sound>()
            .buffer(&m.sys.objects, b)
            .unwrap()
            .storage_addr();
        m.cpu.write(storage, &[192; 200]).unwrap();
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        reader.read(&mut [0.0; 4000], 0);
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]),
            0
        );
        let mut first = [0.0; 20];
        reader.read(&mut first, 1_000_000);
        assert_eq!(first, [0.5; 20]);
        assert_eq!(write_cursor(&mut m, b), 40);

        // Overwrite already-committed bytes 0..40 in guest memory, then step down to 500 Hz.
        // The write cursor must not rewind below 40 before the next callback, and the mixer must
        // resample the staged +0.5 source frames 10..20 rather than rereading -0.5 from RAM.
        m.cpu.write(storage, &[64; 40]).unwrap();
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::SetFrequency", &[b, 500]),
            0
        );
        assert_eq!(write_cursor(&mut m, b), 40);
        let mut half_rate = [0.0; 40];
        reader.read(&mut half_rate, 1_000_000);
        assert!(
            half_rate.iter().all(|&sample| sample > 0.2)
                && half_rate[4..].iter().all(|&sample| sample > 0.45),
            "expected staged +0.5 frames after downward retune, got {half_rate:?}"
        );

        // Step up to 2000 Hz while frames 20..40 are still staged; those 20 source frames must
        // play out over 10 device frames as +0.5 without rereading overwritten guest bytes.
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::SetFrequency", &[b, 2000]),
            0
        );
        let mut double_rate = [0.0; 20];
        reader.read(&mut double_rate, 1_000_000);
        assert!(
            double_rate.iter().all(|&sample| sample > 0.2)
                && double_rate[4..].iter().all(|&sample| sample > 0.45),
            "expected staged +0.5 frames after upward retune, got {double_rate:?}"
        );
    }

    #[test]
    // spec: DEV-AUDIO-1
    fn short_ring_caps_staged_lead_at_half_buffer_and_non_looping_end_resets_both_cursors() {
        let format = Format {
            rate: 1000,
            channels: 1,
            bits: 8,
            ..Format::default()
        };

        // Without live output: a 40-ms (40-byte) ring caps lead at 20 bytes (half the buffer)
        // instead of 30 bytes, and a 1-frame ring stays at 0.
        let mut offline = machine();
        let short_offline = buffer(&mut offline, format, 40);
        assert_eq!(
            invoke(
                &mut offline,
                "IDirectSoundBuffer8::Play",
                &[short_offline, 0, 0, 1]
            ),
            0
        );
        assert_eq!(position(&mut offline, short_offline), 0);
        assert_eq!(write_cursor(&mut offline, short_offline), 20);
        let single_frame = buffer(&mut offline, format, 1);
        assert_eq!(
            invoke(
                &mut offline,
                "IDirectSoundBuffer8::Play",
                &[single_frame, 0, 0, 1]
            ),
            0
        );
        assert_eq!(position(&mut offline, single_frame), 0);
        assert_eq!(write_cursor(&mut offline, single_frame), 0);

        // With live output: a 40-byte ring stages 20 bytes on Play, and a non-looping buffer
        // resets both cursors to (0, 0) as soon as the mixer finishes it, even before pump().
        let audio = AudioControl::new(true);
        let mut live = machine_for_process(
            adv_machine::ObjectLimits::default(),
            0x1000,
            Some(audio.clone()),
        );
        let short_live = buffer(&mut live, format, 40);
        let one_shot = buffer(&mut live, format, 40);
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        reader.read(&mut [0.0; 4000], 0);
        assert_eq!(
            invoke(
                &mut live,
                "IDirectSoundBuffer8::Play",
                &[short_live, 0, 0, 1]
            ),
            0
        );
        assert_eq!(position(&mut live, short_live), 0);
        assert_eq!(write_cursor(&mut live, short_live), 20);

        assert_eq!(
            invoke(
                &mut live,
                "IDirectSoundBuffer8::SetCurrentPosition",
                &[one_shot, 12]
            ),
            0
        );
        assert_eq!(
            invoke(&mut live, "IDirectSoundBuffer8::Play", &[one_shot, 0, 0, 0]),
            0
        );
        let mut chunk = [0.0; 20];
        reader.read(&mut chunk, 1_000_000);
        // Hardware delay keeps playback clock behind pts, so non-looping play clamps at minimum
        // 12 while staging through all 40 bytes wraps write to 0 (< dwBufferBytes).
        assert_eq!(position(&mut live, one_shot), 12);
        assert_eq!(write_cursor(&mut live, one_shot), 0);

        let mut finish = [0.0; 60];
        reader.read(&mut finish, 1_000_000);
        // While the final 18 mixed frames are still draining through hardware delay, play stays
        // clamped at minimum (12) and write stays at 0 without wrapping past 0.
        assert_eq!(position(&mut live, one_shot), 12);
        assert_eq!(write_cursor(&mut live, one_shot), 0);

        // Once DAC playback passes the final frame, both cursors reset to (0, 0) even before pump.
        reader.read(&mut [0.0; 20], 0);
        assert_eq!(position(&mut live, one_shot), 0);
        assert_eq!(write_cursor(&mut live, one_shot), 0);
    }

    #[test]
    // spec: DEV-AUDIO-1
    fn partial_preload_streaming_plays_sub_30ms_packets_without_silence_hole() {
        let audio = AudioControl::new(true);
        let mut m = machine_for_process(
            adv_machine::ObjectLimits::default(),
            0x1000,
            Some(audio.clone()),
        );
        let b = buffer(
            &mut m,
            Format {
                rate: 1000,
                channels: 1,
                bits: 8,
                ..Format::default()
            },
            100,
        );
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        reader.read(&mut [0.0; 4000], 0);

        let lock_write_unlock = |m: &mut Machine<JitCpu>, offset: u32, bytes: &[u8]| {
            let len = bytes.len() as u32;
            assert_eq!(
                invoke(
                    m,
                    "IDirectSoundBuffer8::Lock",
                    &[b, offset, len, DATA + 128, DATA + 132, 0, 0, 0]
                ),
                0
            );
            let p1 = m.cpu.read_u32(DATA + 128).unwrap();
            let n1 = m.cpu.read_u32(DATA + 132).unwrap();
            assert_eq!(n1, len);
            m.cpu.write(p1, bytes).unwrap();
            assert_eq!(
                invoke(m, "IDirectSoundBuffer8::Unlock", &[b, p1, n1, 0, 0]),
                0
            );
        };

        // Preload a single 20-ms packet (< 30 ms write lead), start playback, mix 10 ms, and then
        // deliver packet 2 at 20..40 ms (inside the active 30-ms write-cursor lead).
        lock_write_unlock(&mut m, 0, &[192; 20]);
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]),
            0
        );
        let mut first_10ms = [0.0; 20];
        reader.read(&mut first_10ms, 1_000_000);
        assert_eq!(first_10ms, [0.5; 20]);
        assert_eq!(write_cursor(&mut m, b), 40);

        lock_write_unlock(&mut m, 20, &[192; 20]);
        let mut next_30ms = [0.0; 60];
        reader.read(&mut next_30ms, 1_000_000);
        assert_eq!(
            next_30ms, [0.5; 60],
            "sub-30ms streaming packet unlocked inside write lead must not hit pre-staged silence"
        );
    }

    #[test]
    // spec: DEV-AUDIO-1
    fn live_streaming_play_cursor_quantizes_to_10ms_blocks_while_keeping_write_lead() {
        let audio = AudioControl::new(true);
        let mut m = machine_for_process(
            adv_machine::ObjectLimits::default(),
            0x1000,
            Some(audio.clone()),
        );
        // 1-second 44.1 kHz stereo 16-bit streaming buffer (matching Wine's DSoundRender).
        let b = buffer(
            &mut m,
            Format {
                rate: 44_100,
                channels: 2,
                bits: 16,
                ..Format::default()
            },
            44_100 * 4,
        );
        let mut reader = audio.stream().device_reader(48_000, 2).unwrap();
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[b, 0, 0, 1]),
            0
        );
        // Mix 500 ms so the live voice is well ahead of wall-time elapsed during test setup.
        let mut out = vec![0.0; 48_000 / 2 * 2];
        reader.read(&mut out, 0);

        let clock = audio.playback_clock();
        // Pick a 10 ms boundary safely above observed_us and below the 500 ms frontier.
        let base = ((clock.now_us(0) / 10_000) + 2) * 10_000;
        let cursors_at = |m: &mut Machine<JitCpu>, device_us: u64| {
            clock.publish_device(device_us, 0);
            assert_eq!(
                invoke(
                    m,
                    "IDirectSoundBuffer8::GetCurrentPosition",
                    &[b, DATA + 124, DATA + 128]
                ),
                0
            );
            (
                m.cpu.read_u32(DATA + 124).unwrap(),
                m.cpu.read_u32(DATA + 128).unwrap(),
            )
        };

        let (p0, w0) = cursors_at(&mut m, base);
        let (p_mid, _) = cursors_at(&mut m, base + 4_000);
        let (p_end, _) = cursors_at(&mut m, base + 9_000);
        let (p_next, w_next) = cursors_at(&mut m, base + 10_000);

        assert_eq!(
            p0, p_mid,
            "play cursor must hold steady inside a 10 ms block"
        );
        assert_eq!(
            p0, p_end,
            "play cursor must hold steady until the next 10 ms block"
        );
        assert_eq!(
            p_next.wrapping_sub(p0),
            441 * 4,
            "play cursor must step by one 10 ms block (1764 bytes at 44.1 kHz stereo)"
        );
        let ring = 44_100 * 4;
        let staged_bytes = (44_100 * 30 / 1_000) * 4;
        assert!((w0 + ring - p0) % ring >= staged_bytes);
        assert!((w_next + ring - p_next) % ring >= staged_bytes);
    }

    // spec: WINE-AUD-7
    #[test]
    fn extended_pcm_float_and_extensible_formats_create_query_and_mix() {
        let audio = AudioControl::new(true);
        let mut m = machine_for_process(
            adv_machine::ObjectLimits::default(),
            0x1000,
            Some(audio.clone()),
        );
        let dev = device(&mut m);
        let mut reader = audio.stream().device_reader(1000, 2).unwrap();
        reader.read(&mut [0.0; 4000], 0);

        // Like Windows, an inconsistent description is invalid before any
        // object exists; only a consistent one that cannot mix is a bad format.
        // spec: DEV-AUDIO-10
        m.cpu.write(DATA + 64, &[0u8; 40]).unwrap();
        m.cpu.write_u32(DATA + 64, (2 << 16) | 0xfffe).unwrap();
        m.cpu.write_u32(DATA + 68, 44100).unwrap();
        m.cpu.write_u32(DATA + 72, 44100 * 8).unwrap();
        m.cpu.write_u32(DATA + 76, (32 << 16) | 8).unwrap();
        m.cpu.write_u32(DATA + 80, 10).unwrap(); // cbSize < 22
        for (i, v) in [20u32, 0x80, 800, 0, DATA + 64].into_iter().enumerate() {
            m.cpu.write_u32(DATA + i as u32 * 4, v).unwrap();
        }
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSound8::CreateSoundBuffer",
                &[dev, DATA, DATA + 128, 0]
            ),
            INVALID
        );
        // An unknown tag cannot be mixed at all, and a missing format is invalid.
        m.cpu.write_u32(DATA + 64, (2 << 16) | 2).unwrap();
        let create = |m: &mut Machine<JitCpu>| {
            invoke(
                m,
                "IDirectSound8::CreateSoundBuffer",
                &[dev, DATA, DATA + 128, 0],
            )
        };
        assert_eq!(create(&mut m), UNSUPPORTED);
        m.cpu.write_u32(DATA + 16, 0).unwrap();
        assert_eq!(create(&mut m), INVALID);
        // A consistent PCM format outside the mixer's rates is a bad format.
        m.cpu.write_u32(DATA + 16, DATA + 64).unwrap();
        m.cpu.write_u32(DATA + 64, (2 << 16) | 1).unwrap();
        m.cpu.write_u32(DATA + 68, 50).unwrap();
        m.cpu.write_u32(DATA + 72, 50 * 8).unwrap();
        assert_eq!(create(&mut m), 0x88780064);

        let formats = [
            Format {
                rate: 1000,
                channels: 2,
                bits: 24,
                float: false,
                extensible: None,
            },
            Format {
                rate: 1000,
                channels: 2,
                bits: 32,
                float: false,
                extensible: None,
            },
            Format {
                rate: 1000,
                channels: 2,
                bits: 32,
                float: true,
                extensible: None,
            },
            Format {
                rate: 1000,
                channels: 6,
                bits: 32,
                float: true,
                extensible: Some(Extensible {
                    valid_bits: 32,
                    channel_mask: 0x3f,
                }),
            },
            Format {
                rate: 1000,
                channels: 2,
                bits: 32,
                float: false,
                extensible: Some(Extensible {
                    valid_bits: 24,
                    channel_mask: 3,
                }),
            },
        ];
        for fmt in formats {
            let expected_bytes = fmt.bytes();
            let buf = buffer(&mut m, fmt, fmt.align() * 100);
            m.cpu.write_u32(DATA + 300, 0).unwrap();
            assert_eq!(
                invoke(
                    &mut m,
                    "IDirectSoundBuffer8::GetFormat",
                    &[buf, 0, 0, DATA + 300]
                ),
                0
            );
            assert_eq!(
                m.cpu.read_u32(DATA + 300).unwrap(),
                expected_bytes.len() as u32
            );
            if expected_bytes.len() > 18 {
                assert_eq!(
                    invoke(
                        &mut m,
                        "IDirectSoundBuffer8::GetFormat",
                        &[buf, DATA + 304, 18, DATA + 300]
                    ),
                    INVALID
                );
            }
            assert_eq!(
                invoke(
                    &mut m,
                    "IDirectSoundBuffer8::GetFormat",
                    &[buf, DATA + 304, expected_bytes.len() as u32, DATA + 300]
                ),
                0
            );
            let mut got = vec![0u8; expected_bytes.len()];
            m.cpu.read(DATA + 304, &mut got).unwrap();
            assert_eq!(got, expected_bytes);
            assert_eq!(invoke(&mut m, "IDirectSoundBuffer8::Release", &[buf]), 0);
        }

        // Verify 32-bit IEEE float stereo playback through shared mixer ring.
        let float_fmt = formats[2];
        let buf = buffer(&mut m, float_fmt, float_fmt.align() * 100);
        assert_eq!(
            invoke(
                &mut m,
                "IDirectSoundBuffer8::Lock",
                &[buf, 0, 16, DATA + 128, DATA + 132, 0, 0, 0]
            ),
            0
        );
        let p1 = m.cpu.read_u32(DATA + 128).unwrap();
        let mut samples = Vec::new();
        for s in [0.5f32, -0.25, 0.5, -0.25] {
            samples.extend_from_slice(&s.to_le_bytes());
        }
        m.cpu.write(p1, &samples).unwrap();
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Unlock", &[buf, p1, 16, 0, 0]),
            0
        );
        assert_eq!(
            invoke(&mut m, "IDirectSoundBuffer8::Play", &[buf, 0, 0, 0]),
            0
        );
        let mut out = [0.0; 4];
        reader.read(&mut out, 1_000_000);
        assert_eq!(out, [0.5, -0.25, 0.5, -0.25]);
    }

    // spec: DEV-AUDIO-9
    #[test]
    fn device_creation_and_initialize_accept_guid_null_while_get_device_id_rejects_it() {
        let mut m = machine();
        let owners = m.sys.objects.object_count();
        let guid_null = [0u8; 16];
        let bad_guid = [0x11u8; 16];

        let invoke_abi = |m: &mut Machine<JitCpu>, name: &str, args: &[u32]| -> u32 {
            m.resolve_import("dsound.dll", name).unwrap();
            let (thunk, handler) = m
                .sys
                .thunks
                .iter()
                .find(|(_, t)| t.module == "dsound.dll" && t.name == name)
                .map(|(index, t)| (index, t.f.handler))
                .unwrap();
            m.cpu.set_reg(Reg::Esp, STACK);
            m.cpu.write(STACK, &[0; 40]).unwrap();
            for (i, &arg) in args.iter().enumerate() {
                m.cpu.write_u32(STACK + 4 + i as u32 * 4, arg).unwrap();
            }
            match handler(&mut Env {
                context: m.sys.current,
                cpu: &mut m.cpu,
                sys: &mut m.sys,
                ext: &mut m.ext,
                thunk,
            }) {
                Outcome::Return(hr) => hr,
                _ => panic!("{name} did not return"),
            }
        };

        m.cpu.write(DATA, &guid_null).unwrap();
        m.cpu
            .write(DATA + 16, &enumeration::PLAYBACK_DEVICE)
            .unwrap();
        m.cpu
            .write(DATA + 32, &enumeration::DEFAULT_PLAYBACK[0])
            .unwrap();
        m.cpu.write(DATA + 48, &bad_guid).unwrap();

        for name in ["#1", "DirectSoundCreate", "DirectSoundCreate8"] {
            for guid_addr in [0, DATA, DATA + 16, DATA + 32] {
                m.cpu.write_u32(DATA + 128, 0).unwrap();
                assert_eq!(invoke(&mut m, name, &[guid_addr, DATA + 128, 0]), 0);
                let ptr = m.cpu.read_u32(DATA + 128).unwrap();
                assert_ne!(ptr, 0);
                assert_eq!(invoke(&mut m, "IDirectSound8::Release", &[ptr]), 0);
            }
            assert_eq!(invoke(&mut m, name, &[DATA + 48, DATA + 128, 0]), NO_DRIVER);
            assert_eq!(m.cpu.read_u32(DATA + 128).unwrap(), 0);
            assert_eq!(
                invoke(&mut m, name, &[DATA + 48, DATA + 128, DATA]),
                0x8004_0110
            );
            assert_eq!(invoke(&mut m, name, &[0x10, DATA + 128, 0]), INVALID);
            m.ext.get_mut::<Sound>().enabled = false;
            assert_eq!(invoke(&mut m, name, &[DATA, DATA + 128, 0]), NO_DRIVER);
            m.ext.get_mut::<Sound>().enabled = true;
        }

        for (class, iid) in [(CLSID_DEVICE, IID_DEVICE), (CLSID_DEVICE8, IID_DEVICE8)] {
            for guid_addr in [DATA, DATA + 16, DATA + 32] {
                assert!(matches!(
                    activate(&mut m, class, iid, 0, DATA + 128),
                    Outcome::Return(0)
                ));
                let ptr = m.cpu.read_u32(DATA + 128).unwrap();
                assert_eq!(
                    invoke(&mut m, "IDirectSound8::Initialize", &[ptr, 0x10]),
                    INVALID
                );
                assert_eq!(
                    invoke(&mut m, "IDirectSound8::Initialize", &[ptr, DATA + 48]),
                    NO_DRIVER
                );
                m.ext.get_mut::<Sound>().enabled = false;
                assert_eq!(
                    invoke(&mut m, "IDirectSound8::Initialize", &[ptr, guid_addr]),
                    NO_DRIVER
                );
                m.ext.get_mut::<Sound>().enabled = true;
                assert_eq!(
                    invoke(&mut m, "IDirectSound8::Initialize", &[ptr, guid_addr]),
                    0
                );
                assert_eq!(
                    invoke(&mut m, "IDirectSound8::Initialize", &[ptr, DATA + 48]),
                    0x8878_0082
                );
                assert_eq!(invoke(&mut m, "IDirectSound8::Release", &[ptr]), 0);
            }
        }

        assert_eq!(invoke_abi(&mut m, "GetDeviceID", &[0, DATA + 64]), INVALID);
        assert_eq!(
            invoke_abi(&mut m, "GetDeviceID", &[DATA, DATA + 64]),
            NO_DRIVER
        );
        assert_eq!(
            invoke_abi(&mut m, "GetDeviceID", &[DATA + 48, DATA + 64]),
            NO_DRIVER
        );
        assert_eq!(
            invoke_abi(&mut m, "GetDeviceID", &[DATA + 32, DATA + 64]),
            0
        );
        let mut resolved = [0u8; 16];
        m.cpu.read(DATA + 64, &mut resolved).unwrap();
        assert_eq!(resolved, enumeration::PLAYBACK_DEVICE);
        assert_eq!(m.sys.objects.object_count(), owners);
    }
}
