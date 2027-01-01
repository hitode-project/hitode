//! Vertex/index resource storage and binding edges over the common COM arena.
use super::*;
#[cfg(test)]
mod tests;
use adv_abi::types::{D3DINDEXBUFFER_DESC, D3DVERTEXBUFFER_DESC};
const MAX_BUFFER: u32 = 16 * 1024 * 1024;
pub(super) const IID_VERTEX: Iid = [
    0xb5, 0xb1, 0x4b, 0xb6, 0x70, 0xfd, 0xf6, 0x4d, 0xbf, 0x91, 0x19, 0xd0, 0xa1, 0x24, 0x55, 0xe3,
];
pub(super) const IID_INDEX: Iid = [
    0x5e, 0xd6, 0x9d, 0x7c, 0xf7, 0xd3, 0x29, 0x45, 0xac, 0xee, 0x78, 0x58, 0x30, 0xac, 0xde, 0x35,
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Vertex,
    Index,
}
pub(super) struct Buffer {
    pub pointer: u32,
    pub device: Id,
    pub kind: Kind,
    pub storage: u64,
    pub len: u32,
    pub usage: u32,
    pub pool: i32,
    pub format: i32,
    pub fvf: u32,
    pub locks: u32,
    pub common: resources::Common,
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Stream {
    pub buffer: Option<Id>,
    pub offset: u32,
    pub stride: u32,
}
#[derive(Clone)]
pub(super) struct Bindings {
    pub streams: [Stream; 16],
    pub frequencies: [u32; 16],
    pub indices: Option<Id>,
    /// Direct3D 8 binds the base vertex index with the index buffer.
    pub base_vertex: u32,
    pub declaration: Option<Id>,
}
impl Default for Bindings {
    fn default() -> Self {
        Self {
            streams: [Stream::default(); 16],
            frequencies: [1; 16],
            indices: None,
            base_vertex: 0,
            declaration: None,
        }
    }
}
pub(super) const INDEXED_DATA: u32 = 0x4000_0000;
pub(super) const INSTANCE_DATA: u32 = 0x8000_0000;
pub(super) fn instances(bindings: &Bindings) -> u32 {
    let setting = bindings.frequencies[0];
    if setting & INDEXED_DATA != 0 {
        setting & 0x3fff_ffff
    } else {
        1
    }
}
pub(super) fn register(registry: &mut Registry) {
    for api in [
        vertex_query_ABI,
        vertex_add_ref_ABI,
        vertex_release_ABI,
        index_query_ABI,
        index_add_ref_ABI,
        index_release_ABI,
        create_vertex_ABI,
        create_index_ABI,
        vertex_desc_ABI,
        index_desc_ABI,
        vertex_lock_ABI,
        index_lock_ABI,
        vertex_unlock_ABI,
        index_unlock_ABI,
        super::unchanged::unless_unchanged!(
            with_private_releases!(set_stream_ABI),
            super::unchanged::binding
        ),
        get_stream_ABI,
        set_stream_freq_ABI,
        get_stream_freq_ABI,
        super::unchanged::unless_unchanged!(
            with_private_releases!(set_indices_ABI),
            super::unchanged::binding
        ),
        get_indices_ABI,
        draw_ABI,
        draw_indexed_ABI,
        with_private_releases!(draw_indexed_up_ABI),
    ] {
        registry.register(api);
    }
}
unknown!(
    vertex_query,
    vertex_add_ref,
    vertex_release,
    "IDirect3DVertexBuffer9::QueryInterface",
    "IDirect3DVertexBuffer9::AddRef",
    "IDirect3DVertexBuffer9::Release"
);
unknown!(
    index_query,
    index_add_ref,
    index_release,
    "IDirect3DIndexBuffer9::QueryInterface",
    "IDirect3DIndexBuffer9::AddRef",
    "IDirect3DIndexBuffer9::Release"
);
pub(super) fn buffer<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<&'a Buffer> {
    match com(env).get::<Payload>(&env.services.objects, pointer.into())? {
        Payload::Buffer(buffer) => Some(buffer),
        _ => None,
    }
}
/// End a lock whose caller never got its address.
pub(super) fn drop_lock(env: &mut ServiceEnv<'_>, pointer: u32) {
    if let Some(Payload::Buffer(buffer)) =
        com(env).get_mut(&mut env.services.objects, pointer.into())
    {
        buffer.locks = buffer.locks.saturating_sub(1);
    }
}
pub(super) fn parent_on_last_public_release(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let buffer = buffer(env, pointer)?;
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == 1).then_some(buffer.device)
}
pub(super) fn parent_on_first_public_retain(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let buffer = buffer(env, pointer)?;
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == 0).then_some(buffer.device)
}
pub(super) fn destroy(env: &mut ServiceEnv<'_>, buffer: Buffer) {
    resources::destroy_common(env, buffer.common);
    free_storage(env, buffer.storage);
}
pub(super) fn release_bindings(env: &mut ServiceEnv<'_>, bindings: Bindings) {
    for id in bindings
        .streams
        .into_iter()
        .filter_map(|s| s.buffer)
        .chain(bindings.indices)
        .chain(bindings.declaration)
    {
        if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id) {
            super::destroy(env, dead);
        }
    }
}

