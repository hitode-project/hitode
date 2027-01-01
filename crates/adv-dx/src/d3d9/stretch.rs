//! Color copies and scaling use neutral GPU blits without guest drawing state.
use super::*;
use adv_abi::types::POINT;
use adv_device::surface::Rect;

// MINFPOINT, MINFLINEAR, MAGFPOINT and MAGFLINEAR.
pub(super) const FILTER_CAPS: u32 = 0x03000300;

pub(super) fn register(registry: &mut Registry) {
    registry.register(stretch_ABI);
    registry.register(color_fill_ABI);
    registry.register(update_surface_ABI);
}

/// Whose rules a scaled copy into a plain surface follows.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Scaler {
    /// `StretchRect` scales only into render targets.
    Stretch,
    /// The video processor also scales into its service's plain surfaces, and
    /// draws only inside this part of the target.
    Video(RECT),
}

impl Scaler {
    /// The part drawn of `destination`, which only the video processor clips.
    fn drawn(self, destination: Option<RECT>) -> Option<RECT> {
        match (self, destination) {
            (Scaler::Video(area), Some(whole)) => Some(RECT {
                left: area.left.max(whole.left),
                top: area.top.max(whole.top),
                right: area.right.min(whole.right),
                bottom: area.bottom.min(whole.bottom),
            }),
            _ => destination,
        }
    }
}

fn read_rect(env: &Env<'_>, pointer: GuestPtr<RECT>) -> Result<Option<RECT>, u32> {
    if pointer.is_null() {
        return Ok(None);
    }
    pointer.read(env.cpu).map(Some).map_err(|_| INVALID)
}

/// The rectangle inside a surface of this size, or the whole surface.
fn bounded(value: Option<RECT>, width: u32, height: u32) -> Result<Rect, u32> {
    let value = value.unwrap_or(RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    });
    if value.left < 0
        || value.top < 0
        || value.right <= value.left
        || value.bottom <= value.top
        || value.right as u32 > width
        || value.bottom as u32 > height
    {
        return Err(INVALID);
    }
    Ok(Rect {
        x: value.left as u32,
        y: value.top as u32,
        w: (value.right - value.left) as u32,
        h: (value.bottom - value.top) as u32,
    })
}

#[win32(d3d9, name = "IDirect3DDevice9::StretchRect", level = implement)]
pub(super) fn stretch(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<()>,
    source_rect: GuestPtr<RECT>,
    destination: GuestPtr<()>,
    destination_rect: GuestPtr<RECT>,
    filter: i32,
) -> Outcome {
    let (from, to) = match (
        read_rect(env, source_rect),
        read_rect(env, destination_rect),
    ) {
        (Ok(from), Ok(to)) => (from, to),
        _ => return Outcome::Return(INVALID),
    };
    crate::run_service_with(env, |env| {
        copy(
            env,
            this.addr(),
            (source.addr(), from),
            (destination.addr(), to),
            filter,
            Scaler::Stretch,
        )
    })
}

