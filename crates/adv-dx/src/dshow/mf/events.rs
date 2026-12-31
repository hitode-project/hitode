//! The graph posts completion from the device pump. A guest thread turns
//! ordered notifications into IMFMediaEvents. MFPlat's public event queue
//! owns the single asynchronous subscription and dispatches its callbacks.
use super::*;

const STATUS: Iid = guid(
    0x30c5018d,
    0x9a53,
    0x454b,
    [0xad, 0x9e, 0x6d, 0x5f, 0x8f, 0xa7, 0xc4, 0x3b],
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Event {
    Simple(u32),
    Status(u32, u32),
    Rate(u32),
    Topology(u32),
    Error(u32),
}

pub(super) fn post(env: &mut Env<'_>, id: u32, event: Event) {
    let s = session(env, id);
    s.events.push_back(event);
    let wake = s.wake;
    env.sys.set_event(wake);
}

pub(super) fn thread(env: &mut Env<'_>) -> Outcome {
    let id = env.arg(0);
    let Some(buffer) = alloc(env, 52) else {
        return Outcome::Return(E_OUTOFMEMORY);
    };
    let _ = write_guid(env, buffer, &GUID_NULL);
    let _ = write_guid(env, buffer + 16, &STATUS);
    next(env, id, buffer)
}

fn next(env: &mut Env<'_>, id: u32, buffer: u32) -> Outcome {
    let Some(s) = media(env)
        .sessions
        .get_mut(&id)
        .filter(|s| !s.closed_for_calls())
    else {
        free(env, buffer);
        return Outcome::Return(0);
    };
    let queue = s.queue;
    let topology = s.topology;
    let delegate = s.delegate;
    let out = buffer + 32;
    let idle = s.idle;
    if s.events.is_empty()
        && let Some(command) = s.commands.pop_front()
    {
        env.sys.reset_event(idle);
        let result = command.execute(env, id, buffer + 36);
        return after(
            env,
            result,
            Box::new(move |env, results| {
                env.sys.set_event(idle);
                if (results[0] as i32) < 0 {
                    post(env, id, Event::Error(results[0]));
                }
                next(env, id, buffer)
            }),
        );
    }
    if s.delegate != 0 && s.events.is_empty() {
        return guest_call(env, delegate, 3, vec![0, out], move |env, hr| {
            if hr != 0 {
                free(env, buffer);
                return Outcome::Return(0);
            }
            let event = env.cpu.read_u32(out).unwrap_or(0);
            // GetEvent must not hold idle: Shutdown releases that wait.
            // Revalidate this queue before starting a guest delivery.
            if !media(env)
                .sessions
                .get(&id)
                .is_some_and(|s| s.queue == queue && s.idle == idle && !s.closed_for_calls())
            {
                free(env, buffer);
                return guest_call(env, event, 2, vec![], |_, _| Outcome::Return(S_OK));
            }
            env.sys.reset_event(idle);
            send(env, id, buffer, queue, event, None)
        });
    }
    let Some(event) = s.events.pop_front() else {
        return Outcome::block(
            Wait::Object {
                handle: s.wake,
                deadline: None,
            },
            move |env, _| next(env, id, buffer),
        );
    };
    env.sys.reset_event(idle);
    let (kind, status, attribute, rate) = match event {
        Event::Simple(kind) => (kind, 0, None, None),
        Event::Status(kind, hr) => (kind, hr, None, None),
        Event::Rate(bits) => (108, 0, None, Some(bits)),
        Event::Topology(value) => (111, 0, Some(value), None),
        Event::Error(hr) => (1, hr, None, None),
    };
    let value = if matches!(kind, 101 | 111) {
        let _ = env.cpu.write(buffer + 36, &[0; 16]);
        let _ = env.cpu.write_u32(buffer + 36, 13); // VT_UNKNOWN
        let _ = env.cpu.write_u32(buffer + 44, topology);
        buffer + 36
    } else if let Some(bits) = rate {
        let _ = env.cpu.write(buffer + 36, &[0; 16]);
        let _ = env.cpu.write_u32(buffer + 36, 4); // VT_R4
        let _ = env.cpu.write_u32(buffer + 44, bits);
        buffer + 36
    } else {
        0
    };
    let Some(create) = export(env, "mfplat.dll", "MFCreateMediaEvent") else {
        env.sys.set_event(idle);
        return Outcome::Return(E_NOTIMPL);
    };
    Outcome::call(
        create,
        [kind, buffer, status, value, out],
        move |env, result| {
            if result.value() != 0 {
                env.sys.set_event(idle);
                free(env, buffer);
                return Outcome::Return(result.value());
            }
            let event = env.cpu.read_u32(out).unwrap_or(0);
            send(env, id, buffer, queue, event, attribute)
        },
    )
}
fn send(
    env: &mut Env<'_>,
    id: u32,
    buffer: u32,
    queue: u32,
    event: u32,
    attribute: Option<u32>,
) -> Outcome {
    let mut calls = VecDeque::new();
    if let Some(value) = attribute {
        calls.push_back(Call(event, 21, vec![buffer + 16, value]));
    }
    calls.push_back(Call(queue, 6, vec![event]));
    calls.push_back(Call(event, 2, vec![]));
    chain(
        env,
        calls,
        vec![],
        Box::new(move |env, _| {
            if let Some(s) = media(env).sessions.get(&id) {
                let idle = s.idle;
                env.sys.set_event(idle);
            }
            next(env, id, buffer)
        }),
    )
}

// spec: MEDIA-MF-2
#[cfg(test)]
#[test]
fn a_delegated_event_holds_idle_until_released_or_is_discarded_after_shutdown() {
    use crate::dshow::tests::{DATA, env, machine};
    use adv_machine::Resume;
    for closing in [false, true] {
        let mut m = machine();
        let e = &mut env(&mut m);
        let (delegate, queue, event, vt) = (DATA + 64, DATA + 68, DATA + 72, DATA + 128);
        for object in [delegate, queue, event] {
            e.cpu.write_u32(object, vt).unwrap();
        }
        for slot in [2, 3, 6] {
            e.cpu.write_u32(vt + slot * 4, DATA + 256 + slot).unwrap();
        }
        install(e, DATA, queue);
        let s = session(e, DATA);
        s.delegate = delegate;
        let idle = s.idle;
        let buffer = alloc(e, 52).unwrap();
        let Outcome::Call { then, .. } = next(e, DATA, buffer) else {
            panic!("GetEvent")
        };
        session(e, DATA).shutting_down = closing;
        e.cpu.write_u32(buffer + 32, event).unwrap();
        let Outcome::Call { args, then, .. } = then(e, Resume::Returned(S_OK)) else {
            panic!("event delivery")
        };
        if closing {
            assert_eq!(args, [event]);
            assert!(matches!(
                then(e, Resume::Returned(0)),
                Outcome::Return(S_OK)
            ));
        } else {
            assert_eq!(args, [queue, event]);
            assert!(matches!(
                e.sys.objects.get(idle),
                Some(Object::Event {
                    signaled: false,
                    ..
                })
            ));
            let Outcome::Call { args, then, .. } = then(e, Resume::Returned(S_OK)) else {
                panic!("Release")
            };
            assert_eq!(args, [event]);
            let _ = then(e, Resume::Returned(0));
            assert!(matches!(
                e.sys.objects.get(idle),
                Some(Object::Event { signaled: true, .. })
            ));
        }
    }
}
