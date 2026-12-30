//! Shared macOS AppKit / CoreFoundation host run-loop and App Nap plumbing
//! used by both Win32 (`session.rs`) and Win64 (`win64.rs`) windowed hosts.

use objc2::{MainThreadMarker, rc::Retained, runtime::ProtocolObject};
use objc2_app_kit::NSApplication;
use objc2_core_foundation::{
    CFAbsoluteTimeGetCurrent, CFFileDescriptor, CFFileDescriptorContext, CFOptionFlags, CFRetained,
    CFRunLoop, CFRunLoopSource, CFRunLoopTimer, CFRunLoopTimerContext,
    kCFFileDescriptorReadCallBack, kCFRunLoopCommonModes,
};
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};
use std::{
    ffi::c_void,
    io,
    os::fd::RawFd,
    time::{Duration, Instant},
};

/// Keeps macOS App Nap from throttling guest execution or audio playback while
/// the game window is obscured, static, or in the background.
pub(crate) struct AppNapGuard {
    activity: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl AppNapGuard {
    pub(crate) fn begin_guest_execution() -> Self {
        let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            &NSString::from_str("Guest execution and audio playback"),
        );
        Self { activity }
    }
}

impl Drop for AppNapGuard {
    fn drop(&mut self) {
        // SAFETY: `self.activity` was returned by `beginActivityWithOptions_reason`
        // and has not been ended yet.
        unsafe {
            NSProcessInfo::processInfo().endActivity(&self.activity);
        }
    }
}

/// Stops `NSApplication::run()` and posts an application-defined wake event so
/// AppKit exits the event loop immediately rather than waiting for the next
/// user input event.
pub(crate) fn stop_app_run_loop(app: &NSApplication) {
    app.stop(None);
    if let Some(event) = crate::window::macos::wake_event() {
        app.postEvent_atStart(&event, false);
    }
}

/// Timer cadence for [`RunLoopBridge`].
pub(crate) enum TimerSchedule {
    /// Armed on demand via [`set_timer_deadline`].
    OnDemand,
    /// Repeating fixed interval (e.g. 20 ms to keep CoreAudio driven while the
    /// guest screen is static).
    Repeating(Duration),
}

/// RAII registration of a wake-pipe [`CFFileDescriptor`] and a
/// [`CFRunLoopTimer`] on the main [`CFRunLoop`] in `kCFRunLoopCommonModes`.
pub(crate) struct RunLoopBridge {
    descriptor: CFRetained<CFFileDescriptor>,
    source: CFRetained<CFRunLoopSource>,
    timer: CFRetained<CFRunLoopTimer>,
}

impl RunLoopBridge {
    /// Registers `raw_fd` and a timer on the main run loop.
    ///
    /// # Safety
    /// `info` and `raw_fd` must remain valid for `on_wake` and `on_timer` until
    /// this [`RunLoopBridge`] is dropped. CoreFoundation does not take ownership
    /// of `raw_fd`.
    pub(crate) unsafe fn attach(
        raw_fd: RawFd,
        info: *mut c_void,
        on_wake: unsafe extern "C-unwind" fn(*mut CFFileDescriptor, CFOptionFlags, *mut c_void),
        on_timer: unsafe extern "C-unwind" fn(*mut CFRunLoopTimer, *mut c_void),
        schedule: TimerSchedule,
    ) -> Result<Self, String> {
        let fd_context = CFFileDescriptorContext {
            version: 0,
            info,
            retain: None,
            release: None,
            copyDescription: None,
        };
        let descriptor =
            unsafe { CFFileDescriptor::new(None, raw_fd, false, Some(on_wake), &fd_context) }
                .ok_or("CFFileDescriptorCreate failed")?;
        let source = CFFileDescriptor::new_run_loop_source(None, Some(&descriptor), 0)
            .ok_or("CFFileDescriptorCreateRunLoopSource failed")?;

        let (fire_date, interval) = match schedule {
            TimerSchedule::OnDemand => (f64::MAX, f64::MAX),
            TimerSchedule::Repeating(period) => {
                let secs = period.as_secs_f64();
                (CFAbsoluteTimeGetCurrent() + secs, secs)
            }
        };
        let mut timer_context = CFRunLoopTimerContext {
            version: 0,
            info,
            retain: None,
            release: None,
            copyDescription: None,
        };
        let timer = unsafe {
            CFRunLoopTimer::new(
                None,
                fire_date,
                interval,
                0,
                0,
                Some(on_timer),
                &mut timer_context,
            )
        }
        .ok_or("CFRunLoopTimerCreate failed")?;

        let run_loop = CFRunLoop::main().ok_or("no main run loop")?;
        run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        run_loop.add_timer(Some(&timer), unsafe { kCFRunLoopCommonModes });
        descriptor.enable_call_backs(kCFFileDescriptorReadCallBack);

        Ok(Self {
            descriptor,
            source,
            timer,
        })
    }

