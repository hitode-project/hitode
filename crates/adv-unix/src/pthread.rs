//! The POSIX thread locks Wine's Unix libraries use, after glibc's i386
//! layouts.
//!
//! A lock's state is kept here, by its guest address; the guest object
//! holds only what its initializer sets, such as a mutex's type. A thread
//! that finds a lock taken yields and tries again, since the machine's
//! threads are its own contexts.

use adv_cpu::body::{EAX, Input, Mem, Ret, Stop};
use adv_nt::native::UserServices;
use std::cell::RefCell;
use std::collections::{HashMap, hash_map::Entry};
use std::rc::Rc;

use adv_cpu::backend::GuestExt;
use adv_machine::{Conv, CtxId, Env, Observation, Outcome, Wait};

use crate::Function;

/// `__kind` in glibc's i386 `pthread_mutex_t`.
const MUTEX_KIND: u32 = 12;
const MUTEX_SIZE: usize = 24;
const MUTEX_RECURSIVE: u32 = 1;
const RWLOCK_SIZE: usize = 32;
const EAGAIN: u32 = 11;
const EDEADLK: u32 = 35;
const EPERM: u32 = 1;
const ONCE_RUNNING: u32 = 1;
const ONCE_DONE: u32 = 2;

pub fn function(name: &str) -> Option<Function> {
    let cdecl = |argc| Conv::Cdecl { argc };
    Some(match name {
        "pthread_mutexattr_init" => (cdecl(1), mutexattr_init),
        "pthread_mutexattr_destroy" => (cdecl(1), done),
        "pthread_mutexattr_settype" => (cdecl(2), mutexattr_settype),
        "pthread_mutex_init" => (cdecl(2), mutex_init),
        "pthread_mutex_destroy" => (cdecl(1), mutex_destroy),
        "pthread_mutex_lock" => (cdecl(1), mutex_lock),
        "pthread_mutex_unlock" => (cdecl(1), mutex_unlock),
        "pthread_rwlock_init" => (cdecl(2), rwlock_init),
        "pthread_rwlock_destroy" => (cdecl(1), rwlock_destroy),
        "pthread_rwlock_rdlock" => (cdecl(1), rwlock_rdlock),
        "pthread_rwlock_wrlock" => (cdecl(1), rwlock_wrlock),
        "pthread_rwlock_unlock" => (cdecl(1), rwlock_unlock),
        "pthread_once" => (cdecl(2), once),
        _ => return None,
    })
}

#[derive(Default)]
struct Locks {
    mutexes: Rc<RefCell<Mutexes>>,
    rwlocks: HashMap<u32, Rwlock>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Owner {
    context: CtxId,
    depth: u32,
    /// Another context failed to take the mutex and retries, so the release
    /// is news to it (PROC-CLOCK-7).
    contended: bool,
}

/// What a successful release did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Released {
    /// The mutex is free, not one level less deep.
    free: bool,
    /// A retrying context may take it now.
    contended: bool,
}

#[derive(Default)]
struct Mutexes {
    owners: HashMap<u32, Owner>,
    users: Option<UserServices>,
}

impl Mutexes {
    /// None leaves the mutex with its owner for the scheduler to retry.
    fn acquire(&mut self, mutex: u32, context: CtxId, kind: u32) -> Option<u32> {
        match self.owners.entry(mutex) {
            Entry::Vacant(slot) => {
                slot.insert(Owner {
                    context,
                    depth: 1,
                    contended: false,
                });
            }
            Entry::Occupied(mut slot) => {
                let owner = slot.get_mut();
                if owner.context != context {
                    owner.contended = true;
                    return None;
                }
                if kind & 3 != MUTEX_RECURSIVE {
                    return Some(EDEADLK);
                }
                let Some(next) = owner.depth.checked_add(1) else {
                    return Some(EAGAIN);
                };
                owner.depth = next;
            }
        }
        Some(0)
    }

    fn release(&mut self, mutex: u32, context: CtxId) -> Result<Released, u32> {
        let Entry::Occupied(mut slot) = self.owners.entry(mutex) else {
            return Err(EPERM);
        };
        let owner = slot.get_mut();
        if owner.context != context {
            return Err(EPERM);
        }
        owner.depth -= 1;
        let free = owner.depth == 0;
        let contended = free && owner.contended;
        if free {
            slot.remove();
        }
        Ok(Released { free, contended })
    }
}

