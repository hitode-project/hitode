//! Authored guest COM protocol: reject an allocator on the first input, then
//! accept the second. This exercises failed negotiation and reference rollback.
use super::*;
use crate::dshow::graph::source::tests::finish;
use crate::dshow::tests::{activate, env};
use adv_cpu::JitCpu;
use adv_cpu::backend::Guest;
use adv_machine::{Clock, Conv, Machine};
use std::collections::BTreeMap;

const E_FAIL: u32 = 0x8000_4005;
const DATA: u32 = 0x500000;
const STACK: u32 = 0x600000;
const FILTER: u32 = DATA + 0x800;
const REJECTING_FILTER: u32 = DATA + 0x840;
const REJECTING_PIN: u32 = DATA + 0x850;
const ENUM: u32 = DATA + 0x810;
const PINS: [u32; 2] = [DATA + 0x820, DATA + 0x830];

#[derive(Default)]
struct Renderer {
    refs: BTreeMap<u32, u32>,
    cursors: BTreeMap<u32, (usize, bool)>,
    connected: BTreeMap<u32, u32>,
    reject_all: bool,
    rejected: u32,
    audio: bool,
    disconnected: u32,
    grabber: bool,
    fail_enum: bool,
    fail_next: bool,
    fail_pin_info: bool,
    fail_connected: bool,
    fail_types: bool,
    fail_allocator: bool,
    negotiated: Option<MediaType>,
    video_attempts: u32,
    guest_attempts: u32,
}

