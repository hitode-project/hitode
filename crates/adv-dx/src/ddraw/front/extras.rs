//! Secondary DirectDraw/Clipper/Surface queries and explicit capability boundaries.
use super::*;
use adv_cpu::backend::GuestExt;

fn unavailable_device(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    name: &'static str,
    reason: &'static str,
    out: Option<GuestPtr<u32>>,
) -> Outcome {
    if let Some(out) = out
        && out.addr() != 0
    {
        let _ = out.write(env.cpu, 0);
    }
    let state = env.ext.get::<State>();
    let Some(object) = state
        .draw
        .com
        .and_then(|com| com.get::<ComState>(&env.sys.objects, this.addr().into()))
        .filter(|object| matches!(object.kind, Kind::Device))
    else {
        return Outcome::Return(INVALID);
    };
    if !object.initialized {
        return Outcome::Return(0x800401f0);
    }
    adv_abi::warn_unavailable(env, name, reason);
    Outcome::Return(UNSUPPORTED)
}

fn unavailable_surface(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    name: &'static str,
    reason: &'static str,
    out: Option<GuestPtr<u32>>,
) -> Outcome {
    if let Some(out) = out
        && out.addr() != 0
    {
        let _ = out.write(env.cpu, 0);
    }
    if env
        .ext
        .get::<State>()
        .draw
        .surface_id(&env.sys.objects, this.addr())
        .is_none()
    {
        return Outcome::Return(INVALID);
    }
    adv_abi::warn_unavailable(env, name, reason);
    Outcome::Return(UNSUPPORTED)
}

#[win32(ddraw, name = "IDirectDraw7::GetSurfaceFromDC", level = implement)]
fn get_surface_from_dc(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    hdc: Handle,
    output: GuestPtr<u32>,
) -> Outcome {
    if output.addr() == 0 {
        return Outcome::Return(INVALID);
    }
    if output.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let state = env.ext.get::<State>();
    let Some(object) = state
        .draw
        .com
        .and_then(|com| com.get::<ComState>(&env.sys.objects, this.addr().into()))
        .filter(|object| matches!(object.kind, Kind::Device))
    else {
        return Outcome::Return(INVALID);
    };
    if !object.initialized {
        return Outcome::Return(0x800401f0);
    }
    let version = surface_version(object.version(this.addr()));
    leased_surface(env, hdc, version, output)
}

/// Resolve the surface interface `version` whose `GetDC` leased `hdc`.
pub(in crate::ddraw) fn leased_surface_ptr(
    env: &mut ServiceEnv<'_>,
    hdc: u32,
    version: u8,
) -> Result<Result<u32, u32>, CallError> {
    enter_win64(env, 16);
    let result = {
        let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
        let Some(&sid) = state.draw.surface_dcs.get(&hdc) else {
            return Ok(Err(NOT_FOUND));
        };
        let mut mem = crate::surface_memory(env.vm.mem_mut());
        state
            .draw
            .surface_interface(&mut env.services.objects, store, sid, version, &mut mem)
    };
    leave_win64(env);
    match result? {
        Some(pointer) => Ok(Ok(pointer)),
        None => Ok(Err(0x8007_000e)),
    }
}

pub(in crate::ddraw) fn clipper_clip_list_rects(
    env: &ServiceEnv<'_>,
    this: u32,
    rect_filter: Option<[i32; 4]>,
) -> Result<Vec<[i32; 4]>, u32> {
    if let Some(r) = rect_filter
        && (r[2] <= r[0] || r[3] <= r[1])
    {
        return Err(INVALID);
    }
    let state = env.ext.get::<State>();
    let Some(object) = state
        .draw
        .com
        .and_then(|com| com.get::<ComState>(&env.services.objects, this.into()))
    else {
        return Err(INVALID_OBJECT);
    };
    if !matches!(object.kind, Kind::Clipper) {
        return Err(INVALID_OBJECT);
    }
    let mut rects: Vec<[i32; 4]> = if let Some(explicit) = state.draw.clip_lists.get(&this) {
        explicit
            .iter()
            .map(|r| {
                [
                    r.x as i32,
                    r.y as i32,
                    (r.x + r.w) as i32,
                    (r.y + r.h) as i32,
                ]
            })
            .collect()
    } else if let Some(&hwnd) = state.draw.clipper_windows.get(&this).filter(|&&h| h != 0) {
        if let Some(geom) = (state.provider.window)(env.ext, &env.services.objects, hwnd)
            && geom.width > 0
            && geom.height > 0
        {
            vec![[
                geom.origin.0,
                geom.origin.1,
                geom.origin.0 + geom.width as i32,
                geom.origin.1 + geom.height as i32,
            ]]
        } else {
            Vec::new()
        }
    } else {
        return Err(NO_CLIP_LIST);
    };
    if let Some([fl, ft, fr, fb]) = rect_filter {
        rects.retain_mut(|r| {
            r[0] = r[0].max(fl);
            r[1] = r[1].max(ft);
            r[2] = r[2].min(fr);
            r[3] = r[3].min(fb);
            r[2] > r[0] && r[3] > r[1]
        });
    }
    Ok(rects)
}

