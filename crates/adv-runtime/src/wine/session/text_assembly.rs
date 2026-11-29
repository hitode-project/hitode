//! Assemble the observation that an admitted dependency can support.
use adv_cpu::backend::{Guest, Prot};
use adv_cpu::integer::{self, Address, Operand, Operation};
use adv_cpu::probe::Dependency;
use adv_machine::text_records::{ObservedRegister, Resolved, Sample, SelectionProbe};
use adv_machine::{
    Machine,
    probes::{Binding, Length, Request, Span, Timing},
};
use iced_x86::{ConditionCode, Decoder, DecoderOptions, Mnemonic};
use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::{
    probes,
    text_candidates::Directory,
    text_early::Early,
    text_learning::{Edge, Learning, Slice},
};

#[derive(Default)]
struct Observations {
    by_pc: BTreeMap<u32, Observation>,
    startup: BTreeMap<u32, Early>,
    images_seen: HashSet<u64>,
    next: u32,
    image_revision: u64,
    scopes: Option<HashSet<Sample>>,
    retry_reads: Vec<Slice>,
}

struct Observation {
    request: Request,
    instance: u64,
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
        destination,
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
    if timing == Timing::Inputs
        && [destination.base, destination.index]
            .into_iter()
            .flatten()
            .any(|reg| reg.index == value.index)
    {
        return None;
    }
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
        dependency: Some(Dependency {
            address: code.base,
            bytes: code.bytes.clone().into(),
            backing: slice.sample.bytes(),
        }),
        timing,
        spans: [None; 2],
    };
    Some((
        site,
        Observation {
            request,
            instance: image.instance,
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
                dependency: observation.request.dependency.clone(),
                timing: Timing::Outputs,
                spans: [span, None],
            },
            instance: observation.instance,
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
                dependency: observation.request.dependency.clone(),
                timing: Timing::Outputs,
                spans: [None, None],
            },
            instance: observation.instance,
            selector: Some(ObservedRegister::RevealLimit(bound)),
            dependency: observation.dependency.clone(),
        },
    ))
}

