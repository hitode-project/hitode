//! Authored programs run probed instructions in the interpreter
//! (EXEC-PROBE-1): one hit per committed instruction, in order with host
//! calls, none for faulting attempts, and one for a REP across slices.
use super::*;
use adv_cpu_core::integer::{Address, Reg};
use adv_cpu_core::memory::{EXEC, READ, WRITE};
use adv_cpu_core::probe::{End, Hit, Length, Probe, Publish, Report, Sink, Span, Timing};
use std::{cell::RefCell, rc::Rc};

const CODE: u32 = 0x400000;
const DATA: u32 = 0x410000;
const SPARE: u32 = 0x420000;
const ESI: Reg = Reg {
    index: 6,
    shift: 0,
    width: 4,
};

#[derive(Debug, PartialEq)]
enum Event {
    Hit(Box<Hit>),
    Stale(u32),
    Host(u32),
}

/// A handler whose sink and host calls write one log.
struct Recorder(Rc<RefCell<Vec<Event>>>);

/// The recorder's log, as the sink sees it.
struct Log(Rc<RefCell<Vec<Event>>>);

impl Publish for Log {
    fn publish(&self, thread: u32, report: Report<'_>) -> bool {
        assert_eq!(thread, 7);
        self.0.borrow_mut().push(match report {
            Report::Hit(hit) => Event::Hit(Box::new(hit.clone())),
            Report::Stale(id) => Event::Stale(id),
        });
        true
    }
}

impl ExecutionTrap for Recorder {
    fn probe_sink(&self) -> Option<Sink> {
        Some(Sink {
            to: Rc::new(Log(Rc::clone(&self.0))),
            thread: 7,
        })
    }

    fn call(&mut self, _: &mut CpuState, _: &mut Memory, vector: u32) -> Result<bool, String> {
        self.0.borrow_mut().push(Event::Host(vector));
        Ok(false)
    }
}

fn executor(code: &[u8]) -> Executor {
    let mut memory = Memory::reserve(CODE, 0x30000).unwrap();
    memory.map(CODE, 0x1000, READ | WRITE | EXEC).unwrap();
    memory.map(DATA, 0x1000, READ | WRITE).unwrap();
    memory.write(CODE, code).unwrap();
    memory.write(DATA, b"Hi\0").unwrap();
    let mut cpu = Executor::create(memory, false).unwrap();
    cpu.state.eip = CODE;
    cpu
}

fn probe(id: u32, pc: u32, bytes: &[u8], timing: Timing, span: Option<Span>) -> Probe {
    Probe {
        id,
        pc,
        bytes: bytes.into(),
        dependency: None,
        timing,
        spans: [span, None],
    }
}

fn at(base: Option<Reg>, displacement: u32, length: Length) -> Option<Span> {
    Some(Span {
        address: Address {
            base,
            index: None,
            scale: 1,
            displacement,
            word: false,
            fs: false,
        },
        operand: false,
        length,
    })
}

/// Run with `recorder` as the handler, translating where `cpu` does.
fn run(cpu: &mut Executor, recorder: &mut Recorder, stop: u32, budget: u64) -> RunOutcome {
    cpu.run_with_traps(stop, budget, recorder, false).unwrap()
}

fn hits(log: &[Event]) -> Vec<(u32, [u32; 8])> {
    log.iter()
        .filter_map(|event| match event {
            Event::Hit(hit) => Some((hit.probe, hit.regs)),
            _ => None,
        })
        .collect()
}

// spec: EXEC-WATCH-3, A64-MEM-7
#[cfg(native)]
#[test]
fn a_read_watch_observes_input_before_replay_and_releases_the_native_read() {
    use adv_cpu_core::memory::ReadObservation;

    #[derive(Default)]
    struct Observer(Vec<ReadObservation>);

    impl ExecutionTrap for Observer {
        fn read_watch(&mut self, state: &mut CpuState, memory: &mut Memory, read: ReadObservation) {
            assert_eq!((state.eip, state.regs[0], state.regs[6]), (CODE, 0, DATA));
            memory.unwatch_reads(read.watch);
            self.0.push(read);
        }

        fn call(&mut self, _: &mut CpuState, _: &mut Memory, vector: u32) -> Result<bool, String> {
            panic!("unexpected trap {vector}");
        }
    }

    for checks in [crate::native::Checks::Adaptive, crate::native::Checks::All] {
        let mut cpu = Executor::address_space().unwrap();
        cpu.map(CODE, 0x4000, READ | WRITE | EXEC).unwrap();
        cpu.map(DATA, 0x4000, READ | WRITE).unwrap();
        // mov eax, [esi]
        cpu.write(CODE, &[0x8b, 0x06]).unwrap();
        cpu.write(DATA, &[1, 2, 3, 4]).unwrap();
        let native = cpu.native.as_mut().unwrap();
        native.first_visits = false;
        native.checks = checks;
        let run = |cpu: &mut Executor, observer: &mut Observer| {
            cpu.state.eip = CODE;
            cpu.state.regs[0] = 0;
            cpu.state.regs[6] = DATA;
            assert_eq!(
                cpu.run_with_traps(CODE + 2, 10, observer, false).unwrap(),
                RunOutcome::ReachedStop
            );
            assert_eq!(cpu.state.regs[0], 0x0403_0201);
        };
        let mut observer = Observer::default();
        run(&mut cpu, &mut observer);
        let code_bytes = cpu.stats.native_code_bytes;
        let interpreted = cpu.stats.interpreter_instructions;
        let reads = cpu.faults.values().sum::<u64>();
        assert!(cpu.memory.watch_reads(7, DATA + 2, 1));
        assert_eq!(cpu.memory.read(DATA, 4).unwrap(), [1, 2, 3, 4]);
        run(&mut cpu, &mut observer);
        run(&mut cpu, &mut observer);
        assert_eq!(
            observer.0,
            [ReadObservation {
                watch: 7,
                address: DATA,
                len: 4,
                fault: true,
            }]
        );
        assert_eq!(cpu.stats.native_code_bytes, code_bytes);
        assert_eq!(cpu.stats.interpreter_instructions - interpreted, 1);
        assert_eq!(cpu.faults.values().sum::<u64>() - reads, 1);
    }
}

