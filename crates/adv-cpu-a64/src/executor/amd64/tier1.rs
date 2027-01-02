//! Pass one bounds the stack frame and propagates flag demand through joins.
//! Pass two places guards, guest operations, then cold edges and landing pads.
use super::{
    abi::{self, EA, FUEL, NEXT, RSP, RUN, Site, imm, r},
    address, flags,
    lower::{Lower, Window},
    memory::Place,
    shadow, tier2,
};
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Cond,
        Shift::Lsl,
        Size::{W, X},
    },
    policy::region::Budget,
    translate::front::amd64::{
        ConditionCode as C, Instruction, K, M, R, RflagsBits as F, gpr, register_facts, width,
    },
};
use std::mem::offset_of;

pub(super) struct Link {
    pub offset: usize,
    /// The exit to the owner (or cold flag-settling stub) until linked.
    pub cold: usize,
    pub target: u64,
    pub call: bool,
    /// True when this hot branch elides dead flags killed by the target's
    /// straight-line prefix and requires `target.count <= TRACE` without a
    /// promoted region so the caller's `FUEL >= TRACE` check guarantees entry.
    pub fast_flags: bool,
}

pub(super) struct Stubs {
    pub guest: u64,
    pub exit: usize,
    pub memory_calls: Vec<(usize, u8)>,
    pub ret_miss: Option<usize>,
}

/// Per-entry speculative guard policy. A single register's guard miss revokes
/// only that register so stack proofs, other base guards, and FP preheader
/// arming remain intact instead of deoptimizing the entire unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct GuardPolicy {
    /// Guest GPR bitmask (`0..16`, bit 4 = `RSP`) whose speculative aperture
    /// guards failed and must stay on ordinary per-access checks.
    pub rejected_regs: u16,
    /// Full checked mode: disables all speculative proofs and FP preheader.
    pub checked: bool,
}

impl GuardPolicy {
    pub const CHECKED: Self = Self {
        rejected_regs: u16::MAX,
        checked: true,
    };

    #[inline]
    pub fn allows_reg(self, reg: u8) -> bool {
        !self.checked && (self.rejected_regs & (1u16 << reg)) == 0
    }

    #[inline]
    pub fn allows_stack(self) -> bool {
        self.allows_reg(4)
    }
}

impl From<bool> for GuardPolicy {
    #[inline]
    fn from(checked: bool) -> Self {
        if checked {
            Self::CHECKED
        } else {
            Self::default()
        }
    }
}

pub(super) struct Unit {
    pub stubs: Option<Stubs>,
    pub words: Vec<u32>,
    /// Word index in `words` where hot inline code ends and cold pads/stops begin.
    #[allow(dead_code)]
    pub hot_end: usize,
    /// Byte range within the cold slice (`words[hot_end..]`) occupied by raw
    /// 64-bit literals, passed as `cold_data_ranges` to `CodeCache::relocate_split_code`.
    #[allow(dead_code)]
    pub cold_data: Option<std::ops::Range<usize>>,
    /// Bitmask of guest GPRs (`0..16`, bit 4 = `RSP`) guarded at the unit entry.
    pub entry_guarded_regs: u16,
    #[cfg(test)]
    pub offsets: Vec<usize>,
    pub entry: usize,
    pub sites: Vec<Site>,
    pub links: Vec<Link>,
}

pub(super) fn stack_delta(i: &Instruction, delta: i64) -> Option<i64> {
    let change = match i.mnemonic() {
        M::Call | M::Push | M::Pushfq => -8,
        M::Popfq => 8,
        M::Pushf => -2,
        M::Popf => 2,
        M::Leave => return None,
        M::Pop if i.op0_register() != R::RSP => 8,
        M::Ret => 8 + i.immediate16() as i64,
        M::Cmp | M::Test => 0,
        M::Xadd | M::Xchg if i.op1_register().full_register() == R::RSP => return None,
        _ if i.op0_register().full_register() != R::RSP => 0,
        M::Add | M::Sub
            if i.op0_register() == R::RSP
                && matches!(i.op1_kind(), K::Immediate8to64 | K::Immediate32to64) =>
        {
            let imm = i.immediate(1) as i64;
            if i.mnemonic() == M::Sub { -imm } else { imm }
        }
        M::Lea
            if i.op0_register() == R::RSP
                && i.memory_base() == R::RSP
                && i.memory_index() == R::None =>
        {
            i.memory_displacement64() as i64
        }
        _ => return None,
    };
    delta.checked_add(change)
}

/// A single guarded host stack base serves the complete linear frame.
/// An entry with unsuitable alignment or range is recompiled with per-EA
/// checks and the sparse path. No speculative guard raises a guest fault.
pub(super) struct Proof {
    pub elide: Vec<bool>,
    /// Aperture-elision for the explicit memory operand of `Call`, `Jmp`,
    /// `Push` and `Pop` (distinct from `elide`, which covers their `RSP` slot).
    pub operand_elide: Vec<bool>,
    pub stack: Vec<Option<i64>>,
    range: Option<(i64, i64)>,
    /// One past the highest byte offset relative to entry RSP across every
    /// operand covered by this proof (including `Proof::cover` intervals).
    cover_end: i64,
    /// Required low four bits of the incoming stack pointer.
    alignment: Option<i64>,
}

