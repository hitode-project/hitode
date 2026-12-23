//! The branches inside one iteration, as choices each lane makes.

use super::{Access, BTreeMap, Block, End, Func, Loop, Op, Stream, Target, Value};
use std::cell::Cell;

/// What a lane takes after the tests on its way.
#[derive(Clone, PartialEq)]
pub(super) enum Tree<T> {
    Leaf(T),
    /// The sides of a condition that holds and of one that does not.
    Test(Value, Box<[Tree<T>; 2]>),
}

impl<T: Clone + PartialEq> Tree<T> {
    /// A side that is absent never matters.
    fn test(cond: Value, sides: [Option<Self>; 2]) -> Option<Self> {
        match sides {
            [Some(a), Some(b)] if a == b => Some(a),
            [Some(a), Some(b)] => Some(Self::Test(cond, Box::new([a, b]))),
            [a, b] => a.or(b),
        }
    }

    /// Replaces each leaf, unless that fails for one of them.
    pub fn graft<U: Clone + PartialEq>(
        &self,
        leaf: &impl Fn(&T) -> Option<Tree<U>>,
    ) -> Option<Tree<U>> {
        match self {
            Self::Leaf(value) => leaf(value),
            Self::Test(cond, sides) => {
                let sides = [sides[0].graft(leaf)?, sides[1].graft(leaf)?];
                Tree::test(*cond, sides.map(Some))
            }
        }
    }

    /// Replaces each leaf, or drops it if no lane that matters takes it.
    pub fn map<U: Clone + PartialEq>(
        &self,
        leaf: &impl Fn(&T) -> Option<Tree<U>>,
    ) -> Option<Tree<U>> {
        match self {
            Self::Leaf(value) => leaf(value),
            Self::Test(cond, sides) => Tree::test(*cond, [sides[0].map(leaf), sides[1].map(leaf)]),
        }
    }

    pub fn leaves(&self) -> Vec<T> {
        match self {
            Self::Leaf(value) => vec![value.clone()],
            Self::Test(_, sides) => sides.iter().flat_map(Self::leaves).collect(),
        }
    }

    pub fn fold<U>(&self, leaf: &impl Fn(&T) -> U, join: &impl Fn(U, U) -> U) -> U {
        match self {
            Self::Leaf(value) => leaf(value),
            Self::Test(_, sides) => join(sides[0].fold(leaf, join), sides[1].fold(leaf, join)),
        }
    }

    pub fn any(&self, leaf: &impl Fn(&T) -> bool) -> bool {
        self.fold(leaf, &|a, b| a || b)
    }

    /// Whether every leaf and every condition passes.
    pub fn all(&self, leaf: &impl Fn(&T) -> bool, test: &impl Fn(Value) -> bool) -> bool {
        match self {
            Self::Leaf(value) => leaf(value),
            Self::Test(cond, sides) => test(*cond) && sides.iter().all(|side| side.all(leaf, test)),
        }
    }
}

/// The instructions an iteration retires on its edges.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Cost {
    pub fixed: i32,
    pub tests: Vec<(Value, [Cost; 2])>,
}

impl Cost {
    fn bound(&self, side: impl Fn(&Self) -> i32, of: impl Fn(i32, i32) -> i32) -> i32 {
        let tests = self.tests.iter().map(|(_, [a, b])| of(side(a), side(b)));
        self.fixed + tests.sum::<i32>()
    }

    pub fn least(&self) -> i32 {
        self.bound(Self::least, i32::min)
    }

    pub fn most(&self) -> i32 {
        self.bound(Self::most, i32::max)
    }
}

/// The stores that not every iteration reaches. An iteration makes at most
/// one of them, always to the same place.
pub(super) struct Guard {
    pub stream: Stream,
    pub blocks: Vec<Block>,
    pub value: Tree<Option<Value>>,
    /// What every iteration that skips and every one that stores retires,
    /// if that is all it depends on.
    pub charges: Option<[i32; 2]>,
}

#[derive(Default)]
pub(super) struct Paths {
    /// The parameters of the blocks after the head. Only lanes that reach
    /// the block have a meaningful one.
    pub selects: BTreeMap<Value, Tree<Value>>,
    pub cost: Cost,
    pub guard: Option<Guard>,
    pub branches: bool,
}

