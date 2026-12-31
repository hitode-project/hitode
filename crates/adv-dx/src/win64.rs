//! Pure 64-bit Microsoft x64 DirectX entries over [`ServiceEnv`] and [`Vm64`].
//!
//! An [`Entry`] decodes one method's arguments and operates directly on the
//! caller's 64-bit [`Vm64`] address space through [`ServiceEnv`], with zero
//! 32-bit shadow [`adv_machine::Machine`], zero address-space mirroring, and
//! zero copy-in/copy-out staging.
//!
//! [`lookup`] finds an entry by the name its method is registered under, and
//! [`dispatch`] runs it against a [`Host`]. [`body`] finds the faster form of a
//! hot method, which the machine tries first. Interfaces are the `u32` keys of
//! [`adv_abi::com::InterfaceLayout::Win64`] allocated dynamically below 4 GiB
//! by [`ComArena64`].
mod com64;

pub(crate) use com64::ComArena64;

use adv_abi::com::Header64;
use adv_abi::guest::ms_x64::{
    Arguments, Callee, Class, DirectBody64, Frame, Gpr, Invocation, Outgoing, ReturnValue, Scalar,
};
use adv_abi::guest::{GuestPtr64, Handle, Handle64};
use adv_cpu::amd64::{Access, MemoryError, ScalarState};
use adv_machine::amd64::Vm64;
use adv_machine::{
    CallAbi, CtxId, Ext, Resume, ServiceContinuation, ServiceEnv, ServiceOutcome, Services,
};
use bytemuck::Pod;

/// Borrowed Win64 process state for one DirectX invocation — zero 32-bit shadow machine.
pub struct HostParts<'a> {
    pub context: CtxId,
    pub state: &'a mut ScalarState,
    pub vm: &'a mut Vm64,
    pub services: &'a mut Services,
    pub ext: &'a mut Ext,
    pub thunk: u32,
}

/// A 64-bit process stopped at a DirectX method or export's first instruction.
pub trait Host {
    fn parts(&mut self) -> HostParts<'_>;

    /// Where guest code enters a method directly, if the machine has such a place.
    /// Without one, the method's vtable slots lead through the entry the process
    /// first called, for [`dispatch`] to tell apart.
    fn method(&mut self, module: &str, name: &str) -> Option<u64> {
        let _ = (module, name);
        None
    }

    #[cfg(test)]
    fn note_access(&mut self) {}
}

/// A call an entry is answering.
pub struct Call<'a> {
    host: &'a mut dyn Host,
}

