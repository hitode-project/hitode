//! The minimal Wine user driver. win32u reports where each window is, and the
//! assembly answers window geometry from those reports, so a guest window is
//! associated with what the host presents.
//!
//! Wine loads the driver by the name in the display device's
//! `GraphicsDriver` value. Its DllMain hands win32u the driver's functions;
//! unset ones keep Wine's null driver behavior. Without explorer's process,
//! the driver also starts the desktop as explorer would.
use std::collections::HashMap;

use adv_abi::dll::ModuleImage;
use adv_abi::{Conv, Env, Outcome, Registry};
use adv_cpu::backend::{Backend, GuestExt, Prot};
use adv_machine::layout::PAGE;
use adv_machine::{Machine, ServiceContinuation, ServiceDeferred, ServiceEnv, ServiceOutcome};
use adv_nt::process::{DesktopThread, Started};

use crate::ServiceHandler;
use crate::guest::{self, Target};

pub(crate) mod display;
pub mod input;
pub mod project;
pub(crate) mod surface;
pub use display::DESKTOP;
pub use surface::{
    WindowPlane, WindowPlane64, flush_on_wait, flush_on_wait_service, is_base_window, prepare_base,
    prepare_base_service, prepare_base_with, present_plane, present_plane_service,
    present_plane_with, window_planes, window_planes64,
};

/// The driver's file name, the display device's `GraphicsDriver`.
pub const MODULE: &str = "wineadv.drv";
/// `WINE_GDI_DRIVER_VERSION` of the vendored Wine.
const VERSION: u32 = 108;
/// A function of `struct user_driver_funcs`, which is 604 bytes for i386 and
/// 1208 for AMD64.
pub(crate) struct Func {
    pub name: &'static str,
    /// Its offsets, for i386 and AMD64.
    pub offsets: (u32, u32),
    pub handler: ServiceHandler,
}
pub(crate) const FUNCS: [Func; 8] = [
    func("UpdateDisplayDevices", (468, 936), display::update),
    func("CreateWindow", (476, 952), create_window),
    func("DestroyWindow", (484, 968), destroy_window),
    func("ProcessEvents", (496, 992), input::process),
    func("SetDesktopWindow", (512, 1024), set_desktop_window),
    func("SetWindowStyle", (536, 1072), style_changed),
    func("CreateWindowSurface", (572, 1144), surface::create),
    func("WindowPosChanged", (580, 1160), position_changed),
];
const fn func(name: &'static str, offsets: (u32, u32), handler: ServiceHandler) -> Func {
    Func {
        name,
        offsets,
        handler,
    }
}
/// Where `struct window_surface_funcs` follows in the same page.
pub(crate) const SURFACE_FUNCS: (u32, u32) = (1024, 1216);
/// Rectangles in `struct window_rects`: window, client, visible.
const CLIENT_RECT: u32 = 16;
const VISIBLE_RECT: u32 = 32;
const SWP_NOSIZE: u32 = 0x1;
const SWP_NOMOVE: u32 = 0x2;
const SWP_NOZORDER: u32 = 0x4;
const SWP_NOREDRAW: u32 = 0x8;
const SWP_NOACTIVATE: u32 = 0x10;
const SWP_ASYNCWINDOWPOS: u32 = 0x4000;
const HWND_BOTTOM: u32 = 1;
const GWL_STYLE: u32 = -16i32 as u32;
const SWP_SHOWWINDOW: u32 = 0x40;
const SWP_HIDEWINDOW: u32 = 0x80;
const RDW_INVALIDATE: u32 = 0x0001;
const RDW_ERASE: u32 = 0x0004;
const RDW_ALLCHILDREN: u32 = 0x0080;
const WS_VISIBLE: u32 = 0x1000_0000;
const DESKTOP_CLASS_ATOM: u32 = 32769;
/// WS_POPUP, WS_CLIPSIBLINGS and WS_CLIPCHILDREN, as explorer creates them.
const DESKTOP_STYLE: u32 = 0x8600_0000;
/// `NtUserCallTwoParam_GetVirtualScreenRect`, with `MDT_DEFAULT` (0).
const GET_VIRTUAL_SCREEN_RECT: u32 = 8;
const EVENT_ALL_ACCESS: u32 = 0x1f_0003;
const THREAD_ALL_ACCESS: u32 = 0x1f_ffff;
/// The pseudo handles, which AMD64 extends by their sign.
const CURRENT_PROCESS: (u64, u64) = (0xffff_ffff, u64::MAX);
const CURRENT_THREAD: u64 = -2i64 as u64;
/// `WaitAny` for NtWaitForMultipleObjects.
const WAIT_ANY: u32 = 1;

/// What win32u last reported about a window.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Window {
    /// Left, top, right, bottom, in the parent's client coordinates.
    pub client: [i32; 4],
    /// The part of the window its surface holds, in the same coordinates.
    pub extent: [i32; 4],
    pub visible: bool,
    /// Client origin on screen for top-level windows.
    pub origin: (i32, i32),
    /// The window rectangle, in the same coordinates as `client`.
    pub outer: [i32; 4],
    /// The driver surface bound by win32u, or zero for an unbacked window.
    surface: u64,
    parent: u32,
    /// A top-level window's style.
    style: u32,
    /// The display mode's size while the window's Direct3D 9 device is in
    /// exclusive fullscreen.
    exclusive: Option<(u32, u32)>,
    /// The next size the guest gives the exclusive window is undone.
    undo_size: bool,
    /// The guest context that owns the window.
    context: adv_machine::CtxId,
}

/// The windows win32u reported, by handle.
#[derive(Default)]
struct Windows(HashMap<u32, Window>);

/// Top-level windows in z-order, front first, as `WindowPosChanged` placed them.
#[derive(Default)]
struct Order(Vec<u32>);

