//! A device and its immediate context driven by a 64-bit caller.
use super::*;
use crate::win64::tests::{Arg, CALLBACK, DATA, Guest, UNMAPPED, args, check_registered, slot};
use adv_abi::types::{DXGI_MODE_DESC, DXGI_SWAP_CHAIN_DESC};

mod bridged;
#[cfg(feature = "gpu")]
mod uploads;

const OUT: u64 = DATA + 0x100;
const DESC: u64 = DATA + 0x200;
const ARRAY: u64 = DATA + 0x400;
const WORDS: u64 = DATA + 0x600;
const MORE: u64 = DATA + 0x800;
const JUNK: u64 = 0x1122_3344_5566_7788;
const INVALID: u32 = 0x8007_0057;

struct Fixture {
    guest: Guest,
    device: u64,
    context: u64,
}

fn create_device(guest: &mut Guest, levels: u64, out: u64) -> u32 {
    create_device_with(guest, 0, levels, out)
}

fn create_device_with(guest: &mut Guest, flags: u32, levels: u64, out: u64) -> u32 {
    let (null, hardware) = (0u64, 1u32);
    let count = if levels == 0 { 0u32 } else { 2 };
    guest.call(
        "d3d11.dll",
        "D3D11CreateDevice",
        args![
            null,
            hardware,
            null,
            flags,
            levels,
            count,
            7u32,
            out,
            out + 16,
            out + 8
        ],
    )
}

impl Fixture {
    fn new() -> Self {
        Self::of(super::super::tests::machine(), 0)
    }

    fn of(machine: Machine<adv_cpu::JitCpu>, flags: u32) -> Self {
        let mut guest = Guest::new(machine);
        guest.put(ARRAY, [0xb000u32, 0xa000]);
        assert_eq!(create_device_with(&mut guest, flags, ARRAY, OUT), 0);
        assert_eq!(guest.get::<u32>(OUT + 16), 0xb000);
        let [device, context] = guest.get::<[u64; 2]>(OUT);
        Self {
            guest,
            device,
            context,
        }
    }

    fn device(&mut self, name: &str, arguments: &[Arg]) -> u32 {
        let slot = slot("ID3D11Device2", name);
        self.guest.method(self.device, slot, arguments)
    }
    fn context(&mut self, name: &str, arguments: &[Arg]) -> u32 {
        let slot = slot("ID3D11DeviceContext2", name);
        self.guest.method(self.context, slot, arguments)
    }

    /// A buffer that can be bound as `bind` allows.
    fn buffer(&mut self, bind: u32) -> u64 {
        self.guest.put(DESC, buffer_desc(bind));
        assert_eq!(self.device("CreateBuffer", args![DESC, 0u64, OUT]), 0);
        self.guest.get(OUT)
    }

    fn bound<R>(&mut self, read: impl FnOnce(&crate::d3d11::state::Snapshot) -> R) -> R {
        let context = self.context as u32;
        let env = self.guest.env();
        read(context::bindings::groups(&env, context).ok().unwrap())
    }
}

fn buffer_desc(bind: u32) -> D3D11_BUFFER_DESC {
    D3D11_BUFFER_DESC {
        ByteWidth: 256,
        BindFlags: bind,
        ..Default::default()
    }
}

#[test]
fn every_entry_is_a_registered_method() {
    let mut registry = Registry::default();
    register_children(&mut registry);
    check_registered(&registry, "d3d11.dll", device::win64::METHODS);
    check_registered(&registry, "d3d11.dll", context::win64::METHODS);
    for methods in objects::method_tables() {
        check_registered(&registry, "d3d11.dll", methods);
    }
}