fn callback(env: &mut Env<'_>) -> Outcome {
    let op = env.sys.thunks.get(env.thunk).f.data;
    let pointer = env.arg(0);
    let this = if PINS.iter().any(|pin| pointer == pin + 0x200) {
        pointer - 0x200
    } else {
        pointer
    };
    let r = |hr| Outcome::Return(hr);
    match op {
        0 => {
            let output = env.arg(2);
            assert_eq!(read_guid(env, env.arg(1)).unwrap(), IID_IMEMINPUTPIN);
            *env.ext.get_mut::<Renderer>().refs.entry(this).or_default() += 1;
            env.cpu.write_u32(output, this + 0x200).unwrap();
            r(S_OK)
        }
        1 => {
            let refs = env.ext.get_mut::<Renderer>().refs.entry(this).or_default();
            *refs += 1;
            r(*refs)
        }
        2 => {
            let refs = env.ext.get_mut::<Renderer>().refs.get_mut(&this).unwrap();
            assert!(*refs > 0);
            *refs -= 1;
            r(*refs)
        }
        3 => {
            // EnumPins
            let output = env.arg(1);
            let fake = env.ext.get_mut::<Renderer>();
            if fake.fail_enum && !fake.connected.is_empty() {
                return r(E_FAIL);
            }
            // Onward rendering enumerates the same filter while the outer
            // search still owns its enumerator. Give each its own cursor.
            let id = if fake.refs[&ENUM] == 0 {
                ENUM
            } else {
                DATA + 0x860
            };
            assert_eq!(fake.refs.get(&id).copied().unwrap_or(0), 0);
            fake.cursors.insert(id, (0, this == REJECTING_FILTER));
            fake.refs.insert(id, 1);
            env.cpu.write_u32(id, DATA + 0xa00).unwrap();
            env.cpu.write_u32(output, id).unwrap();
            r(S_OK)
        }
        4 => {
            // Next(1)
            assert_eq!(env.arg(1), 1);
            let (output, fetched) = (env.arg(2), env.arg(3));
            let fake = env.ext.get_mut::<Renderer>();
            let (next, rejecting) = fake.cursors.get_mut(&this).unwrap();
            if fake.fail_next && !fake.connected.is_empty() && *next == 1 {
                return r(E_FAIL);
            }
            let pin = if *rejecting {
                (*next == 0).then_some(REJECTING_PIN)
            } else {
                PINS.get(*next).copied()
            };
            *next += 1;
            if let Some(pin) = pin {
                *fake.refs.entry(pin).or_default() += 1;
            }
            env.cpu.write_u32(output, pin.unwrap_or(0)).unwrap();
            // Next(1, ...) allows the caller to omit the fetched count.
            if fetched != 0 {
                env.cpu
                    .write_u32(fetched, u32::from(pin.is_some()))
                    .unwrap();
            }
            r(if pin.is_some() { S_OK } else { S_FALSE })
        }
        5 => {
            let dir = if env.ext.get::<Renderer>().grabber && this == PINS[0] {
                OUTPUT
            } else {
                INPUT
            };
            env.cpu.write_u32(env.arg(1), dir).unwrap();
            r(S_OK)
        }
        6 => {
            let fake = env.ext.get::<Renderer>();
            if fake.fail_connected && this == PINS[0] {
                return r(E_FAIL);
            }
            if let Some(&peer) = fake.connected.get(&this) {
                env.cpu.write_u32(env.arg(1), peer).unwrap();
                return guest_call(env, peer, 1, vec![], |_, _| Outcome::Return(S_OK));
            }
            env.cpu.write_u32(env.arg(1), 0).unwrap();
            r(VFW_E_NOT_CONNECTED)
        }
        7 => {
            let mt = MediaType::read(env, env.arg(2)).unwrap();
            let fake = env.ext.get::<Renderer>();
            if fake.audio {
                assert_eq!(mt.major, MEDIATYPE_AUDIO);
                assert_eq!(mt.sub, MEDIASUBTYPE_PCM);
                assert_eq!(mt.sample_size, 4);
            } else if fake.grabber {
                if mt.major != MEDIATYPE_VIDEO || mt.sub != MEDIASUBTYPE_UYVY {
                    return r(E_FAIL);
                }
                assert_eq!(mt.video_geometry(), Some((4, 2, 16)));
            } else {
                assert_eq!(mt.major, MEDIATYPE_VIDEO);
                assert_eq!(mt.sub, MEDIASUBTYPE_RGB32);
                assert_eq!(mt.video_geometry(), Some((3, 2, 32)));
            }
            let output = env.arg(1);
            let fake = env.ext.get_mut::<Renderer>();
            if fake.grabber {
                fake.negotiated = Some(mt);
            }
            fake.connected.insert(this, output);
            r(S_OK)
        }
        8 => {
            let fake = env.ext.get_mut::<Renderer>();
            fake.connected.remove(&this);
            fake.disconnected += 1;
            r(S_OK)
        }
        9 => {
            // NotifyAllocator: an actual common allocator was offered.
            assert!(matches!(payload(env, env.arg(1)), Some(Obj::Allocator)));
            let fake = env.ext.get_mut::<Renderer>();
            if this == PINS[0] || fake.reject_all {
                fake.rejected += 1;
                r(0x8000_4005)
            } else {
                r(S_OK)
            }
        }
        10 => r(S_OK), // JoinFilterGraph
        11 => {
            // QueryPinInfo
            let fake = env.ext.get::<Renderer>();
            if fake.fail_pin_info && this == PINS[0] {
                return r(E_FAIL);
            }
            let info = env.arg(1);
            let dir = if fake.grabber && this == PINS[0] {
                OUTPUT
            } else {
                INPUT
            };
            env.cpu.write_u32(info + 4, dir).unwrap();
            r(S_OK)
        }
        12 => {
            // SampleGrabber output Connect
            let input = env.arg(1);
            let Some(pin) = filter::host_pin(env, input) else {
                if input == REJECTING_PIN {
                    env.ext.get_mut::<Renderer>().guest_attempts += 1;
                }
                return r(E_FAIL);
            };
            let owner = state(env).pins[&pin].filter;
            if state(env).filters[&owner].role != Role::VideoRenderer {
                return r(E_FAIL);
            }
            let fake = env.ext.get_mut::<Renderer>();
            fake.video_attempts += 1;
            let fail = fake.fail_allocator;
            let mt = fake
                .negotiated
                .clone()
                .unwrap_or_else(|| MediaType::video_uyvy(4, 2, 333333));
            mt.write(env, DATA).unwrap();
            guest_call(env, input, 4, vec![this, DATA], move |env, hr| {
                let format = env.cpu.read_u32(DATA + 68).unwrap();
                adv_os::com::task_free(env, format);
                assert_eq!(hr, S_OK);
                Outcome::Return(if fail { E_FAIL } else { S_OK })
            })
        }
        13 => {
            // EnumMediaTypes
            let fake = env.ext.get::<Renderer>();
            if fake.fail_types {
                return r(E_FAIL);
            }
            let mt = if fake.audio {
                MediaType::audio_pcm(48000, 2)
            } else {
                fake.negotiated
                    .clone()
                    .unwrap_or_else(|| MediaType::video_uyvy(4, 2, 333333))
            };
            let faces = crate::dshow::create(
                env,
                &[Face::EnumMediaTypes],
                Obj::EnumTypes {
                    types: vec![mt],
                    position: 0,
                },
            )
            .unwrap();
            env.cpu.write_u32(env.arg(1), faces[0]).unwrap();
            r(S_OK)
        }
        _ => unreachable!(),
    }
}