impl Order {
    /// Place `hwnd` after `insert_after`, as SetWindowPos does. A window
    /// first seen goes to the front, where Wine links a new window.
    fn place(&mut self, hwnd: u32, insert_after: u32, flags: u32) {
        let known = self.0.contains(&hwnd);
        if known && flags & SWP_NOZORDER != 0 {
            return;
        }
        self.0.retain(|&window| window != hwnd);
        let at = match insert_after {
            _ if !known && flags & SWP_NOZORDER != 0 => 0,
            HWND_BOTTOM => self.0.len(),
            after => self
                .0
                .iter()
                .position(|&window| window == after)
                .map_or(0, |at| at + 1),
        };
        self.0.insert(at, hwnd);
    }
}

/// The guest copy of the driver's function tables.
pub(crate) struct Funcs(pub u64);

pub(super) fn register(registry: &mut Registry) {
    surface::register(registry);
    input::register(registry);
    display::register(registry);
    registry.add(MODULE, "DllMain", Conv::Stdcall { argc: 3 }, |env| {
        crate::run_service(env, 3, attach)
    });
    registry.add(MODULE, "CreateWindow", Conv::Cdecl { argc: 1 }, |env| {
        crate::run_service(env, 1, create_window)
    });
    registry.add(MODULE, "DestroyWindow", Conv::Cdecl { argc: 1 }, |env| {
        crate::run_service(env, 1, destroy_window)
    });
    registry.add(
        MODULE,
        "DesktopThread",
        Conv::Stdcall { argc: 1 },
        desktop_thread_32,
    );
    registry.add(MODULE, "SetDesktopWindow", Conv::Cdecl { argc: 1 }, |env| {
        crate::run_service(env, 1, set_desktop_window)
    });
    registry.add(MODULE, "WindowPosChanged", Conv::Cdecl { argc: 6 }, |env| {
        crate::run_service(env, 6, position_changed)
    });
    registry.add(MODULE, "SetWindowStyle", Conv::Cdecl { argc: 3 }, |env| {
        crate::run_service(env, 3, style_changed)
    });
}

/// CreateWindow(hwnd).
fn create_window(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    if let Err(error) = input::init(env) {
        return ServiceOutcome::Fail(error);
    }
    let hwnd = guest::arg(env, 0) as u32;
    env.ext
        .get_or_default::<Windows>()
        .0
        .entry(hwnd)
        .or_default()
        .context = env.context;
    ServiceOutcome::Return(1)
}

/// DestroyWindow(hwnd).
fn destroy_window(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let hwnd = guest::arg(env, 0) as u32;
    let affected = surface::plane(env.ext, hwnd).is_some()
        || input::presented_window(env.ext) == Some(hwnd)
        || input::front_for(env.ext, hwnd).is_some();
    env.ext.get_or_default::<Windows>().0.remove(&hwnd);
    env.ext
        .get_or_default::<Order>()
        .0
        .retain(|&window| window != hwnd);
    input::forget_window(env.ext, hwnd);
    project::forget(env.ext, hwnd);
    if affected
        && env
            .ext
            .try_get::<adv_device::surface::SurfaceStore>()
            .is_some()
        && env.ext.try_get::<crate::Provider>().is_some()
        && let Err(error) = surface::compose(env, None)
    {
        return ServiceOutcome::Fail(error);
    }
    ServiceOutcome::Return(0)
}

/// SetWindowStyle(hwnd, offset, STYLESTRUCT *): enabling or disabling a
/// window can hand over the base (WINE-GFX-10).
fn style_changed(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let [hwnd, offset] = [0, 1].map(|i| guest::arg(env, i) as u32);
    let style = guest::arg(env, 2);
    if offset != GWL_STYLE {
        return ServiceOutcome::Return(0);
    }
    let Ok(new) = guest::read_u32(env, style + 4) else {
        return ServiceOutcome::Fail("user driver: unreadable STYLESTRUCT".into());
    };
    let Some(window) = env.ext.get_mut::<Windows>().0.get_mut(&hwnd) else {
        return ServiceOutcome::Return(0);
    };
    window.style = new;
    match surface::compose(env, None) {
        Ok(()) => ServiceOutcome::Return(0),
        Err(error) => ServiceOutcome::Fail(error),
    }
}

/// Write the function table and build the driver's image.
pub(super) fn image<B: Backend>(machine: &mut Machine<B>) -> Result<ModuleImage, String> {
    let funcs = machine
        .sys
        .vm
        .alloc(&mut machine.cpu, PAGE, Prot::RW)
        .map_err(|e| e.to_string())?;
    for Func { name, offsets, .. } in FUNCS {
        let entry = machine
            .sys
            .thunks
            .publish(&mut machine.cpu, MODULE, name)
            .map_err(|e| e.to_string())?;
        machine
            .cpu
            .write_u32(funcs + offsets.0, entry)
            .map_err(|e| e.to_string())?;
    }
    for (index, (name, _)) in surface::FUNCS.into_iter().enumerate() {
        let entry = machine
            .sys
            .thunks
            .publish(&mut machine.cpu, MODULE, name)
            .map_err(|e| e.to_string())?;
        machine
            .cpu
            .write_u32(funcs + SURFACE_FUNCS.0 + 4 * index as u32, entry)
            .map_err(|e| e.to_string())?;
    }
    machine.ext.insert(Funcs(funcs.into()));
    let desktop_thread = machine
        .sys
        .thunks
        .publish(&mut machine.cpu, MODULE, "DesktopThread")
        .map_err(|e| e.to_string())?;
    machine.ext.insert(DesktopThread(desktop_thread));
    machine.ext.insert(adv_nt::native::UserServices::default());
    machine.ext.insert(input::Presentation::default());
    display::install(machine)?;
    ModuleImage::build_with_entry(machine, MODULE, Some("DllMain"), &[], &[])
}