// spec: GFX-INTEROP-1
#[test]
fn device_creation_clears_outputs_and_reads_wide_levels() {
    let mut guest = Guest::new(super::super::tests::machine());
    guest.put(OUT, [JUNK; 3]);
    assert_eq!(create_device(&mut guest, UNMAPPED, OUT), INVALID);
    assert_eq!(guest.get::<[u64; 2]>(OUT), [0, 0]);
    assert_eq!(guest.get::<u32>(OUT + 16), 0);

    let mut fixture = Fixture::new();
    let context = fixture.context;
    fixture.guest.put(OUT, JUNK);
    fixture.device("GetImmediateContext", args![OUT]);
    assert_eq!(fixture.guest.get::<u64>(OUT), context);
    // The caller's own reference and the one just taken.
    let count = fixture.context("AddRef", args![]);
    assert_eq!(fixture.context("Release", args![]), count - 1);
}

// spec: GFX-INTEROP-1
#[test]
fn resources_read_64_bit_initial_data() {
    let mut fixture = Fixture::new();
    fixture.guest.put(DESC, buffer_desc(1));
    let data = device::win64::SubresourceData64 {
        data: GuestPtr64::new(WORDS),
        row_pitch: 0,
        slice_pitch: 0,
    };
    assert_eq!(size_of_val(&data), 16);
    fixture.guest.put(ARRAY, data);
    let create = args![DESC, ARRAY, OUT];
    assert_eq!(fixture.device("CreateBuffer", create), 0);
    let buffer = fixture.guest.get::<u64>(OUT);
    assert_ne!(buffer, 0);

    // Only a caller that takes the object needs its data to be readable.
    let unreadable = device::win64::SubresourceData64 {
        data: GuestPtr64::new(UNMAPPED - 8),
        ..data
    };
    fixture.guest.put(ARRAY, unreadable);
    assert_eq!(fixture.device("CreateBuffer", args![DESC, ARRAY, 0u64]), 1);
    fixture.guest.put(OUT, JUNK);
    assert_eq!(fixture.device("CreateBuffer", create), INVALID);
    assert_eq!(fixture.guest.get::<u64>(OUT), 0);
    // A refused description leaves the output alone.
    fixture.guest.put(OUT, JUNK);
    let create = args![UNMAPPED, 0u64, OUT];
    assert_eq!(fixture.device("CreateBuffer", create), INVALID);
    assert_eq!(fixture.guest.get::<u64>(OUT), JUNK);

    assert_eq!(size_of::<device::win64::InputElement64>(), 32);
}

// spec: GFX-INTEROP-1
#[test]
fn bindings_read_arrays_of_64_bit_interfaces() {
    let mut fixture = Fixture::new();
    let (vertices, constants) = (fixture.buffer(1), fixture.buffer(4));
    fixture.guest.put(ARRAY, [vertices, 0, vertices | 1 << 32]);
    fixture.guest.put(WORDS, [16u32, 0, 8]);
    fixture.guest.put(MORE, [4u32, 0, 0]);
    let set = args![2u32, 3u32, ARRAY, WORDS, MORE];
    fixture.context("IASetVertexBuffers", set);
    let bound = fixture.bound(|state| state.ia.vertices[2..5].to_vec());
    let bound: Vec<_> = bound
        .iter()
        .map(|slot| (u64::from(slot.buffer), slot.stride, slot.offset))
        .collect();
    // Dropping the high half of the third would have bound it.
    assert_eq!(bound, [(vertices, 16, 4), (0, 0, 0), (0, 8, 0)]);

    // Nothing changes when any array is out of reach.
    let set = args![2u32, 1u32, ARRAY + 8, WORDS, UNMAPPED];
    fixture.context("IASetVertexBuffers", set);
    let kept = fixture.bound(|state| state.ia.vertices[2].buffer);
    assert_eq!(u64::from(kept), vertices);

    fixture.guest.put(ARRAY, constants);
    fixture.context("PSSetConstantBuffers", args![13u32, 1u32, ARRAY]);
    let pixel = crate::d3d11::state::Stage::Pixel as usize;
    let bound = fixture.bound(|state| state.stages[pixel].constants[13].buffer);
    assert_eq!(u64::from(bound), constants);

    fixture.context("ClearState", args![]);
    assert_eq!(fixture.bound(|state| state.ia.vertices[2].buffer), 0);
}

