//! Swap chains made and used by a 64-bit caller, over device-front buffers
//! that are only counted.
use super::*;
use crate::dxgi::object::{Kind, Object};
use crate::dxgi::state::Owner;
use crate::dxgi::swap::{Buffers, Services, Window};
use crate::win64::tests::{Arg, CALLBACK, DATA, Guest, UNMAPPED, args, check_registered, slot};
use adv_abi::com::Header64;
use adv_cpu::JitCpu;
use adv_gpu::Caps;
use adv_machine::Ext;

const DEVICE: u32 = 0x5000;
const BUFFERS: u32 = 0x6000;
const WINDOW: u32 = 0x8000_0011;
const DESC: u64 = DATA;
const OUT: u64 = DATA + 0x100;
const IID: u64 = DATA + 0x200;
const SCRATCH: u64 = DATA + 0x300;
const JUNK: u64 = 0x1122_3344_5566_7788;

const INVALID_ARG: u32 = 0x8007_0057;
const INVALID_CALL: u32 = 0x887a_0001;
const UNAVAILABLE: u32 = 0x887a_0022;
const OUT_OF_MEMORY: u32 = 0x8007_000e;

struct Fixture {
    caps: Caps,
    /// References to the device and buffers that are out.
    held: [usize; 2],
    /// Fail to make buffers.
    exhausted: bool,
    presents: Vec<([u32; 2], u64)>,
}

struct Device;
impl Buffers for Device {
    fn identity(&self, _: &ServiceEnv<'_>, device: u32) -> Result<u32, Error> {
        (device == DEVICE)
            .then_some(device)
            .ok_or(Error::InvalidArgument)
    }
    fn adapter(&self, _: &ServiceEnv<'_>, _: u32) -> Result<crate::dxgi::caps::Adapter, Error> {
        Ok(crate::dxgi::caps::Adapter::Hardware)
    }
    fn surface_owner(&self, _: &ServiceEnv<'_>, _: u32) -> Result<(u32, u32), Error> {
        Err(Error::InvalidArgument)
    }
    fn scanout(&self, _: &mut ServiceEnv<'_>, _: u32, _: u64) -> Result<Option<u64>, Error> {
        Err(Error::InvalidArgument)
    }
    #[cfg(feature = "gpu")]
    fn capture(&self, _: &mut ServiceEnv<'_>) -> Result<adv_device::frame::Waker, Error> {
        Err(Error::Unsupported)
    }
    #[cfg(feature = "gpu")]
    fn copy_display(&self, _: &mut ServiceEnv<'_>, _: u32) -> Result<(), Error> {
        Err(Error::Unsupported)
    }
    #[cfg(feature = "gpu")]
    fn desktop_resource(
        &self,
        _: &mut ServiceEnv<'_>,
        _: u32,
        _: DXGI_MODE_DESC,
        _: &adv_device::frame::Captured,
    ) -> Result<u32, Error> {
        Err(Error::Unsupported)
    }
    fn caps<'a>(&self, ext: &'a Ext) -> Result<&'a Caps, Error> {
        Ok(&ext.get::<Fixture>().caps)
    }
    fn drop_device_ref(&self, env: &mut ServiceEnv<'_>, _: u32) {
        env.ext.get_mut::<Fixture>().held[0] -= 1;
    }
    fn retain_device(&self, env: &mut ServiceEnv<'_>, _: u32) -> Result<(), Error> {
        env.ext.get_mut::<Fixture>().held[0] += 1;
        Ok(())
    }
    fn create(
        &self,
        env: &mut ServiceEnv<'_>,
        _: u32,
        desc: DXGI_SWAP_CHAIN_DESC1,
    ) -> Result<Vec<u32>, Error> {
        let fixture = env.ext.get_mut::<Fixture>();
        if fixture.exhausted {
            return Err(Error::OutOfMemory);
        }
        fixture.held[1] += desc.BufferCount as usize;
        Ok((0..desc.BufferCount)
            .map(|index| BUFFERS + 0x10 * index)
            .collect())
    }
    fn query(&self, _: &mut ServiceEnv<'_>, pointer: u32, iid: Iid) -> Result<u32, Error> {
        (iid[0] != 0).then_some(pointer).ok_or(Error::NoInterface)
    }
    fn referenced(&self, _: &ServiceEnv<'_>, _: u32) -> bool {
        false
    }
    fn unbind(
        &self,
        _: &mut ServiceEnv<'_>,
        _: u32,
        _: &[u32],
        _: &mut Vec<u32>,
        _: &mut Vec<u64>,
    ) {
    }
    fn release(&self, env: &mut ServiceEnv<'_>, _: u32, _: &mut Vec<u32>, _: &mut Vec<u64>) {
        env.ext.get_mut::<Fixture>().held[1] -= 1;
    }
    fn present(
        &self,
        env: &mut ServiceEnv<'_>,
        _: u32,
        size: [u32; 2],
        serial: u64,
        _: bool,
        _: bool,
    ) -> Result<(bool, Option<u64>), Error> {
        let fixture = env.ext.get_mut::<Fixture>();
        fixture.presents.push((size, serial));
        Ok((true, Some(serial)))
    }
    #[cfg(feature = "gpu")]
    fn present_wake_generation(&self, _: &Ext) -> Option<u64> {
        None
    }
    #[cfg(feature = "gpu")]
    fn wait_for_present(
        &self,
        _: &mut ServiceEnv<'_>,
        _: u64,
        _: adv_machine::ServiceContinuation,
    ) -> ServiceOutcome {
        unreachable!("presents complete at once")
    }
    fn latency(&self, _: &ServiceEnv<'_>, _: u32) -> u32 {
        3
    }
    fn shared_adapter(
        &self,
        _: &ServiceEnv<'_>,
        _: u32,
    ) -> Result<crate::dxgi::caps::Adapter, Error> {
        Err(Error::Unsupported)
    }
    fn output(&self, _: &mut ServiceEnv<'_>, _: u32) -> Result<u32, Error> {
        Err(Error::NotFound)
    }
}