/// The blocks of one iteration by their topological position.
struct Flow<'a> {
    func: &'a Func,
    lp: &'a Loop,
    position: BTreeMap<Block, usize>,
    /// Whether the first position reaches the second. Each reaches itself.
    reaches: Vec<Vec<bool>>,
    /// The next block that every path passes.
    after: Vec<usize>,
    /// Limits the paths of one tree that no common block shortens.
    budget: Cell<u32>,
}

impl<'a> Flow<'a> {
    fn new(func: &'a Func, lp: &'a Loop) -> Self {
        let count = lp.blocks.len();
        let position = lp.blocks.iter().copied().zip(0..).collect();
        let mut flow = Self {
            func,
            lp,
            position,
            reaches: vec![vec![false; count]; count],
            after: vec![count - 1; count],
            budget: Cell::new(0),
        };
        for at in (0..count).rev() {
            flow.reaches[at][at] = true;
            let next = flow.next(at);
            for &(to, _) in &next {
                for end in to..count {
                    flow.reaches[at][end] |= flow.reaches[to][end];
                }
            }
            if let Some(after) = next
                .iter()
                .map(|&(to, _)| to)
                .reduce(|a, b| flow.meet(a, b))
            {
                flow.after[at] = after;
            }
        }
        flow
    }

    /// The edges inside the iteration.
    fn next(&self, at: usize) -> Vec<(usize, &'a Target)> {
        let block = self.lp.blocks[at];
        if block == self.lp.latch {
            return Vec::new();
        }
        let targets = self.func.blocks[block.0 as usize].end.targets();
        targets.map(|t| (self.position[&t.block], t)).collect()
    }

    /// The first block that every path from either passes.
    fn meet(&self, mut a: usize, mut b: usize) -> usize {
        while a != b {
            if a < b {
                a = self.after[a];
            } else {
                b = self.after[b];
            }
        }
        a
    }

    fn cond(&self, at: usize) -> Value {
        match &self.func.blocks[self.lp.blocks[at].0 as usize].end {
            End::Branch { cond, .. } => *cond,
            _ => unreachable!("only a branch has two edges"),
        }
    }

    fn spend(&self) -> Option<()> {
        self.budget.set(self.budget.get().checked_sub(1)?);
        Some(())
    }

    /// What `arrive` gives where a path from `at` enters the first of the
    /// blocks in `ends`. The outer option fails, and the inner one is for
    /// paths that enter none.
    fn until<T: Clone + PartialEq>(
        &self,
        at: usize,
        ends: &[usize],
        absent: &Option<Tree<T>>,
        arrive: &impl Fn(usize, &Target) -> T,
    ) -> Option<Option<Tree<T>>> {
        self.spend()?;
        let inside = |end: usize, after: usize| self.reaches[at][end] && !self.reaches[after][end];
        if !ends.iter().any(|&end| self.reaches[at][end]) {
            return Some(absent.clone());
        }
        let next = self.next(at);
        let after = self.after[at];
        // A branch that joins again before any end does not matter.
        if next.len() == 2 && !ends.iter().any(|&end| end == after || inside(end, after)) {
            return self.until(after, ends, absent, arrive);
        }
        let mut sides = Vec::new();
        for (to, edge) in next {
            sides.push(if ends.contains(&to) {
                Some(Tree::Leaf(arrive(to, edge)))
            } else {
                self.until(to, ends, absent, arrive)?
            });
        }
        Some(match <[_; 2]>::try_from(sides) {
            Ok(sides) => Tree::test(self.cond(at), sides),
            Err(mut one) => one.pop().unwrap(),
        })
    }

    fn tree<T: Clone + PartialEq>(
        &self,
        ends: &[usize],
        absent: &Option<Tree<T>>,
        arrive: &impl Fn(usize, &Target) -> T,
    ) -> Option<Tree<T>> {
        self.budget.set(256);
        self.until(0, ends, absent, arrive)?
    }

    fn total(&self) -> Option<Cost> {
        self.budget.set(256);
        self.cost(0, self.lp.blocks.len() - 1)
    }

    fn cost(&self, mut at: usize, end: usize) -> Option<Cost> {
        let mut cost = Cost::default();
        while at != end {
            self.spend()?;
            match self.next(at)[..] {
                [(to, edge)] => {
                    cost.fixed += edge.charge;
                    at = to;
                }
                [taken, fall] => {
                    let after = self.after[at];
                    let side = |(to, edge): (usize, &Target)| {
                        let mut side = self.cost(to, after)?;
                        side.fixed += edge.charge;
                        Some(side)
                    };
                    let (taken, fall) = (side(taken)?, side(fall)?);
                    if taken == fall && taken.tests.is_empty() {
                        cost.fixed += taken.fixed;
                    } else {
                        cost.tests.push((self.cond(at), [taken, fall]));
                    }
                    at = after;
                }
                _ => return None,
            }
        }
        Some(cost)
    }

