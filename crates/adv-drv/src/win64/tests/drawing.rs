//! Threads that draw into the windows of an AMD64 process.
use super::*;
use crate::user::{window_planes, window_planes64};

const WHOLE: [u32; 4] = [0, 0, 4, 2];
/// The window's own thread, and one that draws into it.
const OWNER: CtxId = 0;
const WORKER: CtxId = 1;

struct Drawn {
    world: World,
    surface: u64,
    pixels: u64,
    frames: PresentedFrames,
}

impl Drawn {
    /// A shown window with a clean surface.
    fn new() -> Self {
        let frames = PresentedFrames::new();
        let mut world = World::new();
        let table = world.attach();
        let (rects, whole, output) = (world.data, world.data + 0x40, world.data + 0x100);
        world.write_words(rects, &[100, 50, 104, 52].repeat(3));
        world.write_words(whole, &WHOLE);
        assert_eq!(world.driver(table, "CreateWindow", &[HWND]), 1);
        let create = [HWND, 0, whole, output];
        assert_eq!(world.driver(table, "CreateWindowSurface", &create), 1);
        let surface = world.u64(output);
        let shown = [HWND, 0, 0, 0x40, rects, surface];
        assert_eq!(world.driver(table, "WindowPosChanged", &shown), 0);
        let pixels = world.pixels;
        Self {
            world,
            surface,
            pixels,
            frames,
        }
    }

    /// Draw as win32u does, at tick `now`.
    fn draw(&mut self, now: u32, color: u8) {
        self.world.write(self.pixels, &[color; 32]);
        if !self.dirty() || self.ticks() == 0 {
            self.world.write_words(self.surface + 120, &[now]);
        }
        self.world.write_words(self.surface + 96, &WHOLE);
    }
    fn lock(&mut self, locked: bool) {
        self.world
            .write_words(self.surface + 56, &[u32::from(locked)]);
    }
    fn ticks(&self) -> u32 {
        self.world.u32(self.surface + 120)
    }
    fn dirty(&self) -> bool {
        self.world.u32(self.surface + 96) != EMPTY[0]
    }

    fn lose_cpu(&mut self, context: CtxId) {
        preempted(
            &mut self.world.guest.vm,
            &mut self.world.services,
            &mut self.world.ext,
            context,
        )
        .unwrap();
    }

    /// Whether the wait of `context` publishes a frame, which must be `color`.
    fn wait(&mut self, context: CtxId, color: u8) -> bool {
        let outcome = flush_on_wait(
            &mut self.world.guest.vm,
            &mut self.world.services,
            &mut self.world.ext,
            context,
        );
        assert!(outcome.is_none());
        if self.dirty() {
            return false;
        }
        let (size, bytes) = self.world.frame(&mut self.frames);
        assert_eq!((size, bytes), ((4, 2), vec![color; 32]));
        true
    }
}

// spec: WINE-GFX-7
#[test]
fn a_frame_drawn_into_another_threads_window_is_published_at_once() {
    let mut drawn = Drawn::new();
    drawn.draw(5000, 1);
    assert!(drawn.wait(WORKER, 1));

    // The thread loses the CPU between two calls. The window's own thread
    // does not publish the unfinished frame, and the wait of the one that
    // draws does, whether or not it drew more.
    drawn.draw(5001, 2);
    drawn.lose_cpu(WORKER);
    assert!(!drawn.wait(OWNER, 2));
    assert!(drawn.wait(WORKER, 2));
    drawn.draw(5002, 3);
    drawn.lose_cpu(WORKER);
    drawn.lose_cpu(OWNER);
    assert!(!drawn.wait(OWNER, 3));
    drawn.draw(5003, 4);
    assert!(drawn.wait(WORKER, 4));

    // Both threads draw. Either wait publishes what there is.
    drawn.draw(5004, 5);
    drawn.lose_cpu(WORKER);
    drawn.draw(5005, 6);
    assert!(drawn.wait(OWNER, 6));
    drawn.draw(5006, 7);
    drawn.lose_cpu(OWNER);
    drawn.draw(5007, 8);
    drawn.lose_cpu(WORKER);
    assert!(drawn.wait(OWNER, 8));
}

// spec: WINE-GFX-7
#[test]
fn a_surface_locked_when_its_thread_loses_the_cpu_is_published_later() {
    let mut drawn = Drawn::new();
    drawn.draw(5000, 1);
    drawn.lock(true);
    drawn.lose_cpu(WORKER);
    // unlock_surface still compares this with the time.
    assert_eq!(drawn.ticks(), 5000);
    assert!(!drawn.wait(OWNER, 1));
    assert!(!drawn.wait(WORKER, 1));
    drawn.lock(false);
    assert!(drawn.wait(WORKER, 1));
}

