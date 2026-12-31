//! The bridge under handlers that wait, call back, fail and take large arrays.
use super::*;
use crate::win64::settle;
use crate::win64::tests::{CALLBACK, DATA, Guest, UNMAPPED, args};
use adv_abi::{Handler, Registry};
use adv_cpu::JitCpu;
use adv_cpu::amd64::Permissions;
use adv_machine::{Conv, Machine, Wait};
use std::panic::{AssertUnwindSafe, catch_unwind};

const DLL: &str = "dxgi.dll";
/// `(this, DXGI_FORMAT, u32, count*, DXGI_MODE_DESC[count]*)`.
const LIST: &str = "IDXGIOutput6::GetDisplayModeList";
/// `(this, GUID*, bytes, void*)`.
const STORE: &str = "IDXGIOutput6::SetPrivateData";
/// `(this, GUID*, IUnknown)`.
const KEEP: &str = "IDXGIOutput6::SetPrivateDataInterface";
const JUNK: u32 = 0xaaaa_aaaa;
const INVALID: u32 = 0x8007_0057;

const READABLE: Permissions = Permissions {
    read: true,
    write: false,
    execute: false,
};
const WRITABLE: Permissions = Permissions {
    write: true,
    ..READABLE
};

/// A guest whose methods are `handlers`, and one object that has them all.
fn guest(handlers: &[(&'static str, &'static str, u8, Handler)]) -> (Guest, u64) {
    let mut registry = Registry::default();
    for &(module, name, argc, handler) in handlers {
        registry.add(module, name, Conv::Stdcall { argc }, handler);
    }
    let cpu = JitCpu::new(adv_machine::layout::PARK_ADDR, false).unwrap();
    let clock = adv_machine::Clock::virtual_time();
    let mut guest = Guest::new(Machine::new(cpu, registry, clock).unwrap());
    let methods = handlers.iter().map(|&(_, name, ..)| name);
    let methods: Vec<_> = methods.filter(|name| name.contains("::")).collect();
    let object = guest.object(DLL, &methods);
    (guest, object)
}

fn fill(env: &mut Env<'_>, word: u32) {
    let (count, list) = (env.arg(3), env.arg(4));
    let bytes = env.cpu.read_u32(count).unwrap() * 28;
    for at in (0..bytes).step_by(4) {
        env.cpu.write_u32(list + at, word).unwrap();
    }
}

fn realm(env: &Env<'_>) -> Rc<Realm> {
    env.ext.get::<Rc<Realm>>().clone()
}

fn idle(env: &Env<'_>) -> bool {
    let bridge = env.ext.get::<Bridge>();
    let held = bridge.held.iter().any(|held| held.strong_count() != 0);
    let left = bridge.pending.is_empty() && bridge.aside.is_empty() && bridge.calling.is_none();
    let realm = realm(env);
    left && !held && realm.addresses.borrow().is_empty() && !realm.seeing.get()
}

fn block(then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static) -> Outcome {
    Outcome::Block {
        wait: Wait::Until(1),
        then: Box::new(|env, _| then(env)),
        allow_time_skip: true,
    }
}

#[test]
fn a_handler_that_waits_keeps_its_frame_until_it_answers() {
    let (mut guest, object) = guest(&[(DLL, LIST, 5, |env| {
        if env.arg(1) == 0 {
            fill(env, 2);
            return Outcome::Return(7);
        }
        // Waits again before it answers.
        block(|_| {
            block(|env| {
                fill(env, 1);
                Outcome::Return(6)
            })
        })
    })]);
    // The threads of a 64-bit process are none of the machine's contexts.
    assert!(guest.env().sys.contexts.is_empty());
    let list = |format: u32, at: u64| args![object, format, 0u32, at, at + 8].to_vec();
    let (waiting, other) = (DATA, DATA + 0x100);
    for at in [waiting, other] {
        guest.put(at, [JUNK; 32]);
        guest.put(at, 3u32);
    }
    let mut outcome = guest.outcome(DLL, LIST, &list(1, waiting));
    for _ in 0..2 {
        let Some(Outcome::Block { then, wait, .. }) = outcome else {
            panic!("the wait is the machine's to carry out");
        };
        assert!(matches!(wait, Wait::Until(1)));
        // Another thread's call in the meantime.
        let first = guest.state.clone();
        assert_eq!(guest.call(DLL, LIST, &list(0, other)), 7);
        guest.state = first;
        assert_eq!(guest.get::<[u32; 2]>(waiting + 8), [JUNK; 2]);
        assert!(!idle(&guest.env()));

        let resumed = then(&mut guest.env(), Resume::Returned(0));
        outcome = settle(&mut guest, resumed);
    }
    assert!(outcome.is_none());
    assert_eq!(guest.state.regs[Gpr::Rax as usize], 6);
    for (at, word) in [(waiting, 1), (other, 2)] {
        let words = guest.get::<[u32; 24]>(at + 8);
        let expected = (&[word; 21][..], &[JUNK; 3][..]);
        assert_eq!((&words[..21], &words[21..]), expected);
    }
    assert!(idle(&guest.env()));
}

