//! The oracle fetches anew from private pages. Only the CPU under test
//! uses the guarded aperture, page watches and decoded operations.
use super::*;
use adv_cpu_core::X87Register;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

const PAGE: u64 = PAGE_SIZE as u64;
const CODE: u64 = 0x1_4000_0000;
const DATA: u64 = CODE + 4 * PAGE;
const STACK: u64 = CODE + 8 * PAGE;
const FAR: u64 = 0x2_4000_0000;
const PAGES: [u64; 6] = [CODE, CODE + PAGE, DATA, STACK, STACK + PAGE, FAR];

struct Pair {
    cpu: Amd64Cpu,
    reference: Amd64State,
    memory: SparseMemory,
}

impl Pair {
    fn new(code: &[u8]) -> Self {
        let mut cpu = Amd64Cpu::with_aperture(PAGES.len(), GuestVa(CODE), 1 << 20).unwrap();
        let mut memory = SparseMemory::new(PAGES.len());
        for page in PAGES {
            let prot = if page < DATA { Prot::RWX } else { Prot::RW };
            cpu.map(GuestVa(page), PAGE, prot).unwrap();
            memory.map_zeroed(page, PAGE, prot.into()).unwrap();
        }
        let mut reference = Amd64State::new(CODE);
        reference.regs = std::array::from_fn(|i| 0xabcd_1234_ffff_0000 + i as u64);
        reference.regs[4] = STACK + PAGE + 4;
        reference.rflags = 0x202;
        reference.fs_base = DATA;
        reference.gs_base = FAR;
        reference.xmm = std::array::from_fn(|i| std::array::from_fn(|j| (i * 16 + j) as u8));
        reference.x87_regs = std::array::from_fn(|i| X87Register([i as u8 + 1; 10]));
        let mut pair = Self {
            cpu,
            reference,
            memory,
        };
        pair.write(CODE, code);
        pair.restore();
        pair
    }

    fn restore(&mut self) {
        self.cpu
            .restore_architecture(&self.reference.capture_architecture())
            .unwrap();
        self.compare();
    }

    fn write(&mut self, at: u64, bytes: &[u8]) {
        self.memory.write(at, bytes).unwrap();
        self.cpu.write(GuestVa(at), bytes).unwrap();
    }

    fn protect(&mut self, page: u64, prot: Prot) {
        self.memory.protect(page, PAGE, prot.into()).unwrap();
        self.cpu.protect(GuestVa(page), PAGE, prot).unwrap();
    }

    fn compare(&self) {
        assert_eq!(self.cpu.executor.state, self.reference);
        assert_eq!(
            self.cpu.capture_architecture(),
            self.reference.capture_architecture()
        );
        for page in PAGES {
            let permissions = self.memory.page_permissions(page);
            assert_eq!(self.cpu.executor.memory.page_permissions(page), permissions);
            if permissions.is_some_and(|p| p.read) {
                let mut expected = [0; PAGE_SIZE];
                let mut actual = [0; PAGE_SIZE];
                self.memory.read(page, &mut expected).unwrap();
                self.cpu.read(GuestVa(page), &mut actual).unwrap();
                if let Some(i) = actual.iter().zip(expected).position(|(a, b)| *a != b) {
                    panic!(
                        "byte at {:#x} differs: {} != {}",
                        page + i as u64,
                        actual[i],
                        expected[i]
                    );
                }
            }
        }
    }

    fn steps(&mut self, count: usize) {
        for _ in 0..count {
            self.reference.step(&mut self.memory).unwrap();
            assert_eq!(self.cpu.executor.step(), None);
            self.compare();
        }
    }

    fn stop(&mut self, kind: FaultKind64, address: Option<u64>) {
        let rip = GuestVa(self.reference.rip);
        assert_eq!(self.cpu.run(None), Exit64::Fault(Fault64 { rip, kind }));
        assert_eq!(self.cpu.fault_address(), address.map(GuestVa));
        self.compare();
    }