fn guest() -> (Guest, u32) {
    guest_with_references(u32::MAX)
}

/// A guest whose objects have at most `references` each, two of which belong
/// to the table and the address.
fn guest_with_references(references: u32) -> (Guest, u32) {
    guest_with_limits(adv_machine::ObjectLimits {
        references,
        ..Default::default()
    })
}

fn guest_with_limits(limits: adv_machine::ObjectLimits) -> (Guest, u32) {
    let mut m: adv_machine::Machine<JitCpu> = super::super::tests::machine_with_limits(limits);
    m.ext.insert(Fixture {
        caps: crate::dxgi::swap::tests::caps(),
        held: [0; 2],
        exhausted: false,
        presents: Vec::new(),
    });
    crate::dxgi::glue::install_swap_chains(
        &mut m,
        Services {
            reported_build: 19045,
            buffers: &Device,
            window: |_, _, window| {
                (window == WINDOW).then_some(Window {
                    client: [640, 480],
                    minimized: false,
                })
            },
            resize: |_, _, _, _| ServiceOutcome::Return(0),
            completed: None,
        },
    );
    let mut guest = Guest::new(m);
    let origin = ops::FactoryOrigin::Device;
    let factory = ops::create_factory(&mut host(&mut guest), origin, IID_IDXGIFACTORY1).unwrap();
    (guest, factory)
}

fn host(guest: &mut Guest) -> ServiceEnv<'_> {
    let parts = crate::win64::Host::parts(guest);
    ServiceEnv {
        context: parts.context,
        vm: parts.vm,
        services: parts.services,
        ext: parts.ext,
        thunk: parts.thunk,
    }
}

fn desc() -> SwapChainDesc64 {
    SwapChainDesc64 {
        mode: DXGI_MODE_DESC {
            Width: 320,
            Height: 200,
            Format: 28,
            ..Default::default()
        },
        samples: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        usage: 32,
        buffers: 2,
        _reserved: 0,
        window: wide_handle(WINDOW),
        windowed: 1,
        effect: 4,
        flags: 64,
        _padding: 0,
    }
}

fn modern() -> DXGI_SWAP_CHAIN_DESC1 {
    DXGI_SWAP_CHAIN_DESC1 {
        Width: 64,
        Height: 32,
        Format: 28,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: 32,
        BufferCount: 2,
        SwapEffect: 3,
        ..Default::default()
    }
}

fn factory_call(guest: &mut Guest, factory: u32, device: u32, desc: u64, out: u64) -> u32 {
    guest.call(
        "dxgi.dll",
        "IDXGIFactory7::CreateSwapChain",
        args![u64::from(factory), u64::from(device), desc, out],
    )
}

fn chain_guest() -> (Guest, u64) {
    let (mut guest, factory) = guest();
    guest.put(DESC, desc());
    assert_eq!(factory_call(&mut guest, factory, DEVICE, DESC, OUT), 0);
    let chain = guest.get::<u64>(OUT);
    (guest, chain)
}

fn hr(guest: &mut Guest, chain: u64, name: &str, arguments: &[Arg]) -> u32 {
    guest.method(chain, slot("IDXGISwapChain2", name), arguments)
}

#[test]
fn records_and_methods_match_the_windows_headers() {
    use std::mem::offset_of;
    assert_eq!(size_of::<SwapChainDesc64>(), 72);
    assert_eq!(offset_of!(SwapChainDesc64, window), 48);
    assert_eq!(offset_of!(SwapChainDesc64, windowed), 56);
    assert_eq!(size_of::<PresentParameters64>(), 32);
    assert_eq!(size_of::<AdapterDesc64>(), 304);
    assert_eq!(size_of::<AdapterDesc1_64>(), 312);
    assert_eq!(size_of::<AdapterDesc2_64>(), 320);
    assert_eq!(size_of::<OutputDesc64>(), 96);
    assert_eq!(size_of::<OutputDesc1_64>(), 152);
    let mut registry = Registry::default();
    crate::dxgi::register(&mut registry);
    // spec: PERS-EXPORT-2
    assert!(!registry.dynamic_available("dxgi.dll", "CreateDXGIFactory2"));
    assert!(crate::win64::lookup("dxgi.dll", "CreateDXGIFactory2").is_some());
    check_registered(&registry, "dxgi.dll", METHODS);
}

// spec: GFX-DXGI-1 GFX-DXGI-5
#[test]
fn versioned_factories_publish_the_win64_factory_interfaces() {
    let (mut guest, _) = guest();
    guest.put(IID, IID_IDXGIFACTORY7);
    for (flags, expected) in [(1, 0x887a_002d), (2, INVALID_ARG), (0, 0)] {
        guest.put(OUT, JUNK);
        assert_eq!(
            guest.call(DLL, "CreateDXGIFactory2", args![flags, IID, OUT]),
            expected
        );
        let factory = guest.get::<u64>(OUT);
        if expected == 0 {
            assert_eq!(guest.method(factory, 2, args![]), 0);
        } else {
            assert_eq!(factory, 0);
        }
    }
    assert_eq!(guest.call(DLL, "CreateDXGIFactory1", args![IID, OUT]), 0);
    let factory = guest.get::<u64>(OUT);
    assert_eq!(guest.method(factory, 2, args![]), 0);
}

