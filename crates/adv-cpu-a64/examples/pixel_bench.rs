//! Authored integer pixel loops, checked against scalar arithmetic.
//! Run on ARM64 with `cargo run -r -p adv-cpu-a64 --example pixel_bench`.
//! Inputs are deterministic 1280x720 images; output is median warm frame time.
use adv_cpu_a64::{CpuState, Executor, RunOutcome};
use iced_x86::code_asm::*;
use std::time::Instant;

const CODE: u32 = 0x10000;
const SRC: u32 = 0x100000;
const DST: u32 = 0x500000;
const PIXELS: usize = 1280 * 720;

const WARMUP: usize = 49;
const FRAMES: usize = WARMUP + 21;

fn code(kind: usize, wide: bool) -> Vec<u8> {
    let mut a = CodeAssembler::new(if wide { 64 } else { 32 }).unwrap();
    let mut done = a.create_label();
    let mut top = a.create_label();
    if kind < 2 {
        a.pxor(mm7, mm7).unwrap();
        a.mov(eax, 93).unwrap();
        a.movd(mm6, eax).unwrap();
        a.pshufw(mm6, mm6, 0).unwrap();
    } else if matches!(kind, 2 | 5 | 6) {
        a.pxor(xmm7, xmm7).unwrap();
        a.mov(eax, 93 * 0x10001).unwrap();
        a.movd(xmm6, eax).unwrap();
        a.pshufd(xmm6, xmm6, 0).unwrap();
    }
    a.set_label(&mut top).unwrap();
    match kind {
        0 | 1 => {
            a.movd(mm0, dword_ptr(esi)).unwrap();
            a.movd(mm1, dword_ptr(edi)).unwrap();
            if kind == 1 {
                a.movd(eax, mm0).unwrap();
                a.shr(eax, 24).unwrap();
                a.movd(mm6, eax).unwrap();
                a.pshufw(mm6, mm6, 0).unwrap();
            }
            a.punpcklbw(mm0, mm7).unwrap();
            a.punpcklbw(mm1, mm7).unwrap();
            a.psubw(mm0, mm1).unwrap();
            a.pmullw(mm0, mm6).unwrap();
            a.psllw(mm1, 8).unwrap();
            a.paddw(mm0, mm1).unwrap();
            a.psrlw(mm0, 8).unwrap();
            a.packuswb(mm0, mm7).unwrap();
            a.movd(dword_ptr(edi), mm0).unwrap();
            a.add(esi, 4).unwrap();
            a.add(edi, 4).unwrap();
        }
        2 | 5 | 6 => {
            let src = if wide { qword_ptr(rsi) } else { qword_ptr(esi) };
            let dst = if wide { qword_ptr(rdi) } else { qword_ptr(edi) };
            a.movq(xmm0, src).unwrap();
            a.movq(xmm1, dst).unwrap();
            a.punpcklbw(xmm0, xmm7).unwrap();
            a.punpcklbw(xmm1, xmm7).unwrap();
            a.psubw(xmm0, xmm1).unwrap();
            if kind == 5 {
                // Alternate paths without changing the pixel arithmetic.
                let mut join = a.create_label();
                a.test(ecx, 1).unwrap();
                a.jz(join).unwrap();
                a.nop().unwrap();
                a.set_label(&mut join).unwrap();
            }
            if kind == 6 {
                // Two forward exits surround SIMD arithmetic. Both are
                // cold for a positive pixel count.
                a.test(ecx, ecx).unwrap();
                a.jz(done).unwrap();
            }
            a.pmullw(xmm0, xmm6).unwrap();
            a.psllw(xmm1, 8).unwrap();
            a.paddw(xmm0, xmm1).unwrap();
            a.psrlw(xmm0, 8).unwrap();
            a.packuswb(xmm0, xmm7).unwrap();
            if kind == 6 {
                a.test(ecx, ecx).unwrap();
                a.js(done).unwrap();
            }
            a.movq(dst, xmm0).unwrap();
            if wide {
                a.add(rsi, 8).unwrap();
                a.add(rdi, 8).unwrap();
            } else {
                a.add(esi, 8).unwrap();
                a.add(edi, 8).unwrap();
            }
        }
        3 => {
            a.mov(eax, ebx).unwrap();
            a.shr(eax, 16).unwrap();
            a.movd(mm0, dword_ptr(esi + eax * 4)).unwrap();
            a.movd(dword_ptr(edi), mm0).unwrap();
            a.add(ebx, edx).unwrap();
            a.add(edi, 4).unwrap();
        }
        _ => {
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.pavgb(mm0, qword_ptr(esi + 4)).unwrap();
            a.movq(qword_ptr(edi), mm0).unwrap();
            a.add(esi, 8).unwrap();
            a.add(edi, 8).unwrap();
        }
    }
    a.dec(ecx).unwrap();
    a.jnz(top).unwrap();
    if kind == 6 {
        a.set_label(&mut done).unwrap();
        a.nop().unwrap();
    }
    if wide {
        a.ret().unwrap();
    } else if !matches!(kind, 2 | 5 | 6) {
        a.emms().unwrap();
    }
    a.assemble(u64::from(CODE)).unwrap()
}