pub(super) fn create_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    len: u32,
    usage: u32,
    pool: i32,
    format: i32,
    fvf: u32,
    kind: Kind,
    shared: bool,
) -> Result<u32, u32> {
    let Some(device) = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .filter(|_| super::device(env, this).is_some())
    else {
        return Err(INVALID);
    };
    if len == 0 || len > MAX_BUFFER || !matches!(pool, 0..=2) || usage & 0x200 != 0 && pool == 1 {
        return Err(INVALID);
    }
    if !super::device(env, this)
        .unwrap()
        .creation
        .allows_buffer_usage(usage)
    {
        return Err(INVALID);
    }
    if shared || usage & !(8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x100 | 0x200) != 0 {
        return Err(UNAVAILABLE);
    }
    if kind == Kind::Index && !matches!(format, 101 | 102) {
        return Err(INVALID);
    }
    let Some(storage) = alloc_storage(env, len) else {
        return Err(OUT_OF_MEMORY);
    };
    if com(env)
        .add_ref_identity(&mut env.services.objects, device)
        .is_none()
    {
        free_storage(env, storage);
        return Err(OUT_OF_MEMORY);
    }
    let (interface, iid) = if kind == Kind::Vertex {
        ("IDirect3DVertexBuffer9", IID_VERTEX)
    } else {
        ("IDirect3DIndexBuffer9", IID_INDEX)
    };
    let payload = Buffer {
        pointer: 0,
        device,
        kind,
        storage,
        len,
        usage,
        pool,
        format,
        fvf,
        locks: 0,
        common: resources::Common::default(),
    };
    let Some((pointer, id)) = object(env, interface, iid, Payload::Buffer(payload)) else {
        free_storage(env, storage);
        let _ = com(env).release_identity(&mut env.services.objects, device);
        return Err(OUT_OF_MEMORY);
    };
    if let Some(Payload::Buffer(buffer)) = com(env).get_identity_mut(&mut env.services.objects, id)
    {
        buffer.pointer = pointer;
    }
    if !register_base(env, id, resources::IID_RESOURCE, pointer) {
        release(env, pointer);
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}

fn create(
    env: &mut Env<'_>,
    this: u32,
    len: u32,
    usage: u32,
    pool: i32,
    format: i32,
    fvf: u32,
    kind: Kind,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| {
        create_op(
            env,
            this,
            len,
            usage,
            pool,
            format,
            fvf,
            kind,
            !shared.is_null(),
        )
    }) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| release(env, pointer));
        return INVALID;
    }
    0
}
#[win32(d3d9,name="IDirect3DDevice9::CreateVertexBuffer",level=implement)]
pub(super) fn create_vertex(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    len: u32,
    usage: u32,
    fvf: u32,
    pool: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
) -> u32 {
    create(
        env,
        this.addr(),
        len,
        usage,
        pool,
        100,
        fvf,
        Kind::Vertex,
        output,
        shared,
    )
}
#[win32(d3d9,name="IDirect3DDevice9::CreateIndexBuffer",level=implement)]
pub(super) fn create_index(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    len: u32,
    usage: u32,
    format: i32,
    pool: i32,
    output: GuestPtr<u32>,
    shared: GuestPtr<u32>,
) -> u32 {
    create(
        env,
        this.addr(),
        len,
        usage,
        pool,
        format,
        0,
        Kind::Index,
        output,
        shared,
    )
}
pub(super) fn vertex_desc_value(env: &ServiceEnv<'_>, this: u32) -> Option<D3DVERTEXBUFFER_DESC> {
    let b = buffer(env, this).filter(|b| b.kind == Kind::Vertex)?;
    Some(D3DVERTEXBUFFER_DESC {
        Format: b.format as u32,
        Type: 6,
        Usage: b.usage,
        Pool: b.pool,
        Size: b.len,
        FVF: b.fvf,
    })
}
pub(super) fn index_desc_value(env: &ServiceEnv<'_>, this: u32) -> Option<D3DINDEXBUFFER_DESC> {
    let b = buffer(env, this).filter(|b| b.kind == Kind::Index)?;
    Some(D3DINDEXBUFFER_DESC {
        Format: b.format as u32,
        Type: 7,
        Usage: b.usage,
        Pool: b.pool,
        Size: b.len,
    })
}
#[win32(d3d9,name="IDirect3DVertexBuffer9::GetDesc",level=implement)]
fn vertex_desc(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    output: GuestPtr<D3DVERTEXBUFFER_DESC>,
) -> u32 {
    let Some(desc) = env.with_service_env(|env| vertex_desc_value(env, this.addr())) else {
        return INVALID;
    };
    output.write(env.cpu, desc).map_or(INVALID, |()| 0)
}
#[win32(d3d9,name="IDirect3DIndexBuffer9::GetDesc",level=implement)]
fn index_desc(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<D3DINDEXBUFFER_DESC>) -> u32 {
    let Some(desc) = env.with_service_env(|env| index_desc_value(env, this.addr())) else {
        return INVALID;
    };
    output.write(env.cpu, desc).map_or(INVALID, |()| 0)
}

