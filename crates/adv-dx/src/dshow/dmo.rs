//! The DMO wrapper filter around the Windows Media audio and video decoders: a
//! push-mode transform. Compressed samples arrive through IMemInputPin::Receive
//! on the upstream (usually guest) streaming thread. Decoded video is held until
//! the graph position reaches it and delivered to the downstream input on that
//! same thread. Decoded audio goes to the connected guest renderer or to the
//! DirectSound mixer for a host renderer.
use adv_device::media::{AudioFrame, CodecFormat, Decoded, PacketDecoder, VideoFrame};
use adv_device::mixer::PcmBlock;
use adv_machine::{Env, Handle, Object, Outcome, Wait};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use super::filter::{INPUT, OUTPUT, Role};
use super::*;
use crate::dsound::Sound;

mod object;
pub(super) use object::IID_IMEDIABUFFER;

pub(crate) const CLSID_DMO_WRAPPER: Iid = guid(
    0x9429_7043,
    0xbd82,
    0x4dfd,
    [0xb0, 0xde, 0x81, 0x77, 0x73, 0x9c, 0x6d, 0x20],
);
pub(crate) const IID_IDMOWRAPPERFILTER: Iid = guid(
    0x52d6_f586,
    0x9f0f,
    0x4824,
    [0x8f, 0xc8, 0xe3, 0x2c, 0xa0, 0x49, 0x30, 0xc2],
);
pub(super) const CLSID_WMV_DECODER: Iid = guid(
    0x82d3_53df,
    0x90bd,
    0x4382,
    [0x8b, 0xc2, 0x3f, 0x61, 0x92, 0xb7, 0x6e, 0x34],
);
const CLSID_WMA_DECODER: Iid = guid(
    0x2eeb_4adf,
    0x4578,
    0x4d10,
    [0xbc, 0xa7, 0xbb, 0x95, 0x5f, 0x56, 0x32, 0x0a],
);
pub(super) const REGDB_E_CLASSNOTREG: u32 = 0x8004_0154;
const EC_COMPLETE: u32 = 1;
const EC_ERRORABORT: u32 = 3;
const E_FAIL: u32 = 0x8000_4005;
const POLL_US: u64 = 10_000;

struct DmoJob {
    generation: u64,
    kind: DmoJobKind,
}

enum DmoJobKind {
    Decode {
        data: Vec<u8>,
        time_100ns: Option<u64>,
        video_mt: Option<MediaType>,
    },
    Drain {
        video_mt: Option<MediaType>,
    },
    Reset,
}

enum DmoFrame {
    VideoConverted {
        pts_us: u64,
        bytes: Vec<u8>,
        mt_sub: [u8; 16],
        mt_height: i32,
    },
    VideoRaw(VideoFrame),
    Audio(AudioFrame),
}

impl From<Decoded> for DmoFrame {
    fn from(value: Decoded) -> Self {
        match value {
            Decoded::Video(frame) => Self::VideoRaw(frame),
            Decoded::Audio(frame) => Self::Audio(frame),
        }
    }
}

struct DmoReply {
    generation: u64,
    result: Result<Vec<DmoFrame>, adv_device::media::Error>,
}

struct DmoWorker {
    tx: mpsc::Sender<DmoJob>,
    rx: mpsc::Receiver<DmoReply>,
    recycle_in: mpsc::Receiver<Vec<u8>>,
    recycle_out: mpsc::SyncSender<Vec<u8>>,
    wake: Handle,
    ready: Arc<AtomicBool>,
}

struct DmoWorkerNotify {
    ready: Arc<AtomicBool>,
    wake: Option<adv_sync::WakeEvent>,
}

impl DmoWorkerNotify {
    fn signal(&self) {
        self.ready.store(true, Ordering::SeqCst);
        if let Some(wake) = &self.wake {
            wake.signal();
        }
    }
}

impl Drop for DmoWorkerNotify {
    fn drop(&mut self) {
        self.signal();
    }
}

// SAFETY: FFmpeg packet decoders have no thread affinity; `PacketDecoder` moves
// to its dedicated worker thread once and is accessed exclusively there.
struct OwnedDecoder(PacketDecoder);
unsafe impl Send for OwnedDecoder {}
impl OwnedDecoder {
    fn into_inner(self) -> PacketDecoder {
        self.0
    }
}

fn spawn_dmo_worker(
    env: &mut Env<'_>,
    decoder: PacketDecoder,
) -> Result<DmoWorker, Box<PacketDecoder>> {
    let (job_tx, job_rx) = mpsc::channel::<DmoJob>();
    let (reply_tx, reply_rx) = mpsc::channel::<DmoReply>();
    let (recycle_in_tx, recycle_in_rx) = mpsc::sync_channel::<Vec<u8>>(4);
    let (recycle_out_tx, recycle_out_rx) = mpsc::sync_channel::<Vec<u8>>(4);
    let ready = Arc::new(AtomicBool::new(false));
    let worker_notify = DmoWorkerNotify {
        ready: Arc::clone(&ready),
        wake: env.sys.poll_wake.clone(),
    };
    let wake = env.sys.objects.insert(Object::Event {
        manual_reset: true,
        signaled: false,
    });
    let decoder_slot = Arc::new(Mutex::new(Some(OwnedDecoder(decoder))));
    let worker_slot = Arc::clone(&decoder_slot);
    let spawned = std::thread::Builder::new()
        .name("dmo-decode".into())
        .spawn(move || {
            // Declared first so `notifier` drops AFTER `reply_tx` closes on every exit path.
            let notifier = worker_notify;
            let reply_tx = reply_tx;
            let Some(mut decoder) = worker_slot
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take()
                .map(OwnedDecoder::into_inner)
            else {
                return;
            };
            let convert_frames = |frames: Vec<Decoded>,
                                  video_mt: Option<&MediaType>,
                                  recycle_out_rx: &mpsc::Receiver<Vec<u8>>|
             -> Vec<DmoFrame> {
                frames
                    .into_iter()
                    .map(|frame| match frame {
                        Decoded::Video(frame) => {
                            if let Some(mt) = video_mt {
                                let mut buf = recycle_out_rx.try_recv().unwrap_or_default();
                                stream::convert_into(&frame, mt, &mut buf);
                                let mt_height = mt.video_geometry().map_or(0, |(_, h, _)| h);
                                DmoFrame::VideoConverted {
                                    pts_us: frame.pts_us,
                                    bytes: buf,
                                    mt_sub: mt.sub,
                                    mt_height,
                                }
                            } else {
                                DmoFrame::VideoRaw(frame)
                            }
                        }
                        Decoded::Audio(frame) => DmoFrame::Audio(frame),
                    })
                    .collect()
            };
            while let Ok(job) = job_rx.recv() {
                match job.kind {
                    DmoJobKind::Decode {
                        data,
                        time_100ns,
                        video_mt,
                    } => {
                        let result = decoder.decode(&data, time_100ns).map(|frames| {
                            convert_frames(frames, video_mt.as_ref(), &recycle_out_rx)
                        });
                        let _ = recycle_in_tx.try_send(data);
                        if reply_tx
                            .send(DmoReply {
                                generation: job.generation,
                                result,
                            })
                            .is_err()
                        {
                            return;
                        }
                        notifier.signal();
                    }
                    DmoJobKind::Drain { video_mt } => {
                        let result = decoder.drain().map(|frames| {
                            convert_frames(frames, video_mt.as_ref(), &recycle_out_rx)
                        });
                        if reply_tx
                            .send(DmoReply {
                                generation: job.generation,
                                result,
                            })
                            .is_err()
                        {
                            return;
                        }
                        notifier.signal();
                    }
                    DmoJobKind::Reset => decoder.reset(),
                }
            }
        });
    if spawned.is_err() {
        env.sys.objects.close(wake);
        let decoder = decoder_slot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
            .expect("decoder unconsumed on thread spawn failure")
            .into_inner();
        return Err(Box::new(decoder));
    }
    Ok(DmoWorker {
        tx: job_tx,
        rx: reply_rx,
        recycle_in: recycle_in_rx,
        recycle_out: recycle_out_tx,
        wake,
        ready,
    })
}