/// Write interface `version` of the surface whose `GetDC` leased `hdc`.
fn leased_surface(env: &mut Env<'_>, hdc: Handle, version: u8, output: GuestPtr<u32>) -> Outcome {
    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
    let Some(&sid) = state.draw.surface_dcs.get(&hdc.0) else {
        return Outcome::Return(NOT_FOUND);
    };
    let mut mem = crate::win32_surface_memory(env.cpu);
    let pointer =
        match state
            .draw
            .surface_interface(&mut env.sys.objects, store, sid, version, &mut mem)
        {
            Ok(Some(pointer)) => pointer,
            Ok(None) => return Outcome::Return(0x8007000e),
            Err(error) => return error.outcome(env),
        };
    match output.write(env.cpu, pointer) {
        Ok(()) => Outcome::Return(0),
        Err(_) => Outcome::Return(INVALID),
    }
}

/// The exported form searches the surfaces of every device and returns the
/// original `IDirectDrawSurface`. A leased DC draws on its surface directly,
/// so it is its own driver DC. Win32Metadata does not describe this export.
fn get_surface_from_dc_export(env: &mut Env<'_>) -> Outcome {
    let hdc = Handle(env.arg(0));
    let [output, driver_dc] = [1, 2].map(|i| GuestPtr::<u32>::new(env.arg(i)));
    if output.addr() == 0 || output.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    if driver_dc.addr() == 0 || driver_dc.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let found = leased_surface(env, hdc, 1, output);
    if matches!(found, Outcome::Return(0)) && driver_dc.write(env.cpu, hdc.0).is_err() {
        return Outcome::Return(INVALID);
    }
    found
}

