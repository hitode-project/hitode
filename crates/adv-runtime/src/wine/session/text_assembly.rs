//! Assemble the observation that an admitted dependency can support.
use adv_cpu::backend::{Guest, Prot};
use adv_cpu::integer::{self, Address, Operand, Operation};
use adv_machine::text_records::{ObservedRegister, Resolved};
use adv_machine::{
    Machine,
    probes::{Binding, Length, Request, Span, Timing},
};
use iced_x86::{ConditionCode, Decoder, DecoderOptions, Mnemonic};
use std::collections::{BTreeMap, BTreeSet};

use super::{
    probes,
    text_learning::{Edge, Learning, Slice},
};

#[derive(Default)]
struct Observations {
    by_pc: BTreeMap<u32, Observation>,
    next: u32,
    retry_reads: Vec<Slice>,
}

struct Observation {
    request: Request,
    /// The actual selector, before a load that overwrites it.
    selector: Option<ObservedRegister>,
    dependency: Slice,
}

fn request(
    machine: &Machine<adv_cpu::Cpu>,
    id: u32,
    slice: Slice,
    at_read: bool,
) -> Option<(u32, Observation)> {
    let Edge::Output {
        reader,
        value,
        source,
        ..
    } = slice.edge
    else {
        return None;
    };
    let selector = source.index?;
    let code = &slice.code;
    let image = machine
        .ext
        .try_get::<adv_nt::identity::Images>()?
        .containing(reader)?;
    let len = u32::try_from(code.bytes.len()).ok()?;
    let rva = code.base.checked_sub(image.base)?;
    if len > image.size.checked_sub(rva)? || !machine.cpu.accessible(code.base, len, Prot::EXEC) {
        return None;
    }
    let mut actual = vec![0; code.bytes.len()];
    machine.cpu.read(code.base, &mut actual).ok()?;
    if actual != code.bytes {
        return None;
    }
    let (site, timing) = if at_read || selector.index == value.index {
        let timing = if selector.index == value.index {
            Timing::Inputs
        } else {
            Timing::Outputs
        };
        (reader, timing)
    } else {
        (code.writer, Timing::Outputs)
    };
    let offset = site.checked_sub(code.base)? as usize;
    let bytes = actual.get(offset..)?;
    let instruction = Decoder::with_ip(32, bytes, u64::from(site), DecoderOptions::NONE).decode();
    if instruction.is_invalid() {
        return None;
    }
    let request = Request {
        id,
        image: Some((image.base, image.size)),
        rva: site - image.base,
        bytes: bytes[..instruction.len()].to_vec(),
        timing,
        spans: [None; 2],
    };
    Some((
        site,
        Observation {
            request,
            selector: Some(ObservedRegister::Selector(selector)),
            dependency: slice,
        },
    ))
}

/// A typed immutable input can be observed where its base pointer is chosen.
fn submission(
    machine: &Machine<adv_cpu::Cpu>,
    id: u32,
    observation: &Observation,
) -> Option<(u32, Observation)> {
    let Edge::Output { reader, source, .. } = observation.dependency.edge else {
        return None;
    };
    let base = source.base?;
    if source.displacement != 0 || source.word {
        return None;
    }
    let code = &observation.dependency.code;
    let mut chosen = None;
    for instruction in
        Decoder::with_ip(32, &code.bytes, u64::from(code.base), DecoderOptions::NONE).into_iter()
    {
        if instruction.ip32() == reader {
            break;
        }
        match integer::decode(&instruction)? {
            Operation::Mov(Operand::Register(register), Operand::Immediate(pointer), false)
                if register == base =>
            {
                chosen = Some((instruction, pointer))
            }
            Operation::Mov(Operand::Register(register), _, false)
                if register.index != base.index => {}
            Operation::Binary(Mnemonic::Cmp, _, _) => {}
            Operation::Branch(Operand::Immediate(target), _) if target > code.writer => {}
            Operation::Nop => {}
            _ => chosen = None,
        }
    }
    let (instruction, pointer) = chosen?;
    let layout = machine
        .ext
        .try_get::<super::super::text_sources::Inputs>()?
        .spans
        .iter()
        .rev()
        .find(|input| input.address == pointer && !input.units.is_empty())?;
    let len = u32::try_from(layout.bytes.len()).ok()?;
    if !super::super::text_sources::readonly(&machine.cpu, pointer, len) {
        return None;
    }
    let mut bytes = vec![0; len as usize];
    machine.cpu.read(pointer, &mut bytes).ok()?;
    if bytes != layout.bytes {
        return None;
    }
    let (image, _) = observation.request.image?;
    let site = instruction.ip32();
    let offset = (site - code.base) as usize;
    let span = (len <= adv_cpu::probe::SPAN_BYTES as u32).then_some(Span {
        address: Address {
            base: Some(base),
            index: None,
            scale: 1,
            displacement: 0,
            word: false,
            fs: false,
        },
        operand: false,
        length: Length::Bytes(len as u16),
    });
    Some((
        site,
        Observation {
            request: Request {
                id,
                image: observation.request.image,
                rva: site - image,
                bytes: code.bytes[offset..offset + instruction.len()].to_vec(),
                timing: Timing::Outputs,
                spans: [span, None],
            },
            selector: None,
            dependency: observation.dependency.clone(),
        },
    ))
}

