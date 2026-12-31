//! Builds the SSA form of decoded long-mode instructions.
//!
//! The state holds every general register and XMM register as a value. A
//! component that no instruction changes is the entry's own in every record,
//! so [`release`] drops it from the records and marks it kept. Only the
//! components a form uses then stay live.
use crate::translate::front::amd64::{Gpr, Instruction, K, M, R, addr32, gpr};
use crate::translate::opt::ir::*;
use crate::translate::opt::recovery::{IrRecord, Location, Recipe, UpperBank};

mod integer;

/// The guest state between two instructions.
#[derive(Clone, Debug)]
struct State64 {
    regs: [Value; 16],
    xmm: [Value; 16],
    flags: Value,
}

struct Front64<'a> {
    func: Func,
    block: Block,
    state: State64,
    insns: &'a [Instruction],
    /// The instruction being built.
    index: usize,
}

/// Where an operand is.
#[derive(Clone, Copy)]
enum Place {
    Register(Gpr),
    Memory { addr: Value, width: u8 },
}

impl Place {
    fn width(self) -> u8 {
        match self {
            Place::Register(r) => (r.bits / 8) as u8,
            Place::Memory { width, .. } => width,
        }
    }
}

/// The type of an operand's value. Narrow operands are zero-extended.
fn word(width: u8) -> Type {
    if width == 8 { Type::I64 } else { Type::I32 }
}

/// Whether an instruction names its target.
fn target(i: &Instruction) -> Option<u64> {
    (i.is_jcc_short_or_near() || i.mnemonic() == M::Jmp && i.op0_kind() == K::NearBranch64)
        .then(|| i.near_branch_target())
}

/// The form of a trace that is entered at its first instruction only, or
/// nothing if it has an instruction without a lowering here.
///
/// A last branch to the first instruction makes a loop, whose edge back
/// charges the whole trace. Forward branches within the trace join, and the
/// instructions they skip stay charged. Every other way out leaves the form.
pub(crate) fn build(insns: &[Instruction]) -> Option<Func> {
    let count = insns.len();
    let start = insns.first()?.ip();
    let mut joins = vec![false; count];
    let mut opens = vec![false; count + 1];
    let within = |n: usize| {
        let to = target(&insns[n])?;
        (n + 1..count).find(|&k| insns[k].ip() == to)
    };
    for (n, i) in insns.iter().enumerate() {
        opens[n + 1] = target(i).is_some();
        if let Some(to) = within(n) {
            joins[to] = true;
        }
    }
    let mut front = Front64::new(insns)?;
    let back = target(insns.last()?) == Some(start);
    // Blocks are numbered as the code runs, before the exits.
    let head = back.then(|| front.join());
    let blocks: Vec<Option<Block>> = (0..count)
        .map(|n| {
            if joins[n] {
                Some(front.join())
            } else {
                opens[n].then(|| front.func.block(None))
            }
        })
        .collect();
    if let Some(head) = head {
        front.jump(front.edge(head, 0));
        front.adopt(head);
    }
    let mut open = true;
    for (n, i) in insns.iter().enumerate() {
        front.index = n;
        if let Some(block) = blocks[n] {
            if open && !opens[n] {
                front.jump(front.edge(block, 0));
            }
            if joins[n] {
                front.adopt(block);
            } else if !open {
                return None;
            }
            front.block = block;
            open = true;
        }
        front.func.blocks[front.block.0 as usize].pcs.push(i.ip());
        let Some(to) = target(i) else {
            front.instruction()?;
            continue;
        };
        let taken = if let Some(k) = within(n) {
            front.edge(blocks[k]?, 0)
        } else if let Some(head) = head.filter(|_| n + 1 == count) {
            front.edge(head, count as i32)
        } else {
            front.leave(to)
        };
        if i.mnemonic() == M::Jmp {
            front.jump(taken);
            open = false;
            continue;
        }
        let cond = front.test(i.condition_code());
        let fall = match blocks.get(n + 1).copied().flatten() {
            Some(block) => front.edge(block, 0),
            None => front.leave(i.next_ip()),
        };
        let end = End::Branch { cond, taken, fall };
        front.func.end(front.block, end);
        open = false;
        // The next block continues here.
        if n + 1 < count {
            open = true;
        }
    }
    if open {
        front.index = count - 1;
        let out = front.leave(insns[count - 1].next_ip());
        front.jump(out);
    }
    release(&mut front.func);
    Some(front.func)
}

/// The form of a trace after the optimizer's passes, or nothing if it has no
/// lowering. `leased` promises that no access of the form can fail.
pub(crate) fn optimized(insns: &[Instruction], leased: bool) -> Option<Func> {
    let mut func = build(insns)?;
    super::passes::run_amd64(&mut func, leased).then_some(func)
}