/// Signal machine events for any DMO decode workers that have completed work.
pub(super) fn pump<B: adv_cpu::backend::Backend>(machine: &mut adv_machine::Machine<B>) {
    let wakes: Vec<Handle> = machine
        .ext
        .try_get::<State>()
        .into_iter()
        .flat_map(|s| s.filters.values())
        .filter_map(|f| f.dmo.as_ref()?.worker.as_ref())
        .filter_map(|w| w.ready.load(Ordering::Acquire).then_some(w.wake))
        .collect();
    for wake in wakes {
        machine.sys.set_event(wake);
    }
}

pub(crate) struct Dmo {
    object: u32,
    eos: bool,
    receiving: bool,
    decoder: Option<PacketDecoder>,
    worker: Option<DmoWorker>,
    input_scratch: Vec<u8>,
    video_scratch: Vec<u8>,
    audio_scratch: Vec<u8>,
    probed: std::cell::RefCell<Option<(CodecFormat, PacketDecoder)>>,
    /// Host allocator handed to the upstream output; one internal reference.
    input_allocator: u32,
    /// Mixer stream of the audio output.
    audio: Option<u64>,
    stream_generation: u64,
    wake: Handle,
    flushing: bool,
    stopping: bool,
    /// A frame was delivered since the last start or flush (paused preroll).
    prerolled: bool,
    discontinuity: bool,
    /// NewSegment start: media time of stream time zero.
    segment: i64,
    /// The upstream filter's IMediaSeeking (one reference), which owns seeking
    /// and duration for this stream; 0 when it has none.
    upstream_seeking: u32,
    /// The upstream filter, for graph state ordering; not referenced.
    upstream_filter: u32,
}

/// CoCreateInstance(CLSID_DMOWrapperFilter): pins appear at IDMOWrapperFilter::Init.
pub(crate) fn create(env: &mut Env<'_>, iid: Iid, outer: u32, output: u32) -> Outcome {
    if outer != 0 && iid != adv_os::com::IUNKNOWN {
        let _ = env.cpu.write_u32(output, 0);
        return Outcome::Return(E_NOINTERFACE);
    }
    filter::create_filter(env, iid, 0, output, Role::DmoDecoder, CLSID_DMO_WRAPPER)
}

fn dmo<'a>(env: &'a mut Env<'_>, filter: u32) -> Option<&'a mut Dmo> {
    state(env).filters.get_mut(&filter)?.dmo.as_mut()
}

fn filter_of(env: &Env<'_>, pin: u32) -> u32 {
    env.ext.get::<State>().pins[&pin].filter
}

fn pin_of(env: &Env<'_>, filter: u32, dir: u32) -> Option<u32> {
    let state = env.ext.get::<State>();
    state.filters[&filter]
        .pins
        .iter()
        .copied()
        .find(|p| state.pins[p].dir == dir)
}

/// IDMOWrapperFilter::Init selects a built-in decoder or aggregates a guest DMO.
pub(crate) fn wrapper_method(env: &mut Env<'_>, filter: u32, method: &str) -> Option<Outcome> {
    if method != "Init" {
        return None;
    }
    let Ok(clsid) = read_guid(env, env.arg(1)) else {
        return Some(Outcome::Return(E_POINTER));
    };
    if state(env).filters[&filter].dmo.is_some() {
        return Some(Outcome::Return(VFW_E_WRONG_STATE));
    }
    let major = match clsid {
        c if c == CLSID_WMV_DECODER => MEDIATYPE_VIDEO,
        c if c == CLSID_WMA_DECODER => MEDIATYPE_AUDIO,
        _ => return Some(object::init(env, filter, clsid)),
    };
    for (dir, name) in [(INPUT, "in0"), (OUTPUT, "out0")] {
        if let Err(error) = filter::new_pin(env, filter, dir, name, major, None) {
            return Some(Outcome::Return(error));
        }
    }
    let dmo = Dmo::new(env, 0);
    state(env).filters.get_mut(&filter).unwrap().dmo = Some(dmo);
    Some(Outcome::Return(S_OK))
}

impl Dmo {
    pub(super) fn new(env: &mut Env<'_>, object: u32) -> Self {
        let wake = env.sys.objects.insert(Object::Event {
            manual_reset: object != 0,
            signaled: false,
        });
        Self {
            object,
            eos: false,
            receiving: false,
            decoder: None,
            worker: None,
            input_scratch: Vec::new(),
            video_scratch: Vec::new(),
            audio_scratch: Vec::new(),
            probed: std::cell::RefCell::new(None),
            input_allocator: 0,
            audio: None,
            stream_generation: 0,
            wake,
            flushing: false,
            stopping: false,
            prerolled: false,
            discontinuity: true,
            segment: 0,
            upstream_seeking: 0,
            upstream_filter: 0,
        }
    }
}

pub(super) fn is_object(env: &Env<'_>, filter: u32) -> bool {
    env.ext.get::<State>().filters[&filter]
        .dmo
        .as_ref()
        .is_some_and(|d| d.object != 0)
}

pub(super) fn inner(env: &Env<'_>, filter: u32) -> u32 {
    env.ext.get::<State>().filters[&filter]
        .dmo
        .as_ref()
        .map_or(0, |d| d.object)
}

pub(super) fn transition(env: &mut Env<'_>, filter: u32, value: u32, then: Done) -> Outcome {
    if state(env).filters[&filter].dmo.is_none() {
        return then(env, E_FAIL);
    }
    if is_object(env, filter) {
        return object::transition(env, filter, value, then);
    }
    filter::set_state(env, filter, value);
    then(env, S_OK)
}

pub(super) fn connect(env: &mut Env<'_>, pin: u32, peer: u32, mt: u32) -> Outcome {
    object::connect(env, pin, peer, mt)
}

pub(super) fn clear_type(env: &mut Env<'_>, pin: u32) -> Outcome {
    object::set_type(env, pin, 0, 2)
}

pub(super) fn object_pin_method(env: &mut Env<'_>, pin: u32, method: &str) -> Option<Outcome> {
    let filter = filter_of(env, pin);
    if !is_object(env, filter) {
        return None;
    }
    match method {
        "Connect" => Some(object::connect(env, pin, env.arg(1), env.arg(2))),
        "ReceiveConnection" => {
            if state(env).pins[&pin].dir == OUTPUT {
                return Some(Outcome::Return(E_UNEXPECTED));
            }
            Some(object::receive_connection(env, pin, env.arg(1), env.arg(2)))
        }
        "QueryAccept" => {
            let outcome = object::set_type(env, pin, env.arg(1), 1);
            Some(after(
                env,
                outcome,
                Box::new(|_, hr| Outcome::Return(if hr[0] == S_OK { S_OK } else { S_FALSE })),
            ))
        }
        "EnumMediaTypes" => {
            let output = env.arg(1);
            Some(object::types(
                env,
                pin,
                Box::new(move |env, types| {
                    match super::create(
                        env,
                        &[Face::EnumMediaTypes],
                        Obj::EnumTypes { types, position: 0 },
                    ) {
                        Ok(faces) => {
                            let _ = env.cpu.write_u32(output, faces[0]);
                            Outcome::Return(S_OK)
                        }
                        Err(hr) => Outcome::Return(hr),
                    }
                }),
            ))
        }
        _ => None,
    }
}

/// Whether the input pin can decode `mt`, retaining the opened decoder on the
/// DMO filter so the immediately following `connect_input` avoids opening
/// FFmpeg a second time.
pub(crate) fn probe_input(env: &Env<'_>, filter: u32, mt: &MediaType) -> bool {
    let Some(format) = mt.codec_format() else {
        return false;
    };
    let Some(dmo) = env
        .ext
        .get::<State>()
        .filters
        .get(&filter)
        .and_then(|f| f.dmo.as_ref())
    else {
        return PacketDecoder::open_cpu(&format).is_ok();
    };
    let mut probed = dmo.probed.borrow_mut();
    if probed.as_ref().is_some_and(|(cached, _)| *cached == format) {
        return true;
    }
    match PacketDecoder::open_cpu(&format) {
        Ok(decoder) => {
            *probed = Some((format, decoder));
            true
        }
        Err(_) => false,
    }
}

