//! Demand-driven container and sample workers for host media interfaces.
//! AVIO asks the execution owner for bytes; only the worker waits for replies.
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, mpsc};

use adv_sync::WakeEvent;
use ff::{codec, format, frame, media};
use ffmpeg_next as ff;

use super::super::audio_clock::PacketDelay;
use super::super::native::{Input, configure_video_context, transfer_hardware};
use super::super::{CodecFormat, Error};
use super::{Command, Event, Info, Output, Track};

pub struct Worker {
    commands: mpsc::Sender<Command>,
    bytes: mpsc::Sender<Vec<u8>>,
    events: mpsc::Receiver<Event>,
}

#[derive(Clone)]
struct Reader {
    length: u64,
    position: u64,
    events: mpsc::Sender<Event>,
    bytes: Arc<Mutex<mpsc::Receiver<Vec<u8>>>>,
    wake: WakeEvent,
}
impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let size = out
            .len()
            .min(self.length.saturating_sub(self.position) as usize);
        if size == 0 {
            return Ok(0);
        }
        self.events
            .send(Event::Read {
                offset: self.position,
                size: size as u32,
            })
            .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        self.wake.signal();
        let bytes = self
            .bytes
            .lock()
            .unwrap()
            .recv()
            .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        let size = size.min(bytes.len());
        out[..size].copy_from_slice(&bytes[..size]);
        self.position += size as u64;
        Ok(size)
    }
}
impl Seek for Reader {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let pos = match pos {
            SeekFrom::Start(pos) => i128::from(pos),
            SeekFrom::Current(pos) => i128::from(self.position) + i128::from(pos),
            SeekFrom::End(pos) => i128::from(self.length) + i128::from(pos),
        };
        self.position = u64::try_from(pos).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

impl Worker {
    pub fn parser(length: u64, wake: WakeEvent) -> Result<Self, Error> {
        let (commands, inbox) = mpsc::channel();
        let (events, replies) = mpsc::channel();
        let (bytes, input) = mpsc::channel();
        let reader = Reader {
            length,
            position: 0,
            events: events.clone(),
            bytes: Arc::new(Mutex::new(input)),
            wake: wake.clone(),
        };
        std::thread::Builder::new()
            .name("media-parser".into())
            .spawn(move || {
                let result = Container::open(reader);
                match result {
                    Err(error) => {
                        let _ = events.send(Event::Ready(Err(error)));
                        wake.signal();
                    }
                    Ok(mut source) => {
                        if events.send(Event::Ready(Ok(source.info.clone()))).is_err() {
                            return;
                        }
                        wake.signal();
                        let pool = Arc::new(BufferPool::default());
                        let mut outputs = vec![None; source.info.tracks.len()];
                        while let Ok(command) = inbox.recv() {
                            let event = match command {
                                Command::SetOutput(index, out) => {
                                    if let Some(slot) = outputs.get_mut(index) {
                                        *slot = (!matches!(out, Output::Compressed)).then_some(out);
                                    }
                                    continue;
                                }
                                Command::Next(index, compressed) => {
                                    let mut result = source.next(index, compressed);
                                    if !compressed
                                        && let Ok(Some(sample)) = &mut result
                                        && let Some(Some(out)) = outputs.get(index).copied()
                                    {
                                        sample.preconvert(out, &pool);
                                    }
                                    Event::Sample(index, result)
                                }
                                Command::Seek(time) => Event::Done(source.seek(time)),
                                _ => unreachable!(),
                            };
                            if events.send(event).is_err() {
                                break;
                            }
                            wake.signal();
                        }
                    }
                }
            })?;
        Ok(Self {
            commands,
            bytes,
            events: replies,
        })
    }

