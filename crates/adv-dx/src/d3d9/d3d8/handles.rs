//! Direct3D 8 shader and state block handles.
//!
//! A vertex shader handle names a Direct3D 9 declaration, an optional
//! Direct3D 9 vertex shader and the constants its declaration loads; it is the
//! declaration's pointer with the low bit set, which no FVF code has. A pixel
//! shader handle and a state block token are their Direct3D 9 object's
//! pointer. The device owns these objects through internal references: as on
//! Direct3D 8, a live handle does not keep the device alive.
use super::vsd;
use super::*;
use crate::shader::Stage;
use std::collections::BTreeSet;

#[derive(Default)]
pub(in crate::d3d9) struct Handles {
    vertex: BTreeMap<u32, VertexShader>,
    /// Pixel shader handles and the tokens the guest created them from.
    pixel: BTreeMap<u32, (Id, Vec<u32>)>,
    blocks: BTreeSet<u32>,
}
struct VertexShader {
    declaration: Id,
    shader: Option<(u32, Id)>,
    tokens: Vec<u32>,
    function: Option<Vec<u32>>,
    constants: Vec<(u32, [u32; 4])>,
}

pub(super) fn register(registry: &mut Registry) {
    for api in [
        create_vertex_ABI,
        with_private_releases!(set_vertex_ABI),
        get_vertex_ABI,
        with_private_releases!(delete_vertex_ABI),
        vertex_declaration_ABI,
        vertex_function_ABI,
        create_pixel_ABI,
        get_pixel_ABI,
        with_private_releases!(delete_pixel_ABI),
        pixel_function_ABI,
        create_block_ABI,
        end_block_ABI,
        apply_block_ABI,
        capture_block_ABI,
        with_private_releases!(delete_block_ABI),
    ] {
        registry.register(api);
    }
}

