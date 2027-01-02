//! Bounds on the addresses of one unit, from the registers at its entry.
//!
//! An address is the sum of at most two entry registers and an interval. A
//! loop entry also bounds the iterations its fuel can pay for, and with them
//! how far a stepping register moves. Where the interval fits the guard
//! behind the aperture, its lowest address answers for all others: an
//! address past the aperture faults in the guard, and recovery looks it up.
use super::{
    abi::{self, EA, FUEL, imm, r},
    lower::Lower,
    tier1::{Proof, stack_delta},
};
use crate::{
    encode::{self as a, Cond, Reg, Shift::Lsl, Size::X},
    policy::worker::COMPUTATION_SLICE,
    translate::front::amd64::{Instruction, K, M, R, addr32, gpr, width},
};

const RSP: u8 = 4;
/// Intervals stay far from the ends of `i64`, so sums of a few are exact.
const LIMIT: i64 = 1 << 48;
const WIDEST: i64 = 16;

/// `base + (index << shift) + n` for some `n` in `low..=high`, modulo 2^64.
/// The registers are those at the entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sum {
    base: Option<u8>,
    index: Option<(u8, u32)>,
    low: i64,
    high: i64,
}

impl Sum {
    fn range(low: i64, high: i64) -> Option<Self> {
        (low <= high && low > -LIMIT && high < LIMIT).then_some(Self {
            base: None,
            index: None,
            low,
            high,
        })
    }

    fn entry(reg: u8) -> Self {
        Self {
            base: Some(reg),
            index: None,
            low: 0,
            high: 0,
        }
    }

    fn with_range(self, low: i64, high: i64) -> Option<Self> {
        Some(Self {
            base: self.base,
            index: self.index,
            ..Self::range(low, high)?
        })
    }

    fn offset(self, by: i64) -> Option<Self> {
        self.with_range(self.low.checked_add(by)?, self.high.checked_add(by)?)
    }

    fn constant(self) -> bool {
        self.base.is_none() && self.index.is_none()
    }

    fn same_registers(self, other: Self) -> bool {
        (self.base, self.index) == (other.base, other.index)
    }

    fn scaled(self, shift: u32) -> Option<Self> {
        let index = match (self.base, self.index) {
            _ if shift == 0 => return Some(self),
            (None, None) => None,
            (Some(reg), None) => Some((reg, shift)),
            // A longer chain of scales loses the register altogether.
            (None, Some((reg, by))) if by + shift < 64 => Some((reg, by + shift)),
            _ => return None,
        };
        Some(Self {
            base: None,
            index,
            ..Self::range(self.low << shift, self.high << shift)?
        })
    }

    fn plus(self, other: Self) -> Option<Self> {
        let mut terms = [self.base, other.base]
            .into_iter()
            .flatten()
            .map(|reg| (reg, 0))
            .chain([self.index, other.index].into_iter().flatten());
        let pair = (terms.next(), terms.next());
        if terms.next().is_some() {
            return None;
        }
        let (base, index) = match pair {
            (None, _) => (None, None),
            (Some((reg, 0)), index) => (Some(reg), index),
            (index, None) => (None, index),
            _ => return None,
        };
        Some(Self {
            base,
            index,
            ..Self::range(self.low + other.low, self.high + other.high)?
        })
    }

    /// Cover both sides of a join.
    fn join(self, other: Self) -> Option<Self> {
        self.same_registers(other)
            .then(|| self.with_range(self.low.min(other.low), self.high.max(other.high)))?
    }

    fn uses(self, reg: u8) -> bool {
        self.base == Some(reg) || self.index.is_some_and(|(index, _)| index == reg)
    }

    fn uses_any(self, mask: u16) -> bool {
        self.base.is_some_and(|b| mask & (1u16 << b) != 0)
            || self
                .index
                .is_some_and(|(index, _)| mask & (1u16 << index) != 0)
    }

    fn reg_mask(self) -> u16 {
        let mut mask = 0u16;
        if let Some(b) = self.base {
            mask |= 1u16 << b;
        }
        if let Some((index, _)) = self.index {
            mask |= 1u16 << index;
        }
        mask
    }
}

