//! Every body answers a call made on real AMD64 registers and memory.
use adv_cpu::amd64::{Permissions, ScalarState};

use super::*;
use Class::{F64, Integer};

/// Above 4 GiB, so nothing can work by truncating an address.
const CODE: u64 = 0x7ff6_1000_0000;
const HOST: u64 = 0x7ff6_2000_0000;
/// Three writable pages, then a read-only one, then nothing.
const DATA: u64 = 0x1_4000_0000;
const FIXED: u64 = DATA + 3 * PAGE;
const END: u64 = FIXED + PAGE;
const STACK: u64 = 0x2_0000_0000;
const RSP: u64 = STACK + 0xf00;
const TEB: u64 = 0x3_0000_0000;
const PAGE: u64 = 0x1000;
const THREAD: u64 = 0x1234;
const BIG: u64 = 1 << 40;

fn lone() -> Host<'static> {
    Host {
        no_waiters: true,
        ..Host::default()
    }
}

struct Guest {
    state: ScalarState,
    space: GuestAddressSpace,
}

impl Guest {
    fn new() -> Self {
        let mut space = GuestAddressSpace::new(8);
        let access = |write, execute| Permissions {
            read: true,
            write,
            execute,
        };
        for (at, pages, access) in [
            (CODE, 1, access(true, true)),
            (DATA, 3, access(true, false)),
            (FIXED, 1, access(false, false)),
            (STACK, 1, access(true, false)),
            (TEB, 1, access(true, false)),
        ] {
            space.map_zeroed(at, pages * PAGE, access).unwrap();
        }
        let mut state = ScalarState::new(HOST);
        state.gs_base = TEB;
        // Whatever a body leaves alone keeps these.
        for (index, register) in state.regs.iter_mut().enumerate() {
            *register = 0xdead_0000 + index as u64;
        }
        state.regs[Gpr::Rsp as usize] = RSP;
        let mut guest = Self { state, space };
        guest.put(RSP, CODE);
        guest.put(TEB + 0x48, THREAD);
        guest
    }

    fn put<T: bytemuck::Pod>(&mut self, at: u64, value: T) {
        self.space.write(at, bytemuck::bytes_of(&value)).unwrap();
    }
    fn get<T: bytemuck::Pod>(&self, at: u64) -> T {
        let mut value = T::zeroed();
        self.space
            .read(at, bytemuck::bytes_of_mut(&mut value))
            .unwrap();
        value
    }
    fn data(&self) -> Vec<u8> {
        let mut bytes = vec![0; (END - DATA) as usize];
        self.space.read(DATA, &mut bytes).unwrap();
        bytes
    }

    fn run(&mut self, body: DirectBody64, host: Host<'_>) -> Result<(), Stop> {
        let call = Invocation {
            state: &mut self.state,
            space: &mut self.space,
        };
        body.run(call, host)
    }

    /// Enter `export` with integer arguments and take its RAX.
    fn call(&mut self, export: &str, arguments: &[u64], host: Host<'_>) -> Result<u64, Stop> {
        let registers = [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9];
        for (register, &value) in registers.into_iter().zip(arguments) {
            self.state.regs[register as usize] = value;
        }
        self.state.regs[Gpr::Rsp as usize] = RSP;
        self.state.rip = HOST;
        let before = (self.state.regs, self.state.xmm, self.data());
        let result = self.run(lookup(export).unwrap(), host);
        if let Err(stop) = result {
            assert_eq!(self.state.rip, HOST);
            assert_eq!((self.state.regs, self.state.xmm, self.data()), before);
            return Err(stop);
        }
        assert_eq!(self.state.rip, CODE);
        assert_eq!(self.state.regs[Gpr::Rsp as usize], RSP + 8);
        assert_eq!(self.state.regs[1..4], before.0[1..4]);
        assert_eq!(self.state.regs[5..], before.0[5..]);
        assert_eq!(self.state.xmm, before.1);
        Ok(self.state.regs[Gpr::Rax as usize])
    }

    fn crt(&mut self, export: &str, arguments: [u64; 3]) -> Result<u64, Stop> {
        self.call(export, &arguments, Host::default())
    }
}

