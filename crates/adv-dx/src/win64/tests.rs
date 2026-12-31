//! A 64-bit caller of the entries, with its stack and data above 4 GiB.
use super::*;
use adv_abi::Registry;
use adv_abi::guest::ms_x64::Gpr;
use adv_cpu::JitCpu;
use adv_cpu::amd64::{Access, GuestAddressSpace, Permissions, ScalarState};
use adv_cpu::backend::{GuestExt, Prot};
#[cfg(feature = "gpu")]
use adv_cpu::body::Stop;
use adv_machine::Machine;

const PAGE: u64 = 0x1000;
/// Four writable pages, then nothing.
pub(crate) const DATA: u64 = 0x1_4000_0000;
pub(crate) const UNMAPPED: u64 = DATA + 4 * PAGE;
/// The first method the process called, through which it reaches the others.
const ENTRY: u64 = 0x7ff6_6000_0000;
/// An executable page for the callbacks a call is given.
pub(crate) const CALLBACK: u64 = 0x7ff6_7000_0000;
const CALLER: u64 = 0x7ff6_1000_0123;
const STACK: u64 = 0x2_0000_0000;
const RSP: u64 = STACK + 0xf08;

/// An argument as a compiler passes it, with whatever else is in its slot.
#[derive(Clone, Copy)]
pub(crate) enum Arg {
    Wide(u64),
    Word(u32),
    Float(f32),
}
impl From<u64> for Arg {
    fn from(value: u64) -> Self {
        Self::Wide(value)
    }
}
impl From<u32> for Arg {
    fn from(value: u32) -> Self {
        Self::Word(value)
    }
}
impl From<i32> for Arg {
    fn from(value: i32) -> Self {
        Self::Word(value as u32)
    }
}
impl From<f32> for Arg {
    fn from(value: f32) -> Self {
        Self::Float(value)
    }
}
impl Arg {
    /// Callers leave the high half of a 32-bit slot undefined.
    fn bits(self) -> u64 {
        const JUNK: u64 = 0xdead_beef << 32;
        match self {
            Self::Wide(value) => value,
            Self::Word(value) => JUNK | u64::from(value),
            Self::Float(value) => JUNK | u64::from(value.to_bits()),
        }
    }
}

macro_rules! args {
    ($($value:expr),* $(,)?) => {
        (&[$($crate::win64::tests::Arg::from($value)),*] as &[$crate::win64::tests::Arg])
    };
}
pub(crate) use args;

pub(crate) struct Guest {
    pub m: Machine<JitCpu>,
    pub state: ScalarState,
    pub space: GuestAddressSpace,
    thunk: u32,
    /// RSP at a call's first instruction.
    rsp: u64,
    /// The call in progress and its arguments.
    calling: Option<(Entry, Vec<Arg>)>,
    /// How often the call in progress asked for its registers and memory.
    lent: usize,
    /// A method the machine has code of its own for, and where that is.
    pub direct: Option<(&'static str, u64)>,
}

impl Host for Guest {
    fn invocation(&mut self) -> Invocation<'_> {
        self.lent += 1;
        Invocation {
            state: &mut self.state,
            space: &mut self.space,
        }
    }
    fn env(&mut self) -> Env<'_> {
        Env {
            context: self.m.sys.current,
            cpu: &mut self.m.cpu,
            sys: &mut self.m.sys,
            ext: &mut self.m.ext,
            thunk: self.thunk,
        }
    }
    fn method(&mut self, _: &str, name: &str) -> Option<u64> {
        let (direct, code) = self.direct?;
        (direct == name).then_some(code)
    }
}

/// The address space of a process whose machine runs without it.
struct Suspended(Option<GuestAddressSpace>);

/// What a method reached through a stub never runs.
const WRONG: Entry = |_| panic!("the stub does not name its method");

impl Guest {
    /// A process on `m`, or the one it was [suspended](Self::suspend) from.
    pub fn new(mut m: Machine<JitCpu>) -> Self {
        let suspended = m.ext.try_get_mut::<Suspended>();
        let space = suspended.and_then(|suspended| suspended.0.take());
        let mut guest = Self {
            m,
            state: ScalarState::new(ENTRY),
            space: space.unwrap_or_else(Self::space),
            thunk: 0,
            rsp: RSP,
            calling: None,
            lent: 0,
            direct: None,
        };
        realm::enter(&mut guest).unwrap();
        realm::publish(&mut guest).unwrap();
        guest
    }