/// Answers a call, or fails where its stack arguments are out of reach.
pub type Entry = fn(&mut Call<'_>) -> Result<ServiceOutcome, MemoryError>;

/// The entry for a method or export, named as the registry names it.
pub fn lookup(module: &str, name: &str) -> Option<Entry> {
    match module {
        "d3d11.dll" => crate::d3d11::win64(name),
        #[cfg(feature = "gpu")]
        "d3d9.dll" => crate::d3d9::win64(name),
        "ddraw.dll" => crate::ddraw::win64(name),
        "dsound.dll" => crate::dsound::win64(name),
        "dxgi.dll" => crate::dxgi::win64(name),
        _ => None,
    }
}

/// The host body for a hot method, which answers without an environment or
/// stops for its [`lookup`] entry to answer.
pub fn body(module: &str, name: &str) -> Option<DirectBody64> {
    match (module, name) {
        #[cfg(feature = "gpu")]
        ("d3d9.dll", name) => crate::d3d9::win64_body(name),
        _ => None,
    }
}

fn may_return(state: &ScalarState) -> bool {
    state.regs[Gpr::Rsp as usize].is_multiple_of(16)
}

/// Whether the guest called the very method whose entry it is at, whose [`body`]
/// may then answer. Methods without a place of their own come through the entry
/// the process first called, and callbacks return to one: only [`dispatch`] tells
/// what those are for.
pub fn is_own_call(state: &ScalarState) -> bool {
    !may_return(state) && !ComArena64::is_through_stub(state)
}

/// Run `entry` and [`settle`] what it asks for. The guest also comes back here
/// from a callback of the method, whose call then goes on.
pub fn dispatch(entry: Entry, host: &mut dyn Host) -> Option<ServiceOutcome> {
    if let Some((thunk, outcome)) = resume_native(host) {
        return settle(&mut Through { host, thunk }, outcome);
    }
    if let Some((id, _module, name, entry)) = ComArena64::arrived(host) {
        let host = &mut Through { host, thunk: id };
        return match entry {
            Some(entry) => answer(entry, host),
            None => Some(ServiceOutcome::Fail(format!("{name} has no 64-bit entry"))),
        };
    }
    answer(entry, host)
}

fn answer(entry: Entry, host: &mut dyn Host) -> Option<ServiceOutcome> {
    {
        let parts = host.parts();
        let gate = parts.state.rip;
        if let Err(error) = ComArena64::enter(parts.vm, parts.ext, gate) {
            return Some(fault(error));
        }
    }
    abandon_native(host);
    let outcome = entry(&mut Call { host }).unwrap_or_else(fault);
    settle(host, outcome)
}

enum Transfer {
    Entered,
    Answered(ServiceOutcome),
    Declined(ServiceOutcome),
}

/// Return a finished call to its caller, or leave the guest at the callback the
/// call asks for, which gives `None`.
///
/// Any other outcome is the machine's to carry out. Once it has, it runs the
/// outcome's continuation on the calling thread and settles what that answers
/// here.
pub fn settle(host: &mut dyn Host, mut outcome: ServiceOutcome) -> Option<ServiceOutcome> {
    let result = loop {
        outcome = match outcome {
            ServiceOutcome::Call { .. } => match transfer_native(host, outcome) {
                Ok(Transfer::Entered) => return None,
                Ok(Transfer::Answered(next)) => next,
                Ok(Transfer::Declined(outcome)) => break Err(outcome),
                Err(error) => return Some(fault(error)),
            },
            ServiceOutcome::Return(value) => break Ok(ReturnValue::scalar(value)),
            ServiceOutcome::Return64(value) => break Ok(ReturnValue::scalar(value)),
            ServiceOutcome::Fail(_) => return Some(outcome),
            unfinished => break Err(unfinished),
        };
    };
    if let Err(error) = ComArena64::patch_direct(host) {
        return Some(fault(error));
    }
    match result {
        Ok(value) => {
            let parts = host.parts();
            let invocation = Invocation {
                state: parts.state,
                space: &mut parts.vm.memory,
            };
            invocation.finish(Some(value)).err().map(fault)
        }
        Err(unfinished) => Some(unfinished),
    }
}

/// Forget the callbacks a thread that ended was in, by the address of its TEB.
/// Their calls end with them.
pub fn abandon(ext: &mut Ext, teb: u64) {
    if let Some(calls) = ext.try_get_mut::<NativeCalls>() {
        calls.pending.retain(|call| call.stack.teb != teb);
    }
}

const NATIVE_GUEST_CALL: u64 = u64::MAX - 1;

type NativeCallContinuation = Box<dyn FnOnce(&mut Call<'_>, u32) -> ServiceOutcome>;

enum PendingContinuation {
    Call(NativeCallContinuation),
    Service(ServiceContinuation),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct NativeStack {
    teb: u64,
    base: Option<u64>,
}

fn native_stack(parts: &HostParts<'_>) -> NativeStack {
    let teb = parts.state.gs_base;
    let base = teb.checked_add(8).map(GuestPtr64::<u64>::new);
    NativeStack {
        teb,
        base: base.and_then(|base| base.read(&parts.vm.memory).ok()),
    }
}

struct PendingNative {
    stack: NativeStack,
    returned: u64,
    entered: u64,
    thunk: u32,
    then: PendingContinuation,
}

struct NativeGuestCall {
    code: u64,
    rsp: Option<u64>,
    args: Vec<u64>,
    then: NativeCallContinuation,
}

#[derive(Default)]
struct NativeCalls {
    pending: Vec<PendingNative>,
    entering: Option<NativeGuestCall>,
}

struct Through<'a> {
    host: &'a mut dyn Host,
    thunk: u32,
}

impl Host for Through<'_> {
    fn parts(&mut self) -> HostParts<'_> {
        HostParts {
            thunk: self.thunk,
            ..self.host.parts()
        }
    }

    fn method(&mut self, module: &str, name: &str) -> Option<u64> {
        self.host.method(module, name)
    }

    #[cfg(test)]
    fn note_access(&mut self) {
        self.host.note_access();
    }
}

