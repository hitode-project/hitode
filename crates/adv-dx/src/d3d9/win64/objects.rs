//! Microsoft x64 entries for Direct3D 9 child COM objects.
use super::*;
use crate::win64::{Call, Entry, Interface, entries, handle};
use adv_abi::com::Iid;
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_abi::types::{
    D3DDISPLAYMODE, D3DDISPLAYMODEEX, D3DINDEXBUFFER_DESC, D3DSURFACE_DESC, D3DVERTEXBUFFER_DESC,
    RECT,
};
use adv_cpu::amd64::Access as Reach;
use adv_machine::ServiceOutcome;

pub(super) fn lookup(name: &str) -> Option<Entry> {
    if name == "IDirect3DSwapChain9Ex::GetPresentStats" {
        return Some(|_| Ok(ServiceOutcome::Return(UNAVAILABLE)));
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

fn resource_device(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u64>),
) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = match resources::resource_device_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn resource_type(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(resources::resource_type_op(&call.env(), this.0) as u32)
}

fn set_priority(call: &mut Call<'_>, (this, priority): (Interface, u32)) -> ServiceOutcome {
    ServiceOutcome::Return(resources::set_priority_op(
        &mut call.env(),
        this.0,
        priority,
    ))
}

fn get_priority(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(resources::get_priority_op(&call.env(), this.0))
}

fn preload(_call: &mut Call<'_>, (_this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(0)
}

fn store_private64(
    call: &mut Call<'_>,
    pointer: u32,
    guid: Iid,
    value: resources::PrivateData,
) -> ServiceOutcome {
    let removed = {
        let env = &mut call.env();
        let Some((common, _)) = resources::common_mut(env, pointer) else {
            if let resources::PrivateData::Unknown64(unknown) = value {
                return call
                    .call_interface(unknown, 2, |_, _| ServiceOutcome::Return(INVALID))
                    .unwrap_or(ServiceOutcome::Return(INVALID));
            }
            return ServiceOutcome::Return(INVALID);
        };
        common.private.insert(guid, value)
    };
    if let Some(resources::PrivateData::Unknown64(old)) = removed {
        call.call_interface(old, 2, |_, _| ServiceOutcome::Return(0))
            .unwrap_or(ServiceOutcome::Return(INVALID))
    } else {
        ServiceOutcome::Return(0)
    }
}

fn set_private_data(
    call: &mut Call<'_>,
    (this, guid, data, size, flags): (Interface, GuestPtr64<Iid>, GuestPtr64<u8>, u32, u32),
) -> ServiceOutcome {
    let Ok(guid) = call.read(guid) else {
        return ServiceOutcome::Return(INVALID);
    };
    if resources::common(&call.env(), this.0).is_none() {
        return ServiceOutcome::Return(INVALID);
    }
    if flags & !1 != 0 {
        adv_abi::warn_unavailable_service(
            &mut call.env(),
            "IDirect3DResource9::SetPrivateData",
            "private data flags other than D3DSPD_IUNKNOWN are unsupported",
        );
        return ServiceOutcome::Return(UNAVAILABLE);
    }
    if flags == 1 {
        if size != 8 || data.is_null() {
            return ServiceOutcome::Return(INVALID);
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
        .unwrap_or(ServiceOutcome::Return(INVALID))
    } else {
        let Ok(bytes) = call.array(data, u64::from(size)) else {
            return ServiceOutcome::Return(INVALID);
        };
        store_private64(call, this.0, guid, resources::PrivateData::Bytes(bytes))
    }
}

fn get_private_data(
    call: &mut Call<'_>,
    (this, guid, data, size): (Interface, GuestPtr64<Iid>, GuestPtr64<u8>, GuestPtr64<u32>),
) -> ServiceOutcome {
    let Ok(guid) = call.read(guid) else {
        return ServiceOutcome::Return(INVALID);
    };
    let value = {
        let env = call.env();
        let Some((common, _)) = resources::common(&env, this.0) else {
            return ServiceOutcome::Return(INVALID);
        };
        let Some(value) = common.private.get(&guid).cloned() else {
            return ServiceOutcome::Return(resources::NOT_FOUND);
        };
        value
    };
    let Ok(capacity) = call.read(size) else {
        return ServiceOutcome::Return(INVALID);
    };
    let needed = match &value {
        resources::PrivateData::Bytes(bytes) => bytes.len() as u32,
        resources::PrivateData::Unknown64(_) => 8,
        resources::PrivateData::Unknown(_) => 4,
    };
    if call.write(size, needed).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    if data.is_null() {
        return ServiceOutcome::Return(0);
    }
    if capacity < needed {
        return ServiceOutcome::Return(resources::MORE_DATA);
    }
    match value {
        resources::PrivateData::Bytes(bytes) => {
            ServiceOutcome::Return(call.write_bytes(data, &bytes).map_or(INVALID, |()| 0))
        }
        resources::PrivateData::Unknown64(unknown) => {
            if call.write(data.cast::<u64>(), unknown).is_err() {
                return ServiceOutcome::Return(INVALID);
            }
            call.call_interface(unknown, 1, |_, _| ServiceOutcome::Return(0))
                .unwrap_or(ServiceOutcome::Return(INVALID))
        }
        resources::PrivateData::Unknown(_) => ServiceOutcome::Return(INVALID),
    }
}

fn free_private_data(
    call: &mut Call<'_>,
    (this, guid): (Interface, GuestPtr64<Iid>),
) -> ServiceOutcome {
    let Ok(guid) = call.read(guid) else {
        return ServiceOutcome::Return(INVALID);
    };
    let removed = {
        let env = &mut call.env();
        let Some((common, _)) = resources::common_mut(env, this.0) else {
            return ServiceOutcome::Return(INVALID);
        };
        common.private.remove(&guid)
    };
    match removed {
        Some(resources::PrivateData::Unknown64(unknown)) => call
            .call_interface(unknown, 2, |_, _| ServiceOutcome::Return(0))
            .unwrap_or(ServiceOutcome::Return(INVALID)),
        Some(resources::PrivateData::Bytes(_) | resources::PrivateData::Unknown(_)) => {
            ServiceOutcome::Return(0)
        }
        None => ServiceOutcome::Return(resources::NOT_FOUND),
    }
}

fn texture_set_lod(call: &mut Call<'_>, (this, lod): (Interface, u32)) -> ServiceOutcome {
    ServiceOutcome::Return(resources::texture_set_lod_op(&mut call.env(), this.0, lod))
}

fn texture_get_lod(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(resources::texture_get_lod_op(&call.env(), this.0))
}

fn texture_level_count(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(resources::texture_levels_op(&call.env(), this.0))
}

fn set_auto_filter(call: &mut Call<'_>, (this, filter): (Interface, i32)) -> ServiceOutcome {
    ServiceOutcome::Return(resources::set_auto_filter_op(
        &mut call.env(),
        this.0,
        filter,
    ))
}

fn get_auto_filter(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(resources::get_auto_filter_op(&call.env(), this.0) as u32)
}

fn generate_mips(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    resources::generate_mips_op(&mut call.env(), this.0)
}

fn texture_surface_level(
    call: &mut Call<'_>,
    (this, level, out): (Interface, u32, GuestPtr64<u64>),
) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = match resources::texture_surface_op(&mut call.env(), this.0, level) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn texture_lock_rect(
    call: &mut Call<'_>,
    (this, level, out, rect, flags): (Interface, u32, GuestPtr64<u8>, GuestPtr64<RECT>, u32),
) -> ServiceOutcome {
    if resources::resource(&call.env(), this.0).is_none() {
        return ServiceOutcome::Return(INVALID);
    }
    let rect = if rect.is_null() {
        None
    } else {
        match call.read(rect) {
            Ok(rect) => Some(rect),
            Err(_) => return ServiceOutcome::Return(INVALID),
        }
    };
    resources::texture_lock_op(
        &mut call.env(),
        this.0,
        level,
        readback::LockOutput::Win64(out),
        rect,
        flags,
    )
}

fn texture_unlock_rect(call: &mut Call<'_>, (this, level): (Interface, u32)) -> ServiceOutcome {
    resources::texture_unlock_op(&mut call.env(), this.0, level)
}

fn texture_add_dirty_rect(
    call: &mut Call<'_>,
    (this, rect): (Interface, GuestPtr64<RECT>),
) -> ServiceOutcome {
    if resources::resource(&call.env(), this.0).is_none() {
        return ServiceOutcome::Return(INVALID);
    }
    let rect = if rect.is_null() {
        None
    } else {
        match call.read(rect) {
            Ok(rect) => Some(rect),
            Err(_) => return ServiceOutcome::Return(INVALID),
        }
    };
    ServiceOutcome::Return(dirty::add_rect(&mut call.env(), this.0, rect))
}

fn surface_container(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<Iid>, GuestPtr64<u64>),
) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let Ok(iid) = call.read(iid) else {
        return ServiceOutcome::Return(INVALID);
    };
    let pointer = match resources::surface_container_op(&mut call.env(), this.0, iid) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn surface_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DSURFACE_DESC>),
) -> ServiceOutcome {
    get(call, out, |env| {
        let r = resources::resource(env, this.0)?;
        (r.kind == resources::Kind::Surface).then_some(r.desc)
    })
}

