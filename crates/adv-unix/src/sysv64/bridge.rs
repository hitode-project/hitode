//! Materialize a call plan on the interrupted guest stack. The guest
//! returns through a registered thunk, so faults and callbacks can suspend it.
use super::{
    AggregateReturn, Class, Direction, Location, Passing, RED_ZONE, ReturnPlace, ThreadBases,
    plan_with_result,
};
use adv_cpu::{GuestAbi, GuestVa, amd64::Access};
use adv_machine::amd64::{Amd64State, Machine64, MemoryError, RSP, SparseMemory};

const UNIX_SAVE_BYTES: usize = 16 + 10 * 16;

fn save_to_unix(cpu: &Amd64State, mem: &mut SparseMemory, base: u64) -> Result<(), MemoryError> {
    let mut buf = [0u8; UNIX_SAVE_BYTES];
    buf[..8].copy_from_slice(&cpu.regs[7].to_le_bytes()); // Rdi
    buf[8..16].copy_from_slice(&cpu.regs[6].to_le_bytes()); // Rsi
    for i in 0..10 {
        let off = 16 + i * 16;
        buf[off..off + 16].copy_from_slice(&cpu.xmm[6 + i]);
    }
    mem.write(base, &buf)
}

fn restore_from_unix(
    cpu: &mut Amd64State,
    mem: &SparseMemory,
    base: u64,
) -> Result<(), MemoryError> {
    let mut buf = [0u8; UNIX_SAVE_BYTES];
    mem.read(base, &mut buf)?;
    cpu.regs[7] = u64::from_le_bytes(buf[..8].try_into().unwrap()); // Rdi
    cpu.regs[6] = u64::from_le_bytes(buf[8..16].try_into().unwrap()); // Rsi
    for i in 0..10 {
        let off = 16 + i * 16;
        cpu.xmm[6 + i].copy_from_slice(&buf[off..off + 16]);
    }
    Ok(())
}

fn gpr(location: Location) -> usize {
    match location {
        Location::Rax => 0,
        Location::Rdi => 7,
        Location::Rsi => 6,
        Location::Rcx => 1,
        Location::Rdx => 2,
        Location::R8 => 8,
        Location::R9 => 9,
        _ => unreachable!(),
    }
}

fn read(
    cpu: &Amd64State,
    mem: &SparseMemory,
    loc: Location,
    data: &mut [u8],
) -> Result<(), MemoryError> {
    match loc {
        Location::Padding => (),
        Location::Stack(off) => mem.read(
            cpu.regs[RSP]
                .checked_add(off)
                .ok_or(MemoryError::AddressOverflow)?,
            data,
        )?,
        Location::Xmm(i) => data.copy_from_slice(&cpu.xmm[i as usize][..data.len()]),
        _ => data.copy_from_slice(&cpu.regs[gpr(loc)].to_le_bytes()[..data.len()]),
    }
    Ok(())
}

fn write(
    cpu: &mut Amd64State,
    mem: &mut SparseMemory,
    loc: Location,
    data: &[u8],
) -> Result<(), MemoryError> {
    match loc {
        Location::Padding => (),
        Location::Stack(off) => mem.write(cpu.regs[RSP] + off, data)?,
        Location::Xmm(i) => cpu.xmm[i as usize][..data.len()].copy_from_slice(data),
        _ => {
            let mut bytes = [0; 8];
            bytes[..data.len()].copy_from_slice(data);
            cpu.regs[gpr(loc)] = u64::from_le_bytes(bytes);
        }
    }
    Ok(())
}

pub struct Call {
    rsp: u64,
    abi: GuestAbi,
    save_base: Option<u64>,
    result: Option<(AggregateReturn, u64)>,
}