    fn fault(&mut self, error: ScalarStepError, kind: FaultKind64, address: Option<u64>) {
        let before = self.reference.clone();
        assert_eq!(self.reference.step(&mut self.memory), Err(error));
        assert_eq!(self.reference, before);
        self.stop(kind, address);
    }
}

#[test]
fn scalar_widths_flags_conditional_moves_and_double_width_arithmetic() {
    let mut pair = Pair::new(&[
        0x49, 0x83, 0xc0, 0x07, // add r8,7
        0x41, 0xd1, 0xe0, // shl r8d,1
        0x66, 0x41, 0x83, 0xd1, 0x03, // adc r9w,3
        0x80, 0xec, 0x02, // sub ah,2
        0x41, 0xc0, 0xfa, 0x03, // sar r10b,3
        0x49, 0xc1, 0xcb, 0x11, // ror r11,17
        0x4d, 0x39, 0xc0, // cmp r8,r8
        0x4d, 0x0f, 0x44, 0xe1, // cmovz r12,r9
        0x45, 0x0f, 0x45, 0xea, // cmovnz r13d,r10d
        0x48, 0xf7, 0xe1, // mul rcx
        0x48, 0xf7, 0xf1, // div rcx
        0x48, 0x99, // cqo
        0x48, 0xf7, 0xf9, // idiv rcx
    ]);
    for input in [1, 0x8000_0000_ffff_ffff, u64::MAX] {
        pair.reference.rip = CODE;
        pair.reference.regs[0] = input;
        pair.reference.regs[1] = 7;
        pair.restore();
        pair.steps(13);
        assert_eq!(pair.cpu.reg(Reg64::R8) >> 32, 0);
        assert_eq!(pair.cpu.reg(Reg64::R13) >> 32, 0);
    }
}

#[test]
fn cached_addresses_use_live_segments_after_addr32_wrap_and_rip_displacements() {
    let mut pair = Pair::new(&[
        0x64, 0x67, 0x48, 0x8b, 0x43, 0x18, // mov rax,fs:[ebx+24]
        0x65, 0x67, 0x48, 0x8b, 0x4e, 0xf8, // mov rcx,gs:[esi-8]
        0x48, 0x89, 0x05, 0xed, 0x00, 0, 0, // mov [rip+237],rax
        0x48, 0x8b, 0x15, 0xe6, 0x00, 0, 0, // mov rdx,[rip+230]
        0x48, 0x8d, 0x1d, 0xdf, 0xff, 0xff, 0xff, // lea rbx,[rip-33]
    ]);
    pair.write(DATA + 8, &11u64.to_le_bytes());
    pair.write(FAR + 8, &22u64.to_le_bytes());
    for (fs, gs, value) in [(DATA, FAR, 11), (FAR, DATA, 22)] {
        pair.reference.regs[3] = 0x8765_4321_ffff_fff0;
        pair.reference.regs[6] = 0xabcd_1234_0000_0010;
        pair.reference.rip = CODE;
        pair.restore();
        pair.reference.fs_base = fs;
        pair.reference.gs_base = gs;
        pair.cpu.set_reg(Reg64::FsBase, fs);
        pair.cpu.set_reg(Reg64::GsBase, gs);
        pair.steps(5);
        assert_eq!(pair.cpu.reg(Reg64::Rax), value);
        assert_eq!(pair.cpu.reg(Reg64::Rcx), 33 - value);
        assert_eq!(pair.cpu.reg(Reg64::Rdx), value);
        assert_eq!(pair.cpu.reg(Reg64::Rbx), CODE);
    }
}

#[test]
fn stack_and_return_slots_span_two_pages_or_fault_before_commit() {
    let mut pair = Pair::new(&[
        0x41, 0x57, // push r15
        0x41, 0x59, // pop r9
        0xe8, 1, 0, 0, 0, // call +1
        0xcc, 0xc3, // int3, ret
    ]);
    pair.protect(STACK + PAGE, Prot::READ);
    let at = STACK + PAGE;
    pair.fault(
        ScalarStepError::Write(MemoryError::PermissionDenied {
            address: at,
            access: Access::Write,
        }),
        FaultKind64::Write(GuestVa(at)),
        Some(at),
    );
    pair.protect(at, Prot::RW);
    pair.steps(4);
    pair.stop(FaultKind64::Breakpoint, None);
}

