//! Backward liveness for complete, contiguous target passes. Uploads remain
//! barriers: their fresh content keys do not prove a full pixel overwrite.
use super::{Kind, ResourceKey as Content, damage::Inputs, key::hash};
use rustc_hash::FxHashSet as HashSet;
use smallvec::SmallVec;

#[derive(Clone)]
pub(crate) struct Effects {
    pass: u128,
    barrier: bool,
    clear: bool,
    draw_bounds: Option<adv_device::surface::Rect>,
    reads: Inputs<Content>,
    pub(super) read_versions: Inputs<Option<u128>>,
    writes: SmallVec<[(Content, bool); 1]>,
}
#[derive(Default)]
pub(crate) struct Plan {
    effects: Vec<Effects>,
    skipped: Vec<bool>,
    clear_masks: Vec<u8>,
    covered: HashSet<Content>,
}
impl Plan {
    pub fn record(
        &mut self,
        kind: Kind,
        reads: Inputs<Content>,
        read_versions: Inputs<Option<u128>>,
        writes: SmallVec<[(Content, bool); 1]>,
        bounds: adv_device::surface::Rect,
        retain: bool,
    ) -> Option<Effects> {
        let effect = Effects {
            pass: hash(writes.first().map(|(k, _)| (k.0, k.1))),
            barrier: kind == Kind::Upload,
            clear: kind == Kind::Clear,
            draw_bounds: (kind == Kind::Draw).then_some(bounds),
            reads,
            read_versions,
            writes,
        };
        let saved = retain.then(|| effect.clone());
        self.effects.push(effect);
        saved
    }
    pub fn can_merge(&self, first: usize, next: usize) -> bool {
        let a = &self.effects[first];
        let b = &self.effects[next];
        // The run has one read set. Each extension checks the newest preceding
        // write because older members have already passed the same check.
        *a.reads == *b.reads
            && *a.read_versions == *b.read_versions
            && !self.effects[next - 1]
                .writes
                .iter()
                .any(|(k, _)| b.reads.contains(k))
    }

    pub fn replay(&mut self, effect: Effects) {
        self.effects.push(effect);
    }
    #[cfg(feature = "d3d9-counters")]
    pub fn bytes(reads: usize) -> usize {
        let spill = if reads > 1 {
            reads * (std::mem::size_of::<Content>() + std::mem::size_of::<Option<u128>>())
        } else {
            0
        };
        std::mem::size_of::<Effects>() + spill + 1
    }
    pub fn retains_aspects(&self, n: usize, selected: Option<&[Content]>) -> bool {
        self.effects[n].clear
            && selected.is_some_and(|keys| {
                self.effects[n]
                    .writes
                    .iter()
                    .any(|(key, _)| !keys.contains(key))
            })
    }

