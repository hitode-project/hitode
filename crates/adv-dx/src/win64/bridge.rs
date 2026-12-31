//! Win64 calls answered by the Win32 handlers of a front.
//!
//! A bridged method has no entry of its own. Its arguments are laid out as a
//! Win32 caller would push them, and what they point to appears below 4 GiB
//! through the call's [`Windows`]. The front's registered handler then runs on
//! that frame. Both conventions therefore share every check, result and side
//! effect.
//!
//! [`plan`] derives each parameter's treatment from the ABI metadata, and
//! [`shape`] knows the records whose layouts differ. The [`Lens`] a handler gets
//! for its CPU reaches the caller's own memory, so what the caller cannot read or
//! write the handler cannot either, and it refuses that in its own order. Only
//! the receiver is settled before the handler runs: some take it for granted.
//!
//! A handler can call the guest: enumeration callbacks, and the `AddRef` and
//! `Release` of an interface the guest implements. [`transfer`] starts such a
//! call in 64-bit code with the method's own address as its return address, and
//! [`resume`] takes over when the guest comes back there.
//!
//! A [`Frame`] owns everything a call uses. Whoever drops it, be it a machine
//! that cancels a wait or a panic, ends the call without a trace.
mod plan;
pub(super) mod shape;

#[cfg(feature = "gpu")]
#[allow(unused_imports)]
pub(crate) use plan::bytes;
#[allow(unused_imports)]
pub(crate) use plan::{Count, Front, Parameter, Passed, Rule, Storage, private_data};

use super::lens::{Layout, Lens, NOWHERE, Windows};
use super::realm::Realm;
use super::{Call, Entry, Host, Interface, fault, handle, wide_handle};
use adv_abi::com::Header64;
use adv_abi::guest::ms_x64::{Callee, Class, Gpr, Outgoing};
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_abi::{Env, Outcome};
use adv_cpu::amd64::{Access, GuestAddressSpace, MemoryError, ScalarState};
use adv_cpu::backend::{GuestExt, MemFault, Prot, Reg};
use adv_machine::{Continuation, Ext, Resume};
use plan::Plan;
use shape::{Field, Shape};
use smallvec::SmallVec;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

/// What a method gets for a pointer it only compares with null, or for code its
/// caller cannot run. No process maps it.
const UNREACHABLE: u32 = 0x10;
/// Memory for frames, and what of it stays free below one for the handler.
const ARENA: u32 = 0x10_0000;
const HANDLER_STACK: u32 = 0x2_0000;
/// Longest name or string an argument refers to, with its terminator.
pub(super) const LONGEST_NAME: usize = 0x1_0000;
/// A call that asks [`transfer`] to go on with one [set aside](set_aside). Its
/// argument tells which.
const SET_ASIDE: u32 = u32::MAX;
/// A call whose full-width target and argument are in [`Bridge::guest`].
const GUEST_CALL: u32 = u32::MAX - 1;
/// The answer of every front that has no memory left.
const OUT_OF_MEMORY: u32 = 0x8007_000e;

/// The entry of a method its front's Win32 handler answers.
pub(super) fn lookup(module: &str, name: &str) -> Option<Entry> {
    plan::find(name)
        .is_some_and(|plan| plan.module == module)
        .then_some(run as Entry)
}

/// Every method [`lookup`] has an entry for.
#[cfg(test)]
pub(super) fn names() -> impl Iterator<Item = (&'static str, &'static str)> {
    plan::all().map(|(name, plan)| (plan.module, name))
}

