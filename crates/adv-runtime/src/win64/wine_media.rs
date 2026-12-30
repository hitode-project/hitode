//! Win64 Wine 11 `winegstreamer.dll` Unix call table over host media workers.
//!
//! PE `winegstreamer.dll` and its Media Foundation / DirectShow COM wrappers
//! stay Wine's own code; this module serves the 64-bit `WINE_UNIX_CALL` table
//! (`wg_parser_*` and `wg_transform_*`) over `adv_device::media::wine::Worker`.
//! Blocking calls return [`MediaCall::Pending`] so the cooperative Win64
//! scheduler can keep guest reader and decoder threads running concurrently.

use adv_cpu::amd64::GuestAddressSpace;
use adv_device::media::CodecFormat;
use adv_device::media::wine::{Command, Event, Info, Output, Sample, Worker};
use adv_sync::WakeEvent;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

/// Synthetic `__wine_unixlib_handle` assigned to `winegstreamer.dll`.
pub(super) const WINEGSTREAMER_UNIXLIB: u64 = 0x7fff_0000_0010;

const FAIL: u32 = 0x8000_4005;
const WRONG_STATE: u32 = 0x8004_0227;
const UNSUCCESSFUL: u32 = 0xc000_0001;
const NOT_IMPLEMENTED: u32 = 0xc000_0002;
const INVALID_PARAMETER: u32 = 0xc000_000d;
const BUFFER_SMALL: u32 = 0xc000_0023;
const NOT_FOUND: u32 = 0xc000_0225;
const NEED_INPUT: u32 = 0xc00d_6d72;
const NOT_ACCEPTING: u32 = 0xc00d_36b0;

pub(super) const AUDIO_MAJOR: [u8; 16] = [
    0x61, 0x75, 0x64, 0x73, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
pub(super) const VIDEO_MAJOR: [u8; 16] = [
    0x76, 0x69, 0x64, 0x73, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];

/// Outcome of one Win64 `winegstreamer` Unix call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MediaCall {
    Ready(u32),
    Pending,
}

struct CachedConversion {
    output: Output,
    bytes: Vec<u8>,
    len: usize,
    valid: bool,
}

const PARSER_PREFETCH: usize = 2;

struct Track {
    handle: u64,
    format: [u8; 120],
    output: Output,
    enabled: bool,
    pending: usize,
    discard: usize,
    eof: bool,
    samples: VecDeque<Sample>,
    offset: usize,
    discontinuity: bool,
}

struct Source {
    worker: Option<Worker>,
    info: Option<Info>,
    error: Option<String>,
    read: Option<(u64, u32)>,
    connected: bool,
    compressed: bool,
    tracks: Vec<Track>,
    busy: usize,
    done: bool,
    waiting: Option<u32>,
    output_type: Vec<u8>,
    output_major: Vec<u8>,
    start: u64,
    stop: Option<u64>,
}

impl Source {
    fn new(compressed: bool) -> Self {
        Self {
            worker: None,
            info: None,
            error: None,
            read: None,
            connected: false,
            compressed,
            tracks: Vec::new(),
            busy: 0,
            done: false,
            waiting: None,
            output_type: Vec::new(),
            output_major: Vec::new(),
            start: 0,
            stop: None,
        }
    }

    fn send(&self, command: Command) -> Result<(), String> {
        self.worker
            .as_ref()
            .ok_or("media worker absent")?
            .send(command)
            .map_err(|e| e.to_string())
    }
}

pub(super) struct WineMedia {
    wake: Option<WakeEvent>,
    next: u64,
    sources: HashMap<u64, Source>,
    streams: HashMap<u64, (u64, usize)>,
    cache: HashMap<u64, CachedConversion>,
}

impl WineMedia {
    pub(super) fn new() -> Self {
        Self {
            wake: WakeEvent::new().ok(),
            next: 0,
            sources: HashMap::new(),
            streams: HashMap::new(),
            cache: HashMap::new(),
        }
    }

    // The sample grabber callback has no format argument beyond the major
    // type. Only infer dimensions for an unambiguous connected parser.
    pub(super) fn renderer_format(&self, video: bool) -> Option<(u32, u32)> {
        let mut formats = self
            .sources
            .values()
            .filter(|s| s.connected)
            .flat_map(|s| &s.tracks)
            .filter_map(|t| match t.output {
                Output::Video { width, height, .. } if video => {
                    Some((width, height.unsigned_abs()))
                }
                Output::Audio { channels, rate, .. } if !video => Some((channels, rate)),
                _ => None,
            });
        let format = formats.next()?;
        formats.all(|other| other == format).then_some(format)
    }

    pub(super) fn has_active(&self) -> bool {
        !self.sources.is_empty()
    }

    pub(super) fn wait(&self, duration: Duration) {
        if let Some(wake) = &self.wake {
            let _ = wake.wait(Some(duration));
        } else {
            std::thread::sleep(duration);
        }
    }

