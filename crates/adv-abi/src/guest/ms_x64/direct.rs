//! Host bodies for hot Win64 leaf functions.
//!
//! A [`DirectBody64`] answers a guest call in place of the function's own code.
//! It either completes the call or stops before changing any register or guest
//! byte, so whoever dispatched it can run the function itself instead, which
//! then faults, waits or raises exactly where Windows code would.
//!
//! [`lookup`] names the bodies here: the C runtime's memory and string
//! functions and the locks an uncontended thread takes and leaves. They follow
//! the Wine modules the guest loads, so bind them only to those modules.
use std::marker::PhantomData;

use adv_cpu::amd64::{Access, GuestAddressSpace};
use adv_cpu::body::{Services, Stop};

use super::{
    Callee, Class, Frame, Gpr, Input, Invocation, Prototype, RETURN_ADDRESS, Return, ReturnValue,
    append, place,
};

mod crt;
mod sync;

/// What the machine tells a body about itself. The default lends no services,
/// and a body that needs one stops.
#[derive(Clone, Copy, Debug, Default)]
pub struct Host<'a> {
    services: Services,
    lent: PhantomData<&'a ()>,
    /// No other guest thread can be waiting on an address, as in a process
    /// with one thread. Leave it false unless that is certain.
    pub no_waiters: bool,
}

impl Host<'_> {
    /// Lend a machine's `services` for the lifetime of the result.
    ///
    /// # Safety
    /// Bodies read through these pointers without another check. For the whole
    /// lifetime `'a` of the returned `Host<'a>`, each must be null or point to
    /// the live storage the machine keeps in that field, and no `&mut` to that
    /// storage may exist. The caller picks `'a`, so bind it to a borrow of the
    /// machine.
    pub const unsafe fn lending(services: Services) -> Self {
        Self {
            services,
            lent: PhantomData,
            no_waiters: false,
        }
    }
}

/// A body: its inputs in the order it was bound, and the bits of its result.
/// One that stops has written nothing.
pub type Body64Fn = fn(&mut Memory64<'_>, [u64; 7]) -> Result<u64, Stop>;

/// The counterpart of [`super::DirectBody`] that the host calls, over the whole
/// 64-bit address space.
#[derive(Clone, Copy, Debug)]
pub struct DirectBody64 {
    call: Body64Fn,
    bulk: Option<crt::Bulk>,
    inputs: [Option<Input>; 7],
    output: Return,
}

impl DirectBody64 {
    /// As [`super::DirectBody::bind`].
    pub const fn bind(call: Body64Fn, prototype: &Prototype<'_>) -> Option<Self> {
        let Some(inputs) = place(prototype) else {
            return None;
        };
        Some(Self {
            call,
            bulk: None,
            inputs,
            output: prototype.returns(),
        })
    }

    /// Append an input that is not an argument.
    pub const fn with(mut self, input: Input) -> Option<Self> {
        if append(&mut self.inputs, input) {
            Some(self)
        } else {
            None
        }
    }

    /// Whether the bound prototype takes an argument in this integer register.
    pub fn uses_gpr(&self, reg: Gpr) -> bool {
        use super::Slot;
        self.inputs.iter().flatten().any(
            |input| matches!(input, Input::Argument(Slot::Gpr(r) | Slot::Both(_, r)) if *r == reg),
        )
    }

    /// Run at a reentrant thunk. A long memory operation can leave the
    /// remaining prefix at the same RIP so the scheduler can preempt it.
    pub fn run_step(&self, call: Invocation<'_>, host: Host<'_>) -> Result<(), Stop> {
        if let Some(bulk) = self.bulk
            && call.gpr(Gpr::R8) > crt::LONGEST
        {
            return bulk.step(call, host);
        }
        self.run(call, host)
    }

    /// Answer `call` and return to its caller. After [`Stop::Slow`], which any
    /// memory out of reach gives, or [`Stop::Guest`], which means the function
    /// has to wait or call out, the call is as it was.
    pub fn run(&self, call: Invocation<'_>, host: Host<'_>) -> Result<(), Stop> {
        let target = call.return_target().map_err(|_| Stop::Slow)?;
        let mut inputs = [0; 7];
        for (value, input) in inputs.iter_mut().zip(self.inputs.iter().flatten()) {
            *value = match *input {
                Input::Argument(slot) => call.slot(slot).map_err(|_| Stop::Slow)?,
                Input::Const(value) => value,
                Input::Teb => call.state.gs_base,
            };
        }
        let mut memory = Memory64 {
            return_slot: call.gpr(Gpr::Rsp),
            space: call.space,
            host,
        };
        let bits = (self.call)(&mut memory, inputs)?;
        let value = match self.output {
            Return::Void => None,
            Return::Rax | Return::Hidden => Some(ReturnValue::Rax(bits)),
            Return::Xmm0 => Some(ReturnValue::Xmm0(u128::from(bits))),
        };
        call.leave(target, value);
        Ok(())
    }
}

/// Guest memory as a body sees it. Null is out of reach even where page 0 is
/// mapped, and so is writing over the call's own return address, which the
/// function's own code would then return through. An empty access reaches
/// nothing, so any address will do.
pub struct Memory64<'a> {
    space: &'a mut GuestAddressSpace,
    return_slot: u64,
    host: Host<'a>,
}