#[test]
fn guest_code_calls_a_body_and_goes_on_with_its_result() {
    let mut guest = Guest::new();
    #[rustfmt::skip]
    guest.space.write(CODE, &[
        0x48, 0x83, 0xec, 0x28, // sub rsp,28h
        0xff, 0xd0,             // call rax
        0x48, 0x89, 0xc3,       // mov rbx,rax
        0x48, 0x83, 0xc4, 0x28, // add rsp,28h
    ]).unwrap();
    guest.put(DATA, *b"hitode\0");
    let regs = &mut guest.state.regs;
    regs[Gpr::Rax as usize] = HOST;
    regs[Gpr::Rcx as usize] = DATA;
    guest.state.rip = CODE;
    let step_to = |guest: &mut Guest, stop| {
        while guest.state.rip != stop {
            guest.state.step(&mut guest.space).unwrap();
        }
    };
    step_to(&mut guest, HOST);
    guest
        .run(lookup("strlen").unwrap(), Host::default())
        .unwrap();
    step_to(&mut guest, CODE + 13);
    assert_eq!(guest.state.regs[Gpr::Rbx as usize], 6);
    assert_eq!(guest.state.regs[Gpr::Rsp as usize], RSP);
}

#[test]
fn bindings_place_stack_and_floating_arguments_and_results() {
    fn weigh(memory: &mut Memory64<'_>, inputs: [u64; 7]) -> Result<u64, Stop> {
        assert_eq!(memory.services().thread, 7);
        let [a, scale, _, _, e, teb, fixed] = inputs;
        assert_eq!((teb, fixed), (TEB, 9));
        Ok(((a + e) as f64 * f64::from_bits(scale)).to_bits())
    }
    let prototype = Prototype {
        callee: Callee::Function,
        result: Some(F64),
        parameters: &[Integer, F64, Integer, Integer, Integer],
        variadic: false,
    };
    let body = DirectBody64::bind(weigh, &prototype)
        .and_then(|body| body.with(Input::Teb))
        .and_then(|body| body.with(Input::Const(9)))
        .unwrap();
    assert!(body.with(Input::Teb).is_none());
    let mut guest = Guest::new();
    guest.state.regs[Gpr::Rcx as usize] = BIG;
    guest.state.xmm[1][..8].copy_from_slice(&0.5f64.to_le_bytes());
    guest.put(RSP + 0x28, 4u64);
    let services = Services {
        thread: 7,
        ..Services::default()
    };
    // SAFETY: every pointer is null.
    let host = unsafe { Host::lending(services) };
    let rax = guest.state.regs[Gpr::Rax as usize];
    guest.run(body, host).unwrap();
    let result = f64::from_le_bytes(guest.state.xmm[0][..8].try_into().unwrap());
    assert_eq!(result, (BIG + 4) as f64 * 0.5);
    assert_eq!(guest.state.regs[Gpr::Rax as usize], rax);

    let variadic = Prototype {
        variadic: true,
        ..prototype
    };
    assert!(DirectBody64::bind(weigh, &variadic).is_none());
}

