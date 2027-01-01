use super::super::{eval, verify};
use super::*;
use adv_cpu_core::{
    Memory,
    interpreter::{Interpreter, Step},
};
use iced_x86::code_asm::*;

const CODE: u32 = 0x10000;
const DATA: u32 = 0x20000;
const FRAME: u32 = 0x3f000;

fn memory(code: &[u8]) -> Memory {
    let mut memory = Memory::new(CODE, 0x30000).unwrap();
    memory.protect(CODE, 0x30000, 3).unwrap();
    memory.write(CODE, code).unwrap();
    memory.protect(CODE, 4096, 5).unwrap();
    memory
}

fn initial() -> CpuState {
    let mut at = CpuState {
        regs: [0x87654321, 3, 0, 7, FRAME, DATA + 128, DATA, DATA + 256],
        eip: CODE,
        eflags: 0x202,
        mxcsr: 0x1fa0,
        ..CpuState::default()
    };
    at.x87.status = 0x20;
    at
}

fn assemble(body: impl FnOnce(&mut CodeAssembler)) -> Vec<u8> {
    let mut a = CodeAssembler::new(32).unwrap();
    body(&mut a);
    a.assemble(u64::from(CODE)).unwrap()
}

fn built(code: &[u8], at: &CpuState) -> (Unit, Proof, Built) {
    let mut memory = memory(code);
    let mut unit = Unit::default();
    unit.build(
        &mut memory,
        CODE,
        &[CODE + code.len() as u32],
        &|_, _| None,
        &|_| None,
        true,
    );
    let mut proof = Proof::build(&unit.trace).expect("synthetic range proof");
    prove(&mut proof, &unit, code);
    let built = build(&unit, &proof, at).unwrap();
    assert_eq!(verify::verify(&built.func), Ok(()));
    super::super::back::lower(&built.func);
    #[cfg(emulator)]
    crate::translate::jit::tests::opt_back::inline::check_guest_snapshots(
        &built.func,
        &built.assumed,
        at,
    );
    (unit, proof, built)
}

/// Decodes the unit's instructions from `code` for the proof.
fn prove(proof: &mut Proof, unit: &Unit, code: &[u8]) {
    proof.prove_split(&unit.trace, |pc, len| {
        let bytes = code
            .get(usize::try_from(pc - CODE).ok()?..)?
            .get(..len as usize)?;
        crate::translate::front::summary::from_bytes(bytes, pc)
    });
}

fn params(func: &Func, at: &CpuState, memory: &mut Memory) -> Vec<u128> {
    func.entry
        .iter()
        .map(|s| match *s {
            Source::Reg(i) => u128::from(at.regs[i as usize]),
            Source::FsBase => u128::from(at.fs_base),
            Source::GsBase => unreachable!("i386 source"),
            Source::Mxcsr => u128::from(at.mxcsr),
            Source::Eflags => u128::from(at.eflags),
            Source::X87Ip => u128::from(at.x87.ip),
            Source::X87Opcode => u128::from(at.x87.opcode),
            Source::X87Status => u128::from(at.x87.status),
            Source::X87C1 => u128::from(at.x87.status >> 9 & 1),
            Source::Xmm(i) => u128::from_le_bytes(at.xmm[i as usize]),
            Source::Mmx(i) => u128::from(at.mmx[i as usize]),
            Source::X87(i) => {
                let x = at.x87.regs[i as usize];
                let value = if x.significand() == 0 {
                    0.0
                } else {
                    (x.significand() as f64)
                        * 2.0f64.powi(i32::from(x.sign_exponent() & 0x7fff) - 0x3fff - 63)
                };
                u128::from(
                    if x.sign_exponent() & 0x8000 != 0 {
                        -value
                    } else {
                        value
                    }
                    .to_bits(),
                )
            }
            Source::Frame { offset, width } => {
                let mut bytes = [0; 16];
                memory
                    .read_into(
                        at.regs[ESP as usize].wrapping_add_signed(offset),
                        &mut bytes[..width as usize],
                    )
                    .unwrap();
                u128::from_le_bytes(bytes)
            }
        })
        .collect()
}

fn differential(code: &[u8], at: &CpuState, initialize: impl Fn(&mut Memory)) -> Built {
    compare(code, at, initialize, false)
}

fn compare(code: &[u8], at: &CpuState, initialize: impl Fn(&mut Memory), fail: bool) -> Built {
    let (_, _, built) = built(code, at);
    let mut optimized = memory(code);
    initialize(&mut optimized);
    let params = params(&built.func, at, &mut optimized);
    let run = eval::run(&built.func, &params, &mut optimized, 100_000);
    assert_eq!(
        matches!(run.outcome, eval::Outcome::Fail(_)),
        fail,
        "outcome {:?}",
        run.outcome
    );
    let id = match run.outcome {
        eval::Outcome::Exit(r) | eval::Outcome::Fail(r) => r,
        other => panic!("{other:?}"),
    };
    let record = &built.func.records[id.0 as usize];
    let mut reference = memory(code);
    initialize(&mut reference);
    #[cfg(emulator)]
    if !fail {
        crate::translate::jit::tests::opt_back::inline::compare_guest_exit(
            &built, at, &reference, id,
        );
    }
    let mut cpu = at.clone();
    let mut interpreter = Interpreter::new();
    let retired = run.charged - i64::from(record.refund);
    assert!((0..10_000).contains(&retired));
    for _ in 0..retired {
        assert_eq!(interpreter.step(&mut cpu, &mut reference), Step::Executed);
    }
    assert_eq!(u64::from(cpu.eip), record.eip, "retirement");
    // An exit leaves the registers it does not hold at their entry values.
    let exit = matches!(run.outcome, eval::Outcome::Exit(_));
    for (i, loc) in record.regs.iter().enumerate() {
        match loc {
            Some(loc) => assert_eq!(
                eval::locate(loc, &run.values) as u32,
                cpu.regs[i],
                "reg {i}"
            ),
            None if exit => assert_eq!(at.regs[i], cpu.regs[i], "kept reg {i}"),
            None => {}
        }
    }
    if let Some(loc) = &record.eflags {
        assert_eq!(eval::locate(loc, &run.values) as u32, cpu.eflags);
    }
    for (i, loc) in record.xmm.iter().enumerate() {
        match loc {
            Some(loc) => assert_eq!(
                eval::locate(loc, &run.values).to_le_bytes(),
                cpu.xmm[i],
                "xmm {i}"
            ),
            None if exit => assert_eq!(at.xmm[i], cpu.xmm[i], "kept xmm {i}"),
            None => {}
        }
    }
    let meta = record
        .mmx_meta
        .as_ref()
        .map_or(0, |loc| eval::locate(loc, &run.values) as u32);
    for (i, loc) in record.mmx.iter().enumerate() {
        match loc {
            Some(loc) => {
                let value = eval::locate(loc, &run.values) as u64;
                assert_eq!(value, cpu.mmx[i], "mmx {i}");
                if meta >> i & 1 != 0 {
                    assert_eq!(
                        adv_cpu_core::X87Register::from_parts(value, 0xffff),
                        cpu.x87.regs[i],
                        "mmx alias {i}"
                    );
                } else if exit {
                    assert_eq!(at.x87.regs[i], cpu.x87.regs[i], "unwritten mmx alias {i}");
                }
            }
            None if exit && record.x87.is_none() => {
                assert_eq!(at.mmx[i], cpu.mmx[i], "kept mmx {i}");
                assert_eq!(at.x87.regs[i], cpu.x87.regs[i], "kept mmx alias {i}");
            }
            None => {}
        }
    }
    match &record.x87 {
        Some(x87) => {
            assert_eq!(x87.top, cpu.x87.top() as u8);
            assert_eq!(x87.control, cpu.x87.control);
            // Bits other than TOP, C0-C3 and the assumed PE pass through.
            let kept = !(0x3800 | 0x4700 | 0x20);
            assert_eq!(cpu.x87.status & kept, at.x87.status & kept);
            if let Some(loc) = &x87.c1 {
                assert_eq!(
                    eval::locate(loc, &run.values) != 0,
                    cpu.x87.status & 0x200 != 0,
                    "C1"
                );
            }
            if let Some(loc) = &x87.ip {
                assert_eq!(eval::locate(loc, &run.values) as u32, cpu.x87.ip, "x87 IP");
            }
            if let Some(loc) = &x87.opcode {
                assert_eq!(
                    eval::locate(loc, &run.values) as u16,
                    cpu.x87.opcode,
                    "x87 opcode"
                );
            }
            for i in 0..8 {
                assert_eq!(
                    x87.valid >> i & 1 != 0,
                    cpu.x87.physical_tag(i) != 3,
                    "occupancy {i}"
                );
                if let Some(loc) = &x87.stack[i] {
                    let value = f64::from_bits(eval::locate(loc, &run.values) as u64);
                    assert_eq!(
                        adv_cpu_core::floating::fast::extended(value),
                        cpu.x87.regs[i],
                        "ST physical {i}"
                    );
                }
            }
        }
        None if record.mmx_meta.is_some() => {
            let expected_top = if meta >> 10 & 1 != 0 { 0 } else { at.x87.top() };
            let expected_tag = match meta >> 8 & 3 {
                1 => 0,
                2 => 0xffff,
                _ => at.x87.tag,
            };
            assert_eq!(expected_top, cpu.x87.top(), "mmx TOP");
            assert_eq!(expected_tag, cpu.x87.tag, "mmx tag");
            assert_eq!(at.x87.control, cpu.x87.control, "mmx x87 control");
            assert_eq!(
                at.x87.status & !0x3800,
                cpu.x87.status & !0x3800,
                "mmx x87 status"
            );
        }
        None => assert_eq!(
            (at.x87.control, at.x87.status, at.x87.tag),
            (cpu.x87.control, cpu.x87.status, cpu.x87.tag),
            "x87 state kept"
        ),
    }
    for &(offset, width, loc) in &record.frame {
        let bytes = eval::locate(&loc, &run.values).to_le_bytes();
        optimized
            .write(
                at.regs[ESP as usize].wrapping_add_signed(offset),
                &bytes[..width as usize],
            )
            .unwrap();
    }
    let mut lhs = vec![0; 0x20000];
    let mut rhs = lhs.clone();
    optimized.read_into(DATA, &mut lhs).unwrap();
    reference.read_into(DATA, &mut rhs).unwrap();
    assert_eq!(
        lhs.iter().zip(&rhs).position(|(a, b)| a != b),
        None,
        "first differing memory byte"
    );
    if fail {
        // Execution resumed from the record, whose absent registers keep
        // their entry values, runs as the reference does.
        let mut resumed = cpu.clone();
        for i in 0..8 {
            resumed.regs[i] =
                record.regs[i].map_or(at.regs[i], |loc| eval::locate(&loc, &run.values) as u32);
            resumed.xmm[i] = record.xmm[i].map_or(at.xmm[i], |loc| {
                eval::locate(&loc, &run.values).to_le_bytes()
            });
            if let Some(loc) = record.mmx[i] {
                let value = eval::locate(&loc, &run.values) as u64;
                resumed.mmx[i] = value;
                if meta >> i & 1 != 0 {
                    resumed.x87.regs[i] = adv_cpu_core::X87Register::from_parts(value, 0xffff);
                }
            }
        }
        if meta >> 10 & 1 != 0 {
            resumed.x87.set_top(0);
        }
        match meta >> 8 & 3 {
            1 => resumed.x87.tag = 0,
            2 => resumed.x87.tag = 0xffff,
            _ => {}
        }
        resumed.eflags = record
            .eflags
            .map_or(at.eflags, |loc| eval::locate(&loc, &run.values) as u32);
        let end = CODE + code.len() as u32;
        let finish = |cpu: &mut CpuState, memory: &mut Memory| {
            let mut interpreter = Interpreter::new();
            for _ in 0..10_000 {
                if cpu.eip == end {
                    return None;
                }
                let step = interpreter.step(cpu, memory);
                if step != Step::Executed {
                    return Some(format!("{step:?}"));
                }
            }
            panic!("no end");
        };
        let stopped = finish(&mut resumed, &mut optimized);
        assert_eq!(stopped, finish(&mut cpu, &mut reference), "resumed stop");
        assert_eq!(resumed.eip, cpu.eip, "resumed EIP");
        assert_eq!(resumed.regs, cpu.regs, "resumed registers");
        assert_eq!(resumed.xmm, cpu.xmm, "resumed XMM");
        optimized.read_into(DATA, &mut lhs).unwrap();
        reference.read_into(DATA, &mut rhs).unwrap();
        assert!(lhs == rhs, "resumed memory");
    }
    built
}

fn row(a: &mut CodeAssembler, body: impl FnOnce(&mut CodeAssembler)) {
    let mut head = a.create_label();
    a.set_label(&mut head).unwrap();
    body(a);
    a.add(esi, 4).unwrap();
    a.add(edi, 4).unwrap();
    a.dec(ecx).unwrap();
    a.jne(head).unwrap();
}

// spec: A64-OPT-1, A64-OPT-2, A64-OPT-3, A64-OPT-6
#[test]
fn integer_loop_and_overlapping_frame_bytes() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(dword_ptr(esp - 8), 0x12345678u32).unwrap();
            a.mov(word_ptr(esp - 7), 0xabcd).unwrap();
            a.mov(byte_ptr(esp - 5), 0xee).unwrap();
            a.mov(eax, dword_ptr(esp - 8)).unwrap();
            a.add(eax, dword_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();
    });
    // An integer unit that never aligns ESP assumes only MXCSR's controls.
    assert_eq!(built.assumed.esp_low, None);
    assert!(!built.assumed.x87);
    assert_eq!(built.assumed.mxcsr_mask, 0xffc0);
    assert_eq!(count(&built, |op| matches!(op, Op::Load { .. })), 1);
    assert_eq!(count(&built, |op| matches!(op, Op::Store { .. })), 1);
}

// spec: A64-OPT-2, A64-OPT-6
#[test]
fn integer_carry_shifts_and_division() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.add(eax, 31).unwrap();
            a.adc(eax, 7).unwrap();
            a.sub(eax, 9).unwrap();
            a.sbb(eax, 5).unwrap();
            a.and(eax, 0x7fff).unwrap();
            a.or(eax, 3).unwrap();
            a.xor(eax, 0x55).unwrap();
            a.test(eax, 3).unwrap();
            a.not(eax).unwrap();
            a.neg(eax).unwrap();
            a.inc(eax).unwrap();
            a.dec(eax).unwrap();
            a.shl(eax, 3).unwrap();
            a.shr(eax, 2).unwrap();
            a.sar(eax, 5).unwrap();
            a.imul_3(eax, eax, 9).unwrap();
            a.cdq().unwrap();
            a.mov(ebx, 11).unwrap();
            a.idiv(ebx).unwrap();
            a.movzx(edx, dl).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 255, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();
    });
}

// spec: A64-OPT-3
#[test]
fn inline_call_and_aligned_frame() {
    for residue in [0, 4] {
        let code = assemble(|a| {
            let mut callee = a.create_label();
            let mut done = a.create_label();
            a.push(ebp).unwrap();
            a.mov(ebp, esp).unwrap();
            a.and(esp, -8).unwrap();
            row(a, |a| {
                a.call(callee).unwrap();
                a.mov(dword_ptr(edi), eax).unwrap();
            });
            a.leave().unwrap();
            a.jmp(done).unwrap();
            a.set_label(&mut callee).unwrap();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.add(eax, 7).unwrap();
            a.ret().unwrap();
            a.set_label(&mut done).unwrap();
            a.nop().unwrap();
        });
        let mut at = initial();
        at.regs[ESP as usize] += residue;
        differential(&code, &at, |_| {});
    }
}

// spec: A64-OPT-2, A64-OPT-5, A64-OPT-6
#[test]
fn x87_arithmetic_and_c1_on_an_exit() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fld1().unwrap();
            a.faddp(st1, st0).unwrap();
            a.fst(qword_ptr(edi)).unwrap();
            a.fmul(qword_ptr(esi)).unwrap();
            a.fchs().unwrap();
            a.fabs().unwrap();
            a.fdiv(qword_ptr(esi)).unwrap();
            a.fstp(st0).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    differential(&code, &at, |m| {
        m.write(DATA, &1.25f64.to_le_bytes()).unwrap();
    });
    let code = assemble(|a| {
        row(a, |a| {
            a.fadd(qword_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), 7).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    at.x87.push(adv_cpu_core::floating::fast::extended(1.0));
    differential(&code, &at, |m| {
        m.write(DATA, &(0.75 * f64::EPSILON).to_le_bytes()).unwrap();
    });
}

// spec: A64-OPT-1
#[test]
fn a_computing_form_assumes_precision_raised_and_takes_the_last_instruction() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fmul(qword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    let mut at = initial();
    at.x87.status = 0;
    let (_, _, built) = built(&code, &at);
    assert_eq!(built.assumed.status & 0x20, 0x20);
    let admit =
        |cpu: &CpuState| super::super::admit(&built.func.entry, &built.assumed, cpu, |_, _| 0);
    assert!(
        admit(&at).is_none(),
        "a clear precision flag runs the ordinary form"
    );
    at.x87.status = 0x20;
    at.x87.ip = 0x1234;
    at.x87.opcode = 0x5a;
    let params = admit(&at).expect("the last instruction is a parameter");
    let ip = built
        .func
        .entry
        .iter()
        .position(|s| *s == Source::X87Ip)
        .unwrap();
    assert_eq!(params[ip], 0x1234);
}

// spec: A64-OPT-2, A64-OPT-3
#[test]
fn control_word_truncation_and_binary64_frame_bytes() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fnstcw(word_ptr(esp - 16)).unwrap();
            a.mov(ax, word_ptr(esp - 16)).unwrap();
            a.or(ax, 0xc00).unwrap();
            a.mov(word_ptr(esp - 14), ax).unwrap();
            a.fldcw(word_ptr(esp - 14)).unwrap();
            a.fld(qword_ptr(esi)).unwrap();
            a.fistp(dword_ptr(esp - 12)).unwrap();
            a.fldcw(word_ptr(esp - 16)).unwrap();
            a.fild(dword_ptr(esp - 12)).unwrap();
            a.fstp(qword_ptr(esp - 8)).unwrap();
            a.mov(eax, dword_ptr(esp - 8)).unwrap();
            a.mov(edx, dword_ptr(esp - 4)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.mov(dword_ptr(edi + 4), edx).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    // A fraction of a negative number reloads as positive zero.
    for value in [-3.75f64, -0.5] {
        let built = differential(&code, &at, |m| {
            m.write(DATA, &value.to_le_bytes()).unwrap();
        });
        assert_eq!(count(&built, |op| matches!(op, Op::Load { .. })), 1);
        assert_eq!(count(&built, |op| matches!(op, Op::Store { .. })), 2);
        assert_eq!(count(&built, |op| matches!(op, Op::Validate)), 1);
    }
}

// spec: A64-OPT-2, A64-OPT-3
#[test]
fn control_word_through_an_extended_register() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fnstcw(word_ptr(esp - 16)).unwrap();
            a.movzx(eax, word_ptr(esp - 16)).unwrap();
            a.or(eax, 0xc00).unwrap();
            a.mov(dword_ptr(esp - 12), eax).unwrap();
            a.fldcw(word_ptr(esp - 12)).unwrap();
            a.fld(qword_ptr(esi)).unwrap();
            a.fistp(qword_ptr(esp - 8)).unwrap();
            a.fldcw(word_ptr(esp - 16)).unwrap();
            a.movsx(edx, byte_ptr(esp - 8)).unwrap();
            a.mov(dword_ptr(edi), edx).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    differential(&code, &at, |m| {
        m.write(DATA, &(-3.75f64).to_le_bytes()).unwrap();
    });
}

// spec: A64-OPT-2, A64-OPT-3
#[test]
fn mxcsr_mode_test_folds_to_one_path() {
    let code = assemble(|a| {
        row(a, |a| {
            let mut other = a.create_label();
            let mut done = a.create_label();
            a.stmxcsr(dword_ptr(esp - 4)).unwrap();
            a.mov(eax, dword_ptr(esp - 4)).unwrap();
            a.and(eax, 0x6000).unwrap();
            a.cmp(eax, 0).unwrap();
            a.jne(other).unwrap();
            a.mov(eax, 1).unwrap();
            a.jmp(done).unwrap();
            a.set_label(&mut other).unwrap();
            a.mov(eax, 2).unwrap();
            a.set_label(&mut done).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    let built = differential(&code, &initial(), |_| {});
    assert_eq!(
        built
            .func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|(_, op)| matches!(op, Op::Test { .. }))
            .count(),
        1,
        "only the loop condition remains"
    );
}

// spec: A64-OPT-5, A64-OPT-6
#[test]
fn sse2_operations_and_failure_recovery() {
    let code = assemble(|a| {
        row(a, |a| {
            a.movd(xmm0, eax).unwrap();
            a.movq(xmm1, qword_ptr(esi)).unwrap();
            a.movapd(xmm2, xmm1).unwrap();
            a.andpd(xmm2, xmm1).unwrap();
            a.andnpd(xmm2, xmm0).unwrap();
            a.orpd(xmm2, xmm1).unwrap();
            a.xorpd(xmm2, xmm0).unwrap();
            a.pand(xmm2, xmm1).unwrap();
            a.por(xmm2, xmm1).unwrap();
            a.pxor(xmm2, xmm0).unwrap();
            a.psrlq(xmm2, 3).unwrap();
            a.psllq(xmm2, xmm0).unwrap();
            a.psubd(xmm2, xmm1).unwrap();
            a.cmpltpd(xmm2, xmm1).unwrap();
            a.cvtsi2sd(xmm0, eax).unwrap();
            a.addsd(xmm0, xmm1).unwrap();
            a.subsd(xmm0, xmm1).unwrap();
            a.mulsd(xmm0, xmm1).unwrap();
            a.divsd(xmm0, xmm1).unwrap();
            a.ucomisd(xmm0, xmm1).unwrap();
            a.cvttsd2si(eax, xmm0).unwrap();
            a.movsd_2(qword_ptr(edi), xmm0).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    differential(&code, &at, |m| {
        m.write(DATA, &1.25f64.to_le_bytes()).unwrap();
    });
}

// spec: A64-OPT-5, A64-OPT-6
#[test]
fn overflow_and_denormal_leave_memory_at_the_region_start() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fmul(qword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(esi)).unwrap();
        })
    });
    for value in [f64::MAX, f64::from_bits(1)] {
        compare(
            &code,
            &initial(),
            |m| {
                m.write(DATA, &value.to_le_bytes()).unwrap();
            },
            true,
        );
    }
}

fn count(built: &Built, predicate: impl Fn(&Op) -> bool) -> usize {
    built
        .func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|(_, op)| predicate(op))
        .count()
}

// spec: A64-OPT-5
#[test]
fn independent_loads_hoist_and_stores_share_validation() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(ebp)).unwrap();
            a.fmul(qword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
            a.fld(qword_ptr(ebp)).unwrap();
            a.fmul(qword_ptr(edi + 8)).unwrap();
            a.fstp(qword_ptr(edi + 8)).unwrap();
            a.add(esi, 12).unwrap();
            a.add(edi, 12).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 3;
    let built = differential(&code, &at, |m| {
        for i in (0..64).step_by(8) {
            m.write(DATA + i, &1.25f64.to_le_bytes()).unwrap();
            m.write(DATA + 256 + i, &1.25f64.to_le_bytes()).unwrap();
        }
        m.write(DATA + 128, &2.0f64.to_le_bytes()).unwrap();
    });
    assert_eq!(count(&built, |op| matches!(op, Op::Validate)), 1);
    assert_eq!(
        built.func.blocks[0]
            .insts
            .iter()
            .filter(|(_, op)| matches!(op, Op::Load { .. }))
            .count(),
        1,
        "invariant loads execute at entry"
    );
}

// spec: A64-OPT-5
#[test]
fn reads_that_a_store_may_reach_keep_their_order() {
    let forms: [fn(&mut CodeAssembler); 3] = [
        // Accumulates into one dword: its read must not leave the loop.
        |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.add(eax, dword_ptr(edi)).unwrap();
            a.mov(dword_ptr(esi), eax).unwrap();
        },
        // Reads back the dword it just stored.
        |a| {
            a.mov(dword_ptr(esi), ecx).unwrap();
            a.movzx(eax, byte_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        },
        // Strides that meet on the second iteration.
        |a| {
            a.mov(dword_ptr(ebx + ecx * 4), ecx).unwrap();
            a.movzx(eax, word_ptr(ebx + ecx * 2 + 4)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        },
    ];
    for form in forms {
        let code = assemble(|a| {
            let mut top = a.create_label();
            a.set_label(&mut top).unwrap();
            form(a);
            a.add(edi, 4).unwrap();
            a.dec(ecx).unwrap();
            a.jne(top).unwrap();
        });
        let mut at = initial();
        at.regs = [0, 5, 0, DATA + 0x200, FRAME, FRAME, DATA, DATA + 0x100];
        differential(&code, &at, |m| {
            for i in 0..8u32 {
                m.write(DATA + 0x100 + 4 * i, &(i + 1).to_le_bytes())
                    .unwrap();
            }
        });
    }
}

// spec: A64-OPT-2
#[test]
fn a_constant_shift_by_zero_keeps_the_flags() {
    let code = assemble(|a| {
        let mut top = a.create_label();
        a.set_label(&mut top).unwrap();
        a.xor(ecx, ecx).unwrap();
        a.mov(eax, 2).unwrap();
        a.cmp(eax, 5).unwrap();
        a.shl(eax, cl).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.lea(edi, dword_ptr(edi + 4)).unwrap();
        a.dec(edx).unwrap();
        a.jne(top).unwrap();
    });
    let mut at = initial();
    at.regs[2] = 3;
    differential(&code, &at, |_| {});
}

// spec: A64-OPT-2, A64-OPT-3, A64-OPT-6
#[test]
fn a_frame_float_copy_needs_no_second_x87_load_check() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(esp - 8)).unwrap();
            a.fld(qword_ptr(esp - 8)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    let built = differential(&code, &at, |m| {
        m.write(DATA, &2.5f64.to_le_bytes()).unwrap();
    });
    assert_eq!(count(&built, |op| matches!(op, Op::X87Load { .. })), 1);
    assert!(
        built
            .func
            .blocks
            .iter()
            .flat_map(|b| &b.params)
            .all(|&p| built.func.ty(p) != Type::I64),
        "the frame cell is held as the F64 stored, not also as its bits"
    );
}

#[test]
fn a_division_keeping_both_results_divides_once() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.mov(ebx, 11).unwrap();
            a.cdq().unwrap();
            a.idiv(ebx).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.mov(dword_ptr(edi + 4), edx).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &(-17i32).to_le_bytes()).unwrap();
    });
    assert_eq!(count(&built, |op| matches!(op, Op::Div { .. })), 1);
    assert_eq!(
        count(&built, |op| matches!(
            op,
            Op::IntUnary(IntUnary::SignWiden, _)
        )),
        1,
        "the dividend CDQ builds is EAX sign-extended"
    );
}

