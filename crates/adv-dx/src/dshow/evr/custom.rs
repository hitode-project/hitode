//! Custom EVR mixers and presenters. They speak Media Foundation to the filter
//! that hosts them, so Wine's EVR hosts them, aggregated by the application's
//! filter. That filter keeps its identity and its references, passes every other
//! method on, and is a guest filter to the graph.
use super::*;
use crate::dshow::host::{WINE_EVR, create_wine};

const IID_IMFTRANSFORM: Iid = guid(
    0xbf94_c121,
    0x5b05,
    0x4e6f,
    [0x80, 0x00, 0xba, 0x59, 0x89, 0x61, 0x41, 0x4d],
);
const IID_IMFVIDEOPRESENTER: Iid = guid(
    0x29af_f080,
    0x182a,
    0x4a5d,
    [0xaf, 0x3b, 0x44, 0x8f, 0x3a, 0x63, 0x46, 0xcb],
);

/// Wine's EVR, aggregated by a filter with a custom mixer or presenter.
pub(crate) struct Custom {
    /// Its inner IUnknown, holding one reference.
    inner: u32,
    /// The application's presenter, which Wine's EVR holds; zero for its own.
    presenter: u32,
    /// The clock state the presenter was last told, a graph state.
    clock: u32,
    /// Counts clock changes, so that one overtaken by another gives up.
    changes: u32,
}

