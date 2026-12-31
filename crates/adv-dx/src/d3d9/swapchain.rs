//! Implicit and additional swap chains over the shared D3D9 device and presenter.
use super::*;
use adv_abi::types::{D3DDISPLAYMODE, D3DDISPLAYMODEEX};
use adv_device::surface::Region;

const E_INVALIDARG: u32 = 0x8007_0057;

pub(super) const IID_SWAP_CHAIN: Iid = [
    0xf2, 0x50, 0x49, 0x79, 0xfc, 0xad, 0x8a, 0x45, 0x90, 0x5e, 0x10, 0xa1, 0x0b, 0x0b, 0x50, 0x3b,
];

const IID_SWAP_CHAIN_EX: Iid = [
    0xaf, 0x6c, 0x88, 0x91, 0x3d, 0x1c, 0x2e, 0x4d, 0xa0, 0xab, 0x3e, 0x4c, 0x7d, 0x8d, 0x33, 0x03,
];

const LINEAR_CONTENT: u32 = 2;
const VIDEO_RESTRICT_TO_MONITOR: u32 = 0x10;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SwapTarget {
    Implicit,
    Additional(Id),
}

/// What one swap chain owns. The device holds the implicit chain's state and
/// every additional chain holds its own.
pub(super) struct Chain {
    pub(super) parameters: D3DPRESENT_PARAMETERS,
    pub(super) surface: u32,
    /// Shared surface-store identity, owned exclusively by this chain.
    pub(super) front: Option<u32>,
    /// The front of the FLIP queue has back-buffer dimensions, even when
    /// a rectangle Present composes a differently sized window surface.
    pub(super) flip_front: Option<u32>,
    pub(super) back_buffer: Option<Id>,
    pub(super) extra_back_buffers: Vec<Id>,
    pub(super) present_count: u32,
    /// The last refresh boundary, so vsync-locked boundaries keep their phase.
    pub(super) boundary: Option<u64>,
    /// Borrowed surface id of the last successful submission, before FLIP rotation.
    pub(super) submitted: Option<u32>,
    pub(super) last_copy: Option<(u32, presentation::Copy)>,
    /// Back-buffer changes in frames that other chains ended since this
    /// chain's last Present.
    pub(super) pending: Option<Region>,
    /// The pixels this chain last presented, while frames are verified.
    pub(super) verified: Option<(u32, u32, Vec<u8>)>,
}

impl Chain {
    pub(super) fn new(parameters: D3DPRESENT_PARAMETERS, surface: u32) -> Self {
        Self {
            parameters,
            surface,
            front: None,
            flip_front: None,
            back_buffer: None,
            extra_back_buffers: Vec::new(),
            present_count: 0,
            boundary: None,
            submitted: None,
            last_copy: None,
            pending: None,
            verified: None,
        }
    }

    pub(super) fn back_buffer_at(&self, index: u32) -> Option<Id> {
        if index == 0 {
            self.back_buffer
        } else {
            self.extra_back_buffers.get((index - 1) as usize).copied()
        }
    }

    pub(super) fn is_back_buffer(&self, id: Id) -> bool {
        self.all_back_buffers().any(|buffer| buffer == id)
    }

    pub(super) fn all_back_buffers(&self) -> impl Iterator<Item = Id> + '_ {
        self.back_buffer
            .into_iter()
            .chain(self.extra_back_buffers.iter().copied())
    }
}

/// The state of the chain `target` names, unless it is gone.
pub(super) fn chain<'a>(env: &'a Env<'_>, owner: Id, target: SwapTarget) -> Option<&'a Chain> {
    match target {
        SwapTarget::Implicit => match com(env).get_identity(&env.sys.objects, owner)? {
            Payload::Device(d) => Some(&d.chain),
            _ => None,
        },
        SwapTarget::Additional(id) => match com(env).get_identity(&env.sys.objects, id)? {
            Payload::SwapChain(SwapChain::Additional(additional)) => Some(&additional.chain),
            _ => None,
        },
    }
}

pub(super) fn chain_mut<'a>(
    env: &'a mut Env<'_>,
    owner: Id,
    target: SwapTarget,
) -> Option<&'a mut Chain> {
    match target {
        SwapTarget::Implicit => match com(env).get_identity_mut(&mut env.sys.objects, owner)? {
            Payload::Device(d) => Some(&mut d.chain),
            _ => None,
        },
        SwapTarget::Additional(id) => match com(env).get_identity_mut(&mut env.sys.objects, id)? {
            Payload::SwapChain(SwapChain::Additional(additional)) => Some(&mut additional.chain),
            _ => None,
        },
    }
}

