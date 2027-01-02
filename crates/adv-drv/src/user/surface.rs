//! Window surfaces. As Wine's Mac driver wraps its own pixels, the driver
//! gives win32u a surface over guest pixels it owns, so GDI draws a window
//! straight into what the host presents. win32u rounds a surface up to whole
//! tiles. The base window's frames are a store view of its client area,
//! presented without copying; other shown top-level windows show as planes
//! over it (WINE-GFX-10).
use std::collections::HashMap;
use std::time::{Duration, Instant};

use adv_abi::{Conv, Env, Outcome, Registry};
use adv_device::surface::{PixelFormat, Plane, PlaneSource, Rect, SurfaceMemory, SurfaceStore};
use adv_machine::outcome::Resume;
use adv_machine::{CtxId, Ext, ServiceEnv, ServiceOutcome};
use adv_nt::native;

use super::{MODULE, is_desktop, surface_funcs, user32, window};
use crate::guest::{self, Field, free_slot, slot};
use crate::{Provider, ServiceHandler};

/// The host functions of `struct window_surface_funcs`, in its order.
pub(crate) const FUNCS: [(&str, ServiceHandler); 3] = [
    ("SurfaceSetClip", |_| ServiceOutcome::Return(0)),
    ("SurfaceFlush", flush),
    ("SurfaceDestroy", destroy),
];

/// `struct window_surface` of win32u, to which the driver adds no fields.
struct Layout {
    size: u32,
    rect: u32,
    mutex: u32,
    bounds: u32,
    color_key: u32,
    alpha_mask: u32,
    shape_region: u32,
    shape_bitmap: u32,
}
const I386: Layout = Layout {
    size: 108,
    rect: native::WINDOW_SURFACE_RECT,
    mutex: native::WINDOW_SURFACE_MUTEX,
    bounds: native::WINDOW_SURFACE_BOUNDS,
    color_key: native::WINDOW_SURFACE_COLOR_KEY,
    alpha_mask: native::WINDOW_SURFACE_ALPHA_MASK,
    shape_region: native::WINDOW_SURFACE_SHAPE_REGION,
    shape_bitmap: native::WINDOW_SURFACE_SHAPE_BITMAP,
};
const AMD64: Layout = Layout {
    size: 160,
    rect: 40,
    mutex: 56,
    bounds: 96,
    color_key: 124,
    alpha_mask: 132,
    shape_region: 136,
    shape_bitmap: 144,
};
const WS_MINIMIZE: u32 = 0x2000_0000;
const WS_DISABLED: u32 = 0x0800_0000;
const SWP_NOSIZE: u32 = 0x1;
const SWP_NOZORDER: u32 = 0x4;
const SWP_NOACTIVATE: u32 = 0x10;
const D3DDDIFMT_A8R8G8B8: u32 = 21;

/// A window surface's pixels and the store view that presents them.
struct Surface {
    hwnd: u32,
    pixels: u64,
    width: u32,
    height: u32,
    /// The store surface over the window's part, with its size and first pixel.
    view: Option<(u32, u32, u32, u64)>,
    /// Whether win32u has flushed it: only drawn windows show.
    drawn: bool,
    /// Created with win32u's `layered` flag: `pixels` hold premultiplied alpha.
    layered: bool,
}

/// The driver's window surfaces, by address, plus an optional counter deadline
/// while clean exclusively graphics-fronted windows skip repeated GDI polling.
#[derive(Default)]
struct Surfaces(HashMap<u64, Surface>, Option<u64>);

pub(super) fn register(registry: &mut Registry) {
    registry.add(
        MODULE,
        "CreateWindowSurface",
        Conv::Cdecl { argc: 4 },
        |env| crate::run_service(env, 4, create),
    );
    registry.add(MODULE, "SurfaceSetClip", Conv::Cdecl { argc: 3 }, |env| {
        crate::run_service(env, 3, FUNCS[0].1)
    });
    registry.add(MODULE, "SurfaceFlush", Conv::Cdecl { argc: 8 }, |env| {
        crate::run_service(env, 8, flush)
    });
    registry.add(MODULE, "SurfaceDestroy", Conv::Cdecl { argc: 1 }, |env| {
        crate::run_service(env, 1, destroy)
    });
}

/// Unwrap, or end the call with the error.
macro_rules! check {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => return ServiceOutcome::Fail(format!("{MODULE}: {error}")),
        }
    };
}

fn rect(env: &ServiceEnv<'_>, at: u64) -> Result<[i32; 4], String> {
    let mut bytes = [0; 16];
    guest::read(env, at, &mut bytes)?;
    Ok([
        i32::from_le_bytes(bytes[0..4].try_into().unwrap()),
        i32::from_le_bytes(bytes[4..8].try_into().unwrap()),
        i32::from_le_bytes(bytes[8..12].try_into().unwrap()),
        i32::from_le_bytes(bytes[12..16].try_into().unwrap()),
    ])
}

/// Fast check matching [`native::window_surface_dirty`]'s empty-bounds rejection
/// before reading the surface rectangle or mutex.
#[inline]
fn bounds_empty(bounds: [i32; 4]) -> bool {
    let left = (bounds[0] & !7).max(0);
    let top = bounds[1].max(0);
    let right = bounds[2].wrapping_add(7) & !7;
    left >= right || top >= bounds[3]
}

fn throttle_interval_ticks() -> u64 {
    static TICKS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *TICKS.get_or_init(|| (adv_cpu::backend::host_tick_hz() / 250).max(1))
}

/// Whether all visible window surfaces are backed by active non-GDI graphics
/// fronts, allowing clean wait/preemption boundaries to throttle guest polling.
fn can_throttle_wide_scan(ext: &Ext) -> bool {
    let Some(store) = ext.try_get::<SurfaceStore>() else {
        return false;
    };
    if store.stats.presentations == 0 {
        return false;
    }
    let surfaces = &ext.get::<Surfaces>().0;
    surfaces.values().all(|surface| {
        if !super::client_geometry(ext, surface.hwnd).is_some_and(|(_, visible)| visible) {
            return true;
        }
        if surface.layered {
            return false;
        }
        let top = super::input::top_level(ext, surface.hwnd);
        super::input::front_for(ext, top)
            .is_some_and(|front| !front.shared_with_gdi && store.contains(front.source))
    })
}

