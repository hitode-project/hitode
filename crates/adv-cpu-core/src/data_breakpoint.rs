//! Data breakpoints of the x86 debug registers (WINE-THR-6).
//!
//! Translated code does not compare addresses. The owner makes the pages of
//! enabled breakpoints trap ([`Memory::trap_pages`]), so every instruction
//! that accesses one reaches the interpreter, and the owner asks here
//! whether it touches a watched byte.

use iced_x86::{
    Decoder, DecoderOptions, Instruction, InstructionInfoFactory, Mnemonic, OpAccess, OpKind,
    Register,
};

use crate::memory::PAGE_SIZE;
use crate::{CpuState, Memory};

/// One enabled data breakpoint: naturally aligned bytes.
struct Watch {
    slot: usize,
    address: u32,
    len: u32,
    reads: bool,
}

fn watches(regs: &[u32; 6]) -> impl Iterator<Item = Watch> + '_ {
    let dr7 = regs[5];
    (0..4).filter_map(move |slot| {
        let control = dr7 >> (16 + 4 * slot);
        // R/W 1 breaks on writes and 3 on any data access. 0 is execution
        // and 2 is I/O, which user mode cannot enable.
        if dr7 & (3 << (2 * slot)) == 0 || control & 1 == 0 {
            return None;
        }
        let len = [1, 2, 8, 4][(control >> 2 & 3) as usize];
        Some(Watch {
            slot,
            address: regs[slot] & !(len - 1),
            len,
            reads: control & 2 != 0,
        })
    })
}

fn repeated_string(instruction: &Instruction) -> bool {
    instruction.is_string_instruction()
        && (instruction.has_rep_prefix() || instruction.has_repne_prefix())
}

impl CpuState {
    pub fn has_data_breakpoints(&self) -> bool {
        watches(&self.debug_regs).next().is_some()
    }

    /// Whether EIP is at a repeated string instruction. After one of its
    /// elements ran, the instruction is then unfinished.
    pub fn at_repeated_string(&self, memory: &Memory) -> bool {
        repeated_string(&self.next_instruction(memory))
    }

    fn next_instruction(&self, memory: &Memory) -> Instruction {
        let mut bytes = [0; 15];
        let (len, _) = memory.peek(self.eip, &mut bytes);
        Decoder::with_ip(32, &bytes[..len], u64::from(self.eip), DecoderOptions::NONE).decode()
    }

    /// The page addresses that hold watched bytes.
    pub fn data_breakpoint_pages(&self) -> impl Iterator<Item = u32> + '_ {
        watches(&self.debug_regs).map(|watch| watch.address & !(PAGE_SIZE as u32 - 1))
    }

    /// Bitmask of the data breakpoints the instruction at EIP touches when it
    /// completes from this state, one element for a repeated string.
    pub fn data_breakpoint_hit(&self, memory: &Memory) -> u32 {
        let instruction = self.next_instruction(memory);
        if instruction.is_invalid() || repeated_string(&instruction) && self.regs[1] == 0 {
            return 0;
        }
        let bit = bit_offset(&instruction, self);
        let mut factory = InstructionInfoFactory::new();
        let mut hit = 0;
        for used in factory.info(&instruction).used_memory() {
            let writes = match used.access() {
                OpAccess::Read | OpAccess::CondRead => false,
                OpAccess::Write
                | OpAccess::CondWrite
                | OpAccess::ReadWrite
                | OpAccess::ReadCondWrite => true,
                OpAccess::None | OpAccess::NoMemAccess => continue,
            };
            let Some(address) = used.virtual_address(0, |r, _, _| Some(self.address_register(r)))
            else {
                continue;
            };
            let start = u64::from((address as u32).wrapping_add(bit));
            let end = start + used.memory_size().size().max(1) as u64;
            for watch in watches(&self.debug_regs) {
                if (writes || watch.reads)
                    && start < u64::from(watch.address) + u64::from(watch.len)
                    && u64::from(watch.address) < end
                {
                    hit |= 1 << watch.slot;
                }
            }
        }
        hit
    }

    /// A register's part in an address: flat segments, except FS.
    fn address_register(&self, register: Register) -> u64 {
        if register == Register::FS {
            return u64::from(self.fs_base);
        }
        if register.is_segment_register() {
            return 0;
        }
        let value = self.regs[register.full_register32().number()];
        u64::from(match register.size() {
            1 => value & 0xff,
            2 => value & 0xffff,
            _ => value,
        })
    }
}

