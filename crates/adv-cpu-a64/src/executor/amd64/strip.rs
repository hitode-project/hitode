//! A counted loop can enter a second body under a frozen, private page
//! lease. Only the owner constructs a lease. No per-access recovery is
//! needed inside it and every exit unbiases the live address registers.
use super::{
    abi::{self, BASE, EA, FLAGS, FUEL, NEXT, PTR, imm, pinned, r, xmm},
    fp,
    lower::Lower,
    shadow::Runtime,
};
use crate::{
    encode::{
        self as a, Cond,
        Shift::Lsl,
        Size::{W, X},
        VMem,
    },
    translate::{
        front::amd64::{Instruction, K, M, R, gpr, width},
        lower::fp_state,
    },
};
use adv_cpu_core::{
    HostFeatures as H,
    amd64::{Access, Amd64State, GuestVa, SparseMemory},
};

struct Stream {
    reg: usize,
    bytes: u64,
    step: u64,
    read: bool,
    write: bool,
}

/// Why a strip did not run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// The registers do not suit it.
    State,
    /// Some byte of the slice may not be lent.
    Lease,
}

pub(super) struct Strip {
    pub offset: usize,
    streams: Vec<Stream>,
    counter: usize,
    narrow: bool,
    packed_fp: bool,
    pub count: u64,
}

impl Strip {
    pub fn compile(l: &mut Lower<'_>, insns: &[Instruction]) -> Option<Self> {
        let w = l.window?;
        let (jump, before) = insns.split_last()?;
        let (dec, body) = before.split_last()?;
        if jump.mnemonic() != M::Jne
            || dec.mnemonic() != M::Dec
            || !dec.op0_register().is_gpr()
            || width(dec) < 32
        {
            return None;
        }
        let counter = gpr(dec.op0_register()).index;
        let mut streams: Vec<Stream> = vec![];
        let mut end = body.len();
        // Pointer increments form a common tail. They cannot be skipped,
        // and a pointer must never also be observed as an integer.
        while let Some(i) = body[..end].last() {
            if i.mnemonic() != M::Add
                || !i.op0_register().is_gpr64()
                || !matches!(i.op1_kind(), K::Immediate8to64 | K::Immediate32to64)
            {
                break;
            }
            let reg = gpr(i.op0_register()).index;
            let step = i.immediate(1);
            if counter == reg || streams.iter().any(|s| s.reg == reg) || !(1..4096).contains(&step)
            {
                return None;
            }
            streams.push(Stream {
                reg,
                bytes: 0,
                step,
                read: false,
                write: false,
            });
            end -= 1;
        }
        let mut side_exits = false;
        let mut reads_counter = false;
        let mut arithmetic = false;
        let mut packed_fp = false;

        for (n, i) in body[..end].iter().enumerate() {
            let op = i.mnemonic();
            let mem = i.op_kinds().any(|k| k == K::Memory);
            let store = i.op0_kind() == K::Memory;
            let rmw = matches!(op, M::Xadd | M::Inc | M::Dec) && store;
            if mem {
                if !i.memory_base().is_gpr64()
                    || i.memory_index() != R::None
                    || i.memory_displacement64() != 0
                    || matches!(i.memory_segment(), R::FS | R::GS)
                {
                    return None;
                }
                let reg = gpr(i.memory_base()).index;
                let bytes = i.memory_size().size() as u64;
                if rmw && body.len() == 1 && reg != counter {
                    streams.push(Stream {
                        reg,
                        bytes,
                        step: 0,
                        read: true,
                        write: true,
                    });
                }
                let s = streams.iter_mut().find(|s| s.reg == reg)?;
                if !matches!(bytes, 4 | 8 | 16) || !s.step.is_multiple_of(bytes) {
                    return None;
                }
                s.read |= !store;
                s.write |= store;
                s.bytes = s.bytes.max(bytes);
            }
            for k in 0..i.op_count() {
                let operand = i.op_register(k);
                if i.op_kind(k) == K::Register && operand.is_gpr() {
                    let reg = gpr(operand).index;
                    reads_counter |= reg == counter;
                    if streams.iter().any(|s| s.reg == reg)
                        || reg == counter && (k == 0 && op != M::Test || op == M::Xadd)
                    {
                        return None;
                    }
                }
            }
            match op {
                M::Nop => {}
                M::Mov
                    if mem
                        && matches!(width(i), 32 | 64)
                        && (i.op1_kind() == K::Register || !store) => {}
                M::Movq if mem && (i.op0_register().is_xmm() || i.op1_register().is_xmm()) => {}
                M::Movups | M::Movupd | M::Movdqu if mem => {}
                M::Xadd | M::Inc | M::Dec
                    if rmw && body.len() == 1 && matches!(width(i), 32 | 64) => {}
                M::Imul if !mem && i.op_count() == 3 && width(i) >= 32 => arithmetic = true,
                M::Add if !store && mem && width(i) >= 32 => arithmetic = true,
                M::Test if !mem && width(i) >= 32 && body.get(n + 1)?.is_jcc_short_or_near() => {}
                M::Je | M::Jne | M::Js | M::Jns if n != 0 && body[n - 1].mnemonic() == M::Test => {
                    let to = i.near_branch_target();
                    if let Some(ix) = insns.iter().position(|j| j.ip() == to) {
                        if ix <= n || ix > end || insns[ix].is_jcc_short_or_near() {
                            return None;
                        }
                    } else {
                        side_exits = true;
                    }
                }
                _ if !mem && l.features.contains(H::AFP) && fp::binary(op).is_some() => {
                    packed_fp = true;
                }
                M::Punpcklbw
                | M::Punpckhbw
                | M::Paddw
                | M::Psubw
                | M::Pmullw
                | M::Packuswb
                | M::Pavgb
                | M::Pand
                | M::Por
                | M::Pxor
                | M::Psllw
                | M::Psrlw
                    if !mem && i.op0_register().is_xmm() => {}
                _ => return None,
            }
        }
        if streams.is_empty() || streams.iter().any(|s| s.bytes == 0) || side_exits && arithmetic {
            return None;
        }
        let plan = Self {
            offset: l.a.offset(),
            streams,
            counter,
            narrow: width(dec) == 32,
            packed_fp,
            count: insns.len() as u64,
        };
        abi::enter(&mut l.a, w.base);
        plan.emit(l, insns, end, side_exits, reads_counter);
        Some(plan)
    }

