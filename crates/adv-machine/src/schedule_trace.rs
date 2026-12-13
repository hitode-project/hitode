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
//! owner thread's retired host instructions and cycles since it started, 0.
//! Their per-frame deltas do not depend on host load, core type or frequency.
//! poll_idle: guest µs to the round's deadline (u64::MAX for none), 1 if every ready context
//! settled (PROC-CLOCK-5) else 0 (quiet round). host_wait (stamped at its end):
//! requested ns, waited ns, 1 if signaled. input: message, wparam, lparam.
use std::io::{self, Write};
use std::time::Instant;

/// The calling thread's retired instructions and cycles.
#[cfg(target_os = "macos")]
fn thread_counts() -> Option<(u64, u64)> {
    unsafe extern "C" {
        // libsystem_kernel; kind 1 fills instructions then cycles.
        fn thread_selfcounts(kind: i32, counts: *mut u64, size: usize) -> i32;
    }
    let mut counts = [0u64; 2];
    // SAFETY: the buffer holds the two counters kind 1 writes.
    (unsafe { thread_selfcounts(1, counts.as_mut_ptr(), size_of_val(&counts)) } == 0)
        .then_some((counts[0], counts[1]))
}

#[cfg(not(target_os = "macos"))]
fn thread_counts() -> Option<(u64, u64)> {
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
        if let Some((instructions, cycles)) = self.sink.is_some().then(thread_counts).flatten() {
            self.event("frame_host", context, instructions, cycles, 0);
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
    #[test]
    fn thread_counts_grow_with_work() {
        let (instructions, cycles) = super::thread_counts().unwrap();
        let sum = (0..100_000u64).fold(0u64, |a, n| std::hint::black_box(a ^ n));
        std::hint::black_box(sum);
        let (later, later_cycles) = super::thread_counts().unwrap();
        assert!(later - instructions >= 100_000 && later_cycles > cycles);
    }
}
