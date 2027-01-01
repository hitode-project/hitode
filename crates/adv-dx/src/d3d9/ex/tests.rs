use super::*;
use crate::d3d9::stretch::tests::{Fixture, env};

fn factory(f: &mut Fixture) -> u32 {
    let out = f.packet(0u32);
    f.okay("Direct3DCreate9Ex", &[32, out]);
    f.m.cpu.read_u32(out).unwrap()
}

fn parameters() -> D3DPRESENT_PARAMETERS {
    D3DPRESENT_PARAMETERS {
        BackBufferWidth: 16,
        BackBufferHeight: 12,
        BackBufferFormat: 22,
        SwapEffect: 1,
        Windowed: 1,
        ..Default::default()
    }
}

// spec: GFX-D3D9-3, GFX-SWAP-1
#[test]
fn fullscreen_modes_match_the_factory_device_and_implicit_chain() {
    let mut f = Fixture::new();
    f.m.ext.get_mut::<State>().provider.visible = |_, _, _, _| Some(true);
    let factory = factory(&mut f);
    let out = f.packet(0u64);
    f.okay("IDirect3D9Ex::GetAdapterLUID", &[factory, 0, out]);
    assert_eq!(GuestPtr::<u64>::new(out).read(&f.m.cpu).unwrap(), 1);
    f.m.cpu.write_u32(out, 0).unwrap();
    f.okay(
        "IDirect3D9Ex::GetAdapterDisplayModeEx",
        &[factory, 0, 0, out],
    );
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 1);
    let filter = f.packet([12u32, 22, 0]);
    let interlaced = f.packet([12u32, 22, 2]);
    let count = "IDirect3D9Ex::GetAdapterModeCountEx";
    assert!(matches!(f.call(count, &[factory, 0, filter]), Outcome::Return(n) if n > 1));
    f.okay(count, &[factory, 0, interlaced]);
    let mode = f.packet([0u32; 6]);
    let enumerate = "IDirect3D9Ex::EnumAdapterModesEx";
    assert!(matches!(
        f.call(enumerate, &[factory, 0, filter, 1, mode]),
        Outcome::Return(INVALID)
    ));
    f.m.cpu.write_u32(mode, 24).unwrap();
    f.okay(enumerate, &[factory, 0, filter, 1, mode]);
    let read = |f: &Fixture| GuestPtr::<[u32; 6]>::new(mode).read(&f.m.cpu).unwrap();
    assert_eq!(read(&f), [24, 640, 480, 60, 22, 1]);
    let input = f.packet(D3DPRESENT_PARAMETERS {
        BackBufferWidth: 640,
        BackBufferHeight: 480,
        Windowed: 0,
        ..parameters()
    });
    let create = "IDirect3D9Ex::CreateDeviceEx";
    assert!(matches!(
        f.call(create, &[factory, 0, 1, 0x7788, 0x44, input, 0, out]),
        Outcome::Return(INVALID)
    ));
    f.okay(create, &[factory, 0, 1, 0x7788, 0x44, input, mode, out]);
    let d = f.m.cpu.read_u32(out).unwrap();
    f.okay("IDirect3DDevice9::GetSwapChain", &[d, 0, out]);
    let chain = f.m.cpu.read_u32(out).unwrap();
    let iid = f.packet([0x91886cafu32, 0x4d2e1c3d, 0x4c3eaba0, 0x03338d7d]);
    f.okay("IDirect3DSwapChain9::QueryInterface", &[chain, iid, out]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), chain);
    f.m.with_service_env(|e| release(e, chain));
    f.okay(
        "IDirect3D9Ex::GetAdapterDisplayModeEx",
        &[factory, 0, mode, out],
    );
    assert_eq!(read(&f), [24, 640, 480, 60, 22, 1]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 1);
    f.okay("IDirect3DDevice9Ex::GetDisplayModeEx", &[d, 0, mode, 0]);
    assert_eq!(read(&f)[1], 640);
    f.okay(
        "IDirect3DDevice9Ex::PresentEx",
        &[d, 0, 0, 0, 0, DONOTFLIP | DONOTWAIT],
    );
    f.okay("IDirect3DSwapChain9Ex::GetLastPresentCount", &[chain, out]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 0);
    let windowed = f.packet(parameters());
    let reset = "IDirect3DDevice9Ex::ResetEx";
    assert!(matches!(
        f.call(reset, &[d, windowed, mode]),
        Outcome::Return(INVALID)
    ));
    f.okay("IDirect3DDevice9::TestCooperativeLevel", &[d]);
    assert!(matches!(
        f.call("IDirect3DDevice9Ex::CheckDeviceState", &[d, 0]),
        Outcome::Return(DEVICE_LOST)
    ));
    f.okay(reset, &[d, windowed, 0]);
    f.okay("IDirect3DDevice9Ex::CheckDeviceState", &[d, 0]);
    f.okay("IDirect3DSwapChain9Ex::GetDisplayModeEx", &[chain, mode, 0]);
    assert_eq!(read(&f), [24, 16, 12, 60, 22, 1]);
    assert!(matches!(
        f.call(reset, &[d, input, mode]),
        Outcome::Return(INVALID)
    ));
    f.okay(enumerate, &[factory, 0, filter, 1, mode]);
    f.okay(reset, &[d, input, mode]);
    for ptr in [chain, d, factory] {
        assert_eq!(f.m.with_service_env(|e| release(e, ptr)), 0);
    }
}

