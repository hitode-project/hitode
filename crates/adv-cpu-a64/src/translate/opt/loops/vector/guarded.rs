//! Stores that only some iterations reach, as in a copy with a color key.
//! A strip stores all of its lanes at once, none, or each one whose
//! iteration stores.

use super::flow::Guard;
use super::{BatchBody, BatchEmitter, Program, Reg, Step, VReg, Value, Work};
use crate::encode::Size::X;
use crate::encode::{Arr, fmov_from_v, mvn, str, strb, strh, vshrn, vumov};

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
    pub fn new(mut program: Program, guard: Guard) -> Self {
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
            guard,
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
        let stream = self.guard.stream;
        // The strip has charged each lane if there is more to it.
        let [skips, stores] = self.guard.charges.unwrap_or_default();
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
        emitter.debit(skips * lanes as i32);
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
            emitter.debit(stores - skips);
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
            emitter.debit(if stored { stores } else { skips } * lanes as i32);
            if label == zeros {
                emitter.asm().b(exit);
            }
            here(emitter) - from
        };
        let (zero, one) = (arm(zeros, !self.ones), arm(ones, self.ones));
        emitter.asm().bind(exit);
        let (all, none) = if self.ones { (one, zero) } else { (zero, one) };

        for (stored, words) in [
            (0, none),
            (lanes, all),
            (1, mixed + lanes + lane_words - 1),
            (lanes - 1, mixed + lanes + (lanes - 1) * (lane_words - 1)),
        ] {
            let work = Work::Stores {
                blocks: self.guard.blocks.clone(),
                lanes: [lanes - stored, stored],
            };
            emitter.price_class(work, common + words);
        }
    }
}