/// Take completed slices only at the owner boundary and install one batch.
pub(super) fn install(machine: &mut Machine<adv_cpu::Cpu>) {
    if adv_machine::text_records::records(&machine.ext).is_none() {
        return;
    }
    let slices = machine
        .ext
        .try_get::<Learning>()
        .map(|learning| std::mem::take(&mut *learning.slices.lock().unwrap()))
        .unwrap_or_default();
    let (resolved, retired, scopes, (joined, refused)) =
        adv_machine::text_records::records(&machine.ext)
            .map(|mut records| {
                (
                    records.take_resolved_sources(),
                    records.take_retired_observations(),
                    records.take_scopes(),
                    records.take_startup_results(),
                )
            })
            .unwrap_or_default();
    let retried = machine
        .ext
        .try_get::<Observations>()
        .is_some_and(|state| !state.retry_reads.is_empty());
    let images = machine.ext.try_get::<adv_nt::identity::Images>();
    let revision = images.map_or(0, |images| images.revision());
    let directory = machine
        .ext
        .try_get::<Option<Directory>>()
        .and_then(Option::as_ref);
    let remapped = machine.ext.try_get::<Observations>().map_or(
        directory.is_some() && revision != 0,
        |state| {
            state.image_revision != revision && (directory.is_some() || !state.by_pc.is_empty())
        },
    );
    if slices.is_empty()
        && resolved.is_empty()
        && retired.is_empty()
        && !retried
        && !remapped
        && scopes.is_none()
        && joined.is_empty()
        && refused.is_empty()
    {
        return;
    }
    let mut state = std::mem::take(machine.ext.get_or_default::<Observations>());
    let damaged: Vec<_> = state
        .by_pc
        .values()
        .filter(|observation| retired.contains(&observation.request.id))
        .map(|observation| observation.dependency.clone())
        .collect();
    let before = state.by_pc.len();
    let before_startup = state.startup.len();
    let mut startup_changed = false;
    state.startup.retain(|_, early| {
        if refused.contains(&early.request.id) {
            early.retire();
            false
        } else {
            true
        }
    });
    let restored = joined
        .into_iter()
        .filter_map(|(id, sample)| {
            let (&pc, _) = state
                .startup
                .iter()
                .find(|(_, early)| early.request.id == id)?;
            let early = state.startup.remove(&pc).unwrap();
            startup_changed = true;
            Some(Slice {
                sample,
                code: early.code,
                edge: early.edge,
            })
        })
        .collect::<Vec<_>>();
    if remapped {
        let images = machine.ext.try_get::<adv_nt::identity::Images>();
        state.by_pc.retain(|&pc, observation| {
            images
                .and_then(|images| images.containing(pc))
                .is_some_and(|image| image.instance == observation.instance)
        });
    }
    if remapped {
        let images = machine.ext.get::<adv_nt::identity::Images>();
        state.startup.retain(|&pc, early| {
            images
                .containing(pc)
                .is_some_and(|image| image.instance == early.instance)
        });
        if let Some(directory) = machine
            .ext
            .try_get::<Option<Directory>>()
            .and_then(Option::as_ref)
        {
            let previous = std::mem::take(&mut state.images_seen);
            state
                .images_seen
                .extend(images.0.values().map(|module| module.instance));
            for module in images
                .0
                .values()
                .filter(|module| !previous.contains(&module.instance))
            {
                for (rva, candidate, path) in directory.mapped(module.candidate_key()) {
                    let Some((pc, mut early)) = Early::bind(
                        machine,
                        (module.base, module.size, module.instance),
                        rva,
                        candidate,
                        path,
                    ) else {
                        continue;
                    };
                    if state.by_pc.contains_key(&pc) || state.startup.contains_key(&pc) {
                        continue;
                    }
                    while probes::diagnostic_ids(&machine.ext)
                        .any(|name| name == u32::MAX - state.next)
                    {
                        state.next += 1;
                    }
                    early.request.id = u32::MAX - state.next;
                    state.next += 1;
                    state.startup.insert(pc, early);
                    startup_changed = true;
                }
            }
        }
    }
    state.image_revision = revision;
    if scopes.is_some() {
        state.scopes = scopes;
    }
    if let Some(scopes) = &state.scopes {
        state
            .by_pc
            .retain(|_, observation| scopes.contains(&observation.dependency.sample));
    }
    state
        .by_pc
        .retain(|_, observation| !damaged.contains(&observation.dependency));
    state
        .by_pc
        .retain(|_, observation| !resolved.iter().any(|known| covers(*known, observation)));
    let mut changed =
        state.by_pc.len() != before || state.startup.len() != before_startup || startup_changed;
    let names: BTreeSet<_> = probes::diagnostic_ids(&machine.ext).collect();
    let retry = std::mem::take(&mut state.retry_reads);
    for (slice, at_read) in restored
        .into_iter()
        .chain(slices)
        .map(|slice| (slice, false))
        .chain(retry.into_iter().map(|slice| (slice, true)))
    {
        if state
            .scopes
            .as_ref()
            .is_some_and(|scopes| !scopes.contains(&slice.sample))
            || damaged.contains(&slice)
            || resolved.iter().any(|known| known.sample == slice.sample)
        {
            continue;
        }
        while names.contains(&(u32::MAX - state.next)) {
            state.next += 1;
        }
        let id = u32::MAX - state.next;
        let Some((pc, observation)) = request(machine, id, slice, at_read) else {
            continue;
        };
        if state.startup.contains_key(&pc) {
            continue;
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = state.by_pc.entry(pc) {
            entry.insert(observation);
            state.next += 1;
            for assemble in [submission, reveal] {
                while names.contains(&(u32::MAX - state.next)) {
                    state.next += 1;
                }
                let candidate = assemble(machine, u32::MAX - state.next, &state.by_pc[&pc]);
                if let Some((site, candidate)) = candidate
                    && !state.startup.contains_key(&site)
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
                image_instance: observation.instance,
                startup: None,
                selector: observation.selector.map(|register| SelectionProbe {
                    sample: observation.dependency.sample,
                    register,
                    destination: match (register, observation.dependency.edge) {
                        (
                            ObservedRegister::Selector(_),
                            Edge::Output {
                                destination, value, ..
                            },
                        ) => Some((destination, value.width)),
                        _ => None,
                    },
                }),
            })
            .chain(state.startup.values().map(|early| probes::Automatic {
                request: early.request.clone(),
                image_instance: early.instance,
                selector: None,
                startup: Some(early.probe),
            }))
            .collect();
        let bindings = probes::automatic(machine, requested);
        state.startup.retain(|_, early| {
            bindings
                .iter()
                .any(|binding| binding.id == early.request.id && binding.at.is_ok())
        });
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
    use adv_machine::text_records::Store;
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

    // spec: WINE-UNIX-14
    #[test]
    fn a_cached_writer_observes_the_only_production_before_the_first_frame() {
        for overwritten in [false, true] {
            run_cached_writer(overwritten);
        }
    }

    fn run_cached_writer(overwritten: bool) {
        use adv_machine::text_records::{self, Map, MoveKind, Plane, Resource, Root};
        use std::path::Path;

        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, false).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap();
        let base = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, 4096, Prot::RW)
            .unwrap();
        let data = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, 4096, Prot::RW)
            .unwrap();
        let start = base + 512;
        let mut code = vec![0xbe];
        code.extend(data.to_le_bytes());
        code.push(0xbf);
        code.extend((data + 4).to_le_bytes());
        code.extend([0xb9, 1, 0, 0, 0, 0x8b, 0x04, 0x8e, 0x89, 0x07]);
        let writer = start + 18;
        machine.cpu.write(start, &code).unwrap();
        machine
            .cpu
            .write(start + code.len() as u32, &[0xc3])
            .unwrap();
        machine.cpu.protect(base, 4096, Prot::RX).unwrap();

        let mut headers = [0; 256];
        headers[..2].copy_from_slice(b"MZ");
        headers[0x3c] = 0x40;
        headers[0x40..0x46].copy_from_slice(b"PE\0\0\x4c\x01");
        headers[0x54] = 96;
        headers[0x58..0x5a].copy_from_slice(&0x10bu16.to_le_bytes());
        for (offset, value) in [(28, base), (32, 4096), (56, 4096), (60, 256)] {
            headers[0x58 + offset..0x5c + offset].copy_from_slice(&value.to_le_bytes());
        }
        adv_nt::identity::note_ntdll(&mut machine, Path::new("fixture.exe"), &headers);
        let image = machine
            .ext
            .get::<adv_nt::identity::Images>()
            .containing(writer)
            .unwrap();
        let prefix = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("text-startup-{}", std::process::id()));
        let directory = Directory::new(&prefix);
        let file = directory.path(image.candidate_key(), writer - base);
        let snapshot = WriterCode {
            base: start,
            writer,
            bytes: code,
        };
        Directory::save(
            &file,
            super::super::text_candidates::Candidate::new(&snapshot, start + 15),
        );
        machine.ext.insert(Some(Directory::new(&prefix)));
        text_records::set(&mut machine.sys, &mut machine.ext, true);
        install(&mut machine);
        assert!(
            machine
                .ext
                .get::<Observations>()
                .startup
                .contains_key(&writer)
        );
        machine.spawn("first production", start, &[], 4096).unwrap();
        machine.run();
        if overwritten {
            machine.cpu.write(data + 4, &[0]).unwrap();
        }

        let memory = Store::Memory(Plane {
            bits: data + 4,
            bpp: 32,
            stride: 4,
            origin: [0, 0],
            size: [1, 1],
        });
        let surface = Store::Resource(Resource {
            allocation: (1, 0),
            subresource: 0,
        });
        let rect = [0, 0, 1, 1];
        {
            let mut records = text_records::records(&machine.ext).unwrap();
            let counts = records.startup_counts();
            assert_eq!(
                (
                    counts.hits,
                    counts.retained,
                    counts.retained_bytes,
                    counts.opening_switches
                ),
                (1, 1, 4, 1)
            );
            records.moved(
                7,
                MoveKind::Upload,
                surface,
                rect,
                memory,
                Some(Map::offset(0, 0)),
                None,
            );
            records.stage_frame(
                1,
                &[Root {
                    window: 1,
                    store: surface,
                    rect,
                }],
            );
            records.delivered_frame(1);
            records.reconcile_startup(1, &mut machine.cpu);
            let frame = records.take_delivered_frames().remove(0);
            if overwritten {
                assert!(frame.windows[0].numbers.is_empty());
                assert_eq!(records.startup_counts().refused, 1);
            } else {
                assert_eq!(frame.windows[0].numbers[0].number, 1);
                assert_eq!(records.startup_counts().saved_windows, 1);
            }
        }
        text_records::learn_writes(&machine.ext, &mut machine.cpu);
        assert_eq!(
            machine.cpu.executor().memory().learning_writes().opened,
            u64::from(overwritten)
        );
        install(&mut machine);
        let observations = machine.ext.get::<Observations>();
        assert!(observations.startup.is_empty());
        assert_eq!(observations.by_pc.contains_key(&writer), !overwritten);
        assert_eq!(file.exists(), !overwritten);
        std::fs::remove_dir_all(prefix).unwrap();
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
                dependency: None,
                timing: Timing::Outputs,
                spans: [None; 2],
            },
            instance: 0,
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
