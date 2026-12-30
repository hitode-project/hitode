//! Win64 `winmm` waveOut exports over the session `AudioControl` queue.
//!
//! Reuses `adv_device::queue` the same way Win32 `wine/winmm/wave.rs` does,
//! with Wine64 pointer-sized `WAVEHDR` fields and guest memory reads through
//! `GuestAddressSpace`.
use super::*;
use adv_device::queue::{QueueBuffer, QueueHandle};
use std::collections::{BTreeMap, VecDeque};

const MMSYSERR_NOERROR: u64 = 0;
const MMSYSERR_ERROR: u64 = 1;
const MMSYSERR_INVALPARAM: u64 = 11;
const WAVERR_STILLPLAYING: u64 = 33;
const WAVERR_UNPREPARED: u64 = 34;
const WHDR_DONE: u32 = 1;
const WHDR_PREPARED: u32 = 2;
const WHDR_BEGINLOOP: u32 = 4;
const WHDR_ENDLOOP: u32 = 8;
const WHDR_INQUEUE: u32 = 16;
/// Win64 WAVEHDR: lpData, dwBufferLength, dwBytesRecorded, dwUser, dwFlags,
/// dwLoops, lpNext, reserved — 48 bytes with pointer-sized fields.
const WAVEHDR_SIZE: u64 = 48;
/// Reject absurd guest buffer lengths before allocating host scratch.
const MAX_WAVE_BYTES: u32 = 16 << 20;

#[derive(Clone, Copy)]
pub(super) struct Format {
    pub(super) channels: u16,
    pub(super) rate: u32,
    pub(super) bits: u16,
    pub(super) tag: u16,
    pub(super) align: u16,
    pub(super) bytes_sec: u32,
}

impl Format {
    pub(super) fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 16 {
            return None;
        }
        let word = |at| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        let dword = |at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let mut tag = word(0);
        if tag == 0xfffe {
            if bytes.len() < 40
                || word(16) < 22
                || bytes[26..40] != [0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]
            {
                return None;
            }
            tag = word(24);
        }
        let f = Self {
            channels: word(2),
            rate: dword(4),
            bytes_sec: dword(8),
            align: word(12),
            bits: word(14),
            tag,
        };
        if !(1..=8).contains(&f.channels)
            || f.rate == 0
            || u32::from(f.align) != u32::from(f.channels) * u32::from(f.bits) / 8
            || u64::from(f.bytes_sec) != u64::from(f.rate) * u64::from(f.align)
        {
            return None;
        }
        ((tag == 1 && matches!(f.bits, 8 | 16 | 24 | 32)) || (tag == 3 && f.bits == 32))
            .then_some(f)
    }

    pub(super) fn samples_into(self, bytes: &[u8], out: &mut Vec<f32>) {
        let width = usize::from(self.bits / 8);
        out.clear();
        out.reserve(bytes.len() / width);
        for b in bytes.chunks_exact(width) {
            let sample = match (self.tag, self.bits) {
                (3, 32) => f32::from_le_bytes(b.try_into().unwrap()),
                (_, 8) => (f32::from(b[0]) - 128.0) / 128.0,
                (_, 16) => f32::from(i16::from_le_bytes(b.try_into().unwrap())) / 32768.0,
                (_, 24) => {
                    ((i32::from(b[0]) << 8 | i32::from(b[1]) << 16 | i32::from(b[2]) << 24) as f32)
                        / 2147483648.0
                }
                _ => i32::from_le_bytes(b.try_into().unwrap()) as f32 / 2147483648.0,
            };
            out.push(sample);
        }
    }
}

struct Wave {
    format: Format,
    queue: QueueHandle,
    headers: VecDeque<u64>,
    waiting: VecDeque<QueueBuffer>,
    /// Completions the mixer settled, as (end frame position, header).
    done: VecDeque<(u64, u64)>,
    volume: u32,
    paused: Option<u64>,
    scratch: Vec<u8>,
}

