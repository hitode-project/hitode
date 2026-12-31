//! Unified AMD64 native execution engine: preserves the legacy single-step
//! `RegisterJit` alongside the new continuous block cache and tiered SSA engine.

pub mod stats;
pub use crate::translate::front::amd64::block::FallbackReason;
pub use stats::Amd64Stats;

#[cfg(native)]
mod cache;
#[cfg(native)]
mod disk;
#[cfg(native)]
mod engine;
#[cfg(native)]
mod kernels;
#[cfg(native)]
mod pixels;
#[cfg(native)]
mod register;

#[cfg(native)]
pub use cache::{Amd64BlockCache, Amd64BlockKey};
#[cfg(native)]
pub use disk::Amd64DiskStats;
#[cfg(native)]
pub use engine::{Amd64BlockEngine, Amd64SliceConfig, Amd64SliceOutcome};
#[cfg(native)]
pub use register::{
    PendingModify, PendingRead, PendingWrite, ReadFollow, RegisterJit, StepOutcome,
};
