use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

#[cfg(unix)]
fn write_wake_byte(fd: i32) -> bool {
    let byte = 1u8;
    loop {
        let rc = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
        if rc > 0 {
            return true;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => continue,
            // A full non-blocking pipe already retains unread wake bytes.
            Some(libc::EAGAIN) => return true,
            #[cfg(not(target_os = "linux"))]
            Some(err) if err == libc::EWOULDBLOCK => return true,
            _ => return false,
        }
    }
}

#[cfg(unix)]
fn drain_wake_pipe(fd: i32) {
    let mut bytes = [0u8; 256];
    loop {
        let rc = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
        if rc == bytes.len() as isize {
            continue;
        }
        if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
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
                state: AtomicU32::new(EMPTY),
            };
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
                            let next = if write_wake_byte(self.write) {
                                READY
                            } else {
                                EMPTY
                            };
                            self.state.store(next, Ordering::Release);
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
            drain_wake_pipe(self.read);
            if self
                .state
                .compare_exchange(DRAINING, EMPTY, Ordering::SeqCst, Ordering::Acquire)
                .is_err()
            {
                // A producer signaled during draining (`DRAINING_PENDING`).
                // Restore the pipe byte so `as_raw_fd()` and the next `wait`
                // observe it.
                let next = if write_wake_byte(self.write) {
                    READY
                } else {
                    EMPTY
                };
                self.state.store(next, Ordering::Release);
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
                let mut fd = libc::pollfd {
                    fd: self.read,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // Linux/Android take a nanosecond deadline: poll's timeout
                // rounds every short frame wait up by up to 1 ms. Keep the
                // pipe in the wait set: input/audio/compiler wakes must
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
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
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
            }
        }
    }
}

#[cfg(target_vendor = "apple")]
mod os {
    use super::*;
    use std::sync::OnceLock;

    const STATE_MASK: u32 = 0x7;
    const EMPTY: u32 = 0;
    const SIGNALED: u32 = 1;
    const SLEEPING: u32 = 2;
    const PIPE_INIT: u32 = 1 << 3;
    const PIPE_READY: u32 = 1 << 4;

    const PIPE_EMPTY: u32 = 0;
    const PIPE_WRITING: u32 = 1;
    const PIPE_SIGNALED: u32 = 2;
    const PIPE_DRAINING: u32 = 3;
    const PIPE_DRAINING_PENDING: u32 = 4;

    const TIMER_IDENT: libc::uintptr_t = 1;
    const USER_IDENT: libc::uintptr_t = 2;
    // Frame-paced and short interactive waits use a critical oneshot kqueue
    // timer so macOS timer coalescing does not add 0.5-2 ms jitter; longer
    // outer-slice sleeps use coalesced `kevent` timespec timeouts.
    const CRITICAL_LIMIT: Duration = Duration::from_millis(100);
    // Avoid re-arming a second hardware timer interrupt when a critical timer
    // wakes a few microseconds before `Instant::now()` reaches `limit`.
    const EARLY_TIMER_SPIN_LIMIT: Duration = Duration::from_micros(50);

    struct Pipe {
        read: i32,
        write: i32,
        state: AtomicU32,
    }

