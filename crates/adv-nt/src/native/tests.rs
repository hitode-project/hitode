use super::*;
use adv_cpu::backend::{GuestExt, MemFault, Reg};
use adv_machine::{Clock, Machine, layout::PARK_ADDR};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    pub(super) static COUNTING: Cell<bool> = const { Cell::new(false) };
    pub(super) static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}
struct Allocator;
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;
fn allocated() {
    if COUNTING.try_with(Cell::get).unwrap_or(false) {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
    }
}
// SAFETY: allocation and deallocation use System unchanged; counting is thread-local.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        allocated();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        allocated();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        allocated();
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

const PAGE: usize = 4096;
struct TestGuest {
    bytes: Box<[u8; 8 * PAGE]>,
    regs: [u32; 16],
    lend: bool,
    access: Cell<HostAccess>,
    snapshots: Cell<usize>,
}
impl TestGuest {
    fn range(&self, addr: u32, len: usize, prot: Prot) -> Option<std::ops::Range<usize>> {
        let first = addr as usize;
        let end = first.checked_add(len)?;
        if end > self.bytes.len() {
            return None;
        }
        let permissions = [0, 1, 3, 3, 1, 3, 0, 3];
        if len != 0
            && (first / PAGE..=(end - 1) / PAGE)
                .any(|i| permissions[i] == 0 || permissions[i] & prot.0 != prot.0)
        {
            return None;
        }
        Some(first..end)
    }
    fn writes(&self, len: usize) {
        let mut access = self.access.get();
        access.writes += 1;
        access.written_bytes += len as u64;
        self.access.set(access);
    }
}
impl Guest for TestGuest {
    fn reg(&self, reg: Reg) -> u32 {
        self.regs[reg as usize]
    }
    fn set_reg(&mut self, reg: Reg, value: u32) {
        self.regs[reg as usize] = value;
    }
    fn read(&self, addr: u32, out: &mut [u8]) -> Result<(), MemFault> {
        let range = self.range(addr, out.len(), Prot::READ).ok_or(MemFault {
            addr,
            len: out.len() as u32,
        })?;
        let mut access = self.access.get();
        access.reads += 1;
        access.read_bytes += out.len() as u64;
        self.access.set(access);
        out.copy_from_slice(&self.bytes[range]);
        Ok(())
    }
    fn write(&mut self, addr: u32, bytes: &[u8]) -> Result<(), MemFault> {
        let range = self.range(addr, bytes.len(), Prot::WRITE).ok_or(MemFault {
            addr,
            len: bytes.len() as u32,
        })?;
        self.writes(bytes.len());
        self.bytes[range].copy_from_slice(bytes);
        Ok(())
    }
    fn accessible(&self, addr: u32, len: u32, prot: Prot) -> bool {
        self.range(addr, len as usize, prot).is_some()
    }
    fn shared_bytes(&self, addr: u32, len: usize) -> Option<&[u8]> {
        self.lend
            .then_some(&self.bytes[self.range(addr, len, Prot::READ)?])
    }
    fn writable_bytes(&mut self, addr: u32, len: usize) -> Option<&mut [u8]> {
        if !self.lend {
            return None;
        }
        let range = self.range(addr, len, Prot::WRITE)?;
        self.writes(len);
        Some(&mut self.bytes[range])
    }
    // A Win32 thread's initial controls: x87 at 53-bit precision, all masked.
    fn fpu_environment(
        &mut self,
    ) -> Result<adv_cpu::backend::FpuEnvironment, adv_cpu::backend::FpuEnvironmentError> {
        Ok(adv_cpu::backend::FpuEnvironment {
            x87_control: 0x027f,
            mxcsr: 0x1f80,
        })
    }
    fn host_access(&self) -> HostAccess {
        self.snapshots.set(self.snapshots.get() + 1);
        self.access.get()
    }
    fn copy_memory(&mut self, src: u32, dst: u32, len: usize) -> Result<(), MemFault> {
        let fault = MemFault {
            addr: dst,
            len: len as u32,
        };
        let from = self.range(src, len, Prot::READ).ok_or(fault)?;
        let to = self.range(dst, len, Prot::WRITE).ok_or(fault)?;
        self.writes(len);
        self.bytes.copy_within(from, to.start);
        Ok(())
    }
    fn fill_memory(&mut self, addr: u32, byte: u8, len: usize) -> Result<(), MemFault> {
        let range = self.range(addr, len, Prot::WRITE).ok_or(MemFault {
            addr,
            len: len as u32,
        })?;
        self.writes(len);
        self.bytes[range].fill(byte);
        Ok(())
    }
    fn map(&mut self, addr: u32, len: u32, _: Prot) -> Result<(), MemFault> {
        Err(MemFault { addr, len })
    }
    fn protect(&mut self, addr: u32, len: u32, _: Prot) -> Result<(), MemFault> {
        Err(MemFault { addr, len })
    }
    fn unmap(&mut self, addr: u32, len: u32) -> Result<(), MemFault> {
        Err(MemFault { addr, len })
    }
}
fn guest() -> TestGuest {
    let mut cpu = TestGuest {
        bytes: Box::new([0; 8 * PAGE]),
        regs: [0; 16],
        lend: true,
        access: Cell::new(HostAccess::default()),
        snapshots: Cell::new(0),
    };
    cpu.regs[Reg::Esp as usize] = 7 * PAGE as u32;
    cpu
}
fn machine() -> Machine<adv_cpu::Cpu> {
    Machine::new(
        adv_cpu::Cpu::new(PARK_ADDR, false).unwrap(),
        crate::dispatch::Platform,
        Clock::virtual_time(),
    )
    .unwrap()
}

