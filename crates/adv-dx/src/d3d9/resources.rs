//! Guest resource locks and descriptions; all lifetime storage is in Objects.
use super::*;
use adv_abi::types::{D3DLOCKED_RECT, D3DSURFACE_DESC};
use adv_device::surface::Rect;
pub(super) const IID_RESOURCE: Iid = [
    0x5d, 0xc0, 0xee, 5, 0x7d, 0x8f, 0x62, 0x43, 0xb9, 0x99, 0xd1, 0xba, 0xf3, 0x57, 0xc7, 4,
];
pub(super) const IID_BASE_TEXTURE: Iid = [
    0x7e, 0xa8, 0x0c, 0x58, 0x3c, 0x1d, 0x54, 0x4d, 0x99, 0x1d, 0xb7, 0xd3, 0xe3, 0xc2, 0x98, 0xce,
];
pub(super) const IID_TEXTURE: Iid = [
    0x27, 0x12, 0xc3, 0x85, 0xe5, 0x3d, 0, 0x4f, 0x9b, 0x3a, 0xf1, 0x1a, 0xc3, 0x8c, 0x18, 0xb5,
];
pub(super) const IID_SURFACE: Iid = [
    0x3a, 0xaf, 0xfb, 0x0c, 0xf6, 0x9f, 0x9a, 0x42, 0x99, 0xb3, 0xa2, 0x79, 0x6a, 0xf8, 0xb8, 0x9b,
];
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Texture,
    Surface,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BackBuffer {
    Implicit,
    Additional(Id),
}
/// D3DUSAGE_AUTOGENMIPMAP: the runtime derives every sublevel from level zero.
pub(super) const AUTOGEN: u32 = 0x400;
pub(super) struct Resource {
    pub pointer: u32,
    pub device: Id,
    pub kind: Kind,
    pub desc: D3DSURFACE_DESC,
    pub depth: Option<adv_device::gpu::Depth>,
    pub surface: Option<u32>,
    pub storage: u64,
    pub owns_surface: bool,
    pub back_buffer: Option<BackBuffer>,
    /// CPU access requested for a standalone render target.
    pub lockable: bool,
    pub lock: Option<Lock>,
    /// For `default_offscreen` surfaces: full-surface CPU baseline matching the
    /// GPU image and `self.storage`, allowing readback-free locks and tile-diff
    /// partial uploads on unlock.
    pub offscreen_shadow: Option<readback::Shadow>,
    /// Texture levels borrow the parent's storage and delegate public counts.
    pub container: Option<Id>,
    /// The texture owns all level storage and interface metadata. Borrowed
    /// surfaces select `level` here instead of duplicating lock/owner state.
    pub levels: Vec<Level>,
    pub level: u32,
    pub lod: u32,
    pub common: Common,
    pub auto_filter: i32,
}
#[derive(Clone, Copy)]
pub(super) struct Level {
    pub desc: D3DSURFACE_DESC,
    pub offset: u32,
    pub surface: Option<u32>,
    pub interface: Option<Id>,
    pub lock: Option<Lock>,
    /// Pending CPU-to-GPU synchronization: the bounds of the changed texels.
    pub dirty: Option<Rect>,
    /// Sampled fingerprint of the previous whole-level upload, for gating full hashes.
    pub upload_probe: Option<u128>,
}
impl Level {
    pub(super) fn whole(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.desc.Width,
            h: self.desc.Height,
        }
    }
    pub(super) fn mark(&mut self, rect: Rect) {
        let rect =
            format::align_dirty_rect(self.desc.Format, self.desc.Width, self.desc.Height, rect);
        self.dirty = Some(self.dirty.map_or(rect, |dirty| dirty.union(rect)));
    }
    pub(super) fn mark_all(&mut self) {
        self.mark(self.whole());
    }
    /// Mark a level-zero rectangle on this level, rounded outward as D3D9
    /// scales dirty regions to the sublevels.
    pub(super) fn mark_scaled(&mut self, rect: Rect, index: u32) {
        let x = (rect.x >> index).min(self.desc.Width - 1);
        let y = (rect.y >> index).min(self.desc.Height - 1);
        let right = (rect.x + rect.w).div_ceil(1 << index).min(self.desc.Width);
        let bottom = (rect.y + rect.h).div_ceil(1 << index).min(self.desc.Height);
        self.mark(Rect {
            x,
            y,
            w: right.max(x + 1) - x,
            h: bottom.max(y + 1) - y,
        });
    }
}
impl Resource {
    /// The levels an application can name. The sublevels of an AUTOGENMIPMAP
    /// texture are sampled but have no interface, lock or description.
    pub(super) fn public_levels(&self) -> &[Level] {
        let count = if self.desc.Usage & AUTOGEN != 0 {
            self.levels.len().min(1)
        } else {
            self.levels.len()
        };
        &self.levels[..count]
    }
    pub(super) fn public_levels_mut(&mut self) -> &mut [Level] {
        let count = self.public_levels().len();
        &mut self.levels[..count]
    }
    pub(super) fn new_depth(
        device: Id,
        desc: D3DSURFACE_DESC,
        depth: adv_device::gpu::Depth,
    ) -> Self {
        Self {
            pointer: 0,
            device,
            kind: Kind::Surface,
            desc,
            depth: Some(depth),
            surface: None,
            storage: 0,
            owns_surface: false,
            back_buffer: None,
            lockable: false,
            lock: None,
            offscreen_shadow: None,
            container: None,
            levels: Vec::new(),
            level: 0,
            lod: 0,
            common: resources::Common::default(),
            auto_filter: 2,
        }
    }
}
#[derive(Clone, Copy)]
pub(super) struct Lock {
    pub rectangle: Rect,
    pub flags: u32,
    /// Pending readback/upload keeps the surface exclusive, but exposes no
    /// writable guest pointer until its Machine continuation completes.
    pub ready: bool,
}
pub(super) fn register(registry: &mut Registry) {
    register_common(registry);
    for api in [
        surface_query_ABI,
        surface_add_ref_ABI,
        surface_release_ABI,
        texture_query_ABI,
        texture_add_ref_ABI,
        texture_release_ABI,
        back_buffer_ABI,
        create_texture_ABI,
        surface_desc_ABI,
        texture_desc_ABI,
        texture_lock_ABI,
        texture_unlock_ABI,
        super::unchanged::unless_unchanged!(
            with_private_releases!(set_texture_ABI),
            super::unchanged::binding
        ),
        get_texture_ABI,
        texture_surface_ABI,
        surface_container_ABI,
    ] {
        registry.register(api);
    }
}
unknown!(
    surface_query,
    surface_add_ref,
    surface_release,
    "IDirect3DSurface9::QueryInterface",
    "IDirect3DSurface9::AddRef",
    "IDirect3DSurface9::Release"
);
unknown!(
    texture_query,
    texture_add_ref,
    texture_release,
    "IDirect3DTexture9::QueryInterface",
    "IDirect3DTexture9::AddRef",
    "IDirect3DTexture9::Release"
);
pub(super) fn resource<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<&'a Resource> {
    match com(env).get::<Payload>(&env.services.objects, pointer.into())? {
        Payload::Resource(r) => Some(r),
        _ => None,
    }
}
pub(super) fn container_pointer(env: &ServiceEnv<'_>, pointer: u32) -> Option<u32> {
    let id = resource(env, pointer)?.container?;
    match com(env).get_identity(&env.services.objects, id)? {
        Payload::Resource(r) if r.kind == Kind::Texture => Some(r.pointer),
        _ => None,
    }
}
pub(super) fn container_level(env: &ServiceEnv<'_>, pointer: u32) -> Option<(u32, u32)> {
    Some((
        container_pointer(env, pointer)?,
        resource(env, pointer)?.level,
    ))
}
/// End a lock whose caller never got its address: of a surface, or of `level` of a
/// texture.
pub(super) fn drop_lock(env: &mut ServiceEnv<'_>, pointer: u32, level: u32) {
    let (pointer, level) = container_level(env, pointer).unwrap_or((pointer, level));
    let Some(id) = com(env).identity::<Payload>(&env.services.objects, pointer.into()) else {
        return;
    };
    if let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.services.objects, id) {
        match r.levels.get_mut(level as usize) {
            Some(level) if r.kind == Kind::Texture => level.lock = None,
            _ => r.lock = None,
        }
    }
    invalidate_hot_texture(env, id);
}
/// Resolve a borrowed surface through its sole pixel owner. The view itself
/// never caches a heap address that could outlive its controlling texture.
pub(super) fn storage(env: &ServiceEnv<'_>, r: &Resource) -> Option<u64> {
    if let Some(container) = r.container {
        let Some(Payload::Resource(parent)) =
            com(env).get_identity(&env.services.objects, container)
        else {
            return None;
        };
        let selected = parent.levels.get(r.level as usize)?;
        (parent.storage != 0).then(|| parent.storage + u64::from(selected.offset))
    } else {
        (r.storage != 0).then_some(r.storage)
    }
}
/// A texture lock only lends its CPU storage; the GPU image keeps the last
/// unlocked contents, so draws sample those as native D3D9 does. GDI leases
/// and texture transfers still change the image under the draw.
pub(super) fn sampling_blocked(env: &ServiceEnv<'_>, r: &Resource) -> bool {
    dc::leased(env, r) || update_texture::reserved(env, r)
}
pub(super) fn locked(env: &ServiceEnv<'_>, r: &Resource) -> bool {
    if dc::leased(env, r) || update_texture::reserved(env, r) {
        return true;
    }
    if let Some(container) = r.container {
        return match com(env).get_identity(&env.services.objects, container) {
            Some(Payload::Resource(parent)) => parent
                .levels
                .get(r.level as usize)
                .is_none_or(|level| level.lock.is_some()),
            _ => true,
        };
    }
    r.lock.is_some() || r.levels.iter().any(|level| level.lock.is_some())
}
/// Bindings keep the texture's single backing alive when they refer to a level.
pub(super) fn binding_owner(env: &ServiceEnv<'_>, id: Id) -> Id {
    match com(env).get_identity(&env.services.objects, id) {
        Some(Payload::Resource(r)) => r.container.unwrap_or(id),
        _ => id,
    }
}