// spec: A64-OPT-2
#[test]
fn a_branch_a_forwarded_store_decides_drops_the_path_it_never_takes() {
    // A string constructor stores its capacity, then tests it: forwarding
    // the store decides the branch, and the fall path, which uses a value
    // of the block before it, loses its only arrival.
    let code = assemble(|a| {
        row(a, |a| {
            let mut small = a.create_label();
            let mut done = a.create_label();
            a.lea(edx, dword_ptr(edi + ebx * 8)).unwrap();
            a.mov(dword_ptr(edx + 20), 15).unwrap();
            a.mov(dword_ptr(edx + 16), 0).unwrap();
            a.cmp(dword_ptr(edx + 20), 16).unwrap();
            a.jb(small).unwrap();
            a.mov(eax, dword_ptr(edx)).unwrap();
            a.jmp(done).unwrap();
            a.set_label(&mut small).unwrap();
            a.mov(eax, edx).unwrap();
            a.set_label(&mut done).unwrap();
            a.mov(dword_ptr(eax), 0).unwrap();
        })
    });
    differential(&code, &initial(), |_| {});
}

// spec: A64-OPT-3
#[test]
fn a_double_copied_by_dwords_reads_back_as_the_stored_value() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(esp - 8)).unwrap();
            a.mov(eax, dword_ptr(esp - 8)).unwrap();
            a.mov(edx, dword_ptr(esp - 4)).unwrap();
            a.mov(dword_ptr(esp - 16), eax).unwrap();
            a.mov(dword_ptr(esp - 12), edx).unwrap();
            a.fld(qword_ptr(esp - 16)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    let built = differential(&code, &at, |m| {
        m.write(DATA, &2.5f64.to_le_bytes()).unwrap();
    });
    assert_eq!(
        count(&built, |op| matches!(
            op,
            Op::Int(IntOp::Or | IntOp::Shl, ..)
        )),
        0,
        "the dwords rejoin to the stored binary64 itself"
    );
}

// spec: A64-OPT-5, A64-OPT-6
#[test]
fn a_load_failure_after_a_store_keeps_rounding_metadata() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fadd(qword_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), 9).unwrap();
            a.fld(qword_ptr(esi + 8)).unwrap();
            a.fstp(st0).unwrap();
        })
    });
    let mut at = initial();
    at.x87.push(adv_cpu_core::floating::fast::extended(1.0));
    compare(
        &code,
        &at,
        |m| {
            m.write(DATA, &(0.75 * f64::EPSILON).to_le_bytes()).unwrap();
            m.write(DATA + 8, &f64::NAN.to_le_bytes()).unwrap();
        },
        true,
    );
}

// spec: A64-OPT-6
#[test]
fn aligned_accesses_at_varying_addresses_test_their_alignment() {
    // A table of 16-byte entries indexed by loaded words, as skinning
    // loops read matrices.
    let code = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.shl(eax, 4).unwrap();
        a.movaps(xmm0, xmmword_ptr(ebx + eax)).unwrap();
        a.addps(xmm0, xmm0).unwrap();
        a.movups(xmmword_ptr(edi), xmm0).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 16).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.nop().unwrap();
    });
    let initialize = |m: &mut Memory| {
        m.write(DATA, &[2, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0])
            .unwrap();
        let table: Vec<u8> = (0..64u32)
            .flat_map(|n| (1.0f32 + n as f32).to_le_bytes())
            .collect();
        m.write(DATA + 0x200, &table).unwrap();
    };
    let mut at = initial();
    at.regs[3] = DATA + 0x200;
    let built = differential(&code, &at, initialize);
    assert_eq!(count(&built, |op| matches!(op, Op::Aligned { .. })), 1);
    // Off its alignment the form leaves before the access, which faults
    // on the ordinary path.
    at.regs[3] = DATA + 0x208;
    compare(&code, &at, initialize, true);
}

// spec: A64-OPT-2
#[test]
fn vectors_in_frame_slots_split_into_eight_byte_cells() {
    // A mask kept on the stack, as skinning loops keep theirs, and a
    // vector stored to a slot whose dwords read back on their own.
    let code = assemble(|a| {
        row(a, |a| {
            a.movaps(xmm7, xmmword_ptr(esp + 0x10)).unwrap();
            a.movups(xmm0, xmmword_ptr(esi)).unwrap();
            a.andps(xmm0, xmm7).unwrap();
            a.movups(xmmword_ptr(esp + 0x20), xmm0).unwrap();
            a.mov(eax, dword_ptr(esp + 0x2c)).unwrap();
            a.add(eax, dword_ptr(esp + 0x24)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.movups(xmm1, xmmword_ptr(esp + 0x20)).unwrap();
            a.movups(xmmword_ptr(edi + 4), xmm1).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        let data: Vec<u8> = (0..64u8).map(|n| n.wrapping_mul(37) | 1).collect();
        m.write(DATA, &data).unwrap();
        let mask: Vec<u8> = (0..16u8)
            .map(|n| if n % 3 == 0 { 0 } else { 0xf7 })
            .collect();
        m.write(FRAME + 0x10, &mask).unwrap();
    });
    // Only the row's vector comes from memory each iteration.
    assert_eq!(
        count(&built, |op| matches!(op, Op::Load { width: 16, .. })),
        1
    );
}

// spec: A64-OPT-3
#[test]
fn nested_inline_frames_restore_the_callers_base_pointer() {
    let code = assemble(|a| {
        let mut callee = a.create_label();
        let mut done = a.create_label();
        a.push(ebp).unwrap();
        a.mov(ebp, esp).unwrap();
        row(a, |a| {
            a.call(callee).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        });
        a.leave().unwrap();
        a.jmp(done).unwrap();
        a.set_label(&mut callee).unwrap();
        a.push(ebp).unwrap();
        a.mov(ebp, esp).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.leave().unwrap();
        a.ret().unwrap();
        a.set_label(&mut done).unwrap();
        a.nop().unwrap();
    });
    differential(&code, &initial(), |_| {});
}

fn rejected(code: &[u8], at: &CpuState) -> Reject {
    let unit = resident_unit(code);
    let proof = Proof::build(&unit.trace).expect("rejection fixture is an ordinary computation");
    match build(&unit, &proof, at) {
        Err(reason) => reason,
        Ok(_) => panic!("expected rejection"),
    }
}

// spec: A64-OPT-2, A64-OPT-3, A64-OPT-6
#[test]
fn rejects_unproved_modes_escaping_frames_and_unsupported_forms() {
    let arithmetic = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fmul(qword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    for control in [0x027e, 0x017f] {
        let mut at = initial();
        at.x87.control = control;
        assert!(matches!(rejected(&arithmetic, &at), Reject::Mode(_)));
    }
    let escape = assemble(|a| {
        row(a, |a| {
            a.mov(eax, esp).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    assert!(matches!(rejected(&escape, &initial()), Reject::Escape(_)));
    let empty = assemble(|a| {
        row(a, |a| {
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    assert!(matches!(rejected(&empty, &initial()), Reject::StaticX87(_)));
    let control = assemble(|a| {
        row(a, |a| {
            a.fldcw(word_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), 0).unwrap();
        })
    });
    assert!(matches!(rejected(&control, &initial()), Reject::Mode(_)));
    let sse = assemble(|a| {
        row(a, |a| {
            a.movq(xmm0, qword_ptr(esi)).unwrap();
            a.cmpps(xmm0, xmm1, 0).unwrap();
            a.movq(qword_ptr(edi), xmm0).unwrap();
        })
    });
    assert!(matches!(rejected(&sse, &initial()), Reject::Unsupported(_)));
    // SSE floating point needs MXCSR's default control, here truncating
    // rounding or unmasked precision.
    let convert = assemble(|a| {
        row(a, |a| {
            a.cvtsi2sd(xmm0, dword_ptr(esi)).unwrap();
            a.movsd_2(qword_ptr(edi), xmm0).unwrap();
        })
    });
    for mxcsr in [0x7fa0, 0x0f20] {
        let mut at = initial();
        at.mxcsr = mxcsr;
        assert!(matches!(rejected(&convert, &at), Reject::Mode(_)));
    }
}

// spec: A64F-FP-5, A64-OPT-6
#[test]
fn an_ordered_compare_of_a_quiet_nan_leaves_for_the_interpreter() {
    let code = |ordered: bool| {
        assemble(move |a| {
            row(a, |a| {
                let mut unordered = a.create_label();
                let mut done = a.create_label();
                a.movsd_2(xmm0, qword_ptr(esi)).unwrap();
                a.movsd_2(xmm1, qword_ptr(esi + 8)).unwrap();
                if ordered {
                    a.comisd(xmm0, xmm1).unwrap();
                } else {
                    a.ucomisd(xmm0, xmm1).unwrap();
                }
                a.jp(unordered).unwrap();
                a.mov(eax, 0).unwrap();
                a.jmp(done).unwrap();
                a.set_label(&mut unordered).unwrap();
                a.mov(eax, 1).unwrap();
                a.set_label(&mut done).unwrap();
                a.mov(dword_ptr(edi), eax).unwrap();
            })
        })
    };
    let mut at = initial();
    at.regs[1] = 1;
    for ordered in [false, true] {
        compare(
            &code(ordered),
            &at,
            |m| {
                m.write(DATA, &f64::NAN.to_le_bytes()).unwrap();
                m.write(DATA + 8, &1.0f64.to_le_bytes()).unwrap();
            },
            ordered,
        );
    }
}

// spec: A64-OPT-6
#[test]
fn a_failure_after_a_refunded_branch_keeps_retirement_exact() {
    let code = assemble(|a| {
        row(a, |a| {
            let mut cold = a.create_label();
            let mut done = a.create_label();
            a.mov(eax, dword_ptr(esi + 8)).unwrap();
            a.test(eax, eax).unwrap();
            a.jnz(cold).unwrap();
            a.xor(eax, eax).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.jmp(done).unwrap();
            a.set_label(&mut cold).unwrap();
            a.fld(qword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
            a.set_label(&mut done).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    compare(
        &code,
        &at,
        |m| {
            m.write(DATA, &f64::NAN.to_le_bytes()).unwrap();
            m.write(DATA + 8, &1u32.to_le_bytes()).unwrap();
        },
        true,
    );
}

// spec: A64-FLAG-3, A64-OPT-6
#[test]
fn loop_heads_take_unobserved_flags_from_entry() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    let built = differential(&code, &initial(), |_| {});
    let func = &built.func;
    let eflags = func
        .entry
        .iter()
        .position(|s| *s == Source::Eflags)
        .unwrap();
    let base = func.blocks[0].params[eflags];
    let mut splits = 0;
    for block in &func.blocks {
        for t in block.end.targets().filter(|t| t.charge > 0) {
            let head = func.blocks[t.block.0 as usize].head.unwrap();
            let Some(Location::Recipe(Recipe::Eflags(v))) =
                func.records[head.record.0 as usize].eflags
            else {
                panic!("a checkpoint record names its arrival's flags");
            };
            assert_ne!(v, base, "a checkpoint keeps the arrival's exact flags");
            splits += 1;
        }
    }
    assert!(splits > 0);

    // A shift by a constant writes ZF, so the first test reads nothing old.
    let shifted = assemble(|a| {
        let mut skip = a.create_label();
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.mov(edx, eax).unwrap();
            a.shr(edx, 24).unwrap();
            a.jz(skip).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.set_label(&mut skip).unwrap();
        })
    });
    differential(&shifted, &initial(), |_| {});

    // ADC reads the carry the previous iteration's ADD wrote.
    let carried = assemble(|a| {
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.adc(eax, 0).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    assert!(matches!(rejected(&carried, &initial()), Reject::Flags(_)));
}

// spec: A64-OPT-9
#[test]
fn resident_pointer_loop_keeps_its_fast_path_instruction_count() {
    let code = [0x8b, 0x36, 0x49, 0x75, 0xfb]; // mov esi,[esi]; dec ecx; jne CODE
    let mut unit = Unit::default();
    unit.build(
        &mut memory(&code),
        CODE,
        &[CODE + code.len() as u32],
        &|_, _| None,
        &|_| None,
        true,
    );
    let built = build_with(&unit, None, &initial(), &|_| false, &|_| false).unwrap();
    let lowered =
        super::super::back::lower_resident(&built.func, &built.assumed, &built.func.entry, false);
    assert_eq!((lowered.iteration_retired, lowered.iteration_words), (3, 8));
}

// spec: A64-OPT-2, A64-OPT-6
#[test]
fn x87_register_and_popping_arithmetic_forms() {
    for case in 0..6 {
        let code = assemble(|a| {
            row(a, |a| {
                a.fld(qword_ptr(esi)).unwrap();
                a.fld1().unwrap();
                a.fxch(st0, st1).unwrap();
                match case {
                    0 => a.fsubp(st1, st0).unwrap(),
                    1 => a.fsubrp(st1, st0).unwrap(),
                    2 => a.fdivp(st1, st0).unwrap(),
                    3 => a.fdivrp(st1, st0).unwrap(),
                    4 => a.fmulp(st1, st0).unwrap(),
                    _ => a.faddp(st1, st0).unwrap(),
                }
                a.fstp(qword_ptr(edi)).unwrap();
            })
        });
        let mut at = initial();
        at.regs[1] = 1;
        differential(&code, &at, |m| {
            m.write(DATA, &1.25f64.to_le_bytes()).unwrap();
        });
    }
    let code = assemble(|a| {
        row(a, |a| {
            a.fldz().unwrap();
            a.fld(st0).unwrap();
            a.fst(st1).unwrap();
            a.fstp(st0).unwrap();
            a.fchs().unwrap();
            a.fabs().unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    differential(&code, &initial(), |_| {});
}

// spec: A64-OPT-2, A64-OPT-3
#[test]
fn wide_integer_truncation_and_exact_fild64() {
    let code = assemble(|a| {
        row(a, |a| {
            a.fnstcw(word_ptr(esp - 16)).unwrap();
            a.mov(word_ptr(esp - 14), 0x0e7f).unwrap();
            a.fldcw(word_ptr(esp - 14)).unwrap();
            a.fild(qword_ptr(esi)).unwrap();
            a.fistp(qword_ptr(esp - 8)).unwrap();
            a.fldcw(word_ptr(esp - 16)).unwrap();
            a.fild(qword_ptr(esp - 8)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    differential(&code, &at, |m| {
        m.write(DATA, &(-1234567890123i64).to_le_bytes()).unwrap();
    });
    compare(
        &code,
        &at,
        |m| {
            m.write(DATA, &(i64::MAX - 2).to_le_bytes()).unwrap();
        },
        true,
    );
}

// spec: A64-OPT-2, A64-OPT-6
#[test]
fn narrow_integer_forms_and_two_operand_product() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(al, byte_ptr(esi)).unwrap();
            a.add(al, 17).unwrap();
            a.sub(ah, 3).unwrap();
            a.not(ah).unwrap();
            a.adc(eax, 0).unwrap();
            a.and(ax, 0x7fff).unwrap();
            a.or(ah, 0x20).unwrap();
            a.xor(al, 0x55).unwrap();
            a.movsx(eax, ax).unwrap();
            a.movzx(edx, al).unwrap();
            a.imul_2(eax, edx).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.not(word_ptr(edi)).unwrap();
        })
    });
    differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();
    });
}

// spec: A64-OPT-5, A64-OPT-6
#[test]
fn a_memory_fault_recovers_the_last_store_boundary() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(dword_ptr(edi), 13).unwrap();
            a.fld(qword_ptr(esi)).unwrap();
            a.fstp(st0).unwrap();
        })
    });
    let mut at = initial();
    at.regs[6] = 0x50000;
    compare(&code, &at, |_| {}, true);
}

// spec: A64-OPT-6
#[test]
fn a_failure_after_a_grouped_store_resumes_with_the_registers_it_reads() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.add(ebx, eax).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            // Grouping moves the store past these, but a failure after it
            // runs them again from its record.
            a.mov(edx, ebx).unwrap();
            a.mov(ebx, 5).unwrap();
            a.mov(eax, edx).unwrap();
            a.cdq().unwrap();
            a.idiv(dword_ptr(esi + 4)).unwrap();
            a.mov(dword_ptr(edi + 4), eax).unwrap();
        })
    });
    compare(
        &code,
        &initial(),
        |m| m.write(DATA, &[9, 0, 0, 0, 0, 0, 0, 0]).unwrap(),
        true,
    );
}

// spec: A64-OPT-6
#[test]
fn worker_loop_checkpoints_record_changed_registers() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    let built = differential(&code, &initial(), |_| {});
    let func = &built.func;
    let head = func.blocks[1..]
        .iter()
        .filter_map(|b| b.head)
        .map(|h| &func.records[h.record.0 as usize])
        .find(|r| r.eip == u64::from(CODE))
        .expect("loop head");
    assert!(head.regs[0].is_some(), "a recalled worker exposes EAX");
    assert_eq!(head.regs[3], None, "EBX keeps its entry value");
    assert!(head.regs[1].is_some(), "ECX counts the rows");
    assert!(head.xmm.iter().all(Option::is_none));
}

// spec: A64-OPT-2
#[test]
fn masks_of_narrow_loads_and_self_tests_fold_away() {
    let code = assemble(|a| {
        row(a, |a| {
            a.movzx(eax, byte_ptr(esi)).unwrap();
            a.and(eax, 0xff).unwrap();
            a.movzx(edx, al).unwrap();
            a.add(edx, eax).unwrap();
            a.test(edx, edx).unwrap();
            a.mov(dword_ptr(edi), edx).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &[0x81, 0, 0, 0, 0xff, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();
    });
    let masks = count(&built, |op| {
        matches!(
            op,
            Op::Int(IntOp::And, ..) | Op::IntUnary(IntUnary::ZeroExtend8, _)
        )
    });
    assert_eq!(
        masks, 0,
        "a byte load clears the upper bits; TEST of one register ANDs nothing"
    );
}

// spec: A64-OPT-3
#[test]
fn a_frame_dword_accessed_whole_stays_one_value() {
    let code = assemble(|a| {
        a.mov(dword_ptr(esp - 8), 5).unwrap();
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.add(dword_ptr(esp - 8), eax).unwrap();
            a.mov(edx, dword_ptr(esp - 8)).unwrap();
            a.mov(dword_ptr(edi), edx).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();
    });
    let shifts = count(&built, |op| {
        matches!(op, Op::Int(IntOp::Shl | IntOp::Shr | IntOp::Or, ..))
    });
    assert_eq!(shifts, 0, "no byte splitting or reassembly");
}

// spec: A64-OPT-6
#[test]
fn a_refused_instruction_on_a_cold_path_leaves_there() {
    let code = assemble(|a| {
        let mut cold = a.create_label();
        let mut back = a.create_label();
        let mut done = a.create_label();
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.test(eax, eax).unwrap();
            a.js(cold).unwrap();
            a.set_label(&mut back).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        });
        a.jmp(done).unwrap();
        a.set_label(&mut cold).unwrap();
        a.cmpps(xmm0, xmm1, 0).unwrap();
        a.jmp(back).unwrap();
        a.set_label(&mut done).unwrap();
        a.nop().unwrap();
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();
    });
    assert_eq!(built.cuts, 1);
    // A negative value takes the cold path, and the form leaves exactly at
    // the refused instruction.
    differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 0xfe, 0xff, 0xff, 0xff, 3, 0, 0, 0])
            .unwrap();
    });
}

// spec: A64-FLAG-3, A64-OPT-6
#[test]
fn nested_loop_heads_take_unobserved_flags_from_entry() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(edx, 2).unwrap();
            let mut inner = a.create_label();
            a.set_label(&mut inner).unwrap();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.add(esi, 4).unwrap();
            a.add(edi, 4).unwrap();
            a.dec(edx).unwrap();
            a.jne(inner).unwrap();
        })
    });
    differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])
            .unwrap();
    });
}