    /// The machine by itself, for tests that look at its side.
    #[cfg(feature = "gpu")]
    pub fn suspend(mut self) -> Machine<JitCpu> {
        self.m.ext.insert(Suspended(Some(self.space)));
        self.m
    }

    fn space() -> GuestAddressSpace {
        let mut space = GuestAddressSpace::new(8192);
        for (at, pages) in [(DATA, 4), (STACK, 1)] {
            space.map_zeroed(at, pages * PAGE, WRITABLE).unwrap();
        }
        let code = Permissions {
            read: true,
            write: false,
            execute: true,
        };
        space.map_zeroed(CALLBACK, PAGE, code).unwrap();
        space
    }

    /// An interface whose methods are `names`, in vtable order.
    pub fn object(&mut self, module: &str, names: &[&str]) -> u64 {
        let env = &mut self.env();
        let key = interfaces(env.ext).unwrap().alloc().unwrap();
        let table = env.sys.vm.alloc(env.cpu, 0x1000, Prot::RW).unwrap();
        for (slot, name) in names.iter().enumerate() {
            let method = env.sys.thunks.publish(env.cpu, module, name).unwrap();
            env.cpu.write_u32(table + 4 * slot as u32, method).unwrap();
        }
        env.cpu.write_u32(key, table).unwrap();
        realm::publish(self).unwrap();
        key.into()
    }

    pub fn put<T: Pod>(&mut self, at: u64, value: T) {
        GuestPtr64::new(at).write(&mut self.space, value).unwrap();
    }
    pub fn get<T: Pod>(&self, at: u64) -> T {
        GuestPtr64::new(at).read(&self.space).unwrap()
    }

    /// The address of `value` on a page the caller can only read.
    pub fn read_only<T: Pod>(&mut self, value: T) -> u64 {
        const AT: u64 = 0x1_7000_0000;
        if self.space.map_zeroed(AT, PAGE, WRITABLE).is_err() {
            self.space.protect(AT, PAGE, WRITABLE).unwrap();
        }
        self.put(AT, value);
        let readable = Permissions {
            write: false,
            ..WRITABLE
        };
        self.space.protect(AT, PAGE, readable).unwrap();
        AT
    }

    /// What `calls` do while the process has no memory left to map.
    pub fn starved<R>(&mut self, calls: impl FnOnce(&mut Self) -> R) -> R {
        const AT: u64 = 0x3_0000_0000;
        let mut end = AT;
        for size in (0..14).rev().map(|shift| PAGE << shift) {
            while self.space.map_zeroed(end, size, WRITABLE).is_ok() {
                end += size;
            }
        }
        let result = calls(self);
        self.space.unmap(AT, end - AT).unwrap();
        result
    }

