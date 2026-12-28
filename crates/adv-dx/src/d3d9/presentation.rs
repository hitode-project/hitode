//! Window composition and FLIP queue ownership for the implicit swap chain.
use super::*;
use adv_device::gpu::BlitMapping;
use adv_device::surface::{Rect, Region};
use adv_machine::text_records::Map;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Copy {
    width: u32,
    height: u32,
    transfer: Option<Transfer>,
}
impl Copy {
    pub(super) fn mapping(self, extent: [u32; 2]) -> Option<(Rect, Map)> {
        match self.transfer? {
            Transfer::Translate {
                source,
                destination,
            } => Some((destination, crate::text::rect_map(destination, source)?)),
            Transfer::Stretch { mapping, visible } => {
                let (scale, offset) = mapping.sampling(adv_device::gpu::Filter::Linear, extent);
                Some((visible, Map { scale, offset }))
            }
        }
    }

    fn covers_destination(self) -> bool {
        let visible = match self.transfer {
            Some(Transfer::Translate { destination, .. }) => destination,
            Some(Transfer::Stretch { visible, .. }) => visible,
            None => return false,
        };
        (visible.w, visible.h) == (self.width, self.height)
    }

    pub(super) fn key(self) -> u128 {
        super::recording::hash(self)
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
        let (source, destination) = match self.transfer {
            None => return damage,
            Some(Transfer::Stretch { visible, .. }) => {
                if !(comparable
                    && previous.transfer == self.transfer
                    && delta.is_some_and(|d| d.is_empty()))
                {
                    damage.add(visible.into());
                }
                return damage;
            }
            Some(Transfer::Translate {
                source,
                destination,
            }) => (source, destination),
        };
        let map = |r: Rect| Rect {
            x: destination.x + (r.x - source.x),
            y: destination.y + (r.y - source.y),
            ..r
        };
        let offset = |s: Rect, d: Rect| {
            (
                i64::from(d.x) - i64::from(s.x),
                i64::from(d.y) - i64::from(s.y),
            )
        };
        let overlap = match previous.transfer {
            Some(Transfer::Translate {
                source: s,
                destination: d,
            }) if comparable && offset(s, d) == offset(source, destination) => {
                Some(source.clipped(s))
            }
            _ => None,
        };
        let Some(o) = overlap.filter(|r| !r.empty()) else {
            damage.add(destination.into());
            return damage;
        };
        let s = source;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Transfer {
    Translate { source: Rect, destination: Rect },
    Stretch { mapping: BlitMapping, visible: Rect },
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
            Transfer::Translate {
                source: rect,
                destination: Rect {
                    x: (left + dx) as u32,
                    y: (top + dy) as u32,
                    ..rect
                },
            }
        })
    } else {
        let edges = |r: RECT| [r.left, r.top, r.right, r.bottom];
        let mapping = BlitMapping {
            source: edges(source),
            destination: edges(destination),
        };
        // Clip at pixel centres in destination space. Keep the original
        // edges for sampling, even when a signed RECT spans the whole desktop.
        let axis = |i: usize, src_max: u32, dst_max: u32| {
            let s = i128::from(mapping.source[i]);
            let d = i128::from(mapping.destination[i]);
            let sw = i128::from(mapping.source[i + 2]) - s;
            let dw = i128::from(mapping.destination[i + 2]) - d;
            let edge = |x: i128| {
                let numerator = (x - s) * dw;
                let center = d + (2 * numerator + sw - 1).div_euclid(2 * sw);
                center.clamp(0, i128::from(dst_max)) as u32
            };
            let lo = edge(s.max(0));
            let hi = edge((s + sw).min(i128::from(src_max)));
            (lo, hi.saturating_sub(lo))
        };
        let (x, w) = axis(0, parameters.BackBufferWidth, width);
        let (y, h) = axis(1, parameters.BackBufferHeight, height);
        let visible = Rect { x, y, w, h };
        (!visible.empty()).then_some(Transfer::Stretch { mapping, visible })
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
pub(super) fn prepare_flip(
    env: &mut Env<'_>,
    owner: Id,
    swap: swapchain::SwapTarget,
) -> Result<bool, Error> {
    let (p, existing) = match swap {
        swapchain::SwapTarget::Implicit => {
            let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, owner) else {
                unreachable!()
            };
            (d.parameters, d.flip_front)
        }
        swapchain::SwapTarget::Additional(chain_id) => {
            let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                com(env).get_identity(&env.sys.objects, chain_id)
            else {
                return Err(Error::Invalid("swap chain no longer exists".into()));
            };
            (chain.parameters, chain.flip_front)
        }
    };
    if p.SwapEffect != 2 {
        return Ok(false);
    }
    if existing.is_none() {
        let state = env.ext.get_mut::<State>();
        let insert = state.provider.insert;
        let gpu = state.gpu.as_mut().unwrap();
        let target = gpu
            .presentation_target(p.BackBufferWidth, p.BackBufferHeight, false)?
            .with_alpha_mode(format::alpha_mode(p.BackBufferFormat));
        gpu.clear(&target, Some([0.0, 0.0, 0.0, 1.0]), None)?;
        let front = insert(env.ext, target).map_err(Error::Unavailable)?;
        match swap {
            swapchain::SwapTarget::Implicit => {
                let Some(Payload::Device(d)) =
                    com(env).get_identity_mut(&mut env.sys.objects, owner)
                else {
                    unreachable!()
                };
                d.flip_front = Some(front);
            }
            swapchain::SwapTarget::Additional(chain_id) => {
                let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                    com(env).get_identity_mut(&mut env.sys.objects, chain_id)
                else {
                    release(env, Some(front));
                    return Err(Error::Invalid("swap chain no longer exists".into()));
                };
                chain.flip_front = Some(front);
            }
        }
    }
    Ok(true)
}