// spec: A64-OPT-2
#[test]
fn displacements_go_where_immediates_encode() {
    let code = assemble(|a| {
        row(a, |a| {
            a.mov(eax, dword_ptr(esi + 4)).unwrap();
            a.mov(dword_ptr(edi - 4), eax).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0])
            .unwrap();
    });
    let defs: BTreeMap<Value, Op> = built
        .func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|&(r, op)| Some((r?, op)))
        .collect();
    let left = count(
        &built,
        |op| matches!(op, Op::Int(_, a, _) if matches!(defs.get(a), Some(Op::Constant(..)))),
    );
    assert_eq!(left, 0, "a constant operand is the right one");
}

// spec: A64-OPT-2
#[test]
fn loads_on_side_paths_stay_in_the_loop() {
    let code = assemble(|a| {
        let mut skip = a.create_label();
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.test(eax, eax).unwrap();
            a.js(skip).unwrap();
            a.add(eax, dword_ptr(ebp)).unwrap();
            a.set_label(&mut skip).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 0xfe, 0xff, 0xff, 0xff, 3, 0, 0, 0])
            .unwrap();
        m.write(DATA + 128, &[5, 0, 0, 0]).unwrap();
    });
    assert!(
        !built.func.blocks[0]
            .insts
            .iter()
            .any(|(_, op)| matches!(op, Op::Load { .. })),
        "a load that not every iteration runs is not hoisted"
    );
}

// spec: A64-OPT-3, A64-OPT-4
#[test]
fn a_binary64_stored_on_one_path_stays_f64_past_the_merge() {
    let code = assemble(|a| {
        let mut skip = a.create_label();
        row(a, |a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.test(eax, eax).unwrap();
            a.js(skip).unwrap();
            a.fild(dword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(esp - 8)).unwrap();
            a.set_label(&mut skip).unwrap();
            a.fld(qword_ptr(esp - 8)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 0xfe, 0xff, 0xff, 0xff, 3, 0, 0, 0])
            .unwrap();
        m.write(FRAME - 8, &1.5f64.to_le_bytes()).unwrap();
    });
    // The merge holds the cell as F64; only entry reads its bits.
    assert!(
        built.func.blocks[1..]
            .iter()
            .flat_map(|b| &b.params)
            .all(|&p| built.func.ty(p) != Type::I64)
    );
    // Not every arrival stored it, so the load after the merge checks.
    assert_eq!(count(&built, |op| matches!(op, Op::X87Load { .. })), 1);
}

// spec: A64-OPT-3
#[test]
fn a_loop_short_of_registers_commits_cells_it_does_not_read_on() {
    let code = assemble(|a| {
        row(a, |a| {
            // A division may raise, which reads every frame cell.
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.cdq().unwrap();
            a.mov(ebx, 11).unwrap();
            a.idiv(ebx).unwrap();
            for k in 0..24u32 {
                a.mov(dword_ptr(esp - 8 - 4 * k as i32), eax).unwrap();
                a.add(eax, k + 1).unwrap();
            }
            a.add(dword_ptr(esp - 4), eax).unwrap();
            a.mov(eax, dword_ptr(esp - 28)).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    let built = differential(&code, &initial(), |m| {
        m.write(DATA, &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();
        m.write(FRAME - 4, &[9, 0, 0, 0]).unwrap();
    });
    // Offsets count from the lowest cell, at ESP - 100.
    let commits: Vec<i32> = built
        .func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|(_, op)| match *op {
            Op::FrameStore { offset, .. } => Some(offset),
            _ => None,
        })
        .collect();
    assert_eq!(
        commits.len(),
        24,
        "each cell written and not read on commits once"
    );
    assert!(!commits.contains(&96), "the running sum stays a value");
}

/// Builds the optimized form of the unit at an entry of a PE image and
/// prints the instruction the front end refuses, if any:
/// `ADV_OPT_PROBE=<image>:<hex entry>`. Faster than a run per refusal.
#[test]
#[ignore = "needs ADV_OPT_PROBE"]
fn probe_an_image_unit() {
    let spec = std::env::var("ADV_OPT_PROBE").expect("ADV_OPT_PROBE=<image>:<hex entry>");
    let (path, entry) = spec.rsplit_once(':').unwrap();
    let entry = u32::from_str_radix(entry.trim_start_matches("0x"), 16).unwrap();
    let image = std::fs::read(path).unwrap();
    let word = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
    let half = |at: usize| u16::from_le_bytes(image[at..at + 2].try_into().unwrap());
    let pe = word(0x3c) as usize;
    let optional = pe + 24;
    let base = word(optional + 28);
    let size = word(optional + 56) as usize;
    let mut memory = Memory::new(base, size).unwrap();
    memory.protect(base, size, 3).unwrap();
    let mut section = optional + usize::from(half(pe + 20));
    let mut executable = Vec::new();
    for _ in 0..half(pe + 6) {
        let (virtual_size, address) = (word(section + 8), word(section + 12));
        let (raw_size, raw) = (word(section + 16) as usize, word(section + 20) as usize);
        let bytes = &image[raw..raw + raw_size.min(virtual_size as usize)];
        memory.write(base + address, bytes).unwrap();
        if word(section + 36) & 0x2000_0000 != 0 {
            executable.push((base + address, virtual_size as usize));
        }
        section += 40;
    }
    for (address, len) in executable {
        memory
            .protect(address, len.next_multiple_of(4096), 5)
            .unwrap();
    }
    let mut unit = Unit::default();
    unit.build(&mut memory, entry, &[], &|_, _| None, &|_| None, true);
    let mut proof = Proof::build(&unit.trace).expect("a computation proof");
    proof.prove_split(&unit.trace, |pc, len| {
        let mut bytes = [0; 15];
        let bytes = bytes.get_mut(..len as usize)?;
        memory.read_into(pc, bytes).ok()?;
        crate::translate::front::summary::from_bytes(bytes, pc)
    });
    let mut at = initial();
    at.x87.control = 0x27f;
    at.x87.tag = 0xffff;
    at.regs[ESP as usize] = 0x0019_f000;
    println!(
        "{} trace instructions, primary {}, {} merges",
        unit.trace.len(),
        unit.trace.primary,
        unit.trace.merge.iter().filter(|&&m| m).count()
    );
    if std::env::var_os("ADV_OPT_DEBUG").is_some() {
        for (i, inst) in unit.trace.insts.iter().enumerate() {
            let next = match inst.next {
                crate::translate::front::trace::Next::Edge(e) => Some(e),
                _ => None,
            };
            for e in [next, inst.taken].into_iter().flatten() {
                if let crate::translate::front::trace::Edge::Internal(t) = e
                    && t <= i
                {
                    println!(
                        "backedge {i} ({:#x}) -> {t} ({:#x})",
                        inst.pc, unit.trace.insts[t].pc
                    );
                }
            }
        }
    }
    match build(&unit, &proof, &at) {
        Ok(built) if std::env::var_os("ADV_OPT_DEBUG").is_some() => {
            let lowered = super::super::back::lower(&built.func);
            println!(
                "lowered: {} words, {} spill cells",
                lowered.words.len(),
                lowered.spill_cells
            );
        }
        Ok(built) => println!(
            "built: {} blocks, {} heads, {} operations, {} validations, {} cuts",
            built.func.blocks.len(),
            built
                .func
                .blocks
                .iter()
                .filter(|b| b.head.is_some())
                .count(),
            built
                .func
                .blocks
                .iter()
                .map(|b| b.insts.len())
                .sum::<usize>(),
            built
                .func
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .filter(|(_, op)| matches!(op, Op::Validate))
                .count(),
            built.cuts
        ),
        Err(reject) => {
            if let Some(at) = reject.index() {
                for (i, inst) in unit.trace.insts.iter().enumerate() {
                    let into = |e: Option<crate::translate::front::trace::Edge>| matches!(e, Some(crate::translate::front::trace::Edge::Internal(t)) if t == at);
                    let fall = match inst.next {
                        crate::translate::front::trace::Next::Fall => {
                            Some(crate::translate::front::trace::Edge::Internal(i + 1))
                        }
                        crate::translate::front::trace::Next::Edge(e) => Some(e),
                        _ => None,
                    };
                    if i.abs_diff(at) < 6 || into(fall) || into(inst.taken) {
                        println!(
                            "{i:4} {:#x} {:?} next {:?} taken {:?} live_in {:?} observe_in {:?}",
                            inst.pc,
                            inst.op,
                            inst.next,
                            inst.taken,
                            unit.trace.live_in[i],
                            unit.trace.observe_in[i]
                        );
                    }
                }
            }
            let inst = reject.index().map(|i| unit.trace.insts[i]);
            println!(
                "{reject:?} at {:#x}: {:?}",
                inst.map_or(0, |i| i.pc),
                inst.map(|i| i.op)
            );
        }
    }
}

// spec: A64-TR-9, A64-OPT-2
#[test]
fn a_guarded_blend_with_counters_at_a_frame_pointer() {
    const TABLE: i32 = DATA as i32 + 0x8000;
    const BASE: u32 = FRAME + 0x40;
    // Rows of pixels: transparent ones are skipped, opaque ones copied and
    // the rest blended through a table. The pixel count lives in ESI and at
    // [ebp+0xc], and a guard skips rows without pixels.
    let code = assemble(|a| {
        let (mut row, mut pixel, mut skip, mut store, mut tail, mut blend) = (
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
            a.create_label(),
        );
        a.set_label(&mut row).unwrap();
        a.test(ecx, ecx).unwrap();
        a.jle(tail).unwrap();
        a.mov(esi, ecx).unwrap();
        a.mov(dword_ptr(ebp + 0xc), ecx).unwrap();
        a.set_label(&mut pixel).unwrap();
        a.mov(dl, byte_ptr(eax + 3)).unwrap();
        a.test(dl, dl).unwrap();
        a.je(skip).unwrap();
        a.cmp(dl, 0xff).unwrap();
        a.jne(blend).unwrap();
        a.movzx(ecx, byte_ptr(eax)).unwrap();
        a.mov(byte_ptr(ebx), cl).unwrap();
        a.movzx(ecx, byte_ptr(eax + 2)).unwrap();
        a.jmp(store).unwrap();
        a.set_label(&mut blend).unwrap();
        a.movzx(esi, dl).unwrap();
        a.shl(esi, 8).unwrap();
        a.movzx(ecx, byte_ptr(ebx)).unwrap();
        a.movzx(ecx, byte_ptr(ecx + esi + TABLE)).unwrap();
        a.mov(byte_ptr(ebx), cl).unwrap();
        a.movzx(ecx, byte_ptr(eax + 2)).unwrap();
        a.mov(esi, dword_ptr(ebp + 0xc)).unwrap();
        a.set_label(&mut store).unwrap();
        a.mov(byte_ptr(ebx + 2), cl).unwrap();
        a.set_label(&mut skip).unwrap();
        a.add(ebx, 4).unwrap();
        a.add(eax, 4).unwrap();
        a.dec(esi).unwrap();
        a.mov(dword_ptr(ebp + 0xc), esi).unwrap();
        a.jne(pixel).unwrap();
        a.mov(edx, dword_ptr(ebp - 4)).unwrap();
        a.set_label(&mut tail).unwrap();
        a.mov(ecx, dword_ptr(ebp + 0x18)).unwrap();
        a.sub(ecx, edx).unwrap();
        a.add(ebx, ecx).unwrap();
        a.mov(ecx, dword_ptr(ebp + 0x1c)).unwrap();
        a.sub(ecx, edx).unwrap();
        a.add(eax, ecx).unwrap();
        a.dec(dword_ptr(ebp + 0x14)).unwrap();
        a.mov(ecx, dword_ptr(ebp + 0x10)).unwrap();
        a.jne(row).unwrap();
    });
    let mut at = initial();
    at.regs = [DATA, 4, 0, DATA + 0x800, FRAME, BASE, 0, 0];
    differential(&code, &at, |m| {
        for (i, alpha) in [0u8, 0xff, 0x80, 0x40].repeat(3).into_iter().enumerate() {
            let src = DATA + (i as u32 / 4) * 0x100 + (i as u32 % 4) * 4;
            m.write(src, &[i as u8 + 1, 0x20, i as u8 + 0x30, alpha])
                .unwrap();
        }
        let table: Vec<u8> = (0..0x1_0000u32).map(|i| ((i * 7) >> 3) as u8).collect();
        m.write(TABLE as u32, &table).unwrap();
        m.write(DATA + 0x800, &[0x55; 0x300]).unwrap();
        for (offset, value) in [
            (-4, 16u32),
            (0x10, 4),
            (0x14, 3),
            (0x18, 0x100),
            (0x1c, 0x100),
        ] {
            m.write(BASE.wrapping_add_signed(offset), &value.to_le_bytes())
                .unwrap();
        }
    });
}

// spec: A64-TR-9, A64-OPT-2
#[test]
fn rows_whose_loop_branches_back_to_the_pixel_loop_head() {
    const BASE: u32 = FRAME + 0x80;
    // The row loop resets the pixel count from a frame slot and branches
    // straight back to the pixel loop's head; transparent pixels are kept.
    let code = assemble(|a| {
        let (mut pixel, mut skip) = (a.create_label(), a.create_label());
        a.set_label(&mut pixel).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.test(eax, 0xff00_0000u32 as i32).unwrap();
        a.je(skip).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.set_label(&mut skip).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(pixel).unwrap();
        a.add(edi, dword_ptr(ebp - 0x5c)).unwrap();
        a.add(esi, dword_ptr(ebp - 0x54)).unwrap();
        a.mov(ecx, dword_ptr(ebp - 0x4c)).unwrap();
        a.dec(edx).unwrap();
        a.jne(pixel).unwrap();
    });
    let mut at = initial();
    at.regs = [0, 4, 3, 0, FRAME, BASE, DATA, DATA + 0x800];
    differential(&code, &at, |m| {
        for i in 0..12u32 {
            let src = DATA + (i / 4) * 0x100 + (i % 4) * 4;
            let alpha = [0u8, 0xff, 0x80, 0][i as usize % 4];
            m.write(src, &[i as u8 + 1, 0x20, 0x30, alpha]).unwrap();
        }
        m.write(DATA + 0x800, &[0x55; 0x300]).unwrap();
        for (offset, value) in [(-0x4c, 4u32), (-0x54, 0xf0), (-0x5c, 0xf0)] {
            m.write(BASE.wrapping_add_signed(offset), &value.to_le_bytes())
                .unwrap();
        }
    });
}

// spec: A64-OPT-1, A64-OPT-6, A64F-FP-4
#[test]
fn mmx_moves_emms_and_alias_exponents_recover_at_every_boundary() {
    let seeded = || {
        let mut at = initial();
        at.x87.status = 5 << 11;
        at.x87.tag = 0x5555;
        at.x87.regs = std::array::from_fn(|n| {
            adv_cpu_core::X87Register::from_parts(0x11223344_55667788 ^ n as u64, 0x3fff)
        });
        at.refresh_mmx();
        at
    };

    // Straight-line and loop with movd/movq/movq2dq/movdq2q/emms: mm2 is read-only
    // (must keep 0x3fff exponent), mm0 is written (must get 0xffff), and emms
    // sets tags to 0xffff while keeping TOP = 0.
    let loop_code = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.movq(mm0, qword_ptr(esi)).unwrap();
        a.movq2dq(xmm0, mm2).unwrap();
        a.movdq2q(mm1, xmm0).unwrap();
        a.movq(qword_ptr(edi), mm0).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
        a.emms().unwrap();
    });
    let mut at = seeded();
    at.regs[1] = 4;
    differential(&loop_code, &at, |m| {
        for i in 0..8u32 {
            m.write(
                DATA + i * 8,
                &(0x01020304_05060708u64 + u64::from(i)).to_le_bytes(),
            )
            .unwrap();
        }
    });

    // Fault on iteration 1 before any MMX write (load fault): TOP=5, tag=0x5555,
    // and mm0's exponent must remain 0x3fff. Fault on iteration 2 after iter 1
    // wrote mm0/mm1: mm0/mm1 must have exponent 0xffff, TOP=0, tag=0, while mm2 keeps 0x3fff.
    let fault_loop = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.movq(mm0, qword_ptr(esi)).unwrap();
        a.movq(mm1, mm2).unwrap();
        a.movq(qword_ptr(edi), mm0).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
        a.emms().unwrap();
    });
    at.regs[1] = 3;
    at.regs[6] = DATA + 0x20000;
    compare(&fault_loop, &at, |_| {}, true);

    at.regs[1] = 3;
    at.regs[6] = DATA + 0x20000 - 8;
    compare(&fault_loop, &at, |_| {}, true);

    // Conditional MMX write inside a loop: only taken iterations mark mm3 written.
    let cond_code = assemble(|a| {
        let (mut head, mut skip) = (a.create_label(), a.create_label());
        a.set_label(&mut head).unwrap();
        a.test(ecx, 1).unwrap();
        a.jnz(skip).unwrap();
        a.movd(mm3, dword_ptr(esi)).unwrap();
        a.movd(dword_ptr(edi), mm3).unwrap();
        a.set_label(&mut skip).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jnz(head).unwrap();
    });
    for count in [1u32, 2, 3] {
        let mut at = seeded();
        at.regs[1] = count;
        differential(&cond_code, &at, |m| {
            m.write(DATA, &[0xaa; 64]).unwrap();
        });
    }
}

// spec: A64-OPT-1, A64F-FP-4
#[test]
fn mmx_rejects_and_denies_admission_when_x87_exception_pending() {
    let code = assemble(|a| {
        row(a, |a| {
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.movq(qword_ptr(edi), mm0).unwrap();
        });
    });
    let mut pending = initial();
    pending.x87.status = 0x80;
    assert!(matches!(rejected(&code, &pending), Reject::Mode(_)));

    let clean = initial();
    let (_, _, built) = built(&code, &clean);
    assert!(built.assumed.mmx);
    let mem = memory(&code);
    assert!(
        super::super::admit(&built.func.entry, &built.assumed, &pending, |addr, w| {
            let mut b = [0u8; 8];
            mem.read_into(addr, &mut b[..w as usize]).unwrap();
            u64::from_le_bytes(b)
        })
        .is_none()
    );
    assert!(
        super::super::admit(&built.func.entry, &built.assumed, &clean, |addr, w| {
            let mut b = [0u8; 8];
            mem.read_into(addr, &mut b[..w as usize]).unwrap();
            u64::from_le_bytes(b)
        })
        .is_some()
    );
}

// spec: A64-OPT-1, A64-OPT-6
#[test]
fn mmx_and_xmm_packed_integer_ops_lower_and_match_interpreter() {
    let code = assemble(|a| {
        row(a, |a| {
            // MMX packed-integer suite (width 8 / 4).
            a.movd(mm0, dword_ptr(esi)).unwrap();
            a.movd(eax, mm0).unwrap();
            a.movq(mm1, qword_ptr(esi)).unwrap();
            a.movq(mm2, qword_ptr(edi)).unwrap();
            a.punpcklbw(mm0, mm2).unwrap();
            a.punpckhbw(mm1, mm2).unwrap();
            a.punpcklwd(mm0, mm2).unwrap();
            a.punpckhwd(mm1, mm2).unwrap();
            a.punpckldq(mm0, mm2).unwrap();
            a.punpckhdq(mm1, mm2).unwrap();
            a.paddb(mm0, mm1).unwrap();
            a.paddw(mm0, mm2).unwrap();
            a.paddd(mm0, mm1).unwrap();
            a.paddq(mm0, mm2).unwrap();
            a.psubb(mm0, mm2).unwrap();
            a.psubw(mm0, mm1).unwrap();
            a.psubd(mm0, mm2).unwrap();
            a.psubq(mm0, mm1).unwrap();
            a.paddsb(mm0, mm2).unwrap();
            a.paddsw(mm0, mm1).unwrap();
            a.paddusb(mm0, mm2).unwrap();
            a.paddusw(mm0, mm1).unwrap();
            a.psubsb(mm0, mm2).unwrap();
            a.psubsw(mm0, mm1).unwrap();
            a.psubusb(mm0, mm2).unwrap();
            a.psubusw(mm0, mm1).unwrap();
            a.pmullw(mm0, mm2).unwrap();
            a.pmulhw(mm0, mm2).unwrap();
            a.pmulhuw(mm0, mm1).unwrap();
            a.pmaddwd(mm0, mm2).unwrap();
            a.pminsw(mm0, mm1).unwrap();
            a.pmaxsw(mm0, mm2).unwrap();
            a.pminub(mm0, mm1).unwrap();
            a.pmaxub(mm0, mm2).unwrap();
            a.pavgb(mm0, mm2).unwrap();
            a.pavgw(mm0, mm1).unwrap();
            a.psllw(mm0, 3).unwrap();
            a.pslld(mm0, 5).unwrap();
            a.psllq(mm0, 9).unwrap();
            a.psrlw(mm0, 2).unwrap();
            a.psrld(mm0, 4).unwrap();
            a.psrlq(mm0, 7).unwrap();
            a.psraw(mm0, 1).unwrap();
            a.psrad(mm0, 3).unwrap();
            a.psllw(mm0, mm3).unwrap();
            a.pslld(mm0, mm3).unwrap();
            a.psllq(mm0, mm3).unwrap();
            a.psrlw(mm0, mm3).unwrap();
            a.psrld(mm0, mm3).unwrap();
            a.psrlq(mm0, mm3).unwrap();
            a.psraw(mm0, mm3).unwrap();
            a.psrad(mm0, mm3).unwrap();
            a.pand(mm0, mm2).unwrap();
            a.por(mm0, mm1).unwrap();
            a.pxor(mm0, mm3).unwrap();
            a.pandn(mm0, mm2).unwrap();
            a.pcmpeqb(mm1, mm2).unwrap();
            a.pcmpeqw(mm0, mm1).unwrap();
            a.pcmpeqd(mm0, mm2).unwrap();
            a.pcmpgtb(mm1, mm2).unwrap();
            a.pcmpgtw(mm0, mm1).unwrap();
            a.pcmpgtd(mm0, mm2).unwrap();
            a.packsswb(mm0, mm1).unwrap();
            a.packssdw(mm0, mm2).unwrap();
            a.packuswb(mm0, mm1).unwrap();
            a.movd(dword_ptr(edi), mm0).unwrap();
            a.movq(qword_ptr(edi), mm0).unwrap();

            // XMM packed-integer suite (128-bit lanes).
            a.movd(xmm0, eax).unwrap();
            a.movq(xmm1, qword_ptr(esi)).unwrap();
            a.movdqu(xmm2, xmmword_ptr(edi)).unwrap();
            a.punpcklbw(xmm0, xmm2).unwrap();
            a.punpckhbw(xmm1, xmm2).unwrap();
            a.punpcklwd(xmm0, xmm2).unwrap();
            a.punpckhwd(xmm1, xmm2).unwrap();
            a.punpckldq(xmm0, xmm2).unwrap();
            a.punpckhdq(xmm1, xmm2).unwrap();
            a.punpcklqdq(xmm0, xmm2).unwrap();
            a.punpckhqdq(xmm1, xmm2).unwrap();
            a.paddb(xmm0, xmm1).unwrap();
            a.paddw(xmm0, xmm2).unwrap();
            a.paddd(xmm0, xmm1).unwrap();
            a.paddq(xmm0, xmm2).unwrap();
            a.psubusb(xmm0, xmm2).unwrap();
            a.psubusw(xmm0, xmm1).unwrap();
            a.pmullw(xmm0, xmm2).unwrap();
            a.pmulhw(xmm0, xmm2).unwrap();
            a.pmulhuw(xmm0, xmm1).unwrap();
            a.pmaddwd(xmm0, xmm2).unwrap();
            a.pminsw(xmm0, xmm1).unwrap();
            a.pmaxub(xmm0, xmm2).unwrap();
            a.pavgb(xmm0, xmm2).unwrap();
            a.pavgw(xmm0, xmm1).unwrap();
            a.psllw(xmm0, 3).unwrap();
            a.psrlq(xmm0, 17).unwrap();
            a.psrad(xmm0, 5).unwrap();
            a.psllw(xmm0, xmm3).unwrap();
            a.psrlq(xmm0, xmm3).unwrap();
            a.psrad(xmm0, xmm3).unwrap();
            a.pand(xmm0, xmm2).unwrap();
            a.pandn(xmm0, xmm2).unwrap();
            a.pcmpeqb(xmm1, xmm2).unwrap();
            a.pcmpgtw(xmm0, xmm1).unwrap();
            a.packsswb(xmm0, xmm1).unwrap();
            a.packssdw(xmm0, xmm2).unwrap();
            a.packuswb(xmm0, xmm1).unwrap();
            a.movdqu(xmmword_ptr(edi + 16), xmm0).unwrap();
            a.emms().unwrap();
        });
    });
    let mut at = initial();
    at.regs[1] = 4;
    at.regs[6] = DATA + 0x100;
    at.regs[7] = DATA + 0x200;
    at.x87.regs[3] = adv_cpu_core::X87Register::from_parts(33, 0xffff);
    at.refresh_mmx();
    at.xmm[3] = 5u128.to_le_bytes();
    let built = differential(&code, &at, |mem| {
        for i in 0..64u32 {
            let v = i.wrapping_mul(0x1357_2469).wrapping_add(0x80ff_7f01);
            mem.write(DATA + 0x100 + i * 4, &v.to_le_bytes()).unwrap();
            mem.write(DATA + 0x200 + i * 4, &(!v).to_le_bytes())
                .unwrap();
        }
    });
    assert!(built.assumed.mmx);
}

