//! Instruction selection: rewrites groups of operations that one host
//! instruction performs. It runs after batches are planned, so loop kernels
//! see the original operations, and before allocation, so a folded operand
//! stays live until the instruction that reads it.

use super::{End, FlagKind, Func, Fused, IntOp, IntUnary, Op, Type, Value, loops};
use crate::translate::front::tags::ConditionCode as Cc;
use crate::translate::opt::front::passes::significant;

struct Selection<'a> {
    func: &'a mut Func,
    defs: Vec<Option<Op>>,
    /// The block and index of each definition.
    at: Vec<Option<(usize, usize)>>,
    uses: Vec<u32>,
}

pub(super) fn select(func: &Func, batches: &[loops::Batch]) -> Func {
    let mut func = func.clone();
    let n = func.types.len();
    let mut selection = Selection {
        defs: vec![None; n],
        at: vec![None; n],
        uses: vec![0; n],
        func: &mut func,
    };
    selection.scan(batches);
    let original = selection.uses.clone();
    selection.tests();
    selection.operands();
    selection.sweep(&original);
    func
}

impl Selection<'_> {
    fn scan(&mut self, batches: &[loops::Batch]) {
        let mut read = |v: Value| self.uses[v.0 as usize] += 1;
        for record in &self.func.records {
            record.uses().for_each(&mut read);
        }
        for batch in batches {
            batch.inputs().for_each(&mut read);
        }
        for (b, block) in self.func.blocks.iter().enumerate() {
            for (i, &(result, op)) in block.insts.iter().enumerate() {
                op.uses().for_each(&mut read);
                if let Some(v) = result {
                    self.defs[v.0 as usize] = Some(op);
                    self.at[v.0 as usize] = Some((b, i));
                }
            }
            if let End::Branch { cond, .. } = block.end {
                read(cond);
            }
            for target in block.end.targets() {
                target.args.iter().copied().for_each(&mut read);
            }
        }
    }

    fn def(&self, v: Value) -> Option<Op> {
        self.defs[v.0 as usize]
    }

    fn constant(&self, v: Value) -> Option<u64> {
        match self.def(v) {
            Some(Op::Constant(_, bits)) => Some(bits as u64),
            _ => None,
        }
    }

    fn replace(&mut self, v: Value, op: Op) {
        let old = self.def(v).expect("a replaced value has a definition");
        for u in old.uses() {
            self.uses[u.0 as usize] -= 1;
        }
        for u in op.uses() {
            self.uses[u.0 as usize] += 1;
        }
        let (b, i) = self.at[v.0 as usize].unwrap();
        self.func.blocks[b].insts[i].1 = op;
        self.defs[v.0 as usize] = Some(op);
    }

    /// Reads conditions from the simplest flags that decide them.
    fn tests(&mut self) {
        for b in 0..self.func.blocks.len() {
            let mut insts = Vec::with_capacity(self.func.blocks[b].insts.len());
            for (i, (result, mut op)) in self.func.blocks[b].insts.clone().into_iter().enumerate() {
                if let Op::Test { flags, cond } = op
                    && let Some(simple) = self.simplify(flags, cond, (b, i))
                {
                    let value = self.func.value(Type::Flags);
                    insts.push((Some(value), simple));
                    self.defs.push(Some(simple));
                    self.at.push(None);
                    self.uses.push(1);
                    for u in simple.uses() {
                        self.uses[u.0 as usize] += 1;
                    }
                    self.uses[flags.0 as usize] -= 1;
                    op = Op::Test { flags: value, cond };
                    self.defs[result.unwrap().0 as usize] = Some(op);
                }
                insts.push((result, op));
            }
            for (i, &(result, _)) in insts.iter().enumerate() {
                if let Some(v) = result {
                    self.at[v.0 as usize] = Some((b, i));
                }
            }
            self.func.blocks[b].insts = insts;
        }
    }

    fn simplify(&self, flags: Value, cond: Cc, test: (usize, usize)) -> Option<Op> {
        let Some(Op::Flags {
            kind, width, a, b, ..
        }) = self.def(flags)
        else {
            return None;
        };
        let zero = matches!(cond, Cc::e | Cc::ne);
        let logic = |a| Op::Flags {
            kind: FlagKind::Logic,
            width: if width == 8 { 8 } else { 4 },
            a,
            b: a,
            prior: None,
        };
        if matches!(width, 1 | 2) {
            // Bytes and words that are already zero-extended compare whole.
            let whole = |v| significant(&self.defs, v, 8) <= u32::from(width) * 8;
            let unsigned = matches!(cond, Cc::b | Cc::ae | Cc::be | Cc::a);
            return match kind {
                FlagKind::Logic if zero && whole(a) => Some(logic(a)),
                FlagKind::Sub if zero && whole(a) && self.constant(b) == Some(0) => Some(logic(a)),
                FlagKind::Sub if (zero || unsigned) && whole(a) && whole(b) => Some(Op::Flags {
                    kind,
                    width: 4,
                    a,
                    b,
                    prior: None,
                }),
                _ => None,
            };
        }
        if !zero && !matches!(cond, Cc::s | Cc::ns) {
            return None;
        }
        let step = match kind {
            FlagKind::Sub if self.constant(b) == Some(0) => return Some(logic(a)),
            FlagKind::Negate if zero => return Some(logic(a)),
            FlagKind::Add => (IntOp::Add, None),
            FlagKind::Sub => (IntOp::Sub, None),
            FlagKind::Increment => (IntOp::Add, Some(1)),
            FlagKind::Decrement => (IntOp::Sub, Some(1)),
            _ => return None,
        };
        // The result of the same operation decides both conditions, and
        // spares the operand from living on beside it.
        let (home, _) = self.at[flags.0 as usize]?;
        self.func.blocks[home]
            .insts
            .iter()
            .take(if home == test.0 { test.1 } else { usize::MAX })
            .find_map(|&(result, op)| match op {
                Op::Int(op, x, y)
                    if op == step.0
                        && x == a
                        && match step.1 {
                            Some(n) => self.constant(y) == Some(n),
                            None => y == b,
                        } =>
                {
                    result.map(logic)
                }
                _ => None,
            })
    }

    /// Whether `v` is computed in block `b` for a single reader.
    fn private(&self, v: Value, b: usize) -> bool {
        self.uses[v.0 as usize] == 1 && self.at[v.0 as usize].is_some_and(|(home, _)| home == b)
    }

    fn operands(&mut self) {
        for b in 0..self.func.blocks.len() {
            for i in 0..self.func.blocks[b].insts.len() {
                let (Some(result), op) = self.func.blocks[b].insts[i] else {
                    continue;
                };
                let fused = match op {
                    Op::Select { cond, a, b: other } => self.choose(cond, a, other),
                    Op::Int(kind, x, y) => self
                        .extract(kind, x, y, b)
                        .or_else(|| self.shifted(kind, x, y, b))
                        .or_else(|| self.product(kind, x, y, b)),
                    Op::IntUnary(kind, x) => {
                        let (width, signed) = match kind {
                            IntUnary::ZeroExtend8 => (8, false),
                            IntUnary::ZeroExtend16 => (16, false),
                            IntUnary::SignExtend8 => (8, true),
                            IntUnary::SignExtend16 => (16, true),
                            _ => continue,
                        };
                        self.field(x, width, signed, b)
                    }
                    _ => None,
                };
                if let Some(fused) = fused {
                    self.replace(result, Op::Fused(fused));
                }
            }
        }
    }

    /// A shift by a constant, as the shift and count of an operand.
    fn shift(&self, v: Value) -> Option<(Value, IntOp, u8)> {
        let Some(Op::Int(op, a, n)) = self.def(v) else {
            return None;
        };
        let bits = if self.func.ty(v) == Type::I64 { 64 } else { 32 };
        let n = self.constant(n)?;
        let (op, n) = match op {
            IntOp::Shl | IntOp::Shr | IntOp::Sar => (op, n & (bits - 1)),
            IntOp::Mul if n.is_power_of_two() => (IntOp::Shl, u64::from(n.trailing_zeros())),
            _ => return None,
        };
        Some((a, op, n as u8))
    }

    fn field(&self, x: Value, width: u8, signed: bool, b: usize) -> Option<Fused> {
        let (value, IntOp::Shr, low) = self.shift(x)? else {
            return None;
        };
        (self.private(x, b) && self.func.ty(x) == Type::I32 && low + width <= 32).then_some(
            Fused::Extract {
                value,
                low,
                width,
                signed,
            },
        )
    }

    fn extract(&self, kind: IntOp, x: Value, y: Value, b: usize) -> Option<Fused> {
        let mask = self.constant(y).filter(|_| kind == IntOp::And)?;
        let width = mask.trailing_ones() as u8;
        if mask.checked_add(1).is_some_and(|n| !n.is_power_of_two()) || width == 0 {
            return None;
        }
        self.field(x, width, false, b)
    }

    fn shifted(&self, kind: IntOp, x: Value, y: Value, b: usize) -> Option<Fused> {
        let swaps = matches!(kind, IntOp::Add | IntOp::And | IntOp::Or | IntOp::Xor);
        if !swaps && kind != IntOp::Sub {
            return None;
        }
        [(x, y), (y, x)]
            .into_iter()
            .take(1 + usize::from(swaps))
            .find_map(|(a, v)| {
                // An immediate operand already takes no register.
                if a == v || self.constant(a).is_some() || !self.private(v, b) {
                    return None;
                }
                let (value, shift, count) = self.shift(v)?;
                Some(Fused::Shifted {
                    op: kind,
                    a,
                    b: value,
                    shift,
                    count,
                })
            })
    }

    fn product(&self, kind: IntOp, x: Value, y: Value, b: usize) -> Option<Fused> {
        let (subtract, swaps) = match kind {
            IntOp::Add => (false, true),
            IntOp::Sub => (true, false),
            _ => return None,
        };
        [(x, y), (y, x)]
            .into_iter()
            .take(1 + usize::from(swaps))
            .find_map(|(c, v)| {
                let Some(Op::Int(IntOp::Mul, a, m)) = self.def(v) else {
                    return None;
                };
                (c != v && self.constant(c).is_none() && self.private(v, b)).then_some(
                    Fused::Product {
                        a,
                        b: m,
                        c,
                        subtract,
                    },
                )
            })
    }

    fn choose(&self, cond: Value, a: Value, b: Value) -> Option<Fused> {
        let Some(Op::Test { flags, cond: cc }) = self.def(cond) else {
            return None;
        };
        let Some(Op::Flags { kind, .. }) = self.def(flags) else {
            return None;
        };
        // One compare repeats for each reader, so several readers share a
        // materialized condition unless comparing costs no more than that.
        let single = self.uses[cond.0 as usize] == 1;
        let cheap =
            matches!(kind, FlagKind::Sub | FlagKind::Logic) && !matches!(cc, Cc::p | Cc::np);
        (!kind.floating() && (single || cheap)).then_some(Fused::Choose {
            flags,
            cond: cc,
            a,
            b,
        })
    }

    /// Drops what the rewrites left without a reader.
    fn sweep(&mut self, original: &[u32]) {
        for b in (0..self.func.blocks.len()).rev() {
            let mut insts = std::mem::take(&mut self.func.blocks[b].insts);
            insts.reverse();
            insts.retain(|&(result, op)| {
                let Some(v) = result.map(|v| v.0 as usize) else {
                    return true;
                };
                let dead =
                    self.uses[v] == 0 && op.pure() && original.get(v).is_none_or(|&n| n != 0);
                if dead {
                    for u in op.uses() {
                        self.uses[u.0 as usize] -= 1;
                    }
                }
                !dead
            });
            insts.reverse();
            self.func.blocks[b].insts = insts;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Arch, Head, Source, Target};
    use super::*;
    use crate::translate::opt::recovery::{IrRecord, Location, UpperBank};

    /// The flags a branch on `kind` of `width` bytes reads after selection.
    fn selected(kind: FlagKind, width: u8, cond: Cc, b: Option<u64>, result: Option<IntOp>) -> Op {
        let mut f = Func {
            arch: Arch::Amd64,
            entry: vec![Source::Reg(8), Source::Reg(9)],
            ..Func::default()
        };
        let head = f.block(None);
        let x = f.param(head, Type::I64);
        let y = f.param(head, Type::I64);
        let constant = Some(Location::Constant(0));
        let record = IrRecord {
            eip: 0x1_4000_1000,
            refund: 0,
            regs: [constant; 8],
            eflags: constant,
            flag_groups: Vec::new(),
            x87: None,
            xmm: [constant; 8],
            upper: Some(Box::new(UpperBank {
                regs: [constant; 8],
                xmm: [constant; 8],
            })),
            mmx: [None; 8],
            mmx_meta: None,
            frame: Vec::new(),
        };
        let entry = f.record(record.clone());
        f.blocks[0].head = Some(Head { record: entry });
        let y = match b {
            Some(n) => f.push(head, Op::Constant(Type::I64, n.into())).unwrap(),
            None => y,
        };
        if let Some(op) = result {
            f.push(head, Op::Int(op, x, y));
        }
        let flags = f
            .push(
                head,
                Op::Flags {
                    kind,
                    width,
                    a: x,
                    b: y,
                    prior: None,
                },
            )
            .unwrap();
        let cond = f.push(head, Op::Test { flags, cond }).unwrap();
        let [taken, fall] = [(); 2].map(|()| {
            let block = f.block(None);
            let exit = f.record(record.clone());
            f.end(block, End::Exit(exit));
            Target {
                block,
                args: Vec::new(),
                charge: 0,
            }
        });
        f.end(head, End::Branch { cond, taken, fall });
        let f = select(&f, &[]);
        let insts = &f.blocks[0].insts;
        let test = insts.iter().find_map(|(_, op)| match op {
            Op::Test { flags, .. } => Some(*flags),
            _ => None,
        });
        insts.iter().find(|(v, _)| *v == test).unwrap().1
    }

    #[test]
    fn a_wide_test_reads_the_whole_register() {
        let kinds = |op| match op {
            Op::Flags { kind, width, .. } => (kind, width),
            _ => panic!("{op:?}"),
        };
        let select = |kind, width, cond, b, result| kinds(selected(kind, width, cond, b, result));
        let logic = (FlagKind::Logic, 8);
        assert_eq!(select(FlagKind::Sub, 8, Cc::e, Some(0), None), logic);
        assert_eq!(
            select(FlagKind::Sub, 8, Cc::s, None, Some(IntOp::Sub)),
            logic
        );
        assert_eq!(
            select(FlagKind::Increment, 8, Cc::ne, Some(1), Some(IntOp::Add)),
            logic
        );
        assert_eq!(
            select(FlagKind::Sub, 4, Cc::e, Some(0), None),
            (FlagKind::Logic, 4)
        );
        // Carry and overflow stay with the operation.
        assert_eq!(
            select(FlagKind::Sub, 8, Cc::b, None, Some(IntOp::Sub)),
            (FlagKind::Sub, 8)
        );
        // An unproven byte compare stays at its width.
        assert_eq!(
            select(FlagKind::Sub, 1, Cc::e, Some(0), None),
            (FlagKind::Sub, 1)
        );
    }
}