pub(super) fn lock_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    kind: Kind,
    offset: u32,
    size: u32,
    flags: u32,
) -> Result<(u64, u64, u32), u32> {
    let Some(b) = buffer(env, this).filter(|b| b.kind == kind) else {
        return Err(INVALID);
    };
    let span = if size == 0 {
        b.len.checked_sub(offset)
    } else {
        Some(size)
    };
    if offset > b.len
        || span.is_none_or(|n| offset.checked_add(n).is_none_or(|end| end > b.len))
        || flags & !(0x10 | 0x800 | 0x1000 | 0x2000 | 0x8000) != 0
    {
        return Err(INVALID);
    }
    let Some(locks) = b.locks.checked_add(1) else {
        return Err(OUT_OF_MEMORY);
    };
    let storage = b.storage;
    let Some(pointer) = storage.checked_add(u64::from(offset)) else {
        return Err(INVALID);
    };
    let Some(Payload::Buffer(b)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, this.into())
    else {
        return Err(INVALID);
    };
    b.locks = locks;
    #[cfg(feature = "d3d9-counters")]
    env.ext.get_mut::<State>().frames.mapped(true);
    Ok((storage, pointer, span.unwrap()))
}
fn lock(
    env: &mut Env<'_>,
    this: u32,
    kind: Kind,
    offset: u32,
    size: u32,
    output: GuestPtr<u32>,
    flags: u32,
) -> u32 {
    if adv_abi::guest::check_range(env.cpu, output.addr(), 4, Prot::WRITE).is_err() {
        return INVALID;
    }
    let (_, pointer, _) =
        match env.with_service_env(|env| lock_op(env, this, kind, offset, size, flags)) {
            Ok(locked) => locked,
            Err(code) => return code,
        };
    if output.write(env.cpu, pointer as u32).is_err() {
        env.with_service_env(|env| drop_lock(env, this));
        return INVALID;
    }
    0
}
pub(super) fn unlock(env: &mut ServiceEnv<'_>, this: u32, kind: Kind) -> u32 {
    let Some(Payload::Buffer(b)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, this.into())
    else {
        return INVALID;
    };
    if b.kind != kind {
        return INVALID;
    }
    b.locks = b.locks.saturating_sub(1);
    0
}
#[win32(d3d9,name="IDirect3DVertexBuffer9::Lock",level=implement)]
fn vertex_lock(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    offset: u32,
    size: u32,
    output: GuestPtr<u32>,
    flags: u32,
) -> u32 {
    lock(env, this.addr(), Kind::Vertex, offset, size, output, flags)
}
#[win32(d3d9,name="IDirect3DIndexBuffer9::Lock",level=implement)]
fn index_lock(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    offset: u32,
    size: u32,
    output: GuestPtr<u32>,
    flags: u32,
) -> u32 {
    lock(env, this.addr(), Kind::Index, offset, size, output, flags)
}
#[win32(d3d9,name="IDirect3DVertexBuffer9::Unlock",level=implement)]
fn vertex_unlock(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| unlock(env, this.addr(), Kind::Vertex))
}
#[win32(d3d9,name="IDirect3DIndexBuffer9::Unlock",level=implement)]
fn index_unlock(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| unlock(env, this.addr(), Kind::Index))
}