impl Call {
    /// Enter at an MS x64 or SysV64 thunk with the original return address
    /// at RSP. All inputs are read before overlapping destinations change.
    pub fn enter<C>(
        machine: &mut Machine64<C>,
        target: GuestVa,
        return_thunk: GuestVa,
        signature: &[Class<'_>],
        variadic: bool,
    ) -> Result<Self, MemoryError> {
        Self::enter_with_result(
            machine,
            target,
            return_thunk,
            signature,
            variadic,
            Class::Integer,
        )
    }

    /// A hidden aggregate destination occupies the first argument slot of
    /// each ABI that requires it. The signature lists only explicit arguments.
    pub fn enter_with_result<C>(
        machine: &mut Machine64<C>,
        target: GuestVa,
        return_thunk: GuestVa,
        signature: &[Class<'_>],
        variadic: bool,
        result: Class<'_>,
    ) -> Result<Self, MemoryError> {
        let cpu = &machine.state;
        let mem = &mut machine.vm.memory;
        let rsp = cpu.regs[RSP];
        let (direction, abi) = match cpu.abi {
            GuestAbi::MsX64 => (Direction::ToUnix, GuestAbi::SysV64),
            GuestAbi::SysV64 => (Direction::ToWindows, GuestAbi::MsX64),
        };
        if direction == Direction::ToUnix
            && !variadic
            && matches!(result, Class::Integer)
            && signature.len() <= 16
            && signature.iter().all(|c| matches!(c, Class::Integer))
        {
            let count = signature.len();
            let save_base = rsp
                .checked_sub(UNIX_SAVE_BYTES as u64)
                .ok_or(MemoryError::InvalidPageRange)?;
            let extra_out = count.saturating_sub(6);
            let outgoing = (extra_out as u64) * 8;
            let callee_rsp = (save_base
                .checked_sub(outgoing)
                .ok_or(MemoryError::InvalidPageRange)?
                & !15)
                .checked_sub(8)
                .ok_or(MemoryError::InvalidPageRange)?;
            let stack_limit = callee_rsp
                .checked_sub(RED_ZONE)
                .ok_or(MemoryError::InvalidPageRange)?;
            mem.check(stack_limit, (rsp - stack_limit) as usize, Access::Write)?;
            const MS_REGS: [usize; 4] = [1, 2, 8, 9];
            const SYSV_REGS: [usize; 6] = [7, 6, 2, 1, 8, 9];
            let mut args = [0u64; 16];
            for (dst, &reg) in args.iter_mut().zip(&MS_REGS).take(count) {
                *dst = cpu.regs[reg];
            }
            if count > 4 {
                let extra_in = count - 4;
                let mut stack_in = [0u8; 12 * 8];
                let bytes = &mut stack_in[..extra_in * 8];
                let src = rsp.checked_add(40).ok_or(MemoryError::AddressOverflow)?;
                mem.read(src, bytes)?;
                for i in 0..extra_in {
                    args[4 + i] = u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap());
                }
            }
            save_to_unix(cpu, mem, save_base)?;
            let mut frame_out = [0u8; (1 + 10) * 8];
            frame_out[..8].copy_from_slice(&return_thunk.0.to_le_bytes());
            for i in 0..extra_out {
                frame_out[(i + 1) * 8..(i + 2) * 8].copy_from_slice(&args[6 + i].to_le_bytes());
            }
            mem.write(callee_rsp, &frame_out[..(1 + extra_out) * 8])?;
            let state = &mut machine.state;
            for (&reg, &val) in SYSV_REGS.iter().zip(&args).take(count) {
                state.regs[reg] = val;
            }
            state.regs[RSP] = callee_rsp;
            state.rip = target.0;
            state.abi = abi;
            return Ok(Self {
                rsp,
                abi: GuestAbi::MsX64,
                save_base: Some(save_base),
                result: None,
            });
        }
        let frame = plan_with_result(
            direction,
            signature,
            variadic,
            rsp,
            ThreadBases {
                gs_teb: cpu.gs_base,
                fs_tls: cpu.fs_base,
            },
            result,
        )
        .ok_or(MemoryError::InvalidPageRange)?;
        mem.check(
            frame.stack_limit,
            (rsp - frame.stack_limit) as usize,
            Access::Write,
        )?;
        let mut values = Vec::with_capacity(signature.len());
        for arg in &frame.arguments {
            let mut data = vec![0; arg.size as usize];
            match arg.from {
                Passing::Direct(loc) => read(cpu, mem, loc, &mut data)?,
                Passing::Split(parts) => {
                    for (loc, part) in parts.into_iter().zip(data.chunks_mut(8)) {
                        read(cpu, mem, loc, part)?;
                    }
                }
                Passing::Indirect { pointer, .. } => {
                    let mut address = [0; 8];
                    read(cpu, mem, pointer, &mut address)?;
                    mem.read(u64::from_le_bytes(address), &mut data)?;
                }
            }
            values.push(data);
        }
        let save_base = frame.saves.first().map(|&(_, at)| at);
        if let Some(base) = save_base {
            save_to_unix(cpu, mem, base)?;
        }
        let mut next = cpu.clone();
        let result = frame.result.map(|result| {
            let buffer = match result.caller {
                ReturnPlace::Hidden(reg) => cpu.regs[gpr(reg)],
                ReturnPlace::Registers(_) => result.scratch.unwrap_or_default(),
            };
            if let ReturnPlace::Hidden(reg) = result.callee {
                next.regs[gpr(reg)] = buffer;
            }
            (result, buffer)
        });
        next.regs[RSP] = frame.callee_rsp;
        mem.write(frame.callee_rsp, &return_thunk.0.to_le_bytes())?;
        for (arg, data) in frame.arguments.iter().zip(values) {
            match arg.to {
                Passing::Direct(loc) => write(&mut next, mem, loc, &data)?,
                Passing::Split(parts) => {
                    for (loc, part) in parts.into_iter().zip(data.chunks(8)) {
                        write(&mut next, mem, loc, part)?;
                    }
                }
                Passing::Indirect { pointer, copy } => {
                    let at = copy.unwrap();
                    mem.write(at, &data)?;
                    write(&mut next, mem, pointer, &at.to_le_bytes())?;
                }
            }
            if let Some(loc) = arg.mirror {
                write(&mut next, mem, loc, &data)?;
            }
        }
        if let Some(al) = frame.al {
            next.regs[0] = (next.regs[0] & !255) | u64::from(al);
        }
        next.rip = target.0;
        next.abi = abi;
        let caller = Self {
            rsp,
            abi: cpu.abi,
            save_base,
            result,
        };
        machine.state = next;
        Ok(caller)
    }

    /// Transfer the result to the caller while restoring the
    /// original ABI's nonvolatiles and performing the caller-facing RET.
    pub fn finish<C>(self, machine: &mut Machine64<C>) -> Result<(), MemoryError> {
        self.resume(machine, None)
    }

    /// A SYSCALL returns at the following instruction without a caller-facing RET.
    pub fn resume<C>(
        self,
        machine: &mut Machine64<C>,
        syscall_pc: Option<u64>,
    ) -> Result<(), MemoryError> {
        let mut next = machine.state.clone();
        let mem = &mut machine.vm.memory;
        if let Some((result, buffer)) = self.result {
            result.finish(&mut next, mem, buffer)?;
        }
        if let Some(base) = self.save_base {
            restore_from_unix(&mut next, mem, base)?;
        }
        if let Some(pc) = syscall_pc {
            next.rip = pc;
            next.regs[RSP] = self.rsp;
        } else {
            let mut ret = [0; 8];
            mem.read(self.rsp, &mut ret)?;
            next.rip = u64::from_le_bytes(ret);
            next.regs[RSP] = self.rsp + 8;
        }
        next.abi = self.abi;
        machine.state = next;
        Ok(())
    }
}

impl AggregateReturn {
    fn finish(
        self,
        cpu: &mut Amd64State,
        mem: &mut SparseMemory,
        buffer: u64,
    ) -> Result<(), MemoryError> {
        use ReturnPlace::*;
        if matches!((self.caller, self.callee), (Hidden(_), Hidden(_))) {
            cpu.regs[0] = buffer;
            return Ok(());
        }
        // Either side returning in registers limits the transfer to 16 bytes.
        let mut bytes = [0; 16];
        let data = &mut bytes[..self.size];
        match self.callee {
            Hidden(_) => mem.read(buffer, data)?,
            Registers(regs) => {
                for (loc, part) in regs.into_iter().zip(data.chunks_mut(8)) {
                    read(cpu, mem, loc, part)?;
                }
            }
        }
        match self.caller {
            Hidden(_) => {
                mem.write(buffer, data)?;
                cpu.regs[0] = buffer;
            }
            Registers(regs) => {
                for (loc, part) in regs.into_iter().zip(data.chunks(8)) {
                    write(cpu, mem, loc, part)?;
                }
            }
        }
        Ok(())
    }
}