fn abandon_native(host: &mut dyn Host) {
    let parts = host.parts();
    let waiting = parts
        .ext
        .try_get::<NativeCalls>()
        .is_some_and(|calls| !calls.pending.is_empty());
    if !waiting {
        return;
    }
    let stack = native_stack(&parts);
    let rsp = parts.state.regs[Gpr::Rsp as usize];
    let pending = &mut parts.ext.get_mut::<NativeCalls>().pending;
    pending.retain(|call| call.stack != stack || call.returned > rsp);
}

fn transfer_native(host: &mut dyn Host, outcome: ServiceOutcome) -> Result<Transfer, MemoryError> {
    let ServiceOutcome::Call {
        target,
        abi,
        args,
        then,
    } = outcome
    else {
        return Ok(Transfer::Declined(outcome));
    };
    if target == NATIVE_GUEST_CALL {
        let entering = host
            .parts()
            .ext
            .try_get_mut::<NativeCalls>()
            .and_then(|calls| calls.entering.take());
        if let Some(call) = entering {
            ComArena64::patch_direct(host)?;
            let parts = host.parts();
            let thunk = parts.thunk;
            let stack = native_stack(&parts);
            let entered = parts.state.regs[Gpr::Rsp as usize];
            let method = parts.state.rip;
            if let Some(rsp) = call.rsp {
                parts.state.regs[Gpr::Rsp as usize] = rsp;
            }
            let mut outgoing = Outgoing::new(false);
            for arg in call.args {
                outgoing.push(arg);
            }
            if let Err(error) = outgoing.enter(parts.state, &mut parts.vm.memory, call.code, method)
            {
                parts.state.regs[Gpr::Rsp as usize] = entered;
                return Err(error);
            }
            let returned = parts.state.regs[Gpr::Rsp as usize] + 8;
            parts
                .ext
                .get_or_default::<NativeCalls>()
                .pending
                .push(PendingNative {
                    stack,
                    returned,
                    entered,
                    thunk,
                    then: PendingContinuation::Call(call.then),
                });
            return Ok(Transfer::Entered);
        }
    }
    if abi != CallAbi::Windows {
        return Ok(Transfer::Declined(ServiceOutcome::Call {
            target,
            abi,
            args,
            then,
        }));
    }
    if let Some((id, Some(entry))) = ComArena64::stub_entry(host.parts().ext, target)
        && args.len() <= 4
    {
        let saved = {
            let parts = host.parts();
            let saved = parts.state.clone();
            for (reg, &val) in [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9].iter().zip(&args) {
                parts.state.regs[*reg as usize] = val;
            }
            saved
        };
        let inner = {
            let mut through = Through { host, thunk: id };
            entry(&mut Call { host: &mut through }).unwrap_or_else(fault)
        };
        *host.parts().state = saved;
        let next = match inner {
            ServiceOutcome::Return(v) => {
                let parts = host.parts();
                let mut env = ServiceEnv {
                    context: parts.context,
                    vm: parts.vm,
                    services: parts.services,
                    ext: parts.ext,
                    thunk: parts.thunk,
                };
                then(&mut env, Resume::Returned(v))
            }
            ServiceOutcome::Return64(v) => {
                let parts = host.parts();
                let mut env = ServiceEnv {
                    context: parts.context,
                    vm: parts.vm,
                    services: parts.services,
                    ext: parts.ext,
                    thunk: parts.thunk,
                };
                then(&mut env, Resume::Returned(v as u32))
            }
            other => chain_service_outcome(other, then),
        };
        return Ok(Transfer::Answered(next));
    }
    ComArena64::patch_direct(host)?;
    let parts = host.parts();
    let thunk = parts.thunk;
    let stack = native_stack(&parts);
    let entered = parts.state.regs[Gpr::Rsp as usize];
    let method = parts.state.rip;
    let mut outgoing = Outgoing::new(false);
    for arg in args {
        outgoing.push(arg);
    }
    if let Err(error) = outgoing.enter(parts.state, &mut parts.vm.memory, target, method) {
        parts.state.regs[Gpr::Rsp as usize] = entered;
        return Err(error);
    }
    let returned = parts.state.regs[Gpr::Rsp as usize] + 8;
    parts
        .ext
        .get_or_default::<NativeCalls>()
        .pending
        .push(PendingNative {
            stack,
            returned,
            entered,
            thunk,
            then: PendingContinuation::Service(then),
        });
    Ok(Transfer::Entered)
}

