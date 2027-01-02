use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

#[cfg(unix)]
mod os {
    use super::*;
    const EMPTY: u32 = 0;
    const WRITING: u32 = 1;
    const READY: u32 = 2;
    const DRAINING: u32 = 3;
    const DRAINING_PENDING: u32 = 4;

    pub struct Handle {
        read: i32,
        write: i32,
        #[cfg(target_vendor = "apple")]
        queue: i32,
        /// Coalesces concurrent signals so redundant wakes cost zero syscalls
        /// while keeping the pipe readable whenever a wake is pending for
        /// external `as_raw_fd()` watchers.
        state: AtomicU32,
    }
    impl Handle {
        pub fn new() -> std::io::Result<Self> {
            let mut fds = [-1; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let handle = Self {
                read: fds[0],
                write: fds[1],
                #[cfg(target_vendor = "apple")]
                queue: unsafe { libc::kqueue() },
                state: AtomicU32::new(EMPTY),
            };
            #[cfg(target_vendor = "apple")]
            {
                if handle.queue < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let event = libc::kevent {
                    ident: handle.read as libc::uintptr_t,
                    filter: libc::EVFILT_READ,
                    flags: libc::EV_ADD,
                    fflags: 0,
                    data: 0,
                    udata: std::ptr::null_mut(),
                };
                if unsafe { libc::fcntl(handle.queue, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
                    || unsafe {
                        libc::kevent(
                            handle.queue,
                            &event,
                            1,
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null(),
                        )
                    } < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
            }
            for fd in fds {
                if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0
                    || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(handle)
        }
        pub fn raw(&self) -> i32 {
            self.read
        }
        pub fn signal(&self) {
            // Order producer payload writes before checking an already-pending
            // wake state (StoreLoad barrier on weak memory models).
            std::sync::atomic::fence(Ordering::SeqCst);
            let mut state = self.state.load(Ordering::Acquire);
            loop {
                match state {
                    READY | WRITING | DRAINING_PENDING => return,
                    EMPTY => match self.state.compare_exchange_weak(
                        EMPTY,
                        WRITING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            unsafe {
                                libc::write(self.write, [1u8].as_ptr().cast(), 1);
                            }
                            self.state.store(READY, Ordering::Release);
                            return;
                        }
                        Err(actual) => state = actual,
                    },
                    DRAINING => match self.state.compare_exchange_weak(
                        DRAINING,
                        DRAINING_PENDING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(actual) => state = actual,
                    },
                    _ => unreachable!(),
                }
            }
        }
        fn drain_pipe(&self) {
            let mut bytes = [0u8; 256];
            unsafe {
                while libc::read(self.read, bytes.as_mut_ptr().cast(), bytes.len())
                    == bytes.len() as isize
                {}
            }
            if self
                .state
                .compare_exchange(DRAINING, EMPTY, Ordering::SeqCst, Ordering::Acquire)
                .is_err()
            {
                // A producer signaled during draining (`DRAINING_PENDING`).
                // Restore the pipe byte so `as_raw_fd()` and the next `wait`
                // observe it.
                unsafe {
                    libc::write(self.write, [1u8].as_ptr().cast(), 1);
                }
                self.state.store(READY, Ordering::Release);
            }
        }
        fn try_drain(&self, wait_for_writer: bool) -> bool {
            let mut spins = 0u32;
            loop {
                match self.state.load(Ordering::Acquire) {
                    EMPTY => return false,
                    WRITING if !wait_for_writer => return false,
                    READY => {
                        if self
                            .state
                            .compare_exchange(READY, DRAINING, Ordering::SeqCst, Ordering::Acquire)
                            .is_ok()
                        {
                            self.drain_pipe();
                            return true;
                        }
                    }
                    WRITING | DRAINING | DRAINING_PENDING => {
                        spins = spins.saturating_add(1);
                        if spins < 64 {
                            std::hint::spin_loop();
                        } else {
                            std::thread::yield_now();
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
        pub fn wait(&self, timeout: Option<Duration>) -> std::io::Result<bool> {
            if timeout == Some(Duration::ZERO) {
                return Ok(self.try_drain(true));
            }
            if self.try_drain(false) {
                return Ok(true);
            }
            let started = std::time::Instant::now();
            loop {
                if self.try_drain(false) {
                    return Ok(true);
                }
                let remaining = timeout.map(|d| d.saturating_sub(started.elapsed()));
                if remaining == Some(Duration::ZERO) {
                    return Ok(self.try_drain(true));
                }
                #[cfg(not(target_vendor = "apple"))]
                let mut fd = libc::pollfd {
                    fd: self.read,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // Apple and Linux/Android take a nanosecond deadline: poll's
                // timeout rounds every short frame wait up by up to 1 ms. Keep
                // the pipe in the wait set: input/audio/compiler wakes must
                // interrupt even an indefinite deadline. EINTR retries use the
                // original monotonic start, never a fresh timeout. A null mask
                // leaves CPU fault/safepoint signal masks intact.
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let result = {
                    let timespec = remaining.map(|d| libc::timespec {
                        tv_sec: d.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
                        tv_nsec: d.subsec_nanos().into(),
                    });
                    unsafe {
                        libc::ppoll(
                            &mut fd,
                            1,
                            timespec.as_ref().map_or(std::ptr::null(), |t| t),
                            std::ptr::null(),
                        )
                    }
                };
                #[cfg(target_vendor = "apple")]
                let result = {
                    const TIMER_IDENT: libc::uintptr_t = 1;
                    // Short interactive/frame waits use a critical oneshot kqueue
                    // timer so macOS timer coalescing does not add 0.5-1+ ms jitter.
                    const CRITICAL_LIMIT: Duration = Duration::from_millis(100);
                    let delete_timer = || {
                        let delete = libc::kevent {
                            ident: TIMER_IDENT,
                            filter: libc::EVFILT_TIMER,
                            flags: libc::EV_DELETE,
                            fflags: 0,
                            data: 0,
                            udata: std::ptr::null_mut(),
                        };
                        unsafe {
                            libc::kevent(
                                self.queue,
                                &delete,
                                1,
                                std::ptr::null_mut(),
                                0,
                                std::ptr::null(),
                            );
                        }
                    };
                    match remaining {
                        Some(d) if !d.is_zero() && d <= CRITICAL_LIMIT => {
                            let timer = libc::kevent {
                                ident: TIMER_IDENT,
                                filter: libc::EVFILT_TIMER,
                                flags: libc::EV_ADD | libc::EV_ONESHOT,
                                fflags: libc::NOTE_NSECONDS | libc::NOTE_CRITICAL,
                                data: d.as_nanos() as libc::intptr_t,
                                udata: std::ptr::null_mut(),
                            };
                            let mut events = [std::mem::MaybeUninit::<libc::kevent>::uninit(); 2];
                            let n = unsafe {
                                libc::kevent(
                                    self.queue,
                                    &timer,
                                    1,
                                    events.as_mut_ptr().cast(),
                                    events.len() as libc::c_int,
                                    std::ptr::null(),
                                )
                            };
                            if n < 0 {
                                let error = std::io::Error::last_os_error();
                                delete_timer();
                                if error.kind() == std::io::ErrorKind::Interrupted {
                                    continue;
                                }
                                return Err(error);
                            }
                            let mut read_ready = false;
                            let mut timer_fired = false;
                            for event in &events[..n as usize] {
                                let event = unsafe { event.assume_init_ref() };
                                if event.filter == libc::EVFILT_READ {
                                    read_ready = true;
                                } else if event.filter == libc::EVFILT_TIMER {
                                    timer_fired = true;
                                }
                            }
                            if !timer_fired {
                                delete_timer();
                            }
                            if read_ready {
                                1
                            } else if timeout.is_some_and(|limit| started.elapsed() < limit) {
                                continue;
                            } else {
                                0
                            }
                        }
                        _ => {
                            let timespec = remaining.map(|d| libc::timespec {
                                tv_sec: d.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
                                tv_nsec: d.subsec_nanos().into(),
                            });
                            let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
                            unsafe {
                                libc::kevent(
                                    self.queue,
                                    std::ptr::null(),
                                    0,
                                    event.as_mut_ptr(),
                                    1,
                                    timespec.as_ref().map_or(std::ptr::null(), |t| t),
                                )
                            }
                        }
                    }
                };
                #[cfg(not(any(
                    target_os = "linux",
                    target_os = "android",
                    target_vendor = "apple"
                )))]
                let result = {
                    let ms = remaining.map_or(-1, |d| {
                        d.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
                    });
                    unsafe { libc::poll(&mut fd, 1, ms) }
                };
                if result == 0 {
                    return Ok(false);
                }
                if result < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if self.try_drain(true) {
                    return Ok(true);
                }
            }
        }
    }
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.read);
                libc::close(self.write);
                #[cfg(target_vendor = "apple")]
                libc::close(self.queue);
            }
        }
    }
}

/// A retained wake: signaling immediately before wait cannot be lost. All
/// execution-side producers clone this same event. There is one execution waiter.
#[derive(Clone)]
pub struct WakeEvent {
    handle: Arc<os::Handle>,
    interrupt: Arc<AtomicU32>,
    deliveries: Arc<Deliveries>,
}

#[derive(Default)]
struct Deliveries {
    generation: AtomicU64,
    frontend: AtomicBool,
}

impl WakeEvent {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            handle: Arc::new(os::Handle::new()?),
            interrupt: Arc::new(AtomicU32::new(0)),
            deliveries: Arc::new(Deliveries::default()),
        })
    }
    pub fn signal(&self) {
        self.deliveries.generation.fetch_add(1, Ordering::AcqRel);
        self.interrupt
            .fetch_or(crate::pending::INTERRUPT, Ordering::Release);
        self.notify();
    }
    /// Execution deliveries since creation, including repeated signals before a drain.
    pub fn generation(&self) -> u64 {
        self.deliveries.generation.load(Ordering::Acquire)
    }
    /// Request a return to the owner of a front end input queue.
    /// Publish the queue entry before signaling.
    pub fn signal_frontend(&self) {
        self.deliveries.frontend.store(true, Ordering::Release);
        self.signal();
    }
    /// A CPU interrupt can be consumed before the front end takes its input.
    pub fn frontend_pending(&self) -> bool {
        self.deliveries.frontend.load(Ordering::Acquire)
    }
    /// Called by the front end before it drains its queues.
    pub fn clear_frontend(&self) {
        if self.deliveries.frontend.load(Ordering::Acquire) {
            self.deliveries.frontend.swap(false, Ordering::AcqRel);
        }
    }
    /// Retain an OS wake without requesting a CPU safepoint exit. Read-only
    /// diagnostics use this so they cannot overtake an input's guest time slice.
    /// A previously requested interrupt remains pending.
    pub fn notify(&self) {
        self.handle.signal();
    }
    /// Submillisecond deadlines on Apple (kevent) and Linux/Android (ppoll).
    /// Other Unix hosts round up to poll's milliseconds.
    /// No spinning, timer-resolution changes or guest-clock advancement.
    pub fn wait(&self, timeout: Option<Duration>) -> std::io::Result<bool> {
        self.handle.wait(timeout)
    }
    /// Native/interpreted backedges may read this flag without reading a clock.
    pub fn interrupt_flag(&self) -> Arc<AtomicU32> {
        self.interrupt.clone()
    }
    /// Call before draining channels, never after: a concurrent new delivery
    /// must keep its interrupt until the next drain, including during guest work.
    pub fn take_interrupt(&self) -> bool {
        if self.interrupt.load(Ordering::Acquire) & crate::pending::INTERRUPT == 0 {
            return false;
        }
        self.interrupt
            .fetch_and(!crate::pending::INTERRUPT, Ordering::AcqRel)
            & crate::pending::INTERRUPT
            != 0
    }

    /// The pipe's read end, readable while a wake is pending, for a host
    /// event loop to watch. `wait` drains it.
    #[cfg(unix)]
    pub fn as_raw_fd(&self) -> i32 {
        self.handle.raw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn precise_deadline_preserves_notifications_and_never_expires_early() {
        let wake = WakeEvent::new().unwrap();
        wake.notify();
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(!wake.wait(Some(Duration::ZERO)).unwrap());
        for duration in [Duration::from_micros(250), Duration::from_micros(1667)] {
            let start = std::time::Instant::now();
            assert!(!wake.wait(Some(duration)).unwrap());
            assert!(start.elapsed() >= duration);
        }
        let signal = wake.clone();
        let producer = std::thread::spawn(move || signal.signal());
        assert!(wake.wait(None).unwrap());
        producer.join().unwrap();
        assert!(wake.take_interrupt());
        assert!(!wake.wait(Some(Duration::ZERO)).unwrap());
    }
    #[test]
    fn wake_before_wait_is_retained_and_cross_thread_signal_interrupts_wait() {
        let wake = WakeEvent::new().unwrap();
        wake.signal();
        assert_ne!(wake.interrupt_flag().load(Ordering::Acquire), 0);
        assert!(wake.take_interrupt());
        assert!(!wake.take_interrupt());
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(!wake.wait(Some(Duration::ZERO)).unwrap());
        let signal = wake.clone();
        let producer = std::thread::spawn(move || signal.signal());
        assert!(wake.wait(Some(Duration::from_secs(2))).unwrap());
        producer.join().unwrap();
    }
    #[test]
    fn notification_wakes_a_waiter_without_creating_or_clearing_interrupts() {
        let wake = WakeEvent::new().unwrap();
        wake.notify();
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert_eq!(wake.interrupt_flag().load(Ordering::Acquire), 0);
        let notify = wake.clone();
        let producer = std::thread::spawn(move || notify.notify());
        assert!(wake.wait(Some(Duration::from_secs(2))).unwrap());
        producer.join().unwrap();
        assert!(!wake.take_interrupt());
        wake.signal();
        wake.notify();
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(wake.take_interrupt());
        assert!(!wake.wait(Some(Duration::ZERO)).unwrap());
    }

    #[test]
    fn front_end_delivery_survives_the_session_consuming_its_interrupt() {
        let wake = WakeEvent::new().unwrap();
        wake.signal();
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(wake.take_interrupt());
        assert!(!wake.frontend_pending());
        wake.notify();
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(!wake.take_interrupt());
        assert!(!wake.frontend_pending());
        let generation = wake.generation();
        wake.signal_frontend();
        assert_eq!(wake.generation(), generation + 1);
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(wake.take_interrupt());
        assert!(wake.frontend_pending());
        wake.clear_frontend();
        assert!(!wake.frontend_pending());
        assert!(!wake.take_interrupt());
    }

    #[test]
    fn deadline_expiry_and_early_wake_do_not_leave_a_stale_timer() {
        let wake = WakeEvent::new().unwrap();
        assert!(!wake.wait(Some(Duration::from_millis(1))).unwrap());
        assert!(!wake.take_interrupt());
        wake.notify();
        assert!(wake.wait(Some(Duration::from_secs(2))).unwrap());
        assert!(!wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(!wake.wait(Some(Duration::from_millis(1))).unwrap());
        wake.signal();
        assert!(wake.wait(None).unwrap());
        assert!(wake.take_interrupt());
    }

    #[test]
    fn independent_waiting_threads_have_independent_deadlines() {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let wake = WakeEvent::new().unwrap();
                    for _ in 0..8 {
                        assert!(!wake.wait(Some(Duration::from_millis(1))).unwrap());
                        wake.notify();
                        assert!(wake.wait(Some(Duration::from_millis(20))).unwrap());
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[test]
    fn coalesced_signals_drain_cleanly_and_never_lose_concurrent_wakes() {
        let wake = WakeEvent::new().unwrap();
        for _ in 0..1024 {
            wake.signal();
        }
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(!wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(wake.take_interrupt());
        assert!(!wake.take_interrupt());

        let published = Arc::new(AtomicU64::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let producers: Vec<_> = (0..4)
            .map(|_| {
                let wake = wake.clone();
                let published = published.clone();
                std::thread::spawn(move || {
                    for _ in 0..2_000 {
                        published.fetch_add(1, Ordering::Release);
                        wake.notify();
                    }
                })
            })
            .collect();
        let stopper_wake = wake.clone();
        let stopper_done = done.clone();
        let joiner = std::thread::spawn(move || {
            for p in producers {
                p.join().unwrap();
            }
            stopper_done.store(true, Ordering::Release);
            stopper_wake.notify();
        });
        let mut seen = 0;
        loop {
            let now = published.load(Ordering::Acquire);
            if now != seen {
                seen = now;
                continue;
            }
            if done.load(Ordering::Acquire) {
                seen = published.load(Ordering::Acquire);
                break;
            }
            assert!(wake.wait(Some(Duration::from_secs(5))).unwrap());
        }
        joiner.join().unwrap();
        assert_eq!(seen, 8_000);
        let _ = wake.wait(Some(Duration::ZERO)).unwrap();
        assert!(!wake.wait(Some(Duration::ZERO)).unwrap());
    }
}
