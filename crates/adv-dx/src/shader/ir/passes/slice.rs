//! Output slices: the statements a chosen set of output registers depends on.
//!
//! A backward liveness pass over the structured body, by register lane. An
//! instruction stays when it writes a live lane or has an effect beyond its
//! registers. A branch, loop or switch stays when anything inside it stays;
//! a loop or switch that stays also keeps its exits. Liveness follows every
//! exit, kept or not, so a loop left only through a branch finds what its
//! exits need. Loops reach a fixed point, and a loop or switch found to stay
//! restarts the pass with it kept.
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
                    // Exits inside carry liveness even where the branch goes.
                    taken.union(&other);
                    live = taken;
                    (a || r).then(|| {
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
                    live = entry;
                    inside.then(|| {
                        kept_cases.reverse();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader::ir::interpreter::{self, Inputs, NoTextures, Registers};

    fn operand(register: Register, index: u64, components: Components) -> Operand {
        Operand {
            value: OperandValue::Register {
                register,
                indices: vec![Index::Direct(index)],
            },
            components,
            modifier: Modifier::None,
            precision: Precision::Default,
            non_uniform: false,
        }
    }

    fn execute(opcode: Opcode, destinations: Vec<Operand>, sources: Vec<Operand>) -> Instruction {
        Instruction {
            opcode,
            destinations,
            sources,
            saturate: false,
            test_nonzero: true,
            precise: 0,
            controls: 0,
            resource: Default::default(),
            interface_function: None,
            flush_inputs: false,
            flush_outputs: false,
        }
    }

    fn immediate(value: u32) -> Operand {
        Operand {
            value: OperandValue::Immediate([value; 4]),
            components: Components::Mask(15),
            modifier: Modifier::None,
            precision: Precision::Default,
            non_uniform: false,
        }
    }

    /// `r[n] = v[n]; loop { if r[n].x >= 4 break; r[n].x += 1 } o[n] = r[n]`.
    fn counting(n: u64) -> Vec<Statement> {
        let x = |register| operand(register, n, Components::Select(0));
        let all = |register| operand(register, n, Components::Mask(15));
        let test = operand(Register::Temp, 2, Components::Select(0));
        vec![
            Statement::Execute(execute(
                Opcode::Mov,
                vec![all(Register::Temp)],
                vec![all(Register::Input)],
            )),
            Statement::Loop(vec![
                Statement::Execute(execute(
                    Opcode::Ige,
                    vec![operand(Register::Temp, 2, Components::Mask(1))],
                    vec![x(Register::Temp), immediate(4)],
                )),
                Statement::If {
                    test: execute(Opcode::If, vec![], vec![test]),
                    accept: vec![Statement::Execute(execute(Opcode::Break, vec![], vec![]))],
                    reject: None,
                },
                Statement::Execute(execute(
                    Opcode::Iadd,
                    vec![operand(Register::Temp, n, Components::Mask(1))],
                    vec![x(Register::Temp), immediate(1)],
                )),
            ]),
            Statement::Execute(execute(
                Opcode::Mov,
                vec![all(Register::Output)],
                vec![all(Register::Temp)],
            )),
        ]
    }

    fn loops(block: &[Statement]) -> usize {
        block
            .iter()
            .map(|s| match s {
                Statement::Loop(body) => 1 + loops(body),
                Statement::If { accept, .. } => loops(accept),
                _ => 0,
            })
            .sum()
    }

    // spec: GFX-REC-4
    #[test]
    fn a_loop_left_only_through_a_branch_stays_when_an_output_reads_it() {
        let mut body = vec![Statement::Declare(Declaration {
            opcode: Opcode::DclTemps,
            operand: None,
            controls: 0,
            data: vec![3],
            binding: None,
            interpolation: None,
        })];
        body.extend(counting(0));
        body.extend(counting(1));
        let module = Module {
            stage: Stage::Vertex,
            model: Model::Sm40,
            signatures: Signatures::default(),
            body,
            feature_flags: 0,
            statistics: Vec::new(),
            reflection: None,
        };
        let sliced = slice(&module, &[0]);
        assert_eq!(loops(&sliced.body), 1);
        let inputs = Inputs {
            registers: Registers::from([
                ((Register::Input, 0), [1; 4]),
                ((Register::Input, 1), [2; 4]),
            ]),
        };
        let run = |m: &Module| {
            interpreter::run(
                m,
                &inputs,
                &interpreter::Constants::default(),
                &mut NoTextures,
            )
            .unwrap()
        };
        let (whole, placed) = (run(&module), run(&sliced));
        let output = |o: &interpreter::Outputs, n| o.registers.get(&(Register::Output, n)).copied();
        assert_eq!(output(&placed, 0), Some([4, 1, 1, 1]));
        assert_eq!(output(&placed, 0), output(&whole, 0));
        assert_eq!(output(&placed, 1), None);
    }
}
