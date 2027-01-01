//! Calls crossing between AMD64 guest code and the host.
//!
//! [`Invocation`] answers a call the guest made, and [`Outgoing::enter`] starts
//! one the host makes. Both work on whole 64-bit registers and addresses. A
//! memory fault leaves the registers as they were.
use adv_cpu::amd64::{GuestAddressSpace, MemoryError, ScalarState};

use super::{
    ARGUMENT_GPRS, Arguments, Callee, Class, Frame, Gpr, GuestPtr64, HOME_SPACE, Outgoing,
    RETURN_ADDRESS, ReturnValue, Xmm,
};

/// A guest call stopped at its callee's first instruction.
pub struct Invocation<'a> {
    pub state: &'a mut ScalarState,
    pub space: &'a mut GuestAddressSpace,
}

impl Frame for Invocation<'_> {
    type Fault = MemoryError;
    fn gpr(&self, register: Gpr) -> u64 {
        self.state.regs[register as usize]
    }
    fn xmm(&self, register: Xmm) -> u64 {
        u128::from_le_bytes(self.state.xmm[usize::from(register.0)]) as u64
    }
    fn stack(&self, offset: u32) -> Result<u64, MemoryError> {
        let address = self.gpr(Gpr::Rsp).checked_add(u64::from(offset));
        GuestPtr64::new(address.ok_or(MemoryError::AddressOverflow)?).read(self.space)
    }
}

impl Invocation<'_> {
    pub fn arguments(&self, callee: Callee, result: Option<Class>) -> Arguments<'_, Self> {
        Arguments::new(self, callee, result)
    }

    /// Return to the caller with `value`, or with nothing from a void function.
    /// The caller pops its own arguments.
    pub fn finish(self, value: Option<ReturnValue>) -> Result<(), MemoryError> {
        let target = self.return_target()?;
        self.leave(target, value);
        Ok(())
    }

    /// The address the caller resumes at, if control may transfer there.
    pub(super) fn return_target(&self) -> Result<u64, MemoryError> {
        canonical(self.stack(0)?)
    }

    /// [`Self::finish`] once the target is known, which nothing can stop.
    pub(super) fn leave(self, target: u64, value: Option<ReturnValue>) {
        match value {
            Some(ReturnValue::Rax(bits)) => self.state.regs[Gpr::Rax as usize] = bits,
            Some(ReturnValue::Xmm0(bits)) => self.state.xmm[0] = bits.to_le_bytes(),
            None => {}
        }
        let rsp = &mut self.state.regs[Gpr::Rsp as usize];
        *rsp = rsp.wrapping_add(u64::from(RETURN_ADDRESS));
        self.state.rip = target;
    }
}

/// An address control may transfer to: bits 63 to 48 repeat bit 47.
fn canonical(address: u64) -> Result<u64, MemoryError> {
    if (address << 16) as i64 >> 16 == address as i64 {
        Ok(address)
    } else {
        Err(MemoryError::NonCanonical(address))
    }
}

impl ReturnValue {
    /// The result a guest function left when it returned to the host.
    pub fn read(state: &ScalarState, class: Class) -> Self {
        if class.floating() || class == Class::Vector {
            Self::Xmm0(u128::from_le_bytes(state.xmm[0]))
        } else {
            Self::Rax(state.regs[Gpr::Rax as usize])
        }
    }
}

impl Outgoing {
    /// Enter `target` below the current RSP, returning to `return_to`. The
    /// callee leaves RSP above that return address, so the host saves the
    /// registers it wants back. A fault leaves the stack and registers alone.
    pub fn enter(
        &self,
        state: &mut ScalarState,
        space: &mut GuestAddressSpace,
        target: u64,
        return_to: u64,
    ) -> Result<(), MemoryError> {
        let target = canonical(target)?;
        let frame = u64::from(self.stack_bytes() + RETURN_ADDRESS);
        let rsp = (state.regs[Gpr::Rsp as usize] & !15)
            .checked_sub(frame)
            .ok_or(MemoryError::AddressOverflow)?;
        let mut words = vec![0u64; (frame / 8) as usize];
        words[0] = return_to;
        let arguments = (RETURN_ADDRESS + HOME_SPACE) as usize / 8;
        words[arguments..][..self.stack.len()].copy_from_slice(&self.stack);
        space.write(rsp, bytemuck::cast_slice(&words))?;

        for (register, value) in ARGUMENT_GPRS.into_iter().zip(self.gpr) {
            state.regs[register as usize] = value;
        }
        for (register, value) in state.xmm.iter_mut().zip(self.xmm) {
            *register = u128::from(value).to_le_bytes();
        }
        state.regs[Gpr::Rsp as usize] = rsp;
        state.rip = target;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
