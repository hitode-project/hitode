//! One low-priority compiler with strict foreground-over-background scheduling,
//! bounded independently of guest execution. Demand steals queued work; OnceLock
//! serializes a running job with its first user.
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{
    Arc, Condvar, Mutex, OnceLock,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::Instant;

type Task = Box<dyn FnOnce() + Send>;
type CompileTask<T> = Box<dyn FnOnce() -> Result<T, String> + Send>;
const MAX_QUEUED_JOBS: usize = 64;
const BYTES: usize = 32 * 1024 * 1024;
static RESERVED: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static ON_WORKER: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Priority {
    Foreground,
    Background,
}

#[derive(Default)]
struct Queues {
    foreground: VecDeque<Task>,
    background: VecDeque<Task>,
}

#[derive(Default)]
struct Scheduler {
    queues: Mutex<Queues>,
    wake: Condvar,
}

impl Scheduler {
    fn enqueue(&self, priority: Priority, task: Task) -> bool {
        let mut evicted = None;
        let accepted = {
            let mut queues = self.queues.lock().unwrap();
            let total = queues.foreground.len() + queues.background.len();
            match priority {
                Priority::Foreground => {
                    if total >= MAX_QUEUED_JOBS {
                        if let Some(bg) = queues.background.pop_back() {
                            evicted = Some(bg);
                            queues.foreground.push_back(task);
                            self.wake.notify_one();
                            true
                        } else {
                            evicted = Some(task);
                            false
                        }
                    } else {
                        queues.foreground.push_back(task);
                        self.wake.notify_one();
                        true
                    }
                }
                Priority::Background => {
                    if total >= MAX_QUEUED_JOBS {
                        evicted = Some(task);
                        false
                    } else {
                        queues.background.push_back(task);
                        self.wake.notify_one();
                        true
                    }
                }
            }
        };
        // Drop any rejected/evicted task outside the scheduler lock so its
        // reservation releases immediately without holding `queues`.
        drop(evicted);
        accepted
    }

    fn pop(&self) -> Task {
        let mut queues = self.queues.lock().unwrap();
        loop {
            if let Some(task) = queues.foreground.pop_front() {
                return task;
            }
            if let Some(task) = queues.background.pop_front() {
                return task;
            }
            queues = self.wake.wait(queues).unwrap();
        }
    }

    fn try_pop_foreground(&self) -> Option<Task> {
        self.queues.lock().unwrap().foreground.pop_front()
    }
}

#[derive(Clone, Default)]
pub struct CompileCounters(Arc<(AtomicU64, AtomicU64)>);
impl CompileCounters {
    pub fn snapshot(&self) -> (u64, u64) {
        (
            self.0.0.load(Ordering::Relaxed),
            self.0.1.load(Ordering::Relaxed),
        )
    }
}
struct Job<T> {
    result: OnceLock<Result<T, String>>,
    run: Mutex<Option<CompileTask<T>>>,
    counters: CompileCounters,
}
pub struct Compile<T>(Arc<Job<T>>);
impl<T> Clone for Compile<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T: Send + Sync + 'static> Compile<T> {
    /// Schedules a foreground/demand compile strictly ahead of queued
    /// background warmups and archive prebuilds.
    pub fn spawn(
        bytes: usize,
        counters: CompileCounters,
        run: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Self {
        Self::spawn_with_priority(Priority::Foreground, bytes, counters, run)
    }

    /// Schedules a low-priority speculative warmup or archive prebuild that
    /// yields to foreground compiles.
    pub fn spawn_background(
        bytes: usize,
        counters: CompileCounters,
        run: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Self {
        Self::spawn_with_priority(Priority::Background, bytes, counters, run)
    }

    fn spawn_with_priority(
        priority: Priority,
        bytes: usize,
        counters: CompileCounters,
        run: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Self {
        let work = Self(Arc::new(Job {
            result: OnceLock::new(),
            run: Mutex::new(Some(Box::new(run))),
            counters,
        }));
        if RESERVED
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|v| *v <= BYTES)
            })
            .is_ok()
        {
            struct Reservation(usize);
            impl Drop for Reservation {
                fn drop(&mut self) {
                    RESERVED.fetch_sub(self.0, Ordering::AcqRel);
                }
            }
            let reservation = Reservation(bytes);
            let job = Arc::downgrade(&work.0);
            if let Some(scheduler) = worker() {
                let _ = scheduler.enqueue(
                    priority,
                    Box::new(move || {
                        let _reservation = reservation;
                        if let Some(job) = job.upgrade() {
                            Compile(job).resolve();
                        }
                    }),
                );
            }
        }
        work
    }
    pub fn ready(&self) -> Option<&Result<T, String>> {
        self.0.result.get()
    }
    /// Used by background dependencies; these waits are not first-draw stalls.
    pub fn resolve(&self) -> &Result<T, String> {
        self.0.result.get_or_init(|| {
            let run = self.0.run.lock().unwrap().take().unwrap();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                .unwrap_or_else(|_| Err("background shader compiler panicked".into()))
        })
    }
    pub fn wait(&self) -> &Result<T, String> {
        if let Some(result) = self.ready() {
            return result;
        }
        let _demand = Demand::enter();
        let start = Instant::now();
        let result = self.resolve();
        self.0.counters.0.0.fetch_add(1, Ordering::Relaxed);
        self.0.counters.0.1.fetch_add(
            start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );
        result
    }
}
fn worker() -> Option<&'static Arc<Scheduler>> {
    static WORKER: OnceLock<Option<Arc<Scheduler>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let scheduler = Arc::new(Scheduler::default());
            let worker_scheduler = scheduler.clone();
            std::thread::Builder::new()
                .name("adv-gpu-compile".into())
                .spawn(move || {
                    let allowed = lower_priority();
                    if allowed {
                        ON_WORKER.with(|flag| flag.set(true));
                    }
                    #[cfg(any(
                        target_vendor = "apple",
                        target_os = "linux",
                        target_os = "android"
                    ))]
                    if allowed {
                        DEMAND.lock().unwrap().register_worker();
                    }
                    loop {
                        let task = worker_scheduler.pop();
                        if allowed {
                            task();
                        }
                    }
                })
                .ok()
                .map(|_| scheduler)
        })
        .as_ref()
}

