//! WinMM output messages over the device synthesizer. The session pumps
//! rendering on host time; Wine retains handle mapping and callback delivery.
use super::*;
use adv_device::clock::Anchor;
use adv_device::midi::{MidiEvent, SAMPLE_RATE};

const SOURCE: u32 = 0x4000_0000;
const PREPARED: u32 = 2;
const INQUEUE: u32 = 4;

#[derive(Clone, Copy)]
struct Open {
    device: u32,
    callback: u32,
    instance: u32,
    flags: u32,
}
struct Midi {
    open: Option<Open>,
    volume: u32,
    pushed_volume: Option<u32>,
    running: u8,
    synth: Option<adv_device::midi::Synth>,
    origin: u64,
    frames: u64,
    staged: Vec<f32>,
    staged_first_frame: u64,
    pending: Option<adv_device::mixer::PcmBlock>,
    /// Maps a stream's guest due times onto device time.
    anchor: Anchor,
}
impl Default for Midi {
    fn default() -> Self {
        Self {
            open: None,
            volume: u32::MAX,
            pushed_volume: None,
            running: 0,
            synth: None,
            origin: 0,
            frames: 0,
            staged: Vec::new(),
            staged_first_frame: 0,
            pending: None,
            anchor: Anchor::default(),
        }
    }
}

fn stereo_gain(volume: u32) -> [f32; 2] {
    [
        (volume & 0xffff) as f32 / 65535.0,
        (volume >> 16) as f32 / 65535.0,
    ]
}

struct Notify {
    open: Open,
    message: u32,
    param: u32,
}

fn source(env: &Env<'_>) -> u64 {
    source_id(env.sys.pid, SOURCE)
}