fn fixture(reject_all: bool) -> (Machine<JitCpu>, u32, u32) {
    let mut registry = Registry::default();
    crate::test_support::register(&mut registry);
    register(&mut registry);
    for (op, argc) in [
        (0, 3),
        (1, 1),
        (2, 1),
        (3, 2),
        (4, 4),
        (5, 2),
        (6, 2),
        (7, 3),
        (8, 1),
        (9, 3),
        (10, 3),
        (11, 2),
        (12, 3),
        (13, 2),
    ] {
        registry.add_with_data(
            "authored-renderer.dll",
            &format!("method{op}"),
            Conv::Stdcall { argc },
            callback,
            op,
        );
    }
    let mut m = Machine::new(
        JitCpu::new(adv_machine::layout::PARK_ADDR, true).unwrap(),
        registry,
        Clock::virtual_time(),
    )
    .unwrap();
    crate::test_support::install(&mut m);
    install(&mut m);
    m.cpu.map(DATA, 4096, Prot::RW).unwrap();
    m.cpu.map(STACK, 4096, Prot::RW).unwrap();
    m.ext.insert(Renderer {
        reject_all,
        refs: [(FILTER, 1), (ENUM, 0), (PINS[0], 1), (PINS[1], 1)].into(),
        ..Renderer::default()
    });
    let mut methods = BTreeMap::new();
    for op in 0..=13 {
        methods.insert(
            op,
            m.resolve_import("authored-renderer.dll", &format!("method{op}"))
                .unwrap(),
        );
    }
    for (object, table, slots) in [
        (
            FILTER,
            DATA + 0x900,
            vec![(1, 1), (2, 2), (10, 3), (13, 10)],
        ),
        (ENUM, DATA + 0xa00, vec![(1, 1), (2, 2), (3, 4)]),
        (
            PINS[0],
            DATA + 0xb00,
            vec![
                (0, 0),
                (1, 1),
                (2, 2),
                (4, 7),
                (5, 8),
                (6, 6),
                (8, 11),
                (9, 5),
                (3, 12),
                (12, 13),
            ],
        ),
        (
            PINS[1],
            DATA + 0xc00,
            vec![
                (0, 0),
                (1, 1),
                (2, 2),
                (4, 7),
                (5, 8),
                (6, 6),
                (8, 11),
                (9, 5),
                (3, 12),
                (12, 13),
            ],
        ),
    ] {
        m.cpu.write_u32(object, table).unwrap();
        for (slot, op) in slots {
            m.cpu.write_u32(table + slot * 4, methods[&op]).unwrap();
        }
    }
    // IMemInputPin and IPin have different slot 4 methods. Query returns a
    // separate face sharing the authored renderer's reference identity.
    // Use host callbacks for the two mem faces below.
    for pin in PINS {
        let table = m.cpu.read_u32(pin).unwrap();
        let mem = pin + 0x200;
        m.cpu.write_u32(mem, table + 0x300).unwrap();
        for (slot, op) in [(1, 1), (2, 2), (4, 9)] {
            m.cpu
                .write_u32(table + 0x300 + slot * 4, methods[&op])
                .unwrap();
        }
    }
    let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IGRAPHBUILDER);
    m.cpu.set_reg(adv_cpu::backend::Reg::Esp, STACK);
    for (i, value) in [graph, FILTER, 0].into_iter().enumerate() {
        m.cpu.write_u32(STACK + 4 + i as u32 * 4, value).unwrap();
    }
    let outcome = super::super::add_filter(&mut env(&mut m), graph, FILTER, 0);
    assert_eq!(finish(&mut m, outcome), S_OK);
    let splitter = member(
        &mut env(&mut m),
        graph,
        Role::Splitter,
        CLSID_MPEG1_SPLITTER,
        "Authored source",
    )
    .unwrap();
    m.ext
        .get_mut::<State>()
        .filters
        .get_mut(&splitter)
        .unwrap()
        .source = Some(filter::Source {
        file_handle: None,
        decoder: None,
        duration_us: 1_000_000,
        info: Some(adv_device::media::StreamInfo {
            container: "authored".into(),
            duration_us: 1_000_000,
            audio: None,
            video: Some(adv_device::media::VideoInfo {
                codec: "authored".into(),
                width: 3,
                height: 2,
                frame_rate: (30, 1),
            }),
        }),
    });
    let output = filter::new_pin(
        &mut env(&mut m),
        splitter,
        OUTPUT,
        "Video",
        MEDIATYPE_VIDEO,
        Some(MediaType {
            major: MEDIATYPE_VIDEO,
            sub: MEDIASUBTYPE_MPEG1PAYLOAD,
            fixed_size: false,
            temporal: true,
            sample_size: 0,
            format_type: GUID_NULL,
            format: Vec::new(),
        }),
    )
    .unwrap();
    let decoder = member(
        &mut env(&mut m),
        graph,
        Role::VideoDecoder,
        CLSID_MPEG_VIDEO_CODEC,
        "Authored decoder",
    )
    .unwrap();
    let input = endpoint(&env(&mut m), decoder, INPUT);
    connect(&mut env(&mut m), output, input).unwrap();
    let out = endpoint(&env(&mut m), decoder, OUTPUT);
    (m, graph, out)
}