pub(super) fn texture_surface_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    level: u32,
) -> Result<u32, u32> {
    let Some(r) = resource(env, this).filter(|r| r.kind == Kind::Texture) else {
        return Err(INVALID);
    };
    let Some(selected) = r.public_levels().get(level as usize).copied() else {
        return Err(INVALID);
    };
    let container = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let level_id = if let Some(id) = selected.interface {
        id
    } else {
        let value = Resource {
            pointer: 0,
            device: r.device,
            kind: Kind::Surface,
            desc: selected.desc,
            depth: r.depth.clone(),
            surface: selected.surface,
            storage: 0,
            owns_surface: false,
            back_buffer: None,
            lockable: false,
            lock: None,
            offscreen_shadow: None,
            container: Some(container),
            levels: Vec::new(),
            level,
            lod: 0,
            common: resources::Common::default(),
            auto_filter: 2,
        };
        let Some((pointer, id)) = object(
            env,
            "IDirect3DSurface9",
            IID_SURFACE,
            Payload::Resource(Box::new(value)),
        ) else {
            return Err(OUT_OF_MEMORY);
        };
        if let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.services.objects, id)
        {
            r.pointer = pointer;
        }
        assert!(register_base(env, id, IID_RESOURCE, pointer));
        if !com(env).retain_internal(&mut env.services.objects, id) {
            if let Some(released) = com(env).release_identity(&mut env.services.objects, id)
                && let Some(dead) = released.destroyed
            {
                super::destroy(env, dead);
            }
            return Err(OUT_OF_MEMORY);
        }
        assert!(
            com(env)
                .release_identity(&mut env.services.objects, id)
                .is_some()
        );
        if let Some(Payload::Resource(r)) =
            com(env).get_identity_mut(&mut env.services.objects, container)
        {
            r.levels[level as usize].interface = Some(id);
        }
        id
    };
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, level_id) else {
        return Err(INVALID);
    };
    let pointer = r.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}

#[win32(d3d9,name="IDirect3DTexture9::GetSurfaceLevel",level=implement)]
fn texture_surface(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    level: u32,
    output: GuestPtr<u32>,
) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| texture_surface_op(env, this.addr(), level)) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}

pub(super) fn surface_container_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    iid: Iid,
) -> Result<u32, u32> {
    let Some(r) = resource(env, this).filter(|r| r.kind == Kind::Surface) else {
        return Err(INVALID);
    };
    let parent = if let Some(container) = r.container {
        container
    } else if let Some(owner) = r.back_buffer {
        let pointer = match owner {
            BackBuffer::Implicit => {
                let device = r.device;
                let Some(pointer) = swapchain::ensure_implicit(env, device) else {
                    return Err(OUT_OF_MEMORY);
                };
                pointer
            }
            BackBuffer::Additional(chain) => {
                let Some(pointer) = com(env)
                    .canonical(&env.services.objects, chain)
                    .map(|p| p as u32)
                else {
                    return Err(INVALID);
                };
                pointer
            }
        };
        return query_iid(env, pointer, iid);
    } else if r.owns_surface || r.depth.is_some() || r.desc.Pool >= 2 {
        r.device
    } else {
        return Err(UNAVAILABLE);
    };
    let pointer = match com(env).get_identity(&env.services.objects, parent) {
        Some(Payload::Resource(r)) => r.pointer,
        Some(Payload::Device(d)) => d.pointer,
        _ => return Err(INVALID),
    };
    query_iid(env, pointer, iid)
}

#[win32(d3d9,name="IDirect3DSurface9::GetContainer",level=implement)]
fn surface_container(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    iid: GuestPtr<Iid>,
    output: GuestPtr<u32>,
) -> Outcome {
    if output.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let Ok(iid) = iid.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    match env.with_service_env(|env| surface_container_op(env, this.addr(), iid)) {
        Ok(pointer) => match output.write(env.cpu, pointer) {
            Ok(()) => Outcome::Return(0),
            Err(_) => {
                env.with_service_env(|env| release(env, pointer));
                Outcome::Return(INVALID)
            }
        },
        Err(code) => Outcome::Return(code),
    }
}

pub(super) fn resource_device_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let owner = match com(env).get::<Payload>(&env.services.objects, this.into()) {
        Some(Payload::Resource(r)) => r.device,
        Some(Payload::Buffer(b)) => b.device,
        _ => return Err(INVALID),
    };
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, owner) else {
        return Err(INVALID);
    };
    let pointer = d.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}

#[win32(d3d9, name = "IDirect3DResource9::GetDevice", level = implement)]
fn resource_device(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| resource_device_op(env, this.addr())) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
pub(super) fn resource_type_op(env: &ServiceEnv<'_>, this: u32) -> i32 {
    match com(env).get::<Payload>(&env.services.objects, this.into()) {
        Some(Payload::Resource(r)) => {
            if r.kind == Kind::Texture {
                3
            } else {
                1
            }
        }
        Some(Payload::Buffer(b)) => {
            if b.kind == buffers::Kind::Vertex {
                6
            } else {
                7
            }
        }
        _ => 0,
    }
}
#[win32(d3d9, name = "IDirect3DResource9::GetType", level = implement)]
pub(super) fn resource_type(env: &mut Env<'_>, this: GuestPtr<()>) -> i32 {
    env.with_service_env(|env| resource_type_op(env, this.addr()))
}
pub(super) fn parent_on_last_public_release(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let r = resource(env, pointer)?;
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == 1).then_some(r.device)
}
pub(super) fn parent_on_first_public_retain(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let r = resource(env, pointer)?;
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == 0).then_some(r.device)
}
pub(super) fn destroy(env: &mut ServiceEnv<'_>, r: Resource) {
    if r.kind == Kind::Texture && r.pointer != 0 {
        env.ext
            .get::<State>()
            .shared
            .borrow_mut()
            .remove_texture(r.pointer);
    }
    for level in &r.levels {
        if let Some(interface) = level.interface
            && let Some(Some(dead)) =
                com(env).release_internal(&mut env.services.objects, interface)
        {
            super::destroy(env, dead);
        }
    }
    if r.storage != 0 {
        free_storage(env, r.storage);
    }
    if r.owns_surface {
        let provider = env.ext.get::<State>().provider;
        for surface in owned_surfaces(&r) {
            let _ = (provider.remove)(env.ext, env.vm.mem_mut(), surface);
        }
    }
    destroy_common(env, r.common);
}
fn owned_surfaces(r: &Resource) -> Vec<u32> {
    if !r.owns_surface {
        Vec::new()
    } else if r.levels.is_empty() {
        r.surface.into_iter().collect()
    } else {
        r.levels.iter().filter_map(|level| level.surface).collect()
    }
}
pub(super) fn make(env: &mut ServiceEnv<'_>, mut r: Resource) -> Option<(u32, Id)> {
    let (interface, iid) = match r.kind {
        Kind::Surface => ("IDirect3DSurface9", IID_SURFACE),
        Kind::Texture => ("IDirect3DTexture9", IID_TEXTURE),
    };
    if com(env)
        .add_ref_identity(&mut env.services.objects, r.device)
        .is_none()
    {
        destroy(env, r);
        return None;
    }
    let parent = r.device;
    let cleanup = (r.storage, owned_surfaces(&r));
    r.pointer = 0;
    let Some((pointer, id)) = object(env, interface, iid, Payload::Resource(Box::new(r))) else {
        if cleanup.0 != 0 {
            free_storage(env, cleanup.0);
        }
        for surface in cleanup.1 {
            let provider = env.ext.get::<State>().provider;
            let _ = (provider.remove)(env.ext, env.vm.mem_mut(), surface);
        }
        let _ = com(env).release_identity(&mut env.services.objects, parent);
        return None;
    };
    let mut texture_descs = None;
    if let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.services.objects, id) {
        r.pointer = pointer;
        if interface == "IDirect3DTexture9" {
            texture_descs = Some(r.public_levels().iter().map(|l| l.desc).collect());
        }
    }
    assert!(register_base(env, id, IID_RESOURCE, pointer));
    if interface == "IDirect3DTexture9" {
        assert!(register_base(env, id, IID_BASE_TEXTURE, pointer));
        if resource(env, pointer).is_some_and(|r| r.kind == Kind::Texture && r.desc.Pool <= 1) {
            direct::register_binding(env, parent, id, pointer, direct::BindingKind::Texture);
        }
        if let Some(descs) = texture_descs {
            env.ext
                .get::<State>()
                .shared
                .borrow_mut()
                .register_texture(pointer, descs);
        }
    }
    Some((pointer, id))
}
pub(super) fn implicit_back_buffer(
    env: &mut ServiceEnv<'_>,
    device: Id,
    p: D3DPRESENT_PARAMETERS,
    surface: u32,
    owns_surface: bool,
) -> Option<Id> {
    swap_chain_back_buffer(env, device, p, surface, owns_surface, BackBuffer::Implicit)
}
pub(super) fn swap_chain_back_buffer(
    env: &mut ServiceEnv<'_>,
    device: Id,
    p: D3DPRESENT_PARAMETERS,
    surface: u32,
    owns_surface: bool,
    owner: BackBuffer,
) -> Option<Id> {
    let (pointer, id) = make(
        env,
        Resource {
            pointer: 0,
            device,
            kind: Kind::Surface,
            desc: D3DSURFACE_DESC {
                Format: p.BackBufferFormat,
                Type: 1,
                Usage: 1,
                Pool: 0,
                MultiSampleType: 0,
                MultiSampleQuality: 0,
                Width: p.BackBufferWidth,
                Height: p.BackBufferHeight,
            },
            depth: None,
            surface: Some(surface),
            storage: 0,
            owns_surface,
            back_buffer: Some(owner),
            lockable: p.Flags & 1 != 0,
            lock: None,
            offscreen_shadow: None,
            container: None,
            levels: Vec::new(),
            level: 0,
            lod: 0,
            common: resources::Common::default(),
            auto_filter: 2,
        },
    )?;
    if !com(env).retain_internal(&mut env.services.objects, id) {
        release(env, pointer);
        return None;
    }
    assert_eq!(release(env, pointer), 0);
    Some(id)
}
pub(super) fn extra_back_buffers(
    env: &mut ServiceEnv<'_>,
    device: Id,
    p: D3DPRESENT_PARAMETERS,
) -> Result<Vec<Id>, u32> {
    extra_swap_chain_back_buffers(env, device, p, BackBuffer::Implicit)
}
pub(super) fn extra_swap_chain_back_buffers(
    env: &mut ServiceEnv<'_>,
    device: Id,
    p: D3DPRESENT_PARAMETERS,
    owner: BackBuffer,
) -> Result<Vec<Id>, u32> {
    let count = p.BackBufferCount.saturating_sub(1) as usize;
    let mut created = Vec::with_capacity(count);
    let provider = env.ext.get::<State>().provider;
    for _ in 0..count {
        let target = match env.ext.get::<State>().gpu.as_ref() {
            Some(gpu) if p.SwapEffect == 2 => {
                gpu.presentation_target(p.BackBufferWidth, p.BackBufferHeight, false)
            }
            Some(gpu) => gpu.target(p.BackBufferWidth, p.BackBufferHeight, false),
            None => return Err(UNAVAILABLE),
        };
        let target = match target {
            Ok(t) => t.with_alpha_mode(format::alpha_mode(p.BackBufferFormat)),
            Err(Error::Invalid(_)) => {
                release_extra_back_buffers(env, created);
                return Err(INVALID);
            }
            Err(_) => {
                release_extra_back_buffers(env, created);
                return Err(DEVICE_LOST);
            }
        };
        let Ok(surface) = (provider.insert)(env.ext, target) else {
            release_extra_back_buffers(env, created);
            return Err(OUT_OF_MEMORY);
        };
        let Some(id) = swap_chain_back_buffer(env, device, p, surface, true, owner) else {
            let _ = (provider.remove)(env.ext, env.vm.mem_mut(), surface);
            release_extra_back_buffers(env, created);
            return Err(OUT_OF_MEMORY);
        };
        created.push(id);
    }
    Ok(created)
}
pub(super) fn release_extra_back_buffers(env: &mut ServiceEnv<'_>, buffers: Vec<Id>) {
    for id in buffers {
        if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id) {
            super::destroy(env, dead);
        }
    }
}
#[win32(d3d9,name="IDirect3DDevice9::GetBackBuffer",level=implement)]
pub(super) fn back_buffer(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    swap: u32,
    index: u32,
    kind: i32,
    output: GuestPtr<u32>,
) -> Outcome {
    crate::run_service_with(env, |env| {
        if env.vm.mem_mut().write_u32(output.addr().into(), 0).is_err() {
            return ServiceOutcome::Return(INVALID);
        }
        if device(env, this.addr()).is_none() || swap != 0 {
            return ServiceOutcome::Return(INVALID);
        }
        let owner = com(env)
            .identity::<Payload>(&env.services.objects, this.addr().into())
            .unwrap();
        back_buffer_of(
            env,
            owner,
            swapchain::SwapTarget::Implicit,
            index,
            kind,
            output,
        )
    })
}
pub(super) fn back_buffer_of_op(
    env: &mut ServiceEnv<'_>,
    device_id: Id,
    target: swapchain::SwapTarget,
    index: u32,
    kind: i32,
) -> Result<u32, u32> {
    if kind != 0 {
        return Err(INVALID);
    }
    let buffer_id =
        swapchain::chain(env, device_id, target).and_then(|chain| chain.back_buffer_at(index));
    let Some(buffer_id) = buffer_id else {
        return Err(INVALID);
    };
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, buffer_id) else {
        return Err(INVALID);
    };
    let pointer = r.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
