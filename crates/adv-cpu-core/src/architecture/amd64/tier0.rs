//! One cached instruction per entry RIP, including overlapping instruction
//! streams. Only decoded operands are shared across visits. Effective
//! addresses, flags and segment bases always come from the live state.
use super::{
    Amd64State, Decoded, Exit64, Fault64, FaultKind64, GuestVa, MemoryError, RCX, RF,
    ScalarStepError, SparseMemory, TF, fetch_decode, simd,
};
use crate::floating::ValueInstruction;
use iced_x86::{Code, Instruction, Mnemonic, OpKind, Register};
use rustc_hash::FxHashMap;

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Scalar,
    Simd(simd::Op),
    X87(ValueInstruction, Option<u16>),
    Syscall,
    Int1,
    Trap(u8),
}

impl Operation {
    pub(super) fn decode(insn: &Instruction, bytes: &[u8]) -> Self {
        match insn.code() {
            Code::Syscall => Self::Syscall,
            Code::Int1 => Self::Int1,
            Code::Int3 => Self::Trap(3),
            Code::Int_imm8 => Self::Trap(insn.immediate8()),
            _ => {
                if let Some(op) = simd::Op::decode(insn.code()) {
                    Self::Simd(op)
                } else if let Some(op) = ValueInstruction::amd64_x87(insn) {
                    // Control instructions preserve the last arithmetic opcode
                    // and pointers. FINIT resets them at commit.
                    let fop = match insn.mnemonic() {
                        Mnemonic::Fldcw
                        | Mnemonic::Fnstcw
                        | Mnemonic::Fstcw
                        | Mnemonic::Fnstsw
                        | Mnemonic::Fstsw
                        | Mnemonic::Fnclex
                        | Mnemonic::Fclex
                        | Mnemonic::Fninit
                        | Mnemonic::Finit
                        | Mnemonic::Wait => None,
                        _ => crate::quick::x87_opcode(bytes),
                    };
                    Self::X87(op, fop)
                } else {
                    Self::Scalar
                }
            }
        }
    }
}

struct Entry {
    decoded: Decoded,
    generation: u64,
    executions: u32,
    pages: Vec<(u64, u64)>,
}

impl Entry {
    fn decode(rip: u64, space: &mut SparseMemory) -> Result<Self, ScalarStepError> {
        let decoded = fetch_decode(rip, space)?;
        Ok(Self {
            generation: space.code_generation(),
            executions: 0,
            pages: space.watch_code(rip, decoded.insn.len()),
            decoded,
        })
    }

    fn valid(&self, space: &SparseMemory) -> bool {
        self.generation == space.code_generation()
            || self
                .pages
                .iter()
                .all(|&(page, version)| space.page_version(page) == Some(version))
    }
}

#[derive(Default)]
pub struct Tier0 {
    owner: u64,
    entries: FxHashMap<u64, Entry>,
    fault_address: Option<GuestVa>,
    ordinary_steps: u64,
    #[cfg(test)]
    hits: usize,
}

impl Tier0 {
    fn lookup(
        &mut self,
        rip: u64,
        space: &mut SparseMemory,
    ) -> Result<&mut Entry, ScalarStepError> {
        use std::collections::hash_map::Entry as Slot;
        // Entries retain their own page versions, so even entries checked
        // after this dispatch can detect every write without the pending set.
        space.discard_dirty_code_pages();
        // Bound retained decode storage even when the guest streams code.
        if self.owner != space.id() || self.entries.len() >= 16384 {
            self.entries.clear();
            self.owner = space.id();
        }
        let entry = match self.entries.entry(rip) {
            Slot::Occupied(slot) => {
                let entry = slot.into_mut();
                if entry.valid(space) {
                    entry.generation = space.code_generation();
                    #[cfg(test)]
                    {
                        self.hits += 1;
                    }
                    return Ok(entry);
                }
                entry
            }
            Slot::Vacant(slot) => return Ok(slot.insert(Entry::decode(rip, space)?)),
        };
        *entry = Entry::decode(rip, space)?;
        Ok(entry)
    }

    /// Completed instruction or REP steps outside system and debug boundaries.
    pub fn ordinary_steps(&self) -> u64 {
        self.ordinary_steps
    }