#[win32(ddraw, name = "IDirectDrawClipper::GetClipList", level = implement)]
fn clipper_get_clip_list(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    rect: GuestPtr<[i32; 4]>,
    clip_list: GuestPtr<u8>,
    size: GuestPtr<u32>,
) -> Outcome {
    if size.addr() == 0 {
        return Outcome::Return(INVALID);
    }
    let rect_filter = if rect.addr() == 0 {
        None
    } else {
        let Ok(r) = rect.read(env.cpu) else {
            return Outcome::Return(INVALID);
        };
        if r[2] <= r[0] || r[3] <= r[1] {
            return Outcome::Return(INVALID);
        }
        Some(r)
    };
    let state = env.ext.get::<State>();
    let Some(object) = state
        .draw
        .com
        .and_then(|com| com.get::<ComState>(&env.sys.objects, this.addr().into()))
    else {
        return Outcome::Return(INVALID);
    };
    if !matches!(object.kind, Kind::Clipper) {
        return Outcome::Return(INVALID);
    }
    let mut rects: Vec<[i32; 4]> = if let Some(explicit) = state.draw.clip_lists.get(&this.addr()) {
        explicit
            .iter()
            .map(|r| {
                [
                    r.x as i32,
                    r.y as i32,
                    (r.x + r.w) as i32,
                    (r.y + r.h) as i32,
                ]
            })
            .collect()
    } else if let Some(&hwnd) = state
        .draw
        .clipper_windows
        .get(&this.addr())
        .filter(|&&h| h != 0)
    {
        if let Some(geom) = (state.provider.window)(env.ext, &env.sys.objects, hwnd)
            && geom.width > 0
            && geom.height > 0
        {
            vec![[
                geom.origin.0,
                geom.origin.1,
                geom.origin.0 + geom.width as i32,
                geom.origin.1 + geom.height as i32,
            ]]
        } else {
            Vec::new()
        }
    } else {
        return Outcome::Return(NO_CLIP_LIST);
    };
    if let Some([fl, ft, fr, fb]) = rect_filter {
        rects.retain_mut(|r| {
            r[0] = r[0].max(fl);
            r[1] = r[1].max(ft);
            r[2] = r[2].min(fr);
            r[3] = r[3].min(fb);
            r[2] > r[0] && r[3] > r[1]
        });
    }
    let rgn_size = (rects.len() as u32) * 16;
    let needed = 32 + rgn_size;
    if clip_list.addr() == 0 {
        return match size.write(env.cpu, needed) {
            Ok(()) => Outcome::Return(0),
            Err(_) => Outcome::Return(INVALID),
        };
    }
    let Ok(capacity) = size.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    if size.write(env.cpu, needed).is_err() {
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
    if env.cpu.write(clip_list.addr(), &buffer).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

#[win32(ddraw, name = "IDirectDrawClipper::IsClipListChanged", level = implement)]
fn clipper_is_clip_list_changed(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    changed: GuestPtr<i32>,
) -> Outcome {
    let is_clipper = env
        .ext
        .get::<State>()
        .draw
        .com
        .and_then(|com| com.get::<ComState>(&env.sys.objects, this.addr().into()))
        .is_some_and(|object| matches!(object.kind, Kind::Clipper));
    if !is_clipper || changed.addr() == 0 {
        return Outcome::Return(INVALID);
    }
    match changed.write(env.cpu, 0) {
        Ok(()) => Outcome::Return(0),
        Err(_) => Outcome::Return(INVALID),
    }
}

#[win32(ddraw, name = "IDirectDraw7::CreatePalette", level = implement)]
fn create_palette(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    flags: u32,
    entries: GuestPtr<()>,
    palette: GuestPtr<u32>,
    outer: GuestPtr<()>,
) -> Outcome {
    if env.ext.get::<State>().draw.palette_table != 0 {
        return super::palette::surface_api(
            env,
            "CreatePalette",
            &[
                this.addr(),
                flags,
                entries.addr(),
                palette.addr(),
                outer.addr(),
            ],
        );
    }
    unavailable_device(
        env,
        this,
        "IDirectDraw7::CreatePalette",
        "DirectDraw palette objects are unsupported",
        Some(palette),
    )
}

#[win32(ddraw, name = "IDirectDraw7::DuplicateSurface", level = implement)]
fn duplicate_surface(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<()>,
    duplicate: GuestPtr<u32>,
) -> Outcome {
    call(
        env,
        api::DUPLICATE_SURFACE,
        &[this.addr(), source.addr(), duplicate.addr()],
    )
}

pub(in crate::ddraw) fn matches_surface_desc(
    filter: &creation::Described,
    candidate: &creation::Described,
    legacy: bool,
) -> bool {
    use creation::*;
    let f = filter.flags;
    if f & DDSD_CAPS != 0 {
        if candidate.caps[0] & filter.caps[0] != filter.caps[0] {
            return false;
        }
        if !legacy && (1..4).any(|i| candidate.caps[i] & filter.caps[i] != filter.caps[i]) {
            return false;
        }
    }
    if f & DDSD_HEIGHT != 0 && candidate.height != filter.height {
        return false;
    }
    if f & DDSD_WIDTH != 0 && candidate.width != filter.width {
        return false;
    }
    if f & DDSD_PITCH != 0 && candidate.pitch != filter.pitch {
        return false;
    }
    if f & DDSD_BACKBUFFERCOUNT != 0 && candidate.backbuffers != filter.backbuffers {
        return false;
    }
    if f & DDSD_MIPMAPCOUNT != 0 && candidate.mipmaps != filter.mipmaps {
        return false;
    }
    if f & DDSD_PIXELFORMAT != 0 && candidate.format[4..32] != filter.format[4..32] {
        return false;
    }
    for (i, &(flag, _)) in KEYS.iter().enumerate() {
        if f & flag != 0 && (candidate.flags & flag == 0 || candidate.keys[i] != filter.keys[i]) {
            return false;
        }
    }
    true
}

#[win32(ddraw, name = "IDirectDraw7::EnumSurfaces", level = implement)]
fn enum_surfaces(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    flags: u32,
    desc: GuestPtr<()>,
    context: GuestPtr<()>,
    callback: GuestPtr<()>,
) -> Outcome {
    const ALL: u32 = 0x1;
    const MATCH: u32 = 0x2;
    const NOMATCH: u32 = 0x4;
    const CANBECREATED: u32 = 0x8;
    const DOESEXIST: u32 = 0x10;
    let draw = &env.ext.get::<State>().draw;
    let Some(object) = draw
        .com
        .and_then(|com| com.get::<ComState>(&env.sys.objects, this.addr().into()))
        .filter(|object| matches!(object.kind, Kind::Device))
    else {
        return Outcome::Return(INVALID);
    };
    if !object.initialized {
        return Outcome::Return(0x800401f0);
    }
    let device_id = object.device_id;
    let version = object.version(this.addr());
    let legacy = version < 4;
    let length = if legacy { 108u32 } else { 124u32 };
    let surf_ver = surface_version(version);
    if flags & !0x1f != 0
        || callback.is_null()
        || !env.cpu.accessible(callback.addr(), 1, Prot::EXEC)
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
        if !desc.is_null() {
            return Outcome::Return(INVALID);
        }
        None
    } else {
        if desc.is_null()
            || adv_abi::guest::check_range(env.cpu, desc.addr(), length, Prot::READ).is_err()
        {
            return Outcome::Return(INVALID);
        }
        let mut raw = [0u8; 124];
        if env
            .cpu
            .read(desc.addr(), &mut raw[..length as usize])
            .is_err()
            || u32::from_le_bytes(raw[..4].try_into().unwrap()) != length
        {
            return Outcome::Return(INVALID);
        }
        Some(creation::Described::parse(&raw[..length as usize]))
    };
    let Some(scratch) = env
        .cpu
        .reg(adv_cpu::backend::Reg::Esp)
        .checked_sub(length)
        .map(|p| p & !3)
    else {
        return Outcome::Return(INVALID);
    };
    if adv_abi::guest::check_range(env.cpu, scratch, length, Prot::WRITE).is_err() {
        return Outcome::Return(INVALID);
    }
    if search == CANBECREATED {
        if let Err(hr) = env.with_service_env(|env| reserve_surface(env, desc.addr())) {
            return Outcome::Return(hr);
        }
        let result = {
            let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
            let mut memory = crate::win32_surface_memory(env.cpu);
            state.draw.call(
                api::CREATE_SURFACE,
                &[this.addr(), desc.addr(), scratch, 0],
                store,
                &mut env.sys.objects,
                &mut memory,
            )
        };
        env.with_service_env(publish_counters);
        return match result {
            Ok(0) => {
                let Ok(pointer) = env.cpu.read_u32(scratch) else {
                    return Outcome::Return(INVALID);
                };
                let state = env.ext.get::<State>();
                let store = env.ext.get::<SurfaceStore>();
                let Some(sid) = state.draw.surface_id(&env.sys.objects, pointer) else {
                    return Outcome::Return(INVALID);
                };
                let raw = state.draw.describe(store, sid, length, 0);
                if env.cpu.write(scratch, &raw).is_err() {
                    return Outcome::Return(INVALID);
                }
                Outcome::call_on_stack(
                    callback.addr(),
                    [pointer, scratch, context.addr()],
                    scratch,
                    |_, _| Outcome::Return(0),
                )
            }
            Ok(_) => Outcome::Return(0),
            Err(error) => error.outcome(env),
        };
    }
    let state = env.ext.get::<State>();
    let store = env.ext.get::<SurfaceStore>();
    let mut matches = Vec::new();
    for (&sid, identities) in &state.draw.surface_objects {
        if state.draw.surface_owners.get(&sid) != Some(&device_id) {
            continue;
        }
        let keep = match &filter {
            None => true,
            Some(filter) => {
                let raw = state.draw.describe(store, sid, length, 0);
                let candidate = creation::Described::parse(&raw);
                let matched = matches_surface_desc(filter, &candidate, legacy);
                if mode == MATCH { matched } else { !matched }
            }
        };
        if keep {
            for &identity in identities {
                matches.push((sid, identity));
            }
        }
    }
    next_enumerated_surface(
        env,
        matches.into_iter(),
        (surf_ver, length),
        callback.addr(),
        context.addr(),
        scratch,
    )
}

fn next_enumerated_surface(
    env: &mut Env<'_>,
    mut surfaces: std::vec::IntoIter<(u32, ComIdentity<ComState>)>,
    (version, length): (u8, u32),
    callback: u32,
    context: u32,
    scratch: u32,
) -> Outcome {
    loop {
        let Some((sid, identity)) = surfaces.next() else {
            return Outcome::Return(0);
        };
        let state = env.ext.get::<State>();
        let store = env.ext.get::<SurfaceStore>();
        let Some(com) = state.draw.com else {
            return Outcome::Return(0);
        };
        let Some(value) = com.get_identity(&env.sys.objects, identity) else {
            continue;
        };
        let pointer = value.pointer(version);
        let desc = state.draw.describe(store, sid, length, 0);
        if com
            .add_ref::<ComState>(&mut env.sys.objects, pointer.into())
            .is_none()
        {
            return Outcome::Return(0x8007000e);
        }
        if env.cpu.write(scratch, &desc).is_err() {
            return Outcome::Return(INVALID);
        }
        return Outcome::call_on_stack(
            callback,
            [pointer, scratch, context],
            scratch,
            move |env, returned| {
                if returned.value() == 0 {
                    Outcome::Return(0)
                } else {
                    next_enumerated_surface(
                        env,
                        surfaces,
                        (version, length),
                        callback,
                        context,
                        scratch,
                    )
                }
            },
        );
    }
}

#[win32(ddraw, name = "IDirectDraw7::StartModeTest", level = implement)]
fn start_mode_test(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _modes: GuestPtr<()>,
    _count: u32,
    _flags: u32,
) -> Outcome {
    unavailable_device(
        env,
        this,
        "IDirectDraw7::StartModeTest",
        "DirectDraw refresh mode testing is unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDraw7::EvaluateMode", level = implement)]
fn evaluate_mode(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _flags: u32,
    timeout: GuestPtr<u32>,
) -> Outcome {
    unavailable_device(
        env,
        this,
        "IDirectDraw7::EvaluateMode",
        "DirectDraw refresh mode testing is unsupported",
        Some(timeout),
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::AddAttachedSurface", level = implement)]
fn add_attached_surface(env: &mut Env<'_>, this: GuestPtr<()>, attached: GuestPtr<()>) -> Outcome {
    call(env, api::ADD_ATTACHED, &[this.addr(), attached.addr()])
}

#[win32(ddraw, name = "IDirectDrawSurface7::AddOverlayDirtyRect", level = implement)]
fn add_overlay_dirty_rect(env: &mut Env<'_>, this: GuestPtr<()>, _rect: GuestPtr<()>) -> Outcome {
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::AddOverlayDirtyRect",
        "DirectDraw hardware overlays are unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::BltBatch", level = implement)]
fn blt_batch(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _batch: GuestPtr<()>,
    _count: u32,
    _flags: u32,
) -> Outcome {
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::BltBatch",
        "DirectDraw batch blitting is unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::DeleteAttachedSurface", level = implement)]
fn delete_attached_surface(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    flags: u32,
    attached: GuestPtr<()>,
) -> Outcome {
    call(
        env,
        api::DELETE_ATTACHED,
        &[this.addr(), flags, attached.addr()],
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::EnumAttachedSurfaces", level = state)]
fn enum_attached_surfaces(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    context: GuestPtr<()>,
    callback: GuestPtr<()>,
) -> Outcome {
    let draw = &env.ext.get::<State>().draw;
    let Some(com) = draw.com else {
        return Outcome::Return(INVALID);
    };
    let (Some(sid), Some(object)) = (
        draw.surface_id(&env.sys.objects, this.addr()),
        com.get::<ComState>(&env.sys.objects, this.addr().into()),
    ) else {
        return Outcome::Return(INVALID);
    };
    if callback.is_null() {
        return Outcome::Return(INVALID);
    }
    let version = object.version(this.addr());
    let length = if version < 4 { 108 } else { 124 };
    let attached = draw.attached(sid);
    let Some(scratch) = env
        .cpu
        .reg(adv_cpu::backend::Reg::Esp)
        .checked_sub(length)
        .map(|p| p & !3)
    else {
        return Outcome::Return(INVALID);
    };
    next_attached(
        env,
        attached.into_iter(),
        (version, length),
        callback.addr(),
        context.addr(),
        scratch,
    )
}

/// Hand the next attached surface to the guest callback, which owns the
/// reference it receives; a zero return ends the enumeration.
fn next_attached(
    env: &mut Env<'_>,
    mut attached: std::vec::IntoIter<u32>,
    (version, length): (u8, u32),
    callback: u32,
    context: u32,
    scratch: u32,
) -> Outcome {
    let Some(sid) = attached.next() else {
        return Outcome::Return(0);
    };
    let (state, store) = env.ext.get2_installed_mut::<State, SurfaceStore>();
    let desc = state.draw.describe(store, sid, length, 0);
    let mut mem = crate::win32_surface_memory(env.cpu);
    let pointer =
        match state
            .draw
            .surface_interface(&mut env.sys.objects, store, sid, version, &mut mem)
        {
            Ok(Some(pointer)) => pointer,
            Ok(None) => return Outcome::Return(0x8007000e),
            Err(error) => return error.outcome(env),
        };
    if env.cpu.write(scratch, &desc).is_err() {
        return Outcome::Return(INVALID);
    }
    Outcome::call_on_stack(
        callback,
        [pointer, scratch, context],
        scratch,
        move |env, returned| {
            if returned.value() == 0 {
                Outcome::Return(0)
            } else {
                next_attached(env, attached, (version, length), callback, context, scratch)
            }
        },
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::EnumOverlayZOrders", level = implement)]
fn enum_overlay_z_orders(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _flags: u32,
    _context: GuestPtr<()>,
    _callback: GuestPtr<()>,
) -> Outcome {
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::EnumOverlayZOrders",
        "DirectDraw hardware overlays are unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::GetOverlayPosition", level = implement)]
fn get_overlay_position(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _x: GuestPtr<i32>,
    _y: GuestPtr<i32>,
) -> Outcome {
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::GetOverlayPosition",
        "DirectDraw hardware overlays are unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::GetPalette", level = implement)]
fn get_palette(env: &mut Env<'_>, this: GuestPtr<()>, palette: GuestPtr<u32>) -> Outcome {
    if env.ext.get::<State>().draw.palette_table != 0 {
        return super::palette::surface_api(env, "GetPalette", &[this.addr(), palette.addr()]);
    }
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::GetPalette",
        "DirectDraw palette objects are unsupported",
        Some(palette),
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::SetOverlayPosition", level = implement)]
fn set_overlay_position(env: &mut Env<'_>, this: GuestPtr<()>, _x: i32, _y: i32) -> Outcome {
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::SetOverlayPosition",
        "DirectDraw hardware overlays are unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::SetPalette", level = implement)]
fn set_palette(env: &mut Env<'_>, this: GuestPtr<()>, palette: GuestPtr<()>) -> Outcome {
    if env.ext.get::<State>().draw.palette_table != 0 {
        return super::palette::surface_api(env, "SetPalette", &[this.addr(), palette.addr()]);
    }
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::SetPalette",
        "DirectDraw palette objects are unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::UpdateOverlay", level = implement)]
fn update_overlay(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _src_rect: GuestPtr<()>,
    _dst_surface: GuestPtr<()>,
    _dst_rect: GuestPtr<()>,
    _flags: u32,
    _fx: GuestPtr<()>,
) -> Outcome {
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::UpdateOverlay",
        "DirectDraw hardware overlays are unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::UpdateOverlayDisplay", level = implement)]
fn update_overlay_display(env: &mut Env<'_>, this: GuestPtr<()>, _flags: u32) -> Outcome {
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::UpdateOverlayDisplay",
        "DirectDraw hardware overlays are unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::UpdateOverlayZOrder", level = implement)]
