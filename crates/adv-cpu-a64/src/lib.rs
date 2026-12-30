//! AArch64 thin translator for the adv-cpu core.
//!
//! The facade selects this engine on every AArch64 host; the contracts live
//! in `docs/spec/a64.md`. Encoders are checked against
//! NDK clang vectors (`tools/cpu/a64_vectors.py`), and translated code runs
//! under Unicorn arm64 in host tests, so most work needs no device.

/// AMD64 execution and the shared long-mode guest interface.
pub mod amd64 {
    pub use crate::cpu::amd64::Amd64Cpu;
    pub use crate::executor::amd64::{Amd64Executor, CodeStore, ExecutionMode, ShadowReturn};
    pub use adv_cpu_core::amd64::*;

    #[cfg(all(test, unix))]
    mod differential;
}
pub use amd64::{Amd64Cpu, Amd64Executor};

pub mod asm;
#[cfg(native)]
mod cache;
#[cfg(native)]
pub use cache::prepare_code_pool;
#[cfg(target_os = "ios")]
pub use cache::{
    CodePoolSnapshot, code_pool_snapshot, code_pool_state, prepare_code_pool_after_attach,
    prepare_code_pool_if_debugged,
};
mod cpu;
pub mod encode;
mod executor;
mod facts;
pub mod jit_map;
#[cfg(native)]
mod native;
#[cfg(all(not(native), test, emulator))]
mod native {
    pub(crate) mod compile;
}
mod policy;
pub mod runtime;
pub mod translate;

pub use adv_cpu_core::*;
pub use cpu::Cpu;
pub use executor::{ExecutionContext, Executor, Stats};

#[cfg(all(test, emulator))]
mod emulator;
