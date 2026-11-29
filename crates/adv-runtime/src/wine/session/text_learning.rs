//! Bounded dependency discovery for a writer observed at a text source.
use adv_cpu::{
    integer::{self, Address, Operand, Operation, Reg},
    memory::WriterCode,
};
use adv_machine::text_records::{self, Sample};
use adv_sync::background::{Priority, Task};
use iced_x86::{Decoder, DecoderOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::text_candidates::{Candidate, Directory};

/// A dependency that still needs a typed source and a presented use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Edge {
    Output {
        reader: u32,
        value: Reg,
        source: Address,
        destination: Address,
    },
    Open,
}

impl Edge {
    pub fn committed_selector(self) -> Option<Reg> {
        let Self::Output { value, source, .. } = self else {
            return None;
        };
        source.index.filter(|index| index.index != value.index)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Slice {
    pub sample: Sample,
    pub code: WriterCode,
    pub edge: Edge,
}

#[derive(Default)]
pub(super) struct Learning {
    pub slices: Arc<Mutex<Vec<Slice>>>,
}

struct Load {
    at: u32,
    register: Reg,
    address: Address,
    width: u8,
}

fn stack(address: Address) -> bool {
    address.base.is_some_and(|base| matches!(base.index, 4 | 5))
}

fn dependency(code: &WriterCode) -> Edge {
    let decoder = Decoder::with_ip(32, &code.bytes, u64::from(code.base), DecoderOptions::NONE);
    output(code, decoder.into_iter().take(64))
}

fn output(code: &WriterCode, instructions: impl Iterator<Item = iced_x86::Instruction>) -> Edge {
    let mut load: Option<Load> = None;
    for instruction in instructions {
        let at = instruction.ip32();
        let operation = integer::decode(&instruction);
        if at == code.writer {
            let Some(Operation::Mov(
                Operand::Memory(destination, width),
                Operand::Register(value),
                false,
            )) = operation
            else {
                return Edge::Open;
            };
            let Some(load) = load.filter(|load| load.register == value && load.width == width)
            else {
                return Edge::Open;
            };
            if stack(load.address) || stack(destination) || load.address.fs || destination.fs {
                return Edge::Open;
            }
            return Edge::Output {
                reader: load.at,
                value,
                source: load.address,
                destination,
            };
        }
        match operation {
            Some(Operation::Mov(
                Operand::Register(register),
                Operand::Memory(address, width),
                false,
            )) => {
                load = Some(Load {
                    at,
                    register,
                    address,
                    width,
                });
            }
            Some(Operation::Nop) => {}
            // Unresolved stores, control flow and register clobbers stop the proof.
            _ => load = None,
        }
    }
    Edge::Open
}

pub(super) fn candidate_edge(code: &WriterCode, reader: u32) -> Edge {
    let mut instructions =
        Decoder::with_ip(32, &code.bytes, u64::from(code.base), DecoderOptions::NONE)
            .into_iter()
            .take(64);
    let Some(first) = instructions.find(|instruction| instruction.ip32() >= reader) else {
        return Edge::Open;
    };
    if first.ip32() != reader {
        return Edge::Open;
    }
    let edge = output(code, std::iter::once(first).chain(instructions));
    match edge {
        Edge::Output { reader: actual, .. } if actual == reader => edge,
        _ => Edge::Open,
    }
}

fn analyze(code: &WriterCode, path: Option<&Path>) -> Edge {
    if let Some(reader) = path
        .and_then(Directory::read)
        .and_then(|candidate| candidate.proposed_reader(code))
    {
        let edge = candidate_edge(code, reader);
        if edge != Edge::Open {
            return edge;
        }
    }
    let edge = dependency(code);
    if let (Some(path), Edge::Output { reader, .. }) = (path, edge)
        && edge.committed_selector().is_some()
    {
        Directory::save(path, Candidate::new(code, reader));
    }
    edge
}

pub(super) fn observe(machine: &mut adv_machine::Machine<adv_cpu::Cpu>) {
    let writers = text_records::records(&machine.ext)
        .map(|mut records| records.take_writers())
        .unwrap_or_default();
    if writers.is_empty() {
        return;
    }
    let Ok(sender) = machine.cpu.background_sender() else {
        return;
    };
    let directory = machine
        .ext
        .try_get::<Option<Directory>>()
        .and_then(Option::as_ref);
    let images = machine.ext.try_get::<adv_nt::identity::Images>();
    let work = writers
        .into_iter()
        .map(|(sample, code)| {
            let path = directory.zip(images).and_then(|(directory, images)| {
                let module = images.containing(code.writer)?;
                Some(directory.path(module.candidate_key(), code.writer - module.base))
            });
            (sample, code, path)
        })
        .collect::<Vec<_>>();
    let output = machine.ext.get_or_default::<Learning>().slices.clone();
    let work = slice_task(work, output);
    let _ = sender.borrow_mut().try_submit(Priority::Background, work);
}

fn slice_task(
    writers: Vec<(Sample, WriterCode, Option<PathBuf>)>,
    output: Arc<Mutex<Vec<Slice>>>,
) -> Task {
    Task::new(move || {
        let slices = writers
            .into_iter()
            .map(|(sample, code, path)| {
                let edge = analyze(&code, path.as_deref());
                Slice { sample, code, edge }
            })
            .collect::<Vec<_>>();
        output.lock().unwrap().extend(slices);
    })
    .without_wake()
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-UNIX-13
    #[test]
    fn completed_learning_does_not_wake_an_idle_execution_owner() {
        use adv_machine::text_records::Store;
        use adv_sync::{
            WakeEvent,
            background::{Builder, Status},
        };
        use std::time::{Duration, Instant};

        let wake = WakeEvent::new().unwrap();
        let mut builder = Builder::new(wake.clone()).unwrap();
        let mut sender = builder.sender(2, 2).unwrap();
        let _worker = builder.start().unwrap();
        let generation = wake.generation();
        let pending = Arc::new(Mutex::new(Vec::new()));
        let writers = vec![(
            Sample {
                store: Store::Window(1),
                version: 1,
                rect: None,
            },
            WriterCode {
                base: 0,
                writer: 3,
                bytes: vec![0x8b, 0x04, 0x8e, 0x89, 0x07],
            },
            None,
        )];
        let ticket = sender
            .try_submit(Priority::Background, slice_task(writers, pending.clone()))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(ticket.status(), Status::Queued | Status::Running) {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(ticket.status(), Status::Completed);
        assert_eq!(pending.lock().unwrap().len(), 1);
        assert_eq!(wake.generation(), generation);
        assert!(!wake.take_interrupt());
    }

    // spec: WINE-UNIX-14
    #[test]
    fn a_candidate_must_pass_current_instruction_and_dependency_checks() {
        let code = WriterCode {
            base: 16,
            writer: 20,
            bytes: vec![0x90, 0x8b, 0x04, 0x8e, 0x89, 0x07],
        };
        let expected = dependency(&code);
        assert!(matches!(expected, Edge::Output { reader: 17, .. }));
        assert_eq!(candidate_edge(&code, 17), expected);
        for reader in [16, 18, 20] {
            assert_eq!(candidate_edge(&code, reader), Edge::Open);
        }
        let mut changed = code;
        changed.bytes[0] = 0x68;
        assert_eq!(candidate_edge(&changed, 17), Edge::Open);
    }

    // spec: WINE-UNIX-14
    #[test]
    fn a_saved_reader_is_only_a_hint_to_the_current_analysis() {
        let directory = Directory::new(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!("text-learning-{}", std::process::id())),
        );
        let path = directory.path(3, 12);
        let code = WriterCode {
            base: 16,
            writer: 20,
            bytes: vec![0x90, 0x8b, 0x04, 0x8e, 0x89, 0x07],
        };
        let expected = dependency(&code);
        assert_eq!(analyze(&code, Some(&path)), expected);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 24);
        assert_eq!(analyze(&code, Some(&path)), expected);

        // Even a matching fingerprint cannot make an operand byte a boundary.
        Directory::save(&path, Candidate::new(&code, 18));
        assert_eq!(analyze(&code, Some(&path)), expected);
        assert_eq!(
            Directory::read(&path).unwrap().proposed_reader(&code),
            Some(17)
        );

        let mut changed = code;
        changed.bytes[0] = 0x68;
        assert_eq!(analyze(&changed, Some(&path)), Edge::Open);
        std::fs::remove_dir_all(directory.root).unwrap();
    }

    // spec: WINE-UNIX-11
    #[test]
    fn stores_only_propose_dependencies_from_validated_boundaries() {
        let analyze = |bytes: &[u8], writer| {
            dependency(&WriterCode {
                base: 0,
                writer,
                bytes: bytes.to_vec(),
            })
        };
        // A conditional store of a constant may be controlled by a glyph mask.
        assert_eq!(
            analyze(&[0x74, 2, 0x88, 0x07, 0xc6, 0x07, 1], 4),
            Edge::Open
        );
        // A load through an index proposes an edge without certifying a code.
        assert!(matches!(
            analyze(&[0x8b, 0x04, 0x8e, 0x89, 0x07], 3),
            Edge::Output { reader: 0, .. }
        ));
        // An intervening write may alias the source stack slot.
        assert_eq!(
            analyze(&[0x8b, 0x04, 0x24, 0x89, 0x0a, 0x89, 0x07], 5),
            Edge::Open
        );
        // A known store boundary is not a license to guess an earlier load.
        assert_eq!(analyze(&[0x89, 0x07], 0), Edge::Open);
    }
}