impl Memory64<'_> {
    /// The machine's storage, live for as long as this memory: only
    /// [`Host::lending`] provides any.
    pub fn services(&self) -> Services {
        self.host.services
    }

    fn check_argument(&self, at: u64, length: usize, access: Access) -> Result<(), Stop> {
        if length == 0 {
            return Ok(());
        }
        let covers_return = access == Access::Write
            && overlap(
                (at, length as u64),
                (self.return_slot, RETURN_ADDRESS.into()),
            );
        if at == 0 || covers_return {
            return Err(Stop::Slow);
        }
        Ok(())
    }

    /// Whether every byte of the range can be read or written.
    pub fn check(&self, at: u64, length: usize, access: Access) -> Result<(), Stop> {
        self.check_argument(at, length, access)?;
        self.space.check(at, length, access).map_err(|_| Stop::Slow)
    }

    pub fn read(&self, at: u64, bytes: &mut [u8]) -> Result<(), Stop> {
        self.check_argument(at, bytes.len(), Access::Read)?;
        self.space.read(at, bytes).map_err(|_| Stop::Slow)
    }

    /// Write every byte or none.
    pub fn write(&mut self, at: u64, bytes: &[u8]) -> Result<(), Stop> {
        self.check_argument(at, bytes.len(), Access::Write)?;
        self.space.write(at, bytes).map_err(|_| Stop::Slow)
    }

    pub fn load<T: bytemuck::Pod>(&self, at: u64) -> Result<T, Stop> {
        let mut value = T::zeroed();
        self.read(at, bytemuck::bytes_of_mut(&mut value))?;
        Ok(value)
    }

    pub fn store<T: bytemuck::Pod>(&mut self, at: u64, value: T) -> Result<(), Stop> {
        self.write(at, bytemuck::bytes_of(&value))
    }
}

/// Whether two ranges share a byte. Each is an address and a length above zero,
/// and may end with the last address or run past it.
const fn overlap(a: (u64, u64), b: (u64, u64)) -> bool {
    // Distances between starts cannot overflow, where ends can.
    if a.0 <= b.0 {
        b.0 - a.0 < a.1
    } else {
        a.0 - b.0 < b.1
    }
}

/// A free function of integers and pointers.
const fn function(call: Body64Fn, result: Option<Class>, parameters: &[Class]) -> DirectBody64 {
    let prototype = Prototype {
        callee: Callee::Function,
        result,
        parameters,
        variadic: false,
    };
    DirectBody64::bind(call, &prototype).unwrap()
}

/// The body for a function the C runtime, `ntdll` or `kernel32` exports.
///
/// Comparisons return -1, 0 or 1 as the x64 C runtimes do. The `strncmp` and
/// `wcscmp` that `ntdll` itself exports return the difference of the units
/// instead, so leave those two to the guest.
pub fn lookup(export: &str) -> Option<DirectBody64> {
    Some(match export {
        // The x64 runtime's memcpy is its memmove, and callers rely on it.
        "memcpy" | "memmove" => crt::MEMMOVE,
        "memset" => crt::MEMSET,
        "memcmp" => crt::MEMCMP,
        "memchr" => crt::MEMCHR,
        "strcmp" => crt::STRCMP,
        "strncmp" => crt::STRNCMP,
        "wcscmp" => crt::WCSCMP,
        "strlen" => crt::STRLEN,
        "strchr" => crt::STRCHR,
        "wcslen" => crt::WCSLEN,
        "EnterCriticalSection" | "RtlEnterCriticalSection" => sync::ENTER,
        "TryEnterCriticalSection" | "RtlTryEnterCriticalSection" => sync::TRY_ENTER,
        "LeaveCriticalSection" | "RtlLeaveCriticalSection" => sync::LEAVE,
        "AcquireSRWLockExclusive" | "RtlAcquireSRWLockExclusive" => sync::ACQUIRE_EXCLUSIVE,
        "AcquireSRWLockShared" | "RtlAcquireSRWLockShared" => sync::ACQUIRE_SHARED,
        "TryAcquireSRWLockExclusive" | "RtlTryAcquireSRWLockExclusive" => {
            sync::TRY_ACQUIRE_EXCLUSIVE
        }
        "TryAcquireSRWLockShared" | "RtlTryAcquireSRWLockShared" => sync::TRY_ACQUIRE_SHARED,
        "ReleaseSRWLockShared" | "RtlReleaseSRWLockShared" => sync::RELEASE_SHARED,
        "ReleaseSRWLockExclusive" | "RtlReleaseSRWLockExclusive" => sync::RELEASE_EXCLUSIVE,
        _ => return None,
    })
}

#[cfg(test)]
mod tests;