#[test]
fn x87_loads_and_snapshot_restore_agree_on_the_fixed_control_bit() {
    for code in [&[0xd9, 0x29][..], &[0x0f, 0xae, 0x09]] {
        // fldcw or fxrstor [rcx]
        let mut pair = Pair::new(code);
        pair.reference.regs[1] = DATA;
        pair.restore();
        let original = pair.cpu.capture_architecture();
        assert_eq!(original.x87.control, 0x037f);
        pair.write(DATA, &0x033fu16.to_le_bytes());
        pair.steps(1);
        assert_eq!(pair.cpu.executor.state.x87_control, 0x037f);
        pair.cpu.restore_architecture(&original).unwrap();
        assert_eq!(pair.cpu.capture_architecture(), original);

        let mut saved = original.clone();
        saved.x87.control = 0x033f;
        pair.cpu.restore_architecture(&saved).unwrap();
        assert_eq!(pair.cpu.executor.state.x87_control, 0x037f);
        assert_eq!(pair.cpu.capture_architecture(), original);
    }
}

// spec: EXEC-CORE-8
#[test]
fn x87_and_fx_images_restore_the_entire_register_file() {
    for prefix in [&[][..], &[0x48]] {
        let mut pair = Pair::new(
            &[
                &[0x41, 0xdd, 0x00, 0xd9, 0xe8, 0xde, 0xc1][..], // fld [r8], fld1, faddp
                prefix,
                &[0x0f, 0xae, 0x02],                         // fxsave [rdx]
                &[0xdb, 0xe3, 0x66, 0x45, 0x0f, 0xef, 0xff], // fninit, pxor xmm15,xmm15
                &[0x0f, 0xae, 0x11],                         // ldmxcsr [rcx]
                prefix,
                &[0x0f, 0xae, 0x0a], // fxrstor [rdx]
                &[0x41, 0xdd, 0x19], // fstp [r9]
            ]
            .concat(),
        );
        pair.reference.regs[8] = FAR;
        pair.reference.regs[9] = FAR + 8;
        pair.reference.regs[1] = DATA;
        pair.reference.regs[2] = STACK + PAGE - 256;
        pair.reference.mxcsr = 0xbfc0;
        pair.reference.x87_control = 0x0b7f;
        pair.reference.x87_fdp = FAR + 0x123;
        pair.write(FAR, &2.5f64.to_le_bytes());
        pair.write(DATA, &0x1f80u32.to_le_bytes());
        pair.write(STACK + PAGE - 256, &[0xa5; 512]);
        pair.restore();
        pair.steps(4);
        let mask = if prefix.is_empty() {
            u32::MAX as u64
        } else {
            u64::MAX
        };
        let fip = (CODE + 5) & mask;
        let fdp = (FAR + 0x123) & mask;
        let mut image = [0; 24];
        pair.cpu
            .read(GuestVa(STACK + PAGE - 256), &mut image)
            .unwrap();
        assert_eq!(&image[6..8], &0x6c1u16.to_le_bytes());
        assert_eq!(&image[8..16], &fip.to_le_bytes());
        assert_eq!(&image[16..24], &fdp.to_le_bytes());
        pair.steps(1);
        let reset = pair.cpu.capture_architecture().x87;
        assert_eq!((reset.fop, reset.fip, reset.fdp), (0, 0, 0));
        pair.steps(3);
        let restored = pair.cpu.capture_architecture().x87;
        assert_eq!(
            (restored.fop, restored.fip, restored.fdp),
            (0x6c1, fip, fdp)
        );
        pair.steps(1);
        let mut out = [0; 8];
        pair.cpu.read(GuestVa(FAR + 8), &mut out).unwrap();
        assert_eq!(f64::from_le_bytes(out), 3.5);
        assert_eq!(pair.reference.mxcsr, 0xbfc0);
        assert_eq!(pair.reference.x87_tag, 0xffff);
    }
}