impl Proof {
    fn new(insns: &[Instruction], enabled: bool, reached: Option<&[bool]>) -> Self {
        let mut proof = Self {
            elide: vec![false; insns.len()],
            operand_elide: vec![false; insns.len()],
            stack: vec![None; insns.len()],
            range: None,
            cover_end: i64::MIN,
            alignment: None,
        };
        let mut delta = enabled.then_some(0i64);
        for (n, i) in insns.iter().enumerate() {
            let Some(sp) = delta else { break };
            let operand = match i.mnemonic() {
                // A terminal return slot alone can use the indexed access
                // and its own aperture check without building a frame base.
                M::Call | M::Ret if proof.range.is_none() => None,
                M::Call | M::Push | M::Pushfq => Some((sp - 8, 8)),
                M::Pop | M::Ret | M::Popfq => Some((sp, 8)),
                M::Pushf => Some((sp - 2, 2)),
                M::Popf => Some((sp, 2)),
                M::Lea | M::Bt | M::Bts | M::Btr | M::Btc => None,
                _ if i.memory_base() == R::RSP
                    && i.memory_index() == R::None
                    && !matches!(i.memory_segment(), R::FS | R::GS)
                    && i.memory_size().size() != 0 =>
                {
                    Some((
                        sp + i.memory_displacement64() as i64,
                        i.memory_size().size() as i64,
                    ))
                }
                _ => None,
            };
            if let Some((lo, width)) = operand
                && reached.is_none_or(|r| r[n])
            {
                let hi = lo + width - 1;
                proof.range = Some(
                    proof
                        .range
                        .map_or((lo, hi), |(l, h)| (l.min(lo), h.max(hi))),
                );
                proof.cover_end = proof.cover_end.max(lo + width);
                proof.elide[n] = true;
                proof.stack[n] = Some(lo);
                if width == 16
                    && lo & 7 == 0
                    && matches!(
                        i.mnemonic(),
                        M::Movaps
                            | M::Movapd
                            | M::Movdqa
                            | M::Movntps
                            | M::Movntpd
                            | M::Movntdq
                            | M::Movntdqa
                    )
                {
                    proof.alignment.get_or_insert(lo & 15);
                }
            }
            delta = stack_delta(i, sp);
        }
        proof
    }

    /// Include an address relative to the entry RSP in the stack guard. Tier 1
    /// only widens a guard that already checks a range.
    pub fn cover(&mut self, at: i64, end: i64, optimize: bool) -> bool {
        match &mut self.range {
            Some((lo, hi)) if optimize || *hi - *lo >= 8 => {
                *lo = at.min(*lo);
                *hi = at.max(*hi);
            }
            range @ None if optimize => *range = Some((at, at)),
            _ => return false,
        }
        self.cover_end = self.cover_end.max(end);
        true
    }

    fn check(&self, l: &mut Lower<'_>) {
        let (Some(w), Some((min, max))) = (l.window, self.range) else {
            return;
        };
        let start = w.base as i128;
        let end = (start + w.width as i128 - 1).min(u64::MAX as i128);
        let lo = (start - min as i128).max(0);
        let hi = (end - max as i128).min(u64::MAX as i128);
        if lo > hi {
            l.a.b(l.slow);
            return;
        }
        let align_mask = if self.alignment.is_some() {
            15u64
        } else {
            7u64
        };
        let align = i128::from(align_mask) + 1;
        let req = i128::from(self.alignment.unwrap_or(0));
        let lo_aligned = lo + ((req - lo) & i128::from(align_mask));
        let slack = (w.guard_end - w.width) as i128;
        if w.base == 0
            && w.width.is_power_of_two()
            && lo_aligned < 4096
            && (w.width as u64).checked_add(lo_aligned as u64).is_some()
            && lo_aligned + i128::from(self.cover_end) - align <= slack
        {
            // When the entire frame fits inside the aperture plus its trailing
            // PROT_NONE guard, one bitmask test validates range and alignment.
            let offset = if lo_aligned == 0 {
                RSP
            } else {
                l.a.emit(a::sub_imm(X, r(4), RSP, lo_aligned as u32, false));
                r(4)
            };
            l.a.emit(a::tst_imm(X, offset, !(w.width as u64 - 1) | align_mask));
            l.a.b_cond(Cond::Ne, l.slow);
            l.a.emit(a::add(X, abi::STACK, abi::BASE, RSP, Lsl, 0));
            return;
        }
        let offset = if lo == 0 {
            RSP
        } else {
            if lo < 4096 {
                l.a.emit(a::sub_imm(X, r(4), RSP, lo as u32, false));
            } else {
                imm(&mut l.a, r(4), lo as u64);
                l.a.emit(a::sub(X, r(4), RSP, r(4), Lsl, 0));
            }
            r(4)
        };
        if self.alignment.is_none() && lo & 7 == 0 && hi - lo == w.width as i128 - 8 {
            // A single aligned slot fits exactly when the offset has
            // neither bits above the aperture nor any low alignment bits.
            l.a.emit(a::tst_imm(X, offset, !(w.width as u64 - 1) | 7));
            l.a.b_cond(Cond::Ne, l.slow);
        } else {
            imm(&mut l.a, r(5), (hi - lo) as u64);
            let base = if self.alignment == Some(8) {
                l.a.emit(a::sub_imm(X, r(6), RSP, 8, false));
                r(6)
            } else {
                RSP
            };
            l.a.emit_all(&[
                a::tst_imm(X, base, align_mask),
                a::ccmp(X, offset, r(5), 2, Cond::Eq),
            ]);
            l.a.b_cond(Cond::Hi, l.slow);
        }
        l.a.emit(a::add(X, abi::STACK, abi::BASE, RSP, Lsl, 0));
    }
}

/// Whether each instruction is the target of a branch in the unit.
struct Edge {
    offset: usize,
    label: Label,
    target: u64,
    call: bool,
}
const REMAINING: u32 = offset_of!(shadow::Runtime, remaining) as u32;