fn update_overlay_z_order(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    _flags: u32,
    _reference: GuestPtr<()>,
) -> Outcome {
    unavailable_surface(
        env,
        this,
        "IDirectDrawSurface7::UpdateOverlayZOrder",
        "DirectDraw hardware overlays are unsupported",
        None,
    )
}

#[win32(ddraw, name = "IDirectDrawSurface7::SetSurfaceDesc", level = implement)]
fn set_surface_desc(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    desc: GuestPtr<()>,
    flags: u32,
) -> Outcome {
    call(
        env,
        api::SET_SURFACE_DESC,
        &[this.addr(), desc.addr(), flags],
    )
}

fn unknown_target(env: &Env<'_>, pointer: u32, slot: u32) -> Option<u32> {
    let table = env.cpu.read_u32(pointer).ok()?;
    let target = env.cpu.read_u32(table.checked_add(slot * 4)?).ok()?;
    (target != 0).then_some(target)
}

fn unknown_call(
    env: &mut Env<'_>,
    pointer: u32,
    slot: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    let Some(target) = unknown_target(env, pointer, slot) else {
        return Outcome::Return(INVALID);
    };
    Outcome::call(target, [pointer], move |env, _| then(env))
}

pub(super) fn release_unknown(
    env: &mut Env<'_>,
    pointer: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    match unknown_target(env, pointer, 2) {
        Some(target) => Outcome::call(target, [pointer], move |env, _| then(env)),
        None => then(env),
    }
}