/// DllMain: on process attach, give win32u the function table.
pub(crate) fn attach(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if guest::arg(env, 1) as u32 != DLL_PROCESS_ATTACH {
        return ServiceOutcome::Return(1);
    }
    // Wine's drivers make this call from their Unix side; here win32u.so is
    // guest code like the image, so the call goes to it directly.
    let set = match guest::win32u(env, "__wine_set_user_driver") {
        Ok(set) => set,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    let funcs = env.ext.get::<Funcs>().0;
    guest::call(env, set, [funcs, VERSION.into()], |_, _| {
        ServiceOutcome::Return(1)
    })
}

/// The guest `struct window_surface_funcs` of the driver's surfaces.
fn surface_funcs(env: &ServiceEnv<'_>) -> u64 {
    let offset = guest::pick(env.ext, SURFACE_FUNCS.0, SURFACE_FUNCS.1);
    env.ext.get::<Funcs>().0 + u64::from(offset)
}

/// user32's export `name`, once it is loaded.
fn user32(env: &ServiceEnv<'_>, name: &str) -> Option<Target> {
    guest::export(env, "user32.dll", name)
}

/// What win32u last reported about `hwnd`.
pub fn window(ext: &adv_machine::Ext, hwnd: u32) -> Option<Window> {
    ext.try_get::<Windows>()?.0.get(&hwnd).copied()
}

impl Window {
    pub fn minimized(self) -> bool {
        self.style & 0x2000_0000 != 0
    }

    /// The rectangle a front's frames for this window cover, in the same
    /// coordinates as `client`. Exclusive fullscreen scans out over the whole
    /// screen, whatever size the guest gives the window (WINE-IN-1).
    pub fn front_rect(self) -> [i32; 4] {
        self.exclusive.map_or(self.client, |(width, height)| {
            [0, 0, width as i32, height as i32]
        })
    }

    /// The display mode's size while the window is in exclusive fullscreen.
    pub fn exclusive(self) -> Option<(u32, u32)> {
        self.exclusive
    }

    /// Whether the window is in exclusive fullscreen and fills the screen.
    pub fn covers_screen(self) -> bool {
        self.exclusive.is_some() && self.client == self.front_rect()
    }

    /// The outer rectangle that gives this window the specified client area.
    pub fn outer_for_client(self, client: [i32; 4]) -> [i32; 4] {
        std::array::from_fn(|i| client[i] + (self.outer[i] - self.client[i]))
    }
}

/// Cover the screen with `hwnd` as a Direct3D 9 device enters exclusive
/// fullscreen on it, in a display mode of `size`.
pub fn enter_exclusive_service(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    size: (u32, u32),
    then: ServiceContinuation,
) -> ServiceOutcome {
    if let Some(window) = env.ext.get_or_default::<Windows>().0.get_mut(&hwnd) {
        window.exclusive = Some(size);
        window.undo_size = false;
    }
    let armed = move |env: &mut ServiceEnv<'_>, resume| {
        if let Some(window) = env.ext.get_or_default::<Windows>().0.get_mut(&hwnd) {
            window.undo_size = window.exclusive.is_some();
        }
        then(env, resume)
    };
    // The first move applies a style the guest changed before, which can
    // change the frame's size.
    cover_screen(
        env,
        hwnd,
        Box::new(move |env, _| cover_screen(env, hwnd, Box::new(armed))),
    )
}

/// Win32 [`Env`] wrapper for [`enter_exclusive_service`].
pub fn enter_exclusive(
    env: &mut Env<'_>,
    hwnd: u32,
    size: (u32, u32),
    then: adv_machine::Continuation,
) -> Outcome {
    if let Some(window) = env.ext.get_or_default::<Windows>().0.get_mut(&hwnd) {
        window.exclusive = Some(size);
        window.undo_size = false;
    }
    let armed = move |env: &mut Env<'_>, resume| {
        if let Some(window) = env.ext.get_or_default::<Windows>().0.get_mut(&hwnd) {
            window.undo_size = window.exclusive.is_some();
        }
        then(env, resume)
    };
    cover_screen_32(
        env,
        hwnd,
        Box::new(move |env, _| cover_screen_32(env, hwnd, Box::new(armed))),
    )
}

/// Show `hwnd` and make `focus` the foreground window, as Direct3D 9 does when
/// a windowed or new device enters exclusive fullscreen. `focus` can be hidden
/// and stays so.
pub fn show_exclusive_service(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    focus: u32,
    then: ServiceContinuation,
) -> ServiceOutcome {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS;
    set_window_pos(
        env,
        hwnd,
        [0; 4],
        flags,
        Box::new(move |env, _| {
            let Some(target) = user32(env, "SetForegroundWindow") else {
                return then(env, adv_machine::Resume::Returned(0));
            };
            guest::call(env, target, [focus], then)
        }),
    )
}

/// Win32 [`Env`] wrapper for [`show_exclusive_service`].
pub fn show_exclusive(
    env: &mut Env<'_>,
    hwnd: u32,
    focus: u32,
    then: adv_machine::Continuation,
) -> Outcome {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS;
    set_window_pos_32(
        env,
        hwnd,
        [0; 4],
        flags,
        Box::new(move |env, _| {
            let Some(target) = adv_nt::process::module_base(env.cpu, env.sys.peb, "user32.dll")
                .and_then(|base| {
                    adv_nt::process::module_export(env.cpu, base, "SetForegroundWindow")
                })
            else {
                return then(env, adv_machine::Resume::Returned(0));
            };
            Outcome::call(target, [focus], then)
        }),
    )
}

/// Record that no Direct3D 9 device is in exclusive fullscreen on `hwnd`.
pub fn leave_exclusive(ext: &mut adv_machine::Ext, hwnd: u32) {
    if let Some(window) = ext.get_or_default::<Windows>().0.get_mut(&hwnd) {
        window.exclusive = None;
        window.undo_size = false;
    }
}