// spec: EXEC-PROBE-1
#[test]
fn probed_instructions_record_each_commit_in_order_with_host_calls() {
    // mov esi, DATA; mov ebx, 2
    // again: mov eax, [esi] (probe 1, inputs); int 0x2e; inc ecx (probe 2,
    // outputs); dec ebx; jnz again; end:
    let mut code = vec![0xbe];
    code.extend(DATA.to_le_bytes());
    code.extend([0xbb, 2, 0, 0, 0]);
    let again = CODE + code.len() as u32;
    code.extend([0x8b, 0x06, 0xcd, 0x2e, 0x41, 0x4b, 0x75, 0xf8]);
    let end = CODE + code.len() as u32;
    let mut cpu = executor(&code);
    let terminated = Length::Terminated { unit: 1 };
    assert_eq!(
        cpu.set_probes(vec![
            probe(
                1,
                again,
                &[0x8b, 0x06],
                Timing::Inputs,
                at(Some(ESI), 0, terminated),
            ),
            probe(2, again + 4, &[0x41], Timing::Outputs, None),
        ]),
        []
    );
    let log = Rc::default();
    let mut recorder = Recorder(Rc::clone(&log));
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 1000),
        RunOutcome::ReachedStop
    );
    let log = log.borrow();
    let order: Vec<_> = log
        .iter()
        .map(|event| match event {
            Event::Hit(hit) => hit.probe,
            Event::Host(vector) => *vector + 100,
            Event::Stale(_) => unreachable!(),
        })
        .collect();
    assert_eq!(order, [1, 146, 2, 1, 146, 2]);
    let Event::Hit(first) = &log[0] else {
        unreachable!()
    };
    assert_eq!(
        (first.bytes(0), first.spans[0].unwrap().end),
        (&b"Hi"[..], End::Terminated)
    );
    // Inputs are read before the load, outputs after the increment.
    let regs = hits(&log);
    assert_eq!((regs[0].1[0], regs[1].1[1], regs[3].1[1]), (0, 1, 2));
    assert_eq!(regs[2].1[0], u32::from_le_bytes(*b"Hi\0\0"));
    assert_eq!(cpu.probe_counts().published, 4);
    assert_eq!(cpu.probe_counts().bytes, 512);
}

// spec: EXEC-WATCH-2
#[cfg(native)]
#[test]
fn a_write_exemption_distinguishes_callers_of_the_same_store() {
    use adv_cpu_core::memory::{LearningWrites, WriteCaller, WriteEvent, WriteExemption};

    for checks in [crate::native::Checks::Adaptive, crate::native::Checks::All] {
        let mut cpu = Executor::address_space().unwrap();
        cpu.map(CODE, 0x4000, READ | WRITE | EXEC).unwrap();
        cpu.map(DATA, 0x4000, READ | WRITE).unwrap();
        // mov [esi], eax
        cpu.write(CODE, &[0x89, 0x06]).unwrap();
        let native = cpu.native.as_mut().unwrap();
        native.first_visits = false;
        native.checks = checks;

        let stack = DATA + 0x1000;
        let expected = CODE + 128;
        assert!(cpu.memory.watch_learning_writes(
            3,
            DATA,
            4,
            vec![WriteExemption {
                writer: CODE,
                address: DATA,
                len: 4,
                caller: Some(WriteCaller {
                    stack_offset: 4,
                    return_address: expected
                }),
            }]
        ));
        let store = |cpu: &mut Executor, caller: u32, value: u32| {
            cpu.memory.write(stack + 4, &caller.to_le_bytes()).unwrap();
            cpu.state.eip = CODE;
            cpu.state.regs[0] = value;
            cpu.state.regs[4] = stack;
            cpu.state.regs[6] = DATA;
            assert_eq!(cpu.run(CODE + 2, 10).unwrap(), RunOutcome::ReachedStop);
            assert_eq!(cpu.memory.read(DATA, 4).unwrap(), value.to_le_bytes());
        };
        store(&mut cpu, expected, 11);
        assert!(cpu.memory.write_watch_active(3));
        assert!(!cpu.memory.has_write_events());
        store(&mut cpu, expected + 5, 22);
        assert_eq!(
            cpu.memory.take_write_events(),
            [WriteEvent::Wrote {
                watch: 3,
                address: DATA,
                len: 4,
                writer: Some(CODE),
            }]
        );
        assert_eq!(
            cpu.memory.learning_writes(),
            LearningWrites {
                opened: 1,
                consumed: 1,
                exempt: 1,
                protection_switches: 2,
            }
        );
    }
}