/// The distance by which an instruction moves a register of `bits` bits.
fn step(i: &Instruction) -> Option<(i64, u32)> {
    let dst = i.op0_register();
    if i.op0_kind() != K::Register || !dst.is_gpr32() && !dst.is_gpr64() {
        return None;
    }
    let constant = || {
        (i.op_count() == 2 && !matches!(i.op1_kind(), K::Register | K::Memory)).then(|| {
            if dst.is_gpr32() {
                i64::from(i.immediate(1) as i32)
            } else {
                i.immediate(1) as i64
            }
        })
    };
    let by = match i.mnemonic() {
        M::Inc => 1,
        M::Dec => -1,
        M::Add => constant()?,
        M::Sub => constant()?.checked_neg()?,
        M::Lea if dst.is_gpr64() && i.memory_base() == dst && i.memory_index() == R::None => {
            i.memory_displacement64() as i64
        }
        _ => return None,
    };
    Some((by, gpr(dst).bits))
}

type Registers = [Option<Sum>; 16];

struct Walk {
    /// How far a dword register ascends. Without a wrap it stays a sum.
    narrow: [Option<i64>; 16],
    head: Registers,
}

impl Walk {
    /// `turns` bounds the iterations. A unit that runs once has none, and
    /// its registers start from their entry values alone.
    fn new(insns: &[Instruction], writes: &[u16], turns: u64) -> Self {
        let mut walk = Self {
            narrow: [None; 16],
            head: std::array::from_fn(|reg| Some(Sum::entry(reg as u8))),
        };
        if turns == 0 {
            return walk;
        }
        // RSP has to be back at its entry value for the next iteration.
        if insns.iter().try_fold(0, |delta, i| stack_delta(i, delta)) != Some(0) {
            walk.head[usize::from(RSP)] = None;
        }
        for reg in (0..16u8).filter(|&reg| reg != RSP) {
            let (mut down, mut up, mut wide) = (0i64, 0i64, true);
            let steps = insns
                .iter()
                .zip(writes)
                .filter(|(_, w)| **w & 1 << reg != 0);
            let known = steps.into_iter().try_for_each(|(i, _)| {
                let (by, bits) =
                    step(i).filter(|_| gpr(i.op0_register()).index == usize::from(reg))?;
                wide &= bits == 64;
                if by < 0 {
                    down = down.checked_add(by)?;
                } else {
                    up = up.checked_add(by)?;
                }
                Some(())
            });
            let range = known.and_then(|()| {
                let turns = i64::try_from(turns).ok()?;
                Some((down.checked_mul(turns)?, up.checked_mul(turns)?))
            });
            walk.head[usize::from(reg)] = range.and_then(|(low, high)| {
                if !wide {
                    // A descending dword ends by wrapping, which no guard
                    // on its first value can tell from the loop's exit.
                    if low != 0 {
                        return None;
                    }
                    walk.narrow[usize::from(reg)] = Some(high);
                }
                Sum::entry(reg).with_range(low, high)
            });
        }
        walk
    }

    fn read(&self, regs: &Registers, reg: R) -> Option<Sum> {
        if reg.is_gpr64() {
            return regs[gpr(reg).index];
        }
        if !reg.is_gpr32() {
            return None;
        }
        // The low half equals the register if its upper half is zero.
        regs[gpr(reg).index].filter(|sum| {
            sum.low >= 0
                && if sum.constant() {
                    sum.high <= u32::MAX.into()
                } else {
                    sum.index.is_none()
                        && self.narrow[usize::from(sum.base.unwrap())]
                            .is_some_and(|up| sum.high <= up)
                }
        })
    }