fn surface_lock_rect(
    call: &mut Call<'_>,
    (this, out, rect, flags): (Interface, GuestPtr64<u8>, GuestPtr64<RECT>, u32),
) -> ServiceOutcome {
    if resources::resource(&call.env(), this.0).is_none() {
        return ServiceOutcome::Return(INVALID);
    }
    let rect = if rect.is_null() {
        None
    } else {
        match call.read(rect) {
            Ok(rect) => Some(rect),
            Err(_) => return ServiceOutcome::Return(INVALID),
        }
    };
    readback::lock_op(
        &mut call.env(),
        this.0,
        readback::LockOutput::Win64(out),
        rect,
        flags,
        false,
    )
}

fn surface_unlock_rect(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    readback::unlock_op(&mut call.env(), this.0)
}

fn surface_get_dc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<Handle64>),
) -> ServiceOutcome {
    dc::get_op(&mut call.env(), this.0, dc::DcOutput::Win64(out))
}

fn surface_release_dc(call: &mut Call<'_>, (this, hdc): (Interface, Handle64)) -> ServiceOutcome {
    dc::release_op(&mut call.env(), this.0, handle(hdc))
}

fn buffer_lock(
    call: &mut Call<'_>,
    kind: buffers::Kind,
    (this, offset, size, out, flags): (Interface, u32, u32, GuestPtr64<u64>, u32),
) -> ServiceOutcome {
    if call.check(out, Reach::Write).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    match buffers::lock_op(&mut call.env(), this.0, kind, offset, size, flags) {
        Ok((_, at, _)) => {
            if call.write(out, at).is_err() {
                buffers::drop_lock(&mut call.env(), this.0);
                return ServiceOutcome::Return(INVALID);
            }
            ServiceOutcome::Return(0)
        }
        Err(OUT_OF_MEMORY) => {
            let _ = call.write(out, 0u64);
            ServiceOutcome::Return(OUT_OF_MEMORY)
        }
        Err(code) => ServiceOutcome::Return(code),
    }
}

