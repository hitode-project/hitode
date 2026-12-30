//! Unified AMD64 execution benchmark across all 4 engines:
//! Interpreter, legacy `RegisterJit`, Tier-1 Block JIT, and Tier-2 shared-SSA JIT.
//!
//! Usage:
//!   `cargo run -p adv-cpu --release --example amd64_bench [samples]`
//!
//! Inputs:
//! - `ADV_AMD64_BENCH_SCALE`: percentage of default iterations (1..=1000, default 100).
//! - `ADV_AMD64_BENCH_WORKLOADS`: comma-separated filter of workload names (default: all).
//!
//! Every engine's output register (`RAX`) must match the reference interpreter.
//! Cold runs use a fresh engine (measuring compilation + first execution),
//! while hot runs reuse the warm cache over multiple samples.

#[cfg(not(all(
    target_arch = "aarch64",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )
)))]
fn main() {
    println!("amd64_bench requires an AArch64 host (or qemu-aarch64 cross-execution)");
}

#[cfg(all(
    target_arch = "aarch64",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )
))]
fn main() {
    bench::run();
}

#[cfg(all(
    target_arch = "aarch64",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )
))]
mod bench {
    use adv_cpu::amd64::{
        GuestAddressSpace, PAGE_SIZE, Permissions, ScalarState, ScalarStep, ScalarStepError,
    };
    use adv_cpu::amd64_jit::{
        Amd64BlockEngine, Amd64SliceConfig, Amd64SliceOutcome, Amd64Stats, ReadFollow, RegisterJit,
        StepOutcome,
    };
    use iced_x86::code_asm::*;
    use std::ops::Range;
    use std::time::{Duration, Instant};

    const CODE_BASE: u64 = 0x1_4000_1000;
    const DATA_SRC: u64 = 0x2_0000_0000;
    const DATA_DST: u64 = 0x2_0000_4000;
    const DATA_PAGES: u64 = 4;
    const STACK_BASE: u64 = 0x3_0000_0000;
    const STACK_SIZE: u64 = 2 * PAGE_SIZE as u64;
    const ROOT_RSP: u64 = STACK_BASE + PAGE_SIZE as u64 + 0x800;
    const ROOT_RET: u64 = 0x4_0000_0008;
    const THUNK_BASE: u64 = 0x5_0000_0000;

    const RW: Permissions = Permissions {
        read: true,
        write: true,
        execute: false,
    };
    const RX: Permissions = Permissions {
        read: true,
        write: false,
        execute: true,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum EngineKind {
        Interpreter,
        RegisterJit,
        Tier1Block,
        Tier2Ssa,
    }

    impl EngineKind {
        fn name(self) -> &'static str {
            match self {
                Self::Interpreter => "interpreter",
                Self::RegisterJit => "register_jit",
                Self::Tier1Block => "tier1_block_jit",
                Self::Tier2Ssa => "tier2_ssa_jit",
            }
        }
    }

    #[derive(Clone)]
    struct Workload {
        name: &'static str,
        code: Vec<u8>,
        src_data: Vec<u8>,
        thunk_range: Option<Range<u64>>,
        init: fn(&mut ScalarState),
        budget: u64,
    }

    struct RunOutput {
        rax: u64,
        retired: u64,
        wall: Duration,
        stats: Amd64Stats,
    }

    fn assemble(rip: u64, build: impl FnOnce(&mut CodeAssembler)) -> Vec<u8> {
        let mut a = CodeAssembler::new(64).unwrap();
        build(&mut a);
        a.assemble(rip).unwrap()
    }

    fn scale_n(base: u32, scale_pct: u32) -> u32 {
        ((u64::from(base) * u64::from(scale_pct)) / 100).max(1) as u32
    }

