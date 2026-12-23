//! x87 arithmetic and compares on full 64-bit significands against the
//! interpreter.
use super::*;
use adv_cpu_core::X87Register;

/// An ordinary extended value near `other`, sometimes a zero, an exact
/// double, an equal magnitude or a far exponent, to reach every path.
fn operand(rng: &mut Rng, other: (u64, u16)) -> (u64, u16) {
    let sign = if rng.below(2) == 0 { 0 } else { 0x8000 };
    let exponent = (0x3fff + rng.below(81) as i32 - 40) as u16;
    let random = rng.next() | 1 << 63;
    match rng.below(12) {
        0 => (0, sign),
        1 => (random & !0x7ff, sign | exponent),
        2 => (other.0, other.1 ^ 0x8000),
        3 => (other.0, other.1),
        4 => (u64::MAX, sign | exponent),
        5 => (1 << 63, sign | exponent),
        6 => {
            let base = if other.0 == 0 {
                0x3fff
            } else {
                other.1 & 0x7fff
            };
            let far = rng.pick(&[1, 63, 64, 65, 66, 127, 128, 200]);
            (random, sign | (base - far))
        }
        7 if other.0 != 0 => (other.0 ^ (1 << rng.below(3)), other.1 ^ 0x8000),
        _ => (random, sign | exponent),
    }
}

// spec: A64F-FP-1 A64F-FP-2 A64F-FP-3
#[test]
fn x87_arithmetic_and_compares_take_full_significands_under_every_control() {
    let mut rng = Rng(0x5eed_87a1_7b3c_9d01);
    let controls = [
        0x037f, 0x077f, 0x0b7f, 0x0f7f, 0x027f, 0x0e7f, 0x007f, 0x047f, 0x1332, 0x035f,
    ];
    for case in 0..240 {
        let form = case % 23;
        let seed = rng.next() | 1 << 63;
        let a = operand(&mut rng, (seed, 0x3fff));
        let b = operand(&mut rng, a);
        let memory: [u8; 8] = match form {
            12..=16 => (f64::from_bits(rng.next() >> 2 | 0x3000_0000_0000_0000)
                * if rng.below(2) == 0 { 1.0 } else { -1.0 })
            .to_le_bytes(),
            17 | 18 => {
                let value = f32::from_bits(rng.next() as u32 >> 2 | 0x2000_0000);
                let mut bytes = [0; 8];
                bytes[..4].copy_from_slice(&value.to_le_bytes());
                bytes
            }
            _ => (rng.next() as i32 >> rng.below(31))
                .to_le_bytes()
                .repeat(2)
                .try_into()
                .unwrap(),
        };
        let mut program = fixture(|code| {
            code.add(eax, ecx).unwrap();
            match form {
                0 => code.fadd_2(st0, st1),
                1 => code.fsub_2(st0, st1),
                2 => code.fmul_2(st0, st1),
                3 => code.fdiv_2(st0, st1),
                4 => code.fsubr_2(st0, st1),
                5 => code.fdivr_2(st0, st1),
                6 => code.faddp(st1, st0),
                7 => code.fsubp(st1, st0),
                8 => code.fdivrp(st1, st0),
                9 => code.fmulp(st1, st0),
                10 => code.fadd_2(st1, st0),
                11 => code.fdiv_2(st1, st0),
                12 => code.fadd(qword_ptr(ebx)),
                13 => code.fsub(qword_ptr(ebx)),
                14 => code.fmul(qword_ptr(ebx)),
                15 => code.fdiv(qword_ptr(ebx)),
                16 => code.fdivr(qword_ptr(ebx)),
                17 => code.fsubr(dword_ptr(ebx)),
                18 => code.fmul(dword_ptr(ebx)),
                19 => code.fiadd(dword_ptr(ebx)),
                20 => code.fidiv(word_ptr(ebx)),
                21 => code.fucomp(st0, st1),
                _ => code.fcom_2(st0, st1),
            }
            .unwrap();
        });
        program.data[..8].copy_from_slice(&memory);
        program.state.x87.push(X87Register::from_parts(b.0, b.1));
        program.state.x87.push(X87Register::from_parts(a.0, a.1));
        if case % 3 == 0 {
            program.state.x87.status |= 0x220;
        }
        // A zero divisor raises an exception the interpreter owns.
        let divisor = match form {
            3 | 8 => b.0,
            5 | 11 | 16 => a.0,
            15 => u64::from(f64::from_le_bytes(memory) != 0.0),
            20 => u64::from(i16::from_le_bytes([memory[0], memory[1]]) != 0),
            _ => 1,
        };
        for control in controls {
            program.state.x87.set_control(control);
            for flagm in [false, true] {
                let config = (
                    Features {
                        flagm,
                        ..Features::default()
                    },
                    false,
                    Checks::Adaptive,
                );
                let mut native = executor(&program, config, false);
                let mut oracle = executor(&program, config, true);
                assert_eq!(
                    native.run(program.stop, 100).unwrap(),
                    oracle.run(program.stop, 100).unwrap()
                );
                same(&native, &oracle);
                if control & 0x20 != 0 && divisor != 0 {
                    assert_eq!(
                        native.native.as_ref().unwrap().diagnostics.interprets,
                        0,
                        "form={form}, case={case}, control={control:#x}, a={a:x?}, b={b:x?}"
                    );
                }
            }
        }
    }
}

// spec: A64F-FP-3
#[test]
fn memory_quotients_report_inexact_results_whose_residual_underflows() {
    // The residual of this quotient lies below the least subnormal: PE and
    // C1 must still see the inexact, upward rounding.
    let divisor = (1.0 + 3.0 * 2f64.powi(-28)) * 2f64.powi(-600);
    let dividend = 1.75 * f64::MIN_POSITIVE;
    let mut program = fixture(|a| {
        a.fld(qword_ptr(ebx)).unwrap();
        a.fdivr(qword_ptr(ebx + 8)).unwrap();
        a.fnstsw(ax).unwrap();
        a.fstp(qword_ptr(ebx + 16)).unwrap();
    });
    program.data[..8].copy_from_slice(&divisor.to_le_bytes());
    program.data[8..16].copy_from_slice(&dividend.to_le_bytes());
    for sticky in [0, 0x20] {
        program.state.x87.status = sticky;
        program.state.x87.set_control(0x027f);
        let config = (Features::default(), false, Checks::Adaptive);
        let mut native = executor(&program, config, false);
        let mut oracle = executor(&program, config, true);
        assert_eq!(
            native.run(program.stop, 100).unwrap(),
            oracle.run(program.stop, 100).unwrap()
        );
        same(&native, &oracle);
    }
}

