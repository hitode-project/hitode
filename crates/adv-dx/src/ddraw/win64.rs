//! Native Microsoft x64 entries for DirectDraw exports and COM interfaces.
//!
//! As in the registry, the methods of all versions of an interface go by the
//! name of the newest (`IDirectDraw7`, `IDirectDrawSurface7`,
//! `IDirectDrawClipper`, `IDirectDrawPalette`), plus `IDirectDraw::SetDisplayMode`.
#![allow(clippy::type_complexity)]
use super::{
    ALREADY_INITIALIZED, BltFx, ComState, IID_DDRAW7, INVALID, INVALID_CLIP_LIST, INVALID_OBJECT,
    Kind, MORE_DATA, NOT_FOUND, PrivateData, PrivateEntry, api, creation, front,
    front::{State, enumeration, extras, modes, palette},
    surface_version,
};
use crate::win64::{
    Call, Entry, Interface, Loan, SURFACES, entries, handle, holds_surfaces, in_storage,
    keep_pixels, lend, mapped, reclaim, retain_surfaces, wide_handle, with_call, with_storage,
};
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_abi::types::DDDEVICEIDENTIFIER2;
use adv_abi::{Env, Outcome};
use adv_cpu::amd64::Access;
use adv_device::surface::{Rect, SurfaceStore};
use std::collections::BTreeMap;

type Output = GuestPtr64<u64>;

const OUT_OF_MEMORY: u32 = 0x8007_000e;
const NO_AGGREGATION: u32 = 0x8004_0110;
const NOT_INITIALIZED: u32 = 0x8004_01f0;
const INVALID_DIRECTDRAW_GUID: u32 = 0x8876_0231;
const VERTICAL_BLANK_IN_PROGRESS: u32 = 0x8876_0219;
const UNSUPPORTED: u32 = 0x8000_4001;
const REGION_TOO_SMALL: u32 = 0x8876_0236;
const EXPIRED: u32 = 0x8876_02b3;

pub(crate) fn lookup(name: &str) -> Option<Entry> {
    match name {
        "DirectDrawCreate" => Some(|call| {
            let args = call.arguments()?;
            Ok(dd_create(call, args))
        }),
        "DirectDrawCreateEx" => Some(|call| {
            let args = call.arguments()?;
            Ok(dd_create_ex(call, args))
        }),
        "DirectDrawCreateClipper" => Some(|call| {
            let args = call.arguments()?;
            Ok(dd_create_clipper(call, args))
        }),
        "DirectDrawEnumerateA" => Some(|call| {
            let args = call.arguments()?;
            Ok(dd_enumerate(call, false, args))
        }),
        "DirectDrawEnumerateW" => Some(|call| {
            let args = call.arguments()?;
            Ok(dd_enumerate(call, true, args))
        }),
        "DirectDrawEnumerateExA" => Some(|call| {
            let args = call.arguments()?;
            Ok(dd_enumerate_ex(call, false, args))
        }),
        "DirectDrawEnumerateExW" => Some(|call| {
            let args = call.arguments()?;
            Ok(dd_enumerate_ex(call, true, args))
        }),
        "GetSurfaceFromDC" => Some(|call| {
            let args = call.arguments()?;
            Ok(get_surface_from_dc_export(call, args))
        }),
        "IDirectDraw::SetDisplayMode" => Some(|call| {
            let args = call.arguments()?;
            Ok(dd_set_display_mode_old(call, args))
        }),
        method => {
            if let Some(entry) = methods(method) {
                return Some(entry);
            }
            #[cfg(feature = "gpu")]
            if let Some(entry) = palette_entries::lookup(method) {
                return Some(entry);
            }
            None
        }
    }
}

entries!(fn methods {
    "IDirectDraw7" {
        QueryInterface => dd_query,
        AddRef => dd_add_ref,
        Release => dd_release,
        Compact => dd_simple(api::COMPACT),
        CreateClipper => dd_create_clipper_method,
        CreatePalette => dd_create_palette,
        CreateSurface => dd_create_surface,
        DuplicateSurface => dd_duplicate_surface,
        EnumDisplayModes => dd_enum_display_modes,
        EnumSurfaces => dd_enum_surfaces,
        FlipToGDISurface => dd_simple(api::FLIP_TO_GDI),
        GetCaps => dd_get_caps,
        GetDisplayMode => dd_get_display_mode,
        GetFourCCCodes => dd_get_fourcc_codes,
        GetGDISurface => dd_get_gdi_surface,
        GetMonitorFrequency => dd_get_monitor_frequency,
        GetScanLine => dd_get_scan_line,
        GetVerticalBlankStatus => dd_get_vertical_blank_status,
        Initialize => dd_initialize,
        RestoreDisplayMode => dd_simple(api::RESTORE_MODE),
        SetCooperativeLevel => dd_set_cooperative_level,
        SetDisplayMode => dd_set_display_mode,
        WaitForVerticalBlank => dd_wait_for_vertical_blank,
        GetAvailableVidMem => dd_get_available_vid_mem,
        GetSurfaceFromDC => dd_get_surface_from_dc,
        RestoreAllSurfaces => dd_simple(api::RESTORE_ALL_SURFACES),
        TestCooperativeLevel => dd_simple(api::TEST_COOPERATIVE_LEVEL),
        GetDeviceIdentifier => dd_get_device_identifier,
        StartModeTest => dd_start_mode_test,
        EvaluateMode => dd_evaluate_mode,
    }
    "IDirectDrawSurface7" {
        QueryInterface => surf_query,
        AddRef => surf_add_ref,
        Release => surf_release,
        AddAttachedSurface => surf_add_attached,
        AddOverlayDirtyRect => surf_unavailable("IDirectDrawSurface7::AddOverlayDirtyRect", "DirectDraw hardware overlays are unsupported"),
        Blt => surf_blt,
        BltBatch => surf_unavailable_4("IDirectDrawSurface7::BltBatch", "DirectDraw batch blitting is unsupported"),
        BltFast => surf_blt_fast,
        DeleteAttachedSurface => surf_delete_attached,
        EnumAttachedSurfaces => surf_enum_attached,
        EnumOverlayZOrders => surf_unavailable_4("IDirectDrawSurface7::EnumOverlayZOrders", "DirectDraw hardware overlays are unsupported"),
        Flip => surf_flip,
        GetAttachedSurface => surf_get_attached,
        GetBltStatus => surf_word(api::GET_BLT_STATUS),
        GetCaps => surf_get_caps,
        GetClipper => surf_get_clipper,
        GetColorKey => surf_get_color_key,
        GetDC => surf_get_dc,
        GetFlipStatus => surf_word(api::GET_FLIP_STATUS),
        GetOverlayPosition => surf_unavailable_3("IDirectDrawSurface7::GetOverlayPosition", "DirectDraw hardware overlays are unsupported"),
        GetPalette => surf_get_palette,
        GetPixelFormat => surf_get_pixel_format,
        GetSurfaceDesc => surf_get_desc,
        Initialize => surf_initialize,
        IsLost => surf_simple(api::IS_LOST),
        Lock => surf_lock,
        ReleaseDC => surf_release_dc,
        Restore => surf_simple(api::RESTORE),
        SetClipper => surf_set_clipper,
        SetColorKey => surf_set_color_key,
        SetOverlayPosition => surf_unavailable_3("IDirectDrawSurface7::SetOverlayPosition", "DirectDraw hardware overlays are unsupported"),
        SetPalette => surf_set_palette,
        Unlock => surf_unlock,
        UpdateOverlay => surf_unavailable_6("IDirectDrawSurface7::UpdateOverlay", "DirectDraw hardware overlays are unsupported"),
        UpdateOverlayDisplay => surf_unavailable_2("IDirectDrawSurface7::UpdateOverlayDisplay", "DirectDraw hardware overlays are unsupported"),
        UpdateOverlayZOrder => surf_unavailable_3("IDirectDrawSurface7::UpdateOverlayZOrder", "DirectDraw hardware overlays are unsupported"),
        GetDDInterface => surf_get_dd_interface,
        PageLock => surf_word(api::PAGE_LOCK),
        PageUnlock => surf_word(api::PAGE_UNLOCK),
        SetSurfaceDesc => surf_set_desc,
        SetPrivateData => surf_set_private_data,
        GetPrivateData => surf_get_private_data,
        FreePrivateData => surf_free_private_data,
        GetUniquenessValue => surf_get_uniqueness,
        ChangeUniquenessValue => surf_simple(api::CHANGE_UNIQUENESS),
        SetPriority => surf_set_priority,
        GetPriority => surf_get_priority,
        SetLOD => surf_set_lod,
        GetLOD => surf_get_lod,
    }
    "IDirectDrawClipper" {
        QueryInterface => clip_query,
        AddRef => clip_add_ref,
        Release => clip_release,
        GetClipList => clip_get_clip_list,
        GetHWnd => clip_get_hwnd,
        Initialize => clip_initialize,
        IsClipListChanged => clip_is_clip_list_changed,
        SetClipList => clip_set_clip_list,
        SetHWnd => clip_set_hwnd,
    }
});

#[cfg(feature = "gpu")]
mod palette_entries {
    use super::*;
    entries!(pub(super) fn lookup {
        "IDirectDrawPalette" {
            QueryInterface => pal_query,
            AddRef => pal_add_ref,
            Release => pal_release,
            GetCaps => pal_get_caps,
            GetEntries => pal_get_entries,
            Initialize => pal_initialize,
            SetEntries => pal_set_entries,
        }
    });
}

// ---------------------------------------------------------------------------
// Helpers: receiver validation, pixel loans, and private-release draining
// ---------------------------------------------------------------------------

fn object_info(env: &Env<'_>, this: Interface) -> Option<(Kind, u8, bool, u64)> {
    let draw = &env.ext.try_get::<State>()?.draw;
    let obj = draw.com?.get::<ComState>(&env.sys.objects, this.0.into())?;
    Some((
        obj.kind,
        obj.version(this.0),
        obj.initialized,
        obj.device_id,
    ))
}

fn require_device(env: &Env<'_>, this: Interface, need_init: bool) -> Result<(u8, u64), u32> {
    let Some((Kind::Device, version, initialized, device_id)) = object_info(env, this) else {
        return Err(INVALID_OBJECT);
    };
    if need_init && !initialized {
        return Err(NOT_INITIALIZED);
    }
    Ok((version, device_id))
}

