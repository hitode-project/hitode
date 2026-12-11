//! NT codes for precise x86 CPU stops.
//! Faults retain the stopped PC;
//! breakpoint addresses/CONTEXT follow native x86's one-byte PC adjustment;
//! Continuing execution always requires the guest handler's disposition.
//! Codes follow SDK ntstatus.h and Microsoft Learn's GetExceptionCode table.
//! An authored x86 Windows oracle (target/exception-arithmetic-native/probe.c)
//! verifies DIV zero -> 0xc0000094, nonzero unsigned/signed quotient overflow
//! -> 0xc0000095, and UD2 -> 0xc000001d, all at the original PC with flags0 and
//! no parameters. Architectural #DE is not always divide-by-zero.
use super::Record;
use adv_cpu::backend::{ArchitecturalState, FaultKind, Guest, GuestExt, Prot};
use adv_machine::exception::Exception;
use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};

const ACCESS_VIOLATION: u32 = 0xc000_0005;
const ILLEGAL_INSTRUCTION: u32 = 0xc000_001d;
const INTEGER_DIVIDE_BY_ZERO: u32 = 0xc000_0094;
const INTEGER_OVERFLOW: u32 = 0xc000_0095;
const PRIVILEGED_INSTRUCTION: u32 = 0xc000_0096;
const ARRAY_BOUNDS_EXCEEDED: u32 = 0xc000_008c;
const BREAKPOINT: u32 = 0x8000_0003;
const ASSERTION_FAILURE: u32 = 0xc000_0420;

pub fn map(
    cpu: &dyn Guest,
    event: &Exception,
    state: &ArchitecturalState,
) -> Result<Record, String> {
    if let Exception::Fault(adv_cpu::backend::Fault {
        kind: FaultKind::Trap(vector),
        pc,
    }) = event
    {
        return map_stop(
            cpu,
            &Exception::Trap {
                vector: *vector,
                pc: *pc,
            },
            state,
        );
    }
    let pc = match event {
        Exception::Fault(fault) => fault.pc,
        Exception::Trap { pc, .. } => *pc,
    };
    map_stop(cpu, event, state).map_err(|reason| {
        // Mapping failure is fatal: retain the original CPU stop rather than
        // losing it to the later exception-dispatch thunk PC. The existing
        // warning recorder still bounds distinct reasons and repetitions.
        format!(
            "{reason}; original CPU PC {pc:#010x}, captured EIP {:#010x}",
            state.eip
        )
    })
}

