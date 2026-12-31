#![cfg(all(
    target_arch = "aarch64",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )
))]

//! Four-way AMD64 differential verification across:
//! 1. Reference interpreter (`ScalarState::step`)
//! 2. Legacy single-step `RegisterJit`
//! 3. Tier-1 continuous `Amd64BlockEngine` (`with_tier2(false)`)
//! 4. Tier-2 shared-SSA `Amd64BlockEngine` (`with_tier2(true).with_tier2_threshold(0)`)
// spec: A64A-AMD64-1

use adv_cpu_a64::amd64_jit::{
    Amd64BlockEngine, Amd64SliceConfig, Amd64SliceOutcome, FallbackReason, ReadFollow, RegisterJit,
    StepOutcome,
};
use adv_cpu_core::amd64::{
    GuestAddressSpace, PAGE_SIZE, Permissions, ScalarState, ScalarStep, ScalarStepError,
};
use iced_x86::code_asm::*;

const CODE_BASE: u64 = 0x1_4000_1000;
const HIGH_CODE: u64 = 0x7fff_1000_1000;
const DATA_BASE: u64 = 0x2_0000_0000;
const DATA_BASE_2: u64 = 0x2_0000_1000;
const RO_BASE: u64 = 0x2_0000_2000;
const STACK_BASE: u64 = 0x3_0000_0000;
const STACK_SIZE: u64 = 2 * PAGE_SIZE as u64;
const ROOT_RSP: u64 = STACK_BASE + PAGE_SIZE as u64 + 0x800;
const ROOT_RET: u64 = 0x4_0000_0008;

/// CF | PF | AF | ZF | SF | DF | OF
const DEFINED_RFLAGS: u64 = 0x0cd5;

