//! Recognize direct edges through IMFTopology and IMFTopologyNode only.
//! A custom transform, renderer or presentation stays with Wine as a unit.
use super::*;
const SOURCE: Iid = guid(
    0x835c58ec,
    0xe075,
    0x4bc7,
    [0xbc, 0xba, 0x4d, 0xe0, 0, 0xdf, 0x9a, 0xe6],
);
const MEDIA_SOURCE: Iid = guid(
    0x279a808d,
    0xaec7,
    0x40c8,
    [0x9c, 0x6b, 0xa6, 0xb4, 0x92, 0xc7, 0x8a, 0x66],
);
#[derive(Default)]
struct Scan {
    id: u32,
    flags: u32,
    topology: u32,
    buffer: u32,
    count: u16,
    index: u16,
    video: Option<u32>,
    audio: bool,
    sources: BTreeMap<u32, u32>,
    inputs: Vec<u32>,
}

pub(super) fn set(env: &mut Env<'_>, id: u32, flags: u32, topology: u32) -> Outcome {
    let Some(buffer) = alloc(env, 128) else {
        return Outcome::Return(E_OUTOFMEMORY);
    };
    let _ = write_guid(env, buffer + 16, &SOURCE);
    let _ = write_guid(env, buffer + 32, &MEDIA_SOURCE);
    for (i, part) in [0, 1, 4, 5].iter().enumerate() {
        let key = guid(
            0xba491360 + part,
            0xbe50,
            0x451e,
            [0x95, 0xab, 0x6d, 0x4a, 0xcc, 0xc7, 0xda, 0xd8],
        );
        let _ = write_guid(env, buffer + 48 + i as u32 * 16, &key);
    }
    guest_call(env, topology, 36, vec![buffer], move |env, hr| {
        let count = env.cpu.read_u16(buffer).unwrap_or(0);
        let scan = Scan {
            id,
            flags,
            topology,
            buffer,
            count,
            ..Default::default()
        };
        if hr != 0 || count == 0 || flags & !1 != 0 {
            return scan.delegate(env);
        }
        scan.next(env)
    })
}

impl Scan {
    fn stream(&self) -> Option<u32> {
        let first = *self.sources.get(self.inputs.first()?)?;
        self.inputs
            .iter()
            .all(|node| self.sources.get(node) == Some(&first))
            .then_some(first)
    }