/// Bind the decoder for a new input connection, reusing the probed decoder when
/// the media type matches.
pub(crate) fn connect_input(env: &mut Env<'_>, pin: u32, mt: &MediaType) -> bool {
    let Some(format) = mt.codec_format() else {
        return false;
    };
    let filter = filter_of(env, pin);
    let reused = dmo(env, filter).and_then(|dmo| {
        let probed = dmo.probed.get_mut();
        probed
            .as_ref()
            .is_some_and(|(cached, _)| *cached == format)
            .then(|| probed.take().unwrap().1)
    });
    let decoder = match reused {
        Some(decoder) => decoder,
        None => match PacketDecoder::open_cpu(&format) {
            Ok(decoder) => decoder,
            Err(error) => {
                log::warn!("DirectShow DMO: {error}");
                return false;
            }
        },
    };
    let Some(dmo) = dmo(env, filter) else {
        return false;
    };
    let old_worker = dmo.worker.take();
    dmo.decoder = Some(decoder);
    if let Some(worker) = old_worker {
        env.sys.objects.close(worker.wake);
    }
    log::info!("DirectShow DMO: decoding {}", summary(&format));
    true
}

fn summary(format: &CodecFormat) -> String {
    match format {
        CodecFormat::Video {
            fourcc,
            width,
            height,
            ..
        } => format!(
            "{} {width}x{height}",
            String::from_utf8_lossy(&fourcc.to_le_bytes())
        ),
        CodecFormat::Audio {
            format_tag,
            rate,
            channels,
            ..
        } => format!("audio tag {format_tag:#x} {rate} Hz x{channels}"),
    }
}

/// After an upstream output connects, find its filter's IMediaSeeking: the
/// graph takes the stream duration from it and passes seeks on to it.
pub(crate) fn learn_upstream(env: &mut Env<'_>, pin: u32, connector: u32) -> Outcome {
    let Some(scratch) = alloc(env, 296) else {
        return Outcome::Return(S_OK);
    };
    let (iid, seeking_out, duration_out) = (scratch + 264, scratch + 280, scratch + 284);
    let _ = env.cpu.write_u32(scratch, 0);
    guest_call(env, connector, 8, vec![scratch], move |env, hr| {
        let upstream = env.cpu.read_u32(scratch).unwrap_or(0);
        if hr != S_OK || upstream == 0 {
            free(env, scratch);
            return Outcome::Return(S_OK);
        }
        let filter = filter_of(env, pin);
        if let Some(d) = dmo(env, filter) {
            d.upstream_filter = upstream;
        }
        let _ = write_guid(env, iid, &IID_IMEDIASEEKING);
        let _ = env.cpu.write_u32(seeking_out, 0);
        guest_call(env, upstream, 0, vec![iid, seeking_out], move |env, hr| {
            let seeking = env.cpu.read_u32(seeking_out).unwrap_or(0);
            guest_call(env, upstream, 2, vec![], move |env, _| {
                if hr != S_OK || seeking == 0 {
                    free(env, scratch);
                    return Outcome::Return(S_OK);
                }
                guest_call(env, seeking, 10, vec![duration_out], move |env, hr| {
                    let duration = read_i64(env, duration_out).unwrap_or(0);
                    free(env, scratch);
                    let filter = filter_of(env, pin);
                    let graph = state(env).filters[&filter].graph;
                    if hr == S_OK
                        && duration > 0
                        && let Some(g) = state(env).graphs.get_mut(&graph)
                    {
                        g.guest_duration = g.guest_duration.max(duration);
                    }
                    match dmo(env, filter) {
                        Some(d) if d.upstream_seeking == 0 => {
                            d.upstream_seeking = seeking;
                            Outcome::Return(S_OK)
                        }
                        _ => guest_call(env, seeking, 2, vec![], |_, _| Outcome::Return(S_OK)),
                    }
                })
            })
        })
    })
}

/// Distinct upstream IMediaSeeking interfaces of the graph's DMO decoders.
pub(crate) fn upstream_seekers(env: &Env<'_>, graph: u32) -> Vec<u32> {
    let mut seekers: Vec<u32> = env
        .ext
        .get::<State>()
        .filters
        .values()
        .filter(|f| f.graph == graph)
        .filter_map(|f| f.dmo.as_ref().map(|d| d.upstream_seeking))
        .filter(|&s| s != 0)
        .collect();
    seekers.sort_unstable();
    seekers.dedup();
    seekers
}

/// Guest filters feeding the graph's DMO decoders.
pub(crate) fn upstream_filters(env: &Env<'_>, graph: u32) -> Vec<u32> {
    env.ext
        .get::<State>()
        .filters
        .values()
        .filter(|f| f.graph == graph)
        .filter_map(|f| f.dmo.as_ref().map(|d| d.upstream_filter))
        .filter(|&s| s != 0)
        .collect()
}

/// The upstream reference a disconnecting input gives up.
pub(crate) fn take_upstream(env: &mut Env<'_>, pin: u32) -> u32 {
    if state(env).pins[&pin].dir != INPUT {
        return 0;
    }
    let filter = filter_of(env, pin);
    dmo(env, filter).map_or(0, |d| {
        d.upstream_filter = 0;
        std::mem::take(&mut d.upstream_seeking)
    })
}

/// Uncompressed types the output offers once its input is connected.
pub(crate) fn output_types(env: &Env<'_>, pin: u32) -> Vec<MediaType> {
    let filter = filter_of(env, pin);
    let Some(input) = pin_of(env, filter, INPUT) else {
        return Vec::new();
    };
    let Some(format) = env.ext.get::<State>().pins[&input]
        .mt
        .as_ref()
        .and_then(MediaType::codec_format)
    else {
        return Vec::new();
    };
    match format {
        CodecFormat::Video {
            width,
            height,
            frame_100ns,
            ..
        } => {
            let frame = if frame_100ns > 0 {
                frame_100ns as i64
            } else {
                333_333
            };
            filter::VIDEO_SUBTYPES
                .iter()
                .map(|&sub| MediaType::video_rgb(sub, width, height, frame))
                .chain(
                    width
                        .is_multiple_of(2)
                        .then(|| MediaType::video_uyvy(width, height, frame)),
                )
                .collect()
        }
        CodecFormat::Audio { rate, channels, .. } => {
            vec![MediaType::audio_pcm(rate, channels.min(2))]
        }
    }
}

/// Drop decoding state when the input disconnects.
pub(crate) fn disconnected(env: &mut Env<'_>, pin: u32) {
    let filter = filter_of(env, pin);
    if is_object(env, filter) {
        return;
    }
    if state(env).pins[&pin].dir != INPUT {
        return;
    }
    let (allocator, worker_wake) = match dmo(env, filter) {
        Some(dmo) => {
            dmo.stream_generation = dmo.stream_generation.wrapping_add(1);
            dmo.decoder = None;
            let worker_wake = dmo.worker.take().map(|w| w.wake);
            (std::mem::take(&mut dmo.input_allocator), worker_wake)
        }
        None => return,
    };
    if let Some(wake) = worker_wake {
        env.sys.objects.close(wake);
    }
    if allocator != 0 {
        release(env, allocator);
    }
}

/// Wake host waits and return guest input pins that may hold upstream calls.
pub(crate) fn begin_stop(env: &mut Env<'_>, graph: u32) -> Vec<u32> {
    let mut wakes: Vec<Handle> = Vec::new();
    for f in state(env).filters.values_mut().filter(|f| f.graph == graph) {
        if let Some(d) = f.dmo.as_mut() {
            d.stopping = true;
            d.stream_generation = d.stream_generation.wrapping_add(1);
            wakes.push(d.wake);
            if let Some(worker) = &d.worker {
                wakes.push(worker.wake);
            }
        }
    }
    for wake in wakes {
        env.sys.set_event(wake);
    }
    let s = env.ext.get::<State>();
    s.filters
        .values()
        .filter(|f| {
            f.graph == graph
                && f.dmo
                    .as_ref()
                    .is_some_and(|d| d.upstream_filter != 0 && !d.flushing)
        })
        .flat_map(|f| &f.pins)
        .filter_map(|pin| s.pins.get(pin))
        .filter(|p| p.dir == OUTPUT && p.mem != 0 && p.peer != 0)
        .map(|p| p.peer)
        .filter(|&peer| filter::host_pin(env, peer).is_none())
        .collect()
}