/// A guest call to win32u.so's export `name`.
fn call<A: Into<u64>>(
    env: &mut ServiceEnv<'_>,
    name: &str,
    args: impl IntoIterator<Item = A>,
    then: impl FnOnce(&mut ServiceEnv<'_>, Resume) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let target = check!(guest::win32u(env, name));
    guest::call(env, target, args, then)
}

/// CreateWindowSurface(hwnd, layered, surface_rect, surface).
pub(super) fn create(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let [hwnd, layered] = [0, 1].map(|i| guest::arg(env, i) as u32);
    let layered = layered != 0;
    let [bounds, output] = [2, 3].map(|i| guest::arg(env, i));
    let previous = check!(guest::read_pointer(env, output));
    if previous != 0 && guest::read_pointer(env, previous).ok() == Some(surface_funcs(env)) {
        let surfaces = env.ext.get_or_default::<Surfaces>();
        if let Some(surface) = surfaces.0.get_mut(&previous) {
            surface.layered = layered;
            surfaces.1 = None;
        }
        return ServiceOutcome::Return(1);
    }
    // The desktop presents nothing, but its DCs span the virtual screen:
    // exactly, where win32u's own surface would round it up to whole tiles
    // and the 1×1 default would clip it.
    let bounds = if is_desktop(env, hwnd) {
        super::display::screen(env)
    } else {
        bounds
    };
    let [left, top, right, bottom] = check!(rect(env, bounds));
    let (width, height) = (right - left, bottom - top);
    if width <= 0 || height <= 0 {
        // Keep win32u's default surface.
        return ServiceOutcome::Return(1);
    }
    let (width, height) = (width as u32, height as u32);
    if previous == 0 {
        return wrap(env, hwnd, layered, bounds, output, width, height);
    }
    call(env, "window_surface_release", [previous], move |env, _| {
        check!(guest::write_pointer(env, output, 0));
        wrap(env, hwnd, layered, bounds, output, width, height)
    })
}

/// Bytes behind a surface: a flush presents the client area as a view of whole
/// pitches from its first pixel, which runs up to one pitch past the last row.
fn storage(pitch: u32, height: u32) -> u32 {
    pitch * (height + 1)
}

/// Wrap new store pixels in a bitmap and make the window surface over it.
fn wrap(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    layered: bool,
    bounds: u64,
    output: u64,
    width: u32,
    height: u32,
) -> ServiceOutcome {
    let pitch = width * 4;
    let pixels = check!(guest::alloc(env, storage(pitch, height)));
    // The window is still being created. A window DC here would cache
    // the hidden desktop's empty visible region for the first GetDC(NULL).
    call(
        env,
        "NtGdiCreateCompatibleDC",
        [0u32],
        move |env, device| {
            let device = device.value();
            let desc = check!(slot(env));
            // D3DKMT_CREATEDCFROMMEMORY: pMemory, Format, Width, Height, Pitch,
            // hDeviceDc, pColorTable, hDc and hBitmap.
            let [device_at, table, dc_at, bitmap_at] =
                guest::pick(env.ext, [20, 24, 28, 32], [24, 32, 40, 48]);
            let format = guest::pick(env.ext, 4, 8);
            check!(guest::write_fields(
                env,
                desc.into(),
                &[
                    (0, Field::Pointer(pixels)),
                    (format, Field::Word(D3DDDIFMT_A8R8G8B8)),
                    (format + 4, Field::Word(width)),
                    (format + 8, Field::Word(height)),
                    (format + 12, Field::Word(pitch)),
                    (device_at, Field::Pointer(device.into())),
                    (table, Field::Pointer(0)),
                    (dc_at, Field::Pointer(0)),
                    (bitmap_at, Field::Pointer(0)),
                ],
            ));
            call(
                env,
                "NtGdiDdDDICreateDCFromMemory",
                [desc],
                move |env, status| {
                    let created = check!(guest::read_u32(env, u64::from(desc + dc_at)));
                    let bitmap = check!(guest::read_u32(env, u64::from(desc + bitmap_at)));
                    free_slot(env, desc);
                    if status.value() != 0 {
                        let _ = guest::free(env, pixels);
                        return call(env, "NtGdiDeleteObjectApp", [device], |_, _| {
                            ServiceOutcome::Return(1)
                        });
                    }
                    call(env, "NtGdiDeleteObjectApp", [created], move |env, _| {
                        call(env, "NtGdiDeleteObjectApp", [device], move |env, _| {
                            surface(
                                env,
                                hwnd,
                                layered,
                                bounds,
                                output,
                                (pixels, bitmap),
                                (width, height, pitch),
                            )
                        })
                    })
                },
            )
        },
    )
}

fn surface(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    layered: bool,
    bounds: u64,
    output: u64,
    (pixels, bitmap): (u64, u32),
    (width, height, pitch): (u32, u32, u32),
) -> ServiceOutcome {
    // A top-down 32-bit BITMAPINFOHEADER: planes 1 and 32 bits share a word.
    let info = check!(slot(env));
    let header = [
        40,
        width,
        height.wrapping_neg(),
        1 | 32 << 16,
        0,
        pitch * height,
        0,
        0,
        0,
        0,
    ];
    check!(guest::write_words(env, info.into(), &header));
    let funcs = surface_funcs(env);
    let size = guest::pick(env.ext, I386, AMD64).size;
    let args = [
        size.into(),
        funcs,
        hwnd.into(),
        bounds,
        info.into(),
        bitmap.into(),
    ];
    call(env, "window_surface_create", args, move |env, created| {
        free_slot(env, info);
        let created = guest::returned(env, created);
        if created == 0 {
            let _ = guest::free(env, pixels);
            return ServiceOutcome::Return(1);
        }
        // win32u fills new bitmaps with white. A partial repaint after a
        // mode switch would expose that fill in the replacement surface.
        if !layered
            && !is_desktop(env, hwnd)
            && window(env.ext, hwnd).is_some_and(|w| w.surface != 0)
        {
            check!(guest::fill(env, pixels, 0, (pitch * height) as usize));
        }
        let surface = Surface {
            hwnd,
            pixels,
            width,
            height,
            view: None,
            drawn: false,
            layered,
        };
        let surfaces = env.ext.get_or_default::<Surfaces>();
        surfaces.0.insert(created, surface);
        surfaces.1 = None;
        track(env.ext, created, true);
        check!(guest::write_pointer(env, output, created));
        ServiceOutcome::Return(1)
    })
}

/// Tell the i386 pthread bodies which surfaces' mutexes to watch for GDI dirt.
/// An AMD64 surface's mutex belongs to its own C library: [`due`] reads it.
fn track(ext: &Ext, address: u64, present: bool) {
    if !guest::wide(ext)
        && let Ok(address) = u32::try_from(address)
    {
        ext.get::<native::UserServices>().surface(address, present);
    }
}

/// A tracked surface's dirt has been presented or belongs to nobody.
fn clean(ext: &mut Ext, address: u64) {
    if guest::wide(ext) {
        if let Some(dirts) = ext.try_get_mut::<Dirts>() {
            dirts.0.remove(&address);
        }
        return;
    }
    if let Ok(address) = u32::try_from(address)
        && let Some(users) = ext.try_get::<native::UserServices>()
    {
        users.mark_surface_dirty(address, None);
    }
}

const CLR_INVALID: u32 = u32::MAX;
const EMPTY_BOUNDS: [u32; 4] = [
    i32::MAX as u32,
    i32::MAX as u32,
    i32::MIN as u32,
    i32::MIN as u32,
];
const OVERDUE: Duration = Duration::from_millis(50);

/// flush(surface, rect, dirty, color_info, color_bits, shape_changed, shape_info, shape_bits).
fn flush(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let [address, dirty] = [0, 2].map(|i| guest::arg(env, i));
    let surfaces = env.ext.get_or_default::<Surfaces>();
    let Some(surface) = surfaces.0.get_mut(&address) else {
        return ServiceOutcome::Return(0);
    };
    surface.drawn = true;
    let hwnd = surface.hwnd;
    surfaces.1 = None;
    clean(env.ext, address);
    if !super::client_geometry(env.ext, hwnd).is_some_and(|(_, visible)| visible) {
        return ServiceOutcome::Return(1);
    }
    let dirty = check!(rect(env, dirty));
    if let Some(outcome) = check!(present_visible(env, address, dirty)) {
        return outcome;
    }
    ServiceOutcome::Return(1)
}

fn present_visible(
    env: &mut ServiceEnv<'_>,
    address: u64,
    dirty: [i32; 4],
) -> Result<Option<ServiceOutcome>, String> {
    let before = env.ext.get::<SurfaceStore>().stats.presentations;
    compose(env, Some((address, dirty)))?;
    let presented = env.ext.get::<SurfaceStore>().stats.presentations;
    if presented != before {
        guest::poll_work(env);
        let provider = *env.ext.get::<Provider>();
        if let Some(outcome) = (provider.completed)(env, presented) {
            return Ok(Some(outcome));
        }
    }
    Ok(None)
}

/// Win32 [`Env`] wrapper for [`flush_on_wait_service`].
pub fn flush_on_wait(env: &mut Env<'_>) -> Option<Outcome> {
    let outcome = env.with_service_env(flush_on_wait_service)?;
    Some(crate::adapt_service_outcome(env, outcome))
}

/// Flush dirty Wine window surfaces written by the waiting context (or overdue
/// past 50 ms) before parking, so GDI drawing from threads that wait without
/// pumping messages reaches the presenter without waiting for win32u's 50 ms
/// redraw gate (WINE-GFX-7, DEV-FRAME-8).
pub fn flush_on_wait_service(env: &mut ServiceEnv<'_>) -> Option<ServiceOutcome> {
    let layout = guest::pick(env.ext, I386, AMD64);
    for address in due(env, &layout)? {
        let at = |offset: u32| address + u64::from(offset);
        let Some(hwnd) = env
            .ext
            .get_or_default::<Surfaces>()
            .0
            .get(&address)
            .map(|surface| surface.hwnd)
        else {
            clean(env.ext, address);
            continue;
        };
        let Ok(rect_sides) = rect(env, at(layout.rect)) else {
            continue;
        };
        let Ok(bounds) = rect(env, at(layout.bounds)) else {
            continue;
        };
        let Some(dirty) = native::window_surface_dirty(rect_sides, bounds) else {
            clean(env.ext, address);
            continue;
        };
        // Only bypass win32u's flush when it converts nothing.
        if !plain(env, &layout, address) {
            continue;
        }
        if let Err(error) = guest::write_words(env, at(layout.bounds), &EMPTY_BOUNDS) {
            return Some(ServiceOutcome::Fail(format!("{MODULE}: {error}")));
        }
        if guest::wide(env.ext)
            && let Err(error) = guest::write_u32(env, at(DRAW_START_TICKS), NOT_DRAWN_SINCE)
        {
            return Some(ServiceOutcome::Fail(format!("{MODULE}: {error}")));
        }
        clean(env.ext, address);
        env.ext
            .get_mut::<Surfaces>()
            .0
            .get_mut(&address)
            .unwrap()
            .drawn = true;
        if !super::client_geometry(env.ext, hwnd).is_some_and(|(_, visible)| visible) {
            continue;
        }
        match present_visible(env, address, dirty) {
            Ok(Some(outcome)) => return Some(outcome),
            Ok(None) => {}
            Err(error) => return Some(ServiceOutcome::Fail(format!("{MODULE}: {error}"))),
        }
    }
    None
}

/// What is known about the dirt of an AMD64 surface.
struct Dirt {
    /// When a look first found it.
    since: Instant,
    /// The threads that lost the CPU after drawing some of it.
    drawn_by: Vec<CtxId>,
    /// The thread first seen holding the surface mutex while dirty.
    locked_by: Option<CtxId>,
}

/// The dirt of the AMD64 surfaces, by address.
#[derive(Default)]
struct Dirts(HashMap<u64, Dirt>);

/// `window_surface.draw_start_ticks` of AMD64. win32u sets it to the tick
/// count when a thread starts to draw into a clean surface or finds it zero,
/// and a drawing thread flushes the surface itself once 50 ms have passed.
/// [`preempted`] leaves one of these in it, so any other value means that a
/// thread has drawn since. The second makes the next drawing flush at once.
const DRAW_START_TICKS: u32 = 120;
const NOT_DRAWN_SINCE: u32 = 0;
const NOT_DRAWN_SINCE_AND_OVERDUE: u32 = 1;

/// A dirty AMD64 surface.
struct Dirty {
    address: u64,
    hwnd: u32,
    locked: bool,
    /// Whether a thread has drawn into it since [`preempted`] last looked.
    /// That is then the thread on the CPU.
    fresh: bool,
}

/// The dirty AMD64 surfaces, by address.
fn dirty_wide(env: &mut ServiceEnv<'_>, layout: &Layout) -> Vec<Dirty> {
    let Some(surfaces) = env.ext.try_get::<Surfaces>() else {
        return Vec::new();
    };
    if surfaces.0.is_empty() {
        if let Some(dirts) = env.ext.try_get_mut::<Dirts>()
            && !dirts.0.is_empty()
        {
            dirts.0.clear();
        }
        return Vec::new();
    }
    if let Some(until) = surfaces.1
        && (adv_cpu::backend::host_ticks().wrapping_sub(until) as i64) < 0
        && env.ext.try_get::<Dirts>().is_none_or(|d| d.0.is_empty())
    {
        return Vec::new();
    }
    let mut dirty = Vec::new();
    for (&address, surface) in &surfaces.0 {
        let at = |offset: u32| address + u64::from(offset);
        let Ok(bounds) = rect(env, at(layout.bounds)) else {
            continue;
        };
        if bounds_empty(bounds) {
            continue;
        }
        let Ok(sides) = rect(env, at(layout.rect)) else {
            continue;
        };
        if native::window_surface_dirty(sides, bounds).is_none() {
            continue;
        }
        let Ok(ticks) = guest::read_u32(env, at(DRAW_START_TICKS)) else {
            continue;
        };
        dirty.push(Dirty {
            address,
            hwnd: surface.hwnd,
            // glibc's pthread_mutex_t starts with its lock word.
            locked: guest::read_u32(env, at(layout.mutex)) != Ok(0),
            fresh: ![NOT_DRAWN_SINCE, NOT_DRAWN_SINCE_AND_OVERDUE].contains(&ticks),
        });
    }
    if dirty.is_empty() {
        if let Some(dirts) = env.ext.try_get_mut::<Dirts>()
            && !dirts.0.is_empty()
        {
            dirts.0.clear();
        }
        let skip = can_throttle_wide_scan(env.ext)
            .then(|| adv_cpu::backend::host_ticks().wrapping_add(throttle_interval_ticks()));
        env.ext.get_mut::<Surfaces>().1 = skip;
        return dirty;
    }
    env.ext.get_mut::<Surfaces>().1 = None;
    dirty.sort_unstable_by_key(|surface| surface.address);
    let now = Instant::now();
    let dirts = &mut env.ext.get_or_default::<Dirts>().0;
    dirts.retain(|address, _| dirty.binary_search_by_key(address, |s| s.address).is_ok());
    for surface in &dirty {
        let dirt = dirts.entry(surface.address).or_insert_with(|| Dirt {
            since: now,
            drawn_by: Vec::new(),
            locked_by: None,
        });
        if !surface.locked {
            dirt.locked_by = None;
        }
    }
    dirty
}

/// Record the AMD64 surfaces the context has drawn into, before another runs.
pub(crate) fn preempted(env: &mut ServiceEnv<'_>) -> Result<(), String> {
    let context = env.context;
    for surface in dirty_wide(env, &AMD64) {
        let dirt = env.ext.get_mut::<Dirts>().0.get_mut(&surface.address);
        let dirt = dirt.expect("a dirty surface is known");
        if surface.locked {
            let holder = *dirt.locked_by.get_or_insert(context);
            if holder == context && surface.fresh && !dirt.drawn_by.contains(&context) {
                dirt.drawn_by.push(context);
            }
            continue;
        }
        dirt.locked_by = None;
        if !surface.fresh {
            continue;
        }
        if !dirt.drawn_by.contains(&context) {
            dirt.drawn_by.push(context);
        }
        let seen = if dirt.since.elapsed() >= OVERDUE {
            NOT_DRAWN_SINCE_AND_OVERDUE
        } else {
            NOT_DRAWN_SINCE
        };
        // Surfaces that win32u converts are only its own to flush.
        if plain(env, &AMD64, surface.address) {
            let at = surface.address + u64::from(DRAW_START_TICKS);
            guest::write_u32(env, at, seen)?;
        }
    }
    Ok(())
}

/// Whether win32u's window_surface_flush would perform no color-key,
/// alpha-mask or shape-bitmap conversion of its own.
fn plain(env: &ServiceEnv<'_>, layout: &Layout, address: u64) -> bool {
    let at = |offset: u32| address + u64::from(offset);
    guest::read_u32(env, at(layout.color_key)).ok() == Some(CLR_INVALID)
        && guest::read_u32(env, at(layout.alpha_mask)).ok() == Some(0)
        && guest::read_pointer(env, at(layout.shape_region)).ok() == Some(0)
        && guest::read_pointer(env, at(layout.shape_bitmap)).ok() == Some(0)
}

/// Unlocked surfaces the waiting context may have to flush, or None when no
/// surface has any dirt.
fn due(env: &mut ServiceEnv<'_>, layout: &Layout) -> Option<Vec<u64>> {
    if guest::wide(env.ext) {
        let due = due_wide(env, layout);
        return (!due.is_empty()).then_some(due);
    }
    let users = env.ext.try_get::<native::UserServices>()?;
    if !users.has_dirty_surfaces() {
        return None;
    }
    let mut due = users.due_surfaces(env.context, OVERDUE);
    due.retain(|&address| !adv_unix::mutex_locked(env.ext, address + layout.mutex));
    Some(due.into_iter().map(u64::from).collect())
}

/// The AMD64 surfaces the waiting context drew into, those that nobody drew
/// but its own windows' (a layered window's new attributes are such dirt), and
/// any that has been dirty for [`OVERDUE`].
fn due_wide(env: &mut ServiceEnv<'_>, layout: &Layout) -> Vec<u64> {
    let context = env.context;
    let mut due = dirty_wide(env, layout);
    if due.is_empty() {
        return Vec::new();
    }
    let dirts = &env.ext.get::<Dirts>().0;
    due.retain(|surface| {
        let dirt = &dirts[&surface.address];
        let own = || window(env.ext, surface.hwnd).is_some_and(|w| w.context == context);
        !surface.locked
            && (surface.fresh
                || dirt.drawn_by.contains(&context)
                || dirt.drawn_by.is_empty() && own()
                || dirt.since.elapsed() >= OVERDUE)
    });
    due.into_iter().map(|surface| surface.address).collect()
}

fn area(rect: [i32; 4]) -> i64 {
    i64::from(rect[2] - rect[0]).max(0) * i64::from(rect[3] - rect[1]).max(0)
}

/// Whether a window can show: a shown, unminimized top-level window that the
/// host does not show natively.
fn shows(ext: &Ext, hwnd: u32) -> bool {
    window(ext, hwnd).is_some_and(|w| w.visible && w.parent == 0 && w.style & WS_MINIMIZE == 0)
        && !super::project::projected(ext, hwnd)
}

/// Whether a child window can show as a layered overlay plane above its root.
fn shows_layered_child(ext: &Ext, hwnd: u32) -> bool {
    let Some(w) = window(ext, hwnd) else {
        return false;
    };
    w.parent != 0
        && w.style & WS_MINIMIZE == 0
        && !super::project::projected(ext, hwnd)
        && super::client_geometry(ext, hwnd).is_some_and(|(_, visible)| visible)
        && drawn_surface(ext, hwnd).is_some_and(|address| ext.get::<Surfaces>().0[&address].layered)
}

/// Whether `child` equals `ancestor` or has `ancestor` in its parent chain.
fn has_ancestor(ext: &Ext, mut child: u32, ancestor: u32) -> bool {
    let mut depth = 0;
    while child != 0 && depth < 64 {
        if child == ancestor {
            return true;
        }
        let Some(w) = window(ext, child) else {
            return false;
        };
        child = w.parent;
        depth += 1;
    }
    false
}

/// Whether changing position or visibility of `hwnd` can affect window planes.
pub(super) fn needs_compose(ext: &Ext, hwnd: u32) -> bool {
    super::input::front_for(ext, super::input::top_level(ext, hwnd))
        .is_some_and(|front| has_ancestor(ext, front.hwnd, hwnd))
        || ext.try_get::<Shown>().is_some_and(|shown| {
            shown
                .0
                .iter()
                .any(|&(child, _)| has_ancestor(ext, child, hwnd))
        })
        || ext.try_get::<Surfaces>().is_some_and(|surfaces| {
            surfaces
                .0
                .values()
                .any(|s| s.layered && has_ancestor(ext, s.hwnd, hwnd))
        })
}

/// The windows shown as planes, bottom first, with their screen rectangles
/// (WINE-IN-1).
#[derive(Default)]
struct Shown(Vec<(u32, [i32; 4])>);

#[cfg(test)]
pub(super) fn show_plane(ext: &mut Ext, hwnd: u32, rect: [i32; 4]) {
    ext.get_or_default::<Shown>().0.push((hwnd, rect));
}

/// The plane at screen point (`x`, `y`), if any.
pub(super) fn plane_at(ext: &Ext, x: i32, y: i32) -> Option<u32> {
    ext.try_get::<Shown>()?
        .0
        .iter()
        .rev()
        .find(|(_, [l, t, r, b])| (*l..*r).contains(&x) && (*t..*b).contains(&y))
        .map(|&(hwnd, _)| hwnd)
}

/// The screen rectangle of plane `hwnd`, if it shows.
pub(super) fn plane(ext: &Ext, hwnd: u32) -> Option<[i32; 4]> {
    let shown = ext.try_get::<Shown>()?;
    shown
        .0
        .iter()
        .find(|(h, _)| *h == hwnd)
        .map(|&(_, rect)| rect)
}

/// The surface win32u bound to `hwnd`, if it has been drawn.
fn drawn_surface(ext: &Ext, hwnd: u32) -> Option<u64> {
    let address = window(ext, hwnd)?.surface;
    ext.get::<Surfaces>()
        .0
        .get(&address)
        .filter(|surface| surface.hwnd == hwnd && surface.drawn)
        .map(|_| address)
}

/// Choose the base window by one rule (WINE-GFX-10): the largest shown
/// top-level window that has been drawn (GDI surface or active graphics front)
/// or is currently base. Disabled windows take priority under a modal dialog.
/// Coincident GDI windows follow z-order. A windowed DirectDraw primary
/// publishes directly, so its covering windows must stay on its planes.
fn choose_base(ext: &Ext, include: Option<u32>) -> Option<u32> {
    let current =
        super::input::frame_window(ext).map(|(hwnd, _)| super::input::top_level(ext, hwnd));
    let store = ext.try_get::<SurfaceStore>();
    let surfaces = ext.try_get::<Surfaces>();
    let gdi = surfaces.into_iter().flat_map(|surfaces| {
        surfaces.0.iter().filter_map(|(&address, surface)| {
            (surface.drawn && window(ext, surface.hwnd)?.surface == address).then_some(surface.hwnd)
        })
    });
    let current_rect = current
        .and_then(|hwnd| window(ext, hwnd))
        .map(|w| w.front_rect());
    let primary = current.filter(|&hwnd| {
        super::input::front_for(ext, hwnd).is_some_and(|front| {
            front.shared_with_gdi && store.is_some_and(|s| s.contains(front.source))
        })
    });
    let order = ext.try_get::<super::Order>();
    let mut best = None;
    let mut consider = |hwnd| {
        if shows(ext, hwnd) {
            let window = window(ext, hwnd).unwrap();
            let disabled = window.style & WS_DISABLED != 0;
            let rect = window.front_rect();
            // A coincident frame cannot fit inside the base's client area.
            // Clamping it there moves both windows when the guest keeps them aligned.
            // A layered window still needs the base pixels underneath it.
            let z = if !surfaces
                .and_then(|s| s.0.get(&window.surface))
                .is_some_and(|s| s.layered)
            {
                order
                    .and_then(|order| order.0.iter().position(|&w| w == hwnd))
                    .map(std::cmp::Reverse)
            } else {
                None
            };
            let key = (
                disabled,
                area(rect),
                Some(rect) == current_rect,
                Some(hwnd) == primary,
                z,
                Some(hwnd) == current,
            );
            if best.is_none_or(|(old, _)| key >= old) {
                best = Some((key, hwnd));
            }
        }
    };
    gdi.for_each(&mut consider);
    super::input::for_each_front(ext, |hwnd, front| {
        if store.is_none_or(|s| s.contains(front.source)) {
            consider(hwnd);
        }
    });
    current.into_iter().chain(include).for_each(consider);
    best.map(|(_, hwnd)| hwnd)
}

/// Whether a graphics front presenting `source` for `hwnd` owns the base frame
/// (rather than a plane over another base window) under WINE-GFX-10.
pub fn is_base_window(ext: &Ext, hwnd: u32, source: u32) -> bool {
    let top = super::input::top_level(ext, hwnd);
    if !shows(ext, top) {
        // Hidden swap chains supplying the presented base retain their pacing
        // (WINE-GFX-6). A hidden window never steals the base from a shown one.
        if ext.try_get::<SurfaceStore>().and_then(|s| s.base_source()) == Some(source) {
            return true;
        }
        return choose_base(ext, None).is_none();
    }
    choose_base(ext, Some(top)) == Some(top)
}

/// Lay out the previous base and its peers before the first frame of a new base.
pub fn prepare_base(env: &mut Env<'_>, hwnd: u32) -> Result<(), String> {
    env.with_service_env(|senv| prepare_base_service(senv, hwnd))
}

/// Architecture-neutral [`prepare_base`] running over [`ServiceEnv`].
pub fn prepare_base_service(env: &mut ServiceEnv<'_>, hwnd: u32) -> Result<(), String> {
    guest::with_pixels(env, |ext, _, memory| prepare_base_with(ext, memory, hwnd))
}

/// [`prepare_base`] using an explicit [`SurfaceMemory`].
pub fn prepare_base_with(
    ext: &mut Ext,
    memory: &mut dyn SurfaceMemory,
    hwnd: u32,
) -> Result<(), String> {
    let base = super::input::top_level(ext, hwnd);
    if super::input::frame_window(ext)
        .is_none_or(|(old, _)| super::input::top_level(ext, old) != base)
        && let Some(window) = window(ext, base)
    {
        ext.get_or_default::<Surfaces>();
        place_planes(ext, memory, base, window.front_rect(), None)?;
    }
    Ok(())
}

/// Update a non-base window's graphics front and republish it as a plane over
/// the current base window (WINE-GFX-10). Returns the latest presentation serial.
pub fn present_plane(
    env: &mut Env<'_>,
    hwnd: u32,
    source: u32,
    scale_size: Option<(u32, u32)>,
    shared_with_gdi: bool,
) -> Result<u64, String> {
    env.with_service_env(|senv| {
        present_plane_service(senv, hwnd, source, scale_size, shared_with_gdi)
    })
}

/// Architecture-neutral [`present_plane`] running over [`ServiceEnv`].
pub fn present_plane_service(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    source: u32,
    scale_size: Option<(u32, u32)>,
    shared_with_gdi: bool,
) -> Result<u64, String> {
    super::input::record_plane_front(env.ext, hwnd, source, scale_size, shared_with_gdi);
    compose(env, None)?;
    Ok(env.ext.get::<SurfaceStore>().stats.presentations)
}

/// [`present_plane`] using an explicit [`SurfaceMemory`].
pub fn present_plane_with(
    ext: &mut Ext,
    context: CtxId,
    memory: &mut dyn SurfaceMemory,
    hwnd: u32,
    source: u32,
    scale_size: Option<(u32, u32)>,
    shared_with_gdi: bool,
) -> Result<u64, String> {
    super::input::record_plane_front(ext, hwnd, source, scale_size, shared_with_gdi);
    compose_with(ext, context, memory, None)?;
    Ok(ext.get::<SurfaceStore>().stats.presentations)
}

/// Place every drawn window in front of the chosen base as a plane (WINE-GFX-10).
/// `drawn` is the surface a flush changed and its changed part.
pub(super) fn compose(
    env: &mut ServiceEnv<'_>,
    drawn: Option<(u64, [i32; 4])>,
) -> Result<(), String> {
    guest::with_pixels(env, |ext, context, memory| {
        compose_with(ext, context, memory, drawn)
    })
}

fn compose_with(
    ext: &mut Ext,
    context: CtxId,
    memory: &mut dyn SurfaceMemory,
    drawn: Option<(u64, [i32; 4])>,
) -> Result<(), String> {
    // A presenter may draw into a child window: its top-level window holds the base.
    let current =
        super::input::frame_window(ext).map(|(hwnd, _)| super::input::top_level(ext, hwnd));
    ext.get_or_default::<Surfaces>().1 = None;
    let Some(base) = choose_base(ext, None) else {
        ext.get_or_default::<Shown>().0.clear();
        return Ok(());
    };
    show_base(ext, context, memory, (base, current), drawn)
}

/// Present window `base`, which may not be the `current` base, and the planes
/// over it.
fn show_base(
    ext: &mut Ext,
    context: CtxId,
    memory: &mut dyn SurfaceMemory,
    (base, current): (u32, Option<u32>),
    drawn: Option<(u64, [i32; 4])>,
) -> Result<(), String> {
    let source = ext.get::<SurfaceStore>().base_source();
    let address = drawn_surface(ext, base);
    let mut base_front = super::input::front_for(ext, base)
        .filter(|front| ext.get::<SurfaceStore>().contains(front.source));
    // Only a fresh draw into shared screen content transfers ownership.
    // Plane/geometry recomposition and nonclient dirt keep the current frame.
    if let Some(front) = base_front
        && front.shared_with_gdi
        && drawn.is_some_and(|(at, [left, top, right, bottom])| {
            Some(at) == address
                && client_part(&ext.get::<Surfaces>().0[&at], &window(ext, base).unwrap())
                    .is_some_and(|(x, y, w, h)| {
                        i64::from(left).max(i64::from(x)) < i64::from(right).min(i64::from(x + w))
                            && i64::from(top).max(i64::from(y))
                                < i64::from(bottom).min(i64::from(y + h))
                    })
        })
    {
        super::input::front_released(ext, front.source);
        base_front = None;
    }
    let base_window = window(ext, base).ok_or("base window is unknown")?;
    if let Some(front) = base_front {
        place_planes(ext, memory, base, base_window.front_rect(), drawn)?;
        if source != Some(front.source) {
            super::input::prepare_front_for_base(ext, base);
            let store = ext.get_mut::<SurfaceStore>();
            if store.has_native_front(front.source) {
                store.present_native_stored(front.source)?;
                super::input::presented(ext);
            } else {
                let full = store[front.source].rect();
                let before = store.stats.presentations;
                store.present_from(context, front.source, memory, full)?;
                if store.stats.presentations != before || Some(base) == current {
                    super::input::presented(ext);
                }
            }
        } else {
            if super::input::prepare_front_for_base(ext, base) {
                super::input::presented(ext);
            }
            ext.get_mut::<SurfaceStore>()
                .present_planes(context, memory)?;
        }
    } else {
        let view = if let Some(address) = address {
            // Wine can flush the replacement before reporting its binding.
            let surface = &ext.get::<Surfaces>().0[&address];
            match drawn {
                _ if Some(base) != current
                    || surface.view.is_none_or(|(id, ..)| Some(id) != source) =>
                {
                    attach(ext, memory, address, [0, 0, i32::MAX, i32::MAX])?
                }
                Some((at, dirty)) if at == address => attach(ext, memory, address, dirty)?,
                _ => None,
            }
        } else {
            None
        };
        place_planes(ext, memory, base, base_window.client, drawn)?;
        let store = ext.get_mut::<SurfaceStore>();
        if let Some((sid, damage)) = view {
            let before = store.stats.presentations;
            store.present_from(context, sid, memory, damage)?;
            if store.stats.presentations != before || Some(base) == current {
                super::input::presented(ext);
            }
        }
        ext.get_mut::<SurfaceStore>()
            .present_planes(context, memory)?;
    }
    Ok(())
}

/// A window surface's pixels for text extraction (WINE-UNIX-8): a top-down
/// 32-bit plane holding the window's whole extent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowPlane {
    pub hwnd: u32,
    pub bits: u32,
    pub stride: u32,
    pub size: [u32; 2],
    /// The client area's part of the plane, as x, y, width and height.
    pub client: Option<[u32; 4]>,
}

