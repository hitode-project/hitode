//! Bounded dependency discovery for a writer observed at a text source.
use adv_cpu::{
    integer::{self, Address, Operand, Operation, Reg},
    memory::WriterCode,
};
use adv_machine::text_records::{self, Sample};
use adv_sync::background::{Priority, Task};
use iced_x86::{Decoder, DecoderOptions};
use std::sync::{Arc, Mutex};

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
    let mut load: Option<Load> = None;
    for instruction in decoder.into_iter().take(64) {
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
    let output = machine.ext.get_or_default::<Learning>().slices.clone();
    let work = slice_task(writers, output);
    let _ = sender.borrow_mut().try_submit(Priority::Background, work);
}

fn slice_task(writers: Vec<(Sample, WriterCode)>, output: Arc<Mutex<Vec<Slice>>>) -> Task {
    Task::new(move || {
        let slices = writers
            .into_iter()
            .map(|(sample, code)| {
                let edge = dependency(&code);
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