fn store_private(
    env: &mut Env<'_>,
    this: u32,
    guid: adv_abi::com::Iid,
    value: PrivateData,
    volatile: bool,
) -> Outcome {
    let Some(sid) = env
        .ext
        .get::<State>()
        .draw
        .surface_id(&env.sys.objects, this)
    else {
        if let PrivateData::Unknown(pointer) = value {
            return release_unknown(env, pointer as u32, |_| Outcome::Return(INVALID));
        }
        return Outcome::Return(INVALID);
    };
    let volatile_version = volatile.then(|| env.ext.get::<SurfaceStore>()[sid].version);
    let entry = PrivateEntry {
        value,
        volatile_version,
    };
    let old = env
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
        release_unknown(env, old as u32, |_| Outcome::Return(0))
    } else {
        Outcome::Return(0)
    }
}

#[win32(ddraw, name = "IDirectDrawSurface7::SetPrivateData", level = implement)]
fn set_private_data(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    guid: GuestPtr<adv_abi::com::Iid>,
    data: GuestPtr<()>,
    size: u32,
    flags: u32,
) -> Outcome {
    const IUNKNOWN: u32 = 0x1;
    const VOLATILE: u32 = 0x2;
    let Ok(guid) = guid.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    if env
        .ext
        .get::<State>()
        .draw
        .surface_id(&env.sys.objects, this.addr())
        .is_none()
    {
        return Outcome::Return(INVALID);
    }
    if flags & !(IUNKNOWN | VOLATILE) != 0 {
        return Outcome::Return(INVALID);
    }
    let volatile = flags & VOLATILE != 0;
    if flags & IUNKNOWN != 0 {
        if size != 4 || data.is_null() {
            return Outcome::Return(INVALID);
        }
        unknown_call(env, data.addr(), 1, move |env| {
            store_private(
                env,
                this.addr(),
                guid,
                PrivateData::Unknown(u64::from(data.addr())),
                volatile,
            )
        })
    } else {
        if data.is_null() {
            return Outcome::Return(INVALID);
        }
        if adv_abi::guest::check_range(env.cpu, data.addr(), size, Prot::READ).is_err() {
            return Outcome::Return(INVALID);
        }
        let mut bytes = vec![0; size as usize];
        if size != 0 && env.cpu.read(data.addr(), &mut bytes).is_err() {
            return Outcome::Return(INVALID);
        }
        store_private(env, this.addr(), guid, PrivateData::Bytes(bytes), volatile)
    }
}

