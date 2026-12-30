//! Media Foundation session front. Standard source-to-renderer topologies
//! use the native graph clock, streams and EVR. Wine retains its data objects
//! and resolves graphs containing application-provided processors or sinks.
use super::*;
use adv_machine::{Object, Wait};
use vmr::write_word;

mod events;
mod services;
mod topology;

pub const THREAD: &str = "<MediaSessionEvents>";
pub struct Host {
    pub open: fn(&mut Env<'_>, u32, Opened) -> Outcome,
    pub thread: fn(&mut Env<'_>, u32) -> Outcome,
}
const SHUTDOWN: u32 = 0xc00d3e85;
const INVALID: u32 = 0xc00d36b2;
const UNSUPPORTED_TIME_FORMAT: u32 = 0xc00d36c5;
const PAUSE_WHILE_STOPPED: u32 = 0xc00d36fc;
const CLOCK_NO_TIME_SOURCE: u32 = 0xc00d9c41;
const REVERSE_UNSUPPORTED: u32 = 0xc00d36d2;
const SESSION: usize = 0;
const SERVICE: usize = 1;
const CLOCK: usize = 2;
const VOLUME: usize = 3;
const CHANNELS: usize = 4;
const RATE: usize = 5;
const SUPPORT: usize = 6;
const EVENT_GENERATOR: Iid = guid(
    0x2cd0bd52,
    0xbcd5,
    0x4b89,
    [0xb6, 0x2c, 0xea, 0xdc, 0x0c, 0x03, 0x1e, 0x7d],
);
const BASE_CLOCK: Iid = guid(
    0x2eb1e945,
    0x18b8,
    0x4139,
    [0x9b, 0x1a, 0xd5, 0xd5, 0x84, 0x81, 0x85, 0x30],
);
// Interface IID and stdcall word counts in vtable order, including IUnknown.
const INTERFACES: &[(&str, Iid, &[u8])] = &[
    (
        "IMFMediaSession",
        guid(
            0x90377834,
            0x21d0,
            0x4dee,
            [0x82, 0x14, 0xba, 0x2e, 0x3e, 0x6c, 0x11, 0x27],
        ),
        &[3, 1, 1, 3, 3, 3, 5, 3, 1, 3, 1, 1, 1, 1, 2, 2, 5],
    ),
    ("IMFGetService", evr::IID_IMFGETSERVICE, &[3, 1, 1, 4]),
    (
        "IMFPresentationClock",
        guid(
            0x868ce85c,
            0x8ea9,
            0x4f55,
            [0xab, 0x82, 0xb0, 0x09, 0xa9, 0x10, 0xa8, 0x05],
        ),
        &[3, 1, 1, 2, 4, 2, 3, 2, 2, 2, 2, 2, 2, 3, 1, 1],
    ),
    (
        "IMFSimpleAudioVolume",
        guid(
            0x089edf13,
            0xcf71,
            0x4338,
            [0x8d, 0x13, 0x9e, 0x56, 0x9d, 0xbd, 0xc3, 0x19],
        ),
        &[3, 1, 1, 2, 2, 2, 2],
    ),
    (
        "IMFAudioStreamVolume",
        guid(
            0x76b1bbdb,
            0x4ec8,
            0x4f36,
            [0xb1, 0x06, 0x70, 0xa9, 0x31, 0x6d, 0xf5, 0x93],
        ),
        &[3, 1, 1, 2, 3, 3, 3, 3],
    ),
    (
        "IMFRateControl",
        guid(
            0x88ddcd21,
            0x03c3,
            0x4275,
            [0x91, 0xed, 0x55, 0xee, 0x39, 0x29, 0x32, 0x8f],
        ),
        &[3, 1, 1, 3, 3],
    ),
    (
        "IMFRateSupport",
        guid(
            0x0a9ccdbc,
            0xd797,
            0x4563,
            [0x96, 0x67, 0x94, 0xec, 0x5d, 0x79, 0x29, 0x2d],
        ),
        &[3, 1, 1, 4, 4, 4],
    ),
];

pub fn register(registry: &mut Registry) {
    registry.add(
        "quartz.dll",
        THREAD,
        Conv::Stdcall { argc: 1 },
        events::thread,
    );
    for (index, (name, _, args)) in INTERFACES.iter().enumerate() {
        for (slot, &argc) in args.iter().enumerate() {
            registry.add_with_data(
                "mf.dll",
                &format!("{name}::{slot}"),
                Conv::Stdcall { argc },
                dispatch,
                ((index << 8) | slot) as u64,
            );
        }
    }
}

#[derive(Default)]
struct Media {
    sessions: BTreeMap<u32, Session>,
    sources: BTreeMap<u32, u32>,
    renderers: BTreeMap<u32, Option<u32>>,
}
pub fn renderer(env: &mut Env<'_>, object: u32, hwnd: Option<u32>) {
    media(env).renderers.insert(object, hwnd);
}
pub fn resolved(env: &mut Env<'_>, object: u32, stream: u32) {
    media(env).sources.insert(object, stream);
}
pub fn released(env: &mut Env<'_>, object: u32) {
    let m = media(env);
    m.sources.remove(&object);
    m.renderers.remove(&object);
}
fn media<'a>(env: &'a mut Env<'_>) -> &'a mut Media {
    env.ext.get_or_default::<Media>()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Empty,
    Ready,
    Running,
    Paused,
    Stopped,
    Ended,
    Closed,
    Shutdown,
}

struct Session {
    refs: u32,
    phase: Phase,
    graph: u32,
    topology: u32,
    topology_id: u64,
    delegate: u32,
    queue: u32,
    wake: u32,
    events: VecDeque<events::Event>,
    commands: VecDeque<Command>,
    idle: u32,
    shutting_down: bool,
    volume: services::Volume,
    continuity: u32,
}

impl Session {
    fn closed_for_calls(&self) -> bool {
        self.shutting_down || self.phase == Phase::Shutdown
    }
}

fn session<'a>(env: &'a mut Env<'_>, id: u32) -> &'a mut Session {
    media(env).sessions.get_mut(&id).unwrap()
}
fn export(env: &Env<'_>, module: &str, name: &str) -> Option<u32> {
    (env.ext.get::<super::Host>().export)(env, module, name)
}
fn create_faces(env: &mut Env<'_>) -> Result<u32, u32> {
    let words = INTERFACES
        .iter()
        .map(|(_, _, args)| 1 + args.len())
        .sum::<usize>();
    let id = alloc(env, 4 * words as u32).ok_or(E_OUTOFMEMORY)?;
    let mut table = id + 4 * INTERFACES.len() as u32;
    for (index, (name, _, args)) in INTERFACES.iter().enumerate() {
        env.cpu
            .write_u32(id + 4 * index as u32, table)
            .map_err(|_| E_POINTER)?;
        for slot in 0..args.len() {
            let entry = env
                .sys
                .thunks
                .publish(env.cpu, "mf.dll", &format!("{name}::{slot}"))
                .map_err(|_| E_OUTOFMEMORY)?;
            env.cpu.write_u32(table, entry).map_err(|_| E_POINTER)?;
            table += 4;
        }
    }
    Ok(id)
}

pub fn create(env: &mut Env<'_>, configuration: u32, out: u32) -> Outcome {
    if configuration == 0 {
        return create_native(env, out);
    }
    let Some(buffer) = alloc(env, 52) else {
        return Outcome::Return(E_OUTOFMEMORY);
    };
    // MF_SESSION_TOPOLOADER, QUALITY_MANAGER and CONTENT_PROTECTION_MANAGER.
    let mut checks = VecDeque::new();
    for i in 0..3 {
        let key = guid(
            0x1e83d482,
            0x1f1c,
            0x4571,
            [0x84, 5, 0x8f, 0x4a, 0xb2, 0x18, 0x1f, 0x71 + i],
        );
        let at = buffer + u32::from(i) * 16;
        let _ = write_guid(env, at, &key);
        checks.push_back(Call(configuration, 4, vec![at, buffer + 48]));
    }
    chain(
        env,
        checks,
        vec![],
        Box::new(move |env, results| {
            free(env, buffer);
            if results.contains(&0) {
                let Some(create) = export(env, "winemf.dll", "MFCreateMediaSession") else {
                    return Outcome::Return(E_NOTIMPL);
                };
                return Outcome::call(create, [configuration, out], |_, r| {
                    Outcome::Return(r.value())
                });
            }
            create_native(env, out)
        }),
    )
}

fn install(env: &mut Env<'_>, id: u32, queue: u32) {
    let wake = env.sys.objects.insert(Object::Event {
        manual_reset: false,
        signaled: false,
    });
    let idle = env.sys.objects.insert(Object::Event {
        manual_reset: true,
        signaled: true,
    });
    media(env).sessions.insert(
        id,
        Session {
            refs: 1,
            phase: Phase::Empty,
            graph: 0,
            topology: 0,
            topology_id: 0,
            delegate: 0,
            queue,
            wake,
            events: VecDeque::new(),
            idle,
            shutting_down: false,
            commands: VecDeque::new(),
            volume: Default::default(),
            continuity: 0,
        },
    );
}

fn create_native(env: &mut Env<'_>, out: u32) -> Outcome {
    if write_word(env, out, 0) != S_OK {
        return Outcome::Return(E_POINTER);
    }
    let Some(target) = export(env, "mfplat.dll", "MFCreateEventQueue") else {
        return Outcome::Return(E_NOTIMPL);
    };
    let id = match create_faces(env) {
        Ok(id) => id,
        Err(hr) => return Outcome::Return(hr),
    };
    Outcome::call(target, [out], move |env, result| {
        let hr = result.value();
        if hr != 0 {
            free(env, id);
            return Outcome::Return(hr);
        }
        let queue = env.cpu.read_u32(out).unwrap_or(0);
        install(env, id, queue);
        let _ = write_word(env, out, id);
        let thread = (env.ext.get::<Host>().thread)(env, id);
        after(
            env,
            thread,
            Box::new(move |env, result| {
                if result[0] != 0 {
                    let _ = write_word(env, out, 0);
                    return destroy(env, id, result[0]);
                }
                Outcome::Return(S_OK)
            }),
        )
    })
}

fn give(env: &mut Env<'_>, id: u32, face: usize, out: u32) -> u32 {
    let hr = write_word(env, out, id + face as u32 * 4);
    if hr == 0 {
        session(env, id).refs += 1;
    }
    hr
}
fn query(env: &mut Env<'_>, id: u32, face: usize) -> u32 {
    let out = env.arg(2);
    if write_word(env, out, 0) != S_OK {
        return E_POINTER;
    }
    let Ok(iid) = read_guid(env, env.arg(1)) else {
        return E_POINTER;
    };
    let target = match (face, iid) {
        (_, iid) if iid == INTERFACES[face].1 => face,
        (SESSION | SERVICE | RATE | SUPPORT, adv_os::com::IUNKNOWN | EVENT_GENERATOR) => SESSION,
        (SESSION | SERVICE | RATE | SUPPORT, evr::IID_IMFGETSERVICE) => SERVICE,
        (SESSION | SERVICE | RATE | SUPPORT, iid) if iid == INTERFACES[SESSION].1 => SESSION,
        (SESSION | SERVICE | RATE | SUPPORT, iid) if iid == INTERFACES[RATE].1 => RATE,
        (SESSION | SERVICE | RATE | SUPPORT, iid) if iid == INTERFACES[SUPPORT].1 => SUPPORT,
        (CLOCK, BASE_CLOCK) => CLOCK,
        (_, adv_os::com::IUNKNOWN) => face,
        _ => return E_NOINTERFACE,
    };
    give(env, id, target, out)
}

fn dispatch(env: &mut Env<'_>) -> Outcome {
    let data = env.sys.thunks.get(env.thunk).f.data as usize;
    let (face, slot) = (data >> 8, data & 255);
    let id = env.arg(0).wrapping_sub(face as u32 * 4);
    let Some(s) = media(env).sessions.get_mut(&id) else {
        return Outcome::Return(SHUTDOWN);
    };
    match slot {
        0 => return Outcome::Return(query(env, id, face)),
        1 => {
            s.refs += 1;
            return Outcome::Return(s.refs);
        }
        2 => {
            s.refs -= 1;
            return if s.refs == 0 {
                destroy(env, id, 0)
            } else {
                Outcome::Return(s.refs)
            };
        }
        _ if s.closed_for_calls() => return Outcome::Return(SHUTDOWN),
        _ => {}
    }
    let (delegate, queue) = (s.delegate, s.queue);
    let graph = s.graph;
    let args: Vec<_> = (1..u32::from(INTERFACES[face].2[slot]))
        .map(|i| env.arg(i))
        .collect();
    if face == SESSION && (3..=6).contains(&slot) {
        return guest_call(
            env,
            queue,
            if slot == 6 { 7 } else { slot as u32 },
            args,
            |_, hr| Outcome::Return(hr),
        );
    }
    if face == SESSION && slot == 13 {
        // Keep the session alive while waiting for a command or event delivery.
        session(env, id).refs += 1;
        let result = shutdown(env, id);
        return after(
            env,
            result,
            Box::new(move |env, results| {
                let s = session(env, id);
                s.refs -= 1;
                if s.refs == 0 {
                    destroy(env, id, results[0])
                } else {
                    Outcome::Return(results[0])
                }
            }),
        );
    }
    if delegate != 0 {
        if face == SESSION {
            return guest_call(env, delegate, slot as u32, args, |_, hr| {
                Outcome::Return(hr)
            });
        }
        return services::forward(env, delegate, face, slot as u32, args);
    }
    if face != SESSION {
        return services::call(env, id, face, slot);
    }
    match slot {
        7 => {
            let (flags, topology) = (args[0], args[1]);
            if topology == 0 {
                return Outcome::Return(E_POINTER);
            }
            guest_call(env, topology, 1, vec![], move |env, _| {
                if session(env, id).closed_for_calls() {
                    return guest_call(env, topology, 2, vec![], |_, _| Outcome::Return(SHUTDOWN));
                }
                enqueue(env, id, Command::Set(flags, topology))
            })
        }
        8 => enqueue(env, id, Command::Clear),
        9 => {
            if args[1] == 0 {
                return Outcome::Return(E_POINTER);
            }
            let bad_format = args[0] != 0 && read_guid(env, args[0]) != Ok(GUID_NULL);
            let start = if bad_format {
                Err(UNSUPPORTED_TIME_FORMAT)
            } else {
                match env.cpu.read_u16(args[1]) {
                    Ok(0) => Ok(None),
                    Ok(20) => match read_i64(env, args[1] + 8) {
                        Some(t) if t >= 0 => Ok(Some(t)),
                        _ => Err(E_INVALIDARG),
                    },
                    _ => Err(E_INVALIDARG),
                }
            };
            match start {
                Ok(pos) => enqueue(env, id, Command::Change(Phase::Running, pos)),
                Err(hr) => enqueue(env, id, Command::StartError(hr)),
            }
        }
        10 => enqueue(env, id, Command::Change(Phase::Paused, None)),
        11 => enqueue(env, id, Command::Change(Phase::Stopped, None)),
        12 => enqueue(env, id, Command::Change(Phase::Closed, None)),
        14 => Outcome::Return(give(env, id, CLOCK, args[0])),
        15 => {
            let caps = if graph == 0 {
                0
            } else if session(env, id).phase == Phase::Running {
                0x47
            } else {
                0x43
            };
            Outcome::Return(write_word(env, args[0], caps))
        }
        16 => {
            let s = session(env, id);
            let topology = s.topology;
            let requested = u64::from(args[1]) | (u64::from(args[2]) << 32);
            if topology == 0 || (args[0] & 1 == 0 && requested != s.topology_id) {
                return Outcome::Return(INVALID);
            }
            let output = args[3];
            guest_call(env, topology, 1, vec![], move |env, _| {
                Outcome::Return(write_word(env, output, topology))
            })
        }
        _ => Outcome::Return(E_NOTIMPL),
    }
}

enum Command {
    Set(u32, u32),
    Clear,
    Change(Phase, Option<i64>),
    StartError(u32),
}
fn enqueue(env: &mut Env<'_>, id: u32, command: Command) -> Outcome {
    let s = session(env, id);
    s.commands.push_back(command);
    let wake = s.wake;
    env.sys.set_event(wake);
    Outcome::Return(S_OK)
}

impl Command {
    fn execute(self, env: &mut Env<'_>, id: u32, buffer: u32) -> Outcome {
        let delegate = session(env, id).delegate;
        match self {
            Self::Set(flags, topology) => {
                let result = if delegate == 0 {
                    topology::set(env, id, flags, topology)
                } else {
                    guest_call(env, delegate, 7, vec![flags, topology], |_, hr| {
                        Outcome::Return(hr)
                    })
                };
                after(
                    env,
                    result,
                    Box::new(move |env, results| {
                        guest_call(env, topology, 2, vec![], move |_, _| {
                            Outcome::Return(results[0])
                        })
                    }),
                )
            }
            Self::Clear if delegate != 0 => {
                guest_call(env, delegate, 8, vec![], |_, hr| Outcome::Return(hr))
            }
            Self::Clear => {
                events::post(env, id, events::Event::Simple(102));
                Outcome::Return(S_OK)
            }
            Self::Change(phase, start) if delegate != 0 => {
                let (slot, args) = match phase {
                    Phase::Running => {
                        let _ = env.cpu.write(buffer, &[0; 16]);
                        if let Some(t) = start {
                            let _ = env.cpu.write_u32(buffer, 20);
                            write_i64(env, buffer + 8, t);
                        }
                        (9, vec![0, buffer])
                    }
                    Phase::Paused => (10, vec![]),
                    Phase::Stopped => (11, vec![]),
                    Phase::Closed => (12, vec![]),
                    _ => unreachable!(),
                };
                guest_call(env, delegate, slot, args, |_, hr| Outcome::Return(hr))
            }
            Self::Change(phase, start) => transition(env, id, phase, start),
            Self::StartError(hr) => {
                let status = if session(env, id).graph == 0 {
                    INVALID
                } else {
                    hr
                };
                events::post(env, id, events::Event::Status(103, status));
                Outcome::Return(S_OK)
            }
        }
    }
}

fn phase_event(next: Phase) -> u32 {
    match next {
        Phase::Running => 103,
        Phase::Paused => 104,
        Phase::Stopped => 105,
        Phase::Closed => 106,
        _ => unreachable!(),
    }
}

fn transition(env: &mut Env<'_>, id: u32, next: Phase, start: Option<i64>) -> Outcome {
    let s = session(env, id);
    let graph = s.graph;
    if graph == 0 && next == Phase::Closed {
        s.phase = next;
        events::post(env, id, events::Event::Simple(106));
        return Outcome::Return(S_OK);
    }
    if graph == 0 || s.phase == Phase::Closed {
        events::post(env, id, events::Event::Status(phase_event(next), INVALID));
        return Outcome::Return(S_OK);
    }
    if next == Phase::Paused && s.phase != Phase::Running {
        events::post(env, id, events::Event::Status(104, PAUSE_WHILE_STOPPED));
        return Outcome::Return(S_OK);
    }
    if let Some(t) = start.or_else(|| {
        (next == Phase::Running && matches!(s.phase, Phase::Stopped | Phase::Ended)).then_some(0)
    }) {
        s.continuity += 1;
        graph::seek(env, graph, Some(t), None);
    }
    let then: Then = Box::new(move |env, results| {
        if let Some(&hr) = results.iter().find(|&&hr| (hr as i32) < 0) {
            events::post(env, id, events::Event::Status(phase_event(next), hr));
            return Outcome::Return(S_OK);
        }
        let s = session(env, id);
        let starting = matches!(s.phase, Phase::Ready | Phase::Stopped | Phase::Ended);
        s.phase = next;
        let gain = s.volume.gain();
        let event = match next {
            Phase::Running => {
                stream::apply_gain(env, graph, gain);
                if starting {
                    events::post(env, id, events::Event::Topology(200));
                }
                103
            }
            Phase::Paused => 104,
            Phase::Stopped => 105,
            Phase::Closed => {
                video::detach(env, graph);
                106
            }
            _ => unreachable!(),
        };
        events::post(env, id, events::Event::Simple(event));
        Outcome::Return(S_OK)
    });
    match next {
        Phase::Running => graph::run(env, graph, then),
        Phase::Paused => graph::pause(env, graph, then),
        _ => graph::stop(env, graph, then),
    }
}

fn shutdown(env: &mut Env<'_>, id: u32) -> Outcome {
    let s = session(env, id);
    s.shutting_down = true;
    let idle = s.idle;
    Outcome::block(
        Wait::Object {
            handle: idle,
            deadline: None,
        },
        move |env, _| shutdown_idle(env, id),
    )
}

fn shutdown_idle(env: &mut Env<'_>, id: u32) -> Outcome {
    let s = session(env, id);
    s.phase = Phase::Shutdown;
    let (wake, queue, delegate) = (s.wake, s.queue, s.delegate);
    let graph = std::mem::take(&mut s.graph);
    let topology = std::mem::take(&mut s.topology);
    s.topology_id = 0;
    let pending = std::mem::take(&mut s.commands);
    env.sys.set_event(wake);
    let mut calls = VecDeque::from([Call(queue, 9, vec![])]);
    for command in pending {
        if let Command::Set(_, topology) = command {
            calls.push_back(Call(topology, 2, vec![]));
        }
    }
    if delegate != 0 {
        calls.push_back(Call(delegate, 13, vec![]));
    }
    if topology != 0 {
        calls.push_back(Call(topology, 2, vec![]));
    }
    let result = if graph != 0 {
        graph::release_method(env, graph)
    } else {
        Outcome::Return(0)
    };
    after(
        env,
        result,
        Box::new(move |env, _| chain(env, calls, vec![], Box::new(|_, _| Outcome::Return(S_OK)))),
    )
}

fn destroy(env: &mut Env<'_>, id: u32, status: u32) -> Outcome {
    let result = if session(env, id).phase != Phase::Shutdown {
        shutdown(env, id)
    } else {
        Outcome::Return(0)
    };
    after(
        env,
        result,
        Box::new(move |env, _| {
            let s = media(env).sessions.remove(&id).unwrap();
            env.sys.objects.close(s.wake);
            env.sys.objects.close(s.idle);
            free(env, id);
            let calls = [s.delegate, s.queue]
                .into_iter()
                .filter(|&p| p != 0)
                .map(|p| Call(p, 2, vec![]))
                .collect();
            chain(
                env,
                calls,
                vec![],
                Box::new(move |_, _| Outcome::Return(status)),
            )
        }),
    )
}

pub(super) fn graph_event(env: &mut Env<'_>, id: u32, code: u32, hr: u32) {
    let s = session(env, id);
    if s.phase != Phase::Running {
        return;
    }
    match code {
        1 => {
            s.phase = Phase::Ended;
            events::post(env, id, events::Event::Simple(211));
            events::post(env, id, events::Event::Topology(400));
            events::post(env, id, events::Event::Simple(107));
        }
        3 => {
            s.phase = Phase::Stopped;
            events::post(env, id, events::Event::Error(hr));
        }
        _ => {}
    }
}

#[cfg(test)]
pub(super) mod tests;
