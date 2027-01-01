//! Direct3D 8 device methods that name the implicit swap chain, take
//! Direct3D 8 structures, or were retired by Direct3D 9.
use super::*;
use adv_abi::types::{D3DCAPS9, D3DDISPLAYMODE};

pub(super) fn register(registry: &mut Registry) {
    for api in [
        caps_ABI,
        display_ABI,
        additional_ABI,
        with_private_releases!(reset_ABI),
        back_buffer_ABI,
        raster_status_ABI,
        set_gamma_ABI,
        get_gamma_ABI,
        discard_bytes_ABI,
        info_ABI,
        process_vertices_ABI,
        front_buffer_ABI,
        chain_present_ABI,
    ] {
        registry.register(api);
    }
}

#[win32(d3d8, name = "IDirect3DDevice8::GetDeviceCaps", level = implement)]
fn caps(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<Caps>) -> u32 {
    let Some(scratch) = Scratch::<D3DCAPS9>::new(env) else {
        return OUT_OF_MEMORY;
    };
    let code = capabilities::device_caps(env, this, scratch.pointer());
    scratch.finish(env, code, output, super::caps)
}
#[win32(d3d8, name = "IDirect3DDevice8::GetDisplayMode", level = implement)]
fn display(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<D3DDISPLAYMODE>) -> u32 {
    capabilities::device_display(env, this, 0, output)
}
#[win32(d3d8, name = "IDirect3DDevice8::CreateAdditionalSwapChain", level = implement)]
fn additional(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    parameters: GuestPtr<PresentParameters>,
    output: GuestPtr<u32>,
) -> u32 {
    swapchain::additional_from(env, this, Presentation::Eight(parameters), output)
}
#[win32(d3d8, name = "IDirect3DDevice8::Reset", level = implement)]
fn reset(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    parameters: GuestPtr<PresentParameters>,
) -> Outcome {
    let outcome = reset_from(env, this, Presentation::Eight(parameters));
    // A reset device starts without state blocks; shader handles survive.
    after(env, outcome, move |env, outcome| {
        if matches!(outcome, Outcome::Return(0)) {
            env.with_service_env(|env| handles::release_blocks(env, this.addr()));
        }
        outcome
    })
}
#[win32(d3d8, name = "IDirect3DDevice8::GetBackBuffer", level = implement)]
fn back_buffer(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    index: u32,
    kind: i32,
    output: GuestPtr<u32>,
) -> Outcome {
    resources::back_buffer(env, this, 0, index, kind, output)
}
#[win32(d3d8, name = "IDirect3DDevice8::GetRasterStatus", level = implement)]
fn raster_status(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<[u32; 2]>) -> Outcome {
    super::super::raster_status(env, this, 0, output)
}
#[win32(d3d8, name = "IDirect3DDevice8::SetGammaRamp", level = implement)]
fn set_gamma(env: &mut Env<'_>, this: GuestPtr<()>, flags: u32, ramp: GuestPtr<[[u16; 256]; 3]>) {
    super::super::set_gamma(env, this, 0, flags, ramp);
}
#[win32(d3d8, name = "IDirect3DDevice8::GetGammaRamp", level = implement)]
fn get_gamma(env: &mut Env<'_>, this: GuestPtr<()>, ramp: GuestPtr<[[u16; 256]; 3]>) {
    super::super::get_gamma(env, this, 0, ramp);
}
/// Direct3D 8 evicts every managed resource whatever byte count it names.
#[win32(d3d8, name = "IDirect3DDevice8::ResourceManagerDiscardBytes", level = implement)]
fn discard_bytes(env: &mut Env<'_>, this: GuestPtr<()>, _bytes: u32) -> u32 {
    residency::evict(env, this)
}
/// Driver statistics: identifiers below 4 are invalid, the rest unreported.
#[win32(d3d8, name = "IDirect3DDevice8::GetInfo", level = implement)]
fn info(env: &mut Env<'_>, this: GuestPtr<()>, id: u32, _data: GuestPtr<()>, _size: u32) -> u32 {
    if !env.with_service_env(|env| device(env, this.addr()).is_some()) {
        return INVALID;
    }
    if id < 4 { 0x8000_4005 } else { 1 }
}
#[win32(d3d8, name = "IDirect3DDevice8::ProcessVertices", level = implement)]
fn process_vertices(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    start: u32,
    destination: u32,
    count: u32,
    buffer: GuestPtr<()>,
    flags: u32,
) -> u32 {
    let declaration = GuestPtr::new(0);
    creation::process_vertices(
        env,
        this,
        start,
        destination,
        count,
        buffer,
        declaration,
        flags,
    )
}
#[win32(d3d8, name = "IDirect3DDevice8::GetFrontBuffer", level = implement)]
fn front_buffer(env: &mut Env<'_>, this: GuestPtr<()>, destination: GuestPtr<()>) -> Outcome {
    if !env.with_service_env(|env| device(env, this.addr()).is_some()) {
        return Outcome::Return(INVALID);
    }
    readback::front(env, this, 0, destination)
}
#[win32(d3d8, name = "IDirect3DSwapChain8::Present", level = implement)]
fn chain_present(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<RECT>,
    destination: GuestPtr<RECT>,
    window: Handle,
    dirty: GuestPtr<()>,
) -> Outcome {
    swapchain::chain_present(env, this, source, destination, window, dirty, 0)
}
