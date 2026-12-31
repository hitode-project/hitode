//! Build pull-source graphs with the common splitter/decoders and
//! existing guest renderers, with native video and DirectSound renderers as defaults.
use super::*;
use crate::dshow::filter::{INPUT, OUTPUT, Role};

const VFW_E_CANNOT_RENDER: u32 = 0x8004_0218;
pub(super) const VFW_E_RENDERER_NOT_FOUND: u32 = 0x8004_0266;
const VFW_S_PARTIAL_RENDER: u32 = 0x0004_0242;

fn member(env: &mut Env<'_>, graph: u32, role: Role, clsid: Iid, name: &str) -> Result<u32, u32> {
    let filter = filter::new_filter(env, role, clsid, 0)?;
    let name: Vec<u16> = name.encode_utf16().collect();
    let f = state(env).filters.get_mut(&filter).unwrap();
    f.graph = graph;
    f.name = name.clone();
    f.generic = role == Role::Splitter;
    // Transfer the newly created reference to the graph.
    g(env, graph).join(Member {
        filter,
        name,
        host: Some(filter),
        seeking: 0,
    });
    Ok(filter)
}

fn endpoint(env: &Env<'_>, filter: u32, dir: u32) -> u32 {
    let state = env.ext.get::<State>();
    *state.filters[&filter]
        .pins
        .iter()
        .find(|p| state.pins[p].dir == dir)
        .unwrap()
}
fn connect(env: &mut Env<'_>, out: u32, input: u32) -> Result<(), u32> {
    match filter::connect(env, out, input, 0) {
        Outcome::Return(S_OK) => Ok(()),
        Outcome::Return(error) => Err(error),
        _ => unreachable!("internal host connections are synchronous"),
    }
}

pub(super) fn pin(env: &mut Env<'_>, graph: u32, pointer: u32) -> Outcome {
    pin_with(env, graph, pointer, false)
}

pub(super) fn extended(
    env: &mut Env<'_>,
    graph: u32,
    pointer: u32,
    flags: u32,
    context: u32,
) -> Outcome {
    if flags > 1 || context != 0 {
        return Outcome::Return(E_INVALIDARG);
    }
    pin_with(env, graph, pointer, flags == 1)
}

/// Append a source and render its streams without replacing existing members.
/// The reserved playlist is ignored, matching the native graph builder.
pub(super) fn render_file(env: &mut Env<'_>, graph: u32, filename: u32) -> Outcome {
    let Some(output) = alloc(env, 4) else {
        return Outcome::Return(E_OUTOFMEMORY);
    };
    let outcome = source::add(env, graph, filename, 0, output);
    after(
        env,
        outcome,
        Box::new(move |env, result| {
            let source = env.cpu.read_u32(output).unwrap_or(0);
            free(env, output);
            if result[0] & 0x8000_0000 != 0 {
                return Outcome::Return(result[0]);
            }
            let output = state(env).filters[&source].pins[0];
            let outcome = pin(env, graph, output);
            after(
                env,
                outcome,
                Box::new(move |env, result| {
                    // Drop the AddSourceFilter caller reference; the graph keeps its own.
                    release(env, source);
                    let hr = result[0];
                    if hr & 0x8000_0000 != 0 {
                        let removed = super::remove_filter(env, graph, source);
                        return after(env, removed, Box::new(move |_, _| Outcome::Return(hr)));
                    }
                    Outcome::Return(hr)
                }),
            )
        }),
    )
}

fn pin_with(env: &mut Env<'_>, graph: u32, pointer: u32, existing_only: bool) -> Outcome {
    if pointer == 0 {
        return Outcome::Return(E_POINTER);
    }
    let Some(pin) = filter::host_pin(env, pointer) else {
        return guest_pin(env, graph, pointer, existing_only);
    };
    let p = &state(env).pins[&pin];
    if p.dir != OUTPUT {
        return Outcome::Return(VFW_E_INVALID_DIRECTION);
    }
    if p.peer != 0 {
        return Outcome::Return(VFW_E_ALREADY_CONNECTED);
    }
    let filter = p.filter;
    if state(env).filters[&filter].graph != graph {
        return Outcome::Return(E_INVALIDARG);
    }
    if state(env).filters[&filter].role == Role::FileSource {
        return file(env, graph, filter, pin, existing_only, None);
    }
    match state(env).pins[&pin].major {
        MEDIATYPE_VIDEO | MEDIATYPE_AUDIO => renderer(
            env,
            graph,
            pin,
            existing_only,
            Box::new(|_, results| Outcome::Return(results[0])),
        ),
        _ => Outcome::Return(VFW_E_CANNOT_RENDER),
    }
}

