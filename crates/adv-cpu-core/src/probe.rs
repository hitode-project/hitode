//! Probes (EXEC-PROBE-1): records of guest state at known instructions,
//! invisible to the guest and published when the instruction commits.
//!
//! A probe names an instruction by its address and expected bytes. Each
//! committed execution of that instruction yields one [`Hit`] that holds the
//! general registers and up to [`SPANS`] bounded spans of guest memory. They
//! are read before the instruction runs ([`Timing::Inputs`]) or after it
//! commits ([`Timing::Outputs`]), and published either way only once it has
//! committed. An attempt that faults publishes nothing. A REP string
//! instruction commits once, when its last element completes, and publishes
//! the inputs of its first element. Capture reads only guest memory that is
//! ready, so a probe never faults the guest or starts I/O.
//!
//! A span names its address by registers, read at the probe's timing, or
//! as the instruction's memory operand, resolved before the instruction
//! runs. An attempt holds the installation it began under: a thread that
//! carries one across a new installation drops it.
//!
//! Hits go to the [`Sink`] the execution owner's handler supplies for each
//! run, in commit order with what host handlers record on the same owner.
use crate::integer::{Address, Reg};
use crate::interpreter::{Execution, Step};
use crate::{CpuState, Memory};
use rustc_hash::FxHashMap;
use std::rc::Rc;

/// Spans one hit may hold.
pub const SPANS: usize = 2;
/// Inline storage per span. Only explicitly bounded string reads can spill.
pub const SPAN_BYTES: usize = 256;

/// When a probe reads guest state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    /// Before the instruction runs.
    Inputs,
    /// Inputs at a function entry, including an intact host redirect.
    Entry,
    /// Give the execution owner a guest callback boundary before the
    /// instruction. Its input hit still publishes only at commit.
    Callback,
    /// After it commits.
    Outputs,
}

/// How many bytes a span covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Length {
    Bytes(u16),
    /// Two little-endian DWORDs at the address and address + displacement.
    /// Only the two words are read, packed in that order.
    WordPair {
        displacement: u32,
    },
    /// A register's value times `unit` bytes, such as a character count.
    Register {
        reg: Reg,
        unit: u8,
    },
    /// Signed element count at ESP + displacement. A count of -1
    /// requests a terminated string. The limit is in bytes.
    Counted {
        displacement: u32,
        unit: u8,
        limit: u16,
    },
    /// Up to and excluding the first zero unit of `unit` bytes.
    Terminated {
        unit: u8,
        limit: u16,
    },
}

impl Length {
    /// A zero-terminated read bounded by the inline storage.
    pub fn terminated(unit: u8) -> Self {
        Self::Terminated {
            unit,
            limit: SPAN_BYTES as u16,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub address: Address,
    /// Follow up to two guest pointers, adding each displacement after
    /// reading the pointer. All reads use the same snapshot as the span.
    pub follow: [Option<u32>; 2],
    /// The span reads at the instruction's memory operand, resolved before
    /// the instruction runs whatever the probe's timing. Installing decodes
    /// `address` from the instruction.
    pub operand: bool,
    pub length: Length,
}

/// Where an engine that sees a probed instruction commit begins its attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Begin {
    /// Before the instruction runs, to read its inputs or resolve its
    /// memory operand.
    Before,
    /// Return to the execution owner before reading inputs.
    Owner,
    /// At its commit, together with the end.
    AtCommit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    /// The installer's name for the probe, carried by its hits.
    pub id: u32,
    pub pc: u32,
    /// The instruction's bytes; the probe holds only while they are at `pc`.
    pub bytes: Box<[u8]>,
    pub timing: Timing,
    pub spans: [Option<Span>; SPANS],
}

impl Probe {
    /// Where an engine that sees the instruction commit begins attempts.
    pub fn begin(&self) -> Begin {
        let operand = self.spans.iter().flatten().any(|span| span.operand);
        if matches!(self.timing, Timing::Callback | Timing::Entry) {
            Begin::Owner
        } else if self.timing == Timing::Inputs || operand {
            Begin::Before
        } else {
            Begin::AtCommit
        }
    }
}

/// Why a captured span ends where it does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum End {
    /// It holds the length its recipe asked for.
    #[default]
    Complete,
    /// It stops before the terminator its recipe looks for.
    Terminated,
    /// The requested length exceeded the bound, or no terminator fit.
    Truncated,
    /// The next byte is not readable guest memory.
    Unreadable,
    /// The next byte is in a file page not read yet.
    NotReady,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Captured {
    pub address: u32,
    pub len: u16,
    pub end: End,
}

/// One committed execution of a probed instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub probe: u32,
    pub pc: u32,
    /// EAX, ECX, EDX, EBX, ESP, EBP, ESI and EDI at the probe's timing.
    pub regs: [u32; 8],
    pub spans: [Option<Captured>; SPANS],
    bytes: [[u8; SPAN_BYTES]; SPANS],
    spill: [Option<Vec<u8>>; SPANS],
}

