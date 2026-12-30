//! Cooperative Win64 console threads: per-thread TEB, stack and saved CPU
//! state. Wait, TLS and exception dispatch stay on the shared kernel32 and
//! SEH paths; this module only records the extra guest threads those paths
//! schedule, including condition, SRW and one-time initialization waits.

use adv_cpu::amd64::ScalarState;

pub(super) const MAX_THREADS: usize = 32;
pub(super) const THREAD_STACK_COMMIT: u64 = 16 * 4096;
pub(super) const CREATE_SUSPENDED: u32 = 0x4;
pub(super) const DLL_THREAD_ATTACH: u64 = 2;
pub(super) const DLL_THREAD_DETACH: u64 = 3;
pub(super) const QUANTUM: u64 = 1024;

/// One guest thread besides the process CPU fields kept on the executor.
pub(super) struct GuestThread {
    pub id: u32,
    pub teb_base: u64,
    pub tls_array_base: u64,
    pub stack_end: u64,
    pub stack_reserve_low: u64,
    pub committed_low: u64,
    pub root_rsp: u64,
    pub start: u64,
    pub param: u64,
    pub saved: Option<ScalarState>,
    pub saved_frame_rsp: u64,
    pub started: bool,
    pub exited: bool,
    pub waiting: bool,
    pub wait: Option<ThreadWait>,
    pub exception_depth: u32,
}

/// A wait or critical-section acquire that yielded back to the scheduler.
#[derive(Clone)]
pub(super) enum ThreadWait {
    Handles {
        handles: Vec<u64>,
        wait_all: bool,
    },
    CriticalSection {
        cs_ptr: u64,
    },
    Cond {
        cv: u64,
        lock: CondLock,
        woken: bool,
        timed_out: bool,
    },
    Srw {
        lock: u64,
        exclusive: bool,
    },
    InitOnce {
        once: u64,
        func: u64,
        param: u64,
        context: u64,
    },
}

/// Lock released around a condition-variable wait and reacquired afterwards.
#[derive(Clone, Copy)]
pub(super) enum CondLock {
    CriticalSection(u64),
    Srw { lock: u64, exclusive: bool },
}

impl GuestThread {
    pub fn primary(
        teb_base: u64,
        tls_array_base: u64,
        stack_end: u64,
        stack_reserve_low: u64,
        committed_low: u64,
        root_rsp: u64,
    ) -> Self {
        Self {
            id: 1,
            teb_base,
            tls_array_base,
            stack_end,
            stack_reserve_low,
            committed_low,
            root_rsp,
            start: 0,
            param: 0,
            saved: None,
            saved_frame_rsp: root_rsp,
            started: true,
            exited: false,
            waiting: false,
            wait: None,
            exception_depth: 0,
        }
    }
}

/// Static TLS block copied into each new thread.
#[derive(Clone)]
pub(super) struct StaticTlsTemplate {
    pub slot: u32,
    pub bytes: Vec<u8>,
    pub block_size: u64,
}

/// Loaded module start used for `DLL_THREAD_ATTACH`.
#[derive(Clone)]
pub(super) struct ThreadAttachModule {
    pub base: u64,
    pub entry: u64,
    pub tls_callbacks: Vec<u64>,
}