/// The device's chains other than `presenting`.
pub(super) fn others(
    env: &Env<'_>,
    owner: Id,
    presenting: SwapTarget,
) -> smallvec::SmallVec<[SwapTarget; 2]> {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, owner) else {
        return Default::default();
    };
    if d.additional.is_empty() {
        return Default::default();
    }
    std::iter::once(SwapTarget::Implicit)
        .chain(d.additional.iter().copied().map(SwapTarget::Additional))
        .filter(|&target| target != presenting)
        .collect()
}

pub(super) struct AdditionalSwapChain {
    pub(super) device: Id,
    pub(super) chain: Chain,
}

pub(super) enum SwapChain {
    Implicit(Id),
    Additional(Box<AdditionalSwapChain>),
}

impl SwapChain {
    pub(super) fn device(&self) -> Id {
        match self {
            Self::Implicit(owner) => *owner,
            Self::Additional(chain) => chain.device,
        }
    }
}

pub(super) fn destroy(env: &mut Env<'_>, id: Option<Id>, chain: SwapChain) {
    let SwapChain::Additional(additional) = chain else {
        return;
    };
    let AdditionalSwapChain { device, chain } = *additional;
    if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, device) {
        d.additional.retain(|&live| Some(live) != id);
    }
    for binding in chain
        .back_buffer
        .into_iter()
        .chain(chain.extra_back_buffers)
    {
        if let Some(Some(resource)) = com(env).release_internal(&mut env.sys.objects, binding) {
            super::destroy(env, resource);
        }
    }
    presentation::release(env, chain.front);
    presentation::release(env, chain.flip_front);
}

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
pub(super) fn resolve(env: &Env<'_>, pointer: u32) -> Option<(Id, SwapTarget)> {
    match com(env).resolve_alias::<Payload>(&env.sys.objects, pointer.into())? {
        (_, Payload::SwapChain(SwapChain::Implicit(owner))) => Some((*owner, SwapTarget::Implicit)),
        (id, Payload::SwapChain(SwapChain::Additional(chain))) => {
            Some((chain.device, SwapTarget::Additional(id)))
        }
        _ => None,
    }
}
fn device_pointer(env: &Env<'_>, owner: Id) -> Option<GuestPtr<()>> {
    com(env)
        .canonical(&env.sys.objects, owner)
        .map(|p| GuestPtr::new(p as u32))
}
pub(super) fn ensure_implicit(env: &mut Env<'_>, owner: Id) -> Option<u32> {
    let (existing, extended) = match com(env).get_identity(&env.sys.objects, owner)? {
        Payload::Device(d) => (d.swap_chain, d.extended),
        _ => return None,
    };
    if let Some(chain) = existing {
        return com(env)
            .canonical(&env.sys.objects, chain)
            .map(|p| p as u32);
    }
    let (pointer, chain) = object(
        env,
        if extended {
            "IDirect3DSwapChain9Ex"
        } else {
            "IDirect3DSwapChain9"
        },
        IID_SWAP_CHAIN,
        Payload::SwapChain(SwapChain::Implicit(owner)),
    )?;
    if extended {
        assert!(register_base(env, chain, IID_SWAP_CHAIN_EX, pointer));
    }
    if !com(env).retain_internal(&mut env.sys.objects, chain) {
        if let Some(released) = com(env).release::<Payload>(&mut env.sys.objects, pointer.into())
            && let Some(dead) = released.destroyed
        {
            super::destroy(env, dead);
        }
        return None;
    }
    // The internal ref keeps the implicit chain alive until device teardown;
    // the caller adds a public ref (and its paired device ref) separately.
    let _ = com(env).release::<Payload>(&mut env.sys.objects, pointer.into());
    if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) {
        d.swap_chain = Some(chain);
    }
    Some(pointer)
}
pub(super) fn get_op(env: &mut Env<'_>, this: u32, index: u32) -> Result<u32, u32> {
    if device(env, this).is_none() || index != 0 {
        return Err(INVALID);
    }
    let owner = com(env)
        .identity::<Payload>(&env.sys.objects, this.into())
        .unwrap();
    let Some(pointer) = ensure_implicit(env, owner) else {
        return Err(OUT_OF_MEMORY);
    };
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
#[win32(d3d9, name = "IDirect3DDevice9::GetSwapChain", level = implement)]
fn get(env: &mut Env<'_>, this: GuestPtr<()>, index: u32, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match get_op(env, this.addr(), index) {
        Ok(pointer) => pointer,
        Err(code) => return code,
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
    parameters: GuestPtr<D3DPRESENT_PARAMETERS>,
    output: GuestPtr<u32>,
) -> u32 {
    additional_from(env, this, d3d8::Presentation::Nine(parameters), output)
}
pub(super) fn additional_core(
    env: &mut Env<'_>,
    this: u32,
    input: D3DPRESENT_PARAMETERS,
) -> Result<(u32, D3DPRESENT_PARAMETERS), u32> {
    let Some((device_id, d)) = device_with_id(env, this) else {
        return Err(INVALID);
    };
    let extended = d.extended;
    let focus = if d.creation.focus() != 0 {
        d.creation.focus()
    } else {
        d.chain.parameters.hDeviceWindow
    };
    if input.Windowed == 0 {
        return Err(INVALID);
    }
    let normalized = match normalize(env, input, focus, None, extended) {
        Ok(p) => p,
        Err(e) => {
            if e == UNAVAILABLE {
                let copy = env.ext.get::<State>().copy;
                let reason = presentation_unavailable(input, copy, extended).unwrap();
                adv_abi::warn_unavailable(
                    env,
                    "IDirect3DDevice9::CreateAdditionalSwapChain",
                    &reason,
                );
            }
            let window = match input.hDeviceWindow {
                0 => focus,
                window => window,
            };
            let provider = env.ext.get::<State>().provider;
            if e == INVALID
                && (input.BackBufferWidth == 0 || input.BackBufferHeight == 0)
                && (provider.window)(env.ext, &env.sys.objects, window, None)
                    .is_some_and(|(width, height)| width == 0 || height == 0)
            {
                return Err(E_INVALIDARG);
            }
            return Err(e);
        }
    };
    let target = match env.ext.get::<State>().gpu.as_ref() {
        Some(gpu) => gpu.presentation_target(
            normalized.BackBufferWidth,
            normalized.BackBufferHeight,
            false,
        ),
        None => {
            adv_abi::warn_unavailable(
                env,
                "IDirect3DDevice9::CreateAdditionalSwapChain",
                "GPU backend is not installed",
            );
            return Err(UNAVAILABLE);
        }
    };
    let target = match target {
        Ok(t) => t,
        Err(Error::Invalid(_)) => return Err(INVALID),
        Err(_) => return Err(DEVICE_LOST),
    };
    let provider = env.ext.get::<State>().provider;
    let surface = match (provider.insert)(
        env.ext,
        target.with_alpha_mode(format::alpha_mode(normalized.BackBufferFormat)),
    ) {
        Ok(s) => s,
        Err(_) => return Err(OUT_OF_MEMORY),
    };
    if com(env)
        .add_ref_identity(&mut env.sys.objects, device_id)
        .is_none()
    {
        let _ = (provider.remove)(env.ext, env.cpu, surface);
        return Err(OUT_OF_MEMORY);
    }
    let chain = AdditionalSwapChain {
        device: device_id,
        chain: Chain::new(normalized, surface),
    };
    let Some((pointer, chain_id)) = object(
        env,
        if extended {
            "IDirect3DSwapChain9Ex"
        } else {
            "IDirect3DSwapChain9"
        },
        IID_SWAP_CHAIN,
        Payload::SwapChain(SwapChain::Additional(Box::new(chain))),
    ) else {
        if let Some(released) = com(env).release_identity(&mut env.sys.objects, device_id)
            && let Some(dead) = released.destroyed
        {
            super::destroy(env, dead);
        }
        let _ = (provider.remove)(env.ext, env.cpu, surface);
        return Err(OUT_OF_MEMORY);
    };
    if extended {
        assert!(register_base(env, chain_id, IID_SWAP_CHAIN_EX, pointer));
    }
    let Some(back_buffer) = resources::swap_chain_back_buffer(
        env,
        device_id,
        normalized,
        surface,
        true,
        resources::BackBuffer::Additional(chain_id),
    ) else {
        let _ = (provider.remove)(env.ext, env.cpu, surface);
        release(env, pointer);
        return Err(OUT_OF_MEMORY);
    };
    let extra_back_buffers = match resources::extra_swap_chain_back_buffers(
        env,
        device_id,
        normalized,
        resources::BackBuffer::Additional(chain_id),
    ) {
        Ok(buffers) => buffers,
        Err(error) => {
            if let Some(Some(dead)) = com(env).release_internal(&mut env.sys.objects, back_buffer) {
                super::destroy(env, dead);
            }
            release(env, pointer);
            return Err(error);
        }
    };
    if let Some(chain) = chain_mut(env, device_id, SwapTarget::Additional(chain_id)) {
        chain.back_buffer = Some(back_buffer);
        chain.extra_back_buffers = extra_back_buffers;
    }
    if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, device_id) {
        d.additional.push(chain_id);
    }
    Ok((pointer, normalized))
}
pub(super) fn additional_from(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    parameters: d3d8::Presentation,
    output: GuestPtr<u32>,
) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    if device_with_id(env, this.addr()).is_none() {
        return INVALID;
    }
    let Ok(input) = parameters.read(env.cpu) else {
        return INVALID;
    };
    if !parameters.writable(env.cpu) {
        return INVALID;
    }
    let (pointer, normalized) = match additional_core(env, this.addr(), input) {
        Ok(created) => created,
        Err(code) => return code,
    };
    if parameters.write(env.cpu, normalized).is_err() || output.write(env.cpu, pointer).is_err() {
        release(env, pointer);
        return INVALID;
    }
    0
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
    let regions = Regions::at(source, destination, dirty);
    present_regions(env, this, regions, window, flags)
}