/// Only filters added by this render attempt are removed on failure. A file
/// source recovers its decoder so the caller can retry rendering its output.
struct Build {
    graph: u32,
    splitter: u32,
    added: Vec<u32>,
    file: Option<(u32, u32, Option<MediaType>)>,
    guest: Option<u32>,
    existing_only: bool,
    target: Option<u32>,
}

impl Build {
    fn new(env: &mut Env<'_>, graph: u32, existing_only: bool) -> Result<Self, u32> {
        let splitter = member(
            env,
            graph,
            Role::Splitter,
            CLSID_MPEG1_SPLITTER,
            "Media splitter",
        )?;
        Ok(Self {
            graph,
            splitter,
            added: vec![splitter],
            file: None,
            guest: None,
            existing_only,
            target: None,
        })
    }

    fn finish(self, env: &mut Env<'_>, hr: u32) -> Outcome {
        if hr & 0x8000_0000 == 0 {
            return Outcome::Return(hr);
        }
        if let Some((source, output, media_type)) = self.file {
            let media = state(env)
                .filters
                .get_mut(&self.splitter)
                .unwrap()
                .source
                .take();
            if media.is_some() {
                state(env).filters.get_mut(&source).unwrap().source = media;
            }
            let _ = filter::disconnect_owned(env, output);
            state(env).pins.get_mut(&output).unwrap().mt = media_type;
        }
        let mut calls = VecDeque::new();
        let mut disconnected_source = false;
        for &filter in self.added.iter().rev() {
            let pins = state(env).filters[&filter].pins.clone();
            for pin in pins {
                let peer = state(env).pins[&pin].peer;
                if peer != 0 && filter::host_pin(env, peer).is_none() {
                    calls.push_back(Call(peer, 5, vec![]));
                    disconnected_source |= self.guest == Some(peer);
                }
                calls.extend(filter::disconnect_owned(env, pin));
            }
        }
        // A guest may have retained the proposed input before Connect failed.
        if let Some(output) = self.guest
            && !disconnected_source
        {
            calls.push_back(Call(output, 5, vec![]));
        }
        g(env, self.graph)
            .members
            .retain(|m| !m.host.is_some_and(|f| self.added.contains(&f)));
        for &filter in &self.added {
            state(env).filters.get_mut(&filter).unwrap().graph = 0;
        }
        chain(
            env,
            calls,
            Vec::new(),
            Box::new(move |env, _| {
                for filter in self.added.into_iter().rev() {
                    release(env, filter);
                }
                Outcome::Return(hr)
            }),
        )
    }
}

