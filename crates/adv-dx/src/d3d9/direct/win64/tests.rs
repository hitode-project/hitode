//! Bodies answer a 64-bit caller from the shared device alone.
use super::*;
use crate::win64::tests::{Arg, DATA, Guest, UNMAPPED, args, check_registered, methods};
use adv_cpu::body::Services;

/// An interface's address, whose low half names no other.
const DEVICE: u64 = 0x1000;
const AT: u64 = DATA + 0x100;
const JUNK: u64 = 0x1122_3344_5566_7788;

struct Fixture {
    guest: Guest,
}

impl Fixture {
    fn new() -> Self {
        let guest = Guest::new(crate::d3d9::tests::machine());
        let mut hot = HotDevice::new(fixed::CachedFixed::new(Dialect::D3D9, 64, 48));
        hot.target_size = Some((64, 48));
        let state = guest.m.ext.get::<State>();
        let hot = Rc::new(RefCell::new(hot));
        state
            .shared
            .borrow_mut()
            .register_device(DEVICE as u32, hot);
        Self { guest }
    }

    fn body(&mut self, name: &str, arguments: &[Arg]) -> Result<u32, Stop> {
        let mut services = Services::default();
        let m = &self.guest.m;
        body_services(&m.sys, &m.ext, &mut services);
        self.guest.body("d3d9.dll", name, arguments, services)
    }

    /// Call a device method, `this` left out.
    fn device(&mut self, name: &str, arguments: &[Arg]) -> Result<u32, Stop> {
        let arguments = [args![DEVICE], arguments].concat();
        self.body(&format!("IDirect3DDevice9::{name}"), &arguments)
    }

    fn hot<R>(&self, f: impl FnOnce(&mut HotDevice) -> R) -> R {
        let shared = &self.guest.m.ext.get::<State>().shared;
        f(&mut shared.borrow().device(DEVICE as u32).unwrap().borrow_mut())
    }
    fn versions(&self) -> [u64; 15] {
        self.hot(|hot| hot.versions)
    }
}

/// The bodies a 64-bit process has are those of the Win32 table.
#[test]
fn every_direct3d_9_body_has_a_64_bit_one() {
    let mut registry = Registry::default();
    crate::d3d9::register(&mut registry);
    let mut bodies = 0;
    for interface in [
        "IDirect3DDevice9",
        "IDirect3DDevice9Ex",
        "IDirect3DStateBlock9",
        "IDirect3DTexture9",
    ] {
        for name in methods(interface) {
            let win32 = super::super::lookup(&name).is_some();
            assert_eq!(lookup(&name).is_some(), win32, "{name}");
            if win32 {
                bodies += 1;
                assert!(registry.get("d3d9.dll", &name).is_some(), "{name}");
            }
        }
    }
    assert_eq!(bodies, 43);
    // Whatever a body stops for has an entry to finish it.
    let mut finished = 0;
    for (module, name, _) in registry.registered() {
        if lookup(name).is_some() {
            assert_eq!(module, "d3d9.dll", "{name}");
            assert!(crate::win64::lookup(module, name).is_some(), "{name}");
            finished += 1;
        }
    }
    assert_eq!(finished, bodies);
    assert!(lookup("IDirect3DDevice8::SetRenderState").is_none());
}

