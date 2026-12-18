//! Window composition and FLIP queue ownership for the implicit swap chain.
use super::*;
use adv_device::surface::{Rect, Region};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Copy {
    width: u32,
    height: u32,
    transfer: Option<Transfer>,
}
impl Copy {
    /// The window rectangle the copy writes and the back buffer one it reads.
    pub(super) fn rects(self) -> Option<(Rect, Rect)> {
        self.transfer.map(|t| (t.destination, t.source))
    }

    pub(super) fn key(self) -> u128 {
        super::recording::hash((
            self.width,
            self.height,
            self.transfer.map(|t| {
                (
                    super::recording::rect(t.source),
                    super::recording::rect(t.destination),
                )
            }),
        ))
    }

    pub(super) fn damage(
        self,
        previous: Option<Self>,
        delta: Option<&Region>,
        comparable: bool,
    ) -> Region {
        let size = (self.width, self.height);
        let Some(previous) = previous.filter(|p| (p.width, p.height) == size) else {
            return Region::whole(size);
        };
        let mut damage = Region::empty(size);
        let Some(t) = self.transfer else {
            return damage;
        };
        if (t.source.w, t.source.h) != (t.destination.w, t.destination.h) {
            let unchanged =
                comparable && previous.transfer == Some(t) && delta.is_some_and(|d| d.is_empty());
            if !unchanged {
                damage.add(t.destination.into());
            }
            return damage;
        }
        let map = |r: Rect| Rect {
            x: t.destination.x + (r.x - t.source.x),
            y: t.destination.y + (r.y - t.source.y),
            ..r
        };
        let offset = |t: Transfer| {
            (
                i64::from(t.destination.x) - i64::from(t.source.x),
                i64::from(t.destination.y) - i64::from(t.source.y),
            )
        };
        let overlap = previous
            .transfer
            .filter(|p| {
                comparable
                    && (p.source.w, p.source.h) == (p.destination.w, p.destination.h)
                    && offset(*p) == offset(t)
            })
            .map(|p| t.source.clipped(p.source))
            .filter(|r| !r.empty());
        let Some(o) = overlap else {
            damage.add(t.destination.into());
            return damage;
        };
        let s = t.source;
        let bottom = o.y + o.h;
        let right = o.x + o.w;
        for r in [
            Rect { h: o.y - s.y, ..s },
            Rect {
                y: bottom,
                h: s.y + s.h - bottom,
                ..s
            },
            Rect {
                x: s.x,
                y: o.y,
                w: o.x - s.x,
                h: o.h,
            },
            Rect {
                x: right,
                w: s.x + s.w - right,
                ..o
            },
        ] {
            damage.add(map(r).into());
        }
        if let Some(delta) = delta {
            for r in adv_device::surface::rects(delta) {
                let r = r.clipped(o);
                if !r.empty() {
                    damage.add(map(r).into());
                }
            }
        }
        damage
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Transfer {
    source: Rect,
    destination: Rect,
}

fn dirty_region(env: &Env<'_>, dirty: GuestPtr<()>) -> Result<(), u32> {
    if dirty.is_null() {
        return Ok(());
    }
    let header = GuestPtr::<[u32; 8]>::new(dirty.addr())
        .read(env.cpu)
        .map_err(|_| INVALID)?;
    let bytes = header[2].checked_mul(16).ok_or(INVALID)?;
    if header[0] != 32 || header[1] != 1 || (header[3] != 0 && header[3] < bytes) {
        return Err(INVALID);
    }
    let length = 32u32.checked_add(bytes.max(header[3])).ok_or(INVALID)?;
    adv_abi::guest::check_range(env.cpu, dirty.addr(), length, Prot::READ).map_err(|_| INVALID)
}

pub(super) fn validate(
    env: &mut Env<'_>,
    parameters: D3DPRESENT_PARAMETERS,
    source: GuestPtr<RECT>,
    destination: GuestPtr<RECT>,
    override_window: u32,
    dirty: GuestPtr<()>,
) -> Result<Option<Copy>, u32> {
    if parameters.SwapEffect != 3 {
        if !dirty.is_null() {
            return Err(INVALID);
        }
        if source.is_null()
            && destination.is_null()
            && (override_window == 0 || override_window == parameters.hDeviceWindow)
        {
            return Ok(None);
        }
    }
    let source = if source.is_null() {
        None
    } else {
        Some(source.read(env.cpu).map_err(|_| INVALID)?)
    };
    let destination = if destination.is_null() {
        None
    } else {
        Some(destination.read(env.cpu).map_err(|_| INVALID)?)
    };
    dirty_region(env, dirty)?;
    let provider = env.ext.get::<State>().provider;
    let window = if override_window == 0 {
        parameters.hDeviceWindow
    } else {
        override_window
    };
    let (width, height) =
        (provider.window)(env.ext, &env.sys.objects, window, None).ok_or(INVALID)?;
    for rectangle in [source, destination].into_iter().flatten() {
        if rectangle.right <= rectangle.left || rectangle.bottom <= rectangle.top {
            return Err(INVALID);
        }
    }
    if window != parameters.hDeviceWindow {
        adv_abi::warn_unavailable(
            env,
            "IDirect3DDevice9::Present",
            "presentation to another destination window is unavailable",
        );
        return Err(UNAVAILABLE);
    }
    let bounds = |width: u32, height: u32| RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };
    if width == 0
        || height == 0
        || width > i32::MAX as u32
        || height > i32::MAX as u32
        || parameters.BackBufferWidth == 0
        || parameters.BackBufferHeight == 0
        || parameters.BackBufferWidth > i32::MAX as u32
        || parameters.BackBufferHeight > i32::MAX as u32
    {
        return Err(INVALID);
    }
    let source =
        source.unwrap_or_else(|| bounds(parameters.BackBufferWidth, parameters.BackBufferHeight));
    let destination = destination.unwrap_or_else(|| bounds(width, height));
    let source_width = i64::from(source.right) - i64::from(source.left);
    let source_height = i64::from(source.bottom) - i64::from(source.top);
    let dest_width = i64::from(destination.right) - i64::from(destination.left);
    let dest_height = i64::from(destination.bottom) - i64::from(destination.top);
    let transfer = if source_width == dest_width && source_height == dest_height {
        // Equal-size rectangles are a translation. Clip both rectangles together,
        // retaining the original source/destination pixel correspondence.
        let dx = i64::from(destination.left) - i64::from(source.left);
        let dy = i64::from(destination.top) - i64::from(source.top);
        let left = i64::from(source.left).max(0).max(-dx);
        let top = i64::from(source.top).max(0).max(-dy);
        let right = i64::from(source.right)
            .min(i64::from(parameters.BackBufferWidth))
            .min(i64::from(width) - dx);
        let bottom = i64::from(source.bottom)
            .min(i64::from(parameters.BackBufferHeight))
            .min(i64::from(height) - dy);
        (left < right && top < bottom).then(|| {
            let rect = Rect {
                x: left as u32,
                y: top as u32,
                w: (right - left) as u32,
                h: (bottom - top) as u32,
            };
            Transfer {
                source: rect,
                destination: Rect {
                    x: (left + dx) as u32,
                    y: (top + dy) as u32,
                    ..rect
                },
            }
        })
    } else {
        // Check whether the stretched mapping intersects both the back buffer
        // and the destination window using exact i128 rational coordinates
        // (scaled by `sw > 0`) so extreme i32 RECT spans cannot overflow or
        // round away narrow overlaps.
        let axis_visible =
            |s0: i128, s1: i128, s_max: i128, d0: i128, d1: i128, d_max: i128| -> bool {
                let s_lo = s0.max(0);
                let s_hi = s1.min(s_max);
                let d_lo = d0.max(0);
                let d_hi = d1.min(d_max);
                if s_lo >= s_hi || d_lo >= d_hi {
                    return false;
                }
                let sw = s1 - s0;
                let dw = d1 - d0;
                let mapped_lo = d0 * sw + (s_lo - s0) * dw;
                let mapped_hi = d0 * sw + (s_hi - s0) * dw;
                mapped_lo.max(d_lo * sw) < mapped_hi.min(d_hi * sw)
            };
        let visible = axis_visible(
            i128::from(source.left),
            i128::from(source.right),
            i128::from(parameters.BackBufferWidth),
            i128::from(destination.left),
            i128::from(destination.right),
            i128::from(width),
        ) && axis_visible(
            i128::from(source.top),
            i128::from(source.bottom),
            i128::from(parameters.BackBufferHeight),
            i128::from(destination.top),
            i128::from(destination.bottom),
            i128::from(height),
        );
        if !visible {
            None
        } else if source.left == 0
            && source.top == 0
            && i64::from(source.right) == i64::from(parameters.BackBufferWidth)
            && i64::from(source.bottom) == i64::from(parameters.BackBufferHeight)
            && destination.left >= 0
            && destination.top >= 0
            && i64::from(destination.right) <= i64::from(width)
            && i64::from(destination.bottom) <= i64::from(height)
        {
            // Stretched gpu.blit maps the entire source onto destination without
            // a separate clip rect, so only unclipped full-source stretches can
            // preserve the exact sampling ratio.
            Some(Transfer {
                source: Rect {
                    x: 0,
                    y: 0,
                    w: parameters.BackBufferWidth,
                    h: parameters.BackBufferHeight,
                },
                destination: Rect {
                    x: destination.left as u32,
                    y: destination.top as u32,
                    w: dest_width as u32,
                    h: dest_height as u32,
                },
            })
        } else {
            adv_abi::warn_unavailable(
                env,
                "IDirect3DDevice9::Present",
                "presentation with partial-source or clipped rectangle stretching is unavailable",
            );
            return Err(UNAVAILABLE);
        }
    };
    // RGNDATA is an optimization hint. D3D9 explicitly allows copying the whole
    // source rectangle instead of only the hinted pixels.
    Ok(Some(Copy {
        width,
        height,
        transfer,
    }))
}

/// Reserve the initial front before publishing. Only a successful Present
/// advances the queue, including when the GPU suspends and retries a frame.
pub(super) fn prepare_flip(env: &mut Env<'_>, owner: Id) -> Result<bool, Error> {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, owner) else {
        unreachable!()
    };
    let p = d.parameters;
    if p.SwapEffect != 2 {
        return Ok(false);
    }
    if d.flip_front.is_none() {
        let state = env.ext.get_mut::<State>();
        let insert = state.provider.insert;
        let gpu = state.gpu.as_mut().unwrap();
        let target = gpu
            .presentation_target(p.BackBufferWidth, p.BackBufferHeight, false)?
            .with_alpha_mode(targets::alpha_mode(p.BackBufferFormat));
        gpu.clear(&target, Some([0.0, 0.0, 0.0, 1.0]), None)?;
        let front = insert(env.ext, target).map_err(Error::Unavailable)?;
        let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner)
        else {
            unreachable!()
        };
        d.flip_front = Some(front);
    }
    Ok(true)
}