    fn address(&self, regs: &Registers, i: &Instruction) -> Option<Sum> {
        if addr32(i) || matches!(i.memory_segment(), R::FS | R::GS) {
            return None;
        }
        let disp = i.memory_displacement64() as i64;
        if i.is_ip_rel_memory_operand() {
            return Sum::range(disp, disp);
        }
        let mut sum = Sum::range(disp, disp)?;
        if i.memory_base() != R::None {
            sum = sum.plus(self.read(regs, i.memory_base())?)?;
        }
        if i.memory_index() != R::None {
            let index = self.read(regs, i.memory_index())?;
            sum = sum.plus(index.scaled(i.memory_index_scale().trailing_zeros())?)?;
        }
        Some(sum)
    }

    /// The value an instruction leaves in its whole first operand.
    fn result(&self, regs: &Registers, i: &Instruction) -> Option<Sum> {
        let dst = i.op0_register();
        if i.op0_kind() != K::Register || !dst.is_gpr32() && !dst.is_gpr64() {
            return None;
        }
        let bits = gpr(dst).bits;
        let most = if bits == 32 {
            i64::from(u32::MAX)
        } else {
            i64::MAX
        };
        let old = self.read(regs, dst);
        let constant = old.filter(|old| old.constant() && old.low >= 0);
        let immediate = || {
            let value = i.immediate(1);
            if bits == 32 {
                i64::from(value as u32)
            } else {
                value as i64
            }
        };
        let plain = i.op_count() == 2 && !matches!(i.op1_kind(), K::Register | K::Memory);
        if let Some((by, _)) = step(i) {
            let index = gpr(dst).index;
            let sum = regs[index]?.offset(by)?;
            // A dword that only ascends cannot wrap past its guard.
            let own = self.narrow[index]
                .is_some_and(|up| sum.same_registers(Sum::entry(index as u8)) && sum.high <= up);
            let small = constant.is_some() && sum.low >= 0 && sum.high <= most;
            return (bits == 64 || own || small).then_some(sum);
        }
        match i.mnemonic() {
            M::Xor | M::Sub if i.op1_kind() == K::Register && i.op1_register() == dst => {
                Sum::range(0, 0)
            }
            M::Mov if i.op1_kind() == K::Register => self.read(regs, i.op1_register()),
            M::Mov if plain => Sum::range(immediate(), immediate()),
            M::Movzx => {
                let bits = match i.op1_kind() {
                    K::Memory => i.memory_size().size() as u32 * 8,
                    _ => gpr(i.op1_register()).bits,
                };
                Sum::range(0, (1 << bits) - 1)
            }
            M::And if plain && immediate() >= 0 => {
                let high = constant.map_or(i64::MAX, |old| old.high);
                Sum::range(0, high.min(immediate()))
            }
            M::Shr if plain => {
                let by = i.immediate(1) as u32 & (bits - 1);
                match constant {
                    Some(old) => Sum::range(old.low >> by, old.high >> by),
                    None if by != 0 => {
                        Sum::range(0, (most as u64 >> (by - u32::from(bits == 64))) as i64)
                    }
                    None => None,
                }
            }
            M::Shl if plain => {
                let by = i.immediate(1) as u32 & (bits - 1);
                constant
                    .filter(|old| old.high <= most >> by)
                    .and_then(|old| Sum::range(old.low << by, old.high << by))
            }
            M::Lea if bits == 64 => self.address(regs, i),
            M::Add if bits == 64 && i.op1_kind() == K::Register => {
                old?.plus(self.read(regs, i.op1_register())?)
            }
            _ => None,
        }
    }

