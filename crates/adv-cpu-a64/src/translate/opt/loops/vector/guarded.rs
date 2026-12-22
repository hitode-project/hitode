//! A store that only one side of a branch reaches, as in a copy with a
//! color key. A strip stores all of its lanes at once, none, or each one
//! whose iteration stores, and charges every iteration for its own path.
//! A register that only those iterations set takes the value of the last.

use super::{
    BatchBody, BatchEmitter, Block, ClassPath, Defs, Func, Loop, Op, Paths, Program, Reg, Step,
    Stream, Target, VReg, Value,
};
use crate::encode::Size::X;
use crate::encode::{Arr, fmov_from_v, mvn, str, strb, strh, vshrn, vumov};

pub(super) struct Guard {
    pub stream: Stream,
    /// The iterations where `cond` is `when` store.
    pub cond: Value,
    pub when: bool,
    /// What the edges of an iteration that stores charge, and of one that
    /// does not, with the blocks each runs.
    pub stores: (i32, ClassPath),
    pub skips: (i32, ClassPath),
}

impl Guard {
    /// The store of an arm that has exactly one, which none of its loads
    /// follow. `None` if the arm does anything else that has effects.
    fn store(func: &Func, lp: &Loop, defs: &Defs, arm: &[&Target]) -> Option<Option<Stream>> {
        let mut store = None;
        for edge in arm {
            for &(_, op) in &func.blocks[edge.block.0 as usize].insts {
                match op {
                    Op::Store { value, addr, .. } if store.is_none() => {
                        let addr = defs.address(&lp.blocks, addr);
                        store =
                            lp.streams.iter().copied().find(|s| {
                                s.addr == addr && s.access == super::Access::Store(value)
                            });
                        store?;
                    }
                    Op::Load { .. } if store.is_none() => {}
                    Op::PageCross { .. } | Op::FrameDisjoint { .. } | Op::Validate => {}
                    op if op.pure() => {}
                    _ => return None,
                }
            }
        }
        Some(store)
    }

    /// The guard of a branch at `block` whose edges reach one block again
    /// after `taken` and `fall`.
    pub fn new(
        (func, lp, defs): (&Func, &Loop, &Defs),
        cond: Value,
        (taken, fall): (&[&Target], &[&Target]),
        path: &[(Block, usize)],
        block: Block,
    ) -> Option<Self> {
        let side = |edges: &[&Target], edge: usize| {
            let (_, arm) = edges.split_last().unwrap();
            let charge = edges.iter().map(|t| t.charge).sum::<i32>();
            // Sixteen lanes of it fit one immediate.
            if charge.unsigned_abs() >= 256 {
                return None;
            }
            let mut blocks = path.to_vec();
            blocks.push((block, edge));
            blocks.extend(arm.iter().map(|t| (t.block, 0)));
            Some((Self::store(func, lp, defs, arm)?, (charge, blocks)))
        };
        let (taken, fall) = (side(taken, 0)?, side(fall, 1)?);
        let (stream, when, stores, skips) = match (taken, fall) {
            ((Some(stream), stores), (None, skips)) => (stream, true, stores, skips),
            ((None, skips), (Some(stream), stores)) => (stream, false, stores, skips),
            _ => return None,
        };
        Some(Self {
            stream,
            cond,
            when,
            stores,
            skips,
        })
    }

    pub fn follow(&mut self, step: (Block, usize)) {
        self.stores.1.push(step);
        self.skips.1.push(step);
    }
}

/// A strip that ends in `Step::Guarded`.
pub(super) struct Body {
    program: Program,
    guard: Guard,
    value: VReg,
    mask: VReg,
    /// Whether a lane of ones in the mask stores.
    ones: bool,
    /// The store of the whole vector.
    whole: Vec<Step>,
    retained: Vec<(Value, u32, VReg)>,
}

impl Body {
    pub fn new(mut program: Program, paths: Paths) -> Self {
        let guarded = |step: &Step| matches!(step, Step::Guarded { .. });
        let at = program.code.iter().position(guarded).unwrap();
        let mut whole = program.code.split_off(at);
        let retained = whole
            .extract_if(.., |step| matches!(step, Step::Retain(..)))
            .map(|step| match step {
                Step::Retain(value, bits, from) => (value, bits, from),
                _ => unreachable!(),
            })
            .collect();
        let Step::Guarded { value, mask, ones } = whole.remove(0) else {
            unreachable!()
        };
        Self {
            program,
            guard: paths.guard.unwrap(),
            value,
            mask,
            ones,
            whole,
            retained,
        }
    }