    pub(crate) fn timer(&self) -> CFRetained<CFRunLoopTimer> {
        self.timer.clone()
    }
}

impl Drop for RunLoopBridge {
    fn drop(&mut self) {
        self.timer.invalidate();
        self.descriptor.invalidate();
        self.source.invalidate();
    }
}

/// Re-arms an on-demand [`CFRunLoopTimer`] for `next`, or disarms it (`f64::MAX`)
/// when `None`.
pub(crate) fn set_timer_deadline(timer: &CFRunLoopTimer, next: Option<Instant>) {
    if !timer.is_valid() {
        return;
    }
    let date = next.map_or(f64::MAX, |next| {
        CFAbsoluteTimeGetCurrent() + next.saturating_duration_since(Instant::now()).as_secs_f64()
    });
    timer.set_next_fire_date(date);
}

/// Runs `NSApplication::run()` on the main thread until `tick()` returns
/// `Ok(true)` (finished) or `Err(...)`, waking on `wake` and on a repeating
/// `poll_interval` timer while holding an [`AppNapGuard`].
pub(crate) fn run_modal_loop(
    wake: &crate::window::WakeEvent,
    poll_interval: Duration,
    mut tick: impl FnMut() -> Result<bool, String>,
) -> io::Result<()> {
    unsafe extern "C-unwind" fn dispatch(
        fd: *mut CFFileDescriptor,
        _: CFOptionFlags,
        info: *mut c_void,
    ) {
        // SAFETY: installed only on the main loop. Read callbacks are one-shot
        // and stay disabled until the mutable borrow ends.
        let again = unsafe { &mut *info.cast::<&mut dyn FnMut() -> bool>() }();
        if again {
            unsafe { &*fd }.enable_call_backs(kCFFileDescriptorReadCallBack);
        }
    }

    unsafe extern "C-unwind" fn timer_dispatch(timer: *mut CFRunLoopTimer, info: *mut c_void) {
        // SAFETY: installed only on the main run loop, serialized with `dispatch`.
        let again = unsafe { &mut *info.cast::<&mut dyn FnMut() -> bool>() }();
        if !again {
            unsafe { &*timer }.invalidate();
        }
    }

    let main =
        MainThreadMarker::new().ok_or_else(|| io::Error::other("AppKit needs the main thread"))?;
    let app = NSApplication::sharedApplication(main);
    let _activity = AppNapGuard::begin_guest_execution();
    let mut result = None;
    let mut callback: &mut dyn FnMut() -> bool = &mut || {
        if result.is_some() {
            return false;
        }
        let state = wake
            .wait(Some(Duration::ZERO))
            .and_then(|_| tick().map_err(io::Error::other));
        if matches!(state, Ok(false)) {
            return true;
        }
        result = Some(state.map(|_| ()));
        stop_app_run_loop(&app);
        false
    };
    let info = std::ptr::from_mut(&mut callback).cast::<c_void>();
    // SAFETY: `callback` and `wake` outlive `bridge`, which is dropped before
    // returning from this function.
    let bridge = unsafe {
        RunLoopBridge::attach(
            wake.as_raw_fd(),
            info,
            dispatch,
            timer_dispatch,
            TimerSchedule::Repeating(poll_interval),
        )
    }
    .map_err(io::Error::other)?;
    wake.signal();
    app.run();
    drop(bridge);
    result.unwrap_or_else(|| Err(io::Error::other("AppKit stopped before guest finished")))
}