/// Copies between default-pool surfaces, after their containers' dirty
/// contents reach the GPU.
pub(super) fn copy(
    env: &mut ServiceEnv<'_>,
    this: u32,
    source: (u32, Option<RECT>),
    destination: (u32, Option<RECT>),
    filter: i32,
    scaler: Scaler,
) -> ServiceOutcome {
    dirty::flush_if_container(env, source.0, move |env| {
        dirty::flush_if_container(env, destination.0, move |env| {
            copy_body(env, this, source, destination, filter, scaler)
        })
    })
}
fn copy_body(
    env: &mut ServiceEnv<'_>,
    this: u32,
    (source, source_rect): (u32, Option<RECT>),
    (destination, destination_rect): (u32, Option<RECT>),
    filter: i32,
    scaler: Scaler,
) -> ServiceOutcome {
    let Some(owner) = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .filter(|_| device(env, this).is_some())
    else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(src) = resources::resource(env, source) else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(dst) = resources::resource(env, destination) else {
        return ServiceOutcome::Return(INVALID);
    };
    if src.kind != resources::Kind::Surface
        || dst.kind != resources::Kind::Surface
        || src.device != owner
        || dst.device != owner
        || src.desc.Pool != 0
        || dst.desc.Pool != 0
        || resources::locked(env, src)
        || resources::locked(env, dst)
    {
        return ServiceOutcome::Return(INVALID);
    }
    let from = match bounded(source_rect, src.desc.Width, src.desc.Height) {
        Ok(rect) => rect,
        Err(error) => return ServiceOutcome::Return(error),
    };
    let drawn = scaler.drawn(destination_rect);
    let to = match bounded(drawn, dst.desc.Width, dst.desc.Height) {
        Ok(rect) => rect,
        Err(error) => return ServiceOutcome::Return(error),
    };
    let mut mapping = adv_device::gpu::BlitMapping::between(from, to);
    if let Some(whole) = destination_rect {
        mapping.destination = [whole.left, whole.top, whole.right, whole.bottom];
    }
    let sampling = match filter {
        0 | 1 => adv_device::gpu::Filter::Nearest,
        2 => adv_device::gpu::Filter::Linear,
        _ => return ServiceOutcome::Return(INVALID),
    };
    let source_description = src.desc;
    let destination_description = dst.desc;
    let unavailable = |env: &mut ServiceEnv<'_>, reason: &str| {
        // Actual requested rectangles belong in the bounded warning evidence.
        adv_abi::warn_unavailable_service(
            env,
            "IDirect3DDevice9::StretchRect",
            &format!(
                "{reason}: source={}x{} format={} rect=({},{},{},{}); destination={}x{} format={} rect=({},{},{},{}); filter={filter}",
                source_description.Width,
                source_description.Height,
                source_description.Format,
                from.x,
                from.y,
                from.x + from.w,
                from.y + from.h,
                destination_description.Width,
                destination_description.Height,
                destination_description.Format,
                to.x,
                to.y,
                to.x + to.w,
                to.y + to.h,
            ),
        );
        ServiceOutcome::Return(UNAVAILABLE)
    };
    if src.depth.is_some()
        || dst.depth.is_some()
        || src.desc.MultiSampleType != 0
        || dst.desc.MultiSampleType != 0
        || src.desc.MultiSampleQuality != 0
        || dst.desc.MultiSampleQuality != 0
    {
        return unavailable(env, "depth-stencil and multisample blits are unavailable");
    }
    // RGBX-to-ARGB conversion samples the existing opaque image interpretation;
    // it must not expose the physical unused X byte as stored alpha.
    if !format::convertible(src.desc.Format, dst.desc.Format) {
        return unavailable(
            env,
            "color blits support 21/22, planar 4:2:0 to 21/22 and same-format 23; other format conversions are unavailable",
        );
    }
    if scaler == Scaler::Stretch && (from.w, from.h) != (to.w, to.h) && dst.desc.Usage & 1 == 0 {
        return ServiceOutcome::Return(INVALID);
    }
    if dst.desc.Usage == 0 && src.desc.Usage != 0 {
        return unavailable(
            env,
            "render-target to offscreen-plain blits are unavailable",
        );
    }
    let source_id = com(env)
        .identity::<Payload>(&env.services.objects, source.into())
        .unwrap();
    let destination_id = com(env)
        .identity::<Payload>(&env.services.objects, destination.into())
        .unwrap();
    if dst.container.is_some() && dst.desc.Usage & 1 == 0 {
        return unavailable(env, "texture destinations require render-target usage");
    }
    let provider = env.ext.get::<State>().provider;
    let Some(source) = src
        .surface
        .and_then(|id| (provider.target)(env.ext, id))
        .map(|t| t.image)
    else {
        return unavailable(env, "source surface has no shared GPU image");
    };
    let Some(destination) = dst.surface.and_then(|id| (provider.target)(env.ext, id)) else {
        return unavailable(env, "destination surface has no shared GPU image");
    };
    if source.shares_storage(&destination.image) {
        return unavailable(
            env,
            "StretchRect requires distinct source and destination allocations",
        );
    }
    // Equal-size copies stay exact. Scaled copies use the isolated neutral
    // scaling state; guest scene/blend/alpha/depth state is not involved.
    let resources = [
        resources::binding_owner(env, source_id),
        resources::binding_owner(env, destination_id),
    ];
    readback::invalidate_offscreen_shadow(env, destination_id);
    let levels = [source.base_mip(), destination.image.base_mip()];
    dispatch(
        env,
        owner,
        Operation::Copy {
            source,
            mapping,
            destination,
            region: to,
            filter: sampling,
            resources,
            levels,
        },
    )
}