fn guest_pin(env: &mut Env<'_>, graph: u32, output: u32, existing_only: bool) -> Outcome {
    // PIN_INFO is a filter pointer, direction and WCHAR[128]. The same cleared
    // block is reused for QueryDirection and ConnectedTo.
    let Some(scratch) = alloc(env, 264) else {
        return Outcome::Return(E_OUTOFMEMORY);
    };
    guest_call(env, output, 9, vec![scratch], move |env, hr| {
        let direction = env.cpu.read_u32(scratch).unwrap_or(INPUT);
        if hr != S_OK || direction != OUTPUT {
            free(env, scratch);
            return Outcome::Return(if hr != S_OK {
                hr
            } else {
                VFW_E_INVALID_DIRECTION
            });
        }
        let _ = env.cpu.write_u32(scratch, 0);
        guest_call(env, output, 6, vec![scratch], move |env, hr| {
            let peer = env.cpu.read_u32(scratch).unwrap_or(0);
            if hr == S_OK && peer != 0 {
                free(env, scratch);
                return guest_call(env, peer, 2, vec![], |_, _| {
                    Outcome::Return(VFW_E_ALREADY_CONNECTED)
                });
            }
            if hr != VFW_E_NOT_CONNECTED {
                free(env, scratch);
                return Outcome::Return(if hr == S_OK { E_UNEXPECTED } else { hr });
            }
            let _ = env.cpu.write(scratch, &[0; 264]);
            guest_call(env, output, 8, vec![scratch], move |env, hr| {
                let owner = env.cpu.read_u32(scratch).unwrap_or(0);
                let direction = env.cpu.read_u32(scratch + 4).unwrap_or(INPUT);
                free(env, scratch);
                if hr != S_OK {
                    return Outcome::Return(hr);
                }
                let member = g(env, graph).members.iter().any(|m| m.filter == owner);
                let result = if direction != OUTPUT {
                    VFW_E_INVALID_DIRECTION
                } else if owner == 0 || !member {
                    E_INVALIDARG
                } else {
                    S_OK
                };
                guest_call(env, owner, 2, vec![], move |env, _| {
                    if result != S_OK {
                        return Outcome::Return(result);
                    }
                    // Hold the caller's pin across nested source/renderer calls.
                    guest_call(env, output, 1, vec![], move |env, _| {
                        let outcome = super::autoplug::render(env, graph, output, existing_only);
                        after(
                            env,
                            outcome,
                            Box::new(move |env, results| {
                                let hr = results[0];
                                guest_call(env, output, 2, vec![], move |_, _| Outcome::Return(hr))
                            }),
                        )
                    })
                })
            })
        })
    })
}

pub(super) fn guest_source(
    env: &mut Env<'_>,
    graph: u32,
    output: u32,
    existing_only: bool,
) -> Outcome {
    let mut build = match Build::new(env, graph, existing_only) {
        Ok(build) => build,
        Err(error) => return Outcome::Return(error),
    };
    build.guest = Some(output);
    let input = endpoint(env, build.splitter, INPUT);
    let outcome = filter::connect(env, output, input, 0);
    after(
        env,
        outcome,
        Box::new(move |env, results| {
            if results[0] != S_OK {
                let hr = if results[0] & 0x8000_0000 != 0 {
                    results[0]
                } else {
                    VFW_E_CANNOT_RENDER
                };
                return build.finish(env, hr);
            }
            streams(env, build)
        }),
    )
}

pub(super) fn connect_pins(env: &mut Env<'_>, graph: u32, output: u32, input: u32) -> Outcome {
    let source = filter::host_pin(env, output).and_then(|pin| {
        let state = env.ext.get::<State>();
        let pin = &state.pins[&pin];
        (state.filters[&pin.filter].role == Role::FileSource
            && pin.dir == OUTPUT
            && pin.peer == 0
            && state.filters[&pin.filter].graph == graph)
            .then_some(pin.filter)
    });
    match source {
        Some(source) => file(env, graph, source, output, false, Some(input)),
        None => super::autoplug::connect(env, graph, output, input),
    }
}