// spec: GFX-INTEROP-1
#[test]
fn fixed_function_state_takes_floats_and_records() {
    let mut fixture = Fixture::new();
    let factor = [0.25f32, 0.5, 0.75, 1.0];
    fixture.guest.put(WORDS, factor);
    let blend = args![0u64, WORDS, 0x00ff_00ffu32];
    fixture.context("OMSetBlendState", blend);
    let om = fixture.bound(|state| (state.om.blend_factor, state.om.sample_mask));
    assert_eq!(om, (factor, 0x00ff_00ff));
    // A null factor is all ones.
    fixture.context("OMSetBlendState", args![0u64, 0u64, 1u32]);
    let factor = fixture.bound(|state| state.om.blend_factor);
    assert_eq!(factor, [1.0; 4]);

    fixture.guest.put(
        WORDS,
        D3D11_VIEWPORT {
            Width: 64.0,
            Height: 32.0,
            MaxDepth: 1.0,
            ..Default::default()
        },
    );
    fixture.context("RSSetViewports", args![1u32, WORDS]);
    let width = |state: &crate::d3d11::state::Snapshot| state.rs.viewports[0].Width;
    assert_eq!(fixture.bound(width), 64.0);
    fixture.context("RSSetViewports", args![1u32, UNMAPPED]);
    assert_eq!(fixture.bound(width), 64.0);

    fixture.context("IASetPrimitiveTopology", args![4u32]);
    assert_eq!(fixture.bound(|state| state.ia.topology), 4);
}

// spec: GFX-INTEROP-1
#[test]
fn the_receiver_is_checked_before_the_arrays_it_would_read() {
    let mut fixture = Fixture::new();
    // Too many instances is as invalid as a bad receiver, but a null shader
    // with a good receiver reads none.
    let bad = fixture.context | 1 << 32;
    for (this, expected) in [(fixture.context, 0), (bad, INVALID), (0, INVALID)] {
        let set = args![this, 0u64, UNMAPPED, 1u32];
        let name = "ID3D11DeviceContext2::PSSetShader";
        assert_eq!(fixture.guest.call("d3d11.dll", name, set), expected);
    }
    fixture.guest.put(DESC, buffer_desc(1));
    fixture.guest.put(OUT, JUNK);
    let create = args![fixture.device + 8, DESC, UNMAPPED, OUT];
    let name = "ID3D11Device2::CreateBuffer";
    assert_eq!(fixture.guest.call("d3d11.dll", name, create), INVALID);
    assert_eq!(fixture.guest.get::<u64>(OUT), JUNK);
}

// spec: GFX-INTEROP-1
#[test]
fn a_context_is_settled_before_its_caller_is_read() {
    let mut fixture = Fixture::new();
    let buffer = fixture.buffer(1);
    // Everything these point to could be read.
    let one = args![0u32, 1u32, ARRAY, WORDS, MORE];
    let array = args![1u32, ARRAY, WORDS];
    let uavs = args![1u32, ARRAY, 0u64, 1u32, 1u32, ARRAY, WORDS];
    for this in [0, fixture.device, buffer, fixture.context | 1 << 32] {
        for (name, arguments) in [
            ("IASetVertexBuffers", one),
            ("PSSetConstantBuffers", one),
            ("PSSetConstantBuffers1", one),
            ("PSSetSamplers", one),
            ("PSSetShaderResources", one),
            ("CSSetUnorderedAccessViews", args![0u32, 1u32, ARRAY, WORDS]),
            ("PSSetShader", args![0u64, ARRAY, 1u32]),
            ("OMSetRenderTargets", args![1u32, ARRAY, 0u64]),
            ("OMSetRenderTargetsAndUnorderedAccessViews", uavs),
            ("OMSetBlendState", args![0u64, WORDS, 1u32]),
            ("SOSetTargets", array),
            ("RSSetViewports", array),
            ("RSSetScissorRects", array),
        ] {
            let arguments = [args![this], arguments].concat();
            let name = format!("ID3D11DeviceContext2::{name}");
            let answer = fixture.guest.accesses("d3d11.dll", &name, &arguments);
            assert_eq!(answer, (INVALID, 0), "{name} {this:#x}");
        }
    }
}