// spec: GFX-D3D9-3, GFX-SHADER-4
#[test]
fn reset_keeps_default_resources_and_render_state_but_rebinds_the_new_backbuffer() {
    let mut f = Fixture::new();
    let factory = factory(&mut f);
    let out = f.packet(0u32);
    let input = f.packet(D3DPRESENT_PARAMETERS {
        Flags: 1,
        ..parameters()
    });
    f.okay(
        "IDirect3D9Ex::CreateDeviceEx",
        &[factory, 0, 1, 0x7788, 0x44, input, 0, out],
    );
    let d = f.m.cpu.read_u32(out).unwrap();
    f.okay("IDirect3DDevice9::GetBackBuffer", &[d, 0, 0, 0, out]);
    let old = f.m.cpu.read_u32(out).unwrap();
    f.okay(
        "IDirect3DDevice9Ex::CreateRenderTargetEx",
        &[d, 16, 12, 22, 0, 0, 0, out, 0, 0],
    );
    let rt = f.m.cpu.read_u32(out).unwrap();
    f.okay(
        "IDirect3DDevice9Ex::CreateDepthStencilSurfaceEx",
        &[d, 16, 12, 75, 0, 0, 0, out, 0, 0],
    );
    let depth = f.m.cpu.read_u32(out).unwrap();
    f.okay(
        "IDirect3DDevice9Ex::CreateOffscreenPlainSurfaceEx",
        &[d, 16, 12, 22, 0, out, 0, 0],
    );
    let plain = f.m.cpu.read_u32(out).unwrap();
    assert!(matches!(
        f.call(
            "IDirect3DDevice9Ex::CreateOffscreenPlainSurfaceEx",
            &[d, 16, 12, 22, 0, out, 0, 1]
        ),
        Outcome::Return(INVALID)
    ));
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 0);
    f.okay("IDirect3DDevice9::SetRenderTarget", &[d, 0, rt]);
    f.okay("IDirect3DDevice9::SetRenderState", &[d, 27, 1]);
    let viewport = f.packet([1, 2, 4, 5, 0.25f32.to_bits(), 0.75f32.to_bits()]);
    f.okay("IDirect3DDevice9::SetViewport", &[d, viewport]);
    let lock = f.packet([0u32; 2]);
    f.okay("IDirect3DSurface9::LockRect", &[old, lock, 0, 0]);
    let next = f.packet(D3DPRESENT_PARAMETERS {
        BackBufferWidth: 32,
        ..parameters()
    });
    f.okay("IDirect3DDevice9Ex::ResetEx", &[d, next, 0]);
    f.okay("IDirect3DSurface9::UnlockRect", &[old]);
    f.okay("IDirect3DSurface9::LockRect", &[old, lock, 0, 0x10]);
    f.okay("IDirect3DSurface9::UnlockRect", &[old]);
    f.okay("IDirect3DDevice9::GetRenderState", &[d, 27, out]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 1);
    f.okay("IDirect3DDevice9::GetViewport", &[d, viewport]);
    assert_eq!(
        GuestPtr::<[u32; 6]>::new(viewport).read(&f.m.cpu).unwrap(),
        [0, 0, 32, 12, 0.25f32.to_bits(), 0.75f32.to_bits()]
    );
    f.okay("IDirect3DDevice9::GetRenderTarget", &[d, 0, out]);
    let new = f.m.cpu.read_u32(out).unwrap();
    assert_ne!(old, new);
    for (ptr, width) in [(old, 16), (new, 32), (rt, 16), (plain, 16)] {
        let surface =
            f.m.with_service_env(|e| resources::resource(e, ptr).unwrap().surface.unwrap());
        assert_eq!(
            (f.m.ext.get::<State>().provider.target)(&f.m.ext, surface)
                .unwrap()
                .image
                .width(),
            width
        );
    }
    f.okay("IDirect3DDevice9::SetDepthStencilSurface", &[d, depth]);
    for ptr in [old, new, rt, depth, plain, d, factory] {
        assert_eq!(f.m.with_service_env(|e| release(e, ptr)), 0);
    }
}