// spec: A64-OPT-1, A64-OPT-3, A64-OPT-6
#[test]
fn mmx_pixel_blend_loop_builds_and_recovers_every_fault() {
    let code = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.movd(mm0, dword_ptr(esi)).unwrap();
        a.movd(mm1, dword_ptr(edi)).unwrap();
        a.punpcklbw(mm0, mm7).unwrap();
        a.punpcklbw(mm1, mm7).unwrap();
        a.pmullw(mm0, mm6).unwrap();
        a.psrlw(mm0, 8).unwrap();
        a.paddw(mm0, mm1).unwrap();
        a.packuswb(mm0, mm7).unwrap();
        a.movd(dword_ptr(edi), mm0).unwrap();
        a.add(esi, 4).unwrap();
        a.add(edi, 4).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.emms().unwrap();
    });
    let mut at = initial();
    at.x87.status = 5 << 11;
    at.x87.tag = 0x1234;
    at.x87.regs = std::array::from_fn(|n| {
        adv_cpu_core::X87Register::from_parts(
            if n == 7 { 0 } else { 0x0040_0040_0040_0040 },
            0x3fff,
        )
    });
    at.refresh_mmx();
    at.regs[1] = 8;
    at.regs[6] = DATA + 0x100;
    at.regs[7] = DATA + 0x200;
    at.mmx[6] = 0x0040_0040_0040_0040;
    at.mmx[7] = 0;
    let built = differential(&code, &at, |mem| {
        for i in 0..8u32 {
            mem.write(DATA + 0x100 + i * 4, &(i * 0x1122_3344).to_le_bytes())
                .unwrap();
            mem.write(
                DATA + 0x200 + i * 4,
                &(i * 0x0102_0304 + 0x1020_3040).to_le_bytes(),
            )
            .unwrap();
        }
    });
    assert!(built.assumed.mmx);
    // Fault on iteration 1 (before any MMX op) and on iteration 3 (after MMX ops).
    for unmapped_iter in [0u32, 2] {
        at.regs[1] = 4;
        at.regs[6] = DATA + 0x20000 - unmapped_iter * 4;
        at.regs[7] = DATA + 0x200;
        compare(
            &code,
            &at,
            |mem| {
                for i in 0..unmapped_iter {
                    mem.write(
                        DATA + 0x20000 - (unmapped_iter - i) * 4,
                        &0x4080_c0ffu32.to_le_bytes(),
                    )
                    .unwrap();
                    mem.write(DATA + 0x200 + i * 4, &0x1020_3040u32.to_le_bytes())
                        .unwrap();
                }
            },
            true,
        );
    }
}

// spec: A64-OPT-1, A64-OPT-6
#[test]
fn mmx_and_xmm_shuffles_extract_insert_masks_match_interpreter() {
    let code = assemble(|a| {
        row(a, |a| {
            a.movq(mm0, qword_ptr(esi)).unwrap();
            a.movq(mm1, qword_ptr(edi)).unwrap();
            a.pshufw(mm2, mm0, 0x1b).unwrap();
            a.pshufw(mm3, mm1, 0xaa).unwrap();
            a.pinsrw(mm2, eax, 2).unwrap();
            a.pinsrw(mm3, word_ptr(esi + 2), 3).unwrap();
            a.pextrw(eax, mm2, 1).unwrap();
            a.pmuludq(mm2, mm3).unwrap();
            a.psadbw(mm2, mm1).unwrap();
            a.pmovmskb(ebx, mm3).unwrap();
            a.add(eax, ebx).unwrap();
            a.movq(qword_ptr(edi), mm2).unwrap();

            a.movdqu(xmm0, xmmword_ptr(esi)).unwrap();
            a.movdqu(xmm1, xmmword_ptr(edi)).unwrap();
            a.pshufd(xmm2, xmm0, 0x4e).unwrap();
            a.pshuflw(xmm2, xmm2, 0xd8).unwrap();
            a.pshufhw(xmm2, xmm2, 0x93).unwrap();
            a.shufps(xmm2, xmm1, 0xe4).unwrap();
            a.shufpd(xmm2, xmm0, 2).unwrap();
            a.pinsrw(xmm2, eax, 5).unwrap();
            a.pinsrw(xmm3, word_ptr(esi + 4), 6).unwrap();
            a.pextrw(edx, xmm2, 5).unwrap();
            a.pmuludq(xmm2, xmm3).unwrap();
            a.psadbw(xmm2, xmm1).unwrap();
            a.pslldq(xmm2, 3).unwrap();
            a.psrldq(xmm2, 1).unwrap();
            a.movss(xmm2, xmm0).unwrap();
            a.movsd_2(xmm2, xmm1).unwrap();
            a.movlps(xmm2, qword_ptr(esi)).unwrap();
            a.movhps(xmm2, qword_ptr(edi)).unwrap();
            a.movlps(qword_ptr(edi + 16), xmm2).unwrap();
            a.movhps(qword_ptr(edi + 24), xmm2).unwrap();
            a.movlhps(xmm2, xmm0).unwrap();
            a.movhlps(xmm2, xmm1).unwrap();
            a.pmovmskb(ebp, xmm2).unwrap();
            a.movmskps(ebx, xmm2).unwrap();
            a.xor(ebp, ebx).unwrap();
            a.movmskpd(ebx, xmm0).unwrap();
            a.add(edx, ebp).unwrap();
            a.add(edx, ebx).unwrap();
            a.mov(dword_ptr(edi + 32), edx).unwrap();
            a.movdqu(xmmword_ptr(edi + 48), xmm2).unwrap();
            a.emms().unwrap();
        });
    });
    let mut at = initial();
    at.regs[0] = 0x1234_5678;
    at.regs[1] = 4;
    at.regs[6] = DATA + 0x100;
    at.regs[7] = DATA + 0x200;
    let built = differential(&code, &at, |mem| {
        for i in 0..64u32 {
            let v = i.wrapping_mul(0x2468_1357).wrapping_add(0x80ff_7f81);
            mem.write(DATA + 0x100 + i * 4, &v.to_le_bytes()).unwrap();
            mem.write(DATA + 0x200 + i * 4, &(!v).to_le_bytes())
                .unwrap();
        }
    });
    assert!(built.assumed.mmx);
}

fn resident_unit(code: &[u8]) -> Unit {
    let mut memory = memory(code);
    let mut unit = Unit::default();
    unit.build(
        &mut memory,
        CODE,
        &[CODE + code.len() as u32],
        &|_, _| None,
        &|_| None,
        true,
    );
    unit.trace.x86 = unit
        .trace
        .insts
        .iter()
        .map(|inst| {
            let from = (inst.pc - CODE) as usize;
            let to = (inst.next_pc - CODE) as usize;
            crate::translate::front::summary::from_bytes(&code[from..to], inst.pc)
        })
        .collect();
    unit
}

fn resident_loop(body: impl FnOnce(&mut CodeAssembler)) -> Vec<u8> {
    assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        body(a);
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
    })
}

fn resident(unit: &Unit, proof: Option<&Proof>) -> Built {
    build_with(unit, proof, &initial(), &|_| false, &|_| false).unwrap()
}

// spec: A64-OPT-3, A64-OPT-9
#[test]
fn an_inlined_call_push_resumes_at_the_callee() {
    let code = assemble(|a| {
        let mut head = a.create_label();
        let mut callee = a.create_label();
        let mut done = a.create_label();
        a.set_label(&mut head).unwrap();
        a.call(callee).unwrap();
        a.mov(dword_ptr(edi), eax).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
        a.jmp(done).unwrap();
        a.set_label(&mut callee).unwrap();
        a.mov(eax, dword_ptr(esi)).unwrap();
        a.ret().unwrap();
        a.set_label(&mut done).unwrap();
        a.nop().unwrap();
    });
    let unit = resident_unit(&code);
    let call = unit.trace.insts[0];
    let decode::Op::Call(target) = call.op else {
        panic!("{:?}", call.op)
    };
    let built = resident(&unit, None);
    let eips: Vec<_> = built.func.records.iter().map(|r| r.eip).collect();
    // The push's record is the only one at the callee entry, which
    // continues the push's region.
    assert!(eips.contains(&u64::from(target)), "{eips:x?}");
}

// spec: A64-OPT-2, A64-OPT-9
#[test]
fn a_folded_constant_branch_skips_its_dead_arm_and_unreachable_blocks() {
    let code = assemble(|a| {
        let mut head = a.create_label();
        let mut dead = a.create_label();
        let mut join = a.create_label();
        a.set_label(&mut head).unwrap();
        a.mov(eax, 0).unwrap();
        a.test(eax, eax).unwrap();
        a.jne(dead).unwrap();
        a.fld(qword_ptr(esi)).unwrap();
        a.jmp(join).unwrap();
        a.set_label(&mut dead).unwrap();
        a.nop().unwrap();
        a.set_label(&mut join).unwrap();
        a.fstp(qword_ptr(edi)).unwrap();
        a.add(esi, 8).unwrap();
        a.add(edi, 8).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
    });
    let unit = resident_unit(&code);
    let built = resident(&unit, None);
    assert_eq!(verify::verify(&built.func), Ok(()));
}

// spec: A64-OPT-9
#[test]
fn resident_accepts_unproved_pointer_reads_and_indexed_stores() {
    for store in [false, true] {
        let code = resident_loop(|a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            if store {
                a.mov(dword_ptr(edi + eax * 4), ebx).unwrap();
            } else {
                a.mov(ebx, dword_ptr(eax)).unwrap();
                a.mov(dword_ptr(edi), ebx).unwrap();
            }
            a.add(esi, 4).unwrap();
        });
        let unit = resident_unit(&code);
        let proof = Proof::build(&unit.trace).ok();
        let checked_pc = unit.trace.insts[1].pc;
        for proof in std::iter::once(None).chain(proof.as_ref().map(Some)) {
            let built =
                build_with(&unit, proof, &initial(), &|pc| pc == checked_pc, &|_| false).unwrap();
            assert_eq!(
                count(
                    &built,
                    |op| matches!(op, Op::Load { checked: true, pc, .. } | Op::Store { checked: true, pc, .. } if *pc == u64::from(checked_pc))
                ),
                1
            );
            assert_eq!(
                count(
                    &built,
                    |op| matches!(op, Op::Load { checked: false, pc, .. } if *pc == u64::from(CODE))
                ),
                1
            );
        }
    }
}

// spec: A64-OPT-5, A64-OPT-9
#[test]
fn resident_hoists_only_with_entry_page_facts_within_budget() {
    for step in [4, 4096] {
        let code = resident_loop(|a| {
            for i in 0..10 {
                a.mov(eax, dword_ptr(esi + 4088 + i * step)).unwrap();
            }
            a.mov(dword_ptr(esi + 64), ebx).unwrap();
        });
        let unit = resident_unit(&code);
        let proof = Proof::build(&unit.trace).unwrap();
        for proof in [None, Some(&proof)] {
            let refused = unit.trace.insts[1].pc;
            let built = build_with(&unit, proof, &initial(), &|_| false, &|pc| {
                step == 4096 && pc == refused
            })
            .unwrap();
            let entry = &built.func.blocks[0].insts;
            let sites: Vec<_> = entry
                .iter()
                .filter_map(|(_, op)| match op {
                    Op::Load { pc, .. } => Some(pc32(*pc)),
                    _ => None,
                })
                .collect();
            let facts: Vec<_> = entry
                .iter()
                .filter_map(|(_, op)| match op {
                    Op::PlainPage {
                        bytes,
                        write: false,
                        ..
                    } => Some(*bytes),
                    _ => None,
                })
                .collect();
            if step == 4 {
                assert_eq!(built.plain_sites, [CODE]);
                assert_eq!(facts, [40]);
                assert_eq!(sites.len(), 10);
                let rebuilt =
                    build_with(&unit, proof, &initial(), &|_| false, &|pc| pc == CODE).unwrap();
                assert!(rebuilt.plain_sites.is_empty());
            } else {
                assert_eq!(built.plain_sites, sites);
                assert_eq!(facts, [4; 8]);
                assert!(!sites.contains(&refused));
            }
            assert_eq!(count(&built, |op| matches!(op, Op::Load { .. })), 10);
        }
    }
}

// spec: A64-OPT-5, A64-OPT-6, A64-OPT-9
#[test]
fn resident_page_cross_checks_overlap_in_the_current_region() {
    for (offset, earlier_store, expected) in [(0, false, 1), (4, false, 0), (0, true, 0)] {
        let code = resident_loop(|a| {
            a.mov(eax, dword_ptr(esi)).unwrap();
            if earlier_store {
                a.mov(dword_ptr(esi + 8), ebx).unwrap();
            }
            a.mov(dword_ptr(esi + offset), eax).unwrap();
        });
        let unit = resident_unit(&code);
        let proof = Proof::build(&unit.trace).unwrap();
        for proof in [None, Some(&proof)] {
            let built = resident(&unit, proof);
            assert_eq!(
                count(&built, |op| matches!(op, Op::PageCross { .. })),
                expected
            );
            if expected == 0 {
                continue;
            }
            let mut memory = memory(&code);
            let mut at = initial();
            at.regs[6] = DATA + 4095;
            memory.write(DATA + 4095, &123u32.to_le_bytes()).unwrap();
            let run = eval::run(
                &built.func,
                &params(&built.func, &at, &mut memory),
                &mut memory,
                1000,
            );
            let eval::Outcome::Fail(region) = run.outcome else {
                panic!("{:?}", run.outcome)
            };
            let record = &built.func.records[region.0 as usize];
            assert_eq!(record.eip, u64::from(CODE));
            assert_eq!(run.charged - i64::from(record.refund), 0);
        }
    }
}

// spec: A64-OPT-3, A64-OPT-5
#[test]
fn an_ordinary_form_foretells_the_sliced_one() {
    type Body = fn(&mut CodeAssembler);
    // Each loop, and whether frame writes may wait and reads could leave.
    let loops: [(&str, Body, bool, bool); 7] = [
        (
            "registers alone",
            |a| a.add(eax, edx).unwrap(),
            false,
            false,
        ),
        (
            "a list walked over a store",
            |a| {
                a.mov(dword_ptr(edi), eax).unwrap();
                a.mov(esi, dword_ptr(esi)).unwrap();
            },
            false,
            false,
        ),
        (
            "a read past a store",
            |a| {
                a.mov(eax, dword_ptr(esi)).unwrap();
                a.mov(dword_ptr(edi), eax).unwrap();
            },
            false,
            true,
        ),
        (
            "a frame beside a list",
            |a| {
                a.mov(esi, dword_ptr(esi)).unwrap();
                a.add(dword_ptr(esp - 4), esi).unwrap();
            },
            false,
            false,
        ),
        (
            "a frame and a float beside a list",
            |a| {
                a.fld(qword_ptr(edi)).unwrap();
                a.fstp(qword_ptr(esp - 16)).unwrap();
                a.mov(esi, dword_ptr(esi)).unwrap();
            },
            false,
            true,
        ),
        (
            "a frame beside reads far apart",
            |a| {
                a.mov(eax, dword_ptr(esi)).unwrap();
                a.add(esi, 0x1000_0000).unwrap();
                a.add(dword_ptr(esp - 4), eax).unwrap();
            },
            false,
            false,
        ),
        (
            "a frame beside a table",
            |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.mov(edx, dword_ptr(edi + eax * 4)).unwrap();
                a.add(dword_ptr(esp - 4), edx).unwrap();
            },
            true,
            true,
        ),
    ];
    let never = &|_| false;
    let at = initial();
    for (name, body, waits, reads) in loops {
        let unit = resident_unit(&resident_loop(body));
        let guards = slice_guards(unit.trace.insts[0].pc);
        for refused in [[false; 2], [true, false], [false, true], [true; 2]] {
            let domain = |id| guards.iter().zip(refused).any(|(&g, r)| r && g == id);
            let form = build_before_sliced(&unit, None, &at, never, never, &domain).unwrap();
            let plain = build_with_domains(&unit, None, &at, never, never, &domain).unwrap();
            assert_eq!(form.func, plain.func, "{name} {refused:?}");
            let found = form.prospects.unwrap();
            assert_eq!(
                (found.waits, found.reads),
                (waits && !refused[0], reads && !refused[1]),
                "{name} {refused:?}"
            );
            let build = |found| {
                build_sliced(&unit, None, &at, never, never, &domain, found)
                    .map(|built| (built.func, built.cuts))
            };
            assert_eq!(build(Some(&found)), build(None), "{name} {refused:?}");
        }
    }
}

// spec: A64-OPT-3, A64-OPT-6
#[test]
fn a_slice_keeps_the_entire_byte_indexed_table_off_the_frame() {
    let code = resident_loop(|a| {
        a.movzx(eax, byte_ptr(esi)).unwrap();
        a.mov(edx, dword_ptr(edi + eax * 4)).unwrap();
        a.add(dword_ptr(esp - 4), edx).unwrap();
    });
    let unit = resident_unit(&code);
    let mut at = initial();
    let never = &|_| false;
    let built = build_sliced(&unit, None, &at, never, never, never, None).unwrap();
    assert_eq!(count(&built, |op| matches!(op, Op::Store { .. })), 0);
    let mut memory = resident_memory();
    memory.write(DATA, &[255]).unwrap();
    for (table, apart) in [
        (FRAME - 4 - 1024, true),
        (FRAME - 3 - 1024, false),
        (FRAME - 1, false),
        (FRAME, true),
    ] {
        at.regs[7] = table;
        let run = eval::run(
            &built.func,
            &params(&built.func, &at, &mut memory),
            &mut memory,
            1000,
        );
        assert_eq!(
            matches!(run.outcome, eval::Outcome::Exit(_)),
            apart,
            "{table:x}: {:?}",
            run.outcome
        );
    }
}

// spec: A64-OPT-3, A64-OPT-6, A64-OPT-9
#[test]
fn resident_frame_tiers_keep_cells_and_publish_write_through_stores() {
    for tier in 0..3 {
        let code = resident_loop(|a| {
            a.mov(dword_ptr(esp - 4), 7).unwrap();
            if tier >= 1 {
                a.mov(ebx, dword_ptr(esi)).unwrap();
            }
            if tier >= 2 {
                a.mov(dword_ptr(esi), 9).unwrap();
            }
            a.mov(eax, dword_ptr(esp - 4)).unwrap();
        });
        let unit = resident_unit(&code);
        // A detached proof requires a non-frame output.
        let proof = Proof::build(&unit.trace).ok();
        assert_eq!(proof.is_some(), tier == 2);
        for proof in std::iter::once(None).chain(proof.as_ref().map(Some)) {
            let built = resident(&unit, proof);
            assert_eq!(built.plain_sites, [u32::MAX]);
            assert_eq!(count(&built, |op| matches!(op, Op::Store { .. })), tier);
            assert_eq!(count(&built, |op| matches!(op, Op::FrameLoad { .. })), 0);
            assert_eq!(
                count(&built, |op| matches!(op, Op::FrameDisjoint { .. })),
                usize::from(tier == 2)
            );
            let mut memory = resident_memory();
            let mut at = initial();
            at.regs[6] = if tier == 2 { DATA } else { FRAME - 4 };
            let run = eval::run(
                &built.func,
                &params(&built.func, &at, &mut memory),
                &mut memory,
                1000,
            );
            let eval::Outcome::Exit(exit) = run.outcome else {
                panic!("{:?}", run.outcome)
            };
            let record = &built.func.records[exit.0 as usize];
            assert_eq!(
                eval::locate(record.regs[0].as_ref().unwrap(), &run.values),
                7
            );
            if tier == 0 {
                assert_eq!(record.frame.len(), 1);
            } else {
                assert!(built.func.records.iter().all(|r| r.frame.is_empty()));
                let mut bytes = [0; 4];
                memory.read_into(FRAME - 4, &mut bytes).unwrap();
                assert_eq!(u32::from_le_bytes(bytes), 7);
                if tier == 1 {
                    assert_eq!(
                        eval::locate(record.regs[3].as_ref().unwrap(), &run.values),
                        7
                    );
                }
            }
        }
    }
}

fn resident_memory() -> Memory {
    #[cfg(unix)]
    let mut memory = Memory::window(CODE, 0x30000).unwrap();
    #[cfg(not(unix))]
    let mut memory = Memory::new(CODE, 0x30000).unwrap();
    memory.map(CODE, 0x30000, 3).unwrap();
    memory
}