/// The window surfaces an i386 address can name, by their pixels' address.
/// [`window_planes64`] gives those of an AMD64 process.
pub fn window_planes(ext: &Ext) -> Vec<WindowPlane> {
    let narrow = |plane: WindowPlane64| {
        Some(WindowPlane {
            hwnd: plane.hwnd,
            bits: plane.pixels.try_into().ok()?,
            stride: plane.stride,
            size: plane.size,
            client: plane.client,
        })
    };
    window_planes64(ext)
        .into_iter()
        .filter_map(narrow)
        .collect()
}

/// A [`WindowPlane`] whose pixels lie anywhere in an AMD64 process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowPlane64 {
    pub hwnd: u32,
    pub pixels: u64,
    pub stride: u32,
    pub size: [u32; 2],
    /// The client area's part of the plane, as x, y, width and height.
    pub client: Option<[u32; 4]>,
}

/// Every window surface, by its pixels' address.
pub fn window_planes64(ext: &Ext) -> Vec<WindowPlane64> {
    let Some(surfaces) = ext.try_get::<Surfaces>() else {
        return Vec::new();
    };
    let mut planes: Vec<_> = surfaces
        .0
        .values()
        .map(|surface| WindowPlane64 {
            hwnd: surface.hwnd,
            pixels: surface.pixels,
            stride: surface.width * 4,
            size: [surface.width, surface.height],
            client: window(ext, surface.hwnd)
                .and_then(|w| client_part(surface, &w))
                .map(|(x, y, width, height)| [x, y, width, height]),
        })
        .collect();
    planes.sort_unstable_by_key(|plane| plane.pixels);
    planes
}