fn map_stop(
    cpu: &dyn Guest,
    event: &Exception,
    state: &ArchitecturalState,
) -> Result<Record, String> {
    let pc = match event {
        Exception::Fault(fault) => fault.pc,
        Exception::Trap { pc, .. } => *pc,
    };
    if pc != state.eip {
        return Err("CPU exception PC disagrees with captured x86 EIP".into());
    }
    let mut record = Record {
        code: 0,
        flags: 0,
        nested: 0,
        address: pc,
        count: 0,
        information: [0; 15],
    };
    record.code = match event {
        Exception::Fault(fault) => match &fault.kind {
            FaultKind::Read(address) | FaultKind::Write(address) | FaultKind::Fetch(address) => {
                record.information[0] = match fault.kind {
                    FaultKind::Read(_) => u32::from(is_rmw_memory_write(&instruction(cpu, pc))),
                    FaultKind::Write(_) => 1,
                    _ => 8,
                };
                record.information[1] = *address;
                record.count = 2;
                ACCESS_VIOLATION
            }
            FaultKind::InvalidInstruction => ILLEGAL_INSTRUCTION,
            FaultKind::IntegerDivideByZero => INTEGER_DIVIDE_BY_ZERO,
            FaultKind::Trap(_) => unreachable!("normalized architectural trap"),
            FaultKind::Other(reason) => {
                if matches!(
                    instruction(cpu, pc).mnemonic(),
                    Mnemonic::In
                        | Mnemonic::Out
                        | Mnemonic::Insb
                        | Mnemonic::Insw
                        | Mnemonic::Insd
                        | Mnemonic::Outsb
                        | Mnemonic::Outsw
                        | Mnemonic::Outsd
                        | Mnemonic::Hlt
                        | Mnemonic::Lidt
                        | Mnemonic::Lgdt
                        | Mnemonic::Ltr
                ) {
                    PRIVILEGED_INSTRUCTION
                } else {
                    return Err(format!("unclassified CPU fault: {reason}"));
                }
            }
        },
        Exception::Trap { vector: 0, .. } => {
            // Windows distinguishes zero divisors from quotient overflow even
            // though both DIV and IDIV raise architectural #DE (vector0).
            // The owned x86 oracle confirms all operands remain uncommitted.
            if divisor(cpu, state)? == 0 {
                INTEGER_DIVIDE_BY_ZERO
            } else {
                INTEGER_OVERFLOW
            }
        }
        Exception::Trap { vector: 16, .. } => {
            record.address = state.x87.ip;
            let status = state.x87.status & !(state.x87.control & 0x3f);
            if status & 1 != 0 {
                if status & 0x40 != 0 {
                    0xc000_0092
                } else {
                    0xc000_0090
                }
            } else if status & 2 != 0 {
                0xc000_008d
            } else if status & 4 != 0 {
                0xc000_008e
            } else if status & 8 != 0 {
                0xc000_0091
            } else if status & 0x10 != 0 {
                0xc000_0093
            } else if status & 0x20 != 0 {
                0xc000_008f
            } else {
                0xc000_0090
            }
        }
        Exception::Trap { vector: 19, .. } => {
            record.count = 1;
            0xc000_02b5
        }
        Exception::Trap { vector: 45, .. } => {
            record.address = pc + 1;
            record.count = 3;
            record.information[..3].copy_from_slice(&[state.regs[0], state.regs[1], state.regs[2]]);
            BREAKPOINT
        }
        Exception::Trap { vector: 1, .. } => 0x8000_0004,
        Exception::Trap { vector: 6, .. } => ILLEGAL_INSTRUCTION,
        // BOUND's #BR, at the instruction with no parameters.
        Exception::Trap { vector: 5, .. } => ARRAY_BOUNDS_EXCEEDED,
        // Measured on Windows 11 WoW64: `int 4` reports one byte back from
        // the retired EIP, which stays after the instruction.
        Exception::Trap { vector: 4, .. } => {
            record.address = pc.wrapping_sub(1);
            INTEGER_OVERFLOW
        }
        // `int 0x2c` reports and resumes at the instruction itself.
        Exception::Trap { vector: 0x2c, .. } => {
            record.address = pc.wrapping_sub(2);
            ASSERTION_FAILURE
        }
        Exception::Trap { vector: 13, .. }
            if matches!(
                instruction(cpu, pc).mnemonic(),
                Mnemonic::Cli | Mnemonic::Sti
            ) =>
        {
            PRIVILEGED_INSTRUCTION
        }
        Exception::Trap { vector: 13, .. } => {
            // Current WoW64 reports a user #GP as a read access violation at
            // an unknown address.
            record.count = 2;
            record.information[1] = u32::MAX;
            ACCESS_VIOLATION
        }
        Exception::Trap { vector: 3, .. } => {
            record.address = breakpoint_address(cpu, pc)?;
            record.count = 1; // Owned x86 native CC/CD03 oracle: Information[0]=0.
            BREAKPOINT
        }
        Exception::Trap { vector, .. } => {
            return Err(format!("unmapped x86 CPU exception vector {vector}"));
        }
    };
    Ok(record)
}

pub fn normalize_context(record: &Record, state: &mut ArchitecturalState) {
    if record.code == BREAKPOINT {
        // CPU INT traps report the retired PC. Native Win32 x86 backs it up
        // exactly one byte for both CC and CD03: CD03 therefore points at03.
        // The handler must explicitly advance/edit this saved EIP to continue;
        // returning unchanged repeats CC just as on the owned native oracle.
        state.eip = if record.count == 3 {
            record.address - 1
        } else {
            record.address
        };
    } else if record.code == ASSERTION_FAILURE {
        state.eip = record.address;
    } else if record.code == 0x8000_0004 {
        state.eflags &= !0x100;
    } else {
        // All other supported hardware stops are fault-class exceptions. x86
        // saves RF=1 for faults (#PF/#GP/#UD/#DE); the native x86 DLL-init
        // oracle observes this bit in the delivered Windows CONTEXT.
        state.eflags |= 1 << 16;
    }
}

fn breakpoint_address(cpu: &dyn Guest, pc: u32) -> Result<u32, String> {
    let last = pc
        .checked_sub(1)
        .ok_or_else(|| "x86 breakpoint PC underflow".to_owned())?;
    let byte = |address| {
        if cpu.accessible(address, 1, Prot::EXEC) {
            cpu.read_u8(address).ok()
        } else {
            None
        }
    };
    match byte(last) {
        Some(0xcc) => Ok(last),
        Some(0x03) if last.checked_sub(1).and_then(byte) == Some(0xcd) => Ok(last),
        _ => {
            Err("x86 breakpoint classification requires an executed CC or CD03 instruction".into())
        }
    }
}