impl Hit {
    fn new(probe: &Probe) -> Self {
        Self {
            probe: probe.id,
            pc: probe.pc,
            regs: [0; 8],
            spans: [None; SPANS],
            bytes: [[0; SPAN_BYTES]; SPANS],
            spill: Default::default(),
        }
    }

    /// The bytes of captured span `span`.
    pub fn bytes(&self, span: usize) -> &[u8] {
        let len = self.spans[span].map_or(0, |captured| usize::from(captured.len));
        &self.spill[span].as_deref().unwrap_or(&self.bytes[span])[..len]
    }

    /// Read `probe`'s registers and spans from `state`, its memory operand
    /// at `operand`.
    fn capture(
        &mut self,
        probe: &Probe,
        operand: Option<u32>,
        state: &CpuState,
        memory: &Memory,
        counts: &mut Counts,
    ) {
        self.regs = state.regs;
        for (index, span) in probe.spans.iter().enumerate() {
            self.spans[index] = span.map(|span| {
                let address = match operand {
                    Some(address) if span.operand => address,
                    _ => span.address.resolve_regs(&state.regs, state.fs_base),
                };
                let captured = read(
                    span,
                    address,
                    state,
                    memory,
                    &mut self.bytes[index],
                    &mut self.spill[index],
                );
                counts.bytes += u64::from(captured.len);
                match captured.end {
                    End::Truncated => counts.truncated += 1,
                    End::Unreadable | End::NotReady => counts.unreadable += 1,
                    End::Complete | End::Terminated => {}
                }
                captured
            });
        }
    }
}

fn unready(stop: crate::memory::Unready) -> End {
    match stop {
        crate::memory::Unready::Unreadable => End::Unreadable,
        crate::memory::Unready::NotRead => End::NotReady,
    }
}

fn read(
    span: Span,
    mut address: u32,
    state: &CpuState,
    memory: &Memory,
    out: &mut [u8; SPAN_BYTES],
    spill: &mut Option<Vec<u8>>,
) -> Captured {
    for displacement in span.follow.into_iter().flatten() {
        let mut word = [0; 4];
        if let (_, Some(stop)) = memory.peek(address, &mut word) {
            return Captured {
                address,
                len: 0,
                end: unready(stop),
            };
        }
        address = u32::from_le_bytes(word).wrapping_add(displacement);
    }
    let (want, unit) = match span.length {
        Length::WordPair { displacement } => {
            for (offset, at) in [(0, address), (4, address.wrapping_add(displacement))] {
                if let (copied, Some(stop)) = memory.peek(at, &mut out[offset..offset + 4]) {
                    return Captured {
                        address,
                        len: (offset + copied) as u16,
                        end: unready(stop),
                    };
                }
            }
            return Captured {
                address,
                len: 8,
                end: End::Complete,
            };
        }
        Length::Bytes(len) => (usize::from(len), 0),
        Length::Register { reg, unit } => {
            let len = u64::from(reg.read(&state.regs)) * u64::from(unit);
            (usize::try_from(len).unwrap_or(usize::MAX), 0)
        }
        Length::Counted {
            displacement,
            unit,
            limit,
        } => {
            let mut word = [0; 4];
            if let (_, Some(stop)) =
                memory.peek(state.regs[4].wrapping_add(displacement), &mut word)
            {
                return Captured {
                    address,
                    len: 0,
                    end: unready(stop),
                };
            }
            let count = i32::from_le_bytes(word);
            if count == -1 {
                (usize::from(limit), usize::from(unit))
            } else {
                let bytes = (count.max(0) as usize).saturating_mul(usize::from(unit));
                (bytes.min(usize::from(limit)), 0)
            }
        }
        Length::Terminated { unit, limit } => (usize::from(limit), usize::from(unit)),
    };
    let mut len = 0;
    let end = loop {
        let Some(at) = address.checked_add(len as u32) else {
            break End::Unreadable;
        };
        let chunk = (want - len).min(SPAN_BYTES);
        let dst = if len == 0 {
            &mut out[..chunk]
        } else {
            let bytes = spill.get_or_insert_with(|| out.to_vec());
            bytes.resize(len + chunk, 0);
            &mut bytes[len..]
        };
        let (copied, stop) = memory.peek(at, dst);
        if unit != 0
            && let Some(i) = dst[..copied]
                .chunks_exact(unit)
                .position(|word| word.iter().all(|byte| *byte == 0))
        {
            len += i * unit;
            break End::Terminated;
        }
        len += if unit == 0 {
            copied
        } else {
            copied - copied % unit
        };
        if let Some(stop) = stop {
            break unready(stop);
        }
        if unit == 0 && (len == want || !matches!(span.length, Length::Counted { .. })) {
            break if len == want {
                End::Complete
            } else {
                End::Truncated
            };
        }
        if len + unit > want {
            break End::Truncated;
        }
    };
    Captured {
        address,
        len: len as u16,
        end,
    }
}