const RW: Permissions = Permissions {
    read: true,
    write: true,
    execute: false,
};
const RO: Permissions = Permissions {
    read: true,
    write: false,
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum RunStop {
    Returned,
    Budget,
    Fault(FaultClass),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FaultClass {
    DivideError,
    Fetch,
    Read,
    Write,
    Other(String),
}

fn classify_error(err: &ScalarStepError) -> FaultClass {
    match err {
        ScalarStepError::DivideError => FaultClass::DivideError,
        ScalarStepError::Fetch(_) => FaultClass::Fetch,
        ScalarStepError::Read(_) => FaultClass::Read,
        ScalarStepError::Write(_) => FaultClass::Write,
        other => FaultClass::Other(format!("{other:?}")),
    }
}

#[derive(Clone)]
struct RunResult {
    state: ScalarState,
    stop: RunStop,
    retired: u64,
    snapshots: Vec<(u64, Vec<u8>)>,
}

#[derive(Clone)]
struct Scenario {
    name: &'static str,
    code_pages: Vec<(u64, Vec<u8>)>,
    code_perms: Permissions,
    data_pages: Vec<(u64, Permissions, Vec<u8>)>,
    entry_rip: u64,
    init_fn: fn(&mut ScalarState),
    root_rsp: u64,
    budget: u64,
    compare_flags_mask: u64,
    cache_limits: Option<(usize, usize, usize)>,
}

impl Scenario {
    fn simple(name: &'static str, code: Vec<u8>, budget: u64) -> Self {
        Self {
            name,
            code_pages: vec![(CODE_BASE, code)],
            code_perms: RX,
            data_pages: vec![
                (DATA_BASE, RW, vec![0u8; PAGE_SIZE]),
                (DATA_BASE_2, RW, vec![0u8; PAGE_SIZE]),
                (RO_BASE, RO, vec![0xaa; PAGE_SIZE]),
            ],
            entry_rip: CODE_BASE,
            init_fn: |_| {},
            root_rsp: ROOT_RSP,
            budget,
            compare_flags_mask: DEFINED_RFLAGS,
            cache_limits: None,
        }
    }

    fn with_code_perms(mut self, perms: Permissions) -> Self {
        self.code_perms = perms;
        self
    }

    fn with_init(mut self, init_fn: fn(&mut ScalarState)) -> Self {
        self.init_fn = init_fn;
        self
    }

    fn with_data(mut self, addr: u64, perms: Permissions, bytes: Vec<u8>) -> Self {
        if let Some(slot) = self.data_pages.iter_mut().find(|(a, _, _)| *a == addr) {
            slot.1 = perms;
            slot.2 = bytes;
        } else {
            self.data_pages.push((addr, perms, bytes));
        }
        self
    }

    fn with_flags_mask(mut self, mask: u64) -> Self {
        self.compare_flags_mask = mask;
        self
    }

    fn with_cache_limits(mut self, initial: usize, max_len: usize, fallback: usize) -> Self {
        self.cache_limits = Some((initial, max_len, fallback));
        self
    }
}

fn assemble(rip: u64, build: impl FnOnce(&mut CodeAssembler)) -> Vec<u8> {
    let mut a = CodeAssembler::new(64).unwrap();
    build(&mut a);
    a.assemble(rip).unwrap()
}

fn build_env(s: &Scenario) -> (GuestAddressSpace, ScalarState, Vec<(u64, usize)>) {
    build_memory(s, false)
}

fn build_memory(s: &Scenario, window: bool) -> (GuestAddressSpace, ScalarState, Vec<(u64, usize)>) {
    let pages = s.code_pages.len() + s.data_pages.len() + 8;
    let mut mem = if window {
        GuestAddressSpace::new_windowed(pages)
    } else {
        GuestAddressSpace::new(pages)
    };
    let mut watch_ranges = Vec::new();
    for (addr, code) in &s.code_pages {
        let map_len = (code.len().max(1)).next_multiple_of(PAGE_SIZE);
        mem.map_zeroed(*addr, map_len as u64, RW).unwrap();
        if !code.is_empty() {
            mem.write(*addr, code).unwrap();
        }
        mem.protect(*addr, map_len as u64, s.code_perms).unwrap();
        if s.code_perms.write {
            watch_ranges.push((*addr, map_len));
        }
    }
    for (addr, perms, bytes) in &s.data_pages {
        let map_len = (bytes.len().max(1)).next_multiple_of(PAGE_SIZE);
        mem.map_zeroed(*addr, map_len as u64, RW).unwrap();
        if !bytes.is_empty() {
            mem.write(*addr, bytes).unwrap();
        }
        if *perms != RW {
            mem.protect(*addr, map_len as u64, *perms).unwrap();
        }
        if perms.write {
            watch_ranges.push((*addr, map_len));
        }
    }
    mem.map_zeroed(STACK_BASE, STACK_SIZE, RW).unwrap();
    mem.write(s.root_rsp, &ROOT_RET.to_le_bytes()).unwrap();
    watch_ranges.push((STACK_BASE, STACK_SIZE as usize));

    let mut state = ScalarState::new(s.entry_rip);
    state.regs[4] = s.root_rsp;
    state.rflags = 0x202;
    (s.init_fn)(&mut state);
    (mem, state, watch_ranges)
}

fn snapshot_ranges(mem: &GuestAddressSpace, ranges: &[(u64, usize)]) -> Vec<(u64, Vec<u8>)> {
    let mut out = Vec::with_capacity(ranges.len());
    for &(addr, len) in ranges {
        let mut buf = vec![0u8; len];
        mem.read(addr, &mut buf).unwrap();
        out.push((addr, buf));
    }
    out
}

fn read_guest(mem: &GuestAddressSpace, addr: u64, width: usize) -> Result<u64, ScalarStepError> {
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

fn run_engine(s: &Scenario, kind: EngineKind) -> RunResult {
    run_engine_with_window(s, kind, false)
}
fn run_engine_with_window(s: &Scenario, kind: EngineKind, window: bool) -> RunResult {
    let (mut mem, mut state, watch_ranges) = build_memory(s, window);
    let mut retired = 0u64;
    let stop = match kind {
        EngineKind::Interpreter => {
            let mut stop = RunStop::Budget;
            while retired < s.budget {
                let at_root = state.regs[4] == s.root_rsp;
                match state.step(&mut mem) {
                    Ok(ScalarStep::Advanced) => retired += 1,
                    Ok(ScalarStep::Returned) => {
                        retired += 1;
                        if at_root {
                            stop = RunStop::Returned;
                            break;
                        }
                    }
                    Err(e) => {
                        stop = RunStop::Fault(classify_error(&e));
                        break;
                    }
                }
            }
            stop
        }
        EngineKind::RegisterJit => {
            let mut jit = RegisterJit::new().unwrap();
            let mut stop = RunStop::Budget;
            while retired < s.budget {
                let at_root = state.regs[4] == s.root_rsp;
                let prepared = mem
                    .with_executable_bytes(state.rip, |bytes| {
                        if at_root && bytes.first() == Some(&0xc3) {
                            return Ok(None);
                        }
                        jit.step_or_prepare_memory(&mut state, bytes).map(Some)
                    })
                    .map_err(ScalarStepError::Fetch);
                let res = match prepared {
                    Ok(Ok(None)) | Ok(Ok(Some(StepOutcome::Declined))) => {
                        match state.step(&mut mem) {
                            Ok(ScalarStep::Advanced) => {
                                retired += 1;
                                continue;
                            }
                            Ok(ScalarStep::Returned) => {
                                retired += 1;
                                if at_root {
                                    stop = RunStop::Returned;
                                    break;
                                }
                                continue;
                            }
                            Err(e) => {
                                stop = RunStop::Fault(classify_error(&e));
                                break;
                            }
                        }
                    }
                    Ok(Err(ref msg)) if msg == "DivideError" => Err(ScalarStepError::DivideError),
                    Ok(Err(msg)) => panic!("{}: RegisterJit error: {msg}", s.name),
                    Ok(Ok(Some(StepOutcome::Native))) => Ok(false),
                    Ok(Ok(Some(StepOutcome::CheckedRead(mut read)))) => {
                        (|| -> Result<bool, ScalarStepError> {
                            loop {
                                let val = read_guest(&mem, read.address(), read.width())?;
                                match read.finish(&mut state, val)? {
                                    ReadFollow::Done => return Ok(false),
                                    ReadFollow::Read(next) => read = next,
                                    ReadFollow::Write(write) => {
                                        write_guest(
                                            &mut mem,
                                            write.address(),
                                            write.value(),
                                            write.width(),
                                        )?;
                                        write.commit(&mut state);
                                        return Ok(false);
                                    }
                                }
                            }
                        })()
                    }
                    Ok(Ok(Some(StepOutcome::CheckedWrite(write)))) => {
                        write_guest(&mut mem, write.address(), write.value(), write.width()).map(
                            |()| {
                                write.commit(&mut state);
                                false
                            },
                        )
                    }
                    Ok(Ok(Some(StepOutcome::CheckedModify(modify)))) => {
                        read_guest(&mem, modify.address(), modify.width()).and_then(|val| {
                            if let Some(write) = jit.finish_modify(&mut state, modify, val).unwrap()
                            {
                                write_guest(
                                    &mut mem,
                                    write.address(),
                                    write.value(),
                                    write.width(),
                                )?;
                                write.commit(&mut state);
                            }
                            Ok(false)
                        })
                    }
                    Err(e) => Err(e),
                };
                match res {
                    Ok(false) => retired += 1,
                    Ok(true) => {
                        retired += 1;
                        stop = RunStop::Returned;
                        break;
                    }
                    Err(e) => {
                        stop = RunStop::Fault(classify_error(&e));
                        break;
                    }
                }
            }
            stop
        }
        EngineKind::Tier1Block | EngineKind::Tier2Ssa => {
            let mut engine = match s.cache_limits {
                Some((init, max_len, fb)) => {
                    Amd64BlockEngine::with_cache_limits(init, max_len, fb).unwrap()
                }
                None => Amd64BlockEngine::new().unwrap(),
            };
            if kind == EngineKind::Tier1Block {
                engine = engine.with_tier2(false);
            } else {
                engine = engine.with_tier2(true).with_tier2_threshold(0);
            }
            let mut stop = RunStop::Budget;
            while retired < s.budget {
                let budget = s.budget - retired;
                let out = engine
                    .run_slice_with_config(
                        &mut state,
                        &mut mem,
                        Amd64SliceConfig {
                            budget,
                            root_rsp: s.root_rsp,
                            stack_committed_low: STACK_BASE,
                            stack_end: STACK_BASE + STACK_SIZE,
                            thunk_range: None,
                        },
                    )
                    .unwrap();
                match out {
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
                            if retired >= s.budget {
                                break;
                            }
                            let at_root = state.regs[4] == s.root_rsp;
                            match state.step(&mut mem) {
                                Ok(ScalarStep::Advanced) => retired += 1,
                                Ok(ScalarStep::Returned) => {
                                    retired += 1;
                                    if at_root {
                                        stop = RunStop::Returned;
                                        break;
                                    }
                                }
                                Err(e) => {
                                    stop = RunStop::Fault(classify_error(&e));
                                    break;
                                }
                            }
                        }
                        if !matches!(stop, RunStop::Budget) {
                            break;
                        }
                    }
                    Amd64SliceOutcome::RootReturn { retired: r }
                    | Amd64SliceOutcome::Fallback { retired: r, .. } => {
                        retired += r;
                        let at_root = state.regs[4] == s.root_rsp;
                        match state.step(&mut mem) {
                            Ok(ScalarStep::Advanced) => retired += 1,
                            Ok(ScalarStep::Returned) => {
                                retired += 1;
                                if at_root {
                                    stop = RunStop::Returned;
                                    break;
                                }
                            }
                            Err(e) => {
                                stop = RunStop::Fault(classify_error(&e));
                                break;
                            }
                        }
                    }
                    Amd64SliceOutcome::Fault { error, retired: r } => {
                        retired += r;
                        stop = RunStop::Fault(classify_error(&error));
                        break;
                    }
                    other => panic!("{}: unexpected outcome {other:?}", s.name),
                }
            }
            stop
        }
    };
    let snapshots = snapshot_ranges(&mem, &watch_ranges);
    RunResult {
        state,
        stop,
        retired,
        snapshots,
    }
}

fn assert_4way(s: &Scenario) {
    let want = run_engine(s, EngineKind::Interpreter);
    for (kind, window) in [
        (EngineKind::RegisterJit, false),
        (EngineKind::Tier1Block, false),
        (EngineKind::Tier2Ssa, false),
        (EngineKind::Tier1Block, true),
        (EngineKind::Tier2Ssa, true),
    ] {
        let got = run_engine_with_window(s, kind, window);
        assert_eq!(
            got.stop, want.stop,
            "{} [{kind:?}, window={window}]: stop mismatch (got={:?} want={:?})",
            s.name, got.stop, want.stop
        );
        assert_eq!(
            got.retired, want.retired,
            "{} [{kind:?}, window={window}]: retired mismatch (got={} want={})",
            s.name, got.retired, want.retired
        );
        assert_eq!(
            got.state.regs, want.state.regs,
            "{} [{kind:?}, window={window}]: GPR mismatch\n  got ={:016x?}\n  want={:016x?}",
            s.name, got.state.regs, want.state.regs
        );
        assert_eq!(
            got.state.rip, want.state.rip,
            "{} [{kind:?}, window={window}]: RIP mismatch (got={:#x} want={:#x})",
            s.name, got.state.rip, want.state.rip
        );
        assert_eq!(
            got.state.rflags & s.compare_flags_mask,
            want.state.rflags & s.compare_flags_mask,
            "{} [{kind:?}, window={window}]: RFLAGS mismatch (mask={:#x} got={:#x} want={:#x})",
            s.name,
            s.compare_flags_mask,
            got.state.rflags,
            want.state.rflags
        );
        assert_eq!(
            got.state.xmm, want.state.xmm,
            "{} [{kind:?}, window={window}]: XMM mismatch",
            s.name
        );
        assert_eq!(
            got.snapshots, want.snapshots,
            "{} [{kind:?}, window={window}]: guest memory mismatch",
            s.name
        );
    }
}

#[test]
fn alu_partial_regs_r8_r15_and_af_preservation() {
    let code = assemble(CODE_BASE, |a| {
        a.mov(al, 0x5au32).unwrap();
        a.mov(ah, 0xa5u32).unwrap();
        a.mov(r8w, 0x1234u32).unwrap();
        a.mov(r8b, 0x7fu32).unwrap();
        a.mov(r9d, 0xdead_beefu32).unwrap();
        a.add(r10, r11).unwrap();
        a.adc(r12, r13).unwrap();
        a.sub(r14d, r15d).unwrap();
        a.sbb(r14, 0x10).unwrap();
        a.and(eax, r9d).unwrap();
        a.or(r11d, 0x0f0f).unwrap();
        a.xor(r12d, r14d).unwrap();
        a.inc(r13).unwrap();
        a.dec(r15d).unwrap();
        a.neg(r10d).unwrap();
        a.not(r11).unwrap();
        a.cmp(r12, r13).unwrap();
        a.test(r14d, r15d).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("alu_partial_r8_r15", code, 1000).with_init(|s| {
            s.regs[0] = 0x1122_3344_5566_7788;
            s.regs[8] = 0xaaaa_bbbb_cccc_dddd;
            s.regs[9] = 0x9999_8888_7777_6666;
            s.regs[10] = 0x7fff_ffff_ffff_fff0;
            s.regs[11] = 0x0000_0000_0000_0025;
            s.regs[12] = 0x0123_4567_89ab_cdef;
            s.regs[13] = 0xfedc_ba98_7654_3210;
            s.regs[14] = 0x1_0000_0005;
            s.regs[15] = 0x2_0000_000a;
            s.rflags = 0x202 | 0x11; // CF | AF
        }),
    );
}

// spec: EXEC-AMD64-20 EXEC-AMD64-72
#[test]
fn memory_cmov_keeps_the_predicate_for_later_consumers() {
    for bit in [0u32, 1] {
        let code = assemble(CODE_BASE, |a| {
            a.mov(eax, bit).unwrap();
            a.test(al, 1u32).unwrap();
            a.cmovne(r9, qword_ptr(rsi)).unwrap();
            a.lea(rdx, ptr(rsi + 32)).unwrap();
            a.cmovne(rdx, qword_ptr(rsi + 8)).unwrap();
            a.sete(cl).unwrap();
            a.ret().unwrap();
        });
        assert_4way(
            &Scenario::simple("memory_cmov_flags", code, 100).with_init(|s| {
                s.regs[6] = DATA_BASE;
                s.regs[9] = 123;
                s.rflags = 0x202;
            }),
        );
    }
}

#[test]
fn shifts_mul_div_bswap_cmov_setcc_and_bit_ops() {
    let code = assemble(CODE_BASE, |a| {
        a.mov(cl, 0u32).unwrap();
        a.shl(rax, cl).unwrap();
        a.mov(cl, 5u32).unwrap();
        a.shr(rbx, cl).unwrap();
        a.sar(r8, cl).unwrap();
        a.ror(r9d, 7).unwrap();
        a.rol(r10, 13).unwrap();
        a.imul_3(r11, r12, -3).unwrap();
        a.imul_2(r13d, r9d).unwrap();
        a.bswap(r12).unwrap();
        a.bswap(r9d).unwrap();
        a.cmp(r11, r12).unwrap();
        a.cmovne(r14, r11).unwrap();
        a.cmove(r15, r12).unwrap();
        a.setb(r15b).unwrap();
        a.bsf(rsi, r10).unwrap();
        a.bsr(rdi, r10).unwrap();
        a.bt(r10, 3).unwrap();
        a.bts(r10, 4).unwrap();
        a.btr(r10, 5).unwrap();
        a.btc(r10, 6).unwrap();
        a.mov(eax, 100u32).unwrap();
        a.xor(edx, edx).unwrap();
        a.mov(ecx, 7u32).unwrap();
        a.div(ecx).unwrap();
        a.mov(eax, -100i32 as u32).unwrap();
        a.cdq().unwrap();
        a.mov(ecx, 9u32).unwrap();
        a.idiv(ecx).unwrap();
        a.ret().unwrap();
    });
    // DIV/IDIV and bit-scan ops leave some architectural flags undefined on x86-64.
    assert_4way(
        &Scenario::simple("shifts_mul_div_bitops", code, 1000)
            .with_init(|s| {
                s.regs[0] = 0x1234_5678_9abc_def0;
                s.regs[3] = 0xfedc_ba98_7654_3210;
                s.regs[8] = 0x8000_0000_0000_1234;
                s.regs[9] = 0x0102_0304_0506_0708;
                s.regs[10] = 0x0000_0000_00f0_0028;
                s.regs[12] = 0x4000_0000_0000_0005;
                s.regs[13] = 0x0000_0000_0000_1234;
                s.regs[14] = 0x1111_2222_3333_4444;
                s.regs[15] = 0x5555_6666_7777_8888;
            })
            .with_flags_mask(0),
    );
}

#[test]
fn loops_nested_calls_indirect_and_stack_frames() {
    let code = assemble(CODE_BASE, |a| {
        let mut outer = a.create_label();
        let mut inner = a.create_label();
        let mut helper = a.create_label();
        let mut indirect = a.create_label();

        a.sub(rsp, 0x20).unwrap();
        a.xor(eax, eax).unwrap();
        a.mov(r8d, 5u32).unwrap();
        a.lea(r10, ptr(indirect)).unwrap();
        a.set_label(&mut outer).unwrap();
        a.mov(ecx, 7u32).unwrap();
        a.set_label(&mut inner).unwrap();
        a.add(eax, r8d).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(inner).unwrap();
        a.mov(dword_ptr(rsp + 8), eax).unwrap();
        a.call(helper).unwrap();
        a.call(r10).unwrap();
        a.dec(r8d).unwrap();
        a.jnz(outer).unwrap();
        a.add(rsp, 0x20).unwrap();
        a.ret().unwrap();

        a.set_label(&mut helper).unwrap();
        a.add(eax, 3).unwrap();
        a.ret().unwrap();

        a.set_label(&mut indirect).unwrap();
        a.add(eax, 2).unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("nested_calls_indirect", code, 10_000));
}

#[test]
fn sse2_ops_and_non_default_mxcsr_fallback() {
    let code = assemble(CODE_BASE, |a| {
        a.movaps(xmm0, xmmword_ptr(rdi)).unwrap();
        a.movups(xmm1, xmmword_ptr(rdi + 16)).unwrap();
        a.addsd(xmm0, xmm1).unwrap();
        a.subsd(xmm0, xmm2).unwrap();
        a.mulsd(xmm0, xmm3).unwrap();
        a.divsd(xmm0, xmm4).unwrap();
        a.addss(xmm5, xmm6).unwrap();
        a.ucomisd(xmm0, xmm1).unwrap();
        a.paddd(xmm7, xmm8).unwrap();
        a.pxor(xmm9, xmm10).unwrap();
        a.pand(xmm11, xmm12).unwrap();
        a.por(xmm13, xmm14).unwrap();
        a.movups(xmmword_ptr(rsi), xmm0).unwrap();
        a.ret().unwrap();
    });
    let mut data = vec![0u8; PAGE_SIZE];
    data[..8].copy_from_slice(&3.5f64.to_le_bytes());
    data[8..16].copy_from_slice(&1.25f64.to_le_bytes());
    data[16..24].copy_from_slice(&2.25f64.to_le_bytes());
    data[24..32].copy_from_slice(&4.5f64.to_le_bytes());

    let init = |s: &mut ScalarState| {
        s.regs[7] = DATA_BASE; // RDI (16-byte aligned)
        s.regs[6] = DATA_BASE_2; // RSI
        s.xmm[2][..8].copy_from_slice(&1.0f64.to_le_bytes());
        s.xmm[3][..8].copy_from_slice(&2.0f64.to_le_bytes());
        s.xmm[4][..8].copy_from_slice(&3.0f64.to_le_bytes());
        s.xmm[5][..4].copy_from_slice(&1.5f32.to_le_bytes());
        s.xmm[6][..4].copy_from_slice(&2.25f32.to_le_bytes());
        s.xmm[7] = [1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0];
        s.xmm[8] = [10, 0, 0, 0, 20, 0, 0, 0, 30, 0, 0, 0, 40, 0, 0, 0];
        s.xmm[9] = [0xaa; 16];
        s.xmm[10] = [0x55; 16];
        s.xmm[11] = [0xf0; 16];
        s.xmm[12] = [0x3c; 16];
        s.xmm[13] = [0x01; 16];
        s.xmm[14] = [0x80; 16];
    };
    assert_4way(
        &Scenario::simple("sse2_default_mxcsr", code.clone(), 1000)
            .with_data(DATA_BASE, RW, data.clone())
            .with_init(init),
    );
    assert_4way(
        &Scenario::simple("sse2_non_default_mxcsr", code, 1000)
            .with_data(DATA_BASE, RW, data)
            .with_init(|s| {
                s.mxcsr = 0x3f80; // RZ rounding mode triggers fallback
                s.regs[7] = DATA_BASE;
                s.regs[6] = DATA_BASE_2;
                s.xmm[2][..8].copy_from_slice(&1.0f64.to_le_bytes());
                s.xmm[3][..8].copy_from_slice(&2.0f64.to_le_bytes());
                s.xmm[4][..8].copy_from_slice(&3.0f64.to_le_bytes());
                s.xmm[5][..4].copy_from_slice(&1.5f32.to_le_bytes());
                s.xmm[6][..4].copy_from_slice(&2.25f32.to_le_bytes());
            }),
    );
}

// spec: EXEC-AMD64-72 EXEC-AMD64-24
#[test]
fn streaming_stores_prefetch_and_unsigned_averages_stay_in_the_block() {
    let code = assemble(CODE_BASE, |a| {
        a.movnti(qword_ptr(r8), rcx).unwrap();
        a.movnti(dword_ptr(r8 + 8), ecx).unwrap();
        a.prefetchnta(byte_ptr(rax)).unwrap(); // unmapped
        a.prefetchw(byte_ptr(rax)).unwrap();
        a.prefetcht0(byte_ptr(rax)).unwrap();
        a.prefetcht1(byte_ptr(rax)).unwrap();
        a.prefetcht2(byte_ptr(rax)).unwrap();
        a.pavgb(xmm0, xmm1).unwrap();
        a.movntps(xmmword_ptr(r8 + 16), xmm0).unwrap();
        a.pavgw(xmm2, xmmword_ptr(r8 + 16)).unwrap();
        a.movntpd(xmmword_ptr(r8 + 32), xmm2).unwrap();
        a.movntdq(xmmword_ptr(r8 + 48), xmm1).unwrap();
        a.ret().unwrap();
    });
    let scenario = Scenario::simple("streaming_stores", code, 1000).with_init(|s| {
        s.regs[1] = 0x1122_3344_5566_7788;
        s.regs[8] = DATA_BASE;
        s.xmm[0] = [0xfe; 16];
        s.xmm[1] = [0xff; 16];
        s.xmm[2] = [0; 16];
    });
    assert_4way(&scenario);
    let (mut mem, mut state, _) = build_env(&scenario);
    let outcome = Amd64BlockEngine::new()
        .unwrap()
        .run_slice(
            &mut state,
            &mut mem,
            scenario.budget,
            scenario.root_rsp,
            STACK_BASE,
            STACK_BASE + STACK_SIZE,
            None,
        )
        .unwrap();
    assert!(
        matches!(outcome, Amd64SliceOutcome::RootReturn { retired: 12 }),
        "{outcome:?}"
    );
    assert_eq!(state.xmm[0], [0xff; 16]);
    assert_eq!(
        state.xmm[2],
        [0x8000u16.to_le_bytes(); 8].concat().as_slice()
    );
}

// spec: EXEC-AMD64-24
#[test]
fn packed_pixel_operations_match_across_tiers() {
    let code = assemble(CODE_BASE, |a| {
        a.movd(xmm8, dword_ptr(r8 + 1)).unwrap();
        a.movq(xmm9, qword_ptr(r8 + 3)).unwrap();
        a.punpcklbw(xmm8, xmm10).unwrap();
        a.paddb(xmm8, xmm9).unwrap();
        a.paddw(xmm8, xmm11).unwrap();
        a.psubw(xmm8, xmm12).unwrap();
        a.pmullw(xmm8, xmm13).unwrap();
        a.packuswb(xmm8, xmm8).unwrap();
        a.movq(qword_ptr(r8 + 31), xmm8).unwrap();
        a.pcmpeqb(xmm9, xmm11).unwrap();
        a.movd(dword_ptr(r8 + 55), xmm9).unwrap();
        a.jmp(CODE_BASE + 128).unwrap();
    });
    let scenario = Scenario::simple("packed_pixels", code, 12)
        .with_init(|s| {
            s.regs[8] = DATA_BASE;
            for (i, reg) in s.xmm.iter_mut().enumerate().take(14).skip(8) {
                *reg = std::array::from_fn(|j| (j * 17 + i) as u8);
            }
        })
        .with_data(DATA_BASE, RW, (0..=255).collect());
    // Include the jump so the SSA tier can lower the complete block.
    assert_4way(&scenario);
    let shifts = assemble(CODE_BASE, |a| {
        a.psraw(xmm0, 0).unwrap();
        a.psraw(xmm1, 31).unwrap();
        a.psrlw(xmm2, 16).unwrap();
        a.psrlq(xmm3, 11).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("packed_shifts", shifts, 10).with_init(|s| s.xmm = [[0xa5; 16]; 16]),
    );
}

// spec: EXEC-AMD64-24
#[test]
fn packed_masks_word_lanes_and_shuffles_preserve_flags_and_upper_lanes() {
    let code = assemble(CODE_BASE, |a| {
        a.pmovmskb(r9d, xmm11).unwrap();
        a.pextrw(ecx, xmm11, 0xfe).unwrap();
        a.pinsrw(xmm10, ecx, 0xfa).unwrap();
        a.pinsrw(xmm11, word_ptr(r8 + 1), 5).unwrap();
        a.shufps(xmm11, xmm11, 0x1b).unwrap();
        a.shufps(xmm10, xmm11, 0x39).unwrap();
        a.punpckhwd(xmm11, xmm10).unwrap();
        a.paddusw(xmm10, xmm11).unwrap();
        a.packssdw(xmm10, xmm11).unwrap();
        a.ret().unwrap();
    });
    let scenario = Scenario::simple("word_lanes", code, 100)
        .with_init(|s| {
            s.regs[8] = DATA_BASE;
            s.regs[9] = u64::MAX;
            s.xmm[10] = [0x63; 16];
            s.xmm[11] = std::array::from_fn(|i| (i * 119) as u8);
        })
        .with_data(DATA_BASE, RW, vec![1, 2, 3]);
    assert_4way(&scenario);
    let (mut mem, mut state, _) = build_env(&scenario);
    let outcome = Amd64BlockEngine::new()
        .unwrap()
        .run_slice(
            &mut state,
            &mut mem,
            100,
            scenario.root_rsp,
            STACK_BASE,
            STACK_BASE + STACK_SIZE,
            None,
        )
        .unwrap();
    assert!(
        matches!(outcome, Amd64SliceOutcome::RootReturn { retired: 9 }),
        "{outcome:?}"
    );
}

#[test]
fn streaming_stores_preserve_faults() {
    let code = assemble(CODE_BASE, |a| {
        a.movntdq(xmmword_ptr(r8), xmm1).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("misaligned_store", code.clone(), 10)
            .with_init(|s| s.regs[8] = DATA_BASE + 1),
    );
    assert_4way(&Scenario::simple("read_only_store", code, 10).with_init(|s| s.regs[8] = RO_BASE));
}

#[test]
fn cmpps_family_predicate_masks() {
    let code = assemble(CODE_BASE, |a| {
        a.cmpps(xmm0, xmm1, 1).unwrap();
        a.cmppd(xmm2, xmm3, 2).unwrap();
        a.cmpss(xmm4, xmm5, 0).unwrap();
        a.cmpsd_3(xmm6, xmm7, 7).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("cmpps_family", code, 1000).with_init(|s| {
            for (i, v) in [1.0f32, 2.0, 3.0, 4.0].into_iter().enumerate() {
                s.xmm[0][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                s.xmm[1][i * 4..i * 4 + 4].copy_from_slice(&2.0f32.to_le_bytes());
            }
            s.xmm[2][..8].copy_from_slice(&3.0f64.to_le_bytes());
            s.xmm[2][8..].copy_from_slice(&1.0f64.to_le_bytes());
            s.xmm[3][..8].copy_from_slice(&2.0f64.to_le_bytes());
            s.xmm[3][8..].copy_from_slice(&2.0f64.to_le_bytes());
            s.xmm[4][..4].copy_from_slice(&1.0f32.to_le_bytes());
            s.xmm[5][..4].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
            s.xmm[6][..8].copy_from_slice(&1.0f64.to_le_bytes());
            s.xmm[7][..8].copy_from_slice(&2.0f64.to_le_bytes());
        }),
    );
}

#[test]
fn pmullw_pmulld_low_products() {
    let code = assemble(CODE_BASE, |a| {
        a.pmullw(xmm0, xmm1).unwrap();
        a.pmulld(xmm2, xmm3).unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("pmull_low", code, 1000).with_init(|s| {
        for (i, v) in [1000u16, 0xfffd, 0x8000, 0x7fff].into_iter().enumerate() {
            s.xmm[0][i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [1000u16, 0xfff9, 3, 2].into_iter().enumerate() {
            s.xmm[1][i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [0x0001_0000u32, 0xffff_ffff, 12345, 0x8000_0000]
            .into_iter()
            .enumerate()
        {
            s.xmm[2][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            s.xmm[3][i * 4..i * 4 + 4].copy_from_slice(&0x0002_0001u32.to_le_bytes());
        }
    }));
}

#[test]
fn mixed_fallback_lahf_sahf_pushfq_popfq_and_budget_cutoffs() {
    let mixed = assemble(CODE_BASE, |a| {
        a.mov(eax, 10u32).unwrap();
        a.add(eax, 5).unwrap();
        a.lahf().unwrap();
        a.pushfq().unwrap();
        a.xor(ebx, ebx).unwrap();
        a.popfq().unwrap();
        a.sahf().unwrap();
        a.adc(eax, 7).unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("mixed_fallback", mixed, 100));

    let loop_code = assemble(CODE_BASE, |a| {
        let mut top = a.create_label();
        a.mov(ecx, 100u32).unwrap();
        a.xor(eax, eax).unwrap();
        a.set_label(&mut top).unwrap();
        a.add(eax, 1).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.ret().unwrap();
    });
    for budget in [1u64, 5, 13, 37, 100] {
        assert_4way(&Scenario::simple(
            "loop_budget_cutoff",
            loop_code.clone(),
            budget,
        ));
    }
}

#[test]
fn architectural_faults_match_interpreter_state_and_kind() {
    let unmapped_r = assemble(CODE_BASE, |a| {
        a.add(eax, 1).unwrap();
        a.mov(ebx, dword_ptr(rdi)).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("fault_unmapped_read", unmapped_r, 100).with_init(|s| {
            s.regs[7] = 0x5_0000_0000;
        }),
    );

    let unmapped_w = assemble(CODE_BASE, |a| {
        a.add(eax, 2).unwrap();
        a.mov(dword_ptr(rdi), eax).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("fault_unmapped_write", unmapped_w, 100).with_init(|s| {
            s.regs[7] = 0x5_0000_0000;
        }),
    );

    let ro_write = assemble(CODE_BASE, |a| {
        a.add(eax, 3).unwrap();
        a.mov(dword_ptr(rdi), eax).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("fault_ro_write", ro_write, 100).with_init(|s| {
            s.regs[7] = RO_BASE;
        }),
    );

    let nx_fetch = assemble(CODE_BASE, |a| {
        a.add(eax, 4).unwrap();
        a.jmp(rdi).unwrap();
    });
    assert_4way(
        &Scenario::simple("fault_nx_fetch", nx_fetch, 100).with_init(|s| {
            s.regs[7] = DATA_BASE;
        }),
    );

    let non_canon_r = assemble(CODE_BASE, |a| {
        a.add(eax, 5).unwrap();
        a.mov(ebx, dword_ptr(rdi)).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("fault_non_canonical_read", non_canon_r, 100).with_init(|s| {
            s.regs[7] = 0x0001_0000_0000_0000;
        }),
    );

    let non_canon_w = assemble(CODE_BASE, |a| {
        a.add(eax, 6).unwrap();
        a.mov(dword_ptr(rdi), eax).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("fault_non_canonical_write", non_canon_w, 100).with_init(|s| {
            s.regs[7] = 0x0001_0000_0000_0000;
        }),
    );

    let misaligned_sse = assemble(CODE_BASE, |a| {
        a.add(eax, 7).unwrap();
        a.movaps(xmm0, xmmword_ptr(rdi)).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("fault_misaligned_movaps", misaligned_sse, 100).with_init(|s| {
            s.regs[7] = DATA_BASE + 4;
        }),
    );

    let div_zero = assemble(CODE_BASE, |a| {
        a.mov(eax, 99u32).unwrap();
        a.xor(edx, edx).unwrap();
        a.xor(ecx, ecx).unwrap();
        a.div(ecx).unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("fault_div_zero", div_zero, 100));
}

#[test]
fn high_sparse_addresses_cross_page_smc_and_small_cache_limits() {
    // High sparse code address + cross-page load/store at DATA_BASE + 0xffc.
    let high_code = assemble(HIGH_CODE, |a| {
        a.mov(rax, 0x1122_3344_5566_7788u64).unwrap();
        a.mov(qword_ptr(rdi), rax).unwrap();
        a.mov(rbx, qword_ptr(rdi)).unwrap();
        a.ret().unwrap();
    });
    let mut s = Scenario {
        name: "high_sparse_cross_page",
        code_pages: vec![(HIGH_CODE, high_code)],
        code_perms: RX,
        data_pages: vec![
            (DATA_BASE, RW, vec![0u8; PAGE_SIZE]),
            (DATA_BASE_2, RW, vec![0u8; PAGE_SIZE]),
        ],
        entry_rip: HIGH_CODE,
        init_fn: |st| {
            st.regs[7] = DATA_BASE + PAGE_SIZE as u64 - 4; // spans DATA_BASE..DATA_BASE_2
        },
        root_rsp: ROOT_RSP,
        budget: 100,
        compare_flags_mask: DEFINED_RFLAGS,
        cache_limits: None,
    };
    assert_4way(&s);

    // Verify small host-page-aligned code cache limits behave identically across all engines.
    let host_page = adv_cpu_core::virtual_memory::host_page_size().unwrap();
    s.name = "small_cache_one_page";
    s = s.with_cache_limits(host_page, host_page, host_page);
    assert_4way(&s);
    s.name = "small_cache_two_pages";
    s = s.with_cache_limits(host_page * 2, host_page * 2, host_page * 2);
    assert_4way(&s);

    // SMC self-patch: patch immediate byte of `mov eax, 1; ret` at CODE_BASE+0x20 to 9.
    const RWX: Permissions = Permissions {
        read: true,
        write: true,
        execute: true,
    };
    let smc = assemble(CODE_BASE, |a| {
        a.mov(rdi, CODE_BASE + 0x21).unwrap();
        a.mov(byte_ptr(rdi), 9u32).unwrap();
        a.jmp(CODE_BASE + 0x20).unwrap();
    });
    let mut page = vec![0x90u8; 0x30];
    page[..smc.len()].copy_from_slice(&smc);
    page[0x20..0x26].copy_from_slice(&[0xb8, 1, 0, 0, 0, 0xc3]);
    assert_4way(&Scenario::simple("smc_self_patch", page, 100).with_code_perms(RWX));
}

#[test]
fn rep_string_ops_preserve_progress_overlaps_budget_and_faults() {
    // 1. Forward REP STOSB/STOSW/STOSD/STOSQ + zero-count REP STOSB on unmapped RDI + REP MOVSB/MOVSQ.
    let fwd = assemble(CODE_BASE, |a| {
        a.cld().unwrap();
        a.mov(rax, 0x1122_3344_5566_7788u64).unwrap();
        a.mov(rdi, DATA_BASE).unwrap();
        a.mov(rcx, 19u64).unwrap();
        a.rep().stosb().unwrap();
        a.mov(rcx, 5u64).unwrap();
        a.rep().stosw().unwrap();
        a.mov(rcx, 4u64).unwrap();
        a.rep().stosd().unwrap();
        a.mov(rcx, 3u64).unwrap();
        a.rep().stosq().unwrap();
        // Zero-count REP STOSB on unmapped address must not fault.
        a.mov(rdi, 0x0000_5555_0000_0000u64).unwrap();
        a.xor(ecx, ecx).unwrap();
        a.rep().stosb().unwrap();
        // Cross-page REP MOVSB and same-page forward overlapping REP MOVSB (pattern repeat).
        a.mov(rsi, DATA_BASE).unwrap();
        a.mov(rdi, DATA_BASE + PAGE_SIZE as u64 - 8).unwrap();
        a.mov(rcx, 24u64).unwrap();
        a.rep().movsb().unwrap();
        a.mov(rsi, DATA_BASE).unwrap();
        a.mov(rdi, DATA_BASE + 3).unwrap();
        a.mov(rcx, 15u64).unwrap();
        a.rep().movsb().unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("rep_string_forward", fwd, 10_000));

    // Confirm REP STOSB executes inside the block engine with zero fallbacks.
    let bulk_stos = assemble(CODE_BASE, |a| {
        a.mov(al, 0x5au32).unwrap();
        a.mov(rdi, DATA_BASE).unwrap();
        a.mov(rcx, 512u64).unwrap();
        a.rep().stosb().unwrap();
        a.ret().unwrap();
    });
    let mut mem = GuestAddressSpace::new(16);
    mem.map_zeroed(CODE_BASE, PAGE_SIZE as u64, RW).unwrap();
    mem.write(CODE_BASE, &bulk_stos).unwrap();
    mem.protect(CODE_BASE, PAGE_SIZE as u64, RX).unwrap();
    mem.map_zeroed(DATA_BASE, PAGE_SIZE as u64, RW).unwrap();
    mem.map_zeroed(STACK_BASE, STACK_SIZE, RW).unwrap();
    mem.write(ROOT_RSP, &ROOT_RET.to_le_bytes()).unwrap();
    let mut state = ScalarState::new(CODE_BASE);
    state.regs[4] = ROOT_RSP;
    let mut engine = Amd64BlockEngine::new().unwrap();
    let out = engine
        .run_slice(
            &mut state,
            &mut mem,
            1000,
            ROOT_RSP,
            STACK_BASE,
            STACK_BASE + STACK_SIZE,
            None,
        )
        .unwrap();
    assert!(
        matches!(out, Amd64SliceOutcome::RootReturn { retired: 515 }),
        "{out:?}"
    );
    assert_eq!(engine.stats.fallback_count, 1); // RootReturn only
    let mut check = [0u8; 512];
    mem.read(DATA_BASE, &mut check).unwrap();
    assert!(check.iter().all(|&b| b == 0x5a));

    // 2. Backward (DF=1) REP STOSB and REP MOVSB.
    let bwd = assemble(CODE_BASE, |a| {
        a.std().unwrap();
        a.mov(al, 0x33u32).unwrap();
        a.mov(rdi, DATA_BASE + 31).unwrap();
        a.mov(rcx, 12u64).unwrap();
        a.rep().stosb().unwrap();
        a.mov(rsi, DATA_BASE + 31).unwrap();
        a.mov(rdi, DATA_BASE_2 + 31).unwrap();
        a.mov(rcx, 12u64).unwrap();
        a.rep().movsb().unwrap();
        a.cld().unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("rep_string_backward", bwd, 1000));

    // 3. Mid-REP budget cutoff must match interpreter element-for-element.
    let budget_cut = assemble(CODE_BASE, |a| {
        a.mov(al, 0x77u32).unwrap();
        a.mov(rdi, DATA_BASE).unwrap();
        a.mov(rcx, 200u64).unwrap();
        a.rep().stosb().unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("rep_string_budget_cut", budget_cut, 25));

    // 4. Mid-REP write fault crossing from RW DATA_BASE_2 into RO_BASE preserves partial writes.
    let fault_mid = assemble(CODE_BASE, |a| {
        a.mov(al, 0x99u32).unwrap();
        a.mov(rdi, DATA_BASE_2 + PAGE_SIZE as u64 - 5).unwrap();
        a.mov(rcx, 10u64).unwrap();
        a.rep().stosb().unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("rep_string_mid_fault", fault_mid, 100));
}

#[test]
fn lock_atomics_xchg_cmpxchg_tzcnt_and_rep_ret_match_across_tiers() {
    // Include REP RET (0xf3 0xc3), LOCK ALU, XCHG mem, CMPXCHG match/mismatch, and TZCNT.
    let mut code = assemble(CODE_BASE, |a| {
        a.mov(rbx, 0x1122_3344_5566_7788u64).unwrap();
        a.mov(qword_ptr(rdi), rbx).unwrap();
        a.mov(rax, 0xdead_beef_cafe_babeu64).unwrap();
        a.xchg(qword_ptr(rdi), rax).unwrap();
        a.mov(rbx, qword_ptr(rdi)).unwrap();
        a.lock().and(dword_ptr(rdi + 8), 0x0f0f_0f0fu32).unwrap();
        a.lock().add(dword_ptr(rdi + 8), 7u32).unwrap();
        // CMPXCHG match
        a.mov(dword_ptr(rdi + 16), 0x1234_5678u32).unwrap();
        a.mov(eax, 0x1234_5678u32).unwrap();
        a.mov(ecx, 0x9abc_def0u32).unwrap();
        a.lock().cmpxchg(dword_ptr(rdi + 16), ecx).unwrap();
        a.setz(r8b).unwrap();
        // CMPXCHG mismatch (loads memory into EAX, clears ZF)
        a.mov(eax, 0x1111_1111u32).unwrap();
        a.lock().cmpxchg(dword_ptr(rdi + 16), ecx).unwrap();
        a.setz(r9b).unwrap();
        // TZCNT: non-zero, bit 0 set, and zero
        a.mov(edx, 0x0001_0000u32).unwrap();
        a.tzcnt(r10d, edx).unwrap();
        a.mov(edx, 0x0000_0001u32).unwrap();
        a.tzcnt(r11d, edx).unwrap();
        a.xor(edx, edx).unwrap();
        a.tzcnt(r12d, edx).unwrap();
        a.mov(r13, 0x0000_0008_0000_0000u64).unwrap();
        a.tzcnt(r14, r13).unwrap();
    });
    // Append REP RET (0xf3, 0xc3).
    code.extend_from_slice(&[0xf3, 0xc3]);
    assert_4way(
        &Scenario::simple("atomics_tzcnt_rep_ret", code, 1000)
            .with_init(|s| {
                s.regs[7] = DATA_BASE;
            })
            .with_data(DATA_BASE, RW, vec![0xffu8; PAGE_SIZE]),
    );

    // Fault on RO page during XCHG and CMPXCHG mismatch must not modify registers or flags.
    let ro_xchg = assemble(CODE_BASE, |a| {
        a.mov(rax, 0x42u64).unwrap();
        a.xchg(qword_ptr(rdi), rax).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("ro_xchg_fault", ro_xchg, 100).with_init(|s| {
            s.regs[7] = RO_BASE;
        }),
    );

    let ro_cmpxchg = assemble(CODE_BASE, |a| {
        a.mov(eax, 0x1234u32).unwrap();
        a.mov(ecx, 0x5678u32).unwrap();
        a.cmpxchg(dword_ptr(rdi), ecx).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("ro_cmpxchg_mismatch_fault", ro_cmpxchg, 100).with_init(|s| {
            s.regs[7] = RO_BASE;
        }),
    );
}

#[test]
fn xadd_cmpxchg16b_movlhps_movhlps_match_across_tiers() {
    let code = assemble(CODE_BASE, |a| {
        // XADD reg-reg across widths (including aliased dst == src).
        a.mov(rax, 0x1122_3344_5566_7788u64).unwrap();
        a.mov(rbx, 0x0102_0304_0506_0708u64).unwrap();
        a.xadd(rax, rbx).unwrap();
        a.xadd(eax, ebx).unwrap();
        a.xadd(ax, bx).unwrap();
        a.xadd(al, bl).unwrap();
        a.xadd(ecx, ecx).unwrap();

        // LOCK XADD mem-reg across widths.
        a.mov(r8, 0x1000_2000_3000_4000u64).unwrap();
        a.mov(qword_ptr(rdi), r8).unwrap();
        a.mov(r8, 0x0000_0000_ffff_ffffu64).unwrap();
        a.lock().xadd(qword_ptr(rdi), r8).unwrap();
        a.mov(r9d, 0x1234_5678u32).unwrap();
        a.lock().xadd(dword_ptr(rdi + 8), r9d).unwrap();
        a.mov(r10w, 0x7fffu32).unwrap();
        a.lock().xadd(word_ptr(rdi + 12), r10w).unwrap();
        a.mov(r11b, 0xffu32).unwrap();
        a.lock().xadd(byte_ptr(rdi + 14), r11b).unwrap();

        // LOCK CMPXCHG16B match (sets ZF=1, preserves CF=1).
        a.mov(rax, 0x1111_2222_3333_4444u64).unwrap();
        a.mov(rdx, 0x5555_6666_7777_8888u64).unwrap();
        a.mov(qword_ptr(rdi + 32), rax).unwrap();
        a.mov(qword_ptr(rdi + 40), rdx).unwrap();
        a.mov(rbx, 0xaaaa_bbbb_cccc_ddddu64).unwrap();
        a.mov(rcx, 0xeeee_ffff_0123_4567u64).unwrap();
        a.stc().unwrap();
        a.lock().cmpxchg16b(xmmword_ptr(rdi + 32)).unwrap();
        a.setz(r12b).unwrap();
        a.setc(r13b).unwrap();

        // LOCK CMPXCHG16B mismatch (clears ZF=0, loads mem into RAX:RDX, preserves CF=1).
        a.mov(rax, 0xdead_beef_0000_0001u64).unwrap();
        a.mov(rdx, 0xdead_beef_0000_0002u64).unwrap();
        a.stc().unwrap();
        a.lock().cmpxchg16b(xmmword_ptr(rdi + 32)).unwrap();
        a.setz(r14b).unwrap();
        a.setc(r15b).unwrap();

        // MOVLHPS and MOVHLPS (distinct and aliased operands).
        a.movdqu(xmm0, xmmword_ptr(rdi)).unwrap();
        a.movdqu(xmm1, xmmword_ptr(rdi + 32)).unwrap();
        a.movlhps(xmm0, xmm1).unwrap();
        a.movhlps(xmm1, xmm0).unwrap();
        a.movdqa(xmm2, xmm1).unwrap();
        a.movlhps(xmm2, xmm2).unwrap();
        a.movhlps(xmm2, xmm2).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("xadd_cmpxchg16b_movlhps_movhlps", code, 1000)
            .with_init(|s| {
                s.regs[1] = 0x1234_5678;
                s.regs[7] = DATA_BASE;
            })
            .with_data(DATA_BASE, RW, vec![0x5au8; PAGE_SIZE]),
    );

    // Fault cases: RO write fault on XADD / CMPXCHG16B and misaligned CMPXCHG16B.
    let ro_xadd = assemble(CODE_BASE, |a| {
        a.mov(eax, 7u32).unwrap();
        a.lock().xadd(dword_ptr(rdi), eax).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("ro_xadd_fault", ro_xadd, 100).with_init(|s| {
            s.regs[7] = RO_BASE;
        }),
    );

    let ro_cx16 = assemble(CODE_BASE, |a| {
        a.mov(rax, 1u64).unwrap();
        a.mov(rdx, 2u64).unwrap();
        a.lock().cmpxchg16b(xmmword_ptr(rdi)).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("ro_cmpxchg16b_fault", ro_cx16, 100).with_init(|s| {
            s.regs[7] = RO_BASE;
        }),
    );

    let unaligned_cx16 = assemble(CODE_BASE, |a| {
        a.mov(rax, 1u64).unwrap();
        a.mov(rdx, 2u64).unwrap();
        a.lock().cmpxchg16b(xmmword_ptr(rdi + 8)).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("unaligned_cmpxchg16b_fault", unaligned_cx16, 100).with_init(|s| {
            s.regs[7] = DATA_BASE;
        }),
    );
}

#[test]
fn packed_converts_pshufd_movd_cmpps_and_reciprocals_match_across_tiers() {
    // 1. Register MOVD/MOVQ, PSHUFD, PSLLQ/PSRAD/PACKSSWB, PANDN, CVTDQ2PS, CVTTPS2DQ, CVTPS2PD, CVTPD2PS, RCPPS/RSQRTPS.
    let code = assemble(CODE_BASE, |a| {
        a.mov(eax, 0x1234_5678u32).unwrap();
        a.movd(xmm0, eax).unwrap();
        a.mov(rbx, 0xdead_beef_cafe_babeu64).unwrap();
        a.movq(xmm1, rbx).unwrap();
        a.movq(xmm2, xmm1).unwrap();
        a.movd(ecx, xmm0).unwrap();
        a.movq(rdx, xmm2).unwrap();
        a.pshufd(xmm3, xmm4, 0b10_01_11_00).unwrap();
        a.psllq(xmm5, 7).unwrap();
        a.psllq(xmm6, 64).unwrap();
        a.psrad(xmm7, 3).unwrap();
        a.packsswb(xmm8, xmm9).unwrap();
        a.pandn(xmm10, xmm11).unwrap();
        a.cvtdq2ps(xmm12, xmm4).unwrap();
        a.cvttps2dq(xmm13, xmm12).unwrap();
        a.cvtps2pd(xmm14, xmm12).unwrap();
        a.cvtpd2ps(xmm15, xmm14).unwrap();
        a.rcpps(xmm0, xmm12).unwrap();
        a.ret().unwrap();
    });
    let init = |s: &mut ScalarState| {
        let ints: [i32; 4] = [-1024, 7, 42, 16384];
        for (i, v) in ints.iter().enumerate() {
            s.xmm[4][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        s.xmm[5] = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 1, 2, 3, 4, 5, 6, 7, 8,
        ];
        s.xmm[6] = [0xff; 16];
        for (i, v) in [-16i32, -1, 0, 1024].iter().enumerate() {
            s.xmm[7][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [-500i16, -128, 0, 127, 500, -1, 42, 32767]
            .iter()
            .enumerate()
        {
            s.xmm[8][i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
            s.xmm[9][i * 2..i * 2 + 2].copy_from_slice(&(-v).to_le_bytes());
        }
        s.xmm[10] = [0xf0; 16];
        s.xmm[11] = [0xaa; 16];
    };
    assert_4way(&Scenario::simple("packed_converts_and_simd_hot", code, 1000).with_init(init));

    // 2. CVTTPS2DQ overflow / NaN must bail to interpreter and produce 0x8000_0000.
    let overflow = assemble(CODE_BASE, |a| {
        a.cvttps2dq(xmm0, xmm1).unwrap();
        a.cvtps2dq(xmm2, xmm1).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("cvttps2dq_overflow_and_nan", overflow, 100).with_init(|s| {
            let vals: [f32; 4] = [f32::NAN, f32::INFINITY, 3.0e9, -2.5];
            for (i, v) in vals.iter().enumerate() {
                s.xmm[1][i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
        }),
    );

    // 3. CMPPS all 8 predicates including NaN lanes.
    let cmpps_code = assemble(CODE_BASE, |a| {
        a.movaps(xmm2, xmm0).unwrap();
        a.cmpps(xmm2, xmm1, 0).unwrap();
        a.movaps(xmm3, xmm0).unwrap();
        a.cmpps(xmm3, xmm1, 1).unwrap();
        a.movaps(xmm4, xmm0).unwrap();
        a.cmpps(xmm4, xmm1, 2).unwrap();
        a.movaps(xmm5, xmm0).unwrap();
        a.cmpps(xmm5, xmm1, 3).unwrap();
        a.movaps(xmm6, xmm0).unwrap();
        a.cmpps(xmm6, xmm1, 4).unwrap();
        a.movaps(xmm7, xmm0).unwrap();
        a.cmpps(xmm7, xmm1, 5).unwrap();
        a.movaps(xmm8, xmm0).unwrap();
        a.cmpps(xmm8, xmm1, 6).unwrap();
        a.movaps(xmm9, xmm0).unwrap();
        a.cmpps(xmm9, xmm1, 7).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("cmpps_all_predicates_with_nan", cmpps_code, 100).with_init(|s| {
            let a_vals: [f32; 4] = [1.0, 2.0, 3.0, f32::NAN];
            let b_vals: [f32; 4] = [2.0, 2.0, 1.0, 1.0];
            for i in 0..4 {
                s.xmm[0][i * 4..i * 4 + 4].copy_from_slice(&a_vals[i].to_le_bytes());
                s.xmm[1][i * 4..i * 4 + 4].copy_from_slice(&b_vals[i].to_le_bytes());
            }
        }),
    );
}

#[test]
fn constant_folded_branches_and_self_loops_preserve_exit_targets() {
    // 1. Always-not-taken branch (dead taken block pruned by reachable() must not remap fallthrough exit).
    let fallthrough = assemble(CODE_BASE, |a| {
        let mut taken = a.create_label();
        a.xor(ecx, ecx).unwrap();
        a.mov(qword_ptr(rdi + 0x78), rcx).unwrap();
        a.test(rcx, rcx).unwrap();
        a.jne(taken).unwrap();
        a.mov(eax, 0x1111_2222u32).unwrap();
        a.ret().unwrap();
        a.set_label(&mut taken).unwrap();
        a.mov(eax, 0xdead_beefu32).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("const_fold_jcc_fallthrough", fallthrough.clone(), 100)
            .with_init(|s| s.regs[7] = DATA_BASE),
    );
    // Same sequence with faulting store (rdi = 0) must preserve RFLAGS from xor before the fault.
    assert_4way(&Scenario::simple(
        "const_fold_jcc_fault_preserves_rflags",
        fallthrough,
        100,
    ));

    // 2. Always-taken branch.
    let taken = assemble(CODE_BASE, |a| {
        let mut target = a.create_label();
        a.mov(ecx, 1u32).unwrap();
        a.test(rcx, rcx).unwrap();
        a.jne(target).unwrap();
        a.mov(eax, 0xdead_beefu32).unwrap();
        a.ret().unwrap();
        a.set_label(&mut target).unwrap();
        a.mov(eax, 0x3333_4444u32).unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple("const_fold_jcc_taken", taken, 100));

    // 3. Constant-folded 1-iteration self-loop (always falls through).
    let one_iter_loop = assemble(CODE_BASE, |a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.xor(ecx, ecx).unwrap();
        a.mov(qword_ptr(rdi + 0x10), rcx).unwrap();
        a.test(rcx, rcx).unwrap();
        a.jne(head).unwrap();
        a.mov(eax, 0x5555_6666u32).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("const_fold_self_loop_fallthrough", one_iter_loop, 100)
            .with_init(|s| s.regs[7] = DATA_BASE),
    );

    // 4. Constant-folded infinite self-loop bounded by slice budget.
    let inf_loop = assemble(CODE_BASE, |a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.add(rax, 1).unwrap();
        a.xor(ecx, ecx).unwrap();
        a.test(rcx, rcx).unwrap();
        a.je(head).unwrap();
        a.ret().unwrap();
    });
    assert_4way(&Scenario::simple(
        "const_fold_self_loop_infinite",
        inf_loop,
        40,
    ));
}

#[test]
fn maskmovdqu_cvttpd2dq_minmax_pshuflw_and_bt_mem_match_across_tiers() {
    // 1. MASKMOVDQU: repeated in-page writes (TLB hit path), zero-mask on unmapped RDI,
    //    and cross-page masked write.
    let maskmov = assemble(CODE_BASE, |a| {
        a.mov(rdi, DATA_BASE).unwrap();
        a.maskmovdqu(xmm0, xmm1).unwrap();
        // Second write hits warm write_tlb fast path!
        a.add(rdi, 16).unwrap();
        a.maskmovdqu(xmm0, xmm1).unwrap();
        // Cross-page boundary between DATA_BASE and DATA_BASE_2
        a.mov(rdi, DATA_BASE + PAGE_SIZE as u64 - 8).unwrap();
        a.maskmovdqu(xmm0, xmm1).unwrap();
        // Zero mask on unmapped address must NOT fault.
        a.mov(rdi, 0x0000_5555_0000_0000u64).unwrap();
        a.pxor(xmm2, xmm2).unwrap();
        a.maskmovdqu(xmm0, xmm2).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("maskmovdqu_fast_cross_and_zero_mask", maskmov, 200).with_init(|s| {
            s.xmm[0] = [
                0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d,
                0x1e, 0x1f,
            ];
            s.xmm[1] = [
                0x80, 0x00, 0xff, 0x7f, 0x81, 0x01, 0x00, 0x80, 0x00, 0x80, 0x7f, 0xff, 0x00, 0x00,
                0x80, 0x7f,
            ];
        }),
    );

    // MASKMOVDQU partial fault on RO boundary: selected byte in RO_BASE faults before committing any byte.
    let maskmov_fault = assemble(CODE_BASE, |a| {
        a.mov(rdi, DATA_BASE_2 + PAGE_SIZE as u64 - 8).unwrap();
        a.maskmovdqu(xmm0, xmm1).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("maskmovdqu_partial_ro_fault", maskmov_fault, 100).with_init(|s| {
            s.xmm[0] = [0xaa; 16];
            s.xmm[1] = [0x80, 0, 0, 0, 0, 0, 0, 0, 0x80, 0, 0, 0, 0, 0, 0, 0];
        }),
    );

    // 2. CVTTPD2DQ / CVTPD2DQ (normal + out-of-range/NaN) + PSHUFLW / PSHUFHW.
    let cvt_and_shuf = assemble(CODE_BASE, |a| {
        a.cvttpd2dq(xmm2, xmm0).unwrap();
        a.cvtpd2dq(xmm3, xmm0).unwrap();
        a.cvttpd2dq(xmm4, xmm1).unwrap(); // overflow + NaN -> 0x8000_0000
        a.cvtpd2dq(xmm5, xmm1).unwrap();
        a.pshuflw(xmm6, xmm7, 0b10_00_11_01).unwrap();
        a.pshufhw(xmm8, xmm7, 0b01_11_00_10).unwrap();
        a.pshuflw(xmm7, xmm7, 0b00_01_10_11).unwrap();
        a.pshufhw(xmm7, xmm7, 0b11_10_01_00).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("cvttpd2dq_and_pshuflw_pshufhw", cvt_and_shuf, 200).with_init(|s| {
            let ok: [f64; 2] = [-12.75, 42.6];
            s.xmm[0][..8].copy_from_slice(&ok[0].to_le_bytes());
            s.xmm[0][8..].copy_from_slice(&ok[1].to_le_bytes());
            let bad: [f64; 2] = [3.0e10, f64::NAN];
            s.xmm[1][..8].copy_from_slice(&bad[0].to_le_bytes());
            s.xmm[1][8..].copy_from_slice(&bad[1].to_le_bytes());
            s.xmm[2] = [0xff; 16]; // verify upper 64 bits are zeroed
            s.xmm[3] = [0xff; 16];
            for i in 0..8 {
                let w = 0x1000u16 + i as u16 * 0x0111;
                s.xmm[7][i * 2..i * 2 + 2].copy_from_slice(&w.to_le_bytes());
            }
        }),
    );

    // 3. MINSS/MINSD/MINPS/MINPD and MAXSS/MAXSD/MAXPS/MAXPD including NaN & signed zeros.
    let minmax = assemble(CODE_BASE, |a| {
        a.movaps(xmm2, xmm0).unwrap();
        a.minps(xmm2, xmm1).unwrap();
        a.movaps(xmm3, xmm0).unwrap();
        a.maxps(xmm3, xmm1).unwrap();
        a.movaps(xmm4, xmm0).unwrap();
        a.minss(xmm4, xmm1).unwrap();
        a.movaps(xmm5, xmm0).unwrap();
        a.maxss(xmm5, xmm1).unwrap();
        a.movaps(xmm8, xmm6).unwrap();
        a.minpd(xmm8, xmm7).unwrap();
        a.movaps(xmm9, xmm6).unwrap();
        a.maxpd(xmm9, xmm7).unwrap();
        a.movaps(xmm10, xmm6).unwrap();
        a.minsd(xmm10, xmm7).unwrap();
        a.movaps(xmm11, xmm6).unwrap();
        a.maxsd(xmm11, xmm7).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("sse_min_max_nan_and_signed_zero", minmax, 200).with_init(|s| {
            let a_f32: [f32; 4] = [-0.0, f32::NAN, 3.0, -5.0];
            let b_f32: [f32; 4] = [0.0, 2.0, f32::NAN, -2.0];
            for i in 0..4 {
                s.xmm[0][i * 4..i * 4 + 4].copy_from_slice(&a_f32[i].to_le_bytes());
                s.xmm[1][i * 4..i * 4 + 4].copy_from_slice(&b_f32[i].to_le_bytes());
            }
            let a_f64: [f64; 2] = [0.0, f64::NAN];
            let b_f64: [f64; 2] = [-0.0, 7.5];
            for i in 0..2 {
                s.xmm[6][i * 8..i * 8 + 8].copy_from_slice(&a_f64[i].to_le_bytes());
                s.xmm[7][i * 8..i * 8 + 8].copy_from_slice(&b_f64[i].to_le_bytes());
            }
        }),
    );

    // 4. BT / BTS / BTR / BTC memory + imm8, plus RO fault preserving RFLAGS.CF.
    let bt_mem = assemble(CODE_BASE, |a| {
        a.mov(dword_ptr(rdi), 0x0000_0024u32).unwrap();
        a.bt(dword_ptr(rdi), 2).unwrap();
        a.setc(al).unwrap();
        a.bt(dword_ptr(rdi), 3).unwrap();
        a.setc(ah).unwrap();
        a.bts(dword_ptr(rdi), 3).unwrap();
        a.setc(bl).unwrap();
        a.btr(dword_ptr(rdi), 5).unwrap();
        a.setc(bh).unwrap();
        a.btc(dword_ptr(rdi), 0).unwrap();
        a.setc(cl).unwrap();
        a.mov(edx, dword_ptr(rdi)).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("bt_bts_btr_btc_mem_imm8", bt_mem, 200)
            .with_init(|s| s.regs[7] = DATA_BASE),
    );

    let bts_ro_fault = assemble(CODE_BASE, |a| {
        a.stc().unwrap();
        a.bts(dword_ptr(rdi), 0).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("bts_mem_ro_fault_preserves_cf", bts_ro_fault, 100)
            .with_init(|s| s.regs[7] = RO_BASE),
    );
}

#[test]
fn detailed_counters_disabled_matches_interpreter() {
    // Exercise arithmetic, loop, memory, indirect call, and REP STOS/MOVS with
    // per-block telemetry disabled and verify bit-exact state, memory, and retired count.
    let code = assemble(CODE_BASE, |a| {
        let mut loop_head = a.create_label();
        let mut callee = a.create_label();
        a.mov(rdi, DATA_BASE).unwrap();
        a.mov(al, 0x3cu32).unwrap();
        a.mov(rcx, 64u64).unwrap();
        a.rep().stosb().unwrap();
        a.mov(rsi, DATA_BASE).unwrap();
        a.mov(rdi, DATA_BASE + 128).unwrap();
        a.mov(rcx, 64u64).unwrap();
        a.rep().movsb().unwrap();
        a.lea(r10, ptr(callee)).unwrap();
        a.xor(eax, eax).unwrap();
        a.mov(rcx, 40u64).unwrap();
        a.set_label(&mut loop_head).unwrap();
        a.call(r10).unwrap();
        a.mov(dword_ptr(DATA_BASE + 256), eax).unwrap();
        a.dec(rcx).unwrap();
        a.jnz(loop_head).unwrap();
        a.ret().unwrap();
        a.set_label(&mut callee).unwrap();
        a.add(eax, 7u32).unwrap();
        a.ret().unwrap();
    });

    let sc = Scenario::simple("no_detailed_counters", code, 50_000);
    let want = run_engine(&sc, EngineKind::Interpreter);

    let (mut mem, mut state, watch_ranges) = build_env(&sc);
    let mut engine = Amd64BlockEngine::new()
        .unwrap()
        .with_detailed_counters(false);
    let mut retired = 0u64;
    let mut stop = RunStop::Budget;
    while retired < sc.budget {
        match engine
            .run_slice(
                &mut state,
                &mut mem,
                sc.budget - retired,
                ROOT_RSP,
                STACK_BASE,
                STACK_BASE + STACK_SIZE,
                None,
            )
            .unwrap()
        {
            Amd64SliceOutcome::RootReturn { retired: r } => {
                retired += r;
                if state.rip == ROOT_RET {
                    stop = RunStop::Returned;
                    break;
                }
                match state.step(&mut mem) {
                    Ok(ScalarStep::Returned | ScalarStep::Advanced) => retired += 1,
                    Err(e) => {
                        stop = RunStop::Fault(classify_error(&e));
                        break;
                    }
                }
                if state.rip == ROOT_RET {
                    stop = RunStop::Returned;
                    break;
                }
            }
            Amd64SliceOutcome::BudgetExhausted { retired: r } => {
                retired += r;
                break;
            }
            Amd64SliceOutcome::BudgetPartial { retired: r, .. } => {
                retired += r;
                match state.step(&mut mem) {
                    Ok(ScalarStep::Returned | ScalarStep::Advanced) => retired += 1,
                    Err(e) => {
                        stop = RunStop::Fault(classify_error(&e));
                        break;
                    }
                }
            }
            Amd64SliceOutcome::Fault { error, retired: r } => {
                retired += r;
                stop = RunStop::Fault(classify_error(&error));
                break;
            }
            other => panic!("unexpected slice outcome: {other:?}"),
        }
    }
    assert_eq!(stop, want.stop);
    assert_eq!(retired, want.retired);
    assert_eq!(state.rip, want.state.rip);
    assert_eq!(state.regs, want.state.regs);
    assert_eq!(
        state.rflags & DEFINED_RFLAGS,
        want.state.rflags & DEFINED_RFLAGS
    );
    assert_eq!(engine.stats.executed_blocks, 0);
    assert_eq!(engine.stats.native_instructions, 0);
    assert_eq!(snapshot_ranges(&mem, &watch_ranges), want.snapshots);
}

#[test]
fn same_base_tlb_spans_match_interpreter_and_preserve_fault_order() {
    // 1. Read span (4 aligned qwords from same base), write span (4 qwords),
    //    base overwrite breaking span, and aligned movaps inside span.
    let code = assemble(CODE_BASE, |a| {
        a.mov(rax, qword_ptr(rdi)).unwrap();
        a.mov(rbx, qword_ptr(rdi + 8)).unwrap();
        a.mov(rcx, qword_ptr(rdi + 16)).unwrap();
        a.mov(rdx, qword_ptr(rdi + 24)).unwrap();
        a.mov(qword_ptr(rsi), rax).unwrap();
        a.mov(qword_ptr(rsi + 8), rbx).unwrap();
        a.mov(qword_ptr(rsi + 16), rcx).unwrap();
        a.mov(qword_ptr(rsi + 24), rdx).unwrap();
        // Base overwrite terminates the read span cleanly.
        a.mov(r8, qword_ptr(rdi + 32)).unwrap();
        a.mov(rdi, qword_ptr(rdi + 40)).unwrap();
        a.mov(qword_ptr(rsi + 32), r8).unwrap();
        a.mov(qword_ptr(rsi + 40), rdi).unwrap();
        // Aligned 16-byte SIMD read/write spans.
        a.movaps(xmm0, xmmword_ptr(r9)).unwrap();
        a.movaps(xmm1, xmmword_ptr(r9 + 16)).unwrap();
        a.movaps(xmmword_ptr(r10), xmm0).unwrap();
        a.movaps(xmmword_ptr(r10 + 16), xmm1).unwrap();
        let mut exit = a.create_label();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    let mut data = vec![0u8; PAGE_SIZE];
    for i in 0..8u64 {
        let v = 0x0102_0304_0506_0700u64 + i;
        data[(i as usize) * 8..(i as usize) * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }
    data[0x100..0x120].copy_from_slice(&[0x5au8; 0x20]);
    assert_4way(
        &Scenario::simple("span_rw_and_base_overwrite", code, 500)
            .with_data(DATA_BASE, RW, data)
            .with_init(|s| {
                s.regs[7] = DATA_BASE; // rdi
                s.regs[6] = DATA_BASE + 0x200; // rsi
                s.regs[9] = DATA_BASE + 0x100; // r9
                s.regs[10] = DATA_BASE + 0x300; // r10
            }),
    );

    // 2. Cross-page span forces slow path and preserves all reads.
    let cross = assemble(CODE_BASE, |a| {
        a.mov(rax, qword_ptr(rdi)).unwrap();
        a.mov(rbx, qword_ptr(rdi + 8)).unwrap();
        a.mov(rcx, qword_ptr(rdi + 16)).unwrap();
        let mut exit = a.create_label();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("span_cross_page_read", cross, 200)
            .with_init(|s| s.regs[7] = DATA_BASE + PAGE_SIZE as u64 - 8),
    );

    // 3. Write span whose 2nd store hits RO_BASE must commit 1st store and fault on 2nd.
    let ro_fault = assemble(CODE_BASE, |a| {
        a.mov(qword_ptr(rdi), rax).unwrap();
        a.mov(qword_ptr(rdi + 8), rbx).unwrap();
        let mut exit = a.create_label();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("span_write_second_ro_fault", ro_fault, 200).with_init(|s| {
            s.regs[7] = DATA_BASE_2 + PAGE_SIZE as u64 - 8;
            s.regs[0] = 0x1122_3344_5566_7788;
            s.regs[3] = 0x99aa_bbcc_ddee_ff00;
        }),
    );

    // 4. Read span whose 2nd load hits unmapped page must preserve 1st load and fault on 2nd.
    let unmap_fault = assemble(CODE_BASE, |a| {
        a.mov(rax, qword_ptr(rdi)).unwrap();
        a.mov(rbx, qword_ptr(rdi + 8)).unwrap();
        let mut exit = a.create_label();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("span_read_second_unmapped_fault", unmap_fault, 200).with_init(|s| {
            s.regs[7] = RO_BASE + PAGE_SIZE as u64 - 8;
            s.regs[3] = 0xdead_beef_cafe_babe;
        }),
    );

    // 5. Aligned movaps inside span with misaligned base must raise fault cleanly.
    let misalign = assemble(CODE_BASE, |a| {
        a.movaps(xmm0, xmmword_ptr(rdi)).unwrap();
        a.movaps(xmm1, xmmword_ptr(rdi + 16)).unwrap();
        let mut exit = a.create_label();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("span_movaps_misaligned_fault", misalign, 200)
            .with_init(|s| s.regs[7] = DATA_BASE + 8),
    );

    // 6. SMC write mid-span on RWX code page must invalidate cleanly.
    let smc_code = assemble(CODE_BASE, |a| {
        a.mov(qword_ptr(rdi), rax).unwrap();
        a.mov(qword_ptr(rdi + 8), rbx).unwrap();
        let mut exit = a.create_label();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    let mut page = vec![0x90u8; 0x80];
    page[..smc_code.len()].copy_from_slice(&smc_code);
    assert_4way(
        &Scenario::simple("span_smc_write", page, 200)
            .with_code_perms(Permissions {
                read: true,
                write: true,
                execute: true,
            })
            .with_init(|s| {
                s.regs[7] = CODE_BASE + 0x40;
                s.regs[0] = 0x1111_2222_3333_4444;
                s.regs[3] = 0x5555_6666_7777_8888;
            }),
    );
}

// spec: EXEC-AMD64-72
#[test]
fn in_place_simd_rechecks_write_permission_and_recovers_cross_page_faults() {
    let code = assemble(CODE_BASE, |a| {
        let mut top = a.create_label();
        a.set_label(&mut top).unwrap();
        a.movdqu(xmm0, xmmword_ptr(rdi)).unwrap();
        a.paddw(xmm0, xmm1).unwrap();
        a.psrlw(xmm0, 1).unwrap();
        a.movdqu(xmmword_ptr(rdi), xmm0).unwrap();
        a.add(rdi, 16).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.ret().unwrap();
    });
    for budget in [10, 17, 18, 64] {
        for perms in [RW, RO] {
            let s = Scenario::simple("in_place_simd", code.clone(), budget)
                .with_data(DATA_BASE, RW, vec![0x51; PAGE_SIZE])
                .with_data(DATA_BASE_2, perms, vec![0x99; PAGE_SIZE]);
            assert_4way(&s.clone().with_init(|s| {
                s.regs[1] = 5;
                s.regs[7] = DATA_BASE_2 - 32;
            }));
            assert_4way(&s.with_init(|s| {
                s.regs[1] = 5;
                s.regs[7] = DATA_BASE_2 - 40;
            }));
        }
    }
}

#[test]
fn warm_spans_preserve_aliases_and_partial_budgets() {
    let code = assemble(CODE_BASE, |a| {
        let mut top = a.create_label();
        a.set_label(&mut top).unwrap();
        a.mov(eax, dword_ptr(rsi + 4)).unwrap();
        a.mov(edx, dword_ptr(rsi + 8)).unwrap();
        a.mov(dword_ptr(rdi), edx).unwrap();
        a.mov(dword_ptr(rdi + 4), eax).unwrap();
        a.movdqu(xmm1, xmmword_ptr(rsi + 16)).unwrap();
        a.movdqu(xmm2, xmmword_ptr(rsi + 32)).unwrap();
        a.movdqu(xmmword_ptr(rdi + 16), xmm2).unwrap();
        a.movdqu(xmmword_ptr(rdi + 32), xmm1).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.ret().unwrap();
    });
    for budget in [11, 13, 17, 80] {
        assert_4way(
            &Scenario::simple("warm_span", code.clone(), budget)
                .with_data(DATA_BASE, RW, (0..=255).collect())
                .with_init(|s| {
                    s.regs[1] = 4;
                    s.regs[6] = DATA_BASE + 1;
                    s.regs[7] = DATA_BASE + 1;
                }),
        );
    }
}

#[test]
fn packed_shuffle_fast_paths_match_distinct_and_aliased_inputs() {
    for imm in [
        0x00, 0x55, 0xaa, 0xff, 0x88, 0xdd, 0x44, 0xee, 0xe4, 0x39, 0x93, 0x4e, 0x50, 0xfa, 0x21,
        0x31,
    ] {
        let code = assemble(CODE_BASE, |a| {
            let mut exit = a.create_label();
            a.pshufd(xmm2, xmm0, imm).unwrap();
            a.shufps(xmm0, xmm1, imm).unwrap();
            a.shufps(xmm1, xmm1, imm).unwrap();
            a.jmp(exit).unwrap();
            a.set_label(&mut exit).unwrap();
            a.ret().unwrap();
        });
        assert_4way(&Scenario::simple("shuffle32", code, 50).with_init(|s| {
            s.xmm[0] = std::array::from_fn(|i| i as u8);
            s.xmm[1] = std::array::from_fn(|i| i as u8 + 16);
        }));
    }
}

// spec: A64A-AMD64-1
#[test]
fn narrow_producers_preserve_signed_boundaries_and_clear_stale_high_bits() {
    let code = assemble(CODE_BASE, |a| {
        let mut exit = a.create_label();
        a.pextrw(eax, xmm0, 7).unwrap();
        a.movsxd(rax, eax).unwrap();
        a.pmovmskb(ebx, xmm0).unwrap();
        a.movsxd(rbx, ebx).unwrap();
        a.movzx(ecx, byte_ptr(rsi)).unwrap();
        a.movsxd(rcx, ecx).unwrap();
        a.movzx(edx, word_ptr(rsi)).unwrap();
        a.movsxd(rdx, edx).unwrap();
        a.movsx(r8d, byte_ptr(rsi)).unwrap();
        a.movsxd(r8, r8d).unwrap();
        a.movsx(r9d, word_ptr(rsi)).unwrap();
        a.movsxd(r9, r9d).unwrap();
        a.movsxd(r10, r10d).unwrap();
        a.mov(r11d, r11d).unwrap();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    for byte in [0, 0x7f, 0x80, 0xff] {
        let mut scene = Scenario::simple("narrow_producers", code.clone(), 50)
            .with_data(DATA_BASE, RW, vec![byte; PAGE_SIZE])
            .with_init(|s| {
                s.regs[..4].fill(u64::MAX);
                s.regs[6] = DATA_BASE;
                s.regs[8..12].fill(0x1234_5678_8000_0000);
                s.xmm[0].fill(0xff);
            });
        assert_4way(&scene);
        scene.budget = 7;
        assert_4way(&scene);
    }
}

#[test]
fn tier2_ssa_admits_expanded_sse_ops_and_matches_interpreter() {
    let code = assemble(CODE_BASE, |a| {
        let mut exit = a.create_label();
        a.movaps(xmm2, xmm0).unwrap();
        a.pandn(xmm2, xmm1).unwrap();
        a.movaps(xmm3, xmm0).unwrap();
        a.andnps(xmm3, xmm1).unwrap();
        a.movaps(xmm4, xmm0).unwrap();
        a.shufps(xmm4, xmm1, 0b10_01_11_00).unwrap();
        a.pshufd(xmm5, xmm0, 0b01_11_00_10).unwrap();
        a.pshuflw(xmm6, xmm0, 0b11_00_10_01).unwrap();
        a.pshufhw(xmm7, xmm0, 0b00_11_01_10).unwrap();
        a.psllw(xmm5, 4).unwrap();
        a.psrld(xmm6, 35).unwrap(); // >= 32 -> zero
        a.psrad(xmm7, 40).unwrap(); // >= 32 -> sign fill
        a.movq(xmm8, xmm0).unwrap();
        a.cvtdq2ps(xmm9, xmm0).unwrap();
        a.cvtdq2pd(xmm10, xmm0).unwrap();
        a.cvtps2pd(xmm15, xmm9).unwrap();
        a.cvtpd2ps(xmm1, xmm10).unwrap();
        a.cvtss2sd(xmm11, xmm9).unwrap();
        a.cvtsd2ss(xmm12, xmm10).unwrap();
        a.pextrw(eax, xmm0, 3).unwrap();
        a.pmovmskb(ebx, xmm0).unwrap();
        a.minps(xmm2, xmm13).unwrap();
        a.maxpd(xmm10, xmm14).unwrap();
        a.minss(xmm12, xmm13).unwrap();
        a.maxsd(xmm11, xmm14).unwrap();
        // End with a direct jump so Tier-2 SSA admits the block (ret stays on Tier-1).
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    let init = |s: &mut ScalarState| {
        s.xmm[0] = [
            0x81, 0x02, 0x83, 0x04, 0x05, 0x86, 0x07, 0x88, 0x99, 0x0a, 0xab, 0x0c, 0xfd, 0x0e,
            0x8f, 0xff,
        ];
        s.xmm[1] = [
            0x0f, 0xf0, 0x33, 0xcc, 0x55, 0xaa, 0x11, 0xee, 0x77, 0x88, 0x99, 0x66, 0x22, 0xdd,
            0x44, 0xbb,
        ];
        let f32s: [f32; 4] = [-0.0, f32::NAN, 1.5, -3.5];
        let f64s: [f64; 2] = [0.0, f64::NAN];
        for i in 0..4 {
            s.xmm[13][i * 4..i * 4 + 4].copy_from_slice(&f32s[i].to_le_bytes());
        }
        for i in 0..2 {
            s.xmm[14][i * 8..i * 8 + 8].copy_from_slice(&f64s[i].to_le_bytes());
        }
    };
    let sc = Scenario::simple("tier2_expanded_sse_ops", code, 500).with_init(init);
    assert_4way(&sc);

    // Explicitly verify the block promoted into Tier-2 SSA (optimized_blocks > 0).
    let (mut mem, mut state, _) = build_env(&sc);
    let mut engine = Amd64BlockEngine::new()
        .unwrap()
        .with_tier2(true)
        .with_tier2_threshold(0);
    let _ = engine
        .run_slice(
            &mut state,
            &mut mem,
            sc.budget,
            ROOT_RSP,
            STACK_BASE,
            STACK_BASE + STACK_SIZE,
            None,
        )
        .unwrap();
    assert!(
        engine.stats.optimized_blocks > 0,
        "expected expanded SSE block to compile with Tier-2 SSA"
    );
}

// spec: EXEC-AMD64-26
#[test]
fn packed_word_products_and_byte_shifts_match_across_tiers() {
    let code = assemble(CODE_BASE, |a| {
        let mut exit = a.create_label();
        a.movaps(xmm2, xmm0).unwrap();
        a.movaps(xmm3, xmm0).unwrap();
        a.movaps(xmm4, xmm0).unwrap();
        a.pmaddwd(xmm2, xmm1).unwrap();
        a.pmulhw(xmm3, xmm1).unwrap();
        a.pmulhuw(xmm4, xmm1).unwrap();
        a.movaps(xmm5, xmm2).unwrap();
        a.pslldq(xmm5, 3).unwrap();
        a.psrldq(xmm0, 7).unwrap();
        a.pslldq(xmm1, 16).unwrap();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    let sc = Scenario::simple("packed_word_products", code, 100).with_init(|s| {
        s.xmm[0] = 0x8012_7fff_aaaa_ffff_1234_5678_8000_8000u128.to_le_bytes();
        s.xmm[1] = 0x7ffe_ffff_8001_1234_abcd_aaaa_8000_8000u128.to_le_bytes();
    });
    assert_4way(&sc);
    let (mut mem, mut state, _) = build_env(&sc);
    let mut engine = Amd64BlockEngine::new()
        .unwrap()
        .with_tier2(true)
        .with_tier2_threshold(0);
    engine
        .run_slice(
            &mut state,
            &mut mem,
            sc.budget,
            ROOT_RSP,
            STACK_BASE,
            STACK_BASE + STACK_SIZE,
            None,
        )
        .unwrap();
    assert!(engine.stats.optimized_blocks > 0);
}

// spec: EXEC-AMD64-79
#[test]
fn byte_multiply_add_saturates_pairs_natively_across_tiers() {
    let code = assemble(CODE_BASE, |a| {
        let mut exit = a.create_label();
        a.movaps(xmm2, xmm0).unwrap();
        a.movaps(xmm3, xmm1).unwrap();
        a.pmaddubsw(xmm2, xmm1).unwrap();
        a.pmaddubsw(xmm3, xmm3).unwrap();
        a.pmaddubsw(xmm0, xmmword_ptr(rsi)).unwrap();
        a.jmp(exit).unwrap();
        a.set_label(&mut exit).unwrap();
        a.ret().unwrap();
    });
    let data = (0..PAGE_SIZE).map(|i| (i * 37 + 11) as u8).collect();
    let sc = Scenario::simple("byte_multiply_add", code, 100)
        .with_data(DATA_BASE, RW, data)
        .with_init(|s| {
            s.xmm[0] = [
                0xff, 0xff, 0xff, 0xff, 0x80, 0x01, 0x00, 0x00, 0x12, 0xfe, 0x7f, 0x80, 0x33, 0xc4,
                0x01, 0xff,
            ];
            s.xmm[1] = [
                0x7f, 0x7f, 0x80, 0x80, 0xff, 0x02, 0x7f, 0x80, 0x9c, 0x05, 0x81, 0x7e, 0xf0, 0x0d,
                0x80, 0x7f,
            ];
            s.regs[6] = DATA_BASE;
        });
    assert_4way(&sc);
    for tier2 in [false, true] {
        let (mut mem, mut state, _) = build_env(&sc);
        let mut engine = Amd64BlockEngine::new()
            .unwrap()
            .with_tier2(tier2)
            .with_tier2_threshold(0);
        engine
            .run_slice(
                &mut state,
                &mut mem,
                sc.budget,
                ROOT_RSP,
                STACK_BASE,
                STACK_BASE + STACK_SIZE,
                None,
            )
            .unwrap();
        let words: Vec<u16> = state.xmm[2][..8]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&w| u16::from_le_bytes(w))
            .collect();
        assert_eq!(words, [0x7fff, 0x8000, 0xff82, 0x0000], "tier2={tier2}");
        assert_eq!(
            engine
                .stats
                .fallback_reasons
                .get(&FallbackReason::UnsupportedInstruction),
            None,
            "tier2={tier2}"
        );
        assert_eq!(engine.stats.optimized_blocks > 0, tier2);
    }
}

// spec: EXEC-AMD64-79 EXEC-AMD64-24
#[test]
fn byte_shuffles_rounded_products_and_byte_sums_run_natively_across_tiers() {
    for shift in [0u32, 5, 16, 20, 32] {
        let code = assemble(CODE_BASE, |a| {
            let mut exit = a.create_label();
            a.movaps(xmm2, xmm0).unwrap();
            a.movaps(xmm3, xmm0).unwrap();
            a.movaps(xmm4, xmm0).unwrap();
            a.movaps(xmm5, xmm0).unwrap();
            a.movaps(xmm6, xmm1).unwrap();
            a.pshufb(xmm2, xmm1).unwrap();
            a.pmulhrsw(xmm3, xmm1).unwrap();
            a.psadbw(xmm4, xmm1).unwrap();
            a.palignr(xmm5, xmm1, shift).unwrap();
            a.pshufb(xmm6, xmm6).unwrap();
            a.pmulhrsw(xmm7, xmm7).unwrap();
            a.psadbw(xmm8, xmmword_ptr(rsi)).unwrap();
            a.pshufb(xmm9, xmmword_ptr(rsi + 16)).unwrap();
            a.pmulhrsw(xmm10, xmmword_ptr(rsi + 32)).unwrap();
            a.palignr(xmm11, xmmword_ptr(rsi + 48), shift).unwrap();
            a.jmp(exit).unwrap();
            a.set_label(&mut exit).unwrap();
            a.ret().unwrap();
        });
        let data = (0..PAGE_SIZE).map(|i| (i * 73 + 5) as u8).collect();
        let sc = Scenario::simple("ssse3_bytes_and_rounding", code, 100)
            .with_data(DATA_BASE, RW, data)
            .with_init(|s| {
                s.xmm[0] = 0x8000_7fff_8000_0001_c3a5_1234_ffff_4000u128.to_le_bytes();
                s.xmm[1] = 0x0f8f_1080_7f03_0e40_8000_8000_ffff_7fffu128.to_le_bytes();
                s.xmm[7] = 0x8000_8000_7fff_0001_ffff_c000_4000_2345u128.to_le_bytes();
                for (i, v) in s.xmm[8..12].iter_mut().enumerate() {
                    *v = std::array::from_fn(|j| (i * 41 + j * 29) as u8);
                }
                s.regs[6] = DATA_BASE;
            });
        assert_4way(&sc);
        for tier2 in [false, true] {
            let (mut mem, mut state, _) = build_env(&sc);
            let mut engine = Amd64BlockEngine::new()
                .unwrap()
                .with_tier2(tier2)
                .with_tier2_threshold(0);
            engine
                .run_slice(
                    &mut state,
                    &mut mem,
                    sc.budget,
                    ROOT_RSP,
                    STACK_BASE,
                    STACK_BASE + STACK_SIZE,
                    None,
                )
                .unwrap();
            assert_eq!(
                engine
                    .stats
                    .fallback_reasons
                    .get(&FallbackReason::UnsupportedInstruction),
                None,
                "tier2={tier2} shift={shift}"
            );
            assert_eq!(engine.stats.optimized_blocks > 0, tier2);
        }
    }
}

// spec: EXEC-AMD64-24
#[test]
fn byte_mask_gathers_every_sign_pattern_without_clobbering_source() {
    for keep in [0xffff, 0xff, 0xaa, 0xaaaa, 0x88, 0x8888, 0x8080, 0x8921] {
        let code = assemble(CODE_BASE, |a| {
            let mut exit = a.create_label();
            a.pmovmskb(eax, xmm0).unwrap();
            if keep != 0xffff {
                a.and(eax, keep).unwrap();
            }
            a.jmp(exit).unwrap();
            a.set_label(&mut exit).unwrap();
            a.ret().unwrap();
        });
        let sc = Scenario::simple("all_byte_masks", code, 10);
        let (mut mem, initial, _) = build_env(&sc);
        for tier2 in [false, true] {
            let mut engine = Amd64BlockEngine::new()
                .unwrap()
                .with_tier2(tier2)
                .with_tier2_threshold(0);
            for mask in 0..=u16::MAX {
                let mut state = initial.clone();
                let bytes = std::array::from_fn(|i| {
                    (((mask >> i) & 1) as u8) << 7 | ((i * 53) as u8 & 127)
                });
                state.xmm[0] = bytes;
                state.regs[0] = u64::MAX;
                engine
                    .run_slice(
                        &mut state,
                        &mut mem,
                        sc.budget,
                        ROOT_RSP,
                        STACK_BASE,
                        STACK_BASE + STACK_SIZE,
                        None,
                    )
                    .unwrap();
                assert_eq!(state.regs[0], u64::from(mask) & keep as u64);
                assert_eq!(state.xmm[0], bytes);
            }
            assert_eq!(engine.stats.optimized_blocks > 0, tier2);
        }
    }
}

// spec: EXEC-AMD64-24, EXEC-AMD64-72
#[test]
fn masked_byte_signs_preserve_live_and_fault_inputs() {
    // A fault before the AND and a register copy live at exit must
    // both expose every sign bit.
    for fault in [true, false] {
        let code = assemble(CODE_BASE, |a| {
            let mut exit = a.create_label();
            a.pmovmskb(eax, xmm0).unwrap();
            if fault {
                a.mov(edx, dword_ptr(rsi)).unwrap();
            } else {
                a.mov(edx, eax).unwrap();
            }
            a.and(eax, 0x88).unwrap();
            a.jmp(exit).unwrap();
            a.set_label(&mut exit).unwrap();
            a.ret().unwrap();
        });
        let scene = Scenario::simple("live_byte_signs", code, 10).with_init(|s| {
            s.xmm[0] = [0xff; 16];
            s.regs[6] = 0;
        });
        assert_4way(&scene);
    }
}

#[test]
fn loop_flags_survive_first_and_later_faults_and_partial_budgets() {
    fn seed_unused(s: &mut ScalarState) {
        // Detect clobbers of guest registers borrowed for loop invariants.
        for i in [0, 5, 8, 9, 10, 11, 12, 13, 14, 15] {
            s.regs[i] = 0x1234_5678_0000_0000 + i as u64;
        }
    }
    for compare in [true, false] {
        let code = assemble(CODE_BASE, |a| {
            let mut top = a.create_label();
            a.set_label(&mut top).unwrap();
            a.movdqu(xmm1, xmmword_ptr(rsi)).unwrap();
            a.movdqu(xmmword_ptr(rdi), xmm1).unwrap();
            a.add(rsi, rdx).unwrap();
            a.add(rdi, rdx).unwrap();
            if compare {
                a.cmp(rsi, rbx).unwrap();
                a.jb(top).unwrap();
            } else {
                a.dec(ecx).unwrap();
                a.jnz(top).unwrap();
            }
            a.ret().unwrap();
        });
        for budget in [6, 7, 12, 13, 64] {
            let s = Scenario::simple("loop_flags", code.clone(), budget).with_data(
                DATA_BASE,
                RW,
                vec![0xa7; PAGE_SIZE],
            );
            assert_4way(&s.clone().with_init(|s| {
                seed_unused(s);
                s.regs[1] = 4;
                s.regs[2] = 16;
                s.regs[3] = DATA_BASE + 64;
                s.regs[6] = DATA_BASE;
                s.regs[7] = RO_BASE - 32;
                s.rflags = 0xad7;
            }));
            assert_4way(&s.clone().with_init(|s| {
                seed_unused(s);
                s.regs[1] = 4;
                s.regs[2] = 16;
                s.regs[3] = DATA_BASE + 64;
                s.regs[6] = DATA_BASE;
                s.regs[7] = RO_BASE;
                s.rflags = 0xad7;
            }));
            assert_4way(&s.with_init(|s| {
                seed_unused(s);
                s.regs[1] = 4;
                s.regs[2] = 16;
                s.regs[3] = DATA_BASE + 64;
                s.regs[6] = DATA_BASE;
                s.regs[7] = DATA_BASE_2;
                s.rflags = 0xad7;
            }));
        }
    }
}

#[test]
fn conditional_links_preserve_every_signed_unsigned_and_parity_condition() {
    for cc in 0..16 {
        // cmp eax,edx; jcc taken; mov ecx,1; ret; taken: mov ecx,2; ret
        let code = vec![
            0x39,
            0xd0,
            0x70 + cc,
            6,
            0xb9,
            1,
            0,
            0,
            0,
            0xc3,
            0xb9,
            2,
            0,
            0,
            0,
            0xc3,
        ];
        let scenario = Scenario::simple("conditional_links", code, 10);
        assert_4way(&scenario);
        assert_4way(&scenario.clone().with_init(|s| s.regs[2] = 1));
        assert_4way(&scenario.clone().with_init(|s| s.regs[0] = 1));
        assert_4way(&scenario.with_init(|s| {
            s.regs[0] = 1 << 31;
            s.regs[2] = 1;
        }));
    }
}

#[test]
fn resident_inputs_survive_borrowed_temporaries_and_fault_exits() {
    for fault in [false, true] {
        let code = assemble(CODE_BASE, |a| {
            a.movdqu(xmm0, xmmword_ptr(rsi)).unwrap();
            a.paddw(xmm0, xmm1).unwrap();
            a.pmulhw(xmm0, xmm2).unwrap();
            a.pxor(xmm0, xmm8).unwrap();
            a.mov(rax, r8).unwrap();
            a.adc(rax, r9).unwrap();
            a.inc(r10).unwrap();
            a.movdqu(xmmword_ptr(rdi), xmm0).unwrap();
            if fault {
                a.mov(word_ptr(rbx), ax).unwrap();
            }
            a.ret().unwrap();
        });
        assert_4way(
            &Scenario::simple("resident_inputs", code, 24)
                .with_data(DATA_BASE, RW, vec![0x3a; PAGE_SIZE])
                .with_init(|s| {
                    for (i, v) in s.xmm.iter_mut().enumerate() {
                        *v = [i as u8 * 13; 16];
                    }
                    s.regs[3] = RO_BASE;
                    s.regs[6] = DATA_BASE;
                    s.regs[7] = DATA_BASE_2;
                    for (i, v) in s.regs[8..].iter_mut().enumerate() {
                        *v = u64::MAX - i as u64;
                    }
                    s.rflags = 0xad7;
                }),
        );
    }
}

#[test]
fn conditional_links_reuse_only_compatible_native_flags() {
    // Exercise carry polarity, preserved carry, logical CF/OF clearing,
    // immediate AF, and conditions that still require packed RFLAGS.
    for op in [
        &[0x83, 0xc0, 0x11][..], // add eax,17
        &[0x83, 0xe8, 0x11],     // sub eax,17
        &[0xff, 0xc0],           // inc eax
        &[0xff, 0xc8],           // dec eax
        &[0x85, 0xc0],           // test eax,eax
        &[0xf7, 0xd8],           // neg eax
    ] {
        for cc in 0..16 {
            let mut code = op.to_vec();
            code.extend([0x70 + cc, 6, 0xb9, 1, 0, 0, 0, 0xc3, 0xb9, 2, 0, 0, 0, 0xc3]);
            let scenario = Scenario::simple("published_condition", code, 10);
            assert_4way(&scenario.clone().with_init(|s| {
                s.regs[0] = 0xffff_ffff;
                s.rflags = 0xad7;
            }));
            assert_4way(&scenario.with_init(|s| {
                s.regs[0] = 0x8000_0000;
            }));
        }
    }
}

#[test]
fn linked_exit_hints_preserve_swaps_and_pre_store_fault_state() {
    let code = assemble(CODE_BASE, |a| {
        let mut next = a.create_label();
        a.movaps(xmm4, xmm0).unwrap();
        a.movaps(xmm0, xmm1).unwrap();
        a.movaps(xmm1, xmm4).unwrap();
        a.mov(r8, rax).unwrap();
        a.mov(rax, rdx).unwrap();
        a.mov(rdx, r8).unwrap();
        a.paddw(xmm2, xmm1).unwrap();
        a.movdqu(xmmword_ptr(rdi), xmm2).unwrap();
        a.pxor(xmm4, xmm4).unwrap();
        a.jmp(next).unwrap();
        a.set_label(&mut next).unwrap();
        a.paddw(xmm0, xmm2).unwrap();
        a.add(rax, rdx).unwrap();
        a.ret().unwrap();
    });
    let s = Scenario::simple("exit_hints", code, 32)
        .with_data(DATA_BASE, RW, vec![0; PAGE_SIZE])
        .with_init(|s| {
            s.xmm[0] = [7; 16];
            s.xmm[1] = [23; 16];
            s.xmm[2] = [91; 16];
            s.regs[0] = 13;
            s.regs[2] = 29;
            s.regs[7] = DATA_BASE;
        });
    assert_4way(&s);
    assert_4way(&s.with_data(DATA_BASE, RO, vec![0; PAGE_SIZE]));
}

#[test]
fn forward_arm_loop_preserves_partial_registers_faults_and_budgets() {
    let code = assemble(CODE_BASE, |a| {
        let mut head = a.create_label();
        let mut join = a.create_label();
        a.set_label(&mut head).unwrap();
        a.test(ecx, 1).unwrap();
        a.jz(join).unwrap();
        a.mov(eax, edx).unwrap();
        a.mov(bl, al).unwrap();
        a.lea(rdx, ptr(rdx + 3)).unwrap();
        a.set_label(&mut join).unwrap();
        a.mov(qword_ptr(rdi), rax).unwrap();
        a.add(rdi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
        a.ret().unwrap();
    });
    for budget in 1..=38 {
        let s = Scenario::simple("forward_arm", code.clone(), budget).with_data(
            DATA_BASE,
            RW,
            vec![0; PAGE_SIZE],
        );
        assert_4way(&s.clone().with_init(|s| {
            s.regs[0] = u64::MAX;
            s.regs[1] = 4;
            s.regs[2] = 19;
            s.regs[3] = u64::MAX;
            s.regs[7] = DATA_BASE;
            s.rflags = 0xad7;
        }));
        assert_4way(&s.with_init(|s| {
            s.regs[1] = 4;
            s.regs[2] = 23;
            s.regs[7] = DATA_BASE + PAGE_SIZE as u64 - 16;
        }));
    }
}

#[test]
fn loops_read_previous_carry_and_auxiliary_flags() {
    for sub in [false, true] {
        let code = assemble(CODE_BASE, |a| {
            let mut head = a.create_label();
            a.set_label(&mut head).unwrap();
            if sub {
                a.sbb(eax, edx).unwrap();
            } else {
                a.adc(eax, edx).unwrap();
            }
            a.dec(ecx).unwrap();
            a.jnz(head).unwrap();
            a.ret().unwrap();
        });
        for budget in 1..=25 {
            assert_4way(
                &Scenario::simple("carry_loop", code.clone(), budget).with_init(|s| {
                    s.regs[0] = 0xffff_ffff;
                    s.regs[1] = 7;
                    s.regs[2] = 0x8000_0000;
                    s.rflags = 0xad7;
                }),
            );
        }
    }
    let code = assemble(CODE_BASE, |a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.xor(eax, ebx).unwrap();
        a.mov(rax, qword_ptr(rdi)).unwrap();
        a.add(rdi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("logic_fault", code, 50)
            .with_data(DATA_BASE, RW, vec![0; PAGE_SIZE])
            .with_init(|s| {
                s.regs[1] = 3;
                s.regs[7] = DATA_BASE + PAGE_SIZE as u64 - 8;
                s.rflags = 0xad7;
            }),
    );
}

// spec: EXEC-AMD64-72
#[test]
fn copy_strip_must_preserve_zero_extension_before_a_wide_store() {
    for vector in [true, false] {
        let code = assemble(CODE_BASE, |a| {
            let mut head = a.create_label();
            a.set_label(&mut head).unwrap();
            if vector {
                a.movups(xmm0, xmmword_ptr(rsi)).unwrap();
                a.movq(rax, xmm0).unwrap();
                a.movq(xmm0, rax).unwrap();
                a.movups(xmmword_ptr(rdi), xmm0).unwrap();
            } else {
                a.mov(rax, qword_ptr(rsi)).unwrap();
                a.mov(eax, eax).unwrap();
                a.mov(qword_ptr(rdi), rax).unwrap();
            }
            let step = if vector { 16 } else { 8 };
            a.add(rsi, step).unwrap();
            a.add(rdi, step).unwrap();
            a.sub(ecx, 1).unwrap();
            a.jnz(head).unwrap();
            a.ret().unwrap();
        });
        let mut sc = Scenario::simple(
            if vector {
                "copy_strip_movq"
            } else {
                "copy_strip_zero_extend"
            },
            code,
            2048,
        )
        .with_data(DATA_BASE, RW, vec![0xad; PAGE_SIZE])
        .with_init(|s| {
            s.regs[1] = 129;
            s.regs[6] = DATA_BASE;
            s.regs[7] = DATA_BASE_2;
        });
        for budget in [150, 2048] {
            sc.budget = budget;
            assert_4way(&sc);
        }
    }
}

// spec: EXEC-AMD64-72
#[test]
fn copy_strip_preserves_forward_dependencies_and_page_faults() {
    let bytes: Vec<u8> = (0..PAGE_SIZE).map(|i| (i * 71 + i / 13) as u8).collect();
    for width in [1, 2, 4, 8, 16] {
        for delta in [-5, 0, width, 63, 64, 65, 129] {
            let code = assemble(CODE_BASE, |a| {
                let mut head = a.create_label();
                a.lea(rdi, ptr(rsi + delta)).unwrap();
                a.mov(ecx, 512 / width + 3).unwrap();
                a.set_label(&mut head).unwrap();
                match width {
                    1 => {
                        a.movzx(eax, byte_ptr(rsi)).unwrap();
                        a.mov(byte_ptr(rdi), al).unwrap();
                    }
                    2 => {
                        a.movzx(eax, word_ptr(rsi)).unwrap();
                        a.mov(word_ptr(rdi), ax).unwrap();
                    }
                    4 => {
                        a.mov(eax, dword_ptr(rsi)).unwrap();
                        a.mov(dword_ptr(rdi), eax).unwrap();
                    }
                    8 => {
                        a.mov(rax, qword_ptr(rsi)).unwrap();
                        a.mov(qword_ptr(rdi), rax).unwrap();
                    }
                    _ => {
                        a.movups(xmm0, xmmword_ptr(rsi)).unwrap();
                        a.movups(xmmword_ptr(rdi), xmm0).unwrap();
                    }
                }
                a.add(rsi, width).unwrap();
                a.add(rdi, width).unwrap();
                a.sub(ecx, 1).unwrap();
                a.jnz(head).unwrap();
                a.ret().unwrap();
            });
            let mut sc = Scenario::simple("copy_strip_overlap", code, 4000)
                .with_data(DATA_BASE, RW, bytes.clone())
                .with_init(|s| s.regs[6] = DATA_BASE_2 - 279);
            assert_4way(&sc);
            sc.budget = (6 * (197 / width) + 5) as u64;
            assert_4way(&sc);
            sc.budget = 4000;
            assert_4way(&sc.with_data(DATA_BASE_2, RO, bytes.clone()));
        }
    }
}

#[test]
fn strip_loop_add_neg_swapped_cmp_neg_disp_and_faults() {
    // Negative-step `add rcx, -1; jnz` with negative displacement `[rsi - 8]`
    // and in-place read-modify-write on `[rdi]`.
    let code_neg_step = assemble(CODE_BASE, |a| {
        let mut top = a.create_label();
        a.set_label(&mut top).unwrap();
        a.add(rsi, 8).unwrap();
        a.movq(xmm0, qword_ptr(rsi - 8)).unwrap();
        a.movq(xmm1, qword_ptr(rdi)).unwrap();
        a.paddb(xmm0, xmm1).unwrap();
        a.movq(qword_ptr(rdi), xmm0).unwrap();
        a.add(rdi, 8).unwrap();
        a.add(rcx, -1).unwrap();
        a.jnz(top).unwrap();
        a.ret().unwrap();
    });
    const SRC_ADDR: u64 = DATA_BASE + 0x1_0000;
    const DST_ADDR: u64 = DATA_BASE + 0x2_0000;
    let src_bytes: Vec<u8> = (0..PAGE_SIZE * 2).map(|i| (i * 37 + 5) as u8).collect();
    let dst_bytes: Vec<u8> = (0..PAGE_SIZE * 2).map(|i| (i * 13 + 3) as u8).collect();
    let base_s = Scenario::simple("strip_add_neg", code_neg_step.clone(), 10_000)
        .with_data(SRC_ADDR, RW, src_bytes.clone())
        .with_data(DST_ADDR, RW, dst_bytes.clone());

    // Cross-page normal completion (starts near end of page 0, crosses into page 1).
    assert_4way(&base_s.clone().with_init(|s| {
        s.regs[1] = 16;
        s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 32;
        s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 40;
    }));
    // Overlapping src and dst in the same page.
    assert_4way(&base_s.clone().with_init(|s| {
        s.regs[1] = 15;
        s.regs[6] = SRC_ADDR;
        s.regs[7] = SRC_ADDR + 8;
    }));
    // Each partial first group must publish the last completed iteration's
    // flags and vector registers before a write faults on the next page.
    fn before_fault<const SAFE: u64>(s: &mut ScalarState) {
        s.regs[1] = 12;
        s.regs[6] = SRC_ADDR;
        s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 8 * SAFE;
    }
    for init in [
        before_fault::<1>,
        before_fault::<2>,
        before_fault::<3>,
        before_fault::<4>,
        before_fault::<5>,
        before_fault::<6>,
        before_fault::<7>,
        before_fault::<8>,
    ] {
        assert_4way(
            &Scenario::simple("strip_ro_fault", code_neg_step.clone(), 10_000)
                .with_data(SRC_ADDR, RW, src_bytes.clone())
                .with_data(DST_ADDR, RW, vec![3; PAGE_SIZE])
                .with_data(DST_ADDR + PAGE_SIZE as u64, RO, vec![4; PAGE_SIZE])
                .with_init(init),
        );
    }
    // Exact mid-strip budget cutoffs.
    for budget in 1..=65 {
        assert_4way(
            &Scenario::simple("strip_budget", code_neg_step.clone(), budget)
                .with_data(SRC_ADDR, RW, vec![7; PAGE_SIZE])
                .with_data(DST_ADDR, RW, vec![2; PAGE_SIZE])
                .with_init(|s| {
                    s.regs[1] = 10;
                    s.regs[6] = SRC_ADDR;
                    s.regs[7] = DST_ADDR;
                    s.rflags = 0xad7;
                }),
        );
    }

    // Swapped `cmp bound, iv; ja` with indexed addressing `[rsi + rcx*8]`.
    let code_swapped = assemble(CODE_BASE, |a| {
        let mut top = a.create_label();
        a.set_label(&mut top).unwrap();
        a.movq(xmm0, qword_ptr(rsi + rcx * 8)).unwrap();
        a.movq(qword_ptr(rdi + rcx * 8), xmm0).unwrap();
        a.add(rcx, 1).unwrap();
        a.cmp(r8, rcx).unwrap();
        a.ja(top).unwrap();
        a.ret().unwrap();
    });
    let init_fns: [fn(&mut ScalarState); 5] = [
        |s| {
            s.regs[1] = 0;
            s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
            s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 16;
            s.regs[8] = 1;
        },
        |s| {
            s.regs[1] = 0;
            s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
            s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 16;
            s.regs[8] = 2;
        },
        |s| {
            s.regs[1] = 0;
            s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
            s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 16;
            s.regs[8] = 3;
        },
        |s| {
            s.regs[1] = 0;
            s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
            s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 16;
            s.regs[8] = 7;
        },
        |s| {
            s.regs[1] = 0;
            s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
            s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 16;
            s.regs[8] = 16;
        },
    ];
    for init in init_fns {
        assert_4way(
            &Scenario::simple("strip_swapped_cmp", code_swapped.clone(), 2000)
                .with_data(SRC_ADDR, RW, src_bytes.clone())
                .with_data(DST_ADDR, RW, vec![0; PAGE_SIZE * 2])
                .with_init(init),
        );
    }
}

#[test]
fn strip_loop_side_exit_refunds_both_halves_and_first_iteration() {
    // Guarded SSE2 vector_region loop: exits early when a loaded byte equals 0x55.
    let code = assemble(CODE_BASE, |a| {
        let mut top = a.create_label();
        let mut done = a.create_label();
        a.set_label(&mut top).unwrap();
        a.movq(xmm0, qword_ptr(rsi)).unwrap();
        a.movd(eax, xmm0).unwrap();
        a.and(eax, 0xff).unwrap();
        a.cmp(eax, 0x55).unwrap();
        a.je(done).unwrap();
        a.paddb(xmm0, xmm1).unwrap();
        a.movq(qword_ptr(rdi), xmm0).unwrap();
        a.add(rsi, 8).unwrap();
        a.add(rdi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.set_label(&mut done).unwrap();
        a.ret().unwrap();
    });
    // Trigger the side exit at iteration 0 (half 0), 1 (half 1), 2 (pair 2 half 0),
    // 3 (pair 2 half 1), 4, and never (full loop completion).
    for sentinel_iter in [Some(0usize), Some(1), Some(2), Some(3), Some(4), None] {
        let mut src = vec![0x11u8; PAGE_SIZE];
        if let Some(k) = sentinel_iter {
            src[k * 8] = 0x55;
        }
        assert_4way(
            &Scenario::simple("strip_side_exit", code.clone(), 500)
                .with_data(DATA_BASE, RW, src)
                .with_data(DATA_BASE + 0x4000, RW, vec![0; PAGE_SIZE])
                .with_init(|s| {
                    s.regs[1] = 8;
                    s.regs[6] = DATA_BASE;
                    s.regs[7] = DATA_BASE + 0x4000;
                    s.xmm[1] = [1; 16];
                    s.rflags = 0xad7;
                }),
        );
    }
}

// spec: A64A-AMD64-1
#[test]
fn loop_zero_branches_use_live_counters_and_preserve_flags_on_exit() {
    for kind in 0..4 {
        let code = assemble(CODE_BASE, |a| {
            let mut head = a.create_label();
            let mut skip = a.create_label();
            a.set_label(&mut head).unwrap();
            a.cmp(edx, 0).unwrap();
            a.je(skip).unwrap();
            a.add(r8, 3).unwrap();
            a.set_label(&mut skip).unwrap();
            a.xor(edx, 1).unwrap();
            a.add(r9, -1).unwrap();
            match kind {
                0 => a.inc(ecx).unwrap(),
                1 => a.dec(rcx).unwrap(),
                2 => a.add(ecx, 2).unwrap(),
                _ => a.sub(rcx, 2).unwrap(),
            }
            a.jnz(head).unwrap();
            a.ret().unwrap();
        });
        let mut scene = Scenario::simple("zero_branch", code, 2000);
        scene.init_fn = match kind {
            0 => |s| s.regs[1] = u64::MAX - 129,
            1 => |s| s.regs[1] = 130,
            2 => |s| s.regs[1] = u64::MAX - 259,
            _ => |s| s.regs[1] = 260,
        };
        for budget in [7, 13, 415, 832, 2000] {
            scene.budget = budget;
            assert_4way(&scene);
        }
    }
}

// spec: EXEC-AMD64-72
#[test]
fn immediate_auxiliary_carry_covers_all_low_nibbles() {
    for sub in [false, true] {
        for rhs in -8..8i32 {
            let code = assemble(CODE_BASE, |a| {
                let mut exit = a.create_label();
                a.mov(rax, qword_ptr(rsi)).unwrap();
                if sub {
                    a.sub(rax, rhs).unwrap();
                } else {
                    a.add(eax, rhs).unwrap();
                }
                // Only AF from the arithmetic survives this TEST.
                a.test(edx, edx).unwrap();
                a.jmp(exit).unwrap();
                a.set_label(&mut exit).unwrap();
                a.ret().unwrap();
            });
            for lhs in 0..16 {
                // Seed the input via a guest load so both tiers see a
                // variable left operand and a constant right operand.
                let mut bytes = vec![0xff; PAGE_SIZE];
                bytes[0] = 0xf0 | lhs;
                let scene = Scenario::simple("immediate_af", code.clone(), 10)
                    .with_data(DATA_BASE, RW, bytes)
                    .with_init(|s| {
                        s.regs[6] = DATA_BASE;
                    });
                assert_4way(&scene);
            }
        }
    }
}

// spec: EXEC-AMD64-72
#[test]
fn logical_backedges_recover_auxiliary_carry_on_early_faults_and_budget_exits() {
    for wide in [false, true] {
        let code = assemble(CODE_BASE, |a| {
            let mut head = a.create_label();
            let mut skip = a.create_label();
            a.set_label(&mut head).unwrap();
            a.mov(eax, dword_ptr(rsi)).unwrap();
            a.test(eax, eax).unwrap();
            a.jz(skip).unwrap();
            a.add(r8, 1).unwrap();
            a.set_label(&mut skip).unwrap();
            a.add(rsi, 4).unwrap();
            if wide {
                a.sub(rcx, 1).unwrap();
                a.test(rcx, rcx).unwrap();
            } else {
                a.sub(ecx, 1).unwrap();
                a.test(ecx, ecx).unwrap();
            }
            a.jnz(head).unwrap();
            a.ret().unwrap();
        });
        // SUB sets AF on 16 -> 15 and clears it on 15 -> 14. TEST
        // preserves that bit in the reference engine. The two paths
        // have different instruction counts and join before the latch.
        let mut data = vec![0; PAGE_SIZE];
        data[PAGE_SIZE - 8] = 1;
        let scene = Scenario::simple("logical_backedge", code, 2000).with_data(RO_BASE, RO, data);
        fn fault_after<const N: u64>(s: &mut ScalarState) {
            s.regs[1] = 16;
            s.regs[6] = RO_BASE + PAGE_SIZE as u64 - 4 * N;
            s.rflags = 0xac7;
        }
        for init in [fault_after::<0>, fault_after::<1>, fault_after::<2>] {
            assert_4way(&scene.clone().with_init(init));
        }
        let mut guarded = scene.with_init(|s| {
            s.regs[1] = 145;
            s.regs[6] = DATA_BASE;
            s.rflags = 0xad7;
        });
        for budget in [7, 14, 15, 63 * 7, 64 * 7, 65 * 7, 66 * 7, 2000] {
            guarded.budget = budget;
            assert_4way(&guarded);
        }
    }
}

// spec: A64A-AMD64-1
#[test]
fn cfg_batch_preserves_dynamic_table_alignment_and_faults() {
    let code = assemble(CODE_BASE, |a| {
        let mut head = a.create_label();
        let mut skip = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, dword_ptr(rsi)).unwrap();
        a.test(eax, eax).unwrap();
        a.jz(skip).unwrap();
        a.movd(xmm0, dword_ptr(rdi)).unwrap();
        a.movaps(xmm1, xmmword_ptr(r8 + rax)).unwrap();
        a.pavgb(xmm0, xmm1).unwrap();
        a.movd(dword_ptr(rdi), xmm0).unwrap();
        a.set_label(&mut skip).unwrap();
        a.add(rsi, 4).unwrap();
        a.add(rdi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
        a.ret().unwrap();
    });
    // The second batch either completes, misaligns or indexes an
    // unmapped page. Include a table outside the contiguous window to
    // exercise resumable helper calls between prevalidated operations.
    const HIGH: u64 = 0x7000_0000_0000;
    for offset in [32u32, 17, PAGE_SIZE as u32] {
        let mut indices = vec![0; PAGE_SIZE];
        for (i, bytes) in indices
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .take(135)
            .enumerate()
        {
            let index = if i == 71 { offset } else { (i % 3) as u32 * 16 };
            bytes.copy_from_slice(&index.to_le_bytes());
        }
        let mut scene = Scenario::simple("cfg_table", code.clone(), 5000)
            .with_data(DATA_BASE, RW, indices)
            .with_init(|s| {
                s.regs[1] = 135;
                s.regs[6] = DATA_BASE;
                s.regs[7] = DATA_BASE_2;
                s.regs[8] = RO_BASE;
            });
        assert_4way(&scene);
        scene = scene
            .with_data(HIGH, RO, vec![0x55; PAGE_SIZE])
            .with_init(|s| {
                s.regs[1] = 135;
                s.regs[6] = DATA_BASE;
                s.regs[7] = DATA_BASE_2;
                s.regs[8] = HIGH;
            });
        assert_4way(&scene);
        scene.budget = 790;
        assert_4way(&scene);
    }
}

// spec: A64A-AMD64-1
#[test]
fn cfg_batch_bounds_unpacked_table_indices_without_speculative_faults() {
    let code = assemble(CODE_BASE, |a| {
        let mut head = a.create_label();
        let mut skip = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, dword_ptr(rsi)).unwrap();
        a.test(eax, eax).unwrap();
        a.jz(skip).unwrap();
        a.movd(xmm0, eax).unwrap();
        a.punpcklbw(xmm0, xmm7).unwrap();
        a.pextrw(eax, xmm0, 3).unwrap();
        a.pextrw(edx, xmm0, 2).unwrap();
        a.movsxd(rax, eax).unwrap();
        a.movsxd(rdx, edx).unwrap();
        a.sar(rax, 1).unwrap();
        a.sar(rdx, 1).unwrap();
        a.add(rax, rdx).unwrap();
        a.shl(rax, 3).unwrap();
        a.cmp(rax, 0).unwrap(); // Define AF and OF at both fault sites.
        a.movd(xmm1, dword_ptr(r8 + rax)).unwrap();
        a.movaps(xmm2, xmmword_ptr(r8 + rax + 32)).unwrap();
        a.pavgb(xmm1, xmm2).unwrap();
        a.movd(dword_ptr(rdi), xmm1).unwrap();
        a.set_label(&mut skip).unwrap();
        a.add(rsi, 4).unwrap();
        a.add(rdi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
        a.ret().unwrap();
    });
    fn init(s: &mut ScalarState) {
        s.regs[1] = 135;
        s.regs[6] = DATA_BASE;
        s.regs[7] = DATA_BASE_2;
        s.regs[8] = RO_BASE;
        s.xmm[7][8..].fill(0xff); // ZIP1 ignores the upper half.
    }
    for pair in [[255, 255], [0, 2], [0, 0]] {
        let mut indices = vec![0; PAGE_SIZE];
        for i in (0..135).step_by(3) {
            indices[4 * i..4 * i + 4].copy_from_slice(&[1, 0, 2, 2]);
        }
        indices[72 * 4 + 2..72 * 4 + 4].copy_from_slice(&pair);
        let scene = Scenario::simple("cfg_bounded_table", code.clone(), 5000)
            .with_data(DATA_BASE, RW, indices)
            .with_init(init);
        assert_4way(&scene);
        // Only the displaced read at the maximum index crosses the page.
        // A guard miss must also allow a run that never takes that path.
        let mut edge = scene.clone().with_init(|s| {
            init(s);
            s.regs[8] += 2048;
        });
        assert_4way(&edge);
        edge.budget = 21 * 36 + 15;
        assert_4way(&edge);
        assert_4way(&scene.with_init(|s| {
            init(s);
            s.xmm[7][3] = 4; // Index outside the proven range.
        }));
    }
}

#[test]
fn cfg_loop_multi_branch_alpha_skip_opaque_blend_faults_smc_and_budgets() {
    // 3-way per-pixel loop: alpha==0 skips, alpha==255 copies, else blends,
    // joining at a shared latch with `add rcx, -1; jnz head`.
    let make_loop = |use_dec: bool, nested: bool| {
        assemble(CODE_BASE, |a| {
            let mut head = a.create_label();
            let mut blend = a.create_label();
            let mut latch = a.create_label();
            let mut row = a.create_label();
            if nested {
                a.set_label(&mut row).unwrap();
                a.mov(ecx, 133).unwrap();
                a.mov(rsi, r8).unwrap();
                a.mov(rdi, r9).unwrap();
            }
            a.set_label(&mut head).unwrap();
            a.mov(eax, dword_ptr(rsi)).unwrap();
            a.mov(edx, eax).unwrap();
            a.shr(edx, 24).unwrap();
            a.test(edx, edx).unwrap();
            a.jz(latch).unwrap();
            a.cmp(edx, 255).unwrap();
            a.jne(blend).unwrap();
            a.mov(dword_ptr(rdi), eax).unwrap();
            a.jmp(latch).unwrap();
            a.set_label(&mut blend).unwrap();
            a.movd(xmm0, eax).unwrap();
            a.movd(xmm1, dword_ptr(rdi)).unwrap();
            a.pavgb(xmm0, xmm1).unwrap();
            a.movd(dword_ptr(rdi), xmm0).unwrap();
            a.set_label(&mut latch).unwrap();
            a.add(rsi, 4).unwrap();
            a.add(rdi, 4).unwrap();
            if use_dec {
                a.dec(ecx).unwrap();
            } else {
                a.add(rcx, -1).unwrap();
            }
            a.jnz(head).unwrap();
            if nested {
                a.dec(r10d).unwrap();
                a.jnz(row).unwrap();
            }
            a.ret().unwrap();
        })
    };

    let mut src = vec![0u8; PAGE_SIZE * 2];
    let mut dst = vec![0u8; PAGE_SIZE * 2];
    const ALPHAS: [u8; 16] = [
        0, 255, 128, 0, 64, 255, 1, 200, 0, 255, 17, 99, 0, 255, 42, 180,
    ];
    for (i, &alpha) in ALPHAS.iter().enumerate() {
        let off = PAGE_SIZE - 24 + i * 4;
        src[off..off + 4].copy_from_slice(&[(i * 11) as u8, (i * 23) as u8, (i * 31) as u8, alpha]);
        dst[off..off + 4].copy_from_slice(&[(i * 7 + 5) as u8, (i * 13) as u8, 200, 255]);
    }

    const SRC_ADDR: u64 = DATA_BASE + 0x1_0000;
    const DST_ADDR: u64 = DATA_BASE + 0x2_0000;
    for use_dec in [false, true] {
        let code = make_loop(use_dec, false);
        // Full cross-page completion exercising all three arms + joined latch.
        assert_4way(
            &Scenario::simple("cfg_loop_full", code.clone(), 10_000)
                .with_data(SRC_ADDR, RW, src.clone())
                .with_data(DST_ADDR, RW, dst.clone())
                .with_init(|s| {
                    s.regs[1] = ALPHAS.len() as u64;
                    s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
                    s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 24;
                    s.rflags = 0xad7;
                }),
        );
        // Read-only second page fault inside the opaque/blend arms.
        assert_4way(
            &Scenario::simple("cfg_loop_ro_fault", code.clone(), 10_000)
                .with_data(SRC_ADDR, RW, src.clone())
                .with_data(DST_ADDR, RW, dst[..PAGE_SIZE].to_vec())
                .with_data(DST_ADDR + PAGE_SIZE as u64, RO, dst[PAGE_SIZE..].to_vec())
                .with_init(|s| {
                    s.regs[1] = ALPHAS.len() as u64;
                    s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
                    s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 24;
                    s.rflags = 0xad7;
                }),
        );
        // Exact mid-loop budget cutoffs across every single instruction boundary.
        for budget in 1..=70 {
            assert_4way(
                &Scenario::simple("cfg_loop_budget", code.clone(), budget)
                    .with_data(SRC_ADDR, RW, src.clone())
                    .with_data(DST_ADDR, RW, dst.clone())
                    .with_init(|s| {
                        s.regs[1] = 8;
                        s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
                        s.regs[7] = DST_ADDR + PAGE_SIZE as u64 - 24;
                        s.rflags = 0xad7;
                    }),
            );
        }
    }

    // An adjacent outer loop must not hide the inner diamond. Recheck
    // access at both batch boundaries, even after skipped stores. A
    // speculative guard must not fault on an arm that never executes.
    let nested = make_loop(false, true);
    for (alpha, perms) in [(0, RO), (127, RO), (255, RW)] {
        let mut data = vec![alpha; PAGE_SIZE];
        for (i, pixel) in data.as_chunks_mut::<4>().0.iter_mut().take(72).enumerate() {
            pixel[3] = ALPHAS[i % ALPHAS.len()];
        }
        let mut scene = Scenario::simple("nested_pixel_rows", nested.clone(), 10_000)
            .with_data(SRC_ADDR, RW, data)
            .with_data(DST_ADDR, RW, vec![1; PAGE_SIZE])
            .with_data(DST_ADDR + PAGE_SIZE as u64, perms, vec![2; PAGE_SIZE])
            .with_init(|s| {
                s.regs[8] = SRC_ADDR;
                s.regs[9] = DST_ADDR + PAGE_SIZE as u64 - 72 * 4;
                s.regs[10] = 2;
            });
        assert_4way(&scene);
        for budget in [791, 792, 793, 1627, 2001] {
            scene.budget = budget;
            assert_4way(&scene);
        }
    }

    // SMC inside a secondary block of a CFG loop: writing into the watched
    // code page must trigger invalidation and match the interpreter.
    let smc_code = make_loop(false, false);
    let mut smc_s = Scenario::simple("cfg_loop_smc", smc_code, 200)
        .with_data(SRC_ADDR, RW, src)
        .with_init(|s| {
            s.regs[1] = 4;
            s.regs[6] = SRC_ADDR + PAGE_SIZE as u64 - 24;
            s.regs[7] = CODE_BASE + 0x100;
            s.rflags = 0xad7;
        });
    smc_s.code_perms = Permissions {
        read: true,
        write: true,
        execute: true,
    };
    assert_4way(&smc_s);
}

// spec: EXEC-AMD64-79
#[test]
fn ssse3_sse41_sse42_and_bitcount_forms() {
    let code = assemble(CODE_BASE, |a| {
        a.popcnt(r10d, ecx).unwrap();
        a.lzcnt(edx, r8d).unwrap();
        a.crc32(r9d, bl).unwrap();
        // Equal Ordered, empty A (EAX=0), short B (EDX=3) — before other XMM clobbers.
        a.pcmpestrm(xmm1, xmm2, 0x0cu32).unwrap();
        a.pmulhrsw(xmm11, xmm12).unwrap();
        a.pextrw(word_ptr(rdi), xmm13, 3u32).unwrap();
        a.roundss(xmm14, xmm15, 4u32).unwrap();
        a.pshufb(xmm3, xmm4).unwrap();
        a.palignr(xmm5, xmm6, 5u32).unwrap();
        a.pblendvb(xmm7, xmm8).unwrap();
        a.ptest(xmm9, xmm10).unwrap();
        a.pcmpeqq(xmm9, xmm10).unwrap();
        a.ret().unwrap();
    });
    let mut data = vec![0u8; PAGE_SIZE];
    data[0..4].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    assert_4way(
        &Scenario::simple("ssse3_sse4_bitcount", code, 1000)
            .with_data(DATA_BASE, RW, data)
            .with_init(|s| {
                // xmm0 is the PBLENDVB mask (used later).
                s.xmm[0] = [0x80, 0, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                s.xmm[1] = [0; 16]; // LengthA=0 string
                s.xmm[2] = [1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                s.xmm[3] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
                s.xmm[4] = [3, 0x80, 1, 0, 15, 14, 0x8f, 2, 4, 5, 6, 7, 8, 9, 10, 11];
                s.xmm[5] = [0x10; 16];
                s.xmm[6] = [0x20; 16];
                s.xmm[7] = [1; 16];
                s.xmm[8] = [9; 16];
                s.xmm[9] = [0xff; 16];
                s.xmm[10] = [0; 16];
                s.xmm[11] = [0; 16];
                s.xmm[12] = [0; 16];
                s.xmm[11][0..2].copy_from_slice(&(-32768i16).to_le_bytes());
                s.xmm[12][0..2].copy_from_slice(&(-32768i16).to_le_bytes());
                s.xmm[13][6..8].copy_from_slice(&0xbeefu16.to_le_bytes());
                s.xmm[14] = [0xaa; 16];
                s.xmm[15][..4].copy_from_slice(&1.5f32.to_le_bytes());
                s.regs[0] = 0; // EAX length for pcmpestrm
                s.regs[1] = 0x00f0;
                s.regs[2] = 3; // EDX length
                s.regs[8] = 0x0000_8000;
                s.regs[3] = 0x31;
                s.regs[9] = 0xffff_ffff;
                s.regs[7] = DATA_BASE;
                s.rflags = 0x8d5;
                s.mxcsr = 0x1f80;
            }),
    );
}

// spec: EXEC-AMD64-79
#[test]
fn memory_shifts_half_xmm_moves_and_variable_packed_shifts() {
    // 1. Memory-operand shifts (imm1, immN, imm0, CL, across widths, plus RO write fault).
    let mut mem_data = vec![0u8; PAGE_SIZE];
    mem_data[0..4].copy_from_slice(&0x8000_0005u32.to_le_bytes());
    mem_data[4..8].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    mem_data[8..16].copy_from_slice(&(-0x1234_5678_9abci64).to_le_bytes());
    mem_data[16..20].copy_from_slice(&0x8000_0001u32.to_le_bytes());
    mem_data[24..32].copy_from_slice(&0x8123_4567_89ab_cdefu64.to_le_bytes());
    mem_data[32..36].copy_from_slice(&0xdead_beefu32.to_le_bytes());
    mem_data[36..40].copy_from_slice(&0xf0f0_0f0fu32.to_le_bytes());
    mem_data[40..48].copy_from_slice(&(-1024i64).to_le_bytes());
    for cl_val in [0u64, 1, 4, 31, 64] {
        let wrapped = assemble(CODE_BASE, |a| {
            a.mov(rcx, cl_val).unwrap();
            a.shr(dword_ptr(rdi), 1u32).unwrap();
            a.shl(dword_ptr(rdi + 4), 3u32).unwrap();
            a.sar(qword_ptr(rdi + 8), 5u32).unwrap();
            a.ror(dword_ptr(rdi + 16), 1u32).unwrap();
            a.rol(qword_ptr(rdi + 24), 7u32).unwrap();
            a.shr(dword_ptr(rdi + 32), 0u32).unwrap();
            a.shr(dword_ptr(rdi + 36), cl).unwrap();
            a.sar(qword_ptr(rdi + 40), cl).unwrap();
            a.ret().unwrap();
        });
        let scene = Scenario::simple("mem_shifts", wrapped, 200)
            .with_data(DATA_BASE, RW, mem_data.clone())
            .with_init(|s| {
                s.regs[7] = DATA_BASE;
                s.rflags = 0x8d5;
            });
        assert_4way(&scene);
    }
    // Read-only memory fault must preserve prior RFLAGS precisely (including count==0).
    let ro_shift = assemble(CODE_BASE, |a| {
        a.shr(dword_ptr(rdi), 1u32).unwrap();
        a.ret().unwrap();
    });
    assert_4way(
        &Scenario::simple("mem_shift_ro_fault", ro_shift, 50)
            .with_data(RO_BASE, RO, mem_data.clone())
            .with_init(|s| {
                s.regs[7] = RO_BASE;
                s.rflags = 0x8d5;
            }),
    );

    // 2. MOVLPS / MOVLPD / MOVHPS / MOVHPD load & store preserving the untouched half.
    let half_code = assemble(CODE_BASE, |a| {
        a.movlps(xmm0, qword_ptr(rsi)).unwrap();
        a.movhps(xmm1, qword_ptr(rsi + 8)).unwrap();
        a.movlpd(xmm2, qword_ptr(rsi + 16)).unwrap();
        a.movhpd(xmm3, qword_ptr(rsi + 24)).unwrap();
        a.movlps(qword_ptr(rdi), xmm0).unwrap();
        a.movhps(qword_ptr(rdi + 8), xmm1).unwrap();
        a.movlpd(qword_ptr(rdi + 16), xmm2).unwrap();
        a.movhpd(qword_ptr(rdi + 24), xmm3).unwrap();
        a.movhps(qword_ptr(rdi + 32), xmm0).unwrap();
        a.movlps(qword_ptr(rdi + 40), xmm1).unwrap();
        a.ret().unwrap();
    });
    let mut src_data = vec![0u8; PAGE_SIZE];
    for (i, b) in src_data[..64].iter_mut().enumerate() {
        *b = (0x30 + i) as u8;
    }
    assert_4way(
        &Scenario::simple("half_xmm_moves", half_code, 200)
            .with_data(DATA_BASE, RW, src_data)
            .with_data(DATA_BASE_2, RW, vec![0xcc; PAGE_SIZE])
            .with_init(|s| {
                s.regs[6] = DATA_BASE;
                s.regs[7] = DATA_BASE_2;
                s.xmm[0] = [0xa0; 16];
                s.xmm[1] = [0xb1; 16];
                s.xmm[2] = [0xc2; 16];
                s.xmm[3] = [0xd3; 16];
            }),
    );

    // 3. Variable-count packed shifts (PSLLW/D/Q, PSRLW/D/Q, PSRAW/D) with xmm & m128 counts.
    let vshift_code = assemble(CODE_BASE, |a| {
        a.psllw(xmm0, xmm8).unwrap();
        a.pslld(xmm1, xmm8).unwrap();
        a.psllq(xmm2, xmm8).unwrap();
        a.psrlw(xmm3, xmm9).unwrap();
        a.psrld(xmm4, xmm9).unwrap();
        a.psrlq(xmm5, xmm9).unwrap();
        a.psraw(xmm6, xmm10).unwrap();
        a.psrad(xmm7, xmm10).unwrap();
        a.psrad(xmm11, xmmword_ptr(rsi)).unwrap();
        a.psrlq(xmm12, xmm12).unwrap();
        a.ret().unwrap();
    });
    let mut shift_mem = vec![0u8; PAGE_SIZE];
    shift_mem[0..8].copy_from_slice(&35u64.to_le_bytes()); // >= 32 -> sign fill
    assert_4way(
        &Scenario::simple("var_packed_shifts", vshift_code, 200)
            .with_data(DATA_BASE, RW, shift_mem)
            .with_init(|s| {
                s.regs[6] = DATA_BASE;
                for xmm in s.xmm.iter_mut().take(8) {
                    *xmm = [
                        0x12, 0x80, 0x34, 0xf1, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x01, 0x80,
                        0xff, 0x7f, 0x00, 0x81,
                    ];
                }
                s.xmm[8][..8].copy_from_slice(&5u64.to_le_bytes());
                s.xmm[9][..8].copy_from_slice(&17u64.to_le_bytes()); // >=16 zeroes words, shifts d/q
                s.xmm[10][..8].copy_from_slice(&13u64.to_le_bytes());
                s.xmm[11] = [
                    0x00, 0x00, 0x00, 0x80, 0xff, 0xff, 0xff, 0x7f, 0x01, 0x00, 0x00, 0x80, 0x00,
                    0x00, 0x00, 0x00,
                ];
                s.xmm[12][..8].copy_from_slice(&3u64.to_le_bytes());
                s.xmm[12][8..16].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());
            }),
    );

    // 4. Bidirectional span with sparse-TLB hit on page-straddling first access
    //    must invalidate the span slot instead of leaving SPAN_PTR uninitialized.
    let bidir_code = assemble(CODE_BASE, |a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, dword_ptr(rsi + 0x10)).unwrap();
        a.add(eax, dword_ptr(rsi + 0x04)).unwrap();
        a.mov(dword_ptr(rdi + 0x10), eax).unwrap();
        a.mov(dword_ptr(rdi + 0x04), eax).unwrap();
        a.add(rsi, 4).unwrap();
        a.add(rdi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
        a.ret().unwrap();
    });
    const HIGH_SRC: u64 = 0x7000_0000_0000;
    const HIGH_DST: u64 = 0x7000_0001_0000;
    let mut hi_src = vec![0u8; 2 * PAGE_SIZE];
    for (i, b) in hi_src.iter_mut().enumerate() {
        *b = (i.wrapping_mul(37)) as u8;
    }
    assert_4way(
        &Scenario::simple("bidir_span_sparse_tlb", bidir_code, 2000)
            .with_data(HIGH_SRC, RW, hi_src)
            .with_data(HIGH_DST, RW, vec![0x55; 2 * PAGE_SIZE])
            .with_init(|s| {
                s.regs[1] = 8;
                s.regs[6] = HIGH_SRC + PAGE_SIZE as u64 - 0x0c;
                s.regs[7] = HIGH_DST + PAGE_SIZE as u64 - 0x0c;
            }),
    );
}