#[test]
// spec: MEDIA-GRAPH-3
fn video_render_retries_after_allocator_refusal_and_leaves_only_the_accepted_connection() {
    let (mut m, graph, out) = fixture(false);
    let outcome = pin(&mut env(&mut m), graph, out);
    assert_eq!(finish(&mut m, outcome), S_OK);
    let fake = m.ext.get::<Renderer>();
    assert_eq!(fake.rejected, 1);
    assert_eq!(fake.disconnected, 1);
    assert_eq!(fake.refs[&PINS[0]], 1);
    assert_eq!(fake.refs[&ENUM], 0);
    assert_eq!(fake.connected.len(), 1);
    assert_eq!(fake.connected[&PINS[1]], out);
    assert_eq!(m.ext.get::<State>().pins[&out].peer, PINS[1]);
}

#[test]
fn video_render_refusal_is_failure_and_retires_every_failed_connection() {
    let (mut m, graph, out) = fixture(true);
    let outcome = pin(&mut env(&mut m), graph, out);
    assert_eq!(finish(&mut m, outcome), VFW_E_CANNOT_RENDER);
    let fake = m.ext.get::<Renderer>();
    assert_eq!(fake.rejected, 2);
    assert_eq!(fake.disconnected, 2);
    assert!(fake.connected.is_empty());
    for pointer in PINS {
        assert_eq!(fake.refs[&pointer], 1);
    }
    assert_eq!(fake.refs[&ENUM], 0);
    let output = &m.ext.get::<State>().pins[&out];
    assert_eq!(output.peer, 0);
    assert_eq!(output.mem, 0);
    assert_eq!(output.allocator, 0);
}

#[test]
// spec: MEDIA-GRAPH-3, MEDIA-GRAPH-5
fn render_ex_connects_an_existing_guest_audio_renderer() {
    let (mut m, graph, out) = fixture(false);
    m.ext.get_mut::<Renderer>().audio = true;
    let state = m.ext.get_mut::<State>();
    let decoder = state.pins[&out].filter;
    state.filters.get_mut(&decoder).unwrap().role = Role::AudioDecoder;
    for pin in state.pins.values_mut() {
        if pin.major == MEDIATYPE_VIDEO {
            pin.major = MEDIATYPE_AUDIO;
            if let Some(mt) = &mut pin.mt {
                mt.major = MEDIATYPE_AUDIO;
            }
        }
    }
    let source = state
        .filters
        .values_mut()
        .find_map(|f| f.source.as_mut())
        .unwrap();
    let info = source.info.as_mut().unwrap();
    info.video = None;
    info.audio = Some(adv_device::media::AudioInfo {
        codec: "authored".into(),
        sample_rate: 44100,
        channels: 2,
        mpeg_header: None,
    });
    let members = state.graphs[&graph].members.len();
    let outcome = extended(&mut env(&mut m), graph, out, 1, 0);
    assert_eq!(finish(&mut m, outcome), S_OK);
    let state = m.ext.get::<State>();
    assert_eq!(state.graphs[&graph].members.len(), members);
    assert_eq!(state.pins[&out].peer, PINS[1]);
    let allocator = state.pins[&out].allocator;
    let sample = state.allocators[&allocator].free[0];
    // A PCM block needs more room than the four-byte PCM frame size.
    assert_eq!(
        crate::dshow::tests::method(&mut m, "IMediaSample::GetSize", &[sample]),
        44100 * 4
    );
}

