//! Exact flag demand on the superblock's forward edges.
//!
//! A reader or a join needs its bits in FLAGS. A stop (a fault, a refused
//! access, a side exit or spent fuel) is cold. It computes the bits it
//! observes from the inputs of the instruction that last defined them, so
//! the hot path neither packs them nor pays for the stop. Inputs which do
//! not survive until the stop wait in a scratch vector register.
//! Undefined bits are preserved by the reference CPU, so never kill them.
use super::{
    abi::{self, FUEL, KEPT, RUN, imm, r},
    lower::Lower,
    shadow::Runtime,
};
use crate::translate::front::amd64::RflagsBits as F;
use crate::{
    encode::{
        self as a, Cond, Reg,
        Shift::Lsl,
        Size::{W, X},
    },
    translate::front::amd64::{ConditionCode as C, Instruction, K, M, R, gpr, width},
};
use std::mem::offset_of;

pub(super) const ALL: u32 = F::ZF | F::SF | F::OF | F::CF | F::PF | F::AF;
const RESULT: u32 = F::ZF | F::SF | F::PF;
const SLOTS: u8 = KEPT.end - KEPT.start;

pub(super) fn immediate(value: u64) -> Option<(u32, bool)> {
    if value < 4096 {
        Some((value as u32, false))
    } else if value & 4095 == 0 && value < 1 << 24 {
        Some(((value >> 12) as u32, true))
    } else {
        None
    }
}

/// Bits a cold observer computes from the instruction that defined them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Owed {
    pub at: usize,
    pub bits: u32,
    /// The scratch vector register that keeps the inputs, or none if the
    /// guest registers still hold them.
    slot: Option<u8>,
    /// Defined by the previous iteration. The first one owes nothing.
    carried: bool,
}

#[derive(Clone, Default)]
pub(super) struct Demand {
    /// Bits the instruction leaves in FLAGS.
    pub write: u32,
    /// Where it keeps its inputs for later observers.
    pub keep: Option<u8>,
    /// Take the condition from the NZCV of the preceding instruction.
    pub condition: Option<Cond>,
    pub zero_branch: bool,
    /// Bits of that instruction needed in FLAGS after this one.
    pub settle: u32,
    /// The same on a taken edge to a place in this unit.
    pub taken: u32,
    /// Owed at a stop in front of this instruction.
    pub before: Vec<Owed>,
    /// Owed at a stop behind a store, or on a taken edge out of the unit.
    /// On a backedge they are owed if no fuel is left for the iteration.
    pub after: Vec<Owed>,
}

pub(super) struct Plan {
    pub ops: Vec<Demand>,
    /// Owed on the edge behind the last instruction.
    pub end: Vec<Owed>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    None,
    Join(usize),
    Head,
    Out,
}

fn nzcv(op: M, cc: C) -> Option<Cond> {
    let sub = matches!(op, M::Sub | M::Cmp);
    let carry = if sub { Cond::Lo } else { Cond::Hs };
    Some(match cc {
        C::e => Cond::Eq,
        C::ne => Cond::Ne,
        C::s => Cond::Mi,
        C::ns => Cond::Pl,
        C::o => Cond::Vs,
        C::no => Cond::Vc,
        C::l => Cond::Lt,
        C::ge => Cond::Ge,
        C::le => Cond::Le,
        C::g => Cond::Gt,
        C::b if !matches!(op, M::Inc | M::Dec) => carry,
        C::ae if !matches!(op, M::Inc | M::Dec) => carry.invert(),
        C::be if sub => Cond::Ls,
        C::a if sub => Cond::Hi,
        _ => return None,
    })
}

/// A shift count which is known and not zero.
fn constant_shift(i: &Instruction) -> bool {
    matches!(i.mnemonic(), M::Shl | M::Shr | M::Sar) && definitions(i).0 != 0
}

