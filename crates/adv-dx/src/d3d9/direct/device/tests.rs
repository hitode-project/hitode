//! Calls run on decoded values alone, with no CPU, guest memory or entry ABI.
use super::*;

const DEVICE: u32 = 0x1000;

fn shared() -> Shared {
    let mut hot = HotDevice::new(fixed::CachedFixed::new(Dialect::D3D9, 64, 48));
    hot.target_size = Some((64, 48));
    let mut shared = SharedD3D9::default();
    shared.register_device(DEVICE, Rc::new(RefCell::new(hot)));
    RefCell::new(shared)
}

fn with<R>(shared: &Shared, f: impl FnOnce(&mut HotDevice) -> R) -> R {
    f(&mut shared.borrow().device(DEVICE).unwrap().borrow_mut())
}

fn versions(shared: &Shared) -> [u64; 15] {
    with(shared, |hot| hot.versions)
}

const FLOATS: Bank = Bank {
    stage: Stage::Pixel,
    kind: ConstantKind::Float,
};

fn viewport() -> D3DVIEWPORT9 {
    D3DVIEWPORT9 {
        X: 1,
        Y: 2,
        Width: 30,
        Height: 20,
        MinZ: 0.0,
        MaxZ: 0.5,
    }
}

fn scissor() -> RECT {
    RECT {
        left: 1,
        top: 2,
        right: 9,
        bottom: 8,
    }
}

fn matrix() -> [f32; 16] {
    std::array::from_fn(|i| i as f32)
}

/// Every setter that a new value changes, with the state class it touches.
type Setter = (usize, fn(&Shared, u32) -> Call);
const SETTERS: [Setter; 10] = [
    (0, |s, d| set_render(s, d, Dialect::D3D9, 22, 1)),
    (1, |s, d| set_stage(s, d, Dialect::D3D9, [0, 1, 2])),
    (2, |s, d| set_sampler(s, d, [0, 5, 2])),
    (3, |s, d| set_viewport(s, d, viewport())),
    (4, |s, d| set_scissor(s, d, scissor())),
    (5, |s, d| {
        let slot = crate::fixed::Transform::World;
        apply_transform(s, d, MatrixOp::Set, slot, matrix())
    }),
    (6, |s, d| set_clip_plane(s, d, 2, [1.0, 2.0, 3.0, 4.0])),
    (7, |s, d| set_fvf(s, d, 0x44)),
    (10, |s, d| set_stream_source_freq(s, d, 1, 0x8000_0001)),
    (14, |s, d| set_constants(s, d, FLOATS, 3..4, &[0x3f; 16])),
];

// spec: GFX-REC-1
#[test]
fn setters_touch_their_class_once_and_repeats_change_nothing() {
    for (class, setter) in SETTERS {
        let shared = shared();
        assert_eq!(setter(&shared, DEVICE), Ok(Done::ok(true)), "{class}");
        let mut expected = [0; 15];
        expected[class] = 1;
        assert_eq!(versions(&shared), expected, "{class}");
        assert_eq!(setter(&shared, DEVICE), Ok(Done::ok(false)), "{class}");
        assert_eq!(versions(&shared), expected, "{class}");
    }
}

// spec: A64-CALL-6
#[test]
fn recording_and_unknown_devices_leave_setters_to_the_full_handler() {
    for (class, setter) in SETTERS {
        let shared = shared();
        assert_eq!(setter(&shared, DEVICE + 4), Err(Stop::Guest), "{class}");
        with(&shared, |hot| hot.recording = true);
        assert_eq!(setter(&shared, DEVICE), Err(Stop::Guest), "{class}");
        assert_eq!(versions(&shared), [0; 15], "{class}");
    }
}

#[test]
fn getters_return_what_setters_stored() {
    let shared = shared();
    for (_, setter) in SETTERS {
        setter(&shared, DEVICE).unwrap();
    }
    assert_eq!(get_render(&shared, DEVICE, 22), Ok(Some(1)));
    let stage = |stage| get_stage(&shared, DEVICE, Dialect::D3D9, stage, 1);
    assert_eq!((stage(0), stage(8)), (Ok(Some(2)), Ok(None)));
    let sampler = |sampler| get_sampler(&shared, DEVICE, sampler, 5);
    assert_eq!((sampler(0), sampler(16)), (Ok(Some(2)), Ok(None)));
    assert_eq!(get_fvf(&shared, DEVICE), Ok(0x44));
    assert_eq!(get_viewport(&shared, DEVICE), Ok(viewport()));
    assert_eq!(get_scissor(&shared, DEVICE), Ok(scissor()));
    let world = crate::fixed::Transform::World;
    assert_eq!(get_transform(&shared, DEVICE, world), Ok(matrix()));
    let plane = |index| get_clip_plane(&shared, DEVICE, index);
    assert_eq!(plane(2), Ok(Some([1.0, 2.0, 3.0, 4.0])));
    assert_eq!(plane(6), Ok(None));
    let frequency = |stream| get_stream_source_freq(&shared, DEVICE, stream);
    assert_eq!(frequency(1), Ok(Some(0x8000_0001)));
    assert_eq!(frequency(16), Ok(None));
    let mut constants = [0; 32];
    get_constants(&shared, DEVICE, FLOATS, 2..4, &mut constants).unwrap();
    assert_eq!(constants[..16], [0; 16]);
    assert_eq!(constants[16..], [0x3f; 16]);
}