/// Whether a DMO input in `graph` is flushing, stopping, or has a decommitted allocator.
pub(crate) fn decommitting(env: &Env<'_>, graph: u32) -> bool {
    let s = env.ext.get::<State>();
    s.filters
        .values()
        .filter(|f| f.graph == graph)
        .filter_map(|f| f.dmo.as_ref())
        .any(|d| {
            d.flushing
                || d.stopping
                || (d.input_allocator != 0
                    && s.allocators
                        .get(&d.input_allocator)
                        .is_some_and(|a| !a.committed))
        })
}

/// Graph state changes reach host filters here.
pub(crate) fn state_changed(env: &mut Env<'_>, filter: u32, value: u32) {
    let Some(dmo) = dmo(env, filter) else {
        return;
    };
    let wake = dmo.wake;
    let worker_wake = dmo.worker.as_ref().map(|w| w.wake);
    dmo.stopping = false;
    if value == graph::STOPPED {
        dmo.stream_generation = dmo.stream_generation.wrapping_add(1);
        let generation = dmo.stream_generation;
        dmo.prerolled = false;
        dmo.discontinuity = true;
        if let Some(worker) = dmo.worker.as_ref() {
            let _ = worker.tx.send(DmoJob {
                generation,
                kind: DmoJobKind::Reset,
            });
        } else if let Some(decoder) = dmo.decoder.as_mut() {
            decoder.reset();
        }
        close_audio(env, filter);
    }
    env.sys.set_event(wake);
    if let Some(wake) = worker_wake {
        env.sys.set_event(wake);
    }
}

/// Remove the mixer stream.
fn close_audio(env: &mut Env<'_>, filter: u32) {
    let Some(stream) = dmo(env, filter).and_then(|d| d.audio.take()) else {
        return;
    };
    if let Some(sound) = env.ext.try_get_mut::<Sound>() {
        sound.audio.remove_pcm(stream);
    }
}

pub(crate) fn destroyed(env: &mut Env<'_>, dmo: Dmo) {
    if let (Some(stream), Some(sound)) = (dmo.audio, env.ext.try_get_mut::<Sound>()) {
        sound.audio.remove_pcm(stream);
    }
    if let Some(worker) = dmo.worker {
        env.sys.objects.close(worker.wake);
    }
    env.sys.objects.close(dmo.wake);
}

pub(crate) fn audio_streams(env: &Env<'_>, graph: u32) -> Vec<u64> {
    env.ext
        .get::<State>()
        .filters
        .values()
        .filter(|f| f.graph == graph)
        .filter_map(|f| f.dmo.as_ref()?.audio)
        .collect()
}

/// IMemInputPin on a DMO input.
pub(crate) fn input_method(env: &mut Env<'_>, pin: u32, method: &str) -> Option<Outcome> {
    let r = |value: u32| Some(Outcome::Return(value));
    let filter = filter_of(env, pin);
    if is_object(env, filter)
        && let Some(outcome) = object::input_method(env, filter, method)
    {
        return Some(outcome);
    }
    match method {
        "GetAllocator" => {
            let output = env.arg(1);
            if output == 0 {
                return r(E_POINTER);
            }
            let existing = dmo(env, filter)?.input_allocator;
            let allocator = if existing != 0 {
                existing
            } else {
                // Sized by the upstream's SetProperties.
                match sample::create_allocator(env, 0, 0) {
                    Ok(allocator) => {
                        dmo(env, filter)?.input_allocator = allocator;
                        allocator
                    }
                    Err(error) => return r(error),
                }
            };
            add_ref(env, allocator);
            r(if env.cpu.write_u32(output, allocator).is_ok() {
                S_OK
            } else {
                E_POINTER
            })
        }
        "NotifyAllocator" => r(S_OK),
        "GetAllocatorRequirements" => r(E_NOTIMPL),
        "Receive" => Some(receive(env, filter, env.arg(1))),
        "ReceiveMultiple" => {
            let processed = env.arg(3);
            if processed == 0 || env.cpu.write_u32(processed, 0).is_err() {
                return r(E_POINTER);
            }
            let samples: Vec<u32> = (0..env.arg(2).min(64))
                .map(|i| env.cpu.read_u32(env.arg(1) + i * 4).unwrap_or(0))
                .collect();
            Some(receive_each(env, filter, samples, processed, 0))
        }
        "ReceiveCanBlock" => r(S_OK),
        _ => None,
    }
}

fn receive_each(
    env: &mut Env<'_>,
    filter: u32,
    mut samples: Vec<u32>,
    processed: u32,
    done: u32,
) -> Outcome {
    if samples.is_empty() {
        return Outcome::Return(S_OK);
    }
    let sample = samples.remove(0);
    let outcome_then = move |env: &mut Env<'_>, hr: u32| {
        if hr != S_OK {
            return Outcome::Return(hr);
        }
        let _ = env.cpu.write_u32(processed, done + 1);
        receive_each(env, filter, samples, processed, done + 1)
    };
    receive_then(env, filter, sample, Box::new(outcome_then))
}

fn receive(env: &mut Env<'_>, filter: u32, sample: u32) -> Outcome {
    receive_then(env, filter, sample, Box::new(|_, hr| Outcome::Return(hr)))
}

