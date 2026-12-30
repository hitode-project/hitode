//! File playback through the shared DirectShow ABI, decoder, mixer and video layers.
//! Guest COM pointers identify faces. Each graph owns one timeline and event queue.

use super::*;
use crate::win64::wine_nt::Nt;
use adv_device::media::Decoder;
use adv_device::mixer::PcmBlock;
use adv_device::surface::{BlitRect, VideoLayer};
use adv_os::com::{IUNKNOWN, Iid};
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::Duration;

const POINTER: u64 = 0x8000_4003;
const NO_INTERFACE: u64 = 0x8000_4002;
const NOT_IMPL: u64 = 0x8000_4001;
const ABORT: u64 = 0x8000_4004;
const UNSUPPORTED: u64 = 0x8004_0265;
const WRONG_STATE: u64 = 0x8004_0227;
const COMPLETE: u32 = 1;
const ERROR_ABORT: u32 = 3;

pub(super) struct SampleSink {
    refs: u32,
    video: bool,
    #[cfg(all(feature = "gpu", feature = "media"))]
    output: Option<adv_device::media::RawVideoOutput>,
    owner: u64,
    format: (u32, u32),
    destination: Option<BlitRect>,
    master_volume: f32,
    muted: bool,
    channel_volumes: Vec<f32>,
    audio_anchor_us: Option<u64>,
    audio_frames: u64,
    audio_last_100ns: Option<i64>,
    shutdown: bool,
}

pub(super) struct AudioVolumeObj {
    refs: u32,
    sink_id: u64,
    simple: bool,
}

impl Fronts {
    pub(in crate::win64) fn active_sample_sink(
        &self,
        video: bool,
    ) -> Option<(u64, u64, (u32, u32))> {
        self.sinks
            .iter()
            .filter(|(_, sink)| sink.video == video && !sink.shutdown)
            .max_by_key(|(id, _)| *id)
            .map(|(&id, sink)| (id, sink.owner, sink.format))
    }

    pub(in crate::win64) fn sample_sink_format(&self, id: u64) -> Option<(u32, u32)> {
        self.sinks.get(&id).map(|sink| sink.format)
    }

    pub(in crate::win64) fn set_sample_sink_window(&mut self, id: u64, owner: u64) {
        if let Some(sink) = self.sinks.get_mut(&id)
            && owner != 0
        {
            sink.owner = owner;
        }
    }

    pub(in crate::win64) fn set_sample_sink_destination(
        &mut self,
        id: u64,
        destination: Option<BlitRect>,
    ) {
        if let Some(sink) = self.sinks.get_mut(&id) {
            sink.destination = destination;
        }
    }

    pub(in crate::win64) fn create_audio_volume(
        &mut self,
        m: &mut GuestAddressSpace,
        sink_id: u64,
        simple: bool,
    ) -> Result<u64, String> {
        use FrontCall::MfAudioVol;
        let slots: &[FrontCall] = if simple {
            &[
                MfAudioVol("QueryInterface"),
                MfAudioVol("AddRef"),
                MfAudioVol("Release"),
                MfAudioVol("SetMasterVolume"),
                MfAudioVol("GetMasterVolume"),
                MfAudioVol("SetMute"),
                MfAudioVol("GetMute"),
            ]
        } else {
            &[
                MfAudioVol("QueryInterface"),
                MfAudioVol("AddRef"),
                MfAudioVol("Release"),
                MfAudioVol("GetChannelCount"),
                MfAudioVol("SetChannelVolume"),
                MfAudioVol("GetChannelVolume"),
                MfAudioVol("SetAllVolumes"),
                MfAudioVol("GetAllVolumes"),
            ]
        };
        let id = self.create_object(m, 0x4d56, slots)?;
        self.mf_audio_vols.insert(
            id,
            AudioVolumeObj {
                refs: 1,
                sink_id,
                simple,
            },
        );
        Ok(id)
    }