fn file(
    env: &mut Env<'_>,
    graph: u32,
    source: u32,
    output: u32,
    existing_only: bool,
    target: Option<u32>,
) -> Outcome {
    let Some(info) = state(env).filters[&source]
        .source
        .as_ref()
        .and_then(|s| s.info.clone())
    else {
        return Outcome::Return(VFW_E_UNSUPPORTED_STREAM);
    };
    let mut build = match Build::new(env, graph, existing_only) {
        Ok(build) => build,
        Err(error) => return Outcome::Return(error),
    };
    build.target = target;
    build.file = Some((source, output, state(env).pins[&output].mt.clone()));
    let input = endpoint(env, build.splitter, INPUT);
    if let Err(error) = connect(env, output, input) {
        return build.finish(env, error);
    }
    let media = state(env).filters.get_mut(&source).unwrap().source.take();
    state(env).filters.get_mut(&build.splitter).unwrap().source = media;
    // Outputs carry the types their stream headers give, as the guest
    // IAsyncReader path's do.
    let path = state(env).filters[&source].source_path.clone();
    filter::file_header(
        env,
        &path,
        Box::new(move |env, header| {
            for (present, major, name) in [
                (info.video.is_some(), MEDIATYPE_VIDEO, "Video"),
                (info.audio.is_some(), MEDIATYPE_AUDIO, "Audio"),
            ] {
                if !present {
                    continue;
                }
                let mt = if major == MEDIATYPE_AUDIO {
                    filter::splitter_audio_type(&info, &header)
                } else {
                    filter::output_type(major, &header)
                };
                if let Err(error) =
                    filter::new_pin(env, build.splitter, OUTPUT, name, major, Some(mt))
                {
                    return build.finish(env, error);
                }
            }
            streams(env, build)
        }),
    )
}

/// Connect the selected streams of a resolved Media Foundation source to
/// the same native decoder and renderers as a file graph.
pub(in crate::dshow) fn media_source(
    env: &mut Env<'_>,
    graph: u32,
    source: filter::Source,
    video: bool,
    audio: bool,
) -> Outcome {
    let build = match Build::new(env, graph, false) {
        Ok(build) => build,
        Err(hr) => {
            if let Some(handle) = source.file_handle {
                host::close(env, handle);
            }
            return Outcome::Return(hr);
        }
    };
    let splitter = build.splitter;
    let info = source.info.clone().unwrap();
    state(env).filters.get_mut(&splitter).unwrap().source = Some(source);
    if video {
        if let Err(hr) = member(
            env,
            graph,
            Role::VideoRenderer,
            evr::CLSID_ENHANCED_VIDEO_RENDERER,
            "Enhanced Video Renderer",
        ) {
            return build.finish(env, hr);
        }
        let mt = filter::output_type(MEDIATYPE_VIDEO, &[]);
        if let Err(hr) = filter::new_pin(env, splitter, OUTPUT, "Video", MEDIATYPE_VIDEO, Some(mt))
        {
            return build.finish(env, hr);
        }
    }
    if audio {
        let mt = filter::splitter_audio_type(&info, &[]);
        if let Err(hr) = filter::new_pin(env, splitter, OUTPUT, "Audio", MEDIATYPE_AUDIO, Some(mt))
        {
            return build.finish(env, hr);
        }
    }
    streams(env, build)
}

/// Both file sources and guest IAsyncReader sources arrive here with the same
/// probed splitter outputs and use identical decoder/renderer negotiation.
fn streams(env: &mut Env<'_>, build: Build) -> Outcome {
    let state = env.ext.get::<State>();
    let outputs: VecDeque<(u32, Iid)> = state.filters[&build.splitter]
        .pins
        .iter()
        .filter_map(|&pin| {
            let p = &state.pins[&pin];
            (p.dir == OUTPUT).then_some((pin, p.major))
        })
        .filter(|&(_, major)| {
            major == MEDIATYPE_VIDEO || (build.target.is_none() && major == MEDIATYPE_AUDIO)
        })
        .collect();
    plug_streams(env, build, outputs, [None; 2])
}

/// A splitter output either rendered by the graph's members or decoded on the
/// host, leaving the decoder's output to render.
#[derive(Clone, Copy)]
enum Stream {
    Rendered(u32),
    Decoded(u32),
}