// spec: EXEC-PROBE-1 WINE-UNIX-12
#[test]
fn an_immutable_submission_needs_one_hit_across_repeated_selection() {
    let mut code = vec![0xbe];
    code.extend(DATA.to_le_bytes());
    code.extend([0xb9, 12, 0, 0, 0]);
    let selection = CODE + code.len() as u32;
    code.extend([0x8b, 0x06, 0x49, 0x75, 0xfb]);
    let stop = CODE + code.len() as u32;
    let code = code.as_slice();
    for whole in [false, true] {
        #[cfg(not(native))]
        let mut cpu = executor(code);
        #[cfg(native)]
        let mut cpu = translating(code);
        cpu.memory.protect(DATA, 4096, READ).unwrap();
        let log = Rc::default();
        let mut recorder = Recorder(Rc::clone(&log));
        for _ in 0..2 {
            cpu.state.eip = CODE;
            #[cfg(native)]
            run_to(&mut cpu, &mut recorder, stop);
            #[cfg(not(native))]
            assert_eq!(
                run(&mut cpu, &mut recorder, stop, 100),
                RunOutcome::ReachedStop
            );
        }
        let epochs = cpu.memory.epoch;
        let windows = cpu.memory.learning_writes();
        let recipe = if whole {
            probe(
                1,
                CODE,
                &code[..5],
                Timing::Outputs,
                at(Some(ESI), 0, Length::Bytes(2)),
            )
        } else {
            probe(1, selection, &[0x8b, 0x06], Timing::Outputs, None)
        };
        assert_eq!(cpu.set_probes(vec![recipe]), []);
        let compilations = cpu.stats.compilations;
        #[cfg(native)]
        let learning_calls = cpu.native.as_ref().unwrap().diagnostics.probe_calls;
        let (hits, bytes) = if whole { (1, 2) } else { (12, 0) };
        for _ in 0..4 {
            log.borrow_mut().clear();
            cpu.state.eip = CODE;
            #[cfg(native)]
            run_to(&mut cpu, &mut recorder, stop);
            #[cfg(not(native))]
            assert_eq!(
                run(&mut cpu, &mut recorder, stop, 100),
                RunOutcome::ReachedStop
            );
        }
        let counts = cpu.probe_counts();
        assert_eq!((counts.published, counts.bytes), (4 * hits, 4 * bytes));
        if whole {
            let log = log.borrow();
            let [Event::Hit(hit)] = log.as_slice() else {
                panic!("{log:?}");
            };
            assert_eq!(hit.bytes(0), b"Hi");
            assert_eq!(hit.spans[0].unwrap().end, End::Complete);
        }
        #[cfg(native)]
        {
            assert_eq!(
                cpu.stats.compilations - compilations,
                if whole { 3 } else { 1 }
            );
            assert_eq!(
                cpu.native.as_ref().unwrap().diagnostics.probe_calls - learning_calls,
                4 * hits
            );
        }
        #[cfg(not(native))]
        assert_eq!(cpu.stats.compilations, compilations);
        let compilations = cpu.stats.compilations;
        #[cfg(native)]
        let calls = cpu.native.as_ref().unwrap().diagnostics.probe_calls;
        cpu.state.eip = CODE;
        log.borrow_mut().clear();
        #[cfg(native)]
        run_to(&mut cpu, &mut recorder, stop);
        #[cfg(not(native))]
        assert_eq!(
            run(&mut cpu, &mut recorder, stop, 100),
            RunOutcome::ReachedStop
        );
        let after = cpu.probe_counts();
        assert_eq!(
            (
                after.published - counts.published,
                after.bytes - counts.bytes
            ),
            (hits, bytes)
        );
        #[cfg(native)]
        assert_eq!(
            cpu.native.as_ref().unwrap().diagnostics.probe_calls - calls,
            hits
        );
        assert_eq!(cpu.stats.compilations, compilations);
        assert_eq!(cpu.memory.epoch, epochs);
        assert_eq!(cpu.memory.learning_writes(), windows);
    }
}