// spec: NAT-BODY-1, NAT-BODY-15, NAT-BODY-16
#[test]
fn native_body_decline_allocation_gate() {
    let mut machine = machine();
    let context = machine
        .spawn("native-gate", PARK_ADDR, &[], 0x10000)
        .unwrap();
    let mut cpu = guest();
    let mut seed = 0x67a5_1392_d3c8_4e01u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as u32
    };
    for byte in cpu.bytes.iter_mut() {
        *byte = random() as u8;
    }
    // The fuzzed memory maps no win32u.so; DIB bodies see its data symbols
    // 0x60 apart.
    let synthetic = dib::Layout::resolve(|_, name| {
        let index = dib::Layout::NAMES.iter().position(|n| *n == name)?;
        Some(0x1d_0000 + 0x60 * index as u32)
    })
    .unwrap();
    assert_eq!(*dib::LAYOUT.get_or_init(|| synthetic), synthetic);
    super::nls::bind_test_layout();
    let mut calls = 0;
    for (index, body) in BODIES.iter().chain(dib::BODIES).enumerate() {
        let function = body.body;
        machine
            .sys
            .thunks
            .publish(&mut machine.cpu, MODULE, &body.name)
            .unwrap();
        let thunk = machine
            .sys
            .thunks
            .published_index(MODULE, &body.name)
            .unwrap();
        // Bound as `bind_one` binds it, so a fault on the full path is
        // raised at the entry.
        if let Some(direct) = body.direct {
            machine.sys.direct_bodies.insert(0x1000, direct.direct);
            machine
                .ext
                .get_or_default::<Entries>()
                .insert(thunk, 0x1000, direct.direct);
        }
        for round in 0..64 {
            for i in 0..8 {
                let value = if round == 0 {
                    0
                } else if round == 1 {
                    [0x3100, 0x4100, 16, 0x5100, 8, 0, 0, 0][i]
                } else if random() & 1 == 0 {
                    random() % 65
                } else {
                    (random() % 8) * PAGE as u32 + random() % 64
                };
                cpu.write_u32(7 * PAGE as u32 + 4 + i as u32 * 4, value)
                    .unwrap();
            }
            let before = cpu.bytes.clone();
            let registers = cpu.regs;
            for repeat in 0..2 {
                cpu.bytes.copy_from_slice(before.as_slice());
                cpu.regs = registers;
                let mut env = Env {
                    cpu: &mut cpu,
                    sys: &mut machine.sys,
                    ext: &mut machine.ext,
                    context,
                    thunk,
                };
                ALLOCATIONS.set(0);
                COUNTING.set(repeat == 1 && index < BODIES.len());
                // Direct bodies never decline; their full path raises
                // faults before it writes (NAT-BODY-16, A64-CALL-4).
                let unchanged = match (function, body.direct) {
                    (_, Some(direct)) => match run_full(&mut env, direct, |_| Outcome::Return(0)) {
                        Outcome::Raise(_) => true,
                        Outcome::Return(_) | Outcome::Return64(_) => false,
                        Outcome::Fail(why) => {
                            panic!("{} failed on its full path: {why}", body.name)
                        }
                        _ => panic!("{} left its full path", body.name),
                    },
                    (Some(function), None) => function(&mut env).is_none(),
                    (None, None) => match (body.handler)(&mut env) {
                        Outcome::Raise(_) => true,
                        Outcome::Return(_) => false,
                        _ => panic!("{} failed on its host path", body.name),
                    },
                };
                COUNTING.set(false);
                let allocations = ALLOCATIONS.get();
                assert!(
                    !unchanged || cpu.bytes == before,
                    "{} declined or faulted after mutation, round {round}",
                    body.name
                );
                assert_eq!(
                    allocations, 0,
                    "{} allocated on its repeated call, round {round}",
                    body.name
                );
                calls += 1;
            }
        }
        println!("gate {}", body.name);
    }
    println!(
        "gate coverage: {} ordinary bodies, {} DIB bodies; {calls} calls; DIB allocation checks excluded by contract",
        BODIES.len(),
        dib::BODIES.len()
    );
}

// spec: NAT-BODY-1, NAT-BODY-15
#[test]
#[should_panic(expected = "test!write_then_decline declined after guest writes")]
fn native_boundary_rejects_write_then_decline() {
    fn bad(env: &mut Env<'_>) -> Option<u64> {
        env.cpu.write(0x3000, &[1]).unwrap();
        None
    }
    static BAD: Body = Body {
        name: std::borrow::Cow::Borrowed("test!write_then_decline"),
        conv: Conv::Cdecl { argc: 0 },
        body: Some(bad),
        handler: resume_original,
        direct: None,
    };
    let mut machine = machine();
    machine.sys.stats.services_enabled = true;
    let mut cpu = guest();
    run_body(
        &mut Env {
            cpu: &mut cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            context: 0,
            thunk: 0,
        },
        0,
        &BAD,
    );
}

// spec: NAT-BODY-15
fn waits<M: adv_cpu::body::Mem>(
    _: &mut M,
    _: [u32; 7],
) -> Result<adv_cpu::body::Ret, adv_cpu::body::Stop> {
    Err(adv_cpu::body::Stop::Guest)
}
adv_cpu::body!(WAITS = waits, inputs: &[], outputs: adv_cpu::body::EAX, pop: 0);

fn guest_code(_: &mut Env<'_>) -> Outcome {
    Outcome::Return(7)
}

// spec: A64-CALL-6
#[test]
fn a_body_that_would_wait_runs_its_guest_code_once() {
    let mut machine = machine();
    let mut cpu = guest();
    let mut env = Env {
        cpu: &mut cpu,
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        context: 0,
        thunk: 0,
    };
    assert!(matches!(
        run_full(&mut env, WAITS, guest_code),
        Outcome::Return(7)
    ));
    assert_eq!(machine.ext.get::<Declines>().0, 1);
}