    pub(in crate::win64) fn audio_volume_call(
        &mut self,
        m: &mut GuestAddressSpace,
        method: &str,
        a: &[u64; 8],
        xmm1: f32,
        xmm2: f32,
    ) -> Result<u64, String> {
        const INVALID_ARG: u64 = 0x8007_0057;
        const STREAM_VOL_IID: Iid = [
            0xdb, 0xbb, 0xb1, 0x76, 0xc8, 0x4e, 0x36, 0x4f, 0xb1, 0x06, 0x70, 0xa9, 0x31, 0x6d,
            0xf5, 0x93,
        ];
        const SIMPLE_VOL_IID: Iid = [
            0x13, 0xdf, 0x9e, 0x08, 0x71, 0xcf, 0x38, 0x43, 0x8d, 0x13, 0x9e, 0x56, 0x9d, 0xbd,
            0xc3, 0x19,
        ];
        let id = a[0];
        let Some(obj) = self.mf_audio_vols.get_mut(&id) else {
            return Ok(WRONG_STATE);
        };
        match method {
            "QueryInterface" => {
                let mut iid = [0; 16];
                if put(m, a[2], &[0; 8]) != 0 || m.read(a[1], &mut iid).is_err() {
                    return Ok(POINTER);
                }
                let expected = if obj.simple {
                    SIMPLE_VOL_IID
                } else {
                    STREAM_VOL_IID
                };
                if iid != IUNKNOWN && iid != expected {
                    return Ok(NO_INTERFACE);
                }
                obj.refs += 1;
                Ok(put(m, a[2], &id.to_le_bytes()))
            }
            "AddRef" => {
                obj.refs += 1;
                Ok(obj.refs.into())
            }
            "Release" => {
                obj.refs = obj.refs.saturating_sub(1);
                let rem = obj.refs;
                if rem == 0 {
                    self.mf_audio_vols.remove(&id);
                }
                Ok(rem.into())
            }
            _ => {
                let sink_id = obj.sink_id;
                let Some(sink) = self.sinks.get_mut(&sink_id) else {
                    return Ok(WRONG_STATE);
                };
                match method {
                    "GetChannelCount" => {
                        let count = sink.channel_volumes.len().max(1) as u32;
                        Ok(put(m, a[1], &count.to_le_bytes()))
                    }
                    "SetChannelVolume" => {
                        let idx = a[1] as u32 as usize;
                        if idx >= sink.channel_volumes.len() || !xmm2.is_finite() || xmm2 < 0.0 {
                            return Ok(INVALID_ARG);
                        }
                        sink.channel_volumes[idx] = xmm2;
                        Ok(0)
                    }
                    "GetChannelVolume" => {
                        let idx = a[1] as u32 as usize;
                        let Some(&level) = sink.channel_volumes.get(idx) else {
                            return Ok(INVALID_ARG);
                        };
                        Ok(put(m, a[2], &level.to_le_bytes()))
                    }
                    "SetAllVolumes" => {
                        let count = a[1] as u32 as usize;
                        if count != sink.channel_volumes.len() {
                            return Ok(INVALID_ARG);
                        }
                        if a[2] == 0 {
                            return Ok(POINTER);
                        }
                        let mut raw = vec![0u8; count * 4];
                        if m.read(a[2], &mut raw).is_err() {
                            return Ok(POINTER);
                        }
                        let vals: Vec<f32> = raw
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|b| f32::from_le_bytes(*b))
                            .collect();
                        if vals.iter().any(|v| !v.is_finite() || *v < 0.0) {
                            return Ok(INVALID_ARG);
                        }
                        sink.channel_volumes = vals;
                        Ok(0)
                    }
                    "GetAllVolumes" => {
                        let count = a[1] as u32 as usize;
                        if count != sink.channel_volumes.len() {
                            return Ok(INVALID_ARG);
                        }
                        let mut raw = Vec::with_capacity(count * 4);
                        for v in &sink.channel_volumes {
                            raw.extend_from_slice(&v.to_le_bytes());
                        }
                        Ok(put(m, a[2], &raw))
                    }
                    "SetMasterVolume" => {
                        if !xmm1.is_finite() || !(0.0..=1.0).contains(&xmm1) {
                            return Ok(INVALID_ARG);
                        }
                        sink.master_volume = xmm1;
                        Ok(0)
                    }
                    "GetMasterVolume" => Ok(put(m, a[1], &sink.master_volume.to_le_bytes())),
                    "SetMute" => {
                        sink.muted = (a[1] as i32) != 0;
                        Ok(0)
                    }
                    "GetMute" => Ok(put(m, a[1], &i32::from(sink.muted).to_le_bytes())),
                    _ => Ok(NOT_IMPL),
                }
            }
        }
    }

    pub(in crate::win64) fn sample_sink(
        &mut self,
        m: &mut GuestAddressSpace,
        video: bool,
        owner: u64,
        format: (u32, u32),
    ) -> Result<u64, String> {
        use FrontCall::{MfCallback, ReturnZero};
        let id = self.create_object(
            m,
            0x4d46,
            &[
                MfCallback("QueryInterface"),
                MfCallback("AddRef"),
                MfCallback("Release"),
                MfCallback("OnClockStart"),
                MfCallback("OnClockStop"),
                MfCallback("OnClockPause"),
                MfCallback("OnClockRestart"),
                ReturnZero,
                ReturnZero,
                MfCallback("OnProcessSample"),
                MfCallback("OnShutdown"),
            ],
        )?;
        let channel_volumes = if video {
            Vec::new()
        } else {
            vec![1.0; (format.0 as usize).clamp(1, 8)]
        };
        self.sinks.insert(
            id,
            SampleSink {
                refs: 1,
                video,
                #[cfg(all(feature = "gpu", feature = "media"))]
                output: None,
                owner,
                format,
                destination: None,
                master_volume: 1.0,
                muted: false,
                channel_volumes,
                audio_anchor_us: None,
                audio_frames: 0,
                audio_last_100ns: None,
                shutdown: false,
            },
        );
        Ok(id)
    }

    pub(in crate::win64) fn sample_callback(
        &mut self,
        m: &mut GuestAddressSpace,
        method: &str,
        a: &[u64; 8],
        now: u64,
    ) -> Result<u64, String> {
        let id = a[0];
        let Some(sink) = self.sinks.get_mut(&id) else {
            return Ok(WRONG_STATE);
        };
        match method {
            "QueryInterface" => {
                const CLOCK: Iid = [
                    0x82, 0x6e, 0x69, 0xf6, 0xf7, 0x74, 0x3d, 0x4f, 0xa1, 0x78, 0x8a, 0x5e, 0x09,
                    0xc3, 0x65, 0x9f,
                ];
                const CALLBACK: Iid = [
                    0xbf, 0x80, 0x7b, 0x8c, 0x42, 0xee, 0x59, 0x4b, 0xb1, 0xdf, 0x55, 0x66, 0x8e,
                    0x1b, 0xdc, 0xa8,
                ];
                let mut iid = [0; 16];
                if put(m, a[2], &[0; 8]) != 0 || m.read(a[1], &mut iid).is_err() {
                    return Ok(POINTER);
                }
                if ![IUNKNOWN, CLOCK, CALLBACK].contains(&iid) {
                    return Ok(NO_INTERFACE);
                }
                sink.refs += 1;
                Ok(put(m, a[2], &id.to_le_bytes()))
            }
            "AddRef" => {
                sink.refs += 1;
                Ok(sink.refs.into())
            }
            "Release" | "OnShutdown" => {
                if method == "Release" {
                    sink.refs -= 1;
                    if sink.refs != 0 {
                        return Ok(sink.refs.into());
                    }
                }
                if !sink.shutdown {
                    sink.shutdown = true;
                    if sink.video {
                        #[cfg(all(feature = "gpu", feature = "media"))]
                        drop(sink.output.take());
                        self.presented = self.store.set_video_layer(id, None, &guest_memory(m))?;
                    } else {
                        self.audio_out.end_pcm(id);
                    }
                }
                if sink.refs == 0 {
                    self.sinks.remove(&id);
                }
                Ok(0)
            }
            "OnClockStart" | "OnClockRestart" => {
                sink.audio_anchor_us = None;
                sink.audio_frames = 0;
                sink.audio_last_100ns = None;
                if !sink.video {
                    self.audio_out.pause_pcm(id, false, now);
                }
                Ok(0)
            }
            "OnClockPause" => {
                if !sink.video {
                    self.audio_out.pause_pcm(id, true, now);
                }
                Ok(0)
            }
            "OnClockStop" => {
                sink.audio_anchor_us = None;
                sink.audio_frames = 0;
                sink.audio_last_100ns = None;
                if !sink.video {
                    self.audio_out.end_pcm(id);
                }
                Ok(0)
            }
            "OnProcessSample" if !sink.shutdown => {
                let len = a[6] as u32 as usize;
                let (x, y) = sink.format;
                if len == 0 || len > 128 * 1024 * 1024 || x == 0 || y == 0 {
                    return Ok(UNSUPPORTED);
                }
                if sink.video {
                    if x.checked_mul(4).and_then(|pitch| pitch.checked_mul(y)) != Some(len as u32) {
                        return Ok(UNSUPPORTED);
                    }
                } else if x > 8 || !len.is_multiple_of(2 * x as usize) {
                    return Ok(UNSUPPORTED);
                }
                let mut buf = vec![0; len];
                if m.read(a[5], &mut buf).is_err() {
                    return Ok(POINTER);
                }
                if sink.video {
                    let pitch = x * 4;
                    let (w, h) = self
                        .windows
                        .get(&sink.owner)
                        .map(|window| {
                            let (_, _, w, h) = window.client_rect_screen();
                            (w, h)
                        })
                        .unwrap_or((x, y));
                    // Native composition only consumes picture-backed video layers.
                    let frame = {
                        #[cfg(all(feature = "gpu", feature = "media"))]
                        if self.native_present {
                            let output = sink.output.get_or_insert_with(Default::default);
                            let pts = (a[3] as i64).max(0) as u64 / 10;
                            match output.push_bgra_slice(pts, x, y, &buf) {
                                Ok(frame) => frame.into_surface(),
                                // Keep the last picture while all four leases are busy.
                                Err(adv_device::media::Error::Decode(e))
                                    if e.contains("exhausted") =>
                                {
                                    return Ok(0);
                                }
                                Err(_) => return Ok(UNSUPPORTED),
                            }
                        } else {
                            adv_device::surface::VideoFrame::from_bgra(x, y, pitch, buf.into())
                        }
                        #[cfg(not(all(feature = "gpu", feature = "media")))]
                        adv_device::surface::VideoFrame::from_bgra(x, y, pitch, buf.into())
                    };
                    let layer = VideoLayer {
                        frame,
                        source: Rect {
                            x: 0,
                            y: 0,
                            w: x,
                            h: y,
                        },
                        canvas: (w, h),
                        clip: Rect { x: 0, y: 0, w, h },
                        destination: sink.destination.unwrap_or(BlitRect { x: 0, y: 0, w, h }),
                        visible: true,
                        background: None,
                        hide_cursor: false,
                    };
                    self.presented =
                        self.store
                            .set_video_layer(id, Some(layer), &guest_memory(m))?;
                } else {
                    let channels = x as usize;
                    let frames = (len / (2 * channels)) as u64;
                    let master = if sink.muted { 0.0 } else { sink.master_volume };
                    let samples = buf
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            let ch_gain = sink
                                .channel_volumes
                                .get(i % channels)
                                .copied()
                                .unwrap_or(1.0);
                            (f32::from(i16::from_le_bytes(*v)) / 32768.) * master * ch_gain
                        })
                        .collect();
                    self.audio_out.sync_clock(now);
                    let sample_time_100ns = a[3] as i64;
                    let jumped = sink.audio_last_100ns.is_some_and(|prev| {
                        sample_time_100ns < prev
                            || sample_time_100ns.saturating_sub(prev) > 5_000_000
                    });
                    let anchor = match sink.audio_anchor_us {
                        Some(anchor) if !jumped => {
                            let expected = anchor + (sink.audio_frames * 1_000_000) / u64::from(y);
                            if expected.saturating_add(250_000) < now {
                                let fresh = now.saturating_add(40_000);
                                sink.audio_anchor_us = Some(fresh);
                                sink.audio_frames = 0;
                                fresh
                            } else {
                                anchor
                            }
                        }
                        _ => {
                            let fresh = now.saturating_add(40_000);
                            sink.audio_anchor_us = Some(fresh);
                            sink.audio_frames = 0;
                            fresh
                        }
                    };
                    let pts_us = anchor + (sink.audio_frames * 1_000_000) / u64::from(y);
                    sink.audio_frames = sink.audio_frames.saturating_add(frames);
                    sink.audio_last_100ns = Some(sample_time_100ns);
                    let _ = self.audio_out.push_pcm(PcmBlock {
                        stream_id: id,
                        guest_pts_us: pts_us,
                        sample_rate: y,
                        channels: x as u16,
                        samples,
                    });
                }
                Ok(0)
            }
            _ => Ok(WRONG_STATE),
        }
    }
}

