//! Registers that add up a value from each iteration, or combine them with
//! exclusive or. Any order gives the same bits, so a strip combines its lanes
//! first and leaves the register exact. If something else in the iteration
//! uses the register, each lane gets its value from those of earlier lanes.
//!
//! An iteration may also multiply such a register by a constant, or rotate it
//! if it uses exclusive or. Both distribute over the combination, so each lane
//! is first multiplied or rotated as often as the later iterations do it.

use super::{
    Access, Arr, BTreeSet, BatchEmitter, Binary, Builder, Cell, IntOp, IntUnary, Logic, Mask, Op,
    OpCode, Same, Shape, Stream, Tree, Type, Value, Values, low_mask,
};

/// What an iteration does to a register before it adds to it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Turn {
    scale: u32,
    /// Bits to the right. One of the two does nothing.
    rotate: u32,
}

impl Turn {
    const NONE: Self = Self {
        scale: 1,
        rotate: 0,
    };

    /// This done `n` times.
    fn times(self, n: u32) -> Self {
        Self {
            scale: self.scale.wrapping_pow(n),
            rotate: self.rotate * n % 32,
        }
    }

    /// Both in this order. A multiplication loses bits that a rotation would
    /// bring back, so the two do not mix.
    fn then(self, next: Self) -> Option<Self> {
        let scales = self.scale != 1 || next.scale != 1;
        let rotates = self.rotate != 0 || next.rotate != 0;
        (!(scales && rotates)).then(|| Self {
            scale: self.scale.wrapping_mul(next.scale),
            rotate: (self.rotate + next.rotate) % 32,
        })
    }

    pub fn emit(self, emitter: &mut BatchEmitter<'_, '_>, param: Value, bits: u32) {
        if self.scale != 1 {
            emitter.scale(param, bits, self.scale);
        } else if self.rotate != 0 {
            emitter.rotate(param, self.rotate);
        }
    }

    fn of(self, n: u32) -> u32 {
        n.wrapping_mul(self.scale).rotate_right(self.rotate)
    }
}

pub(super) struct Sum {
    /// Whether it combines with exclusive or.
    pub xor: bool,
    turn: Turn,
    /// The low bits of the register that change.
    pub bits: u32,
    /// What holds these bits of the register after the iteration.
    pub totals: Vec<Value>,
    terms: Terms,
}

/// A load of what an earlier iteration of the strip stored, and how that adds
/// to it. Memory then takes the place of the register.
pub(super) struct Echo {
    sum: Sum,
    stream: Stream,
    /// The first stream of its group and of the group that stores there.
    pub groups: (usize, usize),
    /// How many iterations earlier.
    lag: u32,
    /// The bytes that the strip needs from before it, and how many to load.
    bytes: u32,
    loaded: u32,
}

/// The lanes of a register that changes in each iteration.
#[derive(Clone, Copy)]
pub(super) struct Running {
    /// What the iteration adds.
    added: Option<usize>,
    /// The register before the strip.
    now: usize,
    /// The register after the iteration.
    after: usize,
}

/// What an iteration adds.
#[derive(Clone, PartialEq)]
struct Terms {
    always: Vec<Added>,
    chosen: Option<Box<Tree<Terms>>>,
}

#[derive(Clone, Copy, PartialEq)]
struct Added {
    term: Term,
    minus: bool,
    /// What happens to the register, and so to this, later in the iteration.
    turn: Turn,
}

#[derive(Clone, Copy, PartialEq)]
enum Term {
    Value(Value),
    Constant(u32),
}

impl Terms {
    fn any(&self, test: &impl Fn(&Added) -> bool) -> bool {
        self.always.iter().any(test)
            || self
                .chosen
                .as_ref()
                .is_some_and(|tree| tree.any(&|terms| terms.any(test)))
    }

    /// What every iteration adds, if that is one constant.
    fn constant(&self, xor: bool) -> Option<u32> {
        if self.chosen.is_some() {
            return None;
        }
        self.always
            .iter()
            .try_fold(0u32, |sum, added| match added.term {
                Term::Constant(n) if xor => Some(sum ^ added.turn.of(n)),
                Term::Constant(n) if added.minus => Some(sum.wrapping_sub(added.turn.of(n))),
                Term::Constant(n) => Some(sum.wrapping_add(added.turn.of(n))),
                Term::Value(_) => None,
            })
    }