// spec: GFX-PACE-1, GFX-SWAP-1, GFX-D3D9-3
#[test]
fn nonblocking_presents_share_the_frame_budget_and_count_only_successes() {
    let mut f = Fixture::new();
    let factory = factory(&mut f);
    let out = f.packet(0u32);
    let input = f.packet(parameters());
    f.okay(
        "IDirect3D9Ex::CreateDeviceEx",
        &[factory, 0, 1, 0x7788, 0x44, input, 0, out],
    );
    let d = f.m.cpu.read_u32(out).unwrap();
    f.okay("IDirect3DDevice9::GetSwapChain", &[d, 0, out]);
    let chain = f.m.cpu.read_u32(out).unwrap();
    let state = &mut f.m.ext.get_mut::<State>().provider;
    state.visible = |_, _, hwnd, _| Some(hwnd == 0x7788);
    state.present = |_, _, _, _, _| Ok(1);
    state.present_copy = state.present;
    state.repeat = |_, _| Ok(2);
    let check = "IDirect3DDevice9Ex::CheckDeviceState";
    f.okay(check, &[d, 0x7788]);
    assert!(matches!(f.call(check, &[d, 12]), Outcome::Return(OCCLUDED)));
    let now = f.m.sys.clock.now_us();
    assert!(matches!(
        f.call("IDirect3DDevice9Ex::WaitForVBlank", &[d, 0]),
        Outcome::Block {
            wait: Wait::Until(time),
            ..
        } if time == now + 16_667
    ));
    let set = "IDirect3DDevice9Ex::SetMaximumFrameLatency";
    for (value, expected) in [(1, 1), (30, 30), (0, 3)] {
        f.okay(set, &[d, value]);
        f.okay("IDirect3DDevice9Ex::GetMaximumFrameLatency", &[d, out]);
        assert_eq!(f.m.cpu.read_u32(out).unwrap(), expected);
    }
    assert!(matches!(f.call(set, &[d, 31]), Outcome::Return(INVALID)));
    let pause = adv_device::gpu::test_support::pause_submissions(
        f.m.ext.get::<State>().gpu.as_ref().unwrap(),
    )
    .unwrap();
    let present = "IDirect3DDevice9Ex::PresentEx";
    let args = [d, 0, 0, 0, 0, DONOTWAIT];
    assert!(matches!(
        f.call(present, &args),
        Outcome::Return(STILL_DRAWING)
    ));
    drop(pause);
    // A provider may become busy after the initial budget check.
    f.okay("IDirect3DDevice9::Clear", &[d, 0, 0, 1, 0xff123456, 0, 0]);
    // Simulate worker backpressure after admission but before the Clear executes.
    let before = f.m.ext.get::<State>().frames.submissions;
    let pause = adv_device::gpu::test_support::pause_submissions(
        f.m.ext.get::<State>().gpu.as_ref().unwrap(),
    )
    .unwrap();
    let result = f.m.with_service_env(|e| {
        let (owner, device) = device_with_id(e, d).unwrap();
        let surface = device.chain.surface;
        recording::try_present(e, owner, |env| {
            recording::present_operation(
                env,
                owner,
                swapchain::SwapTarget::Implicit,
                0x7788,
                surface,
                None,
                None,
                None,
            )
        })
    });
    assert!(matches!(result, ServiceOutcome::Return(STILL_DRAWING)));
    assert_eq!(f.m.ext.get::<State>().frames.submissions, before);
    drop(pause);
    let provider = &mut f.m.ext.get_mut::<State>().provider;
    provider.present_copy = |_, _, _, _, _| Err(Error::Busy);
    assert!(matches!(
        f.call(present, &args),
        Outcome::Return(STILL_DRAWING)
    ));
    assert!(f.m.ext.get::<State>().pending.is_empty());
    assert_eq!(f.m.ext.get::<State>().frames.submissions, before + 1);
    let provider = &mut f.m.ext.get_mut::<State>().provider;
    provider.present_copy = provider.present;
    f.okay(present, &args);
    assert_eq!(f.m.ext.get::<State>().frames.submissions, before + 1);
    assert!(matches!(
        f.call(
            "IDirect3DSwapChain9::Present",
            &[chain, 0, 0, 0, 0, DONOTWAIT]
        ),
        Outcome::Return(STILL_DRAWING)
    ));
    f.okay("IDirect3DSwapChain9Ex::GetLastPresentCount", &[chain, out]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 1);
    // A hidden window can still supply the compositor's base image.
    f.m.ext.get_mut::<State>().provider.visible = |_, _, _, surface| Some(surface.is_some());
    assert!(matches!(
        f.call(check, &[d, 0x7788]),
        Outcome::Return(OCCLUDED)
    ));
    let outcome = f.call(present, &[d, 0, 0, 0, 0, 0]);
    let Outcome::Block {
        wait: Wait::Until(_),
        then,
        ..
    } = outcome
    else {
        panic!("base image should still be paced")
    };
    let result = then(
        &mut env(&mut f.m),
        adv_machine::Resume::Woke(adv_machine::WakeReason::Timeout),
    );
    assert!(matches!(result, Outcome::Return(OCCLUDED)));
    for ptr in [chain, d, factory] {
        assert_eq!(f.m.with_service_env(|e| release(e, ptr)), 0);
    }
}