#[win32(d3d9, name = "IDirect3DDevice9::UpdateSurface", level = implement)]
pub(super) fn update_surface(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<()>,
    source_rect: GuestPtr<RECT>,
    destination: GuestPtr<()>,
    destination_point: GuestPtr<POINT>,
) -> Outcome {
    let from = match read_rect(env, source_rect) {
        Ok(rect) => rect,
        Err(code) => return Outcome::Return(code),
    };
    let point = if destination_point.is_null() {
        None
    } else {
        match destination_point.read(env.cpu) {
            Ok(point) => Some(point),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    crate::run_service_with(env, |env| {
        update_surface_values(
            env,
            this.addr(),
            source.addr(),
            from,
            destination.addr(),
            point,
        )
    })
}
pub(super) fn update_surface_values(
    env: &mut ServiceEnv<'_>,
    this: u32,
    source: u32,
    source_rect: Option<RECT>,
    destination: u32,
    destination_point: Option<POINT>,
) -> ServiceOutcome {
    dirty::flush_if_container(env, destination, move |env| {
        update_surface_body(
            env,
            this,
            source,
            source_rect,
            destination,
            destination_point,
        )
    })
}
fn update_surface_body(
    env: &mut ServiceEnv<'_>,
    this: u32,
    source: u32,
    source_rect: Option<RECT>,
    destination: u32,
    destination_point: Option<POINT>,
) -> ServiceOutcome {
    let prepared = (|| {
        let owner = com(env)
            .identity::<Payload>(&env.services.objects, this.into())
            .filter(|_| device(env, this).is_some())
            .ok_or(INVALID)?;
        let src = resources::resource(env, source).ok_or(INVALID)?;
        let dst = resources::resource(env, destination).ok_or(INVALID)?;
        if src.kind != resources::Kind::Surface
            || dst.kind != resources::Kind::Surface
            || src.device != owner
            || dst.device != owner
            || src.desc.Pool != 2
            || dst.desc.Pool != 0
            || src.desc.Format != dst.desc.Format
            || src.depth.is_some()
            || dst.depth.is_some()
            || src.desc.MultiSampleType != 0
            || dst.desc.MultiSampleType != 0
            || resources::locked(env, src)
            || resources::locked(env, dst)
        {
            return Err(INVALID);
        }
        let from = bounded(source_rect, src.desc.Width, src.desc.Height)?;
        let point = destination_point.unwrap_or(POINT { x: 0, y: 0 });
        if point.x < 0
            || point.y < 0
            || (point.x as u32)
                .checked_add(from.w)
                .is_none_or(|v| v > dst.desc.Width)
            || (point.y as u32)
                .checked_add(from.h)
                .is_none_or(|v| v > dst.desc.Height)
        {
            return Err(INVALID);
        }
        let rectangle = Rect {
            x: point.x as u32,
            y: point.y as u32,
            w: from.w,
            h: from.h,
        };
        if !format::valid_rect(src.desc.Format, src.desc.Width, src.desc.Height, from)
            || !format::valid_rect(dst.desc.Format, dst.desc.Width, dst.desc.Height, rectangle)
        {
            return Err(INVALID);
        }
        let pitch = format::pitch(src.desc.Format, src.desc.Width).ok_or(UNAVAILABLE)?;
        let row = format::pitch(src.desc.Format, from.w).ok_or(UNAVAILABLE)?;
        let span = format::span(src.desc.Format, pitch, from.w, from.h).ok_or(INVALID)?;
        let address = resources::storage(env, src)
            .ok_or(INVALID)?
            .checked_add(u64::from(
                format::offset(src.desc.Format, pitch, from.x, from.y).ok_or(UNAVAILABLE)?,
            ))
            .ok_or(INVALID)?;
        env.vm
            .mem()
            .check_read(address, u64::from(span))
            .map_err(|_| INVALID)?;
        let provider = env.ext.get::<State>().provider;
        let target = dst
            .surface
            .and_then(|id| (provider.target)(env.ext, id))
            .ok_or(INVALID)?;
        let (resource, level) = match dst.container {
            Some(container) => (container, Some(dst.level)),
            None => (
                com(env)
                    .identity::<Payload>(&env.services.objects, destination.into())
                    .ok_or(INVALID)?,
                None,
            ),
        };
        let whole_target = dst.desc.Usage & 1 != 0
            && matches!(src.desc.Format, 21 | 22)
            && format::texel(src.desc.Format) == Some(target.image.texel_format())
            && format::covers(rectangle, &target.image);
        let source_pitch = pitch;
        let source_format = src.desc.Format;
        let shadow = resources::storage(env, dst)
            .map(|address| {
                let pitch = format::pitch(dst.desc.Format, dst.desc.Width).ok_or(INVALID)?;
                let offset = format::offset(dst.desc.Format, pitch, rectangle.x, rectangle.y)
                    .ok_or(INVALID)?;
                Ok::<_, u32>((
                    address.checked_add(u64::from(offset)).ok_or(INVALID)?,
                    pitch,
                ))
            })
            .transpose()?;
        if let Some((address, dst_pitch)) = shadow {
            let dst_span =
                format::span(dst.desc.Format, dst_pitch, from.w, from.h).ok_or(INVALID)?;
            env.vm
                .mem()
                .check_write(address, u64::from(dst_span))
                .map_err(|_| INVALID)?;
        }
        let mut raw = Vec::new();
        if shadow.is_some() {
            raw.resize(span as usize, 0);
            env.vm.mem().read(address, &mut raw).map_err(|_| INVALID)?;
        }
        let guest = format::plane(source_format, address, pitch, (from.w, from.h));
        // Keep complete render-target uploads readable for GetRenderTargetData.
        // A read/lock/upload cycle may return all pixels unchanged.
        let (pixels, pitch) = if whole_target
            && let Some(bytes) = env.vm.mem().shared_bytes(address, span as usize)
        {
            let (rows, key) = if pitch == row
                && let Some((rows, key)) = recording::pending_upload(env, owner, resource, level)
                && rows.bytes() == bytes
            {
                (rows, key)
            } else {
                let gpu = env.ext.get::<State>().gpu.as_ref().ok_or(UNAVAILABLE)?;
                let rows = gpu
                    .stage_shared_rows(row, from.h, bytes, pitch as usize)
                    .map_err(|_| INVALID)?;
                let key = UploadKey::Content(xxhash_rust::xxh3::xxh3_128(rows.bytes()));
                (rows, key)
            };
            (Pixels::Shared(rows, key), row)
        } else {
            let state = env.ext.get_mut::<State>();
            format::snapshot(
                env.vm.mem(),
                state.gpu.as_mut().ok_or(UNAVAILABLE)?,
                &mut state.upload_admission,
                &mut state.upload_scratch,
                (source_format, address, pitch),
                (from.w, from.h),
                (&target.image, rectangle),
            )
            .ok_or(INVALID)?
        };
        Ok((
            owner,
            resource,
            level,
            (
                source_pitch,
                row,
                format::row_count(source_format, from.h),
                shadow,
                raw,
            ),
            Operation::Upload {
                resource,
                level,
                target,
                pixels,
                pitch,
                rectangle,
                guest,
            },
        ))
    })();
    match prepared {
        Ok((owner, resource, level, shadow, operation)) => {
            if level.is_none() {
                readback::invalidate_offscreen_shadow(env, resource);
            }
            let outcome = dispatch(env, owner, operation);
            surface_uploaded(env, resource, level, shadow, outcome)
        }
        Err(error) => {
            if error == UNAVAILABLE {
                adv_abi::warn_unavailable_service(
                    env,
                    "IDirect3DDevice9::UpdateSurface",
                    "unsupported surface upload format",
                );
            }
            ServiceOutcome::Return(error)
        }
    }
}

/// The guest copy of an uploaded surface: source pitch, row bytes, height,
/// destination address and pitch, and the uploaded bytes.
type Shadow = (u32, u32, u32, Option<(u64, u32)>, Vec<u8>);

fn surface_uploaded(
    env: &mut ServiceEnv<'_>,
    resource: Id,
    level: Option<u32>,
    shadow: Shadow,
    outcome: ServiceOutcome,
) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Return(0) => {
            let (source_pitch, row, height, destination, raw) = shadow;
            if matches!(
                com(env).get_identity(&env.services.objects, resource),
                Some(Payload::Resource(_))
            ) {
                if let Some((address, pitch)) = destination {
                    for y in 0..height {
                        let at = (y * source_pitch) as usize;
                        if env
                            .vm
                            .mem_mut()
                            .write(
                                address + u64::from(y) * u64::from(pitch),
                                &raw[at..at + row as usize],
                            )
                            .is_err()
                        {
                            return ServiceOutcome::Return(INVALID);
                        }
                    }
                }
                if let Some(level) = level
                    && let Some(Payload::Resource(r)) =
                        com(env).get_identity_mut(&mut env.services.objects, resource)
                {
                    r.levels[level as usize].dirty = None;
                    r.levels[level as usize].upload_probe = None;
                    if level == 0 {
                        return resources::level_zero_written(env, resource);
                    }
                }
            }
            ServiceOutcome::Return(0)
        }
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => ServiceOutcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                let outcome = then(env, resume);
                surface_uploaded(env, resource, level, shadow, outcome)
            }),
        },
        other => other,
    }
}

