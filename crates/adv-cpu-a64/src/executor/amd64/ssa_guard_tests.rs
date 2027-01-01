//! Optimizer forms whose addresses only the loop itself computes. They check
//! their accesses, take real host faults, and leave the rest to the ordinary
//! code. The interpreter runs beside each of them.
use super::ssa_front_tests::{arithmetic, decoded_at, lanes, typical};
use super::ssa_run_tests::{
    DATA, G, Pair, SIZE, SP, compiled, control, executor, executor_in, iteration,
};
use super::ssa_tests::Random;
use super::{Amd64Executor, abi, fault, ssa, tier2::HOT};
use crate::{asm::Asm, cache::CodeCache, encode as a, translate::opt};
use adv_cpu_core::{
    HostFeatures,
    amd64::{Access, Amd64State, Exit64, FaultKind64, GuestVa, Permissions, Prot, SparseMemory},
    fault_recovery,
    shared_memory::SharedAllocation,
};
use std::collections::BTreeMap;

/// Adds EAX to three slots, which makes a form worth its checks:
/// add [rsp+8],eax; add [rsp+16],eax; add [rsp+24],eax.
const SLOTS: [u8; 12] = [
    0x01, 0x44, 0x24, 0x08, 0x01, 0x44, 0x24, 0x10, 0x01, 0x44, 0x24, 0x18,
];
/// Counts bytes: movzx eax,byte [rsi+rcx-1]; add dword [rdi+rax*4],1;
/// [`SLOTS`]; dec rcx; jne.
const TALLY: &[u8] = &[
    0x0f, 0xb6, 0x44, 0x0e, 0xff, 0x83, 0x04, 0x87, 0x01, 0x01, 0x44, 0x24, 0x08, 0x01, 0x44, 0x24,
    0x10, 0x01, 0x44, 0x24, 0x18, 0x48, 0xff, 0xc9, 0x75, 0xe6,
];
const COUNT: u64 = 7;
/// The table of [`TALLY`], in the middle of two pages.
const TABLE: u64 = DATA + 0x4e00;
/// The page with its upper half.
const UPPER: u64 = DATA + 0x5000;

/// `odd` is the only byte that counts in the upper page, at trip `at`.
fn tally(trips: u64, at: u64, odd: u8) -> impl Fn(&mut Amd64Executor) {
    move |e| {
        let mut bytes: Vec<u8> = (0..0x3000u32).map(|n| (n * 7 % 128) as u8).collect();
        bytes[(trips - at) as usize] = odd;
        e.memory.write(DATA, &bytes).unwrap();
        e.state.regs[1] = trips;
        e.state.regs[6] = DATA;
        e.state.regs[7] = TABLE;
    }
}

/// A loop of `body` and [`SLOTS`] that counts RCX down.
fn around(body: &[u8]) -> Vec<u8> {
    let mut code = [body, &SLOTS, &[0x48, 0xff, 0xc9, 0x75]].concat();
    code.push((code.len() as u8 + 1).wrapping_neg());
    code
}

fn both(pair: &mut Pair, change: impl Fn(&mut Amd64Executor)) {
    for e in [&mut pair.native, &mut pair.oracle] {
        change(e);
    }
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn an_iteration_with_guards_is_only_its_work() {
    let form = compiled(TALLY, HostFeatures::get()).unwrap();
    let words = iteration(&form.words);
    let mut accesses = 0;
    for &w in words {
        if w >> 25 & 0b0101 == 0b0100 {
            // [x27, xM], neither extended nor scaled
            assert_eq!(w & 0x3b20_fc00, 0x3820_6800, "{w:08x}");
            assert_eq!(w >> 5 & 31, 27, "{w:08x}");
            accesses += 1;
        }
    }
    // The slots live in registers. The table's address is checked once.
    assert_eq!(accesses, 3);
    let checks = words.iter().filter(|&&w| w >> 24 == 0xb5).count();
    assert!(checks <= 3, "{checks}");
    assert!(words.len() <= 40, "{}: {words:08x?}", words.len());
    // Every access can fault, and each names its own register.
    let sites = form.sites.iter().filter(|site| {
        let word = form.words[site.offset / 4];
        assert!(site.tlb_rip.is_none() && site.checked.is_none());
        assert!(site.resume.is_multiple_of(4) && site.resume / 4 < form.words.len());
        assert_eq!(1 << (word >> 30), site.width);
        matches!(site.address, abi::Address::Indexed(r) if r.number() == word >> 16 & 31)
    });
    assert!(sites.count() >= 3);
    assert!(form.sites.is_sorted_by_key(|site| site.offset));
}

// spec: A64-OPT-6, A64-AMD64-3, A64-CTL-7
#[test]
fn a_guarded_loop_runs_without_a_fault() {
    let mut pair = Pair::new(TALLY, tally(9000, 1, 3));
    let mut trips = 0;
    // The guarded form takes the raw budget even when the last whole
    // iteration ends below the admission threshold.
    for fuel in [4200 + COUNT - 1, 4201, 4200, 2048] {
        assert_eq!(pair.native.dispatch(fuel), None);
        assert_eq!(pair.native.code.native.reused_proof(G), trips != 0);
        trips += fuel / COUNT;
        pair.retire(fuel / COUNT * COUNT, "slice");
        assert_eq!(pair.native.optimized_iterations(), trips);
    }
    // Less than the form is worth goes to the ordinary body.
    assert_eq!(pair.native.dispatch(1400), None);
    pair.retire(1400, "ordinary");
    assert_eq!(pair.native.optimized_loop_runs(), 4);
    pair.finish(None, "end");
    let e = &pair.native;
    assert!(e.optimized_loop_runs() > 4);
    assert_eq!((e.optimized_recoveries(), e.code.native.faults), (0, 0));
    assert_eq!(pair.fallbacks(), 0);
}

/// What the upper page of the table becomes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Backing {
    Unmapped,
    None,
    ReadOnly,
    Shared,
    Copied,
    /// Copied storage that the guest has written.
    Detached,
    Device,
    Watched,
}

const BACKINGS: [Backing; 8] = [
    Backing::Unmapped,
    Backing::None,
    Backing::ReadOnly,
    Backing::Shared,
    Backing::Copied,
    Backing::Detached,
    Backing::Device,
    Backing::Watched,
];