// spec: GFX-D3D9-3, GFX-SWAP-1
#[test]
fn fullscreen_ownership_prevents_another_device_from_publishing() {
    let mut f = Fixture::new();
    f.m.ext.get_mut::<State>().provider.visible = |_, _, _, _| Some(true);
    let factory = factory(&mut f);
    let out = f.packet(0u32);
    let input = f.packet(parameters());
    let create = "IDirect3D9Ex::CreateDeviceEx";
    f.okay(create, &[factory, 0, 1, 0x7788, 0x44, input, 0, out]);
    let windowed = f.m.cpu.read_u32(out).unwrap();
    let full = f.packet(D3DPRESENT_PARAMETERS {
        Windowed: 0,
        BackBufferWidth: 640,
        BackBufferHeight: 480,
        ..parameters()
    });
    let mode = f.packet([24u32, 640, 480, 60, 22, 1]);
    f.okay(create, &[factory, 0, 1, 0x7799, 0x44, full, mode, out]);
    let owner = f.m.cpu.read_u32(out).unwrap();
    let query = "IDirect3DDevice9Ex::GetDisplayModeEx";
    f.okay(query, &[windowed, 0, 0, out]);
    assert_eq!(f.m.cpu.read_u32(out).unwrap(), 1);
    let current = f.packet([24u32, 0, 0, 0, 0, 0]);
    f.okay(query, &[windowed, 0, current, 0]);
    assert_eq!(f.m.cpu.read_u32(current + 4).unwrap(), 640);
    let check = "IDirect3DDevice9Ex::CheckDeviceState";
    assert!(matches!(
        f.call(check, &[windowed, 0]),
        Outcome::Return(OCCLUDED)
    ));
    // The fixture traps unexpected publications.
    assert!(matches!(
        f.call("IDirect3DDevice9Ex::PresentEx", &[windowed, 0, 0, 0, 0, 0]),
        Outcome::Return(OCCLUDED)
    ));
    assert_eq!(f.m.with_service_env(|e| release(e, owner)), 0);
    f.okay(check, &[windowed, 0]);
    f.okay(query, &[windowed, 0, current, 0]);
    assert_eq!(f.m.cpu.read_u32(current + 4).unwrap(), 16);
    for ptr in [windowed, factory] {
        assert_eq!(f.m.with_service_env(|e| release(e, ptr)), 0);
    }
}

// spec: GFX-D3D9-3
#[test]
fn ex_backbuffer_count_is_independent_of_the_frame_latency_limit() {
    let mut f = Fixture::new();
    let factory = factory(&mut f);
    let out = f.packet(0u32);
    let create = "IDirect3D9Ex::CreateDeviceEx";
    let bad = f.packet(D3DPRESENT_PARAMETERS {
        BackBufferCount: 31,
        ..parameters()
    });
    assert!(matches!(
        f.call(create, &[factory, 0, 1, 0x7788, 0x44, bad, 0, out]),
        Outcome::Return(INVALID)
    ));
    let input = f.packet(D3DPRESENT_PARAMETERS {
        BackBufferCount: 30,
        ..parameters()
    });
    f.okay(create, &[factory, 0, 1, 0x7788, 0x44, input, 0, out]);
    let device = f.m.cpu.read_u32(out).unwrap();
    f.okay("IDirect3DDevice9::GetBackBuffer", &[device, 0, 29, 0, out]);
    let last = f.m.cpu.read_u32(out).unwrap();
    let flip = f.packet(D3DPRESENT_PARAMETERS {
        SwapEffect: 2,
        BackBufferCount: 4,
        ..parameters()
    });
    f.okay("IDirect3DDevice9Ex::ResetEx", &[device, flip, 0]);
    f.okay("IDirect3DDevice9::GetBackBuffer", &[device, 0, 3, 0, out]);
    let current = f.m.cpu.read_u32(out).unwrap();
    for ptr in [current, last, device, factory] {
        assert_eq!(f.m.with_service_env(|e| release(e, ptr)), 0);
    }
}