impl Wave {
    fn feed(&mut self) {
        while let Some(buffer) = self.waiting.pop_front() {
            if let Err(buffer) = self.queue.push(buffer) {
                self.waiting.push_front(buffer);
                break;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Waves {
    next: u32,
    devices: BTreeMap<u64, Wave>,
}

impl Waves {
    pub(super) fn active(&self) -> bool {
        !self.devices.is_empty()
    }
}

fn read_u32(m: &GuestAddressSpace, at: u64) -> Result<u32, String> {
    let mut b = [0u8; 4];
    m.read(at, &mut b).map_err(|e| format!("{e:?}"))?;
    Ok(u32::from_le_bytes(b))
}

fn write_u32(m: &mut GuestAddressSpace, at: u64, value: u32) -> Result<(), String> {
    m.write(at, &value.to_le_bytes())
        .map_err(|e| format!("{e:?}"))
}

fn source_id(handle: u64) -> u64 {
    (1u64 << 32) | (handle & 0xffff_ffff)
}

impl Fronts {
    pub(super) fn wave_out_call(
        &mut self,
        name: &str,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        match name {
            "waveOutGetNumDevs" => Ok(1),
            "waveOutOpen" => self.wave_out_open(m, a),
            "waveOutClose" => self.wave_out_close(a),
            "waveOutPrepareHeader" => self.wave_out_prepare(m, a, true),
            "waveOutUnprepareHeader" => self.wave_out_prepare(m, a, false),
            "waveOutWrite" => self.wave_out_write(m, a),
            "waveOutPause" => self.wave_out_pause(a, true),
            "waveOutRestart" => self.wave_out_pause(a, false),
            "waveOutReset" => self.wave_out_reset(m, a),
            "waveOutGetPosition" => self.wave_out_position(m, a),
            "waveOutGetVolume" => self.wave_out_volume(m, a, false),
            "waveOutSetVolume" => self.wave_out_volume(m, a, true),
            "waveOutGetDevCapsA" | "waveOutGetDevCapsW" => self.wave_out_caps(m, a, name),
            "waveOutGetID" => {
                if a[1] == 0 {
                    return Ok(MMSYSERR_INVALPARAM);
                }
                write_u32(m, a[1], 0)?;
                Ok(MMSYSERR_NOERROR)
            }
            "waveOutBreakLoop" => {
                if let Some(wave) = self.waves.devices.get(&a[0]) {
                    self.audio_out.break_loop(source_id(a[0]), &wave.queue);
                }
                Ok(MMSYSERR_NOERROR)
            }
            _ if name.contains("Pitch") || name.contains("PlaybackRate") => Ok(8),
            _ => Ok(MMSYSERR_ERROR),
        }
    }

    fn wave_out_open(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> Result<u64, String> {
        // waveOutOpen(phwo, uDeviceID, pwfx, dwCallback, dwInstance, fdwOpen)
        if a[0] == 0 || a[2] == 0 {
            return Ok(MMSYSERR_INVALPARAM);
        }
        let mut fmt_bytes = [0u8; 40];
        let n = match m.read(a[2], &mut fmt_bytes) {
            Ok(()) => 40,
            Err(_) => {
                m.read(a[2], &mut fmt_bytes[..16])
                    .map_err(|e| format!("{e:?}"))?;
                16
            }
        };
        let Some(format) = Format::parse(&fmt_bytes[..n]) else {
            return Ok(MMSYSERR_INVALPARAM);
        };
        self.waves.next = self.waves.next.saturating_add(1);
        let handle = u64::from(self.waves.next) | 0x7c10_0000_0000;
        self.audio_out.maintain();
        let queue =
            self.audio_out
                .add_queue(source_id(handle), format.rate, format.channels, [1.0; 2])?;
        self.waves.devices.insert(
            handle,
            Wave {
                format,
                queue,
                headers: VecDeque::new(),
                waiting: VecDeque::new(),
                done: VecDeque::new(),
                volume: 0xffff_ffff,
                paused: None,
                scratch: Vec::new(),
            },
        );
        write_u64(m, a[0], handle)?;
        Ok(MMSYSERR_NOERROR)
    }

    fn wave_out_close(&mut self, a: &[u64; 8]) -> Result<u64, String> {
        let Some(wave) = self.waves.devices.get(&a[0]) else {
            return Ok(MMSYSERR_INVALPARAM);
        };
        if !wave.headers.is_empty() {
            return Ok(WAVERR_STILLPLAYING);
        }
        self.audio_out.remove_pcm(source_id(a[0]));
        self.waves.devices.remove(&a[0]);
        Ok(MMSYSERR_NOERROR)
    }

    fn wave_out_prepare(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
        prepare: bool,
    ) -> Result<u64, String> {
        if !self.waves.devices.contains_key(&a[0]) || a[1] == 0 || a[2] < WAVEHDR_SIZE {
            return Ok(MMSYSERR_INVALPARAM);
        }
        let flags = read_u32(m, a[1] + 24)?;
        if !prepare && flags & WHDR_INQUEUE != 0 {
            return Ok(WAVERR_STILLPLAYING);
        }
        let flags = if prepare {
            if flags & WHDR_PREPARED != 0 {
                flags
            } else {
                (flags | WHDR_PREPARED) & !(WHDR_DONE | WHDR_INQUEUE)
            }
        } else {
            flags & !WHDR_PREPARED
        };
        write_u32(m, a[1] + 24, flags)?;
        Ok(MMSYSERR_NOERROR)
    }

    fn wave_out_write(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> Result<u64, String> {
        let Some(wave) = self.waves.devices.get_mut(&a[0]) else {
            return Ok(MMSYSERR_INVALPARAM);
        };
        if a[1] == 0 || a[2] < WAVEHDR_SIZE {
            return Ok(MMSYSERR_INVALPARAM);
        }
        let flags = read_u32(m, a[1] + 24)?;
        let data = read_u64(m, a[1])?;
        if data == 0 || flags & WHDR_PREPARED == 0 {
            return Ok(WAVERR_UNPREPARED);
        }
        if flags & WHDR_INQUEUE != 0 {
            return Ok(WAVERR_STILLPLAYING);
        }
        let raw_len = read_u32(m, a[1] + 8)?;
        if raw_len > MAX_WAVE_BYTES {
            return Ok(MMSYSERR_INVALPARAM);
        }
        let length = raw_len / u32::from(wave.format.align) * u32::from(wave.format.align);
        let byte_len = length as usize;
        wave.scratch.resize(byte_len, 0);
        m.read(data, &mut wave.scratch[..byte_len])
            .map_err(|e| format!("{e:?}"))?;
        write_u32(m, a[1] + 24, (flags | WHDR_INQUEUE) & !WHDR_DONE)?;
        let mut samples = Vec::new();
        wave.format
            .samples_into(&wave.scratch[..byte_len], &mut samples);
        let now = self.audio_out.playback_clock().now_us(0);
        let buffer = QueueBuffer::new(
            samples,
            (a[1] & 0xffff_ffff) as u32,
            flags & WHDR_BEGINLOOP != 0,
            flags & WHDR_ENDLOOP != 0,
            read_u32(m, a[1] + 28)?,
            now,
        );
        wave.waiting.push_back(buffer);
        wave.headers.push_back(a[1]);
        wave.feed();
        Ok(MMSYSERR_NOERROR)
    }

    fn wave_out_pause(&mut self, a: &[u64; 8], pause: bool) -> Result<u64, String> {
        let Some(wave) = self.waves.devices.get_mut(&a[0]) else {
            return Ok(MMSYSERR_INVALPARAM);
        };
        let id = source_id(a[0]);
        if pause {
            if wave.paused.is_none() {
                let frames = wave.queue.frames(self.audio_out.playback_clock().now_us(0));
                wave.paused = Some(frames);
                self.audio_out.pause_queue(id, Some(frames));
            }
        } else if wave.paused.take().is_some() {
            self.audio_out.pause_queue(id, None);
        }
        Ok(MMSYSERR_NOERROR)
    }

    fn wave_out_reset(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> Result<u64, String> {
        let Some(wave) = self.waves.devices.get_mut(&a[0]) else {
            return Ok(MMSYSERR_INVALPARAM);
        };
        self.audio_out.flush_queue(source_id(a[0]), &mut wave.queue);
        for &header in &wave.headers {
            let flags = read_u32(m, header + 24)?;
            write_u32(m, header + 24, (flags | WHDR_DONE) & !WHDR_INQUEUE)?;
        }
        wave.headers.clear();
        wave.waiting.clear();
        wave.done.clear();
        wave.paused = None;
        Ok(MMSYSERR_NOERROR)
    }

    fn wave_out_position(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(wave) = self.waves.devices.get(&a[0]) else {
            return Ok(MMSYSERR_INVALPARAM);
        };
        if a[1] == 0 || a[2] == 0 {
            return Ok(MMSYSERR_INVALPARAM);
        }
        if a[2] < 12 {
            return Ok(MMSYSERR_ERROR);
        }
        let now = self.audio_out.playback_clock().now_us(0);
        let frames = wave.paused.unwrap_or_else(|| wave.queue.frames(now));
        let kind = read_u32(m, a[1])?;
        if kind == 2 {
            write_u32(m, a[1] + 4, frames as u32)?;
        } else {
            write_u32(m, a[1], 4)?;
            write_u32(
                m,
                a[1] + 4,
                ((frames * u64::from(wave.format.bytes_sec) + u64::from(wave.format.rate) / 2)
                    / u64::from(wave.format.rate)) as u32,
            )?;
        }
        Ok(MMSYSERR_NOERROR)
    }

    fn wave_out_volume(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
        set: bool,
    ) -> Result<u64, String> {
        let Some(wave) = self.waves.devices.get_mut(&a[0]) else {
            return Ok(MMSYSERR_INVALPARAM);
        };
        if set {
            wave.volume = a[1] as u32;
            let left = (wave.volume & 0xffff) as f32 / 65535.0;
            let right = ((wave.volume >> 16) & 0xffff) as f32 / 65535.0;
            self.audio_out
                .set_stereo_gain(source_id(a[0]), [left, right]);
        } else {
            if a[1] == 0 {
                return Ok(MMSYSERR_INVALPARAM);
            }
            write_u32(m, a[1], wave.volume)?;
        }
        Ok(MMSYSERR_NOERROR)
    }

    fn wave_out_caps(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
        name: &str,
    ) -> Result<u64, String> {
        if a[1] == 0 || a[2] < 52 {
            return Ok(MMSYSERR_INVALPARAM);
        }
        let mut caps = vec![0u8; a[2] as usize];
        caps[..4].copy_from_slice(&0u32.to_le_bytes()); // wMid
        caps[4..8].copy_from_slice(&0u32.to_le_bytes()); // wPid
        caps[8..12].copy_from_slice(&0x0500u32.to_le_bytes()); // vDriverVersion
        let label = if name.ends_with('W') {
            let wide: Vec<u8> = "Hitode Wave\0"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            wide
        } else {
            b"Hitode Wave\0".to_vec()
        };
        let name_off = 12;
        let name_len = label.len().min(32);
        caps[name_off..name_off + name_len].copy_from_slice(&label[..name_len]);
        // dwFormats / dwChannels near the end of WAVEOUTCAPS.
        if caps.len() >= 52 {
            caps[44..48].copy_from_slice(&0x0000_0fffu32.to_le_bytes());
            caps[48..52].copy_from_slice(&2u32.to_le_bytes());
        }
        m.write(a[1], &caps).map_err(|e| format!("{e:?}"))?;
        Ok(MMSYSERR_NOERROR)
    }

    /// Settle completed wave headers during audio sync using device time.
    pub(super) fn pump_wave_out(&mut self, m: &mut GuestAddressSpace, now_us: u64) {
        for event in self.audio_out.take_queue_events(1) {
            let adv_device::AudioEvent::Done {
                source,
                epoch,
                tag,
                frames,
            } = event
            else {
                continue;
            };
            let Some(wave) = self
                .waves
                .devices
                .iter_mut()
                .find(|(handle, _)| source_id(**handle) == source)
                .map(|(_, wave)| wave)
            else {
                continue;
            };
            if epoch != wave.queue.epoch() {
                continue;
            }
            if let Some(&header) = wave.headers.iter().find(|h| (**h as u32) == tag) {
                wave.done.push_back((frames, header));
            }
        }
        let mut completed: Vec<u64> = Vec::new();
        for wave in self.waves.devices.values_mut() {
            wave.feed();
            let position = wave.paused.unwrap_or_else(|| wave.queue.frames(now_us));
            while wave.done.front().is_some_and(|&(end, _)| end <= position) {
                let (_, header) = wave.done.pop_front().unwrap();
                if let Some(index) = wave.headers.iter().position(|&h| h == header) {
                    wave.headers.remove(index);
                }
                completed.push(header);
            }
        }
        for header in completed {
            if let Ok(flags) = read_u32(m, header + 24) {
                let _ = write_u32(m, header + 24, (flags | WHDR_DONE) & !WHDR_INQUEUE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{args, fronts};
    use super::*;
    use adv_cpu::amd64::Permissions;
    use std::time::Duration;

    fn pcm16_stereo_fmt(m: &mut GuestAddressSpace, at: u64) {
        let mut wfx = [0u8; 16];
        wfx[0..2].copy_from_slice(&1u16.to_le_bytes());
        wfx[2..4].copy_from_slice(&2u16.to_le_bytes());
        wfx[4..8].copy_from_slice(&44100u32.to_le_bytes());
        wfx[8..12].copy_from_slice(&176400u32.to_le_bytes());
        wfx[12..14].copy_from_slice(&4u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&16u16.to_le_bytes());
        m.write(at, &wfx).unwrap();
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn wave_out_enumerates_opens_writes_and_closes() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE * 4,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        assert_eq!(
            f.wave_out_call("waveOutGetNumDevs", &mut m, &args(&[]))
                .unwrap(),
            1
        );
        let caps = 0x2100u64;
        assert_eq!(
            f.wave_out_call("waveOutGetDevCapsA", &mut m, &args(&[0, caps, 52]))
                .unwrap(),
            0
        );
        let mut name = [0u8; 12];
        m.read(caps + 12, &mut name).unwrap();
        assert_eq!(&name[..11], b"Hitode Wave");

        let fmt = 0x2200u64;
        pcm16_stereo_fmt(&mut m, fmt);
        let phwo = 0x2300u64;
        assert_eq!(
            f.wave_out_call("waveOutOpen", &mut m, &args(&[phwo, 0, fmt, 0, 0, 0]))
                .unwrap(),
            0
        );
        let hwo = read_u64(&m, phwo).unwrap();
        assert_ne!(hwo, 0);

        let data = 0x2400u64;
        m.write(data, &[0u8; 256]).unwrap();
        let hdr = 0x2500u64;
        write_u64(&mut m, hdr, data).unwrap();
        write_u32(&mut m, hdr + 8, 256).unwrap();
        write_u32(&mut m, hdr + 24, 0).unwrap();
        assert_eq!(
            f.wave_out_call(
                "waveOutPrepareHeader",
                &mut m,
                &args(&[hwo, hdr, WAVEHDR_SIZE])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.wave_out_call("waveOutWrite", &mut m, &args(&[hwo, hdr, WAVEHDR_SIZE]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.wave_out_call("waveOutReset", &mut m, &args(&[hwo]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.wave_out_call("waveOutClose", &mut m, &args(&[hwo]))
                .unwrap(),
            0
        );
        assert!(f.waves.devices.is_empty());
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn wave_out_write_marks_whdr_done_after_playback_drains() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE * 8,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let fmt = 0x2200u64;
        pcm16_stereo_fmt(&mut m, fmt);
        let phwo = 0x2300u64;
        assert_eq!(
            f.wave_out_call("waveOutOpen", &mut m, &args(&[phwo, 0, fmt, 0, 0, 0]))
                .unwrap(),
            0
        );
        let hwo = read_u64(&m, phwo).unwrap();
        let data = 0x2400u64;
        // ~23 ms of stereo PCM16 silence.
        let bytes = 4096u32;
        m.write(data, &vec![0u8; bytes as usize]).unwrap();
        let hdr = 0x2500u64;
        write_u64(&mut m, hdr, data).unwrap();
        write_u32(&mut m, hdr + 8, bytes).unwrap();
        write_u32(&mut m, hdr + 24, 0).unwrap();
        assert_eq!(
            f.wave_out_call(
                "waveOutPrepareHeader",
                &mut m,
                &args(&[hwo, hdr, WAVEHDR_SIZE])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.wave_out_call("waveOutWrite", &mut m, &args(&[hwo, hdr, WAVEHDR_SIZE]))
                .unwrap(),
            0
        );
        let flags_after_write = read_u32(&m, hdr + 24).unwrap();
        assert_eq!(flags_after_write & WHDR_DONE, 0);
        assert_ne!(flags_after_write & WHDR_INQUEUE, 0);

        let mut reader = f.audio_out.stream().device_reader(44_100, 2).unwrap();
        let mut output = [0f32; 16_384];
        for _ in 0..8 {
            reader.read(&mut output, 0);
            f.sync_audio(&mut m, Duration::from_millis(50));
            if read_u32(&m, hdr + 24).unwrap() & WHDR_DONE != 0 {
                break;
            }
        }
        let flags = read_u32(&m, hdr + 24).unwrap();
        assert_ne!(flags & WHDR_DONE, 0, "WHDR_DONE must set after drain");
        assert_eq!(flags & WHDR_INQUEUE, 0);
        assert_eq!(
            f.wave_out_call("waveOutClose", &mut m, &args(&[hwo]))
                .unwrap(),
            0
        );
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn wave_out_write_rejects_absurd_buffer_lengths() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE * 4,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let fmt = 0x2200u64;
        pcm16_stereo_fmt(&mut m, fmt);
        let phwo = 0x2300u64;
        assert_eq!(
            f.wave_out_call("waveOutOpen", &mut m, &args(&[phwo, 0, fmt, 0, 0, 0]))
                .unwrap(),
            0
        );
        let hwo = read_u64(&m, phwo).unwrap();
        let data = 0x2400u64;
        m.write(data, &[0u8; 16]).unwrap();
        let hdr = 0x2500u64;
        write_u64(&mut m, hdr, data).unwrap();
        write_u32(&mut m, hdr + 8, MAX_WAVE_BYTES + 4).unwrap();
        write_u32(&mut m, hdr + 24, 0).unwrap();
        assert_eq!(
            f.wave_out_call(
                "waveOutPrepareHeader",
                &mut m,
                &args(&[hwo, hdr, WAVEHDR_SIZE])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.wave_out_call("waveOutWrite", &mut m, &args(&[hwo, hdr, WAVEHDR_SIZE]))
                .unwrap(),
            MMSYSERR_INVALPARAM
        );
        assert_eq!(
            f.wave_out_call("waveOutClose", &mut m, &args(&[hwo]))
                .unwrap(),
            0
        );
    }
}