// spec: GFX-DXGI-1
#[test]
fn a_64_bit_description_makes_a_chain_its_vtable_reaches() {
    let (mut guest, chain) = chain_guest();
    assert_eq!(hr(&mut guest, chain, "GetDesc", args![SCRATCH]), 0);
    let description = guest.get::<SwapChainDesc64>(SCRATCH);
    assert_eq!(
        bytemuck::bytes_of(&description),
        bytemuck::bytes_of(&desc())
    );
    // A window handle is sign-extended.
    assert_eq!(hr(&mut guest, chain, "GetHwnd", args![SCRATCH]), 0);
    assert_eq!(guest.get::<u64>(SCRATCH), 0xffff_ffff_8000_0011);

    guest.put(IID, [1u8; 16]);
    let buffer = |guest: &mut Guest, index: u32| {
        guest.put(OUT, JUNK);
        let hr = hr(guest, chain, "GetBuffer", args![index, IID, OUT]);
        (hr, guest.get::<u64>(OUT))
    };
    assert_eq!(buffer(&mut guest, 0), (0, u64::from(BUFFERS)));
    assert_eq!(buffer(&mut guest, 2), (INVALID_CALL, 0));
    guest.put(IID, [0u8; 16]);
    assert_eq!(buffer(&mut guest, 0), (0x8000_4002, 0));

    assert_eq!(hr(&mut guest, chain, "AddRef", args![]), 2);
    assert_eq!(hr(&mut guest, chain, "Release", args![]), 1);
}

// spec: GFX-DXGI-1
#[test]
fn creators_refuse_a_null_device_before_they_read_the_description() {
    let (mut guest, factory) = guest();
    for (device, expected) in [(0, INVALID_ARG), (DEVICE, INVALID_CALL)] {
        guest.put(OUT, JUNK);
        let hr = factory_call(&mut guest, factory, device, UNMAPPED, OUT);
        assert_eq!((hr, guest.get::<u64>(OUT)), (expected, 0));
    }
    guest.put(DESC, desc());
    let hr = factory_call(&mut guest, factory, DEVICE + 8, DESC, OUT);
    assert_eq!(hr, INVALID_ARG);
    let hr = factory_call(&mut guest, factory, DEVICE, DESC, UNMAPPED);
    assert_eq!(hr, INVALID_CALL);

    // The sixth and seventh arguments lie past the home space.
    guest.put(DESC, modern());
    let mut create = |window: u64, fullscreen: u64| {
        guest.put(OUT, JUNK);
        let (factory, device) = (u64::from(factory), u64::from(DEVICE));
        let arguments = args![factory, device, window, DESC, fullscreen, 0u64, OUT];
        let hr = guest.call(
            "dxgi.dll",
            "IDXGIFactory7::CreateSwapChainForHwnd",
            arguments,
        );
        (hr, guest.get::<u64>(OUT) != 0)
    };
    let window = wide_handle(WINDOW).0;
    assert_eq!(create(0, UNMAPPED), (INVALID_ARG, false));
    assert_eq!(create(window, UNMAPPED), (INVALID_CALL, false));
    // Bits no handle has are not dropped.
    let other = 1 << 32 | u64::from(WINDOW);
    assert_eq!(create(other, 0), (INVALID_CALL, false));
    assert_eq!(create(window, 0), (0, true));
}

// spec: GFX-DXGI-1, GFX-DXGI-5
#[test]
fn chain_state_changes_through_every_argument_kind() {
    let (mut guest, chain) = chain_guest();
    let color = [0.25f32, 0.5, 0.75, 1.0];
    guest.put(SCRATCH, color);
    assert_eq!(
        hr(&mut guest, chain, "SetBackgroundColor", args![SCRATCH]),
        0
    );
    let refused = hr(&mut guest, chain, "SetBackgroundColor", args![UNMAPPED]);
    assert_eq!(refused, INVALID_CALL);
    assert_eq!(hr(&mut guest, chain, "GetBackgroundColor", args![OUT]), 0);
    assert_eq!(guest.get::<[f32; 4]>(OUT), color);

    assert_eq!(
        hr(&mut guest, chain, "SetSourceSize", args![100u32, 50u32]),
        0
    );
    let out = args![OUT, OUT + 4];
    assert_eq!(hr(&mut guest, chain, "GetSourceSize", out), 0);
    assert_eq!(guest.get::<[u32; 2]>(OUT), [100, 50]);

    assert_eq!(hr(&mut guest, chain, "Present", args![0u32, 0u32]), 0);
    assert_eq!(guest.ext.get::<Fixture>().presents, [([100, 50], 1)]);
    assert_eq!(
        hr(&mut guest, chain, "Present", args![5u32, 0u32]),
        INVALID_CALL
    );
    let bad = args![0u32, 0u32, UNMAPPED];
    assert_eq!(hr(&mut guest, chain, "Present1", bad), INVALID_CALL);
    assert_eq!(guest.ext.get::<Fixture>().presents.len(), 1);
    assert_eq!(hr(&mut guest, chain, "GetLastPresentCount", args![OUT]), 0);
    assert_eq!(guest.get::<u32>(OUT), 1);
    // The flip-model chain has two buffers, but Present does not rotate them.
    guest.put(IID, [1u8; 16]);
    assert_eq!(hr(&mut guest, chain, "GetBuffer", args![0u32, IID, OUT]), 0);
    assert_eq!(guest.get::<u64>(OUT), u64::from(BUFFERS));

    let resize = args![0u32, 800u32, 600u32, 0i32, 64u32];
    assert_eq!(hr(&mut guest, chain, "ResizeBuffers", resize), 0);
    assert_eq!(hr(&mut guest, chain, "GetDesc1", args![SCRATCH]), 0);
    let resized = guest.get::<DXGI_SWAP_CHAIN_DESC1>(SCRATCH);
    assert_eq!((resized.Width, resized.Height), (800, 600));
}

// spec: GFX-DXGI-1
#[test]
fn the_receiver_must_be_a_chain() {
    let (mut guest, chain) = chain_guest();
    for this in [0, chain + 4, chain + 8, chain | 1 << 32] {
        let mut call = |name: &str| {
            let name = format!("IDXGISwapChain2::{name}");
            guest.call("dxgi.dll", &name, args![this, OUT, OUT])
        };
        assert_eq!(call("GetDesc"), INVALID_CALL, "{this:#x}");
        assert_eq!(call("Present"), INVALID_CALL, "{this:#x}");
        assert_eq!(call("Release"), 0, "{this:#x}");
    }
}