/// Rotate storage through the stable COM surfaces, including the front.
pub(super) fn flip(env: &mut Env<'_>, owner: Id, composed: bool) {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, owner) else {
        unreachable!()
    };
    let buffers: smallvec::SmallVec<[_; 3]> = d.all_back_buffers().collect();
    let mut next = d.flip_front.unwrap();
    let mut first = next;
    for id in buffers.into_iter().rev() {
        let Some(Payload::Resource(r)) = com(env).get_identity_mut(&mut env.sys.objects, id) else {
            unreachable!()
        };
        first = next;
        next = r.surface.replace(next).unwrap();
        let pointer = r.pointer;
        recording::forget(env, owner, Some(id), pointer);
    }
    let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner) else {
        unreachable!()
    };
    d.surface = first;
    d.flip_front = Some(next);
    if !composed {
        let previous = d.front.take();
        release(env, previous);
    }
}

pub(super) fn execute(
    env: &mut Env<'_>,
    gpu: &mut Gpu,
    device: Id,
    hwnd: u32,
    back_buffer: u32,
    copy: Copy,
) -> Result<u64, Error> {
    let provider = env.ext.get::<State>().provider;
    let (old_front, flip_front, damage) = match com(env).get_identity(&env.sys.objects, device) {
        Some(Payload::Device(d)) => (d.front, d.flip_front, recording::changed(&d.frame)),
        _ => return Err(Error::Invalid("COPY device no longer exists".into())),
    };
    let old_target = old_front
        .or(flip_front)
        .and_then(|surface| (provider.target)(env.ext, surface));
    let source = (provider.target)(env.ext, back_buffer)
        .ok_or_else(|| Error::Invalid("COPY back buffer no longer exists".into()))?;
    let (front, target) = if let (Some(front), Some(target)) = (old_front, old_target.as_ref())
        && (target.image.width(), target.image.height()) == (copy.width, copy.height)
    {
        (front, target.clone())
    } else {
        let target = gpu
            .presentation_target(copy.width, copy.height, false)?
            .with_alpha_mode(source.image.alpha_mode());
        gpu.clear(&target, Some([0.0, 0.0, 0.0, 1.0]), None)?;
        if let Some(old) = old_target {
            gpu.copy(
                &old.image,
                Rect {
                    x: 0,
                    y: 0,
                    w: copy.width.min(old.image.width()),
                    h: copy.height.min(old.image.height()),
                },
                &target.image,
                0,
                0,
            )?;
        }
        let front = if let Some(front) = old_front {
            (provider.replace)(env.ext, front, target.clone()).map_err(Error::Invalid)?;
            front
        } else {
            let front = (provider.insert)(env.ext, target.clone()).map_err(Error::Unavailable)?;
            let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, device)
            else {
                let _ = (provider.remove)(env.ext, env.cpu, front);
                return Err(Error::Invalid("COPY device no longer exists".into()));
            };
            d.front = Some(front);
            front
        };
        (front, target)
    };
    if let Some(transfer) = copy.transfer {
        if (transfer.source.w, transfer.source.h)
            != (transfer.destination.w, transfer.destination.h)
        {
            gpu.blit(
                &source.image,
                transfer.source,
                &target.image,
                transfer.destination,
                adv_device::gpu::Filter::Linear,
            )?;
        } else if let Some(damage) = damage
            .as_ref()
            .filter(|d| !env.ext.get::<State>().verify_frames && !d.is_whole())
        {
            let destination = transfer.destination;
            for part in damage.parts(8) {
                let part = Rect::from(part).clipped(destination);
                if !part.empty() {
                    let read = Rect {
                        x: transfer.source.x + (part.x - destination.x),
                        y: transfer.source.y + (part.y - destination.y),
                        ..part
                    };
                    gpu.copy(&source.image, read, &target.image, part.x, part.y)?;
                }
            }
        } else {
            gpu.copy(
                &source.image,
                transfer.source,
                &target.image,
                transfer.destination.x,
                transfer.destination.y,
            )?;
        }
    }
    // COPY presentation preserves pixels outside its destination rectangle via
    // swap age-repair on the shared front surface.
    (provider.present_copy)(env, hwnd, front, damage, gpu)
}

pub(super) fn release(env: &mut Env<'_>, front: Option<u32>) {
    if let Some(front) = front {
        let provider = env.ext.get::<State>().provider;
        let _ = (provider.remove)(env.ext, env.cpu, front);
    }
}

#[cfg(test)]
mod tests;
