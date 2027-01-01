//! Frame bytes that a form holds in registers. An access whose address is
//! RSP at entry plus a constant names its bytes, so overlapping accesses of
//! any widths share cells, and stores to the stack disappear from the loop.
//! Exits write the cells back relative to RSP at entry.
use super::super::frame::cells;
use super::admission::{Frame64, FrameAccess, frame_accesses};
use crate::translate::opt::ir::Func;
use std::collections::{BTreeMap, BTreeSet};

/// The general registers that an AMD64 form allocates.
const REGISTERS: usize = 17;
/// Those left to addresses and results between two instructions.
const SCRATCH: usize = 3;
/// The vector registers left beside the guest's sixteen and four results.
const VECTORS: usize = 6;

/// The promoted cells, and the accesses that go to them.
#[derive(Debug, Default)]
pub(super) struct Layout64 {
    /// In order, each 1, 2, 4 or 8 bytes wide, or a vector's 16.
    pub cells: Vec<Frame64>,
    /// Whether an instruction writes each cell.
    pub written: Vec<bool>,
    /// From an instruction and its direction to the offset it accesses.
    accesses: BTreeMap<(u64, bool), i32>,
    /// Whether RBP addresses some of the cells.
    pub pointer: bool,
}

/// An access whose bytes cells can hold.
struct Cells<'a> {
    offset: i32,
    end: i32,
    access: &'a FrameAccess,
}

impl FrameAccess {
    pub(super) fn end(&self) -> i64 {
        self.offset + i64::from(self.width)
    }
}

impl Layout64 {
    /// Chooses the cells of a form whose accesses all go to memory. `used`
    /// counts the registers that the guest code itself needs.
    pub fn new(func: &Func, pointer: Option<u64>, used: usize) -> Self {
        let mut accesses = frame_accesses(func, pointer);
        // Bytes that accesses share are promoted together or not at all.
        let mut groups: Vec<(i64, i64, usize)> = Vec::new();
        let mut spans: Vec<_> = accesses.iter().map(|a| (a.offset, a.end())).collect();
        spans.sort_unstable();
        for (start, end) in spans {
            match groups.last_mut() {
                Some((_, last, uses)) if start < *last => {
                    *last = end.max(*last);
                    *uses += 1;
                }
                _ => groups.push((start, end, 1)),
            }
        }
        // Cells have dword offsets, and so must the end of the last one.
        let near = |n: i64| i32::try_from(n).ok();
        let mut groups: Vec<_> = (groups.into_iter())
            .filter_map(|(start, end, uses)| Some((near(start)?, near(end)?, uses)))
            .collect();
        accesses.retain(|a| {
            let mut groups = groups.iter().map(|&(start, end, _)| start..end);
            near(a.offset).is_some_and(|at| groups.any(|group| group.contains(&at)))
        });
        let accesses: Vec<_> = (accesses.iter())
            .map(|a| Cells {
                offset: a.offset as i32,
                end: a.end() as i32,
                access: a,
            })
            .collect();
        let mut bytes = BTreeSet::new();
        let mut cuts = BTreeSet::new();
        for a in &accesses {
            bytes.extend(a.offset..a.end);
            cuts.extend([a.offset, a.end]);
        }
        let mut split = Vec::new();
        for (mut offset, mut left) in cells(&bytes, &cuts) {
            while left != 0 {
                let width = 1 << left.min(8).ilog2();
                split.push(Frame64 {
                    offset,
                    width,
                    vector: false,
                });
                offset += i32::from(width);
                left -= width;
            }
        }
        groups.sort_by_key(|&(start, _, uses)| (std::cmp::Reverse(uses), start));
        let mut room = REGISTERS.saturating_sub(SCRATCH + used);
        let mut vectors = VECTORS;
        let mut kept = BTreeSet::new();
        for (start, end, _) in groups {
            let mut inside = accesses.iter().filter(|a| (start..end).contains(&a.offset));
            // Vector registers keep a cell that only they load and store.
            if inside.all(|a| a.access.vector && (a.offset, a.end) == (start, end)) {
                if vectors > 0 {
                    vectors -= 1;
                    kept.insert(start);
                    split.retain(|c| !(start..end).contains(&c.offset));
                    split.push(Frame64 {
                        offset: start,
                        width: (end - start) as u8,
                        vector: true,
                    });
                }
                continue;
            }
            let mut inside = accesses.iter().filter(|a| (start..end).contains(&a.offset));
            if inside.any(|a| a.access.width == 16) {
                continue;
            }
            let inside: Vec<_> = (split.iter())
                .filter(|c| (start..end).contains(&c.offset))
                .collect();
            if inside.len() <= room {
                room -= inside.len();
                kept.extend(inside.into_iter().map(|c| c.offset));
            }
        }
        split.retain(|c| kept.contains(&c.offset));
        split.sort_by_key(|c| c.offset);
        let accesses: Vec<_> = (accesses.into_iter())
            .filter(|a| kept.contains(&a.offset))
            .collect();
        let written = |c: &Frame64| {
            let mut stores = accesses.iter().filter(|a| a.access.store);
            stores.any(|a| (a.offset..a.end).contains(&c.offset))
        };
        Self {
            written: split.iter().map(written).collect(),
            cells: split,
            pointer: accesses.iter().any(|a| a.access.pointer),
            accesses: (accesses.iter())
                .map(|a| ((a.access.pc, a.access.store), a.offset))
                .collect(),
        }
    }

    /// How many loads and stores of an iteration go to cells.
    pub fn traffic(&self) -> [usize; 2] {
        let stores = self.accesses.keys().filter(|(_, store)| *store).count();
        [self.accesses.len() - stores, stores]
    }

    /// The cells of an access, by index, with their distance from its start.
    pub fn find(&self, pc: u64, store: bool, width: u8) -> Option<Vec<(usize, u8)>> {
        let start = *self.accesses.get(&(pc, store))?;
        let range = start..start + i32::from(width);
        let inside = self.cells.iter().enumerate();
        Some(
            inside
                .filter(|(_, c)| range.contains(&c.offset))
                .map(|(i, c)| (i, (c.offset - start) as u8))
                .collect(),
        )
    }
}
