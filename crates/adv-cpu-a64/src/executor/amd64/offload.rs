//! A split runs the same unlinked Tier-2 root with private register files.
//! Its only exits are the latch, exact slice fuel and (for replayable
//! out-of-place FP) an exceptional operand. No worker calls the memory owner.
use super::{abi, shadow::Runtime};
use crate::translate::{
    front::amd64::{Instruction, K, M, R, addr32, gpr},
    lower::fp_state,
};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Access, Amd64State, GuestVa, NativeTlb, SparseMemory},
};
use std::{
    ops::Range,
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    thread::{self, JoinHandle},
};

// Count whole guest iterations. Reserve enough work to repay a wake
// even for a two-lane split, then limit the time between owner polls.
const MIN_OFFLOAD_WORK: u64 = 65_536;
const MIN_LANE_WORK: u64 = 32_768;
const MAX_ROUND_WORK: u64 = 512_000;
const MAX_BACKOFF: u16 = 1024;
const MAX_LANES: usize = 8;

#[derive(Clone, Copy)]
enum Step {
    Constant(i64),
    Pitch(usize),
}

struct Induction {
    reg: usize,
    narrow: bool,
    step: Step,
}

enum Limit {
    Zero,
    Register(usize),
    Immediate(u64),
}

struct Stream {
    base: Option<usize>,
    index: Option<usize>,
    scale: i128,
    disp: i128,
    updated: u32,
    bytes: i128,
    read: bool,
    write: bool,
}

pub(super) struct OffloadPlan {
    induction: Vec<Induction>,
    streams: Vec<Stream>,
    counter: usize,
    limit: Limit,
    branch: M,
    exit: u64,
    pub count: u64,
    fp: bool,
    mapping: u64,
    delay: u16,
    skip: u16,
    lease_refused: bool,
}

fn register(r: R) -> Option<usize> {
    if r.is_gpr() {
        Some(gpr(r).index)
    } else if r.is_xmm() {
        Some(16 + r.number())
    } else {
        None
    }
}

// The whitelist has no implicit operands or data-dependent flag consumers.
// Return whether the destination is also an input.
fn reads_destination(i: &Instruction) -> Option<bool> {
    if i.has_lock_prefix() || i.is_string_instruction() {
        return None;
    }
    use M::*;
    Some(match i.mnemonic() {
        Mov | Movzx | Movsx | Movsxd | Lea | Movups | Movaps | Movupd | Movapd | Movdqu
        | Movdqa | Pmovzxbw | Pmovzxbd | Pmovzxwd => false,
        Movq if i.op0_kind() == K::Memory && i.op1_register().is_xmm()
            || i.op1_kind() == K::Memory && i.op0_register().is_xmm() =>
        {
            false
        }
        Imul if i.op_count() >= 2 => i.op_count() == 2,
        Add | Sub | Inc | Dec | And | Or | Xor | Not | Neg | Addps | Addpd | Subps | Subpd
        | Mulps | Mulpd | Paddb | Paddw | Paddd | Paddq | Psubb | Psubw | Psubd | Pmullw
        | Pmulld | Pand | Por | Pxor | Pavgb | Psrlw | Psrld | Pslld | Psllw | Punpcklbw
        | Punpckhbw | Packuswb | Pshufb => true,
        _ => return None,
    })
}

fn step(i: &Instruction, writes: u32) -> Option<Step> {
    let dst = i.op0_register();
    let delta = match i.mnemonic() {
        M::Inc => 1,
        M::Dec => -1,
        M::Add | M::Sub => {
            if i.op1_kind() == K::Register && dst.is_gpr64() && i.mnemonic() == M::Add {
                let reg = register(i.op1_register())?;
                return (writes & (1 << reg) == 0).then_some(Step::Pitch(reg));
            }
            if matches!(i.op1_kind(), K::Register | K::Memory) {
                return None;
            }
            let value = if dst.is_gpr32() {
                i.immediate(1) as i32 as i64
            } else {
                i.immediate(1) as i64
            };
            if i.mnemonic() == M::Add {
                value
            } else {
                -value
            }
        }
        M::Lea if dst.is_gpr64() && i.memory_base() == dst && i.memory_index() == R::None => {
            i.memory_displacement64() as i64
        }
        _ => return None,
    };
    (delta != 0).then_some(Step::Constant(delta))
}

