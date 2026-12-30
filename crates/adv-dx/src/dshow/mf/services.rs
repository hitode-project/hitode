//! IMFGetService interfaces backed by the same stream and presentation clock.
use super::*;

const POLICY: Iid = guid(
    0x1abaa2ac,
    0x9d3b,
    0x47c6,
    [0xab, 0x48, 0xc5, 0x95, 0x06, 0xde, 0x78, 0x4d],
);
const STREAM: Iid = guid(
    0xf8b5fa2f,
    0x32ef,
    0x46f5,
    [0xb1, 0x72, 0x13, 0x21, 0x21, 0x2f, 0xb2, 0xc4],
);
pub(super) const RATE_SERVICE: Iid = guid(
    0x866fa297,
    0xb802,
    0x4bf8,
    [0x9d, 0xc9, 0x5e, 0x3b, 0x6a, 0x9f, 0x53, 0xc9],
);
const UNSUPPORTED_RATE: u32 = 0xc00d36d0;

pub(super) struct Volume {
    master: f32,
    mute: bool,
    channels: [f32; 2],
}
impl Default for Volume {
    fn default() -> Self {
        Self {
            master: 1.,
            mute: false,
            channels: [1.; 2],
        }
    }
}
impl Volume {
    pub(super) fn gain(&self) -> [f32; 2] {
        if self.mute {
            [0.; 2]
        } else {
            self.channels.map(|v| v * self.master)
        }
    }
    fn control(&mut self, env: &mut Env<'_>, face: usize, slot: usize) -> u32 {
        let a = env.arg(1);
        let level = |v| {
            let v = f32::from_bits(v);
            (0.0..=1.0).contains(&v).then_some(v)
        };
        match (face, slot) {
            (VOLUME, 3) => {
                if let Some(v) = level(a) {
                    self.master = v
                } else {
                    return E_INVALIDARG;
                }
            }
            (VOLUME, 4) => return write_word(env, a, self.master.to_bits()),
            (VOLUME, 5) => self.mute = a != 0,
            (VOLUME, 6) => return write_word(env, a, self.mute as u32),
            (CHANNELS, 3) => return write_word(env, a, 2),
            (CHANNELS, 4) if a < 2 => {
                if let Some(v) = level(env.arg(2)) {
                    self.channels[a as usize] = v
                } else {
                    return E_INVALIDARG;
                }
            }
            (CHANNELS, 5) if a < 2 => {
                return write_word(env, env.arg(2), self.channels[a as usize].to_bits());
            }
            (CHANNELS, 6) if a == 2 => {
                let mut channels = [0.; 2];
                for (index, v) in channels.iter_mut().enumerate() {
                    let Ok(bits) = env.cpu.read_u32(env.arg(2) + index as u32 * 4) else {
                        return E_POINTER;
                    };
                    let Some(value) = level(bits) else {
                        return E_INVALIDARG;
                    };
                    *v = value;
                }
                self.channels = channels;
            }
            (CHANNELS, 7) if a == 2 => {
                for (i, v) in self.channels.iter().enumerate() {
                    if write_word(env, env.arg(2) + i as u32 * 4, v.to_bits()) != 0 {
                        return E_POINTER;
                    }
                }
            }
            _ => return E_INVALIDARG,
        }
        S_OK
    }
}
fn service(env: &mut Env<'_>, id: u32, graph: u32) -> u32 {
    let (service, iid, out) = (env.arg(1), env.arg(2), env.arg(3));
    if write_word(env, out, 0) != 0 {
        return E_POINTER;
    }
    let (Ok(service), Ok(iid)) = (read_guid(env, service), read_guid(env, iid)) else {
        return E_POINTER;
    };
    let audio = || {
        env.ext
            .try_get::<State>()
            .and_then(|state| {
                state.graphs.get(&graph).map(|g| {
                    g.members
                        .iter()
                        .filter_map(|m| m.host)
                        .any(|f| state.filters[&f].role == filter::Role::AudioRenderer)
                })
            })
            .unwrap_or(false)
    };
    let face = match service {
        evr::MR_VIDEO_RENDER_SERVICE | evr::MR_VIDEO_MIXER_SERVICE if graph != 0 => {
            return video::renderer(env, graph)
                .map_or(E_NOINTERFACE, |renderer| evr::get_service(env, renderer));
        }
        POLICY if audio() && iid == INTERFACES[VOLUME].1 => VOLUME,
        STREAM if audio() && iid == INTERFACES[CHANNELS].1 => CHANNELS,
        RATE_SERVICE if iid == INTERFACES[SUPPORT].1 => SUPPORT,
        RATE_SERVICE if iid == INTERFACES[RATE].1 || iid == adv_os::com::IUNKNOWN => RATE,
        _ => return E_NOINTERFACE,
    };
    give(env, id, face, out)
}