#[win32(ddraw, name = "IDirectDrawSurface7::GetPrivateData", level = implement)]
fn get_private_data(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    guid: GuestPtr<adv_abi::com::Iid>,
    data: GuestPtr<()>,
    size: GuestPtr<u32>,
) -> Outcome {
    let Ok(guid) = guid.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    let Some(sid) = env
        .ext
        .get::<State>()
        .draw
        .surface_id(&env.sys.objects, this.addr())
    else {
        return Outcome::Return(INVALID);
    };
    if size.is_null() || adv_abi::guest::check_range(env.cpu, size.addr(), 4, Prot::WRITE).is_err()
    {
        return Outcome::Return(INVALID);
    }
    let Ok(capacity) = size.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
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
        .is_some_and(|version| version != env.ext.get::<SurfaceStore>()[sid].version)
    {
        return Outcome::Return(EXPIRED);
    }
    let needed = match &entry.value {
        PrivateData::Bytes(bytes) => bytes.len() as u32,
        PrivateData::Unknown(_) => 4,
    };
    if capacity < needed {
        return Outcome::Return(size.write(env.cpu, needed).map_or(INVALID, |()| MORE_DATA));
    }
    if needed > 0 && data.is_null() {
        return Outcome::Return(INVALID);
    }
    match entry.value {
        PrivateData::Bytes(bytes) => {
            if adv_abi::guest::check_range(env.cpu, data.addr(), needed, Prot::WRITE).is_err() {
                return Outcome::Return(INVALID);
            }
            if !bytes.is_empty() && env.cpu.write(data.addr(), &bytes).is_err() {
                return Outcome::Return(INVALID);
            }
            Outcome::Return(size.write(env.cpu, needed).map_or(INVALID, |()| 0))
        }
        PrivateData::Unknown(pointer) => {
            let pointer = pointer as u32;
            if adv_abi::guest::check_range(env.cpu, data.addr(), 4, Prot::WRITE).is_err() {
                return Outcome::Return(INVALID);
            }
            let Some(target) = unknown_target(env, pointer, 1) else {
                return Outcome::Return(INVALID);
            };
            if GuestPtr::<u32>::new(data.addr())
                .write(env.cpu, pointer)
                .is_err()
                || size.write(env.cpu, 4).is_err()
            {
                return Outcome::Return(INVALID);
            }
            Outcome::call(target, [pointer], |_, _| Outcome::Return(0))
        }
    }
}