fn register(state: &ArchitecturalState, register: Register) -> Option<u64> {
    let number = register as usize;
    let value = match register {
        _ if (Register::EAX as usize..=Register::EDI as usize).contains(&number) => {
            state.regs[number - Register::EAX as usize]
        }
        _ if (Register::AX as usize..=Register::DI as usize).contains(&number) => {
            state.regs[number - Register::AX as usize] & 0xffff
        }
        _ if (Register::AL as usize..=Register::BL as usize).contains(&number) => {
            state.regs[number - Register::AL as usize] & 0xff
        }
        _ if (Register::AH as usize..=Register::BH as usize).contains(&number) => {
            (state.regs[number - Register::AH as usize] >> 8) & 0xff
        }
        Register::FS => state.fs_base,
        Register::ES | Register::CS | Register::SS | Register::DS => 0,
        // GS and non-flat segment bases are outside the shared CPU profile.
        _ => return None,
    };
    Some(u64::from(value))
}

fn is_rmw_memory_write(instr: &iced_x86::Instruction) -> bool {
    if instr.is_invalid() {
        return false;
    }
    if instr.mnemonic() == Mnemonic::Xchg {
        return instr.op0_kind() == OpKind::Memory || instr.op1_kind() == OpKind::Memory;
    }
    instr.op0_kind() == OpKind::Memory
        && matches!(
            instr.mnemonic(),
            Mnemonic::Add
                | Mnemonic::Or
                | Mnemonic::Adc
                | Mnemonic::Sbb
                | Mnemonic::And
                | Mnemonic::Sub
                | Mnemonic::Xor
                | Mnemonic::Inc
                | Mnemonic::Dec
                | Mnemonic::Neg
                | Mnemonic::Not
                | Mnemonic::Rol
                | Mnemonic::Ror
                | Mnemonic::Rcl
                | Mnemonic::Rcr
                | Mnemonic::Shl
                | Mnemonic::Shr
                | Mnemonic::Sar
                | Mnemonic::Shld
                | Mnemonic::Shrd
                | Mnemonic::Bts
                | Mnemonic::Btr
                | Mnemonic::Btc
                | Mnemonic::Cmpxchg
                | Mnemonic::Cmpxchg8b
                | Mnemonic::Xadd
        )
}

fn instruction(cpu: &dyn Guest, pc: u32) -> iced_x86::Instruction {
    // Read only available executable bytes; an instruction may end at a page
    // boundary with the following page unmapped. No 15-byte overread is needed.
    let mut bytes = [0; 15];
    let mut length = 0;
    for (index, byte) in bytes.iter_mut().enumerate() {
        let address = pc.wrapping_add(index as u32);
        if !cpu.accessible(address, 1, Prot::EXEC) {
            break;
        }
        let Ok(value) = cpu.read_u8(address) else {
            break;
        };
        *byte = value;
        length += 1;
    }
    Decoder::with_ip(32, &bytes[..length], u64::from(pc), DecoderOptions::NONE).decode()
}

fn divisor(cpu: &dyn Guest, state: &ArchitecturalState) -> Result<u32, String> {
    let instruction = instruction(cpu, state.eip);
    if instruction.is_invalid() || !matches!(instruction.mnemonic(), Mnemonic::Div | Mnemonic::Idiv)
    {
        return Err(
            "x86 divide-error classification requires a readable DIV/IDIV instruction".into(),
        );
    }
    match instruction.op0_kind() {
        OpKind::Register => register(state, instruction.op0_register())
            .map(|value| value as u32)
            .ok_or_else(|| "x86 divide-error operand register is unsupported".into()),
        OpKind::Memory => {
            let address = instruction
                .virtual_address(0, 0, |r, _, _| register(state, r))
                .ok_or_else(|| "x86 divide-error operand address is unsupported".to_owned())?
                as u32;
            let size = instruction.memory_size().size();
            if !matches!(size, 1 | 2 | 4) {
                return Err("x86 divide-error operand width is unsupported".into());
            }
            let mut bytes = [0; 4];
            if !cpu.accessible(address, size as u32, Prot::READ)
                || cpu.read(address, &mut bytes[..size]).is_err()
            {
                return Err("x86 divide-error operand became unreadable".into());
            }
            Ok(u32::from_le_bytes(bytes))
        }
        _ => Err("x86 divide-error operand kind is unsupported".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rmw_memory_instructions_classify_as_write_faults() {
        let decode =
            |bytes: &[u8]| Decoder::with_ip(32, bytes, 0x1000, DecoderOptions::NONE).decode();
        assert!(is_rmw_memory_write(&decode(&[0x83, 0x20, 0x01]))); // and dword ptr [eax], 1
        assert!(is_rmw_memory_write(&decode(&[0xff, 0x00]))); // inc dword ptr [eax]
        assert!(is_rmw_memory_write(&decode(&[0x87, 0x01]))); // xchg [ecx], eax
        assert!(!is_rmw_memory_write(&decode(&[0x8b, 0x00]))); // mov eax, [eax]
        assert!(!is_rmw_memory_write(&decode(&[0x83, 0x38, 0x01]))); // cmp dword ptr [eax], 1
    }
}
