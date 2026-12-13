//! Opt-in controller boundary observations; no instruction hook or JIT policy change.
//! TSV: host ns since enable, event, context, three event-specific numeric fields.
//! run_start: PC; run_end: PC, owner wall ns, inline host-service ns.
//! pick: yielded; lease/collect: token. block: kind (1 timer/2 object/3 set),
//! deadline or handle, thunk. wake: thunk, signaler context plus one (zero if
//! absent), reason (1 timeout/2 signal/3 set/4 notification). spin_yield: resume PC.
//! compute_offer: entry PC. compute_submit: worker assignment.
//! compute_done: retired instructions, execution ns, flags (1 local, 2 owner required).
//! compute_opt: of those, the instructions retired in optimized forms (only when nonzero).
//! compute_round: offered contexts, scope wall ns, admitted contexts.
//! Lease-to-collect includes queueing and completion delivery, not worker CPU time.
//! frame: completed guest-frame serial (not a shell observation or scanout),
//! owner work ns, frame period ns. frame_host (macOS, after each frame): the
//! owner thread's retired host instructions and cycles since it started, and
//! its cycles on the fastest cores. Instruction deltas do not depend on host
//! load or core type; cycle deltas compare only within one core type.
//! poll_idle: guest µs to the round's deadline (u64::MAX for none), 1 if every ready context
//! settled (PROC-CLOCK-5) else 0 (quiet round). host_wait (stamped at its end):
//! requested ns, waited ns, 1 if signaled. input: message, wparam, lparam.
use std::io::{self, Write};
use std::time::Instant;

/// The calling thread's retired instructions, cycles and cycles on the
/// fastest cores.
#[cfg(target_os = "macos")]
fn thread_counts() -> Option<[u64; 3]> {
    unsafe extern "C" {
        fn pthread_threadid_np(thread: *mut std::ffi::c_void, id: *mut u64) -> i32;
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut u64, size: i32) -> i32;
    }
    // PROC_PIDTHREADCOUNTS: a u16 level count, then for each performance level,
    // fastest first, instructions, cycles, user time, system time and energy.
    let mut words = [0u64; 1 + 5 * 4];
    let mut id = 0;
    // SAFETY: a null thread names the caller; the buffer is writable for its size.
    let written = unsafe {
        pthread_threadid_np(std::ptr::null_mut(), &mut id);
        proc_pidinfo(
            std::process::id() as i32,
            34,
            id,
            words.as_mut_ptr(),
            size_of_val(&words) as i32,
        )
    };
    // Only levels the kernel wrote whole.
    let whole = (written.max(0) as usize / size_of::<u64>()).saturating_sub(1) / 5;
    let levels = ((words[0] & 0xffff) as usize).min(whole);
    (levels > 0).then(|| {
        let level = |n: usize| (words[1 + 5 * n], words[2 + 5 * n]);
        let (instructions, cycles) = (0..levels)
            .map(level)
            .fold((0, 0), |(i, c), (li, lc)| (i + li, c + lc));
        [instructions, cycles, level(0).1]
    })
}

#[cfg(not(target_os = "macos"))]
fn thread_counts() -> Option<[u64; 3]> {
    None
}

#[derive(Default)]
pub struct ScheduleTrace {
    sink: Option<Box<dyn Write>>,
    start: Option<Instant>,
    remaining: usize,
    dropped: u64,
    error: Option<io::Error>,
}

impl ScheduleTrace {
    pub fn to_writer(mut sink: Box<dyn Write>) -> io::Result<Self> {
        writeln!(sink, "time_ns\tevent\tcontext\ta\tb\tc")?;
        Ok(Self {
            sink: Some(sink),
            start: Some(Instant::now()),
            remaining: 30_000_000,
            ..Self::default()
        })
    }

    pub fn enabled(&self) -> bool {
        self.sink.is_some()
    }

    /// Records the calling thread's retired instructions and cycles.
    pub fn host_counts(&mut self, context: u32) {
        if let Some([instructions, cycles, fastest]) =
            self.sink.is_some().then(thread_counts).flatten()
        {
            self.event("frame_host", context, instructions, cycles, fastest);
        }
    }

    pub fn event(&mut self, kind: &str, context: u32, a: u64, b: u64, c: u64) {
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        if self.error.is_some() {
            return;
        }
        if self.remaining == 0 {
            self.dropped += 1;
            return;
        }
        self.remaining -= 1;
        if let Err(error) = writeln!(
            sink,
            "{}\t{kind}\t{context}\t{a}\t{b}\t{c}",
            self.start.unwrap().elapsed().as_nanos()
        ) {
            self.error = Some(error);
        }
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if let Some(sink) = self.sink.as_mut() {
            if self.dropped != 0 {
                writeln!(
                    sink,
                    "{}\ttruncated\t0\t{}\t0\t0",
                    self.start.unwrap().elapsed().as_nanos(),
                    self.dropped
                )?;
                self.dropped = 0;
            }
            sink.flush()?;
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    /// Whether this process runs in a virtual machine, which exposes no
    /// thread counters.
    fn virtual_machine() -> bool {
        unsafe extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                value: *mut i32,
                size: *mut usize,
                new: *const std::ffi::c_void,
                new_size: usize,
            ) -> i32;
        }
        let (mut present, mut size) = (0, size_of::<i32>());
        // SAFETY: the value buffer is writable for its size.
        let ok = unsafe {
            sysctlbyname(
                c"kern.hv_vmm_present".as_ptr(),
                &mut present,
                &mut size,
                std::ptr::null(),
                0,
            )
        } == 0;
        ok && present != 0
    }

    #[test]
    fn thread_counts_grow_with_work() {
        let Some([instructions, cycles, fastest]) = super::thread_counts() else {
            assert!(virtual_machine(), "thread counters missing on hardware");
            return;
        };
        let sum = (0..100_000u64).fold(0u64, |a, n| std::hint::black_box(a ^ n));
        std::hint::black_box(sum);
        let [later, later_cycles, later_fastest] = super::thread_counts().unwrap();
        assert!(later - instructions >= 100_000 && later_cycles > cycles);
        assert!(fastest <= cycles && later_fastest <= later_cycles);
    }
}
