//! Setters and state block transfers that change nothing return before any
//! ABI work, exactly where their handlers would.
use super::*;

/// `api` behind a check that completes, with D3D_OK, a call `unchanged`
/// finds changes nothing; any other call runs `api` itself.
macro_rules! unless_unchanged {
    ($api:expr, $unchanged:path) => {{
        const API: adv_abi::Api = $api;
        fn handler(env: &mut Env<'_>) -> Outcome {
            if $unchanged(env, API.name) {
                return Outcome::Return(0);
            }
            (API.handler)(env)
        }
        adv_abi::Api { handler, ..API }
    }};
}
pub(crate) use unless_unchanged;

/// Whether the Capture or Apply `name` of the block transfers nothing.
pub(super) fn state_block(env: &mut Env<'_>, name: &str) -> bool {
    let Ok(this) = env.cpu.arg(0) else {
        return false;
    };
    env.with_service_env(|env| {
        shaders::stateblocks::unchanged(env, this, name.ends_with("Capture"))
    })
}

/// Whether the setter `name` rebinds what is already bound.
pub(super) fn binding(env: &mut Env<'_>, name: &str) -> bool {
    rebinds(env, name).unwrap_or(false)
}

fn rebinds(env: &mut Env<'_>, name: &str) -> Option<bool> {
    let this = env.cpu.arg(0).ok()?;
    let arg1 = env.cpu.arg(1).ok();
    let arg2 = env.cpu.arg(2).ok();
    let arg3 = env.cpu.arg(3).ok();
    let arg4 = env.cpu.arg(4).ok();
    env.with_service_env(|env| {
        let d = device(env, this)?;
        // Recording the current value must still capture membership.
        if d.recording.is_some() {
            return Some(false);
        }
        let hot = d.hot.borrow();
        let (old, pointer) = match name {
            "IDirect3DDevice9::SetFVF" => (hot.buffers.declaration, 0),
            "IDirect3DDevice9::SetVertexDeclaration" => (hot.buffers.declaration, arg1?),
            "IDirect3DDevice9::SetVertexShader" => (hot.shaders.vertex, arg1?),
            "IDirect3DDevice9::SetPixelShader" => (hot.shaders.pixel, arg1?),
            "IDirect3DDevice9::SetIndices" => (hot.buffers.indices, arg1?),
            "IDirect3DDevice9::SetStreamSource" => {
                (hot.buffers.streams.get(arg1? as usize)?.buffer, arg2?)
            }
            "IDirect3DDevice9::SetTexture" => {
                let slot = programmable::sampler_slot(arg1?)?;
                let pointer = arg2?;
                // Binding a managed or dynamic texture uploads its dirty or cold levels.
                if let Some(id) =
                    com(env).identity::<Payload>(&env.services.objects, pointer.into())
                    && resources::resource(env, pointer).is_some_and(|r| {
                        r.kind == resources::Kind::Texture
                            && ((r.desc.Pool == 1 && residency::cold(env, pointer))
                                || dirty::needs_flush(env, id, r))
                    })
                {
                    return Some(false);
                }
                let old = if slot == 0 {
                    hot.texture
                } else {
                    hot.shaders.textures[slot]
                };
                (old, pointer)
            }
            _ => unreachable!("registered binding check"),
        };
        let new = match pointer {
            0 => None,
            // Invalid incoming objects cannot replace any binding.
            pointer => Some(com(env).identity::<Payload>(&env.services.objects, pointer.into())?),
        };
        if old != new {
            return Some(false);
        }
        Some(match name {
            // FVF 0 is never accepted; any other bound FVF was validated.
            "IDirect3DDevice9::SetFVF" => hot.fixed.fvf != 0 && arg1 == Some(hot.fixed.fvf),
            "IDirect3DDevice9::SetVertexDeclaration" => hot.fixed.fvf == 0,
            "IDirect3DDevice9::SetStreamSource" => {
                let stream = &hot.buffers.streams[arg1? as usize];
                new.is_none() || (arg3 == Some(stream.offset) && arg4 == Some(stream.stride))
            }
            _ => true,
        })
    })
}

#[cfg(test)]
mod tests;