// spec: NAT-BODY-6
#[test]
fn a_large_backward_copy_reenters_with_the_prefix_and_returns_once() {
    let mut space = GuestAddressSpace::new(4097);
    let chunk = 16u64 << 20;
    let stack = DATA + chunk + 128;
    space
        .map_zeroed(
            DATA,
            chunk + PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
    let mut state = ScalarState::new(HOST);
    state.regs[Gpr::Rsp as usize] = stack;
    state.regs[Gpr::Rcx as usize] = DATA + 8;
    state.regs[Gpr::Rdx as usize] = DATA;
    state.regs[Gpr::R8 as usize] = chunk + 8;
    let mut guest = Guest { state, space };
    guest.put(stack, CODE);
    guest.put(DATA, 1u64);
    guest.put(DATA + 8, 2u64);
    guest.put(DATA + chunk, 3u64);
    let step = |g: &mut Guest| {
        lookup("memcpy")
            .unwrap()
            .run_step(
                Invocation {
                    state: &mut g.state,
                    space: &mut g.space,
                },
                Host::default(),
            )
            .unwrap()
    };
    step(&mut guest);
    assert_eq!(guest.state.rip, HOST);
    assert_eq!(guest.state.regs[Gpr::Rsp as usize], stack);
    assert_eq!(guest.state.regs[Gpr::R8 as usize], 8);
    assert_eq!(guest.get::<u64>(DATA + 8), 2);
    assert_eq!(guest.get::<u64>(DATA + 16), 2);
    assert_eq!(guest.get::<u64>(DATA + chunk + 8), 3);
    step(&mut guest);
    assert_eq!(guest.get::<u64>(DATA + 8), 1);
    assert_eq!(guest.state.rip, CODE);
    assert_eq!(guest.state.regs[Gpr::Rsp as usize], stack + 8);
    assert_eq!(guest.state.regs[Gpr::Rax as usize], DATA + 8);
    guest.state.rip = HOST;
    guest.state.regs[Gpr::Rsp as usize] = stack;
    guest.state.regs[Gpr::Rdx as usize] = 0xab;
    guest.state.regs[Gpr::R8 as usize] = chunk + 8;
    for remain in [true, false] {
        lookup("memset")
            .unwrap()
            .run_step(
                Invocation {
                    state: &mut guest.state,
                    space: &mut guest.space,
                },
                Host::default(),
            )
            .unwrap();
        assert_eq!(guest.state.rip, if remain { HOST } else { CODE });
        assert_eq!(
            guest.get::<u64>(DATA + 8),
            if remain {
                1
            } else {
                u64::from_ne_bytes([0xab; 8])
            }
        );
        assert_eq!(
            guest.get::<u64>(DATA + chunk + 8),
            u64::from_ne_bytes([0xab; 8])
        );
    }
}

#[test]
fn copies_match_the_host_for_every_overlap() {
    let pattern: Vec<u8> = (0..3 * PAGE).map(|i| (i * 7 + i / 251) as u8).collect();
    // Within a page, and across two boundaries at once.
    for length in [1u64, 15, 0x1001, 0x1fff] {
        for shift in [0i64, 1, -1, 9, -9, 0xfff, -0xfff, 0x1000, -0x1000] {
            let source = if shift < 0 { 0x1000 } else { 0 };
            let target = source as i64 + shift;
            for export in ["memcpy", "memmove"] {
                let mut guest = Guest::new();
                guest.space.write(DATA, &pattern).unwrap();
                let target = DATA + target as u64;
                let result = guest.crt(export, [target, DATA + source, length]);
                assert_eq!(result, Ok(target));
                let mut expected = pattern.clone();
                let from = source as usize;
                expected.copy_within(from..from + length as usize, (target - DATA) as usize);
                let same = guest.data()[..pattern.len()] == expected;
                assert!(same, "{export} {length:#x} bytes by {shift:#x}");
            }
        }
    }
}

#[test]
fn empty_ranges_accept_any_pointer() {
    let mut guest = Guest::new();
    for pointer in [0, FIXED, END, 1 << 63, u64::MAX] {
        let mut call = |export, expected| {
            let result = guest.crt(export, [pointer, pointer ^ 1, 0]);
            assert_eq!(result, Ok(expected), "{export}({pointer:#x})");
        };
        call("memcpy", pointer);
        call("memmove", pointer);
        call("memset", pointer);
        call("memcmp", 0);
        call("memchr", 0);
        call("strncmp", 0);
    }
}

#[test]
fn ranges_out_of_reach_stop_before_the_first_byte() {
    let mut guest = Guest::new();
    guest.space.write(DATA, &[0x5a; 0x3000]).unwrap();
    let odd = 1 << 63;
    for (export, arguments) in [
        // The first page is fine and the next is read-only or missing.
        ("memset", [FIXED - 8, 1, 9]),
        ("memmove", [FIXED - 8, DATA, 9]),
        ("memcpy", [DATA, END - 8, 9]),
        ("memmove", [DATA + 0x800, 0, 8]),
        ("memmove", [0, DATA, 8]),
        ("memset", [0, 1, 1]),
        ("memset", [odd, 1, 1]),
        ("memcpy", [DATA, odd, 1]),
        ("memcpy", [DATA, u64::MAX - 3, 8]),
        ("memset", [DATA, 1, BIG]),
        ("memcmp", [0, DATA, 1]),
        ("memcmp", [DATA, odd, 1]),
        ("memchr", [0, 1, 1]),
        ("memchr", [END - 4, 1, 5]),
        ("memchr", [odd, 1, 1]),
        ("strlen", [0; 3]),
        ("strlen", [odd, 0, 0]),
        ("strlen", [END, 0, 0]),
        ("wcslen", [0; 3]),
        ("strchr", [0; 3]),
        ("strcmp", [0, DATA, 0]),
        ("strcmp", [DATA, 0, 0]),
        ("strcmp", [DATA, odd, 0]),
        ("strcmp", [DATA, u64::MAX, 0]),
        ("strncmp", [DATA, 0, 1]),
        ("strncmp", [END, DATA, 1]),
        ("wcscmp", [DATA, 0, 0]),
        ("wcscmp", [DATA, END - 1, 0]),
    ] {
        let result = guest.crt(export, arguments);
        assert_eq!(result, Err(Stop::Slow), "{export}{arguments:x?}");
    }
    // Overwriting the return address is for the function's own code.
    for at in [RSP - 7, RSP, RSP + 7] {
        assert_eq!(guest.crt("memset", [at, 0, 8]), Err(Stop::Slow));
        assert_eq!(guest.get::<u64>(RSP), CODE);
    }
    assert_eq!(guest.crt("memset", [RSP - 8, 0, 8]), Ok(RSP - 8));
    assert_eq!(guest.crt("memset", [RSP + 8, 0, 8]), Ok(RSP + 8));
}

#[test]
fn ranges_that_end_with_the_address_space_still_overlap() {
    let slot = (u64::MAX - 7, 8);
    for (range, shared) in [
        ((u64::MAX, 1), true),
        ((u64::MAX - 7, 1), true),
        ((u64::MAX - 8, 1), false),
        ((u64::MAX - 8, 2), true),
        // Past the last address, and from the first to it.
        ((u64::MAX, 2), true),
        ((0, u64::MAX), true),
        ((0, u64::MAX - 7), false),
        ((1, 8), false),
    ] {
        assert_eq!(overlap(range, slot), shared, "{range:x?}");
        assert_eq!(overlap(slot, range), shared, "{range:x?}");
    }

    let mut guest = Guest::new();
    let access = Permissions {
        read: true,
        write: true,
        execute: false,
    };
    let page = u64::MAX - (PAGE - 1);
    guest.space.map_zeroed(page, PAGE, access).unwrap();
    let memory = Memory64 {
        space: &mut guest.space,
        return_slot: u64::MAX - 7,
        host: Host::default(),
    };
    let check = |at, access| memory.check(at, 1, access);
    assert_eq!(check(u64::MAX, Access::Write), Err(Stop::Slow));
    assert_eq!(check(u64::MAX, Access::Read), Ok(()));
    assert_eq!(check(u64::MAX - 8, Access::Write), Ok(()));
}

#[test]
fn an_unusable_return_address_stops_the_call_before_it_writes() {
    let mut guest = Guest::new();
    guest.put(RSP, 1u64 << 47);
    assert_eq!(guest.crt("memset", [DATA, 1, 8]), Err(Stop::Slow));
    guest.state.regs[Gpr::Rsp as usize] = END;
    guest.state.regs[Gpr::Rcx as usize] = DATA;
    let result = guest.run(lookup("memset").unwrap(), Host::default());
    assert_eq!(result, Err(Stop::Slow));
    assert_eq!(guest.get::<u64>(DATA), 0);
}

#[test]
fn memset_uses_the_low_byte_and_an_int_result_fills_eax() {
    let mut guest = Guest::new();
    let at = DATA + 0xffd;
    assert_eq!(guest.crt("memset", [at, !0xff | 0x80, 6]), Ok(at));
    let bytes: [u8; 8] = guest.get(at - 1);
    assert_eq!(bytes, [0, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0]);

    // Bytes compare unsigned.
    assert_eq!(guest.crt("memcmp", [at, DATA, 6]), Ok(1));
    assert_eq!(guest.crt("memcmp", [DATA, at, 6]), Ok(0xffff_ffff));
    assert_eq!(guest.crt("memcmp", [at, at, 6]), Ok(0));
}

#[test]
fn searches_read_nothing_after_the_page_that_decides() {
    let mut guest = Guest::new();
    guest.space.write(DATA, &[1; 0x3000]).unwrap();
    // One side ends with the mapping, just past the difference.
    guest.put(DATA + 0x1003, 2u8);
    let compared = guest.crt("memcmp", [DATA + 0x1000, END - 4, 64]);
    assert_eq!(compared, Ok(1));
    assert_eq!(
        guest.crt("memchr", [DATA + 0xff0, 2, BIG]),
        Ok(DATA + 0x1003)
    );
    assert_eq!(guest.crt("memchr", [DATA + 0xff0, 2, 0x13]), Ok(0));
    assert_eq!(
        guest.crt("memchr", [DATA, !0xff | 2, 0x2000]),
        Ok(DATA + 0x1003)
    );

    // The read-only page holds zeroes, so it ends strings that run into it.
    assert_eq!(guest.crt("strlen", [DATA, 0, 0]), Ok(0x3000));
    assert_eq!(guest.crt("strlen", [END - 1, 0, 0]), Ok(0));
    assert_eq!(guest.crt("strchr", [DATA, 2, 0]), Ok(DATA + 0x1003));
    assert_eq!(guest.crt("strchr", [DATA, 0x100, 0]), Ok(FIXED));
    assert_eq!(guest.crt("strchr", [DATA, 3, 0]), Ok(0));
}

#[test]
fn wide_strings_count_units_even_across_a_page_boundary() {
    let mut guest = Guest::new();
    for start in [DATA + 0xff0, DATA + 0xff1] {
        guest.space.write(DATA, &[0; 0x3000]).unwrap();
        // Zero bytes in neighbouring units are not a terminator.
        for index in 0..20 {
            let unit = if index % 2 == 0 { 0x0100u16 } else { 0x0030 };
            guest.put(start + 2 * index, unit);
        }
        assert_eq!(guest.crt("wcslen", [start, 0, 0]), Ok(20));
    }
    assert_eq!(guest.crt("wcslen", [END - 1, 0, 0]), Err(Stop::Slow));
}

#[test]
fn string_comparisons_order_unsigned_units_and_end_at_the_terminator() {
    const LESS: u64 = 0xffff_ffff;
    const RIGHT: u64 = DATA + 0x800;
    let mut guest = Guest::new();
    for (left, right, expected) in [
        ("", "", 0),
        ("hitode", "hitode", 0),
        ("hitode", "hitodf", LESS),
        ("b", "a", 1),
        // The terminator sorts before everything.
        ("hito", "hitode", LESS),
        ("hitode", "hito", 1),
        ("", "a", LESS),
        // Whatever follows it does not count.
        ("same\0a", "same\0b", 0),
        // A signed character would sort before ASCII.
        ("\u{e9}", "z", 1),
    ] {
        for wide in [false, true] {
            guest.space.write(DATA, &[0; 0x1000]).unwrap();
            for (at, text) in [(DATA + 1, left), (RIGHT, right)] {
                for (index, unit) in text.chars().enumerate() {
                    let index = index as u64;
                    if wide {
                        guest.put(at + 2 * index, unit as u16);
                    } else {
                        guest.put(at + index, unit as u8);
                    }
                }
            }
            let export = if wide { "wcscmp" } else { "strcmp" };
            let result = guest.crt(export, [DATA + 1, RIGHT, 0]);
            assert_eq!(result, Ok(expected), "{export}({left:?}, {right:?})");
            if !wide {
                let result = guest.crt("strncmp", [DATA + 1, RIGHT, u64::MAX]);
                assert_eq!(result, Ok(expected), "strncmp({left:?}, {right:?})");
            }
        }
    }
    // Units compare whole, not by their first byte.
    guest.put(DATA, [0x0100u16, 0]);
    guest.put(RIGHT, [0x00ffu16, 0]);
    assert_eq!(guest.crt("wcscmp", [DATA, RIGHT, 0]), Ok(1));

    guest.put(DATA, *b"abcX");
    guest.put(RIGHT, *b"abcY");
    assert_eq!(guest.crt("strncmp", [DATA, RIGHT, 3]), Ok(0));
    assert_eq!(guest.crt("strncmp", [DATA, RIGHT, 4]), Ok(LESS));
    assert_eq!(guest.crt("strncmp", [RIGHT, DATA, BIG | 4]), Ok(1));
}

#[test]
fn string_comparisons_cross_pages_and_read_none_past_the_deciding_one() {
    let mut guest = Guest::new();
    // Each side meets its page boundaries at another offset.
    for (left, right) in [
        (DATA + 0xff1, DATA + 0x1a03),
        (DATA + 0x3, DATA + 0x1800),
        (DATA + 0x800, DATA + 0x2000 - 1),
    ] {
        guest.space.write(DATA, &[0; 0x3000]).unwrap();
        for at in [left, right] {
            guest.space.write(at, &[0x41; 0x602]).unwrap();
        }
        for export in ["strcmp", "wcscmp"] {
            assert_eq!(guest.crt(export, [left, right, 0]), Ok(0), "{left:#x}");
        }
        guest.put(right + 0x601, 0x42u8);
        for export in ["strcmp", "wcscmp"] {
            let result = guest.crt(export, [left, right, 0]);
            assert_eq!(result, Ok(0xffff_ffff), "{export} {left:#x}");
        }
        assert_eq!(guest.crt("strncmp", [left, right, 0x601]), Ok(0));
        assert_eq!(guest.crt("strncmp", [right, left, 0x602]), Ok(1));
    }

    // Unterminated text at the end of the mapping.
    let access = |write| Permissions {
        read: true,
        write,
        execute: false,
    };
    guest.space.protect(FIXED, PAGE, access(true)).unwrap();
    guest.put(END - 4, *b"abcd");
    guest.space.protect(FIXED, PAGE, access(false)).unwrap();
    for (text, whole) in [
        // A difference, or the end of the other string, decides in time.
        (*b"abcX\0\0\0\0", Ok(1)),
        (*b"abc\0\0\0\0\0", Ok(1)),
        // The next byte is out of reach, and the function's own code faults.
        (*b"abcd\0\0\0\0", Err(Stop::Slow)),
        (*b"abcde\0\0\0", Err(Stop::Slow)),
    ] {
        guest.put(DATA, text);
        let swapped = whole.map(|_| 0xffff_ffff);
        for export in ["strcmp", "wcscmp"] {
            assert_eq!(guest.crt(export, [END - 4, DATA, 0]), whole, "{export}");
            assert_eq!(guest.crt(export, [DATA, END - 4, 0]), swapped, "{export}");
        }
        assert_eq!(guest.crt("strncmp", [END - 4, DATA, 5]), whole);
        assert_eq!(guest.crt("strncmp", [END - 4, DATA, 3]), Ok(0));
    }
}

const SECTION: u64 = DATA + 0x100;

/// `RTL_CRITICAL_SECTION`: LockCount, RecursionCount and OwningThread.
fn section(guest: &mut Guest, lock: i32, recursion: i32, owner: u64) {
    guest.put(SECTION, u64::MAX);
    guest.put(SECTION + 8, [lock, recursion]);
    guest.put(SECTION + 0x10, owner);
    guest.put(SECTION + 0x18, [0u64, 4000]);
}
fn held(guest: &Guest) -> ([i32; 2], u64) {
    // Neither the debug pointer, the semaphore nor the spin count changes.
    assert_eq!(guest.get::<u64>(SECTION), u64::MAX);
    assert_eq!(guest.get::<[u64; 2]>(SECTION + 0x18), [0, 4000]);
    (guest.get(SECTION + 8), guest.get(SECTION + 0x10))
}

#[test]
fn an_uncontended_critical_section_nests_and_empties() {
    let mut guest = Guest::new();
    section(&mut guest, -1, 0, 0);
    let mut call = |export, result, state| {
        assert_eq!(guest.crt(export, [SECTION, 0, 0]), Ok(result), "{export}");
        assert_eq!(held(&guest), state, "{export}");
    };
    call("EnterCriticalSection", 0, ([0, 1], THREAD));
    call("RtlEnterCriticalSection", 0, ([1, 2], THREAD));
    call("TryEnterCriticalSection", 1, ([2, 3], THREAD));
    call("LeaveCriticalSection", 0, ([1, 2], THREAD));
    call("RtlLeaveCriticalSection", 0, ([0, 1], THREAD));
    call("LeaveCriticalSection", 0, ([-1, 0], 0));
    call("RtlTryEnterCriticalSection", 1, ([0, 1], THREAD));
}

#[test]
fn a_contended_or_odd_critical_section_goes_to_the_guest_untouched() {
    let other = THREAD + 4;
    for (state, exports) in [
        // Another thread holds it, or this one does and one waits.
        ((0, 1, other), "Enter TryEnter Leave"),
        ((1, 1, THREAD), "Leave"),
        // Never entered, never initialized, damaged, or about to overflow.
        ((-1, 0, 0), "Leave"),
        ((0, 0, 0), "Enter TryEnter Leave"),
        ((-1, 1, THREAD), "Enter TryEnter Leave"),
        ((0, 2, THREAD), "Enter TryEnter Leave"),
        ((0, -1, THREAD), "Enter TryEnter Leave"),
        ((i32::MAX, 2, THREAD), "Enter TryEnter"),
        ((i32::MAX - 1, i32::MAX, THREAD), "Enter TryEnter"),
        ((i32::MAX, i32::MAX, THREAD), "Enter TryEnter"),
        // The owner is a whole pointer-sized handle.
        ((0, 1, THREAD | 1 << 32), "Enter TryEnter Leave"),
    ] {
        for name in exports.split(' ') {
            let mut guest = Guest::new();
            section(&mut guest, state.0, state.1, state.2);
            let result = guest.crt(&format!("{name}CriticalSection"), [SECTION, 0, 0]);
            assert_eq!(result, Err(Stop::Guest), "{name} {state:x?}");
            let untouched = ([state.0, state.1], state.2);
            assert_eq!(held(&guest), untouched, "{name} {state:x?}");
        }
    }
    // The owner may nest while others wait, and leave that entry again.
    let mut guest = Guest::new();
    section(&mut guest, 1, 1, THREAD);
    assert_eq!(guest.crt("EnterCriticalSection", [SECTION, 0, 0]), Ok(0));
    assert_eq!(held(&guest), ([2, 2], THREAD));
    assert_eq!(guest.crt("LeaveCriticalSection", [SECTION, 0, 0]), Ok(0));
    assert_eq!(held(&guest), ([1, 1], THREAD));
}

#[test]
fn a_section_cut_off_before_its_spin_count_is_not_entered() {
    let mut guest = Guest::new();
    guest.space.unmap(FIXED, PAGE).unwrap();
    // The last field alone lies past the mapping.
    let section = FIXED - 0x20;
    let state = |guest: &Guest| {
        (
            guest.get::<[i32; 2]>(section + 8),
            guest.get(section + 0x10),
        )
    };
    guest.put(section + 8, [-1i32, 0]);
    guest.put(section + 0x10, 0u64);
    let mut call = |export: &str| {
        guest.state.regs[Gpr::Rcx as usize] = section;
        guest.state.regs[Gpr::Rsp as usize] = RSP;
        let result = guest.run(lookup(export).unwrap(), Host::default());
        (result, state(&guest))
    };
    let free = ([-1, 0], 0u64);
    assert_eq!(call("EnterCriticalSection"), (Err(Stop::Slow), free));
    // The other functions never touch the count, and neither do their bodies.
    let taken = ([0, 1], THREAD);
    assert_eq!(call("TryEnterCriticalSection"), (Ok(()), taken));
    assert_eq!(call("EnterCriticalSection"), (Err(Stop::Slow), taken));
    assert_eq!(call("LeaveCriticalSection"), (Ok(()), free));
}

#[test]
fn slim_locks_complete_only_without_waiters() {
    let mut guest = Guest::new();
    let (acquire, release) = ("AcquireSRWLockExclusive", "ReleaseSRWLockExclusive");
    let rax = guest.state.regs[Gpr::Rax as usize];
    assert_eq!(guest.call(acquire, &[DATA], lone()), Ok(rax), "void");
    assert_eq!(guest.get::<u64>(DATA), 0x1_0001);
    // Taking it twice deadlocks, and that wait is the guest's.
    assert_eq!(guest.call(acquire, &[DATA], lone()), Err(Stop::Guest));
    // A thread may be waiting to share the lock without showing in it.
    let result = guest.call(release, &[DATA], Host::default());
    assert_eq!(result, Err(Stop::Guest));
    assert_eq!(guest.call(release, &[DATA], lone()), Ok(rax));
    assert_eq!(guest.get::<u64>(DATA), 0);

    // Shared holders, exclusive waiters, and a lock nobody holds.
    for state in [0x1_0000u64, 0x3_0000, 0x1_0003, 2] {
        guest.put(DATA, state);
        for export in [acquire, release] {
            let result = guest.call(export, &[DATA], lone());
            assert_eq!(result, Err(Stop::Guest), "{export} {state:#x}");
        }
    }
    guest.put(DATA, 0u64);
    assert_eq!(guest.call(release, &[DATA], lone()), Err(Stop::Guest));
}

#[test]
fn shared_slim_locks_count_their_owners() {
    let mut guest = Guest::new();
    // What a lock does not own, beside it or in its unused half, stays.
    guest.put(DATA, [0u32, 0x5a5a_5a5a, 0xa5a5_a5a5]);
    let mut call = |export, result: Option<u64>, state: u32| {
        // Nobody can be waiting for a lock that says so itself.
        let called = guest.call(export, &[DATA], Host::default());
        if let Some(result) = result {
            assert_eq!(called, Ok(result), "{export}");
        } else {
            assert!(called.is_ok(), "{export}");
        }
        let expected = [state, 0x5a5a_5a5a, 0xa5a5_a5a5];
        assert_eq!(guest.get::<[u32; 3]>(DATA), expected, "{export}");
    };
    call("AcquireSRWLockShared", None, 0x1_0000);
    call("TryAcquireSRWLockShared", Some(1), 0x2_0000);
    call("RtlAcquireSRWLockShared", None, 0x3_0000);
    call("ReleaseSRWLockShared", None, 0x2_0000);
    call("RtlReleaseSRWLockShared", None, 0x1_0000);
    call("ReleaseSRWLockShared", None, 0);
    call("TryAcquireSRWLockExclusive", Some(1), 0x1_0001);

    // Functions without a result leave RAX alone.
    let rax = guest.state.regs[Gpr::Rax as usize];
    guest.put(DATA, 0u32);
    for export in ["AcquireSRWLockShared", "ReleaseSRWLockShared"] {
        assert_eq!(guest.call(export, &[DATA], lone()), Ok(rax), "{export}");
    }
}

#[test]
fn a_contended_or_odd_slim_lock_goes_to_the_guest_untouched() {
    let acquire = ["AcquireSRWLockShared", "TryAcquireSRWLockShared"];
    let alone = ["AcquireSRWLockExclusive", "TryAcquireSRWLockExclusive"];
    let release = ["ReleaseSRWLockShared"];
    let mut guest = Guest::new();
    let mut refused = |state: u32, exports: &[&str]| {
        guest.put(DATA, state);
        for name in exports {
            for export in [name.to_string(), format!("Rtl{name}")] {
                // `call` checks that no register or byte changed.
                let result = guest.call(&export, &[DATA], lone());
                assert_eq!(result, Err(Stop::Guest), "{export} {state:#x}");
            }
        }
    };
    // Held exclusively, without and with another thread waiting for that.
    for state in [0x1_0001, 0x1_0003] {
        refused(state, &acquire);
        refused(state, &alone);
        refused(state, &release);
    }
    // Shared while a thread waits: newcomers queue, and the last owner wakes it.
    refused(0x1_0002, &acquire);
    refused(0x1_0002, &alone);
    refused(0x1_0002, &release);
    // Shared, about to be taken, full, not held, and damaged.
    refused(0x1_0000, &alone);
    refused(2, &acquire);
    refused(0xffff_0000, &acquire);
    refused(0, &release);
    refused(0x2_0001, &release);

    // An owner that is not the last wakes nobody.
    guest.put(DATA, 0x2_0002u32);
    let released = guest.call("ReleaseSRWLockShared", &[DATA], Host::default());
    assert!(released.is_ok());
    assert_eq!(guest.get::<u32>(DATA), 0x1_0002);
}

#[test]
fn locks_out_of_reach_stop() {
    let mut guest = Guest::new();
    for export in [
        "EnterCriticalSection",
        "TryEnterCriticalSection",
        "LeaveCriticalSection",
        "AcquireSRWLockExclusive",
        "ReleaseSRWLockExclusive",
        "TryAcquireSRWLockExclusive",
        "AcquireSRWLockShared",
        "TryAcquireSRWLockShared",
        "ReleaseSRWLockShared",
    ] {
        // Null, past the end, wrapping, and noncanonical.
        for at in [0, END, u64::MAX - 3, 1 << 63] {
            let result = guest.call(export, &[at], lone());
            assert_eq!(result, Err(Stop::Slow), "{export} {at:#x}");
        }
    }
    // A free lock on the read-only page cannot be taken.
    for export in [
        "AcquireSRWLockExclusive",
        "TryAcquireSRWLockExclusive",
        "AcquireSRWLockShared",
        "TryAcquireSRWLockShared",
    ] {
        let result = guest.call(export, &[FIXED], lone());
        assert_eq!(result, Err(Stop::Slow), "{export}");
    }
    // Without a TEB nobody can own a section.
    section(&mut guest, -1, 0, 0);
    guest.state.gs_base = END;
    let result = guest.crt("EnterCriticalSection", [SECTION, 0, 0]);
    assert_eq!(result, Err(Stop::Slow));
}

#[test]
fn unknown_exports_have_no_body() {
    assert!(lookup("SleepConditionVariableSRW").is_none());
    assert!(lookup("strcpy").is_none());
}
