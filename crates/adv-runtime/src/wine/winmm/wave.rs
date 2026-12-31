use super::*;
use adv_cpu::GuestMemExt;
use adv_device::queue::{QueueBuffer, QueueHandle, Samples};
use std::collections::BTreeMap;

const DRVM_MAPPER_PREFERRED_GET: u32 = 0x2015;

/// Fields of a WAVEHDR. Its data pointer comes first.
struct Header {
    size: u32,
    length: u64,
    flags: u64,
    loops: u64,
    next: u64,
}
impl Header {
    fn of(env: &ServiceEnv<'_>) -> Self {
        if env.is_64() {
            Self {
                size: 48,
                length: 8,
                flags: 24,
                loops: 28,
                next: 32,
            }
        } else {
            Self {
                size: 32,
                length: 4,
                flags: 16,
                loops: 20,
                next: 24,
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Format {
    pub channels: u16,
    pub rate: u32,
    pub bits: u16,
    pub tag: u16,
    pub align: u16,
    pub bytes_sec: u32,
}
impl Format {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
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
    pub fn samples_into(self, bytes: &[u8], out: &mut Vec<f32>) {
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
pub(super) fn read(env: &ServiceEnv<'_>, at: u64) -> Result<u32, String> {
    env.mem().read_u32(at).map_err(|e| e.to_string())
}
pub(super) fn write(env: &mut ServiceEnv<'_>, at: u64, value: u32) -> Result<(), String> {
    env.mem_mut()
        .write_u32(at, value)
        .map_err(|e| e.to_string())
}
fn read_pointer(env: &ServiceEnv<'_>, at: u64) -> Result<u64, String> {
    env.mem().read_ptr(at).map_err(|e| e.to_string())
}
fn write_pointer(env: &mut ServiceEnv<'_>, at: u64, value: u64) -> Result<(), String> {
    env.mem_mut()
        .write_ptr(at, value)
        .map_err(|e| e.to_string())
}

fn forward(env: &mut ServiceEnv<'_>, name: &str, args: Vec<u64>) -> ServiceOutcome {
    original(env, name, args, |_, result| {
        ServiceOutcome::Return(result.value())
    })
}
struct Wave {
    format: Format,
    device: u32,
    callback: Callback,
    /// Headers written and not yet done, in play order.
    headers: VecDeque<u64>,
    read_scratch: Vec<u8>,
    queue: QueueHandle,
    /// Headers the queue had no room for yet, in order.
    waiting: VecDeque<QueueBuffer>,
    /// Completions the mixer settled, as (position at the header's end,
    /// header), in order.
    done: VecDeque<(u64, u64)>,
    /// The position when paused.
    paused: Option<u64>,
    volume: u32,
    /// Written headers the mixer may still read, in play order, for
    /// refreshing; none for PlaySound.
    mirrored: VecDeque<Mirrored>,
}
/// A written header's samples and where the guest keeps them.
struct Mirrored {
    /// Its hand-over index in the queue.
    index: u64,
    header: u64,
    data: u64,
    frames: usize,
    samples: Samples,
    begin_loop: bool,
    end_loop: bool,
}
impl Wave {
    /// Hand waiting headers to the queue, in order.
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
    devices: BTreeMap<u32, Wave>,
}

pub(super) fn call(env: &mut ServiceEnv<'_>, name: &str, args: Vec<u64>) -> ServiceOutcome {
    if name == "waveOutOpen" {
        let callback = args[3];
        let flags = args[5] as u32;
        return check_callback(env, callback, flags, Box::new(move |env| open(env, args)));
    }
    if name == "waveOutGetNumDevs" {
        return ServiceOutcome::Return(1);
    }
    // The mapper's preferred device is the one device counted above.
    if name == "waveOutMessage"
        && args[0] as u32 == u32::MAX
        && args[1] as u32 == DRVM_MAPPER_PREFERRED_GET
    {
        if args[2] == 0 || args[3] == 0 {
            return ServiceOutcome::Return(11); // MMSYSERR_INVALPARAM
        }
        return match write(env, args[2], 0).and_then(|()| write(env, args[3], 0)) {
            Ok(()) => ServiceOutcome::Return(0),
            Err(error) => ServiceOutcome::Fail(error),
        };
    }
    if name.contains("Pitch") || name.contains("PlaybackRate") {
        return ServiceOutcome::Return(8);
    }
    if name.contains("DevCaps") || name == "waveOutMessage" {
        let mut args = args;
        if let Some(wave) = env.ext.get::<Waves>().devices.get(&(args[0] as u32)) {
            args[0] = if name == "waveOutMessage" {
                0
            } else {
                wave.device.into()
            };
        }
        return forward(env, name, args);
    }
    if !env
        .ext
        .get::<Waves>()
        .devices
        .contains_key(&(args[0] as u32))
    {
        return forward(env, name, args);
    }
    match result(env, name, &args) {
        Ok((value, Some(notice))) => deliver(env, notice, value),
        Ok((value, None)) => ServiceOutcome::Return(value),
        Err(error) => ServiceOutcome::Fail(error),
    }
}
fn result(
    env: &mut ServiceEnv<'_>,
    name: &str,
    a: &[u64],
) -> Result<(u32, Option<Notice>), String> {
    pump(env)?;
    let layout = Header::of(env);
    let handle = a[0] as u32;
    let audio = env.ext.get::<AudioControl>().clone();
    let time = now(env);
    let id = source(env, handle);
    let mut waves = std::mem::take(env.ext.get_mut::<Waves>());
    let wave = waves.devices.get_mut(&handle).unwrap();
    let result = match name {
        "waveOutClose" => {
            if !wave.headers.is_empty() {
                33
            } else {
                audio.remove_pcm(id);
                let callback = wave.callback;
                waves.devices.remove(&handle);
                *env.ext.get_mut::<Waves>() = waves;
                return Ok((
                    0,
                    Some(Notice {
                        callback,
                        message: 0x3bc,
                        param: 0,
                    }),
                ));
            }
        }
        "waveOutPrepareHeader" | "waveOutUnprepareHeader" => {
            if a[1] == 0 || (a[2] as u32) < layout.size {
                11
            } else {
                let flags = read(env, a[1] + layout.flags)?;
                if name == "waveOutUnprepareHeader" && flags & 16 != 0 {
                    33
                } else {
                    let flags = if name == "waveOutPrepareHeader" {
                        if flags & 2 != 0 {
                            flags
                        } else {
                            (flags | 2) & !17
                        }
                    } else {
                        flags & !2
                    };
                    write(env, a[1] + layout.flags, flags)?;
                    0
                }
            }
        }
        "waveOutWrite" => {
            let flags = read(env, a[1] + layout.flags)?;
            if read_pointer(env, a[1])? == 0 || flags & 2 == 0 {
                34
            } else if flags & 16 != 0 {
                33
            } else {
                let length = read(env, a[1] + layout.length)? / u32::from(wave.format.align)
                    * u32::from(wave.format.align);
                let byte_len = length as usize;
                wave.read_scratch.resize(byte_len, 0);
                let data = read_pointer(env, a[1])?;
                env.mem()
                    .read(data, &mut wave.read_scratch[..byte_len])
                    .map_err(|e| e.to_string())?;
                if let Some(&last) = wave.headers.back() {
                    write_pointer(env, last + layout.next, a[1])?;
                }
                write_pointer(env, a[1] + layout.next, 0)?;
                write(env, a[1] + layout.flags, (flags | 16) & !1)?;
                // The whole header converts now, as it always has; the
                // mixer plays it, and repeats loop groups, from here.
                let mut samples = Vec::new();
                wave.format
                    .samples_into(&wave.read_scratch[..byte_len], &mut samples);
                let buffer = QueueBuffer::new(
                    samples,
                    a[1],
                    flags & 4 != 0,
                    flags & 8 != 0,
                    read(env, a[1] + layout.loops)?,
                    time,
                );
                // The guest may rewrite the header in place as it plays,
                // as winmm reads it while playing on Windows.
                wave.mirrored.push_back(Mirrored {
                    index: wave.queue.pushed() + wave.waiting.len() as u64,
                    header: a[1],
                    data,
                    frames: byte_len / usize::from(wave.format.align),
                    samples: buffer.samples.clone(),
                    begin_loop: buffer.begin_loop,
                    end_loop: buffer.end_loop,
                });
                wave.waiting.push_back(buffer);
                wave.feed();
                wave.headers.push_back(a[1]);
                env.ext.get_mut::<Stats>().wave_headers += 1;
                0
            }
        }
        "waveOutPause" => {
            if wave.paused.is_none() {
                let frames = wave.queue.frames(time);
                wave.paused = Some(frames);
                audio.pause_queue(id, Some(frames));
            }
            0
        }
        "waveOutRestart" => {
            if wave.paused.take().is_some() {
                audio.pause_queue(id, None);
            }
            0
        }
        "waveOutReset" => {
            audio.flush_queue(id, &mut wave.queue);
            for &at in &wave.headers {
                complete(env, wave.callback, at)?;
            }
            wave.headers.clear();
            wave.waiting.clear();
            wave.mirrored.clear();
            wave.done.clear();
            wave.paused = None;
            0
        }
        "waveOutBreakLoop" => {
            audio.break_loop(id, &wave.queue);
            0
        }
        "waveOutGetPosition" => {
            if a[1] == 0 || a[2] as u32 == 0 {
                11
            } else if (a[2] as u32) < 12 {
                1
            } else {
                let frames = wave.paused.unwrap_or_else(|| wave.queue.frames(time));
                let kind = read(env, a[1])?;
                if kind == 2 {
                    write(env, a[1] + 4, frames as u32)?;
                } else {
                    write(env, a[1], 4)?;
                    write(
                        env,
                        a[1] + 4,
                        ((frames * u64::from(wave.format.bytes_sec)
                            + u64::from(wave.format.rate) / 2)
                            / u64::from(wave.format.rate)) as u32,
                    )?;
                }
                0
            }
        }
        "waveOutGetID" => {
            if a[1] == 0 {
                11
            } else {
                write(env, a[1], wave.device)?;
                0
            }
        }
        "waveOutGetVolume" => {
            if a[1] == 0 {
                11
            } else {
                write(env, a[1], wave.volume)?;
                0
            }
        }
        "waveOutSetVolume" => {
            wave.volume = a[1] as u32;
            audio.set_stereo_gain(id, gain(wave.volume));
            0
        }
        _ => 8,
    };
    *env.ext.get_mut::<Waves>() = waves;
    if name == "waveOutWrite" && result == 0 {
        audio.sync_clock(env.services.clock.now_us());
        pump(env)?;
    }
    if matches!(name, "waveOutWrite" | "waveOutRestart") && result == 0 {
        wake_worker(env);
    }
    Ok((result, None))
}
fn gain(volume: u32) -> [f32; 2] {
    [
        (volume & 65535) as f32 / 65535.0,
        (volume >> 16) as f32 / 65535.0,
    ]
}
fn complete(env: &mut ServiceEnv<'_>, callback: Callback, at: u64) -> Result<(), String> {
    if at == 0 {
        return Ok(());
    }
    let at_flags = at + Header::of(env).flags;
    let flags = read(env, at_flags)?;
    write(env, at_flags, (flags | 1) & !16)?;
    env.ext.get_mut::<Stats>().wave_completed += 1;
    notify(
        env,
        Notice {
            callback,
            message: 0x3bd,
            param: at,
        },
    )
}

/// Settle what the mixer played. The result is when to do so again, on the
/// guest's clock.
pub(super) fn pump(env: &mut ServiceEnv<'_>) -> Result<Option<u64>, String> {
    let audio = env.ext.get::<AudioControl>().clone();
    let now = now(env);
    let guest = env.services.clock.now_us();
    let mut waves = std::mem::take(env.ext.get_mut::<Waves>());
    for event in audio.take_queue_events(env.services.pid) {
        if let adv_device::AudioEvent::Done {
            source,
            epoch,
            tag,
            frames,
        } = event
            && let Some(wave) = waves.devices.get_mut(&(source as u32))
            && epoch == wave.queue.epoch()
        {
            wave.done.push_back((frames, tag));
        }
    }
    let mut next = None;
    for wave in waves.devices.values_mut() {
        wave.feed();
        // A header is done once the position the guest reads passed its end.
        let position = wave.paused.unwrap_or_else(|| wave.queue.frames(now));
        while wave.done.front().is_some_and(|&(end, _)| end <= position) {
            let (_, at) = wave.done.pop_front().unwrap();
            complete(env, wave.callback, at)?;
            if let Some(index) = wave.headers.iter().position(|&header| header == at) {
                wave.headers.remove(index);
            }
            wave.mirrored.retain(|mirrored| mirrored.header != at);
        }
        refresh(env, wave)?;
        if wave.paused.is_none() && !wave.headers.is_empty() {
            let due = wave.done.front().map_or(now + 10_000, |&(end, _)| {
                let rate = u64::from(wave.format.rate);
                (now + ((end - position) * 1_000_000).div_ceil(rate)).min(now + 10_000)
            });
            let deadline = guest + due.saturating_sub(now);
            next = Some(next.map_or(deadline, |n: u64| n.min(deadline)));
        }
    }
    *env.ext.get_mut::<Waves>() = waves;
    Ok(next)
}

/// Once the mixer asks, read the next 30 ms it will play from the headers'
/// memory again, following loop groups back to their start, so an in-place
/// rewrite sounds within about that lead.
fn refresh(env: &mut ServiceEnv<'_>, wave: &mut Wave) -> Result<(), String> {
    let Some(mirror) = wave.queue.state.mirrored() else {
        return Ok(());
    };
    if !mirror.take() {
        return Ok(());
    }
    let (index, mut offset, read) = mirror.cursor();
    let lead = (u64::from(wave.format.rate) * adv_device::xaudio2::LOOPING_REFRESH_US / 1_000_000)
        .max(1) as usize;
    let Some(mut at) = wave.mirrored.iter().position(|m| m.index == index) else {
        // Nothing written is left to read: what comes is read when written.
        mirror.refreshed(read, lead as u64);
        return Ok(());
    };
    let align = usize::from(wave.format.align);
    let channels = usize::from(wave.format.channels);
    let mut left = lead;
    let mut samples = Vec::new();
    // Each buffer at most twice: a loop group wraps once within the lead.
    for _ in 0..wave.mirrored.len() * 2 {
        let mirrored = &wave.mirrored[at];
        let frames = mirrored.frames.saturating_sub(offset).min(left);
        if frames != 0 {
            wave.read_scratch.resize(frames * align, 0);
            env.mem()
                .read(
                    mirrored.data + (offset * align) as u64,
                    &mut wave.read_scratch,
                )
                .map_err(|e| e.to_string())?;
            wave.format.samples_into(&wave.read_scratch, &mut samples);
            for (slot, sample) in mirrored.samples[offset * channels..].iter().zip(&samples) {
                slot.store(sample.to_bits(), std::sync::atomic::Ordering::Relaxed);
            }
            left -= frames;
        }
        if left == 0 {
            break;
        }
        let start = mirrored.end_loop.then(|| {
            (0..=at)
                .rev()
                .find(|&group| wave.mirrored[group].begin_loop)
                .unwrap_or(at)
        });
        at = match start {
            Some(start) => start,
            None if at + 1 < wave.mirrored.len() => at + 1,
            None => break,
        };
        offset = 0;
    }
    mirror.refreshed(read, (lead - left) as u64);
    Ok(())
}

pub(super) fn play_sound(
    env: &mut ServiceEnv<'_>,
    format: Format,
    bytes: &[u8],
    looping: bool,
) -> u32 {
    let waves = env.ext.get_mut::<Waves>();
    waves.next += 1;
    let handle = 0x6000_0000 | waves.next;
    let callback = Callback {
        handle,
        target: 0,
        instance: 0,
        flags: 0,
    };
    let mut samples = Vec::new();
    format.samples_into(bytes, &mut samples);
    let handed_us = now(env);
    let source = source(env, handle);
    let Ok(queue) =
        env.ext
            .get::<AudioControl>()
            .add_queue(source, format.rate, format.channels, [1.0; 2])
    else {
        // No source: the sound is already finished.
        return handle;
    };
    let mut wave = Wave {
        format,
        device: u32::MAX,
        callback,
        headers: VecDeque::from([0]),
        read_scratch: Vec::new(),
        queue,
        waiting: VecDeque::from([QueueBuffer::new(
            samples,
            0,
            looping,
            looping,
            if looping { u32::MAX } else { 0 },
            handed_us,
        )]),
        done: VecDeque::new(),
        paused: None,
        volume: u32::MAX,
        mirrored: VecDeque::new(),
    };
    wave.feed();
    env.ext.get_mut::<Waves>().devices.insert(handle, wave);
    env.ext.get_mut::<Stats>().wave_headers += 1;
    handle
}
pub(super) fn sound_finished(ext: &Ext, handle: u32) -> bool {
    ext.get::<Waves>()
        .devices
        .get(&handle)
        .is_none_or(|w| w.headers.is_empty())
}
pub(super) fn discard_sound(env: &mut ServiceEnv<'_>, handle: u32) {
    env.ext.get_mut::<Waves>().devices.remove(&handle);
    env.ext
        .get::<AudioControl>()
        .remove_pcm(source(env, handle));
}

fn open(env: &mut ServiceEnv<'_>, args: Vec<u64>) -> ServiceOutcome {
    let mut bytes = [0; 40];
    if env.mem().read(args[2], &mut bytes[..16]).is_err() {
        return ServiceOutcome::Return(11);
    }
    if u16::from_le_bytes([bytes[0], bytes[1]]) == 0xfffe
        && env.mem().read(args[2], &mut bytes).is_err()
    {
        return ServiceOutcome::Return(11);
    }
    let Some(format) = Format::parse(&bytes) else {
        return forward(env, "waveOutOpen", args);
    };
    let device = args[1] as u32;
    if !matches!(device, 0 | 0xffff | u32::MAX) {
        return ServiceOutcome::Return(2);
    }
    if args[5] & 1 != 0 {
        return ServiceOutcome::Return(0);
    }
    if args[0] == 0 {
        return ServiceOutcome::Return(11);
    }
    let waves = env.ext.get_mut::<Waves>();
    waves.next += 1;
    let handle = 0x6000_0000 | waves.next;
    let callback = Callback {
        handle,
        target: args[3],
        instance: args[4],
        flags: args[5] as u32 & 0x70000,
    };
    let source = source(env, handle);
    let queue = match env.ext.get::<AudioControl>().add_queue(
        source,
        format.rate,
        format.channels,
        [1.0; 2],
    ) {
        Ok(queue) => queue,
        Err(_) => return ServiceOutcome::Return(7), // MMSYSERR_NOMEM
    };
    // The pump runs at least every 10 ms while headers are out, within
    // half the 30 ms refresh lead, so a refresh needs no wake of its own.
    queue.state.mirror(adv_device::feed::Wake::None);
    env.ext.get_mut::<Waves>().devices.insert(
        handle,
        Wave {
            format,
            device: if device == 0 { 0 } else { u32::MAX },
            callback,
            headers: VecDeque::new(),
            read_scratch: Vec::new(),
            queue,
            waiting: VecDeque::new(),
            done: VecDeque::new(),
            paused: None,
            volume: u32::MAX,
            mirrored: VecDeque::new(),
        },
    );
    if let Err(error) = write_pointer(env, args[0], handle.into()) {
        return ServiceOutcome::Fail(error);
    }
    start_worker(
        env,
        Notice {
            callback,
            message: 0x3bb,
            param: 0,
        },
    )
}

pub(super) fn is_native(ext: &Ext, handle: u32) -> bool {
    ext.get::<Waves>().devices.contains_key(&handle)
}