impl OffloadPlan {
    // Called only on a Tier-2 candidate, so the last branch targets the head.
    pub fn classify(insns: &[Instruction]) -> Option<Self> {
        let (jump, before) = insns.split_last()?;
        let (latch, rest) = before.split_last()?;
        let branch = jump.mnemonic();
        let (body, limit) = match (latch.mnemonic(), branch) {
            (M::Dec | M::Sub, M::Jne) => (before, Limit::Zero),
            (M::Cmp, M::Jb | M::Jl | M::Jne) => (
                rest,
                match latch.op1_kind() {
                    K::Register => Limit::Register(register(latch.op1_register())?),
                    K::Memory => return None,
                    _ => Limit::Immediate(latch.immediate(1)),
                },
            ),
            _ => return None,
        };
        let counter = register(latch.op0_register())?;
        if body.last()?.op0_register() != latch.op0_register() {
            return None;
        }
        let mut writes = 0u32;
        let mut multiple = 0u32;
        for i in body {
            reads_destination(i)?;
            if i.op0_kind() == K::Register {
                let r = i.op0_register();
                if r.is_gpr() && r.size() < 4 || r.full_register() == R::RSP {
                    return None;
                }
                let bit = 1 << register(r)?;
                multiple |= writes & bit;
                writes |= bit;
            }
        }
        if matches!(limit, Limit::Register(r) if writes & (1 << r) != 0) {
            return None;
        }
        let mut induction = Vec::new();
        let mut carried = 0u32;
        for i in body {
            if i.op0_register().is_gpr()
                && let reg = gpr(i.op0_register()).index
                && multiple & (1 << reg) == 0
                && let Some(step) = step(i, writes)
            {
                induction.push(Induction {
                    reg,
                    narrow: i.op0_register().is_gpr32(),
                    step,
                });
                carried |= 1 << reg;
            }
        }
        let counter = induction.iter().position(|iv| iv.reg == counter)?;
        let scratch = writes & !carried;
        let mut defined = 0u32;
        let mut streams = Vec::new();
        let mut fp = false;
        for i in body {
            let rmw = reads_destination(i)?;
            for n in 0..i.op_count() {
                match i.op_kind(n) {
                    K::Register if n != 0 || rmw => {
                        if scratch & !defined & (1 << register(i.op_register(n))?) != 0 {
                            return None;
                        }
                    }
                    K::Memory => {
                        let address_reg = |r: R| r.is_gpr64().then(|| gpr(r).index);
                        let base = address_reg(i.memory_base());
                        let index = address_reg(i.memory_index());
                        let address = base.map_or(0, |r| 1 << r) | index.map_or(0, |r| 1 << r);
                        if i.mnemonic() == M::Lea {
                            if address & scratch & !defined != 0 || addr32(i) {
                                return None;
                            }
                            continue;
                        }
                        if addr32(i)
                            || matches!(i.memory_segment(), R::FS | R::GS)
                            || address & scratch != 0
                            || base == Some(4)
                        {
                            return None;
                        }
                        let bytes = i.memory_size().size() as i128;
                        if !matches!(bytes, 1 | 2 | 4 | 8 | 16) {
                            return None;
                        }
                        streams.push(Stream {
                            base,
                            index,
                            scale: i.memory_index_scale().into(),
                            disp: if base.is_some() {
                                i.memory_displacement64() as i64 as i128
                            } else {
                                i.memory_displacement64().into()
                            },
                            updated: defined & carried,
                            bytes,
                            read: n != 0 || rmw,
                            write: n == 0,
                        });
                    }
                    _ => {}
                }
            }
            if i.op0_kind() == K::Register {
                defined |= 1 << register(i.op0_register())?;
            }
            fp |= matches!(
                i.mnemonic(),
                M::Addps | M::Addpd | M::Subps | M::Subpd | M::Mulps | M::Mulpd
            );
        }
        streams.iter().any(|s| s.write).then_some(Self {
            induction,
            streams,
            counter,
            limit,
            branch,
            exit: jump.next_ip(),
            count: insns.len() as u64,
            fp,
            mapping: 0,
            delay: 0,
            skip: 0,
            lease_refused: false,
        })
    }