// spec: GFX-DXGI-1
#[test]
fn a_waitable_chain_returns_a_whole_handle() {
    let (mut guest, chain) = chain_guest();
    let name = "IDXGISwapChain2::GetFrameLatencyWaitableObject";
    let handle = guest.call64("dxgi.dll", name, args![chain]);
    let narrow = Handle64(handle).narrow().unwrap().0;
    assert!(host(&mut guest).services.objects.get(narrow).is_some());
    assert_ne!(narrow, 0);
}

// spec: GFX-DXGI-1
#[test]
fn creators_settle_their_factory_before_anything_else() {
    let (mut guest, chain) = chain_guest();
    // Nothing, no object, another object, and a factory's truncated address.
    let factory = ops::parent(&mut host(&mut guest), chain as u32, IID_IDXGIFACTORY1);
    let factory = u64::from(factory.unwrap());
    let references = ops::add_ref(&mut host(&mut guest), chain as u32);
    let (device, window) = (u64::from(DEVICE), wide_handle(WINDOW).0);
    for this in [0, 0x7000_0008, chain, factory | 1 << 32] {
        for (name, arguments) in [
            ("", args![this, device, DESC, OUT]),
            (
                "ForHwnd",
                args![this, device, window, DESC, 0u64, 0u64, OUT],
            ),
            ("ForCoreWindow", args![this, device, OUT, DESC, 0u64, OUT]),
            ("ForComposition", args![this, device, DESC, 0u64, OUT]),
        ] {
            guest.put(OUT, JUNK);
            let name = format!("IDXGIFactory7::CreateSwapChain{name}");
            let answer = guest.accesses("dxgi.dll", &name, arguments);
            assert_eq!(answer, (INVALID_CALL, 0), "{name} {this:#x}");
            assert_eq!(guest.get::<u64>(OUT), JUNK, "{name} {this:#x}");
        }
        // The call both conventions share refuses too, before it takes buffers.
        if let Ok(this) = u32::try_from(this) {
            let desc = desc().into();
            let created = chains::create_legacy(&mut host(&mut guest), this, DEVICE, desc);
            assert_eq!(created.unwrap_err().hresult(), INVALID_CALL, "{this:#x}");
        }
    }
    let after = ops::add_ref(&mut host(&mut guest), chain as u32);
    assert_eq!(after, references + 1);
    let factory = factory as u32;
    assert_eq!(factory_call(&mut guest, factory, DEVICE, DESC, OUT), 0);
}

// spec: GFX-DXGI-1
#[test]
fn a_chain_is_settled_before_its_caller_is_read() {
    let (mut guest, chain) = chain_guest();
    let factory = ops::parent(&mut host(&mut guest), chain as u32, IID_IDXGIFACTORY1);
    let factory = u64::from(factory.unwrap());
    for this in [0, chain + 8, factory] {
        for (name, arguments) in [
            ("Present1", args![this, 0u32, 0u32, DESC]),
            ("ResizeTarget", args![this, DESC]),
            ("SetBackgroundColor", args![this, DESC]),
            ("SetMatrixTransform", args![this, DESC]),
        ] {
            let name = format!("IDXGISwapChain2::{name}");
            let answer = guest.accesses("dxgi.dll", &name, arguments);
            assert_eq!(answer, (INVALID_CALL, 0), "{name} {this:#x}");
        }
    }
}

// spec: PROC-CLOCK-6
#[test]
fn a_vblank_wait_keeps_the_display_deadline() {
    let (mut guest, _) = guest();
    let env = &mut host(&mut guest);
    let output = ops::create(
        env,
        ops::VtableKind::Output,
        Kind::Output,
        None,
        [IID_IDXGIOBJECT],
    )
    .unwrap();
    assert!(matches!(
        ops::wait_vblank(env, output),
        ServiceOutcome::Return(0)
    ));
    assert!(!env.services.take_exact_deadline());
    env.ext.get_mut::<State>().provider.next_vblank =
        |_| Some(std::time::Duration::from_micros(16_667));
    assert!(matches!(
        ops::wait_vblank(env, output),
        ServiceOutcome::Block { .. }
    ));
    assert!(env.services.take_exact_deadline());
}

// spec: GFX-DXGI-1
#[test]
fn an_output_that_cannot_be_returned_is_not_retained() {
    let (mut guest, chain) = chain_guest();
    let env = &mut host(&mut guest);
    let output = ops::create(
        env,
        ops::VtableKind::Output,
        Kind::Output,
        None,
        [IID_IDXGIOBJECT],
    )
    .unwrap();
    chain_mut(env, chain as u32).unwrap().target = output;
    let references = |guest: &mut Guest| {
        let env = &mut host(guest);
        ops::add_ref(env, output);
        let ServiceOutcome::Return(count) = ops::release(env, output) else {
            panic!("a reference is released at once");
        };
        count
    };
    let before = references(&mut guest);
    // All eight bytes have to fit.
    for target in [UNMAPPED, UNMAPPED - 4] {
        let get = args![OUT, target];
        let refused = hr(&mut guest, chain, "GetFullscreenState", get);
        assert_eq!(refused, INVALID_CALL, "{target:#x}");
        assert_eq!(references(&mut guest), before, "{target:#x}");
    }
    let get = args![0u64, OUT];
    assert_eq!(hr(&mut guest, chain, "GetFullscreenState", get), 0);
    assert_eq!(guest.get::<u64>(OUT), u64::from(output));
    assert_eq!(references(&mut guest), before + 1);
}

fn references(env: &ServiceEnv<'_>, this: u32) -> u32 {
    let com = env.ext.get::<State>().com;
    let identity = com
        .identity::<Object>(&env.services.objects, this.into())
        .unwrap();
    com.references(&env.services.objects, identity).unwrap()
}

/// Take every reference `this` has left to give.
fn exhaust(env: &mut ServiceEnv<'_>, this: u32) {
    while ops::add_ref(env, this) != 0 {}
}

/// All that a failed call could leave behind: objects, references to the
/// device, buffers and references to `objects`.
fn owned(env: &ServiceEnv<'_>, objects: &[u32]) -> (usize, [usize; 2], Vec<u32>) {
    (
        env.services.objects.object_count(),
        env.ext.get::<Fixture>().held,
        objects.iter().map(|&this| references(env, this)).collect(),
    )
}