/// Goes on with a handler, whose frame it runs on.
type Rest = Box<dyn FnOnce(&mut Env<'_>) -> Outcome>;

/// The bridge's memory and the calls it is in the middle of.
#[derive(Default)]
struct Bridge {
    /// Plans by thunk.
    plans: Vec<Option<&'static Plan>>,
    /// The lowest address of [`ARENA`], or zero before the first call.
    arena: u32,
    /// Guest calls in progress, in the order they started.
    pending: Vec<Pending>,
    /// The frame of a handler that asked for a guest call.
    calling: Option<Frame>,
    /// The caller's stack top while the handler has its address space.
    rsp: u64,
    guest: Option<GuestCall>,
    /// The arena from each of these up is in use, for as long as it has an owner.
    held: Vec<Weak<u32>>,
    /// Calls whose wait is over, until they are settled.
    aside: Vec<(u32, Frame, Rest)>,
    next_aside: u32,
    /// What stands in for the caller's address space while a [`Lens`] has it.
    spare: Option<CallerMemory>,
    /// The caller's address space meanwhile.
    caller: Option<CallerMemory>,
}

/// The address space of a call's process while its handler runs. Borrow it for
/// one access at a time: the handler's own accesses do so too.
pub type CallerMemory = Rc<RefCell<GuestAddressSpace>>;

/// The caller's address space, while a handler has the machine.
pub fn caller_memory(ext: &Ext) -> Option<CallerMemory> {
    ext.try_get::<Bridge>()?.caller.clone()
}

struct GuestCall {
    code: u64,
    argument: u64,
    rsp: u64,
}

/// Call a Windows function from a bridged handler. A record is passed by
/// address on the caller's stack and remains readable when the call returns.
pub fn call_guest(
    env: &mut Env<'_>,
    code: u64,
    argument: GuestArgument<'_>,
    then: impl FnOnce(&mut Env<'_>, u32, u64) -> Outcome + 'static,
) -> Outcome {
    let bridge = env.ext.get_mut::<Bridge>();
    let mut rsp = bridge.rsp;
    let argument = match argument {
        GuestArgument::Value(value) => value,
        GuestArgument::Record(words) => {
            let bytes = bytemuck::cast_slice(words);
            let Some(at) = rsp.checked_sub(bytes.len() as u64) else {
                return fault(MemoryError::AddressOverflow);
            };
            rsp = at & !15;
            let space = bridge.caller.as_ref().unwrap();
            if let Err(error) = space.borrow_mut().write(rsp, bytes) {
                return fault(error);
            }
            rsp
        }
    };
    bridge.guest = Some(GuestCall {
        code,
        argument,
        rsp,
    });
    Outcome::call(GUEST_CALL, [], move |env, result| {
        then(env, result.value(), argument)
    })
}

pub enum GuestArgument<'a> {
    Value(u64),
    Record(&'a [u64]),
}

impl Bridge {
    /// Take a frame's place in the arena from `low` up.
    fn hold(&mut self, low: u32) -> Rc<u32> {
        let held = Rc::new(low);
        self.held.push(Rc::downgrade(&held));
        held
    }
}

/// Interfaces the guest implements, as a front that calls them sees them.
///
/// Each proxy starts with the address of one shared vtable, whose methods are
/// addresses only [`transfer`] understands. A proxy lasts while a call uses it
/// and while the front holds references. The first stands for a null pointer and
/// has nothing to count.
#[derive(Default)]
pub(super) struct Proxies {
    base: u32,
    known: HashMap<u64, u32>,
    slots: Vec<Proxy>,
    free: Vec<u32>,
}

#[derive(Clone, Copy)]
struct Proxy {
    real: u64,
    /// Calls that use it, and references its front took.
    uses: u32,
}

impl Proxies {
    const SIZE: u32 = 0x1_0000;
    const VTABLE: u32 = 0x10;
    /// An enumeration callback.
    const CALLBACK: u32 = 0x20;
    /// Methods of `IUnknown`, by slot.
    const METHODS: u32 = 0x24;
    const FIRST: u32 = 0x40;
    const COUNT: usize = ((Self::SIZE - Self::FIRST) / 8) as usize;

    fn open(env: &mut Env<'_>) -> Result<Self, MemFault> {
        let base = env.sys.vm.alloc(env.cpu, Self::SIZE, Prot::RW)?;
        let mut proxies = Self {
            base,
            ..Self::default()
        };
        let written = (0..3)
            .map(|slot| (Self::VTABLE + 4 * slot, base + Self::METHODS + 4 * slot))
            .chain(
                (0..Self::COUNT as u32).map(|index| (Self::FIRST + 8 * index, base + Self::VTABLE)),
            )
            .try_for_each(|(at, word)| env.cpu.write_u32(base + at, word))
            // Handlers ask of a callback that it is code.
            .and_then(|()| env.cpu.protect(base, Self::SIZE, Prot::RX));
        if let Err(error) = written {
            let _ = env.sys.vm.free(env.cpu, base);
            return Err(error);
        }
        let null = proxies.retain(0);
        debug_assert_eq!(null, Some(base + Self::FIRST));
        Ok(proxies)
    }

    /// Use the proxy of the interface at `real`, unless too many are in use.
    fn retain(&mut self, real: u64) -> Option<u32> {
        if let Some(&index) = self.known.get(&real) {
            self.slots[index as usize].uses += 1;
            return Some(self.address(index));
        }
        let proxy = Proxy { real, uses: 1 };
        let index = match self.free.pop() {
            Some(index) => {
                self.slots[index as usize] = proxy;
                index
            }
            None if self.slots.len() < Self::COUNT => {
                self.slots.push(proxy);
                self.slots.len() as u32 - 1
            }
            None => return None,
        };
        self.known.insert(real, index);
        Some(self.address(index))
    }

    fn release(&mut self, proxy: u32) {
        let Some(index) = self.index(proxy) else {
            return;
        };
        let slot = &mut self.slots[index as usize];
        slot.uses = slot.uses.saturating_sub(1);
        if slot.uses == 0 && self.known.get(&slot.real) == Some(&index) {
            self.known.remove(&slot.real);
            self.free.push(index);
        }
    }

    fn address(&self, index: u32) -> u32 {
        self.base + Self::FIRST + 8 * index
    }

    fn index(&self, proxy: u32) -> Option<u32> {
        let offset = proxy.checked_sub(self.base + Self::FIRST)?;
        (offset % 8 == 0 && offset / 8 < self.slots.len() as u32).then_some(offset / 8)
    }

    /// The interface `proxy` stands for.
    pub fn real(&self, proxy: u32) -> Option<u64> {
        let slot = self.slots[self.index(proxy)? as usize];
        (slot.uses != 0).then_some(slot.real)
    }

    /// The `IUnknown` slot of a method address.
    fn slot(&self, target: u32) -> Option<u16> {
        let offset = target.checked_sub(self.base + Self::METHODS)?;
        (self.base != 0 && offset < 12 && offset % 4 == 0).then_some(offset as u16 / 4)
    }

    fn is_callback(&self, target: u32) -> bool {
        self.base != 0 && target == self.base + Self::CALLBACK
    }
}

/// A proxy a call uses.
struct Borrowed {
    proxies: Rc<RefCell<Proxies>>,
    proxy: u32,
}

impl Drop for Borrowed {
    fn drop(&mut self) {
        self.proxies.borrow_mut().release(self.proxy);
    }
}

/// One call's Win32 stack frame and all it uses.
struct Frame {
    plan: &'static Plan,
    realm: Rc<Realm>,
    thunk: u32,
    /// Where the handler finds its return address.
    esp: u32,
    windows: Windows,
    _proxies: SmallVec<[Borrowed; 1]>,
    /// Its place in the arena.
    held: Rc<u32>,
    callback: u64,
    context: u64,
}

/// A guest call and what follows it.
struct Pending {
    stack: Stack,
    /// RSP when the guest returns, and RSP at the method's entry.
    returned: u64,
    entered: u64,
    frame: Option<Frame>,
    thunk: u32,
    then: Continuation,
}

/// The stack a guest call runs on: a thread's or one of its fibers'.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stack {
    teb: u64,
    base: Option<u64>,
}

fn stack(host: &mut dyn Host) -> Stack {
    let invocation = host.invocation();
    let teb = invocation.state.gs_base;
    // NT_TIB.StackBase, which a fiber switch replaces.
    let base = teb.checked_add(8).map(GuestPtr64::<u64>::new);
    Stack {
        teb,
        base: base.and_then(|base| base.read(invocation.space).ok()),
    }
}

/// The machine while a handler runs on a frame. It gets back what it lent
/// however the handler ends.
struct Lending<'a> {
    host: &'a mut dyn Host,
    realm: &'a Realm,
    space: CallerMemory,
    esp: u32,
    /// The context whose stack bounds wait here.
    context: usize,
    bounds: (u32, u32),
    seeing: bool,
}