// spec: EXEC-PROBE-2 WINE-UNIX-13
#[test]
fn changing_only_the_upstream_branch_retires_a_learned_site() {
    // test ecx, ecx; je stop; inc eax; stop:
    let code = [0x85, 0xc9, 0x74, 1, 0x40];
    let stop = CODE + code.len() as u32;
    #[cfg(native)]
    let mut cpu = translating(&code);
    #[cfg(not(native))]
    let mut cpu = executor(&code);
    let log = Rc::default();
    let mut recorder = Recorder(Rc::clone(&log));
    let mut recipe = probe(1, CODE + 4, &[0x40], Timing::Outputs, None);
    recipe.dependency = Some(adv_cpu_core::probe::Dependency {
        address: CODE,
        bytes: code.into(),
        backing: None,
    });
    assert!(cpu.set_probes(vec![recipe]).is_empty());
    assert_eq!(cpu.probe_counts().dependency_bytes, code.len() as u64);
    cpu.state.regs[1] = 1;
    assert_eq!(
        run(&mut cpu, &mut recorder, stop, 100),
        RunOutcome::ReachedStop
    );
    assert_eq!(cpu.probe_counts().published, 1);
    log.borrow_mut().clear();
    #[cfg(native)]
    let learning = (
        cpu.native.as_ref().unwrap().diagnostics.probe_calls,
        cpu.stats.compilations,
    );

    let windows = cpu.memory.learning_writes();
    // Invert the branch and choose the same successor with different inputs.
    cpu.memory.write(CODE + 2, &[0x75]).unwrap();
    assert!(cpu.memory.matches(CODE + 4, &[0x40]));
    cpu.state.eip = CODE;
    cpu.state.regs[1] = 0;
    assert_eq!(
        run(&mut cpu, &mut recorder, stop, 100),
        RunOutcome::ReachedStop
    );
    assert_eq!(&*log.borrow(), &[Event::Stale(1)]);
    assert_eq!(cpu.state.regs[0], 2);
    assert_eq!(cpu.probe_counts().published, 1);
    assert_eq!(cpu.probe_counts().stale, 1);
    assert_eq!(cpu.probe_counts().bytes, 0);
    assert_eq!(cpu.probe_counts().dependency_bytes, code.len() as u64);
    assert_eq!(cpu.memory.learning_writes(), windows);
    #[cfg(native)]
    {
        assert_eq!(learning, (0, 0));
        assert_eq!(
            cpu.native.as_ref().unwrap().diagnostics.probe_calls - learning.0,
            1
        );
        assert_eq!(cpu.stats.compilations - learning.1, 1);
    }
}

// spec: EXEC-PROBE-2 WINE-UNIX-13
#[test]
fn replacing_a_backing_with_identical_bytes_retires_the_old_observation() {
    let code = [0x40];
    let mut cpu = executor(&code);
    let log = Rc::default();
    let mut recorder = Recorder(Rc::clone(&log));
    let mut recipe = probe(1, CODE, &code, Timing::Outputs, None);
    recipe.dependency = Some(adv_cpu_core::probe::Dependency {
        address: CODE,
        bytes: code.into(),
        backing: Some((DATA, 2)),
    });
    let windows = cpu.memory.learning_writes();
    assert!(cpu.set_probes(vec![recipe]).is_empty());
    cpu.memory.unmap(DATA, 4096).unwrap();
    cpu.memory.map(DATA, 4096, READ | WRITE).unwrap();
    cpu.memory.write(DATA, b"Hi\0").unwrap();
    assert!(cpu.memory.matches(DATA, b"Hi\0"));
    assert_eq!(
        run(&mut cpu, &mut recorder, CODE + 1, 100),
        RunOutcome::ReachedStop
    );
    assert_eq!(&*log.borrow(), &[Event::Stale(1)]);
    assert_eq!(cpu.probe_counts().published, 0);
    assert_eq!(cpu.probe_counts().bytes, 0);
    assert_eq!(cpu.memory.learning_writes(), windows);
}

#[cfg(native)]
// spec: EXEC-PROBE-2 EXEC-WATCH-1 WINE-UNIX-14
#[test]
fn a_native_startup_witness_catches_the_next_store_in_the_same_run() {
    struct Witness;

    impl Publish for Witness {
        fn publish(&self, _: u32, _: Report<'_>) -> bool {
            true
        }

        fn committed(&self, _: u32, _: &Hit, memory: &mut Memory) -> bool {
            assert!(memory.watch_writes(9, DATA, 4));
            true
        }
    }

    impl ExecutionTrap for Witness {
        fn probe_sink(&self) -> Option<Sink> {
            Some(Sink {
                to: Rc::new(Self),
                thread: 7,
            })
        }

        fn call(&mut self, _: &mut CpuState, _: &mut Memory, _: u32) -> Result<bool, String> {
            unreachable!()
        }
    }

    let mut code = vec![0xbf];
    code.extend(DATA.to_le_bytes());
    code.extend([
        0xb9, 12, 0, 0, 0, 0x89, 0x07, 0xc6, 0x07, 0x12, 0x49, 0x75, 0xf8,
    ]);
    let end = CODE + code.len() as u32;
    let mut cpu = translating(&code);
    for _ in 0..2 {
        cpu.state.eip = CODE;
        run_to(&mut cpu, &mut Witness, end);
    }
    assert!(
        cpu.set_probes(vec![probe(
            1,
            CODE + 10,
            &[0x89, 0x07],
            Timing::Outputs,
            None
        )])
        .is_empty()
    );
    for _ in 0..2 {
        cpu.state.eip = CODE;
        let before = cpu.memory.epoch;
        run_to(&mut cpu, &mut Witness, end);
        assert_eq!(cpu.memory.epoch - before, 24);
        assert_eq!(
            cpu.memory.take_write_events(),
            vec![
                adv_cpu_core::memory::WriteEvent::Wrote {
                    watch: 9,
                    address: DATA,
                    len: 1,
                    writer: Some(CODE + 12),
                };
                12
            ]
        );
    }
    assert_eq!(cpu.probe_counts().published, 24);
    assert!(cpu.native.as_ref().unwrap().diagnostics.probe_calls > 0);
}