#[test]
fn calls_that_end_early_leave_nothing_behind() {
    let (mut guest, object) = guest(&[(DLL, LIST, 5, |env| match env.arg(1) {
        0 => {
            fill(env, 1);
            Outcome::Return(0)
        }
        1 => panic!("a handler's own mistake"),
        2 => Outcome::Fail("a handler's own fault".into()),
        _ => block(|_| panic!("a cancelled wait goes on")),
    })]);
    guest.put(DATA, 1u32);
    let list = |format: u32| args![object, format, 0u32, DATA, DATA + 8].to_vec();
    let esp = guest.env().cpu.reg(Reg::Esp);
    let check = |guest: &mut Guest| {
        assert!(idle(&guest.env()));
        assert_eq!(guest.env().cpu.reg(Reg::Esp), esp);
        // The caller has its memory back, and the next call its answer.
        assert_eq!(guest.call(DLL, LIST, &list(0)), 0);
        assert_eq!(guest.get::<u32>(DATA + 8), 1);
    };
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| ()));
    let call = AssertUnwindSafe(|| drop(guest.outcome(DLL, LIST, &list(1))));
    let panicked = catch_unwind(call).is_err();
    std::panic::set_hook(hook);
    assert!(panicked);
    check(&mut guest);
    let failed = guest.outcome(DLL, LIST, &list(2));
    assert!(matches!(failed, Some(Outcome::Fail(_))));
    check(&mut guest);
    // A machine that ends a thread drops what it waits for.
    let waiting = guest.outcome(DLL, LIST, &list(3));
    assert!(matches!(waiting, Some(Outcome::Block { .. })));
    assert!(!idle(&guest.env()));
    drop(waiting);
    check(&mut guest);
}

/// Call the callback until it answers zero, and count the calls.
fn enumerate(env: &mut Env<'_>) -> Outcome {
    fn next(env: &mut Env<'_>, calls: u32) -> Outcome {
        let (code, context) = (env.arg(0), env.arg(1));
        Outcome::call(code, [0, 0, 0, context], move |env, resume| {
            match resume.value() {
                0 => Outcome::Return(calls),
                _ => next(env, calls + 1),
            }
        })
    }
    next(env, 1)
}

const SOUND: &str = "dsound.dll";
const ENUMERATE: &str = "DirectSoundEnumerateA";

fn context(depth: u64) -> u64 {
    0x7fff_0000_0000 + depth
}

fn start(guest: &mut Guest, depth: u64) {
    let outcome = guest.outcome(SOUND, ENUMERATE, args![CALLBACK, context(depth)]);
    assert!(outcome.is_none());
    let (code, given) = guest.entered_code();
    assert_eq!((code, given[3]), (CALLBACK, context(depth)));
}

#[test]
fn callbacks_can_call_back_and_can_be_left_for_good() {
    let (mut guest, object) = guest(&[
        (SOUND, ENUMERATE, 2, enumerate),
        (DLL, LIST, 5, |env| {
            fill(env, 3);
            Outcome::Return(0)
        }),
    ]);
    start(&mut guest, 0);
    guest.within(|guest| {
        guest.put(DATA, 1u32);
        let list = args![object, 0u32, 0u32, DATA, DATA + 8];
        assert_eq!(guest.call(DLL, LIST, list), 0);
        assert_eq!(guest.get::<u32>(DATA + 8), 3);
        start(guest, 1);
        assert_eq!(guest.answer(1), None);
        assert_eq!(guest.answer(0), Some(2));
    });
    assert_eq!(guest.answer(1), None);
    let (_, given) = guest.entered_code();
    assert_eq!(given[3], context(0));
    // The guest leaves the callback as `longjmp` does, and calls again.
    start(&mut guest, 2);
    assert_eq!(guest.env().ext.get::<Bridge>().pending.len(), 1);
    assert_eq!(guest.answer(0), Some(1));
    assert!(idle(&guest.env()));
}

