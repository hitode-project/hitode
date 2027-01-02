use super::*;

// spec: NT-SYS-2
#[test]
fn sparse_reservations_preserve_recommits_and_release_holes() {
    let mut vm = Vm64::new(SparseMemory::new(3));
    let base = GuestVa(1 << 32);
    let size = 1 << 35;
    vm.reserve(Placement::Fixed(base), size).unwrap();
    assert!(vm.reserve(Placement::Fixed(base), PAGE).is_err());
    assert_ne!(vm.reserve(Placement::Hint(base), PAGE).unwrap(), base);
    assert!(vm.reserve(Placement::TopDown, PAGE).unwrap() > base);
    let middle = GuestVa(base.0 + PAGE);
    vm.commit(middle, PAGE, RW).unwrap();
    vm.memory.write(middle.0, &[7]).unwrap();
    assert_eq!(vm.commit(base, PAGE * 4, RW), Err(MemoryError::PageLimit));
    assert!(vm.memory.page_permissions(base.0).is_none());
    vm.commit(base, PAGE * 3, RX).unwrap();
    assert!(vm.memory.write(middle.0, &[0]).is_err());
    vm.guard(middle).unwrap();
    let mut byte = [0];
    assert!(vm.memory.read(middle.0, &mut byte).is_err());
    assert!(vm.take_guard(middle).unwrap());
    assert!(!vm.take_guard(middle).unwrap());
    vm.memory.read(middle.0, &mut byte).unwrap();
    assert_eq!(byte, [7]);
    vm.decommit(middle, PAGE).unwrap();
    vm.commit(middle, PAGE, RW).unwrap();
    vm.memory.read(middle.0, &mut byte).unwrap();
    assert_eq!(byte, [0]);
    vm.unmap(base).unwrap();
    vm.reserve(Placement::Fixed(base), size).unwrap();
    assert!(vm.memory.page_permissions(middle.0).is_none());
}

// spec: A64-AMD64-2, NT-SYS-2
#[cfg(unix)]
#[test]
fn only_runtime_allocations_prefer_the_window_then_spill_within_limits() {
    let end = 8 * GRANULE;
    let mut vm = Vm64::new(SparseMemory::with_aperture(1, GuestVa(0), end as usize).unwrap());
    assert_eq!(
        vm.reserve(Placement::TopDown, GRANULE),
        Ok(GuestVa(USER_END - GRANULE))
    );
    let outside = GuestVa(end + GRANULE);
    assert_eq!(vm.reserve(Placement::Hint(outside), PAGE), Ok(outside));
    vm.reserve(Placement::Fixed(GuestVa(end - GRANULE)), GRANULE)
        .unwrap();
    let reserve = |vm: &mut Vm64| {
        vm.reserve_in(
            Placement::ApertureTopDown,
            GRANULE,
            5 * GRANULE..end + 4 * GRANULE,
            2 * GRANULE,
        )
    };
    assert_eq!(reserve(&mut vm), Ok(GuestVa(end - 2 * GRANULE)));
    assert_eq!(reserve(&mut vm), Ok(GuestVa(end + 2 * GRANULE)));
    assert_eq!(reserve(&mut vm), Ok(GuestVa(end)));
    assert_eq!(reserve(&mut vm), Err(MemoryError::PageLimit));
    assert_eq!(vm.reserve(Placement::BottomUp, PAGE), Ok(GuestVa(GRANULE)));
}

#[test]
fn ms_thunk_returns_to_syscall_above_four_gib() {
    let mut m = Machine64::new(8);
    let thunk = m.vm.install_thunks(&[42]).unwrap();
    let stack = Stack64::new(&mut m.vm, 0x10000, 4096).unwrap();
    let code = m.vm.allocate(Placement::TopDown, PAGE).unwrap();
    m.vm.memory
        .write(code.0, &[0xff, 0xd0, 0x0f, 5, 0xcc])
        .unwrap();
    m.vm.protect(code, PAGE, RX).unwrap();
    m.state.rip = code.0;
    m.state.regs[0] = thunk.0;
    m.state.regs[1] = stack.top.0;
    m.state.regs[RSP] = stack.top.0 - 48;
    m.vm.memory
        .write(stack.top.0 - 16, &thunk.0.to_le_bytes())
        .unwrap();
    assert_eq!(m.run(3), Stop64::HostCall(42));
    assert_eq!(m.argument(0), Ok(stack.top.0));
    assert_eq!(m.argument(4), Ok(thunk.0));
    m.state.regs[0] = 37;
    assert_eq!(m.run(2), Stop64::Syscall(37));
    assert_eq!(m.state.regs[1], code.0 + 4);
    assert_eq!(m.run(1), Stop64::Breakpoint);
}

