use super::*;
use adv_device::{midi::MidiEvent, synth::LEAD_US};
use adv_drv::audio::midi;
use std::collections::BTreeMap;

/// How far ahead of their due time a stream's sounding events go to the
/// synthesizer, which renders off the execution thread while a device plays.
const LOOKAHEAD_US: u64 = LEAD_US;

struct Header {
    at: u32,
    data: u32,
    length: u32,
}
/// Where a walk over a stream's headers stands: the header, counted from the
/// oldest queued, and the offset in it; the due time reached, including the
/// next event's delta once `scheduled`; and the tempo.
#[derive(Clone, Copy)]
struct Walk {
    index: usize,
    offset: u32,
    due: u64,
    scheduled: bool,
    tempo: u32,
}
enum Step {
    /// No header left.
    End,
    /// The walk's header ends here, or is not this stream's.
    Finish,
    Event {
        at: u32,
        delta: u32,
        event: u32,
    },
}
impl Walk {
    fn new(due: u64, tempo: u32) -> Self {
        Self {
            index: 0,
            offset: 0,
            due,
            scheduled: false,
            tempo,
        }
    }
    /// The next event, with `due` advanced to it.
    fn peek(
        &mut self,
        env: &mut Env<'_>,
        headers: &VecDeque<Header>,
        id: u32,
        division: u32,
    ) -> Result<Step, String> {
        let Some(header) = headers.get(self.index) else {
            return Ok(Step::End);
        };
        if self.offset + 12 > header.length {
            return Ok(Step::Finish);
        }
        let at = header.data + self.offset;
        if self.offset == 0 {
            let owner = read(env, at + 4)?;
            if owner != 0 && owner != u32::MAX && owner != id {
                return Ok(Step::Finish);
            }
        }
        let delta = read(env, at)?;
        if !self.scheduled {
            self.due += convert_values(self.tempo, division, delta);
            self.scheduled = true;
        }
        Ok(Step::Event {
            at,
            delta,
            event: read(env, at + 8)?,
        })
    }
    /// Move past the event `peek` returned.
    fn advance(&mut self, event: u32) {
        self.offset += 12;
        if event & 0x8000_0000 != 0 {
            self.offset += ((event & 0xffffff) + 3) & !3;
        }
        self.scheduled = false;
        if (event & !0x4000_0000) >> 24 == 1 {
            self.tempo = event & 0xffffff;
        }
    }
    fn position(&self) -> (usize, u32) {
        (self.index, self.offset)
    }
}
struct Stream {
    callback: Callback,
    id: u32,
    division: u32,
    paused: Option<u64>,
    origin: u64,
    pulses: u64,
    position_us: u64,
    headers: VecDeque<Header>,
    /// The guest's walk: its events take effect, as callbacks, position and
    /// completed headers, at their due time. Always at the oldest header.
    guest: Walk,
    /// The walk that hands sounding events to the synthesizer ahead of the
    /// guest's; none when level with it.
    ahead: Option<Walk>,
    /// Due times between the two walks the guest's must reach on time: a
    /// callback event or a header's end.
    visible: VecDeque<u64>,
}
impl Stream {
    /// Take back what went to the synthesizer ahead of the guest at `time`.
    fn retract(&mut self, env: &mut Env<'_>, time: u64) {
        midi::retract_stream(env, self.id, time);
        self.ahead = None;
        self.visible.clear();
    }
}
#[derive(Default)]
pub(super) struct Streams {
    devices: BTreeMap<u32, Stream>,
}

