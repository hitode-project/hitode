//! Builds the SSA form of decoded long-mode instructions.
//!
//! The state holds every general register and XMM register as a value. A
//! component that no instruction changes is the entry's own in every record,
//! so [`release`] drops it from the records and marks it kept. Only the
//! components a form uses then stay live.
use crate::policy::region::Budget;
use crate::translate::front::amd64::{Code, Gpr, Instruction, K, M, R, addr32, gpr, registers};
use crate::translate::opt::back::amd64::Isolation64;
use crate::translate::opt::ir::*;
use crate::translate::opt::recovery::{IrRecord, Location, Recipe, UpperBank};

pub(crate) mod admission;
mod frame;
mod integer;
mod simd;
#[cfg(test)]
mod tests;

use admission::{Admission64, Frame64, FrameAccess, frame_accesses};
use frame::Layout64;
use std::ops::Range;

/// The guest state between two instructions.
#[derive(Clone, Debug)]
struct State64 {
    regs: [Value; 16],
    xmm: [Value; 16],
    flags: Value,
    /// The promoted cells of the frame. Narrow values in general registers
    /// may have other bits above the cell.
    frame: Vec<Value>,
}

struct Front64<'a> {
    func: Func,
    layout: &'a Layout64,
    block: Block,
    state: State64,
    insns: &'a [Instruction],
    budget: Budget,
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
    promoted(insns, &Layout64::default())
}

/// Calls in execution order. Each invocation has its own forward joins, even
/// when two calls reach the same code. A return at the end can leave to the
/// caller without including any of its continuation.
pub(crate) fn region(insns: &[Instruction]) -> Option<(Func, bool)> {
    let mut callers = Vec::with_capacity(insns.len());
    let mut caller = None;
    for (n, i) in insns.iter().enumerate() {
        callers.push(caller);
        let next = insns.get(n + 1).map(Instruction::ip);
        match i.mnemonic() {
            M::Call => {
                let to = next?;
                adv_cpu_core::amd64::check_target(to).ok()?;
                if !(i.code() == Code::Call_rm64
                    || i.op0_kind() == K::NearBranch64 && i.near_branch_target() == to)
                {
                    return None;
                }
                caller = Some(n);
            }
            M::Ret => {
                let call = caller?;
                let to = insns[call].next_ip();
                adv_cpu_core::amd64::check_target(to).ok()?;
                if !matches!(i.code(), Code::Retnq | Code::Retnq_imm16)
                    || next.is_some_and(|rip| rip != to)
                {
                    return None;
                }
                caller = callers[call];
            }
            _ => {}
        }
    }
    if caller.is_some() {
        return None;
    }
    let back = target(insns.last()?) == Some(insns.first()?.ip());
    let mut func = trace(insns, &Layout64::default(), &callers, false)?;
    super::passes::amd64::run_amd64(&mut func, false).then_some((func, back))
}

/// The same form with the frame cells of `layout` in values.
fn promoted(insns: &[Instruction], layout: &Layout64) -> Option<Func> {
    trace(insns, layout, &[], false)
}