type Done = Box<dyn FnOnce(&mut Env<'_>, u32) -> Outcome>;

/// Wine's EVR behind `filter`: its inner IUnknown.
pub(crate) fn inner(env: &Env<'_>, filter: u32) -> Option<u32> {
    let state = env.ext.try_get::<State>()?;
    let evr = state.filters.get(&filter)?.evr.as_ref()?;
    evr.custom.as_ref().map(|custom| custom.inner)
}

/// Query `object` for `iid` and hand the interface, or the failure, to `then`,
/// which owns the reference.
pub(in crate::dshow) fn query(
    env: &mut Env<'_>,
    object: u32,
    iid: Iid,
    then: impl FnOnce(&mut Env<'_>, Result<u32, u32>) -> Outcome + 'static,
) -> Outcome {
    let Some(scratch) = alloc(env, 20) else {
        return then(env, Err(E_OUTOFMEMORY));
    };
    let _ = write_guid(env, scratch, &iid);
    guest_call(
        env,
        object,
        0,
        vec![scratch, scratch + 16],
        move |env, hr| {
            let interface = env.cpu.read_u32(scratch + 16).unwrap_or(0);
            free(env, scratch);
            let found = match hr {
                S_OK if interface != 0 => Ok(interface),
                S_OK => Err(E_NOINTERFACE),
                _ => Err(hr),
            };
            then(env, found)
        },
    )
}

/// Do `work` holding the filter: the application's objects it calls may drop
/// every other reference. It ends by handing its HRESULT on.
fn holding(
    env: &mut Env<'_>,
    filter: u32,
    work: impl FnOnce(&mut Env<'_>, Done) -> Outcome + 'static,
) -> Outcome {
    let outer = state(env).filters[&filter].outer;
    let owner = if outer != 0 { outer } else { filter };
    guest_call(env, owner, 1, vec![], move |env, _| {
        work(env, Box::new(move |env, hr| discard(env, owner, hr)))
    })
}

/// Call `slot` of `interface`, drop the reference to it, and return the result.
pub(in crate::dshow) fn call_and_release(
    env: &mut Env<'_>,
    interface: u32,
    slot: u32,
    args: Vec<u32>,
) -> Outcome {
    guest_call(env, interface, slot, args, move |env, value| {
        guest_call(env, interface, 2, vec![], move |_, _| {
            Outcome::Return(value)
        })
    })
}

/// Whether `object`, unless null, has the interface it was passed as.
fn check(
    env: &mut Env<'_>,
    object: u32,
    iid: Iid,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    if object == 0 {
        return then(env, S_OK);
    }
    query(env, object, iid, move |env, found| match found {
        Ok(interface) => guest_call(env, interface, 2, vec![], move |env, _| then(env, S_OK)),
        Err(hr) => then(env, hr),
    })
}

/// IMFVideoRenderer::InitializeRenderer, which must precede any connection.
/// Null objects, like refused ones, leave the renderer with default ones.
pub(super) fn initialize(env: &mut Env<'_>, filter: u32) -> Outcome {
    let (mixer, presenter) = (env.arg(1), env.arg(2));
    holding(env, filter, move |env, done| {
        connected(env, filter, move |env, connected| {
            if connected {
                return done(env, VFW_E_WRONG_STATE);
            }
            check(env, mixer, IID_IMFTRANSFORM, move |env, hr| {
                if hr != S_OK {
                    return install(env, filter, [0, 0], E_INVALIDARG, done);
                }
                check(env, presenter, IID_IMFVIDEOPRESENTER, move |env, hr| {
                    let objects = if hr == S_OK {
                        [mixer, presenter]
                    } else {
                        [0, 0]
                    };
                    install(env, filter, objects, hr, done)
                })
            })
        })
    })
}

/// Whether the reference stream of `filter` is connected.
fn connected(
    env: &mut Env<'_>,
    filter: u32,
    then: impl FnOnce(&mut Env<'_>, bool) -> Outcome + 'static,
) -> Outcome {
    let Some(inner) = inner(env, filter) else {
        let connected = vmr::connected_type(env, filter).is_some();
        return then(env, connected);
    };
    input_pin(env, inner, move |env, found| {
        let Ok(pin) = found else {
            return then(env, false);
        };
        let Some(peer) = alloc(env, 4) else {
            return guest_call(env, pin, 2, vec![], move |env, _| then(env, false));
        };
        let _ = env.cpu.write_u32(peer, 0);
        let calls = VecDeque::from([Call(pin, 6, vec![peer]), Call(pin, 2, vec![])]);
        chain(
            env,
            calls,
            Vec::new(),
            Box::new(move |env, _| {
                let object = env.cpu.read_u32(peer).unwrap_or(0);
                free(env, peer);
                if object == 0 {
                    return then(env, false);
                }
                guest_call(env, object, 2, vec![], move |env, _| then(env, true))
            }),
        )
    })
}

/// Give the renderer `[mixer, presenter]` and report the first failure, which
/// `checked` may already be.
fn install(env: &mut Env<'_>, filter: u32, objects: [u32; 2], checked: u32, done: Done) -> Outcome {
    let done: Done = if checked == S_OK {
        done
    } else {
        Box::new(move |env, _| done(env, checked))
    };
    if let Some(custom) = custom_mut(env, filter) {
        // Wine's EVR stays, with its own default objects for null ones. It
        // releases the present ones, unless it fails.
        let (inner, previous) = (custom.inner, std::mem::take(&mut custom.presenter));
        return set_objects(env, inner, objects, move |env, hr| {
            if let Some(custom) = custom_mut(env, filter) {
                custom.presenter = if hr == S_OK { objects[1] } else { previous };
                custom.clock = graph::STOPPED;
            }
            done(env, hr)
        });
    }
    if objects == [0, 0] {
        return done(env, S_OK);
    }
    let outer = state(env).filters[&filter].outer;
    create_wine(
        env,
        WINE_EVR,
        CLSID_ENHANCED_VIDEO_RENDERER,
        if outer != 0 { outer } else { filter },
        adv_os::com::IUNKNOWN,
        move |env, inner, hr| {
            if inner == 0 {
                return done(env, hr);
            }
            set_objects(env, inner, objects, move |env, hr| match hr {
                S_OK => adopt(env, filter, inner, objects[1], done),
                _ => abandon(env, inner, hr, done),
            })
        },
    )
}

fn set_objects(
    env: &mut Env<'_>,
    inner: u32,
    objects: [u32; 2],
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    query(env, inner, IID_IMFVIDEORENDERER, move |env, found| {
        let renderer = match found {
            Ok(renderer) => renderer,
            Err(hr) => return then(env, hr),
        };
        guest_call(env, renderer, 3, objects.to_vec(), move |env, hr| {
            guest_call(env, renderer, 2, vec![], move |env, _| then(env, hr))
        })
    })
}

/// Release `object` and return `hr`.
fn discard(env: &mut Env<'_>, object: u32, hr: u32) -> Outcome {
    guest_call(env, object, 2, vec![], move |_, _| Outcome::Return(hr))
}

/// Release a new `inner` the filter cannot use.
fn abandon(env: &mut Env<'_>, inner: u32, hr: u32, done: Done) -> Outcome {
    guest_call(env, inner, 2, vec![], move |env, _| done(env, hr))
}

/// Join `inner` to the filter's graph, then let it stand in for the filter.
fn adopt(env: &mut Env<'_>, filter: u32, inner: u32, presenter: u32, done: Done) -> Outcome {
    let Some(joined) = graph::membership(env, filter) else {
        return stand_in(env, filter, inner, presenter, None, done);
    };
    query(env, inner, IID_IBASEFILTER, move |env, found| {
        let base = match found {
            Ok(base) => base,
            Err(hr) => return abandon(env, inner, hr, done),
        };
        let Some(name) = filter::guest_name(env, &joined.name) else {
            return guest_call(env, base, 2, vec![], move |env, _| {
                abandon(env, inner, E_OUTOFMEMORY, done)
            });
        };
        let calls = VecDeque::from([
            Call(base, 13, vec![joined.face, name]),
            Call(base, 8, vec![joined.clock]),
            Call(base, 2, vec![]),
        ]);
        chain(
            env,
            calls,
            Vec::new(),
            Box::new(move |env, results| {
                free(env, name);
                match results[..2].iter().find(|&hr| hr & 0x8000_0000 != 0) {
                    Some(&hr) => abandon(env, inner, hr, done),
                    None => stand_in(env, filter, inner, presenter, Some(joined), done),
                }
            }),
        )
    })
}

/// Commit to `inner`, unless a guest call changed what it was prepared for.
fn stand_in(
    env: &mut Env<'_>,
    filter: u32,
    inner: u32,
    presenter: u32,
    joined: Option<graph::Membership>,
    done: Done,
) -> Outcome {
    if custom_mut(env, filter).is_some()
        || vmr::connected_type(env, filter).is_some()
        || graph::membership(env, filter) != joined
    {
        return abandon(env, inner, VFW_E_WRONG_STATE, done);
    }
    let f = state(env).filters.get_mut(&filter).unwrap();
    f.graph = 0;
    let evr = f.evr.as_mut().unwrap();
    evr.custom = Some(Custom {
        inner,
        presenter,
        clock: graph::STOPPED,
        changes: 0,
    });
    evr.detach().release(env);
    if let Some(joined) = joined {
        graph::make_guest(env, joined.graph, filter);
    }
    done(env, S_OK)
}

fn custom_mut<'a>(env: &'a mut Env<'_>, filter: u32) -> Option<&'a mut Custom> {
    filter_evr(env, filter)?.custom.as_mut()
}

/// Pass a method of a face the application already holds on to Wine's EVR.
pub(crate) fn forward(env: &mut Env<'_>, face: Face, slot: u32, this: u32) -> Option<Outcome> {
    // Its only method replaces the objects behind the filter.
    if face == Face::EvrVideoRenderer {
        return None;
    }
    let object = canonical(env, this)?;
    let pin = state(env).pins.get(&object).map(|pin| pin.filter);
    let inner = inner(env, pin.unwrap_or(object))?;
    let methods = crate::dshow::interface_methods(face.interface());
    let argc = methods.into_iter().find_map(|(_, conv, at)| match conv {
        Conv::Stdcall { argc } if u32::from(at) == slot => Some(argc),
        _ => None,
    })?;
    // Wine has IEVRFilterConfig alone, without the extended methods.
    if face == Face::EvrFilterConfig && slot > 4 {
        return Some(Outcome::Return(E_NOTIMPL));
    }
    let args: Vec<u32> = (1..u32::from(argc)).map(|index| env.arg(index)).collect();
    let iid = face.iids()[0];
    let deliver = move |env: &mut Env<'_>, found: Result<u32, u32>| match found {
        Ok(interface) => call_and_release(env, interface, slot, args),
        Err(hr) => Outcome::Return(hr),
    };
    if pin.is_none() {
        if face == Face::BaseFilter
            && let Some((calls, clock)) = clock_calls(env, object, slot)
        {
            return Some(change_clock(env, object, calls, clock, move |env| {
                query(env, inner, iid, deliver)
            }));
        }
        return Some(query(env, inner, iid, deliver));
    }
    Some(input_pin(env, inner, move |env, found| match found {
        Ok(pin) => query(env, pin, iid, move |env, found| {
            guest_call(env, pin, 2, vec![], move |env, _| deliver(env, found))
        }),
        Err(hr) => Outcome::Return(hr),
    }))
}

/// Tell the presenter of a new `clock` state, then `perform` the method that
/// brings it. The presenter may itself change the state, which supersedes this.
fn change_clock(
    env: &mut Env<'_>,
    filter: u32,
    calls: VecDeque<Call>,
    clock: u32,
    perform: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    let custom = custom_mut(env, filter).unwrap();
    let previous = std::mem::replace(&mut custom.clock, clock);
    custom.changes = custom.changes.wrapping_add(1);
    let change = custom.changes;
    holding(env, filter, move |env, done| {
        chain(
            env,
            calls,
            Vec::new(),
            Box::new(move |env, _| {
                if changing(env, filter, change).is_none() {
                    return done(env, VFW_E_WRONG_STATE);
                }
                let outcome = perform(env);
                after(
                    env,
                    outcome,
                    Box::new(move |env, results| {
                        let hr = results[0];
                        if hr & 0x8000_0000 != 0
                            && let Some(custom) = changing(env, filter, change)
                        {
                            custom.clock = previous;
                        }
                        done(env, hr)
                    }),
                )
            }),
        )
    })
}

/// The renderer, unless something overtook its clock change number `change`.
fn changing<'a>(env: &'a mut Env<'_>, filter: u32, change: u32) -> Option<&'a mut Custom> {
    custom_mut(env, filter).filter(|custom| custom.changes == change)
}

/// What a custom presenter's IMFClockStateSink hears before the filter performs
/// the IBaseFilter method at `slot`, and the state that brings, if it changes.
/// Wine's EVR leaves these calls out.
fn clock_calls(env: &mut Env<'_>, filter: u32, slot: u32) -> Option<(VecDeque<Call>, u32)> {
    const START: u32 = 3;
    const STOP: u32 = 4;
    const PAUSE: u32 = 5;
    const RESTART: u32 = 6;
    let words = |time: i64| [time as u32, (time >> 32) as u32];
    let now = words(env.sys.clock.now_us() as i64 * 10);
    let start = words(arg_i64(env, 1));
    let custom = custom_mut(env, filter).filter(|custom| custom.presenter != 0)?;
    let (methods, clock): (&[u32], u32) = match (slot, custom.clock) {
        (4, graph::RUNNING) => (&[PAUSE, STOP], graph::STOPPED),
        (4, graph::PAUSED) => (&[STOP], graph::STOPPED),
        (5, graph::RUNNING) => (&[PAUSE], graph::PAUSED),
        (6, graph::STOPPED) => (&[START], graph::RUNNING),
        (6, graph::PAUSED) => (&[RESTART], graph::RUNNING),
        _ => return None,
    };
    let presenter = custom.presenter;
    let call = |&method: &u32| {
        let start = if method == START { &start[..] } else { &[] };
        Call(presenter, method, [&now[..], start].concat())
    };
    Some((methods.iter().map(call).collect(), clock))
}

/// The input pin of Wine's EVR, with a reference for `then`.
fn input_pin(
    env: &mut Env<'_>,
    inner: u32,
    then: impl FnOnce(&mut Env<'_>, Result<u32, u32>) -> Outcome + 'static,
) -> Outcome {
    query(env, inner, IID_IBASEFILTER, move |env, found| {
        let base = match found {
            Ok(base) => base,
            Err(hr) => return then(env, Err(hr)),
        };
        let name: Vec<u8> = EVR_PIN_NAMES[0]
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let Some(scratch) = alloc(env, name.len() as u32 + 4) else {
            return guest_call(env, base, 2, vec![], move |env, _| {
                then(env, Err(E_OUTOFMEMORY))
            });
        };
        let _ = env.cpu.write(scratch + 4, &name);
        let calls = VecDeque::from([
            Call(base, 11, vec![scratch + 4, scratch]),
            Call(base, 2, vec![]),
        ]);
        chain(
            env,
            calls,
            Vec::new(),
            Box::new(move |env, results| {
                let pin = env.cpu.read_u32(scratch).unwrap_or(0);
                free(env, scratch);
                then(
                    env,
                    if results[0] == S_OK {
                        Ok(pin)
                    } else {
                        Err(results[0])
                    },
                )
            }),
        )
    })
}

/// Release Wine's EVR before the last reference to the filter goes.
pub(crate) fn release_method(env: &mut Env<'_>, this: u32) -> Option<Outcome> {
    let filter = last_reference(env, this)?;
    let inner = filter_evr(env, filter)?.custom.take()?.inner;
    Some(guest_call(env, inner, 2, vec![], move |env, _| {
        Outcome::Return(release(env, this))
    }))
}

#[cfg(test)]
mod tests;
