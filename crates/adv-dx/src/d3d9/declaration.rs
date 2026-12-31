//! Vertex declarations stored as created and mapped onto the fixed-function
//! vertex decoder at draw time. Without programmable shaders a declaration is
//! drawable only when every element names an input that decoder reads.
use super::*;
use adv_device::gpu::AttributeFormat;
#[cfg(test)]
mod tests;
const IID_DECLARATION: Iid = [
    0x9c, 0xc5, 0x13, 0xdd, 0xfa, 0x36, 0x98, 0x40, 0xa8, 0xfb, 0xc7, 0xed, 0x39, 0xdc, 0x85, 0x46,
];
/// MAXD3DDECLLENGTH elements plus the D3DDECL_END terminator.
pub(super) const MAX_ELEMENTS: usize = 65;

pub(super) struct Declaration {
    pub pointer: u32,
    pub device: Id,
    /// D3DVERTEXELEMENT9 records as created, including the terminator.
    pub elements: Vec<[u8; 8]>,
}
pub(super) fn register(registry: &mut Registry) {
    for api in [
        declaration_query_ABI,
        declaration_add_ref_ABI,
        declaration_release_ABI,
        declaration_device_ABI,
        declaration_elements_ABI,
        create_ABI,
        super::unchanged::unless_unchanged!(set_ABI, super::unchanged::binding),
        get_ABI,
    ] {
        registry.register(api);
    }
}
unknown!(
    declaration_query,
    declaration_add_ref,
    declaration_release,
    "IDirect3DVertexDeclaration9::QueryInterface",
    "IDirect3DVertexDeclaration9::AddRef",
    "IDirect3DVertexDeclaration9::Release"
);
pub(super) fn declaration<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<&'a Declaration> {
    match com(env).get::<Payload>(&env.services.objects, pointer.into())? {
        Payload::Declaration(declaration) => Some(declaration),
        _ => None,
    }
}
pub(super) fn parent_on_last_public_release(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let device = declaration(env, pointer)?.device;
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == 1).then_some(device)
}
pub(super) fn parent_on_first_public_retain(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let device = declaration(env, pointer)?.device;
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == 0).then_some(device)
}
pub(super) fn end(element: &[u8; 8]) -> bool {
    element[..2] == [0xff, 0]
}
pub(super) fn valid(element: &[u8; 8]) -> bool {
    let stream = u16::from_le_bytes([element[0], element[1]]);
    let offset = u16::from_le_bytes([element[2], element[3]]);
    // Stream, offset alignment, D3DDECLTYPE, D3DDECLMETHOD and D3DDECLUSAGE.
    stream < 16
        && offset.is_multiple_of(4)
        && element[4] <= 16
        && element[5] <= 6
        && element[6] <= 13
}
/// The fixed-function layout of a bound declaration, or why it has none.
pub(super) fn layout(env: &ServiceEnv<'_>, id: Id) -> Result<fixed::Layout, &'static str> {
    let Some(Payload::Declaration(d)) = com(env).get_identity(&env.services.objects, id) else {
        return Err("bound vertex declaration no longer exists");
    };
    fixed_layout(&d.elements)
}
fn fixed_layout(elements: &[[u8; 8]]) -> Result<fixed::Layout, &'static str> {
    if elements.iter().any(|e| !end(e) && e[6] == 9 && e[7] == 0) {
        let mut previous = None;
        for element in elements.iter().take_while(|e| !end(e)) {
            let offset = u16::from_le_bytes([element[2], element[3]]);
            if element[0] != 0 || element[1] != 0 || previous.is_some_and(|before| offset < before)
            {
                return Err("POSITIONT declaration requires ordered stream-zero inputs");
            }
            previous = Some(offset);
        }
    }
    let mut position = None;
    let mut color = None;
    let mut color_format = AttributeFormat::Bgra8Unorm;
    let mut texcoords = [None; 8];
    let mut size = 0;
    let mut streams = [0; 2];
    let mut normal = None;
    let mut specular = None;
    for element in elements.iter().take_while(|e| !end(e)) {
        let stream = u16::from_le_bytes([element[0], element[1]]);
        if stream >= 16 {
            return Err("vertex declaration stream is outside the bound stream range");
        }
        if element[5] != 0 {
            return Err("vertex declaration uses a tessellation method");
        }
        let offset = u32::from(u16::from_le_bytes([element[2], element[3]]));
        // (usage, usage index, type): POSITION FLOAT3, POSITIONT FLOAT4,
        // COLOR0 D3DCOLOR or FLOAT4, and TEXCOORD0..7 FLOAT1..4.
        let bytes = match (element[6], element[7], element[4]) {
            (0, 0, 2) if position.is_none() => {
                position = Some((offset, false));
                streams[0] = stream;
                12
            }
            (9, 0, 3) if position.is_none() => {
                position = Some((offset, true));
                streams[0] = stream;
                16
            }
            (10, 0, kind @ (3 | 4)) if color.is_none() => {
                color = Some(offset);
                streams[1] = stream;
                if kind == 3 {
                    color_format = AttributeFormat::Float4;
                }
                color_format.size()
            }
            (3, 0, 2) if normal.is_none() => {
                normal = Some((stream, offset));
                12
            }
            (10, 1, 4) if specular.is_none() => {
                specular = Some((stream, offset));
                4
            }
            (5, n @ 0..=7, kind @ 0..=3) if texcoords[n as usize].is_none() => {
                let dimensions = kind + 1;
                texcoords[n as usize] = Some((stream, offset, dimensions));
                u32::from(dimensions) * 4
            }
            _ => return Err("vertex declaration element has no fixed-function equivalent"),
        };
        size = size.max(offset + bytes);
    }
    let (position, transformed) =
        position.ok_or("vertex declaration has no POSITION or POSITIONT element")?;
    Ok(fixed::Layout {
        transformed,
        position,
        color,
        color_format,
        normal,
        specular,
        texcoords,
        streams,
        size,
    })
}
/// Short element list for draw diagnostics: stream:offset:type:usage.index.
pub(super) fn describe(env: &ServiceEnv<'_>, id: Id) -> String {
    let Some(Payload::Declaration(d)) = com(env).get_identity(&env.services.objects, id) else {
        return "missing".into();
    };
    let elements: Vec<_> = d
        .elements
        .iter()
        .take_while(|e| !end(e))
        .map(|e| {
            format!(
                "{}:{}:{}:{}.{}",
                u16::from_le_bytes([e[0], e[1]]),
                u16::from_le_bytes([e[2], e[3]]),
                e[4],
                e[6],
                e[7]
            )
        })
        .collect();
    format!("[{}]", elements.join(" "))
}
pub(super) fn create_elements(
    env: &mut ServiceEnv<'_>,
    this: u32,
    elements: Vec<[u8; 8]>,
) -> Result<u32, u32> {
    let Some(device) = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .filter(|_| super::device(env, this).is_some())
    else {
        return Err(INVALID);
    };
    if com(env)
        .add_ref_identity(&mut env.services.objects, device)
        .is_none()
    {
        return Err(OUT_OF_MEMORY);
    }
    super::programmable::warmup::declaration(env, this, &elements);
    let payload = Declaration {
        pointer: 0,
        device,
        elements,
    };
    let Some((pointer, id)) = object(
        env,
        "IDirect3DVertexDeclaration9",
        IID_DECLARATION,
        Payload::Declaration(payload),
    ) else {
        let _ = com(env).release_identity(&mut env.services.objects, device);
        return Err(OUT_OF_MEMORY);
    };
    if let Some(Payload::Declaration(d)) = com(env).get_identity_mut(&mut env.services.objects, id)
    {
        d.pointer = pointer;
    }
    Ok(pointer)
}
#[win32(d3d9,name="IDirect3DDevice9::CreateVertexDeclaration",level=implement)]
pub(super) fn create(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    input: GuestPtr<u8>,
    output: GuestPtr<u32>,
) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    if env.with_service_env(|env| super::device(env, this.addr()).is_none()) || input.is_null() {
        return INVALID;
    }
    let mut elements = Vec::new();
    loop {
        if elements.len() == MAX_ELEMENTS {
            return INVALID;
        }
        let mut element = [0; 8];
        let at = input.addr().wrapping_add(8 * elements.len() as u32);
        if env.cpu.read(at, &mut element).is_err() {
            return INVALID;
        }
        elements.push(element);
        if end(&element) {
            break;
        }
        if !valid(&element) {
            return INVALID;
        }
    }
    let pointer = match env.with_service_env(|env| create_elements(env, this.addr(), elements)) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
