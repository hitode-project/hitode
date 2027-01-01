//! Instruction credit at each boundary of a translated region (A64-CTL-7).

#[derive(Clone)]
pub(crate) struct Budget {
    len: usize,
    owed: Vec<u32>,
}

impl Default for Budget {
    fn default() -> Self {
        Self::linear(0)
    }
}

impl Budget {
    /// A path with no internal skips needs no per-instruction storage.
    pub(crate) fn linear(len: usize) -> Self {
        Self {
            len,
            owed: Vec::new(),
        }
    }

    /// Refund on a fault before instruction i commits.
    pub(crate) fn owed(&self, i: usize) -> u32 {
        if self.owed.is_empty() {
            (self.len - i) as u32
        } else {
            self.owed[i]
        }
    }

    /// Refund on an exit after instruction i commits.
    pub(crate) fn unused(&self, i: usize) -> u32 {
        self.owed(i) - 1
    }

    /// Positive for a new reservation, negative for a shorter arm.
    pub(crate) fn net(&self, from: usize, to: usize) -> i64 {
        i64::from(self.owed(to)) - i64::from(self.unused(from))
    }
}