    /// The address of every explicit operand, where it is known.
    fn operands(&self, insns: &[Instruction], writes: &[u16], optimize: bool) -> Vec<Option<Sum>> {
        let mut regs = Some(self.head);
        let mut joins: Vec<Option<Registers>> = vec![None; insns.len()];
        let mut found = Vec::with_capacity(insns.len());
        for (n, i) in insns.iter().enumerate() {
            regs = merge(regs, joins[n], optimize);
            // Nothing in this unit reaches the instruction.
            let Some(mut now) = regs else {
                found.push(None);
                continue;
            };
            let access_mem = explicit(i)
                || (stack_branch_mem(i)
                    && !(i.mnemonic() == M::Pop
                        && (matches!(i.memory_base(), R::RSP | R::ESP)
                            || matches!(i.memory_index(), R::RSP | R::ESP))));
            found.push(access_mem.then(|| self.address(&now, i)).flatten());
            let mut result = self.result(&now, i);
            let stack = now[usize::from(RSP)]
                .filter(|sum| sum.same_registers(Sum::entry(RSP)) && sum.low == sum.high)
                .and_then(|sum| stack_delta(i, sum.low))
                .and_then(|delta| Sum::entry(RSP).offset(delta));
            for (reg, value) in now.iter_mut().enumerate() {
                if writes[n] & 1 << reg == 0 {
                    continue;
                }
                let named = i.op0_kind() == K::Register && gpr(i.op0_register()).index == reg;
                *value = if reg == usize::from(RSP) {
                    stack
                } else if named {
                    result.take()
                } else {
                    None
                };
            }
            let jump = i.mnemonic() == M::Jmp;
            if (jump || i.is_jcc_short_or_near())
                && i.op0_kind() == K::NearBranch64
                && let Some(to) = insns
                    .iter()
                    .position(|j| j.ip() == i.near_branch_target())
                    .filter(|&to| to > n)
            {
                joins[to] = merge(joins[to], Some(now), optimize);
            }
            regs = (!jump).then_some(now);
        }
        found
    }
}

fn merge(a: Option<Registers>, b: Option<Registers>, optimize: bool) -> Option<Registers> {
    let (Some(a), Some(b)) = (a, b) else {
        return a.or(b);
    };
    // A Tier 1 guard must not test a lower address from an untaken arm.
    Some(std::array::from_fn(|n| {
        let (left, right) = (a[n]?, b[n]?);
        if !optimize && left.low != right.low {
            return None;
        }
        left.join(right)
    }))
}

/// Whether the memory operand alone decides what the instruction accesses.
pub(super) fn explicit(i: &Instruction) -> bool {
    !matches!(
        i.mnemonic(),
        M::Lea | M::Bt | M::Bts | M::Btr | M::Btc | M::Push | M::Pop | M::Call | M::Jmp
    ) && !i.is_string_instruction()
        && i.op_kinds().any(|k| k == K::Memory)
        && matches!(i.memory_size().size(), 1..=16)
}

/// Explicit memory operand of a stack or indirect branch instruction (`Call`,
/// `Jmp`, `Push`, `Pop`), separate from its implicit `RSP` stack slot.
fn stack_branch_mem(i: &Instruction) -> bool {
    matches!(i.mnemonic(), M::Call | M::Jmp | M::Push | M::Pop)
        && i.op_kinds().any(|k| k == K::Memory)
        && matches!(i.memory_size().size(), 1..=16)
}

/// The instructions that every run of a unit reaches unless one faults.
/// Each takes its turn in order, so a branch hides what it can skip, and
/// one that can leave the unit hides everything behind it.
pub(super) fn certain(insns: &[Instruction]) -> Vec<bool> {
    let mut hidden = 0;
    let mut reached = Vec::with_capacity(insns.len());
    for (n, i) in insns.iter().enumerate() {
        reached.push(n >= hidden);
        let direct = i.op0_kind() == K::NearBranch64;
        let to = match i.mnemonic() {
            M::Jmp if direct => Some(i.near_branch_target()),
            _ if i.is_jcc_short_or_near() => Some(i.near_branch_target()),
            // A predicted target or return address can turn out wrong.
            M::Jmp | M::Ret => None,
            M::Call if !direct => None,
            _ => continue,
        };
        let to = to.and_then(|pc| insns.iter().position(|j| j.ip() == pc));
        hidden = hidden.max(to.filter(|&to| to > n).unwrap_or(insns.len()));
    }
    reached
}

struct Operand {
    at: usize,
    sum: Sum,
    /// One past the last byte, from the same registers.
    end: i64,
}