impl<'a> Lending<'a> {
    fn new(host: &'a mut dyn Host, realm: &'a Realm, esp: Option<u32>) -> Self {
        let rsp = host.invocation().state.regs[Gpr::Rsp as usize];
        let bridge = host.env().ext.get_or_default::<Bridge>();
        bridge.rsp = rsp;
        let arena = bridge.arena;
        let space = bridge.spare.take();
        let space = space.unwrap_or_else(|| Rc::new(RefCell::new(GuestAddressSpace::new(0))));
        bridge.caller = Some(space.clone());
        std::mem::swap(host.invocation().space, &mut *space.borrow_mut());
        let env = host.env();
        let saved = env.cpu.reg(Reg::Esp);
        let mut lending = Self {
            context: env.context as usize,
            host,
            realm,
            space,
            esp: saved,
            bounds: (arena, arena + ARENA),
            seeing: realm.seeing.replace(true),
        };
        match esp {
            Some(esp) => {
                lending.exchange();
                lending.host.env().cpu.set_reg(Reg::Esp, esp);
            }
            None => lending.context = usize::MAX,
        }
        lending
    }

    fn exchange(&mut self) {
        // A 64-bit thread need not have a context of the machine's own.
        if let Some(context) = self.host.env().sys.contexts.get_mut(self.context) {
            std::mem::swap(&mut context.stack_lo, &mut self.bounds.0);
            std::mem::swap(&mut context.stack_hi, &mut self.bounds.1);
        }
    }
}

impl Drop for Lending<'_> {
    fn drop(&mut self) {
        self.host.env().cpu.set_reg(Reg::Esp, self.esp);
        self.exchange();
        self.realm.seeing.set(self.seeing);
        std::mem::swap(self.host.invocation().space, &mut *self.space.borrow_mut());
        let bridge = self.host.env().ext.get_mut::<Bridge>();
        bridge.spare = bridge.caller.take();
    }
}

/// Run `body` as the Win32 function of `thunk` whose return address is at `esp`,
/// with the caller's memory in sight.
fn on_stack<T>(
    host: &mut dyn Host,
    (realm, windows): (&Realm, &Windows),
    (thunk, esp): (u32, Option<u32>),
    body: impl FnOnce(&mut Env<'_>) -> T,
) -> T {
    let mut lending = Lending::new(host, realm, esp);
    let Lending { host, space, .. } = &mut lending;
    let env = host.env();
    let mut lens = Lens {
        inner: env.cpu,
        space,
        windows,
        realm,
    };
    body(&mut Env {
        context: env.context,
        cpu: &mut lens,
        sys: env.sys,
        ext: env.ext,
        thunk,
    })
}

fn on_frame<T>(host: &mut dyn Host, frame: &Frame, body: impl FnOnce(&mut Env<'_>) -> T) -> T {
    let sight = (&*frame.realm, &frame.windows);
    on_stack(host, sight, (frame.thunk, Some(frame.esp)), body)
}

/// Run `body` with the storage in reach that the caller has mapped, if it has any,
/// for entries that may use some.
#[cfg(feature = "gpu")]
pub(crate) fn beside_storage<T>(call: &mut Call<'_>, body: impl FnOnce(&mut Env<'_>) -> T) -> T {
    if super::realm::is_lending(call.env().ext) {
        with_storage(call, body)
    } else {
        body(&mut call.env())
    }
}

/// Run `body` with the storage in reach that the caller has mapped, for entries
/// that map or unmap some, and with [`caller_memory`], for those that present.
pub(crate) fn with_storage<T>(call: &mut Call<'_>, body: impl FnOnce(&mut Env<'_>) -> T) -> T {
    let (realm, thunk) = {
        let env = call.env();
        (env.ext.get::<Rc<Realm>>().clone(), env.thunk)
    };
    let windows = Windows::new(realm.addresses.clone());
    on_stack(call.host, (&*realm, &windows), (thunk, None), body)
}