/// What the execution owner reports to its sink.
#[derive(Debug)]
pub enum Report<'a> {
    Hit(&'a Hit, Option<Vec<u8>>),
    /// The probe's bytes are no longer at its address; it records nothing
    /// more until it is installed again.
    Stale(u32),
}

/// What takes a run's reports.
pub trait Publish {
    /// Transfer a returned reader result to this attempt, even if it faults.
    fn take_payload(&self, _thread: u32, _id: u32) -> Option<Vec<u8>> {
        None
    }

    /// Take one report from guest thread `thread`; false when it could not
    /// keep it.
    fn publish(&self, thread: u32, report: Report<'_>) -> bool;
}

/// Where hits go: the execution owner's handler supplies it for each run.
#[derive(Clone)]
pub struct Sink {
    pub to: Rc<dyn Publish>,
    /// The running guest thread's ID.
    pub thread: u32,
}

impl Sink {
    fn publish(&self, report: Report<'_>) -> bool {
        self.to.publish(self.thread, report)
    }
}

impl std::fmt::Debug for Sink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sink")
            .field("thread", &self.thread)
            .finish()
    }
}

/// Probe outcomes since the probes were installed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub published: u64,
    /// Committed hits no sink kept.
    pub lost: u64,
    /// Attempts that faulted before committing.
    pub failed: u64,
    /// Started REP instructions the thread left before they completed.
    pub abandoned: u64,
    pub stale: u64,
    pub bytes: u64,
    pub truncated: u64,
    pub unreadable: u64,
}

/// A probed instruction whose attempt has started and not yet committed.
/// The owner holds it while it runs the thread; a thread that leaves the
/// owner between a REP's elements carries it in its `CpuState`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pc: u32,
    /// The installation the attempt began under.
    generation: u64,
    /// Where the memory operand was before the instruction ran.
    operand: Option<u32>,
    hit: Hit,
    payload: Option<Vec<u8>>,
}

/// How an attempt at a probed instruction ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attempt {
    Committed,
    /// A REP instruction stopped between elements.
    Partial,
    Failed,
}

impl Attempt {
    /// Classify an attempt at `pc` that ended with `execution`; `repeating`
    /// tells whether the instruction is a REP string instruction.
    pub fn of(execution: Execution, pc: u32, state: &CpuState, repeating: bool) -> Self {
        let moved = state.eip != pc;
        match execution.step {
            // A single-step trap follows a committed instruction or, within
            // a REP, an element.
            Step::Executed
            | Step::SpinBackedge
            | Step::ReadTimestamp { .. }
            | Step::Trap { vector: 1, .. } => {
                if repeating && !moved {
                    Self::Partial
                } else {
                    Self::Committed
                }
            }
            // Software interrupts commit the next EIP; faults keep the
            // faulting EIP.
            Step::Trap { .. } if moved => Self::Committed,
            // A REP that faults resumes its remaining elements if the thread
            // comes back to it, whether or not this run completed any.
            _ if repeating => Self::Partial,
            _ => Self::Failed,
        }
    }
}

/// Installed probes, by address, and the attempt in progress.
#[derive(Clone, Debug, Default)]
pub struct Probes {
    by_pc: FxHashMap<u32, Probe>,
    current: Option<Pending>,
    /// Which installation these are, counted by the owner.
    generation: u64,
    pub counts: Counts,
}

/// A probe an engine would not install, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub id: u32,
    pub reason: String,
}

impl Refusal {
    pub fn new(probe: &Probe, reason: impl Into<String>) -> Self {
        Self {
            id: probe.id,
            reason: reason.into(),
        }
    }
}