#[test]
fn sse_estimates_rounding_daz_ftz_and_packed_operations() {
    let mut pair = Pair::new(&[
        0xf3, 0x0f, 0x53, 0xc1, // rcpss xmm0,xmm1
        0x0f, 0x53, 0xd1, // rcpps xmm2,xmm1
        0xf3, 0x0f, 0x52, 0xd9, // rsqrtss xmm3,xmm1
        0x0f, 0x52, 0xe1, // rsqrtps xmm4,xmm1
        0x66, 0x0f, 0x5b, 0xe9, // cvtps2dq xmm5,xmm1
        0x0f, 0x59, 0xf1, // mulps xmm6,xmm1
        0xf2, 0x0f, 0x7c, 0xd9, // haddps xmm3,xmm1
        0x66, 0x0f, 0x38, 0x00, 0xd5, // pshufb xmm2,xmm5
        0x66, 0x44, 0x0f, 0x38, 0x24, 0x07, // pmovsxwq xmm8,[rdi]
        0x66, 0x44, 0x0f, 0x38, 0x34, 0x0f, // pmovzxwq xmm9,[rdi]
        0xf3, 0x44, 0x0f, 0x7f, 0x46, 0x01, // movdqu [rsi+1],xmm8
    ]);
    pair.reference.regs[7] = DATA + PAGE - 4;
    pair.reference.regs[6] = FAR;
    pair.write(DATA + PAGE - 4, &[0, 0x80, 0xff, 0x7f]);
    for mxcsr in [0x1f80, 0x3fc0, 0xdf80, 0xffc0] {
        pair.reference.rip = CODE;
        pair.reference.mxcsr = mxcsr;
        for (lane, value) in [1.5f32, -2.25, f32::from_bits(1), 0.25].iter().enumerate() {
            pair.reference.xmm[1][4 * lane..4 * lane + 4].copy_from_slice(&value.to_le_bytes());
            pair.reference.xmm[6][4 * lane..4 * lane + 4]
                .copy_from_slice(&f32::MIN_POSITIVE.to_le_bytes());
        }
        pair.restore();
        pair.steps(11);
        assert_eq!(&pair.reference.xmm[8][..8], &(-32768i64).to_le_bytes());
        assert_eq!(&pair.reference.xmm[9][..8], &32768i64.to_le_bytes());
    }
}

#[test]
fn sse42_string_comparisons_use_unaligned_full_width_sources() {
    for opcode in 0x60..=0x63 {
        let mut pair = Pair::new(&[0x66, 0x0f, 0x3a, opcode, 0x07, 0]);
        pair.reference.regs[0] = 1;
        pair.reference.regs[2] = 1;
        pair.reference.regs[7] = DATA + 1;
        pair.reference.xmm[0][0] = b'a';
        pair.write(DATA + 1, b"a");
        pair.restore();
        pair.steps(1);
        assert_ne!(pair.reference.rflags & 1, 0);
        pair.reference.rip = CODE;
        pair.reference.regs[7] = DATA + PAGE - 15;
        pair.restore();
        pair.fault(
            ScalarStepError::Read(MemoryError::Unmapped(DATA + PAGE)),
            FaultKind64::Read(GuestVa(DATA + PAGE)),
            Some(DATA + PAGE),
        );
    }
}

// spec: EXEC-CORE-6
#[test]
fn guest_store_replaces_the_cached_loop_head_before_the_back_edge() {
    let mut pair = Pair::new(&[
        0xb8, 1, 0, 0, 0, // mov eax,1
        0x83, 0xf8, 2, // cmp eax,2
        0x74, 9, // je done
        0xc6, 5, 0xf0, 0xff, 0xff, 0xff, 2, // patch mov immediate to 2
        0xeb, 0xed, // jmp start
        0xcc, // done
    ]);
    for _ in 0..8 {
        pair.reference.step(&mut pair.memory).unwrap();
    }
    assert_eq!(pair.reference.rip, CODE + 19);
    pair.stop(FaultKind64::Breakpoint, None);
    assert_eq!(pair.cpu.reg(Reg64::Rax), 2);
}