/// The client area's place in its surface: offset and size.
fn client_part(surface: &Surface, window: &super::Window) -> Option<(u32, u32, u32, u32)> {
    let full = (surface.width, surface.height);
    let [left, top, right, bottom] = window.client;
    let x = (left - window.extent[0]).clamp(0, full.0 as i32) as u32;
    let y = (top - window.extent[1]).clamp(0, full.1 as i32) as u32;
    let width = ((right - left).max(0) as u32).min(full.0 - x);
    let height = ((bottom - top).max(0) as u32).min(full.1 - y);
    (width != 0 && height != 0).then_some((x, y, width, height))
}

/// Make the client area of the surface at `address` the base: a store view,
/// with the frame sized to it, and `dirty`, in surface coordinates, as its
/// damage in view coordinates.
fn attach(
    ext: &mut Ext,
    memory: &mut dyn SurfaceMemory,
    address: u64,
    dirty: [i32; 4],
) -> Result<Option<(u32, Rect)>, String> {
    let surface = &ext.get::<Surfaces>().0[&address];
    let (hwnd, pixels, full, view) = (
        surface.hwnd,
        surface.pixels,
        (surface.width, surface.height),
        surface.view,
    );
    let window = window(ext, hwnd).ok_or("presented window is unknown")?;
    let Some((x, y, width, height)) = client_part(surface, &window) else {
        return Ok(None);
    };
    let start = pixels + u64::from(y * full.0 * 4 + x * 4);
    let [left, top, right, bottom] = dirty;
    let (left, top) = ((left - x as i32).max(0), (top - y as i32).max(0));
    let (right, bottom) = (
        (right - x as i32).min(width as i32),
        (bottom - y as i32).min(height as i32),
    );
    let damage = Rect {
        x: left as u32,
        y: top as u32,
        w: (right - left).max(0) as u32,
        h: (bottom - top).max(0) as u32,
    };
    super::input::prepare(ext, hwnd, (window.client[0], window.client[1]));
    let store = ext.get_mut::<SurfaceStore>();
    let sid = match view {
        Some((sid, w, h, at)) if (w, h, at) == (width, height, start) => sid,
        _ => {
            if let Some((old, _, _, _)) = view {
                store.delete(old);
            }
            let part = adv_device::surface::Surface {
                pixels: start,
                width,
                height,
                pitch: full.0 * 4,
                bottom_up: false,
                locked: None,
                version: 0,
                format: PixelFormat::Bgra32,
                palette: None,
            };
            let sid = store.import_guest_wide(start, part, memory)?;
            ext.get_mut::<Surfaces>().0.get_mut(&address).unwrap().view =
                Some((sid, width, height, start));
            sid
        }
    };
    let store = ext.get_mut::<SurfaceStore>();
    store.sync_window_size(width, height)?;
    Ok(Some((sid, damage)))
}