// spec: GFX-DXGI-1
#[test]
fn a_factory_without_a_reference_to_give_makes_nothing() {
    // With a limit of two a factory is born that way.
    for limit in [2, 8] {
        let (mut guest, factory) = guest_with_references(limit);
        exhaust(&mut host(&mut guest), factory);
        let before = owned(&host(&mut guest), &[factory]);
        assert_eq!(before.2, [limit - 1]);
        let (this, device) = (u64::from(factory), u64::from(DEVICE));
        let window = wide_handle(WINDOW).0;
        guest.put(DESC, desc());
        guest.put(SCRATCH, modern());
        for (name, arguments) in [
            ("", args![this, device, DESC, OUT]),
            (
                "ForHwnd",
                args![this, device, window, SCRATCH, 0u64, 0u64, OUT],
            ),
            ("ForComposition", args![this, device, SCRATCH, 0u64, OUT]),
        ] {
            guest.put(OUT, JUNK);
            let name = format!("IDXGIFactory7::CreateSwapChain{name}");
            let hr = guest.call("dxgi.dll", &name, arguments);
            assert_eq!((hr, guest.get::<u64>(OUT)), (OUT_OF_MEMORY, 0), "{name}");
            assert_eq!(owned(&host(&mut guest), &[factory]), before, "{name}");
        }
        let env = &mut host(&mut guest);
        let adapter = ops::enum_adapter(env, factory, crate::dxgi::caps::Adapter::Hardware);
        assert_eq!(adapter.unwrap_err().hresult(), OUT_OF_MEMORY);
        assert_eq!(owned(env, &[factory]), before);
        if limit > 2 {
            ops::release(env, factory);
            assert_eq!(factory_call(&mut guest, factory, DEVICE, DESC, OUT), 0);
            assert_eq!(guest.ext.get::<Fixture>().held, [1, 2]);
        }
    }
}

// spec: GFX-DXGI-1
#[test]
fn a_chain_that_cannot_be_finished_gives_back_its_parts() {
    let (mut guest, factory) = guest_with_references(8);
    let env = &mut host(&mut guest);
    let adapter = ops::enum_adapter(env, factory, crate::dxgi::caps::Adapter::Hardware).unwrap();
    let output = ops::enum_output(env, adapter, 0).unwrap();
    let kept = [factory, adapter, output];
    let before = owned(env, &kept);
    let composition = |env: &mut ServiceEnv<'_>| {
        chains::create_composition(env, factory, DEVICE, output, modern())
            .map_err(|error| error.hresult())
    };

    // No buffers, with the output it fills already retained.
    env.ext.get_mut::<Fixture>().exhausted = true;
    assert_eq!(composition(env), Err(OUT_OF_MEMORY));
    assert_eq!(owned(env, &kept), before);
    env.ext.get_mut::<Fixture>().exhausted = false;

    // Buffers and a window, but the output is somebody else's.
    env.ext.get_mut::<State>().output.owner = Some(Owner {
        claimant: 1,
        device: DEVICE,
        retained: false,
    });
    let mut full: DXGI_SWAP_CHAIN_DESC = desc().into();
    (full.Windowed, full.Flags) = (0, 0);
    let created = chains::create_legacy(env, factory, DEVICE, full);
    assert_eq!(created.unwrap_err().hresult(), UNAVAILABLE);
    assert_eq!(owned(env, &kept), before);
    assert!(env.ext.get::<State>().chains.is_empty());

    // The output has no reference to give.
    exhaust(env, output);
    let before = owned(env, &kept);
    assert_eq!(composition(env), Err(OUT_OF_MEMORY));
    assert_eq!(owned(env, &kept), before);
    ops::release(env, output);
    let chain = composition(env).unwrap();
    assert_eq!(chains::restrict_output(env, chain), Err(Error::OutOfMemory));
}

// spec: GFX-DXGI-1
#[test]
fn a_waitable_chain_needs_room_for_its_handle() {
    // The buffers of this fixture take no room, so the chain takes the last.
    let objects = host(&mut guest().0).services.objects.object_count() + 1;
    let (mut guest, factory) = guest_with_limits(adv_machine::ObjectLimits {
        objects,
        ..Default::default()
    });
    let before = owned(&host(&mut guest), &[factory]);
    guest.put(DESC, desc());
    guest.put(OUT, JUNK);
    let hr = factory_call(&mut guest, factory, DEVICE, DESC, OUT);
    assert_eq!((hr, guest.get::<u64>(OUT)), (OUT_OF_MEMORY, 0));
    assert_eq!(owned(&host(&mut guest), &[factory]), before);
    assert!(guest.ext.get::<State>().chains.is_empty());

    guest.put(DESC, SwapChainDesc64 { flags: 0, ..desc() });
    assert_eq!(factory_call(&mut guest, factory, DEVICE, DESC, OUT), 0);
}

// spec: GFX-DXGI-1
#[test]
fn an_output_or_adapter_without_a_reference_to_give_is_not_handed_out() {
    let (mut guest, factory) = guest_with_references(8);
    guest.put(DESC, desc());
    assert_eq!(factory_call(&mut guest, factory, DEVICE, DESC, OUT), 0);
    let chain = guest.get::<u64>(OUT) as u32;
    let env = &mut host(&mut guest);
    let adapter = ops::enum_adapter(env, factory, crate::dxgi::caps::Adapter::Hardware).unwrap();
    let output = ops::enum_output(env, adapter, 0).unwrap();
    exhaust(env, adapter);
    exhaust(env, output);
    let before = owned(env, &[adapter, output]);
    let refused = Err(Error::OutOfMemory);
    assert_eq!(ops::enum_output(env, adapter, 0), refused);

    // Only a chain without a waitable handle can fill an output.
    chain_mut(env, chain).unwrap().waitable = 0;
    let full = chains::change_fullscreen(env, chain, true, output);
    assert_eq!(full, Err(Error::OutOfMemory));
    assert!(env.ext.get::<State>().output.owner.is_none());
    let state = chains::chain(env, chain).unwrap();
    assert_eq!((state.fullscreen.Windowed, state.target), (1, 0));

    chain_mut(env, chain).unwrap().target = output;
    assert_eq!(chains::fullscreen_output(env, chain), refused);
    assert_eq!(owned(env, &[adapter, output]), before);
}