/// Replaces a page of the data.
fn back(e: &mut Amd64Executor, page: u64, backing: Backing) {
    let m = &mut e.memory;
    let mut old = [0; 4096];
    m.read(page, &mut old).unwrap();
    match backing {
        Backing::None => return m.protect(page, 4096, Permissions::default()).unwrap(),
        Backing::ReadOnly => return m.protect(page, 4096, Prot::READ.into()).unwrap(),
        // int3 beyond the table
        Backing::Watched => {
            m.write(page + 0xf00, &[0xcc]).unwrap();
            m.protect(page, 4096, Prot::RWX.into()).unwrap();
            m.watch_code(page + 0xf00, 1);
            return;
        }
        _ => m.unmap(page, 4096).unwrap(),
    }
    let rw = Prot::RW.into();
    match backing {
        Backing::Shared => drop(m.map_shared(page, 4096, rw).unwrap()),
        Backing::Copied | Backing::Detached => {
            let storage = SharedAllocation::new(4096).unwrap();
            storage.store_bytes(0, &old);
            m.map_copy_on_write(page, 4096, rw, storage).unwrap();
        }
        Backing::Device => {
            let pages = Box::leak(vec![0u64; 512].into_boxed_slice());
            let bytes = std::ptr::NonNull::slice_from_raw_parts(
                std::ptr::NonNull::from(&mut *pages).cast(),
                4096,
            );
            // SAFETY: the leaked words live on, and only this memory uses them.
            unsafe { m.map_device(page, rw, bytes, Box::new(())) }.unwrap();
        }
        _ => {}
    }
    if matches!(
        backing,
        Backing::Shared | Backing::Detached | Backing::Device
    ) {
        m.write(page, &old).unwrap();
    }
}

// spec: A64-AMD64-2, A64-OPT-6
#[test]
fn a_partially_mapped_lookup_still_uses_the_guarded_loop() {
    // A full byte index reaches past the last mapped host page.
    let code = around(&[0x0f, 0xb6, 0x44, 0x0e, 0xff, 0x8b, 0x04, 0x87]);
    for index in [1, 255] {
        let mut pair = Pair::new(&code, |e| {
            tally(9000, 512, index)(e);
            e.state.regs[7] = DATA + SIZE - 128 * 4;
        });
        let exit = pair.finish(None, "partially mapped table");
        if index < 128 {
            assert_eq!(exit, None);
            assert_eq!(pair.native.optimized_iterations(), 9000);
        } else {
            assert!(matches!(exit, Some(Exit64::Fault(_))));
            assert_eq!(pair.native.optimized_recoveries(), 1);
        }
    }
}

// spec: A64-AMD64-2, A64-OPT-6
#[test]
fn a_table_read_lease_does_not_cover_the_write_at_the_same_address() {
    // TALLY without stack slots. The table read is bounded, but the
    // read-modify-write still needs a writable page.
    let code = [&TALLY[..9], &[0x48, 0xff, 0xc9, 0x75, 0xf2]].concat();
    let form = compiled(&code, HostFeatures::get()).unwrap();
    assert_eq!(form.sites.len(), 1);
    let mut pair = Pair::new(&code, tally(1000, 700, 255));
    both(&mut pair, |e| back(e, UPPER, Backing::ReadOnly));
    let Some(Exit64::Fault(fault)) = pair.finish(None, "write") else {
        panic!("a read-only table entry");
    };
    assert_eq!(fault.rip, GuestVa(G + 5));
    assert_eq!(fault.kind, FaultKind64::Write(GuestVa(TABLE + 4 * 255)));
    assert_eq!(pair.native.optimized_recoveries(), 1);
}

// spec: A64-OPT-6, A64-MEM-14, A64-AMD64-1, A64-AMD64-2
#[test]
fn a_page_outside_the_direct_view_faults_into_the_ordinary_code() {
    for backing in BACKINGS {
        // At the first access of the slice, and long after.
        for at in [1, 1500] {
            let what = format!("{backing:?} at {at}");
            let mut pair = Pair::new(TALLY, tally(3000, at, 200));
            both(&mut pair, |e| back(e, UPPER, backing));
            let exit = pair.finish(None, &what);
            let address = GuestVa(TABLE + 4 * 200);
            let expected = match backing {
                Backing::Unmapped | Backing::None => Some(FaultKind64::Read(address)),
                Backing::ReadOnly => Some(FaultKind64::Write(address)),
                _ => None,
            };
            let got = exit.map(|exit| match exit {
                Exit64::Fault(fault) => (fault.rip, fault.kind),
                other => panic!("{what}: {other:?}"),
            });
            assert_eq!(got, expected.map(|kind| (GuestVa(G + 5), kind)), "{what}");
            let e = &pair.native;
            assert_eq!(e.optimized_recoveries(), 1, "{what}");
            assert!(e.code.native.faults > 0, "{what}");
            // Only the instruction that faults is the interpreter's.
            assert!(pair.fallbacks() <= u64::from(exit.is_some()), "{what}");
        }
    }
}

// spec: A64-OPT-6, A64-AMD64-2
#[test]
fn an_address_outside_the_aperture_never_reaches_the_host() {
    // The odd byte's place is far above, just before, or just behind it.
    let far = 0x7_0000_0000;
    for place in [far, G - 4096, G + (1 << 20)] {
        // mov rax,[rsi+rcx*8-8]; add [rax],rcx
        let code = around(&[0x48, 0x8b, 0x44, 0xce, 0xf8, 0x48, 0x01, 0x08]);
        let mut pair = Pair::new(&code, |e| {
            let words = (0..1000u64).flat_map(|n| (DATA + 0x4200 + n % 64 * 8).to_le_bytes());
            let words: Vec<u8> = words.collect();
            e.memory.write(DATA, &words).unwrap();
            e.state.regs[1] = 1000;
            e.state.regs[6] = DATA;
        });
        both(&mut pair, |e| {
            e.memory.map_zeroed(place, 4096, Prot::RW.into()).unwrap();
            e.memory
                .write(DATA + 8 * 300, &(place + 16).to_le_bytes())
                .unwrap();
        });
        pair.finish(None, "outside");
        assert_eq!(pair.native.optimized_recoveries(), 1);
        assert_eq!(pair.fallbacks(), 0);
        let mut value = [0; 8];
        pair.native.memory.read(place + 16, &mut value).unwrap();
        assert_eq!(u64::from_le_bytes(value), 301);
    }
}

