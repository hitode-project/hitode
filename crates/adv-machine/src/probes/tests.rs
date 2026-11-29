use super::*;
use crate::text_records::{self, Code, ProducedGlyph, TextRecord};
use crate::{Clock, Conv, Dispatch, Env, Outcome, layout::PARK_ADDR};
use adv_cpu::{
    JitCpu,
    backend::{Exit, Guest, GuestExt, Reg, asm::Asm},
    integer::{Address, Reg as Register},
};

const CODE: u32 = 0x400000;
const DATA: u32 = 0x410000;
/// Where the probed `mov eax, [esi]` lies in the image at CODE.
const LOAD: u32 = 6;

/// A host call that records a produced glyph, standing for what host
/// frontends record.
fn note(env: &mut Env<'_>) -> Outcome {
    let thread = text_records::thread(env);
    if let Some(mut records) = text_records::records(env.ext) {
        let sequence = records.sequence();
        records.push(TextRecord::Glyph(ProducedGlyph {
            sequence,
            thread,
            dc: None,
            font: 0,
            face: String::new(),
            height: 0,
            code: Code::Unicode(0x48),
            buffer: 0,
            len: 0,
        }));
    }
    Outcome::Return(0)
}

struct Binding;
impl crate::Resolver for Binding {
    fn provides(&self, _: &str) -> bool {
        true
    }
    fn host_fn(&self, _: &str, _: &str) -> Option<crate::HostFn> {
        Some(crate::HostFn {
            conv: Conv::Stdcall { argc: 0 },
            handler: note,
            data: 0,
            trace: false,
            guest: None,
            leaf: None,
        })
    }
}

/// A machine whose image at CODE runs `call note; mov eax, [esi]; call
/// note` with ESI at "Hi", records on.
fn machine(native: bool) -> Machine<JitCpu> {
    let mut machine = Machine::new(
        JitCpu::new(PARK_ADDR, native).unwrap(),
        Binding,
        Clock::virtual_time(),
    )
    .unwrap();
    machine.spawn("probe test", CODE, &[], 65536).unwrap();
    machine.cpu.map(CODE, 0x4000, Prot::RX).unwrap();
    machine.cpu.map(DATA, 0x4000, Prot::RW).unwrap();
    let target = machine.resolve_import("fixture.dll", "note").unwrap();
    machine.cpu.write_u32(DATA + 16, target).unwrap();
    machine.cpu.write(DATA + 32, b"Hi\0").unwrap();
    let mut code = Asm::new(CODE);
    code.bytes.extend_from_slice(&[0xff, 0x15]);
    code.bytes.extend_from_slice(&(DATA + 16).to_le_bytes());
    assert_eq!(code.bytes.len() as u32, LOAD);
    code.bytes.extend_from_slice(&[0x8b, 0x06, 0xff, 0x15]);
    code.bytes.extend_from_slice(&(DATA + 16).to_le_bytes());
    code.jmp(PARK_ADDR);
    machine.cpu.write(CODE, &code.bytes).unwrap();
    text_records::set(&mut machine.sys, &mut machine.ext, true);
    machine
}

fn run(machine: &mut Machine<JitCpu>) {
    machine.cpu.set_reg(Reg::Eip, CODE);
    machine.cpu.set_reg(Reg::Esp, DATA + 0x3f00);
    machine.cpu.set_reg(Reg::Esi, DATA + 32);
    let mut dispatch = Dispatch {
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        parked: None,
        yield_on_frame: false,
        defer_work: false,
        computation: false,
    };
    assert!(matches!(machine.cpu.run(&mut dispatch), Exit::Parked));
}