struct Interface {
    ids: &'static [Iid],
    slots: Vec<FrontCall>,
}

fn interfaces() -> &'static [Interface] {
    static TABLE: OnceLock<Vec<Interface>> = OnceLock::new();
    TABLE.get_or_init(|| {
        adv_dx::dshow::playback_interfaces()
            .map(|(ids, methods)| {
                let mut slots = Vec::new();
                for (name, slot) in methods {
                    let i = usize::from(slot);
                    if slots.len() <= i {
                        slots.resize(i + 1, FrontCall::Graph("Unsupported"));
                    }
                    slots[i] = FrontCall::Graph(name);
                }
                Interface { ids, slots }
            })
            .collect()
    })
}

pub(in crate::win64) fn graph_calls() -> impl Iterator<Item = FrontCall> {
    let mut seen = HashSet::new();
    interfaces()
        .iter()
        .flat_map(|face| face.slots.iter().copied())
        .filter(move |call| seen.insert(*call))
}

fn face_id(m: &GuestAddressSpace, ptr: u64) -> Option<usize> {
    let mut iid = [0; 16];
    m.read(ptr, &mut iid).ok()?;
    if iid == IUNKNOWN {
        return Some(0);
    }
    interfaces().iter().position(|i| i.ids.contains(&iid))
}

