//! Buffer and 3D semantics beneath their entries.
//!
//! An entry decodes its convention's arguments and moves the caller's memory;
//! each call here takes decoded values and returns its results by value. A
//! refusal is the HRESULT the method answers, and a [`CallError`] ends the call
//! as a fault.
use super::*;

/// What a caller asked of a new buffer, already admitted.
pub struct BufferSpec {
    pub flags: u32,
    pub len: u32,
    pub format: Format,
    /// The format as the caller described it.
    pub described: Vec<u8>,
    pub level: u32,
}

/// Why no buffer can have `flags`.
pub fn refuse_flags(e: &mut ServiceEnv<'_>, api: &str, flags: u32) -> Option<u32> {
    // Software PCM supports 3D and effects, without hardware voices. Like
    // Windows, a primary buffer ignores DSBCAPS_LOCHARDWARE.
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
        count_create_failure_ext(e.ext, CreateFailure::Flags);
        return Some(INVALID); // Deferred and fixed allocation are mutually exclusive.
    }
    if flags & (CTRL_3D | MUTE_3D_AT_MAX_DISTANCE) == MUTE_3D_AT_MAX_DISTANCE {
        count_create_failure_ext(e.ext, CreateFailure::Flags);
        return Some(INVALID);
    }
    if unsupported != 0 {
        count_create_failure_ext(e.ext, CreateFailure::Flags);
        adv_abi::warn_unavailable_service(
            e,
            api,
            &format!(
                "software PCM buffer flags are unsupported: flags=0x{flags:08x}, unsupported_mask=0x{unsupported:08x}; hardware voices are unavailable (HRESULT=0x80004001)"
            ),
        );
        return Some(UNSUPPORTED);
    }
    None
}

/// The primary buffer `device` already has, retained for the caller, or null.
pub fn existing_primary(e: &mut ServiceEnv<'_>, device: u32) -> Result<u32, u32> {
    let com = e.ext.get::<Sound>().com;
    let existing = com
        .get::<Object>(&e.services.objects, device.into())
        .map_or(0, |o| o.primary);
    if existing != 0
        && com
            .add_ref::<Object>(&mut e.services.objects, existing.into())
            .is_none()
    {
        count_create_failure_ext(e.ext, CreateFailure::ComAllocation);
        return Err(OUT_OF_MEMORY);
    }
    Ok(existing)
}

/// The length a buffer of `format` gets when its caller asks for `len`.
pub fn buffer_length(
    e: &mut ServiceEnv<'_>,
    version8: bool,
    flags: u32,
    len: u32,
    format: &Format,
) -> Result<u32, u32> {
    let primary = flags & 1 != 0;
    // DirectSound 8 takes 3D sources in mono and without pan control; earlier
    // versions take either.
    if version8
        && !primary
        && flags & CTRL_3D != 0
        && (format.channels != 1 || flags & CTRL_PAN != 0)
    {
        count_create_failure_ext(e.ext, CreateFailure::Format);
        return Err(INVALID);
    }
    if (!primary && (len == 0 || len > DSBSIZE_MAX)) || (primary && len != 0) {
        count_create_failure_ext(e.ext, CreateFailure::Size);
        return Err(INVALID);
    }
    // Like Windows, a length between whole frames rounds up to one.
    Ok(len.next_multiple_of(format.align().max(1)))
}

/// Why a buffer cannot have effects. `average` is its described byte rate.
pub fn refuse_effects(
    e: &mut ServiceEnv<'_>,
    api: &str,
    flags: u32,
    len: u32,
    format: &Format,
    average: u32,
) -> Option<u32> {
    if average != format.rate * format.align() {
        count_create_failure_ext(e.ext, CreateFailure::Format);
        return Some(0x88780064); // DSERR_BADFORMAT, no publication.
    }
    // Effects take mono or stereo 8- or 16-bit PCM, as on Windows.
    if !matches!(format.bits, 8 | 16) || format.float || format.channels > 2 {
        count_create_failure_ext(e.ext, CreateFailure::Effects);
        adv_abi::warn_unavailable_service(
            e,
            api,
            &format!(
                "CTRLFX empty-chain profile requires 8- or 16-bit PCM: flags=0x{flags:08x}, bytes={len}, rate={}, channels={}, bits={} (HRESULT=0x80004001)",
                format.rate, format.channels, format.bits,
            ),
        );
        return Some(UNSUPPORTED);
    }
    if u64::from(len) * 1000 < u64::from(format.rate) * u64::from(format.align()) * 150 {
        count_create_failure_ext(e.ext, CreateFailure::Effects);
        return Some(0x887800b4); // DSERR_BUFFERTOOSMALL; preserve output.
    }
    None
}

