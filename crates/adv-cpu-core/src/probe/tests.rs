use super::*;
use crate::memory::{READ, WRITE};
use crate::{CpuState, Memory, PAGE_SIZE};

const DATA: u32 = 0x10000;
const ESI: Reg = Reg {
    index: 6,
    shift: 0,
    width: 4,
};
const ECX: Reg = Reg {
    index: 1,
    shift: 0,
    width: 4,
};

fn at_esi(displacement: u32) -> Address {
    Address {
        base: Some(ESI),
        index: None,
        scale: 1,
        displacement,
        word: false,
        fs: false,
    }
}

fn memory() -> Memory {
    let mut memory = Memory::reserve(DATA, 2 * PAGE_SIZE).unwrap();
    memory.map(DATA, PAGE_SIZE, READ | WRITE).unwrap();
    memory
}

fn probe(spans: [Option<Span>; SPANS]) -> Probe {
    Probe {
        id: 3,
        pc: 0x1000,
        bytes: Box::new([0x90]),
        timing: Timing::Inputs,
        spans,
    }
}

fn captured(probe: &Probe, state: &CpuState, memory: &Memory) -> (Hit, Counts) {
    let mut hit = Hit::new(probe);
    let mut counts = Counts::default();
    hit.capture(probe, None, state, memory, &mut counts);
    (hit, counts)
}

// spec: EXEC-PROBE-1
#[test]
fn spans_follow_their_recipes_within_their_bounds() {
    let mut memory = memory();
    memory.write(DATA, b"H\0i\0\0\0tail").unwrap();
    let mut state = CpuState::default();
    state.regs[6] = DATA;
    state.regs[1] = 2;
    let span = |displacement, length| {
        Some(Span {
            address: at_esi(displacement),
            follow: [None; 2],
            operand: false,
            length,
        })
    };
    let words = probe([
        span(0, Length::terminated(2)),
        span(6, Length::Register { reg: ECX, unit: 2 }),
    ]);
    let (hit, counts) = captured(&words, &state, &memory);
    assert_eq!(hit.regs, state.regs);
    assert_eq!(hit.bytes(0), b"H\0i\0");
    assert_eq!(hit.spans[0].unwrap().end, End::Terminated);
    assert_eq!(hit.bytes(1), b"tail");
    assert_eq!(hit.spans[1].unwrap().end, End::Complete);
    assert_eq!(counts.bytes, 8);

    // The split is past the inline limit. No intervening bytes are copied.
    memory.write(DATA + 0x1e8, b"abcd").unwrap();
    let pair = probe([
        span(
            0,
            Length::WordPair {
                displacement: 0x1e8,
            },
        ),
        None,
    ]);
    let (hit, counts) = captured(&pair, &state, &memory);
    assert_eq!(hit.bytes(0), b"H\0i\0abcd");
    assert_eq!(counts.bytes, 8);

    // A count past the bound and a span past readable memory both stop short.
    state.regs[1] = 1000;
    let long = probe([
        span(0, Length::Register { reg: ECX, unit: 1 }),
        span(PAGE_SIZE as u32 - 3, Length::Bytes(8)),
    ]);
    let (hit, counts) = captured(&long, &state, &memory);
    assert_eq!(
        hit.spans[0].unwrap(),
        Captured {
            address: DATA,
            len: SPAN_BYTES as u16,
            end: End::Truncated
        }
    );
    assert_eq!(
        hit.spans[1].unwrap(),
        Captured {
            address: DATA + PAGE_SIZE as u32 - 3,
            len: 3,
            end: End::Unreadable
        }
    );
    assert_eq!((counts.truncated, counts.unreadable), (1, 1));

    // No terminator within the bound: truncated, whole units only.
    let unended = probe([span(6, Length::terminated(1)), None]);
    memory.write(DATA + 6, &[b'x'; SPAN_BYTES]).unwrap();
    let (hit, _) = captured(&unended, &state, &memory);
    assert_eq!(hit.spans[0].unwrap().end, End::Truncated);
    assert_eq!(hit.bytes(0).len(), SPAN_BYTES);
}