pub(super) fn declaration_device_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(d) = declaration(env, this) else {
        return Err(INVALID);
    };
    let Some(Payload::Device(device)) = com(env).get_identity(&env.services.objects, d.device)
    else {
        return Err(INVALID);
    };
    let pointer = device.pointer;
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
#[win32(d3d9,name="IDirect3DVertexDeclaration9::GetDevice",level=implement)]
fn declaration_device(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| declaration_device_op(env, this.addr())) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
#[win32(d3d9,name="IDirect3DVertexDeclaration9::GetDeclaration",level=implement)]
fn declaration_elements(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<u8>,
    count: GuestPtr<u32>,
) -> u32 {
    let Some((length, bytes)) = env.with_service_env(|env| {
        let d = declaration(env, this.addr())?;
        Some((d.elements.len() as u32, d.elements.concat()))
    }) else {
        return INVALID;
    };
    if count.is_null() {
        return INVALID;
    }
    // The count includes D3DDECL_END; a null element pointer queries it.
    if !output.is_null() && env.cpu.write(output.addr(), &bytes).is_err() {
        return INVALID;
    }
    count.write(env.cpu, length).map_or(INVALID, |()| 0)
}
/// Bind a declaration (or none) with an internal reference. Either binding
/// replaces the FVF: GetFVF reports 0 until SetFVF selects one again.
pub(super) fn bind(env: &mut ServiceEnv<'_>, device: Id, new: Option<Id>) -> u32 {
    let Some(Payload::Device(_)) = com(env).get_identity(&env.services.objects, device) else {
        return INVALID;
    };
    if let Some(result) = super::shaders::stateblocks::record_declaration(env, device, new) {
        return result;
    }
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, device) else {
        return INVALID;
    };
    let (old, fvf) = {
        let hot = d.hot.borrow();
        (hot.buffers.declaration, hot.fixed.fvf)
    };
    if old == new && fvf == 0 {
        return 0;
    }
    let new_ptr = new.and_then(|id| {
        if let Some(Payload::Declaration(decl)) = com(env).get_identity(&env.services.objects, id) {
            Some(decl.pointer)
        } else {
            None
        }
    });
    if new != old && new.is_some_and(|id| !com(env).retain_internal(&mut env.services.objects, id))
    {
        return OUT_OF_MEMORY;
    }
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, device)
    else {
        return INVALID;
    };
    {
        let mut hot = d.hot.borrow_mut();
        hot.buffers.declaration = new;
        hot.declaration_ptr = new_ptr.unwrap_or(0);
        hot.fixed.clear_fvf();
        hot.touch(7);
    }
    if new != old
        && let Some(id) = old
        && let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id)
    {
        super::destroy(env, dead);
    }
    0
}
pub(super) fn set_op(env: &mut ServiceEnv<'_>, this: u32, pointer: u32) -> u32 {
    let Some(device) = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .filter(|_| super::device(env, this).is_some())
    else {
        return INVALID;
    };
    let new = if pointer == 0 {
        None
    } else {
        if declaration(env, pointer).is_none_or(|d| d.device != device) {
            return INVALID;
        }
        com(env).identity::<Payload>(&env.services.objects, pointer.into())
    };
    bind(env, device, new)
}
#[win32(d3d9,name="IDirect3DDevice9::SetVertexDeclaration",level=state)]
pub(super) fn set(env: &mut Env<'_>, this: GuestPtr<()>, pointer: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| set_op(env, this.addr(), pointer.addr()))
}
/// D3DVERTEXELEMENT9 records equivalent to `fvf`, terminator included, in the
/// order and types of the D3D9 FVF-to-declaration mapping.
pub(super) fn fvf_elements(fvf: u32) -> Vec<[u8; 8]> {
    const POSITION: u8 = 0;
    const BLENDWEIGHT: u8 = 1;
    const BLENDINDICES: u8 = 2;
    const NORMAL: u8 = 3;
    const PSIZE: u8 = 4;
    const TEXCOORD: u8 = 5;
    const POSITIONT: u8 = 9;
    const COLOR: u8 = 10;
    const FLOAT1: u8 = 0;
    const FLOAT3: u8 = 2;
    const FLOAT4: u8 = 3;
    const D3DCOLOR: u8 = 4;
    const UBYTE4: u8 = 5;
    const LASTBETA_UBYTE4: u32 = 0x1000;
    const LASTBETA_D3DCOLOR: u32 = 0x8000;
    let mut elements = Vec::new();
    let mut offset = 0u16;
    let mut push = |kind: u8, usage: u8, index: u8| {
        let [low, high] = offset.to_le_bytes();
        elements.push([0, 0, low, high, kind, 0, usage, index]);
        offset += match kind {
            0..=3 => 4 * (u16::from(kind) + 1),
            _ => 4,
        };
    };
    let position = fvf & 0x0e;
    let blend = position > 4;
    if fvf & 0x400e != 0 {
        match position {
            4 => push(FLOAT4, POSITIONT, 0),
            _ if !blend && fvf & 0x4002 == 0x4002 => push(FLOAT4, POSITION, 0),
            _ => push(FLOAT3, POSITION, 0),
        }
    }
    if blend {
        // XYZB1..XYZB5 carry one to five betas; the last may be the indices.
        let two_with_color = position == 8 && fvf & LASTBETA_D3DCOLOR != 0;
        let indices = position == 0x0e || fvf & (LASTBETA_D3DCOLOR | LASTBETA_UBYTE4) != 0;
        let weights = (position - 4) / 2 - u32::from(indices);
        if weights > 0 {
            let kind = if two_with_color {
                D3DCOLOR
            } else {
                weights as u8 - 1
            };
            push(kind, BLENDWEIGHT, 0);
        }
        if indices {
            let kind = if fvf & LASTBETA_UBYTE4 != 0 || two_with_color {
                UBYTE4
            } else if fvf & LASTBETA_D3DCOLOR != 0 {
                D3DCOLOR
            } else {
                FLOAT1
            };
            push(kind, BLENDINDICES, 0);
        }
    }
    if fvf & 0x10 != 0 {
        push(FLOAT3, NORMAL, 0);
    }
    if fvf & 0x20 != 0 {
        push(FLOAT1, PSIZE, 0);
    }
    if fvf & 0x40 != 0 {
        push(D3DCOLOR, COLOR, 0);
    }
    if fvf & 0x80 != 0 {
        push(D3DCOLOR, COLOR, 1);
    }
    for index in 0..((fvf >> 8) & 15).min(8) {
        // D3DFVF_TEXTUREFORMAT2, 3, 4 and 1 are FLOAT2, FLOAT3, FLOAT4 and FLOAT1.
        let kind = (((fvf >> (16 + 2 * index)) & 3) as u8 + 1) & 3;
        push(kind, TEXCOORD, index as u8);
    }
    elements.push([0xff, 0, 0, 0, 17, 0, 0, 0]);
    elements
}
/// The device's declaration for `fvf`, made on first request and then kept
/// with an internal reference, so repeated requests return one object.
fn implicit(env: &mut ServiceEnv<'_>, device: Id, fvf: u32) -> Option<u32> {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, device) else {
        return None;
    };
    if let Some(&id) = d.implicit_declarations.get(&fvf) {
        let Some(Payload::Declaration(declaration)) =
            com(env).get_identity(&env.services.objects, id)
        else {
            return None;
        };
        return Some(declaration.pointer);
    }
    let payload = Declaration {
        pointer: 0,
        device,
        elements: fvf_elements(fvf),
    };
    let (pointer, id) = object(
        env,
        "IDirect3DVertexDeclaration9",
        IID_DECLARATION,
        Payload::Declaration(payload),
    )?;
    // The creation reference becomes the device's internal one; the object
    // holds its device only while the application holds the object.
    if !com(env).retain_internal(&mut env.services.objects, id) {
        if let Some(dead) = com(env)
            .release::<Payload>(&mut env.services.objects, pointer.into())
            .and_then(|released| released.destroyed)
        {
            super::destroy(env, dead);
        }
        return None;
    }
    let _ = com(env).release::<Payload>(&mut env.services.objects, pointer.into());
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, device)
    else {
        return None;
    };
    d.implicit_declarations.insert(fvf, id);
    if let Some(Payload::Declaration(d)) = com(env).get_identity_mut(&mut env.services.objects, id)
    {
        d.pointer = pointer;
    }
    Some(pointer)
}
pub(super) fn get_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(d) = super::device(env, this) else {
        return Err(INVALID);
    };
    let (bound, fvf) = {
        let hot = d.hot.borrow();
        (hot.buffers.declaration, hot.fixed.fvf)
    };
    let pointer = match bound {
        Some(id) => {
            let Some(Payload::Declaration(declaration)) =
                com(env).get_identity(&env.services.objects, id)
            else {
                return Err(INVALID);
            };
            declaration.pointer
        }
        None if fvf == 0 => return Ok(0),
        None => {
            let Some(device) = com(env).identity::<Payload>(&env.services.objects, this.into())
            else {
                return Err(INVALID);
            };
            let Some(pointer) = implicit(env, device, fvf) else {
                return Err(OUT_OF_MEMORY);
            };
            pointer
        }
    };
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
/// The bound declaration, or after SetFVF the device's declaration for it.
#[win32(d3d9,name="IDirect3DDevice9::GetVertexDeclaration",level=implement)]
pub(super) fn get(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| get_op(env, this.addr())) {
        Ok(0) => return 0,
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