/// Answer the method of the current thunk with its Win32 handler. Entries of
/// their own use this for the cases only the handler knows.
#[allow(dead_code)]
pub(crate) fn answer(call: &mut Call<'_>) -> Outcome {
    run(call).unwrap_or_else(fault)
}

/// Why no handler ran.
enum Stop {
    Memory(MemoryError),
    /// The call was answered, with an HRESULT.
    Refused(u32),
}

impl From<MemoryError> for Stop {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

const EXHAUSTED: Stop = Stop::Refused(OUT_OF_MEMORY);

fn run(call: &mut Call<'_>) -> Result<Outcome, MemoryError> {
    abandon(call.host);
    let plan = plan(&mut call.env());
    let frame = match Building::new(call, plan).and_then(Building::frame) {
        Ok(frame) => frame,
        Err(Stop::Memory(error)) => return Err(error),
        Err(Stop::Refused(code)) => return Ok(Outcome::Return(code)),
    };
    let outcome = on_frame(call.host, &frame, |env| {
        if let Some(before) = plan.storage.before {
            before(env);
        }
        let handler = env.sys.thunks.get(env.thunk).f.handler;
        handler(env)
    });
    Ok(conclude(call.host, frame, outcome))
}

fn plan(env: &mut Env<'_>) -> &'static Plan {
    let thunk = env.thunk as usize;
    let bridge = env.ext.get_or_default::<Bridge>();
    if let Some(Some(plan)) = bridge.plans.get(thunk) {
        return plan;
    }
    let thunk_name = &env.sys.thunks.get(env.thunk).name;
    let plan = plan::find(thunk_name).expect("a bridged method is run by its own thunk");
    let plans = &mut env.ext.get_mut::<Bridge>().plans;
    plans.resize(plans.len().max(thunk + 1), None);
    plans[thunk] = Some(plan);
    plan
}

/// Forget the guest calls a new call shows were left without returning.
fn abandon(host: &mut dyn Host) {
    let waiting = |env: &Env<'_>| {
        let bridge = env.ext.try_get::<Bridge>();
        bridge.is_some_and(|bridge| !bridge.pending.is_empty())
    };
    if !waiting(&host.env()) {
        return;
    }
    let stack = stack(host);
    let rsp = host.invocation().state.regs[Gpr::Rsp as usize];
    let pending = &mut host.env().ext.get_mut::<Bridge>().pending;
    // The callee's frame lies below its return address.
    pending.retain(|call| call.stack != stack || call.returned > rsp);
}

/// Forget the guest calls in progress on the thread whose TEB is at `teb`.
pub(super) fn end_thread(ext: &mut Ext, teb: u64) {
    if let Some(bridge) = ext.try_get_mut::<Bridge>() {
        bridge.pending.retain(|call| call.stack.teb != teb);
    }
}

/// Reserve what every call needs, all of it or none.
fn open(env: &mut Env<'_>, realm: &Realm) -> Result<(), MemFault> {
    let arena = env.sys.vm.alloc(env.cpu, ARENA, Prot::RW)?;
    match Proxies::open(env) {
        Ok(proxies) => *realm.proxies.borrow_mut() = proxies,
        Err(error) => {
            let _ = env.sys.vm.free(env.cpu, arena);
            return Err(error);
        }
    }
    env.ext.get_or_default::<Bridge>().arena = arena;
    Ok(())
}

/// A frame being laid out.
struct Building<'a, 'b> {
    call: &'a mut Call<'b>,
    plan: &'static Plan,
    realm: Rc<Realm>,
    raw: SmallVec<[u64; 10]>,
    words: SmallVec<[u32; 12]>,
    /// The arena from here up belongs to other calls.
    low: u32,
    windows: Windows,
    proxies: SmallVec<[Borrowed; 1]>,
    callback: u64,
    context: u64,
    /// Whether private data the caller asks for is an interface.
    stores_interface: bool,
}

impl<'a, 'b> Building<'a, 'b> {
    fn new(call: &'a mut Call<'b>, plan: &'static Plan) -> Result<Self, Stop> {
        let raw: SmallVec<[u64; 10]> = {
            let invocation = call.host.invocation();
            let mut arguments = invocation.arguments(Callee::Method, Some(Class::Integer));
            let parameters = plan.parameters.iter();
            parameters
                .map(|parameter| match parameter {
                    Parameter::Float => arguments.next::<f32>().map(|v| v.to_bits().into()),
                    Parameter::Word(mask) => arguments.next::<u32>().map(|v| (v & mask).into()),
                    Parameter::PrivateSize => arguments.next::<u32>().map(u64::from),
                    _ => arguments.next::<u64>(),
                })
                .collect::<Result<_, MemoryError>>()?
        };
        let env = &mut call.env();
        let realm = env.ext.get::<Rc<Realm>>().clone();
        if let Some(refusal) = plan.refusal {
            let receiver = Interface::from(GuestPtr64::new(raw[0])).0;
            if !realm.receives(env, receiver) {
                return Err(Stop::Refused(refusal));
            }
        }
        if env.ext.get::<Bridge>().arena == 0 {
            open(env, &realm).map_err(|_| EXHAUSTED)?;
        }
        let bridge = env.ext.get_mut::<Bridge>();
        bridge.held.retain(|held| held.strong_count() != 0);
        let held = bridge.held.iter().filter_map(|held| held.upgrade());
        let low = held.map(|low| *low).min();
        Ok(Self {
            low: low.unwrap_or(bridge.arena + ARENA),
            call,
            plan,
            raw,
            // The return address, which no handler reads.
            words: SmallVec::from_slice(&[0]),
            windows: Windows::new(realm.addresses.clone()),
            realm,
            proxies: SmallVec::new(),
            callback: 0,
            context: 0,
            stores_interface: false,
        })
    }

