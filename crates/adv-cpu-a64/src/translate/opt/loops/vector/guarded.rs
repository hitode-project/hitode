//! Stores that only some iterations reach, as in a copy with a color key.
//! A strip stores all of its lanes at once, none, or each one whose
//! iteration stores.

use super::flow::Guard;
use super::{BatchBody, BatchEmitter, Block, Program, Reg, Step, VReg, Value, Work};
use crate::encode::Size::X;
use crate::encode::{Arr, fmov_from_v, mvn, str, strb, strh, vshrn, vumov};

/// What a strip does if any of its lanes store.
pub(super) struct Stored {
    mask: VReg,
    /// Whether a lane of ones in the mask stores.
    ones: bool,
    /// The computation of what follows.
    pub steps: Vec<Step>,
    pub value: VReg,
    /// The store of the whole vector.
    pub whole: Vec<Step>,
    pub retained: Vec<(Value, u32, VReg)>,
}

impl Stored {
    pub fn new(mask: VReg, ones: bool) -> Self {
        Self {
            mask,
            ones,
            steps: Vec::new(),
            value: mask,
            whole: Vec::new(),
            retained: Vec::new(),
        }
    }
}

pub(super) struct Body {
    pub program: Program,
    pub guard: Guard,
    pub stored: Stored,
}

impl Body {
    fn retain(&self, emitter: &mut BatchEmitter<'_, '_>, lane: u32) {
        let log2 = self.program.shape.arr().log2();
        for &(value, bits, from) in &self.stored.retained {
            emitter.retain(value, bits, (from, log2, lane));
        }
    }
}

impl BatchBody for Body {
    fn priced(&self) -> bool {
        true
    }

    fn lower_preheader(&self, emitter: &mut BatchEmitter<'_, '_>) {
        self.program.lower_preheader(emitter);
    }

    fn lower(&self, emitter: &mut BatchEmitter<'_, '_>) {
        // The lanes that store, four bits for each byte, and the others.
        const STORE: Reg = Reg::new(0);
        const SKIP: Reg = Reg::new(1);
        // A spilled register passes through `ADDRESS`.
        const AT: Reg = Reg::new(2);
        const DATA: Reg = Reg::new(17);
        let (stream, stored) = (self.guard.stream, &self.stored);
        // The strip has charged each lane if there is more to it.
        let [skips, stores] = self.guard.charges.unwrap_or_default();
        let width = u32::from(stream.width);
        let lanes = u32::from(self.program.shape.lanes());
        let log2 = self.program.shape.arr().log2();
        let here = |emitter: &mut BatchEmitter<'_, '_>| emitter.asm().offset() as u32 / 4;
        let [none, all, exit] = [(); 3].map(|()| emitter.asm().label());

        let start = here(emitter);
        self.program.lower(emitter);
        let bits = VReg::new(28);
        emitter.asm().emit(vshrn(Arr::B8, bits, stored.mask, 4));
        if stored.ones {
            emitter.asm().emit(fmov_from_v(X, STORE, bits));
        } else {
            emitter
                .asm()
                .emit_all(&[fmov_from_v(X, SKIP, bits), mvn(X, STORE, SKIP)]);
        }
        emitter.asm().cbz(X, false, STORE, none);
        let common = here(emitter) - start;
        self.program.lower_steps(&stored.steps, emitter, 0);
        if stored.ones {
            emitter.asm().emit(mvn(X, SKIP, STORE));
        }
        emitter.asm().cbz(X, false, SKIP, all);
        let some = here(emitter) - start;

        // Lanes lie in memory order. The first iteration has the last one in
        // a loop that runs down.
        let first = if stream.stride < 0 { lanes - 1 } else { 0 };
        let low = stream
            .addr
            .shifted(first.wrapping_mul(stream.stride as u32));
        emitter.count_class(2);
        let mixed = here(emitter);
        emitter.debit(skips * lanes as i32);
        emitter.address_in(AT, low);
        let mut lane_words = 0;
        for iteration in 0..lanes {
            let lane = first.abs_diff(iteration);
            let next = emitter.asm().label();
            let from = here(emitter);
            emitter.asm().tbz(false, STORE, (4 * lane) << log2, next);
            let store = match width {
                1 => strb,
                2 => strh,
                _ => |rt, rn, offset| str(crate::encode::Size::W, rt, rn, offset),
            };
            emitter.asm().emit_all(&[
                vumov(log2, DATA, stored.value, lane),
                store(DATA, AT, width * lane),
            ]);
            self.retain(emitter, lane);
            emitter.debit(stores - skips);
            emitter.asm().bind(next);
            lane_words = here(emitter) - from;
        }
        emitter.asm().b(exit);
        let mixed = some + here(emitter) - mixed - lanes * (lane_words - 1);

        emitter.asm().bind(none);
        emitter.count_class(0);
        let from = here(emitter);
        emitter.debit(skips * lanes as i32);
        emitter.asm().b(exit);
        let nothing = common + here(emitter) - from;

        emitter.asm().bind(all);
        emitter.count_class(1);
        let from = here(emitter);
        self.program.lower_steps(&stored.whole, emitter, 0);
        self.retain(emitter, first.abs_diff(lanes - 1));
        emitter.debit(stores * lanes as i32);
        let whole = some + here(emitter) - from;
        emitter.asm().bind(exit);

        // The words of a mixed strip are linear in the lanes that store.
        for (stored, words) in [
            (0, nothing),
            (lanes, whole),
            (1, mixed + lane_words - 1),
            (lanes - 1, mixed + (lanes - 1) * (lane_words - 1)),
        ] {
            emitter.price_class(Work::Stores([lanes - stored, stored]), words);
        }
    }

    fn through(&self) -> &[Block] {
        &self.guard.blocks
    }
}