    /// Drain worker completions without blocking.
    pub(super) fn pump(&mut self) -> bool {
        if self.sources.is_empty() {
            return false;
        }
        if let Some(wake) = &self.wake {
            let _ = wake.take_interrupt();
        }
        let mut any = false;
        for source in self.sources.values_mut() {
            while let Some(event) = source.worker.as_ref().and_then(Worker::poll) {
                any = true;
                match event {
                    Event::Read { offset, size } => source.read = Some((offset, size)),
                    Event::Ready(result) => match result {
                        Ok(info) => source.info = Some(info),
                        Err(error) => source.error = Some(error.to_string()),
                    },
                    Event::Sample(index, result) => {
                        if let Some(track) = source.tracks.get_mut(index) {
                            track.pending = track.pending.saturating_sub(1);
                            if track.discard > 0 {
                                track.discard -= 1;
                            } else {
                                match result {
                                    Ok(Some(sample))
                                        if track.enabled && source.waiting != Some(19) =>
                                    {
                                        track.samples.push_back(sample);
                                    }
                                    Ok(Some(_)) => {}
                                    Ok(None) if source.waiting != Some(19) => track.eof = true,
                                    Ok(None) => {}
                                    Err(error) if source.waiting != Some(19) => {
                                        source.error = Some(error.to_string());
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                    }
                    Event::Done(result) => {
                        source.busy = source.busy.saturating_sub(1);
                        source.done = true;
                        if let Err(error) = result {
                            source.error = Some(error.to_string());
                        }
                    }
                }
            }
        }
        any
    }

    pub(super) fn dispatch(
        &mut self,
        memory: &mut GuestAddressSpace,
        code: u32,
        args: u64,
    ) -> Result<MediaCall, String> {
        self.pump();
        self.dispatch_after_pump(memory, code, args)
    }

    /// The scheduler drains all workers once before retrying parked calls.
    pub(super) fn dispatch_after_pump(
        &mut self,
        memory: &mut GuestAddressSpace,
        code: u32,
        args: u64,
    ) -> Result<MediaCall, String> {
        match code {
            0 => Ok(MediaCall::Ready(0)),
            1..=19 => self.parser_call(memory, code, args),
            20..=29 => self.transform_call(memory, code, args),
            30..=36 => Ok(MediaCall::Ready(UNSUCCESSFUL)),
            _ => Ok(MediaCall::Ready(NOT_IMPLEMENTED)),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn ensure_tracks(&mut self, source_id: u64, source: &mut Source) {
        let Some(info) = &source.info else {
            return;
        };
        if !source.tracks.is_empty() {
            return;
        }
        for (index, track) in info.tracks.iter().enumerate() {
            let handle = self.alloc_id();
            self.streams.insert(handle, (source_id, index));
            let format = wg_format(&track.codec, source.compressed);
            let output = wg_output(&format, 0);
            let _ = source.send(Command::SetOutput(index, output));
            source.tracks.push(Track {
                handle,
                format,
                output,
                enabled: true,
                pending: 0,
                discard: 0,
                eof: false,
                samples: VecDeque::new(),
                offset: 0,
                discontinuity: true,
            });
        }
    }

    fn parser_call(
        &mut self,
        memory: &mut GuestAddressSpace,
        code: u32,
        args: u64,
    ) -> Result<MediaCall, String> {
        if code == 1 {
            let compressed = read_u8(memory, args + 8)? != 0;
            let id = self.alloc_id();
            self.sources.insert(id, Source::new(compressed));
            write_u64(memory, args, id)?;
            return Ok(MediaCall::Ready(0));
        }
        let handle = read_u64(memory, args)?;
        // A parked read can be retried on every scheduler pass. It only
        // observes the source, so leave the parser and its tracks in place.
        if code == 5 {
            let Some(source) = self.sources.get(&handle).filter(|s| s.connected) else {
                return Ok(MediaCall::Ready(WRONG_STATE));
            };
            let Some((offset, size)) = source.read else {
                return Ok(MediaCall::Pending);
            };
            write_u32(memory, args + 8, size)?;
            write_u64(memory, args + 16, offset)?;
            return Ok(MediaCall::Ready(0));
        }
        let (source_id, index) = if matches!(code, 2..=8 | 13) {
            (handle, 0)
        } else {
            match self.streams.get(&handle) {
                Some(&pair) => pair,
                None => return Ok(MediaCall::Ready(WRONG_STATE)),
            }
        };
        let Some(mut source) = self.sources.remove(&source_id) else {
            return Ok(MediaCall::Ready(WRONG_STATE));
        };
        let result = self.execute_parser(memory, code, args, source_id, index, &mut source);
        if code == 2 {
            for track in &source.tracks {
                self.streams.remove(&track.handle);
            }
        } else {
            self.sources.insert(source_id, source);
        }
        result
    }

    fn execute_parser(
        &mut self,
        memory: &mut GuestAddressSpace,
        code: u32,
        args: u64,
        source_id: u64,
        index: usize,
        source: &mut Source,
    ) -> Result<MediaCall, String> {
        let mut status = 0u32;
        match code {
            // wg_parser_destroy
            2 => {
                source.worker = None;
            }
            // wg_parser_connect: +0 parser, +8 uri, +16 file_size
            3 => {
                if source.worker.is_none() {
                    let Some(wake) = self.wake.clone() else {
                        return Ok(MediaCall::Ready(FAIL));
                    };
                    source.connected = true;
                    match Worker::parser(read_u64(memory, args + 16)?, wake) {
                        Ok(worker) => source.worker = Some(worker),
                        Err(_) => return Ok(MediaCall::Ready(FAIL)),
                    }
                }
                if source.error.is_some() {
                    return Ok(MediaCall::Ready(FAIL));
                }
                if source.info.is_none() {
                    return Ok(MediaCall::Pending);
                }
                self.ensure_tracks(source_id, source);
            }
            // wg_parser_disconnect
            4 => {
                source.connected = false;
                source.worker = None;
                for track in &mut source.tracks {
                    track.samples.clear();
                    track.eof = true;
                }
            }
            // wg_parser_push_data: +0 parser, +8 data ptr (u64), +16 size (u32)
            6 => {
                let at = read_u64(memory, args + 8)?;
                let size = read_u32(memory, args + 16)? as usize;
                let data = if at == 0 || size == 0 {
                    Vec::new()
                } else {
                    read_bytes(memory, at, size)?
                };
                source.read = None;
                if let Some(worker) = &source.worker {
                    let _ = worker.push(data);
                }
            }
            // wg_parser_get_stream_count: +0 parser, +8 out count (u32)
            7 => write_u32(memory, args + 8, source.tracks.len() as u32)?,
            // wg_parser_get_stream: +0 parser, +8 index (u32), +16 out stream (u64)
            8 => {
                let stream_idx = read_u32(memory, args + 8)? as usize;
                let Some(track) = source.tracks.get(stream_idx) else {
                    return Ok(MediaCall::Ready(INVALID_PARAMETER));
                };
                write_u64(memory, args + 16, track.handle)?;
            }
            // wg_parser_stream_get_current_format / get_codec_format: +0 stream, +8 format ptr
            9 | 10 => {
                let Some(track) = source.tracks.get(index) else {
                    return Ok(MediaCall::Ready(WRONG_STATE));
                };
                let fmt = if code == 10 {
                    let Some(info) = &source.info else {
                        return Ok(MediaCall::Ready(WRONG_STATE));
                    };
                    wg_format(&info.tracks[index].codec, true)
                } else {
                    track.format
                };
                write_bytes(memory, read_u64(memory, args + 8)?, &fmt)?;
            }
            // wg_parser_stream_enable: +0 stream, +8 format ptr
            11 => {
                let format = read_bytes(memory, read_u64(memory, args + 8)?, 120)?;
                let output = wg_output(&format, 0);
                let Some(track) = source.tracks.get_mut(index) else {
                    return Ok(MediaCall::Ready(WRONG_STATE));
                };
                track.output = output;
                track.enabled = true;
                track.format.copy_from_slice(&format);
                let _ = source.send(Command::SetOutput(index, output));
            }
            // wg_parser_stream_disable: +0 stream
            12 => {
                if let Some(track) = source.tracks.get_mut(index) {
                    track.enabled = false;
                    track.samples.clear();
                    track.discard = track.pending;
                }
            }
            // wg_parser_stream_get_buffer: +0 parser, +8 stream, +16 buffer ptr
            13 => {
                if source.waiting == Some(19) {
                    return Ok(MediaCall::Pending);
                }
                if source.error.is_some() {
                    return Ok(MediaCall::Ready(FAIL));
                }
                let stream_handle = read_u64(memory, args + 8)?;
                let selected =
                    if stream_handle != 0 {
                        let Some(&(_, stream_idx)) = self.streams.get(&stream_handle) else {
                            return Ok(MediaCall::Ready(WRONG_STATE));
                        };
                        request_sample(source, stream_idx)?;
                        if source.tracks[stream_idx].samples.is_empty()
                            && source.tracks[stream_idx].pending > 0
                        {
                            return Ok(MediaCall::Pending);
                        }
                        source.tracks[stream_idx]
                            .enabled
                            .then(|| {
                                source.tracks[stream_idx]
                                    .samples
                                    .front()
                                    .map(|_| stream_idx)
                            })
                            .flatten()
                    } else {
                        for i in 0..source.tracks.len() {
                            request_sample(source, i)?;
                        }
                        if source.tracks.iter().any(|track| {
                            track.enabled && track.samples.is_empty() && track.pending > 0
                        }) {
                            return Ok(MediaCall::Pending);
                        }
                        source
                            .tracks
                            .iter()
                            .enumerate()
                            .filter(|(_, track)| track.enabled)
                            .filter_map(|(i, track)| track.samples.front().map(|s| (i, s.pts)))
                            .min_by_key(|(_, pts)| *pts)
                            .map(|(i, _)| i)
                    };
                if let Some(stream_idx) = selected {
                    if source.stop.is_some_and(|stop| {
                        source.tracks[stream_idx].samples.front().unwrap().pts >= stop as i64
                    }) {
                        source.tracks[stream_idx].samples.clear();
                        source.tracks[stream_idx].eof = true;
                        return Ok(MediaCall::Ready(1));
                    }
                    let track = &source.tracks[stream_idx];
                    let sample = track.samples.front().unwrap();
                    let out = read_u64(memory, args + 16)?;
                    write_u64(memory, out, sample.pts.max(0) as u64)?;
                    let duration = if sample.duration > 0 {
                        sample.duration as u64
                    } else {
                        match &source.info.as_ref().unwrap().tracks[stream_idx].codec {
                            CodecFormat::Video { frame_100ns, .. } => *frame_100ns,
                            _ => 0,
                        }
                    };
                    write_u64(memory, out + 8, duration)?;
                    let size = sample.size(track.output).map_err(|e| e.to_string())? as u32;
                    write_u32(memory, out + 16, size)?;
                    write_u32(memory, out + 20, stream_idx as u32)?;
                    write_bytes(
                        memory,
                        out + 24,
                        &[
                            u8::from(track.discontinuity),
                            0,
                            u8::from(!sample.key),
                            1,
                            u8::from(duration > 0),
                            0,
                            0,
                            0,
                        ],
                    )?;
                } else {
                    status = 1;
                }
            }
            // wg_parser_stream_copy_buffer: +0 stream, +8 data ptr, +16 offset (u32), +20 size (u32)
            14 => {
                let Some(track) = source.tracks.get(index) else {
                    return Ok(MediaCall::Ready(WRONG_STATE));
                };
                if let Some(sample) = track.samples.front() {
                    let dst = read_u64(memory, args + 8)?;
                    let offset = read_u32(memory, args + 16)? as usize;
                    let size = read_u32(memory, args + 20)? as usize;
                    if let Some(bytes) = sample.bytes(track.output) {
                        if offset.saturating_add(size) > bytes.len() {
                            status = INVALID_PARAMETER;
                        } else {
                            write_bytes(memory, dst, &bytes[offset..offset + size])?;
                        }
                    } else {
                        let full_size = sample.size(track.output).map_err(|e| e.to_string())?;
                        if offset.saturating_add(size) > full_size {
                            status = INVALID_PARAMETER;
                        } else if offset == 0 && size == full_size {
                            if let Some(window) = memory.window_bytes_mut(dst, size) {
                                sample
                                    .copy(track.output, window)
                                    .map_err(|e| e.to_string())?;
                            } else {
                                let mut data = vec![0u8; full_size];
                                sample
                                    .copy(track.output, &mut data)
                                    .map_err(|e| e.to_string())?;
                                write_bytes(memory, dst, &data)?;
                            }
                        } else {
                            let mut data = vec![0u8; full_size];
                            sample
                                .copy(track.output, &mut data)
                                .map_err(|e| e.to_string())?;
                            write_bytes(memory, dst, &data[offset..offset + size])?;
                        }
                    }
                } else {
                    status = WRONG_STATE;
                }
            }
            // wg_parser_stream_release_buffer
            15 => {
                if let Some(track) = source.tracks.get_mut(index) {
                    track.samples.pop_front();
                    track.discontinuity = false;
                }
                if index < source.tracks.len() && source.waiting != Some(19) {
                    let _ = request_sample(source, index);
                }
            }
            // wg_parser_stream_notify_qos
            16 => {}
            // wg_parser_stream_get_duration: +0 stream, +8 out duration (u64)
            17 => {
                let duration = source.info.as_ref().map_or(0, |info| info.duration);
                write_u64(memory, args + 8, duration)?;
            }
            // wg_parser_stream_get_tag: +0 stream, +8 tag (u64), +16 buffer ptr, +24 size_ptr
            18 => {
                let tag = read_u64(memory, args + 8)?;
                if tag > 1 {
                    status = INVALID_PARAMETER;
                } else if let Some(track) = source.info.as_ref().and_then(|i| i.tracks.get(index)) {
                    if let Some(value) = if tag == 0 {
                        &track.language
                    } else {
                        &track.name
                    } {
                        let needed = value.len() as u32 + 1;
                        let size_ptr = read_u64(memory, args + 24)?;
                        if read_u32(memory, size_ptr)? < needed {
                            write_u32(memory, size_ptr, needed)?;
                            status = BUFFER_SMALL;
                        } else {
                            let mut bytes = value.as_bytes().to_vec();
                            bytes.push(0);
                            write_bytes(memory, read_u64(memory, args + 16)?, &bytes)?;
                        }
                    } else {
                        status = NOT_FOUND;
                    }
                } else {
                    status = NOT_FOUND;
                }
            }
            // wg_parser_stream_seek: +0 stream, +8 rate, +16 start_pos, +24 stop_pos, +32 start_flags, +36 stop_flags
            19 => {
                if source.waiting == Some(code) && source.done {
                    source.done = false;
                    source.waiting = None;
                } else if source.busy != 0 {
                    return Ok(MediaCall::Pending);
                } else {
                    if read_u32(memory, args + 32)? & 3 != 0 {
                        source.start = read_u64(memory, args + 16)?;
                    }
                    if read_u32(memory, args + 36)? & 3 != 0 {
                        source.stop = Some(read_u64(memory, args + 24)?);
                    }
                    source.send(Command::Seek(source.start))?;
                    source.busy = 1;
                    source.done = false;
                    source.waiting = Some(code);
                    for track in &mut source.tracks {
                        track.samples.clear();
                        track.discard = track.pending;
                        track.eof = false;
                        track.discontinuity = true;
                    }
                    return Ok(MediaCall::Pending);
                }
            }
            _ => unreachable!(),
        }
        Ok(MediaCall::Ready(status))
    }

    fn transform_call(
        &mut self,
        memory: &mut GuestAddressSpace,
        code: u32,
        args: u64,
    ) -> Result<MediaCall, String> {
        if code == 20 {
            return self.transform_create(memory, args);
        }
        let handle = read_u64(memory, args)?;
        let Some(mut source) = self.sources.remove(&handle) else {
            return Ok(MediaCall::Ready(UNSUCCESSFUL));
        };
        let result = self.execute_transform(memory, handle, code, args, &mut source);
        if code == 21 {
            self.cache.remove(&handle);
        } else {
            self.sources.insert(handle, source);
        }
        result
    }

    // wg_transform_create: +0 out transform, +8 input_type (32B), +40 output_type (32B), +72 align (u32)
    fn transform_create(
        &mut self,
        memory: &mut GuestAddressSpace,
        args: u64,
    ) -> Result<MediaCall, String> {
        let existing = read_u64(memory, args)?;
        if let Some(source) = self.sources.get(&existing) {
            if source.error.is_some() {
                self.sources.remove(&existing);
                return Ok(MediaCall::Ready(UNSUCCESSFUL));
            }
            if source.info.is_some() {
                return Ok(MediaCall::Ready(0));
            }
            return Ok(MediaCall::Pending);
        }
        let Ok((codec, _, _, _)) = parse_media_type(memory, args + 8) else {
            return Ok(MediaCall::Ready(UNSUCCESSFUL));
        };
        let Ok((_, mut output, major, data)) = parse_media_type(memory, args + 40) else {
            return Ok(MediaCall::Ready(UNSUCCESSFUL));
        };
        if let Output::Video { align, .. } = &mut output {
            *align = read_u32(memory, args + 72)? + 1;
        }
        let Some(wake) = self.wake.clone() else {
            return Ok(MediaCall::Ready(UNSUCCESSFUL));
        };
        let worker = match Worker::transform(codec, wake) {
            Ok(worker) => worker,
            Err(_) => return Ok(MediaCall::Ready(UNSUCCESSFUL)),
        };
        let _ = worker.send(Command::SetOutput(0, output));
        let mut source = Source::new(false);
        source.worker = Some(worker);
        source.tracks.push(Track {
            handle: 0,
            format: [0; 120],
            output,
            enabled: true,
            pending: 0,
            discard: 0,
            eof: false,
            samples: VecDeque::new(),
            offset: 0,
            discontinuity: true,
        });
        source.output_type = data;
        source.output_major = major;
        let handle = self.alloc_id();
        self.sources.insert(handle, source);
        write_u64(memory, args, handle)?;
        Ok(MediaCall::Pending)
    }

    fn execute_transform(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        code: u32,
        args: u64,
        source: &mut Source,
    ) -> Result<MediaCall, String> {
        let mut status = 0u32;
        match code {
            // wg_transform_destroy
            21 => source.worker = None,
            // wg_transform_get_output_type: +0 transform, +8 major (16B), +24 size (u32), +32 data ptr (u64)
            22 => {
                let size = source.output_type.len() as u32;
                let capacity = read_u32(memory, args + 24)?;
                write_u32(memory, args + 24, size)?;
                write_bytes(memory, args + 8, &source.output_major)?;
                if capacity < size {
                    status = BUFFER_SMALL;
                } else {
                    write_bytes(memory, read_u64(memory, args + 32)?, &source.output_type)?;
                }
            }
            // wg_transform_set_output_type: +0 transform, +8 media_type (32B)
            23 => {
                let (_, output, major, data) = parse_media_type(memory, args + 8)?;
                source.tracks[0].output = output;
                source.output_major = major;
                source.output_type = data;
                let _ = source.send(Command::SetOutput(0, output));
                if let Some(entry) = self.cache.get_mut(&handle) {
                    entry.valid = false;
                }
            }
            // wg_transform_push_data: +0 transform, +8 sample ptr, +16 out result (u32)
            24 => {
                let sample = read_u64(memory, args + 8)?;
                if source.busy != 0 || source.tracks[0].samples.len() >= 3 {
                    write_u32(memory, args + 16, NOT_ACCEPTING)?;
                } else {
                    let flags = read_u32(memory, sample + 20)?;
                    let pts = (flags & 2 != 0)
                        .then(|| read_u64(memory, sample))
                        .transpose()?
                        .map(|v| v as i64);
                    let duration = if flags & 4 != 0 {
                        read_u64(memory, sample + 8)? as i64
                    } else {
                        0
                    };
                    let size = read_u32(memory, sample + 28)? as usize;
                    let data_ptr = read_u64(memory, sample + 32)?;
                    let data = if size == 0 {
                        Vec::new()
                    } else {
                        read_bytes(memory, data_ptr, size)?
                    };
                    source.send(Command::Decode(data, pts, duration))?;
                    source.busy += 1;
                    write_u32(memory, args + 16, 0)?;
                }
            }
            // wg_transform_read_data: +0 transform, +8 sample ptr, +16 out result (u32)
            25 => {
                if source.busy != 0 {
                    return Ok(MediaCall::Pending);
                }
                let at = read_u64(memory, args + 8)?;
                if source.error.is_some() {
                    return Ok(MediaCall::Ready(UNSUCCESSFUL));
                }
                let track = &mut source.tracks[0];
                if let Some(sample) = track.samples.front() {
                    let output = track.output;
                    let pts = sample.pts.max(0) as u64;
                    let duration = sample.duration.max(0) as u64;
                    let key = sample.key;
                    let max = read_u32(memory, at + 24)? as usize;
                    let dest = read_u64(memory, at + 32)?;
                    let (count, incomplete) = if let Some(bytes) = sample.bytes(output) {
                        let size = bytes.len();
                        let count = max.min(size.saturating_sub(track.offset));
                        write_bytes(memory, dest, &bytes[track.offset..track.offset + count])?;
                        track.offset += count;
                        (count, track.offset != size)
                    } else {
                        let mut cached =
                            self.cache
                                .remove(&handle)
                                .unwrap_or_else(|| CachedConversion {
                                    output,
                                    bytes: Vec::new(),
                                    len: 0,
                                    valid: false,
                                });
                        if !cached.valid || cached.output != output || track.offset == 0 {
                            let needed = sample.size(output).map_err(|e| e.to_string())?;
                            cached.bytes.resize(needed, 0);
                            cached.len = sample
                                .copy(output, &mut cached.bytes[..needed])
                                .map_err(|e| e.to_string())?;
                            cached.output = output;
                            cached.valid = true;
                        }
                        let size = cached.len;
                        let count = max.min(size.saturating_sub(track.offset));
                        let write_res = write_bytes(
                            memory,
                            dest,
                            &cached.bytes[track.offset..track.offset + count],
                        );
                        let incomplete = if write_res.is_ok() {
                            track.offset += count;
                            track.offset != size
                        } else {
                            true
                        };
                        if !incomplete {
                            cached.valid = false;
                        }
                        self.cache.insert(handle, cached);
                        write_res?;
                        (count, incomplete)
                    };
                    write_u64(memory, at, pts)?;
                    write_u64(memory, at + 8, duration)?;
                    write_u32(
                        memory,
                        at + 20,
                        u32::from(incomplete) | 2 | 4 | if key { 8 } else { 0 },
                    )?;
                    write_u32(memory, at + 28, count as u32)?;
                    if !incomplete {
                        track.samples.pop_front();
                        track.offset = 0;
                    }
                    write_u32(memory, args + 16, 0)?;
                } else {
                    write_u32(memory, at + 28, 0)?;
                    write_u32(memory, args + 16, NEED_INPUT)?;
                }
            }
            // wg_transform_get_status: +0 transform, +8 out accepts_input (u32)
            26 => write_u32(
                memory,
                args + 8,
                u32::from(source.busy == 0 && source.tracks[0].samples.len() < 3),
            )?,
            // wg_transform_drain (27) / wg_transform_flush (28)
            27 | 28 => {
                if source.waiting == Some(code) && source.done {
                    source.done = false;
                    source.waiting = None;
                } else if source.busy != 0 {
                    return Ok(MediaCall::Pending);
                } else {
                    source.send(if code == 27 {
                        Command::Drain
                    } else {
                        Command::Flush
                    })?;
                    if code == 28 {
                        source.tracks[0].samples.clear();
                        source.tracks[0].offset = 0;
                        if let Some(entry) = self.cache.get_mut(&handle) {
                            entry.valid = false;
                        }
                    }
                    source.busy += 1;
                    source.done = false;
                    source.waiting = Some(code);
                    return Ok(MediaCall::Pending);
                }
            }
            // wg_transform_notify_qos
            29 => {}
            _ => unreachable!(),
        }
        Ok(MediaCall::Ready(status))
    }
}

fn request_sample(source: &mut Source, index: usize) -> Result<(), String> {
    let track = &mut source.tracks[index];
    let live_pending = track.pending.saturating_sub(track.discard);
    if track.enabled && !track.eof && live_pending == 0 && track.samples.len() < PARSER_PREFETCH {
        track.pending += 1;
        let compressed = matches!(track.output, Output::Compressed);
        source.send(Command::Next(index, compressed))?;
    }
    Ok(())
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn put(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn extra(format: &mut [u8], length: usize, at: usize, bytes: &[u8]) {
    let size = bytes.len().min(64);
    put(format, length, size as u32);
    format[at..at + size].copy_from_slice(&bytes[..size]);
}

fn wg_format(codec: &CodecFormat, compressed: bool) -> [u8; 120] {
    let mut out = [0u8; 120];
    match codec {
        CodecFormat::Video {
            fourcc,
            width,
            height,
            frame_100ns,
            extradata,
            ..
        } => {
            let major = match (compressed, *fourcc) {
                (true, 0x31564d57 | 0x32564d57 | 0x33564d57 | 0x31435657 | 0x41564d57) => 8,
                (true, 0x34363248 | 0x31637661) => 7,
                (true, 0x64697663) => 6,
                (true, 0x3167706d) => 10,
                _ => 5,
            };
            put(&mut out, 0, major);
            put(
                &mut out,
                4,
                if major == 5 {
                    8
                } else if major == 8 {
                    match *fourcc {
                        0x31564d57 => 15,
                        0x32564d57 => 16,
                        0x33564d57 => 17,
                        0x41564d57 => 18,
                        _ => 19,
                    }
                } else {
                    0
                },
            );
            put(&mut out, 8, *width);
            put(&mut out, 12, *height);
            put(
                &mut out,
                16,
                if *frame_100ns == 0 { 25 } else { 10_000_000 },
            );
            put(
                &mut out,
                20,
                if *frame_100ns == 0 {
                    1
                } else {
                    *frame_100ns as u32
                },
            );
            extra(&mut out, 52, 56, extradata);
        }
        CodecFormat::Audio {
            format_tag,
            rate,
            channels,
            block_align,
            bits,
            bytes_per_second,
            extradata,
        } => {
            let major = if !compressed {
                1
            } else {
                match *format_tag {
                    0x50 | 0x55 => 2,
                    0xff | 0x1610 => 3,
                    0x160..=0x164 => 4,
                    _ => 1,
                }
            };
            put(&mut out, 0, major);
            put(&mut out, 4, if major == 1 { 2 } else { 0 });
            put(&mut out, 8, u32::from(*channels));
            put(&mut out, 16, *rate);
            put(&mut out, 20, *bytes_per_second * 8);
            put(&mut out, 24, u32::from(*bits));
            put(&mut out, 28, u32::from(*block_align));
            put(
                &mut out,
                32,
                if major == 4 {
                    u32::from(*format_tag) - 0x15f
                } else {
                    0
                },
            );
            put(&mut out, 36, if *format_tag == 0x55 { 3 } else { 2 });
            extra(&mut out, 44, 48, extradata);
        }
    }
    out
}

fn wg_output(format: &[u8], align: u32) -> Output {
    match word(format, 0) {
        1 => Output::Audio {
            sample: word(format, 4),
            channels: word(format, 8),
            rate: word(format, 16),
        },
        5 => Output::Video {
            pixel: word(format, 4),
            width: word(format, 8),
            height: word(format, 12) as i32,
            align,
        },
        _ => Output::Compressed,
    }
}

/// Parses a 64-bit `wg_media_type` (+0 major 16B, +16 size u32, +24 data ptr u64).
fn parse_media_type(
    memory: &GuestAddressSpace,
    at: u64,
) -> Result<(CodecFormat, Output, Vec<u8>, Vec<u8>), String> {
    let major = read_bytes(memory, at, 16)?;
    let size = read_u32(memory, at + 16)? as usize;
    let data_ptr = read_u64(memory, at + 24)?;
    let data = read_bytes(memory, data_ptr, size)?;
    if major == AUDIO_MAJOR && data.len() >= 18 {
        let tag = word(&data, 0) as u16;
        let channels = word(&data, 0) >> 16;
        let rate = word(&data, 4);
        let bits = u32::from(u16::from_le_bytes(data[14..16].try_into().unwrap()));
        let codec = CodecFormat::Audio {
            format_tag: tag,
            channels: channels as u16,
            rate,
            block_align: word(&data, 12) as u16,
            bits: bits as u16,
            bytes_per_second: word(&data, 8),
            extradata: data[if tag == 0x1610 && data.len() >= 30 {
                30
            } else if tag == 0x50 && data.len() >= 40 {
                40
            } else {
                18.min(data.len())
            }..]
                .to_vec(),
        };
        let sample = match (tag, bits) {
            (1, 8) => 1,
            (1, 16) => 2,
            (1, 24) => 3,
            (1, 32) => 4,
            (3, 32) => 5,
            (3, 64) => 6,
            _ => 0,
        };
        Ok((
            codec,
            Output::Audio {
                sample,
                channels,
                rate,
            },
            major,
            data,
        ))
    } else if major == VIDEO_MAJOR && data.len() >= 176 {
        let width = word(&data, 8);
        let mut height = word(&data, 12) as i32;
        if word(&data, 112) & 0x0008_0000 != 0 {
            height = -height.abs();
        }
        let fourcc = word(&data, 120);
        let codec = CodecFormat::Video {
            fourcc,
            width,
            height: height.unsigned_abs(),
            bit_count: 24,
            frame_100ns: if word(&data, 48) == 0 {
                0
            } else {
                u64::from(word(&data, 52)) * 10_000_000 / u64::from(word(&data, 48))
            },
            extradata: if fourcc == 0xe436eb81 {
                data.get(200..).unwrap_or_default().to_vec()
            } else {
                data[176..].to_vec()
            },
        };
        let pixel = match fourcc {
            0x3231564e => 9,
            0x30323449 => 8,
            0x32315659 => 13,
            0x32595559 => 12,
            0x59565955 => 11,
            0x00000016 => 2,
            0x00000015 => 1,
            0x00000014 => 3,
            0x00000017 => 5,
            0x00000018 => 4,
            _ => 0,
        };
        Ok((
            codec,
            Output::Video {
                pixel,
                width,
                height,
                align: 0,
            },
            major,
            data,
        ))
    } else {
        Err("unsupported media major type".into())
    }
}

fn read_u8(memory: &GuestAddressSpace, address: u64) -> Result<u8, String> {
    let mut b = [0u8; 1];
    memory
        .read(address, &mut b)
        .map_err(|error| format!("{error:?}"))?;
    Ok(b[0])
}

fn read_u32(memory: &GuestAddressSpace, address: u64) -> Result<u32, String> {
    let mut b = [0u8; 4];
    memory
        .read(address, &mut b)
        .map_err(|error| format!("{error:?}"))?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(memory: &GuestAddressSpace, address: u64) -> Result<u64, String> {
    let mut b = [0u8; 8];
    memory
        .read(address, &mut b)
        .map_err(|error| format!("{error:?}"))?;
    Ok(u64::from_le_bytes(b))
}

fn read_bytes(memory: &GuestAddressSpace, address: u64, len: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len];
    if len != 0 {
        memory
            .read(address, &mut buf)
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(buf)
}

fn write_u32(memory: &mut GuestAddressSpace, address: u64, value: u32) -> Result<(), String> {
    memory
        .write(address, &value.to_le_bytes())
        .map_err(|error| format!("{error:?}"))
}

fn write_u64(memory: &mut GuestAddressSpace, address: u64, value: u64) -> Result<(), String> {
    memory
        .write(address, &value.to_le_bytes())
        .map_err(|error| format!("{error:?}"))
}

fn write_bytes(memory: &mut GuestAddressSpace, address: u64, bytes: &[u8]) -> Result<(), String> {
    if !bytes.is_empty() {
        memory
            .write(address, bytes)
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::amd64::Permissions;

    #[test]
    fn init_and_parser_lifecycle_work_without_media_feature() {
        let mut memory = GuestAddressSpace::new(256);
        memory
            .map_zeroed(
                0x10_0000,
                4096,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let mut media = WineMedia::new();
        assert_eq!(
            media.dispatch(&mut memory, 0, 0).unwrap(),
            MediaCall::Ready(0)
        );
        // wg_parser_create(compressed=true)
        write_bytes(&mut memory, 0x10_0008, &[1]).unwrap();
        assert_eq!(
            media.dispatch(&mut memory, 1, 0x10_0000).unwrap(),
            MediaCall::Ready(0)
        );
        let parser = read_u64(&memory, 0x10_0000).unwrap();
        assert_ne!(parser, 0);
        // spec: EXEC-AMD64-61
        // Retrying a parked read must preserve it until the guest pushes data.
        media.sources.get_mut(&parser).unwrap().connected = true;
        assert_eq!(
            media
                .dispatch_after_pump(&mut memory, 5, 0x10_0000)
                .unwrap(),
            MediaCall::Pending
        );
        media.sources.get_mut(&parser).unwrap().read = Some((0x1_0000_1000, 256));
        for _ in 0..2 {
            assert_eq!(
                media
                    .dispatch_after_pump(&mut memory, 5, 0x10_0000)
                    .unwrap(),
                MediaCall::Ready(0)
            );
            assert_eq!(read_u32(&memory, 0x10_0008).unwrap(), 256);
            assert_eq!(read_u64(&memory, 0x10_0010).unwrap(), 0x1_0000_1000);
        }
        assert_eq!(
            media.dispatch(&mut memory, 4, 0x10_0000).unwrap(),
            MediaCall::Ready(0)
        );
        assert_eq!(
            media
                .dispatch_after_pump(&mut memory, 5, 0x10_0000)
                .unwrap(),
            MediaCall::Ready(WRONG_STATE)
        );
        // wg_parser_destroy
        assert_eq!(
            media.dispatch(&mut memory, 2, 0x10_0000).unwrap(),
            MediaCall::Ready(0)
        );
        assert!(!media.has_active());
    }

    #[cfg(feature = "media")]
    #[test]
    fn parser_decodes_synthetic_mp4_over_win64_unix_abi() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/media/synthetic.mp4");
        let file = std::fs::read(&fixture).expect("synthetic mp4 fixture");
        let mut memory = GuestAddressSpace::new(256);
        memory
            .map_zeroed(
                0x10_0000,
                0x4_0000,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let mut media = WineMedia::new();

        // 1. wg_parser_create(unlimited_buffering = 0 -> decoded output)
        let create_args = 0x10_0000;
        assert_eq!(
            media.dispatch(&mut memory, 1, create_args).unwrap(),
            MediaCall::Ready(0)
        );
        let parser = read_u64(&memory, create_args).unwrap();

        // 2. Cooperative connect + reader loop
        let connect_args = 0x10_0100;
        write_u64(&mut memory, connect_args, parser).unwrap();
        write_u64(&mut memory, connect_args + 16, file.len() as u64).unwrap();
        let read_args = 0x10_0200;
        let push_args = 0x10_0300;
        let io_buf = 0x11_0000;

        let mut connected = false;
        for _ in 0..2000 {
            if let MediaCall::Ready(status) = media.dispatch(&mut memory, 3, connect_args).unwrap()
            {
                assert_eq!(status, 0);
                connected = true;
                break;
            }
            write_u64(&mut memory, read_args, parser).unwrap();
            if let MediaCall::Ready(0) = media.dispatch(&mut memory, 5, read_args).unwrap() {
                let size = read_u32(&memory, read_args + 8).unwrap() as usize;
                let offset = read_u64(&memory, read_args + 16).unwrap() as usize;
                let chunk = if offset < file.len() {
                    let end = offset.saturating_add(size).min(file.len());
                    &file[offset..end]
                } else {
                    &[]
                };
                write_bytes(&mut memory, io_buf, chunk).unwrap();
                write_u64(&mut memory, push_args, parser).unwrap();
                write_u64(
                    &mut memory,
                    push_args + 8,
                    if chunk.is_empty() { 0 } else { io_buf },
                )
                .unwrap();
                write_u32(&mut memory, push_args + 16, chunk.len() as u32).unwrap();
                assert_eq!(
                    media.dispatch(&mut memory, 6, push_args).unwrap(),
                    MediaCall::Ready(0)
                );
            } else {
                media.wait(Duration::from_millis(1));
            }
        }
        assert!(connected, "wg_parser_connect timed out");

        // 3. Query stream count & stream 0 format
        let count_args = 0x10_0400;
        write_u64(&mut memory, count_args, parser).unwrap();
        assert_eq!(
            media.dispatch(&mut memory, 7, count_args).unwrap(),
            MediaCall::Ready(0)
        );
        let count = read_u32(&memory, count_args + 8).unwrap();
        assert!(count >= 1);

        let stream_args = 0x10_0500;
        write_u64(&mut memory, stream_args, parser).unwrap();
        write_u32(&mut memory, stream_args + 8, 0).unwrap();
        assert_eq!(
            media.dispatch(&mut memory, 8, stream_args).unwrap(),
            MediaCall::Ready(0)
        );
        let stream = read_u64(&memory, stream_args + 16).unwrap();
        assert_ne!(stream, 0);

        let fmt_buf = 0x10_0600;
        let fmt_args = 0x10_0700;
        write_u64(&mut memory, fmt_args, stream).unwrap();
        write_u64(&mut memory, fmt_args + 8, fmt_buf).unwrap();
        assert_eq!(
            media.dispatch(&mut memory, 9, fmt_args).unwrap(),
            MediaCall::Ready(0)
        );
        let major = read_u32(&memory, fmt_buf).unwrap();
        assert!(major == 1 || major == 5);

        // 4. Pull first decoded sample buffer
        let buf_meta = 0x10_0800;
        let get_buf_args = 0x10_0900;
        write_u64(&mut memory, get_buf_args, parser).unwrap();
        write_u64(&mut memory, get_buf_args + 8, stream).unwrap();
        write_u64(&mut memory, get_buf_args + 16, buf_meta).unwrap();
        let mut got_sample = false;
        for _ in 0..2000 {
            if let MediaCall::Ready(status) = media.dispatch(&mut memory, 13, get_buf_args).unwrap()
            {
                assert_eq!(status, 0);
                got_sample = true;
                break;
            }
            write_u64(&mut memory, read_args, parser).unwrap();
            if let MediaCall::Ready(0) = media.dispatch(&mut memory, 5, read_args).unwrap() {
                let size = read_u32(&memory, read_args + 8).unwrap() as usize;
                let offset = read_u64(&memory, read_args + 16).unwrap() as usize;
                let chunk = if offset < file.len() {
                    let end = offset.saturating_add(size).min(file.len());
                    &file[offset..end]
                } else {
                    &[]
                };
                write_bytes(&mut memory, io_buf, chunk).unwrap();
                write_u64(&mut memory, push_args, parser).unwrap();
                write_u64(
                    &mut memory,
                    push_args + 8,
                    if chunk.is_empty() { 0 } else { io_buf },
                )
                .unwrap();
                write_u32(&mut memory, push_args + 16, chunk.len() as u32).unwrap();
                media.dispatch(&mut memory, 6, push_args).unwrap();
            } else {
                media.wait(Duration::from_millis(1));
            }
        }
        assert!(got_sample, "wg_parser_stream_get_buffer timed out");
        let sample_size = read_u32(&memory, buf_meta + 16).unwrap();
        assert!(sample_size > 0);

        // 5. Copy and release sample, then disconnect & destroy
        let copy_args = 0x10_0a00;
        write_u64(&mut memory, copy_args, stream).unwrap();
        write_u64(&mut memory, copy_args + 8, 0x12_0000).unwrap();
        write_u32(&mut memory, copy_args + 16, 0).unwrap();
        write_u32(&mut memory, copy_args + 20, sample_size.min(4096)).unwrap();
        assert_eq!(
            media.dispatch(&mut memory, 14, copy_args).unwrap(),
            MediaCall::Ready(0)
        );
        let rel_args = 0x10_0b00;
        write_u64(&mut memory, rel_args, stream).unwrap();
        assert_eq!(
            media.dispatch(&mut memory, 15, rel_args).unwrap(),
            MediaCall::Ready(0)
        );
        assert_eq!(
            media.dispatch(&mut memory, 4, connect_args).unwrap(),
            MediaCall::Ready(0)
        );
        assert_eq!(
            media.dispatch(&mut memory, 2, connect_args).unwrap(),
            MediaCall::Ready(0)
        );
        assert!(!media.has_active());
    }
}
