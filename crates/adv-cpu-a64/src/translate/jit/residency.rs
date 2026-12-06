//! SIMD residency across merges (A64-REG-5, A64-TR-5).
//!
//! A merge used to drop the SIMD cache, so a loop reloaded every MMX and
//! XMM register it read on every iteration. Instead each merge has an
//! entry: registers the unit holds in d8-d15 and v16-v23 on arrival, those
//! of them it treats as dirty, and guards. Arrivals publish their other
//! dirty registers, load any of the entry they lack, and forget the rest.
//!
//! A register is in the entry if every path from the merge reads it before
//! writing it, dropping the cache or leaving, so a load an arrival makes
//! replaces the one the merge's code would make; a path through a backedge
//! continues at its head, so merges inside a loop keep what the head holds,
//! and their arrivals publish nothing the loop carries. A loop head also holds
//! the registers its body writes when no instruction there drops the cache:
//! the loop's entry loads them once, and its backedges then publish
//! nothing, as a peeled first iteration would achieve with twice the code.
//! A jcc's taken edge cannot load without a branch of its own, so the entry
//! also holds only registers that every jcc arrival holds, as a forward
//! pass over the trace finds. Paths that hold less than that pass assumed
//! load through cold code.
//!
//! Any dirty set is correct: an arrival publishes what it holds dirty
//! outside it, and a clean register counted dirty is only published again.
//! Publishing MMX also sets the x87 exponent, so the cache loads only MMX
//! registers whose alias already holds MMX data (`simd`). A merge counts
//! dirty what some arrival brings dirty, so no edge publishes a register
//! the merge's code keeps writing.
//!
//! An entry also holds the guards (`Guards`) every arrival has passed, so
//! loops stop rechecking pending x87 exceptions and MXCSR each iteration.
//! Guards cost nothing to keep and cannot be re-established on an edge, so
//! every arrival counts, fall-through and jumps included. A region head,
//! where a loop starts once a countdown expiry re-enters it, counts only
//! the unit's own edges: its code loads the registers and checks MXCSR for
//! arrivals from outside. It keeps no x87 readiness or PE: checking them
//! there would fail on every entry after EMMS, and its body establishes
//! them as before.

use super::simd::Guards;
use crate::translate::front::decode::Op;
use crate::translate::front::trace::{Edge, Mode, Next, Trace};

/// What a merge holds on arrival.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Entry {
    /// Cached SIMD registers, as `Vector::dirty` numbers them.
    pub regs: u16,
    /// Those of `regs` counted dirty.
    pub dirty: u16,
    pub guards: Guards,
}

/// The SIMD registers an instruction reads and writes, as `Vector::dirty`
/// numbers them, or `None` when it may drop the cache.
pub(super) fn footprint(
    trace: &Trace,
    index: usize,
    _checked: &dyn Fn(u32) -> bool,
) -> Option<(u16, u16)> {
    let inst = trace.insts[index];
    if inst.call.is_some() || inst.locked.is_some() || inst.mode == Mode::Real {
        return None;
    }
    match inst.op {
        Op::Simd(simd) => Some(simd.footprint()),
        // Helpers, slow paths that call them and owner calls drop it.
        Op::Syscall
        | Op::Timestamp
        | Op::PopFlags(..)
        | Op::Stack(..)
        | Op::Value(_)
        | Op::Strings(_)
        | Op::Integer(_)
        | Op::X87(_)
        | Op::Fild64(..)
        | Op::Call(_)
        | Op::Body(_)
        | Op::CallIndirect(_)
        | Op::JmpIndirect(_)
        | Op::Ret(_) => None,
        _ => Some((0, 0)),
    }
}

/// Whether clearing SIMD state after `index` can still supply every merge's
/// guards. An x87 integer tail adds this boundary to the instruction graph.
pub(super) fn can_drop_after(
    trace: &Trace,
    entries: &[Entry],
    checked: &dyn Fn(u32) -> bool,
    index: usize,
) -> bool {
    if trace.insts[index].next != Next::Fall {
        return true;
    }
    let mut guards = Guards::default();
    for index in index + 1..trace.len() {
        // A region head checks its own guards for arrivals that fall in.
        if trace.head(index) {
            return true;
        }
        if trace.merge[index] {
            return entries[index].guards.meet(guards) == entries[index].guards;
        }
        if footprint(trace, index, checked).is_none() {
            // Residency already accounts for this instruction clearing it.
            return true;
        }
        let inst = trace.insts[index];
        if let Op::Simd(simd) = inst.op {
            guards = simd.guarding(guards);
        }
        for edge in [
            inst.taken,
            match inst.next {
                Next::Edge(edge) => Some(edge),
                _ => None,
            },
        ]
        .into_iter()
        .flatten()
        {
            if let Edge::Internal(to) = edge
                && entries[to].guards.meet(guards) != entries[to].guards
            {
                return false;
            }
        }
        if inst.next != Next::Fall {
            break;
        }
    }
    true
}