/// A word on the process's initial stack. Linux keeps that stack above its
/// mappings, which hold the aperture and may hold this thread's stack and
/// heap below it.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn initial_stack() -> *const u64 {
    // SAFETY: AT_RANDOM names 16 bytes there, so an aligned word fits.
    let random = unsafe { libc::getauxval(libc::AT_RANDOM) } as usize;
    std::ptr::with_exposed_provenance(random.next_multiple_of(8))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn initial_stack() -> *const u64 {
    std::ptr::null()
}

// spec: A64-OPT-6, A64-AMD64-2
#[test]
fn a_host_address_behind_the_aperture_is_not_the_guests() {
    // mov rax,[rsi+rcx*8-8]; add [rax],rcx
    let code = around(&[0x48, 0x8b, 0x44, 0xce, 0xf8, 0x48, 0x01, 0x08]);
    let mut pair = Pair::new(&code, |e| {
        let words = [DATA + 0x4000; 1000].map(u64::to_le_bytes);
        e.memory.write(DATA, words.as_flattened()).unwrap();
        e.state.regs[1] = 1000;
        e.state.regs[6] = DATA;
    });
    // Memory of this process, at the guest address that would reach it.
    let grant = [(DATA..DATA + 1, Access::Read)];
    // SAFETY: only the number is used.
    let base = unsafe { pair.native.memory.with_direct_lease(&grant, |base| base) }.unwrap();
    let (stack, heap) = ([0x55u64; 4], vec![0x55u64; 4]);
    let host = [stack.as_ptr(), heap.as_ptr(), initial_stack()]
        .into_iter()
        .find(|h| h.addr() > base.wrapping_add(DATA as usize));
    let host = std::hint::black_box(host.expect("memory above the aperture"));
    // SAFETY: each candidate is an aligned, initialized word that outlives the test.
    let word = || unsafe { host.read_volatile() };
    let before = word();
    let place = host.addr().wrapping_sub(base) as u64;
    both(&mut pair, |e| {
        e.memory
            .write(DATA + 8 * 300, &place.to_le_bytes())
            .unwrap();
    });
    let Some(Exit64::Fault(fault)) = pair.finish(None, "host") else {
        panic!("the guest has nothing there");
    };
    assert_eq!(fault.rip, GuestVa(G + 5));
    assert_eq!(fault.kind, FaultKind64::Read(GuestVa(place)));
    assert_eq!(pair.native.optimized_recoveries(), 1);
    // The check failed, not the access.
    assert_eq!(pair.native.code.native.faults, 0);
    assert_eq!(word(), before);
}