    fn emit(
        &self,
        l: &mut Lower<'_>,
        insns: &[Instruction],
        end: usize,
        side_exits: bool,
        reads_counter: bool,
    ) {
        let body = &insns[..insns.len() - 2];
        let dec = &insns[insns.len() - 2];
        let jump = insns.last().unwrap();
        let size = if self.narrow { W } else { X };
        let ctr = pinned(self.counter);
        // Both the owner and split admission require masked exceptions.
        // Register-only AFP arithmetic therefore has no value exit.
        if self.packed_fp {
            fp::preheader(&mut l.a, None);
            l.fp_armed = true;
        }
        imm(&mut l.a, r(0), self.count);
        l.a.emit(a::udiv(X, FUEL, FUEL, r(0)));
        if reads_counter || side_exits {
            l.a.emit(a::sub(size, FUEL, ctr, FUEL, Lsl, 0));
        }
        if side_exits {
            l.a.emit(a::mov(size, EA, ctr));
        } else if !reads_counter {
            l.a.emit(a::mov(X, EA, FUEL));
        }
        for s in &self.streams {
            let x = pinned(s.reg);
            l.a.emit(a::add(X, x, x, BASE, Lsl, 0));
        }
        let labels: Vec<_> = (0..=end).map(|_| l.a.label()).collect();
        let mut cold = vec![];
        for (n, i) in body[..end].iter().enumerate() {
            l.a.bind(labels[n]);
            let store = i.op0_kind() == K::Memory;
            let base = || pinned(gpr(i.memory_base()).index);
            let src = || pinned(gpr(i.op1_register()).index);
            let dst = || pinned(gpr(i.op0_register()).index);
            let sz = if width(i) == 64 { X } else { W };
            match i.mnemonic() {
                M::Nop | M::Test => {}
                M::Je | M::Jne | M::Js | M::Jns => {
                    let test = &body[n - 1];
                    let target = i.near_branch_target();
                    let dest = if let Some(ix) = insns.iter().position(|j| j.ip() == target) {
                        if insns[n + 1..ix].iter().all(|i| i.mnemonic() == M::Nop) {
                            continue;
                        }
                        labels[ix]
                    } else {
                        let label = l.a.label();
                        cold.push((label, test, target));
                        label
                    };
                    if test.op0_register() == test.op1_register()
                        && matches!(i.mnemonic(), M::Je | M::Jne)
                    {
                        l.a.cbz(
                            if width(test) == 64 { X } else { W },
                            i.mnemonic() == M::Jne,
                            pinned(gpr(test.op0_register()).index),
                            dest,
                        );
                    } else {
                        l.fast_alu(test, true);
                        l.a.b_cond(
                            match i.mnemonic() {
                                M::Je => Cond::Eq,
                                M::Jne => Cond::Ne,
                                M::Js => Cond::Mi,
                                _ => Cond::Pl,
                            },
                            dest,
                        );
                    }
                }
                M::Mov => l.a.emit(if store {
                    a::str(sz, src(), base(), 0)
                } else {
                    a::ldr(sz, dst(), base(), 0)
                }),
                M::Movq | M::Movups | M::Movupd | M::Movdqu => {
                    let access = if store { a::vstr } else { a::vldr };
                    let v = xmm(i.op_register(u32::from(store)).number());
                    let width = if i.mnemonic() == M::Movq {
                        VMem::D
                    } else {
                        VMem::Q
                    };
                    l.a.emit(access(width, v, base(), 0));
                }
                M::Add => l.a.emit_all(&[
                    a::ldr(sz, r(0), base(), 0),
                    a::add(sz, dst(), dst(), r(0), Lsl, 0),
                ]),
                M::Imul => {
                    let k = i.immediate(2);
                    if k > 1 && (k - 1).is_power_of_two() && (k - 1).trailing_zeros() < width(i) {
                        l.a.emit(a::add(
                            sz,
                            dst(),
                            src(),
                            src(),
                            Lsl,
                            (k - 1).trailing_zeros(),
                        ));
                    } else {
                        imm(&mut l.a, r(0), k);
                        l.a.emit(a::mul(sz, dst(), src(), r(0)));
                    }
                }
                M::Xadd | M::Inc | M::Dec => {
                    l.a.emit(a::ldr(sz, r(0), base(), 0));
                    l.a.emit(match i.mnemonic() {
                        M::Xadd => a::add(sz, PTR, r(0), src(), Lsl, 0),
                        M::Inc => a::add_imm(sz, PTR, r(0), 1, false),
                        _ => a::sub_imm(sz, PTR, r(0), 1, false),
                    });
                    l.a.emit(a::str(sz, PTR, base(), 0));
                    if i.mnemonic() == M::Xadd {
                        l.a.emit(a::mov(sz, src(), r(0)));
                    }
                }
                op if fp::binary(op).is_some() => {
                    let unreachable = l.a.label();
                    l.simd(i, unreachable);
                }
                _ => assert!(l.packed(i)),
            }
        }
        l.a.bind(labels[end]);
        for i in &body[end..] {
            l.fast_alu(i, false);
        }
        if reads_counter || side_exits {
            l.a.emit_all(&[
                a::sub_imm(size, ctr, ctr, 1, false),
                a::cmp(size, ctr, FUEL, Lsl, 0),
            ]);
            l.a.b_cond(Cond::Ne, labels[0]);
        } else {
            // The induction register is unobserved inside this strip.
            l.a.emit(a::subs_imm(X, FUEL, FUEL, 1, false));
            l.a.b_cond(Cond::Ne, labels[0]);
            l.a.emit(a::sub(size, ctr, ctr, EA, Lsl, 0));
        }
        self.restore(l);
        if end < body.len() {
            l.materialize(body.last().unwrap());
        } else if body[0].mnemonic() == M::Xadd {
            // Carry iff the wrapped sum is below the old memory value.
            let sz = if width(&body[0]) == 64 { X } else { W };
            l.a.emit_all(&[
                a::cmp(sz, PTR, r(0), Lsl, 0),
                a::cset(W, r(1), Cond::Lo),
                a::bfi(X, FLAGS, r(1), 0, 1),
            ]);
        }
        l.materialize(dec);
        let done = l.a.label();
        imm(&mut l.a, NEXT, jump.next_ip());
        l.a.cbz(size, false, ctr, done);
        imm(&mut l.a, NEXT, jump.near_branch_target());
        l.a.b(done);
        for (label, test, target) in cold {
            l.a.bind(label);
            self.restore(l);
            // TEST keeps AF, either from entry or from the last DEC.
            let first = l.a.label();
            l.a.emit(a::cmp(size, ctr, EA, Lsl, 0));
            l.a.b_cond(Cond::Eq, first);
            l.materialize(dec);
            l.a.bind(first);
            l.materialize(test);
            imm(&mut l.a, NEXT, target);
            l.a.b(done);
        }
        l.a.bind(done);
        imm(&mut l.a, r(0), 0);
        if self.packed_fp {
            fp::restore(&mut l.a);
        }
        abi::leave(&mut l.a);
    }

