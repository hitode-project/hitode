//! Exact flag demand on the superblock's forward edges.
//!
//! A reader or a join needs its bits in FLAGS. A stop (a fault, a refused
//! access, a side exit or spent fuel) is cold. It computes the bits it
//! observes from the inputs of the instruction that last defined them, so
//! the hot path neither packs them nor pays for the stop. Inputs which do
//! not survive until the stop wait in a scratch vector register.
//! Undefined bits are preserved by the reference CPU, so never kill them.
use super::{
    abi::{self, FUEL, KEPT, RUN, r},
    lower::Lower,
    shadow::Runtime,
};
use crate::translate::front::amd64::{FlowControl, RflagsBits as F, decode_path, paths};
use crate::{
    encode::{
        self as a, Cond, Reg,
        Shift::Lsl,
        Size::{W, X},
    },
    translate::front::amd64::{ConditionCode as C, Instruction, K, M, R, gpr, width},
};
use adv_cpu_core::amd64::SparseMemory;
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

pub(super) fn alu_immediate(i: &Instruction) -> Option<(u32, bool)> {
    match i.mnemonic() {
        M::Inc | M::Dec => Some((1, false)),
        M::Add | M::Sub | M::Cmp if !matches!(i.op1_kind(), K::Register | K::Memory) => {
            immediate(i.immediate(1))
        }
        _ => None,
    }
}