// spec: A64-OPT-3, A64-OPT-6, A64-OPT-9
#[test]
fn resident_ebp_cells_survive_an_indexed_store_until_it_aliases() {
    let code = resident_loop(|a| {
        a.mov(eax, dword_ptr(ebp - 4)).unwrap();
        a.add(eax, ecx).unwrap();
        a.mov(dword_ptr(ebp - 4), eax).unwrap();
        a.mov(esi, eax).unwrap();
        a.mov(dword_ptr(edi + eax * 4), ebx).unwrap();
        a.mov(edx, dword_ptr(ebp - 4)).unwrap();
    });
    let unit = resident_unit(&code);
    let proof = Proof::build(&unit.trace).ok();
    for proof in std::iter::once(None).chain(proof.as_ref().map(Some)) {
        let mut at = initial();
        at.regs[EBP as usize] = FRAME + 16;
        let built = build_with(&unit, proof, &at, &|_| false, &|_| false).unwrap();
        assert_eq!(built.assumed.ebp, Some(16));
        assert!(built.func.entry.contains(&Source::Frame {
            offset: 12,
            width: 4
        }));
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::Load { .. } | Op::FrameLoad { .. }
            )),
            0
        );
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::FrameDisjoint { lo: 12, hi: 16, .. }
            )),
            1
        );
        for (destination, expected) in [(DATA, 7u32), (FRAME - 4, 4)] {
            at.regs[7] = destination;
            let mut memory = resident_memory();
            memory.write(FRAME + 12, &1u32.to_le_bytes()).unwrap();
            let run = eval::run(
                &built.func,
                &params(&built.func, &at, &mut memory),
                &mut memory,
                1000,
            );
            match run.outcome {
                eval::Outcome::Exit(id) if destination == DATA => {
                    let record = &built.func.records[id.0 as usize];
                    assert_eq!(
                        eval::locate(record.regs[2].as_ref().unwrap(), &run.values),
                        7
                    );
                }
                eval::Outcome::Fail(id) if destination != DATA => {
                    let record = &built.func.records[id.0 as usize];
                    assert_eq!(record.eip, u64::from(unit.trace.insts[3].pc));
                    assert_eq!(run.charged - i64::from(record.refund), 3);
                }
                other => panic!("{other:?}"),
            }
            let mut bytes = [0; 4];
            memory.read_into(FRAME + 12, &mut bytes).unwrap();
            assert_eq!(u32::from_le_bytes(bytes), expected);
        }
    }
}

// spec: A64-OPT-3, A64-OPT-9
#[test]
fn resident_dynamic_esp_disables_cells_and_escape_uses_write_through() {
    for dynamic in [false, true] {
        let code = resident_loop(|a| {
            a.mov(dword_ptr(esp - 4), 7).unwrap();
            if dynamic {
                a.sub(esp, ebx).unwrap();
            } else {
                a.mov(eax, esp).unwrap();
                a.mov(dword_ptr(edi), eax).unwrap();
            }
        });
        let unit = resident_unit(&code);
        let proof = Proof::build(&unit.trace).ok();
        for proof in std::iter::once(None).chain(proof.as_ref().map(Some)) {
            let built = resident(&unit, proof);
            assert_eq!(built.plain_sites.is_empty(), dynamic);
            assert_eq!(
                count(&built, |op| matches!(op, Op::Store { .. })),
                if dynamic { 1 } else { 2 }
            );
            assert!(built.func.records.iter().all(|r| r.frame.is_empty()));
        }
    }
}

// spec: A64-OPT-9
#[test]
fn resident_division_uses_unconditional_local_facts() {
    for divisor in [-1, 0, 5] {
        let code = resident_loop(|a| {
            a.cdq().unwrap();
            a.mov(ebx, divisor).unwrap();
            a.idiv(ebx).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        });
        let unit = resident_unit(&code);
        let proof = Proof::build(&unit.trace).ok();
        for proof in std::iter::once(None).chain(proof.as_ref().map(Some)) {
            let built = resident(&unit, proof);
            assert_eq!(
                count(&built, |op| matches!(op, Op::Div { proved: true, .. })),
                usize::from(divisor == 5)
            );
        }
    }
}

// spec: A64-OPT-6, A64F-FP-3
#[test]
fn c1_merges_compact_constants_and_accept_value_with_round() {
    // Differing C1 constants merge as a single I32 value rather than an Add recipe.
    let constant_merge = assemble(|a| {
        row(a, |a| {
            let mut skip = a.create_label();
            a.mov(eax, dword_ptr(esi)).unwrap();
            a.test(eax, eax).unwrap();
            a.jz(skip).unwrap();
            a.fld1().unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
            a.set_label(&mut skip).unwrap();
        })
    });
    for branch in [0u32, 1] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x220;
        let built = differential(&constant_merge, &at, |m| {
            m.write(DATA, &branch.to_le_bytes()).unwrap();
        });
        assert!(
            built.func.records.iter().all(|record| {
                !matches!(
                    record.x87.as_ref().and_then(|x| x.c1),
                    Some(Location::Recipe(Recipe::C1 { .. }))
                )
            }),
            "differing C1 constants should merge as C1::Value, not a Recipe::C1"
        );
    }

    // Three-way merge: Constant, C1::Value (from FST m32), and C1::Round(Add).
    let three_way = assemble(|a| {
        row(a, |a| {
            let mut add = a.create_label();
            let mut keep = a.create_label();
            let mut merge = a.create_label();
            a.mov(eax, dword_ptr(esi + 16)).unwrap();
            a.cmp(eax, 1).unwrap();
            a.je(add).unwrap();
            a.ja(keep).unwrap();
            a.fst(dword_ptr(edi)).unwrap();
            a.jmp(merge).unwrap();
            a.set_label(&mut add).unwrap();
            a.fadd(qword_ptr(esi)).unwrap();
            a.jmp(merge).unwrap();
            a.set_label(&mut keep).unwrap();
            a.nop().unwrap();
            a.set_label(&mut merge).unwrap();
        })
    });
    for (selector, st0_val, addend, entry_c1) in [
        (0u32, 1.0f64, 0.0f64, false),
        (0, 1.0 + 0.75 * f64::from(f32::EPSILON), 0.0, false),
        (1, 1.0, 1.0, false),
        (1, 1.0, 0.75 * f64::EPSILON, false),
        (2, 1.0, 0.0, false),
        (2, 1.0, 0.0, true),
    ] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = if entry_c1 { 0x220 } else { 0x020 };
        at.x87.push(adv_cpu_core::floating::fast::extended(st0_val));
        differential(&three_way, &at, |m| {
            m.write(DATA, &addend.to_le_bytes()).unwrap();
            m.write(DATA + 16, &selector.to_le_bytes()).unwrap();
        });
    }
}

// spec: A64-OPT-3, A64-OPT-9
#[test]
fn resident_hoists_invariant_x87_frame_loads_with_vector_budget() {
    // 10 invariant x87 frame loads (> CARRIED GPRs) after an indexed store
    // (write_through = true, protected by FrameDisjoint), plus one written frame
    // slot that must stay inside the loop.
    let code = resident_loop(|a| {
        a.mov(dword_ptr(edi + ecx * 4), eax).unwrap();
        for k in 0..5i32 {
            a.fld(qword_ptr(esp + 0x20 + 8 * k)).unwrap();
            a.fadd(dword_ptr(esp + 0x60 + 4 * k)).unwrap();
            a.faddp(st1, st0).unwrap();
        }
        a.fstp(dword_ptr(esp + 0x90)).unwrap();
        a.fld(dword_ptr(esp + 0x90)).unwrap();
    });
    let unit = resident_unit(&code);
    let mut at = initial();
    at.regs[1] = 3;
    at.x87.status = 0x20;
    at.x87.push(adv_cpu_core::floating::fast::extended(0.0));
    let built = build_with(&unit, None, &at, &|_| false, &|_| false).unwrap();

    // Every invariant FrameLoad + X87Load (5 f64 + 5 f32) moves into Block(0),
    // leaving only the written cell's X87Load inside the loop body.
    let block0_x87 = built.func.blocks[0]
        .insts
        .iter()
        .filter(|(_, op)| matches!(op, Op::X87Load { .. }))
        .count();
    let body_frame_loads: usize = built.func.blocks[1..]
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|(_, op)| matches!(op, Op::FrameLoad { .. }))
        .count();
    assert_eq!(block0_x87, 10);
    assert_eq!(body_frame_loads, 0);
    for &(res, op) in &built.func.blocks[0].insts {
        if matches!(op, Op::X87Load { .. }) {
            let val = res.unwrap();
            assert!(
                built.func.cold_pcs.contains_key(&val),
                "hoisted X87Load must preserve its original cold_pc"
            );
        }
    }

    let init_memory = |nan_slot: bool| {
        let mut memory = resident_memory();
        for k in 0..5u32 {
            let d = if nan_slot && k == 2 {
                f64::NAN
            } else {
                f64::from(k + 1)
            };
            let s = f32::from((k + 1) as u8) * 0.5;
            memory
                .write(FRAME + 0x20 + 8 * k, &d.to_le_bytes())
                .unwrap();
            memory
                .write(FRAME + 0x60 + 4 * k, &s.to_le_bytes())
                .unwrap();
        }
        memory
    };

    // Normal execution: 3 iterations * sum_{k=1..=5}(k + 0.5*k) = 3 * 22.5 = 67.5.
    let mut memory = init_memory(false);
    let run = eval::run(
        &built.func,
        &params(&built.func, &at, &mut memory),
        &mut memory,
        1000,
    );
    let eval::Outcome::Exit(id) = run.outcome else {
        panic!("expected normal exit, got {:?}", run.outcome);
    };
    let x87 = built.func.records[id.0 as usize].x87.as_ref().unwrap();
    let top_val = eval::locate(x87.stack[x87.top as usize].as_ref().unwrap(), &run.values);
    assert_eq!(f64::from_bits(top_val as u64), 67.5);

    // NaN in a hoisted frame slot fails cleanly to RecordId(0) before any store.
    let mut memory = init_memory(true);
    let run = eval::run(
        &built.func,
        &params(&built.func, &at, &mut memory),
        &mut memory,
        1000,
    );
    assert_eq!(run.outcome, eval::Outcome::Fail(RecordId(0)));

    // Indexed store aliasing the frame triggers FrameDisjoint before modifying it.
    let mut alias_at = at.clone();
    alias_at.regs[7] = FRAME + 0x20;
    let mut memory = init_memory(false);
    let run = eval::run(
        &built.func,
        &params(&built.func, &alias_at, &mut memory),
        &mut memory,
        1000,
    );
    assert!(matches!(run.outcome, eval::Outcome::Fail(_)));
    let mut untouched = [0u8; 8];
    memory.read_into(FRAME + 0x20, &mut untouched).unwrap();
    assert_eq!(f64::from_le_bytes(untouched), 1.0);

    // Beyond CARRIED (>20 live GPRs + frame cells), cells are not Block(0)
    // Source::Frame parameters; they emit FrameLoad + X87Load in the loop, and
    // hoisting moves both into Block(0) under the vector register budget.
    let overflow_carried = resident_loop(|a| {
        a.mov(dword_ptr(edi + ecx * 4), eax).unwrap();
        for k in 0..8i32 {
            a.fld(qword_ptr(esp + 0x20 + 8 * k)).unwrap();
            a.fadd(dword_ptr(esp + 0x60 + 4 * k)).unwrap();
            a.faddp(st1, st0).unwrap();
        }
        for k in 0..5i32 {
            a.add(eax, dword_ptr(esp + 0xa0 + 4 * k)).unwrap();
        }
    });
    let unit2 = resident_unit(&overflow_carried);
    let built2 = build_with(&unit2, None, &at, &|_| false, &|_| false).unwrap();
    let block0_xl = built2.func.blocks[0]
        .insts
        .iter()
        .filter(|(_, op)| matches!(op, Op::X87Load { .. }))
        .count();
    let body_xl: usize = built2.func.blocks[1..]
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|(_, op)| matches!(op, Op::X87Load { .. }))
        .count();
    let body_fl: usize = built2.func.blocks[1..]
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|(_, op)| matches!(op, Op::FrameLoad { .. }))
        .count();
    assert_eq!(block0_xl, 16);
    assert_eq!(body_xl, 0);
    assert_eq!(body_fl, 0);
}

