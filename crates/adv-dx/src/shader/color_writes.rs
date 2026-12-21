//! A fragment return signature is fixed per pipeline, even when SM3 writes an
//! output under static flow control. Project the validated CFG onto output
//! presence; do not run pixel math, sample textures, or discard the fragment.
use super::*;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub(super) enum Plan {
    Fixed(u8),
    Flow(Vec<Flow>),
}
fn write(i: &Instruction) -> u8 {
    i.destination.as_ref().map_or(0, |d| {
        if d.register.kind == RegisterKind::ColorOutput
            && d.register.index < 2
            && !matches!(i.opcode, Opcode::Dcl | Opcode::Texkill)
        {
            1 << d.register.index
        } else {
            0
        }
    })
}
impl Plan {
    pub(super) fn new(code: &[Instruction], flow: Vec<Flow>) -> Self {
        let mask = code.iter().fold(0, |m, i| m | write(i));
        let mut guaranteed = 0;
        let mut depth = 0;
        for i in code {
            use Opcode::*;
            match i.opcode {
                If | Ifc | Loop | Rep => depth += 1,
                EndIf | EndLoop | EndRep => depth -= 1,
                // The main program can terminate or enter subroutine code here.
                Ret | Label => break,
                _ if depth == 0 && i.predicate.is_none() => guaranteed |= write(i),
                _ => {}
            }
        }
        if guaranteed == mask {
            Self::Fixed(mask)
        } else {
            Self::Flow(flow)
        }
    }
}

impl Shader {
    /// None means coverage can vary per fragment and cannot be expressed by a
    /// per-draw attachment mask. Only care about slots actually bound.
    pub(crate) fn active_color_outputs(
        &self,
        bound: u8,
        bools: &[i32; 16],
        ints: &[[i32; 4]; 16],
    ) -> Option<u8> {
        let flow = match &self.color_writes {
            Plan::Fixed(m) => return Some(m & bound),
            Plan::Flow(flow) => flow,
        };
        let mut bools = *bools;
        let mut ints = *ints;
        for i in &self.instructions {
            match i.opcode {
                Opcode::Defb => {
                    bools[i.destination.as_ref()?.register.index as usize] = i.immediate[0] as i32
                }
                Opcode::Defi => {
                    ints[i.destination.as_ref()?.register.index as usize] =
                        std::array::from_fn(|n| i.immediate[n] as i32)
                }
                _ => {}
            }
        }
        let budget_safe = iteration_bound(&self.instructions, flow, &ints, 0, &mut HashMap::new())
            < MAX_EXECUTION_STEPS;
        let mut paths = Paths {
            code: &self.instructions,
            flow,
            bound,
            bools,
            ints,
            budget_safe,
            returns: HashMap::new(),
            fuel: MAX_EXECUTION_STEPS,
        };
        let masks = paths.routine(0, 0)?;
        (masks.count_ones() == 1).then(|| masks.trailing_zeros() as u8)
    }
}