pub(super) fn back_buffer_of(
    env: &mut ServiceEnv<'_>,
    device_id: Id,
    target: swapchain::SwapTarget,
    index: u32,
    kind: i32,
    output: GuestPtr<u32>,
) -> ServiceOutcome {
    if env.vm.mem_mut().write_u32(output.addr().into(), 0).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = match back_buffer_of_op(env, device_id, target, index, kind) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    if env
        .vm
        .mem_mut()
        .write_u32(output.addr().into(), pointer)
        .is_err()
    {
        release(env, pointer);
        return ServiceOutcome::Return(INVALID);
    }
    ServiceOutcome::Return(0)
}
pub(super) fn create_texture_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    width: u32,
    height: u32,
    levels: u32,
    usage: u32,
    format: u32,
    pool: i32,
    shared: bool,
) -> Result<(u32, Id, Vec<Target>), u32> {
    if device(env, this).is_none() {
        return Err(INVALID);
    }
    let usage = usage & !0x10;
    if usage == 2 && pool == 0 && levels == 1 && !shared {
        let device = com(env)
            .identity::<Payload>(&env.services.objects, this.into())
            .unwrap();
        let (pointer, _) = depth::make(env, device, width, height, format, Kind::Texture)?;
        return Ok((pointer, device, Vec::new()));
    }
    let autogen = usage & AUTOGEN != 0;
    if autogen && (pool == 2 || levels > 1) {
        return Err(INVALID);
    }
    let gpu = env.ext.get::<State>().gpu.as_ref();
    let backing = gpu
        .filter(|_| pool < 2)
        .and_then(|g| format::texture_storage(g, format, usage).map(|s| (g, s)));
    if shared
        || !format::is_supported_texture(format)
        || !(0..=3).contains(&pool)
        || usage & !(1 | 0x200 | AUTOGEN) != 0
        || (autogen && pool == 3)
        || (pool != 0 && usage & 1 != 0)
        || (pool == 1 && usage & 0x200 != 0)
        || (usage & 1 != 0 && usage & 0x200 != 0)
        || (pool < 2 && backing.is_none())
    {
        let reason = if !format::is_supported_texture(format) {
            "pixel format is unsupported (supported: 21/22/23/26/28/50/DXT1-DXT5)"
        } else if usage & 1 != 0 && backing.is_none() {
            "render-target format is unavailable"
        } else {
            "usage/pool or shared-handle combination is unsupported"
        };
        adv_abi::warn_unavailable_service(
            env,
            "IDirect3DDevice9::CreateTexture",
            &format!("{reason}: format={format}, usage={usage:#x}, pool={pool}"),
        );
        return Err(UNAVAILABLE);
    }
    let levels = match &backing {
        Some((_, storage)) if autogen => u32::from(!storage.generates_mips()),
        _ => levels,
    };
    let desc = D3DSURFACE_DESC {
        Format: format,
        Type: 1,
        Usage: usage,
        Pool: pool,
        MultiSampleType: 0,
        MultiSampleQuality: 0,
        Width: width,
        Height: height,
    };
    let Some((mut levels, len)) = level_layout(desc, levels) else {
        return Err(INVALID);
    };
    let mut initial_targets = Vec::new();
    if let Some((gpu, storage)) = backing {
        let target = match storage.allocate_texture(gpu, desc, levels.len() as u32) {
            Ok(t) => t,
            Err(e) => {
                adv_abi::warn_unavailable_service(
                    env,
                    "IDirect3DDevice9::CreateTexture",
                    &format!(
                        "{width}x{height} levels={} format={format} usage={usage:#x} pool={pool}: {e:?}",
                        levels.len()
                    ),
                );
                return Err(match gpu_error(e) {
                    ServiceOutcome::Return(code) => code,
                    _ => DEVICE_LOST,
                });
            }
        };
        let provider = env.ext.get::<State>().provider;
        for index in 0..levels.len() {
            let view = if index == 0 {
                target.clone()
            } else {
                target.mip_level(index as u32).unwrap()
            };
            if usage & 1 != 0 {
                initial_targets.push(view.clone());
            }
            match (provider.insert)(env.ext, view) {
                Ok(surface) => levels[index].surface = Some(surface),
                Err(_) => {
                    adv_abi::warn_unavailable_service(
                        env,
                        "IDirect3DDevice9::CreateTexture",
                        "surface table is full",
                    );
                    remove_levels(env, &levels);
                    return Err(OUT_OF_MEMORY);
                }
            }
        }
    }
    let storage = if usage & 1 == 0 {
        alloc_storage(env, len)
    } else {
        Some(0)
    };
    let Some(storage) = storage else {
        adv_abi::warn_unavailable_service(
            env,
            "IDirect3DDevice9::CreateTexture",
            &format!("guest storage of {len} bytes"),
        );
        remove_levels(env, &levels);
        return Err(OUT_OF_MEMORY);
    };
    let device = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let generated = autogen && levels.len() > 1;
    let Some((pointer, id)) = make(
        env,
        Resource {
            pointer: 0,
            device,
            kind: Kind::Texture,
            desc,
            depth: None,
            surface: levels[0].surface,
            storage,
            owns_surface: pool < 2,
            back_buffer: None,
            lockable: false,
            lock: None,
            offscreen_shadow: None,
            container: None,
            levels,
            level: 0,
            lod: 0,
            common: resources::Common::default(),
            auto_filter: 2,
        },
    ) else {
        return Err(OUT_OF_MEMORY);
    };
    if generated
        && let Some(Payload::Device(d)) =
            com(env).get_identity_mut(&mut env.services.objects, device)
    {
        d.stale_mips.insert(id.key(), false);
    }
    Ok((pointer, device, initial_targets))
}
#[win32(d3d9,name="IDirect3DDevice9::CreateTexture",level=implement)]
pub(super) fn create_texture(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    width: u32,
    height: u32,
    levels: u32,
    usage: u32,
    format: u32,
    pool: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
) -> Outcome {
    if output.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let (pointer, device, initial_targets) = match env.with_service_env(|env| {
        create_texture_op(
            env,
            this.addr(),
            width,
            height,
            levels,
            usage,
            format,
            pool,
            !shared.is_null(),
        )
    }) {
        Ok(created) => created,
        Err(code) => return Outcome::Return(code),
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return Outcome::Return(INVALID);
    }
    crate::run_service_with(env, |env| {
        targets::clear_initial(env, device, initial_targets)
    })
}
/// A full 4096-square ARGB mip chain, the largest texture the caps advertise.
const CHAIN_BYTES: u32 = 89_478_484;
/// One checked guest allocation spans every level. GPU views and COM metadata
/// remain bounded by the full chain; they do not own separate pixel buffers.
fn level_layout(desc: D3DSURFACE_DESC, count: u32) -> Option<(Vec<Level>, u32)> {
    if desc.Width == 0 || desc.Height == 0 {
        return None;
    }
    let maximum = 32 - desc.Width.max(desc.Height).leading_zeros();
    let count = if count == 0 { maximum } else { count };
    if count > maximum {
        return None;
    }
    let mut length = 0u32;
    let mut levels = Vec::with_capacity(count as usize);
    for index in 0..count {
        let mut level_desc = desc;
        level_desc.Width = (desc.Width >> index).max(1);
        level_desc.Height = (desc.Height >> index).max(1);
        let bytes = format::length(level_desc.Format, level_desc.Width, level_desc.Height)?;
        let offset = length;
        let stored = index == 0 || desc.Usage & AUTOGEN == 0;
        if stored {
            length = length.checked_add(bytes).filter(|&n| n <= CHAIN_BYTES)?;
        }
        levels.push(Level {
            desc: level_desc,
            offset,
            surface: None,
            interface: None,
            lock: None,
            // Generated sublevels hold no CPU pixels to upload.
            dirty: stored.then_some(Rect {
                x: 0,
                y: 0,
                w: level_desc.Width,
                h: level_desc.Height,
            }),
            upload_probe: None,
        });
    }
    Some((levels, length))
}
fn remove_levels(env: &mut ServiceEnv<'_>, levels: &[Level]) {
    let provider = env.ext.get::<State>().provider;
    for surface in levels.iter().filter_map(|level| level.surface) {
        let _ = (provider.remove)(env.ext, env.vm.mem_mut(), surface);
    }
}
#[win32(d3d9,name="IDirect3DSurface9::GetDesc",level=implement)]
fn surface_desc(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<D3DSURFACE_DESC>) -> u32 {
    let Some(desc) = env.with_service_env(|env| {
        resource(env, this.addr())
            .filter(|r| r.kind == Kind::Surface)
            .map(|r| r.desc)
    }) else {
        return INVALID;
    };
    if output.write(env.cpu, desc).is_ok() {
        0
    } else {
        INVALID
    }
}
#[win32(d3d9,name="IDirect3DTexture9::GetLevelDesc",level=implement)]
fn texture_desc(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    level: u32,
    output: GuestPtr<D3DSURFACE_DESC>,
) -> u32 {
    let Some(desc) = env.with_service_env(|env| {
        resource(env, this.addr())
            .filter(|r| r.kind == Kind::Texture)
            .and_then(|r| r.public_levels().get(level as usize))
            .map(|selected| selected.desc)
    }) else {
        return INVALID;
    };
    if output.write(env.cpu, desc).is_ok() {
        0
    } else {
        INVALID
    }
}
pub(super) fn texture_levels_op(env: &ServiceEnv<'_>, this: u32) -> u32 {
    resource(env, this)
        .filter(|r| r.kind == Kind::Texture)
        .map_or(0, |r| r.public_levels().len() as u32)
}
#[win32(d3d9,name="IDirect3DTexture9::GetLevelCount",level=implement)]
pub(super) fn texture_levels(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| texture_levels_op(env, this.addr()))
}
pub(super) fn texture_set_lod_op(env: &mut ServiceEnv<'_>, this: u32, lod: u32) -> u32 {
    let Some(Payload::Resource(r)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, this.into())
    else {
        return 0;
    };
    if r.kind != Kind::Texture || r.desc.Pool != 1 {
        return 0;
    }
    let old = r.lod;
    r.lod = lod.min((r.public_levels().len() as u32).saturating_sub(1));
    old
}
#[win32(d3d9,name="IDirect3DTexture9::SetLOD",level=implement)]
pub(super) fn texture_set_lod(env: &mut Env<'_>, this: GuestPtr<()>, lod: u32) -> u32 {
    env.with_service_env(|env| texture_set_lod_op(env, this.addr(), lod))
}
pub(super) fn texture_get_lod_op(env: &ServiceEnv<'_>, this: u32) -> u32 {
    resource(env, this)
        .filter(|r| r.kind == Kind::Texture && r.desc.Pool == 1)
        .map_or(0, |r| r.lod)
}
#[win32(d3d9,name="IDirect3DTexture9::GetLOD",level=implement)]
pub(super) fn texture_get_lod(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| texture_get_lod_op(env, this.addr()))
}
#[win32(d3d9,name="IDirect3DTexture9::LockRect",level=implement)]
pub(super) fn texture_lock(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    level: u32,
    output: GuestPtr<D3DLOCKED_RECT>,
    rectangle: GuestPtr<RECT>,
    flags: u32,
) -> Outcome {
    let rect = if rectangle.is_null() {
        None
    } else {
        match rectangle.read(env.cpu) {
            Ok(rect) => Some(rect),
            Err(_) => {
                // Validate receiver/level/flags before reporting bad rect if needed;
                // both fail with INVALID.
                return Outcome::Return(INVALID);
            }
        }
    };
    crate::run_service_with(env, |env| {
        texture_lock_op(
            env,
            this.addr(),
            level,
            readback::LockOutput::Win32(output),
            rect,
            flags,
        )
    })
}
pub(super) fn texture_lock_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    level: u32,
    output: readback::LockOutput,
    rectangle: Option<RECT>,
    flags: u32,
) -> ServiceOutcome {
    if resource(env, this).is_some_and(|r| dc::leased(env, r) || update_texture::reserved(env, r)) {
        return ServiceOutcome::Return(INVALID);
    }
    let Some(r) = resource(env, this).filter(|r| r.kind == Kind::Texture) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(selected) = r.public_levels().get(level as usize).copied() else {
        return ServiceOutcome::Return(INVALID);
    };
    let flags = if r.desc.Usage & 0x200 == 0 {
        flags & !0x2000
    } else {
        flags
    };
    if selected.lock.is_some()
        || r.storage == 0
        || r.desc.Usage & 1 != 0
        || (r.desc.Pool == 0 && r.desc.Usage & 0x200 == 0)
        || flags & !(0x10 | 0x800 | 0x2000 | 0x8000) != 0
        || (flags & 0x2000 != 0
            && (r.desc.Usage & 0x200 == 0
                || level != 0
                || rectangle.is_some()
                || flags & 0x10 != 0))
    {
        return ServiceOutcome::Return(INVALID);
    }
    if has_cpu_dirty_storage(r) && !locked(env, r) && r.levels.iter().any(|l| l.dirty.is_some()) {
        let tex_id = com(env).identity::<Payload>(&env.services.objects, this.into());
        let is_bound = tex_id.is_some_and(|id| {
            matches!(
                com(env).get_identity(&env.services.objects, r.device),
                Some(Payload::Device(d)) if {
                    let hot = d.hot.borrow();
                    hot.texture == Some(id) || hot.shaders.textures[1..].contains(&Some(id))
                }
            )
        });
        let resident = r.levels.iter().all(|l| l.surface.is_some());
        if is_bound || (flags & 0x10 == 0 && flags & 0x8000 != 0) || (resident && flags & 0x10 != 0)
        {
            let outcome = dirty::flush(env, this);
            return recording::follow(env, outcome, move |env| {
                texture_lock_op(env, this, level, output, rectangle, flags)
            });
        }
    }
    let rect = match rectangle {
        None => Rect {
            x: 0,
            y: 0,
            w: selected.desc.Width,
            h: selected.desc.Height,
        },
        Some(rect) => {
            if rect.left < 0
                || rect.top < 0
                || rect.right <= rect.left
                || rect.bottom <= rect.top
                || rect.right as u32 > selected.desc.Width
                || rect.bottom as u32 > selected.desc.Height
            {
                return ServiceOutcome::Return(INVALID);
            }
            Rect {
                x: rect.left as u32,
                y: rect.top as u32,
                w: (rect.right - rect.left) as u32,
                h: (rect.bottom - rect.top) as u32,
            }
        }
    };
    if !format::valid_rect(
        selected.desc.Format,
        selected.desc.Width,
        selected.desc.Height,
        rect,
    ) {
        return ServiceOutcome::Return(INVALID);
    }
    let Some(pitch) = format::pitch(selected.desc.Format, selected.desc.Width) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(offset) = format::offset(selected.desc.Format, pitch, rect.x, rect.y) else {
        return ServiceOutcome::Return(INVALID);
    };
    let owner = r.device;
    let storage = r.storage + u64::from(selected.offset);
    let bits = storage + u64::from(offset);
    if !output.writable(env) {
        return ServiceOutcome::Return(INVALID);
    }
    if let Some(Payload::Resource(r)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, this.into())
    {
        r.levels[level as usize].lock = Some(Lock {
            rectangle: rect,
            flags,
            ready: true,
        });
        if flags & 0x10 == 0 && (flags & 0x8000 == 0 || r.desc.Pool == 0) {
            if level == 0 {
                for (index, selected) in r.public_levels_mut().iter_mut().enumerate() {
                    selected.mark_scaled(rect, index as u32);
                }
            } else {
                r.levels[level as usize].mark(rect);
            }
        }
    }
    if let Some(id) = com(env).identity::<Payload>(&env.services.objects, this.into()) {
        invalidate_hot_texture(env, id);
    }
    if let Err(code) = output.publish(env, pitch as i32, bits) {
        drop_lock(env, this, level);
        return ServiceOutcome::Return(code);
    }
    if flags & 0x10 == 0 {
        recording::invalidate_readback_destination(env, owner, storage);
    }
    #[cfg(feature = "d3d9-counters")]
    env.ext.get_mut::<State>().frames.mapped(flags & 0x10 != 0);
    ServiceOutcome::Return(0)
}
#[win32(d3d9,name="IDirect3DTexture9::UnlockRect",level=implement)]
pub(super) fn texture_unlock(env: &mut Env<'_>, this: GuestPtr<()>, level: u32) -> Outcome {
    crate::run_service_with(env, |env| texture_unlock_op(env, this.addr(), level))
}
pub(super) fn texture_unlock_op(env: &mut ServiceEnv<'_>, this: u32, level: u32) -> ServiceOutcome {
    if resource(env, this).is_some_and(|r| dc::leased(env, r)) {
        return ServiceOutcome::Return(INVALID);
    }
    texture_unlock_internal(env, this, level)
}
pub(super) fn has_cpu_dirty_storage(r: &Resource) -> bool {
    r.kind == Kind::Texture
        && r.storage != 0
        && (r.desc.Pool == 1 || (r.desc.Pool == 0 && r.desc.Usage & 0x200 != 0))
}
pub(super) fn texture_unlock_internal(
    env: &mut ServiceEnv<'_>,
    this: u32,
    level: u32,
) -> ServiceOutcome {
    if resource(env, this).is_some_and(|r| update_texture::reserved(env, r)) {
        return ServiceOutcome::Return(INVALID);
    }
    let Some(r) = resource(env, this).filter(|r| r.kind == Kind::Texture) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(selected) = r.public_levels().get(level as usize).copied() else {
        return ServiceOutcome::Return(INVALID);
    };
    let owner = r.device;
    let dirty_capable = has_cpu_dirty_storage(r);
    let Some(lock) = selected.lock else {
        // The authored native oracle confirms repeated UnlockRect on a valid
        // texture level succeeds. Invalid interfaces/levels still fail above.
        if dirty_capable
            && r.levels.iter().any(|l| l.dirty.is_some())
            && let Some(id) = com(env).identity::<Payload>(&env.services.objects, this.into())
        {
            dirty::mark_pending(env, owner, id);
        }
        return ServiceOutcome::Return(0);
    };
    if !lock.ready {
        return ServiceOutcome::Return(INVALID);
    }
    let mut has_dirty = false;
    if let Some(Payload::Resource(r)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, this.into())
    {
        r.levels[level as usize].lock = None;
        has_dirty = dirty_capable && r.levels.iter().any(|l| l.dirty.is_some());
    }
    if has_dirty && let Some(id) = com(env).identity::<Payload>(&env.services.objects, this.into())
    {
        dirty::mark_pending(env, owner, id);
    }
    ServiceOutcome::Return(0)
}
#[win32(d3d9,name="IDirect3DDevice9::SetTexture",level=state)]
pub(super) fn set_texture(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    stage: u32,
    texture: GuestPtr<()>,
) -> Outcome {
    crate::run_service_with(env, |env| {
        set_texture_op(env, this.addr(), stage, texture.addr())
    })
}
pub(super) fn set_texture_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    stage: u32,
    texture: u32,
) -> ServiceOutcome {
    let Some(device) = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .filter(|_| super::device(env, this).is_some())
    else {
        return ServiceOutcome::Return(INVALID);
    };
    if super::programmable::sampler_slot(stage).is_none() {
        return ServiceOutcome::Return(INVALID);
    }
    if texture != 0
        && let Some(tex_id) = com(env).identity::<Payload>(&env.services.objects, texture.into())
        && resource(env, texture).is_some_and(|r| {
            r.kind == Kind::Texture
                && ((r.desc.Pool == 1 && residency::cold(env, texture))
                    || dirty::needs_flush(env, tex_id, r))
        })
    {
        let Some(r) = resource(env, texture).filter(|r| r.device == device) else {
            return ServiceOutcome::Return(INVALID);
        };
        // Binding a CPU-locked texture is valid. Unlock or DC release flushes it;
        // draws in between sample the last uploaded contents.
        if !locked(env, r) {
            let restored = residency::ensure(env, texture);
            if restored != 0 {
                return ServiceOutcome::Return(restored);
            }
            let outcome = dirty::flush(env, texture);
            return texture_restored(env, this, stage, texture, outcome);
        }
    }
    ServiceOutcome::Return(set_texture_binding(env, this, stage, texture))
}
fn texture_restored(
    env: &mut ServiceEnv<'_>,
    device: u32,
    stage: u32,
    texture: u32,
    outcome: ServiceOutcome,
) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Return(0) => {
            ServiceOutcome::Return(set_texture_binding(env, device, stage, texture))
        }
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => ServiceOutcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let result = then(env, resume);
                texture_restored(env, device, stage, texture, result)
            }),
        },
        other => other,
    }
}
pub(super) fn is_texture_clean(env: &ServiceEnv<'_>, pointer: u32) -> bool {
    let Some(id) = com(env).identity::<Payload>(&env.services.objects, pointer.into()) else {
        return false;
    };
    resource(env, pointer).is_some_and(|r| {
        if r.desc.Pool == 1 {
            !residency::cold(env, pointer)
                && !r.levels.iter().any(|l| l.dirty.is_some())
                && !locked(env, r)
        } else if has_cpu_dirty_storage(r) {
            !dirty::is_pending(env, r.device, id) && !locked(env, r)
        } else {
            true
        }
    })
}
pub(super) fn invalidate_hot_texture(env: &ServiceEnv<'_>, id: Id) {
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return;
    };
    let device_id = r.device;
    let pointer = r.container.map_or(r.pointer, |c| {
        com(env)
            .get_identity(&env.services.objects, c)
            .and_then(|p| match p {
                Payload::Resource(parent) => Some(parent.pointer),
                _ => None,
            })
            .unwrap_or(r.pointer)
    });
    if let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, device_id) {
        d.hot.borrow_mut().clear_texture_clean(pointer);
    }
}
fn set_texture_binding(env: &mut ServiceEnv<'_>, this: u32, stage: u32, texture: u32) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    let Some(slot) = super::programmable::sampler_slot(stage) else {
        return INVALID;
    };
    let old = {
        let hot = d.hot.borrow();
        if slot == 0 {
            hot.texture
        } else {
            hot.shaders.textures[slot]
        }
    };
    let device_id = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let candidate = if texture == 0 {
        None
    } else {
        let Some(id) = com(env).identity::<Payload>(&env.services.objects, texture.into()) else {
            return INVALID;
        };
        Some(id)
    };
    if d.recording.is_none() && old == candidate {
        if texture != 0 {
            let hot = Rc::clone(&d.hot);
            if is_texture_clean(env, texture) {
                hot.borrow_mut().set_texture_slot(slot, texture, true);
            }
        }
        return 0;
    }
    let (new, new_ptr) = if texture == 0 {
        (None, 0)
    } else {
        let Some(Payload::Resource(r)) =
            candidate.and_then(|id| com(env).get_identity(&env.services.objects, id))
        else {
            return INVALID;
        };
        if r.kind != Kind::Texture || r.device != device_id || r.desc.Pool > 1 {
            return INVALID;
        }
        (candidate, r.pointer)
    };
    if let Some(result) =
        super::shaders::stateblocks::record_texture_slot(env, device_id, slot, new)
    {
        return result;
    }
    if old == new {
        if new_ptr != 0 && is_texture_clean(env, new_ptr) {
            device(env, this)
                .unwrap()
                .hot
                .borrow_mut()
                .set_texture_slot(slot, new_ptr, true);
        }
        return 0;
    }
    if let Some(id) = new
        && !com(env).retain_internal(&mut env.services.objects, id)
    {
        return OUT_OF_MEMORY;
    }
    let clean = new_ptr != 0 && is_texture_clean(env, new_ptr);
    if let Some(Payload::Device(d)) =
        com(env).get_identity_mut(&mut env.services.objects, device_id)
    {
        d.hot.borrow_mut().bind_texture(slot, new, new_ptr, clean);
    }
    if let Some(id) = old
        && let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id)
    {
        super::destroy(env, dead);
    }
    0
}