#[test]
fn thunk_registration_ends_with_its_backing_page() {
    let mut m = Machine64::new(1);
    let at = m.vm.install_thunks(&[17]).unwrap();
    m.vm.unmap(at).unwrap();
    m.vm.allocate(Placement::Fixed(at), PAGE).unwrap();
    m.vm.memory.write(at.0, &[0xcc, 0xc3]).unwrap();
    m.vm.protect(at, PAGE, RX).unwrap();
    m.state.rip = at.0;
    assert_eq!(m.run(1), Stop64::Breakpoint);
}

// spec: NT-PROC-2
#[test]
fn rejected_switch_keeps_both_architectures_and_dispatch_stacks() {
    let mut m = Machine64::new(1);
    m.state.fs_base = 0x1_0000_0040;
    m.state.gs_base = 0x2_0000_0000;
    m.state.xmm[15] = [9; 16];
    let mut next = m.capture(vec![11, 12]);
    next.state.abi = adv_cpu::GuestAbi::SysV64;
    next.state.regs[15] = 32;
    next.state.gs_base = GuestVa(1 << 47);
    let mut active = vec![1];
    let before = m.state.clone();
    let parked = next.state.clone();
    assert!(m.switch(&mut active, &mut next).is_err());
    assert_eq!((&m.state, &next.state), (&before, &parked));
    assert_eq!(active, [1]);
    assert_eq!(next.thread, [11, 12]);
    next.state.gs_base = GuestVa(0x3_0000_0000);
    let mut other = Machine64::new(1);
    assert_eq!(
        other.switch(&mut active, &mut next),
        Err(SwitchError::AddressSpace)
    );
    m.switch(&mut active, &mut next).unwrap();
    assert_eq!(active, [11, 12]);
    assert_eq!(m.state.regs[15], 32);
    assert_eq!(m.abi, adv_cpu::GuestAbi::SysV64);
    m.switch(&mut active, &mut next).unwrap();
    assert_eq!(m.state, before);
    assert_eq!(active, [1]);
}

// spec: A64-AMD64-2, A64-MEM-11
#[cfg(unix)]
#[test]
fn shared_guest_stores_reach_the_device_until_unmap() {
    let at = GuestVa(1 << 32);
    let mut m = Machine64::with_aperture(3, at, GRANULE as usize).unwrap();
    let shared = m.vm.map_shared(at, 2 * PAGE, RW).unwrap();
    let code = m.vm.allocate(Placement::TopDown, PAGE).unwrap();
    // inc dword ptr [rcx] across the page boundary, then break.
    m.vm.memory.write(code.0, &[0xff, 0x01, 0xcc]).unwrap();
    m.vm.protect(code, PAGE, RX).unwrap();
    let offset = PAGE - 2;
    let value = at.0 + offset;
    m.vm.memory.write(value, &0xffffu32.to_le_bytes()).unwrap();
    assert_eq!(shared.read_alias.load_u8(offset as usize), 0xff);
    m.state.regs[1] = value;
    m.state.rip = code.0;
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    let mut bytes = [0; 4];
    shared.read_alias.copy_into(offset as usize, &mut bytes);
    assert_eq!(u32::from_le_bytes(bytes), 0x10000);
    m.vm.unmap(at).unwrap();
    assert!(matches!(
        m.vm.memory.read(value, &mut bytes),
        Err(MemoryError::Unmapped(_))
    ));
    m.vm.allocate(Placement::Fixed(at), 2 * PAGE).unwrap();
    m.vm.memory.write(value, &[0; 4]).unwrap();
    drop(m);
    assert_eq!(shared.read_alias.load_u8(PAGE as usize), 1);
}