// spec: A64-CALL-6
#[test]
fn methods_with_code_of_their_own_are_entered_there() {
    let count: Handler = |_| Outcome::Return(6);
    let (mut guest, _) = guest(&[(DLL, STORE, 4, count), (DLL, KEEP, 3, count)]);
    guest.direct = Some((KEEP, CALLBACK));
    let object = guest.object(DLL, &[STORE, KEEP]);
    let table = guest.get::<u64>(object);
    let [store, keep] = guest.get::<[u64; 2]>(table);
    assert_eq!(keep, CALLBACK);
    assert_ne!(store, CALLBACK);
    // The other goes through its stub, which names it.
    assert_eq!(guest.method(object, 0, args![0u64, 0u32, 0u64]), 6);
}

// spec: A64-CALL-6, NAT-BODY-6
#[test]
fn only_a_methods_own_call_is_for_its_faster_form() {
    use crate::win64::is_own_call;
    let (mut guest, _) = guest(&[(SOUND, ENUMERATE, 2, enumerate)]);
    let object = guest.object(SOUND, &[ENUMERATE]);
    // A stub leads to the entry the process first called, for another method.
    guest.arrive(object, 0, args![object, 0u64]);
    assert!(!is_own_call(&guest.state));
    // So does the return of a callback, whichever method asked for it.
    start(&mut guest, 0);
    let returned = guest.state.regs[Gpr::Rsp as usize] + 8;
    let mut state = guest.state.clone();
    state.regs[Gpr::Rsp as usize] = returned;
    assert!(!is_own_call(&state));
    state.regs[Gpr::Rsp as usize] = returned - 8;
    assert!(is_own_call(&state));
}

// spec: A64-CALL-6
#[test]
fn a_thread_that_ends_takes_its_callbacks_along() {
    let (mut guest, _) = guest(&[(SOUND, ENUMERATE, 2, enumerate)]);
    start(&mut guest, 0);
    let teb = guest.state.gs_base;
    let ext = guest.env().ext;
    crate::win64::abandon(ext, teb + 0x2000);
    assert_eq!(ext.get::<Bridge>().pending.len(), 1);
    crate::win64::abandon(ext, teb);
    assert!(idle(&guest.env()));
}

#[test]
fn guest_code_sees_what_was_written_and_the_handler_what_it_changed() {
    let (mut guest, _) = guest(&[(SOUND, "GetDeviceID", 2, |env| {
        let (guid, output) = (env.arg(0), env.arg(1));
        env.cpu.write_u32(output, 1).unwrap();
        // The AddRef of an interface a front has.
        let realm = realm(env);
        let proxy = realm.proxies.borrow_mut().retain(DATA + 0x40).unwrap();
        let method = realm.proxies.borrow().base + Proxies::METHODS + 4;
        Outcome::call(method, [proxy], move |env, _| {
            // Only what is written now replaces what the guest left.
            env.cpu.write_u32(output + 4, 9).unwrap();
            Outcome::Return(env.cpu.read_u32(guid).unwrap())
        })
    })]);
    let vtable = GuestPtr64::new(DATA + 0x60);
    let counter = GuestPtr64::default();
    guest.put(DATA + 0x40, Header64 { vtable, counter });
    guest.put(DATA + 0x60, [0, CALLBACK, 0]);
    guest.put(DATA, [5u32, 0, 0, 0]);
    guest.put(DATA + 0x20, [JUNK; 4]);
    let call = args![DATA, DATA + 0x20];
    assert!(guest.outcome(SOUND, "GetDeviceID", call).is_none());
    assert_eq!(guest.entered_code().0, CALLBACK);
    assert_eq!(guest.get::<[u32; 2]>(DATA + 0x20), [1, JUNK]);
    guest.put(DATA, 6u32);
    guest.put(DATA + 0x20, [2, 3, 4, 5u32]);
    assert_eq!(guest.answer(1), Some(6));
    assert_eq!(guest.get::<[u32; 4]>(DATA + 0x20), [2, 9, 4, 5]);
}