/// Rotate storage through the stable COM surfaces, including the front.
pub(super) fn flip(env: &mut Env<'_>, owner: Id, swap: swapchain::SwapTarget, composed: bool) {
    let (buffers, mut next): (smallvec::SmallVec<[_; 3]>, u32) = match swap {
        swapchain::SwapTarget::Implicit => {
            let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, owner) else {
                unreachable!()
            };
            (d.all_back_buffers().collect(), d.flip_front.unwrap())
        }
        swapchain::SwapTarget::Additional(chain_id) => {
            let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                com(env).get_identity(&env.sys.objects, chain_id)
            else {
                return;
            };
            (
                chain.all_back_buffers().collect(),
                chain.flip_front.unwrap(),
            )
        }
    };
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
    let previous = match swap {
        swapchain::SwapTarget::Implicit => {
            let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, owner)
            else {
                unreachable!()
            };
            d.surface = first;
            d.flip_front = Some(next);
            if !composed { d.front.take() } else { None }
        }
        swapchain::SwapTarget::Additional(chain_id) => {
            let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                com(env).get_identity_mut(&mut env.sys.objects, chain_id)
            else {
                return;
            };
            chain.surface = first;
            chain.flip_front = Some(next);
            if !composed { chain.front.take() } else { None }
        }
    };
    release(env, previous);
}

/// Align in destination space before clipping. Translate only the surviving
/// pixels so no tile expansion changes the source mapping or published delta.
fn translated_parts<'a>(
    damage: &Region,
    granularity: (u32, u32),
    source: Rect,
    destination: Rect,
    scratch: &'a mut Vec<Rect>,
) -> impl Iterator<Item = (Rect, Rect)> + use<'a> {
    damage.aligned_parts_into_as(8, granularity, scratch);
    scratch.iter().filter_map(move |r| {
        let part = r.clipped(destination);
        (!part.empty()).then(|| {
            let read = Rect {
                x: source.x + (part.x - destination.x),
                y: source.y + (part.y - destination.y),
                ..part
            };
            (read, part)
        })
    })
}

