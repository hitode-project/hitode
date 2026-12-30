//! Resident entry sensors and canonical event tails (A64-OPT-8).

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(u32)]
pub(crate) enum ResidentCold {
    Other,
    #[cfg(native)]
    HostFault,
    Validation,
    BlockedAccess,
    PageCross,
    FrameDisjoint,
    Division,
    Alignment,
    /// A value that the form relies on differs, as an indirect target.
    Unexpected,
    /// A locked operation reached shared or misaligned memory.
    Shared,
}

#[cfg(native)]
impl ResidentCold {
    pub(crate) fn decode(detail: u64) -> Option<(u32, Self)> {
        let reason = match detail >> 32 {
            0 => return None,
            n if n == ResidentCold::Validation as u64 => ResidentCold::Validation,
            n if n == ResidentCold::BlockedAccess as u64 => ResidentCold::BlockedAccess,
            n if n == ResidentCold::PageCross as u64 => ResidentCold::PageCross,
            n if n == ResidentCold::FrameDisjoint as u64 => ResidentCold::FrameDisjoint,
            n if n == ResidentCold::Division as u64 => ResidentCold::Division,
            n if n == ResidentCold::Alignment as u64 => ResidentCold::Alignment,
            n if n == ResidentCold::Unexpected as u64 => ResidentCold::Unexpected,
            n if n == ResidentCold::Shared as u64 => ResidentCold::Shared,
            _ => unreachable!("resident cold reason"),
        };
        Some((detail as u32, reason))
    }
}

/// One invariant indirect target carried by a prepared resident row form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowTarget {
    pub base: u8,
    pub offset: u32,
    pub value: u32,
}

pub(crate) use crate::policy::proved::RowFailure;

/// Slots for opt-in per-head counters. Conditional cases use ordered arms.
#[derive(Clone, Copy)]
pub(crate) enum Counter {
    Entry,
    MmxMiss,
    SpanMiss,
    Batch,
    Class(u8),
    RowEntry,
    RowArrival,
    RowShort,
}

pub(crate) const COUNTERS: usize = 25;

impl Counter {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Entry => 0,
            Self::MmxMiss => 1,
            Self::SpanMiss => 2,
            Self::Batch => 3,
            Self::Class(class) => 4 + usize::from(class),
            Self::RowEntry => 20,
            Self::RowArrival => 23,
            Self::RowShort => 24,
        }
    }
}

#[cfg(native)]
mod entry;
#[cfg(native)]
pub(crate) use entry::*;

/// Interpreter hosts still type-check the translator. Native builds export
/// the real split sensor from `entry`.
#[cfg(not(native))]
#[derive(Clone, Copy)]
pub(crate) struct SplitPoint {
    pub sensor: usize,
    pub threshold: usize,
    pub leave: usize,
}

#[cfg(not(native))]
pub(crate) fn split_sensor(
    _asm: &mut crate::asm::Asm,
    _count: crate::encode::Reg,
    _threshold: crate::asm::Label,
    _accepted: crate::asm::Label,
) {
}
