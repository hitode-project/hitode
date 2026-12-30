//! A 64-bit caller of the entries, with its stack and data above 4 GiB.
use super::*;
use adv_abi::Registry;
use adv_abi::guest::ms_x64::Gpr;
use adv_cpu::JitCpu;
use adv_cpu::amd64::{GuestAddressSpace, Permissions, ScalarState};
#[cfg(feature = "gpu")]
use adv_cpu::body::Stop;
use adv_machine::Machine;

const PAGE: u64 = 0x1000;
/// Four writable pages, then nothing.
pub(crate) const DATA: u64 = 0x1_4000_0000;
pub(crate) const UNMAPPED: u64 = DATA + 4 * PAGE;
const VTABLES: u64 = 0x7ff6_4000_0000;
/// Where vtables point: each method published so far, 16 bytes apart.
const METHODS: u64 = 0x7ff6_5000_0000;
const ENTRY: u64 = 0x7ff6_6000_0000;
const CALLER: u64 = 0x7ff6_1000_0123;
const STACK: u64 = 0x2_0000_0000;
const RSP: u64 = STACK + 0xf00;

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
    methods: Vec<(&'static str, String)>,
    /// How often the call in progress asked for its registers and memory.
    lent: usize,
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
}

impl Guest {
    pub fn new(m: Machine<JitCpu>) -> Self {
        let mut space = GuestAddressSpace::new(16);
        for (at, pages) in [(DATA, 4), (STACK, 1), (VTABLES, 1)] {
            space.map_zeroed(at, pages * PAGE, WRITABLE).unwrap();
        }
        Self {
            m,
            state: ScalarState::new(ENTRY),
            space,
            thunk: 0,
            methods: Vec::new(),
            lent: 0,
        }
    }

    pub fn put<T: Pod>(&mut self, at: u64, value: T) {
        GuestPtr64::new(at).write(&mut self.space, value).unwrap();
    }
    pub fn get<T: Pod>(&self, at: u64) -> T {
        GuestPtr64::new(at).read(&self.space).unwrap()
    }

    /// Stand at the first instruction of a callee given `arguments`.
    fn enter(&mut self, arguments: &[Arg]) {
        // Registers no argument uses, and the wrong ones for those that do.
        for (index, register) in self.state.regs.iter_mut().enumerate() {
            *register = 0x5555_0000_0000_0000 | index as u64;
        }
        self.state.xmm = [[0x77; 16]; 16];
        self.state.rip = ENTRY;
        self.state.regs[Gpr::Rsp as usize] = RSP;
        self.put(RSP, CALLER);
        let registers = [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9];
        for (index, &argument) in arguments.iter().enumerate() {
            let bits = argument.bits();
            match (registers.get(index), argument) {
                (Some(_), Arg::Float(_)) => {
                    self.state.xmm[index][..8].copy_from_slice(&bits.to_le_bytes())
                }
                (Some(&register), _) => self.state.regs[register as usize] = bits,
                (None, _) => self.put(RSP + 8 + 8 * index as u64, bits),
            }
        }
    }

    /// The returned RAX, once the return is known to follow the convention.
    fn returned(&self, before: &ScalarState) -> u64 {
        assert_eq!(self.state.rip, CALLER);
        let mut kept = self.state.regs;
        kept[Gpr::Rax as usize] = before.regs[Gpr::Rax as usize];
        kept[Gpr::Rsp as usize] -= 8;
        assert_eq!(kept, before.regs);
        assert_eq!(self.state.xmm, before.xmm);
        self.state.regs[Gpr::Rax as usize]
    }

    pub fn outcome(&mut self, module: &str, name: &str, arguments: &[Arg]) -> Option<Outcome> {
        let entry = lookup(module, name).unwrap_or_else(|| panic!("no entry for {name}"));
        // Diagnostics name the method by its thunk, where the fixture has one.
        self.thunk = self.m.sys.thunks.published_index(module, name).unwrap_or(0);
        self.enter(arguments);
        dispatch(entry, self)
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
        self.lent = 0;
        let answer = self.call(module, name, arguments);
        (answer, self.lent - 2)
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

    /// Give interface `key` a 64-bit header whose vtable lists `methods`.
    pub fn publish(
        &mut self,
        key: u32,
        module: &'static str,
        methods: impl IntoIterator<Item = String>,
    ) {
        let header = GuestPtr64::<Header64>::new(key.into());
        assert_eq!(header.key(), Some(key), "{key:#x} is no 64-bit interface");
        let page = u64::from(key) & !(PAGE - 1);
        if header.read(&self.space).is_err() {
            self.space.map_zeroed(page, PAGE, WRITABLE).unwrap();
        }
        let vtable = VTABLES + 8 * self.methods.len() as u64;
        self.put(
            header.addr(),
            Header64 {
                vtable: GuestPtr64::new(vtable),
                counter: GuestPtr64::default(),
            },
        );
        for name in methods {
            let index = self.methods.len() as u64;
            self.put(VTABLES + 8 * index, METHODS + 16 * index);
            self.methods.push((module, name));
        }
    }

    /// Call a method as guest code does, through its interface's vtable.
    pub fn method(&mut self, this: u64, slot: u16, arguments: &[Arg]) -> u32 {
        let entry = GuestPtr64::<Header64>::new(this).method(&self.space, slot);
        let (module, name) = &self.methods[((entry.unwrap() - METHODS) / 16) as usize];
        let (module, name) = (*module, name.clone());
        let arguments = [&[Arg::Wide(this)], arguments].concat();
        self.call(module, &name, &arguments)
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

fn guest() -> Guest {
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
        ("dxgi.dll", "IDXGISwapChain2::SetPrivateData"),
        ("d3d11.dll", "IDXGISwapChain2::Present"),
    ] {
        assert!(lookup(module, name).is_none(), "{name}");
        assert!(body(module, name).is_none(), "{name}");
    }
}