#[test]
fn native_boundary_counts_untimed_calls_and_keeps_tail_ring() {
    let mut machine = machine();
    machine.sys.stats.services_enabled = true;
    let mut cpu = guest();
    let at = 7 * PAGE as u32 + 4;
    for (i, value) in [0x3000, 0x4000].iter().enumerate() {
        cpu.write_u32(at + i as u32 * 4, *value).unwrap();
    }
    cpu.bytes[0x4000..0x4010].copy_from_slice(b"fifteen letters\0");
    fn copy(env: &mut Env<'_>) -> Option<u64> {
        env.cpu.copy_memory(env.arg(1), env.arg(0), 16).ok()?;
        Some(u64::from(env.arg(0)))
    }
    static ORDINARY: Body = Body {
        name: std::borrow::Cow::Borrowed("test!ordinary_copy"),
        conv: Conv::Cdecl { argc: 2 },
        body: Some(copy),
        handler: resume_original,
        direct: None,
    };
    run_body(
        &mut Env {
            cpu: &mut cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            context: 0,
            thunk: 0,
        },
        0,
        &ORDINARY,
    );
    observe_host_calls(true);
    run_body(
        &mut Env {
            cpu: &mut cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            context: 0,
            thunk: 0,
        },
        1,
        &ORDINARY,
    );
    observe_host_calls(false);
    assert_eq!(machine.ext.get::<Boundary>().bodies[1].timed_calls, 1);
    let boundary = machine.ext.get_mut::<Boundary>();
    let row = boundary.bodies[0];
    assert_eq!(
        (row.calls, row.declines, row.nanos, row.timed_calls),
        (1, 0, 0, 0)
    );
    assert_eq!(row.access.written_bytes, 16);
    for _ in 0..1000 {
        boundary.record(
            0,
            false,
            HostAccess::default(),
            Some(std::time::Duration::from_nanos(1)),
            [0; 6],
        );
    }
    boundary.record(
        0,
        false,
        HostAccess::default(),
        Some(std::time::Duration::from_micros(100)),
        [0; 6],
    );
    assert_eq!(boundary.tails().count(), 0);
    for i in 0..20 {
        boundary.record(
            0,
            false,
            HostAccess::default(),
            Some(std::time::Duration::from_micros(200)),
            [i; 6],
        );
    }
    let tails: Vec<_> = boundary.tails().collect();
    assert_eq!(tails.len(), 16);
    assert_eq!(tails[0].arguments, [4; 6]);
    assert_eq!(tails[15].arguments, [19; 6]);
    let delta = boundary.bodies[0].since(row);
    assert_eq!(delta.calls, 1021);
}

// spec: NAT-BODY-15
#[test]
fn native_scratch_reuses_storage() {
    let mut ext = Ext::default();
    let bytes = scratch(&mut ext, 4096);
    bytes.fill(1);
    let pointer = bytes.as_ptr();
    ALLOCATIONS.set(0);
    COUNTING.set(true);
    let bytes = scratch(&mut ext, 1024);
    COUNTING.set(false);
    assert_eq!(bytes.as_ptr(), pointer);
    assert_eq!(ALLOCATIONS.get(), 0);
}

