//! Translation policy shared by the lowerings and the owner arbiter (A64A-ROLE-9).
//! Prices for generated code are AArch64 instruction words. The offload
//! actuator additionally needs nanoseconds to predict a scheduling deadline.

pub(crate) mod region;

pub(crate) mod tier1 {
    /// Dispatch observations stop accumulating once the owner can decide.
    #[cfg(native)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Heat(pub u8);

    #[cfg(native)]
    impl Heat {
        pub fn arrive(&mut self, threshold: u8) -> bool {
            if self.0 < threshold {
                self.0 += 1;
            }
            self.0 >= threshold
        }
    }

    pub const MAX_INSTRUCTIONS: usize = 96;
    pub const LOOP_LIMIT: usize = 1024;
    pub const WIDE_WEIGHT: usize = 4;
    pub const MAX_DEPTH: u8 = 8;
    /// The weighted instructions of an i386 leaf and its continuation.
    const INLINE_ROOM: usize = 24;

    pub fn inline_call(depth: u8, room: usize, stop: impl FnOnce() -> bool) -> bool {
        depth < MAX_DEPTH && room > INLINE_ROOM && !stop()
    }

    pub const INLINE_BODY_BYTES: u32 = 64;
    pub const NATIVE_REGION_MIN: u32 = 128;
    pub const NATIVE_REGION_MAX: u32 = 1024;
    pub const CHANNEL_BATCH: u32 = 64;

    pub const BLOCK_UNITS: u64 = 256;
    #[cfg(native)]
    pub const CHAIN_LEN: usize = 3;
    #[cfg(native)]
    pub const INITIAL_CACHE_LEN: usize = 8 << 20;
    #[cfg(native)]
    pub const FALLBACK_CACHE_LEN: usize = 64 << 20;
    #[cfg(native)]
    pub const MAX_CACHE_LEN: usize = 512 << 20;
    #[cfg(native)]
    pub const PROMOTION: u8 = 4;
    #[cfg(native)]
    pub const CHECK_AFTER: u32 = 8;
    /// Maximum ahead-of-time main-path successor units emitted in one `translate` call.
    #[cfg(native)]
    pub const MAX_EAGER_SUCCESSORS: usize = 4;
}

/// Static limits of the AMD64 tiers. `executor::amd64::plan` turns what the
/// owner observes into decisions against them.
#[cfg(native)]
pub(crate) mod amd64 {
    /// The most guest instructions that a cold unit decodes on one path. An
    /// entry with exactly this many was cut short and can hide a longer loop.
    pub const TRACE: usize = 64;
    /// Arrivals before a loop goes to the optimizer, or before a withdrawn
    /// link is offered again.
    pub const HOT: u8 = 8;

    /// The fewest instructions that a private slice must have. The owner and
    /// its lease cost more than the form saves on fewer.
    pub const LEAST: u64 = 2048;
    /// Refusals in a row after which the ordinary body takes over for good.
    pub const REFUSALS: u32 = 8;
    /// The slices of a loop whose length admission cannot tell, when a longer
    /// one leaves the accessible memory.
    pub const PROBES: [u64; 3] = [u64::MAX, 1024, 256];
    /// The most ranges of pages kept across visits. Beyond it only those of
    /// the current visit stay, even if they alone are more.
    pub const HELD: usize = 16;

    // Count whole guest iterations. Reserve enough work to repay a wake
    // even for a two-lane split, then limit the time between owner polls.
    pub const MIN_OFFLOAD_WORK: u64 = 65_536;
    pub const MIN_LANE_WORK: u64 = 32_768;
    pub const MAX_ROUND_WORK: u64 = 512_000;
    pub const MAX_BACKOFF: u16 = 1024;
    pub const MAX_LANES: usize = 8;
    /// Loops queued, compiling or waiting for the owner.
    pub const MAX_JOBS: usize = 16;
    /// Bounded PAUSE spin burst before returning cleanly to the owner so ready
    /// peer threads and interrupts are serviced promptly.
    pub const PAUSE_BURST: u32 = 128;
    /// Default serial execution slice for unoptimized / stitched chains.
    /// Optimized loop regions keep `worker::COMPUTATION_SLICE` so `address::prove`
    /// turn bounds remain invariant.
    pub const SERIAL_SLICE: u32 = 1 << 18;

    // Saving the registers and leasing the pages costs as much as a few dozen
    // compiled iterations. Shorter kernel runs stay in the compiled loop.
    pub const MIN_BLOCK_BYTES: u64 = 4096;
    // A linked copy can return straight to the last iteration. Count only
    // bytes the call itself copies, excluding the first and last iterations.
    pub const MIN_LINKED_COPY_BYTES: u64 = 768;
    pub const MIN_ROWS: u64 = 28;
    pub const MIN_PACK: u64 = 24;

    /// Entries compiled ahead of the guest.
    pub mod warm {
        /// Units compiling or waiting for the owner, including withdrawn ones.
        /// This also bounds the decoding and placement of one step.
        pub const WINDOW: usize = 512;
        pub const BATCH: usize = 32;
        /// Code for entries which may never run. Live code can use the rest.
        pub const MAX_BYTES: usize = crate::policy::tier1::MAX_CACHE_LEN / 4;
    }
}

