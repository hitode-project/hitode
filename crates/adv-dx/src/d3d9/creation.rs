//! Guest creation policy over the existing fixed-function device. The requested
//! VP mode is independent of the host adapter and never selects another renderer.
use super::*;
use adv_abi::types::D3DDEVICE_CREATION_PARAMETERS;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Software,
    Hardware,
    Mixed,
}
pub(super) struct State {
    parameters: D3DDEVICE_CREATION_PARAMETERS,
    mode: Mode,
    software: bool,
}
impl State {
    pub(super) fn new(adapter: u32, kind: i32, focus: u32, flags: u32) -> Result<Self, u32> {
        let mode = match flags & 0xe0 {
            0x20 => Mode::Software,
            0x40 => Mode::Hardware,
            0x80 => Mode::Mixed,
            _ => return Err(INVALID),
        };
        if flags & 0x10 != 0 && mode != Mode::Hardware {
            return Err(INVALID);
        }
        // Windows answers every call on a PURE device as on any other hardware
        // device. MULTITHREADED uses the existing M:1 owner. Unimplemented
        // creation policies must not silently become an ordinary device.
        if flags & !(2 | 4 | 0x10 | 0xe0) != 0 {
            return Err(UNAVAILABLE);
        }
        Ok(Self {
            parameters: D3DDEVICE_CREATION_PARAMETERS {
                AdapterOrdinal: adapter,
                DeviceType: kind,
                hFocusWindow: focus,
                BehaviorFlags: flags,
            },
            mode,
            software: mode == Mode::Software,
        })
    }
    fn set_software(&mut self, software: bool) -> Result<(), u32> {
        if self.mode != Mode::Mixed && software != (self.mode == Mode::Software) {
            return Err(INVALID);
        }
        self.software = software;
        Ok(())
    }
    pub(super) fn reset(&mut self) {
        self.software = self.mode == Mode::Software;
    }
    pub(super) fn allows_buffer_usage(&self, usage: u32) -> bool {
        self.mode != Mode::Hardware || usage & 0x10 == 0
    }
    pub(super) fn focus(&self) -> u32 {
        self.parameters.hFocusWindow
    }
    pub(super) fn software(&self) -> bool {
        self.software
    }
    pub(super) fn parameters(&self) -> D3DDEVICE_CREATION_PARAMETERS {
        self.parameters
    }
}

pub(super) fn register(registry: &mut Registry) {
    for api in [
        parameters_ABI,
        set_software_ABI,
        get_software_ABI,
        set_dialogs_ABI,
        set_npatch_ABI,
        get_npatch_ABI,
        create_volume_texture_ABI,
        create_cube_texture_ABI,
        process_vertices_ABI,
        draw_rect_patch_ABI,
        draw_tri_patch_ABI,
        delete_patch_ABI,
    ] {
        registry.register(api);
    }
}
pub(super) fn set_dialogs_op(env: &ServiceEnv<'_>, this: u32, enable_dialogs: i32) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    if d.hot.borrow().scene {
        return INVALID;
    }
    // Windowed devices ignore the mode. Fullscreen dialogs need a lockable,
    // single-sampled DISCARD back buffer in a GDI format (X8R8G8B8, X1R5G5B5
    // or R5G6B5). Dialogs are ordinary USER windows here, so nothing else changes.
    let p = &d.chain.parameters;
    if p.Windowed == 0
        && enable_dialogs != 0
        && (p.Flags & 1 == 0
            || p.MultiSampleType != 0
            || p.SwapEffect != 1
            || !matches!(p.BackBufferFormat, 22..=24))
    {
        return INVALID;
    }
    0
}
#[win32(d3d9, name = "IDirect3DDevice9::SetDialogBoxMode", level = implement)]
pub(super) fn set_dialogs(env: &mut Env<'_>, this: GuestPtr<()>, enable_dialogs: i32) -> u32 {
    env.with_service_env(|env| set_dialogs_op(env, this.addr(), enable_dialogs))
}
#[win32(d3d9, name = "IDirect3DDevice9::GetCreationParameters", level = implement)]
fn parameters(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<D3DDEVICE_CREATION_PARAMETERS>,
) -> u32 {
    let Some(value) =
        env.with_service_env(|env| device(env, this.addr()).map(|d| d.creation.parameters))
    else {
        return INVALID;
    };
    if output.write(env.cpu, value).is_ok() {
        0
    } else {
        INVALID
    }
}
pub(super) fn set_software_op(env: &mut ServiceEnv<'_>, this: u32, software: i32) -> u32 {
    let Some(id) = com(env).identity::<Payload>(&env.services.objects, this.into()) else {
        return INVALID;
    };
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, id) else {
        return INVALID;
    };
    d.creation
        .set_software(software != 0)
        .map_or_else(|error| error, |()| 0)
}
#[win32(d3d9, name = "IDirect3DDevice9::SetSoftwareVertexProcessing", level = implement)]
pub(super) fn set_software(env: &mut Env<'_>, this: GuestPtr<()>, software: i32) -> u32 {
    env.with_service_env(|env| set_software_op(env, this.addr(), software))
}
pub(super) fn get_software_op(env: &ServiceEnv<'_>, this: u32) -> i32 {
    i32::from(device(env, this).is_some_and(|d| d.creation.software))
}
#[win32(d3d9, name = "IDirect3DDevice9::GetSoftwareVertexProcessing", level = implement)]
pub(super) fn get_software(env: &mut Env<'_>, this: GuestPtr<()>) -> i32 {
    env.with_service_env(|env| get_software_op(env, this.addr()))
}