#[derive(Default)]
pub(super) struct Graph {
    faces: HashMap<usize, u64>,
    refs: u32,
    decoder: Option<Decoder>,
    state: u32,
    start: Option<Instant>,
    position: u64,
    next_poll: u64,
    completion: Option<u32>,
    queued: bool,
    event: Option<u64>,
    notify: [u64; 3],
    disabled: bool,
    owner: u64,
    destination: Option<BlitRect>,
    hidden: bool,
    audio: VecDeque<PcmBlock>,
    volume: i32,
    end_us: u64,
    eos: bool,
}

fn put(m: &mut GuestAddressSpace, ptr: u64, bytes: &[u8]) -> u64 {
    if ptr == 0 || m.write(ptr, bytes).is_err() {
        POINTER
    } else {
        0
    }
}

impl Graph {
    fn position_us(&self) -> u64 {
        self.position
            .saturating_add(self.start.map_or(0, |t| t.elapsed().as_micros() as u64))
    }

    fn clear_events(&mut self, nt: &mut Nt) {
        self.queued = false;
        if let Some(h) = self.event {
            nt.set_local_event_state(h, false);
        }
    }

    fn reset(&mut self, nt: &mut Nt) {
        self.clear_events(nt);
        self.completion = None;
        self.audio.clear();
        self.end_us = 0;
        self.next_poll = 0;
        self.eos = false;
        self.position = 0;
        self.start = None;
        self.state = 0;
    }
}

impl Fronts {
    fn graph_id(&self, object: u64) -> Option<u64> {
        self.graphs
            .iter()
            .find_map(|(&id, g)| g.faces.values().any(|&v| v == object).then_some(id))
    }

    pub(super) fn create_graph(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        if put(m, a[4], &[0; 8]) != 0 {
            return Ok(POINTER);
        }
        let mut cls = [0; 16];
        if m.read(a[0], &mut cls).is_err() {
            return Ok(POINTER);
        }
        if !adv_dx::dshow::is_filter_graph(&cls) {
            return Ok(0x8004_0154);
        }
        if a[1] != 0 {
            return Ok(0x8004_0110);
        }
        let Some(face) = face_id(m, a[3]) else {
            return Ok(NO_INTERFACE);
        };
        let obj = self.create_object(m, 0xd510, &interfaces()[face].slots)?;
        self.graphs.insert(
            obj,
            Graph {
                faces: HashMap::from([(face, obj)]),
                refs: 1,
                ..Default::default()
            },
        );
        write_u64(m, a[4], obj)?;
        Ok(0)
    }