// spec: GFX-INTEROP-1
#[test]
fn a_device_is_settled_before_its_caller_is_read() {
    let mut fixture = Fixture::new();
    let buffer = fixture.buffer(1);
    // The bytecode of a shader without linkage, which names no device either.
    let shader = args![DESC, 64u64, 0u64, OUT];
    let desc = args![DESC, OUT];
    let strides = args![DESC, 64u64, ARRAY, 1u32, WORDS, 1u32, 0u32, 0u64, OUT];
    for this in [0, fixture.context, buffer, fixture.device | 1 << 32] {
        for (name, arguments) in [
            ("CreateBuffer", args![DESC, ARRAY, OUT]),
            ("CreateTexture2D", args![DESC, ARRAY, OUT]),
            ("CreateShaderResourceView", args![buffer, DESC, OUT]),
            ("CreateInputLayout", args![ARRAY, 1u32, DESC, 64u64, OUT]),
            ("CreateVertexShader", shader),
            ("CreatePixelShader", shader),
            ("CreateComputeShader", shader),
            ("CreateGeometryShaderWithStreamOutput", strides),
            ("CreateBlendState", desc),
            ("CreateSamplerState", desc),
            ("CreateQuery", desc),
            ("CheckCounter", desc),
            ("CheckFeatureSupport", args![2u32, DESC, 8u32]),
        ] {
            let arguments = [args![this], arguments].concat();
            let name = format!("ID3D11Device2::{name}");
            fixture.guest.put(OUT, JUNK);
            let answer = fixture.guest.accesses("d3d11.dll", &name, &arguments);
            assert_eq!(answer, (INVALID, 0), "{name} {this:#x}");
            assert_eq!(fixture.guest.get::<u64>(OUT), JUNK, "{name} {this:#x}");
        }
    }
}

// spec: GFX-INTEROP-1
#[test]
fn only_a_context_clamps_the_levels_of_a_resource() {
    let mut fixture = Fixture::new();
    let buffer = fixture.buffer(1);
    fixture.guest.put(
        DESC,
        D3D11_TEXTURE2D_DESC {
            Width: 8,
            Height: 8,
            MipLevels: 2,
            ArraySize: 1,
            Format: 28,
            SampleDesc: adv_abi::types::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: 8,
            MiscFlags: crate::d3d11::desc::Misc::RESOURCE_CLAMP,
            ..Default::default()
        },
    );
    let create = args![DESC, 0u64, OUT];
    assert_eq!(fixture.device("CreateTexture2D", create), 0);
    let texture = fixture.guest.get::<u64>(OUT);
    let mut clamp = |this: u64, lod: f32| {
        let guest = &mut fixture.guest;
        let set = args![this, texture, lod];
        let name = "ID3D11DeviceContext2::SetResourceMinLOD";
        let answer = guest.call("d3d11.dll", name, set);
        let env = guest.env();
        let object = ops::object(&env, table(&env), texture as u32);
        (answer, object.ok().unwrap().min_lod())
    };
    // Children of the same device, and the device itself.
    for this in [buffer, texture, fixture.device] {
        assert_eq!(clamp(this, 1.0), (INVALID, Some(0.0)), "{this:#x}");
    }
    assert_eq!(clamp(fixture.context, 1.0), (0, Some(1.0)));
}