/// Create a buffer of `device`, stopped and silent.
pub fn create_buffer(
    e: &mut ServiceEnv<'_>,
    device: u32,
    spec: BufferSpec,
) -> Result<Result<u32, u32>, CallError> {
    let BufferSpec {
        flags,
        len,
        format,
        described,
        level,
    } = spec;
    let primary = flags & 1 != 0;
    let wide = e.is_64();
    let com = e.ext.get::<Sound>().com;
    let audio_id = e.ext.get::<Sound>().next_audio_id;
    let Some(next_audio_id) = e.ext.get::<Sound>().next_source_id() else {
        count_create_failure_ext(e.ext, CreateFailure::SourceId);
        return Ok(Err(OUT_OF_MEMORY));
    };
    let Some(ptr) = object(
        e,
        Kind::Buffer,
        flags & 0x100 != 0,
        spatial_interface(flags),
        primary,
    )
    .inspect_err(|_| count_create_failure_ext(e.ext, CreateFailure::ComAllocation))?
    else {
        count_create_failure_ext(e.ext, CreateFailure::ComAllocation);
        return Ok(Err(OUT_OF_MEMORY));
    };
    let (base, region) = if primary {
        (0u64, None)
    } else {
        let mapped_len = adv_machine::vm::align_up(len, 4096);
        if let Some((vm, cpu)) = e.vm.as_win32_mut() {
            let Some(base32) = vm.reserve(mapped_len) else {
                count_create_failure_ext(e.ext, CreateFailure::GuestReservation);
                release(e, ptr);
                return Ok(Err(OUT_OF_MEMORY));
            };
            let region = match cpu.map_shared_audio(base32, mapped_len) {
                Ok(region) => region,
                Err(error) => {
                    count_create_failure_ext(e.ext, CreateFailure::SharedMapping);
                    let _ = vm.free(cpu, base32);
                    release(e, ptr);
                    return Err(CallError::Fail(format!("shared audio mapping: {error}")));
                }
            };
            (u64::from(base32), Some(region))
        } else {
            match e.vm.map_shared_audio_region(mapped_len) {
                Ok((base64, region)) => (base64, Some(region)),
                Err(_) => {
                    count_create_failure_ext(e.ext, CreateFailure::GuestReservation);
                    release(e, ptr);
                    return Ok(Err(OUT_OF_MEMORY));
                }
            }
        }
    };
    if !primary && format.bits == 8 {
        const SILENCE_CHUNK: [u8; 4096] = [128; 4096];
        let mut written = 0u32;
        let mut write_err = None;
        while written < len {
            let chunk = (len - written).min(SILENCE_CHUNK.len() as u32) as usize;
            if let Err(error) =
                e.vm.mem_mut()
                    .write(base + u64::from(written), &SILENCE_CHUNK[..chunk])
            {
                write_err = Some(error);
                break;
            }
            written += chunk as u32;
        }
        if let Some(error) = write_err {
            count_create_failure_ext(e.ext, CreateFailure::PcmInitialization);
            e.vm.free_storage(base);
            release(e, ptr);
            return Err(CallError::Fail(error.to_string()));
        }
    }
    let s = e.ext.get_mut::<Sound>();
    let spatial =
        (!primary && flags & CTRL_3D != 0).then(|| Deferred::new(Source::new(format.rate)));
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
            count_create_failure_ext(e.ext, CreateFailure::MixerAdmission);
            if base != 0 {
                e.vm.free_storage(base);
            }
            release(e, ptr);
            return Ok(Err(OUT_OF_MEMORY));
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
                wide,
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
    let id = com
        .identity::<Object>(&e.services.objects, ptr.into())
        .unwrap();
    com.get_identity_mut(&mut e.services.objects, id)
        .unwrap()
        .buffer = Some(Buffer {
        audio_id,
        voice,
        playback_clock: s.playback_clock.clone(),
        generation: 0,
        storage: sample_storage,
        len,
        flags,
        format,
        described,
        level,
        frequency: format.rate,
        volume: 0,
        pan: 0,
        spatial,
        playing: false,
        looping: false,
        base: 0,
        last_play_us: std::sync::atomic::AtomicU64::new(0),
        notifications: Vec::new(),
        effects: Vec::new(),
        effects_acquired: false,
        acquired: false,
        locks: Vec::new(),
        writers: Default::default(),
        trace_pcm: None,
        trace_generation: 0,
        trace_chunks: None,
    });
    s.buffer_ids.insert(audio_id, id);
    if primary {
        // The device keeps its primary buffer at zero references.
        if !com.retain_internal(&mut e.services.objects, id) {
            count_create_failure_ext(e.ext, CreateFailure::ComAllocation);
            release(e, ptr);
            return Ok(Err(OUT_OF_MEMORY));
        }
        com.get_mut::<Object>(&mut e.services.objects, device.into())
            .unwrap()
            .primary = ptr;
    }
    Ok(Ok(ptr))
}