fn buffer_unlock(
    call: &mut Call<'_>,
    kind: buffers::Kind,
    (this,): (Interface,),
) -> ServiceOutcome {
    ServiceOutcome::Return(buffers::unlock(&mut call.env(), this.0, kind))
}

fn vertex_buffer_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DVERTEXBUFFER_DESC>),
) -> ServiceOutcome {
    get(call, out, |env| buffers::vertex_desc_value(env, this.0))
}

fn index_buffer_desc(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DINDEXBUFFER_DESC>),
) -> ServiceOutcome {
    get(call, out, |env| buffers::index_desc_value(env, this.0))
}

fn declaration_device(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u64>),
) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = match declaration::declaration_device_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn declaration_elements(
    call: &mut Call<'_>,
    (this, out, count): (Interface, GuestPtr64<u8>, GuestPtr64<u32>),
) -> ServiceOutcome {
    let (length, bytes) = {
        let env = call.env();
        let Some(d) = declaration::declaration(&env, this.0) else {
            return ServiceOutcome::Return(INVALID);
        };
        (d.elements.len() as u32, d.elements.concat())
    };
    if count.is_null() {
        return ServiceOutcome::Return(INVALID);
    }
    if !out.is_null() && call.write_bytes(out, &bytes).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    ServiceOutcome::Return(call.write(count, length).map_or(INVALID, |()| 0))
}

fn shader_device(
    call: &mut Call<'_>,
    stage: Stage,
    (this, out): (Interface, GuestPtr64<u64>),
) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = match shaders::get_device_op(&mut call.env(), this.0, stage) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn shader_function(
    call: &mut Call<'_>,
    stage: Stage,
    (this, out, size): (Interface, GuestPtr64<u8>, GuestPtr64<u32>),
) -> ServiceOutcome {
    let bytes: Vec<u8> = {
        let env = call.env();
        let Some(s) = shaders::shader(&env, this.0).filter(|s| s.parsed.stage == stage) else {
            return ServiceOutcome::Return(INVALID);
        };
        s.parsed
            .bytecode()
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect()
    };
    let required = bytes.len() as u32;
    if call.check(size, Reach::Write).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    if out.is_null() {
        return ServiceOutcome::Return(call.write(size, required).map_or(INVALID, |()| 0));
    }
    if call.write_bytes(out, &bytes).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    ServiceOutcome::Return(call.write(size, required).map_or(INVALID, |()| 0))
}

