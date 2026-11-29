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

fn run(cpu: &mut Executor, recorder: &mut Recorder, stop: u32, budget: u64) -> RunOutcome {
    cpu.run_with_traps(stop, budget, recorder, true).unwrap()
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
    cpu.set_probes(vec![
        probe(
            1,
            again,
            &[0x8b, 0x06],
            Timing::Inputs,
            at(Some(ESI), 0, terminated),
        ),
        probe(2, again + 4, &[0x41], Timing::Outputs, None),
    ])
    .unwrap();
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
    cpu.set_probes(vec![probe(5, rep, &[0xf3, 0xa4], Timing::Inputs, None)])
        .unwrap();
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
    cpu.set_probes(vec![probe(9, CODE, &code, Timing::Outputs, None)])
        .unwrap();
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

#[cfg(native)]
#[test]
fn translating_executors_take_no_probes_yet() {
    let mut cpu = Executor::new(CODE, 0x10000).unwrap();
    let probes = vec![probe(1, CODE, &[0x90], Timing::Inputs, None)];
    assert!(cpu.set_probes(probes).is_err());
    assert!(cpu.set_probes(Vec::new()).is_ok());
}