fn cover_screen(env: &mut ServiceEnv<'_>, hwnd: u32, then: ServiceContinuation) -> ServiceOutcome {
    match window(env.ext, hwnd) {
        Some(window) if !window.covers_screen() => {
            let rect = window.outer_for_client(window.front_rect());
            set_window_rect_service(env, hwnd, rect, then)
        }
        _ => then(env, adv_machine::Resume::Returned(0)),
    }
}

fn cover_screen_32(env: &mut Env<'_>, hwnd: u32, then: adv_machine::Continuation) -> Outcome {
    match window(env.ext, hwnd) {
        Some(window) if !window.covers_screen() => {
            let rect = window.outer_for_client(window.front_rect());
            set_window_rect(env, hwnd, rect, then)
        }
        _ => then(env, adv_machine::Resume::Returned(0)),
    }
}

/// Direct3D 9 undoes the first size the guest gives its window in exclusive
/// fullscreen, once the window's thread handles messages (WINE-IN-1).
fn undo_guest_size(env: &mut ServiceEnv<'_>, hwnd: u32, done: input::Done) -> ServiceOutcome {
    let window = env.ext.get_mut::<Windows>().0.get_mut(&hwnd);
    let Some(window) = window.filter(|window| window.undo_size && !window.minimized()) else {
        return done(env);
    };
    window.undo_size = false;
    cover_screen(env, hwnd, Box::new(move |env, _| done(env)))
}

fn set_window_pos(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    rect: [i32; 4],
    flags: u32,
    then: ServiceContinuation,
) -> ServiceOutcome {
    let Some(target) = user32(env, "SetWindowPos") else {
        return then(env, adv_machine::Resume::Returned(0));
    };
    let [left, top, right, bottom] = rect;
    let args = [
        hwnd,
        0,
        left as u32,
        top as u32,
        (right - left) as u32,
        (bottom - top) as u32,
        SWP_NOZORDER | SWP_NOACTIVATE | flags,
    ];
    guest::call(env, target, args, then)
}

fn set_window_pos_32(
    env: &mut Env<'_>,
    hwnd: u32,
    rect: [i32; 4],
    flags: u32,
    then: adv_machine::Continuation,
) -> Outcome {
    let Some(target) = adv_nt::process::module_base(env.cpu, env.sys.peb, "user32.dll")
        .and_then(|base| adv_nt::process::module_export(env.cpu, base, "SetWindowPos"))
    else {
        return then(env, adv_machine::Resume::Returned(0));
    };
    let [left, top, right, bottom] = rect;
    let args = [
        hwnd,
        0,
        left as u32,
        top as u32,
        (right - left) as u32,
        (bottom - top) as u32,
        SWP_NOZORDER | SWP_NOACTIVATE | flags,
    ];
    Outcome::call(target, args, then)
}

/// Move and resize a Wine window, preserving its activation and z-order.
pub fn set_window_rect_service(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    rect: [i32; 4],
    then: ServiceContinuation,
) -> ServiceOutcome {
    set_window_pos(env, hwnd, rect, SWP_ASYNCWINDOWPOS, then)
}

/// Win32 [`Env`] wrapper for [`set_window_rect_service`].
pub fn set_window_rect(
    env: &mut Env<'_>,
    hwnd: u32,
    rect: [i32; 4],
    then: adv_machine::Continuation,
) -> Outcome {
    set_window_pos_32(env, hwnd, rect, SWP_ASYNCWINDOWPOS, then)
}

/// Resize a Wine window to a client extent while keeping its position and order.
pub fn resize_client_service(
    env: &mut ServiceEnv<'_>,
    hwnd: u32,
    size: [u32; 2],
    then: ServiceContinuation,
) -> ServiceOutcome {
    let Some(window) = window(env.ext, hwnd) else {
        return then(env, adv_machine::Resume::Returned(0));
    };
    let [left, top, right, bottom] = window.client;
    let [x, y, outer_right, outer_bottom] = window.outer;
    let width = size[0] as i32 + ((outer_right - x) - (right - left)).max(0);
    let height = size[1] as i32 + ((outer_bottom - y) - (bottom - top)).max(0);
    set_window_pos(env, hwnd, [0, 0, width, height], SWP_NOMOVE, then)
}

/// Win32 [`Env`] wrapper for [`resize_client_service`].
pub fn resize_client(
    env: &mut Env<'_>,
    hwnd: u32,
    size: [u32; 2],
    then: adv_machine::Continuation,
) -> Outcome {
    let Some(window) = window(env.ext, hwnd) else {
        return then(env, adv_machine::Resume::Returned(0));
    };
    let [left, top, right, bottom] = window.client;
    let [x, y, outer_right, outer_bottom] = window.outer;
    let width = size[0] as i32 + ((outer_right - x) - (right - left)).max(0);
    let height = size[1] as i32 + ((outer_bottom - y) - (bottom - top)).max(0);
    set_window_pos_32(env, hwnd, [0, 0, width, height], SWP_NOMOVE, then)
}

/// Every window win32u reported, with the guest thread that owns it.
fn windows(ext: &adv_machine::Ext) -> Vec<(u32, adv_machine::CtxId)> {
    let mut windows: Vec<_> = ext
        .try_get::<Windows>()
        .into_iter()
        .flat_map(|windows| windows.0.iter())
        .map(|(&hwnd, window)| (hwnd, window.context))
        .collect();
    windows.sort_unstable();
    windows
}

/// The desktop window, which presents nothing itself.
struct Desktop(u32);

/// SetDesktopWindow(hwnd).
fn set_desktop_window(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let hwnd = guest::arg(env, 0) as u32;
    env.ext.insert(Desktop(hwnd));
    ServiceOutcome::Return(0)
}

fn is_desktop(env: &ServiceEnv<'_>, hwnd: u32) -> bool {
    env.ext
        .try_get::<Desktop>()
        .is_some_and(|desktop| desktop.0 == hwnd)
}