    fn frame(mut self) -> Result<Frame, Stop> {
        let parameters = &self.plan.parameters;
        self.stores_interface = parameters
            .iter()
            .any(|parameter| matches!(parameter, Parameter::StoredData))
            && self.finds_interface()?;
        for (index, parameter) in parameters.iter().enumerate() {
            let word = self.word(index, *parameter)?;
            self.words.push(word);
        }
        let words = std::mem::take(&mut self.words);
        let esp = self.place(&words)?;
        let env = self.call.env();
        Ok(Frame {
            plan: self.plan,
            thunk: env.thunk,
            esp,
            windows: self.windows,
            _proxies: self.proxies,
            held: env.ext.get_mut::<Bridge>().hold(esp),
            callback: self.callback,
            context: self.context,
            realm: self.realm,
        })
    }

    /// The last word of argument `index`, after any before it.
    fn word(&mut self, index: usize, parameter: Parameter) -> Result<u32, Stop> {
        let value = self.raw[index];
        Ok(match parameter {
            Parameter::Word(_) | Parameter::Float => value as u32,
            Parameter::Opaque if value == 0 => 0,
            Parameter::Opaque => UNREACHABLE,
            Parameter::Selector if value <= 2 => value as u32,
            Parameter::Selector => self.array(value, Shape::Bytes(16), Some(1))?,
            Parameter::Wide => {
                self.words.push(value as u32);
                (value >> 32) as u32
            }
            Parameter::Size => shape::size(value),
            Parameter::Handle => handle(Handle64(value)),
            Parameter::Interface => Interface::from(GuestPtr64::new(value)).0,
            Parameter::Storage => self.realm.narrow(value),
            Parameter::Known(narrow) => narrow,
            Parameter::Foreign if value == 0 => 0,
            Parameter::Foreign | Parameter::ForeignOrNull => self.proxy(value)?,
            Parameter::Block(shape, count) => self.block(index, shape, count)?,
            Parameter::Depends(parameter) => {
                let parameter = parameter(self.call, &self.raw);
                self.word(index, parameter)?
            }
            Parameter::Context => {
                self.context = value;
                value as u32
            }
            Parameter::Callback(_) => self.callback(value),
            Parameter::PrivateValue if self.sets_interface() => match value {
                0 => 0,
                interface => self.proxy(interface)?,
            },
            Parameter::PrivateValue => {
                let bytes = Count::Argument(index as u8 + 1);
                self.block(index, Shape::Bytes(1), bytes)?
            }
            // An interface is stored as its address, of either size.
            Parameter::PrivateSize if self.sets_interface() => match value as u32 {
                8 => 4,
                4 => 8,
                size => size,
            },
            Parameter::PrivateSize => value as u32,
            Parameter::StoredSize if self.stores_interface => {
                self.array(value, Shape::Record(&[Field::Stored]), Some(1))?
            }
            Parameter::StoredSize => self.array(value, Shape::Bytes(4), Some(1))?,
            Parameter::StoredData if self.stores_interface => {
                self.array(value, Shape::Record(&[Field::Foreign]), Some(1))?
            }
            Parameter::StoredData => {
                let bytes = self.stored_size().map_or(0, u64::from);
                self.array(value, Shape::Bytes(1), Some(bytes))?
            }
            Parameter::Initial(length) => self.initial_data(value, length)?,
        })
    }

    /// Put `words` on the handler's stack, which needs its room below them.
    fn place(&mut self, words: &[u32]) -> Result<u32, Stop> {
        let bytes: &[u8] = bytemuck::cast_slice(words);
        let env = &mut self.call.env();
        let floor = env.ext.get::<Bridge>().arena + HANDLER_STACK;
        let esp = self.low.checked_sub(bytes.len() as u32);
        let esp = esp.map(|esp| esp & !15).filter(|&esp| esp >= floor);
        let esp = esp.ok_or(EXHAUSTED)?;
        env.cpu.write(esp, bytes).map_err(|_| EXHAUSTED)?;
        Ok(esp)
    }

    fn proxy(&mut self, interface: u64) -> Result<u32, Stop> {
        let proxies = self.realm.proxies.clone();
        let proxy = proxies.borrow_mut().retain(interface).ok_or(EXHAUSTED)?;
        self.proxies.push(Borrowed { proxies, proxy });
        Ok(proxy)
    }