fn swap_chain_desc() -> crate::dxgi::SwapChainDesc64 {
    DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Format: 28,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: 32,
        BufferCount: 2,
        OutputWindow: 1,
        Windowed: 1,
        SwapEffect: 4,
        Flags: 64,
    }
    .into()
}

/// The objects there are, and the live 64-bit COM interfaces.
fn owned(env: &ServiceEnv<'_>) -> (usize, usize) {
    (
        env.services.objects.object_count(),
        crate::win64::ComArena64::live_count(env.ext),
    )
}

/// A machine with room for few addresses and handles.
fn cramped() -> Machine<adv_cpu::JitCpu> {
    super::super::tests::machine_with_limits(adv_machine::ObjectLimits {
        aliases: 256,
        ..Default::default()
    })
}

/// Create a device and swap chain with no room for another address or handle,
/// then with room for one, and so on. Returns the first answer other than that
/// it ran out, and the room that took.
fn create_with_growing_room(guest: &mut Guest, adapter: u32) -> (u32, usize) {
    guest.put(DESC, swap_chain_desc());
    let filler = || adv_machine::Object::Mutex {
        owner: None,
        recursion: 0,
    };
    let mut fillers = Vec::new();
    loop {
        match guest.services.objects.insert(filler()) {
            0 => break,
            handle => fillers.push(handle),
        }
    }
    let null = 0u64;
    let driver = u32::from(adapter == 0);
    for room in 0.. {
        let before = owned(&guest.env());
        guest.put(OUT, [JUNK; 4]);
        let hr = guest.call(
            "d3d11.dll",
            "D3D11CreateDeviceAndSwapChain",
            args![
                u64::from(adapter),
                driver,
                null,
                0u32,
                null,
                0u32,
                7u32,
                DESC,
                OUT + 24,
                OUT,
                OUT + 16,
                OUT + 8
            ],
        );
        if hr == 0 {
            return (hr, room);
        }
        assert_eq!(owned(&guest.env()), before, "room for {room}");
        assert_eq!(guest.get::<[u64; 2]>(OUT), [0, 0], "room for {room}");
        assert_eq!(guest.get::<u64>(OUT + 24), 0, "room for {room}");
        if hr != 0x8007_000e {
            return (hr, room);
        }
        guest.services.objects.close(fillers.pop().unwrap());
    }
    unreachable!()
}

// spec: GFX-DXGI-1
#[test]
fn a_device_that_runs_out_of_room_or_has_no_chain_leaves_nothing_behind() {
    let mut guest = Guest::new(cramped());
    let hardware = crate::dxgi::caps::Adapter::Hardware;
    let adapter = crate::dxgi::create_device_adapter(&mut guest.env(), hardware).unwrap();
    // Without a front for swap chains, the last failure is the chain's own.
    let mut fresh = Guest::new(cramped());
    for (guest, adapter) in [(&mut fresh, 0), (&mut guest, adapter)] {
        let (hr, room) = create_with_growing_room(guest, adapter);
        assert_eq!(hr, INVALID);
        // The device, its two faces and lock, a factory and an adapter, and
        // the context.
        assert_eq!(room, 7);
    }
    // The adapter the caller named, and its factory, are the caller's alone.
    let before = owned(&guest.env());
    crate::dxgi::release_device_adapter(&mut guest.env(), adapter);
    assert_eq!(owned(&guest.env()), (before.0 - 2, before.1 - 2));
}