// spec: A64-CALL-2 GFX-REC-1
#[test]
fn scalar_setters_reach_the_device_and_getters_read_it_back() {
    let mut f = Fixture::new();
    // The state class each setter touches.
    let setters: [(&str, usize, &[Arg]); 5] = [
        ("SetRenderState", 0, args![22u32, 1u32]),
        ("SetTextureStageState", 1, args![0u32, 1u32, 2u32]),
        ("SetSamplerState", 2, args![0u32, 5u32, 2u32]),
        ("SetFVF", 7, args![0x44u32]),
        ("SetStreamSourceFreq", 10, args![1u32, 0x8000_0001u32]),
    ];
    let mut expected = [0; 15];
    for (name, class, arguments) in setters {
        expected[class] = 1;
        for _ in 0..2 {
            assert_eq!(f.device(name, arguments), Ok(0), "{name}");
            assert_eq!(f.versions(), expected, "{name}");
        }
    }
    let getters: [(&str, &[Arg], u32); 5] = [
        ("GetRenderState", args![22u32, AT], 1),
        ("GetTextureStageState", args![0u32, 1u32, AT], 2),
        ("GetSamplerState", args![0u32, 5u32, AT], 2),
        ("GetFVF", args![AT], 0x44),
        ("GetStreamSourceFreq", args![1u32, AT], 0x8000_0001),
    ];
    for (name, arguments, value) in getters {
        f.guest.put(AT, JUNK);
        assert_eq!(f.device(name, arguments), Ok(0), "{name}");
        let [low, high] = f.guest.get::<[u32; 2]>(AT);
        assert_eq!((low, high), (value, (JUNK >> 32) as u32), "{name}");
    }
    // An index past the end refuses without touching the output.
    f.guest.put(AT, JUNK);
    let get = args![16u32, 5u32, AT];
    assert_eq!(f.device("GetSamplerState", get), Ok(INVALID));
    assert_eq!(f.guest.get::<u64>(AT), JUNK);

    // SetNPatchMode's number arrives in XMM1.
    assert_eq!(f.device("SetNPatchMode", args![0.0f32]), Ok(0));
    assert_eq!(f.device("SetNPatchMode", args![2.0f32]), Ok(UNAVAILABLE));
    assert_eq!(f.device("BeginScene", args![]), Ok(0));
    assert_eq!(f.device("BeginScene", args![]), Ok(INVALID));
    assert_eq!(f.device("EndScene", args![]), Ok(0));
}

// spec: A64-CALL-2 GFX-REC-1
#[test]
fn records_move_through_memory_above_4_gib() {
    let mut f = Fixture::new();
    let viewport = D3DVIEWPORT9 {
        X: 1,
        Y: 2,
        Width: 30,
        Height: 20,
        MinZ: 0.0,
        MaxZ: 0.5,
    };
    let scissor = RECT {
        left: 1,
        top: 2,
        right: 9,
        bottom: 8,
    };
    let matrix: [f32; 16] = std::array::from_fn(|i| i as f32);
    let plane = [1.0f32, 2.0, 3.0, 4.0];
    f.guest.put(AT, viewport);
    assert_eq!(f.device("SetViewport", args![AT]), Ok(0));
    f.guest.put(AT, scissor);
    assert_eq!(f.device("SetScissorRect", args![AT]), Ok(0));
    f.guest.put(AT, matrix);
    assert_eq!(f.device("SetTransform", args![256u32, AT]), Ok(0));
    f.guest.put(AT, plane);
    assert_eq!(f.device("SetClipPlane", args![2u32, AT]), Ok(0));
    f.guest.put(AT, [0.5f32; 8]);
    let constants = args![3u32, AT, 2u32];
    assert_eq!(f.device("SetPixelShaderConstantF", constants), Ok(0));
    assert_eq!(f.versions()[14], 1);

    // Each getter fills the last bytes before unmapped memory.
    let end = |bytes: usize| UNMAPPED - bytes as u64;
    assert_eq!(f.device("GetViewport", args![end(24)]), Ok(0));
    assert_eq!(f.guest.get::<D3DVIEWPORT9>(end(24)), viewport);
    assert_eq!(f.device("GetScissorRect", args![end(16)]), Ok(0));
    assert_eq!(f.guest.get::<RECT>(end(16)), scissor);
    assert_eq!(f.device("GetTransform", args![256u32, end(64)]), Ok(0));
    assert_eq!(f.guest.get::<[f32; 16]>(end(64)), matrix);
    assert_eq!(f.device("GetClipPlane", args![2u32, end(16)]), Ok(0));
    assert_eq!(f.guest.get::<[f32; 4]>(end(16)), plane);
    let constants = args![2u32, end(48), 3u32];
    assert_eq!(f.device("GetPixelShaderConstantF", constants), Ok(0));
    let read = f.guest.get::<[f32; 12]>(end(48));
    assert_eq!((&read[..4], &read[4..]), (&[0.0; 4][..], &[0.5; 8][..]));
}