#[win32(d3d9,name="IDirect3DDevice9::SetStreamSource",level=state)]
pub(super) fn set_stream(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    stream: u32,
    pointer: GuestPtr<()>,
    offset: u32,
    stride: u32,
) -> u32 {
    env.with_service_env(|env| {
        set_stream_op(env, this.addr(), stream, pointer.addr(), offset, stride)
    })
}
pub(super) fn set_stream_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    stream: u32,
    pointer: u32,
    offset: u32,
    stride: u32,
) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    let Some(old) = d.hot.borrow().buffers.streams.get(stream as usize).copied() else {
        return INVALID;
    };
    let device = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let new = if pointer == 0 {
        None
    } else {
        let Some(new) = com(env).identity::<Payload>(&env.services.objects, pointer.into()) else {
            return INVALID;
        };
        Some(new)
    };
    if d.recording.is_none()
        && new == old.buffer
        && (new.is_none() || (old.offset == offset && old.stride == stride))
    {
        return 0;
    }
    let (new_ptr, new_len) = if let Some(new) = new {
        let Some(Payload::Buffer(b)) = com(env).get_identity(&env.services.objects, new) else {
            return INVALID;
        };
        if b.kind != Kind::Vertex || b.device != device || offset > b.len || stride > 2048 {
            return INVALID;
        }
        (b.pointer, b.len)
    } else {
        (0, 0)
    };
    let recorded = Stream {
        buffer: new,
        offset: if new.is_some() { offset } else { old.offset },
        stride: if new.is_some() { stride } else { old.stride },
    };
    if let Some(result) = super::shaders::stateblocks::record_stream(env, device, stream, recorded)
    {
        return result;
    }
    if new != old.buffer
        && new.is_some_and(|id| !com(env).retain_internal(&mut env.services.objects, id))
    {
        return OUT_OF_MEMORY;
    }
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.services.objects, device)
    else {
        return INVALID;
    };
    {
        let mut hot = d.hot.borrow_mut();
        hot.buffers.streams[stream as usize] = Stream {
            buffer: new,
            offset: if new.is_some() { offset } else { old.offset },
            stride: if new.is_some() { stride } else { old.stride },
        };
        hot.stream_ptrs[stream as usize] = new_ptr;
        hot.stream_lens[stream as usize] = new_len;
        hot.touch(10);
    }
    if new != old.buffer
        && let Some(id) = old.buffer
        && let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id)
    {
        super::destroy(env, dead);
    }
    0
}
pub(super) fn get_stream_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    stream: u32,
) -> Result<(u32, u32, u32), u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    if d.needs_reset {
        return Err(INVALID);
    }
    let Some(s) = d.hot.borrow().buffers.streams.get(stream as usize).copied() else {
        return Err(INVALID);
    };
    let pointer = match s.buffer {
        Some(id) => match com(env).get_identity(&env.services.objects, id) {
            Some(Payload::Buffer(b)) => b.pointer,
            _ => return Err(INVALID),
        },
        None => 0,
    };
    if pointer != 0 && add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok((pointer, s.offset, s.stride))
}
#[win32(d3d9,name="IDirect3DDevice9::GetStreamSource",level=implement)]
pub(super) fn get_stream(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    stream: u32,
    output: GuestPtr<u32>,
    offset: GuestPtr<u32>,
    stride: GuestPtr<u32>,
) -> u32 {
    if [output, offset, stride]
        .iter()
        .any(|p| adv_abi::guest::check_range(env.cpu, p.addr(), 4, Prot::WRITE).is_err())
    {
        return INVALID;
    }
    let (pointer, off, strd) =
        match env.with_service_env(|env| get_stream_op(env, this.addr(), stream)) {
            Ok(values) => values,
            Err(code) => return code,
        };
    if output
        .write(env.cpu, pointer)
        .and_then(|()| offset.write(env.cpu, off))
        .and_then(|()| stride.write(env.cpu, strd))
        .is_err()
    {
        if pointer != 0 {
            env.with_service_env(|env| release(env, pointer));
        }
        return INVALID;
    }
    0
}
pub(super) fn check_stream_freq(stream: u32, setting: u32) -> Result<bool, u32> {
    if stream >= 16
        || setting & 0x3fff_ffff == 0
        || setting & (INDEXED_DATA | INSTANCE_DATA) == (INDEXED_DATA | INSTANCE_DATA)
        || (stream == 0 && setting & INSTANCE_DATA != 0)
        || (stream != 0 && setting & INDEXED_DATA != 0)
    {
        return Err(INVALID);
    }
    Ok(setting == 1 || setting & INDEXED_DATA != 0 || setting == INSTANCE_DATA | 1)
}
#[win32(d3d9, name = "IDirect3DDevice9::SetStreamSourceFreq", level = implement)]
pub(super) fn set_stream_freq(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    stream: u32,
    setting: u32,
) -> u32 {
    env.with_service_env(|env| set_stream_freq_op(env, this.addr(), stream, setting))
}
pub(super) fn set_stream_freq_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    stream: u32,
    setting: u32,
) -> u32 {
    if device(env, this).is_none() {
        return INVALID;
    }
    match check_stream_freq(stream, setting) {
        Err(code) => return code,
        Ok(false) => {
            adv_abi::warn_unavailable_service(
                env,
                "IDirect3DDevice9::SetStreamSourceFreq",
                "stream divisors other than one are unavailable",
            );
            return UNAVAILABLE;
        }
        Ok(true) => {}
    }
    let Some(Payload::Device(d)) =
        com(env).get_mut::<Payload>(&mut env.services.objects, this.into())
    else {
        return INVALID;
    };
    if let Some(record) = &mut d.recording {
        super::shaders::stateblocks::record_frequency(record, stream as usize, setting);
    } else {
        let mut hot = d.hot.borrow_mut();
        if hot.buffers.frequencies[stream as usize] != setting {
            hot.buffers.frequencies[stream as usize] = setting;
            hot.touch(10);
        }
    }
    0
}
pub(super) fn get_stream_freq_op(env: &ServiceEnv<'_>, this: u32, stream: u32) -> Option<u32> {
    let d = device(env, this)?;
    d.hot
        .borrow()
        .buffers
        .frequencies
        .get(stream as usize)
        .copied()
}
#[win32(d3d9, name = "IDirect3DDevice9::GetStreamSourceFreq", level = implement)]
fn get_stream_freq(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    stream: u32,
    output: GuestPtr<u32>,
) -> u32 {
    let Some(setting) = env.with_service_env(|env| get_stream_freq_op(env, this.addr(), stream))
    else {
        return INVALID;
    };
    output.write(env.cpu, setting).map_or(INVALID, |()| 0)
}
#[win32(d3d9,name="IDirect3DDevice9::SetIndices",level=state)]
pub(super) fn set_indices(env: &mut Env<'_>, this: GuestPtr<()>, pointer: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| set_indices_from(env, this.addr(), pointer.addr(), 0))
}
pub(super) fn set_indices_from(
    env: &mut ServiceEnv<'_>,
    this: u32,
    pointer: u32,
    base: u32,
) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    let (old, old_base) = {
        let hot = d.hot.borrow();
        (hot.buffers.indices, hot.buffers.base_vertex)
    };
    let device = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let new = if pointer == 0 {
        None
    } else {
        let Some(new) = com(env).identity::<Payload>(&env.services.objects, pointer.into()) else {
            return INVALID;
        };
        Some(new)
    };
    if d.recording.is_none() && new == old && base == old_base {
        return 0;
    }
    let new_ptr = match new {
        Some(new) => match com(env).get_identity(&env.services.objects, new) {
            Some(Payload::Buffer(b)) if b.kind == Kind::Index && b.device == device => b.pointer,
            _ => return INVALID,
        },
        None => 0,
    };
    if let Some(result) = super::shaders::stateblocks::record_indices(env, device, new, base) {
        return result;
    }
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
        hot.buffers.indices = new;
        hot.buffers.base_vertex = base;
        hot.indices_ptr = new_ptr;
        hot.touch(11);
    }
    if new != old
        && let Some(id) = old
        && let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id)
    {
        super::destroy(env, dead);
    }
    0
}
pub(super) fn get_indices_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    let pointer = match d.hot.borrow().buffers.indices {
        Some(id) => match com(env).get_identity(&env.services.objects, id) {
            Some(Payload::Buffer(b)) => b.pointer,
            _ => return Err(INVALID),
        },
        None => 0,
    };
    if pointer != 0 && add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