/// A caller may retain a clock or a service across SetTopology. Resolve
/// its current implementation on the delegated session for each call.
pub(super) fn forward(
    env: &mut Env<'_>,
    delegate: u32,
    face: usize,
    slot: u32,
    args: Vec<u32>,
) -> Outcome {
    if face == CLOCK {
        let Some(out) = alloc(env, 4) else {
            return Outcome::Return(E_OUTOFMEMORY);
        };
        return guest_call(env, delegate, 14, vec![out], move |env, hr| {
            let clock = env.cpu.read_u32(out).unwrap_or(0);
            free(env, out);
            if hr != S_OK {
                return Outcome::Return(hr);
            }
            if slot < 8 {
                return evr::custom::call_and_release(env, clock, slot, args);
            }
            // GetClock returns IMFClock. The extended methods require QI.
            evr::custom::query(env, clock, INTERFACES[CLOCK].1, move |env, found| {
                guest_call(env, clock, 2, vec![], move |env, _| match found {
                    Ok(presentation) => {
                        evr::custom::call_and_release(env, presentation, slot, args)
                    }
                    Err(hr) => Outcome::Return(hr),
                })
            })
        });
    }
    let Some(get) = export(env, "winemf.dll", "MFGetService") else {
        return Outcome::Return(E_NOTIMPL);
    };
    let service = match face {
        SERVICE => {
            return Outcome::call(get, [delegate, args[0], args[1], args[2]], |_, r| {
                Outcome::Return(r.value())
            });
        }
        VOLUME => POLICY,
        CHANNELS => STREAM,
        RATE | SUPPORT => RATE_SERVICE,
        _ => unreachable!(),
    };
    let Some(block) = alloc(env, 36) else {
        return Outcome::Return(E_OUTOFMEMORY);
    };
    let _ = write_guid(env, block, &service);
    let _ = write_guid(env, block + 16, &INTERFACES[face].1);
    Outcome::call(
        get,
        [delegate, block, block + 16, block + 32],
        move |env, result| {
            let interface = env.cpu.read_u32(block + 32).unwrap_or(0);
            free(env, block);
            if result.value() != S_OK {
                return Outcome::Return(result.value());
            }
            evr::custom::call_and_release(env, interface, slot, args)
        },
    )
}

pub(super) fn call(env: &mut Env<'_>, id: u32, face: usize, slot: usize) -> Outcome {
    let graph = session(env, id).graph;
    let hr = match face {
        SERVICE => service(env, id, graph),
        CLOCK => {
            let phase = session(env, id).phase;
            let no_time_source = matches!(phase, Phase::Empty | Phase::Ready);
            let now = env.sys.clock.now_us() as i64 * 10;
            let time = if graph == 0 || matches!(phase, Phase::Stopped | Phase::Ended) {
                0
            } else {
                graph::stream_position(env, graph)
            };
            match slot {
                3 if no_time_source => CLOCK_NO_TIME_SOURCE,
                3 => write_word(env, env.arg(1), 0x0a),
                4 if no_time_source => CLOCK_NO_TIME_SOURCE,
                4 => {
                    if write_i64(env, env.arg(2), time) && write_i64(env, env.arg(3), now) {
                        S_OK
                    } else {
                        E_POINTER
                    }
                }
                5 => {
                    let key = session(env, id).continuity;
                    write_word(env, env.arg(1), key)
                }
                6 => {
                    let state = match phase {
                        Phase::Running => 1,
                        Phase::Paused => 3,
                        Phase::Empty | Phase::Ready => 0,
                        _ => 2,
                    };
                    write_word(env, env.arg(2), state)
                }
                7 if no_time_source => CLOCK_NO_TIME_SOURCE,
                7 => {
                    // MFCLOCK_PROPERTIES uses eight-byte alignment for QWORDs.
                    let mut props = [0u8; 48];
                    props[24..28].copy_from_slice(&1u32.to_le_bytes());
                    props[32..40].copy_from_slice(&10_000_000u64.to_le_bytes());
                    if env.cpu.write(env.arg(1), &props).is_ok() {
                        S_OK
                    } else {
                        E_POINTER
                    }
                }
                10 if no_time_source => CLOCK_NO_TIME_SOURCE,
                10 => {
                    if write_i64(env, env.arg(1), time) {
                        S_OK
                    } else {
                        E_POINTER
                    }
                }
                13 => {
                    let start = Some(arg_i64(env, 1)).filter(|v| *v != i64::MAX);
                    return enqueue(env, id, Command::Change(Phase::Running, start));
                }
                14 => return enqueue(env, id, Command::Change(Phase::Stopped, None)),
                15 => return enqueue(env, id, Command::Change(Phase::Paused, None)),
                _ => E_NOTIMPL,
            }
        }
        VOLUME | CHANNELS => {
            let mut volume = std::mem::take(&mut session(env, id).volume);
            let hr = volume.control(env, face, slot);
            if hr == S_OK
                && graph != 0
                && matches!((face, slot), (VOLUME, 3 | 5) | (CHANNELS, 4 | 6))
            {
                stream::apply_gain(env, graph, volume.gain());
            }
            session(env, id).volume = volume;
            hr
        }
        RATE if slot == 3 => {
            if f32::from_bits(env.arg(2)) != 1.0 {
                UNSUPPORTED_RATE
            } else {
                events::post(env, id, events::Event::Rate(1.0f32.to_bits()));
                S_OK
            }
        }
        RATE => {
            if env.arg(1) != 0 {
                let _ = write_word(env, env.arg(1), 0);
            }
            write_word(env, env.arg(2), 1f32.to_bits())
        }
        SUPPORT if slot == 5 => {
            if env.arg(3) != 0 {
                let _ = write_word(env, env.arg(3), 1f32.to_bits());
            }
            if f32::from_bits(env.arg(2)) == 1.0 {
                S_OK
            } else if graph == 0 {
                INVALID
            } else {
                UNSUPPORTED_RATE
            }
        }
        SUPPORT => {
            if env.arg(3) == 0 {
                E_POINTER
            } else if env.arg(1) != 0 {
                REVERSE_UNSUPPORTED
            } else {
                write_word(env, env.arg(3), 1f32.to_bits())
            }
        }
        _ => E_NOTIMPL,
    };
    Outcome::Return(hr)
}