// spec: A64-OPT-5, A64-OPT-6
#[test]
fn a_store_across_pages_writes_both_or_neither() {
    // mov rax,[rsi+rcx*8-8]; mov [rax],rcx
    let code = around(&[0x48, 0x8b, 0x44, 0xce, 0xf8, 0x48, 0x89, 0x08]);
    for closed in [false, true] {
        let mut pair = Pair::new(&code, |e| {
            let words = (0..1000u64).flat_map(|n| (DATA + 0x4200 + n % 64 * 8).to_le_bytes());
            let words: Vec<u8> = words.collect();
            e.memory.write(DATA, &words).unwrap();
            e.memory
                .write(DATA + 8 * 300, &(UPPER - 3).to_le_bytes())
                .unwrap();
            e.state.regs[1] = 1000;
            e.state.regs[6] = DATA;
        });
        if closed {
            both(&mut pair, |e| back(e, UPPER, Backing::ReadOnly));
        }
        let exit = pair.finish(None, "crossing");
        assert_eq!(exit.is_some(), closed);
        assert_eq!(pair.native.optimized_recoveries(), 1);
        let mut value = [0; 3];
        pair.native.memory.read(UPPER - 3, &mut value).unwrap();
        assert_eq!(value, if closed { [0; 3] } else { [0x2d, 1, 0] });
    }
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn an_access_to_a_promoted_slot_leaves_the_form() {
    // The table's upper entry is the slot itself, or a byte of it.
    for near in [0, 4, 1] {
        let mut pair = Pair::new(TALLY, |e| {
            tally(3000, 700, 200)(e);
            e.state.regs[4] = TABLE + 4 * 200 - 8 + near;
        });
        pair.finish(None, &format!("{near}"));
        assert_eq!(pair.native.optimized_recoveries(), 1);
        assert_eq!(pair.native.code.native.faults, 0);
        assert_eq!(pair.fallbacks(), 0);
    }
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn an_access_that_ends_in_the_first_slot_leaves_the_form() {
    // mov rax,[rsi+rcx*8-8]; add [rax],rcx, then four qword slots, whose
    // span alone is a power of two: add [rsp+8*n],rcx; dec rcx; jne
    let mut code = vec![0x48, 0x8b, 0x44, 0xce, 0xf8, 0x48, 0x01, 0x08];
    for n in 1..5 {
        code.extend([0x48, 0x01, 0x4c, 0x24, 8 * n]);
    }
    code.extend([0x48, 0xff, 0xc9, 0x75]);
    code.push((code.len() as u8 + 1).wrapping_neg());
    for place in [SP + 1, SP + 4, SP + 7] {
        let mut pair = Pair::new(&code, |e| {
            let mut words = [DATA + 0x4000; 1000];
            words[300] = place;
            let words: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            e.memory.write(DATA, &words).unwrap();
            e.state.regs[1] = 1000;
            e.state.regs[6] = DATA;
        });
        pair.finish(None, &format!("{place:x}"));
        assert_eq!(pair.native.optimized_recoveries(), 1);
        assert_eq!(pair.native.code.native.faults, 0);
    }
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn the_first_instruction_reads_a_slot_through_its_register() {
    // mov edx,[rdi+rax*4]; add r9d,edx; movzx eax,byte [rsi+rcx-1]
    let code = around(&[
        0x8b, 0x14, 0x87, 0x41, 0x01, 0xd1, 0x0f, 0xb6, 0x44, 0x0e, 0xff,
    ]);
    let mut pair = Pair::new(&code, |e| {
        tally(3000, 700, 200)(e);
        e.state.regs[4] = TABLE + 4 * 200 - 8;
    });
    pair.finish(None, "slot");
    assert_eq!(pair.native.optimized_recoveries(), 1);
    assert_eq!(pair.fallbacks(), 0);
}

// spec: A64-OPT-3, A64-AMD64-3
#[test]
fn a_frame_pointer_elsewhere_refuses_the_form() {
    // TALLY with two of its slots through RBP: add [rbp-48],eax; add [rbp-40],eax
    let mut code = TALLY.to_vec();
    code.splice(13..21, [0x01, 0x45, 0xd0, 0x01, 0x45, 0xd8]);
    let end = code.len() - 1;
    code[end] = (code.len() as u8).wrapping_neg();
    for (delta, runs) in [(64, true), (72, false), (56, false)] {
        let mut pair = Pair::new(&code, |e| {
            tally(3000, 1, 3)(e);
            e.state.regs[5] = SP + 64;
        });
        both(&mut pair, |e| e.state.regs[5] = SP + delta);
        pair.finish(None, &format!("{delta}"));
        assert_eq!(pair.native.optimized_loop_runs() != 0, runs, "{delta}");
        assert_eq!(pair.fallbacks(), 0);
    }
}

// spec: A64-AMD64-2, A64-AMD64-3
#[test]
fn repeated_failures_link_the_ordinary_body() {
    let mut pair = Pair::new(TALLY, tally(3000, 1, 200));
    both(&mut pair, |e| back(e, UPPER, Backing::Shared));
    let start = pair.native.state.clone();
    let mut arrivals = 0;
    while !pair.native.code.native.joined(G) {
        pair.native.state = start.clone();
        assert_eq!(pair.native.dispatch(None), None);
        arrivals += 1;
        assert!(arrivals < 1000);
    }
    assert_eq!(pair.native.optimized_recoveries(), 8);
    assert_eq!(pair.fallbacks(), 0);
}

/// Multiplies, which is inexact, divides by zero and then reads a pointer:
/// mulps xmm0,xmm1; divps xmm0,xmm2; mov rax,[rsi+rcx*8-8]; mov rdx,[rax].
const SPECULATE: &[u8] = &[
    0x0f, 0x59, 0xc1, 0x0f, 0x5e, 0xc2, 0x48, 0x8b, 0x44, 0xce, 0xf8, 0x48, 0x8b, 0x10,
];

/// A function of a form with guards, and the owner's view of it.
struct Placed {
    cache: CodeCache,
    root: usize,
    sites: Vec<abi::Site>,
}

impl Placed {
    fn new(code: &[u8], memory: &SparseMemory) -> Self {
        let form = opt::front::amd64::guarded(&decoded_at(G, code), 64).unwrap();
        let window = memory.aperture().unwrap();
        let guards = opt::back::amd64::Guards64 {
            base: window.guest_base().0,
            bits: window.width().trailing_zeros(),
            frame: Some(form.isolation),
            leased: Vec::new(),
        };
        let function = ssa::compile(&form.func, HostFeatures::get(), Some(&guards)).unwrap();
        fault_recovery::install_amd64(fault::redirect).unwrap();
        let mut cache = CodeCache::new(1 << 20).unwrap();
        // The sites count from the cache, not from the function.
        cache.append(&[a::NOP; 5]).unwrap();
        let from = cache.used();
        let root = cache.append(&function.words).unwrap();
        cache.sync();
        let sites = function.sites.into_iter().map(|site| abi::Site {
            offset: site.offset + from,
            resume: site.resume + from,
            ..site
        });
        Self {
            root,
            sites: sites.collect(),
            cache,
        }
    }

    /// Runs the code at `root`, which must call the function or be it.
    fn run(&self, root: usize, e: &mut Amd64Executor, fuel: u64, count: u64) -> ssa::Slice {
        let recovery = ssa::Recovery {
            base: self.cache.base(),
            sites: &self.sites,
        };
        let features = HostFeatures::get();
        // SAFETY: `new` compiled the function for this aperture, and the
        // tests keep the stack mapped.
        unsafe {
            let (memory, state) = (&mut e.memory, &mut e.state);
            ssa::recover(root, memory, state, fuel, count, features, recovery)
        }
    }
}

// spec: A64-OPT-4, A64-OPT-6
#[test]
fn a_failed_region_takes_back_its_exceptions() {
    if !arithmetic() {
        return;
    }
    let code = around(SPECULATE);
    let mut e = executor(&code);
    let floats = |x: f32| -> [u8; 16] { std::array::from_fn(|n| x.to_le_bytes()[n % 4]) };
    e.state.regs[1] = 100;
    e.state.regs[6] = DATA;
    for (r, x) in [(0, 0.1), (1, 1.1), (2, 0.0)] {
        e.state.xmm[r] = floats(x);
    }
    let placed = Placed::new(&code, &e.memory);
    // The first pointer leads nowhere: the arithmetic never happened.
    let bad = |e: &mut Amd64Executor, n: u64, to: u64| {
        e.memory.write(DATA + 8 * n, &to.to_le_bytes()).unwrap();
    };
    for n in 0..100 {
        bad(&mut e, n, DATA + 0x1000);
    }
    let closed = G + 0x8000;
    bad(&mut e, 99, closed);
    let start: Amd64State = e.state.clone();
    let host = control();
    let slice = placed.run(placed.root, &mut e, 900, 9);
    assert_eq!(
        (slice.iterations, slice.rest, slice.faults),
        (0, Some(900), 1)
    );
    assert_eq!(e.state, start);
    // Those of whole iterations stay.
    bad(&mut e, 99, DATA + 0x1000);
    bad(&mut e, 98, closed);
    let slice = placed.run(placed.root, &mut e, 900, 9);
    assert_eq!(
        (slice.iterations, slice.rest, slice.faults),
        (1, Some(891), 1)
    );
    assert_eq!(e.state.mxcsr & 0x3f, 0x24);
    assert_eq!((e.state.rip, e.state.regs[1]), (G, 99));
    assert_eq!(host, control());
}

/// A function that gives every register the host's callers keep a value,
/// calls the one at `root` with its own arguments, and writes what became of
/// the registers to `to`: x19 to x30, d8 to d15, x18 before and after, and
/// SP before and after.
fn probe(root: usize, to: *mut u64) -> Vec<u32> {
    use a::{Index, Reg, Size::X, VReg};
    let (r, sp) = (Reg::new, Reg::ZR);
    let mut asm = Asm::new();
    for n in (18..30).step_by(2) {
        asm.emit(a::stp(X, Index::Pre, r(n), r(n + 1), sp, -16));
    }
    for n in 8..16 {
        asm.emit(a::fmov_from_v(X, r(5), VReg::new(n)));
        asm.emit(a::stp(X, Index::Pre, r(5), r(30), sp, -16));
    }
    abi::imm(&mut asm, r(6), to as u64);
    asm.emit_all(&[
        a::str(X, r(18), r(6), 8 * 20),
        a::add_imm(X, r(5), sp, 0, false),
        a::str(X, r(5), r(6), 8 * 22),
    ]);
    for n in 19..30 {
        abi::imm(&mut asm, r(n), sentinel(n.into()));
    }
    for n in 8..16 {
        abi::imm(&mut asm, r(5), sentinel(u64::from(n) + 32));
        asm.emit(a::fmov_to_v(X, VReg::new(n), r(5)));
    }
    abi::imm(&mut asm, r(5), root as u64);
    asm.emit(a::blr(r(5)));
    abi::imm(&mut asm, r(6), to as u64);
    for n in 19..31 {
        asm.emit(a::str(X, r(n), r(6), 8 * (u32::from(n) - 19)));
    }
    for n in 8..16 {
        asm.emit(a::fmov_from_v(X, r(5), VReg::new(n)));
        asm.emit(a::str(X, r(5), r(6), 8 * (u32::from(n) + 4)));
    }
    asm.emit_all(&[
        a::str(X, r(18), r(6), 8 * 21),
        a::add_imm(X, r(5), sp, 0, false),
        a::str(X, r(5), r(6), 8 * 23),
    ]);
    for n in (8..16).rev() {
        asm.emit(a::ldp(X, Index::Post, r(5), r(30), sp, 16));
        asm.emit(a::fmov_to_v(X, VReg::new(n), r(5)));
    }
    for n in (18..30).step_by(2).rev() {
        // x18 is not the caller's either.
        let first = if n == 18 { sp } else { r(n) };
        asm.emit(a::ldp(X, Index::Post, first, r(n + 1), sp, 16));
    }
    asm.emit(a::ret(r(30)));
    asm.finish()
}

fn sentinel(n: u64) -> u64 {
    0xa5a5_0000_c3c3_0000 | n << 32 | n
}

// spec: A64-CTL-11, A64-OPT-7
#[test]
fn a_form_keeps_the_registers_of_the_hosts_callers() {
    // More registers than the host has to spare, and two slots that each
    // instruction uses, before TALLY's accesses.
    let mut code = Vec::new();
    for reg in [2u8, 3, 5, 8, 9, 10] {
        // add [rsp+8] or [rsp+16], reg; add reg, rcx
        let (high, low) = (reg >> 3, (reg & 7) << 3);
        code.extend([0x48 | high << 2, 0x01, 0x44 | low, 0x24, 8 + reg % 2 * 8]);
        code.extend([0x48 | high, 0x01, 0xc8 | reg & 7]);
    }
    for reg in 0..16u8 {
        // paddd reg, reg + 1
        let (to, from) = (reg, (reg + 1) % 16);
        let rex = 0x40 | (to >> 3) << 2 | from >> 3;
        code.extend([0x66, rex, 0x0f, 0xfe, 0xc0 | (to & 7) << 3 | from & 7]);
    }
    // A near branch reaches that far.
    code.extend(&TALLY[..TALLY.len() - 2]);
    code.extend([0x0f, 0x85]);
    code.extend((-(code.len() as i32) - 4).to_le_bytes());
    let count = decoded_at(G, &code).len() as u64;
    let mut e = executor(&code);
    let mut placed = Placed::new(&code, &e.memory);
    // The form spills, in whole pairs.
    let words = placed.cache.used() / 4;
    let base = placed.cache.base();
    let frames: Vec<_> = (0..words)
        .map(|n| placed.cache.word(base + 4 * n))
        .filter(|w| w & 0xffc0_03ff == 0xd100_03ff)
        .map(|w| w >> 10 & 0xfff)
        .collect();
    assert!(
        !frames.is_empty() && frames.iter().all(|n| n.is_multiple_of(16)),
        "{frames:?}"
    );

    let mut after = [0u64; 24];
    let words = probe(placed.root, after.as_mut_ptr());
    let call = words
        .iter()
        .position(|w| w & 0xffff_fc1f == 0xd63f_0000)
        .unwrap();
    let root = placed.cache.append(&words).unwrap();
    placed.cache.sync();
    // Out at the end, at exhausted fuel and at a host fault.
    for (trips, fuel, fault) in [(3, 100, false), (100, 7, false), (100, 100, true)] {
        tally(trips, 2, 200)(&mut e);
        if fault {
            e.memory
                .protect(UPPER, 4096, Permissions::default())
                .unwrap();
        }
        e.state.rip = G;
        after.fill(0);
        let slice = placed.run(root, &mut e, fuel * count, count);
        assert_eq!(
            (slice.rest.is_some(), slice.faults),
            (fault, usize::from(fault))
        );
        assert_eq!(e.state.rip == G + code.len() as u64, trips == 3);
        // SAFETY: the function wrote them through its own pointer.
        let after = unsafe { std::ptr::read_volatile(&after) };
        for (n, x) in (19..30).zip(after) {
            assert_eq!(x, sentinel(n), "x{n}");
        }
        assert_eq!(after[11], (root + 4 * call + 4) as u64, "x30");
        for (n, d) in (8..16).zip(&after[12..]) {
            assert_eq!(*d, sentinel(n + 32), "d{n}");
        }
        assert_eq!(after[20], after[21], "x18");
        assert_eq!(after[22], after[23], "sp");
        assert!(after[22].is_multiple_of(16));
    }
}

/// An access at an address that no other instruction gives, into the 64 KiB
/// from RDI or the frame.
fn dynamic(r: &mut Random) -> Vec<u8> {
    let wide = [0x40, 0x48][r.below(2)];
    let op = [0x8b, 0x89, 0x03, 0x01, 0x33, 0x3b, 0x8a, 0x88][r.below(8)];
    // movzx eax, dl or dx, then edx or xmm0 and [rdi+rax*4], [rdi+rax] or
    // [rsp+rax*2]
    let low = [0x0f, 0xb6, 0xc2];
    match r.below(12) {
        0..5 => [&low[..], &[wide, op, 0x14, 0x87]].concat(),
        5..7 => vec![0x0f, 0xb7, 0xc2, wide, op, 0x14, 0x07],
        7 => [&low[..], &[wide, op, 0x14, 0x44]].concat(),
        // through FS
        8 => [&low[..], &[0x64, wide, op, 0x14, 0x07]].concat(),
        // movups, movss and paddd
        9 => [&low[..], &[0x0f, 0x10 + r.below(2) as u8, 0x04, 0x87]].concat(),
        10 => [&low[..], &[0xf3, 0x0f, 0x10 + r.below(2) as u8, 0x04, 0x87]].concat(),
        _ => vec![0x0f, 0xb6, 0xc2, 0x24, 0xf0, 0x66, 0x0f, 0xfe, 0x04, 0x07],
    }
}

/// How random loops ran.
fn random_loops(seed: u64, make: impl Fn(&[u8]) -> Amd64Executor) -> BTreeMap<&'static str, u32> {
    let mut r = Random(seed);
    let mut seen = BTreeMap::new();
    let mut run = 0;
    // Byte-indexed reads can get a full lease. Keep enough loops with
    // unbounded addresses to exercise the same recovery cases.
    while run < 360 {
        let mut code = Vec::new();
        let first = r.below(3);
        for n in 0..1 + r.below(5) {
            if n == first || r.below(3) == 0 {
                code.extend(dynamic(&mut r));
            }
            code.extend(typical(&mut r));
            if r.below(8) == 0 {
                // cmp eax, edx; jb over the next part or out of the loop
                code.extend([0x39, 0xd0, 0x72, [0, 0x70][r.below(2)]]);
            }
        }
        // add of 5 to slots
        for slot in 0..3 + r.below(3) as u8 {
            code.extend([0x48, 0x83, 0x44, 0x24, 8 * slot, 5]);
        }
        match r.below(3) {
            0 => code.extend([0xff, 0xc9, 0x75, 0]),
            1 => code.extend([0x48, 0xff, 0xc9, 0x75, 0]),
            _ => code.extend([0x48, 0x83, 0xc1, 1, 0x48, 0x39, 0xd9, 0x72, 0]),
        }
        let end = code.len() - 1;
        code[end] = (code.len() as u8).wrapping_neg();
        let seed = r.next();
        let prepare = |e: &mut Amd64Executor| {
            let mut r = Random(seed);
            let bytes: Vec<u8> = (0..SIZE).map(|_| r.next() as u8).collect();
            e.memory.write(DATA, &bytes).unwrap();
            e.state.regs = std::array::from_fn(|_| r.value());
            e.state.regs[1] = 1 + r.below(1500) as u64;
            e.state.regs[3] = 1500 + r.below(500) as u64;
            e.state.regs[4] = SP + 8 * r.below(64) as u64;
            e.state.regs[5] = e.state.regs[4] + 64;
            for reg in [6, 7, 8] {
                e.state.regs[reg] = DATA + 0x2000 + 4 * r.below(0x2800) as u64;
            }
            e.state.fs_base = r.below(0x400) as u64;
        };
        // The body may write the counter, and some of these never end.
        let mut probe = make(&code);
        prepare(&mut probe);
        let mut steps = 0;
        while probe.state.rip.wrapping_sub(G) < code.len() as u64
            && probe
                .tier0
                .step(&mut probe.state, &mut probe.memory)
                .is_none()
            && steps < 60_000
        {
            steps += 1;
        }
        if steps == 60_000 || steps < 100 {
            continue;
        }
        run += 1;
        let mut pair = Pair::of(&make, &code, prepare);
        let what = format!("{code:02x?}");
        let backing = (r.below(2) == 0).then(|| BACKINGS[r.below(BACKINGS.len())]);
        if let Some(backing) = backing {
            // The frame's own page, or one behind RDI.
            let place = pair.native.state.regs[7] + [0, 0x200, 0x1000][r.below(3)];
            let page = if r.below(6) == 0 { SP } else { place };
            let page = page & !4095;
            both(&mut pair, |e| back(e, page, backing));
        }
        let fuel = [None, Some(2048 + r.below(9000) as u64)][r.below(2)];
        let exit = pair.finish(fuel, &format!("{backing:?} {what}"));
        let e = &pair.native;
        // Only an instruction that faults is the interpreter's.
        assert!(
            pair.fallbacks() <= u64::from(exit.is_some()),
            "{backing:?} {what}"
        );
        let (ran, failed) = (e.optimized_loop_runs() != 0, e.optimized_recoveries() != 0);
        for (name, hit) in [
            ("form", ran),
            ("recovered", failed),
            ("recovered and left", failed && exit.is_none()),
            ("host fault", failed && e.code.native.faults != 0),
            ("guest fault", failed && exit.is_some()),
            ("backing", failed && backing.is_some()),
            ("ordinary", !ran),
        ] {
            *seen.entry(name).or_default() += u32::from(hit);
        }
    }
    seen
}

// spec: A64-OPT-3, A64-OPT-5, A64-OPT-6, A64-AMD64-1, A64-AMD64-2
#[test]
fn random_guarded_loops_match_the_reference() {
    let seen = random_loops(0x5eed_0011, executor);
    for (name, least) in [
        ("form", 120),
        ("recovered", 40),
        ("recovered and left", 20),
        ("host fault", 20),
        ("guest fault", 5),
        ("backing", 15),
    ] {
        assert!(seen[name] >= least, "{name}: {seen:?}");
    }
}

// spec: A64-OPT-6, A64-AMD64-2
#[test]
fn a_guarded_loop_reaches_far_into_an_aperture_from_zero() {
    let seen = random_loops(0x5eed_0012, |code| executor_in(GuestVa(0), 1 << 33, code));
    assert!(seen["form"] >= 120 && seen["host fault"] >= 15, "{seen:?}");
}

// spec: A64-OPT-4, A64-AMD64-2
#[test]
fn every_control_of_the_guest_rounds_as_the_reference() {
    if !arithmetic() {
        return;
    }
    let mut r = Random(0x5eed_0013);
    // Four rounding modes, each with and without DAZ and FTZ.
    for control in 0..16u32 {
        let mxcsr = 0x1f80 | (control & 3) << 13 | (control >> 2 & 1) << 6 | (control >> 3) << 15;
        for dynamic in [false, true] {
            let mut code = Vec::new();
            if dynamic {
                // movzx eax, cl; movups xmm0, [rdi+rax*8]
                code.extend([0x0f, 0xb6, 0xc1, 0x0f, 0x10, 0x04, 0xc7]);
            } else {
                // movups xmm0, [rsi]; add rsi, 16
                code.extend([0x0f, 0x10, 0x06, 0x48, 0x83, 0xc6, 0x10]);
            }
            for _ in 0..4 {
                // add, mul, sub or div of a type, xmm0 with xmm1 to xmm3
                let prefix: &[u8] = [&[][..], &[0x66], &[0xf3], &[0xf2]][r.below(4)];
                code.extend(prefix);
                code.extend([0x0f, [0x58, 0x59, 0x5c, 0x5e][r.below(4)]]);
                code.push([0xc1, 0xc2, 0xc3, 0xc8, 0xd0][r.below(5)]);
            }
            code.extend(SLOTS);
            // movups [r8], xmm0; add r8, 16; dec ecx; jne
            code.extend([0x41, 0x0f, 0x11, 0x00, 0x49, 0x83, 0xc0, 0x10]);
            code.extend([0xff, 0xc9, 0x75, 0]);
            let end = code.len() - 1;
            code[end] = (code.len() as u8).wrapping_neg();
            let seed = r.next();
            let mut pair = Pair::new(&code, |e| {
                let mut r = Random(seed);
                let words: Vec<u8> = (0..500).flat_map(|_| lanes(&mut r)).collect();
                e.memory.write(DATA, &words).unwrap();
                e.state.regs[1] = 500;
                e.state.regs[6] = DATA;
                e.state.regs[7] = DATA;
                e.state.regs[8] = DATA + 0x4200;
                e.state.xmm = std::array::from_fn(|_| lanes(&mut r));
                e.state.mxcsr = mxcsr;
            });
            pair.finish(None, &format!("{mxcsr:x} {code:02x?}"));
            assert!(pair.native.optimized_loop_runs() > 0);
            assert_eq!(pair.fallbacks(), 0);
        }
    }
}

/// An executor whose loop has asked for its form.
fn pending() -> Amd64Executor {
    let mut e = executor(TALLY);
    tally(9000, 1, 3)(&mut e);
    let start = e.state.clone();
    for _ in 0..HOT {
        e.state = start.clone();
        assert_eq!(e.dispatch(64), None);
    }
    e.state = start;
    e
}

fn run_out(e: &mut Amd64Executor) {
    while (G..G + TALLY.len() as u64).contains(&e.state.rip) {
        assert_eq!(e.dispatch(None), None);
    }
}

// spec: A64-AMD64-4, A64-MEM-10
#[test]
fn a_pending_form_dies_with_its_code_only() {
    // A write to other code keeps the request.
    let mut e = pending();
    e.memory.write(G + 0x2000, &[0x90, 0xcc]).unwrap();
    e.memory.watch_code(G + 0x2000, 2);
    e.memory.write(G + 0x2000, &[0xcc]).unwrap();
    assert_eq!(e.dispatch(5), None);
    e.code.native.finish_compilation();
    assert!(e.code.native.optimized(G));
    run_out(&mut e);
    assert!(e.optimized_loop_runs() > 0);

    // add dword [rdi+rax*4], 2
    let mut e = pending();
    e.memory.write(G + 8, &[2]).unwrap();
    assert_eq!(e.dispatch(5), None);
    e.code.native.finish_compilation();
    assert!(!e.code.native.optimized(G));
    let mut before = [0; 4];
    e.memory.read(TABLE + 4 * 3, &mut before).unwrap();
    run_out(&mut e);
    let mut oracle = executor(TALLY);
    tally(9000, 1, 3)(&mut oracle);
    while oracle.state.rip != e.state.rip {
        assert!(
            oracle
                .tier0
                .step(&mut oracle.state, &mut oracle.memory)
                .is_none()
        );
    }
    assert_eq!(e.state, oracle.state);

    // Another address space with the same code.
    let mut e = pending();
    let other = executor(TALLY);
    e.memory = other.memory;
    tally(9000, 1, 3)(&mut e);
    assert_eq!(e.dispatch(5), None);
    e.code.native.finish_compilation();
    assert!(!e.code.native.optimized(G));
    run_out(&mut e);
    assert_eq!(e.state, oracle.state);
}

// spec: A64-AMD64-1, A64-AMD64-4, A64-OPT-6
#[test]
fn a_new_cache_generation_recovers_at_its_own_sites() {
    let mut pair = Pair::new(TALLY, tally(3000, 1500, 200));
    both(&mut pair, |e| back(e, UPPER, Backing::Shared));
    let start = pair.native.state.clone();
    pair.finish(None, "first");
    assert_eq!(pair.native.optimized_recoveries(), 1);
    // Little room is left: the next unit starts a new generation.
    let cache = pair.native.code.native.cache_mut().unwrap();
    let len = cache.len();
    cache.select(len - 4, len);
    let other = G + 0x1000;
    both(&mut pair, |e| {
        e.memory.write(other, &[0x90, 0xcc]).unwrap();
        e.state.rip = other;
    });
    assert_eq!(pair.native.dispatch(1), None);
    assert!(!pair.native.code.native.ready(&pair.native.memory, G));
    for _ in 0..HOT {
        pair.native.state = start.clone();
        assert_eq!(pair.native.dispatch(64), None);
    }
    pair.native.code.native.finish_compilation();
    assert!(pair.native.code.native.optimized(G));
    let prepare = tally(3000, 1500, 200);
    both(&mut pair, |e| {
        e.memory.write(TABLE, &[0; 1024]).unwrap();
        prepare(e);
        e.state = start.clone();
        e.memory.write(SP, &[0; 64]).unwrap();
    });
    let warm = pair.native.interpreter_fallbacks();
    pair.finish(None, "second");
    assert_eq!(pair.native.optimized_recoveries(), 2);
    assert_eq!(pair.native.interpreter_fallbacks(), warm);
}

/// Decoded runs in execution order, with the corresponding guest bytes in
/// the interpreter. Compare exactly the prefix the optimized body retired.
fn call_region(
    runs: &[(u64, &[u8])],
    prepare: impl Fn(&mut Amd64Executor),
    fuel: u64,
) -> (ssa::Slice, Amd64Executor) {
    let mut e = executor(&[]);
    let mut oracle = executor(&[]);
    let mut insns = Vec::new();
    for &(offset, bytes) in runs {
        for machine in [&mut e, &mut oracle] {
            machine.memory.write(G + offset, bytes).unwrap();
        }
        insns.extend(decoded_at(G + offset, bytes));
    }
    prepare(&mut e);
    prepare(&mut oracle);
    crate::translate::front::amd64::orient_branches(&mut insns);
    let window = e.memory.aperture().map(Into::into);
    let form = ssa::Compiled::new(&insns, 0, HostFeatures::get(), window).unwrap();
    assert!(!form.sites.is_empty());
    let mut cache = CodeCache::new(1 << 20).unwrap();
    let root = cache.append(&form.words).unwrap();
    cache.sync();
    fault_recovery::install_amd64(fault::redirect).unwrap();
    let sites = form.sites.clone();
    let recovery = ssa::Recovery {
        base: root,
        sites: &sites,
    };
    let mut installed = form.install(0);
    let ssa::Attempt::Ran(slice) =
        installed.run(root, &mut e.memory, &mut e.state, fuel, false, recovery)
    else {
        panic!("a complete path fits");
    };
    assert!(slice.charged <= fuel);
    for _ in 0..slice.charged {
        assert_eq!(
            oracle.tier0.step(&mut oracle.state, &mut oracle.memory),
            None
        );
    }
    assert_eq!(e.state, oracle.state);
    let stack = |machine: &Amd64Executor| {
        let mut slots = [0; 24];
        machine.memory.read(SP - 16, &mut slots).unwrap();
        slots
    };
    assert_eq!(stack(&e), stack(&oracle));
    (slice, e)
}

// spec: A64-AMD64-1, A64-AMD64-3, A64-OPT-6
#[test]
fn nested_call_regions_refund_joins_and_side_exits() {
    let runs: &[(u64, &[u8])] = &[
        (0, &[0xe8, 27, 0, 0, 0]), // call outer
        // test edx,edx; je join; inc eax; call [rsp+8]
        (32, &[0x85, 0xd2, 0x74, 2, 0xff, 0xc0, 0xff, 0x54, 0x24, 8]),
        (64, &[0x83, 0xc0, 3, 0xc3]), // add eax,3; ret
        (42, &[0xc3]),
        (5, &[0x83, 0xc0, 5, 0xff, 0xc9, 0x75, 0xf4]), // add eax,5; dec ecx; jne
    ];
    for edx in [0, 1] {
        let prepare = |e: &mut Amd64Executor| {
            e.state.regs[1] = 35;
            e.state.regs[2] = edx;
            e.memory.write(SP, &(G + 64).to_le_bytes()).unwrap();
        };
        let cost = 10 + edx;
        for fuel in [11, 45, 512] {
            let (slice, e) = call_region(runs, prepare, fuel);
            let trips = (1 + (fuel - 11) / cost).min(35);
            assert_eq!(slice.rest, None);
            assert_eq!(slice.charged, trips * cost);
            assert_eq!(e.state.rip, if trips == 35 { G + 12 } else { G });
            assert_eq!(slice.iterations, trips);
        }
    }
    let (slice, e) = call_region(
        runs,
        |e| {
            // Same low half, different target.
            e.memory
                .write(SP, &(G + 64 + (1 << 32)).to_le_bytes())
                .unwrap();
        },
        11,
    );
    assert_eq!(
        (slice.charged, slice.rest, e.state.rip),
        (3, Some(8), G + 38)
    );
}

// spec: A64-AMD64-1, A64-AMD64-2, A64-OPT-6
#[test]
fn call_regions_check_stack_and_targets_before_commit() {
    let runs: &[(u64, &[u8])] = &[
        (0, &[0xff, 0xd0]),                           // call rax
        (32, &[0x48, 0x89, 0x14, 0x24, 0xc2, 16, 0]), // mov [rsp],rdx; ret 16
        (2, &[0xff, 0xc3]),                           // inc ebx
    ];
    let prepare = |e: &mut Amd64Executor| {
        e.state.regs[0] = G + 32;
        e.state.regs[2] = G + 2;
    };
    let (slice, e) = call_region(runs, prepare, 4);
    assert_eq!(
        (slice.charged, slice.rest, e.state.regs[4]),
        (4, None, SP + 16)
    );
    for reg in [0, 2] {
        let (slice, e) = call_region(
            runs,
            |e| {
                prepare(e);
                e.state.regs[reg] += 1 << 32;
            },
            4,
        );
        assert_eq!(slice.charged, reg as u64);
        assert_eq!(slice.rest, Some(4 - slice.charged));
        assert_eq!(e.state.rip, if reg == 0 { G } else { G + 36 });
    }
    let (slice, _) = call_region(
        runs,
        |e| {
            prepare(e);
            e.memory.watch_code(SP - 8, 8);
        },
        4,
    );
    assert_eq!((slice.charged, slice.rest, slice.faults), (0, Some(4), 1));
    let (slice, _) = call_region(
        runs,
        |e| {
            prepare(e);
            e.state.regs[4] = SP + 4;
        },
        4,
    );
    assert_eq!((slice.charged, slice.rest), (0, Some(4)));
}

// spec: A64-AMD64-1, A64-AMD64-2, A64-OPT-6
#[test]
fn call_regions_leave_inside_the_callee_after_a_committed_push() {
    let runs: &[(u64, &[u8])] = &[
        (0, &[0xff, 0x54, 0x24, 0xf8]),            // call [rsp-8]
        (32, &[0x8b, 0x06, 0x85, 0xc0, 0x74, 10]), // mov eax,[rsi]; test eax,eax; je
        (48, &[0xc3]),
        (4, &[0xff, 0xc3]), // inc ebx
    ];
    for (address, value, charged, next) in
        [(DATA, 0, 6, 6), (DATA, 1, 4, 38), (DATA + SIZE, 0, 1, 32)]
    {
        let (slice, e) = call_region(
            runs,
            |e| {
                e.state.regs[6] = address;
                e.memory.write(SP - 8, &(G + 32).to_le_bytes()).unwrap();
                e.memory.write(DATA, &[value]).unwrap();
            },
            7,
        );
        assert_eq!((slice.charged, e.state.rip), (charged, G + next));
        assert_eq!(slice.rest, (address != DATA).then_some(6));
    }
}
