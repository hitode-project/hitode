use std::cell::RefCell;
use std::cmp;
use std::convert::TryInto;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use std::vec::IntoIter as VecIntoIter;

extern crate ndk;

use convert::{stream_instant, to_stream_instant};
use java_interface::{AudioDeviceDirection, AudioDeviceInfo};

use crate::traits::{DeviceTrait, HostTrait, StreamTrait};
use crate::{
    BackendSpecificError, BufferSize, BuildStreamError, Data, DefaultStreamConfigError,
    DeviceNameError, DevicesError, InputCallbackInfo, InputStreamTimestamp, OutputCallbackInfo,
    OutputStreamTimestamp, PauseStreamError, PlayStreamError, SampleFormat, SampleRate,
    SizedSample, StreamConfig, StreamError, SupportedBufferSize, SupportedStreamConfig,
    SupportedStreamConfigRange, SupportedStreamConfigsError,
};

mod android_media;
mod convert;
mod java_interface;

use self::android_media::{get_audio_record_min_buffer_size, get_audio_track_min_buffer_size};
use self::ndk::audio::AudioStream;

// Android Java API supports up to 8 channels
// TODO: more channels available in native AAudio
const CHANNEL_MASKS: [i32; 2] = [
    android_media::CHANNEL_OUT_MONO,
    android_media::CHANNEL_OUT_STEREO,
];

const SAMPLE_RATES: [i32; 13] = [
    5512, 8000, 11025, 16000, 22050, 32000, 44100, 48000, 64000, 88200, 96000, 176_400, 192_000,
];

pub struct Host;
#[derive(Clone)]
pub struct Device(Option<AudioDeviceInfo>);
pub enum Stream {
    Input(AudioStream),
    Output(AudioStream),
}

// AAudioStream is safe to be send, but not sync.
// See https://developer.android.com/ndk/guides/audio/aaudio/aaudio
// TODO: Is this still in-progress? https://github.com/rust-mobile/ndk/pull/497
unsafe impl Send for Stream {}

pub type SupportedInputConfigs = VecIntoIter<SupportedStreamConfigRange>;
pub type SupportedOutputConfigs = VecIntoIter<SupportedStreamConfigRange>;
pub type Devices = VecIntoIter<Device>;

impl Host {
    pub fn new() -> Result<Self, crate::HostUnavailable> {
        Ok(Host)
    }
}

impl HostTrait for Host {
    type Devices = Devices;
    type Device = Device;

    fn is_available() -> bool {
        true
    }

    fn devices(&self) -> Result<Self::Devices, DevicesError> {
        if let Ok(devices) = AudioDeviceInfo::request(AudioDeviceDirection::InputOutput) {
            Ok(devices
                .into_iter()
                .map(|d| Device(Some(d)))
                .collect::<Vec<_>>()
                .into_iter())
        } else {
            Ok(vec![Device(None)].into_iter())
        }
    }

    fn default_input_device(&self) -> Option<Self::Device> {
        Some(Device(None))
    }

    fn default_output_device(&self) -> Option<Self::Device> {
        Some(Device(None))
    }
}

fn buffer_size_range_for_params(
    is_output: bool,
    sample_rate: i32,
    channel_mask: i32,
    android_format: i32,
) -> SupportedBufferSize {
    let min_buffer_size = if is_output {
        get_audio_track_min_buffer_size(sample_rate, channel_mask, android_format)
    } else {
        get_audio_record_min_buffer_size(sample_rate, channel_mask, android_format)
    };
    if min_buffer_size > 0 {
        SupportedBufferSize::Range {
            min: min_buffer_size as u32,
            max: i32::MAX as u32,
        }
    } else {
        SupportedBufferSize::Unknown
    }
}

fn default_supported_configs(is_output: bool) -> VecIntoIter<SupportedStreamConfigRange> {
    // Have to "brute force" the parameter combinations with getMinBufferSize
    const FORMATS: [SampleFormat; 2] = [SampleFormat::I16, SampleFormat::F32];

    let mut output = Vec::with_capacity(SAMPLE_RATES.len() * CHANNEL_MASKS.len() * FORMATS.len());
    for sample_format in &FORMATS {
        let android_format = if *sample_format == SampleFormat::I16 {
            android_media::ENCODING_PCM_16BIT
        } else {
            android_media::ENCODING_PCM_FLOAT
        };
        for (mask_idx, channel_mask) in CHANNEL_MASKS.iter().enumerate() {
            let channel_count = mask_idx + 1;
            for sample_rate in &SAMPLE_RATES {
                if let SupportedBufferSize::Range { min, max } = buffer_size_range_for_params(
                    is_output,
                    *sample_rate,
                    *channel_mask,
                    android_format,
                ) {
                    output.push(SupportedStreamConfigRange {
                        channels: channel_count as u16,
                        min_sample_rate: SampleRate(*sample_rate as u32),
                        max_sample_rate: SampleRate(*sample_rate as u32),
                        buffer_size: SupportedBufferSize::Range { min, max },
                        sample_format: *sample_format,
                    });
                }
            }
        }
    }

    output.into_iter()
}