#[win32(d3d9,name="IDirect3DDevice9::GetIndices",level=implement)]
pub(super) fn get_indices(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    if adv_abi::guest::check_range(env.cpu, output.addr(), 4, Prot::WRITE).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| get_indices_op(env, this.addr())) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        if pointer != 0 {
            env.with_service_env(|env| release(env, pointer));
        }
        return INVALID;
    }
    0
}
pub(super) fn clear_up_bindings(env: &mut ServiceEnv<'_>, this: u32, indexed: bool) {
    let Some(d) = device(env, this) else {
        return;
    };
    let (stream, indices) = clear_up_hot(&d.hot, indexed);
    release_up_bindings(env, stream, indices);
}

pub(super) fn clear_up_bindings_of(env: &mut ServiceEnv<'_>, owner: Id, indexed: bool) {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, owner) else {
        return;
    };
    let (stream, indices) = clear_up_hot(&d.hot, indexed);
    release_up_bindings(env, stream, indices);
}

pub(super) fn clear_up_hot(
    hot: &std::cell::RefCell<HotDevice>,
    indexed: bool,
) -> (Option<Id>, Option<Id>) {
    {
        let h = hot.borrow();
        let s = h.buffers.streams[0];
        let stream_empty = s.buffer.is_none()
            && s.offset == 0
            && s.stride == 0
            && h.stream_ptrs[0] == 0
            && h.stream_lens[0] == 0;
        let index_empty = !indexed || (h.indices_ptr == 0 && h.buffers.indices.is_none());
        if stream_empty && index_empty {
            return (None, None);
        }
    }
    let mut hot = hot.borrow_mut();
    let old = std::mem::take(&mut hot.buffers.streams[0]);
    hot.stream_ptrs[0] = 0;
    hot.stream_lens[0] = 0;
    if old.buffer.is_some() || old.offset != 0 || old.stride != 0 {
        hot.touch(10);
    }
    let stream = old.buffer;
    let indices = if indexed {
        hot.indices_ptr = 0;
        hot.buffers.indices.take()
    } else {
        None
    };
    if indices.is_some() {
        hot.touch(11);
    }
    (stream, indices)
}