fn query_device(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = match queries::get_device_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn query_type(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(queries::get_type_op(&call.env(), this.0) as u32)
}

fn query_data_size(call: &mut Call<'_>, (this,): (Interface,)) -> ServiceOutcome {
    ServiceOutcome::Return(queries::data_size_op(&call.env(), this.0))
}

fn query_issue(call: &mut Call<'_>, (this, flags): (Interface, u32)) -> ServiceOutcome {
    ServiceOutcome::Return(queries::issue_op(&mut call.env(), this.0, flags))
}

fn query_get_data(
    call: &mut Call<'_>,
    (this, out, bytes, flags): (Interface, GuestPtr64<u8>, u32, u32),
) -> ServiceOutcome {
    if bytes != 0 && call.range(out, bytes as usize, Reach::Write).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    match queries::get_data_op(&mut call.env(), this.0, bytes, !out.is_null(), flags) {
        Ok(Some(value)) => ServiceOutcome::Return(
            call.write_bytes(out, &value.to_le_bytes()[..bytes as usize])
                .map_or(INVALID, |()| 0),
        ),
        Ok(None) => ServiceOutcome::Return(0),
        Err(code) => ServiceOutcome::Return(code),
    }
}

fn state_block_device(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u64>),
) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = match stateblocks::block_device_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return ServiceOutcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn chain_front_buffer_data(
    call: &mut Call<'_>,
    (this, destination): (Interface, Interface),
) -> ServiceOutcome {
    let env = &mut call.env();
    let Some((owner, target)) = swapchain::resolve(env, this.0) else {
        return ServiceOutcome::Return(INVALID);
    };
    readback::front_target(env, owner, target, destination.0)
}

fn chain_back_buffer(
    call: &mut Call<'_>,
    (this, index, kind, out): (Interface, u32, i32, GuestPtr64<u64>),
) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = {
        let env = &mut call.env();
        let Some((owner, target)) = swapchain::resolve(env, this.0) else {
            return ServiceOutcome::Return(INVALID);
        };
        match resources::back_buffer_of_op(env, owner, target, index, kind) {
            Ok(pointer) => pointer,
            Err(code) => return ServiceOutcome::Return(code),
        }
    };
    write_interface(call, out, pointer)
}

fn chain_raster_status(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<[u32; 2]>),
) -> ServiceOutcome {
    let env = &mut call.env();
    let Some((owner, _)) = swapchain::resolve(env, this.0) else {
        return ServiceOutcome::Return(INVALID);
    };
    pacing::raster_status_op(env, Some(owner), pacing::RasterOutput::Win64(out))
}

fn chain_display_mode(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<D3DDISPLAYMODE>),
) -> ServiceOutcome {
    status((|| {
        let mode = {
            let env = call.env();
            let (owner, _) = swapchain::resolve(&env, this.0).ok_or(INVALID)?;
            let device = com(&env)
                .canonical(&env.services.objects, owner)
                .map(|p| p as u32)
                .ok_or(INVALID)?;
            capabilities::device_display_value(&env, device, 0)?
        };
        call.write(out, mode).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn chain_device(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> ServiceOutcome {
    if call.write(out, 0u64).is_err() {
        return ServiceOutcome::Return(INVALID);
    }
    let pointer = {
        let env = &mut call.env();
        let Some((owner, _)) = swapchain::resolve(env, this.0) else {
            return ServiceOutcome::Return(INVALID);
        };
        match child_device_op(env, owner) {
            Ok(pointer) => pointer,
            Err(code) => return ServiceOutcome::Return(code),
        }
    };
    write_interface(call, out, pointer)
}

fn chain_present_parameters(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<PresentParameters64>),
) -> ServiceOutcome {
    get(call, out, |env| {
        let (owner, target) = swapchain::resolve(env, this.0)?;
        let value = swapchain::chain(env, owner, target)?.parameters;
        Some(PresentParameters64::from_nine(value))
    })
}

fn chain_last_present_count(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> ServiceOutcome {
    get(call, out, |env| {
        let (owner, target) = swapchain::resolve(env, this.0)?;
        Some(swapchain::chain(env, owner, target)?.present_count)
    })
}

fn chain_display_mode_ex(
    call: &mut Call<'_>,
    (this, out, rotation): (Interface, GuestPtr64<D3DDISPLAYMODEEX>, GuestPtr64<u32>),
) -> ServiceOutcome {
    if out.is_null() {
        return ServiceOutcome::Return(INVALID);
    }
    let mode = {
        let env = call.env();
        if swapchain::resolve(&env, this.0).is_none() {
            return ServiceOutcome::Return(INVALID);
        }
        capabilities::mode_value(&env)
    };
    write_display_mode_ex(call, out, rotation, mode)
}
