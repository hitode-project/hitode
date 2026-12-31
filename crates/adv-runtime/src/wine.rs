//! Assembly of the graphics fronts on the Wine userland. Wine's loader maps
//! their PE images over the process surface store. DirectDraw, Direct3D 9,
//! and DXGI surfaces use memory DCs that Wine's GDI draws into.
//!
//! A surface's DC comes from `D3DKMTCreateDCFromMemory` over the surface's
//! own pixels. Win32 fronts import GDI through their IAT. Win64 fronts call
//! the guest's GDI exports. Window geometry comes from the user driver in `adv_drv`.
use std::collections::HashMap;
use std::path::Path;

use adv_abi::Registry;
use adv_abi::dll::{Export, Import, ModuleImage};
use adv_cpu::backend::{Backend, GuestExt};
use adv_device::surface::PixelFormat;
use adv_drv::{free_slot, slot, write_words};
use adv_dx::interop::{DcCreated, DcFinished, DcSurface, MemoryDc};
use adv_machine::{Env, Machine, Outcome};
use adv_pe::{ImportModule, ImportName};

#[cfg(feature = "gpu")]
use crate::graphics::{Snapshot, Surfaces};
use crate::graphics::{guest_memory, install_store};

pub use adv_drv::codec::vorbisfile;
pub use video::media_diagnostics;

mod bcrypt;
mod class;
mod dc64;
mod dmsynth;
mod fonts;
#[cfg(any(target_vendor = "apple", target_os = "android"))]
mod musica;
#[cfg(any(target_vendor = "apple", target_os = "android"))]
pub mod session;
/// Codec library acceleration on the image-mapping path.
#[cfg(any(target_vendor = "apple", target_os = "android"))]
pub use adv_drv::codec;
pub use adv_machine::text_records;
pub use adv_nt::profile;
mod sound;
mod version;
mod video;
pub mod winmm;
mod xaudio2;

/// The display driver to name in the process's startup parameters.
pub const GRAPHICS_DRIVER: &str = adv_drv::user::MODULE;

/// The fronts' images, by the index their memory DCs are bound to.
const IMAGES: [&str; 6] = [
    "ddraw.dll",
    "d3d9.dll",
    "dxgi.dll",
    "d3d11.dll",
    "d3d10core.dll",
    "d3d10_1core.dll",
];
const DDRAW: usize = 0;
#[cfg(feature = "gpu")]
const D3D9: usize = 1;
#[cfg(feature = "gpu")]
const DXGI: usize = 2;
#[cfg(feature = "gpu")]
const D3D11: usize = 3;
const GDI32: &str = "gdi32.dll";
const DDRAW_EXPORTS: [&str; 8] = [
    "DirectDrawCreate",
    "DirectDrawCreateClipper",
    "DirectDrawCreateEx",
    "DirectDrawEnumerateA",
    "DirectDrawEnumerateExA",
    "DirectDrawEnumerateExW",
    "DirectDrawEnumerateW",
    "GetSurfaceFromDC",
];
#[cfg(feature = "gpu")]
const D3D9_EXPORTS: [&str; 3] = ["Direct3DCreate9", "Direct3DCreate9Ex", "DebugSetMute"];
/// Direct3D 8 is a dialect of the Direct3D 9 front, which owns its objects
/// and their device contexts, so its image only exports the factory.
#[cfg(feature = "gpu")]
const D3D8_EXPORTS: [&str; 1] = ["Direct3DCreate8"];
const GDI_IMPORTS: [&str; 4] = [
    "CreateCompatibleDC",
    "D3DKMTCreateDCFromMemory",
    "D3DKMTDestroyDCFromMemory",
    "GdiFlush",
];
/// `D3DKMT_CREATEDCFROMMEMORY` (i386): pMemory, Format, Width, Height,
/// Pitch, hDeviceDc, pColorTable, then the hDc and hBitmap it returns.
const CREATE_DESC: u32 = 36;
const CREATED_DC: u32 = 28;
const CREATED_BITMAP: u32 = 32;

pub fn register(registry: &mut Registry) {
    adv_dx::ddraw::register(registry);
    #[cfg(feature = "gpu")]
    adv_dx::ddraw::d3d::register(registry);
    bcrypt::register(registry);
    class::register(registry);
    dmsynth::register(registry);
    sound::register(registry);
    version::register(registry);
    video::register(registry);
    winmm::register(registry);
    xaudio2::register(registry);
    #[cfg(feature = "gpu")]
    {
        adv_dx::d3d9::register(registry);
        adv_dx::dxgi::register(registry);
        adv_dx::d3d11::register_children(registry);
    }
    adv_drv::register(registry);
}