#[test]
fn calls_of_the_machines_own_code_keep_the_frame() {
    const PLACEMENT: u32 = 0x7e00_1234;
    let (mut guest, object) = guest(&[(DLL, LIST, 5, |_| {
        Outcome::call(PLACEMENT, [7], |env, resume| {
            let value = resume.value();
            // And once more, from a continuation.
            fill(env, value);
            Outcome::call(PLACEMENT, [8], move |env, resume| {
                fill(env, value + resume.value());
                Outcome::Return(env.arg(1))
            })
        })
    })]);
    guest.put(DATA, 1u32);
    let list = args![object, 0x55u32, 0u32, DATA, DATA + 8];
    let mut outcome = guest.outcome(DLL, LIST, list);
    for (passed, answer) in [(7, 10), (8, 20)] {
        let Some(Outcome::Call {
            target, args, then, ..
        }) = outcome
        else {
            panic!("the call is the machine's to carry out");
        };
        assert_eq!((target, &args[..]), (PLACEMENT, &[passed][..]));
        assert!(!idle(&guest.env()));
        let resumed = then(&mut guest.env(), Resume::Returned(answer));
        outcome = settle(&mut guest, resumed);
    }
    assert!(outcome.is_none());
    assert_eq!(guest.state.regs[Gpr::Rax as usize], 0x55);
    assert_eq!(guest.get::<u32>(DATA + 8), 30);
    assert!(idle(&guest.env()));
}

#[test]
fn arrays_of_any_size_are_reached_where_they_lie() {
    const PLACE: u64 = 0x3_0000_0000;
    const BYTES: u32 = 2 * ARENA;
    let (mut guest, object) = guest(&[(DLL, STORE, 4, |env| {
        let last = env.arg(3) + env.arg(2) - 4;
        // Nothing of the machine's own is as large.
        assert!(env.sys.vm.region(last).is_none());
        Outcome::Return(env.cpu.read_u32(last).unwrap())
    })]);
    // Only the last page is there to read.
    let page = PLACE + u64::from(BYTES) - 0x1000;
    guest.space.map_zeroed(page, 0x1000, WRITABLE).unwrap();
    guest.put(page + 0xffc, 0x1234_5678u32);
    for _ in 0..3 {
        let store = args![object, DATA, BYTES, PLACE];
        assert_eq!(guest.call(DLL, STORE, store), 0x1234_5678);
        assert!(idle(&guest.env()));
    }
}

#[test]
fn memory_out_of_reach_is_refused_before_anything_changes() {
    /// How often the method went through.
    struct Done(u32);
    let (mut guest, object) = guest(&[
        (DLL, STORE, 4, |env| {
            let mut byte = [0];
            let read = |at| env.cpu.read(at, &mut byte).is_ok();
            Outcome::Return(match env.arg(3) {
                0 => 2,
                at => [at, at.wrapping_add(env.arg(2) - 1)]
                    .map(read)
                    .into_iter()
                    .map(u32::from)
                    .sum(),
            })
        }),
        (DLL, LIST, 5, |env| {
            if env.cpu.write_u32(env.arg(4), 4).is_err() {
                return Outcome::Return(INVALID);
            }
            env.ext.get_mut::<Done>().0 += 1;
            Outcome::Return(0)
        }),
    ]);
    guest.env().ext.insert(Done(0));
    for (bytes, at, readable) in [
        (4u32, 0u64, 2u32),
        (4, DATA, 2),
        (4, UNMAPPED - 3, 1),
        (4, u64::MAX - 1, 0),
        (4, 1 << 47, 0),
        // No array is this long, so no part of it is one's.
        (u32::MAX, DATA, 0),
    ] {
        let store = args![object, DATA, bytes, at];
        assert_eq!(
            guest.call(DLL, STORE, store),
            readable,
            "{bytes} at {at:#x}"
        );
    }

    guest.put(DATA, 1u32);
    // What is only readable is told from what is writable, even where the call
    // would leave it as it was.
    guest.put(DATA + 0x1000, 4u32);
    let page = DATA + 0x1000;
    guest.space.protect(page, 0x1000, READABLE).unwrap();
    let list = |at: u64| args![object, 0u32, 0u32, DATA, at].to_vec();
    assert_eq!(guest.call(DLL, LIST, &list(page)), INVALID);
    assert_eq!(guest.env().ext.get::<Done>().0, 0);
    assert_eq!(guest.call(DLL, LIST, &list(DATA + 8)), 0);
    assert_eq!(guest.env().ext.get::<Done>().0, 1);
}