// spec: NT-SYS-1, EXEC-CORE-6
#[cfg(unix)]
#[test]
fn shared_provider_rolls_back_partial_maps_and_retains_the_device_alias() {
    use adv_sync::shared::SharedReadView;
    use std::sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    };

    struct Samples(AtomicU8);
    impl SharedReadView for Samples {
        fn len(&self) -> usize {
            GRANULE as usize
        }
        fn load_u8(&self, i: usize) -> u8 {
            if i == 0 {
                self.0.load(Ordering::Relaxed)
            } else {
                0
            }
        }
    }

    let at = GuestVa(USER_END - GRANULE);
    let mut m = Machine64::with_aperture(16, at, GRANULE as usize).unwrap();
    let error =
        m.vm.map_shared_with(at, GRANULE, RW, |memory, start, len, perm| {
            memory.map_zeroed(start + len - PAGE, PAGE, perm)?;
            Err(MemoryError::HostMapping)
        });
    assert!(matches!(error, Err(MemoryError::HostMapping)));
    assert_eq!(m.vm.reservation_count(), 0);
    assert!(m.vm.memory.page_permissions(USER_END - PAGE).is_none());
    for (base, len) in [
        (at, GRANULE + PAGE),
        (at, PAGE + 1),
        (GuestVa(at.0 + 1), PAGE),
    ] {
        assert!(
            m.vm.map_shared_with(base, len, RW, |_, _, _, _| unreachable!())
                .is_err()
        );
    }
    let thunk = m.vm.install_thunks(&[9]).unwrap();
    assert_eq!(thunk, at);
    m.state.rip = at.0;
    assert_eq!(m.run_until_exit(), Stop64::HostCall(9));
    assert!(
        m.vm.map_shared_with(at, GRANULE, RW, |_, _, _, _| unreachable!())
            .is_err()
    );
    m.vm.unmap(at).unwrap();

    let samples = Arc::new(Samples(AtomicU8::new(0)));
    let shared =
        m.vm.map_shared_with(at, GRANULE, RW, |memory, start, len, perm| {
            memory.map_zeroed(start, len, perm)?;
            Ok(samples.clone())
        })
        .unwrap();
    samples.0.store(42, Ordering::Relaxed);
    assert_eq!(shared.read_alias.load_u8(0), 42);
    m.vm.memory.write(at.0, &[0xcc]).unwrap();
    m.vm.protect(at, PAGE, RX).unwrap();
    assert!(m.vm.memory.write(at.0, &[0x90]).is_err());
    m.state.rip = at.0;
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    let generation = m.vm.memory.code_generation();
    m.vm.protect(at, PAGE, RW).unwrap();
    m.vm.memory.write(at.0, &[0x90, 0xcc]).unwrap();
    assert_ne!(generation, m.vm.memory.code_generation());
    m.vm.protect(at, PAGE, RX).unwrap();
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    assert_eq!(m.state.rip, at.0 + 1);
    let generation = m.vm.memory.code_generation();
    m.vm.unmap(shared.guest_base).unwrap();
    assert_ne!(generation, m.vm.memory.code_generation());
    assert_eq!(m.vm.reservation_count(), 0);
    drop(samples);
    m.vm.allocate(Placement::Fixed(at), PAGE).unwrap();
    m.vm.memory.write(at.0, &[99]).unwrap();
    assert_eq!(shared.read_alias.load_u8(0), 42);
}

// spec: NT-SYS-2
#[test]
fn guard_growth_keeps_the_last_live_page_at_capacity() {
    let mut vm = Vm64::new(SparseMemory::new(4));
    let mut stack = Stack64::new(&mut vm, GRANULE, PAGE).unwrap();
    for _ in 0..2 {
        let old_guard = GuestVa(stack.limit.0 - PAGE);
        assert!(vm.is_guard(old_guard));
        stack.grow(&mut vm, old_guard).unwrap();
        vm.memory.write(old_guard.0, &[37]).unwrap();
    }
    let limit = stack.limit;
    let guard = GuestVa(limit.0 - PAGE);
    assert_eq!(stack.grow(&mut vm, guard), Err(MemoryError::PageLimit));
    assert_eq!(stack.limit, limit);
    assert!(vm.is_guard(guard));
    assert!(vm.memory.page_permissions(guard.0 - PAGE).is_none());
    let mut value = [0];
    vm.memory.read(limit.0, &mut value).unwrap();
    assert_eq!(value, [37]);
}