// spec: EXEC-CORE-6
#[test]
fn fall_through_store_patches_the_next_cached_instruction() {
    let mut pair = Pair::new(&[
        0xc6, 5, 1, 0, 0, 0, 2, // mov byte [rip+1],2
        0xb8, 1, 0, 0, 0, // mov eax,1
        0xcc,
    ]);
    pair.reference.rip = CODE + 7;
    pair.restore();
    pair.steps(1);
    assert_eq!(pair.cpu.reg(Reg64::Rax), 1);

    pair.reference.rip = CODE;
    pair.restore();
    pair.reference.step(&mut pair.memory).unwrap();
    pair.reference.step(&mut pair.memory).unwrap();
    pair.stop(FaultKind64::Breakpoint, None);
    assert_eq!(pair.cpu.reg(Reg64::Rax), 2);
}

// spec: EXEC-CORE-6
#[test]
fn split_fetch_tracks_writes_execute_permission_and_remapping() {
    let mut pair = Pair::new(&[]);
    let second = CODE + PAGE;
    let start = second - 1;
    pair.write(start, &[0xb8, 1, 0, 0, 0]); // mov eax,1
    pair.reference.rip = start;
    pair.restore();
    pair.steps(1);
    pair.write(second, &[7]);
    pair.reference.rip = start;
    pair.restore();
    pair.steps(1);
    assert_eq!(pair.cpu.reg(Reg64::Rax), 7);
    pair.reference.rip = start;
    pair.restore();
    pair.protect(second, Prot::RW);
    let fetch = FaultKind64::Fetch(GuestVa(second));
    pair.fault(
        ScalarStepError::Fetch(MemoryError::PermissionDenied {
            address: second,
            access: Access::Execute,
        }),
        fetch,
        Some(second),
    );
    pair.protect(second, Prot::RX);
    pair.steps(1);
    pair.reference.rip = start;
    pair.restore();
    pair.memory.unmap(second, PAGE).unwrap();
    pair.cpu.unmap(GuestVa(second), PAGE).unwrap();
    pair.fault(
        ScalarStepError::Fetch(MemoryError::Unmapped(second)),
        fetch,
        Some(second),
    );
    pair.memory
        .map_zeroed(second, PAGE, Prot::RWX.into())
        .unwrap();
    pair.cpu.map(GuestVa(second), PAGE, Prot::RWX).unwrap();
    pair.steps(1);
    assert_eq!(pair.cpu.reg(Reg64::Rax), 0);
}

#[test]
fn data_faults_report_first_inaccessible_byte_and_keep_the_completed_prefix() {
    let missing = DATA + PAGE;
    for (opcode, error, kind) in [
        (
            0x8b,
            ScalarStepError::Read(MemoryError::Unmapped(missing)),
            FaultKind64::Read(GuestVa(missing)),
        ),
        (
            0x89,
            ScalarStepError::Write(MemoryError::Unmapped(missing)),
            FaultKind64::Write(GuestVa(missing)),
        ),
    ] {
        let mut pair = Pair::new(&[
            0x49, 0xff, 0xc7, // inc r15
            0x48, opcode, 0x01, // load/store qword [rcx]
        ]);
        pair.reference.regs[1] = missing - 3;
        pair.restore();
        pair.reference.step(&mut pair.memory).unwrap();
        assert_eq!(pair.reference.step(&mut pair.memory), Err(error));
        pair.stop(kind, Some(missing));
    }
}

