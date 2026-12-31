//! Performance and correctness counters for the unified AMD64 JIT engine.

use crate::translate::front::amd64::block::FallbackReason;
use std::collections::BTreeMap;
use std::time::Duration;

/// Detailed runtime metrics for AMD64 interpretation, block JIT and SSA JIT.
/// Counts separate pure native steps from checked reads/writes and interpreter
/// fallbacks so coverage numbers remain strictly comparable across engines.
#[derive(Clone, Debug, Default)]
pub struct Amd64Stats {
    pub guest_instructions: u64,
    pub native_instructions: u64,
    pub checked_read_instructions: u64,
    pub checked_write_instructions: u64,
    pub interpreter_instructions: u64,
    pub compiled_blocks: u64,
    pub executed_blocks: u64,
    pub dispatches: u64,
    pub block_cache_hits: u64,
    pub block_cache_misses: u64,
    pub block_link_hits: u64,
    pub block_link_misses: u64,
    pub jit_compile_time: Duration,
    pub jit_execution_time: Duration,
    pub interpreter_execution_time: Duration,
    pub fallback_count: u64,
    pub fallback_reasons: BTreeMap<FallbackReason, u64>,
    pub translated_code_bytes: u64,
    pub optimized_blocks: u64,
    pub blend_iterations: u64,
    pub batched_rows: u64,
    pub parallel_blend_iterations: u64,
    pub kernel_iterations: u64,
    pub code_invalidations: u64,
    pub memory_slow_paths: u64,
}

impl Amd64Stats {
    pub fn average_instructions_per_dispatch(&self) -> f64 {
        if self.dispatches == 0 {
            0.0
        } else {
            self.guest_instructions as f64 / self.dispatches as f64
        }
    }

    pub fn record_fallback(&mut self, reason: FallbackReason) {
        self.fallback_count += 1;
        *self.fallback_reasons.entry(reason).or_insert(0) += 1;
    }

    pub fn json_fields(&self) -> String {
        format!(
            concat!(
                "\"executed_blocks\":{},\"compiled_blocks\":{},\"dispatches\":{},",
                "\"block_cache_hits\":{},\"block_cache_misses\":{},",
                "\"block_link_hits\":{},\"block_link_misses\":{},",
                "\"interpreter_instructions\":{},\"fallback_count\":{},",
                "\"translated_code_bytes\":{},\"optimized_blocks\":{},",
                "\"code_invalidations\":{},\"memory_slow_paths\":{},",
                "\"avg_instructions_per_dispatch\":{:.2},",
                "\"jit_compile_us\":{},\"jit_exec_us\":{},\"interp_exec_us\":{}"
            ),
            self.executed_blocks,
            self.compiled_blocks,
            self.dispatches,
            self.block_cache_hits,
            self.block_cache_misses,
            self.block_link_hits,
            self.block_link_misses,
            self.interpreter_instructions,
            self.fallback_count,
            self.translated_code_bytes,
            self.optimized_blocks,
            self.code_invalidations,
            self.memory_slow_paths,
            self.average_instructions_per_dispatch(),
            self.jit_compile_time.as_micros(),
            self.jit_execution_time.as_micros(),
            self.interpreter_execution_time.as_micros(),
        )
    }
}