fn resume_native(host: &mut dyn Host) -> Option<(u32, ServiceOutcome)> {
    let (call, value) = {
        let parts = host.parts();
        let empty = parts
            .ext
            .try_get::<NativeCalls>()
            .is_none_or(|calls| calls.pending.is_empty());
        if empty {
            return None;
        }
        let rsp = parts.state.regs[Gpr::Rsp as usize];
        if !may_return(parts.state) {
            return None;
        }
        let stack = native_stack(&parts);
        let pending = &mut parts.ext.get_mut::<NativeCalls>().pending;
        let waits = |call: &PendingNative| call.stack == stack && call.returned == rsp;
        let index = pending.iter().rposition(waits)?;
        let call = pending.remove(index);
        let regs = &mut parts.state.regs;
        regs[Gpr::Rsp as usize] = call.entered;
        let value = regs[Gpr::Rax as usize] as u32;
        (call, value)
    };
    let thunk = call.thunk;
    let mut through = Through { host, thunk };
    let outcome = match call.then {
        PendingContinuation::Call(then) => then(&mut Call { host: &mut through }, value),
        PendingContinuation::Service(then) => {
            let parts = through.parts();
            let mut env = ServiceEnv {
                context: parts.context,
                vm: parts.vm,
                services: parts.services,
                ext: parts.ext,
                thunk: parts.thunk,
            };
            then(&mut env, Resume::Returned(value))
        }
    };
    Some((thunk, outcome))
}

fn chain_service_outcome(outcome: ServiceOutcome, after: ServiceContinuation) -> ServiceOutcome {
    match outcome {
        ServiceOutcome::Return(v) => {
            ServiceOutcome::defer(move |env| after(env, Resume::Returned(v)))
        }
        ServiceOutcome::Return64(v) => {
            ServiceOutcome::defer(move |env| after(env, Resume::Returned(v as u32)))
        }
        ServiceOutcome::Call {
            target,
            abi,
            args,
            then,
        } => ServiceOutcome::Call {
            target,
            abi,
            args,
            then: Box::new(move |env, resume| chain_service_outcome(then(env, resume), after)),
        },
        ServiceOutcome::Block {
            wait,
            then,
            allow_time_skip,
        } => ServiceOutcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| chain_service_outcome(then(env, resume), after)),
        },
        ServiceOutcome::Defer { then } => ServiceOutcome::Defer {
            then: Box::new(move |env| chain_service_outcome(then(env), after)),
        },
        ServiceOutcome::HostRequest { then } => ServiceOutcome::HostRequest {
            then: Box::new(move |env| chain_service_outcome(then(env), after)),
        },
        other => other,
    }
}

fn fault(error: MemoryError) -> ServiceOutcome {
    ServiceOutcome::Fail(format!("ABI guest memory fault: {error:?}"))
}