/// The bits an instruction always and possibly defines.
fn definitions(i: &Instruction) -> (u32, u32) {
    let always = match i.mnemonic() {
        M::Add
        | M::Adc
        | M::Sub
        | M::Sbb
        | M::Cmp
        | M::Neg
        | M::Popcnt
        | M::Xadd
        | M::Cmpxchg
        | M::Comiss
        | M::Comisd
        | M::Ucomiss
        | M::Ucomisd
        | M::Ptest
        | M::Pcmpestri
        | M::Pcmpestrm
        | M::Pcmpistri
        | M::Pcmpistrm => ALL,
        M::And | M::Or | M::Xor | M::Test => ALL & !F::AF,
        M::Inc | M::Dec => ALL & !F::CF,
        M::Mul | M::Imul => F::CF | F::OF,
        M::Bt | M::Bts | M::Btr | M::Btc => F::CF,
        M::Div | M::Idiv => 0,
        M::Shl | M::Shr | M::Sar => {
            if matches!(i.op1_kind(), K::Register | K::Memory) {
                return (0, ALL & !F::AF);
            }
            match i.immediate(1) as u32 & if width(i) == 64 { 63 } else { 31 } {
                0 => 0,
                1 => ALL & !F::AF,
                _ => RESULT | F::CF,
            }
        }
        _ => return (0, i.rflags_modified() & ALL),
    };
    (always, always)
}

/// Lowering leaves out the bits which nothing needs.
fn selective(i: &Instruction) -> bool {
    matches!(
        i.mnemonic(),
        M::Add
            | M::Adc
            | M::Sub
            | M::Sbb
            | M::Cmp
            | M::Neg
            | M::And
            | M::Or
            | M::Xor
            | M::Test
            | M::Inc
            | M::Dec
            | M::Mul
            | M::Imul
            | M::Bt
            | M::Bts
            | M::Btr
            | M::Btc
            | M::Shl
            | M::Shr
            | M::Sar
    )
}

/// The bits `Lower::settle` can compute, and the registers it needs.
fn recipe(i: &Instruction) -> (u32, Option<u16>) {
    let bit = |r: R| 1 << gpr(r).index;
    let dst = i.op0_register();
    let source = (i.op1_kind() == K::Register).then(|| i.op1_register());
    let register = i.op0_kind() == K::Register;
    let direct = register && (i.op_count() < 2 || i.op1_kind() != K::Memory);
    match i.mnemonic() {
        M::Cmp | M::Test => (ALL, direct.then(|| bit(dst) | source.map_or(0, bit))),
        M::And | M::Or | M::Xor => (ALL, register.then(|| bit(dst))),
        M::Shl | M::Shr | M::Sar if constant_shift(i) => (RESULT, register.then(|| bit(dst))),
        M::Inc | M::Dec | M::Neg => (ALL, register.then(|| bit(dst))),
        M::Add | M::Sub => (
            ALL,
            match source {
                _ if !direct => None,
                Some(s) if s == dst => (i.mnemonic() == M::Sub).then_some(0),
                Some(s) if s.full_register() == dst.full_register() => None,
                s => Some(bit(dst) | s.map_or(0, bit)),
            },
        ),
        _ => (0, None),
    }
}

/// Scratch registers which hold everything the recipe needs.
fn kept(i: &Instruction) -> u8 {
    let two = matches!(i.mnemonic(), M::Add | M::Sub | M::Cmp)
        && matches!(i.op1_kind(), K::Register | K::Memory);
    1 + u8::from(two)
}

/// A store can retire its own code and then stop behind itself.
fn stores(i: &Instruction) -> bool {
    i.op0_kind() == K::Memory
        && !matches!(
            i.mnemonic(),
            M::Cmp
                | M::Test
                | M::Bt
                | M::Nop
                | M::Mul
                | M::Imul
                | M::Div
                | M::Idiv
                | M::Push
                | M::Call
                | M::Jmp
        )
}

pub(super) fn may_stop(i: &Instruction) -> bool {
    i.op_kinds().any(|k| k == K::Memory) && !matches!(i.mnemonic(), M::Lea | M::Nop)
        || i.is_string_instruction()
        || matches!(
            i.mnemonic(),
            M::Push
                | M::Pop
                | M::Call
                | M::Ret
                | M::Leave
                | M::Pushf
                | M::Popf
                | M::Pushfq
                | M::Popfq
                | M::Div
                | M::Idiv
        )
        || i.mnemonic() == M::Jmp && i.op0_kind() != K::NearBranch64
        || adv_cpu_core::amd64::SimdValue::decode(i).is_some()
        || adv_cpu_core::amd64::LegacyValue::supports(i)
}