/// `PEB.LoaderLock` and `RTL_CRITICAL_SECTION.OwningThread`.
const PEB_LOADER_LOCK: (u32, u32) = (0xa0, 0x110);
const CRITICAL_SECTION_OWNER: (u32, u32) = (0xc, 0x10);

/// The block the thread asking for the desktop shares with the desktop
/// thread, as the thread's parameter: the event the desktop thread sets once
/// the desktop is shown, the desktop thread's handle, then the loader lock the
/// asker lends it and the asker's id, both zero when it holds none. The
/// event and thread handles are the wait's handle array. The caller's TEB
/// supplies the TLS vector capacity under the loader lock. Each field is as
/// wide as a pointer.
const START_EVENT: u32 = 0;
const START_THREAD: u32 = 1;
const START_LOCK: u32 = 2;
const START_OWNER: u32 = 3;
const START_CALLER_TEB: u32 = 4;

fn start_field(env: &ServiceEnv<'_>, start: u32, field: u32) -> u64 {
    u64::from(start + field * guest::pick(env.ext, 4, 8))
}

/// The loader lock.
pub(crate) fn loader_lock(env: &ServiceEnv<'_>) -> Result<u64, String> {
    let at = guest::pick(env.ext, PEB_LOADER_LOCK.0, PEB_LOADER_LOCK.1);
    guest::read_pointer(env, guest::peb(env) + u64::from(at))
}

/// Where the critical section `lock` names the thread that holds it.
fn lock_owner(env: &ServiceEnv<'_>, lock: u64) -> u64 {
    let (i386, amd64) = CRITICAL_SECTION_OWNER;
    lock + u64::from(guest::pick(env.ext, i386, amd64))
}

/// The loader lock's address when the calling thread holds it, with its id.
fn held_loader_lock(env: &mut ServiceEnv<'_>) -> Option<(u64, u64)> {
    let lock = loader_lock(env).ok()?;
    let owner = guest::read_pointer(env, lock_owner(env, lock)).ok()?;
    let tid = guest::thread_id(env).ok()?;
    (owner == tid).then_some((lock, tid))
}

/// Make `owner` hold the critical section `lock`.
fn hand_over(env: &mut ServiceEnv<'_>, lock: u64, owner: u64) -> Result<(), String> {
    let at = lock_owner(env, lock);
    guest::write_pointer(env, at, owner).map_err(|e| format!("{MODULE}: {e}"))
}

/// Win32 [`adv_nt::process::Desktop`] callback wrapping [`start_desktop_service`].
pub(crate) fn start_desktop(env: &mut Env<'_>, then: Started) -> Outcome {
    let outcome = crate::run_service_with(env, |senv| {
        start_desktop_service(senv, Box::new(|_| ServiceOutcome::Return(DESKTOP_STARTED)))
    });
    after_desktop(outcome, then)
}

/// What [`start_desktop_service`] returns to [`start_desktop`] at its end.
const DESKTOP_STARTED: u32 = u32::MAX;

/// Runs `started` where `outcome` ends with [`DESKTOP_STARTED`]. Each call
/// carries its own continuation, as several threads may start the desktop.
fn after_desktop(outcome: Outcome, started: Started) -> Outcome {
    match outcome {
        Outcome::Return(DESKTOP_STARTED) => Outcome::Defer { then: started },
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
            then: Box::new(move |env, resume| after_desktop(then(env, resume), started)),
        },
        Outcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| after_desktop(then(env, resume), started)),
        },
        Outcome::Defer { then } => Outcome::Defer {
            then: Box::new(move |env| after_desktop(then(env), started)),
        },
        Outcome::HostRequest { then } => Outcome::HostRequest {
            then: Box::new(move |env| after_desktop(then(env), started)),
        },
        other => other,
    }
}