    /// The stores of blocks that some iteration does not reach.
    fn guard(&self) -> Option<Option<Guard>> {
        let latch = self.lp.blocks.len() - 1;
        let always = |at: usize| {
            let mut block = 0;
            while block < at {
                block = self.after[block];
            }
            block == at
        };
        let mut stores = Vec::new();
        // The place in the order of streams of each access, with its block.
        let mut reads = Vec::new();
        let mut index = 0;
        for (at, block) in self.lp.blocks.iter().enumerate() {
            let guarded = !always(at);
            for &(_, op) in &self.func.blocks[block.0 as usize].insts {
                match op {
                    Op::Load { .. } => reads.push((index, at)),
                    Op::Store { .. } if guarded => stores.push((index, at)),
                    Op::Store { .. }
                    | Op::PageCross { .. }
                    | Op::FrameDisjoint { .. }
                    | Op::Validate => {}
                    op if guarded && !op.pure() => return None,
                    _ => {}
                }
                index += usize::from(matches!(op, Op::Load { .. } | Op::Store { .. }));
            }
        }
        let Some(&(last, _)) = stores.last() else {
            return Some(None);
        };
        let streams = &self.lp.streams;
        let stream = streams[last];
        let writes = streams.iter().filter(|s| s.shares_place(stream)).count();
        if stores
            .iter()
            .any(|&(i, _)| !streams[i].shares_place(stream))
            || writes != stores.len()
        {
            return None;
        }
        for (n, &(store, at)) in stores.iter().enumerate() {
            // No iteration stores twice, or reads between two of the stores
            // what the first of them wrote.
            if stores[n + 1..].iter().any(|&(_, to)| self.reaches[at][to])
                || reads
                    .iter()
                    .any(|&(read, to)| store < read && read < last && self.reaches[at][to])
            {
                return None;
            }
        }
        let ends = stores.iter().map(|&(_, at)| at).collect::<Vec<_>>();
        let value = |at: usize, _: &Target| {
            let &(store, _) = stores.iter().find(|&&(_, b)| b == at).unwrap();
            match streams[store].access {
                Access::Store(value) => Some(value),
                Access::Load(_) => unreachable!(),
            }
        };
        let value = self.tree(&ends, &Some(Tree::Leaf(None)), &value)?;
        // The least and most an iteration retires from each block, if it
        // skips and if it stores.
        let mut range = vec![[None::<(i32, i32)>; 2]; latch + 1];
        range[latch][0] = Some((0, 0));
        for at in (0..latch).rev() {
            for (to, edge) in self.next(at) {
                for stored in [0, 1] {
                    if let Some((least, most)) = range[to][stored] {
                        let to = usize::from(stored == 1 || ends.contains(&at));
                        let (least, most) = (least + edge.charge, most + edge.charge);
                        range[at][to] = Some(
                            range[at][to]
                                .map_or((least, most), |(a, b)| (a.min(least), b.max(most))),
                        );
                    }
                }
            }
        }
        let exact = |range: Option<(i32, i32)>| range.filter(|(a, b)| a == b).map(|(a, _)| a);
        let charges = exact(range[0][0]).zip(exact(range[0][1]));
        Some(Some(Guard {
            stream,
            blocks: ends.iter().map(|&at| self.lp.blocks[at]).collect(),
            value,
            charges: charges.map(|(skip, store)| [skip, store]),
        }))
    }
}

impl Paths {
    pub fn new(func: &Func, lp: &Loop) -> Option<Self> {
        let flow = Flow::new(func, lp);
        let mut selects = BTreeMap::new();
        for (at, block) in lp.blocks.iter().enumerate().skip(1) {
            for (i, &param) in func.blocks[block.0 as usize].params.iter().enumerate() {
                let value = |_, edge: &Target| edge.args[i];
                selects.insert(param, flow.tree(&[at], &None, &value)?);
            }
        }
        let latch = lp.blocks.len() - 1;
        Some(Self {
            selects,
            cost: flow.total()?,
            guard: flow.guard()?,
            branches: (0..latch).any(|at| flow.next(at).len() == 2),
        })
    }
}