    fn trips(&self, state: &Amd64State) -> Option<u64> {
        let iv = &self.induction[self.counter];
        let Step::Constant(delta) = iv.step else {
            return None;
        };
        let start = state.regs[iv.reg];
        let limit = match self.limit {
            Limit::Zero => 0,
            Limit::Register(r) => state.regs[r],
            Limit::Immediate(n) => n,
        };
        let limit = if iv.narrow {
            limit as u32 as u64
        } else {
            limit
        };
        if self.branch == M::Jl
            && (start | limit)
                > if iv.narrow {
                    i32::MAX as u64
                } else {
                    i64::MAX as u64
                }
        {
            return None;
        }
        let distance = if matches!(self.limit, Limit::Zero) && delta < 0 {
            start
        } else if delta > 0 {
            limit.checked_sub(start)?
        } else {
            return None;
        };
        let stride = delta.unsigned_abs();
        if self.branch == M::Jne && !distance.is_multiple_of(stride) {
            return None;
        }
        Some(distance.div_ceil(stride))
    }

    fn strides(&self, state: &Amd64State, trips: u64) -> Option<[i128; 16]> {
        let mut steps = [0; 16];
        for iv in &self.induction {
            let step = match iv.step {
                Step::Constant(d) => d,
                Step::Pitch(r) => state.regs[r] as i64,
            } as i128;
            let start = i128::from(state.regs[iv.reg]);
            let end = start + step * i128::from(trips);
            let max = if iv.narrow {
                u32::MAX as i128
            } else {
                u64::MAX as i128
            };
            if end < 0
                || start.max(end) > max
                || self.branch == M::Jl
                    && iv.reg == self.induction[self.counter].reg
                    && end > max / 2
            {
                return None;
            }
            steps[iv.reg] = step;
        }
        Some(steps)
    }

    fn grants(
        &self,
        state: &Amd64State,
        steps: &[i128; 16],
        iterations: u64,
        memory: &SparseMemory,
        can_bail: bool,
    ) -> Option<Vec<(Range<u64>, Access)>> {
        let mut grants = Vec::new();
        let mut spans = Vec::new();
        for s in &self.streams {
            let initial = |r: usize| {
                i128::from(state.regs[r])
                    + if s.updated & (1 << r) != 0 {
                        steps[r]
                    } else {
                        0
                    }
            };
            let first = s.disp + s.base.map_or(0, initial) + s.index.map_or(0, initial) * s.scale;
            let stride = s.base.map_or(0, |r| steps[r]) + s.index.map_or(0, |r| steps[r]) * s.scale;
            // Natural alignment excludes every split operand and aligned SIMD trap.
            if first % s.bytes != 0 || stride % s.bytes != 0 || s.write && stride == 0 {
                return None;
            }
            let last = first + stride * i128::from(iterations - 1);
            let lo = u64::try_from(first.min(last)).ok()?;
            let hi = u64::try_from(first.max(last) + s.bytes).ok()?;
            // Tier 2 can hoist the aperture guard on an invariant address.
            if stride == 0
                && memory
                    .aperture()
                    .is_some_and(|w| w.offset(GuestVa(lo), s.bytes as usize).is_none())
            {
                return None;
            }
            for &(a, b, delta, width, write) in &spans {
                if lo < b
                    && a < hi
                    && (write || s.write)
                    && (write && s.write
                        || can_bail
                        || (lo, hi, stride, s.bytes) != (a, b, delta, width))
                {
                    return None;
                }
            }
            if s.read {
                grants.push((lo..hi, Access::Read));
            }
            if s.write {
                if can_bail && s.read {
                    return None;
                }
                grants.push((lo..hi, Access::Write));
            }
            spans.push((lo, hi, stride, s.bytes, s.write));
        }
        Some(grants)
    }