// spec: EXEC-PROBE-1
#[test]
fn a_rep_records_once_across_slices_and_saved_contexts() {
    // mov esi, DATA; mov edi, SPARE; mov ecx, 300; rep movsb; end:
    let mut code = vec![0xbe];
    code.extend(DATA.to_le_bytes());
    code.push(0xbf);
    code.extend(SPARE.to_le_bytes());
    code.extend([0xb9, 0x2c, 1, 0, 0]);
    let rep = CODE + code.len() as u32;
    code.extend([0xf3, 0xa4]);
    let end = CODE + code.len() as u32;
    let mut cpu = executor(&code);
    cpu.memory.map(SPARE, 0x1000, READ | WRITE).unwrap();
    assert_eq!(
        cpu.set_probes(vec![probe(5, rep, &[0xf3, 0xa4], Timing::Inputs, None)]),
        []
    );
    let log = Rc::default();
    let mut recorder = Recorder(Rc::clone(&log));
    assert_eq!(run(&mut cpu, &mut recorder, end, 103), RunOutcome::Budget);
    assert_eq!(cpu.state.eip, rep);
    let saved = cpu.save_context().unwrap();
    cpu.state = CpuState::default();
    cpu.restore_context(&saved).unwrap();
    assert!(log.borrow().is_empty(), "the REP has not completed");
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 1000),
        RunOutcome::ReachedStop
    );
    let regs = hits(&log.borrow());
    assert_eq!(regs.len(), 1);
    assert_eq!(
        (regs[0].1[1], regs[0].1[6]),
        (300, DATA),
        "the first element's inputs"
    );

    // A thread that leaves a started REP abandons it, then starts afresh.
    cpu.state.eip = CODE;
    assert_eq!(run(&mut cpu, &mut recorder, end, 103), RunOutcome::Budget);
    cpu.state.eip = CODE;
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 1000),
        RunOutcome::ReachedStop
    );
    assert_eq!(hits(&log.borrow()).len(), 2);
    assert_eq!(cpu.probe_counts().abandoned, 1);
}

// spec: EXEC-PROBE-1
#[test]
fn faulting_attempts_and_stale_probes_record_nothing() {
    // mov eax, [SPARE]; end:
    let mut code = vec![0xa1];
    code.extend(SPARE.to_le_bytes());
    let end = CODE + code.len() as u32;
    let mut cpu = executor(&code);
    assert_eq!(
        cpu.set_probes(vec![probe(9, CODE, &code, Timing::Outputs, None)]),
        []
    );
    let log = Rc::default();
    let mut recorder = Recorder(Rc::clone(&log));
    assert!(matches!(
        run(&mut cpu, &mut recorder, end, 100),
        RunOutcome::ReadFault { pc: CODE, .. }
    ));
    assert!(log.borrow().is_empty());
    cpu.memory.map(SPARE, 0x1000, READ).unwrap();
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 100),
        RunOutcome::ReachedStop
    );
    assert_eq!(hits(&log.borrow()).len(), 1);
    assert_eq!(
        (cpu.probe_counts().failed, cpu.probe_counts().published),
        (1, 1)
    );

    // New bytes at the address: one stale report, then no hits.
    cpu.memory.write(CODE + 1, &DATA.to_le_bytes()).unwrap();
    for _ in 0..2 {
        cpu.state.eip = CODE;
        assert_eq!(
            run(&mut cpu, &mut recorder, end, 100),
            RunOutcome::ReachedStop
        );
    }
    assert_eq!(log.borrow().last(), Some(&Event::Stale(9)));
    assert_eq!(hits(&log.borrow()).len(), 1);
}

/// A translating executor holding `code` at CODE, read-only once written.
#[cfg(native)]
fn translating(code: &[u8]) -> Executor {
    let mut cpu = Executor::address_space().unwrap();
    cpu.memory.map(CODE, 0x1000, READ | WRITE).unwrap();
    cpu.memory.map(DATA, 0x1000, READ | WRITE).unwrap();
    cpu.memory.map(SPARE, 0x2000, READ | WRITE).unwrap();
    cpu.memory.write(CODE, code).unwrap();
    cpu.memory.write(DATA, b"Hi\0").unwrap();
    cpu.memory.protect(CODE, 0x1000, READ | EXEC).unwrap();
    cpu.state.eip = CODE;
    cpu.state.regs[4] = SPARE + 0x1ff0;
    cpu
}