#[test]
fn alignment_mxcsr_and_divide_faults_are_restartable() {
    let mut pair = Pair::new(&[]);
    pair.reference.regs[1] = FAR + 1;
    pair.restore();
    for load in [
        &[0x0f, 0x28, 0x01][..],   // movaps xmm0,[rcx]
        &[0x66, 0x0f, 0x28, 0x01], // movapd xmm0,[rcx]
        &[0x66, 0x0f, 0x6f, 0x01], // movdqa xmm0,[rcx]
    ] {
        pair.write(CODE, load);
        pair.fault(
            ScalarStepError::MisalignedSimd(FAR + 1),
            FaultKind64::GeneralProtection,
            Some(FAR + 1),
        );
    }
    pair.write(CODE, &[0x0f, 0xae, 0x01]); // fxsave [rcx]
    pair.fault(
        ScalarStepError::GeneralProtection,
        FaultKind64::GeneralProtection,
        Some(FAR + 1),
    );
    pair.reference.regs[1] = FAR;
    pair.restore();
    for (op, offset) in [(0x11, 0), (0x09, 24)] {
        pair.write(CODE, &[0x0f, 0xae, op]); // ldmxcsr or fxrstor [rcx]
        pair.write(FAR + offset, &0x10000u32.to_le_bytes());
        pair.fault(
            ScalarStepError::GeneralProtection,
            FaultKind64::GeneralProtection,
            Some(FAR),
        );
    }
    pair.write(CODE, &[0x48, 0xf7, 0x31]); // div qword [rcx]
    pair.write(FAR, &[0; 8]);
    pair.fault(
        ScalarStepError::DivideError,
        FaultKind64::IntegerDivideByZero,
        Some(FAR),
    );
    pair.write(FAR, &1u64.to_le_bytes());
    pair.fault(
        ScalarStepError::IntegerOverflow,
        FaultKind64::IntegerOverflow,
        Some(FAR),
    );
    pair.write(CODE, &[0x06]); // invalid in long mode
    pair.fault(
        ScalarStepError::InvalidEncoding,
        FaultKind64::InvalidInstruction,
        None,
    );
}

#[test]
fn invalid_fx_opcode_is_rejected_before_loading_any_register() {
    let mut pair = Pair::new(&[0x48, 0x0f, 0xae, 0x09]); // fxrstor64 [rcx]
    pair.reference.regs[1] = DATA;
    pair.write(DATA + 6, &0x800u16.to_le_bytes());
    pair.restore();
    pair.fault(
        ScalarStepError::GeneralProtection,
        FaultKind64::GeneralProtection,
        Some(DATA),
    );
}

// spec: EXEC-CORE-8
#[test]
fn unmasked_simd_and_pending_x87_exceptions_have_distinct_exits() {
    let mut pair = Pair::new(&[0xf2, 0x0f, 0x5e, 0xc1]); // divsd xmm0,xmm1
    pair.reference.xmm[0][..8].copy_from_slice(&1f64.to_le_bytes());
    pair.reference.xmm[1][..8].fill(0);
    pair.reference.mxcsr &= !(1 << 9);
    pair.restore();
    assert_eq!(
        pair.reference.step(&mut pair.memory),
        Err(ScalarStepError::SimdException)
    );
    pair.stop(FaultKind64::SimdFloatingPoint, None);
    assert_ne!(pair.reference.mxcsr & 4, 0);
    assert_eq!(&pair.reference.xmm[0][..8], &1f64.to_le_bytes());

    let mut pair = Pair::new(&[
        0xd9, 0xe8, // fld1
        0x41, 0xd8, 0x30, // fdiv dword [r8]
        0x9b, // fwait
    ]);
    pair.reference.regs[8] = FAR;
    pair.reference.x87_control &= !4;
    pair.restore();
    pair.steps(2);
    let x87 = pair.cpu.capture_architecture().x87;
    assert_eq!((x87.fop, x87.fip, x87.fdp), (0x30, CODE + 2, FAR));
    pair.fault(
        ScalarStepError::X87Exception,
        FaultKind64::X87FloatingPoint,
        None,
    );
}

