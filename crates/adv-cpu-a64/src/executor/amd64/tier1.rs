//! Pass one decodes the linear path and bounds stack and segment accesses.
//! Pass two places guards, guest operations, then cold edges and landing pads.
use super::{
    abi::{self, EA, FUEL, RSP, STATE, imm, r},
    fault::Site,
    lower::Lower,
    shadow, tier2,
};
use crate::{
    asm::{Asm, Label},
    encode::{
        self as a, Cond,
        Shift::Lsl,
        Size::{W, X},
    },
    translate::front::amd64::{Instruction, K, M, R, addr32, gpr},
};
use adv_cpu_core::amd64::{Amd64State, NativeAperture};
use std::mem::offset_of;

pub(super) struct Link {
    pub offset: usize,
    pub veneer: usize,
    pub target: u64,
    pub call: bool,
}

pub(super) struct Unit {
    pub words: Vec<u32>,
    pub entry: usize,
    pub sites: Vec<Site>,
    pub links: Vec<Link>,
}

pub(super) fn stack_delta(i: &Instruction, delta: i64) -> Option<i64> {
    let change = match i.mnemonic() {
        M::Call | M::Push => -8,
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

#[derive(Default)]
struct Interval(Option<(i64, i64)>);
impl Interval {
    fn include(&mut self, lo: i64, hi: i64) {
        self.0 = Some(self.0.map_or((lo, hi), |(l, h)| (l.min(lo), h.max(hi))));
    }
}

pub(super) struct Proof {
    pub elide: Vec<bool>,
    intervals: [Interval; 3],
}

impl Proof {
    pub fn new(insns: &[Instruction], window: Option<&NativeAperture>) -> Self {
        let mut proof = Self {
            elide: vec![false; insns.len()],
            intervals: Default::default(),
        };
        let mut stack = Some(0i64);
        for (n, i) in insns.iter().enumerate() {
            let disp = i.memory_displacement64() as i64;
            let bytes = i.memory_size().size() as i64;
            let implicit = matches!(i.mnemonic(), M::Push | M::Pop | M::Call | M::Ret);
            let memory = i.mnemonic() != M::Lea && i.op_kinds().any(|k| k == K::Memory);
            if implicit && let Some(sp) = stack {
                let at = sp
                    - if matches!(i.mnemonic(), M::Call | M::Push) {
                        8
                    } else {
                        0
                    };
                proof.intervals[0].include(at, at + 7);
                proof.elide[n] = true;
            } else if memory && bytes > 0 {
                if matches!(i.memory_segment(), R::FS | R::GS) {
                    let interval =
                        &mut proof.intervals[if i.memory_segment() == R::FS { 1 } else { 2 }];
                    if addr32(i) && window.is_some_and(|w| w.width() >= 1 << 32) {
                        interval.include(0, i64::from(u32::MAX) + bytes - 1);
                        proof.elide[n] = true;
                    } else if i.memory_base() == R::None
                        && i.memory_index() == R::None
                        && let Some(last) = disp.checked_add(bytes - 1)
                    {
                        interval.include(disp, last);
                        proof.elide[n] = true;
                    }
                } else if i.memory_base() == R::RSP
                    && i.memory_index() == R::None
                    && let Some(sp) = stack
                {
                    proof.intervals[0].include(sp + disp, sp + disp + bytes - 1);
                    proof.elide[n] = true;
                }
            }
            stack = stack.and_then(|sp| stack_delta(i, sp));
        }
        proof
    }

    fn check(&self, l: &mut Lower<'_>) {
        let Some(w) = l.window else { return };
        for (index, interval) in self.intervals.iter().enumerate() {
            let Some((min, max)) = interval.0 else {
                continue;
            };
            // Solve G <= base+min and base+max < G+W+guard without
            // unsigned wrapping, including negative FS/GS displacements.
            let start = w.guest_base().0 as i128;
            let end = (start + w.guard_offsets().end as i128 - 1).min(u64::MAX as i128);
            let lo = (start - min as i128).max(0);
            let hi = (end - max as i128).min(u64::MAX as i128);
            if lo > hi {
                l.a.b(l.slow);
                continue;
            }
            let base = if index == 0 {
                RSP
            } else {
                let field = if index == 1 {
                    offset_of!(Amd64State, fs_base)
                } else {
                    offset_of!(Amd64State, gs_base)
                };
                l.a.emit(a::ldr(X, r(3), STATE, field as u32));
                r(3)
            };
            imm(&mut l.a, r(4), lo as u64);
            imm(&mut l.a, r(5), (hi - lo) as u64);
            l.a.emit_all(&[
                a::sub(X, r(4), base, r(4), Lsl, 0),
                a::cmp(X, r(4), r(5), Lsl, 0),
            ]);
            l.a.b_cond(Cond::Hi, l.slow);
        }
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
    window: Option<&NativeAperture>,
    features: adv_cpu_core::HostFeatures,
    optimize: bool,
    counter: usize,
) -> Unit {
    let mut proof = Proof::new(insns, window);
    let mut a = Asm::new();
    let exit = a.label();
    let end = a.label();
    let slow = a.label();
    abi::enter(&mut a, window.map_or(0, |w| w.guest_base().0));
    let entry = a.offset();
    let mut l = Lower {
        a,
        window,
        sites: vec![],
        slow,
        rip: insns[0].ip(),
        elide: false,
        fp_armed: false,
        stack_offset: None,
        dead_flags: false,
        features,
    };
    let exhausted = l.a.label();
    l.a.cbz(X, false, FUEL, exhausted);
    proof.check(&mut l);
    let steps = optimize.then(|| tier2::prepare(&mut l, insns, &mut proof));
    let head = l.a.label();
    l.a.bind(head);
    if optimize {
        let count = insns.len() as u32;
        l.a.emit(a::cmp_imm(X, FUEL, count, false));
        l.a.b_cond(Cond::Lo, exhausted);
        l.a.emit(a::sub_imm(X, FUEL, FUEL, count, false));
    }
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
    let mut edges = Vec::new();
    let mut stops = vec![(slow, l.rip, abi::REPLAY), (exhausted, l.rip, 0)];
    let mut recoveries = Vec::new();
    let mut skip = false;
    for (n, i) in insns.iter().enumerate() {
        if skip {
            skip = false;
            continue;
        }
        l.rip = i.ip();
        l.elide = proof.elide[n];
        if let Some(steps) = &steps {
            l.stack_offset = steps[n].stack_offset;
            l.dead_flags = steps[n].dead_flags;
            skip = steps[n].pair;
        } else {
            if n != 0 {
                let stop = l.a.label();
                stops.push((stop, l.rip, 0));
                l.a.cbz(X, false, FUEL, stop);
            }
            l.a.emit(a::sub_imm(X, FUEL, FUEL, 1, false));
        }
        l.slow = l.a.label();
        let counted = if n == 0 { abi::COUNTED } else { 0 };
        stops.push((l.slow, l.rip, abi::REPLAY | counted));
        let sites = l.sites.len();
        match i.mnemonic() {
            _ if skip => tier2::pair(&mut l, i, &insns[n + 1]),
            M::Jmp if optimize => l.a.b(head),
            _ if optimize && i.is_jcc_short_or_near() => {
                let c = l.condition(i.condition_code());
                l.a.b_cond(c, head)
            }
            M::Push | M::Call => {
                let call = i.mnemonic() == M::Call;
                if call {
                    imm(&mut l.a, r(0), i.next_ip())
                } else {
                    l.source(i, 0, r(0))
                }
                l.a.emit(a::sub_imm(X, EA, RSP, 8, false));
                l.memory(r(0), 8, true, l.elide);
                l.a.emit(a::mov(X, RSP, EA));
                if call {
                    let continuation = l.a.label();
                    shadow::push(&mut l.a, continuation);
                    edge(&mut l.a, &mut edges, i.near_branch_target(), true);
                    l.a.bind(continuation);
                }
            }
            M::Pop | M::Ret => {
                l.a.emit(a::mov(X, EA, RSP));
                l.memory(r(8), 8, false, l.elide);
                if i.mnemonic() == M::Ret {
                    l.a.emit_all(&[
                        a::sbfx(X, r(0), r(8), 0, 48),
                        a::eor(X, r(0), r(8), r(0), Lsl, 0),
                    ]);
                    l.a.cbz(X, true, r(0), l.slow);
                    l.a.emit(a::mov(X, r(1), RSP));
                    imm(&mut l.a, r(0), 8 + i.immediate16() as u64);
                    l.a.emit(a::add(X, RSP, RSP, r(0), Lsl, 0));
                    shadow::pop(&mut l.a, exit);
                } else {
                    l.a.emit(a::add_imm(X, RSP, RSP, 8, false));
                    l.write(gpr(i.op0_register()), r(8));
                }
            }
            M::Jmp => edge(&mut l.a, &mut edges, i.near_branch_target(), false),
            _ if i.is_jcc_short_or_near() => {
                let next = l.a.label();
                let c = l.condition(i.condition_code());
                l.a.b_cond(c.invert(), next);
                edge(&mut l.a, &mut edges, i.near_branch_target(), false);
                l.a.bind(next)
            }
            M::Xadd | M::Cmpxchg | M::Xchg => l.atomic(i),
            M::Cmpxchg16b => l.compare_pair(i),
            M::Shl | M::Shr | M::Sar | M::Rol | M::Ror => l.shift(i),
            M::Mul | M::Imul => l.multiply(i),
            M::Div | M::Idiv => l.divide(i),
            M::Cqo | M::Cdq => l.extend_dividend(i),
            _ if adv_cpu_core::amd64::SimdValue::decode(i).is_some() => {
                let exact = l.a.label();
                stops.push((exact, l.rip, abi::SIMD_VALUE | counted));
                l.simd(i, exact);
            }
            _ => l.scalar(i),
        }
        recoveries.extend((sites..l.sites.len()).map(|_| l.slow));
    }
    let last = insns.last().unwrap();
    if !matches!(last.mnemonic(), M::Jmp | M::Ret) {
        edge(&mut l.a, &mut edges, last.next_ip(), false);
    }
    let mut links = vec![];
    for e in edges {
        l.a.bind(e.label);
        let offset = e.offset;
        imm(&mut l.a, r(8), e.target);
        l.a.b(exit);
        let veneer = l.a.offset();
        l.a.emit_all(&[a::NOP; 3]);
        links.push(Link {
            offset,
            veneer,
            target: e.target,
            call: e.call,
        });
    }
    for (label, rip, replay) in stops {
        l.a.bind(label);
        imm(&mut l.a, r(8), rip);
        if replay != 0 {
            imm(&mut l.a, r(0), replay);
            l.a.b(end)
        } else {
            l.a.b(exit)
        }
    }
    for (site, label) in l.sites.iter_mut().zip(recoveries) {
        site.resume = l.a.position(label)
    }
    l.a.bind(exit);
    imm(&mut l.a, r(0), 0);
    l.a.bind(end);
    super::fp::restore(&mut l.a);
    abi::leave(&mut l.a);
    Unit {
        words: l.a.finish(),
        entry,
        sites: l.sites,
        links,
    }
}