// spec: A64-OPT-4, A64F-FP-3
#[test]
fn fp_range_binary32_store_reload_and_adversarial_bounds() {
    // 1) Step 1.2A: unknown st(0) narrowed to frame m32 and reloaded proves X87Load
    // without folding away the rounding or proving X87Store.
    let step_a = assemble(|a| {
        row(a, |a| {
            a.fstp(dword_ptr(esp + 0x10)).unwrap();
            a.fld(dword_ptr(esp + 0x10)).unwrap();
            a.fst(qword_ptr(edi)).unwrap();
        })
    });
    for (val, expect_fail) in [
        (1.5f64, false),
        (-0.0, false),
        (1.0 + 2.0f64.powi(-30), false),
        (f64::from(f32::from_bits(1)), true),
    ] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        at.x87.push(adv_cpu_core::floating::fast::extended(val));
        let built = compare(&step_a, &at, |_| {}, expect_fail);
        assert_eq!(
            count(&built, |op| matches!(op, Op::X87Load { proved: true, .. })),
            1
        );
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::X87Store { proved: false, .. }
            )),
            1
        );
    }

    // 2) Step 1.2B: proved finite exact normal-or-zero f32 folds X87Load(X87Store(v)) -> v
    // (preserving -0.0) and X87StoreC1 -> 0.
    let step_b = assemble(|a| {
        row(a, |a| {
            a.movzx(eax, byte_ptr(esi)).unwrap();
            a.mov(dword_ptr(esp + 0x10), eax).unwrap();
            a.fild(dword_ptr(esp + 0x10)).unwrap();
            a.fchs().unwrap();
            a.fstp(dword_ptr(esp + 0x14)).unwrap();
            a.fld(dword_ptr(esp + 0x14)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    for byte in [0u8, 1, 255] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        let built = differential(&step_b, &at, |m| {
            m.write(DATA, &[byte]).unwrap();
        });
        assert_eq!(count(&built, |op| matches!(op, Op::X87Load { .. })), 0);
        assert_eq!(count(&built, |op| matches!(op, Op::X87StoreC1 { .. })), 0);
        assert_eq!(
            count(&built, |op| matches!(op, Op::X87Store { proved: true, .. })),
            1
        );
    }

    // 3) Adversarial 1.3: two X87Load(single=true) inputs admit ±Inf, so 0*Inf and Inf-Inf
    // must NOT be marked proved.
    let inf_mul = assemble(|a| {
        row(a, |a| {
            a.fld(dword_ptr(esi)).unwrap();
            a.fmul(dword_ptr(esi + 4)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    let inf_sub = assemble(|a| {
        row(a, |a| {
            a.fld(dword_ptr(esi)).unwrap();
            a.fsub(dword_ptr(esi + 4)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    for (code, a_val, b_val) in [
        (&inf_mul, 0.0f32, f32::INFINITY),
        (&inf_sub, f32::INFINITY, f32::INFINITY),
    ] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        let built = compare(
            code,
            &at,
            |m| {
                m.write(DATA, &a_val.to_le_bytes()).unwrap();
                m.write(DATA + 4, &b_val.to_le_bytes()).unwrap();
            },
            true,
        );
        assert_eq!(
            count(&built, |op| matches!(op, Op::Fp(_, _, _, true))),
            0,
            "X87Load(single=true) admits ±Inf and must not prove Fp"
        );
    }

    // Adversarial 1.3b: X87Load(single=true, denormal=false) admits f32 subnormals,
    // so X87Store must NOT be proved and Step 1.2B must NOT fold.
    let subnormal_reload = assemble(|a| {
        row(a, |a| {
            a.fld(dword_ptr(esi)).unwrap();
            a.fstp(dword_ptr(esp + 0x10)).unwrap();
            a.fld(dword_ptr(esp + 0x10)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x22; // DE set => denormal = false
        let built = compare(
            &subnormal_reload,
            &at,
            |m| {
                m.write(DATA, &1u32.to_le_bytes()).unwrap();
            },
            true,
        );
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::X87Store { proved: false, .. }
            )),
            1
        );
    }

    // 4) Adversarial 1.4: FISTP m16(-32768) is proved and succeeds; -32769 stays unproved.
    let fistp_i16_ok = assemble(|a| {
        row(a, |a| {
            a.movsx(eax, word_ptr(esi)).unwrap();
            a.mov(dword_ptr(esp + 0x10), eax).unwrap();
            a.fild(dword_ptr(esp + 0x10)).unwrap();
            a.fistp(word_ptr(edi)).unwrap();
        })
    });
    for val in [i16::MIN, 0, i16::MAX] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        let built = differential(&fistp_i16_ok, &at, |m| {
            m.write(DATA, &val.to_le_bytes()).unwrap();
        });
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::X87Store {
                    width: 2,
                    integer: true,
                    proved: true,
                    ..
                }
            )),
            1
        );
    }
    let fistp_i16_oob = assemble(|a| {
        row(a, |a| {
            a.movsx(eax, word_ptr(esi)).unwrap();
            a.mov(dword_ptr(esp + 0x10), eax).unwrap();
            a.fild(dword_ptr(esp + 0x10)).unwrap();
            a.fld1().unwrap();
            a.fsubp(st1, st0).unwrap();
            a.fistp(word_ptr(edi)).unwrap();
        })
    });
    {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        let built = compare(
            &fistp_i16_oob,
            &at,
            |m| {
                m.write(DATA, &i16::MIN.to_le_bytes()).unwrap();
            },
            true,
        );
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::X87Store {
                    width: 2,
                    integer: true,
                    proved: false,
                    ..
                }
            )),
            1
        );
    }

    // 5) Adversarial 2.1: PC=24 with a=1, b=1, c=-1+2^-30 (from m64) must not mark c
    // as SINGLE_B and must fail cleanly to recovery rather than narrowing c to -1.
    let pc24_non_f32 = assemble(|a| {
        row(a, |a| {
            a.fld1().unwrap();
            a.fld1().unwrap();
            a.fmulp(st1, st0).unwrap();
            a.fadd(qword_ptr(esi)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x003f; // PC=24, nearest
        at.x87.status = 0x20;
        let c = -1.0f64 + 2.0f64.powi(-30);
        let built = compare(
            &pc24_non_f32,
            &at,
            |m| {
                m.write(DATA, &c.to_le_bytes()).unwrap();
            },
            true,
        );
        assert!(
            built.func.blocks.iter().flat_map(|b| &b.insts).any(|(_, op)| {
                matches!(op, Op::X87Single(FpOp::Add, _, _, flags) if flags & SINGLE_A != 0 && flags & SINGLE_B == 0)
            }),
            "PC=24 add with unproved m64 operand must keep SINGLE_B clear"
        );
    }

    // 6) Positive dyadic-scale chain: (u8 - u8) * 1/64 + (-32.5) / 2.0 -> fistp m16,
    // proved end-to-end with zero Op::Validate under both PC=53 and PC=24 and all 4 RCs.
    for (pc_ctrl, rc_bits, a_byte, b_byte) in [
        (0x023fu16, 0x0000u16, 200u8, 50u8),
        (0x023f, 0x0400, 10, 240),
        (0x023f, 0x0800, 255, 0),
        (0x023f, 0x0c00, 0, 255),
        (0x003f, 0x0000, 123, 77),
        (0x003f, 0x0c00, 123, 77),
    ] {
        let dyadic_chain = assemble(|a| {
            row(a, |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.movzx(edx, byte_ptr(esi + 1)).unwrap();
                a.sub(eax, edx).unwrap();
                a.mov(dword_ptr(esp + 0x10), eax).unwrap();
                a.fild(dword_ptr(esp + 0x10)).unwrap();
                a.mov(dword_ptr(esp + 0x14), 0x3c80_0000u32).unwrap(); // 1/64
                a.fmul(dword_ptr(esp + 0x14)).unwrap();
                a.mov(dword_ptr(esp + 0x18), 0xc202_0000u32).unwrap(); // -32.5
                a.fadd(dword_ptr(esp + 0x18)).unwrap();
                a.mov(dword_ptr(esp + 0x1c), 0x4000_0000u32).unwrap(); // 2.0
                a.fdiv(dword_ptr(esp + 0x1c)).unwrap();
                a.mov(word_ptr(esp + 0x20), u32::from(pc_ctrl | rc_bits))
                    .unwrap();
                a.fldcw(word_ptr(esp + 0x20)).unwrap();
                a.fistp(word_ptr(edi)).unwrap();
                a.mov(word_ptr(esp + 0x20), u32::from(pc_ctrl)).unwrap();
                a.fldcw(word_ptr(esp + 0x20)).unwrap();
            })
        });
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = pc_ctrl;
        at.x87.status = 0x20;
        let built = differential(&dyadic_chain, &at, |m| {
            m.write(DATA, &[a_byte, b_byte]).unwrap();
        });
        assert_eq!(
            count(&built, |op| matches!(op, Op::Validate)),
            0,
            "dyadic chain should need zero Op::Validate for pc={pc_ctrl:#x} rc={rc_bits:#x}"
        );
        assert_eq!(
            count(&built, |op| matches!(op, Op::X87Store { proved: true, .. })),
            1
        );
    }
}

// spec: A64-OPT-2, A64-OPT-9
#[test]
fn resident_domain_guards_prove_affine_x87_loop_and_respect_refusal() {
    let code = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        // Affine x87 loop mirroring _name_col:
        // st(0) = x, st(1) = step; frame [esp+0x20] = slope (f64), [esp+0x28] = base (f32).
        a.fld(qword_ptr(esp + 0x20)).unwrap();
        a.fmul_2(st0, st1).unwrap();
        a.fadd(dword_ptr(esp + 0x28)).unwrap();
        a.fistp(dword_ptr(esp + 0x10)).unwrap();
        a.mov(eax, dword_ptr(esp + 0x10)).unwrap();
        a.mov(dword_ptr(edi + edx * 4), eax).unwrap();
        a.fst(dword_ptr(esp + 0x40 + edx * 4)).unwrap();
        a.fld(dword_ptr(esp + 0x40 + edx * 4)).unwrap();
        a.fsub(dword_ptr(esp + 0x40 + edx * 4)).unwrap();
        a.faddp(st1, st0).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(esp + 0x18)).unwrap();
        a.fld(dword_ptr(esp + 0x18)).unwrap();
        a.inc(edx).unwrap();
        a.cmp(edx, ebx).unwrap();
        a.jl(head).unwrap();
    });
    let unit = resident_unit(&code);

    for pc_ctrl in [0x023fu16, 0x003fu16] {
        let mut at = initial();
        at.regs[2] = 0; // edx = 0
        at.regs[3] = 8; // ebx = 8
        at.x87.control = pc_ctrl;
        at.x87.status = 0x20;
        at.x87
            .push(adv_cpu_core::floating::fast::extended(1.0 / 64.0));
        at.x87.push(adv_cpu_core::floating::fast::extended(0.0));

        let built = build_with_domains(&unit, None, &at, &|_| false, &|_| false, &|_| false)
            .expect("resident domain-guarded build");
        assert_eq!(verify::verify(&built.func), Ok(()));
        // At PC = 53, ordinal 1 guards the binary32 exactness of the single
        // FMUL -> FADD pair; its one-word saving is priced at run time.
        let guards = if pc_ctrl == 0x023f { 2 } else { 1 };
        assert_eq!(built.func.domain_guards.len(), guards);
        assert_eq!(built.func.domain_saved_per_iter.len(), guards);
        assert!(built.func.domain_saved_per_iter[0] >= 12);
        if guards == 2 {
            assert_eq!(built.func.domain_saved_per_iter[1], 1);
        }
        assert!(
            built.func.blocks[0]
                .insts
                .iter()
                .any(|(_, op)| matches!(op, Op::DomainGuard { .. })),
            "expected Block(0) DomainGuard for pc={pc_ctrl:#x}"
        );
        assert_eq!(
            count(&built, |op| matches!(op, Op::Validate)),
            0,
            "all inner x87 ops should be proved for pc={pc_ctrl:#x}"
        );
        assert_eq!(
            count(&built, |op| matches!(op, Op::Fp(.., false))),
            0,
            "no unproved Op::Fp should remain for pc={pc_ctrl:#x}"
        );
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::X87Store { proved: false, .. }
            )),
            0,
            "no unproved Op::X87Store should remain for pc={pc_ctrl:#x}"
        );

        // Verify refusal removes only domain guards and leaves plain_sites intact.
        let guard_id = built.func.domain_guards[0];
        let refused = build_with_domains(&unit, None, &at, &|_| false, &|_| false, &|id| {
            id == guard_id
        })
        .expect("refused-domain rebuild");
        assert_eq!(verify::verify(&refused.func), Ok(()));
        assert!(refused.func.domain_guards.is_empty());
        assert_eq!(
            count(&refused, |op| matches!(op, Op::DomainGuard { .. })),
            0
        );
        assert_eq!(
            refused.plain_sites, built.plain_sites,
            "refusing domain guard must not alter plain_sites"
        );
    }
}

// spec: A64-OPT-2, A64-OPT-3
#[test]
fn phase2_store_forwarding_and_exact_identity_folds() {
    // 1) Same-block narrow store forwarding across a disjoint store preserves
    // both stores and applies exact zero-extension.
    let narrow = assemble(|a| {
        row(a, |a| {
            a.mov(byte_ptr(edi), al).unwrap();
            a.mov(word_ptr(edi + 4), bx).unwrap();
            a.movzx(eax, byte_ptr(edi)).unwrap();
            a.movzx(edx, word_ptr(edi + 4)).unwrap();
            a.add(eax, edx).unwrap();
            a.mov(dword_ptr(edi + 8), eax).unwrap();
        })
    });
    {
        let mut at = initial();
        at.regs[0] = 0x1234_56ab;
        at.regs[1] = 1;
        at.regs[3] = 0xdead_be01;
        let built = differential(&narrow, &at, |_| {});
        assert_eq!(count(&built, |op| matches!(op, Op::Load { .. })), 0);
        assert_eq!(count(&built, |op| matches!(op, Op::Store { .. })), 3);
    }

    // 2) Finite m - m folds to +0.0 and x + (+0.0) folds to x when x cannot be -0.0.
    let cancel = assemble(|a| {
        row(a, |a| {
            a.movzx(eax, byte_ptr(esi)).unwrap();
            a.mov(dword_ptr(esp + 0x10), eax).unwrap();
            a.fild(dword_ptr(esp + 0x10)).unwrap();
            a.fld(st0).unwrap();
            a.fsub_2(st0, st1).unwrap(); // m - m -> +0.0
            a.faddp(st1, st0).unwrap(); // m + (+0.0) -> m
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    for pc_ctrl in [0x023fu16, 0x003fu16] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = pc_ctrl;
        at.x87.status = 0x20;
        let built = differential(&cancel, &at, |m| {
            m.write(DATA, &[42u8]).unwrap();
        });
        assert_eq!(count(&built, |op| matches!(op, Op::Fp(..))), 0);
        assert_eq!(count(&built, |op| matches!(op, Op::X87Single(..))), 0);
        assert_eq!(count(&built, |op| matches!(op, Op::Validate)), 0);
    }

    // 3) Adversarial: (-0.0) + (+0.0) must produce +0.0 (never fold to -0.0).
    let neg_zero_add = assemble(|a| {
        row(a, |a| {
            a.fldz().unwrap();
            a.fchs().unwrap(); // -0.0
            a.fldz().unwrap(); // +0.0
            a.faddp(st1, st0).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x023f;
        at.x87.status = 0x20;
        let _ = differential(&neg_zero_add, &at, |_| {});
    }

    // 4) Adversarial PC=24: (1 + 2^-30) + 0.0 must NOT skip 24-bit precision check/rounding.
    let pc24_add_zero = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fldz().unwrap();
            a.faddp(st1, st0).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x003f; // PC=24
        at.x87.status = 0x20;
        let x = 1.0f64 + 2.0f64.powi(-30);
        let built = compare(
            &pc24_add_zero,
            &at,
            |m| {
                m.write(DATA, &x.to_le_bytes()).unwrap();
            },
            true,
        );
        assert_eq!(
            count(&built, |op| matches!(op, Op::X87Single(FpOp::Add, _, _, _))),
            1,
            "PC=24 (1 + 2^-30) + 0 must NOT fold away"
        );
    }
}

// spec: A64-OPT-2, A64-OPT-4, A64-OPT-6
#[test]
fn phase2_exact_fma_contraction_and_adversarial_guards() {
    // 1) PC=53 exact product contracted into Add (FMADD), Sub (FNMSUB), and RevSub (FMSUB).
    // Include a trailing fistp so the FMA's C1 is overwritten and dead.
    let make_fma = |kind: u8| {
        assemble(|a| {
            row(a, |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.mov(dword_ptr(esp + 0x10), eax).unwrap();
                a.fild(dword_ptr(esp + 0x10)).unwrap();
                a.mov(dword_ptr(esp + 0x14), 0x3c80_0000u32).unwrap(); // 1/64
                a.fmul(dword_ptr(esp + 0x14)).unwrap();
                a.mov(dword_ptr(esp + 0x18), 0x4120_0000u32).unwrap(); // 10.0
                match kind {
                    0 => a.fadd(dword_ptr(esp + 0x18)).unwrap(),  // a*b + c
                    1 => a.fsub(dword_ptr(esp + 0x18)).unwrap(),  // a*b - c
                    _ => a.fsubr(dword_ptr(esp + 0x18)).unwrap(), // c - a*b
                }
                a.fst(qword_ptr(edi)).unwrap();
                a.fistp(dword_ptr(esp + 0x1c)).unwrap(); // overwrites C1
            })
        })
    };
    for (kind, expect_op) in [(0u8, FmaOp::Add), (1, FmaOp::Sub), (2, FmaOp::RevSub)] {
        let code = make_fma(kind);
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x023f; // PC=53, nearest
        at.x87.status = 0x20;
        let built = differential(&code, &at, |m| {
            m.write(DATA, &[137u8]).unwrap();
        });
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::Fma {
                    op,
                    single: false,
                    proved,
                    ..
                } if *op == expect_op && proved & SINGLE_RESULT != 0
            )),
            1,
            "expected proved PC=53 FMA ({expect_op:?})"
        );
        assert_eq!(count(&built, |op| matches!(op, Op::Validate)), 0);
    }

    // 2) PC=24 exact FMA: both exact-result (FMADD D via SINGLE_EXACT) and
    // rounded-sum (FMADD S via SINGLE_A|B|C|RESULT without SINGLE_EXACT).
    {
        // Exact result: u8 * (1/64) + (-32.5) fits in 24 bits -> SINGLE_EXACT (FMADD D).
        let code = assemble(|a| {
            row(a, |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.mov(dword_ptr(esp + 0x10), eax).unwrap();
                a.fild(dword_ptr(esp + 0x10)).unwrap();
                a.mov(dword_ptr(esp + 0x14), 0x3c80_0000u32).unwrap(); // 1/64
                a.fmul(dword_ptr(esp + 0x14)).unwrap();
                a.mov(dword_ptr(esp + 0x18), 0xc202_0000u32).unwrap(); // -32.5
                a.fadd(dword_ptr(esp + 0x18)).unwrap();
                a.fst(qword_ptr(edi)).unwrap();
                a.fistp(dword_ptr(esp + 0x1c)).unwrap();
            })
        });
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x003f; // PC=24
        at.x87.status = 0x20;
        let built = differential(&code, &at, |m| {
            m.write(DATA, &[200u8]).unwrap();
        });
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::Fma {
                    op: FmaOp::Add,
                    single: true,
                    proved,
                    ..
                } if proved & SINGLE_EXACT != 0
            )),
            1,
            "expected PC=24 exact FMADD D"
        );
        assert_eq!(count(&built, |op| matches!(op, Op::Validate)), 0);
    }
    {
        // Rounded sum of exact product: u8 * (1/64) + f32(1/3) -> FMADD S (not SINGLE_EXACT).
        let code = assemble(|a| {
            row(a, |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.mov(dword_ptr(esp + 0x10), eax).unwrap();
                a.fild(dword_ptr(esp + 0x10)).unwrap();
                a.mov(dword_ptr(esp + 0x14), 0x3c80_0000u32).unwrap(); // 1/64
                a.fmul(dword_ptr(esp + 0x14)).unwrap();
                a.mov(dword_ptr(esp + 0x18), (1.0f32 / 3.0f32).to_bits())
                    .unwrap();
                a.fadd(dword_ptr(esp + 0x18)).unwrap();
                a.fst(qword_ptr(edi)).unwrap();
                a.fistp(dword_ptr(esp + 0x1c)).unwrap();
            })
        });
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x003f; // PC=24
        at.x87.status = 0x20;
        let built = differential(&code, &at, |m| {
            m.write(DATA, &[123u8]).unwrap();
        });
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::Fma {
                    op: FmaOp::Add,
                    single: true,
                    proved,
                    ..
                } if proved & (SINGLE_A | SINGLE_B | SINGLE_C | SINGLE_RESULT)
                    == (SINGLE_A | SINGLE_B | SINGLE_C | SINGLE_RESULT)
                    && proved & SINGLE_EXACT == 0
            )),
            1,
            "expected PC=24 proved FMADD S"
        );
        assert_eq!(count(&built, |op| matches!(op, Op::Validate)), 0);
    }
    {
        // Adversarial PC=24 case: exact product 1 * 1 plus non-f32 qword c = -1 + 2^-30.
        // SINGLE_C is not proved, so the FMA must check c and exit cleanly to Tier-1
        // instead of pre-narrowing c to -1.0 (which would falsely yield 0.0).
        let code = assemble(|a| {
            row(a, |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.mov(dword_ptr(esp + 0x10), eax).unwrap();
                a.fild(dword_ptr(esp + 0x10)).unwrap();
                a.mov(dword_ptr(esp + 0x14), 1.0f32.to_bits()).unwrap();
                a.fmul(dword_ptr(esp + 0x14)).unwrap();
                a.fadd(qword_ptr(esi + 8)).unwrap();
                a.fst(qword_ptr(edi)).unwrap();
                a.fistp(dword_ptr(esp + 0x1c)).unwrap();
            })
        });
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x003f; // PC=24
        at.x87.status = 0x20;
        let non_f32 = -1.0f64 + f64::from_bits(0x3e10_0000_0000_0000); // -1 + 2^-30
        let built = compare(
            &code,
            &at,
            |m| {
                m.write(DATA, &[1u8]).unwrap();
                m.write(DATA + 8, &non_f32.to_le_bytes()).unwrap();
            },
            true,
        );
        // Even if contracted, SINGLE_C must be clear so eval/back check c and do not
        // corrupt the result by pre-narrowing c.
        for block in &built.func.blocks {
            for (_, op) in &block.insts {
                if let Op::Fma {
                    single: true,
                    proved,
                    ..
                } = *op
                {
                    assert_eq!(proved & SINGLE_C, 0, "qword c must not claim SINGLE_C");
                }
            }
        }
    }

    // 3) Live C1 on Add (e.g. observed by a subsequent Store's recovery record)
    // rewrites to Recipe::C1Fma so contraction still fires, while multi-use `prod`
    // and cross-region Stores block contraction.
    {
        let c1_observed = assemble(|a| {
            row(a, |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.mov(dword_ptr(esp + 0x10), eax).unwrap();
                a.fild(dword_ptr(esp + 0x10)).unwrap();
                a.mov(dword_ptr(esp + 0x14), 0x3c80_0000u32).unwrap();
                a.fmul(dword_ptr(esp + 0x14)).unwrap();
                a.mov(dword_ptr(esp + 0x18), (1.0f32 / 3.0f32).to_bits())
                    .unwrap();
                a.fadd(dword_ptr(esp + 0x18)).unwrap();
                // Checked store right after fadd: its recovery record observes Add's Recipe::C1.
                a.mov(dword_ptr(edi), eax).unwrap();
                a.fistp(dword_ptr(esp + 0x1c)).unwrap();
            })
        });
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x023f;
        at.x87.status = 0x20;
        let built = differential(&c1_observed, &at, |m| {
            m.write(DATA, &[137u8]).unwrap();
        });
        assert_eq!(
            count(&built, |op| matches!(op, Op::Fma { .. })),
            1,
            "live Add C1 on Store recovery record should rewrite to Recipe::C1Fma"
        );
        assert!(
            built.func.records.iter().any(|r| matches!(
                r.x87.as_ref().and_then(|x| x.c1),
                Some(Location::Recipe(Recipe::C1Fma { .. }))
            )),
            "expected Recipe::C1Fma on Store recovery record"
        );
    }
    {
        let multi_use = assemble(|a| {
            row(a, |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.mov(dword_ptr(esp + 0x10), eax).unwrap();
                a.fild(dword_ptr(esp + 0x10)).unwrap();
                a.mov(dword_ptr(esp + 0x14), 0x3c80_0000u32).unwrap();
                a.fmul(dword_ptr(esp + 0x14)).unwrap();
                a.fld(st0).unwrap(); // duplicate prod so use_count(prod) > 1
                a.mov(dword_ptr(esp + 0x18), 0x4120_0000u32).unwrap();
                a.fadd(dword_ptr(esp + 0x18)).unwrap();
                a.fstp(qword_ptr(edi)).unwrap();
                a.fstp(qword_ptr(edi + 8)).unwrap();
            })
        });
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x023f;
        at.x87.status = 0x20;
        let built = differential(&multi_use, &at, |m| {
            m.write(DATA, &[137u8]).unwrap();
        });
        assert_eq!(
            count(&built, |op| matches!(op, Op::Fma { .. })),
            0,
            "must not contract when prod has another use"
        );
    }
    {
        let cross_region = assemble(|a| {
            row(a, |a| {
                a.movzx(eax, byte_ptr(esi)).unwrap();
                a.mov(dword_ptr(esp + 0x10), eax).unwrap();
                a.fild(dword_ptr(esp + 0x10)).unwrap();
                a.mov(dword_ptr(esp + 0x14), 0x3c80_0000u32).unwrap();
                a.fmul(dword_ptr(esp + 0x14)).unwrap();
                a.mov(dword_ptr(edi + 8), eax).unwrap(); // Store starts a new recovery region
                a.mov(dword_ptr(esp + 0x18), 0x4120_0000u32).unwrap();
                a.fadd(dword_ptr(esp + 0x18)).unwrap();
                a.fst(qword_ptr(edi)).unwrap();
                a.fistp(dword_ptr(esp + 0x1c)).unwrap();
            })
        });
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x023f;
        at.x87.status = 0x20;
        let built = differential(&cross_region, &at, |m| {
            m.write(DATA, &[137u8]).unwrap();
        });
        assert_eq!(
            count(&built, |op| matches!(op, Op::Fma { .. })),
            0,
            "must not contract across a recovery-region Store boundary"
        );
    }

    // 4) Resident 2-channel PC=53 affine loop uses independent secondary ordinal
    // for ExactF32 FMA; refusing ONLY the FMA ordinal keeps ordinal 0 intact.
    let two_ch = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        for k in 0..2 {
            a.fld(qword_ptr(esp + 0x20 + k * 8)).unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fadd(dword_ptr(esp + 0x30 + k * 4)).unwrap();
            a.fistp(dword_ptr(esp + 0x10)).unwrap();
            a.mov(eax, dword_ptr(esp + 0x10)).unwrap();
            a.mov(dword_ptr(edi + edx * 4 + k * 0x100), eax).unwrap();
        }
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(esp + 0x18)).unwrap();
        a.fld(dword_ptr(esp + 0x18)).unwrap();
        a.inc(edx).unwrap();
        a.cmp(edx, ebx).unwrap();
        a.jl(head).unwrap();
    });
    let unit = resident_unit(&two_ch);
    let mut at = initial();
    at.regs[2] = 0;
    at.regs[3] = 8;
    at.x87.control = 0x023f;
    at.x87.status = 0x20;
    at.x87
        .push(adv_cpu_core::floating::fast::extended(1.0 / 64.0));
    at.x87.push(adv_cpu_core::floating::fast::extended(0.0));
    let built = build_with_domains(&unit, None, &at, &|_| false, &|_| false, &|_| false).unwrap();
    assert_eq!(verify::verify(&built.func), Ok(()));
    assert_eq!(built.func.domain_guards.len(), 2);
    assert_eq!(built.func.domain_saved_per_iter.len(), 2);
    assert!(built.func.domain_saved_per_iter[0] >= 12);
    assert_eq!(built.func.domain_saved_per_iter[1], 2);
    assert_eq!(
        count(&built, |op| matches!(
            op,
            Op::Fma {
                op: FmaOp::Add,
                single: false,
                proved,
                ..
            } if proved & SINGLE_RESULT != 0
        )),
        2,
        "expected both channels to contract into proved FMADD D"
    );
    let fma_guard_id = built.func.domain_guards[1];
    let no_fma = build_with_domains(&unit, None, &at, &|_| false, &|_| false, &|id| {
        id == fma_guard_id
    })
    .unwrap();
    assert_eq!(verify::verify(&no_fma.func), Ok(()));
    assert_eq!(no_fma.func.domain_guards, vec![built.func.domain_guards[0]]);
    assert_eq!(no_fma.func.domain_saved_per_iter.len(), 1);
    assert_eq!(count(&no_fma, |op| matches!(op, Op::Fma { .. })), 0);
    assert_eq!(count(&no_fma, |op| matches!(op, Op::Validate)), 0);

    // 5) Boundary regression (P1): 3 * 3002399751580331 = 2^53 + 1 rounds down
    // to 2^53 in f64 RN, so FMUL then FSUB 2^53 must produce +0.0, NOT FMA 1.0.
    let boundary_code = assemble(|a| {
        row(a, |a| {
            let push_f64 = |a: &mut CodeAssembler, disp: i32, v: f64| {
                let bits = v.to_bits();
                a.mov(dword_ptr(esp + disp), bits as u32).unwrap();
                a.mov(dword_ptr(esp + disp + 4), (bits >> 32) as u32)
                    .unwrap();
            };
            push_f64(a, 0x10, 3.0);
            push_f64(a, 0x18, 3_002_399_751_580_331.0);
            push_f64(a, 0x20, 9_007_199_254_740_992.0); // 2^53
            a.fld(qword_ptr(esp + 0x10)).unwrap();
            a.fmul(qword_ptr(esp + 0x18)).unwrap();
            a.fsub(qword_ptr(esp + 0x20)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    let mut b_at = initial();
    b_at.regs[1] = 1;
    b_at.x87.control = 0x027f; // PC=53, round-to-nearest-even
    b_at.x87.status = 0x20;
    let b_built = differential(&boundary_code, &b_at, |_| {});
    assert_eq!(
        count(&b_built, |op| matches!(op, Op::Fma { .. })),
        0,
        "inexact 2^53 + 1 product must not be proved exact or contracted to FMA"
    );
}

// spec: A64-OPT-4, A64F-FP-5
#[test]
fn phase3_dynamic_mxcsr_sticky_and_f32_sse_input_dedup() {
    // 1) STMXCSR-only loop does not specialize on any MXCSR sticky bits (0x3f)
    // and dynamically observes different entry sticky bits with one compiled IR.
    let stmxcsr_code = assemble(|a| {
        row(a, |a| {
            a.stmxcsr(dword_ptr(edi)).unwrap();
        })
    });
    let (_, _, stmxcsr_built) = built(&stmxcsr_code, &initial());
    assert_eq!(stmxcsr_built.assumed.mxcsr_mask, 0xffc0);
    assert!(stmxcsr_built.func.entry.contains(&Source::Mxcsr));
    for sticky in [0x00u32, 0x03, 0x15, 0x3f] {
        let mut at = initial();
        at.regs[1] = 1;
        at.mxcsr = 0x1f80 | sticky;
        differential(&stmxcsr_code, &at, |_| {});
    }

    // 2) Single-precision SSE chain specializes only on control + PE (0xffe0),
    // deduplicates repeated SSA entry operands, treats cvtsi2ss as non-subnormal,
    // and retains SseInput checks on Op::Fp32 results (which can produce subnormals).
    let f32_chain = assemble(|a| {
        row(a, |a| {
            a.mulss(xmm0, xmm1).unwrap();
            a.addss(xmm0, xmm1).unwrap();
            a.mulss(xmm0, xmm2).unwrap();
            a.movss(dword_ptr(edi), xmm0).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    at.mxcsr = 0x1fa0;
    at.xmm[0][..4].copy_from_slice(&1.5f32.to_le_bytes());
    at.xmm[1][..4].copy_from_slice(&2.0f32.to_le_bytes());
    at.xmm[2][..4].copy_from_slice(&0.5f32.to_le_bytes());
    let built = differential(&f32_chain, &at, |_| {});
    assert_eq!(built.assumed.mxcsr_mask, 0xffe0);
    // 6 operand reads across 3 binary ops: duplicate xmm1 is deduplicated (6 -> 5),
    // while intermediate Op::Fp32 results keep their SseInput checks.
    let f32_checks: usize = built
        .func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .map(|(_, op)| match *op {
            Op::SseInput {
                b, single: true, ..
            } => 1 + usize::from(b.is_some()),
            _ => 0,
        })
        .sum();
    assert_eq!(
        f32_checks, 5,
        "expected duplicate xmm1 to deduplicate while keeping checks on Op::Fp32 intermediates"
    );

    // Adversarial DAZ=0 subnormal input that normalizes: min_subnormal * 2^24.
    let mut sub_at = at.clone();
    sub_at.xmm[0][..4].copy_from_slice(&1u32.to_le_bytes()); // min_subnormal f32
    sub_at.xmm[1][..4].copy_from_slice(&0x4b80_0000u32.to_le_bytes()); // 2^24
    compare(&f32_chain, &sub_at, |_| {}, true);

    // 3) Regression (P1): SUBSS producing an exact subnormal followed by MULSS
    // back into the normal range MUST still raise MXCSR.DE (0x1fa0 -> 0x1fa2).
    let subss_mulss = assemble(|a| {
        row(a, |a| {
            a.subss(xmm0, xmm1).unwrap();
            a.mulss(xmm0, xmm2).unwrap();
            a.stmxcsr(dword_ptr(edi)).unwrap();
        })
    });
    let mut sub_cancel = initial();
    sub_cancel.regs[1] = 1;
    sub_cancel.mxcsr = 0x1fa0;
    sub_cancel.xmm[0][..4].copy_from_slice(&0x0080_0001u32.to_le_bytes());
    sub_cancel.xmm[1][..4].copy_from_slice(&0x0080_0000u32.to_le_bytes());
    sub_cancel.xmm[2][..4].copy_from_slice(&0x4b80_0000u32.to_le_bytes()); // 2^24
    compare(&subss_mulss, &sub_cancel, |_| {}, true);

    // 4) Analogous f64 regression: SUBSD producing an exact subnormal followed by
    // MULSD back into normal range MUST also raise MXCSR.DE (0x1fa0 -> 0x1fa2).
    let subsd_mulsd = assemble(|a| {
        row(a, |a| {
            a.subsd(xmm0, xmm1).unwrap();
            a.mulsd(xmm0, xmm2).unwrap();
            a.stmxcsr(dword_ptr(edi)).unwrap();
        })
    });
    let mut sub_cancel_64 = initial();
    sub_cancel_64.regs[1] = 1;
    sub_cancel_64.mxcsr = 0x1fa0;
    sub_cancel_64.xmm[0][..8].copy_from_slice(&0x0010_0000_0000_0001u64.to_le_bytes());
    sub_cancel_64.xmm[1][..8].copy_from_slice(&0x0010_0000_0000_0000u64.to_le_bytes());
    sub_cancel_64.xmm[2][..8].copy_from_slice(&((1u64 << 53) as f64).to_bits().to_le_bytes());
    compare(&subsd_mulsd, &sub_cancel_64, |_| {}, true);
}

// spec: A64-OPT-2
#[test]
fn phase4_cross_channel_slp_pricing_and_order_preservation() {
    // 1) 4-channel PC=24 affine loop (SINGLE_EXACT == 0 via non-exact f32 sum)
    // packs into .4s (Op::VecFp / Op::VecFma + Op::VecFpToInt), hoists packs to
    // Block(0), and matches Tier-0 across rounding modes and mid-channel faults.
    let emit_ftol = |a: &mut CodeAssembler| {
        a.fnstcw(word_ptr(esp + 0x14)).unwrap();
        a.movzx(eax, word_ptr(esp + 0x14)).unwrap();
        a.or(eax, 0xc00).unwrap();
        a.mov(word_ptr(esp + 0x16), ax).unwrap();
        a.fldcw(word_ptr(esp + 0x16)).unwrap();
        a.fistp(dword_ptr(esp + 0x10)).unwrap();
        a.fldcw(word_ptr(esp + 0x14)).unwrap();
        a.mov(eax, dword_ptr(esp + 0x10)).unwrap();
    };
    let four_ch_single = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        for k in 0..4 {
            a.fld(dword_ptr(esp + 0x20 + k * 4)).unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fadd(dword_ptr(esp + 0x40 + k * 4)).unwrap();
            emit_ftol(a);
            a.mov(dword_ptr(edi + edx * 4 + k * 0x100), eax).unwrap();
        }
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(esp + 0x18)).unwrap();
        a.fld(dword_ptr(esp + 0x18)).unwrap();
        a.inc(edx).unwrap();
        a.cmp(edx, ebx).unwrap();
        a.jl(head).unwrap();
    });
    let unit4 = resident_unit(&four_ch_single);
    let mut at4 = initial();
    at4.regs[2] = 0; // edx
    at4.regs[3] = 8; // ebx
    at4.x87.control = 0x003f; // PC=24, nearest (FISTP chops via FLDCW)
    at4.x87.status = 0x20;
    at4.x87
        .push(adv_cpu_core::floating::fast::extended(1.0 / 64.0));
    at4.x87.push(adv_cpu_core::floating::fast::extended(0.0));
    let built4 =
        build_with_domains(&unit4, None, &at4, &|_| false, &|_| false, &|_| false).unwrap();
    assert_eq!(verify::verify(&built4.func), Ok(()));
    assert!(
        count(&built4, |op| matches!(
            op,
            Op::VecFp { double: false, .. } | Op::VecFma { double: false, .. }
        )) >= 1,
        "expected 4-channel PC=24 loop to emit .4s vector FP/FMA"
    );
    assert_eq!(
        count(&built4, |op| matches!(
            op,
            Op::VecFpToInt { double: false, .. }
        )),
        1,
        "expected 4-channel PC=24 loop to emit one .4s VecFpToInt"
    );
    assert!(
        built4.func.blocks[0]
            .insts
            .iter()
            .any(|(_, op)| matches!(op, Op::Vec(VecOp::Insert32(_), ..))),
        "expected loop-invariant f32 channel packs hoisted into Block(0)"
    );

    // 2) 6-channel PC=53 loop with FMA refused (uncontracted FMUL + FADD + FISTP):
    // 3× .2d pairs share one Dup64 broadcast (scalar 18 -> vec 16 words) and pack.
    let six_ch_double = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        for k in 0..6 {
            a.fld(qword_ptr(esp + 0x20 + k * 8)).unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fadd(dword_ptr(esp + 0x60 + k * 4)).unwrap();
            emit_ftol(a);
            a.mov(dword_ptr(edi + edx * 4 + k * 0x100), eax).unwrap();
        }
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(esp + 0x18)).unwrap();
        a.fld(dword_ptr(esp + 0x18)).unwrap();
        a.inc(edx).unwrap();
        a.cmp(edx, ebx).unwrap();
        a.jl(head).unwrap();
    });
    let unit6 = resident_unit(&six_ch_double);
    let mut at6 = initial();
    at6.regs[2] = 0;
    at6.regs[3] = 8;
    at6.x87.control = 0x023f; // PC=53, nearest (FISTP chops via FLDCW)
    at6.x87.status = 0x20;
    at6.x87
        .push(adv_cpu_core::floating::fast::extended(1.0 / 64.0));
    at6.x87.push(adv_cpu_core::floating::fast::extended(0.0));
    // With FMA enabled (default), 2-wide .2d FMA+FISTP (5 words) is worse than
    // scalar FMADD+FCVT (4 words), so the cost model MUST keep it scalar.
    let built6_fma =
        build_with_domains(&unit6, None, &at6, &|_| false, &|_| false, &|_| false).unwrap();
    assert_eq!(verify::verify(&built6_fma.func), Ok(()));
    assert_eq!(
        count(&built6_fma, |op| matches!(op, Op::VecFma { .. })),
        0,
        "cost model must decline unprofitable .2d DoubleFma"
    );
    // Refusing ONLY the ExactF32 FMA guard leaves uncontracted FMUL+FADD+FISTP
    // (scalar 18 -> vec 16 words, +12 header words). With an unknown dynamic
    // bound (`ebx`), 1-column calls cannot amortize the 12-word header, so SLP
    // must decline.
    let fma_id = built6_fma.func.domain_guards[1];
    let built6_dyn = build_with_domains(&unit6, None, &at6, &|_| false, &|_| false, &|id| {
        id == fma_id
    })
    .unwrap();
    assert_eq!(verify::verify(&built6_dyn.func), Ok(()));
    assert_eq!(
        count(&built6_dyn, |op| matches!(
            op,
            Op::VecFpToInt { double: true, .. }
        )),
        0,
        "unknown trip count must not gamble on unamortized .2d header setup"
    );
    // When the loop has a statically known trip count >= 8 (`xor edx, edx` .. `cmp edx, 8`),
    // the 12-word header strictly amortizes (`12 < 2 * 8`) and 3× .2d pairs pack,
    // sharing one Dup64 broadcast.
    let six_ch_known = assemble(|a| {
        let mut head = a.create_label();
        a.xor(edx, edx).unwrap();
        a.set_label(&mut head).unwrap();
        for k in 0..6 {
            a.fld(qword_ptr(esp + 0x20 + k * 8)).unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fadd(dword_ptr(esp + 0x60 + k * 4)).unwrap();
            emit_ftol(a);
            a.mov(dword_ptr(edi + edx * 4 + k * 0x100), eax).unwrap();
        }
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(esp + 0x18)).unwrap();
        a.fld(dword_ptr(esp + 0x18)).unwrap();
        a.inc(edx).unwrap();
        a.cmp(edx, 8).unwrap();
        a.jl(head).unwrap();
    });
    let unit6_known = resident_unit(&six_ch_known);
    let built6_known_fma =
        build_with_domains(&unit6_known, None, &at6, &|_| false, &|_| false, &|_| false).unwrap();
    let known_fma_id = built6_known_fma.func.domain_guards[1];
    let built6_slp = build_with_domains(&unit6_known, None, &at6, &|_| false, &|_| false, &|id| {
        id == known_fma_id
    })
    .unwrap();
    assert_eq!(verify::verify(&built6_slp.func), Ok(()));
    assert_eq!(
        count(&built6_slp, |op| matches!(
            op,
            Op::VecFpToInt { double: true, .. }
        )),
        3,
        "expected 3× .2d SLP packs across 6 uncontracted PC=53 channels with known trip count"
    );
    assert_eq!(
        count(&built6_slp, |op| matches!(
            op,
            Op::VecUnary(VecUnary::Dup64, _)
        )),
        1,
        "expected one shared Dup64 broadcast across all 3 .2d pairs"
    );

    // 3) Differential check + mid-channel fault recovery order: channels 0 & 1
    // commit before channel 2 faults between `fadd` and `fistp`, exercising
    // `Recipe::VecLane` (st0) and `Recipe::C1Vec` (x87.c1) during cold recovery,
    // and channel 3 never commits.
    let fault_ch = assemble(|a| {
        row(a, |a| {
            // Non-constant bounded f32 inputs via movzx+fild so fp_range proves
            // X87Single (without SINGLE_EXACT) + X87Store even without domain guards.
            a.mov(dword_ptr(esp + 0x18), (1.0f32 / 3.0).to_bits())
                .unwrap();
            a.fld(dword_ptr(esp + 0x18)).unwrap(); // st(0) = x = 1/3 (f32)
            for k in 0..4 {
                a.movzx(eax, byte_ptr(esp + 0x20 + k)).unwrap();
                a.mov(dword_ptr(esp + 0x60 + k * 4), eax).unwrap();
                a.fild(dword_ptr(esp + 0x60 + k * 4)).unwrap();
                a.fstp(qword_ptr(esp + 0xa0 + k * 8)).unwrap();
                a.mov(
                    dword_ptr(esp + 0x40 + k * 4),
                    (10.3f32 + k as f32 * 1.3).to_bits(),
                )
                .unwrap();
            }
            for k in 0..4 {
                a.fld(qword_ptr(esp + 0xa0 + k * 8)).unwrap();
                a.fmul_2(st0, st1).unwrap();
                a.fadd(dword_ptr(esp + 0x40 + k * 4)).unwrap();
                if k == 2 {
                    // Fault right after fadd while st0 = prod_2 and C1 = Add(m_2, c_2).
                    a.mov(dword_ptr(esi), eax).unwrap();
                }
                a.fnstcw(word_ptr(esp + 0x80 + k * 8)).unwrap();
                a.movzx(eax, word_ptr(esp + 0x80 + k * 8)).unwrap();
                a.or(eax, 0xc00).unwrap();
                a.mov(word_ptr(esp + 0x82 + k * 8), ax).unwrap();
                a.fldcw(word_ptr(esp + 0x82 + k * 8)).unwrap();
                a.fistp(dword_ptr(esp + 0x84 + k * 8)).unwrap();
                a.fldcw(word_ptr(esp + 0x80 + k * 8)).unwrap();
                a.mov(eax, dword_ptr(esp + 0x84 + k * 8)).unwrap();
                a.mov(dword_ptr(edi + k * 4), eax).unwrap();
            }
            a.fstp(st0).unwrap();
        })
    });
    let init_fault_mem = |m: &mut Memory| {
        m.write(FRAME + 0x20, &[7, 13, 29, 43]).unwrap();
    };
    let mut f_at = initial();
    f_at.regs[1] = 1;
    f_at.regs[6] = DATA + 0x80; // mapped esi for normal differential run
    f_at.x87.control = 0x003f; // PC=24, nearest (FISTP chops via FLDCW)
    f_at.x87.status = 0x20;
    let built_f = differential(&fault_ch, &f_at, init_fault_mem);
    assert!(
        count(&built_f, |op| matches!(op, Op::VecFp { double: false, .. })) >= 2,
        "expected fault_ch to pack into .4s VecFp"
    );
    assert_eq!(
        count(&built_f, |op| matches!(
            op,
            Op::VecFpToInt { double: false, .. }
        )),
        1,
        "expected fault_ch to emit one .4s VecFpToInt"
    );
    assert!(
        built_f.func.records.iter().any(|r| {
            r.x87.as_ref().is_some_and(|x| {
                x.stack
                    .iter()
                    .flatten()
                    .any(|loc| matches!(loc, Location::Recipe(Recipe::VecLane { .. })))
                    && matches!(x.c1, Some(Location::Recipe(Recipe::C1Vec { .. })))
            })
        }),
        "expected cold recovery records to rewrite st0/C1 to Recipe::VecLane + Recipe::C1Vec"
    );

    // Now point esi to an unmapped address: channel 2 must fault after 0 & 1 wrote.
    let mut bad_at = f_at.clone();
    bad_at.regs[6] = 0x9000_0000;
    compare(&fault_ch, &bad_at, init_fault_mem, true);
}

// spec: A64-OPT-2, A64-OPT-3
#[test]
fn phase1_domain_guard_recognizes_dec_jne_countdown_loop() {
    let code = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        a.fld(qword_ptr(esp + 0x20)).unwrap();
        a.fmul_2(st0, st1).unwrap();
        a.fadd(dword_ptr(esp + 0x28)).unwrap();
        a.fistp(dword_ptr(esp + 0x10)).unwrap();
        a.mov(eax, dword_ptr(esp + 0x10)).unwrap();
        a.mov(dword_ptr(edi + edx * 4), eax).unwrap();
        a.fst(dword_ptr(esp + 0x40 + edx * 4)).unwrap();
        a.fld(dword_ptr(esp + 0x40 + edx * 4)).unwrap();
        a.fsub(dword_ptr(esp + 0x40 + edx * 4)).unwrap();
        a.faddp(st1, st0).unwrap();
        a.fadd_2(st0, st1).unwrap();
        a.fstp(dword_ptr(esp + 0x18)).unwrap();
        a.fld(dword_ptr(esp + 0x18)).unwrap();
        a.inc(edx).unwrap();
        a.dec(ecx).unwrap();
        a.jne(head).unwrap();
    });
    let unit = resident_unit(&code);

    for pc_ctrl in [0x023fu16, 0x003fu16] {
        let mut at = initial();
        at.regs[1] = 8; // ecx = 8 countdown trips
        at.regs[2] = 0; // edx = 0
        at.x87.control = pc_ctrl;
        at.x87.status = 0x20;
        at.x87
            .push(adv_cpu_core::floating::fast::extended(1.0 / 64.0));
        at.x87.push(adv_cpu_core::floating::fast::extended(0.0));

        let built = build_with_domains(&unit, None, &at, &|_| false, &|_| false, &|_| false)
            .expect("DEC/JNE domain-guarded build");
        assert_eq!(verify::verify(&built.func), Ok(()));
        assert!(
            !built.func.domain_guards.is_empty(),
            "DEC/JNE countdown latch must emit Block(0) DomainGuard for pc={pc_ctrl:#x}"
        );
        assert!(
            built.func.blocks[0]
                .insts
                .iter()
                .any(|(_, op)| matches!(op, Op::DomainGuard { .. })),
            "expected Block(0) DomainGuard for DEC/JNE pc={pc_ctrl:#x}"
        );
        assert_eq!(
            count(&built, |op| matches!(op, Op::Fp(.., false))),
            0,
            "no unproved Op::Fp should remain for DEC/JNE pc={pc_ctrl:#x}"
        );
        assert_eq!(
            count(&built, |op| matches!(
                op,
                Op::X87Store { proved: false, .. }
            )),
            0,
            "no unproved Op::X87Store should remain for DEC/JNE pc={pc_ctrl:#x}"
        );
    }
}