    /// The window on what argument `index` points to.
    fn block(&mut self, index: usize, shape: Shape, count: Count) -> Result<u32, Stop> {
        let at = self.raw[index];
        if at == 0 {
            return Ok(0);
        }
        let count = count.resolve(self.call, &self.raw);
        self.array(at, shape, count)
    }

    fn array(&mut self, at: u64, shape: Shape, count: Option<u64>) -> Result<u32, Stop> {
        if at == 0 {
            return Ok(0);
        }
        let (narrow, layout) = match shape {
            Shape::Bytes(size) => (size, Layout::Bytes),
            Shape::Record(fields) => (shape::sizes(fields).0, Layout::records(fields, false)),
            Shape::Sized(versions) => {
                // An unknown size stays one, whatever is read of the rest.
                let size = self.call.read(GuestPtr64::<u32>::new(at));
                let mut known = versions.iter();
                let known = known.find(|fields| size == Ok(shape::sizes(fields).1));
                let fields = known.unwrap_or(&versions[0]);
                (shape::sizes(fields).0, Layout::records(fields, true))
            }
        };
        let bytes = count.and_then(|count| count.checked_mul(narrow.into()));
        Ok(bytes.map_or(NOWHERE, |bytes| self.windows.open(at, bytes, layout)))
    }

    /// `D3D10_SUBRESOURCE_DATA` for as many subresources as `length` knows.
    fn initial_data(&mut self, at: u64, length: plan::InitialData) -> Result<u32, Stop> {
        if at == 0 {
            return Ok(0);
        }
        let mut narrow = Vec::new();
        for index in 0u32.. {
            let entry = GuestPtr64::<[u32; 4]>::new(at.wrapping_add(16 * u64::from(index)));
            // The count is known before the first entry is read.
            if length(self.call, &self.raw, index, None).is_none() {
                break;
            }
            let Ok([low, high, row, slice]) = self.call.read(entry) else {
                // The handler finds the entries that far, then no more.
                break;
            };
            let size = length(self.call, &self.raw, index, Some((row, slice))).flatten();
            let data = u64::from(high) << 32 | u64::from(low);
            let data = self.array(data, Shape::Bytes(1), size.map(u64::from))?;
            narrow.extend([data, row, slice].map(u32::to_le_bytes).as_flattened());
        }
        if narrow.is_empty() {
            return self.array(at, Shape::Bytes(1), None);
        }
        self.windows.keep(narrow).ok_or(EXHAUSTED)
    }

    /// An address the handler accepts as code if the caller's is.
    fn callback(&mut self, code: u64) -> u32 {
        self.callback = code;
        if code == 0 {
            return 0;
        }
        let space = self.call.host.invocation().space;
        if space.check(code, 1, Access::Execute).is_err() {
            return UNREACHABLE;
        }
        self.realm.proxies.borrow().base + Proxies::CALLBACK
    }

    /// Whether the flags after a value to store say it is an interface.
    fn sets_interface(&self) -> bool {
        let size = self
            .plan
            .parameters
            .iter()
            .position(|parameter| matches!(parameter, Parameter::PrivateSize));
        size.is_some_and(|size| self.raw[size + 1] & 1 != 0)
    }

    /// The bytes a caller has room for, or `None` out of its reach.
    fn stored_size(&mut self) -> Option<u32> {
        let parameters = self.plan.parameters.iter();
        let mut size = parameters.zip(&self.raw);
        let (_, &at) = size.find(|(parameter, _)| matches!(parameter, Parameter::StoredSize))?;
        self.call.read(GuestPtr64::new(at)).ok()
    }