    /// The most one iteration adds, or the bits it can change.
    fn most(&self, xor: bool, most: &impl Fn(Term) -> u32) -> u64 {
        let join = |a: u64, b: u64| if xor { a | b } else { a.saturating_add(b) };
        let always = self.always.iter().map(|added| u64::from(most(added.term)));
        let chosen = self.chosen.as_ref().map_or(0, |tree| {
            let either = |a: u64, b: u64| if xor { a | b } else { a.max(b) };
            tree.fold(&|terms| terms.most(xor, most), &either)
        });
        always.fold(chosen, join)
    }
}

impl Values<'_> {
    /// How `next` adds to `param`, if that is all it does with it.
    pub fn sum(&self, param: Value, next: Value) -> Option<Sum> {
        if self.func.ty(param) != Type::I32 {
            return None;
        }
        let bits = match self.unchanged(param, next) {
            0 => 32,
            0xffff_0000 => 16,
            0xffff_ff00 => 8,
            _ => return None,
        };
        self.sum_of(param, next, bits)
    }

    fn sum_of(&self, param: Value, next: Value, bits: u32) -> Option<Sum> {
        let xor = Cell::new(None);
        let (terms, turn) = self.terms(param, next, bits, (&xor, &Cell::new(64)))?;
        let xor = xor.get().unwrap_or(turn.rotate != 0);
        let distributes = |turn: Turn| {
            if xor {
                turn.scale == 1
            } else {
                turn.rotate == 0
            }
        };
        if turn == Turn::NONE && terms.always.is_empty() && terms.chosen.is_none()
            || !distributes(turn)
            || terms.any(&|added| !distributes(added.turn))
        {
            return None;
        }
        Some(Sum {
            xor,
            turn,
            bits,
            totals: self.same_bits(next, bits),
            terms,
        })
    }

    /// Finds the groups of loads that read what earlier iterations store.
    pub fn find_echoes(&mut self, groups: &[Vec<(usize, Stream)>]) {
        for reads in groups {
            // The guards keep the other stores to such places apart.
            let Some((writes, lag)) = groups
                .iter()
                .filter_map(|writes| Some((writes, self.loop_.lag(reads, writes)?)))
                .min_by_key(|&(_, lag)| lag)
            else {
                continue;
            };
            let at = (reads[0].0, writes[0].0);
            let columns = reads.iter().zip(writes);
            let echoes = columns.map(|(&(_, read), &(_, write))| self.echo(read, write, at, lag));
            let Some(echoes) = echoes.collect::<Option<Vec<_>>>() else {
                continue;
            };
            // A pixel of several columns repeats after one iteration.
            if reads.len() > 1 && lag != 1 {
                continue;
            }
            for (param, echo) in echoes {
                self.totals
                    .extend(echo.sum.totals.iter().map(|&v| (v, param)));
                self.echoes.insert(param, echo);
            }
        }
    }

    fn echo(
        &self,
        read: Stream,
        write: Stream,
        groups: (usize, usize),
        lag: u32,
    ) -> Option<(Value, Echo)> {
        let (Access::Load(param), Access::Store(next)) = (read.access, write.access) else {
            return None;
        };
        let guard = self.paths.guard.as_ref();
        // Lanes as wide as the widest stream take the bytes before the strip
        // as they are.
        if self.func.ty(param) != Type::I32
            || self.loop_.streams.iter().any(|s| s.width > read.width)
            || guard.is_some_and(|guard| guard.stream.addr == write.addr)
        {
            return None;
        }
        let bytes = lag.checked_mul(u32::from(read.width))?;
        let loaded = match bytes {
            1 | 2 | 4 | 8 => bytes,
            3 | 6 => bytes.next_power_of_two(),
            _ => return None,
        };
        let sum = self.sum_of(param, next, u32::from(read.width) * 8)?;
        let echo = Echo {
            sum,
            stream: read,
            groups,
            lag,
            bytes,
            loaded,
        };
        Some((param, echo))
    }

    pub fn echoes(&self, group: &[(usize, Stream)]) -> bool {
        matches!(group[0].1.access, Access::Load(v) if self.echoes.contains_key(&v))
    }

    fn terms(
        &self,
        param: Value,
        mut v: Value,
        bits: u32,
        (xor, budget): (&Cell<Option<bool>>, &Cell<u32>),
    ) -> Option<(Terms, Turn)> {
        let low = u32::MAX >> (32 - bits);
        let mut terms = Terms {
            always: Vec::new(),
            chosen: None,
        };
        let mut turn = Turn::NONE;
        while v != param {
            budget.set(budget.get().checked_sub(1)?);
            if let Some(scale) = self.multiple(param, v, bits, &Cell::new(16)) {
                turn = Turn { scale, rotate: 0 }.then(turn)?;
                break;
            }
            if let Some(tree) = self.paths.selects.get(&v) {
                let leaf = |&v: &Value| {
                    let (terms, turn) = self.terms(param, v, bits, (xor, budget))?;
                    (turn == Turn::NONE).then_some(Tree::Leaf(terms))
                };
                if turn != Turn::NONE {
                    return None;
                }
                terms.chosen = Some(Box::new(tree.graft(&leaf)?));
                break;
            }
            if let Some(inner) = self.passes_bits(v, bits) {
                v = inner;
                continue;
            }
            if let Some((inner, by)) = self
                .turned(v)
                .filter(|(_, by)| by.rotate == 0 || bits == 32)
            {
                turn = by.then(turn)?;
                v = inner;
                continue;
            }
            let (op, a, b) = match self.defs.op(v)? {
                Op::Int(op @ (IntOp::Add | IntOp::Sub | IntOp::Xor), a, b) => (op, a, b),
                _ => return None,
            };
            if xor.replace(Some(op == IntOp::Xor)) == Some(op != IntOp::Xor) {
                return None;
            }
            let (inner, term) = match (self.depends(param, a), self.depends(param, b)) {
                (true, false) => (a, b),
                (false, true) if op != IntOp::Sub => (b, a),
                _ => return None,
            };
            let minus = op == IntOp::Sub;
            let (term, minus) = match self.defs.constant(term) {
                // An addition of the complement is how a decrement may look.
                Some(n) if op != IntOp::Xor && bits == 32 && (n as i32) < 0 => {
                    (Term::Constant((n as u32).wrapping_neg()), !minus)
                }
                Some(n) => (Term::Constant(n as u32 & low), minus),
                None => (Term::Value(term), minus),
            };
            terms.always.push(Added { term, minus, turn });
            v = inner;
        }
        Some((terms, turn))
    }

    /// The value that `v` multiplies by a constant or rotates.
    fn turned(&self, v: Value) -> Option<(Value, Turn)> {
        let Op::Int(op, a, b) = self.defs.op(v)? else {
            return None;
        };
        let by = |b| self.defs.constant(b).map(|n| n as u32);
        let scaled = |v, scale| Some((v, Turn { scale, rotate: 0 }));
        match op {
            IntOp::Mul => match by(b) {
                Some(n) => scaled(a, n),
                None => scaled(b, by(a)?),
            },
            IntOp::Shl => scaled(a, 1 << (by(b)? % 32)),
            IntOp::Ror => {
                let rotate = by(b)? % 32;
                Some((a, Turn { scale: 1, rotate }))
            }
            _ => None,
        }
    }

    /// Which multiple of `param` has the low `bits` of `v`.
    fn multiple(&self, param: Value, v: Value, bits: u32, budget: &Cell<u32>) -> Option<u32> {
        if v == param {
            return Some(1);
        }
        budget.set(budget.get().checked_sub(1)?);
        if let Some(inner) = self.passes_bits(v, bits) {
            return self.multiple(param, inner, bits, budget);
        }
        if let Some((inner, turn)) = self.turned(v).filter(|(_, turn)| turn.rotate == 0) {
            return Some(
                self.multiple(param, inner, bits, budget)?
                    .wrapping_mul(turn.scale),
            );
        }
        match self.defs.op(v)? {
            Op::Int(op @ (IntOp::Add | IntOp::Sub), a, b) => {
                let a = self.multiple(param, a, bits, budget)?;
                let b = self.multiple(param, b, bits, budget)?;
                Some(if op == IntOp::Add {
                    a.wrapping_add(b)
                } else {
                    a.wrapping_sub(b)
                })
            }
            _ => None,
        }
    }

    /// The value that gives `v` its low `bits` unchanged.
    fn passes_bits(&self, v: Value, bits: u32) -> Option<Value> {
        let low = u32::MAX >> (32 - bits);
        match self.defs.op(v)? {
            Op::IntUnary(IntUnary::ZeroExtend8 | IntUnary::SignExtend8, a) if bits == 8 => Some(a),
            Op::IntUnary(IntUnary::ZeroExtend16 | IntUnary::SignExtend16, a) if bits <= 16 => {
                Some(a)
            }
            Op::Int(IntOp::And, a, b) => {
                let mask = self.defs.constant(b)? as u32;
                (mask & low == low).then_some(a)
            }
            Op::Int(IntOp::Or, a, b) if self.may_set(a) & low == 0 => Some(b),
            Op::Int(IntOp::Or, a, b) if self.may_set(b) & low == 0 => Some(a),
            _ => None,
        }
    }

    /// `v` and the values it takes its low `bits` from.
    fn same_bits(&self, v: Value, bits: u32) -> Vec<Value> {
        std::iter::successors(Some(v), |&v| self.passes_bits(v, bits)).collect()
    }

    /// Whether iterations run down in memory.
    pub fn backwards(&self) -> bool {
        self.loop_.streams.iter().any(|s| s.stride < 0)
    }

    /// Whether `v` can come from `param` in this iteration.
    fn depends(&self, param: Value, v: Value) -> bool {
        let mut seen = BTreeSet::new();
        let mut next = vec![v];
        while let Some(v) = next.pop() {
            if v == param {
                return true;
            }
            if self.defs.invariant(&self.loop_.blocks, v) || !seen.insert(v) {
                continue;
            }
            if let Some(tree) = self.paths.selects.get(&v) {
                next.extend(tree.leaves());
            } else if let Some(op) = self.defs.op(v) {
                next.extend(op.uses());
            }
        }
        false
    }
}