// spec: A64-OPT-4, A64-OPT-5, A64-OPT-6
#[test]
fn track_d_ssa_fp_validate_and_direct_extract32_store() {
    // 1) Pure `+ −` DAG decouples validation into `Op::FpValidate` at the sink,
    // handles normal values, exact `±0.0` cancellation, and fails cleanly on overflow/NaN.
    let dag = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fadd(qword_ptr(esi + 8)).unwrap();
            a.fsub(qword_ptr(esi + 16)).unwrap();
            a.fadd(qword_ptr(esi + 24)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    for (vals, expect_fail) in [
        ([1.25f64, 2.5, 0.75, 4.0], false),
        ([3.0, 2.0, 5.0, 0.0], false),    // exact 0.0 sink
        ([1e308, 1e308, 0.0, 1.0], true), // overflow in intermediate Add propagates to sink
    ] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        let built = compare(
            &dag,
            &at,
            |m| {
                for (i, v) in vals.iter().enumerate() {
                    m.write(DATA + i as u32 * 8, &v.to_le_bytes()).unwrap();
                }
            },
            expect_fail,
        );
        assert!(
            count(&built, |op| matches!(op, Op::FpValidate { .. })) >= 1,
            "pure Add/Sub DAG must emit explicit SSA Op::FpValidate"
        );
        assert!(
            !built.func.deferred_fp.is_empty(),
            "pure Add/Sub DAG must mark intermediate/sink Op::Fp as deferred"
        );
    }

    // 2) `movss [edi], xmm0` stores directly from V register (no GPR round-trip).
    let store_ss = assemble(|a| {
        row(a, |a| {
            a.movss(xmm0, dword_ptr(esi)).unwrap();
            a.addss(xmm0, dword_ptr(esi + 4)).unwrap();
            a.movss(dword_ptr(edi), xmm0).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    at.mxcsr = 0x1fa0;
    let built = differential(&store_ss, &at, |m| {
        m.write(DATA, &1.5f32.to_le_bytes()).unwrap();
        m.write(DATA + 4, &2.25f32.to_le_bytes()).unwrap();
    });
    let lowered = super::super::back::lower(&built.func);
    // `vstr_reg(VMem::S, ...)` has top bits 0xBC20_6800 (size=10, V=1, opc=00).
    assert!(
        lowered
            .words
            .iter()
            .any(|&w| (w & 0xffe0_fc00) == 0xbc20_6800 || (w & 0xffe0_fc00) == 0xbc20_4800),
        "expected direct VMem::S store for single-use Extract32"
    );
}

// spec: A64-OPT-4, A64-OPT-5, A64F-FP-5
#[test]
fn track_d_admits_x87_pc64_directed_rounding_sqrt_round_and_merge_c1() {
    // 1) PC64 (0x037f): exact f64 arithmetic stays in opt; inexact bails cleanly.
    let pc64 = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fadd(qword_ptr(esi + 8)).unwrap();
            a.fmul(qword_ptr(esi + 16)).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    for (vals, expect_fail) in [
        ([1.5f64, 2.25, 4.0], false),         // exact
        ([1.0, 2.0f64.powi(-53), 1.0], true), // inexact -> bails to 80-bit
    ] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = 0x037f;
        at.x87.status = 0x20;
        let built = compare(
            &pc64,
            &at,
            |m| {
                for (i, v) in vals.iter().enumerate() {
                    m.write(DATA + i as u32 * 8, &v.to_le_bytes()).unwrap();
                }
            },
            expect_fail,
        );
        assert!(count(&built, |op| matches!(op, Op::X87Arith { pc: 3, .. })) >= 2);
    }

    // 2) Directed rounding (RD=0x067f, RU=0x0a7f, RZ=0x0e7f) for PC53, PC24, and f32 store.
    let directed = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fadd(qword_ptr(esi + 8)).unwrap();
            a.fstp(dword_ptr(edi)).unwrap();
        })
    });
    for (control, rhs, expect_fail) in [
        (0x067fu16, -0.3f64, false),
        (0x0a7f, -0.3f64, false),
        (0x0e7f, -0.3f64, false),
        (0x047f, f64::from(-0.3f32), false),
        (0x087f, f64::from(-0.3f32), false),
        (0x0c7f, f64::from(-0.3f32), false),
        (0x047f, -0.3f64, true), // non-binary32 operand under PC24 bails cleanly
    ] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = control;
        at.x87.status = 0x20;
        compare(
            &directed,
            &at,
            |m| {
                m.write(DATA, &1.0f64.to_le_bytes()).unwrap();
                m.write(DATA + 8, &rhs.to_le_bytes()).unwrap();
            },
            expect_fail,
        );
    }

    // 3) `fsqrt` and `frndint` across rounding modes (resident path; synthetic
    // range proof does not model `fsqrt`/`frndint`).
    let sqrt_rnd = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fsqrt().unwrap();
            a.frndint().unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    for control in [0x027fu16, 0x067f, 0x0a7f, 0x0e7f] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.control = control;
        at.x87.status = 0x20;
        let mut mem_opt = memory(&sqrt_rnd);
        mem_opt.write(DATA, &2.0f64.to_le_bytes()).unwrap();
        let unit = resident_unit(&sqrt_rnd);
        let built = build_with(&unit, None, &at, &|_| false, &|_| false).unwrap();
        assert_eq!(verify::verify(&built.func), Ok(()));
        super::super::back::lower_resident(&built.func, &built.assumed, &built.func.entry, false);
        let run = eval::run(
            &built.func,
            &params(&built.func, &at, &mut mem_opt),
            &mut mem_opt,
            1000,
        );
        assert!(matches!(run.outcome, eval::Outcome::Exit(_)));
        let mut mem_ref = memory(&sqrt_rnd);
        mem_ref.write(DATA, &2.0f64.to_le_bytes()).unwrap();
        let mut ref_cpu = at.clone();
        let stop = CODE + sqrt_rnd.len() as u32;
        let mut interp = Interpreter::new();
        while ref_cpu.eip != stop {
            assert_eq!(interp.step(&mut ref_cpu, &mut mem_ref), Step::Executed);
        }
        let mut opt_out = [0u8; 8];
        let mut ref_out = [0u8; 8];
        mem_opt.read_into(DATA + 256, &mut opt_out).unwrap();
        mem_ref.read_into(DATA + 256, &mut ref_out).unwrap();
        assert_eq!(opt_out, ref_out, "control={control:#06x}");
        assert_eq!(count(&built, |op| matches!(op, Op::X87Sqrt { .. })), 1);
        assert_eq!(count(&built, |op| matches!(op, Op::X87Round { .. })), 1);
    }

    // 4) `merge_c1` joins two distinct `C1::Round` recipes (Add vs Mul) without Reject::StaticX87.
    let merge_round = assemble(|a| {
        row(a, |a| {
            let mut mul_arm = a.create_label();
            let mut join = a.create_label();
            a.mov(eax, dword_ptr(esi + 16)).unwrap();
            a.fld(qword_ptr(esi)).unwrap();
            a.test(eax, eax).unwrap();
            a.jnz(mul_arm).unwrap();
            a.fadd(qword_ptr(esi + 8)).unwrap();
            a.jmp(join).unwrap();
            a.set_label(&mut mul_arm).unwrap();
            a.fmul(qword_ptr(esi + 8)).unwrap();
            a.set_label(&mut join).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
        })
    });
    for selector in [0u32, 1] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        differential(&merge_round, &at, |m| {
            m.write(DATA, &1.5f64.to_le_bytes()).unwrap();
            m.write(DATA + 8, &(1.0 + f64::EPSILON * 0.75).to_le_bytes())
                .unwrap();
            m.write(DATA + 16, &selector.to_le_bytes()).unwrap();
        });
    }
}

