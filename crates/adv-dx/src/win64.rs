//! Microsoft x64 entries over the calls each front shares between conventions.
//!
//! An [`Entry`] decodes one method's arguments and moves the caller's 64-bit
//! memory; the front's own calls, on decoded values, do the rest. An entry
//! settles the object it is called on before it reads what the caller points to.
//! From there it reads and refuses in the order of its Win32 counterpart, so
//! both give a caller the same HRESULT and leave the same outputs behind.
//!
//! [`lookup`] finds an entry by the name its method is registered under, and
//! [`dispatch`] runs it against a [`Host`]. [`body`] finds the faster form of a
//! hot method, which the machine tries first. Interfaces are the `u32` keys of
//! [`adv_abi::com::InterfaceLayout::Win64`]. No method here returns a
//! structure, so none takes a hidden return pointer.
mod lens;
mod realm;

pub use lens::{CallerMemory, GuestArgument, call_guest, caller_memory};
pub(crate) use lens::{beside_storage, with_storage};
#[cfg(feature = "gpu")]
pub(crate) use realm::has_ended;
pub use realm::{DcPixels, reserve_realm};
pub(crate) use realm::{
    Interfaces, Loan, SURFACES, forget, has_context, holds_surfaces, interfaces, is_wide,
    keep_exact_deadline, keep_pixels, lend, lend_direct, mapped, mirror_resident, named, reclaim,
    retain_surfaces, submitted_frame, unlend_exact,
};

use adv_abi::com::Header64;
use adv_abi::guest::ms_x64::{
    Arguments, Callee, Class, DirectBody64, Frame, Gpr, Invocation, Outgoing, ReturnValue, Scalar,
};
use adv_abi::guest::{GuestPtr64, Handle, Handle64};
use adv_abi::{Env, Outcome};
use adv_cpu::amd64::{Access, MemoryError, ScalarState};
use adv_machine::Ext;
use bytemuck::Pod;

/// A process stopped at a method's first instruction.
///
/// The guest's address space and the memory the environment's CPU sees are lent one
/// at a time, since both can belong to one processor. They are apart all the same:
/// a handler that needs both gets the first while the second is empty.
pub trait Host {
    fn invocation(&mut self) -> Invocation<'_>;
    /// Its `thunk` must be the method's, which diagnostics name.
    fn env(&mut self) -> Env<'_>;
    /// Where guest code enters a method directly, if the machine has such a place.
    /// Without one, the method's vtable slots lead through the entry the process
    /// first called, for [`dispatch`] to tell apart.
    fn method(&mut self, module: &str, name: &str) -> Option<u64> {
        let _ = (module, name);
        None
    }
}

/// A call an entry is answering.
pub struct Call<'a> {
    host: &'a mut dyn Host,
}

/// Answers a call, or fails where its stack arguments are out of reach.
pub type Entry = fn(&mut Call<'_>) -> Result<Outcome, MemoryError>;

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
    !may_return(state) && !realm::is_through_stub(state)
}

/// Run `entry` and [`settle`] what it asks for. The guest also comes back here
/// from a callback of the method, whose call then goes on.
pub fn dispatch(entry: Entry, host: &mut dyn Host) -> Option<Outcome> {
    if let Some((thunk, outcome)) = resume_native(host) {
        return settle(&mut realm::Through { host, thunk }, outcome);
    }
    if let Some((thunk, entry)) = realm::arrived(host) {
        let host = &mut realm::Through { host, thunk };
        return match entry {
            Some(entry) => answer(entry, host),
            None => {
                let env = host.env();
                let name = &env.sys.thunks.get(thunk).name;
                Some(Outcome::Fail(format!("{name} has no 64-bit entry")))
            }
        };
    }
    answer(entry, host)
}

fn answer(entry: Entry, host: &mut dyn Host) -> Option<Outcome> {
    if let Err(error) = realm::enter(host) {
        return Some(fault(error));
    }
    abandon_native(host);
    let outcome = entry(&mut Call { host }).unwrap_or_else(fault);
    settle(host, outcome)
}

enum Transfer {
    Entered,
    Answered(Outcome),
    Declined(Outcome),
}