fn grabber() -> (Machine<JitCpu>, u32, u32) {
    let (mut m, graph, out) = fixture(false);
    m.ext.get_mut::<Renderer>().grabber = true;
    let source = m
        .ext
        .get_mut::<State>()
        .filters
        .values_mut()
        .find_map(|f| f.source.as_mut())
        .unwrap();
    source.info.as_mut().unwrap().video.as_mut().unwrap().width = 4;
    crate::dshow::video::set_video_provider(
        &mut m.ext,
        VideoProvider {
            window: |_, _, _| None,
            update: |_, _, _, _| Ok(1),
            completed: |_, _| None,
        },
    );
    (m, graph, out)
}

// spec: MEDIA-GRAPH-3, MEDIA-GRAPH-16
#[test]
fn render_continues_from_sample_grabber_to_host_video() {
    let (mut m, graph, out) = grabber();
    for (object, template) in [(REJECTING_FILTER, FILTER), (REJECTING_PIN, PINS[1])] {
        let table = m.cpu.read_u32(template).unwrap();
        m.cpu.write_u32(object, table).unwrap();
        m.ext.get_mut::<Renderer>().refs.insert(object, 1);
    }
    let add = super::super::add_filter(&mut env(&mut m), graph, REJECTING_FILTER, 0);
    assert_eq!(finish(&mut m, add), S_OK);
    let result = pin(&mut env(&mut m), graph, out);
    assert_eq!(finish(&mut m, result), S_OK);
    let fake = m.ext.get::<Renderer>();
    assert!(fake.guest_attempts > 0);
    assert_eq!(fake.video_attempts, 1);
    let negotiated = fake.negotiated.as_ref().expect("UYVY negotiated");
    assert_eq!(negotiated.sub, MEDIASUBTYPE_UYVY);
    assert_eq!(negotiated.video_geometry(), Some((4, 2, 16)));
    let state = m.ext.get::<State>();
    assert_eq!(state.pins[&out].peer, PINS[1]);
    assert_eq!(
        state.pins[&out].mt.as_ref().map(|mt| mt.sub),
        Some(MEDIASUBTYPE_UYVY)
    );
    let renderer_pin = state
        .pins
        .values()
        .find(|p| p.peer == PINS[0] && state.filters[&p.filter].role == Role::VideoRenderer)
        .expect("downstream video renderer connected");
    assert_eq!(
        renderer_pin
            .mt
            .as_ref()
            .map(|mt| (mt.sub, mt.video_geometry())),
        Some((MEDIASUBTYPE_UYVY, Some((4, 2, 16))))
    );
}

// spec: MEDIA-GRAPH-3, MEDIA-GRAPH-6
#[test]
fn onward_enumeration_failure_releases_partial_results_and_disconnects() {
    for next in [false, true] {
        let (mut m, graph, out) = fixture(false);
        let fake = m.ext.get_mut::<Renderer>();
        fake.fail_enum = !next;
        fake.fail_next = next;
        let result = pin(&mut env(&mut m), graph, out);
        assert_eq!(finish(&mut m, result), VFW_E_CANNOT_RENDER);
        let fake = m.ext.get::<Renderer>();
        assert!(fake.connected.is_empty());
        assert!(fake.cursors.keys().all(|id| fake.refs[id] == 0));
        for p in PINS {
            assert_eq!(fake.refs[&p], 1);
        }
        assert_eq!(m.ext.get::<State>().pins[&out].peer, 0);
    }
}