#[test]
fn step_limit_also_honors_the_backend_deadline() {
    use std::time::Duration;
    let mut machine = Machine64::new(1);
    let code = machine.vm.allocate(Placement::BottomUp, PAGE).unwrap();
    machine.vm.memory.write(code.0, &[0x90, 0xcc]).unwrap();
    machine.vm.protect(code, PAGE, RX).unwrap();
    machine.state.rip = code.0;
    machine.cpu.set_execution_budget(Some(Duration::ZERO));
    assert_eq!(machine.run(2), Stop64::Budget);
    assert_eq!(machine.state.rip, code.0);
    machine.cpu.set_execution_budget(None);
    assert_eq!(machine.run(2), Stop64::Breakpoint);
    assert_eq!(machine.state.rip, code.0 + 1);
}

#[cfg(all(unix, target_arch = "aarch64"))]
mod benchmarks {
    use super::*;

    const EXE: GuestVa = GuestVa(0x1_4000_0000);

    fn measure(name: &str, m: &mut Machine64, code: &[u8], iterations: u32, entries: u32) {
        m.vm.allocate(Placement::Fixed(EXE), PAGE).unwrap();
        m.vm.memory.write(EXE.0, code).unwrap();
        m.vm.protect(EXE, PAGE, RX).unwrap();
        m.state.rip = EXE.0;
        m.state.regs[1] = u64::from(iterations);
        let initial = m.state.clone();
        let mut times = Vec::new();
        for frame in 0..22 {
            m.state = initial.clone();
            let start = std::time::Instant::now();
            let exit = m.run_until_exit();
            if frame > 0 {
                times.push(start.elapsed());
            }
            assert_eq!(exit, Stop64::Breakpoint);
            assert_eq!(m.state.regs[1], 0);
        }
        assert_eq!(m.interpreter_fallbacks(), 0);
        assert_eq!(m.observed_entries()[0], (EXE.0, 22 * entries));
        times.sort_unstable();
        eprintln!("{name} median {:?}", times[10]);
    }

    // spec: A64-AMD64-2
    #[test]
    #[ignore = "4 MiB release benchmark"]
    fn uma_shared_write() {
        const LEN: usize = 4 << 20;
        let mut m = Machine64::with_adaptive_aperture(1025).unwrap();
        let dst = 0x10_0000;
        let view =
            m.vm.map_shared(GuestVa(dst), LEN as u64, RW)
                .unwrap()
                .read_alias;
        m.state.regs[7] = dst;
        m.state.xmm[0] = std::array::from_fn(|i| i as u8 + 1);
        // movups [rdi],xmm0; add rdi,16; dec ecx; jnz head; int3
        let code = [
            0x0f, 0x11, 7, 0x48, 0x83, 0xc7, 16, 0xff, 0xc9, 0x75, 0xf5, 0xcc,
        ];
        measure(
            "uma-shared-write-4MiB",
            &mut m,
            &code,
            (LEN / 16) as u32,
            (LEN / 16) as u32,
        );
        let mut bytes = vec![0; LEN];
        view.copy_into(0, &mut bytes);
        assert!(
            bytes
                .as_chunks::<16>()
                .0
                .iter()
                .all(|v| *v == m.state.xmm[0])
        );
    }

    // spec: A64-AMD64-2
    #[test]
    #[ignore = "4 MiB release benchmark"]
    fn uma_shared_rep_stosq() {
        const LEN: usize = 4 << 20;
        let mut m = Machine64::with_adaptive_aperture(1025).unwrap();
        let dst = GuestVa(0x10_0000);
        let view = m.vm.map_shared(dst, LEN as u64, RW).unwrap().read_alias;
        m.state.regs[7] = dst.0;
        m.state.regs[0] = 0x0123_4567_89ab_cdef;
        let elements = (LEN / 8) as u32;
        measure(
            "uma-shared-rep-stosq-4MiB",
            &mut m,
            &[0xf3, 0x48, 0xab, 0xcc],
            elements,
            elements.div_ceil(65_536),
        );
        let mut bytes = vec![0; LEN];
        view.copy_into(0, &mut bytes);
        assert!(
            bytes
                .as_chunks::<8>()
                .0
                .iter()
                .all(|v| *v == m.state.regs[0].to_le_bytes())
        );
    }

