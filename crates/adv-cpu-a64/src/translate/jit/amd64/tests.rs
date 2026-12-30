//! Unicorn ARM64 differential tests comparing compiled continuous AMD64 blocks
//! against `ScalarState::step` across integer loops, partial registers, flags,
//! Software TLB memory, high 64-bit addresses, CALL/RET, RIP/GS-relative forms
//! and SSE/SSE2 instructions.

use super::*;
use crate::emulator::{CODE as HOST_CODE, Emulator};
use crate::encode::Reg;
use crate::translate::front::amd64::block::{
    ARITH_FLAGS, Amd64BlockBuilder, Amd64BlockConfig, RFLAGS_AF, RFLAGS_CF, RFLAGS_OF, RFLAGS_PF,
    RFLAGS_SF, RFLAGS_ZF,
};
use adv_cpu_core::amd64::{GuestAddressSpace, PAGE_SIZE, Permissions, ScalarState};

const GUEST_CODE: u64 = 0x1_4000_1000;
const GUEST_DATA: u64 = 0x2_0000_0000;
const GUEST_STACK: u64 = 0x7fff_ffff_e000;
const HOST_DATA: u64 = 0x2000_0000;
const HOST_RT: u64 = HOST_DATA;
const HOST_STATE: u64 = HOST_DATA + 0x1_0000;
const HOST_GUEST_DATA: u64 = HOST_DATA + 0x2_0000;
const HOST_GUEST_STACK: u64 = HOST_DATA + 0x3_0000;
const HOST_STACK: u64 = 0x3001_0000;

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

const DEFINED_FLAGS: u64 = RFLAGS_CF | RFLAGS_PF | RFLAGS_AF | RFLAGS_ZF | RFLAGS_SF | RFLAGS_OF;

struct Harness {
    emu: Emulator,
}

impl Harness {
    fn new() -> Self {
        let mut emu = Emulator::new();
        emu.map(HOST_DATA, 0x10_0000);
        emu.map(0x3000_0000, 0x2_0000);
        Self { emu }
    }