    pub fn transform(codec: CodecFormat, wake: WakeEvent) -> Result<Self, Error> {
        let (commands, inbox) = mpsc::channel();
        let (events, replies) = mpsc::channel();
        let (bytes, _) = mpsc::channel();
        std::thread::Builder::new()
            .name("media-transform".into())
            .spawn(move || {
                let parameters = match Decode::parameters(&codec) {
                    Ok(parameters) if codec::decoder::find(parameters.id()).is_some() => parameters,
                    Ok(_) => {
                        let _ = events.send(Event::Ready(Err(ff::Error::DecoderNotFound.into())));
                        wake.signal();
                        return;
                    }
                    Err(error) => {
                        let _ = events.send(Event::Ready(Err(error)));
                        wake.signal();
                        return;
                    }
                };
                // Wine probes decoder support before negotiating sequence headers.
                let mut decoder: Option<Decode> = None;
                let nominal = match &codec {
                    CodecFormat::Video { frame_100ns, .. } => *frame_100ns as i64,
                    _ => 0,
                };
                let mut next_pts = 0;
                let info = Info {
                    tracks: vec![Track {
                        codec,
                        language: None,
                        name: None,
                    }],
                    duration: 0,
                    mime: String::new(),
                };
                let _ = events.send(Event::Ready(Ok(info)));
                wake.signal();
                let pool = Arc::new(BufferPool::default());
                let mut output: Option<Output> = None;
                while let Ok(command) = inbox.recv() {
                    if let Command::SetOutput(_, out) = command {
                        output = (!matches!(out, Output::Compressed)).then_some(out);
                        continue;
                    }
                    let result = (|| match command {
                        Command::Decode(data, pts, duration) => {
                            if decoder.is_none() {
                                decoder = Some(Decode::open(
                                    parameters.clone(),
                                    ff::Rational(1, 10_000_000),
                                )?);
                            }
                            let mut packet = ff::Packet::copy(&data);
                            packet.set_pts(pts);
                            packet.set_duration(duration);
                            decoder.as_mut().unwrap().push(Some(&packet))
                        }
                        Command::Drain => decoder
                            .as_mut()
                            .map_or_else(|| Ok(Vec::new()), |decoder| decoder.push(None)),
                        Command::Flush => {
                            if let Some(decoder) = &mut decoder {
                                decoder.flush();
                            }
                            Ok(Vec::new())
                        }
                        _ => unreachable!(),
                    })();
                    match result {
                        Ok(frames) => {
                            for mut sample in frames {
                                sample.stamp(&mut next_pts, nominal);
                                if let Some(out) = output {
                                    sample.preconvert(out, &pool);
                                }
                                let _ = events.send(Event::Sample(0, Ok(Some(sample))));
                            }
                        }
                        Err(error) => {
                            let _ = events.send(Event::Sample(0, Err(error)));
                        }
                    }
                    if events.send(Event::Done(Ok(()))).is_err() {
                        break;
                    }
                    wake.signal();
                }
            })?;
        Ok(Self {
            commands,
            bytes,
            events: replies,
        })
    }
    pub fn send(&self, command: Command) -> Result<(), Error> {
        self.commands
            .send(command)
            .map_err(|_| Error::Decode("media worker ended".into()))
    }
    pub fn push(&self, bytes: Vec<u8>) -> Result<(), Error> {
        self.bytes
            .send(bytes)
            .map_err(|_| Error::Decode("media input ended".into()))
    }
    pub fn poll(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

const BUFFER_POOL_MIN_BYTES: usize = 64 * 1024;
const BUFFER_POOL_CAP: usize = 4;

#[derive(Default)]
struct BufferPool(Mutex<Vec<Vec<u8>>>);

impl BufferPool {
    fn take(&self, len: usize) -> Vec<u8> {
        if len >= BUFFER_POOL_MIN_BYTES
            && let Ok(mut free) = self.0.lock()
            && let Some(pos) = free.iter().position(|buf| {
                buf.capacity() >= len && buf.capacity() <= len.saturating_add(len >> 1)
            })
        {
            let mut buf = free.swap_remove(pos);
            if buf.len() != len {
                buf.clear();
                buf.resize(len, 0);
            }
            return buf;
        }
        vec![0u8; len]
    }

    fn put(&self, buf: Vec<u8>) {
        if buf.capacity() < BUFFER_POOL_MIN_BYTES {
            return;
        }
        if let Ok(mut free) = self.0.lock()
            && free.len() < BUFFER_POOL_CAP
        {
            free.push(buf);
        }
    }
}

pub struct Sample {
    pub pts: i64,
    pub duration: i64,
    pub key: bool,
    data: Data,
}
enum Data {
    Packet(Vec<u8>),
    Video(frame::Video),
    Audio(frame::Audio),
    Converted {
        output: Output,
        bytes: Vec<u8>,
        pool: Arc<BufferPool>,
        fallback: Box<Data>,
    },
}

impl Drop for Sample {
    fn drop(&mut self) {
        if let Data::Converted { bytes, pool, .. } = &mut self.data {
            let recycled = std::mem::take(bytes);
            pool.put(recycled);
        }
    }
}

fn pixel(id: u32) -> Result<format::Pixel, Error> {
    Ok(match id {
        1 => format::Pixel::BGRA,
        2 => format::Pixel::BGRZ,
        3 => format::Pixel::BGR24,
        4 => format::Pixel::RGB555LE,
        5 => format::Pixel::RGB565LE,
        6 => format::Pixel::RGBA,
        8 | 13 => format::Pixel::YUV420P,
        9 => format::Pixel::NV12,
        10 => format::Pixel::P010LE,
        11 => format::Pixel::UYVY422,
        12 => format::Pixel::YUYV422,
        14 => format::Pixel::YVYU422,
        _ => return Err(Error::Decode(format!("unsupported pixel layout {id}"))),
    })
}
const WINE_CONVERTER_CACHE_CAP: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
struct WineScalerKey {
    src_w: u32,
    src_h: u32,
    src_pixel: format::Pixel,
    dst_w: u32,
    dst_h: u32,
    dst_pixel: format::Pixel,
}

struct CachedWineScaler {
    key: WineScalerKey,
    context: ff::software::scaling::Context,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WineResamplerKey {
    src_sample: format::Sample,
    src_layout_bits: u64,
    src_channels: u16,
    src_rate: u32,
    dst_sample: format::Sample,
    dst_layout_bits: u64,
    dst_channels: u32,
    dst_rate: u32,
}

struct CachedWineResampler {
    key: WineResamplerKey,
    context: ff::software::resampling::Context,
}

thread_local! {
    static WINE_SCALER: std::cell::RefCell<Vec<CachedWineScaler>> = const { std::cell::RefCell::new(Vec::new()) };
    static WINE_RESAMPLER: std::cell::RefCell<Vec<CachedWineResampler>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn with_wine_scaler<R>(
    src_w: u32,
    src_h: u32,
    src_pixel: format::Pixel,
    dst_w: u32,
    dst_h: u32,
    dst_pixel: format::Pixel,
    run: impl FnOnce(&mut ff::software::scaling::Context) -> R,
) -> Result<R, Error> {
    let key = WineScalerKey {
        src_w,
        src_h,
        src_pixel,
        dst_w,
        dst_h,
        dst_pixel,
    };
    WINE_SCALER.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(pos) = cache.iter().position(|cached| cached.key == key) {
            let entry = cache.remove(pos);
            cache.push(entry);
        } else {
            let context = ff::software::scaling::Context::get(
                src_pixel,
                src_w,
                src_h,
                dst_pixel,
                dst_w,
                dst_h,
                ff::software::scaling::Flags::BILINEAR,
            )
            .map_err(|_| Error::Decode("video conversion failed".into()))?;
            if cache.len() >= WINE_CONVERTER_CACHE_CAP {
                cache.remove(0);
            }
            cache.push(CachedWineScaler { key, context });
        }
        Ok(run(&mut cache.last_mut().unwrap().context))
    })
}

struct WineResamplerSpec {
    src_sample: format::Sample,
    src_layout: ff::ChannelLayout,
    src_channels: u16,
    src_rate: u32,
    dst_sample: format::Sample,
    dst_layout: ff::ChannelLayout,
    dst_channels: u32,
    dst_rate: u32,
}

fn with_wine_resampler<R>(
    spec: WineResamplerSpec,
    run: impl FnOnce(&mut ff::software::resampling::Context) -> R,
) -> Result<R, Error> {
    // Only reuse cached SwrContexts for stateless format/channel conversions
    // (`src_rate == dst_rate`). Rate-changing SwrContexts retain FIR filter
    // history and internal delay FIFOs across calls, which would bleed audio
    // across independent streams/seeks and accumulate delay past `Sample::size`.
    if spec.src_rate != spec.dst_rate {
        let mut context = ff::software::resampling::Context::get(
            spec.src_sample,
            spec.src_layout,
            spec.src_rate,
            spec.dst_sample,
            spec.dst_layout,
            spec.dst_rate,
        )?;
        return Ok(run(&mut context));
    }
    let key = WineResamplerKey {
        src_sample: spec.src_sample,
        src_layout_bits: spec.src_layout.bits(),
        src_channels: spec.src_channels,
        src_rate: spec.src_rate,
        dst_sample: spec.dst_sample,
        dst_layout_bits: spec.dst_layout.bits(),
        dst_channels: spec.dst_channels,
        dst_rate: spec.dst_rate,
    };
    WINE_RESAMPLER.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(pos) = cache.iter().position(|cached| cached.key == key) {
            let entry = cache.remove(pos);
            cache.push(entry);
        } else {
            let context = ff::software::resampling::Context::get(
                spec.src_sample,
                spec.src_layout,
                spec.src_rate,
                spec.dst_sample,
                spec.dst_layout,
                spec.dst_rate,
            )?;
            if cache.len() >= WINE_CONVERTER_CACHE_CAP {
                cache.remove(0);
            }
            cache.push(CachedWineResampler { key, context });
        }
        Ok(run(&mut cache.last_mut().unwrap().context))
    })
}

fn audio(id: u32) -> Result<format::Sample, Error> {
    use format::sample::Type::Packed;
    Ok(match id {
        1 => format::Sample::U8(Packed),
        2 => format::Sample::I16(Packed),
        4 => format::Sample::I32(Packed),
        5 => format::Sample::F32(Packed),
        6 => format::Sample::F64(Packed),
        _ => return Err(Error::Decode(format!("unsupported sample layout {id}"))),
    })
}
impl Sample {
    fn stamp(&mut self, next: &mut i64, nominal: i64) {
        if self.pts == ff::ffi::AV_NOPTS_VALUE {
            self.pts = *next;
        }
        if self.duration <= 0 {
            self.duration = match &self.data {
                Data::Audio(frame) => frame.samples() as i64 * 10_000_000 / i64::from(frame.rate()),
                _ => nominal,
            };
        }
        *next = self.pts.saturating_add(self.duration);
    }