// spec: EXEC-WATCH-1 WINE-UNIX-8
#[test]
fn a_watched_write_joins_host_records_in_commit_order() {
    for native in [true, false] {
        let mut machine = machine(native);
        // `mov [esi], eax` in place of the load, into the watched "Hi".
        machine.cpu.write(CODE + LOAD, &[0x89, 0x06]).unwrap();
        assert!(machine.cpu.watch_writes(1, DATA + 33, 2));
        run(&mut machine);
        let thread = machine.sys.contexts[machine.sys.current as usize].tid;
        let records = text_records::take(&mut machine.ext).records;
        let kinds: Vec<_> = records
            .iter()
            .map(|record| match record {
                TextRecord::Glyph(_) => None,
                TextRecord::Watch(watch) => Some((watch.thread, watch.watch, watch.end)),
                other => panic!("{other:?}"),
            })
            .collect();
        let wrote = text_records::WatchEnd::Wrote {
            address: DATA + 33,
            len: 2,
            writer: Some(CODE + LOAD),
        };
        assert_eq!(
            kinds,
            [None, Some((thread, 1, wrote)), None],
            "native {native}"
        );
        // The watch ended with that write: running again records none.
        run(&mut machine);
        let records = text_records::take(&mut machine.ext).records;
        assert!(records.iter().all(|r| matches!(r, TextRecord::Glyph(_))));
    }
}

fn request(id: u32, rva: u32, bytes: &[u8]) -> Request {
    let esi = Register {
        index: 6,
        shift: 0,
        width: 4,
    };
    let span = Span {
        address: Address {
            base: Some(esi),
            index: None,
            scale: 1,
            displacement: 0,
            word: false,
            fs: false,
        },
        operand: false,
        length: Length::Terminated { unit: 1 },
    };
    Request {
        id,
        image: Some((CODE, 0x4000)),
        rva,
        bytes: bytes.to_vec(),
        dependency: None,
        timing: Timing::Inputs,
        spans: [Some(span), None],
    }
}

// spec: WINE-UNIX-14 EXEC-WATCH-1
#[test]
fn a_first_production_can_be_joined_only_to_its_unchanged_delivered_source() {
    use crate::text_records::{Map, MoveKind, Plane, Resource, Root, StartupProbe, Store};
    for native in [false, true] {
        for (overwritten, unloaded) in [(false, false), (true, false), (false, true)] {
            let mut machine = machine(native);
            machine.cpu.write(CODE + LOAD, &[0x89, 0x06]).unwrap();
            let mut recipe = request(7, LOAD, &[0x89, 0x06]);
            recipe.timing = Timing::Outputs;
            recipe.spans = [None; SPANS];
            assert_eq!(install(&mut machine, &[recipe])[0].at, Ok(CODE + LOAD));
            let register = Register {
                index: 1,
                shift: 0,
                width: 4,
            };
            let startup = StartupProbe {
                register,
                destination: Address {
                    base: Some(Register {
                        index: 6,
                        ..register
                    }),
                    index: None,
                    scale: 1,
                    displacement: 0,
                    word: false,
                    fs: false,
                },
                width: 4,
            };
            text_records::records(&machine.ext)
                .unwrap()
                .set_startup_probes([(7, startup)].into_iter(), &mut machine.cpu);
            machine.cpu.set_reg(Reg::Ecx, 41);
            run(&mut machine);
            if unloaded {
                machine.cpu.unmap(CODE, 0x4000).unwrap();
                let mut records = text_records::records(&machine.ext).unwrap();
                records.set_startup_probes(std::iter::empty(), &mut machine.cpu);
                assert_eq!(
                    (
                        records.startup_counts().discarded,
                        records.startup_counts().discarded_bytes
                    ),
                    (1, 4)
                );
                assert!(!machine.cpu.write_watch_active(1));
                continue;
            }
            let store = Store::Memory(Plane {
                bits: DATA + 32,
                bpp: 32,
                stride: 4,
                origin: [0, 0],
                size: [1, 1],
            });
            let rect = [0, 0, 1, 1];

            if overwritten {
                machine.cpu.write(DATA + 32, &[0]).unwrap();
            }
            let target = Store::Resource(Resource {
                allocation: (2, 0),
                subresource: 0,
            });
            let root = Root {
                window: 1,
                store: target,
                rect,
            };
            {
                let mut records = text_records::records(&machine.ext).unwrap();
                records.moved(
                    7,
                    MoveKind::Upload,
                    target,
                    rect,
                    store,
                    Some(Map::offset(0, 0)),
                    None,
                );
                records.stage_frame(1, &[root]);
                let before = records.startup_counts();
                assert_eq!(
                    (before.hits, before.retained, before.retained_bytes),
                    (1, 1, 4)
                );
                assert!(records.take_delivered_frames().is_empty());
                records.delivered_frame(1);
                records.reconcile_startup(1, &mut machine.cpu);
                let frame = records.take_delivered_frames().remove(0);
                let (joined, refused) = records.take_startup_results();
                let counts = records.startup_counts();
                if overwritten {
                    assert!(frame.windows[0].numbers.is_empty());
                    assert_eq!(counts.refused, 1);
                    assert_eq!(refused.into_iter().collect::<Vec<_>>(), [7]);
                    assert!(joined.is_empty());
                } else {
                    let [number] = frame.windows[0].numbers.as_slice() else {
                        panic!("{frame:?}")
                    };
                    assert_eq!(number.source.store, store);
                    assert_eq!(number.number, 41);
                    assert_eq!(joined, [(7, number.source)]);
                    assert!(refused.is_empty());
                    assert_eq!((counts.joined, counts.saved_windows), (1, 1));
                }
            }
            text_records::learn_writes(&machine.ext, &mut machine.cpu);
            assert_eq!(
                machine.cpu.executor().memory().learning_writes().opened,
                u64::from(overwritten)
            );
        }
    }
}

