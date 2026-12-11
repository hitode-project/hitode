//! IDirect3DDevice8::CopyRects as the Direct3D 9 copy each pool pair has:
//! UpdateSurface uploads system memory, StretchRect copies between default
//! surfaces, GetRenderTargetData reads a whole target back, and surfaces the
//! CPU can lock copy their rows.
use super::*;
use adv_abi::types::{D3DLOCKED_RECT, POINT, RECT};
use adv_device::surface::Rect;

const DEFAULT: i32 = 0;
const MANAGED: i32 = 1;
const SYSTEM: i32 = 2;
const READ_ONLY: u32 = 0x10;

pub(super) fn register(registry: &mut Registry) {
    registry.register(copy_rects_ABI);
}

#[derive(Clone, Copy)]
enum Route {
    Upload,
    Stretch,
    Readback,
    Rows,
}
/// One rectangle of the source and where it lands.
#[derive(Clone, Copy)]
struct Entry {
    from: Rect,
    to: Rect,
}
/// Guest scratch the Direct3D 9 calls read their arguments from.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Arguments {
    from: RECT,
    to: RECT,
    point: POINT,
    locks: [D3DLOCKED_RECT; 2],
}
#[derive(Clone, Copy)]
struct Job {
    device: GuestPtr<()>,
    source: GuestPtr<()>,
    destination: GuestPtr<()>,
    format: u32,
    route: Route,
    scratch: u32,
}
impl Job {
    fn field<T>(&self, offset: usize) -> GuestPtr<T> {
        GuestPtr::new(self.scratch + offset as u32)
    }
}

#[win32(d3d8, name = "IDirect3DDevice8::CopyRects", level = implement)]
fn copy_rects(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<()>,
    rects: GuestPtr<RECT>,
    count: u32,
    destination: GuestPtr<()>,
    points: GuestPtr<POINT>,
) -> Outcome {
    let (route, entries, format) = match plan(env, this, source, rects, count, destination, points)
    {
        Ok(plan) => plan,
        Err(code) => return Outcome::Return(code),
    };
    let Some(scratch) = alloc(env, std::mem::size_of::<Arguments>() as u32) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    let copy = Job {
        device: this,
        source,
        destination,
        format,
        route,
        scratch,
    };
    let outcome = entry(env, copy, entries, 0);
    after(env, outcome, move |env, outcome| {
        free(env, scratch);
        outcome
    })
}

fn plan(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<()>,
    rects: GuestPtr<RECT>,
    count: u32,
    destination: GuestPtr<()>,
    points: GuestPtr<POINT>,
) -> Result<(Route, Vec<Entry>, u32), u32> {
    let owner = com(env)
        .identity::<Payload>(&env.sys.objects, this.addr())
        .filter(|_| device(env, this.addr()).is_some())
        .ok_or(INVALID)?;
    let surface = |pointer: GuestPtr<()>| {
        resources::resource(env, pointer.addr())
            .filter(|r| r.kind == resources::Kind::Surface && r.device == owner)
            .map(|r| r.desc)
            .ok_or(INVALID)
    };
    let (from, to) = (surface(source)?, surface(destination)?);
    if from.Format != to.Format || (rects.is_null() && count > 1) {
        return Err(INVALID);
    }
    let route = match (from.Pool, to.Pool) {
        (SYSTEM, DEFAULT) => Route::Upload,
        (DEFAULT, DEFAULT) => Route::Stretch,
        (DEFAULT, SYSTEM) => Route::Readback,
        (MANAGED | SYSTEM, MANAGED | SYSTEM) => Route::Rows,
        (source, destination) => {
            adv_abi::warn_unavailable(
                env,
                "IDirect3DDevice8::CopyRects",
                &format!("pool {source} to pool {destination}"),
            );
            return Err(UNAVAILABLE);
        }
    };
    let count = if rects.is_null() { 1 } else { count };
    let mut entries = Vec::with_capacity(count as usize);
    for index in 0..count {
        let rect = if rects.is_null() {
            RECT {
                left: 0,
                top: 0,
                right: from.Width as i32,
                bottom: from.Height as i32,
            }
        } else {
            rects
                .offset(index)
                .and_then(|p| p.read(env.cpu))
                .map_err(|_| INVALID)?
        };
        let point = if points.is_null() {
            POINT {
                x: rect.left,
                y: rect.top,
            }
        } else {
            points
                .offset(index)
                .and_then(|p| p.read(env.cpu))
                .map_err(|_| INVALID)?
        };
        if rect.left < 0 || rect.top < 0 || rect.right <= rect.left || rect.bottom <= rect.top {
            return Err(INVALID);
        }
        if point.x < 0 || point.y < 0 {
            return Err(INVALID);
        }
        let from_rect = Rect {
            x: rect.left as u32,
            y: rect.top as u32,
            w: (rect.right - rect.left) as u32,
            h: (rect.bottom - rect.top) as u32,
        };
        let to_rect = Rect {
            x: point.x as u32,
            y: point.y as u32,
            ..from_rect
        };
        if !format::valid_rect(from.Format, from.Width, from.Height, from_rect)
            || !format::valid_rect(to.Format, to.Width, to.Height, to_rect)
        {
            return Err(INVALID);
        }
        entries.push(Entry {
            from: from_rect,
            to: to_rect,
        });
    }
    // GetRenderTargetData reads whole surfaces only.
    if let Route::Readback = route {
        let whole = Rect {
            x: 0,
            y: 0,
            w: from.Width,
            h: from.Height,
        };
        let covers = matches!(&entries[..], [e] if e.from == whole && e.to == whole);
        if !covers || (from.Width, from.Height) != (to.Width, to.Height) {
            adv_abi::warn_unavailable(
                env,
                "IDirect3DDevice8::CopyRects",
                "part of a default surface to system memory",
            );
            return Err(UNAVAILABLE);
        }
    }
    Ok((route, entries, from.Format))
}