/// The loop of the first test, run `count` times from CODE: two probes
/// around a host call, then `count` more after the code was translated.
#[cfg(native)]
// spec: EXEC-PROBE-1 A64-CTL-16
#[test]
fn translated_code_records_each_commit_without_the_interpreter() {
    // mov esi, DATA; mov ebx, 100
    // again: mov eax, [esi] (probe 1); int 0x2e; inc ecx (probe 2);
    // cmp ebx, 1 (probe 3, a jump target); dec ebx; jnz again (probe 4); end:
    let mut code = vec![0xbe];
    code.extend(DATA.to_le_bytes());
    code.extend([0xbb, 100, 0, 0, 0]);
    let again = CODE + code.len() as u32;
    code.extend([
        0x8b, 0x06, 0xcd, 0x2e, 0x41, 0x83, 0xfb, 0x01, 0x4b, 0x75, 0xf5,
    ]);
    let end = CODE + code.len() as u32;
    let mut cpu = translating(&code);
    let terminated = Length::Terminated { unit: 1 };
    let probes = vec![
        probe(
            1,
            again,
            &[0x8b, 0x06],
            Timing::Inputs,
            at(Some(ESI), 0, terminated),
        ),
        probe(2, again + 4, &[0x41], Timing::Outputs, None),
        probe(4, again + 9, &[0x75, 0xf5], Timing::Inputs, None),
    ];
    assert_eq!(cpu.set_probes(probes.clone()), []);
    let log = Rc::default();
    let mut recorder = Recorder(Rc::clone(&log));
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 1 << 20),
        RunOutcome::ReachedStop
    );
    let order = |log: &[Event]| -> Vec<u32> {
        log.iter()
            .map(|event| match event {
                Event::Hit(hit) => hit.probe,
                Event::Host(vector) => *vector + 100,
                Event::Stale(_) => unreachable!(),
            })
            .collect()
    };
    assert_eq!(order(&log.borrow()), [1, 146, 2, 4].repeat(100));
    let regs = hits(&log.borrow());
    assert_eq!(regs[4].1[1], 2, "the second increment's output");
    assert_eq!(regs[2].1[3], 99, "the first branch's input EBX");
    if let Event::Hit(first) = &log.borrow()[4] {
        assert_eq!(first.bytes(0), b"Hi");
    } else {
        unreachable!()
    }

    // Steady state: translated code publishes without the interpreter.
    let interpreted = cpu.stats.interpreter_entries;
    log.borrow_mut().clear();
    cpu.state.eip = CODE;
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 1 << 20),
        RunOutcome::ReachedStop
    );
    assert_eq!(order(&log.borrow()), [1, 146, 2, 4].repeat(100));
    assert_eq!(cpu.stats.interpreter_entries, interpreted);
    assert_eq!(cpu.probe_counts().published, 600);

    // Removing them drops the probed units; installing them again over
    // translated code brings them back.
    assert_eq!(cpu.set_probes(Vec::new()), []);
    log.borrow_mut().clear();
    cpu.state.eip = CODE;
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 1 << 20),
        RunOutcome::ReachedStop
    );
    assert_eq!(order(&log.borrow()), [146].repeat(100));
    assert_eq!(cpu.set_probes(probes), []);
    log.borrow_mut().clear();
    cpu.state.eip = CODE;
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 1 << 20),
        RunOutcome::ReachedStop
    );
    assert_eq!(order(&log.borrow()), [1, 146, 2, 4].repeat(100));
}