pub(super) fn neg_alu_immediate(i: &Instruction) -> Option<(u32, bool)> {
    match i.mnemonic() {
        M::Add | M::Sub | M::Cmp if !matches!(i.op1_kind(), K::Register | K::Memory) => {
            match width(i) {
                64 => (i.immediate(1) as i64)
                    .checked_neg()
                    .filter(|&v| v > 0)
                    .and_then(|v| immediate(v as u64)),
                32 => (i.immediate(1) as i32)
                    .checked_neg()
                    .filter(|&v| v > 0)
                    .and_then(|v| immediate(v as u64)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn zero_test(i: &Instruction) -> bool {
    match i.mnemonic() {
        M::Test => i.op1_register() == i.op0_register(),
        M::Cmp => alu_immediate(i) == Some((0, false)),
        _ => false,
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
    /// Other bits it may leave there with any value. They are dead, or every
    /// later observer computes them from this definition.
    pub spare: u32,
    /// Where it keeps its inputs for later observers.
    pub keep: Option<u8>,
    /// Take the condition from the NZCV of the preceding instruction.
    pub condition: Option<Cond>,
    pub zero_branch: bool,
    /// Fuse `test reg, (1<<bit); jz/jnz` or sign-bit `test`/`cmp 0; js/jns/jl/jge`
    /// directly into `tbz`/`tbnz` `(bit_in_gpr64, branch_if_nonzero)`.
    pub bit_branch: Option<(u8, bool)>,
    /// Bits of that instruction needed in FLAGS after this one.
    pub settle: u32,
    /// The same on a taken edge to a place in this unit.
    pub taken: u32,
    /// Owed at a stop in front of this instruction.
    pub before: Vec<Owed>,
    /// Owed at a stop behind a store, or on a taken edge out of the unit.
    /// On a backedge they are owed if no fuel is left for the iteration.
    pub after: Vec<Owed>,
    /// Dead flags owed only on a slow/unlinked/low-fuel exit out of the unit.
    pub cold_after: Vec<Owed>,
    /// Whether `cold_after` may still read fresh NZCV/scratch inputs from `n - 1`.
    pub cold_after_fresh: bool,
}

impl Demand {
    /// True when the fused producer must actually set host NZCV flags.
    #[inline]
    pub fn needs_nzcv(&self) -> bool {
        self.condition.is_some() && !self.zero_branch && self.bit_branch.is_none()
    }

    /// True when a fused `CMP`/`TEST` at `producer` must materialize its result
    /// in `r(6)` for a fresh consumer on this instruction; false lets `fast_alu`
    /// emit `Reg::ZR` (`cmp`/`tst`) without clobbering `Reuse::guard` (`x6`).
    pub fn compare_needs_z(
        &self,
        op: M,
        producer: usize,
        bits: u32,
        keep: Option<u8>,
        is_jcc: bool,
    ) -> bool {
        if !self.needs_nzcv() {
            return false;
        }
        if op == M::Test && keep.is_some() {
            return true;
        }
        let reads_z = |mask: u32, known_zero: bool| -> bool {
            if mask == 0 || known_zero {
                return false;
            }
            if bits < 32 {
                return true;
            }
            if op == M::Test {
                mask & F::PF != 0 || super::lower::nibble(mask) == 1 << abi::SIGN
            } else {
                mask & (F::PF | F::AF) != 0
            }
        };
        let fallthrough_zero = is_jcc && self.condition == Some(Cond::Ne);
        let taken_zero = is_jcc && self.condition == Some(Cond::Eq);
        if reads_z(self.settle, fallthrough_zero) || reads_z(self.taken, taken_zero) {
            return true;
        }
        let fresh_owed = |list: &[Owed]| {
            list.iter()
                .filter(|o| o.at == producer && !o.carried)
                .any(|o| reads_z(o.bits, taken_zero))
        };
        fresh_owed(&self.after) || (self.cold_after_fresh && fresh_owed(&self.cold_after))
    }
}

pub(super) struct Plan {
    /// A forward branch can bypass the preceding instructions.
    pub joins: Vec<bool>,
    pub ops: Vec<Demand>,
    /// Owed on the edge behind the last instruction.
    pub end: Vec<Owed>,
    /// Dead flags owed only on a slow/unlinked/low-fuel fallthrough exit.
    pub cold_end: Vec<Owed>,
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
        M::Shl | M::Shr | M::Sar if constant_shift(i) && register && width(i) >= 32 => {
            (definitions(i).1, Some(bit(dst)))
        }
        M::Shl | M::Shr | M::Sar if constant_shift(i) => (RESULT, register.then(|| bit(dst))),
        M::Imul if i.op_count() > 1 && width(i) == 32 => (F::CF | F::OF, None),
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

fn simd_reg_safe(i: &Instruction) -> bool {
    matches!(
        i.mnemonic(),
        M::Xorps
            | M::Xorpd
            | M::Pxor
            | M::Andps
            | M::Andpd
            | M::Pand
            | M::Andnps
            | M::Andnpd
            | M::Pandn
            | M::Orps
            | M::Orpd
            | M::Por
            | M::Movaps
            | M::Movapd
            | M::Movups
            | M::Movupd
            | M::Movdqa
            | M::Movdqu
            | M::Movss
            | M::Movsd
            | M::Movd
            | M::Movq
            | M::Movhlps
            | M::Movlhps
            | M::Movddup
            | M::Movsldup
            | M::Movshdup
    ) && (0..i.op_count()).all(|n| {
        i.op_kind(n) == K::Register
            && (i.op_register(n).is_xmm()
                || (matches!(i.mnemonic(), M::Movd | M::Movq) && i.op_register(n).is_gpr()))
    })
}

fn straight_line_safe(i: &Instruction) -> bool {
    if i.flow_control() != FlowControl::Next || i.has_lock_prefix() {
        return false;
    }
    if simd_reg_safe(i) {
        return true;
    }
    if may_stop(i) {
        return false;
    }
    matches!(
        i.mnemonic(),
        M::Nop
            | M::Endbr64
            | M::Endbr32
            | M::Mov
            | M::Movsx
            | M::Movzx
            | M::Movsxd
            | M::Lea
            | M::Not
            | M::Bswap
            | M::Cbw
            | M::Cwde
            | M::Cdqe
            | M::Cwd
            | M::Cdq
            | M::Cqo
            | M::Add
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
            | M::Shl
            | M::Shr
            | M::Sar
            | M::Rol
            | M::Ror
            | M::Rcl
            | M::Rcr
            | M::Bt
            | M::Bts
            | M::Btr
            | M::Btc
            | M::Bsf
            | M::Bsr
            | M::Tzcnt
            | M::Lzcnt
            | M::Popcnt
            | M::Xchg
            | M::Xadd
            | M::Cmpxchg
            | M::Cmove
            | M::Cmovne
            | M::Cmovb
            | M::Cmovae
            | M::Cmovbe
            | M::Cmova
            | M::Cmovl
            | M::Cmovge
            | M::Cmovle
            | M::Cmovg
            | M::Cmovs
            | M::Cmovns
            | M::Cmovo
            | M::Cmovno
            | M::Cmovp
            | M::Cmovnp
            | M::Sete
            | M::Setne
            | M::Setb
            | M::Setae
            | M::Setbe
            | M::Seta
            | M::Setl
            | M::Setge
            | M::Setle
            | M::Setg
            | M::Sets
            | M::Setns
            | M::Seto
            | M::Setno
            | M::Setp
            | M::Setnp
            | M::Clc
            | M::Stc
            | M::Cmc
            | M::Cld
            | M::Std
            | M::Lahf
            | M::Sahf
    ) && (0..i.op_count()).all(|n| match i.op_kind(n) {
        K::Register => i.op_register(n).is_gpr(),
        K::Memory => matches!(i.mnemonic(), M::Lea | M::Nop),
        k => matches!(
            k,
            K::Immediate8
                | K::Immediate8to16
                | K::Immediate8to32
                | K::Immediate8to64
                | K::Immediate16
                | K::Immediate32
                | K::Immediate32to64
                | K::Immediate64
        ),
    })
}

fn lines_watched(memory: &SparseMemory, at: u64, len: usize) -> bool {
    let mut cur = at;
    let mut rem = len;
    while rem > 0 {
        let off = (cur & 4095) as usize;
        let part = rem.min(4096 - off);
        let lo = off >> 6;
        let hi = (off + part - 1) >> 6;
        let mask = (!0u64 >> (63 - (hi - lo))) << lo;
        if memory
            .code_lines(cur)
            .is_none_or(|watched| watched & mask != mask)
        {
            return false;
        }
        cur = cur.wrapping_add(part as u64);
        rem -= part;
    }
    true
}

/// Peek up to 16 straight-line, non-faulting guest instructions starting at
/// `target` within `watched_pages` (sorted 4 KiB page bases already watched
/// by this unit) and return the mask of status flags in `ALL` that may be
/// observed before being unconditionally overwritten.
pub(super) fn exit_live(memory: &mut SparseMemory, watched_pages: &[u64], target: u64) -> u32 {
    const PEEK: usize = 16;
    if watched_pages.binary_search(&(target & !4095)).is_err() {
        return ALL;
    }
    let decoded = decode_path(memory, target, PEEK, u64::MAX);
    let mut live = 0u32;
    let mut killed = 0u32;
    let mut peeked = [(0u64, 0usize); PEEK];
    let mut peeked_len = 0usize;

    for ins in &decoded {
        let rip = ins.ip();
        let page = rip & !4095;
        if watched_pages.binary_search(&page).is_err()
            || ins.is_invalid()
            || ins.next_ip() <= rip
            || memory.has_instruction_probe(rip)
        {
            break;
        }
        let end_page = ins.next_ip().wrapping_sub(1) & !4095;
        if end_page != page && watched_pages.binary_search(&end_page).is_err() {
            break;
        }
        peeked[peeked_len] = (rip, ins.len());
        peeked_len += 1;

        live |= (ins.rflags_read() & ALL) & !killed;
        if !straight_line_safe(ins) {
            break;
        }
        killed |= definitions(ins).0;
        if killed == ALL {
            break;
        }
    }

    let result = live | (ALL & !killed);
    if result < ALL {
        // Ensure every peeked cache line on the watched page is covered by
        // `page.code_lines` so a guest write to those bytes invalidates this unit.
        for &(at, len) in &peeked[..peeked_len] {
            if !lines_watched(memory, at, len) {
                memory.watch_code(at, len);
            }
        }
    }
    result
}

/// Compute `(target_rip, live_in_mask)` entries for external exit targets of
/// `insns` whose live-in status flags are strictly smaller than `ALL`.
pub(super) fn exit_liveness(memory: &mut SparseMemory, insns: &[Instruction]) -> Vec<(u64, u32)> {
    if insns.is_empty() {
        return Vec::new();
    }
    let mut watched: Vec<u64> = paths(insns)
        .flat_map(|part| {
            let last = part.last().unwrap().next_ip().wrapping_sub(1);
            (part[0].ip() >> 12..=last >> 12).map(|page| page << 12)
        })
        .collect();
    watched.sort_unstable();
    watched.dedup();

    let mut targets: Vec<u64> = Vec::new();
    for (n, i) in insns.iter().enumerate() {
        if i.is_jcc_short_or_near() || i.mnemonic() == M::Jmp && i.op0_kind() == K::NearBranch64 {
            let target = i.near_branch_target();
            let internal_forward = insns[n + 1..].iter().any(|j| j.ip() == target);
            if !internal_forward && !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    let last = insns.last().unwrap();
    if !matches!(
        last.mnemonic(),
        M::Jmp | M::Call | M::Ret | M::Ldmxcsr | M::Popf | M::Popfq
    ) {
        let target = last.next_ip();
        if !targets.contains(&target) {
            targets.push(target);
        }
    }

    let mut masks = Vec::new();
    for target in targets {
        let live = exit_live(memory, &watched, target);
        if live < ALL {
            masks.push((target, live));
        }
    }
    masks
}

fn lookup_live(exit_live: &[(u64, u32)], target: u64) -> u32 {
    exit_live
        .iter()
        .find_map(|&(at, live)| (at == target).then_some(live & ALL))
        .unwrap_or(ALL)
}

fn filter_pending(pending: &[Pending], mask: u32) -> Vec<Pending> {
    pending
        .iter()
        .copied()
        .filter_map(|mut p| {
            p.owed.bits &= mask;
            (p.owed.bits != 0).then_some(p)
        })
        .collect()
}

struct Analysis<'a> {
    insns: &'a [Instruction],
    optimize: bool,
    edges: Vec<Edge>,
    out_live: Vec<u32>,
    end_live: u32,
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
    slots: Vec<u8>,
    carry: Vec<Pending>,
    changed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pending {
    owed: Owed,
    lost: bool,
}

/// Plan which bits each instruction leaves behind. `writes` are the general
/// registers each instruction changes. `exit_live` supplies optional
/// `(target_rip, live_in_mask)` hints for external exits.
pub(super) fn analyze(
    insns: &[Instruction],
    writes: &[u16],
    optimize: bool,
    exit_live: &[(u64, u32)],
) -> Plan {
    let len = insns.len();
    let mut joins = vec![false; len];
    let mut out_live = vec![ALL; len];
    let edges: Vec<Edge> = insns
        .iter()
        .enumerate()
        .map(|(n, i)| {
            if !i.is_jcc_short_or_near()
                && !(i.mnemonic() == M::Jmp && i.op0_kind() == K::NearBranch64)
            {
                return Edge::None;
            }
            match insns.iter().position(|j| j.ip() == i.near_branch_target()) {
                Some(to) if to == n + 1 && i.mnemonic() == M::Jmp => Edge::None,
                Some(to) if to > n => {
                    joins[to] = true;
                    Edge::Join(to)
                }
                Some(0) if optimize && n + 1 == len => Edge::Head,
                _ => {
                    let target = i.near_branch_target();
                    if !optimize {
                        out_live[n] = lookup_live(exit_live, target);
                    }
                    Edge::Out
                }
            }
        })
        .collect();
    let last = insns.last().unwrap();
    let end_live = if !optimize
        && edges[len - 1] != Edge::Head
        && !matches!(
            last.mnemonic(),
            M::Jmp | M::Call | M::Ret | M::Ldmxcsr | M::Popf | M::Popfq
        ) {
        lookup_live(exit_live, last.next_ip())
    } else {
        ALL
    };
    let mut a = Analysis {
        insns,
        optimize,
        edges,
        out_live,
        end_live,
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
        slots: vec![0; len],
        carry: vec![],
        changed: false,
    };
    a.liveness();
    let mut passes = 0;
    let (end, cold_end) = loop {
        // Every pass adds a slot or a bit to store, until none is missing.
        passes += 1;
        assert!(passes <= 16 * len + 32, "flag demand does not settle");
        a.changed = false;
        let end = a.walk();
        if !a.changed {
            break end;
        }
    };
    Plan {
        joins: a.joins,
        ops: a.ops,
        end,
        cold_end,
    }
}

impl Analysis<'_> {
    fn liveness(&mut self) {
        let len = self.insns.len();
        loop {
            // The edge behind a conditional exit computes its flags itself.
            (self.needed[len], self.owed[len]) = match self.edges[len - 1] {
                Edge::Head if self.insns[len - 1].mnemonic() == M::Jmp => (0, 0),
                _ if self.insns[len - 1].is_jcc_short_or_near() => (0, ALL),
                _ if matches!(
                    self.insns[len - 1].mnemonic(),
                    M::Jmp | M::Call | M::Ret | M::Ldmxcsr | M::Popf | M::Popfq
                ) =>
                {
                    (ALL, 0)
                }
                _ => (self.end_live, ALL & !self.end_live),
            };
            for n in (0..len).rev() {
                let i = &self.insns[n];
                let (mut needed, mut owed) = (self.needed[n + 1], self.owed[n + 1]);
                let taken = match self.edges[n] {
                    Edge::Join(to) => Some((self.needed[to], 0)),
                    Edge::Head => Some((self.head, ALL)),
                    // A jump out of the unit keeps live bits in FLAGS and defers
                    // dead bits (if any) to its cold fallback exit.
                    Edge::Out if i.mnemonic() == M::Jmp => {
                        Some((self.out_live[n], ALL & !self.out_live[n]))
                    }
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
                if stores(i) || i.mnemonic() == M::Pause {
                    owed |= ALL;
                }
                self.behind[n] = (needed, owed);
                self.ops[n].condition = self.fuse(n);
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
    fn fuse(&self, n: usize) -> Option<Cond> {
        let j = &self.insns[n];
        let i = &self.insns[n.checked_sub(1)?];
        let op = i.mnemonic();
        let compare = matches!(op, M::Cmp | M::Test);
        let same_reg_add_or_partial = matches!(op, M::Add | M::Sub)
            && i.op1_kind() == K::Register
            && i.op1_register().full_register() == i.op0_register().full_register()
            && !(op == M::Sub && i.op1_register() == i.op0_register());
        if self.joins[n]
            || j.op_kinds().any(|k| k == K::Memory)
            || !compare
                && (!matches!(
                    op,
                    M::Add | M::Sub | M::Inc | M::Dec | M::And | M::Or | M::Xor
                ) || width(i) < 32
                    || i.op0_kind() == K::Memory
                    || same_reg_add_or_partial)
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
        Some(cond)
    }

    /// Reserve inputs only while the definition can reach a recovery.
    /// A store can still fault after it has saved its new inputs, so its
    /// predecessor must keep its own slot through that instruction.
    fn reserve(&mut self, at: usize) -> bool {
        if self.ops[at].keep.is_some() {
            return true;
        }
        let len = self.insns.len();
        let limit = if self.edges[len - 1] == Edge::Head {
            at + len
        } else {
            len
        };
        let mut live = definitions(&self.insns[at]).1;
        let mut end = at + 1;
        let mut used = self.slots[at];
        while end < limit && live != 0 {
            let n = end % len;
            if self.joins[n] {
                break;
            }
            let i = &self.insns[n];
            live &= !definitions(i).0;
            if live == 0 && !stores(i) {
                break;
            }
            used |= self.slots[n];
            end += 1;
        }
        // A failing store must still see its own previous iteration's
        // inputs. Its new inputs would overwrite that same slot.
        if self.edges[len - 1] == Edge::Head && end == limit && live != 0 && stores(&self.insns[at])
        {
            return false;
        }
        let width = kept(&self.insns[at]);
        let mask = (1u8 << width) - 1;
        let Some(slot) = (0..=SLOTS - width).find(|s| used & (mask << s) == 0) else {
            return false;
        };
        for n in at..end {
            self.slots[n % len] |= mask << slot;
        }
        self.ops[at].keep = Some(slot);
        self.changed = true;
        true
    }

    /// Something observes bits whose inputs are gone.
    fn lose(&mut self, owed: Owed) {
        if !self.reserve(owed.at) {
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
            lost: slot.is_none()
                && (recipe(&self.insns[at]).1.is_none()
                    || constant_shift(&self.insns[at]) && bits & (F::CF | F::OF) != 0),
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
    fn walk(&mut self) -> (Vec<Owed>, Vec<Owed>) {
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
            // A fused consumer leaves the flags of its producer.
            let from = n - usize::from(self.ops[n].condition.is_some());
            self.ops[n].spare = definitions(&self.insns[from]).0 | ALL & !(needed | owed);
            let mut after = vec![];
            let mut cold_after = vec![];
            let mut cold_after_fresh = false;
            if self.ops[n].condition.is_some() {
                // The producer takes effect on the edges behind its consumer.
                let from = n - 1;
                let bits = definitions(&self.insns[from]).1;
                let own = self.pending(from, bits);
                let mut taken = 0;
                match self.edges[n] {
                    Edge::Join(to) => taken = bits & self.needed[to],
                    Edge::Out => {
                        let live = self.out_live[n];
                        if live == ALL {
                            after = self.observe(&pending);
                            // Its operands are still in the scratch registers.
                            after.push(own.owed);
                        } else {
                            let hot_pending = filter_pending(&pending, live);
                            let cold_pending = filter_pending(&pending, !live);
                            after = self.observe(&hot_pending);
                            let mut hot_own_bits = bits & live;
                            let cold_own_bits = bits & !live;
                            cold_after = self.observe(&cold_pending);
                            if cold_own_bits != 0 {
                                if after.is_empty() && hot_own_bits == 0 && !self.optimize {
                                    let mut o = own.owed;
                                    o.bits = cold_own_bits;
                                    cold_after.push(o);
                                    cold_after_fresh = true;
                                } else {
                                    let cold_own = self.pending(from, cold_own_bits);
                                    if !cold_own.lost || self.reserve(from) {
                                        let o = self.pending(from, cold_own_bits).owed;
                                        cold_after.push(o);
                                    } else {
                                        // All kept slots are full; settle in hot where NZCV is fresh.
                                        hot_own_bits |= cold_own_bits;
                                    }
                                }
                            }
                            if hot_own_bits != 0 {
                                let mut o = own.owed;
                                o.bits = hot_own_bits;
                                after.push(o);
                            }
                        }
                    }
                    Edge::Head => {
                        let mut own = own;
                        if own.lost && !self.reserve(from) {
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
                let end_settle = if n + 1 == len {
                    owed & self.end_live
                } else {
                    0
                };
                let settle = bits & (needed | self.stored[from] | end_settle);
                self.ops[n].settle = settle;
                self.ops[n].taken = taken;
                let i = &self.insns[from];
                self.ops[n].zero_branch =
                    matches!(self.ops[n].condition, Some(Cond::Eq | Cond::Ne))
                        && self.insns[n].is_jcc_short_or_near()
                        && i.op0_kind() == K::Register
                        && width(i) >= 32
                        && !(matches!(i.mnemonic(), M::Add | M::Sub) && i.op1_kind() == K::Memory)
                        && (!matches!(i.mnemonic(), M::Cmp | M::Test) || zero_test(i));
                self.ops[n].bit_branch = if !self.ops[n].zero_branch
                    && self.insns[n].is_jcc_short_or_near()
                    && i.op0_kind() == K::Register
                    && self.ops[from].keep.is_none()
                {
                    let cond = self.ops[n].condition;
                    if i.mnemonic() == M::Test
                        && !matches!(i.op1_kind(), K::Register | K::Memory)
                        && matches!(cond, Some(Cond::Eq | Cond::Ne))
                    {
                        let bits = width(i);
                        let imm = if bits == 64 {
                            i.immediate(1)
                        } else {
                            i.immediate(1) & ((1u64 << bits) - 1)
                        };
                        imm.is_power_of_two().then(|| {
                            let reg = gpr(i.op0_register());
                            (
                                (reg.shift + imm.trailing_zeros()) as u8,
                                cond == Some(Cond::Ne),
                            )
                        })
                    } else if matches!(i.mnemonic(), M::Test | M::Cmp)
                        && width(i) >= 32
                        && zero_test(i)
                    {
                        match cond {
                            Some(Cond::Mi | Cond::Lt) => Some(((width(i) - 1) as u8, true)),
                            Some(Cond::Pl | Cond::Ge) => Some(((width(i) - 1) as u8, false)),
                            _ => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let rest = bits & owed & !settle;
                if rest != 0 {
                    let mut p = self.pending(from, rest);
                    let inputs = recipe(&self.insns[from]).1.unwrap_or(0);
                    p.lost |= p.owed.slot.is_none() && self.writes[n] & inputs != 0;
                    pending.push(p);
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
                    Edge::Out if i.is_jcc_short_or_near() => {
                        let live = self.out_live[n];
                        if live == ALL {
                            after = self.observe(&pending);
                        } else {
                            let hot_pending = filter_pending(&pending, live);
                            let cold_pending = filter_pending(&pending, !live);
                            after = self.observe(&hot_pending);
                            cold_after = self.observe(&cold_pending);
                        }
                    }
                    Edge::Out if i.mnemonic() == M::Jmp => {
                        let live = self.out_live[n];
                        if live < ALL {
                            let cold_pending = filter_pending(&pending, !live);
                            cold_after = self.observe(&cold_pending);
                        }
                    }
                    Edge::Head => {
                        after = self.observe(&pending);
                        self.repeat(&pending);
                    }
                    _ if stores(i) || i.mnemonic() == M::Pause => after = self.observe(&pending),
                    _ => {}
                }
            }
            self.ops[n].after = after;
            self.ops[n].cold_after = cold_after;
            self.ops[n].cold_after_fresh = cold_after_fresh;
        }
        if self.end_live == ALL {
            (self.observe(&pending), vec![])
        } else {
            let hot_pending = filter_pending(&pending, self.end_live);
            let cold_pending = filter_pending(&pending, !self.end_live);
            (self.observe(&hot_pending), self.observe(&cold_pending))
        }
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

    pub fn keep_result(&mut self, z: Reg) {
        if let Some(slot) = self.keep.take() {
            self.hold(slot, z);
        }
    }

    pub fn keep_inputs(&mut self, i: &Instruction, x: Reg, y: Reg) {
        if let Some(slot) = self.keep.take() {
            self.hold(slot, x);
            if kept(i) == 2 {
                self.hold(slot + 1, y);
            }
        }
    }

    /// Emit the instruction in its architectural destination and leave at
    /// most NZCV. An observer of its flags computes them from the inputs.
    pub fn fast_alu(&mut self, i: &Instruction, set: bool, discard_z: bool, eq_only: bool) {
        let op = i.mnemonic();
        let bits = width(i);
        let size = if bits == 64 { X } else { W };
        let compare = matches!(op, M::Cmp | M::Test);
        let short = alu_immediate(i);
        let arithmetic = matches!(op, M::Add | M::Sub | M::Cmp | M::Inc | M::Dec);
        if compare && !set && self.keep.is_none() && !i.op_kinds().any(|k| k == K::Memory) {
            return;
        }
        // Narrow `test r8/r16, r8/r16|imm` and `cmp r8/r16, 0` fused with `jz`/`jnz`:
        // test the in-place register bits directly with `tst w_pinned, #mask`,
        // avoiding `ubfx` extraction and preserving `x6` (`Reuse::guard`).
        if set && discard_z && self.keep.is_none() && bits < 32 && i.op0_kind() == K::Register {
            let reg = gpr(i.op0_register());
            let lane_mask = (1u64 << reg.bits) - 1;
            let mask = if (op == M::Test || (op == M::Cmp && eq_only)) && zero_test(i) {
                Some(lane_mask << reg.shift)
            } else if op == M::Test && !matches!(i.op1_kind(), K::Register | K::Memory) {
                let raw = i.immediate(1) & lane_mask;
                (raw != 0).then_some(raw << reg.shift)
            } else {
                None
            };
            if let Some(mask) = mask
                && a::bitmask(W, mask).is_some()
            {
                self.a.emit(a::tst_imm(W, abi::pinned(reg.index), mask));
                return;
            }
        }
        // `xor r, r` / `sub r, r` with dead flags: break false read dependency.
        if !set
            && self.keep.is_none()
            && matches!(op, M::Xor | M::Sub)
            && i.op0_kind() == K::Register
            && i.op1_kind() == K::Register
            && i.op0_register() == i.op1_register()
            && width(i) >= 32
        {
            let x = abi::pinned(gpr(i.op0_register()).index);
            self.a.emit(a::movz(size, x, 0, 0));
            return;
        }
        let x = self.alu_input(i, 0, true);
        // A fused select can use x2. Keep the comparison result in x6 only
        // when an immediate observer reads it; otherwise target ZR so x6
        // (`Reuse::guard`) survives across fused comparisons.
        let z = if compare {
            if discard_z { Reg::ZR } else { r(6) }
        } else {
            x
        };
        let sub = matches!(op, M::Sub | M::Dec | M::Cmp);
        if let Some((v, shift)) = short {
            self.keep_inputs(i, x, r(1));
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
        if self.keep.is_none()
            && let Some((v, shift)) = neg_alu_immediate(i)
        {
            if !set && matches!(op, M::Add | M::Sub) {
                let f = if op == M::Add { a::sub_imm } else { a::add_imm };
                self.a.emit(f(size, x, x, v, shift));
                return;
            }
            if set && op == M::Cmp && discard_z {
                // `ADDS ZR, x, #k` sets identical N, Z, C, V to `SUBS ZR, x, #-k`
                // for all `1 <= k < 2^24` (and `discard_z` guarantees AF/PF are dead).
                self.a.emit(a::adds_imm(size, Reg::ZR, x, v, shift));
                return;
            }
        }
        let mask = if !arithmetic && !matches!(i.op1_kind(), K::Register | K::Memory) {
            let value = i.immediate(1);
            let mask = if size == W {
                value as u32 as u64
            } else {
                value
            };
            a::bitmask(size, mask).map(|_| mask)
        } else {
            None
        };
        if let Some(mask) = mask {
            let emit = match op {
                M::And | M::Test if set => a::ands_imm,
                M::And | M::Test => a::and_imm,
                M::Or => a::orr_imm,
                _ => a::eor_imm,
            };
            self.a.emit(emit(size, z, x, mask));
        } else {
            let y = if op == M::Test && i.op0_kind() == K::Register && zero_test(i) {
                x
            } else {
                self.alu_input(i, 1, true)
            };
            if arithmetic {
                self.keep_inputs(i, x, y);
            }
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
            if !compare || set || op == M::Test && self.keep.is_some() {
                self.a.emit(f(size, z, x, y, Lsl, 0));
            }
        }
        if set && matches!(op, M::Or | M::Xor) {
            self.a.emit(a::ands(size, Reg::ZR, z, z, Lsl, 0));
        }
        self.keep_result(z);
    }

    /// Compute what a cold observer needs. Nothing but FLAGS and scratch
    /// registers change. `fresh` is a fused producer directly before it,
    /// whether it has set NZCV, and whether the arm guarantees `ZF == 1`.
    pub fn settle(
        &mut self,
        insns: &[Instruction],
        owed: &[Owed],
        fresh: Option<(usize, bool, bool)>,
    ) {
        let set = fresh.is_some_and(|f| f.1);
        let known_zero = fresh.is_some_and(|f| f.2);
        let fresh = |o: &Owed| fresh.is_some_and(|f| f.0 == o.at) && !o.carried;
        // The bits beside those of each definition belong to another one.
        self.spare = 0;
        for o in owed.iter().filter(|o| fresh(o)) {
            self.compute_branch(&insns[o.at], o.bits, set, known_zero);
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

    /// Settle the flags of a fused branch producer, using constant flag
    /// emission when the arm guarantees `ZF == 1` and all defined flags are
    /// determined by `ZF == 1`.
    pub fn compute_branch(&mut self, i: &Instruction, bits: u32, fresh: bool, known_zero: bool) {
        if known_zero
            && matches!(
                i.mnemonic(),
                M::Cmp | M::Sub | M::Test | M::And | M::Or | M::Xor | M::Dec | M::Inc
            )
        {
            self.settle_zero(i.mnemonic(), bits);
        } else {
            self.compute(i, bits, None, fresh);
        }
    }

    /// `fresh` says that NZCV and the operands of a fused producer are still
    /// in place.
    pub fn compute(&mut self, i: &Instruction, bits: u32, slot: Option<u8>, fresh: bool) {
        let op = i.mnemonic();
        let bits_wide = width(i);
        let size = if bits_wide == 64 { X } else { W };
        self.want = bits;
        self.keep = None;
        let slot = slot.map(|s| a::VReg::new(KEPT.start + s));
        let short = alu_immediate(i);
        if let Some(v) = slot {
            if op == M::Imul {
                self.a.emit(a::fmov_from_v(X, r(2), v));
                return self.product_flags();
            }
            if constant_shift(i) && bits_wide >= 32 && i.op0_kind() == K::Register {
                self.a.emit(a::fmov_from_v(X, r(0), v));
                let count = i.immediate(1) as u32 & (bits_wide - 1);
                return self.shift_result(op, bits_wide, count, r(0), r(2));
            }
        }
        if slot.is_none() && i.op0_kind() == K::Register && bits_wide >= 32 && zero_test(i) {
            // A direct zero branch needs neither a result nor NZCV.
            let z = abi::pinned(gpr(i.op0_register()).index);
            return self.logic_flags(op, bits_wide, z, fresh && op == M::Test);
        }
        if fresh && matches!(op, M::Cmp | M::Test) {
            let input = |n| Self::alu_register(i, n, true);
            return self.alu_flags(op, bits_wide, [input(0), input(1), r(6)], short);
        }
        if fresh && matches!(op, M::And | M::Or | M::Xor) {
            let z = abi::pinned(gpr(i.op0_register()).index);
            return self.logic_flags(op, bits_wide, z, true);
        }
        let x = match op {
            M::Cmp | M::Test if slot.is_none() => self.alu_input(i, 0, false),
            M::And | M::Or | M::Xor | M::Test | M::Shl | M::Shr | M::Sar => {
                let z = if let Some(v) = slot {
                    self.a.emit(a::fmov_from_v(X, r(0), v));
                    r(0)
                } else {
                    self.alu_input(i, 0, false)
                };
                return self.logic_flags(op, bits_wide, z, false);
            }
            M::Neg => {
                match slot {
                    Some(v) => self.a.emit(a::fmov_from_v(X, r(1), v)),
                    None => {
                        self.read(gpr(i.op0_register()), r(1));
                        self.a.emit(a::sub(size, r(1), Reg::ZR, r(1), Lsl, 0));
                    }
                }
                return self.alu_operand(M::Sub, bits_wide, [Reg::ZR, r(1), r(2)], None);
            }
            _ => {
                if let Some(v) = slot {
                    self.a.emit(a::fmov_from_v(X, r(0), v));
                }
                r(0)
            }
        };
        let y = if short.is_some() {
            r(1)
        } else if let Some(v) = slot.filter(|_| kept(i) == 2) {
            self.a
                .emit(a::fmov_from_v(X, r(1), a::VReg::new(v.number() as u8 + 1)));
            r(1)
        } else if fresh {
            Self::alu_register(i, 1, true)
        } else {
            self.alu_input(i, 1, false)
        };
        if slot.is_none() && matches!(op, M::Add | M::Sub | M::Inc | M::Dec) {
            if fresh && bits & F::AF == 0 {
                let z = abi::pinned(gpr(i.op0_register()).index);
                return self.alu_flags(op, bits_wide, [x, y, z], short);
            }
            if op == M::Sub && i.op1_register() == i.op0_register() {
                return self.alu_operand(op, bits_wide, [Reg::ZR, Reg::ZR, r(2)], None);
            }
            // The result and the operand give the old destination.
            let add = matches!(op, M::Add | M::Inc);
            let z = self.alu_input(i, 0, false);
            if let Some((v, shift)) = short {
                let undo = if add { a::sub_imm } else { a::add_imm };
                self.a.emit(undo(size, x, z, v, shift));
            } else {
                let undo = if add { a::sub } else { a::add };
                self.a.emit(undo(size, x, z, y, Lsl, 0));
            }
            if fresh {
                return self.alu_flags(op, bits_wide, [x, y, z], short);
            }
        }
        self.alu_operand(op, bits_wide, [x, y, r(2)], short);
    }
}