    pub(in crate::win64) fn poll_media_event(
        &mut self,
        m: &mut GuestAddressSpace,
        nt: &mut Nt,
        method: &str,
        a: &[u64; 8],
        expired: bool,
    ) -> Option<u64> {
        let Some(id) = self.graph_id(a[0]) else {
            return Some(ABORT);
        };
        let g = self.graphs.get_mut(&id)?;
        let event = method == "GetEvent";
        let output = if event { a[1] } else { a[2] };
        if output == 0 || (event && (a[2] == 0 || a[3] == 0)) {
            return Some(POINTER);
        }
        let code = g.completion.filter(|_| !event || g.queued);
        // WaitForCompletion cannot block a stopped graph. GetEvent may
        // wait for a future event even before the graph starts.
        if code.is_none() && !expired && (event || g.state == 2) {
            return None;
        }
        let status = put(m, output, &code.unwrap_or(0).to_le_bytes());
        if status != 0 {
            return Some(status);
        }
        if event {
            let p1 = if code == Some(ERROR_ABORT) {
                0x8000_4005u32 as i32 as u64
            } else {
                0
            };
            if put(m, a[2], &p1.to_le_bytes()) != 0 || put(m, a[3], &[0; 8]) != 0 {
                return Some(POINTER);
            }
            g.clear_events(nt);
        }
        Some(if code.is_some() { 0 } else { ABORT })
    }

    pub(in crate::win64) fn graph_call(
        &mut self,
        m: &mut GuestAddressSpace,
        nt: &mut Nt,
        method: &str,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(id) = self.graph_id(a[0]) else {
            return Ok(WRONG_STATE);
        };
        if method == "QueryInterface" {
            if put(m, a[2], &[0; 8]) != 0 {
                return Ok(POINTER);
            }
            let Some(face) = face_id(m, a[1]) else {
                return Ok(NO_INTERFACE);
            };
            let obj = if let Some(&obj) = self.graphs[&id].faces.get(&face) {
                obj
            } else {
                let obj = self.create_object(m, 0xd510, &interfaces()[face].slots)?;
                self.graphs.get_mut(&id).unwrap().faces.insert(face, obj);
                obj
            };
            write_u64(m, a[2], obj)?;
            self.graphs.get_mut(&id).unwrap().refs += 1;
            return Ok(0);
        }
        let g = self.graphs.get_mut(&id).unwrap();
        let duration = g.decoder.as_ref().map_or(0, |d| d.info().duration_us);
        let size = g
            .decoder
            .as_ref()
            .and_then(|d| d.info().video.as_ref())
            .map(|v| (v.width, v.height));
        let now = nt.started.elapsed().as_micros() as u64;
        let hr = match method {
            "AddRef" => {
                g.refs += 1;
                u64::from(g.refs)
            }
            "Release" => {
                g.refs -= 1;
                if g.refs != 0 {
                    return Ok(u64::from(g.refs));
                }
                if let Some(event) = g.event {
                    nt.release_media_event(event);
                }
                self.graphs.remove(&id);
                self.audio_out.remove_pcm(id);
                self.presented = self.store.set_video_layer(id, None, &guest_memory(m))?;
                0
            }
            "RenderFile" => {
                if g.state != 0 {
                    return Ok(WRONG_STATE);
                }
                let Some(path) = crate::win64::wine::message_string(m, a[1], true) else {
                    return Ok(POINTER);
                };
                let Some(file) = nt.open_media(&path) else {
                    return Ok(0x8004_0216);
                };
                let Ok(mut decoder) = Decoder::open_reader(file) else {
                    return Ok(UNSUPPORTED);
                };
                if decoder.set_cpu_only(true, None).is_err() {
                    return Ok(UNSUPPORTED);
                }
                g.reset(nt);
                g.decoder = Some(decoder);
                0
            }
            "Run" => {
                if g.decoder.is_none() {
                    return Ok(WRONG_STATE);
                }
                if g.start.is_none() {
                    if g.completion.is_some() {
                        if g.decoder.as_mut().unwrap().request_seek(0).is_err() {
                            return Ok(WRONG_STATE);
                        }
                        g.reset(nt);
                    }
                    g.start = Some(Instant::now());
                    g.state = 2;
                    self.audio_out.pause_pcm(id, false, now);
                }
                0
            }
            "Pause" => {
                g.position = g.position_us();
                g.start = None;
                g.state = 1;
                self.audio_out.pause_pcm(id, true, now);
                0
            }
            "Stop" | "StopWhenReady" => {
                if let Some(d) = &mut g.decoder {
                    let _ = d.request_seek(0);
                }
                g.reset(nt);
                self.audio_out.remove_pcm(id);
                self.presented = self.store.set_video_layer(id, None, &guest_memory(m))?;
                0
            }
            "GetState" => put(m, a[2], &g.state.to_le_bytes()),
            "GetEventHandle" => {
                if g.event.is_none() {
                    g.event = nt.media_event(g.queued);
                }
                let Some(event) = g.event else {
                    return Ok(0x8007_000e);
                };
                put(m, a[1], &event.to_le_bytes())
            }
            "SetNotifyWindow" => {
                g.notify = [a[1], a[2], a[3]];
                0
            }
            "SetNotifyFlags" if a[1] <= 1 => {
                g.disabled = a[1] != 0;
                if g.disabled {
                    g.clear_events(nt);
                }
                0
            }
            "GetNotifyFlags" => put(m, a[1], &u32::from(g.disabled).to_le_bytes()),
            "FreeEventParams" | "SetDefaultSyncSource" => 0,
            "GetDuration" | "GetStopPosition" => {
                put(m, a[1], &duration.saturating_mul(10).to_le_bytes())
            }
            "GetCurrentPosition" => put(m, a[1], &g.position_us().saturating_mul(10).to_le_bytes()),
            "get_Duration" | "get_StopTime" => put(m, a[1], &(duration as f64 / 1e6).to_le_bytes()),
            "get_CurrentPosition" => put(m, a[1], &(g.position_us() as f64 / 1e6).to_le_bytes()),
            "SetPositions" if a[2] & 3 == 1 && a[4] & 3 == 0 => {
                let pos = read_u64(m, a[1])? / 10;
                if !g
                    .decoder
                    .as_mut()
                    .is_some_and(|d| d.request_seek(pos).is_ok())
                {
                    return Ok(WRONG_STATE);
                }
                let state = g.state;
                g.reset(nt);
                g.position = pos;
                g.state = state;
                g.start = (state == 2).then(Instant::now);
                self.audio_out.flush_pcm(id);
                0
            }
            "put_Owner" => {
                g.owner = a[1];
                0
            }
            "get_Owner" => put(m, a[1], &g.owner.to_le_bytes()),
            "put_Visible" => {
                g.hidden = a[1] == 0;
                if g.hidden {
                    self.presented = self.store.set_video_layer(id, None, &guest_memory(m))?;
                }
                0
            }
            "SetWindowPosition" | "SetDestinationPosition"
                if (a[3] as i32) > 0 && (a[4] as i32) > 0 =>
            {
                g.destination = Some(BlitRect {
                    x: a[1] as i32 as i64,
                    y: a[2] as i32 as i64,
                    w: a[3] as u32,
                    h: a[4] as u32,
                });
                0
            }
            "GetVideoSize" | "get_VideoWidth" | "get_VideoHeight" => {
                let Some((w, h)) = size else {
                    return Ok(WRONG_STATE);
                };
                let first = if method == "get_VideoHeight" { h } else { w };
                let hr = put(m, a[1], &first.to_le_bytes());
                if hr == 0 && method == "GetVideoSize" {
                    put(m, a[2], &h.to_le_bytes())
                } else {
                    hr
                }
            }
            "put_Volume" if (-10000..=0).contains(&(a[1] as i32)) => {
                g.volume = a[1] as i32;
                0
            }
            "get_Volume" => put(m, a[1], &g.volume.to_le_bytes()),
            _ => NOT_IMPL,
        };
        Ok(hr)
    }