    /// Ask the handler for the private data into memory of the bridge's own. It
    /// asks for a reference only where it hands out an interface.
    fn finds_interface(&mut self) -> Result<bool, Stop> {
        let mut words = SmallVec::<[u32; 5]>::from_slice(&[0]);
        for index in 0..self.plan.parameters.len() {
            let value = self.raw[index];
            let word = match self.plan.parameters[index] {
                Parameter::Interface => Interface::from(GuestPtr64::new(value)).0,
                Parameter::StoredSize => {
                    let room = 4u32.to_le_bytes().to_vec();
                    self.windows.keep(room).ok_or(EXHAUSTED)?
                }
                Parameter::StoredData => self.windows.keep(vec![0; 4]).ok_or(EXHAUSTED)?,
                _ => self.array(value, Shape::Bytes(16), Some(1))?,
            };
            words.push(word);
        }
        let esp = self.place(&words)?;
        let thunk = self.call.env().thunk;
        let sight = (&*self.realm, &self.windows);
        // The reference is never taken: dropping the outcome ends the call.
        let outcome = on_stack(self.call.host, sight, (thunk, Some(esp)), |env| {
            let handler = env.sys.thunks.get(env.thunk).f.handler;
            handler(env)
        });
        Ok(match outcome {
            Outcome::Call { target, .. } => self.realm.proxies.borrow().slot(target) == Some(1),
            _ => false,
        })
    }
}

/// Finish `frame`'s call with what its handler answered, or set it aside until
/// it has an answer.
fn conclude(host: &mut dyn Host, frame: Frame, outcome: Outcome) -> Outcome {
    let after = frame.plan.storage.after;
    match outcome {
        Outcome::Return(value) if let Some(after) = after => {
            Outcome::Return(on_frame(host, &frame, |env| after(env, value)))
        }
        Outcome::Call { .. } => {
            host.env().ext.get_mut::<Bridge>().calling = Some(frame);
            outcome
        }
        Outcome::Defer { then } => Outcome::defer(move |env| set_aside(env, frame, then)),
        Outcome::HostRequest { then } => {
            Outcome::host_request(move |env| set_aside(env, frame, then))
        }
        Outcome::Block {
            wait,
            then,
            allow_time_skip,
        } => Outcome::Block {
            wait,
            then: waiting(frame, then),
            allow_time_skip,
        },
        Outcome::Return(value) if frame.plan.returns_handle => {
            Outcome::Return64(wide_handle(value).0)
        }
        outcome => outcome,
    }
}

/// Go on with a handler once the machine answers what it waits for.
fn waiting(frame: Frame, then: Continuation) -> Continuation {
    Box::new(move |env, resume| set_aside(env, frame, Box::new(move |env| then(env, resume))))
}

/// Leave a handler for [`settle`](super::settle) to go on with. A continuation
/// has the environment alone, and the handler needs its caller's memory too.
fn set_aside(env: &mut Env<'_>, frame: Frame, rest: Rest) -> Outcome {
    let bridge = env.ext.get_mut::<Bridge>();
    let index = bridge.next_aside;
    bridge.next_aside = index.wrapping_add(1);
    bridge.aside.push((index, frame, rest));
    Outcome::call(SET_ASIDE, [index], |_, _| {
        Outcome::Fail("a Win64 call that waited was not settled".into())
    })
}

/// What became of an outcome that asked for a guest call.
pub(super) enum Transfer {
    /// The guest runs next.
    Entered,
    /// The call has another outcome to settle.
    Answered(Outcome),
    /// The machine's to carry out.
    Declined(Outcome),
}

/// Start the guest call `outcome` asks for, if its target is the bridge's.
pub(super) fn transfer(host: &mut dyn Host, outcome: Outcome) -> Result<Transfer, MemoryError> {
    let Outcome::Call {
        target,
        args,
        then,
        stack: scratch,
        unwindable,
    } = outcome
    else {
        return Ok(Transfer::Declined(outcome));
    };
    let (realm, thunk, frame) = {
        let env = host.env();
        let realm = env.ext.try_get::<Rc<Realm>>().cloned();
        let (Some(realm), Some(bridge)) = (realm, env.ext.try_get_mut::<Bridge>()) else {
            return Ok(Transfer::Declined(Outcome::Call {
                target,
                args,
                then,
                stack: scratch,
                unwindable,
            }));
        };
        if target == SET_ASIDE {
            let index = bridge
                .aside
                .iter()
                .position(|(index, ..)| [*index] == args[..]);
            if let Some(index) = index {
                let (_, frame, rest) = bridge.aside.remove(index);
                let outcome = on_frame(host, &frame, rest);
                return Ok(Transfer::Answered(conclude(host, frame, outcome)));
            }
        }
        let frame = bridge.calling.take();
        (
            realm,
            frame.as_ref().map_or(env.thunk, |frame| frame.thunk),
            frame,
        )
    };
    let entered = host.invocation().state.regs[Gpr::Rsp as usize];
    let mut arguments = Outgoing::new(false);
    let mut rsp = entered;
    let (slot, interface, is_callback) = {
        let proxies = realm.proxies.borrow();
        let interface = args.first().and_then(|&proxy| proxies.real(proxy));
        (proxies.slot(target), interface, proxies.is_callback(target))
    };
    let code = match (slot, interface, &frame) {
        _ if target == GUEST_CALL => {
            let call = host.env().ext.get_mut::<Bridge>().guest.take().unwrap();
            rsp = call.rsp;
            arguments.push(call.argument);
            call.code
        }
        (Some(_), Some(0), _) => {
            // Nothing counts the references of a null pointer.
            let outcome = proceed(host, frame, then, 1);
            return Ok(Transfer::Answered(outcome));
        }
        (Some(slot), Some(interface), _) => {
            arguments.push(interface);
            let space = host.invocation().space;
            let code = GuestPtr64::<Header64>::new(interface).method(space, slot)?;
            let mut proxies = realm.proxies.borrow_mut();
            let mut parameters = frame.iter().flat_map(|frame| &frame.plan.parameters);
            // A reference handed to the caller is not the front's to release.
            let given = parameters.any(|parameter| matches!(parameter, Parameter::StoredData));
            match slot {
                1 if !given => drop(proxies.retain(interface)),
                2 => proxies.release(args[0]),
                _ => (),
            }
            code
        }
        (_, _, Some(frame)) if is_callback => {
            for (&passed, value) in frame.plan.passed().iter().zip(args) {
                let value = pass(host, frame, passed, value, &mut rsp)?;
                arguments.push(value);
            }
            frame.callback
        }
        _ => {
            // Code of the machine's own, after which the handler goes on.
            let then = match frame {
                Some(frame) => waiting(frame, then),
                None => then,
            };
            return Ok(Transfer::Declined(Outcome::Call {
                target,
                args,
                then,
                stack: scratch,
                unwindable,
            }));
        }
    };
    realm.publish(host)?;
    let stack = stack(host);
    let invocation = host.invocation();
    let method = invocation.state.rip;
    invocation.state.regs[Gpr::Rsp as usize] = rsp;
    let start = arguments.enter(invocation.state, invocation.space, code, method);
    if let Err(error) = start {
        invocation.state.regs[Gpr::Rsp as usize] = entered;
        return Err(error);
    }
    let returned = invocation.state.regs[Gpr::Rsp as usize] + 8;
    let bridge = host.env().ext.get_mut::<Bridge>();
    // What the callee is passed on the handler's stack stays there.
    let frame = frame.map(|frame| match scratch {
        Some(scratch) if scratch < *frame.held => Frame {
            held: bridge.hold(scratch & !15),
            ..frame
        },
        _ => frame,
    });
    bridge.pending.push(Pending {
        stack,
        returned,
        entered,
        frame,
        thunk,
        then,
    });
    Ok(Transfer::Entered)
}

/// The caller's form of one argument of a callback. What it points to goes on
/// the guest stack below `rsp`.
fn pass(
    host: &mut dyn Host,
    frame: &Frame,
    passed: Passed,
    value: u32,
    rsp: &mut u64,
) -> Result<u64, MemoryError> {
    let unreadable = |_| MemoryError::Unmapped(value.into());
    let bytes = match passed {
        Passed::Interface => return Ok(value.into()),
        Passed::Handle => return Ok(wide_handle(value).0),
        Passed::Context => return Ok(frame.context),
        _ if value == 0 => return Ok(0),
        Passed::Guid => {
            let mut guid = vec![0; 16];
            let read = on_frame(host, frame, |env| env.cpu.read(value, &mut guid));
            read.map_err(unreadable)?;
            guid
        }
        Passed::Text | Passed::WideText => {
            let unit = if matches!(passed, Passed::Text) { 1 } else { 2 };
            let text = on_frame(host, frame, |env| {
                let mut text = Vec::new();
                loop {
                    let mut letter = [0; 2];
                    let at = value.wrapping_add(text.len() as u32);
                    env.cpu.read(at, &mut letter[..unit])?;
                    text.extend_from_slice(&letter[..unit]);
                    if letter == [0; 2] || text.len() >= LONGEST_NAME {
                        break Ok(text);
                    }
                }
            });
            text.map_err(unreadable)?
        }
        Passed::SurfaceDescription => {
            let versions = shape::SURFACE_DESCRIPTIONS.iter();
            let mut sizes = versions.map(|fields| (fields, shape::sizes(fields)));
            let (known, description) = on_frame(host, frame, |env| {
                let size = env.cpu.read_u32(value).map_err(unreadable)?;
                let known = sizes.find(|(_, (narrow, _))| *narrow == size);
                let known = known.ok_or(MemoryError::AddressOverflow)?;
                let mut description = vec![0; known.1.0 as usize];
                env.cpu.read(value, &mut description).map_err(unreadable)?;
                Ok((known, description))
            })?;
            let (fields, (_, wide)) = known;
            let pointer = |narrow| frame.realm.wide(narrow);
            let mut record = shape::record(fields, &description, &pointer);
            record[..4].copy_from_slice(&wide.to_le_bytes());
            record
        }
    };
    let below = rsp.checked_sub(bytes.len() as u64);
    let at = below.ok_or(MemoryError::AddressOverflow)? & !15;
    host.invocation().space.write(at, &bytes)?;
    *rsp = at;
    Ok(at)
}

/// Continue a call after the guest it asked for answered `value`.
fn proceed(host: &mut dyn Host, frame: Option<Frame>, then: Continuation, value: u32) -> Outcome {
    let Some(frame) = frame else {
        return with_storage(&mut Call { host }, |env| then(env, Resume::Returned(value)));
    };
    let outcome = on_frame(host, &frame, |env| then(env, Resume::Returned(value)));
    conclude(host, frame, outcome)
}

/// Whether `state` can be where a guest call returned. A call's first instruction
/// finds RSP eight bytes past a multiple of 16 and a return finds it on one, so
/// most calls are known not to be returns.
pub(super) fn may_return(state: &ScalarState) -> bool {
    state.regs[Gpr::Rsp as usize].is_multiple_of(16)
}

/// Continue the call whose guest call returned here, if one did, and tell its
/// thunk.
pub(super) fn resume(host: &mut dyn Host) -> Option<(u32, Outcome)> {
    let state = host.invocation().state;
    let rsp = state.regs[Gpr::Rsp as usize];
    if !may_return(state) || host.env().ext.try_get::<Bridge>()?.pending.is_empty() {
        return None;
    }
    let stack = stack(host);
    let call = {
        let pending = &mut host.env().ext.get_mut::<Bridge>().pending;
        let waits = |call: &Pending| call.stack == stack && call.returned == rsp;
        let index = pending.iter().rposition(waits)?;
        pending.remove(index)
    };
    let regs = &mut host.invocation().state.regs;
    regs[Gpr::Rsp as usize] = call.entered;
    let value = regs[Gpr::Rax as usize] as u32;
    let thunk = call.thunk;
    let host = &mut super::realm::Through { host, thunk };
    Some((thunk, proceed(host, call.frame, call.then, value)))
}

#[cfg(test)]
mod tests;