/// Why `probe` cannot be installed: its bytes are not one instruction, a
/// span names a memory operand the instruction lacks, or a span asks for
/// more than a hit holds. Fills in the address of operand spans.
fn refusal(probe: &mut Probe) -> Option<String> {
    let len = probe.bytes.len();
    if instruction_len(&probe.bytes, probe.pc) != Some(len) {
        return Some(format!("{len} bytes are not one instruction"));
    }
    let operand = operand_address(&probe.bytes, probe.pc);
    for span in probe.spans.iter_mut().flatten().filter(|span| span.operand) {
        let Some(address) = operand else {
            return Some("the instruction has no memory operand".into());
        };
        span.address = address;
    }
    probe.spans.iter().flatten().find_map(|span| {
        let unit = match span.length {
            Length::WordPair { .. } => 1,
            Length::Bytes(len) if usize::from(len) <= SPAN_BYTES => 1,
            Length::Bytes(len) => return Some(format!("a span asks for {len} bytes")),
            Length::Register { unit, .. }
            | Length::Terminated { unit, .. }
            | Length::Counted { unit, .. } => unit,
        };
        (!matches!(unit, 1 | 2 | 4)).then(|| format!("a span uses {unit}-byte units"))
    })
}

impl Probes {
    /// The valid probes of `probes`, one per address, and the refused ones.
    pub fn new(probes: Vec<Probe>) -> (Self, Vec<Refusal>) {
        let mut by_pc = FxHashMap::default();
        let mut refused = Vec::new();
        for mut probe in probes {
            if let Some(reason) = refusal(&mut probe) {
                refused.push(Refusal::new(&probe, reason));
                continue;
            }
            match by_pc.entry(probe.pc) {
                std::collections::hash_map::Entry::Occupied(_) => {
                    refused.push(Refusal::new(&probe, "another probe is at its address"));
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(probe);
                }
            }
        }
        let probes = Self {
            by_pc,
            ..Self::default()
        };
        (probes, refused)
    }

    pub fn is_empty(&self) -> bool {
        self.by_pc.is_empty()
    }

    /// Whether a probe is installed at `pc`.
    #[inline]
    pub fn at(&self, pc: u32) -> bool {
        !self.by_pc.is_empty() && self.by_pc.contains_key(&pc)
    }

    pub fn get(&self, pc: u32) -> Option<&Probe> {
        self.by_pc.get(&pc)
    }

    /// Each probed address and where its attempts begin.
    pub fn sites(&self) -> impl Iterator<Item = (u32, Begin)> + '_ {
        self.by_pc.iter().map(|(&pc, probe)| (pc, probe.begin()))
    }

    /// Take over from `previous` as the next installation.
    pub fn succeed(&mut self, previous: &Self) {
        self.generation = previous.generation.wrapping_add(1);
    }

    /// Whether an attempt at `pc` is in progress.
    pub fn attempting(&self, pc: u32) -> bool {
        self.current
            .as_ref()
            .is_some_and(|pending| pending.pc == pc)
    }

    /// Begin an attempt at the probed instruction at `state.eip`, or
    /// continue the one the owner or the thread holds there. False when
    /// the probe went stale, which is reported once.
    pub fn begin(&mut self, state: &mut CpuState, memory: &Memory, sink: Option<&Sink>) -> bool {
        let pc = state.eip;
        if self.attempting(pc) {
            return true;
        }
        self.left(state);
        if let Some(parked) = state.probe.take() {
            if parked.generation == self.generation {
                self.current = Some(*parked);
                return true;
            }
            self.counts.abandoned += 1;
        }
        let Some(probe) = self.by_pc.get(&pc) else {
            return false;
        };
        if !memory.matches(pc, &probe.bytes) {
            let probe = self.by_pc.remove(&pc).unwrap();
            self.counts.stale += 1;
            if let Some(sink) = sink {
                sink.publish(Report::Stale(probe.id));
            }
            return false;
        }
        let operand = probe.spans.iter().flatten().find(|span| span.operand);
        let operand = operand.map(|span| span.address.resolve_regs(&state.regs, state.fs_base));
        let mut hit = Hit::new(probe);
        let payload = sink.and_then(|s| s.to.take_payload(s.thread, probe.id));
        if payload.is_some() {
            // A callback can change its own recipe before returning here.
            hit.regs = state.regs;
        } else if probe.timing != Timing::Outputs {
            hit.capture(probe, operand, state, memory, &mut self.counts);
        }
        self.current = Some(Pending {
            pc,
            generation: self.generation,
            operand,
            hit,
            payload,
        });
        true
    }

    /// End the attempt in progress: publish a committed hit, keep a partial
    /// one, or drop a failed one.
    pub fn end(
        &mut self,
        attempt: Attempt,
        state: &CpuState,
        memory: &Memory,
        sink: Option<&Sink>,
    ) {
        let Some(mut pending) = self.current.take() else {
            return;
        };
        match attempt {
            Attempt::Partial => self.current = Some(pending),
            Attempt::Failed => self.counts.failed += 1,
            Attempt::Committed => {
                if let Some(probe) = self.by_pc.get(&pending.pc)
                    && probe.timing == Timing::Outputs
                {
                    let operand = pending.operand;
                    pending
                        .hit
                        .capture(probe, operand, state, memory, &mut self.counts);
                }
                if sink.is_some_and(|sink| sink.publish(Report::Hit(&pending.hit, pending.payload)))
                {
                    self.counts.published += 1;
                } else {
                    self.counts.lost += 1;
                }
            }
        }
    }

    /// The thread leaves the owner: it carries the attempt in progress.
    pub fn park(&mut self, state: &mut CpuState) {
        if let Some(pending) = self.current.take() {
            state.probe = Some(Box::new(pending));
        }
    }

    /// Abandon the attempt in progress if the thread has left that
    /// instruction.
    #[inline]
    pub fn left(&mut self, state: &mut CpuState) {
        let away = |pending: &Pending| pending.pc != state.eip;
        if self.current.as_ref().is_some_and(away) {
            self.current = None;
            self.counts.abandoned += 1;
        }
        if state.probe.as_deref().is_some_and(away) {
            state.probe = None;
            self.counts.abandoned += 1;
        }
    }
}