// spec: A64-OPT-4, A64-OPT-6
#[test]
fn track_d_admits_x87_compares_sahf_fold_fcomi_fcmov_ftst_fxam() {
    let run_resident = |code: &[u8], at: &CpuState, init: &dyn Fn(&mut Memory)| -> Built {
        let mut mem_opt = memory(code);
        init(&mut mem_opt);
        let unit = resident_unit(code);
        let built = build_with(&unit, None, at, &|_| false, &|_| false).unwrap();
        assert_eq!(verify::verify(&built.func), Ok(()));
        super::super::back::lower_resident(&built.func, &built.assumed, &built.func.entry, false);
        let run = eval::run(
            &built.func,
            &params(&built.func, at, &mut mem_opt),
            &mut mem_opt,
            1000,
        );
        let eval::Outcome::Exit(id) = run.outcome else {
            panic!("expected normal exit, got {:?}", run.outcome);
        };
        let mut mem_ref = memory(code);
        init(&mut mem_ref);
        let mut ref_cpu = at.clone();
        let stop = CODE + code.len() as u32;
        let mut interp = Interpreter::new();
        while ref_cpu.eip != stop {
            assert_eq!(interp.step(&mut ref_cpu, &mut mem_ref), Step::Executed);
        }
        let mut opt_out = [0u8; 32];
        let mut ref_out = [0u8; 32];
        mem_opt.read_into(DATA + 256, &mut opt_out).unwrap();
        mem_ref.read_into(DATA + 256, &mut ref_out).unwrap();
        assert_eq!(opt_out, ref_out, "output memory mismatch for exit {id:?}");
        built
    };

    // 1) `fcom` + `fnstsw ax` + `sahf` folds to `FlagKind::X87CompareFold` when AX is dead.
    let fcom_sahf = assemble(|a| {
        row(a, |a| {
            let mut less = a.create_label();
            let mut done = a.create_label();
            a.fld(qword_ptr(esi)).unwrap();
            a.fcomp(qword_ptr(esi + 8)).unwrap();
            a.fnstsw(ax).unwrap();
            a.sahf().unwrap();
            a.jb(less).unwrap();
            a.mov(eax, 0).unwrap();
            a.jmp(done).unwrap();
            a.set_label(&mut less).unwrap();
            a.mov(eax, 1).unwrap();
            a.set_label(&mut done).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
        })
    });
    for (x, y) in [(1.0f64, 2.0f64), (2.0, 2.0), (3.0, 2.0)] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        let built = run_resident(&fcom_sahf, &at, &|m| {
            m.write(DATA, &x.to_le_bytes()).unwrap();
            m.write(DATA + 8, &y.to_le_bytes()).unwrap();
        });
        assert!(
            count(&built, |op| matches!(
                op,
                Op::Flags {
                    kind: FlagKind::X87CompareFold,
                    ..
                }
            )) >= 1,
            "expected fcom+fnstsw+sahf fold"
        );
    }

    // 2) `fcomi` + `fcmovb` + `ftst` + `fxam` + `fucomip` (via `Fast::Compare` with `flag_compare`).
    let x87_misc = assemble(|a| {
        row(a, |a| {
            a.fld(qword_ptr(esi + 8)).unwrap();
            a.fld(qword_ptr(esi)).unwrap();
            a.fcomi(st0, st1).unwrap();
            a.fcmovb(st0, st1).unwrap();
            a.ftst().unwrap();
            a.fxam().unwrap();
            a.fnstsw(ax).unwrap();
            a.mov(dword_ptr(edi), eax).unwrap();
            a.fucomip(st0, st1).unwrap();
            a.setb(al).unwrap();
            a.movzx(eax, al).unwrap();
            a.mov(dword_ptr(edi + 16), eax).unwrap();
            a.fstp(qword_ptr(edi + 8)).unwrap();
        })
    });
    for (x, y) in [(1.5f64, 3.5f64), (4.5, 2.0), (-0.0, -2.5), (0.0, 0.0)] {
        let mut at = initial();
        at.regs[1] = 1;
        at.x87.status = 0x20;
        let built = run_resident(&x87_misc, &at, &|m| {
            m.write(DATA, &x.to_le_bytes()).unwrap();
            m.write(DATA + 8, &y.to_le_bytes()).unwrap();
        });
        assert!(count(&built, |op| matches!(op, Op::X87Exam(_))) >= 1);
        assert!(
            count(&built, |op| matches!(
                op,
                Op::Flags {
                    kind: FlagKind::OrderedCompare,
                    width: 10,
                    ..
                }
            )) >= 1
        );
        assert!(
            count(&built, |op| matches!(
                op,
                Op::Flags {
                    kind: FlagKind::UnorderedCompare,
                    width: 10,
                    ..
                }
            )) >= 1
        );
    }
}

// spec: A64-OPT-4, A64F-FP-5
#[test]
fn track_d_admits_sse_compares_packed_fp_minmax_sqrt_and_cvt() {
    let sse_suite = assemble(|a| {
        row(a, |a| {
            a.movups(xmm0, xmmword_ptr(esi)).unwrap();
            a.movups(xmm1, xmmword_ptr(esi + 16)).unwrap();
            a.addps(xmm2, xmm0).unwrap();
            a.mulps(xmm2, xmm1).unwrap();
            a.minps(xmm2, xmm1).unwrap();
            a.maxps(xmm2, xmm0).unwrap();
            a.sqrtps(xmm2, xmm2).unwrap();
            a.cvtps2pd(xmm3, xmm2).unwrap();
            a.addpd(xmm3, xmm3).unwrap();
            a.minsd(xmm3, xmm3).unwrap();
            a.sqrtsd(xmm3, xmm3).unwrap();
            a.cvtpd2ps(xmm4, xmm3).unwrap();
            a.cvtss2sd(xmm5, xmm4).unwrap();
            a.cvtsd2ss(xmm5, xmm5).unwrap();
            a.ucomiss(xmm0, xmm1).unwrap();
            a.setb(al).unwrap();
            a.comiss(xmm1, xmm0).unwrap();
            a.seta(bl).unwrap();
            a.cvtss2si(edx, xmm4).unwrap();
            a.cvtsd2si(ebp, xmm3).unwrap();
            a.movups(xmmword_ptr(edi), xmm2).unwrap();
            a.mov(dword_ptr(edi + 16), edx).unwrap();
            a.mov(dword_ptr(edi + 20), ebp).unwrap();
        })
    });
    let mut at = initial();
    at.regs[1] = 1;
    at.mxcsr = 0x1fa0;
    at.xmm[2] = [0u8; 16];
    let init = |m: &mut Memory| {
        for (i, v) in [1.0f32, 4.0, 9.0, 16.0].iter().enumerate() {
            m.write(DATA + i as u32 * 4, &v.to_le_bytes()).unwrap();
        }
        for (i, v) in [2.0f32, 3.0, 5.0, 7.0].iter().enumerate() {
            m.write(DATA + 16 + i as u32 * 4, &v.to_le_bytes()).unwrap();
        }
    };
    let mut mem_opt = memory(&sse_suite);
    init(&mut mem_opt);
    let mut unit = Unit::default();
    unit.build(
        &mut mem_opt,
        CODE,
        &[CODE + sse_suite.len() as u32],
        &|_, _| None,
        &|_| None,
        true,
    );
    let built = build_with(&unit, None, &at, &|_| false, &|_| false).unwrap();
    assert_eq!(verify::verify(&built.func), Ok(()));
    super::super::back::lower_resident(&built.func, &built.assumed, &built.func.entry, false);
    let run = eval::run(
        &built.func,
        &params(&built.func, &at, &mut mem_opt),
        &mut mem_opt,
        1000,
    );
    assert!(matches!(run.outcome, eval::Outcome::Exit(_)));
    let mut mem_ref = memory(&sse_suite);
    init(&mut mem_ref);
    let mut ref_cpu = at.clone();
    let stop = CODE + sse_suite.len() as u32;
    let mut interp = Interpreter::new();
    while ref_cpu.eip != stop {
        assert_eq!(interp.step(&mut ref_cpu, &mut mem_ref), Step::Executed);
    }
    let mut opt_out = [0u8; 24];
    let mut ref_out = [0u8; 24];
    mem_opt.read_into(DATA + 256, &mut opt_out).unwrap();
    mem_ref.read_into(DATA + 256, &mut ref_out).unwrap();
    assert_eq!(opt_out, ref_out);
    assert!(count(&built, |op| matches!(op, Op::SsePackedFp { .. })) >= 3);
    assert!(count(&built, |op| matches!(op, Op::SseMinMax { .. })) >= 3);
    assert!(count(&built, |op| matches!(op, Op::SseSqrt { .. })) >= 2);
    assert!(count(&built, |op| matches!(op, Op::SseConvert { .. })) >= 4);
    assert!(count(&built, |op| matches!(op, Op::SseScalarToInt { .. })) >= 2);
}

fn wave2c_compile_resident(
    body: impl FnOnce(&mut CodeAssembler, CodeLabel),
    at: &CpuState,
) -> (Built, super::super::back::Lowered) {
    let code = assemble(|a| {
        let mut head = a.create_label();
        a.set_label(&mut head).unwrap();
        body(a, head);
    });
    let unit = resident_unit(&code);
    let mut at = at.clone();
    at.eip = CODE;
    let built = build_with_domains(&unit, None, &at, &|_| false, &|_| false, &|_| false)
        .expect("resident form builds");
    assert_eq!(verify::verify(&built.func), Ok(()));
    let lowered =
        super::super::back::lower_resident(&built.func, &built.assumed, &built.func.entry, false);
    (built, lowered)
}

fn wave2c_fp_state(control: u16) -> CpuState {
    let mut at = initial();
    at.regs = [
        0,
        32,
        0,
        DATA + 0x800,
        FRAME,
        DATA + 0x80,
        DATA,
        DATA + 0x400,
    ];
    at.x87.control = control;
    at.x87.status = 0x20;
    at
}

// spec: A64-MEM-1, A64-OPT-4, A64-OPT-5, A64-OPT-6
#[test]
fn wave2c_hoisted_fp_neg_abs_masks_unroll2_ldp_stp_ld1r_fmul_elem_and_fcmp_zero() {
    use super::super::loops;

    // 1) f32 strip with fabs + fchs + * st(1) (by-element FMUL) + [ebx] (stride==0 LD1R)
    let mut at = wave2c_fp_state(0x003f);
    at.x87
        .push(adv_cpu_core::floating::fast::extended(f64::from(1.25f32)));
    let (built, lowered) = wave2c_compile_resident(
        |a, head| {
            a.fld(dword_ptr(esi)).unwrap();
            a.fabs().unwrap();
            a.fchs().unwrap();
            a.fmul_2(st0, st1).unwrap();
            a.fadd(dword_ptr(ebx)).unwrap();
            a.fstp(dword_ptr(edi)).unwrap();
            a.add(esi, 4).unwrap();
            a.add(edi, 4).unwrap();
            a.dec(ecx).unwrap();
            a.jne(head).unwrap();
        },
        &at,
    );
    let batches = loops::plan(&built.func, &[&loops::vector::Vector], false);
    assert_eq!(batches.len(), 1, "expected FP vector strip plan");
    assert!(
        batches[0].plan.body.has_unroll2(),
        "expected 2x unrolled FP strip body"
    );

    let is_ldp_q = |w: u32| (w & 0xffc0_0000) == 0xad40_0000;
    let is_stp_q = |w: u32| (w & 0xffc0_0000) == 0xad00_0000;
    let is_vld1r = |w: u32| (w & 0xbfff_f000) == 0x0d40_c000;
    let is_vfmul_elem = |w: u32| (w & 0xbf80_f400) == 0x0f80_9000;
    let is_sign_mask_movz =
        |w: u32| (w & 0xffe0_0000) == 0x52a0_0000 && matches!((w >> 5) & 0xffff, 0x8000 | 0x7fff);

    let first_ldp_q = lowered
        .words
        .iter()
        .position(|&w| is_ldp_q(w))
        .expect("expected 2x unroll LDP Q load");
    let last_stp_q = lowered
        .words
        .iter()
        .rposition(|&w| is_stp_q(w))
        .expect("expected 2x unroll STP Q store");
    assert!(
        lowered.words.iter().any(|&w| is_vld1r(w)),
        "expected LD1R for stride==0 broadcast load"
    );
    assert!(
        lowered.words.iter().any(|&w| is_vfmul_elem(w)),
        "expected by-element FMUL for vector * loop-invariant scalar"
    );
    let mask_positions: Vec<usize> = lowered
        .words
        .iter()
        .enumerate()
        .filter_map(|(idx, &w)| is_sign_mask_movz(w).then_some(idx))
        .collect();
    assert!(
        !mask_positions.is_empty(),
        "expected sign-mask MOVZ materialization for fabs/fchs"
    );
    assert!(
        mask_positions.iter().all(|&pos| pos < first_ldp_q),
        "sign-mask MOVZ must be hoisted into preheader before the inner loop (masks={mask_positions:?}, first_ldp_q={first_ldp_q})"
    );
    assert!(
        !lowered.words[first_ldp_q..=last_stp_q]
            .iter()
            .any(|&w| is_sign_mask_movz(w)),
        "sign-mask MOVZ must not appear inside the unrolled strip loop"
    );

    // 2) AoS 2-, 3- (out-of-order channels), and 4-channel float strip loads emit LD2/LD3/LD4.
    let at_aos = wave2c_fp_state(0x003f);
    for (channels, offsets, expected_op) in [
        (2u32, vec![0i32, 4], 0x8000u32),
        (3u32, vec![8, 0, 4], 0x4000u32),
        (4u32, vec![0, 4, 8, 12], 0x0000u32),
    ] {
        let stride = (channels * 4) as i32;
        let (_, lowered_aos) = wave2c_compile_resident(
            |a, head| {
                a.fld(dword_ptr(esi + offsets[0])).unwrap();
                for &off in &offsets[1..] {
                    a.fadd(dword_ptr(esi + off)).unwrap();
                }
                a.fstp(dword_ptr(edi)).unwrap();
                a.add(esi, stride).unwrap();
                a.add(edi, 4).unwrap();
                a.dec(ecx).unwrap();
                a.jne(head).unwrap();
            },
            &at_aos,
        );
        assert!(
            lowered_aos
                .words
                .iter()
                .any(|&w| (w & 0xbfff_f000) == (0x0c40_0000 | expected_op)),
            "expected LD{channels} interleaved load for {channels}-channel AoS offsets {offsets:?}"
        );
    }

    // 3) Zero comparison (`ftst`) lowers via `FCMP #0.0` / `FCMPE #0.0`.
    let at_cmp = wave2c_fp_state(0x023f);
    let (_, lowered_cmp) = wave2c_compile_resident(
        |a, head| {
            a.fld(qword_ptr(esi)).unwrap();
            a.ftst().unwrap();
            a.fnstsw(ax).unwrap();
            a.fstp(st0).unwrap();
            a.mov(word_ptr(edi), ax).unwrap();
            a.add(esi, 8).unwrap();
            a.add(edi, 2).unwrap();
            a.dec(ecx).unwrap();
            a.jne(head).unwrap();
        },
        &at_cmp,
    );
    assert!(
        lowered_cmp
            .words
            .iter()
            .any(|&w| (w & 0xffbf_fc0f) == 0x1e20_2008),
        "expected FCMP/FCMPE #0.0 for floating zero comparison"
    );
}

// spec: A64-MEM-1, A64-OPT-4, A64-OPT-5, A64-OPT-6
#[test]
fn wave2c_pow2_div_to_mul_loop_reduction_and_a64_mem1_guard_band_vs_compact() {
    use super::super::loops;

    // 1) Proved power-of-2 division on bounded integer-converted f64 -> Mul by 2^-k,
    // while unproved general f64 division stays Div.
    let at = wave2c_fp_state(0x023f);
    let (built_proved, _) = wave2c_compile_resident(
        |a, head| {
            a.movzx(eax, byte_ptr(esi)).unwrap();
            a.mov(dword_ptr(esp + 0x10), eax).unwrap();
            a.fild(dword_ptr(esp + 0x10)).unwrap();
            a.fld1().unwrap();
            a.fadd_2(st0, st0).unwrap(); // 2.0
            a.fadd_2(st0, st0).unwrap(); // 4.0
            a.fdivp(st1, st0).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
            a.inc(esi).unwrap();
            a.add(edi, 8).unwrap();
            a.dec(ecx).unwrap();
            a.jne(head).unwrap();
        },
        &at,
    );
    assert_eq!(
        count(&built_proved, |op| matches!(
            op,
            Op::Fp(FpOp::Div, ..) | Op::X87Single(FpOp::Div, ..) | Op::SseFp64(FpOp::Div, ..)
        )),
        0,
        "proved bounded u8 / 4.0 must eliminate Op::Fp(Div)"
    );
    assert!(
        count(&built_proved, |op| matches!(op, Op::Fp(FpOp::Mul, ..))) >= 1,
        "proved bounded u8 / 4.0 must rewrite to Op::Fp(Mul) by 0.25"
    );

    let (built_unproved, _) = wave2c_compile_resident(
        |a, head| {
            a.fld(qword_ptr(esi)).unwrap();
            a.fld1().unwrap();
            a.fadd_2(st0, st0).unwrap(); // 2.0
            a.fdivp(st1, st0).unwrap();
            a.fstp(qword_ptr(edi)).unwrap();
            a.add(esi, 8).unwrap();
            a.add(edi, 8).unwrap();
            a.dec(ecx).unwrap();
            a.jne(head).unwrap();
        },
        &at,
    );
    assert!(
        count(&built_unproved, |op| matches!(op, Op::Fp(FpOp::Div, ..))) >= 1,
        "unproved general f64 / 2.0 must NOT rewrite to Mul"
    );

    // 2) Loop exact-integer reduction vectorizes (`sfaddp`), while general float loop
    // reduction is strictly REJECTED.
    let mut at_red = wave2c_fp_state(0x023f);
    at_red.x87.push(adv_cpu_core::floating::fast::extended(0.0));
    let (built_int_red, lowered_int_red) = wave2c_compile_resident(
        |a, head| {
            a.fild(dword_ptr(esi)).unwrap();
            a.faddp(st1, st0).unwrap();
            a.add(esi, 4).unwrap();
            a.dec(ecx).unwrap();
            a.jne(head).unwrap();
        },
        &at_red,
    );
    assert_eq!(
        loops::plan(&built_int_red.func, &[&loops::vector::Vector], false).len(),
        1,
        "exact-integer i32->f64 loop reduction must vectorize"
    );
    let is_sfaddp = |w: u32| (w & 0xffbf_fc00) == 0x7e30_d800;
    assert!(
        lowered_int_red.words.iter().any(|&w| is_sfaddp(w)),
        "expected scalar pairwise FADDP in exact-integer reduction epilogue"
    );

    let (built_float_red, _) = wave2c_compile_resident(
        |a, head| {
            a.fadd(qword_ptr(esi)).unwrap();
            a.add(esi, 8).unwrap();
            a.dec(ecx).unwrap();
            a.jne(head).unwrap();
        },
        &at_red,
    );
    assert!(
        loops::plan(&built_float_red.func, &[&loops::vector::Vector], false).is_empty(),
        "general float loop reduction MUST NOT be vectorized/reassociated"
    );

    // 3) A64-MEM-1 guard-band immediate folding & LDP/STP on non-compact vs compact layout.
    let at_mem = wave2c_fp_state(0x023f);
    let build_mem_loop = || {
        wave2c_compile_resident(
            |a, head| {
                a.mov(eax, dword_ptr(esi)).unwrap();
                a.mov(edx, dword_ptr(esi + 4)).unwrap();
                a.add(eax, dword_ptr(esi + 16)).unwrap();
                a.mov(dword_ptr(edi), eax).unwrap();
                a.mov(dword_ptr(edi + 4), edx).unwrap();
                a.mov(dword_ptr(edi + 8), eax).unwrap();
                a.mov(dword_ptr(edi + 12), edx).unwrap();
                a.add(esi, 20).unwrap();
                a.add(edi, 16).unwrap();
                a.dec(ecx).unwrap();
                a.jne(head).unwrap();
            },
            &at_mem,
        )
    };

    let is_guest_ldp_w = |w: u32| (w & 0xffc0_03e0) == (0x2940_0000 | (17 << 5));
    let is_guest_stp_w = |w: u32| (w & 0xffc0_03e0) == (0x2900_0000 | (17 << 5));
    let is_ldr_w_u_16 = |w: u32| (w & 0xffff_ffe0) == (0xb940_0000 | (4 << 10) | (17 << 5));

    if !adv_cpu_core::virtual_memory::GuestWindow::compact() {
        let (_, lowered_guard) = build_mem_loop();
        assert!(
            lowered_guard.words.iter().any(|&w| is_guest_ldp_w(w)),
            "non-compact A64-MEM-1 must pair adjacent [esi]/[esi+4] loads into LDP W"
        );
        assert!(
            lowered_guard.words.iter().any(|&w| is_guest_stp_w(w)),
            "non-compact A64-MEM-1 must pair adjacent [edi+8]/[edi+12] stores into STP W"
        );
        assert!(
            lowered_guard.words.iter().any(|&w| is_ldr_w_u_16(w)),
            "non-compact A64-MEM-1 must fold [esi+16] into direct immediate LDR W [x17, #16]"
        );
    }

    let (_, lowered_compact) = super::super::back::with_compact_window(true, build_mem_loop);
    assert!(
        !lowered_compact.words.iter().any(|&w| is_guest_ldp_w(w)),
        "compact window MUST NOT emit unguarded guest LDP W"
    );
    assert!(
        !lowered_compact.words.iter().any(|&w| is_guest_stp_w(w)),
        "compact window MUST NOT emit unguarded guest STP W"
    );
    assert!(
        !lowered_compact.words.iter().any(|&w| is_ldr_w_u_16(w)),
        "compact window MUST NOT fold [esi+16] into immediate LDR W [x17, #16]"
    );
}

// spec: A64-OPT-1, A64-OPT-6, A64-OPT-9
#[test]
fn string_loads_assume_a_clear_direction_flag() {
    let code = resident_loop(|a| {
        a.cld().unwrap();
        a.lodsd().unwrap();
        a.add(ebx, eax).unwrap();
        a.lodsb().unwrap();
        a.add(ebx, eax).unwrap();
        a.cmp(ebx, 0x4000_0000).unwrap();
        a.lodsw().unwrap();
        // The loads leave the comparison's flags.
        a.adc(ebx, eax).unwrap();
        a.mov(dword_ptr(edi), ebx).unwrap();
        a.add(edi, 4).unwrap();
    });
    let bytes: Vec<u8> = (0..64u32).map(|i| (i * 73 + 41) as u8).collect();
    let mut at = initial();
    at.regs[1] = 5;
    let unit = resident_unit(&code);
    let built = build_with(&unit, None, &at, &|_| false, &|_| false).unwrap();
    assert_eq!(verify::verify(&built.func), Ok(()));
    assert!(built.assumed.forward);
    super::super::back::lower_resident(&built.func, &built.assumed, &built.func.entry, false);

    let mut optimized = memory(&code);
    optimized.write(DATA, &bytes).unwrap();
    let params = params(&built.func, &at, &mut optimized);
    let run = eval::run(&built.func, &params, &mut optimized, 1000);
    let eval::Outcome::Exit(exit) = run.outcome else {
        panic!("{:?}", run.outcome);
    };
    let mut expected = memory(&code);
    expected.write(DATA, &bytes).unwrap();
    let mut cpu = at.clone();
    let mut interpreter = Interpreter::new();
    while cpu.eip != CODE + code.len() as u32 {
        assert_eq!(interpreter.step(&mut cpu, &mut expected), Step::Executed);
    }
    assert_eq!(built.func.records[exit.0 as usize].eip, u64::from(cpu.eip));
    let output = |memory: &mut Memory| {
        let mut out = [0; 20];
        memory.read_into(DATA + 256, &mut out).unwrap();
        out
    };
    assert_eq!(output(&mut optimized), output(&mut expected));

    // The facts do not hold backward, and no form is built there.
    at.eflags |= crate::facts::DIRECTION;
    let entry = &built.func.entry;
    assert!(super::super::admit(entry, &built.assumed, &at, |_, _| 0).is_none());
    assert!(!crate::facts::Key::resident(&built.assumed, 0).holds(&at));
    assert!(matches!(
        build_with(&unit, None, &at, &|_| false, &|_| false),
        Err(Reject::Mode(0))
    ));

    // Setting DF and repeated loads stay in Tier-1.
    for (at, code) in [
        (
            1,
            resident_loop(|a| {
                a.lodsd().unwrap();
                a.std().unwrap();
            }),
        ),
        (0, resident_loop(|a| a.rep().lodsd().unwrap())),
    ] {
        let unit = resident_unit(&code);
        assert!(matches!(
            build_with(&unit, None, &initial(), &|_| false, &|_| false),
            Err(Reject::Unsupported(i)) if i == at
        ));
    }
}