// spec: GFX-DXGI-1
#[test]
fn faces_an_object_has_no_room_for_are_not_left_behind() {
    use crate::d3d11::desc::Bind;
    // A texture, its resource and surface, and a D3D10 texture if it has one.
    for (flags, needed) in [(0, 3), (d3d10::CREATE_FLAGS, 4)] {
        let mut guest = Guest::new(cramped());
        assert_eq!(create_device_with(&mut guest, flags, 0, OUT), 0);
        let device = guest.get::<u64>(OUT) as u32;
        let env = &mut guest.env();
        let report = device::report(env, device).ok().unwrap();
        let texture = crate::d3d11::desc::Texture::new_2d(
            D3D11_TEXTURE2D_DESC {
                Width: 4,
                Height: 4,
                MipLevels: 1,
                ArraySize: 1,
                Format: 28,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BindFlags: Bind::RENDER_TARGET,
                ..Default::default()
            },
            false,
            report,
        );
        let texture = Resource::Texture(texture.unwrap());
        let mutex = || adv_machine::Object::Mutex {
            owner: None,
            recursion: 0,
        };
        let mut last = 0;
        while let handle @ 1.. = env.services.objects.insert(mutex()) {
            last = handle;
        }
        for room in 0..needed {
            let before = owned(env);
            let made = attach_resource(env, device, texture);
            assert_eq!(made, Err(ObjectError::Exhausted), "room for {room}");
            assert_eq!(owned(env), before, "room for {room}");
            env.services.objects.close(last - 4 * room);
        }
        assert!(attach_resource(env, device, texture).is_ok());
        assert_eq!(env.services.objects.insert(mutex()), 0, "all room is used");
    }
}

// spec: GFX-DXGI-1
#[cfg(feature = "gpu")]
#[test]
fn a_swap_chain_that_runs_out_of_room_leaves_nothing_behind() {
    let mut machine = cramped();
    let software = !cfg!(any(target_vendor = "apple", target_os = "android"));
    let gpu = adv_device::gpu::Gpu::request(software).unwrap();
    machine.ext.get_mut::<State>().execution = Some(gpu::Execution::new(gpu));
    configure_swap_chains(
        &mut machine,
        9600,
        |_, _, window| {
            (window == 1).then_some(crate::dxgi::swap::Window {
                client: [8, 6],
                minimized: false,
            })
        },
        |_, _, _, _| unreachable!("nothing resizes the window"),
        None,
    );
    let mut guest = Guest::new(machine);
    // Seven for the device, one for the chain, three for each of two buffers
    // and one for the handle to wait on.
    assert_eq!(create_with_growing_room(&mut guest, 0), (0, 7 + 1 + 6 + 1));
}