// Bit N of a return summary denotes a possible attachment mask N. Unknown
// (pixel-dependent) tests explore both edges; convergence still accepts draws
// whose output presence is identical on every path.
struct Paths<'a> {
    code: &'a [Instruction],
    flow: &'a [Flow],
    bound: u8,
    bools: [i32; 16],
    ints: [[i32; 4]; 16],
    budget_safe: bool,
    returns: HashMap<usize, u8>,
    fuel: usize,
}
fn trip_count(ins: &Instruction, ints: &[[i32; 4]; 16]) -> Option<i32> {
    let s = ins.sources.last()?;
    (s.register.kind == RegisterKind::Int && s.relative.is_none())
        .then(|| ints[s.register.index as usize][s.swizzle[0] as usize])
}
// The watchdog counts each loop iteration, including the enclosing loops.
// Sum successive loops and charge each call site its callee's bound. The
// parser has already checked nesting and excluded recursive calls.
fn iteration_bound(
    code: &[Instruction],
    flow: &[Flow],
    ints: &[[i32; 4]; 16],
    entry: usize,
    calls: &mut HashMap<usize, usize>,
) -> usize {
    let mut total = 0usize;
    let mut weight = 1usize;
    let mut parents = smallvec::SmallVec::<[usize; 4]>::new();
    for (pc, ins) in code.iter().enumerate().skip(entry) {
        use Opcode::*;
        match ins.opcode {
            If | Ifc => parents.push(weight),
            Rep | Loop => {
                let Some(count) = trip_count(ins, ints) else {
                    return MAX_EXECUTION_STEPS;
                };
                parents.push(weight);
                weight = weight.saturating_mul(count.max(0) as usize);
                total = total.saturating_add(weight);
            }
            EndRep | EndLoop | EndIf => {
                let Some(parent) = parents.pop() else {
                    return MAX_EXECUTION_STEPS;
                };
                weight = parent;
            }
            Call | CallNz => {
                let target = flow[pc].target + 1;
                let cost = if let Some(&cost) = calls.get(&target) {
                    cost
                } else {
                    let cost = iteration_bound(code, flow, ints, target, calls);
                    calls.insert(target, cost);
                    cost
                };
                total = total.saturating_add(weight.saturating_mul(cost));
            }
            // A conditional return cannot bound the remaining iterations.
            Ret if !parents.is_empty() => return MAX_EXECUTION_STEPS,
            Ret | Label => break,
            _ => {}
        }
    }
    total.min(MAX_EXECUTION_STEPS)
}
impl Paths<'_> {
    fn condition(&self, s: &Source) -> Option<bool> {
        (s.register.kind == RegisterKind::Bool && s.relative.is_none()).then(|| {
            (self.bools[s.register.index as usize] != 0) != (s.modifier == SourceModifier::Not)
        })
    }
    fn routine(&mut self, entry: usize, depth: usize) -> Option<u8> {
        if depth > MAX_FLOW_DEPTH {
            return None;
        }
        if let Some(&m) = self.returns.get(&entry) {
            return Some(m);
        }
        let mut work = vec![(entry, 0u8)];
        let mut visited = HashSet::new();
        let mut returned = 0u8;
        while let Some((pc, mask)) = work.pop() {
            if !visited.insert((pc, mask)) {
                continue;
            }
            self.fuel = self.fuel.checked_sub(1)?;
            let Some(i) = self.code.get(pc) else {
                returned |= 1 << mask;
                continue;
            };
            let f = self.flow[pc];
            let next = pc + 1;
            use Opcode::*;
            match i.opcode {
                Ret | Label => returned |= 1 << mask,
                If | Ifc | Loop | Rep => {
                    let take = match i.opcode {
                        If => self.condition(&i.sources[0]),
                        Loop | Rep => trip_count(i, &self.ints).and_then(|count| {
                            if count <= 0 {
                                Some(false)
                            } else {
                                self.budget_safe.then_some(true)
                            }
                        }),
                        _ => None,
                    };
                    if take != Some(false) {
                        work.push((next, mask))
                    }
                    if take != Some(true) {
                        work.push((f.target, mask))
                    }
                }
                EndLoop | EndRep => {
                    // The mask is monotone; exploring another iteration never
                    // grows this state space beyond four masks per instruction.
                    work.push((f.target + 1, mask));
                    work.push((next, mask));
                }
                Else | Break => work.push((f.target, mask)),
                Breakp | Breakc => {
                    work.push((f.target, mask));
                    work.push((next, mask));
                }
                Call | CallNz => {
                    let take = if i.opcode == Call {
                        Some(true)
                    } else {
                        self.condition(&i.sources[1])
                    };
                    if take != Some(true) {
                        work.push((next, mask))
                    }
                    if take != Some(false) {
                        let choices = self.routine(f.target + 1, depth + 1)?;
                        for m in 0..4 {
                            if choices & (1 << m) != 0 {
                                work.push((next, mask | m));
                            }
                        }
                    }
                }
                _ => {
                    let updated = mask | (write(i) & self.bound);
                    if updated != mask && i.predicate.is_some() {
                        work.push((next, mask))
                    }
                    work.push((next, updated));
                }
            }
        }
        self.returns.insert(entry, returned);
        Some(returned)
    }
}