// spec: GFX-DXGI-1
#[test]
fn adapters_and_outputs_describe_themselves_in_64_bit_records() {
    let (mut guest, factory) = guest();
    let mut call = |name: &str, arguments: &[Arg]| guest.call("dxgi.dll", name, arguments);
    let factory = u64::from(factory);
    let first = args![factory, 0u32, OUT];
    assert_eq!(call("IDXGIFactory7::EnumAdapters1", first), 0);
    let beyond = args![factory, 99u32, OUT + 8];
    assert_eq!(call("IDXGIFactory7::EnumAdapters1", beyond), 0x887a_0002);
    let adapter = guest.get::<u64>(OUT);
    assert!(adapter != 0 && adapter >> 32 == 0);
    guest.put(SCRATCH, [JUNK; 40]);
    let describe = "IDXGIAdapter4::GetDesc1";
    assert_eq!(guest.call("dxgi.dll", describe, args![adapter, SCRATCH]), 0);
    // Three SIZE_Ts between the identity and the LUID, then flags.
    let sizes = guest.get::<[u64; 3]>(SCRATCH + 272);
    assert!(sizes.iter().all(|size| size >> 32 == 0), "{sizes:x?}");
    assert_eq!(guest.get::<u64>(SCRATCH + 312), JUNK);

    let first = args![adapter, 0u32, OUT];
    let outputs = guest.call("dxgi.dll", "IDXGIAdapter4::EnumOutputs", first);
    assert_eq!(outputs, 0);
    let output = guest.get::<u64>(OUT);
    let mut call = |name: &str, arguments: &[Arg]| {
        let arguments = [args![output], arguments].concat();
        let name = format!("IDXGIOutput6::{name}");
        guest.call("dxgi.dll", &name, &arguments)
    };
    assert_eq!(call("GetDesc", args![SCRATCH]), 0);
    let (count, modes) = (OUT + 8, SCRATCH + 0x100);
    let list = args![28u32, 0u32, count, 0u64];
    assert_eq!(call("GetDisplayModeList", list), 0);
    let list = args![28u32, 0u32, count, modes];
    let answers = [
        call("GetDisplayModeList", list),
        call("GetDisplayModeList", list),
    ];
    assert_eq!(answers, [0; 2]);
    let monitor = guest.get::<u64>(SCRATCH + 88);
    assert!(monitor != 0 && monitor != JUNK, "{monitor:#x}");
    let total = guest.get::<u32>(count);
    assert!(total > 0);
    let last = modes + 28 * u64::from(total - 1);
    assert_eq!(guest.get::<DXGI_MODE_DESC>(last).Format, 28);
    guest.put(count, total - 1);
    let short = guest.call(
        "dxgi.dll",
        "IDXGIOutput6::GetDisplayModeList",
        args![output, 28u32, 0u32, count, modes],
    );
    assert_eq!(short, Error::MoreData.hresult());
}

// spec: GFX-DXGI-1
#[test]
fn private_interfaces_are_64_bit_pointers() {
    let (mut guest, factory) = guest();
    let factory = u64::from(factory);
    let (size, data) = (OUT + 8, SCRATCH);
    let interface = SCRATCH + 0x100;
    let vtable = GuestPtr64::new(interface + 0x20);
    let counter = GuestPtr64::default();
    guest.put(interface, Header64 { vtable, counter });
    guest.put(interface + 0x20, [CALLBACK, CALLBACK + 1, CALLBACK + 2]);
    guest.put(IID, [0xfdu8; 16]);
    let set = "IDXGIFactory7::SetPrivateDataInterface";
    let get = "IDXGIFactory7::GetPrivateData";
    let expect = |guest: &mut Guest, name: &str, arguments: &[Arg], method: u64| {
        assert!(guest.outcome("dxgi.dll", name, arguments).is_none());
        let (code, given) = guest.entered_code();
        assert_eq!((code, given[0]), (CALLBACK + method, interface), "{name}");
        assert_eq!(guest.answer(5), Some(0), "{name}");
    };
    expect(&mut guest, set, args![factory, IID, interface], 1);
    let read = args![factory, IID, size, data];
    guest.put(size, 7u32);
    let short = guest.call("dxgi.dll", get, read);
    assert_eq!(short, Error::MoreData.hresult());
    assert_eq!(guest.get::<u32>(size), 8);
    guest.put(data, [JUNK; 2]);
    expect(&mut guest, get, read, 1);
    assert_eq!(guest.get::<[u64; 2]>(data), [interface, JUNK]);
    // Null takes the interface away.
    expect(&mut guest, set, args![factory, IID, 0u64], 2);
    let missing = guest.call("dxgi.dll", get, read);
    assert_eq!(missing, Error::NotFound.hresult());
}

/// The hardware adapter's output, and the adapter.
fn output(guest: &mut Guest, factory: u32) -> (u64, u64) {
    let first = args![u64::from(factory), 0u32, OUT];
    let name = "IDXGIFactory7::EnumAdapters1";
    assert_eq!(guest.call("dxgi.dll", name, first), 0);
    let adapter = guest.get::<u64>(OUT);
    let name = "IDXGIAdapter4::EnumOutputs";
    let first = args![adapter, 0u32, OUT];
    assert_eq!(guest.call("dxgi.dll", name, first), 0);
    (guest.get(OUT), adapter)
}