// spec: EXEC-PROBE-1 WINE-UNIX-8
#[test]
fn hits_join_host_records_in_commit_order() {
    for native in [true, false] {
        let mut machine = machine(native);
        let bindings = install(&mut machine, &[request(7, LOAD, &[0x8b, 0x06])]);
        assert_eq!(bindings[0].at, Ok(CODE + LOAD));
        for _ in 0..3 {
            run(&mut machine);
        }
        let thread = machine.sys.contexts[machine.sys.current as usize].tid;
        let records = text_records::take(&mut machine.ext).records;
        let sequences: Vec<u64> = records.iter().map(TextRecord::sequence).collect();
        assert_eq!(sequences, (0..10).collect::<Vec<_>>());
        let TextRecord::Probes(installed) = &records[0] else {
            panic!("{:?}", records[0]);
        };
        assert_eq!((installed.generation, &installed.bindings), (1, &bindings));
        for round in records[1..].chunks(3) {
            let [
                TextRecord::Glyph(_),
                TextRecord::Probe(hit),
                TextRecord::Glyph(_),
            ] = round
            else {
                panic!("native {native}: {round:?}");
            };
            assert_eq!((hit.probe, hit.generation, hit.thread), (7, 1, thread));
            assert_eq!((hit.pc, hit.regs[6]), (CODE + LOAD, DATA + 32));
            let span = hit.spans[0].as_ref().unwrap();
            assert_eq!(
                (span.bytes.as_slice(), span.end),
                (&b"Hi"[..], End::Terminated)
            );
        }
    }
}

