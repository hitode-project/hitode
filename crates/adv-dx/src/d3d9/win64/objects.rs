//! Microsoft x64 entries for Direct3D 9 child COM objects.
use super::*;
use crate::win64::{
    Call, Entry, Interface, Loan, bridge, entries, handle, in_storage, lend, mapped, reclaim,
};
use adv_abi::Handle;
use adv_abi::com::Iid;
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_abi::types::{
    D3DDISPLAYMODE, D3DDISPLAYMODEEX, D3DINDEXBUFFER_DESC, D3DSURFACE_DESC, D3DVERTEXBUFFER_DESC,
    RECT,
};
use adv_cpu::amd64::Access as Reach;

pub(super) fn lookup(name: &str) -> Option<Entry> {
    if name == "IDirect3DSwapChain9Ex::GetPresentStats" {
        return Some(|_| Ok(Outcome::Return(UNAVAILABLE)));
    }
    resource_table::lookup(name).or_else(|| other_table::lookup(name))
}

#[cfg(test)]
pub(super) fn method_tables() -> [&'static [&'static str]; 3] {
    [
        resource_table::METHODS,
        other_table::METHODS,
        &["IDirect3DSwapChain9Ex::GetPresentStats"],
    ]
}

macro_rules! resource_entries {
    ($($face:literal { $($method:ident => $handler:ident $(($($given:expr),+))?),* $(,)? })+) => {
        mod resource_table {
            use super::*;
            entries!(pub(super) fn lookup {
                $($face {
                    GetDevice => resource_device,
                    SetPrivateData => set_private_data,
                    GetPrivateData => get_private_data,
                    FreePrivateData => free_private_data,
                    SetPriority => set_priority,
                    GetPriority => get_priority,
                    PreLoad => preload,
                    GetType => resource_type,
                    $($method => $handler $(($($given),+))?,)*
                })+
            });
        }
    };
}

resource_entries! {
    "IDirect3DResource9" {}
    "IDirect3DBaseTexture9" {
        SetLOD => texture_set_lod,
        GetLOD => texture_get_lod,
        GetLevelCount => texture_level_count,
        SetAutoGenFilterType => set_auto_filter,
        GetAutoGenFilterType => get_auto_filter,
        GenerateMipSubLevels => generate_mips,
    }
    "IDirect3DTexture9" {
        QueryInterface => query_interface,
        AddRef => add_ref_entry,
        Release => release_entry,
        SetLOD => texture_set_lod,
        GetLOD => texture_get_lod,
        GetLevelCount => texture_level_count,
        SetAutoGenFilterType => set_auto_filter,
        GetAutoGenFilterType => get_auto_filter,
        GenerateMipSubLevels => generate_mips,
        GetSurfaceLevel => texture_surface_level,
        LockRect => texture_lock_rect,
        UnlockRect => texture_unlock_rect,
        AddDirtyRect => texture_add_dirty_rect,
    }
    "IDirect3DSurface9" {
        QueryInterface => query_interface,
        AddRef => add_ref_entry,
        Release => release_entry,
        GetContainer => surface_container,
        GetDesc => surface_desc,
        LockRect => surface_lock_rect,
        UnlockRect => surface_unlock_rect,
        GetDC => surface_get_dc,
        ReleaseDC => surface_release_dc,
    }
    "IDirect3DVertexBuffer9" {
        QueryInterface => query_interface,
        AddRef => add_ref_entry,
        Release => release_entry,
        Lock => buffer_lock(buffers::Kind::Vertex),
        Unlock => buffer_unlock(buffers::Kind::Vertex),
        GetDesc => vertex_buffer_desc,
    }
    "IDirect3DIndexBuffer9" {
        QueryInterface => query_interface,
        AddRef => add_ref_entry,
        Release => release_entry,
        Lock => buffer_lock(buffers::Kind::Index),
        Unlock => buffer_unlock(buffers::Kind::Index),
        GetDesc => index_buffer_desc,
    }
}

