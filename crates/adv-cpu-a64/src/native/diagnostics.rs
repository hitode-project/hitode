//! Replay and floating-point observations shared by the owner and its workers.
use crate::runtime;

/// Per-region speculative failure and replay counts (keyed by region head EIP).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RegionSpeculation {
    /// Speculative guard or validation failures observed for this region.
    pub failures: u64,
    /// Rollbacks that replayed guest work (Tier-1, interpreter, or scalar tail).
    pub replays: u64,
    /// Guest instructions or strip lanes rolled back for speculative replay.
    pub replayed_instructions: u64,
    /// Failures specifically attributed to FP/numerical validation.
    pub validation_failures: u64,
}

impl RegionSpeculation {
    pub(crate) fn merge(&mut self, other: Self) {
        self.failures += other.failures;
        self.replays += other.replays;
        self.replayed_instructions += other.replayed_instructions;
        self.validation_failures += other.validation_failures;
    }
}

/// Floating-point protocol, speculation, versioning, spill, and fast-path
/// counters reported inside `Diagnostics`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FpDiagnostics {
    /// Host `msr fpcr` writes performed by translated code.
    pub fpcr_writes: u64,
    /// Host `mrs fpsr` reads performed by translated code.
    pub fpsr_reads: u64,
    /// FPSR sticky-bit folds into `CpuState::mxcsr`.
    pub fpsr_folds: u64,
    /// Host-call or cross-domain FPSR isolations.
    pub fpsr_isolations: u64,
    /// Speculative failures across regions (cold exits, domain misses, strip bailouts).
    pub fp_speculation_failures: u64,
    /// Speculative rollbacks that replayed guest work.
    pub fp_speculation_replays: u64,
    /// Guest instructions or strip lanes rolled back for speculative replay.
    pub fp_replayed_instructions: u64,
    /// Speculative failures attributed to FP/numerical validation.
    pub fp_validation_failures: u64,
    /// Specialized versions built across Tier-1 fact chains and optimized forms.
    pub fp_versions: u64,
    /// Version guard misses across Tier-1 fact chains and resident forms.
    pub fp_version_misses: u64,
    /// Tier-1 fact-version joins (key widenings on chain overflow).
    pub fp_version_joins: u64,
    /// Register-pressure spills in lowered optimized forms (excluding `Op::Snapshot`).
    pub fp_opt_spills: u64,
    /// Vector/FP (`F64`/`V128`) register-pressure spills in lowered optimized forms.
    pub fp_opt_vector_spills: u64,
    /// Total 16-byte spill cells allocated across lowered optimized forms.
    pub fp_opt_spill_cells: u64,
    /// Floating-point fast-path completions (vector strips and native FP fast paths).
    pub fp_fast_completions: u64,
    /// Completed FP vector strips (past admission and pre-store validation).
    pub fp_vector_strips: u64,
}

impl FpDiagnostics {
    pub(crate) fn absorb_runtime(&mut self, counters: runtime::FpCounters) {
        self.fpcr_writes += counters.fpcr_writes;
        self.fpsr_reads += counters.fpsr_reads;
        self.fpsr_folds += counters.fpsr_folds;
        self.fpsr_isolations += counters.fpsr_isolations;
        self.fp_fast_completions += counters.fast_completions;
        self.fp_vector_strips += counters.vector_strips;
        self.fp_speculation_failures += counters.strip_bails;
        self.fp_speculation_replays += counters.strip_bails;
        self.fp_replayed_instructions += counters.strip_replays;
        self.fp_validation_failures += counters.strip_bails;
    }

    pub(crate) fn record_speculation(&mut self, speculation: RegionSpeculation) {
        self.fp_speculation_failures += speculation.failures;
        self.fp_speculation_replays += speculation.replays;
        self.fp_replayed_instructions += speculation.replayed_instructions;
        self.fp_validation_failures += speculation.validation_failures;
    }
}