pub(super) fn release_up_bindings(
    env: &mut ServiceEnv<'_>,
    stream: Option<Id>,
    indices: Option<Id>,
) {
    if stream.is_none() && indices.is_none() {
        return;
    }
    for id in [stream, indices].into_iter().flatten() {
        if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id) {
            super::destroy(env, dead);
        }
    }
}

fn submit(
    env: &mut ServiceEnv<'_>,
    this: u32,
    draw: fixed::Draw,
    up: Option<bool>,
) -> ServiceOutcome {
    let id = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    if let Some(indexed) = up {
        clear_up_bindings(env, this, indexed);
    }
    dispatch(env, id, Operation::Draw(draw))
}
#[win32(d3d9,name="IDirect3DDevice9::DrawPrimitive",level=implement)]
pub(super) fn draw(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    kind: i32,
    start: u32,
    count: u32,
) -> Outcome {
    crate::run_service_with(env, |env| draw_op(env, this.addr(), kind, start, count))
}
pub(super) fn draw_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    kind: i32,
    start: u32,
    count: u32,
) -> ServiceOutcome {
    if count == 0 {
        return ServiceOutcome::Return(
            fixed::empty_draw(env, this, kind).map_or_else(|e| e, |()| 0),
        );
    }
    dirty::flush_bound(env, this, move |env| {
        recording::bound(env, this, kind, count, start, |env| {
            fixed::prepare_bound(env, this, kind, count, start, None)
        })
    })
}
/// The captured order is relative to its first vertex. A base-vertex
/// change only moves the stream window, without changing any index.
#[derive(Clone)]
pub(super) struct Indices {
    pub first: u32,
    pub bytes: adv_device::gpu::IndexBytes,
}
impl Indices {
    pub(super) fn new(raw: impl Iterator<Item = u32>) -> Self {
        let mut first = u32::MAX;
        let mut bytes: adv_device::gpu::IndexBytes =
            raw.inspect(|&n| first = first.min(n)).collect();
        if first != 0 {
            bytes.rebase(first);
        }
        Self { first, bytes }
    }
}