    /// Whether this executable entry is still in the decode cache.
    pub fn visited(&self, rip: u64, space: &SparseMemory) -> bool {
        self.owner == space.id()
            && self
                .entries
                .get(&rip)
                .is_some_and(|entry| entry.valid(space))
    }

    /// Whether a valid cached decode shows that this entry leaves guest code
    /// with a system call or a trap. No native unit can begin there.
    pub fn boundary(&self, rip: u64, space: &SparseMemory) -> bool {
        self.owner == space.id()
            && self.entries.get(&rip).is_some_and(|entry| {
                matches!(
                    entry.decoded.operation,
                    Operation::Syscall | Operation::Int1 | Operation::Trap(_)
                ) && entry.valid(space)
            })
    }

    /// Prepare an executable entry without simulating a call or a retirement.
    pub fn warm(&mut self, rip: u64, space: &mut SparseMemory) -> bool {
        !self.visited(rip, space) && self.lookup(rip, space).is_ok()
    }

    pub fn observations<'a>(
        &'a self,
        space: &'a SparseMemory,
    ) -> impl Iterator<Item = (u64, u32)> + 'a {
        self.entries.iter().filter_map(move |(&rip, entry)| {
            (self.owner == space.id() && entry.executions != 0 && entry.valid(space))
                .then_some((rip, entry.executions))
        })
    }

    pub fn fault_address(&self) -> Option<GuestVa> {
        self.fault_address
    }

    /// Execute one instruction or REP element. All checks, including code
    /// validity, run again before the next instruction can start.
    pub fn step(&mut self, state: &mut Amd64State, space: &mut SparseMemory) -> Option<Exit64> {
        self.execute(state, space, true)
    }

    /// Retry an instruction whose entry hit was already recorded by native code.
    pub fn replay(&mut self, state: &mut Amd64State, space: &mut SparseMemory) -> Option<Exit64> {
        self.execute(state, space, false)
    }

    fn execute(
        &mut self,
        state: &mut Amd64State,
        space: &mut SparseMemory,
        count_entry: bool,
    ) -> Option<Exit64> {
        self.fault_address = None;
        let rip = GuestVa(state.rip);
        let entry = match self.lookup(state.rip, space) {
            Ok(entry) => {
                space.witness_fetch(&entry.pages);
                if count_entry {
                    entry.executions = entry.executions.saturating_add(1);
                }
                &entry.decoded
            }
            Err(error) => return Some(self.fault(rip, error, None)),
        };
        let next_rip = GuestVa(entry.insn.next_ip());
        let boundary = match entry.operation {
            Operation::Syscall => {
                state.regs[RCX] = next_rip.0;
                state.regs[11] = state.rflags & !RF;
                Some(Exit64::Syscall { rip, next_rip })
            }
            Operation::Int1 => Some(Exit64::Fault(Fault64 {
                rip: next_rip,
                kind: FaultKind64::SingleStep,
            })),
            Operation::Trap(3) => {
                return Some(Exit64::Fault(Fault64 {
                    rip,
                    kind: FaultKind64::Breakpoint,
                }));
            }
            Operation::Trap(0x29) => {
                return Some(Exit64::Fault(Fault64 {
                    rip,
                    kind: FaultKind64::FastFail(state.regs[RCX] as u32),
                }));
            }
            Operation::Trap(vector) => Some(Exit64::Trap {
                rip,
                next_rip,
                vector,
            }),
            _ => None,
        };
        if let Some(exit) = boundary {
            state.rip = next_rip.0;
            state.rflags &= !RF;
            return Some(exit);
        }
        // Sample TF before execution (including POPFQ). MOV SS inhibits
        // the debug trap at its own boundary, allowing the next instruction.
        let tf = state.rflags & TF != 0 && entry.insn.op0_register() != Register::SS;
        if let Err(error) = state.execute(entry, Some(space)) {
            let operand = entry
                .insn
                .op_kinds()
                .position(|kind| kind == OpKind::Memory)
                .and_then(|index| state.address(&entry.insn, index as u32, true).ok())
                .map(GuestVa);
            return Some(self.fault(rip, error, operand));
        }
        if !tf && !matches!(entry.insn.mnemonic(), Mnemonic::Cpuid | Mnemonic::Rdtsc) {
            self.ordinary_steps += 1;
        }
        tf.then_some(Exit64::Fault(Fault64 {
            rip: GuestVa(state.rip),
            kind: FaultKind64::SingleStep,
        }))
    }

    fn fault(&mut self, rip: GuestVa, error: ScalarStepError, operand: Option<GuestVa>) -> Exit64 {
        use FaultKind64 as Kind;
        use ScalarStepError as Error;
        self.fault_address = operand;
        let mut access = |error: MemoryError, kind: fn(GuestVa) -> Kind| {
            self.fault_address = error.address();
            match error {
                MemoryError::Unmapped(at) | MemoryError::PermissionDenied { address: at, .. } => {
                    kind(GuestVa(at))
                }
                _ => Kind::GeneralProtection,
            }
        };
        let kind = match error {
            Error::Fetch(e) => access(e, Kind::Fetch),
            Error::Read(e) => access(e, Kind::Read),
            Error::Write(e) => access(e, Kind::Write),
            Error::MisalignedSimd(at) | Error::NonCanonicalTarget(at) => {
                self.fault_address = Some(GuestVa(at));
                Kind::GeneralProtection
            }
            Error::GeneralProtection => Kind::GeneralProtection,
            Error::SimdException => Kind::SimdFloatingPoint,
            Error::X87Exception => Kind::X87FloatingPoint,
            Error::DivideError => Kind::IntegerDivideByZero,
            Error::IntegerOverflow => Kind::IntegerOverflow,
            Error::Incomplete | Error::InvalidEncoding | Error::Unsupported(_) => {
                Kind::InvalidInstruction
            }
        };
        Exit64::Fault(Fault64 { rip, kind })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amd64::{PAGE_SIZE, Prot};

    // spec: EXEC-CORE-6
    #[test]
    fn dispatch_consumes_dirty_pages_across_distinct_mappings() {
        let page = PAGE_SIZE as u64;
        let mut space = SparseMemory::new(1);
        let mut cache = Tier0::default();
        for i in 1..=1024 {
            let rip = i * page;
            space.map_zeroed(rip, page, Prot::RWX.into()).unwrap();
            space.write(rip, &[0x90]).unwrap();
            let mut state = Amd64State::new(rip);
            assert_eq!(cache.step(&mut state, &mut space), None);
            assert!(space.take_dirty_code_pages().is_empty());
            space.write(rip, &[0xcc]).unwrap();
            space.unmap(rip, page).unwrap();
        }
        assert_eq!(space.take_dirty_code_pages(), vec![1024 * page]);
    }

    // spec: EXEC-CORE-6
    #[test]
    fn cached_loop_checks_both_pages_and_owner_before_reuse() {
        let page = PAGE_SIZE as u64;
        let rip = 2 * page - 1;
        let mut space = SparseMemory::new(2);
        space.map_zeroed(page, 2 * page, Prot::RWX.into()).unwrap();
        space.write(rip, &[0xeb, 0xfe]).unwrap(); // jmp to itself
        let mut state = Amd64State::new(rip);
        let mut cache = Tier0::default();
        for _ in 0..100 {
            assert_eq!(cache.step(&mut state, &mut space), None);
        }
        assert_eq!(cache.hits, 99);
        space.write(rip + 1, &[0]).unwrap();
        assert_eq!(cache.step(&mut state, &mut space), None);
        assert_eq!(state.rip, rip + 2);
        space.clear_code_watches();
        space.write(rip, &[0x90]).unwrap();
        state.rip = rip;
        assert_eq!(cache.step(&mut state, &mut space), None);
        assert_eq!(state.rip, rip + 1);

        let mut other = SparseMemory::new(1);
        other.map_zeroed(page, page, Prot::RWX.into()).unwrap();
        other.write(rip, &[0xcc]).unwrap();
        state.rip = rip;
        assert_eq!(
            cache.step(&mut state, &mut other),
            Some(Exit64::Fault(Fault64 {
                rip: GuestVa(rip),
                kind: FaultKind64::Breakpoint,
            }))
        );
        assert_eq!(cache.hits, 99);
    }
}