pub(super) fn present_regions(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    regions: Regions,
    window: Handle,
    flags: u32,
) -> Outcome {
    let Some((owner, target)) = resolve(env, this.addr()) else {
        return Outcome::Return(INVALID);
    };
    let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, owner) else {
        return Outcome::Return(INVALID);
    };
    let extended = d.extended;
    // LINEAR_CONTENT has no effect without D3DCAPS3_LINEAR_TO_SRGB_PRESENTATION,
    // and VIDEO_RESTRICT_TO_MONITOR has none with a single monitor.
    let accepted = if extended {
        ex::DONOTWAIT | LINEAR_CONTENT | ex::DONOTFLIP
    } else {
        ex::DONOTWAIT | LINEAR_CONTENT | VIDEO_RESTRICT_TO_MONITOR
    };
    if flags & !accepted != 0 {
        return Outcome::Return(INVALID);
    }
    present_chain(env, owner, target, regions, window, flags)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetBackBuffer", level = implement)]
fn back_buffer(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    index: u32,
    kind: i32,
    output: GuestPtr<u32>,
) -> Outcome {
    let Some((owner, target)) = resolve(env, this.addr()) else {
        let _ = output.write(env.cpu, 0);
        return Outcome::Return(INVALID);
    };
    resources::back_buffer_of(env, owner, target, index, kind, output)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetDisplayMode", level = implement)]
fn display(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<D3DDISPLAYMODE>) -> u32 {
    let Some((owner, _)) = resolve(env, this.addr()) else {
        return INVALID;
    };
    let Some(device) = device_pointer(env, owner) else {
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
    let Some((owner, target)) = resolve(env, this.addr()) else {
        return INVALID;
    };
    let Some(value) = chain(env, owner, target).map(|chain| chain.parameters) else {
        return INVALID;
    };
    output.write(env.cpu, value).map_or(INVALID, |()| 0)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetRasterStatus", level = implement)]
fn raster(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<[u32; 2]>) -> Outcome {
    let Some((owner, _)) = resolve(env, this.addr()) else {
        return Outcome::Return(INVALID);
    };
    pacing::raster_status(env, Some(owner), output)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetFrontBufferData", level = implement)]
fn front(env: &mut Env<'_>, this: GuestPtr<()>, destination: GuestPtr<()>) -> Outcome {
    let Some((owner, target)) = resolve(env, this.addr()) else {
        return Outcome::Return(INVALID);
    };
    readback::front_target(env, owner, target, destination)
}
#[win32(d3d9, name = "IDirect3DSwapChain9::GetDevice", level = implement)]
fn get_device(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let Some((owner, _)) = resolve(env, this.addr()) else {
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
    let Some((owner, _)) = resolve(env, this.addr()) else {
        return INVALID;
    };
    let Some(device) = device_pointer(env, owner) else {
        return INVALID;
    };
    ex::device_display(env, device, 0, output, rotation)
}
#[win32(d3d9,name="IDirect3DSwapChain9Ex::GetLastPresentCount",level=implement)]
fn present_count(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let Some((owner, target)) = resolve(env, this.addr()) else {
        return INVALID;
    };
    let Some(count) = chain(env, owner, target).map(|chain| chain.present_count) else {
        return INVALID;
    };
    capabilities::put(env, output, count)
}