/// Each output first tries the graph's members, as quartz does before the
/// mapper; a host decoder stands in for the mapper's decoders.
fn plug_streams(
    env: &mut Env<'_>,
    build: Build,
    mut outputs: VecDeque<(u32, Iid)>,
    done: [Option<Stream>; 2],
) -> Outcome {
    let Some((pin, major)) = outputs.pop_front() else {
        return render_streams(env, build, done);
    };
    let slot = usize::from(major == MEDIATYPE_AUDIO);
    let decode = move |env: &mut Env<'_>,
                       mut build: Build,
                       outputs: VecDeque<(u32, Iid)>,
                       mut done: [Option<Stream>; 2]| {
        let (role, clsid, name) = if major == MEDIATYPE_VIDEO {
            (
                Role::VideoDecoder,
                CLSID_MPEG_VIDEO_CODEC,
                "MPEG Video Decoder",
            )
        } else {
            (
                Role::AudioDecoder,
                CLSID_MPEG_AUDIO_CODEC,
                "MPEG Audio Decoder",
            )
        };
        let decoder = match member(env, build.graph, role, clsid, name) {
            Ok(filter) => filter,
            Err(error) => return build.finish(env, error),
        };
        build.added.push(decoder);
        if let Err(error) = connect(env, pin, endpoint(env, decoder, INPUT)) {
            return build.finish(env, error);
        }
        done[slot] = Some(Stream::Decoded(endpoint(env, decoder, OUTPUT)));
        plug_streams(env, build, outputs, done)
    };
    if build.target.is_some() || state(env).graphs[&build.graph].media_session.is_some() {
        return decode(env, build, outputs, done);
    }
    let (graph, existing_only) = (build.graph, build.existing_only);
    super::autoplug::into_members(
        env,
        graph,
        pin,
        existing_only,
        Box::new(move |env, hr| {
            if hr & 0x8000_0000 != 0 {
                return decode(env, build, outputs, done);
            }
            let mut done = done;
            done[slot] = Some(Stream::Rendered(hr));
            plug_streams(env, build, outputs, done)
        }),
    )
}

fn render_streams(env: &mut Env<'_>, build: Build, done: [Option<Stream>; 2]) -> Outcome {
    let graph = build.graph;
    let existing_only = build.existing_only;
    let target = build.target;
    let render = move |env: &mut Env<'_>, stream: Option<Stream>, then: Then| match stream {
        None => then(env, Vec::new()),
        Some(Stream::Rendered(hr)) => then(env, vec![hr]),
        Some(Stream::Decoded(out)) => match target {
            Some(target) => {
                let outcome = filter::connect(env, out, target, 0);
                after(env, outcome, then)
            }
            None => renderer(env, graph, out, existing_only, then),
        },
    };
    let [video, audio] = done;
    render(
        env,
        video,
        Box::new(move |env, results| {
            let video_result = results.first().copied();
            render(
                env,
                audio,
                Box::new(move |env, results| {
                    let audio_result = results.first().copied();
                    let video_ok = video_result == Some(S_OK);
                    let audio_ok = audio_result == Some(S_OK);
                    let failed = video_result.is_some_and(|hr| hr != S_OK)
                        || audio_result.is_some_and(|hr| hr != S_OK);
                    let hr = if failed && (video_ok || audio_ok) {
                        adv_abi::warn_unavailable(
                            env,
                            "IGraphBuilder::Render",
                            "only part of the source's streams could be rendered",
                        );
                        VFW_S_PARTIAL_RENDER
                    } else if failed {
                        video_result
                            .filter(|hr| *hr != S_OK)
                            .or(audio_result)
                            .unwrap_or(VFW_E_CANNOT_RENDER)
                    } else if video_ok || audio_ok {
                        S_OK
                    } else {
                        VFW_E_CANNOT_RENDER
                    };
                    build.finish(env, hr)
                }),
            )
        }),
    )
}

fn available_renderer(env: &mut Env<'_>, graph: u32, role: Role) -> Option<u32> {
    let candidates: Vec<_> = g(env, graph)
        .members
        .iter()
        .filter_map(|m| m.host)
        .collect();
    candidates.into_iter().find(|id| {
        if state(env).filters[id].role != role {
            return false;
        }
        let input = endpoint(env, *id, INPUT);
        state(env).pins[&input].peer == 0
    })
}

fn system_audio(env: &mut Env<'_>, graph: u32, out: u32, existing_only: bool) -> Result<(), u32> {
    if let Some(renderer) = available_renderer(env, graph, Role::AudioRenderer) {
        return connect(env, out, endpoint(env, renderer, INPUT));
    }
    if existing_only {
        return Err(VFW_E_RENDERER_NOT_FOUND);
    }
    let renderer = member(
        env,
        graph,
        Role::AudioRenderer,
        CLSID_DSOUND_RENDER,
        "Audio renderer",
    )?;
    let input = endpoint(env, renderer, INPUT);
    if let Err(error) = connect(env, out, input) {
        let _ = remove_filter(env, graph, renderer);
        return Err(error);
    }
    Ok(())
}