// spec: MEDIA-GRAPH-3, MEDIA-GRAPH-5, MEDIA-GRAPH-6
#[test]
fn allocator_failure_after_receive_connection_restores_new_and_existing_renderer() {
    for existing in [false, true] {
        let (mut m, graph, _) = grabber();
        m.ext.get_mut::<Renderer>().fail_allocator = true;
        let input = existing.then(|| {
            VideoRenderer::acquire(&mut env(&mut m), graph, false)
                .unwrap()
                .input
        });
        let members = m.ext.get::<State>().graphs[&graph].members.len();
        let result = guest_video(
            &mut env(&mut m),
            graph,
            PINS[0],
            existing,
            Box::new(|_, hr| Outcome::Return(hr)),
        );
        assert_eq!(finish(&mut m, result), E_FAIL);
        let fake = m.ext.get::<Renderer>();
        assert_eq!(fake.refs[&PINS[0]], 1);
        assert_eq!(fake.disconnected, 1);
        let state = m.ext.get::<State>();
        assert_eq!(state.graphs[&graph].members.len(), members);
        if let Some(input) = input {
            assert_eq!(state.pins[&input].peer, 0);
        }
    }
}

// spec: MEDIA-GRAPH-3, MEDIA-GRAPH-5, MEDIA-GRAPH-16
#[test]
fn video_fallback_requires_advertised_video_and_permission_to_create() {
    for (audio, fail_types, existing, expected) in [
        (true, false, false, VFW_E_CANNOT_RENDER),
        (false, true, false, E_FAIL),
        (false, false, true, VFW_E_RENDERER_NOT_FOUND),
    ] {
        let (mut m, graph, _) = grabber();
        let fake = m.ext.get_mut::<Renderer>();
        fake.audio = audio;
        fake.fail_types = fail_types;
        let members = m.ext.get::<State>().graphs[&graph].members.len();
        let result = super::super::autoplug::render(&mut env(&mut m), graph, PINS[0], existing);
        assert_eq!(finish(&mut m, result), expected);
        assert_eq!(m.ext.get::<Renderer>().video_attempts, 0);
        assert_eq!(m.ext.get::<State>().graphs[&graph].members.len(), members);
    }
}

// spec: MEDIA-GRAPH-3, MEDIA-STREAM-1
#[test]
fn connected_video_output_lists_negotiated_type_first() {
    let (mut m, graph, out) = grabber();
    let render = pin(&mut env(&mut m), graph, out);
    assert_eq!(finish(&mut m, render), S_OK);
    let face = m.ext.get::<State>().pins[&out].faces[0];
    let result = guest_call(&mut env(&mut m), face, 12, vec![DATA], |_, hr| {
        Outcome::Return(hr)
    });
    assert_eq!(finish(&mut m, result), S_OK);
    let enumerator = m.cpu.read_u32(DATA).unwrap();
    let context = env(&mut m);
    let Some(Obj::EnumTypes { types, .. }) = payload(&context, enumerator) else {
        panic!()
    };
    assert_eq!(types[0].sub, MEDIASUBTYPE_UYVY);
    assert_eq!(types[0].video_geometry(), Some((4, 2, 16)));
    assert_eq!(types[1].sub, MEDIASUBTYPE_RGB32);
}

// spec: MEDIA-GRAPH-3, MEDIA-GRAPH-6
#[test]
fn onward_pin_info_or_connected_failure_rolls_back_and_fails() {
    for (fail_pin_info, fail_connected) in [(true, false), (false, true)] {
        let (mut m, graph, out) = fixture(false);
        let source = m
            .ext
            .get_mut::<State>()
            .filters
            .values_mut()
            .find_map(|f| f.source.as_mut())
            .unwrap();
        source.info.as_mut().unwrap().video.as_mut().unwrap().width = 4;
        let fake = m.ext.get_mut::<Renderer>();
        fake.grabber = true;
        fake.fail_pin_info = fail_pin_info;
        fake.fail_connected = fail_connected;
        let result = pin(&mut env(&mut m), graph, out);
        assert_eq!(finish(&mut m, result), VFW_E_CANNOT_RENDER);
        let fake = m.ext.get::<Renderer>();
        assert!(fake.connected.is_empty());
        assert_eq!(fake.video_attempts, 0);
        for p in PINS {
            assert_eq!(fake.refs[&p], 1);
        }
        let state = m.ext.get::<State>();
        assert_eq!(state.pins[&out].peer, 0);
        assert!(
            state
                .filters
                .values()
                .all(|f| f.role != Role::VideoRenderer)
        );
    }
}