    // spec: A64-AMD64-2
    #[test]
    #[ignore = "Win64 placement release benchmark"]
    fn realistic_win64_layout() {
        let mut m = Machine64::with_adaptive_aperture(64).unwrap();
        let stack = m.vm.allocate(Placement::ApertureTopDown, GRANULE).unwrap();
        let heap = m.vm.allocate(Placement::BottomUp, GRANULE).unwrap();
        let dll = m.vm.allocate(Placement::ApertureTopDown, GRANULE).unwrap();
        let aperture = m.vm.memory.aperture().unwrap();
        for base in [stack, heap, dll] {
            assert!(aperture.offset(base, GRANULE as usize).is_some());
        }
        m.state.regs[RSP] = stack.0 + GRANULE - 8;
        m.state.regs[6] = heap.0;
        m.state.regs[7] = dll.0;
        m.vm.memory.write(heap.0, &3u64.to_le_bytes()).unwrap();
        m.vm.memory.write(dll.0, &7u64.to_le_bytes()).unwrap();
        let code = [
            0x48, 0x03, 6, // add rax,[rsi]
            0x48, 0x89, 4, 0x24, // mov [rsp],rax
            0x48, 0x8b, 4, 0x24, // mov rax,[rsp]
            0x48, 0x03, 7, // add rax,[rdi]
            0xff, 0xc9, 0x75, 0xee, 0xcc, // dec ecx; jnz head; int3
        ];
        measure(
            "realistic-win64-layout",
            &mut m,
            &code,
            1_000_000,
            1_000_000,
        );
        assert_eq!(m.state.regs[0], 10_000_000);
    }
}

// spec: CODEC-MAP-1, CODEC-CALL-2
#[test]
fn bound_near_call_preserves_image_bytes_return_slot_and_page_lifetime() {
    let mut m = Machine64::new(8);
    let base = m.vm.allocate(Placement::TopDown, PAGE).unwrap();
    let target = GuestVa(base.0 + 6);
    let code = [0xe8, 1, 0, 0, 0, 0xcc, 0xc3];
    m.vm.memory.write(base.0, &code).unwrap();
    m.vm.protect(base, PAGE, RX).unwrap();
    m.state.rip = base.0;
    assert!(m.register_image_call(base, target, 23, move |state, _| {
        state.rip = target.0;
        Ok(())
    }));
    assert!(matches!(m.run(1), Stop64::Fault(Fault::Write(_))));
    assert_eq!(m.state.rip, base.0);
    let stack = Stack64::new(&mut m.vm, GRANULE, PAGE).unwrap();
    m.state.regs[RSP] = stack.top.0;
    assert_eq!(m.run(1), Stop64::HostCall(23));
    let mut returned = [0; 8];
    m.vm.memory.read(m.state.regs[RSP], &mut returned).unwrap();
    assert_eq!(u64::from_le_bytes(returned), base.0 + 5);
    assert_eq!(m.dispatch_host_call(23), Ok(true));
    assert_eq!(m.run(2), Stop64::Breakpoint);
    let mut bytes = [0; 7];
    m.vm.memory.read(base.0, &mut bytes).unwrap();
    assert_eq!(bytes, code);
    m.vm.protect(base, PAGE, RW).unwrap();
    m.vm.protect(base, PAGE, RX).unwrap();
    m.state.rip = base.0;
    assert_eq!(m.run(3), Stop64::Breakpoint);
}

