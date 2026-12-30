//! The x64 stubs run as guest code on the reference interpreter.
use super::*;
use adv_abi::com::Header64;
use adv_abi::guest::{GuestPtr64, ms_x64::Gpr};
use adv_cpu::amd64::{GuestAddressSpace, Permissions, ScalarState, ScalarStep};

// Every address but the counter's lies above 4 GiB.
const CODE: u64 = 0x7ff6_1000_0000;
const HOST: u64 = CODE + 0x800;
const CALLER: u64 = 0x7ff6_2000_0000;
const OBJECT: GuestPtr64<Header64> = GuestPtr64::new(0x1_4000_0010);
const COUNTER: GuestPtr64<[u32; 2]> = GuestPtr64::new(0x7000_0008);
const TEB: u64 = 0x2_0000_0000;
const MARK: GuestPtr64<u32> = GuestPtr64::new(0x7000_0100);
const STACK: u64 = 0x3_0000_0000;
const LIMIT: u32 = 9;

struct Guest {
    state: ScalarState,
    space: GuestAddressSpace,
}

#[derive(Debug, PartialEq)]
enum Exit {
    /// The stub returned this count.
    Count(u32),
    /// The stub jumped to the host with the call intact.
    Host,
}
use Exit::{Count, Host};

impl Guest {
    fn new(module: &str, method: &str, count: u32) -> Self {
        let stub = win64(module, method).unwrap();
        let mut code = stub.code.to_vec();
        for &at in stub.host {
            let next = CODE + at as u64 + 4;
            code[at..at + 4].copy_from_slice(&((HOST - next) as u32).to_le_bytes());
        }
        let mut space = GuestAddressSpace::new(8);
        let access = |write, execute| Permissions {
            read: true,
            write,
            execute,
        };
        space.map_zeroed(CODE, 0x1000, access(true, true)).unwrap();
        space.write(CODE, &code).unwrap();
        for (page, len) in [
            (OBJECT.addr() & !0xfff, 0x1000),
            (COUNTER.addr() & !0xfff, 0x1000),
            (TEB, 0x2000),
            (STACK, 0x1000),
        ] {
            space.map_zeroed(page, len, access(true, false)).unwrap();
        }
        let header = Header64 {
            vtable: GuestPtr64::new(0x7ff6_4321_0000),
            counter: COUNTER.cast(),
        };
        OBJECT.write(&mut space, header).unwrap();
        COUNTER.write(&mut space, [count, LIMIT]).unwrap();
        let mut state = ScalarState::new(CODE);
        state.gs_base = TEB;
        for (index, register) in state.regs.iter_mut().enumerate() {
            *register = 0x5555_0000_0000_0000 | index as u64;
        }
        state.regs[Gpr::Rcx as usize] = OBJECT.addr();
        state.regs[Gpr::Rsp as usize] = STACK + 0xff8;
        let mut guest = Self { state, space };
        guest.write(STACK + 0xff8, CALLER);
        guest.write(TEB + u64::from(TEB64_AUDIO_GUEST), MARK.addr());
        guest
    }

    fn write(&mut self, at: u64, value: u64) {
        GuestPtr64::new(at).write(&mut self.space, value).unwrap();
    }
    fn counter(&self) -> [u32; 2] {
        COUNTER.read(&self.space).unwrap()
    }
    fn mark(&self) -> u32 {
        MARK.read(&self.space).unwrap()
    }

    /// Run to an exit, calling `interrupt` before each instruction.
    fn run_with(&mut self, mut interrupt: impl FnMut(&mut Self)) -> Exit {
        let entry = self.state.clone();
        for _ in 0..64 {
            interrupt(self);
            let step = self.state.step(&mut self.space).unwrap();
            if self.state.rip != HOST && step != ScalarStep::Returned {
                continue;
            }
            // Nothing beyond the registers the stub may change has moved.
            let mut kept = self.state.regs;
            for register in [Gpr::Rax, Gpr::Rdx, Gpr::R8] {
                kept[register as usize] = entry.regs[register as usize];
            }
            let returned = step == ScalarStep::Returned;
            kept[Gpr::Rsp as usize] -= if returned { 8 } else { 0 };
            assert_eq!(kept, entry.regs);
            assert_eq!(self.state.xmm, entry.xmm);
            if !returned {
                return Host;
            }
            assert_eq!(self.state.rip, CALLER);
            let rax = self.state.regs[Gpr::Rax as usize];
            return Count(u32::try_from(rax).expect("a zero-extended count"));
        }
        panic!("the stub did not finish");
    }
    fn run(&mut self) -> Exit {
        self.run_with(|_| ())
    }
}

const ADD: &str = "IUnknown::AddRef";
const RELEASE: &str = "IUnknown::Release";
/// A module without audio, and one with.
const MODULES: [&str; 2] = ["d3d11.dll", "dsound.dll"];