/// Install the surface store, the graphics fronts and the user driver, and
/// put their images on drive C: at `drive`, in place of Wine's. Call before
/// the process starts with [`GRAPHICS_DRIVER`].
pub fn install<B: Backend>(
    machine: &mut Machine<B>,
    drive: &Path,
    width: u32,
    height: u32,
) -> Result<(), String> {
    install_store(machine, width, height)?;
    machine.sys.context_wait = Some(flush_on_wait);
    adv_dx::ddraw::install(
        machine,
        adv_dx::ddraw::Provider {
            dc: memory_dc::<DDRAW>(),
            memory: guest_memory,
            window: |ext, objects, hwnd| {
                let hwnd = if hwnd == 0 {
                    adv_drv::user::input::presented_window(ext)?
                } else {
                    hwnd
                };
                geometry(ext, objects, hwnd)
            },
            completed: frame_completed,
            submitted: |ext, hwnd, surface, shared| {
                if shared {
                    adv_drv::user::input::shared_front_frame(ext, hwnd, surface);
                } else {
                    adv_drv::user::input::front_frame(ext, hwnd, surface);
                }
            },
            released: adv_drv::user::input::front_released,
            vsync: |ext| {
                ext.try_get::<std::sync::Arc<adv_sync::vsync::Vsync>>()
                    .and_then(|vsync| vsync.phase(std::time::Instant::now()))
            },
        },
    )?;
    machine
        .ext
        .get_mut::<adv_dx::ddraw::front::State>()
        .set_window_rect_provider(adv_drv::user::set_window_rect);
    #[cfg(feature = "gpu")]
    {
        adv_dx::ddraw::d3d::install(machine)?;
        machine
            .ext
            .get_mut::<adv_dx::ddraw::front::State>()
            .set_activation_provider(|ext, hwnd| {
                (adv_drv::user::input::presented_window(ext) == Some(hwnd))
                    .then(|| !adv_drv::user::project::minimized(ext))
            });
    }
    bcrypt::install(machine)?;
    class::install(machine)?;
    let ddraw: Vec<_> = DDRAW_EXPORTS.into_iter().chain(class::EXPORTS).collect();
    install_image(machine, drive, DDRAW, &ddraw)?;
    let heap = machine
        .ext
        .get_or_default::<adv_os::Heaps>()
        .create(&mut machine.cpu, &mut machine.sys.vm)
        .map_err(|e| e.to_string())?;
    machine.ext.insert(Heap(heap));
    sound::install(machine, drive, allocator())?;
    dmsynth::install(machine, drive, allocator())?;
    version::install(machine, drive)?;
    video::install(machine, drive)?;
    winmm::install(machine, drive)?;
    xaudio2::install(machine, drive)?;
    #[cfg(feature = "gpu")]
    {
        adv_dx::d3d9::install(machine, d3d9_provider())?;
        machine.ext.insert(adv_nt::native::VideoProcessor(
            adv_dx::d3d9::video_process_blt,
        ));
        install_image(machine, drive, D3D9, &D3D9_EXPORTS)?;
        install_module(machine, drive, "d3d8.dll", &D3D8_EXPORTS, &[])?;
        install_modern_graphics(machine, drive)?;
    }
    let provider = adv_drv::Provider {
        completed: crate::graphics::frame_completed_service,
    };
    adv_drv::media::install(machine)?;
    adv_drv::install(machine, drive, provider)?;
    let (store, user) = machine
        .ext
        .get2_installed_mut::<adv_device::surface::SurfaceStore, adv_nt::native::UserServices>();
    user.set_frame_flush(store.flush_pending());
    Ok(())
}

