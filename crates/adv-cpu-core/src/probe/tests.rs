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
    hit.capture(probe, state, memory, &mut counts);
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
            length,
        })
    };
    let words = probe([
        span(0, Length::Terminated { unit: 2 }),
        span(6, Length::Register { reg: ECX, unit: 2 }),
    ]);
    let (hit, counts) = captured(&words, &state, &memory);
    assert_eq!(hit.regs, state.regs);
    assert_eq!(hit.bytes(0), b"H\0i\0");
    assert_eq!(hit.spans[0].unwrap().end, End::Terminated);
    assert_eq!(hit.bytes(1), b"tail");
    assert_eq!(hit.spans[1].unwrap().end, End::Complete);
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
    let unended = probe([span(6, Length::Terminated { unit: 1 }), None]);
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
    assert_eq!(Attempt::of(fault, 0x1000, &state, true), Attempt::Failed);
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
    state.eip = 0x1002;
    assert_eq!(
        Attempt::of(trap(0x2e), 0x1000, &state, false),
        Attempt::Committed
    );
}

#[test]
fn installed_probes_are_checked() {
    let span = Span {
        address: at_esi(0),
        length: Length::Bytes(SPAN_BYTES as u16 + 1),
    };
    let refused = |probes| Probes::new(probes).1.len();
    assert_eq!(refused(vec![probe([Some(span), None])]), 1);
    let span = Span {
        length: Length::Terminated { unit: 3 },
        ..span
    };
    assert_eq!(refused(vec![probe([Some(span), None])]), 1);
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
}