#[test]
fn a_receiver_that_is_no_such_interface_never_reaches_the_handler() {
    let (mut guest, object) = guest(&[
        (DLL, LIST, 5, |_| panic!("called on nothing")),
        (DLL, "IDXGIOutput6::Release", 1, |_| {
            panic!("released nothing")
        }),
        (DLL, STORE, 4, |_| Outcome::Return(0)),
    ]);
    // An interface without the first two, and one that is gone.
    let other = guest.object(DLL, &[STORE]);
    let stale = guest.object(DLL, &[LIST]);
    assert!(realm(&guest.env()).interfaces().free(stale as u32));
    for this in [0, other, stale, object | 1 << 32, object + 4, DATA] {
        let list = args![this, 0u32, 0u32, UNMAPPED, UNMAPPED];
        assert_eq!(guest.call(DLL, LIST, list), INVALID, "{this:#x}");
        let release = "IDXGIOutput6::Release";
        assert_eq!(guest.call(DLL, release, args![this]), 0, "{this:#x}");
    }
    for this in [object, other] {
        let store = args![this, 0u64, 0u32, 0u64];
        assert_eq!(guest.call(DLL, STORE, store), 0);
    }
}

#[test]
fn a_call_without_room_runs_nothing_and_takes_nothing() {
    let (mut guest, object) = guest(&[
        (SOUND, ENUMERATE, 2, enumerate),
        (DLL, STORE, 4, |_| Outcome::Return(0)),
    ]);
    // Leave the machine room for the frames and not for the proxies too.
    let store = args![object, DATA, 4u32, DATA];
    let env = guest.env();
    let hole = env.sys.vm.alloc(env.cpu, ARENA, Prot::RW).unwrap();
    let mut filled = Vec::new();
    for size in [0x1000_0000, 0x10_0000, 0x1_0000] {
        while let Some(at) = env.sys.vm.reserve(size) {
            filled.push(at);
        }
    }
    env.sys.vm.free(env.cpu, hole).unwrap();
    for _ in 0..2 {
        assert_eq!(guest.call(DLL, STORE, store), OUT_OF_MEMORY);
        let env = guest.env();
        let again = env.sys.vm.alloc(env.cpu, ARENA, Prot::RW);
        assert_eq!(again.unwrap(), hole, "the frames' room was given back");
        env.sys.vm.free(env.cpu, hole).unwrap();
    }
    let env = guest.env();
    for at in filled {
        env.sys.vm.free(env.cpu, at).unwrap();
    }
    assert_eq!(guest.call(DLL, STORE, store), 0);

    // Calls within calls run out of frames in time to say so.
    fn nest(guest: &mut Guest, depth: u64) -> u64 {
        let outcome = guest.outcome(SOUND, ENUMERATE, args![CALLBACK, context(depth)]);
        assert!(outcome.is_none());
        if guest.state.rip != CALLBACK {
            let answer = guest.state.regs[Gpr::Rax as usize];
            assert_eq!(answer, u64::from(OUT_OF_MEMORY));
            return depth;
        }
        let reached = guest.within(|guest| nest(guest, depth + 1));
        assert_eq!(guest.answer(0), Some(1));
        reached
    }
    let low = {
        let env = guest.env();
        env.ext.get::<Bridge>().arena + HANDLER_STACK
    };
    // Most of the arena is another call's.
    let env = guest.env();
    let held = env.ext.get_mut::<Bridge>().hold(low + 0x40);
    assert_eq!(nest(&mut guest, 0), 4);
    drop(held);
    assert!(idle(&guest.env()));
}

#[test]
fn interfaces_of_the_guest_take_room_only_while_they_are_used() {
    let (mut guest, object) = guest(&[(DLL, KEEP, 3, |env| {
        let realm = realm(env);
        let real = realm.proxies.borrow().real(env.arg(2));
        Outcome::Return(real.unwrap() as u32)
    })]);
    let keep = |interface: u64| args![object, DATA, interface].to_vec();
    let place = |index: usize| 0x7000_0000_0000 + 8 * index as u64;
    // More than there are proxies, one after the other.
    for index in 0..Proxies::COUNT + 100 {
        let interface = place(index);
        assert_eq!(guest.call(DLL, KEEP, &keep(interface)), interface as u32);
    }
    let proxies = realm(&guest.env()).proxies.clone();
    assert_eq!(proxies.borrow().slots.len(), 2, "one is null's");
    // As many as there are, all of which the front refers to.
    let taken: Vec<_> = (0..Proxies::COUNT - 1)
        .map(|index| proxies.borrow_mut().retain(place(index)).unwrap())
        .collect();
    let next = place(Proxies::COUNT);
    assert_eq!(guest.call(DLL, KEEP, &keep(next)), OUT_OF_MEMORY);
    assert_eq!(guest.call(DLL, KEEP, &keep(place(3))), place(3) as u32);
    proxies.borrow_mut().release(taken[5]);
    assert_eq!(guest.call(DLL, KEEP, &keep(next)), next as u32);
}

