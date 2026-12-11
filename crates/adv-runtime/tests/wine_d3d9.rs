//! Our Direct3D 9 on the Wine userland: Wine's GDI draws text into an
//! offscreen plain surface through the surface's DC, and the surface copied to
//! the back buffer and presented reaches the presenter.
#![cfg(all(any(target_vendor = "apple", target_os = "android"), feature = "gpu"))]

#[path = "../../adv-nt/tests/common/mod.rs"]
mod common;

use adv_abi::Registry;
use adv_device::surface::SurfaceStore;
use adv_machine::{HostFn, Resolver, RunResult};

struct Platform(Registry);
impl Resolver for Platform {
    fn host_fn(&self, module: &str, name: &str) -> Option<HostFn> {
        adv_unix::Platform
            .host_fn(module, name)
            .or_else(|| self.0.get(module, name))
    }
    fn provides(&self, module: &str) -> bool {
        adv_unix::Platform.provides(module) || self.0.provides(module)
    }
}

/// Pixels of `color` (BGRA, alpha ignored) in the top-left `width` × `height`
/// of a frame `stride` pixels wide.
fn count(bgra: &[u8], stride: usize, width: usize, height: usize, color: [u8; 3]) -> usize {
    (0..height)
        .flat_map(|y| (0..width).map(move |x| (y * stride + x) * 4))
        .filter(|&at| bgra[at..at + 3] == color)
        .count()
}