#[cfg(feature = "gpu")]
fn install_modern_graphics<B: Backend>(
    machine: &mut Machine<B>,
    drive: &Path,
) -> Result<(), String> {
    adv_dx::dxgi::install(
        machine,
        adv_dx::dxgi::Provider {
            adapter: Default::default(),
            display: adv_dx::dxgi::shared_display,
            window_exists: |ext, _, hwnd| adv_drv::user::window(ext, hwnd).is_some(),
            next_vblank: |ext| {
                let vsync = ext.try_get::<std::sync::Arc<adv_sync::vsync::Vsync>>()?;
                let (phase, period) = vsync.phase(std::time::Instant::now())?;
                Some(period - phase)
            },
            devices: None,
        },
    )?;
    adv_dx::d3d11::install_children(machine)?;
    adv_dx::d3d11::configure_swap_chains(
        machine,
        adv_nt::kuser::BUILD_NUMBER,
        |ext, _, hwnd| {
            let window = adv_drv::user::window(ext, hwnd)?;
            let [left, top, right, bottom] = window.client;
            Some(adv_dx::dxgi::swap::Window {
                client: [(right - left).max(0) as u32, (bottom - top).max(0) as u32],
                minimized: window.minimized(),
            })
        },
        |env, hwnd, mode, then| {
            adv_drv::user::resize_client(env, hwnd, [mode.Width, mode.Height], then)
        },
        Some(|env, hwnd, serial| {
            if let Some(id) = env.ext.get::<Surfaces<Snapshot>>().base_source() {
                adv_drv::user::input::front_frame(env.ext, hwnd, id);
            }
            frame_completed(env, serial)
        }),
    );
    adv_dx::d3d11::configure_surface_dc(machine, memory_dc::<D3D11>());
    adv_dx::d3d11::configure_event_signal(machine, |env, event| {
        matches!(
            adv_nt::sync::set_event(env, &[event.into(), 0]),
            Outcome::Return(0)
        )
    });
    static EXPORTS: std::sync::OnceLock<Vec<Vec<(String, u16)>>> = std::sync::OnceLock::new();
    let exports = EXPORTS.get_or_init(|| {
        let mut registry = Registry::default();
        adv_dx::dxgi::register(&mut registry);
        adv_dx::d3d11::register_children(&mut registry);
        IMAGES[DXGI..]
            .iter()
            .map(|module| graphics_exports(&registry, module))
            .collect()
    });
    for (index, (&module, exports)) in IMAGES[DXGI..].iter().zip(exports).enumerate() {
        let exports: Vec<_> = exports
            .iter()
            .map(|(name, ordinal)| Export {
                name,
                ordinal: *ordinal,
            })
            .collect();
        let imports = if DXGI + index == D3D11 {
            vec![gdi_imports()]
        } else {
            Vec::new()
        };
        let built = ModuleImage::build(machine, module, &exports, &imports)?;
        adv_unix::builtin::install(drive, &built).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(feature = "gpu")]
fn graphics_exports(registry: &Registry, module: &str) -> Vec<(String, u16)> {
    let names: Vec<_> = registry
        .exports(module)
        .into_iter()
        .filter(|name| registry.is_implemented(module, name))
        .collect();
    let ordinals: HashMap<_, _> = adv_abi::ordinals::exports(module)
        .map(|(ordinal, name)| (name, ordinal))
        .collect();
    let mut named_ordinals = (ordinals.values().copied().max().unwrap_or(0) + 1)..;
    names
        .into_iter()
        .map(|name| {
            let ordinal = ordinals
                .get(name.as_str())
                .copied()
                .unwrap_or_else(|| named_ordinals.next().unwrap());
            (name, ordinal)
        })
        .collect()
}

/// A thread that waits has ended its frame: publish the software frame it
/// drew, as the built-in stack's GDI does. With presentation deferred to a
/// UI, nothing else publishes it while the guest idles.
fn flush_on_wait(env: &mut Env<'_>) -> Option<Outcome> {
    if let Some(outcome) = adv_drv::user::flush_on_wait(env) {
        return Some(outcome);
    }
    let memory = guest_memory(env.cpu);
    let store = env.ext.try_get_mut::<adv_device::surface::SurfaceStore>()?;
    match store.flush_context(env.context, &memory, adv_device::surface::FlushReason::Wait) {
        Ok(true) => {
            env.sys.poll_work();
            let serial = store.stats.presentations;
            frame_completed(env, serial)
        }
        Ok(false) => None,
        Err(error) => Some(Outcome::Fail(error)),
    }
}

fn frame_completed(env: &mut Env<'_>, serial: u64) -> Option<Outcome> {
    adv_drv::user::input::presented(env.ext);
    crate::graphics::frame_completed(env, serial)
}

/// The geometry DirectDraw sees for `hwnd`: its client area, as the user
/// driver last heard of it.
fn geometry(
    ext: &adv_machine::Ext,
    _: &adv_machine::Objects,
    hwnd: u32,
) -> Option<adv_dx::ddraw::WindowGeometry> {
    let [left, top, right, bottom] = adv_drv::user::window(ext, hwnd)?.client;
    let (width, height) = (right.checked_sub(left)?, bottom.checked_sub(top)?);
    let (origin, _) = adv_drv::user::client_geometry(ext, hwnd)?;
    (width > 0 && height > 0).then_some(adv_dx::ddraw::WindowGeometry {
        hwnd,
        width: width as u32,
        height: height as u32,
        origin,
    })
}

/// Build the image of front `image`, which imports GDI for its memory DCs.
fn install_image<B: Backend>(
    machine: &mut Machine<B>,
    drive: &Path,
    image: usize,
    names: &[&str],
) -> Result<(), String> {
    install_module(machine, drive, IMAGES[image], names, &[gdi_imports()])
}
fn install_module<B: Backend>(
    machine: &mut Machine<B>,
    drive: &Path,
    module: &str,
    names: &[&str],
    imports: &[ImportModule],
) -> Result<(), String> {
    let exports: Vec<_> = names
        .iter()
        .zip(1..)
        .map(|(&name, ordinal)| Export { name, ordinal })
        .collect();
    let built = ModuleImage::build(machine, module, &exports, imports)?;
    adv_unix::builtin::install(drive, &built).map_err(|e| e.to_string())?;
    Ok(())
}

fn gdi_imports() -> ImportModule {
    ImportModule {
        dll: GDI32.into(),
        imports: GDI_IMPORTS
            .into_iter()
            .map(|name| adv_pe::Import {
                name: ImportName::Name {
                    hint: 0,
                    name: name.into(),
                },
                iat_rva: 0,
            })
            .collect(),
    }
}

/// The heap of guest storage that the old stack's fronts allocate.
struct Heap(u32);

/// Large-block threshold matching `adv_os::heap::LARGE`.
const LARGE_POOL_MIN: u32 = 0x8_0000;
const LARGE_POOL_BYTES: usize = 32 * 1024 * 1024;
const LARGE_POOL_COUNT: usize = 16;

/// Bounded host-only pool of freed large blocks on [`Heap`] so texture churn
/// avoids unmapping and remapping guest VM pages every frame.
#[derive(Default)]
struct LargePool {
    live: HashMap<u32, u32>,
    free: Vec<(u32, u32)>,
    free_bytes: usize,
}

fn zero_guest(cpu: &mut dyn adv_cpu::backend::Guest, addr: u32, len: u32) -> bool {
    if len == 0 {
        return true;
    }
    if let Some(bytes) = cpu.writable_bytes(addr, len as usize) {
        bytes.fill(0);
        return true;
    }
    let zeros = [0u8; 4096];
    let mut offset = 0;
    while offset < len {
        let chunk = (len - offset).min(zeros.len() as u32);
        if cpu.write(addr + offset, &zeros[..chunk as usize]).is_err() {
            return false;
        }
        offset += chunk;
    }
    true
}

/// Allocation from [`Heap`], as the fronts' Win32 heap.
fn allocator() -> adv_dx::interop::GuestAllocator {
    adv_dx::interop::GuestAllocator {
        allocate: |env, length| {
            let heap = env.ext.get::<Heap>().0;
            if length >= LARGE_POOL_MIN {
                let max_cap = length.saturating_add(length / 4).max(length + 0x1_0000);
                let pool = env.ext.get_or_default::<LargePool>();
                if let Some((index, _)) = pool
                    .free
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, cap))| *cap >= length && *cap <= max_cap)
                    .min_by_key(|(_, (_, cap))| *cap)
                {
                    let (addr, cap) = pool.free.remove(index);
                    pool.free_bytes -= cap as usize;
                    if zero_guest(env.cpu, addr, length) {
                        pool.live.insert(addr, cap);
                        return Some(addr);
                    }
                    let heaps = env.ext.get_mut::<adv_os::Heaps>();
                    heaps.free(env.cpu, &mut env.sys.vm, heap, addr);
                }
            }
            let heaps = env.ext.get_mut::<adv_os::Heaps>();
            let addr = heaps.alloc(env.cpu, &mut env.sys.vm, heap, length, true)?;
            if length >= LARGE_POOL_MIN {
                env.ext
                    .get_or_default::<LargePool>()
                    .live
                    .insert(addr, length);
            }
            Some(addr)
        },
        free: |env, pointer| {
            let heap = env.ext.get::<Heap>().0;
            if let Some(cap) = env.ext.get_or_default::<LargePool>().live.remove(&pointer) {
                let mut evicted = Vec::new();
                {
                    let pool = env.ext.get_mut::<LargePool>();
                    if cap as usize <= LARGE_POOL_BYTES {
                        while (pool.free.len() >= LARGE_POOL_COUNT
                            || pool.free_bytes + cap as usize > LARGE_POOL_BYTES)
                            && !pool.free.is_empty()
                        {
                            let (old_addr, old_cap) = pool.free.remove(0);
                            pool.free_bytes -= old_cap as usize;
                            evicted.push(old_addr);
                        }
                        pool.free.push((pointer, cap));
                        pool.free_bytes += cap as usize;
                    } else {
                        evicted.push(pointer);
                    }
                }
                if !evicted.is_empty() {
                    let heaps = env.ext.get_mut::<adv_os::Heaps>();
                    for addr in evicted {
                        heaps.free(env.cpu, &mut env.sys.vm, heap, addr);
                    }
                }
                return;
            }
            let heaps = env.ext.get_mut::<adv_os::Heaps>();
            heaps.free(env.cpu, &mut env.sys.vm, heap, pointer);
        },
    }
}