pub(super) fn get_texture_op(env: &mut ServiceEnv<'_>, this: u32, stage: u32) -> Result<u32, u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    let Some(slot) = super::programmable::sampler_slot(stage) else {
        return Err(INVALID);
    };
    let Some(id) = ({
        let hot = d.hot.borrow();
        if slot == 0 {
            hot.texture
        } else {
            hot.shaders.textures[slot]
        }
    }) else {
        return Ok(0);
    };
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return Err(INVALID);
    };
    let pointer = r.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}

#[win32(d3d9,name="IDirect3DDevice9::GetTexture",level=implement)]
fn get_texture(env: &mut Env<'_>, this: GuestPtr<()>, stage: u32, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| get_texture_op(env, this.addr(), stage)) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if pointer == 0 {
        return 0;
    }
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}

pub(super) const NOT_FOUND: u32 = 0x88760866;
pub(super) const MORE_DATA: u32 = 0x88760867;

#[derive(Default)]
pub(super) struct Common {
    pub(super) private: BTreeMap<Iid, PrivateData>,
    priority: u32,
}
#[derive(Clone)]
pub(super) enum PrivateData {
    Bytes(Vec<u8>),
    Unknown(u32),
    Unknown64(u64),
}
pub(super) fn common<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<(&'a Common, i32)> {
    match com(env).get::<Payload>(&env.services.objects, pointer.into())? {
        Payload::Resource(r) => Some((&r.common, r.desc.Pool)),
        Payload::Buffer(b) => Some((&b.common, b.pool)),
        _ => None,
    }
}
pub(super) fn common_mut<'a>(
    env: &'a mut ServiceEnv<'_>,
    pointer: u32,
) -> Option<(&'a mut Common, i32)> {
    match com(env).get_mut::<Payload>(&mut env.services.objects, pointer.into())? {
        Payload::Resource(r) => Some((&mut r.common, r.desc.Pool)),
        Payload::Buffer(b) => Some((&mut b.common, b.pool)),
        _ => None,
    }
}
pub(super) fn destroy_common(env: &mut ServiceEnv<'_>, common: Common) {
    for value in common.private.into_values() {
        match value {
            PrivateData::Unknown(pointer) => {
                env.ext.get_mut::<State>().private_releases.push(pointer);
            }
            PrivateData::Unknown64(pointer) => {
                env.ext.get_mut::<State>().private_releases64.push(pointer);
            }
            PrivateData::Bytes(_) => {}
        }
    }
}
// Destruction can happen in a binding transfer or after an asynchronous copy.
// Complete guest releases at that operation's ABI boundary, outside host borrows.
pub(super) fn finish_private_releases_win32(env: &mut Env<'_>, outcome: Outcome) -> Outcome {
    match outcome {
        Outcome::Call {
            target,
            args,
            then,
            stack,
            unwindable,
        } => Outcome::Call {
            target,
            args,
            stack,
            unwindable,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                finish_private_releases_win32(env, outcome)
            }),
        },
        Outcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                finish_private_releases_win32(env, outcome)
            }),
        },
        Outcome::Defer { then } => Outcome::defer(move |env| {
            let outcome = then(env);
            finish_private_releases_win32(env, outcome)
        }),
        outcome => {
            let Some(pointer) = env.ext.get_mut::<State>().private_releases.pop() else {
                return outcome;
            };
            unknown_call(env, pointer, 2, move |env| {
                finish_private_releases_win32(env, outcome)
            })
        }
    }
}
pub(super) fn finish_private_releases(
    env: &mut ServiceEnv<'_>,
    outcome: ServiceOutcome,
) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Call {
            target,
            abi,
            args,
            then,
        } => ServiceOutcome::Call {
            target,
            abi,
            args,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                finish_private_releases(env, outcome)
            }),
        },
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => ServiceOutcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                finish_private_releases(env, outcome)
            }),
        },
        ServiceOutcome::Defer { then } => ServiceOutcome::defer(move |env| {
            let outcome = then(env);
            finish_private_releases(env, outcome)
        }),
        outcome => {
            if env.is_64() {
                let Some(pointer) = env.ext.get_mut::<State>().private_releases64.pop() else {
                    return outcome;
                };
                return unknown_call_service(env, pointer, 2, move |env| {
                    finish_private_releases(env, outcome)
                });
            }
            let Some(pointer) = env.ext.get_mut::<State>().private_releases.pop() else {
                return outcome;
            };
            unknown_call_service(env, u64::from(pointer), 2, move |env| {
                finish_private_releases(env, outcome)
            })
        }
    }
}
fn unknown_call_service(
    env: &mut ServiceEnv<'_>,
    pointer: u64,
    slot: u32,
    then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let target = if env.is_64() {
        env.vm
            .mem()
            .read_u64(pointer)
            .and_then(|table| env.vm.mem().read_u64(table + u64::from(slot) * 8))
    } else {
        env.vm
            .mem()
            .read_u32(pointer)
            .and_then(|table| {
                env.vm
                    .mem()
                    .read_u32(u64::from(table) + u64::from(slot) * 4)
            })
            .map(u64::from)
    };
    let Ok(target) = target else {
        return ServiceOutcome::Return(INVALID);
    };
    if target == 0 {
        return ServiceOutcome::Return(INVALID);
    }
    ServiceOutcome::call(
        target,
        adv_machine::CallAbi::Windows,
        [pointer],
        move |env, _| then(env),
    )
}
fn unknown_call(
    env: &mut Env<'_>,
    pointer: u32,
    slot: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    let target = env
        .cpu
        .read_u32(pointer)
        .and_then(|table| env.cpu.read_u32(table + slot * 4));
    let Ok(target) = target else {
        return Outcome::Return(INVALID);
    };
    if target == 0 {
        return Outcome::Return(INVALID);
    }
    Outcome::call(target, [pointer], move |env, _| then(env))
}
fn register_common(registry: &mut Registry) {
    macro_rules! methods {
        ($interface:literal, $($api:ident => $method:literal),+ $(,)?) => {
            $(registry.register(adv_abi::Api {
                name: concat!($interface, "::", $method), ..$api
            });)+
        };
    }
    macro_rules! resource_interface {
        ($interface:literal) => {
            methods!($interface,
                resource_device_ABI => "GetDevice",
                resource_type_ABI => "GetType",
                set_private_ABI => "SetPrivateData",
                get_private_ABI => "GetPrivateData",
                free_private_ABI => "FreePrivateData",
                set_priority_ABI => "SetPriority",
                get_priority_ABI => "GetPriority",
                preload_ABI => "PreLoad",
            );
        };
    }
    resource_interface!("IDirect3DResource9");
    resource_interface!("IDirect3DSurface9");
    resource_interface!("IDirect3DTexture9");
    resource_interface!("IDirect3DBaseTexture9");
    resource_interface!("IDirect3DVertexBuffer9");
    resource_interface!("IDirect3DIndexBuffer9");
    macro_rules! texture_interface {
        ($interface:literal) => {
            methods!($interface,
                texture_levels_ABI => "GetLevelCount",
                texture_set_lod_ABI => "SetLOD",
                texture_get_lod_ABI => "GetLOD",
                set_auto_filter_ABI => "SetAutoGenFilterType",
                get_auto_filter_ABI => "GetAutoGenFilterType",
                generate_mips_ABI => "GenerateMipSubLevels",
            );
        };
    }
    texture_interface!("IDirect3DBaseTexture9");
    texture_interface!("IDirect3DTexture9");
}
#[win32(d3d9, name = "IDirect3DResource9::SetPrivateData", level = implement)]
fn set_private(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    guid: GuestPtr<Iid>,
    data: GuestPtr<()>,
    size: u32,
    flags: u32,
) -> Outcome {
    let Ok(guid) = guid.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    if env.with_service_env(|env| common(env, this.addr()).is_none()) {
        return Outcome::Return(INVALID);
    }
    if flags & !1 != 0 {
        adv_abi::warn_unavailable(
            env,
            "IDirect3DResource9::SetPrivateData",
            "private data flags other than D3DSPD_IUNKNOWN are unsupported",
        );
        return Outcome::Return(UNAVAILABLE);
    }
    if flags == 1 {
        if size != 4 || data.is_null() {
            return Outcome::Return(INVALID);
        }
        unknown_call(env, data.addr(), 1, move |env| {
            store_private(env, this.addr(), guid, PrivateData::Unknown(data.addr()))
        })
    } else {
        if adv_abi::guest::check_range(env.cpu, data.addr(), size, Prot::READ).is_err() {
            return Outcome::Return(INVALID);
        }
        let mut bytes = vec![0; size as usize];
        if env.cpu.read(data.addr(), &mut bytes).is_err() {
            return Outcome::Return(INVALID);
        }
        store_private(env, this.addr(), guid, PrivateData::Bytes(bytes))
    }
}
fn store_private(env: &mut Env<'_>, pointer: u32, guid: Iid, value: PrivateData) -> Outcome {
    let inserted = env.with_service_env(|env| {
        let (common, _) = common_mut(env, pointer)?;
        Some(common.private.insert(guid, value.clone()))
    });
    let Some(old) = inserted else {
        if let PrivateData::Unknown(pointer) = value {
            return unknown_call(env, pointer, 2, |_| Outcome::Return(INVALID));
        }
        return Outcome::Return(INVALID);
    };
    if let Some(PrivateData::Unknown(old)) = old {
        unknown_call(env, old, 2, |_| Outcome::Return(0))
    } else {
        Outcome::Return(0)
    }
}
#[win32(d3d9, name = "IDirect3DResource9::GetPrivateData", level = implement)]
fn get_private(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    guid: GuestPtr<Iid>,
    data: GuestPtr<()>,
    size: GuestPtr<u32>,
) -> Outcome {
    let Ok(guid) = guid.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    let Some(value) = env.with_service_env(|env| {
        let (common, _) = common(env, this.addr())?;
        Some(common.private.get(&guid).cloned())
    }) else {
        return Outcome::Return(INVALID);
    };
    let Some(value) = value else {
        return Outcome::Return(NOT_FOUND);
    };
    let Ok(capacity) = size.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    let needed = match &value {
        PrivateData::Bytes(bytes) => bytes.len() as u32,
        PrivateData::Unknown(_) => 4,
        PrivateData::Unknown64(_) => 8,
    };
    if size.write(env.cpu, needed).is_err() {
        return Outcome::Return(INVALID);
    }
    if data.is_null() {
        return Outcome::Return(0);
    }
    if capacity < needed {
        return Outcome::Return(MORE_DATA);
    }
    match value {
        PrivateData::Bytes(bytes) => {
            if adv_abi::guest::check_range(env.cpu, data.addr(), needed, Prot::WRITE).is_err() {
                return Outcome::Return(INVALID);
            }
            Outcome::Return(env.cpu.write(data.addr(), &bytes).map_or(INVALID, |()| 0))
        }
        PrivateData::Unknown(pointer) => {
            if GuestPtr::<u32>::new(data.addr())
                .write(env.cpu, pointer)
                .is_err()
            {
                return Outcome::Return(INVALID);
            }
            unknown_call(env, pointer, 1, |_| Outcome::Return(0))
        }
        PrivateData::Unknown64(_) => Outcome::Return(INVALID),
    }
}
#[win32(d3d9, name = "IDirect3DResource9::FreePrivateData", level = implement)]
fn free_private(env: &mut Env<'_>, this: GuestPtr<()>, guid: GuestPtr<Iid>) -> Outcome {
    let Ok(guid) = guid.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    let Some(removed) = env.with_service_env(|env| {
        let (common, _) = common_mut(env, this.addr())?;
        Some(common.private.remove(&guid))
    }) else {
        return Outcome::Return(INVALID);
    };
    match removed {
        Some(PrivateData::Unknown(pointer)) => {
            unknown_call(env, pointer, 2, |_| Outcome::Return(0))
        }
        Some(PrivateData::Bytes(_) | PrivateData::Unknown64(_)) => Outcome::Return(0),
        None => Outcome::Return(NOT_FOUND),
    }
}
pub(super) fn set_priority_op(env: &mut ServiceEnv<'_>, this: u32, priority: u32) -> u32 {
    let Some((common, pool)) = common_mut(env, this) else {
        return 0;
    };
    if pool == 0 {
        return 0;
    }
    std::mem::replace(&mut common.priority, priority)
}
#[win32(d3d9, name = "IDirect3DResource9::SetPriority", level = implement)]
pub(super) fn set_priority(env: &mut Env<'_>, this: GuestPtr<()>, priority: u32) -> u32 {
    env.with_service_env(|env| set_priority_op(env, this.addr(), priority))
}
pub(super) fn get_priority_op(env: &ServiceEnv<'_>, this: u32) -> u32 {
    common(env, this).map_or(
        0,
        |(common, pool)| if pool == 0 { 0 } else { common.priority },
    )
}
#[win32(d3d9, name = "IDirect3DResource9::GetPriority", level = implement)]
pub(super) fn get_priority(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| get_priority_op(env, this.addr()))
}
#[win32(d3d9, name = "IDirect3DResource9::PreLoad", level = implement)]
pub(super) fn preload(_env: &mut Env<'_>, _this: GuestPtr<()>) {}
pub(super) fn set_auto_filter_op(env: &mut ServiceEnv<'_>, this: u32, filter: i32) -> u32 {
    if resource(env, this).is_none_or(|r| r.kind != Kind::Texture) {
        return INVALID;
    }
    if !matches!(filter, 1 | 2) {
        adv_abi::warn_unavailable_service(
            env,
            "IDirect3DBaseTexture9::SetAutoGenFilterType",
            "autogenerated mipmaps support POINT and LINEAR filtering",
        );
        return UNAVAILABLE;
    }
    let Some(Payload::Resource(r)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, this.into())
    else {
        return INVALID;
    };
    if r.auto_filter != filter {
        r.auto_filter = filter;
        let device = r.device;
        if r.desc.Usage & AUTOGEN != 0 && r.levels.len() > 1 {
            let id = com(env)
                .identity::<Payload>(&env.services.objects, this.into())
                .unwrap();
            mark_mips(env, device, id, true);
        }
    }
    0
}
#[win32(d3d9, name = "IDirect3DBaseTexture9::SetAutoGenFilterType", level = implement)]
pub(super) fn set_auto_filter(env: &mut Env<'_>, this: GuestPtr<()>, filter: i32) -> u32 {
    env.with_service_env(|env| set_auto_filter_op(env, this.addr(), filter))
}
pub(super) fn get_auto_filter_op(env: &ServiceEnv<'_>, this: u32) -> i32 {
    resource(env, this)
        .filter(|r| r.kind == Kind::Texture)
        .map_or(0, |r| r.auto_filter)
}
#[win32(d3d9, name = "IDirect3DBaseTexture9::GetAutoGenFilterType", level = implement)]
pub(super) fn get_auto_filter(env: &mut Env<'_>, this: GuestPtr<()>) -> i32 {
    env.with_service_env(|env| get_auto_filter_op(env, this.addr()))
}
pub(super) fn generate_mips_op(env: &mut ServiceEnv<'_>, this: u32) -> ServiceOutcome {
    let Some(r) = resource(env, this).filter(|r| r.kind == Kind::Texture) else {
        return ServiceOutcome::Return(INVALID);
    };
    if r.desc.Usage & AUTOGEN == 0 || r.levels.len() <= 1 {
        return ServiceOutcome::Return(0);
    }
    let Some(id) = com(env).identity::<Payload>(&env.services.objects, this.into()) else {
        return ServiceOutcome::Return(INVALID);
    };
    // Uploading level zero generates its sublevels.
    if !locked(env, r) && dirty::needs_flush(env, id, r) {
        return dirty::flush(env, this);
    }
    level_zero_written(env, id)
}
#[win32(d3d9, name = "IDirect3DBaseTexture9::GenerateMipSubLevels", level = implement)]
pub(super) fn generate_mips(env: &mut Env<'_>, this: GuestPtr<()>) -> Outcome {
    crate::run_service_with(env, |env| generate_mips_op(env, this.addr()))
}
/// Derive the sublevels of an AUTOGENMIPMAP texture after its level zero
/// received new contents. Other resources have nothing to derive.
pub(super) fn level_zero_written(env: &mut ServiceEnv<'_>, id: Id) -> ServiceOutcome {
    match com(env).get_identity(&env.services.objects, id) {
        Some(Payload::Resource(r)) if r.desc.Usage & AUTOGEN != 0 && r.levels.len() > 1 => {
            mark_mips(env, r.device, id, false);
            let outcome = generate_next(env, id, 1);
            derived(env, id, outcome)
        }
        _ => ServiceOutcome::Return(0),
    }
}
fn mark_mips(env: &mut ServiceEnv<'_>, device: Id, id: Id, stale: bool) {
    if let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, device)
        && let Some(flag) = d.stale_mips.get_mut(&id.key())
    {
        *flag = stale;
    }
}
/// After a failure the sublevels are stale, so level zero uploads again.
fn derived(env: &mut ServiceEnv<'_>, id: Id, outcome: ServiceOutcome) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Return(error) if error != 0 => {
            if let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) {
                mark_mips(env, r.device, id, true);
            }
            dirty::retry_level_zero(env, id);
            ServiceOutcome::Return(error)
        }
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => ServiceOutcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                derived(env, id, outcome)
            }),
        },
        other => other,
    }
}
fn generate_next(env: &mut ServiceEnv<'_>, id: Id, index: usize) -> ServiceOutcome {
    let Some(Payload::Resource(r)) = com(env).get_identity(&env.services.objects, id) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(level) = r.levels.get(index) else {
        return ServiceOutcome::Return(0);
    };
    let provider = env.ext.get::<State>().provider;
    let Some(source) = r.levels[index - 1]
        .surface
        .and_then(|s| (provider.target)(env.ext, s))
    else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(destination) = level.surface.and_then(|s| (provider.target)(env.ext, s)) else {
        return ServiceOutcome::Return(INVALID);
    };
    let owner = r.device;
    // Level zero normally exposes the whole chain to samplers. Narrow it
    // before drawing into another mip of the same allocation.
    let source = match source.image.mip_level(0) {
        Ok(image) => image,
        Err(error) => return gpu_error(error),
    };
    let whole = Rect {
        x: 0,
        y: 0,
        w: source.width(),
        h: source.height(),
    };
    let operation = Operation::Copy {
        source,
        mapping: adv_device::gpu::BlitMapping::between(whole, level.whole()),
        region: level.whole(),
        destination,
        filter: if r.auto_filter == 2 {
            adv_device::gpu::Filter::Linear
        } else {
            adv_device::gpu::Filter::Nearest
        },
        resources: [id, id],
        levels: [index as u32 - 1, index as u32],
    };
    let outcome = dispatch(env, owner, operation);
    generated(env, id, index, outcome)
}
fn generated(
    env: &mut ServiceEnv<'_>,
    id: Id,
    index: usize,
    outcome: ServiceOutcome,
) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Return(0) => generate_next(env, id, index + 1),
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => ServiceOutcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                generated(env, id, index, outcome)
            }),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mip_layout_bounds_the_complete_chain_and_halves_rectangular_npot_dimensions() {
        let desc = D3DSURFACE_DESC {
            Format: 21,
            Width: 3,
            Height: 5,
            ..D3DSURFACE_DESC::default()
        };
        let (levels, length) = level_layout(desc, 0).unwrap();
        assert_eq!(length, 72);
        assert_eq!(
            levels
                .iter()
                .map(|l| (l.desc.Width, l.desc.Height, l.offset))
                .collect::<Vec<_>>(),
            [(3, 5, 0), (1, 2, 60), (1, 1, 68)]
        );
        assert!(level_layout(desc, 4).is_none());
        assert_eq!(level_layout(desc, 2).unwrap().1, 68);
        assert!(level_layout(D3DSURFACE_DESC { Width: 0, ..desc }, 0).is_none());
        let limit = D3DSURFACE_DESC {
            Width: 4096,
            Height: 4096,
            ..desc
        };
        assert_eq!(level_layout(limit, 1).unwrap().1, 64 * 1024 * 1024);
        assert_eq!(level_layout(limit, 0).unwrap().1, CHAIN_BYTES);
        assert!(
            level_layout(
                D3DSURFACE_DESC {
                    Width: 8192,
                    ..limit
                },
                1
            )
            .is_none(),
            "one level stays within the 64 MiB level budget"
        );
        assert!(
            level_layout(
                D3DSURFACE_DESC {
                    Width: u32::MAX,
                    Height: u32::MAX,
                    ..desc
                },
                0
            )
            .is_none()
        );
    }

    #[test]
    fn level_reference_limit_and_invalid_output_preserve_parent_and_single_backing() {
        let mut m = super::super::tests::machine();
        m.ext
            .get_mut::<State>()
            .tables
            .insert("IDirect3DTexture9", 0);
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (_, device, _, original) = super::super::tests::setup(&mut env);
        let c = env.ext.get::<State>().com;
        if let Some(Some(dead)) = c.release_internal(&mut env.sys.objects, original) {
            env.with_service_env(|e| super::super::destroy(e, dead));
        }
        let (texture, identity) = env
            .with_service_env(|e| {
                make(
                    e,
                    Resource {
                        pointer: 0,
                        device,
                        kind: Kind::Texture,
                        desc: D3DSURFACE_DESC {
                            Width: 2,
                            Height: 2,
                            Pool: 1,
                            Type: 1,
                            Format: 21,
                            ..D3DSURFACE_DESC::default()
                        },
                        depth: None,
                        surface: None,
                        storage: 0,
                        owns_surface: false,
                        back_buffer: None,
                        lockable: false,
                        lock: None,
                        offscreen_shadow: None,
                        container: None,
                        levels: level_layout(
                            D3DSURFACE_DESC {
                                Width: 2,
                                Height: 2,
                                Pool: 1,
                                Type: 1,
                                Format: 21,
                                ..D3DSURFACE_DESC::default()
                            },
                            1,
                        )
                        .unwrap()
                        .0,
                        level: 0,
                        lod: 0,
                        common: resources::Common::default(),
                        auto_filter: 2,
                    },
                )
            })
            .unwrap();
        let output = GuestPtr::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
        let count = env.sys.objects.object_count();
        assert_eq!(
            texture_surface(&mut env, GuestPtr::new(texture), 0, GuestPtr::new(0)),
            INVALID
        );
        assert_eq!(env.sys.objects.object_count(), count);
        assert_eq!(env.with_service_env(|e| add_ref(e, texture)), Some(2));
        assert_eq!(
            texture_surface(&mut env, GuestPtr::new(texture), 0, output),
            OUT_OF_MEMORY
        );
        assert_eq!(output.read(env.cpu).unwrap(), 0);
        assert_eq!(c.references(&env.sys.objects, identity), Some(2));
        assert_eq!(env.with_service_env(|e| release(e, texture)), 1);
        assert_eq!(
            texture_surface(&mut env, GuestPtr::new(texture), 0, output),
            0
        );
        let surface = output.read(env.cpu).unwrap();
        let level = c
            .identity::<Payload>(&env.sys.objects, surface.into())
            .unwrap();
        assert_eq!(env.with_service_env(|e| binding_owner(e, level)), identity);
        assert_eq!(c.references(&env.sys.objects, level), Some(0));
        assert_eq!(env.with_service_env(|e| add_ref(e, surface)), None);
        assert_eq!(env.with_service_env(|e| release(e, surface)), 1);
        assert_eq!(env.with_service_env(|e| release(e, texture)), 0);
        assert!(c.get_identity(&env.sys.objects, level).is_none());
        assert!(c.get_identity(&env.sys.objects, identity).is_none());
        assert_eq!(env.sys.objects.object_count(), count - 1);
    }

    #[test]
    fn system_memory_levels_share_offset_storage_and_pending_readback_retains_the_actual_parent() {
        struct TestTarget(Target);
        let mut m = super::super::tests::machine();
        m.sys.objects = Objects::default();
        m.ext.get_mut::<State>().com = Com::new(&mut m.sys.objects).unwrap();
        m.ext
            .get_mut::<State>()
            .tables
            .insert("IDirect3DTexture9", 0);
        let gpu = Gpu::request(!cfg!(any(target_os = "macos", target_os = "android"))).unwrap();
        m.ext.insert(TestTarget(gpu.target(4, 2, false).unwrap()));
        m.ext.get_mut::<State>().gpu = Some(gpu);
        m.ext.get_mut::<State>().provider.target =
            |ext, id| (id == 7).then(|| ext.get::<TestTarget>().0.clone());
        let wake = adv_sync::WakeEvent::new().unwrap();
        let mut builder = adv_sync::background::Builder::new(wake.clone()).unwrap();
        let sender = builder.sender(1, 1).unwrap().into_local();
        let _service = builder.start().unwrap();
        m.ext.get_mut::<State>().sender = Some(sender);
        m.ext.get_mut::<State>().wake = Some(std::sync::Arc::new(wake));
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (device_pointer, device, _, original) = super::super::tests::setup(&mut env);
        let c = env.ext.get::<State>().com;
        if let Some(Some(dead)) = c.release_internal(&mut env.sys.objects, original) {
            env.with_service_env(|e| super::super::destroy(e, dead));
        }
        let (source, _) = env
            .with_service_env(|e| {
                make(
                    e,
                    Resource {
                        pointer: 0,
                        device,
                        kind: Kind::Surface,
                        desc: D3DSURFACE_DESC {
                            Width: 4,
                            Height: 2,
                            Format: 21,
                            Type: 1,
                            Usage: 1,
                            ..D3DSURFACE_DESC::default()
                        },
                        depth: None,
                        surface: Some(7),
                        storage: 0,
                        owns_surface: false,
                        back_buffer: None,
                        lockable: false,
                        lock: None,
                        offscreen_shadow: None,
                        container: None,
                        levels: Vec::new(),
                        level: 0,
                        lod: 0,
                        common: resources::Common::default(),
                        auto_filter: 2,
                    },
                )
            })
            .unwrap();
        let output = GuestPtr::new(env.with_service_env(|e| alloc(e, 4)).unwrap());
        assert!(matches!(
            create_texture(
                &mut env,
                GuestPtr::new(device_pointer),
                8,
                4,
                0,
                0,
                21,
                2,
                output,
                GuestPtr::new(0)
            ),
            Outcome::Return(0)
        ));
        let texture = output.read(env.cpu).unwrap();
        let texture_id = c
            .identity::<Payload>(&env.sys.objects, texture.into())
            .unwrap();
        let base = env.with_service_env(|e| {
            let parent = resource(e, texture).unwrap();
            assert!(
                parent.surface.is_none() && parent.levels.iter().all(|l| l.surface.is_none()),
                "system memory never calls the GPU surface provider"
            );
            parent.storage as u32
        });
        assert_eq!(texture_set_lod(&mut env, GuestPtr::new(texture), 3), 0);
        assert_eq!(texture_get_lod(&mut env, GuestPtr::new(texture)), 0);
        assert_eq!(
            texture_surface(&mut env, GuestPtr::new(texture), 1, output),
            0
        );
        let surface = output.read(env.cpu).unwrap();
        let surface_id = c
            .identity::<Payload>(&env.sys.objects, surface.into())
            .unwrap();
        assert_eq!(
            env.with_service_env(|e| storage(e, resource(e, surface).unwrap())),
            Some(u64::from(base) + 128)
        );
        let locked_rect = GuestPtr::new(env.with_service_env(|e| alloc(e, 8)).unwrap());
        assert!(matches!(
            texture_lock(
                &mut env,
                GuestPtr::new(texture),
                1,
                locked_rect,
                GuestPtr::new(0),
                0x800
            ),
            Outcome::Return(0)
        ));
        let lock = locked_rect.read(env.cpu).unwrap();
        assert_eq!((lock.Pitch, lock.pBits), (16, base + 128));
        assert!(
            matches!(
                super::super::readback::transfer_detached(
                    &mut env,
                    GuestPtr::new(device_pointer),
                    GuestPtr::new(source),
                    GuestPtr::new(surface)
                ),
                Outcome::Return(INVALID)
            ),
            "the borrowed destination sees its parent's level lock"
        );
        env.cpu.write_u32(lock.pBits, 0xff00ffff).unwrap();
        assert!(
            matches!(
                texture_unlock(&mut env, GuestPtr::new(texture), 1),
                Outcome::Return(0)
            ),
            "system-memory write unlock needs no GPU upload"
        );
        assert_eq!(env.cpu.read_u32(base + 128).unwrap(), 0xff00ffff);
        assert!(matches!(
            super::super::readback::transfer_detached(
                &mut env,
                GuestPtr::new(device_pointer),
                GuestPtr::new(source),
                GuestPtr::new(surface)
            ),
            Outcome::Block { .. }
        ));
        assert_eq!(env.ext.get::<State>().transfers.len(), 1);
        assert_eq!(env.with_service_env(|e| release(e, surface)), 1);
        assert_eq!(env.with_service_env(|e| release(e, texture)), 0);
        assert_eq!(c.references(&env.sys.objects, texture_id), Some(0));
        assert!(c.get_identity(&env.sys.objects, surface_id).is_some());
        assert!(env.ext.get::<Heaps>().owner(env.cpu, base).is_some());
        env.with_service_env(super::super::readback::cancel_pending);
        assert!(c.get_identity(&env.sys.objects, texture_id).is_none());
        assert!(c.get_identity(&env.sys.objects, surface_id).is_none());
        assert!(env.ext.get::<Heaps>().owner(env.cpu, base).is_none());
        env.with_service_env(|e| release(e, source));
    }
    // spec: GFX-RES-1
    #[test]
    fn package_a_texture_lod_filter_and_priority_roundtrip() {
        let mut f = super::super::stretch::tests::Fixture::new();
        f.m.ext
            .get_mut::<State>()
            .tables
            .insert("IDirect3DTexture9", 0);
        let output = f.packet(0u32);
        f.okay(
            "IDirect3DDevice9::CreateTexture",
            &[f.device, 8, 4, 0, 0, 21, 1, output, 0],
        );
        let texture = f.m.cpu.read_u32(output).unwrap();
        for (method, args, expected) in [
            ("GetType", vec![texture], 3),
            ("GetLevelCount", vec![texture], 4),
            ("GetLOD", vec![texture], 0),
            ("SetLOD", vec![texture, u32::MAX], 0),
            ("GetLOD", vec![texture], 3),
            ("SetLOD", vec![texture, 1], 3),
            ("GetLOD", vec![texture], 1),
            ("GetAutoGenFilterType", vec![texture], 2),
            ("SetAutoGenFilterType", vec![texture, 1], 0),
            ("GetAutoGenFilterType", vec![texture], 1),
            ("SetAutoGenFilterType", vec![texture, 2], 0),
            ("SetAutoGenFilterType", vec![texture, 3], UNAVAILABLE),
            ("GetAutoGenFilterType", vec![texture], 2),
            ("SetPriority", vec![texture, 17], 0),
            ("SetPriority", vec![texture, 29], 17),
            ("GetPriority", vec![texture], 29),
            ("PreLoad", vec![texture], 0),
        ] {
            let outcome = f.call(&format!("IDirect3DBaseTexture9::{method}"), &args);
            assert_eq!(f.finish(outcome), expected, "{method}");
        }
        let mut e = Env {
            context: f.m.sys.current,
            cpu: &mut f.m.cpu,
            sys: &mut f.m.sys,
            ext: &mut f.m.ext,
            thunk: 0,
        };
        let before = recording::command_keys(&mut e, f.device);
        assert!(matches!(
            generate_mips(&mut e, GuestPtr::new(texture)),
            Outcome::Return(0)
        ));
        assert_eq!(recording::command_keys(&mut e, f.device), before);
        f.okay(
            "IDirect3DDevice9::CreateTexture",
            &[f.device, 8, 4, 0, 0, 21, 0, output, 0],
        );
        let default_texture = f.m.cpu.read_u32(output).unwrap();
        let outcome = f.call("IDirect3DTexture9::SetLOD", &[default_texture, 3]);
        assert_eq!(f.finish(outcome), 0);
        let outcome = f.call("IDirect3DTexture9::GetLOD", &[default_texture]);
        assert_eq!(f.finish(outcome), 0);
    }

    // spec: GFX-RES-1
    #[test]
    fn package_a_autogen_single_level_is_noop() {
        let mut m = super::super::tests::machine();
        let mut e = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        let (device, _, _, _) = super::super::tests::setup(&mut e);
        e.ext
            .get_mut::<State>()
            .tables
            .insert("IDirect3DTexture9", 0);
        let output = GuestPtr::new(e.with_service_env(|e| alloc(e, 4)).unwrap());
        assert!(matches!(
            create_texture(
                &mut e,
                GuestPtr::new(device),
                1,
                1,
                1,
                0,
                21,
                2,
                output,
                GuestPtr::new(0)
            ),
            Outcome::Return(0)
        ));
        let texture = output.read(e.cpu).unwrap();
        let c = e.ext.get::<State>().com;
        let Some(Payload::Resource(r)) = c.get_mut::<Payload>(&mut e.sys.objects, texture.into())
        else {
            panic!()
        };
        r.desc.Usage |= 0x400;
        assert!(matches!(
            generate_mips(&mut e, GuestPtr::new(texture)),
            Outcome::Return(0)
        ));
    }

    // spec: GFX-RES-1
    #[test]
    fn package_a_autogen_regenerates_gpu_mips_from_level_zero() {
        let mut f = super::super::stretch::tests::Fixture::new();
        f.m.ext
            .get_mut::<State>()
            .tables
            .insert("IDirect3DTexture9", 0);
        let output = f.packet(0u32);
        f.okay(
            "IDirect3DDevice9::CreateTexture",
            &[f.device, 4, 4, 0, AUTOGEN, 21, 1, output, 0],
        );
        let texture = f.m.cpu.read_u32(output).unwrap();
        let locked = f.packet(adv_abi::types::D3DLOCKED_RECT::default());
        f.okay("IDirect3DTexture9::LockRect", &[texture, 0, locked, 0, 0]);
        let lock: adv_abi::types::D3DLOCKED_RECT = GuestPtr::new(locked).read(&f.m.cpu).unwrap();
        for y in 0..4 {
            for x in 0..4 {
                let value = if (x + y) % 2 == 0 {
                    0xff000000
                } else {
                    0xffffffff
                };
                f.m.cpu
                    .write_u32(lock.pBits + y * lock.Pitch as u32 + x * 4, value)
                    .unwrap();
            }
        }
        f.okay("IDirect3DTexture9::UnlockRect", &[texture, 0]);
        let outcome = f.call("IDirect3DBaseTexture9::GetLevelCount", &[texture]);
        assert_eq!(f.finish(outcome), 1);
        let outcome = f.call("IDirect3DTexture9::SetLOD", &[texture, 2]);
        assert_eq!(f.finish(outcome), 0);
        let outcome = f.call("IDirect3DTexture9::GetLOD", &[texture]);
        assert_eq!(f.finish(outcome), 0);
        for filter in [2, 1] {
            f.okay(
                "IDirect3DTexture9::SetAutoGenFilterType",
                &[texture, filter],
            );
            f.okay("IDirect3DTexture9::GenerateMipSubLevels", &[texture]);
            let images: Vec<_> = f.m.with_service_env(|e| {
                let r = resource(e, texture).unwrap();
                let provider = e.ext.get::<State>().provider;
                r.levels
                    .iter()
                    .skip(1)
                    .map(|l| (provider.target)(e.ext, l.surface.unwrap()).unwrap().image)
                    .collect()
            });
            for image in images {
                let bytes = f.pixels(&image);
                for pixel in bytes.as_chunks::<4>().0 {
                    assert_eq!(
                        pixel,
                        if filter == 2 {
                            &[128, 128, 128, 255]
                        } else {
                            &[0, 0, 0, 255]
                        }
                    );
                }
            }
        }
    }
}