// spec: EXEC-PROBE-1
#[test]
fn attempts_commit_once_per_instruction() {
    let mut state = CpuState::default();
    let executed = |units| Execution {
        step: Step::Executed,
        units,
    };
    state.eip = 0x1002;
    assert_eq!(
        Attempt::of(executed(1), 0x1000, &state, false),
        Attempt::Committed
    );
    // A jump to itself commits; a REP that stays has elements left.
    state.eip = 0x1000;
    assert_eq!(
        Attempt::of(executed(1), 0x1000, &state, false),
        Attempt::Committed
    );
    assert_eq!(
        Attempt::of(executed(8), 0x1000, &state, true),
        Attempt::Partial
    );
    let fault = Execution {
        step: Step::ReadFault {
            pc: 0x1000,
            address: 0,
        },
        units: 0,
    };
    assert_eq!(Attempt::of(fault, 0x1000, &state, false), Attempt::Failed);
    // A REP that faults keeps its attempt for the thread to resume, with
    // or without elements done in this run.
    assert_eq!(Attempt::of(fault, 0x1000, &state, true), Attempt::Partial);
    let after_elements = Execution { units: 3, ..fault };
    assert_eq!(
        Attempt::of(after_elements, 0x1000, &state, true),
        Attempt::Partial
    );
    let trap = |vector| Execution {
        step: Step::Trap { pc: 0x1000, vector },
        units: 1,
    };
    assert_eq!(Attempt::of(trap(0), 0x1000, &state, false), Attempt::Failed);
    assert_eq!(
        Attempt::of(trap(1), 0x1000, &state, false),
        Attempt::Committed
    );
    // Single-stepping a REP traps after each element, then after the last.
    assert_eq!(Attempt::of(trap(1), 0x1000, &state, true), Attempt::Partial);
    state.eip = 0x1002;
    assert_eq!(
        Attempt::of(trap(1), 0x1000, &state, true),
        Attempt::Committed
    );
    assert_eq!(
        Attempt::of(trap(0x2e), 0x1000, &state, false),
        Attempt::Committed
    );
}

// spec: EXEC-PROBE-1
#[test]
fn terminated_spans_grow_only_when_the_string_outlives_the_inline_buffer() {
    let mut memory = memory();
    let mut state = CpuState::default();
    state.regs[6] = DATA;
    let p = probe([
        Some(Span {
            address: at_esi(0),
            follow: [None; 2],
            operand: false,
            length: Length::Terminated {
                unit: 2,
                limit: 1024,
            },
        }),
        None,
    ]);
    memory.write(DATA, b"a\0\0\0").unwrap();
    let short = captured(&p, &state, &memory).0;
    assert!(short.spill[0].is_none());
    assert_eq!(short.bytes(0), b"a\0");
    let bytes = [1; 768];
    memory.write(DATA, &bytes).unwrap();
    let hit = captured(&p, &state, &memory).0;
    assert_eq!(hit.bytes(0), bytes);
    assert_eq!(hit.spans[0].unwrap().end, End::Terminated);
    memory.write(DATA, &[1; 1024]).unwrap();
    let hit = captured(&p, &state, &memory).0;
    assert_eq!(hit.bytes(0).len(), 1024);
    assert_eq!(hit.spans[0].unwrap().end, End::Truncated);
}

// spec: EXEC-PROBE-1
#[test]
fn indirect_spans_follow_ready_words_only() {
    let mut memory = memory();
    memory.write(DATA, &(DATA + 32).to_le_bytes()).unwrap();
    memory.write(DATA + 40, &(DATA + 80).to_le_bytes()).unwrap();
    memory.write(DATA + 82, b"ok\0").unwrap();
    let mut state = CpuState::default();
    state.regs[6] = DATA;
    let p = probe([
        Some(Span {
            address: at_esi(0),
            follow: [Some(8), Some(2)],
            operand: false,
            length: Length::terminated(1),
        }),
        None,
    ]);
    let hit = captured(&p, &state, &memory).0;
    assert_eq!(hit.bytes(0), b"ok");
    assert_eq!(hit.spans[0].unwrap().address, DATA + 82);
    memory
        .write(DATA, &(DATA + PAGE_SIZE as u32 - 10).to_le_bytes())
        .unwrap();
    let hit = captured(&p, &state, &memory).0;
    assert_eq!(hit.spans[0].unwrap().end, End::Unreadable);
    assert!(hit.bytes(0).is_empty());
}

// spec: EXEC-PROBE-1
#[test]
fn counted_strings_follow_explicit_lengths_and_minus_one() {
    let mut memory = memory();
    let mut state = CpuState::default();
    state.regs[4] = DATA + 512;
    state.regs[6] = DATA;
    memory.write(DATA, &[65, 0, 0, 0, 66, 0]).unwrap();
    let p = probe([
        Some(Span {
            address: at_esi(0),
            follow: [None; 2],
            operand: false,
            length: Length::Counted {
                displacement: 8,
                unit: 2,
                limit: 300,
            },
        }),
        None,
    ]);
    for (count, expected) in [(-1i32, 2), (0, 0), (3, 6), (140, 280), (200, 300)] {
        memory.write(DATA + 520, &count.to_le_bytes()).unwrap();
        let hit = captured(&p, &state, &memory).0;
        assert_eq!(hit.bytes(0).len(), expected);
    }
}