/// Mark the operands that one guard covers and return those guards. The
/// stack guard covers operands relative to RSP. Other guards can cover a
/// loop or several accesses with the same base and index. Without a loop, a
/// guard only tests an address that every run uses. Otherwise a pointer on
/// the path not taken could cost the unit its proofs.
pub(super) fn prove(
    l: &Lower<'_>,
    insns: &[Instruction],
    writes: &[u16],
    optimize: bool,
    reached: Option<&[bool]>,
    policy: super::tier1::GuardPolicy,
    proof: &mut Proof,
) -> Option<Guards> {
    let window = l.window?;
    let slack = (window.guard_end - window.width) as i64;
    let open = |n: usize| {
        explicit(&insns[n]) && !proof.elide[n]
            || stack_branch_mem(&insns[n]) && !proof.operand_elide[n]
    };
    if slack == 0 || !(0..insns.len()).any(open) {
        return None;
    }
    let fuel = if optimize {
        COMPUTATION_SLICE.into()
    } else {
        0
    };
    let turns = fuel / insns.len() as u64;
    let walk = Walk::new(insns, writes, turns);
    let required = |at: usize| reached.is_none_or(|r| r[at]);
    let mut operands = Vec::new();
    for (at, sum) in walk
        .operands(insns, writes, optimize)
        .into_iter()
        .enumerate()
    {
        let stack_branch = stack_branch_mem(&insns[at]);
        let already = if stack_branch {
            proof.operand_elide[at]
        } else {
            proof.elide[at]
        };
        let Some(sum) = sum.filter(|_| !already) else {
            continue;
        };
        // No native access is wider, whatever size the operand states.
        let end = sum.high + WIDEST;
        if stack_branch && (sum.uses(RSP) || sum.index.is_some() || sum.low < 0 || end > slack) {
            continue;
        }
        if sum.constant() {
            let base = window.base as i128;
            let covered =
                i128::from(sum.low) >= base && i128::from(end) <= base + window.guard_end as i128;
            if stack_branch {
                proof.operand_elide[at] = covered;
            } else {
                proof.elide[at] = covered;
            }
        } else if sum.uses_any(policy.rejected_regs) || end - sum.low > slack {
            continue;
        } else if !stack_branch
            && policy.allows_stack()
            && sum.same_registers(Sum::entry(RSP))
            && required(at)
            && proof.cover(sum.low, end, optimize)
        {
            proof.elide[at] = true;
        } else {
            operands.push(Operand { at, sum, end });
        }
    }
    operands.sort_by_key(|o| (o.sum.base, o.sum.index, o.sum.low));
    let mut lowest: Vec<Sum> = Vec::new();
    let mut rest = operands.as_slice();
    while let Some((first, others)) = rest.split_first() {
        if !required(first.at) {
            rest = others;
            continue;
        }
        let sum = first.sum;
        let count = rest
            .iter()
            .take_while(|o| sum.same_registers(o.sum) && o.end - sum.low <= slack)
            .count();
        let (covered, next) = rest.split_at(count);
        if optimize || count > 1 {
            // A base just below its fields answers for them without an add.
            let bare = window.base == 0
                && sum.index.is_none()
                && (0..4096).contains(&sum.low)
                && covered.iter().all(|o| o.end <= slack);
            lowest.push(if bare { Sum { low: 0, ..sum } } else { sum });
            for o in covered {
                if stack_branch_mem(&insns[o.at]) {
                    proof.operand_elide[o.at] = true;
                } else {
                    proof.elide[o.at] = true;
                }
            }
            if bare {
                for o in &operands {
                    if o.sum.base == sum.base
                        && o.sum.index.is_none()
                        && o.sum.low >= 0
                        && o.end <= slack
                    {
                        if stack_branch_mem(&insns[o.at]) {
                            proof.operand_elide[o.at] = true;
                        } else {
                            proof.elide[o.at] = true;
                        }
                    }
                }
            }
        }
        rest = next;
    }
    let steps = |reg: u8| {
        lowest.iter().any(|sum| sum.uses(reg))
            && walk.head[usize::from(reg)] != Some(Sum::entry(reg))
    };
    Some(Guards {
        fuel: (0..16).any(steps).then_some(fuel),
        narrow: (0..16u8)
            .filter(|&reg| lowest.iter().any(|sum| sum.uses(reg)))
            .filter_map(|reg| Some((reg, walk.narrow[usize::from(reg)]?)))
            .collect(),
        lowest,
    })
}