/// x4 holds the owner's counter table. Keep the same width as fuel and
/// saturate only when exporting the code index. Clobbers x2 and x6.
fn increment(a: &mut Asm, counter: usize, delta: a::Reg) {
    let bytes = counter as u64 * 8;
    // The scaled load/store displacement covers the low 15 bits.
    let high = bytes & !0x7fff;
    let base = if high == 0 {
        r(4)
    } else {
        if high >= 1 << 24 {
            imm(a, r(2), high);
            a.emit(a::add(X, r(2), r(4), r(2), Lsl, 0));
        } else {
            a.emit(a::add_imm(X, r(2), r(4), (high >> 12) as u32, true));
        }
        r(2)
    };
    let offset = (bytes & 0x7fff) as u32;
    a.emit_all(&[
        a::ldr(X, r(6), base, offset),
        a::add(X, r(6), r(6), delta, Lsl, 0),
        a::str(X, r(6), base, offset),
    ]);
}

/// Add the iterations since the last count to the slot of this entry. A
/// worker has no counters, because its owner knows the whole split.
fn count_iterations(a: &mut Asm, count: u32, counter: usize) {
    let done = a.label();
    a.emit_all(&[
        a::ldr(X, r(3), RUN, REMAINING),
        a::ldr(X, r(4), RUN, offset_of!(shadow::Runtime, counters) as u32),
        a::str(X, FUEL, RUN, REMAINING),
        a::sub(X, r(3), r(3), FUEL, Lsl, 0),
        a::movz(W, r(2), count as u16, 0),
        a::udiv(X, r(3), r(3), r(2)),
    ]);
    a.cbz(X, false, r(4), done);
    increment(a, counter, r(3));
    a.bind(done);
}

pub(super) fn refund_tail(a: &mut Asm, count: u32, completed: usize) {
    let unused = Budget::linear(count as usize).owed(completed);
    if unused != 0 {
        a.emit(a::add_imm(X, FUEL, FUEL, unused, false));
    }
}

fn edge(a: &mut Asm, edges: &mut Vec<Edge>, target: u64, call: bool) {
    let label = a.label();
    edges.push(Edge {
        offset: a.offset(),
        label,
        target,
        call,
    });
    if call { a.bl(label) } else { a.b(label) }
}

struct ColdExit {
    offset: usize,
    label: Label,
    owed: Vec<flags::Owed>,
    fresh: Option<(usize, bool, bool)>,
    target: u64,
}

fn fast_edge(
    a: &mut Asm,
    cold_exits: &mut Vec<ColdExit>,
    target: u64,
    owed: Vec<flags::Owed>,
    fresh: Option<(usize, bool, bool)>,
) {
    const { assert!(crate::policy::amd64::TRACE.is_power_of_two()) };
    let cold_settle = a.label();
    // Preserve NZCV, r0, r1 and r6 while checking FUEL >= TRACE.
    a.emit(a::lsr_imm(
        X,
        r(4),
        FUEL,
        crate::policy::amd64::TRACE.trailing_zeros(),
    ));
    a.cbz(X, false, r(4), cold_settle);
    let offset = a.offset();
    a.b(cold_settle);
    cold_exits.push(ColdExit {
        offset,
        label: cold_settle,
        owed,
        fresh,
        target,
    });
}

pub(super) fn compile(
    insns: &[Instruction],
    window: Option<Window>,
    features: adv_cpu_core::HostFeatures,
    optimize: bool,
    counter: usize,
    guards: impl Into<GuardPolicy>,
    exit_live: &[(u64, u32)],
) -> Unit {
    let guards = guards.into();
    let mut layout = Asm::new();
    loop {
        match emit_site(
            insns,
            window,
            features,
            (layout, optimize),
            counter,
            guards,
            exit_live,
        ) {
            Ok(unit) => return unit,
            Err(mut a) => {
                a.rewind();
                layout = a;
            }
        }
    }
}

