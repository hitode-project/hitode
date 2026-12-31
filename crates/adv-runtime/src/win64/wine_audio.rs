//! Win64 Wine 11 mmdevapi unix calls over the session `AudioControl`.
//!
//! PE `mmdevapi.dll` stays Wine's own code. This module serves the 64-bit
//! unix tables for `winecoreaudio`, `winepulse`, `winealsa`, `wineoss`,
//! `wineandroid`, and `wineadvaudio`, reusing the same mixer rings as Win32
//! `wineadvaudio.drv` (`adv_drv::audio`) with Wine 11 pointer-sized params.

use adv_cpu::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions};
use adv_device::{AudioControl, RingState, ring::RingConfig};
use adv_sync::shared::SharedReadView;
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

const PAGE: u64 = PAGE_SIZE as u64;
const STATUS_SUCCESS: u32 = 0;
const STATUS_NOT_IMPLEMENTED: u32 = 0xc000_0002;
const UNSUPPORTED: u32 = 0x8889_0008;
const NOT_STOPPED: u32 = 0x8889_0005;
const OUT_OF_ORDER: u32 = 0x8889_0007;
const EVENT_CALLBACK: u32 = 0x40000;
const PERIODS: [u64; 2] = [200_000, 50_000];
const PRIORITY_PREFERRED: u32 = 3;
const RING_BASE: u64 = 0x7c00_0000_0000;