fn entry(env: &mut Env<'_>, copy: Job, entries: Vec<Entry>, index: usize) -> Outcome {
    let Some(&Entry { from, to }) = entries.get(index) else {
        return Outcome::Return(0);
    };
    let rect = |r: Rect| RECT {
        left: r.x as i32,
        top: r.y as i32,
        right: (r.x + r.w) as i32,
        bottom: (r.y + r.h) as i32,
    };
    let arguments = Arguments {
        from: rect(from),
        to: rect(to),
        point: POINT {
            x: to.x as i32,
            y: to.y as i32,
        },
        locks: bytemuck::Zeroable::zeroed(),
    };
    if env
        .cpu
        .write(copy.scratch, bytemuck::bytes_of(&arguments))
        .is_err()
    {
        return Outcome::Return(INVALID);
    }
    let (from_rect, to_rect) = (copy.field(0), copy.field(16));
    let outcome = match copy.route {
        Route::Upload => stretch::update_surface(
            env,
            copy.device,
            copy.source,
            from_rect,
            copy.destination,
            copy.field(32),
        ),
        Route::Stretch => stretch::stretch(
            env,
            copy.device,
            copy.source,
            from_rect,
            copy.destination,
            to_rect,
            0,
        ),
        Route::Readback => {
            readback::transfer_detached(env, copy.device, copy.source, copy.destination)
        }
        Route::Rows => rows(env, copy, from),
    };
    after(env, outcome, move |env, outcome| match outcome {
        Outcome::Return(0) => entry(env, copy, entries, index + 1),
        outcome => outcome,
    })
}

/// Lock both surfaces and copy the rectangle's rows.
fn rows(env: &mut Env<'_>, copy: Job, from: Rect) -> Outcome {
    let (source_lock, destination_lock) = (copy.field(40), copy.field(48));
    let outcome = readback::lock_internal(env, copy.source, source_lock, copy.field(0), READ_ONLY);
    after(env, outcome, move |env, outcome| {
        if !matches!(outcome, Outcome::Return(0)) {
            return outcome;
        }
        let outcome =
            readback::lock_internal(env, copy.destination, destination_lock, copy.field(16), 0);
        after(env, outcome, move |env, outcome| {
            if !matches!(outcome, Outcome::Return(0)) {
                let unlocked = readback::unlock_internal(env, copy.source);
                return after(env, unlocked, move |_, _| outcome);
            }
            let code = copy_rows(env, copy, from, source_lock, destination_lock);
            let unlocked = readback::unlock_internal(env, copy.destination);
            after(env, unlocked, move |env, unlocked| {
                let source = readback::unlock_internal(env, copy.source);
                after(env, source, move |_, source| match (code, unlocked) {
                    (0, Outcome::Return(0)) => source,
                    (0, unlocked) => unlocked,
                    (code, _) => Outcome::Return(code),
                })
            })
        })
    })
}
fn copy_rows(
    env: &mut Env<'_>,
    copy: Job,
    from: Rect,
    source: GuestPtr<D3DLOCKED_RECT>,
    destination: GuestPtr<D3DLOCKED_RECT>,
) -> u32 {
    let (Ok(source), Ok(destination)) = (source.read(env.cpu), destination.read(env.cpu)) else {
        return INVALID;
    };
    let Some(row) = format::pitch(copy.format, from.w) else {
        return UNAVAILABLE;
    };
    let mut bytes = vec![0; row as usize];
    for line in 0..format::row_count(copy.format, from.h) {
        let read = source.pBits + line * source.Pitch as u32;
        let write = destination.pBits + line * destination.Pitch as u32;
        if env.cpu.read(read, &mut bytes).is_err() || env.cpu.write(write, &bytes).is_err() {
            return INVALID;
        }
    }
    0
}

/// Run `then` on the outcome `outcome` ends with, after any guest call,
/// wait or deferral it starts.
fn after(
    env: &mut Env<'_>,
    outcome: Outcome,
    then: impl FnOnce(&mut Env<'_>, Outcome) -> Outcome + 'static,
) -> Outcome {
    match outcome {
        Outcome::Call {
            target,
            args,
            then: resume,
            stack,
            unwindable,
        } => Outcome::Call {
            target,
            args,
            stack,
            unwindable,
            then: Box::new(move |env, value| {
                let outcome = resume(env, value);
                after(env, outcome, then)
            }),
        },
        Outcome::Block {
            wait,
            then: resume,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, value| {
                let outcome = resume(env, value);
                after(env, outcome, then)
            }),
        },
        Outcome::Defer { then: resume } => Outcome::defer(move |env| {
            let outcome = resume(env);
            after(env, outcome, then)
        }),
        outcome => then(env, outcome),
    }
}
