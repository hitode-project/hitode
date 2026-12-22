//! Registers that add up a value from each iteration, or combine them with
//! exclusive or. Any order gives the same bits, so a strip combines its lanes
//! first and leaves the register exact. If something else in the iteration
//! uses the register, each lane gets its value from those of earlier lanes.

use super::{
    Access, Arr, BTreeSet, Binary, Builder, Cell, IntOp, IntUnary, Logic, Mask, Op, OpCode, Same,
    Shape, Stream, Tree, Type, Value, Values, low_mask,
};

pub(super) struct Sum {
    /// Whether it combines with exclusive or.
    pub xor: bool,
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
    /// How many iterations earlier.
    lag: u32,
    /// The bytes that the strip needs from before it, and how many to load.
    bytes: u32,
    loaded: u32,
}

/// The lanes of a register that changes in each iteration.
#[derive(Clone, Copy)]
pub(super) struct Running {
    xor: bool,
    /// What the iteration adds.
    added: Option<usize>,
    /// The register after it.
    after: usize,
}

/// What an iteration adds.
#[derive(Clone, PartialEq)]
struct Terms {
    /// Each with whether it is subtracted.
    always: Vec<(Term, bool)>,
    chosen: Option<Box<Tree<Terms>>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Term {
    Value(Value),
    Constant(u32),
}

impl Terms {
    fn any(&self, test: &impl Fn(Term, bool) -> bool) -> bool {
        self.always.iter().any(|&(term, minus)| test(term, minus))
            || self
                .chosen
                .as_ref()
                .is_some_and(|tree| tree.any(&|terms| terms.any(test)))
    }

    /// What every iteration adds, if that is one constant.
    fn constant(&self) -> Option<u32> {
        if self.chosen.is_some() {
            return None;
        }
        self.always
            .iter()
            .try_fold(0u32, |sum, &(term, minus)| match term {
                Term::Constant(n) if minus => Some(sum.wrapping_sub(n)),
                Term::Constant(n) => Some(sum.wrapping_add(n)),
                Term::Value(_) => None,
            })
    }

    /// The most one iteration adds, or the bits it can change.
    fn most(&self, xor: bool, most: &impl Fn(Term) -> u32) -> u64 {
        let join = |a: u64, b: u64| if xor { a | b } else { a.saturating_add(b) };
        let always = self.always.iter().map(|&(term, _)| u64::from(most(term)));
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
        let terms = self.terms(param, next, bits, (&xor, &Cell::new(64)))?;
        Some(Sum {
            xor: xor.get()?,
            bits,
            totals: self.same_bits(next, bits),
            terms,
        })
    }

    /// Finds the groups of loads that read what earlier iterations store.
    pub fn find_echoes(&mut self) {
        let groups = self.loop_.groups();
        for reads in &groups {
            let Some((writes, lag)) = groups
                .iter()
                .find_map(|writes| Some((writes, self.loop_.lag(reads, writes)?)))
            else {
                continue;
            };
            let columns = reads.iter().zip(writes);
            let echoes = columns.map(|(&(_, read), &(_, write))| self.echo(read, write, lag));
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

    fn echo(&self, read: Stream, write: Stream, lag: u32) -> Option<(Value, Echo)> {
        let (Access::Load(param), Access::Store(next)) = (read.access, write.access) else {
            return None;
        };
        let guard = self.paths.guard.as_ref();
        if self.func.ty(param) != Type::I32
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
    ) -> Option<Terms> {
        let low = u32::MAX >> (32 - bits);
        let mut terms = Terms {
            always: Vec::new(),
            chosen: None,
        };
        while v != param {
            budget.set(budget.get().checked_sub(1)?);
            if let Some(tree) = self.paths.selects.get(&v) {
                let leaf = |&v: &Value| {
                    let terms = self.terms(param, v, bits, (xor, budget))?;
                    Some(Tree::Leaf(terms))
                };
                terms.chosen = Some(Box::new(tree.graft(&leaf)?));
                break;
            }
            if let Some(inner) = self.passes_bits(v, bits) {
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
            terms.always.push(match self.defs.constant(term) {
                // An addition of the complement is how a decrement may look.
                Some(n) if op != IntOp::Xor && bits == 32 && (n as i32) < 0 => {
                    (Term::Constant((n as u32).wrapping_neg()), !minus)
                }
                Some(n) => (Term::Constant(n as u32 & low), minus),
                None => (Term::Value(term), minus),
            });
            v = inner;
        }
        Some(terms)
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
        let negated = !sum.xor && !sum.terms.any(&|_, minus| !minus);
        // A lane as wide as the register wraps as it does. A narrower one
        // must hold every total.
        if lane < low {
            let most = |term| match term {
                Term::Value(v) => values.may_set(v),
                Term::Constant(n) => n,
            };
            if !negated && sum.terms.any(&|_, minus| minus)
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
        if let Some(total) = self.terms(&sum.terms, how)? {
            let (xor, bits) = (sum.xor, sum.bits);
            self.effect(
                OpCode::Reduce {
                    param,
                    bits,
                    xor,
                    negated,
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
        for &(term, minus) in &terms.always {
            let term = match term {
                Term::Value(v) => self.scalar(v, how.mask)?,
                Term::Constant(n) => self.constant(u128::from(n & how.mask)),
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
            return None;
        }
        let arr = self.shape.arr();
        if let Some(iv) = iv {
            let now = self.emit(OpCode::Current(param), Vec::new());
            let by = iv.stride as u32;
            let steps = self.steps(0, by);
            return Some(Some(self.binary(Binary::Same(Same::Add, arr), now, steps)));
        }
        let running = match self.totals.get(&param) {
            Some(&running) => running?,
            None => {
                self.totals.insert(param, None);
                let running = self.run(param, sum.unwrap(), echo, low_mask(width) & low)?;
                self.totals.insert(param, Some(running));
                running
            }
        };
        let Some(added) = running.added.filter(|_| v == param) else {
            return Some(Some(running.after));
        };
        let undo = combination(running.xor, true, arr);
        Some(Some(self.binary(undo, running.after, added)))
    }

    /// A multiple of a value for each iteration, from the first multiple.
    fn steps(&mut self, first: u32, by: u32) -> usize {
        let bits = self.shape.arr().bits();
        let lanes = 128 / bits;
        let mut all = 0;
        for iteration in 0..lanes {
            let step = by.wrapping_mul(first + iteration) & (u32::MAX >> (32 - bits));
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
        let mut after = now;
        if let Some(by) = sum.terms.constant().filter(|_| !sum.xor && lag == 1) {
            let steps = self.steps(1, by);
            after = self.binary(combine, now, steps);
        } else if let Some(added) = added {
            // Each pass doubles the iterations a lane has the terms of.
            let zero = self.constant(0);
            let mut run = added;
            let mut bytes = lag * arr.bits() / 8;
            while bytes < 16 {
                let earlier = if self.backwards() {
                    self.emit(OpCode::Slide(bytes), vec![run, zero])
                } else {
                    self.emit(OpCode::Slide(16 - bytes), vec![zero, run])
                };
                run = self.binary(combine, run, earlier);
                bytes *= 2;
            }
            after = self.binary(combine, now, run);
        }
        Some(Running {
            xor: sum.xor,
            added,
            after,
        })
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