pub(super) fn is_audio_unix(stem: &str) -> bool {
    matches!(
        stem,
        "winecoreaudio" | "winepulse" | "winealsa" | "wineoss" | "wineandroid" | "wineadvaudio"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AudioCall {
    Ready(u32),
    Pending,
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

#[derive(Clone, Copy)]
struct Format {
    tag: u16,
    channels: u16,
    rate: u32,
    bits: u16,
    align: u32,
}
impl Format {
    fn mixer_bits(self) -> u16 {
        if self.tag == 1 && matches!(self.bits, 8 | 16) {
            self.bits
        } else {
            16
        }
    }
    fn mixer_align(self) -> u32 {
        u32::from(self.channels) * u32::from(self.mixer_bits()) / 8
    }
}

struct Stream {
    format: Format,
    guest_ring: u64,
    guest_temp: u64,
    samples: Arc<Samples>,
    frames: u32,
    period: u64,
    share: u32,
    flags: u32,
    event: u64,
    playing: bool,
    running: bool,
    draining: bool,
    generation: u64,
    voice: Arc<RingState>,
    write: u32,
    held: u32,
    written: u64,
    cursor: u32,
    consumed: u64,
    frontier: u64,
    pending: i32,
    quit: bool,
    timer_next_us: Option<u64>,
}

pub(super) struct WineAudio {
    next: u64,
    streams: HashMap<u64, Stream>,
    ring_cursor: u64,
    pending_signals: Vec<u64>,
}

impl WineAudio {
    pub fn new() -> Self {
        Self {
            next: 1,
            streams: HashMap::new(),
            ring_cursor: RING_BASE,
            pending_signals: Vec::new(),
        }
    }

    /// Guest events that the session must signal after a unix dispatch.
    pub fn take_signals(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.pending_signals)
    }

    pub fn dispatch(
        &mut self,
        memory: &mut GuestAddressSpace,
        audio: &mut AudioControl,
        code: u32,
        args: u64,
        now_us: u64,
    ) -> Result<AudioCall, String> {
        audio.sync_clock(now_us);
        match code {
            0 | 1 => Ok(AudioCall::Ready(STATUS_SUCCESS)),
            2 => {
                // main_loop: signal the supplied event once (Win32 set_event).
                let event = read_u64(memory, args)?;
                if event != 0 {
                    self.pending_signals.push(event);
                }
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            3 => {
                self.get_endpoint_ids(memory, args)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            4 => {
                self.create_stream(memory, audio, args)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            5 => {
                self.release_stream(memory, audio, args)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            9 => self.timer_loop(memory, args, now_us),
            // Capture paths are not served; return a clean NTSTATUS.
            12 | 13 | 21 => Ok(AudioCall::Ready(STATUS_NOT_IMPLEMENTED)),
            14 => {
                self.is_format_supported(memory, args)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            15 | 26 | 30 | 32 => Ok(AudioCall::Ready(STATUS_SUCCESS)),
            16 => {
                self.get_mix_format(memory, audio, args)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            17 => {
                self.get_device_period(memory, args)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            27 => {
                // test_connect_params: name @0, priority @8
                write_u32(memory, args + 8, PRIORITY_PREFERRED)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            29 => {
                // get_prop_value_params: device@0, flow@8, guid@16, prop@24, result@32
                write_u32(memory, args + 32, 0x8000_4001)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            31 => {
                let err = read_u64(memory, args)?;
                if err != 0 {
                    write_u32(memory, err, 0)?;
                }
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
            33..=36 => Ok(AudioCall::Ready(STATUS_SUCCESS)),
            _ => {
                self.stream_call(memory, audio, code, args, now_us)?;
                Ok(AudioCall::Ready(STATUS_SUCCESS))
            }
        }
    }

    pub fn pump_periods(&mut self, audio: &mut AudioControl, now_us: u64) -> Vec<u64> {
        audio.sync_clock(now_us);
        let mut signals = Vec::new();
        let ids: Vec<u64> = self.streams.keys().copied().collect();
        for id in ids {
            let Some(stream) = self.streams.get_mut(&id) else {
                continue;
            };
            if stream.quit || stream.event == 0 || (stream.flags & EVENT_CALLBACK) == 0 {
                continue;
            }
            let Some(next) = stream.timer_next_us else {
                continue;
            };
            if now_us < next {
                continue;
            }
            let period_us = (stream.period / 10).max(1);
            // Coalesce missed ticks while keeping the original period phase.
            let remaining = period_us - (now_us - next) % period_us;
            stream.timer_next_us = Some(now_us.saturating_add(remaining));
            signals.push(stream.event);
            let _ = advance(audio, id, stream);
        }
        signals
    }

    fn alloc_guest(&mut self, memory: &mut GuestAddressSpace, bytes: u32) -> Result<u64, String> {
        let size = u64::from(bytes).div_ceil(PAGE) * PAGE;
        let at = self.ring_cursor;
        self.ring_cursor = self.ring_cursor.saturating_add(size + PAGE);
        memory
            .map_zeroed(
                at,
                size,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .map_err(|e| format!("{e:?}"))?;
        Ok(at)
    }

    fn get_endpoint_ids(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: u64,
    ) -> Result<(), String> {
        // flow@0, endpoints@8, size@16, result@20, num@24, default_idx@28
        let flow = read_u32(memory, args)?;
        let render = flow == 0;
        write_u32(memory, args + 24, u32::from(render))?;
        write_u32(memory, args + 28, 0)?;
        let name: Vec<u8> = "Hitode audio\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let dev_id = b"advaudio\0";
        let needed = 8 + name.len() as u32 + dev_id.len() as u32;
        let size = read_u32(memory, args + 16)?;
        let hr = if render && size < needed {
            write_u32(memory, args + 16, needed)?;
            0x8007_007a
        } else {
            if render {
                let out = read_u64(memory, args + 8)?;
                write_u32(memory, out, 8)?;
                write_u32(memory, out + 4, 8 + name.len() as u32)?;
                memory.write(out + 8, &name).map_err(|e| format!("{e:?}"))?;
                memory
                    .write(out + 8 + name.len() as u64, dev_id)
                    .map_err(|e| format!("{e:?}"))?;
            }
            0
        };
        write_u32(memory, args + 20, hr)
    }

    fn create_stream(
        &mut self,
        memory: &mut GuestAddressSpace,
        audio: &mut AudioControl,
        args: u64,
    ) -> Result<(), String> {
        // name@0 device@8 flow@16 share@20 flags@24 pad@28 duration@32 period@40
        // fmt@48 result@56 channel_count@64 stream@72
        let flow = read_u32(memory, args + 16)?;
        let fmt_ptr = read_u64(memory, args + 48)?;
        let fmt = parse_format(memory, fmt_ptr)?;
        if flow != 0 || fmt.is_none() {
            return write_u32(memory, args + 56, UNSUPPORTED);
        }
        let fmt = fmt.unwrap();
        let duration = read_u64(memory, args + 32)?;
        let period = read_u64(memory, args + 40)?;
        let share = read_u32(memory, args + 20)?;
        let flags = read_u32(memory, args + 24)?;
        let Some(period_frames) = period
            .checked_mul(u64::from(fmt.rate))
            .map(|n| (n + 5_000_000) / 10_000_000)
        else {
            return write_u32(memory, args + 56, UNSUPPORTED);
        };
        let Some(mut frames) = duration
            .checked_mul(u64::from(fmt.rate))
            .map(|n| ((n + 5_000_000) / 10_000_000) as u32)
        else {
            return write_u32(memory, args + 56, UNSUPPORTED);
        };
        if share == 1 && period_frames != 0 {
            frames -= frames % period_frames as u32;
        }
        let frames = frames.max(1);
        let mix_bytes = u64::from(frames)
            .checked_mul(u64::from(fmt.mixer_align()))
            .ok_or_else(|| "audio mix buffer size overflow".to_string())?;
        let guest_bytes = u64::from(frames)
            .checked_mul(u64::from(fmt.align))
            .ok_or_else(|| "audio guest buffer size overflow".to_string())?;
        if mix_bytes > u64::from(u32::MAX) || guest_bytes > u64::from(u32::MAX) {
            return write_u32(memory, args + 56, UNSUPPORTED);
        }
        let mix_bytes = mix_bytes as u32;
        let guest_bytes = guest_bytes as u32;
        let guest_ring = self.alloc_guest(memory, guest_bytes)?;
        let guest_temp = self.alloc_guest(memory, guest_bytes)?;
        let silent = if fmt.tag == 1 && fmt.bits == 8 {
            128
        } else {
            0
        };
        fill_guest(memory, guest_ring, guest_bytes, silent)?;
        let samples = Arc::new(Samples(
            (0..mix_bytes as usize)
                .map(|_| AtomicU8::new(silent))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ));
        self.next = self.next.saturating_add(1);
        let id = self.next;
        audio.maintain();
        let voice = audio.add_unbuffered_ring(
            id,
            RingConfig {
                view: samples.clone(),
                bytes: mix_bytes,
                channels: fmt.channels,
                bits: fmt.mixer_bits(),
                float: false,
                frequency: fmt.rate,
                output_rate: audio.output_rate(),
                notifications: Vec::new(),
            },
        )?;
        self.streams.insert(
            id,
            Stream {
                format: fmt,
                guest_ring,
                guest_temp,
                samples,
                frames,
                period,
                share,
                flags,
                event: 0,
                playing: false,
                running: false,
                draining: false,
                generation: 0,
                voice,
                write: 0,
                held: 0,
                written: 0,
                cursor: 0,
                consumed: 0,
                frontier: 0,
                pending: 0,
                quit: false,
                timer_next_us: None,
            },
        );
        let channel_count = read_u64(memory, args + 64)?;
        if channel_count != 0 {
            write_u32(memory, channel_count, u32::from(fmt.channels))?;
        }
        let stream_out = read_u64(memory, args + 72)?;
        if stream_out != 0 {
            write_u64(memory, stream_out, id)?;
        }
        write_u32(memory, args + 56, 0)
    }

    fn release_stream(
        &mut self,
        memory: &mut GuestAddressSpace,
        audio: &mut AudioControl,
        args: u64,
    ) -> Result<(), String> {
        // stream@0, timer_thread@8, result@16
        let id = read_u64(memory, args)?;
        if let Some(mut stream) = self.streams.remove(&id) {
            stream.quit = true;
            audio.remove_pcm(id);
            let guest_bytes =
                u64::from(stream.frames).saturating_mul(u64::from(stream.format.align));
            let mapped = guest_bytes.div_ceil(PAGE) * PAGE;
            let _ = memory.unmap(stream.guest_ring, mapped);
            let _ = memory.unmap(stream.guest_temp, mapped);
        }
        write_u32(memory, args + 16, 0)
    }

    fn timer_loop(
        &mut self,
        memory: &GuestAddressSpace,
        args: u64,
        now_us: u64,
    ) -> Result<AudioCall, String> {
        // timer_loop_params: stream @0. Park until release_stream removes it;
        // pump_periods signals EVENT_CALLBACK handles on each period.
        let id = read_u64(memory, args)?;
        let Some(stream) = self.streams.get_mut(&id).filter(|s| !s.quit) else {
            return Ok(AudioCall::Ready(STATUS_SUCCESS));
        };
        // Wine creates one timer thread after the first successful Start.
        // Stop pauses the device. Only stream release ends the timer loop.
        if stream.flags & EVENT_CALLBACK != 0 {
            stream.timer_next_us.get_or_insert(now_us);
        }
        Ok(AudioCall::Pending)
    }

    fn is_format_supported(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: u64,
    ) -> Result<(), String> {
        // device@0 flow@8 share@12 fmt_in@16 result@24
        let flow = read_u32(memory, args + 8)?;
        let fmt = parse_format(memory, read_u64(memory, args + 16)?)?;
        let hr = if flow == 0 && fmt.is_some() {
            0
        } else {
            UNSUPPORTED
        };
        write_u32(memory, args + 24, hr)
    }

    fn get_mix_format(
        &mut self,
        memory: &mut GuestAddressSpace,
        audio: &AudioControl,
        args: u64,
    ) -> Result<(), String> {
        // device@0 flow@8 fmt@16 result@24
        let out = read_u64(memory, args + 16)?;
        let rate = audio.output_rate();
        let rate = if rate >= 8_000 { rate } else { 44_100 };
        let byte_rate = rate.saturating_mul(4);
        let mut fmt = vec![0u8; 40];
        fmt[0..2].copy_from_slice(&0xfffeu16.to_le_bytes());
        fmt[2..4].copy_from_slice(&2u16.to_le_bytes());
        fmt[4..8].copy_from_slice(&rate.to_le_bytes());
        fmt[8..12].copy_from_slice(&byte_rate.to_le_bytes());
        fmt[12..14].copy_from_slice(&4u16.to_le_bytes());
        fmt[14..16].copy_from_slice(&16u16.to_le_bytes());
        fmt[16..18].copy_from_slice(&22u16.to_le_bytes());
        fmt[18..20].copy_from_slice(&16u16.to_le_bytes());
        fmt[20..24].copy_from_slice(&3u32.to_le_bytes());
        fmt[24..40].copy_from_slice(&[
            1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
        ]);
        memory.write(out, &fmt).map_err(|e| format!("{e:?}"))?;
        write_u32(memory, args + 24, 0)
    }

    fn get_device_period(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: u64,
    ) -> Result<(), String> {
        // device@0 flow@8 result@12 def_period@16 min_period@24
        for (offset, period) in [(16u64, PERIODS[0]), (24, PERIODS[1])] {
            let out = read_u64(memory, args + offset)?;
            if out != 0 {
                write_u64(memory, out, period)?;
            }
        }
        write_u32(memory, args + 12, 0)
    }

    fn stream_call(
        &mut self,
        memory: &mut GuestAddressSpace,
        audio: &mut AudioControl,
        code: u32,
        args: u64,
        now_us: u64,
    ) -> Result<(), String> {
        let id = read_u64(memory, args)?;
        let Some(mut stream) = self.streams.remove(&id) else {
            return Err("unknown stream".into());
        };
        let result = stream_entry(memory, audio, code, args, now_us, id, &mut stream);
        self.streams.insert(id, stream);
        result
    }
}

fn stream_entry(
    memory: &mut GuestAddressSpace,
    audio: &mut AudioControl,
    code: u32,
    args: u64,
    now_us: u64,
    id: u64,
    s: &mut Stream,
) -> Result<(), String> {
    // For event-driven streams with an active period timer, advance consumed
    // frames together with the period event in `pump_periods` so padding does
    // not drop out of phase before the event is signaled.
    let event_paced = (s.flags & EVENT_CALLBACK) != 0 && s.event != 0 && s.timer_next_us.is_some();
    if !event_paced || matches!(code, 7 | 8) {
        advance(audio, id, s)?;
    }
    let mut hr = 0u32;
    // Default HRESULT field offset for start/stop/reset-style params.
    let mut result_off = 8u64;
    match code {
        6 => {
            // start_params: stream@0 result@8
            if s.flags & EVENT_CALLBACK != 0 && s.event == 0 {
                hr = 0x8889_0014;
            } else if s.playing {
                hr = NOT_STOPPED;
            } else {
                s.playing = true;
                play(audio, id, s);
            }
        }
        7 => {
            if !s.playing {
                hr = 1;
            } else {
                s.playing = false;
                if s.running || s.draining {
                    audio.stop_ring(id);
                    s.running = false;
                    s.draining = false;
                }
            }
        }
        8 => {
            if s.playing {
                hr = NOT_STOPPED;
            } else if s.pending != 0 {
                hr = 0x8889_000b;
            } else {
                s.held = 0;
                s.written = 0;
                s.write = 0;
                s.cursor = 0;
                s.consumed = 0;
                s.draining = false;
                let silent = if s.format.mixer_bits() == 8 { 128 } else { 0 };
                for b in s.samples.0.iter() {
                    b.store(silent, Ordering::Relaxed);
                }
                fill_guest(
                    memory,
                    s.guest_ring,
                    s.frames * s.format.align,
                    if s.format.tag == 1 && s.format.bits == 8 {
                        128
                    } else {
                        0
                    },
                )?;
                audio.set_position(id, 0);
            }
        }
        10 => {
            // get_render_buffer: stream@0 frames@8 result@12 data@16
            result_off = 12;
            let frames = read_u32(memory, args + 8)?;
            if s.pending != 0 {
                hr = OUT_OF_ORDER;
            } else if frames == 0 {
            } else if frames + s.held > s.frames {
                hr = 0x8889_0006;
            } else {
                let wrap = s.write + frames > s.frames;
                let out = if wrap {
                    s.guest_temp
                } else {
                    s.guest_ring + u64::from(s.write * s.format.align)
                };
                fill_guest(
                    memory,
                    out,
                    frames * s.format.align,
                    if s.format.tag == 1 && s.format.bits == 8 {
                        128
                    } else {
                        0
                    },
                )?;
                let data = read_u64(memory, args + 16)?;
                write_u64(memory, data, out)?;
                s.pending = if wrap {
                    -(frames as i32)
                } else {
                    frames as i32
                };
            }
        }
        11 => {
            // release_render_buffer: stream@0 written_frames@8 flags@12 result@16
            result_off = 16;
            let frames = read_u32(memory, args + 8)?;
            if frames == 0 {
                s.pending = 0;
            } else if s.pending == 0 {
                hr = OUT_OF_ORDER;
            } else if frames > s.pending.unsigned_abs() {
                hr = 0x8889_0009;
            } else {
                let at = if s.pending < 0 {
                    s.guest_temp
                } else {
                    s.guest_ring + u64::from(s.write * s.format.align)
                };
                let silence_flag = read_u32(memory, args + 12)? & 2 != 0;
                if silence_flag {
                    fill_guest(
                        memory,
                        at,
                        frames * s.format.align,
                        if s.format.tag == 1 && s.format.bits == 8 {
                            128
                        } else {
                            0
                        },
                    )?;
                }
                commit_frames(memory, audio, id, s, at, frames)?;
                s.pending = 0;
                play(audio, id, s);
            }
        }
        18 | 20 => {
            // get_buffer_size / get_current_padding: stream@0 result@8 frames@16
            result_off = 8;
            let out = read_u64(memory, args + 16)?;
            write_u32(memory, out, if code == 18 { s.frames } else { s.held })?;
        }
        19 => {
            result_off = 8;
            let out = read_u64(memory, args + 16)?;
            write_u64(memory, out, s.period)?;
        }
        22 => {
            result_off = 8;
            let out = read_u64(memory, args + 16)?;
            let freq = u64::from(s.format.rate)
                * if s.share == 0 {
                    u64::from(s.format.align)
                } else {
                    1
                };
            write_u64(memory, out, freq)?;
        }
        23 => {
            // get_position: stream@0 device@8 result@12 pos@16 qpctime@24
            result_off = 12;
            if read_u32(memory, args + 8)? != 0 {
                hr = 0x8000_4001;
            } else {
                let align = u64::from(s.format.mixer_align());
                let presented = audio.playback_clock().presented_us(now_us);
                let frontier = s.consumed + u64::from(s.held);
                let heard = s
                    .voice
                    .played(presented, s.generation)
                    .map_or(s.consumed, |bytes| (bytes / align).min(frontier));
                let pos = (s.written - u64::from(s.held) + heard).saturating_sub(s.consumed)
                    * if s.share == 0 {
                        u64::from(s.format.align)
                    } else {
                        1
                    };
                let out = read_u64(memory, args + 16)?;
                write_u64(memory, out, pos)?;
                let stamp = read_u64(memory, args + 24)?;
                if stamp != 0 {
                    write_u64(memory, stamp, now_us * 10)?;
                }
            }
        }
        24 => {
            // set_volumes: stream@0 master@8 volumes@16 session@24
            let master = f32::from_bits(read_u32(memory, args + 8)?);
            let volumes = read_u64(memory, args + 16)?;
            let session = read_u64(memory, args + 24)?;
            let mut gain = [0.0f32; 2];
            for (index, gain) in gain.iter_mut().enumerate() {
                let offset = (index as u64 % u64::from(s.format.channels)) * 4;
                *gain = master
                    * f32::from_bits(read_u32(memory, volumes + offset)?)
                    * f32::from_bits(read_u32(memory, session + offset)?);
            }
            audio.set_stereo_gain(id, gain);
            return Ok(());
        }
        25 => {
            // set_event_handle: stream@0 event@8 result@16
            result_off = 16;
            if s.flags & EVENT_CALLBACK == 0 {
                hr = 0x8889_0011;
            } else if s.event != 0 {
                hr = 0x8007_007b;
            } else {
                s.event = read_u64(memory, args + 8)?;
            }
        }
        28 => {
            // is_started: stream@0 result@8
            result_off = 8;
            hr = u32::from(!s.playing);
        }
        _ => return Err(format!("unsupported stream entry {code}")),
    }
    write_u32(memory, args + result_off, hr)
}

fn advance(audio: &AudioControl, id: u64, s: &mut Stream) -> Result<(), String> {
    if !s.running {
        return Ok(());
    }
    let align = s.format.mixer_align();
    let Some(consumed_bytes) = s.voice.consumed(s.generation) else {
        return Ok(());
    };
    let consumed_frames = consumed_bytes / u64::from(align);
    let delta = consumed_frames.saturating_sub(s.consumed);
    let frames = delta.min(u64::from(s.held)) as u32;
    if frames != 0 {
        let silent = if s.format.mixer_bits() == 8 { 128 } else { 0 };
        let first = frames.min(s.frames - s.cursor);
        silence_ring(s, s.cursor, first, silent);
        if first != frames {
            silence_ring(s, 0, frames - first, silent);
        }
        s.held -= frames;
        s.cursor = (s.cursor + frames) % s.frames;
        s.consumed += u64::from(frames);
    }
    if s.held == 0 {
        audio.drain_ring(id);
        s.cursor = s.write;
        s.running = false;
        s.draining = true;
    }
    Ok(())
}

fn silence_ring(s: &Stream, start: u32, frames: u32, silent: u8) {
    let align = s.format.mixer_align();
    let begin = (start * align) as usize;
    let len = (frames * align) as usize;
    for i in begin..begin + len {
        if let Some(b) = s.samples.0.get(i) {
            b.store(silent, Ordering::Relaxed);
        }
    }
}

fn play(audio: &AudioControl, id: u64, s: &mut Stream) {
    if s.playing && !s.running && s.held != 0 && s.draining {
        s.frontier += u64::from(s.held);
        s.voice.set_frontier(s.generation, s.frontier);
        audio.play_ring_at(id, true, s.generation, None);
        s.draining = false;
        s.running = true;
    } else if s.playing && !s.running && s.held != 0 {
        let generation = s.generation + 1;
        let position = s.cursor * s.format.mixer_align();
        s.frontier = u64::from(s.cursor) + u64::from(s.held);
        s.voice.set_frontier(generation, s.frontier);
        audio.play_ring_at(id, true, generation, Some(position));
        s.generation = generation;
        s.consumed = u64::from(s.cursor);
        s.running = true;
    }
}

fn commit_frames(
    memory: &mut GuestAddressSpace,
    audio: &AudioControl,
    id: u64,
    s: &mut Stream,
    at: u64,
    frames: u32,
) -> Result<(), String> {
    let align = s.format.mixer_align();
    let input_len = (frames * s.format.align) as usize;
    let mut input = vec![0u8; input_len];
    memory.read(at, &mut input).map_err(|e| format!("{e:?}"))?;
    let pcm: Vec<u8> = if s.format.tag == 1 && s.format.bits == s.format.mixer_bits() {
        input
    } else {
        let mut out = Vec::with_capacity(frames as usize * usize::from(s.format.channels) * 2);
        for sample in input.chunks_exact(usize::from(s.format.bits / 8)) {
            let value = match (s.format.tag, s.format.bits) {
                (1, 8) => (i16::from(sample[0]) - 128) << 8,
                (1, 16) => i16::from_le_bytes(sample.try_into().unwrap()),
                (1, 24) => i16::from_le_bytes([sample[1], sample[2]]),
                (1, 32) => i16::from_le_bytes([sample[2], sample[3]]),
                (3, 32) => {
                    (f32::from_le_bytes(sample.try_into().unwrap()) * 32768.0).round() as i16
                }
                (3, 64) => {
                    (f64::from_le_bytes(sample.try_into().unwrap()) * 32768.0).round() as i16
                }
                _ => 0,
            };
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    };
    let first = frames.min(s.frames - s.write);
    let first_bytes = (first * align) as usize;
    let base = (s.write * align) as usize;
    for (i, b) in pcm[..first_bytes].iter().enumerate() {
        s.samples.0[base + i].store(*b, Ordering::Relaxed);
    }
    if first != frames {
        for (i, b) in pcm[first_bytes..].iter().enumerate() {
            s.samples.0[i].store(*b, Ordering::Relaxed);
        }
    }
    audio.written(id, s.write * align, frames * align);
    s.write = (s.write + frames) % s.frames;
    s.held += frames;
    s.written += u64::from(frames);
    if s.running {
        s.frontier += u64::from(frames);
        s.voice.set_frontier(s.generation, s.frontier);
    }
    Ok(())
}

fn parse_format(memory: &GuestAddressSpace, at: u64) -> Result<Option<Format>, String> {
    if at == 0 {
        return Ok(None);
    }
    let mut head = [0u8; 16];
    memory.read(at, &mut head).map_err(|e| format!("{e:?}"))?;
    let mut tag = u16::from_le_bytes([head[0], head[1]]);
    if tag == 0xfffe {
        let mut guid = [0u8; 16];
        memory
            .read(at + 24, &mut guid)
            .map_err(|e| format!("{e:?}"))?;
        if guid[4..] != [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71] {
            return Ok(None);
        }
        tag = u32::from_le_bytes(guid[..4].try_into().unwrap()) as u16;
    }
    let format = Format {
        tag,
        channels: u16::from_le_bytes([head[2], head[3]]),
        rate: u32::from_le_bytes([head[4], head[5], head[6], head[7]]),
        align: u32::from(u16::from_le_bytes([head[12], head[13]])),
        bits: u16::from_le_bytes([head[14], head[15]]),
    };
    Ok((matches!(format.channels, 1 | 2)
        && format.rate != 0
        && format.align == u32::from(format.channels) * u32::from(format.bits) / 8
        && ((tag == 1 && matches!(format.bits, 8 | 16 | 24 | 32))
            || (tag == 3 && matches!(format.bits, 32 | 64))))
    .then_some(format))
}

fn fill_guest(
    memory: &mut GuestAddressSpace,
    at: u64,
    bytes: u32,
    value: u8,
) -> Result<(), String> {
    let buf = vec![value; bytes as usize];
    memory.write(at, &buf).map_err(|e| format!("{e:?}"))
}

fn read_u32(memory: &GuestAddressSpace, at: u64) -> Result<u32, String> {
    let mut b = [0u8; 4];
    memory.read(at, &mut b).map_err(|e| format!("{e:?}"))?;
    Ok(u32::from_le_bytes(b))
}
fn write_u32(memory: &mut GuestAddressSpace, at: u64, value: u32) -> Result<(), String> {
    memory
        .write(at, &value.to_le_bytes())
        .map_err(|e| format!("{e:?}"))
}
fn read_u64(memory: &GuestAddressSpace, at: u64) -> Result<u64, String> {
    let mut b = [0u8; 8];
    memory.read(at, &mut b).map_err(|e| format!("{e:?}"))?;
    Ok(u64::from_le_bytes(b))
}
fn write_u64(memory: &mut GuestAddressSpace, at: u64, value: u64) -> Result<(), String> {
    memory
        .write(at, &value.to_le_bytes())
        .map_err(|e| format!("{e:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> (GuestAddressSpace, AudioControl, WineAudio, u64) {
        let mut memory = GuestAddressSpace::new(4 * 1024 * 1024);
        memory
            .map_zeroed(
                0x2000,
                PAGE * 16,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        (memory, AudioControl::new(false), WineAudio::new(), 0x2000)
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn wasapi_enumerates_creates_submits_and_releases() {
        let (mut m, mut audio, mut wa, base) = scratch();
        assert!(is_audio_unix("winecoreaudio"));
        assert!(!is_audio_unix("ws2_32"));

        // test_connect prefers this driver.
        let connect = base;
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 27, connect, 0).unwrap(),
            AudioCall::Ready(0)
        );
        assert_eq!(read_u32(&m, connect + 8).unwrap(), PRIORITY_PREFERRED);

        // Enumerate render endpoints: verify size probe covers full nul-terminated ID.
        let ids = base + 0x40;
        let buf = base + 0x100;
        write_u32(&mut m, ids, 0).unwrap(); // eRender
        write_u64(&mut m, ids + 8, buf).unwrap();
        write_u32(&mut m, ids + 16, 42).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 3, ids, 0).unwrap(),
            AudioCall::Ready(0)
        );
        assert_eq!(read_u32(&m, ids + 20).unwrap(), 0x8007_007a);
        let exact_needed = read_u32(&m, ids + 16).unwrap();
        assert!(exact_needed >= 43);
        write_u32(&mut m, ids + 16, exact_needed).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 3, ids, 0).unwrap(),
            AudioCall::Ready(0)
        );
        assert_eq!(read_u32(&m, ids + 20).unwrap(), 0);
        assert_eq!(read_u32(&m, ids + 24).unwrap(), 1);

        // Device periods use 64-bit layout: result@12, def_period@16, min_period@24.
        let period = base + 0x1c0;
        let def_out = base + 0x1e8;
        let min_out = base + 0x1f0;
        write_u32(&mut m, period + 12, 0xffff_ffff).unwrap();
        write_u64(&mut m, period + 16, def_out).unwrap();
        write_u64(&mut m, period + 24, min_out).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 17, period, 0).unwrap(),
            AudioCall::Ready(0)
        );
        assert_eq!(read_u32(&m, period + 12).unwrap(), 0);
        assert_eq!(read_u64(&m, def_out).unwrap(), PERIODS[0]);
        assert_eq!(read_u64(&m, min_out).unwrap(), PERIODS[1]);

        // get_prop_value writes E_NOTIMPL at offset 32 without clobbering guid@16.
        let prop = base + 0x600;
        write_u64(&mut m, prop + 16, 0x1122_3344_5566_7788).unwrap();
        write_u32(&mut m, prop + 32, 0).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 29, prop, 0).unwrap(),
            AudioCall::Ready(0)
        );
        assert_eq!(read_u64(&m, prop + 16).unwrap(), 0x1122_3344_5566_7788);
        assert_eq!(read_u32(&m, prop + 32).unwrap(), 0x8000_4001);

        // Mix format matches the mixer's output rate (fallback 44100 Hz headless).
        let mix = base + 0x200;
        let fmt_out = base + 0x280;
        write_u64(&mut m, mix + 16, fmt_out).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 16, mix, 0).unwrap(),
            AudioCall::Ready(0)
        );
        let expected_rate = if audio.output_rate() >= 8_000 {
            audio.output_rate()
        } else {
            44_100
        };
        assert_eq!(read_u32(&m, fmt_out + 4).unwrap(), expected_rate);
        assert_eq!(read_u32(&m, fmt_out + 8).unwrap(), expected_rate * 4);

        // Create stream: PCM16 stereo 44100, 20ms * 3 = 60ms buffer.
        let create = base + 0x300;
        let fmt = base + 0x400;
        let mut wfx = [0u8; 16];
        wfx[0..2].copy_from_slice(&1u16.to_le_bytes());
        wfx[2..4].copy_from_slice(&2u16.to_le_bytes());
        wfx[4..8].copy_from_slice(&44100u32.to_le_bytes());
        wfx[8..12].copy_from_slice(&176400u32.to_le_bytes());
        wfx[12..14].copy_from_slice(&4u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&16u16.to_le_bytes());
        m.write(fmt, &wfx).unwrap();
        write_u32(&mut m, create + 16, 0).unwrap(); // flow
        write_u32(&mut m, create + 20, 0).unwrap(); // shared
        write_u32(&mut m, create + 24, EVENT_CALLBACK).unwrap();
        write_u64(&mut m, create + 32, 600_000).unwrap(); // 60ms
        write_u64(&mut m, create + 40, 200_000).unwrap(); // 20ms
        write_u64(&mut m, create + 48, fmt).unwrap();
        let channels = base + 0x480;
        let stream_out = base + 0x488;
        write_u64(&mut m, create + 64, channels).unwrap();
        write_u64(&mut m, create + 72, stream_out).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 4, create, 0).unwrap(),
            AudioCall::Ready(0)
        );
        assert_eq!(read_u32(&m, create + 56).unwrap(), 0);
        assert_eq!(read_u32(&m, channels).unwrap(), 2);
        let id = read_u64(&m, stream_out).unwrap();
        assert_ne!(id, 0);

        // spec: WINE-AUD-3
        let event = 0x1234;
        let set_event = base + 0x4a0;
        write_u64(&mut m, set_event, id).unwrap();
        write_u64(&mut m, set_event + 8, event).unwrap();
        wa.dispatch(&mut m, &mut audio, 25, set_event, 0).unwrap();
        // Start, submit silence, query padding, stop, release.
        let start = base + 0x500;
        write_u64(&mut m, start, id).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 6, start, 1_000).unwrap(),
            AudioCall::Ready(0)
        );

        let timer = base + 0x4c0;
        write_u64(&mut m, timer, id).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 9, timer, 1_000).unwrap(),
            AudioCall::Pending
        );
        assert_eq!(wa.pump_periods(&mut audio, 1_000), [event]);
        let get = base + 0x520;
        write_u64(&mut m, get, id).unwrap();
        write_u32(&mut m, get + 8, 441).unwrap(); // 10ms at 44.1k
        let data_ptr = base + 0x540;
        write_u64(&mut m, get + 16, data_ptr).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 10, get, 2_000).unwrap(),
            AudioCall::Ready(0)
        );
        assert_eq!(read_u32(&m, get + 12).unwrap(), 0);
        let data = read_u64(&m, data_ptr).unwrap();
        assert_ne!(data, 0);

        let release = base + 0x560;
        write_u64(&mut m, release, id).unwrap();
        write_u32(&mut m, release + 8, 441).unwrap();
        write_u32(&mut m, release + 12, 0).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 11, release, 3_000).unwrap(),
            AudioCall::Ready(0)
        );

        let pad = base + 0x580;
        write_u64(&mut m, pad, id).unwrap();
        let pad_out = base + 0x5a0;
        write_u64(&mut m, pad + 16, pad_out).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 20, pad, 4_000).unwrap(),
            AudioCall::Ready(0)
        );
        assert!(read_u32(&m, pad_out).unwrap() > 0);

        let stop = base + 0x5c0;
        write_u64(&mut m, stop, id).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 7, stop, 5_000).unwrap(),
            AudioCall::Ready(0)
        );

        // A late poll coalesces missed periods without shifting the next tick.
        assert!(wa.pump_periods(&mut audio, 20_999).is_empty());
        assert_eq!(wa.pump_periods(&mut audio, 52_000), [event]);
        assert!(wa.pump_periods(&mut audio, 60_999).is_empty());
        assert_eq!(wa.pump_periods(&mut audio, 61_000), [event]);
        assert!(!wa.streams[&id].playing);
        let rel = base + 0x5e0;
        write_u64(&mut m, rel, id).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 5, rel, 62_000).unwrap(),
            AudioCall::Ready(0)
        );
        assert!(wa.streams.is_empty());
        assert!(wa.pump_periods(&mut audio, 81_000).is_empty());
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 9, timer, 81_000).unwrap(),
            AudioCall::Ready(0)
        );
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn main_loop_queues_guest_event_for_signaling() {
        let (mut m, mut audio, mut wa, base) = scratch();
        let args = base;
        let event = 0x7abc_0000_0042u64;
        write_u64(&mut m, args, event).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 2, args, 0).unwrap(),
            AudioCall::Ready(STATUS_SUCCESS)
        );
        assert_eq!(wa.take_signals(), vec![event]);
        assert!(wa.take_signals().is_empty());
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn capture_unix_entries_return_not_implemented() {
        let (mut m, mut audio, mut wa, base) = scratch();
        for code in [12u32, 13, 21] {
            assert_eq!(
                wa.dispatch(&mut m, &mut audio, code, base, 0).unwrap(),
                AudioCall::Ready(STATUS_NOT_IMPLEMENTED),
                "capture entry {code}"
            );
        }
    }

    // spec: EXEC-AMD64-82
    #[test]
    fn create_stream_rejects_overflowing_buffer_sizes() {
        let (mut m, mut audio, mut wa, base) = scratch();
        let create = base;
        let fmt = base + 0x100;
        let mut wfx = [0u8; 16];
        wfx[0..2].copy_from_slice(&1u16.to_le_bytes());
        wfx[2..4].copy_from_slice(&2u16.to_le_bytes());
        wfx[4..8].copy_from_slice(&44100u32.to_le_bytes());
        wfx[8..12].copy_from_slice(&176400u32.to_le_bytes());
        wfx[12..14].copy_from_slice(&4u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&16u16.to_le_bytes());
        m.write(fmt, &wfx).unwrap();
        write_u32(&mut m, create + 16, 0).unwrap();
        write_u32(&mut m, create + 20, 0).unwrap();
        write_u32(&mut m, create + 24, 0).unwrap();
        // Large duration → frame count * align exceeds u32 before allocation.
        write_u64(&mut m, create + 32, 250_000_000_000).unwrap();
        write_u64(&mut m, create + 40, 200_000).unwrap();
        write_u64(&mut m, create + 48, fmt).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 4, create, 0).unwrap(),
            AudioCall::Ready(0)
        );
        assert_eq!(read_u32(&m, create + 56).unwrap(), UNSUPPORTED);
        assert!(wa.streams.is_empty());
    }

    // spec: WINE-AUD-3
    #[test]
    fn event_driven_padding_advances_in_phase_with_period_event() {
        let (mut m, mut audio, mut wa, base) = scratch();
        let create = base;
        let fmt = base + 0x100;
        let mut wfx = [0u8; 16];
        wfx[0..2].copy_from_slice(&1u16.to_le_bytes());
        wfx[2..4].copy_from_slice(&2u16.to_le_bytes());
        wfx[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        wfx[8..12].copy_from_slice(&192_000u32.to_le_bytes());
        wfx[12..14].copy_from_slice(&4u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&16u16.to_le_bytes());
        m.write(fmt, &wfx).unwrap();
        write_u32(&mut m, create + 16, 0).unwrap();
        write_u32(&mut m, create + 20, 0).unwrap();
        write_u32(&mut m, create + 24, EVENT_CALLBACK).unwrap();
        write_u64(&mut m, create + 32, 600_000).unwrap();
        write_u64(&mut m, create + 40, 200_000).unwrap();
        write_u64(&mut m, create + 48, fmt).unwrap();
        let stream_out = base + 0x180;
        write_u64(&mut m, create + 72, stream_out).unwrap();
        wa.dispatch(&mut m, &mut audio, 4, create, 0).unwrap();
        let id = read_u64(&m, stream_out).unwrap();

        let event = 0x5678u64;
        let set_event = base + 0x200;
        write_u64(&mut m, set_event, id).unwrap();
        write_u64(&mut m, set_event + 8, event).unwrap();
        wa.dispatch(&mut m, &mut audio, 25, set_event, 0).unwrap();

        let start = base + 0x220;
        write_u64(&mut m, start, id).unwrap();
        wa.dispatch(&mut m, &mut audio, 6, start, 0).unwrap();

        let timer = base + 0x240;
        write_u64(&mut m, timer, id).unwrap();
        assert_eq!(
            wa.dispatch(&mut m, &mut audio, 9, timer, 0).unwrap(),
            AudioCall::Pending
        );
        // Consume the initial timer tick at t=0; next period is at t=20_000us.
        assert_eq!(wa.pump_periods(&mut audio, 0), [event]);

        // Fill the entire 2880-frame buffer.
        let get = base + 0x260;
        let data_ptr = base + 0x280;
        write_u64(&mut m, get, id).unwrap();
        write_u32(&mut m, get + 8, 2880).unwrap();
        write_u64(&mut m, get + 16, data_ptr).unwrap();
        wa.dispatch(&mut m, &mut audio, 10, get, 1_000).unwrap();
        let rel = base + 0x2a0;
        write_u64(&mut m, rel, id).unwrap();
        write_u32(&mut m, rel + 8, 2880).unwrap();
        write_u32(&mut m, rel + 12, 0).unwrap();
        wa.dispatch(&mut m, &mut audio, 11, rel, 1_000).unwrap();

        // Open a device reader and pull 512 frames mid-period before t=20_000us.
        let mut reader = audio.stream().device_reader(48_000, 2).unwrap();
        let mut scratch_pcm = vec![0.0f32; 512 * 2];
        reader.read_with_clock(&mut scratch_pcm, 0, None);

        // Before the period tick, GetCurrentPadding stays in phase (2880).
        let pad = base + 0x2c0;
        let pad_out = base + 0x2e0;
        write_u64(&mut m, pad, id).unwrap();
        write_u64(&mut m, pad + 16, pad_out).unwrap();
        wa.dispatch(&mut m, &mut audio, 20, pad, 10_000).unwrap();
        assert_eq!(read_u32(&m, pad_out).unwrap(), 2880);

        // At the period tick, the event fires and padding steps down together.
        assert_eq!(wa.pump_periods(&mut audio, 20_000), [event]);
        wa.dispatch(&mut m, &mut audio, 20, pad, 20_000).unwrap();
        assert!(read_u32(&m, pad_out).unwrap() < 2880);
    }
}