#[test]
fn a_thread_without_a_context_can_wait_and_submit_frames() {
    struct Display;
    impl adv_machine::frame_spin::FramePacer for Display {
        fn until_vsync(&self) -> Option<std::time::Duration> {
            Some(std::time::Duration::from_millis(1))
        }
        fn input_held(&self) -> bool {
            false
        }
    }
    let (mut guest, object) = guest(&[(DLL, LIST, 5, |env| {
        crate::win64::submitted_frame(env.sys);
        crate::win64::keep_exact_deadline(env.sys);
        let until = env.sys.clock.now_us() + 1234;
        Outcome::block_then_return(Wait::Until(until), 3)
    })]);
    let sys = guest.env().sys;
    sys.set_frame_pacer(Some(std::sync::Arc::new(Display)), None);
    sys.paces_frames = true;
    assert!(sys.contexts.is_empty());
    let start = sys.clock.now_us();
    let outcome = guest.outcome(DLL, LIST, args![object, 0u32, 0u32, 0u64, 0u64]);
    // The wait itself tells the exact time, for whoever schedules the thread.
    let Some(Outcome::Block { wait, then, .. }) = outcome else {
        panic!("the wait is the machine's to carry out");
    };
    assert!(matches!(wait, Wait::Until(at) if at == start + 1234));
    let resume = Resume::Woke(adv_machine::WakeReason::Timeout);
    let resumed = then(&mut guest.env(), resume);
    assert!(settle(&mut guest, resumed).is_none());
    assert_eq!(guest.state.regs[Gpr::Rax as usize], 3);
}

#[test]
fn objects_are_there_while_the_call_that_made_them_waits() {
    use crate::win64::realm;
    /// The interfaces a method made.
    struct Made(Vec<u32>);
    let (mut guest, object) = guest(&[(DLL, STORE, 4, |env| {
        let own = env.cpu.read_u32(env.arg(0)).unwrap();
        for _ in 0..2 {
            let key = super::super::interfaces(env.ext).unwrap().alloc().unwrap();
            env.cpu.write_u32(key, own).unwrap();
            env.ext.get_mut::<Made>().0.push(key);
        }
        block(|_| Outcome::Return(7))
    })]);
    guest.env().ext.insert(Made(Vec::new()));
    let table = guest.get::<[u64; 2]>(object);
    let store = args![object, 0u64, 0u32, 0u64];
    let outcome = guest.outcome(DLL, STORE, store);
    let Some(Outcome::Block { then, .. }) = outcome else {
        panic!("the method waits");
    };
    let made = guest.env().ext.get::<Made>().0.clone();
    for key in made {
        assert_eq!(guest.get::<[u64; 2]>(key.into()), table);
    }
    let woken = adv_machine::Resume::Woke(adv_machine::WakeReason::Timeout);
    let resumed = then(&mut guest.env(), woken);
    assert!(settle(&mut guest, resumed).is_none());

    // Those a call cannot show are still to be shown by the next.
    let made = std::mem::take(&mut guest.env().ext.get_mut::<Made>().0);
    let page = u64::from(made[1]) & !0xfff;
    guest.space.protect(page, 0x1000, READABLE).unwrap();
    let failed = guest.outcome(DLL, STORE, store);
    assert!(matches!(failed, Some(Outcome::Fail(_))));
    let made = guest.env().ext.get::<Made>().0.clone();
    assert_eq!(made.len(), 2);
    assert_ne!(guest.get::<[u64; 2]>(made[0].into()), table);
    guest.space.protect(page, 0x1000, WRITABLE).unwrap();
    realm::publish(&mut guest).unwrap();
    for key in made {
        assert_eq!(guest.get::<[u64; 2]>(key.into()), table);
    }
}