struct Analysis<'a> {
    insns: &'a [Instruction],
    edges: Vec<Edge>,
    joins: Vec<bool>,
    stops: Vec<bool>,
    writes: &'a [u16],
    /// Bits which must be in FLAGS and bits which only a stop observes.
    needed: Vec<u32>,
    owed: Vec<u32>,
    behind: Vec<(u32, u32)>,
    head: u32,
    ops: Vec<Demand>,
    /// Bits no stop could compute, so their definition stores them.
    stored: Vec<u32>,
    /// The same for a fused latch, on its way to the next iteration.
    repeated: Vec<u32>,
    slots: u8,
    carry: Vec<Pending>,
    changed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pending {
    owed: Owed,
    lost: bool,
}

/// Plan which bits each instruction leaves behind. `writes` are the general
/// registers each instruction changes.
pub(super) fn analyze(insns: &[Instruction], writes: &[u16], optimize: bool) -> Plan {
    let len = insns.len();
    let mut joins = vec![false; len];
    let edges = insns
        .iter()
        .enumerate()
        .map(|(n, i)| {
            if !i.is_jcc_short_or_near()
                && !(i.mnemonic() == M::Jmp && i.op0_kind() == K::NearBranch64)
            {
                return Edge::None;
            }
            match insns.iter().position(|j| j.ip() == i.near_branch_target()) {
                Some(to) if to > n => {
                    joins[to] = true;
                    Edge::Join(to)
                }
                Some(0) if optimize && n + 1 == len => Edge::Head,
                _ => Edge::Out,
            }
        })
        .collect();
    let mut a = Analysis {
        insns,
        edges,
        joins,
        stops: insns.iter().map(may_stop).collect(),
        writes,
        needed: vec![0; len + 1],
        owed: vec![0; len + 1],
        behind: vec![(0, 0); len],
        head: 0,
        ops: vec![Demand::default(); len],
        stored: vec![0; len],
        repeated: vec![0; len],
        slots: 0,
        carry: vec![],
        changed: false,
    };
    a.liveness();
    let mut passes = 0;
    let end = loop {
        // Every pass adds a slot or a bit to store, until none is missing.
        passes += 1;
        assert!(passes <= 16 * len + 32, "flag demand does not settle");
        a.changed = false;
        let end = a.walk();
        if !a.changed {
            break end;
        }
    };
    Plan { ops: a.ops, end }
}