/// How an instruction affects the SIMD cache during residency analysis.
#[derive(Clone, Copy)]
enum SimdStep {
    /// Reads and writes the given MMX/XMM register bitmasks.
    Rw(u16, u16),
    /// Tier-1 non-leaf x87 instruction: preserves live XMM registers (`0xff00`)
    /// and MXCSR guards, while dropping MMX (`0x00ff`) and `guards.ready`.
    X87KeepXmm,
    /// Drops all cached SIMD registers and guards.
    DropAll,
}

/// The entry of each instruction; only merges' are used.
pub(super) fn entries(
    trace: &Trace,
    checked: &dyn Fn(u32) -> bool,
    key: Option<crate::facts::Key>,
) -> Vec<Entry> {
    let len = trace.len();
    let footprints: Vec<_> = (0..len)
        .map(|n| {
            let inst = trace.insts[n];
            match inst.op {
                Op::Simd(simd) if key.is_some_and(|key| simd.control_helper(key)) => {
                    SimdStep::DropAll
                }
                Op::X87(x)
                    if key.is_some()
                        && inst.call.is_none()
                        && inst.locked.is_none()
                        && inst.mode != Mode::Real
                        && !matches!(x.fast, adv_cpu_core::floating::fast::Fast::Leaf(_)) =>
                {
                    SimdStep::X87KeepXmm
                }
                _ => match footprint(trace, n, checked) {
                    Some((reads, writes)) => SimdStep::Rw(reads, writes),
                    None => SimdStep::DropAll,
                },
            }
        })
        .collect();
    // Backward: registers every path reads first. Exits and backward
    // edges need nothing, so loops need no fixed point here.
    let mut need = vec![0u16; len];
    for index in (0..len).rev() {
        let inst = trace.insts[index];
        let after = |edge: Option<Edge>| match edge {
            Some(Edge::Internal(to)) if to > index => need[to],
            _ => 0,
        };
        let mut out = match inst.next {
            Next::Fall => need.get(index + 1).copied().unwrap_or(0),
            Next::Edge(edge) => after(Some(edge)),
            Next::Dynamic => 0,
        };
        if inst.taken.is_some() {
            out &= after(inst.taken);
        }
        need[index] = match footprints[index] {
            SimdStep::Rw(reads, writes) => reads | (out & !writes),
            SimdStep::X87KeepXmm => out & 0xff00,
            SimdStep::DropAll => 0,
        };
    }
    // Single-path loop heads also hold what their bodies write, and merges
    // inside a body hold what its head does: their arrivals already hold it.
    // A primary-to-appended edge does not enclose a body in emission order.
    let mut bodies = Vec::new();
    for (index, inst) in trace.insts.iter().enumerate() {
        let jump = match inst.next {
            Next::Edge(edge) => Some(edge),
            _ => None,
        };
        for edge in [inst.taken, jump] {
            if let Some(Edge::Internal(head)) = edge
                && head <= index
                && !(head < trace.primary && index >= trace.primary)
                && (head..index).all(|n| trace.insts[n].next == Next::Fall)
                && let Some((writes, keep_mmx)) =
                    (head..=index).try_fold((0u16, true), |(writes, keep_mmx), n| match footprints
                        [n]
                    {
                        SimdStep::Rw(_, w) => Some((writes | w, keep_mmx)),
                        SimdStep::X87KeepXmm => Some((writes & 0xff00, false)),
                        SimdStep::DropAll => None,
                    })
            {
                let writes = if keep_mmx { writes } else { writes & 0xff00 };
                need[head] |= writes;
                bodies.push((head, index));
            }
        }
    }
    for &(head, end) in &bodies {
        for n in head + 1..=end {
            if trace.merge[n] {
                need[n] |= need[head];
            }
        }
    }
    // Forward: registers jcc arrivals hold and guards every arrival
    // holds, narrowing loop heads until the backedges agree.
    let mut entry: Vec<_> = need
        .iter()
        .map(|&regs| Entry {
            regs,
            dirty: 0,
            guards: Guards::ALL,
        })
        .collect();
    let mut held = vec![(u16::MAX, Guards::ALL); len];
    loop {
        held.fill((u16::MAX, Guards::ALL));
        let mut state = Entry::default();
        for index in 0..len {
            if trace.head(index) && !trace.merge[index] {
                // Only the unit's own edges count at a head.
                entry[index] = Entry::default();
            } else if !trace.head(index)
                && trace.merge[index]
                && trace.insts[index - 1].next == Next::Fall
            {
                held[index].1 = held[index].1.meet(state.guards);
            }
            if trace.head(index) {
                // The guards the body establishes from none, which the
                // head's code checks: by monotony the backedges keep them.
                state = Entry {
                    guards: Guards::default(),
                    ..entry[index]
                };
            } else if trace.merge[index] {
                state = entry[index];
            }
            let inst = trace.insts[index];
            state = match (footprints[index], inst.op) {
                (SimdStep::DropAll, _) => Entry::default(),
                (SimdStep::X87KeepXmm, _) => Entry {
                    regs: state.regs & 0xff00,
                    dirty: 0,
                    guards: Guards {
                        ready: false,
                        ..state.guards
                    },
                },
                (SimdStep::Rw(reads, writes), op) => Entry {
                    regs: state.regs | reads | writes,
                    dirty: 0,
                    guards: match op {
                        Op::Simd(simd) => simd.guarding(state.guards),
                        _ => state.guards,
                    },
                },
            };
            if let Some(Edge::Internal(to)) = inst.taken {
                held[to].0 &= state.regs;
                held[to].1 = held[to].1.meet(state.guards);
            }
            if let Next::Edge(Edge::Internal(to)) = inst.next {
                held[to].1 = held[to].1.meet(state.guards);
            }
        }
        let mut changed = false;
        for (index, (entry, &(regs, mut guards))) in entry.iter_mut().zip(&held).enumerate() {
            if trace.head(index) {
                // Its code can check MXCSR but not establish what an MMX
                // instruction or a first inexact result writes.
                guards.ready = false;
                guards.fp_pe = false;
            }
            let narrowed = Entry {
                regs: entry.regs & regs,
                dirty: 0,
                guards: entry.guards.meet(guards),
            };
            changed |= narrowed != *entry;
            *entry = narrowed;
        }
        if !changed {
            break;
        }
    }
    // XMM can publish a previously clean value. For canonical MMX arrivals a
    // clean preload may still hold an x87 exponent, so every arrival must
    // have written an MMX register before the merge can publish it as dirty.
    let mmx = if key.is_some() { 0xff } else { 0 };
    for (index, entry) in entry.iter_mut().enumerate() {
        if trace.merge[index] && !trace.head(index) {
            entry.dirty = entry.regs & mmx;
        }
    }
    let arrivals = |held: &mut u16, dirty: u16| {
        *held = ((*held | dirty) & !mmx) | (*held & dirty & mmx);
    };
    loop {
        let mut arrived = vec![mmx; len];
        let mut dirty = 0;
        for index in 0..len {
            if trace.head(index) {
                dirty = entry[index].dirty;
                arrived[index] &= !mmx;
            } else if trace.merge[index] {
                if trace.insts[index - 1].next == Next::Fall {
                    arrivals(&mut arrived[index], dirty);
                }
                dirty = entry[index].dirty;
            }
            let inst = trace.insts[index];
            dirty = match footprints[index] {
                SimdStep::DropAll => 0,
                SimdStep::X87KeepXmm => dirty & 0xff00,
                SimdStep::Rw(_, writes) => dirty | writes,
            };
            if matches!(inst.op, Op::Simd(simd) if simd.kind == crate::translate::front::forms::SimdKind::Emms)
            {
                dirty &= !mmx;
            }
            if let Some(Edge::Internal(to)) = inst.taken {
                arrivals(&mut arrived[to], dirty);
                if to < trace.primary || to <= index {
                    dirty &= entry[to].dirty;
                }
            }
            if let Next::Edge(Edge::Internal(to)) = inst.next {
                arrivals(&mut arrived[to], dirty);
            }
        }
        let mut changed = false;
        for (entry, arrived) in entry.iter_mut().zip(arrived) {
            let dirty =
                ((entry.dirty | (arrived & entry.regs)) & !mmx) | (entry.dirty & arrived & mmx);
            changed |= dirty != entry.dirty;
            entry.dirty = dirty;
        }
        if !changed {
            return entry;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu_core::Memory;
    use iced_x86::code_asm::*;

    /// The entry of the loop head after a short prefix.
    fn head_entry(variant: u8) -> Entry {
        let mut a = CodeAssembler::new(32).unwrap();
        let (mut top, mut done) = (a.create_label(), a.create_label());
        a.movq(mm1, qword_ptr(esi)).unwrap();
        a.pxor(xmm2, xmm2).unwrap();
        match variant {
            3 => a.mulps(xmm4, xmm5).unwrap(),
            6 => a.subps(xmm4, xmm5).unwrap(),
            _ => {}
        }
        a.set_label(&mut top).unwrap();
        match variant {
            1 => {
                a.dec(ebx).unwrap();
                a.jz(done).unwrap();
            }
            2 => a.fnop().unwrap(),
            5 => a.lock().add(dword_ptr(esi), 1).unwrap(),
            _ => {}
        }
        a.paddw(mm0, mm1).unwrap();
        a.addps(xmm3, xmm2).unwrap();
        if variant == 4 {
            a.emms().unwrap();
        }
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.ret().unwrap();
        a.set_label(&mut done).unwrap();
        a.nop().unwrap();
        let bytes = a.assemble(0x10000).unwrap();
        let mut memory = Memory::new(0x10000, 0x1000).unwrap();
        memory.protect(0x10000, 0x1000, 7).unwrap();
        memory.write(0x10000, &bytes).unwrap();
        let mut trace = Trace::default();
        trace.build(
            &mut memory,
            0x10000,
            &[0x10000 + bytes.len() as u32],
            &|_, _| None,
            &|_| None,
            true,
        );
        let head = 2 + usize::from(matches!(variant, 3 | 6));
        assert!(trace.merge[head]);
        entries(&trace, &|_| false, None)[head]
    }

    // spec: A64-REG-5, A64-ISA-6
    #[test]
    fn merges_hold_what_every_path_reads_and_jcc_arrivals_hold() {
        // mm0, mm1 and xmm2 are read every iteration; the body writes mm0
        // and xmm3, which stay dirty across the backedge, and the prefix
        // arrives with mm1 and xmm2 dirty.
        let (written_mm0, written_xmm3) = (1u16, 1u16 << 11);
        let entry = head_entry(0);
        assert_eq!(entry.regs, 0b11 | 1 << 10 | written_xmm3);
        assert_eq!(entry.dirty, entry.regs);
        // A side exit before the reads makes their loads speculative; the
        // written registers still stay.
        assert_eq!(head_entry(1).regs, written_mm0 | written_xmm3);
        // A helper in the body drops the cache every iteration.
        assert_eq!(
            head_entry(2),
            Entry {
                guards: head_entry(2).guards,
                ..Entry::default()
            }
        );
        // A locked access may take its SHARED instruction helper.
        assert_eq!(
            head_entry(5),
            Entry {
                guards: head_entry(5).guards,
                ..Entry::default()
            }
        );
    }

    // spec: A64-REG-5
    #[test]
    fn merges_inside_a_loop_keep_what_it_carries() {
        let mut a = CodeAssembler::new(32).unwrap();
        let (mut top, mut skip) = (a.create_label(), a.create_label());
        a.movq(mm1, qword_ptr(esi)).unwrap();
        a.set_label(&mut top).unwrap();
        a.paddw(mm0, mm1).unwrap();
        a.test(eax, eax).unwrap();
        a.jz(skip).unwrap();
        a.paddw(mm2, mm0).unwrap();
        a.set_label(&mut skip).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.ret().unwrap();
        let bytes = a.assemble(0x10000).unwrap();
        let mut memory = Memory::new(0x10000, 0x1000).unwrap();
        memory.protect(0x10000, 0x1000, 7).unwrap();
        memory.write(0x10000, &bytes).unwrap();
        let mut trace = Trace::default();
        trace.build(
            &mut memory,
            0x10000,
            &[0x10000 + bytes.len() as u32],
            &|_, _| None,
            &|_| None,
            true,
        );
        let (head, skip) = (1, 5);
        assert!(trace.merge[head] && trace.merge[skip]);
        let entries = entries(&trace, &|_| false, None);
        // The head holds mm0-mm2; the skipped arm's merge holds them too, so
        // the jz publishes nothing and the backedge keeps the head's entry.
        assert_eq!(entries[head].regs, 0b111);
        assert_eq!(entries[skip].regs, 0b111);
        assert_eq!(entries[skip].dirty, 0b111);
    }

    // spec: A64-REG-5
    #[test]
    fn merges_keep_guards_every_arrival_passed() {
        // The prefix's MMX load passed the x87 guard; only the backedge
        // passed the MXCSR guards.
        let ready = Guards {
            ready: true,
            ..Guards::default()
        };
        assert_eq!(head_entry(0).guards, ready);
        // A helper inside the loop is followed by guards again.
        assert_eq!(head_entry(2).guards, ready);
        assert_eq!(
            head_entry(3).guards,
            Guards {
                fp_default: false,
                ..Guards::ALL
            }
        );
        assert_eq!(head_entry(6).guards, Guards::ALL);
        // EMMS on the backedge path loses the x87 guard.
        assert!(!head_entry(4).guards.ready);
    }
}