/// Observe a register bound when its branch skips the recorded source read.
fn reveal(
    _: &Machine<adv_cpu::Cpu>,
    id: u32,
    observation: &Observation,
) -> Option<(u32, Observation)> {
    let Edge::Output { reader, source, .. } = observation.dependency.edge else {
        return None;
    };
    let index = source.index?;
    let code = &observation.dependency.code;
    let mut comparison = None;
    let mut admitted = None;
    for instruction in
        Decoder::with_ip(32, &code.bytes, u64::from(code.base), DecoderOptions::NONE).into_iter()
    {
        if instruction.ip32() == reader {
            break;
        }
        let compared = comparison.take();
        match integer::decode(&instruction) {
            Some(Operation::Binary(
                Mnemonic::Cmp,
                Operand::Register(reg),
                Operand::Register(bound),
            )) if reg == index => {
                comparison = Some((instruction, bound));
                admitted = None;
            }
            Some(Operation::Branch(Operand::Immediate(target), ConditionCode::ae))
                if target > code.writer =>
            {
                admitted = compared
            }
            Some(Operation::Nop) => {}
            _ => admitted = None,
        }
    }
    let (instruction, bound) = admitted?;
    let site = instruction.ip32();
    let (image, _) = observation.request.image?;
    let offset = (site - code.base) as usize;
    Some((
        site,
        Observation {
            request: Request {
                id,
                image: observation.request.image,
                rva: site - image,
                bytes: code.bytes[offset..offset + instruction.len()].to_vec(),
                timing: Timing::Outputs,
                spans: [None, None],
            },
            selector: Some(ObservedRegister::RevealLimit(bound)),
            dependency: observation.dependency.clone(),
        },
    ))
}

/// Take completed slices only at the owner boundary and install one batch.
pub(super) fn install(machine: &mut Machine<adv_cpu::Cpu>) {
    let slices = machine
        .ext
        .try_get::<Learning>()
        .map(|learning| std::mem::take(&mut *learning.slices.lock().unwrap()))
        .unwrap_or_default();
    let resolved = adv_machine::text_records::records(&machine.ext)
        .map(|mut records| records.take_resolved_sources())
        .unwrap_or_default();
    let retried = machine
        .ext
        .try_get::<Observations>()
        .is_some_and(|state| !state.retry_reads.is_empty());
    if slices.is_empty() && resolved.is_empty() && !retried {
        return;
    }
    let mut state = std::mem::take(machine.ext.get_or_default::<Observations>());
    let before = state.by_pc.len();
    state
        .by_pc
        .retain(|_, observation| !resolved.iter().any(|known| covers(*known, observation)));
    let mut changed = state.by_pc.len() != before;
    let names: BTreeSet<_> = probes::diagnostic_ids(&machine.ext).collect();
    let retry = std::mem::take(&mut state.retry_reads);
    for (slice, at_read) in slices
        .into_iter()
        .map(|slice| (slice, false))
        .chain(retry.into_iter().map(|slice| (slice, true)))
    {
        if resolved.iter().any(|known| known.sample == slice.sample) {
            continue;
        }
        while names.contains(&(u32::MAX - state.next)) {
            state.next += 1;
        }
        let id = u32::MAX - state.next;
        let Some((pc, observation)) = request(machine, id, slice, at_read) else {
            continue;
        };
        if let std::collections::btree_map::Entry::Vacant(entry) = state.by_pc.entry(pc) {
            entry.insert(observation);
            state.next += 1;
            for assemble in [submission, reveal] {
                while names.contains(&(u32::MAX - state.next)) {
                    state.next += 1;
                }
                let candidate = assemble(machine, u32::MAX - state.next, &state.by_pc[&pc]);
                if let Some((site, candidate)) = candidate
                    && let std::collections::btree_map::Entry::Vacant(entry) =
                        state.by_pc.entry(site)
                {
                    entry.insert(candidate);
                    state.next += 1;
                }
            }
            changed = true;
        }
    }
    if changed {
        let requested = state
            .by_pc
            .values()
            .map(|observation| probes::Automatic {
                request: observation.request.clone(),
                sample: observation.dependency.sample,
                selector: observation.selector,
            })
            .collect();
        let bindings = probes::automatic(machine, requested);
        state.by_pc.retain(|&pc, observation| {
            if accepted(&bindings, observation) {
                return true;
            }
            if pc == observation.dependency.code.writer
                && matches!(observation.selector, Some(ObservedRegister::Selector(_)))
            {
                state.retry_reads.push(observation.dependency.clone());
            }
            false
        });
    }
    *machine.ext.get_mut::<Observations>() = state;
}

