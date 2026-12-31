//! Continuous AArch64 block lowering for AMD64 guest code.
//!
//! Shared by the native `Amd64BlockEngine` and host Unicorn ARM64 tests.

pub mod alu;
pub mod simd;

#[allow(unused_imports)]
pub use crate::translate::lower::amd64::{
    Amd64Exit, Amd64FaultKind, Amd64LinkKind, Amd64LinkSite, Amd64Runtime, CompiledAmd64Block, abi,
    emit_entry_trampoline, emit_exit_trampoline, emit_kernel_trampoline, emit_mem_read_trampoline,
    emit_mem_write_trampoline, mem,
};
#[cfg(test)]
pub use alu::compile_block;
#[cfg(all(test, emulator))]
pub use alu::compile_block_with_options;

#[cfg(all(test, emulator))]
mod tests;