// spec: PROC-MACH-8
#[test]
fn x64_counts_change_in_guest_code_between_their_edges() {
    for module in MODULES {
        for (method, before, exit, after) in [
            (ADD, 1, Count(2), 2),
            (ADD, LIMIT - 1, Count(LIMIT), LIMIT),
            (RELEASE, 2, Count(1), 1),
            (RELEASE, LIMIT, Count(LIMIT - 1), LIMIT - 1),
            // The host revives, refuses and destroys.
            (ADD, 0, Host, 0),
            (ADD, LIMIT, Host, LIMIT),
            (ADD, u32::MAX, Host, u32::MAX),
            (RELEASE, 1, Host, 1),
            (RELEASE, 0, Host, 0),
        ] {
            let mut guest = Guest::new(module, method, before);
            assert_eq!(guest.run(), exit, "{module} {method} from {before}");
            assert_eq!(guest.counter(), [after, LIMIT], "{module} {method}");
            assert_eq!(guest.mark(), u32::from(audio(module)), "{module}");
        }
    }
}

// spec: PROC-MACH-8
#[test]
fn x64_counts_are_unsigned() {
    let mut guest = Guest::new("d3d11.dll", ADD, 0x8000_0000);
    COUNTER
        .write(&mut guest.space, [0x8000_0000, u32::MAX])
        .unwrap();
    assert_eq!(guest.run(), Count(0x8000_0001));
    let mut guest = Guest::new("d3d11.dll", RELEASE, u32::MAX);
    assert_eq!(guest.run(), Count(u32::MAX - 1));
}

// spec: PROC-MACH-8
#[test]
fn x64_interfaces_without_a_counter_call_the_host() {
    for module in MODULES {
        for method in [ADD, RELEASE] {
            let mut guest = Guest::new(module, method, 5);
            guest.write(OBJECT.addr() + 8, 0);
            assert_eq!(guest.run(), Host);
            assert_eq!(guest.counter(), [5, LIMIT]);
            assert_eq!(guest.mark(), u32::from(audio(module)));
        }
    }
}

// spec: PROC-MACH-8
#[test]
fn x64_audio_calls_on_unmarked_threads_call_the_host() {
    for method in [ADD, RELEASE] {
        let mut guest = Guest::new("quartz.dll", method, 5);
        guest.write(TEB + u64::from(TEB64_AUDIO_GUEST), 0);
        assert_eq!(guest.run(), Host);
        assert_eq!((guest.counter(), guest.mark()), ([5, LIMIT], 0));
        // Other modules never look at the TEB.
        let mut guest = Guest::new("dxgi.dll", method, 5);
        guest.state.gs_base = 0;
        assert_ne!(guest.run(), Host);
    }
}

// spec: PROC-MACH-8
#[test]
fn x64_counts_retry_when_another_thread_wins_the_exchange() {
    for (method, raced, exit) in [
        (ADD, 6, Count(7)),
        (RELEASE, 6, Count(5)),
        // The retry checks the edges again.
        (ADD, LIMIT, Host),
        (RELEASE, 1, Host),
    ] {
        let mut guest = Guest::new("d3d11.dll", method, 3);
        let mut races = 1;
        let result = guest.run_with(|guest| {
            // R8 holds the new count once the old one has been read.
            let pending = guest.state.regs[Gpr::R8 as usize] <= u64::from(LIMIT);
            if pending && races != 0 {
                races -= 1;
                COUNTER.write(&mut guest.space, [raced, LIMIT]).unwrap();
            }
        });
        assert_eq!((result, races), (exit, 0), "{method}");
    }
}

// spec: PROC-MACH-8
#[test]
fn bound_slots_count_through_a_64_bit_vtable() {
    const VTABLE: GuestPtr64<u64> = GuestPtr64::new(0x7ff6_4321_0000);
    for module in ["d3d9.dll", "ddraw.dll", "dsound.dll", "quartz.dll"] {
        let binding = binding64(module).unwrap();
        assert_eq!(binding.layout, InterfaceLayout::Win64);
        for ((slot, stub), (name, exit)) in binding
            .slots
            .into_iter()
            .zip([(ADD, Count(6)), (RELEASE, Count(4))])
        {
            assert!(std::ptr::eq(stub, win64(module, name).unwrap()));
            let mut guest = Guest::new(module, name, 5);
            let data = Permissions {
                read: true,
                write: true,
                execute: false,
            };
            let space = &mut guest.space;
            space.map_zeroed(VTABLE.addr(), 0x1000, data).unwrap();
            let entry = VTABLE.offset(slot.into()).unwrap();
            entry.write(space, CODE).unwrap();
            guest.state.rip = OBJECT.method(space, slot).unwrap();
            assert_eq!(guest.run(), exit, "{module} {name}");
        }
    }
    // Interfaces without a counter keep the host's methods.
    for module in ["d3d11.dll", "dxgi.dll", "kernel32.dll"] {
        assert!(binding64(module).is_none(), "{module}");
    }
}

#[test]
fn only_reference_methods_have_x64_stubs() {
    assert!(win64("dxgi.dll", "IDXGIFactory7::QueryInterface").is_none());
    assert!(win64("dsound.dll", "DirectSoundCreate").is_none());
}