fn accepted(bindings: &[Binding], observation: &Observation) -> bool {
    bindings
        .iter()
        .any(|binding| binding.id == observation.request.id && binding.at.is_ok())
}

fn covers(known: Resolved, observation: &Observation) -> bool {
    known.sample == observation.dependency.sample
        && (known.statement || observation.selector.is_some())
}

pub(super) fn clear(ext: &mut adv_machine::Ext) {
    if let Some(state) = ext.try_get_mut::<Observations>() {
        *state = Observations::default();
    }
    if let Some(learning) = ext.try_get_mut::<Learning>() {
        *learning = Learning::default();
    }
    if let Some(layouts) = ext.try_get_mut::<super::super::text_sources::Inputs>() {
        *layouts = Default::default();
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::text_sources::{Inputs, LayoutInput};
    use super::*;
    use adv_cpu::{Cpu, integer::Reg, memory::WriterCode};
    use adv_machine::text_records::{Sample, Store};
    use adv_machine::{Clock, HostFn, Resolver, layout::PARK_ADDR};

    struct Empty;
    impl Resolver for Empty {
        fn provides(&self, _: &str) -> bool {
            false
        }
        fn host_fn(&self, _: &str, _: &str) -> Option<HostFn> {
            None
        }
    }

    // spec: WINE-UNIX-12
    #[test]
    fn typed_readonly_source_and_register_bound_propose_distinct_sites() {
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, false).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap();
        let data = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, 4096, Prot::RW)
            .unwrap();
        let code = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, 4096, Prot::RW)
            .unwrap();
        let mut bytes = vec![0xbe];
        bytes.extend(data.to_le_bytes());
        bytes.extend([0x39, 0xd1, 0x73, 5, 0x8b, 0x04, 0x8e, 0x89, 0x07]);
        machine.cpu.write(code, &bytes).unwrap();
        machine.cpu.protect(code, 4096, Prot::RX).unwrap();
        let base = Reg {
            index: 6,
            shift: 0,
            width: 4,
        };
        let index = Reg { index: 1, ..base };
        let address = Address {
            base: Some(base),
            index: Some(index),
            scale: 4,
            displacement: 0,
            word: false,
            fs: false,
        };
        let sample = Sample {
            store: Store::Window(1),
            version: 1,
            rect: Some([0, 0, 4, 1]),
        };
        let observation = Observation {
            request: Request {
                id: 1,
                image: Some((code, 4096)),
                rva: 12,
                bytes: bytes[12..].to_vec(),
                timing: Timing::Outputs,
                spans: [None; 2],
            },
            selector: Some(ObservedRegister::Selector(index)),
            dependency: Slice {
                sample,
                code: WriterCode {
                    base: code,
                    writer: code + 12,
                    bytes,
                },
                edge: Edge::Output {
                    reader: code + 9,
                    value: Reg { index: 0, ..base },
                    source: address,
                    destination: Address {
                        base: Some(Reg { index: 7, ..base }),
                        index: None,
                        ..address
                    },
                },
            },
        };
        let (pc, bound) = reveal(&machine, 2, &observation).unwrap();
        assert_eq!(pc, code + 5);
        assert_eq!(
            bound.selector,
            Some(ObservedRegister::RevealLimit(Reg { index: 2, ..base }))
        );
        assert_eq!(bound.request.spans, [None; 2]);
        assert!(submission(&machine, 3, &observation).is_none());

        let host = Resolved {
            sample,
            statement: false,
        };
        assert!(covers(host, &observation));
        assert!(covers(host, &bound));
        let next = Resolved {
            sample: Sample {
                version: sample.version + 1,
                ..sample
            },
            statement: true,
        };
        assert!(!covers(next, &observation));

        for units in [vec![65, 66], vec![65; 300]] {
            machine.cpu.protect(data, 4096, Prot::RW).unwrap();
            let bytes: Vec<u8> = units.iter().copied().flat_map(u16::to_le_bytes).collect();
            machine.cpu.write(data, &bytes).unwrap();
            machine.cpu.protect(data, 4096, Prot::READ).unwrap();
            let len = bytes.len();
            machine
                .ext
                .get_or_default::<Inputs>()
                .spans
                .push_back(LayoutInput {
                    address: data,
                    bytes,
                    units,
                });
            let (pc, whole) = submission(&machine, 3, &observation).unwrap();
            assert_eq!(pc, code);
            assert_eq!(whole.request.timing, Timing::Outputs);
            assert!(!covers(host, &whole));
            assert!(covers(
                Resolved {
                    statement: true,
                    ..host
                },
                &whole
            ));
            assert!(!covers(next, &whole));
            assert_eq!(
                whole.request.spans[0].map(|span| span.length),
                (len <= 256).then_some(Length::Bytes(len as u16))
            );
        }
        machine.ext.get_mut::<Inputs>().spans.clear();
        assert!(submission(&machine, 3, &observation).is_none());
    }
}