    fn retain(&self, emitter: &mut BatchEmitter<'_, '_>, lane: u32) {
        let log2 = self.program.shape.arr().log2();
        for &(value, bits, from) in &self.retained {
            emitter.retain(value, bits, (from, log2, lane));
        }
    }
}

impl BatchBody for Body {
    fn classed(&self) -> bool {
        true
    }

    fn lower_preheader(&self, emitter: &mut BatchEmitter<'_, '_>) {
        self.program.lower_preheader(emitter);
    }

    fn lower(&self, emitter: &mut BatchEmitter<'_, '_>) {
        const MASK: Reg = Reg::new(0);
        const OTHER: Reg = Reg::new(1);
        // A spilled register passes through `ADDRESS`.
        const AT: Reg = Reg::new(2);
        const DATA: Reg = Reg::new(17);
        let (stream, stores, skips) = (self.guard.stream, &self.guard.stores, &self.guard.skips);
        let width = u32::from(stream.width);
        let lanes = u32::from(self.program.shape.lanes());
        let log2 = self.program.shape.arr().log2();
        let bits = VReg::new(28);
        let here = |emitter: &mut BatchEmitter<'_, '_>| emitter.asm().offset() as u32 / 4;
        let start = here(emitter);
        self.program.lower(emitter);
        let [zeros, ones, exit] = [(); 3].map(|()| emitter.asm().label());
        emitter.asm().emit_all(&[
            // Four bits for each byte.
            vshrn(Arr::B8, bits, self.mask, 4),
            fmov_from_v(X, MASK, bits),
        ]);
        emitter.asm().cbz(X, false, MASK, zeros);
        emitter.asm().emit(mvn(X, OTHER, MASK));
        emitter.asm().cbz(X, false, OTHER, ones);
        let common = here(emitter) - start;

        // Lanes lie in memory order. The first iteration has the last one in
        // a loop that runs down.
        let first = if stream.stride < 0 { lanes - 1 } else { 0 };
        let low = stream
            .addr
            .shifted(first.wrapping_mul(stream.stride as u32));
        let mixed = here(emitter);
        emitter.count_class(2);
        emitter.charge(skips.0 * lanes as i32);
        emitter.address_in(AT, low);
        let test = if self.ones { MASK } else { OTHER };
        let mut lane_words = 0;
        for iteration in 0..lanes {
            let lane = first.abs_diff(iteration);
            let next = emitter.asm().label();
            let from = here(emitter);
            emitter.asm().tbz(false, test, (4 * lane) << log2, next);
            let store = match width {
                1 => strb,
                2 => strh,
                _ => |rt, rn, offset| str(crate::encode::Size::W, rt, rn, offset),
            };
            emitter.asm().emit_all(&[
                vumov(log2, DATA, self.value, lane),
                store(DATA, AT, width * lane),
            ]);
            self.retain(emitter, lane);
            emitter.charge(stores.0 - skips.0);
            emitter.asm().bind(next);
            lane_words = here(emitter) - from;
        }
        emitter.asm().b(exit);
        let mixed = here(emitter) - mixed - lanes * lane_words;

        let mut arm = |label, stored: bool| {
            emitter.asm().bind(label);
            let from = here(emitter);
            emitter.count_class(u8::from(stored));
            if stored {
                self.program.lower_steps(&self.whole, emitter, 0);
                self.retain(emitter, first.abs_diff(lanes - 1));
            }
            emitter.charge(if stored { stores.0 } else { skips.0 } * lanes as i32);
            if label == zeros {
                emitter.asm().b(exit);
            }
            here(emitter) - from
        };
        let (zero, one) = (arm(zeros, !self.ones), arm(ones, self.ones));
        emitter.asm().bind(exit);
        let (all, none) = if self.ones { (one, zero) } else { (zero, one) };

        let path = |count: u32| {
            let times = |path: &ClassPath, n: u32| path.repeat(n as usize);
            let mut first = times(&stores.1, count);
            first.extend(times(&skips.1, lanes - count));
            first
        };
        for (stored, words) in [
            (0, none),
            (lanes, all),
            (1, mixed + lanes + lane_words - 1),
            (lanes - 1, mixed + lanes + (lanes - 1) * (lane_words - 1)),
        ] {
            emitter.price_class(path(stored), Vec::new(), common + words);
        }
    }
}