/// Create a buffer sharing the samples of `original`.
pub fn duplicate_buffer(
    e: &mut ServiceEnv<'_>,
    original: u32,
) -> Result<Result<u32, u32>, CallError> {
    let com = e.ext.get::<Sound>().com;
    let Some(orig_id) = com.identity::<Object>(&e.services.objects, original.into()) else {
        return Ok(Err(INVALID));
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
        .get_identity(&e.services.objects, orig_id)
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
        None => return Ok(Err(INVALID)),
    };
    if orig_flags & (1 | CTRL_FX) != 0 {
        // Cannot duplicate primary or effects-capable buffers.
        return Ok(Err(INVALID_CALL));
    }
    let Some(sample_storage) = orig_storage else {
        return Ok(Err(INVALID_CALL));
    };
    let audio_id = e.ext.get::<Sound>().next_audio_id;
    let Some(next_audio_id) = e.ext.get::<Sound>().next_source_id() else {
        return Ok(Err(OUT_OF_MEMORY));
    };
    let Some(ptr) = object(
        e,
        Kind::Buffer,
        orig_flags & 0x100 != 0,
        spatial_interface(orig_flags),
        false,
    )?
    else {
        return Ok(Err(OUT_OF_MEMORY));
    };
    let s = e.ext.get_mut::<Sound>();
    let orig_described = com
        .get_identity(&e.services.objects, orig_id)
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
        base: 0,
        last_play_us: std::sync::atomic::AtomicU64::new(0),
        notifications: Vec::new(),
        effects: Vec::new(),
        effects_acquired: false,
        acquired: false,
        locks: Vec::new(),
        writers: Default::default(),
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
            return Ok(Err(OUT_OF_MEMORY));
        }
    };
    s.next_audio_id = next_audio_id;
    if let Some(record) = s.storage_records.get_mut(&storage_id) {
        record.live_buffers += 1;
    }
    dup_buffer.voice = Some(voice);
    let id = com
        .identity::<Object>(&e.services.objects, ptr.into())
        .unwrap();
    com.get_identity_mut(&mut e.services.objects, id)
        .unwrap()
        .buffer = Some(dup_buffer);
    s.buffer_ids.insert(audio_id, id);
    Ok(Ok(ptr))
}