pub fn instruction_len(bytes: &[u8], pc: u32) -> Option<usize> {
    use iced_x86::{Decoder, DecoderOptions};
    let instruction = Decoder::with_ip(32, bytes, u64::from(pc), DecoderOptions::NONE).decode();
    (!instruction.is_invalid()).then(|| instruction.len())
}

/// How an instruction leaves, which decides where translated code can see
/// it commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// To the next instruction, or to the owner as an interrupt.
    Straight,
    /// An unconditional direct jump or call.
    Direct,
    Conditional,
    /// A return or an indirect jump or call.
    Indirect,
}

impl Flow {
    pub fn of(bytes: &[u8], pc: u32) -> Option<Self> {
        use iced_x86::{Decoder, DecoderOptions, FlowControl};
        let instruction = Decoder::with_ip(32, bytes, u64::from(pc), DecoderOptions::NONE).decode();
        if instruction.is_invalid() {
            return None;
        }
        Some(match instruction.flow_control() {
            FlowControl::UnconditionalBranch | FlowControl::Call => Self::Direct,
            FlowControl::ConditionalBranch => Self::Conditional,
            FlowControl::IndirectBranch | FlowControl::IndirectCall | FlowControl::Return => {
                Self::Indirect
            }
            _ => Self::Straight,
        })
    }
}

/// Whether the instruction `bytes` is an x87 instruction: its opcode,
/// after any legacy prefixes, is an x87 escape.
pub fn floating(bytes: &[u8]) -> bool {
    const PREFIXES: [u8; 11] = [
        0x26, 0x2e, 0x36, 0x3e, 0x64, 0x65, 0x66, 0x67, 0xf0, 0xf2, 0xf3,
    ];
    bytes
        .iter()
        .find(|byte| !PREFIXES.contains(byte))
        .is_some_and(|opcode| (0xd8..=0xdf).contains(opcode))
}

/// The address of the memory operand of the instruction `bytes` at `pc`.
pub fn operand_address(bytes: &[u8], pc: u32) -> Option<Address> {
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind};
    let instruction = Decoder::with_ip(32, bytes, u64::from(pc), DecoderOptions::NONE).decode();
    if instruction.is_invalid()
        || !(0..instruction.op_count()).any(|n| instruction.op_kind(n) == OpKind::Memory)
    {
        return None;
    }
    let mut address = Address::decode(&instruction, false)?;
    // A pop addresses its destination with ESP after the pop.
    if instruction.mnemonic() == Mnemonic::Pop && address.base.is_some_and(|base| base.index == 4) {
        let size = instruction.memory_size().size() as u32;
        address.displacement = address.displacement.wrapping_add(size);
    }
    Some(address)
}

#[cfg(test)]
mod tests;