/// Place the planes above `base` and move outlying windows back into its frame.
fn place_planes(
    ext: &mut Ext,
    memory: &mut dyn SurfaceMemory,
    base: u32,
    [base_left, base_top, base_right, base_bottom]: [i32; 4],
    drawn: Option<(u64, [i32; 4])>,
) -> Result<(), String> {
    let canvas = (
        (base_right - base_left).max(0) as u32,
        (base_bottom - base_top).max(0) as u32,
    );
    let order = ext
        .try_get::<super::Order>()
        .map_or(&[][..], |order| &order.0[..]);
    let front = order
        .iter()
        .position(|&hwnd| hwnd == base)
        .map_or(order, |at| &order[..at]);
    #[derive(Clone, Copy)]
    enum PlaneKind {
        GdiTop,
        GdiChild,
        Native(super::input::FrontSurface),
    }
    let mut emit = Vec::new();
    let layered_children = |root: u32, emit: &mut Vec<(u32, PlaneKind)>| {
        for &child in order.iter().rev() {
            if child != root
                && super::input::top_level(ext, child) == root
                && shows_layered_child(ext, child)
            {
                emit.push((child, PlaneKind::GdiChild));
            }
        }
    };
    layered_children(base, &mut emit);
    for &hwnd in front.iter().rev() {
        if !shows(ext, hwnd) {
            continue;
        }
        let native_front = super::input::front_for(ext, hwnd)
            .filter(|front| ext.get::<SurfaceStore>().has_native_front(front.source));
        if let Some(front) = native_front {
            emit.push((hwnd, PlaneKind::Native(front)));
        } else if drawn_surface(ext, hwnd).is_some() {
            emit.push((hwnd, PlaneKind::GdiTop));
        }
        layered_children(hwnd, &mut emit);
    }
    let (mut planes, mut damage, mut moves, mut shown) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (hwnd, kind) in emit {
        match kind {
            PlaneKind::Native(front) => {
                let Some(((left, top), true)) = super::client_geometry(ext, front.hwnd) else {
                    continue;
                };
                let [l, t, r, b] = window(ext, front.hwnd).unwrap().client;
                let (width, height) = (r - l, b - t);
                let (right, bottom) = (left + width, top + height);
                if width <= 0 || height <= 0 {
                    continue;
                }
                let x = left.clamp(base_left, (base_right - width).max(base_left));
                let y = top.clamp(base_top, (base_bottom - height).max(base_top));
                if (x, y) != (left, top) {
                    let outer = window(ext, hwnd).unwrap().outer;
                    moves.push((hwnd, outer[0] + (x - left), outer[1] + (y - top)));
                }
                let plane = Plane {
                    id: front.hwnd,
                    source: PlaneSource::Native {
                        surface: front.source,
                        generation: front.generation,
                    },
                    x: left - base_left,
                    y: top - base_top,
                    width: width as u32,
                    height: height as u32,
                    layered: false,
                };
                shown.push((front.hwnd, [left, top, right, bottom]));
                planes.push(plane);
            }
            PlaneKind::GdiTop | PlaneKind::GdiChild => {
                let top_level = matches!(kind, PlaneKind::GdiTop);
                let Some(address) = drawn_surface(ext, hwnd) else {
                    continue;
                };
                let surface = &ext.get::<Surfaces>().0[&address];
                let w = window(ext, hwnd).unwrap();
                let [ex_l, ex_t, ex_r, ex_b] = w.extent;
                let (width, height) = (ex_r - ex_l, ex_b - ex_t);
                let (left, top) = if top_level {
                    (ex_l, ex_t)
                } else if let Some((origin, _)) = super::client_geometry(ext, hwnd) {
                    (origin.0 + ex_l - w.client[0], origin.1 + ex_t - w.client[1])
                } else {
                    continue;
                };
                let (right, bottom) = (left + width, top + height);
                if top_level && w.client != [base_left, base_top, base_right, base_bottom] {
                    let x = left.clamp(base_left, (base_right - width).max(base_left));
                    let y = top.clamp(base_top, (base_bottom - height).max(base_top));
                    if (x, y) != (left, top) {
                        moves.push((hwnd, x, y));
                    }
                }
                let plane = Plane {
                    id: hwnd,
                    source: match u32::try_from(surface.pixels) {
                        Ok(pixels) => PlaneSource::Guest {
                            pixels,
                            pitch: surface.width * 4,
                        },
                        Err(_) => PlaneSource::GuestWide {
                            pixels: surface.pixels,
                            pitch: surface.width * 4,
                        },
                    },
                    x: left - base_left,
                    y: top - base_top,
                    width: (width.max(0) as u32).min(surface.width),
                    height: (height.max(0) as u32).min(surface.height),
                    layered: surface.layered,
                };
                if let Some((_, [l, t, r, b])) = drawn.filter(|&(at, _)| at == address) {
                    let side = |at: i32, from: i32| (from + at).max(0) as u32;
                    let (l, t) = (side(l, plane.x), side(t, plane.y));
                    let (r, b) = (side(r, plane.x), side(b, plane.y));
                    damage.push(Rect {
                        x: l,
                        y: t,
                        w: r.saturating_sub(l),
                        h: b.saturating_sub(t),
                    });
                }
                shown.push((hwnd, [left, top, right, bottom]));
                planes.push(plane);
            }
        }
    }
    *ext.get_or_default::<Shown>() = Shown(shown);
    ext.get_mut::<SurfaceStore>()
        .set_planes(planes, &damage, canvas, memory)?;
    for (hwnd, x, y) in moves {
        super::input::schedule(
            ext,
            hwnd,
            Box::new(move |env, done| {
                let Some(target) = user32(env, "SetWindowPos") else {
                    return ServiceOutcome::Fail("user32: missing SetWindowPos".into());
                };
                let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
                let args = [hwnd, 0, x as u32, y as u32, 0, 0, flags];
                guest::call(env, target, args, move |env, _| done(env))
            }),
        );
    }
    Ok(())
}

fn destroy(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let address = guest::arg(env, 0);
    let surfaces = env.ext.get_or_default::<Surfaces>();
    surfaces.1 = None;
    if let Some(surface) = surfaces.0.remove(&address) {
        track(env.ext, address, false);
        env.ext.get_or_default::<Dirts>().0.remove(&address);
        if let Some((sid, _, _, _)) = surface.view {
            env.ext.get_mut::<SurfaceStore>().delete(sid);
        }
        let _ = guest::free(env, surface.pixels);
    }
    ServiceOutcome::Return(0)
}

#[cfg(test)]
mod tests {
    use adv_cpu::backend::{Guest, Prot};
    use adv_device::surface::{MemoryOperations, MemoryView};
    use std::borrow::Cow;

    fn memory(cpu: &mut dyn Guest) -> MemoryView<'_, dyn Guest + '_> {
        MemoryView::new(
            cpu,
            MemoryOperations {
                read: |cpu, at, len| {
                    let mut bytes = vec![0; len];
                    cpu.read(at, &mut bytes).map_err(|e| e.to_string())?;
                    Ok(Cow::Owned(bytes))
                },
                write: |cpu, at, bytes| cpu.write(at, bytes).map_err(|e| e.to_string()),
                writable: |cpu, at, len| {
                    adv_abi::guest::check_range(cpu, at, len as u32, Prot::WRITE)
                        .map_err(|e| e.to_string())
                },
                copy: |cpu, src, dst, len| {
                    cpu.copy_memory(src, dst, len).map_err(|e| e.to_string())
                },
            },
        )
    }