    /// Execute one compiled block under Unicorn ARM64 with pre-populated TLBs.
    /// Returns `(exit_reason, exit_rip, exit_inst_idx, remaining_budget, final_state, rt_counters)`.
    fn run_block(
        &mut self,
        code: &[u8],
        initial: &ScalarState,
        data: &[u8],
        budget: i64,
        root_rsp: u64,
    ) -> (u32, u64, u32, i64, ScalarState, (u64, u64, u64, u64)) {
        let mut mem = GuestAddressSpace::new(8);
        mem.map_zeroed(GUEST_CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(GUEST_CODE, code).unwrap();
        mem.protect(GUEST_CODE, PAGE_SIZE as u64, RX).unwrap();
        mem.map_zeroed(GUEST_DATA, PAGE_SIZE as u64, RW).unwrap();
        if !data.is_empty() {
            mem.write(GUEST_DATA, data).unwrap();
        }
        mem.map_zeroed(GUEST_STACK, PAGE_SIZE as u64, RW).unwrap();

        let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
            .build(&mem, initial.rip, |_| false)
            .unwrap();
        let compiled = compile_block(&block, 7);

        let entry_tramp = emit_entry_trampoline();
        let exit_tramp = emit_exit_trampoline();
        let mem_read_tramp = emit_mem_read_trampoline();
        let mem_write_tramp = emit_mem_write_trampoline();
        let mut image = Vec::new();
        let entry_off = 0usize;
        image.extend_from_slice(&entry_tramp);
        let exit_off = image.len() * 4;
        image.extend_from_slice(&exit_tramp);
        let mem_read_off = image.len() * 4;
        image.extend_from_slice(&mem_read_tramp);
        let mem_write_off = image.len() * 4;
        image.extend_from_slice(&mem_write_tramp);
        let block_off = image.len() * 4;
        image.extend_from_slice(&compiled.words);

        // Zero runtime area and install pointers + pre-populated TLB entries.
        let rt_size = std::mem::size_of::<Amd64Runtime>();
        self.emu.write(HOST_RT, &vec![0u8; rt_size]);
        self.emu.write(
            HOST_RT + abi::RT_OFF_STATE as u64,
            &HOST_STATE.to_le_bytes(),
        );
        self.emu.write(
            HOST_RT + abi::RT_OFF_ROOT_RSP as u64,
            &root_rsp.to_le_bytes(),
        );
        self.emu.write(
            HOST_RT + abi::RT_OFF_STACK_COMMITTED_LOW as u64,
            &GUEST_STACK.to_le_bytes(),
        );
        self.emu.write(
            HOST_RT + abi::RT_OFF_EXIT_TRAMPOLINE as u64,
            &(HOST_CODE + exit_off as u64).to_le_bytes(),
        );
        self.emu.write(
            HOST_RT + abi::RT_OFF_MEM_READ_TRAMPOLINE as u64,
            &(HOST_CODE + mem_read_off as u64).to_le_bytes(),
        );
        self.emu.write(
            HOST_RT + abi::RT_OFF_MEM_WRITE_TRAMPOLINE as u64,
            &(HOST_CODE + mem_write_off as u64).to_le_bytes(),
        );

        // Populate guest data and stack TLB slots directly (tests fast path!).
        self.emu.write(HOST_GUEST_DATA, &vec![0u8; PAGE_SIZE]);
        if !data.is_empty() {
            self.emu.write(HOST_GUEST_DATA, data);
        }
        self.emu.write(HOST_GUEST_STACK, &vec![0u8; PAGE_SIZE]);
        for (guest_page, host_page) in [
            (GUEST_DATA, HOST_GUEST_DATA),
            (GUEST_STACK, HOST_GUEST_STACK),
        ] {
            let idx = ((guest_page >> 12) as usize) & abi::TLB_MASK as usize;
            let entry_off_bytes = (idx * 16) as u64;
            for tlb_off in [abi::RT_OFF_READ_TLB, abi::RT_OFF_WRITE_TLB] {
                self.emu.write(
                    HOST_RT + tlb_off as u64 + entry_off_bytes,
                    &guest_page.to_le_bytes(),
                );
                self.emu.write(
                    HOST_RT + tlb_off as u64 + entry_off_bytes + 8,
                    &host_page.to_le_bytes(),
                );
            }
        }

        // Write ScalarState fields to HOST_STATE.
        self.emu.write(HOST_STATE, &vec![0u8; 512]);
        for (i, reg) in initial.regs.iter().enumerate() {
            self.emu.write(
                HOST_STATE + abi::STATE_OFF_REGS as u64 + (i * 8) as u64,
                &reg.to_le_bytes(),
            );
        }
        self.emu.write(
            HOST_STATE + abi::STATE_OFF_RIP as u64,
            &initial.rip.to_le_bytes(),
        );
        self.emu.write(
            HOST_STATE + abi::STATE_OFF_RFLAGS as u64,
            &initial.rflags.to_le_bytes(),
        );
        for (i, xmm) in initial.xmm.iter().enumerate() {
            self.emu.write(
                HOST_STATE + abi::STATE_OFF_XMM as u64 + (i * 16) as u64,
                xmm,
            );
        }
        self.emu.write(
            HOST_STATE + abi::STATE_OFF_MXCSR as u64,
            &initial.mxcsr.to_le_bytes(),
        );
        self.emu.write(
            HOST_STATE + abi::STATE_OFF_GS_BASE as u64,
            &initial.gs_base.to_le_bytes(),
        );

        self.emu.set_sp(HOST_STACK);
        self.emu.set_x(Reg::new(0), HOST_RT);
        self.emu.set_x(Reg::new(1), HOST_CODE + block_off as u64);
        self.emu.set_x(Reg::new(2), budget as u64);
        self.emu.call_at(&image, entry_off).unwrap();

        let remaining = self.emu.x(Reg::new(0)) as i64;
        let read_u32 = |emu: &Emulator, off: u32| -> u32 {
            u32::from_le_bytes(emu.read(HOST_RT + off as u64, 4).try_into().unwrap())
        };
        let read_u64 = |emu: &Emulator, base: u64, off: u32| -> u64 {
            u64::from_le_bytes(emu.read(base + off as u64, 8).try_into().unwrap())
        };
        let reason = read_u32(&self.emu, abi::RT_OFF_EXIT_REASON);
        let inst_idx = read_u32(&self.emu, abi::RT_OFF_EXIT_INST_IDX);
        let exit_rip = read_u64(&self.emu, HOST_RT, abi::RT_OFF_EXIT_RIP);
        let counters = (
            read_u64(&self.emu, HOST_RT, abi::RT_OFF_EXECUTED_BLOCKS),
            read_u64(&self.emu, HOST_RT, abi::RT_OFF_PURE_NATIVE),
            read_u64(&self.emu, HOST_RT, abi::RT_OFF_CHECKED_READS),
            read_u64(&self.emu, HOST_RT, abi::RT_OFF_CHECKED_WRITES),
        );

        let mut out = initial.clone();
        for (i, reg) in out.regs.iter_mut().enumerate() {
            *reg = read_u64(&self.emu, HOST_STATE, abi::STATE_OFF_REGS + (i * 8) as u32);
        }
        out.rip = read_u64(&self.emu, HOST_STATE, abi::STATE_OFF_RIP);
        out.rflags = read_u64(&self.emu, HOST_STATE, abi::STATE_OFF_RFLAGS);
        for (i, xmm) in out.xmm.iter_mut().enumerate() {
            let b = self
                .emu
                .read(HOST_STATE + abi::STATE_OFF_XMM as u64 + (i * 16) as u64, 16);
            *xmm = b.try_into().unwrap();
        }
        (reason, exit_rip, inst_idx, remaining, out, counters)
    }

    fn run_interp(code: &[u8], initial: &ScalarState, data: &[u8], steps: usize) -> ScalarState {
        let mut mem = GuestAddressSpace::new(8);
        mem.map_zeroed(GUEST_CODE, PAGE_SIZE as u64, RW).unwrap();
        mem.write(GUEST_CODE, code).unwrap();
        mem.protect(GUEST_CODE, PAGE_SIZE as u64, RX).unwrap();
        mem.map_zeroed(GUEST_DATA, PAGE_SIZE as u64, RW).unwrap();
        if !data.is_empty() {
            mem.write(GUEST_DATA, data).unwrap();
        }
        mem.map_zeroed(GUEST_STACK, PAGE_SIZE as u64, RW).unwrap();
        let mut state = initial.clone();
        for _ in 0..steps {
            state.step(&mut mem).unwrap();
        }
        state
    }
}

#[test]
fn continuous_self_loop_executes_natively_and_matches_interpreter() {
    // loop: add eax, 1; dec ecx; jnz loop; sub eax, 2; ret
    let code = [0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9];
    let mut init = ScalarState::new(GUEST_CODE);
    init.regs[0] = 0xffff_ffff_0000_0000;
    init.regs[1] = 1000;
    init.regs[4] = GUEST_STACK + 0x800;

    let mut h = Harness::new();
    let (reason, exit_rip, _idx, rem, got, counters) =
        h.run_block(&code, &init, &[], 10_000, init.regs[4]);
    let expected = Harness::run_interp(&code, &init, &[], 3000);

    assert_eq!(reason, Amd64Exit::LinkMiss as u32);
    assert_eq!(exit_rip, GUEST_CODE + 7);
    assert_eq!(rem, 10_000 - 3000);
    assert_eq!(got.regs[0], 1000); // 32-bit add zero-extended high half!
    assert_eq!(got.regs[1], 0);
    assert_eq!(got.regs, expected.regs);
    assert_eq!(got.rflags & DEFINED_FLAGS, expected.rflags & DEFINED_FLAGS);
    assert_eq!(counters, (1000, 3000, 0, 0));
    let _ = ARITH_FLAGS;
}

#[test]
fn partial_registers_r8_r15_and_flags_match_interpreter() {
    let code = [
        0x49, 0xc7, 0xc0, 0x78, 0x56, 0x34, 0x12, // mov r8, 0x12345678
        0x41, 0x83, 0xc0, 0x08, // add r8d, 8
        0x4c, 0x89, 0xc0, // mov rax, r8
        0x66, 0xb8, 0xef, 0xbe, // mov ax, 0xbeef (preserves upper 48 bits!)
        0xb4, 0xca, // mov ah, 0xca (preserves AL and upper 48 bits!)
        0xb0, 0xfe, // mov al, 0xfe (preserves AH and upper 48 bits!)
        0x41, 0x0f, 0xb6, 0xc8, // movzx ecx, r8b
        0x48, 0x0f, 0xbe, 0xd1, // movsx rdx, cl
        0x0f, 0xc8, // bswap eax (zero-extends!)
        0x4c, 0x31, 0xc1, // xor rcx, r8
        0xc3, // ret (root_rsp guard!)
    ];
    let mut init = ScalarState::new(GUEST_CODE);
    init.regs[4] = GUEST_STACK + 0x800;
    let mut h = Harness::new();
    let (reason, exit_rip, idx, _rem, got, counters) =
        h.run_block(&code, &init, &[], 100, init.regs[4]);
    let expected = Harness::run_interp(&code, &init, &[], 10);

    assert_eq!(reason, Amd64Exit::RootReturn as u32);
    assert_eq!(exit_rip, GUEST_CODE + code.len() as u64 - 1);
    assert_eq!(idx, 10);
    assert_eq!(got.regs, expected.regs);
    assert_eq!(got.rflags & DEFINED_FLAGS, expected.rflags & DEFINED_FLAGS);
    assert_eq!(counters, (1, 10, 0, 0));
}

#[test]
fn memory_tlb_fast_path_high_addr_and_exec_amd64_26_counts_match() {
    // mov eax, 64; push rax; mov eax, 0; add eax, [rsp]; add dword [rsp], 2; sub eax, [rsp]; pop rcx; ret
    let code = [
        0xb8, 0x40, 0, 0, 0, 0x50, 0xb8, 0, 0, 0, 0, 0x03, 0x04, 0x24, 0x83, 0x04, 0x24, 0x02,
        0x2b, 0x04, 0x24, 0x59, 0xc3,
    ];
    let mut init = ScalarState::new(GUEST_CODE);
    init.regs[4] = GUEST_STACK + 0x800;
    let mut h = Harness::new();
    let (reason, _rip, idx, _rem, got, counters) =
        h.run_block(&code, &init, &[], 100, init.regs[4]);
    let expected = Harness::run_interp(&code, &init, &[], 7);

    assert_eq!(reason, Amd64Exit::RootReturn as u32);
    assert_eq!(idx, 7);
    assert_eq!(got.regs, expected.regs);
    assert_eq!(got.rflags & DEFINED_FLAGS, expected.rflags & DEFINED_FLAGS);
    // EXEC-AMD64-26: 2 native, 4 checked_read, 2 checked_write (excluding root RET).
    assert_eq!(counters, (1, 2, 4, 2));
}

#[test]
fn sse_arith_logic_move_and_ucomisd_match_interpreter() {
    let code = [
        0xf2, 0x0f, 0x10, 0x02, // movsd xmm0, [rdx]
        0xf2, 0x0f, 0x10, 0x4a, 0x08, // movsd xmm1, [rdx+8]
        0xf2, 0x0f, 0x58, 0xc1, // addsd xmm0, xmm1
        0x66, 0x0f, 0x2e, 0xc1, // ucomisd xmm0, xmm1
        0x0f, 0x97, 0xc0, // seta al
        0x66, 0x0f, 0xfe, 0xd1, // paddd xmm2, xmm1
        0x66, 0x0f, 0xef, 0xd8, // pxor xmm3, xmm0
        0xf2, 0x0f, 0x2c, 0xc8, // cvttsd2si ecx, xmm0
        0xc3,
    ];
    let mut data = [0u8; 16];
    data[0..8].copy_from_slice(&12.75f64.to_le_bytes());
    data[8..16].copy_from_slice(&3.5f64.to_le_bytes());

    let mut init = ScalarState::new(GUEST_CODE);
    init.regs[2] = GUEST_DATA;
    init.regs[4] = GUEST_STACK + 0x800;
    init.xmm[2] = 1u128.to_le_bytes();
    init.xmm[3] = 0x55aa_1234u128.to_le_bytes();

    let mut h = Harness::new();
    let (reason, _rip, idx, _rem, got, _counters) =
        h.run_block(&code, &init, &data, 100, init.regs[4]);
    let expected = Harness::run_interp(&code, &init, &data, 8);

    assert_eq!(reason, Amd64Exit::RootReturn as u32);
    assert_eq!(idx, 8);
    assert_eq!(got.regs[0], expected.regs[0]);
    assert_eq!(got.regs[1], expected.regs[1]);
    assert_eq!(got.xmm[0], expected.xmm[0]);
    assert_eq!(got.xmm[2], expected.xmm[2]);
    assert_eq!(got.xmm[3], expected.xmm[3]);
    assert_eq!(got.rflags & DEFINED_FLAGS, expected.rflags & DEFINED_FLAGS);
}

#[test]
fn parity_and_borrow_conditions_match_interpreter() {
    // mov eax, 1; mov ecx, 2; sub eax, ecx; setb dl; setp sil; cmovb r8d, ecx; ret
    let code = [
        0xb8, 1, 0, 0, 0, 0xb9, 2, 0, 0, 0, 0x29, 0xc8, 0x0f, 0x92, 0xc2, 0x40, 0x0f, 0x9a, 0xc6,
        0x44, 0x0f, 0x42, 0xc1, 0xc3,
    ];
    let mut init = ScalarState::new(GUEST_CODE);
    init.regs[4] = GUEST_STACK + 0x800;
    init.regs[8] = 0xffff_ffff_0000_0099;
    let mut h = Harness::new();
    let (reason, _rip, _idx, _rem, got, _counters) =
        h.run_block(&code, &init, &[], 100, init.regs[4]);
    let expected = Harness::run_interp(&code, &init, &[], 6);

    assert_eq!(reason, Amd64Exit::RootReturn as u32);
    assert_eq!(got.regs, expected.regs);
    assert_eq!(got.rflags & DEFINED_FLAGS, expected.rflags & DEFINED_FLAGS);
}

#[test]
fn budget_exhaustion_inside_self_loop_refunds_exact_count() {
    // add eax, 1; dec ecx; jnz -7 (3 insts/iter)
    let code = [0x83, 0xc0, 0x01, 0xff, 0xc9, 0x75, 0xf9];
    let mut init = ScalarState::new(GUEST_CODE);
    init.regs[1] = 100;
    init.regs[4] = GUEST_STACK + 0x800;
    let mut h = Harness::new();
    // Budget 10 -> 3 full iterations (9 insts), remaining = 1.
    let (reason, exit_rip, idx, rem, got, counters) =
        h.run_block(&code, &init, &[], 10, init.regs[4]);
    let expected = Harness::run_interp(&code, &init, &[], 9);

    assert_eq!(reason, Amd64Exit::Budget as u32);
    assert_eq!(exit_rip, GUEST_CODE);
    assert_eq!(idx, 0);
    assert_eq!(rem, 1);
    assert_eq!(got.regs[0], expected.regs[0]);
    assert_eq!(got.regs[1], expected.regs[1]);
    assert_eq!(counters, (3, 9, 0, 0));
}

#[test]
fn disabling_detailed_counters_emits_fewer_words() {
    // mov rax, [rdi]; add rax, rbx; ret
    let code = [0x48, 0x8b, 0x07, 0x48, 0x01, 0xd8, 0xc3];
    let mut mem = GuestAddressSpace::new(4);
    mem.map_zeroed(GUEST_CODE, PAGE_SIZE as u64, RW).unwrap();
    mem.write(GUEST_CODE, &code).unwrap();
    mem.protect(GUEST_CODE, PAGE_SIZE as u64, RX).unwrap();
    let block = Amd64BlockBuilder::new(Amd64BlockConfig::default())
        .build(&mem, GUEST_CODE, |_| false)
        .unwrap();
    let with_counters = super::compile_block_with_options(&block, 7, true);
    let without_counters = super::compile_block_with_options(&block, 7, false);
    assert!(
        without_counters.words.len() < with_counters.words.len(),
        "expected fewer words without detailed counters: {} vs {}",
        without_counters.words.len(),
        with_counters.words.len()
    );
}

#[test]
fn same_base_span_emits_fewer_words_than_independent_probes() {
    // 4 aligned qword loads from [rdi + 0/8/16/24] vs 4 loads from distinct bases [rdi], [rsi], [rbx], [rcx].
    let same_base = [
        0x48, 0x8b, 0x07, // mov rax, [rdi]
        0x48, 0x8b, 0x57, 0x08, // mov rdx, [rdi+8]
        0x4c, 0x8b, 0x47, 0x10, // mov r8, [rdi+16]
        0x4c, 0x8b, 0x4f, 0x18, // mov r9, [rdi+24]
        0xc3, // ret
    ];
    let distinct_base = [
        0x48, 0x8b, 0x07, // mov rax, [rdi]
        0x48, 0x8b, 0x16, // mov rdx, [rsi]
        0x4c, 0x8b, 0x03, // mov r8, [rbx]
        0x4c, 0x8b, 0x09, // mov r9, [rcx]
        0xc3, // ret
    ];
    let mut mem = GuestAddressSpace::new(4);
    mem.map_zeroed(GUEST_CODE, PAGE_SIZE as u64, RW).unwrap();
    mem.write(GUEST_CODE, &same_base).unwrap();
    mem.write(GUEST_CODE + 0x100, &distinct_base).unwrap();
    mem.protect(GUEST_CODE, PAGE_SIZE as u64, RX).unwrap();
    let b_span = Amd64BlockBuilder::new(Amd64BlockConfig::default())
        .build(&mem, GUEST_CODE, |_| false)
        .unwrap();
    let b_dist = Amd64BlockBuilder::new(Amd64BlockConfig::default())
        .build(&mem, GUEST_CODE + 0x100, |_| false)
        .unwrap();
    let c_span = super::compile_block_with_options(&b_span, 1, false);
    let c_dist = super::compile_block_with_options(&b_dist, 2, false);
    assert!(
        c_span.words.len() < c_dist.words.len(),
        "expected hoisted span block to be smaller: {} vs {}",
        c_span.words.len(),
        c_dist.words.len()
    );
}