// spec: WINE-UNIX-12 EXEC-PROBE-1
#[test]
fn an_automatic_selection_retains_the_number_from_the_committed_hit() {
    use crate::text_records::{ObservedRegister, ObservedValue, Resource, Sample, Store};
    let mut machine = machine(true);
    let sample = Sample {
        store: Store::Resource(Resource {
            allocation: (1, 0),
            subresource: 0,
        }),
        version: 1,
        rect: Some([0, 0, 4, 4]),
    };
    let mut recipe = request(9, LOAD, &[0x8b, 0x06]);
    recipe.timing = Timing::Outputs;
    recipe.spans = [None; SPANS];
    install(&mut machine, &[recipe]);
    text_records::records(&machine.ext).unwrap().set_selectors(
        [(
            9,
            Some(crate::text_records::SelectionProbe {
                sample,
                register: ObservedRegister::Selector(Register {
                    index: 0,
                    shift: 0,
                    width: 2,
                }),
                destination: None,
            }),
        )]
        .into_iter(),
    );
    run(&mut machine);
    let batch = text_records::take(&mut machine.ext);
    let selected: Vec<_> = batch
        .records
        .iter()
        .filter_map(|record| match record {
            TextRecord::Probe(hit) => hit.selection,
            _ => None,
        })
        .collect();
    assert_eq!(
        selected,
        [(
            sample,
            ObservedValue::Number(u32::from(u16::from_le_bytes(*b"Hi")))
        )]
    );
    assert_eq!(machine.cpu.executor().probe_counts().bytes, 0);
}

// spec: EXEC-PROBE-1
#[test]
fn probes_are_bound_only_where_the_guest_runs_their_bytes() {
    let mut machine = machine(true);
    machine
        .sys
        .redirects
        .insert(CODE + 0x100, (CODE, vec![0x55, 0x8b, 0xec].into()));
    let elsewhere = |request: Request, image| Request { image, ..request };
    let bindings = install(
        &mut machine,
        &[
            request(1, LOAD, &[0x8b, 0x06]),
            request(1, LOAD, &[0x8b, 0x06]),
            elsewhere(request(2, LOAD, &[0x8b, 0x06]), None),
            request(3, 0x3fff, &[0x8b, 0x06]),
            elsewhere(request(4, 0, &[0x8b, 0x06]), Some((DATA, 0x4000))),
            request(5, LOAD, &[0x8b, 0x07]),
            request(6, 0x101, &[0x00]),
            request(7, LOAD - 6, &[0xff, 0x15, 0x10, 0x00, 0x41, 0x00]),
        ],
    );
    let at: Vec<_> = bindings.iter().map(|binding| binding.at.clone()).collect();
    assert_eq!(
        &at[..7],
        &[
            Ok(CODE + LOAD),
            Err(Unbound::Duplicate),
            Err(Unbound::NoImage),
            Err(Unbound::OutsideImage),
            Err(Unbound::NotExecutable),
            Err(Unbound::Differs),
            Err(Unbound::Replaced),
        ]
    );
    // Translated code cannot see an indirect call commit.
    assert!(matches!(at[7], Err(Unbound::Refused(_))), "{:?}", at[7]);
}

// spec: EXEC-PROBE-1 WINE-UNIX-8
#[test]
fn a_probe_whose_bytes_change_reports_once_and_then_nothing() {
    for native in [true, false] {
        let mut machine = machine(native);
        install(&mut machine, &[request(7, LOAD, &[0x8b, 0x06])]);
        run(&mut machine);
        // mov eax, [esi] becomes mov eax, [edi], which reads the same.
        machine.cpu.write(CODE + LOAD, &[0x8b, 0x07]).unwrap();
        machine.cpu.set_reg(Reg::Edi, DATA + 32);
        run(&mut machine);
        run(&mut machine);
        let kinds: Vec<&str> = text_records::take(&mut machine.ext)
            .records
            .iter()
            .map(|record| match record {
                TextRecord::Probes(_) => "installed",
                TextRecord::Glyph(_) => "glyph",
                TextRecord::Probe(_) => "hit",
                TextRecord::Stale(stale) => {
                    assert_eq!((stale.probe, stale.generation), (7, 1));
                    "stale"
                }
                other => panic!("{other:?}"),
            })
            .collect();
        let expected = [
            "installed",
            "glyph",
            "hit",
            "glyph",
            "glyph",
            "stale",
            "glyph",
            "glyph",
            "glyph",
        ];
        assert_eq!(kinds, expected, "native {native}");
    }
}