fn trace(
    insns: &[Instruction],
    layout: &Layout64,
    callers: &[Option<usize>],
    precise: bool,
) -> Option<Func> {
    let count = insns.len();
    let start = insns.first()?.ip();
    let mut joins = vec![false; count];
    let mut opens = vec![false; count + 1];
    let within = |n: usize| {
        let to = target(&insns[n])?;
        (n + 1..count).find(|&k| insns[k].ip() == to && callers.get(k) == callers.get(n))
    };
    for (n, i) in insns.iter().enumerate() {
        // A separate region keeps the return read observable and resumes a
        // failed control transfer before changing the guest stack.
        if n != 0 && !callers.is_empty() && matches!(i.mnemonic(), M::Call | M::Ret) {
            joins[n] = true;
        }
        opens[n + 1] = target(i).is_some();
        if let Some(to) = within(n) {
            joins[to] = true;
        }
    }
    let mut front = Front64::new(insns, layout)?;
    let back = target(insns.last()?) == Some(start);
    // Blocks are numbered as the code runs, before the exits.
    let head = back.then(|| front.join());
    let blocks: Vec<Option<Block>> = (0..count)
        .map(|n| {
            if joins[n] {
                Some(front.join())
            } else {
                let access = precise && n != 0 && insns[n].op_kinds().any(|k| k == K::Memory);
                (opens[n] || access).then(|| front.func.block(None))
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
            } else if precise {
                let record = front.record(i.ip(), front.budget.owed(n));
                front.func.blocks[block.0 as usize].head = Some(Head { record });
            }
            front.block = block;
            open = true;
        }
        front.func.blocks[front.block.0 as usize].pcs.push(i.ip());
        match i.mnemonic() {
            M::Call if !callers.is_empty() => {
                front.call(insns[n + 1].ip())?;
                continue;
            }
            M::Ret if !callers.is_empty() => {
                let to = insns[callers[n]?].next_ip();
                front.ret(to);
                if n + 1 == count {
                    let out = front.leave(to);
                    front.jump(out);
                    open = false;
                }
                continue;
            }
            _ => {}
        }
        let Some(to) = target(i) else {
            front.instruction()?;
            continue;
        };
        let taken = if let Some(k) = within(n) {
            // A leased iteration has a fixed reservation. A guarded path
            // can immediately refund the instructions skipped at a join.
            let charge = if callers.is_empty() {
                0
            } else {
                front.budget.net(n, k) as i32
            };
            front.edge(blocks[k]?, charge)
        } else if let Some(head) = head.filter(|_| n + 1 == count) {
            front.edge(head, front.budget.net(n, 0) as i32)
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
    let mut func = trace(insns, &Layout64::default(), &[], !leased)?;
    // Only admission can promise where an aligned access is.
    let mut ops = func.blocks.iter().flat_map(|b| &b.insts);
    let leased = leased && !ops.any(|(_, op)| matches!(op, Op::Aligned { .. }));
    super::passes::amd64::run_amd64(&mut func, leased).then_some(func)
}

/// A form with a lease, and what must hold where it is entered.
pub(crate) struct Leased64 {
    pub func: Func,
    pub admission: Admission64,
}

/// The largest frame that RBP is taken to address together with RSP.
const FRAME: u64 = 1 << 16;

/// The form of a loop whose accesses the owner can grant beforehand, or
/// nothing. `pointer` is RBP less RSP where the trace was seen to start. It
/// only selects how frame accesses are named, and admission checks it.
pub(crate) fn leased(insns: &[Instruction], pointer: u64) -> Option<Leased64> {
    let start = insns.first()?.ip();
    if target(insns.last()?) != Some(start) {
        return None;
    }
    let pointer = near(pointer);
    let layout = layout(insns, pointer)?;
    let mut func = promoted(insns, &layout)?;
    if !super::passes::amd64::run_amd64(&mut func, true) {
        return None;
    }
    super::passes::amd64::hoist_loads(&mut func);
    let written = layout.cells.iter().zip(&layout.written);
    let written = written.filter(|(_, written)| **written).map(|(c, _)| *c);
    let pointer = pointer.filter(|_| layout.pointer);
    let admission = Admission64::new(&func, insns.len(), written.collect(), pointer, None)?;
    super::passes::amd64::drop_loads(&mut func).then_some(Leased64 { func, admission })
}

/// A lookup loop that can lease only some accesses. Leave all memory in
/// place and keep the recovery records for the remaining accesses.
pub(crate) fn mixed(
    insns: &[Instruction],
    leased: &mut Vec<(Value, u8, bool)>,
) -> Option<Leased64> {
    if target(insns.last()?) != Some(insns.first()?.ip()) {
        return None;
    }
    // Recover at the access itself. The instructions preceding it have
    // already run and their results can replace the loop's incoming state.
    let mut func = optimized(insns, false)?;
    let admission = Admission64::new(&func, insns.len(), Vec::new(), None, Some(leased))?;
    super::passes::amd64::forget_covered(&mut func, leased);
    Some(Leased64 { func, admission })
}

/// A form that checks its accesses itself.
pub(crate) struct Guarded64 {
    pub func: Func,
    /// Each byte range that the form holds in registers, from RSP at entry,
    /// and whether the form writes it when it leaves.
    pub cells: Vec<(Range<i32>, bool)>,
    /// What keeps the other accesses away from the cells.
    pub isolation: Isolation64,
    /// RBP less RSP, where the form takes both to address one frame.
    pub pointer: Option<u64>,
}

/// The widest access.
const WIDEST: i32 = 16;
/// What an iteration must do with the cells, loads and all accesses, before
/// they save more than the checks of a few other accesses cost.
const WORTH: [usize; 2] = [3, 6];

/// The form of a loop with an address that only the loop itself computes, or
/// nothing. `pointer` is as for [`leased`]. The ordinary code checks its
/// accesses as well and holds registers in place, so a form is worth its
/// moves and checks only where it keeps much of the frame in registers.
pub(crate) fn guarded(insns: &[Instruction], pointer: u64) -> Option<Guarded64> {
    let start = insns.first()?.ip();
    if target(insns.last()?) != Some(start) {
        return None;
    }
    let pointer = near(pointer);
    let layout = layout(insns, pointer)?;
    let [loads, stores] = layout.traffic();
    let traffic = loads + stores;
    if loads < WORTH[0] || traffic < WORTH[1] {
        return None;
    }
    let span = |c: &Frame64| c.offset..c.offset + i32::from(c.width);
    let (first, last) = (layout.cells.first()?, layout.cells.last()?);
    let end = span(last).end;
    // Cells can lie almost 4 GiB apart.
    let reach = i64::from(end) - i64::from(first.offset) + i64::from(WIDEST) - 1;
    let bits = reach.unsigned_abs().next_power_of_two().ilog2();
    if 1 << bits > FRAME {
        return None;
    }
    let mut func = promoted(insns, &layout)?;
    if !super::passes::amd64::run_amd64(&mut func, false) {
        return None;
    }
    let others = func.blocks[1..].iter().flat_map(|b| &b.insts);
    let others = others.filter(|(_, op)| matches!(op, Op::Load { .. } | Op::Store { .. }));
    if others.count() > traffic {
        return None;
    }
    let pointer = pointer.filter(|_| layout.pointer);
    // The entry block loads the cells, so none of its accesses is apart.
    let apart = |a: &FrameAccess| {
        let mut cells = layout.cells.iter().map(span);
        cells.all(|c| a.end() <= c.start.into() || i64::from(c.end) <= a.offset)
    };
    let accesses = frame_accesses(&func, pointer);
    let apart = accesses.iter().filter(|a| apart(a));
    let isolation = Isolation64 {
        end,
        bits,
        apart: apart.map(|a| (a.pc, a.store)).collect(),
    };
    let cells = layout.cells.iter().map(span).zip(layout.written).collect();
    Some(Guarded64 {
        func,
        cells,
        isolation,
        pointer,
    })
}

/// `pointer` if RBP can address the frame of RSP.
fn near(pointer: u64) -> Option<u64> {
    Some(pointer).filter(|&delta| delta < FRAME && delta % 8 == 0)
}

/// The cells of the frame that a form of the trace can hold in registers.
fn layout(insns: &[Instruction], pointer: Option<u64>) -> Option<Layout64> {
    let mut plain = build(insns)?;
    super::passes::amd64::split_amd64(&mut plain);
    let used = registers(insns).count_ones() as usize;
    Some(Layout64::new(&plain, pointer, used))
}

impl<'a> Front64<'a> {
    fn new(insns: &'a [Instruction], layout: &'a Layout64) -> Option<Self> {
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
            frame: Vec::new(),
        };
        let mut front = Self {
            func,
            layout,
            block,
            state,
            insns,
            budget: Budget::linear(insns.len()),
            index: 0,
        };
        let record = front.record(first.ip(), front.budget.owed(0));
        front.func.blocks[0].head = Some(Head { record });
        // Until the cells are loaded, memory holds all of them.
        for cell in &layout.cells {
            let rsp = front.state.regs[4];
            let addr = front.int_imm(IntOp::Add, rsp, cell.offset as i64 as u64);
            let value = front.load_bytes(cell.ty(), cell.width, addr);
            front.state.frame.push(value);
        }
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
        for cell in &self.layout.cells {
            self.func.param(block, cell.ty());
        }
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
            frame: params[33..].to_vec(),
        };
        self.block = block;
        let rip = self.insns[self.index].ip();
        let record = self.record(rip, self.budget.owed(self.index));
        self.func.blocks[block.0 as usize].head = Some(Head { record });
    }

    fn edge(&self, block: Block, charge: i32) -> Target {
        let State64 {
            regs,
            xmm,
            flags,
            frame,
        } = &self.state;
        let joins = !self.func.blocks[block.0 as usize].params.is_empty();
        let args = regs.iter().chain(xmm).chain([flags]).chain(frame).copied();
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
    fn record(&mut self, rip: u64, refund: u32) -> RecordId {
        let State64 {
            regs,
            xmm,
            flags,
            frame,
        } = &self.state;
        let written = self.layout.written.iter();
        let cells = self.layout.cells.iter().zip(written).zip(frame);
        let at = |bank: &[Value; 16], first: usize| {
            std::array::from_fn(|r| Some(Location::At(bank[first + r])))
        };
        let record = IrRecord {
            eip: rip,
            refund,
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
            frame: cells
                .filter(|((_, written), _)| **written)
                .map(|((cell, _), &value)| (cell.offset, cell.width, Location::At(value)))
                .collect(),
        };
        self.func.record(record)
    }

    /// The edge that leaves to `rip` after the current instruction.
    fn leave(&mut self, rip: u64) -> Target {
        let record = self.record(rip, self.budget.unused(self.index));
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
        // Equal constants in different regions share the entry definition.
        // The allocator rematerializes them when no register is free.
        self.func
            .push(Block(0), Op::Constant(ty, n.into()))
            .unwrap()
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
        let pc = self.insns[self.index].ip();
        let Some(cells) = self.layout.find(pc, false, width) else {
            return self.load_bytes(ty, width, addr);
        };
        if let [(i, 0)] = cells[..]
            && self.layout.cells[i].vector
        {
            return self.state.frame[i];
        }
        if ty == Type::V128 {
            let whole = self.gather(word(width), cells);
            return self.bits(ty, whole);
        }
        self.gather(ty, cells)
    }

    /// The value that general cells hold, each some bytes from its start.
    fn gather(&mut self, ty: Type, cells: Vec<(usize, u8)>) -> Value {
        let mut whole = None;
        for (i, from) in cells {
            let mut part = self.state.frame[i];
            part = match self.layout.cells[i].width {
                1 => self.unary(IntUnary::ZeroExtend8, part),
                2 => self.unary(IntUnary::ZeroExtend16, part),
                _ => part,
            };
            if ty == Type::I64 && self.func.ty(part) == Type::I32 {
                part = self.unary(IntUnary::Widen, part);
            }
            if from != 0 {
                part = self.int_imm(IntOp::Shl, part, u64::from(from) * 8);
            }
            whole = Some(match whole {
                Some(low) => self.int(IntOp::Or, low, part),
                None => part,
            });
        }
        whole.expect("an access has bytes")
    }

    fn load_bytes(&mut self, ty: Type, width: u8, addr: Value) -> Value {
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
        if let Some(cells) = self.layout.find(pc, true, width) {
            if let [(i, 0)] = cells[..]
                && self.layout.cells[i].vector
            {
                self.state.frame[i] = self.low(width, value);
                return;
            }
            let value = if self.func.ty(value) == Type::V128 {
                self.bits(word(width), value)
            } else {
                value
            };
            for (i, from) in cells {
                let mut part = value;
                if from != 0 {
                    part = self.int_imm(IntOp::Shr, part, u64::from(from) * 8);
                }
                if self.layout.cells[i].width != 8 && self.func.ty(part) == Type::I64 {
                    part = self.unary(IntUnary::Low32, part);
                }
                self.state.frame[i] = part;
            }
            return;
        }
        self.store_bytes(addr, width, value, next);
    }

    fn store_bytes(&mut self, addr: Value, width: u8, value: Value, next: u64) {
        let pc = self.insns[self.index].ip();
        let after = self.record(next, self.budget.unused(self.index));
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

    fn expect(&mut self, value: Value, bits: u64) {
        let pc = self.insns[self.index].ip();
        self.func.push(self.block, Op::Expect { value, bits, pc });
    }

    fn call(&mut self, to: u64) -> Option<()> {
        let i = self.insns[self.index];
        if i.code() == Code::Call_rm64 {
            // Resolve even [rsp - 8] before writing the return slot.
            let target = self.place(0)?;
            let actual = self.read(target);
            self.expect(actual, to);
        }
        let ret = self.constant(Type::I64, i.next_ip());
        let top = self.int_imm(IntOp::Sub, self.state.regs[4], 8);
        self.state.regs[4] = top;
        self.store_bytes(top, 8, ret, to);
        Some(())
    }

    fn ret(&mut self, to: u64) {
        let i = self.insns[self.index];
        let top = self.state.regs[4];
        let actual = self.load_bytes(Type::I64, 8, top);
        self.expect(actual, to);
        let extra = if i.code() == Code::Retnq_imm16 {
            u64::from(i.immediate16())
        } else {
            0
        };
        self.state.regs[4] = self.int_imm(IntOp::Add, top, 8 + extra);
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