pub(super) fn call(env: &mut Env<'_>, name: &str, a: Vec<u32>) -> Outcome {
    if name == "midiStreamOpen" {
        if a[0] == 0 || a[1] == 0 || a[2] != 1 {
            return Outcome::Return(11);
        }
        let device = match read(env, a[1]) {
            Ok(id) => id,
            Err(e) => return Outcome::Fail(e),
        };
        let open = match imported(env, ORIGINAL, "midiOutOpen") {
            Ok(i) => i,
            Err(e) => return Outcome::Fail(e),
        };
        return check_callback(
            env,
            a[3],
            a[5],
            Box::new(move |env| {
                open.call(env, [a[0], device, 0, 0, 0], move |env, result| {
                    if result.value() != 0 {
                        return Outcome::Return(result.value());
                    }
                    let handle = match read(env, a[0]) {
                        Ok(h) => h,
                        Err(e) => return Outcome::Fail(e),
                    };
                    let callback = Callback {
                        image: image(env),
                        target: a[3],
                        instance: a[4],
                        flags: a[5] & 0x70000,
                        handle,
                    };
                    let now = env.sys.clock.now_us();
                    let id = (1..u32::MAX)
                        .find(|id| {
                            env.ext
                                .get::<Streams>()
                                .devices
                                .values()
                                .all(|s| s.id != *id)
                        })
                        .unwrap();
                    env.ext.get_mut::<Streams>().devices.insert(
                        handle,
                        Stream {
                            callback,
                            id,
                            division: 24,
                            paused: Some(now),
                            origin: now,
                            pulses: 0,
                            position_us: 0,
                            headers: VecDeque::new(),
                            guest: Walk::new(now, 500000),
                            ahead: None,
                            visible: VecDeque::new(),
                        },
                    );
                    start_worker(
                        env,
                        Notice {
                            callback,
                            message: 0x3c7,
                            param: 0,
                        },
                    )
                })
            }),
        );
    }
    if !env.ext.get::<Streams>().devices.contains_key(&a[0]) {
        return Outcome::Return(5);
    }
    match result(env, name, &a) {
        Ok(value) => {
            if name == "midiStreamClose" && value == 0 {
                let stream = env.ext.get_mut::<Streams>().devices.remove(&a[0]).unwrap();
                match imported(env, ORIGINAL, "midiOutClose") {
                    Ok(close) => close.call(env, [a[0]], move |env, result| {
                        deliver(
                            env,
                            Notice {
                                callback: stream.callback,
                                message: 0x3c8,
                                param: 0,
                            },
                            result.value(),
                        )
                    }),
                    Err(e) => Outcome::Fail(e),
                }
            } else {
                Outcome::Return(value)
            }
        }
        Err(e) => Outcome::Fail(e),
    }
}
fn finish(env: &mut Env<'_>, callback: Callback, header: u32) -> Result<(), String> {
    write(env, header + 16, (read(env, header + 16)? | 1) & !4)?;
    env.ext.get_mut::<Stats>().stream_headers += 1;
    notify(
        env,
        Notice {
            callback,
            message: 0x3c9,
            param: header,
        },
    )
}
fn result(env: &mut Env<'_>, name: &str, a: &[u32]) -> Result<u32, String> {
    pump(env)?;
    let time = env.sys.clock.now_us();
    let mut streams = std::mem::take(env.ext.get_mut::<Streams>());
    let s = streams.devices.get_mut(&a[0]).unwrap();
    let value = match name {
        "midiStreamOut" => {
            if a[1] == 0
                || a[2] < 28
                || read(env, a[1])? == 0
                || read(env, a[1] + 4)? < read(env, a[1] + 8)?
                || !read(env, a[1] + 8)?.is_multiple_of(4)
            {
                11
            } else {
                let flags = read(env, a[1] + 16)?;
                if flags & 2 == 0 {
                    64
                } else if flags & 4 != 0 {
                    65
                } else {
                    write(env, a[1] + 16, (flags | 12) & !1)?;
                    write(env, a[1] + 24, 0)?;
                    if let Some(last) = s.headers.back() {
                        write(env, last.at + 24, a[1])?;
                    }
                    s.headers.push_back(Header {
                        at: a[1],
                        data: read(env, a[1])?,
                        length: read(env, a[1] + 8)?,
                    });
                    0
                }
            }
        }
        "midiStreamPause" => {
            s.paused.get_or_insert(time);
            s.retract(env, time);
            0
        }
        "midiStreamRestart" => {
            if let Some(at) = s.paused.take() {
                let delta = time - at;
                s.origin += delta;
                s.guest.due += delta;
            }
            0
        }
        "midiStreamStop" | "midiStreamClose" => {
            s.retract(env, time);
            for header in s.headers.drain(..) {
                finish(env, s.callback, header.at)?;
            }
            midi::native_event(env, time, MidiEvent::Silence)?;
            s.paused = Some(time);
            s.origin = time;
            s.guest = Walk::new(time, s.guest.tempo);
            s.position_us = 0;
            s.pulses = 0;
            0
        }
        "midiStreamProperty" => {
            if a[1] == 0 || read(env, a[1])? != 8 || a[2] & 0xc000_0000 == 0 || a[2] & 3 == 0 {
                11
            } else if a[2] & 0x8000_0000 != 0 {
                let value = read(env, a[1] + 4)?;
                if a[2] & 2 != 0 {
                    s.guest.tempo = value;
                    s.retract(env, time);
                    0
                } else if s.paused.is_some() {
                    s.division = value;
                    0
                } else {
                    11
                }
            } else {
                write(
                    env,
                    a[1] + 4,
                    if a[2] & 2 != 0 {
                        s.guest.tempo
                    } else {
                        s.division
                    },
                )?;
                0
            }
        }
        "midiStreamPosition" => {
            if a[1] == 0 || a[2] != 12 {
                11
            } else {
                let elapsed = s.paused.unwrap_or(time).saturating_sub(s.origin);
                let pulses = s.pulses
                    + if elapsed > s.position_us {
                        if s.division <= 0x8000 {
                            (elapsed - s.position_us) * u64::from(s.division)
                                / u64::from(s.guest.tempo).max(1)
                        } else {
                            (elapsed - s.position_us)
                                * u64::from(s.division & 255)
                                * (-(s.division as u16 as i16 >> 8)) as u64
                                / 1_000_000
                        }
                    } else {
                        0
                    };
                let kind = read(env, a[1])?;
                let mut value = [0; 8];
                match kind {
                    32 => value[..4].copy_from_slice(&(pulses as u32).to_le_bytes()),
                    16 if s.division <= 0x8000 => {
                        let div = u64::from(s.division.max(24));
                        let pos = (pulses + div / 8) / (div / 4);
                        let pos = if pulses != 0 { pos.max(1) } else { 0 };
                        value[..4].copy_from_slice(&(pos as u32).to_le_bytes());
                    }
                    // An SMPTE division reports SMPTE time, as on Windows.
                    8 if s.division > 0x8000 => {
                        let fps = u64::from((-(s.division as u16 as i16 >> 8)) as u8).max(1);
                        let frames = pulses / u64::from(s.division & 255).max(1);
                        let seconds = frames / fps;
                        value[..5].copy_from_slice(&[
                            (seconds / 3600) as u8,
                            (seconds / 60 % 60) as u8,
                            (seconds % 60) as u8,
                            (frames % fps) as u8,
                            fps as u8,
                        ]);
                    }
                    _ => {
                        write(env, a[1], 1)?;
                        value[..4].copy_from_slice(&((elapsed / 1000) as u32).to_le_bytes());
                    }
                }
                let len = if kind == 8 && s.division > 0x8000 {
                    8
                } else {
                    4
                };
                env.cpu
                    .write(a[1] + 4, &value[..len])
                    .map_err(|e| e.to_string())?;
                0
            }
        }
        _ => 8,
    };
    *env.ext.get_mut::<Streams>() = streams;
    Ok(value)
}
/// Run each playing stream's guest walk to the current time, then hand the
/// synthesizer what sounds within the lookahead. The deadline is the next
/// time the guest walk must reach, or the lookahead must extend.
pub(super) fn pump(env: &mut Env<'_>) -> Result<Option<u64>, String> {
    let time = env.sys.clock.now_us();
    let mut streams = std::mem::take(env.ext.get_mut::<Streams>());
    let mut next: Option<u64> = None;
    for stream in streams.devices.values_mut() {
        if stream.paused.is_some() {
            continue;
        }
        let deadline = run(env, stream, time)?;
        next = match (next, deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    *env.ext.get_mut::<Streams>() = streams;
    Ok(next)
}

fn run(env: &mut Env<'_>, stream: &mut Stream, time: u64) -> Result<Option<u64>, String> {
    loop {
        match stream
            .guest
            .peek(env, &stream.headers, stream.id, stream.division)?
        {
            Step::End => break,
            Step::Finish => {
                let header = stream.headers.pop_front().unwrap();
                stream.guest.offset = 0;
                match &mut stream.ahead {
                    Some(ahead) if ahead.index > 0 => ahead.index -= 1,
                    _ => {
                        stream.ahead = None;
                        stream.visible.clear();
                    }
                }
                finish(env, stream.callback, header.at)?;
            }
            Step::Event { at, delta, event } => {
                if stream.guest.due > time {
                    break;
                }
                let queued = stream
                    .ahead
                    .is_some_and(|ahead| ahead.position() > stream.guest.position());
                if !queued {
                    sound(env, stream.id, stream.guest.due, at, event)?;
                }
                env.ext.get_mut::<Stats>().stream_events += 1;
                stream.pulses += u64::from(delta);
                stream.position_us = stream.guest.due.saturating_sub(stream.origin);
                env.ext.get_mut::<Stats>().stream_time_us = stream.position_us;
                if event & 0x4000_0000 != 0 {
                    let header = stream.headers[0].at;
                    write(env, header + 28, stream.guest.offset)?;
                    notify(
                        env,
                        Notice {
                            callback: stream.callback,
                            message: 0x3ca,
                            param: header,
                        },
                    )?;
                }
                stream.guest.advance(event);
                if !queued && stream.ahead.is_some() {
                    // The guest overtook the lookahead, as after a stall.
                    stream.ahead = None;
                    stream.visible.clear();
                }
            }
        }
    }
    while stream.visible.front().is_some_and(|&due| due <= time) {
        stream.visible.pop_front();
    }
    let mut ahead = stream.ahead.unwrap_or(stream.guest);
    let horizon = time + LOOKAHEAD_US;
    let mut refill = None;
    loop {
        match ahead.peek(env, &stream.headers, stream.id, stream.division)? {
            Step::End => break,
            Step::Finish => {
                stream.visible.push_back(ahead.due);
                ahead.index += 1;
                ahead.offset = 0;
            }
            Step::Event { at, event, .. } => {
                if ahead.due > horizon {
                    // Extend in batches of half the lookahead.
                    refill = Some((ahead.due - LOOKAHEAD_US).max(time + LOOKAHEAD_US / 2));
                    break;
                }
                sound(env, stream.id, ahead.due, at, event)?;
                if event & 0x4000_0000 != 0 {
                    stream.visible.push_back(ahead.due);
                }
                ahead.advance(event);
            }
        }
    }
    stream.ahead = Some(ahead);
    Ok(match (stream.visible.front().copied(), refill) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    })
}

/// Hand a sounding event to the synthesizer for its due time.
fn sound(env: &mut Env<'_>, owner: u32, due: u64, at: u32, event: u32) -> Result<(), String> {
    let param = event & 0xffffff;
    match (event & !0x4000_0000) >> 24 {
        0 => midi::stream_event(env, owner, due, MidiEvent::Short(param)),
        0x80 => {
            let mut bytes = vec![0; param as usize];
            env.cpu
                .read(at + 12, &mut bytes)
                .map_err(|e| e.to_string())?;
            match MidiEvent::sysex(&bytes) {
                Some(event) => midi::stream_event(env, owner, due, event),
                None => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

fn convert_values(tempo: u32, division: u32, pulses: u32) -> u64 {
    if division == 0 {
        0
    } else if division > 0x8000 {
        let frames = 256 - ((division >> 8) & 255);
        u64::from(pulses.wrapping_mul(1_000_000) / (frames * (division & 255)))
    } else {
        (f64::from(pulses) * f64::from(tempo) / f64::from(division)) as u32 as u64
    }
}