    // spec: WINE-GFX-4
    #[test]
    fn surface_binding_presents_an_early_flush_and_ignores_a_retired_flush() {
        use super::{Surface, Surfaces, compose, flush};
        use crate::user::{Window, Windows, input::Presentation};
        use adv_abi::{Outcome, Registry};
        use adv_cpu::{JitCpu, backend::GuestExt};
        use adv_device::surface::{PresentedFrames, Snapshot, SurfaceStore};
        use adv_machine::{Clock, Machine, layout::PARK_ADDR};

        let mut frames = PresentedFrames::new();
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        let (hwnd, old, new) = (7, 0x2000, 0x2200);
        let (old_pixels, new_pixels, bounds) = (0x410000, 0x410100, 0x410200);
        m.cpu.map(old_pixels, 4096, Prot::RW).unwrap();
        m.cpu.map(0x500000, 65536, Prot::RW).unwrap();
        let before = [0, 0, 255, 255].repeat(2 * 2);
        let after = [0, 255, 0, 255].repeat(4 * 2);
        m.cpu.write(old_pixels, &before).unwrap();
        m.cpu.write(new_pixels, &after).unwrap();
        // The new surface's early flush covers only part of its pixels.
        for (i, side) in [0, 0, 2, 2].into_iter().enumerate() {
            m.cpu.write_u32(bounds + i as u32 * 4, side).unwrap();
        }
        m.ext.insert(crate::Provider {
            completed: |_, _| None,
        });
        m.ext
            .insert(SurfaceStore::new(2, 2, 0x500000, 65536, Snapshot::default()).unwrap());
        m.ext.get_or_default::<Presentation>();
        m.ext.get_or_default::<Windows>().0.insert(
            hwnd,
            Window {
                client: [0, 0, 2, 2],
                extent: [0, 0, 2, 2],
                visible: true,
                surface: u64::from(old),
                ..Default::default()
            },
        );
        for (address, pixels, width) in [(old, old_pixels, 2), (new, new_pixels, 4)] {
            m.ext.get_or_default::<Surfaces>().0.insert(
                address.into(),
                Surface {
                    hwnd,
                    pixels: u64::from(pixels),
                    width,
                    height: 2,
                    view: None,
                    drawn: false,
                    layered: false,
                },
            );
        }
        let old_flush = m
            .spawn("old flush", PARK_ADDR, &[old, 0, bounds], 4096)
            .unwrap();
        let new_flush = m
            .spawn("new flush", PARK_ADDR, &[new, 0, bounds], 4096)
            .unwrap();
        let flush_surface = |m: &mut Machine<JitCpu>, context| {
            assert!(matches!(
                m.visit_context(Some(context), |env| crate::run_service(env, 8, flush))
                    .unwrap(),
                Outcome::Return(1)
            ));
        };
        flush_surface(&mut m, old_flush);
        frames.update(m.ext.get_mut::<SurfaceStore>());
        assert_eq!(m.ext.get::<SurfaceStore>().presenter.bgra, before);

        flush_surface(&mut m, new_flush);
        assert_eq!(m.ext.get::<SurfaceStore>().stats.presentations, 1);

        let window = m.ext.get_mut::<Windows>().0.get_mut(&hwnd).unwrap();
        window.surface = new.into();
        window.client = [0, 0, 4, 2];
        window.extent = window.client;
        m.visit_context(None, |env| env.with_service_env(|senv| compose(senv, None)))
            .unwrap()
            .unwrap();
        frames.update(m.ext.get_mut::<SurfaceStore>());
        let frame = &m.ext.get::<SurfaceStore>().presenter;
        assert_eq!((frame.width, frame.height), (4, 2));
        assert_eq!(frame.bgra, after);
        let presentations = m.ext.get::<SurfaceStore>().stats.presentations;

        m.cpu.write(old_pixels, &[255; 16]).unwrap();
        flush_surface(&mut m, old_flush);
        frames.update(m.ext.get_mut::<SurfaceStore>());
        let store = m.ext.get::<SurfaceStore>();
        assert_eq!(store.stats.presentations, presentations);
        assert_eq!(store.presenter.bgra, after);
    }

    // spec: WINE-GFX-4 WINE-GFX-10 WINE-GFX-11
    #[test]
    fn fresh_base_content_resumes_after_front_presentation() {
        use adv_abi::{Env, Registry};
        use adv_cpu::JitCpu;
        use adv_device::surface::{PixelFormat, Snapshot, SurfaceStore};
        use adv_machine::{Clock, Machine, layout::PARK_ADDR};
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        m.cpu.map(0x410000, 4096, Prot::RW).unwrap();
        m.cpu.map(0x500000, 65536, Prot::RW).unwrap();
        m.ext.insert(crate::Provider {
            completed: |_, _| None,
        });
        let mut frames = adv_device::surface::PresentedFrames::new();
        let mut store = SurfaceStore::new(4, 2, 0x500000, 65536, Snapshot::default()).unwrap();
        let video = store
            .create(4, 2, false, PixelFormat::Bgra32, &mut memory(&mut m.cpu))
            .unwrap();
        let video_pixels = [10, 20, 30, 255].repeat(8);
        m.cpu
            .write(store[video].pixels as u32, &video_pixels)
            .unwrap();
        store
            .present(video, &memory(&mut m.cpu), store[video].rect())
            .unwrap();
        frames.update(&mut store);
        m.ext.insert(store);
        let (hwnd, address) = (7, 0x2000);
        m.ext.get_or_default::<super::super::Windows>().0.insert(
            hwnd,
            super::super::Window {
                visible: true,
                client: [0, 1, 4, 3],
                extent: [0, 0, 4, 3],
                origin: (0, 1),
                surface: address,
                ..Default::default()
            },
        );
        m.ext.get_or_default::<super::Surfaces>().0.insert(
            address,
            super::Surface {
                hwnd,
                pixels: 0x410000,
                width: 4,
                height: 3,
                view: None,
                drawn: true,
                layered: false,
            },
        );
        m.ext.get_or_default::<super::super::input::Presentation>();
        super::super::input::shared_front_frame(&m.ext, hwnd, video);
        super::super::input::presented(&m.ext);
        let gdi_pixels = [40, 50, 60, 255].repeat(12);
        m.cpu.write(0x410000, &gdi_pixels).unwrap();
        let mut compose = |m: &mut Machine<JitCpu>, drawn| {
            let mut env = Env {
                context: m.sys.current,
                cpu: &mut m.cpu,
                sys: &mut m.sys,
                ext: &mut m.ext,
                thunk: 0,
            };
            env.with_service_env(|senv| super::compose(senv, drawn))
                .unwrap();
            frames.update(m.ext.get_mut::<SurfaceStore>());
        };
        // Geometry-only recomposition and nonclient dirt keep the current video.
        compose(&mut m, None);
        compose(&mut m, Some((address, [0, 1, 0, 1])));
        compose(&mut m, Some((address, [0, 0, 4, 1])));
        assert_eq!(m.ext.get::<SurfaceStore>().presenter.bgra, video_pixels);
        let before = m.ext.get::<SurfaceStore>().stats.presentations;
        compose(&mut m, Some((address, [0, 1, 4, 3])));
        assert!(m.ext.get::<SurfaceStore>().stats.presentations > before);
        assert_eq!(m.ext.get::<SurfaceStore>().presenter.bgra, gdi_pixels[16..]);
        assert_eq!(super::super::input::front_window(&m.ext, Some(video)), None);
        // An exclusive front (such as D3D9) still ignores GDI surface flushes.
        super::super::input::front_frame(&m.ext, hwnd, video);
        let store = m.ext.get_mut::<SurfaceStore>();
        store
            .present(video, &memory(&mut m.cpu), store[video].rect())
            .unwrap();
        compose(&mut m, None);
        super::super::input::shared_front_frame(&m.ext, 0, video + 1);
        compose(&mut m, Some((address, [0, 1, 4, 3])));
        assert_eq!(m.ext.get::<SurfaceStore>().presenter.bgra, video_pixels);
        super::super::input::shared_front_frame(&m.ext, hwnd, video);
        assert_eq!(
            super::super::input::front_window(&m.ext, Some(video)),
            Some(hwnd)
        );
    }

    // spec: WINE-GFX-4 WINE-GFX-10 WINE-GFX-11
    #[test]
    fn gdi_flush_preserves_exclusive_display_mode_and_primary_geometry() {
        use adv_abi::{Env, Registry};
        use adv_cpu::{
            JitCpu,
            backend::{Guest, Prot},
        };
        use adv_device::surface::{
            MemoryOperations, MemoryView, PixelFormat, Snapshot, SurfaceStore,
        };
        use adv_machine::{Clock, Machine, layout::PARK_ADDR};
        use std::borrow::Cow;
        fn memory(cpu: &mut dyn Guest) -> MemoryView<'_, dyn Guest + '_> {
            MemoryView::new(
                cpu,
                MemoryOperations {
                    read: |cpu, at, len| {
                        let mut bytes = vec![0; len];
                        cpu.read(at, &mut bytes).map_err(|e| e.to_string())?;
                        Ok(Cow::Owned(bytes))
                    },
                    write: |cpu, at, bytes| cpu.write(at, bytes).map_err(|e| e.to_string()),
                    writable: |cpu, at, len| {
                        adv_abi::guest::check_range(cpu, at, len as u32, Prot::WRITE)
                            .map_err(|e| e.to_string())
                    },
                    copy: |cpu, src, dst, len| {
                        cpu.copy_memory(src, dst, len).map_err(|e| e.to_string())
                    },
                },
            )
        }
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        m.cpu.map(0x410000, 4096, Prot::RW).unwrap();
        m.cpu.map(0x500000, 65536, Prot::RW).unwrap();
        m.ext.insert(crate::Provider {
            completed: |_, _| None,
        });
        let mut store = SurfaceStore::new(4, 2, 0x500000, 65536, Snapshot::default()).unwrap();
        store.set_exclusive_display_mode(true);
        m.ext.insert(store);
        let (hwnd, address) = (9, 0x2200);
        m.ext.get_or_default::<super::super::Windows>().0.insert(
            hwnd,
            super::super::Window {
                visible: true,
                client: [0, 0, 16, 8],
                extent: [0, 0, 16, 8],
                origin: (0, 0),
                surface: address,
                ..Default::default()
            },
        );
        m.ext.get_or_default::<super::Surfaces>().0.insert(
            address,
            super::Surface {
                hwnd,
                pixels: 0x410000,
                width: 16,
                height: 8,
                view: None,
                drawn: true,
                layered: false,
            },
        );
        m.ext.get_or_default::<super::super::input::Presentation>();
        let compose = |m: &mut Machine<JitCpu>, drawn| {
            let mut env = Env {
                context: m.sys.current,
                cpu: &mut m.cpu,
                sys: &mut m.sys,
                ext: &mut m.ext,
                thunk: 0,
            };
            env.with_service_env(|senv| super::compose(senv, drawn))
                .unwrap();
        };
        // A GDI flush before primary creation keeps the exclusive display mode size.
        compose(&mut m, Some((address, [0, 0, 16, 8])));
        assert_eq!(
            (
                m.ext.get::<SurfaceStore>().width,
                m.ext.get::<SurfaceStore>().height
            ),
            (4, 2)
        );
        // Once a primary surface exists, GDI flushes never resize it.
        let primary = {
            let mut mem = memory(&mut m.cpu);
            let store = m.ext.get_mut::<SurfaceStore>();
            store.display_format = PixelFormat::Rgb565;
            store.primary(&mut mem).unwrap()
        };
        compose(&mut m, Some((address, [0, 0, 16, 8])));
        let store = m.ext.get::<SurfaceStore>();
        assert_eq!((store.width, store.height), (4, 2));
        assert_eq!((store[primary].width, store[primary].height), (4, 2));
        assert_eq!(store[primary].pitch, 8);
    }