#[test]
fn installed_probes_are_checked() {
    let span = Span {
        address: at_esi(0),
        follow: [None; 2],
        operand: false,
        length: Length::Bytes(SPAN_BYTES as u16 + 1),
    };
    let refused = |probes| Probes::new(probes).1.len();
    assert_eq!(refused(vec![probe([Some(span), None])]), 1);
    let span = Span {
        length: Length::terminated(3),
        ..span
    };
    assert_eq!(refused(vec![probe([Some(span), None])]), 1);
    // An operand span needs a memory operand.
    let operand = Span {
        operand: true,
        length: Length::Bytes(4),
        ..span
    };
    assert_eq!(refused(vec![probe([Some(operand), None])]), 1);
    // The second probe at an address is refused, the first installed.
    let (probes, refused) = Probes::new(vec![probe([None; SPANS]), probe([None; SPANS])]);
    assert_eq!(refused.len(), 1);
    assert!(probes.at(0x1000) && !probes.at(0x1001));
}

#[test]
fn operand_addresses_come_from_the_instruction() {
    // mov eax, [esi + 4]; mov eax, fs:[0x18]; nop
    assert_eq!(
        operand_address(&[0x8b, 0x46, 0x04], 0x1000),
        Some(at_esi(4))
    );
    let fs = operand_address(&[0x64, 0xa1, 0x18, 0, 0, 0], 0x1000).unwrap();
    assert!(fs.fs && fs.base.is_none() && fs.displacement == 0x18);
    assert_eq!(operand_address(&[0x90], 0x1000), None);
    // pop dword [esp + 4] stores past the popped word.
    assert_eq!(
        operand_address(&[0x8f, 0x44, 0x24, 0x04], 0x1000).map(|a| a.displacement),
        Some(8)
    );
}

#[derive(Default)]
struct Collect(std::cell::RefCell<Vec<Hit>>);

impl Publish for Collect {
    fn publish(&self, _: u32, report: Report<'_>) -> bool {
        if let Report::Hit(hit, _) = report {
            self.0.borrow_mut().push(hit.clone());
        }
        true
    }
}

// spec: EXEC-PROBE-1
#[test]
fn attempts_hold_their_operand_and_installation() {
    const PC: u32 = DATA + 0x800;
    let mut memory = memory();
    // mov esi, [esi + 4]
    memory.write(PC, &[0x8b, 0x76, 0x04]).unwrap();
    memory.write(DATA + 4, b"ok").unwrap();
    let collect = Rc::new(Collect::default());
    let sink = Sink {
        to: collect.clone(),
        thread: 1,
    };
    let load = Probe {
        id: 7,
        pc: PC,
        bytes: Box::new([0x8b, 0x76, 0x04]),
        timing: Timing::Outputs,
        spans: [
            Some(Span {
                address: at_esi(0x40),
                follow: [None; 2],
                operand: true,
                length: Length::Bytes(2),
            }),
            None,
        ],
    };
    assert_eq!(load.begin(), Begin::Before);
    let (mut probes, refused) = Probes::new(vec![load.clone()]);
    assert!(refused.is_empty());
    let mut state = CpuState {
        eip: PC,
        ..CpuState::default()
    };
    state.regs[6] = DATA;
    assert!(probes.begin(&mut state, &memory, Some(&sink)));
    // The load replaces its own base: the span reads where it loaded from.
    state.regs[6] = 0x4141_4141;
    state.eip = PC + 3;
    probes.end(Attempt::Committed, &state, &memory, Some(&sink));
    let hits = collect.0.take();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].spans[0].unwrap().address, DATA + 4);
    assert_eq!(hits[0].bytes(0), b"ok");
    assert_eq!(hits[0].regs[6], 0x4141_4141);

    // An attempt the thread carries across a new installation is dropped.
    state.eip = PC;
    state.regs[6] = DATA;
    assert!(probes.begin(&mut state, &memory, Some(&sink)));
    probes.park(&mut state);
    let (mut next, _) = Probes::new(vec![load]);
    next.succeed(&probes);
    assert!(next.begin(&mut state, &memory, Some(&sink)));
    assert_eq!(next.counts.abandoned, 1);
    state.regs[6] = 0;
    state.eip = PC + 3;
    next.end(Attempt::Committed, &state, &memory, Some(&sink));
    assert_eq!(collect.0.take().len(), 1);
}