/// Release the handles a destroyed device still owned.
pub(in crate::d3d9) fn release(env: &mut ServiceEnv<'_>, handles: Handles) {
    let mut ids = Vec::new();
    for shader in handles.vertex.into_values() {
        ids.push(shader.declaration);
        ids.extend(shader.shader.map(|(_, id)| id));
    }
    ids.extend(handles.pixel.into_values().map(|(id, _)| id));
    for token in handles.blocks {
        ids.extend(com(env).identity::<Payload>(&env.services.objects, token.into()));
    }
    for id in ids {
        discard(env, id);
    }
}
pub(super) fn release_blocks(env: &mut ServiceEnv<'_>, this: u32) {
    let Some(blocks) = handles_service(env, this).map(|h| std::mem::take(&mut h.blocks)) else {
        return;
    };
    for token in blocks {
        if let Some(id) = com(env).identity::<Payload>(&env.services.objects, token.into()) {
            discard(env, id);
        }
    }
}
fn discard(env: &mut ServiceEnv<'_>, id: Id) {
    if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id) {
        destroy(env, dead);
    }
}
/// Trade the public reference a Direct3D 9 creation returned for an
/// internal one, which holds no reference on the device.
fn internalize(env: &mut ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    if !com(env).retain_internal(&mut env.services.objects, id) {
        super::super::release(env, pointer);
        return None;
    }
    super::super::release(env, pointer);
    Some(id)
}
fn handles_service<'a>(env: &'a mut ServiceEnv<'_>, this: u32) -> Option<&'a mut Handles> {
    device_mut(env, this).map(|d| &mut d.handles)
}
/// Run a Direct3D 9 method over `words` copied into guest memory.
fn with_words<R>(
    env: &mut Env<'_>,
    words: &[u32],
    call: impl FnOnce(&mut Env<'_>, u32) -> R,
) -> Option<R> {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let pointer = env.with_service_env(|env| alloc(env, bytes.len() as u32))?;
    if env.cpu.write(pointer, &bytes).is_err() {
        env.with_service_env(|env| free(env, pointer));
        return None;
    }
    let result = call(env, pointer);
    env.with_service_env(|env| free(env, pointer));
    Some(result)
}
/// Create a Direct3D 9 object through `create`, which writes its pointer.
fn create_object(
    env: &mut Env<'_>,
    words: &[u32],
    create: impl FnOnce(&mut Env<'_>, u32, GuestPtr<u32>) -> u32,
) -> Result<(u32, Id), u32> {
    let output = Scratch::<u32>::new(env).ok_or(OUT_OF_MEMORY)?;
    let pointer = output.pointer();
    let code = with_words(env, words, |env, input| create(env, input, pointer));
    let created = pointer.read(env.cpu).unwrap_or(0);
    output.release(env);
    match code {
        None => return Err(OUT_OF_MEMORY),
        Some(0) => {}
        Some(code) => return Err(code),
    }
    let id = env
        .with_service_env(|env| internalize(env, created))
        .ok_or(OUT_OF_MEMORY)?;
    Ok((created, id))
}

/// A declaration's tokens through D3DVSD_END, with CONSTMEM payloads.
fn declaration_tokens(env: &Env<'_>, address: u32) -> Result<Vec<u32>, u32> {
    let mut words = Vec::new();
    let read = |index: usize| {
        let offset = u32::try_from(index * 4).map_err(|_| INVALID)?;
        let at = address.checked_add(offset).ok_or(INVALID)?;
        env.cpu.read_u32(at).map_err(|_| INVALID)
    };
    while words.len() < crate::shader::MAX_SHADER_TOKENS {
        let token = read(words.len())?;
        words.push(token);
        if token == u32::MAX {
            return Ok(words);
        }
        if token >> 29 == 4 {
            for _ in 0..((token >> 25) & 15) * 4 {
                words.push(read(words.len())?);
            }
        }
    }
    Err(INVALID)
}
/// Direct3D 8 shader versions. Direct3D 9 shaders start at 1.1, so a 1.0
/// program is created as 1.1, whose instructions are a superset.
fn shader_version(stage: Stage, header: u32) -> Option<u32> {
    let (kind, versions): (u32, &[u32]) = match stage {
        Stage::Vertex => (0xfffe, &[0x0100, 0x0101]),
        Stage::Pixel => (0xffff, &[0x0100, 0x0101, 0x0102, 0x0103, 0x0104]),
    };
    let version = header & 0xffff;
    (header >> 16 == kind && versions.contains(&version)).then(|| version.max(0x0101))
}
/// The guest's shader tokens, and the same tokens with the version
/// Direct3D 9 accepts.
fn shader_tokens(env: &Env<'_>, address: u32, stage: Stage) -> Result<(Vec<u32>, Vec<u32>), u32> {
    let header = env.cpu.read_u32(address).map_err(|_| INVALID)?;
    let version = shader_version(stage, header).ok_or(INVALID)?;
    let original = crate::shader::read_bytecode(|index| {
        let at = address
            .checked_add(index as u32 * 4)
            .ok_or("address overflow")?;
        env.cpu.read_u32(at).map_err(|_| "unreadable shader token")
    })
    .map_err(|_| INVALID)?;
    let mut lowered = original.clone();
    lowered[0] = (header & 0xffff_0000) | version;
    Ok((original, lowered))
}
/// Direct3D 8 vertex inputs come from the declaration; Direct3D 9 names
/// them with DCL instructions after the version token.
fn inject_dcl(code: &[u32], declaration: &vsd::Declaration) -> Vec<u32> {
    let mut result = Vec::with_capacity(code.len() + declaration.inputs.len() * 3);
    result.push(code[0]);
    for &(register, usage, index) in &declaration.inputs {
        result.extend_from_slice(&[
            31,
            0x8000_0000 | u32::from(usage) | (u32::from(index) << 16),
            0x900f_0000 | (register & 0x7ff),
        ]);
    }
    result.extend_from_slice(&code[1..]);
    result
}

#[win32(d3d8, name = "IDirect3DDevice8::CreateVertexShader", level = implement)]
fn create_vertex(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    input: GuestPtr<u32>,
    function: GuestPtr<u32>,
    output: GuestPtr<u32>,
    _usage: u32,
) -> u32 {
    if output.write(env.cpu, 0).is_err()
        || !env.with_service_env(|env| device(env, this.addr()).is_some())
    {
        return INVALID;
    }
    let tokens = match declaration_tokens(env, input.addr()) {
        Ok(tokens) => tokens,
        Err(code) => return code,
    };
    let parsed = match vsd::parse(&tokens, !function.is_null()) {
        Ok(parsed) => parsed,
        Err(reason) => {
            adv_abi::warn_unavailable(env, "IDirect3DDevice8::CreateVertexShader", reason);
            return INVALID;
        }
    };
    let code = if function.is_null() {
        None
    } else {
        match shader_tokens(env, function.addr(), Stage::Vertex) {
            Ok((original, lowered)) => Some((original, inject_dcl(&lowered, &parsed))),
            Err(code) => return code,
        }
    };
    let elements: Vec<u32> = parsed
        .elements
        .iter()
        .flat_map(|e| {
            [
                u32::from_le_bytes(e[..4].try_into().unwrap()),
                u32::from_le_bytes(e[4..].try_into().unwrap()),
            ]
        })
        .collect();
    let (pointer, declaration) = match create_object(env, &elements, |env, input, out| {
        declaration::create(env, this, GuestPtr::new(input), out)
    }) {
        Ok(created) => created,
        Err(code) => return code,
    };
    let (function, shader) = match code {
        None => (None, None),
        Some((original, lowered)) => match create_object(env, &lowered, |env, input, out| {
            shaders::create_vertex(env, this, GuestPtr::new(input), out)
        }) {
            Ok(created) => (Some(original), Some(created)),
            Err(code) => {
                env.with_service_env(|env| discard(env, declaration));
                return code;
            }
        },
    };
    let handle = pointer | 1;
    let shader = VertexShader {
        declaration,
        shader,
        tokens,
        function,
        constants: parsed.constants,
    };
    env.with_service_env(|env| {
        handles_service(env, this.addr())
            .unwrap()
            .vertex
            .insert(handle, shader);
    });
    output.write(env.cpu, handle).map_or(INVALID, |()| 0)
}
/// An FVF code, or a handle that binds its declaration, shader and constants.
#[win32(d3d8, name = "IDirect3DDevice8::SetVertexShader", level = state)]
fn set_vertex(env: &mut Env<'_>, this: GuestPtr<()>, handle: u32) -> u32 {
    if handle & 1 == 0 {
        let code = shaders::set_vertex(env, this, GuestPtr::new(0));
        if code != 0 {
            return code;
        }
        return fixed::set_fvf(env, this, handle);
    }
    let Some((shader_pointer, constants)) = env.with_service_env(|env| {
        handles_service(env, this.addr())
            .and_then(|h| h.vertex.get(&handle))
            .map(|shader| {
                (
                    shader.shader.map_or(0, |(pointer, _)| pointer),
                    shader.constants.clone(),
                )
            })
    }) else {
        return INVALID;
    };
    let code = declaration::set(env, this, GuestPtr::new(handle & !1));
    if code != 0 {
        return code;
    }
    let code = shaders::set_vertex(env, this, GuestPtr::new(shader_pointer));
    if code != 0 {
        return code;
    }
    for (start, first, count) in vsd::constant_runs(&constants) {
        let words: Vec<u32> = constants[first..first + count]
            .iter()
            .flat_map(|(_, row)| *row)
            .collect();
        let code = with_words(env, &words, |env, input| {
            shaders::set_vertex_f(env, this, start, GuestPtr::new(input), count as u32)
        });
        match code {
            Some(0) => {}
            Some(code) => return code,
            None => return OUT_OF_MEMORY,
        }
    }
    0
}
/// The handle whose declaration is bound, or else the FVF.
#[win32(d3d8, name = "IDirect3DDevice8::GetVertexShader", level = implement)]
fn get_vertex(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let Some(value) = env.with_service_env(|env| {
        let d = device(env, this.addr())?;
        let hot = d.hot.borrow();
        Some(match hot.buffers.declaration {
            Some(id) => d
                .handles
                .vertex
                .iter()
                .find(|(_, shader)| shader.declaration == id)
                .map_or(0, |(&handle, _)| handle),
            None => hot.fixed.fvf,
        })
    }) else {
        return INVALID;
    };
    output.write(env.cpu, value).map_or(INVALID, |()| 0)
}
#[win32(d3d8, name = "IDirect3DDevice8::DeleteVertexShader", level = implement)]
fn delete_vertex(env: &mut Env<'_>, this: GuestPtr<()>, handle: u32) -> u32 {
    env.with_service_env(|env| {
        let Some(shader) = handles_service(env, this.addr()).and_then(|h| h.vertex.remove(&handle))
        else {
            return INVALID;
        };
        discard(env, shader.declaration);
        if let Some((_, id)) = shader.shader {
            discard(env, id);
        }
        0
    })
}
/// Copy `words` for a Get*Function or GetVertexShaderDeclaration: a null
/// buffer asks for the size; a short one is refused.
fn copy_tokens(env: &mut Env<'_>, words: &[u32], output: GuestPtr<u8>, size: GuestPtr<u32>) -> u32 {
    let required = (words.len() * 4) as u32;
    if output.is_null() {
        return size.write(env.cpu, required).map_or(INVALID, |()| 0);
    }
    if size
        .read(env.cpu)
        .map_or(true, |capacity| capacity < required)
    {
        return INVALID;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    if env.cpu.write(output.addr(), &bytes).is_err() {
        return INVALID;
    }
    size.write(env.cpu, required).map_or(INVALID, |()| 0)
}
#[win32(d3d8, name = "IDirect3DDevice8::GetVertexShaderDeclaration", level = implement)]
fn vertex_declaration(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    handle: u32,
    output: GuestPtr<u8>,
    size: GuestPtr<u32>,
) -> u32 {
    let Some(tokens) = env.with_service_env(|env| {
        handles_service(env, this.addr())
            .and_then(|h| h.vertex.get(&handle))
            .map(|s| s.tokens.clone())
    }) else {
        return INVALID;
    };
    copy_tokens(env, &tokens, output, size)
}
#[win32(d3d8, name = "IDirect3DDevice8::GetVertexShaderFunction", level = implement)]
fn vertex_function(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    handle: u32,
    output: GuestPtr<u8>,
    size: GuestPtr<u32>,
) -> u32 {
    let Some(function) = env.with_service_env(|env| {
        handles_service(env, this.addr())
            .and_then(|h| h.vertex.get(&handle))
            .map(|s| s.function.clone().unwrap_or_default())
    }) else {
        return INVALID;
    };
    copy_tokens(env, &function, output, size)
}

#[win32(d3d8, name = "IDirect3DDevice8::CreatePixelShader", level = implement)]
fn create_pixel(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    function: GuestPtr<u32>,
    output: GuestPtr<u32>,
) -> u32 {
    if output.write(env.cpu, 0).is_err()
        || !env.with_service_env(|env| device(env, this.addr()).is_some())
    {
        return INVALID;
    }
    let (original, lowered) = match shader_tokens(env, function.addr(), Stage::Pixel) {
        Ok(tokens) => tokens,
        Err(code) => return code,
    };
    let (handle, id) = match create_object(env, &lowered, |env, input, out| {
        shaders::create_pixel(env, this, GuestPtr::new(input), out)
    }) {
        Ok(created) => created,
        Err(code) => return code,
    };
    env.with_service_env(|env| {
        handles_service(env, this.addr())
            .unwrap()
            .pixel
            .insert(handle, (id, original));
    });
    output.write(env.cpu, handle).map_or(INVALID, |()| 0)
}
/// The bound handle, without a reference: handles are not interfaces.
#[win32(d3d8, name = "IDirect3DDevice8::GetPixelShader", level = implement)]
fn get_pixel(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let Some(handle) = env.with_service_env(|env| {
        let d = device(env, this.addr())?;
        let bound = d.hot.borrow().shaders.pixel;
        Some(
            d.handles
                .pixel
                .iter()
                .find(|(_, (id, _))| Some(*id) == bound)
                .map_or(0, |(&handle, _)| handle),
        )
    }) else {
        return INVALID;
    };
    output.write(env.cpu, handle).map_or(INVALID, |()| 0)
}
#[win32(d3d8, name = "IDirect3DDevice8::DeletePixelShader", level = implement)]
fn delete_pixel(env: &mut Env<'_>, this: GuestPtr<()>, handle: u32) -> u32 {
    env.with_service_env(|env| {
        let Some((id, _)) = handles_service(env, this.addr()).and_then(|h| h.pixel.remove(&handle))
        else {
            return INVALID;
        };
        discard(env, id);
        0
    })
}
#[win32(d3d8, name = "IDirect3DDevice8::GetPixelShaderFunction", level = implement)]
fn pixel_function(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    handle: u32,
    output: GuestPtr<u8>,
    size: GuestPtr<u32>,
) -> u32 {
    let Some(tokens) = env.with_service_env(|env| {
        handles_service(env, this.addr())
            .and_then(|h| h.pixel.get(&handle))
            .map(|(_, tokens)| tokens.clone())
    }) else {
        return INVALID;
    };
    copy_tokens(env, &tokens, output, size)
}

/// Keep a state block the Direct3D 9 creation wrote to `output` as a token.
fn adopt_block(env: &mut Env<'_>, this: GuestPtr<()>, code: u32, output: GuestPtr<u32>) -> u32 {
    if code != 0 {
        return code;
    }
    let Ok(token) = output.read(env.cpu) else {
        return INVALID;
    };
    let ok = env.with_service_env(|env| {
        if internalize(env, token).is_none() {
            return false;
        }
        shaders::stateblocks::detach_device(env, token);
        handles_service(env, this.addr())
            .unwrap()
            .blocks
            .insert(token);
        true
    });
    if !ok {
        let _ = output.write(env.cpu, 0);
        return OUT_OF_MEMORY;
    }
    0
}
#[win32(d3d8, name = "IDirect3DDevice8::CreateStateBlock", level = implement)]
fn create_block(env: &mut Env<'_>, this: GuestPtr<()>, kind: i32, output: GuestPtr<u32>) -> u32 {
    let code = shaders::stateblocks::create(env, this, kind, output);
    adopt_block(env, this, code, output)
}
#[win32(d3d8, name = "IDirect3DDevice8::EndStateBlock", level = implement)]
fn end_block(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let code = shaders::stateblocks::end(env, this, output);
    adopt_block(env, this, code, output)
}
fn block(env: &mut Env<'_>, this: GuestPtr<()>, token: u32) -> Option<GuestPtr<()>> {
    let owned = env.with_service_env(|env| {
        handles_service(env, this.addr()).is_some_and(|h| h.blocks.contains(&token))
    });
    owned.then(|| GuestPtr::new(token))
}
/// The Windows runtime applies a deleted or released token as a no-op.
#[win32(d3d8, name = "IDirect3DDevice8::ApplyStateBlock", level = state)]
fn apply_block(env: &mut Env<'_>, this: GuestPtr<()>, token: u32) -> u32 {
    block(env, this, token).map_or(0, |b| shaders::stateblocks::apply(env, b))
}
#[win32(d3d8, name = "IDirect3DDevice8::CaptureStateBlock", level = state)]
fn capture_block(env: &mut Env<'_>, this: GuestPtr<()>, token: u32) -> u32 {
    block(env, this, token).map_or(INVALID, |b| shaders::stateblocks::capture(env, b))
}
#[win32(d3d8, name = "IDirect3DDevice8::DeleteStateBlock", level = implement)]
fn delete_block(env: &mut Env<'_>, this: GuestPtr<()>, token: u32) -> u32 {
    env.with_service_env(|env| {
        if !handles_service(env, this.addr()).is_some_and(|h| h.blocks.remove(&token)) {
            return INVALID;
        }
        if let Some(id) = com(env).identity::<Payload>(&env.services.objects, token.into()) {
            discard(env, id);
        }
        0
    })
}
