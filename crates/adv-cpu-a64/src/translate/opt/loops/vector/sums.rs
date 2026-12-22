//! Registers that add up a value from each iteration, or combine them with
//! exclusive or. Any order gives the same bits, so a strip combines its lanes
//! first and leaves the register exact.

use super::{
    BTreeSet, Binary, Builder, Cell, IntOp, IntUnary, Logic, Mask, Op, OpCode, Same, Shape, Tree,
    Type, Value, Values, low_mask,
};

pub(super) struct Sum {
    /// Whether it combines with exclusive or.
    pub xor: bool,
    /// The low bits of the register that change.
    pub bits: u32,
    terms: Terms,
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
        let xor = Cell::new(None);
        let terms = self.terms(param, next, bits, (&xor, &Cell::new(64)))?;
        Some(Sum {
            xor: xor.get()?,
            bits,
            terms,
        })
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
            // Only the low bits matter, so these change nothing.
            let (op, a, b) = match self.defs.op(v)? {
                Op::IntUnary(IntUnary::ZeroExtend8 | IntUnary::SignExtend8, a) if bits == 8 => {
                    v = a;
                    continue;
                }
                Op::IntUnary(IntUnary::ZeroExtend16 | IntUnary::SignExtend16, a) if bits <= 16 => {
                    v = a;
                    continue;
                }
                Op::Int(IntOp::And, a, b)
                    if self.defs.constant(b).is_some_and(|b| b as u32 & low == low) =>
                {
                    v = a;
                    continue;
                }
                Op::Int(IntOp::Or, a, b) if self.may_set(a) & low == 0 => {
                    v = b;
                    continue;
                }
                Op::Int(IntOp::Or, a, b) if self.may_set(b) & low == 0 => {
                    v = a;
                    continue;
                }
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
            let op = if how.xor {
                Binary::Logic(Logic::Eor)
            } else if minus == how.negated {
                Binary::Same(Same::Add, arr)
            } else {
                Binary::Same(Same::Sub, arr)
            };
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