    /// What an entry does by itself, whatever call it is of.
    #[cfg(feature = "gpu")]
    pub fn on_call<R>(&mut self, body: impl FnOnce(&mut Call<'_>) -> R) -> R {
        body(&mut Call { host: self })
    }

    /// Judge the header, table and `IUnknown` methods of an interface by what
    /// guest code finds in its own memory, and tell its references.
    pub fn check_interface(&mut self, this: u64) -> u32 {
        assert!(this != 0 && this.is_multiple_of(8), "{this:#x}");
        let header = self.get::<Header64>(this);
        assert!(header.counter.is_null(), "the host counts references");
        // The addresses there fill their eight bytes.
        let table = header.vtable.addr();
        assert!(table >> 32 != 0 && table.is_multiple_of(8), "{table:#x}");
        let methods = self.get::<[u64; 3]>(table);
        for (index, method) in methods.into_iter().enumerate() {
            let is_code = self.space.check(method, 1, Access::Execute).is_ok();
            assert!(is_code, "slot {index}: {method:#x}");
            assert!(!methods[..index].contains(&method), "slot {index}");
        }
        let more = self.method(this, 1, &[]);
        let count = self.method(this, 2, &[]);
        assert_eq!(count + 1, more, "{this:#x}");
        count
    }

    /// The words at `at`, which a method mapped.
    #[cfg(feature = "gpu")]
    pub fn words(&self, at: u64, count: u32) -> Vec<u32> {
        let mut words = vec![0; count as usize];
        let bytes = bytemuck::cast_slice_mut(&mut words);
        self.space.read(at, bytes).unwrap();
        words
    }

    /// Stand at the first instruction of a callee given `arguments`.
    fn enter(&mut self, arguments: &[Arg]) {
        // Registers no argument uses, and the wrong ones for those that do.
        for (index, register) in self.state.regs.iter_mut().enumerate() {
            *register = 0x5555_0000_0000_0000 | index as u64;
        }
        self.state.xmm = [[0x77; 16]; 16];
        self.state.rip = ENTRY;
        self.state.regs[Gpr::Rsp as usize] = self.rsp;
        self.put(self.rsp, CALLER);
        let registers = [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9];
        for (index, &argument) in arguments.iter().enumerate() {
            let bits = argument.bits();
            match (registers.get(index), argument) {
                (Some(_), Arg::Float(_)) => {
                    self.state.xmm[index][..8].copy_from_slice(&bits.to_le_bytes())
                }
                (Some(&register), _) => self.state.regs[register as usize] = bits,
                (None, _) => self.put(self.rsp + 8 + 8 * index as u64, bits),
            }
        }
    }

    /// The returned RAX, once the return is known to follow the convention.
    fn returned(&self, before: &ScalarState) -> u64 {
        assert_eq!(self.state.rip, CALLER);
        let mut kept = self.state.regs;
        kept[Gpr::Rax as usize] = before.regs[Gpr::Rax as usize];
        kept[Gpr::Rsp as usize] -= 8;
        // Nothing the convention preserves, which a stub uses.
        kept[Gpr::R11 as usize] = before.regs[Gpr::R11 as usize];
        assert_eq!(kept, before.regs);
        assert_eq!(self.state.xmm, before.xmm);
        self.state.regs[Gpr::Rax as usize]
    }

    pub fn outcome(&mut self, module: &str, name: &str, arguments: &[Arg]) -> Option<Outcome> {
        let entry = lookup(module, name).unwrap_or_else(|| panic!("no entry for {name}"));
        // Diagnostics name the method by its thunk, where the fixture has one.
        let known = self.m.sys.thunks.resolver().host_fn(module, name).is_some();
        self.thunk = if known {
            self.m
                .sys
                .thunks
                .publish(&mut self.m.cpu, module, name)
                .unwrap();
            self.m.sys.thunks.published_index(module, name).unwrap()
        } else {
            0
        };
        // Of the objects a test made without a call.
        realm::publish(self).unwrap();
        self.enter(arguments);
        self.calling = Some((entry, arguments.to_vec()));
        dispatch(entry, self)
    }

    /// Where the call in progress entered guest code, and the integers in the
    /// first five argument slots there.
    pub fn entered_code(&mut self) -> (u64, [u64; 5]) {
        let regs = &self.state.regs;
        let rsp = regs[Gpr::Rsp as usize];
        let answer = regs[Gpr::Rax as usize];
        assert_eq!(rsp % 16, 8, "a misaligned call, or the answer {answer:#x}");
        assert_eq!(self.get::<u64>(rsp), ENTRY, "returns to the method");
        let [a, b, c, d] = [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9].map(|r| regs[r as usize]);
        (self.state.rip, [a, b, c, d, self.get(rsp + 40)])
    }

    /// What `calls` do from the guest code a call entered, further down its
    /// stack.
    pub fn within<R>(&mut self, calls: impl FnOnce(&mut Self) -> R) -> R {
        let (state, calling, rsp) = (self.state.clone(), self.calling.take(), self.rsp);
        self.rsp = (state.regs[Gpr::Rsp as usize] - 0x100) & !15 | 8;
        let result = calls(self);
        (self.state, self.calling, self.rsp) = (state, calling, rsp);
        result
    }

    /// Answer the guest code a call entered, which goes on with the call: its
    /// result, once it has one.
    pub fn answer(&mut self, value: u64) -> Option<u64> {
        let rsp = self.state.regs[Gpr::Rsp as usize];
        self.state.rip = self.get(rsp);
        self.state.regs[Gpr::Rsp as usize] = rsp + 8;
        // The callee keeps what it must and leaves the rest.
        for register in [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9] {
            self.state.regs[register as usize] = 0x6666_0000_0000_0000;
        }
        self.state.regs[Gpr::Rax as usize] = value;
        let (entry, arguments) = self.calling.clone().unwrap();
        let outcome = dispatch(entry, self);
        assert!(outcome.is_none(), "the call did not go on");
        (self.state.rip == CALLER).then(|| {
            let kept = [Gpr::Rbx, Gpr::Rsi, Gpr::Rdi, Gpr::Rbp].map(|r| r as usize);
            let before = self.entered(&arguments);
            for register in kept {
                assert_eq!(self.state.regs[register], before.regs[register]);
            }
            assert_eq!(self.state.regs[Gpr::Rsp as usize], self.rsp + 8);
            self.state.regs[Gpr::Rax as usize]
        })
    }

    pub fn call64(&mut self, module: &str, name: &str, arguments: &[Arg]) -> u64 {
        let outcome = self.outcome(module, name, arguments);
        if let Some(Outcome::Fail(error)) = &outcome {
            panic!("{name}: {error}");
        }
        assert!(outcome.is_none(), "{name} did not finish");
        let before = self.entered(arguments);
        self.returned(&before)
    }

    /// The answer of a call and how often it reached for guest memory, beyond
    /// decoding its arguments and returning.
    pub fn accesses(&mut self, module: &str, name: &str, arguments: &[Arg]) -> (u32, usize) {
        // Which may take time for the interfaces of later calls.
        realm::enter(self).unwrap();
        self.lent = 0;
        let answer = self.call(module, name, arguments);
        (answer, self.lent - 4)
    }

    /// The answer of an entry no method has.
    #[cfg(feature = "gpu")]
    pub fn run(&mut self, entry: Entry, arguments: &[Arg]) -> u32 {
        self.enter(arguments);
        let before = self.state.clone();
        assert!(dispatch(entry, self).is_none());
        self.returned(&before).try_into().unwrap()
    }

    /// The registers a call with `arguments` starts with.
    fn entered(&mut self, arguments: &[Arg]) -> ScalarState {
        let after = self.state.clone();
        self.enter(arguments);
        std::mem::replace(&mut self.state, after)
    }

    /// The HRESULT, count or other 32-bit answer of a method.
    pub fn call(&mut self, module: &str, name: &str, arguments: &[Arg]) -> u32 {
        self.call64(module, name, arguments)
            .try_into()
            .expect("a zero-extended result")
    }

    /// Call a method as guest code does: through the table its interface points
    /// to, and whatever code the slot leads to.
    pub fn method(&mut self, this: u64, slot: u16, arguments: &[Arg]) -> u32 {
        let arguments = [&[Arg::Wide(this)], arguments].concat();
        let outcome = self.method_outcome(this, slot, &arguments);
        if let Some(Outcome::Fail(error)) = &outcome {
            panic!("slot {slot}: {error}");
        }
        assert!(outcome.is_none(), "slot {slot} did not finish");
        let before = self.entered(&arguments);
        self.returned(&before).try_into().unwrap()
    }

    /// What a method asks for that is called through its slot.
    pub fn method_outcome(&mut self, this: u64, slot: u16, arguments: &[Arg]) -> Option<Outcome> {
        self.arrive(this, slot, arguments);
        self.thunk = 0;
        self.calling = Some((WRONG, arguments.to_vec()));
        dispatch(WRONG, self)
    }

    /// Stand where the call of a method through its slot enters the machine.
    pub fn arrive(&mut self, this: u64, slot: u16, arguments: &[Arg]) {
        let header = GuestPtr64::<Header64>::new(this);
        let code = header.method(&self.space, slot).unwrap();
        self.enter(arguments);
        self.state.rip = code;
        for _ in 0..4 {
            if self.state.rip == ENTRY {
                break;
            }
            self.state.step(&mut self.space).unwrap();
        }
        assert_eq!(self.state.rip, ENTRY, "slot {slot} leads nowhere");
    }

    /// Run a hot method's host body, which changes nothing if it stops.
    #[cfg(feature = "gpu")]
    pub fn body(
        &mut self,
        module: &str,
        name: &str,
        arguments: &[Arg],
        services: adv_cpu::body::Services,
    ) -> Result<u32, Stop> {
        let body = super::body(module, name).unwrap_or_else(|| panic!("no body for {name}"));
        self.enter(arguments);
        let before = self.state.clone();
        // SAFETY: the caller passes no services, or those of `self.m`, which
        // outlives the call and is not touched during it.
        let host = unsafe { adv_abi::guest::ms_x64::direct::Host::lending(services) };
        let result = body.run(self.invocation(), host);
        if let Err(stop) = result {
            assert_eq!((self.state.rip, &self.state.regs), (ENTRY, &before.regs));
            return Err(stop);
        }
        Ok(self.returned(&before).try_into().unwrap())
    }
}

const WRITABLE: Permissions = Permissions {
    read: true,
    write: true,
    execute: false,
};

/// An interface's methods in vtable order.
pub(crate) fn methods(interface: &str) -> Vec<String> {
    let mut slots: Vec<_> = adv_abi::signature::com_signatures()
        .iter()
        .filter(|signature| signature.module == interface)
        .map(|signature| (signature.com_slot.unwrap(), signature.name))
        .collect();
    slots.sort_unstable();
    slots
        .into_iter()
        .map(|(_, name)| format!("{interface}::{name}"))
        .collect()
}

/// The vtable slot of the method `name`.
pub(crate) fn slot(interface: &str, name: &str) -> u16 {
    let wanted = format!("{interface}::{name}");
    let slot = methods(interface).iter().position(|name| *name == wanted);
    slot.unwrap() as u16
}

/// Every entry answers a method the Win32 front registers.
pub(crate) fn check_registered(registry: &Registry, module: &str, methods: &[&str]) {
    for method in methods {
        assert!(lookup(module, method).is_some(), "{method}");
        assert!(registry.get(module, method).is_some(), "{method}");
    }
}

pub(crate) fn guest() -> Guest {
    let cpu = JitCpu::new(adv_machine::layout::PARK_ADDR, false).unwrap();
    let clock = adv_machine::Clock::virtual_time();
    Guest::new(Machine::new(cpu, Registry::default(), clock).unwrap())
}

#[test]
fn arguments_come_from_their_own_registers_and_stack_slots() {
    let mut guest = guest();
    let wide = Handle64(0xffff_ffff_8000_0001);
    guest.enter(args![
        0x1000u64, 1.5f32, 7u32, 2.5f32, wide.0, -3i32, 4.5f32, DATA
    ]);
    let mut call = Call { host: &mut guest };
    let decoded: (
        Interface,
        f32,
        u32,
        f32,
        Handle64,
        i32,
        f32,
        GuestPtr64<u32>,
    ) = call.arguments().unwrap();
    let expected = (
        Interface(0x1000),
        1.5,
        7,
        2.5,
        wide,
        -3,
        4.5,
        GuestPtr64::new(DATA),
    );
    assert_eq!(decoded, expected);
    assert_eq!(handle(wide), 0x8000_0001);
    assert_eq!(wide_handle(0x8000_0001), wide);
    assert_eq!(handle(Handle64(1 << 32)), u32::MAX);
}

#[test]
fn only_pointers_an_interface_can_have_become_its_key() {
    for (pointer, key) in [
        (0, 0),
        (0x7000_0008, 0x7000_0008),
        (0x7000_0004, u32::MAX),
        // Truncating these would name a real interface.
        (0x1_7000_0008, u32::MAX),
        (0xffff_ffff_7000_0008, u32::MAX),
    ] {
        assert_eq!(
            Interface::from_bits(pointer),
            Interface(key),
            "{pointer:#x}"
        );
    }
}

#[test]
fn arrays_are_mapped_before_they_are_allocated() {
    let mut guest = guest();
    guest.put(UNMAPPED - 16, [0x7000_0008u64, 0x1_7000_0008]);
    let mut call = Call { host: &mut guest };
    let at = |address| GuestPtr64::<u64>::new(address);
    let keys = call.interfaces(at(UNMAPPED - 16).cast(), 2);
    assert_eq!(keys, Ok(vec![0x7000_0008, u32::MAX]));
    assert_eq!(call.array(at(0), 0), Ok(Vec::new()));
    assert_eq!(call.array(at(UNMAPPED), 0), Ok(Vec::new()));
    assert!(call.array(at(0), 1).is_err());
    assert!(call.array(at(UNMAPPED - 8), 2).is_err());
    assert!(call.array(at(DATA), u64::MAX / 8).is_err());
    assert!(call.array(at(DATA), u64::MAX).is_err());
    // A write past the end leaves the bytes before it.
    assert!(call.write_bytes(at(UNMAPPED - 8).cast(), &[1; 9]).is_err());
    assert_eq!(guest.get::<u64>(UNMAPPED - 8), 0x1_7000_0008);
}

#[test]
fn unfinished_and_unreadable_calls_stay_where_they_are() {
    let mut guest = guest();
    let place = |guest: &Guest| (guest.state.rip, guest.state.regs);
    guest.enter(&[]);
    let before = place(&guest);
    let waiting = dispatch(|_| Ok(Outcome::ExitThread(3)), &mut guest);
    assert!(matches!(waiting, Some(Outcome::ExitThread(3))));
    assert_eq!(place(&guest), before);
    // What the machine's continuation answers returns to the caller.
    assert!(settle(&mut guest, Outcome::Return64(1 << 40)).is_none());
    assert_eq!(guest.state.rip, CALLER);
    assert_eq!(guest.state.regs[Gpr::Rax as usize], 1 << 40);

    guest.enter(&[]);
    guest.state.regs[Gpr::Rsp as usize] = STACK + PAGE - 8;
    let before = place(&guest);
    let entry: Entry = |call| {
        let (_, _, _, _, fifth) = call.arguments::<(u32, u32, u32, u32, u32)>()?;
        panic!("read {fifth} from an unmapped stack");
    };
    let fault = dispatch(entry, &mut guest);
    assert!(matches!(fault, Some(Outcome::Fail(_))));
    assert_eq!(place(&guest), before);
}

#[test]
fn unknown_modules_and_methods_have_no_entry() {
    for (module, name) in [
        ("d3d8.dll", "IDirect3DDevice8::SetRenderState"),
        ("dxgi.dll", "IDXGISwapChain2::Presents"),
        ("d3d11.dll", "IDXGISwapChain2::Present"),
    ] {
        assert!(lookup(module, name).is_none(), "{name}");
        assert!(body(module, name).is_none(), "{name}");
    }
}

/// Everything the fronts answer 32-bit callers with.
fn win32_methods() -> Registry {
    let mut registry = Registry::default();
    crate::d3d11::register_children(&mut registry);
    crate::dsound::register(&mut registry);
    crate::dxgi::register(&mut registry);
    crate::ddraw::register(&mut registry);
    #[cfg(feature = "gpu")]
    {
        crate::d3d9::register(&mut registry);
        crate::ddraw::d3d::register(&mut registry);
    }
    registry
}

/// Whether no 64-bit program calls a method: the Direct3D versions before 9
/// have no 64-bit runtime, and the others are private to Microsoft's own DLLs.
fn only_win32(module: &str, name: &str) -> bool {
    let private = [
        "D3DKMT",
        "OpenAdapter10",
        "D3D11CoreCreateLayeredDevice",
        "D3D11CoreGetLayeredDeviceSize",
        "D3D11CoreRegisterLayers",
        "DXGID3D10",
        "DXGIDumpJournal",
        "DXGIReportAdapterConfiguration",
    ];
    matches!(module, "d3d8.dll" | "d3d10core.dll" | "d3d10_1core.dll")
        || module == "ddraw.dll" && name.starts_with("IDirect3D")
        || private.iter().any(|prefix| name.starts_with(prefix))
}

#[test]
fn every_win32_method_has_an_entry() {
    let registry = win32_methods();
    let missing: Vec<_> = registry
        .registered()
        .filter(|(module, name, _)| !only_win32(module, name) && lookup(module, name).is_none())
        .map(|(module, name, _)| format!("{module} {name}"))
        .collect();
    assert!(missing.is_empty(), "{missing:#?}");
    let unregistered: Vec<_> = bridge::names()
        .filter(|(module, name)| registry.get(module, name).is_none())
        .collect();
    assert!(unregistered.is_empty(), "{unregistered:#?}");
}