/// Explorer's desktop startup: a thread of its own creates the desktop, as
/// explorer's desktop thread does, and the thread that asked for it waits until
/// it exists. The desktop then answers sent messages whatever the process's
/// threads do. The thread skips the loader, as explorer's runs outside the
/// process, so no DLL sees it attach. A caller often asks from a DllMain: it
/// then lends the loader lock it holds to the desktop thread, which creates
/// the desktop on its behalf while it waits, and gets it back before it wakes.
pub(crate) fn start_desktop_service(
    env: &mut ServiceEnv<'_>,
    then: ServiceDeferred,
) -> ServiceOutcome {
    let ntdll = guest::module_named(env, "ntdll.dll");
    let export = |name| ntdll.and_then(|base| guest::export_at(env, base, name));
    let (Some(create_event), Some(create_thread), Some(wait), Some(close)) = (
        export("NtCreateEvent"),
        export("NtCreateThreadEx"),
        export("NtWaitForMultipleObjects"),
        export("NtClose"),
    ) else {
        return ServiceOutcome::Fail(format!("{MODULE}: ntdll.dll is needed"));
    };
    let entry = if env.is_64() {
        env.ext.get::<crate::win64::DesktopThread>().0.0
    } else {
        env.ext.get::<DesktopThread>().0.into()
    };
    let loan = held_loader_lock(env);
    let start = match guest::slot(env) {
        Ok(start) => start,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    let (lock, owner) = loan.unwrap_or((0, 0));
    for (field, value) in [
        (START_EVENT, 0),
        (START_THREAD, 0),
        (START_LOCK, lock),
        (START_OWNER, owner),
        (START_CALLER_TEB, guest::teb(env)),
    ] {
        let at = start_field(env, start, field);
        if let Err(error) = guest::write_pointer(env, at, value) {
            return ServiceOutcome::Fail(error);
        }
    }
    let [event_at, thread_at] =
        [START_EVENT, START_THREAD].map(|field| start_field(env, start, field));
    // A notification event, created unsignaled, that the desktop thread sets.
    let event = [event_at, EVENT_ALL_ACCESS.into(), 0, 0, 0];
    guest::call(env, create_event, event, move |env, status| {
        if status.value() != 0 {
            guest::free_slot(env, start);
            return then(env);
        }
        let Ok(event) = guest::read_pointer(env, event_at) else {
            return ServiceOutcome::Fail(format!("{MODULE}: unreadable event handle"));
        };
        let flags = adv_nt::thread::THREAD_CREATE_FLAGS_SKIP_THREAD_ATTACH
            | adv_nt::thread::THREAD_CREATE_FLAGS_SKIP_LOADER_INIT;
        let args = [
            thread_at,
            THREAD_ALL_ACCESS.into(),
            0,
            guest::pick(env.ext, CURRENT_PROCESS.0, CURRENT_PROCESS.1),
            entry,
            start.into(),
            flags.into(),
            0,
            0,
            0,
            0,
        ];
        guest::call(env, create_thread, args, move |env, status| {
            if status.value() != 0 {
                guest::free_slot(env, start);
                return guest::call(env, close, [event], move |env, _| then(env));
            }
            let Ok(thread) = guest::read_pointer(env, thread_at) else {
                return ServiceOutcome::Fail(format!("{MODULE}: unreadable thread handle"));
            };
            // Either the desktop is shown, or its thread ended without
            // giving the lock back, which the asker then takes back itself.
            let any = [2, start, WAIT_ANY, 0, 0];
            guest::call(env, wait, any, move |env, woke| {
                guest::free_slot(env, start);
                if woke.value() == 1
                    && let Some((lock, owner)) = loan
                    && let Err(error) = hand_over(env, lock, owner)
                {
                    return ServiceOutcome::Fail(error);
                }
                guest::call(env, close, [event], move |env, _| {
                    guest::call(env, close, [thread], move |env, _| then(env))
                })
            })
        })
    })
}

/// The AMD64 desktop thread entry point, running natively on [`ServiceEnv`].
pub(crate) fn desktop_thread_64(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let start = guest::arg(env, 0) as u32;
    let words = [START_EVENT, START_LOCK, START_OWNER, START_CALLER_TEB]
        .map(|field| guest::read_pointer(env, start_field(env, start, field)));
    let [Ok(event), Ok(lock), Ok(owner), Ok(caller_teb)] = words else {
        return ServiceOutcome::Fail(format!("{MODULE}: unreadable desktop start block"));
    };
    let loan = (lock != 0).then_some((lock, owner));
    if loan.is_some() {
        let taken = guest::thread_id(env).and_then(|tid| hand_over(env, lock, tid));
        if let Err(error) = taken {
            return ServiceOutcome::Fail(error);
        }
    }
    let then: ServiceDeferred = Box::new(move |env| create_desktop(env, event, loan));
    crate::user64::tls::init(env, caller_teb, then)
}

/// The i386 desktop thread entry point, running TLS setup through `adv-nt`
/// before handing over to [`create_desktop`].
fn desktop_thread_32(env: &mut Env<'_>) -> Outcome {
    let start = env.arg(0);
    let setup = env.with_service_env(|senv| {
        let words = [START_EVENT, START_LOCK, START_OWNER, START_CALLER_TEB]
            .map(|field| guest::read_pointer(senv, start_field(senv, start, field)));
        let [Ok(event), Ok(lock), Ok(owner), Ok(caller_teb)] = words else {
            return Err(format!("{MODULE}: unreadable desktop start block"));
        };
        let loan = (lock != 0).then_some((lock, owner));
        if loan.is_some() {
            let tid = guest::thread_id(senv)?;
            hand_over(senv, lock, tid)?;
        }
        Ok((event, loan, caller_teb as u32))
    });
    let (event, loan, caller_teb) = match setup {
        Ok(v) => v,
        Err(error) => return Outcome::Fail(error),
    };
    let then: Started = Box::new(move |env| {
        crate::run_service_with(env, move |senv| create_desktop(senv, event, loan))
    });
    adv_nt::process::init_desktop_tls(env, caller_teb, then)
}

fn create_desktop(
    env: &mut ServiceEnv<'_>,
    event: u64,
    loan: Option<(u64, u64)>,
) -> ServiceOutcome {
    let user32 = guest::module_named(env, "user32.dll");
    let export = |name| user32.and_then(|base| guest::export_at(env, base, name));
    let exports = (|| {
        Some((
            export("CreateWindowExW")?,
            export("SetWindowPos")?,
            export("SetCursorPos")?,
            export("GetMessageW")?,
            export("DispatchMessageW")?,
        ))
    })();
    let set_event = guest::export(env, "ntdll.dll", "NtSetEvent");
    let (Some((create, position, set_cursor, get, dispatch)), Some(set_event), Ok(measure)) =
        (exports, set_event, guest::win32u(env, "NtUserCallTwoParam"))
    else {
        return ServiceOutcome::Fail(format!(
            "{MODULE}: user32.dll, ntdll.dll and win32u.so are needed"
        ));
    };
    let scratch = match guest::slot(env) {
        Ok(scratch) => scratch,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    let message: Vec<u8> = "Message\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    if let Err(error) = guest::write(env, scratch.into(), &message) {
        return ServiceOutcome::Fail(format!("{MODULE}: {error}"));
    }
    let window = |class, size| [0, class, 0, DESKTOP_STYLE, 0, 0, size, size, 0, 0, 0, 0];
    let desktop = window(DESKTOP_CLASS_ATOM, 0);
    guest::call(env, create, desktop, move |env, desktop| {
        let desktop = desktop.value();
        guest::call(env, create, window(scratch, 100), move |env, _| {
            guest::call(
                env,
                measure,
                [scratch, 0, GET_VIRTUAL_SCREEN_RECT],
                move |env, _| {
                    let [left, top, right, bottom] = match read_rect(env, scratch.into()) {
                        Ok(rect) => rect,
                        Err(error) => return ServiceOutcome::Fail(error),
                    };
                    let (width, height) = ((right - left) as u32, (bottom - top) as u32);
                    let args = [
                        desktop,
                        0,
                        left as u32,
                        top as u32,
                        width,
                        height,
                        SWP_SHOWWINDOW | SWP_NOACTIVATE,
                    ];
                    guest::call(env, position, args, move |env, _| {
                        // Start the pointer at the desktop center as Windows does,
                        // never at (0, 0) where fullscreen top-edge bars auto-open.
                        let center = [
                            (left + (width / 2) as i32) as u32,
                            (top + (height / 2) as i32) as u32,
                        ];
                        guest::call(env, set_cursor, center, move |env, _| {
                            if let Some((lock, owner)) = loan
                                && let Err(error) = hand_over(env, lock, owner)
                            {
                                return ServiceOutcome::Fail(error);
                            }
                            guest::call(env, set_event, [event, 0], move |env, _| {
                                dispatch_messages(env, scratch, get, dispatch)
                            })
                        })
                    })
                },
            )
        })
    })
}

/// GetMessageW and DispatchMessageW into `msg` until the queue quits.
fn dispatch_messages(
    env: &mut ServiceEnv<'_>,
    msg: u32,
    get: Target,
    dispatch: Target,
) -> ServiceOutcome {
    guest::call(env, get, [msg, 0, 0, 0], move |env, got| {
        if got.value() as i32 <= 0 {
            guest::free_slot(env, msg);
            return end_thread(env);
        }
        guest::call(env, dispatch, [msg], move |env, _| {
            dispatch_messages(env, msg, get, dispatch)
        })
    })
}

/// End the calling thread through ntdll's NtTerminateThread.
fn end_thread(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let current = if env.is_64() {
        CURRENT_THREAD
    } else {
        u64::from(adv_nt::thread::CURRENT_THREAD)
    };
    match guest::export(env, "ntdll.dll", "NtTerminateThread") {
        Some(terminate) => guest::call(env, terminate, [current, 0], |_, _| {
            ServiceOutcome::Fail(format!("{MODULE}: the desktop thread did not end"))
        }),
        None => ServiceOutcome::Fail(format!("{MODULE}: ntdll.dll is needed")),
    }
}

fn read_rect(env: &ServiceEnv<'_>, at: u64) -> Result<[i32; 4], String> {
    let mut sides = [0; 4];
    for (index, side) in sides.iter_mut().enumerate() {
        *side = guest::read_u32(env, at + 4 * index as u64).map_err(|e| format!("{MODULE}: {e}"))?
            as i32;
    }
    Ok(sides)
}

/// WindowPosChanged(hwnd, insert_after, owner_hint, swp_flags, rects, surface).
fn position_changed(env: &mut ServiceEnv<'_>) -> ServiceOutcome {
    let [hwnd, insert_after, flags] = [0, 1, 3].map(|i| guest::arg(env, i) as u32);
    let [rects, surface] = [4, 5].map(|i| guest::arg(env, i));
    let (outer, client, extent) = match (
        read_rect(env, rects),
        read_rect(env, rects + u64::from(CLIENT_RECT)),
        read_rect(env, rects + u64::from(VISIBLE_RECT)),
    ) {
        (Ok(outer), Ok(client), Ok(extent)) => (outer, client, extent),
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            return ServiceOutcome::Fail(error);
        }
    };
    if is_desktop(env, hwnd) {
        // Keep the desktop invisible and out of z-order, while retaining the
        // geometry win32u reports for APIs such as EVR that create a D3D9
        // device against GetDesktopWindow().
        let window = env
            .ext
            .get_or_default::<Windows>()
            .0
            .entry(hwnd)
            .or_default();
        window.client = client;
        window.extent = extent;
        window.outer = outer;
        window.origin = (client[0], client[1]);
        return ServiceOutcome::Return(0);
    }
    let window = env
        .ext
        .get_or_default::<Windows>()
        .0
        .entry(hwnd)
        .or_default();
    window.client = client;
    window.extent = extent;
    window.outer = outer;
    let repaint = window.surface != 0
        && surface != 0
        && window.surface != surface
        && flags & SWP_NOREDRAW == 0;
    window.surface = surface;
    let undo_size = window.undo_size && !window.covers_screen();
    if flags & SWP_SHOWWINDOW != 0 {
        window.visible = true;
    }
    if flags & SWP_HIDEWINDOW != 0 {
        window.visible = false;
        project::hidden(env.ext, hwnd);
    }
    if undo_size {
        input::schedule(
            env.ext,
            hwnd,
            Box::new(move |env, done| undo_guest_size(env, hwnd, done)),
        );
    }
    let base = guest::module_named(env, "user32.dll");
    let target = |name| base.and_then(|base| guest::export_at(env, base, name));
    let (Some(origin), Some(parent), Some(long)) = (
        target("ClientToScreen"),
        target("GetAncestor"),
        target("GetWindowLongW"),
    ) else {
        return ServiceOutcome::Fail("user driver: missing window geometry exports".into());
    };
    let scratch = match guest::slot(env) {
        Ok(value) => value,
        Err(error) => return ServiceOutcome::Fail(error),
    };
    if let Err(error) = guest::write_words(env, scratch.into(), &[0, 0]) {
        return ServiceOutcome::Fail(error);
    }
    guest::call(env, origin, [hwnd, scratch], move |env, _| {
        let point = (
            guest::read_u32(env, scratch.into()).unwrap_or(0) as i32,
            guest::read_u32(env, u64::from(scratch) + 4).unwrap_or(0) as i32,
        );
        guest::free_slot(env, scratch);
        guest::call(env, parent, [hwnd, 1], move |env, result| {
            let parent = result.value();
            let parent = if is_desktop(env, parent) { 0 } else { parent };
            let window = env.ext.get_mut::<Windows>().0.get_mut(&hwnd).unwrap();
            window.origin = point;
            window.parent = parent;
            let shown = move |env: &mut ServiceEnv<'_>| {
                if flags & SWP_SHOWWINDOW != 0 {
                    project::shown(env, hwnd)
                } else {
                    ServiceOutcome::Return(0)
                }
            };
            env.ext
                .get_or_default::<Order>()
                .place(hwnd, insert_after, flags);
            if parent != 0 && !surface::needs_compose(env.ext, hwnd) {
                return shown(env);
            }
            guest::call(env, long, [hwnd, GWL_STYLE], move |env, style| {
                if let Some(window) = env.ext.get_mut::<Windows>().0.get_mut(&hwnd) {
                    window.style = style.value();
                    if flags & (SWP_SHOWWINDOW | SWP_HIDEWINDOW) == 0 {
                        window.visible = window.style & WS_VISIBLE != 0;
                    }
                }
                project::close_when_ready(env.ext);
                if let Err(error) = surface::compose(env, None) {
                    return ServiceOutcome::Fail(error);
                }
                // Win32u preserves overlapping pixels, which can include an
                // obsolete child window. Ask the guest to repaint the surface.
                if repaint {
                    return match guest::win32u(env, "NtUserRedrawWindow") {
                        Ok(redraw) => guest::call(
                            env,
                            redraw,
                            [hwnd, 0, 0, RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN],
                            move |env, _| shown(env),
                        ),
                        Err(error) => ServiceOutcome::Fail(error),
                    };
                }
                shown(env)
            })
        })
    })
}

