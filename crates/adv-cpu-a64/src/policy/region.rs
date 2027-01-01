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

    /// Reserve the longest path to an exit or a latch. Visit the primary
    /// successor first so an appended arm can use its already-priced join,
    /// even when the join precedes it in emission order. A successor outside
    /// the reservation (including a real call continuation) is None.
    pub(crate) fn plan(&mut self, len: usize, successors: impl Fn(usize) -> [Option<usize>; 2]) {
        self.len = len;
        self.owed.clear();
        if (0..len.saturating_sub(1)).all(|i| successors(i).contains(&Some(i + 1))) {
            return;
        }

        self.owed.resize(len, 0);
        let mut stack = Vec::new();
        for root in 0..len {
            if self.owed[root] != 0 {
                continue;
            }
            const ON_PATH: u32 = u32::MAX;
            stack.push(root);
            while let Some(&i) = stack.last() {
                self.owed[i] = ON_PATH;
                let edges = successors(i);
                if let Some(mut next) = edges.into_iter().flatten().find(|&to| self.owed[to] == 0) {
                    // Enter a fall-through chain at its start. Only an
                    // explicit transfer can then close a cycle, even if a
                    // branch targets the middle of a later chain.
                    while next > 0
                        && self.owed[next - 1] == 0
                        && successors(next - 1)[0] == Some(next)
                    {
                        next -= 1;
                    }
                    stack.push(next);
                    continue;
                }
                // A latch reserves the next iteration on its own edge.
                self.owed[i] = 1 + edges
                    .into_iter()
                    .flatten()
                    .map(|to| self.owed[to])
                    .filter(|&cost| cost != ON_PATH)
                    .max()
                    .unwrap_or(0);
                stack.pop();
            }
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