fn emit_site(
    insns: &[Instruction],
    window: Option<Window>,
    features: adv_cpu_core::HostFeatures,
    (mut a, optimize): (Asm, bool),
    counter: usize,
    policy: GuardPolicy,
    exit_live: &[(u64, u32)],
) -> Result<Unit, Asm> {
    let provable = window.is_some() && !policy.checked && tier2::balanced_joins(insns);
    let reached = (provable && !optimize).then(|| address::certain(insns));
    let mut proof = Proof::new(insns, provable && policy.allows_stack(), reached.as_deref());
    let exit = a.label();
    let end = a.label();
    let slow = a.label();
    let guest = window.map_or(0, |w| w.base);
    if optimize {
        abi::enter(&mut a, guest);
    }
    let entry = a.offset();
    let mut l = Lower {
        a,
        window: window.as_ref(),
        sites: vec![],
        accesses: vec![],
        slow,
        rip: insns[0].ip(),
        elide: false,
        fp_armed: false,
        fp_bounds: false,
        fp_discards: vec![],
        stack_offset: None,
        stack_alignment: proof.alignment,
        place: Default::default(),
        reuse: Default::default(),
        want: flags::ALL,
        spare: 0,
        keep: None,
        zero_upper: 0,
        features,
    };
    let mut recoveries = Vec::new();
    let (writes, zero_upper) = register_facts(insns);
    let plan = flags::analyze(insns, &writes, optimize, exit_live);
    if optimize {
        l.a.emit(a::str(X, FUEL, RUN, REMAINING));
    }
    // Taken edges which settle flags first, and their place in this unit.
    let mut taken_edges = Vec::new();
    let exhausted = l.a.label();
    let refund = l.a.label();
    let count = insns.len() as u32;
    if optimize {
        l.a.emit(a::cmp_imm(X, FUEL, count, false));
        l.a.b_cond(Cond::Lo, exhausted);
    } else {
        l.a.emit(a::subs_imm(X, FUEL, FUEL, count, false));
        l.a.b_cond(Cond::Lo, refund);
    }
    let guards = provable
        .then(|| {
            address::prove(
                &l,
                insns,
                &writes,
                optimize,
                reached.as_deref(),
                policy,
                &mut proof,
            )
        })
        .flatten();
    let mid_guards = if provable && !optimize {
        address::prove_mid(&l, insns, &writes, &plan, policy, &mut proof)
    } else {
        vec![None; insns.len()]
    };
    let entry_guarded_regs = (if proof.range.is_some() { 1u16 << 4 } else { 0 })
        | guards.as_ref().map_or(0, address::Guards::reg_mask);
    proof.check(&mut l);
    if let Some(guards) = guards {
        guards.emit(&mut l);
    }
    let written = writes.iter().fold(0, |all, w| all | w);
    let pairs =
        optimize.then(|| tier2::prepare(&mut l, insns, &mut proof, policy.checked, written));
    if insns.iter().any(super::fp::needs_control) {
        super::fp::preheader(&mut l.a, (!policy.checked).then_some(slow));
        l.fp_armed = !policy.checked;
        super::fp::hoist_bounds(&mut l, insns);
    }
    let head = l.a.label();
    l.a.bind(head);
    if optimize {
        l.a.emit(a::subs_imm(X, FUEL, FUEL, count, false));
        l.a.b_cond(Cond::Lo, refund);
    }
    let mut edges = Vec::new();
    let mut cold_exits = Vec::new();
    let mut literals = Vec::new();
    let mut resumes = Vec::new();
    let mut return_misses = Vec::new();
    let mut target_misses = Vec::new();
    let mut shadow_misses = Vec::new();
    let mut jmp_misses = Vec::new();
    let mut mid_stops: Vec<(Label, u64, &[flags::Owed], usize, u8)> = Vec::new();
    let mut stops: Vec<(_, _, _, &[flags::Owed], usize, bool)> = Vec::new();
    if l.a.refers(slow) {
        stops.push((slow, l.rip, abi::GUARD, &[], 0, false));
    }
    let labels: Vec<_> = insns.iter().map(|_| l.a.label()).collect();
    #[cfg(test)]
    let mut offsets = Vec::new();
    let mut skip = false;
    let mut parity_bit = false;
    for (n, i) in insns.iter().enumerate() {
        #[cfg(test)]
        offsets.push(l.a.offset() / 4);
        // A scalar floating comparison writes a canonical 0 or 1 to
        // the parity byte. Until the next writer or join, only bit 0
        // can contribute to its parity.
        if plan.joins[n] {
            parity_bit = false;
        }
        let before = n.checked_sub(1).map_or(0, |n| writes[n]);
        l.reuse.advance(before, n == 0 || plan.joins[n]);
        if skip {
            skip = false;
            continue;
        }
        l.a.bind(labels[n]);
        l.rip = i.ip();
        l.zero_upper = zero_upper[n].gpr;
        l.elide = proof.elide[n];
        l.stack_offset = proof.stack[n];
        if let Some(pairs) = &pairs {
            skip = pairs[n];
        }
        l.slow = l.a.label();
        let counted = if n == 0 { abi::COUNTED } else { 0 };
        let demand = &plan.ops[n];
        if let Some(reg) = mid_guards[n] {
            let mid_slow = l.a.label();
            let r_reg = abi::pinned(usize::from(reg));
            if window.is_some_and(|w| w.base == 0) && demand.condition.is_none() {
                l.a.emit(a::tst_imm(X, r_reg, l.above()));
                l.a.b_cond(Cond::Ne, mid_slow);
            } else {
                l.inside(r_reg, mid_slow);
            }
            mid_stops.push((mid_slow, i.ip(), &demand.before, n, reg));
        }
        let sites = l.sites.len();
        let accesses = l.accesses.len();
        let dynamic = matches!(i.mnemonic(), M::Call | M::Jmp) && i.op0_kind() != K::NearBranch64;
        if dynamic {
            l.elide = proof.operand_elide[n];
            l.stack_offset = None;
            l.source(i, 0, NEXT);
            if i.mnemonic() == M::Call {
                // Check canonical target before pushing the return address so
                // a non-canonical indirect call faults without touching RSP.
                l.a.emit_all(&[
                    a::sbfx(X, r(0), NEXT, 0, 48),
                    a::eor(X, r(0), NEXT, r(0), Lsl, 0),
                ]);
                l.a.cbz(X, true, r(0), l.slow);
            }
            l.elide = proof.elide[n];
            l.stack_offset = proof.stack[n];
        }
        l.want = demand.write;
        l.spare = demand.spare;
        l.keep = demand.keep;
        let fusion = plan.ops.get(n + 1).filter(|d| d.condition.is_some());
        let direct = demand.write == 0
            && matches!(
                i.mnemonic(),
                M::Add | M::Sub | M::Inc | M::Dec | M::And | M::Or | M::Xor | M::Cmp | M::Test
            )
            && i.op0_kind() == K::Register
            && (i.op1_kind() != K::Memory || !matches!(i.mnemonic(), M::Cmp | M::Test))
            && width(i) >= 32;
        match i.mnemonic() {
            _ if fusion.is_some() || direct => {
                let set = fusion.is_some_and(flags::Demand::needs_nzcv);
                let consumer_jcc = insns
                    .get(n + 1)
                    .is_some_and(|next| next.is_jcc_short_or_near());
                let discard_z = matches!(i.mnemonic(), M::Cmp | M::Test)
                    && (i.mnemonic() == M::Cmp || demand.keep.is_none())
                    && fusion.is_none_or(|f| {
                        !f.compare_needs_z(i.mnemonic(), n, width(i), demand.keep, consumer_jcc)
                    });
                let eq_only =
                    fusion.is_some_and(|f| matches!(f.condition, Some(Cond::Eq | Cond::Ne)));
                l.fast_alu(i, set, discard_z, eq_only);
            }
            _ if i.is_jcc_short_or_near() => {
                let to = insns
                    .iter()
                    .position(|j| j.ip() == i.near_branch_target())
                    .filter(|&ix| ix > n || optimize && ix == 0);
                let dest = if let Some(to) = to
                    && demand.taken == 0
                    && (optimize || to == n + 1)
                {
                    if to == 0 { head } else { labels[to] }
                } else {
                    let taken = l.a.label();
                    taken_edges.push((taken, n, to));
                    taken
                };
                if let Some((bit, nonzero)) = demand.bit_branch {
                    let reg = gpr(insns[n - 1].op0_register());
                    l.a.tbz(nonzero, abi::pinned(reg.index), u32::from(bit), dest);
                } else if demand.zero_branch {
                    let reg = gpr(insns[n - 1].op0_register());
                    l.a.cbz(
                        if reg.bits == 64 { X } else { W },
                        demand.condition == Some(Cond::Ne),
                        abi::pinned(reg.index),
                        dest,
                    );
                } else if let Some(condition) = demand.condition {
                    l.a.b_cond(condition, dest);
                } else if parity_bit && matches!(i.condition_code(), C::p | C::np) {
                    l.a.tbz(i.condition_code() == C::np, abi::FLAGS, abi::PARITY, dest);
                } else if let Some((bit, set)) = Lower::flag_bit(i.condition_code()) {
                    l.a.tbz(set, abi::FLAGS, bit, dest);
                } else {
                    let condition = l.condition(i.condition_code());
                    l.a.b_cond(condition, dest);
                }
                if demand.settle != 0 {
                    l.compute_branch(
                        &insns[n - 1],
                        demand.settle,
                        demand.needs_nzcv(),
                        demand.condition == Some(Cond::Ne),
                    );
                }
            }
            _ if let Some(cond) = demand.condition => {
                let dst = gpr(i.op0_register());
                let out = if demand.settle != 0 { r(5) } else { r(2) };
                if i.op_count() == 1 {
                    l.a.emit(a::cset(W, out, cond));
                    if demand.settle != 0 {
                        l.compute(&insns[n - 1], demand.settle, None, true);
                    }
                    l.write(dst, out);
                } else {
                    let x = abi::pinned(dst.index);
                    let y = abi::pinned(gpr(i.op1_register()).index);
                    if demand.settle != 0 {
                        let size = if dst.bits == 64 { X } else { W };
                        l.a.emit(a::csel(size, out, y, x, cond));
                        l.compute(&insns[n - 1], demand.settle, None, true);
                        l.write(dst, out);
                    } else if dst.bits == 16 {
                        l.a.emit(a::csel(W, r(2), y, x, cond));
                        l.write(dst, r(2));
                    } else {
                        l.a.emit(a::csel(if dst.bits == 32 { W } else { X }, x, y, x, cond));
                    }
                }
            }
            _ if skip => {
                let done = l.a.label();
                stops.push((done, i.next_ip(), 0, &plan.ops[n + 1].before, n + 1, false));
                tier2::pair(&mut l, i, &insns[n + 1], done);
            }
            M::Jmp if dynamic => {
                // An IBT hit guarantees NEXT is canonical; check only on miss.
                let miss = l.a.label();
                shadow::indirect(&mut l.a, miss);
                jmp_misses.push((miss, l.slow));
            }
            M::Jmp if optimize && i.near_branch_target() == insns[0].ip() => l.a.b(head),
            M::Push | M::Call | M::Pushf | M::Pushfq => {
                let bytes = if i.mnemonic() == M::Pushf { 2 } else { 8 };
                let call = i.mnemonic() == M::Call;
                let src = if call && i.next_ip() > u32::MAX as u64 {
                    // The stack store and the return check or unlinked edge need
                    // the same full-width return address.
                    let label = l.a.label();
                    l.a.ldr_literal(r(0), label);
                    literals.push((i.next_ip(), label));
                    r(0)
                } else if call {
                    imm(&mut l.a, r(0), i.next_ip());
                    r(0)
                } else if matches!(i.mnemonic(), M::Pushf | M::Pushfq) {
                    abi::publish_flags(&mut l.a, r(0));
                    l.a.emit(a::orr_imm(X, r(0), r(0), 2));
                    r(0)
                } else if i.op0_kind() == K::Register && gpr(i.op0_register()).bits == 64 {
                    abi::pinned(gpr(i.op0_register()).index)
                } else {
                    l.elide = proof.operand_elide[n];
                    l.stack_offset = None;
                    l.source(i, 0, r(0));
                    l.elide = proof.elide[n];
                    l.stack_offset = proof.stack[n];
                    r(0)
                };
                if !l.frame(src, bytes, true) {
                    l.a.emit(a::sub_imm(X, EA, RSP, bytes, false));
                    l.memory(src, bytes, true, l.elide);
                }
                if call && n + 1 < insns.len() {
                    resumes.push(i.next_ip());
                    if dynamic {
                        let miss = l.a.label();
                        let target = insns[n + 1].ip();
                        let label = l.a.label();
                        literals.push((target, label));
                        l.a.ldr_literal(r(0), label);
                        l.a.emit(a::cmp(X, NEXT, r(0), Lsl, 0));
                        l.a.b_cond(Cond::Ne, miss);
                        target_misses.push((miss, n));
                    }
                }
                l.a.emit(a::sub_imm(X, RSP, RSP, bytes, false));
                if call && n + 1 == insns.len() {
                    let continuation = l.a.label();
                    shadow::push(&mut l.a, continuation, i.next_ip());
                    if dynamic {
                        shadow::indirect(&mut l.a, exit);
                    } else {
                        edge(&mut l.a, &mut edges, i.near_branch_target(), true);
                    }
                    l.a.bind(continuation);
                }
            }
            M::Pop | M::Ret | M::Popf | M::Popfq => {
                let bytes = if i.mnemonic() == M::Popf { 2 } else { 8 };
                let direct_pop = i.mnemonic() == M::Pop
                    && i.op0_kind() == K::Register
                    && i.op0_register() != R::RSP
                    && gpr(i.op0_register()).bits == 64;
                let dst = if direct_pop {
                    abi::pinned(gpr(i.op0_register()).index)
                } else {
                    NEXT
                };
                if !l.frame(dst, bytes, false) {
                    l.place = Place::register(4);
                    l.memory(dst, bytes, false, l.elide);
                }
                if i.mnemonic() == M::Ret {
                    if let Some(resume) = resumes.pop() {
                        // The frame is balanced, but a store may have
                        // overwritten the pushed RIP.
                        if let Some(&(_, label)) = literals.iter().find(|&&(ip, _)| ip == resume) {
                            l.a.ldr_literal(r(0), label);
                        } else {
                            imm(&mut l.a, r(0), resume);
                        }
                        let miss = l.a.label();
                        l.a.emit(a::cmp(X, NEXT, r(0), Lsl, 0));
                        l.a.b_cond(Cond::Ne, miss);
                        return_misses.push((miss, l.slow, n));
                        l.a.emit(a::add_imm(X, RSP, RSP, 8, false));
                        if n + 1 == insns.len() {
                            edge(&mut l.a, &mut edges, resume, false);
                        }
                    } else {
                        let cleanup = i.immediate16();
                        let (miss, hit) = shadow::pop_hot(&mut l.a, cleanup);
                        shadow_misses.push((miss, hit, cleanup, l.slow));
                    }
                } else if matches!(i.mnemonic(), M::Popf | M::Popfq) {
                    let mask = adv_cpu_core::amd64::apply_popf(0, u64::MAX, bytes as usize);
                    imm(&mut l.a, r(0), mask);
                    l.a.emit_all(&[
                        a::bfxil(X, abi::FLAGS, abi::FLAGS, abi::LOW, 4),
                        a::bic(X, abi::FLAGS, abi::FLAGS, r(0), Lsl, 0),
                        a::and(X, r(0), NEXT, r(0), Lsl, 0),
                        a::orr(X, abi::FLAGS, abi::FLAGS, r(0), Lsl, 0),
                        a::orr_imm(X, abi::FLAGS, abi::FLAGS, 2),
                        a::add_imm(X, RSP, RSP, bytes, false),
                    ]);
                    abi::accept_flags(&mut l.a, r(0));
                } else if i.op0_kind() == K::Memory {
                    l.elide = proof.operand_elide[n];
                    l.stack_offset = None;
                    let mut post = *i;
                    if matches!(i.memory_base(), R::RSP | R::ESP) {
                        post.set_memory_displacement64(i.memory_displacement64().wrapping_add(8));
                    }
                    l.address(&post);
                    l.memory(NEXT, 8, true, false);
                    l.a.emit(a::add_imm(X, RSP, RSP, 8, false));
                } else {
                    l.a.emit(a::add_imm(X, RSP, RSP, 8, false));
                    if !direct_pop {
                        l.write(gpr(i.op0_register()), NEXT);
                    }
                }
            }
            M::Jmp => {
                let target = i.near_branch_target();
                let dest = insns
                    .iter()
                    .position(|j| j.ip() == target)
                    .filter(|&ix| ix > n);
                if !optimize {
                    refund_tail(&mut l.a, dest.map_or(count, |ix| ix as u32), n + 1);
                }
                if let Some(dest) = dest {
                    if dest != n + 1 {
                        l.a.b(labels[dest])
                    }
                } else if !demand.cold_after.is_empty() {
                    fast_edge(
                        &mut l.a,
                        &mut cold_exits,
                        target,
                        demand.cold_after.clone(),
                        None,
                    );
                } else {
                    edge(&mut l.a, &mut edges, target, false)
                }
            }
            _ if i.is_string_instruction() => l.string(i, exhausted),
            M::Xadd | M::Cmpxchg | M::Xchg if i.op0_kind() == K::Register => l.exchange(i),
            M::Xadd | M::Cmpxchg | M::Xchg => l.atomic(i),
            M::Bt | M::Bts | M::Btr | M::Btc => l.bit(i),
            M::Bsf | M::Bsr | M::Tzcnt | M::Lzcnt | M::Popcnt => l.scan(i),
            M::Clc | M::Stc | M::Cmc | M::Cld | M::Std | M::Lahf | M::Sahf => l.flag_control(i),
            M::Shld | M::Shrd => l.double_shift(i),
            M::Leave => {
                l.a.emit(a::mov(X, EA, abi::pinned(5)));
                l.memory(r(0), 8, false, false);
                l.a.emit_all(&[
                    a::add_imm(X, RSP, EA, 8, false),
                    a::mov(X, abi::pinned(5), r(0)),
                ]);
            }
            M::Cwde => l.a.emit(a::sbfx(W, abi::pinned(0), abi::pinned(0), 0, 16)),
            M::Cdqe => l.a.emit(a::sbfx(X, abi::pinned(0), abi::pinned(0), 0, 32)),
            M::Cbw | M::Cwd => {
                let (to, bits) = if i.mnemonic() == M::Cbw {
                    (R::AX, 8)
                } else {
                    (R::DX, 1)
                };
                l.a.emit(a::sbfx(
                    X,
                    r(0),
                    abi::pinned(0),
                    if to == R::DX { 15 } else { 0 },
                    bits,
                ));
                l.write(gpr(to), r(0));
            }
            M::Cmpxchg8b | M::Cmpxchg16b => l.compare_pair(i),
            M::Crc32 => l.crc(i),
            M::Bextr | M::Andn | M::Blsi | M::Blsmsk | M::Blsr => l.bmi(i),
            M::Rcl | M::Rcr | M::Shl | M::Shr | M::Sar | M::Rol | M::Ror => l.shift(i),
            M::Mul | M::Imul => l.multiply(i),
            M::Div | M::Idiv => l.divide(i),
            M::Cqo | M::Cdq => l.extend_dividend(i),
            M::Ldmxcsr | M::Stmxcsr => l.mxcsr(i),
            M::Pause => {
                let pause_exit = l.a.label();
                stops.push((pause_exit, i.next_ip(), 0, &demand.after, n + 1, true));
                l.pause(pause_exit);
            }
            _ if adv_cpu_core::amd64::SimdValue::decode(i).is_some() => {
                let exact = l.a.label();
                let discards = l.fp_discards.len();
                l.simd(i, exact, zero_upper[n]);
                if l.fp_discards.len() != discards || l.a.refers(exact) {
                    stops.push((
                        exact,
                        l.rip,
                        abi::SIMD_VALUE | counted,
                        &demand.before,
                        n + 1,
                        false,
                    ));
                }
            }
            _ if adv_cpu_core::amd64::LegacyValue::supports(i) => {
                let exact = l.a.label();
                stops.push((
                    exact,
                    l.rip,
                    abi::LEGACY | counted,
                    &demand.before,
                    n + 1,
                    false,
                ));
                l.a.b(exact);
            }
            _ => l.scalar(i),
        }
        if flags::may_stop(i)
            && (sites != l.sites.len()
                || accesses != l.accesses.len()
                || l.a.refers(l.slow)
                || (i.mnemonic() == M::Jmp && dynamic))
        {
            stops.push((
                l.slow,
                l.rip,
                abi::REPLAY | counted,
                &demand.before,
                n + 1,
                false,
            ));
        }
        if i.has_lock_prefix() || i.mnemonic() == M::Xchg && i.op0_kind() == K::Memory {
            l.accesses.last_mut().unwrap().locked = true;
        }
        for access in &mut l.accesses[accesses..] {
            if access.next.is_some() {
                access.owed.clone_from(&demand.after);
                access.completed = if optimize { insns.len() } else { n + 1 };
            }
        }
        if i.rflags_modified() & F::PF != 0 {
            parity_bit = matches!(
                i.mnemonic(),
                M::Comiss | M::Ucomiss | M::Comisd | M::Ucomisd
            );
        }
        recoveries.extend((sites..l.sites.len()).map(|_| l.slow));
    }
    #[cfg(test)]
    offsets.push(l.a.offset() / 4);
    let last = insns.last().unwrap();
    if matches!(last.mnemonic(), M::Popf | M::Popfq) {
        let debug = l.a.label();
        stops.push((debug, last.next_ip(), 0, &[], insns.len(), false));
        l.a.emit(a::tst_imm(X, abi::FLAGS, 1 << 8));
        l.a.b_cond(Cond::Ne, debug);
    }
    if last.mnemonic() == M::Ldmxcsr {
        imm(&mut l.a, NEXT, last.next_ip());
        l.a.b(exit);
    } else if !matches!(last.mnemonic(), M::Jmp | M::Ret) {
        l.settle(insns, &plan.end, None);
        if optimize {
            count_iterations(&mut l.a, count, counter);
        }
        if !plan.cold_end.is_empty() {
            fast_edge(
                &mut l.a,
                &mut cold_exits,
                last.next_ip(),
                plan.cold_end.clone(),
                None,
            );
        } else {
            edge(&mut l.a, &mut edges, last.next_ip(), false);
        }
    }
    // Keep taken conditional branch exits hot right beside the unit body so
    // taken hot->hot transitions never cross into the cold sub-arena.
    for (taken, n, to) in taken_edges {
        l.a.bind(taken);
        if let Some(to) = to {
            if plan.ops[n].taken != 0 {
                let demand = &plan.ops[n];
                l.spare = demand.spare;
                l.compute_branch(
                    &insns[n - 1],
                    demand.taken,
                    demand.needs_nzcv(),
                    demand.condition == Some(Cond::Eq),
                );
            }
            if !optimize {
                refund_tail(&mut l.a, to as u32, n + 1);
            }
            l.a.b(if to == 0 { head } else { labels[to] })
        } else {
            let demand = &plan.ops[n];
            let fused = demand.condition.is_some();
            let known_zero = demand.condition == Some(Cond::Eq);
            l.settle(
                insns,
                &demand.after,
                fused.then(|| (n - 1, demand.needs_nzcv(), known_zero)),
            );
            if optimize {
                count_iterations(&mut l.a, count, counter);
            } else {
                refund_tail(&mut l.a, count, n + 1);
            }
            let target = insns[n].near_branch_target();
            if !demand.cold_after.is_empty() {
                fast_edge(
                    &mut l.a,
                    &mut cold_exits,
                    target,
                    demand.cold_after.clone(),
                    (fused && demand.cold_after_fresh)
                        .then(|| (n - 1, demand.needs_nzcv(), known_zero)),
                );
            } else {
                edge(&mut l.a, &mut edges, target, false)
            }
        }
    }
    let hot_end = l.a.words().len();
    let mut ret_miss_b = None;
    for (miss, hit, cleanup, fault) in shadow_misses {
        if !optimize && cleanup == 0 && ret_miss_b.is_none() {
            l.a.bind(miss);
            l.a.adr(r(1), fault);
            ret_miss_b = Some(l.a.offset());
            l.a.emit(a::b(0));
        } else {
            shadow::pop_miss(&mut l.a, miss, hit, cleanup, exit, fault);
        }
    }
    for (miss, n) in target_misses {
        // The slot is written. Settle the caller's flags with its original
        // RSP before advancing it. The slot may alias the target operand.
        l.a.bind(miss);
        refund_tail(&mut l.a, count, n + 1);
        l.settle(insns, &plan.ops[n].before, None);
        l.a.emit(a::sub_imm(X, RSP, RSP, 8, false));
        let resume = insns[n].next_ip();
        let continuation = l.a.label();
        imm(&mut l.a, r(0), resume);
        shadow::push(&mut l.a, continuation, resume);
        shadow::indirect(&mut l.a, exit);
        l.a.bind(continuation);
        edge(&mut l.a, &mut edges, resume, false);
    }
    for (miss, fault) in jmp_misses {
        l.a.bind(miss);
        shadow::check_target(&mut l.a, fault);
        l.a.b(exit);
    }
    for (miss, fault, n) in return_misses {
        l.a.bind(miss);
        shadow::check_target(&mut l.a, fault);
        refund_tail(&mut l.a, count, n + 1);
        l.settle(insns, &plan.ops[n].before, None);
        l.a.emit(a::add_imm(X, RSP, RSP, 8, false));
        l.a.b(exit);
    }
    let mut links = vec![];
    for ce in cold_exits {
        l.a.bind(ce.label);
        let cold = l.a.offset();
        l.settle(insns, &ce.owed, ce.fresh);
        edge(&mut l.a, &mut edges, ce.target, false);
        links.push(Link {
            offset: ce.offset,
            cold,
            target: ce.target,
            call: false,
            fast_flags: true,
        });
    }
    // A failed reservation has not started a trace or iteration. REP
    // exhaustion after committed elements skips this refund.
    l.a.bind(refund);
    l.a.emit(a::add_imm(X, FUEL, FUEL, count, false));
    if optimize {
        l.settle(insns, &plan.ops[insns.len() - 1].after, None);
    }
    l.a.bind(exhausted);
    imm(&mut l.a, NEXT, insns[0].ip());
    l.a.b(exit);
    for e in edges {
        l.a.bind(e.label);
        let offset = e.offset;
        let cold = l.a.offset();
        if let Some(&(_, label)) = literals.iter().find(|&&(rip, _)| rip == e.target) {
            l.a.ldr_literal(NEXT, label);
        } else {
            imm(&mut l.a, NEXT, e.target);
        }
        l.a.b(exit);
        links.push(Link {
            offset,
            cold,
            target: e.target,
            call: e.call,
            fast_flags: false,
        });
    }
    let literals_start = l.a.offset();
    for (rip, label) in literals {
        l.a.bind(label);
        l.a.emit_all(&[rip as u32, (rip >> 32) as u32]);
    }
    let literals_end = l.a.offset();
    let cold_data = (literals_end > literals_start)
        .then_some((literals_start - hot_end * 4)..(literals_end - hot_end * 4));
    for (label, rip, owed, completed, reg) in mid_stops {
        l.a.bind(label);
        refund_tail(&mut l.a, count, completed);
        l.settle(insns, owed, None);
        imm(&mut l.a, r(1), insns[0].ip());
        l.a.emit(a::str(
            X,
            r(1),
            RUN,
            offset_of!(shadow::Runtime, guard_entry) as u32,
        ));
        imm(&mut l.a, NEXT, rip);
        imm(&mut l.a, r(0), abi::GUARD_MID | (u64::from(reg) << 8));
        l.a.b(end);
    }
    for (label, rip, replay, owed, completed, exact_refund) in stops {
        l.a.bind(label);
        if !optimize || exact_refund {
            refund_tail(&mut l.a, count, completed);
        }
        l.settle(insns, owed, None);
        imm(&mut l.a, NEXT, rip);
        if replay != 0 {
            imm(&mut l.a, r(0), replay);
            l.a.b(end)
        } else {
            l.a.b(exit)
        }
    }
    for (discard, exact) in std::mem::take(&mut l.fp_discards) {
        l.a.bind(discard);
        l.a.emit(a::msr_fpsr(r(5)));
        l.a.b(exact);
    }
    let memory_calls = l.cold_memory(insns, exit, !optimize);
    for (site, label) in l.sites.iter_mut().zip(recoveries) {
        site.resume = l.a.position(site.checked.unwrap_or(label))
    }
    l.a.bind(exit);
    imm(&mut l.a, r(0), 0);
    l.a.bind(end);
    let stubs = if optimize {
        count_iterations(&mut l.a, count, counter);
        super::fp::restore(&mut l.a);
        abi::leave(&mut l.a);
        None
    } else {
        let exit = l.a.offset();
        l.a.emit(a::b(0));
        Some(Stubs {
            guest,
            exit,
            memory_calls,
            ret_miss: ret_miss_b,
        })
    };
    // Long loops can put a checked store more than 32 KiB from its
    // continuation. Rebuild the offsets and recovery sites together.
    if l.a.widen_bit_tests() {
        return Err(l.a);
    }
    Ok(Unit {
        stubs,
        words: l.a.finish(),
        hot_end,
        cold_data,
        entry_guarded_regs,
        #[cfg(test)]
        offsets,
        entry,
        sites: l.sites,
        links,
    })
}