// spec: A64F-FP-7
#[test]
fn fxrstor_replaces_the_pairs_an_x87_run_left_pending() {
    let mut program = fixture(|a| {
        a.fld1().unwrap();
        a.fld(qword_ptr(ebx)).unwrap();
        a.fmul_2(st0, st1).unwrap();
        a.fxrstor(ptr(ebx + 0x100)).unwrap();
        a.fstp(qword_ptr(ebx + 8)).unwrap();
    });
    program.data[..8].copy_from_slice(&1.5f64.to_le_bytes());
    // FCW, FSW with TOP 0, physical register 0 valid, MXCSR, and ST0 = 3.0.
    let area = &mut program.data[0x100..0x300];
    area[..2].copy_from_slice(&0x027fu16.to_le_bytes());
    area[4] = 1;
    area[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
    area[32..40].copy_from_slice(&(3u64 << 62).to_le_bytes());
    area[40..42].copy_from_slice(&0x4000u16.to_le_bytes());
    let config = (Features::default(), false, Checks::Adaptive);
    let mut native = executor(&program, config, false);
    let mut oracle = executor(&program, config, true);
    assert_eq!(
        native.run(program.stop, 100).unwrap(),
        oracle.run(program.stop, 100).unwrap()
    );
    same(&native, &oracle);
    assert_eq!(
        native.memory().read(DATA + 8, 8).unwrap(),
        3f64.to_le_bytes()
    );
}

// spec: A64-MEM-7
#[test]
fn checked_x87_accesses_complete_and_refuse_without_instruction_helpers() {
    let forms: [fn(&mut CodeAssembler); 16] = [
        |a| a.fld(dword_ptr(eax)).unwrap(),
        |a| a.fld(qword_ptr(eax)).unwrap(),
        |a| a.fild(word_ptr(eax)).unwrap(),
        |a| a.fild(dword_ptr(eax)).unwrap(),
        |a| a.fild(qword_ptr(eax)).unwrap(),
        |a| a.fstp(dword_ptr(eax)).unwrap(),
        |a| a.fst(qword_ptr(eax)).unwrap(),
        |a| a.fistp(dword_ptr(eax)).unwrap(),
        |a| a.fistp(qword_ptr(eax)).unwrap(),
        |a| a.fadd(qword_ptr(eax)).unwrap(),
        |a| a.fmul(dword_ptr(eax)).unwrap(),
        |a| a.fiadd(dword_ptr(eax)).unwrap(),
        |a| a.fcomp(qword_ptr(eax)).unwrap(),
        |a| a.fldcw(word_ptr(eax)).unwrap(),
        |a| a.fnstcw(word_ptr(eax)).unwrap(),
        |a| a.fnstsw(word_ptr(eax)).unwrap(),
    ];
    for (n, form) in forms.into_iter().enumerate() {
        for address in [DATA + 128, DATA + 4096 - 2, HOLE] {
            let mut program = fixture(|a| {
                // Lazy flags stay live across the access.
                a.add(edx, 17).unwrap();
                a.mov(eax, address).unwrap();
                form(a);
                a.adc(edx, 0).unwrap();
            });
            // Normals as binary32 and binary64, and a control word that
            // masks every exception.
            if address != HOLE {
                let at = (address - DATA) as usize;
                program.data[at..at + 8].copy_from_slice(&0x3ff0_0000_3f80_027fu64.to_le_bytes());
            }
            program
                .state
                .x87
                .push(X87Register::from_parts(3 << 62, 0x3fff));
            program
                .state
                .x87
                .push(X87Register::from_parts(1 << 63, 0x4000));
            for flagm in [false, true] {
                let config = (
                    Features {
                        flagm,
                        ..Features::default()
                    },
                    false,
                    Checks::Slow,
                );
                let mut native = executor(&program, config, false);
                let mut oracle = executor(&program, config, true);
                let outcome = native.run(program.stop, 100).unwrap();
                assert_eq!(outcome, oracle.run(program.stop, 100).unwrap(), "form {n}");
                same(&native, &oracle);
                let diagnostics = &native.native.as_ref().unwrap().diagnostics;
                assert!(diagnostics.accesses > 0, "form {n} uses access");
                assert_eq!(diagnostics.interprets, 0, "form {n} avoids interpret");
                assert_eq!(diagnostics.refused, u64::from(address == HOLE), "form {n}");
            }
        }
    }
}

// spec: A64-MEM-7 A64F-FP-7
#[test]
fn cached_x87_runs_span_checked_accesses_and_publish_on_refusal() {
    use crate::jit_map::{Part, enable_memory, units_of};
    enable_memory();
    // Refuse an integer load, an x87 arithmetic source, or an x87 store
    // after the run has changed values, tags, TOP and status.
    for fault in [None, Some(0), Some(1), Some(2)] {
        let integer = if fault == Some(0) { HOLE } else { DATA + 64 };
        let source = if fault == Some(1) { HOLE } else { DATA + 16 };
        let dest = if fault == Some(2) { HOLE } else { DATA + 32 };
        let mut program = fixture(|a| {
            a.add(edx, 17).unwrap();
            a.fld(qword_ptr(ebx)).unwrap();
            a.fld(qword_ptr(ebx + 8)).unwrap();
            a.fadd_2(st0, st2).unwrap();
            a.fmul(qword_ptr(ebx + 16)).unwrap();
            a.fstp(qword_ptr(ebx + 24)).unwrap();
            a.fld(st0).unwrap();
            a.add(ecx, dword_ptr(integer as i32)).unwrap();
            a.fadd(qword_ptr(source as i32)).unwrap();
            a.fstp(qword_ptr(dest as i32)).unwrap();
            a.fld(dword_ptr(ebx + 48)).unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fstp(dword_ptr(ebx + 52)).unwrap();
            a.fstp(qword_ptr(ebx + 56)).unwrap();
            a.adc(edx, 0).unwrap();
        });
        for (at, value) in [(0, 2.5f64), (8, 1.25), (16, 3.0)] {
            program.data[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        program.data[48..52].copy_from_slice(&1.5f32.to_le_bytes());
        program.data[64..68].copy_from_slice(&u32::MAX.to_le_bytes());
        program
            .state
            .x87
            .push(X87Register::from_parts(0xb000_0000_0000_0123, 0x3fff));
        program.state.x87.status |= 0x220;
        for checks in [Checks::All, Checks::Slow] {
            for flagm in [false, true] {
                let config = (
                    Features {
                        flagm,
                        ..Features::default()
                    },
                    false,
                    checks,
                );
                let mut native = executor(&program, config, false);
                let mut oracle = executor(&program, config, true);
                assert_eq!(
                    native.run(program.stop, 100).unwrap(),
                    oracle.run(program.stop, 100).unwrap(),
                    "{fault:?}, {checks:?}, flagm={flagm}"
                );
                same(&native, &oracle);
                let engine = native.native.as_ref().unwrap();
                assert_eq!(engine.diagnostics.interprets, 0, "avoids interpret");
                assert_eq!(engine.diagnostics.refused, u64::from(fault.is_some()));
                if checks == Checks::Slow {
                    assert!(engine.diagnostics.accesses > 0, "owner completes accesses");
                }
                let base = engine.unit_address(CODE).unwrap();
                let (_, marks) = units_of(CODE)
                    .into_iter()
                    .rfind(|&(unit, _)| unit == base)
                    .expect("the unit was recorded");
                assert_eq!(
                    marks.iter().filter(|m| m.part == Part::X87Entry).count(),
                    1,
                    "one cached run across checked accesses: {marks:?}"
                );
            }
        }
    }
}

// spec: A64F-FP-7
#[test]
fn cached_x87_runs_publish_at_inlined_returns() {
    use crate::jit_map::{Part, enable_memory, units_of};
    enable_memory();
    // A run through an inlined callee converting with SSE, as `_ftol2`
    // does; the SSE store may be refused, and the callee may change its
    // return address so that the inlined return misses.
    for variant in 0..3 {
        let store = if variant == 1 { HOLE } else { DATA + 48 };
        let mut program = fixture(|a| {
            let (mut f, mut done) = (a.create_label(), a.create_label());
            a.fld(qword_ptr(ebx)).unwrap();
            a.fld(qword_ptr(ebx + 8)).unwrap();
            a.call(f).unwrap();
            a.mov(dword_ptr(ebx + 40), eax).unwrap();
            a.push(ecx).unwrap();
            a.movsd_2(qword_ptr(store as i32), xmm1).unwrap();
            a.pop(edx).unwrap();
            a.faddp(st1, st0).unwrap();
            a.fstp(qword_ptr(ebx + 24)).unwrap();
            a.jmp(done).unwrap();
            a.set_label(&mut f).unwrap();
            a.push(ebp).unwrap();
            a.mov(ebp, esp).unwrap();
            a.sub(esp, 8).unwrap();
            a.and(esp, -8).unwrap();
            a.fld(st0).unwrap();
            a.fmul_2(st0, st2).unwrap();
            a.fstp(qword_ptr(esp)).unwrap();
            a.cvttsd2si(eax, qword_ptr(esp)).unwrap();
            if variant == 2 {
                // Return past the 3-byte store after the call.
                a.add(dword_ptr(ebp + 4), 3).unwrap();
            }
            a.leave().unwrap();
            a.ret().unwrap();
            a.set_label(&mut done).unwrap();
        });
        for (at, value) in [(0, 2.5f64), (8, 1.25)] {
            program.data[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        program.state.xmm[1][..8].copy_from_slice(&4.0f64.to_le_bytes());
        for checks in [Checks::All, Checks::Slow] {
            let config = (
                Features {
                    flagm: false,
                    ..Features::default()
                },
                false,
                checks,
            );
            let mut native = executor(&program, config, false);
            let mut oracle = executor(&program, config, true);
            assert_eq!(
                native.run(program.stop, 100).unwrap(),
                oracle.run(program.stop, 100).unwrap(),
                "{variant}, {checks:?}"
            );
            same(&native, &oracle);
            let engine = native.native.as_ref().unwrap();
            assert_eq!(engine.diagnostics.interprets, 0, "avoids interpret");
            let base = engine.unit_address(CODE).unwrap();
            let (_, marks) = units_of(CODE)
                .into_iter()
                .rfind(|&(unit, _)| unit == base)
                .expect("the unit was recorded");
            assert_eq!(
                marks.iter().filter(|m| m.part == Part::X87Entry).count(),
                1,
                "the callee and caller share the run: {marks:?}"
            );
        }
    }
}

// spec: A64F-FP-7
#[test]
fn parity_exits_from_long_runs_reach_their_publication() {
    use crate::jit_map::{enable_memory, units_of};
    enable_memory();
    // Precision 64 makes each operation long, so the exit that publishes
    // the run lies beyond tbz reach of the parity jcc.
    for (a, b) in [(1.5f64, 2.5f64), (2.5, 1.5)] {
        let mut program = fixture(|asm| {
            let (mut top, mut done) = (asm.create_label(), asm.create_label());
            asm.set_label(&mut top).unwrap();
            asm.fld(qword_ptr(ebx)).unwrap();
            asm.fld(qword_ptr(ebx + 8)).unwrap();
            asm.fcom_2(st0, st1).unwrap();
            asm.fnstsw(ax).unwrap();
            asm.test(ah, 5).unwrap();
            asm.jp(done).unwrap();
            for k in 0..20 {
                asm.fmul_2(st0, st1).unwrap();
                asm.fadd(qword_ptr(ebx + 16 + 8 * (k % 4))).unwrap();
                asm.fdiv_2(st0, st1).unwrap();
                asm.fsub(qword_ptr(ebx + 16)).unwrap();
            }
            asm.fstp(qword_ptr(ebx + 56)).unwrap();
            asm.dec(ecx).unwrap();
            asm.jnz(top).unwrap();
            asm.set_label(&mut done).unwrap();
        });
        for (at, value) in [(0, a), (8, b), (16, 0.75), (24, 1.25), (32, 3.0), (40, 0.5)] {
            program.data[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        program.state.regs[1] = 1;
        program.state.x87.control = 0x037f;
        let config = (
            Features {
                flagm: false,
                ..Features::default()
            },
            false,
            Checks::All,
        );
        let mut native = executor(&program, config, false);
        let mut oracle = executor(&program, config, true);
        assert_eq!(
            native.run(program.stop, 100).unwrap(),
            oracle.run(program.stop, 100).unwrap(),
            "{a} {b}"
        );
        same(&native, &oracle);
        let engine = native.native.as_ref().unwrap();
        let base = engine.unit_address(CODE).unwrap();
        let (_, marks) = units_of(CODE)
            .into_iter()
            .rfind(|&(unit, _)| unit == base)
            .expect("the unit was recorded");
        let end = marks.last().unwrap().offset;
        assert!(end > 1 << 15, "unit of {end} bytes is within tbz reach");
    }
}

fn pixel_loop(advance: bool, middle: bool) -> (Program, u32) {
    let (mut stop, mut latch) = (0, 0);
    let mut p = fixture(|a| {
        let (mut top, mut convert, mut floor, mut arm, mut join) = (
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
        );
        a.set_label(&mut top).unwrap();
        a.fld(qword_ptr(esi)).unwrap();
        a.fmul(qword_ptr(ebx + 8)).unwrap();
        a.fadd(qword_ptr(ebx + 16)).unwrap();
        a.fchs().unwrap();
        a.call(convert).unwrap();
        a.cdq().unwrap();
        a.idiv(ebp).unwrap();
        a.xor(edx, edx).unwrap();
        a.div(dword_ptr(ebx + 60)).unwrap();
        a.shl(eax, cl).unwrap();
        a.inc(dword_ptr(ebx + 64)).unwrap();
        a.call(floor).unwrap();
        if middle {
            a.cmp(dword_ptr(esi + 8), 0).unwrap();
            a.test(ecx, 1).unwrap();
            a.jz(arm).unwrap();
            a.fchs().unwrap();
            a.fchs().unwrap();
            a.set_label(&mut join).unwrap();
        }
        a.fnstcw(word_ptr(ebx + 40)).unwrap();
        a.fldcw(word_ptr(ebx + 42)).unwrap();
        a.fistp(qword_ptr(ebx + 48)).unwrap();
        a.fldcw(word_ptr(ebx + 40)).unwrap();
        a.mov(edi, ecx).unwrap();
        a.and(edi, 127).unwrap();
        a.mov(dword_ptr(ebx + edi * 4 + 0x800), eax).unwrap();
        if advance {
            a.add(esi, 8).unwrap();
        }
        a.dec(ecx).unwrap();
        latch = a.instructions().len();
        a.jne(top).unwrap();
        stop = a.instructions().len();
        a.nop().unwrap();

        a.set_label(&mut convert).unwrap();
        a.fstp(qword_ptr(ebx + 24)).unwrap();
        a.cvttsd2si(eax, qword_ptr(ebx + 24)).unwrap();
        a.ret().unwrap();

        a.set_label(&mut floor).unwrap();
        a.movsd_2(xmm0, qword_ptr(ebx + 24)).unwrap();
        a.addsd(xmm0, xmm1).unwrap();
        a.cvttsd2si(edi, xmm0).unwrap();
        a.cvtsi2sd(xmm0, edi).unwrap();
        a.movsd_2(qword_ptr(ebx + 32), xmm0).unwrap();
        a.fld(qword_ptr(ebx + 32)).unwrap();
        a.ret().unwrap();

        if middle {
            a.set_label(&mut arm).unwrap();
            a.fabs().unwrap();
            a.jmp(join).unwrap();
        }
    });
    let ip = |index| {
        iced_x86::Decoder::with_ip(32, &p.code, u64::from(CODE), 0)
            .into_iter()
            .nth(index)
            .unwrap()
            .ip32()
    };
    let latch = ip(latch);
    p.stop = ip(stop);
    p.state.regs[1] = 100;
    p.state.regs[5] = 3;
    p.state.regs[6] = DATA + 0x1000;
    p.state.x87.set_control(0x027f);
    p.state.x87.status |= 0x20;
    p.state.x87.regs[7] = X87Register::from_parts(0xf123_4567_89ab_cdef, 0x3ffe);
    p.state.x87.ip = 0x1234;
    p.state.x87.opcode = 0x555;
    p.state.xmm[1][..8].copy_from_slice(&0.25f64.to_le_bytes());
    p.state.mxcsr |= 0x20;
    for (at, value) in [(8, 0.5f64), (16, 3.0 * 2f64.powi(-54))] {
        p.data[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    p.data[42..44].copy_from_slice(&0x0e7fu16.to_le_bytes());
    p.data[60..64].copy_from_slice(&3u32.to_le_bytes());
    for (index, bytes) in p.data[0x1000..]
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .enumerate()
    {
        bytes.copy_from_slice(&(63.0 + index as f64 * 0.25).to_le_bytes());
    }
    (p, latch)
}

// spec: A64F-FP-7 A64-REG-5 A64-MEM-7 A64-CTL-7 A64-VER-1
#[test]
fn balanced_x87_loop_keeps_its_state_through_calls_sse_and_integer_forms() {
    use crate::jit_map::{Part, enable_memory, units_of};
    enable_memory();
    let (p, _) = pixel_loop(true, false);
    for config in pixel_loops::configs() {
        for budget in [19, 37, 1000, 5000] {
            let mut native = executor(&p, config, false);
            let mut oracle = executor(&p, config, true);
            let outcome = native.run(p.stop, budget).unwrap();
            assert_eq!(
                outcome,
                oracle
                    .run(p.stop, budget.saturating_add(native.fuel_debt))
                    .unwrap()
            );
            same(&native, &oracle);
        }
    }
    for (fault, checks) in [
        (None, Checks::Adaptive),
        (None, Checks::Slow),
        (Some(false), Checks::Adaptive),
        (Some(true), Checks::Slow),
    ] {
        let (mut p, latch) = pixel_loop(true, fault == Some(true));
        if let Some(middle) = fault {
            p.state.regs[6] = DATA + DATA_LEN as u32 - 8 * (36 + u32::from(middle));
        }
        let config = (
            Features {
                flagm: false,
                ..Features::default()
            },
            false,
            checks,
        );
        let mut native = executor(&p, config, false);
        let mut oracle = executor(&p, config, true);
        let outcome = native.run(p.stop, 5000).unwrap();
        assert_eq!(
            outcome,
            oracle.run(p.stop, 5000).unwrap(),
            "{fault:?} {checks:?}"
        );
        same(&native, &oracle);
        let engine = native.native.as_ref().unwrap();
        assert_eq!(engine.diagnostics.interprets, 0);
        if fault.is_none() {
            assert_eq!(outcome, RunOutcome::ReachedStop);
        } else {
            assert_eq!(native.state.regs[1], 64);
            if checks == Checks::Slow {
                assert_eq!(engine.diagnostics.refused, 1);
            } else {
                assert_eq!(engine.diagnostics.faults, 1);
            }
        }
        if checks == Checks::Slow {
            assert!(engine.diagnostics.accesses > 0);
        }
        let base = engine.unit_address(CODE).unwrap();
        let (_, marks) = units_of(CODE).into_iter().rfind(|m| m.0 == base).unwrap();
        let inline = &marks[..marks.iter().position(|m| m.part == Part::Cold).unwrap()];
        assert_eq!(
            inline.iter().filter(|m| m.part == Part::X87Entry).count(),
            1
        );
        assert!(!inline.iter().any(|m| m.part == Part::X87Publish));
        assert!(inline.iter().any(|m| m.eip == latch));
    }

    // The first SSE conversion is exact with MXCSR.PE clear, so its
    // cold continuation has to publish the stale slot left by FSTP.
    let (mut p, _) = pixel_loop(true, false);
    p.state.mxcsr &= !0x20;
    p.data[0x1000..0x1008].copy_from_slice(&64.0f64.to_le_bytes());
    let config = (
        Features {
            flagm: false,
            ..Features::default()
        },
        false,
        Checks::Adaptive,
    );
    let mut native = executor(&p, config, false);
    let mut oracle = executor(&p, config, true);
    assert_eq!(
        native.run(p.stop, 5000).unwrap(),
        oracle.run(p.stop, 5000).unwrap()
    );
    same(&native, &oracle);
}

// spec: A64F-FP-7 A64-CTL-7 A64-CTL-8
#[test]
fn balanced_x87_loop_publishes_at_the_deadline_slice_backedge() {
    use std::time::{Duration, Instant};

    let (mut p, _) = pixel_loop(false, false);
    let config = (
        Features {
            flagm: false,
            ..Features::default()
        },
        false,
        Checks::Adaptive,
    );
    let mut native = executor(&p, config, false);
    assert_eq!(native.run(p.stop, 5000).unwrap(), RunOutcome::ReachedStop);
    p.state.regs[1] = 100_000;
    native.state = p.state.clone();
    native.memory_mut().write(DATA, &p.data).unwrap();
    native.state.refresh_mmx();
    native.state.settle_flags();

    // Run one owner slice: its budget check stops at a taken backedge,
    // after which the owner observes the elapsed deadline.
    let engine = native.native.as_mut().unwrap();
    engine.deadline = Some(crate::native::deadline(
        Instant::now() + Duration::from_nanos(1),
    ));
    let run = engine
        .run(
            &mut native.state,
            &mut native.memory,
            p.stop,
            1 << 16,
            std::ptr::null_mut(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(run.exit, crate::runtime::Exit::Dispatch);
    assert!(engine.past());
    assert_eq!(native.state.eip, CODE);
    assert!(run.retired > 60_000);
    native.state.fuel = 0;
    native.state.refresh_mmx();
    let mut oracle = executor(&p, config, true);
    assert_eq!(
        oracle.run(p.stop, u64::from(run.retired)).unwrap(),
        RunOutcome::Budget
    );
    same(&native, &oracle);
}

// spec: A64F-FP-7
#[test]
fn unbalanced_x87_loop_ends_the_run_at_its_head() {
    use crate::jit_map::{Part, enable_memory, units_of};
    enable_memory();
    let mut p = fixture(|a| {
        let mut top = a.create_label();
        a.set_label(&mut top).unwrap();
        a.fld1().unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
    });
    p.state.regs[1] = 3;
    let config = (
        Features {
            flagm: false,
            ..Features::default()
        },
        false,
        Checks::Adaptive,
    );
    let mut native = executor(&p, config, false);
    let mut oracle = executor(&p, config, true);
    assert_eq!(
        native.run(p.stop, 100).unwrap(),
        oracle.run(p.stop, 100).unwrap()
    );
    same(&native, &oracle);
    let base = native.native.as_ref().unwrap().unit_address(CODE).unwrap();
    let (_, marks) = units_of(CODE).into_iter().rfind(|m| m.0 == base).unwrap();
    assert!(
        marks
            .iter()
            .take_while(|m| m.part != Part::Cold)
            .any(|m| m.part == Part::X87Publish)
    );
}

// spec: A64F-FP-3 A64F-FP-7
#[test]
fn x87_pe_specialization_checks_entry_and_keeps_observed_c1() {
    let config = (
        Features {
            flagm: false,
            ..Features::default()
        },
        false,
        Checks::Adaptive,
    );
    for translate_with_pe in [false, true] {
        let (mut p, _) = pixel_loop(true, false);
        let mut native = executor(&p, config, false);
        if translate_with_pe {
            assert_eq!(native.run(p.stop, 5000).unwrap(), RunOutcome::ReachedStop);
            native.memory_mut().write(DATA, &p.data).unwrap();
        }
        p.state.x87.status &= !0x20;
        native.state = p.state.clone();
        let mut oracle = executor(&p, config, true);
        assert_eq!(
            native.run(p.stop, 5000).unwrap(),
            oracle.run(p.stop, 5000).unwrap()
        );
        same(&native, &oracle);
        assert_ne!(native.state.x87.status & 0x20, 0);
        let engine = native.native.as_ref().unwrap();
        assert_eq!(engine.diagnostics.interprets, 0);
        assert_eq!(
            engine.tier1_versions(CODE),
            1 + usize::from(translate_with_pe)
        );
    }

    let mut p = fixture(|a| {
        let mut top = a.create_label();
        a.fld(qword_ptr(ebx + 8)).unwrap();
        a.fistp(qword_ptr(ebx + 16)).unwrap();
        a.fld1().unwrap();
        a.set_label(&mut top).unwrap();
        a.fadd(qword_ptr(ebx)).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.fnstsw(ax).unwrap();
    });
    p.state.regs[1] = 100;
    p.state.x87.status |= 0x20;
    p.data[..8].copy_from_slice(&(3.0 * 2f64.powi(-54)).to_le_bytes());
    p.data[8..16].copy_from_slice(&3.5f64.to_le_bytes());
    let mut native = executor(&p, config, false);
    let mut oracle = executor(&p, config, true);
    assert_eq!(
        native.run(p.stop, 500).unwrap(),
        oracle.run(p.stop, 500).unwrap()
    );
    same(&native, &oracle);
    assert_eq!(native.state.regs[0] & 0x220, 0x220);
}

// spec: A64F-FP-7 A64-REG-5 A64-TR-5
#[test]
fn x87_run_break_sse_back_jumps_agree_with_merge_guards() {
    let mut p = fixture(|a| {
        let (mut outer, mut wrapper, mut body, mut merge, mut special, mut scaling, mut done) = (
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
        );
        a.set_label(&mut outer).unwrap();
        a.fnstcw(word_ptr(ebx + 144)).unwrap();
        a.fld(qword_ptr(esi)).unwrap();
        a.fld1().unwrap();
        a.call(wrapper).unwrap();
        // Keep the enclosing loop from becoming one complete resident run.
        a.frndint().unwrap();
        a.fstp(qword_ptr(ebx + 128)).unwrap();
        a.add(esi, 8).unwrap();
        a.dec(edi).unwrap();
        a.jnz(outer).unwrap();
        a.jmp(done).unwrap();

        a.set_label(&mut wrapper).unwrap();
        a.push(ebp).unwrap();
        a.mov(ebp, esp).unwrap();
        a.sub(esp, 16).unwrap();
        a.and(esp, -16).unwrap();
        a.fxch(st0, st1).unwrap();
        a.fstp(qword_ptr(esp)).unwrap();
        a.fstp(qword_ptr(esp + 8)).unwrap();
        a.call(body).unwrap();
        a.leave().unwrap();
        a.ret().unwrap();

        a.set_label(&mut body).unwrap();
        a.movlpd(xmm0, qword_ptr(esp + 4)).unwrap();
        a.andpd(xmm0, xmmword_ptr(ebx + 64)).unwrap();
        a.orpd(xmm0, xmmword_ptr(ebx + 80)).unwrap();
        a.psrlq(xmm0, 52).unwrap();
        a.pextrw(eax, xmm0, 0).unwrap();
        a.and(eax, 3).unwrap();
        a.movlpd(xmm7, qword_ptr(esp + 12)).unwrap();
        a.mulsd(xmm7, qword_ptr(ebx + eax * 4 + 96)).unwrap();
        a.movapd(xmm6, xmmword_ptr(ebx + 112)).unwrap();
        a.movlpd(xmm0, qword_ptr(esp + 4)).unwrap();
        a.sub(esp, 16).unwrap();
        a.cmp(eax, 1).unwrap();
        a.jae(special).unwrap();
        a.mov(ecx, 0).unwrap();
        a.mov(edx, 1).unwrap();
        a.set_label(&mut merge).unwrap();
        a.movd(xmm1, edx).unwrap();
        a.psubq(xmm0, xmm1).unwrap();
        a.addsd(xmm0, xmm7).unwrap();
        a.mulsd(xmm0, xmm6).unwrap();
        a.movlpd(qword_ptr(esp + 20), xmm0).unwrap();
        a.fld(qword_ptr(esp + 20)).unwrap();
        a.add(esp, 16).unwrap();
        a.ret().unwrap();

        a.set_label(&mut special).unwrap();
        a.cmp(eax, 2).unwrap();
        a.jae(scaling).unwrap();
        a.mov(edx, 2).unwrap();
        a.addsd(xmm0, xmm6).unwrap();
        a.inc(dword_ptr(ebx + 136)).unwrap();
        a.jmp(merge).unwrap();
        a.set_label(&mut scaling).unwrap();
        a.mov(edx, 3).unwrap();
        a.mulsd(xmm0, xmm6).unwrap();
        a.inc(dword_ptr(ebx + 140)).unwrap();
        a.jmp(merge).unwrap();
        a.set_label(&mut done).unwrap();
    });
    for (index, value) in [2.0f64, 4.0, 8.0, 2.0, 4.0, 8.0].into_iter().enumerate() {
        p.data[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
    }
    p.data[64..80].fill(0xff);
    p.data[96..112].copy_from_slice(&1.0f64.to_le_bytes().repeat(2));
    p.data[112..128].copy_from_slice(&0.5f64.to_le_bytes().repeat(2));
    p.state.regs[7] = 6;
    p.state.x87.set_control(0x027f);
    for checks in [Checks::Adaptive, Checks::Slow] {
        let config = (
            Features {
                flagm: false,
                ..Features::default()
            },
            false,
            checks,
        );
        let mut native = executor(&p, config, false);
        let mut oracle = executor(&p, config, true);
        assert_eq!(native.run(p.stop, 10000).unwrap(), RunOutcome::ReachedStop);
        assert_eq!(oracle.run(p.stop, 10000).unwrap(), RunOutcome::ReachedStop);
        same(&native, &oracle);
        assert_eq!(
            native.memory().read(DATA + 136, 4).unwrap(),
            &2u32.to_le_bytes()
        );
        assert_eq!(
            native.memory().read(DATA + 140, 4).unwrap(),
            &2u32.to_le_bytes()
        );
        assert!(native.stats.native_entries > 0);
    }
}

/// An authored loop nest with stack arguments, control checks and two arrivals
/// at the inner body. The head discards the preceding iteration's temporaries.
fn run_break_nest() -> (Program, u32) {
    let (mut stop, mut latch) = (0, 0);
    let mut p = fixture(|a| {
        let (
            mut outer,
            mut head,
            mut middle,
            mut pixels,
            mut floor,
            mut ftol,
            mut fallback,
            mut done,
        ) = (
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
        );
        a.set_label(&mut outer).unwrap();
        a.fld(qword_ptr(ebx)).unwrap();
        a.fld(st0).unwrap();
        a.mov(ecx, 8).unwrap();
        a.jmp(middle).unwrap();
        a.set_label(&mut head).unwrap();
        a.mov(edi, dword_ptr(ebx + 64)).unwrap();
        a.fstp(st2).unwrap();
        a.fstp(st2).unwrap();
        a.set_label(&mut middle).unwrap();
        for _ in 0..2 {
            a.fld(st0).unwrap();
            a.sub(esp, 8).unwrap();
            a.fstp(qword_ptr(esp)).unwrap();
            a.call(floor).unwrap();
            a.add(esp, 8).unwrap();
        }
        a.fld(st0).unwrap();
        a.call(ftol).unwrap();
        // Reserve enough scratch for the chop sequence, including its ESP move.
        a.sub(esp, 80).unwrap();
        a.fnstcw(word_ptr(esp + 0x2c)).unwrap();
        a.add(esp, 8).unwrap();
        a.movzx(eax, word_ptr(esp + 0x24)).unwrap();
        a.or(eax, 0xc00).unwrap();
        a.mov(dword_ptr(esp + 0x30), eax).unwrap();
        a.fldcw(word_ptr(esp + 0x30)).unwrap();
        a.fld(st0).unwrap();
        a.fistp(qword_ptr(esp + 0x38)).unwrap();
        a.fldcw(word_ptr(esp + 0x24)).unwrap();
        a.add(esp, 72).unwrap();
        a.mov(edi, 3).unwrap();
        a.set_label(&mut pixels).unwrap();
        a.add(eax, dword_ptr(esi)).unwrap();
        a.add(esi, 4).unwrap();
        a.dec(edi).unwrap();
        a.jnz(pixels).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
        a.fstp(st2).unwrap();
        a.fstp(st2).unwrap();
        a.fstp(qword_ptr(ebx + 24)).unwrap();
        a.fstp(qword_ptr(ebx + 32)).unwrap();
        a.dec(edx).unwrap();
        latch = a.instructions().len();
        a.jnz(outer).unwrap();
        stop = a.instructions().len();
        a.set_label(&mut done).unwrap();
        a.nop().unwrap();

        a.set_label(&mut floor).unwrap();
        a.sub(esp, 8).unwrap();
        a.stmxcsr(dword_ptr(esp + 4)).unwrap();
        a.mov(eax, dword_ptr(esp + 4)).unwrap();
        a.and(eax, 0x6000).unwrap();
        a.cmp(eax, 0).unwrap();
        a.jne(fallback).unwrap();
        a.fnstcw(word_ptr(esp)).unwrap();
        a.mov(ax, word_ptr(esp)).unwrap();
        a.and(ax, 0x7f).unwrap();
        a.cmp(ax, 0x7f).unwrap();
        a.lea(esp, ptr(esp + 8)).unwrap();
        a.jne(fallback).unwrap();
        a.movq(xmm0, qword_ptr(esp + 4)).unwrap();
        a.cvttsd2si(eax, xmm0).unwrap();
        a.cvtsi2sd(xmm1, eax).unwrap();
        a.movq(qword_ptr(esp + 4), xmm1).unwrap();
        a.fld(qword_ptr(esp + 4)).unwrap();
        a.ret().unwrap();

        a.set_label(&mut ftol).unwrap();
        a.cmp(dword_ptr(ebx + 68), 0).unwrap();
        a.jne(fallback).unwrap();
        a.push(ebp).unwrap();
        a.mov(ebp, esp).unwrap();
        a.sub(esp, 8).unwrap();
        a.and(esp, -8).unwrap();
        a.fstp(qword_ptr(esp)).unwrap();
        a.cvttsd2si(eax, qword_ptr(esp)).unwrap();
        a.leave().unwrap();
        a.ret().unwrap();

        // This fallback leaves the helper and stops outside the nest trace.
        a.set_label(&mut fallback).unwrap();
        a.frndint().unwrap();
        a.jmp(done).unwrap();
    });
    let ip = |n| {
        iced_x86::Decoder::with_ip(32, &p.code, u64::from(CODE), 0)
            .into_iter()
            .nth(n)
            .unwrap()
            .ip32()
    };
    let latch = ip(latch);
    p.stop = ip(stop);
    p.state.regs[2] = 3;
    p.state.regs[6] = DATA + 0x1000;
    p.state.x87.set_control(0x027f);
    p.state.x87.status |= 0x20;
    p.state.mxcsr |= 0x20;
    p.data[..8].copy_from_slice(&12.75f64.to_le_bytes());
    (p, latch)
}

// spec: A64F-FP-7 A64-REG-5 A64-MEM-7
#[test]
fn x87_run_break_nest_keeps_the_steady_path_resident() {
    use crate::jit_map::{Part, enable_memory, units_of};
    enable_memory();
    let (p, _) = run_break_nest();
    let config = (
        Features {
            flagm: false,
            ..Features::default()
        },
        false,
        Checks::Adaptive,
    );
    let mut native = executor(&p, config, false);
    let mut oracle = executor(&p, config, true);
    assert_eq!(
        native.run(p.stop, 10000).unwrap(),
        oracle.run(p.stop, 10000).unwrap()
    );
    same(&native, &oracle);
    let engine = native.native.as_ref().unwrap();
    let base = engine.unit_address(CODE).unwrap();
    let (_, marks) = units_of(CODE).into_iter().rfind(|m| m.0 == base).unwrap();
    let inline = &marks[..marks.iter().position(|m| m.part == Part::Cold).unwrap()];
    assert_eq!(native.stats.compilations, 1);
    assert_eq!(engine.diagnostics.interprets, 0);
    assert_eq!(
        inline.iter().filter(|m| m.part == Part::X87Entry).count(),
        1
    );
    assert!(!inline.iter().any(|m| m.part == Part::X87Publish));
    // c3cf26e7, this fixture and configuration: one unit, 78,864 bytes total.
    assert!(native.stats.native_code_bytes < 78_864);
    eprintln!(
        "nest and session code bytes: 78864 -> {}",
        native.stats.native_code_bytes
    );
}

// spec: A64F-FP-7 A64-REG-5 A64-MEM-7 A64-CTL-7
#[test]
fn x87_run_break_nest_preserves_middle_iteration_exits() {
    for (fault, checks) in [
        (false, Checks::Slow),
        (true, Checks::Slow),
        (true, Checks::Adaptive),
    ] {
        let (mut p, _) = run_break_nest();
        if fault {
            // Nine successful pixel loads, then a refusal/fault in iteration four.
            p.state.regs[6] = DATA + DATA_LEN as u32 - 36;
        }
        for flagm in [false, true] {
            let config = (
                Features {
                    flagm,
                    ..Features::default()
                },
                false,
                checks,
            );
            for budget in [31, 117, 10000] {
                let mut native = executor(&p, config, false);
                let mut oracle = executor(&p, config, true);
                let outcome = native.run(p.stop, budget).unwrap();
                assert_eq!(
                    outcome,
                    oracle
                        .run(p.stop, budget.saturating_add(native.fuel_debt))
                        .unwrap()
                );
                same(&native, &oracle);
                if budget == 10000 {
                    let diagnostics = &native.native.as_ref().unwrap().diagnostics;
                    assert_eq!(diagnostics.interprets, 0);
                    if checks == Checks::Slow {
                        assert!(diagnostics.accesses > 0);
                        assert_eq!(diagnostics.refused, u64::from(fault));
                    } else {
                        assert_eq!(diagnostics.faults, 1);
                    }
                    if fault {
                        assert_eq!(native.state.regs[1], 5);
                    } else {
                        assert_eq!(outcome, RunOutcome::ReachedStop);
                    }
                }
            }
        }
    }
}

// spec: A64F-FP-7 A64-CTL-7 A64-CTL-8
#[test]
fn x87_run_break_nest_publishes_at_the_deadline_backedge() {
    use std::time::{Duration, Instant};
    let (mut p, _) = run_break_nest();
    // Reusing the same pixel span avoids leaving data during the long slice.
    let add = iced_x86::Decoder::with_ip(32, &p.code, u64::from(CODE), 0)
        .into_iter()
        .find(|i| {
            i.mnemonic() == iced_x86::Mnemonic::Add && i.op0_register() == iced_x86::Register::ESI
        })
        .unwrap();
    let mut replacement = CodeAssembler::new(32).unwrap();
    replacement.add(esi, 0).unwrap();
    let bytes = replacement.assemble(add.ip()).unwrap();
    assert_eq!(bytes.len(), add.len());
    p.code[(add.ip32() - CODE) as usize..(add.next_ip32() - CODE) as usize].copy_from_slice(&bytes);
    let config = (
        Features {
            flagm: false,
            ..Features::default()
        },
        false,
        Checks::Adaptive,
    );
    let mut native = executor(&p, config, false);
    assert_eq!(native.run(p.stop, 10000).unwrap(), RunOutcome::ReachedStop);
    p.state.regs[2] = 100_000;
    native.state = p.state.clone();
    native.memory_mut().write(DATA, &p.data).unwrap();
    native.state.refresh_mmx();
    native.state.settle_flags();
    let engine = native.native.as_mut().unwrap();
    engine.deadline = Some(crate::native::deadline(
        Instant::now() + Duration::from_nanos(1),
    ));
    let run = engine
        .run(
            &mut native.state,
            &mut native.memory,
            p.stop,
            1 << 16,
            std::ptr::null_mut(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(run.exit, crate::runtime::Exit::Dispatch);
    assert!(engine.past());
    assert!(run.retired > 60_000);
    native.state.fuel = 0;
    native.state.refresh_mmx();
    let mut oracle = executor(&p, config, true);
    assert_eq!(
        oracle.run(p.stop, u64::from(run.retired)).unwrap(),
        RunOutcome::Budget
    );
    same(&native, &oracle);
}

// spec: A64F-FP-7 A64-REG-5
#[test]
fn x87_run_break_nest_publishes_only_when_the_fallback_is_taken() {
    let (mut p, _) = run_break_nest();
    // The control check takes the fallback once, executes FRNDINT, then leaves.
    p.state.x87.set_control(0x023f);
    for checks in [Checks::Adaptive, Checks::Slow] {
        let config = (
            Features {
                flagm: false,
                ..Features::default()
            },
            false,
            checks,
        );
        let mut native = executor(&p, config, false);
        let mut oracle = executor(&p, config, true);
        assert_eq!(native.run(p.stop, 10000).unwrap(), RunOutcome::ReachedStop);
        assert_eq!(oracle.run(p.stop, 10000).unwrap(), RunOutcome::ReachedStop);
        same(&native, &oracle);
    }
}

// spec: A64F-FP-7 A64-REG-5
#[test]
fn x87_run_break_return_and_control_exit_keep_the_integer_tail() {
    use crate::jit_map::{Part, enable_memory, units_of};
    enable_memory();
    for checks in [Checks::Adaptive, Checks::Slow] {
        let mut p = fixture(|a| {
            let (mut helper, mut done) = (a.create_label(), a.create_label());
            a.fld1().unwrap();
            a.sub(esp, 8).unwrap();
            a.fstp(qword_ptr(esp)).unwrap();
            a.call(helper).unwrap();
            a.add(esp, 8).unwrap();
            a.jmp(done).unwrap();
            a.set_label(&mut helper).unwrap();
            a.movq(xmm0, qword_ptr(esp + 4)).unwrap();
            a.movq(qword_ptr(esp + 4), xmm0).unwrap();
            a.fld(qword_ptr(esp + 4)).unwrap();
            a.fnstcw(word_ptr(esp - 4)).unwrap();
            a.mov(ax, word_ptr(esp - 4)).unwrap();
            a.cmp(ax, 0x27f).unwrap();
            a.jne(done).unwrap();
            a.ret().unwrap();
            a.set_label(&mut done).unwrap();
        });
        p.state.x87.set_control(0x027f);
        let config = (
            Features {
                flagm: false,
                ..Features::default()
            },
            false,
            checks,
        );
        let mut native = executor(&p, config, false);
        let mut oracle = executor(&p, config, true);
        assert_eq!(
            native.run(p.stop, 100).unwrap(),
            oracle.run(p.stop, 100).unwrap()
        );
        same(&native, &oracle);
        let base = native.native.as_ref().unwrap().unit_address(CODE).unwrap();
        let (_, marks) = units_of(CODE).into_iter().rfind(|m| m.0 == base).unwrap();
        let inline = marks.iter().take_while(|m| m.part != Part::Cold);
        assert_eq!(
            inline.clone().filter(|m| m.part == Part::X87Entry).count(),
            1
        );
        assert!(
            !inline.clone().any(|m| m.part == Part::X87Publish),
            "{marks:?}"
        );
    }
}

// spec: A64F-FP-7 A64F-FP-3 A64-REG-5
#[test]
fn x87_outside_helper_arrivals_enter_the_merge_cold() {
    use crate::jit_map::{Part, enable_memory, units_of};
    enable_memory();
    let (mut stop_index, mut rare_index) = (0, 0);
    let mut p = fixture(|a| {
        let (mut outer, mut top, mut helper, mut rare, mut done, mut middle) = (
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
        );
        a.set_label(&mut outer).unwrap();
        // The inner head is appended after the returning fallback in trace order.
        a.jmp(middle).unwrap();
        a.set_label(&mut top).unwrap();
        a.fld1().unwrap();
        a.fstp(st0).unwrap();
        a.set_label(&mut middle).unwrap();
        a.fld(qword_ptr(ebx)).unwrap();
        a.fcom_2(st0, st6).unwrap();
        a.call(helper).unwrap();
        a.fadd_2(st0, st0).unwrap();
        a.fstp(qword_ptr(ebx + 16)).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.mov(ecx, 4).unwrap();
        a.dec(edx).unwrap();
        a.jnz(outer).unwrap();
        a.jmp(done).unwrap();
        a.set_label(&mut helper).unwrap();
        a.cmp(ecx, dword_ptr(ebx + 32)).unwrap();
        a.je(rare).unwrap();
        a.fchs().unwrap();
        a.ret().unwrap();
        rare_index = a.instructions().len();
        a.set_label(&mut rare).unwrap();
        a.fild(qword_ptr(ebx + 8)).unwrap();
        a.fstp(st0).unwrap();
        a.fchs().unwrap();
        a.ret().unwrap();
        stop_index = a.instructions().len();
        a.set_label(&mut done).unwrap();
        a.nop().unwrap();
    });
    let ip = |index| {
        iced_x86::Decoder::with_ip(32, &p.code, u64::from(CODE), 0)
            .into_iter()
            .nth(index)
            .unwrap()
            .ip32()
    };
    let rare = ip(rare_index);
    p.stop = ip(stop_index);
    p.state.regs[1] = 4;
    p.state.regs[2] = 2;
    p.state.x87.set_control(0x027f);
    p.state.x87.status |= 0x20;
    p.state.x87.regs[5] = X87Register::from_parts(0xc000_0000_0000_0000, 0x3fff);
    p.state.x87.tag &= !(3 << 10);
    p.data[..8].copy_from_slice(&1.25f64.to_le_bytes());
    p.data[8..16].copy_from_slice(&123i64.to_le_bytes());
    for taken in [false, true] {
        p.data[32..36].copy_from_slice(&u32::from(taken).to_le_bytes());
        for config in pixel_loops::configs() {
            for budget in [17, 500] {
                let mut native = executor(&p, config, false);
                let mut oracle = executor(&p, config, true);
                assert_eq!(
                    native.run(p.stop, budget).unwrap(),
                    oracle
                        .run(p.stop, budget.saturating_add(native.fuel_debt))
                        .unwrap()
                );
                same(&native, &oracle);
                if budget == 500 && !config.1 {
                    assert_eq!(native.stats.compilations, 1);
                    let engine = native.native.as_ref().unwrap();
                    assert_eq!(engine.diagnostics.interprets, 0);
                    let base = engine.unit_address(CODE).unwrap();
                    let (_, marks) = units_of(CODE).into_iter().rfind(|m| m.0 == base).unwrap();
                    let hot: Vec<_> = marks
                        [..marks.iter().position(|m| m.part == Part::Cold).unwrap()]
                        .iter()
                        .filter(|m| m.eip < rare)
                        .collect();
                    assert_eq!(hot.iter().filter(|m| m.part == Part::X87Entry).count(), 1);
                    assert!(!hot.iter().any(|m| m.part == Part::X87Publish));
                }
            }
        }
    }
    // An entry value read across the merge keeps its canonical tag,
    // including images restored with a tag that disagrees with its payload.
    for (payload, exponent, tag) in [(0, 0, 0), (0xc000_0000_0000_0000, 0x3fff, 1)] {
        p.state.x87.regs[5] = X87Register::from_parts(payload, exponent);
        p.state.x87.tag = (p.state.x87.tag & !(3 << 10)) | tag << 10;
        for config in pixel_loops::configs() {
            let mut native = executor(&p, config, false);
            let mut oracle = executor(&p, config, true);
            assert_eq!(
                native.run(p.stop, 500).unwrap(),
                oracle.run(p.stop, 500).unwrap()
            );
            same(&native, &oracle);
        }
    }
}

fn integer_loop_run() -> (Program, u32) {
    let (mut head_index, mut stop_index) = (0, 0);
    let mut p = fixture(|a| {
        let (mut outer, mut body, mut check, mut done) = (
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
        );
        a.set_label(&mut outer).unwrap();
        a.fld1().unwrap();
        a.mov(edi, ecx).unwrap();
        a.test(edi, edi).unwrap();
        a.jz(done).unwrap();
        a.jmp(check).unwrap();
        a.set_label(&mut body).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.add(esi, 4).unwrap();
        a.dec(edi).unwrap();
        head_index = a.instructions().len();
        a.set_label(&mut check).unwrap();
        a.test(edi, edi).unwrap();
        a.jnz(body).unwrap();
        a.set_label(&mut done).unwrap();
        a.fadd_2(st0, st0).unwrap();
        a.fstp(qword_ptr(ebx + 16)).unwrap();
        a.dec(edx).unwrap();
        a.jnz(outer).unwrap();
        stop_index = a.instructions().len();
        a.nop().unwrap();
    });
    let ip = |index| {
        iced_x86::Decoder::with_ip(32, &p.code, u64::from(CODE), 0)
            .into_iter()
            .nth(index)
            .unwrap()
            .ip32()
    };
    let head = ip(head_index);
    p.stop = ip(stop_index);
    p.state.x87.set_control(0x027f);
    p.state.x87.status |= 0x20;
    p.state.regs[2] = 2;
    p.state.regs[6] = DATA + 64;
    (p, head)
}

// spec: A64F-FP-7 A64-MEM-7 A64-CTL-7 A64-REG-5
#[test]
fn x87_inner_integer_loop_keeps_the_model_at_every_arrival() {
    use crate::jit_map::{Part, enable_memory, units_of};
    enable_memory();
    for count in [0, 1, 19] {
        for fault in [false, true] {
            let (mut p, _) = integer_loop_run();
            p.state.regs[1] = count;
            if fault {
                p.state.regs[6] = DATA + DATA_LEN as u32 - 4;
            }
            for config in pixel_loops::configs() {
                for budget in [12, 1000] {
                    let mut native = executor(&p, config, false);
                    let mut oracle = executor(&p, config, true);
                    assert_eq!(
                        native.run(p.stop, budget).unwrap(),
                        oracle
                            .run(p.stop, budget.saturating_add(native.fuel_debt))
                            .unwrap()
                    );
                    same(&native, &oracle);
                    if budget == 1000 {
                        assert_eq!(
                            native.state.fault_addr,
                            if fault && count > 0 {
                                DATA + DATA_LEN as u32
                            } else {
                                0
                            }
                        );
                    }
                    if budget == 1000 && !config.1 {
                        let base = native.native.as_ref().unwrap().unit_address(CODE).unwrap();
                        let (_, marks) = units_of(CODE).into_iter().rfind(|m| m.0 == base).unwrap();
                        let hot =
                            &marks[..marks.iter().position(|m| m.part == Part::Cold).unwrap()];
                        assert_eq!(hot.iter().filter(|m| m.part == Part::X87Entry).count(), 1);
                        assert!(!hot.iter().any(|m| m.part == Part::X87Publish));
                    }
                }
            }
        }
    }
}

// spec: A64F-FP-7 A64-CTL-7 A64-CTL-8
#[test]
fn x87_inner_integer_loop_publishes_at_its_deadline_backedge() {
    use std::time::{Duration, Instant};
    let (mut p, head) = integer_loop_run();
    p.state.regs[1] = 1;
    let config = (
        Features {
            flagm: false,
            ..Features::default()
        },
        false,
        Checks::Adaptive,
    );
    let mut native = executor(&p, config, false);
    assert_eq!(native.run(p.stop, 1000).unwrap(), RunOutcome::ReachedStop);
    p.state.regs[1] = 100_000;
    // Repeated reads stay mapped for the entire owner slice.
    p.state.regs[6] = DATA;
    native.state = p.state.clone();
    native.memory_mut().write(DATA, &p.data).unwrap();
    native.state.refresh_mmx();
    native.state.settle_flags();
    let engine = native.native.as_mut().unwrap();
    engine.deadline = Some(crate::native::deadline(
        Instant::now() + Duration::from_nanos(1),
    ));
    let run = engine
        .run(
            &mut native.state,
            &mut native.memory,
            p.stop,
            256,
            std::ptr::null_mut(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(run.exit, crate::runtime::Exit::Dispatch);
    assert!(engine.past());
    assert_eq!(native.state.eip, head);
    native.state.fuel = 0;
    native.state.refresh_mmx();
    let mut oracle = executor(&p, config, true);
    assert_eq!(
        oracle.run(p.stop, u64::from(run.retired)).unwrap(),
        RunOutcome::Budget
    );
    same(&native, &oracle);
}

// spec: A64F-FP-7 A64-CTL-7 A64A-ROLE-4 A64A-ROLE-5 A64A-FALL-3 A64A-PLACE-4
#[test]
fn tier1_x87_control_versions_join_and_keep_budget() {
    let mut program = fixture(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, dword_ptr(ebx)).unwrap();
        a.fld(dword_ptr(ebx)).unwrap();
        a.fadd(dword_ptr(ebx + 4)).unwrap();
        a.fstp(dword_ptr(ebx + 8)).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
    });
    program.data[..4].copy_from_slice(&1.0f32.to_le_bytes());
    program.data[4..8].copy_from_slice(&0.25f32.to_le_bytes());
    program.state.regs[1] = 12;
    let config = (Features::default(), false, Checks::Adaptive);
    let mut actual = executor(&program, config, false);
    actual.native.as_mut().unwrap().set_baseline_only(true);

    for (control, fuel, versions) in [
        (0x007f, 100, 1),
        (0x027f, 6, 2),
        (0x027f, 100, 2),
        (0x037f, 100, 3),
        (0x047f, 100, 3),
        (0x077f, 100, 3),
    ] {
        program.state.x87.set_control(control);
        actual.state = program.state.clone();
        let mut reference = executor(&program, config, true);
        assert_eq!(
            actual.run(program.stop, fuel).unwrap(),
            reference.run(program.stop, fuel).unwrap(),
        );
        same(&actual, &reference);
        let native = actual.native.as_ref().unwrap();
        assert_eq!(native.tier1_versions(CODE), versions);
        assert_eq!(native.diagnostics.interprets, 0);
    }
    actual.memory_mut().protect(CODE, 0x1000, 7).unwrap();
    actual.memory_mut().write(CODE, &program.code[..1]).unwrap();
    actual.memory_mut().protect(CODE, 0x1000, 5).unwrap();
    actual.state = program.state.clone();
    let mut reference = executor(&program, config, true);
    assert_eq!(
        actual.run(program.stop, 100),
        reference.run(program.stop, 100)
    );
    same(&actual, &reference);
    assert_eq!(actual.native.as_ref().unwrap().tier1_versions(CODE), 1);
}

// spec: A64A-ROLE-3 A64A-FALL-2 A64F-FP-4 A64F-FP-7
#[test]
fn tier1_x87_versions_handle_live_stack_and_deferred_emms() {
    let mut program = fixture(|a| {
        a.fld(dword_ptr(ebx)).unwrap();
        a.fadd(dword_ptr(ebx + 4)).unwrap();
        a.fstp(dword_ptr(ebx + 8)).unwrap();
    });
    program.data[..4].copy_from_slice(&1.0f32.to_le_bytes());
    program.data[4..8].copy_from_slice(&0.25f32.to_le_bytes());
    let config = (Features::default(), false, Checks::Adaptive);
    let mut actual = executor(&program, config, false);
    for (mode, stack) in [(0, false), (0, true), (2, true)] {
        program.state.x87 = Default::default();
        if stack {
            program.state.x87.set_top(3);
            program
                .state
                .x87
                .push(X87Register::from_parts(1 << 63, 0x3fff));
        }
        program.state.refresh_mmx();
        program.state.mmx_mode = mode;
        actual.state = program.state.clone();
        let mut reference = executor(&program, config, true);
        assert_eq!(
            reference.run(program.stop, 50).unwrap(),
            RunOutcome::ReachedStop
        );
        // The executor normally commits MMX before native entry. Use the
        // native entry directly to exercise a checked version with live EMMS.
        let run = actual
            .native
            .as_mut()
            .unwrap()
            .run(
                &mut actual.state,
                &mut actual.memory,
                program.stop,
                50,
                std::ptr::null_mut(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(run.retired, 3);
        actual.state.fuel = 50 - u64::from(run.retired);
        same(&actual, &reference);
        let native = actual.native.as_ref().unwrap();
        assert_eq!(native.diagnostics.interprets, 0);
    }
    assert_eq!(actual.native.as_ref().unwrap().tier1_versions(CODE), 3);
}

// spec: A64A-FALL-2 A64F-FP-7
#[test]
fn tier1_x87_wide_loop_handles_a_full_stack_on_entry() {
    let mut program = fixture(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.fld(tbyte_ptr(ebx)).unwrap();
        a.fstp(tbyte_ptr(ebx + 16)).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
    });
    program.data[..8].copy_from_slice(&(1u64 << 63).to_le_bytes());
    program.data[8..10].copy_from_slice(&0x3fffu16.to_le_bytes());
    let config = (Features::default(), false, Checks::Adaptive);
    let mut actual = executor(&program, config, false);
    assert_eq!(actual.run(program.stop, 50), Ok(RunOutcome::ReachedStop));
    for _ in 0..8 {
        program
            .state
            .x87
            .push(X87Register::from_parts(1 << 63, 0x3fff));
    }
    actual.state = program.state.clone();
    let mut reference = executor(&program, config, true);
    assert_eq!(
        actual.run(program.stop, 50),
        reference.run(program.stop, 50)
    );
    same(&actual, &reference);
    let native = actual.native.as_ref().unwrap();
    assert_eq!(native.tier1_versions(CODE), 2);
    assert_eq!(native.diagnostics.interprets, 0);
}

// spec: A64A-FALL-4 A64F-FP-2
#[test]
fn tier1_pending_x87_exception_reports_the_waiting_instruction() {
    let mut program = fixture(|a| {
        a.mov(eax, ecx).unwrap();
        a.fnstcw(word_ptr(ebx)).unwrap();
        a.fld(dword_ptr(ebx + 4)).unwrap();
    });
    let config = (Features::default(), false, Checks::Adaptive);
    let mut actual = executor(&program, config, false);
    assert_eq!(
        actual.run(program.stop, 50).unwrap(),
        RunOutcome::ReachedStop
    );
    program.state.x87.set_control(0x037e);
    program.state.x87.status = 0x8081;
    actual.state = program.state.clone();
    let mut reference = executor(&program, config, true);
    // The preceding FNSTCW still writes when an exception is pending.
    assert_eq!(
        actual.run(program.stop, 50),
        reference.run(program.stop, 50)
    );
    same(&actual, &reference);
    assert_eq!(actual.native.as_ref().unwrap().diagnostics.interprets, 0);
}

// spec: A64A-FALL-2 A64F-FP-5 A64-REG-5
#[test]
fn tier1_region_mxcsr_uses_another_version() {
    let mut program = fixture(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.addss(xmm0, xmm1).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
    });
    program.state.regs[1] = 12;
    program.state.xmm[0][..4].copy_from_slice(&1.0f32.to_le_bytes());
    program.state.xmm[1][..4].copy_from_slice(&(3.0 * 2f32.powi(-25)).to_le_bytes());
    let config = (Features::default(), false, Checks::Adaptive);
    let mut actual = executor(&program, config, false);
    for (mxcsr, versions) in [(0x1fa0, 1), (0x3fa0, 2), (0x9fa0, 3)] {
        program.state.mxcsr = mxcsr;
        actual.state = program.state.clone();
        let mut reference = executor(&program, config, true);
        assert_eq!(
            actual.run(program.stop, 100),
            reference.run(program.stop, 100)
        );
        same(&actual, &reference);
        let native = actual.native.as_ref().unwrap();
        assert_eq!(native.tier1_versions(CODE), versions);
        assert_eq!(native.diagnostics.interprets, 0);
    }
}

// spec: A64F-FP-7 A64A-FALL-5
#[test]
fn straight_line_x87_infinity_chains_without_value_dispatch() {
    let mut program = fixture(|a| {
        a.fld(dword_ptr(ebx)).unwrap();
        a.fld(st0).unwrap();
        a.fucomp(st0, st1).unwrap();
        a.fstp(dword_ptr(ebx + 4)).unwrap();
    });
    program.data[0..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
    let config = (Features::default(), false, Checks::Adaptive);
    let mut actual = executor(&program, config, false);
    let mut reference = executor(&program, config, true);
    assert_eq!(
        actual.run(program.stop, 100),
        reference.run(program.stop, 100)
    );
    same(&actual, &reference);
    let native = actual.native.as_ref().unwrap();
    assert_eq!(native.diagnostics.interprets, 0);
    assert_eq!(native.diagnostics.x87_value_dispatches, 0);
    for pc in CODE..program.stop {
        assert_eq!(native.value_calls_at(pc), 0, "value call at {pc:#x}");
    }
}

/// Infinity sentinels loaded, compared and stored inside a loop stay in the
/// run: no instruction takes the value path.
// spec: A64F-FP-2 A64F-FP-7
#[test]
fn x87_infinity_sentinel_loop_runs_without_value_calls() {
    for sentinel in [f32::INFINITY, f32::NEG_INFINITY] {
        let mut p = fixture(|a| {
            let mut top = a.create_label();
            let mut skip = a.create_label();
            a.set_label(&mut top).unwrap();
            a.fld(dword_ptr(ebx + 4)).unwrap();
            a.fld(dword_ptr(ebx)).unwrap();
            a.fld(st0).unwrap();
            a.fucomp(st0, st2).unwrap();
            a.fnstsw(ax).unwrap();
            a.fstp(dword_ptr(ebx + 24)).unwrap();
            a.test(ah, 0x44).unwrap();
            a.jnp(skip).unwrap();
            a.fld(dword_ptr(ebx + 8)).unwrap();
            a.fucompp().unwrap();
            a.fnstsw(ax).unwrap();
            a.fld(dword_ptr(ebx)).unwrap();
            a.fchs().unwrap();
            a.set_label(&mut skip).unwrap();
            a.fstp(dword_ptr(ebx + 20)).unwrap();
            a.dec(ecx).unwrap();
            a.jnz(top).unwrap();
        });
        p.state.regs[1] = 2000;
        p.state.x87.control = 0x027f;
        p.state.x87.status = 0x0023;
        for (n, v) in [sentinel, 2.25, -0.75].iter().enumerate() {
            p.data[n * 4..n * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let config = (Features::default(), false, Checks::Adaptive);
        let mut native = executor(&p, config, false);
        let mut oracle = executor(&p, config, true);
        assert_eq!(
            native.run(p.stop, 1_000_000).unwrap(),
            oracle.run(p.stop, 1_000_000).unwrap()
        );
        same(&native, &oracle);
        let engine = native.native.as_ref().unwrap();
        for pc in CODE..p.stop {
            assert_eq!(engine.value_calls_at(pc), 0, "value call at {pc:#x}");
        }
        assert_eq!(engine.diagnostics.x87_value_dispatches, 0);
    }
}

/// A run reads an infinity left on the stack, with its special tag, without
/// the value path, and publishes the tag back unchanged.
// spec: A64F-FP-7
#[test]
fn x87_run_fetches_entry_infinity_with_special_tag() {
    let mut p = fixture(|a| {
        let mut top = a.create_label();
        a.set_label(&mut top).unwrap();
        a.fld(dword_ptr(ebx + 4)).unwrap();
        a.fucomp(st0, st1).unwrap();
        a.fnstsw(ax).unwrap();
        a.fld(st0).unwrap();
        a.fstp(dword_ptr(ebx + 8)).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(top).unwrap();
        a.fld(st0).unwrap();
        a.fadd_2(st0, st0).unwrap();
        a.fstp(st1).unwrap();
    });
    p.state.regs[1] = 500;
    p.state.x87.control = 0x027f;
    // TOP 7 holds +infinity, tagged special; slot 6 is empty.
    p.state.x87.status = 0x3823;
    p.state.x87.regs[7] = X87Register::from_parts(0x8000_0000_0000_0000, 0x7fff);
    p.state.x87.tag = 0xbfff;
    p.data[4..8].copy_from_slice(&1.5f32.to_le_bytes());
    let config = (Features::default(), false, Checks::Adaptive);
    let mut native = executor(&p, config, false);
    let mut oracle = executor(&p, config, true);
    assert_eq!(
        native.run(p.stop, 1_000_000).unwrap(),
        oracle.run(p.stop, 1_000_000).unwrap()
    );
    same(&native, &oracle);
    assert_eq!(native.state.x87.tag, 0xbfff);
    let engine = native.native.as_ref().unwrap();
    let loop_end = (CODE..p.stop)
        .find(|&pc| engine.value_calls_at(pc) != 0)
        .unwrap_or(p.stop);
    // Only the trailing addition of infinities may take the value path.
    let fadd = p.stop - 6;
    assert!(loop_end >= fadd, "value call at {loop_end:#x}");
}

// spec: A64A-ROLE-5
#[test]
fn return_continuation_with_changed_x87_top_avoids_version_misses() {
    let mut program = fixture(|a| {
        let mut callee = a.create_label();
        let mut done = a.create_label();
        a.fld(dword_ptr(ebx)).unwrap();
        a.fstp(dword_ptr(ebx + 4)).unwrap();
        a.call(callee).unwrap();
        a.fild(qword_ptr(ebx + 8)).unwrap();
        a.fmul(dword_ptr(ebx)).unwrap();
        a.fstp(qword_ptr(ebx + 16)).unwrap();
        a.jmp(done).unwrap();
        a.set_label(&mut callee).unwrap();
        // Force a real call (exceeds inline room when padded) and rotate x87 TOP.
        for _ in 0..80 {
            a.nop().unwrap();
        }
        a.fld(dword_ptr(ebx)).unwrap();
        a.ret().unwrap();
        a.set_label(&mut done).unwrap();
    });
    program.data[0..4].copy_from_slice(&2.5f32.to_le_bytes());
    program.data[8..16].copy_from_slice(&123_456i64.to_le_bytes());
    let config = (Features::default(), false, Checks::Adaptive);
    let mut actual = executor(&program, config, false);
    for _ in 0..3 {
        actual.state = program.state.clone();
        let mut reference = executor(&program, config, true);
        assert_eq!(
            actual.run(program.stop, 500),
            reference.run(program.stop, 500)
        );
        same(&actual, &reference);
        let native = actual.native.as_ref().unwrap();
        assert_eq!(native.diagnostics.interprets, 0);
        assert_eq!(native.tier1_versions(CODE), 1);
    }
}

// spec: A64F-FP-3, A64F-FP-7
#[test]
fn phase4_delphi_0x1332_chains_and_unmasked_traps_match_interpreter() {
    let config = (Features::default(), false, Checks::Adaptive);

    // 1) Multi-step 64-bit significand chain under Delphi 0x1332 (PC=64, RC=Nearest,
    // PM=1, IM=0/ZM=0/OM=0) plus directed-rounding PC=64 control words.
    for ctrl in [0x1332u16, 0x037f, 0x077f, 0x0b7f, 0x0f7f, 0x035f] {
        let mut program = fixture(|a| {
            let mut head = a.create_label();
            a.set_label(&mut head).unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fadd_2(st0, st1).unwrap();
            a.fsub_2(st0, st2).unwrap();
            a.dec(ecx).unwrap();
            a.jne(head).unwrap();
            a.fstp(tbyte_ptr(ebx)).unwrap();
        });
        program.state.x87.control = ctrl;
        program.state.regs[1] = 8; // ecx
        // 64-bit significands with low bits set (exercise full PC=64 rounding & carry-out).
        program
            .state
            .x87
            .push(X87Register::from_parts(0x8000_0000_0000_0003, 0x3fff));
        program
            .state
            .x87
            .push(X87Register::from_parts(0xc000_0000_0000_0005, 0x3fff));
        program
            .state
            .x87
            .push(X87Register::from_parts(0xffff_ffff_ffff_ffff, 0x3fff));
        let mut actual = executor(&program, config, false);
        let mut reference = executor(&program, config, true);
        assert_eq!(
            actual.run(program.stop, 500),
            reference.run(program.stop, 500),
            "ctrl={ctrl:#06x}"
        );
        same(&actual, &reference);
        if ctrl == 0x1332 {
            let native = actual.native.as_ref().unwrap();
            assert_eq!(native.diagnostics.interprets, 0);
        }
    }

    // 2) Unmasked traps under 0x1332 (ZM=0 divide-by-zero, IM=0 0/0, IM=0 FISTP overflow)
    // must still bail cleanly and match Tier-0 status/exception delivery identically.
    type TrapCase = (&'static str, (u64, u16), (u64, u16), fn(&mut CodeAssembler));
    let trap_cases: [TrapCase; 3] = [
        ("zm_div0", (0, 0), (0x8000_0000_0000_0000, 0x3fff), |a| {
            a.fdiv_2(st0, st1).unwrap();
            a.wait().unwrap();
        }),
        ("im_0div0", (0, 0), (0, 0), |a| {
            a.fdiv_2(st0, st1).unwrap();
            a.wait().unwrap();
        }),
        (
            "im_fistp_overflow",
            (0x8000_0000_0000_0000, 0x3fff),
            (0x8000_0000_0000_0000, 0x4030), // 2^49, overflows i32
            |a| {
                a.fadd_2(st0, st1).unwrap();
                a.fistp(dword_ptr(ebx)).unwrap();
                a.wait().unwrap();
            },
        ),
    ];
    for (name, st1_val, st0_val, emit) in trap_cases {
        let mut program = fixture(emit);
        program.state.x87.control = 0x1332;
        program
            .state
            .x87
            .push(X87Register::from_parts(st1_val.0, st1_val.1));
        program
            .state
            .x87
            .push(X87Register::from_parts(st0_val.0, st0_val.1));
        let mut actual = executor(&program, config, false);
        let mut reference = executor(&program, config, true);
        assert_eq!(
            actual.run(program.stop, 100),
            reference.run(program.stop, 100),
            "trap case {name}"
        );
        same(&actual, &reference);
    }

    // 3) FLDCW mid-trace changing 0x037f -> 0x0f7f must invalidate x87_control_known.
    let mut fldcw_prog = fixture(|a| {
        a.fadd_2(st0, st1).unwrap();
        a.fldcw(word_ptr(ebx)).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fstp(tbyte_ptr(ebx + 8)).unwrap();
    });
    fldcw_prog.state.x87.control = 0x037f;
    fldcw_prog.data[0..2].copy_from_slice(&0x0f7fu16.to_le_bytes());
    fldcw_prog
        .state
        .x87
        .push(X87Register::from_parts(0x8000_0000_0000_0001, 0x3fc0)); // tiny tail
    fldcw_prog
        .state
        .x87
        .push(X87Register::from_parts(0xffff_ffff_ffff_ffff, 0x3fff));
    let mut actual = executor(&fldcw_prog, config, false);
    let mut reference = executor(&fldcw_prog, config, true);
    assert_eq!(
        actual.run(fldcw_prog.stop, 200),
        reference.run(fldcw_prog.stop, 200)
    );
    same(&actual, &reference);
}

/// The back edge that makes a loop hot calls the owner from inside a run. The
/// run's status, control, TOP, IP and opcode survive that call, whichever
/// vector registers the callee uses.
// spec: A64F-FP-7 A64-REG-4
#[test]
fn x87_run_state_survives_the_hot_back_edge() {
    let hot = crate::policy::resident::HOT;
    for count in [hot - 1, hot, hot + 1, hot + 2, 4 * hot] {
        for integer in [false, true] {
            let mut p = fixture(|a| {
                let mut top = a.create_label();
                a.set_label(&mut top).unwrap();
                a.fld(dword_ptr(ebx)).unwrap();
                a.fadd_2(st0, st1).unwrap();
                a.fstp(dword_ptr(ebx + 8)).unwrap();
                if integer {
                    a.add(edx, ecx).unwrap();
                    a.adc(esi, 1).unwrap();
                }
                a.fld(st0).unwrap();
                a.fucomp(st0, st1).unwrap();
                a.fnstsw(ax).unwrap();
                a.dec(ecx).unwrap();
                a.jnz(top).unwrap();
                a.fistp(dword_ptr(ebx + 16)).unwrap();
            });
            p.state.regs[1] = count;
            // Rounding down and TOP 5, so each lost field changes a result.
            p.state.x87.control = 0x067f;
            p.state.x87.status = 0x2823;
            p.state.x87.regs[5] = X87Register::from_parts(0xe000_0000_0000_0000, 0x3fff);
            p.state.x87.tag = 0xf3ff;
            p.data[..4].copy_from_slice(&0.1f32.to_le_bytes());
            let config = (Features::default(), false, Checks::Adaptive);
            let mut native = executor(&p, config, false);
            let mut oracle = executor(&p, config, true);
            assert_eq!(
                native.run(p.stop, 1_000_000).unwrap(),
                oracle.run(p.stop, 1_000_000).unwrap()
            );
            same(&native, &oracle);
        }
    }
}
