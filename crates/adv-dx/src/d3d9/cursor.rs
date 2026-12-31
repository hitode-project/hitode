//! Custom cursor images fail explicitly until the presenter can carry them.
use super::*;

pub(super) fn register(registry: &mut Registry) {
    registry.register(properties_ABI);
    registry.register(show_ABI);
    registry.register(position_ABI);
}

#[win32(d3d9,name="IDirect3DDevice9::SetCursorProperties",level=safe_fail)]
pub(super) fn properties(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    hotspot_x: u32,
    hotspot_y: u32,
    bitmap: GuestPtr<()>,
) -> u32 {
    env.with_service_env(|env| properties_op(env, this.addr(), hotspot_x, hotspot_y, bitmap.addr()))
}

pub(super) fn properties_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    hotspot_x: u32,
    hotspot_y: u32,
    bitmap: u32,
) -> u32 {
    if env.ext.try_get::<State>().is_none() || device(env, this).is_none() {
        return INVALID;
    }
    let owner = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let Some(resource) = resources::resource(env, bitmap) else {
        return INVALID;
    };
    let (width, height) = (resource.desc.Width, resource.desc.Height);
    let (display_width, display_height, _) = (env.ext.get::<State>().provider.display)(env.ext);
    if resource.kind != resources::Kind::Surface
        || resource.device != owner
        || resource.desc.Format != 21 // D3DFMT_A8R8G8B8
        || resource.depth.is_some()
        || !width.is_power_of_two()
        || !height.is_power_of_two()
        || width >= display_width
        || height >= display_height
        || hotspot_x >= width
        || hotspot_y >= height
        || resources::locked(env, resource)
    {
        return INVALID;
    }
    // SetCursorProperties must copy the surface into a displayed cursor. The
    // current provider has neither a host cursor channel nor software cursor
    // composition. Keeping bytes privately would not fulfill that contract.
    // Refuse without retaining the surface or changing USER32 cursor state.
    adv_abi::warn_unavailable_service(
        env,
        "d3d9.dll!IDirect3DDevice9::SetCursorProperties",
        "custom cursor presentation is unavailable",
    );
    UNAVAILABLE
}

#[cfg(test)]
mod tests;

pub(super) fn show_op(env: &mut ServiceEnv<'_>, this: u32, visible: i32) -> i32 {
    let Some(d) = device_mut(env, this) else {
        return 0;
    };
    i32::from(std::mem::replace(&mut d.misc.cursor_visible, visible != 0))
}

#[win32(d3d9, name = "IDirect3DDevice9::ShowCursor", level = implement)]
pub(super) fn show(env: &mut Env<'_>, this: GuestPtr<()>, visible: i32) -> i32 {
    env.with_service_env(|env| show_op(env, this.addr(), visible))
}

pub(super) fn position_op(env: &mut ServiceEnv<'_>, this: u32, x: i32, y: i32, flags: u32) {
    if flags & !1 != 0 {
        adv_abi::warn_unavailable_service(
            env,
            "IDirect3DDevice9::SetCursorPosition",
            "cursor flags other than D3DCURSOR_IMMEDIATE_UPDATE are unsupported",
        );
        return;
    }
    if let Some(d) = device_mut(env, this) {
        d.misc.cursor_position = (x, y);
    }
}

#[win32(d3d9, name = "IDirect3DDevice9::SetCursorPosition", level = implement)]
pub(super) fn position(env: &mut Env<'_>, this: GuestPtr<()>, x: i32, y: i32, flags: u32) {
    env.with_service_env(|env| position_op(env, this.addr(), x, y, flags));
}