/// The Direct3D 9 front's assembly, with what it takes from USER and the heap
/// answered on the Wine userland.
#[cfg(feature = "gpu")]
fn d3d9_provider() -> adv_dx::d3d9::SurfaceProvider {
    adv_dx::d3d9::SurfaceProvider {
        allocator: allocator(),
        dc: memory_dc::<D3D9>(),
        mode_changed: d3d9_window_mode,
        device_released: |env, device| {
            leave_exclusive(env.ext, device);
        },
        display: |_| {
            let (width, height) = adv_drv::user::DESKTOP;
            (width, height, 60)
        },
        // win32u numbers monitors from 1, and the driver reports one.
        monitor: 1,
        window: |ext, objects, hwnd, windowed_reset| {
            use adv_nt::dispatch::amd64::win32k;
            if ext
                .try_get::<win32k::Desktop>()
                .is_some_and(|desktop| desktop.0 == hwnd)
            {
                return Some(ext.get::<win32k::Display>().size);
            }
            if let Some(saved) = windowed_reset
                .and_then(|owner| ext.try_get::<D3d9Fullscreen>()?.0.get(&owner))
                .filter(|saved| saved.hwnd == hwnd && saved.needs_restore(ext))
            {
                let [left, top, right, bottom] = saved.windowed.client;
                return Some(((right - left) as u32, (bottom - top) as u32));
            }
            let window = adv_drv::user::window(ext, hwnd)?;
            if windowed_reset.is_none() && window.exclusive().is_some() {
                return window.exclusive();
            }
            Some(
                geometry(ext, objects, hwnd).map_or((0, 0), |window| (window.width, window.height)),
            )
        },
        visible: |ext, _, hwnd, surface| {
            if surface.is_some() && ext.get::<Surfaces<Snapshot>>().base_source() == surface {
                return Some(true);
            }
            adv_drv::user::window(ext, hwnd).map(|window| window.visible && !window.minimized())
        },
        completed: frame_completed,
        fast_forward: |_| false,
        guest_frame_wait: winmm::frame_timer::take,
        insert: |ext, target| ext.get_mut::<Surfaces<Snapshot>>().insert_native(target),
        target: |ext, id| ext.get::<Surfaces<Snapshot>>().native_target(id),
        cpu_access: |ext, id, rect| ext.get::<Surfaces<Snapshot>>().cpu_readback(id, rect),
        gpu_access: |env, id, rect, access| {
            let store = env.ext.get_mut::<Surfaces<Snapshot>>();
            let mut target = store.native_target(id)?;
            let rect = rect.unwrap_or_else(|| store[id].rect());
            target.image = store
                .gpu_access(id, rect, access, &guest_memory(env.cpu))
                .ok()?;
            Some(target)
        },
        remove: |ext, _, id| {
            adv_drv::user::input::front_released(ext, id);
            if ext.get_mut::<Surfaces<Snapshot>>().delete(id) {
                Ok(())
            } else {
                Err("D3D9 surface identity no longer exists".into())
            }
        },
        replace: |ext, id, target| {
            ext.get_mut::<Surfaces<Snapshot>>()
                .replace_native(id, target)?;
            adv_drv::user::input::front_released(ext, id);
            Ok(())
        },

        present: native_present,

        present_copy: native_present,
        front_image: |ext, id| ext.get_mut::<Surfaces<Snapshot>>().front_image(id),

        repeat: |ext, id| ext.get_mut::<Surfaces<Snapshot>>().repeat_native_frame(id),
        presentation_serial: |ext, hwnd, front| {
            let surfaces = ext.get::<Surfaces<Snapshot>>();
            let serial = surfaces.output_serial()?;
            (surfaces.base_source() == Some(front)
                && adv_drv::user::input::presented_window(ext) == Some(hwnd)
                && adv_drv::user::is_base_window(ext, hwnd, front))
            .then_some(serial)
        },
        vsync: |ext| {
            ext.try_get::<std::sync::Arc<adv_sync::vsync::Vsync>>()
                .and_then(|vsync| vsync.phase(std::time::Instant::now()))
        },
    }
}