fn drain_foreground_on_worker() {
    if !ON_WORKER.with(Cell::get) {
        return;
    }
    if let Some(scheduler) = worker() {
        while let Some(task) = scheduler.try_pop_foreground() {
            task();
        }
    }
}
#[cfg(any(target_os = "linux", target_os = "android"))]
const BACKGROUND_NICE: libc::c_int = 10;
#[cfg(any(target_os = "linux", target_os = "android"))]
const DEMAND_NICE: libc::c_int = 0;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn current_tid() -> libc::id_t {
    // SAFETY: SYS_gettid is a read-only syscall returning the calling thread's TID.
    unsafe { libc::syscall(libc::SYS_gettid) as libc::id_t }
}

fn lower_priority() -> bool {
    // Failure leaves jobs lazy: compilation can never silently compete at the
    // execution/audio priority. No affinity or real-time scheduling is used (AND-APP-8).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        // Verify that priority lowering is reversible (requires RLIMIT_NICE >= 20
        // or CAP_SYS_NICE). If raising back to DEMAND_NICE fails, keep compilation
        // demand-driven so foreground waits never stall behind an irreversibly
        // nice +10 worker.
        let tid = current_tid();
        if libc::setpriority(libc::PRIO_PROCESS, tid, BACKGROUND_NICE) != 0 {
            return false;
        }
        if libc::setpriority(libc::PRIO_PROCESS, tid, DEMAND_NICE) != 0 {
            return false;
        }
        return libc::setpriority(libc::PRIO_PROCESS, tid, BACKGROUND_NICE) == 0;
    }
    #[cfg(target_vendor = "apple")]
    unsafe {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
        }
        return pthread_set_qos_class_self_np(0x09, 0) == 0;
    }

    #[allow(unreachable_code)]
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    // spec: GFX-CACHE-7
    #[test]
    fn demand_steals_lazy_work_and_compiles_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let stats = CompileCounters::default();
        let job = Compile::spawn(BYTES + 1, stats.clone(), move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(42)
        });
        assert!(job.ready().is_none());
        assert_eq!(*job.wait(), Ok(42));
        assert_eq!(*job.clone().wait(), Ok(42));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(stats.snapshot().0, 1);
    }
    // spec: GFX-CACHE-7
    #[test]
    fn running_background_work_is_joined_without_recompiling() {
        let (entered, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let job = Compile::spawn(BYTES + 1, CompileCounters::default(), move || {
            entered.send(()).unwrap();
            gate.recv().unwrap();
            Ok(7)
        });
        let background = job.clone();
        let thread = std::thread::spawn(move || {
            background.resolve();
        });
        started.recv().unwrap();
        release.send(()).unwrap();
        assert_eq!(*job.wait(), Ok(7));
        thread.join().unwrap();
    }
    // spec: GFX-CACHE-7, GFX-CACHE-10
    #[test]
    fn scheduler_prioritizes_foreground_over_background_and_respects_64_job_bound() {
        let scheduler = Scheduler::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        for i in 0..5 {
            let order = order.clone();
            assert!(scheduler.enqueue(
                Priority::Background,
                Box::new(move || order.lock().unwrap().push(("bg", i))),
            ));
        }
        for i in 0..2 {
            let order = order.clone();
            assert!(scheduler.enqueue(
                Priority::Foreground,
                Box::new(move || order.lock().unwrap().push(("fg", i))),
            ));
        }
        for _ in 0..7 {
            scheduler.pop()();
        }
        assert_eq!(
            *order.lock().unwrap(),
            vec![
                ("fg", 0),
                ("fg", 1),
                ("bg", 0),
                ("bg", 1),
                ("bg", 2),
                ("bg", 3),
                ("bg", 4),
            ]
        );

        // Fill all 64 slots with background work, then verify a 65th background
        // job is rejected while a foreground job evicts one background slot and
        // still keeps total queued jobs <= 64.
        let dropped = Arc::new(AtomicUsize::new(0));
        struct DropCount(Arc<AtomicUsize>);
        impl Drop for DropCount {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        for _ in 0..MAX_QUEUED_JOBS {
            let guard = DropCount(dropped.clone());
            assert!(scheduler.enqueue(Priority::Background, Box::new(move || drop(guard))));
        }
        let guard = DropCount(dropped.clone());
        assert!(!scheduler.enqueue(Priority::Background, Box::new(move || drop(guard))));
        assert_eq!(dropped.load(Ordering::Relaxed), 1);

        let ran_fg = Arc::new(AtomicUsize::new(0));
        let ran_fg_clone = ran_fg.clone();
        assert!(scheduler.enqueue(
            Priority::Foreground,
            Box::new(move || {
                ran_fg_clone.fetch_add(1, Ordering::Relaxed);
            }),
        ));
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        {
            let q = scheduler.queues.lock().unwrap();
            assert_eq!(q.foreground.len() + q.background.len(), MAX_QUEUED_JOBS);
        }
        // First popped task must be the foreground job.
        scheduler.pop()();
        assert_eq!(ran_fg.load(Ordering::Relaxed), 1);
        for _ in 0..(MAX_QUEUED_JOBS - 1) {
            scheduler.pop()();
        }
    }

    // spec: GFX-CACHE-7, GFX-CACHE-10
    #[test]
    fn foreground_compile_overtakes_queued_background_and_prebuild_jobs() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let blocker = Compile::spawn_background(1, CompileCounters::default(), move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Ok(())
        });
        // If reversible priority lowering is unavailable on this host, the worker
        // leaves jobs demand-driven; skip the live-worker ordering check.
        if entered_rx
            .recv_timeout(std::time::Duration::from_millis(250))
            .is_err()
        {
            let _ = release_tx.send(());
            let _ = blocker.wait();
            return;
        }
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut bg_jobs = Vec::new();
        for i in 0..4 {
            let order = order.clone();
            bg_jobs.push(Compile::spawn_background(
                1,
                CompileCounters::default(),
                move || {
                    order.lock().unwrap().push(("bg", i));
                    Ok(())
                },
            ));
        }
        let mut prebuild_items = Vec::new();
        for i in 0..3 {
            let order = order.clone();
            prebuild_items.push(Compile::spawn(
                BYTES + 1,
                CompileCounters::default(),
                move || {
                    order.lock().unwrap().push(("pre", i));
                    Ok(())
                },
            ));
        }
        let batch = prebuild(1, prebuild_items.clone());

        let (fg_done_tx, fg_done_rx) = mpsc::channel();
        let fg_order = order.clone();
        let fg = Compile::spawn(1, CompileCounters::default(), move || {
            fg_order.lock().unwrap().push(("fg", 0));
            let _ = fg_done_tx.send(());
            Ok(())
        });
        release_tx.send(()).unwrap();
        fg_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("foreground compile must run on worker");
        assert_eq!(*fg.resolve(), Ok(()));
        for job in &bg_jobs {
            assert_eq!(*job.resolve(), Ok(()));
        }
        assert_eq!(*batch.resolve(), Ok(()));
        drop(prebuild_items);
        let recorded = order.lock().unwrap();
        assert_eq!(recorded.first(), Some(&("fg", 0)));
    }
}