pub(super) type Done = Box<dyn FnOnce(&mut Env<'_>, u32) -> Outcome>;

fn output_video_mt(env: &Env<'_>, filter: u32) -> Option<MediaType> {
    let out = pin_of(env, filter, OUTPUT)?;
    let pin = env.ext.get::<State>().pins.get(&out)?;
    (pin.mem != 0 && pin.allocator != 0)
        .then(|| {
            pin.mt
                .as_ref()
                .filter(|mt| mt.major == MEDIATYPE_VIDEO)
                .cloned()
        })
        .flatten()
}

fn ensure_dmo_worker(env: &mut Env<'_>, filter: u32) {
    if env.sys.poll_wake.is_none() {
        return;
    }
    let decoder = match dmo(env, filter) {
        Some(d) if d.worker.is_none() => d.decoder.take(),
        _ => None,
    };
    if let Some(decoder) = decoder {
        match spawn_dmo_worker(env, decoder) {
            Ok(worker) => {
                if let Some(d) = dmo(env, filter) {
                    d.worker = Some(worker);
                } else {
                    env.sys.objects.close(worker.wake);
                }
            }
            Err(decoder) => {
                if let Some(d) = dmo(env, filter) {
                    d.decoder = Some(*decoder);
                }
            }
        }
    }
}

fn await_worker_reply(env: &mut Env<'_>, filter: u32, generation: u64, done: Done) -> Outcome {
    let (wake, ready) = match dmo(env, filter) {
        Some(d) if !d.flushing && !d.stopping && d.stream_generation == generation => {
            let Some(worker) = d.worker.as_ref() else {
                return done(env, S_FALSE);
            };
            (worker.wake, Arc::clone(&worker.ready))
        }
        _ => return done(env, S_FALSE),
    };
    loop {
        let recv = {
            let Some(worker) = dmo(env, filter).and_then(|d| d.worker.as_ref()) else {
                return done(env, S_FALSE);
            };
            worker.rx.try_recv()
        };
        match recv {
            Ok(reply) if reply.generation != generation => continue,
            Ok(reply) => match reply.result {
                Ok(frames) => return emit_frames(env, filter, generation, frames.into(), done),
                Err(error) => {
                    log::warn!("DirectShow DMO: {error}");
                    return abort(env, filter, done);
                }
            },
            Err(mpsc::TryRecvError::Empty) => {
                ready.store(false, Ordering::SeqCst);
                env.sys.reset_event(wake);
                let retry = dmo(env, filter)
                    .and_then(|d| d.worker.as_ref())
                    .map(|w| w.rx.try_recv());
                if let Some(Ok(reply)) = retry {
                    if reply.generation != generation {
                        continue;
                    }
                    return match reply.result {
                        Ok(frames) => emit_frames(env, filter, generation, frames.into(), done),
                        Err(error) => {
                            log::warn!("DirectShow DMO: {error}");
                            abort(env, filter, done)
                        }
                    };
                }
                return Outcome::block(
                    Wait::Object {
                        handle: wake,
                        deadline: None,
                    },
                    move |env, _| await_worker_reply(env, filter, generation, done),
                );
            }
            Err(mpsc::TryRecvError::Disconnected) => return abort(env, filter, done),
        }
    }
}

fn receive_then(env: &mut Env<'_>, filter: u32, sample: u32, done: Done) -> Outcome {
    if is_object(env, filter) {
        return object::receive(env, filter, sample, done);
    }
    let filter_state = state(env).filters[&filter].state;
    let Some(d) = dmo(env, filter) else {
        return done(env, E_UNEXPECTED);
    };
    if d.flushing || d.stopping {
        return done(env, S_FALSE);
    }
    if filter_state == graph::STOPPED {
        return done(env, VFW_E_WRONG_STATE);
    }
    let Some(s) = canonical(env, sample).and_then(|c| state(env).samples.get(&c).cloned()) else {
        adv_abi::warn_unavailable(
            env,
            "IMemInputPin::Receive",
            "DMO decoders accept only samples from the allocator they provide",
        );
        return done(env, E_NOTIMPL);
    };
    ensure_dmo_worker(env, filter);
    let has_worker = dmo(env, filter).is_some_and(|d| d.worker.is_some());
    if has_worker {
        let video_mt = output_video_mt(env, filter);
        let mut data = dmo(env, filter)
            .and_then(|d| d.worker.as_ref()?.recycle_in.try_recv().ok())
            .unwrap_or_default();
        data.resize(s.actual as usize, 0);
        if env.cpu.read(s.buffer, &mut data).is_err() {
            return done(env, E_POINTER);
        }
        let d = dmo(env, filter).unwrap();
        if s.discontinuity {
            d.discontinuity = true;
        }
        let generation = d.stream_generation;
        let worker = d.worker.as_ref().unwrap();
        let wake = worker.wake;
        worker.ready.store(false, Ordering::SeqCst);
        let sent = worker.tx.send(DmoJob {
            generation,
            kind: DmoJobKind::Decode {
                data,
                time_100ns: s.time.map(|(start, _)| start.max(0) as u64),
                video_mt,
            },
        });
        env.sys.reset_event(wake);
        if sent.is_err() {
            return abort(env, filter, done);
        }
        return await_worker_reply(env, filter, generation, done);
    }
    let mut data = std::mem::take(&mut dmo(env, filter).unwrap().input_scratch);
    data.resize(s.actual as usize, 0);
    let read_ok = env.cpu.read(s.buffer, &mut data).is_ok();
    let d = dmo(env, filter).unwrap();
    d.input_scratch = data;
    if !read_ok {
        return done(env, E_POINTER);
    }
    if s.discontinuity {
        d.discontinuity = true;
    }
    let generation = d.stream_generation;
    let Some(decoder) = d.decoder.as_mut() else {
        return done(env, VFW_E_NOT_CONNECTED);
    };
    let frames = match decoder.decode(
        &d.input_scratch,
        s.time.map(|(start, _)| start.max(0) as u64),
    ) {
        Ok(frames) => frames,
        Err(error) => {
            log::warn!("DirectShow DMO: {error}");
            return abort(env, filter, done);
        }
    };
    emit(env, filter, generation, frames.into(), done)
}

/// A decoder failure stops the stream with EC_ERRORABORT, as the stock filter does.
fn abort(env: &mut Env<'_>, filter: u32, done: Done) -> Outcome {
    let graph = state(env).filters[&filter].graph;
    adv_abi::warn_unavailable(
        env,
        "DirectShow DMO decoder",
        "a compressed sample failed to decode",
    );
    if state(env).graphs.contains_key(&graph) {
        graph::notify(env, graph, EC_ERRORABORT, E_FAIL, 0);
        return graph::flush_posts(env, Box::new(move |env, _| done(env, E_FAIL)));
    }
    done(env, E_FAIL)
}

/// Deliver decoded frames in order, each when it is due.
fn emit(
    env: &mut Env<'_>,
    filter: u32,
    generation: u64,
    frames: VecDeque<Decoded>,
    done: Done,
) -> Outcome {
    emit_frames(
        env,
        filter,
        generation,
        frames.into_iter().map(DmoFrame::from).collect(),
        done,
    )
}

fn emit_frames(
    env: &mut Env<'_>,
    filter: u32,
    generation: u64,
    mut frames: VecDeque<DmoFrame>,
    done: Done,
) -> Outcome {
    if dmo(env, filter)
        .is_none_or(|d| d.stream_generation != generation || d.flushing || d.stopping)
    {
        return done(env, S_FALSE);
    }
    let Some(frame) = frames.pop_front() else {
        return done(env, S_OK);
    };
    match frame {
        DmoFrame::VideoConverted {
            pts_us,
            bytes,
            mt_sub,
            mt_height,
        } => {
            let segment = dmo(env, filter).map_or(0, |d| d.segment);
            let due = pts_us as i64 * 10 + segment;
            when_due(
                env,
                filter,
                generation,
                due,
                move |env, ready| match ready {
                    Ready::Now => deliver_video(
                        env,
                        filter,
                        DmoFrame::VideoConverted {
                            pts_us,
                            bytes,
                            mt_sub,
                            mt_height,
                        },
                        move |env, hr| {
                            if hr & 0x8000_0000 != 0 || hr == S_FALSE {
                                return done(env, hr);
                            }
                            emit_frames(env, filter, generation, frames, done)
                        },
                    ),
                    Ready::Stopped => done(env, VFW_E_WRONG_STATE),
                    Ready::Flushing => done(env, S_FALSE),
                },
            )
        }
        DmoFrame::VideoRaw(frame) => {
            let segment = dmo(env, filter).map_or(0, |d| d.segment);
            let due = frame.pts_us as i64 * 10 + segment;
            when_due(
                env,
                filter,
                generation,
                due,
                move |env, ready| match ready {
                    Ready::Now => {
                        deliver_video(env, filter, DmoFrame::VideoRaw(frame), move |env, hr| {
                            if hr & 0x8000_0000 != 0 || hr == S_FALSE {
                                return done(env, hr);
                            }
                            emit_frames(env, filter, generation, frames, done)
                        })
                    }
                    Ready::Stopped => done(env, VFW_E_WRONG_STATE),
                    Ready::Flushing => done(env, S_FALSE),
                },
            )
        }
        DmoFrame::Audio(frame) => push_audio(env, filter, generation, frame, move |env, hr| {
            if hr != S_OK {
                return done(env, hr);
            }
            emit_frames(env, filter, generation, frames, done)
        }),
    }
}

enum Ready {
    Now,
    Stopped,
    Flushing,
}

/// Wait on the upstream thread until media time `due` is reached on the graph
/// clock. A paused graph lets one preroll frame through.
fn when_due(
    env: &mut Env<'_>,
    filter: u32,
    generation: u64,
    due: i64,
    then: impl FnOnce(&mut Env<'_>, Ready) -> Outcome + 'static,
) -> Outcome {
    let (filter_state, graph) = {
        let f = &state(env).filters[&filter];
        (f.state, f.graph)
    };
    let Some(d) = dmo(env, filter) else {
        return then(env, Ready::Stopped);
    };
    if d.flushing || d.stopping || d.stream_generation != generation {
        return then(env, Ready::Flushing);
    }
    let (prerolled, wake) = (d.prerolled, d.wake);
    if filter_state == graph::STOPPED || !state(env).graphs.contains_key(&graph) {
        return then(env, Ready::Stopped);
    }
    let clock = graph::clock_sample(env);
    if let Some(g) = state(env).graphs.get_mut(&graph) {
        g.sync_origin(clock);
    }
    let now = clock.guest_us;
    let position = state(env).graphs[&graph].position(clock);
    let wait_us = if filter_state == graph::RUNNING {
        if position >= due {
            return then(env, Ready::Now);
        }
        (((due - position) / 10) as u64).min(POLL_US * 10)
    } else if !prerolled {
        return then(env, Ready::Now);
    } else {
        POLL_US
    };
    Outcome::block(
        Wait::Object {
            handle: wake,
            deadline: Some(now + wait_us.max(1)),
        },
        move |env, _| when_due(env, filter, generation, due, then),
    )
}

fn deliver_video(
    env: &mut Env<'_>,
    filter: u32,
    frame: DmoFrame,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let Some(out) = pin_of(env, filter, OUTPUT) else {
        return then(env, VFW_E_NOT_CONNECTED);
    };
    let p = &state(env).pins[&out];
    let (mem, allocator, mt) = (p.mem, p.allocator, p.mt.clone());
    let Some(mt) = mt.filter(|_| mem != 0 && allocator != 0) else {
        // An unconnected output discards its frames, as an unrendered stream does.
        return then(env, S_OK);
    };
    let Some(sample) = sample::take(env, allocator) else {
        log::debug!("DirectShow DMO: no free output sample; dropping a frame");
        return then(env, S_OK);
    };
    let buffer = state(env).samples[&sample].buffer;
    let (pts_us, length, write_ok) = match frame {
        DmoFrame::VideoConverted {
            pts_us,
            bytes,
            mt_sub: _,
            mt_height: _,
        } => {
            let length = bytes.len().min(mt.sample_size as usize);
            let ok = env.cpu.write(buffer, &bytes[..length]).is_ok();
            if let Some(worker) = dmo(env, filter).and_then(|d| d.worker.as_ref()) {
                let _ = worker.recycle_out.try_send(bytes);
            }
            (pts_us, length, ok)
        }
        DmoFrame::VideoRaw(frame) => {
            let mut bytes = std::mem::take(&mut dmo(env, filter).unwrap().video_scratch);
            stream::convert_into(&frame, &mt, &mut bytes);
            let length = bytes.len().min(mt.sample_size as usize);
            let ok = env.cpu.write(buffer, &bytes[..length]).is_ok();
            dmo(env, filter).unwrap().video_scratch = bytes;
            (frame.pts_us, length, ok)
        }
        DmoFrame::Audio(_) => unreachable!("audio frame routed to deliver_video"),
    };
    if !write_ok {
        release(env, sample);
        return then(env, E_POINTER);
    }
    let frame_100ns = mt
        .format
        .get(40..48)
        .map_or(0, |b| i64::from_le_bytes(b.try_into().unwrap()))
        .max(1);
    let d = dmo(env, filter).unwrap();
    d.prerolled = true;
    let discontinuity = std::mem::take(&mut d.discontinuity);
    let start = pts_us as i64 * 10;
    let s = state(env).samples.get_mut(&sample).unwrap();
    s.actual = length as u32;
    s.time = Some((start, start + frame_100ns));
    s.sync_point = true;
    s.discontinuity = discontinuity;
    guest_call(env, mem, 6, vec![sample], move |env, hr| {
        release(env, sample);
        if hr & 0x8000_0000 != 0 {
            log::debug!("DirectShow DMO: downstream Receive returned {hr:#x}");
        }
        then(env, hr)
    })
}

/// Deliver PCM to the connected renderer. A guest renderer needs a sample
/// while paused to finish its transition before the graph can run.
fn push_audio(
    env: &mut Env<'_>,
    filter: u32,
    generation: u64,
    frame: AudioFrame,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let (filter_state, graph) = {
        let f = &state(env).filters[&filter];
        (f.state, f.graph)
    };
    let Some(d) = dmo(env, filter) else {
        return then(env, VFW_E_WRONG_STATE);
    };
    if d.flushing || d.stopping || d.stream_generation != generation {
        return then(env, S_FALSE);
    }
    let (wake, segment) = (d.wake, d.segment);
    if filter_state == graph::STOPPED || !state(env).graphs.contains_key(&graph) {
        return then(env, VFW_E_WRONG_STATE);
    }
    let Some(out) = pin_of(env, filter, OUTPUT) else {
        return then(env, VFW_E_NOT_CONNECTED);
    };
    let p = &state(env).pins[&out];
    let (peer, mem, allocator) = (p.peer, p.mem, p.allocator);
    if peer == 0 {
        return then(env, S_OK);
    }
    if mem != 0 && allocator != 0 && filter::host_pin(env, peer).is_none() {
        let Some(sample) = sample::take(env, allocator) else {
            let wake = state(env).allocators[&allocator].wake;
            return Outcome::block(
                Wait::Object {
                    handle: wake,
                    deadline: Some(env.sys.clock.now_us() + POLL_US),
                },
                move |env, _| push_audio(env, filter, generation, frame, then),
            );
        };
        return deliver_audio(env, filter, mem, sample, frame, then);
    }
    let enabled = env
        .ext
        .try_get::<Sound>()
        .is_some_and(|sound| sound.enabled);
    if !enabled {
        return then(env, S_OK);
    }
    let now = env.sys.clock.now_us();
    if filter_state != graph::RUNNING {
        // Paused: hold PCM until the clock runs.
        return Outcome::block(
            Wait::Object {
                handle: wake,
                deadline: Some(now + POLL_US),
            },
            move |env, _| push_audio(env, filter, generation, frame, then),
        );
    }
    let stream = match dmo(env, filter).unwrap().audio {
        Some(stream) => stream,
        None => {
            let Some(stream) = env
                .ext
                .try_get_mut::<Sound>()
                .and_then(Sound::allocate_audio_id)
            else {
                return then(env, S_OK);
            };
            dmo(env, filter).unwrap().audio = Some(stream);
            stream::apply_volume(env, graph);
            stream
        }
    };
    let clock = graph::clock_sample(env);
    let position = state(env).graphs[&graph].mixed_position(clock);
    let media_us = ((frame.pts_us as i64 * 10 + segment).max(0) / 10) as u64;
    let block = PcmBlock {
        stream_id: stream,
        // Timed by where sound mixed now lands, as push_audio does.
        guest_pts_us: (now as i64 + media_us as i64 - position.max(0) / 10).max(0) as u64,
        sample_rate: frame.sample_rate,
        channels: frame.channels,
        samples: frame.samples,
    };
    let Some(sound) = env.ext.try_get_mut::<Sound>() else {
        return then(env, S_OK);
    };
    match sound.audio.push_pcm(block) {
        Ok(()) => then(env, S_OK),
        Err(block) => {
            let frame = AudioFrame {
                pts_us: frame.pts_us,
                sample_rate: block.sample_rate,
                channels: block.channels,
                samples: block.samples,
            };
            Outcome::block(
                Wait::Object {
                    handle: wake,
                    deadline: Some(now + POLL_US),
                },
                move |env, _| push_audio(env, filter, generation, frame, then),
            )
        }
    }
}

fn deliver_audio(
    env: &mut Env<'_>,
    filter: u32,
    mem: u32,
    sample: u32,
    frame: AudioFrame,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let channels = usize::from(frame.channels);
    let mut bytes = std::mem::take(&mut dmo(env, filter).unwrap().audio_scratch);
    bytes.clear();
    bytes.reserve((frame.samples.len() / channels) * channels.min(2) * 2);
    for values in frame.samples.chunks_exact(channels) {
        for value in values.iter().take(2) {
            bytes.extend_from_slice(&((*value * 32768.0) as i16).to_le_bytes());
        }
    }
    let s = &state(env).samples[&sample];
    let (buffer, capacity) = (s.buffer, s.size as usize);
    let len = bytes.len();
    let ok = len <= capacity && env.cpu.write(buffer, &bytes).is_ok();
    dmo(env, filter).unwrap().audio_scratch = bytes;
    if !ok {
        release(env, sample);
        return then(env, E_FAIL);
    }
    let start = frame.pts_us as i64 * 10;
    let duration =
        (frame.samples.len() / channels) as i64 * 10_000_000 / i64::from(frame.sample_rate);
    let discontinuity = std::mem::take(&mut dmo(env, filter).unwrap().discontinuity);
    let s = state(env).samples.get_mut(&sample).unwrap();
    s.actual = len as u32;
    s.time = Some((start, start + duration));
    s.discontinuity = discontinuity;
    guest_call(env, mem, 6, vec![sample], move |env, hr| {
        release(env, sample);
        then(env, hr)
    })
}

/// IPin streaming calls on DMO pins.
pub(crate) fn pin_method(env: &mut Env<'_>, pin: u32, method: &str) -> Option<Outcome> {
    let filter = filter_of(env, pin);
    if is_object(env, filter) {
        return object::pin_method(env, pin, method);
    }
    if state(env).pins[&pin].dir != INPUT {
        return None;
    }
    let downstream = pin_of(env, filter, OUTPUT)
        .map(|out| state(env).pins[&out].peer)
        .filter(|&peer| peer != 0 && filter::host_pin(env, peer).is_none());
    let forward = move |env: &mut Env<'_>, slot: u32, args: Vec<u32>| match downstream {
        Some(peer) => guest_call(env, peer, slot, args, |_, _| Outcome::Return(S_OK)),
        None => Outcome::Return(S_OK),
    };
    match method {
        "EndOfStream" => Some(end_of_stream(env, filter, downstream)),
        "BeginFlush" => {
            let d = dmo(env, filter)?;
            d.flushing = true;
            d.stream_generation = d.stream_generation.wrapping_add(1);
            let generation = d.stream_generation;
            let worker_wake = d.worker.as_ref().map(|w| w.wake);
            if let Some(worker) = d.worker.as_ref() {
                let _ = worker.tx.send(DmoJob {
                    generation,
                    kind: DmoJobKind::Reset,
                });
            } else if let Some(decoder) = d.decoder.as_mut() {
                decoder.reset();
            }
            let (wake, audio) = (d.wake, d.audio);
            if let (Some(stream), Some(sound)) = (audio, env.ext.try_get_mut::<Sound>()) {
                sound.audio.flush_pcm(stream);
            }
            env.sys.set_event(wake);
            if let Some(wake) = worker_wake {
                env.sys.set_event(wake);
            }
            Some(forward(env, 15, vec![]))
        }
        "EndFlush" => {
            let d = dmo(env, filter)?;
            d.flushing = false;
            d.prerolled = false;
            d.discontinuity = true;
            Some(forward(env, 16, vec![]))
        }
        "NewSegment" => {
            let start = arg_i64(env, 1);
            let d = dmo(env, filter)?;
            d.segment = start;
            d.stream_generation = d.stream_generation.wrapping_add(1);
            let wake = d.wake;
            let worker_wake = d.worker.as_ref().map(|w| w.wake);
            env.sys.set_event(wake);
            if let Some(wake) = worker_wake {
                env.sys.set_event(wake);
            }
            let args = (1..7).map(|i| env.arg(i)).collect();
            Some(forward(env, 17, args))
        }
        _ => None,
    }
}

/// Decode what the decoder still holds, then pass end-of-stream downstream.
fn end_of_stream(env: &mut Env<'_>, filter: u32, downstream: Option<u32>) -> Outcome {
    let Some(d) = dmo(env, filter) else {
        return Outcome::Return(E_UNEXPECTED);
    };
    if d.flushing || d.stopping {
        return Outcome::Return(S_FALSE);
    }
    let generation = d.stream_generation;
    if d.worker.is_some() {
        let video_mt = output_video_mt(env, filter);
        let d = dmo(env, filter).unwrap();
        let worker = d.worker.as_ref().unwrap();
        let wake = worker.wake;
        worker.ready.store(false, Ordering::SeqCst);
        let sent = worker.tx.send(DmoJob {
            generation,
            kind: DmoJobKind::Drain { video_mt },
        });
        env.sys.reset_event(wake);
        if sent.is_err() {
            return abort(env, filter, Box::new(|_, hr| Outcome::Return(hr)));
        }
        return await_worker_reply(
            env,
            filter,
            generation,
            Box::new(move |env, hr| {
                if hr != S_OK {
                    return Outcome::Return(hr);
                }
                finish_stream(env, filter, generation, downstream, false)
            }),
        );
    }
    let frames = match d.decoder.as_mut().map(PacketDecoder::drain) {
        Some(Ok(frames)) => frames,
        Some(Err(error)) => {
            log::warn!("DirectShow DMO: drain: {error}");
            return abort(env, filter, Box::new(|_, hr| Outcome::Return(hr)));
        }
        None => Vec::new(),
    };
    emit(
        env,
        filter,
        generation,
        frames.into(),
        Box::new(move |env, hr| {
            if hr != S_OK {
                return Outcome::Return(hr);
            }
            finish_stream(env, filter, generation, downstream, false)
        }),
    )
}

fn finish_stream(
    env: &mut Env<'_>,
    filter: u32,
    generation: u64,
    downstream: Option<u32>,
    mut end_queued: bool,
) -> Outcome {
    if dmo(env, filter)
        .is_none_or(|d| d.flushing || d.stopping || d.stream_generation != generation)
    {
        return Outcome::Return(S_OK);
    }
    if let Some(peer) = downstream {
        // A guest renderer reports EC_COMPLETE itself.
        return guest_call(env, peer, 14, vec![], |_, _| Outcome::Return(S_OK));
    }
    let graph = state(env).filters[&filter].graph;
    let audio = dmo(env, filter).and_then(|d| d.audio);
    if let (Some(stream), Some(sound)) = (audio, env.ext.try_get_mut::<Sound>())
        && {
            if !end_queued {
                sound.audio.end_pcm(stream);
                end_queued = true;
            }
            !sound.audio.pcm_drained(stream)
        }
    {
        let wake = dmo(env, filter).map(|d| d.wake);
        let Some(wake) = wake else {
            return Outcome::Return(S_OK);
        };
        let deadline = env.sys.clock.now_us() + POLL_US;
        return Outcome::block(
            Wait::Object {
                handle: wake,
                deadline: Some(deadline),
            },
            move |env, _| finish_stream(env, filter, generation, downstream, end_queued),
        );
    }
    let connected = pin_of(env, filter, OUTPUT).is_some_and(|out| state(env).pins[&out].peer != 0);
    if connected && state(env).graphs.contains_key(&graph) {
        graph::notify(env, graph, EC_COMPLETE, 0, 0);
        return graph::flush_posts(env, Box::new(|_, _| Outcome::Return(S_OK)));
    }
    Outcome::Return(S_OK)
}

pub(super) fn interface_methods(interface: &str) -> Option<Vec<(&'static str, Conv, u16)>> {
    let methods: &[(&str, u8)] = match interface {
        "IMediaBuffer" => &[
            ("QueryInterface", 3),
            ("AddRef", 1),
            ("Release", 1),
            ("SetLength", 2),
            ("GetMaxLength", 2),
            ("GetBufferAndLength", 3),
        ],
        "IQualityControl" => &[
            ("QueryInterface", 3),
            ("AddRef", 1),
            ("Release", 1),
            ("Notify", 8),
            ("SetSink", 2),
        ],
        "IPersistStream" => &[
            ("QueryInterface", 3),
            ("AddRef", 1),
            ("Release", 1),
            ("GetClassID", 2),
            ("IsDirty", 1),
            ("Load", 2),
            ("Save", 3),
            ("GetSizeMax", 2),
        ],
        _ => return None,
    };
    Some(
        methods
            .iter()
            .enumerate()
            .map(|(slot, &(name, argc))| (name, Conv::Stdcall { argc }, slot as u16))
            .collect(),
    )
}

pub(super) fn release_method(env: &mut Env<'_>, this: u32) -> Option<Outcome> {
    let key = canonical(env, this)?;
    let owner = state(env).pins.get(&key).map_or(key, |p| p.filter);
    let com = state(env).com;
    let id = com.identity::<Obj>(&env.sys.objects, owner)?;
    if com.references(&env.sys.objects, id) != Some(1) {
        return None;
    }
    let mut calls = VecDeque::new();
    match payload(env, owner)? {
        Obj::DmoBuffer { sample, .. } => calls.push_back(Call(*sample, 2, vec![])),
        Obj::Filter => {
            let d = state(env).filters[&owner].dmo.as_ref()?;
            if d.object == 0 {
                return None;
            }
            calls.push_back(Call(d.object, 2, vec![]));
            if d.input_allocator != 0 {
                calls.push_back(Call(d.input_allocator, 2, vec![]));
            }
        }
        _ => return None,
    }
    Some(chain(
        env,
        calls,
        Vec::new(),
        Box::new(move |env, _| Outcome::Return(release(env, this))),
    ))
}

pub(super) fn buffer_method(env: &mut Env<'_>, this: u32, method: &str) -> Option<Outcome> {
    let (sample, length) = match payload(env, this)? {
        Obj::DmoBuffer { sample, length } => (*sample, *length),
        _ => return None,
    };
    let a1 = env.arg(1);
    Some(match method {
        "SetLength" => {
            if let Some(Obj::DmoBuffer { length, .. }) = payload_mut(env, this) {
                *length = a1;
            }
            Outcome::Return(S_OK)
        }
        "GetMaxLength" => guest_call(env, sample, 4, vec![], move |env, size| {
            let _ = env.cpu.write_u32(a1, size);
            Outcome::Return(S_OK)
        }),
        "GetBufferAndLength" => {
            let _ = env.cpu.write_u32(env.arg(2), length);
            if a1 == 0 {
                Outcome::Return(S_OK)
            } else {
                guest_call(env, sample, 3, vec![a1], |_, hr| Outcome::Return(hr))
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{DATA, activate, env, machine, method, query};
    use super::*;
    use adv_cpu::backend::Guest;

    // spec: MEDIA-DMO-3
    #[test]
    fn end_of_stream_waits_for_the_mixer_to_consume_pcm() {
        let mut m = machine();
        crate::dsound::register(m.sys.thunks.resolver_mut::<adv_abi::Registry>().unwrap());
        crate::dsound::install(&mut m).unwrap();
        let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IGRAPHBUILDER);
        let filter = activate(&mut m, CLSID_DMO_WRAPPER, IID_IBASEFILTER);
        let wrapper = query(&mut m, filter, IID_IDMOWRAPPERFILTER);
        m.cpu.write(DATA, &CLSID_WMA_DECODER).unwrap();
        assert_eq!(
            method(&mut m, "IDMOWrapperFilter::Init", &[wrapper, DATA, DATA]),
            S_OK
        );
        assert_eq!(
            method(&mut m, "IFilterGraph2::AddFilter", &[graph, filter, 0]),
            S_OK
        );
        let sound = m.ext.get_mut::<Sound>();
        let audio = sound.audio.clone();
        let stream = sound.allocate_audio_id().unwrap();
        assert!(
            audio
                .push_pcm(PcmBlock {
                    stream_id: stream,
                    guest_pts_us: 0,
                    sample_rate: 1000,
                    channels: 1,
                    samples: vec![0.5; 100],
                })
                .is_ok()
        );
        let mut e = env(&mut m);
        state(&mut e).graphs.get_mut(&graph).unwrap().expected = 1;
        let out = pin_of(&e, filter, OUTPUT).unwrap();
        state(&mut e).pins.get_mut(&out).unwrap().peer = DATA + 512;
        dmo(&mut e, filter).unwrap().audio = Some(stream);
        let Outcome::Block { then, .. } = finish_stream(&mut e, filter, 0, None, false) else {
            panic!("EOS must wait for the queued sample");
        };
        assert_eq!(e.ext.get_or_default::<Playback>().completions, 0);
        audio.sync_clock(200_000);
        assert!(matches!(
            then(
                &mut e,
                adv_machine::Resume::Woke(adv_machine::WakeReason::Timeout)
            ),
            Outcome::Return(S_OK)
        ));
        assert_eq!(e.ext.get::<Playback>().completions, 1);
    }

    // spec: MEDIA-DMO-2
    #[test]
    fn flush_discards_the_remainder_of_a_decoded_audio_batch() {
        let mut m = machine();
        let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IGRAPHBUILDER);
        let filter = activate(&mut m, CLSID_DMO_WRAPPER, IID_IBASEFILTER);
        let wrapper = query(&mut m, filter, IID_IDMOWRAPPERFILTER);
        m.cpu.write(DATA, &CLSID_WMA_DECODER).unwrap();
        assert_eq!(
            method(&mut m, "IDMOWrapperFilter::Init", &[wrapper, DATA, DATA]),
            S_OK
        );
        assert_eq!(
            method(&mut m, "IFilterGraph2::AddFilter", &[graph, filter, 0]),
            S_OK
        );
        let mem = DATA + 64;
        let vtable = DATA + 128;
        let peer = DATA + 512;
        let receive = DATA + 256;
        m.cpu.write_u32(mem, vtable).unwrap();
        m.cpu.write_u32(peer, vtable).unwrap();
        for slot in [6, 15, 16] {
            m.cpu.write_u32(vtable + slot * 4, receive + slot).unwrap();
        }
        let mut e = env(&mut m);
        let input = pin_of(&e, filter, INPUT).unwrap();
        let out = pin_of(&e, filter, OUTPUT).unwrap();
        let allocator = sample::create_allocator(&mut e, 1, 16).unwrap();
        let p = state(&mut e).pins.get_mut(&out).unwrap();
        p.peer = peer;
        p.mem = mem;
        p.allocator = allocator;
        filter::set_state(&mut e, filter, graph::PAUSED);
        let frames = [1000, 2000].map(|pts_us| {
            Decoded::Audio(AudioFrame {
                pts_us,
                sample_rate: 48_000,
                channels: 2,
                samples: vec![0.5, -0.5],
            })
        });
        let Outcome::Call {
            target,
            then: old_receive,
            ..
        } = emit(
            &mut e,
            filter,
            0,
            frames.into(),
            Box::new(|_, hr| Outcome::Return(hr)),
        )
        else {
            panic!("expected the first sample");
        };
        assert_eq!(target, receive + 6);
        for (method, slot) in [("BeginFlush", 15), ("EndFlush", 16)] {
            let Some(Outcome::Call { target, then, .. }) = pin_method(&mut e, input, method) else {
                panic!("expected forwarded {method}");
            };
            assert_eq!(target, receive + slot);
            assert!(matches!(
                then(&mut e, adv_machine::Resume::Returned(S_OK)),
                Outcome::Return(S_OK)
            ));
        }
        let after_flush = old_receive(&mut e, adv_machine::Resume::Returned(S_OK));
        assert!(
            !matches!(after_flush, Outcome::Call { target, .. } if target == receive + 6),
            "the second pre-flush frame was delivered to the renderer after EndFlush"
        );
    }

    // spec: MEDIA-DMO-2
    #[test]
    fn paused_decoder_sends_pcm_to_its_guest_renderer() {
        let mut m = machine();
        let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IGRAPHBUILDER);
        let filter = activate(&mut m, CLSID_DMO_WRAPPER, IID_IBASEFILTER);
        let wrapper = query(&mut m, filter, IID_IDMOWRAPPERFILTER);
        m.cpu.write(DATA, &CLSID_WMA_DECODER).unwrap();
        assert_eq!(
            method(&mut m, "IDMOWrapperFilter::Init", &[wrapper, DATA, DATA]),
            S_OK
        );
        assert_eq!(
            method(&mut m, "IFilterGraph2::AddFilter", &[graph, filter, 0]),
            S_OK
        );
        let mem = DATA + 64;
        let vtable = DATA + 128;
        let receive = DATA + 256;
        m.cpu.write_u32(mem, vtable).unwrap();
        m.cpu.write_u32(vtable + 6 * 4, receive).unwrap();
        let mut env = env(&mut m);
        let out = pin_of(&env, filter, OUTPUT).unwrap();
        let allocator = sample::create_allocator(&mut env, 1, 16).unwrap();
        let p = state(&mut env).pins.get_mut(&out).unwrap();
        p.peer = DATA + 512;
        p.mem = mem;
        p.allocator = allocator;
        filter::set_state(&mut env, filter, graph::PAUSED);
        let frame = AudioFrame {
            pts_us: 1000,
            sample_rate: 48_000,
            channels: 2,
            samples: vec![0.5, -0.5],
        };
        let Outcome::Call {
            target, args, then, ..
        } = push_audio(&mut env, filter, 0, frame, |_, hr| Outcome::Return(hr))
        else {
            panic!("the paused guest renderer needs its first sample");
        };
        assert_eq!((target, args[0]), (receive, mem));
        let s = &state(&mut env).samples[&args[1]];
        assert_eq!((s.actual, s.time), (4, Some((10_000, 10_208))));
        let buffer = s.buffer;
        assert_eq!(env.cpu.read_u32(buffer).unwrap(), 0xc000_4000);
        assert!(matches!(
            then(&mut env, adv_machine::Resume::Returned(S_OK)),
            Outcome::Return(S_OK)
        ));
        assert_eq!(state(&mut env).allocators[&allocator].free, [args[1]]);
    }
}