    fn backoff(&mut self, delay: u16) {
        self.delay = delay;
        self.skip = delay;
        self.lease_refused = false;
    }

    pub fn lease_backoff(&self) -> bool {
        self.lease_refused && self.skip != 0
    }

    pub fn run(
        &mut self,
        (root, strip): (usize, Option<usize>),
        memory: &mut SparseMemory,
        state: &mut Amd64State,
        fuel: u64,
        features: HostFeatures,
        pool: &mut Option<Pool>,
    ) -> Option<Outcome> {
        if self.mapping != memory.mapping_generation() {
            self.mapping = memory.mapping_generation();
            self.backoff(0);
        }
        if self.skip != 0 {
            self.skip -= 1;
            return None;
        }
        let trips = self.trips(state)?;
        let iterations = trips.min(fuel.min(MAX_ROUND_WORK) / self.count);
        if iterations * self.count < MIN_OFFLOAD_WORK {
            return None;
        }
        if !fp_state::sse_exceptions_masked(state.mxcsr) {
            return None;
        }
        let pool = pool.get_or_insert_with(Pool::new);
        let lanes = (pool.workers.len() + 1)
            .min((iterations / MIN_LANE_WORK.div_ceil(self.count)) as usize);
        if lanes < 2 {
            return None;
        }
        // Arm the delay before the fallible proof. A successful round
        // clears it, and a value exit defers the next attempt for longer.
        self.backoff((self.delay * 2).clamp(1, MAX_BACKOFF));
        let can_bail = self.fp && !features.contains(HostFeatures::AFP);
        let steps = self.strides(state, trips)?;
        let grants = self.grants(state, &steps, iterations, memory, can_bail)?;
        let (root, lanes) = if let Some(offset) = strip
            && memory.aperture().is_some_and(|w| {
                grants.iter().all(|(span, _)| {
                    w.offset(GuestVa(span.start), (span.end - span.start) as usize)
                        .is_some()
                })
            }) {
            // Direct streams need fewer workers to amortize the handoff.
            (root + offset, lanes.min(4))
        } else {
            (root, lanes)
        };
        // SAFETY: every access is covered, aligned, private and either read-only
        // or disjoint across iterations. The pool drains before releasing the
        // frozen mappings or letting the owner patch this unlinked root.
        let result = unsafe {
            memory.with_native_lease(&grants, |base, tlb| {
                let chunk = |lane: usize| {
                    let start = iterations * lane as u64 / lanes as u64;
                    let end = iterations * (lane + 1) as u64 / lanes as u64;
                    let mut local = state.clone();
                    for iv in &self.induction {
                        local.regs[iv.reg] = (i128::from(local.regs[iv.reg])
                            + steps[iv.reg] * i128::from(start))
                            as u64;
                    }
                    Chunk {
                        state: local,
                        root,
                        base,
                        tlb: tlb as usize,
                        features,
                        fuel: (end - start) * self.count,
                        stop: if end == trips { self.exit } else { state.rip },
                    }
                };
                pool.execute(lanes, chunk)
            })
        };
        // Only a refused lease also rules out the serial memory path.
        self.lease_refused = result.is_none();
        if let Some(last) = result? {
            self.backoff(0);
            *state = last;
            return Some(Outcome::Complete(iterations));
        }
        assert!(can_bail);
        self.backoff(MAX_BACKOFF);
        let reg = self.induction[self.counter].reg;
        Some(Outcome::Replay(Replay {
            reg,
            step: steps[reg].unsigned_abs() as u64,
            end: (i128::from(state.regs[reg]) + steps[reg] * i128::from(iterations)) as u64,
            count: self.count,
            exit: self.exit,
        }))
    }
}

pub(super) enum Outcome {
    Complete(u64),
    Replay(Replay),
}