fn device_supported_configs(
    device: &AudioDeviceInfo,
    is_output: bool,
) -> VecIntoIter<SupportedStreamConfigRange> {
    let sample_rates = if !device.sample_rates.is_empty() {
        device.sample_rates.as_slice()
    } else {
        &SAMPLE_RATES
    };

    const ALL_CHANNELS: [i32; 2] = [1, 2];
    let channel_counts = if !device.channel_counts.is_empty() {
        device.channel_counts.as_slice()
    } else {
        &ALL_CHANNELS
    };

    const ALL_FORMATS: [SampleFormat; 2] = [SampleFormat::I16, SampleFormat::F32];
    let formats = if !device.formats.is_empty() {
        device.formats.as_slice()
    } else {
        &ALL_FORMATS
    };

    let mut output = Vec::with_capacity(sample_rates.len() * channel_counts.len() * formats.len());
    for sample_rate in sample_rates {
        for channel_count in channel_counts {
            assert!(*channel_count > 0);
            if *channel_count > 2 {
                // could be supported by the device
                // TODO: more channels available in native AAudio
                continue;
            }
            let channel_mask = CHANNEL_MASKS[*channel_count as usize - 1];
            for format in formats {
                let (android_format, sample_format) = match format {
                    SampleFormat::I16 => (android_media::ENCODING_PCM_16BIT, SampleFormat::I16),
                    SampleFormat::F32 => (android_media::ENCODING_PCM_FLOAT, SampleFormat::F32),
                    _ => panic!("Unexpected format"),
                };
                let buffer_size = buffer_size_range_for_params(
                    is_output,
                    *sample_rate,
                    channel_mask,
                    android_format,
                );
                output.push(SupportedStreamConfigRange {
                    channels: cmp::min(*channel_count as u16, 2u16),
                    min_sample_rate: SampleRate(*sample_rate as u32),
                    max_sample_rate: SampleRate(*sample_rate as u32),
                    buffer_size,
                    sample_format,
                });
            }
        }
    }

    output.into_iter()
}

fn configure_for_device(
    builder: ndk::audio::AudioStreamBuilder,
    device: &Device,
    config: &StreamConfig,
) -> ndk::audio::AudioStreamBuilder {
    let mut builder = if let Some(info) = &device.0 {
        builder.device_id(info.id)
    } else {
        builder
    };
    builder = builder.sample_rate(config.sample_rate.0.min(i32::MAX as u32) as i32);
    match &config.buffer_size {
        BufferSize::Default => builder,
        BufferSize::Fixed(size) => builder.buffer_capacity_in_frames((*size).min(i32::MAX as u32) as i32),
    }
}

fn build_input_stream<D, E>(
    device: &Device,
    config: &StreamConfig,
    mut data_callback: D,
    mut error_callback: E,
    builder: ndk::audio::AudioStreamBuilder,
    sample_format: SampleFormat,
) -> Result<Stream, BuildStreamError>
where
    D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
    E: FnMut(StreamError) + Send + 'static,
{
    let builder = configure_for_device(builder, device, config);
    let created = Instant::now();
    let channel_count = config.channels as i32;
    let stream = builder
        .data_callback(Box::new(move |stream, data, num_frames| {
            let cb_info = InputCallbackInfo {
                timestamp: InputStreamTimestamp {
                    callback: to_stream_instant(created.elapsed()),
                    capture: stream_instant(stream),
                },
            };
            (data_callback)(
                &unsafe {
                    Data::from_parts(
                        data as *mut _,
                        (num_frames * channel_count).try_into().unwrap(),
                        sample_format,
                    )
                },
                &cb_info,
            );
            ndk::audio::AudioCallbackResult::Continue
        }))
        .error_callback(Box::new(move |stream, error| {
            (error_callback)(StreamError::from(error))
        }))
        .open_stream()?;
    Ok(Stream::Input(stream))
}