mod other_table {
    use super::*;
    entries!(pub(super) fn lookup {
        "IDirect3DVertexDeclaration9" {
            QueryInterface => query_interface,
            AddRef => add_ref_entry,
            Release => release_entry,
            GetDevice => declaration_device,
            GetDeclaration => declaration_elements,
        }
        "IDirect3DVertexShader9" {
            QueryInterface => query_interface,
            AddRef => add_ref_entry,
            Release => release_entry,
            GetDevice => shader_device(Stage::Vertex),
            GetFunction => shader_function(Stage::Vertex),
        }
        "IDirect3DPixelShader9" {
            QueryInterface => query_interface,
            AddRef => add_ref_entry,
            Release => release_entry,
            GetDevice => shader_device(Stage::Pixel),
            GetFunction => shader_function(Stage::Pixel),
        }
        "IDirect3DQuery9" {
            QueryInterface => query_interface,
            AddRef => add_ref_entry,
            Release => release_entry,
            GetDevice => query_device,
            GetType => query_type,
            GetDataSize => query_data_size,
            Issue => query_issue,
            GetData => query_get_data,
        }
        "IDirect3DStateBlock9" {
            QueryInterface => query_interface,
            AddRef => add_ref_entry,
            Release => release_entry,
            GetDevice => state_block_device,
        }
        "IDirect3DSwapChain9" {
            QueryInterface => query_interface,
            AddRef => add_ref_entry,
            Release => release_entry,
            GetFrontBufferData => chain_front_buffer_data,
            GetBackBuffer => chain_back_buffer,
            GetRasterStatus => chain_raster_status,
            GetDisplayMode => chain_display_mode,
            GetDevice => chain_device,
            GetPresentParameters => chain_present_parameters,
        }
        "IDirect3DSwapChain9Ex" {
            GetLastPresentCount => chain_last_present_count,
            GetDisplayModeEx => chain_display_mode_ex,
        }
    });
}

