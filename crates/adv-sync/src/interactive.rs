//! Threads that produce the interactive frame (HOST-SES-13).
//!
//! Apple hosts give them user-interactive QoS, so background work at lower
//! classes cannot push them onto efficiency cores. Android gives them a nice
//! value and registers their IDs for the shell's performance hint session.
//! Neither pins cores nor uses real-time scheduling (AND-APP-8).
use std::marker::PhantomData;

/// What a thread does for the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The guest execution owner.
    Execution,
    /// The GPU queue owner, at the display priority HWUI uses.
    Display,
    /// A worker running guest computation for the owner's frame.
    Computation,
}

impl Role {
    /// The Android nice value for the role.
    pub const fn nice(self) -> i32 {
        match self {
            Role::Execution | Role::Computation => -2,
            Role::Display => -4,
        }
    }
}

/// The outcome of [`enter`], for reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Applied {
    pub ok: bool,
    /// The error the platform call returned, or 0.
    pub error: i32,
    /// The thread's nice value afterwards, where the platform has one.
    pub nice: Option<i32>,
}

/// Keeps the calling thread registered until it is dropped.
pub struct Interactive {
    #[cfg(any(target_os = "android", test))]
    tid: i32,
    applied: Applied,
    _thread: PhantomData<*const ()>,
}

impl Interactive {
    pub fn applied(&self) -> Applied {
        self.applied
    }
}

impl Drop for Interactive {
    fn drop(&mut self) {
        #[cfg(any(target_os = "android", test))]
        registry::remove(self.tid);
    }
}

/// Raises the calling thread's scheduling for `role` and registers it.
pub fn enter(role: Role) -> Interactive {
    let applied = apply(role);
    #[cfg(any(target_os = "android", test))]
    let tid = current_tid();
    #[cfg(any(target_os = "android", test))]
    registry::add(tid);
    Interactive {
        #[cfg(any(target_os = "android", test))]
        tid,
        applied,
        _thread: PhantomData,
    }
}

/// Registered thread IDs and the registry generation they belong to.
#[cfg(any(target_os = "android", test))]
pub fn threads() -> (u64, Vec<i32>) {
    registry::snapshot()
}

/// The registry generation, read without the lock, so pollers snapshot only
/// after a change.
#[cfg(any(target_os = "android", test))]
pub fn generation() -> u64 {
    registry::GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(target_vendor = "apple")]
fn apply(_role: Role) -> Applied {
    // SAFETY: sets the calling thread's own QoS class.
    let error = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
    };
    Applied {
        ok: error == 0,
        error,
        nice: None,
    }
}

#[cfg(target_os = "android")]
fn apply(role: Role) -> Applied {
    // SAFETY: changes and reads the calling thread's own nice value.
    unsafe {
        let tid = libc::gettid() as libc::id_t;
        let result = libc::setpriority(libc::PRIO_PROCESS, tid, role.nice());
        let error = if result == 0 { 0 } else { *libc::__errno() };
        *libc::__errno() = 0;
        let nice = libc::getpriority(libc::PRIO_PROCESS, tid);
        let nice = (*libc::__errno() == 0).then_some(nice);
        Applied {
            ok: result == 0 && nice == Some(role.nice()),
            error,
            nice,
        }
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "android")))]
fn apply(_role: Role) -> Applied {
    Applied {
        ok: false,
        error: 0,
        nice: None,
    }
}

#[cfg(target_os = "android")]
fn current_tid() -> i32 {
    // SAFETY: gettid has no preconditions.
    unsafe { libc::gettid() }
}

#[cfg(all(test, not(target_os = "android")))]
fn current_tid() -> i32 {
    use std::sync::atomic::{AtomicI32, Ordering};
    static NEXT: AtomicI32 = AtomicI32::new(1);
    thread_local!(static TID: i32 = NEXT.fetch_add(1, Ordering::Relaxed));
    TID.with(|tid| *tid)
}

#[cfg(any(target_os = "android", test))]
mod registry {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(super) static GENERATION: AtomicU64 = AtomicU64::new(0);

    struct Registry {
        generation: u64,
        tids: Vec<i32>,
    }

    static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
        generation: 0,
        tids: Vec::new(),
    });

    pub(super) fn add(tid: i32) {
        let mut registry = REGISTRY.lock().unwrap();
        if !registry.tids.contains(&tid) {
            registry.tids.push(tid);
            registry.generation += 1;
            GENERATION.store(registry.generation, Ordering::Release);
        }
    }

    pub(super) fn remove(tid: i32) {
        let mut registry = REGISTRY.lock().unwrap();
        if let Some(at) = registry.tids.iter().position(|&t| t == tid) {
            registry.tids.swap_remove(at);
            registry.generation += 1;
            GENERATION.store(registry.generation, Ordering::Release);
        }
    }

    pub(super) fn snapshot() -> (u64, Vec<i32>) {
        let registry = REGISTRY.lock().unwrap();
        (registry.generation, registry.tids.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-SES-13
    #[test]
    fn interactive_threads_register_until_they_leave() {
        let (tid, before) = std::thread::spawn(|| {
            let guard = enter(Role::Computation);
            let (generation, tids) = threads();
            assert!(tids.contains(&guard.tid));
            (guard.tid, generation)
        })
        .join()
        .unwrap();
        let (after, tids) = threads();
        assert!(!tids.contains(&tid));
        assert!(after > before);
        assert!(generation() >= after);
    }

    // spec: HOST-SES-13
    #[cfg(target_vendor = "apple")]
    #[test]
    fn interactive_threads_take_user_interactive_qos() {
        std::thread::spawn(|| {
            let guard = enter(Role::Execution);
            assert!(guard.applied().ok);
            unsafe extern "C" {
                fn qos_class_self() -> libc::qos_class_t;
            }
            // SAFETY: reads the calling thread's own QoS class.
            let class = unsafe { qos_class_self() };
            assert_eq!(
                class as u32,
                libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as u32
            );
        })
        .join()
        .unwrap();
    }
}