#[cfg(native)]
// spec: EXEC-PROBE-1 A64-CTL-16
#[test]
fn translated_calls_rep_and_faults_commit_once() {
    const TABLE: u32 = DATA + 0x100;
    // mov ebx, 50
    // again: call f (probe 1, outputs); mov esi, DATA; mov edi, SPARE;
    // mov ecx, 300; rep movsb (probe 2); mov edx, [TABLE + ebx * 4];
    // mov eax, [edx] (probe 3); dec ebx; jnz again; end: ... f: ret
    let mut code = vec![0xbb, 50, 0, 0, 0];
    let again = CODE + code.len() as u32;
    let call = code.len();
    code.extend([0xe8, 0, 0, 0, 0, 0xbe]);
    code.extend(DATA.to_le_bytes());
    code.push(0xbf);
    code.extend(SPARE.to_le_bytes());
    code.extend([0xb9, 0x2c, 1, 0, 0]);
    let rep = CODE + code.len() as u32;
    code.extend([0xf3, 0xa4, 0x8b, 0x14, 0x9d]);
    code.extend(TABLE.to_le_bytes());
    let load = CODE + code.len() as u32;
    code.extend([0x8b, 0x02, 0x4b, 0x75]);
    code.push((again as i64 - (CODE as i64 + code.len() as i64 + 1)) as u8);
    let end = CODE + code.len() as u32;
    let f = end + 16;
    code.resize((f - CODE) as usize, 0x90);
    code.push(0xc3);
    let rel = f.wrapping_sub(again + 5);
    code[call + 1..call + 5].copy_from_slice(&rel.to_le_bytes());
    let call_bytes = code[call..call + 5].to_vec();
    let mut cpu = translating(&code);
    // The load faults once, when EBX is 30.
    let table: Vec<u8> = (0..=50u32)
        .flat_map(|n| if n == 30 { 0x7000_0000 } else { DATA }.to_le_bytes())
        .collect();
    cpu.memory.write(TABLE, &table).unwrap();
    assert_eq!(
        cpu.set_probes(vec![
            probe(1, again, &call_bytes, Timing::Outputs, None),
            probe(2, rep, &[0xf3, 0xa4], Timing::Inputs, None),
            probe(3, load, &[0x8b, 0x02], Timing::Inputs, None),
        ]),
        []
    );
    let log = Rc::default();
    let mut recorder = Recorder(Rc::clone(&log));
    let outcome = run(&mut cpu, &mut recorder, end, 1 << 20);
    assert!(
        matches!(outcome, RunOutcome::ReadFault { pc, .. } if pc == load),
        "{outcome:?}"
    );
    cpu.state.regs[2] = DATA;
    assert_eq!(
        run(&mut cpu, &mut recorder, end, 1 << 20),
        RunOutcome::ReachedStop
    );
    let hits = hits(&log.borrow());
    let ids: Vec<u32> = hits.iter().map(|hit| hit.0).collect();
    assert_eq!(ids, [1, 2, 3].repeat(50));
    // The call's outputs hold the stack with the return address pushed.
    assert_eq!(hits[0].1[4], SPARE + 0x1ff0 - 4);
    assert!(
        hits.iter()
            .filter(|hit| hit.0 == 2)
            .all(|hit| hit.1[1] == 300)
    );
    let counts = cpu.probe_counts();
    assert_eq!((counts.published, counts.failed), (150, 1));
}

#[cfg(native)]
// spec: A64-CTL-16
#[test]
fn translating_executors_refuse_what_they_cannot_see_commit() {
    let mut cpu = translating(&[0x90]);
    for bytes in [
        &[0xc3][..],
        &[0xff, 0xd0],
        &[0xd9, 0xe8],
        &[0x66, 0xdd, 0x00],
    ] {
        let refused = cpu.set_probes(vec![probe(1, CODE, bytes, Timing::Inputs, None)]);
        assert_eq!(refused.len(), 1, "{bytes:x?}");
    }
    let branch = |timing| vec![probe(1, CODE, &[0x75, 0x00], timing, None)];
    assert_eq!(cpu.set_probes(branch(Timing::Outputs)).len(), 1);
    assert_eq!(cpu.set_probes(branch(Timing::Inputs)), []);
}

/// A recorder whose sink raises pending work when probe `trigger` hits, as
/// another thread could at any instruction, and which takes single steps.
#[cfg(native)]
struct Interrupting {
    recorder: Recorder,
    flag: Arc<AtomicU32>,
    trigger: u32,
}

#[cfg(native)]
struct Raise(Log, Arc<AtomicU32>, u32);

#[cfg(native)]
impl Publish for Raise {
    fn publish(&self, thread: u32, report: Report<'_>) -> bool {
        if matches!(report, Report::Hit(hit) if hit.probe == self.2) {
            self.1.fetch_or(adv_sync::pending::WORK, Ordering::Release);
        }
        self.0.publish(thread, report)
    }
}

#[cfg(native)]
impl ExecutionTrap for Interrupting {
    fn probe_sink(&self) -> Option<Sink> {
        let log = Log(Rc::clone(&self.recorder.0));
        Some(Sink {
            to: Rc::new(Raise(log, Arc::clone(&self.flag), self.trigger)),
            thread: 7,
        })
    }

    /// Takes single-step traps by clearing TF.
    fn call(
        &mut self,
        state: &mut CpuState,
        memory: &mut Memory,
        vector: u32,
    ) -> Result<bool, String> {
        if vector == 1 {
            state.eflags &= !0x100;
        }
        self.recorder.call(state, memory, vector)
    }
}

/// Run until `end`, clearing TF wherever a run stops short of it.
#[cfg(native)]
fn run_to(cpu: &mut Executor, handler: &mut dyn ExecutionTrap, end: u32) {
    for _ in 0..1000 {
        match cpu.run_with_traps(end, 1 << 20, handler, false).unwrap() {
            RunOutcome::ReachedStop => return,
            _ => cpu.state.eflags &= !0x100,
        }
    }
    panic!("no progress at {:#x}", cpu.state.eip);
}

#[cfg(native)]
fn ids(log: &[Event]) -> Vec<u32> {
    log.iter()
        .map(|event| match event {
            Event::Hit(hit) => hit.probe,
            Event::Host(vector) => *vector + 100,
            Event::Stale(_) => unreachable!(),
        })
        .collect()
}

