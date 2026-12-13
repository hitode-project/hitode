//! Output slices: the statements a chosen set of output registers depends on.
//!
//! A backward liveness pass over the structured body, by register lane. An
//! instruction stays when it writes a live lane or has an effect beyond its
//! registers. A branch, loop or switch stays when anything inside it stays;
//! a loop or switch that stays also keeps its exits. Loops reach a fixed
//! point, and a loop or switch found to stay restarts the pass with it kept.
//! Removing a loop can let a run complete that the full program would end
//! at the execution limit.

use super::*;
use std::collections::{HashMap, HashSet};

/// `module` computing only the `Output` registers in `outputs`; other output
/// registers read as unwritten.
pub(crate) fn slice(module: &Module, outputs: &[u32]) -> Module {
    let (entry, _) = subroutines(&module.body);
    let mut end = Live::default();
    for &n in outputs {
        end.read((Register::Output, n), 0xf);
    }
    let mut kept = HashSet::new();
    loop {
        let mut pass = Pass {
            kept: &kept,
            grown: HashSet::new(),
            next: 0,
            end: &end,
        };
        let (_, mut body, _) = pass.block(&module.body[..entry], end.clone(), &Exits::default());
        if pass.grown.is_empty() {
            // Subroutines run only from calls, which keep everything they may touch.
            body.extend_from_slice(&module.body[entry..]);
            return Module {
                body,
                ..module.clone()
            };
        }
        kept.extend(pass.grown);
    }
}

/// Live lanes by register, whole live register kinds, or everything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Live {
    lanes: HashMap<(Register, u32), u8>,
    kinds: HashSet<Register>,
    all: bool,
}

impl Live {
    fn live(&self, key: (Register, u32), mask: u8) -> bool {
        self.all
            || self.kinds.contains(&key.0)
            || self.lanes.get(&key).is_some_and(|lanes| lanes & mask != 0)
    }

    fn kind_live(&self, kind: Register) -> bool {
        self.all || self.kinds.contains(&kind) || self.lanes.keys().any(|key| key.0 == kind)
    }

    fn read(&mut self, key: (Register, u32), mask: u8) {
        *self.lanes.entry(key).or_default() |= mask;
    }

    fn kill(&mut self, key: (Register, u32), mask: u8) {
        if let Some(lanes) = self.lanes.get_mut(&key) {
            *lanes &= !mask;
            if *lanes == 0 {
                self.lanes.remove(&key);
            }
        }
    }

    fn union(&mut self, other: &Live) {
        for (&key, &mask) in &other.lanes {
            self.read(key, mask);
        }
        self.kinds.extend(&other.kinds);
        self.all |= other.all;
    }
}

/// Where control goes on leaving the innermost loop or switch, and whether
/// that construct stays.
#[derive(Clone, Default)]
struct Exits {
    exit: Option<(Live, bool)>,
    next: Option<(Live, bool)>,
}

struct Pass<'a> {
    /// Loops and switches, numbered in order, that stay.
    kept: &'a HashSet<usize>,
    grown: HashSet<usize>,
    next: usize,
    /// Live at the end of the entry block.
    end: &'a Live,
}

/// A register a destination writes: exact lanes it replaces, a register it
/// updates in part, or an unknown member of a kind.
enum Target {
    Exact((Register, u32), u8),
    Part((Register, u32)),
    Kind(Register),
}

fn target(operand: &Operand) -> Option<Target> {
    let (register, indices) = operand.register()?;
    Some(match (register, indices) {
        (Register::IndexableTemp, [Index::Direct(array), _]) => {
            Target::Part((register, *array as u32))
        }
        (_, []) => Target::Exact((register, 0), operand.components.mask()),
        (_, [Index::Direct(index)]) => {
            Target::Exact((register, *index as u32), operand.components.mask())
        }
        _ => Target::Kind(register),
    })
}

fn read_operand(operand: &Operand, live: &mut Live) {
    let indices: &[Index] = match &operand.value {
        OperandValue::Register { indices, .. } => indices,
        OperandValue::Constant { slot, byte_offset } => {
            for index in [slot, byte_offset] {
                if let Index::Relative { register, .. } = index {
                    read_operand(register, live);
                }
            }
            return;
        }
        OperandValue::Immediate(_) | OperandValue::Immediate64(_) => return,
    };
    for index in indices {
        if let Index::Relative { register, .. } = index {
            read_operand(register, live);
        }
    }
    let lanes = operand
        .components
        .swizzle()
        .into_iter()
        .fold(0, |mask, lane| mask | 1 << lane);
    match target(operand) {
        Some(Target::Exact(key, _)) => live.read(key, lanes),
        Some(Target::Part(key)) => live.read(key, 0xf),
        Some(Target::Kind(kind)) => {
            live.kinds.insert(kind);
        }
        None => {}
    }
}

fn read_sources(instruction: &Instruction, live: &mut Live) {
    for source in &instruction.sources {
        read_operand(source, live);
    }
}