impl<'a> Front64<'a> {
    fn new(insns: &'a [Instruction]) -> Option<Self> {
        let first = insns.first()?;
        let mut func = Func {
            arch: Arch::Amd64,
            ..Func::default()
        };
        let block = func.block(None);
        let mut param = |source: Source| {
            func.entry.push(source);
            func.param(block, source.ty_for(Arch::Amd64))
        };
        let state = State64 {
            regs: std::array::from_fn(|r| param(Source::Reg(r as u8))),
            xmm: std::array::from_fn(|r| param(Source::Xmm(r as u8))),
            flags: param(Source::Eflags),
        };
        let mut front = Self {
            func,
            block,
            state,
            insns,
            index: 0,
        };
        let record = front.record(first.ip(), insns.len());
        front.func.blocks[0].head = Some(Head { record });
        Some(front)
    }

    /// A block that arrivals enter with the whole state as its parameters.
    fn join(&mut self) -> Block {
        let block = self.func.block(None);
        for ty in [Type::I64, Type::V128] {
            for _ in 0..16 {
                self.func.param(block, ty);
            }
        }
        self.func.param(block, Type::Flags);
        block
    }

    /// Continues in a joining block with its parameters. Its arrivals may
    /// come from different regions, so it starts one of its own.
    fn adopt(&mut self, block: Block) {
        let params = &self.func.blocks[block.0 as usize].params;
        self.state = State64 {
            regs: std::array::from_fn(|r| params[r]),
            xmm: std::array::from_fn(|r| params[16 + r]),
            flags: params[32],
        };
        self.block = block;
        let rip = self.insns[self.index].ip();
        let record = self.record(rip, self.insns.len() - self.index);
        self.func.blocks[block.0 as usize].head = Some(Head { record });
    }

    fn edge(&self, block: Block, charge: i32) -> Target {
        let State64 { regs, xmm, flags } = &self.state;
        let joins = !self.func.blocks[block.0 as usize].params.is_empty();
        let args = regs.iter().chain(xmm).chain([flags]).copied();
        Target {
            block,
            args: args.filter(|_| joins).collect(),
            charge,
        }
    }

    fn jump(&mut self, target: Target) {
        self.func.end(self.block, End::Jump(target));
    }

    /// The current state at `rip`, with `refund` charged instructions left.
    fn record(&mut self, rip: u64, refund: usize) -> RecordId {
        let State64 { regs, xmm, flags } = &self.state;
        let at = |bank: &[Value; 16], first: usize| {
            std::array::from_fn(|r| Some(Location::At(bank[first + r])))
        };
        let record = IrRecord {
            eip: rip,
            refund: refund as u32,
            regs: at(regs, 0),
            eflags: Some(Location::Recipe(Recipe::Eflags(*flags))),
            flag_groups: Vec::new(),
            x87: None,
            xmm: at(xmm, 0),
            upper: Some(Box::new(UpperBank {
                regs: at(regs, 8),
                xmm: at(xmm, 8),
            })),
            mmx: [None; 8],
            mmx_meta: None,
            frame: Vec::new(),
        };
        self.func.record(record)
    }

    /// The instructions after the current one.
    fn unused(&self) -> usize {
        self.insns.len() - self.index - 1
    }

    /// The edge that leaves to `rip` after the current instruction.
    fn leave(&mut self, rip: u64) -> Target {
        let record = self.record(rip, self.unused());
        let block = self.func.block(None);
        self.func.end(block, End::Exit(record));
        self.edge(block, 0)
    }

    fn push(&mut self, op: Op) -> Value {
        self.func.push(self.block, op).expect("a value")
    }

    fn constant(&mut self, ty: Type, n: u64) -> Value {
        let n = if ty == Type::I32 {
            u64::from(n as u32)
        } else {
            n
        };
        self.push(Op::Constant(ty, n.into()))
    }

    fn int(&mut self, op: IntOp, a: Value, b: Value) -> Value {
        self.push(Op::Int(op, a, b))
    }

    /// `a op n`, at the width of `a`.
    fn int_imm(&mut self, op: IntOp, a: Value, n: u64) -> Value {
        let n = self.constant(self.func.ty(a), n);
        self.int(op, a, n)
    }

    fn unary(&mut self, op: IntUnary, a: Value) -> Value {
        self.push(Op::IntUnary(op, a))
    }

    fn test(&mut self, cond: crate::translate::front::tags::ConditionCode) -> Value {
        let flags = self.state.flags;
        self.push(Op::Test { flags, cond })
    }

    /// The value an entry source has. Only bases that some address uses
    /// become parameters.
    fn base(&mut self, source: Source) -> Value {
        if let Some(i) = self.func.entry.iter().position(|&s| s == source) {
            return self.func.blocks[0].params[i];
        }
        self.func.entry.push(source);
        self.func.param(Block(0), source.ty_for(Arch::Amd64))
    }