// spec: GFX-INTEROP-1, GFX-RES-1
#[test]
fn binding_retirement_releases_win64_private_interfaces() {
    let mut fixture = Fixture::new();
    let guid = DATA + 0x40;
    fixture.guest.put(guid, [0x11u8; 16]);

    // Build two guest-implemented 64-bit COM objects above 4 GiB.
    let vtable = DATA + 0x980;
    let add_ref_fn = CALLBACK;
    let release_fn = CALLBACK + 0x10;
    fixture.guest.put(vtable, [0u64, add_ref_fn, release_fn]);
    let guest_unk1 = DATA + 0x900;
    let guest_unk2 = DATA + 0x940;
    assert!(guest_unk1 >> 32 != 0 && guest_unk2 >> 32 != 0);
    fixture.guest.put(guest_unk1, vtable);
    fixture.guest.put(guest_unk2, vtable);

    let set_private = |fixture: &mut Fixture, target: u64, unk: u64| {
        let outcome = fixture.guest.outcome(
            "d3d11.dll",
            "ID3D11Buffer::SetPrivateDataInterface",
            args![target, guid, unk],
        );
        assert!(outcome.is_none());
        let (rip, reg_args) = fixture.guest.entered_code();
        assert_eq!((rip, reg_args[0]), (add_ref_fn, unk));
        assert_eq!(fixture.guest.answer(2), Some(0));
    };

    // Case 1: bind vertex buffer -> release public ref -> ClearState releases guest_unk1.
    let vb = fixture.buffer(1);
    set_private(&mut fixture, vb, guest_unk1);
    fixture.guest.put(ARRAY, vb);
    fixture.guest.put(WORDS, 16u32);
    fixture.guest.put(MORE, 0u32);
    fixture.context("IASetVertexBuffers", args![0u32, 1u32, ARRAY, WORDS, MORE]);
    // Public ref drops to 0, but context binding keeps the buffer alive.
    assert_eq!(
        fixture
            .guest
            .call("d3d11.dll", "ID3D11Buffer::Release", args![vb]),
        0
    );
    let clear_slot = slot("ID3D11DeviceContext2", "ClearState");
    assert!(
        fixture
            .guest
            .method_outcome(fixture.context, clear_slot, args![fixture.context])
            .is_none()
    );
    let (rip, reg_args) = fixture.guest.entered_code();
    assert_eq!((rip, reg_args[0]), (release_fn, guest_unk1));
    assert_eq!(fixture.guest.answer(0), Some(0));

    // Case 2: bind constant buffer -> release public ref -> rebind with null releases guest_unk2.
    let cb = fixture.buffer(4);
    set_private(&mut fixture, cb, guest_unk2);
    fixture.guest.put(ARRAY, cb);
    fixture.context("PSSetConstantBuffers", args![0u32, 1u32, ARRAY]);
    assert_eq!(
        fixture
            .guest
            .call("d3d11.dll", "ID3D11Buffer::Release", args![cb]),
        0
    );
    fixture.guest.put(ARRAY, 0u64);
    let ps_cb_slot = slot("ID3D11DeviceContext2", "PSSetConstantBuffers");
    assert!(
        fixture
            .guest
            .method_outcome(
                fixture.context,
                ps_cb_slot,
                args![fixture.context, 0u32, 1u32, ARRAY]
            )
            .is_none()
    );
    let (rip, reg_args) = fixture.guest.entered_code();
    assert_eq!((rip, reg_args[0]), (release_fn, guest_unk2));
    assert_eq!(fixture.guest.answer(0), Some(0));

    // Case 3: host COM object stored as private interface is also released on ClearState.
    let before = owned(&fixture.guest.env());
    let ib = fixture.buffer(2);
    let priv_buf = fixture.buffer(4);
    assert!(
        fixture
            .guest
            .outcome(
                "d3d11.dll",
                "ID3D11Buffer::SetPrivateDataInterface",
                args![ib, guid, priv_buf]
            )
            .is_none()
    );
    // `SetPrivateDataInterface` calls `priv_buf->AddRef()` through its ComArena64 stub;
    // run that inner stub call and resume `SetPrivateDataInterface`.
    let add_ref_ret = fixture.guest.within(|guest| {
        let add_ref_slot = slot("ID3D11Buffer", "AddRef");
        guest.method(priv_buf, add_ref_slot, args![])
    });
    assert_eq!(add_ref_ret, 2);
    assert_eq!(fixture.guest.answer(u64::from(add_ref_ret)), Some(0));
    // Drop public ref on priv_buf; ib holds the remaining ref via private_interfaces64.
    assert_eq!(
        fixture
            .guest
            .call("d3d11.dll", "ID3D11Buffer::Release", args![priv_buf]),
        1
    );
    fixture.context("IASetIndexBuffer", args![ib, 42u32, 0u32]);
    assert_eq!(
        fixture
            .guest
            .call("d3d11.dll", "ID3D11Buffer::Release", args![ib]),
        0
    );
    fixture.context("ClearState", args![]);
    assert_eq!(owned(&fixture.guest.env()), before);
}