// spec: GFX-DXGI-1
#[test]
fn every_interface_has_a_64_bit_table() {
    let (mut guest, factory) = guest();
    let (output, adapter) = output(&mut guest, factory);
    guest.put(DESC, desc());
    assert_eq!(factory_call(&mut guest, factory, DEVICE, DESC, OUT), 0);
    let chain = guest.get::<u64>(OUT);
    for (this, iid) in [
        (u64::from(factory), IID_IDXGIFACTORY1),
        (adapter, IID_IDXGIOBJECT),
        (output, IID_IDXGIOBJECT),
        (chain, IID_IDXGIOBJECT),
    ] {
        let before = guest.check_interface(this);
        guest.put(IID, iid);
        guest.put(OUT, JUNK);
        assert_eq!(guest.method(this, 0, args![IID, OUT]), 0);
        let alias = guest.get::<u64>(OUT);
        assert_eq!(guest.check_interface(alias), before + 1);
        assert_eq!(guest.method(alias, 2, &[]), before);
        // A reference an output has no room for is not taken.
        let fixed = guest.read_only(JUNK);
        assert_ne!(guest.method(this, 0, args![IID, fixed]), 0);
        assert_eq!(guest.check_interface(this), before);
    }
}

// spec: GFX-DXGI-1
#[test]
fn a_duplication_nobody_can_get_leaves_the_output_free() {
    let (mut guest, factory) = guest();
    let (output, _) = output(&mut guest, factory);
    let fixed = guest.read_only(JUNK);
    let before = owned(&host(&mut guest), &[output as u32]);
    let duplicate = |guest: &mut Guest, out: u64| {
        let duplicate = args![output, u64::from(DEVICE), out];
        guest.call("dxgi.dll", "IDXGIOutput6::DuplicateOutput", duplicate)
    };
    for out in [fixed, UNMAPPED, 0] {
        assert_ne!(duplicate(&mut guest, out), 0);
        assert_eq!(owned(&host(&mut guest), &[output as u32]), before);
    }
    assert_eq!(duplicate(&mut guest, OUT), 0);
    let duplicate = guest.get::<u64>(OUT);
    guest.check_interface(duplicate);
}

// spec: GFX-DXGI-1
#[cfg(feature = "gpu")]
#[test]
fn a_frame_that_is_yet_to_come_is_waited_for() {
    use crate::win64::settle;
    use adv_machine::{Resume, Wait, WakeReason};
    let (mut guest, factory) = guest();
    let (output, _) = output(&mut guest, factory);
    let name = "IDXGIOutput6::DuplicateOutput";
    let duplicate = args![output, u64::from(DEVICE), OUT];
    assert_eq!(guest.call("dxgi.dll", name, duplicate), 0);
    let duplication = guest.get::<u64>(OUT);
    // A capture whose frame never comes.
    let (_frames, capture) = std::sync::mpsc::channel();
    let env = &mut host(&mut guest);
    let Kind::Duplication(state) = &mut ops::object_mut(env, duplication as u32).unwrap().kind
    else {
        unreachable!()
    };
    state.capture = Some(((0, 0), capture));

    let (info, out) = (SCRATCH, OUT);
    let start = env.services.clock.now_us();
    guest.put(out, JUNK);
    let acquire = args![duplication, 2u32, info, out];
    let name = "IDXGIOutputDuplication::AcquireNextFrame";
    let mut outcome = guest.outcome("dxgi.dll", name, acquire);
    // It looks again each millisecond, up to the time its caller gave it.
    for passed in [1000, 2000] {
        let Some(ServiceOutcome::Block { wait, then, .. }) = outcome else {
            panic!("a frame is there before it is made");
        };
        assert!(matches!(wait, Wait::Until(at) if at == start + passed));
        assert_eq!(guest.get::<u64>(out), 0);
        let env = &mut host(&mut guest);
        env.services.clock.advance_to(start + passed);
        let resumed = then(env, Resume::Woke(WakeReason::Timeout));
        outcome = settle(&mut guest, resumed);
    }
    assert!(outcome.is_none());
    let answer = guest.state.regs[adv_abi::guest::ms_x64::Gpr::Rax as usize];
    assert_eq!(answer as u32, Error::WaitTimeout.hresult());
}

// spec: GFX-DXGI-1
#[test]
fn guest_code_finds_the_private_data_it_is_asked_to_count() {
    let (mut guest, factory) = guest();
    let factory = u64::from(factory);
    let (size, data, interface) = (OUT + 8, SCRATCH, SCRATCH + 0x100);
    let vtable = GuestPtr64::new(interface + 0x20);
    let counter = GuestPtr64::default();
    guest.put(interface, Header64 { vtable, counter });
    guest.put(interface + 0x20, [CALLBACK; 3]);
    guest.put(IID, [0xfdu8; 16]);
    let set = args![factory, IID, interface];
    let name = "IDXGIFactory7::SetPrivateDataInterface";
    assert!(guest.outcome("dxgi.dll", name, set).is_none());
    assert_eq!(guest.answer(2), Some(0));

    guest.put(size, 16u32);
    guest.put(data, [JUNK; 2]);
    let get = args![factory, IID, size, data];
    let name = "IDXGIFactory7::GetPrivateData";
    assert!(guest.outcome("dxgi.dll", name, get).is_none());
    assert_eq!(guest.entered_code().0, CALLBACK);
    // Its AddRef finds both outputs written, and what it leaves there stays.
    assert_eq!(guest.get::<u32>(size), 8);
    assert_eq!(guest.get::<[u64; 2]>(data), [interface, JUNK]);
    guest.put(size, 99u32);
    guest.put(data, [1u64, 2]);
    assert_eq!(guest.answer(3), Some(0));
    assert_eq!(guest.get::<u32>(size), 99);
    assert_eq!(guest.get::<[u64; 2]>(data), [1, 2]);
}