fn renderer(env: &mut Env<'_>, graph: u32, out: u32, existing_only: bool, then: Then) -> Outcome {
    let filters = g(env, graph)
        .members
        .iter()
        .filter(|m| m.host.is_none())
        .map(|m| m.filter)
        .collect();
    let Some(scratch) = alloc(env, 16) else {
        return then(env, vec![E_OUTOFMEMORY]);
    };
    next_filter(
        env,
        Search {
            out,
            filters,
            scratch,
            existing_only,
            then,
        },
    )
}

struct Search {
    out: u32,
    filters: VecDeque<u32>,
    scratch: u32,
    existing_only: bool,
    then: Then,
}
fn next_filter(env: &mut Env<'_>, mut search: Search) -> Outcome {
    let Search {
        out,
        scratch,
        existing_only,
        ..
    } = search;
    let Some(filter) = search.filters.pop_front() else {
        free(env, scratch);
        let owner = state(env).pins[&out].filter;
        let graph = state(env).filters[&owner].graph;
        let hr = if state(env).pins[&out].major == MEDIATYPE_AUDIO {
            system_audio(env, graph, out, existing_only).map_or_else(|hr| hr, |_| S_OK)
        } else {
            system_video(env, graph, out, existing_only)
        };
        return (search.then)(env, vec![hr]);
    };
    let _ = env.cpu.write_u32(scratch, 0);
    guest_call(env, filter, 10, vec![scratch], move |env, hr| {
        let enumerator = env.cpu.read_u32(scratch).unwrap_or(0);
        if hr != S_OK || enumerator == 0 {
            return next_filter(env, search);
        }
        next_pin(env, filter, enumerator, search)
    })
}

fn next_pin(env: &mut Env<'_>, filter: u32, enumerator: u32, search: Search) -> Outcome {
    let Search {
        out,
        scratch,
        existing_only,
        ..
    } = search;
    let _ = env.cpu.write_u32(scratch + 4, 0);
    guest_call(
        env,
        enumerator,
        3,
        vec![1, scratch + 4, scratch + 8],
        move |env, hr| {
            let pin = env.cpu.read_u32(scratch + 4).unwrap_or(0);
            if hr != S_OK || pin == 0 {
                return guest_call(env, enumerator, 2, vec![], move |env, _| {
                    next_filter(env, search)
                });
            }
            guest_call(env, pin, 9, vec![scratch + 8], move |env, hr| {
                if hr != S_OK || env.cpu.read_u32(scratch + 8).unwrap_or(OUTPUT) != INPUT {
                    return guest_call(env, pin, 2, vec![], move |env, _| {
                        next_pin(env, filter, enumerator, search)
                    });
                }
                let _ = env.cpu.write_u32(scratch + 12, 0);
                guest_call(env, pin, 6, vec![scratch + 12], move |env, hr| {
                    let peer = env.cpu.read_u32(scratch + 12).unwrap_or(0);
                    if hr == S_OK && peer != 0 {
                        return guest_call(env, peer, 2, vec![], move |env, _| {
                            guest_call(env, pin, 2, vec![], move |env, _| {
                                next_pin(env, filter, enumerator, search)
                            })
                        });
                    }
                    if hr != VFW_E_NOT_CONNECTED {
                        return guest_call(env, pin, 2, vec![], move |env, _| {
                            next_pin(env, filter, enumerator, search)
                        });
                    }
                    guest_call(env, out, 3, vec![pin, 0], move |env, hr| {
                        if hr != S_OK {
                            return guest_call(env, pin, 2, vec![], move |env, _| {
                                next_pin(env, filter, enumerator, search)
                            });
                        }
                        let owner = state(env).pins[&out].filter;
                        let graph = state(env).filters[&owner].graph;
                        super::autoplug::onward_render(
                            env,
                            graph,
                            out,
                            filter,
                            pin,
                            existing_only,
                            Box::new(move |env, onward_hr| {
                                guest_call(env, pin, 2, vec![], move |env, _| {
                                    if onward_hr & 0x8000_0000 != 0 {
                                        return next_pin(env, filter, enumerator, search);
                                    }
                                    guest_call(env, enumerator, 2, vec![], move |env, _| {
                                        free(env, scratch);
                                        (search.then)(env, vec![onward_hr])
                                    })
                                })
                            }),
                        )
                    })
                })
            })
        },
    )
}