// spec: GFX-REC-6
#[test]
fn unknown_transforms_reach_the_full_handler_once_per_operation() {
    let shared = shared();
    for op in [MatrixOp::Set, MatrixOp::Multiply] {
        let refuse = || reject_transform(&shared, DEVICE, op, 1);
        assert_eq!(refuse(), Err(Stop::Guest));
        assert_eq!(refuse(), Ok(Done::unchanged(UNAVAILABLE)));
    }
    assert!(finite(&matrix()));
    assert!(!finite(&[0.0, f32::NAN]) && !finite(&[f32::INFINITY]));
}

#[test]
fn ranges_are_judged_before_an_entry_reads_guest_memory() {
    let shared = shared();
    let span = |start, count, write| constant_span(&shared, DEVICE, FLOATS, start, count, write);
    assert_eq!(
        span(220, 4, true),
        Ok(ControlFlow::Continue((220..224, 64)))
    );
    assert_eq!(span(220, 5, true), Ok(ControlFlow::Break(INVALID)));
    assert_eq!(span(u32::MAX, 2, false), Ok(ControlFlow::Break(INVALID)));
    assert_eq!(span(224, 0, true), Ok(ControlFlow::Break(0)));
    assert_eq!(accepts_clip_plane(&shared, DEVICE, 5), Ok(true));
    assert_eq!(accepts_clip_plane(&shared, DEVICE, 6), Ok(false));
    with(&shared, |hot| hot.recording = true);
    // Recording sends writes to the full handler; reads and refusals finish.
    assert_eq!(span(0, 1, true), Err(Stop::Guest));
    assert_eq!(span(0, 1, false), Ok(ControlFlow::Continue((0..1, 16))));
    assert_eq!(span(220, 5, true), Ok(ControlFlow::Break(INVALID)));
    assert_eq!(accepts_clip_plane(&shared, DEVICE, 5), Err(Stop::Guest));
    assert_eq!(accepts_clip_plane(&shared, DEVICE, 6), Ok(false));
}

#[test]
fn only_current_bindings_complete_without_the_full_handler() {
    let shared = shared();
    with(&shared, |hot| {
        hot.stream_ptrs[1] = 0x2000;
        hot.stream_lens[1] = 256;
        hot.indices_ptr = 0x3000;
        hot.buffers.base_vertex = 7;
        hot.declaration_ptr = 0x4000;
    });
    let stream = |source| set_stream_source(&shared, DEVICE, source);
    assert_eq!(stream([1, 0x2000, 32, 16]), Ok(Done::ok(true)));
    assert_eq!(stream([1, 0x2000, 32, 16]), Ok(Done::ok(false)));
    assert_eq!(stream([1, 0x2004, 32, 16]), Err(Stop::Guest));
    for refused in [[1, 0x2000, 257, 16], [1, 0x2000, 0, 2049], [16, 0, 0, 0]] {
        assert_eq!(stream(refused), Ok(Done::unchanged(INVALID)));
    }
    let indices = |pointer, base| set_indices(&shared, DEVICE, pointer, base);
    assert_eq!(indices(0x3000, None), Ok(Done::ok(false)));
    assert_eq!(indices(0x3000, Some(7)), Ok(Done::ok(false)));
    assert_eq!(indices(0x3000, Some(8)), Err(Stop::Guest));
    assert_eq!(indices(0, None), Err(Stop::Guest));
    let declaration = |pointer| set_vertex_declaration(&shared, DEVICE, pointer);
    assert_eq!(declaration(0x4000), Ok(Done::ok(false)));
    assert_eq!(declaration(0), Err(Stop::Guest));
    let shader = |pointer| set_shader(&shared, DEVICE, Stage::Vertex, pointer);
    assert_eq!(
        (shader(0), shader(8)),
        (Ok(Done::ok(false)), Err(Stop::Guest))
    );
    let texture = |stage, pointer| set_texture(&shared, DEVICE, stage, pointer);
    assert_eq!(texture(0, 0), Ok(Done::ok(false)));
    assert_eq!(texture(0, 8), Err(Stop::Guest));
    assert_eq!(texture(16, 0), Ok(Done::unchanged(INVALID)));
}

#[test]
fn scenes_patches_and_level_descriptions_answer_from_shared_state() {
    let shared = shared();
    let refused = Ok(Done::unchanged(INVALID));
    assert_eq!(set_scene(&shared, DEVICE, false), refused);
    assert_eq!(set_scene(&shared, DEVICE, true), Ok(Done::ok(true)));
    assert_eq!(set_scene(&shared, DEVICE, true), refused);
    let patches = |segments| set_npatch_mode(&shared, DEVICE, segments);
    assert_eq!(patches(-0.0), Ok(Done::ok(false)));
    assert_eq!(patches(1.0), Ok(Done::unchanged(UNAVAILABLE)));

    let desc = D3DSURFACE_DESC {
        Width: 4,
        ..Default::default()
    };
    let descs = SmallVec::from_buf([desc]);
    shared.borrow_mut().register_texture(0x5000, descs);
    assert_eq!(level_desc(&shared, 0x5000, 0), Ok(Some(desc)));
    assert_eq!(level_desc(&shared, 0x5000, 1), Ok(None));
    assert_eq!(level_desc(&shared, 0x6000, 0), Err(Stop::Guest));
    assert_eq!(update_state_block(&shared, 0x6000, false), Err(Stop::Guest));
}