    pub(in crate::win64) fn pump_media(
        &mut self,
        m: &mut GuestAddressSpace,
        nt: &mut Nt,
        elapsed: Duration,
    ) {
        if self.graphs.is_empty() {
            return;
        }
        let now = elapsed.as_micros() as u64;
        for (&id, g) in &mut self.graphs {
            if g.start.is_none() || now < g.next_poll {
                continue;
            }
            g.next_poll = now + 1000;
            self.audio_out.sync_clock(now);
            let pos = g.position_us();
            let mut error = false;
            if !g.eos && g.audio.is_empty() {
                let decoder = g.decoder.as_mut().unwrap();
                match decoder.poll_frame(pos) {
                    Ok(Some(update)) => {
                        g.eos = update.ended;
                        if let Some(video) = update.video
                            && !g.hidden
                        {
                            let frame = video.into_surface();
                            let source = Rect {
                                x: 0,
                                y: 0,
                                w: frame.width,
                                h: frame.height,
                            };
                            let (w, h) = self
                                .windows
                                .get(&g.owner)
                                .or_else(|| self.windows.get(&self.presented_window))
                                .map(|window| {
                                    let (_, _, w, h) = window.client_rect_screen();
                                    (w, h)
                                })
                                .unwrap_or((frame.width, frame.height));
                            let layer = VideoLayer {
                                frame,
                                source,
                                canvas: (w, h),
                                clip: Rect { x: 0, y: 0, w, h },
                                destination: g.destination.unwrap_or(BlitRect { x: 0, y: 0, w, h }),
                                visible: true,
                                background: None,
                                hide_cursor: false,
                            };
                            match self
                                .store
                                .set_video_layer(id, Some(layer), &guest_memory(m))
                            {
                                Ok(serial) => self.presented = serial,
                                Err(_) => error = true,
                            }
                        }
                        for mut a in update.audio {
                            if a.samples.is_empty() {
                                continue;
                            }
                            if a.channels == 0
                                || a.channels > 8
                                || a.sample_rate == 0
                                || !a.samples.len().is_multiple_of(usize::from(a.channels))
                            {
                                error = true;
                                break;
                            }
                            let gain = if g.volume == -10000 {
                                0.0
                            } else {
                                10f32.powf(g.volume as f32 / 2000.0)
                            };
                            if gain != 1.0 {
                                for sample in &mut a.samples {
                                    *sample *= gain;
                                }
                            }
                            g.end_us = g.end_us.max(a.pts_us.saturating_add(
                                a.samples.len() as u64 * 1_000_000
                                    / (u64::from(a.channels) * u64::from(a.sample_rate)).max(1),
                            ));
                            g.audio.push_back(PcmBlock {
                                stream_id: id,
                                guest_pts_us: now.saturating_add(a.pts_us).saturating_sub(pos),
                                sample_rate: a.sample_rate,
                                channels: a.channels,
                                samples: a.samples,
                            });
                        }
                        if g.eos {
                            g.end_us = g.end_us.max(decoder.info().duration_us);
                        }
                    }
                    Err(_) => error = true,
                    Ok(None) => {}
                }
            }
            while let Some(block) = g.audio.pop_front() {
                if let Err(block) = self.audio_out.push_pcm(block) {
                    g.audio.push_front(block);
                    break;
                }
            }
            if !(error || g.eos && g.audio.is_empty() && pos >= g.end_us) {
                continue;
            }
            self.audio_out.end_pcm(id);
            let code = if error { ERROR_ABORT } else { COMPLETE };
            g.position = pos;
            g.start = None;
            g.completion = Some(code);
            if !g.disabled {
                g.queued = true;
                if let Some(h) = g.event {
                    nt.set_local_event_state(h, true);
                }
                let [hwnd, message, instance] = g.notify;
                if let Some(window) = self.windows.get(&hwnd) {
                    self.user
                        .post_message(window.owner_tid, hwnd, message as u32, 0, instance);
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{args, fronts};
    use super::*;
    pub(in crate::win64) const FILTER_GRAPH: [u8; 16] = [
        0xb3, 0xeb, 0x36, 0xe4, 0x4f, 0x52, 0xce, 0x11, 0x9f, 0x53, 0, 0x20, 0xaf, 0xb, 0xa7, 0x70,
    ];

    // spec: MEDIA-VIDEO-4 MEDIA-VIDEO-7 DEV-FRAME-15
    #[cfg(all(
        feature = "gpu",
        feature = "media",
        any(target_vendor = "apple", target_os = "android")
    ))]
    #[test]
    fn native_sample_sink_publishes_pictures_and_retires_the_layer() {
        let (mut m, mut f) = fronts();
        f.set_native_present(true);
        let p = 0x20000;
        map_write(&mut m, p, PAGE).unwrap();
        let id = f.sample_sink(&mut m, true, 0, (32, 32)).unwrap();
        for value in [80, 160] {
            m.write(p, &[value; 4096]).unwrap();
            let a = args(&[id, 0, 0, 0, 0, p, 4096]);
            assert_eq!(
                f.sample_callback(&mut m, "OnProcessSample", &a, 0).unwrap(),
                0
            );
            let layers = f.store.latest_frame().unwrap().video_layers();
            assert_eq!(layers.len(), 1);
            let frame = &layers[0].1.frame;
            assert!(frame.picture.is_some());
            assert_eq!(frame.bgra()[0], value);
        }
        f.sample_callback(&mut m, "OnShutdown", &args(&[id]), 0)
            .unwrap();
        assert!(f.store.latest_frame().unwrap().video_layers().is_empty());
    }

    // spec: EXEC-AMD64-61 DEV-FRAME-15
    #[test]
    fn sample_sinks_present_only_complete_frames_and_release_their_layer() {
        let (mut m, mut f) = fronts();
        let p = 0x20000;
        map_write(&mut m, p, PAGE).unwrap();
        m.write(p, &[10, 20, 30, 255, 40, 50, 60, 255]).unwrap();
        let video = f.sample_sink(&mut m, true, 0, (2, 1)).unwrap();
        let audio = f.sample_sink(&mut m, false, 0, (2, 44100)).unwrap();
        for (id, n, hr) in [
            (video, 4, UNSUPPORTED),
            (video, 8, 0),
            (audio, 3, UNSUPPORTED),
            (audio, 8, 0),
        ] {
            assert_eq!(
                f.sample_callback(&mut m, "OnProcessSample", &args(&[id, 0, 0, 0, 0, p, n]), 0)
                    .unwrap(),
                hr
            );
        }
        let (w, h, frame) = f.read_primary_bgra(&m).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&frame[..3], &[10, 20, 30]);
        for id in [video, audio] {
            assert_eq!(
                f.sample_callback(&mut m, "OnShutdown", &args(&[id]), 0)
                    .unwrap(),
                0
            );
            assert_eq!(
                f.sample_callback(&mut m, "OnProcessSample", &args(&[id, 0, 0, 0, 0, p, 8]), 0)
                    .unwrap(),
                WRONG_STATE
            );
            assert_eq!(
                f.sample_callback(&mut m, "Release", &args(&[id]), 0)
                    .unwrap(),
                0
            );
        }
        assert!(f.sinks.is_empty());
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn sample_sink_audio_advances_pts_continuously_and_applies_volume() {
        let (mut m, mut f) = fronts();
        let p = 0x20000;
        map_write(&mut m, p, PAGE).unwrap();
        let pcm = [1000i16, 2000, 3000, 4000];
        let mut raw = Vec::new();
        for s in pcm {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        m.write(p, &raw).unwrap();
        let audio = f.sample_sink(&mut m, false, 0, (2, 48000)).unwrap();
        let vol = f.create_audio_volume(&mut m, audio, false).unwrap();
        let simple = f.create_audio_volume(&mut m, audio, true).unwrap();
        // Query channel count and adjust volumes.
        assert_eq!(
            f.audio_volume_call(&mut m, "GetChannelCount", &args(&[vol, p + 64]), 0.0, 0.0)
                .unwrap(),
            0
        );
        assert_eq!(read_i32(&m, p + 64).unwrap(), 2);
        assert_eq!(
            f.audio_volume_call(&mut m, "SetChannelVolume", &args(&[vol, 0]), 0.0, 0.5)
                .unwrap(),
            0
        );
        assert_eq!(
            f.audio_volume_call(&mut m, "SetMasterVolume", &args(&[simple]), 0.75, 0.0)
                .unwrap(),
            0
        );
        // Back-to-back burst packets at the same wall-clock `now` advance frame count monotonically.
        for i in 0..3u64 {
            assert_eq!(
                f.sample_callback(
                    &mut m,
                    "OnProcessSample",
                    &args(&[audio, 0, 0, i * 416, 416, p, raw.len() as u64]),
                    100_000,
                )
                .unwrap(),
                0
            );
        }
        assert_eq!(f.sinks[&audio].audio_frames, 6);
        assert_eq!(f.sinks[&audio].master_volume, 0.75);
        assert_eq!(f.sinks[&audio].channel_volumes[0], 0.5);
        assert_eq!(
            f.audio_volume_call(&mut m, "Release", &args(&[vol]), 0.0, 0.0)
                .unwrap(),
            0
        );
        assert_eq!(
            f.audio_volume_call(&mut m, "Release", &args(&[simple]), 0.0, 0.0)
                .unwrap(),
            0
        );
        assert!(f.mf_audio_vols.is_empty());
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn graph_wait_distinguishes_stopped_timeout_and_consumed_event() {
        let (mut m, mut f) = fronts();
        let mut nt = Nt::new(Default::default(), Default::default());
        let p = 0x20000;
        map_write(&mut m, p, PAGE).unwrap();
        m.write(p, &FILTER_GRAPH).unwrap();
        m.write(p + 16, &IUNKNOWN).unwrap();
        assert_eq!(
            f.create_graph(&mut m, &args(&[p, 0, 1, p + 16, p + 32]))
                .unwrap(),
            0
        );
        let id = read_u64(&m, p + 32).unwrap();
        let wait = args(&[id, u32::MAX as u64, p + 40]);
        let event = args(&[id, p + 40, p + 48, p + 56, 50]);
        let completion = "WaitForCompletion";
        assert_eq!(
            f.poll_media_event(&mut m, &mut nt, completion, &wait, false),
            Some(ABORT)
        );
        let g = f.graphs.get_mut(&id).unwrap();
        g.state = 2;
        assert_eq!(
            f.poll_media_event(&mut m, &mut nt, completion, &wait, false),
            None
        );
        assert_eq!(
            f.poll_media_event(&mut m, &mut nt, "GetEvent", &event, true),
            Some(ABORT)
        );
        let g = f.graphs.get_mut(&id).unwrap();
        g.completion = Some(COMPLETE);
        g.queued = true;
        assert_eq!(
            f.poll_media_event(&mut m, &mut nt, "GetEvent", &event, false),
            Some(0)
        );
        assert_eq!(read_i32(&m, p + 40).unwrap(), 1);
        assert_eq!(
            f.poll_media_event(&mut m, &mut nt, "GetEvent", &event, false),
            None
        );
        assert_eq!(
            f.poll_media_event(&mut m, &mut nt, completion, &wait, false),
            Some(0)
        );
        assert_eq!(
            f.graph_call(&mut m, &mut nt, "Release", &args(&[id]))
                .unwrap(),
            0
        );
        assert!(f.graphs.is_empty());
    }

    // spec: EXEC-AMD64-61
    #[cfg(feature = "media")]
    #[test]
    fn movie_presents_decoded_pixels_and_signals_completion() {
        let (mut m, mut f) = fronts();
        let mut nt = Nt::new(Default::default(), Default::default());
        let bytes =
            include_bytes!("../../../../adv-dx/src/dshow/graph/render/fixtures/guest_movie.mpg");
        let mut decoder = Decoder::open_memory(bytes.to_vec()).unwrap();
        decoder.set_cpu_only(true, None).unwrap();
        let video = decoder.info().video.as_ref().unwrap();
        let expected = (video.width, video.height);
        let handle = nt.media_event(false).unwrap();
        let id = 42;
        f.graphs.insert(
            id,
            Graph {
                faces: HashMap::from([(0, id)]),
                refs: 1,
                decoder: Some(decoder),
                event: Some(handle),
                ..Default::default()
            },
        );
        assert_eq!(
            f.graph_call(&mut m, &mut nt, "Run", &args(&[id])).unwrap(),
            0
        );
        let start = Instant::now();
        while f.graphs[&id].completion.is_none() && start.elapsed() < Duration::from_secs(5) {
            f.pump_media(&mut m, &mut nt, start.elapsed());
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(f.graphs[&id].completion, Some(COMPLETE));
        assert_eq!(nt.local_event_signaled(handle), Some(true));
        let (w, h, bgra) = f.read_primary_bgra(&m).unwrap();
        assert_eq!((w, h), expected);
        assert!(bgra.as_chunks::<4>().0.iter().any(|px| px[..3] != [0; 3]));
        assert!(f.presented() > 0);
    }
}
