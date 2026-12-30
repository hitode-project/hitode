//! Native AMD64 execution bridge for the shared console executor.
//!
//! Routes `ConsoleEngine::Jit` through the unified continuous `Amd64BlockEngine`
//! (with caching, direct linking, Software TLBs and precise interpreter fallback).
//! Preserves the legacy single-step `RegisterJit` path for A/B benchmarking and
//! differential validation.

use adv_cpu::{
    amd64::{GuestAddressSpace, ScalarState, ScalarStep, ScalarStepError},
    amd64_jit::{
        Amd64BlockEngine, Amd64SliceOutcome, Amd64Stats, ReadFollow, RegisterJit, StepOutcome,
    },
};
use std::io;
use std::ops::Range;

/// Counts kept by the native console report, separate from retired instructions.
#[derive(Default)]
pub(super) struct NativeCounts {
    pub native_instructions: u64,
    pub checked_read_instructions: u64,
    pub checked_write_instructions: u64,
}

/// One legacy `RegisterJit` step, or a declined form the interpreter must run.
#[allow(dead_code)]
pub(super) enum NativeStep {
    Retired(ScalarStep),
    Fallback,
}

pub(super) fn new_block_engine() -> io::Result<Amd64BlockEngine> {
    Amd64BlockEngine::new().map_err(io::Error::other)
}

#[allow(dead_code)]
pub(super) fn new_legacy_jit() -> io::Result<RegisterJit> {
    RegisterJit::new().map_err(io::Error::other)
}

/// Execute one bounded native slice on the unified AMD64 block engine.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_slice(
    engine: &mut Amd64BlockEngine,
    memory: &mut GuestAddressSpace,
    state: &mut ScalarState,
    budget: u64,
    root_rsp: u64,
    stack_committed_low: u64,
    stack_end: u64,
    thunk_range: Option<Range<u64>>,
) -> io::Result<Amd64SliceOutcome> {
    engine
        .run_slice(
            state,
            memory,
            budget,
            root_rsp,
            stack_committed_low,
            stack_end,
            thunk_range,
        )
        .map_err(io::Error::other)
}

pub(super) fn sync_stats(engine: &Amd64BlockEngine) -> Amd64Stats {
    engine.stats.clone()
}

/// Execute one admitted legacy `RegisterJit` step, or ask the interpreter to run
/// a declined instruction or the checked plain root return.
#[allow(dead_code)]
pub(super) fn step_legacy(
    memory: &mut GuestAddressSpace,
    state: &mut ScalarState,
    jit: &mut RegisterJit,
    counts: &mut NativeCounts,
    root_rsp: u64,
) -> Result<NativeStep, io::Error> {
    let prepared = memory
        .with_executable_bytes(state.rip, |bytes| {
            // spec: EXEC-AMD64-26
            if state.regs[4] == root_rsp && bytes.first() == Some(&0xc3) {
                return Ok(Prepared::Fallback);
            }
            jit.step_or_prepare_memory(state, bytes)
                .map(Prepared::Native)
                .map_err(io::Error::other)
        })
        .map_err(ScalarStepError::Fetch)
        .map_err(super::guest_error)??;

    match prepared {
        Prepared::Fallback | Prepared::Native(StepOutcome::Declined) => Ok(NativeStep::Fallback),
        Prepared::Native(StepOutcome::Native) => {
            counts.native_instructions += 1;
            Ok(NativeStep::Retired(ScalarStep::Advanced))
        }
        Prepared::Native(StepOutcome::CheckedRead(read)) => {
            let returned = finish_read(memory, state, read, counts)?;
            Ok(NativeStep::Retired(if returned {
                ScalarStep::Returned
            } else {
                ScalarStep::Advanced
            }))
        }
        Prepared::Native(StepOutcome::CheckedWrite(write)) => {
            write_guest(memory, write.address(), write.value(), write.width())?;
            write.commit(state);
            counts.checked_write_instructions += 1;
            Ok(NativeStep::Retired(ScalarStep::Advanced))
        }
        Prepared::Native(StepOutcome::CheckedModify(modify)) => {
            let value = read_guest(memory, modify.address(), modify.width())?;
            match jit
                .finish_modify(state, modify, value)
                .map_err(io::Error::other)?
            {
                Some(write) => {
                    write_guest(memory, write.address(), write.value(), write.width())?;
                    write.commit(state);
                    counts.checked_read_instructions += 1;
                    counts.checked_write_instructions += 1;
                }
                None => counts.checked_read_instructions += 1,
            }
            Ok(NativeStep::Retired(ScalarStep::Advanced))
        }
    }
}

#[allow(dead_code, clippy::large_enum_variant)]
enum Prepared {
    Fallback,
    Native(StepOutcome),
}

#[allow(dead_code)]
fn finish_read(
    memory: &mut GuestAddressSpace,
    state: &mut ScalarState,
    mut read: adv_cpu::amd64_jit::PendingRead,
    counts: &mut NativeCounts,
) -> io::Result<bool> {
    loop {
        let value = read_guest(memory, read.address(), read.width())?;
        counts.checked_read_instructions += 1;
        match read.finish(state, value).map_err(super::guest_error)? {
            ReadFollow::Done => return Ok(false),
            ReadFollow::Read(next) => read = next,
            ReadFollow::Write(write) => {
                write_guest(memory, write.address(), write.value(), write.width())?;
                write.commit(state);
                counts.checked_write_instructions += 1;
                return Ok(false);
            }
        }
    }
}

#[allow(dead_code)]
fn read_guest(memory: &GuestAddressSpace, address: u64, width: usize) -> io::Result<u64> {
    let mut value = [0; 8];
    memory
        .read(address, &mut value[..width])
        .map_err(ScalarStepError::Read)
        .map_err(super::guest_error)?;
    Ok(u64::from_le_bytes(value))
}

#[allow(dead_code)]
fn write_guest(
    memory: &mut GuestAddressSpace,
    address: u64,
    value: u64,
    width: usize,
) -> io::Result<()> {
    memory
        .write(address, &value.to_le_bytes()[..width])
        .map_err(ScalarStepError::Write)
        .map_err(super::guest_error)
}