pub(super) struct Replay {
    reg: usize,
    step: u64,
    end: u64,
    count: u64,
    exit: u64,
}

impl Replay {
    // Tier 2 prepays an iteration before a potential SIMD value exit.
    // Only the counter at the head measures fully committed iterations.
    pub fn fuel(&self, state: &Amd64State, head: u64) -> u64 {
        if state.rip == head {
            state.regs[self.reg].abs_diff(self.end) / self.step * self.count
        } else {
            u64::from(state.rip != self.exit)
        }
    }
}

struct Chunk {
    state: Amd64State,
    features: HostFeatures,
    root: usize,
    base: usize,
    tlb: usize,
    fuel: u64,
    stop: u64,
}

impl Chunk {
    fn execute(mut self) -> Option<Amd64State> {
        let mut runtime = Runtime::slice(&self.state, self.tlb as *const NativeTlb, self.features);
        // SAFETY: the lease pins all data and the synchronized Tier-2 root.
        // Its checked owner calls, links, counters and shadow stack are unreachable.
        let result = unsafe {
            std::arch::asm!("isb", options(nostack, preserves_flags));
            let enter = std::mem::transmute::<
                usize,
                unsafe extern "C" fn(
                    *mut Amd64State,
                    *mut Runtime,
                    usize,
                    u64,
                    *mut SparseMemory,
                ) -> u64,
            >(self.root);
            enter(
                &mut self.state,
                &mut runtime,
                self.base,
                self.fuel,
                std::ptr::null_mut(),
            )
        };
        if result & !abi::COUNTED == abi::SIMD_VALUE {
            return None;
        }
        assert_eq!(
            (result, runtime.remaining, self.state.rip),
            (0, 0, self.stop)
        );
        runtime.fp.fold(&mut self.state);
        Some(self.state)
    }
}

// Consecutive split rounds are separated only by an owner poll and
// the next grant. Briefly wait for the handoff before parking the thread.
fn receive<T>(rx: &Receiver<T>) -> Result<T, std::sync::mpsc::RecvError> {
    for _ in 0..256 {
        if let Ok(value) = rx.try_recv() {
            return Ok(value);
        }
        for _ in 0..16 {
            std::hint::spin_loop();
        }
    }
    rx.recv()
}

struct Worker {
    send: Option<SyncSender<Chunk>>,
    done: Receiver<Option<Amd64State>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn new() -> std::io::Result<Self> {
        let (send, jobs) = sync_channel::<Chunk>(1);
        let (reply, done) = sync_channel(1);
        let thread = thread::Builder::new()
            .name("amd64-loop".into())
            .spawn(move || {
                let _interactive =
                    adv_sync::interactive::enter(adv_sync::interactive::Role::Computation);
                while let Ok(chunk) = receive(&jobs) {
                    if reply.send(chunk.execute()).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            send: Some(send),
            done,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.send.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// Never let a worker retain pointers on an early return or owner unwind.
struct Pending<'a>(&'a [Worker]);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        for worker in self.0 {
            let _ = worker.done.recv();
        }
    }
}

pub(super) struct Pool {
    workers: Vec<Worker>,
}

impl Pool {
    fn new() -> Self {
        let lanes = thread::available_parallelism().map_or(1, |n| n.get().min(MAX_LANES));
        Self {
            workers: (1..lanes).map_while(|_| Worker::new().ok()).collect(),
        }
    }

    fn execute(&self, lanes: usize, chunk: impl Fn(usize) -> Chunk) -> Option<Amd64State> {
        let mut pending = Pending(&[]);
        for lane in 1..lanes {
            self.workers[lane - 1]
                .send
                .as_ref()
                .unwrap()
                .send(chunk(lane))
                .unwrap();
            pending.0 = &self.workers[..lane];
        }
        let mut last = chunk(0).execute()?;
        while let Some((worker, rest)) = pending.0.split_first() {
            pending.0 = rest;
            let mut next = receive(&worker.done).unwrap()?;
            next.mxcsr |= last.mxcsr & 0x3f;
            last = next;
        }
        Some(last)
    }
}