struct VideoRenderer {
    graph: u32,
    filter: u32,
    input: u32,
    created: bool,
}
impl VideoRenderer {
    fn acquire(env: &mut Env<'_>, graph: u32, existing_only: bool) -> Result<Self, u32> {
        let existing = available_renderer(env, graph, Role::VideoRenderer);
        if existing_only && existing.is_none() {
            return Err(VFW_E_RENDERER_NOT_FOUND);
        }
        if env.ext.try_get::<VideoProvider>().is_none() {
            adv_abi::warn_unavailable(
                env,
                "IGraphBuilder::Render",
                "video presentation provider is unavailable",
            );
            return Err(VFW_E_CANNOT_RENDER);
        }
        let filter = match existing {
            Some(id) => id,
            None => member(
                env,
                graph,
                Role::VideoRenderer,
                CLSID_VIDEO_RENDER,
                "Video Renderer",
            )?,
        };
        Ok(Self {
            graph,
            filter,
            input: endpoint(env, filter, INPUT),
            created: existing.is_none(),
        })
    }
    fn finish(self, env: &mut Env<'_>, hr: u32, then: super::autoplug::Hr) -> Outcome {
        if hr & 0x8000_0000 == 0 {
            return then(env, hr);
        }
        // ReceiveConnection can succeed before the output refuses the allocator.
        // Only tear down the whole filter when this attempt created it; a reused
        // multi-input renderer may already have other connected inputs.
        let calls = if self.created {
            filter::disconnect_filter(env, self.filter)
        } else if state(env).pins[&self.input].peer != 0 {
            filter::disconnect_pair(env, self.input)
        } else {
            VecDeque::new()
        };
        chain(
            env,
            calls,
            Vec::new(),
            Box::new(move |env, _| {
                if self.created {
                    let entry = g(env, self.graph);
                    if let Some(index) = entry
                        .members
                        .iter()
                        .position(|m| m.host == Some(self.filter))
                    {
                        entry.leave(index);
                    }
                    state(env).filters.get_mut(&self.filter).unwrap().graph = 0;
                    release(env, self.filter);
                }
                then(env, hr)
            }),
        )
    }
}
pub(super) fn guest_video(
    env: &mut Env<'_>,
    graph: u32,
    out: u32,
    existing_only: bool,
    then: super::autoplug::Hr,
) -> Outcome {
    let renderer = match VideoRenderer::acquire(env, graph, existing_only) {
        Ok(r) => r,
        Err(hr) => return then(env, hr),
    };
    let input = state(env).pins[&renderer.input].faces[0];
    let outcome = filter::connect(env, out, input, 0);
    after(
        env,
        outcome,
        Box::new(move |env, results| renderer.finish(env, results[0], then)),
    )
}
fn system_video(env: &mut Env<'_>, graph: u32, out: u32, existing_only: bool) -> u32 {
    let renderer = match VideoRenderer::acquire(env, graph, existing_only) {
        Ok(r) => r,
        Err(hr) => return hr,
    };
    let hr = connect(env, out, renderer.input).map_or_else(|hr| hr, |_| S_OK);
    match renderer.finish(env, hr, Box::new(|_, hr| Outcome::Return(hr))) {
        Outcome::Return(hr) => hr,
        _ => unreachable!("host video connections are synchronous"),
    }
}
#[cfg(test)]
mod guest_tests;
#[cfg(test)]
mod tests;