#[cfg(feature = "gpu")]
#[derive(Default)]
struct D3d9Fullscreen(HashMap<u32, FullscreenWindow>);

#[cfg(feature = "gpu")]
#[derive(Clone, Copy)]
struct FullscreenWindow {
    hwnd: u32,
    windowed: adv_drv::user::Window,
}

#[cfg(feature = "gpu")]
impl FullscreenWindow {
    fn needs_restore(self, ext: &adv_machine::Ext) -> bool {
        // Keep any geometry the guest has already set for the window.
        adv_drv::user::window(ext, self.hwnd).is_some_and(|window| window.covers_screen())
    }
}

/// End `device`'s exclusive mode, unless another device holds its window.
#[cfg(feature = "gpu")]
fn leave_exclusive(ext: &mut adv_machine::Ext, device: u32) {
    let windows = &mut ext.get_or_default::<D3d9Fullscreen>().0;
    if let Some(saved) = windows.remove(&device)
        && !windows.values().any(|other| other.hwnd == saved.hwnd)
    {
        adv_drv::user::leave_exclusive(ext, saved.hwnd);
    }
}

#[cfg(feature = "gpu")]
fn d3d9_window_mode(
    env: &mut Env<'_>,
    device: u32,
    focus: u32,
    parameters: adv_abi::types::D3DPRESENT_PARAMETERS,
) -> Outcome {
    let hwnd = parameters.hDeviceWindow;
    let windowed = parameters.Windowed != 0;
    let saved = env.ext.get_or_default::<D3d9Fullscreen>().0.get(&device);
    let previous = saved.copied();
    let restore =
        previous.filter(|saved| (windowed || saved.hwnd != hwnd) && saved.needs_restore(env.ext));
    leave_exclusive(env.ext, device);
    let enter = move |env: &mut Env<'_>, _| {
        if windowed {
            return Outcome::Return(0);
        }
        let Some(window) = adv_drv::user::window(env.ext, hwnd) else {
            return Outcome::Return(0);
        };
        let kept = previous.filter(|saved| saved.hwnd == hwnd);
        let windowed = kept.map_or(window, |saved| saved.windowed);
        env.ext
            .get_mut::<D3d9Fullscreen>()
            .0
            .insert(device, FullscreenWindow { hwnd, windowed });
        let size = (parameters.BackBufferWidth, parameters.BackBufferHeight);
        let covered: adv_machine::Continuation = Box::new(move |env, _| {
            if kept.is_some() {
                return Outcome::Return(0);
            }
            let focus = if focus == 0 { hwnd } else { focus };
            adv_drv::user::show_exclusive(env, hwnd, focus, Box::new(|_, _| Outcome::Return(0)))
        });
        adv_drv::user::enter_exclusive(env, hwnd, size, covered)
    };
    if let Some(saved) = restore {
        adv_drv::user::set_window_rect(env, saved.hwnd, saved.windowed.outer, Box::new(enter))
    } else {
        enter(env, adv_machine::Resume::Returned(0))
    }
}

