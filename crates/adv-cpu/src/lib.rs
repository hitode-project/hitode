//! AArch64 execution facade. The machine drives x86-32 through [`backend`]
//! and long mode through [`amd64`].
pub use adv_cpu_a64::{Cpu as JitCpu, *};

/// The AArch64 execution engine.
pub type Cpu = JitCpu;