    fn next(mut self, env: &mut Env<'_>) -> Outcome {
        let b = self.buffer;
        if self.index == self.count {
            let Some(stream) = self.stream() else {
                return self.delegate(env);
            };
            return (env.ext.get::<Host>().open)(
                env,
                stream,
                Box::new(move |env, result| {
                    let Ok((Some(decoder), handle)) = result else {
                        return self.delegate(env);
                    };
                    let info = decoder.info().clone();
                    if (self.video.is_some() && info.video.is_none())
                        || (self.audio && info.audio.is_none())
                    {
                        if let Some(handle) = handle {
                            host::close(env, handle);
                        }
                        return self.delegate(env);
                    }
                    let source = filter::Source {
                        file_handle: handle,
                        decoder: Some(decoder),
                        duration_us: info.duration_us,
                        info: Some(info),
                    };
                    self.connect(env, source)
                }),
            );
        }
        let index = self.index;
        self.index += 1;
        guest_call(
            env,
            self.topology,
            37,
            vec![u32::from(index), b],
            move |env, hr| {
                if hr != 0 {
                    return self.delegate(env);
                }
                let node = env.cpu.read_u32(b).unwrap_or(0);
                guest_call(env, node, 35, vec![b], move |env, hr| {
                    let kind = env.cpu.read_u32(b).unwrap_or(u32::MAX);
                    let (slot, args) = match (hr, kind) {
                        (0, 0) => (34, vec![b]),
                        (0, 1) => (17, vec![b + 16, b + 32, b]),
                        _ => {
                            return guest_call(env, node, 2, vec![], move |env, _| {
                                self.delegate(env)
                            });
                        }
                    };
                    guest_call(env, node, slot, args, move |env, hr| {
                        if hr != 0 {
                            return guest_call(env, node, 2, vec![], move |env, _| {
                                self.delegate(env)
                            });
                        }
                        let object = env.cpu.read_u32(b).unwrap_or(0);
                        let mut calls = VecDeque::new();
                        let mut valid = if kind == 1 {
                            if let Some(&stream) = media(env).sources.get(&object) {
                                self.sources.insert(node, stream);
                            }
                            true
                        } else {
                            match media(env).renderers.get(&object).copied() {
                                Some(Some(hwnd)) if self.video.is_none() => {
                                    self.video = Some(hwnd);
                                    for i in 0..4 {
                                        calls.push_back(Call(
                                            object,
                                            4,
                                            vec![b + 48 + i * 16, b + 8],
                                        ));
                                    }
                                    true
                                }
                                Some(None) if !self.audio => {
                                    self.audio = true;
                                    true
                                }
                                _ => false,
                            }
                        };
                        let checks = calls.len();
                        if kind == 0 {
                            calls.push_back(Call(node, 42, vec![0, b, b + 4]));
                        }
                        calls.push_back(Call(object, 2, vec![]));
                        calls.push_back(Call(node, 2, vec![]));
                        chain(
                            env,
                            calls,
                            vec![],
                            Box::new(move |env, results| {
                                valid &= !results[..checks].contains(&0);
                                if kind == 0 && results[checks] == 0 {
                                    let input = env.cpu.read_u32(b).unwrap_or(0);
                                    self.inputs.push(input);
                                    return guest_call(env, input, 2, vec![], move |env, _| {
                                        if valid {
                                            self.next(env)
                                        } else {
                                            self.delegate(env)
                                        }
                                    });
                                }
                                if kind == 1 && valid {
                                    self.next(env)
                                } else {
                                    self.delegate(env)
                                }
                            }),
                        )
                    })
                })
            },
        )
    }
    fn delegate(self, env: &mut Env<'_>) -> Outcome {
        let Some(create) = export(env, "winemf.dll", "MFCreateMediaSession") else {
            return Outcome::Return(E_NOTIMPL);
        };
        let b = self.buffer;
        Outcome::call(create, [0, b], move |env, result| {
            let delegate = env.cpu.read_u32(b).unwrap_or(0);
            free(env, b);
            if result.value() != 0 {
                return Outcome::Return(result.value());
            }
            let s = session(env, self.id);
            let old = std::mem::take(&mut s.graph);
            let previous = std::mem::take(&mut s.topology);
            s.topology_id = 0;
            s.delegate = delegate;
            let result = if old != 0 {
                graph::release_method(env, old)
            } else {
                Outcome::Return(S_OK)
            };
            after(
                env,
                result,
                Box::new(move |env, _| {
                    let mut calls = VecDeque::new();
                    if previous != 0 {
                        calls.push_back(Call(previous, 2, vec![]));
                    }
                    calls.push_back(Call(delegate, 7, vec![self.flags, self.topology]));
                    chain(
                        env,
                        calls,
                        vec![],
                        Box::new(|_, results| Outcome::Return(*results.last().unwrap())),
                    )
                }),
            )
        })
    }
    fn connect(self, env: &mut Env<'_>, source: filter::Source) -> Outcome {
        let result = graph::create(env, IID_IGRAPHBUILDER, 0, self.buffer);
        after(
            env,
            result,
            Box::new(move |env, results| {
                if results[0] != 0 {
                    return self.delegate(env);
                }
                let graph = env.cpu.read_u32(self.buffer).unwrap_or(0);
                state(env).graphs.get_mut(&graph).unwrap().media_session = Some(self.id);
                let built =
                    graph::media_source(env, graph, source, self.video.is_some(), self.audio);
                after(
                    env,
                    built,
                    Box::new(move |env, results| {
                        if results[0] != S_OK {
                            let release = graph::release_method(env, graph);
                            return after(env, release, Box::new(move |env, _| self.delegate(env)));
                        }
                        if let Some(hwnd) = self.video
                            && let Some(filter) = video::renderer(env, graph)
                        {
                            evr::set_output_window(env, filter, hwnd);
                        }
                        let b = self.buffer;
                        let calls = VecDeque::from([
                            Call(self.topology, 33, vec![b]),
                            Call(self.topology, 1, vec![]),
                        ]);
                        chain(
                            env,
                            calls,
                            vec![],
                            Box::new(move |env, results| {
                                let topo_id = if results[0] == S_OK {
                                    read_i64(env, b).unwrap_or(0) as u64
                                } else {
                                    0
                                };
                                free(env, b);
                                let s = session(env, self.id);
                                let old = std::mem::replace(&mut s.graph, graph);
                                let previous = std::mem::replace(&mut s.topology, self.topology);
                                s.topology_id = topo_id;
                                s.phase = Phase::Ready;
                                let result = if old != 0 {
                                    graph::release_method(env, old)
                                } else {
                                    Outcome::Return(0)
                                };
                                after(
                                    env,
                                    result,
                                    Box::new(move |env, _| {
                                        events::post(env, self.id, events::Event::Simple(101));
                                        events::post(env, self.id, events::Event::Topology(100));
                                        if previous != 0 {
                                            return guest_call(env, previous, 2, vec![], |_, _| {
                                                Outcome::Return(S_OK)
                                            });
                                        }
                                        Outcome::Return(S_OK)
                                    }),
                                )
                            }),
                        )
                    }),
                )
            }),
        )
    }
}

// spec: MEDIA-MF-1
#[test]
fn only_connected_direct_edges_to_a_single_known_stream_are_native() {
    let mut scan = Scan {
        sources: BTreeMap::from([(1, 40), (2, 40), (3, 80)]),
        inputs: vec![1, 2],
        ..Default::default()
    };
    assert_eq!(scan.stream(), Some(40));
    scan.inputs = vec![1, 3];
    assert_eq!(scan.stream(), None);
    scan.inputs = vec![7];
    assert_eq!(scan.stream(), None);
    scan.inputs.clear();
    assert_eq!(scan.stream(), None);
}