/// Prove mid-unit base registers that are dereferenced at least twice across
/// intervening memory accesses or control-flow joins where single-register
/// guard reuse (`x6`) would otherwise thrash. Returns the base register to
/// guard immediately before instruction `n`, if any, and marks all dominated
/// accesses in that live range as aperture-elided.
pub(super) fn prove_mid(
    l: &Lower<'_>,
    insns: &[Instruction],
    writes: &[u16],
    plan: &super::flags::Plan,
    policy: super::tier1::GuardPolicy,
    proof: &mut Proof,
) -> Vec<Option<u8>> {
    let mut guards = vec![None; insns.len()];
    let Some(window) = l.window else {
        return guards;
    };
    let slack = (window.guard_end - window.width) as i64;
    if slack <= WIDEST {
        return guards;
    }
    let base_only = |i: &Instruction| -> Option<u8> {
        if !(explicit(i) || stack_branch_mem(i))
            || i.mnemonic() == M::Nop
            || addr32(i)
            || matches!(i.memory_segment(), R::FS | R::GS)
            || !i.memory_base().is_gpr64()
            || i.memory_index() != R::None
        {
            return None;
        }
        let reg = gpr(i.memory_base()).index as u8;
        if reg == RSP || !policy.allows_reg(reg) {
            return None;
        }
        let disp = i.memory_displacement64() as i64;
        (disp >= 0 && disp + WIDEST <= slack).then_some(reg)
    };
    let clobbers_x6 = |idx: usize| -> bool {
        let i = &insns[idx];
        let cmp_clobbers = matches!(i.mnemonic(), M::Cmp | M::Test)
            && (plan.ops.get(idx + 1).is_some_and(|next| {
                next.compare_needs_z(
                    i.mnemonic(),
                    idx,
                    width(i),
                    plan.ops[idx].keep,
                    insns[idx + 1].is_jcc_short_or_near(),
                )
            }) || (i.mnemonic() == M::Test
                && plan.ops[idx].write == 0
                && plan.ops[idx].keep.is_some()));
        cmp_clobbers
            || matches!(
                i.mnemonic(),
                M::Push
                    | M::Pop
                    | M::Call
                    | M::Leave
                    | M::Pause
                    | M::Cmpxchg16b
                    | M::Crc32
                    | M::Shld
                    | M::Shrd
            )
            || i.is_string_instruction()
            || (i.mnemonic() == M::Lea
                && super::flags::immediate((i.memory_displacement64() as i64).unsigned_abs())
                    .is_none())
            || matches!(i.memory_segment(), R::FS | R::GS)
    };
    let branch_target: Vec<Option<usize>> = insns
        .iter()
        .enumerate()
        .map(|(n, i)| {
            ((i.mnemonic() == M::Jmp || i.is_jcc_short_or_near())
                && i.op0_kind() == K::NearBranch64)
                .then(|| {
                    insns
                        .iter()
                        .position(|j| j.ip() == i.near_branch_target())
                        .filter(|&to| to > n)
                })
                .flatten()
        })
        .collect();
    let mut bypass = vec![false; insns.len()];
    let mut covered = Vec::new();
    for first in 0..insns.len() {
        let first_elided = if stack_branch_mem(&insns[first]) {
            proof.operand_elide[first]
        } else {
            proof.elide[first]
        };
        if first_elided || matches!(insns[first].mnemonic(), M::Jmp | M::Ret) {
            continue;
        }
        let Some(reg) = base_only(&insns[first]) else {
            continue;
        };
        if writes[first] & (1 << reg) != 0 {
            continue;
        }
        bypass.fill(false);
        for &to in branch_target[..first].iter().flatten() {
            if to > first {
                bypass[to] = true;
            }
        }
        covered.clear();
        for k in (first + 1)..insns.len() {
            if writes[k - 1] & (1 << reg) != 0 {
                break;
            }
            // A stitched trace can continue past a matched `RET` straight into
            // the caller; never let a bypassed branch cross a `RET` boundary.
            if matches!(insns[k].mnemonic(), M::Ret) {
                break;
            }
            if bypass[k] {
                if insns[k].mnemonic() != M::Jmp && k + 1 < insns.len() {
                    bypass[k + 1] = true;
                }
                if let Some(to) = branch_target[k] {
                    bypass[to] = true;
                }
                continue;
            }
            let k_elided = if stack_branch_mem(&insns[k]) {
                proof.operand_elide[k]
            } else {
                proof.elide[k]
            };
            if !k_elided && base_only(&insns[k]) == Some(reg) {
                covered.push(k);
            }
            if matches!(insns[k].mnemonic(), M::Jmp) {
                break;
            }
        }
        let Some(&last) = covered.last() else {
            continue;
        };
        let thrashes = clobbers_x6(first)
            || ((first + 1)..=last).any(|j| {
                plan.joins[j]
                    || (j < last
                        && (clobbers_x6(j)
                            || (!covered.contains(&j)
                                && ((explicit(&insns[j]) && insns[j].mnemonic() != M::Nop)
                                    || stack_branch_mem(&insns[j])))))
            });
        if thrashes {
            guards[first] = Some(reg);
            if stack_branch_mem(&insns[first]) {
                proof.operand_elide[first] = true;
            } else {
                proof.elide[first] = true;
            }
            for &k in &covered {
                if stack_branch_mem(&insns[k]) {
                    proof.operand_elide[k] = true;
                } else {
                    proof.elide[k] = true;
                }
            }
        }
    }
    guards
}

