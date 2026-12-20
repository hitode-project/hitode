//! The implicit swap chain shares the device's presentation and backbuffer state.
use super::*;
use adv_abi::types::{D3DDISPLAYMODE, D3DDISPLAYMODEEX};

pub(super) const IID_SWAP_CHAIN: Iid = [
    0xf2, 0x50, 0x49, 0x79, 0xfc, 0xad, 0x8a, 0x45, 0x90, 0x5e, 0x10, 0xa1, 0x0b, 0x0b, 0x50, 0x3b,
];

const IID_SWAP_CHAIN_EX: Iid = [
    0xaf, 0x6c, 0x88, 0x91, 0x3d, 0x1c, 0x2e, 0x4d, 0xa0, 0xab, 0x3e, 0x4c, 0x7d, 0x8d, 0x33, 0x03,
];

pub(super) fn register(registry: &mut Registry) {
    for api in [
        get_ABI,
        additional_ABI,
        chain_query_ABI,
        chain_add_ref_ABI,
        chain_release_ABI,
        chain_present_ABI,
        back_buffer_ABI,
        display_ABI,
        display_ex_ABI,
        present_count_ABI,
        parameters_ABI,
        raster_ABI,
        front_ABI,
        get_device_ABI,
    ] {
        registry.register(api);
    }
}
unknown!(
    chain_query,
    chain_add_ref,
    chain_release,
    "IDirect3DSwapChain9::QueryInterface",
    "IDirect3DSwapChain9::AddRef",
    "IDirect3DSwapChain9::Release"
);
fn owner(env: &Env<'_>, pointer: u32) -> Option<Id> {
    match com(env).get::<Payload>(&env.sys.objects, pointer)? {
        Payload::SwapChain(owner) => Some(*owner),
        _ => None,
    }
}
fn device_pointer(env: &Env<'_>, pointer: u32) -> Option<GuestPtr<()>> {
    com(env)
        .canonical(&env.sys.objects, owner(env, pointer)?)
        .map(GuestPtr::new)
}
#[win32(d3d9, name = "IDirect3DDevice9::GetSwapChain", level = implement)]
fn get(env: &mut Env<'_>, this: GuestPtr<()>, index: u32, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let Some(d) = device(env, this.addr()) else {
        return INVALID;
    };
    if index != 0 {
        return INVALID;
    }
    let owner = com(env)
        .identity::<Payload>(&env.sys.objects, this.addr())
        .unwrap();
    let extended = d.extended;
    let pointer = if let Some(chain) = d.swap_chain {
        let pointer = com(env).canonical(&env.sys.objects, chain).unwrap();
        if add_ref(env, pointer).is_none() {
            return OUT_OF_MEMORY;
        }
        pointer
    } else {
        if com(env)
            .add_ref_identity(&mut env.sys.objects, owner)
            .is_none()
        {
            return OUT_OF_MEMORY;
        }
        let Some((pointer, chain)) = object(
            env,
            if extended {
                "IDirect3DSwapChain9Ex"
            } else {
                "IDirect3DSwapChain9"
            },
            IID_SWAP_CHAIN,
            Payload::SwapChain(owner),
        ) else {
            let _ = com(env).release_identity(&mut env.sys.objects, owner);
            return OUT_OF_MEMORY;
        };
        if extended {
            assert!(register_base(env, chain, IID_SWAP_CHAIN_EX, pointer));
        }
        if !com(env).retain_internal(&mut env.sys.objects, chain) {
            release(env, pointer);
            return OUT_OF_MEMORY;
        }
        if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) {
            d.swap_chain = Some(chain);
        }
        pointer
    };
    if output.write(env.cpu, pointer).is_err() {
        release(env, pointer);
        return INVALID;
    }
    0
}
#[win32(d3d9, name = "IDirect3DDevice9::CreateAdditionalSwapChain", level = implement)]
pub(super) fn additional(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _parameters: GuestPtr<D3DPRESENT_PARAMETERS>,
    output: GuestPtr<u32>,
) -> u32 {
    if output.write(env.cpu, 0).is_err() || device(env, this.addr()).is_none() {
        return INVALID;
    }
    adv_abi::warn_unavailable(
        env,
        "IDirect3DDevice9::CreateAdditionalSwapChain",
        "additional swap chains are unsupported",
    );
    UNAVAILABLE
}
#[win32(d3d9, name = "IDirect3DSwapChain9::Present", level = implement)]
pub(super) fn chain_present(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<RECT>,
    destination: GuestPtr<RECT>,
    window: Handle,
    dirty: GuestPtr<()>,
    flags: u32,
) -> Outcome {
    let Some(device) = device_pointer(env, this.addr()) else {
        return Outcome::Return(INVALID);
    };
    if super::device(env, device.addr()).unwrap().extended {
        return ex::present_ex(env, device, source, destination, window, dirty, flags);
    }
    if flags != 0 {
        adv_abi::warn_unavailable(
            env,
            "IDirect3DSwapChain9::Present",
            "nonzero presentation flags are unsupported",
        );
        return Outcome::Return(UNAVAILABLE);
    }
    present(env, device, source, destination, window, dirty)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetBackBuffer", level = implement)]
fn back_buffer(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    index: u32,
    kind: i32,
    output: GuestPtr<u32>,
) -> Outcome {
    let Some(device) = device_pointer(env, this.addr()) else {
        return Outcome::Return(INVALID);
    };
    resources::back_buffer(env, device, 0, index, kind, output)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetDisplayMode", level = implement)]
fn display(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<D3DDISPLAYMODE>) -> u32 {
    let Some(device) = device_pointer(env, this.addr()) else {
        return INVALID;
    };
    capabilities::device_display(env, device, 0, output)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetPresentParameters", level = implement)]
fn parameters(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<D3DPRESENT_PARAMETERS>,
) -> u32 {
    let Some(device) = device_pointer(env, this.addr()) else {
        return INVALID;
    };
    let value = super::device(env, device.addr()).unwrap().parameters;
    output.write(env.cpu, value).map_or(INVALID, |()| 0)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetRasterStatus", level = implement)]
fn raster(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<[u32; 2]>) -> Outcome {
    let Some(owner) = owner(env, this.addr()) else {
        return Outcome::Return(INVALID);
    };
    pacing::raster_status(env, Some(owner), output)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetFrontBufferData", level = implement)]
fn front(env: &mut Env<'_>, this: GuestPtr<()>, destination: GuestPtr<()>) -> Outcome {
    let Some(device) = device_pointer(env, this.addr()) else {
        return Outcome::Return(INVALID);
    };
    readback::front(env, device, 0, destination)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetDevice", level = implement)]
fn get_device(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let Some(owner) = owner(env, this.addr()) else {
        return INVALID;
    };
    child_device(env, owner, output)
}

#[win32(d3d9,name="IDirect3DSwapChain9Ex::GetDisplayModeEx",level=implement)]
fn display_ex(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<D3DDISPLAYMODEEX>,
    rotation: GuestPtr<u32>,
) -> u32 {
    if output.is_null() {
        return INVALID;
    }
    let Some(device) = device_pointer(env, this.addr()) else {
        return INVALID;
    };
    ex::device_display(env, device, 0, output, rotation)
}
#[win32(d3d9,name="IDirect3DSwapChain9Ex::GetLastPresentCount",level=implement)]
fn present_count(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let Some(pointer) = device_pointer(env, this.addr()) else {
        return INVALID;
    };
    capabilities::put(
        env,
        output,
        device(env, pointer.addr()).unwrap().present_count,
    )
}