#[win32(ddraw, name = "IDirectDrawSurface7::FreePrivateData", level = implement)]
fn free_private_data(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    guid: GuestPtr<adv_abi::com::Iid>,
) -> Outcome {
    let Ok(guid) = guid.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    let Some(sid) = env
        .ext
        .get::<State>()
        .draw
        .surface_id(&env.sys.objects, this.addr())
    else {
        return Outcome::Return(INVALID);
    };
    let draw = &mut env.ext.get_mut::<State>().draw;
    let removed = draw
        .private_data
        .get_mut(&sid)
        .and_then(|entries| entries.remove(&guid));
    if draw.private_data.get(&sid).is_some_and(BTreeMap::is_empty) {
        draw.private_data.remove(&sid);
    }
    match removed {
        Some(PrivateEntry {
            value: PrivateData::Unknown(pointer),
            ..
        }) => release_unknown(env, pointer as u32, |_| Outcome::Return(0)),
        Some(PrivateEntry {
            value: PrivateData::Bytes(_),
            ..
        }) => Outcome::Return(0),
        None => Outcome::Return(NOT_FOUND),
    }
}

pub(in crate::ddraw) fn managed_root_objects(
    ext: &Ext,
    objects: &Objects,
    this: u32,
) -> Result<(u32, u32), u32> {
    let draw = &ext.get::<State>().draw;
    let Some(sid) = draw.surface_id(objects, this) else {
        return Err(INVALID);
    };
    let Some(desc) = draw.described.get(&sid) else {
        return Err(INVALID_OBJECT);
    };
    if desc.caps[1] & creation::MANAGED == 0 || desc.caps[1] & creation::MIPMAP_SUBLEVEL != 0 {
        return Err(INVALID_OBJECT);
    }
    Ok((sid, desc.mipmaps.max(1)))
}