    fn preconvert(&mut self, output: Output, pool: &Arc<BufferPool>) {
        if matches!(output, Output::Compressed)
            || matches!(self.data, Data::Packet(_) | Data::Converted { .. })
        {
            return;
        }
        let Ok(needed) = self.size(output) else {
            return;
        };
        let mut bytes = pool.take(needed);
        match self.copy(output, &mut bytes) {
            Ok(written) => {
                bytes.truncate(written);
                let fallback = std::mem::replace(&mut self.data, Data::Packet(Vec::new()));
                self.data = Data::Converted {
                    output,
                    bytes,
                    pool: Arc::clone(pool),
                    fallback: Box::new(fallback),
                };
            }
            Err(_) => {
                pool.put(bytes);
            }
        }
    }

    pub fn bytes(&self, output: Output) -> Option<&[u8]> {
        match &self.data {
            Data::Packet(bytes) => Some(bytes.as_slice()),
            Data::Converted {
                output: converted,
                bytes,
                ..
            } if *converted == output => Some(bytes.as_slice()),
            _ => None,
        }
    }

    pub fn size(&self, output: Output) -> Result<usize, Error> {
        Self::data_size(&self.data, output)
    }

    fn data_size(data: &Data, output: Output) -> Result<usize, Error> {
        match (data, output) {
            (Data::Packet(bytes), _) => Ok(bytes.len()),
            (
                Data::Converted {
                    output: converted,
                    bytes,
                    ..
                },
                requested,
            ) if *converted == requested => Ok(bytes.len()),
            (Data::Converted { fallback, .. }, requested) => Self::data_size(fallback, requested),
            (
                Data::Video(_),
                Output::Video {
                    pixel: id,
                    width,
                    height,
                    align,
                },
            ) => {
                let size = unsafe {
                    ff::ffi::av_image_get_buffer_size(
                        pixel(id)?.into(),
                        width as i32,
                        height.unsigned_abs() as i32,
                        align.max(4) as i32,
                    )
                };
                if size < 0 {
                    Err(ff::Error::from(size).into())
                } else {
                    Ok(size as usize)
                }
            }
            (
                Data::Audio(frame),
                Output::Audio {
                    sample,
                    channels,
                    rate,
                },
            ) => Ok(
                (frame.samples() as u64 * u64::from(rate)).div_ceil(u64::from(frame.rate()))
                    as usize
                    * channels as usize
                    * audio(sample)?.bytes(),
            ),
            _ => Err(Error::Decode("output does not match the sample".into())),
        }
    }

    pub fn copy(&self, output: Output, out: &mut [u8]) -> Result<usize, Error> {
        Self::data_copy(&self.data, output, out)
    }