#[test]
fn debug_and_system_boundaries_report_precise_instruction_addresses() {
    let mut pair = Pair::new(&[0x49, 0xff, 0xc7, 0xcc, 0xcd, 0x29, 0x0f, 0x05, 0xcd, 0x2e]);
    pair.reference.rflags |= 0x100;
    pair.restore();
    pair.reference.step(&mut pair.memory).unwrap(); // inc r15 with TF
    pair.stop(FaultKind64::SingleStep, None);
    pair.stop(FaultKind64::Breakpoint, None);
    pair.reference.rflags &= !0x100;
    pair.reference.rip += 1;
    pair.restore();
    pair.stop(FaultKind64::FastFail(pair.reference.regs[1] as u32), None);
    pair.reference.rip += 2;
    pair.restore();

    // The step oracle deliberately leaves system entry to its owner.
    let rip = GuestVa(pair.reference.rip);
    pair.reference.rip += 2;
    pair.reference.regs[1] = pair.reference.rip;
    pair.reference.regs[11] = pair.reference.rflags;
    let next_rip = GuestVa(pair.reference.rip);
    assert_eq!(pair.cpu.run(None), Exit64::Syscall { rip, next_rip });
    pair.compare();
    pair.reference.rip += 2;
    assert_eq!(
        pair.cpu.run(None),
        Exit64::Trap {
            rip: next_rip,
            next_rip: GuestVa(pair.reference.rip),
            vector: 0x2e
        }
    );
    pair.compare();
}

#[test]
fn run_checks_budget_and_interrupts_before_entry_and_after_handlers() {
    struct Handler(Arc<AtomicU32>);
    impl TrapHandler64 for Handler {
        fn on_trap(&mut self, guest: &mut dyn Guest64, exit: Exit64) -> TrapAction64 {
            match exit {
                Exit64::Trap {
                    next_rip,
                    vector: 0x2e,
                    ..
                } => {
                    assert_eq!(guest.reg(Reg64::Rip), next_rip.0);
                    self.0
                        .store(adv_sync::pending::INTERRUPT, Ordering::Release);
                    TrapAction64::Continue
                }
                Exit64::Syscall { .. } => TrapAction64::Park,
                _ => panic!("unexpected trap {exit:?}"),
            }
        }
    }

    let mut pair = Pair::new(&[0xcd, 0x2e, 0x0f, 0x05, 0xeb, 0xfe]);
    let mut handler = Handler(Arc::default());
    pair.cpu.set_host_interrupt_flag(handler.0.clone());
    pair.cpu.set_host_interrupts(true);
    pair.cpu.set_execution_budget(Some(Duration::ZERO));
    assert_eq!(
        pair.cpu.run(None),
        Exit64::BudgetExceeded {
            rip: GuestVa(CODE),
            budget: Duration::ZERO
        }
    );
    pair.compare();
    pair.cpu.set_execution_budget(None);
    pair.reference.rip += 2;
    let interrupted = Exit64::Interrupted {
        rip: GuestVa(CODE + 2),
    };
    assert_eq!(pair.cpu.run(Some(&mut handler)), interrupted);
    assert_eq!(pair.cpu.run(None), interrupted);
    pair.compare();
    handler.0.store(0, Ordering::Release);
    assert_eq!(pair.cpu.run(Some(&mut handler)), Exit64::Parked);
    pair.reference.rip += 2;
    pair.reference.regs[1] = pair.reference.rip;
    pair.reference.regs[11] = pair.reference.rflags;
    pair.compare();
    let budget = Duration::from_millis(2);
    pair.cpu.set_execution_budget(Some(budget));
    assert_eq!(
        pair.cpu.run(None),
        Exit64::BudgetExceeded {
            rip: GuestVa(CODE + 4),
            budget
        }
    );
    pair.compare();
}