/// Return a finished call to its caller, or leave the guest at the callback the
/// call asks for, which gives `None`.
///
/// Any other outcome is the machine's to carry out. Once it has, it runs the
/// outcome's continuation, on the thread that made the call, with
/// [`env`](Host::env) of a host that has not moved, and settles what that answers
/// here. A handler's continuation needs its caller's memory, so all this one does
/// is ask to be settled. The time of a [`Block`](Outcome::Block) is exact, and
/// waiting beyond it for a timer tick is the machine's choice. A machine that
/// drops a continuation cancels its call, and nothing of it is left.
pub fn settle(host: &mut dyn Host, mut outcome: Outcome) -> Option<Outcome> {
    let result = loop {
        outcome = match outcome {
            Outcome::Call { .. } => match transfer_native(host, outcome) {
                Ok(Transfer::Entered) => return None,
                Ok(Transfer::Answered(outcome)) => outcome,
                Ok(Transfer::Declined(outcome)) => break Err(outcome),
                Err(error) => return Some(fault(error)),
            },
            Outcome::Return(value) => break Ok(ReturnValue::scalar(value)),
            Outcome::Return64(value) => break Ok(ReturnValue::scalar(value)),
            Outcome::ReturnF32(value) => break Ok(ReturnValue::scalar(value)),
            Outcome::ReturnF64(value) => break Ok(ReturnValue::scalar(value)),
            Outcome::Fail(_) => return Some(outcome),
            unfinished => break Err(unfinished),
        };
    };
    // Other threads run while a call waits, and may find what it made so far.
    if let Err(error) = realm::publish(host) {
        return Some(fault(error));
    }
    match result {
        Ok(value) => host.invocation().finish(Some(value)).err().map(fault),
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

const CONTINUE_CALL: u32 = u32::MAX - 2;
const NATIVE_GUEST_CALL: u32 = u32::MAX - 3;

type NativeContinuation = Box<dyn FnOnce(&mut Call<'_>, u32) -> Outcome>;
type ResumeCall = Box<dyn FnOnce(&mut Call<'_>) -> Outcome>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct NativeStack {
    teb: u64,
    base: Option<u64>,
}

fn native_stack(host: &mut dyn Host) -> NativeStack {
    let invocation = host.invocation();
    let teb = invocation.state.gs_base;
    let base = teb.checked_add(8).map(GuestPtr64::<u64>::new);
    NativeStack {
        teb,
        base: base.and_then(|base| base.read(invocation.space).ok()),
    }
}

struct PendingNative {
    stack: NativeStack,
    returned: u64,
    entered: u64,
    thunk: u32,
    then: NativeContinuation,
}

struct NativeGuestCall {
    code: u64,
    rsp: Option<u64>,
    args: Vec<u64>,
    then: NativeContinuation,
}

#[derive(Default)]
struct NativeCalls {
    pending: Vec<PendingNative>,
    entering: Option<NativeGuestCall>,
    continuations: Vec<(u32, ResumeCall)>,
    #[allow(dead_code)]
    next_continuation: u32,
}

/// Continue a waiting Win64 entry with full access to its caller's memory.
#[allow(dead_code)]
pub(crate) fn with_call(
    env: &mut Env<'_>,
    body: impl FnOnce(&mut Call<'_>) -> Outcome + 'static,
) -> Outcome {
    let calls = env.ext.get_or_default::<NativeCalls>();
    let index = calls.next_continuation;
    calls.next_continuation = index.wrapping_add(1);
    calls.continuations.push((index, Box::new(body)));
    Outcome::call(CONTINUE_CALL, [index], |_, _| {
        Outcome::Fail("a Win64 continuation was not settled".into())
    })
}

/// Run `body` inside [`with_storage`] and re-enter storage across any
/// guest callback, wait, or deferral its outcome starts.
pub(crate) fn in_storage(
    call: &mut Call<'_>,
    body: impl FnOnce(&mut Env<'_>) -> Outcome,
) -> Outcome {
    keep_storage(with_storage(call, body))
}

fn keep_storage(outcome: Outcome) -> Outcome {
    match outcome {
        Outcome::Call {
            target,
            args,
            then,
            stack,
            unwindable,
        } if target != CONTINUE_CALL
            && target != NATIVE_GUEST_CALL
            && target != lens::GUEST_CALL =>
        {
            Outcome::Call {
                target,
                args,
                stack,
                unwindable,
                then: Box::new(move |env, resume| {
                    with_call(env, move |call| {
                        in_storage(call, move |env| then(env, resume))
                    })
                }),
            }
        }
        Outcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            allow_time_skip,
            then: Box::new(move |env, resume| {
                with_call(env, move |call| {
                    in_storage(call, move |env| then(env, resume))
                })
            }),
        },
        Outcome::Defer { then } => {
            Outcome::defer(move |env| with_call(env, move |call| in_storage(call, then)))
        }
        other => other,
    }
}

fn abandon_native(host: &mut dyn Host) {
    let waiting = host
        .env()
        .ext
        .try_get::<NativeCalls>()
        .is_some_and(|calls| !calls.pending.is_empty());
    if !waiting {
        return;
    }
    let stack = native_stack(host);
    let rsp = host.invocation().state.regs[Gpr::Rsp as usize];
    let pending = &mut host.env().ext.get_mut::<NativeCalls>().pending;
    pending.retain(|call| call.stack != stack || call.returned > rsp);
}

fn transfer_native(host: &mut dyn Host, outcome: Outcome) -> Result<Transfer, MemoryError> {
    let Outcome::Call {
        target,
        ref args,
        then,
        stack: scratch,
        unwindable,
    } = outcome
    else {
        return Ok(Transfer::Declined(outcome));
    };
    if target == CONTINUE_CALL {
        let index = args.first().copied();
        let body = host
            .env()
            .ext
            .try_get_mut::<NativeCalls>()
            .and_then(|calls| {
                let pos = calls
                    .continuations
                    .iter()
                    .position(|(id, _)| Some(*id) == index)?;
                Some(calls.continuations.remove(pos).1)
            });
        if let Some(body) = body {
            return Ok(Transfer::Answered(body(&mut Call { host })));
        }
    }
    if target == NATIVE_GUEST_CALL {
        let entering = host
            .env()
            .ext
            .try_get_mut::<NativeCalls>()
            .and_then(|calls| calls.entering.take());
        if let Some(call) = entering {
            let thunk = host.env().thunk;
            realm::publish(host)?;
            let stack = native_stack(host);
            let invocation = host.invocation();
            let entered = invocation.state.regs[Gpr::Rsp as usize];
            let method = invocation.state.rip;
            if let Some(rsp) = call.rsp {
                invocation.state.regs[Gpr::Rsp as usize] = rsp;
            }
            let mut outgoing = Outgoing::new(false);
            for arg in call.args {
                outgoing.push(arg);
            }
            if let Err(error) =
                outgoing.enter(invocation.state, invocation.space, call.code, method)
            {
                invocation.state.regs[Gpr::Rsp as usize] = entered;
                return Err(error);
            }
            let returned = invocation.state.regs[Gpr::Rsp as usize] + 8;
            host.env()
                .ext
                .get_or_default::<NativeCalls>()
                .pending
                .push(PendingNative {
                    stack,
                    returned,
                    entered,
                    thunk,
                    then: call.then,
                });
            return Ok(Transfer::Entered);
        }
    }
    if target == lens::GUEST_CALL {
        let guest_call = host
            .env()
            .ext
            .try_get_mut::<lens::StorageState>()
            .and_then(|s| s.guest.take());
        if let Some(gc) = guest_call {
            let thunk = host.env().thunk;
            realm::publish(host)?;
            let stack = native_stack(host);
            let invocation = host.invocation();
            let entered = invocation.state.regs[Gpr::Rsp as usize];
            let method = invocation.state.rip;
            invocation.state.regs[Gpr::Rsp as usize] = gc.rsp;
            let mut outgoing = Outgoing::new(false);
            outgoing.push(gc.argument);
            if let Err(error) = outgoing.enter(invocation.state, invocation.space, gc.code, method)
            {
                invocation.state.regs[Gpr::Rsp as usize] = entered;
                return Err(error);
            }
            let returned = invocation.state.regs[Gpr::Rsp as usize] + 8;
            host.env()
                .ext
                .get_or_default::<NativeCalls>()
                .pending
                .push(PendingNative {
                    stack,
                    returned,
                    entered,
                    thunk,
                    then: Box::new(move |call, value| {
                        in_storage(call, move |env| {
                            then(env, adv_machine::Resume::Returned(value))
                        })
                    }),
                });
            return Ok(Transfer::Entered);
        }
    }
    Ok(Transfer::Declined(Outcome::Call {
        target,
        args: args.clone(),
        then,
        stack: scratch,
        unwindable,
    }))
}

fn resume_native(host: &mut dyn Host) -> Option<(u32, Outcome)> {
    let empty = host
        .env()
        .ext
        .try_get::<NativeCalls>()
        .is_none_or(|calls| calls.pending.is_empty());
    if empty {
        return None;
    }
    let state = host.invocation().state;
    let rsp = state.regs[Gpr::Rsp as usize];
    if !may_return(state) {
        return None;
    }
    let stack = native_stack(host);
    let call = {
        let pending = &mut host.env().ext.get_mut::<NativeCalls>().pending;
        let waits = |call: &PendingNative| call.stack == stack && call.returned == rsp;
        let index = pending.iter().rposition(waits)?;
        pending.remove(index)
    };
    let regs = &mut host.invocation().state.regs;
    regs[Gpr::Rsp as usize] = call.entered;
    let value = regs[Gpr::Rax as usize] as u32;
    let thunk = call.thunk;
    let mut through = realm::Through { host, thunk };
    Some((thunk, (call.then)(&mut Call { host: &mut through }, value)))
}

fn fault(error: MemoryError) -> Outcome {
    Outcome::Fail(format!("ABI guest memory fault: {error:?}"))
}

impl Call<'_> {
    pub fn env(&mut self) -> Env<'_> {
        self.host.env()
    }

    /// The arguments of a method or function, `this` included.
    pub fn arguments<T: Parameters>(&mut self) -> Result<T, MemoryError> {
        let invocation = self.host.invocation();
        T::decode(&mut invocation.arguments(Callee::Method, Some(Class::Integer)))
    }

    pub fn read<T: Pod>(&mut self, at: GuestPtr64<T>) -> Result<T, MemoryError> {
        at.read(self.host.invocation().space)
    }

    pub fn write<T: Pod>(&mut self, at: GuestPtr64<T>, value: T) -> Result<(), MemoryError> {
        at.write(self.host.invocation().space, value)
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
        let space = self.host.invocation().space;
        space.read(at.addr(), bytemuck::cast_slice_mut(&mut values))?;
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
        self.host.invocation().space.read(at.addr(), bytes)
    }

    /// Write every byte or none.
    pub fn write_bytes(&mut self, at: GuestPtr64<u8>, bytes: &[u8]) -> Result<(), MemoryError> {
        self.range(at, bytes.len(), Access::Write)?;
        self.host.invocation().space.write(at.addr(), bytes)
    }

    /// Whether `length` bytes could be read or written.
    pub fn range<T>(
        &mut self,
        at: GuestPtr64<T>,
        length: usize,
        access: Access,
    ) -> Result<(), MemoryError> {
        if length != 0 && at.is_null() {
            return Err(MemoryError::Unmapped(0));
        }
        let space = self.host.invocation().space;
        space.check(at.addr(), length, access)
    }

    pub fn rsp(&mut self) -> u64 {
        self.host.invocation().state.regs[Gpr::Rsp as usize]
    }

    /// Enter a 64-bit guest function with `args`, optionally below `rsp`, and
    /// resume `then` with its return value.
    pub fn enter_guest_at(
        &mut self,
        code: u64,
        rsp: Option<u64>,
        args: &[u64],
        then: impl FnOnce(&mut Call<'_>, u32) -> Outcome + 'static,
    ) -> Outcome {
        self.env().ext.get_or_default::<NativeCalls>().entering = Some(NativeGuestCall {
            code,
            rsp,
            args: args.to_vec(),
            then: Box::new(then),
        });
        Outcome::call(NATIVE_GUEST_CALL, [], |_, _| {
            Outcome::Fail("a Win64 guest call was not settled".into())
        })
    }

    /// Call `slot` of a 64-bit COM `interface` (`1` = `AddRef`, `2` = `Release`).
    pub fn call_interface(
        &mut self,
        interface: u64,
        slot: u16,
        then: impl FnOnce(&mut Call<'_>, u32) -> Outcome + 'static,
    ) -> Result<Outcome, MemoryError> {
        if interface == 0 {
            return Ok(then(self, 1));
        }
        let code =
            GuestPtr64::<Header64>::new(interface).method(self.host.invocation().space, slot)?;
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