    /// The effective address of the memory operand, before its segment base.
    /// An address-size prefix wraps the sum, not the operands alone.
    fn effective(&mut self, i: &Instruction) -> Value {
        let short = addr32(i);
        let ty = if short { Type::I32 } else { Type::I64 };
        let part = |front: &mut Self, reg: R| {
            let whole = front.state.regs[gpr(reg).index];
            if short {
                front.unary(IntUnary::Low32, whole)
            } else {
                whole
            }
        };
        let mut sum = None;
        if i.memory_base() != R::None && !i.is_ip_rel_memory_operand() {
            sum = Some(part(self, i.memory_base()));
        }
        if i.memory_index() != R::None {
            let mut index = part(self, i.memory_index());
            let scale = i.memory_index_scale().trailing_zeros();
            if scale != 0 {
                index = self.int_imm(IntOp::Shl, index, scale.into());
            }
            sum = Some(match sum {
                Some(base) => self.int(IntOp::Add, base, index),
                None => index,
            });
        }
        // The decoder has already added RIP to a relative displacement.
        let disp = i.memory_displacement64();
        let sum = match sum {
            Some(sum) if disp == 0 => sum,
            Some(sum) => self.int_imm(IntOp::Add, sum, disp),
            None => self.constant(ty, disp),
        };
        if short {
            self.unary(IntUnary::Widen, sum)
        } else {
            sum
        }
    }

    /// The linear address of the memory operand.
    fn address(&mut self, i: &Instruction) -> Value {
        let offset = self.effective(i);
        let source = match i.memory_segment() {
            R::FS => Source::FsBase,
            R::GS => Source::GsBase,
            _ => return offset,
        };
        let base = self.base(source);
        self.int(IntOp::Add, offset, base)
    }

    fn load(&mut self, ty: Type, width: u8, addr: Value) -> Value {
        self.push(Op::Load {
            ty,
            width,
            addr,
            checked: false,
            pc: self.insns[self.index].ip(),
            scope: None,
            clock: false,
        })
    }

    /// Stores as the last effect of the current instruction, whose other
    /// results the state already holds.
    fn store(&mut self, addr: Value, width: u8, value: Value) {
        let i = &self.insns[self.index];
        let (pc, next) = (i.ip(), i.next_ip());
        let after = self.record(next, self.unused());
        self.func.push(
            self.block,
            Op::Store {
                width,
                addr,
                value,
                after,
                checked: false,
                pc,
                scope: None,
            },
        );
    }

    /// Operand `n` as a general register or as 1, 2, 4 or 8 bytes of memory.
    fn place(&mut self, n: u32) -> Option<Place> {
        let i = self.insns[self.index];
        match i.op_kind(n) {
            K::Register if i.op_register(n).is_gpr() => {
                Some(Place::Register(gpr(i.op_register(n))))
            }
            K::Memory => {
                let width = i.memory_size().size();
                if !matches!(width, 1 | 2 | 4 | 8) {
                    return None;
                }
                Some(Place::Memory {
                    addr: self.address(&i),
                    width: width as u8,
                })
            }
            _ => None,
        }
    }

    fn read(&mut self, place: Place) -> Value {
        let r = match place {
            Place::Memory { addr, width } => return self.load(word(width), width, addr),
            Place::Register(r) => r,
        };
        let whole = self.state.regs[r.index];
        if r.bits == 64 {
            return whole;
        }
        let mut low = self.unary(IntUnary::Low32, whole);
        if r.shift != 0 {
            low = self.int_imm(IntOp::Shr, low, r.shift.into());
        }
        match r.bits {
            8 => self.unary(IntUnary::ZeroExtend8, low),
            16 => self.unary(IntUnary::ZeroExtend16, low),
            _ => low,
        }
    }

    /// Writes the low bits of `value`: a dword clears the upper half of its
    /// register, and a narrower result keeps the other bits.
    fn write(&mut self, place: Place, value: Value) {
        let r = match place {
            Place::Memory { addr, width } => return self.store(addr, width, value),
            Place::Register(r) => r,
        };
        self.state.regs[r.index] = match r.bits {
            64 => value,
            32 => self.unary(IntUnary::Widen, value),
            bits => {
                let mask = ((1u64 << bits) - 1) << r.shift;
                let mut value = self.unary(IntUnary::Widen, value);
                if r.shift != 0 {
                    value = self.int_imm(IntOp::Shl, value, r.shift.into());
                }
                let value = self.int_imm(IntOp::And, value, mask);
                let rest = self.int_imm(IntOp::And, self.state.regs[r.index], !mask);
                self.int(IntOp::Or, rest, value)
            }
        };
    }
}

/// Removes from every record the registers that hold their entry values in
/// all of them, and marks those registers kept.
pub(super) fn release(func: &mut Func) {
    for (&source, &param) in func.entry.iter().zip(&func.blocks[0].params) {
        let (bank, r) = match source {
            Source::Reg(r) => (0, usize::from(r)),
            Source::Xmm(r) => (16, usize::from(r)),
            _ => continue,
        };
        let location = |record: &IrRecord| record.banks().expect("wide")[bank / 16][r];
        if !func
            .records
            .iter()
            .all(|record| location(record).is_none_or(|l| l == Location::At(param)))
        {
            continue;
        }
        func.kept |= 1 << (bank + r);
        for record in &mut func.records {
            let upper = record.upper.as_deref_mut().expect("wide");
            let slot = match (bank, r) {
                (0, 0..8) => &mut record.regs[r],
                (0, _) => &mut upper.regs[r - 8],
                (_, 0..8) => &mut record.xmm[r],
                _ => &mut upper.xmm[r - 8],
            };
            *slot = None;
        }
    }
}