/// A fill uploads host pixels: readback and frame recording see an ordinary
/// write of the rectangle, as for an unlocked surface.
#[win32(d3d9, name = "IDirect3DDevice9::ColorFill", level = implement)]
fn color_fill(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    surface: GuestPtr<()>,
    rect: GuestPtr<RECT>,
    color: u32,
) -> Outcome {
    match read_rect(env, rect) {
        Ok(rect) => crate::run_service_with(env, |env| {
            fill(env, this.addr(), surface.addr(), rect, color)
        }),
        Err(error) => Outcome::Return(error),
    }
}

pub(super) fn fill(
    env: &mut ServiceEnv<'_>,
    this: u32,
    surface: u32,
    rect: Option<RECT>,
    color: u32,
) -> ServiceOutcome {
    let Some(owner) = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .filter(|_| device(env, this).is_some())
    else {
        return ServiceOutcome::Return(INVALID);
    };
    let Some(r) = resources::resource(env, surface) else {
        return ServiceOutcome::Return(INVALID);
    };
    // Render targets, offscreen plain surfaces and render-target texture
    // levels in the default pool accept fills.
    if r.kind != resources::Kind::Surface
        || r.device != owner
        || r.desc.Pool != 0
        || r.depth.is_some()
        || (r.container.is_some() && r.desc.Usage & 1 == 0)
        || resources::locked(env, r)
    {
        return ServiceOutcome::Return(INVALID);
    }
    let to = match bounded(rect, r.desc.Width, r.desc.Height) {
        Ok(rect) => rect,
        Err(error) => return ServiceOutcome::Return(error),
    };
    if r.desc.MultiSampleType != 0 {
        adv_abi::warn_unavailable_service(
            env,
            "IDirect3DDevice9::ColorFill",
            &format!(
                "fills support single-sample surfaces: multisample={}",
                r.desc.MultiSampleType
            ),
        );
        return ServiceOutcome::Return(UNAVAILABLE);
    }
    let format = r.desc.Format;
    let provider = env.ext.get::<State>().provider;
    let Some(target) = r.surface.and_then(|id| (provider.target)(env.ext, id)) else {
        return ServiceOutcome::Return(INVALID);
    };
    let (resource, level) = match r.container {
        Some(container) => (container, Some(r.level)),
        None => (
            com(env)
                .identity::<Payload>(&env.services.objects, surface.into())
                .unwrap(),
            None,
        ),
    };
    let Some((pixels, pitch)) = format::fill(&target.image, format, color, to) else {
        return ServiceOutcome::Return(INVALID);
    };
    if level.is_none() {
        readback::invalidate_offscreen_shadow(env, resource);
    }
    let admission = env.ext.get_mut::<State>().admit_upload();
    dispatch(
        env,
        owner,
        Operation::Upload {
            resource,
            level,
            target,
            pixels: Pixels::Host(Arc::new(pixels), UploadKey::Admission(admission)),
            guest: None,
            pitch,
            rectangle: to,
        },
    )
}

#[cfg(test)]
pub(super) mod tests;