impl Analysis<'_> {
    fn liveness(&mut self) {
        let len = self.insns.len();
        loop {
            // The edge behind a conditional exit computes its flags itself.
            (self.needed[len], self.owed[len]) = match self.edges[len - 1] {
                Edge::Head if self.insns[len - 1].mnemonic() == M::Jmp => (0, 0),
                _ if self.insns[len - 1].is_jcc_short_or_near() => (0, ALL),
                _ => (ALL, 0),
            };
            for n in (0..len).rev() {
                let i = &self.insns[n];
                let (mut needed, mut owed) = (self.needed[n + 1], self.owed[n + 1]);
                let taken = match self.edges[n] {
                    Edge::Join(to) => Some((self.needed[to], 0)),
                    Edge::Head => Some((self.head, ALL)),
                    // A jump out of the unit has no cold edge that settles
                    // what it owes, and its target may read every bit. What
                    // follows it in the trace belongs to another path.
                    Edge::Out if i.mnemonic() == M::Jmp => Some((ALL, 0)),
                    Edge::Out => Some((0, ALL)),
                    Edge::None => None,
                };
                if let Some(taken) = taken {
                    if i.mnemonic() == M::Jmp {
                        (needed, owed) = taken;
                    } else {
                        needed |= taken.0;
                        owed |= taken.1;
                    }
                }
                if stores(i) {
                    owed |= ALL;
                }
                self.behind[n] = (needed, owed);
                self.ops[n].condition = self.fuse(n, needed | owed);
                let reads = if self.ops[n].condition.is_some() {
                    0
                } else {
                    i.rflags_read() & ALL
                };
                let always = definitions(i).0;
                needed = needed & !always | reads;
                owed &= !always;
                if self.stops[n] {
                    owed = ALL;
                }
                // Paths with different definitions meet in FLAGS.
                if self.joins[n] {
                    needed |= owed;
                }
                self.needed[n] = needed;
                self.owed[n] = owed & !needed;
            }
            if self.edges[len - 1] != Edge::Head || self.needed[0] & !self.head == 0 {
                return;
            }
            self.head |= self.needed[0];
        }
    }

    /// Can this instruction use the host flags of the one before?
    fn fuse(&self, n: usize, live: u32) -> Option<Cond> {
        let j = &self.insns[n];
        let i = &self.insns[n.checked_sub(1)?];
        let op = i.mnemonic();
        let compare = matches!(op, M::Cmp | M::Test);
        if self.joins[n]
            || j.op_kinds().any(|k| k == K::Memory)
            || !compare
                && (!matches!(
                    op,
                    M::Add | M::Sub | M::Inc | M::Dec | M::And | M::Or | M::Xor
                ) || width(i) < 32
                    || i.op_kinds().any(|k| k == K::Memory)
                    || recipe(i).1.is_none())
        {
            return None;
        }
        let cond = nzcv(op, j.condition_code())?;
        // Zero extension keeps equality and unsigned order.
        if width(i) < 32
            && !(matches!(cond, Cond::Eq | Cond::Ne)
                || op == M::Cmp && matches!(cond, Cond::Lo | Cond::Hs | Cond::Ls | Cond::Hi))
        {
            return None;
        }
        // Later observers still need the inputs which the select replaces.
        let inputs = (0..i.op_count())
            .filter(|&n| i.op_kind(n) == K::Register)
            .fold(0, |m, n| m | 1u16 << gpr(i.op_register(n)).index);
        (j.is_jcc_short_or_near() || live & definitions(i).1 == 0 || self.writes[n] & inputs == 0)
            .then_some(cond)
    }

    /// Something observes bits whose inputs are gone.
    fn lose(&mut self, owed: Owed) {
        self.changed = true;
        let need = kept(&self.insns[owed.at]);
        if self.slots + need <= SLOTS {
            self.ops[owed.at].keep = Some(self.slots);
            self.slots += need;
        } else {
            self.store(owed);
        }
    }

    fn store(&mut self, owed: Owed) {
        self.changed = true;
        if owed.carried && self.fused(owed.at) && self.edges[owed.at + 1] == Edge::Head {
            self.repeated[owed.at] |= owed.bits;
        } else {
            self.stored[owed.at] |= owed.bits;
        }
    }

    fn fused(&self, n: usize) -> bool {
        self.ops.get(n + 1).is_some_and(|d| d.condition.is_some())
    }

    fn pending(&self, at: usize, bits: u32) -> Pending {
        let slot = self.ops[at].keep;
        Pending {
            owed: Owed {
                at,
                bits,
                slot,
                carried: false,
            },
            lost: slot.is_none() && recipe(&self.insns[at]).1.is_none(),
        }
    }

    fn observe(&mut self, pending: &[Pending]) -> Vec<Owed> {
        // A fused latch can owe nothing once its taken edge writes every bit.
        let pending = pending.iter().filter(|p| p.owed.bits != 0);
        for p in pending.clone().filter(|p| p.lost) {
            self.lose(p.owed);
        }
        pending.map(|p| p.owed).collect()
    }

    /// Follow the bits that only stops observe from their definitions.
    /// Repeat until every observer finds what it needs.
    fn walk(&mut self) -> Vec<Owed> {
        let len = self.insns.len();
        let mut pending: Vec<Pending> = self.carry.clone();
        for p in &mut pending {
            p.owed.slot = self.ops[p.owed.at].keep;
            p.lost &= p.owed.slot.is_none();
        }
        for n in 0..len {
            let i = &self.insns[n];
            if self.joins[n] {
                pending.clear();
            }
            self.ops[n].before = if self.stops[n] {
                self.observe(&pending)
            } else {
                vec![]
            };
            for p in &mut pending {
                let inputs = recipe(&self.insns[p.owed.at]).1.unwrap_or(0);
                p.lost |= p.owed.slot.is_none() && self.writes[n] & inputs != 0;
            }
            let (always, possibly) = definitions(i);
            for p in &mut pending {
                if p.owed.bits & possibly & !always != 0 {
                    let mut owed = p.owed;
                    owed.bits &= possibly & !always;
                    self.store(owed);
                }
                p.owed.bits &= !possibly;
            }
            pending.retain(|p| p.owed.bits != 0);
            let (needed, owed) = self.behind[n];
            let mut after = vec![];
            if self.ops[n].condition.is_some() {
                // The producer takes effect on the edges behind its consumer.
                let from = n - 1;
                let bits = definitions(&self.insns[from]).1;
                let own = self.pending(from, bits);
                let mut taken = 0;
                match self.edges[n] {
                    Edge::Join(to) => taken = bits & self.needed[to],
                    Edge::Out => {
                        after = self.observe(&pending);
                        // Its operands are still in the scratch registers.
                        after.push(own.owed);
                    }
                    Edge::Head => {
                        let mut own = own;
                        if own.lost && self.slots + kept(&self.insns[from]) > SLOTS {
                            self.changed |= self.repeated[from] != bits;
                            self.repeated[from] = bits;
                            own.lost = false;
                        }
                        taken = bits & (self.head | self.repeated[from]);
                        own.owed.bits &= !self.repeated[from];
                        pending.push(own);
                        after = self.observe(&pending);
                        self.repeat(&pending);
                        pending.pop();
                    }
                    Edge::None => {}
                }
                let (needed, owed) = (self.needed[n + 1], self.owed[n + 1]);
                let settle =
                    bits & (needed | self.stored[from] | if n + 1 == len { owed } else { 0 });
                self.ops[n].settle = settle;
                self.ops[n].taken = taken;
                let i = &self.insns[from];
                self.ops[n].zero_branch =
                    matches!(self.ops[n].condition, Some(Cond::Eq | Cond::Ne))
                        && self.insns[n].is_jcc_short_or_near()
                        && i.op0_kind() == K::Register
                        && width(i) >= 32
                        && match i.mnemonic() {
                            M::Cmp => {
                                !matches!(i.op1_kind(), K::Register | K::Memory)
                                    && i.immediate(1) == 0
                            }
                            M::Test => i.op1_register() == i.op0_register(),
                            _ => true,
                        };
                let rest = bits & owed & !settle;
                if rest != 0 {
                    pending.push(self.pending(from, rest));
                }
            } else {
                if possibly != 0 && !self.fused(n) {
                    let can = recipe(i).0;
                    let write = possibly & (needed | self.stored[n] | owed & !can);
                    self.ops[n].write = if selective(i) { write } else { ALL };
                    let rest = possibly & owed & !self.ops[n].write;
                    if rest != 0 {
                        pending.push(self.pending(n, rest));
                    }
                } else {
                    self.ops[n].write = if selective(i) { 0 } else { ALL };
                }
                match self.edges[n] {
                    Edge::Out | Edge::Head
                        if i.is_jcc_short_or_near() || self.edges[n] == Edge::Head =>
                    {
                        after = self.observe(&pending);
                        if self.edges[n] == Edge::Head {
                            self.repeat(&pending);
                        }
                    }
                    _ if stores(i) => after = self.observe(&pending),
                    _ => {}
                }
            }
            self.ops[n].after = after;
        }
        self.observe(&pending)
    }

    /// Hand what the next iteration can still observe to the loop head.
    fn repeat(&mut self, pending: &[Pending]) {
        let carry: Vec<_> = pending
            .iter()
            .copied()
            .filter_map(|mut p| {
                p.owed.bits &= self.owed[0];
                p.owed.carried = true;
                (p.owed.bits != 0).then_some(p)
            })
            .collect();
        if carry != self.carry {
            self.carry = carry;
            self.changed = true;
        }
    }
}