fn require_surface(env: &Env<'_>, this: Interface) -> Result<(u32, u8), u32> {
    let Some((Kind::Surface(sid), version, _, _)) = object_info(env, this) else {
        return Err(INVALID_OBJECT);
    };
    Ok((sid, version))
}

fn require_clipper(env: &Env<'_>, this: Interface) -> Result<(), u32> {
    match object_info(env, this) {
        Some((Kind::Clipper, _, _, _)) => Ok(()),
        _ => Err(INVALID_OBJECT),
    }
}

fn locked_loan(env: &Env<'_>, this: u32) -> Option<(u32, Loan)> {
    let draw = &env.ext.get::<State>().draw;
    let id = draw.surface_id(&env.sys.objects, this)?;
    let surface = env.ext.get::<SurfaceStore>().get(id)?;
    let (area, readonly) = surface.locked?;
    let row = surface.format.row_bytes(area.w);
    let loan = Loan {
        owner: SURFACES,
        at: surface.row(area.x, area.y) as u32,
        length: area.h.checked_sub(1)? * surface.pitch + row,
        read: true,
        written: !readonly,
    };
    Some((id, loan))
}

fn forget_unused(env: &mut Env<'_>) {
    if !holds_surfaces(env.ext) {
        return;
    }
    let Some(state) = env.ext.try_get::<State>() else {
        return;
    };
    let Some(store) = env.ext.try_get::<SurfaceStore>() else {
        return;
    };
    let mut used = Vec::new();
    let mut locked = Vec::new();
    let ids = state.draw.surface_objects.keys();
    for surface in ids.filter_map(|&id| store.get(id)) {
        let start = surface.row(0, 0) as u32;
        let area = start..=start.saturating_add(surface.pitch * surface.height);
        if surface.locked.is_some() {
            locked.push(area.clone());
        }
        used.push(area);
    }
    let within = |areas: &[std::ops::RangeInclusive<u32>], at: u32| {
        areas.iter().any(|area| area.contains(&at))
    };
    retain_surfaces(
        env.ext,
        |pixels| within(&used, pixels),
        |at| within(&locked, at),
    );
}

fn finish_private_releases64(call: &mut Call<'_>, outcome: Outcome) -> Outcome {
    loop {
        let dc = call
            .env()
            .ext
            .try_get_mut::<State>()
            .and_then(|s| s.draw.discarded_dcs.pop());
        let Some(dc) = dc else {
            break;
        };
        let env = &mut call.env();
        (env.ext.get::<State>().provider.dc.discard)(env, dc);
    }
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
                with_call(env, move |call| finish_private_releases64(call, outcome))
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
                with_call(env, move |call| finish_private_releases64(call, outcome))
            }),
        },
        Outcome::Defer { then } => Outcome::defer(move |env| {
            let outcome = then(env);
            with_call(env, move |call| finish_private_releases64(call, outcome))
        }),
        outcome => {
            let pointer = call
                .env()
                .ext
                .try_get_mut::<State>()
                .and_then(|s| s.draw.private_releases.pop());
            let Some(pointer) = pointer else {
                forget_unused(&mut call.env());
                return outcome;
            };
            let code = call
                .read(GuestPtr64::<u64>::new(pointer))
                .ok()
                .filter(|&vt| vt != 0)
                .and_then(|vt| call.read(GuestPtr64::<u64>::new(vt.wrapping_add(16))).ok());
            match code {
                Some(code) => call.enter_guest_at(code, None, &[pointer], move |call, _| {
                    finish_private_releases64(call, outcome)
                }),
                None => finish_private_releases64(call, outcome),
            }
        }
    }
}

fn check_out_writable(call: &mut Call<'_>, out: Output) -> Result<(), u32> {
    if out.is_null() || call.check(out, Access::Write).is_err() {
        return Err(INVALID);
    }
    Ok(())
}

fn read_desc64(call: &mut Call<'_>, at: GuestPtr64<u8>, expected: u32) -> Result<Vec<u8>, u32> {
    if at.is_null() {
        return Err(INVALID);
    }
    let len = call.read(at.cast::<u32>()).map_err(|_| INVALID)?;
    if len != expected {
        return Err(INVALID);
    }
    let mut raw = vec![0u8; expected as usize];
    call.read_bytes(at, &mut raw).map_err(|_| INVALID)?;
    Ok(raw)
}

fn read_any_desc64_size(call: &mut Call<'_>, at: GuestPtr64<u8>) -> Result<u32, u32> {
    if at.is_null() {
        return Err(INVALID);
    }
    let len = call.read(at.cast::<u32>()).map_err(|_| INVALID)?;
    if !matches!(len, 120 | 136) {
        return Err(INVALID);
    }
    Ok(len)
}

fn read_opt_rect(call: &mut Call<'_>, at: GuestPtr64<[i32; 4]>) -> Result<Option<[i32; 4]>, u32> {
    if at.is_null() {
        return Ok(None);
    }
    call.read(at).map(Some).map_err(|_| INVALID)
}

// ---------------------------------------------------------------------------
// Exports
// ---------------------------------------------------------------------------