// spec: A64-CALL-6
#[test]
fn values_are_judged_and_memory_checked_before_anything_changes() {
    let mut f = Fixture::new();
    let before = f.versions();
    // Out of reach, each call is the full handler's.
    for (name, arguments) in [
        ("SetViewport", args![UNMAPPED - 8]),
        ("SetScissorRect", args![0u64]),
        ("SetTransform", args![256u32, UNMAPPED - 32]),
        ("SetClipPlane", args![0u32, UNMAPPED]),
        ("SetVertexShaderConstantF", args![0u32, UNMAPPED - 16, 2u32]),
        ("GetRenderState", args![22u32, UNMAPPED]),
        ("GetVertexShaderConstantF", args![0u32, UNMAPPED - 16, 2u32]),
    ] {
        f.guest.put(UNMAPPED - 16, [JUNK; 2]);
        assert_eq!(f.device(name, arguments), Err(Stop::Slow), "{name}");
        assert_eq!(f.guest.get::<[u64; 2]>(UNMAPPED - 16), [JUNK; 2], "{name}");
    }
    // These refuse without needing the pointer at all.
    for (name, arguments) in [
        ("SetClipPlane", args![6u32, UNMAPPED]),
        ("SetPixelShaderConstantF", args![u32::MAX, UNMAPPED, 2u32]),
        ("GetTransform", args![1u32, UNMAPPED]),
    ] {
        assert_eq!(f.device(name, arguments), Ok(INVALID), "{name}");
    }
    let empty = args![0u32, UNMAPPED, 0u32];
    assert_eq!(f.device("SetVertexShaderConstantF", empty), Ok(0));
    f.guest.put(AT, [f32::NAN; 16]);
    assert_eq!(f.device("SetTransform", args![256u32, AT]), Ok(INVALID));
    assert_eq!(f.versions(), before);
}

// spec: A64-CALL-6
#[test]
fn receivers_and_objects_are_named_by_their_whole_address() {
    let mut f = Fixture::new();
    let name = "IDirect3DDevice9::SetRenderState";
    for this in [0, DEVICE + 8, DEVICE | 1 << 32] {
        let set = args![this, 22u32, 1u32];
        assert_eq!(f.body(name, set), Err(Stop::Guest), "{this:#x}");
    }
    // Neither an unknown device nor one that records reads its caller's data.
    let setters = [
        ("SetViewport", args![UNMAPPED]),
        ("SetScissorRect", args![UNMAPPED]),
        ("SetTransform", args![256u32, UNMAPPED]),
        ("MultiplyTransform", args![256u32, UNMAPPED]),
        ("SetClipPlane", args![0u32, UNMAPPED]),
        ("SetVertexShaderConstantF", args![0u32, UNMAPPED, 1u32]),
    ];
    for (name, arguments) in setters {
        let known = f.device(name, arguments);
        assert_eq!(known, Err(Stop::Slow), "{name}");
        f.hot(|hot| hot.recording = true);
        let recording = f.device(name, arguments);
        f.hot(|hot| hot.recording = false);
        assert_eq!(recording, Err(Stop::Guest), "{name}");
        let arguments = [args![DEVICE + 8], arguments].concat();
        let name = format!("IDirect3DDevice9::{name}");
        assert_eq!(f.body(&name, &arguments), Err(Stop::Guest), "{name}");
    }
    // Truncated, this texture would be null and unbind the stage.
    let texture = args![0u32, 1u64 << 32];
    assert_eq!(f.device("SetTexture", texture), Err(Stop::Guest));
    assert_eq!(f.device("SetTexture", args![0u32, 0u64]), Ok(0));
    f.hot(|hot| hot.stream_ptrs[1] = 0x2000);
    f.hot(|hot| hot.stream_lens[1] = 64);
    let source = args![1u32, 0x2000u64, 16u32, 12u32];
    assert_eq!(f.device("SetStreamSource", source), Ok(0));
    let stream = f.hot(|hot| hot.buffers.streams[1]);
    assert_eq!((stream.offset, stream.stride), (16, 12));

    f.hot(|hot| hot.recording = true);
    let set = f.device("SetRenderState", args![22u32, 2u32]);
    assert_eq!(set, Err(Stop::Guest));
    // Without a device front there is no state to answer from.
    let set = args![DEVICE, 22u32, 1u32];
    let none = Services::default();
    let result = f.guest.body("d3d9.dll", name, set, none);
    assert_eq!(result, Err(Stop::Guest));
}

#[test]
fn every_full_entry_is_a_registered_method() {
    let mut registry = Registry::default();
    crate::d3d9::register(&mut registry);
    for methods in crate::d3d9::win64::all_method_tables() {
        check_registered(&registry, "d3d9.dll", methods);
    }
}