/// Runs a D3D9 probe test in its own process: the in-process Wine server is global.
fn in_child_process(test: &str) -> bool {
    if std::env::var_os("ADV_D3D9_PROBE_CHILD").is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("ADV_D3D9_PROBE_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

// spec: WINE-GFX-6, WINE-GFX-10, GFX-PACE-1
#[test]
fn wine_gdi_draws_into_d3d9_surfaces_that_reach_the_presenter() {
    if !in_child_process("wine_gdi_draws_into_d3d9_surfaces_that_reach_the_presenter") {
        return;
    }
    let mut registry = Registry::default();
    adv_runtime::wine::register(&mut registry);
    let mut presented = None;
    let Some((result, output)) = common::run_probe_inspect(
        "d3d9.exe",
        false,
        adv_runtime::wine::GRAPHICS_DRIVER,
        Platform(registry),
        |machine, prefix| {
            std::fs::write(prefix.join("drive_c/check-frame-wait"), []).unwrap();
            let gpu = adv_device::gpu::test_support::request(false).unwrap();
            machine.ext.insert(gpu.waker());
            adv_unix::install(machine);
            adv_runtime::wine::install(machine, &prefix.join("drive_c"), 640, 480).unwrap();
            // As the shell attaches a GPU: its wake, and the readback worker.
            let wake = adv_sync::WakeEvent::new().unwrap();
            machine.cpu.set_waker(wake.clone()).unwrap();
            adv_runtime::wine::session::Session::attach_gpu(machine, gpu, wake.clone()).unwrap();
            machine.ext.insert(Wake(wake));
            machine.ext.insert(common::HostServices(serve));
        },
        |machine| {
            capture(machine);
            #[cfg(feature = "graphics-counters")]
            assert_eq!(
                adv_dx::d3d9::traffic(&machine.ext).unwrap().upload_bytes,
                8200
            );
            let frame = &machine.ext.get::<SurfaceStore>().presenter;
            let stride = frame.width as usize;
            presented = Some((
                (frame.width, frame.height),
                frame.frames,
                count(&frame.bgra, stride, 64, 32, [0xff, 0xff, 0xff]),
                count(&frame.bgra, stride, 64, 32, [0xff, 0, 0]),
            ));
        },
    ) else {
        return;
    };
    assert!(
        matches!(result, RunResult::Exited(0)),
        "{result:?}: {output}"
    );
    // Every call succeeds, and Wine's GDI inks the text as in the other
    // probes; Wine's own Direct3D 9 needs OpenGL, so it has no line here.
    assert_eq!(
        output.lines().collect::<Vec<_>>(),
        [
            "drawn=0x1 released=0 pitch=256 inked=43 background=2005 other=0 \
             backdrawn=0x1 backreleased=0 presented=0"
        ]
    );
    let (size, frames, inked, background) = presented.unwrap();
    assert!(frames >= 1, "no frame was presented");
    // The device presents its 64 × 32 back buffer to the probe window, and
    // the window's later GDI repaint does not replace it (WINE-GFX-10).
    assert_eq!(size, (64, 32));
    assert_eq!((inked, background), (43, 2005));
}

// spec: GFX-D3D8-1, GFX-D3D8-3, GFX-D3D8-5
#[test]
fn wine_d3d8_copies_draws_and_presents_through_the_d3d9_front() {
    if !in_child_process("wine_d3d8_copies_draws_and_presents_through_the_d3d9_front") {
        return;
    }
    let mut registry = Registry::default();
    adv_runtime::wine::register(&mut registry);
    let mut presented = None;
    let Some((result, output)) = common::run_probe_inspect(
        "d3d8.exe",
        false,
        adv_runtime::wine::GRAPHICS_DRIVER,
        Platform(registry),
        |machine, prefix| {
            let gpu = adv_device::gpu::test_support::request(false).unwrap();
            machine.ext.insert(gpu.waker());
            adv_unix::install(machine);
            adv_runtime::wine::install(machine, &prefix.join("drive_c"), 640, 480).unwrap();
            let wake = adv_sync::WakeEvent::new().unwrap();
            machine.cpu.set_waker(wake.clone()).unwrap();
            adv_runtime::wine::session::Session::attach_gpu(machine, gpu, wake.clone()).unwrap();
            machine.ext.insert(Wake(wake));
            machine.ext.insert(common::HostServices(serve));
        },
        |machine| {
            capture(machine);
            let frame = &machine.ext.get::<SurfaceStore>().presenter;
            let stride = frame.width as usize;
            presented = Some((
                (frame.width, frame.height),
                frame.frames,
                [[0, 0xff, 0], [0, 0, 0xff], [0xff, 0, 0]]
                    .map(|color| count(&frame.bgra, stride, 64, 32, color)),
            ));
        },
    ) else {
        return;
    };
    assert!(
        matches!(result, RunResult::Exited(0)),
        "{result:?}: {output}"
    );
    assert_eq!(
        output.lines().collect::<Vec<_>>(),
        ["cleared=0 copied=0 zbias=3 handles=1 drawn=0 presented=0"]
    );
    let (size, frames, [green, red, blue]) = presented.unwrap();
    assert!(frames >= 1, "no frame was presented");
    assert_eq!(size, (64, 32));
    // The 16 × 16 upload and the 16 × 16 quad over the cleared target.
    assert_eq!((green, red, blue), (64 * 32 - 512, 256, 256));
}

// spec: WINE-SRC-4, WINE-GFX-6
#[test]
fn d3dx9_fx20_effect_with_sampler_state_and_pass_shaders_renders() {
    if !in_child_process("d3dx9_fx20_effect_with_sampler_state_and_pass_shaders_renders") {
        return;
    }
    let mut registry = Registry::default();
    adv_runtime::wine::register(&mut registry);
    let mut presented = None;
    let Some((result, output)) = common::run_probe_inspect(
        "d3d9_fx20.exe",
        false,
        adv_runtime::wine::GRAPHICS_DRIVER,
        Platform(registry),
        |machine, prefix| {
            let gpu = adv_device::gpu::test_support::request(false).unwrap();
            machine.ext.insert(gpu.waker());
            adv_unix::install(machine);
            adv_runtime::wine::install(machine, &prefix.join("drive_c"), 640, 480).unwrap();
            let wake = adv_sync::WakeEvent::new().unwrap();
            machine.cpu.set_waker(wake.clone()).unwrap();
            adv_runtime::wine::session::Session::attach_gpu(machine, gpu, wake.clone()).unwrap();
            machine.ext.insert(Wake(wake));
            machine.ext.insert(common::HostServices(serve));
        },
        |machine| {
            if !try_capture(machine) {
                return;
            }
            let frame = &machine.ext.get::<SurfaceStore>().presenter;
            let stride = frame.width as usize;
            presented = Some((
                (frame.width, frame.height),
                frame.frames,
                count(&frame.bgra, stride, 64, 64, [0, 0xff, 0]),
            ));
        },
    ) else {
        return;
    };
    assert!(
        matches!(result, RunResult::Exited(0)),
        "{result:?}: {output}"
    );
    assert_eq!(output.lines().collect::<Vec<_>>(), ["fx20=ok passes=2"]);
    let (size, frames, green) = presented.expect("no frame was presented");
    assert!(frames >= 1, "no frame was presented");
    assert_eq!(size, (64, 64));
    assert_eq!(green, 64 * 64);
}

/// Read the latest native frame back into the presenter, as a shell's
/// diagnostic capture does.
fn capture(machine: &mut adv_machine::Machine<adv_cpu::Cpu>) {
    assert!(try_capture(machine), "no frame was presented");
}

fn try_capture(machine: &mut adv_machine::Machine<adv_cpu::Cpu>) -> bool {
    let Ok(frame) = machine
        .ext
        .get::<adv_device::frame::Waker>()
        .capture()
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap()
    else {
        return false;
    };
    adv_device::surface::Presenter::present(
        &mut machine.ext.get_mut::<SurfaceStore>().presenter,
        adv_device::surface::FrameView {
            width: frame.width,
            height: frame.height,
            pitch: frame.width * 4,
            bgra: &frame.bgra,
            serial: frame.serial,
        },
    )
    .unwrap();
    true
}

/// The machine's wake, which the GPU and its readback worker signal.
struct Wake(adv_sync::WakeEvent);

/// What the runtime's step does for Direct3D 9 while the guest waits: take
/// finished GPU work, waiting a bounded time for it.
fn serve(machine: &mut adv_machine::Machine<adv_cpu::Cpu>) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if adv_dx::d3d9::pump(machine).unwrap() {
            return true;
        }
        let wake = &machine.ext.get::<Wake>().0;
        wake.wait(Some(std::time::Duration::from_millis(10)))
            .unwrap();
    }
    false
}