#[test]
fn repeated_compare_fault_keeps_the_input_flags_and_completed_indices() {
    for (code, initial_zf) in [([0xf3, 0xa6], 0), ([0xf2, 0xae], 0x40)] {
        let mut pair = Pair::new(&code); // repe cmpsb or repne scasb
        let missing = DATA + PAGE;
        pair.reference.regs[0] = 0;
        pair.reference.regs[1] = 2;
        pair.reference.regs[6] = FAR;
        pair.reference.regs[7] = missing - 1;
        pair.reference.rflags |= initial_zf;
        let flags = pair.reference.rflags;
        pair.write(FAR, &[1]);
        pair.write(missing - 1, &[1]);
        pair.restore();
        pair.reference.step(&mut pair.memory).unwrap();
        assert_eq!(
            pair.reference.step(&mut pair.memory),
            Err(ScalarStepError::Read(MemoryError::Unmapped(missing)))
        );
        pair.stop(FaultKind64::Read(GuestVa(missing)), Some(missing));
        assert_eq!(pair.cpu.reg(Reg64::Rip), CODE);
        assert_eq!(pair.cpu.reg(Reg64::Rflags), flags);
        assert_eq!(pair.cpu.reg(Reg64::Rcx), 1);
        assert_eq!(pair.cpu.reg(Reg64::Rsi), FAR + u64::from(code[1] == 0xa6));
        assert_eq!(pair.cpu.reg(Reg64::Rdi), missing);
    }
}

#[test]
fn icebp_commits_rip_and_mov_ss_defers_the_tf_trap() {
    let mut pair = Pair::new(&[0xf1, 0x8e, 0xd0, 0x90]); // icebp, mov ss,ax, nop
    pair.reference.rip += 1;
    pair.stop(FaultKind64::SingleStep, None);
    pair.reference.regs[0] = 0x2b;
    pair.reference.rflags |= 0x100;
    pair.restore();
    pair.reference.step(&mut pair.memory).unwrap();
    pair.reference.step(&mut pair.memory).unwrap();
    assert_eq!(pair.reference.rip, CODE + 4);
    pair.stop(FaultKind64::SingleStep, None);
}

#[test]
fn resume_flag_survives_fault_and_is_consumed_on_retirement() {
    let mut pair = Pair::new(&[0x90]);
    let initial = pair.reference.rflags;
    pair.reference.rflags |= 1 << 16;
    pair.restore();
    pair.protect(CODE, Prot::READ);
    pair.fault(
        ScalarStepError::Fetch(MemoryError::PermissionDenied {
            address: CODE,
            access: Access::Execute,
        }),
        FaultKind64::Fetch(GuestVa(CODE)),
        Some(CODE),
    );
    pair.protect(CODE, Prot::RX);
    pair.steps(1);
    assert_eq!(pair.cpu.reg(Reg64::Rflags), initial);
}

#[test]
fn pushfq_and_syscall_save_flags_without_rf() {
    let mut pair = Pair::new(&[0x9c, 0x0f, 0x05]); // pushfq, syscall
    let flags = pair.reference.rflags | 0x45;
    let rf = 1 << 16;
    pair.reference.rflags = flags | rf;
    pair.restore();

    // PUSHFQ crosses a page boundary. A failed store must leave RF and RSP intact.
    pair.protect(STACK + PAGE, Prot::READ);
    pair.fault(
        ScalarStepError::Write(MemoryError::PermissionDenied {
            address: STACK + PAGE,
            access: Access::Write,
        }),
        FaultKind64::Write(GuestVa(STACK + PAGE)),
        Some(STACK + PAGE),
    );
    assert_eq!(pair.cpu.reg(Reg64::Rflags), flags | rf);
    pair.protect(STACK + PAGE, Prot::RW);
    pair.steps(1);
    let mut saved = [0; 8];
    pair.cpu
        .read(GuestVa(STACK + PAGE - 4), &mut saved)
        .unwrap();
    assert_eq!(u64::from_le_bytes(saved), flags);
    assert_eq!(pair.cpu.reg(Reg64::Rflags), flags);

    pair.reference.rflags |= rf;
    pair.restore();
    assert_eq!(
        pair.cpu.run(None),
        Exit64::Syscall {
            rip: GuestVa(CODE + 1),
            next_rip: GuestVa(CODE + 3),
        }
    );
    pair.reference.rip = CODE + 3;
    pair.reference.regs[1] = CODE + 3;
    pair.reference.regs[11] = flags;
    pair.reference.rflags = flags;
    pair.compare();
}