// spec: NAT-BODY-15
#[test]
fn native_memo_tracks_pinned_storage_and_type() {
    use std::{io::Write, os::fd::AsFd};
    let mut machine = machine();
    let path = std::env::temp_dir().join(format!("adv-native-memo-{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    file.write_all(&[0x31; PAGE]).unwrap();
    let address = 0x400000;
    machine
        .cpu
        .map_shared_file(address, PAGE as u32, file.as_fd(), 0, Prot::READ, false)
        .unwrap();
    let derived = Cell::new(0);
    let mut env = Env {
        cpu: &mut machine.cpu,
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        context: 0,
        thunk: 0,
    };
    assert_eq!(
        *memo(&mut env, address, 16, |bytes| {
            derived.set(derived.get() + 1);
            u32::from(bytes[0])
        })
        .unwrap(),
        0x31
    );
    let counts = env.cpu.host_access();
    assert_eq!(*memo(&mut env, address, 16, |_| 0u32).unwrap(), 0x31);
    assert_eq!(env.cpu.host_access(), counts);
    assert_eq!(*memo(&mut env, address, 16, |_| 7u64).unwrap(), 7);
    env.cpu.map(0x500000, PAGE as u32, Prot::RW).unwrap();
    assert_eq!(*memo(&mut env, address, 16, |_| 0u32).unwrap(), 0x31);
    env.cpu.protect(address, PAGE as u32, Prot::RW).unwrap();
    assert!(memo(&mut env, address, 16, |_| 0u32).is_none());
    env.cpu.unmap(address, PAGE as u32).unwrap();
    let mut other = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    other.write_all(&[0x72; PAGE]).unwrap();
    env.cpu
        .map_shared_file(address, PAGE as u32, other.as_fd(), 0, Prot::READ, false)
        .unwrap();
    assert_eq!(
        *memo(&mut env, address, 16, |bytes| {
            derived.set(derived.get() + 1);
            u32::from(bytes[0])
        })
        .unwrap(),
        0x72
    );
    assert_eq!(derived.get(), 2);
}

// spec: NAT-BODY-6, NAT-BODY-10, NAT-BODY-19
#[test]
fn crt_and_adler_neon_match_scalar() {
    use adv_cpu::body::{GuestMem, Scratch};
    let mut cpu = guest();
    let mut scratch = Scratch::default();
    let mut seed = 0x73a1_62d9u32;
    for len in 0..=512u32 {
        for byte in &mut cpu.bytes[2 * PAGE..4 * PAGE] {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8 | 1;
        }
        for width in [1, 2] {
            let a = 2 * PAGE as u32 + len % 16;
            let b = 3 * PAGE as u32 + (len * 7) % 16;
            for i in 0..len * width {
                cpu.bytes[(b + i) as usize] = cpu.bytes[(a + i) as usize];
            }
            cpu.bytes[(a + len * width) as usize..(a + len * width + width) as usize].fill(0);
            cpu.bytes[(b + len * width) as usize..(b + len * width + width) as usize].fill(0);
            for different in [false, true] {
                if different && len != 0 {
                    cpu.bytes[(b + len / 2 * width) as usize] ^= 0x42;
                }
                let args = [a, b, len + 1, 0, 0, 0, 0];
                let mut mem = GuestMem::new(&mut cpu, &mut scratch);
                let (scalar, neon) = if width == 1 {
                    (
                        crt::compare_strings::<_, 1, true, true, false>(&mut mem, args),
                        crt::compare_strings::<_, 1, true, true, true>(&mut mem, args),
                    )
                } else {
                    (
                        crt::compare_strings::<_, 2, true, true, false>(&mut mem, args),
                        crt::compare_strings::<_, 2, true, true, true>(&mut mem, args),
                    )
                };
                assert_eq!(neon, scalar, "length {len}, width {width}");
            }
        }
        let args = [seed, 2 * PAGE as u32, len, 0, 0, 0, 0];
        let mut mem = GuestMem::new(&mut cpu, &mut scratch);
        assert_eq!(
            zlib::adler32::<_, true>(&mut mem, args),
            zlib::adler32::<_, false>(&mut mem, args)
        );
        for (color_type, bit_depth, width) in
            [(2u8, 8u8, 35u32), (6, 8, 19), (2, 16, 9), (6, 16, 7)]
        {
            cpu.bytes[0x1000..0x1004].copy_from_slice(&width.to_le_bytes());
            cpu.bytes[0x1008] = color_type;
            cpu.bytes[0x1009] = bit_depth;
            let mut cpu_scalar = guest();
            cpu_scalar.bytes = cpu.bytes.clone();
            let args = [0x1000, 2 * PAGE as u32, 0, 0, 0, 0, 0];
            let mut mem_neon = GuestMem::new(&mut cpu, &mut scratch);
            let mut scratch_scalar = Scratch::default();
            let mut mem_scalar = GuestMem::new(&mut cpu_scalar, &mut scratch_scalar);
            assert_eq!(
                png::do_bgr::<_, true>(&mut mem_neon, args),
                png::do_bgr::<_, false>(&mut mem_scalar, args),
            );
            assert_eq!(cpu.bytes, cpu_scalar.bytes);
        }
    }
}

// spec: NAT-BODY-6, NAT-BODY-11, NAT-BODY-13, NAT-BODY-17
#[test]
fn direct_bodies_preserve_aliases_without_borrowed_memory() {
    use adv_cpu::body::{GuestMem, Scratch};
    for (name, args) in [
        ("borland!memcpy", [0x5101, 0x5100, 63, 0, 0, 0, 0]),
        ("borland!memmove", [0x5101, 0x5100, 63, 0, 0, 0, 0]),
        ("msvcrt.dll!strcpy", [0x5100, 0x5101, 0, 0, 0, 0, 0]),
        (
            "windowscodecs.dll!inflate_fast",
            [0x2100, 512, 0, 0, 0, 0, 0],
        ),
    ] {
        let body = BODIES
            .iter()
            .find(|body| body.name == name)
            .unwrap()
            .direct
            .unwrap();
        let mut expected = None;
        for lend in [true, false] {
            let mut cpu = guest();
            cpu.lend = lend;
            for (i, byte) in cpu.bytes[5 * PAGE..6 * PAGE].iter_mut().enumerate() {
                *byte = i as u8;
            }
            cpu.write(0x5101, b"overlapping string\0").unwrap();
            if name.ends_with("inflate_fast") {
                for (at, value) in [
                    (0x2100, 0x5100u32),
                    (0x2104, 32),
                    (0x210c, 0x5101),
                    (0x2110, 512),
                    (0x211c, 0x3000),
                    (0x3050, 0x1100),
                    (0x3054, 0x4100),
                    (0x3058, 1),
                    (0x305c, 1),
                    (0x4bc4, 1),
                ] {
                    cpu.bytes[at as usize..at as usize + 4].copy_from_slice(&value.to_le_bytes());
                }
                // A root table of one-bit literals keeps every overwritten
                // compressed byte decodable, exposing later live input reads.
                cpu.bytes[0x1100..0x1108].copy_from_slice(&[0, 1, b'A', 0, 0, 1, b'B', 0]);
            }
            let mut scratch = Scratch::default();
            let result = (body.full)(&mut GuestMem::new(&mut cpu, &mut scratch), args);
            assert!(result.is_ok(), "{name}: {result:?}");
            if let Some((ret, bytes)) = &expected {
                assert_eq!(&result, ret, "{name}");
                assert_eq!(&cpu.bytes, bytes, "{name}");
            } else {
                expected = Some((result, cpu.bytes));
            }
        }
    }
}

// spec: NAT-BODY-6
#[test]
fn wide_substrings_search_overlapping_unit_patterns() {
    for hay in 0..256u32 {
        let units: [u16; 8] = std::array::from_fn(|i| 0x4141 + ((hay >> i) & 1) as u16);
        let bytes: [u8; 16] = std::array::from_fn(|i| units[i / 2].to_le_bytes()[i % 2]);
        for len in 1..=8 {
            for needle in 0..1u32 << len {
                let target: [u16; 8] = std::array::from_fn(|i| 0x4141 + ((needle >> i) & 1) as u16);
                let pattern: [u8; 16] = std::array::from_fn(|i| target[i / 2].to_le_bytes()[i % 2]);
                let expected = units
                    .windows(len)
                    .position(|window| window == &target[..len])
                    .map(|i| i * 2);
                assert_eq!(
                    crt::wide_substring(&bytes, &pattern[..len * 2]),
                    expected,
                    "haystack {hay:#x}, needle {needle:#x}, length {len}"
                );
            }
        }
    }
}

// spec: EXEC-CALL-1
#[test]
fn disabled_body_diagnostics_take_no_memory_snapshots_or_records() {
    static QUIET: Body = Body {
        name: std::borrow::Cow::Borrowed("fixture!quiet"),
        conv: Conv::Stdcall { argc: 0 },
        body: Some(|_| Some(7)),
        handler: |_| Outcome::Return(0),
        direct: None,
    };
    let mut machine = machine();
    let context = machine
        .spawn("quiet body", PARK_ADDR, &[], 0x10000)
        .unwrap();
    let mut cpu = guest();
    let mut env = Env {
        cpu: &mut cpu,
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        context,
        thunk: 0,
    };
    assert!(matches!(
        run_body(&mut env, 0, &QUIET),
        Outcome::Return64(7)
    ));
    assert_eq!(cpu.snapshots.get(), 0);
    assert!(machine.ext.try_get::<Boundary>().is_none());
    machine.sys.stats.services_enabled = true;
    let mut env = Env {
        cpu: &mut cpu,
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        context,
        thunk: 0,
    };
    assert!(matches!(
        run_body(&mut env, 0, &QUIET),
        Outcome::Return64(7)
    ));
    assert_eq!(cpu.snapshots.get(), 2);
    assert_eq!(machine.ext.get::<Boundary>().bodies[0].calls, 1);
}

// spec: EXEC-CALL-3, NAT-BODY-18
#[test]
fn file_bodies_use_known_positions_and_immutable_sizes_without_a_descriptor() {
    use adv_cpu::body::{GuestMem, Scratch, Services};
    let states = std::rc::Rc::new(crate::file::state::States::default());
    let mut standard = [0; 22];
    standard[8..16].copy_from_slice(&123u64.to_le_bytes());
    states.insert(
        4,
        -1,
        std::rc::Rc::new(std::cell::Cell::new(42)),
        Some(standard),
        1,
    );
    let services = Services {
        state: std::rc::Rc::as_ptr(&states).cast(),
        teb: 0x3000,
        ..Default::default()
    };
    let mut cpu = guest();
    let mut scratch = Scratch::default();
    let mut call = |name: &str, args| {
        let body = services::bodies()
            .find(|body| body.name.ends_with(name))
            .unwrap()
            .direct
            .unwrap();
        (body.full)(
            &mut GuestMem::for_body(&mut cpu, &mut scratch, services),
            args,
        )
    };
    assert_eq!(
        call("GetFileSize", [4, 0, 0, 0, 0, 0, 0]).unwrap().value,
        123
    );
    assert_eq!(
        call("GetFileSizeEx", [4, 0x2000, 0, 0, 0, 0, 0])
            .unwrap()
            .value,
        1
    );
    assert_eq!(
        call("SetFilePointer", [4, 0, 0, 1, 0, 0, 0]).unwrap().value,
        42
    );
    assert_eq!(
        call("SetFilePointerEx", [4, 7, 0, 0x2000, 1, 0, 0])
            .unwrap()
            .value,
        1
    );
    assert_eq!(states.get(4).unwrap().position.get(), 49);
    drop(call);
    for (handle, kind) in [(8, 2), (12, 5), (16, 3)] {
        states.insert(
            handle,
            -1,
            std::rc::Rc::new(std::cell::Cell::new(0)),
            None,
            kind,
        );
        let body = services::bodies()
            .find(|body| body.name.ends_with("GetFileSizeEx"))
            .unwrap()
            .direct
            .unwrap();
        let result = (body.full)(
            &mut GuestMem::for_body(&mut cpu, &mut scratch, services),
            [handle, 0x2000, 0, 0, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(result.value, u64::from(kind != 3));
    }
}

// spec: NAT-BODY-2
#[test]
fn counter_bodies_preserve_windows_fault_status_alignment_and_overlap() {
    use adv_cpu::body::{GuestMem, Scratch, Services, Stop};
    let clock = Clock::virtual_time();
    let services = Services {
        clock: clock.body_pointer(),
        epoch_us: clock.epoch_us,
        ..Default::default()
    };
    let mut cpu = guest();
    let mut scratch = Scratch::default();
    for (counter, frequency, status) in [
        (0, 0, crate::status::ACCESS_VIOLATION),
        (0x2001, 0, 0x80000002),
        (0x2000, 0x1000, crate::status::ACCESS_VIOLATION),
        (0x2000, 0x2001, 0x80000002),
        (0, 0x2001, crate::status::ACCESS_VIOLATION),
        (0x2000, 0x2000, 0),
    ] {
        cpu.bytes[0x2000..0x2010].fill(0xcc);
        let result = (services::NT_COUNTER.full)(
            &mut GuestMem::for_body(&mut cpu, &mut scratch, services),
            [counter, frequency, 0, 0, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(result.value as u32, status);
        if status != 0 {
            assert_eq!(&cpu.bytes[0x2000..0x2010], &[0xcc; 16]);
        } else {
            assert_eq!(&cpu.bytes[0x2000..0x2008], &10_000_000u64.to_le_bytes());
        }
    }
    assert!(matches!(
        (services::COUNTER.full)(
            &mut GuestMem::for_body(&mut cpu, &mut scratch, services),
            [0; 7]
        ),
        Err(Stop::Fault { write: true, .. })
    ));
    assert_eq!(
        (services::COUNTER.full)(
            &mut GuestMem::for_body(&mut cpu, &mut scratch, services),
            [0x2001, 0, 0, 0, 0, 0, 0]
        )
        .unwrap()
        .value,
        1
    );
}

// spec: NAT-BODY-6
#[test]
fn crt_right_overlap_matches_windows() {
    use adv_cpu::body::{GuestMem, Scratch};
    // Windows 11, i686: 87 lengths (0..65 plus both sides of 80/96/112/
    // 128/256/512/1024), 16 source alignments, displacements 1..32.
    // FNV64 folds length/alignment/displacement, relative EAX, LastError,
    // and FNV32 of the whole 4 KiB data page for every returning call.
    // Faults are at the entry; A64-CALL-4 permits leaving no partial writes.
    let golden = [
        ("strcpy", 10480, 0x2669460801a819c1u64),
        ("wcscpy", 44544, 0xcc44497392c08fb6),
        ("strcat", 24, 0xa4a8d98bd156332e),
        ("wcscat", 19328, 0x4a30339f44241035),
    ];
    let mut lengths: Vec<u32> = (0..=65).collect();
    lengths.extend([
        79, 80, 81, 95, 96, 97, 111, 112, 113, 127, 128, 129, 255, 256, 257, 511, 512, 513, 1023,
        1024, 1025,
    ]);
    for module in ["ntdll.dll", "msvcrt.dll", "ucrtbase.dll"] {
        for (name, expected_count, expected_hash) in golden {
            let body = bodies()
                .find(|body| body.name == format!("{module}!{name}"))
                .unwrap()
                .direct
                .unwrap();
            let width = if name.starts_with('w') { 2 } else { 1 };
            let mut cpu = guest();
            let mut scratch = Scratch::default();
            let mut count = 0;
            let mut hash = 0xcbf29ce484222325u64;
            for &len in &lengths {
                for align in 0..16 {
                    for delta in 1..=32 {
                        for (i, byte) in cpu.bytes[5 * PAGE..6 * PAGE].iter_mut().enumerate() {
                            *byte = (1 + (i * 37 + 11) % 251) as u8;
                        }
                        let src = 0x5100 + align;
                        cpu.bytes[(src + len * width) as usize..(src + (len + 1) * width) as usize]
                            .fill(0);
                        let result = (body.full)(
                            &mut GuestMem::new(&mut cpu, &mut scratch),
                            [src + delta, src, 0, 0, 0, 0, 0],
                        );
                        let Ok(result) = result else { continue };
                        count += 1;
                        let page = cpu.bytes[5 * PAGE..6 * PAGE]
                            .iter()
                            .fold(2166136261u32, |h, b| {
                                (h ^ u32::from(*b)).wrapping_mul(16777619)
                            });
                        for value in [
                            len,
                            align,
                            delta,
                            (result.value as u32).wrapping_sub(src + delta),
                            0x1234abcd,
                            page,
                        ] {
                            for byte in value.to_le_bytes() {
                                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
                            }
                        }
                    }
                }
            }
            assert_eq!(
                (count, hash),
                (expected_count, expected_hash),
                "{module}!{name}"
            );
        }
    }
}

// spec: NAT-BODY-1, NAT-BODY-6
#[test]
fn crt_comparison_lengths_match_windows() {
    use adv_cpu::body::{GuestMem, Scratch};
    // Same i686 Windows sweep as crt_right_overlap_matches_windows, with
    // both operand orders and a mismatch at (displacement - 1) % length.
    // No threshold through 1025 changes sign/difference conventions.
    let mut lengths: Vec<u32> = (0..=65).collect();
    lengths.extend([
        79, 80, 81, 95, 96, 97, 111, 112, 113, 127, 128, 129, 255, 256, 257, 511, 512, 513, 1023,
        1024, 1025,
    ]);
    for module in [
        "ntdll.dll",
        "msvcrt.dll",
        "ucrtbase.dll",
        "msvcr70.dll",
        "msvcr71.dll",
        "msvcr80.dll",
        "msvcr90.dll",
        "msvcr100.dll",
        "msvcr110.dll",
        "msvcr120.dll",
        "msvcrtd.dll",
    ] {
        for (name, width) in [
            ("strcmp", 1),
            ("strncmp", 1),
            ("wcscmp", 2),
            ("wcsncmp", 2),
            ("memcmp", 1),
        ] {
            let body = bodies()
                .find(|body| body.name == format!("{module}!{name}"))
                .unwrap()
                .direct
                .unwrap();
            let difference = if name == "wcsncmp" {
                24536
            } else if name == "strncmp"
                && matches!(
                    module,
                    "ntdll.dll"
                        | "msvcrt.dll"
                        | "msvcr80.dll"
                        | "msvcr90.dll"
                        | "msvcr100.dll"
                        | "msvcrtd.dll"
                )
            {
                216
            } else {
                1
            };
            let mut cpu = guest();
            let mut scratch = Scratch::default();
            for &len in &lengths {
                for align in 0..16 {
                    for delta in 1..=32 {
                        let a = 0x2100 + align;
                        let b = 0x3100 + delta % 16;
                        for at in [a, b] {
                            cpu.bytes[at as usize..(at + len * width) as usize].fill(0x41);
                            cpu.bytes
                                [(at + len * width) as usize..(at + (len + 1) * width) as usize]
                                .fill(0);
                        }
                        if len != 0 {
                            let offset = (delta - 1) % len * width;
                            cpu.bytes[(a + offset) as usize] = 0x11;
                            cpu.bytes[(b + offset) as usize] = 0xe9;
                            if width == 2 {
                                cpu.bytes[(a + offset + 1) as usize] = 0x14;
                                cpu.bytes[(b + offset + 1) as usize] = 0x73;
                            }
                        }
                        let (a, b, sign) = if delta & 1 == 0 {
                            (a, b, -1i32)
                        } else {
                            (b, a, 1)
                        };
                        let actual = (body.full)(
                            &mut GuestMem::new(&mut cpu, &mut scratch),
                            [a, b, len, 0, 0, 0, 0],
                        )
                        .unwrap();
                        assert_eq!(
                            actual.value as u32,
                            if len == 0 {
                                0
                            } else {
                                (difference * sign) as u32
                            },
                            "{module}!{name}: length {len}, alignment {align}, displacement {delta}"
                        );
                    }
                }
            }
        }
    }
}

// spec: NAT-BODY-20, NAT-BODY-15, NAT-BODY-17, A64-CALL-4
#[test]
fn comparisons_cross_pages_without_allocating() {
    nls::check_comparison_memory(&mut machine().cpu);
}

// spec: NAT-BODY-21, NAT-BODY-1, NAT-BODY-15
#[test]
fn create_key_guard_stops_only_identical_self_recursion() {
    use adv_cpu::backend::Reg;
    let mut machine = machine();
    let context = machine
        .spawn("create-key-guard", PARK_ADDR, &[], 0x10000)
        .unwrap();
    let mut cpu = guest();
    let entry = 0x7bea_5dc0;
    let end = entry + 0x2c0;
    machine
        .ext
        .get_or_default::<CreateKeyGuard>()
        .register(0, entry, end);
    let call_guard = |machine: &mut Machine<adv_cpu::Cpu>,
                      cpu: &mut TestGuest,
                      esp: u32,
                      ebp: u32,
                      retkey: u32,
                      hkey: u32,
                      ret: u32,
                      len: u16,
                      buf: u32| {
        cpu.set_reg(Reg::Esp, esp);
        cpu.set_reg(Reg::Ebp, ebp);
        cpu.set_reg(Reg::Eax, retkey);
        cpu.set_reg(Reg::Edx, hkey);
        cpu.write_u32(esp, ret).unwrap();
        cpu.write_u32(esp + 4, u32::from(len)).unwrap();
        cpu.write_u32(esp + 8, buf).unwrap();
        let mut env = Env {
            cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            context,
            thunk: 0,
        };
        ALLOCATIONS.set(0);
        COUNTING.set(true);
        let result = create_key_guard(&mut env);
        COUNTING.set(false);
        assert_eq!(ALLOCATIONS.get(), 0);
        result
    };

    let retkey = 0x5000;
    let buf = 0x5100;
    let hkey = 0x0181_0000;
    cpu.write_u32(retkey, 0xdead_beef).unwrap();

    // 1. Fresh top-level call declines without mutating *retkey.
    let esp0 = 0x7c00;
    assert_eq!(
        call_guard(
            &mut machine,
            &mut cpu,
            esp0,
            0x7d00,
            retkey,
            hkey,
            0x7be8_1000,
            14,
            buf
        ),
        None
    );
    assert_eq!(cpu.read_u32(retkey).unwrap(), 0xdead_beef);

    // 2. Recursive call with shorter prefix declines.
    let esp1 = esp0 - 0x5c;
    assert_eq!(
        call_guard(
            &mut machine,
            &mut cpu,
            esp1,
            esp0 - 4,
            retkey,
            hkey,
            entry + 0x20b,
            8,
            buf
        ),
        None
    );
    assert_eq!(cpu.read_u32(retkey).unwrap(), 0xdead_beef);

    // 3. Recursive call with a newly opened parent handle declines.
    let esp2 = esp1 - 0x5c;
    assert_eq!(
        call_guard(
            &mut machine,
            &mut cpu,
            esp2,
            esp1 - 4,
            retkey,
            hkey + 0x10,
            entry + 0x13b,
            8,
            buf
        ),
        None
    );
    assert_eq!(cpu.read_u32(retkey).unwrap(), 0xdead_beef);

    // 4. Direct self-recursion with identical (hkey, len, buf) from immediate
    // live caller frame zeroes *retkey and returns STATUS_OBJECT_NAME_NOT_FOUND.
    let esp3 = esp2 - 0x5c;
    assert_eq!(
        call_guard(
            &mut machine,
            &mut cpu,
            esp3,
            esp2 - 4,
            retkey,
            hkey + 0x10,
            entry + 0x13b,
            8,
            buf
        ),
        Some(u64::from(crate::status::OBJECT_NAME_NOT_FOUND))
    );
    assert_eq!(cpu.read_u32(retkey).unwrap(), 0);

    // 5. A stale frame at a higher esp with a different ebp must not false-match
    // when a later deeper top-level call splits into the same prefix.
    cpu.write_u32(retkey, 0xcafe_babe).unwrap();
    let esp_outer_deep = esp0 - 0x40; // < esp0, so esp0 is still > esp_outer_deep
    assert_eq!(
        call_guard(
            &mut machine,
            &mut cpu,
            esp_outer_deep,
            0x7c80,
            retkey,
            hkey,
            0x7be8_1000,
            20,
            buf
        ),
        None
    );
    let esp_inner_deep = esp_outer_deep - 0x5c;
    assert_eq!(
        call_guard(
            &mut machine,
            &mut cpu,
            esp_inner_deep,
            esp_outer_deep - 4,
            retkey,
            hkey,
            entry + 0x20b,
            14,
            buf
        ),
        None
    );
    assert_eq!(cpu.read_u32(retkey).unwrap(), 0xcafe_babe);
}

/// A DEFLATE block of fixed codes for `(length, distance)` matches, or
/// literals where the distance is zero, then its end.
fn fixed_block(tokens: &[(u32, u32)]) -> Vec<u8> {
    let mut bits = Vec::new();
    let mut emit = |value: u32, len: u32| bits.extend((0..len).map(|n| (value >> n) as u8 & 1));
    let code = |value: u32, len: u32| value.reverse_bits() >> (32 - len);
    for &(value, distance) in tokens {
        if distance == 0 {
            emit(code(0x30 + value, 8), 8);
        } else {
            assert!((3..=10).contains(&value), "lengths without extra bits");
            emit(code(value - 2, 7), 7);
            // Codes 0 to 3 have no extra bits; code 18 covers 513 to 768.
            if distance <= 4 {
                emit(code(distance - 1, 5), 5);
            } else {
                emit(code(18, 5), 5);
                emit(distance - 513, 8);
            }
        }
    }
    emit(0, 7);
    let mut bytes: Vec<u8> = bits
        .chunks(8)
        .map(|byte| {
            byte.iter()
                .enumerate()
                .fold(0, |all, (n, bit)| all | bit << n)
        })
        .collect();
    bytes.extend([0; 12]);
    bytes
}

/// zlib's root tables for the fixed codes: operation, bits and value.
fn fixed_tables() -> (Vec<u8>, Vec<u8>) {
    let entry = |op: u8, bits: u8, value: u16| {
        let value = value.to_le_bytes();
        [op, bits, value[0], value[1]]
    };
    let mut literals = vec![[0; 4]; 512];
    let mut fill = |code: u32, bits: u32, entry: [u8; 4]| {
        let first = (code.reverse_bits() >> (32 - bits)) as usize;
        for at in (first..512).step_by(1 << bits) {
            literals[at] = entry;
        }
    };
    for value in 0..144 {
        fill(0x30 + value, 8, entry(0, 8, value as u16));
    }
    fill(0, 7, entry(96, 7, 0));
    for value in 1..=8 {
        fill(value, 7, entry(16, 7, value as u16 + 2));
    }
    let mut distances = [entry(64, 5, 0); 32];
    for value in 0..4u32 {
        distances[(value.reverse_bits() >> 27) as usize] = entry(16, 5, value as u16 + 1);
    }
    distances[(18u32.reverse_bits() >> 27) as usize] = entry(16 + 8, 5, 513);
    (literals.concat(), distances.concat())
}

const STREAM: u32 = 0x2100;
const STATE: u32 = 0x3000;
const LITERALS: u32 = 0x1000;
const OUTPUT: u32 = 0x5000;
const WINDOW: u32 = 0x7000;
/// The page after this one is inaccessible, so nothing past the 128 bytes of
/// a fixed distance table can be read.
const DISTANCES: u32 = 0x5f80;

/// zlib 1.2.4's assembly version.
const MASM: zlib::InflateLayout = zlib::InflateLayout {
    shift: 4,
    end_of_block: 11,
    bad_data: 26,
    too_far: zlib::TooFar::Window,
};

// spec: NAT-BODY-11
#[test]
fn packed_inflate_layouts_keep_every_version() {
    use zlib::{InflateLayout, TooFar};
    for shift in [0, 4, 12] {
        for (end_of_block, bad_data) in [(11, 26), (16191, 16209)] {
            for too_far in [TooFar::Sane(7108 - shift), TooFar::Have, TooFar::Window] {
                let layout = InflateLayout {
                    shift,
                    end_of_block,
                    bad_data,
                    too_far,
                };
                assert_eq!(InflateLayout::unpack(layout.pack()), layout);
                assert_eq!(layout.literals(), 852);
            }
        }
    }
    // Chromium's root index is a bit longer.
    let larger = InflateLayout {
        too_far: TooFar::Sane(9028),
        ..InflateLayout::WINE
    };
    assert_eq!(larger.literals(), 1332);
}

/// Runs one batch with the state layout of `body` and returns the output, the
/// consumed input, the space left, the mode, the message, and hold and bits.
fn deflate_batch(
    body: adv_cpu::body::Body,
    shift: u32,
    input: (u32, &[u8]),
    avail: [u32; 2],
    window: [u32; 3],
    mode: u32,
) -> Result<(TestGuest, [u32; 6]), adv_cpu::body::Stop> {
    let mut cpu = guest();
    let (literals, distances) = fixed_tables();
    for (at, bytes) in [
        (LITERALS, literals.as_slice()),
        (DISTANCES, &distances),
        // The pinned layout checks the longest dynamic table.
        (0x2200, &distances),
        (input.0, input.1),
        (
            WINDOW,
            &std::array::from_fn::<u8, 4096, _>(|i| i as u8 ^ 0x5a),
        ),
    ] {
        cpu.bytes[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
    }
    for (at, value) in [
        (STREAM, input.0),
        (STREAM + 4, avail[0]),
        (STREAM + 12, OUTPUT),
        (STREAM + 16, avail[1]),
        (STREAM + 28, STATE),
        (STATE + 4 - shift, mode),
        (STATE + 44 - shift, window[0]),
        (STATE + 48 - shift, window[1]),
        (STATE + 52 - shift, window[2]),
        (STATE + 56 - shift, WINDOW),
        (STATE + 80 - shift, LITERALS),
        (
            STATE + 84 - shift,
            if shift == 0 { 0x2200 } else { DISTANCES },
        ),
        (STATE + 88 - shift, 9),
        (STATE + 92 - shift, 5),
        (STATE + 7108, 1),
    ] {
        cpu.bytes[at as usize..at as usize + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut scratch = adv_cpu::body::Scratch::default();
    let [packed, sane] = MASM.pack();
    (body.full)(
        &mut adv_cpu::body::GuestMem::new(&mut cpu, &mut scratch),
        [STREAM, avail[1], 0x1111, 0x2222, 0x3333, packed, sane],
    )?;
    let word =
        |at: u32| u32::from_le_bytes(cpu.bytes[at as usize..at as usize + 4].try_into().unwrap());
    let result = [
        word(STREAM).wrapping_sub(input.0),
        word(STREAM + 16),
        word(STATE + 4 - shift),
        word(STREAM + 24),
        word(STATE + 60 - shift),
        word(STATE + 64 - shift),
    ];
    assert_eq!(word(STREAM + 4), avail[0].wrapping_sub(result[0]));
    assert_eq!(word(STREAM + 12), OUTPUT + avail[1] - result[1]);
    Ok((cpu, result))
}

fn deflate_body(name: &str) -> adv_cpu::body::Body {
    let body = BODIES.iter().find(|body| body.name == name).unwrap();
    body.direct.unwrap()
}

// spec: NAT-BODY-11
#[test]
fn static_deflate_batches_match_the_pinned_layout() {
    let pinned = deflate_body("windowscodecs.dll!inflate_fast");
    let masm = deflate_body(zlib::STATIC_INFLATE_FAST);
    let mut tokens: Vec<_> = (1..90).map(|value| (value, 0)).collect();
    tokens.extend([(10, 1), (9, 4), (3, 2), (10, 600), (10, 513), (7, 3)]);
    tokens.extend((0..600).map(|value| (value % 144, 0)));
    let block = fixed_block(&tokens);
    assert!(block.len() < 0xb00, "clear of the pinned state's tail");
    for avail_out in [258, 300, 0xc00] {
        for window in [[4096, 4096, 0], [4096, 4096, 100], [4096, 700, 700]] {
            let avail = [block.len() as u32, avail_out];
            let (expected, mut a) =
                deflate_batch(pinned, 0, (0x4000, &block), avail, window, 16200).unwrap();
            let (actual, b) = deflate_batch(masm, 4, (0x4000, &block), avail, window, 18).unwrap();
            // TYPE, or still LEN.
            a[2] = if a[2] == 16191 { 11 } else { 18 };
            assert_eq!(a, b, "{avail_out} {window:?}");
            let output = OUTPUT as usize..OUTPUT as usize + 0xc00;
            assert!(expected.bytes[output.clone()] == actual.bytes[output.clone()]);
            assert!(expected.bytes[output].iter().any(|&byte| byte != 0));
        }
    }
}

// spec: NAT-BODY-1, NAT-BODY-11
#[test]
fn static_deflate_batches_stop_where_the_guest_would_not_read() {
    use adv_cpu::body::Stop;
    let body = deflate_body(zlib::STATIC_INFLATE_FAST);
    let block = fixed_block(&(0..40).map(|value| (value, 0)).collect::<Vec<_>>());
    // The claimed input runs through the inaccessible page after the stream.
    let at = DISTANCES - block.len() as u32;
    let claimed = [0x0010_0000, 0x400];
    let (cpu, result) = deflate_batch(body, 4, (at, &block), claimed, [0; 3], 18).unwrap();
    assert_eq!(result[2], 11);
    assert_eq!(
        cpu.bytes[OUTPUT as usize..OUTPUT as usize + 40],
        std::array::from_fn::<u8, 40, _>(|i| i as u8)
    );
    // The claimed output does too, but the block ends before it.
    let long = [block.len() as u32, 0x0010_0000];
    let (_, result) = deflate_batch(body, 4, (0x4000, &block), long, [0; 3], 18).unwrap();
    assert_eq!((result[1], result[2]), (long[1] - 40, 11));
    // Too little checked input or output leaves the whole batch to the guest.
    let tail = 0x6000 - 5;
    for (input, avail) in [
        ((tail, &[0; 5][..]), [64, 0x400]),
        ((0x4000, &block), [64, 257]),
    ] {
        assert!(matches!(
            deflate_batch(body, 4, input, avail, [0; 3], 18),
            Err(Stop::Guest)
        ));
    }
}

// spec: NAT-BODY-11
#[test]
fn static_deflate_batches_report_bad_distances() {
    let body = deflate_body(zlib::STATIC_INFLATE_FAST);
    let block = fixed_block(&[(1, 0), (10, 600), (2, 0)]);
    let avail = [block.len() as u32, 0x400];
    let run = |window| {
        deflate_batch(body, 4, (0x4000, &block), avail, window, 18)
            .unwrap()
            .1
    };
    let result = run([0; 3]);
    assert_eq!((result[1], result[2], result[3]), (0x400 - 1, 26, 0x3333));
    assert_eq!(run([4096, 4096, 0])[2], 11);
}