// spec: GFX-DXGI-1
#[test]
fn native_factory_adapter_output_and_swap_chain_private_data_match_win32() {
    let (mut guest, factory) = guest();
    let factory = u64::from(factory);

    // Legacy CreateDXGIFactory rejects IDXGIFactory1 and accepts IDXGIFactory.
    guest.put(IID, IID_IDXGIFACTORY1);
    guest.put(OUT, JUNK);
    assert_eq!(
        guest.call(DLL, "CreateDXGIFactory", args![IID, OUT]),
        Error::NoInterface.hresult()
    );
    assert_eq!(guest.get::<u64>(OUT), 0);
    guest.put(IID, IID_IDXGIFACTORY);
    assert_eq!(guest.call(DLL, "CreateDXGIFactory", args![IID, OUT]), 0);
    let legacy = guest.get::<u64>(OUT);
    assert_eq!(guest.method(legacy, 2, args![]), 0);

    // Window association, feature support, WARP & LUID enumeration.
    let window = wide_handle(7).0;
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIFactory7::MakeWindowAssociation",
            args![factory, window, 1u32]
        ),
        0
    );
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIFactory7::GetWindowAssociation",
            args![factory, OUT]
        ),
        0
    );
    assert_eq!(guest.get::<u64>(OUT), window);
    assert_eq!(
        guest.call(DLL, "IDXGIFactory7::IsCurrent", args![factory]),
        1
    );
    assert_eq!(
        guest.call(DLL, "IDXGIFactory7::GetCreationFlags", args![factory]),
        0
    );
    guest.put(OUT, 77u32);
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIFactory7::CheckFeatureSupport",
            args![factory, 0i32, OUT, 4u32]
        ),
        0
    );
    assert_eq!(guest.get::<u32>(OUT), 0);

    guest.put(IID, IID_IDXGIADAPTER4);
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIFactory7::EnumWarpAdapter",
            args![factory, IID, OUT]
        ),
        0
    );
    let warp = guest.get::<u64>(OUT);
    assert_eq!(
        guest.call(DLL, "IDXGIAdapter4::GetDesc3", args![warp, SCRATCH]),
        0
    );
    let desc3 = guest.get::<AdapterDesc2_64>(SCRATCH);
    assert_eq!(desc3.flags, 2);
    let luid = u64::from(desc3.base.adapter_luid.LowPart)
        | (u64::from(desc3.base.adapter_luid.HighPart as u32) << 32);
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIFactory7::EnumAdapterByLuid",
            args![factory, luid, IID, OUT]
        ),
        0
    );
    let by_luid = guest.get::<u64>(OUT);
    assert_eq!(guest.method(by_luid, 2, args![]), 0);
    assert_eq!(guest.method(warp, 2, args![]), 0);

    // Output Desc1, closest mode, composition support, overlay support.
    let (out_iface, adapter) = output(&mut guest, factory as u32);
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIAdapter4::QueryVideoMemoryInfo",
            args![adapter, 0u32, 0u32, SCRATCH]
        ),
        0
    );
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIAdapter4::SetVideoMemoryReservation",
            args![adapter, 0u32, 0u32, 0u64]
        ),
        0
    );
    assert_eq!(
        guest.call(DLL, "IDXGIOutput6::GetDesc1", args![out_iface, SCRATCH]),
        0
    );
    let odesc1 = guest.get::<OutputDesc1_64>(SCRATCH);
    assert_eq!(odesc1.bits_per_color, 8);
    assert_ne!(odesc1.base.monitor.0, 0);
    guest.put(OUT, 99u32);
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIOutput6::CheckHardwareCompositionSupport",
            args![out_iface, OUT]
        ),
        0
    );
    assert_eq!(guest.get::<u32>(OUT), 0);
    assert_eq!(
        guest.call(
            DLL,
            "IDXGIOutput6::GetFrameStatistics",
            args![out_iface, SCRATCH]
        ),
        Error::FrameStatisticsDisjoint.hresult()
    );

    // SwapChain private data bytes & guest interface released on object destruction.
    guest.put(DESC, desc());
    assert_eq!(
        factory_call(&mut guest, factory as u32, DEVICE, DESC, OUT),
        0
    );
    let chain = guest.get::<u64>(OUT);
    guest.put(IID, [0xaau8; 16]);
    guest.put(SCRATCH, 0x1234_5678u32);
    assert_eq!(
        guest.call(
            DLL,
            "IDXGISwapChain2::SetPrivateData",
            args![chain, IID, 4u32, SCRATCH]
        ),
        0
    );
    guest.put(OUT, 4u32);
    guest.put(SCRATCH + 0x10, 0u32);
    assert_eq!(
        guest.call(
            DLL,
            "IDXGISwapChain2::GetPrivateData",
            args![chain, IID, OUT, SCRATCH + 0x10]
        ),
        0
    );
    assert_eq!(guest.get::<u32>(SCRATCH + 0x10), 0x1234_5678);

    // Releasing an object with a stored 64-bit private interface releases that interface.
    let interface = SCRATCH + 0x100;
    let vtable = GuestPtr64::new(interface + 0x20);
    let counter = GuestPtr64::default();
    guest.put(interface, Header64 { vtable, counter });
    guest.put(interface + 0x20, [CALLBACK, CALLBACK + 1, CALLBACK + 2]);
    guest.put(IID, [0xbbu8; 16]);
    assert_eq!(
        guest.call(DLL, "CreateDXGIFactory", args![IID, OUT]),
        Error::NoInterface.hresult()
    );
    guest.put(IID, IID_IDXGIFACTORY);
    assert_eq!(guest.call(DLL, "CreateDXGIFactory", args![IID, OUT]), 0);
    let temp = guest.get::<u64>(OUT);
    guest.put(IID, [0xbbu8; 16]);
    assert!(
        guest
            .outcome(
                DLL,
                "IDXGIFactory7::SetPrivateDataInterface",
                args![temp, IID, interface]
            )
            .is_none()
    );
    assert_eq!(guest.entered_code().0, CALLBACK + 1);
    assert_eq!(guest.answer(2), Some(0));
    assert!(
        guest
            .outcome(DLL, "IDXGIFactory7::Release", args![temp])
            .is_none()
    );
    assert_eq!(guest.entered_code().0, CALLBACK + 2);
    assert_eq!(guest.answer(1), Some(0));
}