adv_cpu::body!(LOCK = direct_lock, inputs: &[Input::Stack(0)], outputs: EAX, pop: 0);
adv_cpu::body!(UNLOCK = direct_unlock, inputs: &[Input::Stack(0)], outputs: EAX, pop: 0);

/// Bind only after ELF symbol resolution has selected our libc thunk.
pub(super) fn bind(env: &mut Env<'_>, name: &str) {
    let body = match name {
        "pthread_mutex_lock" => LOCK,
        "pthread_mutex_unlock" => UNLOCK,
        _ => return,
    };
    let Some(index) = env.sys.thunks.published_index(crate::LIBC, name) else {
        return;
    };
    let users = env
        .ext
        .try_get::<UserServices>()
        .map(|u| UserServices(u.0.clone()));
    if name == "pthread_mutex_unlock" && users.is_none() {
        return;
    }
    locks(env).mutexes.borrow_mut().users = users;
    env.sys.add_body_services(|_, ext, services| {
        services.mutex_state = Rc::as_ptr(&ext.get::<Locks>().mutexes).cast();
    });
    env.sys.bind_thunk_body(index, body.direct);
}

fn direct_mutexes<M: Mem>(mem: &M) -> Result<&RefCell<Mutexes>, Stop> {
    let pointer = mem.services().mutex_state.cast::<RefCell<Mutexes>>();
    // SAFETY: the execution owner keeps Locks' shared allocation alive throughout the call.
    unsafe { pointer.as_ref() }.ok_or(Stop::Guest)
}