    // spec: WINE-GFX-10
    #[test]
    fn z_order_follows_set_window_pos_placement() {
        let (main, popup, tool) = (0x10020, 0x10024, 0x10028);
        let mut order = super::super::Order::default();
        order.place(main, 0, 0);
        // A new window goes to the front even when its first move keeps the z-order.
        order.place(popup, 0, super::SWP_NOZORDER);
        assert_eq!(order.0, [popup, main]);
        order.place(main, 0, 0);
        assert_eq!(order.0, [main, popup]);
        order.place(main, popup, 0);
        assert_eq!(order.0, [popup, main]);
        order.place(tool, main, 0);
        order.place(popup, 0, super::SWP_NOZORDER);
        assert_eq!(order.0, [popup, main, tool]);
        // HWND_BOTTOM.
        order.place(popup, 1, 0);
        assert_eq!(order.0, [main, tool, popup]);
    }

    // spec: WINE-GFX-4
    #[test]
    fn a_client_view_of_whole_pitches_stays_in_storage() {
        let (width, height) = (1936u32, 1057u32);
        let pitch = width * 4;
        // The client area starts after an 8-pixel frame and a 31-pixel caption.
        let (x, y) = (8, 31);
        let start = y * pitch + x * 4;
        assert!(start + pitch * (height - y) <= super::storage(pitch, height));
    }

    // spec: WINE-GFX-10
    #[test]
    fn hidden_base_hands_coincident_windows_to_the_frontmost_one() {
        use crate::user::{Order, Window, Windows, input};
        let mut ext = adv_machine::Ext::default();
        ext.insert(input::Presentation::default());
        ext.get_or_default::<Windows>().0.insert(
            1,
            Window {
                client: [0, 0, 800, 600],
                ..Default::default()
            },
        );
        input::prepare(&ext, 1, (0, 0));
        for hwnd in [2, 3] {
            ext.get_mut::<Windows>().0.insert(
                hwnd,
                Window {
                    visible: true,
                    client: [108, 130, 492, 392],
                    extent: [100, 100, 500, 400],
                    surface: hwnd.into(),
                    ..Default::default()
                },
            );
            ext.get_or_default::<super::Surfaces>().0.insert(
                hwnd.into(),
                super::Surface {
                    hwnd,
                    pixels: 0,
                    width: 400,
                    height: 300,
                    view: None,
                    drawn: true,
                    layered: false,
                },
            );
        }
        for (front, back) in [(2, 3), (3, 2)] {
            ext.get_or_default::<Order>().0 = vec![front, back];
            assert_eq!(super::choose_base(&ext, None), Some(front));
        }
    }

    // spec: WINE-GFX-10 WINE-GFX-11
    #[test]
    fn windowed_directdraw_repaint_keeps_a_coincident_gdi_window_visible() {
        use crate::user::{Order, Window, Windows, input};
        use adv_cpu::JitCpu;
        use adv_device::surface::{PixelFormat, PresentedFrames, Snapshot, SurfaceStore};
        use adv_machine::{Clock, Machine, layout::PARK_ADDR};

        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            adv_abi::Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        m.cpu.map(0x410000, 4096, Prot::RW).unwrap();
        m.cpu.map(0x500000, 65536, Prot::RW).unwrap();
        m.ext.insert(crate::Provider {
            completed: |_, _| None,
        });
        m.ext.insert(input::Presentation::default());
        m.ext.insert(Order(vec![2, 1]));
        for hwnd in [1, 2] {
            m.ext.get_or_default::<Windows>().0.insert(
                hwnd,
                Window {
                    visible: true,
                    client: [0, 0, 4, 2],
                    extent: [0, 0, 4, 2],
                    surface: hwnd.into(),
                    ..Default::default()
                },
            );
        }
        let mut frames = PresentedFrames::new();
        let mut store = SurfaceStore::new(4, 2, 0x500000, 65536, Snapshot::default()).unwrap();
        let video = store
            .create(4, 2, false, PixelFormat::Bgra32, &mut memory(&mut m.cpu))
            .unwrap();
        let rect = store[video].rect();
        store.present(video, &memory(&mut m.cpu), rect).unwrap();
        m.ext.insert(store);
        input::shared_front_frame(&m.ext, 1, video);
        input::presented(&m.ext);
        let overlay = [40, 50, 60, 255].repeat(8);
        m.cpu.write(0x410000, &overlay).unwrap();
        m.ext.get_or_default::<super::Surfaces>().0.insert(
            2,
            super::Surface {
                hwnd: 2,
                pixels: 0x410000,
                width: 4,
                height: 2,
                view: None,
                drawn: true,
                layered: false,
            },
        );
        m.visit_context(None, |env| {
            env.with_service_env(|senv| super::compose(senv, Some((2, [0, 0, 4, 2]))))
        })
        .unwrap()
        .unwrap();
        frames.update(m.ext.get_mut::<SurfaceStore>());
        assert_eq!(m.ext.get::<SurfaceStore>().presenter.bgra, overlay);
        let store = m.ext.get_mut::<SurfaceStore>();
        m.cpu.write(store[video].pixels as u32, &[255; 32]).unwrap();
        store.present(video, &memory(&mut m.cpu), rect).unwrap();
        frames.update(store);
        assert_eq!(store.presenter.bgra, overlay);
        assert_eq!(super::plane_at(&m.ext, 1, 1), Some(2));
    }

    // spec: WINE-GFX-10
    #[test]
    fn reparented_layered_child_visibility_follows_ancestor_and_surface_flag() {
        let (base, child) = (0x10030, 0x10040);
        let mut ext = adv_machine::Ext::default();
        let windows = &mut ext.get_or_default::<super::super::Windows>().0;
        windows.insert(
            base,
            super::super::Window {
                visible: true,
                origin: (10, 40),
                client: [10, 40, 810, 640],
                extent: [0, 0, 810, 640],
                ..Default::default()
            },
        );
        windows.insert(
            child,
            super::super::Window {
                visible: true,
                client: [10, 40, 810, 640],
                extent: [10, 40, 810, 640],
                surface: 0x2000,
                ..Default::default()
            },
        );
        ext.get_or_default::<super::Surfaces>().0.insert(
            0x2000,
            super::Surface {
                hwnd: child,
                pixels: 0x3000,
                width: 800,
                height: 600,
                view: None,
                drawn: true,
                layered: true,
            },
        );
        // Before reparenting, the full-size overlay still needs the base beneath it.
        ext.insert(super::super::Order(vec![child, base]));
        ext.get_or_default::<super::super::input::Presentation>();
        super::super::input::prepare(&ext, base, (10, 40));
        assert_eq!(super::choose_base(&ext, None), Some(base));

        let overlay = ext
            .get_mut::<super::super::Windows>()
            .0
            .get_mut(&child)
            .unwrap();
        overlay.parent = base;
        overlay.client = [0, 0, 800, 600];
        overlay.extent = overlay.client;
        assert!(super::shows(&ext, base));
        assert!(!super::shows(&ext, child));
        assert!(super::shows_layered_child(&ext, child));
        assert_eq!(
            super::super::client_geometry(&ext, child),
            Some(((10, 40), true))
        );
        // Child geometry follows parent movement without a new child report.
        let windows = &mut ext.get_mut::<super::super::Windows>().0;
        windows.get_mut(&base).unwrap().origin = (-20, 80);
        windows.get_mut(&child).unwrap().client = [3, 5, 803, 605];
        assert_eq!(
            super::super::client_geometry(&ext, child),
            Some(((-17, 85), true))
        );
        ext.get_mut::<super::super::Windows>()
            .0
            .get_mut(&base)
            .unwrap()
            .visible = false;
        assert!(!super::shows_layered_child(&ext, child));
    }

    // spec: WINE-GFX-10
    #[test]
    fn intermediate_parent_change_triggers_compose_for_layered_descendant() {
        let (root, mid, child, sibling) = (0x10050, 0x10054, 0x10058, 0x1005c);
        let mut ext = adv_machine::Ext::default();
        let windows = &mut ext.get_or_default::<super::super::Windows>().0;
        for (hwnd, parent) in [(root, 0), (mid, root), (child, mid), (sibling, root)] {
            windows.insert(
                hwnd,
                super::super::Window {
                    visible: true,
                    parent,
                    ..Default::default()
                },
            );
        }
        ext.get_or_default::<super::Surfaces>().0.insert(
            0x2100,
            super::Surface {
                hwnd: child,
                pixels: 0x3100,
                width: 64,
                height: 64,
                view: None,
                drawn: true,
                layered: true,
            },
        );
        assert!(super::needs_compose(&ext, child));
        assert!(super::needs_compose(&ext, mid));
        assert!(super::needs_compose(&ext, root));
        assert!(!super::needs_compose(&ext, sibling));
    }