    fn data_copy(data: &Data, output: Output, out: &mut [u8]) -> Result<usize, Error> {
        if let Data::Converted {
            output: converted,
            bytes,
            fallback,
            ..
        } = data
        {
            if *converted == output {
                if bytes.len() > out.len() {
                    return Err(Error::Decode("sample buffer too small".into()));
                }
                out[..bytes.len()].copy_from_slice(bytes);
                return Ok(bytes.len());
            }
            return Self::data_copy(fallback, output, out);
        }
        let size = Self::data_size(data, output)?;
        if size > out.len() {
            return Err(Error::Decode("sample buffer too small".into()));
        }
        match (data, output) {
            (Data::Packet(bytes), _) => out[..size].copy_from_slice(bytes),
            (
                Data::Video(frame),
                Output::Video {
                    pixel: id,
                    width,
                    height,
                    align,
                },
            ) => unsafe {
                let pixel = pixel(id)?;
                let mut data = [std::ptr::null_mut(); 4];
                let mut lines = [0; 4];
                ff::ffi::av_image_fill_arrays(
                    data.as_mut_ptr(),
                    lines.as_mut_ptr(),
                    out.as_mut_ptr(),
                    pixel.into(),
                    width as i32,
                    height.unsigned_abs() as i32,
                    align.max(4) as i32,
                );
                if id == 13 {
                    data.swap(1, 2);
                    lines.swap(1, 2);
                }
                if height < 0 {
                    data[0] = data[0].offset(
                        isize::try_from(i64::from(lines[0]) * i64::from(height.unsigned_abs() - 1))
                            .unwrap(),
                    );
                    lines[0] = -lines[0];
                }
                let result = with_wine_scaler(
                    frame.width(),
                    frame.height(),
                    frame.format(),
                    width,
                    height.unsigned_abs(),
                    pixel,
                    |context| {
                        let source = &*frame.as_ptr();
                        ff::ffi::sws_scale(
                            context.as_mut_ptr(),
                            source.data.as_ptr().cast(),
                            source.linesize.as_ptr(),
                            0,
                            frame.height() as i32,
                            data.as_ptr(),
                            lines.as_ptr(),
                        )
                    },
                )?;
                if result < 0 {
                    return Err(ff::Error::from(result).into());
                }
            },
            (
                Data::Audio(frame),
                Output::Audio {
                    sample,
                    channels,
                    rate,
                },
            ) => {
                let mut layout = frame.channel_layout();
                if layout.is_empty() {
                    layout = ff::ChannelLayout::default(i32::from(frame.channels()));
                }
                let dst_sample = audio(sample)?;
                let dst_layout = ff::ChannelLayout::default(channels as i32);
                let out_frames = (size / (channels as usize * dst_sample.bytes())) as i32;
                let mut data = [out.as_mut_ptr()];
                let result = with_wine_resampler(
                    WineResamplerSpec {
                        src_sample: frame.format(),
                        src_layout: layout,
                        src_channels: frame.channels(),
                        src_rate: frame.rate(),
                        dst_sample,
                        dst_layout,
                        dst_channels: channels,
                        dst_rate: rate,
                    },
                    |context| unsafe {
                        ff::ffi::swr_convert(
                            context.as_mut_ptr(),
                            data.as_mut_ptr(),
                            out_frames,
                            (*frame.as_ptr()).extended_data.cast(),
                            frame.samples() as i32,
                        )
                    },
                )?;
                if result < 0 {
                    return Err(ff::Error::from(result).into());
                }
                return Ok(result as usize * channels as usize * dst_sample.bytes());
            }
            _ => unreachable!(),
        }
        Ok(size)
    }
}

enum Decode {
    Video(ff::decoder::Video),
    Audio(ff::decoder::Audio, Option<PacketDelay>),
}
impl Decode {
    fn open(parameters: codec::Parameters, tb: ff::Rational) -> Result<Self, Error> {
        let medium = parameters.medium();
        let mut context = codec::Context::from_parameters(parameters)?;
        if medium == media::Type::Video {
            configure_video_context(&mut context);
        } else {
            context.set_threading(codec::threading::Config::count(1));
        }
        let mut decoder = context.decoder();
        decoder.set_packet_time_base(tb);
        match medium {
            media::Type::Video => Ok(Self::Video(decoder.video()?)),
            media::Type::Audio => {
                let decoder = decoder.audio()?;
                let delay = PacketDelay::of(decoder.id());
                Ok(Self::Audio(decoder, delay))
            }
            _ => Err(ff::Error::StreamNotFound.into()),
        }
    }
    fn parameters(format: &CodecFormat) -> Result<codec::Parameters, Error> {
        let mut parameters = codec::Parameters::new();
        unsafe {
            let p = &mut *parameters.as_mut_ptr();
            let extra = match format {
                CodecFormat::Video {
                    fourcc,
                    width,
                    height,
                    bit_count,
                    extradata,
                    ..
                } => {
                    let tables = [ff::ffi::avformat_get_riff_video_tags(), std::ptr::null()];
                    p.codec_id = ff::ffi::av_codec_get_id(tables.as_ptr(), *fourcc);
                    if matches!(*fourcc, 0x31435641 | 0x31637661) {
                        p.codec_id = ff::ffi::AVCodecID::AV_CODEC_ID_H264;
                    }
                    if matches!(*fourcc, 0x3147504d | 0xe436eb81) {
                        p.codec_id = ff::ffi::AVCodecID::AV_CODEC_ID_MPEG1VIDEO;
                    }
                    let raw_pixel = match *fourcc {
                        20 => Some(format::Pixel::BGR24),
                        21 => Some(format::Pixel::BGRA),
                        22 => Some(format::Pixel::BGRZ),
                        23 => Some(format::Pixel::RGB565LE),
                        24 => Some(format::Pixel::RGB555LE),
                        0x3231564e => Some(format::Pixel::NV12),
                        0x30323449 | 0x32315659 => Some(format::Pixel::YUV420P),
                        0x32595559 => Some(format::Pixel::YUYV422),
                        0x59565955 => Some(format::Pixel::UYVY422),
                        _ => None,
                    };
                    if let Some(pixel) = raw_pixel {
                        p.codec_id = ff::ffi::AVCodecID::AV_CODEC_ID_RAWVIDEO;
                        p.format = ff::ffi::AVPixelFormat::from(pixel) as i32;
                    }
                    p.codec_type = ff::ffi::AVMediaType::AVMEDIA_TYPE_VIDEO;
                    p.width = *width as i32;
                    p.height = *height as i32;
                    p.bits_per_coded_sample = i32::from(*bit_count);
                    extradata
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
                    let tables = [ff::ffi::avformat_get_riff_audio_tags(), std::ptr::null()];
                    p.codec_id = ff::ffi::av_codec_get_id(tables.as_ptr(), u32::from(*format_tag));
                    if *format_tag == 0x1610 {
                        p.codec_id = ff::ffi::AVCodecID::AV_CODEC_ID_AAC;
                    }
                    if *format_tag == 1 {
                        p.codec_id = match *bits {
                            8 => ff::ffi::AVCodecID::AV_CODEC_ID_PCM_U8,
                            24 => ff::ffi::AVCodecID::AV_CODEC_ID_PCM_S24LE,
                            32 => ff::ffi::AVCodecID::AV_CODEC_ID_PCM_S32LE,
                            _ => ff::ffi::AVCodecID::AV_CODEC_ID_PCM_S16LE,
                        };
                    } else if *format_tag == 3 {
                        p.codec_id = if *bits == 64 {
                            ff::ffi::AVCodecID::AV_CODEC_ID_PCM_F64LE
                        } else {
                            ff::ffi::AVCodecID::AV_CODEC_ID_PCM_F32LE
                        };
                    }
                    p.codec_type = ff::ffi::AVMediaType::AVMEDIA_TYPE_AUDIO;
                    p.sample_rate = *rate as i32;
                    p.block_align = i32::from(*block_align);
                    p.bits_per_coded_sample = i32::from(*bits);
                    p.bit_rate = i64::from(*bytes_per_second) * 8;
                    ff::ffi::av_channel_layout_default(&mut p.ch_layout, i32::from(*channels));
                    extradata
                }
            };
            if !extra.is_empty() {
                p.extradata = ff::ffi::av_mallocz(extra.len() + 64).cast();
                if p.extradata.is_null() {
                    return Err(ff::Error::Bug.into());
                }
                std::ptr::copy_nonoverlapping(extra.as_ptr(), p.extradata, extra.len());
                p.extradata_size = extra.len() as i32;
            }
        }
        Ok(parameters)
    }
    fn push(&mut self, packet: Option<&ff::Packet>) -> Result<Vec<Sample>, Error> {
        match self {
            Self::Video(decoder) => match packet {
                Some(p) => decoder.send_packet(p)?,
                None => decoder.send_eof()?,
            },
            Self::Audio(decoder, delay) => match packet {
                Some(p) => match delay {
                    Some(delay) => {
                        let mut packet = p.clone();
                        delay.stamp(&mut packet);
                        decoder.send_packet(&packet)?;
                    }
                    None => decoder.send_packet(p)?,
                },
                None => decoder.send_eof()?,
            },
        }
        let mut samples = Vec::new();
        loop {
            let (data, result) = match self {
                Self::Video(decoder) => {
                    let mut frame = frame::Video::empty();
                    let result = decoder.receive_frame(&mut frame);
                    (Data::Video(frame), result)
                }
                Self::Audio(decoder, _) => {
                    let mut frame = frame::Audio::empty();
                    let result = decoder.receive_frame(&mut frame);
                    (Data::Audio(frame), result)
                }
            };
            match result {
                Ok(()) => {
                    let raw = match &data {
                        Data::Video(f) => unsafe { &*f.as_ptr() },
                        Data::Audio(f) => unsafe { &*f.as_ptr() },
                        _ => unreachable!(),
                    };
                    let mut sample = Sample {
                        pts: raw.best_effort_timestamp,
                        duration: raw.duration,
                        key: raw.flags & ff::ffi::AV_FRAME_FLAG_KEY != 0,
                        data,
                    };
                    if let Data::Video(frame) = &mut sample.data {
                        transfer_hardware(frame)?;
                    }
                    samples.push(sample);
                }
                Err(
                    ff::Error::Eof
                    | ff::Error::Other {
                        errno: ff::ffi::EAGAIN,
                    },
                ) => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(samples)
    }
    fn flush(&mut self) {
        match self {
            Self::Video(d) => d.flush(),
            Self::Audio(d, delay) => {
                d.flush();
                if let Some(delay) = delay {
                    delay.reset();
                }
            }
        }
    }
}

struct Stream {
    input: Input,
    decoder: Option<Decode>,
    queue: VecDeque<Sample>,
    eof: bool,
    next_pts: i64,
}
struct Container {
    reader: Reader,
    info: Info,
    streams: Vec<Option<Stream>>,
    indices: Vec<usize>,
    time: u64,
}
fn time(value: i64, tb: ff::Rational) -> i64 {
    if value == ff::ffi::AV_NOPTS_VALUE {
        return value;
    }
    (i128::from(value) * i128::from(tb.numerator()) * 10_000_000 / i128::from(tb.denominator()))
        as i64
}
impl Container {
    fn open(reader: Reader) -> Result<Self, Error> {
        ff::init()?;
        let input = Input::open(Box::new(reader.clone()))?;
        let mut tracks = Vec::new();
        let mut indices = Vec::new();
        for stream in input.context.streams() {
            let params = stream.parameters();
            let p = unsafe { &*params.as_ptr() };
            let extra = if p.extradata_size > 0 {
                unsafe {
                    std::slice::from_raw_parts(p.extradata, p.extradata_size as usize).to_vec()
                }
            } else {
                Vec::new()
            };
            let codec = match params.medium() {
                media::Type::Video => {
                    let tables = [
                        unsafe { ff::ffi::avformat_get_riff_video_tags() },
                        std::ptr::null(),
                    ];
                    let tag = unsafe { ff::ffi::av_codec_get_tag(tables.as_ptr(), p.codec_id) };
                    let rate = stream.avg_frame_rate();
                    CodecFormat::Video {
                        fourcc: tag,
                        width: p.width as u32,
                        height: p.height as u32,
                        bit_count: p.bits_per_coded_sample as u16,
                        frame_100ns: if rate.numerator() > 0 {
                            time(
                                i64::from(rate.denominator()),
                                ff::Rational(1, rate.numerator()),
                            ) as u64
                        } else {
                            0
                        },
                        extradata: extra,
                    }
                }
                media::Type::Audio => {
                    let tables = [
                        unsafe { ff::ffi::avformat_get_riff_audio_tags() },
                        std::ptr::null(),
                    ];
                    let tag = unsafe { ff::ffi::av_codec_get_tag(tables.as_ptr(), p.codec_id) };
                    CodecFormat::Audio {
                        format_tag: tag as u16,
                        rate: p.sample_rate as u32,
                        channels: p.ch_layout.nb_channels as u16,
                        block_align: p.block_align as u16,
                        bits: p.bits_per_coded_sample as u16,
                        bytes_per_second: (p.bit_rate / 8) as u32,
                        extradata: extra,
                    }
                }
                _ => continue,
            };
            tracks.push(Track {
                codec,
                language: stream.metadata().get("language").map(str::to_owned),
                name: stream.metadata().get("title").map(str::to_owned),
            });
            indices.push(stream.index());
        }
        let mime = match input.context.format().name() {
            "asf" => "video/x-ms-asf",
            "avi" => "video/avi",
            "mpeg" => "video/mpeg",
            _ => "video/mp4",
        }
        .into();
        let mut duration = input.context.duration().max(0) as u64 * 10;
        // SAFETY: the context is open; this reads a plain field.
        let method = unsafe { (*input.context.as_ptr()).duration_estimation_method };
        if method == ff::ffi::AVDurationEstimationMethod::AVFMT_DURATION_FROM_PTS {
            duration = duration.max(Self::end_time(&reader).unwrap_or(0));
        }
        let streams = (0..tracks.len()).map(|_| None).collect();
        Ok(Self {
            reader,
            info: Info {
                tracks,
                duration,
                mime,
            },
            streams,
            indices,
            time: 0,
        })
    }
    fn end_time(reader: &Reader) -> Result<u64, Error> {
        Input::open(Box::new(reader.clone()))?.packet_end_100ns()
    }
    fn next(&mut self, index: usize, compressed: bool) -> Result<Option<Sample>, Error> {
        let source_index = self.indices[index];
        if self.streams[index].is_none() {
            let mut input = Input::open(Box::new(self.reader.clone()))?;
            let source = input
                .context
                .stream(source_index)
                .ok_or(ff::Error::StreamNotFound)?;
            let decoder = if compressed {
                None
            } else {
                Some(Decode::open(
                    source.parameters().clone(),
                    ff::Rational(1, 10_000_000),
                )?)
            };
            if self.time != 0 {
                input.context.seek(self.time as i64 / 10, ..)?;
            }
            self.streams[index] = Some(Stream {
                input,
                decoder,
                queue: VecDeque::new(),
                eof: false,
                next_pts: self.time as i64,
            });
        }
        let stream = self.streams[index].as_mut().unwrap();
        loop {
            if let Some(mut sample) = stream.queue.pop_front() {
                let nominal = match &self.info.tracks[index].codec {
                    CodecFormat::Video { frame_100ns, .. } => *frame_100ns as i64,
                    _ => 0,
                };
                sample.stamp(&mut stream.next_pts, nominal);
                return Ok(Some(sample));
            }
            if stream.eof {
                return Ok(None);
            }
            let mut packet = ff::Packet::empty();
            match packet.read(&mut stream.input.context) {
                Ok(()) => {
                    if packet.stream() != source_index {
                        continue;
                    }
                    let source = stream.input.context.stream(source_index).unwrap();
                    packet.rescale_ts(source.time_base(), ff::Rational(1, 10_000_000));
                    // Container start timestamps are offsets, not presentation delays.
                    let origin = unsafe { (*stream.input.context.as_ptr()).start_time };
                    let origin = if origin == ff::ffi::AV_NOPTS_VALUE {
                        0
                    } else {
                        origin * 10
                    };
                    packet.set_pts(packet.pts().map(|pts| pts - origin));
                    packet.set_dts(packet.dts().map(|pts| pts - origin));
                    if let Some(decoder) = &mut stream.decoder {
                        stream.queue.extend(decoder.push(Some(&packet))?);
                    } else {
                        stream.queue.push_back(Sample {
                            pts: packet.pts().unwrap_or(ff::ffi::AV_NOPTS_VALUE),
                            duration: packet.duration(),
                            key: packet.is_key(),
                            data: Data::Packet(packet.data().unwrap_or_default().to_vec()),
                        });
                    }
                }
                Err(ff::Error::Eof) => {
                    stream.eof = true;
                    if let Some(decoder) = &mut stream.decoder {
                        stream.queue.extend(decoder.push(None)?);
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    fn seek(&mut self, time: u64) -> Result<(), Error> {
        self.time = time;
        // Reopening also changes between compressed and decoded negotiation.
        self.streams.iter_mut().for_each(|stream| *stream = None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn receive(worker: &Worker, wake: &WakeEvent, data: &[u8]) -> Event {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            wake.take_interrupt();
            while let Some(event) = worker.poll() {
                if let Event::Read { offset, size } = event {
                    let start = (offset as usize).min(data.len());
                    let end = (start + size as usize).min(data.len());
                    worker.push(data[start..end].to_vec()).unwrap();
                } else {
                    return event;
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "media worker did not answer");
            wake.wait(Some(remaining)).unwrap();
        }
    }

    // spec: WINE-MEDIA-1
    #[test]
    fn lossless_audio_starts_at_its_first_packet() {
        let clip: &[u8] = include_bytes!("../../../tests/fixtures/lossless.wma");
        let wake = WakeEvent::new().unwrap();
        let worker = Worker::parser(clip.len() as u64, wake.clone()).unwrap();
        assert!(matches!(receive(&worker, &wake, clip), Event::Ready(Ok(_))));
        let mut position = 0;
        loop {
            worker.send(Command::Next(0, false)).unwrap();
            let Event::Sample(0, sample) = receive(&worker, &wake, clip) else {
                panic!("expected sample")
            };
            let Some(sample) = sample.unwrap() else { break };
            let Data::Audio(frame) = &sample.data else {
                panic!("expected audio")
            };
            let expected = position * 10_000_000 / 44_100;
            assert!(
                (sample.pts - expected).abs() <= 20_000,
                "{} at sample {position}",
                sample.pts
            );
            position += frame.samples() as i64;
        }
        assert_eq!(position, 88_200);
    }

    // spec: WINE-MEDIA-3, WINE-MEDIA-6
    #[test]
    fn container_workers_decode_only_requested_streams() {
        let clips: [&[u8]; 4] = [
            include_bytes!("../../../../adv-runtime/tests/fixtures/media/synthetic.mpg"),
            include_bytes!("../../../../adv-runtime/tests/fixtures/media/synthetic.wmv"),
            include_bytes!("../../../../adv-runtime/tests/fixtures/media/synthetic.mp4"),
            include_bytes!("../../../../adv-runtime/tests/fixtures/media/synthetic.avi"),
        ];
        for clip in clips {
            let wake = WakeEvent::new().unwrap();
            let worker = Worker::parser(clip.len() as u64, wake.clone()).unwrap();
            let info = match receive(&worker, &wake, clip) {
                Event::Ready(info) => info.unwrap(),
                _ => panic!("expected metadata"),
            };
            assert_eq!(info.tracks.len(), 2);
            let video = info
                .tracks
                .iter()
                .position(|track| matches!(track.codec, CodecFormat::Video { .. }))
                .unwrap();
            assert!(worker.poll().is_none());
            let mut frames = 0;
            let mut last = -1;
            loop {
                worker.send(Command::Next(video, false)).unwrap();
                let sample = match receive(&worker, &wake, clip) {
                    Event::Sample(index, sample) => {
                        assert_eq!(index, video);
                        sample.unwrap()
                    }
                    _ => panic!("expected sample"),
                };
                let Some(sample) = sample else {
                    break;
                };
                assert!(sample.pts >= last);
                last = sample.pts;
                let output = Output::Video {
                    pixel: 9,
                    width: 64,
                    height: 48,
                    align: 4,
                };
                let mut pixels = vec![0; sample.size(output).unwrap()];
                sample.copy(output, &mut pixels).unwrap();
                assert_eq!(pixels.len(), 4608);
                assert!((75..=90).contains(&pixels[0]), "red luma: {}", pixels[0]);
                frames += 1;
                assert!(worker.poll().is_none());
            }
            assert_eq!(frames, 5);
        }
    }

    // spec: WINE-MEDIA-1, WINE-MEDIA-2
    #[test]
    fn cached_swr_context_reuses_same_key_and_distinguishes_all_parameters() {
        ff::init().unwrap();
        let stereo = ff::ChannelLayout::default(2);
        let mono = ff::ChannelLayout::default(1);
        let f32p = format::Sample::F32(format::sample::Type::Planar);
        let i16p = format::Sample::I16(format::sample::Type::Packed);
        let f32pk = format::Sample::F32(format::sample::Type::Packed);

        let ptr1 = with_wine_resampler(
            WineResamplerSpec {
                src_sample: f32p,
                src_layout: stereo,
                src_channels: 2,
                src_rate: 44_100,
                dst_sample: i16p,
                dst_layout: stereo,
                dst_channels: 2,
                dst_rate: 44_100,
            },
            |ctx| unsafe { ctx.as_mut_ptr() as usize },
        )
        .unwrap();
        let ptr2 = with_wine_resampler(
            WineResamplerSpec {
                src_sample: f32p,
                src_layout: stereo,
                src_channels: 2,
                src_rate: 44_100,
                dst_sample: i16p,
                dst_layout: stereo,
                dst_channels: 2,
                dst_rate: 44_100,
            },
            |ctx| unsafe { ctx.as_mut_ptr() as usize },
        )
        .unwrap();
        assert_eq!(ptr1, ptr2, "identical SwrContext key must hit cache");

        // Changing rate (while keeping src_rate == dst_rate), channels, or
        // format must create distinct cached SwrContext entries.
        let ptr_rate = with_wine_resampler(
            WineResamplerSpec {
                src_sample: f32p,
                src_layout: stereo,
                src_channels: 2,
                src_rate: 48_000,
                dst_sample: i16p,
                dst_layout: stereo,
                dst_channels: 2,
                dst_rate: 48_000,
            },
            |ctx| unsafe { ctx.as_mut_ptr() as usize },
        )
        .unwrap();
        let ptr_ch = with_wine_resampler(
            WineResamplerSpec {
                src_sample: f32p,
                src_layout: mono,
                src_channels: 1,
                src_rate: 44_100,
                dst_sample: i16p,
                dst_layout: stereo,
                dst_channels: 2,
                dst_rate: 44_100,
            },
            |ctx| unsafe { ctx.as_mut_ptr() as usize },
        )
        .unwrap();
        let ptr_fmt = with_wine_resampler(
            WineResamplerSpec {
                src_sample: f32p,
                src_layout: stereo,
                src_channels: 2,
                src_rate: 44_100,
                dst_sample: f32pk,
                dst_layout: stereo,
                dst_channels: 2,
                dst_rate: 44_100,
            },
            |ctx| unsafe { ctx.as_mut_ptr() as usize },
        )
        .unwrap();
        assert_ne!(ptr1, ptr_rate);
        assert_ne!(ptr1, ptr_ch);
        assert_ne!(ptr1, ptr_fmt);

        // Rate-changing conversions (`src_rate != dst_rate`) are stateful in
        // FFmpeg's SwrContext and must NOT be cached or bleed delay across calls.
        let cached_before = WINE_RESAMPLER.with(|cell| cell.borrow().len());
        let src_samples = [0.5f32; 64];
        let src_ptrs = [
            src_samples.as_ptr() as *const u8,
            src_samples.as_ptr() as *const u8,
        ];
        let mut dst_buf = [0i16; 128];
        let mut dst_ptrs = [dst_buf.as_mut_ptr() as *mut u8];
        let delay_after_first = with_wine_resampler(
            WineResamplerSpec {
                src_sample: f32p,
                src_layout: stereo,
                src_channels: 2,
                src_rate: 48_000,
                dst_sample: i16p,
                dst_layout: stereo,
                dst_channels: 2,
                dst_rate: 44_100,
            },
            |ctx| unsafe {
                let _ = ff::ffi::swr_convert(
                    ctx.as_mut_ptr(),
                    dst_ptrs.as_mut_ptr(),
                    64,
                    src_ptrs.as_ptr(),
                    64,
                );
                ff::ffi::swr_get_delay(ctx.as_mut_ptr(), 48_000)
            },
        )
        .unwrap();
        assert!(
            delay_after_first > 0,
            "rate change leaves internal Swr delay"
        );
        let initial_delay_second = with_wine_resampler(
            WineResamplerSpec {
                src_sample: f32p,
                src_layout: stereo,
                src_channels: 2,
                src_rate: 48_000,
                dst_sample: i16p,
                dst_layout: stereo,
                dst_channels: 2,
                dst_rate: 44_100,
            },
            |ctx| unsafe { ff::ffi::swr_get_delay(ctx.as_mut_ptr(), 48_000) },
        )
        .unwrap();
        assert_eq!(
            initial_delay_second, 0,
            "fresh rate-changing SwrContext must not inherit prior call delay"
        );
        WINE_RESAMPLER.with(|cell| {
            assert_eq!(
                cell.borrow().len(),
                cached_before,
                "rate-changing SwrContext must not enter shared thread-local cache"
            );
        });

        // Exceeding WINE_CONVERTER_CACHE_CAP must stay bounded via LRU eviction.
        for rate in [22_050u32, 32_000, 44_100, 48_000, 96_000] {
            with_wine_resampler(
                WineResamplerSpec {
                    src_sample: f32p,
                    src_layout: stereo,
                    src_channels: 2,
                    src_rate: rate,
                    dst_sample: i16p,
                    dst_layout: stereo,
                    dst_channels: 2,
                    dst_rate: rate,
                },
                |_| (),
            )
            .unwrap();
        }
        WINE_RESAMPLER.with(|cell| {
            assert!(cell.borrow().len() <= WINE_CONVERTER_CACHE_CAP);
        });
    }

    // spec: WINE-MEDIA-3, WINE-MEDIA-6
    #[test]
    fn worker_preconverts_for_configured_output_and_falls_back_on_mismatch() {
        let clip = include_bytes!("../../../../adv-runtime/tests/fixtures/media/synthetic.mp4");
        let wake = WakeEvent::new().unwrap();
        let worker = Worker::parser(clip.len() as u64, wake.clone()).unwrap();
        let info = match receive(&worker, &wake, clip) {
            Event::Ready(info) => info.unwrap(),
            _ => panic!("expected metadata"),
        };
        let video = info
            .tracks
            .iter()
            .position(|track| matches!(track.codec, CodecFormat::Video { .. }))
            .unwrap();
        let primary = Output::Video {
            pixel: 1, // BGRA
            width: 64,
            height: 48,
            align: 4,
        };
        let alternate = Output::Video {
            pixel: 9, // NV12
            width: 64,
            height: 48,
            align: 4,
        };
        worker.send(Command::SetOutput(video, primary)).unwrap();
        worker.send(Command::Next(video, false)).unwrap();
        let sample = match receive(&worker, &wake, clip) {
            Event::Sample(index, sample) => {
                assert_eq!(index, video);
                sample.unwrap().unwrap()
            }
            _ => panic!("expected sample"),
        };
        let preconverted = sample
            .bytes(primary)
            .expect("worker must preconvert when SetOutput matches");
        assert_eq!(preconverted.len(), 64 * 48 * 4);
        assert_eq!(sample.size(primary).unwrap(), preconverted.len());

        // Querying a different Output falls back to the underlying decoded frame.
        assert!(sample.bytes(alternate).is_none());
        let mut alt_bytes = vec![0; sample.size(alternate).unwrap()];
        let copied = sample.copy(alternate, &mut alt_bytes).unwrap();
        assert_eq!(copied, 4608);
        assert!((75..=90).contains(&alt_bytes[0]));
    }
}
