//! WinMM output messages over the device synthesizer. The session pumps
//! rendering on host time; Wine retains handle mapping and callback delivery.
use super::*;
use adv_device::clock::Anchor;
use adv_device::midi::MidiEvent;
use adv_device::synth::{self, Core, Engine, Producer};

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
    running: u8,
    /// The device synthesizer, kept across opens.
    core: Option<synth::Shared<Native>>,
    /// Maps a stream's guest due times onto device time.
    anchor: Anchor,
}
impl Default for Midi {
    fn default() -> Self {
        Self {
            open: None,
            volume: u32::MAX,
            running: 0,
            core: None,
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
        let midi = env.ext.get_or_default::<Midi>();
        midi.volume = p1;
        if let Some(core) = &midi.core {
            let mut core = core.lock().unwrap();
            core.engine.volume = p1;
            if midi.open.is_some() {
                core.refresh_gain(stereo_gain(p1), &audio);
            }
        }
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
        let source = source(env);
        let midi = env.ext.get_mut::<Midi>();
        if midi.core.is_none() {
            let engine = Native {
                synth: adv_device::midi::Synth::new()?,
                volume: midi.volume,
            };
            midi.core = Some(Core::new(source, engine));
        }
        {
            let mut core = midi.core.as_ref().unwrap().lock().unwrap();
            core.engine.synth.event(MidiEvent::Reset)?;
            core.engine.volume = midi.volume;
            core.producer = Producer::new(source);
            core.producer.start(now);
        }
        midi.anchor = Anchor::default();
        midi.open = Some(open);
        midi.running = 0;
        audio.warm();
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
    let now = audio.device_time_us();
    match msg {
        4 => {
            let source = source(env);
            let midi = env.ext.get_mut::<Midi>();
            let mut core = midi.core.as_ref().unwrap().lock().unwrap();
            core.producer.clear();
            if !audio.remove_pcm(source) {
                return Err("MIDI audio command limit".into());
            }
            core.detach();
            drop(core);
            midi.open = None;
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
                    queue(env, now, event);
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
            queue(env, now, MidiEvent::Short(packed));
            Ok((0, None))
        }
        9 => {
            queue(env, now, MidiEvent::Silence);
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

const PUMP_INTERVAL_US: u64 = 10_000;

/// The device synthesizer and the volume its stream plays at.
struct Native {
    synth: adv_device::midi::Synth,
    volume: u32,
}
impl Engine for Native {
    fn event(&mut self, _group: u32, event: MidiEvent) -> Result<(), String> {
        self.synth.event(event)
    }
    fn render(&mut self, frames: usize, out: &mut Vec<f32>) {
        self.synth.render_into(frames, out);
    }
    fn gain(&self) -> [f32; 2] {
        stereo_gain(self.volume)
    }
}

/// Queue an event at device time `at` on the open synthesizer.
fn queue(env: &mut Env<'_>, at: u64, event: MidiEvent) {
    core(env).lock().unwrap().producer.event(at, 0, event);
}

fn core(env: &mut Env<'_>) -> synth::Shared<Native> {
    env.ext.get_mut::<Midi>().core.clone().unwrap()
}

/// Whether the execution thread still renders the synthesizer.
fn pump(env: &mut Env<'_>) -> Result<bool, String> {
    let audio = env.ext.get::<AudioControl>().clone();
    audio.sync_clock(env.sys.clock.now_us());
    let now = audio.device_time_us();
    let core = env.ext.get::<Midi>().core.clone().unwrap();
    synth::pump(&core, &audio, now)
}

/// Queue an event for its guest timestamp, mapped to device playback time.
pub fn native_event(env: &mut Env<'_>, at: u64, event: MidiEvent) -> Result<(), String> {
    stream_event(env, 0, at, event)
}

/// Queue stream `owner`'s event for its guest due time, ahead of it; while
/// that is still ahead, `retract_stream` can take it back.
pub fn stream_event(
    env: &mut Env<'_>,
    owner: u32,
    due: u64,
    event: MidiEvent,
) -> Result<(), String> {
    let audio = env.ext.get::<AudioControl>().clone();
    let guest_now = env.sys.clock.now_us();
    audio.sync_clock(guest_now);
    let device_now = audio.device_time_us();
    let midi = env.ext.get_mut::<Midi>();
    let at_device = midi.anchor.device_time(due, guest_now, device_now);
    core(env)
        .lock()
        .unwrap()
        .producer
        .keyed(at_device, 0, owner, due, event);
    Ok(())
}

/// Take back stream `owner`'s queued events due after `after`.
pub fn retract_stream(env: &mut Env<'_>, owner: u32, after: u64) {
    if let Some(core) = &env.ext.get_or_default::<Midi>().core {
        core.lock().unwrap().producer.retract(owner, after);
    }
}

/// Open the native MIDI output as `MODM_OPEN` does; the MMRESULT.
#[cfg(feature = "test-support")]
pub fn open_for_tests(env: &mut Env<'_>, descriptor: u32) -> Result<u32, String> {
    message(env, 0, 3, descriptor, 0).map(|(result, _)| result)
}

/// The session owns this deadline even when all guest contexts are waiting.
pub fn native_pump(env: &mut Env<'_>) -> Result<Option<u64>, String> {
    if env.ext.get_or_default::<Midi>().open.is_none() {
        return Ok(None);
    }
    Ok(pump(env)?.then(|| env.sys.clock.now_us() + PUMP_INTERVAL_US))
}
