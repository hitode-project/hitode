//! Pass one bounds the stack frame and propagates flag demand through joins.
//! Pass two places guards, guest operations, then cold edges and landing pads.
use super::{
    abi::{self, EA, FUEL, NEXT, RSP, RUN, imm, r},
    fault::Site,
    flags,
    lower::{Lower, Window},
    shadow, tier2,
};
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Cond,
        Shift::Lsl,
        Size::{W, X},
    },
    translate::front::amd64::{Instruction, K, M, R, gpr, gpr_facts, width},
};
use std::mem::offset_of;

pub(super) struct Link {
    pub offset: usize,
    /// The exit to the owner that serves until the edge is linked.
    pub cold: usize,
    pub veneer: usize,
    pub target: u64,
    pub call: bool,
}

pub(super) struct Unit {
    pub words: Vec<u32>,
    pub strip: Option<super::strip::Strip>,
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
    pub stack: Vec<Option<i64>>,
    range: Option<(i64, i64)>,
}

impl Proof {
    fn new(insns: &[Instruction], enabled: bool) -> Self {
        let mut proof = Self {
            elide: vec![false; insns.len()],
            stack: vec![None; insns.len()],
            range: None,
        };
        let mut delta = enabled.then_some(0i64);
        for (n, i) in insns.iter().enumerate() {
            let Some(sp) = delta else { break };
            let operand = match i.mnemonic() {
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
            if let Some((lo, width)) = operand {
                let hi = lo + width - 1;
                proof.range = Some(
                    proof
                        .range
                        .map_or((lo, hi), |(l, h)| (l.min(lo), h.max(hi))),
                );
                proof.elide[n] = true;
                proof.stack[n] = Some(lo);
            }
            delta = stack_delta(i, sp);
        }
        proof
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
        imm(&mut l.a, r(4), lo as u64);
        imm(&mut l.a, r(5), (hi - lo) as u64);
        l.a.emit_all(&[
            a::sub(X, r(4), RSP, r(4), Lsl, 0),
            a::cmp(X, r(4), r(5), Lsl, 0),
        ]);
        l.a.b_cond(Cond::Hi, l.slow);
        l.a.emit(a::and_imm(X, r(4), RSP, 7));
        l.a.cbz(X, true, r(4), l.slow);
        l.a.emit(a::add(X, abi::STACK, abi::BASE, RSP, Lsl, 0));
    }
}

struct Edge {
    offset: usize,
    label: Label,
    target: u64,
    call: bool,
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

pub(super) fn compile(
    insns: &[Instruction],
    window: Option<Window>,
    features: adv_cpu_core::HostFeatures,
    optimize: bool,
    counter: usize,
    checked: bool,
) -> Unit {
    compile_site(insns, window, features, optimize, counter, checked, None)
}

pub(super) fn compile_site(
    insns: &[Instruction],
    window: Option<Window>,
    features: adv_cpu_core::HostFeatures,
    optimize: bool,
    counter: usize,
    checked: bool,
    calls: Option<shadow::CallLoop>,
) -> Unit {
    let mut proof = Proof::new(
        insns,
        window.is_some() && !checked && tier2::balanced_joins(insns),
    );
    let mut a = Asm::new();
    let exit = a.label();
    let end = a.label();
    let indirect = a.label();
    let slow = a.label();
    abi::enter(&mut a, window.map_or(0, |w| w.base));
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
        dead_flags: false,
        zero_upper: 0,
        features,
    };
    let mut recoveries = Vec::new();
    if let Some(calls) = calls {
        let fallback = calls.emit(&mut l, &insns[0], exit);
        recoveries.resize(l.sites.len(), fallback);
    }
    let (written, zero_upper) = gpr_facts(insns);
    let mut demands = flags::analyze(insns, optimize);
    let deferred = if optimize {
        flags::deferred_prefix(insns, &mut demands)
    } else {
        0
    };
    let remaining = offset_of!(shadow::Runtime, remaining) as u32;
    if deferred != 0 {
        l.a.emit(a::str(X, FUEL, RUN, remaining));
    }
    let mut taken_flags = Vec::new();
    let latch = demands.last().unwrap();
    let lazy_latch = optimize
        && insns.last().unwrap().is_jcc_short_or_near()
        && latch.condition.is_some()
        && !latch.taken;
    let exhausted = l.a.label();
    let loop_stop = l.a.label();
    let count = insns.len() as u32;
    l.a.emit(a::cmp_imm(X, FUEL, count, false));
    l.a.b_cond(Cond::Lo, exhausted);
    proof.check(&mut l);
    let pairs = optimize.then(|| tier2::prepare(&mut l, insns, &mut proof, checked, written));
    if insns.iter().any(super::fp::needs_control) {
        super::fp::preheader(&mut l.a, (!checked).then_some(slow));
        l.fp_armed = !checked;
        super::fp::hoist_bounds(&mut l, insns);
    }
    let head = l.a.label();
    l.a.bind(head);
    if optimize {
        l.a.emit(a::subs_imm(X, FUEL, FUEL, count, false));
        l.a.b_cond(Cond::Lo, loop_stop);
    } else {
        l.a.emit(a::sub_imm(X, FUEL, FUEL, count, false));
        // One slot per guest entry, shared by linked arrivals and both tiers.
        // The owner freezes the table until all native code has returned.
        l.a.emit(a::ldr(
            X,
            r(4),
            abi::RUN,
            offset_of!(shadow::Runtime, counters) as u32,
        ));
        let offset = if counter < 4096 {
            counter as u32 * 4
        } else {
            imm(&mut l.a, r(5), counter as u64 * 4);
            l.a.emit(a::add(X, r(4), r(4), r(5), Lsl, 0));
            0
        };
        l.a.emit_all(&[
            a::ldr(W, r(5), r(4), offset),
            a::adds_imm(W, r(6), r(5), 1, false),
            a::csel(W, r(5), r(5), r(6), Cond::Hs),
            a::str(W, r(5), r(4), offset),
        ]);
    }
    let mut edges = Vec::new();
    let mut stops = vec![(slow, l.rip, abi::GUARD), (exhausted, l.rip, 0)];
    let labels: Vec<_> = insns.iter().map(|_| l.a.label()).collect();
    #[cfg(test)]
    let mut offsets = Vec::new();
    let mut skip = false;
    for (n, i) in insns.iter().enumerate() {
        #[cfg(test)]
        offsets.push(l.a.offset() / 4);
        if skip {
            skip = false;
            continue;
        }
        l.a.bind(labels[n]);
        l.rip = i.ip();
        l.zero_upper = zero_upper[n];
        l.elide = proof.elide[n];
        l.stack_offset = proof.stack[n];
        if let Some(pairs) = &pairs {
            skip = pairs[n];
        }
        l.slow = l.a.label();
        let counted = if n == 0 { abi::COUNTED } else { 0 };
        if i.op_kinds().any(|k| k == K::Memory)
            || i.is_string_instruction()
            || matches!(
                i.mnemonic(),
                M::Call
                    | M::Ret
                    | M::Push
                    | M::Pop
                    | M::Pushf
                    | M::Popf
                    | M::Pushfq
                    | M::Popfq
                    | M::Leave
                    | M::Div
                    | M::Idiv
                    | M::Jmp
            )
        {
            stops.push((l.slow, l.rip, abi::REPLAY | counted));
        }
        let sites = l.sites.len();
        let dynamic = matches!(i.mnemonic(), M::Call | M::Jmp) && i.op0_kind() != K::NearBranch64;
        if dynamic {
            l.elide = false;
            l.stack_offset = None;
            l.source(i, 0, NEXT);
            l.a.emit_all(&[
                a::sbfx(X, r(0), NEXT, 0, 48),
                a::eor(X, r(0), NEXT, r(0), Lsl, 0),
            ]);
            l.a.cbz(X, true, r(0), l.slow);
            l.elide = proof.elide[n];
            l.stack_offset = proof.stack[n];
        }
        let demand = demands[n];
        l.dead_flags = demand.dead;
        let fusion = demands.get(n + 1).filter(|d| d.condition.is_some());
        let direct = demand.dead
            && matches!(
                i.mnemonic(),
                M::Add | M::Sub | M::Inc | M::Dec | M::And | M::Or | M::Xor | M::Cmp | M::Test
            )
            && i.op0_kind() == K::Register
            && i.op1_kind() != K::Memory
            && width(i) >= 32;
        match i.mnemonic() {
            _ if fusion.is_some() || direct => l.fast_alu(
                i,
                fusion.is_some_and(|f| !f.zero_branch),
                fusion.is_some_and(|f| !f.zero_branch && (f.taken || f.fallthrough)),
            ),
            _ if i.is_jcc_short_or_near() && demand.condition.is_some() => {
                let to = insns
                    .iter()
                    .position(|j| j.ip() == i.near_branch_target() && j.ip() > i.ip())
                    .map(|ix| labels[ix])
                    .or_else(|| {
                        (optimize && i.near_branch_target() == insns[0].ip()).then_some(head)
                    });
                let dest = if let Some(to) = to
                    && !demand.taken
                {
                    to
                } else {
                    let cold = l.a.label();
                    taken_flags.push((cold, n, to));
                    cold
                };
                let condition = demand.condition.unwrap();
                if demand.zero_branch {
                    let reg = gpr(insns[n - 1].op0_register());
                    l.a.cbz(
                        if reg.bits == 64 { X } else { W },
                        condition == Cond::Ne,
                        abi::pinned(reg.index),
                        dest,
                    );
                } else {
                    l.a.b_cond(condition, dest);
                }
                if demand.fallthrough {
                    l.recover(insns, n, demands[n]);
                }
            }
            _ if let Some(cond) = demand.condition => {
                if i.op_count() == 1 {
                    l.a.emit(a::cset(W, r(2), cond));
                    l.write(gpr(i.op0_register()), r(2));
                } else {
                    let dst = gpr(i.op0_register());
                    let x = abi::pinned(dst.index);
                    let y = abi::pinned(gpr(i.op1_register()).index);
                    if dst.bits == 16 {
                        l.a.emit(a::csel(W, r(2), y, x, cond));
                        l.write(dst, r(2));
                    } else {
                        l.a.emit(a::csel(if dst.bits == 32 { W } else { X }, x, y, x, cond));
                    }
                }
                if demand.fallthrough {
                    l.recover(insns, n, demands[n]);
                }
            }
            _ if skip => {
                let done = l.a.label();
                stops.push((done, i.next_ip(), 0));
                tier2::pair(&mut l, i, &insns[n + 1], done);
            }
            M::Jmp if dynamic => l.a.b(indirect),
            M::Jmp if optimize && i.near_branch_target() == insns[0].ip() => l.a.b(head),
            _ if optimize
                && i.is_jcc_short_or_near()
                && i.near_branch_target() == insns[0].ip() =>
            {
                let c = l.condition(i.condition_code());
                l.a.b_cond(c, head)
            }
            M::Push | M::Call | M::Pushf | M::Pushfq => {
                let bytes = if i.mnemonic() == M::Pushf { 2 } else { 8 };
                let call = i.mnemonic() == M::Call;
                if call {
                    imm(&mut l.a, r(0), i.next_ip())
                } else if matches!(i.mnemonic(), M::Pushf | M::Pushfq) {
                    l.a.emit(a::orr_imm(X, r(0), abi::FLAGS, 2));
                } else {
                    l.elide = false;
                    l.stack_offset = None;
                    l.source(i, 0, r(0));
                    l.elide = proof.elide[n];
                    l.stack_offset = proof.stack[n];
                }
                if !l.frame(r(0), bytes, true) {
                    l.a.emit(a::sub_imm(X, EA, RSP, bytes, false));
                    l.memory(r(0), bytes, true, l.elide);
                }
                l.a.emit(a::sub_imm(X, RSP, RSP, bytes, false));
                if call {
                    let continuation = l.a.label();
                    shadow::push(&mut l.a, continuation);
                    if dynamic {
                        l.a.b(indirect)
                    } else {
                        edge(&mut l.a, &mut edges, i.near_branch_target(), true);
                    }
                    l.a.bind(continuation);
                }
            }
            M::Pop | M::Ret | M::Popf | M::Popfq => {
                let bytes = if i.mnemonic() == M::Popf { 2 } else { 8 };
                if !l.frame(NEXT, bytes, false) {
                    l.a.emit(a::mov(X, EA, RSP));
                    l.memory(NEXT, bytes, false, l.elide);
                }
                if i.mnemonic() == M::Ret {
                    l.a.emit_all(&[
                        a::sbfx(X, r(0), NEXT, 0, 48),
                        a::eor(X, r(0), NEXT, r(0), Lsl, 0),
                    ]);
                    l.a.cbz(X, true, r(0), l.slow);
                    l.a.emit(a::mov(X, r(1), RSP));
                    imm(&mut l.a, r(0), 8 + i.immediate16() as u64);
                    l.a.emit(a::add(X, RSP, RSP, r(0), Lsl, 0));
                    shadow::pop(&mut l.a, indirect);
                } else if matches!(i.mnemonic(), M::Popf | M::Popfq) {
                    let mask = adv_cpu_core::amd64::apply_popf(0, u64::MAX, bytes as usize);
                    imm(&mut l.a, r(0), mask);
                    l.a.emit_all(&[
                        a::bic(X, abi::FLAGS, abi::FLAGS, r(0), Lsl, 0),
                        a::and(X, r(0), NEXT, r(0), Lsl, 0),
                        a::orr(X, abi::FLAGS, abi::FLAGS, r(0), Lsl, 0),
                        a::orr_imm(X, abi::FLAGS, abi::FLAGS, 2),
                        a::add_imm(X, RSP, RSP, bytes, false),
                    ]);
                } else if i.op0_kind() == K::Memory {
                    l.elide = false;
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
                    l.write(gpr(i.op0_register()), NEXT);
                }
            }
            M::Jmp => {
                if let Some(dest) = insns
                    .iter()
                    .position(|j| j.ip() == i.near_branch_target() && j.ip() > i.ip())
                {
                    l.a.b(labels[dest])
                } else {
                    edge(&mut l.a, &mut edges, i.near_branch_target(), false)
                }
            }
            _ if i.is_jcc_short_or_near() => {
                let next = l.a.label();
                let c = l.condition(i.condition_code());
                if let Some(dest) = insns
                    .iter()
                    .position(|j| j.ip() == i.near_branch_target() && j.ip() > i.ip())
                {
                    l.a.b_cond(c, labels[dest])
                } else {
                    l.a.b_cond(c.invert(), next);
                    edge(&mut l.a, &mut edges, i.near_branch_target(), false);
                    l.a.bind(next)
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
            M::Cbw | M::Cwde | M::Cdqe | M::Cwd => {
                let (to, bits) = match i.mnemonic() {
                    M::Cbw => (R::AX, 8),
                    M::Cwde => (R::EAX, 16),
                    M::Cdqe => (R::RAX, 32),
                    _ => (R::DX, 1),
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
            _ if adv_cpu_core::amd64::SimdValue::decode(i).is_some() => {
                let exact = l.a.label();
                stops.push((exact, l.rip, abi::SIMD_VALUE | counted));
                l.simd(i, exact);
            }
            _ if adv_cpu_core::amd64::LegacyValue::supports(i) => {
                let exact = l.a.label();
                stops.push((exact, l.rip, abi::LEGACY | counted));
                l.a.b(exact);
            }
            _ => l.scalar(i),
        }
        if i.has_lock_prefix() || i.mnemonic() == M::Xchg && i.op0_kind() == K::Memory {
            l.accesses.last_mut().unwrap().locked = true;
        }
        recoveries.extend((sites..l.sites.len()).map(|_| l.slow));
    }
    #[cfg(test)]
    offsets.push(l.a.offset() / 4);
    let last = insns.last().unwrap();
    if matches!(last.mnemonic(), M::Popf | M::Popfq) {
        let debug = l.a.label();
        stops.push((debug, last.next_ip(), 0));
        l.a.tbz(true, abi::FLAGS, 8, debug);
    }
    if last.mnemonic() == M::Ldmxcsr {
        imm(&mut l.a, NEXT, last.next_ip());
        l.a.b(exit);
    } else if !matches!(last.mnemonic(), M::Jmp | M::Ret) {
        edge(&mut l.a, &mut edges, last.next_ip(), false);
    }
    for (cold, n, to) in taken_flags {
        l.a.bind(cold);
        if demands[n].taken {
            l.recover(insns, n, demands[n]);
        }
        if let Some(to) = to {
            l.a.b(to)
        } else {
            edge(&mut l.a, &mut edges, insns[n].near_branch_target(), false)
        }
    }
    if optimize {
        l.a.bind(loop_stop);
        // Refund the iteration that could not start.
        l.a.emit(a::add_imm(X, FUEL, FUEL, count, false));
        if lazy_latch {
            l.recover(insns, insns.len() - 1, *latch);
        }
        l.a.b(exhausted);
    }
    let mut links = vec![];
    for e in edges {
        l.a.bind(e.label);
        let offset = e.offset;
        let cold = l.a.offset();
        imm(&mut l.a, NEXT, e.target);
        l.a.b(exit);
        let veneer = l.a.offset();
        l.a.emit_all(&[a::NOP; 3]);
        links.push(Link {
            offset,
            cold,
            veneer,
            target: e.target,
            call: e.call,
        });
    }
    for (label, rip, replay) in stops {
        l.a.bind(label);
        if replay & (abi::REPLAY | abi::SIMD_VALUE) != 0
            && insns[..deferred].iter().any(|i| i.ip() == rip)
        {
            let first = l.a.label();
            l.a.emit_all(&[
                a::ldr(X, r(3), RUN, remaining),
                a::add_imm(X, r(4), FUEL, count, false),
                a::cmp(X, r(3), r(4), Lsl, 0),
            ]);
            l.a.b_cond(Cond::Eq, first);
            l.recover(insns, insns.len() - 1, *latch);
            l.a.bind(first);
        }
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
    l.cold_memory(exit);
    for (site, label) in l.sites.iter_mut().zip(recoveries) {
        site.resume = l.a.position(site.checked.unwrap_or(label))
    }
    if insns.iter().any(|i| {
        matches!(i.mnemonic(), M::Ret | M::Call | M::Jmp) && i.op0_kind() != K::NearBranch64
    }) {
        l.a.bind(indirect);
        shadow::indirect(&mut l.a, exit);
    }
    l.a.bind(exit);
    imm(&mut l.a, r(0), 0);
    l.a.bind(end);
    l.a.emit(a::str(
        X,
        FUEL,
        RUN,
        offset_of!(shadow::Runtime, remaining) as u32,
    ));
    super::fp::restore(&mut l.a);
    abi::leave(&mut l.a);
    let strip = if optimize {
        super::strip::Strip::compile(&mut l, insns)
    } else {
        None
    };
    Unit {
        strip,
        words: l.a.finish(),
        #[cfg(test)]
        offsets,
        entry,
        sites: l.sites,
        links,
    }
}