/// Client origin and inherited visibility from the driver's window reports.
pub fn client_geometry(ext: &adv_machine::Ext, hwnd: u32) -> Option<((i32, i32), bool)> {
    let window = window(ext, hwnd)?;
    if window.parent == 0 {
        return Some((window.origin, window.visible));
    }
    let (origin, visible) = client_geometry(ext, window.parent)?;
    Some((
        (origin.0 + window.client[0], origin.1 + window.client[1]),
        visible && window.visible,
    ))
}
/// Post a host service notification through the window owner's Wine queue.
pub fn post_message(ext: &mut adv_machine::Ext, args: [u32; 4]) {
    input::schedule(
        ext,
        args[0],
        Box::new(move |env, done| match user32(env, "PostMessageW") {
            Some(target) => guest::call(env, target, args, move |env, _| done(env)),
            None => ServiceOutcome::Fail("user32: missing PostMessageW".into()),
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::JitCpu;
    use adv_cpu::backend::{Guest, Reg};
    use adv_machine::Clock;
    use adv_machine::layout::PARK_ADDR;

    // spec: WINE-GFX-3, WINE-GFX-5
    #[test]
    fn desktop_position_change_records_geometry_without_showing_or_ordering_it() {
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        let (desktop, rects) = (0x10010, 0x410000);
        m.cpu.map(rects, PAGE, Prot::RW).unwrap();
        m.ext.insert(Desktop(desktop));
        let outer = [0, 0, 2560, 1440];
        let client = [0, 0, 2560, 1440];
        let extent = [0, 0, 2560, 1440];
        for (base, rect) in [(0, outer), (CLIENT_RECT, client), (VISIBLE_RECT, extent)] {
            for (index, side) in rect.into_iter().enumerate() {
                m.cpu
                    .write_u32(rects + base + index as u32 * 4, side as u32)
                    .unwrap();
            }
        }
        // Win32u passes WindowPosChanged(hwnd, insert_after, owner, flags, rects, surface).
        let sp = 0x410800;
        for (index, value) in [0, desktop, 0, 0, SWP_SHOWWINDOW, rects, 0]
            .into_iter()
            .enumerate()
        {
            m.cpu.write_u32(sp + index as u32 * 4, value).unwrap();
        }
        m.cpu.set_reg(Reg::Esp, sp);
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        assert!(matches!(
            crate::run_service(&mut env, 6, position_changed),
            Outcome::Return(0)
        ));
        let recorded = window(&m.ext, desktop).expect("desktop window should be recorded");
        assert_eq!(recorded.outer, outer);
        assert_eq!(recorded.client, client);
        assert_eq!(recorded.extent, extent);
        assert_eq!(recorded.origin, (0, 0));
        assert!(!recorded.visible);
        assert_eq!(client_geometry(&m.ext, desktop), Some(((0, 0), false)));
        assert!(m.ext.try_get::<Order>().is_none());
    }

    // spec: WINE-GFX-5
    #[test]
    fn threads_that_start_the_desktop_together_each_continue() {
        let mut m = Machine::new(
            JitCpu::new(PARK_ADDR, false).unwrap(),
            Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        let mut env = Env {
            context: m.sys.current,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        // The service calls the guest, waits for the thread, then returns.
        let start = |id: u32| {
            let wait = Outcome::Block {
                wait: adv_machine::Wait::Until(0),
                allow_time_skip: false,
                then: Box::new(|_, _| Outcome::Return(DESKTOP_STARTED)),
            };
            let call = Outcome::Call {
                target: 0x1000,
                args: vec![],
                then: Box::new(move |_, _| wait),
                stack: None,
                unwindable: false,
            };
            after_desktop(call, Box::new(move |_| Outcome::Return(id)))
        };
        let mut advance = |outcome| match outcome {
            Outcome::Call { then, .. } | Outcome::Block { then, .. } => {
                then(&mut env, adv_machine::Resume::Returned(0))
            }
            Outcome::Defer { then } => then(&mut env),
            other => other,
        };
        let mut calls = [1, 2].map(start);
        for _ in 0..3 {
            calls = calls.map(&mut advance);
        }
        assert!(matches!(calls, [Outcome::Return(1), Outcome::Return(2)]));

        // A start that fails does not continue.
        let failed = after_desktop(
            Outcome::Return(5),
            Box::new(|_| unreachable!("the desktop did not start")),
        );
        assert!(matches!(failed, Outcome::Return(5)));
    }
}