#[test]
fn noop_bindings_keep_group_allocations_and_large_srv_arrays_round_trip() {
    use crate::d3d11::{desc::Bind, state::Stage};
    let mut fixture = Fixture::new();
    let vb = fixture.buffer(Bind::VERTEX);
    let cb1 = fixture.buffer(Bind::CONSTANT);
    let cb2 = fixture.buffer(Bind::CONSTANT);
    fixture.guest.put(
        DESC,
        D3D11_TEXTURE2D_DESC {
            Width: 4,
            Height: 4,
            MipLevels: 1,
            ArraySize: 1,
            Format: 28,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: Bind::SHADER | Bind::RENDER_TARGET,
            ..Default::default()
        },
    );
    assert_eq!(fixture.device("CreateTexture2D", args![DESC, 0u64, OUT]), 0);
    let tex: u64 = fixture.guest.get(OUT);
    assert_eq!(
        fixture.device("CreateShaderResourceView", args![tex, 0u64, OUT]),
        0
    );
    let srv: u64 = fixture.guest.get(OUT);
    assert_eq!(
        fixture.device("CreateRenderTargetView", args![tex, 0u64, OUT]),
        0
    );
    let rtv: u64 = fixture.guest.get(OUT);

    // First bindings split away from shared defaults.
    fixture.guest.put(ARRAY, vb);
    fixture.guest.put(WORDS, 16u32);
    fixture.guest.put(MORE, 0u32);
    fixture.context("IASetVertexBuffers", args![0u32, 1u32, ARRAY, WORDS, MORE]);
    fixture.guest.put(ARRAY, cb1);
    fixture.context("PSSetConstantBuffers", args![0u32, 1u32, ARRAY]);
    fixture.guest.put(ARRAY, rtv);
    fixture.context("OMSetRenderTargets", args![1u32, ARRAY, 0u64]);

    let (ia_ptr, ps_ptr, om_ptr) = fixture.bound(|g| {
        (
            std::sync::Arc::as_ptr(&g.ia),
            std::sync::Arc::as_ptr(&g.stages[Stage::Pixel as usize]),
            std::sync::Arc::as_ptr(&g.om),
        )
    });

    // Identical re-bindings must not clone groups or bump references.
    fixture.guest.put(ARRAY, vb);
    fixture.context("IASetVertexBuffers", args![0u32, 1u32, ARRAY, WORDS, MORE]);
    fixture.guest.put(ARRAY, cb1);
    fixture.context("PSSetConstantBuffers", args![0u32, 1u32, ARRAY]);
    fixture.guest.put(ARRAY, rtv);
    fixture.context("OMSetRenderTargets", args![1u32, ARRAY, 0u64]);
    assert_eq!(
        fixture.bound(|g| (
            std::sync::Arc::as_ptr(&g.ia),
            std::sync::Arc::as_ptr(&g.stages[Stage::Pixel as usize]),
            std::sync::Arc::as_ptr(&g.om),
        )),
        (ia_ptr, ps_ptr, om_ptr)
    );

    // Mutating a uniquely owned group (no snapshot held) must mutate in place.
    fixture.guest.put(ARRAY, cb2);
    fixture.context("PSSetConstantBuffers", args![0u32, 1u32, ARRAY]);
    assert_eq!(
        fixture.bound(|g| (
            std::sync::Arc::as_ptr(&g.stages[Stage::Pixel as usize]),
            g.stages[Stage::Pixel as usize].constants[0].buffer,
        )),
        (ps_ptr, cb2 as u32)
    );

    // Unbind RTV so SRV can bind, then exercise >32-slot SRV bind and readback.
    fixture.context("OMSetRenderTargets", args![0u32, 0u64, 0u64]);
    let mut srvs = [0u64; 40];
    srvs[0] = srv;
    srvs[35] = srv;
    srvs[39] = srv;
    fixture.guest.put(ARRAY, srvs);
    fixture.context("PSSetShaderResources", args![0u32, 40u32, ARRAY]);
    fixture.guest.put(MORE, [0u64; 40]);
    fixture.context("PSGetShaderResources", args![0u32, 40u32, MORE]);
    let read_back: [u64; 40] = fixture.guest.get(MORE);
    assert_eq!(read_back, srvs);
    for _ in 0..3 {
        fixture
            .guest
            .call("d3d11.dll", "ID3D11ShaderResourceView::Release", args![srv]);
    }
}