fn direct_lock<M: Mem>(mem: &mut M, [mutex, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let kind = mem.u32(mutex.wrapping_add(MUTEX_KIND))?;
    let services = mem.services();
    direct_mutexes(mem)?
        .borrow_mut()
        .acquire(mutex, services.context, kind)
        .map(Ret::from)
        .ok_or(Stop::Guest)
}

fn direct_unlock<M: Mem>(mem: &mut M, [mutex, ..]: [u32; 7]) -> Result<Ret, Stop> {
    let services = mem.services();
    let mut locks = direct_mutexes(mem)?.borrow_mut();
    // The full release publishes window dirt for the next wait (WINE-GFX-7).
    if locks
        .users
        .as_ref()
        .and_then(|u| u.surface_for_mutex(mutex))
        .is_some()
    {
        return Err(Stop::Guest);
    }
    match locks.release(mutex, services.context) {
        Ok(released) => {
            if released.contended {
                // SAFETY: the body runs on the execution owner with live shared services.
                unsafe { adv_machine::service::work(services) };
            }
            Ok(0u32.into())
        }
        Err(code) => Ok(code.into()),
    }
}

#[derive(Default)]
struct Rwlock {
    writer: Option<CtxId>,
    readers: u32,
}

fn locks<'a>(env: &'a mut Env<'_>) -> &'a mut Locks {
    env.ext.get_or_default::<Locks>()
}

fn done(_: &mut Env<'_>) -> Outcome {
    Outcome::Return(0)
}

/// Runs `attempt` again once the other threads have run.
fn retry(attempt: fn(&mut Env<'_>, u32) -> Outcome, object: u32) -> Outcome {
    Outcome::Block {
        wait: Wait::Yield,
        then: Box::new(move |env, _| attempt(env, object)),
        allow_time_skip: false,
    }
}

fn write_zeros(env: &mut Env<'_>, address: u32, size: usize) -> Result<(), String> {
    env.cpu
        .write(address, &vec![0; size])
        .map_err(|error| format!("lock at {address:#x}: {error}"))
}

fn mutexattr_init(env: &mut Env<'_>) -> Outcome {
    match write_zeros(env, env.arg(0), 4) {
        Ok(()) => Outcome::Return(0),
        Err(error) => Outcome::Fail(error),
    }
}

fn mutexattr_settype(env: &mut Env<'_>) -> Outcome {
    let (attr, kind) = (env.arg(0), env.arg(1));
    match env.cpu.write_u32(attr, kind) {
        Ok(()) => Outcome::Return(0),
        Err(error) => Outcome::Fail(format!("mutex attributes at {attr:#x}: {error}")),
    }
}

fn mutex_init(env: &mut Env<'_>) -> Outcome {
    let (mutex, attr) = (env.arg(0), env.arg(1));
    let kind = if attr == 0 {
        Ok(0)
    } else {
        env.cpu.read_u32(attr)
    };
    let initialized = write_zeros(env, mutex, MUTEX_SIZE).and_then(|()| {
        let kind = kind.map_err(|error| format!("mutex attributes at {attr:#x}: {error}"))?;
        env.cpu
            .write_u32(mutex + MUTEX_KIND, kind)
            .map_err(|error| error.to_string())
    });
    locks(env).mutexes.borrow_mut().owners.remove(&mutex);
    match initialized {
        Ok(()) => Outcome::Return(0),
        Err(error) => Outcome::Fail(error),
    }
}

fn mutex_destroy(env: &mut Env<'_>) -> Outcome {
    let mutex = env.arg(0);
    locks(env).mutexes.borrow_mut().owners.remove(&mutex);
    Outcome::Return(0)
}

fn mutex_lock(env: &mut Env<'_>) -> Outcome {
    lock_mutex(env, env.arg(0))
}

fn lock_mutex(env: &mut Env<'_>, mutex: u32) -> Outcome {
    let Ok(kind) = env.cpu.read_u32(mutex + MUTEX_KIND) else {
        return Outcome::Fail(format!("mutex at {mutex:#x} is not readable"));
    };
    let context = env.context;
    let taken = locks(env)
        .mutexes
        .borrow_mut()
        .acquire(mutex, context, kind);
    match taken {
        Some(code) => {
            env.sys.poll_observation(Observation::Local);
            Outcome::Return(code)
        }
        None => retry(lock_mutex, mutex),
    }
}

/// Whether `mutex` is currently held by any guest context.
pub fn mutex_locked(ext: &adv_machine::Ext, mutex: u32) -> bool {
    ext.try_get::<Locks>()
        .is_some_and(|locks| locks.mutexes.borrow().owners.contains_key(&mutex))
}

fn mutex_unlock(env: &mut Env<'_>) -> Outcome {
    let (mutex, context) = (env.arg(0), env.context);
    let released = match locks(env).mutexes.borrow_mut().release(mutex, context) {
        Ok(released) => released,
        Err(code) => return Outcome::Return(code),
    };
    let mut dirty = false;
    if released.free
        && let Some(surface) = env
            .ext
            .try_get::<adv_nt::native::UserServices>()
            .and_then(|users| users.surface_for_mutex(mutex))
    {
        let read_rect = |at: u32| -> Option<[i32; 4]> {
            Some([
                env.cpu.read_u32(at).ok()? as i32,
                env.cpu.read_u32(at + 4).ok()? as i32,
                env.cpu.read_u32(at + 8).ok()? as i32,
                env.cpu.read_u32(at + 12).ok()? as i32,
            ])
        };
        dirty = read_rect(surface + adv_nt::native::WINDOW_SURFACE_RECT)
            .zip(read_rect(surface + adv_nt::native::WINDOW_SURFACE_BOUNDS))
            .and_then(|(rect, bounds)| adv_nt::native::window_surface_dirty(rect, bounds))
            .is_some();
        env.ext
            .get::<adv_nt::native::UserServices>()
            .mark_surface_dirty(surface, dirty.then_some(context));
    }
    // Inside a peek an unclassified call is an observation, so name the work.
    if released.contended || dirty {
        env.sys.poll_work();
    } else {
        env.sys.poll_observation(Observation::Local);
    }
    Outcome::Return(0)
}

fn rwlock_init(env: &mut Env<'_>) -> Outcome {
    let rwlock = env.arg(0);
    locks(env).rwlocks.remove(&rwlock);
    match write_zeros(env, rwlock, RWLOCK_SIZE) {
        Ok(()) => Outcome::Return(0),
        Err(error) => Outcome::Fail(error),
    }
}

fn rwlock_destroy(env: &mut Env<'_>) -> Outcome {
    let rwlock = env.arg(0);
    locks(env).rwlocks.remove(&rwlock);
    Outcome::Return(0)
}

fn rwlock_rdlock(env: &mut Env<'_>) -> Outcome {
    read_lock(env, env.arg(0))
}

fn read_lock(env: &mut Env<'_>, rwlock: u32) -> Outcome {
    let context = env.context;
    let lock = locks(env).rwlocks.entry(rwlock).or_default();
    match lock.writer {
        None => {
            lock.readers += 1;
            Outcome::Return(0)
        }
        Some(writer) if writer == context => Outcome::Return(EDEADLK),
        Some(_) => retry(read_lock, rwlock),
    }
}

fn rwlock_wrlock(env: &mut Env<'_>) -> Outcome {
    write_lock(env, env.arg(0))
}

fn write_lock(env: &mut Env<'_>, rwlock: u32) -> Outcome {
    let context = env.context;
    let lock = locks(env).rwlocks.entry(rwlock).or_default();
    match lock.writer {
        None if lock.readers == 0 => {
            lock.writer = Some(context);
            Outcome::Return(0)
        }
        Some(writer) if writer == context => Outcome::Return(EDEADLK),
        _ => retry(write_lock, rwlock),
    }
}

fn rwlock_unlock(env: &mut Env<'_>) -> Outcome {
    let (rwlock, context) = (env.arg(0), env.context);
    let lock = locks(env).rwlocks.entry(rwlock).or_default();
    if lock.writer == Some(context) {
        lock.writer = None;
    } else if lock.readers > 0 {
        lock.readers -= 1;
    } else {
        return Outcome::Return(EPERM);
    }
    Outcome::Return(0)
}

/// pthread_once(once, init): the control word goes from 0 through running
/// to done.
fn once(env: &mut Env<'_>) -> Outcome {
    let (control, init) = (env.arg(0), env.arg(1));
    run_once(env, control, init)
}

fn run_once(env: &mut Env<'_>, control: u32, init: u32) -> Outcome {
    match env.cpu.read_u32(control) {
        Ok(ONCE_DONE) => Outcome::Return(0),
        Ok(ONCE_RUNNING) => Outcome::Block {
            wait: Wait::Yield,
            then: Box::new(move |env, _| run_once(env, control, init)),
            allow_time_skip: false,
        },
        Ok(_) => {
            if env.cpu.write_u32(control, ONCE_RUNNING).is_err() {
                return Outcome::Fail(format!("once control at {control:#x} is not writable"));
            }
            Outcome::call_aligned(env, init, [], move |env, _| {
                match env.cpu.write_u32(control, ONCE_DONE) {
                    Ok(()) => Outcome::Return(0),
                    Err(error) => Outcome::Fail(error.to_string()),
                }
            })
        }
        Err(error) => Outcome::Fail(format!("once control at {control:#x}: {error}")),
    }
}

#[cfg(test)]
// spec: A64-CTL-12
#[test]
fn mutexes_lock_recurse_unlock_and_block_contenders() {
    use adv_cpu::JitCpu;
    use adv_cpu::backend::{Guest, Prot, Reg};
    use adv_machine::{Clock, Machine, layout::PARK_ADDR};
    let mut m = Machine::new(
        JitCpu::new(PARK_ADDR, false).unwrap(),
        crate::Platform,
        Clock::virtual_time(),
    )
    .unwrap();
    let (mutex, stack) = (0x410000, 0x410800);
    m.cpu.map(mutex, 4096, Prot::RW).unwrap();
    m.sys.spawn(&mut m.cpu, "main", 0, &[], 4096).unwrap();
    m.cpu
        .write_u32(mutex + MUTEX_KIND, MUTEX_RECURSIVE)
        .unwrap();
    m.cpu.write_u32(stack + 4, mutex).unwrap();
    m.cpu.set_reg(Reg::Esp, stack);
    m.cpu.set_reg(Reg::Edx, 0x12345678);
    let owner = |depth, contended| {
        Some(Owner {
            context: 0,
            depth,
            contended,
        })
    };
    for (name, context, result, held) in [
        ("pthread_mutex_lock", 0, Some(0), owner(1, false)),
        ("pthread_mutex_lock", 0, Some(0), owner(2, false)),
        ("pthread_mutex_unlock", 0, Some(0), owner(1, false)),
        ("pthread_mutex_lock", 1, None, owner(1, true)),
        ("pthread_mutex_unlock", 0, Some(0), None),
    ] {
        let entry = m.resolve_import(crate::LIBC, name).unwrap();
        let index = (entry - adv_machine::layout::THUNK_BASE) / adv_machine::layout::THUNK_STRIDE;
        let binding = m.sys.thunks.get(index).f;
        let mut env = Env {
            context,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: index,
        };
        let returned = match (binding.handler)(&mut env) {
            Outcome::Return(value) => Some(value),
            _ => None,
        };
        assert_eq!(returned, result);
        assert_eq!(
            locks(&mut env).mutexes.borrow().owners.get(&mutex).copied(),
            held
        );
        assert_eq!(env.cpu.reg(Reg::Esp), stack);
    }
}

#[cfg(test)]
// spec: NAT-BODY-18, WINE-GFX-7, A64-CALL-6
#[test]
fn direct_mutex_calls_share_ownership_and_defer_contention_and_surface_unlock() {
    use adv_cpu::backend::{Guest, Prot};
    use adv_cpu::body::{Body, GuestMem, Scratch};
    use adv_machine::{Clock, Machine, layout::PARK_ADDR};
    let mut m = Machine::new(
        adv_cpu::JitCpu::new(PARK_ADDR, false).unwrap(),
        crate::Platform,
        Clock::virtual_time(),
    )
    .unwrap();
    let surface = 0x410000;
    let mutex = surface + adv_nt::native::WINDOW_SURFACE_MUTEX;
    m.cpu.map(surface, 4096, Prot::RW).unwrap();
    m.ext.insert(UserServices::default());
    for name in ["pthread_mutex_lock", "pthread_mutex_unlock"] {
        let address = m.resolve_import(crate::LIBC, name).unwrap();
        let mut env = Env {
            context: 0,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        bind(&mut env, name);
        assert!(m.sys.direct_bodies.contains_key(&address));
    }
    let mut services = m.sys.services(&m.ext);
    let mut invoke = |body: Body, context| {
        services.context = context;
        let mut scratch = Scratch::default();
        let mut mem = GuestMem::for_body(&mut m.cpu, &mut scratch, services);
        (body.full)(&mut mem, [mutex, 0, 0, 0, 0, 0, 0]).map(|ret| ret.value)
    };
    assert_eq!(invoke(LOCK, 1), Ok(0));
    assert_eq!(invoke(LOCK, 2), Err(Stop::Guest));
    assert_eq!(invoke(UNLOCK, 2), Ok(u64::from(EPERM)));
    m.ext.get::<UserServices>().surface(surface, true);
    assert_eq!(invoke(UNLOCK, 1), Err(Stop::Guest));
    assert!(mutex_locked(&m.ext, mutex));
    m.ext.get::<UserServices>().surface(surface, false);
    assert_eq!(invoke(UNLOCK, 1), Ok(0));
    assert!(!mutex_locked(&m.ext, mutex));
}

#[cfg(test)]
// spec: WINE-GFX-7
#[test]
fn unlocking_a_tracked_window_surface_mutex_records_and_clears_dirty_writer() {
    use adv_cpu::JitCpu;
    use adv_cpu::backend::{Guest, Prot, Reg};
    use adv_machine::{Clock, Machine, layout::PARK_ADDR};
    let mut m = Machine::new(
        JitCpu::new(PARK_ADDR, false).unwrap(),
        crate::Platform,
        Clock::virtual_time(),
    )
    .unwrap();
    let (surface, stack) = (0x410000, 0x410800);
    let mutex = surface + adv_nt::native::WINDOW_SURFACE_MUTEX;
    m.cpu.map(surface, 4096, Prot::RW).unwrap();
    m.sys.spawn(&mut m.cpu, "main", 0, &[], 4096).unwrap();
    m.ext
        .get_or_default::<adv_nt::native::UserServices>()
        .surface(surface, true);
    for (i, v) in [0i32, 0, 64, 32].into_iter().enumerate() {
        m.cpu
            .write_u32(
                surface + adv_nt::native::WINDOW_SURFACE_RECT + 4 * i as u32,
                v as u32,
            )
            .unwrap();
    }
    let write_bounds = |cpu: &mut JitCpu, bounds: [i32; 4]| {
        for (i, v) in bounds.into_iter().enumerate() {
            cpu.write_u32(
                surface + adv_nt::native::WINDOW_SURFACE_BOUNDS + 4 * i as u32,
                v as u32,
            )
            .unwrap();
        }
    };
    m.cpu.write_u32(stack + 4, mutex).unwrap();
    m.cpu.set_reg(Reg::Esp, stack);
    let call = |m: &mut Machine<JitCpu>, name: &str, context: u32| {
        let entry = m.resolve_import(crate::LIBC, name).unwrap();
        let index = (entry - adv_machine::layout::THUNK_BASE) / adv_machine::layout::THUNK_STRIDE;
        let binding = m.sys.thunks.get(index).f;
        let mut env = Env {
            context,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: index,
        };
        (binding.handler)(&mut env)
    };

    // Dirty bounds on unlock record the unlocking context as the writer.
    write_bounds(&mut m.cpu, [0, 0, 16, 16]);
    assert!(matches!(
        call(&mut m, "pthread_mutex_lock", 7),
        Outcome::Return(0)
    ));
    assert!(mutex_locked(&m.ext, mutex));
    assert!(matches!(
        call(&mut m, "pthread_mutex_unlock", 7),
        Outcome::Return(0)
    ));
    assert!(!mutex_locked(&m.ext, mutex));
    let users = m.ext.get::<adv_nt::native::UserServices>();
    assert!(users.has_dirty_surfaces());
    assert_eq!(
        users.due_surfaces(7, std::time::Duration::from_secs(60)),
        vec![surface]
    );
    assert!(
        users
            .due_surfaces(3, std::time::Duration::from_secs(60))
            .is_empty()
    );

    // Empty bounds on unlock (as after window_surface_flush) clear dirty state.
    write_bounds(&mut m.cpu, [i32::MAX, i32::MAX, i32::MIN, i32::MIN]);
    assert!(matches!(
        call(&mut m, "pthread_mutex_lock", 0),
        Outcome::Return(0)
    ));
    assert!(matches!(
        call(&mut m, "pthread_mutex_unlock", 0),
        Outcome::Return(0)
    ));
    assert!(
        !m.ext
            .get::<adv_nt::native::UserServices>()
            .has_dirty_surfaces()
    );
}

#[cfg(test)]
// spec: PROC-CLOCK-7
#[test]
fn only_contended_releases_are_news_to_polling_contexts() {
    use adv_cpu::backend::{Guest, Prot};
    use adv_cpu::body::{Body, GuestMem, Scratch};
    use adv_machine::{Clock, Machine, layout::PARK_ADDR, service::Thread};
    let mut m = Machine::new(
        adv_cpu::JitCpu::new(PARK_ADDR, false).unwrap(),
        crate::Platform,
        Clock::virtual_time(),
    )
    .unwrap();
    let mutex = 0x410000;
    m.cpu.map(mutex, 4096, Prot::RW).unwrap();
    m.ext.insert(UserServices::default());
    for name in ["pthread_mutex_lock", "pthread_mutex_unlock"] {
        m.resolve_import(crate::LIBC, name).unwrap();
        let mut env = Env {
            context: 0,
            cpu: &mut m.cpu,
            sys: &mut m.sys,
            ext: &mut m.ext,
            thunk: 0,
        };
        bind(&mut env, name);
    }
    let thread = Thread::default();
    let mut services = m.sys.services(&m.ext);
    services.thread_state = std::ptr::from_ref(&thread).cast();
    let mut invoke = |body: Body, context| {
        services.context = context;
        let mut scratch = Scratch::default();
        let mut mem = GuestMem::for_body(&mut m.cpu, &mut scratch, services);
        let result = (body.full)(&mut mem, [mutex, 0, 0, 0, 0, 0, 0]).map(|ret| ret.value);
        (result, thread.new_work.replace(false))
    };
    assert_eq!(invoke(LOCK, 1), (Ok(0), false));
    assert_eq!(invoke(UNLOCK, 1), (Ok(0), false));
    assert_eq!(invoke(LOCK, 1), (Ok(0), false));
    assert_eq!(invoke(LOCK, 2), (Err(Stop::Guest), false));
    assert_eq!(invoke(UNLOCK, 1), (Ok(0), true), "context 2 retries");
    assert_eq!(invoke(LOCK, 2), (Ok(0), false));
    assert_eq!(
        invoke(UNLOCK, 2),
        (Ok(0), false),
        "the mark ends with its owner"
    );
}