#[cfg(native)]
// spec: EXEC-PROBE-1 A64-CTL-16
#[test]
fn translated_probes_leave_calls_interrupts_and_flags_to_the_guest() {
    // A probed call reaches its callee, translated or probed itself.
    // mov ebx, 40; again: call f (probe 1); dec ebx; jnz again; end:
    // ... f: inc edi (probe 2); ret
    let mut code = vec![0xbb, 40, 0, 0, 0];
    let again = CODE + code.len() as u32;
    code.extend([0xe8, 0, 0, 0, 0, 0x4b, 0x75, 0xf8]);
    let end = CODE + code.len() as u32;
    let f = end + 16;
    code.resize((f - CODE) as usize, 0x90);
    code.extend([0x47, 0xc3]);
    code[6..10].copy_from_slice(&f.wrapping_sub(again + 5).to_le_bytes());
    let call = code[5..10].to_vec();
    for callee in [false, true] {
        let mut cpu = translating(&code);
        let mut probes = vec![probe(1, again, &call, Timing::Outputs, None)];
        if callee {
            probes.push(probe(2, f, &[0x47], Timing::Outputs, None));
        }
        assert_eq!(cpu.set_probes(probes), []);
        let log = Rc::default();
        let mut recorder = Recorder(Rc::clone(&log));
        for _ in 0..2 {
            cpu.state.eip = CODE;
            cpu.state.regs[7] = 0;
            log.borrow_mut().clear();
            run_to(&mut cpu, &mut recorder, end);
            assert_eq!(cpu.state.regs[7], 40, "every call ran its callee");
            assert_eq!(cpu.state.regs[4], SPARE + 0x1ff0);
            let each: &[u32] = if callee { &[1, 2] } else { &[1] };
            assert_eq!(ids(&log.borrow()), each.repeat(40));
        }
        let hits = hits(&log.borrow());
        assert_eq!(hits[0].1[4], SPARE + 0x1ff0 - 4, "the call's outputs");
    }

    // Pending work at a probed INT leaves before it commits: one hit when
    // it runs again. Single-stepping set by POPF leaves after it commits.
    // mov ebx, 30; again: inc esi (probe 3); int 0x2e (probe 4);
    // push 0x302; popfd (probe 5); inc eax; dec ebx; jnz again; end:
    let mut code = vec![0xbb, 30, 0, 0, 0];
    let again = CODE + code.len() as u32;
    code.extend([0x46, 0xcd, 0x2e, 0x68, 0x02, 0x03, 0, 0, 0x9d, 0x40, 0x4b]);
    code.extend([0x75, 0xf3]);
    let end = CODE + code.len() as u32;
    let mut cpu = translating(&code);
    let flag = Arc::new(AtomicU32::new(0));
    cpu.set_host_interrupt_flag(Arc::clone(&flag));
    assert_eq!(
        cpu.set_probes(vec![
            probe(3, again, &[0x46], Timing::Outputs, None),
            probe(4, again + 1, &[0xcd, 0x2e], Timing::Outputs, None),
            probe(5, again + 8, &[0x9d], Timing::Outputs, None),
        ]),
        []
    );
    let log = Rc::default();
    let mut handler = Interrupting {
        recorder: Recorder(Rc::clone(&log)),
        flag,
        trigger: 3,
    };
    for _ in 0..2 {
        cpu.state.eip = CODE;
        cpu.state.regs[0] = 0;
        log.borrow_mut().clear();
        run_to(&mut cpu, &mut handler, end);
        assert_eq!(cpu.state.regs[0], 30);
        assert_eq!(ids(&log.borrow()), [3, 4, 146, 5, 101].repeat(30));
    }
    let counts = cpu.probe_counts();
    assert_eq!((counts.lost, counts.abandoned), (0, 0));
}

#[cfg(native)]
// spec: A64-CTL-16
#[test]
fn translated_code_calls_the_owner_once_for_outputs() {
    // mov ebx, 50; again: inc ecx (probe 1); inc edx (probe 2); dec ebx;
    // jnz again; end:
    let code = [0xbb, 50, 0, 0, 0, 0x41, 0x42, 0x4b, 0x75, 0xfb];
    let end = CODE + code.len() as u32;
    let mut cpu = translating(&code);
    assert_eq!(
        cpu.set_probes(vec![
            probe(1, CODE + 5, &[0x41], Timing::Outputs, None),
            probe(2, CODE + 6, &[0x42], Timing::Inputs, None),
        ]),
        []
    );
    let log = Rc::default();
    let mut recorder = Recorder(Rc::clone(&log));
    run_to(&mut cpu, &mut recorder, end);
    // Steady state: one call for outputs, two for inputs, per iteration.
    cpu.state.eip = CODE;
    log.borrow_mut().clear();
    let calls = |cpu: &Executor| cpu.native.as_ref().unwrap().diagnostics.probe_calls;
    let (before, interpreted) = (calls(&cpu), cpu.stats.interpreter_entries);
    run_to(&mut cpu, &mut recorder, end);
    assert_eq!(ids(&log.borrow()), [1, 2].repeat(50));
    assert_eq!(cpu.stats.interpreter_entries, interpreted);
    assert_eq!(calls(&cpu) - before, 3 * 50);
}