    pub fn truncate(&mut self, len: usize) {
        self.effects.truncate(len);
        self.skipped.clear();
        self.clear_masks.clear();
    }
    /// Keeps the effects of the commands a flush left unexecuted.
    pub fn retain(&mut self, keep: &[bool]) {
        let mut n = 0;
        self.effects.retain(|_| {
            n += 1;
            keep[n - 1]
        });
        self.skipped.clear();
        self.clear_masks.clear();
    }
    pub fn skip(&self, n: usize) -> bool {
        self.skipped.get(n).copied().unwrap_or(false)
    }
    pub fn outside_damage(&self, n: usize, clip: adv_device::surface::Rect) -> bool {
        self.effects[n]
            .draw_bounds
            .is_some_and(|r| r.clipped(clip).empty())
    }
    pub fn draw_bounds(&self, n: usize) -> Option<adv_device::surface::Rect> {
        self.effects[n].draw_bounds
    }
    /// Reorders live draws, whose dead-write marks and clear masks are equal.
    pub fn reorder(&mut self, start: usize, order: &[usize]) {
        super::planner::permute(&mut self.effects[start..start + order.len()], order);
    }
    pub fn clear_mask(&self, n: usize) -> u8 {
        self.clear_masks.get(n).copied().unwrap_or(7)
    }
    pub fn plan(&mut self) -> u64 {
        self.skipped.clear();
        self.skipped.resize(self.effects.len(), false);
        self.clear_masks.clear();
        self.clear_masks.resize(self.effects.len(), 7);
        let covered = &mut self.covered;
        covered.clear();
        let mut end = self.effects.len();
        #[cfg(feature = "d3d9-counters")]
        let mut count = 0;
        while end != 0 {
            let last = &self.effects[end - 1];
            let mut start = end - 1;
            if !last.barrier {
                while start != 0
                    && !self.effects[start - 1].barrier
                    && self.effects[start - 1].pass == last.pass
                {
                    start -= 1;
                }
            }
            let group = &self.effects[start..end];
            let mut dead_group = true;
            for (index, e) in group.iter().enumerate().rev() {
                let dead = !e.barrier
                    && !e.writes.is_empty()
                    && e.writes.iter().all(|(k, _)| covered.contains(k));
                if dead {
                    self.skipped[start + index] = true;
                    continue;
                }
                dead_group = false;
                let mut mask = 7;
                if e.clear {
                    let mut live_aspects = 0u8;
                    for &(k, _) in &e.writes {
                        if !covered.contains(&k) {
                            live_aspects |= 1 << k.2;
                        }
                    }
                    for &(k, _) in &e.writes {
                        if live_aspects & (1 << k.2) == 0 {
                            mask &= !(1 << k.2);
                        }
                    }
                }
                for &(k, overwrite) in &e.writes {
                    if e.clear && covered.contains(&k) {
                        continue;
                    }
                    if overwrite && !e.barrier {
                        covered.insert(k);
                    } else {
                        covered.remove(&k);
                    }
                }
                self.clear_masks[start + index] = mask;
                for k in e.reads.iter() {
                    covered.remove(k);
                }
            }
            #[cfg(feature = "d3d9-counters")]
            {
                count += u64::from(dead_group);
            }
            let _ = dead_group;
            end = start;
        }
        #[cfg(feature = "d3d9-counters")]
        {
            count
        }
        #[cfg(not(feature = "d3d9-counters"))]
        {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // spec: GFX-REC-9
    fn complete_overwrites_protect_reads_partial_writes_mips_and_aspects() {
        use crate::record::ResourceKey;
        let a = ResourceKey((1, 0), 0, 0);
        let b = ResourceKey((1, 0), 1, 0);
        let depth = ResourceKey((1, 0), 0, 1);
        let effect = |pass, reads, writes, barrier| Effects {
            pass,
            reads: Vec::into_iter(reads).collect(),
            writes: SmallVec::from_vec(writes),
            barrier,
            clear: false,
            draw_bounds: None,
            read_versions: Default::default(),
        };
        for (effects, skipped) in [
            (
                vec![
                    effect(1, vec![], vec![(a, false)], false),
                    effect(2, vec![], vec![(b, false)], false),
                    effect(1, vec![], vec![(a, true)], false),
                ],
                vec![true, false, false],
            ),
            (
                vec![
                    effect(1, vec![], vec![(a, false)], false),
                    effect(2, vec![a], vec![(b, false)], false),
                    effect(1, vec![], vec![(a, true)], false),
                ],
                vec![false, false, false],
            ),
            (
                vec![
                    effect(1, vec![], vec![(a, false)], false),
                    effect(2, vec![], vec![(b, false)], false),
                    effect(1, vec![], vec![(a, false)], false),
                ],
                vec![false, false, false],
            ),
            (
                vec![
                    effect(1, vec![], vec![(a, false), (depth, false)], false),
                    effect(2, vec![], vec![(b, false)], false),
                    effect(1, vec![], vec![(a, true)], false),
                ],
                vec![false, false, false],
            ),
            (
                vec![
                    effect(1, vec![], vec![(a, false)], false),
                    effect(2, vec![], vec![(b, true)], false),
                ],
                vec![false, false],
            ),
            (
                vec![
                    effect(1, vec![], vec![(a, false)], false),
                    effect(2, vec![], vec![(a, true)], true),
                ],
                vec![false, false],
            ),
            (
                vec![
                    effect(1, vec![], vec![(a, false)], false),
                    effect(2, vec![a], vec![(b, true)], false),
                    effect(1, vec![], vec![(a, true)], false),
                    effect(2, vec![], vec![(b, true)], false),
                ],
                vec![true, true, false, false],
            ),
        ] {
            let mut plan = Plan {
                effects,
                ..Default::default()
            };
            plan.plan();
            assert_eq!(plan.skipped, skipped);
            // Replanning and truncation never retain a stale skip verdict.
            plan.plan();
            assert_eq!(plan.skipped, skipped);
            plan.truncate(0);
            assert!(!plan.skip(0));
        }
        // A clear keeps only the components no later write fully replaces.
        let clear = |writes| Effects {
            clear: true,
            ..effect(1, vec![], writes, false)
        };
        let mut plan = Plan {
            effects: vec![
                clear(vec![(a, true), (depth, true)]),
                effect(1, vec![], vec![(a, false)], false),
                clear(vec![(depth, true)]),
            ],
            ..Default::default()
        };
        plan.plan();
        assert_eq!(plan.skipped, [false, false, false]);
        assert_eq!([0, 1, 2].map(|n| plan.clear_mask(n)), [7 & !(1 << 1), 7, 7]);
        plan.truncate(0);
        assert_eq!(plan.clear_mask(0), 7);

        // An MRT clear keeps color active whenever any cleared color target stays live.
        let mut mrt = Plan {
            effects: vec![
                clear(vec![(a, true), (b, true), (depth, true)]),
                clear(vec![(a, true)]),
                clear(vec![(depth, true)]),
            ],
            ..Default::default()
        };
        mrt.plan();
        assert_eq!(mrt.skipped, [false, false, false]);
        assert_eq!([0, 1, 2].map(|n| mrt.clear_mask(n)), [7 & !(1 << 1), 7, 7]);

        // Clearing both MRT color targets later strips color while keeping depth.
        let mut both_covered = Plan {
            effects: vec![
                clear(vec![(a, true), (b, true), (depth, true)]),
                clear(vec![(a, true)]),
                clear(vec![(b, true)]),
            ],
            ..Default::default()
        };
        both_covered.plan();
        assert_eq!(both_covered.skipped, [false, false, false]);
        assert_eq!(
            [0, 1, 2].map(|n| both_covered.clear_mask(n)),
            [7 & !1, 7, 7]
        );
    }
}