// spec: WINE-GFX-7
#[test]
fn a_thread_that_never_waits_still_shows_what_it_draws() {
    let mut drawn = Drawn::new();
    drawn.draw(5000, 1);
    drawn.lose_cpu(WORKER);
    assert_eq!(drawn.ticks(), 0);
    std::thread::sleep(std::time::Duration::from_millis(60));
    drawn.draw(5060, 2);
    drawn.lose_cpu(WORKER);
    // win32u flushes the next drawing, which began "50 ms ago". Until then
    // any thread's wait does.
    assert_eq!(drawn.ticks(), 1);
    assert!(drawn.wait(OWNER, 2));
}

// spec: WINE-GFX-7
#[test]
fn flushing_clears_previous_frame_attribution_and_overdue_clock() {
    let mut drawn = Drawn::new();
    // WORKER draws and publishes frame 1.
    drawn.draw(5000, 1);
    drawn.lose_cpu(WORKER);
    assert!(drawn.wait(WORKER, 1));
    assert_eq!(drawn.ticks(), 0);

    // OWNER starts frame 2 without dirty_wide running while clean; WORKER's
    // wait must not publish OWNER's unfinished frame.
    drawn.draw(5005, 2);
    drawn.lose_cpu(OWNER);
    assert!(!drawn.wait(WORKER, 2));
    assert!(drawn.wait(OWNER, 2));

    // After >50 ms idle, a freshly started frame must not inherit the prior
    // frame's timestamp and turn immediately OVERDUE.
    std::thread::sleep(std::time::Duration::from_millis(60));
    drawn.draw(5070, 3);
    drawn.lose_cpu(WORKER);
    assert_eq!(drawn.ticks(), 0);
    assert!(!drawn.wait(OWNER, 3));
    assert!(drawn.wait(WORKER, 3));
}

// spec: WINE-GFX-7
#[test]
fn unrelated_preemption_while_surface_is_locked_does_not_claim_frame() {
    let mut drawn = Drawn::new();
    drawn.draw(5000, 1);
    drawn.lock(true);
    drawn.lose_cpu(WORKER);
    // OWNER runs and is preempted while WORKER still holds the lock.
    drawn.lose_cpu(OWNER);
    // WORKER unlocks, keeps drawing the same frame, and loses the CPU again.
    drawn.lock(false);
    drawn.lose_cpu(WORKER);
    // OWNER never drew and must not publish WORKER's unfinished frame.
    assert!(!drawn.wait(OWNER, 1));
    assert!(drawn.wait(WORKER, 1));
}

// spec: WINE-UNIX-8
#[test]
fn window_planes_name_pixels_above_four_gib() {
    let drawn = Drawn::new();
    assert!(drawn.pixels >> 32 != 0);
    let ext = &drawn.world.ext;
    let plane = WindowPlane64 {
        hwnd: HWND as u32,
        pixels: drawn.pixels,
        stride: 16,
        size: [4, 2],
        client: Some(WHOLE),
    };
    assert_eq!(window_planes64(ext), [plane]);
    // An i386 address names none of them.
    assert_eq!(window_planes(ext), []);
}

// spec: WINE-GFX-7, WINE-GFX-10
#[test]
fn clean_graphics_fronted_surface_throttles_until_expiry_while_gdi_flushes_at_once() {
    use adv_device::surface::{PixelFormat, SurfaceStore};

    let mut drawn = Drawn::new();
    // Unfronted GDI window flushes immediately with no throttle.
    drawn.draw(5000, 1);
    assert!(drawn.wait(WORKER, 1));

    // Attach an active non-GDI graphics front to the window and present once.
    let front = {
        let mut memory = crate::sparse_surface_memory(&mut drawn.world.guest.vm.memory);
        let store = drawn.world.ext.get_mut::<SurfaceStore>();
        let id = store
            .create(4, 2, false, PixelFormat::Bgra32, &mut memory)
            .unwrap();
        let rect = store[id].rect();
        store.present(id, &memory, rect).unwrap();
        id
    };
    crate::user::input::scaled_front_frame(&drawn.world.ext, HWND as u32, front, (4, 2));

    // A clean boundary arms the throttle for exclusively graphics-fronted windows.
    drawn.lose_cpu(OWNER);
    assert!(
        flush_on_wait(
            &mut drawn.world.guest.vm,
            &mut drawn.world.services,
            &mut drawn.world.ext,
            WORKER,
        )
        .is_none()
    );

    // Even if guest writes into the GDI surface while fronted, expiry rescans cleanly.
    drawn.draw(5010, 2);
    std::thread::sleep(std::time::Duration::from_millis(6));
    assert!(
        flush_on_wait(
            &mut drawn.world.guest.vm,
            &mut drawn.world.services,
            &mut drawn.world.ext,
            WORKER,
        )
        .is_none()
    );
    assert!(!drawn.dirty());
}