fn add_two_input_vmr(m: &mut Machine<JitCpu>, graph: u32) -> (u32, [u32; 2]) {
    let vmr = activate(
        m,
        crate::dshow::vmr::CLSID_VIDEO_MIXING_RENDERER,
        IID_IBASEFILTER,
    );
    m.cpu
        .write(DATA, &crate::dshow::vmr::IID_IVMRFILTERCONFIG)
        .unwrap();
    assert_eq!(
        crate::dshow::tests::method(m, "IBaseFilter::QueryInterface", &[vmr, DATA, DATA + 16]),
        S_OK
    );
    let config = m.cpu.read_u32(DATA + 16).unwrap();
    assert_eq!(
        crate::dshow::tests::method(m, "IVMRFilterConfig::SetNumberOfStreams", &[config, 2]),
        S_OK
    );
    let add = super::super::add_filter(&mut env(m), graph, vmr, 0);
    assert_eq!(finish(m, add), S_OK);
    let pins = &m.ext.get::<State>().filters[&vmr].pins;
    assert_eq!(pins.len(), 2);
    (vmr, [pins[0], pins[1]])
}

// spec: MEDIA-GRAPH-4, MEDIA-GRAPH-6
#[test]
fn reused_multi_input_vmr_failure_preserves_existing_connections() {
    // Case 1: Input1 connected to host decoder; guest attempt on Input0 fails allocator.
    {
        let (mut m, graph, out) = grabber();
        let (vmr, [input0, input1]) = add_two_input_vmr(&mut m, graph);
        connect(&mut env(&mut m), out, input1).unwrap();
        let v = m
            .ext
            .get_mut::<State>()
            .filters
            .get_mut(&vmr)
            .unwrap()
            .vmr
            .as_mut()
            .unwrap();
        v.mode = 4; // VMRMode_Renderless
        v.surfaces.push(DATA + 0x700);
        m.ext.get_mut::<Renderer>().fail_allocator = true;
        let result = guest_video(
            &mut env(&mut m),
            graph,
            PINS[0],
            true,
            Box::new(|_, hr| Outcome::Return(hr)),
        );
        assert_eq!(finish(&mut m, result), E_FAIL);
        let state = m.ext.get::<State>();
        assert_eq!(state.pins[&input0].peer, 0);
        assert_eq!(state.pins[&input1].peer, out);
        assert_eq!(
            state.filters[&vmr].vmr.as_ref().unwrap().surfaces,
            [DATA + 0x700]
        );
        assert_eq!(state.pins[&out].peer, input1);
        let fake = m.ext.get::<Renderer>();
        assert_eq!(fake.refs[&PINS[0]], 1);
        assert_eq!(fake.disconnected, 1);
    }

    // Case 2: Input1 connected to guest output; host system_video on Input0 fails synchronously.
    {
        let (mut m, graph, _) = grabber();
        let (_, [input0, input1]) = add_two_input_vmr(&mut m, graph);
        let input1_face = m.ext.get::<State>().pins[&input1].faces[0];
        let conn = filter::connect(&mut env(&mut m), PINS[0], input1_face, 0);
        assert_eq!(finish(&mut m, conn), S_OK);
        // A decoder without an upstream connection has no formats to offer.
        let decoder = member(
            &mut env(&mut m),
            graph,
            Role::VideoDecoder,
            CLSID_MPEG_VIDEO_CODEC,
            "Unconnected decoder",
        )
        .unwrap();
        let out = endpoint(&env(&mut m), decoder, OUTPUT);
        let result = pin(&mut env(&mut m), graph, out);
        let hr = finish(&mut m, result);
        assert_ne!(hr & 0x8000_0000, 0);
        let state = m.ext.get::<State>();
        assert_eq!(state.pins[&input0].peer, 0);
        assert_eq!(state.pins[&input1].peer, PINS[0]);
    }
}