struct DemandState {
    count: usize,
    #[cfg(target_vendor = "apple")]
    worker: usize,
    #[cfg(target_vendor = "apple")]
    priority_override: usize,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    worker_tid: libc::id_t,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    donated: bool,
}
impl DemandState {
    const fn new() -> Self {
        Self {
            count: 0,
            #[cfg(target_vendor = "apple")]
            worker: 0,
            #[cfg(target_vendor = "apple")]
            priority_override: 0,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            worker_tid: 0,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            donated: false,
        }
    }
    #[cfg(target_vendor = "apple")]
    fn register_worker(&mut self) {
        unsafe extern "C" {
            fn pthread_self() -> usize;
        }
        // SAFETY: registration runs on the process-lifetime compiler worker.
        self.worker = unsafe { pthread_self() };
        if self.count != 0 {
            self.donate();
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn register_worker(&mut self) {
        self.worker_tid = current_tid();
        if self.count != 0 {
            self.donate();
        }
    }
    #[cfg(target_vendor = "apple")]
    fn donate(&mut self) {
        unsafe extern "C" {
            fn pthread_override_qos_class_start_np(
                thread: usize,
                class: u32,
                relative: i32,
            ) -> *mut core::ffi::c_void;
        }
        if self.worker != 0 && self.priority_override == 0 {
            // SAFETY: the static compiler worker stays alive while demand exists.
            // The override describes the foreground's dependency on its result.
            self.priority_override =
                unsafe { pthread_override_qos_class_start_np(self.worker, 0x21, 0) } as usize;
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn donate(&mut self) {
        if self.worker_tid != 0 && !self.donated {
            // SAFETY: the static compiler worker stays alive for process lifetime,
            // so its TID remains valid and is never recycled.
            if unsafe { libc::setpriority(libc::PRIO_PROCESS, self.worker_tid, DEMAND_NICE) } == 0 {
                self.donated = true;
            }
        }
    }
    fn enter(&mut self) {
        self.count += 1;
        #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
        if self.count == 1 {
            self.donate();
        }
    }
    fn leave(&mut self) {
        self.count -= 1;
        #[cfg(target_vendor = "apple")]
        if self.count == 0 && self.priority_override != 0 {
            unsafe extern "C" {
                fn pthread_override_qos_class_end_np(value: *mut core::ffi::c_void) -> i32;
            }
            // SAFETY: each successful override is released exactly once.
            unsafe {
                pthread_override_qos_class_end_np(self.priority_override as *mut _);
            }
            self.priority_override = 0;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if self.count == 0 && self.donated {
            // SAFETY: the static compiler worker stays alive for process lifetime.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, self.worker_tid, BACKGROUND_NICE);
            }
            self.donated = false;
        }
    }
}
static DEMAND: Mutex<DemandState> = Mutex::new(DemandState::new());
static DEMAND_DONE: std::sync::Condvar = std::sync::Condvar::new();
struct Demand;
impl Demand {
    fn enter() -> Self {
        DEMAND.lock().unwrap().enter();
        Self
    }
}
impl Drop for Demand {
    fn drop(&mut self) {
        DEMAND.lock().unwrap().leave();
        DEMAND_DONE.notify_all();
    }
}
/// A bounded archive uses one queue slot. Demand can steal any individual job;
/// speculative work yields to foreground compilation at each pipeline boundary.
pub fn prebuild<T: Send + Sync + 'static>(bytes: usize, jobs: Vec<Compile<T>>) -> Compile<()> {
    Compile::spawn_background(bytes, CompileCounters::default(), move || {
        for job in jobs {
            if Arc::strong_count(&job.0) == 1 {
                continue;
            }
            let mut active = DEMAND.lock().unwrap();
            while active.count != 0 {
                active = DEMAND_DONE.wait(active).unwrap();
            }
            drop(active);
            drain_foreground_on_worker();
            job.resolve();
        }
        Ok(())
    })
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    // spec: GFX-CACHE-7, GFX-CACHE-10
    #[test]
    fn abandoned_prebuilds_do_not_compile_or_retain_devices() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let job = Compile::spawn(BYTES + 1, CompileCounters::default(), move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(())
        });
        let batch = prebuild(0, vec![job]);
        batch.resolve().as_ref().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
}

#[cfg(all(test, target_vendor = "apple"))]
mod priority_tests {
    use super::*;
    // spec: GFX-CACHE-7
    #[test]
    fn demand_before_worker_registration_donates_until_last_waiter_leaves() {
        let mut state = DemandState::new();
        state.enter();
        assert_eq!(state.priority_override, 0);
        state.register_worker();
        assert_ne!(state.priority_override, 0);
        let original = state.priority_override;
        state.enter();
        state.leave();
        assert_eq!(state.priority_override, original);
        state.leave();
        assert_eq!(state.priority_override, 0);
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod linux_priority_tests {
    use super::*;
    // spec: GFX-CACHE-7
    #[test]
    fn reversible_priority_donation_or_demand_driven_fallback() {
        // Run on a dedicated thread so probing nice never alters the test runner thread.
        std::thread::spawn(|| {
            if !lower_priority() {
                return;
            }
            let tid = current_tid();
            assert_eq!(
                unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) },
                BACKGROUND_NICE
            );
            let mut state = DemandState::new();
            state.enter();
            assert!(!state.donated);
            state.register_worker();
            assert!(state.donated);
            assert_eq!(
                unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) },
                DEMAND_NICE
            );
            state.enter();
            state.leave();
            assert!(state.donated);
            assert_eq!(
                unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) },
                DEMAND_NICE
            );
            state.leave();
            assert!(!state.donated);
            assert_eq!(
                unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) },
                BACKGROUND_NICE
            );
        })
        .join()
        .unwrap();
    }
}
