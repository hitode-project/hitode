//! Window-session DirectSound secondary PCM buffers feed the shared device
//! ring. Only committed sample bytes reach the mixer; no guest reference is
//! retained by the audio callback.
use super::*;
use adv_device::{RingState, ring::RingConfig};
use adv_dx::dsound::core as ds_core;
use adv_dx::dsound::format::{Format, consistent_wave_header, mixable_sample};
use adv_sync::shared::SharedReadView;
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU64, Ordering},
};

const INVALID: u64 = 0x8007_0057;
const UNSUPPORTED: u64 = 0x8000_4001;
const CONTROL_UNAVAILABLE: u64 = 0x8878_001e;
const NOMEM: u64 = 0x8007_000e;
const INVALID_CALL: u64 = 0x8878_0032;
const PRIORITY_NEEDED: u64 = 0x8878_0046;
const NO_DRIVER: u64 = 0x8878_0078;
const ALLOCATED: u64 = 0x8878_000a;
const NORMAL: u32 = 1;
/// IID_IDirectSoundNotify {B0210783-89CD-11D0-AF08-00A0C925CD16}, in memory order.
const IID_NOTIFY: [u8; 16] = [
    0x83, 0x07, 0x21, 0xb0, 0xcd, 0x89, 0xd0, 0x11, 0xaf, 0x08, 0x00, 0xa0, 0xc9, 0x25, 0xcd, 0x16,
];
const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const DEVICE_CAPS_SIZE: usize = 24 * size_of::<u32>();
const DSCAPS_CONTINUOUSRATE: u32 = 0x10;
const DSSPEAKER_STEREO: u32 = 4;
const SECONDARY_RATE_MIN: u32 = 100;
const SECONDARY_RATE_MAX: u32 = 200_000;

pub(super) struct Device {
    refs: u32,
    level: u32,
    primary: Option<u64>,
}

/// An ordinary primary controls the format description of the mixer. It has
/// no guest-backed PCM ring; direct primary writes are a separate mode.
pub(super) struct Primary {
    refs: u32,
    owner: Option<u64>,
    level: u32,
    flags: u32,
    playing: bool,
    looping: bool,
    volume: i32,
    pan: i32,
    described: Vec<u8>,
}

struct Samples(Box<[AtomicU8]>);
impl SharedReadView for Samples {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn load_u8(&self, i: usize) -> u8 {
        self.0.get(i).map_or(0, |n| n.load(Ordering::Relaxed))
    }
}

struct SampleStorage {
    guest: u64,
    samples: Arc<Samples>,
}

#[derive(Clone, Copy)]
struct VoiceConfig {
    flags: u32,
    format: Format,
    frequency: u32,
    volume: i32,
    pan: i32,
}
impl VoiceConfig {
    fn gains(self) -> [f32; 2] {
        ds_core::stereo_gain(self.volume, self.pan)
    }
}

pub(super) struct Buffer {
    refs: u32,
    len: u32,
    config: VoiceConfig,
    storage: Arc<SampleStorage>,
    voice: Arc<RingState>,
    pub(super) generation: u64,
    base: u32,
    pub(super) last_play_us: AtomicU64,
    playing: bool,
    looping: bool,
    locks: Vec<(u32, u32)>,
    pub(super) notifications: Vec<(u32, u64)>,
}
impl Buffer {
    fn align(&self) -> u32 {
        self.config.format.align()
    }
    fn cursors(&self, now: u64, device_connected: bool) -> (u32, u32) {
        ds_core::buffer_cursors(
            Some(&self.voice),
            self.playing,
            self.looping,
            self.generation,
            self.base,
            self.len,
            self.align(),
            self.config.frequency,
            now,
            device_connected,
            &self.last_play_us,
        )
    }
}

fn put32(m: &mut GuestAddressSpace, p: u64, x: u32) -> Result<(), String> {
    m.write(p, &x.to_le_bytes()).map_err(|e| format!("{e:?}"))
}
fn write_device_caps(m: &mut GuestAddressSpace, out: u64) -> u64 {
    // DSCAPS is the same 24 DWORDs on both ABIs. Leave a larger caller's
    // structure size and trailing extension untouched.
    if out == 0 {
        return INVALID;
    }
    let Ok(size) = read_i32(m, out).map(|size| size as u32) else {
        return INVALID;
    };
    if size < DEVICE_CAPS_SIZE as u32 {
        return INVALID;
    }
    let mut caps = [0; DEVICE_CAPS_SIZE];
    for (field, value) in caps.as_chunks_mut::<4>().0.iter_mut().zip([
        size,
        DSCAPS_CONTINUOUSRATE,
        SECONDARY_RATE_MIN,
        SECONDARY_RATE_MAX,
        1, // one primary object for format/control, not a writable PCM ring
    ]) {
        field.copy_from_slice(&value.to_le_bytes());
    }
    // The software mixer supports continuous secondary rates but has no
    // hardware mixing or 3D resources, and no certified driver.
    if m.write(out, &caps).is_ok() {
        0
    } else {
        INVALID
    }
}
fn write_wave_format(m: &mut GuestAddressSpace, a: &[u64; 8], bytes: &[u8]) -> Result<u64, String> {
    if a[1] == 0 && a[3] == 0 {
        return Ok(INVALID);
    }
    if a[3] != 0 {
        put32(m, a[3], bytes.len() as u32)?;
    }
    if a[1] != 0 {
        if (a[2] as u32) < bytes.len() as u32 {
            return Ok(INVALID);
        }
        m.write(a[1], bytes).map_err(|e| format!("{e:?}"))?;
    }
    Ok(0)
}

impl Fronts {
    pub(super) fn create_sound_device(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        if a[1] == 0 || a[2] != 0 {
            return Ok(INVALID);
        }
        write_u64(m, a[1], 0)?;
        let obj = self.create_object(m, 0xd500, DS_VTBL)?;
        write_u64(m, a[1], obj)?;
        self.sound_devices.insert(
            obj,
            Device {
                refs: 1,
                level: NORMAL,
                primary: None,
            },
        );
        Ok(0)
    }

    pub(super) fn get_device_id(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        if a[0] == 0 || a[1] == 0 {
            return Ok(INVALID);
        }
        let mut guid = [0u8; 16];
        m.read(a[0], &mut guid).map_err(|e| format!("{e:?}"))?;
        if guid == PLAYBACK_DEVICE_GUID || DEFAULT_PLAYBACK_GUIDS.contains(&guid) {
            m.write(a[1], &PLAYBACK_DEVICE_GUID)
                .map_err(|e| format!("{e:?}"))?;
            Ok(0)
        } else {
            Ok(NO_DRIVER)
        }
    }