impl Pass<'_> {
    /// Live at the start of `block`, its kept statements, and whether any stay.
    fn block(&mut self, block: &[Statement], mut live: Live, exits: &Exits) -> (Live, Block, bool) {
        let mut out = Vec::new();
        let mut any = false;
        for statement in block.iter().rev() {
            let kept = match statement {
                Statement::Declare(_)
                | Statement::ImmediateConstants(_)
                | Statement::CustomData { .. } => Some(statement.clone()),
                Statement::Execute(instruction) => self
                    .execute(instruction, &mut live, exits)
                    .then(|| statement.clone()),
                Statement::If {
                    test,
                    accept,
                    reject,
                } => {
                    let (mut taken, accept, a) = self.block(accept, live.clone(), exits);
                    let (other, rejected, r) = match reject {
                        Some(reject) => {
                            let (other, block, r) = self.block(reject, live.clone(), exits);
                            (other, Some(block), r)
                        }
                        None => (live.clone(), None, false),
                    };
                    (a || r).then(|| {
                        taken.union(&other);
                        live = taken;
                        read_sources(test, &mut live);
                        Statement::If {
                            test: test.clone(),
                            accept,
                            reject: rejected,
                        }
                    })
                }
                Statement::Loop(body) => {
                    let id = self.construct();
                    let start = self.next;
                    let stays = self.kept.contains(&id);
                    let mut head = Live::default();
                    loop {
                        self.next = start;
                        let exits = Exits {
                            exit: Some((live.clone(), stays)),
                            next: Some((head.clone(), stays)),
                        };
                        let (entry, body, inside) = self.block(body, head.clone(), &exits);
                        if entry == head {
                            self.stay(id, inside);
                            break inside.then(|| {
                                live = entry;
                                Statement::Loop(body)
                            });
                        }
                        head.union(&entry);
                    }
                }
                Statement::Switch { selector, cases } => {
                    let id = self.construct();
                    let stays = self.kept.contains(&id);
                    let exits = Exits {
                        exit: Some((live.clone(), stays)),
                        next: exits.next.clone(),
                    };
                    // A case runs on into the next one until it leaves.
                    let mut entry = live.clone();
                    let mut through = live.clone();
                    let mut kept_cases = Vec::new();
                    let mut inside = false;
                    for case in cases.iter().rev() {
                        let (start, body, k) = self.block(&case.body, through, &exits);
                        inside |= k;
                        entry.union(&start);
                        through = start;
                        kept_cases.push(Case {
                            value: case.value,
                            body,
                        });
                    }
                    self.stay(id, inside);
                    inside.then(|| {
                        kept_cases.reverse();
                        live = entry;
                        read_operand(selector, &mut live);
                        Statement::Switch {
                            selector: selector.clone(),
                            cases: kept_cases,
                        }
                    })
                }
            };
            if let Some(statement) = kept {
                any |= !matches!(
                    statement,
                    Statement::Declare(_)
                        | Statement::ImmediateConstants(_)
                        | Statement::CustomData { .. }
                );
                out.push(statement);
            }
        }
        out.reverse();
        (live, out, any)
    }

    fn construct(&mut self) -> usize {
        self.next += 1;
        self.next - 1
    }

    /// A loop or switch with statements that stay must keep its exits too.
    fn stay(&mut self, id: usize, inside: bool) {
        if inside && !self.kept.contains(&id) {
            self.grown.insert(id);
        }
    }

    /// Whether `instruction` stays, updating `live` to before it.
    fn execute(&mut self, instruction: &Instruction, live: &mut Live, exits: &Exits) -> bool {
        use Opcode::*;
        // Liveness follows every exit; only exits of a staying construct stay.
        let exit = |opcode| match opcode {
            Break | Breakc => exits.exit.clone(),
            _ => exits.next.clone(),
        };
        match instruction.opcode {
            Nop => false,
            Break | Continue => exit(instruction.opcode).is_some_and(|(target, stays)| {
                *live = target;
                stays
            }),
            Breakc | Continuec => exit(instruction.opcode).is_some_and(|(target, stays)| {
                live.union(&target);
                if stays {
                    read_sources(instruction, live);
                }
                stays
            }),
            Ret => {
                *live = self.end.clone();
                true
            }
            Retc => {
                live.union(self.end);
                read_sources(instruction, live);
                true
            }
            // A subroutine may read and write any register.
            Call | Callc => {
                live.all = true;
                true
            }
            _ => {
                let targets: Vec<_> = instruction.destinations.iter().map(target).collect();
                let effect = instruction.destinations.is_empty()
                    || targets.iter().any(|t| match t {
                        None => true,
                        Some(
                            Target::Exact((kind, _), _)
                            | Target::Part((kind, _))
                            | Target::Kind(kind),
                        ) => {
                            matches!(
                                kind,
                                Register::UnorderedAccessView | Register::ThreadGroupSharedMemory
                            )
                        }
                    });
                let writes_live = targets.iter().flatten().any(|t| match *t {
                    Target::Exact(key, mask) => key.0 != Register::Null && live.live(key, mask),
                    Target::Part(key) => live.live(key, 0xf),
                    Target::Kind(kind) => live.kind_live(kind),
                });
                if !effect && !writes_live {
                    return false;
                }
                for t in targets.iter().flatten() {
                    if let Target::Exact(key, mask) = *t {
                        live.kill(key, mask);
                    }
                }
                read_sources(instruction, live);
                true
            }
        }
    }
}