fn combination(xor: bool, minus: bool, arr: Arr) -> Binary {
    if xor {
        Binary::Logic(Logic::Eor)
    } else if minus {
        Binary::Same(Same::Sub, arr)
    } else {
        Binary::Same(Same::Add, arr)
    }
}

/// How the lanes hold the terms of a sum.
#[derive(Clone, Copy)]
struct Lanes {
    xor: bool,
    /// Whether they hold what the register loses.
    negated: bool,
    /// The bits of each term that count.
    mask: u32,
}

impl Builder<'_> {
    pub fn sum(&mut self, param: Value, sum: &Sum) -> Option<()> {
        let values = self.values;
        let Shape::Scalar(width) = self.shape else {
            return None;
        };
        let lane = low_mask(width);
        let low = u32::MAX >> (32 - sum.bits);
        let negated = !sum.xor && !sum.terms.any(&|added| !added.minus);
        // A lane as wide as the register wraps as it does. A narrower one
        // must hold every total.
        if lane < low {
            if sum.turn != Turn::NONE || sum.terms.any(&|added| added.turn != Turn::NONE) {
                return None;
            }
            let most = |term| match term {
                Term::Value(v) => values.may_set(v),
                Term::Constant(n) => n,
            };
            if !negated && sum.terms.any(&|added| added.minus)
                || sum.terms.most(sum.xor, &most) > u64::from(lane)
            {
                return None;
            }
        }
        let how = Lanes {
            xor: sum.xor,
            negated,
            mask: lane & low,
        };
        let bits = sum.bits;
        if sum.turn != Turn::NONE
            && (sum.terms.constant(sum.xor).is_some() || self.totals.contains_key(&param))
        {
            let after = self.whole(param, how.mask)?.after;
            self.effect(OpCode::Last(param, bits), vec![after]);
            return Some(());
        }
        if let Some(total) = self.terms(&sum.terms, how)? {
            let lanes = u32::from(self.shape.lanes());
            let total = self.turn(total, sum.turn, |iteration| lanes - 1 - iteration);
            let xor = sum.xor;
            self.effect(
                OpCode::Reduce {
                    param,
                    bits,
                    xor,
                    negated,
                    turn: sum.turn.times(lanes),
                },
                vec![total],
            );
        }
        Some(())
    }

    /// What each lane adds, unless that is nothing.
    fn terms(&mut self, terms: &Terms, how: Lanes) -> Option<Option<usize>> {
        let arr = self.shape.arr();
        let mut total = match &terms.chosen {
            Some(tree) => self.chosen_terms(tree, how)?,
            None => None,
        };
        for &Added { term, minus, turn } in &terms.always {
            let term = match term {
                Term::Value(v) => {
                    let term = self.scalar(v, how.mask)?;
                    self.turn(term, turn, |_| 1)
                }
                Term::Constant(n) => self.constant(u128::from(turn.of(n) & how.mask)),
            };
            let op = combination(how.xor, minus != how.negated, arr);
            total = Some(match total {
                None if how.xor || minus == how.negated => term,
                None => {
                    let zero = self.constant(0);
                    self.binary(op, zero, term)
                }
                Some(total) => self.binary(op, total, term),
            });
        }
        Some(total)
    }

    fn chosen_terms(&mut self, tree: &Tree<Terms>, how: Lanes) -> Option<Option<usize>> {
        match tree {
            Tree::Leaf(terms) => self.terms(terms, how),
            Tree::Test(cond, sides) => {
                let cond = self.condition(*cond)?;
                let yes = self.chosen_terms(&sides[0], how)?;
                let no = self.chosen_terms(&sides[1], how)?;
                Some(self.either(cond, [yes, no]))
            }
        }
    }

    pub fn backwards(&self) -> bool {
        self.values.backwards()
    }

    /// The lanes of `v` if it is a register that changes in each iteration,
    /// or what an iteration makes of one. Fails if the register needs them
    /// for its own next value.
    pub fn running(&mut self, v: Value, mask: u32) -> Option<Option<usize>> {
        let values = self.values;
        let param = values.totals.get(&v).copied().unwrap_or(v);
        let iv = values.loop_.ivs.iter().find(|iv| iv.base == param);
        let echo = values.echoes.get(&param);
        let sum = echo
            .map(|echo| &echo.sum)
            .or_else(|| values.sums.get(&param));
        let bits = match (iv, sum) {
            (Some(_), _) => 32,
            (_, Some(sum)) => sum.bits,
            _ => return Some(None),
        };
        let Shape::Scalar(width) = self.shape else {
            return None;
        };
        let low = u32::MAX >> (32 - bits);
        if mask & !low != 0 {
            // The lanes hold anything above the bits of the register.
            if mask & !low & values.may_set(v) != 0 {
                return None;
            }
            let lanes = self.running(v, mask & low)??;
            let low = self.constant(u128::from(low));
            return Some(Some(self.binary(Binary::Logic(Logic::And), lanes, low)));
        }
        let arr = self.shape.arr();
        if let Some(iv) = iv {
            let now = self.emit(OpCode::Current(param), Vec::new());
            let by = iv.stride as u32;
            let steps = self.lanes(|iteration| by.wrapping_mul(iteration));
            return Some(Some(self.binary(Binary::Same(Same::Add, arr), now, steps)));
        }
        let Running { added, now, after } = self.whole(param, low_mask(width) & low)?;
        if v != param {
            return Some(Some(after));
        }
        if echo.is_none_or(|echo| echo.lag == 1) {
            // Each iteration starts with what the one before left.
            return Some(Some(self.slide(arr.bits() / 8, now, after)));
        }
        if sum?.turn != Turn::NONE {
            return None;
        }
        let undo = combination(sum?.xor, true, arr);
        Some(Some(
            added.map_or(now, |added| self.binary(undo, after, added)),
        ))
    }

    /// The lanes of a register or an echo.
    fn whole(&mut self, param: Value, mask: u32) -> Option<Running> {
        if let Some(&running) = self.totals.get(&param) {
            return running;
        }
        self.totals.insert(param, None);
        let values = self.values;
        let running = match values.echoes.get(&param) {
            Some(echo) => self.run(param, &echo.sum, Some(echo), mask)?,
            None => self.run(param, values.sums.get(&param)?, None, mask)?,
        };
        self.totals.insert(param, Some(running));
        Some(running)
    }

    /// Moves lanes this many bytes toward later iterations. Those of the last
    /// iterations of `earlier` take the first places.
    fn slide(&mut self, bytes: u32, earlier: usize, lanes: usize) -> usize {
        if self.backwards() {
            self.emit(OpCode::Slide(bytes), vec![lanes, earlier])
        } else {
            self.emit(OpCode::Slide(16 - bytes), vec![earlier, lanes])
        }
    }

    /// Does this to each lane, as often as its iteration says.
    fn turn(&mut self, lanes: usize, turn: Turn, times: impl Fn(u32) -> u32) -> usize {
        let arr = self.shape.arr();
        if turn.scale != 1 {
            let scales = self.lanes(|iteration| turn.times(times(iteration)).scale);
            return self.binary(Binary::Same(Same::Mul, arr), lanes, scales);
        }
        if turn.rotate == 0 {
            return lanes;
        }
        let bits = |iteration| turn.times(times(iteration)).rotate;
        let right = self.lanes(|iteration| bits(iteration).wrapping_neg());
        let left = self.lanes(|iteration| 32 - bits(iteration));
        let right = self.binary(Binary::Same(Same::Ushl, arr), lanes, right);
        let left = self.binary(Binary::Same(Same::Ushl, arr), lanes, left);
        self.binary(Binary::Logic(Logic::Orr), right, left)
    }

    /// A constant for each iteration.
    fn lanes(&mut self, value: impl Fn(u32) -> u32) -> usize {
        let bits = self.shape.arr().bits();
        let lanes = 128 / bits;
        let mut all = 0;
        for iteration in 0..lanes {
            let step = value(iteration) & (u32::MAX >> (32 - bits));
            let at = if self.backwards() {
                lanes - 1 - iteration
            } else {
                iteration
            };
            all |= u128::from(step) << (at * bits);
        }
        self.emit(OpCode::Lanes(all), Vec::new())
    }

    /// What the first iterations load from before the strip, over and over.
    fn before(&mut self, echo: &Echo) -> usize {
        let Echo { bytes, loaded, .. } = *echo;
        // The load ends or starts where that of the first iteration does, and
        // stays in the places that the strip accesses.
        let iteration = if self.backwards() {
            loaded / u32::from(echo.stream.width) - 1
        } else {
            0
        };
        let load = OpCode::Before(echo.stream, iteration, loaded);
        let block = self.emit(load, Vec::new());
        if bytes == loaded {
            return block;
        }
        let select = (0..16).fold(0, |all, at| {
            let from = if self.backwards() {
                loaded - 1 - (15 - at) % bytes
            } else {
                at % bytes
            };
            all | u128::from(from) << (at * 8)
        });
        let select = self.emit(OpCode::Lanes(select), Vec::new());
        self.emit(OpCode::Select, vec![block, select])
    }

    fn run(&mut self, param: Value, sum: &Sum, echo: Option<&Echo>, mask: u32) -> Option<Running> {
        let arr = self.shape.arr();
        let how = Lanes {
            xor: sum.xor,
            negated: false,
            mask,
        };
        let added = self.terms(&sum.terms, how)?;
        let now = match echo {
            Some(echo) => self.before(echo),
            None => self.emit(OpCode::Current(param), Vec::new()),
        };
        let lag = echo.map_or(1, |echo| echo.lag);
        let combine = combination(sum.xor, false, arr);
        let mut after = self.turn(now, sum.turn, |iteration| iteration / lag + 1);
        if let Some(by) = sum.terms.constant(sum.xor) {
            if by != 0 {
                let steps = self.lanes(|iteration| {
                    (0..iteration / lag).fold(by, |all, _| {
                        let all = sum.turn.of(all);
                        if sum.xor {
                            all ^ by
                        } else {
                            all.wrapping_add(by)
                        }
                    })
                });
                after = self.binary(combine, after, steps);
            }
        } else if let Some(added) = added {
            // Each pass doubles the iterations a lane has the terms of.
            let zero = self.constant(0);
            let mut run = added;
            let mut bytes = lag * arr.bits() / 8;
            let mut turn = sum.turn;
            while bytes < 16 {
                let earlier = self.slide(bytes, zero, run);
                let earlier = self.turn(earlier, turn, |_| 1);
                run = self.binary(combine, run, earlier);
                bytes *= 2;
                turn = turn.times(2);
            }
            after = self.binary(combine, after, run);
        }
        Some(Running { added, now, after })
    }

    /// The first value in the lanes of a mask and the second in the others,
    /// where none is zero.
    pub fn either(&mut self, cond: Mask, sides: [Option<usize>; 2]) -> Option<usize> {
        let mut masked = |lanes, side| {
            let (mask, op) = match side {
                Mask::Ones(mask) => (mask, Logic::And),
                Mask::Zeros(mask) => (mask, Logic::Bic),
                Mask::All | Mask::None => unreachable!("a comparison has a register"),
            };
            self.binary(Binary::Logic(op), lanes, mask)
        };
        Some(match sides {
            [None, None] => return None,
            [Some(yes), None] => masked(yes, cond),
            [None, Some(no)] => masked(no, !cond),
            [Some(yes), Some(no)] => self.blend(cond, yes, no),
        })
    }
}
