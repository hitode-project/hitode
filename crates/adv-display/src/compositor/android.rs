//! Android API 29 SurfaceControl presentation. Callers supply caps with scaling,
//! rotation, YUV layers, solid colors and damage hints enabled, nearest
//! filtering disabled. Compression and tile size come from the GPU device.

use crate::{
    Rect,
    plan::{Layer, Rotation},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Time an applied SurfaceControl transaction may wait for `onComplete` before
/// we nudge SurfaceFlinger (healthy displays latch within ~4–33 ms).
const NUDGE_INTERVAL: Duration = Duration::from_millis(120);
/// Time after which a missing `onComplete` is treated as lost so the display
/// pipeline never deadlocks waiting on a dropped compositor callback.
const LOST_AFTER: Duration = Duration::from_millis(600);
#[cfg(target_os = "android")]
const DETACH_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StallAction {
    Idle,
    Wait(Duration),
    Nudge(Duration),
    Lost {
        order: u64,
        serial: u64,
        next_wait: Option<Duration>,
    },
}

struct InFlightTx {
    order: u64,
    serial: u64,
    submitted_at: Instant,
    last_nudged: Option<Instant>,
}

/// Tracks applied SurfaceControl transactions awaiting `onComplete`.
/// Only active while a transaction is actually in flight, so low-FPS or static
/// games arm no timers and see zero background wakeups.
#[derive(Default)]
struct CallbackTracker {
    in_flight: VecDeque<InFlightTx>,
}
impl CallbackTracker {
    fn on_submit(&mut self, order: u64, serial: u64, now: Instant) {
        self.in_flight.push_back(InFlightTx {
            order,
            serial,
            submitted_at: now,
            last_nudged: None,
        });
    }

    fn on_complete(&mut self, order: u64) {
        while self.in_flight.front().is_some_and(|tx| tx.order <= order) {
            self.in_flight.pop_front();
        }
    }

    fn contains(&self, order: u64) -> bool {
        self.in_flight.iter().any(|tx| tx.order == order)
    }

    fn clear(&mut self) {
        self.in_flight.clear();
    }

    fn poll(&mut self, now: Instant) -> StallAction {
        let Some(front) = self.in_flight.front_mut() else {
            return StallAction::Idle;
        };
        let total = now.saturating_duration_since(front.submitted_at);
        if total >= LOST_AFTER {
            let lost = self.in_flight.pop_front().unwrap();
            let next_wait = self.in_flight.front().map(|next| {
                let since =
                    now.saturating_duration_since(next.last_nudged.unwrap_or(next.submitted_at));
                NUDGE_INTERVAL.saturating_sub(since)
            });
            return StallAction::Lost {
                order: lost.order,
                serial: lost.serial,
                next_wait,
            };
        }
        let since = now.saturating_duration_since(front.last_nudged.unwrap_or(front.submitted_at));
        if since >= NUDGE_INTERVAL {
            front.last_nudged = Some(now);
            StallAction::Nudge(NUDGE_INTERVAL.min(LOST_AFTER.saturating_sub(total)))
        } else {
            StallAction::Wait((NUDGE_INTERVAL - since).min(LOST_AFTER - total))
        }
    }
}

fn transform(rotation: Rotation) -> i32 {
    // ANATIVEWINDOW_TRANSFORM_ROTATE_90 / 180 / 270.
    match rotation {
        Rotation::None => 0,
        Rotation::Quarter => 4,
        Rotation::Half => 3,
        Rotation::ThreeQuarters => 7,
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Geometry(Rect, Rect, Rotation, Option<[f32; 4]>);
impl Geometry {
    fn update(last: &mut Option<Self>, layer: &Layer) -> bool {
        let next = Self(layer.crop, layer.dst, layer.rotation, layer.source_uv);
        let changed = *last != Some(next);
        *last = Some(next);
        changed
    }
}

// A directly attached swap bypasses the output pass. SurfaceControl needs
// the physical tiles in buffer coordinates, before crop, rotation or scale.
fn buffer_damage<R: From<adv_gpu::Rect>>(
    damage: &adv_gpu::Region,
    size: (u32, u32),
    tile: (u32, u32),
    rects: &mut Vec<R>,
) {
    if damage.size() == size {
        damage.aligned_parts_into_as(usize::MAX, tile, rects);
    } else {
        rects.clear();
        rects.push(
            adv_gpu::Rect {
                x: 0,
                y: 0,
                w: size.0,
                h: size.1,
            }
            .into(),
        );
    }
}

// The callback belongs to the replacing transaction, not to the old image.
// Returning all superseded entries newest-first ensures that if an earlier
// transaction's callback was dropped on an older ROM, its buffer is also
// released instead of leaking in `held`.
fn release_indices(
    history: impl Iterator<Item = (usize, u64)>,
    surface: usize,
    serial: u64,
) -> Vec<usize> {
    let mut matches: Vec<(usize, u64)> = history
        .enumerate()
        .filter_map(|(i, (s, n))| (s == surface && n < serial).then_some((i, n)))
        .collect();
    matches.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
    matches.into_iter().map(|(i, _)| i).collect()
}

/// When a transaction's `onComplete` callback is declared lost, release every
/// buffer in `held` that was already superseded by a newer buffer on the same
/// surface (up through `lost_serial`), plus any buffer whose surface was
/// detached and removed. Keeping the newest buffer on each live surface avoids
/// recycling an image that may still be scanning out while guaranteeing the
/// 3-slot `PresentPool` never starves. Returned indices are sorted descending
/// for safe `swap_remove`.
fn lost_release_indices(
    held: &[(usize, u64)],
    live_surfaces: &[usize],
    lost_serial: u64,
) -> Vec<usize> {
    let mut indices = Vec::new();
    for (i, &(surface, serial)) in held.iter().enumerate() {
        if serial >= lost_serial {
            continue;
        }
        let superseded = held
            .iter()
            .any(|&(s, n)| s == surface && n > serial && n <= lost_serial);
        let removed = !live_surfaces.contains(&surface);
        if superseded || removed {
            indices.push(i);
        }
    }
    indices.sort_unstable_by_key(|&i| std::cmp::Reverse(i));
    indices
}

#[cfg(target_os = "android")]
pub use native::SurfaceCompositor;

#[cfg(target_os = "android")]
mod native {
    use super::*;
    use crate::compositor::*;
    use crate::plan::{HostLayer, Source};
    use adv_gpu::present::Export;
    use std::{
        ffi::{c_char, c_void},
        os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
        ptr::{self, NonNull},
        sync::{Arc, Condvar, Mutex, OnceLock},
    };

    type Handle = *mut c_void;
    #[repr(C)]
    struct ARect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    impl From<Rect> for ARect {
        fn from(r: Rect) -> Self {
            Self {
                left: r.x as i32,
                top: r.y as i32,
                right: (r.x + r.w) as i32,
                bottom: (r.y + r.h) as i32,
            }
        }
    }
    impl From<adv_gpu::Rect> for ARect {
        fn from(r: adv_gpu::Rect) -> Self {
            Rect::from(r).into()
        }
    }
    #[repr(C)]
    #[derive(Default)]
    struct SyncFileInfo {
        name: [u8; 32],
        status: i32,
        flags: u32,
        count: u32,
        pad: u32,
        fences: u64,
    }
    #[repr(C)]
    #[derive(Default)]
    struct SyncFenceInfo {
        object: [u8; 32],
        driver: [u8; 32],
        status: i32,
        flags: u32,
        timestamp: u64,
    }

    #[rustfmt::skip]
    #[link(name = "android")]
    unsafe extern "C" {
        fn ANativeWindow_getWidth(window: *mut ndk_sys::ANativeWindow) -> i32;
        fn ANativeWindow_getHeight(window: *mut ndk_sys::ANativeWindow) -> i32;
        fn ASurfaceControl_createFromWindow(window: *mut ndk_sys::ANativeWindow, name: *const c_char) -> Handle;
        fn ASurfaceControl_create(parent: Handle, name: *const c_char) -> Handle;
        fn ASurfaceControl_release(surface: Handle);
        fn ASurfaceTransaction_create() -> Handle;
        fn ASurfaceTransaction_delete(tx: Handle);
        fn ASurfaceTransaction_apply(tx: Handle);
        fn ASurfaceTransaction_reparent(tx: Handle, surface: Handle, parent: Handle);
        fn ASurfaceTransaction_setVisibility(tx: Handle, surface: Handle, visibility: i8);
        fn ASurfaceTransaction_setZOrder(tx: Handle, surface: Handle, z: i32);
        fn ASurfaceTransaction_setBuffer(tx: Handle, surface: Handle, buffer: Handle, fence: i32);
        fn ASurfaceTransaction_setBufferDataSpace(tx: Handle, surface: Handle, dataspace: i32);
        fn ASurfaceTransaction_setBufferTransparency(tx: Handle, surface: Handle, transparency: i8);
        fn ASurfaceTransaction_setColor(tx: Handle, surface: Handle, r: f32, g: f32, b: f32, alpha: f32, dataspace: i32);
        fn ASurfaceTransaction_setGeometry(tx: Handle, surface: Handle, crop: *const ARect, dst: *const ARect, transform: i32);
        fn ASurfaceTransaction_setDamageRegion(tx: Handle, surface: Handle, rects: *const ARect, count: u32);
        fn ASurfaceTransaction_setDesiredPresentTime(tx: Handle, time: i64);
        fn ASurfaceTransaction_setOnComplete(tx: Handle, context: Handle, callback: unsafe extern "C" fn(Handle, Handle));
        fn ASurfaceTransactionStats_getLatchTime(stats: Handle) -> i64;
        fn ASurfaceTransactionStats_getPresentFenceFd(stats: Handle) -> i32;
        fn ASurfaceTransactionStats_getPreviousReleaseFenceFd(stats: Handle, surface: Handle) -> i32;
    }
    fn owned(fd: i32) -> Option<OwnedFd> {
        assert!(fd >= -1, "invalid compositor fence");
        (fd != -1).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    }
    /// `None` while the fence is pending; then its signal time, or `None` inside
    /// when it failed (the frame never reached the panel).
    fn signal_time(fd: &OwnedFd, fences: &mut Vec<SyncFenceInfo>) -> Option<Option<i64>> {
        // android/sync.h's sync_file_info query, with reusable storage instead
        // of libsync's per-call allocation. Both ioctls are nonblocking.
        unsafe {
            let request = libc::_IOWR::<SyncFileInfo>(u32::from(b'>'), 4);
            let mut info = SyncFileInfo::default();
            assert_eq!(
                libc::ioctl(fd.as_raw_fd(), request, &mut info),
                0,
                "sync file info"
            );
            match info.status {
                0 => return None,
                s if s < 0 => return Some(None),
                _ => {}
            }
            assert!(info.count > 0, "empty present fence");
            fences.resize_with(info.count as usize, SyncFenceInfo::default);
            info.fences = fences.as_mut_ptr() as u64;
            assert_eq!(
                libc::ioctl(fd.as_raw_fd(), request, &mut info),
                0,
                "sync fence info"
            );
            Some(Some(
                fences.iter().map(|f| f.timestamp).max().unwrap() as i64
            ))
        }
    }

    struct Clock {
        instant: Instant,
        ns: i64,
    }
    impl Clock {
        fn new() -> Self {
            let instant = Instant::now();
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
            Self {
                instant,
                ns: time.tv_sec * 1_000_000_000 + time.tv_nsec,
            }
        }
        fn ns(&self, at: Instant) -> i64 {
            self.ns
                + if at >= self.instant {
                    at.duration_since(self.instant).as_nanos() as i64
                } else {
                    -(self.instant.duration_since(at).as_nanos() as i64)
                }
        }
        fn instant(&self, ns: i64) -> Instant {
            if ns >= self.ns {
                self.instant + Duration::from_nanos((ns - self.ns) as u64)
            } else {
                self.instant - Duration::from_nanos((self.ns - ns) as u64)
            }
        }
    }

    fn set_rate_in(tx: Handle, surface: Handle, rate: u32) {
        // ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_FIXED_SOURCE.
        const FIXED_SOURCE: i8 = 1;
        type SetRate = unsafe extern "C" fn(Handle, Handle, f32, i8);
        static SET: OnceLock<Option<SetRate>> = OnceLock::new();
        let setter = SET.get_or_init(|| {
            let symbol = unsafe {
                libc::dlsym(
                    libc::RTLD_DEFAULT,
                    c"ASurfaceTransaction_setFrameRate".as_ptr(),
                )
            };
            if symbol.is_null() {
                None
            } else {
                Some(unsafe { std::mem::transmute::<*mut c_void, SetRate>(symbol) })
            }
        });
        if let Some(set) = setter {
            unsafe {
                set(tx, surface, rate as f32, FIXED_SOURCE);
            }
        }
    }

    fn set_rate(surface: Handle, rate: u32) {
        unsafe {
            let tx = ASurfaceTransaction_create();
            set_rate_in(tx, surface, rate);
            ASurfaceTransaction_apply(tx);
            ASurfaceTransaction_delete(tx);
        }
    }

    struct Surface {
        id: Option<LayerId>,
        handle: NonNull<c_void>,
        geometry: Option<Geometry>,
        visible: bool,
        z: Option<i32>,
        dataspace: i32,
        color: Option<[f32; 4]>,
    }
    /// `ADataSpace` of a buffer: sRGB (the platform default) for RGB, the
    /// pool's matrix and range with the SMPTE 170M transfer for YUV.
    fn dataspace(color: Option<adv_gpu::present::YuvColor>) -> i32 {
        use adv_gpu::present::YuvColor as C;
        const BT709: i32 = 1 << 16;
        const BT601_625: i32 = 2 << 16;
        const SRGB: i32 = 2 << 22;
        const SMPTE_170M: i32 = 3 << 22;
        const FULL: i32 = 1 << 27;
        const LIMITED: i32 = 2 << 27;
        match color {
            None => BT709 | SRGB | FULL,
            Some(C::Bt601Limited) => BT601_625 | SMPTE_170M | LIMITED,
            Some(C::Bt601Full) => BT601_625 | SMPTE_170M | FULL,
            Some(C::Bt709Limited) => BT709 | SMPTE_170M | LIMITED,
            Some(C::Bt709Full) => BT709 | SMPTE_170M | FULL,
        }
    }
    #[derive(Default)]
    struct Completion {
        inbox: Option<Arc<Inbox>>,
        order: u64,
        serial: u64,
        latch: i64,
        present: Option<OwnedFd>,
        previous: Vec<(usize, Option<OwnedFd>)>,
        reported: bool,
    }
    #[derive(Default)]
    struct Inbox {
        ready: Mutex<VecDeque<Box<Completion>>>,
        wake: Condvar,
        /// `(latest_submitted, latest_completed)` serialized with watchdog arming
        /// so submit and complete callbacks can never race to drop or leak a timer.
        progress: Mutex<(u64, u64)>,
        owner: OnceLock<Signals>,
    }
    impl Inbox {
        fn track_submit(&self, order: u64) {
            let mut progress = self.progress.lock().unwrap();
            progress.0 = progress.0.max(order);
            if let Some(signals) = self.owner.get() {
                signals.ensure_watchdog(NUDGE_INTERVAL);
            }
        }
        fn track_complete(&self, order: u64) {
            let mut progress = self.progress.lock().unwrap();
            progress.1 = progress.1.max(order);
            if progress.1 >= progress.0
                && let Some(signals) = self.owner.get()
            {
                signals.arm_watchdog(None);
            }
        }
        fn ensure_watchdog(&self, delay: Duration) {
            let progress = self.progress.lock().unwrap();
            if progress.1 < progress.0
                && let Some(signals) = self.owner.get()
            {
                signals.ensure_watchdog(delay);
            }
        }
        fn rearm_watchdog(&self, delay: Option<Duration>) {
            let progress = self.progress.lock().unwrap();
            if let Some(signals) = self.owner.get() {
                if progress.1 >= progress.0 {
                    signals.arm_watchdog(None);
                } else {
                    signals.arm_watchdog(delay);
                }
            }
        }
    }

    struct Signals {
        poll: OwnedFd,
        stop: OwnedFd,
        watchdog: OwnedFd,
        watchdog_armed: Arc<Mutex<bool>>,
        wake: Wake,
    }
    impl Signals {
        fn new(wake: Wake) -> (Self, std::thread::JoinHandle<()>) {
            let poll = owned(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) }).expect("epoll");
            let stop = owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) }).expect("eventfd");
            let watchdog = owned(unsafe {
                libc::timerfd_create(
                    libc::CLOCK_MONOTONIC,
                    libc::TFD_CLOEXEC | libc::TFD_NONBLOCK,
                )
            })
            .expect("watchdog timerfd");
            for (fd, tag) in [(stop.as_raw_fd(), 0u64), (watchdog.as_raw_fd(), 2u64)] {
                let mut event = libc::epoll_event {
                    events: libc::EPOLLIN as u32,
                    u64: tag,
                };
                assert_eq!(
                    unsafe {
                        libc::epoll_ctl(poll.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut event)
                    },
                    0
                );
            }
            let fd = poll.try_clone().expect("epoll duplicate");
            let watchdog_fd = watchdog.try_clone().expect("watchdog duplicate");
            let watchdog_armed = Arc::new(Mutex::new(false));
            let armed_for_thread = watchdog_armed.clone();
            let notify = wake.clone();
            let thread = std::thread::Builder::new()
                .name("display fences".into())
                .spawn(move || {
                    let mut event = libc::epoll_event { events: 0, u64: 0 };
                    loop {
                        let n = unsafe { libc::epoll_wait(fd.as_raw_fd(), &mut event, 1, -1) };
                        if n < 0
                            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {
                            continue;
                        }
                        assert_eq!(n, 1, "present fence wait");
                        if event.u64 == 0 {
                            break;
                        }
                        if event.u64 == 2 {
                            let mut armed = armed_for_thread.lock().unwrap();
                            let mut ticks = 0u64;
                            let read = unsafe {
                                libc::read(
                                    watchdog_fd.as_raw_fd(),
                                    (&mut ticks as *mut u64).cast(),
                                    8,
                                )
                            };
                            if read == 8 && ticks > 0 {
                                *armed = false;
                            }
                        }
                        notify();
                    }
                })
                .expect("present fence thread");
            (
                Self {
                    poll,
                    stop,
                    watchdog,
                    watchdog_armed,
                    wake,
                },
                thread,
            )
        }
        fn set_watchdog_locked(&self, armed: &mut bool, delay: Option<Duration>) {
            if delay.is_none() && !*armed {
                return;
            }
            let mut spec: libc::itimerspec = unsafe { std::mem::zeroed() };
            if let Some(delay) = delay {
                spec.it_value.tv_sec = delay.as_secs() as libc::time_t;
                spec.it_value.tv_nsec =
                    delay.subsec_nanos().max(u32::from(delay.as_secs() == 0)) as libc::c_long;
            }
            unsafe {
                libc::timerfd_settime(self.watchdog.as_raw_fd(), 0, &spec, ptr::null_mut());
            }
            *armed = delay.is_some();
        }
        fn ensure_watchdog(&self, delay: Duration) {
            let mut armed = self.watchdog_armed.lock().unwrap();
            if !*armed {
                self.set_watchdog_locked(&mut armed, Some(delay));
            }
        }
        fn arm_watchdog(&self, delay: Option<Duration>) {
            let mut armed = self.watchdog_armed.lock().unwrap();
            self.set_watchdog_locked(&mut armed, delay);
        }
        fn watch(&self, fd: &OwnedFd) {
            let mut event = libc::epoll_event {
                events: (libc::EPOLLIN | libc::EPOLLONESHOT) as u32,
                u64: 1,
            };
            assert_eq!(
                unsafe {
                    libc::epoll_ctl(
                        self.poll.as_raw_fd(),
                        libc::EPOLL_CTL_ADD,
                        fd.as_raw_fd(),
                        &mut event,
                    )
                },
                0,
                "present fence registration"
            );
        }
        fn stop(&self) {
            self.arm_watchdog(None);
            let value = 1u64;
            assert_eq!(
                unsafe { libc::write(self.stop.as_raw_fd(), (&value as *const u64).cast(), 8) },
                8
            );
        }
    }
    // This callback owns only numeric surface identities and fds. Its box and
    // previous-fence storage return to the owner thread for reuse.
    unsafe extern "C" fn complete(context: Handle, stats: Handle) {
        let mut event = unsafe { Box::from_raw(context.cast::<Completion>()) };
        let order = event.order;
        event.latch = unsafe { ASurfaceTransactionStats_getLatchTime(stats) };
        event.present = owned(unsafe { ASurfaceTransactionStats_getPresentFenceFd(stats) });
        for (surface, fence) in &mut event.previous {
            *fence = owned(unsafe {
                ASurfaceTransactionStats_getPreviousReleaseFenceFd(stats, *surface as Handle)
            });
        }
        let inbox = event.inbox.take().unwrap();
        inbox.track_complete(order);
        if let Some(signals) = inbox.owner.get()
            && let Some(fd) = &event.present
        {
            signals.watch(fd);
        }
        inbox.ready.lock().unwrap().push_back(event);
        inbox.wake.notify_one();
        if let Some(signals) = inbox.owner.get() {
            (signals.wake)();
        }
    }

    /// SurfaceFlinger layers backed by Android hardware buffers.
    // SAFETY: SurfaceControl handles and the retained window have no thread affinity.
    unsafe impl Send for SurfaceCompositor {}
    pub struct SurfaceCompositor {
        window: NonNull<ndk_sys::ANativeWindow>,
        parent: NonNull<c_void>,
        bounds: Rect,
        caps: CompositorCaps,
        clock: Clock,
        surfaces: Vec<Surface>,
        /// The surface, serial and layer of each attached buffer.
        held: Vec<(usize, u64, LayerId)>,
        inbox: Arc<Inbox>,
        tracker: CallbackTracker,
        free: VecDeque<Box<Completion>>,
        pending: VecDeque<Box<Completion>>,
        submitted: u64,
        drained: u64,
        nudge_toggle: bool,
        rects: Vec<ARect>,
        fences: Vec<SyncFenceInfo>,
        signal_thread: Option<std::thread::JoinHandle<()>>,
    }
    impl SurfaceCompositor {
        /// # Safety
        /// `window` must be valid on entry; the compositor acquires its own reference. Caps must describe
        /// Android as documented by this module.
        pub unsafe fn new(
            window: NonNull<ndk_sys::ANativeWindow>,
            mut caps: CompositorCaps,
        ) -> Result<Self, Error> {
            caps.yuv_layers = true;
            let clock = Clock::new();
            let (w, h) = unsafe {
                (
                    ANativeWindow_getWidth(window.as_ptr()),
                    ANativeWindow_getHeight(window.as_ptr()),
                )
            };
            if w <= 0 || h <= 0 {
                return Err(Error::SurfaceLost);
            }
            let parent = NonNull::new(unsafe {
                ASurfaceControl_createFromWindow(window.as_ptr(), c"adv-display".as_ptr())
            })
            .ok_or(Error::SurfaceLost)?;
            unsafe {
                ndk_sys::ANativeWindow_acquire(window.as_ptr());
            }
            Ok(Self {
                window,
                parent,
                bounds: Rect {
                    x: 0,
                    y: 0,
                    w: w as u32,
                    h: h as u32,
                },
                caps,
                clock,
                surfaces: Vec::new(),
                held: Vec::new(),
                inbox: Arc::default(),
                tracker: CallbackTracker::default(),
                free: VecDeque::new(),
                pending: VecDeque::new(),
                submitted: 0,
                drained: 0,
                nudge_toggle: false,
                rects: Vec::new(),
                fences: Vec::new(),
                signal_thread: None,
            })
        }
        fn surface(&mut self, id: Option<LayerId>) -> Result<(), Error> {
            if !self.surfaces.iter().any(|s| s.id == id) {
                let name = match id {
                    None => c"background",
                    Some(LayerId::Base) => c"base",
                    Some(LayerId::Video(_)) => c"video",
                    Some(LayerId::VideoBackground(_)) => c"video background",
                    Some(LayerId::Window(_)) => c"window",
                    Some(LayerId::Host(_)) => c"host",
                };
                let handle = NonNull::new(unsafe {
                    ASurfaceControl_create(self.parent.as_ptr(), name.as_ptr())
                })
                .ok_or(Error::SurfaceLost)?;
                self.surfaces.push(Surface {
                    id,
                    handle,
                    geometry: None,
                    visible: true,
                    z: None,
                    dataspace: dataspace(None),
                    color: None,
                });
                if id == Some(LayerId::Base) {
                    // Presentation never exceeds 60 Hz (HOST-SES-8); an idle
                    // layer posts nothing and its request lapses (HOST-SES-11).
                    set_rate(handle.as_ptr(), 60);
                }
            }
            Ok(())
        }
        fn completion(&mut self, serial: u64) -> Box<Completion> {
            self.submitted += 1;
            let mut event = self.free.pop_front().unwrap_or_default();
            event.inbox = Some(self.inbox.clone());
            event.order = self.submitted;
            event.serial = serial;
            event.reported = false;
            event
        }
        fn apply(tx: Handle, event: Box<Completion>) {
            unsafe {
                ASurfaceTransaction_setOnComplete(tx, Box::into_raw(event).cast(), complete);
                ASurfaceTransaction_apply(tx);
                ASurfaceTransaction_delete(tx);
            }
        }
        /// Real state-changing transaction that nudges SurfaceFlinger's commit
        /// loop when an older OEM compositor stalls an in-flight `onComplete`
        /// callback during touch-idle. Alternates the solid `background`
        /// layer's Z-order between `0` and `-1` (both strictly behind `base`
        /// at `z = 1`, so visually identical) and re-asserts `base`'s 60 Hz
        /// frame rate on API 30+. Never called on healthy modern devices or
        /// between frames of low-FPS games.
        fn nudge(&mut self) {
            let base_handle = self
                .surfaces
                .iter()
                .find(|s| s.id == Some(LayerId::Base) && s.visible)
                .map(|s| s.handle.as_ptr());
            let bg_index = self
                .surfaces
                .iter()
                .position(|s| s.id.is_none() && s.visible);
            if base_handle.is_none() && bg_index.is_none() {
                return;
            }
            let tx = unsafe { ASurfaceTransaction_create() };
            if let Some(i) = bg_index {
                self.nudge_toggle = !self.nudge_toggle;
                let z = if self.nudge_toggle { -1 } else { 0 };
                let bg = &mut self.surfaces[i];
                unsafe {
                    ASurfaceTransaction_setZOrder(tx, bg.handle.as_ptr(), z);
                }
                bg.z = Some(z);
            }
            if let Some(base) = base_handle {
                set_rate_in(tx, base, 60);
            }
            unsafe {
                ASurfaceTransaction_apply(tx);
                ASurfaceTransaction_delete(tx);
            }
        }
        fn release_previous(&mut self, event: &mut Completion, released: &mut Vec<Released>) {
            for (surface, fence) in event.previous.drain(..) {
                let mut indices = release_indices(
                    self.held.iter().map(|(s, n, _)| (*s, *n)),
                    surface,
                    event.serial,
                );
                if indices.is_empty() {
                    continue;
                }
                let mut primary = fence.map(Fence::from_fd);
                // Remove highest indices first so swap_remove never shifts
                // earlier positions in `indices`, while still assigning the
                // primary fence to the newest superseded buffer.
                let newest = indices[0];
                indices.sort_unstable_by_key(|&i| std::cmp::Reverse(i));
                for idx in indices {
                    let (_, serial, layer) = self.held.swap_remove(idx);
                    let release_fence = if idx == newest {
                        primary.take()
                    } else {
                        primary.as_ref().and_then(|f| f.duplicate().ok())
                    };
                    released.push(Released {
                        serial,
                        layer,
                        fence: release_fence,
                    });
                }
            }
        }
    }
    impl Compositor for SurfaceCompositor {
        fn set_waker(&mut self, wake: Wake) {
            let (signals, thread) = Signals::new(wake);
            assert!(self.inbox.owner.set(signals).is_ok());
            self.signal_thread = Some(thread);
            self.inbox.rearm_watchdog(Some(NUDGE_INTERVAL));
        }
        fn detach(&mut self) -> Option<Fence> {
            self.held.clear();
            self.tracker.clear();
            if self.surfaces.is_empty() {
                return None;
            }
            let tx = unsafe { ASurfaceTransaction_create() };
            for surface in &self.surfaces {
                unsafe {
                    ASurfaceTransaction_reparent(tx, surface.handle.as_ptr(), ptr::null_mut());
                }
            }
            let event = self.completion(u64::MAX);
            let order = event.order;
            self.inbox.track_submit(order);
            Self::apply(tx, event);
            let ready = self.inbox.ready.lock().unwrap();
            let (mut ready, wait) = self
                .inbox
                .wake
                .wait_timeout_while(ready, DETACH_TIMEOUT, |r| {
                    !r.iter().any(|e| e.order == order)
                })
                .unwrap();
            let fence = if let Some(i) = ready.iter().position(|e| e.order == order) {
                let mut event = ready.remove(i).unwrap();
                event.present.take().map(Fence::from_fd)
            } else {
                debug_assert!(wait.timed_out());
                self.inbox.track_complete(order);
                None
            };
            drop(ready);
            self.drained = self.drained.max(order);
            for surface in self.surfaces.drain(..) {
                unsafe {
                    ASurfaceControl_release(surface.handle.as_ptr());
                }
            }
            fence
        }

        fn caps(&self) -> CompositorCaps {
            self.caps.clone()
        }
        fn present(
            &mut self,
            layers: &Layers,
            _damage: &Tiles,
            images: &mut [AcquiredImage],
            serial: u64,
            at: Instant,
        ) -> Result<(), Error> {
            let create = self
                .surface(None)
                .and_then(|()| self.surface(Some(LayerId::Base)))
                .and_then(|()| {
                    for (id, _, _) in &layers.solids {
                        self.surface(Some(LayerId::VideoBackground(*id)))?;
                    }
                    for (id, _) in &layers.video {
                        self.surface(Some(LayerId::Video(*id)))?;
                    }
                    for (id, _) in &layers.windows {
                        self.surface(Some(LayerId::Window(*id)))?;
                    }
                    for id in &layers.host {
                        self.surface(Some(LayerId::Host(*id)))?;
                    }
                    Ok(())
                });
            create?;
            let tx = unsafe { ASurfaceTransaction_create() };
            let mut event = self.completion(serial);
            let damage_layer = if layers.host.contains(&HostLayer::Damage) {
                let image = &images
                    .iter()
                    .find(|a| a.layer == LayerId::Host(HostLayer::Damage))
                    .unwrap()
                    .image;
                let size = image.image().desc().size;
                Some(crate::damage::layer((size.width, size.height)))
            } else {
                None
            };
            // Windows go over the videos, host layers over the windows.
            let windows = 3 + 2 * layers.video.len() as i32;
            let host = windows + layers.windows.len() as i32;
            for surface in &mut self.surfaces {
                let handle = surface.handle.as_ptr();
                let (layer, visible, z) = match surface.id {
                    None => (None, true, 0),
                    Some(LayerId::Base) => (Some(&layers.base), true, 1),
                    Some(LayerId::Video(id)) => {
                        let position = layers.video.iter().position(|(v, _)| *v == id);
                        (
                            position.map(|i| &layers.video[i].1),
                            position.is_some(),
                            position.map_or(0, |i| 3 + 2 * i as i32),
                        )
                    }
                    Some(LayerId::VideoBackground(id)) => {
                        let solid = layers.solids.iter().find(|(v, _, _)| *v == id);
                        if let Some((_, dst, color)) = solid {
                            unsafe {
                                if surface.color != Some(*color) {
                                    ASurfaceTransaction_setColor(
                                        tx,
                                        handle,
                                        color[0],
                                        color[1],
                                        color[2],
                                        color[3],
                                        dataspace(None),
                                    );
                                    surface.color = Some(*color);
                                }
                                let geometry = Geometry(*dst, *dst, Rotation::None, None);
                                if surface.geometry != Some(geometry) {
                                    surface.geometry = Some(geometry);
                                    ASurfaceTransaction_setGeometry(
                                        tx,
                                        handle,
                                        &(*dst).into(),
                                        &(*dst).into(),
                                        0,
                                    );
                                }
                            }
                        }
                        (
                            None,
                            solid.is_some(),
                            layers
                                .video
                                .iter()
                                .position(|(v, _)| *v == id)
                                .map_or(0, |i| 2 + 2 * i as i32),
                        )
                    }
                    Some(LayerId::Window(id)) => {
                        let position = layers.windows.iter().position(|(w, _)| *w == id);
                        (
                            position.map(|i| &layers.windows[i].1),
                            position.is_some(),
                            position.map_or(0, |i| windows + i as i32),
                        )
                    }
                    Some(LayerId::Host(HostLayer::Damage)) => {
                        // ASURFACE_TRANSACTION_TRANSPARENCY_TRANSLUCENT.
                        unsafe {
                            ASurfaceTransaction_setBufferTransparency(tx, handle, 1);
                        }
                        (
                            damage_layer.as_ref(),
                            damage_layer.is_some(),
                            host + HostLayer::Damage as i32,
                        )
                    }
                    Some(LayerId::Host(id)) => (None, layers.host.contains(&id), host + id as i32),
                };
                unsafe {
                    if visible != surface.visible {
                        ASurfaceTransaction_setVisibility(tx, handle, i8::from(visible));
                        surface.visible = visible;
                    }
                    if !visible {
                        if matches!(
                            surface.id,
                            Some(
                                LayerId::Video(_)
                                    | LayerId::VideoBackground(_)
                                    | LayerId::Window(_)
                                    | LayerId::Host(HostLayer::Damage)
                            )
                        ) {
                            ASurfaceTransaction_reparent(tx, handle, ptr::null_mut());
                            event.previous.push((handle as usize, None));
                        }
                        continue;
                    }
                    if surface.z != Some(z) {
                        ASurfaceTransaction_setZOrder(tx, handle, z);
                        surface.z = Some(z);
                    }
                    if let Some(layer) = layer
                        && Geometry::update(&mut surface.geometry, layer)
                    {
                        ASurfaceTransaction_setGeometry(
                            tx,
                            handle,
                            &if let Some([x, y, w, h]) = layer.source_uv {
                                Rect {
                                    x: (x * layer.crop.w as f32).round() as u32,
                                    y: (y * layer.crop.h as f32).round() as u32,
                                    w: (w * layer.crop.w as f32).round() as u32,
                                    h: (h * layer.crop.h as f32).round() as u32,
                                }
                                .into()
                            } else {
                                layer.crop.into()
                            },
                            &layer.dst.into(),
                            transform(layer.rotation),
                        );
                    }
                    let [r, g, b] = layers.background;
                    let color = [r, g, b, 1.];
                    if surface.id.is_none() && surface.color != Some(color) {
                        let [r, g, b] = layers.background;
                        ASurfaceTransaction_setColor(tx, handle, r, g, b, 1.0, dataspace(None));
                        if surface.geometry.is_none() {
                            ASurfaceTransaction_setGeometry(
                                tx,
                                handle,
                                &self.bounds.into(),
                                &self.bounds.into(),
                                0,
                            );
                            surface.geometry =
                                Some(Geometry(self.bounds, self.bounds, Rotation::None, None));
                        }
                        surface.color = Some(color);
                    }
                }
            }
            for acquired in images.iter_mut() {
                let state = self
                    .surfaces
                    .iter_mut()
                    .find(|s| s.id == Some(acquired.layer))
                    .expect("image layer exists");
                let surface = state.handle.as_ptr();
                let Export::AndroidHardwareBuffer(buffer, _) = acquired.image.export() else {
                    panic!("Android presentable buffer");
                };
                let buffer = buffer.as_ptr();
                let fd = acquired
                    .image
                    .acquire_fence()
                    .map_or(-1, |f| f.into_fd().into_raw_fd());
                unsafe {
                    ASurfaceTransaction_setBuffer(tx, surface, buffer, fd);
                    let dataspace = dataspace(acquired.image.color());
                    if state.dataspace != dataspace {
                        ASurfaceTransaction_setBufferDataSpace(tx, surface, dataspace);
                        state.dataspace = dataspace;
                    }
                }
                let layer = match acquired.layer {
                    LayerId::Base => &layers.base,
                    LayerId::Video(id) => &layers.video.iter().find(|(v, _)| *v == id).unwrap().1,
                    LayerId::Window(id) => {
                        &layers.windows.iter().find(|(w, _)| *w == id).unwrap().1
                    }
                    LayerId::VideoBackground(_) => unreachable!("solid layer has no image"),
                    LayerId::Host(HostLayer::Damage) => damage_layer.as_ref().unwrap(),
                    LayerId::Host(_) => panic!("host content is not implemented"),
                };
                let size = acquired.image.image().desc().size;
                // Pooled output has already been tiled by the display plan.
                let tile = if acquired.layer == LayerId::Base && layer.source == Source::Base {
                    acquired.image.damage_granularity()
                } else {
                    (1, 1)
                };
                buffer_damage(
                    &layer.damage,
                    (size.width, size.height),
                    tile,
                    &mut self.rects,
                );
                unsafe {
                    ASurfaceTransaction_setDamageRegion(
                        tx,
                        surface,
                        self.rects.as_ptr(),
                        self.rects.len() as u32,
                    );
                }
                event.previous.push((surface as usize, None));
                self.held.push((surface as usize, serial, acquired.layer));
            }
            let order = event.order;
            self.tracker.on_submit(order, serial, Instant::now());
            self.inbox.track_submit(order);
            unsafe {
                ASurfaceTransaction_setDesiredPresentTime(tx, self.clock.ns(at));
            }
            Self::apply(tx, event);
            // Applied transactions retain their controls through completion.
            self.surfaces.retain(|s| {
                let keep = s.visible
                    || !matches!(
                        s.id,
                        Some(
                            LayerId::Video(_)
                                | LayerId::VideoBackground(_)
                                | LayerId::Window(_)
                                | LayerId::Host(HostLayer::Damage)
                        )
                    );
                if !keep {
                    unsafe {
                        ASurfaceControl_release(s.handle.as_ptr());
                    }
                }
                keep
            });
            Ok(())
        }
        fn drain(&mut self, presented: &mut Vec<Presented>, released: &mut Vec<Released>) {
            loop {
                let stale = {
                    let mut ready = self.inbox.ready.lock().unwrap();
                    ready
                        .iter()
                        .position(|e| e.order <= self.drained)
                        .map(|i| ready.remove(i).unwrap())
                };
                let Some(mut event) = stale else {
                    break;
                };
                self.release_previous(&mut event, released);
                event.present = None;
                self.free.push_back(event);
            }
            loop {
                let event = {
                    let mut ready = self.inbox.ready.lock().unwrap();
                    ready
                        .iter()
                        .position(|e| e.order == self.drained + 1)
                        .or_else(|| {
                            (!self.tracker.contains(self.drained + 1))
                                .then(|| {
                                    ready
                                        .iter()
                                        .enumerate()
                                        .filter(|(_, e)| e.order > self.drained)
                                        .min_by_key(|(_, e)| e.order)
                                        .map(|(i, _)| i)
                                })
                                .flatten()
                        })
                        .map(|i| ready.remove(i).unwrap())
                };
                let Some(mut event) = event else {
                    break;
                };
                self.drained = event.order;
                self.tracker.on_complete(event.order);
                self.release_previous(&mut event, released);
                self.pending.push_back(event);
            }
            let now = Instant::now();
            match self.tracker.poll(now) {
                StallAction::Idle => {}
                StallAction::Wait(delay) => {
                    self.inbox.ensure_watchdog(delay);
                }
                StallAction::Nudge(next) => {
                    self.nudge();
                    self.inbox.rearm_watchdog(Some(next));
                }
                StallAction::Lost {
                    order,
                    serial,
                    next_wait,
                } => {
                    self.drained = self.drained.max(order);
                    self.inbox.track_complete(order);
                    self.inbox.rearm_watchdog(next_wait);
                    let held_pairs: Vec<(usize, u64)> =
                        self.held.iter().map(|(s, n, _)| (*s, *n)).collect();
                    let live_surfaces: Vec<usize> = self
                        .surfaces
                        .iter()
                        .map(|s| s.handle.as_ptr() as usize)
                        .collect();
                    for idx in lost_release_indices(&held_pairs, &live_surfaces, serial) {
                        let (_, released_serial, layer) = self.held.swap_remove(idx);
                        released.push(Released {
                            serial: released_serial,
                            layer,
                            fence: None,
                        });
                    }
                    presented.push(Presented {
                        serial,
                        latched: Some(now),
                        shown: None,
                    });
                }
            }
            // Keep unsignaled present fences and report their shown time on a
            // later drain. Latch reports and shown updates are oldest first.
            for event in &mut self.pending {
                let signaled = match &event.present {
                    Some(fd) => signal_time(fd, &mut self.fences),
                    None => Some(None),
                };
                let shown = signaled.flatten().map(|ns| self.clock.instant(ns));
                if !event.reported || shown.is_some() {
                    presented.push(Presented {
                        serial: event.serial,
                        // A transaction replaced before latching reports none.
                        latched: (event.latch > 0).then(|| self.clock.instant(event.latch)),
                        shown,
                    });
                    event.reported = true;
                }
                if signaled.is_some() {
                    event.present = None;
                }
            }
            let mut i = 0;
            while i < self.pending.len() {
                if self.pending[i].present.is_none() {
                    self.free.push_back(self.pending.remove(i).unwrap());
                } else {
                    i += 1;
                }
            }
        }
    }
    impl Drop for SurfaceCompositor {
        fn drop(&mut self) {
            self.detach();
            if let Some(thread) = self.signal_thread.take() {
                self.inbox.owner.get().unwrap().stop();
                thread.join().unwrap();
            }
            unsafe {
                ASurfaceControl_release(self.parent.as_ptr());
                ndk_sys::ANativeWindow_release(self.window.as_ptr());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Region, Source};

    // spec: AND-APP-10, GFX-REC-5
    #[test]
    fn direct_buffer_damage_uses_tiles_without_changing_logical_damage() {
        let size = (97, 51);
        let mut damage = Region::empty(size);
        let mut rects = Vec::<adv_gpu::Rect>::new();
        damage.add(adv_gpu::Rect {
            x: 94,
            y: 40,
            w: 3,
            h: 1,
        });
        buffer_damage(&damage, size, (32, 32), &mut rects);
        assert_eq!(
            rects,
            [adv_gpu::Rect {
                x: 64,
                y: 32,
                w: 33,
                h: 19
            }]
        );
        assert_eq!(damage.area(), 9 * 8);
        buffer_damage(&damage, (80, 40), (32, 32), &mut rects);
        assert_eq!(
            rects,
            [adv_gpu::Rect {
                x: 0,
                y: 0,
                w: 80,
                h: 40
            }]
        );
        damage.clear();
        buffer_damage(&damage, size, (32, 32), &mut rects);
        assert!(rects.is_empty());
    }

    #[test]
    fn transforms() {
        assert_eq!(
            [
                Rotation::None,
                Rotation::Quarter,
                Rotation::Half,
                Rotation::ThreeQuarters
            ]
            .map(transform),
            [0, 4, 3, 7]
        );
    }
    #[test]
    fn geometry_diff() {
        let mut last = None;
        let rect = Rect {
            x: 0,
            y: 0,
            w: 64,
            h: 32,
        };
        let mut layer = Layer {
            source_uv: None,
            source: Source::Base,
            crop: rect,
            dst: rect,
            rotation: Rotation::None,
            nearest: false,
            damage: Region::whole((32, 32)),
        };
        assert!(Geometry::update(&mut last, &layer));
        assert!(!Geometry::update(&mut last, &layer));
        layer.damage = Region::empty((32, 32));
        layer.nearest = true;
        assert!(!Geometry::update(&mut last, &layer));
        layer.crop.x = 1;
        assert!(Geometry::update(&mut last, &layer));
        layer.dst.w = 128;
        assert!(Geometry::update(&mut last, &layer));
        layer.rotation = Rotation::Quarter;
        assert!(Geometry::update(&mut last, &layer));
    }
    #[cfg(unix)]
    #[test]
    fn previous_release_matches_surface_before_serial() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let mut history = vec![(10, 1), (20, 2), (10, 4), (10, 7)];
        let mut images = vec![101, 202, 104, 107];
        assert!(release_indices(history.iter().copied(), 10, 1).is_empty());
        assert!(release_indices(history.iter().copied(), 30, 9).is_empty());
        for (surface, serial, fence, expected) in [(10, 4, read, 101), (20, 5, write, 202)] {
            let fd = fence.as_raw_fd();
            let indices = release_indices(history.iter().copied(), surface, serial);
            assert_eq!(indices.len(), 1);
            let i = indices[0];
            history.swap_remove(i);
            let released = (images.swap_remove(i), fence);
            assert_eq!(released.0, expected);
            assert_eq!(released.1.as_raw_fd(), fd);
            assert_ne!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
        }
        assert_eq!(
            images[release_indices(history.iter().copied(), 10, 7)[0]],
            104
        );
        // If an earlier callback was lost, a newer completion releases all
        // superseded buffers on that surface newest-first so none leak.
        let history = [(10, 1), (10, 4), (10, 7)];
        assert_eq!(release_indices(history.iter().copied(), 10, 7), vec![1, 0]);
    }
    // spec: AND-APP-10, HOST-VIEW-11
    #[test]
    fn callback_tracker_stays_idle_for_healthy_frames_and_recovers_stalled_transactions() {
        let mut tracker = CallbackTracker::default();
        let t0 = Instant::now();
        assert_eq!(tracker.poll(t0), StallAction::Idle);

        // Healthy modern device (or 1 FPS game): latches well before NUDGE_INTERVAL
        // and immediately returns to Idle with zero background nudges.
        tracker.on_submit(1, 10, t0);
        assert!(tracker.contains(1));
        assert!(matches!(
            tracker.poll(t0 + Duration::from_millis(16)),
            StallAction::Wait(_)
        ));
        tracker.on_complete(1);
        assert!(!tracker.contains(1));
        assert_eq!(
            tracker.poll(t0 + Duration::from_secs(10)),
            StallAction::Idle
        );

        // Stalled older compositor: nudges at NUDGE_INTERVAL and declares the
        // missing callback lost once LOST_AFTER elapses.
        let t1 = t0 + Duration::from_secs(10);
        tracker.on_submit(2, 11, t1);
        assert!(matches!(
            tracker.poll(t1 + NUDGE_INTERVAL),
            StallAction::Nudge(_)
        ));
        assert!(matches!(
            tracker.poll(t1 + NUDGE_INTERVAL + Duration::from_millis(10)),
            StallAction::Wait(_)
        ));
        assert!(matches!(
            tracker.poll(t1 + NUDGE_INTERVAL * 2),
            StallAction::Nudge(_)
        ));
        assert_eq!(
            tracker.poll(t1 + LOST_AFTER),
            StallAction::Lost {
                order: 2,
                serial: 11,
                next_wait: None,
            }
        );
        assert_eq!(tracker.poll(t1 + LOST_AFTER), StallAction::Idle);

        tracker.on_submit(3, 12, t1 + LOST_AFTER);
        tracker.clear();
        assert_eq!(tracker.poll(t1 + LOST_AFTER * 2), StallAction::Idle);
    }
    // spec: AND-APP-10, HOST-VIEW-11
    #[test]
    fn lost_release_frees_superseded_and_removed_buffers_without_starving_pool() {
        const BASE: usize = 10;
        const VIDEO: usize = 20;
        const DEAD_WINDOW: usize = 30;
        let live = [BASE, VIDEO];

        // Superseded base buffer and detached window buffer release; the newest
        // base buffer and a still-live retained video buffer stay held.
        let mut held = vec![(BASE, 1), (VIDEO, 1), (DEAD_WINDOW, 1), (BASE, 2)];
        let indices = lost_release_indices(&held, &live, 2);
        let mut released_entries = Vec::new();
        for idx in indices {
            released_entries.push(held.swap_remove(idx));
        }
        released_entries.sort_unstable();
        assert_eq!(released_entries, vec![(BASE, 1), (DEAD_WINDOW, 1)]);
        held.sort_unstable();
        assert_eq!(held, vec![(BASE, 2), (VIDEO, 1)]);

        // A late `onComplete` for the lost serial (2) finds nothing left to
        // release for BASE, preventing any double-release panic in Display.
        assert!(release_indices(held.iter().copied(), BASE, 2).is_empty());

        // Across consecutive lost callbacks, held buffers on BASE stay capped
        // at <= 2 so the 3-slot PresentPool can never deadlock.
        let mut base_held = Vec::new();
        for serial in 1..=6u64 {
            base_held.push((BASE, serial));
            assert!(
                base_held.len() <= 2,
                "PresentPool (3 slots) would starve at serial {serial}: {base_held:?}"
            );
            for idx in lost_release_indices(&base_held, &[BASE], serial) {
                base_held.swap_remove(idx);
            }
            assert_eq!(base_held, vec![(BASE, serial)]);
        }
    }
}
