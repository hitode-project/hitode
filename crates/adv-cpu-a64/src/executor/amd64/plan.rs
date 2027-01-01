//! Promotion and backoff of AMD64 loops. The owner reports what it observed
//! and applies the answer. Nothing here sees guest state, code or the cache.
use crate::policy::amd64::{
    HOT, LEAST, MAX_BACKOFF, MAX_ROUND_WORK, MIN_LANE_WORK, MIN_OFFLOAD_WORK, REFUSALS,
};

/// Whether the owner saw enough arrivals to look for a loop.
pub(super) fn hot(count: u64) -> bool {
    count >= u64::from(HOT)
}

/// Arrivals that the owner saw itself, up to the threshold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Heat(u8);

impl Heat {
    pub const HOT: Self = Self(HOT);

    /// Counts an arrival and says whether the threshold is reached.
    pub fn arrive(&mut self) -> bool {
        self.0 = (self.0 + 1).min(HOT);
        *self == Self::HOT
    }
}

/// How linked backedges reach an optimizer form, by its stub's offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Bridge {
    None,
    Pending(usize),
    Linked(usize),
    /// After withdrawal, require a stable run before patching a second time.
    Probing {
        offset: usize,
        heat: Heat,
    },
}

/// Where the owner must point the backedges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Relink {
    Form(usize),
    /// Each edge's own exit to the owner.
    Cold,
}

impl Bridge {
    /// Takes the result of a full owner slice. `reusable` says that the same
    /// proof can serve a linked arrival, and `exit` that the loop's exit
    /// continues in native code.
    pub fn visit(&mut self, reusable: bool, exit: impl FnOnce() -> bool) -> Option<Relink> {
        let restart = |offset| Self::Probing {
            offset,
            heat: Heat::default(),
        };
        if !reusable {
            return match *self {
                Self::Linked(offset) => {
                    *self = restart(offset);
                    Some(Relink::Cold)
                }
                Self::Probing { offset, .. } => {
                    *self = restart(offset);
                    None
                }
                Self::None | Self::Pending(_) => None,
            };
        }
        let offset = match self {
            Self::Pending(offset) => *offset,
            Self::Probing { offset, heat } => {
                if !heat.arrive() {
                    return None;
                }
                *offset
            }
            Self::None | Self::Linked(_) => return None,
        };
        if exit() {
            *self = Self::Linked(offset);
            Some(Relink::Form(offset))
        } else {
            // The exit can be cold or displaced by another RIP.
            *self = restart(offset);
            None
        }
    }
}

/// What an arrival does with a form that may have been refused before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arrival {
    Try,
    Skip,
    /// The ordinary body takes over for good.
    Retire,
}

/// Each refusal in a row doubles the arrivals left to the ordinary body.
#[derive(Default)]
pub(super) struct Backoff {
    skip: u32,
    refusals: u32,
}

impl Backoff {
    pub fn arrive(&mut self) -> Arrival {
        if self.refusals == REFUSALS {
            Arrival::Retire
        } else if self.skip != 0 {
            self.skip -= 1;
            Arrival::Skip
        } else {
            Arrival::Try
        }
    }

    /// Returns whether this was the last refusal allowed.
    pub fn refuse(&mut self) -> bool {
        self.refusals += 1;
        self.skip = 1 << self.refusals;
        self.refusals == REFUSALS
    }

    /// An uncounted loop may finish early. Only a full slice or a recovery
    /// prices a short visit. A caller's fuel limit says nothing about reuse.
    pub fn completed(&mut self, charged: u64, whole: bool, recovered: bool) {
        if charged < LEAST && (whole || recovered) {
            self.refuse();
        } else {
            self.refusals = 0;
        }
    }

    pub fn settled(&self) -> bool {
        self.refusals == 0
    }
}

/// Reject small rounds before the owner brings up a worker pool.
pub(super) fn split_iterations(trips: u64, fuel: u64, count: u64) -> Option<u64> {
    let iterations = trips.min(fuel.min(MAX_ROUND_WORK) / count);
    (iterations * count >= MIN_OFFLOAD_WORK).then_some(iterations)
}

pub(super) fn split_lanes(iterations: u64, count: u64, available: usize) -> Option<usize> {
    let lanes = available.min((iterations / MIN_LANE_WORK.div_ceil(count)) as usize);
    (lanes >= 2).then_some(lanes)
}

/// The delay before a loop is split again.
#[derive(Default)]
pub(super) struct Retry {
    delay: u16,
    skip: u16,
}

impl Retry {
    pub const LONGEST: Self = Self {
        delay: MAX_BACKOFF,
        skip: MAX_BACKOFF,
    };

    /// Counts an arrival and says whether it may try.
    pub fn arrive(&mut self) -> bool {
        let ready = !self.waiting();
        self.skip = self.skip.saturating_sub(1);
        ready
    }

    pub fn waiting(&self) -> bool {
        self.skip != 0
    }

    /// Waits twice as long as the last time.
    pub fn defer(&mut self) {
        self.delay = (self.delay * 2).clamp(1, MAX_BACKOFF);
        self.skip = self.delay;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: A64-AMD64-4
    #[test]
    fn a_withdrawn_link_waits_for_a_stable_run_and_a_native_exit() {
        let mut bridge = Bridge::Pending(8);
        assert_eq!(bridge.visit(false, || unreachable!()), None);
        assert_eq!(bridge, Bridge::Pending(8));
        assert_eq!(bridge.visit(true, || true), Some(Relink::Form(8)));
        assert_eq!(bridge.visit(true, || unreachable!()), None);
        assert_eq!(bridge, Bridge::Linked(8));
        assert_eq!(bridge.visit(false, || unreachable!()), Some(Relink::Cold));
        // An interrupted run starts over, and so does a cold exit.
        for last in [false, true] {
            for _ in 1..HOT {
                assert_eq!(bridge.visit(true, || unreachable!()), None);
            }
            assert_eq!(bridge.visit(last, || false), None);
        }
        for _ in 1..HOT {
            assert_eq!(bridge.visit(true, || unreachable!()), None);
        }
        assert_eq!(bridge.visit(true, || true), Some(Relink::Form(8)));
        assert_eq!(Bridge::None.visit(true, || unreachable!()), None);
    }

    // spec: A64-AMD64-3
    #[test]
    fn refusals_back_off_until_the_form_retires() {
        let mut backoff = Backoff::default();
        assert!(!backoff.refuse());
        backoff.completed(LEAST, true, false);
        assert!(backoff.settled());
        assert_eq!([(); 3].map(|()| backoff.arrive()), {
            use Arrival::{Skip, Try};
            [Skip, Skip, Try]
        });
        for n in 1..=REFUSALS {
            assert_eq!(backoff.refuse(), n == REFUSALS);
            if n < REFUSALS {
                for _ in 0..1 << n {
                    assert_eq!(backoff.arrive(), Arrival::Skip);
                }
                assert_eq!(backoff.arrive(), Arrival::Try);
            }
        }
        assert_eq!(backoff.arrive(), Arrival::Retire);
    }

    // spec: A64-AMD64-5
    #[test]
    fn a_split_waits_twice_as_long_up_to_a_bound() {
        let mut retry = Retry::default();
        assert!(retry.arrive());
        let mut delay = 1;
        for _ in 0..12 {
            retry.defer();
            let waited = std::iter::from_fn(|| (!retry.arrive()).then_some(())).count();
            assert_eq!(waited, delay);
            delay = (2 * delay).min(usize::from(MAX_BACKOFF));
        }
        retry = Retry::LONGEST;
        retry.defer();
        assert_eq!(retry.skip, MAX_BACKOFF);
    }
}