// spec: PROC-CLOCK-6
#[test]
fn a_watched_run_tells_whether_its_state_returned() {
    let mut m = Machine64::new(8);
    let data = m.vm.allocate(Placement::BottomUp, PAGE).unwrap();
    let code = m.vm.allocate(Placement::BottomUp, PAGE).unwrap();
    let mut run = |body: &[u8], steps| {
        // `body`, then SYSCALL.
        m.vm.protect(code, PAGE, RW).unwrap();
        m.vm.memory.write(code.0, body).unwrap();
        let end = code.0 + body.len() as u64;
        m.vm.memory.write(end, &[0x0f, 0x05]).unwrap();
        m.vm.protect(code, PAGE, RX).unwrap();
        m.state.rip = code.0;
        m.state.regs[3] = data.0;
        m.watch_state(steps);
        let stop = m.run_until_exit();
        assert!(matches!(stop, Stop64::Syscall(_)), "{stop:?}");
        let watching = m.watching_state();
        let result = (watching, m.state_returned(), m.renew_watch(0));
        m.forget_state();
        result
    };
    // INC QWORD [RBX]; DEC QWORD [RBX]
    let (inc, dec) = ([0x48, 0xff, 0x03], [0x48, 0xff, 0x0b]);
    let both = [inc, dec].concat();
    assert_eq!(run(&inc, 100), (true, Some(false), 2));
    assert_eq!(run(&both, 100), (true, Some(true), 3));
    // RDTSC makes the time part of the state.
    assert_eq!(run(&[0x0f, 0x31], 100).1, None);
    // A spent allowance ends the proof, and the run goes on without it.
    assert_eq!(run(&both, 1), (false, None, 1));
    m.state.rip = code.0;
    m.set_execution_budget(Some(Duration::ZERO));
    m.watch_state(100);
    assert_eq!(m.run_until_exit(), Stop64::Budget);
    assert_eq!(m.state.rip, code.0);
    assert_eq!(m.renew_watch(0), 0);
    m.forget_state();
    let mut value = [0; 8];
    m.vm.memory.read(data.0, &mut value).unwrap();
    assert_eq!(u64::from_le_bytes(value), 1);
}

// spec: NT-PROC-2
#[test]
fn switch_caches_committed_tls_reservation_and_still_detects_retirement() {
    let mut m = Machine64::new(8);
    let fs_a = m.vm.allocate(Placement::BottomUp, PAGE).unwrap();
    let fs_b = m.vm.allocate(Placement::BottomUp, PAGE).unwrap();
    m.state.fs_base = fs_a.0;
    let mut parked = m.capture(2u32);
    parked.bind_fs(&m.vm, fs_b);
    let mut active = 1u32;

    // Repeated switches with unchanged mapping_generation hit VerifiedFs for both sides.
    for _ in 0..4 {
        m.switch(&mut active, &mut parked).unwrap();
        assert_eq!((active, m.state.fs_base), (2, fs_b.0));
        m.switch(&mut active, &mut parked).unwrap();
        assert_eq!((active, m.state.fs_base), (1, fs_a.0));
    }

    // Direct mutation of parked.state.fs_base invalidates the cached witness.
    let saved = parked.state.fs_base;
    parked.state.fs_base = fs_a;
    assert_eq!(
        m.switch(&mut active, &mut parked),
        Err(SwitchError::RetiredTls)
    );
    parked.state.fs_base = saved;
    m.switch(&mut active, &mut parked).unwrap();
    m.switch(&mut active, &mut parked).unwrap();

    // Unmapping and reallocating at the same address retires the parked TLS.
    m.vm.unmap(fs_b).unwrap();
    let reused = m.vm.allocate(Placement::Fixed(fs_b), PAGE).unwrap();
    assert_eq!(reused, fs_b);
    assert_eq!(
        m.switch(&mut active, &mut parked),
        Err(SwitchError::RetiredTls)
    );

    // Uncommitted reservations are never cached against mapping_generation.
    let reserved = m.vm.reserve(Placement::BottomUp, PAGE).unwrap();
    parked.bind_fs(&m.vm, reserved);
    m.vm.unmap(reserved).unwrap();
    assert_eq!(
        m.switch(&mut active, &mut parked),
        Err(SwitchError::RetiredTls)
    );
}