fn message(
    env: &mut Env<'_>,
    id: u32,
    msg: u32,
    p1: u32,
    p2: u32,
) -> Result<(u32, Option<Notify>), String> {
    if (100..=103).contains(&msg) {
        return Ok((0, None));
    }
    if msg == 1 {
        return Ok((1, None));
    }
    if id != 0 {
        return Ok((2, None));
    }
    let audio = env.ext.get::<AudioControl>().clone();
    audio.sync_clock(env.sys.clock.now_us());
    if msg == 2 {
        if p1 == 0 {
            return Ok((11, None));
        }
        let mut caps = [0u8; 84];
        caps[0..2].copy_from_slice(&0xffu16.to_le_bytes());
        caps[2..4].copy_from_slice(&1u16.to_le_bytes());
        caps[4..8].copy_from_slice(&0x100u32.to_le_bytes());
        for (index, unit) in "Hitode MIDI Synth".encode_utf16().enumerate() {
            caps[8 + index * 2..10 + index * 2].copy_from_slice(&unit.to_le_bytes());
        }
        for (at, value) in [(72, 7u16), (74, 256), (76, 256), (78, 0xffff)] {
            caps[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        caps[80..84].copy_from_slice(&3u32.to_le_bytes()); // VOLUME | LRVOLUME
        env.cpu
            .write(p1, &caps[..(p2 as usize).min(caps.len())])
            .map_err(|e| e.to_string())?;
        return Ok((0, None));
    }
    if msg == 10 {
        if p1 == 0 {
            return Ok((11, None));
        }
        let volume = env.ext.get_or_default::<Midi>().volume;
        write(env, p1, volume)?;
        return Ok((0, None));
    }
    if msg == 11 {
        let should_push = {
            let midi = env.ext.get_or_default::<Midi>();
            midi.open.is_some() && midi.pushed_volume.is_some()
        };
        if should_push {
            audio.set_stereo_gain(source(env), stereo_gain(p1));
            env.ext.get_mut::<Midi>().pushed_volume = Some(p1);
        }
        env.ext.get_mut::<Midi>().volume = p1;
        return Ok((0, None));
    }
    if msg == 3 {
        if p1 == 0 {
            return Ok((11, None));
        }
        if p2 & !0x7_0000 != 0 {
            return Ok((10, None));
        }
        if env.ext.get_or_default::<Midi>().open.is_some() {
            return Ok((4, None));
        }
        let open = Open {
            device: read(env, p1)?,
            callback: read(env, p1 + 4)?,
            instance: read(env, p1 + 8)?,
            flags: p2 >> 16,
        };
        let now = audio.device_time_us();
        let midi = env.ext.get_mut::<Midi>();
        if midi.synth.is_none() {
            midi.synth = Some(adv_device::midi::Synth::new()?);
        }
        midi.synth.as_mut().unwrap().event(MidiEvent::Reset)?;
        midi.origin = now + LEAD_US;
        midi.frames = 0;
        midi.staged.clear();
        midi.staged_first_frame = 0;
        midi.pending = None;
        midi.pushed_volume = None;
        midi.anchor = Anchor::default();
        midi.open = Some(open);
        midi.running = 0;
        return Ok((
            0,
            Some(Notify {
                open,
                message: 0x3c7,
                param: 0,
            }),
        ));
    }
    let Some(open) = env.ext.get_or_default::<Midi>().open else {
        return Ok((5, None));
    };
    if msg != 4 {
        render_until(env, audio.device_time_us() + LEAD_US, false)?;
    }
    match msg {
        4 => {
            if !audio.remove_pcm(source(env)) {
                return Err("MIDI audio command limit".into());
            }
            let midi = env.ext.get_mut::<Midi>();
            midi.open = None;
            midi.staged.clear();
            midi.staged_first_frame = 0;
            midi.pending = None;
            midi.pushed_volume = None;
            Ok((
                0,
                Some(Notify {
                    open,
                    message: 0x3c8,
                    param: 0,
                }),
            ))
        }
        5 | 6 | 8 => {
            if p1 == 0 || p2 < 28 {
                return Ok((11, None));
            }
            let data = read(env, p1)?;
            let flags = read(env, p1 + 16)?;
            if msg == 5 {
                if data == 0 {
                    return Ok((11, None));
                }
                if flags & PREPARED == 0 {
                    write(env, p1 + 20, 0)?;
                    write(env, p1 + 16, (flags | PREPARED) & !5)?;
                }
            } else if msg == 6 {
                if data == 0 {
                    return Ok((11, None));
                }
                // Like Windows, an unprepared header is done whatever its flags.
                if flags & PREPARED == 0 {
                    return Ok((0, None));
                }
                if flags & INQUEUE != 0 {
                    return Ok((65, None));
                }
                write(env, p1 + 16, flags & !PREPARED)?;
            } else {
                if data == 0 || flags & PREPARED == 0 {
                    return Ok((64, None));
                }
                if flags & INQUEUE != 0 {
                    return Ok((65, None));
                }
                let mut bytes = vec![0; read(env, p1 + 4)? as usize];
                env.cpu.read(data, &mut bytes).map_err(|e| e.to_string())?;
                if let Some(event) = MidiEvent::sysex(&bytes) {
                    env.ext
                        .get_mut::<Midi>()
                        .synth
                        .as_mut()
                        .unwrap()
                        .event(event)?;
                }
                env.ext.get_mut::<Midi>().running = 0;
                write(env, p1 + 16, (flags | 1) & !INQUEUE)?;
                return Ok((
                    0,
                    Some(Notify {
                        open,
                        message: 0x3c9,
                        param: p1,
                    }),
                ));
            }
            Ok((0, None))
        }
        7 => {
            let midi = env.ext.get_mut::<Midi>();
            let first = p1 as u8;
            let packed = if first & 0x80 != 0 {
                if first < 0xf0 {
                    midi.running = first;
                } else if first <= 0xf7 {
                    midi.running = 0;
                }
                p1
            } else if midi.running != 0 {
                (p1 << 8) | u32::from(midi.running)
            } else {
                return Ok((0, None));
            };
            env.ext
                .get_mut::<Midi>()
                .synth
                .as_mut()
                .unwrap()
                .event(MidiEvent::Short(packed))?;
            Ok((0, None))
        }
        9 => {
            env.ext
                .get_mut::<Midi>()
                .synth
                .as_mut()
                .unwrap()
                .event(MidiEvent::Silence)?;
            env.ext.get_mut::<Midi>().running = 0;
            Ok((0, None))
        }
        _ => Ok((8, None)),
    }
}

/// Direct driver exports, used when WinMM loads wineadvaudio.drv itself.
pub(super) fn output(env: &mut Env<'_>) -> Outcome {
    let args = [env.arg(0), env.arg(1), env.arg(3), env.arg(4)];
    match message(env, args[0], args[1], args[2], args[3]) {
        Ok((result, Some(notify))) => {
            let callback = adv_nt::process::module_base(env.cpu, env.sys.peb, "winmm.dll")
                .and_then(|base| adv_nt::process::module_export(env.cpu, base, "DriverCallback"));
            match callback {
                Some(callback) => Outcome::call(
                    callback,
                    [
                        notify.open.callback,
                        notify.open.flags,
                        notify.open.device,
                        notify.message,
                        notify.open.instance,
                        notify.param,
                        0,
                    ],
                    move |_, _| Outcome::Return(result),
                ),
                None => Outcome::Fail("WinMM DriverCallback export missing".into()),
            }
        }
        Ok((result, None)) => Outcome::Return(result),
        Err(error) => Outcome::Fail(error),
    }
}

/// mmdevapi's Unix table uses the same implementation and lets its PE side
/// invoke DriverCallback after the Unix call returns.
pub(super) fn unix_output(env: &mut Env<'_>, args: u32) -> Result<(), String> {
    let (result, notify) = message(
        env,
        read(env, args)?,
        read(env, args + 4)?,
        read(env, args + 12)?,
        read(env, args + 16)?,
    )?;
    write(env, read(env, args + 20)?, result)?;
    let out = read(env, args + 24)?;
    let words = notify.map_or([0; 8], |n| {
        [
            1,
            n.message << 16,
            n.param,
            0,
            n.open.callback,
            n.open.flags,
            n.open.device,
            n.open.instance,
        ]
    });
    crate::write_words(env, out, &words)
}

// Fixed output lead on device playback time covers host callback delay, one
// callback burst, 44.1 -> 48 kHz sinc resampler lookahead, and 10 ms pump /
// execution-slice jitter without starving the mixer.
const LEAD_US: u64 = 80_000;
const PUMP_INTERVAL_US: u64 = 10_000;
const BLOCK_FRAMES: usize = 441;
const MAX_CATCHUP_US: u64 = 200_000;

fn flush_pending(midi: &mut Midi, audio: &AudioControl) -> bool {
    if let Some(block) = midi.pending.take()
        && let Err(block) = audio.push_device_pcm(block)
    {
        midi.pending = Some(block);
        return false;
    }
    true
}

fn flush_staged(midi: &mut Midi, audio: &AudioControl, source: u64, flush_partial: bool) {
    if !flush_pending(midi, audio) {
        return;
    }
    while midi.staged.len() >= BLOCK_FRAMES * 2 || (flush_partial && !midi.staged.is_empty()) {
        let take_frames = (midi.staged.len() / 2).min(BLOCK_FRAMES);
        let samples = if take_frames * 2 == midi.staged.len() {
            std::mem::take(&mut midi.staged)
        } else {
            midi.staged.drain(..take_frames * 2).collect()
        };
        let pts = midi.origin + midi.staged_first_frame * 1_000_000 / u64::from(SAMPLE_RATE);
        midi.staged_first_frame += take_frames as u64;
        if let Err(block) = audio.push_device_pcm(adv_device::mixer::PcmBlock {
            stream_id: source,
            guest_pts_us: pts,
            sample_rate: SAMPLE_RATE,
            channels: 2,
            samples,
        }) {
            midi.pending = Some(block);
            return;
        }
        if midi.pushed_volume != Some(midi.volume) {
            audio.set_stereo_gain(source, stereo_gain(midi.volume));
            midi.pushed_volume = Some(midi.volume);
        }
    }
}

fn render_until(
    env: &mut Env<'_>,
    until_device_us: u64,
    flush_partial: bool,
) -> Result<(), String> {
    let audio = env.ext.get::<AudioControl>().clone();
    let guest_now = env.sys.clock.now_us();
    audio.sync_clock(guest_now);
    let now = audio.device_time_us();
    let source = source(env);
    let midi = env.ext.get_mut::<Midi>();
    if !flush_pending(midi, &audio) {
        return Ok(());
    }
    let frontier = midi.origin + midi.frames * 1_000_000 / u64::from(SAMPLE_RATE);
    if frontier + MAX_CATCHUP_US < now {
        midi.origin = now + LEAD_US;
        midi.frames = 0;
        midi.staged.clear();
        midi.staged_first_frame = 0;
    }
    let end = until_device_us.saturating_sub(midi.origin) * u64::from(SAMPLE_RATE) / 1_000_000;
    while midi.frames < end {
        if midi.pending.is_some() {
            break;
        }
        let frames = (end - midi.frames).min(BLOCK_FRAMES as u64) as usize;
        midi.synth
            .as_mut()
            .unwrap()
            .render_append(frames, &mut midi.staged);
        midi.frames += frames as u64;
        flush_staged(midi, &audio, source, false);
    }
    if flush_partial {
        flush_staged(midi, &audio, source, true);
    }
    Ok(())
}

fn pump(env: &mut Env<'_>) -> Result<(), String> {
    let audio = env.ext.get::<AudioControl>().clone();
    audio.sync_clock(env.sys.clock.now_us());
    render_until(env, audio.device_time_us() + LEAD_US, true)
}

/// Render up to an event's guest timestamp (mapped to device playback time)
/// before changing synthesis state.
pub fn native_event(env: &mut Env<'_>, at: u64, event: MidiEvent) -> Result<(), String> {
    let audio = env.ext.get::<AudioControl>().clone();
    let guest_now = env.sys.clock.now_us();
    audio.sync_clock(guest_now);
    let device_now = audio.device_time_us();
    let at_device = env
        .ext
        .get_mut::<Midi>()
        .anchor
        .device_time(at, guest_now, device_now);
    render_until(env, at_device + LEAD_US, false)?;
    env.ext
        .get_mut::<Midi>()
        .synth
        .as_mut()
        .unwrap()
        .event(event)
}

/// The session owns this deadline even when all guest contexts are waiting.
pub fn native_pump(env: &mut Env<'_>) -> Result<Option<u64>, String> {
    if env.ext.get_or_default::<Midi>().open.is_none() {
        return Ok(None);
    }
    pump(env)?;
    Ok(Some(env.sys.clock.now_us() + PUMP_INTERVAL_US))
}