pub(in crate::ddraw) fn managed_root(env: &Env<'_>, this: u32) -> Result<(u32, u32), u32> {
    managed_root_objects(env.ext, &env.sys.objects, this)
}

pub(in crate::ddraw) fn managed_root_service(
    env: &ServiceEnv<'_>,
    this: u32,
) -> Result<(u32, u32), u32> {
    managed_root_objects(env.ext, &env.services.objects, this)
}

#[win32(ddraw, name = "IDirectDrawSurface7::SetPriority", level = implement)]
fn set_priority(env: &mut Env<'_>, this: GuestPtr<()>, priority: u32) -> Outcome {
    let (sid, _) = match managed_root(env, this.addr()) {
        Ok(managed) => managed,
        Err(hr) => return Outcome::Return(hr),
    };
    env.ext
        .get_mut::<State>()
        .draw
        .priorities
        .insert(sid, priority);
    Outcome::Return(0)
}

#[win32(ddraw, name = "IDirectDrawSurface7::GetPriority", level = implement)]
fn get_priority(env: &mut Env<'_>, this: GuestPtr<()>, priority: GuestPtr<u32>) -> Outcome {
    if priority.is_null()
        || adv_abi::guest::check_range(env.cpu, priority.addr(), 4, Prot::WRITE).is_err()
    {
        return Outcome::Return(INVALID);
    }
    let (sid, _) = match managed_root(env, this.addr()) {
        Ok(managed) => managed,
        Err(hr) => return Outcome::Return(hr),
    };
    let value = env
        .ext
        .get::<State>()
        .draw
        .priorities
        .get(&sid)
        .copied()
        .unwrap_or(0);
    Outcome::Return(priority.write(env.cpu, value).map_or(INVALID, |()| 0))
}

#[win32(ddraw, name = "IDirectDrawSurface7::SetLOD", level = implement)]
fn set_lod(env: &mut Env<'_>, this: GuestPtr<()>, lod: u32) -> Outcome {
    let (sid, levels) = match managed_root(env, this.addr()) {
        Ok(managed) => managed,
        Err(hr) => return Outcome::Return(hr),
    };
    let clamped = lod.min(levels - 1);
    env.ext.get_mut::<State>().draw.lods.insert(sid, clamped);
    Outcome::Return(0)
}

#[win32(ddraw, name = "IDirectDrawSurface7::GetLOD", level = implement)]
fn get_lod(env: &mut Env<'_>, this: GuestPtr<()>, lod: GuestPtr<u32>) -> Outcome {
    if lod.is_null() || adv_abi::guest::check_range(env.cpu, lod.addr(), 4, Prot::WRITE).is_err() {
        return Outcome::Return(INVALID);
    }
    let (sid, _) = match managed_root(env, this.addr()) {
        Ok(managed) => managed,
        Err(hr) => return Outcome::Return(hr),
    };
    let value = env
        .ext
        .get::<State>()
        .draw
        .lods
        .get(&sid)
        .copied()
        .unwrap_or(0);
    Outcome::Return(lod.write(env.cpu, value).map_or(INVALID, |()| 0))
}

pub(super) fn register(registry: &mut Registry) {
    registry.add(
        "ddraw.dll",
        "GetSurfaceFromDC",
        adv_machine::Conv::Stdcall { argc: 3 },
        get_surface_from_dc_export,
    );
    for api in [
        get_surface_from_dc_ABI,
        clipper_get_clip_list_ABI,
        clipper_is_clip_list_changed_ABI,
        create_palette_ABI,
        duplicate_surface_ABI,
        enum_surfaces_ABI,
        start_mode_test_ABI,
        evaluate_mode_ABI,
        add_attached_surface_ABI,
        add_overlay_dirty_rect_ABI,
        blt_batch_ABI,
        delete_attached_surface_ABI,
        enum_attached_surfaces_ABI,
        enum_overlay_z_orders_ABI,
        get_overlay_position_ABI,
        get_palette_ABI,
        set_overlay_position_ABI,
        set_palette_ABI,
        update_overlay_ABI,
        update_overlay_display_ABI,
        update_overlay_z_order_ABI,
        set_surface_desc_ABI,
        set_private_data_ABI,
        get_private_data_ABI,
        free_private_data_ABI,
        set_priority_ABI,
        get_priority_ABI,
        set_lod_ABI,
        get_lod_ABI,
    ] {
        registry.register(api);
    }
}