#[cfg(feature = "gpu")]
fn native_present(
    env: &mut Env<'_>,
    hwnd: u32,
    id: u32,
    damage: Option<adv_device::surface::Region>,
    gpu: &mut adv_device::gpu::Gpu,
) -> Result<u64, adv_device::gpu::Error> {
    let size = {
        let surfaces = env.ext.get::<Surfaces<Snapshot>>();
        let surface = &surfaces[id];
        (surface.width, surface.height)
    };
    let caller = adv_dx::win64::caller_memory(env.ext);
    if adv_drv::user::is_base_window(env.ext, hwnd, id) {
        if let Some(caller) = caller {
            let mut hybrid = CallerHybridMemory {
                low: guest_memory(env.cpu),
                high: caller,
            };
            adv_drv::user::prepare_base_with(env.ext, &mut hybrid, hwnd)
                .map_err(adv_device::gpu::Error::Invalid)?;
        } else {
            adv_drv::user::prepare_base(env, hwnd).map_err(adv_device::gpu::Error::Invalid)?;
        }
        let surfaces = env.ext.get_mut::<Surfaces<Snapshot>>();
        surfaces
            .present_native(id, damage, gpu)
            .map_err(adv_device::gpu::Error::Invalid)?;
        let serial = surfaces.stats.presentations;
        adv_drv::user::input::scaled_front_frame(env.ext, hwnd, id, size);
        Ok(serial)
    } else {
        env.ext
            .get_mut::<Surfaces<Snapshot>>()
            .snapshot_plane(id)
            .map_err(adv_device::gpu::Error::Invalid)?;
        if let Some(caller) = caller {
            let mut hybrid = CallerHybridMemory {
                low: guest_memory(env.cpu),
                high: caller,
            };
            adv_drv::user::present_plane_with(
                env.ext,
                env.context,
                &mut hybrid,
                hwnd,
                id,
                Some(size),
                false,
            )
            .map_err(adv_device::gpu::Error::Invalid)
        } else {
            adv_drv::user::present_plane(env, hwnd, id, Some(size), false)
                .map_err(adv_device::gpu::Error::Invalid)
        }
    }
}

/// Temporary hybrid [`SurfaceMemory`] while unmigrated `adv-dx` fronts still
/// keep software surfaces in `Session64::services.cpu` (< 4 GiB) alongside
/// Win64 GDI window surfaces in `SparseMemory` (>= 4 GiB).
pub(crate) fn with_win64_pixels<R>(
    vm: &mut adv_machine::amd64::SparseMemory,
    cpu: &mut (dyn adv_cpu::backend::Guest + '_),
    run: impl FnOnce(&mut dyn adv_device::surface::SurfaceMemory) -> R,
) -> R {
    struct Win64Hybrid<'a> {
        low: adv_device::surface::MemoryView<'a, dyn adv_cpu::backend::Guest + 'a>,
        high: adv_device::surface::WideMemoryView<'a, adv_machine::amd64::SparseMemory>,
    }
    impl adv_device::surface::SurfaceMemory for Win64Hybrid<'_> {
        fn read(&self, addr: u32, len: usize) -> Result<std::borrow::Cow<'_, [u8]>, String> {
            self.low.read(addr, len)
        }
        fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
            self.low.write(addr, data)
        }
        fn writable(&self, addr: u32, len: usize) -> Result<(), String> {
            self.low.writable(addr, len)
        }
        fn copy(&mut self, src: u32, dst: u32, len: usize) -> Result<(), String> {
            self.low.copy(src, dst, len)
        }
        fn read_wide(&self, addr: u64, len: usize) -> Result<std::borrow::Cow<'_, [u8]>, String> {
            if let Ok(addr32) = u32::try_from(addr) {
                return self.low.read(addr32, len);
            }
            self.high.read_wide(addr, len)
        }
        fn write_wide(&mut self, addr: u64, data: &[u8]) -> Result<(), String> {
            if let Ok(addr32) = u32::try_from(addr) {
                return self.low.write(addr32, data);
            }
            self.high.write_wide(addr, data)
        }
        fn writable_wide(&self, addr: u64, len: usize) -> Result<(), String> {
            if let Ok(addr32) = u32::try_from(addr) {
                return self.low.writable(addr32, len);
            }
            self.high.writable_wide(addr, len)
        }
        fn copy_wide(&mut self, src: u64, dst: u64, len: usize) -> Result<(), String> {
            if let (Ok(s), Ok(d)) = (u32::try_from(src), u32::try_from(dst)) {
                return self.low.copy(s, d, len);
            }
            let bytes = self.read_wide(src, len)?.into_owned();
            self.write_wide(dst, &bytes)
        }
    }
    let mut hybrid = Win64Hybrid {
        low: guest_memory(cpu),
        high: adv_drv::sparse_surface_memory(vm),
    };
    run(&mut hybrid)
}