pub(crate) mod resident {
    pub const MAX_PLAIN_FACTS: usize = 8;
    pub const MAX_DOMAIN_GUARDS: usize = 4;

    #[cfg(native)]
    pub const HOT: u32 = 64;
    #[cfg(native)]
    pub const VERSIONS: usize = 3;
    #[cfg(native)]
    pub const MISSES: u32 = 4;
    /// Rejected appends double the retry period at most this many times.
    #[cfg(native)]
    pub const MAX_RETRY_DOUBLINGS: u32 = 24;
    #[cfg(native)]
    pub const DOMAIN_MISS_SAMPLE: u32 = 4;
    #[cfg(native)]
    pub const SAMPLE: u32 = 8;
    #[cfg(native)]
    pub const PROBES: u8 = 8;
    #[cfg(native)]
    pub const PROBATION: u32 = 256;
    /// The longest trace whose primary path a form may leave to go around an
    /// instruction. Building longer ones costs more than their few remaining
    /// iterations give back.
    pub const PRIMARY_CUT_TRACE: usize = 64;
    #[cfg(native)]
    pub const CHECKED_FAULTS: u64 = 2;
    /// Maximum finished optimizations installed in one non-blocking owner run slice.
    #[cfg(native)]
    pub const MAX_INSTALLS_PER_RUN: usize = 4;

    #[cfg(native)]
    pub fn cut_pays(exits: u64, visits: u64) -> bool {
        // Cutting loses a transfer and resident work on each affected
        // iteration. Recovery pays an owner exit on every cold occurrence.
        const CUT_WORDS: u64 = 32;
        const RECOVERY_WORDS: u64 = 256;
        exits >= 2 && exits * RECOVERY_WORDS > visits * CUT_WORDS
    }

    /// Whether a Block(0) entry domain guard remains cumulatively profitable:
    /// saved work across in-domain iterations must cover the entry guard cost
    /// on all arrivals plus the extra fallback cost on out-of-domain misses.
    #[cfg(native)]
    pub fn domain_guard_pays(
        in_domain_entries: u64,
        in_domain_iterations: u64,
        misses: u64,
        guard_words: u32,
        saved_per_iter: u32,
    ) -> bool {
        const FALLBACK_WORDS: u64 = 32;
        let saved = in_domain_iterations.saturating_mul(u64::from(saved_per_iter));
        let guard_cost = in_domain_entries
            .saturating_add(misses)
            .saturating_mul(u64::from(guard_words));
        let miss_cost = misses.saturating_mul(FALLBACK_WORDS);
        saved >= guard_cost.saturating_add(miss_cost)
    }
}

pub(crate) mod proved {
    // Bounded ordinary-window search and checked indirect call/return.
    pub const SPAN_SEARCH_WORDS: u32 = 84;
    pub const INDIRECT_CALL_WORDS: u32 = 8;

    #[cfg(native)]
    pub const ROW_SAMPLE: u32 = 32;
    #[cfg(native)]
    pub const ROW_PROBE_WORDS: u64 = 8 * 1024;

    /// Row entry failures precede guest effects. A short profitable-work
    /// check is ordinary routing and never contributes to withdrawal.
    #[derive(Clone, Copy, Debug)]
    #[repr(u8)]
    pub(crate) enum RowFailure {
        Target,
        Range,
        Alias,
        Parameter,
        Count,
        Span,
    }

    impl RowFailure {
        // Page bounds and a moving stream's alias can change at the next row.
        // Other failures can wait for a new owner run or an outside arrival.
        #[cfg(native)]
        pub fn defer_backedge(self) -> bool {
            !matches!(self, Self::Range | Self::Alias)
        }
    }

    /// Estimated cost in host instruction words, against the scalar path.
    #[derive(Clone, Copy, Debug)]
    pub struct RowPrice {
        pub guard: u32,
        pub saved: u32,
        pub row_savings: u32,
        pub count_register: Option<u8>,
    }

    pub fn minimum_work(overhead: u32, saved: u32) -> Option<u32> {
        (saved != 0).then(|| overhead.div_ceil(saved))
    }
}

pub(crate) mod worker {
    pub const COMPUTATION_SLICE: u32 = 1 << 16;
    pub const RECALL_GRACE: u32 = 8;
    pub const PROOF_STEPS: usize = 128 * 1024;
    pub const PARAMETER_WORDS: usize = 32;
    pub const GATHERED_WORDS: usize = 4096;

    #[cfg(native)]
    pub const REOFFER: u32 = 64;
    #[cfg(native)]
    pub const RESPECIALIZE: u8 = 2;
    /// A helper's wake latency before sampling its actual claims.
    #[cfg(native)]
    pub const WAKE_NS: u64 = 50_000;
}

#[cfg(all(native, test))]
mod tests {
    use super::tier1;

    // spec: A64A-ROLE-9
    #[test]
    fn i386_reserves_space_for_an_inlined_call() {
        // I386 keeps 24 weighted instructions free beyond the call.
        assert!(tier1::inline_call(0, 25, || false));
        assert!(!tier1::inline_call(0, 24, || false));
        assert!(!tier1::inline_call(0, 25, || true));
        assert!(tier1::inline_call(1, 25, || false));
    }
}