fn resource_device(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match resources::resource_device_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn resource_type(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(resources::resource_type(&mut call.env(), key(this)) as u32)
}

fn set_priority(call: &mut Call<'_>, (this, priority): (Interface, u32)) -> Outcome {
    Outcome::Return(resources::set_priority(
        &mut call.env(),
        key(this),
        priority,
    ))
}

fn get_priority(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(resources::get_priority(&mut call.env(), key(this)))
}

fn preload(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    resources::preload(&mut call.env(), key(this));
    Outcome::Return(0)
}

fn store_private64(
    call: &mut Call<'_>,
    pointer: u32,
    guid: Iid,
    value: resources::PrivateData,
) -> Outcome {
    let removed = {
        let env = &mut call.env();
        let Some((common, _)) = resources::common_mut(env, pointer) else {
            if let resources::PrivateData::Unknown64(unknown) = value {
                return call
                    .call_interface(unknown, 2, |_, _| Outcome::Return(INVALID))
                    .unwrap_or(Outcome::Return(INVALID));
            }
            return Outcome::Return(INVALID);
        };
        common.private.insert(guid, value)
    };
    if let Some(resources::PrivateData::Unknown64(old)) = removed {
        call.call_interface(old, 2, |_, _| Outcome::Return(0))
            .unwrap_or(Outcome::Return(INVALID))
    } else {
        Outcome::Return(0)
    }
}

fn set_private_data(
    call: &mut Call<'_>,
    (this, guid, data, size, flags): (Interface, GuestPtr64<Iid>, GuestPtr64<u8>, u32, u32),
) -> Outcome {
    let Ok(guid) = call.read(guid) else {
        return Outcome::Return(INVALID);
    };
    if resources::common(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    if flags & !1 != 0 {
        adv_abi::warn_unavailable(
            &mut call.env(),
            "IDirect3DResource9::SetPrivateData",
            "private data flags other than D3DSPD_IUNKNOWN are unsupported",
        );
        return Outcome::Return(UNAVAILABLE);
    }
    if flags == 1 {
        if size != 8 || data.is_null() {
            return Outcome::Return(INVALID);
        }
        let unknown = data.addr();
        call.call_interface(unknown, 1, move |call, _| {
            store_private64(
                call,
                this.0,
                guid,
                resources::PrivateData::Unknown64(unknown),
            )
        })
        .unwrap_or(Outcome::Return(INVALID))
    } else {
        let Ok(bytes) = call.array(data, u64::from(size)) else {
            return Outcome::Return(INVALID);
        };
        store_private64(call, this.0, guid, resources::PrivateData::Bytes(bytes))
    }
}

fn get_private_data(
    call: &mut Call<'_>,
    (this, guid, data, size): (Interface, GuestPtr64<Iid>, GuestPtr64<u8>, GuestPtr64<u32>),
) -> Outcome {
    let Ok(guid) = call.read(guid) else {
        return Outcome::Return(INVALID);
    };
    let value = {
        let env = call.env();
        let Some((common, _)) = resources::common(&env, this.0) else {
            return Outcome::Return(INVALID);
        };
        let Some(value) = common.private.get(&guid).cloned() else {
            return Outcome::Return(resources::NOT_FOUND);
        };
        value
    };
    let Ok(capacity) = call.read(size) else {
        return Outcome::Return(INVALID);
    };
    let needed = match &value {
        resources::PrivateData::Bytes(bytes) => bytes.len() as u32,
        resources::PrivateData::Unknown64(_) => 8,
        resources::PrivateData::Unknown(_) => 4,
    };
    if call.write(size, needed).is_err() {
        return Outcome::Return(INVALID);
    }
    if data.is_null() {
        return Outcome::Return(0);
    }
    if capacity < needed {
        return Outcome::Return(resources::MORE_DATA);
    }
    match value {
        resources::PrivateData::Bytes(bytes) => {
            Outcome::Return(call.write_bytes(data, &bytes).map_or(INVALID, |()| 0))
        }
        resources::PrivateData::Unknown64(unknown) => {
            if call.write(data.cast::<u64>(), unknown).is_err() {
                return Outcome::Return(INVALID);
            }
            call.call_interface(unknown, 1, |_, _| Outcome::Return(0))
                .unwrap_or(Outcome::Return(INVALID))
        }
        resources::PrivateData::Unknown(_) => Outcome::Return(INVALID),
    }
}

fn free_private_data(call: &mut Call<'_>, (this, guid): (Interface, GuestPtr64<Iid>)) -> Outcome {
    let Ok(guid) = call.read(guid) else {
        return Outcome::Return(INVALID);
    };
    let removed = {
        let env = &mut call.env();
        let Some((common, _)) = resources::common_mut(env, this.0) else {
            return Outcome::Return(INVALID);
        };
        common.private.remove(&guid)
    };
    match removed {
        Some(resources::PrivateData::Unknown64(unknown)) => call
            .call_interface(unknown, 2, |_, _| Outcome::Return(0))
            .unwrap_or(Outcome::Return(INVALID)),
        Some(resources::PrivateData::Bytes(_) | resources::PrivateData::Unknown(_)) => {
            Outcome::Return(0)
        }
        None => Outcome::Return(resources::NOT_FOUND),
    }
}

fn texture_set_lod(call: &mut Call<'_>, (this, lod): (Interface, u32)) -> Outcome {
    Outcome::Return(resources::texture_set_lod(&mut call.env(), key(this), lod))
}

fn texture_get_lod(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(resources::texture_get_lod(&mut call.env(), key(this)))
}

fn texture_level_count(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(resources::texture_levels(&mut call.env(), key(this)))
}

fn set_auto_filter(call: &mut Call<'_>, (this, filter): (Interface, i32)) -> Outcome {
    Outcome::Return(resources::set_auto_filter(
        &mut call.env(),
        key(this),
        filter,
    ))
}

fn get_auto_filter(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(resources::get_auto_filter(&mut call.env(), key(this)) as u32)
}

fn generate_mips(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    in_storage(call, |env| resources::generate_mips(env, key(this)))
}

fn texture_surface_level(
    call: &mut Call<'_>,
    (this, level, out): (Interface, u32, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match resources::texture_surface_op(&mut call.env(), this.0, level) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn texture_lock_rect(
    call: &mut Call<'_>,
    (this, level, out, rect, flags): (Interface, u32, GuestPtr64<u8>, GuestPtr64<RECT>, u32),
) -> Outcome {
    if resources::resource(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    let rect = if rect.is_null() {
        None
    } else {
        match call.read(rect) {
            Ok(rect) => Some(rect),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    in_storage(call, |env| {
        resources::texture_lock_op(
            env,
            this.0,
            level,
            readback::LockOutput::Win64(out),
            rect,
            flags,
        )
    })
}

fn texture_unlock_rect(call: &mut Call<'_>, (this, level): (Interface, u32)) -> Outcome {
    in_storage(call, |env| {
        if let Some(loan) = readback::surface_loan(env, this.0, Some(level)) {
            let _ = reclaim(env, loan.at, loan.length);
        }
        let outcome = resources::texture_unlock(env, key(this), level);
        restore_loan_on_error(env, this.0, Some(level), outcome)
    })
}

fn texture_add_dirty_rect(
    call: &mut Call<'_>,
    (this, rect): (Interface, GuestPtr64<RECT>),
) -> Outcome {
    if resources::resource(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    let rect = if rect.is_null() {
        None
    } else {
        match call.read(rect) {
            Ok(rect) => Some(rect),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    Outcome::Return(dirty::add_rect(&mut call.env(), this.0, rect))
}

fn surface_container(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let Ok(iid) = call.read(iid) else {
        return Outcome::Return(INVALID);
    };
    let pointer = match resources::surface_container_op(&mut call.env(), this.0, iid) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn surface_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DSURFACE_DESC>),
) -> Outcome {
    get(call, out, |env| {
        let r = resources::resource(env, this.0)?;
        (r.kind == resources::Kind::Surface).then_some(r.desc)
    })
}

fn surface_lock_rect(
    call: &mut Call<'_>,
    (this, out, rect, flags): (Interface, GuestPtr64<u8>, GuestPtr64<RECT>, u32),
) -> Outcome {
    if resources::resource(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    let rect = if rect.is_null() {
        None
    } else {
        match call.read(rect) {
            Ok(rect) => Some(rect),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    in_storage(call, |env| {
        readback::lock_op(
            env,
            this.0,
            readback::LockOutput::Win64(out),
            rect,
            flags,
            false,
        )
    })
}

fn surface_unlock_rect(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    in_storage(call, |env| {
        if let Some(loan) = readback::surface_loan(env, this.0, None) {
            let _ = reclaim(env, loan.at, loan.length);
        }
        let outcome = readback::unlock(env, key(this));
        restore_loan_on_error(env, this.0, None, outcome)
    })
}

fn restore_loan_on_error(
    env: &mut Env<'_>,
    this: u32,
    level: Option<u32>,
    outcome: Outcome,
) -> Outcome {
    match outcome {
        Outcome::Return(code) if code != 0 => {
            if let Some(loan) = readback::surface_loan(env, this, level) {
                let _ = lend(env, loan);
            }
            Outcome::Return(code)
        }
        Outcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                restore_loan_on_error(env, this, level, outcome)
            }),
        },
        other => other,
    }
}

fn surface_get_dc(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<Handle64>)) -> Outcome {
    in_storage(call, |env| {
        dc::get_op(env, key(this), dc::DcOutput::Win64(out))
    })
}

fn surface_release_dc(call: &mut Call<'_>, (this, hdc): (Interface, Handle64)) -> Outcome {
    in_storage(call, |env| dc::release(env, key(this), Handle(handle(hdc))))
}

const DISCARD: u32 = 0x2000;
const READ_ONLY: u32 = 0x10;

fn buffer_lock(
    call: &mut Call<'_>,
    kind: buffers::Kind,
    (this, offset, size, out, flags): (Interface, u32, u32, GuestPtr64<u64>, u32),
) -> Outcome {
    if call.check(out, Reach::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let result = bridge::with_storage(call, |env| {
        let (owner, at, length) = buffers::lock_op(env, this.0, kind, offset, size, flags)?;
        let loan = Loan {
            owner,
            at,
            length,
            read: flags & DISCARD == 0,
            written: flags & READ_ONLY == 0,
        };
        if lend(env, loan).is_err() {
            buffers::drop_lock(env, this.0);
            return Err(OUT_OF_MEMORY);
        }
        Ok((mapped(env, at), loan))
    });
    match result {
        Ok((wide, loan)) => {
            if call.write(out, wide).is_err() {
                bridge::with_storage(call, |env| {
                    let _ = reclaim(env, loan.at, loan.length);
                    buffers::drop_lock(env, this.0);
                });
                return Outcome::Return(INVALID);
            }
            Outcome::Return(0)
        }
        Err(OUT_OF_MEMORY) => {
            let _ = call.write(out, 0u64);
            Outcome::Return(OUT_OF_MEMORY)
        }
        Err(code) => Outcome::Return(code),
    }
}

fn buffer_unlock(call: &mut Call<'_>, kind: buffers::Kind, (this,): (Interface,)) -> Outcome {
    Outcome::Return(bridge::with_storage(call, |env| {
        if let Some(b) = buffers::buffer(env, this.0)
            && b.kind == kind
            && b.locks == 1
        {
            let _ = reclaim(env, b.storage, b.len);
        }
        buffers::unlock(env, this.0, kind)
    }))
}

fn vertex_buffer_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DVERTEXBUFFER_DESC>),
) -> Outcome {
    get(call, out, |env| buffers::vertex_desc_value(env, this.0))
}

fn index_buffer_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DINDEXBUFFER_DESC>),
) -> Outcome {
    get(call, out, |env| buffers::index_desc_value(env, this.0))
}

fn declaration_device(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match declaration::declaration_device_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn declaration_elements(
    call: &mut Call<'_>,
    (this, out, count): (Interface, GuestPtr64<u8>, GuestPtr64<u32>),
) -> Outcome {
    let (length, bytes) = {
        let env = call.env();
        let Some(d) = declaration::declaration(&env, this.0) else {
            return Outcome::Return(INVALID);
        };
        (d.elements.len() as u32, d.elements.concat())
    };
    if count.is_null() {
        return Outcome::Return(INVALID);
    }
    if !out.is_null() && call.write_bytes(out, &bytes).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(call.write(count, length).map_or(INVALID, |()| 0))
}

fn shader_device(
    call: &mut Call<'_>,
    stage: Stage,
    (this, out): (Interface, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match shaders::get_device_op(&mut call.env(), this.0, stage) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn shader_function(
    call: &mut Call<'_>,
    stage: Stage,
    (this, out, size): (Interface, GuestPtr64<u8>, GuestPtr64<u32>),
) -> Outcome {
    let bytes: Vec<u8> = {
        let env = call.env();
        let Some(s) = shaders::shader(&env, this.0).filter(|s| s.parsed.stage == stage) else {
            return Outcome::Return(INVALID);
        };
        s.parsed
            .bytecode()
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect()
    };
    let required = bytes.len() as u32;
    if call.check(size, Reach::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    if out.is_null() {
        return Outcome::Return(call.write(size, required).map_or(INVALID, |()| 0));
    }
    if call.write_bytes(out, &bytes).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(call.write(size, required).map_or(INVALID, |()| 0))
}

fn query_device(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match queries::get_device_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn query_type(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(queries::get_type(&mut call.env(), key(this)) as u32)
}

fn query_data_size(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(queries::data_size(&mut call.env(), key(this)))
}

fn query_issue(call: &mut Call<'_>, (this, flags): (Interface, u32)) -> Outcome {
    Outcome::Return(queries::issue(&mut call.env(), key(this), flags))
}

fn query_get_data(
    call: &mut Call<'_>,
    (this, out, bytes, flags): (Interface, GuestPtr64<u8>, u32, u32),
) -> Outcome {
    if bytes != 0 && call.range(out, bytes as usize, Reach::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    match queries::get_data_op(&mut call.env(), this.0, bytes, !out.is_null(), flags) {
        Ok(Some(value)) => Outcome::Return(
            call.write_bytes(out, &value.to_le_bytes()[..bytes as usize])
                .map_or(INVALID, |()| 0),
        ),
        Ok(None) => Outcome::Return(0),
        Err(code) => Outcome::Return(code),
    }
}

fn state_block_device(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match stateblocks::block_device_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn chain_front_buffer_data(
    call: &mut Call<'_>,
    (this, destination): (Interface, Interface),
) -> Outcome {
    in_storage(call, |env| {
        let Some((owner, target)) = swapchain::resolve(env, this.0) else {
            return Outcome::Return(INVALID);
        };
        readback::front_target(env, owner, target, key(destination))
    })
}

fn chain_back_buffer(
    call: &mut Call<'_>,
    (this, index, kind, out): (Interface, u32, i32, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = {
        let env = &mut call.env();
        let Some((owner, target)) = swapchain::resolve(env, this.0) else {
            return Outcome::Return(INVALID);
        };
        match resources::back_buffer_of_op(env, owner, target, index, kind) {
            Ok(pointer) => pointer,
            Err(code) => return Outcome::Return(code),
        }
    };
    write_interface(call, out, pointer)
}

fn chain_raster_status(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<[u32; 2]>),
) -> Outcome {
    in_storage(call, |env| {
        let Some((owner, _)) = swapchain::resolve(env, this.0) else {
            return Outcome::Return(INVALID);
        };
        pacing::raster_status_op(env, Some(owner), pacing::RasterOutput::Win64(out))
    })
}

fn chain_display_mode(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DDISPLAYMODE>),
) -> Outcome {
    status((|| {
        let mode = {
            let env = call.env();
            let (owner, _) = swapchain::resolve(&env, this.0).ok_or(INVALID)?;
            let device = com(&env)
                .canonical(&env.sys.objects, owner)
                .map(|p| p as u32)
                .ok_or(INVALID)?;
            capabilities::device_display_value(&env, device, 0)?
        };
        call.write(out, mode).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn chain_device(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = {
        let env = &mut call.env();
        let Some((owner, _)) = swapchain::resolve(env, this.0) else {
            return Outcome::Return(INVALID);
        };
        match child_device_op(env, owner) {
            Ok(pointer) => pointer,
            Err(code) => return Outcome::Return(code),
        }
    };
    write_interface(call, out, pointer)
}

fn chain_present_parameters(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<PresentParameters64>),
) -> Outcome {
    get(call, out, |env| {
        let (owner, target) = swapchain::resolve(env, this.0)?;
        let value = swapchain::chain(env, owner, target)?.parameters;
        Some(PresentParameters64::from_nine(value))
    })
}

fn chain_last_present_count(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> Outcome {
    get(call, out, |env| {
        let (owner, target) = swapchain::resolve(env, this.0)?;
        Some(swapchain::chain(env, owner, target)?.present_count)
    })
}

fn chain_display_mode_ex(
    call: &mut Call<'_>,
    (this, out, rotation): (Interface, GuestPtr64<D3DDISPLAYMODEEX>, GuestPtr64<u32>),
) -> Outcome {
    if out.is_null() {
        return Outcome::Return(INVALID);
    }
    let mode = {
        let env = call.env();
        if swapchain::resolve(&env, this.0).is_none() {
            return Outcome::Return(INVALID);
        }
        capabilities::mode_value(&env)
    };
    write_display_mode_ex(call, out, rotation, mode)
}