    // spec: WINE-GFX-7
    #[test]
    fn flush_on_wait_publishes_plain_dirty_window_surface_for_writer_only() {
        use adv_abi::Registry;
        use adv_cpu::{
            JitCpu,
            backend::{Guest, GuestExt, Prot},
        };
        use adv_device::surface::{Snapshot, SurfaceStore};
        use adv_machine::{Clock, Machine, layout::PARK_ADDR};
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        let (hwnd, pixels, address) = (0x10070, 0x410000, 0x420000);
        m.cpu.map(pixels, 4096, Prot::RW).unwrap();
        m.cpu.map(address, 4096, Prot::RW).unwrap();
        m.cpu.map(0x500000, 65536, Prot::RW).unwrap();
        let red: Vec<u8> = [0x00, 0x00, 0xff, 0xff].repeat(64 * 4);
        m.cpu.write(pixels, &red).unwrap();
        let write_surface =
            |cpu: &mut JitCpu, bounds: [i32; 4], color_key: u32, alpha_mask: u32| {
                let rect = [0i32, 0, 64, 4];
                for (i, v) in rect.into_iter().enumerate() {
                    cpu.write_u32(
                        address + adv_nt::native::WINDOW_SURFACE_RECT + 4 * i as u32,
                        v as u32,
                    )
                    .unwrap();
                }
                for (i, v) in bounds.into_iter().enumerate() {
                    cpu.write_u32(
                        address + adv_nt::native::WINDOW_SURFACE_BOUNDS + 4 * i as u32,
                        v as u32,
                    )
                    .unwrap();
                }
                cpu.write_u32(
                    address + adv_nt::native::WINDOW_SURFACE_COLOR_KEY,
                    color_key,
                )
                .unwrap();
                cpu.write_u32(
                    address + adv_nt::native::WINDOW_SURFACE_ALPHA_MASK,
                    alpha_mask,
                )
                .unwrap();
                cpu.write_u32(address + adv_nt::native::WINDOW_SURFACE_SHAPE_REGION, 0)
                    .unwrap();
                cpu.write_u32(address + adv_nt::native::WINDOW_SURFACE_SHAPE_BITMAP, 0)
                    .unwrap();
            };
        m.ext.insert(crate::Provider {
            completed: |_, _| None,
        });
        let store = SurfaceStore::new(64, 4, 0x500000, 65536, Snapshot::default()).unwrap();
        m.ext.insert(store);
        m.ext.get_or_default::<super::super::input::Presentation>();
        m.ext
            .get_or_default::<adv_nt::native::UserServices>()
            .surface(address, true);
        m.ext.get_or_default::<super::super::Windows>().0.insert(
            hwnd,
            super::super::Window {
                visible: true,
                origin: (0, 0),
                client: [0, 0, 64, 4],
                extent: [0, 0, 64, 4],
                surface: address.into(),
                ..Default::default()
            },
        );
        m.ext.get_or_default::<super::Surfaces>().0.insert(
            address.into(),
            super::Surface {
                hwnd,
                pixels: pixels.into(),
                width: 64,
                height: 4,
                view: None,
                drawn: false,
                layered: false,
            },
        );
        let writer = m.spawn("writer", pixels, &[], 4096).unwrap();
        let other = m.spawn("other", pixels, &[], 4096).unwrap();
        let run_wait = |m: &mut Machine<JitCpu>, context: u32| {
            m.visit_context(Some(context), super::flush_on_wait)
                .unwrap()
        };

        // Non-writer wait must not flush before the 50 ms overdue threshold.
        write_surface(&mut m.cpu, [2, 1, 10, 3], super::CLR_INVALID, 0);
        m.ext
            .get::<adv_nt::native::UserServices>()
            .mark_surface_dirty(address, Some(writer));
        assert!(run_wait(&mut m, other).is_none());
        assert_eq!(m.ext.get::<SurfaceStore>().stats.presentations, 0);
        assert!(
            m.ext
                .get::<adv_nt::native::UserServices>()
                .has_dirty_surfaces()
        );

        // Color-keyed surfaces are left for Wine's window_surface_flush.
        write_surface(&mut m.cpu, [2, 1, 10, 3], 0x00ff00, 0);
        assert!(run_wait(&mut m, writer).is_none());
        assert_eq!(m.ext.get::<SurfaceStore>().stats.presentations, 0);
        assert_eq!(
            m.cpu
                .read_u32(address + adv_nt::native::WINDOW_SURFACE_BOUNDS)
                .unwrap(),
            2
        );

        // Writer wait flushes a plain surface and clears Wine's bounds to empty.
        write_surface(&mut m.cpu, [2, 1, 10, 3], super::CLR_INVALID, 0);
        assert!(run_wait(&mut m, writer).is_none());
        assert_eq!(m.ext.get::<SurfaceStore>().stats.presentations, 1);
        assert!(
            !m.ext
                .get::<adv_nt::native::UserServices>()
                .has_dirty_surfaces()
        );
        for (i, expected) in super::EMPTY_BOUNDS.into_iter().enumerate() {
            assert_eq!(
                m.cpu
                    .read_u32(address + adv_nt::native::WINDOW_SURFACE_BOUNDS + 4 * i as u32)
                    .unwrap(),
                expected
            );
        }
    }

    // spec: WINE-GFX-10 WINE-IN-1
    #[test]
    fn disabled_front_base_keeps_its_frame_when_modal_front_presents() {
        use crate::user::{Order, Window, Windows, input::Presentation};
        use adv_abi::{Env, Registry};
        use adv_cpu::{
            JitCpu,
            backend::{Guest, Prot},
        };
        use adv_device::surface::{PixelFormat, Snapshot, SurfaceMemory, SurfaceStore};
        use adv_machine::{Clock, Machine, layout::PARK_ADDR};

        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        m.cpu.map(0x410000, 0x1000, Prot::RW).unwrap();
        m.cpu.map(0x500000, 0x10000, Prot::RW).unwrap();
        let frames = adv_device::surface::PresentedFrames::new();
        let mut store = SurfaceStore::new(8, 6, 0x500000, 0x10000, Snapshot::default()).unwrap();
        let base_front = store
            .create(8, 6, false, PixelFormat::Bgra32, &mut memory(&mut m.cpu))
            .unwrap();
        let native = frames.native_plane(&mut store, 4, 2);
        let modal_front = native.unwrap_or_else(|| {
            store
                .create(4, 2, false, PixelFormat::Bgra32, &mut memory(&mut m.cpu))
                .unwrap()
        });
        let base_pixels = [10, 20, 30, 255].repeat(48);
        memory(&mut m.cpu)
            .write_wide(store[base_front].pixels, &base_pixels)
            .unwrap();
        store
            .present(base_front, &memory(&mut m.cpu), store[base_front].rect())
            .unwrap();
        m.ext.insert(store);
        m.ext.insert(crate::Provider {
            completed: |_, _| None,
        });
        m.ext.insert(Presentation::default());

        let base_hwnd = 1;
        let modal_hwnd = 2;
        let child = 3;
        let base_gdi = 0x2000;
        let gdi_pixels = [255, 255, 255, 255].repeat(48);
        m.cpu.write(0x410000, &gdi_pixels).unwrap();
        m.ext.get_or_default::<super::Surfaces>().0.insert(
            base_gdi,
            super::Surface {
                hwnd: base_hwnd,
                pixels: 0x410000,
                width: 8,
                height: 6,
                view: None,
                drawn: true,
                layered: false,
            },
        );
        let windows = &mut m.ext.get_or_default::<Windows>().0;
        windows.insert(
            base_hwnd,
            Window {
                context: m.sys.current,
                visible: true,
                style: super::WS_DISABLED,
                surface: base_gdi,
                extent: [0, 0, 8, 6],
                outer: [0, 0, 8, 6],
                client: [0, 0, 8, 6],
                origin: (0, 0),
                ..Default::default()
            },
        );
        windows.insert(
            modal_hwnd,
            Window {
                context: m.sys.current,
                visible: true,
                style: 0,
                extent: [2, 2, 6, 4],
                outer: [2, 2, 6, 4],
                client: [2, 2, 6, 4],
                origin: (2, 2),
                ..Default::default()
            },
        );
        windows.insert(
            child,
            Window {
                parent: modal_hwnd,
                visible: true,
                client: [1, 0, 3, 2],
                ..Default::default()
            },
        );
        // Z-order: modal_hwnd is in front of base_hwnd.
        m.ext.insert(Order(vec![modal_hwnd, base_hwnd]));

        // Base presents through its graphics front.
        assert!(super::is_base_window(&m.ext, base_hwnd, base_front));
        super::super::input::scaled_front_frame(&m.ext, base_hwnd, base_front, (8, 6));
        super::super::input::presented(&m.ext);

        // Modal window is not the base while the larger base is disabled.
        assert!(!super::is_base_window(&m.ext, modal_hwnd, modal_front));
        {
            let mut env = Env {
                context: m.sys.current,
                cpu: &mut m.cpu,
                sys: &mut m.sys,
                ext: &mut m.ext,
                thunk: 0,
            };
            super::present_plane(&mut env, child, modal_front, Some((4, 2)), false).unwrap();
            // A projection refresh must keep the submitted base over stale GDI pixels.
            env.with_service_env(|senv| super::compose(senv, None))
                .unwrap();
            if native.is_some() {
                assert_eq!(super::plane(env.ext, child), Some([3, 2, 5, 4]));
                assert_eq!(super::plane_at(env.ext, 3, 2), Some(child));
                assert_eq!(super::plane_at(env.ext, 2, 2), None);
                env.ext
                    .get_mut::<Windows>()
                    .0
                    .get_mut(&child)
                    .unwrap()
                    .visible = false;
                env.with_service_env(|senv| super::compose(senv, None))
                    .unwrap();
                assert_eq!(super::plane(env.ext, child), None);
                assert!(super::needs_compose(env.ext, child));
                env.ext
                    .get_mut::<Windows>()
                    .0
                    .get_mut(&child)
                    .unwrap()
                    .visible = true;
                // A larger base's first Present must already carry the old base as a plane.
                super::super::input::scaled_front_frame(env.ext, child, modal_front, (4, 2));
                super::prepare_base(&mut env, base_hwnd).unwrap();
                assert_eq!(super::plane(env.ext, child), Some([3, 2, 5, 4]));
                super::super::input::scaled_front_frame(env.ext, base_hwnd, base_front, (8, 6));
            }
        }
        assert_eq!(
            super::super::input::presented_window(&m.ext),
            Some(base_hwnd)
        );
        assert_eq!(m.ext.get::<SurfaceStore>().base_source(), Some(base_front));
        assert_eq!(
            super::super::input::front_for(&m.ext, base_hwnd).map(|f| f.source),
            Some(base_front)
        );
        assert_eq!(
            super::super::input::front_for(&m.ext, modal_hwnd).map(|f| f.source),
            Some(modal_front)
        );
    }
}