static DEFAULT_OUTPUT_CONFIG: Mutex<Option<SupportedStreamConfig>> = Mutex::new(None);

fn invalidate_default_output_config() {
    *DEFAULT_OUTPUT_CONFIG
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

fn build_output_stream<D, E>(
    device: &Device,
    config: &StreamConfig,
    mut data_callback: D,
    mut error_callback: E,
    builder: ndk::audio::AudioStreamBuilder,
    sample_format: SampleFormat,
) -> Result<Stream, BuildStreamError>
where
    D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
    E: FnMut(StreamError) + Send + 'static,
{
    let builder = configure_for_device(builder, device, config);
    let created = Instant::now();
    let channel_count = config.channels as i32;
    let is_default_device = device.0.is_none();
    let mut last_xrun_count: i32 = -1;
    let stream = builder
        .data_callback(Box::new(move |stream, data, num_frames| {
            // Dynamically raise LowLatency buffer size by one burst when an
            // XRun occurs (Oboe LatencyTuner pattern) to prevent sustained
            // crackling under mobile CPU scheduling and resampling jitter.
            if stream.performance_mode() == ndk::audio::AudioPerformanceMode::LowLatency {
                let xruns = stream.x_run_count();
                if xruns >= 0 {
                    if last_xrun_count < 0 {
                        last_xrun_count = xruns;
                    } else if xruns > last_xrun_count {
                        last_xrun_count = xruns;
                        let burst = stream.frames_per_burst();
                        let current = stream.buffer_size_in_frames();
                        let capacity = stream.buffer_capacity_in_frames();
                        if burst > 0 && current > 0 && current < capacity {
                            let next = current.saturating_add(burst).min(capacity);
                            let _ = stream.set_buffer_size_in_frames(next);
                        }
                    }
                }
            }
            // AAudio timestamps use CLOCK_MONOTONIC's boot epoch, whereas
            // created.elapsed() is stream-relative. Never subtract the two.
            // Read the write head first so a concurrently advancing endpoint
            // can only shorten the queue, not include the new callback buffer.
            let written = stream.frames_written().max(0) as u64;
            let consumed = stream.frames_read().max(0) as u64;
            let queued = written.saturating_sub(consumed).min(u32::MAX as u64) as u32;
            let callback = created.elapsed();
            let delay = Duration::from_secs_f64(
                f64::from(queued) / f64::from(stream.sample_rate().max(1)),
            );
            let cb_info = OutputCallbackInfo {
                timestamp: OutputStreamTimestamp {
                    callback: to_stream_instant(callback),
                    playback: to_stream_instant(callback + delay),
                },
                device_clock: crate::OutputDeviceClock::from_position(
                    consumed,
                    stream.sample_rate().max(1) as u64,
                    SampleRate(stream.sample_rate().max(1) as u32),
                    queued,
                ),
            };
            (data_callback)(
                &mut unsafe {
                    Data::from_parts(
                        data as *mut _,
                        num_frames.saturating_mul(channel_count).max(0) as usize,
                        sample_format,
                    )
                },
                &cb_info,
            );
            ndk::audio::AudioCallbackResult::Continue
        }))
        .error_callback(Box::new(move |stream, error| {
            if is_default_device {
                invalidate_default_output_config();
            }
            (error_callback)(StreamError::from(error))
        }))
        .open_stream()?;
    // Keep low-latency MMAP/FastTrack streams near two bursts so the OS does
    // not over-buffer; leave Legacy/Bluetooth streams at their system default.
    if stream.performance_mode() == ndk::audio::AudioPerformanceMode::LowLatency {
        let burst = stream.frames_per_burst();
        let capacity = stream.buffer_capacity_in_frames();
        if burst > 0 && capacity >= burst {
            let target = burst.saturating_mul(2).min(capacity);
            let _ = stream.set_buffer_size_in_frames(target);
        }
    }
    Ok(Stream::Output(stream))
}

impl DeviceTrait for Device {
    type SupportedInputConfigs = SupportedInputConfigs;
    type SupportedOutputConfigs = SupportedOutputConfigs;
    type Stream = Stream;

    fn name(&self) -> Result<String, DeviceNameError> {
        match &self.0 {
            None => Ok("default".to_owned()),
            Some(info) => {
                let name = if info.address.is_empty() {
                    format!("{}:{:?}", info.product_name, info.device_type)
                } else {
                    format!(
                        "{}:{:?}:{}",
                        info.product_name, info.device_type, info.address
                    )
                };
                Ok(name)
            }
        }
    }

    fn supported_input_configs(
        &self,
    ) -> Result<Self::SupportedInputConfigs, SupportedStreamConfigsError> {
        if let Some(info) = &self.0 {
            Ok(device_supported_configs(info, false))
        } else {
            Ok(default_supported_configs(false))
        }
    }

    fn supported_output_configs(
        &self,
    ) -> Result<Self::SupportedOutputConfigs, SupportedStreamConfigsError> {
        if let Some(info) = &self.0 {
            Ok(device_supported_configs(info, true))
        } else {
            Ok(default_supported_configs(true))
        }
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, DefaultStreamConfigError> {
        let mut configs: Vec<_> = self.supported_input_configs().unwrap().collect();
        configs.sort_by(|a, b| b.cmp_default_heuristics(a));
        let config = configs
            .into_iter()
            .next()
            .ok_or(DefaultStreamConfigError::StreamTypeNotSupported)?
            .with_max_sample_rate();
        Ok(config)
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, DefaultStreamConfigError> {
        if self.0.is_none() {
            if let Some(cached) = DEFAULT_OUTPUT_CONFIG
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                return Ok(cached.clone());
            }
        }
        // Prefer Android's native mixer rate (typically 48 kHz) over cpal's
        // 44.1 kHz default heuristic so AAudio can select FastTrack/MMAP
        // instead of falling back to Legacy deep-buffer resampling.
        let preferred_rate =
            SampleRate(java_interface::native_output_sample_rate().unwrap_or(48_000));
        if self.0.is_none() {
            // Probe preferred configurations in priority order before falling
            // back to the 52-call brute-force enumeration over all formats and rates.
            let rates = [preferred_rate.0 as i32, 48_000, 44_100];
            for (channels, channel_mask) in [
                (2u16, android_media::CHANNEL_OUT_STEREO),
                (1u16, android_media::CHANNEL_OUT_MONO),
            ] {
                for (sample_format, android_format) in [
                    (SampleFormat::F32, android_media::ENCODING_PCM_FLOAT),
                    (SampleFormat::I16, android_media::ENCODING_PCM_16BIT),
                ] {
                    for (idx, &rate) in rates.iter().enumerate() {
                        if rate <= 0 || rates[..idx].contains(&rate) {
                            continue;
                        }
                        if let SupportedBufferSize::Range { min, max } =
                            buffer_size_range_for_params(true, rate, channel_mask, android_format)
                        {
                            let config = SupportedStreamConfig::new(
                                channels,
                                SampleRate(rate as u32),
                                SupportedBufferSize::Range { min, max },
                                sample_format,
                            );
                            *DEFAULT_OUTPUT_CONFIG
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(config.clone());
                            return Ok(config);
                        }
                    }
                }
            }
        }
        let mut configs: Vec<_> = self.supported_output_configs().unwrap().collect();
        configs.sort_by(|a, b| {
            let cmp_channels = (b.channels == 2)
                .cmp(&(a.channels == 2))
                .then_with(|| (b.channels == 1).cmp(&(a.channels == 1)))
                .then_with(|| b.channels.cmp(&a.channels));
            if cmp_channels != cmp::Ordering::Equal {
                return cmp_channels;
            }
            let cmp_format = (b.sample_format == SampleFormat::F32)
                .cmp(&(a.sample_format == SampleFormat::F32))
                .then_with(|| {
                    (b.sample_format == SampleFormat::I16)
                        .cmp(&(a.sample_format == SampleFormat::I16))
                })
                .then_with(|| {
                    (b.sample_format == SampleFormat::U16)
                        .cmp(&(a.sample_format == SampleFormat::U16))
                });
            if cmp_format != cmp::Ordering::Equal {
                return cmp_format;
            }
            let a_native =
                a.min_sample_rate <= preferred_rate && preferred_rate <= a.max_sample_rate;
            let b_native =
                b.min_sample_rate <= preferred_rate && preferred_rate <= b.max_sample_rate;
            b_native
                .cmp(&a_native)
                .then_with(|| b.cmp_default_heuristics(a))
        });
        let config = configs
            .into_iter()
            .next()
            .ok_or(DefaultStreamConfigError::StreamTypeNotSupported)?
            .with_max_sample_rate();
        if self.0.is_none() {
            *DEFAULT_OUTPUT_CONFIG
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(config.clone());
        }
        Ok(config)
    }

    fn build_input_stream_raw<D, E>(
        &self,
        config: &StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Self::Stream, BuildStreamError>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(StreamError) + Send + 'static,
    {
        let format = match sample_format {
            SampleFormat::I16 => ndk::audio::AudioFormat::PCM_I16,
            SampleFormat::F32 => ndk::audio::AudioFormat::PCM_Float,
            sample_format => {
                return Err(BackendSpecificError {
                    description: format!("{} format is not supported on Android.", sample_format),
                }
                .into())
            }
        };
        let channel_count = match config.channels {
            1 => 1,
            2 => 2,
            channels => {
                // TODO: more channels available in native AAudio
                return Err(BackendSpecificError {
                    description: "More than 2 channels are not supported yet.".to_owned(),
                }
                .into());
            }
        };

        let builder = ndk::audio::AudioStreamBuilder::new()?
            .direction(ndk::audio::AudioDirection::Input)
            .channel_count(channel_count)
            .format(format);

        build_input_stream(
            self,
            config,
            data_callback,
            error_callback,
            builder,
            sample_format,
        )
    }

    fn build_output_stream_raw<D, E>(
        &self,
        config: &StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Self::Stream, BuildStreamError>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
        E: FnMut(StreamError) + Send + 'static,
    {
        let result = (|| {
            let format = match sample_format {
                SampleFormat::I16 => ndk::audio::AudioFormat::PCM_I16,
                SampleFormat::F32 => ndk::audio::AudioFormat::PCM_Float,
                sample_format => {
                    return Err(BackendSpecificError {
                        description: format!(
                            "{} format is not supported on Android.",
                            sample_format
                        ),
                    }
                    .into());
                }
            };
            let channel_count = match config.channels {
                1 => 1,
                2 => 2,
                _ => {
                    // TODO: more channels available in native AAudio
                    return Err(BackendSpecificError {
                        description: "More than 2 channels are not supported yet.".to_owned(),
                    }
                    .into());
                }
            };

            let builder = ndk::audio::AudioStreamBuilder::new()?
                .direction(ndk::audio::AudioDirection::Output)
                .performance_mode(ndk::audio::AudioPerformanceMode::LowLatency)
                .usage(ndk::audio::AudioUsage::Game)
                .content_type(ndk::audio::AudioContentType::Music)
                .channel_count(channel_count)
                .format(format);

            build_output_stream(
                self,
                config,
                data_callback,
                error_callback,
                builder,
                sample_format,
            )
        })();
        if result.is_err() && self.0.is_none() {
            invalidate_default_output_config();
        }
        result
    }
}

impl Stream {
    /// The output's presentation latency past what AAudio has read, in
    /// microseconds: the frames read less the presented position, carried
    /// forward from its timestamp to now. `None` until the stream has a
    /// timestamp, such as before it starts.
    pub fn output_latency_us(&self) -> Option<u64> {
        let Self::Output(stream) = self else {
            return None;
        };
        let stamp = stream.timestamp(ndk::audio::Clockid::Monotonic).ok()?;
        let read = stream.frames_read();
        let mut now = ndk_sys::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if unsafe { ndk_sys::clock_gettime(ndk_sys::CLOCK_MONOTONIC as _, &mut now) } != 0 {
            return None;
        }
        let rate = i128::from(stream.sample_rate().max(1));
        let now_ns = i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec);
        let since = (now_ns - i128::from(stamp.time_nanoseconds)).max(0);
        let presented = i128::from(stamp.frame_position) + since * rate / 1_000_000_000;
        let behind = (i128::from(read) - presented).max(0);
        u64::try_from(behind * 1_000_000 / rate).ok()
    }
}

impl StreamTrait for Stream {
    fn play(&self) -> Result<(), PlayStreamError> {
        match self {
            Self::Input(stream) => stream.request_start().map_err(PlayStreamError::from),
            Self::Output(stream) => stream.request_start().map_err(|err| {
                invalidate_default_output_config();
                PlayStreamError::from(err)
            }),
        }
    }

    fn pause(&self) -> Result<(), PauseStreamError> {
        match self {
            Self::Input(_) => Err(BackendSpecificError {
                description: "Pause called on the input stream.".to_owned(),
            }
            .into()),
            Self::Output(stream) => stream.request_pause().map_err(PauseStreamError::from),
        }
    }
}
