//! Authored programs run probed instructions in the interpreter
//! (EXEC-PROBE-1): one hit per committed instruction, in order with host
//! calls, none for faulting attempts, and one for a REP across slices.
use super::*;
use adv_cpu_core::integer::{Address, Reg};
use adv_cpu_core::memory::{EXEC, READ, WRITE};
use adv_cpu_core::probe::{End, Hit, Length, Probe, Report, Sink, Span, Timing};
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

unsafe fn publish(state: *const std::ffi::c_void, thread: u32, report: Report<'_>) -> bool {
    assert_eq!(thread, 7);
    // SAFETY: the recorder's log outlives every run it is the handler of.
    let log = unsafe { &*state.cast::<RefCell<Vec<Event>>>() };
    log.borrow_mut().push(match report {
        Report::Hit(hit) => Event::Hit(Box::new(hit.clone())),
        Report::Stale(id) => Event::Stale(id),
    });
    true
}

impl ExecutionTrap for Recorder {
    fn probe_sink(&self) -> Option<Sink> {
        Some(Sink {
            state: Rc::as_ptr(&self.0).cast(),
            thread: 7,
            publish,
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