/// The bytes a register bit offset moves a bit test's memory operand by.
fn bit_offset(instruction: &Instruction, state: &CpuState) -> u32 {
    if !matches!(
        instruction.mnemonic(),
        Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc
    ) || instruction.op0_kind() != OpKind::Memory
        || instruction.op1_kind() != OpKind::Register
    {
        return 0;
    }
    let register = instruction.op1_register();
    let value = state.regs[register.full_register32().number()];
    if register.size() == 2 {
        (i32::from(value as i16) >> 4 << 1) as u32
    } else {
        (value as i32 >> 5 << 2) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EXEC, READ, WRITE};

    const CODE: u32 = 0x1000;
    const DATA: u32 = 0x2000;

    /// The hits of `code` with DR0 on `len` bytes at DATA.
    fn hit(code: &[u8], kind: u32, len: u32, regs: [u32; 8]) -> u32 {
        let mut memory = Memory::new(CODE, 0x2000).unwrap();
        memory.protect(CODE, 0x2000, READ | WRITE | EXEC).unwrap();
        memory.write(CODE, code).unwrap();
        let state = CpuState {
            eip: CODE,
            regs,
            debug_regs: [DATA, 0, 0, 0, 0, 1 | (kind | (len - 1) << 2) << 16],
            ..CpuState::default()
        };
        state.data_breakpoint_hit(&memory)
    }

    // spec: WINE-THR-6
    #[test]
    fn implicit_and_computed_operands_match_watched_bytes() {
        let at = |register: usize, value: u32| {
            let mut regs = [0; 8];
            regs[register] = value;
            regs
        };
        // mov eax, [ecx]: any overlap, reads only for R/W 3.
        assert_eq!(hit(&[0x8b, 0x01], 3, 1, at(1, DATA - 3)), 1);
        assert_eq!(hit(&[0x8b, 0x01], 3, 1, at(1, DATA - 4)), 0);
        assert_eq!(hit(&[0x8b, 0x01], 1, 4, at(1, DATA)), 0);
        // lea eax, [ecx] accesses nothing.
        assert_eq!(hit(&[0x8d, 0x01], 3, 4, at(1, DATA)), 0);
        // push eax; ret.
        assert_eq!(hit(&[0x50], 1, 4, at(4, DATA + 4)), 1);
        assert_eq!(hit(&[0xc3], 3, 4, at(4, DATA)), 1);
        // bts [ecx], eax reaches the word its bit offset selects.
        let mut bits = at(1, DATA + 8);
        bits[0] = -64i32 as u32;
        assert_eq!(hit(&[0x0f, 0xab, 0x01], 1, 4, bits), 1);
        // xlatb adds AL.
        let mut table = at(3, DATA - 0x10);
        table[0] = 0xff10;
        assert_eq!(hit(&[0xd7], 3, 1, table), 1);
        // rep stosd tests its next element, and none at a zero count.
        let mut string = at(7, DATA);
        assert_eq!(hit(&[0xf3, 0xab], 1, 4, string), 0);
        string[1] = 2;
        assert_eq!(hit(&[0xf3, 0xab], 1, 4, string), 1);
        // Execution and I/O breakpoints are not data breakpoints.
        assert_eq!(hit(&[0x89, 0x01], 0, 1, at(1, DATA)), 0);
        assert_eq!(hit(&[0x89, 0x01], 2, 1, at(1, DATA)), 0);
    }
}