    pub(super) fn sound_device_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        let Some(device) = self.sound_devices.get_mut(&a[0]) else {
            return Ok(INVALID);
        };
        match call {
            DsQuery => {
                if a[1] == 0 || a[2] == 0 {
                    return Ok(0x8000_4003);
                }
                let mut iid = [0; 16];
                m.read(a[1], &mut iid).map_err(|e| format!("{e:?}"))?;
                let ok = matches!(
                    iid,
                    [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]
                        | [
                            0x83, 0xfa, 0x9a, 0x27, 0x81, 0x49, 0xce, 0x11, 0xa5, 0x21, 0, 0x20,
                            0xaf, 0x0b, 0xe5, 0x60
                        ]
                        | [
                            0x93, 0x7e, 0x0a, 0xc5, 0x95, 0xf3, 0x34, 0x48, 0x9e, 0xf6, 0x7f, 0xa9,
                            0x9d, 0xe5, 0x09, 0x66
                        ]
                );
                write_u64(m, a[2], if ok { a[0] } else { 0 })?;
                if !ok {
                    return Ok(0x8000_4002);
                }
                device.refs = device.refs.saturating_add(1);
                Ok(0)
            }
            DsAddRef => {
                device.refs = device.refs.saturating_add(1);
                Ok(u64::from(device.refs))
            }
            DsRelease => {
                device.refs -= 1;
                let refs = device.refs;
                if refs == 0 {
                    if let Some(primary) = device.primary {
                        let p = self.sound_primaries.get_mut(&primary).unwrap();
                        p.owner = None;
                        if p.refs == 0 {
                            self.sound_primaries.remove(&primary);
                        }
                    }
                    self.sound_devices.remove(&a[0]);
                }
                Ok(u64::from(refs))
            }
            DsGetCaps => Ok(write_device_caps(m, a[1])),
            DsGetSpeakerConfig => {
                // The DirectSound mixer exposes a virtual L/R pair; the host
                // stream may downmix or route those channels to its device.
                if a[1] == 0 || m.write(a[1], &DSSPEAKER_STEREO.to_le_bytes()).is_err() {
                    return Ok(INVALID);
                }
                Ok(0)
            }
            DsSetSpeakerConfig => {
                // Only the existing layout is supported. Do not advertise a
                // host reconfiguration, surround mix, or speaker geometry.
                Ok(if a[1] as u32 == DSSPEAKER_STEREO {
                    0
                } else {
                    UNSUPPORTED
                })
            }
            DsSetCooperativeLevel => {
                let level = a[2] as u32;
                if level == 4 {
                    return Ok(UNSUPPORTED);
                } // write-primary needs an actual primary sample ring
                if !(1..=3).contains(&level) {
                    return Ok(INVALID);
                }
                device.level = level;
                if let Some(primary) = device.primary {
                    self.sound_primaries.get_mut(&primary).unwrap().level = level;
                }
                Ok(0)
            }
            DsCompact => Ok(if device.level == NORMAL {
                PRIORITY_NEEDED
            } else {
                0
            }),
            _ => unreachable!(),
        }
    }

    fn create_primary(
        &mut self,
        m: &mut GuestAddressSpace,
        owner: u64,
        out: u64,
        flags: u32,
        len: u32,
        fmt: u64,
    ) -> Result<u64, String> {
        if len != 0 || fmt != 0 {
            return Ok(INVALID);
        }
        match ds_core::validate_buffer_flags(flags) {
            Ok(()) => {}
            Err(ds_core::FlagError::Invalid) => return Ok(INVALID),
            Err(ds_core::FlagError::Unsupported(_)) => return Ok(UNSUPPORTED),
        }
        let Some(device) = self.sound_devices.get(&owner) else {
            return Ok(INVALID);
        };
        if let Some(obj) = device.primary {
            write_u64(m, out, obj)?;
            let p = self.sound_primaries.get_mut(&obj).unwrap();
            p.refs = p.refs.saturating_add(1);
            return Ok(0);
        }
        let level = device.level;
        let obj = self.create_object(m, 0xd5b0, DSBUF_VTBL)?;
        write_u64(m, out, obj)?;
        self.sound_primaries.insert(
            obj,
            Primary {
                refs: 1,
                owner: Some(owner),
                level,
                flags: flags & !ds_core::LOC_HARDWARE,
                playing: false,
                looping: false,
                volume: 0,
                pan: 0,
                described: Format::default().bytes(),
            },
        );
        self.sound_devices.get_mut(&owner).unwrap().primary = Some(obj);
        Ok(0)
    }

    fn primary_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        let b = self.sound_primaries.get_mut(&a[0]).unwrap();
        match call {
            DsBufQuery => {
                if a[1] == 0 || a[2] == 0 {
                    return Ok(0x8000_4003);
                }
                let mut iid = [0; 16];
                m.read(a[1], &mut iid).map_err(|e| format!("{e:?}"))?;
                let ok = matches!(
                    iid,
                    [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]
                        | [
                            0x85, 0xfa, 0x9a, 0x27, 0x81, 0x49, 0xce, 0x11, 0xa5, 0x21, 0, 0x20,
                            0xaf, 0x0b, 0xe5, 0x60
                        ]
                        | [
                            0x49, 0xa4, 0x25, 0x68, 0x24, 0x75, 0x82, 0x4d, 0x92, 0x0f, 0x50, 0xe3,
                            0x6a, 0xb3, 0xab, 0x1e
                        ]
                );
                write_u64(m, a[2], if ok { a[0] } else { 0 })?;
                if !ok {
                    return Ok(0x8000_4002);
                }
                b.refs = b.refs.saturating_add(1);
                Ok(0)
            }
            DsBufAddRef => {
                b.refs = b.refs.saturating_add(1);
                Ok(u64::from(b.refs))
            }
            DsBufRelease => {
                b.refs = b.refs.saturating_sub(1);
                let refs = b.refs;
                if refs == 0 && b.owner.is_none() {
                    self.sound_primaries.remove(&a[0]);
                }
                Ok(u64::from(refs))
            }
            DsBufCaps => {
                if a[1] == 0 || read_i32(m, a[1])? != 20 {
                    return Ok(INVALID);
                }
                for (i, x) in [20, b.flags | 8, 0, 0, 0].into_iter().enumerate() {
                    put32(m, a[1] + i as u64 * 4, x)?;
                }
                Ok(0)
            }
            DsBufFormat => write_wave_format(m, a, &b.described),
            DsBufSetFormat => {
                if b.level == NORMAL {
                    return Ok(PRIORITY_NEEDED);
                }
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                let mut raw = [0; 18];
                m.read(a[1], &mut raw).map_err(|e| format!("{e:?}"))?;
                let word = |i| u16::from_le_bytes([raw[i], raw[i + 1]]);
                if !consistent_wave_header(&raw) {
                    return Ok(INVALID);
                }
                if !matches!(word(0), 1 | 3) || !mixable_sample(word(0) == 3, word(14)) {
                    return Ok(UNSUPPORTED);
                }
                if word(2) > 2 {
                    return Ok(ALLOCATED);
                }
                raw[16..].fill(0);
                b.described = raw.to_vec();
                Ok(0)
            }
            DsBufPlay => {
                if a[1] != 0 || a[2] != 0 || a[3] & !1 != 0 {
                    return Ok(INVALID);
                }
                b.playing = true;
                b.looping = a[3] & 1 != 0;
                Ok(0)
            }
            DsBufStop => {
                b.playing = false;
                b.looping = false;
                Ok(0)
            }
            DsBufGetVolume => {
                if b.flags & ds_core::CTRL_VOLUME == 0 {
                    return Ok(CONTROL_UNAVAILABLE);
                }
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                put32(m, a[1], b.volume as u32)?;
                Ok(0)
            }
            DsBufVolume => {
                if b.flags & ds_core::CTRL_VOLUME == 0 {
                    return Ok(CONTROL_UNAVAILABLE);
                }
                let signed = a[1] as u32 as i32;
                if !(-10000..=0).contains(&signed) {
                    return Ok(INVALID);
                }
                b.volume = signed;
                Ok(0)
            }
            DsBufGetPan => {
                if b.flags & ds_core::CTRL_PAN == 0 {
                    return Ok(CONTROL_UNAVAILABLE);
                }
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                put32(m, a[1], b.pan as u32)?;
                Ok(0)
            }
            DsBufPan => {
                if b.flags & ds_core::CTRL_PAN == 0 {
                    return Ok(CONTROL_UNAVAILABLE);
                }
                let signed = a[1] as u32 as i32;
                if !(-10000..=10000).contains(&signed) {
                    return Ok(INVALID);
                }
                b.pan = signed;
                Ok(0)
            }
            DsBufGetFrequency | DsBufFrequency => Ok(CONTROL_UNAVAILABLE),
            DsBufStatus => {
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                put32(
                    m,
                    a[1],
                    u32::from(b.playing) | (u32::from(b.playing && b.looping) * 4),
                )?;
                Ok(0)
            }
            DsBufLock | DsBufUnlock | DsBufSeek => Ok(INVALID_CALL),
            _ => Ok(UNSUPPORTED), // direct primary write access is not modeled
        }
    }

    pub(super) fn create_sound_buffer(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        if a[2] == 0 {
            return Ok(INVALID);
        }
        write_u64(m, a[2], 0)?;
        if a[1] == 0 || a[3] != 0 || !self.sound_devices.contains_key(&a[0]) {
            return Ok(INVALID);
        }
        let mut d = [0; 24];
        m.read(a[1], &mut d).map_err(|e| format!("{e:?}"))?;
        let dw = |at: usize| u32::from_le_bytes(d[at..at + 4].try_into().unwrap());
        let flags = dw(4);
        let len = dw(8);
        if !matches!(dw(0), 24 | 40) || dw(12) != 0 {
            return Ok(INVALID);
        }
        let fmt = u64::from_le_bytes(d[16..24].try_into().unwrap());
        if flags & 1 != 0 {
            return self.create_primary(m, a[0], a[2], flags, len, fmt);
        }
        if !(1..=ds_core::DSBSIZE_MAX).contains(&len) {
            return Ok(INVALID);
        }
        match ds_core::validate_buffer_flags(flags) {
            Ok(()) => {}
            Err(ds_core::FlagError::Invalid) => return Ok(INVALID),
            Err(ds_core::FlagError::Unsupported(_)) => return Ok(UNSUPPORTED),
        }
        if fmt == 0 {
            return Ok(INVALID);
        }
        let mut f = [0; 40];
        m.read(fmt, &mut f[..16]).map_err(|e| format!("{e:?}"))?;
        let word = |i: usize| u16::from_le_bytes(f[i..i + 2].try_into().unwrap());
        let (tag, channels, bits) = (word(0), word(2), word(14));
        if !matches!(channels, 1 | 2) {
            return Ok(UNSUPPORTED);
        }
        if tag == 0xfffe {
            m.read(fmt + 16, &mut f[16..18])
                .map_err(|e| format!("{e:?}"))?;
            if u16::from_le_bytes([f[16], f[17]]) < 22 {
                return Ok(INVALID);
            }
            m.read(fmt + 18, &mut f[18..])
                .map_err(|e| format!("{e:?}"))?;
        } else if !matches!(tag, 1 | 3) || !mixable_sample(tag == 3, bits) {
            return Ok(UNSUPPORTED);
        }
        let Ok(format) = Format::from_wave(&f) else {
            return Ok(INVALID);
        };
        let rate = format.rate;
        if u32::from_le_bytes(f[8..12].try_into().unwrap()) != rate * format.align() {
            return Ok(INVALID);
        }
        let len = len.next_multiple_of(format.align());
        let storage = match self.store.alloc(len, &mut guest_memory(m)) {
            Ok(p) => p,
            Err(e) if e == "surface arena exhausted" => return Ok(NOMEM),
            Err(e) => return Err(e),
        };
        let silence = if bits == 8 { 128 } else { 0 };
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(len as usize).is_err() {
            self.store.release(storage, len);
            return Ok(NOMEM);
        }
        bytes.resize_with(len as usize, || AtomicU8::new(silence));
        let samples = Arc::new(SampleStorage {
            guest: storage,
            samples: Arc::new(Samples(bytes.into_boxed_slice())),
        });
        let result = (|| {
            let blank = [silence; 4096];
            let mut off = 0;
            while off < len {
                let n = (len - off).min(blank.len() as u32);
                m.write(storage + u64::from(off), &blank[..n as usize])
                    .map_err(|e| format!("{e:?}"))?;
                off += n;
            }
            self.install_secondary(
                m,
                a[2],
                samples,
                len,
                VoiceConfig {
                    flags,
                    format,
                    frequency: rate,
                    volume: 0,
                    pan: 0,
                },
            )
        })();
        if !matches!(result, Ok(0)) {
            self.store.release(storage, len);
        }
        result
    }

    fn install_secondary(
        &mut self,
        m: &mut GuestAddressSpace,
        out: u64,
        storage: Arc<SampleStorage>,
        len: u32,
        config: VoiceConfig,
    ) -> Result<u64, String> {
        let obj = self.create_object(m, 0xd5b0, DSBUF_VTBL)?;
        self.audio_out.maintain();
        let voice = self.audio_out.add_ring_with_gain(
            obj,
            RingConfig {
                view: storage.samples.clone(),
                bytes: len,
                channels: config.format.channels,
                bits: config.format.bits,
                float: config.format.float,
                frequency: config.frequency,
                output_rate: self.audio_out.output_rate(),
                notifications: Vec::new(),
            },
            config.gains(),
        )?;
        if let Err(e) = write_u64(m, out, obj) {
            self.audio_out.remove_pcm(obj);
            return Err(e);
        }
        self.sound_buffers.insert(
            obj,
            Buffer {
                refs: 1,
                len,
                config,
                storage,
                voice,
                generation: 0,
                base: 0,
                last_play_us: AtomicU64::new(0),
                playing: false,
                looping: false,
                locks: vec![],
                notifications: vec![],
            },
        );
        Ok(0)
    }

    pub(super) fn duplicate_sound_buffer(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        if a[2] == 0 || write_u64(m, a[2], 0).is_err() {
            return Ok(INVALID);
        }
        if !self.sound_devices.contains_key(&a[0]) {
            return Ok(INVALID);
        }
        if self.sound_primaries.contains_key(&a[1]) {
            return Ok(INVALID_CALL);
        }
        let Some(original) = self.sound_buffers.get(&a[1]) else {
            return Ok(INVALID);
        };
        // Independent voice and controls, shared sample allocation. The mixer
        // only holds the committed snapshot, never a guest memory reference.
        self.install_secondary(
            m,
            a[2],
            original.storage.clone(),
            original.len,
            original.config,
        )
    }

    fn mark_shared_samples(&self, id: u64, at: u32, len: u32, committed: bool) {
        if len == 0 {
            return;
        }
        let mark = |voice| {
            if committed {
                self.audio_out.committed(voice, at, len);
            } else {
                self.audio_out.written(voice, at, len);
            }
        };
        let storage = &self.sound_buffers[&id].storage;
        if Arc::strong_count(storage) == 1 {
            mark(id);
        } else {
            for (&voice, buffer) in &self.sound_buffers {
                if Arc::ptr_eq(storage, &buffer.storage) {
                    mark(voice);
                }
            }
        }
    }

    fn unlock_secondary(
        &mut self,
        m: &GuestAddressSpace,
        id: u64,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        for (address, size) in [(a[1], a[2] as u32), (a[3], a[4] as u32)] {
            if address == 0 {
                continue;
            }
            let b = self.sound_buffers.get_mut(&id).unwrap();
            let Some(ix) = b
                .locks
                .iter()
                .position(|(at, _)| address == b.storage.guest + u64::from(*at))
            else {
                return Ok(INVALID);
            };
            let (at, locked) = b.locks[ix];
            let n = size.min(locked);
            let mut chunk = [0u8; 4096];
            let mut done = 0;
            while done < n {
                let count = (n - done).min(chunk.len() as u32) as usize;
                let start = (at + done) as usize;
                m.read(b.storage.guest + start as u64, &mut chunk[..count])
                    .map_err(|e| format!("{e:?}"))?;
                for (dst, byte) in b.storage.samples.0[start..start + count].iter().zip(&chunk) {
                    dst.store(*byte, Ordering::Relaxed);
                }
                done += count as u32;
            }
            b.locks.swap_remove(ix);
            self.mark_shared_samples(id, at, n, true);
        }
        Ok(0)
    }

    fn notify_host_event(&mut self, guest: u64) -> u32 {
        if let Some(&id) = self.notify_events.get(&guest) {
            return id;
        }
        let id = self.next_notify_event;
        self.next_notify_event = self.next_notify_event.wrapping_add(1).max(1);
        self.notify_events.insert(guest, id);
        self.notify_guest.insert(id, guest);
        id
    }

    pub(super) fn notify_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let id = a[0];
        let Some(&(buffer_id, refs)) = self.notify_objects.get(&id) else {
            return Ok(INVALID);
        };
        match call {
            FrontCall::DsNotifyQuery => {
                if a[1] == 0 || a[2] == 0 {
                    return Ok(0x8000_4003);
                }
                let mut iid = [0u8; 16];
                m.read(a[1], &mut iid).map_err(|e| format!("{e:?}"))?;
                if iid != IID_NOTIFY && iid != IID_UNKNOWN {
                    write_u64(m, a[2], 0)?;
                    return Ok(0x8000_4002);
                }
                write_u64(m, a[2], id)?;
                self.notify_objects.get_mut(&id).unwrap().1 = refs.saturating_add(1);
                Ok(0)
            }
            FrontCall::DsNotifyAddRef => {
                let entry = self.notify_objects.get_mut(&id).unwrap();
                entry.1 = refs.saturating_add(1);
                Ok(u64::from(entry.1))
            }
            FrontCall::DsNotifyRelease => {
                if refs <= 1 {
                    self.notify_objects.remove(&id);
                    Ok(0)
                } else {
                    let entry = self.notify_objects.get_mut(&id).unwrap();
                    entry.1 = refs - 1;
                    Ok(u64::from(entry.1))
                }
            }
            FrontCall::DsNotifySetPositions => {
                let count = a[1] as u32;
                if count > 1024 || (count != 0 && a[2] == 0) {
                    return Ok(INVALID);
                }
                let Some(buffer) = self.sound_buffers.get(&buffer_id) else {
                    return Ok(INVALID);
                };
                if buffer.playing {
                    return Ok(INVALID_CALL);
                }
                let len = buffer.len;
                let mut entries: Vec<(u32, u64)> = Vec::with_capacity(count as usize);
                for i in 0..u64::from(count) {
                    let at = a[2] + i * 16;
                    let offset = read_i32(m, at)? as u32;
                    let mut handle = [0u8; 8];
                    m.read(at + 8, &mut handle).map_err(|e| format!("{e:?}"))?;
                    let handle = u64::from_le_bytes(handle);
                    if handle == 0 || (offset != u32::MAX && offset >= len) {
                        return Ok(INVALID);
                    }
                    entries.push((offset, handle));
                }
                // Wine sorts DSBPN_OFFSETSTOP (u32::MAX) first.
                entries.sort_by_key(|entry| (entry.0 != u32::MAX, entry.0));
                let mixer_entries: Vec<(u32, u32)> = entries
                    .iter()
                    .map(|&(offset, guest)| (offset, self.notify_host_event(guest)))
                    .collect();
                self.sound_buffers
                    .get_mut(&buffer_id)
                    .unwrap()
                    .notifications = entries;
                self.audio_out.set_notifications(buffer_id, mixer_entries);
                Ok(0)
            }
            _ => Ok(INVALID),
        }
    }

    pub(super) fn sound_buffer_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        let id = a[0];
        if self.sound_primaries.contains_key(&id) {
            return self.primary_call(call, m, a);
        }
        // IDirectSoundNotify is a separate interface object over the same
        // buffer, as in Wine: QI mints it, SetNotificationPositions feeds it.
        if call == DsBufQuery && a[1] != 0 && a[2] != 0 && self.sound_buffers.contains_key(&id) {
            let mut iid = [0u8; 16];
            m.read(a[1], &mut iid).map_err(|e| format!("{e:?}"))?;
            if iid == IID_NOTIFY {
                let object = self.create_object(m, 0xd5b0, NOTIFY_VTBL)?;
                self.notify_objects.insert(object, (id, 1));
                write_u64(m, a[2], object)?;
                return Ok(0);
            }
        }
        let connected = self.audio_out.device_connected();
        let Some(b) = self.sound_buffers.get_mut(&id) else {
            return Ok(INVALID);
        };
        let now = self
            .audio_out
            .playback_clock()
            .now_us(self.audio_out.device_time_us());
        if b.playing && !b.looping && b.voice.ended(now, b.generation) == Some(true) {
            b.playing = false;
            b.base = 0;
        }
        match call {
            DsBufQuery => {
                if a[1] == 0 || a[2] == 0 {
                    return Ok(0x8000_4003);
                }
                let mut iid = [0; 16];
                m.read(a[1], &mut iid).map_err(|e| format!("{e:?}"))?;
                let ok = matches!(
                    iid,
                    [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]
                        | [
                            0x85, 0xfa, 0x9a, 0x27, 0x81, 0x49, 0xce, 0x11, 0xa5, 0x21, 0, 0x20,
                            0xaf, 0x0b, 0xe5, 0x60
                        ]
                        | [
                            0x49, 0xa4, 0x25, 0x68, 0x24, 0x75, 0x82, 0x4d, 0x92, 0x0f, 0x50, 0xe3,
                            0x6a, 0xb3, 0xab, 0x1e
                        ]
                );
                write_u64(m, a[2], if ok { id } else { 0 })?;
                if !ok {
                    return Ok(0x8000_4002);
                }
                b.refs = b.refs.saturating_add(1);
                Ok(0)
            }
            DsBufAddRef => {
                b.refs = b.refs.saturating_add(1);
                Ok(u64::from(b.refs))
            }
            DsBufRelease => {
                b.refs -= 1;
                let refs = b.refs;
                if refs == 0 {
                    self.audio_out.remove_pcm(id);
                    let b = self.sound_buffers.remove(&id).unwrap();
                    // Retired voices keep the host snapshot alive independently.
                    if Arc::strong_count(&b.storage) == 1 {
                        self.store.release(b.storage.guest, b.len);
                    }
                }
                Ok(u64::from(refs))
            }
            DsBufLock => {
                if a[3] == 0 {
                    return Ok(INVALID);
                }
                write_u64(m, a[3], 0)?;
                if a[4] == 0 {
                    return Ok(INVALID);
                }
                put32(m, a[4], 0)?;
                if a[5] != 0 {
                    write_u64(m, a[5], 0)?;
                }
                if a[6] != 0 {
                    put32(m, a[6], 0)?;
                }
                let flags = a[7] as u32;
                if flags & !3 != 0 {
                    return Ok(INVALID);
                }
                let offset = if flags & 1 != 0 {
                    b.cursors(now, connected).1
                } else {
                    a[1] as u32
                };
                let len = if flags & 2 != 0 { b.len } else { a[2] as u32 };
                if offset >= b.len || len == 0 || len > b.len {
                    return Ok(INVALID);
                }
                let first = len.min(b.len - offset);
                let second = len - first;
                let pieces = [(offset, first), (0, second)];
                if pieces
                    .iter()
                    .any(|&(x, w)| w != 0 && b.locks.iter().any(|&(y, h)| x < y + h && y < x + w))
                {
                    return Ok(INVALID);
                }
                write_u64(m, a[3], b.storage.guest + u64::from(offset))?;
                put32(m, a[4], first)?;
                if a[5] != 0 {
                    write_u64(m, a[5], if second != 0 { b.storage.guest } else { 0 })?;
                }
                if a[6] != 0 {
                    put32(m, a[6], second)?;
                }
                b.locks
                    .extend(pieces.into_iter().filter(|&(_, len)| len != 0));
                self.mark_shared_samples(id, offset, len, false);
                Ok(0)
            }
            DsBufUnlock => self.unlock_secondary(m, id, a),
            DsBufPlay => {
                if a[1] != 0 || a[2] != 0 || a[3] & !1 != 0 {
                    return Ok(INVALID);
                }
                let ended = !b.looping && b.voice.ended(now, b.generation) == Some(true);
                let start = !b.playing || ended;
                if start {
                    b.generation = b.generation.wrapping_add(1);
                    b.last_play_us.store(0, Ordering::Relaxed);
                    if ended {
                        b.base = 0;
                    }
                }
                b.looping = a[3] & 1 != 0;
                b.playing = true;
                self.audio_out
                    .play_ring_at(id, b.looping, b.generation, start.then_some(b.base));
                Ok(0)
            }
            DsBufStop => {
                let align = b.align();
                b.base = b.cursors(now, connected).0.min(b.len.saturating_sub(align));
                b.playing = false;
                b.looping = false;
                b.generation = b.generation.wrapping_add(1);
                b.last_play_us.store(0, Ordering::Relaxed);
                let stop_events: Vec<u64> = b
                    .notifications
                    .iter()
                    .filter_map(|&(offset, handle)| (offset == u32::MAX).then_some(handle))
                    .collect();
                self.audio_out.stop_ring_generation(id, b.generation);
                self.pending_event_signals.extend(stop_events);
                Ok(0)
            }
            DsBufStatus => {
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                put32(
                    m,
                    a[1],
                    u32::from(b.playing) | (u32::from(b.playing && b.looping) * 4),
                )?;
                Ok(0)
            }
            DsBufPosition => {
                if a[1] == 0 && a[2] == 0 {
                    return Ok(INVALID);
                }
                let (p, w) = b.cursors(now, connected);
                if a[1] != 0 {
                    put32(m, a[1], p)?;
                }
                if a[2] != 0 {
                    put32(m, a[2], w)?;
                }
                Ok(0)
            }
            DsBufSeek => {
                let n = a[1] as u32;
                if n >= b.len {
                    return Ok(INVALID);
                }
                b.base = n / b.align() * b.align();
                b.generation = b.generation.wrapping_add(1);
                b.last_play_us.store(0, Ordering::Relaxed);
                self.audio_out.seek_ring(id, b.base, b.generation);
                Ok(0)
            }
            DsBufCaps => {
                if a[1] == 0 || read_i32(m, a[1])? != 20 {
                    return Ok(INVALID);
                }
                let words = [20, b.config.flags | 8, b.len, 0, 0];
                for (i, x) in words.iter().enumerate() {
                    put32(m, a[1] + i as u64 * 4, *x)?;
                }
                Ok(0)
            }
            DsBufFormat => write_wave_format(m, a, &b.config.format.bytes()),
            DsBufSetFormat => Ok(INVALID_CALL),
            DsBufGetFrequency | DsBufGetPan | DsBufGetVolume | DsBufFrequency | DsBufPan
            | DsBufVolume => {
                let cap = match call {
                    DsBufFrequency | DsBufGetFrequency => 0x20,
                    DsBufPan | DsBufGetPan => 0x40,
                    _ => 0x80,
                };
                if call != DsBufGetFrequency && b.config.flags & cap == 0 {
                    return Ok(CONTROL_UNAVAILABLE);
                }
                let raw = a[1] as u32;
                let signed = raw as i32;
                match call {
                    DsBufGetFrequency | DsBufGetPan | DsBufGetVolume => {
                        if a[1] == 0 {
                            return Ok(INVALID);
                        }
                        put32(
                            m,
                            a[1],
                            match call {
                                DsBufGetFrequency => b.config.frequency,
                                DsBufGetPan => b.config.pan as u32,
                                _ => b.config.volume as u32,
                            },
                        )?;
                    }
                    DsBufFrequency => {
                        let hz = if raw == 0 { b.config.format.rate } else { raw };
                        if !(SECONDARY_RATE_MIN..=SECONDARY_RATE_MAX).contains(&hz) {
                            return Ok(INVALID);
                        }
                        self.audio_out.set_frequency(id, hz)?;
                        b.config.frequency = hz;
                    }
                    _ => {
                        if call == DsBufVolume {
                            if !(-10000..=0).contains(&signed) {
                                return Ok(INVALID);
                            }
                            b.config.volume = signed;
                        } else {
                            if !(-10000..=10000).contains(&signed) {
                                return Ok(INVALID);
                            }
                            b.config.pan = signed;
                        }
                        self.audio_out.set_stereo_gain(id, b.config.gains());
                    }
                }
                Ok(0)
            }
            _ => Ok(UNSUPPORTED),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::amd64::Permissions;

    // spec: DEV-AUDIO-9 DEV-AUDIO-17
    #[test]
    fn speaker_config_exposes_only_the_virtual_stereo_mix() {
        let mut m = GuestAddressSpace::new(8192);
        let thunks: HashMap<_, _> = FRONT_CALLS
            .iter()
            .enumerate()
            .map(|(i, call)| (*call, 0x1000 + 8 * i as u64))
            .collect();
        let get = thunks[&FrontCall::DsGetSpeakerConfig];
        let set = thunks[&FrontCall::DsSetSpeakerConfig];
        let mut f = Fronts::new(&mut m, 0x1_0000_0000, 1 << 20, thunks).unwrap();
        let base = 0x2_0000_0000;
        m.map_zeroed(
            base,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        assert_eq!(
            f.dispatch(FrontCall::DsCreate, &mut m, &[0, base, 0, 0, 0, 0, 0, 0])
                .unwrap(),
            0
        );
        let dev = read_u64(&m, base).unwrap();
        let vtbl = read_u64(&m, dev).unwrap();
        assert_eq!(read_u64(&m, vtbl + 8 * 8).unwrap(), get);
        assert_eq!(read_u64(&m, vtbl + 9 * 8).unwrap(), set);
        let mut cfg = |f: &mut Fronts, slot, arg| {
            f.dispatch(DS_VTBL[slot], &mut m, &[dev, arg, 0, 0, 0, 0, 0, 0])
                .unwrap()
        };
        assert_eq!(cfg(&mut f, 9, 0xa5a5_5a5a_0000_0004), 0); // DWORD, ignore upper register half
        for unsupported in [0, 2, 5, 6, 0x140004] {
            // direct-out, mono, surround, 5.1, stereo geometry
            assert_eq!(cfg(&mut f, 9, unsupported), UNSUPPORTED);
        }
        for bad_out in [0, base + PAGE, base + PAGE - 2] {
            assert_eq!(cfg(&mut f, 8, bad_out), INVALID);
        }
        let out = base + PAGE - 4;
        assert_eq!(cfg(&mut f, 8, out), 0); // exactly one DWORD at the page end
        assert_eq!(read_i32(&m, out).unwrap(), 4);
        m.protect(
            base,
            PAGE,
            Permissions {
                read: true,
                write: false,
                execute: false,
            },
        )
        .unwrap();
        assert_eq!(
            f.dispatch(DS_VTBL[8], &mut m, &[dev, out, 0, 0, 0, 0, 0, 0])
                .unwrap(),
            INVALID
        );
        assert_eq!(read_i32(&m, out).unwrap(), 4);
        assert_eq!(
            f.dispatch(DS_VTBL[2], &mut m, &[dev, 0, 0, 0, 0, 0, 0, 0])
                .unwrap(),
            0
        );
        for (slot, arg) in [(8, out), (9, 4)] {
            assert_eq!(
                f.dispatch(DS_VTBL[slot], &mut m, &[dev, arg, 0, 0, 0, 0, 0, 0])
                    .unwrap(),
                INVALID
            );
        }
    }

    // spec: DEV-AUDIO-9 DEV-AUDIO-17
    #[test]
    fn device_caps_match_software_buffer_creation_and_validate_the_full_output() {
        let mut m = GuestAddressSpace::new(8192);
        let thunks: HashMap<_, _> = FRONT_CALLS
            .iter()
            .enumerate()
            .map(|(i, call)| (*call, 0x1000 + 8 * i as u64))
            .collect();
        let caps_thunk = thunks[&FrontCall::DsGetCaps];
        let mut f = Fronts::new(&mut m, 0x1_0000_0000, 1 << 20, thunks).unwrap();
        let base = 0x2_0000_0000;
        m.map_zeroed(
            base,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        f.audio_out = AudioControl::new(false);
        let (out, caps, desc, fmt) = (base + 0x20, base + 0x80, base + 0x100, base + 0x180);
        let args = |values: &[u64]| {
            let mut a = [0; 8];
            a[..values.len()].copy_from_slice(values);
            a
        };
        assert_eq!(
            f.dispatch(FrontCall::DsCreate, &mut m, &args(&[0, out, 0]))
                .unwrap(),
            0
        );
        let dev = read_u64(&m, out).unwrap();
        let vtable = read_u64(&m, dev).unwrap();
        assert_eq!(read_u64(&m, vtable + 4 * 8).unwrap(), caps_thunk);

        let supplied = [0xa5; DEVICE_CAPS_SIZE + 4];
        m.write(caps, &supplied).unwrap();
        put32(&mut m, caps, supplied.len() as u32).unwrap();
        assert_eq!(
            f.dispatch(DS_VTBL[4], &mut m, &args(&[dev, caps])).unwrap(),
            0
        );
        let mut result = [0; DEVICE_CAPS_SIZE + 4];
        m.read(caps, &mut result).unwrap();
        let field = |i: usize| u32::from_le_bytes(result[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(field(0), supplied.len() as u32);
        assert_eq!(field(1), 0x10); // continuous rate, no hardware or driver flags
        assert_eq!((field(2), field(3), field(4)), (100, 200_000, 1));
        assert!(result[20..DEVICE_CAPS_SIZE].iter().all(|&x| x == 0));
        assert_eq!(result[DEVICE_CAPS_SIZE..], supplied[DEVICE_CAPS_SIZE..]);

        // Confirm the declared rate endpoints work through CreateSoundBuffer.
        for (rate, channels, bits, flags, status) in [
            (field(2), 1, 8, 8, 0),
            (field(3), 2, 16, 8, 0),
            (field(2) - 1, 1, 8, 8, INVALID),
            (field(3) + 1, 2, 16, 8, INVALID),
            (44_100, 2, 16, 4, UNSUPPORTED), // DSBCAPS_LOCHARDWARE
        ] {
            let mut wave = Format::default();
            wave.rate = rate;
            wave.channels = channels;
            wave.bits = bits;
            m.write(fmt, &wave.bytes()).unwrap();
            for (i, value) in [40, flags, 256, 0].into_iter().enumerate() {
                put32(&mut m, desc + i as u64 * 4, value).unwrap();
            }
            write_u64(&mut m, desc + 16, fmt).unwrap();
            assert_eq!(
                f.dispatch(DS_VTBL[3], &mut m, &args(&[dev, desc, out]))
                    .unwrap(),
                status
            );
            let buffer = read_u64(&m, out).unwrap();
            if status == 0 {
                assert_ne!(buffer, 0);
                assert_eq!(
                    f.dispatch(DSBUF_VTBL[2], &mut m, &args(&[buffer])).unwrap(),
                    0
                );
            } else {
                assert_eq!(buffer, 0);
            }
        }

        put32(&mut m, caps, (DEVICE_CAPS_SIZE - 1) as u32).unwrap();
        assert_eq!(
            f.dispatch(DS_VTBL[4], &mut m, &args(&[dev, caps])).unwrap(),
            INVALID
        );
        assert_eq!(read_i32(&m, caps).unwrap(), (DEVICE_CAPS_SIZE - 1) as i32);
        assert_eq!(
            read_i32(&m, caps + 4).unwrap(),
            DSCAPS_CONTINUOUSRATE as i32
        );
        let near_unmapped = base + PAGE - 8;
        put32(&mut m, near_unmapped, DEVICE_CAPS_SIZE as u32).unwrap();
        put32(&mut m, near_unmapped + 4, 0x11223344).unwrap();
        for bad_out in [0, base + PAGE, near_unmapped] {
            assert_eq!(
                f.dispatch(DS_VTBL[4], &mut m, &args(&[dev, bad_out]))
                    .unwrap(),
                INVALID
            );
        }
        assert_eq!(read_i32(&m, near_unmapped + 4).unwrap(), 0x11223344);
        put32(&mut m, caps, DEVICE_CAPS_SIZE as u32).unwrap();
        m.protect(
            base,
            PAGE,
            Permissions {
                read: true,
                write: false,
                execute: false,
            },
        )
        .unwrap();
        assert_eq!(
            f.dispatch(DS_VTBL[4], &mut m, &args(&[dev, caps])).unwrap(),
            INVALID
        );
        assert_eq!(f.dispatch(DS_VTBL[2], &mut m, &args(&[dev])).unwrap(), 0);
        assert_eq!(
            f.dispatch(DS_VTBL[4], &mut m, &args(&[dev, caps])).unwrap(),
            INVALID
        );
    }

    // spec: DEV-AUDIO-9 DEV-AUDIO-17
    #[test]
    fn duplicate_secondary_shares_committed_samples_but_keeps_its_own_voice() {
        let mut m = GuestAddressSpace::new(8192);
        let thunks: HashMap<_, _> = FRONT_CALLS
            .iter()
            .enumerate()
            .map(|(i, call)| (*call, 0x1000 + 8 * i as u64))
            .collect();
        let duplicate_thunk = thunks[&FrontCall::DsDuplicateBuffer];
        let mut f = Fronts::new(&mut m, 0x1_0000_0000, 1 << 20, thunks).unwrap();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        f.audio_out = AudioControl::new(false);
        let (desc, fmt, out, data, count, value) = (0x2100, 0x2140, 0x2180, 0x21a0, 0x21a8, 0x21b0);
        let args = |values: &[u64]| {
            let mut a = [0; 8];
            a[..values.len()].copy_from_slice(values);
            a
        };
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, method, a: &[u64]| {
            f.dispatch(method, m, &args(a)).unwrap()
        };
        assert_eq!(call(&mut f, &mut m, FrontCall::DsCreate, &[0, out, 0]), 0);
        let dev = read_u64(&m, out).unwrap();
        assert_eq!(
            read_u64(&m, read_u64(&m, dev).unwrap() + 5 * 8).unwrap(),
            duplicate_thunk
        );
        let len = 256 * 4u32;
        for (i, v) in [40u32, 0xe0, len, 0].into_iter().enumerate() {
            put32(&mut m, desc + 4 * i as u64, v).unwrap();
        }
        write_u64(&mut m, desc + 16, fmt).unwrap();
        m.write(fmt, &Format::default().bytes()).unwrap();
        let create = |f: &mut Fronts, m: &mut GuestAddressSpace| {
            assert_eq!(call(f, m, DS_VTBL[3], &[dev, desc, out, 0]), 0);
            read_u64(m, out).unwrap()
        };
        let write_pcm = |f: &mut Fronts, m: &mut GuestAddressSpace, voice, sample: i16| {
            assert_eq!(
                call(f, m, DSBUF_VTBL[11], &[voice, 0, 0, data, count, 0, 0, 2]),
                0
            );
            let storage = read_u64(m, data).unwrap();
            m.write(storage, &sample.to_le_bytes().repeat(len as usize / 2))
                .unwrap();
            assert_eq!(
                call(
                    f,
                    m,
                    DSBUF_VTBL[19],
                    &[voice, storage, u64::from(len), 0, 0]
                ),
                0
            );
            storage
        };
        let orig = create(&mut f, &mut m);
        let storage = write_pcm(&mut f, &mut m, orig, 8192);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[13], &[orig, 128]), 0);
        assert_eq!(call(&mut f, &mut m, DS_VTBL[5], &[dev, orig, out]), 0);
        let dup = read_u64(&m, out).unwrap();
        assert_ne!(dup, orig);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[4], &[dup, value, 0]), 0);
        assert_eq!(read_i32(&m, value).unwrap(), 0);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[9], &[dup, value]), 0);
        assert_eq!(read_i32(&m, value).unwrap(), 0);

        let mut reader = f.audio_out.stream().device_reader(44_100, 2).unwrap();
        let mut output = [0f32; 512];
        let mut hear = |expected: f32| {
            reader.read(&mut output, 0);
            assert!(
                output
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|v| v.iter().all(|&x| (x - expected).abs() < 0.001)),
                "expected to hear {expected} in both channels"
            );
        };
        for voice in [orig, dup] {
            assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[12], &[voice, 0, 0, 1]), 0);
        }
        hear(0.5); // two independent voices from the same committed PCM
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[18], &[orig]), 0);
        hear(0.25); // stopping the original cannot stop its duplicate
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[18], &[dup]), 0);
        assert_eq!(write_pcm(&mut f, &mut m, dup, 4096), storage);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[12], &[orig, 0, 0, 1]), 0);
        hear(0.125); // the original hears the duplicate's newly committed data

        assert_eq!(
            call(
                &mut f,
                &mut m,
                DSBUF_VTBL[15],
                &[dup, (-600i32) as u32 as u64]
            ),
            0
        );
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[6], &[orig, value]), 0);
        assert_eq!(read_i32(&m, value).unwrap(), 0);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[2], &[orig]), 0);
        let unrelated = create(&mut f, &mut m);
        assert_ne!(write_pcm(&mut f, &mut m, unrelated, 8192), storage);
        assert_eq!(write_pcm(&mut f, &mut m, dup, 4096), storage);
        assert_eq!(call(&mut f, &mut m, DS_VTBL[5], &[dev, dup, out]), 0);
        let third = read_u64(&m, out).unwrap();
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[6], &[third, value]), 0);
        assert_eq!(read_i32(&m, value).unwrap(), -600);
        for voice in [dup, third, unrelated] {
            assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[2], &[voice]), 0);
        }
        let reused = create(&mut f, &mut m);
        assert_eq!(write_pcm(&mut f, &mut m, reused, 8192), storage);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[2], &[reused]), 0);

        for (from, target) in [(0, out), (0x3456, out), (orig, out), (0, 0), (0, 0x3000)] {
            write_u64(&mut m, out, 0xdeaf).unwrap();
            assert_eq!(
                call(&mut f, &mut m, DS_VTBL[5], &[dev, from, target]),
                INVALID
            );
            if target == out {
                assert_eq!(read_u64(&m, out).unwrap(), 0);
            }
        }
        put32(&mut m, desc + 4, 1).unwrap();
        put32(&mut m, desc + 8, 0).unwrap();
        write_u64(&mut m, desc + 16, 0).unwrap();
        let primary = create(&mut f, &mut m);
        assert_eq!(
            call(&mut f, &mut m, DS_VTBL[5], &[dev, primary, out]),
            INVALID_CALL
        );
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        assert!(f.sound_buffers.is_empty());
    }

    // spec: DEV-AUDIO-18
    #[test]
    fn position_notifications_signal_registered_guest_events() {
        let mut m = GuestAddressSpace::new(8192);
        let thunks: HashMap<_, _> = FRONT_CALLS
            .iter()
            .enumerate()
            .map(|(i, call)| (*call, 0x1000 + 8 * i as u64))
            .collect();
        let notify_thunk = thunks[&FrontCall::DsNotifySetPositions];
        let mut f = Fronts::new(&mut m, 0x1_0000_0000, 1 << 20, thunks).unwrap();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        f.audio_out = AudioControl::new(false);
        let (desc, fmt, out, notify_out, iid, entries_at, bad_at) =
            (0x2100, 0x2140, 0x2180, 0x21b8, 0x21c0, 0x2200, 0x2280);
        let args = |values: &[u64]| {
            let mut a = [0; 8];
            a[..values.len()].copy_from_slice(values);
            a
        };
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, method, a: &[u64]| {
            f.dispatch(method, m, &args(a)).unwrap()
        };
        assert_eq!(call(&mut f, &mut m, FrontCall::DsCreate, &[0, out, 0]), 0);
        let dev = read_u64(&m, out).unwrap();
        let len = 1024 * 4u32;
        for (i, v) in [40u32, 0xe0, len, 0].into_iter().enumerate() {
            put32(&mut m, desc + 4 * i as u64, v).unwrap();
        }
        write_u64(&mut m, desc + 16, fmt).unwrap();
        m.write(fmt, &Format::default().bytes()).unwrap();
        assert_eq!(call(&mut f, &mut m, DS_VTBL[3], &[dev, desc, out, 0]), 0);
        let buffer = read_u64(&m, out).unwrap();

        m.write(iid, &IID_NOTIFY).unwrap();
        assert_eq!(
            call(&mut f, &mut m, DSBUF_VTBL[0], &[buffer, iid, notify_out]),
            0
        );
        let notify = read_u64(&m, notify_out).unwrap();
        assert_ne!(notify, buffer);
        assert_eq!(
            read_u64(&m, read_u64(&m, notify).unwrap() + 3 * 8).unwrap(),
            notify_thunk
        );

        let write_entry = |m: &mut GuestAddressSpace, at: u64, offset: u32, handle: u64| {
            put32(m, at, offset).unwrap();
            put32(m, at + 4, 0).unwrap();
            write_u64(m, at + 8, handle).unwrap();
        };
        write_entry(&mut m, entries_at, 1000, 0x7101);
        write_entry(&mut m, entries_at + 16, u32::MAX, 0x7102);
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::DsNotifySetPositions,
                &[notify, 2, entries_at]
            ),
            0
        );
        write_entry(&mut m, bad_at, len, 0x7103);
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::DsNotifySetPositions,
                &[notify, 1, bad_at]
            ),
            INVALID
        );
        assert_eq!(
            f.sound_buffers[&buffer].notifications,
            vec![(u32::MAX, 0x7102), (1000, 0x7101)]
        );

        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[12], &[buffer, 0, 0, 1]), 0);
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::DsNotifySetPositions,
                &[notify, 2, entries_at]
            ),
            INVALID_CALL
        );
        let mut reader = f.audio_out.stream().device_reader(44_100, 2).unwrap();
        let mut output = [0f32; 4096];
        reader.read(&mut output, 0);
        f.sync_audio(&mut m, std::time::Duration::from_millis(50));
        let signals = f.take_pending_event_signals();
        assert!(
            signals.contains(&0x7101),
            "expected the offset notification to signal, got {signals:?}"
        );
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[18], &[buffer]), 0);
        assert_eq!(
            call(&mut f, &mut m, FrontCall::DsNotifyRelease, &[notify]),
            0
        );
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[2], &[buffer]), 0);
    }

    // spec: DEV-AUDIO-9
    #[test]
    fn get_device_id_maps_default_aliases_to_the_playback_device() {
        let mut m = GuestAddressSpace::new(8192);
        let thunks: HashMap<_, _> = FRONT_CALLS
            .iter()
            .enumerate()
            .map(|(i, call)| (*call, 0x1000 + 8 * i as u64))
            .collect();
        let mut f = Fronts::new(&mut m, 0x1_0000_0000, 1 << 20, thunks).unwrap();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let (src, dst) = (0x2100, 0x2110);
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, a: &[u64]| {
            let mut args = [0; 8];
            args[..a.len()].copy_from_slice(a);
            f.dispatch(FrontCall::DsGetDeviceId, m, &args).unwrap()
        };
        for alias in [
            PLAYBACK_DEVICE_GUID,
            DEFAULT_PLAYBACK_GUIDS[0],
            DEFAULT_PLAYBACK_GUIDS[1],
        ] {
            m.write(src, &alias).unwrap();
            assert_eq!(call(&mut f, &mut m, &[src, dst]), 0);
            let mut guid = [0u8; 16];
            m.read(dst, &mut guid).unwrap();
            assert_eq!(guid, PLAYBACK_DEVICE_GUID);
        }
        m.write(src, &[9u8; 16]).unwrap();
        assert_eq!(call(&mut f, &mut m, &[src, dst]), NO_DRIVER);
        assert_eq!(call(&mut f, &mut m, &[0, dst]), INVALID);
        assert_eq!(call(&mut f, &mut m, &[src, 0]), INVALID);
    }

    // spec: DEV-AUDIO-10 DEV-AUDIO-9
    #[test]
    fn primary_format_requires_cooperative_priority_and_survives_zero_references() {
        let mut m = GuestAddressSpace::new(8192);
        let thunks = FRONT_CALLS
            .iter()
            .enumerate()
            .map(|(i, call)| (*call, 0x1000 + 8 * i as u64))
            .collect();
        let mut f = Fronts::new(&mut m, 0x1_0000_0000, 1 << 20, thunks).unwrap();
        m.map_zeroed(
            0x2000,
            PAGE,
            adv_cpu::amd64::Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        f.audio_out = AudioControl::new(false);
        let (desc, fmt, out, got, size) = (0x2100, 0x2140, 0x2180, 0x21a0, 0x21d0);
        let args = |values: &[u64]| {
            let mut a = [0; 8];
            a[..values.len()].copy_from_slice(values);
            a
        };
        assert_eq!(
            f.dispatch(FrontCall::DsCreate, &mut m, &args(&[0, out, 0]))
                .unwrap(),
            0
        );
        let dev = read_u64(&m, out).unwrap();
        for (i, v) in [40u32, 5, 0, 0].into_iter().enumerate() {
            put32(&mut m, desc + 4 * i as u64, v).unwrap();
        }
        write_u64(&mut m, desc + 16, 0).unwrap();
        let create = args(&[dev, desc, out, 0]);
        assert_eq!(f.dispatch(DS_VTBL[3], &mut m, &create).unwrap(), 0);
        let primary = read_u64(&m, out).unwrap();
        assert_ne!(primary, 0);
        assert_eq!(f.dispatch(DS_VTBL[3], &mut m, &create).unwrap(), 0);
        assert_eq!(read_u64(&m, out).unwrap(), primary);
        assert!(f.sound_buffers.is_empty()); // no fictitious guest PCM ring for the primary
        assert_eq!(
            f.dispatch(DSBUF_VTBL[2], &mut m, &args(&[primary]))
                .unwrap(),
            1
        );
        let mut wave = Format::default().bytes();
        wave[8..12].copy_from_slice(&(44100u32 * 4 + 1).to_le_bytes());
        m.write(fmt, &wave).unwrap();
        let set = args(&[primary, fmt]);
        assert_eq!(
            f.dispatch(DSBUF_VTBL[14], &mut m, &set).unwrap(),
            PRIORITY_NEEDED
        );
        assert_eq!(
            f.dispatch(DS_VTBL[7], &mut m, &args(&[dev])).unwrap(),
            PRIORITY_NEEDED
        );
        assert_eq!(
            f.dispatch(DS_VTBL[6], &mut m, &args(&[dev, 0, 2])).unwrap(),
            0
        );
        assert_eq!(f.dispatch(DS_VTBL[7], &mut m, &args(&[dev])).unwrap(), 0);
        assert_eq!(f.dispatch(DSBUF_VTBL[14], &mut m, &set).unwrap(), 0);
        let get = args(&[primary, got, 18, size]);
        assert_eq!(f.dispatch(DSBUF_VTBL[5], &mut m, &get).unwrap(), 0);
        let mut observed = [0; 18];
        m.read(got, &mut observed).unwrap();
        assert_eq!(observed.as_slice(), wave.as_slice());
        assert_eq!(read_i32(&m, size).unwrap(), 18);
        m.write(fmt + 12, &3u16.to_le_bytes()).unwrap();
        assert_eq!(f.dispatch(DSBUF_VTBL[14], &mut m, &set).unwrap(), INVALID);
        assert_eq!(
            f.dispatch(DS_VTBL[6], &mut m, &args(&[dev, 0, 4])).unwrap(),
            UNSUPPORTED
        );
        assert_eq!(f.dispatch(DSBUF_VTBL[5], &mut m, &get).unwrap(), 0);
        m.read(got, &mut observed).unwrap();
        assert_eq!(observed.as_slice(), wave.as_slice());
        assert_eq!(
            f.dispatch(DSBUF_VTBL[2], &mut m, &args(&[primary]))
                .unwrap(),
            0
        );
        assert_eq!(f.dispatch(DS_VTBL[3], &mut m, &create).unwrap(), 0);
        assert_eq!(read_u64(&m, out).unwrap(), primary);
        assert_eq!(f.dispatch(DS_VTBL[2], &mut m, &args(&[dev])).unwrap(), 0);
        assert_eq!(f.dispatch(DSBUF_VTBL[5], &mut m, &get).unwrap(), 0);
        assert_eq!(
            f.dispatch(DSBUF_VTBL[2], &mut m, &args(&[primary]))
                .unwrap(),
            0
        );
        assert!(!f.sound_primaries.contains_key(&primary));
    }

    // spec: DEV-AUDIO-17
    #[test]
    fn wide_formats_round_trip_and_mix_their_numeric_samples() {
        for (tag, bits, frame) in [
            (1u16, 24u16, vec![0, 0, 0x40, 0, 0, 0xe0]),
            (
                1,
                32,
                [0x4000_0000i32, -0x2000_0000]
                    .map(i32::to_le_bytes)
                    .concat(),
            ),
            (3, 32, [0.5f32, -0.25].map(f32::to_le_bytes).concat()),
        ] {
            for extended in [false, true] {
                let mut m = GuestAddressSpace::new(8192);
                let thunks = FRONT_CALLS
                    .iter()
                    .enumerate()
                    .map(|(i, call)| (*call, 0x1000 + 8 * i as u64))
                    .collect();
                let mut f = Fronts::new(&mut m, 0x1_0000_0000, 1 << 20, thunks).unwrap();
                m.map_zeroed(
                    0x2000,
                    PAGE,
                    Permissions {
                        read: true,
                        write: true,
                        execute: false,
                    },
                )
                .unwrap();
                f.audio_out = AudioControl::new(false);
                let (desc, fmt, out, data, count) = (0x2100, 0x2140, 0x2180, 0x21a0, 0x21c0);
                let block = bits / 4; // stereo
                let len = u32::from(block) * 256;
                for (i, v) in [40u32, 0, len, 0].iter().enumerate() {
                    put32(&mut m, desc + 4 * i as u64, *v).unwrap();
                }
                write_u64(&mut m, desc + 16, fmt).unwrap();
                let mut wave = [0u8; 18];
                wave[0..2].copy_from_slice(&tag.to_le_bytes());
                wave[2..4].copy_from_slice(&2u16.to_le_bytes());
                wave[4..8].copy_from_slice(&44_100u32.to_le_bytes());
                wave[8..12].copy_from_slice(&(44_100u32 * u32::from(block)).to_le_bytes());
                wave[12..14].copy_from_slice(&block.to_le_bytes());
                wave[14..16].copy_from_slice(&bits.to_le_bytes());
                let mut wave = wave.to_vec();
                if extended {
                    wave[..2].copy_from_slice(&0xfffeu16.to_le_bytes());
                    wave[16..18].copy_from_slice(&22u16.to_le_bytes());
                    wave.extend_from_slice(&bits.to_le_bytes());
                    wave.extend_from_slice(&3u32.to_le_bytes()); // front left and right
                    wave.extend_from_slice(&u32::from(tag).to_le_bytes());
                    wave.extend_from_slice(&[0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
                }
                m.write(fmt, &wave).unwrap();
                assert_eq!(
                    f.dispatch(FrontCall::DsCreate, &mut m, &[0, out, 0, 0, 0, 0, 0, 0])
                        .unwrap(),
                    0
                );
                let sound = read_u64(&m, out).unwrap();
                if extended {
                    m.write(fmt + 16, &21u16.to_le_bytes()).unwrap();
                    assert_eq!(
                        f.dispatch(DS_VTBL[3], &mut m, &[sound, desc, out, 0, 0, 0, 0, 0])
                            .unwrap(),
                        INVALID
                    );
                    assert_eq!(read_u64(&m, out).unwrap(), 0);
                    m.write(fmt, &wave).unwrap();
                }
                assert_eq!(
                    f.dispatch(DS_VTBL[3], &mut m, &[sound, desc, out, 0, 0, 0, 0, 0])
                        .unwrap(),
                    0
                );
                let id = read_u64(&m, out).unwrap();
                assert_eq!(
                    f.dispatch(
                        DSBUF_VTBL[5],
                        &mut m,
                        &[id, 0x2200, wave.len() as u64, count, 0, 0, 0, 0]
                    )
                    .unwrap(),
                    0
                );
                assert_eq!(read_i32(&m, count).unwrap(), wave.len() as i32);
                let mut returned = vec![0u8; wave.len()];
                m.read(0x2200, &mut returned).unwrap();
                assert_eq!(returned, wave);
                assert_eq!(
                    f.dispatch(DSBUF_VTBL[11], &mut m, &[id, 0, 0, data, count, 0, 0, 2])
                        .unwrap(),
                    0
                );
                let ptr = read_u64(&m, data).unwrap();
                m.write(ptr, &frame.repeat(256)).unwrap();
                assert_eq!(
                    f.dispatch(
                        DSBUF_VTBL[19],
                        &mut m,
                        &[id, ptr, len.into(), 0, 0, 0, 0, 0]
                    )
                    .unwrap(),
                    0
                );
                assert_eq!(
                    f.dispatch(DSBUF_VTBL[12], &mut m, &[id, 0, 0, 1, 0, 0, 0, 0])
                        .unwrap(),
                    0
                );
                let mut reader = f.audio_out.stream().device_reader(44_100, 2).unwrap();
                let mut samples = [0f32; 512];
                reader.read(&mut samples, 0);
                assert!(
                    samples
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .any(|v| (v[0] - 0.5).abs() < 0.001 && (v[1] + 0.25).abs() < 0.001),
                    "format {tag}/{bits} must reach the shared ring as the requested encoding"
                );
            }
        }
    }

    #[test]
    fn shared_core_quantizes_cursors_signals_stop_and_validates_primary_and_secondary_flags() {
        let mut m = GuestAddressSpace::new(8192);
        let thunks: HashMap<_, _> = FRONT_CALLS
            .iter()
            .enumerate()
            .map(|(i, call)| (*call, 0x1000 + 8 * i as u64))
            .collect();
        let mut f = Fronts::new(&mut m, 0x1_0000_0000, 1 << 20, thunks).unwrap();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        f.audio_out = AudioControl::new(false);
        let (desc, fmt, out, p_out, w_out, notify_out, iid, entries_at) = (
            0x2100, 0x2140, 0x2180, 0x2190, 0x2194, 0x21a0, 0x21b0, 0x2200,
        );
        let args = |values: &[u64]| {
            let mut a = [0; 8];
            a[..values.len()].copy_from_slice(values);
            a
        };
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, method, a: &[u64]| {
            f.dispatch(method, m, &args(a)).unwrap()
        };
        assert_eq!(call(&mut f, &mut m, FrontCall::DsCreate, &[0, out, 0]), 0);
        let dev = read_u64(&m, out).unwrap();

        // Primary buffer supports Play/Stop/GetStatus and Volume/Pan when requested.
        for (i, v) in [
            40u32,
            ds_core::PRIMARY_BUFFER | ds_core::CTRL_VOLUME | ds_core::CTRL_PAN,
            0,
            0,
        ]
        .into_iter()
        .enumerate()
        {
            put32(&mut m, desc + 4 * i as u64, v).unwrap();
        }
        write_u64(&mut m, desc + 16, 0).unwrap();
        assert_eq!(call(&mut f, &mut m, DS_VTBL[3], &[dev, desc, out, 0]), 0);
        let primary = read_u64(&m, out).unwrap();
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[12], &[primary, 0, 0, 1]), 0);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[9], &[primary, p_out]), 0);
        assert_eq!(read_i32(&m, p_out).unwrap(), 5); // PLAYING | LOOPING
        assert_eq!(
            call(
                &mut f,
                &mut m,
                DSBUF_VTBL[15],
                &[primary, (-500i32) as u32 as u64]
            ),
            0
        );
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[6], &[primary, p_out]), 0);
        assert_eq!(read_i32(&m, p_out).unwrap(), -500);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[16], &[primary, 2500]), 0);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[7], &[primary, p_out]), 0);
        assert_eq!(read_i32(&m, p_out).unwrap(), 2500);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[18], &[primary]), 0);
        assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[9], &[primary, p_out]), 0);
        assert_eq!(read_i32(&m, p_out).unwrap(), 0);

        // Secondary buffer flag validation: rejects LOC_DEFER | LOC_SOFTWARE, accepts CTRL_3D | TRUE_PLAY_POSITION.
        let mut wave = Format::default();
        wave.rate = 1000;
        wave.channels = 1;
        wave.bits = 8;
        m.write(fmt, &wave.bytes()).unwrap();
        write_u64(&mut m, desc + 16, fmt).unwrap();
        for (flags, expected) in [
            (ds_core::LOC_DEFER | ds_core::LOC_SOFTWARE, INVALID),
            (ds_core::MUTE_3D_AT_MAX_DISTANCE, INVALID),
            (
                ds_core::CTRL_3D | ds_core::MUTE_3D_AT_MAX_DISTANCE | ds_core::TRUE_PLAY_POSITION,
                0,
            ),
        ] {
            for (i, v) in [40u32, flags, 400, 0].into_iter().enumerate() {
                put32(&mut m, desc + 4 * i as u64, v).unwrap();
            }
            assert_eq!(
                call(&mut f, &mut m, DS_VTBL[3], &[dev, desc, out, 0]),
                expected
            );
            if expected == 0 {
                let buf = read_u64(&m, out).unwrap();
                // Offline Play exposes 30ms staged write lead (30 bytes at 1000 Hz 8-bit mono).
                assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[12], &[buf, 0, 0, 1]), 0);
                assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[4], &[buf, p_out, w_out]), 0);
                assert_eq!(read_i32(&m, p_out).unwrap(), 0);
                assert_eq!(read_i32(&m, w_out).unwrap(), 30);

                // Stop advances generation and immediately signals DSBPN_OFFSETSTOP.
                assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[18], &[buf]), 0);
                m.write(iid, &IID_NOTIFY).unwrap();
                assert_eq!(
                    call(&mut f, &mut m, DSBUF_VTBL[0], &[buf, iid, notify_out]),
                    0
                );
                let notify = read_u64(&m, notify_out).unwrap();
                put32(&mut m, entries_at, u32::MAX).unwrap();
                put32(&mut m, entries_at + 4, 0).unwrap();
                write_u64(&mut m, entries_at + 8, 0x9999).unwrap();
                assert_eq!(
                    call(
                        &mut f,
                        &mut m,
                        FrontCall::DsNotifySetPositions,
                        &[notify, 1, entries_at]
                    ),
                    0
                );
                assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[12], &[buf, 0, 0, 1]), 0);
                let gen_before = f.sound_buffers[&buf].generation;
                assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[18], &[buf]), 0);
                assert_eq!(f.sound_buffers[&buf].generation, gen_before + 1);
                assert!(f.take_pending_event_signals().contains(&0x9999));
                assert_eq!(
                    call(&mut f, &mut m, FrontCall::DsNotifyRelease, &[notify]),
                    0
                );
                assert_eq!(call(&mut f, &mut m, DSBUF_VTBL[2], &[buf]), 0);
            }
        }
    }
}