#[cfg(feature = "gpu")]
struct CallerHybridMemory<'a> {
    low: adv_device::surface::MemoryView<'a, dyn adv_cpu::backend::Guest + 'a>,
    high: adv_dx::win64::CallerMemory,
}

#[cfg(feature = "gpu")]
impl adv_device::surface::SurfaceMemory for CallerHybridMemory<'_> {
    fn read(&self, addr: u32, len: usize) -> Result<std::borrow::Cow<'_, [u8]>, String> {
        self.low.read(addr, len)
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        self.low.write(addr, data)
    }
    fn writable(&self, addr: u32, len: usize) -> Result<(), String> {
        self.low.writable(addr, len)
    }
    fn copy(&mut self, src: u32, dst: u32, len: usize) -> Result<(), String> {
        self.low.copy(src, dst, len)
    }
    fn read_wide(&self, addr: u64, len: usize) -> Result<std::borrow::Cow<'_, [u8]>, String> {
        if let Ok(addr32) = u32::try_from(addr) {
            return self.low.read(addr32, len);
        }
        let mut bytes = vec![0; len];
        self.high
            .borrow()
            .read(addr, &mut bytes)
            .map_err(|e| format!("window pixels: {e:?}"))?;
        Ok(bytes.into())
    }
    fn write_wide(&mut self, addr: u64, data: &[u8]) -> Result<(), String> {
        if let Ok(addr32) = u32::try_from(addr) {
            return self.low.write(addr32, data);
        }
        self.high
            .borrow_mut()
            .write(addr, data)
            .map_err(|e| format!("window pixels: {e:?}"))
    }
    fn writable_wide(&self, addr: u64, len: usize) -> Result<(), String> {
        if let Ok(addr32) = u32::try_from(addr) {
            return self.low.writable(addr32, len);
        }
        if self
            .high
            .borrow()
            .accessible(addr, len, adv_cpu::backend::Prot::WRITE)
        {
            Ok(())
        } else {
            Err(format!("window pixels not writable at {addr:#x} (+{len})"))
        }
    }
    fn copy_wide(&mut self, src: u64, dst: u64, len: usize) -> Result<(), String> {
        if let (Ok(s), Ok(d)) = (u32::try_from(src), u32::try_from(dst)) {
            return self.low.copy(s, d, len);
        }
        let bytes = self.read_wide(src, len)?.into_owned();
        self.write_wide(dst, &bytes)
    }
}

/// Memory DCs lent to the fronts' surfaces.
#[derive(Default)]
struct Dcs {
    /// Where the loader mapped each front's image.
    images: [Option<u32>; IMAGES.len()],
    /// The DC that memory DCs are made compatible with.
    device: u32,
    /// The bitmap of each lent DC.
    bitmaps: HashMap<u32, u32>,
}

fn import<const IMAGE: usize>(env: &mut Env<'_>, name: &str) -> Result<Import, String> {
    let image = IMAGES[IMAGE];
    let base = match env.ext.get_or_default::<Dcs>().images[IMAGE] {
        Some(base) => base,
        None => {
            let base = adv_nt::process::module_base(env.cpu, env.sys.peb, image)
                .ok_or_else(|| format!("{image} is not loaded"))?;
            env.ext.get_mut::<Dcs>().images[IMAGE] = Some(base);
            base
        }
    };
    Import::bind_in(env, image, base, GDI32, name)
        .ok_or_else(|| format!("{image} does not import {name}"))
}

/// Memory DCs for front `IMAGE`, which imports GDI through its IAT on Win32.
fn memory_dc<const IMAGE: usize>() -> MemoryDc {
    MemoryDc {
        create: create::<IMAGE>,
        flush: |env, dc, _, then| {
            if env.ext.try_get::<dc64::Dcs>().is_some() {
                return dc64::flush(env, dc, then);
            }
            match import::<IMAGE>(env, "GdiFlush") {
                Ok(flush) => flush.call(env, [], |env, _| then(env, Ok(()))),
                Err(error) => then(env, Err(error)),
            }
        },
        release: release::<IMAGE>,
        // Without guest code the GDI objects stay until the process ends.
        discard: |env, dc| {
            if let Some(dcs) = env.ext.try_get_mut::<dc64::Dcs>() {
                dcs.discard(dc);
            } else {
                env.ext.get_or_default::<Dcs>().bitmaps.remove(&dc);
            }
        },
    }
}