impl Lower<'_> {
    fn hold(&mut self, slot: u8, from: Reg) {
        self.a
            .emit(a::fmov_to_v(X, a::VReg::new(KEPT.start + slot), from));
    }

    /// Keep x0 and x1 of an arithmetic instruction, or the result in x2.
    pub fn keep(&mut self, op: M, immediate: bool) {
        let Some(slot) = self.keep.take() else {
            return;
        };
        match op {
            M::Add | M::Sub | M::Cmp => {
                self.hold(slot, r(0));
                if !immediate {
                    self.hold(slot + 1, r(1));
                }
            }
            M::Inc | M::Dec => self.hold(slot, r(0)),
            M::Neg => self.hold(slot, r(1)),
            _ => self.hold(slot, r(2)),
        }
    }

    /// Emit the instruction in its architectural destination and leave at
    /// most NZCV. An observer of its flags computes them from the inputs.
    pub fn fast_alu(&mut self, i: &Instruction, set: bool) {
        let op = i.mnemonic();
        let size = if width(i) == 64 { X } else { W };
        let compare = matches!(op, M::Cmp | M::Test);
        let memory = i.op_kinds().any(|k| k == K::Memory);
        let constant =
            matches!(op, M::Inc | M::Dec) || !matches!(i.op1_kind(), K::Register | K::Memory);
        let value = match op {
            M::Inc | M::Dec => Some(1),
            _ if constant => Some(i.immediate(1)),
            _ => None,
        };
        let arithmetic = matches!(op, M::Add | M::Sub | M::Cmp | M::Inc | M::Dec);
        let short = value.filter(|_| arithmetic).and_then(immediate);
        let (x, y);
        if compare && (memory || width(i) < 32) {
            // Observers right behind the branch use these two registers.
            if short.is_none() {
                self.source(i, 1, r(1));
            }
            self.source(i, 0, r(0));
            (x, y) = (r(0), r(1));
        } else {
            x = abi::pinned(gpr(i.op0_register()).index);
            if compare && !set && self.keep.is_none() {
                return;
            }
            y = if short.is_some() {
                r(1)
            } else if i.op1_kind() == K::Register {
                abi::pinned(gpr(i.op1_register()).index)
            } else {
                self.source(i, 1, r(1));
                r(1)
            };
        }
        let z = if compare { Reg::ZR } else { x };
        let slot = self.keep.take();
        if let Some(slot) = slot.filter(|_| arithmetic) {
            self.hold(slot, x);
            if !constant {
                self.hold(slot + 1, y);
            }
        }
        let sub = matches!(op, M::Sub | M::Dec | M::Cmp);
        if let Some((v, shift)) = short {
            let f = match (sub, set) {
                (true, true) => a::subs_imm,
                (false, true) => a::adds_imm,
                (true, false) => a::sub_imm,
                _ => a::add_imm,
            };
            if !compare || set {
                self.a.emit(f(size, z, x, v, shift));
            }
            return;
        }
        let z = if op == M::Test && slot.is_some() {
            r(2)
        } else {
            z
        };
        let f = match op {
            M::And | M::Test if set => a::ands,
            M::And | M::Test => a::and,
            M::Or => a::orr,
            M::Xor => a::eor,
            _ if sub && set => a::subs,
            _ if sub => a::sub,
            _ if set => a::adds,
            _ => a::add,
        };
        if !compare || set || op == M::Test && slot.is_some() {
            self.a.emit(f(size, z, x, y, Lsl, 0));
        }
        if set && matches!(op, M::Or | M::Xor) {
            self.a.emit(a::ands(size, Reg::ZR, z, z, Lsl, 0));
        }
        if let Some(slot) = slot.filter(|_| !arithmetic) {
            self.hold(slot, z);
        }
    }

    /// Compute what a cold observer needs. Nothing but FLAGS and scratch
    /// registers change. `fresh` is a fused compare directly before it.
    pub fn settle(&mut self, insns: &[Instruction], owed: &[Owed], fresh: Option<usize>) {
        let fresh = |o: &Owed| fresh == Some(o.at) && !o.carried;
        for o in owed.iter().filter(|o| fresh(o)) {
            self.compute(&insns[o.at], o.bits, None, true);
        }
        for o in owed.iter().filter(|o| !o.carried && !fresh(o)) {
            self.compute(&insns[o.at], o.bits, o.slot, false);
        }
        if !owed.iter().any(|o| o.carried) {
            return;
        }
        // The region stored its fuel at the entry, before this iteration
        // was charged.
        let first = self.a.label();
        self.a.emit_all(&[
            a::ldr(X, r(3), RUN, offset_of!(Runtime, remaining) as u32),
            a::add_imm(X, r(4), FUEL, insns.len() as u32, false),
            a::cmp(X, r(3), r(4), Lsl, 0),
        ]);
        self.a.b_cond(Cond::Eq, first);
        for o in owed.iter().filter(|o| o.carried) {
            self.compute(&insns[o.at], o.bits, o.slot, false);
        }
        self.a.bind(first);
    }

    /// Compute every flag of an instruction whose inputs are unchanged.
    pub fn materialize(&mut self, i: &Instruction) {
        self.compute(i, ALL, None, false);
    }

    pub fn compute(&mut self, i: &Instruction, bits: u32, slot: Option<u8>, fresh: bool) {
        let op = i.mnemonic();
        let bits_wide = width(i);
        let size = if bits_wide == 64 { X } else { W };
        self.want = bits;
        self.keep = None;
        let constant = i.op_count() > 1 && !matches!(i.op1_kind(), K::Register | K::Memory);
        let slot = slot.map(|s| a::VReg::new(KEPT.start + s));
        let op = match op {
            M::Cmp => {
                if let Some(v) = slot {
                    self.a.emit(a::fmov_from_v(X, r(0), v));
                } else if i.op0_kind() == K::Register {
                    self.read(gpr(i.op0_register()), r(0));
                } else {
                    assert!(fresh);
                }
                M::Cmp
            }
            M::Test if slot.is_none() => {
                if i.op0_kind() == K::Register {
                    self.read(gpr(i.op0_register()), r(0));
                } else {
                    assert!(fresh);
                }
                M::Test
            }
            M::And | M::Or | M::Xor | M::Test | M::Shl | M::Shr | M::Sar => {
                match slot {
                    Some(v) => self.a.emit(a::fmov_from_v(X, r(0), v)),
                    None => self.read(gpr(i.op0_register()), r(0)),
                }
                self.a.emit(a::mov(X, r(1), r(0)));
                return self.alu(M::Test, bits_wide);
            }
            M::Neg => {
                match slot {
                    Some(v) => self.a.emit(a::fmov_from_v(X, r(1), v)),
                    None => {
                        self.read(gpr(i.op0_register()), r(1));
                        self.a.emit(a::sub(size, r(1), Reg::ZR, r(1), Lsl, 0));
                        if bits_wide < 32 {
                            self.a.emit(a::ubfx(W, r(1), r(1), 0, bits_wide));
                        }
                    }
                }
                self.a.emit(a::mov(X, r(0), Reg::ZR));
                return self.alu(M::Sub, bits_wide);
            }
            _ => {
                if let Some(v) = slot {
                    self.a.emit(a::fmov_from_v(X, r(0), v));
                }
                op
            }
        };
        if matches!(op, M::Inc | M::Dec) {
            imm(&mut self.a, r(1), 1);
        } else if constant {
            self.source(i, 1, r(1));
        } else if let Some(v) = slot {
            self.a
                .emit(a::fmov_from_v(X, r(1), a::VReg::new(v.number() as u8 + 1)));
        } else if i.op1_kind() == K::Register {
            self.read(gpr(i.op1_register()), r(1));
        } else {
            assert!(fresh);
        }
        if slot.is_none() && matches!(op, M::Add | M::Sub | M::Inc | M::Dec) {
            if op == M::Sub && !constant && i.op1_register() == i.op0_register() {
                self.a
                    .emit_all(&[a::mov(X, r(0), Reg::ZR), a::mov(X, r(1), Reg::ZR)]);
            } else {
                // The result and the operand give the old destination.
                let undo = if matches!(op, M::Add | M::Inc) {
                    a::sub
                } else {
                    a::add
                };
                self.read(gpr(i.op0_register()), r(0));
                self.a.emit(undo(size, r(0), r(0), r(1), Lsl, 0));
                if bits_wide < 32 {
                    self.a.emit(a::ubfx(W, r(0), r(0), 0, bits_wide));
                }
            }
        }
        self.alu(op, bits_wide);
    }
}