/// `DSCAPS`, which holds no pointers.
pub fn device_capabilities() -> [u8; 96] {
    let mut caps = [0u8; 96];
    // Windows 11's values: continuous rates and every PCM shape,
    // certified state and driver emulation left out.
    for (off, value) in [
        (0, 96u32),
        (4, 0xf1f),
        (8, 100),
        (12, 200000),
        (16, 1),
        (20, 1),
        (24, 1),
        (28, 1),
    ] {
        caps[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    caps
}

pub fn set_level(e: &mut ServiceEnv<'_>, device: u32, level: u32) -> u32 {
    if !(1..=4).contains(&level) {
        return INVALID;
    }
    let com = e.ext.get::<Sound>().com;
    let state = com
        .get_mut::<Object>(&mut e.services.objects, device.into())
        .unwrap();
    state.level = level;
    let primary = state.primary;
    if let Some(buffer) = com
        .get_mut::<Object>(&mut e.services.objects, primary.into())
        .and_then(|o| o.buffer.as_mut())
    {
        buffer.level = level;
    }
    0
}

/// The length notifications of `parent` must lie in, unless it is playing.
pub fn notified_length(e: &ServiceEnv<'_>, parent: u32) -> Result<u32, u32> {
    let buffer = e
        .ext
        .get::<Sound>()
        .buffer(&e.services.objects, parent)
        .unwrap();
    if buffer.playing {
        return Err(INVALID_CALL);
    }
    Ok(buffer.len)
}

/// Whether `handle` can be signaled at `offset`, `u32::MAX` meaning a stop.
pub fn valid_notification(e: &mut ServiceEnv<'_>, len: u32, offset: u32, handle: u32) -> bool {
    let event = match e.ext.get::<Sound>().host.events {
        Some(events) => (events.valid)(e, handle),
        None => matches!(
            e.services.objects.get(handle),
            Some(adv_machine::Object::Event { .. })
        ),
    };
    event && (offset == u32::MAX || offset < len)
}

pub fn set_notifications(e: &mut ServiceEnv<'_>, parent: u32, entries: Vec<(u32, u32)>, now: u64) {
    let s = e.ext.get_mut::<Sound>();
    let buffer = buffer_mut(s.com, &mut e.services.objects, parent);
    buffer.notifications = entries;
    s.audio
        .set_notifications(buffer.audio_id, buffer.notifications.clone());
    if let Some(trace) = s.trace.as_mut() {
        let _ = writeln!(
            trace,
            "notifications us={now} id={parent:08x} entries={:?}",
            buffer.notifications
        );
    }
}

pub(super) fn buffer_mut(com: Com, objects: &mut Objects, pointer: u32) -> &mut Buffer {
    com.get_mut::<Object>(objects, pointer.into())
        .unwrap()
        .buffer
        .as_mut()
        .unwrap()
}

/// Why a buffer cannot be played as asked.
pub fn refuse_play(
    e: &mut ServiceEnv<'_>,
    pointer: u32,
    reserved: u32,
    priority: u32,
    flags: u32,
) -> Option<u32> {
    let s = e.ext.get::<Sound>();
    let deferred = s.buffer(&e.services.objects, pointer).unwrap().flags & LOC_DEFER != 0;
    let allocation = flags & !1;
    if reserved != 0
        || (!deferred && (priority != 0 || allocation != 0))
        || !matches!(allocation, 0 | 2 | 4)
    {
        return Some(INVALID);
    }
    if allocation == 2 {
        adv_abi::warn_unavailable_service(
            e,
            "dsound.dll!IDirectSoundBuffer8::Play",
            "deferred hardware voices are unavailable",
        );
        return Some(INVALID_CALL);
    }
    None
}

/// `DSBCAPS`, which holds no pointers, as words.
pub fn buffer_capabilities(buf: &Buffer) -> [u32; 5] {
    let flags = if buf.flags & LOC_DEFER != 0 {
        buf.flags
    } else {
        buf.flags | 8
    };
    [20, flags, buf.len, 0, 0]
}

/// A buffer property its getter writes as one word.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    Volume,
    Pan,
    Frequency,
    Status,
}

/// Like Windows, volume and pan need their controls before the output is
/// checked, and a primary's frequency is never available.
pub fn read(buf: &Buffer, reading: Reading, has_output: bool, now: u64) -> Result<u32, u32> {
    let control = match reading {
        Reading::Volume => CTRL_VOLUME,
        Reading::Pan => CTRL_PAN,
        Reading::Frequency | Reading::Status => 0,
    };
    if buf.flags & control != control {
        return Err(CONTROL_UNAVAILABLE);
    }
    if !has_output {
        return Err(INVALID);
    }
    if reading == Reading::Frequency && buf.flags & 1 != 0 && buf.flags & CTRL_FREQUENCY == 0 {
        return Err(CONTROL_UNAVAILABLE);
    }
    Ok(match reading {
        Reading::Volume => buf.volume as u32,
        Reading::Pan => buf.pan as u32,
        Reading::Frequency => buf
            .spatial
            .map_or(buf.frequency, |source| source.applied.frequency),
        Reading::Status => {
            u32::from(buf.playing && !buf.finished(now))
                | if buf.playing && buf.looping { 4 } else { 0 }
                | if buf.acquired { 0x10 } else { 0 }
        }
    })
}

pub fn set_volume(s: &Sound, buf: &mut Buffer, volume: i32) -> Result<(), u32> {
    if buf.flags & CTRL_VOLUME == 0 {
        return Err(CONTROL_UNAVAILABLE);
    }
    if !(-10000..=0).contains(&volume) {
        return Err(INVALID);
    }
    buf.volume = volume;
    spatialize(&s.audio, &s.listener.applied, buf);
    Ok(())
}

pub fn set_pan(s: &Sound, buf: &mut Buffer, pan: i32) -> Result<(), u32> {
    // A primary checks the control first, a secondary the range.
    let primary = buf.flags & 1 != 0;
    if primary && buf.flags & CTRL_PAN == 0 {
        return Err(CONTROL_UNAVAILABLE);
    }
    if !(-10000..=10000).contains(&pan) {
        return Err(INVALID);
    }
    if buf.flags & CTRL_PAN == 0 {
        return Err(CONTROL_UNAVAILABLE);
    }
    buf.pan = pan;
    spatialize(&s.audio, &s.listener.applied, buf);
    Ok(())
}

/// Set the playback rate, zero meaning the format's own.
pub fn set_frequency(s: &Sound, buf: &mut Buffer, frequency: u32) -> Result<(), u32> {
    if buf.flags & 1 != 0 || buf.flags & CTRL_FREQUENCY == 0 {
        return Err(CONTROL_UNAVAILABLE);
    }
    let freq = if frequency == 0 {
        buf.format.rate
    } else {
        frequency
    };
    if !(100..=200000).contains(&freq) {
        return Err(INVALID);
    }
    // A 3D source keeps the requested rate and plays it Doppler-shifted.
    let rate = match buf.spatial.as_mut() {
        Some(source) => {
            source.set(spatial::IMMEDIATE, |source| source.frequency = freq);
            mix(&s.listener.applied, buf).1
        }
        None => freq,
    };
    if (buf.spatial.is_none() || rate != buf.frequency) && !retune(&s.audio, buf, rate) {
        return Err(INVALID_CALL);
    }
    Ok(())
}

/// Whether a buffer takes a format, settled before one is read.
pub fn admit_format(buf: &Buffer) -> Result<(), u32> {
    if buf.flags & 1 == 0 {
        return Err(INVALID_CALL);
    }
    if buf.level == NORMAL {
        return Err(PRIORITY_NEEDED);
    }
    Ok(())
}

/// Whether a primary buffer can take the format `described`. An entry asks
/// before it reads the extensible fields, which an inconsistent header need
/// not have.
pub fn check_format(described: &[u8]) -> Result<(), u32> {
    let channels = u16::from_le_bytes([described[2], described[3]]);
    let extensible = described[..2] == [0xfe, 0xff];
    let overwide = extensible
        && described.len() >= 20
        && u16::from_le_bytes([described[18], described[19]])
            > u16::from_le_bytes([described[14], described[15]]);
    if !consistent(described) || overwide {
        return Err(INVALID);
    }
    if channels > 2 && !extensible {
        return Err(ALLOCATED);
    }
    Ok(())
}

/// Describe a primary buffer as `described`, which passed [`check_format`] and
/// whose fields are `format` when the mixer has them.
///
/// Like Windows, the primary keeps any consistent format as given; the mixer's
/// output does not depend on it.
pub fn set_format(buf: &mut Buffer, described: Vec<u8>, format: Option<Format>) {
    if let Some(format) = format {
        buf.format = format;
        buf.frequency = format.rate;
    }
    buf.described = described;
}

pub fn set_position(s: &Sound, buf: &mut Buffer, position: u32) -> Result<(), u32> {
    if position >= buf.len {
        return Err(INVALID);
    }
    let base = position / buf.format.align() * buf.format.align();
    let generation = buf.generation.wrapping_add(1);
    s.audio.seek_ring(buf.audio_id, base, generation);
    buf.base = base;
    buf.last_play_us
        .store(0, std::sync::atomic::Ordering::Relaxed);
    buf.generation = generation;
    Ok(())
}

/// Play a buffer from where it stands, or from its start once it has ended.
pub fn play(
    mem: &dyn GuestMem,
    s: &mut Sound,
    buf: &mut Buffer,
    pointer: u32,
    now: u64,
    looping: bool,
) -> Result<(), CallError> {
    if buf.flags & LOC_DEFER != 0 {
        buf.acquire();
    }
    let ended = buf.finished(now);
    if ended {
        buf.writers.clear();
    }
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
                mem.read(buf.storage_addr(), &mut bytes)
                    .map_err(|error| error.to_string())?;
            }
            let hash = bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });
            buf.trace_generation += 1;
            let generation = buf.trace_generation;
            let _ = writeln!(
                trace,
                "start us={now} id={pointer:08x} generation={generation} storage={:08x} bytes={} hash={hash:016x} base={} loop={} rate={} channels={} bits={}",
                buf.storage_addr(),
                buf.len,
                base,
                u32::from(looping),
                buf.frequency,
                buf.format.channels,
                buf.format.bits
            );
            if buf.len != 0
                && let Some(dir) = s.trace_pcm_dir.as_ref()
            {
                let path = dir.join(format!("{now}-{pointer:08x}-{generation}-{hash:016x}.pcm"));
                std::fs::write(&path, &bytes)
                    .map_err(|error| format!("cannot write audio diagnostic {path:?}: {error}"))?;
                let _ = writeln!(
                    trace,
                    "dump us={now} id={pointer:08x} generation={generation} path={path:?}"
                );
                if s.trace_pcm_chunks {
                    let path = dir.join(format!("chunks-{now}-{pointer:08x}-{generation}.pcm"));
                    let file = std::fs::File::create(&path)
                        .map_err(|error| format!("cannot write audio chunks {path:?}: {error}"))?;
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
            mem.read(buf.storage_addr(), &mut bytes)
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
    // A start resumes where the buffer stopped or was set, as on
    // Windows, not where the mixer stopped mixing ahead of it.
    s.audio
        .play_ring_at(buf.audio_id, looping, generation, starting.then_some(base));
    if starting {
        buf.base = base;
        buf.last_play_us
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
    buf.generation = generation;
    buf.playing = true;
    buf.looping = looping;
    Ok(())
}

pub fn stop(s: &mut Sound, buf: &mut Buffer, now: u64) {
    let generation = buf.generation.wrapping_add(1);
    s.audio.stop_ring_generation(buf.audio_id, generation);
    buf.stop(now, s.audio.device_connected());
    buf.generation = generation;
    for &(offset, handle) in &buf.notifications {
        if offset == u32::MAX {
            s.ready_notices.push(handle);
        }
    }
}

/// A range [`plan_lock`] admitted, wrapping at the buffer's end.
pub struct Lock {
    offset: u32,
    len: u32,
    storage: u64,
    /// The pieces as (offset, length), the second empty without a wrap.
    pieces: [(u32, u32); 2],
}

impl Lock {
    /// The pieces as (address, length), null for none.
    pub fn outputs(&self) -> [(u64, u32); 2] {
        let [(offset, n1), (_, n2)] = self.pieces;
        let second = if n2 != 0 { self.storage } else { 0 };
        [(self.storage + u64::from(offset), n1), (second, n2)]
    }
}

impl Buffer {
    /// Whether a piece of the samples is locked that starts at `address`.
    #[allow(dead_code)]
    pub fn is_locked_at(&self, address: u64) -> bool {
        let Some(at) = address
            .checked_sub(self.storage_addr())
            .and_then(|off| u32::try_from(off).ok())
        else {
            return false;
        };
        self.locks.iter().any(|&(start, ..)| start == at)
    }
}

pub fn plan_lock(
    s: &Sound,
    buf: &Buffer,
    now: u64,
    offset: u32,
    len: u32,
    flags: u32,
) -> Result<Lock, u32> {
    if flags & !3 != 0 {
        return Err(INVALID);
    }
    let offset = if flags & 1 != 0 {
        buf.cursors(now, s.audio.device_connected()).1
    } else {
        offset
    };
    // DSBLOCK_ENTIREBUFFER takes the whole length from the offset.
    let len = if flags & 2 != 0 { buf.len } else { len };
    if offset >= buf.len || len == 0 || len > buf.len {
        return Err(INVALID);
    }
    let n1 = len.min(buf.len - offset);
    let pieces = [(offset, n1), (0, len - n1)];
    let overlaps = |&(at, n): &(u32, u32)| {
        n != 0
            && buf
                .locks
                .iter()
                .any(|&(other, m, _)| at < other + m && other < at + n)
    };
    if pieces.iter().any(overlaps) {
        return Err(INVALID);
    }
    let storage = buf.storage.as_ref().ok_or(INVALID_CALL)?.addr;
    Ok(Lock {
        offset,
        len,
        storage,
        pieces,
    })
}

/// Hold a planned lock once the caller has its addresses.
pub fn commit_lock(
    objects: &mut Objects,
    s: &Sound,
    pointer: u32,
    context: adv_machine::CtxId,
    lock: Lock,
) {
    let (offset, len) = (lock.offset, lock.len);
    let buf = buffer_mut(s.com, objects, pointer);
    buf.locks.extend(
        lock.pieces
            .into_iter()
            .filter(|&(_, n)| n != 0)
            .map(|(at, n)| (at, n, (offset, len))),
    );
    for_each_sharer(objects, s, pointer, |buf| {
        buf.note_writer(context, None);
        s.audio.written(buf.audio_id, offset, len);
    });
}

/// Visit every buffer playing the samples of `pointer`, itself included.
fn for_each_sharer(
    objects: &mut Objects,
    s: &Sound,
    pointer: u32,
    mut visit: impl FnMut(&mut Buffer),
) {
    let buf = buffer_mut(s.com, objects, pointer);
    let Some(storage) = buf.storage.as_ref().map(|storage| storage.id) else {
        return;
    };
    if s.storage_records
        .get(&storage)
        .is_some_and(|record| record.live_buffers <= 1)
    {
        return visit(buf);
    }
    for &id in s.buffer_ids.values() {
        if let Some(other) = s
            .com
            .get_identity_mut(objects, id)
            .and_then(|object| object.buffer.as_mut())
            && other
                .storage
                .as_ref()
                .is_some_and(|other| other.id == storage)
        {
            visit(other);
        }
    }
}

/// End the locks starting at each (address, committed length).
///
/// Each address ends the lock starting there, whatever its size; the first one
/// matching no lock stops with the earlier ones ended.
pub fn unlock(
    mem: &dyn GuestMem,
    objects: &mut Objects,
    s: &mut Sound,
    pointer: u32,
    context: adv_machine::CtxId,
    now: u64,
    pieces: [(u64, u32); 2],
) -> Result<u32, CallError> {
    let buf = buffer_mut(s.com, objects, pointer);
    let storage_addr = buf.storage_addr();
    let mut ended = [(0u32, 0u32, (0, 0)); 2];
    let mut ended_len = 0usize;
    let mut result = 0;
    for (address, size) in pieces {
        if address == 0 {
            continue;
        }
        let Some(at) = address
            .checked_sub(storage_addr)
            .and_then(|off| u32::try_from(off).ok())
        else {
            result = INVALID;
            break;
        };
        let Some(i) = buf.locks.iter().position(|&(start, _, _)| start == at) else {
            result = INVALID;
            break;
        };
        let (start, n, lock) = buf.locks.swap_remove(i);
        ended[ended_len] = (start, size.min(n), lock);
        ended_len += 1;
    }
    let ended = &ended[..ended_len];
    // A whole-buffer Lock can commit only a prefix. Conversely, both
    // pieces of a wrapping Unlock can supply a single full preload.
    let supplied = ended.iter().map(|&(_, len, _)| len).sum::<u32>();
    if let Some(dump) = buf.trace_chunks.as_mut() {
        let file_offset = dump.bytes;
        for &(start, len, _) in ended {
            if len != 0 {
                let mut bytes = vec![0; len as usize];
                mem.read(storage_addr + u64::from(start), &mut bytes)
                    .map_err(|error| error.to_string())?;
                dump.writer
                    .write_all(&bytes)
                    .map_err(|error| error.to_string())?;
                dump.bytes += u64::from(len);
            }
        }
        if let (Some(trace), Some(&(start, _, _))) = (s.trace.as_mut(), ended.first()) {
            let _ = writeln!(
                trace,
                "dma-write us={now} id={pointer:08x} generation={} byte_offset={start} count={} file_offset={file_offset} path={:?}",
                buf.trace_generation, supplied, dump.path
            );
        }
    }
    if supplied != 0 {
        for_each_sharer(objects, s, pointer, |buf| {
            buf.note_writer(context, Some(supplied));
            for &(start, len, lock) in ended {
                if len != 0 {
                    s.audio.commit_piece(buf.audio_id, start, len, lock);
                }
            }
        });
    }
    Ok(result)
}

/// Change the listener, now or at the next [`commit_deferred`].
pub fn set_listener(e: &mut ServiceEnv<'_>, apply: u32, change: impl Fn(&mut Listener)) {
    if e.ext.get_mut::<Sound>().listener.set(apply, change) {
        refresh_sources(e);
    }
}

/// Apply every deferred change to the listener and its sources.
pub fn commit_deferred(e: &mut ServiceEnv<'_>) {
    let s = e.ext.get_mut::<Sound>();
    s.listener.commit();
    for &id in s.buffer_ids.values() {
        if let Some(source) = s
            .com
            .get_identity_mut(&mut e.services.objects, id)
            .and_then(|object| object.buffer.as_mut())
            .and_then(|buffer| buffer.spatial.as_mut())
        {
            source.commit();
        }
    }
    refresh_sources(e);
}

fn refresh_sources(e: &mut ServiceEnv<'_>) {
    let s = e.ext.get::<Sound>();
    for &id in s.buffer_ids.values() {
        if let Some(buffer) = s
            .com
            .get_identity_mut(&mut e.services.objects, id)
            .and_then(|object| object.buffer.as_mut())
            .filter(|buffer| buffer.spatial.is_some())
        {
            spatialize(&s.audio, &s.listener.applied, buffer);
        }
    }
}

/// Change a 3D buffer's source, checked as it would be after the change.
pub fn set_source(
    e: &mut ServiceEnv<'_>,
    id: ComIdentity<Object>,
    apply: u32,
    update: impl Fn(&mut Source),
) -> u32 {
    let s = e.ext.get::<Sound>();
    let buffer = s
        .com
        .get_identity_mut(&mut e.services.objects, id)
        .and_then(|object| object.buffer.as_mut())
        .unwrap();
    let source = buffer.spatial.as_mut().unwrap();
    let mut checked = source.applied;
    update(&mut checked);
    if !checked.valid() {
        return INVALID;
    }
    if source.set(apply, update) {
        spatialize(&s.audio, &s.listener.applied, buffer);
    }
    0
}

/// Answer a setter of the listener or the 3D buffer behind the 3D interface of
/// buffer `parent`, when it takes its `values` rather than a structure.
pub fn set_spatial(
    e: &mut ServiceEnv<'_>,
    name: &str,
    parent: u32,
    values: [u32; 6],
    apply: u32,
) -> Result<u32, CallError> {
    let com = e.ext.get::<Sound>().com;
    let Some(id) = com.identity::<Object>(&e.services.objects, parent.into()) else {
        return Ok(INVALID);
    };
    if apply > spatial::DEFERRED {
        return Ok(INVALID);
    }
    let buffer = com
        .get_identity(&e.services.objects, id)
        .and_then(|object| object.buffer.as_ref());
    if buffer.is_some_and(|buffer| buffer.flags & 1 != 0) {
        return set_listener_values(e, name, values, apply);
    }
    if buffer.is_none_or(|buffer| buffer.spatial.is_none()) {
        return Err("3D control of a buffer without 3D processing".into());
    }
    set_source_values(e, id, name, values, apply)
}

fn set_listener_values(
    e: &mut ServiceEnv<'_>,
    name: &str,
    values: [u32; 6],
    apply: u32,
) -> Result<u32, CallError> {
    let [x1, y1, z1, x2, y2, z2] = values;
    let factor = f32::from_bits(x1);
    let vector = Vector::from_words([x1, y1, z1]);
    match name {
        "SetDistanceFactor" => {
            if factor.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
                return Ok(INVALID);
            }
            set_listener(e, apply, |listener| listener.distance_factor = factor)
        }
        "SetDopplerFactor" | "SetRolloffFactor" => {
            if !(0.0..=10.0).contains(&factor) {
                return Ok(INVALID);
            }
            if name == "SetDopplerFactor" {
                set_listener(e, apply, |listener| listener.doppler_factor = factor)
            } else {
                set_listener(e, apply, |listener| listener.rolloff_factor = factor)
            }
        }
        "SetOrientation" => {
            let top = Vector::from_words([x2, y2, z2]);
            let Some((front, top)) = spatial::orientation(vector, top) else {
                return Ok(INVALID);
            };
            set_listener(e, apply, |listener| {
                (listener.front, listener.top) = (front, top)
            })
        }
        "SetPosition" => set_listener(e, apply, |listener| listener.position = vector),
        "SetVelocity" => set_listener(e, apply, |listener| listener.velocity = vector),
        _ => {
            return Err(CallError::Fail(format!(
                "unimplemented audio method IDirectSound3DListener::{name}"
            )));
        }
    }
    Ok(0)
}

fn set_source_values(
    e: &mut ServiceEnv<'_>,
    id: ComIdentity<Object>,
    name: &str,
    values: [u32; 6],
    apply: u32,
) -> Result<u32, CallError> {
    let [first, second, third, ..] = values;
    let distance = f32::from_bits(first);
    let vector = Vector::from_words([first, second, third]);
    Ok(match name {
        "SetConeAngles" => set_source(e, id, apply, |source| {
            (source.inside_cone, source.outside_cone) = (first, second)
        }),
        "SetConeOrientation" => set_source(e, id, apply, |source| source.cone = vector),
        "SetConeOutsideVolume" => set_source(e, id, apply, |source| {
            source.cone_outside_volume = first as i32
        }),
        "SetMaxDistance" => set_source(e, id, apply, |source| source.max_distance = distance),
        "SetMinDistance" => set_source(e, id, apply, |source| source.min_distance = distance),
        "SetMode" => set_source(e, id, apply, |source| source.mode = first),
        "SetPosition" => set_source(e, id, apply, |source| source.position = vector),
        "SetVelocity" => set_source(e, id, apply, |source| source.velocity = vector),
        _ => {
            return Err(CallError::Fail(format!(
                "unimplemented audio method IDirectSound3DBuffer::{name}"
            )));
        }
    })
}