// spec: A64-AMD64-1, NT-PROC-2
#[test]
fn set_stack_bounds_isolates_shadow_return_stacks_between_threads() {
    let mut m = Machine64::new(16);
    let stack_a = Stack64::new(&mut m.vm, GRANULE, PAGE).unwrap();
    let stack_b = Stack64::new(&mut m.vm, GRANULE, PAGE).unwrap();
    let code = m.vm.allocate(Placement::TopDown, PAGE).unwrap();
    // entry (offset 0): call callee (+5 -> offset 10); int3 (offset 5)
    // callee (offset 10): int3; ret
    let bytes = [
        0xe8, 0x05, 0x00, 0x00, 0x00, // call +5 -> offset 10
        0xcc, // int3 (return site)
        0x90, 0x90, 0x90, 0x90, // pad to offset 10
        0xcc, // int3 inside callee
        0xc3, // ret
    ];
    m.vm.memory.write(code.0, &bytes).unwrap();
    m.vm.protect(code, PAGE, RX).unwrap();

    m.state.rip = code.0;
    m.state.regs[RSP] = stack_a.top.0 - 16;
    let mut thread_b = m.capture(stack_b);
    thread_b.state.rip = code;
    thread_b.state.regs[RSP] = stack_b.top.0 - 16;
    let mut active = stack_a;

    // Thread A calls callee and stops inside it.
    m.set_stack_bounds(active.bottom.0..active.top.0);
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    assert_eq!(m.state.rip, code.0 + 10);
    m.state.rip = code.0 + 11; // step past int3 to ret

    // Switch to thread B, call callee and complete its ret on its own fiber.
    m.switch(&mut active, &mut thread_b).unwrap();
    m.set_stack_bounds(active.bottom.0..active.top.0);
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    assert_eq!(m.state.rip, code.0 + 10);
    m.state.rip = code.0 + 11;
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    assert_eq!(m.state.rip, code.0 + 5);

    // Switch back to thread A and complete its ret cleanly on its own fiber.
    m.switch(&mut active, &mut thread_b).unwrap();
    m.set_stack_bounds(active.bottom.0..active.top.0);
    assert_eq!(m.run_until_exit(), Stop64::Breakpoint);
    assert_eq!(m.state.rip, code.0 + 5);
}

// spec: A64-AMD64-1, PROC-CLOCK-5
#[test]
fn reschedule_stop_is_distinct_from_budget_exceeded() {
    let mut m = Machine64::new(4);
    assert_eq!(m.stop(Exit64::Reschedule), Stop64::Reschedule);
    assert_eq!(
        m.stop(Exit64::BudgetExceeded {
            rip: GuestVa(0),
            budget: Duration::ZERO,
        }),
        Stop64::Budget
    );

    let code = m.vm.allocate(Placement::BottomUp, PAGE).unwrap();
    // dec rcx; pause; jne head; int3
    m.vm.memory
        .write(code.0, &[0x48, 0xff, 0xc9, 0xf3, 0x90, 0x75, 0xf9, 0xcc])
        .unwrap();
    m.vm.protect(code, PAGE, RX).unwrap();
    m.state.rip = code.0;
    m.state.regs[1] = 10_000;

    // A step-bounded run exhausts its step budget as Stop64::Budget.
    assert_eq!(m.run(2), Stop64::Budget);
    // A zero host time budget expires as Stop64::Budget.
    m.set_execution_budget(Some(Duration::ZERO));
    assert_eq!(m.run_until_exit(), Stop64::Budget);

    // On AArch64, a budgeted PAUSE spin burst yields Stop64::Reschedule before
    // the host time budget expires.
    #[cfg(target_arch = "aarch64")]
    {
        m.state.rip = code.0;
        m.state.regs[1] = 10_000;
        m.set_execution_budget(Some(Duration::from_secs(10)));
        assert_eq!(m.run_until_exit(), Stop64::Reschedule);
        assert!(m.state.regs[1] > 9_000);
    }
}

#[test]
fn host_interrupt_breaks_out_of_compute_only_amd64_loop() {
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    let mut m = Machine64::new(4);
    let flag = Arc::new(AtomicU32::new(0));
    m.set_host_interrupt_flag(flag.clone());
    m.set_host_interrupts(true);
    m.set_execution_budget(Some(Duration::from_secs(10)));

    let code = m.vm.allocate(Placement::BottomUp, PAGE).unwrap();
    // dec rcx; jne head; int3
    m.vm.memory
        .write(code.0, &[0x48, 0xff, 0xc9, 0x75, 0xfb, 0xcc])
        .unwrap();
    m.vm.protect(code, PAGE, RX).unwrap();
    m.state.rip = code.0;
    m.state.regs[1] = 100_000_000;

    let signaler = flag.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        signaler.fetch_or(adv_sync::pending::INTERRUPT, Ordering::Release);
    });
    let started = std::time::Instant::now();
    let stop = m.run_until_exit();
    let elapsed = started.elapsed();
    handle.join().unwrap();
    assert!(
        matches!(stop, Stop64::Backend(Exit64::Interrupted { .. })),
        "expected Interrupted from compute-only loop, got {stop:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "interrupt took too long: {elapsed:?}"
    );
}