    impl Pipe {
        fn new() -> std::io::Result<Self> {
            let mut fds = [-1; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let pipe = Self {
                read: fds[0],
                write: fds[1],
                state: AtomicU32::new(PIPE_EMPTY),
            };
            for fd in fds {
                if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0
                    || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(pipe)
        }

        fn signal(&self) {
            std::sync::atomic::fence(Ordering::SeqCst);
            let mut state = self.state.load(Ordering::Acquire);
            loop {
                match state {
                    PIPE_SIGNALED | PIPE_WRITING | PIPE_DRAINING_PENDING => return,
                    PIPE_EMPTY => match self.state.compare_exchange_weak(
                        PIPE_EMPTY,
                        PIPE_WRITING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            let next = if write_wake_byte(self.write) {
                                PIPE_SIGNALED
                            } else {
                                PIPE_EMPTY
                            };
                            self.state.store(next, Ordering::Release);
                            return;
                        }
                        Err(actual) => state = actual,
                    },
                    PIPE_DRAINING => match self.state.compare_exchange_weak(
                        PIPE_DRAINING,
                        PIPE_DRAINING_PENDING,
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
            drain_wake_pipe(self.read);
            if self
                .state
                .compare_exchange(
                    PIPE_DRAINING,
                    PIPE_EMPTY,
                    Ordering::SeqCst,
                    Ordering::Acquire,
                )
                .is_err()
            {
                let next = if write_wake_byte(self.write) {
                    PIPE_SIGNALED
                } else {
                    PIPE_EMPTY
                };
                self.state.store(next, Ordering::Release);
            }
        }

        fn try_drain(&self, wait_for_writer: bool) -> bool {
            let mut spins = 0u32;
            loop {
                match self.state.load(Ordering::Acquire) {
                    PIPE_EMPTY => return false,
                    PIPE_WRITING if !wait_for_writer => return false,
                    PIPE_SIGNALED => {
                        if self
                            .state
                            .compare_exchange(
                                PIPE_SIGNALED,
                                PIPE_DRAINING,
                                Ordering::SeqCst,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            self.drain_pipe();
                            return true;
                        }
                    }
                    PIPE_WRITING | PIPE_DRAINING | PIPE_DRAINING_PENDING => {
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
    }

    impl Drop for Pipe {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.read);
                libc::close(self.write);
            }
        }
    }

    pub struct Handle {
        queue: i32,
        /// Lock-free wake state. Internal wakes use `EVFILT_USER` and issue
        /// zero syscalls when the waiter is not parked in `kevent`; external
        /// `as_raw_fd()` watchers lazily export a nonblocking pipe.
        state: AtomicU32,
        pipe: OnceLock<Pipe>,
    }

    impl Handle {
        pub fn new() -> std::io::Result<Self> {
            let queue = unsafe { libc::kqueue() };
            if queue < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let handle = Self {
                queue,
                state: AtomicU32::new(EMPTY),
                pipe: OnceLock::new(),
            };
            let user = libc::kevent {
                ident: USER_IDENT,
                filter: libc::EVFILT_USER,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            if unsafe { libc::fcntl(handle.queue, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
                || unsafe {
                    libc::kevent(
                        handle.queue,
                        &user,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                } < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(handle)
        }

        fn trigger_user(&self) {
            let trigger = libc::kevent {
                ident: USER_IDENT,
                filter: libc::EVFILT_USER,
                flags: 0,
                fflags: libc::NOTE_TRIGGER,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            loop {
                let rc = unsafe {
                    libc::kevent(
                        self.queue,
                        &trigger,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if rc >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    return;
                }
            }
        }

        fn delete_timer(&self) {
            let delete = libc::kevent {
                ident: TIMER_IDENT,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_DELETE,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            loop {
                let rc = unsafe {
                    libc::kevent(
                        self.queue,
                        &delete,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if rc >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    return;
                }
            }
        }

        pub fn raw(&self) -> i32 {
            if let Some(pipe) = self.pipe.get() {
                return pipe.read;
            }
            struct PipeInitGuard<'a> {
                state: &'a AtomicU32,
                armed: bool,
            }
            impl Drop for PipeInitGuard<'_> {
                fn drop(&mut self) {
                    if self.armed {
                        self.state.fetch_and(!PIPE_INIT, Ordering::Release);
                    }
                }
            }
            let mut cur = self.state.load(Ordering::Acquire);
            let (was_signaled, was_sleeping) = loop {
                if cur & PIPE_READY != 0 {
                    return self.pipe.get().unwrap().read;
                }
                if cur & PIPE_INIT != 0 {
                    std::hint::spin_loop();
                    cur = self.state.load(Ordering::Acquire);
                    continue;
                }
                match self.state.compare_exchange_weak(
                    cur,
                    cur | PIPE_INIT,
                    Ordering::SeqCst,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break (cur & STATE_MASK == SIGNALED, cur & STATE_MASK == SLEEPING),
                    Err(actual) => cur = actual,
                }
            };
            let mut guard = PipeInitGuard {
                state: &self.state,
                armed: true,
            };
            let pipe = Pipe::new().expect("wake pipe");
            let read_fd = pipe.read;
            let event = libc::kevent {
                ident: read_fd as libc::uintptr_t,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            loop {
                let rc = unsafe {
                    libc::kevent(
                        self.queue,
                        &event,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if rc >= 0 {
                    break;
                }
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    panic!(
                        "register wake pipe on kqueue: {}",
                        std::io::Error::last_os_error()
                    );
                }
            }
            if was_signaled {
                pipe.signal();
            }
            let _ = self.pipe.set(pipe);
            guard.armed = false;
            self.state.store(PIPE_READY, Ordering::Release);
            if was_sleeping {
                self.trigger_user();
            }
            read_fd
        }

        pub fn signal(&self) {
            // Order producer payload writes before checking an already-pending
            // wake state (StoreLoad barrier on weak memory models).
            std::sync::atomic::fence(Ordering::SeqCst);
            let mut cur = self.state.load(Ordering::Acquire);
            loop {
                if cur & PIPE_INIT != 0 {
                    std::hint::spin_loop();
                    cur = self.state.load(Ordering::Acquire);
                    continue;
                }
                if cur & PIPE_READY != 0 {
                    self.pipe.get().unwrap().signal();
                    return;
                }
                match cur & STATE_MASK {
                    SIGNALED => return,
                    EMPTY => match self.state.compare_exchange_weak(
                        cur,
                        SIGNALED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(actual) => cur = actual,
                    },
                    SLEEPING => match self.state.compare_exchange_weak(
                        cur,
                        SIGNALED,
                        Ordering::SeqCst,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            self.trigger_user();
                            return;
                        }
                        Err(actual) => cur = actual,
                    },
                    _ => unreachable!(),
                }
            }
        }

        fn try_take(&self, wait_for_writer: bool) -> bool {
            let mut cur = self.state.load(Ordering::Acquire);
            loop {
                if cur & PIPE_INIT != 0 {
                    std::hint::spin_loop();
                    cur = self.state.load(Ordering::Acquire);
                    continue;
                }
                if cur & PIPE_READY != 0 {
                    return self.pipe.get().unwrap().try_drain(wait_for_writer);
                }
                match cur & STATE_MASK {
                    // Use SeqCst so coalesced producers whose SeqCst fence
                    // preceded their observation of `SIGNALED` establish a
                    // happens-before edge to the consumer's post-drain reads.
                    SIGNALED => match self.state.compare_exchange_weak(
                        cur,
                        EMPTY,
                        Ordering::SeqCst,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return true,
                        Err(actual) => cur = actual,
                    },
                    EMPTY | SLEEPING => return false,
                    _ => unreachable!(),
                }
            }
        }

        /// Announce that the waiter is entering `kevent`. Returns `None` if a
        /// wake was already pending and consumed; `Some(use_pipe)` otherwise.
        fn begin_sleep(&self) -> Option<bool> {
            let mut cur = self.state.load(Ordering::Acquire);
            loop {
                if cur & PIPE_INIT != 0 {
                    std::hint::spin_loop();
                    cur = self.state.load(Ordering::Acquire);
                    continue;
                }
                if cur & PIPE_READY != 0 {
                    return if self.pipe.get().unwrap().try_drain(false) {
                        None
                    } else {
                        Some(true)
                    };
                }
                match cur & STATE_MASK {
                    SIGNALED => match self.state.compare_exchange_weak(
                        cur,
                        EMPTY,
                        Ordering::SeqCst,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return None,
                        Err(actual) => cur = actual,
                    },
                    EMPTY => match self.state.compare_exchange_weak(
                        cur,
                        SLEEPING,
                        Ordering::SeqCst,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return Some(false),
                        Err(actual) => cur = actual,
                    },
                    SLEEPING => return Some(false),
                    _ => unreachable!(),
                }
            }
        }

        /// Leave `SLEEPING` after `kevent` returns. Returns `true` if a wake
        /// signal was consumed.
        fn end_sleep(&self, use_pipe: bool) -> bool {
            if use_pipe {
                return self.pipe.get().unwrap().try_drain(true);
            }
            let mut cur = self.state.load(Ordering::Acquire);
            loop {
                if cur & PIPE_INIT != 0 {
                    std::hint::spin_loop();
                    cur = self.state.load(Ordering::Acquire);
                    continue;
                }
                if cur & PIPE_READY != 0 {
                    return self.pipe.get().unwrap().try_drain(true);
                }
                match cur & STATE_MASK {
                    SIGNALED => match self.state.compare_exchange_weak(
                        cur,
                        EMPTY,
                        Ordering::SeqCst,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return true,
                        Err(actual) => cur = actual,
                    },
                    SLEEPING => match self.state.compare_exchange_weak(
                        cur,
                        EMPTY,
                        Ordering::SeqCst,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return false,
                        Err(actual) => cur = actual,
                    },
                    EMPTY => return false,
                    _ => unreachable!(),
                }
            }
        }

        pub fn wait(&self, timeout: Option<Duration>) -> std::io::Result<bool> {
            if timeout == Some(Duration::ZERO) {
                return Ok(self.try_take(true));
            }
            if self.try_take(false) {
                return Ok(true);
            }
            let started = std::time::Instant::now();
            loop {
                let remaining = timeout.map(|d| d.saturating_sub(started.elapsed()));
                if remaining == Some(Duration::ZERO) {
                    return Ok(self.try_take(true));
                }
                let Some(use_pipe) = self.begin_sleep() else {
                    return Ok(true);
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
                        let mut events = [std::mem::MaybeUninit::<libc::kevent>::uninit(); 3];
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
                            self.delete_timer();
                            if self.end_sleep(use_pipe) {
                                return Ok(true);
                            }
                            if error.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            return Err(error);
                        }
                        let mut timer_fired = false;
                        for event in &events[..n as usize] {
                            let event = unsafe { event.assume_init_ref() };
                            if event.filter == libc::EVFILT_TIMER {
                                timer_fired = true;
                            }
                        }
                        if !timer_fired {
                            self.delete_timer();
                        }
                        if self.end_sleep(use_pipe) {
                            return Ok(true);
                        }
                        if timer_fired {
                            if let Some(limit) = timeout {
                                let elapsed = started.elapsed();
                                if elapsed < limit {
                                    if limit - elapsed <= EARLY_TIMER_SPIN_LIMIT {
                                        while started.elapsed() < limit {
                                            if self.try_take(false) {
                                                return Ok(true);
                                            }
                                            std::hint::spin_loop();
                                        }
                                    } else {
                                        continue;
                                    }
                                }
                            }
                            return Ok(false);
                        }
                        // Spurious or stale `EVFILT_USER` wake; retry with remaining time.
                    }
                    _ => {
                        let timespec = remaining.map(|d| libc::timespec {
                            tv_sec: d.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
                            tv_nsec: d.subsec_nanos().into(),
                        });
                        let mut events = [std::mem::MaybeUninit::<libc::kevent>::uninit(); 2];
                        let n = unsafe {
                            libc::kevent(
                                self.queue,
                                std::ptr::null(),
                                0,
                                events.as_mut_ptr().cast(),
                                events.len() as libc::c_int,
                                timespec.as_ref().map_or(std::ptr::null(), |t| t),
                            )
                        };
                        if n < 0 {
                            let error = std::io::Error::last_os_error();
                            if self.end_sleep(use_pipe) {
                                return Ok(true);
                            }
                            if error.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            return Err(error);
                        }
                        if self.end_sleep(use_pipe) {
                            return Ok(true);
                        }
                        if n == 0 {
                            if let Some(limit) = timeout {
                                let elapsed = started.elapsed();
                                if elapsed < limit {
                                    if limit - elapsed <= EARLY_TIMER_SPIN_LIMIT {
                                        while started.elapsed() < limit {
                                            if self.try_take(false) {
                                                return Ok(true);
                                            }
                                            std::hint::spin_loop();
                                        }
                                    } else {
                                        continue;
                                    }
                                }
                            }
                            return Ok(false);
                        }
                    }
                }
            }
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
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
    /// No timer-resolution changes or guest-clock advancement; Apple hosts use
    /// a bounded `<= 50 µs` tail spin only when a critical timer wakes slightly
    /// before the requested deadline.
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

    #[cfg(unix)]
    #[test]
    fn raw_fd_export_preserves_prior_signals_and_wakes_poll_watchers() {
        let readable = |fd: i32| {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, 0) };
            n == 1 && (pfd.revents & libc::POLLIN) != 0
        };

        // Signal before `as_raw_fd()` must still appear readable once exported.
        let wake = WakeEvent::new().unwrap();
        wake.notify();
        let fd = wake.as_raw_fd();
        assert!(readable(fd));
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(!readable(fd));

        // Subsequent signals after export keep the exported fd readable.
        wake.signal();
        assert!(readable(fd));
        assert!(wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(!readable(fd));

        // Exporting `as_raw_fd()` while another thread is sleeping in `wait()`
        // must transition cleanly without losing the subsequent wake.
        let wake = WakeEvent::new().unwrap();
        let waiter_wake = wake.clone();
        let waiter = std::thread::spawn(move || waiter_wake.wait(Some(Duration::from_secs(5))));
        std::thread::sleep(Duration::from_millis(2));
        let fd = wake.as_raw_fd();
        assert!(!readable(fd));
        wake.notify();
        assert!(waiter.join().unwrap().unwrap());
        assert!(!readable(fd));
    }
}