fn main() {
    let src: Vec<u8> = (0..PIXELS * 4 + 4)
        .map(|n| (n * 73 + n / 11) as u8)
        .collect();
    let dst: Vec<u8> = (0..PIXELS * 4).map(|n| (n * 19 + n / 7) as u8).collect();
    for (kind, name) in [
        "mmx-constant",
        "mmx-alpha",
        "sse2-constant",
        "nearest",
        "linear-half",
        "sse2-branch",
        "sse2-exits",
    ]
    .into_iter()
    .enumerate()
    {
        let code = code(kind, false);
        let stop = CODE + code.len() as u32;
        let mut cpu = Executor::new(CODE, 0x900000).unwrap();
        cpu.protect(CODE, 0x900000, 3).unwrap();
        cpu.write(CODE, &code).unwrap();
        cpu.write(SRC, &src).unwrap();
        cpu.protect(CODE, 0x4000, 5).unwrap();
        let mut times = Vec::new();
        for frame in 0..FRAMES {
            cpu.write(DST, &dst).unwrap();
            cpu.state = CpuState {
                eip: CODE,
                regs: [
                    0,
                    (PIXELS / if matches!(kind, 2 | 4..=6) { 2 } else { 1 }) as u32,
                    0x8000,
                    0,
                    0,
                    0,
                    SRC,
                    DST,
                ],
                ..Default::default()
            };
            let start = Instant::now();
            assert_eq!(cpu.run(stop, 40_000_000).unwrap(), RunOutcome::ReachedStop);
            if frame >= WARMUP {
                times.push(start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        let actual = cpu.memory().read(DST, dst.len()).unwrap();
        for (n, &value) in actual.iter().enumerate() {
            let expected = match kind {
                0..=2 | 5 | 6 => {
                    let alpha = if kind == 1 {
                        u32::from(src[n / 4 * 4 + 3])
                    } else {
                        93
                    };
                    ((u32::from(src[n]) * alpha + u32::from(dst[n]) * (256 - alpha)) >> 8) as u8
                }
                3 => src[(n / 8 % 65536) * 4 + n % 4],
                _ => (u16::from(src[n]) + u16::from(src[n + 4])).div_ceil(2) as u8,
            };
            assert_eq!(value, expected, "{name}: byte {n}");
        }
        times.sort_by(f64::total_cmp);
        println!(
            "{name}: {:.3} ms/frame, {} code bytes, {} compilations",
            times[times.len() / 2],
            cpu.stats.native_code_bytes,
            cpu.stats.compilations
        );

        #[cfg(native)]
        if matches!(kind, 2 | 5 | 6) {
            bench_amd64(kind, name, &src, &dst, actual);
        }
    }
}

#[cfg(native)]
fn bench_amd64(kind: usize, name: &str, src: &[u8], dst: &[u8], reference: &[u8]) {
    use adv_cpu_a64::amd64::{GuestAddressSpace, Permissions, ScalarState};
    use adv_cpu_a64::amd64_jit::{Amd64BlockEngine, Amd64SliceOutcome};
    const STACK: u64 = 0x900000;
    let rw = Permissions {
        read: true,
        write: true,
        execute: false,
    };
    let mut memory = GuestAddressSpace::new_windowed(4096);
    memory.map_zeroed(CODE.into(), 0x900000, rw).unwrap();
    memory.write(CODE.into(), &code(kind, true)).unwrap();
    memory
        .protect(
            CODE.into(),
            0x4000,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
        )
        .unwrap();
    memory.write(SRC.into(), src).unwrap();
    let mut jit = Amd64BlockEngine::new()
        .unwrap()
        .with_detailed_counters(false);
    let mut times = Vec::new();
    for frame in 0..FRAMES {
        memory.write(DST.into(), dst).unwrap();
        let mut state = ScalarState::new(CODE.into());
        state.regs[1] = (PIXELS / 2) as u64;
        state.regs[4] = STACK;
        state.regs[6] = SRC.into();
        state.regs[7] = DST.into();
        let start = Instant::now();
        let outcome = jit
            .run_slice(
                &mut state,
                &mut memory,
                40_000_000,
                STACK,
                STACK - 0x8000,
                STACK + 0x1000,
                None,
            )
            .unwrap();
        let elapsed = start.elapsed();
        assert!(matches!(outcome, Amd64SliceOutcome::RootReturn { .. }));
        if frame >= WARMUP {
            times.push(elapsed.as_secs_f64() * 1000.0);
        }
    }
    let mut pixels = vec![0; dst.len()];
    memory.read(DST.into(), &mut pixels).unwrap();
    assert!(pixels == reference, "{name} AMD64 pixel mismatch");
    times.sort_by(f64::total_cmp);
    println!(
        "{name}-amd64: {:.3} ms/frame, {} optimized blocks, {} parallel blend iterations",
        times[times.len() / 2],
        jit.stats.optimized_blocks,
        jit.stats.parallel_blend_iterations
    );
}