pub(super) fn execute(
    env: &mut Env<'_>,
    gpu: &mut Gpu,
    device: Id,
    swap: swapchain::SwapTarget,
    hwnd: u32,
    back_buffer: u32,
    copy: Copy,
) -> Result<u64, Error> {
    let provider = env.ext.get::<State>().provider;
    let Some(Payload::Device(d)) = com(env).get_identity(&env.sys.objects, device) else {
        return Err(Error::Invalid("COPY device no longer exists".into()));
    };
    let damage = recording::changed(&d.frame);
    let (old_front, submitted, last_copy) = match swap {
        swapchain::SwapTarget::Implicit => (d.front, d.frame.submitted, d.frame.last_copy),
        swapchain::SwapTarget::Additional(chain_id) => {
            let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                com(env).get_identity(&env.sys.objects, chain_id)
            else {
                return Err(Error::Invalid("COPY swap chain no longer exists".into()));
            };
            (chain.front, chain.submitted, chain.last_copy)
        }
    };
    let source = (provider.target)(env.ext, back_buffer)
        .ok_or_else(|| Error::Invalid("COPY back buffer no longer exists".into()))?;
    let (reuse, target) = if let Some(front) = old_front
        && let Some(target) = (provider.target)(env.ext, front)
        && (target.image.width(), target.image.height()) == (copy.width, copy.height)
    {
        (Some(front), target)
    } else {
        let target = gpu
            .presentation_target(copy.width, copy.height, false)?
            .with_alpha_mode(source.image.alpha_mode());
        (None, target)
    };
    // A direct Present supersedes the private composition. A failed one
    // can leave unpublished writes in it. Both invalidate last_copy.
    if !copy.covers_destination() && (reuse.is_none() || last_copy.is_none()) {
        gpu.clear(&target, Some([0.0, 0.0, 0.0, 1.0]), None)?;
        if let Some(id) = submitted {
            let previous = (provider.front_image)(env.ext, id).map_err(Error::Device)?;
            gpu.copy(
                &previous,
                Rect {
                    x: 0,
                    y: 0,
                    w: copy.width.min(previous.width()),
                    h: copy.height.min(previous.height()),
                },
                &target.image,
                0,
                0,
            )?;
        }
    }
    match copy.transfer {
        None => {}
        Some(Transfer::Stretch { mapping, visible }) => {
            gpu.blit_mapped(
                &source.image,
                mapping,
                &target.image,
                visible,
                adv_device::gpu::Filter::Linear,
            )?;
        }
        Some(Transfer::Translate {
            source: from,
            destination,
        }) => {
            if let Some(damage) = damage
                .as_ref()
                .filter(|d| !env.ext.get::<State>().verify_frames && !d.is_whole())
            {
                let granularity = gpu.device().caps().swap_copy_granularity;
                let scratch = &mut env.ext.get_mut::<State>().copy_scratch;
                for (read, part) in
                    translated_parts(damage, granularity, from, destination, scratch)
                {
                    gpu.copy(&source.image, read, &target.image, part.x, part.y)?;
                }
            } else {
                gpu.copy(
                    &source.image,
                    from,
                    &target.image,
                    destination.x,
                    destination.y,
                )?;
            }
        }
    }
    if let Some(front) = reuse {
        return (provider.present_copy)(env, hwnd, front, damage, gpu);
    }
    // Replacing a surface drops its submitted image. Keep the previous front
    // alive until the new size has actually been published.
    let front = (provider.insert)(env.ext, target).map_err(Error::Unavailable)?;
    let serial = (provider.present_copy)(env, hwnd, front, damage, gpu)
        .inspect_err(|_| release(env, Some(front)))?;
    match swap {
        swapchain::SwapTarget::Implicit => {
            let Some(Payload::Device(d)) = com(env).get_identity_mut(&mut env.sys.objects, device)
            else {
                unreachable!()
            };
            d.front = Some(front);
        }
        swapchain::SwapTarget::Additional(chain_id) => {
            let Some(Payload::SwapChain(swapchain::SwapChain::Additional(chain))) =
                com(env).get_identity_mut(&mut env.sys.objects, chain_id)
            else {
                release(env, Some(front));
                return Err(Error::Invalid("COPY swap chain no longer exists".into()));
            };
            chain.front = Some(front);
        }
    }
    release(env, old_front);
    Ok(serial)
}

pub(super) fn release(env: &mut Env<'_>, front: Option<u32>) {
    if let Some(front) = front {
        let provider = env.ext.get::<State>().provider;
        let _ = (provider.remove)(env.ext, env.cpu, front);
    }
}

#[cfg(test)]
mod tests;