    fn build_workloads(scale_pct: u32) -> Vec<Workload> {
        let n_int = scale_n(200_000, scale_pct);
        let n_br = scale_n(60_000, scale_pct);
        let n_outer = scale_n(400, scale_pct).max(2);
        let n_inner = 200u32;
        let n_call = scale_n(40_000, scale_pct);
        let n_stack = scale_n(60_000, scale_pct);
        let n_copy_outer = scale_n(600, scale_pct).max(2);
        let n_rmw = scale_n(60_000, scale_pct);
        let n_chase = scale_n(60_000, scale_pct);
        let n_fp = scale_n(80_000, scale_pct);
        let n_simd = scale_n(80_000, scale_pct);
        let n_imp = scale_n(20_000, scale_pct);
        let n_mix = scale_n(15_000, scale_pct);

        let mut list_data = vec![0u8; (DATA_PAGES as usize) * PAGE_SIZE];
        let nodes = 256usize;
        for i in 0..nodes {
            let next = ((i * 7 + 1) % nodes) as u64;
            let addr = DATA_SRC + (next * 16);
            list_data[i * 16..i * 16 + 8].copy_from_slice(&addr.to_le_bytes());
            list_data[i * 16 + 8..i * 16 + 16].copy_from_slice(&(i as u64 + 1).to_le_bytes());
        }

        let copy_src: Vec<u8> = (0..(DATA_PAGES as usize) * PAGE_SIZE)
            .map(|i| (i.wrapping_mul(31).wrapping_add(7)) as u8)
            .collect();

        let mut workloads = vec![
            Workload {
                name: "integer_arith",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.mov(ecx, n_int).unwrap();
                    a.xor(eax, eax).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.add(eax, 1).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_int) * 4 + 100,
            },
            Workload {
                name: "cond_branches",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    let mut even = a.create_label();
                    let mut next = a.create_label();
                    a.mov(ecx, n_br).unwrap();
                    a.xor(eax, eax).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.test(ecx, 1).unwrap();
                    a.jz(even).unwrap();
                    a.add(eax, 3).unwrap();
                    a.jmp(next).unwrap();
                    a.set_label(&mut even).unwrap();
                    a.add(eax, 5).unwrap();
                    a.set_label(&mut next).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_br) * 8 + 100,
            },
            Workload {
                name: "nested_loops",
                code: assemble(CODE_BASE, |a| {
                    let mut outer = a.create_label();
                    let mut inner = a.create_label();
                    a.xor(eax, eax).unwrap();
                    a.mov(r8d, n_outer).unwrap();
                    a.set_label(&mut outer).unwrap();
                    a.mov(ecx, n_inner).unwrap();
                    a.set_label(&mut inner).unwrap();
                    a.add(eax, 1).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(inner).unwrap();
                    a.dec(r8d).unwrap();
                    a.jnz(outer).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_outer) * (u64::from(n_inner) * 3 + 5) + 100,
            },
            Workload {
                name: "function_calls",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    let mut helper = a.create_label();
                    a.xor(eax, eax).unwrap();
                    a.mov(ecx, n_call).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.call(helper).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.ret().unwrap();
                    a.set_label(&mut helper).unwrap();
                    a.add(eax, 7).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_call) * 6 + 100,
            },
            Workload {
                name: "stack_access",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.sub(rsp, 0x20).unwrap();
                    a.xor(eax, eax).unwrap();
                    a.mov(ecx, n_stack).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.mov(qword_ptr(rsp + 8), rcx).unwrap();
                    a.add(rax, qword_ptr(rsp + 8)).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.add(rsp, 0x20).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_stack) * 5 + 100,
            },
            Workload {
                name: "memory_span",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.mov(rsi, DATA_SRC).unwrap();
                    a.mov(rdi, DATA_DST).unwrap();
                    a.mov(ecx, n_stack).unwrap();
                    a.set_label(&mut top).unwrap();
                    for (i, reg) in [rax, rdx, r8, r9].into_iter().enumerate() {
                        a.mov(reg, qword_ptr(rsi + i as i32 * 8)).unwrap();
                    }
                    for (i, reg) in [rax, rdx, r8, r9].into_iter().enumerate() {
                        a.mov(qword_ptr(rdi + i as i32 * 8), reg).unwrap();
                    }
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.mov(rax, qword_ptr(rdi + 24)).unwrap();
                    a.ret().unwrap();
                }),
                src_data: copy_src.clone(),
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_stack) * 10 + 100,
            },
            Workload {
                name: "memory_copy",
                code: assemble(CODE_BASE, |a| {
                    let mut outer = a.create_label();
                    let mut inner = a.create_label();
                    a.mov(r8d, n_copy_outer).unwrap();
                    a.set_label(&mut outer).unwrap();
                    a.mov(rsi, DATA_SRC).unwrap();
                    a.mov(rdi, DATA_DST).unwrap();
                    a.mov(ecx, 128u32).unwrap();
                    a.set_label(&mut inner).unwrap();
                    a.mov(rax, qword_ptr(rsi)).unwrap();
                    a.mov(qword_ptr(rdi), rax).unwrap();
                    a.add(rsi, 8).unwrap();
                    a.add(rdi, 8).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(inner).unwrap();
                    a.dec(r8d).unwrap();
                    a.jnz(outer).unwrap();
                    a.mov(rdx, DATA_DST + 64).unwrap();
                    a.mov(rax, qword_ptr(rdx)).unwrap();
                    a.ret().unwrap();
                }),
                src_data: copy_src,
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_copy_outer) * (128 * 6 + 6) + 100,
            },
            Workload {
                name: "memory_rmw",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.mov(rdi, DATA_DST).unwrap();
                    a.mov(qword_ptr(rdi), 0i32).unwrap();
                    a.mov(ecx, n_rmw).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.add(qword_ptr(rdi), 3).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.mov(rax, qword_ptr(rdi)).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_rmw) * 4 + 100,
            },
            Workload {
                name: "pointer_chasing",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.mov(rsi, DATA_SRC).unwrap();
                    a.xor(eax, eax).unwrap();
                    a.mov(ecx, n_chase).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.add(rax, qword_ptr(rsi + 8)).unwrap();
                    a.mov(rsi, qword_ptr(rsi)).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.ret().unwrap();
                }),
                src_data: list_data,
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_chase) * 5 + 100,
            },
            Workload {
                name: "fp_arith",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.mov(ecx, n_fp).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.addsd(xmm0, xmm1).unwrap();
                    a.mulsd(xmm0, xmm2).unwrap();
                    a.subsd(xmm0, xmm3).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.movq(rax, xmm0).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |s| {
                    s.xmm[0][..8].copy_from_slice(&1.5f64.to_le_bytes());
                    s.xmm[1][..8].copy_from_slice(&0.5f64.to_le_bytes());
                    s.xmm[2][..8].copy_from_slice(&1.0f64.to_le_bytes());
                    s.xmm[3][..8].copy_from_slice(&0.25f64.to_le_bytes());
                },
                budget: u64::from(n_fp) * 6 + 100,
            },
            Workload {
                name: "simd_packed",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.mov(ecx, n_simd).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.paddd(xmm0, xmm1).unwrap();
                    a.pxor(xmm0, xmm2).unwrap();
                    a.pand(xmm0, xmm3).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.movq(rax, xmm0).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |s| {
                    s.xmm[0] = [1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0];
                    s.xmm[1] = [7, 0, 0, 0, 5, 0, 0, 0, 3, 0, 0, 0, 1, 0, 0, 0];
                    s.xmm[2] = [0x5a; 16];
                    s.xmm[3] = [0xff; 16];
                },
                budget: u64::from(n_simd) * 6 + 100,
            },
            Workload {
                name: "import_calls",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.sub(rsp, 0x28).unwrap();
                    a.xor(ebx, ebx).unwrap();
                    a.mov(esi, n_imp).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.mov(ecx, esi).unwrap();
                    a.mov(rax, THUNK_BASE).unwrap();
                    a.call(rax).unwrap();
                    a.add(ebx, eax).unwrap();
                    a.dec(esi).unwrap();
                    a.jnz(top).unwrap();
                    a.mov(eax, ebx).unwrap();
                    a.add(rsp, 0x28).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: Some(THUNK_BASE..THUNK_BASE + PAGE_SIZE as u64),
                init: |_| {},
                budget: u64::from(n_imp) * 8 + 100,
            },
            Workload {
                name: "mixed_fallback",
                code: assemble(CODE_BASE, |a| {
                    let mut top = a.create_label();
                    a.xor(eax, eax).unwrap();
                    a.mov(ecx, n_mix).unwrap();
                    a.set_label(&mut top).unwrap();
                    a.add(eax, 1).unwrap();
                    a.lahf().unwrap();
                    a.sahf().unwrap();
                    a.add(eax, 2).unwrap();
                    a.dec(ecx).unwrap();
                    a.jnz(top).unwrap();
                    a.ret().unwrap();
                }),
                src_data: Vec::new(),
                thunk_range: None,
                init: |_| {},
                budget: u64::from(n_mix) * 7 + 100,
            },
        ];
        let span = workloads
            .iter()
            .find(|w| w.name == "memory_span")
            .unwrap()
            .clone();
        workloads.push(Workload {
            name: "memory_window",
            ..span
        });
        workloads
    }

    fn setup_env(w: &Workload) -> (GuestAddressSpace, ScalarState) {
        let mut mem = if w.name == "memory_window" {
            let mem = GuestAddressSpace::new_windowed(24);
            assert_ne!(mem.native_window().0, 0, "window reservation unavailable");
            mem
        } else {
            GuestAddressSpace::new(24)
        };
        let code_len = w.code.len().max(1).next_multiple_of(PAGE_SIZE);
        mem.map_zeroed(CODE_BASE, code_len as u64, RW).unwrap();
        mem.write(CODE_BASE, &w.code).unwrap();
        mem.protect(CODE_BASE, code_len as u64, RX).unwrap();
        mem.map_zeroed(DATA_SRC, DATA_PAGES * PAGE_SIZE as u64, RW)
            .unwrap();
        if !w.src_data.is_empty() {
            mem.write(DATA_SRC, &w.src_data).unwrap();
        }
        mem.map_zeroed(DATA_DST, DATA_PAGES * PAGE_SIZE as u64, RW)
            .unwrap();
        mem.map_zeroed(STACK_BASE, STACK_SIZE, RW).unwrap();
        mem.write(ROOT_RSP, &ROOT_RET.to_le_bytes()).unwrap();
        if w.thunk_range.is_some() {
            mem.map_zeroed(THUNK_BASE, PAGE_SIZE as u64, RX).unwrap();
        }

        let mut state = ScalarState::new(CODE_BASE);
        state.regs[4] = ROOT_RSP;
        state.rflags = 0x202;
        (w.init)(&mut state);
        (mem, state)
    }

    fn reset_state(w: &Workload, mem: &mut GuestAddressSpace) -> ScalarState {
        let zeros = vec![0u8; (DATA_PAGES as usize) * PAGE_SIZE];
        mem.write(DATA_DST, &zeros).unwrap();
        mem.write(ROOT_RSP, &ROOT_RET.to_le_bytes()).unwrap();
        let mut state = ScalarState::new(CODE_BASE);
        state.regs[4] = ROOT_RSP;
        state.rflags = 0x202;
        (w.init)(&mut state);
        state
    }

    fn handle_simulated_thunk(state: &mut ScalarState, mem: &GuestAddressSpace) {
        // Simulated import: returns rcx * 3 + 1 and pops return address.
        let mut ret_bytes = [0u8; 8];
        mem.read(state.regs[4], &mut ret_bytes).unwrap();
        state.regs[4] = state.regs[4].wrapping_add(8);
        state.regs[0] = state.regs[1].wrapping_mul(3).wrapping_add(1);
        state.rip = u64::from_le_bytes(ret_bytes);
    }

    fn read_guest(
        mem: &GuestAddressSpace,
        addr: u64,
        width: usize,
    ) -> Result<u64, ScalarStepError> {
        let mut buf = [0u8; 8];
        mem.read(addr, &mut buf[..width])
            .map_err(ScalarStepError::Read)?;
        Ok(u64::from_le_bytes(buf))
    }

    fn write_guest(
        mem: &mut GuestAddressSpace,
        addr: u64,
        value: u64,
        width: usize,
    ) -> Result<(), ScalarStepError> {
        mem.write(addr, &value.to_le_bytes()[..width])
            .map_err(ScalarStepError::Write)
    }

    fn run_interp(w: &Workload, mem: &mut GuestAddressSpace) -> RunOutput {
        let mut state = reset_state(w, mem);
        let mut retired = 0u64;
        let t0 = Instant::now();
        while retired < w.budget {
            if w.thunk_range
                .as_ref()
                .is_some_and(|r| r.contains(&state.rip))
            {
                handle_simulated_thunk(&mut state, mem);
                continue;
            }
            let at_root = state.regs[4] == ROOT_RSP;
            match state.step(mem).unwrap() {
                ScalarStep::Advanced => retired += 1,
                ScalarStep::Returned => {
                    retired += 1;
                    if at_root {
                        break;
                    }
                }
            }
        }
        let wall = t0.elapsed();
        let stats = Amd64Stats {
            guest_instructions: retired,
            interpreter_instructions: retired,
            dispatches: retired,
            interpreter_execution_time: wall,
            ..Default::default()
        };
        RunOutput {
            rax: state.regs[0],
            retired,
            wall,
            stats,
        }
    }

    fn run_register_jit(
        w: &Workload,
        mem: &mut GuestAddressSpace,
        jit: &mut RegisterJit,
    ) -> RunOutput {
        let mut state = reset_state(w, mem);
        let mut retired = 0u64;
        let mut stats = Amd64Stats::default();
        let t0 = Instant::now();
        while retired < w.budget {
            if w.thunk_range
                .as_ref()
                .is_some_and(|r| r.contains(&state.rip))
            {
                handle_simulated_thunk(&mut state, mem);
                continue;
            }
            let at_root = state.regs[4] == ROOT_RSP;
            let prepared = mem
                .with_executable_bytes(state.rip, |bytes| {
                    if at_root && bytes.first() == Some(&0xc3) {
                        return Ok(None);
                    }
                    jit.step_or_prepare_memory(&mut state, bytes).map(Some)
                })
                .unwrap()
                .unwrap();
            stats.dispatches += 1;
            match prepared {
                None => {
                    stats.interpreter_instructions += 1;
                    stats.record_fallback(adv_cpu::amd64_jit::FallbackReason::RootReturn);
                    let step = state.step(mem).unwrap();
                    retired += 1;
                    if matches!(step, ScalarStep::Returned) && at_root {
                        break;
                    }
                }
                Some(StepOutcome::Declined) => {
                    stats.interpreter_instructions += 1;
                    stats.record_fallback(
                        adv_cpu::amd64_jit::FallbackReason::UnsupportedInstruction,
                    );
                    let step = state.step(mem).unwrap();
                    retired += 1;
                    if matches!(step, ScalarStep::Returned) && at_root {
                        break;
                    }
                }
                Some(StepOutcome::Native) => {
                    stats.native_instructions += 1;
                    retired += 1;
                }
                Some(StepOutcome::CheckedRead(mut read)) => {
                    loop {
                        let val = read_guest(mem, read.address(), read.width()).unwrap();
                        stats.checked_read_instructions += 1;
                        match read.finish(&mut state, val).unwrap() {
                            ReadFollow::Done => break,
                            ReadFollow::Read(next) => read = next,
                            ReadFollow::Write(write) => {
                                write_guest(mem, write.address(), write.value(), write.width())
                                    .unwrap();
                                write.commit(&mut state);
                                stats.checked_write_instructions += 1;
                                break;
                            }
                        }
                    }
                    retired += 1;
                }
                Some(StepOutcome::CheckedWrite(write)) => {
                    write_guest(mem, write.address(), write.value(), write.width()).unwrap();
                    write.commit(&mut state);
                    stats.checked_write_instructions += 1;
                    retired += 1;
                }
                Some(StepOutcome::CheckedModify(modify)) => {
                    let val = read_guest(mem, modify.address(), modify.width()).unwrap();
                    stats.checked_read_instructions += 1;
                    if let Some(write) = jit.finish_modify(&mut state, modify, val).unwrap() {
                        write_guest(mem, write.address(), write.value(), write.width()).unwrap();
                        write.commit(&mut state);
                        stats.checked_write_instructions += 1;
                    }
                    retired += 1;
                }
            }
        }
        let wall = t0.elapsed();
        stats.guest_instructions = retired;
        stats.jit_execution_time = wall;
        RunOutput {
            rax: state.regs[0],
            retired,
            wall,
            stats,
        }
    }

    fn run_block_engine(
        w: &Workload,
        mem: &mut GuestAddressSpace,
        engine: &mut Amd64BlockEngine,
    ) -> RunOutput {
        engine.stats = Amd64Stats::default();
        let mut state = reset_state(w, mem);
        let mut retired = 0u64;
        let t0 = Instant::now();
        while retired < w.budget {
            if w.thunk_range
                .as_ref()
                .is_some_and(|r| r.contains(&state.rip))
            {
                handle_simulated_thunk(&mut state, mem);
                continue;
            }
            let out = engine
                .run_slice_with_config(
                    &mut state,
                    mem,
                    Amd64SliceConfig {
                        budget: w.budget - retired,
                        root_rsp: ROOT_RSP,
                        stack_committed_low: STACK_BASE,
                        stack_end: STACK_BASE + STACK_SIZE,
                        thunk_range: w.thunk_range.clone(),
                    },
                )
                .unwrap();
            match out {
                Amd64SliceOutcome::ThunkEntry { retired: r } => {
                    retired += r;
                    handle_simulated_thunk(&mut state, mem);
                }
                Amd64SliceOutcome::RootReturn { retired: r }
                | Amd64SliceOutcome::Fallback { retired: r, .. } => {
                    retired += r;
                    let at_root = state.regs[4] == ROOT_RSP;
                    let ti = Instant::now();
                    let step = state.step(mem).unwrap();
                    engine.stats.interpreter_execution_time += ti.elapsed();
                    engine.stats.interpreter_instructions += 1;
                    retired += 1;
                    if matches!(step, ScalarStep::Returned) && at_root {
                        break;
                    }
                }
                Amd64SliceOutcome::BudgetExhausted { retired: r } => {
                    retired += r;
                    break;
                }
                Amd64SliceOutcome::BudgetPartial {
                    remaining,
                    retired: r,
                } => {
                    retired += r;
                    for _ in 0..remaining {
                        if retired >= w.budget {
                            break;
                        }
                        let at_root = state.regs[4] == ROOT_RSP;
                        let ti = Instant::now();
                        let step = state.step(mem).unwrap();
                        engine.stats.interpreter_execution_time += ti.elapsed();
                        engine.stats.interpreter_instructions += 1;
                        retired += 1;
                        if matches!(step, ScalarStep::Returned) && at_root {
                            break;
                        }
                    }
                }
                other => panic!("{}: unexpected outcome {other:?}", w.name),
            }
        }
        let wall = t0.elapsed();
        RunOutput {
            rax: state.regs[0],
            retired,
            wall,
            stats: engine.stats.clone(),
        }
    }

    fn median_ms(samples: &mut [Duration]) -> f64 {
        samples.sort();
        samples[samples.len() / 2].as_secs_f64() * 1000.0
    }

    pub fn run() {
        let samples: usize = std::env::args()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(3)
            .max(1);
        let scale_pct: u32 = std::env::var("ADV_AMD64_BENCH_SCALE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(100)
            .clamp(1, 1000);
        let filter: Option<Vec<String>> = std::env::var("ADV_AMD64_BENCH_WORKLOADS")
            .ok()
            .map(|s| s.split(',').map(|x| x.trim().to_string()).collect());

        println!(
            "# amd64_bench scale={scale_pct}% samples={samples} (all 4 engines verified against interpreter)"
        );
        println!(
            "workload,engine,retired,cold_ms,hot_median_ms,ns_per_inst,speedup_vs_interp,guest_instructions,native_instructions,interpreter_instructions,compiled_blocks,executed_blocks,block_cache_hits,block_cache_misses,block_link_hits,block_link_misses,jit_compile_time_us,jit_execution_time_us,interpreter_execution_time_us,fallback_count,fallback_reasons,translated_code_bytes,average_instructions_per_dispatch,optimized_blocks,code_invalidations,memory_slow_paths"
        );

        for w in build_workloads(scale_pct) {
            if let Some(ref allow) = filter
                && !allow.iter().any(|x| x == w.name)
            {
                continue;
            }
            let (mut interp_mem, _) = setup_env(&w);
            let interp = run_interp(&w, &mut interp_mem);
            let mut interp_samples = Vec::with_capacity(samples);
            interp_samples.push(interp.wall);
            for _ in 1..samples {
                let r = run_interp(&w, &mut interp_mem);
                assert_eq!(r.rax, interp.rax);
                interp_samples.push(r.wall);
            }
            let interp_hot_ms = median_ms(&mut interp_samples);
            let interp_ns = (interp_hot_ms * 1e6) / interp.retired as f64;
            println!(
                "{},{},{},{:.3},{:.3},{:.2},1.00x,{},{},{},0,0,0,0,0,0,0,0,{},0,none,0,1.00,0,0,0",
                w.name,
                EngineKind::Interpreter.name(),
                interp.retired,
                interp.wall.as_secs_f64() * 1000.0,
                interp_hot_ms,
                interp_ns,
                interp.stats.guest_instructions,
                interp.stats.native_instructions,
                interp.stats.interpreter_instructions,
                interp.stats.interpreter_execution_time.as_micros(),
            );

            // Legacy RegisterJit
            let (mut rmem, _) = setup_env(&w);
            let mut rjit = RegisterJit::new().unwrap();
            let rcold = run_register_jit(&w, &mut rmem, &mut rjit);
            assert_eq!(
                rcold.rax, interp.rax,
                "{} register_jit RAX mismatch",
                w.name
            );
            let mut rsamples = Vec::with_capacity(samples);
            for _ in 0..samples {
                let r = run_register_jit(&w, &mut rmem, &mut rjit);
                assert_eq!(r.rax, interp.rax);
                rsamples.push(r.wall);
            }
            let rhot_ms = median_ms(&mut rsamples);
            let rns = (rhot_ms * 1e6) / rcold.retired as f64;
            let reasons = format!("{:?}", rcold.stats.fallback_reasons).replace(',', ";");
            println!(
                "{},{},{},{:.3},{:.3},{:.2},{:.2}x,{},{},{},0,0,0,0,0,0,0,{},{},{},\"{}\",0,{:.2},0,0,0",
                w.name,
                EngineKind::RegisterJit.name(),
                rcold.retired,
                rcold.wall.as_secs_f64() * 1000.0,
                rhot_ms,
                rns,
                interp_hot_ms / rhot_ms.max(0.0001),
                rcold.stats.guest_instructions,
                rcold.stats.native_instructions,
                rcold.stats.interpreter_instructions,
                rcold.stats.jit_execution_time.as_micros(),
                rcold.stats.interpreter_execution_time.as_micros(),
                rcold.stats.fallback_count,
                reasons,
                rcold.stats.average_instructions_per_dispatch(),
            );

            // Tier-1 Block JIT & Tier-2 SSA JIT (reuse address space so hot runs hit cache & links!)
            for kind in [EngineKind::Tier1Block, EngineKind::Tier2Ssa] {
                let (mut jmem, _) = setup_env(&w);
                let mut engine = Amd64BlockEngine::new().unwrap();
                engine = if kind == EngineKind::Tier1Block {
                    engine.with_tier2(false)
                } else {
                    engine.with_tier2(true).with_tier2_threshold(0)
                };
                let cold = run_block_engine(&w, &mut jmem, &mut engine);
                assert_eq!(
                    cold.rax, interp.rax,
                    "{} {:?} cold RAX mismatch (got={:#x} want={:#x})",
                    w.name, kind, cold.rax, interp.rax
                );
                let mut hot_samples = Vec::with_capacity(samples);
                let mut last_hot = cold.stats.clone();
                for _ in 0..samples {
                    let h = run_block_engine(&w, &mut jmem, &mut engine);
                    assert_eq!(h.rax, interp.rax, "{} {:?} hot RAX mismatch", w.name, kind);
                    hot_samples.push(h.wall);
                    last_hot = h.stats;
                }
                let hot_ms = median_ms(&mut hot_samples);
                let ns = (hot_ms * 1e6) / cold.retired as f64;
                let reasons = format!("{:?}", last_hot.fallback_reasons).replace(',', ";");
                println!(
                    "{},{},{},{:.3},{:.3},{:.2},{:.2}x,{},{},{},{},{},{},{},{},{},{},{},{},{},\"{}\",{},{:.2},{},{},{}",
                    w.name,
                    kind.name(),
                    cold.retired,
                    cold.wall.as_secs_f64() * 1000.0,
                    hot_ms,
                    ns,
                    interp_hot_ms / hot_ms.max(0.0001),
                    last_hot.guest_instructions,
                    last_hot.native_instructions,
                    last_hot.interpreter_instructions,
                    cold.stats.compiled_blocks,
                    last_hot.executed_blocks,
                    last_hot.block_cache_hits,
                    last_hot.block_cache_misses,
                    last_hot.block_link_hits,
                    last_hot.block_link_misses,
                    cold.stats.jit_compile_time.as_micros(),
                    last_hot.jit_execution_time.as_micros(),
                    last_hot.interpreter_execution_time.as_micros(),
                    last_hot.fallback_count,
                    reasons,
                    cold.stats.translated_code_bytes,
                    last_hot.average_instructions_per_dispatch(),
                    cold.stats.optimized_blocks,
                    cold.stats.code_invalidations,
                    last_hot.memory_slow_paths,
                );
            }
        }
    }
}