    fn restore(&self, l: &mut Lower<'_>) {
        for s in &self.streams {
            let x = pinned(s.reg);
            l.a.emit(a::sub(X, x, x, BASE, Lsl, 0));
        }
    }

    pub fn run(
        &self,
        root: usize,
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
    ) -> Result<u64, Refusal> {
        if self.packed_fp && !fp_state::sse_exceptions_masked(state.mxcsr) {
            return Err(Refusal::State);
        }
        let window = memory.aperture().ok_or(Refusal::State)?;
        let trips = |state: &Amd64State| {
            if self.narrow {
                state.regs[self.counter] as u32 as u64
            } else {
                state.regs[self.counter]
            }
        };
        let initial = trips(state);
        let mut n = initial.min(fuel / self.count);
        for s in &self.streams {
            let address = state.regs[s.reg];
            if !address.is_multiple_of(s.bytes) {
                return Err(Refusal::State);
            }
            let offset = window.offset(GuestVa(address), s.bytes as usize);
            let offset = offset.ok_or(Refusal::State)? as u64;
            if let Some(extra) = (window.width() as u64 - offset - s.bytes).checked_div(s.step) {
                n = n.min(1 + extra);
            }
        }
        if n == 0 {
            return Err(Refusal::State);
        }
        let mut grants = Vec::with_capacity(self.streams.len() * 2);
        for s in &self.streams {
            let start = state.regs[s.reg];
            let end = start.checked_add((n - 1) * s.step + s.bytes);
            let span = start..end.ok_or(Refusal::State)?;
            if s.read {
                grants.push((span.clone(), Access::Read));
            }
            if s.write {
                grants.push((span, Access::Write));
            }
        }
        // SAFETY: all accesses are naturally aligned inside the granted
        // spans. Execution is serial and ends before releasing the view.
        let ran = unsafe {
            memory.with_native_lease(&grants, |base, tlb| {
                let features = if self.packed_fp { H::AFP } else { H::EMPTY };
                let mut runtime = Runtime::slice(state, tlb, features);
                let entry = std::mem::transmute::<
                    usize,
                    unsafe extern "C" fn(
                        *mut Amd64State,
                        *mut Runtime,
                        usize,
                        u64,
                        *mut SparseMemory,
                    ) -> u64,
                >(root + self.offset);
                entry(
                    state,
                    &mut runtime,
                    base,
                    n * self.count,
                    std::ptr::null_mut(),
                );
                if self.packed_fp {
                    runtime.fp.fold(state);
                }
            })
        };
        ran.ok_or(Refusal::Lease)?;
        let completed = initial - trips(state);
        Ok(completed + u64::from(completed < n))
    }
}