/// What a loop has to check before its first iteration.
pub(super) struct Guards {
    fuel: Option<u64>,
    narrow: Vec<(u8, i64)>,
    lowest: Vec<Sum>,
}

impl Guards {
    /// Bitmask of guest GPRs checked by entry aperture guards in this unit.
    pub fn reg_mask(&self) -> u16 {
        self.lowest
            .iter()
            .fold(0u16, |mask, sum| mask | sum.reg_mask())
    }

    pub fn emit(&self, l: &mut Lower<'_>) {
        if let Some(fuel) = self.fuel {
            imm(&mut l.a, r(4), fuel);
            l.a.emit(a::cmp(X, FUEL, r(4), Lsl, 0));
            l.a.b_cond(Cond::Hi, l.slow);
        }
        for &(reg, up) in &self.narrow {
            imm(&mut l.a, r(6), up as u64);
            // The first value has to be a dword as well. Otherwise the sum
            // can wrap, and the first write would change the address.
            let reg = abi::pinned(reg.into());
            l.a.emit_all(&[
                a::add(X, r(6), reg, r(6), Lsl, 0),
                a::orr(X, r(6), r(6), reg, Lsl, 0),
                a::lsr_imm(X, r(6), r(6), 32),
            ]);
            l.a.cbz(X, true, r(6), l.slow);
        }
        for sum in &self.lowest {
            let base = sum.base.map(|reg| abi::pinned(reg.into()));
            let mut at = base.unwrap_or(EA);
            if let Some((reg, shift)) = sum.index {
                let (base, index) = (base.unwrap_or(Reg::ZR), abi::pinned(reg.into()));
                l.a.emit(a::add(X, EA, base, index, Lsl, shift));
                at = EA;
            }
            if sum.low != 0 {
                let (by, emit): (u64, fn(_, _, _, _, _) -> u32) = if sum.low < 0 {
                    (sum.low.unsigned_abs(), a::sub_imm)
                } else {
                    (sum.low as u64, a::add_imm)
                };
                if let Some((value, high)) = super::flags::immediate(by) {
                    l.a.emit(emit(X, EA, at, value, high));
                } else {
                    imm(&mut l.a, r(6), sum.low as u64);
                    l.a.emit(a::add(X, EA, at, r(6), Lsl, 0));
                }
                at = EA;
            }
            l.inside(at, l.slow);
        }
    }
}