fn dd_create_common(
    call: &mut Call<'_>,
    guid: u64,
    out: Output,
    iid: Option<GuestPtr64<[u8; 16]>>,
    outer: u64,
    version: u8,
) -> Outcome {
    if outer != 0 {
        return Outcome::Return(NO_AGGREGATION);
    }
    if out.is_null() {
        return Outcome::Return(INVALID);
    }
    if let Some(iid) = iid
        && (iid.is_null() || call.read(iid).ok() != Some(IID_DDRAW7))
    {
        return Outcome::Return(INVALID);
    }
    if call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    if !matches!(guid, 0..=2) {
        let Ok(selector) = call.read(GuestPtr64::<[u8; 16]>::new(guid)) else {
            return Outcome::Return(INVALID);
        };
        if selector != [0; 16] {
            return Outcome::Return(INVALID_DIRECTDRAW_GUID);
        }
    }
    let created = with_storage(call, |env| {
        front::run_decoded(env, None, |state, store, objects, mem| {
            state.draw.create_device_op(objects, store, version, mem)
        })
    });
    match created {
        Ok((Ok(ptr), completed)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            finish_private_releases64(call, completed.unwrap_or(Outcome::Return(0)))
        }
        Ok((Err(hr), _)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn dd_create(call: &mut Call<'_>, (guid, out, outer): (u64, Output, u64)) -> Outcome {
    dd_create_common(call, guid, out, None, outer, 1)
}

fn dd_create_ex(
    call: &mut Call<'_>,
    (guid, out, iid, outer): (u64, Output, GuestPtr64<[u8; 16]>, u64),
) -> Outcome {
    dd_create_common(call, guid, out, Some(iid), outer, 7)
}

fn dd_create_clipper(call: &mut Call<'_>, (flags, out, outer): (u32, Output, u64)) -> Outcome {
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    if flags != 0 || outer != 0 {
        return Outcome::Return(INVALID);
    }
    let created = with_storage(call, |env| {
        front::run_decoded(env, None, |state, store, objects, mem| {
            state.draw.create_clipper_op(objects, store, mem)
        })
    });
    match created {
        Ok((Ok(ptr), completed)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            finish_private_releases64(call, completed.unwrap_or(Outcome::Return(0)))
        }
        Ok((Err(hr), _)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn enumerate_devices(
    call: &mut Call<'_>,
    callback: u64,
    context: u64,
    wide: bool,
    extended: bool,
) -> Outcome {
    if callback == 0
        || call
            .range(GuestPtr64::<u8>::new(callback), 1, Access::Execute)
            .is_err()
    {
        return Outcome::Return(INVALID);
    }
    let encode = |text: &str| -> Vec<u8> {
        if wide {
            text.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect()
        } else {
            [text.as_bytes(), &[0]].concat()
        }
    };
    let description = encode(enumeration::DESCRIPTION);
    let driver = encode(enumeration::DRIVER);
    let total = (description.len() + driver.len()) as u64;
    let Some(scratch) = call.rsp().checked_sub(total).map(|p| p & !15) else {
        return Outcome::Return(INVALID);
    };
    let desc_at = scratch;
    let drv_at = scratch + description.len() as u64;
    if call
        .write_bytes(GuestPtr64::new(desc_at), &description)
        .is_err()
        || call.write_bytes(GuestPtr64::new(drv_at), &driver).is_err()
    {
        return Outcome::Return(INVALID);
    }
    let mut args = vec![0u64, desc_at, drv_at, context];
    if extended {
        args.push(0);
    }
    call.enter_guest_at(callback, Some(scratch), &args, |_, _| Outcome::Return(0))
}

fn dd_enumerate(call: &mut Call<'_>, wide: bool, (callback, context): (u64, u64)) -> Outcome {
    enumerate_devices(call, callback, context, wide, false)
}

fn dd_enumerate_ex(
    call: &mut Call<'_>,
    wide: bool,
    (callback, context, flags): (u64, u64, u32),
) -> Outcome {
    if flags & !0x7 != 0 {
        return Outcome::Return(INVALID);
    }
    enumerate_devices(call, callback, context, wide, true)
}

fn get_surface_from_dc_export(
    call: &mut Call<'_>,
    (hdc, out_surface, out_driver_dc): (Handle64, Output, GuestPtr64<Handle64>),
) -> Outcome {
    if check_out_writable(call, out_surface).is_err()
        || call.write(out_surface, 0).is_err()
        || out_driver_dc.is_null()
        || call.write(out_driver_dc, Handle64(0)).is_err()
    {
        return Outcome::Return(INVALID);
    }
    let dc = handle(hdc);
    let found = with_storage(call, |env| extras::leased_surface_ptr(env, dc, 1));
    match found {
        Ok(Ok(ptr)) => {
            if call.write(out_surface, u64::from(ptr)).is_err()
                || call.write(out_driver_dc, wide_handle(dc)).is_err()
            {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            Outcome::Return(0)
        }
        Ok(Err(hr)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

// ---------------------------------------------------------------------------
// Shared IUnknown helpers
// ---------------------------------------------------------------------------

fn com_query(
    call: &mut Call<'_>,
    this: Interface,
    iid: GuestPtr64<[u8; 16]>,
    out: Output,
    check_kind: fn(Kind) -> bool,
) -> Outcome {
    let valid = object_info(&call.env(), this).is_some_and(|(k, ..)| check_kind(k));
    if !valid {
        return Outcome::Return(INVALID_OBJECT);
    }
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    if iid.is_null() {
        return Outcome::Return(INVALID);
    }
    let Ok(iid) = call.read(iid) else {
        return Outcome::Return(INVALID);
    };
    let result = {
        let env = &mut call.env();
        let draw = &mut env.ext.get_mut::<State>().draw;
        draw.query_op(&mut env.sys.objects, this.0, iid)
    };
    match result {
        Ok(ptr) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            Outcome::Return(0)
        }
        Err(hr) => Outcome::Return(hr),
    }
}

fn com_add_ref(call: &mut Call<'_>, this: Interface, check_kind: fn(Kind) -> bool) -> Outcome {
    let env = &mut call.env();
    if !object_info(env, this).is_some_and(|(k, ..)| check_kind(k)) {
        return Outcome::Return(0);
    }
    let count = env
        .ext
        .get::<State>()
        .draw
        .com
        .and_then(|com| com.add_ref::<ComState>(&mut env.sys.objects, this.0.into()))
        .unwrap_or(0);
    Outcome::Return(count)
}

fn com_release(call: &mut Call<'_>, this: Interface, check_kind: fn(Kind) -> bool) -> Outcome {
    let is_device = check_kind(Kind::Device);
    let device_modern = {
        let env = &call.env();
        if !object_info(env, this).is_some_and(|(k, ..)| check_kind(k)) {
            return Outcome::Return(0);
        }
        if is_device {
            env.ext
                .get::<State>()
                .draw
                .com
                .and_then(|com| com.get::<ComState>(&env.sys.objects, this.0.into()))
                .filter(|o| matches!(o.kind, Kind::Device))
                .map(|o| o.modern)
        } else {
            None
        }
    };
    let outcome = in_storage(call, |env| {
        let res = front::run_decoded(env, None, |state, store, objects, _| {
            Ok(state.draw.release_com(objects, store, this.0))
        });
        match res {
            Ok((refs, _)) => {
                if let Some(device) = device_modern
                    && refs == 0
                {
                    State::clear_released_device(env, device);
                }
                Outcome::Return(refs)
            }
            Err(error) => error.outcome(env),
        }
    });
    finish_private_releases64(call, outcome)
}

// ---------------------------------------------------------------------------
// IDirectDraw7
// ---------------------------------------------------------------------------

fn dd_query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<[u8; 16]>, Output),
) -> Outcome {
    com_query(call, this, iid, out, |k| matches!(k, Kind::Device))
}

fn dd_add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    com_add_ref(call, this, |k| matches!(k, Kind::Device))
}

fn dd_release(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    com_release(call, this, |k| matches!(k, Kind::Device))
}

fn dd_simple(call: &mut Call<'_>, id: u32, (this,): (Interface,)) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| front::call(env, id, &[this.0]));
    finish_private_releases64(call, outcome)
}

fn dd_initialize(call: &mut Call<'_>, (this, guid): (Interface, u64)) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, false) {
        return Outcome::Return(hr);
    }
    if !matches!(guid, 0..=2)
        && call
            .range(GuestPtr64::<u8>::new(guid), 16, Access::Read)
            .is_err()
    {
        return Outcome::Return(INVALID);
    }
    let word = if guid == 0 { 0 } else { 1 };
    let outcome = in_storage(call, |env| {
        front::call(env, api::INITIALIZE, &[this.0, word])
    });
    finish_private_releases64(call, outcome)
}

fn dd_set_cooperative_level(
    call: &mut Call<'_>,
    (this, hwnd, flags): (Interface, Handle64, u32),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| {
        front::call(env, api::COOPERATIVE, &[this.0, handle(hwnd), flags])
    });
    finish_private_releases64(call, outcome)
}

fn dd_set_display_mode(
    call: &mut Call<'_>,
    (this, w, h, bpp, refresh, flags): (Interface, u32, u32, u32, u32, u32),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| {
        front::call(env, api::DISPLAY_MODE, &[this.0, w, h, bpp, refresh, flags])
    });
    finish_private_releases64(call, outcome)
}

fn dd_set_display_mode_old(
    call: &mut Call<'_>,
    (this, w, h, bpp): (Interface, u32, u32, u32),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| {
        front::call(env, api::DISPLAY_MODE_OLD, &[this.0, w, h, bpp])
    });
    finish_private_releases64(call, outcome)
}

fn dd_create_clipper_method(
    call: &mut Call<'_>,
    (this, flags, out, outer): (Interface, u32, Output, u64),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    if flags != 0 || outer != 0 {
        return Outcome::Return(INVALID);
    }
    let created = with_storage(call, |env| {
        front::run_decoded(env, None, |state, store, objects, mem| {
            state.draw.create_clipper_op(objects, store, mem)
        })
    });
    match created {
        Ok((Ok(ptr), completed)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            finish_private_releases64(call, completed.unwrap_or(Outcome::Return(0)))
        }
        Ok((Err(hr), _)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn dd_create_palette(
    call: &mut Call<'_>,
    (this, flags, entries_ptr, out, outer): (Interface, u32, GuestPtr64<u8>, Output, u64),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let has_palette = call.env().ext.get::<State>().draw.palette_table != 0;
    if !has_palette {
        adv_abi::warn_unavailable(
            &mut call.env(),
            "IDirectDraw7::CreatePalette",
            "DirectDraw palette objects are unsupported",
        );
        return Outcome::Return(UNSUPPORTED);
    }
    if outer != 0 {
        return Outcome::Return(NO_AGGREGATION);
    }
    if entries_ptr.is_null() {
        return Outcome::Return(INVALID);
    }
    let mut raw = [0u8; 1024];
    if call.read_bytes(entries_ptr, &mut raw).is_err() {
        return Outcome::Return(INVALID);
    }
    let entries: [[u8; 4]; 256] = bytemuck::pod_read_unaligned(&raw);
    let created = with_storage(call, |env| {
        palette::create_palette_op(env, this.0, flags, entries, false)
    });
    match created {
        Ok(Ok(ptr)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    palette::release(&state.draw, &mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            Outcome::Return(0)
        }
        Ok(Err(hr)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn dd_create_surface(
    call: &mut Call<'_>,
    (this, desc_ptr, out, outer): (Interface, GuestPtr64<u8>, Output, u64),
) -> Outcome {
    let (version, _) = match require_device(&call.env(), this, true) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let expected = if version < 4 { 120 } else { 136 };
    let Ok(raw) = read_desc64(call, desc_ptr, expected) else {
        return Outcome::Return(INVALID);
    };
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let mut d = creation::Described::parse64(&raw);
    if d.flags & creation::DDSD_LPSURFACE != 0 && d.memory != 0 {
        let Some(bytes) = u64::from(d.pitch).checked_mul(u64::from(d.height)) else {
            return Outcome::Return(INVALID);
        };
        if bytes != 0 {
            let Ok(len) = usize::try_from(bytes) else {
                return Outcome::Return(INVALID);
            };
            if call
                .range(GuestPtr64::<u8>::new(d.memory), len, Access::Write)
                .is_err()
            {
                return Outcome::Return(INVALID);
            }
            let narrow = keep_pixels(call.env().ext, d.memory, bytes);
            if narrow == u32::MAX {
                return Outcome::Return(INVALID);
            }
            d.memory = u64::from(narrow);
        }
    }
    let created = with_storage(call, |env| {
        if let Err(hr) = front::reserve_surface_desc(env, &d) {
            return Ok((Err(hr), None));
        }
        front::run_decoded(env, None, |state, store, objects, mem| {
            state
                .draw
                .create_surface_op(objects, store, this.0, d, outer != 0, mem)
        })
    });
    match created {
        Ok((Ok(ptr), completed)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            finish_private_releases64(call, completed.unwrap_or(Outcome::Return(0)))
        }
        Ok((Err(hr), _)) => {
            forget_unused(&mut call.env());
            Outcome::Return(hr)
        }
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn dd_duplicate_surface(
    call: &mut Call<'_>,
    (this, source, out): (Interface, Interface, Output),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let dup = with_storage(call, |env| {
        if let Err(hr) = front::reserve_arena(env, 4096) {
            return Ok((Err(hr), None));
        }
        front::run_decoded(env, None, |state, store, objects, mem| {
            state
                .draw
                .duplicate_surface_op(objects, store, this.0, source.0, mem)
        })
    });
    match dup {
        Ok((Ok(ptr), completed)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            finish_private_releases64(call, completed.unwrap_or(Outcome::Return(0)))
        }
        Ok((Err(hr), _)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn dd_get_caps(
    call: &mut Call<'_>,
    (this, hal, hel): (Interface, GuestPtr64<u8>, GuestPtr64<u8>),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    for ptr in [hal, hel] {
        if ptr.is_null() {
            continue;
        }
        let Ok(len) = call.read(ptr.cast::<u32>()) else {
            return Outcome::Return(INVALID);
        };
        if !(4..=380).contains(&len) {
            return Outcome::Return(INVALID);
        }
        let caps = super::DirectDraw::caps_bytes(len);
        if call.write_bytes(ptr, &caps).is_err() {
            return Outcome::Return(INVALID);
        }
    }
    Outcome::Return(0)
}

fn dd_get_display_mode(
    call: &mut Call<'_>,
    (this, desc_ptr): (Interface, GuestPtr64<u8>),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    let Ok(len) = read_any_desc64_size(call, desc_ptr) else {
        return Outcome::Return(INVALID);
    };
    if call.range(desc_ptr, len as usize, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let bytes = with_storage(call, |env| {
        front::run_decoded(env, None, |state, store, _, mem| {
            state.draw.get_display_mode_wide(store, len, mem)
        })
    });
    match bytes {
        Ok((bytes, _)) => {
            Outcome::Return(call.write_bytes(desc_ptr, &bytes).map_or(INVALID, |()| 0))
        }
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn dd_get_fourcc_codes(
    call: &mut Call<'_>,
    (this, count, _codes): (Interface, GuestPtr64<u32>, GuestPtr64<u32>),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, false) {
        return Outcome::Return(hr);
    }
    if count.is_null() || call.write(count, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

fn dd_get_gdi_surface(call: &mut Call<'_>, (this, out): (Interface, Output)) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let res = with_storage(call, |env| {
        front::run_decoded(env, None, |state, store, objects, mem| {
            state.draw.get_gdi_surface_op(objects, store, this.0, mem)
        })
    });
    match res {
        Ok((Ok(ptr), _)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            Outcome::Return(0)
        }
        Ok((Err(hr), _)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn dd_get_monitor_frequency(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    if out.is_null() || call.write(out, 60).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

fn dd_get_scan_line(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    if out.is_null() || call.check(out, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let (blank, line) = match front::scanline_state(&mut call.env(), this.0) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if blank {
        return Outcome::Return(VERTICAL_BLANK_IN_PROGRESS);
    }
    Outcome::Return(call.write(out, line).map_or(INVALID, |()| 0))
}

fn dd_get_vertical_blank_status(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    if out.is_null() || call.check(out, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let (blank, _) = match front::scanline_state(&mut call.env(), this.0) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    Outcome::Return(call.write(out, u32::from(blank)).map_or(INVALID, |()| 0))
}

fn dd_wait_for_vertical_blank(
    call: &mut Call<'_>,
    (this, flags, _event): (Interface, u32, Handle64),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, false) {
        return Outcome::Return(hr);
    }
    const DDWAITVB_BLOCKBEGINEVENT: u32 = 0x2;
    Outcome::Return(if flags & DDWAITVB_BLOCKBEGINEVENT != 0 {
        UNSUPPORTED
    } else {
        0
    })
}

fn dd_get_available_vid_mem(
    call: &mut Call<'_>,
    (this, caps, total, free): (Interface, GuestPtr64<u32>, GuestPtr64<u32>, GuestPtr64<u32>),
) -> Outcome {
    const DDSCAPS_SYSTEMMEMORY: u32 = 0x800;
    let (version, _) = match require_device(&call.env(), this, true) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if caps.is_null() || (total.is_null() && free.is_null()) {
        return Outcome::Return(INVALID);
    }
    let caps_bytes = if version < 4 { 4 } else { 16 };
    if call.range(caps, caps_bytes, Access::Read).is_err() {
        return Outcome::Return(INVALID);
    }
    let Ok(dw_caps) = call.read(caps) else {
        return Outcome::Return(INVALID);
    };
    if dw_caps & DDSCAPS_SYSTEMMEMORY != 0 {
        return Outcome::Return(INVALID);
    }
    if (!total.is_null() && call.check(total, Access::Write).is_err())
        || (!free.is_null() && call.check(free, Access::Write).is_err())
    {
        return Outcome::Return(INVALID);
    }
    if !total.is_null() && call.write(total, 64 * 1024 * 1024).is_err() {
        return Outcome::Return(INVALID);
    }
    if !free.is_null() && call.write(free, 32 * 1024 * 1024).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

fn dd_get_surface_from_dc(
    call: &mut Call<'_>,
    (this, hdc, out): (Interface, Handle64, Output),
) -> Outcome {
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let (version, _) = match require_device(&call.env(), this, true) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let found = with_storage(call, |env| {
        extras::leased_surface_ptr(env, handle(hdc), surface_version(version))
    });
    match found {
        Ok(Ok(ptr)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            Outcome::Return(0)
        }
        Ok(Err(hr)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn dd_get_device_identifier(
    call: &mut Call<'_>,
    (this, out, flags): (Interface, GuestPtr64<DDDEVICEIDENTIFIER2>, u32),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    let value = match front::device_identifier_value(&call.env(), this.0, flags) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if out.is_null() || call.write(out, value).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

fn dd_start_mode_test(
    call: &mut Call<'_>,
    (this, _modes, _count, _flags): (Interface, u64, u32, u32),
) -> Outcome {
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    adv_abi::warn_unavailable(
        &mut call.env(),
        "IDirectDraw7::StartModeTest",
        "DirectDraw refresh mode testing is unsupported",
    );
    Outcome::Return(UNSUPPORTED)
}

fn dd_evaluate_mode(
    call: &mut Call<'_>,
    (this, _flags, timeout): (Interface, u32, GuestPtr64<u32>),
) -> Outcome {
    if !timeout.is_null() {
        let _ = call.write(timeout, 0);
    }
    if let Err(hr) = require_device(&call.env(), this, true) {
        return Outcome::Return(hr);
    }
    adv_abi::warn_unavailable(
        &mut call.env(),
        "IDirectDraw7::EvaluateMode",
        "DirectDraw refresh mode testing is unsupported",
    );
    Outcome::Return(UNSUPPORTED)
}

fn dd_enum_display_modes(
    call: &mut Call<'_>,
    (this, flags, filter_ptr, context, callback): (Interface, u32, GuestPtr64<u8>, u64, u64),
) -> Outcome {
    let (version, _) = match require_device(&call.env(), this, true) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let legacy = version < 4;
    let wide_len = if legacy { 120u32 } else { 136u32 };
    if flags & !3 != 0
        || callback == 0
        || call
            .range(GuestPtr64::<u8>::new(callback), 1, Access::Execute)
            .is_err()
    {
        return Outcome::Return(INVALID);
    }
    let filter = if filter_ptr.is_null() {
        None
    } else {
        match read_desc64(call, filter_ptr, wide_len) {
            Ok(raw) => Some(raw),
            Err(hr) => return Outcome::Return(hr),
        }
    };
    let modes = {
        let env = call.env();
        let draw = &env.ext.get::<State>().draw;
        let store = env.ext.get::<SurfaceStore>();
        let size = draw
            .display
            .as_ref()
            .map_or((store.width, store.height), |d| (d.desktop.0, d.desktop.1));
        modes::catalog_wide(
            size,
            legacy,
            draw.display.is_some(),
            flags,
            filter.as_deref(),
            draw.display.is_some(),
        )
    };
    if modes.is_empty() {
        return Outcome::Return(0);
    }
    let Some(scratch) = call.rsp().checked_sub(u64::from(wide_len)).map(|p| p & !15) else {
        return Outcome::Return(INVALID);
    };
    if call
        .range(
            GuestPtr64::<u8>::new(scratch),
            wide_len as usize,
            Access::Write,
        )
        .is_err()
    {
        return Outcome::Return(INVALID);
    }
    next_mode(call, modes.into_iter(), callback, context, scratch)
}

fn next_mode(
    call: &mut Call<'_>,
    mut modes: std::vec::IntoIter<Vec<u8>>,
    callback: u64,
    context: u64,
    scratch: u64,
) -> Outcome {
    let Some(mode) = modes.next() else {
        return Outcome::Return(0);
    };
    if call.write_bytes(GuestPtr64::new(scratch), &mode).is_err() {
        return Outcome::Return(INVALID);
    }
    call.enter_guest_at(
        callback,
        Some(scratch),
        &[scratch, context],
        move |call, returned| {
            if returned == 0 {
                Outcome::Return(0)
            } else {
                next_mode(call, modes, callback, context, scratch)
            }
        },
    )
}

fn dd_enum_surfaces(
    call: &mut Call<'_>,
    (this, flags, desc_ptr, context, callback): (Interface, u32, GuestPtr64<u8>, u64, u64),
) -> Outcome {
    const ALL: u32 = 0x1;
    const MATCH: u32 = 0x2;
    const NOMATCH: u32 = 0x4;
    const CANBECREATED: u32 = 0x8;
    const DOESEXIST: u32 = 0x10;
    let (version, device_id) = match require_device(&call.env(), this, true) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let legacy = version < 4;
    let wide_len = if legacy { 120u32 } else { 136u32 };
    let surf_ver = surface_version(version);
    if flags & !0x1f != 0
        || callback == 0
        || call
            .range(GuestPtr64::<u8>::new(callback), 1, Access::Execute)
            .is_err()
    {
        return Outcome::Return(INVALID);
    }
    let search = flags & (CANBECREATED | DOESEXIST);
    let mode = flags & (ALL | MATCH | NOMATCH);
    if (search != CANBECREATED && search != DOESEXIST)
        || (mode != ALL && mode != MATCH && mode != NOMATCH)
        || (search == CANBECREATED && mode != MATCH)
    {
        return Outcome::Return(INVALID);
    }
    let filter = if mode == ALL {
        if !desc_ptr.is_null() {
            return Outcome::Return(INVALID);
        }
        None
    } else {
        let Ok(raw) = read_desc64(call, desc_ptr, wide_len) else {
            return Outcome::Return(INVALID);
        };
        Some(creation::Described::parse64(&raw))
    };
    let Some(scratch) = call.rsp().checked_sub(u64::from(wide_len)).map(|p| p & !15) else {
        return Outcome::Return(INVALID);
    };
    if call
        .range(
            GuestPtr64::<u8>::new(scratch),
            wide_len as usize,
            Access::Write,
        )
        .is_err()
    {
        return Outcome::Return(INVALID);
    }
    if search == CANBECREATED {
        let d = filter.unwrap();
        let created = with_storage(call, |env| {
            if let Err(hr) = front::reserve_surface_desc(env, &d) {
                return Ok((Err(hr), None));
            }
            front::run_decoded(env, None, |state, store, objects, mem| {
                state
                    .draw
                    .create_surface_op(objects, store, this.0, d, false, mem)
            })
        });
        return match created {
            Ok((Ok(pointer), _)) => {
                let raw = {
                    let env = call.env();
                    let state = env.ext.get::<State>();
                    let store = env.ext.get::<SurfaceStore>();
                    let Some(sid) = state.draw.surface_id(&env.sys.objects, pointer) else {
                        return Outcome::Return(INVALID);
                    };
                    state.draw.describe64(store, sid, wide_len, 0)
                };
                if call.write_bytes(GuestPtr64::new(scratch), &raw).is_err() {
                    return Outcome::Return(INVALID);
                }
                call.enter_guest_at(
                    callback,
                    Some(scratch),
                    &[u64::from(pointer), scratch, context],
                    |_, _| Outcome::Return(0),
                )
            }
            Ok((Err(_), _)) => Outcome::Return(0),
            Err(error) => error.outcome(&mut call.env()),
        };
    }
    let matches = {
        let env = call.env();
        let state = env.ext.get::<State>();
        let store = env.ext.get::<SurfaceStore>();
        let mut list = Vec::new();
        for (&sid, identities) in &state.draw.surface_objects {
            if state.draw.surface_owners.get(&sid) != Some(&device_id) {
                continue;
            }
            let keep = match &filter {
                None => true,
                Some(filter) => {
                    let raw = state.draw.describe64(store, sid, wide_len, 0);
                    let candidate = creation::Described::parse64(&raw);
                    let matched = extras::matches_surface_desc(filter, &candidate, legacy);
                    if mode == MATCH { matched } else { !matched }
                }
            };
            if keep {
                for &identity in identities {
                    list.push((sid, identity));
                }
            }
        }
        list
    };
    next_enumerated_surface(
        call,
        matches.into_iter(),
        (surf_ver, wide_len),
        callback,
        context,
        scratch,
    )
}

fn next_enumerated_surface(
    call: &mut Call<'_>,
    mut surfaces: std::vec::IntoIter<(u32, adv_abi::com::ComIdentity<ComState>)>,
    (version, wide_len): (u8, u32),
    callback: u64,
    context: u64,
    scratch: u64,
) -> Outcome {
    loop {
        let Some((sid, identity)) = surfaces.next() else {
            return Outcome::Return(0);
        };
        let next = {
            let env = &mut call.env();
            let state = env.ext.get::<State>();
            let store = env.ext.get::<SurfaceStore>();
            let Some(com) = state.draw.com else {
                return Outcome::Return(0);
            };
            let Some(value) = com.get_identity(&env.sys.objects, identity) else {
                continue;
            };
            let pointer = value.pointer(version);
            let desc = state.draw.describe64(store, sid, wide_len, 0);
            if com
                .add_ref::<ComState>(&mut env.sys.objects, pointer.into())
                .is_none()
            {
                return Outcome::Return(OUT_OF_MEMORY);
            }
            (pointer, desc)
        };
        if call.write_bytes(GuestPtr64::new(scratch), &next.1).is_err() {
            return Outcome::Return(INVALID);
        }
        return call.enter_guest_at(
            callback,
            Some(scratch),
            &[u64::from(next.0), scratch, context],
            move |call, returned| {
                if returned == 0 {
                    Outcome::Return(0)
                } else {
                    next_enumerated_surface(
                        call,
                        surfaces,
                        (version, wide_len),
                        callback,
                        context,
                        scratch,
                    )
                }
            },
        );
    }
}

// ---------------------------------------------------------------------------
// IDirectDrawSurface7
// ---------------------------------------------------------------------------

fn surf_query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<[u8; 16]>, Output),
) -> Outcome {
    com_query(call, this, iid, out, |k| matches!(k, Kind::Surface(_)))
}

fn surf_add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    com_add_ref(call, this, |k| matches!(k, Kind::Surface(_)))
}

fn surf_release(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    com_release(call, this, |k| matches!(k, Kind::Surface(_)))
}

fn surf_simple(call: &mut Call<'_>, id: u32, (this,): (Interface,)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| front::call(env, id, &[this.0]));
    finish_private_releases64(call, outcome)
}

fn surf_word(call: &mut Call<'_>, id: u32, (this, arg): (Interface, u32)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| front::call(env, id, &[this.0, arg]));
    finish_private_releases64(call, outcome)
}

fn surf_initialize(
    call: &mut Call<'_>,
    (this, _dd, _desc): (Interface, Interface, u64),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    Outcome::Return(ALREADY_INITIALIZED)
}

fn surf_add_attached(call: &mut Call<'_>, (this, attached): (Interface, Interface)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| {
        front::call(env, api::ADD_ATTACHED, &[this.0, attached.0])
    });
    finish_private_releases64(call, outcome)
}

fn surf_delete_attached(
    call: &mut Call<'_>,
    (this, flags, attached): (Interface, u32, Interface),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| {
        front::call(env, api::DELETE_ATTACHED, &[this.0, flags, attached.0])
    });
    finish_private_releases64(call, outcome)
}

fn surf_flip(call: &mut Call<'_>, (this, target, flags): (Interface, Interface, u32)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| {
        front::call(env, api::FLIP, &[this.0, target.0, flags])
    });
    finish_private_releases64(call, outcome)
}

fn surf_blt(
    call: &mut Call<'_>,
    (this, dst_rect_ptr, src, src_rect_ptr, flags, fx_ptr): (
        Interface,
        GuestPtr64<[i32; 4]>,
        Interface,
        GuestPtr64<[i32; 4]>,
        u32,
        GuestPtr64<u8>,
    ),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let Ok(dst_rect) = read_opt_rect(call, dst_rect_ptr) else {
        return Outcome::Return(INVALID);
    };
    let Ok(src_rect) = read_opt_rect(call, src_rect_ptr) else {
        return Outcome::Return(INVALID);
    };
    let fx = if fx_ptr.is_null() {
        None
    } else {
        let mut raw = [0u8; 128];
        if call.read_bytes(fx_ptr, &mut raw).is_err() {
            return Outcome::Return(INVALID);
        }
        let size = u32::from_le_bytes(raw[0..4].try_into().unwrap());
        if size != 128 {
            return Outcome::Return(INVALID);
        }
        Some(BltFx {
            ddfx: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            fill_color: u32::from_le_bytes(raw[104..108].try_into().unwrap()),
            src_color_key_low: u32::from_le_bytes(raw[120..124].try_into().unwrap()),
        })
    };
    let res: Result<(u32, Option<Outcome>), crate::argument::CallError> =
        with_storage(call, |env| {
            front::run_decoded(env, Some(this.0), |state, store, objects, mem| {
                state.draw.blt_op(
                    objects, store, this.0, dst_rect, src.0, src_rect, flags, fx, mem,
                )
            })
        });
    let outcome = match res {
        Ok((hr, completed)) => completed.unwrap_or(Outcome::Return(hr)),
        Err(error) => error.outcome(&mut call.env()),
    };
    finish_private_releases64(call, outcome)
}

fn surf_blt_fast(
    call: &mut Call<'_>,
    (this, x, y, src, src_rect_ptr, flags): (
        Interface,
        u32,
        u32,
        Interface,
        GuestPtr64<[i32; 4]>,
        u32,
    ),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let Ok(src_rect) = read_opt_rect(call, src_rect_ptr) else {
        return Outcome::Return(INVALID);
    };
    let res: Result<(u32, Option<Outcome>), crate::argument::CallError> =
        with_storage(call, |env| {
            front::run_decoded(env, None, |state, store, objects, mem| {
                state
                    .draw
                    .blt_fast_op(objects, store, this.0, x, y, src.0, src_rect, flags, mem)
            })
        });
    let outcome = match res {
        Ok((hr, completed)) => completed.unwrap_or(Outcome::Return(hr)),
        Err(error) => error.outcome(&mut call.env()),
    };
    finish_private_releases64(call, outcome)
}

fn surf_get_attached(
    call: &mut Call<'_>,
    (this, caps_ptr, out): (Interface, GuestPtr64<u32>, Output),
) -> Outcome {
    let (_, version) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    if caps_ptr.is_null() {
        return Outcome::Return(INVALID);
    }
    let caps_bytes = if version < 4 { 4 } else { 16 };
    if call.range(caps_ptr, caps_bytes, Access::Read).is_err() {
        return Outcome::Return(INVALID);
    }
    let Ok(want) = call.read(caps_ptr) else {
        return Outcome::Return(INVALID);
    };
    let want2 = if version == 7 {
        match call.read(GuestPtr64::<u32>::new(caps_ptr.addr() + 4)) {
            Ok(v) => v,
            Err(_) => return Outcome::Return(INVALID),
        }
    } else {
        0
    };
    let res = with_storage(call, |env| {
        front::run_decoded(env, None, |state, store, objects, mem| {
            state
                .draw
                .get_attached_op(objects, store, this.0, want, want2, mem)
        })
    });
    match res {
        Ok((Ok(ptr), _)) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            Outcome::Return(0)
        }
        Ok((Err(hr), _)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn surf_get_caps(call: &mut Call<'_>, (this, caps_ptr): (Interface, GuestPtr64<u8>)) -> Outcome {
    let (sid, version) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if caps_ptr.is_null() {
        return Outcome::Return(INVALID);
    }
    let count = if version < 4 { 1 } else { 4 };
    let caps = call.env().ext.get::<State>().draw.caps(sid);
    let bytes: &[u8] = bytemuck::cast_slice(&caps[..count]);
    Outcome::Return(call.write_bytes(caps_ptr, bytes).map_or(INVALID, |()| 0))
}

fn surf_get_clipper(call: &mut Call<'_>, (this, out): (Interface, Output)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if check_out_writable(call, out).is_err() {
        return Outcome::Return(INVALID);
    }
    let res = {
        let env = &mut call.env();
        let draw = &env.ext.get::<State>().draw;
        draw.get_clipper_op(&mut env.sys.objects, this.0)
    };
    match res {
        Ok(ptr) => Outcome::Return(call.write(out, u64::from(ptr)).map_or(INVALID, |()| 0)),
        Err(hr) => Outcome::Return(hr),
    }
}

fn surf_set_clipper(call: &mut Call<'_>, (this, clipper): (Interface, Interface)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| {
        front::call(env, api::SET_CLIPPER, &[this.0, clipper.0])
    });
    finish_private_releases64(call, outcome)
}

fn surf_get_color_key(
    call: &mut Call<'_>,
    (this, flags, out): (Interface, u32, GuestPtr64<[u32; 2]>),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if out.is_null() || call.check(out, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let res = {
        let env = call.env();
        env.ext
            .get::<State>()
            .draw
            .get_color_key_op(&env.sys.objects, this.0, flags)
    };
    match res {
        Ok((low, high)) => Outcome::Return(call.write(out, [low, high]).map_or(INVALID, |()| 0)),
        Err(hr) => Outcome::Return(hr),
    }
}

fn surf_set_color_key(
    call: &mut Call<'_>,
    (this, flags, key_ptr): (Interface, u32, GuestPtr64<[u32; 2]>),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let key_low = if key_ptr.is_null() {
        None
    } else {
        match call.read(key_ptr) {
            Ok([low, _]) => Some(low),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    let hr = {
        let env = &mut call.env();
        env.ext
            .get_mut::<State>()
            .draw
            .set_color_key_op(&env.sys.objects, this.0, flags, key_low)
    };
    Outcome::Return(hr)
}

fn surf_get_dc(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<Handle64>)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if out.is_null() || call.check(out, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    in_storage(call, |env| {
        front::get_dc_with(env, this.0, move |env, sid, dc| {
            let provider = env.ext.get::<State>().provider;
            with_call(env, move |call| {
                if call.write(out, wide_handle(dc)).is_err() {
                    return in_storage(call, |env| {
                        (provider.dc.release)(env, dc, Box::new(|_, _| Outcome::Return(INVALID)))
                    });
                }
                call.env()
                    .ext
                    .get_mut::<State>()
                    .draw
                    .surface_dcs
                    .insert(dc, sid);
                Outcome::Return(0)
            })
        })
    })
}

fn surf_release_dc(call: &mut Call<'_>, (this, hdc): (Interface, Handle64)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    in_storage(call, |env| front::release_dc(env, this.0, handle(hdc)))
}

fn surf_get_palette(call: &mut Call<'_>, (this, out): (Interface, Output)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let has_palette = call.env().ext.get::<State>().draw.palette_table != 0;
    if !has_palette {
        adv_abi::warn_unavailable(
            &mut call.env(),
            "IDirectDrawSurface7::GetPalette",
            "DirectDraw palette objects are unsupported",
        );
        return Outcome::Return(UNSUPPORTED);
    }
    let res = palette::get_palette_op(&mut call.env(), this.0);
    match res {
        Ok(ptr) => Outcome::Return(call.write(out, u64::from(ptr)).map_or(INVALID, |()| 0)),
        Err(hr) => Outcome::Return(hr),
    }
}

fn surf_set_palette(call: &mut Call<'_>, (this, pal): (Interface, Interface)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let has_palette = call.env().ext.get::<State>().draw.palette_table != 0;
    if !has_palette {
        adv_abi::warn_unavailable(
            &mut call.env(),
            "IDirectDrawSurface7::SetPalette",
            "DirectDraw palette objects are unsupported",
        );
        return Outcome::Return(UNSUPPORTED);
    }
    let res = with_storage(call, |env| palette::set_palette_op(env, this.0, pal.0));
    match res {
        Ok(hr) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn surf_get_pixel_format(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<[u8; 32]>),
) -> Outcome {
    let (sid, _) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if out.is_null() {
        return Outcome::Return(INVALID);
    }
    let format = {
        let env = call.env();
        let state = env.ext.get::<State>();
        let store = env.ext.get::<SurfaceStore>();
        let desc = state.draw.describe64(store, sid, 136, 0);
        let format: [u8; 32] = desc[80..112].try_into().unwrap();
        format
    };
    Outcome::Return(call.write(out, format).map_or(INVALID, |()| 0))
}

fn surf_get_desc(call: &mut Call<'_>, (this, desc_ptr): (Interface, GuestPtr64<u8>)) -> Outcome {
    let (sid, _) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let Ok(len) = read_any_desc64_size(call, desc_ptr) else {
        return Outcome::Return(INVALID);
    };
    if call.range(desc_ptr, len as usize, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let desc = {
        let env = call.env();
        let state = env.ext.get::<State>();
        let store = env.ext.get::<SurfaceStore>();
        state.draw.describe64(store, sid, len, 0)
    };
    Outcome::Return(call.write_bytes(desc_ptr, &desc).map_or(INVALID, |()| 0))
}

fn surf_set_desc(
    call: &mut Call<'_>,
    (this, desc_ptr, flags): (Interface, GuestPtr64<u8>, u32),
) -> Outcome {
    let (sid, version) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if desc_ptr.is_null() || flags != 0 {
        return Outcome::Return(INVALID);
    }
    let expected = if version < 4 { 120 } else { 136 };
    let mut raw = vec![0u8; expected as usize];
    if call.read_bytes(desc_ptr, &mut raw).is_err() {
        return Outcome::Return(INVALID);
    }
    let mut d = creation::Described::parse64(&raw);
    if d.flags & creation::DDSD_LPSURFACE != 0 && d.memory != 0 {
        let (existing_height, existing_pitch) = {
            let env = call.env();
            let s = &env.ext.get::<SurfaceStore>()[sid];
            (s.height, s.pitch)
        };
        let height = if d.flags & creation::DDSD_HEIGHT != 0 {
            d.height
        } else {
            existing_height
        };
        let pitch = if d.flags & creation::DDSD_WIDTH != 0 {
            d.pitch
        } else {
            existing_pitch
        };
        let Some(bytes) = u64::from(pitch).checked_mul(u64::from(height)) else {
            return Outcome::Return(INVALID);
        };
        if bytes != 0 {
            let Ok(len) = usize::try_from(bytes) else {
                return Outcome::Return(INVALID);
            };
            if call
                .range(GuestPtr64::<u8>::new(d.memory), len, Access::Write)
                .is_err()
            {
                return Outcome::Return(INVALID);
            }
            let narrow = keep_pixels(call.env().ext, d.memory, bytes);
            if narrow == u32::MAX {
                return Outcome::Return(INVALID);
            }
            d.memory = u64::from(narrow);
        }
    }
    let res: Result<(u32, Option<Outcome>), crate::argument::CallError> =
        with_storage(call, |env| {
            front::run_decoded(env, None, |state, store, objects, mem| {
                state
                    .draw
                    .set_surface_desc_op(objects, store, this.0, d, flags, mem)
            })
        });
    let outcome = match res {
        Ok((hr, completed)) => completed.unwrap_or(Outcome::Return(hr)),
        Err(error) => error.outcome(&mut call.env()),
    };
    finish_private_releases64(call, outcome)
}

fn surf_lock(
    call: &mut Call<'_>,
    (this, rect_ptr, desc_ptr, flags, event): (
        Interface,
        GuestPtr64<[i32; 4]>,
        GuestPtr64<u8>,
        u32,
        Handle64,
    ),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let Ok(len) = read_any_desc64_size(call, desc_ptr) else {
        return Outcome::Return(INVALID);
    };
    if call.range(desc_ptr, len as usize, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let Ok(rect) = read_opt_rect(call, rect_ptr) else {
        return Outcome::Return(INVALID);
    };
    let locked: Result<Result<Vec<u8>, u32>, crate::argument::CallError> =
        with_storage(call, |env| {
            let res = front::run_decoded(env, None, |state, store, objects, mem| {
                state
                    .draw
                    .lock_op(objects, store, this.0, rect, flags, handle(event), mem)
            })?;
            match res.0 {
                Ok((sid, _narrow_pixels)) => {
                    let Some((_, loan)) = locked_loan(env, this.0) else {
                        return Ok(Err(INVALID_OBJECT));
                    };
                    if lend(env, loan).is_err() {
                        if let Some(surface) = env.ext.get_mut::<SurfaceStore>().get_mut(sid) {
                            surface.locked = None;
                        }
                        return Ok(Err(OUT_OF_MEMORY));
                    }
                    let wide = mapped(env, loan.at);
                    let state = env.ext.get::<State>();
                    let store = env.ext.get::<SurfaceStore>();
                    Ok(Ok(state.draw.describe64(store, sid, len, wide)))
                }
                Err(hr) => Ok(Err(hr)),
            }
        });
    match locked {
        Ok(Ok(bytes)) => {
            Outcome::Return(call.write_bytes(desc_ptr, &bytes).map_or(INVALID, |()| 0))
        }
        Ok(Err(hr)) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

fn surf_unlock(call: &mut Call<'_>, (this, arg): (Interface, u64)) -> Outcome {
    let (_, version) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let (rect, pixel_arg) = if version < 4 {
        (None, Some(arg))
    } else if arg == 0 {
        (None, None)
    } else {
        match call.read(GuestPtr64::<[i32; 4]>::new(arg)) {
            Ok(r) => (Some(r), None),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    let res: Result<(u32, Option<Outcome>), crate::argument::CallError> =
        with_storage(call, |env| {
            let loan = locked_loan(env, this.0);
            if let Some(wide) = pixel_arg
                && wide != 0
                && loan.is_none_or(|(_, l)| mapped(env, l.at) != wide)
            {
                return Ok((
                    if loan.is_some() {
                        INVALID
                    } else {
                        super::NOT_LOCKED
                    },
                    None,
                ));
            }
            if let Some((_, l)) = loan {
                let _ = reclaim(env, l.at, l.length);
            }
            let outcome = front::run_decoded(env, None, |state, store, objects, mem| {
                state
                    .draw
                    .unlock_op(objects, store, this.0, rect, None, mem)
            })?;
            if outcome.0 != 0
                && let Some((_, l)) = locked_loan(env, this.0)
            {
                let _ = lend(env, l);
            }
            Ok(outcome)
        });
    let outcome = match res {
        Ok((hr, completed)) => completed.unwrap_or(Outcome::Return(hr)),
        Err(error) => error.outcome(&mut call.env()),
    };
    finish_private_releases64(call, outcome)
}

fn surf_get_dd_interface(call: &mut Call<'_>, (this, out): (Interface, Output)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let res = {
        let env = &mut call.env();
        env.ext
            .get::<State>()
            .draw
            .get_dd_interface_op(&mut env.sys.objects, this.0)
    };
    match res {
        Ok(ptr) => {
            if call.write(out, u64::from(ptr)).is_err() {
                with_storage(call, |env| {
                    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
                    state.draw.release_com(&mut env.sys.objects, store, ptr);
                });
                return Outcome::Return(INVALID);
            }
            Outcome::Return(0)
        }
        Err(hr) => Outcome::Return(hr),
    }
}

fn surf_get_uniqueness(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> Outcome {
    let (sid, _) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if out.is_null() {
        return Outcome::Return(INVALID);
    }
    let version = call.env().ext.get::<SurfaceStore>()[sid].version as u32;
    Outcome::Return(call.write(out, version).map_or(INVALID, |()| 0))
}

fn surf_set_priority(call: &mut Call<'_>, (this, priority): (Interface, u32)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let (sid, _) = match extras::managed_root(&call.env(), this.0) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    call.env()
        .ext
        .get_mut::<State>()
        .draw
        .priorities
        .insert(sid, priority);
    Outcome::Return(0)
}

fn surf_get_priority(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if out.is_null() || call.check(out, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let (sid, _) = match extras::managed_root(&call.env(), this.0) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let value = call
        .env()
        .ext
        .get::<State>()
        .draw
        .priorities
        .get(&sid)
        .copied()
        .unwrap_or(0);
    Outcome::Return(call.write(out, value).map_or(INVALID, |()| 0))
}

fn surf_set_lod(call: &mut Call<'_>, (this, lod): (Interface, u32)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let (sid, levels) = match extras::managed_root(&call.env(), this.0) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let clamped = lod.min(levels - 1);
    call.env()
        .ext
        .get_mut::<State>()
        .draw
        .lods
        .insert(sid, clamped);
    Outcome::Return(0)
}

fn surf_get_lod(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if out.is_null() || call.check(out, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let (sid, _) = match extras::managed_root(&call.env(), this.0) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    let value = call
        .env()
        .ext
        .get::<State>()
        .draw
        .lods
        .get(&sid)
        .copied()
        .unwrap_or(0);
    Outcome::Return(call.write(out, value).map_or(INVALID, |()| 0))
}

fn surf_enum_attached(
    call: &mut Call<'_>,
    (this, context, callback): (Interface, u64, u64),
) -> Outcome {
    let (sid, version) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if callback == 0
        || call
            .range(GuestPtr64::<u8>::new(callback), 1, Access::Execute)
            .is_err()
    {
        return Outcome::Return(INVALID);
    }
    let wide_len = if version < 4 { 120u32 } else { 136u32 };
    let attached = call.env().ext.get::<State>().draw.attached(sid);
    let Some(scratch) = call.rsp().checked_sub(u64::from(wide_len)).map(|p| p & !15) else {
        return Outcome::Return(INVALID);
    };
    if call
        .range(
            GuestPtr64::<u8>::new(scratch),
            wide_len as usize,
            Access::Write,
        )
        .is_err()
    {
        return Outcome::Return(INVALID);
    }
    next_attached(
        call,
        attached.into_iter(),
        (version, wide_len),
        callback,
        context,
        scratch,
    )
}

fn next_attached(
    call: &mut Call<'_>,
    mut attached: std::vec::IntoIter<u32>,
    (version, wide_len): (u8, u32),
    callback: u64,
    context: u64,
    scratch: u64,
) -> Outcome {
    let Some(sid) = attached.next() else {
        return Outcome::Return(0);
    };
    let next = with_storage(call, |env| {
        let provider = env.ext.get::<State>().provider;
        let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
        let desc = state.draw.describe64(store, sid, wide_len, 0);
        let mut mem = (provider.memory)(env.cpu);
        let ptr =
            state
                .draw
                .surface_interface(&mut env.sys.objects, store, sid, version, &mut mem)?;
        Ok::<_, crate::argument::CallError>(ptr.map(|p| (p, desc)))
    });
    let (pointer, desc) = match next {
        Ok(Some(v)) => v,
        Ok(None) => return Outcome::Return(OUT_OF_MEMORY),
        Err(error) => return error.outcome(&mut call.env()),
    };
    if call.write_bytes(GuestPtr64::new(scratch), &desc).is_err() {
        return Outcome::Return(INVALID);
    }
    call.enter_guest_at(
        callback,
        Some(scratch),
        &[u64::from(pointer), scratch, context],
        move |call, returned| {
            if returned == 0 {
                Outcome::Return(0)
            } else {
                next_attached(
                    call,
                    attached,
                    (version, wide_len),
                    callback,
                    context,
                    scratch,
                )
            }
        },
    )
}

fn store_private64(
    call: &mut Call<'_>,
    this: u32,
    guid: adv_abi::com::Iid,
    value: PrivateData,
    volatile: bool,
) -> Outcome {
    let sid = {
        let env = call.env();
        env.ext
            .get::<State>()
            .draw
            .surface_id(&env.sys.objects, this)
    };
    let Some(sid) = sid else {
        if let PrivateData::Unknown(ptr) = value {
            return call
                .call_interface(ptr, 2, |_, _| Outcome::Return(INVALID))
                .unwrap_or(Outcome::Return(INVALID));
        }
        return Outcome::Return(INVALID);
    };
    let volatile_version = volatile.then(|| call.env().ext.get::<SurfaceStore>()[sid].version);
    let entry = PrivateEntry {
        value,
        volatile_version,
    };
    let old = call
        .env()
        .ext
        .get_mut::<State>()
        .draw
        .private_data
        .entry(sid)
        .or_default()
        .insert(guid, entry);
    if let Some(PrivateEntry {
        value: PrivateData::Unknown(old),
        ..
    }) = old
    {
        call.call_interface(old, 2, |_, _| Outcome::Return(0))
            .unwrap_or(Outcome::Return(0))
    } else {
        Outcome::Return(0)
    }
}

fn surf_set_private_data(
    call: &mut Call<'_>,
    (this, guid_ptr, data, size, flags): (Interface, GuestPtr64<[u8; 16]>, u64, u32, u32),
) -> Outcome {
    const IUNKNOWN: u32 = 0x1;
    const VOLATILE: u32 = 0x2;
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if guid_ptr.is_null() {
        return Outcome::Return(INVALID);
    }
    let Ok(guid) = call.read(guid_ptr) else {
        return Outcome::Return(INVALID);
    };
    if flags & !(IUNKNOWN | VOLATILE) != 0 {
        return Outcome::Return(INVALID);
    }
    let volatile = flags & VOLATILE != 0;
    if flags & IUNKNOWN != 0 {
        if size != 8 || data == 0 {
            return Outcome::Return(INVALID);
        }
        call.call_interface(data, 1, move |call, _| {
            store_private64(call, this.0, guid, PrivateData::Unknown(data), volatile)
        })
        .unwrap_or(Outcome::Return(INVALID))
    } else {
        if data == 0 {
            return Outcome::Return(INVALID);
        }
        let ptr = GuestPtr64::<u8>::new(data);
        if call.range(ptr, size as usize, Access::Read).is_err() {
            return Outcome::Return(INVALID);
        }
        let mut bytes = vec![0u8; size as usize];
        if size != 0 && call.read_bytes(ptr, &mut bytes).is_err() {
            return Outcome::Return(INVALID);
        }
        store_private64(call, this.0, guid, PrivateData::Bytes(bytes), volatile)
    }
}

fn surf_get_private_data(
    call: &mut Call<'_>,
    (this, guid_ptr, data_ptr, size_ptr): (
        Interface,
        GuestPtr64<[u8; 16]>,
        GuestPtr64<u8>,
        GuestPtr64<u32>,
    ),
) -> Outcome {
    let (sid, _) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if guid_ptr.is_null() || size_ptr.is_null() || call.check(size_ptr, Access::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let Ok(guid) = call.read(guid_ptr) else {
        return Outcome::Return(INVALID);
    };
    let Ok(capacity) = call.read(size_ptr) else {
        return Outcome::Return(INVALID);
    };
    let entry = {
        let env = call.env();
        let entry = env
            .ext
            .get::<State>()
            .draw
            .private_data
            .get(&sid)
            .and_then(|entries| entries.get(&guid))
            .cloned();
        let Some(entry) = entry else {
            return Outcome::Return(NOT_FOUND);
        };
        if entry
            .volatile_version
            .is_some_and(|v| v != env.ext.get::<SurfaceStore>()[sid].version)
        {
            return Outcome::Return(EXPIRED);
        }
        entry
    };
    let needed = match &entry.value {
        PrivateData::Bytes(bytes) => bytes.len() as u32,
        PrivateData::Unknown(_) => 8,
    };
    if capacity < needed {
        return Outcome::Return(call.write(size_ptr, needed).map_or(INVALID, |()| MORE_DATA));
    }
    if needed > 0 && data_ptr.is_null() {
        return Outcome::Return(INVALID);
    }
    match entry.value {
        PrivateData::Bytes(bytes) => {
            if call
                .range(data_ptr, needed as usize, Access::Write)
                .is_err()
            {
                return Outcome::Return(INVALID);
            }
            if !bytes.is_empty() && call.write_bytes(data_ptr, &bytes).is_err() {
                return Outcome::Return(INVALID);
            }
            Outcome::Return(call.write(size_ptr, needed).map_or(INVALID, |()| 0))
        }
        PrivateData::Unknown(pointer) => {
            let out = data_ptr.cast::<u64>();
            if call.check(out, Access::Write).is_err() {
                return Outcome::Return(INVALID);
            }
            // Validate interface vtable before writing outputs.
            let Ok(outcome) = call.call_interface(pointer, 1, |_, _| Outcome::Return(0)) else {
                return Outcome::Return(INVALID);
            };
            if call.write(out, pointer).is_err() || call.write(size_ptr, 8).is_err() {
                return Outcome::Return(INVALID);
            }
            outcome
        }
    }
}

fn surf_free_private_data(
    call: &mut Call<'_>,
    (this, guid_ptr): (Interface, GuestPtr64<[u8; 16]>),
) -> Outcome {
    let (sid, _) = match require_surface(&call.env(), this) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if guid_ptr.is_null() {
        return Outcome::Return(INVALID);
    }
    let Ok(guid) = call.read(guid_ptr) else {
        return Outcome::Return(INVALID);
    };
    let removed = {
        let env = &mut call.env();
        let draw = &mut env.ext.get_mut::<State>().draw;
        let removed = draw
            .private_data
            .get_mut(&sid)
            .and_then(|entries| entries.remove(&guid));
        if draw.private_data.get(&sid).is_some_and(BTreeMap::is_empty) {
            draw.private_data.remove(&sid);
        }
        removed
    };
    match removed {
        Some(PrivateEntry {
            value: PrivateData::Unknown(pointer),
            ..
        }) => call
            .call_interface(pointer, 2, |_, _| Outcome::Return(0))
            .unwrap_or(Outcome::Return(0)),
        Some(PrivateEntry {
            value: PrivateData::Bytes(_),
            ..
        }) => Outcome::Return(0),
        None => Outcome::Return(NOT_FOUND),
    }
}

fn surf_unavailable(
    call: &mut Call<'_>,
    name: &'static str,
    reason: &'static str,
    (this, _): (Interface, u64),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    adv_abi::warn_unavailable(&mut call.env(), name, reason);
    Outcome::Return(UNSUPPORTED)
}

fn surf_unavailable_2(
    call: &mut Call<'_>,
    name: &'static str,
    reason: &'static str,
    (this, _): (Interface, u32),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    adv_abi::warn_unavailable(&mut call.env(), name, reason);
    Outcome::Return(UNSUPPORTED)
}

fn surf_unavailable_3(
    call: &mut Call<'_>,
    name: &'static str,
    reason: &'static str,
    (this, _, _): (Interface, u64, u64),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    adv_abi::warn_unavailable(&mut call.env(), name, reason);
    Outcome::Return(UNSUPPORTED)
}

fn surf_unavailable_4(
    call: &mut Call<'_>,
    name: &'static str,
    reason: &'static str,
    (this, _, _, _): (Interface, u64, u64, u64),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    adv_abi::warn_unavailable(&mut call.env(), name, reason);
    Outcome::Return(UNSUPPORTED)
}

fn surf_unavailable_6(
    call: &mut Call<'_>,
    name: &'static str,
    reason: &'static str,
    (this, _, _, _, _, _): (Interface, u64, u64, u64, u32, u64),
) -> Outcome {
    if let Err(hr) = require_surface(&call.env(), this) {
        return Outcome::Return(hr);
    }
    adv_abi::warn_unavailable(&mut call.env(), name, reason);
    Outcome::Return(UNSUPPORTED)
}

// ---------------------------------------------------------------------------
// IDirectDrawClipper
// ---------------------------------------------------------------------------

fn clip_query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<[u8; 16]>, Output),
) -> Outcome {
    com_query(call, this, iid, out, |k| matches!(k, Kind::Clipper))
}

fn clip_add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    com_add_ref(call, this, |k| matches!(k, Kind::Clipper))
}

fn clip_release(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    com_release(call, this, |k| matches!(k, Kind::Clipper))
}

fn clip_initialize(
    call: &mut Call<'_>,
    (this, _dd, _flags): (Interface, Interface, u32),
) -> Outcome {
    if let Err(hr) = require_clipper(&call.env(), this) {
        return Outcome::Return(hr);
    }
    Outcome::Return(0)
}

fn clip_set_hwnd(call: &mut Call<'_>, (this, flags, hwnd): (Interface, u32, Handle64)) -> Outcome {
    if let Err(hr) = require_clipper(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let outcome = in_storage(call, |env| {
        front::call(env, api::CLIPPER_SET_HWND, &[this.0, flags, handle(hwnd)])
    });
    finish_private_releases64(call, outcome)
}

fn clip_get_hwnd(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<Handle64>)) -> Outcome {
    if let Err(hr) = require_clipper(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if out.is_null() {
        return Outcome::Return(INVALID);
    }
    let hwnd = *call
        .env()
        .ext
        .get::<State>()
        .draw
        .clipper_windows
        .get(&this.0)
        .unwrap_or(&0);
    Outcome::Return(call.write(out, wide_handle(hwnd)).map_or(INVALID, |()| 0))
}

fn clip_is_clip_list_changed(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<i32>),
) -> Outcome {
    if let Err(hr) = require_clipper(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if out.is_null() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

fn clip_set_clip_list(
    call: &mut Call<'_>,
    (this, rgn_ptr, flags): (Interface, GuestPtr64<u8>, u32),
) -> Outcome {
    if let Err(hr) = require_clipper(&call.env(), this) {
        return Outcome::Return(hr);
    }
    let rects = if rgn_ptr.is_null() {
        None
    } else {
        let mut header = [0u8; 32];
        if call.read_bytes(rgn_ptr, &mut header).is_err() {
            return Outcome::Return(INVALID);
        }
        let size = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let kind = u32::from_le_bytes(header[4..8].try_into().unwrap());
        if size != 32 || kind != 1 {
            return Outcome::Return(INVALID_CLIP_LIST);
        }
        let count = u32::from_le_bytes(header[8..12].try_into().unwrap());
        let Ok(raw_rects) = call.array(
            GuestPtr64::<[i32; 4]>::new(rgn_ptr.addr() + 32),
            count.into(),
        ) else {
            return Outcome::Return(INVALID);
        };
        let rects = raw_rects
            .into_iter()
            .filter_map(|r| {
                let (left, top, right, bottom) =
                    (r[0].max(0), r[1].max(0), r[2].max(0), r[3].max(0));
                (right > left && bottom > top).then(|| Rect {
                    x: left as u32,
                    y: top as u32,
                    w: (right - left) as u32,
                    h: (bottom - top) as u32,
                })
            })
            .collect();
        Some(rects)
    };
    let hr = {
        let env = &mut call.env();
        env.ext
            .get_mut::<State>()
            .draw
            .set_clip_list_op(&env.sys.objects, this.0, flags, rects)
    };
    Outcome::Return(hr)
}

fn clip_get_clip_list(
    call: &mut Call<'_>,
    (this, rect_ptr, rgn_ptr, size_ptr): (
        Interface,
        GuestPtr64<[i32; 4]>,
        GuestPtr64<u8>,
        GuestPtr64<u32>,
    ),
) -> Outcome {
    if let Err(hr) = require_clipper(&call.env(), this) {
        return Outcome::Return(hr);
    }
    if size_ptr.is_null() {
        return Outcome::Return(INVALID);
    }
    let Ok(rect_filter) = read_opt_rect(call, rect_ptr) else {
        return Outcome::Return(INVALID);
    };
    let rects = match extras::clipper_clip_list_rects(&call.env(), this.0, rect_filter) {
        Ok(r) => r,
        Err(hr) => return Outcome::Return(hr),
    };
    let rgn_size = (rects.len() as u32) * 16;
    let needed = 32 + rgn_size;
    if rgn_ptr.is_null() {
        return Outcome::Return(call.write(size_ptr, needed).map_or(INVALID, |()| 0));
    }
    let Ok(capacity) = call.read(size_ptr) else {
        return Outcome::Return(INVALID);
    };
    if call.write(size_ptr, needed).is_err() {
        return Outcome::Return(INVALID);
    }
    if capacity < needed {
        return Outcome::Return(REGION_TOO_SMALL);
    }
    let bound = rects
        .iter()
        .fold([i32::MAX, i32::MAX, i32::MIN, i32::MIN], |a, b| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        });
    let bound = if rects.is_empty() { [0; 4] } else { bound };
    let mut buffer = Vec::with_capacity(needed as usize);
    for word in [
        32u32,
        1,
        rects.len() as u32,
        rgn_size,
        bound[0] as u32,
        bound[1] as u32,
        bound[2] as u32,
        bound[3] as u32,
    ] {
        buffer.extend_from_slice(&word.to_le_bytes());
    }
    for r in rects {
        for c in r {
            buffer.extend_from_slice(&c.to_le_bytes());
        }
    }
    Outcome::Return(call.write_bytes(rgn_ptr, &buffer).map_or(INVALID, |()| 0))
}

// ---------------------------------------------------------------------------
// IDirectDrawPalette
// ---------------------------------------------------------------------------

#[cfg(feature = "gpu")]
fn pal_query(
    call: &mut Call<'_>,
    (this, iid, out): (Interface, GuestPtr64<[u8; 16]>, Output),
) -> Outcome {
    if call.env().ext.try_get::<State>().is_none() {
        return Outcome::Return(INVALID_OBJECT);
    }
    if check_out_writable(call, out).is_err() || call.write(out, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    if iid.is_null() {
        return Outcome::Return(INVALID);
    }
    let Ok(iid) = call.read(iid) else {
        return Outcome::Return(INVALID);
    };
    match palette::query_op(&mut call.env(), this.0, iid) {
        Ok(ptr) => Outcome::Return(call.write(out, u64::from(ptr)).map_or(INVALID, |()| 0)),
        Err(hr) => Outcome::Return(hr),
    }
}

#[cfg(feature = "gpu")]
fn pal_add_ref(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(palette::add_ref_op(&mut call.env(), this.0))
}

#[cfg(feature = "gpu")]
fn pal_release(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(palette::release_op(&mut call.env(), this.0))
}

#[cfg(feature = "gpu")]
fn pal_get_caps(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u32>)) -> Outcome {
    let flags = match palette::get_caps_op(&call.env(), this.0) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if out.is_null() || call.write(out, flags).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

#[cfg(feature = "gpu")]
fn pal_initialize(
    call: &mut Call<'_>,
    (this, _dd, _flags, _entries): (Interface, Interface, u32, u64),
) -> Outcome {
    Outcome::Return(palette::initialize_op(&call.env(), this.0))
}

#[cfg(feature = "gpu")]
fn pal_get_entries(
    call: &mut Call<'_>,
    (this, flags, start, count, out): (Interface, u32, u32, u32, GuestPtr64<u8>),
) -> Outcome {
    let entries = match palette::get_entries_op(&call.env(), this.0, flags, start, count) {
        Ok(v) => v,
        Err(hr) => return Outcome::Return(hr),
    };
    if count != 0 && out.is_null() {
        return Outcome::Return(INVALID);
    }
    let bytes: &[u8] = bytemuck::cast_slice(&entries);
    Outcome::Return(call.write_bytes(out, bytes).map_or(INVALID, |()| 0))
}

#[cfg(feature = "gpu")]
fn pal_set_entries(
    call: &mut Call<'_>,
    (this, flags, start, count, data_ptr): (Interface, u32, u32, u32, GuestPtr64<u8>),
) -> Outcome {
    if call.env().ext.try_get::<State>().is_none() {
        return Outcome::Return(INVALID_OBJECT);
    }
    let entries = match palette::get_entries_op(&call.env(), this.0, flags, start, count) {
        Ok(_) => {
            if count != 0 && data_ptr.is_null() {
                return Outcome::Return(INVALID);
            }
            let Ok(data) = call.array(data_ptr.cast::<[u8; 4]>(), count.into()) else {
                return Outcome::Return(INVALID);
            };
            data
        }
        Err(hr) => return Outcome::Return(hr),
    };
    let res = with_storage(call, |env| {
        palette::set_entries_op(env, this.0, flags, start, &entries)
    });
    match res {
        Ok(hr) => Outcome::Return(hr),
        Err(error) => error.outcome(&mut call.env()),
    }
}

#[cfg(test)]
mod tests;