pub(super) fn set_npatch_op(env: &ServiceEnv<'_>, this: u32, segments: f32) -> u32 {
    if device(env, this).is_none() {
        return INVALID;
    }
    // Wine's wined3d_device_set_npatch_mode needs no work to disable N-patches.
    // Enabling them remains outside the device's capabilities.
    if segments != 0.0 {
        return UNAVAILABLE;
    }
    0
}
#[win32(d3d9, name = "IDirect3DDevice9::SetNPatchMode", level = implement)]
pub(super) fn set_npatch(env: &mut Env<'_>, this: GuestPtr<()>, segments: f32) -> u32 {
    env.with_service_env(|env| set_npatch_op(env, this.addr(), segments))
}

#[win32(d3d9, name = "IDirect3DDevice9::GetNPatchMode", level = implement)]
fn get_npatch(_env: &mut Env<'_>, _this: GuestPtr<()>) -> f32 {
    0.0
}

fn unavailable_resource(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<u32>,
    name: &'static str,
    reason: &'static str,
) -> u32 {
    if output.is_null()
        || output.write(env.cpu, 0).is_err()
        || env.with_service_env(|env| device(env, this.addr()).is_none())
    {
        return INVALID;
    }
    adv_abi::warn_unavailable(env, name, reason);
    UNAVAILABLE
}

#[win32(d3d9, name = "IDirect3DDevice9::CreateVolumeTexture", level = implement)]
fn create_volume_texture(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _width: u32,
    _height: u32,
    _depth: u32,
    _levels: u32,
    _usage: u32,
    _format: u32,
    _pool: i32,
    output: GuestPtr<u32>,
    _shared: GuestPtr<()>,
) -> u32 {
    unavailable_resource(
        env,
        this,
        output,
        "IDirect3DDevice9::CreateVolumeTexture",
        "volume textures are unsupported",
    )
}

#[win32(d3d9, name = "IDirect3DDevice9::CreateCubeTexture", level = implement)]
fn create_cube_texture(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _edge: u32,
    _levels: u32,
    _usage: u32,
    _format: u32,
    _pool: i32,
    output: GuestPtr<u32>,
    _shared: GuestPtr<()>,
) -> u32 {
    unavailable_resource(
        env,
        this,
        output,
        "IDirect3DDevice9::CreateCubeTexture",
        "cube textures are unsupported",
    )
}

pub(super) fn process_vertices_op(env: &mut ServiceEnv<'_>, this: u32, dest_buffer: u64) -> u32 {
    if device(env, this).is_none() || dest_buffer == 0 {
        return INVALID;
    }
    adv_abi::warn_unavailable_service(
        env,
        "IDirect3DDevice9::ProcessVertices",
        "fixed-function software vertex processing is unsupported",
    );
    UNAVAILABLE
}

#[win32(d3d9, name = "IDirect3DDevice9::ProcessVertices", level = implement)]
pub(super) fn process_vertices(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _src_start: u32,
    _dest_index: u32,
    _count: u32,
    dest_buffer: GuestPtr<()>,
    _decl: GuestPtr<()>,
    _flags: u32,
) -> u32 {
    env.with_service_env(|env| process_vertices_op(env, this.addr(), u64::from(dest_buffer.addr())))
}

pub(super) fn draw_rect_patch_op(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    if device(env, this).is_none() {
        return INVALID;
    }
    adv_abi::warn_unavailable_service(
        env,
        "IDirect3DDevice9::DrawRectPatch",
        "higher-order patch surfaces are unsupported",
    );
    UNAVAILABLE
}

#[win32(d3d9, name = "IDirect3DDevice9::DrawRectPatch", level = implement)]
pub(super) fn draw_rect_patch(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _handle: u32,
    _segments: GuestPtr<()>,
    _info: GuestPtr<()>,
) -> u32 {
    env.with_service_env(|env| draw_rect_patch_op(env, this.addr()))
}

pub(super) fn draw_tri_patch_op(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    if device(env, this).is_none() {
        return INVALID;
    }
    adv_abi::warn_unavailable_service(
        env,
        "IDirect3DDevice9::DrawTriPatch",
        "higher-order patch surfaces are unsupported",
    );
    UNAVAILABLE
}

#[win32(d3d9, name = "IDirect3DDevice9::DrawTriPatch", level = implement)]
pub(super) fn draw_tri_patch(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _handle: u32,
    _segments: GuestPtr<()>,
    _info: GuestPtr<()>,
) -> u32 {
    env.with_service_env(|env| draw_tri_patch_op(env, this.addr()))
}

pub(super) fn delete_patch_op(env: &ServiceEnv<'_>, this: u32) -> u32 {
    let _ = device(env, this);
    INVALID
}

#[win32(d3d9, name = "IDirect3DDevice9::DeletePatch", level = implement)]
pub(super) fn delete_patch(env: &mut Env<'_>, this: GuestPtr<()>, _handle: u32) -> u32 {
    env.with_service_env(|env| delete_patch_op(env, this.addr()))
}
#[cfg(test)]
mod tests;