impl Call<'_> {
    pub fn env(&mut self) -> ServiceEnv<'_> {
        let parts = self.host.parts();
        ServiceEnv {
            context: parts.context,
            vm: parts.vm,
            services: parts.services,
            ext: parts.ext,
            thunk: parts.thunk,
        }
    }

    /// The arguments of a method or function, `this` included.
    pub fn arguments<T: Parameters>(&mut self) -> Result<T, MemoryError> {
        let parts = self.host.parts();
        let invocation = Invocation {
            state: parts.state,
            space: &mut parts.vm.memory,
        };
        T::decode(&mut invocation.arguments(Callee::Method, Some(Class::Integer)))
    }

    pub fn read<T: Pod>(&mut self, at: GuestPtr64<T>) -> Result<T, MemoryError> {
        #[cfg(test)]
        self.host.note_access();
        at.read(&self.host.parts().vm.memory)
    }

    pub fn write<T: Pod>(&mut self, at: GuestPtr64<T>, value: T) -> Result<(), MemoryError> {
        #[cfg(test)]
        self.host.note_access();
        at.write(&mut self.host.parts().vm.memory, value)
    }

    /// Whether a whole value could be read or written.
    pub fn check<T>(&mut self, at: GuestPtr64<T>, access: Access) -> Result<(), MemoryError> {
        self.range(at, size_of::<T>(), access)
    }

    /// Read `count` elements, touching nothing for an empty array.
    pub fn array<T: Pod>(&mut self, at: GuestPtr64<T>, count: u64) -> Result<Vec<T>, MemoryError> {
        let bytes = count
            .checked_mul(size_of::<T>() as u64)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .ok_or(MemoryError::AddressOverflow)?;
        // The range is mapped before its size is allocated.
        self.range(at, bytes, Access::Read)?;
        let mut values = vec![T::zeroed(); count as usize];
        self.host
            .parts()
            .vm
            .memory
            .read(at.addr(), bytemuck::cast_slice_mut(&mut values))?;
        Ok(values)
    }

    /// The interfaces an array of pointers names.
    pub fn interfaces(
        &mut self,
        at: GuestPtr64<GuestPtr64<Header64>>,
        count: u64,
    ) -> Result<Vec<u32>, MemoryError> {
        let pointers = self.array(at, count)?;
        Ok(pointers.into_iter().map(|p| Interface::from(p).0).collect())
    }

    pub fn read_bytes(&mut self, at: GuestPtr64<u8>, bytes: &mut [u8]) -> Result<(), MemoryError> {
        self.range(at, bytes.len(), Access::Read)?;
        #[cfg(test)]
        self.host.note_access();
        self.host.parts().vm.memory.read(at.addr(), bytes)
    }

    /// Write every byte or none.
    pub fn write_bytes(&mut self, at: GuestPtr64<u8>, bytes: &[u8]) -> Result<(), MemoryError> {
        self.range(at, bytes.len(), Access::Write)?;
        #[cfg(test)]
        self.host.note_access();
        self.host.parts().vm.memory.write(at.addr(), bytes)
    }

    /// Whether `length` bytes could be read or written.
    pub fn range<T>(
        &mut self,
        at: GuestPtr64<T>,
        length: usize,
        access: Access,
    ) -> Result<(), MemoryError> {
        #[cfg(test)]
        self.host.note_access();
        if length != 0 && at.is_null() {
            return Err(MemoryError::Unmapped(0));
        }
        self.host.parts().vm.memory.check(at.addr(), length, access)
    }

    pub fn rsp(&mut self) -> u64 {
        self.host.parts().state.regs[Gpr::Rsp as usize]
    }

    /// Return a single-precision float in `xmm0` for a Win64 ABI method.
    pub fn return_f32(&mut self, value: f32) -> ServiceOutcome {
        self.host.parts().state.xmm[0] = u128::from(value.to_bits()).to_le_bytes();
        ServiceOutcome::Return(0)
    }

    /// Enter a 64-bit guest function with `args`, optionally below `rsp`, and
    /// resume `then` with its return value.
    pub fn enter_guest_at(
        &mut self,
        code: u64,
        rsp: Option<u64>,
        args: &[u64],
        then: impl FnOnce(&mut Call<'_>, u32) -> ServiceOutcome + 'static,
    ) -> ServiceOutcome {
        self.host
            .parts()
            .ext
            .get_or_default::<NativeCalls>()
            .entering = Some(NativeGuestCall {
            code,
            rsp,
            args: args.to_vec(),
            then: Box::new(then),
        });
        ServiceOutcome::call(NATIVE_GUEST_CALL, CallAbi::Windows, [], |_, _| {
            ServiceOutcome::Fail("a Win64 guest call was not settled".into())
        })
    }

    /// Call `slot` of a 64-bit COM `interface` (`1` = `AddRef`, `2` = `Release`).
    pub fn call_interface(
        &mut self,
        interface: u64,
        slot: u16,
        then: impl FnOnce(&mut Call<'_>, u32) -> ServiceOutcome + 'static,
    ) -> Result<ServiceOutcome, MemoryError> {
        if interface == 0 {
            return Ok(then(self, 1));
        }
        let code =
            GuestPtr64::<Header64>::new(interface).method(&self.host.parts().vm.memory, slot)?;
        Ok(self.enter_guest_at(code, None, &[interface], then))
    }
}

/// An interface argument by its key: zero for null, and for a pointer no
/// interface can have a key none is registered under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface(pub u32);

impl From<GuestPtr64<Header64>> for Interface {
    fn from(pointer: GuestPtr64<Header64>) -> Self {
        if pointer.is_null() {
            Self(0)
        } else {
            // Interfaces are aligned, so this key is never one's.
            Self(pointer.key().unwrap_or(u32::MAX))
        }
    }
}

impl Scalar for Interface {
    const CLASS: Class = Class::Integer;
    fn from_bits(bits: u64) -> Self {
        GuestPtr64::new(bits).into()
    }
    fn into_bits(self) -> u64 {
        u64::from(self.0)
    }
}

/// The handle an argument holds. `u32::MAX`, which names no object or window,
/// stands for a value that is not a handle's.
pub fn handle(wide: Handle64) -> u32 {
    wide.narrow().map_or(u32::MAX, |handle| handle.0)
}

/// A handle as a 64-bit process sees it.
pub fn wide_handle(handle: u32) -> Handle64 {
    Handle(handle).into()
}

/// Arguments decoded in order from their registers and stack slots.
pub trait Parameters: Sized {
    fn decode<F: Frame>(arguments: &mut Arguments<'_, F>) -> Result<Self, F::Fault>;
}

macro_rules! parameters {
    ($($name:ident)+) => {
        impl<$($name: Scalar),+> Parameters for ($($name,)+) {
            fn decode<Fr: Frame>(arguments: &mut Arguments<'_, Fr>) -> Result<Self, Fr::Fault> {
                Ok(($(arguments.next::<$name>()?,)+))
            }
        }
    };
}
parameters!(A);
parameters!(A B);
parameters!(A B C);
parameters!(A B C D);
parameters!(A B C D E);
parameters!(A B C D E F);
parameters!(A B C D E F G);
parameters!(A B C D E F G H);
parameters!(A B C D E F G H I);
parameters!(A B C D E F G H I J);
parameters!(A B C D E F G H I J K L);

/// Defines `$lookup`, naming entries by interface and method. A handler takes
/// the call, any values given here, and its arguments as one tuple.
macro_rules! entries {
    ($vis:vis fn $lookup:ident { $($face:literal {
        $($method:ident => $handler:ident $(($($given:expr),+))?),+ $(,)?
    })+ }) => {
        $vis fn $lookup(name: &str) -> Option<$crate::win64::Entry> {
            Some(match name {
                $($(concat!($face, "::", stringify!($method)) => |call| {
                    let arguments = call.arguments()?;
                    Ok($handler(call, $($($given,)+)? arguments))
                },)+)+
                _ => return None,
            })
        }

        /// The methods above, which the registry must know as well.
        #[cfg(test)]
        $vis const METHODS: &[&str] = &[$($(concat!($face, "::", stringify!($method)),)+)+];
    };
}
pub(crate) use entries;

#[cfg(test)]
pub(crate) mod tests;