fn create<const IMAGE: usize>(env: &mut Env<'_>, surface: DcSurface, then: DcCreated) -> Outcome {
    // D3DDDIFORMAT values for the store's direct-color formats.
    let format = match surface.format {
        PixelFormat::Bgra32 => 22,
        PixelFormat::Bgr24 => 20,
        PixelFormat::Rgb565 => 23,
        PixelFormat::Rgb555 => 24,
        other => return then(env, Err(format!("no memory DC for {other:?} surfaces"))),
    };
    if env.ext.try_get::<dc64::Dcs>().is_some() {
        return dc64::create(env, surface, format, then);
    }
    let device = env.ext.get_or_default::<Dcs>().device;
    if device != 0 {
        return create_from_memory::<IMAGE>(env, device, format, surface, then);
    }
    let compatible = match import::<IMAGE>(env, "CreateCompatibleDC") {
        Ok(compatible) => compatible,
        Err(error) => return then(env, Err(error)),
    };
    compatible.call(env, [0], move |env, created| {
        let device = created.value();
        if device == 0 {
            return then(env, Err("CreateCompatibleDC failed".into()));
        }
        env.ext.get_mut::<Dcs>().device = device;
        create_from_memory::<IMAGE>(env, device, format, surface, then)
    })
}

fn create_from_memory<const IMAGE: usize>(
    env: &mut Env<'_>,
    device: u32,
    format: u32,
    surface: DcSurface,
    then: DcCreated,
) -> Outcome {
    let desc = match slot(env) {
        Ok(desc) => desc,
        Err(error) => return then(env, Err(error)),
    };
    let prepared = {
        let words = [
            surface.pixels,
            format,
            surface.width,
            surface.height,
            surface.pitch,
            device,
            0,
            0,
            0,
        ];
        debug_assert_eq!(words.len() as u32 * 4, CREATE_DESC);
        write_words(env, desc, &words)
            .and_then(|()| import::<IMAGE>(env, "D3DKMTCreateDCFromMemory"))
    };
    let create = match prepared {
        Ok(create) => create,
        Err(error) => {
            free_slot(env, desc);
            return then(env, Err(error));
        }
    };
    create.call(env, [desc], move |env, status| {
        let created = match status.value() {
            0 => env
                .cpu
                .read_u32(desc + CREATED_DC)
                .and_then(|dc| Ok((dc, env.cpu.read_u32(desc + CREATED_BITMAP)?)))
                .map_err(|e| e.to_string()),
            status => Err(format!("D3DKMTCreateDCFromMemory: {status:#x}")),
        };
        free_slot(env, desc);
        match created {
            Ok((dc, bitmap)) => {
                env.ext.get_mut::<Dcs>().bitmaps.insert(dc, bitmap);
                then(env, Ok(dc))
            }
            Err(error) => then(env, Err(error)),
        }
    })
}

fn release<const IMAGE: usize>(env: &mut Env<'_>, dc: u32, then: DcFinished) -> Outcome {
    if env.ext.try_get::<dc64::Dcs>().is_some() {
        return dc64::release(env, dc, then);
    }
    let Some(bitmap) = env.ext.get_or_default::<Dcs>().bitmaps.remove(&dc) else {
        return then(env, Err(format!("{dc:#x} is not a lent memory DC")));
    };
    let desc = match slot(env) {
        Ok(desc) => desc,
        Err(error) => return then(env, Err(error)),
    };
    let destroy = match write_words(env, desc, &[dc, bitmap])
        .and_then(|()| import::<IMAGE>(env, "D3DKMTDestroyDCFromMemory"))
    {
        Ok(destroy) => destroy,
        Err(error) => {
            free_slot(env, desc);
            return then(env, Err(error));
        }
    };
    destroy.call(env, [desc], move |env, status| {
        free_slot(env, desc);
        match status.value() {
            0 => then(env, Ok(())),
            status => then(env, Err(format!("D3DKMTDestroyDCFromMemory: {status:#x}"))),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::Cpu;
    use adv_machine::{Clock, layout::PARK_ADDR};

    #[test]
    fn large_pool_reuses_zeroed_blocks_and_evicts_past_cap() {
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, false).unwrap(),
            Registry::default(),
            Clock::virtual_time(),
        )
        .unwrap();
        let heap = machine
            .ext
            .get_or_default::<adv_os::Heaps>()
            .create(&mut machine.cpu, &mut machine.sys.vm)
            .unwrap();
        machine.ext.insert(Heap(heap));
        let alloc = allocator();
        let size = 6 * 1024 * 1024;
        let mut env = Env {
            context: machine.sys.current,
            cpu: &mut machine.cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            thunk: 0,
        };
        let first = (alloc.allocate)(&mut env, size).unwrap();
        env.cpu.write(first, &[0x5a; 4096]).unwrap();
        (alloc.free)(&mut env, first);
        let reused = (alloc.allocate)(&mut env, size).unwrap();
        assert_eq!(reused, first, "freed large block should be reused in place");
        let mut head = [0u8; 4096];
        env.cpu.read(reused, &mut head).unwrap();
        assert!(head.iter().all(|&b| b == 0), "reused block must be zeroed");
        (alloc.free)(&mut env, reused);
        // Exceed the 32 MiB pool cap with distinct live allocations, then free all.
        let mut blocks = Vec::new();
        for _ in 0..7 {
            blocks.push((alloc.allocate)(&mut env, size).unwrap());
        }
        for b in blocks {
            (alloc.free)(&mut env, b);
        }
        let pool = env.ext.get::<LargePool>();
        assert!(pool.free_bytes <= LARGE_POOL_BYTES);
        assert!(pool.live.is_empty());
    }
}
