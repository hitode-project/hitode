//! Texture-memory estimates, without presenting CPU arena space as host VRAM.
use super::*;

pub(super) fn register(registry: &mut Registry) {
    registry.register(available_ABI);
}

pub(super) fn available_op(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    let valid = env.ext.try_get::<State>().is_some() && device(env, this).is_some();
    adv_abi::warn_unavailable_service(
        env,
        "d3d9.dll!IDirect3DDevice9::GetAvailableTextureMem",
        if valid {
            // The GPU has transfer/command limits but no texture-memory budget.
            // SurfaceStore's growable guest CPU arena is a separate allocator.
            // This UINT API returns an approximate, whole-MB estimate, not an
            // allocation guarantee. Until a virtual texture budget is enforced,
            // zero is the conservative estimate; no host VRAM value is invented.
            "texture-memory budget is unavailable; conservative estimate is 0 bytes"
        } else {
            "invalid device interface; texture-memory estimate is 0 bytes"
        },
    );
    0
}

#[win32(d3d9,name="IDirect3DDevice9::GetAvailableTextureMem",level=safe_fail)]
pub(super) fn available(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| available_op(env, this.addr()))
}

#[cfg(test)]
mod tests;