pub(super) fn decode_indices_slice(
    state: &mut State,
    raw: &[u8],
    width: usize,
    minimum: u32,
    vertices: u32,
    base: i32,
) -> Result<Indices, u32> {
    let end = minimum
        .checked_add(vertices)
        .filter(|_| vertices > 0)
        .ok_or(INVALID)?;
    let cache = &mut state.indices;
    let mut indices = cache.capture(raw, width, || {
        let values = raw.chunks_exact(width).map(|word| match *word {
            [a, b] => u32::from(u16::from_le_bytes([a, b])),
            [a, b, c, d] => u32::from_le_bytes([a, b, c, d]),
            _ => unreachable!("index widths are two or four bytes"),
        });
        Indices::new(values)
    });
    let last = indices.first + indices.bytes.maximum().ok_or(INVALID)?;
    if indices.first < minimum || last >= end || last > 0x000f_ffff {
        return Err(INVALID);
    }
    indices.first = indices.first.checked_add_signed(base).ok_or(INVALID)?;
    Ok(indices)
}

fn decode_indices(
    env: &mut ServiceEnv<'_>,
    data: u64,
    format: i32,
    count: u32,
    minimum: u32,
    vertices: u32,
    base: i32,
) -> Result<Indices, u32> {
    let width = match format {
        101 => 2,
        102 => 4,
        _ => return Err(INVALID),
    };
    let bytes = count.checked_mul(width).ok_or(INVALID)?;
    env.vm
        .mem()
        .check_read(data, u64::from(bytes))
        .map_err(|_| INVALID)?;
    let mut owned;
    let raw = if let Some(raw) = env.vm.mem().shared_bytes(data, bytes as usize) {
        raw
    } else {
        owned = vec![0; bytes as usize];
        env.vm.mem().read(data, &mut owned).map_err(|_| INVALID)?;
        &owned
    };
    decode_indices_slice(
        env.ext.get_mut::<State>(),
        raw,
        width as usize,
        minimum,
        vertices,
        base,
    )
}
#[win32(d3d9,name="IDirect3DDevice9::DrawIndexedPrimitive",level=implement)]
pub(super) fn draw_indexed(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    kind: i32,
    base: i32,
    minimum: u32,
    vertices: u32,
    start: u32,
    count: u32,
) -> Outcome {
    crate::run_service_with(env, |env| {
        draw_indexed_op(
            env,
            this.addr(),
            kind,
            base,
            minimum,
            vertices,
            start,
            count,
        )
    })
}
pub(super) fn draw_indexed_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    kind: i32,
    base: i32,
    minimum: u32,
    vertices: u32,
    start: u32,
    count: u32,
) -> ServiceOutcome {
    if count == 0 {
        return ServiceOutcome::Return(
            fixed::empty_draw(env, this, kind).map_or_else(|e| e, |()| 0),
        );
    }
    dirty::flush_bound(env, this, move |env| {
        draw_indexed_body(env, this, kind, base, minimum, vertices, start, count)
    })
}
#[allow(clippy::too_many_arguments)]
fn draw_indexed_body(
    env: &mut ServiceEnv<'_>,
    this: u32,
    kind: i32,
    base: i32,
    minimum: u32,
    vertices: u32,
    start: u32,
    count: u32,
) -> ServiceOutcome {
    let result = (|| {
        if kind == 1 {
            return Err(INVALID);
        }
        let d = device(env, this).ok_or(INVALID)?;
        let Some(Payload::Buffer(b)) = com(env).get_identity(
            &env.services.objects,
            d.hot.borrow().buffers.indices.ok_or(INVALID)?,
        ) else {
            return Err(INVALID);
        };
        if b.kind != Kind::Index || b.locks != 0 {
            return Err(INVALID);
        }
        let width = if b.format == 101 { 2 } else { 4 };
        let length = fixed::primitive_length(kind, count)?;
        let first = start.checked_mul(width).ok_or(INVALID)?;
        if start
            .checked_add(length)
            .and_then(|v| v.checked_mul(width))
            .is_none_or(|end| end > b.len)
        {
            return Err(INVALID);
        }
        let indices = decode_indices(
            env,
            b.storage.checked_add(u64::from(first)).ok_or(INVALID)?,
            b.format,
            length,
            minimum,
            vertices,
            base,
        )?;
        Ok(indices)
    })();
    let indices = match result {
        Ok(indices) => indices,
        Err(error) => return ServiceOutcome::Return(error),
    };
    if super::programmable::active(env, this)
        || device(env, this)
            .is_some_and(|d| d.hot.borrow().buffers.frequencies[0] & INDEXED_DATA != 0)
    {
        return recording::indexed(env, this, (kind, count, &indices), |env| {
            super::programmable::prepare(env, this, kind, count, None, Some(&indices), 0)
        });
    }
    let result = fixed::prepare_bound(env, this, kind, count, 0, Some(&indices));
    match result {
        Ok(draw) => submit(env, this, draw, None),
        Err(error) => ServiceOutcome::Return(error),
    }
}
#[win32(d3d9,name="IDirect3DDevice9::DrawIndexedPrimitiveUP",level=implement)]
fn draw_indexed_up(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    kind: i32,
    minimum: u32,
    vertices: u32,
    count: u32,
    indices: GuestPtr<u8>,
    format: i32,
    data: GuestPtr<u8>,
    stride: u32,
) -> Outcome {
    crate::run_service_with(env, |env| {
        draw_indexed_up_op(
            env,
            this.addr(),
            kind,
            minimum,
            vertices,
            count,
            u64::from(indices.addr()),
            format,
            u64::from(data.addr()),
            stride,
        )
    })
}
pub(super) fn draw_indexed_up_op(
    env: &mut ServiceEnv<'_>,
    this: u32,
    kind: i32,
    minimum: u32,
    vertices: u32,
    count: u32,
    indices_addr: u64,
    format: i32,
    data: u64,
    stride: u32,
) -> ServiceOutcome {
    if count == 0 {
        if let Err(error) = fixed::empty_draw(env, this, kind) {
            return ServiceOutcome::Return(error);
        }
        clear_up_bindings(env, this, true);
        return ServiceOutcome::Return(0);
    }
    dirty::flush_bound(env, this, move |env| {
        let indices = (|| {
            if kind == 1 || data == 0 {
                return Err(INVALID);
            }
            let length = fixed::primitive_length(kind, count)?;
            decode_indices(env, indices_addr, format, length, minimum, vertices, 0)
        })();
        let indices = match indices {
            Ok(indices) => indices,
            Err(error) => return ServiceOutcome::Return(error),
        };
        recording::indexed_up(env, this, (kind, count, &indices), data, stride, |env| {
            fixed::prepare(env, this, kind, count, data, stride, Some(&indices))
        })
    })
}
pub(super) fn reset_bindings(env: &mut ServiceEnv<'_>, device: Id) {
    let Some(Payload::Device(device)) =
        com(env).get_identity_mut(&mut env.services.objects, device)
    else {
        return;
    };
    let bindings = {
        let mut hot = device.hot.borrow_mut();
        hot.stream_ptrs = [0; 16];
        hot.stream_lens = [0; 16];
        hot.indices_ptr = 0;
        hot.declaration_ptr = 0;
        std::mem::take(&mut hot.buffers)
    };
    release_bindings(env, bindings);
}
pub(super) fn has_outstanding_default(env: &ServiceEnv<'_>, device: Id) -> bool {
    let com = com(env);
    let Some(Payload::Device(d)) = com.get_identity(&env.services.objects, device) else {
        return false;
    };
    d.hot.borrow().children.values().any(|&id| {
        matches!(com.get_identity(&env.services.objects, id),
            Some(Payload::Buffer(buffer)) if buffer.pool == 0
                && com.references(&env.services.objects, id).is_some_and(|n| n != 0))
    })
}
